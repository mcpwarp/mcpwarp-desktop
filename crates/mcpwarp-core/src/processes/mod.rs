//! The supervisor for process-backed servers (docs/PHASE3.md §2). It lives
//! next to the [`LogBook`], outside the engine, so a runtime restart (an
//! endpoint change) doesn't restart children: a new engine calls
//! [`ProcessManager::ensure`] with the same spec and gets the same URL.
//!
//! A child runs if and only if its server is enabled locally and the app is
//! signed in (the engine's call: [`crate::engine::EngineHandle::sign_in`]).
//! Each one sits behind a [`stdio_bridge::Endpoint`] bound before the child
//! starts, so the relay's route stays valid across restarts (503
//! meanwhile). A child that serves HTTP itself (§10) has no bridge: it
//! keeps its port across restarts, and when its address does change the
//! new one goes out on [`ProcessManager::subscribe_targets`].

mod package_test;
pub mod packages;
mod pidfile;
pub mod program;
pub mod runtimes;
mod secrets;
pub(crate) mod web;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use stdio_bridge::{
    BridgeConfig, BridgeEvent, Endpoint, EventSink, LaunchSpec, McpVersion, StdioServer,
    StopTimings, VersionChoice,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;
use url::Url;

pub use package_test::{HELLO_TIMEOUT, PackageTestResult, StartPhase, TestSpec, TimeoutPhase};
pub use packages::registry::{Lookup, Registries, Suggestion};
pub use packages::{
    Cancel, InstallError, InstallRunner, Installs, PackageProgress, PackageRef, ProcessRunner,
    ProgressPhase,
};
pub use pidfile::{PidFile, start_time as process_start_time, sweep as sweep_pidfiles};
pub use runtimes::Runtimes;
pub use secrets::{ENV_CAP, KeychainSecrets, MemorySecrets, SecretError, SecretStore};
pub use web::http_chatter;

use crate::config::{McpVersionSetting, Registry, Target, Transport};
use crate::engine::BoxFuture;
use crate::logs::{LogBook, LogSource};
use packages::{InstallEnv, Pick, Prepared};
use program::Missing;
use runtimes::Extra;
use web::Tail;

/// What to run for one server, as configured. Env values are read from the
/// [`SecretStore`] at every start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RunSpec {
    /// The program for a custom command; the package name for a package.
    pub command: String,
    pub args: Vec<String>,
    pub env_keys: Vec<String>,
    pub cwd: Option<PathBuf>,
    /// Set for a package: installed (if needed) before every start.
    pub package: Option<PackageRun>,
    pub transport: Transport,
    /// Who decides the MCP version its bridge serves (a stdio child only;
    /// always Automatic for a web server child, which has no bridge).
    pub mcp_version: VersionChoice,
}

/// The setting, for a child that talks over `transport`.
fn choice(s: McpVersionSetting, transport: &Transport) -> VersionChoice {
    if !transport.is_stdio() {
        return VersionChoice::Automatic;
    }
    match s {
        McpVersionSetting::Auto => VersionChoice::Automatic,
        McpVersionSetting::V1 => VersionChoice::V1,
        McpVersionSetting::V2 => VersionChoice::V2,
    }
}

/// A package to run: which install, and which of its programs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PackageRun {
    pub pkg: PackageRef,
    pub command: Option<String>,
}

impl RunSpec {
    /// `None` for targets that don't run a process.
    pub fn from_target(t: &Target) -> Option<Self> {
        match t {
            Target::Stdio {
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Some(Self {
                command: command.clone(),
                args: args.clone(),
                env_keys: env_keys.clone(),
                cwd: cwd.clone(),
                package: None,
                transport: transport.clone(),
                mcp_version: choice(*mcp_version, transport),
            }),
            Target::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Some(Self {
                command: package.clone(),
                args: args.clone(),
                env_keys: env_keys.clone(),
                cwd: cwd.clone(),
                package: Some(PackageRun {
                    pkg: PackageRef {
                        registry: *registry,
                        package: package.clone(),
                        version: version.clone(),
                    },
                    command: command.clone(),
                }),
                transport: transport.clone(),
                mcp_version: choice(*mcp_version, transport),
            }),
            _ => None,
        }
    }
}

/// `~` and `~/…` in a server's arguments mean the home folder, as they
/// would in the shell the README snippet was written for (no shell runs
/// here).
fn expand_home(arg: &str, home: Option<&str>) -> String {
    match (arg, home) {
        ("~", Some(h)) => h.to_owned(),
        (a, Some(h)) if a.starts_with("~/") || a.starts_with("~\\") => {
            Path::new(h).join(&a[2..]).to_string_lossy().into_owned()
        }
        (a, _) => a.to_owned(),
    }
}

/// Where the manager keeps its files.
#[derive(Clone, Debug)]
pub struct Dirs {
    /// Pidfiles (`<app_data>/run`).
    pub run: PathBuf,
    /// Default working folders, `<servers>/<name>/` (GUI apps start in `/`).
    pub servers: PathBuf,
    /// `<app_data>`: npm's global prefix and config, uv's Pythons and tools.
    pub data: PathBuf,
    /// `<app_cache>`: npm's and uv's download caches.
    pub cache: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Exit {
    pub code: Option<i32>,
    pub signal: Option<String>,
    pub uptime_ms: u64,
}

impl From<&stdio_bridge::Exit> for Exit {
    fn from(e: &stdio_bridge::Exit) -> Self {
        Self {
            code: e.code,
            signal: e.signal.clone(),
            uptime_ms: e.uptime.as_millis() as u64,
        }
    }
}

impl Exit {
    /// "exit code 1", "SIGSEGV".
    fn describe(&self) -> String {
        match (&self.code, &self.signal) {
            (Some(c), _) => format!("exit code {c}"),
            (None, Some(s)) => s.clone(),
            (None, None) => "unknown reason".into(),
        }
    }
}

/// One child's state, as the UI shows it next to the tunnel state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ProcessState {
    /// The package is being installed (`downloading` or `installing`).
    Installing {
        phase: ProgressPhase,
    },
    /// Spawned, less than a second alive.
    Starting,
    Running {
        pid: u32,
        /// Unix milliseconds.
        since_ms: u64,
    },
    Restarting {
        in_ms: u64,
        attempt: u32,
        last_exit: Exit,
        /// Why, when it isn't just "it stopped": a web server whose
        /// address didn't open in time.
        message: Option<String>,
    },
    Crashed {
        last_exit: Option<Exit>,
        message: String,
        gave_up: bool,
        retry_in_ms: Option<u64>,
    },
    Stopped,
}

/// The restart rules. The defaults are the documented ones.
#[derive(Clone, Debug)]
pub struct RestartPolicy {
    /// Delay before restart `n` (the last one repeats).
    pub backoff: Vec<Duration>,
    /// Uptime after which an exit no longer counts as quick and the
    /// backoff starts over.
    pub healthy_after: Duration,
    /// This many quick exits within `crash_window` → give up.
    pub crash_cap: usize,
    pub crash_window: Duration,
    /// `Starting` turns into `Running` after this long alive.
    pub running_after: Duration,
    /// Delay before install retry `n` (offline, registry errors); the last
    /// one repeats, indefinitely.
    pub install_backoff: Vec<Duration>,
    /// A web server child that isn't listening this long after its start
    /// is stopped and restarted like one that exited.
    pub ready_timeout: Duration,
}

impl Default for RestartPolicy {
    fn default() -> Self {
        Self {
            backoff: [1, 2, 5, 10, 30].map(Duration::from_secs).to_vec(),
            healthy_after: Duration::from_secs(60),
            crash_cap: 5,
            crash_window: Duration::from_secs(10 * 60),
            running_after: Duration::from_secs(1),
            install_backoff: [30, 60, 300].map(Duration::from_secs).to_vec(),
            ready_timeout: HELLO_TIMEOUT,
        }
    }
}

pub const GAVE_UP: &str =
    "It stopped 5 times in a few minutes, so mcpwarp stopped trying. The logs may say why.";
/// Gave up on a web server child that kept not listening in time.
pub const NEVER_OPENED: &str = "Its web address never opened, so mcpwarp stopped trying. Check the port under More options, or its instructions; the logs may say why.";

/// Starts children. The seam that lets supervisor tests use scripted ones.
pub trait Launcher: Send + Sync + 'static {
    /// Spawns a child and attaches it to `endpoint`.
    fn launch(
        &self,
        spec: LaunchSpec,
        endpoint: &Endpoint,
        events: EventSink,
    ) -> io::Result<Box<dyn RunningChild>>;

