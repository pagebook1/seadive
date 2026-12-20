use std::collections::VecDeque;
use std::fmt;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle, ThreadId};
use std::time::{Duration, Instant};

use anyhow::{bail, Context};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_avf_audio::{AVAudioFormat, AVAudioPCMBuffer};
use objc2_foundation::{NSObject, NSObjectProtocol, NSOperationQueue};
use objc2_speech::{
    SFSpeechAudioBufferRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask,
    SFSpeechRecognitionTaskDelegate, SFSpeechRecognizer, SFTranscription,
};

use crate::audio::{
    debug_audio_enabled, rms, LevelMeter, LiveAudioCapture, PcmRingBuffer, LEVEL_SMOOTHING_ALPHA,
    TARGET_SAMPLE_RATE,
};
use crate::speech::{configure_request, select_on_device_recognizer};

/// Minimum RMS threshold for "speech" in utterance endpointing. The effective threshold is
/// adaptive: `max(noise_floor * NOISE_FLOOR_MULTIPLIER, SILENCE_RMS_THRESHOLD)`.
pub(crate) const SILENCE_RMS_THRESHOLD: f32 = 0.003;
const NOISE_FLOOR_MULTIPLIER: f32 = 2.5;
/// Upper bound for the noise floor estimate so quiet speech can never drag it up unboundedly.
const NOISE_FLOOR_MAX: f32 = 0.02;
const NOISE_FLOOR_ALPHA: f32 = 0.1;
/// Max time to wait for a cancelled task's finish callback before starting the next request.
const CANCEL_WAIT_TIMEOUT: Duration = Duration::from_millis(300);
/// Duration of trailing silence after speech that triggers utterance finalization.
pub(crate) const SILENCE_ENDPOINT_DURATION: Duration = Duration::from_millis(800);
/// Maximum duration of a single recognition request before rolling over (Apple's limit is ~60 s).
pub(crate) const ROLLOVER_DURATION: Duration = Duration::from_secs(50);

const LEVEL_EMIT_INTERVAL: Duration = Duration::from_millis(50); // ~20 Hz
const POLL_INTERVAL: Duration = Duration::from_millis(25);
const FINISH_WAIT_TIMEOUT: Duration = Duration::from_millis(1500);
const RING_BUFFER_CAPACITY: usize = (TARGET_SAMPLE_RATE as usize) * 4; // 4 s @ 16 kHz
const MAX_CHUNK_SAMPLES: usize = (TARGET_SAMPLE_RATE as usize) / 10; // 100 ms max per buffer append

// Benign Speech framework error codes that should not surface as user-facing errors during
// normal silence/rollover teardown:
// - 301 (kLSRErrorDomain): Request was canceled.
// - 216 (kLSRErrorDomain): Request was canceled (alternate code observed on macOS).
// - 1110 (kAFAssistantErrorDomain): Failed to recognize any speech.
const ERR_CANCELED: isize = 301;
const ERR_CANCELED_ALT: isize = 216;
const ERR_NO_SPEECH: isize = 1110;

/// Events emitted by [`LiveListener`].
#[derive(Debug, Clone, PartialEq)]
pub enum LiveEvent {
    /// Current utterance's best transcription whenever it changes.
    Partial(String),
    /// Completed utterance (either recognizer reported final or ~800 ms silence after speech).
    Final(String),
    /// Smoothed microphone input level in `0.0..=1.0`, emitted ~20x per second.
    Level(f32),
    /// Non-fatal or fatal recognition error.
    Error(String),
}

/// Action decided by [`LiveStateMachine`] after processing an audio chunk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ChunkAction {
    Continue,
    EndUtterance,
    Rollover,
}

/// Pure, deterministic state machine for live utterance tracking, silence endpointing,
/// duplicate/empty `Final` suppression, and pre-1-minute request rollover.
#[derive(Debug, Clone)]
pub(crate) struct LiveStateMachine {
    min_rms_threshold: f32,
    noise_floor: Option<f32>,
    silence_timeout: Duration,
    rollover_limit: Duration,
    request_elapsed: Duration,
    silence_elapsed: Duration,
    heard_audio: bool,
    has_speech: bool,
    last_partial: Option<String>,
    utterance_finalized: bool,
    last_emitted_final: Option<String>,
}

impl LiveStateMachine {
    pub(crate) fn new(
        min_rms_threshold: f32,
        silence_timeout: Duration,
        rollover_limit: Duration,
    ) -> Self {
        Self {
            min_rms_threshold,
            noise_floor: None,
            silence_timeout,
            rollover_limit,
            request_elapsed: Duration::ZERO,
            silence_elapsed: Duration::ZERO,
            heard_audio: false,
            has_speech: false,
            last_partial: None,
            utterance_finalized: false,
            last_emitted_final: None,
        }
    }

