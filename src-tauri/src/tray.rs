//! Menu-bar / system-tray icon: connection state at a glance, Open, Pause
//! all servers / Resume all servers, Stop all traffic / Resume traffic, Quit.

use std::sync::Mutex;

use mcpwarp_core::auth::AuthStatus;
use mcpwarp_core::engine::{EngineSnapshot, TunnelHint, TunnelState};
use tauri::image::Image;
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Manager, Wry};

use crate::state::AppState;

const ICON_SIZE: u32 = 44;
const MENU_OPEN: &str = "open";
const MENU_TOGGLE: &str = "toggle-all";
const MENU_TRAFFIC: &str = "traffic";
const MENU_QUIT: &str = "quit";

#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum TrayState {
    Connected,
    Connecting,
    SignedOut,
    Error,
    /// All traffic stopped by the user.
    Stopped,
}

pub fn tray_state(auth: &AuthStatus, tunnel: &TunnelState) -> TrayState {
    if matches!(auth, AuthStatus::SignedOut) {
        return TrayState::SignedOut;
    }
    match tunnel {
        TunnelState::Connected => TrayState::Connected,
        TunnelState::Idle | TunnelState::Dialing => TrayState::Connecting,
        TunnelState::Backoff {
            hint: Some(TunnelHint::ConnectionLimit { .. }),
            ..
        } => TrayState::Error,
        TunnelState::Backoff { .. } => TrayState::Connecting,
        TunnelState::Closed { .. } => TrayState::Error,
        TunnelState::SignedOut => TrayState::SignedOut,
        TunnelState::Stopped => TrayState::Stopped,
    }
}

/// The one-line status shown at the top of the tray menu and as the tooltip.
pub fn status_text(auth: &AuthStatus, tunnel: &TunnelState) -> &'static str {
    if matches!(auth, AuthStatus::SignedOut) || matches!(tunnel, TunnelState::SignedOut) {
        return "Signed out";
    }
    match tunnel {
        TunnelState::Connected => "Connected",
        TunnelState::Idle | TunnelState::Dialing => "Connecting…",
        TunnelState::Backoff {
            hint: Some(TunnelHint::ConnectionLimit { .. }),
            ..
        } => "Too many devices connected",
        TunnelState::Backoff { .. } => "Reconnecting…",
        TunnelState::Closed {
            hint: Some(TunnelHint::UnsupportedVersion { .. }),
            ..
        } => "Update mcpwarp to connect",
        TunnelState::Closed { .. } => "Not connected",
        TunnelState::SignedOut => "Signed out",
        TunnelState::Stopped => "All traffic stopped",
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TrayView {
    state: TrayState,
    text: &'static str,
    /// `None`: no servers, or signed out.
    any_enabled: Option<bool>,
    /// `None`: signed out (or credentials rejected) with traffic running,
    /// so there is nothing to stop.
    traffic_stopped: Option<bool>,
}

fn view(auth: &AuthStatus, snap: &EngineSnapshot) -> TrayView {
    let signed_in = matches!(auth, AuthStatus::SignedIn { .. });
    let stopped = snap.tunnel == TunnelState::Stopped;
    let can_stop = signed_in && snap.tunnel != TunnelState::SignedOut;
    TrayView {
        state: tray_state(auth, &snap.tunnel),
        text: status_text(auth, &snap.tunnel),
        any_enabled: (signed_in && !snap.servers.is_empty())
            .then(|| snap.servers.iter().any(|s| s.enabled)),
        traffic_stopped: (can_stop || stopped).then_some(stopped),
    }
}

/// Managed state: the tray and the menu items it updates.
pub struct Tray {
    icon: TrayIcon<Wry>,
    status: MenuItem<Wry>,
    toggle: MenuItem<Wry>,
    traffic: MenuItem<Wry>,
    last: Mutex<Option<TrayView>>,
}

pub fn build(app: &AppHandle) -> tauri::Result<Tray> {
    let status = MenuItemBuilder::with_id("status", "Starting…")
        .enabled(false)
        .build(app)?;
    let open = MenuItemBuilder::with_id(MENU_OPEN, "Open mcpwarp").build(app)?;
    let toggle = MenuItemBuilder::with_id(MENU_TOGGLE, "Pause all servers")
        .enabled(false)
        .build(app)?;
    let traffic = MenuItemBuilder::with_id(MENU_TRAFFIC, "Stop all traffic")
        .enabled(false)
        .build(app)?;
    let quit = MenuItemBuilder::with_id(MENU_QUIT, "Quit mcpwarp").build(app)?;
    let menu = MenuBuilder::new(app)
        .items(&[&status])
        .separator()
        .items(&[&open, &toggle, &traffic])
        .separator()
        .items(&[&quit])
        .build()?;
    let icon = TrayIconBuilder::with_id("main")
        .icon(render_icon(TrayState::Connecting))
        .tooltip("mcpwarp")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN => crate::show_main_window(app),
            MENU_TOGGLE => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app.state::<AppState>();
                    let pause = state.rt().engine.list().iter().any(|s| s.enabled);
                    state.set_all_enabled(&app, !pause).await;
                });
            }
            MENU_TRAFFIC => {
                let app = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app.state::<AppState>();
                    let stop = state.rt().engine.tunnel_state() != TunnelState::Stopped;
                    if let Err(e) = state.set_traffic_stopped(&app, stop).await {
                        state.notify(&app, e);
                    }
                });
            }
            MENU_QUIT => crate::quit(app),
            _ => {}
        })
        .build(app)?;
    Ok(Tray {
        icon,
        status,
        toggle,
        traffic,
        last: Mutex::new(None),
    })
}

