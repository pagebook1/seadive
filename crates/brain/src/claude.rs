use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, Context};
use async_trait::async_trait;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::json;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::mpsc::UnboundedSender;
use tokio_util::sync::CancellationToken;

use crate::agent::{TurnRequest, TurnRunner};

const AUTH_STATUS_TIMEOUT: Duration = Duration::from_secs(5);
const EXIT_TIMEOUT: Duration = Duration::from_secs(3);
const DRAIN_TIMEOUT: Duration = Duration::from_secs(3);
const STDERR_TIMEOUT: Duration = Duration::from_secs(1);
const MAX_STDERR_BYTES: usize = 16 * 1024;
const MAX_STDOUT_LINE_BYTES: usize = 4 * 1024 * 1024;
const MAX_SPLITTER_BUF_BYTES: usize = 64 * 1024;

/// Environment variables passed through to the `claude` subprocess.
///
/// `ANTHROPIC_*` variables are deliberately excluded so the CLI always bills
/// the user's signed-in Claude account rather than an API key.
const ENV_ALLOW_LIST: &[&str] = &[
    "PATH",
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "TERM",
    "LANG",
    "LC_ALL",
    "LC_CTYPE",
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "NO_PROXY",
    "ALL_PROXY",
    "http_proxy",
    "https_proxy",
    "no_proxy",
    "all_proxy",
    "CLAUDE_CONFIG_DIR",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SignIn {
    Missing,
    ClaudeAccount,
    ApiKey,
    SignedOut,
    Unknown,
}

/// Locate a safe `claude` CLI binary.
///
/// If `UPDRAFT_CLAUDE_BIN` is set and non-empty, it must be an absolute path
/// passing the same ownership and permission checks; no fallback is performed.
/// Otherwise searches `~/.local/bin`, `~/.claude/local`, `/opt/homebrew/bin`,
/// `/usr/local/bin`, and then absolute directories in `PATH`.
pub fn find_claude() -> Option<PathBuf> {
    let override_bin = std::env::var_os("UPDRAFT_CLAUDE_BIN");
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path_env = std::env::var_os("PATH");
    find_claude_with(
        override_bin.as_deref(),
        home.as_deref(),
        path_env.as_deref(),
    )
}

fn find_claude_with(
    override_bin: Option<&OsStr>,
    home: Option<&Path>,
    path_env: Option<&OsStr>,
) -> Option<PathBuf> {
    if let Some(raw) = override_bin {
        if !raw.is_empty() {
            let path = Path::new(raw);
            if !path.is_absolute() {
                return None;
            }
            return validate_claude_binary(path);
        }
    }

    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(h) = home {
        candidates.push(h.join(".local/bin/claude"));
        candidates.push(h.join(".claude/local/claude"));
    }
    candidates.push(PathBuf::from("/opt/homebrew/bin/claude"));
    candidates.push(PathBuf::from("/usr/local/bin/claude"));

    if let Some(paths) = path_env {
        for dir in std::env::split_paths(paths) {
            if dir.is_absolute() {
                candidates.push(dir.join("claude"));
            }
        }
    }

    for candidate in candidates {
        if let Some(resolved) = validate_claude_binary(&candidate) {
            return Some(resolved);
        }
    }

    None
}

/// Resolve symlinks on `candidate` and verify the target is a regular
/// executable owned by the current user or root and not group/world-writable.
fn validate_claude_binary(candidate: &Path) -> Option<PathBuf> {
    let target = std::fs::canonicalize(candidate).ok()?;
    let meta = std::fs::metadata(&target).ok()?;
    if !meta.is_file() {
        return None;
    }

    #[cfg(unix)]
    {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        use std::os::unix::fs::MetadataExt;

        let mode = meta.mode();
        // Must not be group-writable or world-writable.
        if (mode & 0o022) != 0 {
            return None;
        }
        let uid = meta.uid();
        // SAFETY: `geteuid` is always safe to call and has no preconditions.
        let current_uid = unsafe { libc::geteuid() };
        if uid != 0 && uid != current_uid {
            return None;
        }
        // Verify the binary is actually executable by this process.
        let c_path = CString::new(target.as_os_str().as_bytes()).ok()?;
        // SAFETY: `c_path` is a valid NUL-terminated path string.
        if unsafe { libc::access(c_path.as_ptr(), libc::X_OK) } != 0 {
            return None;
        }
    }

    Some(target)
}

/// Query `<claude> auth status` (with a 5 s timeout) and classify the sign-in state.
pub async fn sign_in_status() -> SignIn {
    let Some(bin) = find_claude() else {
        return SignIn::Missing;
    };

    check_sign_in(&bin).await
}

async fn check_sign_in(bin: &Path) -> SignIn {
    // Match the planner's settings scope without loading a local project's configuration.
    let Ok(dir) = tempfile::TempDir::new() else {
        return SignIn::Unknown;
    };
    let mut cmd = Command::new(bin);
    cmd.args(["--setting-sources", "project", "auth", "status", "--json"])
        .current_dir(dir.path())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    apply_safe_env(&mut cmd);

    let child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return SignIn::Missing,
        Err(_) => return SignIn::Unknown,
    };

    let output = match tokio::time::timeout(AUTH_STATUS_TIMEOUT, child.wait_with_output()).await {
        Ok(Ok(out)) => out,
        _ => return SignIn::Unknown,
    };

    let stdout = String::from_utf8_lossy(&output.stdout);
    match parse_auth_status_json(&stdout) {
        // Claude exits with code 1 when it reports loggedIn=false.
        SignIn::SignedOut => SignIn::SignedOut,
        status if output.status.success() => status,
        _ => SignIn::Unknown,
    }
}

#[cfg(all(test, unix))]
#[path = "../../../tests/signin.rs"]
mod signin;

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AuthStatusPayload {
    logged_in: Option<bool>,
    auth_method: Option<String>,
}

pub(crate) fn parse_auth_status_json(stdout: &str) -> SignIn {
    let trimmed = stdout.trim();
    let Ok(payload) = serde_json::from_str::<AuthStatusPayload>(trimmed) else {
        return SignIn::Unknown;
    };

    match payload.logged_in {
        Some(false) => SignIn::SignedOut,
        Some(true) => {
            let method = payload
                .auth_method
                .as_deref()
                .map(|s| s.trim().to_ascii_lowercase());
            match method.as_deref() {
                Some("claude.ai") => SignIn::ClaudeAccount,
                Some(m)
                    if m == "api_key"
                        || m == "apikey"
                        || m == "api-key"
                        || m == "anthropic_api_key"
                        || m == "console"
                        || (m.contains("api") && m.contains("key")) =>
                {
                    SignIn::ApiKey
                }
                _ => SignIn::Unknown,
            }
        }
        None => SignIn::Unknown,
    }
}

