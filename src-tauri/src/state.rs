//! App state: endpoints, auth, the engine, config persistence, and the one
//! task that forwards engine and auth changes to the UI and the tray.
//!
//! Config persistence: every command that changes servers (add, remove,
//! pause/resume, pause all) writes `config.json` once it succeeds, from the
//! engine's resulting list. Writes are serialised and atomic.
//!
//! Endpoint settings: `settings_set` saves them and restarts the runtime in
//! place (new auth manager and engine, same servers), so they take effect at
//! once. A different auth URL is a different keychain account, so the user
//! may have to sign in again. Commands that change state hold
//! [`AppState::guard`] so none of them lands on the old runtime mid-swap.
//!
//! Stop all traffic: `traffic_stopped` in `config.json` and the engine's
//! kill switch agree; every runtime is spawned with it. Keep awake: the
//! assertion follows [`should_hold`], re-evaluated by
//! [`AppState::reconcile_keep_awake`] whenever one of its inputs changes.
//! Update check: on unless `skip_update_check`; see [`Updates`].
//!
//! Child processes: one [`ProcessManager`] for the app's lifetime, shared
//! by every runtime, so an endpoint restart keeps children running. They
//! run only while signed in: none starts at launch until stored
//! credentials are loaded, and signing out (or the tunnel refusing the
//! credentials) stops them until the next sign-in, without pausing their
//! servers. Only the one read of the stored credentials, at launch or
//! later if that failed ([`AppState::finish_boot`], once), a fresh sign-in
//! ([`AppState::follow_sign_in`]: `start_after_sign_in`) or the tunnel
//! welcoming the app again after a refusal starts them; an endpoint
//! restart hands its new engine the sign-in state it loaded, so signed in
//! the children keep running and signed out they stop (if it couldn't
//! read them, the later read starts them, as at launch). Auth changes only
//! ever stop them ([`AppState::follow_sign_out`]). Stop all traffic leaves
//! them alone; Quit stops them alongside the tunnel. It gets the bundled
//! [`Runtimes`] resolved at startup.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use mcpwarp_core::auth::{AuthConfig, AuthError, AuthManager, AuthStatus, KeyringStore};
use mcpwarp_core::config::{AppConfig, ConfigError, Target};
use mcpwarp_core::engine::{
    EngineHandle, EngineOptions, ServerState, ServerView, TAKEN_OVER, TunnelState, WsMixerConnector,
};
use mcpwarp_core::logs::LogBook;
use mcpwarp_core::processes::{
    Dirs, KeychainSecrets, PackageRef, ProcessLauncher, ProcessManager, Runtimes,
};
use mcpwarp_core::relay::RelayConfig;
use mcpwarp_core::settings::Endpoints;
use serde::Serialize;
use tauri::async_runtime::JoinHandle;
use tauri::{AppHandle, Emitter, Manager};
use tokio::sync::broadcast::error::RecvError;

use crate::awake::{Awake, should_hold};
use crate::events::{self, AuthChanged, FlowOutcome};
use crate::tray::{self, PresenceView, TRAY_ONLY_SUPPORTED, Tray};
use crate::update::{UpdateView, Updates};

const TOO_NEW: &str = "This settings file was made by a newer mcpwarp.";
const KEEP_AWAKE_FAILED: &str = "Couldn't keep this computer awake on this system.";
const TRAFFIC_STOP_UNSAVED: &str = "Traffic stopped, but the setting can't be saved because the settings file couldn't be read. It will start again next launch.";

/// How long quitting or restarting waits for the tunnel to close, and a
/// shutdown for everything else; above the engine's own `SHUTDOWN_BUDGET`
/// (unregister wait + graceful close).
pub const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);
/// Rejected servers are retried at most this often when the window gains
/// focus (the user may be back from fixing the cause on the dashboard).
pub const FOCUS_RETRY_INTERVAL: Duration = Duration::from_secs(2);

/// One auth manager + engine for one set of endpoints.
pub struct Runtime {
    pub endpoints: Endpoints,
    pub auth: AuthManager,
    pub engine: EngineHandle,
    forwarder: JoinHandle<()>,
}

pub struct AppState {
    rt: RwLock<Arc<Runtime>>,
    logs: LogBook,
    processes: ProcessManager,
    /// The bundled Node.js and uv, resolved once at startup.
    runtimes: Runtimes,
    /// Serialises add / remove / set-env, which pair keychain and config
    /// writes for one name.
    servers_lock: tokio::sync::Mutex<()>,
    config_path: PathBuf,
    config: tokio::sync::Mutex<AppConfig>,
    /// Serialises `set_presence`; see there.
    presence_lock: tokio::sync::Mutex<()>,
    /// Holds the boot state and serialises `follow_sign_in`,
    /// `follow_sign_out`, `finish_boot` and a restart's runtime swap; see
    /// there.
    sign_in_lock: tokio::sync::Mutex<Boot>,
    /// The config existed but couldn't be read, so saving would overwrite
    /// it with an empty one. Saves are refused until a restart.
    config_read_failed: bool,
    device_flow: std::sync::Mutex<Option<JoinHandle<()>>>,
    /// Commands hold it for reading, a runtime restart for writing.
    restart: tokio::sync::RwLock<()>,
    /// Startup notices not yet handed to the UI.
    notices: std::sync::Mutex<Vec<String>>,
    last_focus_retry: std::sync::Mutex<Option<Instant>>,
    /// Whoever sets it ends the app: Quit, or an update that restarts it.
    pub(crate) quitting: AtomicBool,
    /// Held while an update replaces the app's files; Quit waits for it.
    pub(crate) replacing: tokio::sync::Mutex<()>,
    shutdown_once: tokio::sync::OnceCell<()>,
    shut_down: AtomicBool,
    awake: Awake,
    update: Updates,
}

/// What `snapshot` returns: everything the UI rebuilds from.
#[derive(Clone, Debug, Serialize)]
pub struct AppSnapshot {
    pub auth: AuthStatus,
    pub tunnel: TunnelState,
    pub servers: Vec<ServerView>,
    pub notices: Vec<String>,
    pub keep_awake: KeepAwakeView,
    pub presence: PresenceView,
    pub features: Features,
    pub update: UpdateView,
}

/// What this build or setup turns on.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct Features {
    /// Both bundled runtimes (Node.js and uv) are in this copy.
    pub runtimes: bool,
}

/// The keep-awake setting and whether the assertion is held right now.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
pub struct KeepAwakeView {
    pub enabled: bool,
    pub held: bool,
}

/// What `settings_get` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct SettingsView {
    pub auth_url: String,
    pub connect_url: String,
    pub web_url: String,
    pub defaults: UrlSet,
    /// Fields pinned by `MCPWARP_*` environment variables; edits to them
    /// are saved but the environment wins.
    pub env_overrides: Vec<&'static str>,
    pub keep_awake: KeepAwakeView,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, serde::Deserialize)]
