use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use anyhow::{anyhow, bail, Context};
use async_trait::async_trait;
use core_foundation_sys::array::{CFArrayGetCount, CFArrayGetValueAtIndex, CFArrayRef};
use core_foundation_sys::base::{CFRelease, CFTypeRef};
use core_foundation_sys::dictionary::{CFDictionaryGetValue, CFDictionaryRef};
use core_foundation_sys::number::{kCFNumberSInt32Type, CFNumberGetValue, CFNumberRef};
use core_foundation_sys::string::CFStringRef;
use core_graphics::display::{CGDisplay, CGRect};
use image::codecs::jpeg::JpegEncoder;
use image::imageops::{resize, FilterType};
use image::{ExtendedColorType, RgbaImage};
use updraft_brain::{Frame, Screen};

/// Maximum length of the longer edge of a captured screenshot, in pixels.
pub const MAX_LONG_EDGE: u32 = 1280;

/// JPEG quality used for captured screenshots.
pub const JPEG_QUALITY: u8 = 70;

/// Media type of encoded screenshot frames.
pub const FRAME_MEDIA_TYPE: &str = "image/jpeg";

/// `kCGWindowListOptionOnScreenOnly` from `<CoreGraphics/CGWindow.h>`.
const K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY: u32 = 1 << 0;
/// `kCGWindowListExcludeDesktopElements` from `<CoreGraphics/CGWindow.h>`.
const K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS: u32 = 1 << 4;
/// `kCGNullWindowID` from `<CoreGraphics/CGWindow.h>`.
const K_CG_NULL_WINDOW_ID: u32 = 0;

#[link(name = "CoreGraphics", kind = "framework")]
extern "C" {
    static kCGWindowLayer: CFStringRef;
    static kCGWindowOwnerPID: CFStringRef;
    static kCGWindowName: CFStringRef;
    fn CGWindowListCopyWindowInfo(option: u32, relative_to_window: u32) -> CFArrayRef;
}

/// Minimal window metadata needed to detect blind captures.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WindowMeta {
    pub layer: i32,
    pub owner_pid: i32,
    pub has_name: bool,
}

/// Returns `true` when there is at least one on-screen layer-0 window owned by another process
/// and none of them exposes `kCGWindowName`. When Screen Recording is denied, macOS still returns
/// other apps' layer and PID but redacts `kCGWindowName`; an empty desktop (zero other-app
/// layer-0 windows) is not suspicious.
pub fn is_capture_suspicious(windows: &[WindowMeta], self_pid: i32) -> bool {
    let mut other_app_count = 0usize;
    for w in windows {
        if w.layer == 0 && w.owner_pid != self_pid {
            other_app_count += 1;
            if w.has_name {
                return false;
            }
        }
    }
    other_app_count > 0
}

struct OwnedCFArray(CFArrayRef);

impl Drop for OwnedCFArray {
    fn drop(&mut self) {
        // SAFETY: `OwnedCFArray` is only constructed from a non-null owned `CFArrayRef`
        // returned by `CGWindowListCopyWindowInfo`.
        unsafe {
            CFRelease(self.0 as CFTypeRef);
        }
    }
}

fn cf_dict_get_i32(dict: CFDictionaryRef, key: CFStringRef) -> Option<i32> {
    // SAFETY: `dict` is a valid non-null `CFDictionaryRef` and `key` is a valid `CFStringRef`
    // framework constant. `CFDictionaryGetValue` returns a borrowed pointer (or NULL).
    unsafe {
        let val = CFDictionaryGetValue(dict, key as *const c_void);
        if val.is_null() {
            return None;
        }
        let mut out: i32 = 0;
        let ok = CFNumberGetValue(
            val as CFNumberRef,
            kCFNumberSInt32Type,
            (&mut out as *mut i32).cast::<c_void>(),
        );
        if ok {
            Some(out)
        } else {
            None
        }
    }
}

fn cf_dict_has_key(dict: CFDictionaryRef, key: CFStringRef) -> bool {
    // SAFETY: `dict` is a valid non-null `CFDictionaryRef` and `key` is a valid `CFStringRef`
    // framework constant. `CFDictionaryGetValue` returns a borrowed pointer (or NULL if absent).
    unsafe { !CFDictionaryGetValue(dict, key as *const c_void).is_null() }
}

