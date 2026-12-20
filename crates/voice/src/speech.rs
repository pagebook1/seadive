use std::io::{BufWriter, Write};
use std::os::unix::fs::PermissionsExt;
use std::sync::Mutex;
use std::time::Duration;

use anyhow::{bail, Context};
use objc2::rc::{autoreleasepool, Retained};
use objc2::runtime::ProtocolObject;
use objc2::{define_class, msg_send, AnyThread, DefinedClass};
use objc2_foundation::{
    NSArray, NSLocale, NSObject, NSObjectProtocol, NSOperationQueue, NSString, NSURL,
};
use objc2_speech::{
    SFSpeechRecognitionRequest, SFSpeechRecognitionResult, SFSpeechRecognitionTask,
    SFSpeechRecognitionTaskDelegate, SFSpeechRecognitionTaskHint, SFSpeechRecognizer,
    SFSpeechURLRecognitionRequest,
};
use tempfile::{Builder, NamedTempFile};

use crate::audio::{debug_audio_enabled, write_wav_to};
use crate::Recording;

pub(crate) const RECOGNITION_TIMEOUT: Duration = Duration::from_secs(45);
pub(crate) const PERMISSION_TIMEOUT: Duration = Duration::from_secs(120);

const HINTS: &[&str] = &[
    "Facebook",
    "Messenger",
    "Instagram",
    "WhatsApp",
    "TikTok",
    "GitHub",
    "GitHub.com",
    "YouTube",
    "Google Chrome",
    "Safari",
    "Firefox",
    "Gmail",
    "Google Drive",
    "Slack",
    "Discord",
    "Spotify",
    "Notion",
    "Figma",
    "Zoom",
    "VS Code",
    "Xcode",
    "Terminal",
    "TextEdit",
    "Calculator",
    "Finder",
    "System Settings",
    "Seadive",
];

/// Apply the same vocabulary to each fresh live request and to push-to-talk.
pub(crate) fn configure_request(request: &SFSpeechRecognitionRequest, partials: bool) {
    let hints: Vec<_> = HINTS.iter().map(|s| NSString::from_str(s)).collect();
    // SAFETY: The request is configured before recognition starts. Speech
    // copies the typed array of short phrases (well below its limit of 100).
    unsafe {
        request.setRequiresOnDeviceRecognition(true);
        request.setShouldReportPartialResults(partials);
        request.setTaskHint(SFSpeechRecognitionTaskHint::Dictation);
        request.setAddsPunctuation(true);
        request.setContextualStrings(&NSArray::from_retained_slice(&hints));
    }
}

type TranscriptResult = Result<String, String>;
type TranscriptSender = tokio::sync::oneshot::Sender<TranscriptResult>;

/// Drop guard that cancels an unfinished `SFSpeechRecognitionTask`, drains the serial
/// `NSOperationQueue`, and releases `task`, then `queue`, then `_delegate` (Rust drops fields
/// in declaration order after `Drop::drop`).
struct RecognitionTaskGuard {
    task: Retained<SFSpeechRecognitionTask>,
    queue: Retained<NSOperationQueue>,
    _delegate: Retained<SpeechDelegate>,
    completed: bool,
}

impl RecognitionTaskGuard {
    fn new(
        task: Retained<SFSpeechRecognitionTask>,
        queue: Retained<NSOperationQueue>,
        delegate: Retained<SpeechDelegate>,
    ) -> Self {
        Self {
            task,
            queue,
            _delegate: delegate,
            completed: false,
        }
    }

    fn mark_completed(&mut self) {
        self.completed = true;
    }
}

impl Drop for RecognitionTaskGuard {
    fn drop(&mut self) {
        // SAFETY: `self.task` and `self.queue` are valid retained Objective-C objects.
        // Cancelling an unfinished task and draining the serial queue guarantees no
        // delegate callback is executing or queued before `_delegate` is released.
        unsafe {
            if !self.completed {
                self.task.cancel();
            }
            self.queue.waitUntilAllOperationsAreFinished();
        }
    }
}

/// Accumulates finalized speech segments across pauses until the task finishes.
pub(crate) struct TranscriptAccumulator {
    segments: Vec<String>,
    tx: Option<TranscriptSender>,
}

