use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use tauri::{AppHandle, Emitter, LogicalPosition, LogicalSize, Manager};
use tokio::sync::{mpsc, oneshot, Mutex as AsyncMutex};
use tokio_util::sync::CancellationToken;

use crate::agent_runner;
use crate::history::HistoryStore;
use crate::settings::{self, Settings};
use crate::voice_controller::VoiceController;

pub const TRAY_ID: &str = "main";
// Must equal CSS tokens in design/theme.css:
//   TASKBAR_WIDTH          = --island-width (560) + 2 * --island-pad-x (8) = 576
//   TASKBAR_HEIGHT_COMPACT = --island-pad-top (2) + --island-idle-height (64) + --island-pad-bottom (10) = 76
//   TASKBAR_HEIGHT_MAX     = --island-pad-top (2) + --island-max-height (360) + --island-pad-bottom (10) = 372
//   TASKBAR_COMPACT_WIDTH  = --island-compact-width (300) + 2 * --island-pad-x (8) = 316
//   TASKBAR_COMPACT_HEIGHT = --island-pad-top (2) + --island-compact-height (44) + --island-pad-bottom (10) = 56
//   TASKBAR_TOP_GAP        = --island-gap (10)
pub const TASKBAR_WIDTH: f64 = 576.0;
pub const TASKBAR_HEIGHT_COMPACT: f64 = 76.0;
pub const TASKBAR_HEIGHT_EXPANDED: f64 = 372.0;
pub const TASKBAR_HEIGHT_MAX: f64 = 372.0;
pub const TASKBAR_COMPACT_WIDTH: f64 = 316.0;
pub const TASKBAR_COMPACT_HEIGHT: f64 = 56.0;
pub const TASKBAR_TOP_GAP: f64 = 10.0;
pub const TASKBAR_BOTTOM_CLEARANCE: f64 = 12.0;

const TRAY_IDLE_PNG: &[u8] = include_bytes!("../icons/tray.png");
const TRAY_ACTIVE_PNG: &[u8] = include_bytes!("../icons/tray-active.png");

#[derive(Debug, Clone, Serialize)]
pub struct VisibilityPayload {
    pub visible: bool,
}

pub struct AppState {
    pub memory: Mutex<crate::memory::TaskMemory>,
    pub vocabulary: crate::dictation::Vocabulary,
    pub settings: Mutex<Settings>,
    pub settings_save_lock: Arc<AsyncMutex<()>>,
    pub settings_path: PathBuf,
    pub history: HistoryStore,
    pub active_stop: Mutex<Option<CancellationToken>>,
    pub active_updates: Mutex<Option<mpsc::UnboundedSender<String>>>,
    pub pending_confirm: Mutex<Option<oneshot::Sender<bool>>>,
    pub voice: Arc<VoiceController>,
    pub taskbar_height: Mutex<f64>,
    pub taskbar_compact: AtomicBool,
    pub taskbar_repositioning: AtomicBool,
    pub taskbar_move_retry_blocked: AtomicBool,
}

impl AppState {
    pub fn init() -> anyhow::Result<Self> {
        let data_dir = settings::app_data_dir();
        let settings_path = settings::settings_path();
        let loaded = settings::load_from(&settings_path);
        let history = HistoryStore::open(&data_dir)?;

        Ok(Self {
            memory: Mutex::default(),
            vocabulary: crate::dictation::Vocabulary::load(&data_dir),
            settings: Mutex::new(loaded),
            settings_save_lock: Arc::new(AsyncMutex::new(())),
            settings_path,
            history,
            active_stop: Mutex::new(None),
            active_updates: Mutex::new(None),
            pending_confirm: Mutex::new(None),
            voice: Arc::new(VoiceController::new()),
            taskbar_height: Mutex::new(TASKBAR_HEIGHT_COMPACT),
            taskbar_compact: AtomicBool::new(false),
            taskbar_repositioning: AtomicBool::new(false),
            taskbar_move_retry_blocked: AtomicBool::new(false),
        })
    }

    pub fn current_settings(&self) -> Settings {
        self.settings
            .lock()
            .expect("settings lock poisoned")
            .clone()
    }

