//! UI → Rust commands (the "Core <-> UI contract" in docs/ARCHITECTURE.md).
//! Every command returns a user-readable error string. Commands that change
//! state hold [`AppState::guard`] for their whole run.

use mcpwarp_core::auth::AuthStatus;
use mcpwarp_core::config::{ServerConfig, Target};
use mcpwarp_core::engine::{ServerView, TunnelState};
use mcpwarp_core::logs::LogLine;
use mcpwarp_core::probe::{self, Discovery, ProbeResult};
use serde::{Deserialize, Serialize};
use tauri::{AppHandle, State};
use tauri_plugin_clipboard_manager::ClipboardExt;
use tauri_plugin_opener::OpenerExt;

use crate::errors;
use crate::events::FlowOutcome;
use crate::normalize;
use crate::state::{AppSnapshot, AppState, KeepAwakeView, SettingsView, UrlEdit, emit_flow};

type Res<T> = Result<T, String>;

#[derive(Clone, Debug, Serialize)]
pub struct DeviceFlowView {
    pub verification_url: String,
    pub user_code: String,
    /// Seconds.
    pub expires_in: u64,
}

/// What `server_add` accepts. The URL may be anything `normalize::local_url`
/// understands (a port, `host:port`, a full URL).
#[derive(Clone, Debug, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum TargetInput {
    Http { url: String },
}

impl TargetInput {
    pub fn into_target(self) -> Res<Target> {
        match self {
            Self::Http { url } => Ok(Target::Http {
                url: normalize::local_url(&url)?,
            }),
        }
    }
}

#[tauri::command]
pub async fn auth_status(state: State<'_, AppState>) -> Res<AuthStatus> {
    let _guard = state.guard().await;
    // Idempotent: waits for the first credential load if it is still running.
    state.rt().auth.init().await.map_err(|e| {
        tracing::warn!(error = %e, "auth status");
        errors::auth(&e)
    })
}

#[tauri::command]
pub async fn auth_begin_device_flow(
    app: AppHandle,
    state: State<'_, AppState>,
) -> Res<DeviceFlowView> {
    // Only while starting: a restart cancels the polling task anyway.
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let rt = state.rt();
    let flow = rt.auth.begin_device_flow().await.map_err(|e| {
        tracing::warn!(error = %e, "could not start the device flow");
        errors::auth(&e)
    })?;
    let view = DeviceFlowView {
        verification_url: flow.verification_url().to_owned(),
        user_code: flow.user_code.clone(),
        expires_in: flow.expires_in.as_secs(),
    };
    let task = tauri::async_runtime::spawn(async move {
        use tauri::Manager;
        let outcome = match rt.auth.complete_device_flow(flow).await {
            Ok(_) => {
                tracing::info!("signed in with the browser");
                app.state::<AppState>().start_after_sign_in().await;
                FlowOutcome::SignedIn
            }
            Err(e) => {
                tracing::warn!(error = %e, "device flow ended without signing in");
                FlowOutcome::from_error(&e)
            }
        };
        emit_flow(&app, rt.auth.status(), outcome);
    });
    state.set_device_flow(task);
    Ok(view)
}

#[tauri::command]
pub async fn auth_cancel(app: AppHandle, state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    if state.cancel_device_flow() {
        emit_flow(&app, state.rt().auth.status(), FlowOutcome::Cancelled);
    }
    Ok(())
}

#[tauri::command]
pub async fn auth_use_pat(state: State<'_, AppState>, token: String) -> Res<AuthStatus> {
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let status = state.rt().auth.use_pat(&token).await.map_err(|e| {
        // The error never contains the token.
        tracing::warn!(error = %e, "access token rejected");
        errors::auth(&e)
    })?;
    state.start_after_sign_in().await;
    Ok(status)
}