/// Queries macOS via `CGWindowListCopyWindowInfo` and returns whether on-screen layer-0 windows
/// from other processes have `kCGWindowName` redacted. Returns `None` if the OS query fails.
fn query_capture_suspicious() -> Option<bool> {
    let self_pid = std::process::id() as i32;
    let options =
        K_CG_WINDOW_LIST_OPTION_ON_SCREEN_ONLY | K_CG_WINDOW_LIST_EXCLUDE_DESKTOP_ELEMENTS;

    // SAFETY: `CGWindowListCopyWindowInfo` returns an owned `CFArrayRef` of `CFDictionaryRef`
    // entries (or NULL on failure). `OwnedCFArray` releases it on drop; borrowed element/value
    // pointers are never released.
    unsafe {
        let raw = CGWindowListCopyWindowInfo(options, K_CG_NULL_WINDOW_ID);
        if raw.is_null() {
            return None;
        }
        let list = OwnedCFArray(raw);

        let count = CFArrayGetCount(list.0);
        let mut windows = Vec::with_capacity(count.max(0) as usize);
        for idx in 0..count {
            let entry = CFArrayGetValueAtIndex(list.0, idx) as CFDictionaryRef;
            if entry.is_null() {
                continue;
            }
            if let (Some(layer), Some(owner_pid)) = (
                cf_dict_get_i32(entry, kCGWindowLayer),
                cf_dict_get_i32(entry, kCGWindowOwnerPID),
            ) {
                let has_name = cf_dict_has_key(entry, kCGWindowName);
                windows.push(WindowMeta {
                    layer,
                    owner_pid,
                    has_name,
                });
            }
        }

        Some(is_capture_suspicious(&windows, self_pid))
    }
}

/// Display bounding rectangle in macOS screen points (origin + size).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DisplayBounds {
    pub origin_x: f64,
    pub origin_y: f64,
    pub width: f64,
    pub height: f64,
}

impl From<CGRect> for DisplayBounds {
    fn from(rect: CGRect) -> Self {
        Self {
            origin_x: rect.origin.x,
            origin_y: rect.origin.y,
            width: rect.size.width,
            height: rect.size.height,
        }
    }
}

/// Compute downscaled pixel dimensions so the long edge is at most `max_long_edge`,
/// preserving aspect ratio and never upscaling.
pub fn downscale_dimensions(width: u32, height: u32, max_long_edge: u32) -> (u32, u32) {
    if width == 0 || height == 0 || max_long_edge == 0 {
        return (width, height);
    }
    let long = width.max(height);
    if long <= max_long_edge {
        return (width, height);
    }
    let scale = f64::from(max_long_edge) / f64::from(long);
    if width >= height {
        let new_h = ((f64::from(height) * scale).round() as u32).max(1);
        (max_long_edge, new_h)
    } else {
        let new_w = ((f64::from(width) * scale).round() as u32).max(1);
        (new_w, max_long_edge)
    }
}

/// Map screenshot pixel coordinates `(px_x, px_y)` to macOS display point coordinates,
/// accounting for the display's origin and point dimensions.
pub fn map_px_to_pt(
    px_x: i32,
    px_y: i32,
    frame_w: u32,
    frame_h: u32,
    bounds: DisplayBounds,
) -> anyhow::Result<(f64, f64)> {
    if frame_w == 0 || frame_h == 0 {
        bail!("frame dimensions must be non-zero (got {frame_w}x{frame_h})");
    }
    if !bounds.origin_x.is_finite() || !bounds.origin_y.is_finite() {
        bail!(
            "display origin must be finite (got {}, {})",
            bounds.origin_x,
            bounds.origin_y
        );
    }
    if !bounds.width.is_finite()
        || !bounds.height.is_finite()
        || bounds.width <= 0.0
        || bounds.height <= 0.0
    {
        bail!(
            "display point dimensions must be finite and positive (got {}x{})",
            bounds.width,
            bounds.height
        );
    }
    let pt_x = bounds.origin_x + f64::from(px_x) * (bounds.width / f64::from(frame_w));
    let pt_y = bounds.origin_y + f64::from(px_y) * (bounds.height / f64::from(frame_h));
    Ok((pt_x, pt_y))
}

