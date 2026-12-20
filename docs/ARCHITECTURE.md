# Seadive architecture

Seadive is a macOS menu bar agent: you type or say a task, Claude looks at the screen and drives the mouse and keyboard to do it. It plans through the user's own signed-in **Claude Code CLI** (`claude -p`), so it uses the Claude subscription and never an API key. Written in Rust; the windows are a Tauri 2 shell with HTML/CSS views.

Original name, icon and look. The layout and flow follow the familiar "menu bar agent" pattern (floating task bar, on-screen agent cursor, guided permission onboarding, settings, history). Never copy another product's name, logo, icons, images, sounds or text.

## Workspace

| Path | Crate | Owns |
|---|---|---|
| `crates/protocol` | `updraft-protocol` | Command language, line parser, risk check, system prompt. Pure: no I/O |
| `crates/brain` | `updraft-brain` | Claude Code CLI driver and the agent loop; the `Screen`, `Executor`, `Gate` traits |
| `crates/os-mac` | `updraft-os` | Screen capture, mouse/keyboard input, permission checks, double-Esc stop key, opening apps |
| `crates/voice` | `updraft-voice` | Microphone recording with a live level, on-device speech-to-text (macOS Speech framework) |
| `app` | `updraft-app` | Tauri app: tray, windows, global shortcuts, settings, history storage (SQLite) |
| `app/ui` | — | Static HTML/CSS/JS views (no bundler). Styles only from `design/theme.css` |
| `design/theme.css` | — | The one theme file (vault rule). Copied into the UI at build time |

Dependency direction: `app` → `brain`, `os-mac`, `voice` → `protocol`. `brain` never depends on `os-mac` or `voice` (it only sees traits). Only `app` knows about Tauri.

## Command language (`updraft-protocol`)

Claude replies with one command per line. Coordinates are **screenshot pixels** of the latest frame.

```
move X Y
click X Y
double X Y
right X Y
drag X1 Y1 X2 Y2
scroll X Y DX DY          # DY > 0 scrolls down
type "text"               # JSON-style escapes allowed inside quotes
key COMBO                 # e.g. return, escape, tab, cmd+l, cmd+shift+t
open "App Name"
wait MS                   # capped at 5000
say "text"                # a short status line for the user
ask "question"            # stop and ask the user; ends the task
done "summary"            # task finished
```

```rust
pub enum Command {
    Move { x: i32, y: i32 }, Click { x: i32, y: i32 }, Double { x: i32, y: i32 }, Right { x: i32, y: i32 },
    Drag { x1: i32, y1: i32, x2: i32, y2: i32 }, Scroll { x: i32, y: i32, dx: i32, dy: i32 },
    Type { text: String }, Key { combo: String }, Open { app: String }, Wait { ms: u64 },
    Say { text: String }, Ask { question: String }, Done { summary: String },
}
pub fn parse_line(line: &str) -> Result<Command, ParseError>;   // blank/comment lines -> Err(ParseError::Empty)
pub enum Risk { Safe, Confirm(String), Blocked(String) }          // String = plain-words reason
pub fn assess(cmd: &Command, recent_said: &str) -> Risk;
pub const SYSTEM_PROMPT: &str;                                    // teaches the language above
```

Risk rules: `type` of text that looks like a password/card number/API key → `Blocked`. `key` combos that quit apps, log out, lock or empty trash (`cmd+q`, `cmd+opt+esc`, `ctrl+cmd+q`, `cmd+shift+delete`, …) → `Confirm`. `click`/`key return` right after a `say` that mentions send, delete, buy, pay, purchase, submit, transfer, post, publish → `Confirm`. `type` containing shell-dangerous text (`rm -rf`, `sudo`, `curl … | sh`) → `Blocked`.

## Brain (`updraft-brain`)

