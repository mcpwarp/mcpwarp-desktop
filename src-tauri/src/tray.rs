//! Menu-bar / system-tray icon: connection state at a glance, Open,
//! Settings, Dashboard, Docs, Pause all servers / Resume all servers, Stop
//! all traffic / Resume traffic, Quit.
//!
//! Presence: the icon can be hidden, and "tray only" drops the Dock icon
//! (macOS) or taskbar button (Windows). Tray only always keeps the icon, so
//! the app can't become unreachable; [`edit_presence`] refuses the
//! combination and [`normalise_presence`] repairs a hand-edited file.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};

use mcpwarp_core::auth::AuthStatus;
use mcpwarp_core::config::AppConfig;
use mcpwarp_core::engine::{EngineSnapshot, TunnelHint, TunnelState};
use serde::Serialize;
use tauri::image::Image;
use tauri::menu::{MenuBuilder, MenuItem, MenuItemBuilder};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, Wry};

use crate::events;
use crate::state::AppState;

/// macOS shows the icon 18 pt high, so 36 px is an exact @2x. Windows
/// trays are 16 px at 100% and 32 px at 200%; 32 halves cleanly to 16.
const ICON_SIZE: u32 = if cfg!(target_os = "macos") { 36 } else { 32 };
const MENU_OPEN: &str = "open";
const MENU_SETTINGS: &str = "settings";
const MENU_DASHBOARD: &str = "dashboard";
const MENU_DOCS: &str = "docs";
const MENU_TOGGLE: &str = "toggle-all";
const MENU_TRAFFIC: &str = "traffic";
const MENU_QUIT: &str = "quit";

/// Mirrors `DOCS_URL` in `src/lib/docs.ts` (a test keeps them equal).
const DOCS_URL: &str = "https://mcpwarp.io/docs/";

/// Where tray only is offered. Not Linux: a tray isn't guaranteed there
/// (GNOME), so hiding the taskbar entry could leave no way back in.
pub const TRAY_ONLY_SUPPORTED: bool = cfg!(any(target_os = "macos", windows));

const ICON_REQUIRED: &str = if cfg!(target_os = "macos") {
    "mcpwarp keeps its menu-bar icon while it's hidden from the Dock."
} else {
    "mcpwarp keeps its tray icon while it's hidden from the taskbar."
};
const TRAY_ONLY_UNSUPPORTED: &str = "This system can't hide mcpwarp from the taskbar.";

/// What `presence_set` returns and `snapshot` carries.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct PresenceView {
    /// The tray icon is shown; always while `tray_only` is on.
    pub icon: bool,
    pub tray_only: bool,
    pub tray_only_supported: bool,
    /// `macos`, `windows` or `linux`: picks "menu bar" or "system tray" words.
    pub platform: &'static str,
}

pub fn presence(cfg: &AppConfig, supported: bool) -> PresenceView {
    let tray_only = supported && cfg.tray_only;
    PresenceView {
        icon: tray_only || !cfg.hide_tray_icon,
        tray_only,
        tray_only_supported: supported,
        platform: std::env::consts::OS,
    }
}

/// Applies a settings change. `tray_only` goes first, so turning it off and
/// hiding the icon in one call works; turning it on shows the icon. A
/// refused edit changes nothing.
pub fn edit_presence(
    cfg: &mut AppConfig,
    icon: Option<bool>,
    tray_only: Option<bool>,
    supported: bool,
) -> Result<(), &'static str> {
    let (mut hide, mut only) = (cfg.hide_tray_icon, cfg.tray_only);
    if let Some(on) = tray_only {
        if on && !supported {
            return Err(TRAY_ONLY_UNSUPPORTED);
        }
        only = on;
        if on {
            hide = false;
        }
    }
    if let Some(show) = icon {
        if !show && supported && only {
            return Err(ICON_REQUIRED);
        }
        hide = !show;
    }
    (cfg.hide_tray_icon, cfg.tray_only) = (hide, only);
    Ok(())
}

