use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::anyhow;
use async_trait::async_trait;
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender};
use tokio_util::sync::CancellationToken;
use updraft_protocol::{assess, parse_reply, Command, Risk};

use crate::claude::ClaudeSession;
use crate::{AgentConfig, AgentEvent, Executor, Frame, Gate, Screen, StepStatus};

// Give the overlay a few frames. Pointer movement adds another ~120 ms before a click.
const PRE_STEP_DELAY: Duration = Duration::from_millis(60);
const POST_ACTION_SETTLE_MAX: Duration = Duration::from_millis(2500);
// Match the default Screen::settle redraw window for an explicit wait.
const REDRAW_WINDOW_MS: u64 = 350;
const MAX_BATCH_COMMANDS: u32 = 8;
const REFRESH_REMINDER: &str =
    "The batch stopped for a fresh view. Only the commands in Previous steps ran. Continue from the current screen.";
const MAX_HISTORY_ENTRIES: usize = 30;
const MAX_HISTORY_ENTRY_CHARS: usize = 200;
const EMPTY_TURN_REMINDER: &str = "Reminder: reply ONLY with valid Seadive commands (one per line), or end with `done \"summary\"` or `ask \"question\"`.";
const STEP_FAILED_REMINDER: &str =
    "A step was skipped or failed. Do not report it as done; fix it another way or ask the user.";

// An explicit request to change a design cannot be fulfilled by advice alone.
// Avoid inferring permission to edit from a request for ideas or instructions.
fn design_edit(task: &str) -> bool {
    let lower = task.to_ascii_lowercase();
    let lower = lower.replace(['.', ',', '!', '?'], " ");
    let words: Vec<_> = lower.split_whitespace().collect();
    let has = |options: &[&str]| words.iter().any(|word| options.contains(word));
    !lower.contains("could i ") && !lower.contains("can i ")
        && has(&["design", "designs", "variation", "variations", "variant", "variants", "mockup", "layout"])
        && has(&["create", "add", "make", "duplicate", "build", "draw", "generate"])
        && !has(&["how", "explain", "suggest", "ideas", "instructions", "advice", "should", "recommend", "tips", "teach", "describe", "tell", "don't", "not", "never", "without"])
        && (!has(&["brainstorm"]) || lower.contains("and create") || lower.contains("and make"))
}

// Keep multi-step requests consistent with the direct YouTube shortcut.
// Exact, explicitly supplied URLs remain literal.
const TRENDING: &str = "https://charts.youtube.com/charts/TrendingVideos";

fn resolve_destination(cmd: Command, task: &str) -> Command {
    if let Command::Url { url } = &cmd {
        let lower = task.to_ascii_lowercase();
        if matches!(url.trim_end_matches('/'), "https://www.youtube.com/feed/trending"
            | "https://youtube.com/feed/trending" | "https://charts.youtube.com")
            && lower.contains("youtube") && lower.contains("trending")
            && !lower.contains("/feed/trending") && !lower.contains("charts.youtube.com")
        {
            return Command::Url { url: TRENDING.into() };
        }
    }
    cmd
}

pub(crate) struct TurnRequest {
    pub model: String,
    pub task: String,
    pub history: Vec<String>,
    pub reminder: Option<String>,
    pub user_update: Option<String>,
    pub frame: Arc<Frame>,
}

#[async_trait]
pub(crate) trait TurnRunner: Send + Sync {
    async fn prepare(&self, _model: &str) -> anyhow::Result<()> {
        Ok(())
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        lines: UnboundedSender<String>,
        stop: CancellationToken,
        interrupt: CancellationToken,
    ) -> anyhow::Result<()>;

    async fn shutdown(&self) {}

    fn shutdown_sync(&self) {}
}

struct SessionShutdownGuard {
    runner: Arc<dyn TurnRunner>,
}

impl Drop for SessionShutdownGuard {
    fn drop(&mut self) {
        self.runner.shutdown_sync();
    }
}

pub struct Agent {
    cfg: AgentConfig,
    screen: Arc<dyn Screen>,
    exec: Arc<dyn Executor>,
    gate: Arc<dyn Gate>,
    runner: Arc<dyn TurnRunner>,
    pre_step_delay: Duration,
}