    pub(crate) fn with_defaults() -> Self {
        Self::new(
            SILENCE_RMS_THRESHOLD,
            SILENCE_ENDPOINT_DURATION,
            ROLLOVER_DURATION,
        )
    }

    /// Record a partial hypothesis. Returns `Some(text)` only when non-empty and changed.
    pub(crate) fn on_partial(&mut self, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() || self.utterance_finalized {
            return None;
        }
        if self.last_partial.as_deref() == Some(trimmed) {
            return None;
        }
        self.has_speech = true;
        // A changed hypothesis means the recognizer is still hearing speech (even if soft).
        self.silence_elapsed = Duration::ZERO;
        let owned = trimmed.to_string();
        self.last_partial = Some(owned.clone());
        Some(owned)
    }

    /// Record a recognizer `isFinal` result. Suppresses empty and duplicate finals.
    pub(crate) fn on_recognizer_final(&mut self, text: &str) -> Option<String> {
        let trimmed = text.trim();
        if trimmed.is_empty() || self.utterance_finalized {
            return None;
        }
        if !self.has_speech && self.last_emitted_final.as_deref() == Some(trimmed) {
            self.utterance_finalized = true;
            return None;
        }
        self.utterance_finalized = true;
        let owned = trimmed.to_string();
        self.last_emitted_final = Some(owned.clone());
        Some(owned)
    }

    /// Fallback finalization using the last non-empty partial when the task finishes or times out
    /// without delivering a `didFinishRecognition:` callback.
    pub(crate) fn take_fallback_final(&mut self) -> Option<String> {
        if self.utterance_finalized {
            return None;
        }
        let partial = self.last_partial.take()?;
        let trimmed = partial.trim();
        if trimmed.is_empty() {
            return None;
        }
        if !self.has_speech && self.last_emitted_final.as_deref() == Some(trimmed) {
            self.utterance_finalized = true;
            return None;
        }
        self.utterance_finalized = true;
        let owned = trimmed.to_string();
        self.last_emitted_final = Some(owned.clone());
        Some(owned)
    }

    /// Advance timers for an audio chunk with the given RMS and duration.
    pub(crate) fn on_audio_chunk(&mut self, chunk_rms: f32, duration: Duration) -> ChunkAction {
        self.request_elapsed += duration;

        // Seed the noise floor from the very first chunk so a noisy room is not mistaken for
        // speech before any estimate exists.
        if self.noise_floor.is_none() && !self.has_speech && chunk_rms.is_finite() {
            self.noise_floor = Some(chunk_rms.clamp(0.0, NOISE_FLOOR_MAX));
        }

        if chunk_rms.is_finite() && chunk_rms >= self.threshold() {
            self.heard_audio = true;
            self.has_speech = true;
            self.silence_elapsed = Duration::ZERO;
        } else {
            if chunk_rms.is_finite() {
                let rms = chunk_rms.max(0.0);
                let next = match self.noise_floor {
                    None => rms,
                    Some(f) => f * (1.0 - NOISE_FLOOR_ALPHA) + rms * NOISE_FLOOR_ALPHA,
                };
                self.noise_floor = Some(next.min(NOISE_FLOOR_MAX));
            }
            if self.has_speech {
                self.silence_elapsed += duration;
            }
        }

        if !self.utterance_finalized
            && self.has_speech
            && self.silence_elapsed >= self.silence_timeout
        {
            return ChunkAction::EndUtterance;
        }

        if self.request_elapsed >= self.rollover_limit {
            return ChunkAction::Rollover;
        }

        ChunkAction::Continue
    }

    /// Current adaptive speech threshold: noise floor estimate x 2.5, never below the minimum.
    pub(crate) fn threshold(&self) -> f32 {
        let floor = self.noise_floor.unwrap_or(0.0);
        (floor * NOISE_FLOOR_MULTIPLIER).max(self.min_rms_threshold)
    }

    /// Advance the rollover timer using wall-clock time since the request started, so rollover
    /// still happens when audio chunks stall or are dropped.
    pub(crate) fn on_wall_time(&mut self, request_wall: Duration) -> ChunkAction {
        self.request_elapsed = self.request_elapsed.max(request_wall);
        if self.request_elapsed >= self.rollover_limit {
            ChunkAction::Rollover
        } else {
            ChunkAction::Continue
        }
    }

