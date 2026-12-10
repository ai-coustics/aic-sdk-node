use crate::{
  claim_sdk_id,
  disposable_slot::DisposableSlot,
  enhancer::{OtelConfig, audio_config},
  error::{Result, map_err},
  mem,
  model::Model,
};

use napi::{Env, bindgen_prelude::Float32Array, bindgen_prelude::ObjectFinalize};
use napi_derive::napi;

/// Configurable parameters for handover detection.
#[napi(namespace = "experimental")]
pub enum HandoverDetectorParameter {
  /// Probability threshold for handover detection.
  ///
  /// A frame qualifies when its probability is greater than or equal to this value.
  /// Consecutive qualifying frames must reach the model's fixed minimum detection
  /// duration. Further qualifying frames do not produce another detection until
  /// a frame no longer meets the threshold.
  ///
  /// Changes take effect on the next processing call without clearing the accumulated
  /// detection duration.
  ///
  /// Range: 0.0 to 1.0, inclusive. NaN and infinity are not accepted.
  ///
  /// Default: model-specific
  Threshold = 0,
}

impl From<HandoverDetectorParameter> for aic_sdk::experimental::HandoverDetectorParameter {
  fn from(parameter: HandoverDetectorParameter) -> Self {
    match parameter {
      HandoverDetectorParameter::Threshold => Self::Threshold,
    }
  }
}

/// Handover detector backed by a handover model.
///
/// Feed mono audio to process() and read predictions through getContext(). The audio is not
/// modified; processing only updates the detector's prediction.
///
/// ```javascript
/// const { HandoverDetector } = require('@ai-coustics/aic-sdk').experimental
///
/// const model = Model.fromFile('/path/to/handover_detector_model.aicmodel')
/// const sampleRate = model.getOptimalSampleRate()
/// const blockSize = model.getOptimalBlockSize(sampleRate)
/// const handoverDetector = new HandoverDetector(model, licenseKey)
/// handoverDetector.initialize(sampleRate, blockSize)
/// const handoverDetectorContext = handoverDetector.getContext()
/// const audio = new Float32Array(blockSize)
/// handoverDetector.process(audio)
/// console.log(handoverDetectorContext.isHandoverDetected())
/// ```
#[napi(namespace = "experimental", custom_finalize)]
pub struct HandoverDetector {
  slot: DisposableSlot<aic_sdk::experimental::HandoverDetector<'static>>,
}

impl ObjectFinalize for HandoverDetector {
  fn finalize(mut self, env: Env) -> Result<()> {
    // A no-op if `dispose()` already ran.
    self.slot.release(env);
    Ok(())
  }
}

#[napi(namespace = "experimental")]
impl HandoverDetector {
  /// Creates a handover detector.
  ///
  /// The model must be a handover model, such as handover-1.0-s-16khz.
  /// Other model types throw an error.
  ///
  /// Call initialize() before processing audio.
  ///
  /// @param model - A loaded handover model
  /// @param licenseKey - License key for the ai-coustics SDK
  /// @param otelConfig - Optional per-instance OpenTelemetry configuration
  #[napi(constructor)]
  pub fn new(
    env: Env,
    model: &Model,
    license_key: String,
    otel_config: Option<OtelConfig>,
  ) -> Result<Self> {
    let model_inner = model.inner()?;
    claim_sdk_id();
    let inner = match otel_config {
      Some(config) => aic_sdk::experimental::HandoverDetector::with_otel_config(
        model_inner,
        &license_key,
        &config.into(),
      ),
      None => aic_sdk::experimental::HandoverDetector::new(model_inner, &license_key),
    };
    let inner = map_err(inner)?;

    Ok(Self {
      slot: DisposableSlot::new(env, inner, "HandoverDetector", mem::ENHANCER_BYTES),
    })
  }

  /// Destroys the native handover detector and releases its telemetry session.
  ///
  /// Use this for cleanup at a specific point instead of waiting for garbage collection.
  /// After disposal, all methods except `dispose()` fail. Repeated disposal has no effect.
  #[napi]
  pub fn dispose(&mut self, env: Env) {
    self.slot.release(env);
  }

