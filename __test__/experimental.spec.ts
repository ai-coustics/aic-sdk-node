import { execFile } from 'node:child_process'
import { fileURLToPath } from 'node:url'
import { promisify } from 'node:util'

import test from 'ava'

import * as sdk from '../index.js'
import { Enhancer, EnhancerParameter, Model, Vad, experimental } from '../index.js'
import { licenseKey, modelPath } from './common.js'

const { Backend, BatchEnhancer, HandoverDetector, HandoverDetectorParameter } = experimental

const enhancementModel = () => Model.fromFile(modelPath('enhancement'))
const handoverModel = () => Model.fromFile(modelPath('handover'))

/** Deterministic pseudo-random blocks, so that failures are reproducible. */
function blocks(blockSize: number, seed: number, count = 40): Float32Array[] {
  let state = seed + 1
  const random = () => {
    state = (state * 1103515245 + 12345) % 2 ** 31
    return state / 2 ** 31 - 0.5
  }
  return Array.from({ length: count }, () => Float32Array.from({ length: blockSize }, () => 0.2 * random()))
}

/** The optimal configuration of the enhancement model. */
function optimal(model: Model) {
  const sampleRate = model.getOptimalSampleRate()
  return { sampleRate, blockSize: model.getOptimalBlockSize(sampleRate) }
}

/** Resolves after `ms`, letting pending work make progress. */
const sleep = (ms: number) => new Promise((resolve) => setTimeout(resolve, ms))

/** Whether `promise` is still pending after `ms`. */
async function pendingAfter(promise: Promise<unknown>, ms: number): Promise<boolean> {
  const marker = Symbol('pending')
  const result = await Promise.race([promise.catch(() => undefined), sleep(ms).then(() => marker)])
  return result === marker
}

test('experimental classes are only exported in the experimental namespace', (t) => {
  const exports = sdk as unknown as Record<string, unknown>
  for (const name of [
    'Backend',
    'BatchEnhancer',
    'BatchEnhancerStream',
    'BatchEnhancerStreamContext',
    'HandoverDetector',
    'HandoverDetectorContext',
    'HandoverDetectorParameter',
  ]) {
    t.not((experimental as Record<string, unknown>)[name], undefined, `experimental.${name} should be exported`)
    t.is(exports[name], undefined, `${name} should not be exported at the top level`)
  }
})

test('handover detector lifecycle and events', (t) => {
  const model = handoverModel()
  // This model uses 240-sample frames and a 16-frame minimum detection duration.
  const blockSize = 240 * 20
  const detector = new HandoverDetector(model, licenseKey(), { enable: false })
  detector.initialize(16000, blockSize, true)
  const context = detector.getContext()
  const other = detector.getContext()
  const threshold = HandoverDetectorParameter.Threshold

  t.true(context.getPredictionDelay() > 0)
  t.false(context.isHandoverDetected())
  t.is(context.getRawHandoverProbability(), 0)
  context.setParameter(threshold, 0)
  t.is(other.getParameter(threshold), 0)

  const audio = new Float32Array(blockSize).fill(0.1)
  const original = audio.slice()
  t.is(detector.process(audio), undefined)
  t.deepEqual(audio, original, 'process must not modify its input')
  t.true(context.isHandoverDetected())
  t.false(context.isHandoverDetected(), 'reading consumes the event')
  t.false(other.isHandoverDetected(), 'reading consumes the event for every context')
  const probability = context.getRawHandoverProbability()
  t.true(probability >= 0 && probability <= 1)

  t.throws(() => detector.process(new Float32Array(blockSize + 1)))
  t.false(context.isHandoverDetected())
  // No complete frame: pending events and the probability are preserved.
  detector.process(audio.subarray(0, 1))
  t.false(context.isHandoverDetected())
  t.is(context.getRawHandoverProbability(), probability)

  context.reset()
  t.is(context.getRawHandoverProbability(), 0)
  detector.process(audio)
  t.true(context.isHandoverDetected())
  detector.process(audio)
  t.false(context.isHandoverDetected(), 'a sustained run does not fire twice')
  detector.initialize(16000, blockSize, true)
  t.false(context.isHandoverDetected())
  t.is(context.getParameter(threshold), 0, 'initialization retains the threshold')

  detector.terminateSession()
  detector.dispose()
  t.throws(() => detector.process(audio), { message: /HandoverDetector has been disposed/ })
  t.throws(() => detector.getContext(), { message: /HandoverDetector has been disposed/ })
  detector.dispose()

  // Contexts outlive their detector.
  context.setParameter(threshold, 0.5)
  t.is(other.getParameter(threshold), 0.5)
  context.reset()
  t.is(other.getRawHandoverProbability(), 0)
})

