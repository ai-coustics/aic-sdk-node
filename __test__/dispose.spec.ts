import { pbkdf2 } from 'node:crypto'

import test from 'ava'

import { Analyzer, Model, Enhancer, EnhancerAsync, Vad, VadAsync } from '../index.js'
import { licenseKey, modelPath } from './common.js'

const enhancementModel = () => Model.fromFile(modelPath('enhancement'))
const vadModel = () => Model.fromFile(modelPath('vad'))
const analysisModel = () => Model.fromFile(modelPath('analysis'))

/** An initialized analyzer with a span of audio already buffered. */
function bufferedAnalyzer() {
  const model = analysisModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const analyzer = new Analyzer(model, licenseKey())
  analyzer.initialize(sampleRate, blockSize)

  const audio = Float32Array.from({ length: blockSize }, (_, i) => Math.sin(i / 10) * 0.5)
  for (let block = 0; block < 100; block += 1) {
    analyzer.buffer(audio)
  }

  return { analyzer, audio, blockSize }
}

/** Milliseconds since a `process.hrtime.bigint()` reading. */
function elapsedMs(since: bigint): number {
  return Number(process.hrtime.bigint() - since) / 1e6
}

/** Holds the calling thread for `ms`, leaving worker threads free to run. */
function spin(ms: number) {
  const until = process.hrtime.bigint() + BigInt(Math.round(ms * 1e6))
  while (process.hrtime.bigint() < until) {
    // Busy on purpose. Yielding to the event loop, or waiting on a timer, would let the
    // analysis finish before dispose() is called.
  }
}

/** An initialized enhancer at the model's optimal settings, plus that block size. */
function initializedEnhancer() {
  const model = enhancementModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const enhancer = new Enhancer(model, licenseKey())
  enhancer.initialize(sampleRate, blockSize)

  return { enhancer, sampleRate, blockSize, model }
}

test('sync enhancer dispose releases memory and rejects later use', (t) => {
  const { enhancer, blockSize, model } = initializedEnhancer()
  enhancer.dispose()

  t.throws(() => enhancer.process(new Float32Array(blockSize)), { message: /disposed/ })
  t.throws(() => enhancer.initialize(16000, blockSize), { message: /disposed/ })
  t.throws(() => enhancer.getContext(), { message: /disposed/ })
  t.throws(() => enhancer.getEnergyVadContext(), { message: /disposed/ })
  t.throws(() => enhancer.terminateSession(), { message: /disposed/ })

  // Idempotent: a second dispose() must not throw.
  enhancer.dispose()

  // The model stays usable after one of its enhancers is disposed.
  const second = new Enhancer(model, licenseKey())
  second.dispose()
  t.pass()
})

test('sync vad dispose releases memory and rejects later use', (t) => {
  const model = vadModel()
  const vad = new Vad(model, licenseKey())
  vad.initialize(model.getOptimalSampleRate(), model.getOptimalBlockSize(model.getOptimalSampleRate()))
  const context = vad.getContext()
  vad.dispose()

  t.throws(() => vad.process(new Float32Array(160)), { message: /disposed/ })
  t.throws(() => vad.getContext(), { message: /disposed/ })
  vad.dispose()

  // The SDK guarantees a VAD context stays valid after its VAD is destroyed
  // (the prediction just stops updating), so using it must not crash.
  context.isSpeechDetected()
  t.pass()
})

test('model dispose rejects later use but keeps created enhancers working', (t) => {
  const model = enhancementModel()
  const { enhancer, blockSize } = initializedEnhancerOn(model)
  model.dispose()

  t.throws(() => model.getId(), { message: /disposed/ })
  t.throws(() => model.getOptimalSampleRate(), { message: /disposed/ })

  // The SDK reference-counts the weights, so the enhancer keeps working.
  enhancer.process(new Float32Array(blockSize))
  t.pass()

  function initializedEnhancerOn(model: Model) {
    const sampleRate = model.getOptimalSampleRate()
    const blockSize = model.getOptimalBlockSize(sampleRate)
    const enhancer = new Enhancer(model, licenseKey())
    enhancer.initialize(sampleRate, blockSize)
    return { enhancer, blockSize }
  }
})

test('async enhancer dispose rejects later use and is idempotent', async (t) => {
  const model = enhancementModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const enhancer = new EnhancerAsync(model, licenseKey())
  await enhancer.initialize(sampleRate, blockSize)
  enhancer.dispose()

  await t.throwsAsync(() => enhancer.process(new Float32Array(blockSize)), {
    message: /disposed/,
  })
  await t.throwsAsync(() => enhancer.getEnergyVadContext(), { message: /disposed/ })
  await t.throwsAsync(() => enhancer.terminateSession(), { message: /disposed/ })
  enhancer.dispose()
  t.pass()
})

test('async vad dispose rejects later use', async (t) => {
  const model = vadModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const vad = new VadAsync(model, licenseKey())
  await vad.initialize(sampleRate, blockSize)
  vad.dispose()

  await t.throwsAsync(() => vad.process(new Float32Array(blockSize)), { message: /disposed/ })
  t.pass()
})