    /// Spawns a child that serves HTTP itself: no endpoint, its output
    /// goes to `events`.
    fn launch_web(&self, spec: LaunchSpec, events: EventSink) -> io::Result<Box<dyn RunningChild>>;
}

pub trait RunningChild: Send + 'static {
    fn pid(&self) -> u32;
    /// Resolves when the child exited on its own.
    fn wait(&mut self) -> BoxFuture<'_, stdio_bridge::Exit>;
    /// Graceful stop.
    fn stop(self: Box<Self>) -> BoxFuture<'static, stdio_bridge::Exit>;
}

/// Real processes through [`StdioServer`].
#[derive(Clone, Debug, Default)]
pub struct ProcessLauncher {
    pub timings: StopTimings,
}

impl Launcher for ProcessLauncher {
    fn launch(
        &self,
        spec: LaunchSpec,
        endpoint: &Endpoint,
        events: EventSink,
    ) -> io::Result<Box<dyn RunningChild>> {
        Ok(Box::new(StdioServer::start(
            &spec,
            endpoint,
            self.timings,
            events,
        )?))
    }

    fn launch_web(&self, spec: LaunchSpec, events: EventSink) -> io::Result<Box<dyn RunningChild>> {
        Ok(Box::new(StdioServer::start_web(
            &spec,
            self.timings,
            events,
        )?))
    }
}

impl RunningChild for StdioServer {
    fn pid(&self) -> u32 {
        StdioServer::pid(self)
    }

    fn wait(&mut self) -> BoxFuture<'_, stdio_bridge::Exit> {
        Box::pin(StdioServer::wait(self))
    }

    fn stop(self: Box<Self>) -> BoxFuture<'static, stdio_bridge::Exit> {
        Box::pin(StdioServer::stop(*self))
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ProcessError {
    #[error("couldn't open a local port for the server: {0}")]
    Bind(io::Error),
    #[error("mcpwarp is quitting")]
    ShuttingDown,
}

enum Ctl {
    Restart,
    Stop,
}

/// How the relay reaches a child right now.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Forward here.
    Up(Url),
    /// Nothing of ours listens (a web server child starting, restarting
    /// or stopped): answer 503 with this public reason and `Retry-After`,
    /// and never connect to its port, which another program may own now.
    Down {
        reason: String,
        retry_after: Duration,
    },
}

impl Reach {
    fn down(reason: impl Into<String>, retry_after: Duration) -> Self {
        Self::Down {
            reason: reason.into(),
            retry_after,
        }
    }
}

struct Proc {
    generation: u64,
    spec: RunSpec,
    /// Its address: a bridge's URL, or a web server's last known one.
    url: Url,
    reach: Reach,
    ctl: mpsc::UnboundedSender<Ctl>,
    done: watch::Receiver<bool>,
}

/// A supervisor told to stop that may still be stopping its child, and
/// the install its child runs from (kept until it is done).
struct Stopping {
    /// A web server child's port, which a successor on the same fixed
    /// port waits for.
    web_port: Option<u16>,
    install: Option<String>,
    done: watch::Receiver<bool>,
}

struct Inner {
    launcher: Arc<dyn Launcher>,
    dirs: Dirs,
    secrets: Arc<dyn SecretStore>,
    logs: LogBook,
    runtimes: Runtimes,
    policy: RestartPolicy,
    bridge: BridgeConfig,
    installs: Arc<Installs>,
    registries: Registries,
    /// One client for every registry lookup and search, so its connections
    /// are reused across keystrokes. `None` if it couldn't be built.
    http: Option<reqwest::Client>,
    progress: broadcast::Sender<PackageProgress>,
    /// The install of the last package test, kept for an Add that follows.
    tested: Mutex<Option<String>>,
    /// The package test that may run now: its id and its cancel switch.
    test: Mutex<Option<(String, watch::Sender<bool>)>>,
    /// Ids cancelled while not running, newest last; locked only under `test`.
    cancelled_early: Mutex<VecDeque<String>>,
    /// Tests not yet finished (a replaced one may still be stopping).
    tests_running: watch::Sender<usize>,
    gc_lock: tokio::sync::Mutex<()>,
    states: watch::Sender<BTreeMap<String, ProcessState>>,
    /// The MCP version each bridged child is served as, once its bridge
    /// knows; written under the processes lock.
    versions: watch::Sender<BTreeMap<String, McpVersion>>,
    /// How each child is reached (`Proc::reach`), for the relay's routes.
    targets: watch::Sender<BTreeMap<String, Reach>>,
    procs: Mutex<HashMap<String, Proc>>,
    /// Locked alone or under `procs`, never `procs` under it.
    stopping: Mutex<Vec<Stopping>>,
    next_gen: AtomicU64,
    shut_down: AtomicBool,
}

/// Cheap to clone; clones share the children.
#[derive(Clone)]
pub struct ProcessManager {
    inner: Arc<Inner>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

fn secs(d: Duration) -> u64 {
    d.as_secs_f64().ceil() as u64
}

fn spawn_error(command: &str, e: &io::Error) -> String {
    match e.kind() {
        io::ErrorKind::NotFound => {
            format!("Couldn't find the program “{command}” on this computer.")
        }
        io::ErrorKind::PermissionDenied => {
            format!("This computer doesn't allow running “{command}”.")
        }
        _ => format!("Couldn't start “{command}”: {e}."),
    }
}

impl ProcessManager {
    /// Kills children left over from a previous run (see the pidfiles in
    /// `dirs.run`) before anything starts.
    pub fn new(
        launcher: Arc<dyn Launcher>,
        dirs: Dirs,
        secrets: Arc<dyn SecretStore>,
        logs: LogBook,
    ) -> Self {
        let killed = sweep_pidfiles(&dirs.run);
        if !killed.is_empty() {
            tracing::warn!(?killed, "stopped servers left over from a previous run");
        }
        // Installers get pidfiles next to the servers', for the same sweep.
        let installs = Arc::new(Installs::new(
            dirs.data.join("packages"),
            Arc::new(ProcessRunner {
                run_dir: Some(dirs.run.clone()),
                ..ProcessRunner::default()
            }),
        ));
        // What a GC moved aside and didn't get to delete.
        installs.sweep_trash();
        Self {
            inner: Arc::new(Inner {
                launcher,
                dirs,
                secrets,
                logs,
                runtimes: Runtimes::default(),
                policy: RestartPolicy::default(),
                bridge: BridgeConfig::default(),
                installs,
                registries: Registries::default(),
                http: crate::tls::http_client()
                    .inspect_err(
                        |e| tracing::error!(error = %e, "no HTTP client for registry lookups"),
                    )
                    .ok(),
                progress: broadcast::Sender::new(512),
                tested: Mutex::new(None),
                test: Mutex::new(None),
                cancelled_early: Mutex::new(VecDeque::new()),
                tests_running: watch::Sender::new(0),
                gc_lock: tokio::sync::Mutex::new(()),
                states: watch::Sender::new(BTreeMap::new()),
                versions: watch::Sender::new(BTreeMap::new()),
                targets: watch::Sender::new(BTreeMap::new()),
                procs: Mutex::new(HashMap::new()),
                stopping: Mutex::new(Vec::new()),
                next_gen: AtomicU64::new(1),
                shut_down: AtomicBool::new(false),
            }),
        }
    }

