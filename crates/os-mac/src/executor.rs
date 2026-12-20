use std::collections::HashMap;
use std::process::Command as ProcessCommand;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use core_graphics::event::{
    CGEvent, CGEventFlags, CGEventTapLocation, CGEventType, CGMouseButton, EventField,
    ScrollEventUnit,
};
use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};
use core_graphics::geometry::CGPoint;
use objc2::rc::autoreleasepool;
use objc2_app_kit::NSWorkspace;
use objc2_foundation::{NSString, NSURL};
use updraft_brain::{Executor, Frame};
use updraft_protocol::{Command, MAX_WAIT_MS};

use crate::keys::{char_to_key, parse_key_combo, KeyCombo};
use crate::live::{AxClient, ElementRect, LiveSensors};
use crate::screen::{main_display_bounds, map_px_to_pt, DisplayBounds, MacScreen};
use crate::UPDRAFT_EVENT_TAG;

const MOVE_STEPS: usize = 10;
const MOVE_STEP_DELAY: Duration = Duration::from_millis(12); // ~120 ms total
const CLICK_HOLD_DELAY: Duration = Duration::from_millis(15);
const DOUBLE_CLICK_GAP: Duration = Duration::from_millis(30);
const DRAG_HOLD_DELAY: Duration = Duration::from_millis(25);
const TYPE_CHAR_DELAY: Duration = Duration::from_millis(3);
const KEY_HOLD_DELAY: Duration = Duration::from_millis(15);
const BROWSER_NAMES: &[&str] = &[
    "Safari",
    "Google Chrome",
    "Arc",
    "Firefox",
    "Microsoft Edge",
    "Brave Browser",
];
const PASSWORD_REFUSAL_MSG: &str =
    "Refused: the focused field is a password field. Ask the user to type it.";

#[cfg(test)]
type ClickHook = Arc<dyn Fn(CGPoint) -> Result<()> + Send + Sync>;

/// Executes [`Command`] actions on macOS using CGEvents, `updraft-ax`, and `/usr/bin/open`.
pub struct MacExecutor {
    display_bounds: Option<Arc<Mutex<Option<DisplayBounds>>>>,
    ax: Option<Arc<dyn AxClient>>,
    elements: Option<Arc<Mutex<HashMap<u32, ElementRect>>>>,
    #[cfg(test)]
    click_hook: Option<ClickHook>,
}

impl std::fmt::Debug for MacExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MacExecutor")
            .field("has_display_bounds", &self.display_bounds.is_some())
            .field("has_ax", &self.ax.is_some())
            .finish()
    }
}

impl Default for MacExecutor {
    fn default() -> Self {
        Self::new()
    }
}

impl MacExecutor {
    /// Creates an executor that queries live main-display bounds on each coordinate mapping.
    pub fn new() -> Self {
        Self {
            display_bounds: None,
            ax: None,
            elements: None,
            #[cfg(test)]
            click_hook: None,
        }
    }

    /// Creates an executor sharing the display bounds recorded by `screen` on each capture,
    /// falling back to a live display query if no capture has occurred yet.
    pub fn with_screen(screen: &MacScreen) -> Self {
        Self {
            display_bounds: Some(screen.shared_bounds()),
            ax: None,
            elements: None,
            #[cfg(test)]
            click_hook: None,
        }
    }

    /// Creates an executor wired to [`LiveSensors`] for display bounds, `press` via `updraft-ax`
    /// (with element-centre click fallback), and password-field checks before `type`.
    pub fn with_sensors(sensors: Arc<LiveSensors>) -> Self {
        Self {
            display_bounds: Some(sensors.shared_bounds()),
            elements: Some(sensors.shared_elements()),
            ax: Some(sensors),
            #[cfg(test)]
            click_hook: None,
        }
    }

    #[cfg(test)]
    fn with_fake_ax(
        ax: Option<Arc<dyn AxClient>>,
        elements: HashMap<u32, ElementRect>,
        click_hook: ClickHook,
    ) -> Self {
        Self {
            display_bounds: None,
            ax,
            elements: Some(Arc::new(Mutex::new(elements))),
            click_hook: Some(click_hook),
        }
    }

    fn current_display_bounds(&self) -> DisplayBounds {
        if let Some(shared) = &self.display_bounds {
            if let Ok(guard) = shared.lock() {
                if let Some(bounds) = *guard {
                    return bounds;
                }
            }
        }
        main_display_bounds()
    }

    fn frame_px_to_point(&self, px_x: i32, px_y: i32, frame: &Frame) -> Result<CGPoint> {
        let bounds = self.current_display_bounds();
        let (pt_x, pt_y) = map_px_to_pt(px_x, px_y, frame.width, frame.height, bounds)?;
        Ok(CGPoint::new(pt_x, pt_y))
    }

    fn element_rect(&self, id: u32) -> Option<ElementRect> {
        self.elements
            .as_ref()
            .and_then(|map| map.lock().ok())
            .and_then(|guard| guard.get(&id).copied())
    }

