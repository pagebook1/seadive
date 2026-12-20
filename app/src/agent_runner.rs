use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use async_trait::async_trait;
use serde::Serialize;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::{mpsc, oneshot};
use tokio_util::sync::CancellationToken;
use updraft_brain::{Agent, AgentConfig, AgentEvent, Executor, Frame, Gate, Screen, StepStatus};
use updraft_os::{MacExecutor, MacScreen, MouseArm, StopKeyGuard, StopReason, StopTriggers};
use updraft_protocol::Command;

use crate::history::HistoryStore;
use crate::state::{self, AppState};

pub const MIN_TASK_CHARS: usize = 1;
pub const MAX_TASK_CHARS: usize = 4096;
const MOUSE_ARM_TAIL: Duration = Duration::from_millis(500);

const SCREEN_RECORDING_NOTICE: &str = "Seadive can't see your screen. Turn on Seadive in System Settings > Privacy & Security > Screen Recording, then quit and reopen Seadive.";
const ACCESSIBILITY_NOTICE: &str = "Seadive can't control your screen. Turn on Seadive in System Settings > Privacy & Security > Accessibility, then quit and reopen Seadive.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MissingPermission {
    ScreenRecording,
    Accessibility,
}

fn required_permission_missing(
    has_screen_recording: bool,
    has_accessibility: bool,
) -> Option<MissingPermission> {
    if !has_screen_recording {
        return Some(MissingPermission::ScreenRecording);
    }
    if !has_accessibility {
        return Some(MissingPermission::Accessibility);
    }
    None
}

fn missing_permission_message(missing: MissingPermission) -> &'static str {
    match missing {
        MissingPermission::ScreenRecording => SCREEN_RECORDING_NOTICE,
        MissingPermission::Accessibility => ACCESSIBILITY_NOTICE,
    }
}

fn should_emit_blind_capture_notice(suspicious: bool, already_warned: bool) -> bool {
    suspicious && !already_warned
}

/// Tasks always act, so the stop key watches double Esc and real mouse movement.
fn task_stop_triggers() -> StopTriggers {
    StopTriggers::act()
}

fn stop_result_message(reason: Option<StopReason>) -> &'static str {
    match reason {
        Some(StopReason::DoubleEsc) => "Stopped (Esc pressed twice)",
        Some(StopReason::MouseMove) => "Stopped (you moved the mouse)",
        None => "Stopped",
    }
}

struct MouseArmInner {
    active: usize,
    generation: u64,
}

#[derive(Clone)]
struct MouseArmController {
    arm: MouseArm,
    state: Arc<Mutex<MouseArmInner>>,
    tail: Duration,
}

impl MouseArmController {
    fn new(arm: MouseArm, tail: Duration) -> Self {
        Self {
            arm,
            state: Arc::new(Mutex::new(MouseArmInner {
                active: 0,
                generation: 0,
            })),
            tail,
        }
    }

    fn begin_call(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.active = st.active.saturating_add(1);
            st.generation = st.generation.wrapping_add(1);
            self.arm.set_armed(true);
        }
    }

    fn disarm_now(&self) {
        if let Ok(mut st) = self.state.lock() {
            st.generation = st.generation.wrapping_add(1);
            self.arm.set_armed(false);
        }
    }

    fn end_call(&self) {
        let target_gen = match self.state.lock() {
            Ok(mut st) => {
                st.active = st.active.saturating_sub(1);
                if st.active > 0 {
                    return;
                }
                st.generation = st.generation.wrapping_add(1);
                st.generation
            }
            Err(_) => return,
        };

        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            self.disarm_now();
            return;
        };

        let arm = self.arm.clone();
        let state = Arc::clone(&self.state);
        let tail = self.tail;
        handle.spawn(async move {
            tokio::time::sleep(tail).await;
            if let Ok(st) = state.lock() {
                if st.active == 0 && st.generation == target_gen {
                    arm.set_armed(false);
                }
            }
        });
    }
}

use crate::intent::TabMode;

async fn open_browser_link(url: &str, browser: Option<&str>, mode: TabMode) -> anyhow::Result<()> {
    let chrome = browser.map_or_else(updraft_os::chrome_is_default, |b| b == "Google Chrome");
    if chrome && url.starts_with("https://") {
        if updraft_os::navigate_chrome_tracked(url, mode == TabMode::Current, mode == TabMode::New).await? {
            return Ok(());
        }
        if mode == TabMode::Current {
            anyhow::bail!("Select a regular Chrome tab first. No new tab was opened.");
        }
    }
    updraft_os::launch_link_in(url, browser).await
}

struct BrowserExecutor {
    inner: MacExecutor,
    browser: Option<&'static str>,
    mode: TabMode,
    in_page: bool,
    chrome_navigation: bool,
    manage_tabs: bool,
    navigated: AtomicBool,
    workbench: Mutex<Option<updraft_os::WorkbenchTab>>,
}

