use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use updraft_voice::{LiveEvent, LiveListener, Recorder};

use crate::agent_runner;
use crate::live_session::{LiveAction, LiveSession};
use crate::state::{self, AppState};

const HOLD_THRESHOLD_MS: u64 = 300;
const LEVEL_POLL_MS: u64 = 33; // ~30 Hz
/// How often the live session checks settle and idle timers.
const LIVE_TICK_MS: u64 = 100;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoicePhase {
    Idle,
    Starting,
    Recording,
    Transcribing,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StartOutcome {
    EnteredRecording,
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StopAction {
    CancelPendingStart,
    StopAndTranscribe,
    Noop,
}

/// Pure lock-protected state machine shared by push-to-talk and live listening:
/// `Idle -> Starting -> Recording -> Transcribing -> Idle` (with cancellation during `Starting`).
/// For live listening, `Recording` means listening and `Transcribing` means shutting down.
struct VoiceMachine {
    phase: VoicePhase,
    cancel: Arc<AtomicBool>,
}

impl VoiceMachine {
    fn new() -> Self {
        Self {
            phase: VoicePhase::Idle,
            cancel: Arc::new(AtomicBool::new(false)),
        }
    }

    fn begin_start(&mut self) -> Option<Arc<AtomicBool>> {
        if self.phase != VoicePhase::Idle {
            return None;
        }
        self.phase = VoicePhase::Starting;
        let cancel = Arc::new(AtomicBool::new(false));
        self.cancel = Arc::clone(&cancel);
        Some(cancel)
    }

    fn finish_start_ok(&mut self, cancel: &Arc<AtomicBool>) -> StartOutcome {
        if self.phase == VoicePhase::Starting && !cancel.load(Ordering::SeqCst) {
            self.phase = VoicePhase::Recording;
            StartOutcome::EnteredRecording
        } else {
            if self.phase == VoicePhase::Starting {
                self.phase = VoicePhase::Idle;
            }
            StartOutcome::Cancelled
        }
    }

    fn finish_start_err(&mut self) {
        if self.phase == VoicePhase::Starting {
            self.phase = VoicePhase::Idle;
        }
    }

    fn request_stop(&mut self) -> StopAction {
        match self.phase {
            VoicePhase::Starting => {
                self.cancel.store(true, Ordering::SeqCst);
                StopAction::CancelPendingStart
            }
            VoicePhase::Recording => {
                self.cancel.store(true, Ordering::SeqCst);
                self.phase = VoicePhase::Transcribing;
                StopAction::StopAndTranscribe
            }
            VoicePhase::Idle | VoicePhase::Transcribing => StopAction::Noop,
        }
    }

    fn finish_transcribing(&mut self) {
        if self.phase == VoicePhase::Transcribing {
            self.phase = VoicePhase::Idle;
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceEventPayload {
    pub state: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
pub struct VoiceTranscriptPayload {
    pub text: String,
}

/// Live words for the island while listening.
#[derive(Debug, Clone, Serialize)]
pub struct VoicePartialPayload {
    pub text: String,
    #[serde(rename = "final")]
    pub is_final: bool,
}

#[derive(Debug, Clone, Serialize)]
struct VoiceWarningPayload {
    message: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceKind {
    PushToTalk,
    Live,
}

/// How a shortcut release is interpreted, from the measured press duration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReleaseKind {
    /// The hold started push-to-talk recording: stop and transcribe.
    PushToTalkStop,
    /// A short press: toggle live listening.
    Tap { live_was_active: bool },
    /// Held past the threshold without starting a recording (busy): do nothing.
    LongPressIgnored,
}

#[derive(Debug, Clone, Copy)]
struct Press {
    id: u64,
    pressed_at: Instant,
    started_recording: bool,
    live_was_active: bool,
}

/// Pure tracker for one global-shortcut press at a time. Each key-down gets an id; the hold
/// timer only acts if its id is still the current press, and tap vs hold is decided by the
/// time measured between key-down and key-up, not by which task ran first.
#[derive(Debug, Default)]
struct PressTracker {
    next_id: u64,
    current: Option<Press>,
}

impl PressTracker {
    /// Records a key-down. Returns `None` for OS key-repeat while already held.
    fn press(&mut self, now: Instant, live_was_active: bool) -> Option<u64> {
        if self.current.is_some() {
            return None;
        }
        self.next_id = self.next_id.wrapping_add(1);
        let id = self.next_id;
        self.current = Some(Press {
            id,
            pressed_at: now,
            started_recording: false,
            live_was_active,
        });
        Some(id)
    }

    fn is_current(&self, id: u64) -> bool {
        self.current.is_some_and(|p| p.id == id)
    }

    /// Marks push-to-talk as started for press `id`; `false` if that press already ended.
    fn mark_recording(&mut self, id: u64) -> bool {
        match self.current.as_mut() {
            Some(p) if p.id == id => {
                p.started_recording = true;
                true
            }
            _ => false,
        }
    }

    /// Records a key-up and classifies the press.
    fn release(&mut self, now: Instant) -> Option<(u64, ReleaseKind)> {
        let p = self.current.take()?;
        let held = now.saturating_duration_since(p.pressed_at);
        let kind = if p.started_recording {
            ReleaseKind::PushToTalkStop
        } else if held < Duration::from_millis(HOLD_THRESHOLD_MS) {
            ReleaseKind::Tap {
                live_was_active: p.live_was_active,
            }
        } else {
            ReleaseKind::LongPressIgnored
        };
        Some((p.id, kind))
    }
}

struct VoiceInner {
    machine: VoiceMachine,
    kind: Option<VoiceKind>,
    recorder: Option<Recorder>,
    level_task: Option<JoinHandle<()>>,
    presses: PressTracker,
    press_timer: Option<JoinHandle<()>>,
    live: Option<Arc<LiveListener>>,
    live_stop: Option<CancellationToken>,
}

impl VoiceInner {
    fn clear_kind_if_idle(&mut self) {
        if self.machine.phase == VoicePhase::Idle {
            self.kind = None;
        }
    }
}

pub struct VoiceController {
    inner: Mutex<VoiceInner>,
}

impl Default for VoiceController {
    fn default() -> Self {
        Self::new()
    }
}

impl VoiceController {
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(VoiceInner {
                machine: VoiceMachine::new(),
                kind: None,
                recorder: None,
                level_task: None,
                presses: PressTracker::default(),
                press_timer: None,
                live: None,
                live_stop: None,
            }),
        }
    }

    fn emit_voice(app: &AppHandle, state: &'static str, message: Option<String>) {
        let _ = app.emit("voice", VoiceEventPayload { state, message });
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VoiceInner> {
        self.inner.lock().expect("voice lock poisoned")
    }

    /// `true` while a live listening session is starting or running.
    pub fn is_live(&self) -> bool {
        self.lock().kind == Some(VoiceKind::Live)
    }

    pub(crate) fn live_token(&self) -> Option<CancellationToken> {
        self.lock().live_stop.clone()
    }

    /// Called when the global shortcut (Option+Space) is pressed.
    /// A short press toggles live listening (on release). Holding past 300 ms with nothing
    /// running is push-to-talk (the fallback).
    pub fn on_shortcut_pressed(&self, app: AppHandle) {
        let is_task_running = app.state::<AppState>().is_task_running();

        let mut inner = self.lock();
        let live_active = inner.kind == Some(VoiceKind::Live);
        let Some(press_id) = inner.presses.press(Instant::now(), live_active) else {
            // Ignore OS key-repeat events while already held.
            return;
        };

        if live_active || is_task_running || inner.kind.is_some() {
            return;
        }

        let app_clone = app.clone();
        let timer = tauri::async_runtime::spawn(async move {
            tokio::time::sleep(Duration::from_millis(HOLD_THRESHOLD_MS)).await;
            let st = app_clone.state::<AppState>();
            if st.is_task_running() {
                return;
            }
            // Transition Idle -> Starting under the same lock that marks the press as
            // recording, and only for the press that armed this timer.
            let cancel = {
                let mut guard = st.voice.lock();
                if !guard.presses.is_current(press_id) || guard.kind.is_some() {
                    return;
                }
                let Some(cancel) = guard.machine.begin_start() else {
                    return;
                };
                guard.kind = Some(VoiceKind::PushToTalk);
                guard.presses.mark_recording(press_id);
                cancel
            };

            state::show_taskbar(&app_clone, false);
            let _ = st.voice.run_start(app_clone.clone(), cancel).await;
        });

        inner.press_timer = Some(timer);
    }

    /// Called when the global shortcut (Option+Space) is released.
    /// After a push-to-talk hold: stops and transcribes. After a tap: ends live listening if it
    /// was on, otherwise shows the island and starts live listening.
    pub fn on_shortcut_released(&self, app: AppHandle) {
        let kind = {
            let mut inner = self.lock();
            let Some((_, kind)) = inner.presses.release(Instant::now()) else {
                return;
            };
            let timer = inner.press_timer.take();
            if kind != ReleaseKind::PushToTalkStop {
                if let Some(timer) = timer {
                    // Recording never started for this press, so aborting the timer is safe.
                    timer.abort();
                }
            }
            kind
        };

        match kind {
            ReleaseKind::PushToTalkStop => self.stop_recording(app),
            ReleaseKind::Tap {
                live_was_active: true,
            } => self.stop_live(&app),
            ReleaseKind::Tap {
                live_was_active: false,
            } => {
                if !self.is_busy() {
                    state::show_taskbar(&app, false);
                    tauri::async_runtime::spawn(async move {
                        let voice = Arc::clone(&app.state::<AppState>().voice);
                        let _ = voice.start_live(app).await;
                    });
                }
            }
            ReleaseKind::LongPressIgnored => {}
        }
    }

    fn is_busy(&self) -> bool {
        self.lock().kind.is_some()
    }

    /// Stops whichever voice input is active (mic button / Esc).
    pub fn stop_any(&self, app: AppHandle) {
        let kind = self.lock().kind;
        match kind {
            Some(VoiceKind::Live) => self.stop_live(&app),
            Some(VoiceKind::PushToTalk) => self.stop_recording(app),
            None => {}
        }
    }

    // ---------------------------------------------------------------- live listening

    /// Starts a continuous live listening session. No-op if any voice input is already active.
    pub async fn start_live(&self, app: AppHandle) -> Result<(), String> {
        let cancel = {
            let mut inner = self.lock();
            if inner.kind.is_some() {
                return Ok(());
            }
            let Some(cancel) = inner.machine.begin_start() else {
                return Ok(());
            };
            inner.kind = Some(VoiceKind::Live);
            cancel
        };

        Self::emit_voice(&app, "starting", None);

        let (tx, rx) = mpsc::unbounded_channel::<LiveEvent>();
        let app_cb = app.clone();
        let start_res = tokio::task::spawn_blocking(move || {
            LiveListener::start(move |ev| match ev {
                LiveEvent::Level(level) => {
                    let _ = app_cb.emit("voice-level", level.clamp(0.0, 1.0));
                }
                other => {
                    let _ = tx.send(other);
                }
            })
        })
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));

        match start_res {
            Ok(listener) => {
                let listener = Arc::new(listener);
                let token = CancellationToken::new();
                let entered = {
                    let mut inner = self.lock();
                    let outcome = inner.machine.finish_start_ok(&cancel);
                    if outcome == StartOutcome::EnteredRecording {
                        inner.live = Some(Arc::clone(&listener));
                        inner.live_stop = Some(token.clone());
                        true
                    } else {
                        // Keep `kind` set until the mic is torn down so no new session or
                        // push-to-talk can overlap the teardown.
                        false
                    }
                };

                if !entered {
                    let _ = tokio::task::spawn_blocking(move || listener.stop()).await;
                    {
                        let mut inner = self.lock();
                        inner.clear_kind_if_idle();
                    }
                    Self::emit_voice(&app, "idle", None);
                    return Ok(());
                }

                Self::emit_voice(&app, "listening", None);
                tauri::async_runtime::spawn(drive_live(app, listener, rx, token));
                Ok(())
            }
            Err(err) => {
                {
                    let mut inner = self.lock();
                    inner.machine.finish_start_err();
                    inner.clear_kind_if_idle();
                }
                Self::emit_voice(&app, "error", Some(err.clone()));
                Err(err)
            }
        }
    }

    /// Ends the live listening session (idempotent; safe to call from the session driver).
    pub fn stop_live(&self, app: &AppHandle) {
        let (listener, token) = {
            let mut inner = self.lock();
            if inner.kind != Some(VoiceKind::Live) {
                return;
            }
            match inner.machine.request_stop() {
                StopAction::StopAndTranscribe => (inner.live.take(), inner.live_stop.take()),
                // The in-flight start sees the cancel flag and cleans up itself.
                StopAction::CancelPendingStart | StopAction::Noop => return,
            }
        };

        if let Some(token) = token {
            token.cancel();
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            if let Some(listener) = listener {
                let _ = tokio::task::spawn_blocking(move || listener.stop()).await;
            }
            {
                let st = app.state::<AppState>();
                let mut inner = st.voice.lock();
                inner.machine.finish_transcribing();
                inner.clear_kind_if_idle();
            }
            Self::emit_voice(&app, "idle", None);
        });
    }

    // ---------------------------------------------------------------- push-to-talk

    async fn run_start(&self, app: AppHandle, cancel: Arc<AtomicBool>) -> Result<(), String> {
        // Fast path: released before Recorder::start() even began.
        if cancel.load(Ordering::SeqCst) {
            {
                let mut inner = self.lock();
                let _ = inner.machine.finish_start_ok(&cancel);
                inner.clear_kind_if_idle();
            }
            Self::emit_voice(&app, "idle", None);
            return Ok(());
        }

        let start_res = tokio::task::spawn_blocking(Recorder::start)
            .await
            .map_err(|e| e.to_string())
            .and_then(|r| r.map_err(|e| e.to_string()));

        match start_res {
            Ok(recorder) => {
                let outcome = {
                    let mut inner = self.lock();
                    let outcome = inner.machine.finish_start_ok(&cancel);
                    if outcome == StartOutcome::EnteredRecording {
                        inner.recorder = Some(recorder);
                        None
                    } else {
                        inner.clear_kind_if_idle();
                        Some(recorder)
                    }
                };

                if let Some(cancelled_recorder) = outcome {
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = cancelled_recorder.stop();
                    })
                    .await;
                    Self::emit_voice(&app, "idle", None);
                    return Ok(());
                }

                let app_level = app.clone();
                let cancel_level = Arc::clone(&cancel);
                let level_task = tauri::async_runtime::spawn(async move {
                    let mut interval = tokio::time::interval(Duration::from_millis(LEVEL_POLL_MS));
                    loop {
                        interval.tick().await;
                        if cancel_level.load(Ordering::SeqCst) {
                            break;
                        }
                        let lvl = {
                            let st = app_level.state::<AppState>();
                            let guard = st.voice.lock();
                            guard.recorder.as_ref().map(|r| r.level().clamp(0.0, 1.0))
                        };
                        match lvl {
                            Some(v) => {
                                let _ = app_level.emit("voice-level", v);
                            }
                            None => break,
                        }
                    }
                });

                {
                    let mut inner = self.lock();
                    if inner.machine.phase == VoicePhase::Recording {
                        inner.level_task = Some(level_task);
                    } else {
                        level_task.abort();
                    }
                }

                Self::emit_voice(&app, "recording", None);
                Ok(())
            }
            Err(err) => {
                {
                    let mut inner = self.lock();
                    inner.machine.finish_start_err();
                    inner.recorder = None;
                    inner.clear_kind_if_idle();
                }
                Self::emit_voice(&app, "error", Some(err.clone()));
                Err(err)
            }
        }
    }

    /// Stops a push-to-talk recording (or cancels an in-flight start) and transcribes it.
    pub fn stop_recording(&self, app: AppHandle) {
        let recorder = {
            let mut inner = self.lock();
            if inner.kind != Some(VoiceKind::PushToTalk) {
                return;
            }
            match inner.machine.request_stop() {
                StopAction::StopAndTranscribe => {
                    if let Some(handle) = inner.level_task.take() {
                        handle.abort();
                    }
                    inner.recorder.take()
                }
                StopAction::CancelPendingStart | StopAction::Noop => None,
            }
        };

        if let Some(rec) = recorder {
            self.transcribe_and_run(app, rec);
        }
    }

    fn transcribe_and_run(&self, app: AppHandle, recorder: Recorder) {
        Self::emit_voice(&app, "transcribing", None);

        tauri::async_runtime::spawn(async move {
            let transcribe_res = tokio::task::spawn_blocking(move || {
                let recording = recorder.stop()?;
                updraft_voice::transcribe(&recording)
            })
            .await;

            // Transition Transcribing -> Idle before launching task / reporting result.
            {
                let st = app.state::<AppState>();
                let mut inner = st.voice.lock();
                inner.machine.finish_transcribing();
                inner.clear_kind_if_idle();
            }

            match transcribe_res {
                Ok(Ok(text)) => {
                    let trimmed = app.state::<AppState>().vocabulary.correct(text.trim());
                    if trimmed.is_empty() {
                        Self::emit_voice(&app, "idle", Some("No speech detected".to_string()));
                        return;
                    }

                    let _ = app.emit(
                        "voice-transcript",
                        VoiceTranscriptPayload {
                            text: trimmed.clone(),
                        },
                    );

                    if agent_runner::send_update(&app, trimmed.clone()) {
                        Self::emit_voice(&app, "idle", None);
                        return;
                    }
                    match agent_runner::start_task(&app, trimmed).await {
                        Ok(()) => {
                            Self::emit_voice(&app, "idle", None);
                        }
                        Err(err) => {
                            Self::emit_voice(&app, "error", Some(err));
                        }
                    }
                }
                Ok(Err(err)) => {
                    Self::emit_voice(&app, "error", Some(err.to_string()));
                }
                Err(join_err) => {
                    Self::emit_voice(&app, "error", Some(join_err.to_string()));
                }
            }
        });
    }
}

