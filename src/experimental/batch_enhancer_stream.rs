use super::{BatchEnhancer, batch_enhancer::BatchEnhancerState};
use crate::{
  disposable_slot::lock,
  enhancer::{EnhancerParameter, audio_config},
  error::{Result, disposed_error, map_err},
};

use napi::{
  Env, Status,
  bindgen_prelude::{Float32Array, ObjectFinalize, PromiseRaw, Reference},
};
use napi_derive::napi;
use std::{
  mem,
  sync::{Arc, Condvar, Mutex},
};
use tokio::sync::oneshot;

type Stream = aic_sdk::experimental::BatchEnhancerStream<'static>;

/// Enhances one audio stream of a `BatchEnhancer`.
///
/// It is created with `BatchEnhancer.createStream()`. It works like an
/// `Enhancer` with its own audio configuration and parameters, except that
/// `processAsync()` returns a promise that waits for the enhancer to run the model
/// on the blocks that the streams submitted to the batch, so one event loop can
/// drive many streams.
///
/// Calls to `initialize()` and `processAsync()` must not overlap: calling one of
/// them while the promise of a `processAsync()` call has not settled yet throws or
/// rejects.
///
/// Change parameter values via the `BatchEnhancerStreamContext`.
/// `getContext()` is also safe to call at any time.
#[napi(namespace = "experimental", custom_finalize)]
pub struct BatchEnhancerStream {
  /// Lent to one `processAsync()` call at a time.
  stream: Arc<StreamCell>,
  context: Arc<aic_sdk::experimental::BatchEnhancerStreamContext>,
  enhancer_state: Arc<BatchEnhancerState>,
  /// Keeps the enhancer from being garbage-collected, which would end its batch task.
  _enhancer: Reference<BatchEnhancer>,
}

impl ObjectFinalize for BatchEnhancerStream {
  fn finalize(self, _env: Env) -> Result<()> {
    // A pending `processAsync()` call keeps running; its promise still settles normally,
    // and the stream is destroyed when the call returns it.
    self.stream.close(false);
    Ok(())
  }
}

impl BatchEnhancerStream {
  pub(super) fn new(
    stream: Stream,
    enhancer_state: Arc<BatchEnhancerState>,
    enhancer: Reference<BatchEnhancer>,
  ) -> Self {
    Self {
      context: Arc::new(stream.context()),
      stream: Arc::new(StreamCell::new(stream)),
      enhancer_state,
      _enhancer: enhancer,
    }
  }
}

#[napi(namespace = "experimental")]
impl BatchEnhancerStream {
  /// Configures the stream for a specific audio format.
  ///
  /// For the lowest delay use the sample rate and block size returned by
  /// `Model.getOptimalSampleRate()` and `Model.getOptimalBlockSize()`.
  ///
  /// Discards all processing state. The configured stream parameters are retained.
  ///
  /// If initialization fails, the stream is left uninitialized.
  ///
  /// @param sampleRate - Audio sample rate in Hz.
  /// @param blockSize - Number of mono samples per block. Blocks must not be longer than
  ///   `BatchEnhancer.maxBlockDuration`, which is rounded up to whole model hops.
  /// @param variableBlockSize - Allow blocks shorter than `blockSize`. Defaults to `false`.
  /// @throws If the audio configuration is unsupported.
  /// @throws If the promise of a `processAsync()` call has not settled yet.
  /// @throws If the stream is disposed.
  #[napi]
  pub fn initialize(
    &self,
    sample_rate: u32,
    block_size: u32,
    variable_block_size: Option<bool>,
  ) -> Result<()> {
    let config = audio_config(sample_rate, block_size, variable_block_size);
    let mut cell = self.stream.lock();
    if cell.closed {
      return Err(stream_disposed());
    }
    let stream = match &mut cell.value {
      Value::Here(stream) => stream,
      Value::Lent(_) => return Err(stream_busy()),
      Value::Gone => unreachable!("gone only once closed"),
    };
    stream
      .initialize(&config)
      .map_err(|error| self.enhancer_state.error_for(error))
  }

