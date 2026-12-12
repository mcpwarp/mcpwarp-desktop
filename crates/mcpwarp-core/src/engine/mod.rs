//! The tunnel state machine. One task owns the ws-mixer client and its
//! event receiver, runs one mcpwarp registration session per server on it,
//! hands server-opened streams to the relay, and publishes snapshots.

mod frames;
mod state;
mod transport;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{Map, Value};
use stdio_bridge::McpVersion;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;
use ws_mixer::{AppMessage, ConnId, Connected, DisconnectReason, DrainNotice, DrainReason, Event};
use ws_mixer_mcpwarp::session::{
    Command, ErrorOrigin, ExposeState, OVERLOAD_PAUSE, REGISTER_RETRY_CAP, Session, SessionEvent,
    TAKEN_OVER_MESSAGE, TimerId, TimerKind, UNREGISTER_BUDGET,
};
use ws_mixer_mcpwarp::{
    AppErrorCode, InboundEnvelope, McpwarpErrorCode, RegisterErrorCode, decode_envelope,
    encode_unregister,
};

use frames::{FrameQueue, Reply, Sender};
pub use state::{
    EngineSnapshot, ServerState, ServerView, TAKEN_OVER, TunnelHint, TunnelState,
    classify_disconnect,
};
pub use transport::{
    AppSender, BoxFuture, Connector, EventSource, INTEGRATION, TunnelClient, WsMixerConnector,
};

use crate::config::{ConfigError, McpVersionSetting, ServerConfig, Transport};
use crate::logs::{LogBook, LogLine};
use crate::processes::{ProcessManager, ProcessState, Reach, RunSpec};
use crate::relay::{Off, Relay, RelayConfig, Route, RouteDown, RouteTable, route_host};

/// Why a process-backed server can't run when there is no manager.
const NO_PROCESSES: &str = "Local commands can't run here.";

/// The close reason the tunnel sees when the user stops all traffic. Starts
/// with a stable token, as WIRE.md §2.8 asks of application closes.
pub const STOPPED_REASON: &str = "CLIENT_STOPPED: traffic stopped by the user";

/// How long [`EngineHandle::shutdown`] gives the graceful close, after the
/// unregister wait (`UNREGISTER_BUDGET`, 2 s).
pub const SHUTDOWN_CLOSE_BUDGET: Duration = Duration::from_millis(2500);

/// The longest [`EngineHandle::shutdown`] takes: the unregister wait plus
/// the close. Callers that bound it should allow at least this.
pub const SHUTDOWN_BUDGET: Duration = UNREGISTER_BUDGET.saturating_add(SHUTDOWN_CLOSE_BUDGET);

/// What the status bar says after another copy of mcpwarp took the whole
/// connection over (`drain` with reason `replaced`).
pub const TAKEN_OVER_HINT: &str =
    "Another copy of mcpwarp on your account took over. Reconnect to bring your servers back here.";

/// The message of a server another connection took the name of.
const TAKEN_OVER_DETAIL: &str = "Another copy of mcpwarp on your account put a server with this name online, so it runs there now.";

#[derive(Debug, thiserror::Error)]
pub enum EngineError {
    #[error(transparent)]
    InvalidConfig(#[from] ConfigError),
    #[error("a server named {0:?} already exists")]
    Duplicate(String),
    #[error("no server named {0:?}")]
    NotFound(String),
    #[error("the engine has stopped")]
    Gone,
}

pub struct EngineOptions {
    pub connector: Arc<dyn Connector>,
    pub servers: Vec<ServerConfig>,
    pub relay: RelayConfig,
    pub logs: LogBook,
    /// Starts with all traffic stopped (see [`EngineHandle::set_traffic_stopped`]).
    pub traffic_stopped: bool,
    /// Starts signed in (see [`EngineHandle::sign_in`]): the enabled
    /// process-backed servers start at once. Otherwise none starts, and
    /// children of these servers that are already running are stopped.
    pub signed_in: bool,
    /// Runs process-backed servers. Outlives the engine: a new engine with
    /// the same servers, signed in, keeps the same children.
    pub processes: Option<ProcessManager>,
}

enum Cmd {
    Start(oneshot::Sender<()>),
    Stop(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
    SetTrafficStopped(bool, oneshot::Sender<()>),
    /// [`EngineHandle::sign_in`] (`true`) or [`EngineHandle::sign_out`].
    SetSignedIn(bool, oneshot::Sender<()>),
    Add(ServerConfig, oneshot::Sender<Result<(), EngineError>>),
    Remove(String, oneshot::Sender<Result<(), EngineError>>),
    SetEnabled(String, bool, oneshot::Sender<Result<(), EngineError>>),
    /// `None`: every rejected server.
    Retry(Option<String>, oneshot::Sender<Result<(), EngineError>>),
    /// Env var names, transport and/or MCP version setting; `None` keeps one.
    SetRun(
        String,
        Option<Vec<String>>,
        Option<Transport>,
        Option<McpVersionSetting>,
        oneshot::Sender<Result<bool, EngineError>>,
    ),
}

/// Cheap to clone. Dropping every handle stops the engine.
#[derive(Clone)]
pub struct EngineHandle {
    tx: mpsc::UnboundedSender<Cmd>,
    snapshot: watch::Receiver<EngineSnapshot>,
    logs: LogBook,
    routes: RouteTable,
}

impl EngineHandle {
    pub fn spawn(opts: EngineOptions) -> Self {
        let (tx, rx) = mpsc::unbounded_channel();
        let routes = RouteTable::default();
        let relay = Relay::new(routes.clone(), opts.logs.clone(), opts.relay);
        let mut servers = Vec::new();
        for cfg in opts.servers {
            if servers.iter().any(|s: &Entry| s.cfg.name == cfg.name) {
                tracing::warn!(name = cfg.name, "skipping duplicate server in config");
                continue;
            }
            let state = initial_state(&cfg);
            servers.push(Entry::new(cfg, state));
        }
        let tunnel = if opts.traffic_stopped {
            TunnelState::Stopped
        } else {
            TunnelState::Idle
        };
        let engine = Engine {
            connector: opts.connector,
            client: None,
            events: None,
            live: HashSet::new(),
            current: None,
            tunnel,
            traffic_stopped: opts.traffic_stopped,
            signed_in: opts.signed_in,
            rejected: false,
            servers,
            closing: Vec::new(),
            timers: Vec::new(),
            frames: FrameQueue::new(),
            release_out: None,
            release_retry: None,
            release_overloads: 0,
            next_svc: 0,
            relay,
            relays: JoinSet::new(),
            routes: routes.clone(),
            logs: opts.logs.clone(),
            shut_down: false,
            proc_states: opts.processes.as_ref().map(ProcessManager::subscribe),
            proc_versions: opts
                .processes
                .as_ref()
                .map(ProcessManager::subscribe_versions),
            proc_targets: opts
                .processes
                .as_ref()
                .map(ProcessManager::subscribe_targets),
            processes: opts.processes,
            snapshot: watch::Sender::new(EngineSnapshot {
                tunnel: TunnelState::Idle,
                servers: Vec::new(),
            }),
        };
        engine.publish();
        let snapshot = engine.snapshot.subscribe();
        tokio::spawn(engine.run(rx));
        Self {
            tx,
            snapshot,
            logs: opts.logs,
            routes,
        }
    }

    /// Starts the tunnel. A no-op if it is already running or traffic is
    /// stopped.
    pub async fn start(&self) -> Result<(), EngineError> {
        self.call(Cmd::Start).await
    }

    /// Closes the tunnel gracefully; servers stay configured.
    pub async fn stop(&self) -> Result<(), EngineError> {
        self.call(Cmd::Stop).await
    }

