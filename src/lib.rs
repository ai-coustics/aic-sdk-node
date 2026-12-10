#![deny(clippy::all)]

//! Node.js bindings for the ai-coustics SDK.
//!
//! The napi-rs classes wrap the Rust SDK's model, processing, VAD and analysis types.
//! Native objects are released through explicit disposal or JavaScript finalization.

use napi_derive::napi;

mod analyzer;
mod disposable_slot;
mod energy_vad;
mod enhancer;
mod enhancer_async;
mod error;
mod experimental;
mod mem;
mod model;
mod vad;
mod vad_async;

pub use analyzer::*;
pub use energy_vad::*;
pub use enhancer::*;
pub use enhancer_async::*;
pub use model::*;
pub use vad::*;
pub use vad_async::*;

unsafe extern "C" {
  /// Identifies the calling wrapper to the SDK. Exported by libaic, which keeps only the
  /// first ID it receives. The Rust SDK no longer exposes it.
  safe fn aic_set_sdk_wrapper_id(id: u32);
}

/// Telemetry ID assigned to this binding. Must match `SdkWrapper::NodeJs` in
/// `aic-sdk-telemetry`.
const SDK_WRAPPER_ID_NODE: u32 = 4;

/// Sets the Node telemetry ID unless an embedding wrapper has already set one.
///
/// The upstream `OnceLock` accepts only the first write. Call this before delegating to
/// an SDK constructor, which would otherwise set the Rust wrapper ID (2).
/// Delaying this until construction lets embedders call [`set_sdk_id`] after module load.
pub(crate) fn claim_sdk_id() {
  aic_set_sdk_wrapper_id(SDK_WRAPPER_ID_NODE);
}

/// Overrides the telemetry wrapper ID. Internal only, for ai-coustics wrappers embedding
/// this package (e.g. the LiveKit plugin): call before constructing any `Enhancer`, `Vad`
/// or `Analyzer`, whose constructors otherwise claim the ID for this SDK. The ID can only
/// be set once per process; later writes are silently discarded.
#[napi(js_name = "_setSdkId")]
pub fn set_sdk_id(id: u32) {
  aic_set_sdk_wrapper_id(id);
}

/// Returns the version of the underlying native SDK.
///
/// This may differ from the Node.js package version.
#[napi]
pub fn get_version() -> String {
  aic_sdk::get_sdk_version().to_owned()
}

/// Returns the model file format version supported by this SDK.
#[napi]
pub fn get_compatible_model_version() -> u32 {
  aic_sdk::get_compatible_model_version()
}