/// A file with both switches set (edited by hand) keeps the icon, and
/// keeps it once tray only is turned off too.
pub fn normalise_presence(cfg: &mut AppConfig, supported: bool) {
    if supported && cfg.tray_only {
        cfg.hide_tray_icon = false;
    }
}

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
    /// In the cache: the look actually shown.
    look: Look,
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
        look: look(tray_state(auth, &snap.tunnel)),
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
    tray_only: AtomicBool,
    icon_shown: AtomicBool,
}

pub fn build(app: &AppHandle) -> tauri::Result<Tray> {
    let status = MenuItemBuilder::with_id("status", "Starting…")
        .enabled(false)
        .build(app)?;
    let open = MenuItemBuilder::with_id(MENU_OPEN, "Open mcpwarp").build(app)?;
    let settings = MenuItemBuilder::with_id(MENU_SETTINGS, "Settings…").build(app)?;
    let dashboard = MenuItemBuilder::with_id(MENU_DASHBOARD, "Dashboard").build(app)?;
    let docs = MenuItemBuilder::with_id(MENU_DOCS, "Docs").build(app)?;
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
        .items(&[&open, &settings])
        .separator()
        .items(&[&dashboard, &docs])
        .separator()
        .items(&[&toggle, &traffic])
        .separator()
        .items(&[&quit])
        .build()?;
    let icon = TrayIconBuilder::with_id("main")
        .icon(render_icon(Look::Neutral))
        .icon_as_template(Look::Neutral.is_template())
        .tooltip("mcpwarp")
        .menu(&menu)
        .on_menu_event(|app, event| match event.id().as_ref() {
            MENU_OPEN => crate::show_main_window(app),
            MENU_SETTINGS => open_settings(app),
            MENU_DASHBOARD => open_dashboard(app),
            MENU_DOCS => open_docs(app),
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
        tray_only: AtomicBool::new(false),
        icon_shown: AtomicBool::new(true),
    })
}

pub(crate) fn open_settings(app: &AppHandle) {
    crate::show_main_window(app);
    let _ = app.emit(events::SETTINGS_OPEN, ());
}

pub(crate) fn open_dashboard(app: &AppHandle) {
    if let Some(state) = app.try_state::<AppState>() {
        let url = state
            .rt()
            .endpoints
            .web_url
            .trim_end_matches('/')
            .to_owned();
        open_link(app, &url);
    }
}

pub(crate) fn open_docs(app: &AppHandle) {
    open_link(app, DOCS_URL);
}

fn open_link(app: &AppHandle, url: &str) {
    if let Err(e) = crate::commands::open_external(app, url)
        && let Some(state) = app.try_state::<AppState>()
    {
        state.notify(app, e);
    }
}

/// From `setup`, before the window is first shown. The macOS Dock policy
/// is set earlier, before the event loop runs (see `run`).
pub fn init_presence(app: &tauri::App, view: PresenceView) {
    let tray = app.state::<Tray>();
    tray.show_icon(view.icon);
    tray.tray_only.store(view.tray_only, Ordering::SeqCst);
    #[cfg(windows)]
    if view.tray_only
        && let Some(w) = app.get_webview_window(crate::MAIN_WINDOW)
        && let Err(e) = w.set_skip_taskbar(true)
    {
        tracing::warn!(error = %e, "could not change the taskbar button");
    }
}

impl Tray {
    #[cfg(windows)]
    pub fn tray_only(&self) -> bool {
        self.tray_only.load(Ordering::SeqCst)
    }

    /// Whether the icon is shown now (as last set, not as saved).
    pub fn icon_shown(&self) -> bool {
        self.icon_shown.load(Ordering::SeqCst)
    }

    /// On failure the icon stays as it was, and so does `icon_shown`.
    fn show_icon(&self, visible: bool) {
        match self.icon.set_visible(visible) {
            Ok(()) => self.icon_shown.store(visible, Ordering::SeqCst),
            Err(e) => tracing::warn!(error = %e, "could not show or hide the tray icon"),
        }
    }