    /// For app exit: unregisters every registered server, waits for the
    /// tunnel to confirm (at most `UNREGISTER_BUDGET`), then closes the
    /// tunnel (at most [`SHUTDOWN_CLOSE_BUDGET`]); [`SHUTDOWN_BUDGET`] in
    /// all. Servers stay configured. Final: a later
    /// [`start`](Self::start) is ignored.
    pub async fn shutdown(&self) -> Result<(), EngineError> {
        self.call(Cmd::Shutdown).await
    }

    /// The kill switch. `true` closes the tunnel at once (no drain), aborts
    /// every request in flight and ignores [`start`](Self::start) until
    /// it is turned off. Servers stay configured and are not unregistered.
    /// `false` only lifts the block; the caller starts the tunnel again,
    /// which re-registers every enabled server like a fresh start.
    pub async fn set_traffic_stopped(&self, stopped: bool) -> Result<(), EngineError> {
        self.call(|tx| Cmd::SetTrafficStopped(stopped, tx)).await
    }

    /// Signs in, from signed out: process-backed servers run from here until
    /// [`sign_out`](Self::sign_out), but only while the tunnel hasn't
    /// refused the credentials ([`TunnelState::SignedOut`] stops them until
    /// the tunnel welcomes the app again or the next sign-in from signed
    /// out). Starts the enabled ones; the kill switch has no say. While
    /// already signed in it is a repeat and does nothing, so a late or
    /// repeated sign-in can't undo a refusal: new credentials after one
    /// are a `sign_out` then a `sign_in`. Ignored after
    /// [`shutdown`](Self::shutdown): the children belong to the next
    /// engine then.
    pub async fn sign_in(&self) -> Result<(), EngineError> {
        self.call(|tx| Cmd::SetSignedIn(true, tx)).await
    }

    /// Stops every child, as a pause does, without pausing its server;
    /// nothing starts until the next [`sign_in`](Self::sign_in). Ignored
    /// after [`shutdown`](Self::shutdown).
    pub async fn sign_out(&self) -> Result<(), EngineError> {
        self.call(|tx| Cmd::SetSignedIn(false, tx)).await
    }

    pub async fn add(&self, cfg: ServerConfig) -> Result<(), EngineError> {
        self.call(|tx| Cmd::Add(cfg, tx)).await?
    }

    pub async fn remove(&self, name: &str) -> Result<(), EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::Remove(name, tx)).await?
    }

    pub async fn set_enabled(&self, name: &str, enabled: bool) -> Result<(), EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::SetEnabled(name, enabled, tx)).await?
    }

    /// Registers a rejected (or taken over) server again, e.g. after the
    /// user fixed the cause on the dashboard. A no-op unless it is
    /// rejected; while disconnected it waits for the next welcome.
    pub async fn retry(&self, name: &str) -> Result<(), EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::Retry(Some(name), tx)).await?
    }

    /// [`retry`](Self::retry) for every rejected server, except ones taken
    /// over by another connection: only a per-server retry, resume or
    /// re-add takes those back. A no-op while disconnected.
    pub async fn retry_rejected(&self) -> Result<(), EngineError> {
        self.call(|tx| Cmd::Retry(None, tx)).await?
    }

    /// Replaces the env var names of a process-backed server. A changed
    /// set restarts its child (if enabled); returns whether it changed.
    pub async fn set_env_keys(&self, name: &str, keys: Vec<String>) -> Result<bool, EngineError> {
        self.set_run(name, Some(keys), None, None).await
    }

    /// Replaces how a process-backed server talks MCP (docs/PHASE3.md
    /// §10). A change restarts its child (if enabled); returns whether it
    /// changed.
    pub async fn set_transport(
        &self,
        name: &str,
        transport: Transport,
    ) -> Result<bool, EngineError> {
        self.set_run(name, None, Some(transport), None).await
    }

    /// Env var names, transport and who decides the MCP version of a stdio
    /// child, at once (`None` keeps one): a change restarts the child once.
    /// A server that failed on its old settings gets a fresh start.
    pub async fn set_run(
        &self,
        name: &str,
        keys: Option<Vec<String>>,
        transport: Option<Transport>,
        mcp_version: Option<McpVersionSetting>,
    ) -> Result<bool, EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::SetRun(name, keys, transport, mcp_version, tx))
            .await?
    }

    pub fn list(&self) -> Vec<ServerView> {
        self.snapshot.borrow().servers.clone()
    }

    pub fn tunnel_state(&self) -> TunnelState {
        self.snapshot.borrow().tunnel.clone()
    }

    pub fn snapshot(&self) -> EngineSnapshot {
        self.snapshot.borrow().clone()
    }

    /// Notified on every change of tunnel or server state.
    pub fn subscribe(&self) -> watch::Receiver<EngineSnapshot> {
        self.snapshot.clone()
    }

    pub fn logs(&self, name: &str) -> Vec<LogLine> {
        self.logs.lines(name)
    }

    pub fn log_book(&self) -> &LogBook {
        &self.logs
    }

    pub fn routes(&self) -> &RouteTable {
        &self.routes
    }

    async fn call<T>(
        &self,
        make: impl FnOnce(oneshot::Sender<T>) -> Cmd,
    ) -> Result<T, EngineError> {
        let (tx, rx) = oneshot::channel();
        self.tx.send(make(tx)).map_err(|_| EngineError::Gone)?;
        rx.await.map_err(|_| EngineError::Gone)
    }
}

fn initial_state(cfg: &ServerConfig) -> ServerState {
    if !cfg.enabled {
        return ServerState::DisabledLocal;
    }
    match cfg.target.validate() {
        Ok(()) => ServerState::Pending,
        Err(e) => ServerState::Failed {
            message: e.to_string(),
        },
    }
}

/// One registration session and the id its timers are keyed on.
struct Svc {
    id: u64,
    session: Session,
}

/// An input held back until its sender may put a frame on the wire.
enum Trigger {
    /// `on_welcome` on the queue's connection: the `register`.
    Welcome,
    /// A transient register retry firing.
    Retry(TimerId),
    /// An `enable` naming the session, from this connection.
    Enable(ConnId, Map<String, Value>),
    /// `close`: the `unregister`, if the edge may hold the name.
    Close,
    /// The engine's `unregister` for a name nothing here serves.
    Release(String),
}

/// A session in this state cannot send: not connected (`Connecting`, see
/// `Session::on_welcome`/`on_disconnected`) or ending.
fn idle(state: ExposeState) -> bool {
    matches!(
        state,
        ExposeState::Connecting | ExposeState::Closing | ExposeState::Closed
    )
}

struct Entry {
    cfg: ServerConfig,
    state: ServerState,
    /// Its registration on the current client, if it wants one.
    session: Option<Svc>,
    /// Another connection took this name (MCPWARP.md §3.3). Sticky: nothing
    /// registers it again until the user retries, resumes or re-adds it.
    taken_over: bool,
    /// How a process-backed server's child is reached: its bridge, or the
    /// web server it runs (down while that isn't listening).
    local: Option<Reach>,
}

impl Entry {
    fn new(cfg: ServerConfig, state: ServerState) -> Self {
        Self {
            cfg,
            state,
            session: None,
            taken_over: false,
            local: None,
        }
    }

    /// What the relay forwards to.
    fn local_target(&self) -> Option<Url> {
        match &self.local {
            Some(Reach::Up(u)) => Some(u.clone()),
            Some(Reach::Down { .. }) => None,
            None => self.cfg.target.http_url().cloned(),
        }
    }

    /// Why the relay answers 503 for now, if it does.
    fn local_down(&self) -> Option<RouteDown> {
        match &self.local {
            Some(Reach::Down {
                reason,
                retry_after,
            }) => Some(RouteDown {
                reason: reason.clone(),
                retry_after: retry_after.as_secs_f64().ceil().max(1.0) as u64,
            }),
            _ => None,
        }
    }