test('handover detector validates its configuration and threshold', (t) => {
  const model = handoverModel()
  const key = licenseKey()
  const detector = new HandoverDetector(model, key)
  const context = detector.getContext()
  const threshold = HandoverDetectorParameter.Threshold

  t.throws(() => detector.process(new Float32Array(240)), undefined, 'processing before initialize')
  t.throws(() => detector.initialize(16000, 0))
  detector.initialize(16000, 240)

  for (const value of [0, 0.5, 1]) {
    context.setParameter(threshold, value)
    t.is(context.getParameter(threshold), value)
  }
  for (const value of [-0.1, 1.1, Number.NaN, Number.POSITIVE_INFINITY]) {
    t.throws(() => context.setParameter(threshold, value), undefined, `threshold ${value}`)
  }
  t.throws(() => context.updateBearerToken('not-a-jwt'))

  t.throws(() => new HandoverDetector(enhancementModel(), key), undefined, 'enhancement model')
  t.throws(() => new Vad(model, key), undefined, 'Vad should reject a handover model')
})

test('batch enhancer streams match ordinary enhancers', async (t) => {
  const model = enhancementModel()
  const key = licenseKey()
  const { sampleRate, blockSize } = optimal(model)
  const configs = [
    { sampleRate, blockSize },
    { sampleRate, blockSize: 320 },
    { sampleRate: 48000, blockSize: 1536 },
  ]

  const enhancer = new BatchEnhancer(model, key, configs.length, 0.032, 0.016)
  const streams = configs.map((config) => enhancer.createStream(config.sampleRate, config.blockSize))
  const inputs = configs.map((config, seed) => blocks(config.blockSize, seed))
  streams[1].getContext().setParameter(EnhancerParameter.EnhancementLevel, 0.5)

  const outputs = await Promise.all(
    streams.map(async (stream, index) => {
      const enhanced = []
      for (const block of inputs[index]) {
        enhanced.push(await stream.processAsync(block))
      }
      return enhanced
    }),
  )
  enhancer.dispose()

  configs.forEach((config, index) => {
    const reference = new Enhancer(model, key)
    reference.initialize(config.sampleRate, config.blockSize)
    if (index === 1) {
      reference.getContext().setParameter(EnhancerParameter.EnhancementLevel, 0.5)
    }
    inputs[index].forEach((block, blockIndex) => {
      const expected = block.slice()
      reference.process(expected)
      t.deepEqual(outputs[index][blockIndex], expected, `stream ${index}, block ${blockIndex}`)
    })
    reference.dispose()
  })
  // The inputs are copied, not enhanced in place.
  t.deepEqual(inputs[0], blocks(configs[0].blockSize, 0))
})

test('batches run once every stream has submitted', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  // With a long timeout, the streams only get through quickly if each batch runs as soon
  // as all of them have submitted.
  const enhancer = new BatchEnhancer(model, licenseKey(), 3, 0.032, 10)
  const streams = [0, 1, 2].map(() => enhancer.createStream(sampleRate, blockSize))
  const start = performance.now()
  await Promise.all(
    streams.map(async (stream, seed) => {
      for (const block of blocks(blockSize, seed)) {
        await stream.processAsync(block)
      }
    }),
  )
  t.true(performance.now() - start < 5000)
  enhancer.dispose()
})

