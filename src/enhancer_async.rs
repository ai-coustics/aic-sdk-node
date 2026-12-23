use crate::{
  claim_sdk_id,
  disposable_slot::{DisposableSlot, lock},
  energy_vad::EnergyVadContext,
  enhancer::{EnhancerContext, OtelConfig, audio_config},
  error::{Result, map_err},
  mem,
  model::Model,
};

use napi::{
  Env, Task,
  bindgen_prelude::{AsyncTask, Float32Array, ObjectFinalize},
};
use napi_derive::napi;
use std::sync::{Arc, Mutex};

/// Speech enhancement for use in async applications.
///
/// Initialization, processing and context creation run on Node's libuv thread pool and
/// return promises. Construction and disposal are synchronous.
///
/// Use {@link Enhancer} when processing should run on the calling thread.
///
/// ### Threading
///
/// Use one instance per stream and await each operation before submitting the next.
/// Concurrent calls on one instance are not guaranteed to execute in submission order.
/// Use separate instances to process multiple streams concurrently.
///
/// The libuv pool defaults to four threads and is shared with filesystem, DNS and crypto
/// work. Set `UV_THREADPOOL_SIZE` before starting Node to change its size.
/// `AIC_NUM_THREADS` does not apply to these bindings.
#[napi(custom_finalize)]
pub struct EnhancerAsync {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
}

impl ObjectFinalize for EnhancerAsync {
  fn finalize(self, env: Env) -> Result<()> {
    // Release the object and V8 memory estimate only for the last shared handle.
    // A pending task can retain the slot beyond finalization; see `DisposableSlot`.
    // `release` has no effect if the object was already disposed.
    if Arc::strong_count(&self.slot) == 1 {
      lock(&self.slot).release(env);
    }
    Ok(())
  }
}

#[napi]
impl EnhancerAsync {
  /// Creates a new async speech enhancer.
  ///
  /// Construction is synchronous and throws if creation fails. Await
  /// {@link EnhancerAsync#initialize} or {@link EnhancerAsync#withConfig} before processing audio.
  ///
  /// @param model - Enhancement or bypass model. Other model types are rejected.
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
      Some(config) => {
        aic_sdk::Enhancer::with_otel_config(model_inner, &license_key, &config.into())
      }
      None => aic_sdk::Enhancer::new(model_inner, &license_key),
    };
    let inner = map_err(inner)?;

    Ok(Self {
      slot: Arc::new(Mutex::new(DisposableSlot::new(
        env,
        inner,
        "EnhancerAsync",
        mem::ENHANCER_BYTES,
      ))),
    })
  }

  /// Destroys the native enhancer and releases its telemetry session.
  ///
  /// Use this for cleanup at a specific point instead of waiting for garbage collection.
  /// After disposal, all methods except `dispose()` fail. Repeated disposal has no effect.
  ///
  /// This call blocks the calling thread while a worker holds the instance lock.
  /// Queued work that acquires the lock after disposal rejects its promise.
  #[napi]
  pub fn dispose(&self, env: Env) {
    lock(&self.slot).release(env);
  }

  /// Initializes the enhancer and returns a promise for a handle to the initialized instance.
  ///
  /// Uses the same configuration as {@link EnhancerAsync#initialize}. The returned handle and
  /// this object share the same native instance; disposing either invalidates both.
  ///
  /// If the promise rejects, the native instance stays alive until garbage collection. Call
  /// {@link EnhancerAsync#dispose} to release it immediately.
  ///
  /// ```javascript
  /// const enhancer = new EnhancerAsync(model, licenseKey)
  /// try {
  ///   await enhancer.withConfig(sampleRate, blockSize)
  /// } catch (error) {
  ///   enhancer.dispose()
  ///   throw error
  /// }
  /// ```
  #[napi(ts_return_type = "Promise<EnhancerAsync>")]
  pub fn with_config(
    &self,
    sample_rate: u32,
    block_size: u32,
    variable_block_size: Option<bool>,
  ) -> AsyncTask<EnhancerWithConfigTask> {
    AsyncTask::new(EnhancerWithConfigTask {
      slot: self.slot.clone(),
      config: audio_config(sample_rate, block_size, variable_block_size),
    })
  }

  /// Configures the enhancer for the given audio format.
  ///
  /// Await this method before processing audio. Use {@link Model#getOptimalSampleRate} and
  /// {@link Model#getOptimalBlockSize} for the lowest delay.
  /// Initialization allocates memory and runs on a libuv worker thread. See
  /// {@link Enhancer#initialize} for the effects of failed and repeated initialization.
  ///
  /// @param sampleRate - Audio sample rate in Hz.
  /// @param blockSize - Number of mono samples per block.
  /// @param variableBlockSize - Allow blocks shorter than `blockSize`. Defaults to `false`.
  ///   Variable block sizes can add buffering latency. Larger blocks are always rejected.
  #[napi(ts_return_type = "Promise<void>")]
  pub fn initialize(
    &self,
    sample_rate: u32,
    block_size: u32,
    variable_block_size: Option<bool>,
  ) -> AsyncTask<EnhancerInitializeTask> {
    AsyncTask::new(EnhancerInitializeTask {
      slot: self.slot.clone(),
      config: audio_config(sample_rate, block_size, variable_block_size),
    })
  }

  /// Enhances a mono audio block and returns a promise for the enhanced samples.
  ///
  /// The input is copied before work is queued and remains unmodified. The promise
  /// resolves to a new `Float32Array` containing the enhanced samples.
  ///
  /// The instance must be initialized first. The block must contain exactly `blockSize`
  /// samples, or at most `blockSize` if `variableBlockSize` is enabled.
  /// Await each call before submitting the next block.
  ///
  /// ```javascript
  /// const enhanced = await enhancer.process(block)
  /// ```
  // Specify ArrayBuffer so the result is assignable to a variable inferred from
  // `new Float32Array(n)`. The returned buffer is never a SharedArrayBuffer.
  #[napi(ts_return_type = "Promise<Float32Array<ArrayBuffer>>")]
  pub fn process(&self, audio: Float32Array) -> AsyncTask<EnhancerProcessTask> {
    AsyncTask::new(EnhancerProcessTask {
      slot: self.slot.clone(),
      // Copy on the JavaScript thread so the worker owns its input.
      audio: audio.to_vec(),
    })
  }

  /// Returns a promise for an {@link EnhancerContext} to control this enhancer.
  ///
  /// Context creation runs on a worker thread because it may wait for processing to
  /// release the instance lock. The returned context's methods are synchronous and can
  /// be called while audio is being processed.
  #[napi(ts_return_type = "Promise<EnhancerContext>")]
  pub fn get_context(&self) -> AsyncTask<EnhancerContextTask> {
    AsyncTask::new(EnhancerContextTask {
      slot: self.slot.clone(),
    })
  }

  /// Returns a promise for an {@link EnergyVadContext} for energy-based speech detection.
  ///
  /// Context creation runs on a worker thread because it may wait for processing to
  /// release the instance lock. The returned context's methods are synchronous and can
  /// be called while audio is being processed.
  ///
  /// See {@link Enhancer#getEnergyVadContext} for details.
  #[napi(ts_return_type = "Promise<EnergyVadContext>")]
  pub fn get_energy_vad_context(&self) -> AsyncTask<EnhancerEnergyVadContextTask> {
    AsyncTask::new(EnhancerEnergyVadContextTask {
      slot: self.slot.clone(),
    })
  }

  /// Terminates the telemetry session associated with this enhancer.
  ///
  /// Once termination is handled, the enhancer can no longer process audio.
  /// The session also ends when the native object is destroyed. Use this method when
  /// termination must be requested at a specific lifecycle event.
  ///
  /// Termination runs on a libuv worker thread because it may block.
  /// If another session is still active, termination can complete asynchronously.
  #[napi(ts_return_type = "Promise<void>")]
  pub fn terminate_session(&self) -> AsyncTask<EnhancerTerminateTask> {
    AsyncTask::new(EnhancerTerminateTask {
      slot: self.slot.clone(),
    })
  }
}