    /// Whether this server should be registered with the tunnel.
    fn wants_registration(&self) -> bool {
        self.cfg.enabled && !matches!(self.state, ServerState::Failed { .. })
    }

    /// Whether it should have a session on the current client.
    fn wants_session(&self) -> bool {
        self.wants_registration() && !self.taken_over
    }

    fn rejected(&self) -> bool {
        matches!(self.state, ServerState::Rejected { .. })
    }
}

/// How a client is closed.
#[derive(Copy, Clone)]
enum CloseKind {
    Graceful,
    /// The kill switch: no drain.
    Stopped,
    /// The connection was taken over: `error{NO_ERROR}` + 1000 at once.
    TakenOver,
}

struct Engine {
    connector: Arc<dyn Connector>,
    client: Option<Arc<dyn AppSender>>,
    events: Option<Box<dyn EventSource>>,
    /// Welcomed connections not yet reported as disconnected.
    live: HashSet<ConnId>,
    /// The most recently welcomed connection.
    current: Option<ConnId>,
    tunnel: TunnelState,
    /// The kill switch: while set, `Start` is ignored.
    traffic_stopped: bool,
    /// Signed in (`SetSignedIn`).
    signed_in: bool,
    /// The tunnel refused the credentials and has not welcomed us since.
    rejected: bool,
    servers: Vec<Entry>,
    /// Sessions of paused or removed servers, waiting for `unregistered`
    /// (or their budget) before they are dropped.
    closing: Vec<Svc>,
    /// Session timers: (session id, timer, when).
    timers: Vec<(u64, TimerId, Instant)>,
    /// The current connection's one frame in flight and who sends next.
    frames: FrameQueue<Trigger>,
    /// The name of the engine's own `unregister` on the wire.
    release_out: Option<String>,
    /// That `unregister`, dropped by `OVERLOADED`: re-sent at this time.
    release_retry: Option<(String, Instant)>,
    /// Consecutive `OVERLOADED` answers to it.
    release_overloads: u32,
    next_svc: u64,
    relay: Relay,
    /// One task per server-opened stream, so stopping traffic can abort
    /// requests in flight instead of letting them finish.
    relays: JoinSet<()>,
    routes: RouteTable,
    logs: LogBook,
    /// Set by `Shutdown`; `Start` is ignored from then on.
    shut_down: bool,
    processes: Option<ProcessManager>,
    proc_states: Option<watch::Receiver<BTreeMap<String, ProcessState>>>,
    proc_versions: Option<watch::Receiver<BTreeMap<String, McpVersion>>>,
    /// Where each child is reached now; routes follow it.
    proc_targets: Option<watch::Receiver<BTreeMap<String, Reach>>>,
    snapshot: watch::Sender<EngineSnapshot>,
}

async fn proc_changed<T>(rx: &mut Option<watch::Receiver<T>>) -> bool {
    match rx {
        Some(r) => r.changed().await.is_ok(),
        None => std::future::pending().await,
    }
}

async fn next_event(events: &mut Option<Box<dyn EventSource>>) -> Option<Event> {
    match events {
        Some(e) => e.recv().await,
        None => std::future::pending().await,
    }
}

/// Closes `client`, refusing streams that arrive meanwhile.
async fn close_gracefully(
    client: Arc<dyn AppSender>,
    events: Option<Box<dyn EventSource>>,
    kind: CloseKind,
) {
    let close = match kind {
        CloseKind::Graceful => client.close(),
        CloseKind::Stopped => client.close_now(STOPPED_REASON),
        CloseKind::TakenOver => client.close_immediate(TAKEN_OVER_MESSAGE),
    };
    tokio::pin!(close);
    if let Some(mut events) = events {
        loop {
            tokio::select! {
                () = &mut close => return,
                ev = events.recv() => match ev {
                    Some(Event::Stream(s)) => s.refuse(),
                    Some(_) => {}
                    None => break,
                },
            }
        }
    }
    close.await;
}

async fn wake_at(until: Option<Instant>) {
    match until {
        Some(t) => tokio::time::sleep_until(t).await,
        None => std::future::pending().await,
    }
}

impl Engine {
    async fn run(mut self, mut rx: mpsc::UnboundedReceiver<Cmd>) {
        if self.processes_on() {
            self.ensure_processes().await;
        } else {
            self.stop_processes();
        }
        self.publish();
        loop {
            let next_timer = self.next_timer();
            tokio::select! {
                alive = proc_changed(&mut self.proc_states) => if !alive { self.proc_states = None },
                alive = proc_changed(&mut self.proc_versions) => if !alive { self.proc_versions = None },
                alive = proc_changed(&mut self.proc_targets) => {
                    if alive {
                        self.follow_targets();
                    } else {
                        self.proc_targets = None;
                    }
                    continue;
                }
                cmd = rx.recv() => match cmd {
                    Some(cmd) => self.on_cmd(cmd).await,
                    None => break,
                },
                ev = next_event(&mut self.events) => match ev {
                    Some(ev) => self.on_event(ev).await,
                    None => self.on_client_finished(),
                },
                _ = wake_at(next_timer) => self.fire_timers().await,
                Some(r) = self.relays.join_next(), if !self.relays.is_empty() => {
                    if let Err(e) = r
                        && e.is_panic()
                    {
                        tracing::error!(error = %e, "relay task panicked");
                    }
                    continue;
                }
            }
            self.publish();
        }
        self.shutdown_client();
        // Requests in flight finish on their own, as they did before the
        // engine went away.
        self.relays.detach_all();
    }

    /// The tunnel state while no client runs.
    fn resting(&self) -> TunnelState {
        if self.traffic_stopped {
            TunnelState::Stopped
        } else {
            TunnelState::Idle
        }
    }

    fn connected(&self) -> bool {
        self.current.is_some()
    }

    /// Whether process-backed servers may run now.
    fn processes_on(&self) -> bool {
        self.signed_in && !self.rejected
    }

    fn find(&self, name: &str) -> Option<usize> {
        self.servers.iter().position(|s| s.cfg.name == name)
    }