    /// Replaces the restart rules; only before the first `ensure`.
    pub fn with_policy(self, policy: RestartPolicy) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_policy after the manager was shared"));
        inner.policy = policy;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// The bundled Node.js and uv that bare `node`/`npx`/`uv`… resolve to
    /// and that lead the child's `PATH`; only before the first `ensure`.
    /// Without them the system's tools are used.
    pub fn with_runtimes(self, runtimes: Runtimes) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_runtimes after the manager was shared"));
        inner.runtimes = runtimes;
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Replaces what runs npm and uv (tests install without them); only
    /// before the first `ensure`.
    pub fn with_install_runner(self, runner: Arc<dyn InstallRunner>) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_install_runner after the manager was shared"));
        inner.installs = Arc::new(Installs::new(inner.dirs.data.join("packages"), runner));
        Self {
            inner: Arc::new(inner),
        }
    }

    /// Points registry lookups elsewhere (tests); only before sharing.
    pub fn with_registries(self, registries: Registries) -> Self {
        let mut inner = Arc::try_unwrap(self.inner)
            .unwrap_or_else(|_| panic!("with_registries after the manager was shared"));
        inner.registries = registries;
        Self {
            inner: Arc::new(inner),
        }
    }

    pub fn secrets(&self) -> &Arc<dyn SecretStore> {
        &self.inner.secrets
    }

    pub fn installs(&self) -> &Arc<Installs> {
        &self.inner.installs
    }

    pub fn registries(&self) -> &Registries {
        &self.inner.registries
    }

    /// Looks `package` up on its registry (see [`packages::registry::lookup_with`]).
    pub async fn lookup(&self, registry: Registry, package: &str, version: Option<&str>) -> Lookup {
        match &self.inner.http {
            Some(c) => {
                packages::registry::lookup_with(
                    c,
                    &self.inner.registries,
                    registry,
                    package,
                    version,
                )
                .await
            }
            None => packages::registry::unavailable(registry),
        }
    }

    /// Autocomplete for the Package field (see [`packages::registry::suggest_with`]).
    pub async fn suggest(&self, registry: Registry, text: &str) -> Vec<Suggestion> {
        match &self.inner.http {
            Some(c) => {
                packages::registry::suggest_with(c, &self.inner.registries, registry, text).await
            }
            None => Vec::new(),
        }
    }

    pub fn runtimes(&self) -> &Runtimes {
        &self.inner.runtimes
    }

    /// Starts tracking test `id`, cancelling the one running: one at a
    /// time. Take it before anything else, so a cancel that arrives early
    /// isn't lost. Dropping the guard ends the test. After `shutdown` the
    /// new test starts cancelled.
    pub fn begin_test(&self, id: &str) -> TestGuard {
        let (tx, rx) = watch::channel(self.inner.shut_down.load(Ordering::SeqCst));
        self.inner.tests_running.send_modify(|n| *n += 1);
        let old = {
            let mut slot = self.inner.test.lock().unwrap_or_else(|e| e.into_inner());
            // Cancelled before it began (the cancel overtook it): starts cancelled.
            let mut early = self
                .inner
                .cancelled_early
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            if let Some(i) = early.iter().position(|t| t == id) {
                early.remove(i);
                let _ = tx.send(true);
            }
            slot.replace((id.to_owned(), tx))
        };
        if let Some((_, old)) = old {
            let _ = old.send(true);
        }
        // A shutdown that cancelled before this test was in the slot.
        if self.inner.shut_down.load(Ordering::SeqCst) {
            self.cancel_test(id);
        }
        TestGuard {
            pm: self.clone(),
            id: id.to_owned(),
            cancel: rx,
        }
    }

    /// Cancels test `id` if it's the one running. Any other id is
    /// remembered (the last [`EARLY_CANCELS`]), so a test that begins later
    /// under it starts cancelled: the cancel may overtake its `begin_test`.
    pub fn cancel_test(&self, id: &str) {
        let slot = self.inner.test.lock().unwrap_or_else(|e| e.into_inner());
        match &*slot {
            Some((t, tx)) if t == id => {
                let _ = tx.send(true);
            }
            _ => {
                let mut early = self
                    .inner
                    .cancelled_early
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                if !early.iter().any(|t| t == id) {
                    if early.len() == EARLY_CANCELS {
                        early.pop_front();
                    }
                    early.push_back(id.to_owned());
                }
            }
        }
    }