/// Query the main display's full bounds (origin + size) in macOS screen points.
pub(crate) fn main_display_bounds() -> DisplayBounds {
    DisplayBounds::from(CGDisplay::main().bounds())
}

/// Captures the main macOS display, downscaled so the long edge is at most 1280 px.
#[derive(Debug, Default)]
pub struct MacScreen {
    last_display_bounds: Arc<Mutex<Option<DisplayBounds>>>,
    last_capture_suspicious: Arc<AtomicBool>,
}

impl MacScreen {
    pub fn new() -> Self {
        Self {
            last_display_bounds: Arc::new(Mutex::new(None)),
            last_capture_suspicious: Arc::new(AtomicBool::new(false)),
        }
    }

    /// Returns the main display's bounds in macOS points as observed on the most recent capture,
    /// falling back to a live query if no capture has been taken yet.
    pub fn display_bounds(&self) -> DisplayBounds {
        if let Ok(guard) = self.last_display_bounds.lock() {
            if let Some(bounds) = *guard {
                return bounds;
            }
        }
        main_display_bounds()
    }

    /// Returns `true` if the most recent capture observed on-screen layer-0 windows from other
    /// processes with all `kCGWindowName` keys redacted (a signal that Screen Recording is denied).
    pub fn last_capture_suspicious(&self) -> bool {
        self.last_capture_suspicious.load(Ordering::Acquire)
    }

    /// Share the recorded display bounds handle with a [`crate::MacExecutor`].
    pub(crate) fn shared_bounds(&self) -> Arc<Mutex<Option<DisplayBounds>>> {
        Arc::clone(&self.last_display_bounds)
    }
}

#[async_trait]
impl Screen for MacScreen {
    async fn capture(&self) -> anyhow::Result<Frame> {
        let (frame, display_bounds, suspicious) = tokio::task::spawn_blocking(capture_main_display)
            .await
            .context("screen capture task panicked")??;

        if let Ok(mut guard) = self.last_display_bounds.lock() {
            *guard = Some(display_bounds);
        }
        self.last_capture_suspicious
            .store(suspicious, Ordering::Release);

        Ok(frame)
    }
}

fn encode_rgba_as_jpeg(img: &RgbaImage, quality: u8) -> anyhow::Result<Vec<u8>> {
    let (w, h) = img.dimensions();
    let mut rgb = Vec::with_capacity((w as usize) * (h as usize) * 3);
    for px in img.as_raw().as_chunks::<4>().0 {
        rgb.extend_from_slice(&px[..3]);
    }
    let mut jpeg = Vec::new();
    let mut encoder = JpegEncoder::new_with_quality(&mut jpeg, quality);
    encoder
        .encode(&rgb, w, h, ExtendedColorType::Rgb8)
        .context("failed to encode screenshot as JPEG")?;
    Ok(jpeg)
}