    /// Every reply goes out after [`publish`](Self::publish), so a caller
    /// that reads the snapshot right after sees its own change.
    async fn on_cmd(&mut self, cmd: Cmd) {
        match cmd {
            Cmd::Start(reply) => {
                if self.shut_down {
                    tracing::debug!("ignoring start after shutdown");
                } else if self.traffic_stopped {
                    tracing::debug!("ignoring start while traffic is stopped");
                } else if self.client.is_none() {
                    match self.connector.connect() {
                        Ok((client, events)) => {
                            self.client = Some(client);
                            self.events = Some(events);
                            self.relay.set_taken_over(false);
                            self.tunnel = TunnelState::Dialing;
                        }
                        Err(e) => {
                            tracing::error!(error = %e, "could not start the tunnel");
                            self.tunnel = TunnelState::Closed {
                                fatal: true,
                                hint: Some(TunnelHint::Error { message: e }),
                            };
                        }
                    }
                }
                self.publish();
                let _ = reply.send(());
            }
            Cmd::Stop(reply) => {
                self.shutdown_client();
                self.tunnel = self.resting();
                self.publish();
                let _ = reply.send(());
            }
            Cmd::SetTrafficStopped(stopped, reply) => {
                if stopped && !self.traffic_stopped {
                    tracing::info!("stopping all traffic");
                    self.traffic_stopped = true;
                    self.relays.abort_all();
                    self.release_client(CloseKind::Stopped);
                } else if !stopped && self.traffic_stopped {
                    tracing::info!("traffic allowed again");
                    self.traffic_stopped = false;
                }
                if self.client.is_none() {
                    self.tunnel = self.resting();
                }
                self.publish();
                let _ = reply.send(());
            }
            Cmd::SetSignedIn(signed_in, reply) => {
                if self.shut_down {
                    tracing::debug!("ignoring a sign-in change after shutdown");
                } else if signed_in == self.signed_in {
                    // A repeat: a refusal since stays.
                    tracing::debug!(signed_in, "sign-in unchanged");
                } else {
                    let was = self.processes_on();
                    self.signed_in = signed_in;
                    if signed_in {
                        self.rejected = false;
                    }
                    self.follow_processes(was).await;
                }
                self.publish();
                let _ = reply.send(());
            }
            Cmd::Shutdown(reply) => {
                self.shut_down = true;
                if self.client.is_some() {
                    if self.connected() {
                        self.unregister_all().await;
                    }
                    let client = self.client.take();
                    let events = self.events.take();
                    self.forget_client();
                    if let Some(client) = client {
                        let close = close_gracefully(client, events, CloseKind::Graceful);
                        // Past the budget the close is dropped, and with it
                        // the event receiver, which closes the client.
                        if tokio::time::timeout(SHUTDOWN_CLOSE_BUDGET, close)
                            .await
                            .is_err()
                        {
                            tracing::warn!("tunnel did not close gracefully in time");
                        }
                    }
                }
                self.tunnel = self.resting();
                self.publish();
                let _ = reply.send(());
            }
            Cmd::Add(cfg, reply) => {
                let r = self.add(cfg).await;
                self.publish();
                let _ = reply.send(r);
            }
            Cmd::Remove(name, reply) => {
                let r = self.remove(&name).await;
                self.publish();
                let _ = reply.send(r);
            }
            Cmd::SetEnabled(name, enabled, reply) => {
                let r = self.set_enabled(&name, enabled).await;
                self.publish();
                let _ = reply.send(r);
            }
            Cmd::Retry(name, reply) => {
                let r = self.retry(name.as_deref()).await;
                self.publish();
                let _ = reply.send(r);
            }
            Cmd::SetRun(name, keys, transport, mcp_version, reply) => {
                let r = self.set_run(&name, keys, transport, mcp_version).await;
                self.publish();
                let _ = reply.send(r);
            }
        }
    }

    /// Points each running server's route where its child is reached now,
    /// or marks it down.
    fn follow_targets(&mut self) {
        let Some(rx) = self.proc_targets.as_mut() else {
            return;
        };
        let targets = rx.borrow_and_update().clone();
        for entry in &mut self.servers {
            if !entry.cfg.enabled || !entry.cfg.target.is_process() {
                continue;
            }
            // Gone from the map (a manager shutdown): nothing to forward to.
            let reach = targets
                .get(&entry.cfg.name)
                .cloned()
                .unwrap_or(Reach::Down {
                    reason: "The server isn't running.".into(),
                    retry_after: Duration::from_secs(5),
                });
            if entry.local.as_ref() != Some(&reach) {
                entry.local = Some(reach);
                let (target, down) = (entry.local_target(), entry.local_down());
                self.routes.update_server(&entry.cfg.name, |r| {
                    r.target = target.clone();
                    r.down = down.clone();
                });
            }
        }
    }

    /// Starts (or keeps) the child of an enabled process-backed server and
    /// points its route at the bridge. Nothing starts while signed out.
    async fn ensure_process(&mut self, idx: usize) {
        if !self.processes_on() {
            return;
        }
        let entry = &mut self.servers[idx];
        if !entry.cfg.enabled || matches!(entry.state, ServerState::Failed { .. }) {
            return;
        }
        let Some(spec) = RunSpec::from_target(&entry.cfg.target) else {
            return;
        };
        let Some(pm) = self.processes.clone() else {
            entry.state = ServerState::Failed {
                message: NO_PROCESSES.into(),
            };
            return;
        };
        let name = entry.cfg.name.clone();
        match pm.ensure(&name, spec).await {
            Ok(url) => {
                let entry = &mut self.servers[idx];
                entry.local = Some(pm.reach(&name).unwrap_or(Reach::Up(url)));
                let (target, down) = (entry.local_target(), entry.local_down());
                self.routes.update_server(&name, |r| {
                    r.target = target.clone();
                    r.down = down.clone();
                });
            }
            Err(e) => {
                tracing::error!(error = %e, name, "could not start the server's process");
                let entry = &mut self.servers[idx];
                entry.local = None;
                entry.state = ServerState::Failed {
                    message: e.to_string(),
                };
            }
        }
    }

    fn stop_process(&mut self, idx: usize) {
        let entry = &mut self.servers[idx];
        entry.local = None;
        if entry.cfg.target.is_process()
            && let Some(pm) = &self.processes
        {
            tokio::spawn(pm.stop(&entry.cfg.name));
        }
    }

    async fn ensure_processes(&mut self) {
        for idx in 0..self.servers.len() {
            self.ensure_process(idx).await;
        }
    }

    /// Stops every child, as a pause does, but leaves the servers enabled.
    fn stop_processes(&mut self) {
        for idx in 0..self.servers.len() {
            let name = &self.servers[idx].cfg.name;
            if self
                .processes
                .as_ref()
                .is_some_and(|pm| pm.reach(name).is_some())
            {
                self.logs.push(name, "Signed out");
            }
            self.stop_process(idx);
        }
    }

    /// Starts or stops the children once [`processes_on`](Self::processes_on)
    /// may have changed from `was`.
    async fn follow_processes(&mut self, was: bool) {
        match (was, self.processes_on()) {
            (false, true) => self.ensure_processes().await,
            (true, false) => self.stop_processes(),
            _ => {}
        }
    }

    async fn set_run(
        &mut self,
        name: &str,
        keys: Option<Vec<String>>,
        transport: Option<Transport>,
        mcp_version: Option<McpVersionSetting>,
    ) -> Result<bool, EngineError> {
        let idx = self
            .find(name)
            .ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        if !self.servers[idx].cfg.target.is_process() {
            return Ok(false);
        }
        if let Some(bad) = keys
            .iter()
            .flatten()
            .find(|k| !crate::config::valid_env_name(k))
        {
            return Err(ConfigError::InvalidEnvName(bad.clone()).into());
        }
        if let Some(t) = &transport {
            t.validate()?;
        }
        let target = &mut self.servers[idx].cfg.target;
        let mut changed = false;
        if let (Some(keys), Some(current)) = (keys, target.env_keys_mut())
            && *current != keys
        {
            *current = keys;
            changed = true;
        }
        if let (Some(t), Some(current)) = (transport, target.transport_mut())
            && *current != t
        {
            *current = t;
            changed = true;
        }
        if let (Some(v), Some(current)) = (mcp_version, target.mcp_version_mut())
            && *current != v
        {
            *current = v;
            changed = true;
        }
        if !changed {
            return Ok(false);
        }
        // Settings that failed (a bad transport from disk) get a fresh start.
        let entry = &mut self.servers[idx];
        let was_failed = matches!(entry.state, ServerState::Failed { .. });
        if was_failed {
            entry.state = initial_state(&entry.cfg);
        }
        // A different spec: `ensure` replaces the child, once.
        self.ensure_process(idx).await;
        if was_failed {
            self.start_session(idx).await;
        }
        Ok(true)
    }

    async fn retry(&mut self, name: Option<&str>) -> Result<(), EngineError> {
        if let Some(name) = name
            && self.find(name).is_none()
        {
            return Err(EngineError::NotFound(name.to_owned()));
        }
        for idx in 0..self.servers.len() {
            let s = &mut self.servers[idx];
            if !s.wants_registration() || !s.rejected() {
                continue;
            }
            match name {
                // Only the user's own Try again takes a name back from
                // another connection (MCPWARP.md §3.3: no ping-pong). While
                // disconnected, the next welcome registers it.
                Some(n) if s.cfg.name == n => {
                    s.taken_over = false;
                    self.logs.push(&s.cfg.name, "Trying again");
                    if self.current.is_some() {
                        self.start_session(idx).await;
                    } else {
                        s.state = ServerState::Pending;
                    }
                }
                None if !s.taken_over && self.current.is_some() => {
                    self.logs.push(&s.cfg.name, "Trying again");
                    self.start_session(idx).await;
                }
                _ => {}
            }
        }
        Ok(())
    }

