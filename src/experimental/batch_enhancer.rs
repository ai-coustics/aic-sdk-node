use super::BatchEnhancerStream;
use crate::{
  claim_sdk_id,
  enhancer::{OtelConfig, audio_config},
  error::{JsAicError, Result, disposed_error, map_err},
  mem,
  model::Model,
};

use napi::{
  Env, Status,
  bindgen_prelude::{ObjectFinalize, Reference},
};
use napi_derive::napi;
use std::{
  sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
    mpsc,
  },
  time::Duration,
};
use tokio::time::Instant;

/// Where a `BatchEnhancer` runs its model.
#[napi(namespace = "experimental")]
pub enum Backend {
  /// On the CPU, single-threaded.
  ///
  /// Multiple batch enhancers can be created to batch process audio in
  /// different threads/cores, or to switch between different enhancement
  /// models at runtime.
  Cpu = 0,
  /// On an NVIDIA GPU.
  ///
  /// Requires CUDA 13.0 or newer (driver R580+).
  ///
  /// The enhancer uses the GPU device associated with CUDA ordinal 0. Device
  /// selection can be controlled by setting the `CUDA_VISIBLE_DEVICES` and
  /// `CUDA_DEVICE_ORDER` environment variables before the process is
  /// launched. Refer to the
  /// [CUDA documentation](https://docs.nvidia.com/cuda/cuda-programming-guide/05-appendices/environment-variables.html)
  /// for further details.
  ///
  /// cuBLAS and cuDNN are loaded when the enhancer is created. They must be on
  /// the dynamic loader's search path, for example through `LD_LIBRARY_PATH`.
  Cuda = 1,
}

impl From<Backend> for aic_sdk::experimental::Backend {
  fn from(backend: Backend) -> Self {
    match backend {
      Backend::Cpu => Self::Cpu,
      Backend::Cuda => Self::Cuda,
    }
  }
}

/// The enhancer while it runs.
struct Running {
  handle: aic_sdk::experimental::BatchEnhancerHandle<'static>,
  /// Disconnects once the batch task has ended and dropped the enhancer.
  done: mpsc::Receiver<()>,
}

/// Enhances many streams of audio at once.
///
/// The enhancer aggregates the audio submitted by its associated streams, constructs a batch with them,
/// and runs it through the model. This is more efficient than running an `Enhancer` for each stream separately.
///
/// The compute scales with the size of the batch. With an empty batch, the enhancer does not run the model at all.
/// Processing larger batches is generally more efficient than processing several smaller ones.
///
/// Audio configuration can be set separately for each stream.
/// Each stream submits one audio block at a time. The maximum length of that audio block is
/// determined by `maxBlockDuration`.
///
/// The enhancer pre-allocates enough memory for `maxStreams` streams to run blocks of
/// `maxBlockDuration` each.
///
/// The requested maximum duration is rounded up to whole model hops.
/// Use `maxBlockDuration` to query the effective limit,
/// which may be greater than the value supplied at creation.
///
/// The same `Model` instance may be passed to the constructor more than once:
/// each call creates an independent enhancer that shares the underlying model
/// data internally.
///
/// Streams are created with `createStream()`, up to `maxStreams` at a time,
/// each with its own audio configuration. Each block of audio is submitted to
/// its stream with `BatchEnhancerStream.processAsync()`, which returns a promise
/// of the enhanced block.
///
/// On construction, the enhancer spawns a task which runs the batch
/// periodically in the background. The enhanced output of each stream is
/// only ready once the batch it was submitted to has finished running. Tuning
/// the configuration is important to optimise the throughput and compute time
/// of each use case. More details are given below.
///
/// CPU backend:
///
/// Inference runs single-threaded on the CPU. Multiple batch enhancers can be created to batch process
/// audio in different threads/cores, or to switch between different enhancement models at runtime.
///
/// It is best to keep the block size similar across streams,
/// as the enhancer breaks the batch into smaller batches sharing the same block size, which is less efficient
/// than processing a single batch with uniform block size.
///
/// CUDA backend:
///
/// Inference runs using CUDA kernels on an NVIDIA GPU.
/// Multiple batch enhancers can be created to switch between different enhancement models at runtime.
///
/// It is best to keep the block size similar across streams,
/// as the enhancer builds a single batch by padding shorter blocks with silence to match the longest block, which
/// wastes compute and memory bandwidth.
///
/// Device memory is allocated and initialized in the constructor.
/// See `Backend.Cuda` for runtime requirements and device selection.
///
/// Choosing the batch timeout:
///
/// `batchTimeout` trades latency against throughput. The optimal value depends on the
/// synchronization of the audio streams.
///
/// In an application where streams are synchronized, ideally, all streams would submit their
/// audio blocks exactly at the same cadence. That would allow the enhancer to batch process all
/// audio blocks without waiting for any single stream. In reality, streams tend to submit their
/// audio blocks at different times. By default, the enhancer waits for all streams to submit
/// their audio in order to run efficiently, and often it will be held back by late streams. The
/// timeout limits how long the enhancer waits for those streams. It then runs a partial batch
/// with the audio blocks that have been submitted. It is best to set the timeout a little above
/// the spread between the streams. For a sufficiently large timeout, batches will tend to be full.
///
/// In an application where streams are not synchronized, a timeout becomes necessary to prevent
/// the enhancer waiting too long for a full batch. A shorter timeout reduces latency, but the batches are less full.
/// A longer timeout adds time between the runs, but gives fewer, fuller batches, which increases throughput.
///
/// An initialized stream that stops submitting, such as a paused one, prevents batches from
/// being scheduled early because that stream will never submit. Paused streams should either be
/// disposed or submit silence to unblock the batch.
///
/// ```javascript
/// const { BatchEnhancer } = require('@ai-coustics/aic-sdk').experimental
///
/// const enhancer = new BatchEnhancer(model, licenseKey, 8, 0.032, 0.005)
/// try {
///   const stream = enhancer.createStream(model.getOptimalSampleRate(), 512)
///   try {
///     const enhanced = await stream.processAsync(audio)
///   } finally {
///     stream.dispose()
///   }
/// } finally {
///   enhancer.dispose()
/// }
/// ```
#[napi(namespace = "experimental", custom_finalize)]
pub struct BatchEnhancer {
  /// `None` once disposed.
  running: Option<Running>,
  state: Arc<BatchEnhancerState>,
  max_block_duration: f64,
  batch_timeout: f64,
  /// The native footprint reported to V8 while running.
  bytes: i64,
}