pub struct UrlSet {
    pub auth_url: String,
    pub connect_url: String,
    pub web_url: String,
}

/// What `settings_set` accepts. A missing field keeps its saved value, so
/// fields pinned by the environment are never copied into `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Deserialize)]
pub struct UrlEdit {
    #[serde(default)]
    pub auth_url: Option<String>,
    #[serde(default)]
    pub connect_url: Option<String>,
    #[serde(default)]
    pub web_url: Option<String>,
}

const ENV_KEYS: [(&str, &str); 3] = [
    ("MCPWARP_AUTH_URL", "auth_url"),
    ("MCPWARP_CONNECT_URL", "connect_url"),
    ("MCPWARP_WEB_URL", "web_url"),
];

/// Saved overrides (or defaults), then `MCPWARP_*` env on top.
pub fn effective_endpoints(saved: Option<&Endpoints>) -> Endpoints {
    saved
        .cloned()
        .unwrap_or_default()
        .with_overrides(|k| std::env::var(k).ok())
}

fn env_overrides() -> Vec<&'static str> {
    ENV_KEYS
        .iter()
        .filter(|(k, _)| std::env::var(k).is_ok_and(|v| !v.trim().is_empty()))
        .map(|(_, f)| *f)
        .collect()
}

impl AppState {
    /// Builds the first runtime from the config [`load_launch_config`]
    /// read. Must run inside the async runtime. Credentials are loaded
    /// later (see [`Self::boot`]) so a keychain prompt cannot block window
    /// creation.
    pub fn new(
        app: &AppHandle,
        config_path: PathBuf,
        loaded: LoadedConfig,
        data_dir: PathBuf,
        cache_dir: PathBuf,
        runtimes: Runtimes,
    ) -> Result<Self, String> {
        let (config, notice, config_read_failed) = loaded;
        let endpoints = effective_endpoints(config.endpoints.as_ref());
        let logs = LogBook::default();
        // Sweeps children a previous run left behind before any start.
        let processes = ProcessManager::new(
            Arc::new(ProcessLauncher::default()),
            Dirs {
                run: data_dir.join("run"),
                servers: data_dir.join("servers"),
                data: data_dir,
                cache: cache_dir,
            },
            Arc::new(KeychainSecrets::new(KeyringStore)),
            logs.clone(),
        )
        .with_runtimes(runtimes.clone());
        let auth = new_auth(&endpoints)?;
        let referenced = packages_of(&config.servers);
        let check_updates = !config.skip_update_check;
        let rt = spawn_runtime(
            app,
            endpoints,
            auth,
            EngineStart {
                servers: config.servers.clone(),
                traffic_stopped: config.traffic_stopped,
                // Until `finish_boot` or a sign-in signs the engine in.
                signed_in: false,
            },
            logs.clone(),
            processes.clone(),
        );
        let state = Self {
            rt: RwLock::new(Arc::new(rt)),
            logs,
            processes,
            runtimes,
            servers_lock: tokio::sync::Mutex::new(()),
            config_path,
            config: tokio::sync::Mutex::new(config),
            presence_lock: tokio::sync::Mutex::new(()),
            sign_in_lock: tokio::sync::Mutex::new(Boot::Owed),
            config_read_failed,
            device_flow: std::sync::Mutex::new(None),
            restart: tokio::sync::RwLock::new(()),
            notices: std::sync::Mutex::new(Vec::new()),
            last_focus_retry: std::sync::Mutex::new(None),
            quitting: AtomicBool::new(false),
            replacing: tokio::sync::Mutex::new(()),
            shutdown_once: tokio::sync::OnceCell::new(),
            shut_down: AtomicBool::new(false),
            awake: Awake::new(),
            update: Updates::default(),
        };
        state.update.set(app, check_updates);
        // A config moved aside or from a newer app: its servers aren't
        // known, so their installs must not be collected.
        let config_trusted = notice.is_none();
        if let Some(n) = notice {
            state.notify(app, n);
        }
        tauri::async_runtime::spawn(forward_progress(app.clone(), state.processes.clone()));
        // Installs left by servers removed while mcpwarp wasn't running.
        if config_trusted {
            let pm = state.processes.clone();
            tauri::async_runtime::spawn(async move {
                pm.gc_installs(referenced).await;
            });
        }
        Ok(state)
    }

    /// Removes package installs no saved server uses, in the background.
    pub fn collect_installs(&self) {
        let referenced = packages_of(
            &self
                .rt()
                .engine
                .list()
                .iter()
                .map(|s| s.config())
                .collect::<Vec<_>>(),
        );
        let pm = self.processes.clone();
        tauri::async_runtime::spawn(async move {
            pm.gc_installs(referenced).await;
        });
    }

    pub fn rt(&self) -> Arc<Runtime> {
        self.rt.read().unwrap_or_else(|e| e.into_inner()).clone()
    }

    pub fn processes(&self) -> &ProcessManager {
        &self.processes
    }

    pub fn runtimes(&self) -> &Runtimes {
        &self.runtimes
    }

    pub fn updates(&self) -> &Updates {
        &self.update
    }

    pub async fn servers_lock(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.servers_lock.lock().await
    }