    async fn add(&mut self, cfg: ServerConfig) -> Result<(), EngineError> {
        cfg.validate()?;
        if self.find(&cfg.name).is_some() {
            return Err(EngineError::Duplicate(cfg.name));
        }
        let state = initial_state(&cfg);
        let entry = Entry::new(cfg, state);
        self.logs.push(&entry.cfg.name, "Added");
        self.servers.push(entry);
        let idx = self.servers.len() - 1;
        self.ensure_process(idx).await;
        self.start_session(idx).await;
        Ok(())
    }

    async fn remove(&mut self, name: &str) -> Result<(), EngineError> {
        let idx = self
            .find(name)
            .ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        self.stop_process(idx);
        let mut entry = self.servers.remove(idx);
        self.routes.remove_server(name);
        self.relay.forget(name);
        self.logs.clear(name);
        if let Some(svc) = entry.session.take() {
            self.close_session(svc).await;
        }
        Ok(())
    }

    async fn set_enabled(&mut self, name: &str, enabled: bool) -> Result<(), EngineError> {
        let idx = self
            .find(name)
            .ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        let entry = &mut self.servers[idx];
        if entry.cfg.enabled == enabled {
            return Ok(());
        }
        entry.cfg.enabled = enabled;
        entry.taken_over = false;
        if enabled {
            entry.state = initial_state(&entry.cfg);
            self.logs.push(name, "Resumed");
            self.ensure_process(idx).await;
            self.start_session(idx).await;
        } else {
            entry.state = ServerState::DisabledLocal;
            let session = entry.session.take();
            self.routes
                .update_server(name, |r| r.off = Some(Off::Paused));
            self.logs.push(name, "Paused");
            self.stop_process(idx);
            if let Some(svc) = session {
                self.close_session(svc).await;
            }
        }
        Ok(())
    }

    // --- sessions ------------------------------------------------------------

    /// Gives server `idx` a fresh session and, while connected, registers it
    /// on the current connection once the frame ahead of it is answered. A
    /// no-op unless it wants one.
    async fn start_session(&mut self, idx: usize) {
        let Some(id) = self.new_session(idx) else {
            return;
        };
        if self.current.is_some() {
            self.frames.push(Sender::Session(id), Trigger::Welcome);
            self.pump().await;
        }
    }

    /// A fresh session for server `idx`, not yet welcomed; `None` unless it
    /// wants one.
    fn new_session(&mut self, idx: usize) -> Option<u64> {
        let entry = &mut self.servers[idx];
        // A target this app can't run has no kind; it is `Failed` anyway.
        let kind = entry.cfg.target.kind()?;
        if !entry.wants_session() {
            return None;
        }
        let id = self.next_svc;
        self.next_svc += 1;
        let old = entry.session.replace(Svc {
            id,
            session: Session::new(entry.cfg.name.clone(), kind),
        });
        if !matches!(entry.state, ServerState::DisabledRemote { .. }) {
            entry.state = ServerState::Pending;
        }
        if let Some(old) = old {
            self.discard(old.id);
        }
        Some(id)
    }

    /// Starts `svc`'s close (`unregister` if it registered on the live
    /// connection, in its turn) and keeps it until it is done.
    async fn close_session(&mut self, svc: Svc) {
        let id = svc.id;
        let state = svc.session.state();
        self.closing.push(svc);
        // Its register triggers would only hold the name again. One still
        // waiting for its welcome never registered on this connection, so
        // it has nothing to unregister here.
        let unwelcomed = self
            .frames
            .remove(id)
            .iter()
            .any(|t| matches!(t, Trigger::Welcome));
        if unwelcomed || idle(state) {
            if let Some(s) = self.session_mut(id) {
                if unwelcomed {
                    s.abort();
                } else {
                    s.close();
                }
            }
            self.drive(id).await;
        } else {
            self.frames.push(Sender::Session(id), Trigger::Close);
        }
        self.pump().await;
    }

    /// Ids of every session, live ones in config order, then closing ones.
    fn session_ids(&self) -> Vec<u64> {
        self.servers
            .iter()
            .filter_map(|e| e.session.as_ref())
            .chain(&self.closing)
            .map(|s| s.id)
            .collect()
    }

    fn session_mut(&mut self, id: u64) -> Option<&mut Session> {
        self.servers
            .iter_mut()
            .filter_map(|e| e.session.as_mut())
            .chain(self.closing.iter_mut())
            .find(|s| s.id == id)
            .map(|s| &mut s.session)
    }

    /// The server whose live session is `id`.
    fn owner(&self, id: u64) -> Option<usize> {
        self.servers
            .iter()
            .position(|e| e.session.as_ref().is_some_and(|s| s.id == id))
    }

    /// Feeds `input` to every session, then runs what each one queued.
    async fn each_session(&mut self, input: impl Fn(&mut Session)) {
        for id in self.session_ids() {
            if let Some(s) = self.session_mut(id) {
                input(s);
            }
            self.drive(id).await;
        }
    }

    /// Runs session `id`'s commands until it has none left.
    async fn drive(&mut self, id: u64) {
        while let Some(cmd) = self.session_mut(id).and_then(Session::poll_command) {
            match cmd {
                Command::SendApp { body, op } => {
                    let sent = match &self.client {
                        Some(c) => c.send_app(body).await,
                        None => Err(ws_mixer::SendAppError::Closed),
                    };
                    match sent {
                        Ok(()) => {
                            if !self.frames.sent(Sender::Session(id)) {
                                tracing::warn!(?op, "sent a frame while another was outstanding");
                            }
                        }
                        Err(e) => {
                            tracing::debug!(error = %e, ?op, "could not send app message");
                            if let Some(s) = self.session_mut(id) {
                                s.on_send_failed(op);
                            }
                        }
                    }
                }
                Command::StartTimer { id: timer, delay } => {
                    self.timers.retain(|(s, t, _)| !(*s == id && *t == timer));
                    self.timers.push((id, timer, Instant::now() + delay));
                }
                Command::CancelTimer(timer) => {
                    self.timers.retain(|(s, t, _)| !(*s == id && *t == timer));
                }
                Command::Emit(ev) => self.on_session_event(id, ev),
                Command::Fatal(e) => match (self.owner(id), e.code) {
                    (Some(idx), McpwarpErrorCode::Register(code)) => {
                        self.reject(idx, code, e.message);
                    }
                    // `UNSUPPORTED_VERSION` closes the tunnel in `on_app`.
                    _ => self.drop_session(id),
                },
                Command::CloseImmediate { .. } => match self.owner(id) {
                    Some(idx) => self.taken_over(idx),
                    None => self.drop_session(id),
                },
                Command::CloseGraceful => self.drop_session(id),
                other => tracing::debug!(?other, "ignoring unknown session command"),
            }
        }
        // The slot is kept for an OVERLOADED re-send only while that re-send
        // is still scheduled: settled, cancelled or ended, it frees it.
        if self.frames.reserved() == Some(Sender::Session(id))
            && !self
                .timers
                .iter()
                .any(|(s, t, _)| *s == id && t.kind() == TimerKind::Overload)
        {
            self.frames.unreserve();
        }
    }