#[async_trait]
impl Executor for BrowserExecutor {
    async fn run(&self, cmd: &Command, frame: &Frame) -> anyhow::Result<()> {
        if matches!(cmd, Command::Open { app } if app.eq_ignore_ascii_case("Chrome Workbench")) {
            let target = updraft_os::focus_workbench().await?;
            *self.workbench.lock().unwrap() = Some(target);
            return Ok(());
        }
        let bound = *self.workbench.lock().unwrap();
        if let Some(tab) = bound {
            if matches!(cmd, Command::Key { .. } | Command::Type { .. } | Command::Press { .. } | Command::Click { .. }) {
                tab.verify().await?;
            }
        }
        if self.manage_tabs {
            if let Command::Key { combo } = cmd {
                if crate::intent::creates_browser_surface(combo) {
                    anyhow::bail!("Use a URL command to navigate. Seadive manages the requested Chrome tab.");
                }
            }
        }
        if self.in_page {
            match cmd {
                Command::Url { .. } => anyhow::bail!("Use the controls on the existing page. Do not navigate away."),
                Command::Key { combo } if matches!(combo.to_ascii_lowercase().as_str(),
                    "cmd+t" | "cmd+n" | "cmd+l" | "cmd+w" | "cmd+shift+n") =>
                    anyhow::bail!("Stay on the current page and use its controls."),
                _ => {}
            }
        }
        if let Command::Url { url } = cmd {
            if self.chrome_navigation && url.starts_with("https://") {
                // A request for a new tab applies once, not to every research step.
                if self.navigated.load(Ordering::Relaxed) {
                    if !updraft_os::navigate_chrome_continuation(url).await? {
                        anyhow::bail!("The Chrome tab for this task is no longer available. No other tab was changed.");
                    }
                } else {
                    open_browser_link(url, self.browser, self.mode).await?;
                }
                self.navigated.store(true, Ordering::Relaxed);
                return Ok(());
            }
        }
        self.inner.run(cmd, frame).await
    }
}

struct ArmedExecutor<E> {
    inner: E,
    arm: Option<MouseArmController>,
}

#[async_trait]
impl<E: Executor> Executor for ArmedExecutor<E> {
    async fn run(&self, cmd: &Command, frame: &Frame) -> anyhow::Result<()> {
        struct TailGuard<'a>(&'a MouseArmController);
        impl Drop for TailGuard<'_> {
            fn drop(&mut self) {
                self.0.end_call();
            }
        }

        let _guard = self.arm.as_ref().map(|arm| {
            arm.begin_call();
            TailGuard(arm)
        });
        self.inner.run(cmd, frame).await
    }
}

#[derive(Debug, Clone, Serialize)]
struct ConfirmRequestPayload {
    cmd: Command,
    description: String,
    reason: String,
}

#[derive(Debug, Clone, Serialize)]
struct OverlayTargetPayload {
    x: f64,
    y: f64,
    action: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    x2: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    y2: Option<f64>,
}

#[derive(Debug, Clone, Serialize)]
struct AgentWarningPayload {
    message: String,
}

type Thumbnail = Arc<Mutex<Option<tokio::sync::watch::Receiver<Option<String>>>>>;

struct CapturingScreen {
    inner: MacScreen,
    app: AppHandle,
    history: HistoryStore,
    task_id: i64,
    turn_counter: AtomicU32,
    warned_blind: AtomicBool,
    latest_frame_size: Arc<Mutex<(u32, u32)>>,
    latest_thumb: Thumbnail,
}

#[async_trait]
impl Screen for CapturingScreen {
    async fn capture(&self) -> anyhow::Result<Frame> {
        let frame = self.inner.capture().await?;
        let turn = self.turn_counter.fetch_add(1, Ordering::Relaxed) + 1;

        if self.inner.last_capture_suspicious()
            && should_emit_blind_capture_notice(
                true,
                self.warned_blind.swap(true, Ordering::AcqRel),
            )
        {
            tracing::warn!(
                task_id = self.task_id,
                turn,
                "captured frame appears blind (other-app window names redacted); Screen Recording permission may be missing"
            );
            let _ = self.app.emit(
                "agent-warning",
                AgentWarningPayload {
                    message: SCREEN_RECORDING_NOTICE.to_string(),
                },
            );
        }

        if let Ok(mut dims) = self.latest_frame_size.lock() {
            *dims = (frame.width, frame.height);
        }

        let history = self.history.clone();
        let task_id = self.task_id;
        let image = frame.image.clone();
        // Let the planner consume the screenshot while history encodes its thumbnail.
        // Each frame gets its own receiver so late work cannot overwrite a newer turn.
        let (tx, rx) = tokio::sync::watch::channel(None);
        if let Ok(mut slot) = self.latest_thumb.lock() {
            *slot = Some(rx);
        }
        tokio::task::spawn_blocking(move || {
            let _ = tx.send(history.save_thumbnail(task_id, turn, &image).ok());
        });

        Ok(frame)
    }
}