test('a timeout beyond the timer range waits for all streams', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 1, 0.032, 1e19)
  const stream = enhancer.createStream(sampleRate, blockSize)
  for (const block of blocks(blockSize, 0, 5)) {
    await stream.processAsync(block)
  }
  enhancer.dispose()
  t.pass()
})

test('the timeout runs batches for late streams', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  // The second stream never submits, so each batch waits for the timeout.
  const enhancer = new BatchEnhancer(model, licenseKey(), 2, 0.032, 0.05)
  t.true(Math.abs(enhancer.batchTimeout - 0.05) < 1e-9)
  const stream = enhancer.createStream(sampleRate, blockSize)
  const late = enhancer.createStream(sampleRate, blockSize)
  const start = performance.now()
  for (const block of blocks(blockSize, 0, 5)) {
    await stream.processAsync(block)
  }
  const elapsed = performance.now() - start
  // 5 batches at 50 ms each. The upper bound is loose for slow, busy CI runners: it only
  // has to tell the timeout apart from one that never fires or is 1000 times too long.
  t.true(elapsed > 150 && elapsed < 10000, `took ${elapsed} ms`)
  late.dispose()
  enhancer.dispose()
})

test('batch enhancer validates its durations', (t) => {
  const model = enhancementModel()
  const key = licenseKey()
  const enhancer = new BatchEnhancer(model, key, 1, 0.032, 0.016)
  // Rounded up to whole model hops.
  t.true(enhancer.maxBlockDuration >= 0.032)
  t.true(Math.abs(enhancer.batchTimeout - 0.016) < 1e-9)
  enhancer.dispose()
  // The values remain readable after disposal.
  t.true(enhancer.maxBlockDuration >= 0.032)

  for (const duration of [0, -0.01, Number.NaN, Number.POSITIVE_INFINITY]) {
    t.throws(() => new BatchEnhancer(model, key, 1, duration, 0.016), {
      message: /maxBlockDuration must be a positive, finite number of seconds/,
    })
    t.throws(() => new BatchEnhancer(model, key, 1, 0.032, duration), {
      message: /batchTimeout must be a positive, finite number of seconds/,
    })
  }
  t.throws(() => new BatchEnhancer(model, key, 0, 0.032, 0.016), undefined, 'zero streams')
  t.throws(() => new BatchEnhancer(handoverModel(), key, 1, 0.032, 0.016), undefined, 'handover model')
})

test('batch enhancer limits its streams until they are disposed', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 1, 0.032, 0.016)
  const stream = enhancer.createStream(sampleRate, blockSize)
  t.throws(() => enhancer.createStream(sampleRate, blockSize), { message: /maximum number of streams/ })
  await stream.processAsync(new Float32Array(blockSize))

  stream.dispose()
  stream.dispose()
  await t.throwsAsync(stream.processAsync(new Float32Array(blockSize)), {
    message: /BatchEnhancerStream has been disposed/,
  })
  t.throws(() => stream.initialize(sampleRate, blockSize), { message: /BatchEnhancerStream has been disposed/ })
  // Disposing the stream made room for another one.
  enhancer.createStream(sampleRate, blockSize).dispose()

  enhancer.dispose()
  enhancer.dispose()
  t.throws(() => enhancer.createStream(), { message: /BatchEnhancer has been disposed/ })
  t.throws(() => enhancer.updateBearerToken('token'), { message: /BatchEnhancer has been disposed/ })
})

