use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use async_trait::async_trait;
use serde::Deserialize;
use serde_json::{json, Value};
use updraft_brain::{Frame, Screen};
use updraft_helper_client::{find_helper, HelperProcess};

use crate::screen::{DisplayBounds, MacScreen, FRAME_MEDIA_TYPE, MAX_LONG_EDGE};

static NEXT_SENSOR_ID: AtomicU64 = AtomicU64::new(1);

const SCREEN_HELPER_NAME: &str = "updraft-screen";
const AX_HELPER_NAME: &str = "updraft-ax";
const FRAME_REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
const SNAPSHOT_REQUEST_TIMEOUT: Duration = Duration::from_millis(1500);
const AX_ACTION_TIMEOUT: Duration = Duration::from_secs(2);
const AX_FOCUSED_TIMEOUT: Duration = Duration::from_millis(500);
const SETTLE_QUIET_MS: u64 = 250;
const FALLBACK_SETTLE_MAX: Duration = Duration::from_millis(350);

/// Bounding rectangle of a UI element in global macOS screen points (top-left origin).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ElementRect {
    pub x: f64,
    pub y: f64,
    pub w: f64,
    pub h: f64,
}

impl ElementRect {
    /// Returns the centre point `(cx, cy)` of this element in global screen points.
    pub fn center(&self) -> (f64, f64) {
        (self.x + self.w / 2.0, self.y + self.h / 2.0)
    }
}

fn deserialize_null_default<'de, D, T>(deserializer: D) -> std::result::Result<T, D::Error>
where
    T: Default + Deserialize<'de>,
    D: serde::Deserializer<'de>,
{
    Ok(Option::<T>::deserialize(deserializer)?.unwrap_or_default())
}

#[derive(Debug, Clone, Deserialize)]
pub struct AxFocused {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub role: String,
    #[serde(default)]
    pub subrole: Option<String>,
    #[serde(default)]
    pub label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub secure: bool,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AxElement {
    pub id: u32,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub role: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub label: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub value: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub x: f64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub y: f64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub w: f64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub h: f64,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AxSnapshot {
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub app: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub bundle: String,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub pid: i64,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub window_title: String,
    #[serde(default)]
    pub focused: Option<AxFocused>,
    #[serde(default, deserialize_with = "deserialize_null_default")]
    pub elements: Vec<AxElement>,
}

/// Render an [`AxSnapshot`] into the compact text list passed to the model.
///
/// Format:
/// - First line: `App: <app> - <window_title>; focused: <role>`
/// - Element lines: `N role "label" [value]` (omitting `[value]` when empty).
///
/// Element coordinates are never shown to the model.
pub fn render_snapshot_ui(snapshot: &AxSnapshot) -> String {
    let app = if snapshot.app.trim().is_empty() {
        "Unknown"
    } else {
        snapshot.app.trim()
    };
    let window_title = sanitize_inline(&snapshot.window_title);
    let focused_role = snapshot
        .focused
        .as_ref()
        .map(|f| f.role.trim())
        .filter(|r| !r.is_empty())
        .unwrap_or("none");

    let mut out = if window_title.is_empty() {
        format!("App: {app}; focused: {focused_role}")
    } else {
        format!("App: {app} - {window_title}; focused: {focused_role}")
    };

    for el in &snapshot.elements {
        let label = sanitize_inline(&el.label).replace('"', "\\\"");
        let value = sanitize_inline(&el.value);
        out.push('\n');
        if value.is_empty() {
            out.push_str(&format!("{} {} \"{}\"", el.id, el.role, label));
        } else {
            out.push_str(&format!("{} {} \"{}\" [{}]", el.id, el.role, label, value));
        }
    }

    out
}

/// Parse a `snapshot` JSON response from `updraft-ax` into `(rendered_ui, element_frames)`.
pub fn parse_snapshot_json(val: &Value) -> Result<(String, HashMap<u32, ElementRect>)> {
    let snapshot: AxSnapshot =
        serde_json::from_value(val.clone()).context("failed to parse updraft-ax snapshot JSON")?;
    let ui = render_snapshot_ui(&snapshot);
    let mut elements = HashMap::with_capacity(snapshot.elements.len());
    for el in snapshot.elements {
        elements.insert(
            el.id,
            ElementRect {
                x: el.x,
                y: el.y,
                w: el.w,
                h: el.h,
            },
        );
    }
    Ok((ui, elements))
}

fn sanitize_inline(s: &str) -> String {
    s.replace(['\r', '\n'], " ").trim().to_string()
}

/// Internal seam for `updraft-ax` operations so [`crate::MacExecutor`] can be unit-tested
/// without spawning real Swift helpers.
#[async_trait]
pub(crate) trait AxClient: Send + Sync {
    async fn press(&self, id: u32) -> Result<bool>;
    async fn focused_is_secure(&self) -> Result<bool>;
}

/// Owns the long-lived `updraft-screen` and (optional) `updraft-ax` helper child processes
/// plus the shared display bounds and latest UI element frames.
pub struct LiveSensors {
    screen: Mutex<Option<Arc<HelperProcess>>>,
    ax: Mutex<Option<Arc<HelperProcess>>>,
    display_bounds: Arc<Mutex<Option<DisplayBounds>>>,
    latest_elements: Arc<Mutex<HashMap<u32, ElementRect>>>,
    frame_path: PathBuf,
}

impl Drop for LiveSensors {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.frame_path);
    }
}