```rust
pub struct Frame { pub image: Vec<u8>, pub media_type: String, pub width: u32, pub height: u32 }  // screenshot pixels
#[async_trait] pub trait Screen: Send + Sync { async fn capture(&self) -> anyhow::Result<Frame>; }
#[async_trait] pub trait Executor: Send + Sync { async fn run(&self, cmd: &Command, frame: &Frame) -> anyhow::Result<()>; }
#[async_trait] pub trait Gate: Send + Sync { async fn confirm(&self, cmd: &Command, reason: &str) -> bool; }

pub struct AgentConfig { pub model: String, pub max_turns: u32 }   // model default "claude-sonnet-5-5", max_turns 25
pub enum StepStatus { About, Done, Skipped(String), Failed(String) }
pub enum AgentEvent {
    Started { task: String }, Thinking { turn: u32 },
    Step { n: u32, cmd: Command, status: StepStatus },   // Pointer actions reserve 60 ms for animation
    Said(String), Revised(String), Asked(String), Finished { summary: String }, Failed { error: String }, Stopped,
}
pub struct Agent;
impl Agent {
    pub fn new(cfg: AgentConfig, screen: Arc<dyn Screen>, exec: Arc<dyn Executor>, gate: Arc<dyn Gate>) -> Self;
    pub async fn run(&self, task: &str, events: UnboundedSender<AgentEvent>, stop: CancellationToken) -> anyhow::Result<String>;
    pub async fn run_with_updates(&self, task: &str, events: UnboundedSender<AgentEvent>, stop: CancellationToken, updates: UnboundedReceiver<String>) -> anyhow::Result<String>;
}
pub mod claude {
    pub enum SignIn { Missing, ClaudeAccount, ApiKey, SignedOut, Unknown }
    pub fn find_claude() -> Option<PathBuf>;
    pub async fn sign_in_status() -> SignIn;      // `claude auth status` JSON: loggedIn, authMethod
    pub struct ClaudeSession;                     // persistent `claude -p` process per task; `new()`, `spawn(model)`, `close()`
}
```

Persistent session per task: one `claude -p` process is pre-warmed before the first screenshot and reused across all turns (killed on task end, stop, or drop). Each turn captures a frame, writes one stream-json user message (task or live revision + short step history + base64 JPEG image block) to stdin, and reads assistant lines until that turn's `result` event → parse each complete line as it streams → `assess` → `Gate` for `Confirm`, skip `Blocked` → emit `About`, wait only for the remaining input gap or cursor animation, execute → next turn. If a live update arrives on `updates`, the currently executing command finishes, remaining commands in the turn are dropped, `AgentEvent::Revised` is emitted, and the next turn starts immediately with a fresh screenshot and `"The user just said: \"<update>\". Revise: continue, change course, or stop, as they want."`. Ends on `done`, `ask`, stop token, max turns, or a CLI error.

Claude CLI invocation (locked down, plan billing):
`claude -p --input-format stream-json --output-format stream-json --verbose --model <model> --system-prompt <SYSTEM_PROMPT> --tools "" --strict-mcp-config --disable-slash-commands --no-session-persistence --setting-sources project`
- run in a fresh empty temp directory
- environment cleared to an allow list (PATH, HOME, USER, LOGNAME, SHELL, TERM, LANG, TMPDIR, proxies, CLAUDE_CONFIG_DIR); **never** pass `ANTHROPIC_*` variables, so the CLI bills the plan
- find `claude` in `~/.local/bin`, `~/.claude/local`, `/opt/homebrew/bin`, `/usr/local/bin`, then PATH; it must be owned by the user or root and not world-writable

## OS layer (`updraft-os`, macOS only)

- `MacScreen: Screen` — main display capture, downscaled so the long edge is ≤ 1280 px, JPEG quality 70 (`image/jpeg`). Remembers the scale.
- `MacExecutor: Executor` — maps screenshot pixels to screen points with the frame's scale; posts CGEvents for move/click/double/right/drag/scroll, unicode typing, key combos; `open` via `open -a`.
- `permissions`: `screen_recording() -> bool`, `request_screen_recording()`, `accessibility() -> bool`, `request_accessibility()` (shows the system prompt), `input_monitoring() -> bool`, `open_settings(Pane)` with `Pane::{ScreenRecording, Accessibility, InputMonitoring, Microphone, SpeechRecognition}`.
- `stopkey::watch(triggers: StopTriggers, on_stop: impl Fn(StopReason) + Send + 'static) -> anyhow::Result<StopKeyGuard>` (error names the missing Input Monitoring permission); `permissions::request_input_monitoring()` — Esc pressed twice within 600 ms (`StopReason::DoubleEsc`), from any app (CGEventTap listen-only). Tasks also enable real mouse movement (`StopReason::MouseMove`, >120 pt within 300 ms) while armed around executor calls (plus a ~500 ms tail) via `StopKeyGuard::mouse_arm()`.