test('batch enhancer stream configuration and context', async (t) => {
  const model = enhancementModel()
  const key = licenseKey()
  const { sampleRate, blockSize } = optimal(model)
  const level = EnhancerParameter.EnhancementLevel
  const enhancer = new BatchEnhancer(model, key, 1, 0.032, 0.016)

  t.throws(() => enhancer.createStream(sampleRate), { message: /sampleRate and blockSize must be given together/ })
  t.throws(() => enhancer.createStream(undefined, undefined, true), {
    message: /sampleRate and blockSize must be given together/,
  })
  const stream = enhancer.createStream()
  const defaultLevel = stream.getContext().getParameter(level)
  await t.throwsAsync(stream.processAsync(new Float32Array(blockSize)), undefined, 'not initialized')
  stream.initialize(sampleRate, blockSize)
  await t.throwsAsync(stream.processAsync(new Float32Array(blockSize + 1)), undefined, 'block size mismatch')
  t.throws(() => stream.initialize(sampleRate, sampleRate / 10), undefined, 'longer than maxBlockDuration')
  stream.initialize(sampleRate, blockSize)

  const ordinary = new Enhancer(model, key)
  ordinary.initialize(sampleRate, blockSize)
  t.is(stream.getContext().getAudioDelay(), ordinary.getContext().getAudioDelay())
  ordinary.dispose()

  const context = stream.getContext()
  context.setParameter(level, 0.3)
  t.true(Math.abs(stream.getContext().getParameter(level) - 0.3) < 1e-6)
  t.throws(() => context.setParameter(level, 2))
  context.reset()
  await stream.processAsync(new Float32Array(blockSize))

  // Contexts share the stream's state and outlive it.
  const shared = stream.getContext()
  stream.dispose()
  context.setParameter(level, 0.25)
  t.is(shared.getParameter(level), 0.25)
  t.is(stream.getContext().getParameter(level), 0.25)
  context.reset()

  const replacement = enhancer.createStream(sampleRate, blockSize)
  t.is(replacement.getContext().getParameter(level), defaultLevel)
  enhancer.dispose()
})

test('overlapping calls on a stream fail while other methods keep working', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 2, 0.032, 60)
  const stream = enhancer.createStream(sampleRate, blockSize)
  // Held, so that it is not collected: it never submits, so batches wait for the timeout.
  const idle = enhancer.createStream(sampleRate, blockSize)

  const pending = stream.processAsync(blocks(blockSize, 0, 1)[0])
  t.true(await pendingAfter(pending, 200), 'processAsync() should wait for the other stream')

  await t.throwsAsync(stream.processAsync(new Float32Array(blockSize)), { message: /has not settled yet/ })
  t.throws(() => stream.initialize(sampleRate, blockSize), { message: /has not settled yet/ })
  const context = stream.getContext()
  context.setParameter(EnhancerParameter.EnhancementLevel, 0.5)
  t.is(context.getParameter(EnhancerParameter.EnhancementLevel), 0.5)
  t.true(context.getAudioDelay() > 0)
  context.reset()

  enhancer.dispose()
  await t.throwsAsync(pending, { message: /BatchEnhancer has been disposed/ })
  await t.throwsAsync(stream.processAsync(new Float32Array(blockSize)), {
    message: /BatchEnhancer has been disposed/,
  })
  idle.dispose()
})

test('disposing a stream rejects its pending call and frees its place', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 2, 0.032, 60)
  const stream = enhancer.createStream(sampleRate, blockSize)
  // Held, so that it is not collected: it never submits, so batches wait for the timeout.
  const idle = enhancer.createStream(sampleRate, blockSize)

  const pending = stream.processAsync(blocks(blockSize, 0, 1)[0])
  t.true(await pendingAfter(pending, 200), 'processAsync() should wait for the other stream')
  const start = performance.now()
  stream.dispose()
  t.true(performance.now() - start < 1000, 'dispose() must not wait for the batch')
  await t.throwsAsync(pending, { message: /BatchEnhancerStream has been disposed/ })
  // The place is free as soon as dispose() returns.
  enhancer.createStream(sampleRate, blockSize)
  idle.dispose()
  enhancer.dispose()
})