struct AppGate {
    app: AppHandle,
    confirm_risky: bool,
    stop: CancellationToken,
    mouse_arm: Option<MouseArmController>,
}

#[async_trait]
impl Gate for AppGate {
    async fn confirm(&self, cmd: &Command, reason: &str) -> bool {
        if !self.confirm_risky {
            return true;
        }

        if let Some(arm) = &self.mouse_arm {
            arm.disarm_now();
        }

        let (tx, rx) = oneshot::channel::<bool>();
        {
            let state = self.app.state::<AppState>();
            let mut slot = state.pending_confirm.lock().expect("confirm lock poisoned");
            *slot = Some(tx);
        }

        state::show_taskbar(&self.app, true);
        let _ = self.app.emit(
            "confirm-request",
            ConfirmRequestPayload {
                cmd: cmd.clone(),
                description: describe_command(cmd),
                reason: reason.to_string(),
            },
        );

        let allowed = tokio::select! {
            res = rx => res.unwrap_or(false),
            _ = self.stop.cancelled() => false,
        };

        if !allowed {
            self.stop.cancel();
        }

        {
            let state = self.app.state::<AppState>();
            let mut slot = state.pending_confirm.lock().expect("confirm lock poisoned");
            *slot = None;
        }
        let _ = self.app.emit("confirm-resolved", allowed);
        allowed
    }
}

pub fn describe_command(cmd: &Command) -> String {
    match cmd {
        Command::Move { x, y } => format!("Move pointer to ({x}, {y})"),
        Command::Click { x, y } => format!("Click at ({x}, {y})"),
        Command::Double { x, y } => format!("Double-click at ({x}, {y})"),
        Command::Right { x, y } => format!("Right-click at ({x}, {y})"),
        Command::Drag { x1, y1, x2, y2 } => format!("Drag from ({x1}, {y1}) to ({x2}, {y2})"),
        Command::Scroll { x, y, dx, dy } => format!("Scroll ({dx}, {dy}) at ({x}, {y})"),
        Command::Type { text } => {
            let preview: String = text.chars().take(48).collect();
            if text.chars().count() > 48 {
                format!("Type \"{preview}…\"")
            } else {
                format!("Type \"{preview}\"")
            }
        }
        Command::Key { combo } => format!("Press {combo}"),
        Command::Url { url } => format!("Open {url}"),
        Command::Press { id } => format!("Press element {id}"),
        Command::Open { app } => format!("Open {app}"),
        Command::Wait { ms } => format!("Wait {ms} ms"),
        Command::Say { text } => text.clone(),
        Command::Ask { question } => format!("Ask: {question}"),
        Command::Done { summary } => summary.clone(),
    }
}

fn command_kind(cmd: &Command) -> &'static str {
    match cmd {
        Command::Move { .. } => "move",
        Command::Click { .. } => "click",
        Command::Double { .. } => "double",
        Command::Right { .. } => "right",
        Command::Drag { .. } => "drag",
        Command::Scroll { .. } => "scroll",
        Command::Type { .. } => "type",
        Command::Key { .. } => "key",
        Command::Url { .. } => "url",
        Command::Press { .. } => "press",
        Command::Open { .. } => "open",
        Command::Wait { .. } => "wait",
        Command::Say { .. } => "say",
        Command::Ask { .. } => "ask",
        Command::Done { .. } => "done",
    }
}

fn pointer_target(
    cmd: &Command,
    frame_size: (u32, u32),
    display_size: (f64, f64),
) -> Option<OverlayTargetPayload> {
    let (fw, fh) = frame_size;
    let (dw, dh) = display_size;
    let sx = if fw > 0 { dw / fw as f64 } else { 1.0 };
    let sy = if fh > 0 { dh / fh as f64 } else { 1.0 };

    match *cmd {
        Command::Move { x, y } => Some(OverlayTargetPayload {
            x: x as f64 * sx,
            y: y as f64 * sy,
            action: "move",
            x2: None,
            y2: None,
        }),
        Command::Click { x, y } => Some(OverlayTargetPayload {
            x: x as f64 * sx,
            y: y as f64 * sy,
            action: "click",
            x2: None,
            y2: None,
        }),
        Command::Double { x, y } => Some(OverlayTargetPayload {
            x: x as f64 * sx,
            y: y as f64 * sy,
            action: "double",
            x2: None,
            y2: None,
        }),
        Command::Right { x, y } => Some(OverlayTargetPayload {
            x: x as f64 * sx,
            y: y as f64 * sy,
            action: "right",
            x2: None,
            y2: None,
        }),
        Command::Drag { x1, y1, x2, y2 } => Some(OverlayTargetPayload {
            x: x1 as f64 * sx,
            y: y1 as f64 * sy,
            action: "drag",
            x2: Some(x2 as f64 * sx),
            y2: Some(y2 as f64 * sy),
        }),
        Command::Scroll { x, y, .. } => Some(OverlayTargetPayload {
            x: x as f64 * sx,
            y: y as f64 * sy,
            action: "scroll",
            x2: None,
            y2: None,
        }),
        _ => None,
    }
}