    pub fn is_task_running(&self) -> bool {
        self.active_stop
            .lock()
            .expect("active_stop lock poisoned")
            .is_some()
    }

    pub fn has_pending_confirm(&self) -> bool {
        self.pending_confirm
            .lock()
            .expect("confirm lock poisoned")
            .is_some()
    }

    pub fn is_taskbar_compact(&self) -> bool {
        self.taskbar_compact.load(Ordering::SeqCst)
    }

    pub fn set_taskbar_compact(&self, compact: bool) {
        self.taskbar_compact.store(compact, Ordering::SeqCst);
    }

    pub fn current_taskbar_height(&self) -> f64 {
        *self
            .taskbar_height
            .lock()
            .expect("taskbar_height lock poisoned")
    }

    pub fn set_taskbar_height(&self, height: f64) {
        *self
            .taskbar_height
            .lock()
            .expect("taskbar_height lock poisoned") = height;
    }
}

/// Excludes a macOS `NSWindow` from screen captures (`NSWindowSharingNone = 0`) so Seadive's
/// own windows never appear in screenshots sent to Claude. AppKit must be touched on the main
/// thread, so the call is dispatched there.
#[cfg(target_os = "macos")]
pub fn exclude_window_from_capture(win: &tauri::Window) {
    let target = win.clone();
    let res = win.run_on_main_thread(move || {
        use objc2::msg_send;
        use objc2::runtime::AnyObject;

        const NS_WINDOW_SHARING_NONE: usize = 0;

        if let Ok(ptr) = target.ns_window() {
            if !ptr.is_null() {
                // SAFETY: on the main thread; Tauri's `ns_window()` returns a valid
                // `NSWindow *`. `setSharingType:` takes `NSWindowSharingType` (`NSUInteger`).
                unsafe {
                    let ns_win = ptr as *mut AnyObject;
                    let _: () = msg_send![ns_win, setSharingType: NS_WINDOW_SHARING_NONE];
                }
            }
        }
    });
    if let Err(err) = res {
        tracing::warn!(window = %win.label(), error = %err, "failed to exclude window from capture");
    }
}

#[cfg(not(target_os = "macos"))]
pub fn exclude_window_from_capture(_win: &tauri::Window) {}

/// Applies capture exclusion to every Seadive window that exists now.
pub fn exclude_all_windows_from_capture(app: &AppHandle) {
    for win in app.webview_windows().values() {
        exclude_window_from_capture(&win.as_ref().window());
    }
}

/// Returns `(x, y, width, height)` in logical screen points for the primary display.
pub fn main_display_logical_bounds(app: &AppHandle) -> (f64, f64, f64, f64) {
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor();
        let pos = monitor.position();
        let size = monitor.size();
        return (
            pos.x as f64 / scale,
            pos.y as f64 / scale,
            size.width as f64 / scale,
            size.height as f64 / scale,
        );
    }
    (0.0, 0.0, 1440.0, 900.0)
}

/// Returns `(x, y, width, height)` in logical screen points for the primary display's
/// visible work area (`Monitor::work_area()`, backed by `NSScreen.visibleFrame` on macOS).
/// Excludes the menu bar / camera notch at the top and the macOS Dock on any edge.
pub fn main_display_work_area(app: &AppHandle) -> (f64, f64, f64, f64) {
    if let Ok(Some(monitor)) = app.primary_monitor() {
        let scale = monitor.scale_factor();
        let wa = monitor.work_area();
        return (
            wa.position.x as f64 / scale,
            wa.position.y as f64 / scale,
            wa.size.width as f64 / scale,
            wa.size.height as f64 / scale,
        );
    }
    (0.0, 28.0, 1440.0, 800.0)
}

/// RAII guard marking a programmatic taskbar move/resize so self-emitted `Moved` events are ignored.
struct RepositionGuard<'a>(&'a AtomicBool);

impl<'a> RepositionGuard<'a> {
    fn acquire(flag: &'a AtomicBool) -> Self {
        flag.store(true, Ordering::SeqCst);
        Self(flag)
    }
}

impl Drop for RepositionGuard<'_> {
    fn drop(&mut self) {
        self.0.store(false, Ordering::SeqCst);
    }
}