    fn on_session_event(&mut self, id: u64, ev: SessionEvent) {
        let Some(idx) = self.owner(id) else {
            return;
        };
        let name = self.servers[idx].cfg.name.clone();
        match ev {
            SessionEvent::State(ExposeState::Connecting | ExposeState::Registering) => {
                let entry = &mut self.servers[idx];
                if matches!(entry.state, ServerState::Active { .. }) {
                    entry.state = ServerState::Pending;
                }
            }
            SessionEvent::Registered(reg) => {
                let entry = &mut self.servers[idx];
                entry.state = ServerState::Active {
                    id: reg.server_id,
                    url: reg.url.clone(),
                };
                match route_host(&reg.url) {
                    Some(host) => {
                        self.routes.set_server(
                            host,
                            Route {
                                name: name.clone(),
                                target: entry.local_target(),
                                off: None,
                                down: entry.local_down(),
                                taken_over: false,
                            },
                        );
                        self.logs.push(&name, format!("Online at {}", reg.url));
                    }
                    None => {
                        self.routes.remove_server(&name);
                        tracing::warn!(name, url = reg.url, "registered without a usable url");
                        self.logs.push(
                            &name,
                            "Registered, but the tunnel sent no usable public URL",
                        );
                    }
                }
            }
            SessionEvent::Disabled { reason, .. } => {
                // "disabled" is the spec's default: no reason given.
                let reason = if reason == "disabled" {
                    String::new()
                } else {
                    reason
                };
                self.servers[idx].state = ServerState::DisabledRemote { reason };
                self.routes
                    .update_server(&name, |r| r.off = Some(Off::Dashboard));
                self.logs.push(&name, "Disabled on the dashboard");
            }
            SessionEvent::Enabled { .. } => {
                self.servers[idx].state = ServerState::Pending;
                self.logs.push(&name, "Enabled on the dashboard");
            }
            SessionEvent::Retry { info, .. } => {
                self.servers[idx].state = ServerState::Pending;
                let why = info
                    .reason
                    .strip_prefix("register failed: ")
                    .unwrap_or(&info.reason);
                tracing::warn!(name, why, delay = ?info.delay, "registration failed for now; retrying");
                self.logs.push(
                    &name,
                    format!(
                        "Could not go online ({why}); retrying in {} s",
                        info.delay.as_secs_f64().ceil() as u64
                    ),
                );
            }
            SessionEvent::Error { error, origin } => match (origin, error.code) {
                // Refused after an earlier registration: nothing retries it.
                (ErrorOrigin::RegisterRefusal, McpwarpErrorCode::Register(code)) => {
                    self.reject(idx, code, error.message);
                }
                (_, code) => {
                    tracing::debug!(name, %code, message = error.message, "session error");
                }
            },
            SessionEvent::Conflict(c) => {
                tracing::warn!(name, reason = c.reason, "taken over by another connection");
            }
            other => tracing::debug!(name, ?other, "session event"),
        }
    }

    /// The tunnel refused server `idx`: its session ends, its route goes.
    fn reject(&mut self, idx: usize, code: RegisterErrorCode, message: String) {
        let line = if message.is_empty() {
            format!("Rejected: {code}")
        } else {
            format!("Rejected: {message}")
        };
        self.end_registration(idx, code, message, line);
        self.routes.remove_server(&self.servers[idx].cfg.name);
    }

    /// Another connection took server `idx`'s name; the others stay up. Its
    /// route stays, marked, so its streams are reset rather than answered.
    fn taken_over(&mut self, idx: usize) {
        self.end_registration(
            idx,
            RegisterErrorCode::Other(TAKEN_OVER.into()),
            TAKEN_OVER_DETAIL.into(),
            format!("Taken over: {TAKEN_OVER_DETAIL}"),
        );
        self.servers[idx].taken_over = true;
        self.routes
            .update_server(&self.servers[idx].cfg.name, |r| r.taken_over = true);
    }

    fn end_registration(
        &mut self,
        idx: usize,
        code: RegisterErrorCode,
        message: String,
        line: String,
    ) {
        let entry = &mut self.servers[idx];
        let gone = entry.session.take();
        let name = entry.cfg.name.clone();
        entry.state = ServerState::Rejected { code, message };
        self.logs.push(&name, line);
        if let Some(svc) = gone {
            self.discard(svc.id);
        }
    }

    fn drop_session(&mut self, id: u64) {
        self.closing.retain(|s| s.id != id);
        if let Some(idx) = self.owner(id) {
            self.servers[idx].session = None;
        }
        self.discard(id);
    }

    /// Forgets a dropped session's timers and its place in line.
    fn discard(&mut self, id: u64) {
        self.timers.retain(|(s, ..)| *s != id);
        self.frames.forget(id);
    }

    /// Runs held triggers while the slot is free, in line order.
    async fn pump(&mut self) {
        while let Some((sender, trigger)) = self.frames.next() {
            let Sender::Session(id) = sender else {
                if let Trigger::Release(name) = trigger {
                    self.release(&name).await;
                }
                continue;
            };
            let conn = self.frames.conn();
            let Some(s) = self.session_mut(id) else {
                continue;
            };
            match (trigger, conn) {
                (Trigger::Welcome, Some(conn)) => s.on_welcome(conn),
                (Trigger::Retry(timer), Some(_)) => s.on_timer(timer),
                (Trigger::Enable(on, body), Some(_)) => s.on_app(on, &body),
                // With no connection it ends without a frame, but it ends.
                (Trigger::Close, _) => s.close(),
                _ => {}
            }
            self.drive(id).await;
        }
    }

    /// Unregisters a name nothing here serves; its reply is the engine's.
    async fn release(&mut self, name: &str) {
        let Some(client) = &self.client else {
            return;
        };
        tracing::debug!(name, "releasing a stale registration");
        match client.send_app(encode_unregister(name)).await {
            Ok(()) => {
                if !self.frames.sent(Sender::Engine) {
                    tracing::warn!(name, "sent a frame while another was outstanding");
                }
                self.release_out = Some(name.to_owned());
            }
            Err(e) => {
                tracing::debug!(error = %e, name, "could not release a stale registration");
                // A re-send that failed leaves nothing to keep the slot for.
                if self.frames.reserved() == Some(Sender::Engine) {
                    self.frames.unreserve();
                }
            }
        }
    }

    /// The engine's `unregister` was answered. `OVERLOADED` dropped it: it
    /// is re-sent after `min(1000 × 2^(n−1), 30000)` ms, ahead of the line,
    /// the slot reserved meanwhile (MCPWARP.md §2.6 `OVERLOADED` re-send).
    fn release_answered(&mut self, overloaded: bool) {
        let Some(name) = self.release_out.take() else {
            return;
        };
        if !overloaded {
            self.release_overloads = 0;
            tracing::debug!(name, "stale registration released");
            return;
        }
        self.release_overloads = self.release_overloads.saturating_add(1);
        let delay = OVERLOAD_PAUSE
            .saturating_mul(
                1u32.checked_shl(self.release_overloads - 1)
                    .unwrap_or(u32::MAX),
            )
            .min(REGISTER_RETRY_CAP);
        tracing::debug!(
            name,
            ?delay,
            "stale registration release overloaded; re-sending"
        );
        self.release_retry = Some((name, Instant::now() + delay));
    }

    /// Moves the line to `conn` (§2.6 counts per connection, so the engine's
    /// own `OVERLOADED` state goes with it); returns what was waiting.
    fn reset_frames(&mut self, conn: Option<ConnId>) -> Vec<(Sender, Trigger)> {
        self.release_out = None;
        self.release_retry = None;
        self.release_overloads = 0;
        self.frames.reset(conn)
    }

    fn next_timer(&self) -> Option<Instant> {
        self.timers
            .iter()
            .map(|(.., at)| *at)
            .chain(self.release_retry.as_ref().map(|(_, at)| *at))
            .min()
    }