    /// Cancels whatever test runs (Quit).
    pub fn cancel_tests(&self) {
        if let Some((_, tx)) = self
            .inner
            .test
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(true);
        }
    }

    fn end_test(&self, id: &str) {
        {
            let mut slot = self.inner.test.lock().unwrap_or_else(|e| e.into_inner());
            if slot.as_ref().is_some_and(|(t, _)| t == id) {
                *slot = None;
            }
        }
        self.inner
            .tests_running
            .send_modify(|n| *n = n.saturating_sub(1));
    }

    /// `package:progress` for test installs and background installs.
    pub fn subscribe_progress(&self) -> broadcast::Receiver<PackageProgress> {
        self.inner.progress.subscribe()
    }

    /// Removes package installs no server uses: `referenced` (the saved
    /// servers' packages), children still running or stopping, and the
    /// last test's install are kept. Waits a few seconds for children that
    /// are stopping first, so a just-removed server's install can go.
    pub async fn gc_installs(
        &self,
        referenced: impl IntoIterator<Item = PackageRef>,
    ) -> Vec<String> {
        // One GC at a time (startup and a remove may overlap).
        let _one = self.inner.gc_lock.lock().await;
        let referenced: HashSet<String> = referenced.into_iter().map(|p| p.key()).collect();
        let waiting: Vec<watch::Receiver<bool>> = self
            .inner
            .stopping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|s| s.done.clone())
            .collect();
        let _ = tokio::time::timeout(Duration::from_secs(6), async {
            for mut d in waiting {
                let _ = d.wait_for(|v| *v).await;
            }
        })
        .await;
        let installs = self.inner.installs.clone();
        let inner = self.inner.clone();
        // Asked per dir, under the lock installs start under: a server or a
        // test that picks an install up mid-GC keeps it.
        let keep = move |key: &str| referenced.contains(key) || inner.in_use(key);
        let removed = tokio::task::spawn_blocking(move || installs.gc(keep))
            .await
            .unwrap_or_default();
        if !removed.is_empty() {
            tracing::info!(?removed, "removed unused package installs");
        }
        removed
    }

    /// Notified whenever a child's state changes. Servers without a child
    /// are absent.
    pub fn subscribe(&self) -> watch::Receiver<BTreeMap<String, ProcessState>> {
        self.inner.states.subscribe()
    }

    pub fn states(&self) -> BTreeMap<String, ProcessState> {
        self.inner.states.borrow().clone()
    }

    /// Notified whenever the MCP version a bridged child is served as
    /// changes. A child is absent until its bridge knows, and again from
    /// its exit (so through a respawn), stop or replacement on.
    pub fn subscribe_versions(&self) -> watch::Receiver<BTreeMap<String, McpVersion>> {
        self.inner.versions.subscribe()
    }

    /// Notified whenever how a child is reached changes. A bridged child is
    /// always `Up` at the URL `ensure` gave (its bridge answers 503 while
    /// it restarts). A web server child is `Down` until it listens and its
    /// MCP path answers, then `Up` at that address, and `Down` again as
    /// soon as it stops or exits. Never shown to the UI (a bridge URL
    /// carries its token).
    pub fn subscribe_targets(&self) -> watch::Receiver<BTreeMap<String, Reach>> {
        self.inner.targets.subscribe()
    }

    pub fn reach(&self, name: &str) -> Option<Reach> {
        self.procs().get(name).map(|p| p.reach.clone())
    }

    /// The URL to forward to for `name` now, if it is up.
    pub fn target(&self, name: &str) -> Option<Url> {
        match self.reach(name)? {
            Reach::Up(u) => Some(u),
            Reach::Down { .. } => None,
        }
    }

    fn procs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Proc>> {
        self.inner.procs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the child for `name` unless one with the same spec runs (or
    /// is restarting, or gave up) already. Returns its address at once:
    /// the bridge binds before the child starts. For a web server child it
    /// is its port (picked now unless fixed) and `/mcp` until its real
    /// path is found, and it is `Down` until then; see
    /// [`reach`](Self::reach) and [`subscribe_targets`](Self::subscribe_targets).
    pub async fn ensure(&self, name: &str, spec: RunSpec) -> Result<Url, ProcessError> {
        if self.inner.shut_down.load(Ordering::SeqCst) {
            return Err(ProcessError::ShuttingDown);
        }
        if let Some(run) = &spec.package {
            // A server uses the tested install now; it no longer needs keeping.
            let mut tested = self.inner.tested.lock().unwrap_or_else(|e| e.into_inner());
            if tested.as_deref() == Some(run.pkg.key().as_str()) {
                *tested = None;
            }
        }
        if let Some(p) = self.procs().get(name)
            && p.spec == spec
        {
            return Ok(p.url.clone());
        }
        let mut wire = match &spec.transport {
            Transport::Stdio => Wire::Bridge(
                Endpoint::bind(BridgeConfig {
                    mcp_version: spec.mcp_version,
                    ..self.inner.bridge.clone()
                })
                .await
                .map_err(ProcessError::Bind)?,
            ),
            // A picked port is never the one of a child this one replaces
            // (that one may still be stopping); a fixed one waits for it
            // below.
            Transport::Http { port, path } => Wire::Web(WebWire {
                port: match port {
                    Some(p) => *p,
                    None => web::pick_port().await.map_err(ProcessError::Bind)?,
                },
                fixed: port.is_some(),
                path: path.clone(),
                found: None,
                publish: None,
                predecessor: None,
            }),
        };
        let url = wire.url();
        let reach = match &wire {
            Wire::Bridge(_) => Reach::Up(url.clone()),
            Wire::Web(_) => Reach::down("The server is starting.", Duration::from_secs(1)),
        };
        let (ctl, ctl_rx) = mpsc::unbounded_channel();
        let (done_tx, done) = watch::channel(false);
        let generation = self.inner.next_gen.fetch_add(1, Ordering::SeqCst);
        {
            let mut procs = self.procs();
            // `shutdown` sets the flag before it drains under this lock:
            // either the flag is set here, or its drain takes this entry.
            if self.inner.shut_down.load(Ordering::SeqCst) {
                return Err(ProcessError::ShuttingDown);
            }
            // Another `ensure` for the same spec may have won while we bound.
            if let Some(p) = procs.get(name)
                && p.spec == spec
            {
                return Ok(p.url.clone());
            }
            let old = procs.insert(
                name.to_owned(),
                Proc {
                    generation,
                    spec: spec.clone(),
                    url: url.clone(),
                    reach: reach.clone(),
                    ctl,
                    done,
                },
            );
            // Under the processes lock (always taken first), so an old
            // supervisor's `set_reach` or `set_version`, or a `stop` or
            // `shutdown` clear, can't land after this.
            self.inner.targets.send_modify(|m| {
                m.insert(name.to_owned(), reach);
            });
            self.inner
                .versions
                .send_if_modified(|m| m.remove(name).is_some());
            self.inner.states.send_modify(|m| {
                m.insert(name.to_owned(), ProcessState::Starting);
            });
            // A web server child on the fixed port its predecessor had
            // starts once that one is gone, or it would find the old one
            // listening. Unless the entry it replaces was on that port, it
            // is any stopping child there, whatever server it was. Under
            // the processes lock, as every `retire` is, so none is missed.
            if let Wire::Web(w) = &mut wire
                && w.fixed
            {
                let port = w.port;
                w.predecessor = old
                    .as_ref()
                    .filter(|o| {
                        matches!(o.spec.transport, Transport::Http { .. })
                            && o.url.port() == Some(port)
                    })
                    .map(|o| o.done.clone())
                    .or_else(|| {
                        self.inner
                            .stopping
                            .lock()
                            .unwrap_or_else(|e| e.into_inner())
                            .iter()
                            .find(|s| s.web_port == Some(port) && !*s.done.borrow())
                            .map(|s| s.done.clone())
                    });
            }
            if let Some(old) = old {
                // A config edit: the old child goes, a new one starts at once.
                self.retire(old);
            }
        }
        tokio::spawn(supervise(
            self.inner.clone(),
            name.to_owned(),
            generation,
            spec,
            wire,
            ctl_rx,
            done_tx,
        ));
        Ok(url)
    }

    /// Called under the processes lock that removed `p`, so an `ensure`
    /// sees it either as an entry or as stopping.
    fn retire(&self, p: Proc) {
        let _ = p.ctl.send(Ctl::Stop);
        let mut stopping = self
            .inner
            .stopping
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        stopping.retain(|s| !*s.done.borrow());
        stopping.push(Stopping {
            web_port: match p.spec.transport {
                Transport::Http { .. } => p.url.port(),
                Transport::Stdio => None,
            },
            install: p.spec.package.as_ref().map(|r| r.pkg.key()),
            done: p.done,
        });
    }

    /// Stops the child for `name` (pause, remove, sign-out). It is gone from
    /// [`states`](Self::states) at once; the returned future resolves when
    /// the process has exited.
    pub fn stop(&self, name: &str) -> impl Future<Output = ()> + Send + 'static {
        let done = {
            let mut procs = self.procs();
            let removed = procs.remove(name);
            self.inner
                .targets
                .send_if_modified(|m| m.remove(name).is_some());
            self.inner
                .versions
                .send_if_modified(|m| m.remove(name).is_some());
            self.inner
                .states
                .send_if_modified(|m| m.remove(name).is_some());
            removed.map(|p| {
                let done = p.done.clone();
                self.retire(p);
                done
            })
        };
        async move {
            if let Some(mut d) = done {
                let _ = d.wait_for(|v| *v).await;
            }
        }
    }

    /// Kills every child that still has a pidfile, at once. For when a
    /// graceful [`shutdown`](Self::shutdown) ran out of time.
    pub fn kill_leftovers(&self) -> Vec<u32> {
        sweep_pidfiles(&self.inner.dirs.run)
    }

    /// Restarts the child now and clears the crash-loop cap ("Try again").
    /// A no-op for a server with no child.
    pub fn restart(&self, name: &str) {
        if let Some(p) = self.procs().get(name) {
            let _ = p.ctl.send(Ctl::Restart);
        }
    }

    /// Stops every child, all at once, and any package test (its installer
    /// or its child) with them. Callers bound it with a timeout; a later
    /// `ensure` is refused.
    pub async fn shutdown(&self) {
        self.inner.shut_down.store(true, Ordering::SeqCst);
        self.cancel_tests();
        {
            let mut procs = self.procs();
            for (_, p) in procs.drain() {
                self.retire(p);
            }
            self.inner.targets.send_if_modified(|m| {
                let had = !m.is_empty();
                m.clear();
                had
            });
            self.inner.versions.send_if_modified(|m| {
                let had = !m.is_empty();
                m.clear();
                had
            });
            self.inner.states.send_if_modified(|m| {
                let had = !m.is_empty();
                m.clear();
                had
            });
        }
        let waits: Vec<watch::Receiver<bool>> = self
            .inner
            .stopping
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|s| s.done.clone())
            .collect();
        for mut d in waits {
            let _ = d.wait_for(|v| *v).await;
        }
        let _ = self
            .inner
            .tests_running
            .subscribe()
            .wait_for(|n| *n == 0)
            .await;
    }
}