  /// Enhances a mono audio block and returns a promise for the enhanced block.
  ///
  /// The input is copied before submission and remains unmodified; it can be reused as soon
  /// as this method returns. The promise resolves to a new `Float32Array` of the same
  /// length, once the enhancer has run the model on this block together with the blocks
  /// that the other streams submitted to the batch. Blocks that do not complete a model hop
  /// can be ready immediately.
  ///
  /// The block must contain exactly `blockSize` samples, or at most `blockSize` if
  /// `variableBlockSize` is enabled. Await each call before submitting the next block.
  ///
  /// The promise rejects if the stream has not been initialized, the block size does not
  /// match the configuration, authorization or usage reporting fails, the model failed (the
  /// enhancer cannot be used anymore), a previous `processAsync()` promise of this stream
  /// has not settled yet, or the stream or its enhancer is disposed before the block is
  /// enhanced.
  ///
  /// ```javascript
  /// const enhanced = await stream.processAsync(block)
  /// ```
  // Specify ArrayBuffer so the result is assignable to a variable inferred from
  // `new Float32Array(n)`. The returned buffer is never a SharedArrayBuffer.
  /// Enhances a mono float32 audio block and returns a promise of the enhanced block,
  /// so one event loop can drive many streams.
  ///
  /// The input is copied and left unchanged. The promise resolves to a new
  /// `Float32Array` with the same length, or rejects without returning an audio block.
  ///
  /// Do not modify the input array from another thread while this method is
  /// copying it. Once processAsync() returns, the input can be modified or reused
  /// without waiting for the promise. Waiting for the result does not block the
  /// event loop.
  ///
  /// The promise resolves once the enhancer has run the model on the block, together
  /// with the blocks that the other streams submitted to the batch.
  ///
  /// Blocks that do not complete a model hop can be ready immediately.
  ///
  /// The block length must match `blockSize` from initialization, or if
  /// `variableBlockSize` was enabled, must be less than or equal to `blockSize`.
  ///
  /// The promise rejects:
  /// - If the stream has not been initialized.
  /// - If the block size does not match the configuration.
  /// - If authorization or usage reporting fails, or the enhancer is disposed.
  /// - If the model failed. The enhancer cannot be used anymore.
  /// - If the promise of an earlier `processAsync()` call has not settled yet.
  /// - If the stream is disposed, also if that happens before the promise settles.
  #[napi(ts_return_type = "Promise<Float32Array<ArrayBuffer>>")]
  pub fn process_async<'env>(
    &self,
    env: &'env Env,
    audio: Float32Array,
  ) -> Result<PromiseRaw<'env, Float32Array>> {
    // Copy on the JavaScript thread so the future owns its input.
    let mut samples = audio.to_vec();
    let borrowed = self.stream.borrow();
    let enhancer_state = Arc::clone(&self.enhancer_state);

    // Errors are delivered through the promise, like the errors of processing itself.
    env.spawn_future_with_callback(
      async move {
        let (mut stream, disposed) = borrowed?;
        let result = tokio::select! {
          result = stream.process_async(&mut samples) => Some(result),
          _ = disposed => None,
        };
        // Return the stream before the promise settles, so that a call made in reaction to
        // it finds the stream available.
        drop(stream);
        match result {
          Some(Ok(())) => Ok(samples),
          Some(Err(error)) => Err(enhancer_state.error_for(error)),
          None => Err(stream_disposed()),
        }
      },
      // Transfers the allocation to V8 as an external ArrayBuffer without copying.
      |_env, samples| Ok(Float32Array::new(samples)),
    )
  }

  /// Returns a control handle for this stream.
  ///
  /// It can be called at any time. The handle remains valid after the stream is disposed.
  #[napi]
  pub fn get_context(&self) -> BatchEnhancerStreamContext {
    BatchEnhancerStreamContext {
      inner: Arc::clone(&self.context),
    }
  }

  /// Releases the stream, so the enhancer can create another one. Does
  /// nothing if it is already disposed.
  ///
  /// If the promise of a `processAsync()` call has not settled yet, that promise
  /// rejects. After disposal, all methods except `dispose()` and `getContext()` throw.
  #[napi]
  pub fn dispose(&self) {
    self.stream.close(true);
  }
}