    async fn click_point(&self, target: CGPoint) -> Result<()> {
        #[cfg(test)]
        if let Some(hook) = &self.click_hook {
            return hook(target);
        }
        tokio::task::spawn_blocking(move || click_at(target))
            .await
            .context("click task panicked")?
    }
}

#[async_trait]
impl Executor for MacExecutor {
    async fn run(&self, cmd: &Command, frame: &Frame) -> Result<()> {
        match cmd {
            Command::Wait { ms } => {
                let capped = (*ms).min(MAX_WAIT_MS);
                tokio::time::sleep(Duration::from_millis(capped)).await;
                Ok(())
            }
            Command::Say { .. } | Command::Ask { .. } | Command::Done { .. } => Ok(()),
            Command::Open { app } => {
                let app = app.clone();
                tokio::task::spawn_blocking(move || open_app(&app))
                    .await
                    .context("open app task panicked")?
            }
            Command::Url { url } => {
                let url = url.clone();
                tokio::task::spawn_blocking(move || open_url(&url))
                    .await
                    .context("open url task panicked")?
            }
            Command::Press { id } => {
                if let Some(ax) = &self.ax {
                    match ax.press(*id).await {
                        Ok(true) => return Ok(()),
                        Ok(false) => {}
                        Err(err) => {
                            tracing::debug!(
                                "updraft-ax press {id} failed ({err}); falling back to click"
                            );
                        }
                    }
                }
                let rect = self
                    .element_rect(*id)
                    .ok_or_else(|| anyhow!("unknown UI element id {id}"))?;
                let (cx, cy) = rect.center();
                self.click_point(CGPoint::new(cx, cy)).await
            }
            Command::Key { combo } => {
                let parsed = parse_key_combo(combo)?;
                tokio::task::spawn_blocking(move || post_key_combo(parsed))
                    .await
                    .context("key combo task panicked")?
            }
            Command::Type { text } => {
                if let Some(ax) = &self.ax {
                    match ax.focused_is_secure().await {
                        Ok(true) => bail!("{PASSWORD_REFUSAL_MSG}"),
                        Ok(false) => {}
                        Err(err) => {
                            tracing::warn!(
                                "updraft-ax focused check failed (continuing with type): {err}"
                            );
                        }
                    }
                }
                let text = text.clone();
                tokio::task::spawn_blocking(move || post_unicode_text(&text))
                    .await
                    .context("type text task panicked")?
            }
            Command::Move { x, y } => {
                let target = self.frame_px_to_point(*x, *y, frame)?;
                tokio::task::spawn_blocking(move || move_mouse_smooth(target))
                    .await
                    .context("mouse move task panicked")?
            }
            Command::Click { x, y } => {
                let target = self.frame_px_to_point(*x, *y, frame)?;
                self.click_point(target).await
            }
            Command::Double { x, y } => {
                let target = self.frame_px_to_point(*x, *y, frame)?;
                tokio::task::spawn_blocking(move || double_click_at(target))
                    .await
                    .context("double-click task panicked")?
            }
            Command::Right { x, y } => {
                let target = self.frame_px_to_point(*x, *y, frame)?;
                tokio::task::spawn_blocking(move || right_click_at(target))
                    .await
                    .context("right-click task panicked")?
            }
            Command::Drag { x1, y1, x2, y2 } => {
                let start = self.frame_px_to_point(*x1, *y1, frame)?;
                let end = self.frame_px_to_point(*x2, *y2, frame)?;
                tokio::task::spawn_blocking(move || drag_between(start, end))
                    .await
                    .context("drag task panicked")?
            }
            Command::Scroll { x, y, dx, dy } => {
                let target = self.frame_px_to_point(*x, *y, frame)?;
                let (dx, dy) = (*dx, *dy);
                tokio::task::spawn_blocking(move || scroll_at(target, dx, dy))
                    .await
                    .context("scroll task panicked")?
            }
        }
    }
}

/// Use `CGEventSourceStateID::Private` so synthetic events do not inherit
/// currently-held physical modifier keys.
fn event_source() -> Result<CGEventSource> {
    CGEventSource::new(CGEventSourceStateID::Private)
        .map_err(|()| anyhow!("failed to create CGEventSource (check Accessibility permission)"))
}

/// Tag a synthetic event with [`UPDRAFT_EVENT_TAG`] so `stopkey` ignores our own input,
/// apply explicit modifier flags, and post to the HID tap.
fn tag_and_post(ev: &CGEvent, flags: CGEventFlags) {
    ev.set_integer_value_field(EventField::EVENT_SOURCE_USER_DATA, UPDRAFT_EVENT_TAG);
    ev.set_flags(flags);
    ev.post(CGEventTapLocation::HID);
}

fn current_mouse_location(source: &CGEventSource) -> Result<CGPoint> {
    let event = CGEvent::new(source.clone())
        .map_err(|()| anyhow!("failed to query current cursor location"))?;
    Ok(event.location())
}