impl Agent {
    pub fn new(
        cfg: AgentConfig,
        screen: Arc<dyn Screen>,
        exec: Arc<dyn Executor>,
        gate: Arc<dyn Gate>,
    ) -> Self {
        Self {
            cfg,
            screen,
            exec,
            gate,
            runner: Arc::new(ClaudeSession::new()),
            pre_step_delay: PRE_STEP_DELAY,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_runner(
        cfg: AgentConfig,
        screen: Arc<dyn Screen>,
        exec: Arc<dyn Executor>,
        gate: Arc<dyn Gate>,
        runner: Arc<dyn TurnRunner>,
    ) -> Self {
        Self {
            cfg,
            screen,
            exec,
            gate,
            runner,
            pre_step_delay: PRE_STEP_DELAY,
        }
    }

    pub async fn run(
        &self,
        task: &str,
        events: UnboundedSender<AgentEvent>,
        stop: CancellationToken,
    ) -> anyhow::Result<String> {
        let (_, rx) = tokio::sync::mpsc::unbounded_channel();
        self.run_with_updates(task, events, stop, rx).await
    }

    pub async fn run_with_updates(
        &self,
        task: &str,
        events: UnboundedSender<AgentEvent>,
        stop: CancellationToken,
        updates: UnboundedReceiver<String>,
    ) -> anyhow::Result<String> {
        // Drop guard guarantees the session child is killed on every exit path, including
        // future drop, task abort, or panic, even if `Agent` itself outlives this call.
        let _session_guard = SessionShutdownGuard {
            runner: Arc::clone(&self.runner),
        };
        let task_stop = stop.child_token();
        let _task_stop_guard = task_stop.clone().drop_guard();

        let result = self.run_loop(task, events, task_stop, updates).await;
        self.runner.shutdown().await;
        result
    }

    async fn run_loop(
        &self,
        task: &str,
        events: UnboundedSender<AgentEvent>,
        stop: CancellationToken,
        updates: UnboundedReceiver<String>,
    ) -> anyhow::Result<String> {
        let _ = events.send(AgentEvent::Started {
            task: task.to_string(),
        });

        if stop.is_cancelled() {
            let _ = events.send(AgentEvent::Stopped);
            return Ok(String::new());
        }

        // Pre-warm the persistent session before the first screenshot so CLI start-up
        // overlaps with screen capture.
        if let Err(e) = self.runner.prepare(&self.cfg.model).await {
            let msg = e.to_string();
            let _ = events.send(AgentEvent::Failed { error: msg });
            return Err(e);
        }

        let mut updates = Some(updates);
        let mut pending_update: Option<String> = None;
        let mut step_n: u32 = 0;
        let mut history: VecDeque<String> = VecDeque::with_capacity(MAX_HISTORY_ENTRIES);
        let mut recent_said = String::new();
        let mut empty_retries: u8 = 0;
        let mut reminder: Option<String> = None;
        let mut needs_settle = false;
        let mut verify_design = design_edit(task);
        let mut attempted_edit = false;
        let mut reminded_to_act = false;

        for turn in 1..=self.cfg.max_turns {
            if stop.is_cancelled() {
                let _ = events.send(AgentEvent::Stopped);
                return Ok(String::new());
            }

            let _ = events.send(AgentEvent::Thinking { turn });

            // Let the UI redraw after the last turn's actions; otherwise the screenshot can
            // show a half-updated app and the model redoes work that already succeeded.
            if std::mem::take(&mut needs_settle) {
                enum SettleOutcome {
                    Stopped,
                    Revised(String),
                    Done,
                }
                let outcome = tokio::select! {
                    biased;
                    _ = stop.cancelled() => SettleOutcome::Stopped,
                    update = next_update(&mut updates) => SettleOutcome::Revised(update),
                    _ = self.screen.settle(POST_ACTION_SETTLE_MAX) => SettleOutcome::Done,
                };
                match outcome {
                    SettleOutcome::Stopped => {
                        let _ = events.send(AgentEvent::Stopped);
                        return Ok(String::new());
                    }
                    SettleOutcome::Revised(update) => {
                        let _ = events.send(AgentEvent::Revised(update.clone()));
                        push_history(&mut history, format!("user said: {update:?}"));
                        pending_update = match pending_update {
                            Some(prev) => Some(format!("{prev} {update}")),
                            None => Some(update),
                        };
                    }
                    SettleOutcome::Done => {}
                }
            }

            let frame = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    let _ = events.send(AgentEvent::Stopped);
                    return Ok(String::new());
                }
                res = self.screen.capture() => match res {
                    Ok(f) => Arc::new(f),
                    Err(e) => {
                        let msg = format!("screen capture failed: {e}");
                        let _ = events.send(AgentEvent::Failed { error: msg.clone() });
                        return Err(anyhow!(msg));
                    }
                }
            };

            // Fold in any updates that arrived before or during screen capture.
            if let Some(extra) = drain_updates(&mut updates) {
                let _ = events.send(AgentEvent::Revised(extra.clone()));
                push_history(&mut history, format!("user said: {extra:?}"));
                pending_update = match pending_update {
                    Some(prev) => Some(format!("{prev} {extra}")),
                    None => Some(extra),
                };
            }

            // Later user instructions may withdraw or change the edit request.
            if pending_update.is_some() {
                verify_design = false;
            }
            let req = TurnRequest {
                model: self.cfg.model.clone(),
                task: task.to_string(),
                history: history.iter().cloned().collect(),
                reminder: reminder.take(),
                user_update: pending_update.take(),
                frame: Arc::clone(&frame),
            };

            let (line_tx, mut line_rx) = tokio::sync::mpsc::unbounded_channel::<String>();
            let turn_stop = stop.child_token();
            let turn_interrupt = CancellationToken::new();
            // Ensure dropping the `Agent::run` future cancels the active turn and kills its child.
            let _turn_guard = turn_stop.clone().drop_guard();
            let runner = Arc::clone(&self.runner);
            let turn_stop_for_task = turn_stop.clone();
            let turn_interrupt_for_task = turn_interrupt.clone();
            let turn_handle = tokio::spawn(async move {
                runner
                    .run_turn(req, line_tx, turn_stop_for_task, turn_interrupt_for_task)
                    .await
            });

            let mut commands_in_turn: u32 = 0;
            let mut last_action: Option<Instant> = None;
            let mut launched = false;
            let mut chart_opened = false;
            let mut interrupted_by_update = false;
            let mut refresh_requested = false;

            'turn_lines: loop {
                let next_line = tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        turn_stop.cancel();
                        let _ = turn_handle.await;
                        let _ = events.send(AgentEvent::Stopped);
                        return Ok(String::new());
                    }
                    update = next_update(&mut updates) => {
                        turn_interrupt.cancel();
                        drop(line_rx);
                        let _ = events.send(AgentEvent::Revised(update.clone()));
                        push_history(&mut history, format!("user said: {update:?}"));
                        pending_update = Some(update);
                        interrupted_by_update = true;
                        break;
                    }
                    line = line_rx.recv() => line,
                };

                let Some(line) = next_line else {
                    break;
                };

                let (parsed_cmds, ignored) = parse_reply(&line);
                // A skipped focus action makes subsequent selection/typing unsafe.
                if ignored.iter().any(|s| matches!(s.trim_start_matches('`').split_whitespace().next(),
                    Some("triple_click" | "double_click" | "right_click" | "click" | "double" | "press"))) {
                    reminder = Some("Invalid focus command. No subsequent keys were sent. Use click X Y, then key cmd+a to select an existing field.".into());
                    turn_interrupt.cancel();
                    drop(line_rx);
                    refresh_requested = true;
                    break 'turn_lines;
                }
                if parsed_cmds.is_empty() {
                    continue;
                }

