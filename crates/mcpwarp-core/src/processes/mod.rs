//! The supervisor for process-backed servers (docs/PHASE3.md §2). It lives
//! next to the [`LogBook`], outside the engine, so a runtime restart (an
//! endpoint change) doesn't restart children: a new engine calls
//! [`ProcessManager::ensure`] with the same spec and gets the same URL.
//!
//! A child runs if and only if its server is enabled locally. Each one sits
//! behind a [`stdio_bridge::Endpoint`] bound before the child starts, so
//! the relay's route stays valid across restarts (503 meanwhile).

mod package_test;
pub mod packages;
mod pidfile;
pub mod runtimes;
mod secrets;

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::Serialize;
use stdio_bridge::{
    BridgeConfig, BridgeEvent, Endpoint, EventSink, LaunchSpec, StdioServer, StopTimings,
};
use tokio::sync::{broadcast, mpsc, watch};
use tokio::time::Instant;
use url::Url;

pub use package_test::{PackageTestResult, TestSpec, TimeoutPhase};
pub use packages::registry::{Lookup, Registries, Suggestion};
pub use packages::{
    Cancel, InstallError, InstallRunner, Installs, PackageProgress, PackageRef, ProcessRunner,
    ProgressPhase,
};
pub use pidfile::{PidFile, start_time as process_start_time, sweep as sweep_pidfiles};
pub use runtimes::Runtimes;
pub use secrets::{ENV_CAP, KeychainSecrets, MemorySecrets, SecretError, SecretStore};

use crate::config::{Registry, Target};
use crate::engine::BoxFuture;
use crate::logs::{LogBook, LogSource};
use packages::{InstallEnv, Pick, Prepared};
use runtimes::Extra;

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
            } => Some(Self {
                command: command.clone(),
                args: args.clone(),
                env_keys: env_keys.clone(),
                cwd: cwd.clone(),
                package: None,
            }),
            Target::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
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
            }),
            _ => None,
        }
    }
}

/// `~` and `~/…` in a package server's arguments mean the home folder, as
/// they would in the shell the README snippet was written for (no shell
/// runs here).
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
        }
    }
}

pub const GAVE_UP: &str =
    "It stopped 5 times in a few minutes, so mcpwarp stopped trying. The logs may say why.";

/// Starts children. The seam that lets supervisor tests use scripted ones.
pub trait Launcher: Send + Sync + 'static {
    /// Spawns a child and attaches it to `endpoint`.
    fn launch(
        &self,
        spec: LaunchSpec,
        endpoint: &Endpoint,
        events: EventSink,
    ) -> io::Result<Box<dyn RunningChild>>;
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

struct Proc {
    generation: u64,
    spec: RunSpec,
    url: Url,
    ctl: mpsc::UnboundedSender<Ctl>,
    done: watch::Receiver<bool>,
}

/// A supervisor told to stop that may still be stopping its child, and
/// the install its child runs from (kept until it is done).
struct Stopping {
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
    procs: Mutex<HashMap<String, Proc>>,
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

    fn procs(&self) -> std::sync::MutexGuard<'_, HashMap<String, Proc>> {
        self.inner.procs.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Starts the child for `name` unless one with the same spec runs (or
    /// is restarting, or gave up) already. Returns the URL to forward to
    /// at once: the listener binds before the child starts.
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
        let endpoint = Endpoint::bind(self.inner.bridge.clone())
            .await
            .map_err(ProcessError::Bind)?;
        let url: Url = endpoint.url().parse().expect("a valid loopback URL");
        let (ctl, ctl_rx) = mpsc::unbounded_channel();
        let (done_tx, done) = watch::channel(false);
        let generation = self.inner.next_gen.fetch_add(1, Ordering::SeqCst);
        let old = {
            let mut procs = self.procs();
            // Another `ensure` for the same spec may have won while we bound.
            if let Some(p) = procs.get(name)
                && p.spec == spec
            {
                return Ok(p.url.clone());
            }
            procs.insert(
                name.to_owned(),
                Proc {
                    generation,
                    spec: spec.clone(),
                    url: url.clone(),
                    ctl,
                    done,
                },
            )
        };
        self.inner.states.send_modify(|m| {
            m.insert(name.to_owned(), ProcessState::Starting);
        });
        if let Some(old) = old {
            // A config edit: the old child goes, a new one starts at once.
            self.retire(old);
        }
        tokio::spawn(supervise(
            self.inner.clone(),
            name.to_owned(),
            generation,
            spec,
            endpoint,
            ctl_rx,
            done_tx,
        ));
        Ok(url)
    }

    fn retire(&self, p: Proc) {
        let _ = p.ctl.send(Ctl::Stop);
        let mut stopping = self
            .inner
            .stopping
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        stopping.retain(|s| !*s.done.borrow());
        stopping.push(Stopping {
            install: p.spec.package.as_ref().map(|r| r.pkg.key()),
            done: p.done,
        });
    }

    /// Stops the child for `name` (pause, remove). It is gone from
    /// [`states`](Self::states) at once; the returned future resolves when
    /// the process has exited.
    pub fn stop(&self, name: &str) -> impl Future<Output = ()> + Send + 'static {
        let removed = self.procs().remove(name);
        let done = removed.map(|p| {
            let done = p.done.clone();
            self.retire(p);
            done
        });
        self.inner
            .states
            .send_if_modified(|m| m.remove(name).is_some());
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
        let all: Vec<Proc> = self.procs().drain().map(|(_, p)| p).collect();
        for p in all {
            self.retire(p);
        }
        self.inner.states.send_if_modified(|m| {
            let had = !m.is_empty();
            m.clear();
            had
        });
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

