use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};
use tauri_plugin_global_shortcut::Shortcut;

pub const DEFAULT_MODEL: &str = "claude-sonnet-5-5";
pub const DEFAULT_SHORTCUT: &str = "Alt+Space";
pub const DEFAULT_MAX_TURNS: u32 = 25;
pub const MIN_MAX_TURNS: u32 = 1;
pub const MAX_MAX_TURNS: u32 = 100;

pub const ALLOWED_MODELS: &[&str] = &[
    "claude-haiku-5-5",
    "claude-sonnet-5-5",
    "claude-opus-5-5",
];

static TEMP_COUNTER: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum Appearance {
    #[default]
    System,
    Dark,
    Light,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    pub model: String,
    pub shortcut: String,
    pub confirm_risky: bool,
    pub launch_at_login: bool,
    pub appearance: Appearance,
    pub max_turns: u32,
    pub onboarding_completed: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            model: DEFAULT_MODEL.to_string(),
            shortcut: DEFAULT_SHORTCUT.to_string(),
            confirm_risky: true,
            launch_at_login: false,
            appearance: Appearance::System,
            max_turns: DEFAULT_MAX_TURNS,
            onboarding_completed: false,
        }
    }
}

impl Settings {
    /// Validates model, max_turns, and shortcut syntax before persisting or applying.
    pub fn validate(&self) -> Result<(), String> {
        if !ALLOWED_MODELS.contains(&self.model.as_str()) {
            return Err(format!(
                "Unsupported model `{}`. Allowed: {}",
                self.model,
                ALLOWED_MODELS.join(", ")
            ));
        }
        if !(MIN_MAX_TURNS..=MAX_MAX_TURNS).contains(&self.max_turns) {
            return Err(format!(
                "max_turns must be between {MIN_MAX_TURNS} and {MAX_MAX_TURNS} (got {})",
                self.max_turns
            ));
        }
        let shortcut = self.shortcut.trim();
        if shortcut.is_empty() {
            return Err("Shortcut cannot be empty".to_string());
        }
        Shortcut::from_str(shortcut)
            .map_err(|e| format!("Invalid shortcut `{shortcut}`: {e}"))?;
        Ok(())
    }
}

/// Keep the original data directory so Seadive inherits existing settings and history.
pub fn app_data_dir() -> PathBuf {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    home.join("Library")
        .join("Application Support")
        .join("Updraft")
}

pub fn settings_path() -> PathBuf {
    app_data_dir().join("settings.json")
}

pub fn load_from(path: &Path) -> Settings {
    match fs::read_to_string(path) {
        Ok(raw) => match serde_json::from_str::<Settings>(&raw) {
            Ok(settings) => settings,
            Err(err) => {
                tracing::warn!(
                    path = %path.display(),
                    error = %err,
                    "failed to parse settings.json; using defaults"
                );
                Settings::default()
            }
        },
        Err(_) => Settings::default(),
    }
}

/// Atomically writes `settings` to `path` via a temp file in the same directory,
/// `sync_all`, and `rename`.
pub fn save_to(path: &Path, settings: &Settings) -> anyhow::Result<()> {
    let parent = path
        .parent()
        .ok_or_else(|| anyhow::anyhow!("settings path has no parent directory"))?;
    fs::create_dir_all(parent)?;

    let json = serde_json::to_string_pretty(settings)?;
    let seq = TEMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_name = format!(".settings.json.tmp.{}.{seq}", std::process::id());
    let tmp_path = parent.join(tmp_name);

    let write_res = (|| -> anyhow::Result<()> {
        let mut file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp_path)?;
        file.write_all(json.as_bytes())?;
        file.sync_all()?;
        drop(file);
        fs::rename(&tmp_path, path)?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    #[test]
    fn settings_defaults_match_architecture() {
        let s = Settings::default();
        assert_eq!(s.model, "claude-sonnet-5-5");
        assert_eq!(ALLOWED_MODELS[0], "claude-haiku-5-5");
        assert_eq!(ALLOWED_MODELS[1], "claude-sonnet-5-5");
        assert_eq!(ALLOWED_MODELS[2], "claude-opus-5-5");
        assert_eq!(s.shortcut, "Alt+Space");
        assert!(s.confirm_risky);
        assert!(!s.launch_at_login);
        assert_eq!(s.appearance, Appearance::System);
        assert_eq!(s.max_turns, 25);
        assert!(!s.onboarding_completed);
        assert!(s.validate().is_ok());
    }

    #[test]
    fn settings_round_trip_in_temp_dir() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("settings.json");

        assert_eq!(load_from(&path), Settings::default());

        let custom = Settings {
            model: "claude-opus-5-5".to_string(),
            shortcut: "Alt+Space".to_string(),
            confirm_risky: false,
            launch_at_login: true,
            appearance: Appearance::Light,
            max_turns: 40,
            onboarding_completed: true,
        };

        assert!(custom.validate().is_ok());
        save_to(&path, &custom).expect("save settings");
        let loaded = load_from(&path);
        assert_eq!(loaded, custom);
    }

    #[test]
    fn partial_json_fills_missing_fields_with_defaults() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("settings.json");
        fs::write(&path, r#"{"appearance": "dark"}"#).expect("write partial");

        let loaded = load_from(&path);
        assert_eq!(loaded.appearance, Appearance::Dark);
        assert_eq!(loaded.model, DEFAULT_MODEL);
        assert_eq!(loaded.model, "claude-sonnet-5-5");
        assert!(loaded.confirm_risky);
    }

    #[test]
    fn legacy_preview_setting_migrates_cleanly_and_preserves_explicit_model() {
        let dir = TempDir::new().expect("temp dir");
        let path = dir.path().join("settings.json");

        // Legacy file with default_mode="preview" and no model -> defaults to Sonnet.
        fs::write(
            &path,
            r#"{"default_mode": "preview", "confirm_risky": false, "onboarding_completed": true}"#,
        )
        .expect("write legacy preview");
        let loaded = load_from(&path);
        assert_eq!(loaded.model, "claude-sonnet-5-5");
        assert!(!loaded.confirm_risky);
        assert!(loaded.onboarding_completed);

        // Legacy file with default_mode="preview" and explicit Sonnet -> preserves Sonnet.
        fs::write(
            &path,
            r#"{"default_mode": "preview", "model": "claude-sonnet-5-5"}"#,
        )
        .expect("write legacy preview with sonnet");
        let loaded_sonnet = load_from(&path);
        assert_eq!(loaded_sonnet.model, "claude-sonnet-5-5");

        // Saving migrated settings strips legacy preview mode.
        save_to(&path, &loaded_sonnet).expect("save migrated");
        let raw = fs::read_to_string(&path).expect("read migrated");
        assert!(!raw.contains("preview"));
        assert!(!raw.contains("default_mode"));
    }

    #[test]
    fn settings_validation_rejects_invalid_values() {
        let bad_model = Settings {
            model: "gpt-4".to_string(),
            ..Default::default()
        };
        assert!(bad_model.validate().is_err());

        let bad_turns_low = Settings {
            max_turns: 0,
            ..Default::default()
        };
        assert!(bad_turns_low.validate().is_err());

        let bad_turns_high = Settings {
            max_turns: 101,
            ..Default::default()
        };
        assert!(bad_turns_high.validate().is_err());

        let bad_shortcut = Settings {
            shortcut: "NotAKey+???".to_string(),
            ..Default::default()
        };
        assert!(bad_shortcut.validate().is_err());
    }
}