impl std::fmt::Debug for LiveSensors {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveSensors")
            .field("frame_path", &self.frame_path)
            .finish_non_exhaustive()
    }
}

impl LiveSensors {
    /// Start `updraft-screen` (required) and `updraft-ax` (optional) helper processes.
    ///
    /// Fails if `updraft-screen` cannot be found or fails to start. If `updraft-ax` is missing
    /// or fails to start, logs a warning and continues with `ax = None`.
    pub async fn start(exclude_bundle: &str) -> Result<Arc<LiveSensors>> {
        let screen_bin = find_helper(SCREEN_HELPER_NAME)
            .ok_or_else(|| anyhow!("{SCREEN_HELPER_NAME} helper binary not found"))?;
        let screen_args = ["--exclude-bundle", exclude_bundle, "--fps", "10"];
        let screen_proc = HelperProcess::spawn(&screen_bin, screen_args)
            .await
            .context("failed to start updraft-screen helper")?;

        let ax_proc = match find_helper(AX_HELPER_NAME) {
            Some(ax_bin) => match HelperProcess::spawn(&ax_bin, std::iter::empty::<&str>()).await {
                Ok(proc) => Some(Arc::new(proc)),
                Err(err) => {
                    tracing::warn!(
                        "updraft-ax failed to start (continuing without UI elements): {err}"
                    );
                    None
                }
            },
            None => {
                tracing::warn!(
                    "{AX_HELPER_NAME} helper binary not found (continuing without UI elements)"
                );
                None
            }
        };

        let instance_id = NEXT_SENSOR_ID.fetch_add(1, Ordering::Relaxed);
        let frame_path = std::env::temp_dir().join(format!(
            "updraft-frame-{}-{}.jpg",
            std::process::id(),
            instance_id
        ));

        Ok(Arc::new(LiveSensors {
            screen: Mutex::new(Some(Arc::new(screen_proc))),
            ax: Mutex::new(ax_proc),
            display_bounds: Arc::new(Mutex::new(None)),
            latest_elements: Arc::new(Mutex::new(HashMap::new())),
            frame_path,
        }))
    }

    /// Shut down both helper processes and remove the temporary frame file.
    pub async fn shutdown(&self) {
        let screen_proc = self.screen.lock().ok().and_then(|mut g| g.take());
        let ax_proc = self.ax.lock().ok().and_then(|mut g| g.take());
        drop(screen_proc);
        drop(ax_proc);
        let _ = tokio::fs::remove_file(&self.frame_path).await;
    }

    pub(crate) fn shared_bounds(&self) -> Arc<Mutex<Option<DisplayBounds>>> {
        Arc::clone(&self.display_bounds)
    }

    pub(crate) fn shared_elements(&self) -> Arc<Mutex<HashMap<u32, ElementRect>>> {
        Arc::clone(&self.latest_elements)
    }

    fn screen_helper(&self) -> Option<Arc<HelperProcess>> {
        self.screen.lock().ok().and_then(|g| g.clone())
    }

    fn ax_helper(&self) -> Option<Arc<HelperProcess>> {
        self.ax.lock().ok().and_then(|g| g.clone())
    }

    fn set_display_bounds(&self, bounds: DisplayBounds) {
        if let Ok(mut guard) = self.display_bounds.lock() {
            *guard = Some(bounds);
        }
    }

    fn set_elements(&self, elements: HashMap<u32, ElementRect>) {
        if let Ok(mut guard) = self.latest_elements.lock() {
            *guard = elements;
        }
    }
}

