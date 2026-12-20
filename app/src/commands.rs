use std::fs;

use base64::Engine;
use serde::Serialize;
use tauri::{AppHandle, Emitter, State};
use tauri_plugin_autostart::ManagerExt;
use updraft_brain::claude::SignIn;
use updraft_os::permissions::{self, Pane};
use updraft_voice::Perm;

use crate::agent_runner;
use crate::history::{TaskDetail, TaskSummary};
use crate::settings::{self, Settings};
use crate::state::{self, AppState};

#[derive(Debug, Clone, Serialize)]
pub struct OnboardingStatus {
    pub screen_recording: bool,
    pub accessibility: bool,
    pub input_monitoring: bool,
    pub microphone: Perm,
    pub speech: Perm,
    pub claude_sign_in: SignIn,
}

#[tauri::command]
pub fn get_settings(state: State<'_, AppState>) -> Settings {
    state.current_settings()
}

#[tauri::command]
pub async fn save_settings(
    app: AppHandle,
    state: State<'_, AppState>,
    mut new_settings: Settings,
) -> Result<(), String> {
    new_settings.shortcut = new_settings.shortcut.trim().to_string();
    // Validate model, max_turns, and shortcut syntax BEFORE unregistering the old shortcut or writing.
    new_settings.validate()?;

    let _save_guard = state.settings_save_lock.lock().await;
    let previous = state.current_settings();

    let shortcut_changed = previous.shortcut != new_settings.shortcut;
    if shortcut_changed {
        crate::replace_global_shortcut(&app, &previous.shortcut, &new_settings.shortcut)
            .map_err(|e| e.to_string())?;
    }

    let path = state.settings_path.clone();
    let to_save = new_settings.clone();
    let save_res = tokio::task::spawn_blocking(move || settings::save_to(&path, &to_save))
        .await
        .map_err(|e| e.to_string())
        .and_then(|r| r.map_err(|e| e.to_string()));

    if let Err(err) = save_res {
        if shortcut_changed {
            let _ =
                crate::replace_global_shortcut(&app, &new_settings.shortcut, &previous.shortcut);
        }
        return Err(err);
    }

    {
        let mut guard = state.settings.lock().expect("settings lock poisoned");
        *guard = new_settings.clone();
    }
    if previous.launch_at_login != new_settings.launch_at_login {
        let autostart = app.autolaunch();
        let res = if new_settings.launch_at_login {
            autostart.enable()
        } else {
            autostart.disable()
        };
        if let Err(err) = res {
            tracing::warn!(error = %err, "failed to update launch_at_login");
        }
    }

    let _ = app.emit("settings-changed", &new_settings);
    Ok(())
}

#[tauri::command]
pub fn quick_label(task: String) -> Option<&'static str> {
    match agent_runner::quick_command(&task)? {
        updraft_protocol::Command::Url { url }
            if url.contains('?') && !task.contains(url.trim_start_matches("https://")) =>
        {
            Some("Search")
        }
        _ => Some("Open"),
    }
}

#[tauri::command]
pub async fn start_task(app: AppHandle, task: String) -> Result<(), String> {
    agent_runner::start_task(&app, task).await
}

#[tauri::command]
pub fn stop_task(app: AppHandle) -> Result<(), String> {
    agent_runner::stop_task(&app);
    Ok(())
}

#[tauri::command]
pub fn respond_confirm(state: State<'_, AppState>, allow: bool) -> Result<(), String> {
    let mut slot = state
        .pending_confirm
        .lock()
        .expect("confirm lock poisoned");
    if let Some(tx) = slot.take() {
        let _ = tx.send(allow);
    }
    Ok(())
}

/// Starts a continuous live listening session (mic button tap).
#[tauri::command]
pub async fn start_voice(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.voice.start_live(app).await
}

/// Ends live listening, or ends a push-to-talk recording and transcribes it.
#[tauri::command]
pub fn stop_voice(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    state.voice.stop_any(app);
    Ok(())
}