/// Control handle for a `BatchEnhancerStream`.
///
/// Create one with `BatchEnhancerStream.getContext()`. All contexts created
/// from a stream share its state, and remain valid after the stream is disposed.
#[napi(namespace = "experimental")]
pub struct BatchEnhancerStreamContext {
  inner: Arc<aic_sdk::experimental::BatchEnhancerStreamContext>,
}

#[napi(namespace = "experimental")]
impl BatchEnhancerStreamContext {
  /// Modifies an enhancement parameter.
  ///
  /// All parameters can be changed during audio processing.
  ///
  /// The parameter change applies from the next submission on. For already
  /// submitted blocks, the previous parameter value is used.
  ///
  /// @param parameter - Parameter to modify.
  /// @param value - New parameter value. See parameter documentation for ranges.
  /// @throws If the parameter value is out of range.
  ///
  /// ```javascript
  /// streamContext.setParameter(EnhancerParameter.EnhancementLevel, 0.8)
  /// ```
  #[napi]
  pub fn set_parameter(&self, parameter: EnhancerParameter, value: f64) -> Result<()> {
    map_err(self.inner.set_parameter(parameter.into(), value as f32))
  }

  /// Retrieves the current value of a parameter.
  ///
  /// @param parameter - Parameter to query.
  /// @returns The current parameter value.
  ///
  /// ```javascript
  /// const level = streamContext.getParameter(EnhancerParameter.EnhancementLevel)
  /// console.log(`Current enhancement level: ${level}`)
  /// ```
  #[napi]
  pub fn get_parameter(&self, parameter: EnhancerParameter) -> f64 {
    self.inner.parameter(parameter.into()).into()
  }

  /// Returns the delay applied to the audio, in samples, for the current
  /// audio configuration.
  ///
  /// This value includes algorithmic processing delay and internal audio
  /// buffering. The audio enhanced by `processAsync()` is this many samples
  /// behind its input. It does not include execution time or time spent waiting
  /// for the batch to run. Use this value to synchronize enhanced audio with other
  /// streams or to implement delay compensation in the application.
  ///
  /// Delay behavior:
  /// - Before initialization: Returns the base processing delay using
  ///   the stream's optimal block size at its native sample rate
  /// - After initialization: Returns the actual delay for the configured
  ///   audio format, including any additional buffering introduced by a
  ///   non-optimal block size
  ///
  /// Important: After initialization, the delay value is expressed in samples at the
  /// sample rate configured during `initialize()`. To convert to time
  /// units: `delayMs = (delaySamples * 1000) / sampleRate`
  ///
  /// Note: Using a block size different from the optimal value returned by
  /// `Model.getOptimalBlockSize()` will increase the delay beyond the
  /// stream's base latency.
  ///
  /// @returns The delay in samples.
  #[napi]
  pub fn get_audio_delay(&self) -> u32 {
    self.inner.audio_delay() as u32
  }

  /// Requests a reset of internal processing state and buffers before the next processing call.
  ///
  /// The reset applies at the next submission, after any in-flight processing call
  /// has completed.
  ///
  /// Reset does not cancel a submitted block. Await its result and discard
  /// it when interrupting or seeking the stream. Discard queued output before resuming.
  ///
  /// For a clean stream boundary, stop submitting audio, wait for in-flight processing
  /// to finish, reset, discard any queued output, and then resume processing.
  /// The stream stays initialized and retains its configured settings.
  #[napi]
  pub fn reset(&self) {
    self.inner.reset()
  }
}

/// Lends the native stream to one `processAsync()` call at a time.
struct StreamCell {
  slot: Mutex<Slot>,
  /// Notified when a [`Lent`] returns the stream.
  returned: Condvar,
}