## Voice (`updraft-voice`)

- `Recorder::start() -> Result<Recorder>`; `level() -> f32` (0..1, for the waveform, updated ~30 Hz); `stop() -> Result<Recording>` (16 kHz mono PCM).
- `transcribe(&Recording) -> Result<String>` with the macOS Speech framework, on-device only (`requiresOnDeviceRecognition = true`). No audio leaves the Mac.
- `LiveEvent::{Partial(String), Final(String), Level(f32), Error(String)}` and `LiveListener` (`Send + Sync`): `LiveListener::start(on_event)`, `stop(&self)` (idempotent, also on `Drop`), `is_running(&self) -> bool`. Streams 16 kHz mono PCM buffers into `SFSpeechAudioBufferRecognitionRequest` on-device (`requiresOnDeviceRecognition = true`, `shouldReportPartialResults = true`, `Dictation`, `addsPunctuation = true`), endpoints utterances on recognizer `isFinal` or ~800 ms of silence after speech, rolls over requests continuously (and before Apple's ~1 min limit), and emits `Level` ~20 Hz.
- `mic_permission()`, `speech_permission()`, `request_mic()`, `request_speech()` → `Perm::{Granted, Denied, NotDetermined}`.

## App (`updraft-app`)

Every task acts (there is no preview mode). Sonnet 5.5 is the default for planned tasks. Direct actions do not start a planner.

Before starting the planner, the app uses `app/src/intent.rs` to preserve an explicitly requested browser and `app/src/quick.rs` to parse the entire remaining instruction. A search that needs private context, another action or an unknown destination falls back to the planner. A recognized single app launch, HTTPS destination or search that passes the protocol risk check goes straight to macOS Launch Services. History records one step under Direct. Success means macOS accepted the launch. Seadive does not inspect the resulting page. Other tasks follow the normal agent loop.

The planner receives the screenshot while a background worker saves its thumbnail. A turn is limited to eight commands. After launching an app or link, the agent captures a new frame before sending input. Explicit waits count toward settling. A change of focus or a live revision can invalidate a predicted sequence.

Voice recognition waits for a final transcript on navigation and searches. The default quiet period is 800 ms. A complete multiword search can shorten it to 500 ms, or 320 ms for an exact local alias. Changing the partial invalidates the previous hint.

Windows (all from `app/ui/*.html`, styles only from the theme):
1. **Tray** (menu bar icon): New task (⌥Space), History, Settings, Quit. Icon changes while a task runs.
2. **Task bar** (floating island): borderless, transparent, always on top, top centre of the work area below the menu bar. Text field "What should Seadive do?", mic button, Run. When idle with a result it expands to show it. While listening it shows a waveform and the live words.
   - **Compact pill while a task runs** (and while confirming): the window shrinks to `--island-compact-width` × `--island-compact-height` (+ the island pads; Rust `TASKBAR_COMPACT_WIDTH` 316, `TASKBAR_COMPACT_HEIGHT` 56) anchored at the top-RIGHT of the work area, inset by `--island-gap`. It shows a status dot (pulses; red while listening), one ellipsised line (latest step, "Revising: …", or the live words) and Stop. It does not take focus. A confirm prompt grows it downward to show the command with Allow / Stop. When the task ends the island returns to the top centre with a short enter animation (`--island-enter-scale`).
   - Every Seadive window gets `NSWindowSharingNone` (`state::exclude_window_from_capture`, dispatched to the main thread) at setup and again on each page load (covers windows created later), so none appear in the screenshots sent to Claude.
   - Critical warnings (stop-key watcher failure, blind capture, permission) show on the pill line in the warning colour for a few seconds instead of being hidden.
3. **Agent cursor overlay**: full-screen, transparent, click-through window. Before each pointer step it glides a soft glowing cursor to the target and plays a ripple on click. Hidden when idle.
4. **Confirm sheet**: when `Gate::confirm` is asked, the pill expands with the reason and Allow / Stop buttons (Esc = Stop).
5. **Onboarding** opens on first launch and from Settings. Permissions & Setup checks Mac permissions while visible. CLI sign-in is checked separately at entry, on focus and on request. The floating helper offers only the running app bundle as a native file drag. Users authorize access in macOS.
6. **Settings**: model (Haiku 5.5, Sonnet 5.5 default, Opus 5.5), shortcut, confirm-risky toggle (on), launch at login, appearance (system/dark/light), re-run onboarding. A stored `default_mode` from older versions is ignored and dropped on the next save; an explicit model choice is kept.
7. **History**: list of past tasks (time, model, task text, result), detail view with model name, each step, status and a small thumbnail of the frame. Stored in SQLite at `~/Library/Application Support/Updraft/history.sqlite`; thumbnails as JPEG files next to it. New rows store mode `act`; old `preview` rows still load.

Stop rules: Act rules always (`StopTriggers::act()`): double Esc from any app, or moving the real mouse while the executor is armed. Every stop path (Stop button, island Esc, confirm Stop, double Esc, mouse move) also ends live listening, so later speech does not start another task.

Voice (continuous listening, `voice_controller.rs` + pure `live_session.rs`):
- Tap ⌥Space or the mic button → `LiveListener` starts and the island shows live words. Tap again, Esc in the island, or any task stop → listening ends. Holding ⌥Space past 300 ms with nothing running stays as a push-to-talk fallback. Tap vs hold is decided by the measured key-down to key-up time, and each press has an id so a stale hold timer never acts. One `VoiceMachine` guards both modes (no double start); a cancelled start keeps it busy until the mic is fully torn down.
- Navigation and search wait for the final transcript so a pause before the query does not launch a separate task. Other requests can start after a partial with at least three words stays unchanged for 600 ms.
- While the task runs, later speech goes to `Agent::run_with_updates` through the task's updates channel: if the utterance that started the task keeps growing, `"Full request so far: <text>"` is sent when it settles (600 ms) and on its `Final` (only if changed); each new utterance's `Final` is sent as-is. Identical revisions are never sent twice within one task (the dedupe resets when a task starts or ends).
- Nothing is dropped: if a revision cannot be delivered (`send_update` returns `false` because the task's loop has ended), the words are started as a new task, waiting up to ~3 s for the old task to clear. If the utterance that started a task changes after that task finished, a follow-up task starts with `"Earlier request (already done): <done text>. The user's full request is: <Final>. Do only what has not been done yet; if nothing remains, reply done."`; an unchanged repeat is ignored.
- A `Final` with no task running starts a new task. Listening stops by itself after 30 s with no speech and no running task.
- Events to the task bar: `voice` (`starting`/`listening`/`recording`/`transcribing`/`idle`/`error`), `voice-level`, `voice-partial` `{ text, final }`, `voice-transcript`.

Settings file: `~/Library/Application Support/Updraft/settings.json`. Bundle id `dev.updraft.app`.

Serialization: `AgentEvent` and `StepStatus` use `#[serde(tag = "type", content = "data", rename_all = "snake_case")]`, so the UI receives `{ "type": "step", "data": { "n": 1, "cmd": {...}, "status": { "type": "about" } } }`.

### Direct task context and speech

The app resolves explicit follow-ups against an in-process TaskMemory before dispatch. It checks the generated link and the original request through the normal safety policy. Only successful direct browser handoffs update memory. The app keeps the most recent eligible URL for up to 12 hosts and a separately timed GitHub owner for 15 minutes. Memory never supplies prompt text to the planner.

For English push-to-talk, the voice crate looks beside the executable for the optional macOS 26 seadive-speech helper. It streams 16 kHz mono PCM to Apple SpeechAnalyzer and waits up to three seconds before falling back to the existing on-device recognizer. Live recognition keeps its streaming path. Both feed the same voice-only correction layer.