/// Attempts to wait for a finishing task to clear before starting speech as a new task.
const START_RETRY_INTERVAL_MS: u64 = 50;
const START_RETRY_ATTEMPTS: u32 = 60; // ~3 s

/// Starts `text` as a task. If a previous task is still cleaning up, waits for it (or hands the
/// words to a newly running task that accepts revisions) instead of dropping them.
async fn start_from_speech(
    app: &AppHandle,
    session: &mut LiveSession,
    text: String,
    token: &CancellationToken,
) {
    let _ = app.emit(
        "voice-transcript",
        VoiceTranscriptPayload { text: text.clone() },
    );
    let mut last_err = String::new();
    for _ in 0..START_RETRY_ATTEMPTS {
        match agent_runner::start_task(app, text.clone()).await {
            Ok(()) => {
                session.task_started();
                return;
            }
            Err(err) => {
                if !app.state::<AppState>().is_task_running() {
                    let _ = app.emit("agent-warning", VoiceWarningPayload { message: err });
                    return;
                }
                if agent_runner::send_update(app, text.clone()) {
                    return;
                }
                last_err = err;
            }
        }
        tokio::select! {
            _ = token.cancelled() => return,
            _ = tokio::time::sleep(Duration::from_millis(START_RETRY_INTERVAL_MS)) => {}
        }
    }
    let _ = app.emit("agent-warning", VoiceWarningPayload { message: last_err });
}