impl ObjectFinalize for BatchEnhancer {
  fn finalize(mut self, env: Env) -> Result<()> {
    // Reachable streams keep this object alive, so only unreachable streams can be left.
    // Ends the batch task without waiting for it, unlike `dispose()`.
    if let Some(running) = self.running.take() {
      self.state.mark_closed();
      running.handle.terminate_session();
      mem::adjust(env, -self.bytes);
    }
    Ok(())
  }
}

#[napi(namespace = "experimental")]
impl BatchEnhancer {
  /// Creates an enhancer and starts running batches in the background.
  ///
  /// @param model - Model instance to process. Must be an enhancement or bypass model.
  /// @param licenseKey - License key for the ai-coustics SDK.
  /// @param maxStreams - Maximum number of streams that can be batched with this enhancer. Must be positive.
  /// @param maxBlockDuration - Maximum length of a stream's audio block in seconds. Must be positive and finite.
  ///   It is rounded up to whole model hops.
  /// @param batchTimeout - Batching timeout in seconds, measured from when the previous
  ///   batch was scheduled. Must be positive and finite. Running batches and
  ///   worker scheduling can delay the next batch beyond this interval.
  ///   See "Choosing the batch timeout".
  /// @param backend - Where to run the model. Defaults to `Backend.Cpu`.
  /// @param otelConfig - Currently ignored.
  /// @throws If a duration is not positive and finite.
  /// @throws If `maxStreams` is zero.
  /// @throws If the license key format is incorrect.
  /// @throws If the license version is not compatible with the SDK version.
  /// @throws If the license key has expired.
  /// @throws If the model is not an enhancement or bypass model.
  /// @throws If the native library has no support for `backend`.
  /// @throws If `backend` is `Backend.Cuda` and no GPU, CUDA driver, cuBLAS or cuDNN is
  ///   available. `CUDA_VISIBLE_DEVICES` must not be empty.
  /// @throws If the enhancer does not fit into GPU memory. Reducing `maxStreams` or
  ///   `maxBlockDuration` reduces the memory it needs.
  /// @throws If an internal SDK error occurred.
  #[napi(constructor)]
  #[allow(clippy::too_many_arguments)]
  pub fn new(
    env: Env,
    model: &Model,
    license_key: String,
    max_streams: u32,
    max_block_duration: f64,
    batch_timeout: f64,
    backend: Option<Backend>,
    otel_config: Option<OtelConfig>,
  ) -> Result<Self> {
    let max_block_duration = duration(max_block_duration, "maxBlockDuration")?;
    let batch_timeout = duration(batch_timeout, "batchTimeout")?;
    let backend = backend.unwrap_or(Backend::Cpu).into();
    let model_inner = model.inner()?;
    claim_sdk_id();

    let enhancer = match otel_config {
      Some(config) => aic_sdk::experimental::BatchEnhancer::with_otel_config(
        model_inner,
        backend,
        max_streams as usize,
        max_block_duration,
        &license_key,
        &config.into(),
      ),
      None => aic_sdk::experimental::BatchEnhancer::new(
        model_inner,
        backend,
        max_streams as usize,
        max_block_duration,
        &license_key,
      ),
    };
    let enhancer = map_err(enhancer)?;

    let handle = enhancer.handle().clone();
    let max_block_duration = handle.max_block_duration();
    let state = Arc::<BatchEnhancerState>::default();
    let (done_sender, done) = mpsc::channel();
    let run_state = Arc::clone(&state);
    napi::bindgen_prelude::spawn(async move {
      // Dropped after the enhancer, also when the runtime shuts down.
      let _done = done_sender;
      run(enhancer, &run_state, batch_timeout).await;
    });

    let bytes = mem::batch_enhancer_bytes(max_streams);
    mem::adjust(env, bytes);

    Ok(Self {
      running: Some(Running { handle, done }),
      state,
      max_block_duration: max_block_duration.as_secs_f64(),
      batch_timeout: batch_timeout.as_secs_f64(),
      bytes,
    })
  }

