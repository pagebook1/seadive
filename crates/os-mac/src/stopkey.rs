use std::collections::VecDeque;
use std::ffi::c_void;
use std::ptr;
use std::sync::atomic::{AtomicBool, AtomicPtr, AtomicU64, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use core_foundation::base::TCFType;
use core_foundation::runloop::{kCFRunLoopCommonModes, kCFRunLoopDefaultMode, CFRunLoop};
use core_foundation_sys::base::{CFRelease, CFRetain};
use core_foundation_sys::mach_port::{CFMachPortInvalidate, CFMachPortRef};
use core_foundation_sys::runloop::{CFRunLoopRef, CFRunLoopSourceInvalidate, CFRunLoopStop};
use core_graphics::event::{
    CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement, CGEventType,
    CallbackResult, EventField,
};

use crate::UPDRAFT_EVENT_TAG;

/// macOS virtual keycode for the Escape key.
const KEYCODE_ESCAPE: i64 = 0x35;
/// Maximum interval between two Escape presses to trigger the stop callback.
const DOUBLE_ESC_WINDOW: Duration = Duration::from_millis(600);
/// Window in which real user mouse movement is accumulated.
const MOUSE_MOVE_WINDOW: Duration = Duration::from_millis(300);
/// Cumulative real mouse movement threshold (in points) that triggers the stop callback.
const MOUSE_MOVE_THRESHOLD_PT: f64 = 120.0;
/// Short run-loop slice duration so the listener checks the stop flag promptly.
const RUN_LOOP_SLICE: Duration = Duration::from_millis(250);

/// Why the stop watcher fired.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StopReason {
    DoubleEsc,
    MouseMove,
}

/// Which global input triggers should stop the running task.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StopTriggers {
    pub double_esc: bool,
    pub mouse_move: bool,
}

impl StopTriggers {
    /// Double-Esc only (no mouse trigger).
    pub const fn esc_only() -> Self {
        Self {
            double_esc: true,
            mouse_move: false,
        }
    }

    /// Double-Esc plus real mouse movement while armed (used for Act mode).
    pub const fn act() -> Self {
        Self {
            double_esc: true,
            mouse_move: true,
        }
    }
}

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGEventTapEnable(tap: CFMachPortRef, enable: bool);
}

/// Thread-safe handle to a retained `CFRunLoopRef` used only to wake/stop the run loop on drop.
struct SendRunLoop(CFRunLoopRef);

// SAFETY: `CFRunLoopStop` and `CFRelease` are documented by Apple as thread-safe.
// This wrapper owns a retained reference and never exposes the raw pointer for unsynchronized mutation.
unsafe impl Send for SendRunLoop {}

impl SendRunLoop {
    fn from_current() -> Self {
        let rl = CFRunLoop::get_current();
        let raw = rl.as_concrete_TypeRef();
        // SAFETY: `raw` is a valid non-null `CFRunLoopRef` for the current thread; we retain it
        // so it remains valid until `SendRunLoop` is dropped.
        unsafe {
            CFRetain(raw as *const c_void);
        }
        Self(raw)
    }

    fn stop(&self) {
        // SAFETY: `self.0` is a valid retained `CFRunLoopRef`, and `CFRunLoopStop` is thread-safe.
        unsafe {
            CFRunLoopStop(self.0);
        }
    }
}

impl Drop for SendRunLoop {
    fn drop(&mut self) {
        // SAFETY: Balances the `CFRetain` performed in `SendRunLoop::from_current`.
        unsafe {
            CFRelease(self.0 as *const c_void);
        }
    }
}

impl std::fmt::Debug for SendRunLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_tuple("SendRunLoop").field(&self.0).finish()
    }
}

/// Pure double-tap detector for the 600 ms double-Esc window.
#[derive(Debug, Default)]
struct DoubleTapDetector {
    last_press: Option<Instant>,
    window: Duration,
}

impl DoubleTapDetector {
    fn new(window: Duration) -> Self {
        Self {
            last_press: None,
            window,
        }
    }