  /// Configures the handover detector for a sample rate and block size.
  ///
  /// This function must be called before processing any audio.
  ///
  /// If initialization fails, the detector is left uninitialized. A successful
  /// initialization must be completed before processing audio again.
  ///
  /// Successful reinitialization clears the audio buffers, model state, and published predictions.
  /// The configured detection threshold is retained.
  ///
  /// For the most frequent prediction updates, use `Model.getOptimalSampleRate()` and
  /// `Model.getOptimalBlockSize()`.
  ///
  /// @param sampleRate - Audio sample rate in Hz.
  /// @param blockSize - Number of mono samples per block.
  /// @param variableBlockSize - Allow blocks shorter than `blockSize`. Defaults to `false`.
  ///
  /// Warning: This method allocates memory and is not real-time safe.
  #[napi]
  pub fn initialize(
    &mut self,
    sample_rate: u32,
    block_size: u32,
    variable_block_size: Option<bool>,
  ) -> Result<()> {
    map_err(self.slot.get_mut()?.initialize(&audio_config(
      sample_rate,
      block_size,
      variable_block_size,
    )))
  }

  /// Processes mono float32 audio without modifying it.
  ///
  /// The input is left unchanged, and the method returns `undefined`.
  ///
  /// Do not modify the input array from another thread until this call returns.
  ///
  /// Read the result through getContext().
  ///
  /// The block length must match `blockSize` from initialization, or if
  /// `variableBlockSize` was enabled, must be less than or equal to `blockSize`.
  ///
  /// @throws If the detector has not been initialized.
  /// @throws If the block size does not match the configuration.
  /// @throws If authorization or usage reporting fails, or the session was terminated.
  /// @throws If an internal SDK error occurred. This is a bug.
  ///   Consider reporting the error to the ai-coustics team.
  #[napi]
  pub fn process(&mut self, audio: Float32Array) -> Result<()> {
    // Borrow the typed-array contents without copying or modifying them.
    map_err(self.slot.get_mut()?.process(&audio))
  }

  /// Returns a context for reading predictions and controlling the handover detector.
  #[napi]
  pub fn get_context(&self) -> Result<HandoverDetectorContext> {
    Ok(HandoverDetectorContext {
      inner: self.slot.get()?.context(),
    })
  }

  /// Terminates the telemetry session associated with this handover detector.
  ///
  /// Once the request has been handled, the handover detector is no longer allowed to process audio.
  ///
  /// This method is meant to be used in lifecycle management events.
  /// A telemetry session is automatically stopped when a handover detector is destroyed.
  ///
  /// JavaScript's garbage collection may delay object deallocation. Use this method to
  /// terminate the session explicitly without waiting for deallocation.
  ///
  /// This method blocks until the telemetry session is terminated, unless another
  /// session is still alive. In that case, this method returns early and termination
  /// happens asynchronously. The wait depends on all active SDK telemetry sessions,
  /// including sessions belonging to other processor types.
  ///
  /// After termination, processing cannot be restarted. Create a new handover detector to process audio again.
  ///
  /// Warning: This method is not real-time safe. It may block until the session is terminated.
  /// Avoid calling it from audio threads.
  #[napi]
  pub fn terminate_session(&mut self) -> Result<()> {
    self.slot.get_mut()?.terminate_session();
    Ok(())
  }
}

/// Control handle for a `HandoverDetector`.
///
/// Create one with HandoverDetector.getContext().
///
/// Contexts created by the same HandoverDetector reference the same detector. They can be used
/// while audio is being processed. A context may outlive its detector,
/// but no new predictions are produced after the detector is destroyed.
#[napi(namespace = "experimental")]
pub struct HandoverDetectorContext {
  inner: aic_sdk::experimental::HandoverDetectorContext,
}

#[napi(namespace = "experimental")]
impl HandoverDetectorContext {
  /// Reports and consumes any pending handover detection.
  ///
  /// Detections remain pending across processing calls until read or reset. Multiple
  /// detections before a read produce one `true` result. Reading atomically clears
  /// the pending detection, including for other contexts sharing this detector.
  /// The initial value is `false`. Resetting or reinitializing the detector clears detected events.
  ///
  /// If the backing detector stops being processed or is destroyed, the context stops
  /// receiving new predictions. Any pending detection remains available until read or reset.
  ///
  /// The prediction lags its input by getPredictionDelay() samples. The model's
  /// minimum detection duration adds a further wait before detection.
  /// A `true` result indicates at least one event occurred, without an event count or timestamp.
  #[napi]
  pub fn is_handover_detected(&self) -> bool {
    self.inner.is_handover_detected()
  }

  /// Returns the last completed model frame's raw handover probability.
  ///
  /// The prediction is initially 0.0. It is updated as audio is processed through
  /// HandoverDetector.process(). Resetting or reinitializing the detector clears the prediction.
  /// Calls completing no model frames leave it unchanged.
  ///
  /// In contrast to isHandoverDetected(), this value is the model's direct prediction,
  /// without thresholding or duration checks. It is not averaged or clamped.
  /// A low value can accompany a `true` detection result if a frame in this or an earlier
  /// processing call detected a handover.
  ///
  /// The prediction lags its input by getPredictionDelay() samples; the minimum
  /// detection duration does not affect the raw probability.
  ///
  /// If the backing detector stops being processed or is destroyed, the context stops
  /// receiving new predictions. Its last prediction remains available until reset.
  #[napi]
  pub fn get_raw_handover_probability(&self) -> f64 {
    self.inner.raw_handover_probability().into()
  }