                for cmd in parsed_cmds {
                    let cmd = resolve_destination(cmd, task);
                    // A launch changes the foreground target asynchronously. Never send
                    // input or reuse element IDs from the old frame, even after a wait.
                    let needs_target = !matches!(
                        cmd,
                        Command::Open { .. }
                            | Command::Url { .. }
                            | Command::Wait { .. }
                            | Command::Say { .. }
                            | Command::Done { .. }
                            | Command::Ask { .. }
                    );
                    if chart_opened || (launched && needs_target)
                        || (commands_in_turn >= MAX_BATCH_COMMANDS
                            && !matches!(cmd, Command::Done { .. } | Command::Ask { .. }))
                    {
                        reminder = Some(REFRESH_REMINDER.into());
                        turn_interrupt.cancel();
                        drop(line_rx);
                        refresh_requested = true;
                        break 'turn_lines;
                    }
                    commands_in_turn += 1;

                    let risk = assess(&cmd, &recent_said);
                    let requires_confirmation = matches!(risk, Risk::Confirm(_));
                    match risk {
                        Risk::Blocked(reason) => {
                            step_n += 1;
                            let _ = events.send(AgentEvent::Step {
                                n: step_n,
                                cmd: cmd.clone(),
                                status: StepStatus::Skipped(reason.clone()),
                            });
                            push_history(
                                &mut history,
                                format!("{} -> SKIPPED ({reason})", format_cmd_redacted(&cmd)),
                            );
                            reminder = Some(STEP_FAILED_REMINDER.to_string());
                            turn_interrupt.cancel();
                            drop(line_rx);
                            refresh_requested = true;
                            break 'turn_lines;
                        }
                        Risk::Confirm(reason) => {
                            enum ConfirmOutcome {
                                Cancelled,
                                Revised(String),
                                Answer(bool),
                            }
                            let outcome = tokio::select! {
                                biased;
                                _ = stop.cancelled() => ConfirmOutcome::Cancelled,
                                update = next_update(&mut updates) => ConfirmOutcome::Revised(update),
                                ans = self.gate.confirm(&cmd, &reason) => ConfirmOutcome::Answer(ans),
                            };
                            match outcome {
                                ConfirmOutcome::Revised(update) => {
                                    turn_interrupt.cancel();
                                    drop(line_rx);
                                    let _ = events.send(AgentEvent::Revised(update.clone()));
                                    push_history(&mut history, format!("user said: {update:?}"));
                                    pending_update = Some(update);
                                    interrupted_by_update = true;
                                    break 'turn_lines;
                                }
                                ConfirmOutcome::Cancelled | ConfirmOutcome::Answer(false) => {
                                    turn_stop.cancel();
                                    let _ = turn_handle.await;
                                    let _ = events.send(AgentEvent::Stopped);
                                    return Ok(String::new());
                                }
                                ConfirmOutcome::Answer(true) => {
                                    if stop.is_cancelled() {
                                        turn_stop.cancel();
                                        let _ = turn_handle.await;
                                        let _ = events.send(AgentEvent::Stopped);
                                        return Ok(String::new());
                                    }
                                }
                            }
                        }
                        Risk::Safe => {}
                    }

                    match cmd {
                        Command::Say { text } => {
                            recent_said = text.clone();
                            let _ = events.send(AgentEvent::Said(text.clone()));
                            push_history(&mut history, format!("say {:?} -> done", text));
                        }
                        Command::Ask { question } => {
                            turn_stop.cancel();
                            let _ = turn_handle.await;
                            let _ = events.send(AgentEvent::Asked(question.clone()));
                            return Ok(question);
                        }
                        Command::Done { summary } => {
                            if verify_design && (!attempted_edit || last_action.is_some()) {
                                if !attempted_edit && reminded_to_act {
                                    turn_stop.cancel();
                                    let _ = turn_handle.await;
                                    let error = "No design edit was performed. Open the intended canvas and try again.";
                                    let _ = events.send(AgentEvent::Failed { error: error.into() });
                                    return Err(anyhow!(error));
                                }
                                reminder = Some(if attempted_edit {
                                    "Check the updated canvas now. If the new variant exists, finish without repeating the edit. Preserve all originals."
                                } else {
                                    reminded_to_act = true;
                                    "No editing action ran. Use the visible editor to perform the requested change safely. If blocked, ask one specific question. Do not give instructions or claim completion."
                                }.into());
                                turn_interrupt.cancel();
                                drop(line_rx);
                                refresh_requested = true;
                                break 'turn_lines;
                            }
                            turn_stop.cancel();
                            let _ = turn_handle.await;
                            let _ = events.send(AgentEvent::Finished {
                                summary: summary.clone(),
                            });
                            return Ok(summary);
                        }
                        Command::Wait { ms } => {
                            step_n += 1;
                            let _ = events.send(AgentEvent::Step {
                                n: step_n,
                                cmd: Command::Wait { ms },
                                status: StepStatus::About,
                            });
                            enum WaitOutcome {
                                Stopped,
                                Revised(String),
                                Done,
                            }
                            let outcome = tokio::select! {
                                biased;
                                _ = stop.cancelled() => WaitOutcome::Stopped,
                                update = next_update(&mut updates) => WaitOutcome::Revised(update),
                                _ = self.screen.settle(Duration::from_millis(ms)) => WaitOutcome::Done,
                            };
                            match outcome {
                                WaitOutcome::Stopped => {
                                    turn_stop.cancel();
                                    let _ = turn_handle.await;
                                    let _ = events.send(AgentEvent::Stopped);
                                    return Ok(String::new());
                                }
                                WaitOutcome::Revised(update) => {
                                    let _ = events.send(AgentEvent::Step {
                                        n: step_n,
                                        cmd: Command::Wait { ms },
                                        status: StepStatus::Done,
                                    });
                                    push_history(&mut history, format!("wait {ms} -> interrupted"));
                                    turn_interrupt.cancel();
                                    drop(line_rx);
                                    let _ = events.send(AgentEvent::Revised(update.clone()));
                                    push_history(&mut history, format!("user said: {update:?}"));
                                    pending_update = Some(update);
                                    interrupted_by_update = true;
                                    break 'turn_lines;
                                }
                                WaitOutcome::Done => {
                                    // A completed settle already covered preceding actions.
                                    // A tiny pause still needs the normal redraw window.
                                    if ms >= REDRAW_WINDOW_MS {
                                        needs_settle = false;
                                    }
                                    let _ = events.send(AgentEvent::Step {
                                        n: step_n,
                                        cmd: Command::Wait { ms },
                                        status: StepStatus::Done,
                                    });
                                    push_history(&mut history, format!("wait {ms} -> done"));
                                }
                            }
                        }
                        action_cmd => {
                            if matches!(
                                action_cmd,
                                Command::Click { .. }
                                    | Command::Double { .. }
                                    | Command::Key { .. }
                                    | Command::Press { .. }
                                    | Command::Url { .. }
                            ) {
                                recent_said.clear();
                            }

                            step_n += 1;
                            let _ = events.send(AgentEvent::Step {
                                n: step_n,
                                cmd: action_cmd.clone(),
                                status: StepStatus::About,
                            });
                            let delay = action_delay(
                                &action_cmd,
                                requires_confirmation,
                                last_action.map(|at| at.elapsed()),
                                self.pre_step_delay,
                            );
                            if !delay.is_zero() && sleep_cancellable(delay, &stop).await {
                                turn_stop.cancel();
                                let _ = turn_handle.await;
                                let _ = events.send(AgentEvent::Stopped);
                                return Ok(String::new());
                            }

                            // A failed action may still have changed the screen.
                            needs_settle = true;
                            let exec_res = tokio::select! {
                                biased;
                                _ = stop.cancelled() => {
                                    turn_stop.cancel();
                                    let _ = turn_handle.await;
                                    let _ = events.send(AgentEvent::Stopped);
                                    return Ok(String::new());
                                }
                                res = self.exec.run(&action_cmd, &frame) => res,
                            };

                            match exec_res {
                                Ok(()) => {
                                    attempted_edit |= matches!(action_cmd, Command::Click { .. }
                                        | Command::Double { .. } | Command::Drag { .. }
                                        | Command::Press { .. } | Command::Type { .. } | Command::Key { .. });
                                    last_action = Some(Instant::now());
                                    chart_opened = matches!(&action_cmd, Command::Url {url} if url.trim_end_matches('/') == TRENDING);
                                    launched |= matches!(
                                        action_cmd,
                                        Command::Open { .. } | Command::Url { .. }
                                    );
                                    let _ = events.send(AgentEvent::Step {
                                        n: step_n,
                                        cmd: action_cmd.clone(),
                                        status: StepStatus::Done,
                                    });
                                    push_history(
                                        &mut history,
                                        format!("{} -> done", format_cmd(&action_cmd)),
                                    );
                                }
                                Err(e) => {
                                    let err_msg = e.to_string();
                                    let _ = events.send(AgentEvent::Step {
                                        n: step_n,
                                        cmd: action_cmd.clone(),
                                        status: StepStatus::Failed(err_msg.clone()),
                                    });
                                    push_history(
                                        &mut history,
                                        format!(
                                            "{} -> FAILED ({err_msg})",
                                            format_cmd_redacted(&action_cmd)
                                        ),
                                    );
                                    reminder = Some(STEP_FAILED_REMINDER.to_string());
                                    turn_interrupt.cancel();
                                    drop(line_rx);
                                    refresh_requested = true;
                                    break 'turn_lines;
                                }
                            }
                        }
                    }
                }
            }

            if interrupted_by_update || refresh_requested {
                let mut turn_handle = turn_handle;
                tokio::select! {
                    biased;
                    _ = stop.cancelled() => {
                        turn_stop.cancel();
                        let _ = turn_handle.await;
                        let _ = events.send(AgentEvent::Stopped);
                        return Ok(String::new());
                    }
                    _ = &mut turn_handle => {}
                }
                if stop.is_cancelled() {
                    let _ = events.send(AgentEvent::Stopped);
                    return Ok(String::new());
                }
                empty_retries = 0;
                if interrupted_by_update {
                    reminder = None;
                }
                continue;
            }

            let turn_result = turn_handle.await;
            if stop.is_cancelled() {
                let _ = events.send(AgentEvent::Stopped);
                return Ok(String::new());
            }

            match turn_result {
                Ok(Ok(())) => {}
                Ok(Err(e)) => {
                    let msg = e.to_string();
                    let _ = events.send(AgentEvent::Failed { error: msg.clone() });
                    return Err(e);
                }
                Err(join_err) => {
                    let msg = format!("turn task failed: {join_err}");
                    let _ = events.send(AgentEvent::Failed { error: msg.clone() });
                    return Err(anyhow!(msg));
                }
            }

            if commands_in_turn == 0 {
                if empty_retries == 0 {
                    empty_retries = 1;
                    reminder = Some(EMPTY_TURN_REMINDER.to_string());
                } else {
                    let msg = "model returned no commands after retry".to_string();
                    let _ = events.send(AgentEvent::Failed { error: msg.clone() });
                    return Err(anyhow!(msg));
                }
            } else {
                empty_retries = 0;
            }
        }

        if stop.is_cancelled() {
            let _ = events.send(AgentEvent::Stopped);
            return Ok(String::new());
        }

        let msg = format!("stopped after {} turns", self.cfg.max_turns);
        let _ = events.send(AgentEvent::Failed { error: msg.clone() });
        Err(anyhow!(msg))
    }
}

