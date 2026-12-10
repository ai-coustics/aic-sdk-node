// Detect handovers in a mono WAV file using a local handover model.
//
// Run with: node examples/handover-detector.js MODEL AUDIO [--threshold THRESHOLD]

const { parseArgs } = require('node:util')

const { Model, experimental } = require('..')
const { readWav } = require('./audio-file.js')

const { HandoverDetector, HandoverDetectorParameter } = experimental

const USAGE = `usage: node examples/handover-detector.js [--threshold THRESHOLD] model audio

Detect handovers in a mono WAV file using a local handover model.

positional arguments:
  model                  Path to a handover .aicmodel file
  audio                  Path to a mono WAV file

options:
  --threshold THRESHOLD  Detection threshold (0.0 to 1.0)`

function main() {
  const { values, positionals } = parseArgs({
    options: { threshold: { type: 'string' }, help: { type: 'boolean', short: 'h' } },
    allowPositionals: true,
  })
  if (values.help) {
    console.log(USAGE)
    return
  }
  if (positionals.length !== 2) {
    console.error(USAGE)
    process.exit(2)
  }
  const [modelPath, audioPath] = positionals

  const { channels, sampleRate } = readWav(audioPath)
  if (channels.length !== 1) {
    console.error(`${USAGE}\nerror: audio must be mono`)
    process.exit(2)
  }
  const [audio] = channels

  const licenseKey = process.env.AIC_SDK_LICENSE
  if (licenseKey === undefined) {
    throw new Error('AIC_SDK_LICENSE is not set')
  }

  const model = Model.fromFile(modelPath)
  const blockSize = model.getOptimalBlockSize(sampleRate)
  const detector = new HandoverDetector(model, licenseKey)
  detector.initialize(sampleRate, blockSize)
  const context = detector.getContext()

  if (values.threshold !== undefined) {
    context.setParameter(HandoverDetectorParameter.Threshold, Number(values.threshold))
  }

  for (let start = 0; start < audio.length; start += blockSize) {
    let block = audio.subarray(start, start + blockSize)

    if (block.length < blockSize) {
      const padded = new Float32Array(blockSize)
      padded.set(block)
      block = padded
    }

    detector.process(block)
    if (context.isHandoverDetected()) {
      console.log(
        `Handover in block starting at ${(start / sampleRate).toFixed(3)}s ` +
          `(latest frame probability: ${context.getRawHandoverProbability().toFixed(3)})`,
      )
    }
  }

  context.reset() // Start a new independent stream without carrying over state.
  detector.terminateSession()
}

main()
