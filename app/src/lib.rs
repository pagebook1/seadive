mod app_drag;
pub mod agent_runner;
pub mod commands;
pub mod dictation;
pub mod history;
pub mod intent;
pub mod memory;
pub mod live_session;
mod quick;
pub mod settings;
pub mod state;
pub mod voice_controller;

use std::str::FromStr;

use tauri::menu::{Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Manager, WindowEvent};
use tauri_plugin_autostart::MacosLauncher;
use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

use crate::state::AppState;

const TRAY_IDLE_PNG: &[u8] = include_bytes!("../icons/tray.png");

pub fn register_global_shortcut(app: &AppHandle, shortcut: &str) -> anyhow::Result<()> {
    let parsed = Shortcut::from_str(shortcut.trim())
        .map_err(|e| anyhow::anyhow!("invalid shortcut `{shortcut}`: {e}"))?;
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    gs.register(parsed)
        .map_err(|e| anyhow::anyhow!("failed to register shortcut `{shortcut}`: {e}"))?;
    Ok(())
}

/// Validates and registers `new_shortcut`, rolling back to `old_shortcut` on failure.
pub fn replace_global_shortcut(
    app: &AppHandle,
    old_shortcut: &str,
    new_shortcut: &str,
) -> anyhow::Result<()> {
    let parsed_new = Shortcut::from_str(new_shortcut.trim())
        .map_err(|e| anyhow::anyhow!("invalid shortcut `{new_shortcut}`: {e}"))?;
    let gs = app.global_shortcut();
    let _ = gs.unregister_all();
    if let Err(err) = gs.register(parsed_new) {
        if let Ok(parsed_old) = Shortcut::from_str(old_shortcut.trim()) {
            let _ = gs.register(parsed_old);
        }
        return Err(anyhow::anyhow!(
            "failed to register shortcut `{new_shortcut}`: {err}"
        ));
    }
    Ok(())
}