/// Computes `(x, y, width, height)` in logical screen points for the top-centre floating island
/// within `work_area`. Anchors the top edge to `work_area.y + TASKBAR_TOP_GAP` (directly below the
/// menu bar / notch with the gap token) and clamps dimensions so the window never overlaps the Dock.
pub fn compute_taskbar_frame(
    work_area: (f64, f64, f64, f64),
    requested_height: f64,
) -> (f64, f64, f64, f64) {
    let (wx, wy, ww, wh) = work_area;
    let width = TASKBAR_WIDTH.min(ww.max(1.0));
    let max_h = (wh - TASKBAR_TOP_GAP - TASKBAR_BOTTOM_CLEARANCE)
        .clamp(TASKBAR_HEIGHT_COMPACT, TASKBAR_HEIGHT_MAX);
    let height = requested_height.clamp(TASKBAR_HEIGHT_COMPACT, max_h);
    let x = wx + (ww - width) / 2.0;
    let y = wy + TASKBAR_TOP_GAP;
    (x, y, width, height)
}

/// Computes `(x, y, width, height)` in logical screen points for the compact pill shown while a
/// task is running (or confirming), anchored at the top-RIGHT of `work_area` below the menu bar
/// and inset from the top and right edges by `TASKBAR_TOP_GAP`.
pub fn compute_compact_taskbar_frame(
    work_area: (f64, f64, f64, f64),
    requested_height: f64,
) -> (f64, f64, f64, f64) {
    let (wx, wy, ww, wh) = work_area;
    let width = TASKBAR_COMPACT_WIDTH.min(ww.max(1.0));
    let max_h = (wh - TASKBAR_TOP_GAP - TASKBAR_BOTTOM_CLEARANCE)
        .clamp(TASKBAR_COMPACT_HEIGHT, TASKBAR_HEIGHT_MAX);
    let height = requested_height.clamp(TASKBAR_COMPACT_HEIGHT, max_h);
    let x = (wx + ww - width - TASKBAR_TOP_GAP).max(wx);
    let y = wy + TASKBAR_TOP_GAP;
    (x, y, width, height)
}

/// Sizes and positions the floating island task bar with an explicit height and compact flag.
pub fn position_taskbar_frame(app: &AppHandle, requested_height: f64, compact: bool) {
    let Some(win) = app.get_webview_window("taskbar") else {
        return;
    };
    let work_area = main_display_work_area(app);
    let (x, y, width, height) = if compact {
        compute_compact_taskbar_frame(work_area, requested_height)
    } else {
        compute_taskbar_frame(work_area, requested_height)
    };

    let st = app.try_state::<AppState>();
    let _guard = st.as_ref().map(|s| {
        s.set_taskbar_compact(compact);
        s.set_taskbar_height(height);
        s.taskbar_move_retry_blocked.store(false, Ordering::SeqCst);
        RepositionGuard::acquire(&s.taskbar_repositioning)
    });

    let _ = win.set_position(LogicalPosition::new(x, y));
    let _ = win.set_size(LogicalSize::new(width, height));
}

/// Sizes and positions the floating island task bar at the top centre of the primary display.
pub fn position_taskbar(app: &AppHandle, expanded: bool) {
    let target_height = if expanded {
        TASKBAR_HEIGHT_EXPANDED
    } else {
        TASKBAR_HEIGHT_COMPACT
    };
    position_taskbar_frame(app, target_height, false);
}

fn taskbar_frame_differs(
    win: &tauri::WebviewWindow,
    target_x: f64,
    target_y: f64,
    target_w: f64,
    target_h: f64,
) -> (bool, bool) {
    let scale = win.scale_factor().unwrap_or(1.0);
    let needs_pos = match win.outer_position() {
        Ok(pos) => {
            let cur_x = pos.x as f64 / scale;
            let cur_y = pos.y as f64 / scale;
            (cur_x - target_x).abs() > 2.0 || (cur_y - target_y).abs() > 2.0
        }
        Err(_) => true,
    };
    let needs_size = match win.outer_size() {
        Ok(sz) => {
            let cur_w = sz.width as f64 / scale;
            let cur_h = sz.height as f64 / scale;
            (cur_w - target_w).abs() > 2.0 || (cur_h - target_h).abs() > 2.0
        }
        Err(_) => true,
    };
    (needs_pos, needs_size)
}