/// A package test in progress (see [`ProcessManager::begin_test`]).
/// Dropping it marks the test finished.
pub struct TestGuard {
    pm: ProcessManager,
    id: String,
    cancel: watch::Receiver<bool>,
}

impl TestGuard {
    /// What [`ProcessManager::test_package`] watches for a cancel.
    pub fn cancel_signal(&self) -> watch::Receiver<bool> {
        self.cancel.clone()
    }
}

impl Drop for TestGuard {
    fn drop(&mut self) {
        self.pm.end_test(&self.id);
    }
}

impl Inner {
    /// Whether a child runs (or is stopping) from install `key`, or it is
    /// the last test's.
    fn in_use(&self, key: &str) -> bool {
        let tested = self.tested.lock().unwrap_or_else(|e| e.into_inner());
        if tested.as_deref() == Some(key) {
            return true;
        }
        drop(tested);
        let running = self
            .procs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .values()
            .any(|p| p.spec.package.as_ref().is_some_and(|r| r.pkg.key() == key));
        running
            || self
                .stopping
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .iter()
                .any(|s| !*s.done.borrow() && s.install.as_deref() == Some(key))
    }

    /// Publishes `state` unless this supervisor was replaced or stopped;
    /// under the processes lock, as in [`set_reach`](Self::set_reach).
    fn set(&self, name: &str, generation: u64, state: ProcessState) {
        let procs = self.procs.lock().unwrap_or_else(|e| e.into_inner());
        if procs.get(name).is_some_and(|p| p.generation == generation) {
            self.states.send_if_modified(|m| {
                if m.get(name) == Some(&state) {
                    return false;
                }
                m.insert(name.to_owned(), state);
                true
            });
        }
    }

    /// Sets how `name` is reached unless this supervisor was replaced or
    /// stopped.
    /// The watch is written under the processes lock (taken first, as
    /// everywhere), so a replaced or stopped supervisor can never overwrite
    /// its successor's entry, nor bring back a removed one.
    fn set_reach(&self, name: &str, generation: u64, reach: Reach) {
        let mut procs = self.procs.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(p) = procs.get_mut(name)
            && p.generation == generation
            && p.reach != reach
        {
            if let Reach::Up(u) = &reach {
                p.url = u.clone();
            }
            p.reach = reach.clone();
            self.targets.send_modify(|m| {
                m.insert(name.to_owned(), reach);
            });
        }
    }

    /// Sets (`Some`) or clears the MCP version `name`'s child is served as,
    /// unless this supervisor was replaced or stopped; under the processes
    /// lock, as in [`set_reach`](Self::set_reach). A clear marks the run
    /// `ended`: its bridge may still report a version after its exit, and
    /// that one is dropped.
    fn set_version(
        &self,
        name: &str,
        generation: u64,
        version: Option<McpVersion>,
        ended: &AtomicBool,
    ) {
        let procs = self.procs.lock().unwrap_or_else(|e| e.into_inner());
        match version {
            None => ended.store(true, Ordering::Relaxed),
            Some(_) if ended.load(Ordering::Relaxed) => return,
            Some(_) => {}
        }
        if procs.get(name).is_some_and(|p| p.generation == generation) {
            self.versions.send_if_modified(|m| match version {
                Some(v) => m.insert(name.to_owned(), v) != Some(v),
                None => m.remove(name).is_some(),
            });
        }
    }

    /// One run's events: the child's output to the log book, and to `tail`
    /// when given; the MCP version its bridge reports, until its exit
    /// clears it. Called once per launch, so what a run's bridge reports
    /// after that exit is dropped, and a respawn starts unknown.
    fn events(self: &Arc<Self>, name: &str, generation: u64, tail: Option<Arc<Tail>>) -> EventSink {
        let inner = self.clone();
        let logs = self.logs.clone();
        let name = name.to_owned();
        let ended = AtomicBool::new(false);
        Arc::new(move |e| {
            if let (
                Some(t),
                BridgeEvent::Stderr(l) | BridgeEvent::StdoutNoise(l) | BridgeEvent::ServerLog(l),
            ) = (&tail, &e)
            {
                t.push(l);
            }
            match e {
                BridgeEvent::Stderr(l) => logs.push_from(&name, LogSource::Stderr, l),
                BridgeEvent::StdoutNoise(l) | BridgeEvent::ServerLog(l) => {
                    logs.push_from(&name, LogSource::Stdout, l)
                }
                BridgeEvent::Note(l) => logs.push(&name, l),
                BridgeEvent::McpVersion(v) => inner.set_version(&name, generation, Some(v), &ended),
                BridgeEvent::Exited(_) => inner.set_version(&name, generation, None, &ended),
                BridgeEvent::Spawned { .. } => {}
            }
        })
    }

    /// What to spawn: a custom command with `~` and `%NAME%` filled in (never
    /// in env values) and bare tool names resolved to the bundled runtimes,
    /// or a package's program; an isolated environment (docs/PHASE3.md §3,
    /// "Child environment") with the env values from the keychain last,
    /// then `PORT` for a web server child.
    async fn launch_spec(
        &self,
        name: &str,
        spec: &RunSpec,
        prepared: Option<&Prepared>,
        port: Option<u16>,
    ) -> Result<LaunchSpec, String> {
        let parent = runtimes::parent_env();
        let fill = |s: &str| match spec.package {
            None => program::expand(s, &parent),
            Some(_) => s.to_owned(),
        };
        let command = fill(&spec.command);
        let args: Vec<String> = spec.args.iter().map(|a| fill(a)).collect();
        let cwd = match &spec.cwd {
            Some(c) => fill(&c.to_string_lossy()).into(),
            None => self.work_dir(name),
        };
        match program::missing(&command, Some(&cwd), runtimes::Os::HOST) {
            Some(Missing::Folder(f)) => return Err(program::no_folder(f)),
            Some(Missing::Program) => {
                return Err(spawn_error(&command, &io::ErrorKind::NotFound.into()));
            }
            None => {}
        }
        // No names, no keychain read (and no keychain prompt per start).
        let stored = if spec.env_keys.is_empty() {
            BTreeMap::new()
        } else {
            let secrets = self.secrets.clone();
            let server = name.to_owned();
            tokio::task::spawn_blocking(move || secrets.load_env(&server))
                .await
                .map_err(|e| e.to_string())
                .and_then(|r| r.map_err(|e| e.to_string()))
                .map_err(|e| {
                    tracing::warn!(error = %e, name, "could not read the server's settings");
                    "Couldn't read this server's settings from the system keychain.".to_owned()
                })?
        };
        let user = spec
            .env_keys
            .iter()
            .filter_map(|k| stored.get(k).map(|v| (k.clone(), v.clone())))
            .chain(port.map(|p| ("PORT".to_owned(), p.to_string())));
        Ok(self.assemble(prepared, &command, &args, user, cwd))
    }

    /// `<servers>/<name>/`, created: GUI apps start in `/`.
    fn work_dir(&self, name: &str) -> PathBuf {
        let dir = self.dirs.servers.join(name);
        if let Err(e) = std::fs::create_dir_all(&dir) {
            tracing::warn!(error = %e, dir = %dir.display(), "could not create the working folder");
        }
        dir
    }

