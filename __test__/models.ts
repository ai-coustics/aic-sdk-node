import { fileURLToPath } from 'node:url'
import path from 'node:path'

const currentDir = path.dirname(fileURLToPath(import.meta.url))

/** Where `scripts/fetch-test-models.mjs` puts the downloaded fixtures. */
export const TEST_DATA_DIR = path.join(currentDir, 'data')

export interface TestModel {
  /** Model id as listed in the manifest. */
  id: string
}

/**
 * Model fixtures the end-to-end tests run against.
 *
 * `scripts/fetch-test-models.mjs` resolves these through `Model.download()`, which
 * fetches the manifest and selects the latest compatible model version. The model file
 * format version is tied to the SDK version, so `getCompatibleModelVersion()` reports
 * the version the built addon expects, and the `sdk expects the model version the
 * fixtures are published under` test asserts the fixtures still match it.
 */
export const TEST_MODELS = {
  enhancement: { id: 'quail-vf-2.3-s-16khz' },
  vad: { id: 'vad-ms-2.1-xxs-16khz' },
  analysis: { id: 'tyto-1.2-l-16khz' },
  handover: { id: 'handover-1.0-s-16khz' },
} satisfies Record<string, TestModel>

/** The model file format version the built addon expects. */
export const TEST_MODEL_VERSION = 9