/// Re-anchors the task bar to the top centre of the primary display's work area on scale/move
/// changes. Ignores self-initiated moves via `taskbar_repositioning` and stops retrying if the
/// window position does not converge after one attempt.
pub fn reposition_taskbar_if_needed(app: &AppHandle, is_scale_change: bool) {
    let Some(win) = app.get_webview_window("taskbar") else {
        return;
    };
    let st = app.try_state::<AppState>();
    if let Some(ref s) = st {
        if s.taskbar_repositioning.load(Ordering::SeqCst) {
            return;
        }
        if is_scale_change {
            s.taskbar_move_retry_blocked.store(false, Ordering::SeqCst);
        } else if s.taskbar_move_retry_blocked.load(Ordering::SeqCst) {
            return;
        }
    }

    let work_area = main_display_work_area(app);
    let (requested_height, compact) = st
        .as_ref()
        .map(|s| (s.current_taskbar_height(), s.is_taskbar_compact()))
        .unwrap_or((TASKBAR_HEIGHT_COMPACT, false));
    let (target_x, target_y, target_w, target_h) = if compact {
        compute_compact_taskbar_frame(work_area, requested_height)
    } else {
        compute_taskbar_frame(work_area, requested_height)
    };

    let (needs_pos, needs_size) = taskbar_frame_differs(&win, target_x, target_y, target_w, target_h);
    if !needs_pos && !needs_size {
        if let Some(ref s) = st {
            s.taskbar_move_retry_blocked.store(false, Ordering::SeqCst);
        }
        return;
    }

    let _guard = st
        .as_ref()
        .map(|s| RepositionGuard::acquire(&s.taskbar_repositioning));

    if needs_pos {
        let _ = win.set_position(LogicalPosition::new(target_x, target_y));
    }
    if needs_size {
        let _ = win.set_size(LogicalSize::new(target_w, target_h));
    }

    // If the OS refused/clamped the position and it did not converge, stop retrying on `Moved`.
    let (still_needs_pos, still_needs_size) =
        taskbar_frame_differs(&win, target_x, target_y, target_w, target_h);
    if let Some(ref s) = st {
        s.taskbar_move_retry_blocked
            .store(still_needs_pos || still_needs_size, Ordering::SeqCst);
    }
}

/// Sizes the full-screen transparent overlay to the primary display and makes it click-through.
pub fn configure_overlay(app: &AppHandle) -> (f64, f64) {
    let (mx, my, mw, mh) = main_display_logical_bounds(app);
    if let Some(win) = app.get_webview_window("overlay") {
        let _ = win.set_position(LogicalPosition::new(mx, my));
        let _ = win.set_size(LogicalSize::new(mw, mh));
        let _ = win.set_ignore_cursor_events(true);
        let _ = win.set_visible_on_all_workspaces(true);
    }
    (mw, mh)
}

/// Shows the overlay only when currently hidden, re-applies click-through after show, never focuses it.
pub fn show_overlay(app: &AppHandle) {
    let Some(win) = app.get_webview_window("overlay") else {
        return;
    };
    if !win.is_visible().unwrap_or(false) {
        let _ = win.show();
        let _ = win.set_ignore_cursor_events(true);
        let _ = app.emit_to("overlay", "visibility", VisibilityPayload { visible: true });
    } else {
        let _ = win.set_ignore_cursor_events(true);
    }
}

pub fn hide_overlay(app: &AppHandle) {
    let Some(win) = app.get_webview_window("overlay") else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        let _ = win.hide();
        let _ = app.emit_to("overlay", "visibility", VisibilityPayload { visible: false });
    }
}