/// Wait for the next non-empty live update and join any additional queued updates with spaces.
/// Pends forever once the channel is closed so it never wakes a `tokio::select!` branch.
async fn next_update(updates: &mut Option<UnboundedReceiver<String>>) -> String {
    loop {
        let Some(rx) = updates.as_mut() else {
            return std::future::pending().await;
        };
        match rx.recv().await {
            Some(first) => {
                let mut parts = Vec::new();
                let trimmed = first.trim();
                if !trimmed.is_empty() {
                    parts.push(trimmed.to_string());
                }
                while let Ok(more) = rx.try_recv() {
                    let t = more.trim();
                    if !t.is_empty() {
                        parts.push(t.to_string());
                    }
                }
                if !parts.is_empty() {
                    return parts.join(" ");
                }
            }
            None => {
                *updates = None;
                return std::future::pending().await;
            }
        }
    }
}

/// Non-blocking drain of any queued updates, joining them with spaces.
fn drain_updates(updates: &mut Option<UnboundedReceiver<String>>) -> Option<String> {
    let rx = updates.as_mut()?;
    let mut parts = Vec::new();
    loop {
        match rx.try_recv() {
            Ok(msg) => {
                let t = msg.trim();
                if !t.is_empty() {
                    parts.push(t.to_string());
                }
            }
            Err(tokio::sync::mpsc::error::TryRecvError::Empty) => break,
            Err(tokio::sync::mpsc::error::TryRecvError::Disconnected) => {
                *updates = None;
                break;
            }
        }
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join(" "))
    }
}

fn push_history(history: &mut VecDeque<String>, entry: String) {
    if history.len() == MAX_HISTORY_ENTRIES {
        history.pop_front();
    }
    history.push_back(truncate(&entry, MAX_HISTORY_ENTRY_CHARS));
}

// Only pointer commands animate the overlay. Preserve the focus handoff after
// confirmation and the gap between inputs, crediting time spent streaming.
fn action_delay(
    cmd: &Command,
    confirmed: bool,
    since_action: Option<Duration>,
    delay: Duration,
) -> Duration {
    if confirmed
        || matches!(
            cmd,
            Command::Move { .. }
                | Command::Click { .. }
                | Command::Double { .. }
                | Command::Right { .. }
                | Command::Drag { .. }
                | Command::Scroll { .. }
        )
    {
        delay
    } else {
        delay.saturating_sub(since_action.unwrap_or(delay))
    }
}

/// Sleeps for `dur`, returning `true` if `stop` was cancelled before the sleep finished.
async fn sleep_cancellable(dur: Duration, stop: &CancellationToken) -> bool {
    tokio::select! {
        biased;
        _ = stop.cancelled() => true,
        _ = tokio::time::sleep(dur) => false,
    }
}