    async fn fire_timers(&mut self) {
        let now = Instant::now();
        let mut due: Vec<_> = self
            .timers
            .iter()
            .filter(|(.., at)| *at <= now)
            .copied()
            .collect();
        due.sort_by_key(|(.., at)| *at);
        self.timers.retain(|(.., at)| *at > now);
        if self
            .release_retry
            .as_ref()
            .is_some_and(|(_, at)| *at <= now)
            && let Some((name, _)) = self.release_retry.take()
        {
            if self.frames.reserved() == Some(Sender::Engine) {
                self.release(&name).await;
            } else {
                tracing::debug!(name, "dropping a release re-send for a dropped line");
            }
        }
        for (id, timer, _) in due {
            let Some(state) = self.session_mut(id).map(|s| s.state()) else {
                continue;
            };
            // A register retry sends: it waits for its turn.
            if timer.kind() == TimerKind::RegisterRetry && !idle(state) {
                self.frames.push(Sender::Session(id), Trigger::Retry(timer));
                continue;
            }
            // An OVERLOADED re-send goes only into the slot kept for it. Once
            // the line was dropped (a replacement's welcome, the connection's
            // end) the session is re-registered by its welcome instead.
            if timer.kind() == TimerKind::Overload
                && self.frames.reserved() != Some(Sender::Session(id))
            {
                tracing::debug!(
                    svc = id,
                    "dropping an OVERLOADED re-send for a dropped line"
                );
                continue;
            }
            if let Some(s) = self.session_mut(id) {
                s.on_timer(timer);
            }
            self.drive(id).await;
        }
        self.pump().await;
    }

    /// For shutdown: closes every live session, then reads events until
    /// the tunnel has confirmed every `unregister` or the budget is spent.
    /// The `unregister`s go out one at a time, each after the previous one
    /// is answered; those still waiting when the budget ends are not sent
    /// (closing the client releases every name anyway).
    async fn unregister_all(&mut self) {
        for idx in 0..self.servers.len() {
            if let Some(svc) = self.servers[idx].session.take() {
                self.close_session(svc).await;
            }
        }
        let deadline = Instant::now() + UNREGISTER_BUDGET;
        while !self.closing.is_empty() {
            let next_timer = self.next_timer();
            tokio::select! {
                ev = next_event(&mut self.events) => match ev {
                    Some(Event::App(m)) => self.on_app(m).await,
                    Some(Event::Stream(s)) => s.refuse(),
                    Some(Event::Disconnected(r)) => {
                        self.on_disconnected(r).await;
                        if self.live.is_empty() {
                            break;
                        }
                    }
                    None => break,
                    Some(_) => {}
                },
                _ = wake_at(next_timer) => self.fire_timers().await,
                _ = tokio::time::sleep_until(deadline) => break,
            }
        }
    }

    // --- transport events ----------------------------------------------------