    /// Record a key press at `now`. Returns `true` if it completes a double-tap within `window`.
    fn record_press(&mut self, now: Instant) -> bool {
        if let Some(prev) = self.last_press {
            if now.duration_since(prev) <= self.window {
                self.last_press = None;
                return true;
            }
        }
        self.last_press = Some(now);
        false
    }
}

/// Pure cumulative mouse-movement detector: triggers when total pointer travel exceeds
/// `threshold_pt` points within `window`.
#[derive(Debug)]
struct MouseMoveDetector {
    window: Duration,
    threshold_pt: f64,
    last_point: Option<(Instant, f64, f64)>,
    segments: VecDeque<(Instant, f64)>,
}

impl MouseMoveDetector {
    fn new(window: Duration, threshold_pt: f64) -> Self {
        Self {
            window,
            threshold_pt,
            last_point: None,
            segments: VecDeque::new(),
        }
    }

    /// Record a mouse position `(x, y)` in screen points at `now`.
    /// Returns `true` once cumulative travel within `window` exceeds `threshold_pt`, then resets.
    fn record_move(&mut self, now: Instant, x: f64, y: f64) -> bool {
        if let Some((prev_t, prev_x, prev_y)) = self.last_point {
            if now.duration_since(prev_t) <= self.window {
                let dist = (x - prev_x).hypot(y - prev_y);
                if dist > 0.0 {
                    self.segments.push_back((now, dist));
                }
            }
        }
        self.last_point = Some((now, x, y));

        while let Some(&(seg_t, _)) = self.segments.front() {
            if now.duration_since(seg_t) > self.window {
                self.segments.pop_front();
            } else {
                break;
            }
        }

        let total: f64 = self.segments.iter().map(|&(_, d)| d).sum();
        if total > self.threshold_pt {
            self.reset();
            return true;
        }
        false
    }

    fn reset(&mut self) {
        self.segments.clear();
        self.last_point = None;
    }

    /// Sync the last known cursor position (e.g. after a synthetic agent move)
    /// without recording a user-travel segment.
    fn sync_position(&mut self, now: Instant, x: f64, y: f64) {
        self.last_point = Some((now, x, y));
    }
}

/// Shared arm/disarm handle for the mouse-movement stop trigger.
///
/// Bumps an epoch on every arm/disarm transition so the watcher resets
/// accumulated travel even if no mouse events arrive while disarmed.
#[derive(Debug, Clone)]
pub struct MouseArm {
    armed: Arc<AtomicBool>,
    epoch: Arc<AtomicU64>,
}

impl MouseArm {
    pub fn new(initial: bool) -> Self {
        Self {
            armed: Arc::new(AtomicBool::new(initial)),
            epoch: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn is_armed(&self) -> bool {
        self.armed.load(Ordering::Acquire)
    }

    pub fn set_armed(&self, armed: bool) {
        self.epoch.fetch_add(1, Ordering::AcqRel);
        self.armed.store(armed, Ordering::Release);
    }

    fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }
}

/// Pure event-decision state combining trigger config, arming state, and detectors.
#[derive(Debug)]
struct StopWatcherState {
    triggers: StopTriggers,
    mouse_arm: MouseArm,
    last_arm_epoch: u64,
    key_detector: DoubleTapDetector,
    mouse_detector: MouseMoveDetector,
}

impl StopWatcherState {
    fn new(triggers: StopTriggers, mouse_arm: MouseArm) -> Self {
        let last_arm_epoch = mouse_arm.epoch();
        Self {
            triggers,
            mouse_arm,
            last_arm_epoch,
            key_detector: DoubleTapDetector::new(DOUBLE_ESC_WINDOW),
            mouse_detector: MouseMoveDetector::new(MOUSE_MOVE_WINDOW, MOUSE_MOVE_THRESHOLD_PT),
        }
    }

    fn sync_arm_epoch(&mut self) {
        let epoch = self.mouse_arm.epoch();
        if epoch != self.last_arm_epoch {
            self.mouse_detector.reset();
            self.last_arm_epoch = epoch;
        }
    }