impl TranscriptAccumulator {
    pub(crate) fn new(tx: TranscriptSender) -> Self {
        Self {
            segments: Vec::new(),
            tx: Some(tx),
        }
    }

    /// Partial hypotheses are intentionally ignored; only finalized segments are accumulated.
    #[cfg(test)]
    pub(crate) fn on_hypothesis(&mut self, _text: &str) {}

    pub(crate) fn on_final_result(&mut self, text: &str) {
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.segments.last().map(String::as_str) == Some(trimmed) {
            return;
        }
        if !self.segments.is_empty() {
            let existing = self.segments.join(" ");
            if let Some(rest) = trimmed.strip_prefix(&existing) {
                let on_boundary = rest
                    .chars()
                    .next()
                    .is_none_or(|c| c.is_whitespace() || c.is_ascii_punctuation());
                if on_boundary {
                    self.segments.clear();
                    self.segments.push(trimmed.to_string());
                    return;
                }
            }
        }
        self.segments.push(trimmed.to_string());
    }

    pub(crate) fn on_finish(
        &mut self,
        successfully: bool,
        error_msg: Option<String>,
    ) -> Option<(TranscriptSender, TranscriptResult)> {
        let joined = self.segments.join(" ");
        let tx = self.tx.take()?;
        let outcome = if !joined.is_empty() {
            Ok(joined)
        } else if !successfully {
            Err(error_msg.unwrap_or_else(|| {
                "speech recognition task did not finish successfully".to_string()
            }))
        } else {
            Ok(String::new())
        };
        Some((tx, outcome))
    }
}

struct DelegateIvars {
    state: Mutex<TranscriptAccumulator>,
}

define_class!(
    // SAFETY:
    // - The superclass `NSObject` has no subclassing requirements.
    // - `SpeechDelegate` does not implement `Drop`.
    #[unsafe(super(NSObject))]
    #[name = "UpdraftSpeechTaskDelegate"]
    #[ivars = DelegateIvars]
    struct SpeechDelegate;

    unsafe impl NSObjectProtocol for SpeechDelegate {}

    unsafe impl SFSpeechRecognitionTaskDelegate for SpeechDelegate {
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
            if debug_audio_enabled() {
                tracing::info!(segment = %text, "speech delegate finished recognition segment");
            }
            if let Ok(mut acc) = self.ivars().state.lock() {
                acc.on_final_result(&text);
            }
        }

        #[unsafe(method(speechRecognitionTask:didFinishSuccessfully:))]
        fn did_finish_successfully(&self, task: &SFSpeechRecognitionTask, successfully: bool) {
            // SAFETY: `task` is a valid `SFSpeechRecognitionTask` reference from Speech framework.
            let error_msg = unsafe { task.error().map(|e| e.localizedDescription().to_string()) };
            if debug_audio_enabled() {
                tracing::info!(successfully, error = ?error_msg, "speech delegate task finished");
            }
            // Drop the MutexGuard before sending on `tx` so the waiting thread cannot race
            // with this callback still holding a lock on `self.ivars().state`.
            let pending = self
                .ivars()
                .state
                .lock()
                .ok()
                .and_then(|mut acc| acc.on_finish(successfully, error_msg));
            if let Some((tx, outcome)) = pending {
                let _ = tx.send(outcome);
            }
        }
    }
);

impl SpeechDelegate {
    fn new(tx: tokio::sync::oneshot::Sender<Result<String, String>>) -> Retained<Self> {
        let this = Self::alloc().set_ivars(DelegateIvars {
            state: Mutex::new(TranscriptAccumulator::new(tx)),
        });
        // SAFETY: `NSObject::init` is the designated initializer for `NSObject`.
        unsafe { msg_send![super(this), init] }
    }
}

/// Create a temporary WAV file with a random name and `0600` permissions, guard first, then write.
pub(crate) fn create_temp_wav(recording: &Recording) -> anyhow::Result<NamedTempFile> {
    let mut temp_file = Builder::new()
        .prefix("updraft-voice-")
        .suffix(".wav")
        .tempfile()
        .context("failed to create temporary WAV file")?;

    // Explicitly ensure owner-only read/write permissions (0600).
    let perms = std::fs::Permissions::from_mode(0o600);
    temp_file
        .as_file()
        .set_permissions(perms)
        .context("failed to set 0600 permissions on temporary WAV file")?;

    {
        let mut writer = BufWriter::new(temp_file.as_file_mut());
        write_wav_to(&mut writer, recording)?;
        writer
            .flush()
            .context("failed to flush temporary WAV file")?;
    }

    Ok(temp_file)
}