    /// Reset per-request state when starting a fresh recognition request.
    /// The noise floor estimate is kept across requests.
    pub(crate) fn on_new_request(&mut self) {
        self.request_elapsed = Duration::ZERO;
        self.silence_elapsed = Duration::ZERO;
        self.heard_audio = false;
        self.has_speech = false;
        self.last_partial = None;
        self.utterance_finalized = false;
    }

    pub(crate) fn is_finalized(&self) -> bool {
        self.utterance_finalized
    }

    pub(crate) fn has_pending_speech(&self) -> bool {
        self.has_speech && !self.utterance_finalized
    }
}

enum DelegateMessage {
    Partial {
        gen: u64,
        text: String,
    },
    Final {
        gen: u64,
        text: String,
    },
    Finished {
        gen: u64,
        successfully: bool,
        error_code: Option<isize>,
        error_msg: Option<String>,
    },
}

struct DelegateInbox {
    // A hint is scoped to one exact partial. Later words invalidate it.
    complete_phrase: Mutex<Option<(String, Duration)>>,
    queue: Mutex<VecDeque<DelegateMessage>>,
    cv: Condvar,
}

impl DelegateInbox {
    fn new() -> Self {
        Self {
            complete_phrase: Mutex::new(None),
            queue: Mutex::new(VecDeque::new()),
            cv: Condvar::new(),
        }
    }

    fn push(&self, msg: DelegateMessage) {
        if let Ok(mut q) = self.queue.lock() {
            q.push_back(msg);
            self.cv.notify_all();
        }
    }

    fn drain_into(&self, out: &mut Vec<DelegateMessage>) {
        if let Ok(mut q) = self.queue.lock() {
            out.extend(q.drain(..));
        }
    }

    fn wait_timeout(&self, timeout: Duration, out: &mut Vec<DelegateMessage>) {
        if let Ok(mut q) = self.queue.lock() {
            if q.is_empty() {
                let (guard, _) = self
                    .cv
                    .wait_timeout(q, timeout)
                    .unwrap_or_else(|e| e.into_inner());
                q = guard;
            }
            out.extend(q.drain(..));
        }
    }

    fn wake(&self) {
        // Take the queue lock first so a waiter between its emptiness check and `wait` cannot
        // miss this notification.
        let _guard = self.queue.lock();
        self.cv.notify_all();
    }
}

struct LiveDelegateIvars {
    generation: u64,
    inbox: Arc<DelegateInbox>,
}

define_class!(
    // SAFETY:
    // - The superclass `NSObject` has no subclassing requirements.
    // - `LiveSpeechDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "UpdraftLiveSpeechTaskDelegate"]
    #[ivars = LiveDelegateIvars]
    struct LiveSpeechDelegate;

    unsafe impl NSObjectProtocol for LiveSpeechDelegate {}

    unsafe impl SFSpeechRecognitionTaskDelegate for LiveSpeechDelegate {
        #[unsafe(method(speechRecognitionTask:didHypothesizeTranscription:))]
        fn did_hypothesize_transcription(
            &self,
            _task: &SFSpeechRecognitionTask,
            transcription: &SFTranscription,
        ) {
            // SAFETY: `transcription` is a valid `SFTranscription` reference from Speech framework.
            let text = unsafe { transcription.formattedString().to_string() };
            let ivars = self.ivars();
            ivars.inbox.push(DelegateMessage::Partial {
                gen: ivars.generation,
                text,
            });
        }

        #[unsafe(method(speechRecognitionTask:didFinishRecognition:))]
        fn did_finish_recognition(
            &self,
            _task: &SFSpeechRecognitionTask,
            recognition_result: &SFSpeechRecognitionResult,
        ) {
            // SAFETY: `recognition_result` is a valid `SFSpeechRecognitionResult` reference.
            let text = unsafe {
                recognition_result
                    .bestTranscription()
                    .formattedString()
                    .to_string()
            };
            let ivars = self.ivars();
            if debug_audio_enabled() {
                tracing::info!(
                    gen = ivars.generation,
                    segment = %text,
                    "live speech delegate finished recognition"
                );
            }
            ivars.inbox.push(DelegateMessage::Final {
                gen: ivars.generation,
                text,
            });
        }

        #[unsafe(method(speechRecognitionTask:didFinishSuccessfully:))]
        fn did_finish_successfully(
            &self,
            task: &SFSpeechRecognitionTask,
            successfully: bool,
        ) {
            // SAFETY: `task` is a valid `SFSpeechRecognitionTask` reference from Speech framework.
            let (error_code, error_msg) = unsafe {
                match task.error() {
                    Some(err) => (Some(err.code()), Some(err.localizedDescription().to_string())),
                    None => (None, None),
                }
            };
            let ivars = self.ivars();
            if debug_audio_enabled() {
                tracing::info!(
                    gen = ivars.generation,
                    successfully,
                    error_code = ?error_code,
                    error = ?error_msg,
                    "live speech delegate task finished"
                );
            }
            ivars.inbox.push(DelegateMessage::Finished {
                gen: ivars.generation,
                successfully,
                error_code,
                error_msg,
            });
        }
    }
);