fn move_mouse_smooth(target: CGPoint) -> Result<()> {
    let source = event_source()?;
    let start = current_mouse_location(&source)?;

    for step in 1..=MOVE_STEPS {
        let t = step as f64 / MOVE_STEPS as f64;
        let x = start.x + (target.x - start.x) * t;
        let y = start.y + (target.y - start.y) * t;
        let pt = CGPoint::new(x, y);
        let ev = CGEvent::new_mouse_event(
            source.clone(),
            CGEventType::MouseMoved,
            pt,
            CGMouseButton::Left,
        )
        .map_err(|()| anyhow!("failed to create MouseMoved event"))?;
        tag_and_post(&ev, CGEventFlags::CGEventFlagNull);
        thread::sleep(MOVE_STEP_DELAY);
    }
    Ok(())
}

fn post_mouse_button(
    source: &CGEventSource,
    event_type: CGEventType,
    point: CGPoint,
    button: CGMouseButton,
    click_state: i64,
) -> Result<()> {
    let ev = CGEvent::new_mouse_event(source.clone(), event_type, point, button)
        .map_err(|()| anyhow!("failed to create mouse button event"))?;
    ev.set_integer_value_field(EventField::MOUSE_EVENT_CLICK_STATE, click_state);
    tag_and_post(&ev, CGEventFlags::CGEventFlagNull);
    Ok(())
}

fn click_at(target: CGPoint) -> Result<()> {
    move_mouse_smooth(target)?;
    let source = event_source()?;
    post_mouse_button(
        &source,
        CGEventType::LeftMouseDown,
        target,
        CGMouseButton::Left,
        1,
    )?;
    thread::sleep(CLICK_HOLD_DELAY);
    post_mouse_button(
        &source,
        CGEventType::LeftMouseUp,
        target,
        CGMouseButton::Left,
        1,
    )?;
    Ok(())
}

fn double_click_at(target: CGPoint) -> Result<()> {
    move_mouse_smooth(target)?;
    let source = event_source()?;

    post_mouse_button(
        &source,
        CGEventType::LeftMouseDown,
        target,
        CGMouseButton::Left,
        1,
    )?;
    thread::sleep(CLICK_HOLD_DELAY);
    post_mouse_button(
        &source,
        CGEventType::LeftMouseUp,
        target,
        CGMouseButton::Left,
        1,
    )?;

    thread::sleep(DOUBLE_CLICK_GAP);

    post_mouse_button(
        &source,
        CGEventType::LeftMouseDown,
        target,
        CGMouseButton::Left,
        2,
    )?;
    thread::sleep(CLICK_HOLD_DELAY);
    post_mouse_button(
        &source,
        CGEventType::LeftMouseUp,
        target,
        CGMouseButton::Left,
        2,
    )?;
    Ok(())
}

fn right_click_at(target: CGPoint) -> Result<()> {
    move_mouse_smooth(target)?;
    let source = event_source()?;
    post_mouse_button(
        &source,
        CGEventType::RightMouseDown,
        target,
        CGMouseButton::Right,
        1,
    )?;
    thread::sleep(CLICK_HOLD_DELAY);
    post_mouse_button(
        &source,
        CGEventType::RightMouseUp,
        target,
        CGMouseButton::Right,
        1,
    )?;
    Ok(())
}

fn drag_between(start: CGPoint, end: CGPoint) -> Result<()> {
    move_mouse_smooth(start)?;
    let source = event_source()?;

    post_mouse_button(
        &source,
        CGEventType::LeftMouseDown,
        start,
        CGMouseButton::Left,
        1,
    )?;
    thread::sleep(DRAG_HOLD_DELAY);

    for step in 1..=MOVE_STEPS {
        let t = step as f64 / MOVE_STEPS as f64;
        let x = start.x + (end.x - start.x) * t;
        let y = start.y + (end.y - start.y) * t;
        let pt = CGPoint::new(x, y);
        let ev = CGEvent::new_mouse_event(
            source.clone(),
            CGEventType::LeftMouseDragged,
            pt,
            CGMouseButton::Left,
        )
        .map_err(|()| anyhow!("failed to create LeftMouseDragged event"))?;
        tag_and_post(&ev, CGEventFlags::CGEventFlagNull);
        thread::sleep(MOVE_STEP_DELAY);
    }

    post_mouse_button(
        &source,
        CGEventType::LeftMouseUp,
        end,
        CGMouseButton::Left,
        1,
    )?;
    Ok(())
}

fn scroll_at(target: CGPoint, dx: i32, dy: i32) -> Result<()> {
    move_mouse_smooth(target)?;
    let source = event_source()?;
    // CoreGraphics scroll convention: positive wheel1 scrolls up, negative scrolls down;
    // positive wheel2 scrolls left, negative scrolls right.
    // Updraft protocol: dy > 0 scrolls down, dx > 0 scrolls right.
    let wheel1 = dy.saturating_neg();
    let wheel2 = dx.saturating_neg();
    let ev = CGEvent::new_scroll_event(source, ScrollEventUnit::PIXEL, 2, wheel1, wheel2, 0)
        .map_err(|()| anyhow!("failed to create scroll wheel event"))?;
    tag_and_post(&ev, CGEventFlags::CGEventFlagNull);
    Ok(())
}