fn apply_safe_env(cmd: &mut Command) {
    cmd.env_clear();
    for &key in ENV_ALLOW_LIST {
        if key.starts_with("ANTHROPIC_") {
            continue;
        }
        if let Some(val) = std::env::var_os(key) {
            cmd.env(key, val);
        }
    }
}

// A comparison may span literal lines. Keep the entire final answer inert,
// including any command-looking text embedded in a video title.
pub(crate) fn answer_block(block: &str) -> std::borrow::Cow<'_, str> {
    let trimmed = block.trim();
    if let Some(answer) = trimmed.strip_prefix("done ") {
        if trimmed.len() > MAX_SPLITTER_BUF_BYTES {
            return "".into();
        }
        if answer.contains('\n') || updraft_protocol::parse_reply(trimmed).0.is_empty() {
            let body = answer.trim().trim_matches('"');
            if !body.is_empty() {
                return format!("done {}", json!(body)).into();
            }
        }
    }
    block.into()
}

/// Incrementally splits streamed text chunks into complete lines,
/// capping the buffered partial line at [`MAX_SPLITTER_BUF_BYTES`].
#[derive(Debug)]
pub(crate) struct LineSplitter {
    buf: String,
    max_bytes: usize,
    overflowed: bool,
}

impl Default for LineSplitter {
    fn default() -> Self {
        Self::with_limit(MAX_SPLITTER_BUF_BYTES)
    }
}

impl LineSplitter {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn with_limit(max_bytes: usize) -> Self {
        Self {
            buf: String::new(),
            max_bytes,
            overflowed: false,
        }
    }

    /// Append `chunk` and return all complete lines terminated by `\n`.
    /// Lines exceeding `max_bytes` are discarded up to the next `\n`.
    pub(crate) fn push(&mut self, chunk: &str) -> Vec<String> {
        let mut lines = Vec::new();
        for part in chunk.split_inclusive('\n') {
            let has_newline = part.ends_with('\n');
            let body = if has_newline {
                &part[..part.len() - 1]
            } else {
                part
            };

            if !self.overflowed {
                if self.buf.len() + body.len() <= self.max_bytes {
                    self.buf.push_str(body);
                } else {
                    self.buf.clear();
                    self.overflowed = true;
                }
            }

            if has_newline {
                if self.overflowed {
                    self.overflowed = false;
                } else {
                    if self.buf.ends_with('\r') {
                        self.buf.pop();
                    }
                    lines.push(std::mem::take(&mut self.buf));
                }
            }
        }
        lines
    }

    /// Flush any remaining partial line at a block boundary or end-of-stream.
    pub(crate) fn finish(&mut self) -> Option<String> {
        if self.overflowed {
            self.overflowed = false;
            self.buf.clear();
            return None;
        }
        if self.buf.is_empty() {
            return None;
        }
        let mut line = std::mem::take(&mut self.buf);
        if line.ends_with('\r') {
            line.pop();
        }
        Some(line)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum BoundedLine {
    Line(String),
    Overflow,
}

/// Reads a single `\n`-delimited line from `reader` with a hard `max_bytes` cap.
/// If a line exceeds `max_bytes`, remaining bytes up to the next `\n` (or EOF)
/// are drained and discarded, returning `Ok(Some(BoundedLine::Overflow))`.
async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> std::io::Result<Option<BoundedLine>> {
    let mut line_buf: Vec<u8> = Vec::new();
    let mut overflowed = false;

    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if overflowed {
                return Ok(Some(BoundedLine::Overflow));
            }
            if line_buf.is_empty() {
                return Ok(None);
            }
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
            return Ok(Some(BoundedLine::Line(
                String::from_utf8_lossy(&line_buf).into_owned(),
            )));
        }

        if let Some(nl_pos) = available.iter().position(|&b| b == b'\n') {
            let chunk = &available[..nl_pos];
            if !overflowed {
                if line_buf.len() + chunk.len() <= max_bytes {
                    line_buf.extend_from_slice(chunk);
                } else {
                    line_buf.clear();
                    overflowed = true;
                }
            }
            reader.consume(nl_pos + 1);

            if overflowed {
                return Ok(Some(BoundedLine::Overflow));
            }
            if line_buf.last() == Some(&b'\r') {
                line_buf.pop();
            }
            return Ok(Some(BoundedLine::Line(
                String::from_utf8_lossy(&line_buf).into_owned(),
            )));
        } else {
            let len = available.len();
            if !overflowed {
                if line_buf.len() + len <= max_bytes {
                    line_buf.extend_from_slice(available);
                } else {
                    line_buf.clear();
                    overflowed = true;
                }
            }
            reader.consume(len);
        }
    }
}

/// Parsed representation of one line from `claude --output-format stream-json`.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum StreamLine {
    AssistantText(Vec<String>),
    ResultOk(Option<String>),
    ResultError(String),
    Ignore,
}

pub(crate) fn parse_stream_json_line(line: &str) -> StreamLine {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return StreamLine::Ignore;
    }

    let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed) else {
        tracing::debug!("ignoring non-JSON stdout line from claude");
        return StreamLine::Ignore;
    };

    let Some(kind) = val.get("type").and_then(|v| v.as_str()) else {
        return StreamLine::Ignore;
    };

    match kind {
        "assistant" => {
            let mut texts = Vec::new();
            if let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in blocks {
                    if block.get("type").and_then(|t| t.as_str()) == Some("text") {
                        if let Some(text) = block.get("text").and_then(|t| t.as_str()) {
                            texts.push(text.to_string());
                        }
                    }
                }
            }
            if texts.is_empty() {
                StreamLine::Ignore
            } else {
                StreamLine::AssistantText(texts)
            }
        }
        "result" => {
            let subtype = val.get("subtype");
            let error = val.get("is_error");
            let success = subtype.is_some_and(|v| v == "success");
            let no_error = error.and_then(|v| v.as_bool()) == Some(false);
            if (success && (no_error || error.is_none())) || (subtype.is_none() && no_error) {
                let text = val
                    .get("result")
                    .and_then(|v| v.as_str())
                    .filter(|s| s.len() <= MAX_SPLITTER_BUF_BYTES)
                    .map(str::to_owned);
                return StreamLine::ResultOk(text);
            }
            let message = val
                .get("result")
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
                .map(|s| s.to_string())
                .or_else(|| {
                    val.get("error")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.trim().is_empty())
                        .map(|s| s.to_string())
                })
                .or_else(|| {
                    val.get("errors").and_then(|v| v.as_array()).map(|arr| {
                        arr.iter()
                            .filter_map(|e| e.as_str())
                            .collect::<Vec<_>>()
                            .join("; ")
                    })
                })
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "claude CLI returned an error".to_string());
            StreamLine::ResultError(message)
        }
        _ => StreamLine::Ignore,
    }
}