#[tauri::command]
pub async fn auth_logout(state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    state.cancel_device_flow();
    let rt = state.rt();
    let _ = rt.engine.stop().await;
    if let Err(e) = rt.auth.logout().await {
        tracing::error!(error = %e, "sign-out failed");
        if matches!(rt.auth.status(), AuthStatus::SignedIn { .. }) {
            let _ = rt.engine.start().await;
        }
        return Err(errors::auth(&e));
    }
    Ok(())
}

#[tauri::command]
pub fn servers_list(state: State<'_, AppState>) -> Vec<ServerView> {
    state.rt().engine.list()
}

/// Auth, tunnel and servers in one consistent read, plus startup notices.
/// The UI rebuilds from this.
#[tauri::command]
pub async fn snapshot(state: State<'_, AppState>) -> Res<AppSnapshot> {
    Ok(state.snapshot().await)
}

/// If saving fails after the engine changed, the change is undone so the
/// app and `config.json` agree.
#[tauri::command]
pub async fn server_add(state: State<'_, AppState>, name: String, target: TargetInput) -> Res<()> {
    let _guard = state.guard().await;
    let cfg = ServerConfig {
        name: name.trim().to_owned(),
        target: target.into_target()?,
        enabled: true,
    };
    let name = cfg.name.clone();
    let engine = state.rt().engine.clone();
    engine.add(cfg).await.map_err(errors::engine)?;
    if let Err(e) = state.persist_servers().await {
        if let Err(re) = engine.remove(&name).await {
            tracing::error!(error = %re, name, "could not undo an unsaved add");
        }
        return Err(format!("{e} “{name}” was not added."));
    }
    Ok(())
}

#[tauri::command]
pub async fn server_remove(state: State<'_, AppState>, name: String) -> Res<()> {
    let _guard = state.guard().await;
    let engine = state.rt().engine.clone();
    let before = engine
        .list()
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.config());
    engine.remove(&name).await.map_err(errors::engine)?;
    if let Err(e) = state.persist_servers().await {
        if let Some(cfg) = before
            && let Err(re) = engine.add(cfg).await
        {
            tracing::error!(error = %re, name, "could not undo an unsaved remove");
        }
        return Err(format!("{e} “{name}” was kept."));
    }
    Ok(())
}

#[tauri::command]
pub async fn server_set_enabled(
    state: State<'_, AppState>,
    name: String,
    enabled: bool,
) -> Res<()> {
    let _guard = state.guard().await;
    let engine = state.rt().engine.clone();
    let before = engine
        .list()
        .into_iter()
        .find(|s| s.name == name)
        .map(|s| s.enabled);
    engine
        .set_enabled(&name, enabled)
        .await
        .map_err(errors::engine)?;
    if let Err(e) = state.persist_servers().await {
        if before != Some(enabled)
            && let Err(re) = engine.set_enabled(&name, !enabled).await
        {
            tracing::error!(error = %re, name, "could not undo an unsaved pause/resume");
        }
        let kept = if enabled {
            "stays paused"
        } else {
            "keeps running"
        };
        return Err(format!("{e} “{name}” {kept}."));
    }
    Ok(())
}

/// Registers a rejected server again once the user fixed the cause.
#[tauri::command]
pub async fn server_retry(state: State<'_, AppState>, name: String) -> Res<()> {
    let _guard = state.guard().await;
    state.rt().engine.retry(&name).await.map_err(errors::engine)
}

/// The kill switch: `true` closes the tunnel at once and keeps it closed,
/// even after a relaunch; `false` dials again. Not a sign-out, and servers
/// stay as they are.
#[tauri::command]
pub async fn traffic_set_stopped(
    app: AppHandle,
    state: State<'_, AppState>,
    stopped: bool,
) -> Res<()> {
    state.set_traffic_stopped(&app, stopped).await
}

/// Closes the tunnel and dials again, e.g. after it stopped for good. Does
/// nothing while traffic is stopped.
#[tauri::command]
pub async fn tunnel_reconnect(state: State<'_, AppState>) -> Res<()> {
    let _guard = state.guard().await;
    let engine = state.rt().engine.clone();
    engine.stop().await.map_err(errors::engine)?;
    engine.start().await.map_err(errors::engine)
}