fn format_cmd(cmd: &Command) -> String {
    match cmd {
        Command::Move { x, y } => format!("move {x} {y}"),
        Command::Click { x, y } => format!("click {x} {y}"),
        Command::Double { x, y } => format!("double {x} {y}"),
        Command::Right { x, y } => format!("right {x} {y}"),
        Command::Drag { x1, y1, x2, y2 } => format!("drag {x1} {y1} {x2} {y2}"),
        Command::Scroll { x, y, dx, dy } => format!("scroll {x} {y} {dx} {dy}"),
        Command::Press { id } => format!("press {id}"),
        Command::Type { text } => format!("type {text:?}"),
        Command::Key { combo } => format!("key {combo}"),
        Command::Open { app } => format!("open {app:?}"),
        Command::Url { url } => format!("url {url:?}"),
        Command::Wait { ms } => format!("wait {ms}"),
        Command::Say { text } => format!("say {text:?}"),
        Command::Ask { question } => format!("ask {question:?}"),
        Command::Done { summary } => format!("done {summary:?}"),
    }
}

fn format_cmd_redacted(cmd: &Command) -> String {
    match cmd {
        Command::Type { .. } => "type \"<redacted>\"".to_string(),
        other => format_cmd(other),
    }
}

fn truncate(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    if max_chars <= 3 {
        return s.chars().take(max_chars).collect();
    }
    let mut out: String = s.chars().take(max_chars - 3).collect();
    out.push_str("...");
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    include!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../tests/planner.rs"
    ));
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Mutex;
    use tokio::sync::mpsc;

    struct FakeScreen;

    #[async_trait]
    impl Screen for FakeScreen {
        async fn capture(&self) -> anyhow::Result<Frame> {
            Ok(Frame {
                image: vec![1, 2, 3, 4],
                media_type: "image/jpeg".to_string(),
                width: 1280,
                height: 800,
                ui: None,
            })
        }
    }

    type OnRunHook = Arc<dyn Fn(&Command) + Send + Sync>;

    struct FakeExecutor {
        executed: Mutex<Vec<Command>>,
        fail_next: Mutex<Option<String>>,
        on_run: Option<OnRunHook>,
    }

    impl FakeExecutor {
        fn new() -> Self {
            Self {
                executed: Mutex::new(Vec::new()),
                fail_next: Mutex::new(None),
                on_run: None,
            }
        }

        fn failing(msg: &str) -> Self {
            Self {
                executed: Mutex::new(Vec::new()),
                fail_next: Mutex::new(Some(msg.to_string())),
                on_run: None,
            }
        }

        fn with_hook(hook: impl Fn(&Command) + Send + Sync + 'static) -> Self {
            Self {
                executed: Mutex::new(Vec::new()),
                fail_next: Mutex::new(None),
                on_run: Some(Arc::new(hook)),
            }
        }

        fn commands(&self) -> Vec<Command> {
            self.executed.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl Executor for FakeExecutor {
        async fn run(&self, cmd: &Command, _frame: &Frame) -> anyhow::Result<()> {
            self.executed.lock().unwrap().push(cmd.clone());
            if let Some(hook) = &self.on_run {
                hook(cmd);
            }
            if let Some(err) = self.fail_next.lock().unwrap().take() {
                return Err(anyhow!(err));
            }
            Ok(())
        }
    }

    struct FakeGate {
        allow: bool,
        calls: Mutex<Vec<(Command, String)>>,
    }

    impl FakeGate {
        fn new(allow: bool) -> Self {
            Self {
                allow,
                calls: Mutex::new(Vec::new()),
            }
        }

        fn call_count(&self) -> usize {
            self.calls.lock().unwrap().len()
        }
    }

    #[async_trait]
    impl Gate for FakeGate {
        async fn confirm(&self, cmd: &Command, reason: &str) -> bool {
            self.calls
                .lock()
                .unwrap()
                .push((cmd.clone(), reason.to_string()));
            self.allow
        }
    }

    enum FakeTurn {
        Lines(Vec<String>),
        Error(String),
        Hang,
    }

    #[derive(Clone)]
    struct SeenTurn {
        history: Vec<String>,
        reminder: Option<String>,
        user_update: Option<String>,
        message_text: String,
    }

    struct FakeTurnRunner {
        turns: Mutex<VecDeque<FakeTurn>>,
        seen_requests: Mutex<Vec<SeenTurn>>,
        cancelled_flag: Arc<AtomicBool>,
    }

    impl FakeTurnRunner {
        fn new(turns: Vec<FakeTurn>) -> Self {
            Self {
                turns: Mutex::new(turns.into()),
                seen_requests: Mutex::new(Vec::new()),
                cancelled_flag: Arc::new(AtomicBool::new(false)),
            }
        }

        fn seen(&self) -> Vec<SeenTurn> {
            self.seen_requests.lock().unwrap().clone()
        }
    }

    #[async_trait]
    impl TurnRunner for FakeTurnRunner {
        async fn run_turn(
            &self,
            req: TurnRequest,
            lines: UnboundedSender<String>,
            stop: CancellationToken,
            interrupt: CancellationToken,
        ) -> anyhow::Result<()> {
            let raw = crate::claude::build_user_message_json(&req)?;
            let val: serde_json::Value = serde_json::from_str(&raw)?;
            let message_text = val["message"]["content"][0]["text"]
                .as_str()
                .unwrap_or_default()
                .to_string();

            self.seen_requests.lock().unwrap().push(SeenTurn {
                history: req.history,
                reminder: req.reminder,
                user_update: req.user_update,
                message_text,
            });

            let turn = self
                .turns
                .lock()
                .unwrap()
                .pop_front()
                .unwrap_or_else(|| FakeTurn::Lines(vec![]));

            match turn {
                FakeTurn::Lines(ls) => {
                    for l in ls {
                        if stop.is_cancelled() || interrupt.is_cancelled() {
                            break;
                        }
                        if lines.send(l).is_err() {
                            break;
                        }
                    }
                    Ok(())
                }
                FakeTurn::Error(msg) => Err(anyhow!(msg)),
                FakeTurn::Hang => {
                    tokio::select! {
                        _ = stop.cancelled() => {
                            self.cancelled_flag.store(true, Ordering::SeqCst);
                        }
                        _ = interrupt.cancelled() => {}
                    }
                    Ok(())
                }
            }
        }
    }

    fn drain_events(mut rx: mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[tokio::test]
    async fn act_executes_and_reports_step_failure_without_aborting() {
        let exec = Arc::new(FakeExecutor::failing("accessibility denied"));
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec![
                "click 50 60".into(),
                "click 99 99".into(),
                "done \"Premature\"".into(),
            ]),
            FakeTurn::Lines(vec!["done \"Recovered\"".into()]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner.clone(),
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run("click button", tx, CancellationToken::new())
            .await;
        assert_eq!(res.unwrap(), "Recovered");
        // Remaining commands in turn 1 must not execute after the failure.
        assert_eq!(exec.commands(), vec![Command::Click { x: 50, y: 60 }]);

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Step {
            n: 1,
            cmd: Command::Click { x: 50, y: 60 },
            status: StepStatus::Failed("accessibility denied".into()),
        }));
        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].history[0].contains("click 50 60 -> FAILED (accessibility denied)"));
        assert_eq!(seen[1].reminder.as_deref(), Some(STEP_FAILED_REMINDER));
    }

    #[tokio::test]
    async fn blocked_command_is_skipped_and_never_executed() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec![
                "type \"sk-ant-secret123\"".into(),
                "click 10 20".into(),
                "done \"Premature\"".into(),
            ]),
            FakeTurn::Lines(vec!["done \"Skipped secret\"".into()]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner.clone(),
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent.run("enter key", tx, CancellationToken::new()).await;
        assert_eq!(res.unwrap(), "Skipped secret");
        assert!(exec.commands().is_empty());

        let events = drain_events(rx);
        let skipped = events.iter().any(|e| {
            matches!(
                e,
                AgentEvent::Step {
                    n: 1,
                    cmd: Command::Type { .. },
                    status: StepStatus::Skipped(reason),
                } if !reason.is_empty()
            )
        });
        assert!(
            skipped,
            "expected StepStatus::Skipped event, got {events:?}"
        );

        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert!(seen[1].history[0].contains("type \"<redacted>\" -> SKIPPED ("));
        assert_eq!(seen[1].reminder.as_deref(), Some(STEP_FAILED_REMINDER));
    }

    #[tokio::test]
    async fn confirm_denied_emits_stopped_and_ends() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(false));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Lines(vec![
            "say \"Sending the email now\"".into(),
            "click 400 500".into(),
            "done \"Should not reach\"".into(),
        ])]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate.clone(),
            runner,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent.run("send email", tx, CancellationToken::new()).await;
        assert!(res.is_ok());
        assert_eq!(gate.call_count(), 1);
        assert!(exec.commands().is_empty());

        let events = drain_events(rx);
        assert_eq!(events.last(), Some(&AgentEvent::Stopped));
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::Finished { .. })));
    }

    #[tokio::test]
    async fn risky_say_carries_across_turns_and_clears_after_click() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["say \"Ready to delete the draft\"".into()]),
            FakeTurn::Lines(vec![
                "click 100 200".into(),
                "click 300 400".into(),
                "done \"Deleted\"".into(),
            ]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate.clone(),
            runner,
        );

        let (tx, _rx) = mpsc::unbounded_channel();
        let res = agent
            .run("delete draft", tx, CancellationToken::new())
            .await;
        assert_eq!(res.unwrap(), "Deleted");
        // First click on turn 2 must trigger confirmation; second click must not.
        assert_eq!(gate.call_count(), 1);
        assert_eq!(exec.commands().len(), 2);
    }

    #[tokio::test]
    async fn ask_emits_asked_and_returns_question() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Lines(vec![
            "ask \"Which account should I use?\"".into(),
            "click 10 20".into(),
        ])]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent.run("sign in", tx, CancellationToken::new()).await;
        assert_eq!(res.unwrap(), "Which account should I use?");
        assert!(exec.commands().is_empty());

        let events = drain_events(rx);
        assert_eq!(
            events.last(),
            Some(&AgentEvent::Asked("Which account should I use?".into()))
        );
    }

    #[tokio::test]
    async fn stop_token_cancels_hanging_turn_and_emits_stopped() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Hang]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec,
            gate,
            runner,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let stop_clone = stop.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(50)).await;
            stop_clone.cancel();
        });

        let res = agent.run("wait forever", tx, stop).await;
        assert!(res.is_ok());

        let events = drain_events(rx);
        assert_eq!(events.last(), Some(&AgentEvent::Stopped));
    }

    #[tokio::test]
    async fn dropping_run_future_cancels_active_turn() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Hang]));
        let cancelled = Arc::clone(&runner.cancelled_flag);

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec,
            gate,
            runner,
        );

        let (tx, _rx) = mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        {
            let run_fut = agent.run("dropped", tx, stop);
            let _ = tokio::time::timeout(Duration::from_millis(50), run_fut).await;
        }
        // Give the spawned turn task a moment to observe cancellation from the drop guard.
        tokio::time::sleep(Duration::from_millis(30)).await;
        assert!(
            cancelled.load(Ordering::SeqCst),
            "dropping Agent::run future should cancel active turn via drop guard"
        );
    }

    #[tokio::test]
    async fn max_turns_reached_emits_failed() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["wait 10".into()]),
            FakeTurn::Lines(vec!["wait 10".into()]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig {
                max_turns: 2,
                ..AgentConfig::default()
            },
            Arc::new(FakeScreen),
            exec,
            gate,
            runner,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent.run("loop", tx, CancellationToken::new()).await;
        let err = res.unwrap_err().to_string();
        assert_eq!(err, "stopped after 2 turns");

        let events = drain_events(rx);
        assert_eq!(
            events.last(),
            Some(&AgentEvent::Failed {
                error: "stopped after 2 turns".into()
            })
        );
    }

    #[tokio::test]
    async fn empty_turn_retries_once_with_reminder_then_fails() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["# comment only".into(), "nonsense line".into()]),
            FakeTurn::Lines(vec!["   ".into()]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig {
                max_turns: 5,
                ..AgentConfig::default()
            },
            Arc::new(FakeScreen),
            exec,
            gate,
            runner.clone(),
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run("do something", tx, CancellationToken::new())
            .await;
        assert!(res.is_err());

        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].reminder.is_none());
        assert!(seen[1].reminder.is_some());
        assert!(seen[1].history.is_empty());

        let events = drain_events(rx);
        assert!(matches!(events.last(), Some(AgentEvent::Failed { .. })));
    }

    #[tokio::test]
    async fn prose_and_fences_are_ignored_when_commands_present() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Lines(vec![
            "Sure, I'll open that for you:".into(),
            "```".into(),
            "1. press 3".into(),
            "done \"Pressed\"".into(),
            "```".into(),
        ])]));

        let mut agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner,
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (tx, _rx) = mpsc::unbounded_channel();
        let res = agent
            .run("press button", tx, CancellationToken::new())
            .await;
        assert_eq!(res.unwrap(), "Pressed");
        assert_eq!(exec.commands(), vec![Command::Press { id: 3 }]);
    }

    #[tokio::test]
    async fn settle_called_after_actions_without_doubling_a_wait() {
        struct RecordingScreen {
            settles: Mutex<Vec<Duration>>,
        }

        #[async_trait]
        impl Screen for RecordingScreen {
            async fn capture(&self) -> anyhow::Result<Frame> {
                Ok(Frame {
                    image: vec![1, 2, 3],
                    media_type: "image/jpeg".to_string(),
                    width: 1280,
                    height: 800,
                    ui: None,
                })
            }

            async fn settle(&self, max: Duration) {
                self.settles.lock().unwrap().push(max);
            }
        }

        let screen = Arc::new(RecordingScreen {
            settles: Mutex::new(Vec::new()),
        });
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["say \"Looking\"".into()]),
            FakeTurn::Lines(vec!["key tab".into(), "wait 1200".into()]),
            FakeTurn::Lines(vec!["key escape".into()]),
            FakeTurn::Lines(vec!["done \"Settled\"".into()]),
        ]));

        let agent = Agent::with_runner(AgentConfig::default(), screen.clone(), exec, gate, runner);

        let (tx, _rx) = mpsc::unbounded_channel();
        let res = agent.run("wait", tx, CancellationToken::new()).await;
        assert_eq!(res.unwrap(), "Settled");
        assert_eq!(
            *screen.settles.lock().unwrap(),
            vec![Duration::from_millis(1200), Duration::from_millis(2500)]
        );
    }

    #[tokio::test]
    async fn inter_turn_settle_wakes_early_on_live_update() {
        struct SlowSettleScreen;

        #[async_trait]
        impl Screen for SlowSettleScreen {
            async fn capture(&self) -> anyhow::Result<Frame> {
                Ok(Frame {
                    image: vec![1, 2, 3],
                    media_type: "image/jpeg".to_string(),
                    width: 1280,
                    height: 800,
                    ui: None,
                })
            }

            async fn settle(&self, max: Duration) {
                tokio::time::sleep(max).await;
            }
        }

        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["key tab".into()]),
            FakeTurn::Lines(vec!["done \"Revised during settle\"".into()]),
        ]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(SlowSettleScreen),
            exec,
            gate,
            runner.clone(),
        );

        let (update_tx, update_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = update_tx.send("change course now".to_string());
        });

        let start = std::time::Instant::now();
        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("start", tx, CancellationToken::new(), update_rx)
            .await;
        assert_eq!(res.unwrap(), "Revised during settle");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "inter-turn settle should wake early on live update, took {:?}",
            start.elapsed()
        );

        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1].user_update.as_deref(), Some("change course now"));

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Revised("change course now".into())));
    }

    #[tokio::test]
    async fn runner_error_emits_failed() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Error(
            "claude exited with status 1".into(),
        )]));

        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec,
            gate,
            runner,
        );

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent.run("boom", tx, CancellationToken::new()).await;
        assert_eq!(res.unwrap_err().to_string(), "claude exited with status 1");

        let events = drain_events(rx);
        assert_eq!(
            events.last(),
            Some(&AgentEvent::Failed {
                error: "claude exited with status 1".into()
            })
        );
    }

    #[tokio::test]
    async fn update_mid_turn_drops_remaining_commands_and_revises_next_turn() {
        let (update_tx, update_rx) = mpsc::unbounded_channel::<String>();
        let update_tx_hook = update_tx.clone();
        let exec = Arc::new(FakeExecutor::with_hook(move |cmd| {
            if matches!(cmd, Command::Click { x: 10, y: 20 }) {
                let _ = update_tx_hook.send("actually open Notes instead".to_string());
            }
        }));
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec![
                "click 10 20".into(),
                "click 30 40".into(),
                "click 50 60".into(),
            ]),
            FakeTurn::Lines(vec![
                "open \"Notes\"".into(),
                "done \"Opened Notes\"".into(),
            ]),
        ]));

        let mut agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner.clone(),
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("open safari", tx, CancellationToken::new(), update_rx)
            .await;
        assert_eq!(res.unwrap(), "Opened Notes");

        // Command 1 finished, commands 2 & 3 from turn 1 were dropped, turn 2 executed open "Notes".
        assert_eq!(
            exec.commands(),
            vec![
                Command::Click { x: 10, y: 20 },
                Command::Open {
                    app: "Notes".into()
                }
            ]
        );

        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert!(seen[0].user_update.is_none());
        assert_eq!(
            seen[1].user_update.as_deref(),
            Some("actually open Notes instead")
        );
        assert!(
            seen[1]
                .message_text
                .contains("The user just said: \"actually open Notes instead\". Revise: continue, change course, or stop, as they want."),
            "unexpected turn 2 text: {}",
            seen[1].message_text
        );

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Revised("actually open Notes instead".into())));
    }

    #[tokio::test]
    async fn multiple_queued_updates_are_joined() {
        let (update_tx, update_rx) = mpsc::unbounded_channel::<String>();
        let update_tx_hook = update_tx.clone();
        let exec = Arc::new(FakeExecutor::with_hook(move |cmd| {
            if matches!(cmd, Command::Click { x: 10, y: 20 }) {
                let _ = update_tx_hook.send("wait no".to_string());
                let _ = update_tx_hook.send("open Calculator".to_string());
                let _ = update_tx_hook.send("   ".to_string());
                let _ = update_tx_hook.send("please".to_string());
            }
        }));
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["click 10 20".into(), "click 99 99".into()]),
            FakeTurn::Lines(vec!["done \"Switched\"".into()]),
        ]));

        let mut agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner.clone(),
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("open safari", tx, CancellationToken::new(), update_rx)
            .await;
        assert_eq!(res.unwrap(), "Switched");

        // Second click from turn 1 was dropped.
        assert_eq!(exec.commands(), vec![Command::Click { x: 10, y: 20 }]);

        let seen = runner.seen();
        assert_eq!(seen.len(), 2);
        assert_eq!(
            seen[1].user_update.as_deref(),
            Some("wait no open Calculator please")
        );
        assert!(seen[1]
            .message_text
            .contains("The user just said: \"wait no open Calculator please\"."));

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Revised(
            "wait no open Calculator please".into()
        )));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn live_update_mid_turn_reuses_single_claude_process_and_drops_stale_commands() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let spawns_file = dir.path().join("spawns.txt");
        let turn2_stdin_file = dir.path().join("turn2_stdin.txt");
        let stub = dir.path().join("claude-live-update");
        let script = format!(
            r#"#!/bin/sh
echo "1" >> "{spawns}"
turn=0
while IFS= read -r line; do
  turn=$((turn + 1))
  if [ "$turn" = "1" ]; then
    printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"click 10 20\n"}}]}}}}'
    sleep 0.08
    printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"click 30 40\nclick 50 60\n"}}]}}}}'
    printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
  else
    printf '%s\n' "$line" > "{turn2_stdin}"
    printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"open \"Notes\"\ndone \"Revised ok\"\n"}}]}}}}'
    printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
  fi