fn capture_main_display() -> anyhow::Result<(Frame, DisplayBounds, bool)> {
    let display_bounds = main_display_bounds();
    let suspicious = query_capture_suspicious().unwrap_or(false);

    let monitors = xcap::Monitor::all().context("failed to enumerate displays")?;
    let primary = monitors
        .into_iter()
        .find(|m| m.is_primary().unwrap_or(false))
        .ok_or_else(|| {
            anyhow!(
                "Your Mac's screen is locked or the display is asleep. Unlock it and try again."
            )
        })?;

    let raw_image = primary
        .capture_image()
        .context("failed to capture main display (check Screen Recording permission)")?;

    let (src_w, src_h) = raw_image.dimensions();
    let (dst_w, dst_h) = downscale_dimensions(src_w, src_h, MAX_LONG_EDGE);

    let final_image = if dst_w != src_w || dst_h != src_h {
        resize(&raw_image, dst_w, dst_h, FilterType::Triangle)
    } else {
        raw_image
    };

    let image = encode_rgba_as_jpeg(&final_image, JPEG_QUALITY)?;

    Ok((
        Frame {
            image,
            media_type: FRAME_MEDIA_TYPE.to_string(),
            width: dst_w,
            height: dst_h,
            ui: None,
        },
        display_bounds,
        suspicious,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn downscale_preserves_small_images() {
        assert_eq!(downscale_dimensions(1280, 800, 1440), (1280, 800));
        assert_eq!(downscale_dimensions(1440, 900, 1440), (1440, 900));
        assert_eq!(downscale_dimensions(800, 1440, 1440), (800, 1440));
    }

    #[test]
    fn downscale_landscape_retina() {
        // 16" MacBook Pro Retina: 3456 x 2234 -> long edge 1440
        let (w, h) = downscale_dimensions(3456, 2234, 1440);
        assert_eq!(w, 1440);
        assert_eq!(h, 931);
        assert!(w.max(h) <= 1440);
    }

    #[test]
    fn downscale_4k_and_5k() {
        assert_eq!(downscale_dimensions(3840, 2160, 1440), (1440, 810));
        assert_eq!(downscale_dimensions(5120, 2880, 1440), (1440, 810));
    }

    #[test]
    fn downscale_portrait() {
        let (w, h) = downscale_dimensions(1800, 3200, 1440);
        assert_eq!(h, 1440);
        assert_eq!(w, 810);
    }

    #[test]
    fn downscale_handles_zero_and_extreme_aspect() {
        assert_eq!(downscale_dimensions(0, 100, 1440), (0, 100));
        assert_eq!(downscale_dimensions(10000, 1, 1440), (1440, 1));
    }

    #[test]
    fn px_to_pt_maps_corners_and_center() {
        let bounds = DisplayBounds {
            origin_x: 0.0,
            origin_y: 0.0,
            width: 1728.0,
            height: 1117.0,
        };
        let (x0, y0) = map_px_to_pt(0, 0, 1440, 931, bounds).unwrap();
        assert!((x0 - 0.0).abs() < 1e-6);
        assert!((y0 - 0.0).abs() < 1e-6);

        let even_bounds = DisplayBounds {
            origin_x: 0.0,
            origin_y: 0.0,
            width: 1728.0,
            height: 1116.0,
        };
        let (xc, yc) = map_px_to_pt(720, 465, 1440, 930, even_bounds).unwrap();
        assert!((xc - 864.0).abs() < 1e-6);
        assert!((yc - 558.0).abs() < 1e-6);

        let (xm, ym) = map_px_to_pt(1440, 931, 1440, 931, bounds).unwrap();
        assert!((xm - 1728.0).abs() < 1e-6);
        assert!((ym - 1117.0).abs() < 1e-6);
    }

    #[test]
    fn px_to_pt_respects_non_zero_display_origin() {
        let bounds = DisplayBounds {
            origin_x: -1920.0,
            origin_y: 120.0,
            width: 1920.0,
            height: 1080.0,
        };
        let (x0, y0) = map_px_to_pt(0, 0, 1440, 810, bounds).unwrap();
        assert!((x0 - (-1920.0)).abs() < 1e-6);
        assert!((y0 - 120.0).abs() < 1e-6);

        let (xc, yc) = map_px_to_pt(720, 405, 1440, 810, bounds).unwrap();
        assert!((xc - (-960.0)).abs() < 1e-6);
        assert!((yc - 660.0).abs() < 1e-6);

        let (xm, ym) = map_px_to_pt(1440, 810, 1440, 810, bounds).unwrap();
        assert!((xm - 0.0).abs() < 1e-6);
        assert!((ym - 1200.0).abs() < 1e-6);
    }

    #[test]
    fn px_to_pt_rejects_zero_dimensions() {
        let valid = DisplayBounds {
            origin_x: 0.0,
            origin_y: 0.0,
            width: 1440.0,
            height: 900.0,
        };
        let zero_w = DisplayBounds {
            origin_x: 0.0,
            origin_y: 0.0,
            width: 0.0,
            height: 900.0,
        };
        assert!(map_px_to_pt(10, 10, 0, 900, valid).is_err());
        assert!(map_px_to_pt(10, 10, 1440, 0, valid).is_err());
        assert!(map_px_to_pt(10, 10, 1440, 900, zero_w).is_err());

        let nan_w = DisplayBounds {
            width: f64::NAN,
            ..valid
        };
        let inf_h = DisplayBounds {
            height: f64::INFINITY,
            ..valid
        };
        let nan_origin = DisplayBounds {
            origin_x: f64::NAN,
            ..valid
        };
        assert!(map_px_to_pt(10, 10, 1440, 900, nan_w).is_err());
        assert!(map_px_to_pt(10, 10, 1440, 900, inf_h).is_err());
        assert!(map_px_to_pt(10, 10, 1440, 900, nan_origin).is_err());
    }

    #[test]
    fn capture_is_not_suspicious_when_any_other_app_layer0_window_has_name() {
        let self_pid = 4242;
        let windows = [
            // Own window on layer 0 -> ignored
            WindowMeta {
                layer: 0,
                owner_pid: self_pid,
                has_name: false,
            },
            // Another app's layer-0 window without a name
            WindowMeta {
                layer: 0,
                owner_pid: 500,
                has_name: false,
            },
            // Another app's layer-0 window WITH kCGWindowName -> Screen Recording is granted
            WindowMeta {
                layer: 0,
                owner_pid: 600,
                has_name: true,
            },
        ];

        assert!(!is_capture_suspicious(&windows, self_pid));
    }

    #[test]
    fn capture_is_suspicious_when_other_app_layer0_windows_exist_but_none_have_name() {
        let self_pid = 4242;
        let windows = [
            // Own window with a name -> ignored
            WindowMeta {
                layer: 0,
                owner_pid: self_pid,
                has_name: true,
            },
            // Non-zero layer window with a name -> ignored
            WindowMeta {
                layer: 25,
                owner_pid: 100,
                has_name: true,
            },
            // Other apps' layer-0 windows all have kCGWindowName redacted -> blind capture
            WindowMeta {
                layer: 0,
                owner_pid: 500,
                has_name: false,
            },
            WindowMeta {
                layer: 0,
                owner_pid: 600,
                has_name: false,
            },
        ];

        assert!(is_capture_suspicious(&windows, self_pid));
    }

    #[test]
    fn capture_is_not_suspicious_on_empty_desktop() {
        let self_pid = 4242;
        let only_self_and_system = [
            WindowMeta {
                layer: 0,
                owner_pid: self_pid,
                has_name: false,
            },
            WindowMeta {
                layer: 25,
                owner_pid: 100,
                has_name: false,
            },
            WindowMeta {
                layer: -2147483623,
                owner_pid: 102,
                has_name: false,
            },
        ];

        assert!(!is_capture_suspicious(&only_self_and_system, self_pid));
        assert!(!is_capture_suspicious(&[], self_pid));
    }

    #[test]
    fn max_long_edge_is_1280() {
        assert_eq!(MAX_LONG_EDGE, 1280);
        let (w, h) = downscale_dimensions(3456, 2234, MAX_LONG_EDGE);
        assert_eq!(w, 1280);
        assert!(w.max(h) <= 1280);
    }

    #[test]
    fn encode_rgba_as_jpeg_produces_valid_jpeg() {
        let mut img = RgbaImage::new(64, 48);
        for (x, y, px) in img.enumerate_pixels_mut() {
            *px = image::Rgba([(x * 4) as u8, (y * 5) as u8, 128, 255]);
        }

        let bytes = encode_rgba_as_jpeg(&img, JPEG_QUALITY).unwrap();
        assert!(bytes.len() >= 4, "JPEG output unexpectedly small");
        assert_eq!(&bytes[..3], &[0xFF, 0xD8, 0xFF], "missing JPEG SOI marker");
        assert_eq!(
            &bytes[bytes.len() - 2..],
            &[0xFF, 0xD9],
            "missing JPEG EOI marker"
        );

        let decoded = image::load_from_memory_with_format(&bytes, image::ImageFormat::Jpeg)
            .expect("encoded bytes should decode as valid JPEG");
        assert_eq!(decoded.width(), 64);
        assert_eq!(decoded.height(), 48);
    }
}