pub fn run() {
    let app_state = AppState::init().expect("failed to initialize Seadive state");
    match app_state.history.mark_running_tasks_interrupted() {
        Ok(0) => {}
        Ok(count) => {
            tracing::info!(count, "marked interrupted tasks from previous session");
        }
        Err(err) => {
            tracing::warn!(error = %err, "failed to mark interrupted tasks on startup");
        }
    }
    let initial_settings = app_state.current_settings();

    tauri::Builder::default()
        .manage(app_state)
        .plugin(tauri_plugin_autostart::init(
            MacosLauncher::LaunchAgent,
            None,
        ))
        .plugin(
            tauri_plugin_global_shortcut::Builder::new()
                .with_handler(|app, _shortcut, event| {
                    let st = app.state::<AppState>();
                    match event.state() {
                        ShortcutState::Pressed => st.voice.on_shortcut_pressed(app.clone()),
                        ShortcutState::Released => st.voice.on_shortcut_released(app.clone()),
                    }
                })
                .build(),
        )
        .setup(move |app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let handle = app.handle();

            // Initialize Launch Services outside the first command's critical path.
            tauri::async_runtime::spawn_blocking(updraft_os::prepare_launches);

            // Position taskbar as a floating island at top centre and configure full-screen click-through overlay.
            state::position_taskbar(handle, false);
            if let Some(tb) = app.get_webview_window("taskbar") {
                let _ = tb.set_visible_on_all_workspaces(true);
                let tb_handle = handle.clone();
                tb.on_window_event(move |event| match event {
                    WindowEvent::ScaleFactorChanged { .. } => {
                        state::reposition_taskbar_if_needed(&tb_handle, true);
                    }
                    WindowEvent::Moved(_) => {
                        state::reposition_taskbar_if_needed(&tb_handle, false);
                    }
                    _ => {}
                });
            }
            state::configure_overlay(handle);

            // Keep every Seadive window out of the screenshots sent to Claude. Windows created
            // later are covered by `on_page_load` below.
            state::exclude_all_windows_from_capture(handle);

            // Debug builds only: UPDRAFT_DEBUG_LIVE=1 starts live listening and
            // UPDRAFT_DEBUG_TASK="..." starts a typed task a few seconds after launch,
            // so the app can be tested end to end without pressing keys.
            #[cfg(debug_assertions)]
            {
                let dbg = handle.clone();
                tauri::async_runtime::spawn(async move {
                    tokio::time::sleep(std::time::Duration::from_secs(3)).await;
                    if std::env::var("UPDRAFT_DEBUG_LIVE").as_deref() == Ok("1") {
                        state::show_taskbar(&dbg, false);
                        let st = dbg.state::<AppState>();
                        let r = st.voice.start_live(dbg.clone()).await;
                        eprintln!("[updraft-debug] start_live: {r:?}");
                    }
                    if let Ok(task) = std::env::var("UPDRAFT_DEBUG_TASK") {
                        let r = agent_runner::start_task(&dbg, task).await;
                        eprintln!("[updraft-debug] start_task: {r:?}");
                    }
                });
            }

            // Build menu bar tray.
            let new_task_item =
                MenuItem::with_id(app, "new_task", "New task (⌥Space)", true, None::<&str>)?;
            let history_item =
                MenuItem::with_id(app, "history", "History", true, None::<&str>)?;
            let setup_item = MenuItem::with_id(app, "setup", "Permissions & Setup…", true, None::<&str>)?;
            let settings_item =
                MenuItem::with_id(app, "settings", "Settings…", true, None::<&str>)?;
            let sep = PredefinedMenuItem::separator(app)?;
            let quit_item = MenuItem::with_id(app, "quit", "Quit Seadive", true, None::<&str>)?;

            let menu = Menu::with_items(
                app,
                &[
                    &new_task_item,
                    &history_item,
                    &setup_item,
                    &settings_item,
                    &sep,
                    &quit_item,
                ],
            )?;

            let tray_icon = tauri::image::Image::from_bytes(TRAY_IDLE_PNG)?;
            TrayIconBuilder::with_id(state::TRAY_ID)
                .icon_templated(tray_icon)
                .tooltip("Seadive")
                .menu(&menu)
                .show_menu_on_left_click(true)
                .on_menu_event(|app, event| match event.id().as_ref() {
                    "new_task" => state::show_window(app, "taskbar"),
                    "history" => state::show_window(app, "history"),
                    "setup" => state::show_window(app, "onboarding"),
                    "settings" => state::show_window(app, "settings"),
                    "quit" => {
                        agent_runner::stop_task(app);
                        app.exit(0);
                    }
                    _ => {}
                })
                .build(app)?;

            // Register global shortcut (default Option+Space / Alt+Space).
            if let Err(err) = register_global_shortcut(handle, &initial_settings.shortcut) {
                tracing::warn!(
                    shortcut = %initial_settings.shortcut,
                    error = %err,
                    "failed to register initial global shortcut"
                );
            }

            if std::env::args_os().any(|arg| arg == "--taskbar") {
                state::show_taskbar(handle, true);
            }

            // Show onboarding automatically on first launch.
            if !initial_settings.onboarding_completed || std::env::args_os().any(|arg| arg == "--setup") {
                state::show_window(handle, "onboarding");
            }

            Ok(())
        })
        .on_page_load(|webview, _payload| {
            // Any window (including ones created after setup) is excluded once its page loads.
            state::exclude_window_from_capture(&webview.window());
        })
        .on_window_event(|window, event| {
            if let WindowEvent::CloseRequested { api, .. } = event {
                api.prevent_close();
                state::hide_window(window.app_handle(), window.label());
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::get_settings,
            commands::save_settings,
            commands::quick_label,
            commands::start_task,
            commands::stop_task,
            commands::respond_confirm,
            commands::start_voice,
            commands::stop_voice,
            commands::list_tasks,
            commands::get_task,
            commands::get_thumbnail,
            commands::delete_task,
            commands::clear_history,
            app_drag::position_drag_icon,
            commands::get_onboarding_status,
            commands::check_claude,
            commands::setup_panel,
            commands::reveal_seadive,
            commands::installation_guide,
            commands::request_permission,
            commands::open_system_settings,
            commands::complete_onboarding,
            commands::open_window,
            commands::hide_taskbar,
            commands::resize_taskbar,
        ])
        .run(tauri::generate_context!())
        .expect("error while running Seadive");
}