struct Slot {
  value: Value,
  closed: bool,
}

enum Value {
  Here(Stream),
  /// Lent to a `processAsync()` call, which stops early if the sender is used.
  Lent(Option<oneshot::Sender<()>>),
  /// Destroyed after the cell was closed.
  Gone,
}

impl StreamCell {
  fn new(stream: Stream) -> Self {
    Self {
      slot: Mutex::new(Slot {
        value: Value::Here(stream),
        closed: false,
      }),
      returned: Condvar::new(),
    }
  }

  fn lock(&self) -> std::sync::MutexGuard<'_, Slot> {
    lock(&self.slot)
  }

  /// Lends the stream until the returned [`Lent`] is dropped, together with a receiver
  /// that completes if [`close`](Self::close) cancels the call.
  fn borrow(self: &Arc<Self>) -> Result<(Lent, oneshot::Receiver<()>)> {
    let mut slot = self.lock();
    if slot.closed {
      return Err(stream_disposed());
    }
    if let Value::Lent(_) = slot.value {
      return Err(stream_busy());
    }
    let (cancel, cancelled) = oneshot::channel();
    let Value::Here(stream) = mem::replace(&mut slot.value, Value::Lent(Some(cancel))) else {
      unreachable!("gone only once closed");
    };
    Ok((
      Lent {
        cell: Arc::clone(self),
        stream: Some(stream),
      },
      cancelled,
    ))
  }

  /// Refuses further borrows and destroys the stream. If it is lent out, the borrower
  /// destroys it when returning it. With `cancel`, the borrower is asked to stop early and
  /// this waits until it has returned the stream.
  fn close(&self, cancel: bool) {
    let mut slot = self.lock();
    if slot.closed {
      return;
    }
    slot.closed = true;
    let stream = match &mut slot.value {
      Value::Here(_) => {
        let Value::Here(stream) = mem::replace(&mut slot.value, Value::Gone) else {
          unreachable!();
        };
        Some(stream)
      }
      Value::Lent(sender) => {
        if cancel {
          if let Some(sender) = sender.take() {
            let _ = sender.send(());
          }
          // The borrower runs on another thread and never waits for this one.
          while let Value::Lent(_) = slot.value {
            slot = self
              .returned
              .wait(slot)
              .unwrap_or_else(|poisoned| poisoned.into_inner());
          }
        }
        None
      }
      Value::Gone => None,
    };
    drop(slot);
    // Destroying the stream discards a submitted block and frees a place in the enhancer.
    drop(stream);
  }
}

/// The stream lent out by a [`StreamCell`]. Dropping it returns the stream, also when the
/// future holding it is dropped before completion.
struct Lent {
  cell: Arc<StreamCell>,
  /// `Some` until dropped.
  stream: Option<Stream>,
}

impl std::ops::Deref for Lent {
  type Target = Stream;

  fn deref(&self) -> &Stream {
    self.stream.as_ref().expect("lent until dropped")
  }
}

impl std::ops::DerefMut for Lent {
  fn deref_mut(&mut self) -> &mut Stream {
    self.stream.as_mut().expect("lent until dropped")
  }
}

impl Drop for Lent {
  fn drop(&mut self) {
    let stream = self.stream.take();
    let mut slot = self.cell.lock();
    // A closed cell does not take the stream back; it is destroyed below.
    let stream = if slot.closed {
      slot.value = Value::Gone;
      stream
    } else {
      slot.value = stream.map_or(Value::Gone, Value::Here);
      None
    };
    drop(slot);
    self.cell.returned.notify_all();
    drop(stream);
  }
}

fn stream_disposed() -> napi::Error {
  disposed_error("BatchEnhancerStream")
}

fn stream_busy() -> napi::Error {
  napi::Error::new(
    Status::GenericFailure,
    "A processAsync() promise of this BatchEnhancerStream has not settled yet",
  )
}