done
"#,
            spawns = spawns_file.display(),
            turn2_stdin = turn2_stdin_file.display(),
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (update_tx, update_rx) = mpsc::unbounded_channel::<String>();
        let update_tx_hook = update_tx.clone();
        let exec = Arc::new(FakeExecutor::with_hook(move |cmd| {
            if matches!(cmd, Command::Click { x: 10, y: 20 }) {
                let _ = update_tx_hook.send("open Notes instead".to_string());
            }
        }));
        let gate = Arc::new(FakeGate::new(true));
        let session = Arc::new(ClaudeSession::with_binary(stub));

        let mut agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            session,
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("open safari", tx, CancellationToken::new(), update_rx)
            .await;
        assert_eq!(res.unwrap(), "Revised ok");

        // Spawn count must stay 1 across the mid-turn update!
        let spawn_count = std::fs::read_to_string(&spawns_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(
            spawn_count, 1,
            "mid-turn update must reuse the same process"
        );

        // No stale commands (`click 30 40`, `click 50 60`) from turn 1 executed.
        assert_eq!(
            exec.commands(),
            vec![
                Command::Click { x: 10, y: 20 },
                Command::Open {
                    app: "Notes".into()
                }
            ]
        );

        // Turn 2 stdin preserves original Task + live update + previous step history.
        let turn2_raw = std::fs::read_to_string(&turn2_stdin_file).unwrap();
        let turn2_val: serde_json::Value = serde_json::from_str(turn2_raw.trim()).unwrap();
        let turn2_text = turn2_val["message"]["content"][0]["text"].as_str().unwrap();
        assert!(turn2_text.starts_with("Task: open safari"));
        assert!(turn2_text.contains("The user just said: \"open Notes instead\"."));
        assert!(turn2_text.contains("click 10 20 -> done"));

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Revised("open Notes instead".into())));
    }

    #[tokio::test]
    async fn wait_wakes_on_live_update_and_revises_immediately() {
        let exec = Arc::new(FakeExecutor::new());
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![
            FakeTurn::Lines(vec!["wait 5000".into(), "click 99 99".into()]),
            FakeTurn::Lines(vec!["done \"Woke early\"".into()]),
        ]));

        let mut agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            exec.clone(),
            gate,
            runner.clone(),
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (update_tx, update_rx) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(40)).await;
            let _ = update_tx.send("stop waiting".to_string());
        });

        let start = std::time::Instant::now();
        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("wait then click", tx, CancellationToken::new(), update_rx)
            .await;
        assert_eq!(res.unwrap(), "Woke early");
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "Wait should have woken immediately on update, took {:?}",
            start.elapsed()
        );
        assert!(
            exec.commands().is_empty(),
            "stale click after wait must be dropped"
        );

        let events = drain_events(rx);
        assert!(events.contains(&AgentEvent::Revised("stop waiting".into())));
    }

    #[tokio::test]
    async fn stop_after_update_on_last_turn_emits_stopped_not_failed() {
        let (update_tx, update_rx) = mpsc::unbounded_channel::<String>();
        let stop = CancellationToken::new();
        let stop_for_hook = stop.clone();
        let update_tx_hook = update_tx.clone();
        let exec = Arc::new(FakeExecutor::with_hook(move |_| {
            let _ = update_tx_hook.send("change course".to_string());
            stop_for_hook.cancel();
        }));
        let gate = Arc::new(FakeGate::new(true));
        let runner = Arc::new(FakeTurnRunner::new(vec![FakeTurn::Lines(vec![
            "click 10 20".into(),
            "click 30 40".into(),
        ])]));

        let mut agent = Agent::with_runner(
            AgentConfig {
                max_turns: 1,
                ..AgentConfig::default()
            },
            Arc::new(FakeScreen),
            exec,
            gate,
            runner,
        );
        agent.pre_step_delay = Duration::from_millis(1);

        let (tx, rx) = mpsc::unbounded_channel();
        let res = agent
            .run_with_updates("last turn", tx, stop, update_rx)
            .await;
        assert!(res.is_ok());

        let events = drain_events(rx);
        assert_eq!(events.last(), Some(&AgentEvent::Stopped));
        assert!(!events
            .iter()
            .any(|e| matches!(e, AgentEvent::Failed { .. })));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn dropping_run_with_updates_between_turns_kills_child_process() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("child.pid");
        let stub = dir.path().join("claude-drop-between");
        let script = format!(
            r#"#!/bin/sh
echo $$ > "{pid}"
while IFS= read -r _line; do
  printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"wait 5000\n"}}]}}}}'
  printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