    /// Publishes `state` unless this supervisor was replaced or stopped.
    fn set(&self, name: &str, generation: u64, state: ProcessState) {
        let current = self
            .procs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(name)
            .is_some_and(|p| p.generation == generation);
        if current {
            self.states.send_if_modified(|m| {
                if m.get(name) == Some(&state) {
                    return false;
                }
                m.insert(name.to_owned(), state);
                true
            });
        }
    }

    fn events(&self, name: &str) -> EventSink {
        let logs = self.logs.clone();
        let name = name.to_owned();
        Arc::new(move |e| match e {
            BridgeEvent::Stderr(l) => logs.push_from(&name, LogSource::Stderr, l),
            BridgeEvent::StdoutNoise(l) | BridgeEvent::ServerLog(l) => {
                logs.push_from(&name, LogSource::Stdout, l)
            }
            BridgeEvent::Note(l) => logs.push(&name, l),
            BridgeEvent::Spawned { .. } | BridgeEvent::Exited(_) => {}
        })
    }

    /// What to spawn: bare tool names resolved to the bundled runtimes (or
    /// a package's program), an isolated environment (docs/PHASE3.md §3,
    /// "Child environment") with the env values from the keychain last.
    async fn launch_spec(
        &self,
        name: &str,
        spec: &RunSpec,
        prepared: Option<&Prepared>,
    ) -> Result<LaunchSpec, String> {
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
            .filter_map(|k| stored.get(k).map(|v| (k.clone(), v.clone())));
        let cwd = match &spec.cwd {
            Some(c) => c.clone(),
            None => self.work_dir(name),
        };
        Ok(self.assemble(prepared, &spec.command, &spec.args, user, cwd))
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
        let parent = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        let none = Extra::default();
        let extra = prepared.map_or(&none, |p| &p.extra);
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
    Restart,
    Stop,
}

/// Waits for "Try again" (true) or a stop (false) after giving up.
async fn parked(ctl: &mut mpsc::UnboundedReceiver<Ctl>) -> bool {
    matches!(ctl.recv().await, Some(Ctl::Restart))
}

async fn supervise(
    inner: Arc<Inner>,
    name: String,
    generation: u64,
    spec: RunSpec,
    endpoint: Endpoint,
    mut ctl: mpsc::UnboundedReceiver<Ctl>,
    done: watch::Sender<bool>,
) {
    let policy = inner.policy.clone();
    let mut quick: VecDeque<Instant> = VecDeque::new();
    let mut attempt: u32 = 0;
    let mut install_attempt: usize = 0;
    let mut installer_failures: usize = 0;
    'run: loop {
        let prepared = match &spec.package {
            None => None,
            Some(run) => {
                endpoint.set_down("The server is being installed.", Duration::from_secs(5));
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
                        endpoint.set_down("The server couldn't be installed yet.", delay);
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
                        endpoint.set_down("The server couldn't start.", Duration::from_secs(30));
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
        endpoint.set_down("The server is starting.", Duration::from_secs(1));
        inner.logs.push(&name, "Starting");
        let launched = match inner.launch_spec(&name, &spec, prepared.as_ref()).await {
            Ok(ls) => inner
                .launcher
                .launch(ls, &endpoint, inner.events(&name))
                .map_err(|e| spawn_error(&spec.command, &e)),
            Err(m) => Err(m),
        };
        let mut child = match launched {
            Ok(c) => c,
            Err(message) => {
                // Retrying won't help: missing program, no permission.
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
                endpoint.set_down("The server couldn't start.", Duration::from_secs(30));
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
        let outcome = loop {
            tokio::select! {
                exit = child.wait() => break Outcome::Exited(exit),
                _ = tokio::time::sleep_until(started + policy.running_after), if !running => {
                    running = true;
                    inner.set(&name, generation,ProcessState::Running { pid, since_ms: now_ms() });
                }
                c = ctl.recv() => {
                    let restart = matches!(c, Some(Ctl::Restart));
                    let exit = child.stop().await;
                    inner.logs.push(&name, format!("Stopped ({})", Exit::from(&exit).describe()));
                    break if restart { Outcome::Restart } else { Outcome::Stop };
                }
            }
        };
        pidfile::remove(&inner.dirs.run, &pid_key);
        let exit = match outcome {
            Outcome::Stop => break 'run,
            Outcome::Restart => {
                quick.clear();
                attempt = 0;
                continue 'run;
            }
            Outcome::Exited(e) => e,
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
        if exit.uptime >= policy.healthy_after {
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
            inner.set(
                &name,
                generation,
                ProcessState::Crashed {
                    last_exit: Some(last_exit),
                    message: GAVE_UP.into(),
                    gave_up: true,
                    retry_in_ms: None,
                },
            );
            endpoint.set_down("The server keeps stopping.", Duration::from_secs(30));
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
            },
        );
        endpoint.set_down(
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
    drop(endpoint);
    let _ = done.send(true);
}

#[cfg(test)]
pub(crate) mod tests;