/// Shows and focuses a standard window (`onboarding`, `settings`, `history`), emitting `visibility`.
pub fn show_window(app: &AppHandle, label: &str) {
    if label == "taskbar" {
        let st = app.state::<AppState>();
        let expanded = st.is_task_running() || st.has_pending_confirm();
        show_taskbar(app, expanded);
        return;
    }
    if label == "overlay" {
        show_overlay(app);
        return;
    }
    if let Some(win) = app.get_webview_window(label) {
        let _ = win.show();
        let _ = win.set_focus();
        let _ = app.emit_to(label, "visibility", VisibilityPayload { visible: true });
    }
}

/// Hides a window and emits `visibility: { visible: false }`.
/// If hiding `taskbar` while a confirmation is pending, resolves it as Stop and cancels the active task.
pub fn hide_window(app: &AppHandle, label: &str) {
    if label == "taskbar" {
        hide_taskbar(app);
        return;
    }
    if label == "overlay" {
        hide_overlay(app);
        return;
    }
    if let Some(win) = app.get_webview_window(label) {
        let _ = win.hide();
        let _ = app.emit_to(label, "visibility", VisibilityPayload { visible: false });
    }
}

/// Shows or hides the task bar window. Expands if a task is running or a confirm is pending.
pub fn toggle_taskbar(app: &AppHandle) {
    let Some(win) = app.get_webview_window("taskbar") else {
        return;
    };
    if win.is_visible().unwrap_or(false) {
        hide_taskbar(app);
    } else {
        let st = app.state::<AppState>();
        let expanded = st.is_task_running() || st.has_pending_confirm();
        show_taskbar(app, expanded);
    }
}

pub fn show_taskbar(app: &AppHandle, expanded: bool) {
    let (target_height, compact) = match app.try_state::<AppState>() {
        Some(st) if st.is_task_running() || st.has_pending_confirm() => {
            let h = if expanded {
                st.current_taskbar_height().max(TASKBAR_COMPACT_HEIGHT)
            } else {
                TASKBAR_COMPACT_HEIGHT
            };
            (h, true)
        }
        Some(st) if expanded => (st.current_taskbar_height(), false),
        _ => (TASKBAR_HEIGHT_COMPACT, false),
    };
    position_taskbar_frame(app, target_height, compact);
    if let Some(win) = app.get_webview_window("taskbar") {
        let _ = win.set_visible_on_all_workspaces(true);
        let _ = win.show();
        if !compact {
            let _ = win.set_focus();
        }
        let _ = app.emit_to("taskbar", "visibility", VisibilityPayload { visible: true });
    }
}

/// Hides the task bar. If a confirmation is pending, resolves it as Stop (false) and cancels the active task.
pub fn hide_taskbar(app: &AppHandle) {
    let st = app.state::<AppState>();
    if st.has_pending_confirm() {
        agent_runner::stop_task(app);
    }
    if let Some(win) = app.get_webview_window("taskbar") {
        let _ = win.hide();
        let _ = app.emit_to("taskbar", "visibility", VisibilityPayload { visible: false });
    }
}

