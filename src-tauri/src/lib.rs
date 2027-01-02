//! Tauri glue around `mcpwarp-core`: commands, events, tray, window
//! lifecycle. Closing the window hides it (or minimizes it, see
//! [`keep_in_taskbar`]); the tunnel keeps running until Quit.

mod awake;
mod commands;
mod errors;
mod events;
mod logging;
#[cfg(target_os = "macos")]
mod menu;
mod normalize;
mod runtimes;
mod state;
mod tray;
mod update;

use std::path::PathBuf;
use std::sync::Mutex;

use tauri::{AppHandle, Manager, RunEvent, WindowEvent};

use crate::state::{AppState, LoadedConfig};

/// The config read before the event loop starts, handed to `setup`.
struct Launch(Mutex<Option<tauri::Result<(PathBuf, LoadedConfig)>>>);

/// Passed by the login item so a launch at login starts in the background.
const AUTOSTART_ARG: &str = "--autostart";
pub(crate) const MAIN_WINDOW: &str = "main";

/// `set_focus` also activates the app (macOS), which tray only (Accessory)
/// needs to come to the front.
pub fn show_main_window(app: &AppHandle) {
    if let Some(w) = app.get_webview_window(MAIN_WINDOW) {
        let _ = w.unminimize();
        let _ = w.show();
        // Showing a hidden window can bring its taskbar button back.
        #[cfg(windows)]
        if app.try_state::<tray::Tray>().is_some_and(|t| t.tray_only()) {
            let _ = w.set_skip_taskbar(true);
        }
        let _ = w.set_focus();
    }
}

/// Whether closing the window minimizes it instead of hiding it. On Linux
/// always: many desktops (GNOME) have no tray, so a shown icon may not
/// exist and the taskbar entry is the only way back in. On Windows only
/// with the tray icon hidden (reads the icon as shown now). macOS has the
/// Dock and Reopen; tray only keeps the icon.
fn keep_in_taskbar(app: &AppHandle) -> bool {
    if cfg!(target_os = "linux") {
        return true;
    }
    !cfg!(target_os = "macos")
        && app
            .try_state::<tray::Tray>()
            .is_none_or(|t| !t.icon_shown())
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
        .plugin(tauri_plugin_clipboard_manager::init())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_updater::Builder::new().build());
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_autostart::init(
        tauri_plugin_autostart::MacosLauncher::LaunchAgent,
        Some(vec![AUTOSTART_ARG]),
    ));
    #[cfg(target_os = "macos")]
    let builder = builder.menu(menu::build).on_menu_event(menu::on_event);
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
            commands::program_check,
            commands::program_pick,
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
            commands::presence_set,
            commands::update_check_set,
            commands::update_install,
            commands::update_cancel,
            commands::app_quit,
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
                    if keep_in_taskbar(window.app_handle()) {
                        let _ = window.minimize();
                    } else {
                        let _ = window.hide();
                    }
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
            let (config_path, loaded) = app
                .state::<Launch>()
                .0
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .take()
                .ok_or("setup ran twice")??;
            let data_dir = app.path().app_data_dir()?;
            let cache_dir = app.path().app_cache_dir()?;
            let expected = update::take_expected(&data_dir);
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
                AppState::new(&handle, config_path, loaded, data_dir, cache_dir, runtimes)
            })?;
            let presence = tauri::async_runtime::block_on(state.presence());
            let current = app.package_info().version.to_string();
            if let Some(banner) = expected
                .as_deref()
                .and_then(|v| update::not_updated(v, &current))
            {
                state.notify(app.handle(), banner);
            }
            app.manage(state);
            tray::init_presence(app, presence);

            let handle = app.handle().clone();
            tauri::async_runtime::spawn(async move {
                handle.state::<AppState>().boot(&handle).await;
            });
            // A restart for an update passes the argument on, but the user is
            // waiting for the window.
            if expected.is_some() || !std::env::args().any(|a| a == AUTOSTART_ARG) {
                show_main_window(app.handle());
            } else if keep_in_taskbar(app.handle())
                && let Some(w) = app.get_webview_window(MAIN_WINDOW)
            {
                // Minimized before it first shows, so it never flashes up.
                let _ = w.minimize();
                let _ = w.show();
                // Wayland may drop an iconify request sent before the window is mapped.
                #[cfg(target_os = "linux")]
                let _ = w.minimize();
            }
            Ok(())
        })
        .build(tauri::generate_context!())
        .expect("error while building the mcpwarp app");

    // Logging and the config come up before the event loop, so the Dock
    // policy below can be set in time; `setup` takes the config from here.
    let guard = logging::init(app.path().app_log_dir().ok().as_deref());
    app.manage(guard);
    tracing::info!(version = %app.package_info().version, "mcpwarp starting");
    let launch = app.path().app_config_dir().map(|dir| {
        let path = dir.join("config.json");
        tracing::info!(path = %path.display(), "config");
        let loaded = state::load_launch_config(&path);
        (path, loaded)
    });
    // macOS applies the activation policy at launch, before `setup` runs;
    // setting it there would flash the Dock icon.
    #[cfg(target_os = "macos")]
    let app = {
        let mut app = app;
        if let Ok((_, (cfg, ..))) = &launch
            && tray::presence(cfg, tray::TRAY_ONLY_SUPPORTED).tray_only
        {
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);
        }
        app
    };
    app.manage(Launch(Mutex::new(Some(launch))));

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