done
"#,
            pid = pid_file.display(),
        );
        std::fs::write(&stub, script).unwrap();
        std::fs::set_permissions(&stub, std::fs::Permissions::from_mode(0o755)).unwrap();

        let session = Arc::new(ClaudeSession::with_binary(stub));
        // Keep `agent` alive past the dropped `run_with_updates` future.
        let agent = Agent::with_runner(
            AgentConfig::default(),
            Arc::new(FakeScreen),
            Arc::new(FakeExecutor::new()),
            Arc::new(FakeGate::new(true)),
            session,
        );

        let (tx, mut rx) = mpsc::unbounded_channel();
        let (_utx, urx) = mpsc::unbounded_channel();
        {
            // Turn 1's `run_turn` completes immediately and puts the process back in `ClaudeSession`,
            // then `Agent` emits `StepStatus::About` for `wait 5000` and sleeps; drop the future then.
            let fut = agent.run_with_updates("drop me", tx, CancellationToken::new(), urx);
            tokio::pin!(fut);
            loop {
                tokio::select! {
                    _ = &mut fut => panic!("run_with_updates finished unexpectedly"),
                    ev = rx.recv() => {
                        if matches!(ev, Some(AgentEvent::Step { status: StepStatus::About, .. })) {
                            break;
                        }
                    }
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;

        let pid_str = std::fs::read_to_string(&pid_file).unwrap();
        let pid = pid_str.trim().parse::<libc::pid_t>().unwrap();
        // SAFETY: signal 0 only checks process existence without delivering a signal.
        let alive = unsafe { libc::kill(pid, 0) } == 0;
        assert!(
            !alive,
            "child process {pid} should be killed by drop guard even while Agent stays alive"
        );
    }

    #[test]
    fn history_is_bounded_to_30_entries_and_200_chars() {
        let mut h = VecDeque::new();
        for i in 0..45 {
            push_history(&mut h, format!("entry {i}: {}", "x".repeat(300)));
        }
        assert_eq!(h.len(), MAX_HISTORY_ENTRIES);
        assert!(h.front().unwrap().starts_with("entry 15:"));
        assert!(h.back().unwrap().starts_with("entry 44:"));
        for entry in &h {
            assert!(entry.chars().count() <= MAX_HISTORY_ENTRY_CHARS);
        }
    }
}