  /// Modifies a handover detector parameter.
  ///
  /// @param parameter - Parameter to modify
  /// @param value - New parameter value
  /// @throws If the parameter value is out of range.
  #[napi]
  pub fn set_parameter(&self, parameter: HandoverDetectorParameter, value: f64) -> Result<()> {
    map_err(self.inner.set_parameter(parameter.into(), value as f32))
  }

  /// Retrieves the current value of a handover detector parameter.
  #[napi]
  pub fn get_parameter(&self, parameter: HandoverDetectorParameter) -> f64 {
    self.inner.parameter(parameter.into()).into()
  }

  /// Returns the handover prediction delay in samples for the current audio configuration.
  ///
  /// This value includes input reblocking, STFT, and model lookahead. The model's
  /// minimum detection duration additionally affects decision timing and is not
  /// included in this value. The detection result combines all events in a processing
  /// call and does not provide an exact event timestamp within the block.
  ///
  /// This delay is not applied to the audio: HandoverDetector.process() leaves
  /// its input buffer untouched.
  ///
  /// Delay behavior:
  /// - Before initialization: Returns the base processing delay using the model's
  ///   optimal block size at its native sample rate
  /// - After initialization: Returns the prediction delay at the initialized
  ///   sample rate, including input-buffering latency for the configured block size
  ///
  /// Important: After initialization, the delay value is expressed in samples at the sample rate
  /// configured during HandoverDetector.initialize(). To convert to time units:
  /// `delayMs = (delaySamples * 1000) / sampleRate`
  ///
  /// Note: Using a block size different from the optimal value returned by
  /// Model.getOptimalBlockSize(), or enabling variable block sizes, can add
  /// input-buffering latency before a new prediction is published. That latency is
  /// included in the reported delay.
  ///
  /// @returns The delay in samples.
  #[napi]
  pub fn get_prediction_delay(&self) -> u32 {
    self.inner.prediction_delay() as u32
  }

  /// Clears published predictions immediately and requests a stream, model, and
  /// detector reset before the next processing call.
  ///
  /// Reset does not wait for or cancel an in-flight processing call. That call may
  /// publish pre-reset predictions after reset returns. Ignore those predictions until
  /// a subsequent processing call has handled the reset and completed.
  ///
  /// For a clean stream boundary when interrupting or seeking, stop submitting audio,
  /// wait for in-flight processing to finish, reset, and then resume processing.
  /// The handover detector stays initialized and retains its configured settings.
  #[napi]
  pub fn reset(&self) {
    self.inner.reset()
  }

  /// Replaces the bearer token on a running handover detector.
  ///
  /// Use this when your license key is a JWT and needs to be refreshed
  /// before it expires. Calling this with a renewed token lets you stay authenticated
  /// without tearing down and recreating the handover detector: audio processing continues
  /// uninterrupted, the context handle stays valid, and the new token is used for all
  /// subsequent authentication against the ai-coustics backend.
  ///
  /// In-place updates are only supported when both the originally configured key and the
  /// new token are JWTs. Other license types cannot be swapped in this way.
  ///
  /// On any error the call is a no-op: the previously active token stays in use and
  /// the telemetry session is unaffected (no backoff, no interruption to processing).
  ///
  /// On success the swap is applied immediately and is **not** gated on backend
  /// acceptance. The token is validated locally for format only; if the backend later
  /// rejects it (e.g. expired or revoked), the SDK retries it under backoff rather than
  /// rolling back to the prior token, and audio processing is eventually disabled if no
  /// accepted token arrives in time. Supplying a known-good token via this call during
  /// that window recovers the session.
  ///
  /// Safe to call concurrently with HandoverDetector.process() on the originating handover detector.
  ///
  /// @param token - The new JWT to install.
  /// @throws If either the original or new token is not a JWT.
  /// @throws If the token could not be parsed, or contains null bytes.
  ///
  /// Warning: This method is not real-time safe. It locks a mutex and allocates memory.
  /// Avoid calling it from audio threads.
  #[napi]
  pub fn update_bearer_token(&self, token: String) -> Result<()> {
    map_err(self.inner.update_bearer_token(&token))
  }
}
