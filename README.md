# @ai-coustics/aic-sdk

Node.js bindings for the ai-coustics SDK: speech enhancement, voice
activity detection and audio analysis.

For product documentation see [docs.ai-coustics.com](https://docs.ai-coustics.com).

> [!NOTE]
> This SDK requires a license key. Generate one at
> [developers.ai-coustics.com](https://developers.ai-coustics.com).

## Installation

```bash
npm install @ai-coustics/aic-sdk
```

Prebuilt binaries are published for macOS (x64, arm64), Linux (x64, arm64, glibc and musl) and
Windows (x64, arm64, MSVC). The native SDK is linked statically, so there is no separate
library to install or put on a search path.

The experimental `BatchEnhancer` can run on an NVIDIA GPU on glibc-based Linux; the musl
binaries, for distributions such as Alpine, have no CUDA support. It needs cuBLAS and cuDNN on
the dynamic loader's search path, for example through `LD_LIBRARY_PATH`.

## Quick start

```javascript
const { Model, Enhancer } = require('@ai-coustics/aic-sdk')

async function main() {
  // Download a model once, or fetch one manually from https://artifacts.ai-coustics.io
  const modelPath = await Model.download('quail-vf-2.3-s-16khz', './models')
  const model = Model.fromFile(modelPath)

  // Use the model's optimal configuration for the lowest delay
  const sampleRate = model.getOptimalSampleRate()
  const blockSize = model.getOptimalBlockSize(sampleRate)

  const enhancer = new Enhancer(model, process.env.AIC_SDK_LICENSE)
  enhancer.initialize(sampleRate, blockSize)

  // Enhance a mono block in place
  const audio = new Float32Array(blockSize)
  enhancer.process(audio)
}

main()
```

Processing is mono. For multichannel audio, mix down to mono or use one enhancer per
channel. Initialize each instance before passing audio. Blocks must contain exactly
`blockSize` samples. Set the third `initialize` argument, `variableBlockSize`, to `true`
to allow shorter blocks; longer blocks are always rejected. This also applies to VAD
processing and analyzer buffering.

The following snippets assume an enclosing `async` function. CommonJS files do not support
top-level `await`.

Runnable scripts for enhancement, VAD, analysis and whole-file processing, synchronous and
async, are in [`examples/`](examples).

## Models

Available models and their IDs are listed at
[artifacts.ai-coustics.io](https://artifacts.ai-coustics.io). Each class accepts the model types
listed below and rejects other types:

| Class                           | Accepted models     |
| ------------------------------- | ------------------- |
| `Enhancer`, `EnhancerAsync`     | enhancement, bypass |
| `Vad`, `VadAsync`               | dedicated VAD       |
| `Analyzer`                      | analysis            |
| `experimental.BatchEnhancer`    | enhancement, bypass |
| `experimental.HandoverDetector` | handover            |

`Model.download` runs on Node's libuv thread pool and returns a promise for the model's path.
`Model.fromFile` memory-maps the file. Do not modify or delete it while the model or any
instance created from it is still alive.

## Enhancement

Parameters can be changed while audio is being processed, through a context handle:

```javascript
const { EnhancerParameter } = require('@ai-coustics/aic-sdk')

const context = enhancer.getContext()

context.setParameter(EnhancerParameter.EnhancementLevel, 0.8)
context.setParameter(EnhancerParameter.Bypass, 0)

console.log(context.getParameter(EnhancerParameter.EnhancementLevel))

// Get the audio delay in samples to align the output with other streams
console.log(context.getAudioDelay())

// Clear internal state on a stream discontinuity or seek
context.reset()
```

## Async processing

`EnhancerAsync` and `VadAsync` run initialization and processing on Node's libuv thread pool.
Await these calls to keep the event loop available for other work, such as network requests.
Construction and disposal remain synchronous.

Use `Enhancer` or `Vad` on a dedicated worker thread, or in a batch script that can block
the calling thread. These classes process each block without a promise or input copy.

```javascript
const { Model, EnhancerAsync } = require('@ai-coustics/aic-sdk')

const enhancer = await new EnhancerAsync(model, process.env.AIC_SDK_LICENSE).withConfig(sampleRate, blockSize)

// The input remains unmodified; the promise resolves to the enhanced samples.
const audio = new Float32Array(blockSize)
const enhanced = await enhancer.process(audio)
```

Both async classes copy the input before queuing work and return a new `Float32Array`.
`EnhancerAsync.process` returns enhanced samples; `VadAsync.process` returns the original
samples. The caller's input remains unmodified.

Context creation is asynchronous. The returned context's methods are synchronous and can
be used while processing runs:

```javascript
const context = await enhancer.getContext()
context.setParameter(EnhancerParameter.EnhancementLevel, 0.8)
```

### Running several streams

Use one instance per stream and await each operation before submitting the next. Concurrent
calls on one instance are not guaranteed to execute in submission order. Separate instances
can process streams concurrently.

```javascript
const enhancers = await Promise.all(
  streams.map(() => new EnhancerAsync(model, licenseKey).withConfig(sampleRate, blockSize)),
)

const enhanced = await Promise.all(enhancers.map((enhancer, i) => enhancer.process(blocks[i])))
```

Work runs on Node's libuv thread pool, which is four threads by default and shared with
`fs`, `dns` and `crypto`. To run more streams in parallel, raise `UV_THREADPOOL_SIZE` before
Node starts:

```bash
UV_THREADPOOL_SIZE=16 node server.js
```

`AIC_NUM_THREADS` does not apply to these bindings; async audio work uses libuv.

## Handover detection (experimental)

Use a handover model with `experimental.HandoverDetector`:

```javascript
const { HandoverDetector, HandoverDetectorParameter } = require('@ai-coustics/aic-sdk').experimental

const model = Model.fromFile('/path/to/handover_model.aicmodel')
const sampleRate = model.getOptimalSampleRate()
const blockSize = model.getOptimalBlockSize(sampleRate)
const detector = new HandoverDetector(model, licenseKey)
detector.initialize(sampleRate, blockSize)
const context = detector.getContext()
context.setParameter(HandoverDetectorParameter.Threshold, 0.85)

const audio = new Float32Array(blockSize)
detector.process(audio) // Leaves the audio unchanged and returns undefined.
console.log(context.isHandoverDetected(), context.getRawHandoverProbability())
context.reset() // Clears predictions and stream state; retains the threshold.
```

A handover is emitted once after consecutive frames meet the threshold for the
model's minimum detection duration. A sustained run does not emit another event
until a frame no longer meets the threshold. `isHandoverDetected()` reports and
atomically consumes pending detections. Events remain pending across processing
calls until read or reset; multiple events before a read produce one `true` result.
Reading through any context consumes the pending detection for all contexts sharing
that detector. Calls completing no model frames preserve pending detections and
the latest raw probability.

`getPredictionDelay()` reports signal processing delay in samples, excluding
the minimum detection duration. Contexts may outlive the detector, but stop
receiving predictions once it is destroyed.
These APIs may change or be removed. See the
[handover example](examples/handover-detector.js) for processing an audio file.

## Voice activity detection

VAD runs a dedicated VAD model and is driven independently of any enhancer.

```javascript
const { Model, Vad, VadParameter } = require('@ai-coustics/aic-sdk')

const vadModel = Model.fromFile(await Model.download('vad-ms-2.1-xxs-16khz', './models'))
const vad = new Vad(vadModel, process.env.AIC_SDK_LICENSE)

const sampleRate = vadModel.getOptimalSampleRate()
vad.initialize(sampleRate, vadModel.getOptimalBlockSize(sampleRate))

const context = vad.getContext()
context.setParameter(VadParameter.Sensitivity, 0.8)

vad.process(block) // reads the block, does not modify it

if (context.isSpeechDetected()) {
  console.log('speech')
}

// Raw model output, before speech-hold and thresholding
console.log(context.getRawVadProbability())
```

### Run the VAD on the original audio

When enhancement and detection run together, feed the VAD the **original** input, not the
enhancer's output. Enhancement is designed to change the signal, so detecting on its output
means running the VAD on audio that no longer matches what its model expects, and it stacks
the enhancer's delay on top of the prediction delay. Because `vad.process` leaves its input
untouched, run it before enhancement. Configure both instances with the same sample rate and
block size:

```javascript
vad.process(block) // reads the block
enhancer.process(block) // enhances it in place
```

The two delays describe different things and are independent:

```javascript
context.getAudioDelay() // enhanced audio lags the input by this many samples
vadContext.getPredictionDelay() // the VAD decision lags the same input by this many
```

The prediction delay is not applied to the audio. Use it to align speech decisions with
the input audio.

### Energy-based voice activity detection

An enhancer can detect speech in its enhanced signal before output mixing,
without loading a separate VAD model. Create a context before processing and read it after
each block:

```javascript
const { VadParameter } = require('@ai-coustics/aic-sdk')

const vadContext = enhancer.getEnergyVadContext()

// The energy VAD uses 1.0 to 15.0; higher values detect quieter speech.
vadContext.setParameter(VadParameter.Sensitivity, 6.0)

enhancer.process(block)
console.log(vadContext.isSpeechDetected())

// Equal to the enhancer's audio delay
console.log(vadContext.getPredictionDelay())

// Clear the prediction on a stream discontinuity or seek
vadContext.reset()
```

Contexts from one enhancer share a detector, and their methods can be called while audio
is being processed. A context stays valid after its enhancer is disposed, but receives no
more audio. Creating a context keeps inference active even when processing is bypassed or
the enhancement level is zero. `enhancer.getContext().reset()` also resets the energy VAD.
On `EnhancerAsync`, `getEnergyVadContext()` returns a promise.

Use `Vad` with a dedicated VAD model for a speech probability (`getRawVadProbability()`) or
detection that does not depend on an enhancement model.

## Analysis

Analysis models score audio quality. Collect audio with `buffer`, then run the model with
`analyzeAsync` or `analyze`.

```javascript
const { Model, Analyzer } = require('@ai-coustics/aic-sdk')

const analysisModel = Model.fromFile(await Model.download('tyto-1.2-l-16khz', './models'))
const analyzer = new Analyzer(analysisModel, process.env.AIC_SDK_LICENSE)

const sampleRate = analysisModel.getOptimalSampleRate()
analyzer.initialize(sampleRate, analysisModel.getOptimalBlockSize(sampleRate))

analyzer.buffer(block)

// Runs the model on a worker thread. `analyze()` does the same on the calling thread.
const result = await analyzer.analyzeAsync()
console.log(result.riskScore, result.noise, result.speakerReverb)
```

`buffer` is synchronous and does not acquire the analyzer lock. Audio collection can
continue while `analyzeAsync` runs on a worker thread. Use `analyze` when blocking the
calling thread is acceptable, such as in a CLI or dedicated worker.

Analysis uses a fixed duration of audio determined by the model. Older samples are discarded
as new audio arrives. If insufficient audio has been collected, analysis pads the remaining
input with silence.

Calls to `analyze`, `reset`, `updateBearerToken`, `terminateSession` and `dispose` acquire the
analyzer lock and may block while async analysis is running. `initialize` only configures
the collector.

All scores range from 0.0 to 1.0. For every field except `speakerLoudness`, lower values
indicate less problematic audio. `riskScore` predicts the likelihood of failure in downstream
models such as speech-to-text, VAD or turn-taking.

## Telemetry

Telemetry follows the runtime environment (e.g. `AIC_SDK_OTEL_ENABLE`). To override it for a
single instance:

```javascript
const enhancer = new Enhancer(model, licenseKey, {
  enable: true,
  sessionId: 'my-session',
  exportIntervalMs: 60000,
})
```

The same `otelConfig` parameter is available on `EnhancerAsync`, `Vad`, `VadAsync` and the
experimental `HandoverDetector`. The experimental `BatchEnhancer` accepts it but currently
ignores it.

A telemetry session ends when its native object is destroyed. Use `terminateSession()` to
request termination at a specific lifecycle event. Once termination is handled, enhancers
and VADs can no longer process audio, and analyzers can no longer analyze buffered audio.
On `EnhancerAsync` and `VadAsync`, termination runs on a libuv worker thread and returns
a promise because it may block.

If your license key is a JWT, refresh it in place instead of rebuilding the object:

```javascript
context.updateBearerToken(renewedJwt)
```

## Memory management

`Model`, `Enhancer`, `EnhancerAsync`, `Vad`, `VadAsync`, `Analyzer` and the experimental
`BatchEnhancer` and `HandoverDetector` hold large native allocations behind small JavaScript
objects. The binding reports estimated native memory
usage to V8 so the garbage collector can account for these allocations. This influences
collection frequency but does not guarantee when an object will be released.

Use `dispose()` to release native resources at a specific point instead of waiting for
garbage collection:

```javascript
const enhancer = new Enhancer(model, licenseKey)
try {
  enhancer.initialize(sampleRate, blockSize)
  enhancer.process(block)
} finally {
  enhancer.dispose()
}
```

After `dispose()`, all methods except `dispose()` fail; repeated disposal has no effect.
Async methods reject their promises. Disposal blocks the calling thread if a worker holds
the native object's lock. Queued work that acquires the lock after disposal fails.

Disposing a model releases its reference to the model data. Enhancers, VADs and analyzers
created from it retain their own references and remain usable.

Cleanup timing also affects native memory usage:

- Native cleanup runs on the event loop when the object is finalized, not synchronously at
  garbage collection. Finalizers run on event-loop turns, so batches that create many of
  these objects back to back hold native memory until the loop turns. An `await` on an
  already-resolved promise (a microtask) is not enough; real async boundaries such as I/O,
  `setTimeout` or `setImmediate` are. A tight synchronous loop that creates thousands of
  objects accumulates their native memory for the duration of the loop; create these
  objects per unit of work behind real async boundaries, or reuse a single instance.
- RSS may remain elevated after disposal because the allocator can retain freed memory
  for reuse. Peak memory use depends on the number of concurrently live instances,
  including objects awaiting finalization.

## Development

Building, testing, benchmarking and releasing this package are covered in
[DEVELOPMENT.md](DEVELOPMENT.md).

## License

This Node wrapper is distributed under the Apache 2.0 license (`LICENSE`). The core SDK it
links against is distributed under the proprietary AIC-SDK license
(`LICENSE.AIC_SDK`).