#[tauri::command]
pub async fn server_probe_http(url: String) -> ProbeResult {
    match normalize::local_url(&url) {
        Ok(u) => probe::probe_http(u.as_str()).await,
        Err(detail) => ProbeResult::Invalid { detail },
    }
}

/// `input` is what the user typed. Without a path, finds where the server
/// answers MCP (`/mcp`, then `/`); with one, probes it as is.
#[tauri::command]
pub async fn server_discover_http(input: String) -> Discovery {
    discover_input(&input).await
}

async fn discover_input(input: &str) -> Discovery {
    match normalize::parse_local(input) {
        Ok(l) if l.path_explicit => {
            let url = l.url.to_string();
            Discovery {
                result: probe::probe_http(&url).await,
                tried: vec![url.clone()],
                url,
            }
        }
        Ok(l) => probe::discover_http(l.url.as_str()).await,
        Err(detail) => Discovery {
            url: input.to_owned(),
            result: ProbeResult::Invalid { detail },
            tried: Vec::new(),
        },
    }
}

#[tauri::command]
pub fn tunnel_status(state: State<'_, AppState>) -> TunnelState {
    state.rt().engine.tunnel_state()
}

#[tauri::command]
pub async fn settings_get(state: State<'_, AppState>) -> Res<SettingsView> {
    Ok(state.settings().await)
}

/// `urls: null` resets to defaults; a field left out keeps its saved value.
/// Takes effect at once: the tunnel and sign-in restart with the new
/// endpoints.
#[tauri::command]
pub async fn settings_set(
    app: AppHandle,
    state: State<'_, AppState>,
    urls: Option<UrlEdit>,
) -> Res<SettingsView> {
    let urls = urls.map(validate_urls).transpose()?;
    state.set_endpoints(&app, urls).await?;
    Ok(state.settings().await)
}

/// Saves "Keep this computer awake" and applies it at once. Returns what
/// took effect: if this system can't hold it, it comes back off.
#[tauri::command]
pub async fn keep_awake_set(
    app: AppHandle,
    state: State<'_, AppState>,
    enabled: bool,
) -> Res<KeepAwakeView> {
    let _guard = state.guard().await;
    state.set_keep_awake(&app, enabled).await
}

fn validate_urls(u: UrlEdit) -> Res<UrlEdit> {
    fn check(label: &str, v: Option<String>, schemes: &[&str]) -> Res<Option<String>> {
        let Some(v) = v else { return Ok(None) };
        let v = v.trim().trim_end_matches('/');
        let parsed =
            url::Url::parse(v).map_err(|_| format!("The {label} isn't a valid address."))?;
        if !schemes.contains(&parsed.scheme()) || parsed.host_str().is_none() {
            return Err(format!(
                "The {label} must start with {}.",
                schemes
                    .iter()
                    .map(|s| format!("{s}://"))
                    .collect::<Vec<_>>()
                    .join(" or ")
            ));
        }
        Ok(Some(v.to_owned()))
    }
    Ok(UrlEdit {
        auth_url: check("sign-in address", u.auth_url, &["https", "http"])?,
        connect_url: check("tunnel address", u.connect_url, &["wss", "ws"])?,
        web_url: check("dashboard address", u.web_url, &["https", "http"])?,
    })
}

#[tauri::command]
pub fn server_logs(state: State<'_, AppState>, name: String) -> Vec<LogLine> {
    state.rt().engine.logs(&name)
}

#[tauri::command]
pub fn server_logs_clear(state: State<'_, AppState>, name: String) {
    state.rt().engine.log_book().clear(&name);
}

#[tauri::command]
pub fn copy_to_clipboard(app: AppHandle, text: String) -> Res<()> {
    app.clipboard().write_text(text).map_err(|e| {
        tracing::warn!(error = %e, "clipboard write failed");
        "Couldn't copy to the clipboard.".to_owned()
    })
}