fn forward_result(
    text: &str,
    lines: &UnboundedSender<String>,
    stop: &CancellationToken,
    interrupt: &CancellationToken,
) {
    let block = answer_block(text);
    let commands = block.lines().filter(|s| !s.trim().is_empty());
    // Validate before sending anything. In particular, never drop a malformed
    // focus command and forward the keystrokes that follow it.
    if block.len() > MAX_SPLITTER_BUF_BYTES
        || commands
            .clone()
            .any(|s| updraft_protocol::parse_line(s).is_err())
    {
        return;
    }
    for command in commands {
        if stop.is_cancelled()
            || interrupt.is_cancelled()
            || lines.send(command.to_owned()).is_err()
        {
            break;
        }
    }
}

pub(crate) fn build_user_message_json(req: &TurnRequest) -> anyhow::Result<String> {
    let mut text = format!("Task: {}", req.task);

    if let Some(update) = &req.user_update {
        text.push_str(&format!(
            "\n\nThe user just said: \"{update}\". Revise: continue, change course, or stop, as they want."
        ));
    }

    if let Some(ui) = &req.frame.ui {
        if !ui.trim().is_empty() {
            text.push_str("\n\nUI elements (use press N):\n");
            text.push_str(ui);
        }
    }

    if !req.history.is_empty() {
        text.push_str("\n\nPrevious steps:");
        for (idx, entry) in req.history.iter().enumerate() {
            text.push_str(&format!("\n{}. {entry}", idx + 1));
        }
    }

    if let Some(reminder) = &req.reminder {
        text.push_str("\n\n");
        text.push_str(reminder);
    }

    text.push_str(&format!(
        "\n\nScreen size: {}x{} px",
        req.frame.width, req.frame.height
    ));

    text.push_str("\nRespond in Seadive command lines only. The desktop executor carries out your commands. Use click X Y for visible controls, then inspect the next frame. No commentary outside commands.");
    let encoded_image = base64::engine::general_purpose::STANDARD.encode(&req.frame.image);

    let payload = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": [
                {
                    "type": "text",
                    "text": text
                },
                {
                    "type": "image",
                    "source": {
                        "type": "base64",
                        "media_type": req.frame.media_type,
                        "data": encoded_image
                    }
                }
            ]
        }
    });

    serde_json::to_string(&payload).context("failed to serialize stream-json user message")
}

/// Append `data` to `buf`, retaining only the LAST `max_bytes` bytes.
fn append_stderr_tail(buf: &mut Vec<u8>, data: &[u8], max_bytes: usize) {
    if max_bytes == 0 {
        buf.clear();
        return;
    }
    if data.len() >= max_bytes {
        buf.clear();
        buf.extend_from_slice(&data[data.len() - max_bytes..]);
        return;
    }
    let overflow = (buf.len() + data.len()).saturating_sub(max_bytes);
    if overflow > 0 {
        buf.drain(..overflow);
    }
    buf.extend_from_slice(data);
}

struct RunningProcess {
    model: String,
    stdin: Option<tokio::process::ChildStdin>,
    stdout_reader: BufReader<tokio::process::ChildStdout>,
    child: tokio::process::Child,
    stderr_buf: Arc<std::sync::Mutex<Vec<u8>>>,
    stderr_task: tokio::task::JoinHandle<()>,
    _tmp_dir: tempfile::TempDir,
}

impl Drop for RunningProcess {
    fn drop(&mut self) {
        let _ = self.child.start_kill();
        self.stderr_task.abort();
    }
}

impl RunningProcess {
    fn spawn(bin: &Path, model: &str) -> anyhow::Result<Self> {
        let tmp_dir =
            tempfile::TempDir::new().context("failed to create temp dir for claude session")?;

        let mut cmd = Command::new(bin);
        cmd.args([
            "-p",
            "--input-format",
            "stream-json",
            "--output-format",
            "stream-json",
            "--verbose",
            "--model",
            model,
            "--system-prompt",
            updraft_protocol::SYSTEM_PROMPT,
            "--tools",
            "",
            "--strict-mcp-config",
            "--disable-slash-commands",
            "--no-session-persistence",
            "--setting-sources",
            "project",
        ]);
        cmd.current_dir(tmp_dir.path())
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        apply_safe_env(&mut cmd);

        let mut child = cmd.spawn().context("failed to spawn claude CLI")?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow!("claude CLI stdin not piped"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow!("claude CLI stdout not piped"))?;
        let mut stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow!("claude CLI stderr not piped"))?;

        let stderr_buf = Arc::new(std::sync::Mutex::new(Vec::<u8>::new()));
        let stderr_buf_clone = Arc::clone(&stderr_buf);

        // Drain stderr continuously so the child never hits SIGPIPE, retaining the last 16 KiB.
        let stderr_task = tokio::spawn(async move {
            let mut chunk = [0u8; 4096];
            loop {
                match stderr.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if let Ok(mut kept) = stderr_buf_clone.lock() {
                            append_stderr_tail(&mut kept, &chunk[..n], MAX_STDERR_BYTES);
                        }
                    }
                }
            }
        });

        Ok(Self {
            model: model.to_string(),
            stdin: Some(stdin),
            stdout_reader: BufReader::new(stdout),
            child,
            stderr_buf,
            stderr_task,
            _tmp_dir: tmp_dir,
        })
    }

    fn clear_stderr(&self) {
        if let Ok(mut kept) = self.stderr_buf.lock() {
            kept.clear();
        }
    }

    fn stderr_snapshot(&self) -> String {
        self.stderr_buf
            .lock()
            .map(|b| String::from_utf8_lossy(&b).trim().to_string())
            .unwrap_or_default()
    }

    async fn kill_and_reap(mut self) {
        self.stdin.take();
        let _ = self.child.start_kill();
        let _ = tokio::time::timeout(EXIT_TIMEOUT, self.child.wait()).await;
        self.stderr_task.abort();
    }

    async fn terminate_and_collect_stderr(
        mut self,
        stop: &CancellationToken,
    ) -> (Option<std::process::ExitStatus>, String) {
        // Close stdin so a well-behaved child can exit cleanly; if it doesn't, kill it.
        self.stdin.take();

        let exit_status = tokio::select! {
            biased;
            _ = stop.cancelled() => {
                let _ = self.child.start_kill();
                let _ = tokio::time::timeout(EXIT_TIMEOUT, self.child.wait()).await;
                self.stderr_task.abort();
                return (None, String::new());
            }
            res = tokio::time::timeout(EXIT_TIMEOUT, self.child.wait()) => match res {
                Ok(Ok(s)) => Some(s),
                Ok(Err(_)) | Err(_) => {
                    let _ = self.child.start_kill();
                    let _ = tokio::time::timeout(EXIT_TIMEOUT, self.child.wait()).await;
                    None
                }
            }
        };

        tokio::select! {
            biased;
            _ = stop.cancelled() => {
                self.stderr_task.abort();
            }
            res = tokio::time::timeout(STDERR_TIMEOUT, &mut self.stderr_task) => {
                if res.is_err() {
                    self.stderr_task.abort();
                }
            }
        }

        let stderr_msg = self.stderr_snapshot();
        (exit_status, stderr_msg)
    }
}