pub fn set_tray_active(app: &AppHandle, active: bool) {
    let Some(tray) = app.tray_by_id(TRAY_ID) else {
        return;
    };
    let bytes = if active {
        TRAY_ACTIVE_PNG
    } else {
        TRAY_IDLE_PNG
    };
    if let Ok(icon) = tauri::image::Image::from_bytes(bytes) {
        let _ = tray.set_icon_templated(Some(icon));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn centers_below_notch_and_keeps_top_fixed_when_expanding() {
        // Notched MacBook Pro 14": menu bar/notch 38pt, bottom Dock 70pt.
        let wa = (0.0, 38.0, 1512.0, 874.0);
        let compact = compute_taskbar_frame(wa, TASKBAR_HEIGHT_COMPACT);
        let expanded = compute_taskbar_frame(wa, TASKBAR_HEIGHT_EXPANDED);

        assert_eq!(
            compact,
            (468.0, 38.0 + TASKBAR_TOP_GAP, TASKBAR_WIDTH, TASKBAR_HEIGHT_COMPACT)
        );
        assert_eq!(
            expanded,
            (468.0, 38.0 + TASKBAR_TOP_GAP, TASKBAR_WIDTH, TASKBAR_HEIGHT_EXPANDED)
        );
        assert_eq!(compact.1, expanded.1);
        assert!(expanded.1 + expanded.3 < wa.1 + wa.3);
    }

    #[test]
    fn avoids_left_and_right_dock() {
        let left_dock = (72.0, 25.0, 1368.0, 875.0);
        let (lx, ly, lw, _) = compute_taskbar_frame(left_dock, TASKBAR_HEIGHT_COMPACT);
        assert!(lx >= left_dock.0);
        assert_eq!(ly, 25.0 + TASKBAR_TOP_GAP);
        assert_eq!(lx, 72.0 + (1368.0 - lw) / 2.0);

        let right_dock = (0.0, 25.0, 1368.0, 875.0);
        let (rx, ry, rw, _) = compute_taskbar_frame(right_dock, TASKBAR_HEIGHT_COMPACT);
        assert!(rx + rw <= right_dock.0 + right_dock.2);
        assert_eq!(ry, 25.0 + TASKBAR_TOP_GAP);
    }

    #[test]
    fn clamps_height_and_width_on_small_work_area() {
        let small = (0.0, 25.0, 500.0, 260.0);
        let (x, y, w, h) = compute_taskbar_frame(small, TASKBAR_HEIGHT_EXPANDED);
        assert_eq!(x, 0.0);
        assert_eq!(y, 25.0 + TASKBAR_TOP_GAP);
        assert_eq!(w, 500.0);
        assert_eq!(h, 260.0 - TASKBAR_TOP_GAP - TASKBAR_BOTTOM_CLEARANCE);
    }

    #[test]
    fn compact_frame_anchors_top_right_inside_work_area() {
        // Notched MacBook Pro 14": menu bar/notch 38pt, bottom Dock 70pt.
        let wa = (0.0, 38.0, 1512.0, 874.0);
        let (x, y, w, h) = compute_compact_taskbar_frame(wa, TASKBAR_COMPACT_HEIGHT);

        assert_eq!(w, TASKBAR_COMPACT_WIDTH);
        assert_eq!(h, TASKBAR_COMPACT_HEIGHT);
        assert_eq!(x, 1512.0 - TASKBAR_COMPACT_WIDTH - TASKBAR_TOP_GAP);
        assert_eq!(y, 38.0 + TASKBAR_TOP_GAP);
        assert!(x >= wa.0);
        assert!(x + w <= wa.0 + wa.2 - TASKBAR_TOP_GAP + f64::EPSILON);
        assert!(y + h <= wa.1 + wa.3);

        // Confirm expansion keeps top-right anchor and grows downward only.
        let (cx, cy, cw, ch) = compute_compact_taskbar_frame(wa, 220.0);
        assert_eq!((cx, cy, cw), (x, y, w));
        assert_eq!(ch, 220.0);
    }

    #[test]
    fn compact_frame_respects_docks_and_small_screens() {
        let right_dock = (0.0, 25.0, 1368.0, 875.0);
        let (rx, ry, rw, _) = compute_compact_taskbar_frame(right_dock, TASKBAR_COMPACT_HEIGHT);
        assert_eq!(rx + rw, right_dock.0 + right_dock.2 - TASKBAR_TOP_GAP);
        assert_eq!(ry, 25.0 + TASKBAR_TOP_GAP);

        let left_dock = (72.0, 25.0, 1368.0, 875.0);
        let (lx, ly, lw, _) = compute_compact_taskbar_frame(left_dock, TASKBAR_COMPACT_HEIGHT);
        assert_eq!(lx + lw, left_dock.0 + left_dock.2 - TASKBAR_TOP_GAP);
        assert_eq!(ly, 25.0 + TASKBAR_TOP_GAP);

        let tiny = (0.0, 25.0, 260.0, 180.0);
        let (tx, ty, tw, th) = compute_compact_taskbar_frame(tiny, TASKBAR_HEIGHT_EXPANDED);
        assert_eq!(tx, 0.0);
        assert_eq!(ty, 25.0 + TASKBAR_TOP_GAP);
        assert_eq!(tw, 260.0);
        assert_eq!(th, 180.0 - TASKBAR_TOP_GAP - TASKBAR_BOTTOM_CLEARANCE);
    }
}