#[tauri::command]
pub fn open_url(app: AppHandle, url: String) -> Res<()> {
    let url = normalize::external_url(&url)?;
    app.opener()
        .open_url(url.as_str(), None::<&str>)
        .map_err(|e| {
            tracing::warn!(error = %e, "could not open the browser");
            "Couldn't open your browser.".to_owned()
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_input_is_normalised() {
        let t: TargetInput =
            serde_json::from_value(serde_json::json!({"type": "http", "url": "3000"})).unwrap();
        assert_eq!(
            t.into_target().unwrap().http_url().unwrap().as_str(),
            "http://127.0.0.1:3000/mcp"
        );
        assert!(
            serde_json::from_value::<TargetInput>(
                serde_json::json!({"type": "stdio", "command": "npx"})
            )
            .is_err()
        );
    }

    /// A local server that answers every request with a 404.
    async fn not_found_server() -> u16 {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = Vec::new();
                let mut chunk = [0u8; 4096];
                loop {
                    let n = sock.read(&mut chunk).await.unwrap_or(0);
                    buf.extend_from_slice(&chunk[..n]);
                    let text = String::from_utf8_lossy(&buf).to_ascii_lowercase();
                    let done = text.find("\r\n\r\n").is_some_and(|end| {
                        let len = text
                            .lines()
                            .find_map(|l| l.strip_prefix("content-length:"))
                            .and_then(|v| v.trim().parse::<usize>().ok())
                            .unwrap_or(0);
                        buf.len() >= end + 4 + len
                    });
                    if n == 0 || done {
                        break;
                    }
                }
                let _ = sock
                    .write_all(
                        b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                    )
                    .await;
            }
        });
        port
    }

    #[tokio::test]
    async fn discovery_takes_what_the_user_typed() {
        let port = not_found_server().await;
        let d = discover_input(&port.to_string()).await;
        assert_eq!(
            d.tried,
            [
                format!("http://127.0.0.1:{port}/mcp"),
                format!("http://127.0.0.1:{port}/")
            ]
        );
        assert_eq!(d.url, format!("http://127.0.0.1:{port}/mcp"));
        assert!(
            matches!(d.result, ProbeResult::NotMcp { status: 404, .. }),
            "{d:?}"
        );

        let d = discover_input(&format!("{port}/")).await;
        assert_eq!(d.tried, [format!("http://127.0.0.1:{port}/")]);

        let d = discover_input("https://localhost:1").await;
        assert!(matches!(d.result, ProbeResult::Invalid { .. }), "{d:?}");
    }

    #[test]
    fn endpoint_urls_are_checked() {
        let good = UrlEdit {
            auth_url: Some("https://auth.dev.mcpwarp.io/".into()),
            connect_url: Some("wss://connect.dev.mcpwarp.io".into()),
            web_url: Some("https://web.dev.mcpwarp.io".into()),
        };
        let v = validate_urls(good.clone()).unwrap();
        assert_eq!(v.auth_url.as_deref(), Some("https://auth.dev.mcpwarp.io"));
        let bad = UrlEdit {
            connect_url: Some("https://connect.mcpwarp.io".into()),
            ..good
        };
        assert!(validate_urls(bad).unwrap_err().contains("wss://"));
    }

    #[test]
    fn omitted_endpoint_fields_stay_omitted() {
        let edit: UrlEdit =
            serde_json::from_value(serde_json::json!({"web_url": "https://web.example"})).unwrap();
        let v = validate_urls(edit).unwrap();
        assert_eq!(v.auth_url, None);
        assert_eq!(v.connect_url, None);
        assert_eq!(v.web_url.as_deref(), Some("https://web.example"));
        let pinned: UrlEdit =
            serde_json::from_value(serde_json::json!({"auth_url": null, "connect_url": null}))
                .unwrap();
        assert_eq!(validate_urls(pinned).unwrap(), UrlEdit::default());
    }
}
