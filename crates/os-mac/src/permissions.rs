use std::ffi::c_void;
use std::process::Command;
use std::ptr;
use std::thread;

use core_foundation_sys::base::{kCFAllocatorDefault, CFRelease};
use core_foundation_sys::dictionary::{
    kCFTypeDictionaryKeyCallBacks, kCFTypeDictionaryValueCallBacks, CFDictionaryCreate,
    CFDictionaryRef,
};
use core_foundation_sys::number::kCFBooleanTrue;
use core_foundation_sys::string::CFStringRef;
use serde::{Deserialize, Serialize};

/// macOS System Settings privacy panes relevant to Updraft.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Pane {
    ScreenRecording,
    Accessibility,
    InputMonitoring,
    Microphone,
    SpeechRecognition,
}

/// `kIOHIDRequestTypeListenEvent` from `<IOKit/hidsystem/IOHIDLib.h>`.
const K_IOHID_REQUEST_TYPE_LISTEN_EVENT: u32 = 1;
/// `kIOHIDAccessTypeGranted` from `<IOKit/hidsystem/IOHIDLib.h>`.
const K_IOHID_ACCESS_TYPE_GRANTED: u32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    fn CGPreflightScreenCaptureAccess() -> bool;
    fn CGRequestScreenCaptureAccess() -> bool;
}

#[link(name = "ApplicationServices", kind = "framework")]
extern "C" {
    static kAXTrustedCheckOptionPrompt: CFStringRef;
    // Returns Apple `Boolean` (`unsigned char` / `u8`), not C `_Bool`.
    fn AXIsProcessTrustedWithOptions(options: CFDictionaryRef) -> u8;
}

#[link(name = "IOKit", kind = "framework")]
extern "C" {
    fn IOHIDCheckAccess(request_type: u32) -> u32;
    fn IOHIDRequestAccess(request_type: u32) -> bool;
}

/// Returns `true` if Screen Recording permission is currently granted.
pub fn screen_recording() -> bool {
    // SAFETY: `CGPreflightScreenCaptureAccess` takes no arguments and is safe to call from any thread.
    unsafe { CGPreflightScreenCaptureAccess() }
}

/// Prompts the user for Screen Recording permission if not yet granted.
pub fn request_screen_recording() {
    // SAFETY: `CGRequestScreenCaptureAccess` takes no arguments and triggers the macOS permission prompt.
    let _ = unsafe { CGRequestScreenCaptureAccess() };
}

/// Returns `true` if Accessibility permission is currently granted (without prompting).
pub fn accessibility() -> bool {
    // SAFETY: Passing NULL to `AXIsProcessTrustedWithOptions` checks trust without showing a prompt.
    unsafe { AXIsProcessTrustedWithOptions(ptr::null()) != 0 }
}

/// Prompts the user for Accessibility permission via the macOS system dialog.
pub fn request_accessibility() {
    // SAFETY: We construct a 1-entry CFDictionary mapping `kAXTrustedCheckOptionPrompt` to
    // `kCFBooleanTrue` using standard CoreFoundation callbacks, pass it to
    // `AXIsProcessTrustedWithOptions`, and release the dictionary immediately afterward.
    unsafe {
        let keys: [*const c_void; 1] = [kAXTrustedCheckOptionPrompt as *const c_void];
        let values: [*const c_void; 1] = [kCFBooleanTrue as *const c_void];
        let dict = CFDictionaryCreate(
            kCFAllocatorDefault,
            keys.as_ptr(),
            values.as_ptr(),
            1,
            &kCFTypeDictionaryKeyCallBacks,
            &kCFTypeDictionaryValueCallBacks,
        );
        if !dict.is_null() {
            let _ = AXIsProcessTrustedWithOptions(dict);
            CFRelease(dict as *const c_void);
        }
    }
}

/// Returns `true` if Input Monitoring permission is currently granted.
pub fn input_monitoring() -> bool {
    // SAFETY: `IOHIDCheckAccess` is a pure C query taking a scalar `IOHIDRequestType` constant.
    unsafe { IOHIDCheckAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) == K_IOHID_ACCESS_TYPE_GRANTED }
}

/// Prompts the user for Input Monitoring permission if not yet granted.
pub fn request_input_monitoring() {
    // SAFETY: `IOHIDRequestAccess` takes a scalar `IOHIDRequestType` constant and triggers the macOS prompt.
    let _ = unsafe { IOHIDRequestAccess(K_IOHID_REQUEST_TYPE_LISTEN_EVENT) };
}

/// Returns the `x-apple.systempreferences` deep-link URL for a given privacy pane.
pub fn settings_url(pane: Pane) -> &'static str {
    match pane {
        Pane::ScreenRecording => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ScreenCapture"
        }
        Pane::Accessibility => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility"
        }
        Pane::InputMonitoring => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_ListenEvent"
        }
        Pane::Microphone => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_Microphone"
        }
        Pane::SpeechRecognition => {
            "x-apple.systempreferences:com.apple.preference.security?Privacy_SpeechRecognition"
        }
    }
}

/// Opens the corresponding macOS System Settings privacy pane via `/usr/bin/open`.
pub fn open_settings(pane: Pane) {
    let url = settings_url(pane);
    match Command::new("/usr/bin/open").arg(url).spawn() {
        Ok(mut child) => {
            let _ = thread::Builder::new()
                .name("updraft-open-settings".to_string())
                .spawn(move || {
                    let _ = child.wait();
                });
        }
        Err(err) => {
            tracing::warn!("failed to open System Settings pane {pane:?} ({url}): {err}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn settings_urls_cover_all_panes() {
        let panes = [
            (Pane::ScreenRecording, "Privacy_ScreenCapture"),
            (Pane::Accessibility, "Privacy_Accessibility"),
            (Pane::InputMonitoring, "Privacy_ListenEvent"),
            (Pane::Microphone, "Privacy_Microphone"),
            (Pane::SpeechRecognition, "Privacy_SpeechRecognition"),
        ];
        for (pane, suffix) in panes {
            let url = settings_url(pane);
            assert!(url.starts_with("x-apple.systempreferences:com.apple.preference.security?"));
            assert!(url.ends_with(suffix));
        }
    }
}