fn post_unicode_text(text: &str) -> Result<()> {
    if text.is_empty() {
        return Ok(());
    }
    let source = event_source()?;
    let mut utf16 = [0u16; 2];
    let mut chars = text.chars().peekable();
    while let Some(ch) = chars.next() {
        let (keycode, flags) = match char_to_key(ch) {
            Some((code, true)) => (code, CGEventFlags::CGEventFlagShift),
            Some((code, false)) => (code, CGEventFlags::CGEventFlagNull),
            None => (0, CGEventFlags::CGEventFlagNull),
        };
        let units = ch.encode_utf16(&mut utf16);

        // Construct all events before posting keyDown so an error mid-loop
        // cannot leave a key or Shift modifier stuck down.
        let down = CGEvent::new_keyboard_event(source.clone(), keycode, true)
            .map_err(|()| anyhow!("failed to create unicode keyDown event"))?;
        down.set_string_from_utf16_unchecked(units);

        let up = CGEvent::new_keyboard_event(source.clone(), keycode, false)
            .map_err(|()| anyhow!("failed to create unicode keyUp event"))?;
        up.set_string_from_utf16_unchecked(units);

        let clear = if flags != CGEventFlags::CGEventFlagNull {
            let ev = CGEvent::new(source.clone())
                .map_err(|()| anyhow!("failed to create FlagsChanged event"))?;
            ev.set_type(CGEventType::FlagsChanged);
            Some(ev)
        } else {
            None
        };

        tag_and_post(&down, flags);
        tag_and_post(&up, CGEventFlags::CGEventFlagNull);
        if let Some(clear) = clear {
            tag_and_post(&clear, CGEventFlags::CGEventFlagNull);
        }

        if chars.peek().is_some() {
            thread::sleep(TYPE_CHAR_DELAY);
        }
    }
    Ok(())
}

fn post_key_combo(combo: KeyCombo) -> Result<()> {
    let source = event_source()?;

    let down = CGEvent::new_keyboard_event(source.clone(), combo.keycode, true)
        .map_err(|()| anyhow!("failed to create keyDown event"))?;
    tag_and_post(&down, combo.flags);

    thread::sleep(KEY_HOLD_DELAY);

    let up = CGEvent::new_keyboard_event(source.clone(), combo.keycode, false)
        .map_err(|()| anyhow!("failed to create keyUp event"))?;
    tag_and_post(&up, CGEventFlags::CGEventFlagNull);

    if combo.flags != CGEventFlags::CGEventFlagNull {
        let clear =
            CGEvent::new(source).map_err(|()| anyhow!("failed to create FlagsChanged event"))?;
        clear.set_type(CGEventType::FlagsChanged);
        tag_and_post(&clear, CGEventFlags::CGEventFlagNull);
    }

    Ok(())
}

fn open_app(app: &str) -> Result<()> {
    launch_app(app)?;
    wait_until_frontmost(app, Duration::from_secs(5));
    Ok(())
}

/// Initialize the shared workspace and resolve the default browser without opening a page.
pub fn prepare_launches() {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        if let Some(url) = NSURL::URLWithString(&NSString::from_str("https://example.com")) {
            let _ = ws.URLForApplicationToOpenURL(&url);
        }
    });
}

/// Activate an existing Chrome process without asking it to create a window.
/// Called on a background thread before capturing the first planner frame.
pub fn focus_existing_chrome() -> bool {
    use objc2_app_kit::{NSApplicationActivationOptions, NSRunningApplication};
    autoreleasepool(|_| {
        let running = NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str("com.google.Chrome"),
        );
        let Some(app) = running.firstObject() else { return false };
        if app.isActive() { return true; }
        if !app.activateWithOptions(NSApplicationActivationOptions::empty()) { return false; }
        let start = std::time::Instant::now();
        while start.elapsed() < Duration::from_millis(1000) {
            std::thread::sleep(Duration::from_millis(30));
            if app.isActive() { return true; }
        }
        false
    })
}

/// Compare resolved application URLs so renamed apps and other Chrome channels
/// cannot be mistaken for the stable Chrome bundle.
pub fn chrome_is_default() -> bool {
    autoreleasepool(|_| {
        let ws = NSWorkspace::sharedWorkspace();
        let default = NSURL::URLWithString(&NSString::from_str("https://example.com"))
            .and_then(|url| ws.URLForApplicationToOpenURL(&url));
        let chrome = ws.URLForApplicationWithBundleIdentifier(&NSString::from_str("com.google.Chrome"));
        default.is_some() && default == chrome
    })
}

/// A standalone launch has no subsequent keystrokes that need focus.
pub fn launch_app(app: &str) -> Result<()> {
    if app.trim().is_empty() {
        bail!("app name cannot be empty");
    }
    // Avoid starting a second process for known apps. Use Launch Services
    // even when already running so closed windows reopen normally.
    if let Some(id) = bundle_id(app) {
        let opened = autoreleasepool(|_| {
            let ws = NSWorkspace::sharedWorkspace();
            ws.URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
                .is_some_and(|url| ws.openURL(&url))
        });
        if opened {
            return Ok(());
        }
    }
    let output = ProcessCommand::new("/usr/bin/open")
        .arg("-a")
        .arg(app)
        .output()
        .with_context(|| format!("failed to invoke /usr/bin/open for app `{app}`"))?;

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        bail!(
            "/usr/bin/open -a `{app}` failed ({}): {}",
            output.status,
            stderr.trim()
        );
    }
    Ok(())
}