    /// Replaces a server's env values in the keychain; empty deletes them.
    pub async fn save_env(&self, name: &str, env: &BTreeMap<String, String>) -> Result<(), String> {
        let secrets = self.processes.secrets().clone();
        let (name, env) = (name.to_owned(), env.clone());
        tauri::async_runtime::spawn_blocking(move || secrets.save_env(&name, &env))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| {
                tracing::warn!(error = %e, "saving server settings");
                crate::errors::secrets(&e)
            })
    }

    pub async fn load_env(&self, name: &str) -> Result<BTreeMap<String, String>, String> {
        let secrets = self.processes.secrets().clone();
        let name = name.to_owned();
        tauri::async_runtime::spawn_blocking(move || secrets.load_env(&name))
            .await
            .map_err(|e| e.to_string())?
            .map_err(|e| {
                tracing::warn!(error = %e, "reading server settings");
                crate::errors::secrets(&e)
            })
    }

    pub fn features(&self) -> Features {
        Features {
            runtimes: self.runtimes.complete(),
        }
    }

    /// Held by every command that changes state, so a runtime restart
    /// cannot swap the engine or auth manager underneath it.
    pub async fn guard(&self) -> tokio::sync::RwLockReadGuard<'_, ()> {
        self.restart.read().await
    }

    /// Shows a dismissible banner. Kept until the UI's next `snapshot`, in
    /// case the window was not listening yet.
    pub fn notify(&self, app: &AppHandle, message: String) {
        tracing::info!(message, "notice");
        self.notices
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(message.clone());
        let _ = app.emit(events::NOTICE, message);
    }

    /// Auth, tunnel and servers read together, with no restart in between.
    pub async fn snapshot(&self, app: &AppHandle) -> AppSnapshot {
        let _guard = self.guard().await;
        if let Err(e) = self.load_auth(app).await {
            tracing::warn!(error = %e, "auth status");
        }
        let rt = self.rt();
        let engine = rt.engine.snapshot();
        let keep_awake = self.keep_awake().await;
        let presence = self.presence().await;
        let features = self.features();
        AppSnapshot {
            auth: rt.auth.status(),
            tunnel: engine.tunnel,
            servers: engine.servers,
            notices: std::mem::take(&mut *self.notices.lock().unwrap_or_else(|e| e.into_inner())),
            keep_awake,
            presence,
            features,
            update: self.update.view(),
        }
    }

    /// The window gained focus: retry rejected servers, at most once per
    /// [`FOCUS_RETRY_INTERVAL`]. A server taken over by another connection
    /// is never retried here (MCPWARP.md §3.3: no ping-pong).
    pub fn retry_on_focus(&self, app: &AppHandle) {
        if self.quitting.load(Ordering::SeqCst) {
            return;
        }
        let any_rejected = self.rt().engine.list().iter().any(|s| {
            s.enabled
                && matches!(&s.state, ServerState::Rejected { code, .. } if code.as_str() != TAKEN_OVER)
        });
        if !any_rejected {
            return;
        }
        {
            let mut last = self
                .last_focus_retry
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let now = Instant::now();
            if !focus_retry_due(*last, now) {
                return;
            }
            *last = Some(now);
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app.state::<AppState>();
            let _guard = state.guard().await;
            if let Err(e) = state.rt().engine.retry_rejected().await {
                tracing::debug!(error = %e, "retry on focus");
            }
        });
    }

    /// Loads stored credentials and, if there are any, starts the servers'
    /// processes, then the tunnel ([`Self::finish_boot`]). If they can't be
    /// read now, the next [`Self::load_auth`] that reads them does it.
    pub async fn boot(&self, app: &AppHandle) {
        match self.load_auth(app).await {
            Ok(AuthStatus::SignedIn { .. }) => {}
            Ok(AuthStatus::SignedOut) => tracing::info!("not signed in"),
            Err(e) => tracing::warn!(error = %e, "could not load stored credentials"),
        }
        self.reconcile_keep_awake(app).await;
    }

    /// Loads stored credentials unless something already has, and returns
    /// the status. Idempotent: waits for a load that is running. The one
    /// call that reads them signed in finishes the boot, in the background.
    pub async fn load_auth(&self, app: &AppHandle) -> Result<AuthStatus, AuthError> {
        let rt = self.rt();
        if let Some(AuthStatus::SignedIn { .. }) = rt.auth.load().await? {
            let app = app.clone();
            let rt = rt.clone();
            tauri::async_runtime::spawn(async move {
                app.state::<AppState>().finish_boot(&rt).await;
            });
        }
        Ok(rt.auth.status())
    }

    /// Signs the engine in and starts the servers' processes, then the
    /// tunnel (the engine ignores that start while traffic is stopped), for
    /// credentials [`Self::load_auth`] just read. Does nothing unless `rt`
    /// is still the current runtime and the start is still owed ([`Boot`]):
    /// once per launch, or per restart that couldn't read the credentials,
    /// and never after a sign-in or sign-out.
    async fn finish_boot(&self, rt: &Arc<Runtime>) {
        let signed_in = {
            let mut boot = self.sign_in_lock.lock().await;
            if !Arc::ptr_eq(&self.rt(), rt) || !boot.claim() {
                return;
            }
            sign_engine_in(&rt.auth, &rt.engine).await
        };
        if signed_in {
            tracing::info!("credentials found; starting the servers and the tunnel");
            let _ = rt.engine.start().await;
        }
    }

    /// The kill switch. On: closes the tunnel at once and keeps it closed,
    /// across restarts too. Off: dials again if signed in. Servers, sign-in
    /// and registrations on the dashboard are left alone. If saving fails
    /// the switch is put back, so the app and `config.json` agree. Stopping
    /// cuts first and saves second; starting saves first, so nothing dials
    /// on a failed save. If the config couldn't be read at startup the
    /// switch still works, for this run only, and says so.
    pub async fn set_traffic_stopped(&self, app: &AppHandle, stopped: bool) -> Result<(), String> {
        let _guard = self.guard().await;
        let rt = self.rt();
        let signed_in = || matches!(rt.auth.status(), AuthStatus::SignedIn { .. });
        {
            let mut cfg = self.config.lock().await;
            let persist = !self.config_read_failed && cfg.traffic_stopped != stopped;
            if stopped {
                rt.engine
                    .set_traffic_stopped(true)
                    .await
                    .map_err(crate::errors::engine)?;
                cfg.traffic_stopped = true;
                if persist && let Err(e) = self.save(&cfg, "settings").await {
                    cfg.traffic_stopped = false;
                    if let Err(re) = rt.engine.set_traffic_stopped(false).await {
                        tracing::error!(error = %re, "could not undo an unsaved traffic stop");
                    } else if signed_in() {
                        let _ = rt.engine.start().await;
                    }
                    return Err(format!("{e} Traffic keeps flowing."));
                }
            } else {
                if persist {
                    cfg.traffic_stopped = false;
                    if let Err(e) = self.save(&cfg, "settings").await {
                        cfg.traffic_stopped = true;
                        return Err(format!("{e} Traffic stays stopped."));
                    }
                }
                cfg.traffic_stopped = false;
                rt.engine
                    .set_traffic_stopped(false)
                    .await
                    .map_err(crate::errors::engine)?;
            }
        }
        if stopped && self.config_read_failed {
            self.notify(app, TRAFFIC_STOP_UNSAVED.to_owned());
        }
        if !stopped && signed_in() {
            let _ = rt.engine.start().await;
        }
        self.reconcile_keep_awake(app).await;
        Ok(())
    }

    pub async fn keep_awake(&self) -> KeepAwakeView {
        let cfg = self.config.lock().await;
        self.keep_awake_view(&cfg)
    }

    fn keep_awake_view(&self, cfg: &AppConfig) -> KeepAwakeView {
        KeepAwakeView {
            enabled: cfg.keep_awake,
            held: self.awake.is_held(),
        }
    }

    /// Saves the keep-awake setting and applies it. Holding can still fail
    /// on this system; then the setting is turned back off with a notice.
    pub async fn set_keep_awake(
        &self,
        app: &AppHandle,
        enabled: bool,
    ) -> Result<KeepAwakeView, String> {
        if self.config_read_failed {
            return Err(unread_config(&self.config_path));
        }
        {
            let mut cfg = self.config.lock().await;
            if cfg.keep_awake != enabled {
                cfg.keep_awake = enabled;
                if let Err(e) = self.save(&cfg, "settings").await {
                    cfg.keep_awake = !enabled;
                    return Err(e);
                }
            }
        }
        self.reconcile_keep_awake(app).await;
        Ok(self.keep_awake().await)
    }

    pub async fn presence(&self) -> PresenceView {
        tray::presence(&*self.config.lock().await, TRAY_ONLY_SUPPORTED)
    }

    /// Saves the tray icon and tray-only switches and applies them. Calls
    /// are serialised from save through apply, so overlapping ones can't
    /// interleave and leave neither icon. Not under the config lock: the
    /// tray calls wait for the main thread, which may itself be waiting
    /// for that lock in `shutdown` (`RunEvent::Exit`).
    pub async fn set_presence(
        &self,
        app: &AppHandle,
        icon: Option<bool>,
        tray_only: Option<bool>,
    ) -> Result<PresenceView, String> {
        if self.config_read_failed {
            return Err(unread_config(&self.config_path));
        }
        let _serial = self.presence_lock.lock().await;
        let view = {
            let mut cfg = self.config.lock().await;
            let mut next = cfg.clone();
            tray::edit_presence(&mut next, icon, tray_only, TRAY_ONLY_SUPPORTED)
                .map_err(str::to_owned)?;
            commit(&mut cfg, next, async |c| self.save(c, "settings").await).await?;
            tray::presence(&cfg, TRAY_ONLY_SUPPORTED)
        };
        if let Some(t) = app.try_state::<Tray>() {
            t.apply_presence(app, view);
        }
        Ok(view)
    }

    /// Saves the update-check setting and starts or stops the checks at
    /// once. Applied under the config lock, so overlapping calls end in
    /// the order they saved.
    pub async fn set_update_check(
        &self,
        app: &AppHandle,
        enabled: bool,
    ) -> Result<UpdateView, String> {
        if self.config_read_failed {
            return Err(unread_config(&self.config_path));
        }
        let mut cfg = self.config.lock().await;
        if cfg.skip_update_check == enabled {
            cfg.skip_update_check = !enabled;
            if let Err(e) = self.save(&cfg, "settings").await {
                cfg.skip_update_check = enabled;
                return Err(e);
            }
        }
        Ok(self.update.set(app, enabled))
    }

    /// Holds or releases the keep-awake assertion per [`should_hold`].
    /// Serialised by the config lock, which also guards its inputs.
    pub async fn reconcile_keep_awake(&self, app: &AppHandle) {
        let mut cfg = self.config.lock().await;
        if self.quitting.load(Ordering::SeqCst) {
            return;
        }
        let before = self.keep_awake_view(&cfg);
        let rt = self.rt();
        // A tunnel that rejected the credentials shows the sign-in screen
        // even before auth itself catches up.
        let signed_in = matches!(rt.auth.status(), AuthStatus::SignedIn { .. })
            && rt.engine.tunnel_state() != TunnelState::SignedOut;
        let want = should_hold(cfg.keep_awake, signed_in, cfg.traffic_stopped);
        if want && !self.awake.is_held() {
            if let Err(e) = self.awake.hold().await {
                tracing::warn!(error = %e, "could not keep the computer awake");
                cfg.keep_awake = false;
                let mut notice = KEEP_AWAKE_FAILED.to_owned();
                if let Err(e) = self.save(&cfg, "settings").await {
                    tracing::warn!(error = %e, "could not save keep-awake off");
                    if !self.config_read_failed {
                        notice.push_str(" mcpwarp will try again next launch.");
                    }
                }
                self.notify(app, notice);
            } else {
                tracing::info!("keeping the computer awake");
            }
        } else if !want {
            if self.awake.is_held() {
                tracing::info!("no longer keeping the computer awake");
            }
            // Always: `held` lags if a hold was cut short mid-way.
            self.awake.release().await;
        }
        let after = self.keep_awake_view(&cfg);
        if after != before {
            let _ = app.emit(events::KEEP_AWAKE_CHANGED, after);
        }
    }

    /// Starts the servers' processes and the tunnel after a fresh sign-in,
    /// replacing a client that a rejected token left stopped.
    pub async fn start_after_sign_in(&self) {
        let rt = self.rt();
        let engine = &rt.engine;
        if matches!(
            engine.tunnel_state(),
            TunnelState::SignedOut | TunnelState::Closed { .. }
        ) {
            let _ = engine.stop().await;
        }
        self.follow_sign_in(&rt.auth, engine).await;
        let _ = engine.start().await;
    }

    /// For a fresh sign-in only (credentials just given): process-backed
    /// servers start if `auth` is still signed in, and stop if it isn't any
    /// more. New credentials lift a refusal of the tunnel's, so the engine
    /// is signed out and in again ([`EngineHandle::sign_in`] alone is a
    /// repeat while signed in; a sign-in comes from the sign-in screen,
    /// which shows only while the servers are stopped or about to be).
    /// Never call it just because the status reads signed in: a late or
    /// repeated signed-in status would restart servers the tunnel's refusal
    /// stopped. Serialised with [`follow_sign_out`](Self::follow_sign_out)
    /// and [`finish_boot`](Self::finish_boot), so the engine follows the
    /// last status read; no [`Boot`] start is owed after it.
    pub async fn follow_sign_in(&self, auth: &AuthManager, engine: &EngineHandle) {
        let mut boot = self.sign_in_lock.lock().await;
        *boot = Boot::Settled;
        sign_engine_in(auth, engine).await;
    }

    /// Stops process-backed servers if `auth` is signed out now (sign-out,
    /// or a refresh token the service rejected); does nothing otherwise, so
    /// a late call can't undo a sign-in that came after it.
    pub async fn follow_sign_out(&self, auth: &AuthManager, engine: &EngineHandle) {
        let mut boot = self.sign_in_lock.lock().await;
        if matches!(auth.status(), AuthStatus::SignedOut) {
            *boot = Boot::Settled;
            if let Err(e) = engine.sign_out().await {
                tracing::debug!(error = %e, "servers could not follow the sign-out");
            }
        }
    }

    pub fn set_device_flow(&self, task: JoinHandle<()>) {
        let mut slot = self.device_flow.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(old) = slot.replace(task) {
            old.abort();
        }
    }

    /// Aborts a running device flow. Returns whether one was running.
    pub fn cancel_device_flow(&self) -> bool {
        let task = self
            .device_flow
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take();
        match task {
            Some(t) => {
                let running = !t.inner().is_finished();
                t.abort();
                running
            }
            None => false,
        }
    }

    /// Writes the engine's current server list to `config.json`.
    pub async fn persist_servers(&self) -> Result<(), String> {
        let mut cfg = self.config.lock().await;
        cfg.servers = self.rt().engine.list().iter().map(|s| s.config()).collect();
        self.save(&cfg, "servers").await
    }

    /// `what` names what is being saved in the error ("servers", "settings").
    async fn save(&self, cfg: &AppConfig, what: &'static str) -> Result<(), String> {
        let snapshot = cfg.clone();
        let path = self.config_path.clone();
        let read_failed = self.config_read_failed;
        tauri::async_runtime::spawn_blocking(move || {
            write_config(&path, &snapshot, read_failed, what)
        })
        .await
        .map_err(|e| format!("Couldn't save your {what}: {e}."))?
    }

    /// Pauses or resumes every server. On failure what was toggled is
    /// undone, so the app and `config.json` agree, and the error becomes a
    /// notice.
    pub async fn set_all_enabled(&self, app: &AppHandle, enabled: bool) {
        let _guard = self.guard().await;
        let engine = self.rt().engine.clone();
        let mut toggled = Vec::new();
        let mut result = Ok(());
        for s in engine.list() {
            if s.enabled != enabled {
                if let Err(e) = engine.set_enabled(&s.name, enabled).await {
                    result = Err(crate::errors::engine(e));
                    break;
                }
                toggled.push(s.name);
            }
        }
        if result.is_ok() {
            result = self.persist_servers().await;
        }
        let Err(e) = result else { return };
        for name in &toggled {
            if let Err(re) = engine.set_enabled(name, !enabled).await {
                tracing::error!(error = %re, name, "could not undo an unsaved pause/resume");
            }
        }
        let kept = if enabled {
            "Your servers stay paused."
        } else {
            "Your servers keep running."
        };
        self.notify(app, format!("{e} {kept}"));
    }

    pub async fn settings(&self) -> SettingsView {
        let e = self.rt().endpoints.clone();
        let d = Endpoints::default();
        SettingsView {
            auth_url: e.auth_url,
            connect_url: e.connect_url,
            web_url: e.web_url,
            defaults: UrlSet {
                auth_url: d.auth_url,
                connect_url: d.connect_url,
                web_url: d.web_url,
            },
            env_overrides: env_overrides(),
            keep_awake: self.keep_awake().await,
        }
    }

    /// Saves endpoint overrides (`None` = defaults) and restarts the
    /// runtime with them.
    pub async fn set_endpoints(
        &self,
        app: &AppHandle,
        urls: Option<UrlEdit>,
    ) -> Result<(), String> {
        if self.config_read_failed {
            return Err(unread_config(&self.config_path));
        }
        let saved = {
            let mut cfg = self.config.lock().await;
            cfg.endpoints = apply_edit(cfg.endpoints.as_ref(), urls);
            self.save(&cfg, "settings").await?;
            cfg.endpoints.clone()
        };
        self.restart(app, effective_endpoints(saved.as_ref()))
            .await?;
        // Other endpoints may mean another account, signed in or not.
        self.reconcile_keep_awake(app).await;
        Ok(())
    }

    async fn restart(&self, app: &AppHandle, endpoints: Endpoints) -> Result<(), String> {
        let _guard = self.restart.write().await;
        if self.quitting.load(Ordering::SeqCst) {
            return Ok(());
        }
        let auth = new_auth(&endpoints)?;
        let flow_cancelled = self.cancel_device_flow();
        let old = self.rt();
        old.forwarder.abort();
        if tokio::time::timeout(SHUTDOWN_TIMEOUT, old.engine.shutdown())
            .await
            .is_err()
        {
            tracing::warn!("old tunnel did not close in time");
        }
        // Loaded before the forwarder starts, so it never announces a
        // sign-out that is only "not loaded yet". If they can't be read, the
        // read that gets them later starts the servers (`finish_boot`).
        let (signed_in, after) = match auth.init().await {
            Ok(status) => (matches!(status, AuthStatus::SignedIn { .. }), Boot::Settled),
            Err(e) => {
                tracing::warn!(error = %e, "could not load stored credentials");
                (false, Boot::Owed)
            }
        };
        let servers = old.engine.list().iter().map(|s| s.config()).collect();
        let traffic_stopped = self.config.lock().await.traffic_stopped;
        // Signed in, it keeps the children; signed out, it stops them.
        let rt = Arc::new(spawn_runtime(
            app,
            endpoints,
            auth,
            EngineStart {
                servers,
                traffic_stopped,
                signed_in,
            },
            self.logs.clone(),
            self.processes.clone(),
        ));
        {
            // Together, so a boot task from the old runtime can't claim it.
            let mut boot = self.sign_in_lock.lock().await;
            *self.rt.write().unwrap_or_else(|e| e.into_inner()) = rt.clone();
            *boot = after;
        }
        tracing::info!("runtime restarted with new endpoints");
        if flow_cancelled {
            emit_flow(app, rt.auth.status(), FlowOutcome::Cancelled);
        }
        // Quitting may have begun while the old tunnel was closing.
        if signed_in && !self.quitting.load(Ordering::SeqCst) {
            let _ = rt.engine.start().await;
        }
        Ok(())
    }

    /// Unregisters, closes the tunnel (bounded), then exits. Idempotent.
    /// Waits first for files an update is replacing: exiting halfway could
    /// leave a cut-off AppImage.
    pub fn quit<R: tauri::Runtime>(&self, app: &AppHandle<R>) {
        if self.quitting.swap(true, Ordering::SeqCst) {
            return;
        }
        let app = app.clone();
        tauri::async_runtime::spawn(async move {
            let state = app.state::<AppState>();
            drop(state.replacing.lock().await);
            state.shutdown().await;
            app.exit(0);
        });
    }

    /// Runs once; concurrent and later callers wait for that one run. Takes
    /// at most [`SHUTDOWN_TIMEOUT`], whatever hangs: the app can only exit
    /// or restart after it.
    pub async fn shutdown(&self) {
        self.shutdown_once
            .get_or_init(|| async {
                self.quitting.store(true, Ordering::SeqCst);
                let rt = self.rt();
                // Its tray updates run on the main thread, which may be
                // blocked waiting for this very shutdown.
                rt.forwarder.abort();
                self.cancel_device_flow();
                // A package test (its installer or its child) stops too;
                // the manager's shutdown waits for it inside the bound.
                self.processes.cancel_tests();
                let both = async { tokio::join!(rt.engine.shutdown(), self.processes.shutdown()) };
                if stop_in_time(&self.config, self.awake.release(), both).await {
                    tracing::info!("tunnel closed and servers stopped");
                } else {
                    // Out of time: kill what is left now, by pidfile.
                    let killed = self.processes.kill_leftovers();
                    tracing::warn!(
                        ?killed,
                        "tunnel or servers did not stop within {SHUTDOWN_TIMEOUT:?}"
                    );
                }
                self.shut_down.store(true, Ordering::SeqCst);
            })
            .await;
    }

    pub fn is_shut_down(&self) -> bool {
        self.shut_down.load(Ordering::SeqCst)
    }
}