pub fn validate_task_text(task: &str) -> Result<String, String> {
    let trimmed = task.trim();
    let len = trimmed.chars().count();
    if !(MIN_TASK_CHARS..=MAX_TASK_CHARS).contains(&len) {
        return Err(format!(
            "Task must be between {MIN_TASK_CHARS} and {MAX_TASK_CHARS} characters"
        ));
    }
    Ok(trimmed.to_string())
}

pub fn quick_command(task: &str) -> Option<Command> {
    crate::intent::plan(task).map(|plan| plan.command)
}

async fn run_quick(
    app: &AppHandle,
    history: HistoryStore,
    task_id: i64,
    task: String,
    plan: crate::intent::DirectPlan,
    stop: CancellationToken,
) {
    let crate::intent::DirectPlan { command: cmd, browser } = plan;
    let _ = app.emit("agent", &AgentEvent::Started { task: task.clone() });
    let step = |status| {
        let _ = app.emit(
            "agent",
            &AgentEvent::Step {
                n: 1,
                cmd: cmd.clone(),
                status,
            },
        );
    };
    step(StepStatus::About);
    let result = match &cmd {
        _ if stop.is_cancelled() => None,
        Command::Url { url } => Some(open_browser_link(url, browser, crate::intent::tab_mode(&task)).await),
        Command::Open { app } => {
            let name = app.clone();
            tokio::task::spawn_blocking(move || {
                if stop.is_cancelled() { None } else { Some(updraft_os::launch_app(&name)) }
            })
            .await
            .unwrap_or_else(|e| Some(Err(e.into())))
        }
        _ => unreachable!("only standalone launches are eligible"),
    };

    let (status, message, event) = match result {
        Some(Ok(())) => {
            if let Command::Url { url } = &cmd {
                let body = crate::intent::browser_request(&task).map_or(task.as_str(), |(_, body)| body);
                app.state::<AppState>()
                    .memory.lock().expect("task memory poisoned")
                    .remember(body, url, std::time::Instant::now());
            }
            step(StepStatus::Done);
            let summary = match &cmd {
                Command::Open { app } => format!("Opened {app}"),
                Command::Url { url } if url == "https://charts.youtube.com/charts/TrendingVideos" =>
                    "Sent YouTube’s regional Trending Music Videos chart to your browser.".into(),
                _ => format!("Sent the link to {}", browser.unwrap_or("your browser")),
            };
            (
                "finished",
                summary.clone(),
                AgentEvent::Finished { summary },
            )
        }
        Some(Err(err)) => {
            let error = err.to_string();
            step(StepStatus::Failed(error.clone()));
            ("failed", error.clone(), AgentEvent::Failed { error })
        }
        None => {
            step(StepStatus::Skipped("Stopped".into()));
            ("stopped", "Stopped".into(), AgentEvent::Stopped)
        }
    };
    let _ = tokio::task::spawn_blocking(move || {
        if let Err(err) = history.finish_direct(
            task_id,
            command_kind(&cmd),
            &match browser {
                Some(name) => format!("{} in {name}", describe_command(&cmd)),
                None => describe_command(&cmd),
            },
            status,
            &message,
        ) {
            tracing::warn!(%err, "Failed to finish launch history");
        }
    })
    .await;
    clear_active_stop(app);
    let _ = app.emit("agent", &event);
    let _ = app.emit("history-updated", ());
}