impl Tray {
    /// Applies the latest state; a no-op when nothing visible changed.
    pub fn update(&self, auth: &AuthStatus, snap: &EngineSnapshot) {
        let v = view(auth, snap);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() == Some(&v) {
            return;
        }
        if last.as_ref().is_none_or(|l| l.state != v.state) {
            let _ = self.icon.set_icon(Some(render_icon(v.state)));
        }
        let _ = self.icon.set_tooltip(Some(format!("mcpwarp — {}", v.text)));
        let _ = self.status.set_text(v.text);
        let _ = self.toggle.set_enabled(v.any_enabled.is_some());
        let _ = self.toggle.set_text(if v.any_enabled == Some(false) {
            "Resume all servers"
        } else {
            "Pause all servers"
        });
        let _ = self.traffic.set_enabled(v.traffic_stopped.is_some());
        let _ = self.traffic.set_text(if v.traffic_stopped == Some(true) {
            "Resume traffic"
        } else {
            "Stop all traffic"
        });
        *last = Some(v);
    }
}

/// A neutral ring with a coloured centre: green connected, amber
/// connecting, red error; hollow when signed out, a hollow red ring when
/// traffic is stopped.
pub fn render_icon(state: TrayState) -> Image<'static> {
    Image::new_owned(icon_rgba(state), ICON_SIZE, ICON_SIZE)
}

const RED: [u8; 3] = [217, 64, 54];

fn icon_rgba(state: TrayState) -> Vec<u8> {
    let n = ICON_SIZE as usize;
    let c = (n as f32) / 2.0;
    let ring = if state == TrayState::Stopped {
        RED
    } else {
        [128u8, 128, 128]
    };
    let dot = match state {
        TrayState::Connected => Some([52u8, 168, 83]),
        TrayState::Connecting => Some([232, 160, 32]),
        TrayState::Error => Some(RED),
        TrayState::SignedOut | TrayState::Stopped => None,
    };
    let ring_alpha = if state == TrayState::SignedOut {
        0.6
    } else {
        1.0
    };
    let mut px = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
            let ring_cov = (disc(d, 19.0) - disc(d, 15.0)) * ring_alpha;
            let dot_cov = if dot.is_some() { disc(d, 9.0) } else { 0.0 };
            let (rgb, a) = if dot_cov > 0.0 {
                (dot.unwrap_or(ring), dot_cov)
            } else {
                (ring, ring_cov)
            };
            let i = (y * n + x) * 4;
            px[i..i + 3].copy_from_slice(&rgb);
            px[i + 3] = (a.clamp(0.0, 1.0) * 255.0).round() as u8;
        }
    }
    px
}