pub struct EnhancerWithConfigTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
  config: aic_sdk::AudioConfig,
}

impl Task for EnhancerWithConfigTask {
  type Output = ();
  type JsValue = EnhancerAsync;

  fn compute(&mut self) -> Result<()> {
    map_err(lock(&self.slot).get_mut()?.initialize(&self.config))
  }

  fn resolve(&mut self, _env: Env, _: ()) -> Result<EnhancerAsync> {
    // The returned handle shares the native instance and its existing memory report.
    // If disposal occurred during initialization, this handle is also disposed.
    Ok(EnhancerAsync {
      slot: self.slot.clone(),
    })
  }
}

pub struct EnhancerInitializeTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
  config: aic_sdk::AudioConfig,
}

impl Task for EnhancerInitializeTask {
  type Output = ();
  type JsValue = ();

  fn compute(&mut self) -> Result<()> {
    map_err(lock(&self.slot).get_mut()?.initialize(&self.config))
  }

  fn resolve(&mut self, _env: Env, _: ()) -> Result<()> {
    Ok(())
  }
}

pub struct EnhancerProcessTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
  audio: Vec<f32>,
}

impl Task for EnhancerProcessTask {
  type Output = Vec<f32>;
  type JsValue = Float32Array;

  fn compute(&mut self) -> Result<Vec<f32>> {
    // Transfer the task buffer to `resolve` without another allocation.
    let mut audio = std::mem::take(&mut self.audio);
    map_err(lock(&self.slot).get_mut()?.process(&mut audio))?;

    Ok(audio)
  }

  fn resolve(&mut self, _env: Env, audio: Vec<f32>) -> Result<Float32Array> {
    // Transfer the allocation to V8 as an external ArrayBuffer without copying.
    Ok(Float32Array::new(audio))
  }
}

pub struct EnhancerContextTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
}

impl Task for EnhancerContextTask {
  type Output = aic_sdk::EnhancerContext;
  type JsValue = EnhancerContext;

  fn compute(&mut self) -> Result<aic_sdk::EnhancerContext> {
    Ok(lock(&self.slot).get()?.context())
  }

  fn resolve(&mut self, _env: Env, context: aic_sdk::EnhancerContext) -> Result<EnhancerContext> {
    Ok(EnhancerContext { inner: context })
  }
}

pub struct EnhancerEnergyVadContextTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
}

impl Task for EnhancerEnergyVadContextTask {
  type Output = aic_sdk::EnergyVadContext;
  type JsValue = EnergyVadContext;

  fn compute(&mut self) -> Result<aic_sdk::EnergyVadContext> {
    Ok(lock(&self.slot).get()?.energy_vad_context())
  }

  fn resolve(&mut self, _env: Env, context: aic_sdk::EnergyVadContext) -> Result<EnergyVadContext> {
    Ok(EnergyVadContext { inner: context })
  }
}

pub struct EnhancerTerminateTask {
  slot: Arc<Mutex<DisposableSlot<aic_sdk::Enhancer<'static>>>>,
}

impl Task for EnhancerTerminateTask {
  type Output = ();
  type JsValue = ();

  fn compute(&mut self) -> Result<()> {
    lock(&self.slot).get_mut()?.terminate_session();
    Ok(())
  }

  fn resolve(&mut self, _env: Env, _: ()) -> Result<()> {
    Ok(())
  }
}