pub async fn start_task(app: &AppHandle, task: String) -> Result<(), String> {
    let trimmed = validate_task_text(&task)?;

    let (updates_tx, updates_rx) = mpsc::unbounded_channel::<String>();
    let (settings, history, stop_token, quick) = {
        let state = app.state::<AppState>();
        let settings = state.current_settings();

        let stop_token = CancellationToken::new();
        let quick;
        {
            let mut active = state
                .active_stop
                .lock()
                .expect("active_stop lock poisoned");
            if active.is_some() {
                return Err("A task is already running".to_string());
            }
            let mut memory = state.memory.lock().expect("task memory poisoned");
            if matches!(trimmed.trim_end_matches(['.', '!', '?']).to_ascii_lowercase().as_str(),
                "forget recent tasks" | "clear task memory") {
                memory.clear();
                updraft_os::forget_chrome_tab();
                drop(memory);
                drop(active);
                let _ = app.emit("agent", &AgentEvent::Finished {
                    summary: "Cleared short-term task memory".into(),
                });
                return Ok(());
            }
            quick = crate::intent::with_memory(&trimmed, &memory, std::time::Instant::now())?;
            *active = Some(stop_token.clone());
        }
        if let Ok(mut updates) = state.active_updates.lock() {
            *updates = quick.is_none().then_some(updates_tx);
        }

        (settings, state.history.clone(), stop_token, quick)
    };

    let history_create = history.clone();
    let task_for_db = trimmed.clone();
    let model_for_db = if quick.is_some() {
        "on-device".into()
    } else {
        settings.model.clone()
    };
    let task_id = match tokio::task::spawn_blocking(move || {
        history_create.create_task(&task_for_db, &model_for_db)
    })
    .await
    {
        Ok(Ok(id)) => id,
        Ok(Err(e)) => {
            clear_active_stop(app);
            return Err(format!("Failed to create history entry: {e}"));
        }
        Err(e) => {
            clear_active_stop(app);
            return Err(format!("Failed to create history entry: {e}"));
        }
    };

    if let Some(cmd) = quick {
        run_quick(app, history, task_id, trimmed, cmd, stop_token).await;
        return Ok(());
    }

    let (has_screen_recording, has_accessibility) = tokio::task::spawn_blocking(move || {
        (
            updraft_os::permissions::screen_recording(),
            updraft_os::permissions::accessibility(),
        )
    })
    .await
    .unwrap_or((false, false));

    if let Some(missing) = required_permission_missing(has_screen_recording, has_accessibility) {
        let msg = missing_permission_message(missing);
        tracing::warn!(
            task_id,
            missing = ?missing,
            "task blocked by missing macOS permission"
        );
        let h = history.clone();
        let _ = tokio::task::spawn_blocking(move || {
            let _ = h.finish_task(task_id, "needs_permission", msg);
        })
        .await;
        let _ = app.emit(
            "agent",
            &AgentEvent::Failed {
                error: msg.to_string(),
            },
        );
        let _ = app.emit("history-updated", ());
        clear_active_stop(app);
        return Ok(());
    }

    let display_size = state::configure_overlay(app);
    state::set_tray_active(app, true);
    // Shrink the island to the top-right pill so it stays out of the agent's way.
    state::show_taskbar(app, false);

    let latest_frame_size = Arc::new(Mutex::new((
        display_size.0.round() as u32,
        display_size.1.round() as u32,
    )));
    let latest_thumb: Thumbnail = Arc::new(Mutex::new(None));
    let stop_reason: Arc<Mutex<Option<StopReason>>> = Arc::new(Mutex::new(None));

    let cfg = AgentConfig {
        model: settings.model.clone(),
        max_turns: settings.max_turns,
    };

    let (ev_tx, mut ev_rx) = mpsc::unbounded_channel::<AgentEvent>();
    let app_events = app.clone();
    let history_events = history.clone();
    let frame_size_events = Arc::clone(&latest_frame_size);
    let thumb_events = Arc::clone(&latest_thumb);
    let stop_reason_events = Arc::clone(&stop_reason);

    let forward_handle = tauri::async_runtime::spawn(async move {
        let mut saw_terminal = false;

        while let Some(event) = ev_rx.recv().await {
            let _ = app_events.emit("agent", &event);

            match &event {
                AgentEvent::Step { n, cmd, status } => match status {
                    StepStatus::About => {
                        let dims = frame_size_events
                            .lock()
                            .map(|g| *g)
                            .unwrap_or((1440, 900));
                        if let Some(target) = pointer_target(cmd, dims, display_size) {
                            state::show_overlay(&app_events);
                            let _ = app_events.emit("overlay-target", &target);
                        }
                    }
                    StepStatus::Done | StepStatus::Skipped(_) | StepStatus::Failed(_) => {
                        let pending = thumb_events.lock().ok().and_then(|g| g.clone());
                        let thumb = if let Some(mut rx) = pending {
                            let _ = rx.changed().await;
                            let path = rx.borrow().clone();
                            path
                        } else { None };
                        let kind = command_kind(cmd).to_string();
                        let (detail, status_str) = match status {
                            StepStatus::Done => (describe_command(cmd), "done"),
                            StepStatus::Skipped(reason) => {
                                (format!("{} ({reason})", describe_command(cmd)), "skipped")
                            }
                            StepStatus::Failed(reason) => {
                                (format!("{} ({reason})", describe_command(cmd)), "failed")
                            }
                            StepStatus::About => unreachable!(),
                        };
                        let h = history_events.clone();
                        let step_n = *n;
                        let _ = tokio::task::spawn_blocking(move || {
                            let _ = h.add_step(
                                task_id,
                                step_n,
                                &kind,
                                &detail,
                                status_str,
                                thumb.as_deref(),
                            );
                        })
                        .await;
                    }
                },
                AgentEvent::Finished { summary } => {
                    saw_terminal = true;
                    let h = history_events.clone();
                    let summary = summary.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let status = if summary.trim_start().to_ascii_lowercase().starts_with("partial:") {
                            "partial"
                        } else {
                            "finished"
                        };
                        let _ = h.finish_task(task_id, status, &summary);
                    })
                    .await;
                }
                AgentEvent::Asked(question) => {
                    saw_terminal = true;
                    let h = history_events.clone();
                    let question = question.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.finish_task(task_id, "asked", &question);
                    })
                    .await;
                }
                AgentEvent::Failed { error } => {
                    saw_terminal = true;
                    let h = history_events.clone();
                    let error = error.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.finish_task(task_id, "failed", &error);
                    })
                    .await;
                }
                AgentEvent::Stopped => {
                    saw_terminal = true;
                    let reason = stop_reason_events.lock().ok().and_then(|g| *g);
                    let result_text = stop_result_message(reason);
                    let h = history_events.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.finish_task(task_id, "stopped", result_text);
                    })
                    .await;
                }
                AgentEvent::Started { .. }
                | AgentEvent::Thinking { .. }
                | AgentEvent::Clarifying(_)
                | AgentEvent::Said(_)
                | AgentEvent::Revised(_) => {}
            }
        }

        saw_terminal
    });

    let app_run = app.clone();
    tauri::async_runtime::spawn(async move {
        // Start global stop-key listener (Act rules); hold guard directly in this future.
        let triggers = task_stop_triggers();
        let stop_for_key = stop_token.clone();
        let reason_for_key = Arc::clone(&stop_reason);
        let app_for_key = app_run.clone();
        let stopkey_guard: Option<StopKeyGuard> =
            match tokio::task::spawn_blocking(move || {
                updraft_os::stopkey::watch(triggers, move |reason| {
                    if !stop_for_key.is_cancelled() {
                        if let Ok(mut slot) = reason_for_key.lock() {
                            if slot.is_none() {
                                *slot = Some(reason);
                            }
                        }
                        stop_for_key.cancel();
                        // Double Esc / mouse stop also ends live listening right away.
                        app_for_key.state::<AppState>().voice.stop_live(&app_for_key);
                    }
                })
            })
            .await
            {
                Ok(Ok(guard)) => Some(guard),
                Ok(Err(err)) => {
                    let _ = app_run.emit(
                        "agent-warning",
                        AgentWarningPayload {
                            message: err.to_string(),
                        },
                    );
                    None
                }
                Err(err) => {
                    let _ = app_run.emit(
                        "agent-warning",
                        AgentWarningPayload {
                            message: format!("Stop-key watcher failed: {err}"),
                        },
                    );
                    None
                }
            };

        let mouse_arm = if triggers.mouse_move {
            stopkey_guard
                .as_ref()
                .map(|guard| MouseArmController::new(guard.mouse_arm(), MOUSE_ARM_TAIL))
        } else {
            None
        };

        let browser = crate::intent::browser_request(&trimmed).map(|(browser, _)| browser);
        let mode = crate::intent::tab_mode(&trimmed);
        let in_page = crate::intent::page_interaction(&trimmed) && mode != TabMode::New;
        let chrome_navigation = browser.map_or_else(updraft_os::chrome_is_default, |b| b == "Google Chrome");
        // Let the planner read the source screen before switching tabs.
        let needs_chrome = !updraft_brain::workbench_request(&trimmed)
            && chrome_navigation && mode != TabMode::New
            && (browser.is_some() || updraft_protocol::youtube_research(&trimmed));
        let focused = needs_chrome && !stop_token.is_cancelled()
            && tokio::task::spawn_blocking(updraft_os::focus_existing_chrome)
                .await.unwrap_or(false);
        let mac_screen = MacScreen::new();
        let exec = Arc::new(ArmedExecutor {
            inner: BrowserExecutor {
                inner: MacExecutor::with_screen(&mac_screen),
                browser,
                mode,
                in_page,
                chrome_navigation,
                manage_tabs: chrome_navigation && (browser.is_some() || updraft_protocol::youtube_research(&trimmed)),
                navigated: AtomicBool::new(false),
                workbench: Mutex::new(None),
            },
            arm: mouse_arm.clone(),
        });
        let screen = Arc::new(CapturingScreen {
            inner: mac_screen,
            app: app_run.clone(),
            history: history.clone(),
            task_id,
            turn_counter: AtomicU32::new(0),
            warned_blind: AtomicBool::new(false),
            latest_frame_size: Arc::clone(&latest_frame_size),
            latest_thumb: Arc::clone(&latest_thumb),
        });
        let gate = Arc::new(AppGate {
            app: app_run.clone(),
            confirm_risky: settings.confirm_risky,
            stop: stop_token.clone(),
            mouse_arm,
        });

        let agent = Agent::new(cfg, screen, exec, gate)
            .with_live_listener(app_run.state::<AppState>().voice.live_token());
        let run_result = if needs_chrome && (in_page || mode == TabMode::Current)
            && !focused && !stop_token.is_cancelled() {
            let error = "Bring the Chrome page you want to use to the front and try again.";
            let _ = ev_tx.send(AgentEvent::Failed { error: error.into() });
            drop(ev_tx);
            Err(anyhow::anyhow!(error))
        } else {
            agent.run_with_updates(&trimmed, ev_tx, stop_token.clone(), updates_rx).await
        };

        // ev_tx was moved into agent.run and dropped on return; drain all emitted events first.
        let saw_terminal = forward_handle.await.unwrap_or(false);
        if !saw_terminal {
            match run_result {
                Ok(summary) => {
                    let h = history.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.finish_task(task_id, "finished", &summary);
                    })
                    .await;
                }
                Err(err) => {
                    let msg = err.to_string();
                    let _ = app_run.emit("agent", &AgentEvent::Failed { error: msg.clone() });
                    let h = history.clone();
                    let _ = tokio::task::spawn_blocking(move || {
                        let _ = h.finish_task(task_id, "failed", &msg);
                    })
                    .await;
                }
            }
        }

        // Drop StopKeyGuard before clearing active_stop.
        drop(stopkey_guard);

        // Hide overlay and reset tray icon.
        let _ = app_run.emit("overlay-hide", ());
        state::hide_overlay(&app_run);
        state::set_tray_active(&app_run, false);

        // Clear active task state.
        clear_active_stop(&app_run);
        let st = app_run.state::<AppState>();
        if let Ok(mut confirm) = st.pending_confirm.lock() {
            if let Some(tx) = confirm.take() {
                let _ = tx.send(false);
            }
        };

        let _ = app_run.emit("history-updated", ());
    });

    Ok(())
}