    fn env_dirs(&self) -> runtimes::EnvDirs<'_> {
        runtimes::EnvDirs {
            data: &self.dirs.data,
            cache: &self.dirs.cache,
        }
    }

    fn assemble(
        &self,
        prepared: Option<&Prepared>,
        command: &str,
        args: &[String],
        user: impl IntoIterator<Item = (String, String)>,
        cwd: PathBuf,
    ) -> LaunchSpec {
        let none = Extra::default();
        let extra = prepared.map_or(&none, |p| &p.extra);
        let parent = runtimes::parent_env();
        let env = runtimes::child_env_with(parent, &self.runtimes, self.env_dirs(), extra, user);
        let (program, args) = match prepared {
            Some(p) => {
                let home = env
                    .iter()
                    .find(|(k, _)| k == "HOME" || k.eq_ignore_ascii_case("USERPROFILE"))
                    .map(|(_, v)| v.as_str());
                let args = p
                    .prefix
                    .iter()
                    .cloned()
                    .chain(args.iter().map(|a| expand_home(a, home)))
                    .collect();
                (p.program.clone(), args)
            }
            None => self.runtimes.resolve_command(command, args),
        };
        LaunchSpec {
            program,
            args,
            env,
            clear_env: true,
            cwd: Some(cwd),
        }
    }

    fn install_env(&self) -> InstallEnv<'_> {
        InstallEnv {
            runtimes: &self.runtimes,
            dirs: self.env_dirs(),
        }
    }

    /// Installs the package if needed and picks its program. A stop
    /// during the install cancels it.
    async fn prepare(
        &self,
        name: &str,
        generation: u64,
        run: &PackageRun,
        ctl: &mut mpsc::UnboundedReceiver<Ctl>,
    ) -> Prep {
        let installed = match self.installs.find(&run.pkg) {
            Some(i) => i,
            None => {
                self.logs
                    .push(name, format!("Installing {}", run.pkg.describe()));
                self.set(
                    name,
                    generation,
                    ProcessState::Installing {
                        phase: ProgressPhase::Downloading,
                    },
                );
                let progress = |phase: ProgressPhase, line: Option<String>| {
                    self.set(name, generation, ProcessState::Installing { phase });
                    if let Some(l) = &line
                        && !l.starts_with("npm http")
                    {
                        self.logs.push(name, l.clone());
                    }
                    let _ = self.progress.send(PackageProgress {
                        test_id: None,
                        name: Some(name.to_owned()),
                        phase,
                        line,
                    });
                };
                let (cancel_tx, cancel_rx) = watch::channel(false);
                let install = self.installs.ensure(
                    &run.pkg,
                    self.install_env(),
                    &progress,
                    Cancel::new(cancel_rx),
                );
                tokio::pin!(install);
                let result = loop {
                    tokio::select! {
                        r = &mut install => break r,
                        c = ctl.recv() => match c {
                            // Already installing; the start follows.
                            Some(Ctl::Restart) => {}
                            _ => {
                                let _ = cancel_tx.send(true);
                                let _ = install.await;
                                return Prep::Stop;
                            }
                        },
                    }
                };
                match result {
                    Ok(i) => {
                        self.logs.push(name, "Installed");
                        i
                    }
                    Err(InstallError::Cancelled) => return Prep::Stop,
                    Err(InstallError::NoRuntime) => {
                        return Prep::Failed {
                            message: packages::NO_RUNTIME.into(),
                            retry: Retry::Never,
                        };
                    }
                    // This copy's own tools: trying again won't help.
                    Err(InstallError::NotStarted(message)) => {
                        return Prep::Failed {
                            message,
                            retry: Retry::Never,
                        };
                    }
                    Err(e) => {
                        self.logs.push(
                            name,
                            format!("Couldn't install {}: {e}", run.pkg.describe()),
                        );
                        return if e.is_network() {
                            Prep::Failed {
                                message: format!(
                                    "Couldn't install {}. Check your internet connection.",
                                    run.pkg.describe()
                                ),
                                retry: Retry::Network,
                            }
                        } else {
                            Prep::Failed {
                                message: format!("Couldn't install {}.", run.pkg.describe()),
                                retry: Retry::Installer,
                            }
                        };
                    }
                }
            }
        };
        let bin = match packages::pick_bin(
            run.pkg.registry,
            &run.pkg.package,
            &installed.bins,
            run.command.as_deref(),
        ) {
            Pick::One(b) => b,
            Pick::Choose(options) => {
                return Prep::Failed {
                    message: format!(
                        "This package has more than one program ({}). Remove it and add it again, picking one under More options.",
                        options.join(", ")
                    ),
                    retry: Retry::Never,
                };
            }
            Pick::None => {
                return Prep::Failed {
                    message: NO_PROGRAM.into(),
                    retry: Retry::Never,
                };
            }
        };
        match installed.prepare(bin, &self.runtimes) {
            Ok(p) => Prep::Ready(p),
            Err(message) => Prep::Failed {
                message,
                retry: Retry::Never,
            },
        }
    }
}

pub const NO_PROGRAM: &str =
    "This package has no program to run, so it isn't a server mcpwarp can start.";

/// Installs the installer itself refused (no such version, a failed
/// build, a timeout) are tried this many times before giving up.
pub const INSTALLER_TRIES: usize = 3;
/// How long a web server child on a fixed port waits for the child it
/// replaces (same port) to be gone; its graceful stop takes at most ~4 s.
const PREDECESSOR_WAIT: Duration = Duration::from_secs(10);
/// Test ids remembered as cancelled before they began.
pub const EARLY_CANCELS: usize = 16;

enum Retry {
    /// Offline and the like: later, for as long as it takes.
    Network,
    /// The installer refused: a few more times, then give up.
    Installer,
    Never,
}

enum Prep {
    Ready(Prepared),
    Stop,
    Failed { message: String, retry: Retry },
}

enum Outcome {
    Exited(stdio_bridge::Exit),
    /// A web server child that didn't listen in time, then stopped by us:
    /// always a quick exit, and the words say why.
    NotReady(stdio_bridge::Exit),
    Restart,
    Stop,
    /// Stopped; retrying won't help until the user does something.
    GaveUp(String),
}

/// Waits for "Try again" (true) or a stop (false) after giving up.
async fn parked(ctl: &mut mpsc::UnboundedReceiver<Ctl>) -> bool {
    matches!(ctl.recv().await, Some(Ctl::Restart))
}

/// How the relay reaches a child.
enum Wire {
    /// A stdio child behind its bridge, which outlives restarts.
    Bridge(Endpoint),
    /// A child that serves HTTP itself.
    Web(WebWire),
}

struct WebWire {
    /// What it's told in `PORT`; kept across restarts.
    port: u16,
    /// Set by the user: never moved.
    fixed: bool,
    /// The user's path, if any.
    path: Option<String>,
    /// Where it answered last: its address (the port may be one it chose
    /// itself) and the MCP path, which is kept across restarts.
    found: Option<(Option<SocketAddr>, String)>,
    /// Publishes how it's reached; set by its supervisor.
    publish: Option<Arc<dyn Fn(Reach) + Send + Sync>>,
    /// The child it replaces on the same fixed port: done when gone.
    predecessor: Option<watch::Receiver<bool>>,
}

impl WebWire {
    fn url(&self) -> Url {
        let ours = SocketAddr::from((Ipv4Addr::LOCALHOST, self.port));
        match &self.found {
            Some((addr, path)) => web::local_url(addr.unwrap_or(ours), path),
            None => web::local_url(ours, self.path.as_deref().unwrap_or(web::DEFAULT_PATH)),
        }
    }
}

impl Wire {
    fn url(&self) -> Url {
        match self {
            Self::Bridge(e) => e.url().parse().expect("a valid loopback URL"),
            Self::Web(w) => w.url(),
        }
    }

