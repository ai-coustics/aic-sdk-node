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

/// Configurable voice activity detection parameters. Values can be changed during processing.
#[napi]
pub enum VadParameter {
  /// Controls how long the VAD continues reporting speech after speech stops.
  ///
  /// When the current block is above the threshold, `MinimumSpeechDuration` decides if the
  /// VAD reports speech. When it is not above the threshold, the VAD looks at the blocks
  /// processed in the last `speechHoldDuration * 2` seconds. It reports speech if at least
  /// 50% of them were above the threshold. This rule does not use the previous decision. If
  /// speech was shorter than the minimum speech duration, the VAD can therefore start to
  /// report speech after the speech ends.
  ///
  /// For example, if `speechHoldDuration` is 0.5 seconds, the VAD reports speech
  /// for 0.5 seconds after speech that lasted at least 0.5 seconds. After shorter speech, it
  /// reports speech for less time or not at all. Speech during this period counts in the 50%
  /// calculation and can extend the period.
  ///
  /// The effective duration is rounded to the nearest model window length. `getParameter`
  /// returns the value that you set, not the rounded duration.
  ///
  /// Range: 0.0 to 300 times the model window length, in seconds. Default: model-specific.
  SpeechHoldDuration = 0,
  /// Controls the sensitivity of speech detection.
  ///
  /// A {@link Vad} with a dedicated VAD model outputs a speech probability for each
  /// processed audio block and compares it with this threshold.
  ///
  /// An {@link EnergyVadContext} detects speech from the energy left in the signal after
  /// enhancement, since enhancement suppresses non-speech components. The energy threshold
  /// is `10 ** -sensitivity`, so higher values detect quieter speech.
  ///
  /// Range: 0.0 to 1.0 for dedicated VAD models; 1.0 to 15.0 for the energy VAD.
  /// Default: model-specific.
  Sensitivity = 1,
  /// Controls how long speech must be present before the VAD reports speech. Only consecutive
  /// blocks above the threshold count. The VAD can still report shorter speech after it ends,
  /// see `SpeechHoldDuration`.
  ///
  /// The effective duration is rounded to the nearest model window length. `getParameter`
  /// returns the value that you set, not the rounded duration.
  ///
  /// Range: 0.0 to 1.0 seconds. Default: model-specific.
  MinimumSpeechDuration = 2,
}

impl From<VadParameter> for aic_sdk::VadParameter {
  fn from(parameter: VadParameter) -> Self {
    match parameter {
      VadParameter::SpeechHoldDuration => Self::SpeechHoldDuration,
      VadParameter::Sensitivity => Self::Sensitivity,
      VadParameter::MinimumSpeechDuration => Self::MinimumSpeechDuration,
    }
  }
}

/// Detects speech using a dedicated VAD model.
///
/// Enhancement models provide energy-based detection through
/// {@link Enhancer#getEnergyVadContext} instead.
///
/// Call {@link Vad#initialize}, then pass mono audio to {@link Vad#process}.
/// Processing leaves the audio unmodified and updates the prediction, which can be read
/// through a {@link VadContext}.
///
/// When using enhancement and detection together, pass the original input to the VAD
/// before calling {@link Enhancer#process}. Enhanced audio changes the signal seen by
/// the VAD and adds the enhancer's audio delay to the prediction delay.
#[napi(custom_finalize)]
pub struct Vad {
  // Only the JavaScript thread accesses this slot. Async classes use a shared, locked slot.
  slot: DisposableSlot<aic_sdk::Vad<'static>>,
}

impl ObjectFinalize for Vad {
  fn finalize(mut self, env: Env) -> Result<()> {
    // A no-op if `dispose()` already ran.
    self.slot.release(env);
    Ok(())
  }
}