    /// Applies a settings change at runtime.
    pub fn apply_presence(&self, app: &AppHandle, view: PresenceView) {
        self.show_icon(view.icon);
        if self.tray_only.swap(view.tray_only, Ordering::SeqCst) != view.tray_only {
            set_tray_only(app, view.tray_only);
        }
    }
    /// Applies the latest state; a no-op when nothing visible changed.
    pub fn update(&self, auth: &AuthStatus, snap: &EngineSnapshot) {
        let mut v = view(auth, snap);
        let mut last = self.last.lock().unwrap_or_else(|e| e.into_inner());
        if last.as_ref() == Some(&v) {
            return;
        }
        // The builder starts on the neutral look.
        let shown = last.as_ref().map_or(Look::Neutral, |l| l.look);
        if v.look != shown {
            // Not `set_icon`, which turns the template flag off on macOS.
            if let Err(e) = self
                .icon
                .set_icon_with_as_template(Some(render_icon(v.look)), v.look.is_template())
            {
                tracing::warn!(error = %e, "could not change the tray icon");
                // Cached as still shown, so the next update tries again.
                v.look = shown;
            }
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

fn set_tray_only(app: &AppHandle, on: bool) {
    #[cfg(target_os = "macos")]
    {
        let policy = if on {
            tauri::ActivationPolicy::Accessory
        } else {
            tauri::ActivationPolicy::Regular
        };
        if let Err(e) = app.set_activation_policy(policy) {
            tracing::warn!(error = %e, "could not change the Dock icon");
        }
        // A policy change can deactivate the app and drop the open window
        // behind others; going back to Regular needs activating to bring
        // the menu bar back.
        if app
            .get_webview_window(crate::MAIN_WINDOW)
            .is_some_and(|w| w.is_visible().unwrap_or(false))
        {
            crate::show_main_window(app);
        }
    }
    #[cfg(windows)]
    if let Some(w) = app.get_webview_window(crate::MAIN_WINDOW)
        && let Err(e) = w.set_skip_taskbar(on)
    {
        tracing::warn!(error = %e, "could not change the taskbar button");
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = (app, on);
}

/// What the icon shows: green when connected, one neutral look for every
/// other state (the menu's status line has the detail).
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Look {
    Connected,
    Neutral,
}

pub fn look(state: TrayState) -> Look {
    if state == TrayState::Connected {
        Look::Connected
    } else {
        Look::Neutral
    }
}

/// macOS tints a template image to suit the menu bar; elsewhere the
/// neutral look carries its own contrast.
const TEMPLATE: bool = cfg!(target_os = "macos");
const GREEN: [u8; 3] = [52, 168, 83];
/// Off macOS: a mid grey reads against light and dark taskbars by itself;
/// the dark outline adds contrast on light ones.
const GREY: [u8; 3] = [160, 160, 160];
const OUTLINE: [u8; 3] = [40, 40, 40];

/// Radii in a 44 px design, scaled to [`ICON_SIZE`].
struct Shape {
    ring: (f32, f32),
    dot: f32,
    /// Outline width on both sides of each part; 0 for none.
    edge: f32,
}

/// The template: a 4 px ring and a wide centre dot.
const PLAIN: Shape = Shape {
    ring: (15.0, 19.0),
    dot: 9.0,
    edge: 0.0,
};
/// Off macOS the outline is 3 px, so it survives the scale down to 16 px;
/// the dot is smaller to keep a gap to the ring.
const OUTLINED: Shape = Shape {
    ring: (15.0, 18.0),
    dot: 6.0,
    edge: 3.0,
};

impl Look {
    pub const fn is_template(self) -> bool {
        TEMPLATE && matches!(self, Look::Neutral)
    }
}

/// One ring for both looks, so the change reads as a state change.
/// Connected: a green ring and centre dot. Neutral: the hollow ring, in
/// black as a macOS template image, or mid grey outlined in dark
/// elsewhere (both looks get the outline there).
pub fn render_icon(look: Look) -> Image<'static> {
    Image::new_owned(
        icon_rgba(look, TEMPLATE, ICON_SIZE as usize),
        ICON_SIZE,
        ICON_SIZE,
    )
}

fn icon_rgba(look: Look, template: bool, n: usize) -> Vec<u8> {
    let c = (n as f32) / 2.0;
    let s = n as f32 / 44.0;
    let (fill, dot) = match look {
        Look::Connected => (GREEN, true),
        Look::Neutral if template => ([0, 0, 0], false),
        Look::Neutral => (GREY, false),
    };
    let outlined = !template;
    let shape = if outlined { &OUTLINED } else { &PLAIN };
    let (inner, outer, dot_r, edge) = (
        shape.ring.0 * s,
        shape.ring.1 * s,
        shape.dot * s,
        shape.edge * s,
    );
    let mut px = vec![0u8; n * n * 4];
    for y in 0..n {
        for x in 0..n {
            let d = ((x as f32 + 0.5 - c).powi(2) + (y as f32 + 0.5 - c).powi(2)).sqrt();
            let mut fill_cov = disc(d, outer) - disc(d, inner);
            let mut edge_cov = disc(d, outer + edge) - disc(d, inner - edge);
            if dot {
                fill_cov += disc(d, dot_r);
                edge_cov += disc(d, dot_r + edge);
            }
            let (rgb, a) = if outlined && edge_cov > 0.0 {
                let t = (fill_cov / edge_cov).clamp(0.0, 1.0);
                let mix = |o: u8, f: u8| (o as f32 + (f as f32 - o as f32) * t).round() as u8;
                (
                    [
                        mix(OUTLINE[0], fill[0]),
                        mix(OUTLINE[1], fill[1]),
                        mix(OUTLINE[2], fill[2]),
                    ],
                    edge_cov,
                )
            } else {
                (fill, fill_cov)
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
    fn presence_never_leaves_the_app_unreachable() {
        let cfg = AppConfig::default();
        let v = presence(&cfg, true);
        assert!(v.icon && !v.tray_only && v.tray_only_supported);

        let mut cfg = AppConfig::default();
        edit_presence(&mut cfg, Some(false), None, true).unwrap();
        assert!(!presence(&cfg, true).icon);
        // Tray only brings the icon back and keeps it.
        edit_presence(&mut cfg, None, Some(true), true).unwrap();
        assert!(presence(&cfg, true).icon && presence(&cfg, true).tray_only);
        assert_eq!(
            edit_presence(&mut cfg, Some(false), None, true),
            Err(ICON_REQUIRED)
        );
        assert!(!cfg.hide_tray_icon);
        // Both in one call: tray only goes first.
        edit_presence(&mut cfg, Some(false), Some(false), true).unwrap();
        let v = presence(&cfg, true);
        assert!(!v.icon && !v.tray_only);

        let mut linux = AppConfig::default();
        assert_eq!(
            edit_presence(&mut linux, None, Some(true), false),
            Err(TRAY_ONLY_UNSUPPORTED)
        );
        edit_presence(&mut linux, Some(false), Some(false), false).unwrap();
        assert!(!presence(&linux, false).icon);
    }

    #[test]
    fn every_edit_keeps_a_way_in() {
        let bools = [false, true];
        let opts = [None, Some(false), Some(true)];
        for supported in bools {
            for (hide, only) in bools.into_iter().flat_map(|h| bools.map(|o| (h, o))) {
                let mut start = AppConfig {
                    hide_tray_icon: hide,
                    tray_only: only,
                    ..AppConfig::default()
                };
                normalise_presence(&mut start, supported);
                for icon in opts {
                    for tray_only in opts {
                        let case = format!("{supported} {hide} {only} {icon:?} {tray_only:?}");
                        let mut cfg = start.clone();
                        match edit_presence(&mut cfg, icon, tray_only, supported) {
                            Ok(()) => {
                                let v = presence(&cfg, supported);
                                // The view derives the icon from tray only, so the
                                // stored flags are what must agree: turning tray
                                // only off later then can't hide the icon.
                                assert!(
                                    !(supported && cfg.tray_only && cfg.hide_tray_icon),
                                    "{case}"
                                );
                                if let Some(i) = icon {
                                    assert_eq!(v.icon, i, "{case}");
                                }
                                if let Some(t) = tray_only {
                                    assert_eq!(v.tray_only, t, "{case}");
                                }
                            }
                            Err(_) => assert_eq!(cfg, start, "{case}"),
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn hand_edited_presence_keeps_the_icon() {
        let mut cfg = AppConfig {
            hide_tray_icon: true,
            tray_only: true,
            ..AppConfig::default()
        };
        assert!(presence(&cfg, true).icon);
        normalise_presence(&mut cfg, true);
        assert!(!cfg.hide_tray_icon);
        edit_presence(&mut cfg, None, Some(false), true).unwrap();
        assert!(presence(&cfg, true).icon);
        // Where tray only doesn't exist, the flag means nothing.
        let mut other = AppConfig {
            hide_tray_icon: true,
            tray_only: true,
            ..AppConfig::default()
        };
        normalise_presence(&mut other, false);
        let v = presence(&other, false);
        assert!(!v.icon && !v.tray_only);
    }

    #[test]
    fn docs_url_matches_the_ui() {
        let ts = include_str!("../../src/lib/docs.ts");
        assert!(ts.contains(&format!("export const DOCS_URL = \"{DOCS_URL}\";")));
    }

    #[test]
    fn only_connected_is_green() {
        let all = [
            TrayState::Connected,
            TrayState::Connecting,
            TrayState::Error,
            TrayState::SignedOut,
            TrayState::Stopped,
        ];
        for s in all {
            let want = if s == TrayState::Connected {
                Look::Connected
            } else {
                Look::Neutral
            };
            assert_eq!(look(s), want, "{s:?}");
        }
        assert!(!Look::Connected.is_template());
        assert_eq!(Look::Neutral.is_template(), cfg!(target_os = "macos"));
    }

    #[test]
    fn only_connected_and_signed_in_is_green() {
        let hint = || {
            Some(TunnelHint::ConnectionLimit {
                message: String::new(),
            })
        };
        let tunnels = [
            TunnelState::Idle,
            TunnelState::Dialing,
            TunnelState::Connected,
            TunnelState::Backoff {
                retry_in_ms: Some(1),
                hint: None,
            },
            TunnelState::Backoff {
                retry_in_ms: None,
                hint: hint(),
            },
            TunnelState::Closed {
                fatal: false,
                hint: None,
            },
            TunnelState::Closed {
                fatal: true,
                hint: hint(),
            },
            TunnelState::SignedOut,
            TunnelState::Stopped,
        ];
        for auth in [signed_in(), AuthStatus::SignedOut] {
            for tunnel in &tunnels {
                let snap = EngineSnapshot {
                    tunnel: tunnel.clone(),
                    servers: Vec::new(),
                };
                let green = *tunnel == TunnelState::Connected && auth != AuthStatus::SignedOut;
                let want = if green {
                    Look::Connected
                } else {
                    Look::Neutral
                };
                assert_eq!(view(&auth, &snap).look, want, "{auth:?} {tunnel:?}");
            }
        }
    }

    #[test]
    fn icons_are_visible_in_both_looks() {
        for n in [32, 36, 44] {
            let s = n as f32 / 44.0;
            let at = |px: &[u8], r: f32| {
                // The pixel whose centre is about `r` from the middle.
                let x = n / 2 + (r * s - 0.5).round() as usize;
                let i = (n / 2 * n + x) * 4;
                [px[i], px[i + 1], px[i + 2], px[i + 3]]
            };
            for template in [true, false] {
                let ring = if template { 17.0 } else { 16.5 };
                for l in [Look::Connected, Look::Neutral] {
                    let case = format!("{n} {template} {l:?}");
                    let px = icon_rgba(l, template, n);
                    assert_eq!(px.len(), n * n * 4);
                    assert_eq!(px[3], 0, "corner {case}");
                    // Full strength: nothing is faded.
                    let on_ring = at(&px, ring);
                    assert_eq!(on_ring[3], 255, "{case}");
                    let mid = at(&px, 0.0);
                    let want = match (l, template) {
                        (Look::Connected, _) => GREEN,
                        (Look::Neutral, true) => [0, 0, 0],
                        (Look::Neutral, false) => GREY,
                    };
                    assert_eq!(on_ring[..3], want, "{case}");
                    match l {
                        Look::Connected => assert_eq!(mid, [GREEN[0], GREEN[1], GREEN[2], 255]),
                        Look::Neutral => assert_eq!(mid[3], 0, "hollow {case}"),
                    }
                    if !template {
                        assert_eq!(
                            at(&px, 19.5),
                            [OUTLINE[0], OUTLINE[1], OUTLINE[2], 255],
                            "{case}"
                        );
                    }
                }
            }
        }
    }
}