test('analyzer dispose rejects later use and is idempotent', async (t) => {
  const model = analysisModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const analyzer = new Analyzer(model, licenseKey())
  analyzer.initialize(sampleRate, blockSize)
  analyzer.buffer(new Float32Array(blockSize))
  analyzer.dispose()

  t.throws(() => analyzer.buffer(new Float32Array(blockSize)), { message: /disposed/ })
  t.throws(() => analyzer.analyze(), { message: /disposed/ })
  await t.throwsAsync(() => analyzer.analyzeAsync(), { message: /disposed/ })

  // Idempotent: a second dispose() must not throw.
  analyzer.dispose()
  t.pass()
})

test('analyzer dispose racing an analyzeAsync settles it without crashing', async (t) => {
  const { analyzer } = bufferedAnalyzer()

  // Disposing in the same tick leaves it undecided which side reaches the lock first, so
  // the promise may resolve or reject and neither outcome is asserted. The next test
  // covers the case where dispose() does block.
  const inFlight = analyzer.analyzeAsync().catch(() => {})
  analyzer.dispose()
  await inFlight

  t.throws(() => analyzer.analyze(), { message: /disposed/ })
  t.pass()
})

// Serial, so that concurrent tests in this file cannot hold up the event loop between
// starting the analysis and calling dispose() for long enough that the analysis finishes.
test.serial('analyzer dispose waits for an in-flight analyzeAsync to finish', async (t) => {
  const { analyzer } = bufferedAnalyzer()

  // Hand the task to libuv and let the worker take the analyzer lock. It spins rather
  // than waiting on a timer, whose granularity could overshoot the whole analysis and
  // leave dispose() with nothing to wait for.
  const inFlight = analyzer.analyzeAsync()
  await new Promise((resolve) => setImmediate(resolve))
  spin(5)

  const disposeStarted = process.hrtime.bigint()
  analyzer.dispose()
  const blockedMs = elapsedMs(disposeStarted)

  // The worker completed analysis before disposal acquired the lock.
  const result = await inFlight
  t.is(typeof result.riskScore, 'number', 'the in-flight analysis must complete, not be cancelled')

  // Disposing an idle analyzer takes well under a millisecond, while an analysis takes tens
  // to hundreds of milliseconds, so a long block means dispose() waited for the lock rather
  // than running after an already-finished analysis. A fixed threshold avoids comparing
  // against other timings, which concurrent tests can distort.
  t.true(blockedMs >= 10, `dispose() blocked only ${blockedMs.toFixed(1)}ms`)

  t.throws(() => analyzer.analyze(), { message: /disposed/ })
})

test('an analyzer collected before its queued analyzeAsync starts still settles it', async (t) => {
  if (typeof global.gc !== 'function') throw new Error('run the tests with --expose-gc')

  // A queued `analyzeAsync` task keeps the native analyzer alive without keeping its
  // JS wrapper alive. Finalizing the wrapper must leave the native analyzer usable
  // by the task, which shares ownership through an `Arc`.
  let collected = false
  const registry = new FinalizationRegistry(() => {
    collected = true
  })

  // Queue work on every libuv worker to give garbage collection time to run before
  // the analysis starts.
  const poolSize = Number(process.env.UV_THREADPOOL_SIZE) || 4
  const blockers = Array.from(
    { length: poolSize },
    () => new Promise((resolve) => pbkdf2('blocker', 'salt', 2_000_000, 32, 'sha256', resolve)),
  )

  // Return only the promise so this scope retains no reference to the JS wrapper.
  const pending = (() => {
    const { analyzer } = bufferedAnalyzer()
    registry.register(analyzer, undefined)
    return analyzer.analyzeAsync()
  })()

  // Request collection, then yield to let the finalization callback report it.
  global.gc()
  for (let attempt = 0; attempt < 20 && !collected; attempt += 1) {
    await new Promise((resolve) => setImmediate(resolve))
  }
  t.true(collected, 'the analyzer must be collected while its analysis is queued')

  const result = await pending
  t.is(typeof result.riskScore, 'number')
  await Promise.all(blockers)

  // Keep the registry reachable while waiting for its callback; it could otherwise
  // be collected along with the wrapper.
  registry.unregister(registry)
})

test('a withConfig handle outlives its original handle being collected', async (t) => {
  const model = enhancementModel()
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  // The constructor's temporary handle may be finalized after `withConfig` resolves.
  // Its finalizer must preserve the shared enhancer and its single memory report.
  const enhancer = await new EnhancerAsync(model, licenseKey()).withConfig(sampleRate, blockSize)

  // Push V8 towards a GC so the dropped handle's finalizer runs.
  const churn: unknown[] = []
  for (let i = 0; i < 10_000; i++) churn.push({ i })
  churn.length = 0
  if (typeof global.gc === 'function') global.gc()
  await new Promise((resolve) => setImmediate(resolve))

  const block = new Float32Array(blockSize)
  await enhancer.process(block)
  enhancer.dispose()
  t.pass()
})