impl LiveSpeechDelegate {
    fn new(generation: u64, inbox: Arc<DelegateInbox>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(LiveDelegateIvars { generation, inbox });
        // SAFETY: `NSObject::init` is the designated initializer for `NSObject`.
        unsafe { msg_send![super(this), init] }
    }
}

/// Owns all Objective-C objects for one live recognition request in safe drop order:
/// `Drop::drop` ends/cancels the task and drains the serial `NSOperationQueue` before
/// Rust drops `request`, `task`, `queue`, and finally `_delegate`.
struct ActiveRecognitionTask {
    request: Retained<SFSpeechAudioBufferRecognitionRequest>,
    task: Retained<SFSpeechRecognitionTask>,
    queue: Retained<NSOperationQueue>,
    _delegate: Retained<LiveSpeechDelegate>,
    generation: u64,
    started_at: Instant,
    finished: bool,
}

impl ActiveRecognitionTask {
    /// # Safety
    /// Must be called within an autorelease pool with a valid `recognizer` and serial `queue`.
    unsafe fn start(
        recognizer: &SFSpeechRecognizer,
        queue: &Retained<NSOperationQueue>,
        generation: u64,
        inbox: Arc<DelegateInbox>,
    ) -> Self {
        let request = SFSpeechAudioBufferRecognitionRequest::new();
        configure_request(&request, true);

        let delegate = LiveSpeechDelegate::new(generation, inbox);
        let delegate_proto = ProtocolObject::from_ref(&*delegate);
        let task = recognizer.recognitionTaskWithRequest_delegate(&request, delegate_proto);

        Self {
            request,
            task,
            queue: queue.clone(),
            _delegate: delegate,
            generation,
            started_at: Instant::now(),
            finished: false,
        }
    }
}

impl Drop for ActiveRecognitionTask {
    fn drop(&mut self) {
        // SAFETY: `request`, `task`, and `queue` are valid retained Objective-C objects.
        // Ending/canceling an unfinished task and draining the serial queue guarantees no
        // delegate callback is executing or queued before `_delegate` is released.
        unsafe {
            if !self.finished {
                self.request.endAudio();
                self.task.cancel();
            }
            self.queue.waitUntilAllOperationsAreFinished();
        }
    }
}

/// # Safety
/// Must be called within an autorelease pool.
unsafe fn create_pcm_format_16k_mono() -> anyhow::Result<Retained<AVAudioFormat>> {
    AVAudioFormat::initStandardFormatWithSampleRate_channels(
        AVAudioFormat::alloc(),
        f64::from(TARGET_SAMPLE_RATE),
        1,
    )
    .context("failed to create 16 kHz mono AVAudioFormat")
}

/// # Safety
/// Must be called within an autorelease pool with valid `request` and `format` (16 kHz mono f32).
unsafe fn append_pcm_samples(
    request: &SFSpeechAudioBufferRecognitionRequest,
    format: &AVAudioFormat,
    samples: &[f32],
) -> anyhow::Result<()> {
    if samples.is_empty() {
        return Ok(());
    }
    let frame_count =
        u32::try_from(samples.len()).context("audio chunk length exceeds AVAudioFrameCount")?;
    let buffer = AVAudioPCMBuffer::initWithPCMFormat_frameCapacity(
        AVAudioPCMBuffer::alloc(),
        format,
        frame_count,
    )
    .context("failed to allocate AVAudioPCMBuffer")?;
    buffer.setFrameLength(frame_count);

    let channel_data = buffer.floatChannelData();
    if channel_data.is_null() {
        bail!("AVAudioPCMBuffer::floatChannelData returned null");
    }
    let dst = (*channel_data).as_ptr();
    std::ptr::copy_nonoverlapping(samples.as_ptr(), dst, samples.len());

    request.appendAudioPCMBuffer(&buffer);
    Ok(())
}

/// Gate in front of the user callback: nothing is delivered once `running` is false, including
/// from re-entrant `stop()` calls made inside the callback itself.
#[derive(Clone)]
pub(crate) struct Emitter {
    running: Arc<AtomicBool>,
    callback: Arc<dyn Fn(LiveEvent) + Send + Sync + 'static>,
}

impl Emitter {
    pub(crate) fn new(
        running: Arc<AtomicBool>,
        callback: Arc<dyn Fn(LiveEvent) + Send + Sync + 'static>,
    ) -> Self {
        Self { running, callback }
    }