test('waiting for a batch keeps the event loop responsive', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 2, 0.032, 0.5)
  const stream = enhancer.createStream(sampleRate, blockSize)
  // Held, so that it is not collected: it never submits, so batches wait for the timeout.
  const idle = enhancer.createStream(sampleRate, blockSize)

  let ticks = 0
  const ticker = setInterval(() => {
    ticks += 1
  }, 10)
  const start = performance.now()
  try {
    // The idle stream holds the batch back until the timeout.
    await stream.processAsync(blocks(blockSize, 0, 1)[0])
  } finally {
    clearInterval(ticker)
  }
  const elapsed = performance.now() - start
  t.true(elapsed > 200, `waited only ${elapsed} ms`)
  // A wait that blocked the JS thread would leave this at 0. No rate is asserted: other
  // tests in this file run concurrently and their synchronous work delays the timer.
  t.true(ticks > 0, `no ticks in ${elapsed} ms`)
  idle.dispose()
  enhancer.dispose()
})

test('a collected stream no longer holds batches back', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const enhancer = new BatchEnhancer(model, licenseKey(), 2, 0.032, 60)
  const stream = enhancer.createStream(sampleRate, blockSize)
  // Unreachable: once collected, it leaves the batch, so batches no longer wait for it.
  enhancer.createStream(sampleRate, blockSize)
  for (let round = 0; round < 3; round += 1) {
    globalThis.gc?.()
    await sleep(10)
  }
  const start = performance.now()
  await stream.processAsync(blocks(blockSize, 0, 1)[0])
  t.true(performance.now() - start < 5000)
  enhancer.dispose()
})

test('streams keep a collected enhancer running', async (t) => {
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  const stream = new BatchEnhancer(model, licenseKey(), 1, 0.032, 0.016).createStream(sampleRate, blockSize)

  // The enhancer is unreachable except through the stream.
  for (let round = 0; round < 3; round += 1) {
    globalThis.gc?.()
    await sleep(10)
  }
  const enhanced = await stream.processAsync(new Float32Array(blockSize))
  t.is(enhanced.length, blockSize)
  stream.dispose()
})

test('a process exits with an enhancer that was never disposed', async (t) => {
  const script = `
    const { Model, experimental } = require(${JSON.stringify(fileURLToPath(new URL('../index.js', import.meta.url)))})
    const model = Model.fromFile(${JSON.stringify(modelPath('enhancement'))})
    const sampleRate = model.getOptimalSampleRate()
    const blockSize = model.getOptimalBlockSize(sampleRate)
    const enhancer = new experimental.BatchEnhancer(model, process.env.AIC_SDK_LICENSE, 2, 0.032, 0.016)
    const stream = enhancer.createStream(sampleRate, blockSize)
    enhancer.createStream()
    stream.processAsync(new Float32Array(blockSize)).then(() => console.log('processed'))
  `
  const { stdout } = await promisify(execFile)(process.execPath, ['-e', script], { timeout: 30_000 })
  t.is(stdout.trim(), 'processed')
})

test('the CUDA backend enhances audio or fails cleanly without a usable GPU', async (t) => {
  // Set AIC_TESTING_GPU_TESTS on a machine with a GPU to require the CUDA backend to work.
  const model = enhancementModel()
  const { sampleRate, blockSize } = optimal(model)
  let enhancer
  try {
    enhancer = new BatchEnhancer(model, licenseKey(), 1, 0.032, 0.016, Backend.Cuda)
  } catch (error) {
    if (process.env.AIC_TESTING_GPU_TESTS) {
      throw error
    }
    t.regex((error as Error).message, /GPU is unavailable|backend is not available/)
    return
  }
  const stream = enhancer.createStream(sampleRate, blockSize)
  for (const block of blocks(blockSize, 0, 10)) {
    const enhanced = await stream.processAsync(block)
    t.is(enhanced.length, blockSize)
  }
  enhancer.dispose()
})