    fn handle_escape(&mut self, now: Instant) -> Option<StopReason> {
        if !self.triggers.double_esc {
            return None;
        }
        if self.key_detector.record_press(now) {
            Some(StopReason::DoubleEsc)
        } else {
            None
        }
    }

    fn handle_agent_mouse_move(&mut self, now: Instant, x: f64, y: f64) {
        if !self.triggers.mouse_move {
            return;
        }
        let armed = self.mouse_arm.is_armed();
        self.sync_arm_epoch();
        if armed {
            self.mouse_detector.sync_position(now, x, y);
        }
    }

    fn handle_mouse_move(&mut self, now: Instant, x: f64, y: f64) -> Option<StopReason> {
        if !self.triggers.mouse_move {
            return None;
        }
        let armed = self.mouse_arm.is_armed();
        self.sync_arm_epoch();
        if !armed {
            self.mouse_detector.reset();
            return None;
        }
        if self.mouse_detector.record_move(now, x, y) {
            Some(StopReason::MouseMove)
        } else {
            None
        }
    }
}

/// Guard that keeps the global double-Esc and user-mouse-grab stop listener active until dropped.
#[derive(Debug)]
pub struct StopKeyGuard {
    stop_flag: Arc<AtomicBool>,
    mouse_arm: MouseArm,
    run_loop: SendRunLoop,
    thread: Option<JoinHandle<()>>,
}

impl StopKeyGuard {
    /// Shared handle controlling whether real mouse movement can trigger `StopReason::MouseMove`.
    /// Starts disarmed (`false`); callers should arm it around executor calls.
    pub fn mouse_arm(&self) -> MouseArm {
        self.mouse_arm.clone()
    }