fn clear_active_stop(app: &AppHandle) {
    let st = app.state::<AppState>();
    if let Ok(mut updates) = st.active_updates.lock() {
        *updates = None;
    }
    if let Ok(mut active) = st.active_stop.lock() {
        *active = None;
    };
}

/// Sends a live revision to the running task.
///
/// Returns `false` (the text was NOT delivered) when no task is active or when the task's
/// updates receiver is already closed because the agent loop has returned and the task is
/// cleaning up. Callers must then handle the text themselves (the voice driver starts it as a
/// new task) rather than drop it.
pub fn send_update(app: &AppHandle, text: String) -> bool {
    let st = app.state::<AppState>();
    deliver_update(&st.active_updates, text)
}

fn deliver_update(slot: &Mutex<Option<mpsc::UnboundedSender<String>>>, text: String) -> bool {
    let Ok(mut guard) = slot.lock() else {
        return false;
    };
    match guard.as_ref() {
        Some(tx) if !tx.is_closed() => {
            if tx.send(text).is_ok() {
                true
            } else {
                *guard = None;
                false
            }
        }
        Some(_) => {
            // Receiver gone: the agent loop has finished; forget the dead sender.
            *guard = None;
            false
        }
        None => false,
    }
}

/// Shared task-stop path (Stop button, island Esc, confirm Stop, quit). Also ends live
/// listening so later speech does not start another task.
pub fn stop_task(app: &AppHandle) {
    let state = app.state::<AppState>();
    state.voice.stop_live(app);
    if let Ok(active) = state.active_stop.lock() {
        if let Some(token) = active.as_ref() {
            token.cancel();
        }
    }
    if let Ok(mut confirm) = state.pending_confirm.lock() {
        if let Some(tx) = confirm.take() {
            let _ = tx.send(false);
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RecordingExecutor {
        arm: MouseArm,
        saw_armed: Arc<AtomicBool>,
    }

    #[async_trait]
    impl Executor for RecordingExecutor {
        async fn run(&self, _cmd: &Command, _frame: &Frame) -> anyhow::Result<()> {
            self.saw_armed
                .store(self.arm.is_armed(), Ordering::Release);
            Ok(())
        }
    }

    #[test]
    fn task_text_validation_enforces_bounds() {
        assert!(validate_task_text("").is_err());
        assert!(validate_task_text("   \n\t ").is_err());
        assert_eq!(validate_task_text("  open Safari ").unwrap(), "open Safari");
        let max_ok = "a".repeat(MAX_TASK_CHARS);
        assert!(validate_task_text(&max_ok).is_ok());
        let too_long = "a".repeat(MAX_TASK_CHARS + 1);
        assert!(validate_task_text(&too_long).is_err());
    }

    #[test]
    fn deliver_update_reports_failure_when_task_loop_has_ended() {
        let slot: Mutex<Option<mpsc::UnboundedSender<String>>> = Mutex::new(None);
        assert!(!deliver_update(&slot, "no task".into()));

        let (tx, mut rx) = mpsc::unbounded_channel::<String>();
        *slot.lock().unwrap() = Some(tx);
        assert!(deliver_update(&slot, "use chrome".into()));
        assert_eq!(rx.try_recv().unwrap(), "use chrome");

        // The agent returned and dropped its receiver while the task is still cleaning up.
        drop(rx);
        assert!(!deliver_update(&slot, "lost?".into()), "must report, not drop silently");
        assert!(slot.lock().unwrap().is_none(), "dead sender is cleared");
    }

    #[test]
    fn task_stop_triggers_use_act_rules() {
        assert_eq!(
            task_stop_triggers(),
            StopTriggers {
                double_esc: true,
                mouse_move: true,
            }
        );
    }

    #[test]
    fn stop_result_messages_match_reasons() {
        assert_eq!(
            stop_result_message(Some(StopReason::DoubleEsc)),
            "Stopped (Esc pressed twice)"
        );
        assert_eq!(
            stop_result_message(Some(StopReason::MouseMove)),
            "Stopped (you moved the mouse)"
        );
        assert_eq!(stop_result_message(None), "Stopped");
    }

    #[tokio::test]
    async fn armed_executor_arms_during_run_and_disarms_after_tail() {
        let arm = MouseArm::new(false);
        let saw_armed = Arc::new(AtomicBool::new(false));
        let controller = MouseArmController::new(arm.clone(), Duration::from_millis(60));
        let exec = ArmedExecutor {
            inner: RecordingExecutor {
                arm: arm.clone(),
                saw_armed: Arc::clone(&saw_armed),
            },
            arm: Some(controller),
        };
        let frame = Frame {
            ui: None,
            image: Vec::new(),
            media_type: "image/jpeg".to_string(),
            width: 100,
            height: 100,
        };

        assert!(!arm.is_armed());
        exec.run(&Command::Click { x: 10, y: 20 }, &frame)
            .await
            .unwrap();
        assert!(saw_armed.load(Ordering::Acquire));
        assert!(arm.is_armed());

        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(!arm.is_armed());
    }

    #[tokio::test]
    async fn mouse_arm_controller_disarm_now_cancels_tail() {
        let arm = MouseArm::new(false);
        let controller = MouseArmController::new(arm.clone(), Duration::from_millis(200));

        controller.begin_call();
        assert!(arm.is_armed());
        controller.end_call();
        controller.disarm_now();
        assert!(!arm.is_armed());
    }

    #[tokio::test]
    async fn mouse_arm_controller_waits_until_all_active_calls_finish() {
        let arm = MouseArm::new(false);
        let controller = MouseArmController::new(arm.clone(), Duration::from_millis(50));

        controller.begin_call();
        controller.begin_call();
        assert!(arm.is_armed());

        // Ending the first overlapping call must not schedule disarm while active > 0.
        controller.end_call();
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(arm.is_armed());

        // Ending the final call disarms after the tail window.
        controller.end_call();
        assert!(arm.is_armed());
        tokio::time::sleep(Duration::from_millis(80)).await;
        assert!(!arm.is_armed());
    }

    #[test]
    fn mouse_arm_controller_disarms_immediately_without_tokio_runtime() {
        let arm = MouseArm::new(false);
        let controller = MouseArmController::new(arm.clone(), Duration::from_millis(200));

        controller.begin_call();
        assert!(arm.is_armed());
        controller.end_call();
        assert!(!arm.is_armed());
    }

    #[test]
    fn required_permission_missing_checks_screen_recording_then_accessibility() {
        assert_eq!(
            required_permission_missing(false, false),
            Some(MissingPermission::ScreenRecording)
        );
        assert_eq!(
            required_permission_missing(false, true),
            Some(MissingPermission::ScreenRecording)
        );
        assert_eq!(
            required_permission_missing(true, false),
            Some(MissingPermission::Accessibility)
        );
        assert_eq!(required_permission_missing(true, true), None);
    }

    #[test]
    fn missing_permission_messages_match_expected_guidance() {
        assert_eq!(
            missing_permission_message(MissingPermission::ScreenRecording),
            "Seadive can't see your screen. Turn on Seadive in System Settings > Privacy & Security > Screen Recording, then quit and reopen Seadive."
        );
        let ax_msg = missing_permission_message(MissingPermission::Accessibility);
        assert!(ax_msg.contains("System Settings > Privacy & Security > Accessibility"));
        assert!(ax_msg.contains("quit and reopen Seadive"));
    }

    #[test]
    fn blind_capture_notice_fires_once_when_suspicious() {
        assert!(!should_emit_blind_capture_notice(false, false));
        assert!(!should_emit_blind_capture_notice(false, true));
        assert!(should_emit_blind_capture_notice(true, false));
        assert!(!should_emit_blind_capture_notice(true, true));
    }
}