/// Discard remaining stdout lines from an interrupted turn until its `result` event arrives.
/// Returns `true` if `ResultOk` was observed within `timeout` without cancellation (process is
/// clean and reusable), or `false` if the caller should kill and respawn the process.
async fn drain_turn_until_result(
    proc: &mut RunningProcess,
    stop: &CancellationToken,
    timeout: Duration,
) -> bool {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        let next_line = tokio::select! {
            biased;
            _ = stop.cancelled() => return false,
            _ = tokio::time::sleep_until(deadline) => return false,
            res = read_bounded_line(&mut proc.stdout_reader, MAX_STDOUT_LINE_BYTES) => res,
        };
        match next_line {
            Ok(Some(BoundedLine::Overflow)) => {}
            Ok(Some(BoundedLine::Line(raw_line))) => match parse_stream_json_line(&raw_line) {
                StreamLine::ResultOk(_) => return !stop.is_cancelled(),
                StreamLine::ResultError(_) => return false,
                StreamLine::AssistantText(_) | StreamLine::Ignore => {}
            },
            Ok(None) | Err(_) => return false,
        }
    }
}

/// Persistent `claude -p` session reused across all turns of a task.
///
/// The child process is spawned once (either lazily on the first turn or eagerly via
/// [`ClaudeSession::spawn`] / [`TurnRunner::prepare`]) and killed on [`ClaudeSession::close`],
/// cancellation, error, or drop.
pub struct ClaudeSession {
    bin_override: Option<PathBuf>,
    proc: Arc<tokio::sync::Mutex<Option<RunningProcess>>>,
    drain_timeout: Duration,
}

impl Default for ClaudeSession {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeSession {
    /// Create a lazy session that spawns `claude` on prepare or first turn.
    pub fn new() -> Self {
        Self {
            bin_override: None,
            proc: Arc::new(tokio::sync::Mutex::new(None)),
            drain_timeout: DRAIN_TIMEOUT,
        }
    }

    /// Pre-warm a session by spawning `claude` immediately for `model` so CLI start-up
    /// overlaps with screen capture.
    pub fn spawn(model: &str) -> anyhow::Result<Self> {
        let bin = find_claude()
            .ok_or_else(|| anyhow!("claude CLI not found; install Claude Code and sign in"))?;
        let proc = RunningProcess::spawn(&bin, model)?;
        Ok(Self {
            bin_override: None,
            proc: Arc::new(tokio::sync::Mutex::new(Some(proc))),
            drain_timeout: DRAIN_TIMEOUT,
        })
    }

    /// Terminate the underlying `claude` process if it is running.
    pub async fn close(&self) {
        let existing = self.proc.lock().await.take();
        if let Some(proc) = existing {
            proc.kill_and_reap().await;
        }
    }

    /// Best-effort synchronous kill for `Drop` paths; sends SIGKILL immediately and spawns
    /// a background reap if inside a Tokio runtime (or falls back to async shutdown if the
    /// process lock is momentarily held by an unwinding turn task).
    pub fn close_sync(&self) {
        if let Ok(mut guard) = self.proc.try_lock() {
            if let Some(mut p) = guard.take() {
                let _ = p.child.start_kill();
                p.stderr_task.abort();
                if let Ok(handle) = tokio::runtime::Handle::try_current() {
                    handle.spawn(async move {
                        let _ = tokio::time::timeout(EXIT_TIMEOUT, p.child.wait()).await;
                    });
                }
            }
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            let proc = Arc::clone(&self.proc);
            handle.spawn(async move {
                let existing = proc.lock().await.take();
                if let Some(p) = existing {
                    p.kill_and_reap().await;
                }
            });
        }
    }