#[tauri::command]
pub async fn list_tasks(state: State<'_, AppState>) -> Result<Vec<TaskSummary>, String> {
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.list_tasks())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_task(state: State<'_, AppState>, id: i64) -> Result<Option<TaskDetail>, String> {
    if id <= 0 {
        return Err("Task id must be positive".to_string());
    }
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.get_task(id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_thumbnail(state: State<'_, AppState>, path: String) -> Result<String, String> {
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || -> anyhow::Result<String> {
        let canonical = history.resolve_thumbnail_path(&path)?;
        let bytes = fs::read(canonical)?;
        let encoded = base64::engine::general_purpose::STANDARD.encode(bytes);
        Ok(format!("data:image/jpeg;base64,{encoded}"))
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn delete_task(
    app: AppHandle,
    state: State<'_, AppState>,
    id: i64,
) -> Result<(), String> {
    if id <= 0 {
        return Err("Task id must be positive".to_string());
    }
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.delete_task(id))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("history-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn clear_history(app: AppHandle, state: State<'_, AppState>) -> Result<(), String> {
    let history = state.history.clone();
    tokio::task::spawn_blocking(move || history.clear_history())
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    let _ = app.emit("history-updated", ());
    Ok(())
}

#[tauri::command]
pub async fn get_onboarding_status() -> OnboardingStatus {
    let (screen_recording, accessibility, input_monitoring, microphone, speech) =
        tokio::task::spawn_blocking(|| {
            (
                permissions::screen_recording(),
                permissions::accessibility(),
                permissions::input_monitoring(),
                updraft_voice::mic_permission(),
                updraft_voice::speech_permission(),
            )
        })
        .await
        .unwrap_or((false, false, false, Perm::NotDetermined, Perm::NotDetermined));

    let claude_sign_in = updraft_brain::claude::sign_in_status().await;

    OnboardingStatus {
        screen_recording,
        accessibility,
        input_monitoring,
        microphone,
        speech,
        claude_sign_in,
    }
}

#[tauri::command]
pub async fn request_permission(kind: String) -> Result<(), String> {
    if !matches!(
        kind.as_str(),
        "screen_recording" | "accessibility" | "microphone" | "speech"
    ) {
        return Err(format!("Unknown permission kind: {kind}"));
    }
    tokio::task::spawn_blocking(move || match kind.as_str() {
        "screen_recording" => permissions::request_screen_recording(),
        "accessibility" => permissions::request_accessibility(),
        "microphone" => {
            let _ = updraft_voice::request_mic();
        }
        "speech" => {
            let _ = updraft_voice::request_speech();
        }
        _ => {}
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn open_system_settings(pane: Pane) -> Result<(), String> {
    tokio::task::spawn_blocking(move || {
        permissions::open_settings(pane);
    })
    .await
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn complete_onboarding(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Result<(), String> {
    let _save_guard = state.settings_save_lock.lock().await;
    let mut updated = state.current_settings();
    updated.onboarding_completed = true;

    let path = state.settings_path.clone();
    let to_save = updated.clone();
    tokio::task::spawn_blocking(move || settings::save_to(&path, &to_save))
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;

    {
        let mut guard = state.settings.lock().expect("settings lock poisoned");
        *guard = updated.clone();
    }

    state::hide_window(&app, "onboarding");
    let _ = app.emit("settings-changed", &updated);
    Ok(())
}

#[tauri::command]
pub fn open_window(app: AppHandle, label: String) -> Result<(), String> {
    match label.as_str() {
        "onboarding" | "settings" | "history" | "taskbar" => {
            state::show_window(&app, &label);
            Ok(())
        }
        _ => Err(format!("Window not allowed: {label}")),
    }
}

#[tauri::command]
pub fn hide_taskbar(app: AppHandle) -> Result<(), String> {
    state::hide_taskbar(&app);
    Ok(())
}

#[tauri::command]
pub fn resize_taskbar(
    app: AppHandle,
    expanded: bool,
    height: Option<f64>,
    compact: Option<bool>,
) -> Result<(), String> {
    let compact = compact.unwrap_or(false);
    match height.filter(|h| h.is_finite() && *h > 0.0) {
        Some(h) => state::position_taskbar_frame(&app, h, compact),
        None if compact => state::position_taskbar_frame(&app, state::TASKBAR_COMPACT_HEIGHT, true),
        None => state::position_taskbar(&app, expanded),
    }
    Ok(())
}