/// Runs `servers` (the tunnel and the children) and `sleep_again` (the
/// keep-awake release) at the same time and in one bound. Returns whether
/// both finished.
async fn stop_in_time(
    config: &tokio::sync::Mutex<AppConfig>,
    sleep_again: impl Future,
    servers: impl Future,
) -> bool {
    let release = async {
        // Under the lock, so a reconcile in flight can't take it again
        // after this.
        let _cfg = config.lock().await;
        sleep_again.await;
    };
    let both = async { tokio::join!(servers, release) };
    tokio::time::timeout(SHUTDOWN_TIMEOUT, both).await.is_ok()
}

/// Whether the servers still wait for the start that reading the stored
/// credentials owes them at launch, or after an endpoint restart that
/// couldn't read them ([`AppState::finish_boot`]). A sign-in or a sign-out
/// decides for them instead.
#[derive(PartialEq)]
enum Boot {
    Owed,
    Settled,
}

impl Boot {
    /// Whether the start was still owed. It isn't any more either way.
    fn claim(&mut self) -> bool {
        std::mem::replace(self, Self::Settled) == Self::Owed
    }
}

/// Signs the engine out, then in again if `auth` is still signed in (see
/// [`AppState::follow_sign_in`]). Returns whether it was. Call it under
/// `AppState::sign_in_lock`.
async fn sign_engine_in(auth: &AuthManager, engine: &EngineHandle) -> bool {
    let signed_in = matches!(auth.status(), AuthStatus::SignedIn { .. });
    let mut r = engine.sign_out().await;
    if signed_in && r.is_ok() {
        r = engine.sign_in().await;
    }
    if let Err(e) = r {
        tracing::debug!(error = %e, signed_in, "servers could not follow the sign-in");
    }
    signed_in
}