    /// Nothing to forward to for now: the bridge answers 503 with `reason`;
    /// for a web server child the route itself is marked down, so the
    /// relay answers 503 and never connects to its port.
    /// [`set_down`](Self::set_down) for a web server child only, before
    /// its graceful stop: its route goes down while it still listens. A
    /// bridge answers for its child during a stop by itself.
    fn set_down_web(&self, reason: impl Into<String>, retry_after: Duration) {
        if matches!(self, Self::Web(_)) {
            self.set_down(reason, retry_after);
        }
    }

    fn set_down(&self, reason: impl Into<String>, retry_after: Duration) {
        match self {
            Self::Bridge(e) => e.set_down(reason, retry_after),
            Self::Web(w) => {
                if let Some(p) = &w.publish {
                    p(Reach::down(reason, retry_after));
                }
            }
        }
    }
}

/// How a web server child's start went.
enum WebUp {
    Up(SocketAddr, String),
    NotListening,
    NoEndpoint(SocketAddr, Vec<String>),
}

/// Waits for `w`'s child to listen (ignoring `foreign` ports, which were
/// listening before it started), then checks its MCP path: the one found
/// earlier, else the user's, else discovery.
async fn web_up(w: &WebWire, foreign: &[u16], tail: &Tail, limit: Duration) -> WebUp {
    let Some(addr) = web::wait_listening(w.port, None, foreign, tail, limit).await else {
        return WebUp::NotListening;
    };
    if let Some((_, path)) = &w.found
        && let Ok(p) = web::find_endpoint(addr, Some(path)).await
    {
        return WebUp::Up(addr, p);
    }
    match web::find_endpoint(addr, w.path.as_deref()).await {
        Ok(path) => WebUp::Up(addr, path),
        Err(tried) => WebUp::NoEndpoint(addr, tried),
    }
}

/// What happens to a child once it's spawned, before the usual wait.
enum Pre {
    /// Wait for it to exit or be told otherwise.
    Run,
    Exited(stdio_bridge::Exit),
    /// Stop it, then go on with this.
    Stop(Outcome),
}