    /// Deliver `event` only while still running. Returns whether it was delivered.
    pub(crate) fn emit(&self, event: LiveEvent) -> bool {
        if !self.running.load(Ordering::Acquire) {
            return false;
        }
        (self.callback)(event);
        true
    }

    fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

type CaptureSlot = Arc<Mutex<Option<LiveAudioCapture>>>;

fn take_capture(slot: &CaptureSlot) -> Option<LiveAudioCapture> {
    slot.lock().unwrap_or_else(|e| e.into_inner()).take()
}

/// Continuous, on-device live speech recognition session.
///
/// Captures 16 kHz mono audio, streams buffers into `SFSpeechAudioBufferRecognitionRequest`,
/// emits `Partial`, `Final`, `Level`, and `Error` events, and rolls over requests continuously
/// on utterance end and before Apple's ~1 minute limit.
pub struct LiveListener {
    running: Arc<AtomicBool>,
    inbox: Arc<DelegateInbox>,
    /// Worker thread id, stored outside any mutex so re-entrant `stop()` never blocks.
    worker_id: ThreadId,
    /// Serializes non-worker `stop()` callers; never taken on the worker thread.
    stop_lock: Mutex<()>,
    worker: Mutex<Option<JoinHandle<()>>>,
    capture: CaptureSlot,
}

const _: fn() = || {
    fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<LiveListener>();
};

impl fmt::Debug for LiveListener {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("LiveListener")
            .field("running", &self.is_running())
            .finish()
    }
}

impl Drop for LiveListener {
    fn drop(&mut self) {
        self.stop();
    }
}

impl LiveListener {
    /// Start continuous on-device live speech recognition from the default microphone.
    pub fn start(
        on_event: impl Fn(LiveEvent) + Send + Sync + 'static,
    ) -> anyhow::Result<LiveListener> {
        let ring = Arc::new(PcmRingBuffer::new(RING_BUFFER_CAPACITY));
        let stopped = Arc::new(AtomicBool::new(false));
        let capture = LiveAudioCapture::start(Arc::clone(&ring), Arc::clone(&stopped))?;
        start_live_with_ring(ring, stopped, Some(capture), Arc::new(on_event))
    }

    /// Allow a shorter quiet period for a complete, known phrase. This still
    /// requests a final recognition result and never executes a partial.
    pub fn hint_complete_phrase(&self, partial: &str, silence: Duration) {
        if let Ok(mut hint) = self.inbox.complete_phrase.lock() {
            *hint = Some((partial.to_owned(), silence.clamp(Duration::from_millis(320), SILENCE_ENDPOINT_DURATION)));
        }
    }

    /// Stop listening and tear down all audio and Speech resources. Idempotent.
    ///
    /// No event is delivered after this returns, nor after it is called re-entrantly from inside
    /// the event callback. Concurrent callers block until the worker has exited and the
    /// microphone is closed.
    pub fn stop(&self) {
        self.running.store(false, Ordering::Release);
        self.inbox.wake();

        if thread::current().id() == self.worker_id {
            // Re-entrant stop from the callback: the worker exits (and closes the mic) itself.
            return;
        }

        let _serial = self.stop_lock.lock().unwrap_or_else(|e| e.into_inner());
        let handle = self
            .worker
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        if let Some(handle) = handle {
            let _ = handle.join();
        }
        drop(take_capture(&self.capture));
    }

    /// Returns `true` while the live listener is actively running.
    pub fn is_running(&self) -> bool {
        self.running.load(Ordering::Acquire)
    }
}

/// Feeder handle for pushing 16 kHz mono `f32` PCM samples directly into the live recognition
/// pipeline (used by `examples/live_file.rs` to test without a microphone).
///
/// The ring buffer is single-producer, so `push` takes `&mut self`.
#[doc(hidden)]
pub struct LiveAudioFeeder {
    ring: Arc<PcmRingBuffer>,
    running: Arc<AtomicBool>,
}

impl LiveAudioFeeder {
    /// Push 16 kHz mono `f32` samples into the live recognition ring buffer.
    pub fn push(&mut self, samples_16k_mono: &[f32]) -> usize {
        if !self.running.load(Ordering::Acquire) {
            return 0;
        }
        self.ring.push_slice(samples_16k_mono)
    }
}