    #[cfg(test)]
    pub(crate) fn with_binary(path: PathBuf) -> Self {
        Self {
            bin_override: Some(path),
            proc: Arc::new(tokio::sync::Mutex::new(None)),
            drain_timeout: DRAIN_TIMEOUT,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_binary_and_drain_timeout(path: PathBuf, drain_timeout: Duration) -> Self {
        Self {
            bin_override: Some(path),
            proc: Arc::new(tokio::sync::Mutex::new(None)),
            drain_timeout,
        }
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_binary(path: PathBuf, model: &str) -> anyhow::Result<Self> {
        let proc = RunningProcess::spawn(&path, model)?;
        Ok(Self {
            bin_override: Some(path),
            proc: Arc::new(tokio::sync::Mutex::new(Some(proc))),
            drain_timeout: DRAIN_TIMEOUT,
        })
    }

    fn resolve_bin(&self) -> anyhow::Result<PathBuf> {
        match &self.bin_override {
            Some(p) => Ok(p.clone()),
            None => find_claude()
                .ok_or_else(|| anyhow!("claude CLI not found; install Claude Code and sign in")),
        }
    }
}

#[async_trait]
impl TurnRunner for ClaudeSession {
    async fn prepare(&self, model: &str) -> anyhow::Result<()> {
        let mut guard = self.proc.lock().await;
        if let Some(existing) = guard.as_ref() {
            if existing.model == model {
                return Ok(());
            }
        }
        if let Some(old) = guard.take() {
            old.kill_and_reap().await;
        }
        let bin = self.resolve_bin()?;
        *guard = Some(RunningProcess::spawn(&bin, model)?);
        Ok(())
    }

    async fn shutdown(&self) {
        self.close().await;
    }

    fn shutdown_sync(&self) {
        self.close_sync();
    }

    async fn run_turn(
        &self,
        req: TurnRequest,
        lines: UnboundedSender<String>,
        stop: CancellationToken,
        interrupt: CancellationToken,
    ) -> anyhow::Result<()> {
        let mut guard = self.proc.lock().await;

        let mut proc = match guard.take() {
            Some(p) if p.model == req.model => {
                // Clear previous turn's stderr when reusing the persistent process.
                p.clear_stderr();
                p
            }
            Some(old) => {
                old.kill_and_reap().await;
                let bin = self.resolve_bin()?;
                RunningProcess::spawn(&bin, &req.model)?
            }
            None => {
                let bin = self.resolve_bin()?;
                RunningProcess::spawn(&bin, &req.model)?
            }
        };

        let user_msg = build_user_message_json(&req)?;

        let mut stdin_err: Option<std::io::Error> = None;
        if let Some(stdin) = proc.stdin.as_mut() {
            let write_res = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    proc.kill_and_reap().await;
                    return Ok(());
                }
                res = async {
                    stdin.write_all(user_msg.as_bytes()).await?;
                    stdin.write_all(b"\n").await?;
                    stdin.flush().await
                } => res,
            };
            if let Err(e) = write_res {
                stdin_err = Some(e);
            }
        }

        let mut splitter = LineSplitter::new();
        let mut saw_text = false;

        loop {
            let next_line = tokio::select! {
                biased;
                _ = stop.cancelled() => {
                    proc.kill_and_reap().await;
                    return Ok(());
                }
                _ = interrupt.cancelled() => {
                    if stdin_err.is_none()
                        && drain_turn_until_result(&mut proc, &stop, self.drain_timeout).await
                    {
                        *guard = Some(proc);
                    } else {
                        proc.kill_and_reap().await;
                    }
                    return Ok(());
                }
                res = read_bounded_line(&mut proc.stdout_reader, MAX_STDOUT_LINE_BYTES) => res,
            };

            match next_line {
                Ok(Some(BoundedLine::Overflow)) => {
                    saw_text = true; // An oversized event may have contained assistant text.
                    tracing::warn!(
                        "discarded stdout line exceeding {} bytes from claude CLI",
                        MAX_STDOUT_LINE_BYTES
                    );
                }
                Ok(Some(BoundedLine::Line(raw_line))) => match parse_stream_json_line(&raw_line) {
                    StreamLine::AssistantText(blocks) => {
                        for block in blocks {
                            saw_text |= !block.trim().is_empty();
                            for complete_line in splitter.push(&answer_block(&block)) {
                                if lines.send(complete_line).is_err() {
                                    if !stop.is_cancelled()
                                        && stdin_err.is_none()
                                        && drain_turn_until_result(
                                            &mut proc,
                                            &stop,
                                            self.drain_timeout,
                                        )
                                        .await
                                    {
                                        *guard = Some(proc);
                                    } else {
                                        proc.kill_and_reap().await;
                                    }
                                    return Ok(());
                                }
                            }
                            // Flush at each assistant text-block boundary so separate blocks never merge.
                            if let Some(rem) = splitter.finish() {
                                if lines.send(rem).is_err() {
                                    if !stop.is_cancelled()
                                        && stdin_err.is_none()
                                        && drain_turn_until_result(
                                            &mut proc,
                                            &stop,
                                            self.drain_timeout,
                                        )
                                        .await
                                    {
                                        *guard = Some(proc);
                                    } else {
                                        proc.kill_and_reap().await;
                                    }
                                    return Ok(());
                                }
                            }
                        }
                    }
                    StreamLine::ResultOk(result) => {
                        if let Some(rem) = splitter.finish() {
                            let _ = lines.send(rem);
                        }
                        if stop.is_cancelled() {
                            proc.kill_and_reap().await;
                            return Ok(());
                        }
                        if let Some(e) = stdin_err {
                            let (_, stderr_msg) = proc.terminate_and_collect_stderr(&stop).await;
                            if stderr_msg.is_empty() {
                                return Err(anyhow!("failed writing to claude stdin: {e}"));
                            }
                            return Err(anyhow!(
                                "failed writing to claude stdin: {e} (stderr: {stderr_msg})"
                            ));
                        }
                        // The result normally repeats the assistant. Only accept a complete
                        // command-only reply when the turn had no assistant text at all.
                        if let Some(text) = result.filter(|_| !saw_text) {
                            forward_result(&text, &lines, &stop, &interrupt);
                        }
                        // Keep the persistent process alive for the next turn.
                        *guard = Some(proc);
                        return Ok(());
                    }
                    StreamLine::ResultError(err) => {
                        let (_, stderr_msg) = proc.terminate_and_collect_stderr(&stop).await;
                        if stop.is_cancelled() {
                            return Ok(());
                        }
                        if stderr_msg.is_empty() || err.contains(&stderr_msg) {
                            return Err(anyhow!("{err}"));
                        }
                        return Err(anyhow!("{err} (stderr: {stderr_msg})"));
                    }
                    StreamLine::Ignore => {}
                },
                Ok(None) => break,
                Err(e) => {
                    let (_, stderr_msg) = proc.terminate_and_collect_stderr(&stop).await;
                    if stop.is_cancelled() {
                        return Ok(());
                    }
                    if stderr_msg.is_empty() {
                        return Err(anyhow!("failed reading claude stdout: {e}"));
                    }
                    return Err(anyhow!(
                        "failed reading claude stdout: {e} (stderr: {stderr_msg})"
                    ));
                }
            }
        }

        // Stdout hit EOF before a `result` event — the persistent process exited unexpectedly.
        if let Some(rem) = splitter.finish() {
            let _ = lines.send(rem);
        }

        let (exit_status, stderr_msg) = proc.terminate_and_collect_stderr(&stop).await;
        if stop.is_cancelled() {
            return Ok(());
        }

        if let Some(status) = exit_status {
            if !status.success() {
                if stderr_msg.is_empty() {
                    return Err(anyhow!("claude CLI exited with status {status}"));
                }
                return Err(anyhow!(
                    "claude CLI exited with status {status}: {stderr_msg}"
                ));
            }
        }

        if let Some(e) = stdin_err {
            if stderr_msg.is_empty() {
                return Err(anyhow!("failed writing to claude stdin: {e}"));
            }
            return Err(anyhow!(
                "failed writing to claude stdin: {e} (stderr: {stderr_msg})"
            ));
        }

        if stderr_msg.is_empty() {
            Err(anyhow!("claude CLI exited before completing turn"))
        } else {
            Err(anyhow!(
                "claude CLI exited before completing turn (stderr: {stderr_msg})"
            ))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::Frame;
    #[cfg(unix)]
    include!("../../../tests/stream_flow.rs");
    use std::sync::Arc;

    #[test]
    fn line_splitter_handles_chunks_and_crlf() {
        let mut s = LineSplitter::new();
        assert_eq!(s.push("say \"hi"), Vec::<String>::new());
        assert_eq!(
            s.push("\"\r\nclick 10 20\nwait "),
            vec!["say \"hi\"", "click 10 20"]
        );
        assert_eq!(s.push("500"), Vec::<String>::new());
        assert_eq!(s.finish(), Some("wait 500".to_string()));
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn line_splitter_empty_finish_is_none() {
        let mut s = LineSplitter::new();
        assert_eq!(s.push("done \"ok\"\n"), vec!["done \"ok\""]);
        assert_eq!(s.finish(), None);
    }

    #[test]
    fn line_splitter_enforces_buffer_cap() {
        let mut s = LineSplitter::with_limit(10);
        // 12 bytes exceeds limit -> discarded up to newline, next line survives.
        assert_eq!(s.push("0123456789ab\nok\n"), vec!["ok"]);
        assert_eq!(s.push("0123456789ab"), Vec::<String>::new());
        assert_eq!(s.finish(), None);
    }

    #[tokio::test]
    async fn read_bounded_line_discards_overflow_and_continues() {
        let data = b"short\n0123456789abcdef\nafter\n";
        let mut reader = BufReader::new(&data[..]);
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            Some(BoundedLine::Line("short".into()))
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            Some(BoundedLine::Overflow)
        );
        assert_eq!(
            read_bounded_line(&mut reader, 8).await.unwrap(),
            Some(BoundedLine::Line("after".into()))
        );
        assert_eq!(read_bounded_line(&mut reader, 8).await.unwrap(), None);
    }

    #[test]
    fn parse_stream_json_assistant_and_result_events() {
        let sys = r#"{"type":"system","subtype":"init","session_id":"abc"}"#;
        assert_eq!(parse_stream_json_line(sys), StreamLine::Ignore);

        let assistant = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"hmm"},{"type":"text","text":"say \"opening\"\nopen \"Safari\"\n"}]}}"#;
        assert_eq!(
            parse_stream_json_line(assistant),
            StreamLine::AssistantText(vec!["say \"opening\"\nopen \"Safari\"\n".to_string()])
        );