    /// Arm or disarm the mouse-movement stop trigger.
    pub fn set_mouse_armed(&self, armed: bool) {
        self.mouse_arm.set_armed(armed);
    }
}

impl Drop for StopKeyGuard {
    fn drop(&mut self) {
        self.stop_flag.store(true, Ordering::SeqCst);
        self.run_loop.stop();
        if let Some(handle) = self.thread.take() {
            if handle.thread().id() != thread::current().id() {
                let _ = handle.join();
            }
        }
    }
}

/// Start a global listen-only `CGEventTap` in a dedicated thread with its own `CFRunLoop`.
///
/// Ignores synthetic events posted by [`crate::MacExecutor`] (identified via
/// `EVENT_SOURCE_USER_DATA`). Invokes `on_stop` with the [`StopReason`] when an enabled trigger
/// fires:
/// - `triggers.double_esc`: Escape pressed twice within 600 ms (`StopReason::DoubleEsc`).
/// - `triggers.mouse_move`: Real user mouse movement totals more than 120 points within 300 ms
///   while [`StopKeyGuard::mouse_arm`] is armed (`StopReason::MouseMove`).
///
/// Returns an error naming the missing Input Monitoring permission if the event tap cannot be created.
pub fn watch(
    triggers: StopTriggers,
    on_stop: impl Fn(StopReason) + Send + 'static,
) -> Result<StopKeyGuard> {
    let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<SendRunLoop>>(1);
    let stop_flag = Arc::new(AtomicBool::new(false));
    let stop_flag_thread = Arc::clone(&stop_flag);
    let mouse_arm = MouseArm::new(false);
    let mouse_arm_thread = mouse_arm.clone();

    let handle = thread::Builder::new()
        .name("updraft-stopkey".to_string())
        .spawn(move || {
            let state = Mutex::new(StopWatcherState::new(triggers, mouse_arm_thread));
            let tap_port_ptr = Arc::new(AtomicPtr::<c_void>::new(ptr::null_mut()));
            let tap_port_cb = Arc::clone(&tap_port_ptr);

            let mut events = Vec::new();
            if triggers.double_esc {
                events.push(CGEventType::KeyDown);
            }
            if triggers.mouse_move {
                events.push(CGEventType::MouseMoved);
                events.push(CGEventType::LeftMouseDragged);
            }

            let tap = match CGEventTap::new(
                CGEventTapLocation::HID,
                CGEventTapPlacement::HeadInsertEventTap,
                CGEventTapOptions::ListenOnly,
                events,
                move |_proxy, event_type, event| {
                    match event_type {
                        CGEventType::TapDisabledByTimeout
                        | CGEventType::TapDisabledByUserInput => {
                            let port = tap_port_cb.load(Ordering::Acquire);
                            if !port.is_null() {
                                // SAFETY: `port` is the live `CFMachPortRef` for this tap,
                                // cleared before invalidation on thread teardown.
                                unsafe {
                                    CGEventTapEnable(port as CFMachPortRef, true);
                                }
                            }
                        }
                        CGEventType::KeyDown => {
                            if event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA)
                                == UPDRAFT_EVENT_TAG
                            {
                                return CallbackResult::Keep;
                            }
                            let keycode =
                                event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE);
                            let is_repeat = event
                                .get_integer_value_field(EventField::KEYBOARD_EVENT_AUTOREPEAT)
                                != 0;
                            if keycode == KEYCODE_ESCAPE && !is_repeat {
                                let reason = state
                                    .lock()
                                    .ok()
                                    .and_then(|mut s| s.handle_escape(Instant::now()));
                                if let Some(reason) = reason {
                                    on_stop(reason);
                                }
                            }
                        }
                        CGEventType::MouseMoved | CGEventType::LeftMouseDragged => {
                            let loc = event.location();
                            if event.get_integer_value_field(EventField::EVENT_SOURCE_USER_DATA)
                                == UPDRAFT_EVENT_TAG
                            {
                                if let Ok(mut s) = state.lock() {
                                    s.handle_agent_mouse_move(Instant::now(), loc.x, loc.y);
                                }
                                return CallbackResult::Keep;
                            }
                            let reason = state
                                .lock()
                                .ok()
                                .and_then(|mut s| s.handle_mouse_move(Instant::now(), loc.x, loc.y));
                            if let Some(reason) = reason {
                                on_stop(reason);
                            }
                        }
                        _ => {}
                    }
                    CallbackResult::Keep
                },
            ) {
                Ok(tap) => tap,
                Err(()) => {
                    let _ = ready_tx.send(Err(anyhow!(
                        "failed to create CGEventTap for stop key: Input Monitoring permission is required"
                    )));
                    return;
                }
            };

            let mach_port_ref = tap.mach_port().as_concrete_TypeRef();
            tap_port_ptr.store(mach_port_ref as *mut c_void, Ordering::Release);

            let loop_source = match tap.mach_port().create_runloop_source(0) {
                Ok(src) => src,
                Err(()) => {
                    tap_port_ptr.store(ptr::null_mut(), Ordering::Release);
                    let _ = ready_tx.send(Err(anyhow!(
                        "failed to create CFRunLoopSource for stop key CGEventTap"
                    )));
                    return;
                }
            };

            let current_loop = CFRunLoop::get_current();
            // SAFETY: `kCFRunLoopCommonModes` is a valid CoreFoundation global CFStringRef constant.
            unsafe {
                current_loop.add_source(&loop_source, kCFRunLoopCommonModes);
            }
            tap.enable();

            let send_loop = SendRunLoop::from_current();
            if ready_tx.send(Ok(send_loop)).is_ok() {
                while !stop_flag_thread.load(Ordering::SeqCst) {
                    // SAFETY: `kCFRunLoopDefaultMode` is a valid CoreFoundation global CFStringRef constant.
                    let mode = unsafe { kCFRunLoopDefaultMode };
                    let _ = CFRunLoop::run_in_mode(mode, RUN_LOOP_SLICE, false);
                }
            }

            // Clean teardown: disable tap, clear shared port pointer, remove and invalidate sources.
            tap_port_ptr.store(ptr::null_mut(), Ordering::Release);
            // SAFETY: `mach_port_ref` and `loop_source` are owned by this thread and valid here.
            unsafe {
                CGEventTapEnable(mach_port_ref, false);
                current_loop.remove_source(&loop_source, kCFRunLoopCommonModes);
                CFRunLoopSourceInvalidate(loop_source.as_concrete_TypeRef());
                CFMachPortInvalidate(mach_port_ref);
            }
        })
        .context("failed to spawn stopkey listener thread")?;

    let run_loop = ready_rx
        .recv()
        .context("stopkey listener thread exited before initializing")??;

    Ok(StopKeyGuard {
        stop_flag,
        mouse_arm,
        run_loop,
        thread: Some(handle),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn double_tap_triggers_within_600ms_and_resets() {
        let mut det = DoubleTapDetector::new(DOUBLE_ESC_WINDOW);
        let t0 = Instant::now();
        assert!(!det.record_press(t0));
        assert!(det.record_press(t0 + Duration::from_millis(250)));
        // Third press immediately after a double-tap should start a fresh window, not re-trigger.
        assert!(!det.record_press(t0 + Duration::from_millis(300)));
        assert!(det.record_press(t0 + Duration::from_millis(900)));
    }

    #[test]
    fn double_tap_ignores_presses_past_window() {
        let mut det = DoubleTapDetector::new(DOUBLE_ESC_WINDOW);
        let t0 = Instant::now();
        assert!(!det.record_press(t0));
        assert!(!det.record_press(t0 + Duration::from_millis(601)));
        // Next press within 600ms of the second press should trigger.
        assert!(det.record_press(t0 + Duration::from_millis(1000)));
    }

    #[test]
    fn mouse_move_ignores_small_jitter_within_window() {
        let mut det = MouseMoveDetector::new(MOUSE_MOVE_WINDOW, MOUSE_MOVE_THRESHOLD_PT);
        let t0 = Instant::now();
        assert!(!det.record_move(t0, 100.0, 100.0));
        assert!(!det.record_move(t0 + Duration::from_millis(50), 140.0, 100.0)); // +40
        assert!(!det.record_move(t0 + Duration::from_millis(100), 180.0, 100.0)); // +40 = 80
        assert!(!det.record_move(t0 + Duration::from_millis(150), 220.0, 100.0));
        // +40 = 120 (not > 120)
    }

    #[test]
    fn mouse_move_triggers_when_cumulative_exceeds_120pt_within_300ms_and_resets() {
        let mut det = MouseMoveDetector::new(MOUSE_MOVE_WINDOW, MOUSE_MOVE_THRESHOLD_PT);
        let t0 = Instant::now();
        assert!(!det.record_move(t0, 100.0, 100.0));
        assert!(!det.record_move(t0 + Duration::from_millis(50), 160.0, 100.0)); // +60
        assert!(det.record_move(t0 + Duration::from_millis(120), 221.0, 100.0)); // +61 = 121 > 120
                                                                                 // Immediately after reset, small movement should not re-trigger.
        assert!(!det.record_move(t0 + Duration::from_millis(130), 250.0, 100.0));
        assert!(!det.record_move(t0 + Duration::from_millis(140), 280.0, 100.0));
    }

    #[test]
    fn mouse_move_expires_segments_older_than_300ms() {
        let mut det = MouseMoveDetector::new(MOUSE_MOVE_WINDOW, MOUSE_MOVE_THRESHOLD_PT);
        let t0 = Instant::now();
        assert!(!det.record_move(t0, 0.0, 0.0));
        assert!(!det.record_move(t0 + Duration::from_millis(50), 80.0, 0.0)); // +80 at t=50
                                                                              // At t=360, the t=50 segment is 310ms old and pruned; only +70 remains.
        assert!(!det.record_move(t0 + Duration::from_millis(360), 150.0, 0.0));
    }

    #[test]
    fn mouse_move_uses_euclidean_distance() {
        let mut det = MouseMoveDetector::new(MOUSE_MOVE_WINDOW, MOUSE_MOVE_THRESHOLD_PT);
        let t0 = Instant::now();
        assert!(!det.record_move(t0, 0.0, 0.0));
        // hypot(90, 90) ~= 127.28 > 120.0
        assert!(det.record_move(t0 + Duration::from_millis(100), 90.0, 90.0));
    }

    #[test]
    fn esc_only_ignores_mouse_even_when_armed_and_over_threshold() {
        let armed = MouseArm::new(true);
        let mut state = StopWatcherState::new(StopTriggers::esc_only(), armed);
        let t0 = Instant::now();
        assert_eq!(state.handle_mouse_move(t0, 0.0, 0.0), None);
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(50), 300.0, 0.0),
            None
        );
        // Double-Esc still works with Esc-only triggers.
        assert_eq!(state.handle_escape(t0 + Duration::from_millis(100)), None);
        assert_eq!(
            state.handle_escape(t0 + Duration::from_millis(250)),
            Some(StopReason::DoubleEsc)
        );
    }

    #[test]
    fn disarmed_ignores_mouse_and_clears_stale_travel() {
        let armed = MouseArm::new(false);
        let mut state = StopWatcherState::new(StopTriggers::act(), armed.clone());
        let t0 = Instant::now();
        assert_eq!(state.handle_mouse_move(t0, 0.0, 0.0), None);
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(50), 300.0, 0.0),
            None
        );
        // Arming after disarmed moves must not count the earlier travel.
        armed.set_armed(true);
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(100), 310.0, 0.0),
            None
        );
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(150), 350.0, 0.0),
            None
        );
    }

    #[test]
    fn arm_epoch_resets_detector_even_without_disarmed_mouse_events() {
        let armed = MouseArm::new(true);
        let mut state = StopWatcherState::new(StopTriggers::act(), armed.clone());
        let t0 = Instant::now();
        // Accumulate 80 pt while armed.
        assert_eq!(state.handle_mouse_move(t0, 0.0, 0.0), None);
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(40), 80.0, 0.0),
            None
        );

        // Disarm and re-arm with NO mouse events arriving in between.
        armed.set_armed(false);
        armed.set_armed(true);

        // First move after re-arm must reset prior travel; +50 pt must not sum with old +80 pt.
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(80), 80.0, 0.0),
            None
        );
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(120), 130.0, 0.0),
            None
        );
    }

    #[test]
    fn agent_tagged_mouse_jump_syncs_position_without_triggering_on_1pt_jitter() {
        let armed = MouseArm::new(true);
        let mut state = StopWatcherState::new(StopTriggers::act(), armed);
        let t0 = Instant::now();
        // Initial real mouse position.
        assert_eq!(state.handle_mouse_move(t0, 100.0, 100.0), None);
        // Agent jumps the cursor 800 pt across the screen.
        state.handle_agent_mouse_move(t0 + Duration::from_millis(30), 900.0, 100.0);
        // 1 pt real jitter right after the agent jump must NOT count the 800 pt jump.
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(40), 901.0, 100.0),
            None
        );
        // Real user movement > 120 pt from the synced position still triggers.
        assert_eq!(
            state.handle_mouse_move(t0 + Duration::from_millis(90), 1022.0, 100.0),
            Some(StopReason::MouseMove)
        );
    }

    #[test]
    fn armed_over_120pt_triggers_and_passes_reasons_through() {
        let armed = MouseArm::new(true);
        let mut state = StopWatcherState::new(StopTriggers::act(), armed);
        let received = Arc::new(Mutex::new(Vec::new()));
        let received_cb = Arc::clone(&received);
        let on_stop = move |reason: StopReason| {
            received_cb.lock().unwrap().push(reason);
        };

        let t0 = Instant::now();
        if let Some(r) = state.handle_mouse_move(t0, 0.0, 0.0) {
            on_stop(r);
        }
        if let Some(r) = state.handle_mouse_move(t0 + Duration::from_millis(50), 120.0, 0.0) {
            on_stop(r);
        }
        assert!(received.lock().unwrap().is_empty());

        if let Some(r) = state.handle_mouse_move(t0 + Duration::from_millis(100), 121.0, 0.0) {
            on_stop(r);
        }
        assert_eq!(*received.lock().unwrap(), vec![StopReason::MouseMove]);

        if let Some(r) = state.handle_escape(t0 + Duration::from_millis(200)) {
            on_stop(r);
        }
        if let Some(r) = state.handle_escape(t0 + Duration::from_millis(400)) {
            on_stop(r);
        }
        assert_eq!(
            *received.lock().unwrap(),
            vec![StopReason::MouseMove, StopReason::DoubleEsc]
        );
    }
}