/// Start a [`LiveListener`] fed by a [`LiveAudioFeeder`] instead of the microphone.
#[doc(hidden)]
pub fn start_live_from_feeder(
    on_event: impl Fn(LiveEvent) + Send + Sync + 'static,
) -> anyhow::Result<(LiveListener, LiveAudioFeeder)> {
    let ring = Arc::new(PcmRingBuffer::new(RING_BUFFER_CAPACITY));
    let stopped = Arc::new(AtomicBool::new(false));
    let listener = start_live_with_ring(Arc::clone(&ring), stopped, None, Arc::new(on_event))?;
    let feeder = LiveAudioFeeder {
        ring,
        running: Arc::clone(&listener.running),
    };
    Ok((listener, feeder))
}

fn start_live_with_ring(
    ring: Arc<PcmRingBuffer>,
    capture_stopped: Arc<AtomicBool>,
    capture: Option<LiveAudioCapture>,
    on_event: Arc<dyn Fn(LiveEvent) + Send + Sync + 'static>,
) -> anyhow::Result<LiveListener> {
    let running = Arc::new(AtomicBool::new(true));
    let inbox = Arc::new(DelegateInbox::new());
    let capture_slot: CaptureSlot = Arc::new(Mutex::new(capture));
    let (ready_tx, ready_rx) = mpsc::sync_channel::<anyhow::Result<()>>(1);

    let emitter = Emitter::new(Arc::clone(&running), on_event);
    let worker_running = Arc::clone(&running);
    let worker_inbox = Arc::clone(&inbox);
    let worker_capture_stopped = Arc::clone(&capture_stopped);
    let worker_slot = Arc::clone(&capture_slot);

    let spawn_res = thread::Builder::new()
        .name("updraft-voice-live".to_string())
        .spawn(move || {
            run_live_worker(
                ring,
                worker_running,
                worker_capture_stopped,
                worker_slot,
                worker_inbox,
                emitter,
                ready_tx,
            );
        });
    let handle = match spawn_res {
        Ok(h) => h,
        Err(err) => {
            capture_stopped.store(true, Ordering::Release);
            drop(take_capture(&capture_slot));
            return Err(err).context("failed to spawn live speech recognition thread");
        }
    };

    let worker_id = handle.thread().id();

    match ready_rx.recv() {
        Ok(Ok(())) => Ok(LiveListener {
            running,
            inbox,
            worker_id,
            stop_lock: Mutex::new(()),
            worker: Mutex::new(Some(handle)),
            capture: capture_slot,
        }),
        Ok(Err(err)) => {
            capture_stopped.store(true, Ordering::Release);
            let _ = handle.join();
            drop(take_capture(&capture_slot));
            Err(err)
        }
        Err(_) => {
            capture_stopped.store(true, Ordering::Release);
            let _ = handle.join();
            drop(take_capture(&capture_slot));
            bail!("live speech recognition thread exited before signaling readiness")
        }
    }
}

fn is_benign_speech_error(code: Option<isize>) -> bool {
    matches!(code, Some(ERR_CANCELED | ERR_CANCELED_ALT | ERR_NO_SPEECH))
}

