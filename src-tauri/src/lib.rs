//! Tauri glue around `mcpwarp-core`: commands, events, tray, window
//! lifecycle. Closing the window hides it; the tunnel keeps running until
//! Quit.

mod awake;
mod commands;
mod errors;
mod events;
mod logging;
mod normalize;
mod runtimes;
mod state;
mod tray;

use tauri::{AppHandle, Manager, RunEvent, WindowEvent};

use crate::state::AppState;

/// Passed by the login item so a launch at login starts in the background.
const AUTOSTART_ARG: &str = "--autostart";
const MAIN_WINDOW: &str = "main";

pub fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN_WINDOW) {
        let _ = w.unminimize();
        let _ = w.show();
        let _ = w.set_focus();
    }
}

pub fn quit(app: &AppHandle) {
    app.state::<AppState>().quit(app);
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();
    // Must be the first plugin. A second launch just shows this window.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        show_main_window(app);
    }));
    let builder = builder
        .plugin(tauri_plugin_opener::init())
        .plugin(tauri_plugin_clipboard_manager::init());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        Some(vec![AUTOSTART_ARG]),
    ));
    let app = builder
        .invoke_handler(tauri::generate_handler![
            commands::auth_status,
            commands::auth_begin_device_flow,
            commands::auth_cancel,
            commands::auth_use_pat,
            commands::auth_logout,
            commands::servers_list,
            commands::server_add,
            commands::server_remove,
            commands::server_set_enabled,
            commands::server_retry,
            commands::server_restart,
            commands::server_set_env,
            commands::features,
            commands::runtimes_status,
            commands::server_probe_http,
            commands::server_discover_http,
            commands::package_lookup,
            commands::package_suggest,
            commands::package_test,
            commands::package_test_cancel,
            commands::snapshot,
            commands::tunnel_status,
            commands::tunnel_reconnect,
            commands::traffic_set_stopped,
            commands::settings_get,
            commands::settings_set,
            commands::keep_awake_set,
            commands::server_logs,
            commands::server_logs_clear,
            commands::copy_to_clipboard,
            commands::open_url,
        ])
        .on_window_event(|window, event| {
            if window.label() != MAIN_WINDOW {
                return;
            }
            match event {
                WindowEvent::CloseRequested { api, .. } => {
                    api.prevent_close();
                    let _ = window.hide();
                }
                WindowEvent::Focused(true) => {
                    if let Some(state) = window.try_state::<AppState>() {
                        state.retry_on_focus(window.app_handle());
                    }
                }
                _ => {}
            }
        })
        .setup(|app| {
            let guard = logging::init(app.path().app_log_dir().ok().as_deref());
            app.manage(guard);
            tracing::info!(version = %app.package_info().version, "mcpwarp starting");

            let config_path = app.path().app_config_dir()?.join("config.json");
            tracing::info!(path = %config_path.display(), "config");
            let data_dir = app.path().app_data_dir()?;
            let cache_dir = app.path().app_cache_dir()?;
            let (runtimes, runtimes_dir) = runtimes::resolve(app.handle());
            tracing::info!(
                dir = ?runtimes_dir,
                node = ?runtimes.node.as_ref().map(|n| &n.version),
                uv = ?runtimes.uv.as_ref().map(|u| &u.version),
                "bundled runtimes"
            );
            app.manage(tray::build(app.handle())?);
            let handle = app.handle().clone();
            let state = tauri::async_runtime::block_on(async {
                AppState::new(&handle, config_path, data_dir, cache_dir, runtimes)
            })?;
            app.manage(state);

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                handle.state::<AppState>().boot(&handle).await;
            });
            if !std::env::args().any(|a| a == AUTOSTART_ARG) {
                show_main_window(app.handle());
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building the mcpwarp app");

    app.run(|app, event| match event {
        RunEvent::ExitRequested { api, .. } => {
            if let Some(state) = app.try_state::<AppState>()
                && !state.is_shut_down()
            {
                api.prevent_exit();
                state.quit(app);
            }
        }
        RunEvent::Exit => {
            // Paths that bypass ExitRequested still close the tunnel. If a
            // shutdown is already running, this waits for it.
            if let Some(state) = app.try_state::<AppState>()
                && !state.is_shut_down()
            {
                tauri::async_runtime::block_on(state.shutdown());
            }
        }
        #[cfg(target_os = "macos")]
        RunEvent::Reopen { .. } => show_main_window(app),
        _ => {}
    });
}