    async fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Connected(c) => self.on_connected(c).await,
            Event::Disconnected(r) => self.on_disconnected(r).await,
            Event::App(msg) => self.on_app(msg).await,
            Event::Stream(stream) => {
                self.relays.spawn(self.relay.serve(stream));
            }
            Event::Drain(d) => self.on_drain(d).await,
            Event::Redial(r) => {
                tracing::info!(conn = ?r.conn_id, attempt = r.attempt, delay = ?r.delay, cause = %r.cause, "tunnel redial scheduled");
            }
            other => tracing::debug!(?other, "ignoring unknown tunnel event"),
        }
    }

    async fn on_connected(&mut self, c: Connected) {
        tracing::info!(conn = %c.conn_id, session = c.session, reconnect = c.reconnect, "tunnel connected");
        self.live.insert(c.conn_id);
        self.current = Some(c.conn_id);
        self.tunnel = TunnelState::Connected;
        // Welcomed: the credentials are good again.
        if self.rejected {
            let was = self.processes_on();
            self.rejected = false;
            self.follow_processes(was).await;
        }
        for idx in 0..self.servers.len() {
            if self.servers[idx].session.is_none() {
                self.new_session(idx);
            }
        }
        let conn = c.conn_id;
        // Frames go out on the new connection from now on; whatever the
        // previous one had in flight is its own. A close still waiting
        // there has nothing to unregister here, and the old connection's
        // end releases its names.
        for (sender, trigger) in self.reset_frames(Some(conn)) {
            if let (Sender::Session(id), Trigger::Close) = (sender, trigger) {
                if let Some(s) = self.session_mut(id) {
                    s.abort();
                }
                self.drive(id).await;
            }
        }
        for id in self.session_ids() {
            let ending = self
                .session_mut(id)
                .is_some_and(|s| matches!(s.state(), ExposeState::Closing | ExposeState::Closed));
            if ending {
                // Sends nothing; it only learns which connection is live.
                if let Some(s) = self.session_mut(id) {
                    s.on_welcome(conn);
                }
                self.drive(id).await;
            } else {
                self.frames.push(Sender::Session(id), Trigger::Welcome);
            }
        }
        self.pump().await;
    }

    async fn on_disconnected(&mut self, r: DisconnectReason) {
        let Some(conn) = r.conn_id else {
            self.follow_disconnect(&r);
            return;
        };
        self.live.remove(&conn);
        // Its end answers whatever it had in flight.
        let dropped = if self.frames.conn() == Some(conn) {
            self.reset_frames(None)
        } else {
            Vec::new()
        };
        self.each_session(|s| {
            s.on_disconnected(conn);
        })
        .await;
        self.follow_disconnect(&r);
        if self.frames.conn().is_none() {
            self.reset_frames(self.current);
        }
        // Closes that waited for their turn end now, with nothing to send.
        for (sender, trigger) in dropped {
            if let (Sender::Session(id), Trigger::Close) = (sender, trigger) {
                if let Some(s) = self.session_mut(id) {
                    s.close();
                }
                self.drive(id).await;
            }
        }
        self.pump().await;
    }

    /// The tunnel state after a connection ended or a dial failed.
    fn follow_disconnect(&mut self, r: &DisconnectReason) {
        // A replacement may have been welcomed before this one ended.
        let superseded =
            !r.fatal && !self.live.is_empty() && (r.conn_id.is_none() || r.conn_id != self.current);
        if superseded {
            tracing::debug!(conn = ?r.conn_id, reason = %r, "previous tunnel connection ended");
            return;
        }
        if r.conn_id.is_some() && r.conn_id == self.current {
            // An older connection may still be draining: keep using it.
            self.current = if r.fatal {
                None
            } else {
                self.live.iter().max().copied()
            };
            if self.current.is_some() {
                tracing::info!(conn = ?r.conn_id, fallback = ?self.current, reason = %r, "tunnel connection ended; an older one is still up");
                return;
            }
        }
        tracing::info!(conn = ?r.conn_id, fatal = r.fatal, retry_in = ?r.retry_in, reason = %r, "tunnel disconnected");
        if self.live.is_empty() {
            self.current = None;
            for s in &mut self.servers {
                if matches!(s.state, ServerState::Active { .. }) {
                    s.state = ServerState::Pending;
                }
            }
        }
        self.tunnel = classify_disconnect(r);
        // Refused credentials sign the app out (the UI shows the sign-in
        // screen): the children stop until a sign-in or a welcome. Not
        // while shutting down: they are the next engine's then.
        if self.tunnel == TunnelState::SignedOut && !self.rejected && !self.shut_down {
            let was = self.processes_on();
            self.rejected = true;
            if was {
                self.stop_processes();
            }
        }
    }

    async fn on_drain(&mut self, d: DrainNotice) {
        tracing::info!(conn = %d.conn_id, reason = %d.reason, "tunnel connection draining");
        if d.reason == DrainReason::Replaced {
            // One that already ended takes nothing over.
            if self.live.contains(&d.conn_id) {
                self.take_over_connection();
            }
            return;
        }
        let (conn, reason) = (d.conn_id, d.reason);
        self.each_session(|s| {
            s.on_drain(conn, reason);
        })
        .await;
    }

    /// The whole connection was taken over (`drain` with reason `replaced`,
    /// MCPWARP.md §3.3): no redial (vetoed by `Identity::apply`), close at
    /// once, every session ends. Reconnect is the user's call.
    fn take_over_connection(&mut self) {
        tracing::warn!("tunnel connection taken over by another agent");
        self.relay.set_taken_over(true);
        self.release_client(CloseKind::TakenOver);
        self.tunnel = TunnelState::Closed {
            fatal: false,
            hint: Some(TunnelHint::Error {
                message: TAKEN_OVER_HINT.into(),
            }),
        };
    }

    fn on_client_finished(&mut self) {
        tracing::info!("tunnel client finished");
        self.client = None;
        self.events = None;
        self.forget_client();
        if matches!(
            self.tunnel,
            TunnelState::Connected | TunnelState::Dialing | TunnelState::Backoff { .. }
        ) {
            self.tunnel = TunnelState::Closed {
                fatal: false,
                hint: None,
            };
        }
    }

    /// Drops the client after closing it gracefully in the background. The
    /// event receiver is drained meanwhile so new streams are refused
    /// rather than left waiting.
    fn shutdown_client(&mut self) {
        self.release_client(CloseKind::Graceful);
    }

    fn release_client(&mut self, kind: CloseKind) {
        let client = self.client.take();
        let events = self.events.take();
        if let Some(client) = client {
            tokio::spawn(close_gracefully(client, events, kind));
        }
        self.forget_client();
    }

    /// Everything tied to the client that just went: connections, sessions
    /// and their timers. The next client starts every server afresh.
    fn forget_client(&mut self) {
        self.live.clear();
        self.current = None;
        self.closing.clear();
        self.timers.clear();
        self.reset_frames(None);
        for s in &mut self.servers {
            s.session = None;
            if matches!(s.state, ServerState::Active { .. }) {
                s.state = ServerState::Pending;
            }
        }
    }

    async fn on_app(&mut self, msg: AppMessage) {
        if !self.live.contains(&msg.conn_id) {
            tracing::debug!(conn = %msg.conn_id, "ignoring app message from a closed connection");
            return;
        }
        let env = match decode_envelope(&msg.body) {
            Ok(Some(env)) => env,
            Ok(None) => {
                tracing::debug!("ignoring non-mcpwarp app message");
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "bad mcpwarp message from the tunnel");
                return;
            }
        };
        match env {
            InboundEnvelope::Error {
                code: AppErrorCode::UnsupportedVersion,
                message,
            } => {
                tracing::error!(message, "tunnel does not support this app version");
                self.shutdown_client();
                self.tunnel = TunnelState::Closed {
                    fatal: true,
                    hint: Some(TunnelHint::UnsupportedVersion { message }),
                };
                return;
            }
            InboundEnvelope::Error {
                code: AppErrorCode::ConnectionLimit,
                ref message,
            } => {
                tracing::warn!(message, "too many connections on this account");
                self.tunnel = TunnelState::Backoff {
                    retry_in_ms: None,
                    hint: Some(TunnelHint::ConnectionLimit {
                        message: message.clone(),
                    }),
                };
            }
            InboundEnvelope::Error {
                ref code,
                ref message,
            } => {
                tracing::warn!(%code, message, "tunnel reported an error");
            }
            InboundEnvelope::Registered { ref services, .. }
                if Some(msg.conn_id) == self.current =>
            {
                // A name this app no longer serves (its session ended while
                // its register was in flight) is released again, in its
                // turn, unless a closing session is already unregistering it.
                for s in services {
                    let ours = self
                        .find(&s.name)
                        .is_some_and(|i| self.servers[i].session.is_some());
                    let closing = self.closing.iter().any(|c| c.session.name() == s.name);
                    if !ours && !closing {
                        self.frames
                            .push(Sender::Engine, Trigger::Release(s.name.clone()));
                    }
                }
            }
            _ => {}
        }
        let conn = msg.conn_id;
        match env {
            // Replies answer the one frame on the wire: only its sender
            // hears them (MCPWARP.md §3.2 One controller per connection).
            // `CONNECTION_LIMIT` answers no frame and goes to everyone.
            InboundEnvelope::Registered { .. } | InboundEnvelope::Unregistered { .. } => {
                self.on_reply(conn, &msg.body, false).await;
            }
            InboundEnvelope::Error { code, .. } if code != AppErrorCode::ConnectionLimit => {
                let overloaded = code == AppErrorCode::Overloaded;
                self.on_reply(conn, &msg.body, overloaded).await;
            }
            // An `enable` makes the session it names register: in its turn.
            InboundEnvelope::Enable { id, name } if self.frames.conn() == Some(conn) => {
                for sid in self.session_ids() {
                    let Some(s) = self.session_mut(sid) else {
                        continue;
                    };
                    let ours = s.name() == name || s.server_id() == Some(id.as_str());
                    if ours && !idle(s.state()) {
                        self.frames.push(
                            Sender::Session(sid),
                            Trigger::Enable(conn, msg.body.clone()),
                        );
                    } else {
                        s.on_app(conn, &msg.body);
                        self.drive(sid).await;
                    }
                }
            }
            _ => self.each_session(|s| s.on_app(conn, &msg.body)).await,
        }
        self.pump().await;
    }

    /// Hands a reply to the sender of the frame it answers. One arriving on
    /// a connection whose frames were dropped, or answering a frame whose
    /// session has ended (taken over, refused, replaced), is swallowed: the
    /// slot it frees is all it does.
    async fn on_reply(&mut self, conn: ConnId, body: &Map<String, Value>, overloaded: bool) {
        if self.frames.conn() != Some(conn) {
            tracing::debug!(%conn, "ignoring a reply on a connection no longer sent on");
            return;
        }
        let id = match self.frames.answer(overloaded) {
            Reply::Answers(Sender::Session(id)) | Reply::Reserved(Sender::Session(id)) => id,
            Reply::Answers(Sender::Engine) => {
                self.release_answered(overloaded);
                return;
            }
            Reply::Reserved(Sender::Engine) | Reply::Nothing => {
                tracing::debug!("ignoring a reply with no frame outstanding");
                return;
            }
        };
        let Some(s) = self.session_mut(id) else {
            tracing::debug!("ignoring a reply for a session that has ended");
            self.frames.forget(id);
            return;
        };
        s.on_app(conn, body);
        self.drive(id).await;
    }

    fn publish(&self) {
        let procs = self.proc_states.as_ref().map(|r| r.borrow().clone());
        let versions = self.proc_versions.as_ref().map(|r| r.borrow().clone());
        let snap = EngineSnapshot {
            tunnel: self.tunnel.clone(),
            servers: self
                .servers
                .iter()
                .map(|s| ServerView {
                    name: s.cfg.name.clone(),
                    target: s.cfg.target.clone(),
                    enabled: s.cfg.enabled,
                    state: s.state.clone(),
                    process: s.cfg.target.is_process().then(|| {
                        procs
                            .as_ref()
                            .and_then(|p| p.get(&s.cfg.name).cloned())
                            .unwrap_or(
                                if self.processes_on()
                                    && s.cfg.enabled
                                    && !matches!(s.state, ServerState::Failed { .. })
                                {
                                    ProcessState::Starting
                                } else {
                                    ProcessState::Stopped
                                },
                            )
                    }),
                    mcp_version: versions
                        .as_ref()
                        .filter(|_| s.cfg.target.is_process())
                        .and_then(|v| v.get(&s.cfg.name).copied()),
                })
                .collect(),
        };
        self.snapshot.send_if_modified(|cur| {
            let changed = *cur != snap;
            if changed {
                *cur = snap;
            }
            changed
        });
    }
}

#[cfg(test)]
mod tests;