#[napi]
impl Vad {
  /// Creates a new voice activity detector.
  ///
  /// Construction is synchronous and throws if creation fails. Call
  /// {@link Vad#initialize} before processing audio.
  ///
  /// @param model - Dedicated VAD model. Other model types are rejected; for an enhancement
  ///   model, use {@link Enhancer#getEnergyVadContext}.
  /// @param licenseKey - SDK license key from <https://developers.ai-coustics.com>.
  /// @param otelConfig - Optional telemetry configuration. When omitted, telemetry follows
  ///   the runtime environment.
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
      Some(config) => aic_sdk::Vad::with_otel_config(model_inner, &license_key, &config.into()),
      None => aic_sdk::Vad::new(model_inner, &license_key),
    };
    let inner = map_err(inner)?;

    Ok(Self {
      slot: DisposableSlot::new(env, inner, "Vad", mem::ENHANCER_BYTES),
    })
  }

  /// Destroys the native VAD and releases its telemetry session.
  ///
  /// Use this for cleanup at a specific point instead of waiting for garbage collection.
  /// After disposal, all methods except `dispose()` fail. Repeated disposal has no effect.
  #[napi]
  pub fn dispose(&mut self, env: Env) {
    self.slot.release(env);
  }

  /// Configures the VAD for the given audio format.
  ///
  /// Call this method before processing audio. Use {@link Model#getOptimalSampleRate} and
  /// {@link Model#getOptimalBlockSize} for the most frequent prediction updates.
  /// This method allocates memory; avoid calling it from audio processing callbacks.
  ///
  /// If initialization fails, the VAD is left uninitialized. A successful
  /// initialization must be completed before processing audio again.
  ///
  /// Successful reinitialization clears the audio buffers, model state, and published predictions.
  /// The configured VAD parameters are retained.
  ///
  /// @param sampleRate - Audio sample rate in Hz.
  /// @param blockSize - Number of mono samples per block.
  /// @param variableBlockSize - Allow blocks shorter than `blockSize`. Defaults to `false`.
  ///   Variable block sizes can add buffering latency. Larger blocks are always rejected.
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

  /// Processes a mono audio block and updates the VAD prediction without modifying the input.
  ///
  /// Call {@link Vad#initialize} first. The block must contain exactly `blockSize` samples,
  /// or at most `blockSize` if `variableBlockSize` is enabled.
  #[napi]
  pub fn process(&mut self, audio: Float32Array) -> Result<()> {
    // Borrow the typed-array contents without copying or modifying them.
    map_err(self.slot.get_mut()?.process(&audio))
  }

  /// Creates a handle for reading predictions and controlling this VAD.
  ///
  /// Each call returns an independent handle to the same VAD.
  #[napi]
  pub fn get_context(&self) -> Result<VadContext> {
    Ok(VadContext {
      inner: self.slot.get()?.context(),
    })
  }

  /// Terminates the telemetry session associated with this VAD.
  ///
  /// Once termination is handled, the VAD can no longer process audio.
  /// The session also ends when the native object is destroyed. Use this method when
  /// termination must be requested at a specific lifecycle event.
  ///
  /// This method may block. Avoid calling it from audio processing callbacks.
  /// If another session is still active, termination can complete asynchronously.
  #[napi]
  pub fn terminate_session(&mut self) -> Result<()> {
    self.slot.get_mut()?.terminate_session();
    Ok(())
  }
}

/// Control handle for a {@link Vad}.
///
/// Every method may be called while audio is being processed. If the backing VAD is
/// released the prediction stops updating, but this handle stays valid.
#[napi]
pub struct VadContext {
  pub(crate) inner: aic_sdk::VadContext,
}

#[napi]
impl VadContext {
  /// Sets a VAD parameter. Throws if the value is out of range.
  #[napi]
  pub fn set_parameter(&self, parameter: VadParameter, value: f64) -> Result<()> {
    map_err(self.inner.set_parameter(parameter.into(), value as f32))
  }

  /// Returns the current value of a VAD parameter.
  #[napi]
  pub fn get_parameter(&self, parameter: VadParameter) -> f64 {
    self.inner.parameter(parameter.into()).into()
  }

  /// Returns whether speech is currently detected.
  ///
  /// The decision lags its input by {@link VadContext#getPredictionDelay} samples, and
  /// stops updating if the backing VAD stops being processed.
  #[napi]
  pub fn is_speech_detected(&self) -> bool {
    self.inner.is_speech_detected()
  }

  /// Returns the model's speech probability in the range 0.0 to 1.0.
  ///
  /// This value excludes speech hold, sensitivity thresholding and minimum speech duration.
  /// Use it to implement custom detection logic. The prediction delay reported by
  /// {@link VadContext#getPredictionDelay} also applies to this value.
  #[napi]
  pub fn get_raw_vad_probability(&self) -> f64 {
    self.inner.raw_vad_probability().into()
  }

  /// Returns the prediction delay in samples at the configured sample rate.
  ///
  /// Includes input buffering, STFT and model processing. Non-optimal or variable block
  /// sizes can add buffering latency. Convert to milliseconds with
  /// `delaySamples * 1000 / sampleRate`.
  ///
  /// Use this delay to align speech decisions with the input audio. It is independent of
  /// an enhancer's audio delay; VAD processing does not delay or modify the audio.
  #[napi]
  pub fn get_prediction_delay(&self) -> u32 {
    self.inner.prediction_delay() as u32
  }

  /// Clears published predictions immediately and requests a stream, model, and
  /// VAD reset before the next processing call.
  ///
  /// Reset does not wait for or cancel an in-flight processing call. That call may
  /// publish pre-reset predictions after reset returns. Ignore those predictions until
  /// a subsequent processing call has handled the reset and completed.
  ///
  /// For a clean stream boundary when interrupting or seeking, stop submitting audio,
  /// wait for in-flight processing to finish, reset, and then resume processing.
  /// The VAD stays initialized and retains its configured settings.
  #[napi]
  pub fn reset(&self) {
    self.inner.reset()
  }

  /// Replaces the bearer token on the running VAD.
  ///
  /// Use this to refresh a JWT without recreating the instance. Both the original license
  /// key and the new token must be JWTs. If this call fails, the previous token remains active.
  ///
  /// A successful call validates the token's format and applies it immediately. Backend
  /// acceptance is checked later. If the backend rejects the token, the SDK retries with
  /// backoff; processing is eventually disabled if no accepted token arrives in time.
  /// Supply a valid token to recover the session.
  ///
  /// This method allocates memory and takes a mutex. Avoid calling it from audio processing callbacks.
  #[napi]
  pub fn update_bearer_token(&self, token: String) -> Result<()> {
    map_err(self.inner.update_bearer_token(&token))
  }
}