  /// The longest block a stream can submit, in seconds, after rounding up
  /// to whole model hops.
  #[napi(getter)]
  pub fn max_block_duration(&self) -> f64 {
    self.max_block_duration
  }

  /// Batching timeout in seconds, measured from when the previous batch was scheduled.
  ///
  /// Running batches and worker scheduling can delay the next batch beyond this interval.
  /// See "Choosing the batch timeout".
  #[napi(getter)]
  pub fn batch_timeout(&self) -> f64 {
    self.batch_timeout
  }

  /// Creates a stream, which can be used to process blocks of audio. It
  /// counts toward the enhancer's `maxStreams` until it is disposed.
  ///
  /// If `sampleRate` and `blockSize` are provided, the stream is initialized with
  /// them. Otherwise, `BatchEnhancerStream.initialize()` must be called before audio
  /// is processed.
  ///
  /// The stream keeps the enhancer from being garbage-collected.
  ///
  /// @param sampleRate - Optional audio sample rate in Hz.
  /// @param blockSize - Optional number of mono samples per block. Blocks must not be longer
  ///   than `maxBlockDuration`, which is rounded up to whole model hops.
  /// @param variableBlockSize - Allow blocks shorter than `blockSize`. Defaults to `false`.
  /// @throws If only one of `sampleRate` and `blockSize` is provided, or `variableBlockSize`
  ///   is provided without them.
  /// @throws If the enhancer already has `maxStreams` streams.
  /// @throws If the audio configuration is unsupported.
  /// @throws If the enhancer is disposed.
  #[napi]
  pub fn create_stream(
    &self,
    this: Reference<BatchEnhancer>,
    sample_rate: Option<u32>,
    block_size: Option<u32>,
    variable_block_size: Option<bool>,
  ) -> Result<BatchEnhancerStream> {
    let config = match (sample_rate, block_size, variable_block_size) {
      (Some(sample_rate), Some(block_size), variable_block_size) => {
        Some(audio_config(sample_rate, block_size, variable_block_size))
      }
      (None, None, None) => None,
      _ => {
        return Err(napi::Error::new(
          Status::InvalidArg,
          "sampleRate and blockSize must be given together",
        ));
      }
    };

    let running = self.running()?;
    let mut stream = running
      .handle
      .create_stream()
      .map_err(|error| self.state.error_for(error))?;
    if let Some(config) = &config {
      stream
        .initialize(config)
        .map_err(|error| self.state.error_for(error))?;
    }

    Ok(BatchEnhancerStream::new(
      stream,
      Arc::clone(&self.state),
      this,
    ))
  }