#[async_trait]
impl AxClient for LiveSensors {
    async fn press(&self, id: u32) -> Result<bool> {
        let Some(ax) = self.ax_helper() else {
            return Ok(false);
        };
        let resp = ax
            .request("press", json!({ "element": id }), AX_ACTION_TIMEOUT)
            .await?;
        Ok(resp
            .get("pressed")
            .and_then(Value::as_bool)
            .unwrap_or(false))
    }

    async fn focused_is_secure(&self) -> Result<bool> {
        let Some(ax) = self.ax_helper() else {
            return Ok(false);
        };
        let resp = ax.request("focused", json!({}), AX_FOCUSED_TIMEOUT).await?;
        Ok(resp.get("secure").and_then(Value::as_bool).unwrap_or(false))
    }
}

/// [`Screen`] implementation backed by [`LiveSensors`] (`updraft-screen` + `updraft-ax`),
/// falling back to xcap [`MacScreen`] if a screen-helper capture fails.
pub struct LiveScreen {
    sensors: Arc<LiveSensors>,
    fallback: MacScreen,
}

impl LiveScreen {
    pub fn new(sensors: Arc<LiveSensors>) -> Self {
        Self {
            sensors,
            fallback: MacScreen::new(),
        }
    }

    async fn capture_via_helper(&self) -> Result<Frame> {
        let helper = self
            .sensors
            .screen_helper()
            .ok_or_else(|| anyhow!("updraft-screen helper is not running"))?;
        let path_str = self
            .sensors
            .frame_path
            .to_str()
            .ok_or_else(|| anyhow!("frame temp path is not valid UTF-8"))?
            .to_string();

        let resp = helper
            .request(
                "frame",
                json!({
                    "path": path_str,
                    "max_edge": MAX_LONG_EDGE,
                    "quality": 0.7,
                }),
                FRAME_REQUEST_TIMEOUT,
            )
            .await?;

        let read_res = tokio::fs::read(&self.sensors.frame_path).await;
        let _ = tokio::fs::remove_file(&self.sensors.frame_path).await;
        let image = read_res.with_context(|| {
            format!(
                "failed to read JPEG frame from `{}`",
                self.sensors.frame_path.display()
            )
        })?;

        if image.is_empty() {
            bail!("updraft-screen wrote an empty JPEG frame");
        }

        let width = resp
            .get("width")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&w| w > 0)
            .ok_or_else(|| anyhow!("updraft-screen frame response missing positive `width`"))?;
        let height = resp
            .get("height")
            .and_then(Value::as_u64)
            .and_then(|v| u32::try_from(v).ok())
            .filter(|&h| h > 0)
            .ok_or_else(|| anyhow!("updraft-screen frame response missing positive `height`"))?;

        let display_x = resp
            .get("display_x_pt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        let display_y = resp
            .get("display_y_pt")
            .and_then(Value::as_f64)
            .unwrap_or(0.0);
        if !display_x.is_finite() || !display_y.is_finite() {
            bail!(
                "updraft-screen frame response has non-finite display origin ({display_x}, {display_y})"
            );
        }

        let display_w = resp
            .get("display_w_pt")
            .and_then(Value::as_f64)
            .filter(|w| w.is_finite() && *w > 0.0)
            .ok_or_else(|| {
                anyhow!("updraft-screen frame response missing finite positive `display_w_pt`")
            })?;
        let display_h = resp
            .get("display_h_pt")
            .and_then(Value::as_f64)
            .filter(|h| h.is_finite() && *h > 0.0)
            .ok_or_else(|| {
                anyhow!("updraft-screen frame response missing finite positive `display_h_pt`")
            })?;

        self.sensors.set_display_bounds(DisplayBounds {
            origin_x: display_x,
            origin_y: display_y,
            width: display_w,
            height: display_h,
        });

        Ok(Frame {
            image,
            media_type: FRAME_MEDIA_TYPE.to_string(),
            width,
            height,
            ui: None,
        })
    }

    async fn capture_snapshot(&self) -> Option<String> {
        let ax = self.sensors.ax_helper()?;
        match ax
            .request(
                "snapshot",
                json!({ "max": 80, "budget_ms": 300 }),
                SNAPSHOT_REQUEST_TIMEOUT,
            )
            .await
        {
            Ok(val) => match parse_snapshot_json(&val) {
                Ok((ui, elements)) => {
                    self.sensors.set_elements(elements);
                    Some(ui)
                }
                Err(err) => {
                    tracing::warn!("failed to parse updraft-ax snapshot: {err}");
                    self.sensors.set_elements(HashMap::new());
                    None
                }
            },
            Err(err) => {
                tracing::warn!("updraft-ax snapshot failed: {err}");
                self.sensors.set_elements(HashMap::new());
                None
            }
        }
    }
}