/// Run a blocking closure without starving a Tokio multi-threaded worker pool.
pub(crate) fn run_blocking<T, F>(f: F) -> T
where
    F: FnOnce() -> T,
{
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(f)
        }
        _ => f(),
    }
}

/// Await a `tokio::sync::oneshot::Receiver` with a strict timeout.
pub(crate) fn recv_oneshot_timeout<T: Send + 'static>(
    rx: tokio::sync::oneshot::Receiver<T>,
    timeout: Duration,
) -> anyhow::Result<T> {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) if handle.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| {
                handle.block_on(async move {
                    match tokio::time::timeout(timeout, rx).await {
                        Ok(Ok(val)) => Ok(val),
                        Ok(Err(_)) => {
                            Err(anyhow::anyhow!("callback dropped without sending a result"))
                        }
                        Err(_) => Err(anyhow::anyhow!(
                            "timed out after {}s waiting for macOS callback",
                            timeout.as_secs()
                        )),
                    }
                })
            })
        }
        _ => std::thread::spawn(move || {
            let rt = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .context("failed to build helper tokio runtime")?;
            rt.block_on(async move {
                match tokio::time::timeout(timeout, rx).await {
                    Ok(Ok(val)) => Ok(val),
                    Ok(Err(_)) => Err(anyhow::anyhow!("callback dropped without sending a result")),
                    Err(_) => Err(anyhow::anyhow!(
                        "timed out after {}s waiting for macOS callback",
                        timeout.as_secs()
                    )),
                }
            })
        })
        .join()
        .map_err(|_| anyhow::anyhow!("callback wait thread panicked"))?,
    }
}

/// Select the first locale from (preferred language, current locale, en-US) whose
/// `SFSpeechRecognizer` exists and supports on-device recognition.
///
/// # Safety
/// Must be called within an autorelease pool on macOS.
pub(crate) unsafe fn select_on_device_recognizer() -> anyhow::Result<Retained<SFSpeechRecognizer>> {
    let mut candidates: Vec<Retained<NSLocale>> = Vec::with_capacity(3);

    if let Some(preferred_lang) = NSLocale::preferredLanguages().firstObject() {
        candidates.push(NSLocale::initWithLocaleIdentifier(
            NSLocale::alloc(),
            &preferred_lang,
        ));
    }
    candidates.push(NSLocale::currentLocale());
    let en_us = NSString::from_str("en-US");
    candidates.push(NSLocale::initWithLocaleIdentifier(
        NSLocale::alloc(),
        &en_us,
    ));

    let mut tried = Vec::with_capacity(3);
    for locale in candidates {
        let locale_id = locale.localeIdentifier().to_string();
        if tried.contains(&locale_id) {
            continue;
        }
        tried.push(locale_id.clone());

        if let Some(recognizer) =
            SFSpeechRecognizer::initWithLocale(SFSpeechRecognizer::alloc(), &locale)
        {
            if recognizer.supportsOnDeviceRecognition() {
                if debug_audio_enabled() {
                    tracing::info!(
                        locale = %locale_id,
                        "selected on-device SFSpeechRecognizer locale"
                    );
                }
                return Ok(recognizer);
            }
        }
    }

    bail!(
        "on-device speech recognition is unavailable for locales [{}] (cloud fallback is disabled)",
        tried.join(", ")
    );
}

/// Transcribe a [`Recording`] on-device using the macOS Speech framework.
pub fn transcribe(recording: &Recording) -> anyhow::Result<String> {
    if recording.samples.is_empty() {
        return Ok(String::new());
    }

    run_blocking(|| transcribe_inner(recording))
}