/// Drives one live listening session: feeds speech into [`LiveSession`] and runs its actions
/// one at a time, so a task start finishes registering before the next decision.
async fn drive_live(
    app: AppHandle,
    listener: Arc<LiveListener>,
    mut rx: mpsc::UnboundedReceiver<LiveEvent>,
    token: CancellationToken,
) {
    let mut session = LiveSession::new(Instant::now());
    let mut ticker = tokio::time::interval(Duration::from_millis(LIVE_TICK_MS));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let task_running = |app: &AppHandle| app.state::<AppState>().is_task_running();

    loop {
        let action = tokio::select! {
            biased;
            _ = token.cancelled() => return,
            ev = rx.recv() => match ev {
                None => break,
                Some(LiveEvent::Partial(text)) => {
                    let (corrected, known) = app.state::<AppState>().vocabulary.recognize(&text);
                    if !task_running(&app) {
                        if let Some(quiet) = crate::dictation::endpoint_hint(&corrected, known) {
                            listener.hint_complete_phrase(&text, quiet);
                        }
                    }
                    session.on_partial(&corrected, Instant::now());
                    let _ = app.emit(
                        "voice-partial",
                        VoicePartialPayload { text: session.partial().to_string(), is_final: false },
                    );
                    None
                }
                Some(LiveEvent::Final(text)) => {
                    let text = app.state::<AppState>().vocabulary.correct(&text);
                    let _ = app.emit(
                        "voice-partial",
                        VoicePartialPayload { text: text.trim().to_string(), is_final: true },
                    );
                    if task_running(&app) && matches!(
                        text.trim().trim_end_matches(['.', '!', '?']).to_ascii_lowercase().as_str(),
                        "stop" | "stop task" | "cancel" | "cancel task" | "never mind" | "nevermind"
                    ) {
                        agent_runner::stop_task(&app);
                        return;
                    }
                    session.on_final(&text, Instant::now(), task_running(&app))
                }
                Some(LiveEvent::Error(message)) => {
                    #[cfg(debug_assertions)]
                    eprintln!("[updraft-debug] error: {message}");
                    tracing::warn!(%message, "live listening error");
                    let _ = app.emit(
                        "agent-warning",
                        VoiceWarningPayload { message: format!("Voice: {message}") },
                    );
                    None
                }
                Some(LiveEvent::Level(_)) => None,
            },
            _ = ticker.tick() => {
                if !listener.is_running() {
                    break;
                }
                session.tick(Instant::now(), task_running(&app))
            }
        };

        match action {
            None => {}
            Some(LiveAction::StopListening) => break,
            Some(LiveAction::StartTask(text)) => {
                start_from_speech(&app, &mut session, text, &token).await;
            }
            Some(LiveAction::SendUpdate { text, fallback }) => {
                if !agent_runner::send_update(&app, text) {
                    // The task ended (or is ending): never drop the words, start them instead.
                    start_from_speech(&app, &mut session, fallback, &token).await;
                }
            }
        }
    }

    // Session ended on its own (idle timeout or the listener stopped).
    let voice = Arc::clone(&app.state::<AppState>().voice);
    voice.stop_live(&app);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn voice_machine_normal_lifecycle() {
        let mut m = VoiceMachine::new();
        assert_eq!(m.phase, VoicePhase::Idle);

        // Idle -> Starting
        let cancel = m.begin_start().expect("begin_start from Idle");
        assert_eq!(m.phase, VoicePhase::Starting);
        // Duplicate start while Starting is rejected.
        assert!(m.begin_start().is_none());

        // Starting -> Recording
        assert_eq!(m.finish_start_ok(&cancel), StartOutcome::EnteredRecording);
        assert_eq!(m.phase, VoicePhase::Recording);

        // Recording -> Transcribing
        assert_eq!(m.request_stop(), StopAction::StopAndTranscribe);
        assert_eq!(m.phase, VoicePhase::Transcribing);
        assert!(cancel.load(Ordering::SeqCst));

        // Stop while Transcribing is a no-op.
        assert_eq!(m.request_stop(), StopAction::Noop);
        assert!(m.begin_start().is_none());

        // Transcribing -> Idle
        m.finish_transcribing();
        assert_eq!(m.phase, VoicePhase::Idle);
    }

    #[test]
    fn voice_machine_release_during_start_cancels_cleanly() {
        let mut m = VoiceMachine::new();
        let cancel = m.begin_start().expect("begin_start");
        assert_eq!(m.phase, VoicePhase::Starting);

        // Key released while Recorder::start() is still in flight.
        assert_eq!(m.request_stop(), StopAction::CancelPendingStart);
        assert!(cancel.load(Ordering::SeqCst));
        assert_eq!(m.phase, VoicePhase::Starting);

        // When Recorder::start() completes, machine detects cancellation and returns to Idle.
        assert_eq!(m.finish_start_ok(&cancel), StartOutcome::Cancelled);
        assert_eq!(m.phase, VoicePhase::Idle);

        // Subsequent start succeeds cleanly with a fresh cancel flag.
        let cancel2 = m.begin_start().expect("second start");
        assert!(!cancel2.load(Ordering::SeqCst));
        assert_eq!(m.finish_start_ok(&cancel2), StartOutcome::EnteredRecording);
    }

    #[test]
    fn voice_machine_start_error_returns_to_idle() {
        let mut m = VoiceMachine::new();
        let _cancel = m.begin_start().expect("begin_start");
        m.finish_start_err();
        assert_eq!(m.phase, VoicePhase::Idle);
        assert_eq!(m.request_stop(), StopAction::Noop);
    }

    #[test]
    fn press_tracker_classifies_by_measured_duration() {
        let t0 = Instant::now();
        let mut p = PressTracker::default();

        let id = p.press(t0, false).expect("first press");
        assert!(p.press(t0 + Duration::from_millis(30), false).is_none(), "key repeat");
        assert_eq!(
            p.release(t0 + Duration::from_millis(299)),
            Some((id, ReleaseKind::Tap { live_was_active: false }))
        );

        // Long press with no recording (timer late or busy) is not a tap.
        let id2 = p.press(t0 + Duration::from_secs(1), true).expect("second press");
        assert_ne!(id, id2);
        assert_eq!(
            p.release(t0 + Duration::from_millis(1300)),
            Some((id2, ReleaseKind::LongPressIgnored))
        );

        // A short press while listening is a stop tap.
        let id3 = p.press(t0 + Duration::from_secs(2), true).expect("third press");
        assert_eq!(
            p.release(t0 + Duration::from_millis(2100)),
            Some((id3, ReleaseKind::Tap { live_was_active: true }))
        );
        assert_eq!(p.release(t0 + Duration::from_secs(3)), None);
    }

    #[test]
    fn press_tracker_ignores_stale_hold_timers() {
        let t0 = Instant::now();
        let mut p = PressTracker::default();

        let old = p.press(t0, false).expect("press");
        assert!(p.release(t0 + Duration::from_millis(100)).is_some());
        // A new press begins before the old press's timer runs.
        let new = p.press(t0 + Duration::from_millis(150), false).expect("press 2");
        assert!(!p.is_current(old));
        assert!(!p.mark_recording(old), "old timer must not start recording");

        // The current press's timer may start recording; its release is push-to-talk.
        assert!(p.mark_recording(new));
        assert_eq!(
            p.release(t0 + Duration::from_millis(600)),
            Some((new, ReleaseKind::PushToTalkStop))
        );
    }
}