fn new_auth(endpoints: &Endpoints) -> Result<AuthManager, String> {
    AuthManager::new(
        AuthConfig::from_endpoints(endpoints),
        Arc::new(KeyringStore),
    )
    .map_err(|e| {
        tracing::error!(error = %e, "could not create the sign-in client");
        "mcpwarp couldn't set up secure connections on this computer.".to_owned()
    })
}

/// Saved overrides with `edit` applied; `None` (an edit of `None` = reset)
/// when the result is the defaults.
fn apply_edit(saved: Option<&Endpoints>, edit: Option<UrlEdit>) -> Option<Endpoints> {
    let edit = edit?;
    let mut next = saved.cloned().unwrap_or_default();
    if let Some(v) = edit.auth_url {
        next.auth_url = v;
    }
    if let Some(v) = edit.connect_url {
        next.connect_url = v;
    }
    if let Some(v) = edit.web_url {
        next.web_url = v;
    }
    Some(next).filter(|e| *e != Endpoints::default())
}

fn focus_retry_due(last: Option<Instant>, now: Instant) -> bool {
    last.is_none_or(|t| now.saturating_duration_since(t) >= FOCUS_RETRY_INTERVAL)
}

/// Saves `cfg`, unless the config on disk couldn't be read at startup.
fn write_config(path: &Path, cfg: &AppConfig, read_failed: bool, what: &str) -> Result<(), String> {
    if read_failed {
        return Err(unread_config(path));
    }
    cfg.save(path).map_err(|e| {
        tracing::error!(error = %e, what, "saving config failed");
        crate::errors::config(what, &e)
    })
}