        let ok_res = r#"{"type":"result","subtype":"success","is_error":false,"result":"done"}"#;
        assert_eq!(
            parse_stream_json_line(ok_res),
            StreamLine::ResultOk(Some("done".into()))
        );

        let err_res =
            r#"{"type":"result","subtype":"error","is_error":true,"result":"rate limit exceeded"}"#;
        assert_eq!(
            parse_stream_json_line(err_res),
            StreamLine::ResultError("rate limit exceeded".to_string())
        );

        let err_array = r#"{"type":"result","is_error":true,"errors":["not logged in","expired"]}"#;
        assert_eq!(
            parse_stream_json_line(err_array),
            StreamLine::ResultError("not logged in; expired".to_string())
        );

        assert_eq!(parse_stream_json_line("not json"), StreamLine::Ignore);
    }

    #[test]
    fn parse_auth_status_variants() {
        assert_eq!(
            parse_auth_status_json(r#"{"loggedIn":true,"authMethod":"claude.ai"}"#),
            SignIn::ClaudeAccount
        );
        assert_eq!(
            parse_auth_status_json(r#"{"loggedIn":true,"authMethod":"api_key"}"#),
            SignIn::ApiKey
        );
        assert_eq!(
            parse_auth_status_json(r#"{"loggedIn":true,"authMethod":"ANTHROPIC_API_KEY"}"#),
            SignIn::ApiKey
        );
        assert_eq!(
            parse_auth_status_json(r#"{"loggedIn":false,"authMethod":"none"}"#),
            SignIn::SignedOut
        );
        assert_eq!(parse_auth_status_json("not json"), SignIn::Unknown);
    }

    #[test]
    fn build_user_message_contains_task_history_size_and_image() {
        let req = TurnRequest {
            model: "claude-sonnet-5-5".to_string(),
            task: "Open Safari".to_string(),
            history: vec!["open \"Safari\" -> done".to_string()],
            reminder: Some("Reply only with commands.".to_string()),
            user_update: None,
            frame: Arc::new(Frame {
                image: vec![0xFF, 0xD8, 0xFF, 0xE0],
                media_type: "image/jpeg".to_string(),
                width: 1280,
                height: 800,
                ui: None,
            }),
        };

        let raw = build_user_message_json(&req).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(val["type"], "user");
        assert_eq!(val["message"]["role"], "user");
        let content = val["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);

        let text = content[0]["text"].as_str().unwrap();
        assert!(text.contains("Task: Open Safari"));
        assert!(text.contains("1. open \"Safari\" -> done"));
        assert!(text.contains("Reply only with commands."));
        assert!(text.contains("Screen size: 1280x800 px"));

        assert_eq!(content[1]["type"], "image");
        assert_eq!(content[1]["source"]["type"], "base64");
        assert_eq!(content[1]["source"]["media_type"], "image/jpeg");
        assert_eq!(
            content[1]["source"]["data"],
            base64::engine::general_purpose::STANDARD.encode([0xFF, 0xD8, 0xFF, 0xE0])
        );
    }

    #[test]
    fn build_user_message_with_user_update_formats_revision_text() {
        let req = TurnRequest {
            model: "claude-sonnet-5-5".to_string(),
            task: "Open Safari".to_string(),
            history: vec!["open \"Safari\" -> done".to_string()],
            reminder: None,
            user_update: Some("open Notes instead".to_string()),
            frame: Arc::new(Frame {
                image: vec![0xFF, 0xD8, 0xFF, 0xE0],
                media_type: "image/jpeg".to_string(),
                width: 1280,
                height: 800,
                ui: None,
            }),
        };

        let raw = build_user_message_json(&req).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let text = val["message"]["content"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Task: Open Safari"));
        assert!(text.contains(
            "The user just said: \"open Notes instead\". Revise: continue, change course, or stop, as they want."
        ));
        assert!(text.contains("1. open \"Safari\" -> done"));
        assert!(text.contains("Screen size: 1280x800 px"));
    }

    #[test]
    fn build_user_message_includes_ui_elements_after_updates_and_before_history() {
        let req = TurnRequest {
            model: "claude-sonnet-5-5".to_string(),
            task: "Click Search".to_string(),
            history: vec!["open \"Safari\" -> done".to_string()],
            reminder: None,
            user_update: Some("actually search for Rust".to_string()),
            frame: Arc::new(Frame {
                image: vec![0xFF, 0xD8, 0xFF, 0xE0],
                media_type: "image/jpeg".to_string(),
                width: 1280,
                height: 800,
                ui: Some(
                    "App: Safari - Start Page; focused: AXTextField\n1 AXButton \"Search\""
                        .to_string(),
                ),
            }),
        };

        let raw = build_user_message_json(&req).unwrap();
        let val: serde_json::Value = serde_json::from_str(&raw).unwrap();
        let text = val["message"]["content"][0]["text"].as_str().unwrap();

        let update_pos = text.find("The user just said:").unwrap();
        let ui_pos = text.find("UI elements (use press N):\n").unwrap();
        let history_pos = text.find("Previous steps:").unwrap();
        assert!(
            update_pos < ui_pos,
            "UI elements must come after user update"
        );
        assert!(
            ui_pos < history_pos,
            "UI elements must come before Previous steps"
        );
        assert!(text.contains("1 AXButton \"Search\""));
    }

    #[test]
    fn append_stderr_tail_keeps_last_bytes() {
        let mut buf = Vec::new();
        append_stderr_tail(&mut buf, b"01234567", 8);
        assert_eq!(&buf, b"01234567");
        append_stderr_tail(&mut buf, b"89ab", 8);
        assert_eq!(&buf, b"456789ab");
        append_stderr_tail(&mut buf, b"abcdefghijklmnop", 8);
        assert_eq!(&buf, b"ijklmnop");
    }

    #[cfg(unix)]
    #[test]
    fn find_claude_validates_permissions_and_override() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::TempDir::new().unwrap();
        let bin = dir.path().join("claude");
        std::fs::write(&bin, "#!/bin/sh\n").unwrap();

        // Not executable -> rejected
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert_eq!(find_claude_with(Some(bin.as_os_str()), None, None), None);

        // World-writable -> rejected
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o757)).unwrap();
        assert_eq!(find_claude_with(Some(bin.as_os_str()), None, None), None);

        // Group-writable -> rejected
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o775)).unwrap();
        assert_eq!(find_claude_with(Some(bin.as_os_str()), None, None), None);

        // Safe permissions (0o755) -> accepted
        std::fs::set_permissions(&bin, std::fs::Permissions::from_mode(0o755)).unwrap();
        let expected = std::fs::canonicalize(&bin).unwrap();
        assert_eq!(
            find_claude_with(Some(bin.as_os_str()), None, None),
            Some(expected.clone())
        );

        // Relative override -> rejected
        assert_eq!(
            find_claude_with(Some(OsStr::new("relative/claude")), None, None),
            None
        );

        // Symlink to safe target -> accepted (resolves to canonical target)
        let link = dir.path().join("claude-link");
        std::os::unix::fs::symlink(&bin, &link).unwrap();
        assert_eq!(
            find_claude_with(Some(link.as_os_str()), None, None),
            Some(expected)
        );
    }

    #[cfg(unix)]
    fn write_stub_script(dir: &Path, name: &str, body: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = dir.join(name);
        std::fs::write(&path, body).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        path
    }

    #[cfg(unix)]
    fn sample_turn_request() -> TurnRequest {
        TurnRequest {
            model: "claude-sonnet-5-5".to_string(),
            task: "Click OK".to_string(),
            history: vec![],
            reminder: None,
            user_update: None,
            frame: Arc::new(Frame {
                image: vec![0xFF, 0xD8, 0xFF, 0xE0],
                media_type: "image/jpeg".to_string(),
                width: 1280,
                height: 800,
                ui: None,
            }),
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_stub_verifies_flags_env_cwd_stdin_and_blocks() {
        let dir = tempfile::TempDir::new().unwrap();
        let args_file = dir.path().join("args.txt");
        let env_file = dir.path().join("env.txt");
        let cwd_file = dir.path().join("cwd.txt");
        let stdin_file = dir.path().join("stdin.txt");

        let script = format!(
            r#"#!/bin/sh
pwd > "{cwd}"
env > "{env}"
printf '%s\n' "$@" > "{args}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "{stdin}"
  printf '%s\n' '{{"type":"system","subtype":"init"}}'
  printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"click 10 20"}},{{"type":"text","text":"done \"ok\""}}]}}}}'
  printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