/// Anti-aliased coverage of a disc of radius `r` at distance `d`.
fn disc(d: f32, r: f32) -> f32 {
    (r + 0.5 - d).clamp(0.0, 1.0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpwarp_core::auth::AuthMethod;

    fn signed_in() -> AuthStatus {
        AuthStatus::SignedIn {
            method: AuthMethod::Browser,
            account: None,
        }
    }

    #[test]
    fn states() {
        let si = signed_in();
        assert_eq!(
            tray_state(&AuthStatus::SignedOut, &TunnelState::Connected),
            TrayState::SignedOut
        );
        assert_eq!(
            tray_state(&si, &TunnelState::Connected),
            TrayState::Connected
        );
        assert_eq!(
            tray_state(&si, &TunnelState::Dialing),
            TrayState::Connecting
        );
        assert_eq!(
            tray_state(
                &si,
                &TunnelState::Backoff {
                    retry_in_ms: Some(1),
                    hint: None
                }
            ),
            TrayState::Connecting
        );
        let limit = TunnelState::Backoff {
            retry_in_ms: None,
            hint: Some(TunnelHint::ConnectionLimit {
                message: String::new(),
            }),
        };
        assert_eq!(tray_state(&si, &limit), TrayState::Error);
        assert_eq!(status_text(&si, &limit), "Too many devices connected");
        assert_eq!(
            tray_state(&si, &TunnelState::SignedOut),
            TrayState::SignedOut
        );
        assert_eq!(status_text(&si, &TunnelState::SignedOut), "Signed out");
        assert_eq!(tray_state(&si, &TunnelState::Stopped), TrayState::Stopped);
        assert_eq!(
            status_text(&si, &TunnelState::Stopped),
            "All traffic stopped"
        );
        assert_eq!(
            tray_state(&AuthStatus::SignedOut, &TunnelState::Stopped),
            TrayState::SignedOut
        );
    }

    #[test]
    fn traffic_item_follows_the_switch() {
        let snap = |tunnel| EngineSnapshot {
            tunnel,
            servers: Vec::new(),
        };
        let si = signed_in();
        assert_eq!(
            view(&si, &snap(TunnelState::Connected)).traffic_stopped,
            Some(false)
        );
        assert_eq!(
            view(&si, &snap(TunnelState::Stopped)).traffic_stopped,
            Some(true)
        );
        // Credentials rejected: the sign-in screen shows, nothing to stop.
        assert_eq!(
            view(&si, &snap(TunnelState::SignedOut)).traffic_stopped,
            None
        );
        // Signed out: only starting again is offered.
        assert_eq!(
            view(&AuthStatus::SignedOut, &snap(TunnelState::Idle)).traffic_stopped,
            None
        );
        assert_eq!(
            view(&AuthStatus::SignedOut, &snap(TunnelState::Stopped)).traffic_stopped,
            Some(true)
        );
    }

    #[test]
    fn icons_differ_by_state() {
        let all = [
            TrayState::Connected,
            TrayState::Connecting,
            TrayState::Error,
            TrayState::SignedOut,
            TrayState::Stopped,
        ]
        .map(icon_rgba);
        for (i, a) in all.iter().enumerate() {
            assert_eq!(a.len(), (ICON_SIZE * ICON_SIZE * 4) as usize);
            for b in &all[i + 1..] {
                assert_ne!(a, b);
            }
        }
        // Corners are transparent.
        assert_eq!(all[0][3], 0);
    }
}