/// Replaces `cfg` with `next` only once `save` has written it.
async fn commit(
    cfg: &mut AppConfig,
    next: AppConfig,
    save: impl AsyncFnOnce(&AppConfig) -> Result<(), String>,
) -> Result<(), String> {
    if next != *cfg {
        save(&next).await?;
        *cfg = next;
    }
    Ok(())
}

fn unread_config(path: &Path) -> String {
    format!(
        "mcpwarp couldn't read its saved servers, so it won't overwrite them. Fix or move {}, then restart mcpwarp.",
        path.display()
    )
}

/// The config, a notice for the UI, and whether the file couldn't be read
/// (see [`load_config`]).
pub type LoadedConfig = (AppConfig, Option<String>, bool);

/// Read once, before the event loop starts: macOS applies the Dock policy
/// at launch, before `setup` runs. [`AppState::new`] takes the result.
pub fn load_launch_config(path: &Path) -> LoadedConfig {
    let (mut config, notice, read_failed) = load_config(path);
    tray::normalise_presence(&mut config, TRAY_ONLY_SUPPORTED);
    (config, notice, read_failed)
}

/// A missing file is an empty config. One that is not valid JSON is moved
/// aside so the next save cannot destroy it. Either failure comes with a
/// notice for the UI. The flag is set when the file couldn't be read at all
/// and is still in place, so saves must not overwrite it.
fn load_config(path: &Path) -> (AppConfig, Option<String>, bool) {
    match AppConfig::load(path) {
        Ok(c) => (c, None, false),
        Err(ConfigError::Parse(e)) => {
            let aside = path.with_extension(format!(
                "json.unreadable-{}",
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_secs())
                    .unwrap_or_default()
            ));
            tracing::error!(error = %e, aside = %aside.display(), "config unreadable; starting empty");
            let (notice, still_in_place) = match std::fs::rename(path, &aside) {
                Ok(()) => (
                    format!(
                        "Your saved servers couldn't be read; a copy was kept at {}.",
                        aside.display()
                    ),
                    false,
                ),
                Err(e) => {
                    tracing::error!(error = %e, "could not move the unreadable config aside");
                    (
                        format!(
                            "Your saved servers couldn't be read, and keeping a copy failed: {e}. The file is {}. Changes won't be saved until you restart mcpwarp.",
                            path.display()
                        ),
                        true,
                    )
                }
            };
            (AppConfig::default(), Some(notice), still_in_place)
        }
        Err(e @ ConfigError::TooNew(_)) => {
            tracing::error!(error = %e, path = %path.display(), "config from a newer app");
            (
                AppConfig::default(),
                Some(format!(
                    "{TOO_NEW} Changes won't be saved until you update mcpwarp."
                )),
                true,
            )
        }
        Err(e) => {
            tracing::error!(error = %e, path = %path.display(), "could not read config");
            (
                AppConfig::default(),
                Some(format!(
                    "Couldn't read settings: {e}. Changes won't be saved until you restart mcpwarp."
                )),
                true,
            )
        }
    }
}

/// What a new runtime's engine starts with.
struct EngineStart {
    servers: Vec<mcpwarp_core::config::ServerConfig>,
    traffic_stopped: bool,
    signed_in: bool,
}