done
"#,
            cwd = cwd_file.display(),
            env = env_file.display(),
            args = args_file.display(),
            stdin = stdin_file.display(),
        );
        let stub = write_stub_script(dir.path(), "claude-stub", &script);

        let runner = ClaudeSession::with_binary(stub);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        runner
            .run_turn(
                sample_turn_request(),
                tx,
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        runner.close().await;

        let mut yielded = Vec::new();
        while let Ok(line) = rx.try_recv() {
            yielded.push(line);
        }
        // Separate assistant text blocks without trailing newlines must NOT merge into one line.
        assert_eq!(yielded, vec!["click 10 20", "done \"ok\""]);

        let args_raw = std::fs::read_to_string(&args_file).unwrap();
        let args: Vec<&str> = args_raw.lines().collect();
        assert!(args.contains(&"-p"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--input-format", "stream-json"]));
        assert!(args
            .windows(2)
            .any(|w| w == ["--output-format", "stream-json"]));
        assert!(args.contains(&"--verbose"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--model", "claude-sonnet-5-5"]));
        assert!(args.windows(2).any(|w| w == ["--tools", ""]));
        assert!(args.contains(&"--strict-mcp-config"));
        assert!(args.contains(&"--disable-slash-commands"));
        assert!(args.contains(&"--no-session-persistence"));
        assert!(args
            .windows(2)
            .any(|w| w == ["--setting-sources", "project"]));

        let child_cwd = std::fs::read_to_string(&cwd_file).unwrap();
        let child_cwd = child_cwd.trim();
        assert!(!child_cwd.is_empty());
        assert_ne!(PathBuf::from(child_cwd), std::env::current_dir().unwrap());

        let child_env = std::fs::read_to_string(&env_file).unwrap();
        assert!(
            !child_env.lines().any(|line| line.starts_with("ANTHROPIC_")),
            "ANTHROPIC_* leaked into child env: {child_env}"
        );

        let stdin_raw = std::fs::read_to_string(&stdin_file).unwrap();
        let stdin_json: serde_json::Value = serde_json::from_str(stdin_raw.trim()).unwrap();
        assert_eq!(stdin_json["type"], "user");
        assert_eq!(stdin_json["message"]["content"][1]["type"], "image");
        assert_eq!(
            stdin_json["message"]["content"][1]["source"]["media_type"],
            "image/jpeg"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_reuses_single_process_across_three_turns() {
        let dir = tempfile::TempDir::new().unwrap();
        let spawns_file = dir.path().join("spawns.txt");
        let pid_file = dir.path().join("child.pid");

        let script = format!(
            r#"#!/bin/sh
echo "1" >> "{spawns}"
echo $$ > "{pid}"
turn=0
while IFS= read -r _line; do
  turn=$((turn + 1))
  printf '%s\n' "{{\"type\":\"assistant\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"say \\\"turn $turn\\\"\"}}]}}}}"
  printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
done
"#,
            spawns = spawns_file.display(),
            pid = pid_file.display(),
        );
        let stub = write_stub_script(dir.path(), "claude-reuse", &script);

        let session = ClaudeSession::spawn_with_binary(stub, "claude-sonnet-5-5").unwrap();

        for expected_turn in 1..=3 {
            let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
            session
                .run_turn(
                    sample_turn_request(),
                    tx,
                    CancellationToken::new(),
                    CancellationToken::new(),
                )
                .await
                .unwrap();

            let mut yielded = Vec::new();
            while let Ok(line) = rx.try_recv() {
                yielded.push(line);
            }
            assert_eq!(yielded, vec![format!("say \"turn {expected_turn}\"")]);
        }

        let spawn_count = std::fs::read_to_string(&spawns_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(spawn_count, 1, "expected exactly 1 spawn across 3 turns");

        session.close().await;

        if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid_str.trim().parse::<libc::pid_t>() {
                // SAFETY: signal 0 only checks process existence without delivering a signal.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                assert!(!alive, "child process {pid} should be killed on close");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_captures_stderr_on_error() {
        let dir = tempfile::TempDir::new().unwrap();
        let script = r#"#!/bin/sh
echo "auth token expired" >&2
printf '%s\n' '{"type":"result","is_error":true,"result":"request failed"}'
exit 1
"#;
        let stub = write_stub_script(dir.path(), "claude-err", script);
        let runner = ClaudeSession::with_binary(stub);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        let err = runner
            .run_turn(
                sample_turn_request(),
                tx,
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap_err()
            .to_string();
        assert!(err.contains("request failed"), "got: {err}");
        assert!(err.contains("auth token expired"), "got: {err}");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_kills_child_on_cancel() {
        let dir = tempfile::TempDir::new().unwrap();
        let pid_file = dir.path().join("child.pid");
        let script = format!(
            r#"#!/bin/sh
echo $$ > "{pid}"
exec sleep 30
"#,
            pid = pid_file.display()
        );
        let stub = write_stub_script(dir.path(), "claude-hang", &script);
        let runner = ClaudeSession::with_binary(stub);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();
        let stop = CancellationToken::new();
        let stop_clone = stop.clone();

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(80)).await;
            stop_clone.cancel();
        });

        let start = std::time::Instant::now();
        let res = runner
            .run_turn(sample_turn_request(), tx, stop, CancellationToken::new())
            .await;
        assert!(res.is_ok());
        assert!(
            start.elapsed() < Duration::from_secs(2),
            "cancellation took too long: {:?}",
            start.elapsed()
        );

        if let Ok(pid_str) = std::fs::read_to_string(&pid_file) {
            if let Ok(pid) = pid_str.trim().parse::<libc::pid_t>() {
                // SAFETY: signal 0 only checks process existence without delivering a signal.
                let alive = unsafe { libc::kill(pid, 0) } == 0;
                assert!(!alive, "child process {pid} should have been killed");
            }
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_drain_timeout_kills_and_respawns_on_next_turn() {
        let dir = tempfile::TempDir::new().unwrap();
        let spawns_file = dir.path().join("spawns.txt");
        let script = format!(
            r#"#!/bin/sh
echo "1" >> "{spawns}"
count=$(wc -l < "{spawns}" | tr -d ' ')
if [ "$count" = "1" ]; then
  IFS= read -r _line
  printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"click 1 2"}}]}}}}'
  exec sleep 30
else
  while IFS= read -r _line; do
    printf '%s\n' '{{"type":"assistant","message":{{"role":"assistant","content":[{{"type":"text","text":"done \"respawned\""}}]}}}}'
    printf '%s\n' '{{"type":"result","is_error":false,"result":"ok"}}'
  done
fi
"#,
            spawns = spawns_file.display(),
        );
        let stub = write_stub_script(dir.path(), "claude-drain-timeout", &script);
        let session =
            ClaudeSession::with_binary_and_drain_timeout(stub, Duration::from_millis(100));

        // Turn 1: wait until the child has emitted its first line and is hanging before `result`,
        // then interrupt -> drain times out after 100 ms and kills the child.
        let (tx1, mut rx1) = tokio::sync::mpsc::unbounded_channel();
        let interrupt = CancellationToken::new();
        let interrupt_clone = interrupt.clone();
        tokio::spawn(async move {
            let _ = rx1.recv().await;
            interrupt_clone.cancel();
        });
        session
            .run_turn(
                sample_turn_request(),
                tx1,
                CancellationToken::new(),
                interrupt,
            )
            .await
            .unwrap();

        // Turn 2: transparently respawns a fresh process.
        let (tx2, mut rx2) = tokio::sync::mpsc::unbounded_channel();
        session
            .run_turn(
                sample_turn_request(),
                tx2,
                CancellationToken::new(),
                CancellationToken::new(),
            )
            .await
            .unwrap();
        session.close().await;

        let mut lines = Vec::new();
        while let Ok(l) = rx2.try_recv() {
            lines.push(l);
        }
        assert_eq!(lines, vec!["done \"respawned\""]);
        let spawn_count = std::fs::read_to_string(&spawns_file)
            .unwrap()
            .lines()
            .count();
        assert_eq!(spawn_count, 2);
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_session_broken_stdin_pipe_is_recorded_as_error() {
        let dir = tempfile::TempDir::new().unwrap();
        // Close stdin immediately without reading, then emit ResultOk so the only error is BrokenPipe.
        let script = r#"#!/bin/sh
exec 0<&-
sleep 0.05
printf '%s\n' '{"type":"result","is_error":false,"result":"ok"}'
"#;
        let stub = write_stub_script(dir.path(), "claude-broken-pipe", script);
        let session = ClaudeSession::with_binary(stub);
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel();

        // Large payload (> 128 KiB) so write_all hits BrokenPipe once child closes stdin.
        let mut req = sample_turn_request();
        req.frame = Arc::new(Frame {
            image: vec![0xAB; 256 * 1024],
            media_type: "image/jpeg".to_string(),
            width: 1280,
            height: 800,
            ui: None,
        });

        let err = session
            .run_turn(req, tx, CancellationToken::new(), CancellationToken::new())
            .await
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("failed writing to claude stdin"),
            "expected stdin write error, got: {err}"
        );
    }
}