async fn supervise(
    inner: Arc<Inner>,
    name: String,
    generation: u64,
    spec: RunSpec,
    mut wire: Wire,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    done: watch::Sender<bool>,
) {
    let policy = inner.policy.clone();
    let mut quick: VecDeque<Instant> = VecDeque::new();
    let mut attempt: u32 = 0;
    let mut install_attempt: usize = 0;
    let mut installer_failures: usize = 0;
    let mut predecessor = None;
    if let Wire::Web(w) = &mut wire {
        let (inner, name) = (inner.clone(), name.clone());
        w.publish = Some(Arc::new(move |r| inner.set_reach(&name, generation, r)));
        predecessor = w.predecessor.take();
    }
    // Bounded: a predecessor's stop takes at most its stop timings. Then
    // its port may stay open a moment longer (a child another server
    // spawned at that instant can inherit the socket on macOS, where
    // close-on-exec isn't set atomically), so wait for it to free up too.
    if let (Some(mut d), Wire::Web(w)) = (predecessor, &wire) {
        let port = w.port;
        let wait = tokio::time::timeout(PREDECESSOR_WAIT, async move {
            let _ = d.wait_for(|v| *v).await;
            while web::port_taken(port).await {
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        });
        tokio::pin!(wait);
        loop {
            tokio::select! {
                _ = &mut wait => break,
                c = ctl.recv() => match c {
                    // Starting anyway, once the old one is gone.
                    Some(Ctl::Restart) => {}
                    _ => {
                        let _ = done.send(true);
                        return;
                    }
                },
            }
        }
    }
    'run: loop {
        let prepared = match &spec.package {
            None => None,
            Some(run) => {
                wire.set_down("The server is being installed.", Duration::from_secs(5));
                let prep = match inner.prepare(&name, generation, run, &mut ctl).await {
                    Prep::Failed {
                        retry: Retry::Installer,
                        message,
                    } => {
                        installer_failures += 1;
                        if installer_failures >= INSTALLER_TRIES {
                            Prep::Failed {
                                message: format!(
                                    "mcpwarp couldn't install {} after {INSTALLER_TRIES} tries. The logs say why.",
                                    run.pkg.describe()
                                ),
                                retry: Retry::Never,
                            }
                        } else {
                            Prep::Failed {
                                message,
                                retry: Retry::Installer,
                            }
                        }
                    }
                    p => p,
                };
                match prep {
                    Prep::Ready(p) => {
                        install_attempt = 0;
                        installer_failures = 0;
                        Some(p)
                    }
                    Prep::Stop => break 'run,
                    Prep::Failed {
                        message,
                        retry: Retry::Network | Retry::Installer,
                    } => {
                        // Offline: try again later, forever. An installer
                        // refusal: until INSTALLER_TRIES.
                        let b = &policy.install_backoff;
                        let delay = b[install_attempt.min(b.len() - 1)];
                        install_attempt += 1;
                        inner.logs.push(
                            &name,
                            format!("Trying the install again in {} s", secs(delay)),
                        );
                        inner.set(
                            &name,
                            generation,
                            ProcessState::Crashed {
                                last_exit: None,
                                message,
                                gave_up: false,
                                retry_in_ms: Some(delay.as_millis() as u64),
                            },
                        );
                        wire.set_down("The server couldn't be installed yet.", delay);
                        tokio::select! {
                            _ = tokio::time::sleep(delay) => {}
                            c = ctl.recv() => match c {
                                Some(Ctl::Restart) => {
                                    install_attempt = 0;
                                    installer_failures = 0;
                                }
                                _ => break 'run,
                            },
                        }
                        continue 'run;
                    }
                    Prep::Failed {
                        message,
                        retry: Retry::Never,
                    } => {
                        inner.logs.push(&name, format!("Couldn't start: {message}"));
                        inner.set(
                            &name,
                            generation,
                            ProcessState::Crashed {
                                last_exit: None,
                                message,
                                gave_up: true,
                                retry_in_ms: None,
                            },
                        );
                        wire.set_down("The server couldn't start.", Duration::from_secs(30));
                        if parked(&mut ctl).await {
                            quick.clear();
                            attempt = 0;
                            install_attempt = 0;
                            installer_failures = 0;
                            continue 'run;
                        }
                        break 'run;
                    }
                }
            }
        };
        inner.set(&name, generation, ProcessState::Starting);
        wire.set_down("The server is starting.", Duration::from_secs(1));
        inner.logs.push(&name, "Starting");
        // A web server child keeps its port, unless something else took it
        // meanwhile. A fixed port (the user's, or one the program insists
        // on) isn't moved: another program on it is an error, never
        // mistaken for the child.
        let mut port_error = None;
        let mut web_port = None;
        let mut foreign = Vec::new();
        if let Wire::Web(w) = &mut wire {
            if web::port_taken(w.port).await {
                if w.fixed {
                    port_error = Some(format!(
                        "Port {} is in use by another program. Close it, or set another port under More options.",
                        w.port
                    ));
                } else {
                    match web::pick_port().await {
                        Ok(p) => {
                            inner
                                .logs
                                .push(&name, format!("Port {} is in use; using {p}", w.port));
                            w.port = p;
                            if let Some((addr, _)) = &mut w.found {
                                *addr = None;
                            }
                        }
                        Err(e) => {
                            port_error = Some(format!("Couldn't find a free port for it: {e}."))
                        }
                    }
                }
            }
            // A port it chose itself last time counts only if it's free now.
            let own = w
                .found
                .as_ref()
                .and_then(|(a, _)| a.map(|a| a.port()))
                .filter(|p| *p != w.port);
            foreign = web::listening_now(own).await;
            web_port = Some(w.port);
        }
        let tail = web_port.map(|_| Tail::new());
        let launched = match port_error {
            Some(m) => Err(m),
            None => match inner
                .launch_spec(&name, &spec, prepared.as_ref(), web_port)
                .await
            {
                Ok(ls) => match &wire {
                    Wire::Bridge(ep) => {
                        inner
                            .launcher
                            .launch(ls, ep, inner.events(&name, generation, None))
                    }
                    Wire::Web(_) => inner
                        .launcher
                        .launch_web(ls, inner.events(&name, generation, tail.clone())),
                }
                .map_err(|e| spawn_error(&spec.command, &e)),
                Err(m) => Err(m),
            },
        };
        let mut child = match launched {
            Ok(c) => c,
            Err(message) => {
                // Retrying won't help: missing program, no permission, a
                // fixed port another program holds.
                inner.logs.push(&name, format!("Couldn't start: {message}"));
                inner.set(
                    &name,
                    generation,
                    ProcessState::Crashed {
                        last_exit: None,
                        message: message.clone(),
                        gave_up: true,
                        retry_in_ms: None,
                    },
                );
                // Details stay in the state and the log, not the public 503.
                wire.set_down("The server couldn't start.", Duration::from_secs(30));
                if parked(&mut ctl).await {
                    quick.clear();
                    attempt = 0;
                    continue 'run;
                }
                break 'run;
            }
        };
        let pid = child.pid();
        // Per run, so a stopping predecessor never deletes this child's file.
        let pid_key = format!("{name}.{generation}");
        pidfile::write(&inner.dirs.run, &pid_key, pid, &spec.command);
        let started = Instant::now();
        let mut running = false;
        // A web server child counts as running (and its route as up) once it
        // listens and its MCP path answers, after every start.
        let pre = match (&mut wire, &tail) {
            (Wire::Web(w), Some(tail)) => {
                let up = tokio::select! {
                    r = web_up(w, &foreign, tail, policy.ready_timeout) => Ok(r),
                    exit = child.wait() => Err(Pre::Exited(exit)),
                    c = ctl.recv() => Err(Pre::Stop(match c {
                        Some(Ctl::Restart) => Outcome::Restart,
                        _ => Outcome::Stop,
                    })),
                };
                match up {
                    Ok(WebUp::Up(addr, path)) => {
                        w.found = Some((Some(addr), path));
                        inner.set_reach(&name, generation, Reach::Up(w.url()));
                        inner
                            .logs
                            .push(&name, format!("Listening on port {}", addr.port()));
                        running = true;
                        inner.set(
                            &name,
                            generation,
                            ProcessState::Running {
                                pid,
                                since_ms: now_ms(),
                            },
                        );
                        Pre::Run
                    }
                    Ok(WebUp::NotListening) => {
                        inner.logs.push(
                            &name,
                            format!(
                                "Nothing listened on port {} within {} s",
                                w.port,
                                secs(policy.ready_timeout)
                            ),
                        );
                        Pre::Stop(Outcome::NotReady(stdio_bridge::Exit {
                            code: None,
                            signal: None,
                            uptime: Duration::ZERO,
                        }))
                    }
                    Ok(WebUp::NoEndpoint(addr, tried)) => Pre::Stop(Outcome::GaveUp(format!(
                        "Nothing on port {} answered like an MCP server (mcpwarp tried {}). The logs may say why.",
                        addr.port(),
                        web::tried_paths(&tried)
                    ))),
                    Err(pre) => pre,
                }
            }
            _ => Pre::Run,
        };
        let outcome = match pre {
            Pre::Run => loop {
                tokio::select! {
                    exit = child.wait() => break Outcome::Exited(exit),
                    _ = tokio::time::sleep_until(started + policy.running_after), if !running => {
                        running = true;
                        inner.set(&name, generation,ProcessState::Running { pid, since_ms: now_ms() });
                    }
                    c = ctl.recv() => {
                        let restart = matches!(c, Some(Ctl::Restart));
                        wire.set_down_web("The server is restarting.", Duration::from_secs(1));
                        let exit = child.stop().await;
                        inner.logs.push(&name, format!("Stopped ({})", Exit::from(&exit).describe()));
                        break if restart { Outcome::Restart } else { Outcome::Stop };
                    }
                }
            },
            Pre::Exited(exit) => Outcome::Exited(exit),
            Pre::Stop(next) => {
                wire.set_down_web("The server is restarting.", Duration::from_secs(1));
                let exit = child.stop().await;
                match next {
                    // The stop's own exit, with the uptime it really had.
                    Outcome::NotReady(_) => Outcome::NotReady(exit),
                    next => {
                        inner
                            .logs
                            .push(&name, format!("Stopped ({})", Exit::from(&exit).describe()));
                        next
                    }
                }
            }
        };
        pidfile::remove(&inner.dirs.run, &pid_key);
        // Its port is nobody's now: the route stops pointing at it.
        wire.set_down("The server is restarting.", Duration::from_secs(1));
        let (exit, not_ready) = match outcome {
            Outcome::Stop => break 'run,
            Outcome::Restart => {
                quick.clear();
                attempt = 0;
                continue 'run;
            }
            Outcome::GaveUp(message) => {
                inner.logs.push(&name, format!("Couldn't start: {message}"));
                inner.set(
                    &name,
                    generation,
                    ProcessState::Crashed {
                        last_exit: None,
                        message,
                        gave_up: true,
                        retry_in_ms: None,
                    },
                );
                wire.set_down("The server couldn't start.", Duration::from_secs(30));
                if parked(&mut ctl).await {
                    quick.clear();
                    attempt = 0;
                    continue 'run;
                }
                break 'run;
            }
            Outcome::Exited(e) => (e, false),
            Outcome::NotReady(e) => (e, true),
        };
        let last_exit = Exit::from(&exit);
        inner.logs.push(
            &name,
            format!(
                "Stopped ({}) after {} s",
                last_exit.describe(),
                exit.uptime.as_secs()
            ),
        );
        let now = Instant::now();
        if exit.uptime >= policy.healthy_after && !not_ready {
            attempt = 0;
        } else {
            quick.push_back(now);
        }
        while quick
            .front()
            .is_some_and(|t| now.duration_since(*t) > policy.crash_window)
        {
            quick.pop_front();
        }
        if quick.len() >= policy.crash_cap {
            inner.logs.push(
                &name,
                format!("Gave up after {} quick stops", policy.crash_cap),
            );
            // Not "keeps stopping": it never got going. No exit to show.
            inner.set(
                &name,
                generation,
                if not_ready {
                    ProcessState::Crashed {
                        last_exit: None,
                        message: NEVER_OPENED.into(),
                        gave_up: true,
                        retry_in_ms: None,
                    }
                } else {
                    ProcessState::Crashed {
                        last_exit: Some(last_exit),
                        message: GAVE_UP.into(),
                        gave_up: true,
                        retry_in_ms: None,
                    }
                },
            );
            wire.set_down("The server keeps stopping.", Duration::from_secs(30));
            if parked(&mut ctl).await {
                quick.clear();
                attempt = 0;
                continue 'run;
            }
            break 'run;
        }
        let delay = policy.backoff[(attempt as usize).min(policy.backoff.len() - 1)];
        attempt += 1;
        inner
            .logs
            .push(&name, format!("Restarting in {} s", secs(delay)));
        inner.set(
            &name,
            generation,
            ProcessState::Restarting {
                in_ms: delay.as_millis() as u64,
                attempt,
                last_exit,
                message: not_ready.then(|| {
                    format!(
                        "Its web address didn't open within {} s. mcpwarp is trying again.",
                        secs(policy.ready_timeout)
                    )
                }),
            },
        );
        wire.set_down(
            format!("The server stopped; it starts again in {} s.", secs(delay)),
            delay,
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            c = ctl.recv() => match c {
                Some(Ctl::Restart) => {
                    quick.clear();
                    attempt = 0;
                }
                _ => break 'run,
            },
        }
    }
    drop(wire);
    let _ = done.send(true);
}

#[cfg(test)]
pub(crate) mod tests;