fn spawn_runtime(
    app: &AppHandle,
    endpoints: Endpoints,
    auth: AuthManager,
    start: EngineStart,
    logs: LogBook,
    processes: ProcessManager,
) -> Runtime {
    let connector = WsMixerConnector {
        url: endpoints.connect_url.clone(),
        token: auth.token(),
        app_version: app.package_info().version.to_string(),
    };
    let engine = EngineHandle::spawn(EngineOptions {
        connector: Arc::new(connector),
        servers: start.servers,
        relay: RelayConfig::default(),
        logs,
        traffic_stopped: start.traffic_stopped,
        signed_in: start.signed_in,
        processes: Some(processes),
    });
    let forwarder = tauri::async_runtime::spawn(forward(app.clone(), auth.clone(), engine.clone()));
    Runtime {
        endpoints,
        auth,
        engine,
        forwarder,
    }
}

/// The one forwarder: engine snapshots → `tunnel:state` / `servers:changed`,
/// auth changes → `auth:changed` (and stopping the tunnel and the servers'
/// processes on sign-out, and the keep-awake check),
/// log lines → `server:log`, and the tray icon.
async fn forward(app: AppHandle, auth: AuthManager, engine: EngineHandle) {
    let mut snaps = engine.subscribe();
    let mut auth_rx = auth.subscribe();
    let mut logs = engine.log_book().subscribe();
    let mut prev = None;
    let _ = app.emit(
        events::AUTH_CHANGED,
        AuthChanged {
            status: auth.status(),
            flow: None,
        },
    );
    loop {
        let snap = snaps.borrow_and_update().clone();
        for ev in events::snapshot_events(prev.as_ref(), &snap) {
            let r = match &ev {
                events::SnapshotEvent::Tunnel(t) => app.emit(ev.name(), t),
                events::SnapshotEvent::Servers(s) => app.emit(ev.name(), s),
            };
            if let Err(e) = r {
                tracing::warn!(error = %e, "emit failed");
            }
        }
        if let Some(tray) = app.try_state::<Tray>() {
            tray.update(&auth.status(), &snap);
        }
        let rejected =
            |s: &mcpwarp_core::engine::EngineSnapshot| s.tunnel == TunnelState::SignedOut;
        if prev
            .as_ref()
            .is_some_and(|p| rejected(p) != rejected(&snap))
            && let Some(state) = app.try_state::<AppState>()
        {
            state.reconcile_keep_awake(&app).await;
        }
        prev = Some(snap);

        tokio::select! {
            r = snaps.changed() => if r.is_err() { break },
            r = auth_rx.changed() => {
                if r.is_err() { break }
                let status = auth_rx.borrow_and_update().clone();
                tracing::info!(signed_in = matches!(status, AuthStatus::SignedIn { .. }), "auth changed");
                if matches!(status, AuthStatus::SignedOut) {
                    let _ = engine.stop().await;
                }
                let state = app.try_state::<AppState>();
                // Only the stop side: sign-ins start servers themselves.
                if let Some(state) = &state {
                    state.follow_sign_out(&auth, &engine).await;
                }
                let _ = app.emit(events::AUTH_CHANGED, AuthChanged { status, flow: None });
                if let Some(state) = state {
                    state.reconcile_keep_awake(&app).await;
                }
            }
            r = logs.recv() => match r {
                Ok(line) => { let _ = app.emit(events::SERVER_LOG, line); }
                Err(RecvError::Lagged(n)) => tracing::debug!(n, "log forwarder lagged"),
                Err(RecvError::Closed) => break,
            },
        }
    }
}

/// The package installs `servers` run from.
fn packages_of(servers: &[mcpwarp_core::config::ServerConfig]) -> Vec<PackageRef> {
    servers
        .iter()
        .filter_map(|s| match &s.target {
            Target::Package {
                registry,
                package,
                version,
                ..
            } => Some(PackageRef {
                registry: *registry,
                package: package.clone(),
                version: version.clone(),
            }),
            _ => None,
        })
        .collect()
}

/// `package:progress`, for the app's lifetime: the manager outlives runtimes.
async fn forward_progress(app: AppHandle, processes: ProcessManager) {
    let mut rx = processes.subscribe_progress();
    loop {
        match rx.recv().await {
            Ok(p) => {
                let _ = app.emit(events::PACKAGE_PROGRESS, p);
            }
            Err(RecvError::Lagged(n)) => tracing::debug!(n, "progress forwarder lagged"),
            Err(RecvError::Closed) => break,
        }
    }
}

/// Emits the end of a device flow.
pub fn emit_flow(app: &AppHandle, status: AuthStatus, outcome: FlowOutcome) {
    let _ = app.emit(
        events::AUTH_CHANGED,
        AuthChanged {
            status,
            flow: Some(outcome),
        },
    );
}