  /// Replaces the bearer token on a running enhancer.
  ///
  /// Use this when your license key is a JWT and needs to be refreshed
  /// before it expires. Calling this with a renewed token lets you stay authenticated
  /// without tearing down and recreating the enhancer: audio processing continues
  /// uninterrupted, the enhancer stays valid, and the new token is used for all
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
  /// @param token - The new JWT to install.
  /// @throws If either the original or new token is not a JWT.
  /// @throws If the token could not be parsed, or contains null bytes.
  /// @throws If the enhancer is disposed.
  ///
  /// Warning: This method is not real-time safe. It locks a mutex and allocates memory.
  /// Avoid calling it from audio threads.
  #[napi]
  pub fn update_bearer_token(&self, token: String) -> Result<()> {
    self
      .running()?
      .handle
      .update_bearer_token(&token)
      .map_err(|error| self.state.error_for(error))
  }

  /// Stops the enhancer and releases its memory, including GPU memory.
  ///
  /// Further audio submissions by associated streams are rejected.
  ///
  /// Queued blocks are completed with an error. The corresponding processAsync()
  /// promise rejects without returning audio.
  ///
  /// An in-flight model run discards its results if it observes termination before
  /// making them available. In that case, the corresponding promises reject when the
  /// run finishes. Otherwise, enhanced output can still become available. Results
  /// already available before termination remain available to pending promises.
  ///
  /// This method waits for the background batch task to finish, including any in-flight
  /// model run. Does nothing if the enhancer is already disposed. After disposal, all
  /// methods except `dispose()` and the getters throw.
  ///
  /// The enhancer should be disposed before the program exits.
  #[napi]
  pub fn dispose(&mut self, env: Env) {
    let Some(running) = self.running.take() else {
      return;
    };
    self.state.mark_closed();
    running.handle.terminate_session();
    // Disconnects once the batch task has dropped the enhancer.
    let _ = running.done.recv();
    // The last owner of the native enhancer once all streams are gone, which frees it.
    drop(running);
    mem::adjust(env, -self.bytes);
  }
}

impl BatchEnhancer {
  fn running(&self) -> Result<&Running> {
    self
      .running
      .as_ref()
      .ok_or_else(|| disposed_error("BatchEnhancer"))
  }
}

/// Runs batches until the enhancer is terminated or fails. After each batch finishes,
/// waits for all active streams to have work queued or for the remaining timeout,
/// measured from when the previous batch was scheduled.
async fn run(
  mut enhancer: aic_sdk::experimental::BatchEnhancer<'static>,
  state: &BatchEnhancerState,
  timeout: Duration,
) {
  let mut started = Instant::now();
  while !state.is_closed() {
    // `timeout` waits without a limit if the deadline overflows `Instant`.
    let remaining = timeout.saturating_sub(started.elapsed());
    let _ = tokio::time::timeout(remaining, enhancer.all_submitted()).await;
    started = Instant::now();
    // Running the model blocks, so it must not occupy an async worker.
    let batch = tokio::task::spawn_blocking(move || {
      let result = enhancer.run();
      (enhancer, result)
    })
    .await;
    // Fails if the runtime shuts down, which drops the enhancer afterwards.
    let Ok((returned, result)) = batch else {
      return;
    };
    enhancer = returned;
    if result.is_err() {
      // The model failed. The streams receive the error.
      return;
    }
  }
}

/// Converts a duration in seconds, which must be positive and finite.
fn duration(seconds: f64, name: &str) -> Result<Duration> {
  Duration::try_from_secs_f64(seconds)
    .ok()
    .filter(|duration| !duration.is_zero())
    .ok_or_else(|| {
      napi::Error::new(
        Status::InvalidArg,
        format!("{name} must be a positive, finite number of seconds, not {seconds}"),
      )
    })
}

/// Lifecycle information shared by an enhancer, its batch task and its streams.
#[derive(Default)]
pub(super) struct BatchEnhancerState {
  closed: AtomicBool,
}

impl BatchEnhancerState {
  /// Called before terminating: afterwards, waiting for submissions completes immediately,
  /// so the batch task would run without waiting until it stops.
  fn mark_closed(&self) {
    self.closed.store(true, Ordering::Release);
  }

  fn is_closed(&self) -> bool {
    self.closed.load(Ordering::Acquire)
  }

  /// Converts an SDK error, naming a disposed enhancer as the reason when it is one.
  pub(super) fn error_for(&self, error: aic_sdk::Error) -> napi::Error {
    match error {
      // The SDK's message names other reasons.
      aic_sdk::Error::ProcessingNotAllowed if self.is_closed() => disposed_error("BatchEnhancer"),
      error => JsAicError(error).into(),
    }
  }
}