fn run_live_worker(
    ring: Arc<PcmRingBuffer>,
    running: Arc<AtomicBool>,
    capture_stopped: Arc<AtomicBool>,
    capture_slot: CaptureSlot,
    inbox: Arc<DelegateInbox>,
    emitter: Emitter,
    ready_tx: mpsc::SyncSender<anyhow::Result<()>>,
) {
    autoreleasepool(|_| {
        // SAFETY: All Objective-C calls run inside an autorelease pool on this dedicated thread.
        let init_res = (|| -> anyhow::Result<_> {
            unsafe {
                let recognizer = select_on_device_recognizer()?;
                if !recognizer.isAvailable() {
                    bail!("macOS Speech recognizer is currently unavailable");
                }
                let queue = NSOperationQueue::new();
                queue.setMaxConcurrentOperationCount(1);
                recognizer.setQueue(&queue);

                let format = create_pcm_format_16k_mono()?;
                let active =
                    ActiveRecognitionTask::start(&recognizer, &queue, 1, Arc::clone(&inbox));
                Ok((recognizer, queue, format, active))
            }
        })();

        let (recognizer, queue, format, initial_active) = match init_res {
            Ok(parts) => {
                let _ = ready_tx.send(Ok(()));
                parts
            }
            Err(err) => {
                running.store(false, Ordering::Release);
                capture_stopped.store(true, Ordering::Release);
                let _ = ready_tx.send(Err(err));
                return;
            }
        };

        let mut active = Some(initial_active);
        let mut sm = LiveStateMachine::with_defaults();
        let level_meter = LevelMeter::new(LEVEL_SMOOTHING_ALPHA);
        let mut last_level_emit = Instant::now();
        let mut sample_buf = Vec::<f32>::with_capacity(MAX_CHUNK_SAMPLES);
        let mut msgs = Vec::<DelegateMessage>::with_capacity(16);
        let mut generation: u64 = 1;

        while running.load(Ordering::Acquire) {
            // 1. Drain any additional delegate messages without blocking.
            inbox.drain_into(&mut msgs);
            let mut needs_rotate = false;
            let mut error_backoff = false;

            if let Some(cur) = active.as_mut() {
                for msg in msgs.drain(..) {
                    if !emitter.is_running() {
                        break;
                    }
                    match msg {
                        DelegateMessage::Partial { gen, text } if gen == cur.generation => {
                            if let Some(partial) = sm.on_partial(&text) {
                                if let Ok(mut hint) = inbox.complete_phrase.lock() {
                                    *hint = None;
                                }
                                emitter.emit(LiveEvent::Partial(partial));
                            }
                        }
                        DelegateMessage::Final { gen, text } if gen == cur.generation => {
                            if let Some(final_text) = sm.on_recognizer_final(&text) {
                                emitter.emit(LiveEvent::Final(final_text));
                            }
                            needs_rotate = true;
                        }
                        DelegateMessage::Finished {
                            gen,
                            successfully,
                            error_code,
                            error_msg,
                        } if gen == cur.generation => {
                            cur.finished = true;
                            if !successfully && !is_benign_speech_error(error_code) {
                                let msg = error_msg.unwrap_or_else(|| {
                                    "speech recognition task ended unexpectedly".to_string()
                                });
                                emitter.emit(LiveEvent::Error(msg));
                                if cur.started_at.elapsed() < Duration::from_secs(1) {
                                    error_backoff = true;
                                }
                            }
                            if let Some(fallback) = sm.take_fallback_final() {
                                emitter.emit(LiveEvent::Final(fallback));
                            }
                            needs_rotate = true;
                        }
                        _ => {}
                    }
                }
            } else {
                msgs.clear();
            }
            msgs.clear();

            if !running.load(Ordering::Acquire) {
                break;
            }

            if needs_rotate {
                if error_backoff {
                    thread::sleep(Duration::from_millis(250));
                }
                if !running.load(Ordering::Acquire) {
                    break;
                }
                rotate_task(
                    &recognizer,
                    &queue,
                    &inbox,
                    &running,
                    &mut active,
                    &mut generation,
                    &mut sm,
                    &emitter,
                    false,
                );
                continue;
            }

            // Wall-clock rollover check (audio-chunk time alone can lag behind real time).
            let wall_rollover = active
                .as_ref()
                .is_some_and(|cur| sm.on_wall_time(cur.started_at.elapsed()) == ChunkAction::Rollover);
            if wall_rollover {
                let wait_for_final = sm.has_pending_speech();
                rotate_task(
                    &recognizer,
                    &queue,
                    &inbox,
                    &running,
                    &mut active,
                    &mut generation,
                    &mut sm,
                    &emitter,
                    wait_for_final,
                );
                continue;
            }

            // 2. Drain available 16 kHz mono samples from the ring buffer.
            sample_buf.clear();
            let count = ring.pop_into(&mut sample_buf, MAX_CHUNK_SAMPLES);
            if count > 0 {
                let chunk_rms = rms(&sample_buf);
                let smoothed = level_meter.update(&sample_buf);
                if last_level_emit.elapsed() >= LEVEL_EMIT_INTERVAL {
                    emitter.emit(LiveEvent::Level(smoothed));
                    last_level_emit = Instant::now();
                }

                if let Some(cur) = active.as_ref() {
                    let append_res = autoreleasepool(|_| unsafe {
                        append_pcm_samples(&cur.request, &format, &sample_buf)
                    });
                    if let Err(err) = append_res {
                        emitter.emit(LiveEvent::Error(err.to_string()));
                    }
                }

                if !running.load(Ordering::Acquire) {
                    break;
                }

                let chunk_dur =
                    Duration::from_secs_f64(count as f64 / f64::from(TARGET_SAMPLE_RATE));
                let action = sm.on_audio_chunk(chunk_rms, chunk_dur);
                let known_phrase_done = sm.silence_elapsed >= Duration::from_millis(320)
                    && !sm.utterance_finalized
                    && sm.last_partial.as_ref().is_some_and(|partial| {
                        inbox.complete_phrase.lock().is_ok_and(|hint| {
                            hint.as_ref().is_some_and(|(text, quiet)| text == partial && sm.silence_elapsed >= *quiet)
                        })
                    });
                match if known_phrase_done { ChunkAction::EndUtterance } else { action } {
                    ChunkAction::Continue => {}
                    ChunkAction::EndUtterance | ChunkAction::Rollover => {
                        let wait_for_final = sm.has_pending_speech();
                        rotate_task(
                            &recognizer,
                            &queue,
                            &inbox,
                            &running,
                            &mut active,
                            &mut generation,
                            &mut sm,
                            &emitter,
                            wait_for_final,
                        );
                    }
                }
            } else {
                // Periodically emit level even during quiet stretches so UI waveform stays alive.
                if last_level_emit.elapsed() >= LEVEL_EMIT_INTERVAL {
                    emitter.emit(LiveEvent::Level(level_meter.get()));
                    last_level_emit = Instant::now();
                }
                if running.load(Ordering::Acquire) {
                    inbox.wait_timeout(POLL_INTERVAL, &mut msgs);
                    // Messages picked up while idle are handled on the next iteration.
                    for msg in msgs.drain(..) {
                        inbox.push(msg);
                    }
                }
            }
        }

        // Clean teardown: drop active task (cancels if unfinished, drains serial queue,
        // releases request, task, queue, delegate in order), then close the mic.
        drop(active);
        running.store(false, Ordering::Release);
        capture_stopped.store(true, Ordering::Release);
        drop(take_capture(&capture_slot));
    });
}