#[cfg(all(test, not(windows)))]
impl AppState {
    /// For a mock app: signed out, with no servers, and without the keychain. Must run
    /// inside Tauri's async runtime.
    pub(crate) fn idle(dir: &Path) -> Self {
        let logs = LogBook::default();
        let store = || Arc::new(mcpwarp_core::auth::MemoryStore::new());
        let processes = ProcessManager::new(
            Arc::new(ProcessLauncher::default()),
            Dirs {
                run: dir.join("run"),
                servers: dir.join("servers"),
                data: dir.into(),
                cache: dir.join("cache"),
            },
            Arc::new(KeychainSecrets::new(mcpwarp_core::auth::MemoryStore::new())),
            logs.clone(),
        );
        let endpoints = Endpoints::default();
        let auth = AuthManager::new(AuthConfig::from_endpoints(&endpoints), store()).unwrap();
        let engine = EngineHandle::spawn(EngineOptions {
            connector: Arc::new(WsMixerConnector {
                url: endpoints.connect_url.clone(),
                token: auth.token(),
                app_version: "0.1.0".into(),
            }),
            servers: Vec::new(),
            relay: RelayConfig::default(),
            logs: logs.clone(),
            traffic_stopped: false,
            signed_in: false,
            processes: Some(processes.clone()),
        });
        Self {
            rt: RwLock::new(Arc::new(Runtime {
                endpoints,
                auth,
                engine,
                forwarder: tauri::async_runtime::spawn(async {}),
            })),
            logs,
            processes,
            runtimes: Runtimes::default(),
            servers_lock: tokio::sync::Mutex::new(()),
            config_path: dir.join("config.json"),
            config: tokio::sync::Mutex::new(AppConfig::default()),
            presence_lock: tokio::sync::Mutex::new(()),
            sign_in_lock: tokio::sync::Mutex::new(Boot::Settled),
            config_read_failed: false,
            device_flow: std::sync::Mutex::new(None),
            restart: tokio::sync::RwLock::new(()),
            notices: std::sync::Mutex::new(Vec::new()),
            last_focus_retry: std::sync::Mutex::new(None),
            quitting: AtomicBool::new(false),
            replacing: tokio::sync::Mutex::new(()),
            shutdown_once: tokio::sync::OnceCell::new(),
            shut_down: AtomicBool::new(false),
            awake: Awake::new(),
            update: Updates::default(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_engine_shutdown_fits_the_quit_bound() {
        assert!(mcpwarp_core::engine::SHUTDOWN_BUDGET < SHUTDOWN_TIMEOUT);
    }

    /// No real thread takes part: paused time would jump past the limit
    /// while the test waits for one.
    #[tokio::test(start_paused = true)]
    async fn a_shutdown_ends_in_time_while_the_config_is_locked() {
        let config = tokio::sync::Mutex::new(AppConfig::default());
        let saving = config.lock().await;
        let stopped = AtomicBool::new(false);
        let servers = async { stopped.store(true, Ordering::SeqCst) };
        let started = tokio::time::Instant::now();
        let ended = tokio::time::timeout(
            2 * SHUTDOWN_TIMEOUT,
            stop_in_time(&config, async {}, servers),
        );
        assert!(!ended.await.expect("it has a limit"));
        assert_eq!(started.elapsed(), SHUTDOWN_TIMEOUT);
        assert!(stopped.load(Ordering::SeqCst), "the servers didn't wait");
        drop(saving);
        assert!(stop_in_time(&config, async {}, async {}).await);
    }

    fn asides(dir: &Path) -> Vec<PathBuf> {
        std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.to_string_lossy().contains("config.json.unreadable-"))
            .collect()
    }

    #[test]
    fn missing_config_is_empty_without_a_notice() {
        let dir = tempfile::tempdir().unwrap();
        let (cfg, notice, read_failed) = load_config(&dir.path().join("config.json"));
        assert_eq!(cfg, AppConfig::default());
        assert!(notice.is_none());
        assert!(!read_failed);
    }

    #[test]
    fn invalid_json_is_moved_aside() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{ not json").unwrap();
        let (cfg, notice, read_failed) = load_config(&path);
        assert_eq!(cfg, AppConfig::default());
        assert!(!read_failed, "saving is safe once the file is moved aside");
        assert!(!path.exists(), "the broken file must not stay in place");
        let kept = asides(dir.path());
        assert_eq!(kept.len(), 1);
        assert_eq!(std::fs::read(&kept[0]).unwrap(), b"{ not json");
        let notice = notice.unwrap();
        assert!(notice.starts_with("Your saved servers couldn't be read"));
        assert!(notice.contains(&kept[0].display().to_string()));
    }

    #[test]
    fn other_read_errors_leave_the_file_alone() {
        let dir = tempfile::tempdir().unwrap();
        // Reading a directory fails with an I/O error that is not NotFound.
        let path = dir.path().join("config.json");
        std::fs::create_dir(&path).unwrap();
        let (cfg, notice, read_failed) = load_config(&path);
        assert_eq!(cfg, AppConfig::default());
        assert!(read_failed);
        assert!(path.is_dir());
        assert!(asides(dir.path()).is_empty());
        let notice = notice.unwrap();
        assert!(notice.starts_with("Couldn't read settings: "));
        assert!(notice.contains("won't be saved until you restart"));
    }

    #[test]
    fn a_file_from_a_newer_app_is_left_alone() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = br#"{"version":3,"servers":[{"name":"x","target":{"type":"teleport"}}]}"#;
        std::fs::write(&path, original).unwrap();
        let (cfg, notice, read_failed) = load_config(&path);
        assert_eq!(cfg, AppConfig::default());
        assert!(read_failed, "saves are refused");
        assert!(notice.unwrap().starts_with(TOO_NEW));
        assert!(asides(dir.path()).is_empty(), "not moved aside");
        assert!(write_config(&path, &cfg, read_failed, "servers").is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[cfg(unix)]
    #[test]
    fn saves_are_refused_after_a_read_error() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let original = br#"{"servers":[]}"#;
        std::fs::write(&path, original).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
        let (cfg, _, read_failed) = load_config(&path);
        if !read_failed {
            // Running as root: permissions don't stop the read.
            return;
        }
        // Without the refusal this save would succeed: it renames a new
        // file over the unreadable one.
        let err = write_config(&path, &cfg, read_failed, "servers").unwrap_err();
        assert!(err.starts_with("mcpwarp couldn't read its saved servers"));
        assert!(err.contains(&path.display().to_string()));
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), original);
    }

    #[test]
    fn a_failed_save_changes_nothing() {
        let mut cfg = AppConfig::default();
        let mut next = cfg.clone();
        crate::tray::edit_presence(&mut next, None, Some(true), true).unwrap();
        let err = tauri::async_runtime::block_on(commit(&mut cfg, next.clone(), async |_| {
            Err("disk full".to_owned())
        }));
        assert_eq!(err, Err("disk full".to_owned()));
        assert_eq!(cfg, AppConfig::default());
        let mut saved = None;
        tauri::async_runtime::block_on(commit(&mut cfg, next.clone(), async |c| {
            saved = Some(c.clone());
            Ok(())
        }))
        .unwrap();
        assert_eq!((cfg.clone(), saved), (next.clone(), Some(next)));
        // Nothing changed: nothing written.
        tauri::async_runtime::block_on(commit(&mut cfg.clone(), cfg, async |_| {
            panic!("saved an unchanged config")
        }))
        .unwrap();
    }

    #[test]
    fn edits_keep_omitted_fields() {
        let dev = Endpoints::dev();
        let edit = UrlEdit {
            web_url: Some("https://web.example".into()),
            ..UrlEdit::default()
        };
        let next = apply_edit(Some(&dev), Some(edit)).unwrap();
        assert_eq!(next.web_url, "https://web.example");
        assert_eq!(next.auth_url, dev.auth_url);
        assert_eq!(next.connect_url, dev.connect_url);
        // Omitted fields with no saved value stay at the defaults, so an
        // env-pinned value is never written.
        let only_connect = UrlEdit {
            connect_url: Some("wss://connect.example".into()),
            ..UrlEdit::default()
        };
        let next = apply_edit(None, Some(only_connect)).unwrap();
        assert_eq!(next.auth_url, Endpoints::default().auth_url);
        assert_eq!(apply_edit(Some(&dev), None), None);
        assert_eq!(apply_edit(None, Some(UrlEdit::default())), None);
    }

    #[test]
    fn features_shape() {
        assert_eq!(
            serde_json::to_value(Features { runtimes: false }).unwrap(),
            serde_json::json!({"runtimes": false})
        );
    }

    #[test]
    fn the_launch_start_happens_once() {
        let mut boot = Boot::Owed;
        assert!(boot.claim());
        // A repeated read, or one after a refusal, starts nothing.
        assert!(!boot.claim());
        assert!(!boot.claim());
    }

    #[test]
    fn focus_retries_are_spaced_out() {
        let t = Instant::now();
        assert!(focus_retry_due(None, t));
        assert!(!focus_retry_due(Some(t), t + Duration::from_millis(1999)));
        assert!(focus_retry_due(Some(t), t + FOCUS_RETRY_INTERVAL));
    }
}