/// The bundled SpeechAnalyzer transcriber supports English only. Keep the
/// existing locale selection for other languages and older systems.
fn try_speech_analyzer(recording: &Recording) -> Option<String> {
    use crate::audio::TARGET_SAMPLE_RATE;
    use std::process::Stdio;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    if recording.sample_rate != TARGET_SAMPLE_RATE
        || recording.samples.len() > 60 * TARGET_SAMPLE_RATE as usize
    {
        return None;
    }
    let helper = std::env::current_exe()
        .ok()?
        .with_file_name("seadive-speech");
    if !helper.symlink_metadata().ok()?.is_file() {
        return None;
    }
    let language = autoreleasepool(|_| {
        NSLocale::preferredLanguages()
            .firstObject()
            .map(|s| s.to_string())
    })?;
    if language.split(['-', '_']).next()? != "en" {
        return None;
    }

    // This synchronous API can run inside a current-thread runtime. Isolate
    // the async pipes so even a helper stalled before reading PCM times out.
    std::thread::scope(|scope| {
        std::thread::Builder::new()
            .spawn_scoped(scope, || {
                let runtime = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .ok()?;
                runtime.block_on(async {
                    let mut child = tokio::process::Command::new(helper)
                        .args(HINTS.iter().flat_map(|hint| ["--hint", *hint]))
                        .stdin(Stdio::piped())
                        .stdout(Stdio::piped())
                        .stderr(Stdio::null())
                        .kill_on_drop(true)
                        .spawn()
                        .ok()?;
                    let exchange = async {
                        let mut input = child.stdin.take()?;
                        let pcm: Vec<u8> = recording
                            .samples
                            .iter()
                            .flat_map(|s| s.to_le_bytes())
                            .collect();
                        input.write_all(&pcm).await.ok()?;
                        drop(input);
                        let mut text = String::new();
                        child
                            .stdout
                            .take()?
                            .take(16385)
                            .read_to_string(&mut text)
                            .await
                            .ok()?;
                        if text.len() > 16384 || !child.wait().await.ok()?.success() {
                            return None;
                        }
                        let text = text.trim();
                        (!text.is_empty()).then(|| text.to_owned())
                    };
                    match tokio::time::timeout(Duration::from_secs(3), exchange).await {
                        Ok(Some(text)) => Some(text),
                        _ => {
                            let _ = child.kill().await;
                            None
                        }
                    }
                })
            })
            .ok()?
            .join()
            .ok()?
    })
}

fn transcribe_inner(recording: &Recording) -> anyhow::Result<String> {
    if let Some(text) = try_speech_analyzer(recording) {
        return Ok(text);
    }
    // Create the NamedTempFile drop guard first (random name, 0600 perms), then write WAV data.
    let temp_wav = create_temp_wav(recording)?;
    let path_str = temp_wav
        .path()
        .to_str()
        .context("temporary WAV path is not valid UTF-8")?
        .to_owned();

    let result = autoreleasepool(|_| {
        // SAFETY: All Objective-C calls below use valid allocated/retained Foundation and Speech
        // objects within an autorelease pool; `delegate` and `queue` outlive `task_guard`.
        unsafe {
            let recognizer = select_on_device_recognizer()?;

            if !recognizer.isAvailable() {
                bail!("macOS Speech recognizer is currently unavailable");
            }

            // Use a dedicated serial NSOperationQueue so callbacks never depend on the main run loop.
            let queue = NSOperationQueue::new();
            queue.setMaxConcurrentOperationCount(1);
            recognizer.setQueue(&queue);

            let ns_path = NSString::from_str(&path_str);
            let url = NSURL::fileURLWithPath(&ns_path);
            let request = SFSpeechURLRecognitionRequest::initWithURL(
                SFSpeechURLRecognitionRequest::alloc(),
                &url,
            );
            configure_request(&request, false);

            let (tx, rx) = tokio::sync::oneshot::channel::<Result<String, String>>();
            let delegate = SpeechDelegate::new(tx);
            let delegate_proto = ProtocolObject::from_ref(&*delegate);

            let task = recognizer.recognitionTaskWithRequest_delegate(&request, delegate_proto);
            let mut task_guard = RecognitionTaskGuard::new(task, queue, delegate);

            // On completion, error, or 45 s timeout, `task_guard` cancels if unfinished,
            // drains `queue`, and drops `task`, `queue`, then `delegate` in order; `temp_wav`
            // deletes the file on drop.
            let outcome = recv_oneshot_timeout(rx, RECOGNITION_TIMEOUT)
                .context("speech recognition failed to complete")?;
            task_guard.mark_completed();

            drop(task_guard);

            outcome.map_err(|msg| anyhow::anyhow!("speech recognition error: {msg}"))
        }
    });

    drop(temp_wav);
    result
}