#[allow(clippy::too_many_arguments)]
fn rotate_task(
    recognizer: &SFSpeechRecognizer,
    queue: &Retained<NSOperationQueue>,
    inbox: &Arc<DelegateInbox>,
    running: &AtomicBool,
    active: &mut Option<ActiveRecognitionTask>,
    generation: &mut u64,
    sm: &mut LiveStateMachine,
    emitter: &Emitter,
    wait_for_final: bool,
) {
    if let Some(cur) = active.as_mut() {
        if wait_for_final && !cur.finished && running.load(Ordering::Acquire) {
            // Ask Speech framework to finalize buffered audio and wait for the final result.
            unsafe {
                cur.request.endAudio();
                cur.task.finish();
            }
            let deadline = Instant::now() + FINISH_WAIT_TIMEOUT;
            let mut msgs = Vec::with_capacity(8);

            while Instant::now() < deadline && !cur.finished && running.load(Ordering::Acquire) {
                let remaining = deadline.saturating_duration_since(Instant::now());
                msgs.clear();
                inbox.wait_timeout(remaining.min(Duration::from_millis(50)), &mut msgs);
                for msg in msgs.drain(..) {
                    match msg {
                        DelegateMessage::Partial { gen, text } if gen == cur.generation => {
                            let _ = sm.on_partial(&text);
                        }
                        DelegateMessage::Final { gen, text } if gen == cur.generation => {
                            if let Some(final_text) = sm.on_recognizer_final(&text) {
                                emitter.emit(LiveEvent::Final(final_text));
                            }
                        }
                        DelegateMessage::Finished { gen, .. } if gen == cur.generation => {
                            cur.finished = true;
                        }
                        _ => {}
                    }
                }
                if sm.is_finalized() && cur.finished {
                    break;
                }
            }

            if !sm.is_finalized() && running.load(Ordering::Acquire) {
                if let Some(fallback) = sm.take_fallback_final() {
                    emitter.emit(LiveEvent::Final(fallback));
                }
            }
        }

        // Cancel an unfinished task and wait briefly for its finish callback so the next request
        // never overlaps it (Apple error 1100).
        if !cur.finished {
            unsafe {
                cur.request.endAudio();
                cur.task.cancel();
            }
            if running.load(Ordering::Acquire) {
                let deadline = Instant::now() + CANCEL_WAIT_TIMEOUT;
                let mut msgs = Vec::with_capacity(4);
                while Instant::now() < deadline && !cur.finished && running.load(Ordering::Acquire)
                {
                    let remaining = deadline.saturating_duration_since(Instant::now());
                    msgs.clear();
                    inbox.wait_timeout(remaining.min(Duration::from_millis(25)), &mut msgs);
                    for msg in msgs.drain(..) {
                        if let DelegateMessage::Finished { gen, .. } = msg {
                            if gen == cur.generation {
                                cur.finished = true;
                            }
                        }
                    }
                }
            }
            cur.finished = true;
        }
    }

    // Fully drop the old request/task/delegate (drain serial queue + release ObjC objects)
    // BEFORE starting the fresh request.
    drop(active.take());

    if !running.load(Ordering::Acquire) {
        return;
    }

    *generation += 1;
    let next_gen = *generation;
    sm.on_new_request();

    let next_task = autoreleasepool(|_| unsafe {
        ActiveRecognitionTask::start(recognizer, queue, next_gen, Arc::clone(inbox))
    });
    *active = Some(next_task);
}