#[async_trait]
impl Screen for LiveScreen {
    async fn capture(&self) -> Result<Frame> {
        let (frame_res, ui) = tokio::join!(self.capture_via_helper(), self.capture_snapshot());

        let mut frame = match frame_res {
            Ok(frame) => frame,
            Err(err) => {
                tracing::warn!(
                    "updraft-screen capture failed ({err}); falling back to xcap MacScreen"
                );
                let fallback_frame = self.fallback.capture().await?;
                self.sensors
                    .set_display_bounds(self.fallback.display_bounds());
                fallback_frame
            }
        };

        frame.ui = ui;
        Ok(frame)
    }

    async fn settle(&self, max: Duration) {
        if let Some(helper) = self.sensors.screen_helper() {
            let max_ms = u64::try_from(max.as_millis()).unwrap_or(u64::MAX);
            let req_timeout = max.saturating_add(Duration::from_secs(2));
            match helper
                .request(
                    "settle",
                    json!({ "quiet_ms": SETTLE_QUIET_MS, "max_ms": max_ms }),
                    req_timeout,
                )
                .await
            {
                Ok(_) => return,
                Err(err) => {
                    tracing::debug!("updraft-screen settle failed ({err}); falling back to sleep");
                }
            }
        }
        tokio::time::sleep(max.min(FALLBACK_SETTLE_MAX)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_ui_from_sample_snapshot_json_without_coordinates() {
        let sample = json!({
            "id": 1,
            "ok": true,
            "app": "Safari",
            "bundle": "com.apple.Safari",
            "pid": 4321,
            "window_title": "GitHub - Pull Requests",
            "focused": {
                "role": "AXTextField",
                "subrole": "AXSearchField",
                "label": "Search",
                "secure": false
            },
            "elements": [
                {
                    "id": 1,
                    "role": "AXTextField",
                    "label": "Search",
                    "value": "updraft",
                    "x": 120.5,
                    "y": 64.0,
                    "w": 300.0,
                    "h": 28.0
                },
                {
                    "id": 2,
                    "role": "AXButton",
                    "label": "New pull request",
                    "value": "",
                    "x": 910.0,
                    "y": 140.0,
                    "w": 150.0,
                    "h": 32.0
                }
            ]
        });

        let (ui, elements) = parse_snapshot_json(&sample).expect("parse sample snapshot");
        let lines: Vec<&str> = ui.lines().collect();
        assert_eq!(
            lines,
            vec![
                "App: Safari - GitHub - Pull Requests; focused: AXTextField",
                "1 AXTextField \"Search\" [updraft]",
                "2 AXButton \"New pull request\"",
            ]
        );

        // Coordinates must never be shown to the model.
        assert!(!ui.contains("120.5"));
        assert!(!ui.contains("910"));
        assert!(!ui.contains("300"));

        // Element frames are stored for press fallback.
        assert_eq!(elements.len(), 2);
        let el2 = elements.get(&2).unwrap();
        assert_eq!(el2.center(), (985.0, 156.0));
    }

    #[test]
    fn parses_snapshot_with_json_nulls_for_optional_fields() {
        let with_nulls = json!({
            "app": null,
            "bundle": null,
            "pid": null,
            "window_title": null,
            "focused": {
                "role": null,
                "subrole": null,
                "label": null,
                "secure": null
            },
            "elements": [
                {
                    "id": 1,
                    "role": null,
                    "label": null,
                    "value": null,
                    "x": null,
                    "y": null,
                    "w": null,
                    "h": null
                }
            ]
        });

        let (ui, elements) =
            parse_snapshot_json(&with_nulls).expect("snapshot with null fields should parse");
        assert_eq!(ui, "App: Unknown; focused: none\n1  \"\"");
        assert_eq!(
            elements.get(&1),
            Some(&ElementRect {
                x: 0.0,
                y: 0.0,
                w: 0.0,
                h: 0.0,
            })
        );

        let null_elements_and_focused = json!({
            "app": "Finder",
            "window_title": null,
            "focused": null,
            "elements": null
        });
        let (ui2, elements2) = parse_snapshot_json(&null_elements_and_focused)
            .expect("snapshot with null focused and elements should parse");
        assert_eq!(ui2, "App: Finder; focused: none");
        assert!(elements2.is_empty());
    }
}