fn open_url(url: &str) -> Result<()> {
    let before = front_app_line();
    launch_url(url)?;
    wait_for_url_frontmost(before.as_deref(), Duration::from_secs(3));
    Ok(())
}

/// Ask Launch Services to open a web URL without waiting for browser focus.
pub fn launch_url(url: &str) -> Result<()> {
    if !(url.starts_with("http://") || url.starts_with("https://")) {
        bail!("url must start with http:// or https://");
    }
    autoreleasepool(|_| {
        let target = NSURL::URLWithString(&NSString::from_str(url))
            .context("Invalid web address")?;
        if !NSWorkspace::sharedWorkspace().openURL(&target) {
            bail!("macOS could not open the link");
        }
        Ok(())
    })
}

// Only the mode goes in argv. The URL travels over stdin and the current tab's
// address never leaves the script. Chrome returns object references by ID.
const CHROME_SCRIPT: &str = r#"use framework "Foundation"
use scripting additions

on webHost(addressText)
    if addressText does not start with "https://" and addressText does not start with "http://" then return missing value
    set parts to current application's NSURLComponents's componentsWithString:addressText
    if parts is missing value then return missing value
    if (parts's |user|()) is not missing value or (parts's |password|()) is not missing value then return missing value
    set hostName to parts's |host|()
    if hostName is missing value or (hostName as text) is "" then return missing value
    return (hostName's lowercaseString()) as text
end webHost

on eligible(oldAddress, destination, explicitCurrent)
    if destination does not start with "https://" then return false
    set newHost to my webHost(destination)
    if newHost is missing value then return false
    if oldAddress is in {"chrome://newtab/", "chrome://new-tab-page/", "about:blank"} then return true
    set oldHost to my webHost(oldAddress)
    if oldHost is missing value then return false
    return explicitCurrent or ((current application's NSString's stringWithString:oldHost)'s isEqualToString:newHost) as boolean
end eligible

on matchesSite(actualAddress, expectedAddress, allowFamily)
    set actualHost to my webHost(actualAddress)
    set expectedHost to my webHost(expectedAddress)
    if actualHost is missing value or expectedHost is missing value then return false
    if allowFamily and (expectedHost is "youtube.com" or expectedHost ends with ".youtube.com") then
        return actualHost is "youtube.com" or actualHost ends with ".youtube.com"
    end if
    return my unchanged(actualHost, expectedHost)
end matchesSite

on unchanged(actualAddress, expectedAddress)
    return ((current application's NSString's stringWithString:actualAddress)'s isEqualToString:expectedAddress) as boolean
end unchanged

on run argv
    set payload to current application's NSFileHandle's fileHandleWithStandardInput()'s readDataToEndOfFile()
    set fields to paragraphs of ((current application's NSString's alloc()'s initWithData:payload encoding:4) as text)
    set destination to item 1 of fields
    set actionName to item 1 of argv
    set explicitCurrent to actionName is "current"
    if not my eligible("about:blank", destination, false) then return "skip"
    if application id "com.google.Chrome" is not running then return "skip"
    tell application id "com.google.Chrome"
        try
            if (count of windows) is 0 then return "skip"
        on error errText number errNumber
            if errNumber is -1743 and not explicitCurrent then return "skip"
            error number errNumber
        end try
        set win to front window
        if mode of win is not "normal" or minimized of win then return "skip"
        set winID to id of win
        if (actionName is "auto" or actionName is "follow") and (count of fields) is 4 then
            set {destText, ownerWindow, ownerTab, expectedAddress} to fields
            repeat with candidate in windows
                if (id of candidate as text) is ownerWindow and mode of candidate is "normal" and not minimized of candidate then
                    set tabIDs to id of every tab of candidate
                    repeat with pos from 1 to count of tabIDs
                        if (item pos of tabIDs as text) is ownerTab then
                            set chosen to tab pos of candidate
                            if (id of chosen as text) is not ownerTab then return "skip"
                            set originalAddress to URL of chosen
                            if not my matchesSite(originalAddress, expectedAddress, actionName is "follow") then exit repeat
                            set active tab index of candidate to pos
                            set index of candidate to 1
                            if (id of active tab of front window as text) is not ownerTab then error number -128
                            if not my unchanged(URL of chosen, originalAddress) then error number -128
                            set URL of chosen to destination
                            activate
                            return "matched " & ownerWindow & " " & ownerTab
                        end if
                    end repeat
                    exit repeat
                end if
            end repeat
        end if
        if actionName is "follow" then return "skip"
        if actionName is "new" or (actionName is "auto" and not my eligible(URL of active tab of win, destination, false)) then
            if id of front window is not winID then return "skip"
            set createdTab to make new tab at end of tabs of win with properties {URL:destination}
            set createdID to id of createdTab
            activate
            return "owned " & (winID as text) & " " & (createdID as text)
        end if
        set chosen to active tab of win
        set tabID to id of chosen
        set oldAddress to URL of chosen
        if not my eligible(oldAddress, destination, explicitCurrent) then return "skip"
        if id of front window is not winID or id of active tab of front window is not tabID then return "skip"
        considering case
            if URL of chosen is not oldAddress then return "skip"
        end considering
        set URL of chosen to destination
        activate
        return "matched " & (winID as text) & " " & (tabID as text)
    end tell
end run
"#;

/// Reuse Chrome's front normal tab only when appropriate. Only Ok(false)
/// permits another launch. A timeout can occur after Chrome accepted the URL.
pub async fn navigate_chrome(url: &str, explicit_current: bool) -> Result<bool> {
    let mode = if explicit_current {
        "current"
    } else {
        "same-host"
    };
    Ok(send_chrome(url, mode, None).await? != ChromeReply::Skipped)
}

struct TrackedTab {
    created: bool,
    launch: u64,
    window: u64,
    tab: u64,
    address: String,
    updated: std::time::Instant,
}

impl TrackedTab {
    fn valid(&self, launch: Option<u64>, follow: bool) -> bool {
        (self.created || follow)
            && launch == Some(self.launch)
            && self.updated.elapsed() < Duration::from_secs(15 * 60)
    }
}

fn chrome_launch() -> Option<u64> {
    autoreleasepool(|_| {
        let apps = objc2_app_kit::NSRunningApplication::runningApplicationsWithBundleIdentifier(
            &NSString::from_str("com.google.Chrome"),
        );
        if apps.count() != 1 {
            return None;
        }
        Some(
            apps.firstObject()?
                .launchDate()?
                .timeIntervalSinceReferenceDate()
                .to_bits(),
        )
    })
}

// A later request or reset supersedes a pending reply, including after cancellation.
static OWNER: Mutex<(u64, Option<TrackedTab>)> = Mutex::new((0, None));

fn take_owner() -> (u64, Option<TrackedTab>) {
    let mut state = OWNER.lock().unwrap_or_else(|e| e.into_inner());
    state.0 = state.0.wrapping_add(1);
    (state.0, state.1.take())
}

pub fn forget_chrome_tab() {
    take_owner();
}

/// Only tabs created by this process qualify for automatic cross-host reuse.
/// Explicit requests supersede any prior tab. Never retry an uncertain write.
pub async fn navigate_chrome_tracked(
    url: &str,
    explicit_current: bool,
    new_tab: bool,
) -> Result<bool> {
    let mode = if explicit_current {
        "current"
    } else if new_tab {
        "new"
    } else {
        "auto"
    };
    navigate_tracked(url, mode).await
}

/// Subsequent URL command in the same serialized task. Fail closed on a lost tab.
pub async fn navigate_chrome_continuation(url: &str) -> Result<bool> {
    navigate_tracked(url, "follow").await
}

async fn navigate_tracked(url: &str, mode: &str) -> Result<bool> {
    let (generation, previous) = take_owner();
    let launch = chrome_launch();
    let owner =
        previous.filter(|o| matches!(mode, "auto" | "follow") && o.valid(launch, mode == "follow"));
    if mode == "follow" && owner.is_none() {
        return Ok(false);
    }
    let reply = send_chrome(url, mode, owner.as_ref()).await?;
    if let (ChromeReply::Tab(window, tab, created), Some(launch)) = (reply, launch) {
        if chrome_launch() == Some(launch) {
            let mut state = OWNER.lock().unwrap_or_else(|e| e.into_inner());
            if state.0 == generation {
                state.1 = Some(TrackedTab {
                    created: created
                        || owner.is_some_and(|o| o.created && o.window == window && o.tab == tab),
                    launch,
                    window,
                    tab,
                    // Retain just the destination authority, never paths or search terms.
                    address: format!(
                        "https://{}",
                        url[8..].split(['/', '?', '#']).next().unwrap_or_default()
                    ),
                    updated: std::time::Instant::now(),
                });
            }
        }
    }
    Ok(reply != ChromeReply::Skipped)
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum ChromeReply {
    Skipped,
    Tab(u64, u64, bool),
}

async fn send_chrome(url: &str, mode: &str, owner: Option<&TrackedTab>) -> Result<ChromeReply> {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;

    if !url.starts_with("https://")
        || url.contains(['\\', '\0'])
        || url.contains(char::is_whitespace)
    {
        bail!("Expected a valid HTTPS address");
    }
    let mut child = tokio::process::Command::new("/usr/bin/osascript")
        .args(["-e", CHROME_SCRIPT, mode])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .context("Could not start Chrome navigation")?;
    let output = tokio::time::timeout(Duration::from_secs(10), async {
        let mut input = child.stdin.take().context("Missing Chrome input")?;
        input.write_all(url.as_bytes()).await?;
        if let Some(owner) = owner {
            let prior = format!("\n{}\n{}\n{}", owner.window, owner.tab, owner.address);
            input.write_all(prior.as_bytes()).await?;
        }
        drop(input);
        Ok::<_, anyhow::Error>(child.wait_with_output().await?)
    })
    .await
    .context("Chrome did not confirm navigation")??;
    parse_chrome_reply(output.status.success(), &output.stdout)
}

fn parse_chrome_reply(success: bool, stdout: &[u8]) -> Result<ChromeReply> {
    match (success, stdout) {
        (true, b"skip\n") => Ok(ChromeReply::Skipped),
        (true, bytes) if bytes.starts_with(b"owned ") || bytes.starts_with(b"matched ") => {
            let ids = std::str::from_utf8(bytes)?
                .trim_end()
                .split(' ')
                .collect::<Vec<_>>();
            let [kind, window, tab] = ids.as_slice() else {
                bail!("Invalid Chrome response")
            };
            Ok(ChromeReply::Tab(
                window.parse()?,
                tab.parse()?,
                *kind == "owned",
            ))
        }
        _ => bail!("Could not control Google Chrome. Check Automation in System Settings."),
    }
}

/// Submit one link asynchronously. The callback confirms Launch Services accepted it.
/// Never retry on timeout: a second launch could open a duplicate browser tab.
pub async fn launch_link(url: &str) -> Result<()> {
    launch_link_in(url, None).await
}

/// A named browser is part of the user's request. Never silently switch browsers.
pub async fn launch_link_in(url: &str, browser: Option<&str>) -> Result<()> {
    use objc2_app_kit::{NSRunningApplication, NSWorkspaceOpenConfiguration};
    use objc2_foundation::NSError;

    if !url.starts_with("https://") {
        bail!("Direct links require HTTPS");
    }
    let (tx, mut rx) = tokio::sync::mpsc::channel(1);
    autoreleasepool(|_| -> Result<()> {
        let target = NSURL::URLWithString(&NSString::from_str(url))
            .context("Invalid web address")?;
        let completion = block2::RcBlock::new(move |app: *mut NSRunningApplication, error: *mut NSError| {
            let _ = tx.try_send(error.is_null() && !app.is_null());
        });
        let workspace = NSWorkspace::sharedWorkspace();
        let config = NSWorkspaceOpenConfiguration::configuration();
        if let Some(browser) = browser {
            let id = bundle_id(browser).context("Unrecognized browser")?;
            let app = workspace.URLForApplicationWithBundleIdentifier(&NSString::from_str(id))
                .with_context(|| format!("{browser} is not installed"))?;
            workspace.openURLs_withApplicationAtURL_configuration_completionHandler(
                &objc2_foundation::NSArray::from_retained_slice(&[target]),
                &app, &config, Some(&completion),
            );
        } else {
            workspace.openURL_configuration_completionHandler(&target, &config, Some(&completion));
        }
        Ok(())
    })?;
    match tokio::time::timeout(Duration::from_secs(10), rx.recv()).await {
        Ok(Some(true)) => Ok(()),
        Ok(Some(false)) => bail!("macOS could not open the link"),
        _ => bail!("macOS did not confirm the link opened"),
    }
}

fn bundle_id(app: &str) -> Option<&'static str> {
    Some(match app {
        "Calculator" => "com.apple.calculator",
        "Safari" => "com.apple.Safari",
        "Finder" => "com.apple.finder",
        "Mail" => "com.apple.mail",
        "Notes" => "com.apple.Notes",
        "Messages" => "com.apple.MobileSMS",
        "Calendar" => "com.apple.iCal",
        "Reminders" => "com.apple.reminders",
        "Music" => "com.apple.Music",
        "Photos" => "com.apple.Photos",
        "Maps" => "com.apple.Maps",
        "FaceTime" => "com.apple.FaceTime",
        "Contacts" => "com.apple.AddressBook",
        "Preview" => "com.apple.Preview",
        "TextEdit" => "com.apple.TextEdit",
        "Terminal" => "com.apple.Terminal",
        "System Settings" => "com.apple.systempreferences",
        "App Store" => "com.apple.AppStore",
        "Activity Monitor" => "com.apple.ActivityMonitor",
        "Xcode" => "com.apple.dt.Xcode",
        "Google Chrome" => "com.google.Chrome",
        "Firefox" => "org.mozilla.firefox",
        "Arc" => "company.thebrowser.Browser",
        "Brave Browser" => "com.brave.Browser",
        "Microsoft Edge" => "com.microsoft.edgemac",
        "Visual Studio Code" => "com.microsoft.VSCode",
        "Slack" => "com.tinyspeck.slackmacgap",
        "Discord" => "com.hnc.Discord",
        "Spotify" => "com.spotify.client",
        "Zoom" => "us.zoom.xos",
        "Notion" => "notion.id",
        _ => return None,
    })
}

fn is_browser_app_line(line: &str) -> bool {
    let lower = line.to_lowercase();
    BROWSER_NAMES
        .iter()
        .any(|name| lower.contains(&format!("\"{}\"", name.to_lowercase())))
}

fn wait_for_url_frontmost(before: Option<&str>, timeout: Duration) {
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        if let Some(current) = front_app_line() {
            let changed = before.map(|prev| prev != current).unwrap_or(false);
            if changed || is_browser_app_line(&current) {
                std::thread::sleep(Duration::from_millis(250));
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

/// `open -a` returns before a cold-launched app is in front, so keys typed
/// right after it land in the previous app. Poll until the app leads.
fn wait_until_frontmost(app: &str, timeout: Duration) {
    let wanted = format!("\"{}\"", app.trim().to_lowercase());
    let started = std::time::Instant::now();
    while started.elapsed() < timeout {
        if front_app_line().is_some_and(|line| line.to_lowercase().contains(&wanted)) {
            // Give the new window a moment to take keyboard focus.
            std::thread::sleep(Duration::from_millis(250));
            return;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
}

fn front_app_line() -> Option<String> {
    autoreleasepool(|_| {
        let app = NSWorkspace::sharedWorkspace().frontmostApplication()?;
        // Preserve the quoted exact-name match used for focus checks.
        Some(format!("\"{}\"", app.localizedName()?))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn executor_uses_shared_screen_bounds() {
        let screen = MacScreen::new();
        let shared = screen.shared_bounds();
        let expected = DisplayBounds {
            origin_x: 100.0,
            origin_y: 50.0,
            width: 1920.0,
            height: 1080.0,
        };
        *shared.lock().unwrap() = Some(expected);

        let exec = MacExecutor::with_screen(&screen);
        assert_eq!(exec.current_display_bounds(), expected);

        let frame = Frame {
            image: Vec::new(),
            media_type: "image/jpeg".to_string(),
            width: 1440,
            height: 810,
            ui: None,
        };
        let pt = exec.frame_px_to_point(720, 405, &frame).unwrap();
        assert!((pt.x - 1060.0).abs() < 1e-6);
        assert!((pt.y - 590.0).abs() < 1e-6);
    }

    struct FakeAx {
        press_result: bool,
        secure: bool,
    }

    #[async_trait]
    impl AxClient for FakeAx {
        async fn press(&self, _id: u32) -> Result<bool> {
            Ok(self.press_result)
        }

        async fn focused_is_secure(&self) -> Result<bool> {
            Ok(self.secure)
        }
    }

    fn dummy_frame() -> Frame {
        Frame {
            image: Vec::new(),
            media_type: "image/jpeg".to_string(),
            width: 1280,
            height: 800,
            ui: None,
        }
    }

    #[tokio::test]
    async fn press_fallback_picks_element_centre_when_ax_returns_false() {
        let clicked: Arc<Mutex<Vec<CGPoint>>> = Arc::new(Mutex::new(Vec::new()));
        let clicked_clone = Arc::clone(&clicked);

        let mut elements = HashMap::new();
        elements.insert(
            7,
            ElementRect {
                x: 200.0,
                y: 100.0,
                w: 80.0,
                h: 40.0,
            },
        );

        let exec = MacExecutor::with_fake_ax(
            Some(Arc::new(FakeAx {
                press_result: false,
                secure: false,
            })),
            elements,
            Arc::new(move |pt| {
                clicked_clone.lock().unwrap().push(pt);
                Ok(())
            }),
        );

        exec.run(&Command::Press { id: 7 }, &dummy_frame())
            .await
            .expect("press fallback should succeed");

        let pts = clicked.lock().unwrap();
        assert_eq!(pts.len(), 1);
        assert!((pts[0].x - 240.0).abs() < 1e-6);
        assert!((pts[0].y - 120.0).abs() < 1e-6);
    }

    #[tokio::test]
    async fn press_fallback_picks_element_centre_when_ax_unavailable() {
        let clicked: Arc<Mutex<Vec<CGPoint>>> = Arc::new(Mutex::new(Vec::new()));
        let clicked_clone = Arc::clone(&clicked);

        let mut elements = HashMap::new();
        elements.insert(
            3,
            ElementRect {
                x: 50.0,
                y: 60.0,
                w: 100.0,
                h: 30.0,
            },
        );

        let exec = MacExecutor::with_fake_ax(
            None,
            elements,
            Arc::new(move |pt| {
                clicked_clone.lock().unwrap().push(pt);
                Ok(())
            }),
        );

        exec.run(&Command::Press { id: 3 }, &dummy_frame())
            .await
            .expect("press without ax should click element centre");

        {
            let pts = clicked.lock().unwrap();
            assert_eq!(pts.len(), 1);
            assert!((pts[0].x - 100.0).abs() < 1e-6);
            assert!((pts[0].y - 75.0).abs() < 1e-6);
        }

        let err = exec
            .run(&Command::Press { id: 999 }, &dummy_frame())
            .await
            .expect_err("unknown id should error");
        assert!(err.to_string().contains("unknown UI element id 999"));
    }

    #[tokio::test]
    async fn type_refuses_when_focused_field_is_secure() {
        let exec = MacExecutor::with_fake_ax(
            Some(Arc::new(FakeAx {
                press_result: true,
                secure: true,
            })),
            HashMap::new(),
            Arc::new(|_| Ok(())),
        );

        let err = exec
            .run(
                &Command::Type {
                    text: "hunter2".to_string(),
                },
                &dummy_frame(),
            )
            .await
            .expect_err("typing into secure field must be refused");

        assert_eq!(err.to_string(), PASSWORD_REFUSAL_MSG);
    }
}


#[cfg(test)]
#[path = "../../../tests/tab_owner.rs"]
mod tab_owner;
