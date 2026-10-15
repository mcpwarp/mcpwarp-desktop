//! The tunnel state machine. One task owns the ws-mixer client and its
//! event receiver, runs one mcpwarp registration session per server on it,
//! hands server-opened streams to the relay, and publishes snapshots.

mod state;
mod transport;

use std::collections::{BTreeMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;
use ws_mixer::{AppMessage, ConnId, Connected, DisconnectReason, DrainNotice, DrainReason, Event};
use ws_mixer_mcpwarp::session::{
    Command, ErrorOrigin, ExposeState, Session, SessionEvent, TAKEN_OVER_MESSAGE, TimerId,
    UNREGISTER_BUDGET,
};
use ws_mixer_mcpwarp::{
    AppErrorCode, InboundEnvelope, McpwarpErrorCode, RegisterErrorCode, decode_envelope,
    encode_unregister,
};

pub use state::{
    EngineSnapshot, ServerState, ServerView, TAKEN_OVER, TunnelHint, TunnelState,
    classify_disconnect,
};
pub use transport::{
    AppSender, BoxFuture, Connector, EventSource, INTEGRATION, TunnelClient, WsMixerConnector,
};

use crate::config::{ConfigError, ServerConfig, Transport};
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
    /// Runs process-backed servers. Outlives the engine: a new engine with
    /// the same servers keeps the same children.
    pub processes: Option<ProcessManager>,
}

enum Cmd {
    Start(oneshot::Sender<()>),
    Stop(oneshot::Sender<()>),
    Shutdown(oneshot::Sender<()>),
    SetTrafficStopped(bool, oneshot::Sender<()>),
    Add(ServerConfig, oneshot::Sender<Result<(), EngineError>>),
    Remove(String, oneshot::Sender<Result<(), EngineError>>),
    SetEnabled(String, bool, oneshot::Sender<Result<(), EngineError>>),
    /// `None`: every rejected server.
    Retry(Option<String>, oneshot::Sender<Result<(), EngineError>>),
    /// Env var names and/or transport; `None` keeps one.
    SetRun(
        String,
        Option<Vec<String>>,
        Option<Transport>,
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
            servers,
            closing: Vec::new(),
            timers: Vec::new(),
            next_svc: 0,
            relay,
            relays: JoinSet::new(),
            routes: routes.clone(),
            logs: opts.logs.clone(),
            shut_down: false,
            proc_states: opts.processes.as_ref().map(ProcessManager::subscribe),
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
        self.set_run(name, Some(keys), None).await
    }

    /// Replaces how a process-backed server talks MCP (docs/PHASE3.md
    /// §10). A change restarts its child (if enabled); returns whether it
    /// changed.
    pub async fn set_transport(
        &self,
        name: &str,
        transport: Transport,
    ) -> Result<bool, EngineError> {
        self.set_run(name, None, Some(transport)).await
    }

    /// Both at once (`None` keeps one): a change restarts the child once.
    /// A server that failed on its old settings gets a fresh start.
    pub async fn set_run(
        &self,
        name: &str,
        keys: Option<Vec<String>>,
        transport: Option<Transport>,
    ) -> Result<bool, EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::SetRun(name, keys, transport, tx))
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
    servers: Vec<Entry>,
    /// Sessions of paused or removed servers, waiting for `unregistered`
    /// (or their budget) before they are dropped.
    closing: Vec<Svc>,
    /// Session timers: (session id, timer, when).
    timers: Vec<(u64, TimerId, Instant)>,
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
        for idx in 0..self.servers.len() {
            self.ensure_process(idx).await;
        }
        self.publish();
        loop {
            let next_timer = self.next_timer();
            tokio::select! {
                alive = proc_changed(&mut self.proc_states) => if !alive { self.proc_states = None },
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
            Cmd::SetRun(name, keys, transport, reply) => {
                let r = self.set_run(&name, keys, transport).await;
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
    /// points its route at the bridge.
    async fn ensure_process(&mut self, idx: usize) {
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

    async fn set_run(
        &mut self,
        name: &str,
        keys: Option<Vec<String>>,
        transport: Option<Transport>,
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
    /// on the current connection. A no-op unless it wants one.
    async fn start_session(&mut self, idx: usize) {
        let Some(id) = self.new_session(idx) else {
            return;
        };
        if let Some(conn) = self.current {
            if let Some(s) = self.session_mut(id) {
                s.on_welcome(conn);
            }
            self.drive(id).await;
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
        if let Some(old) = entry.session.replace(Svc {
            id,
            session: Session::new(entry.cfg.name.clone(), kind),
        }) {
            self.timers.retain(|(s, ..)| *s != old.id);
        }
        if !matches!(entry.state, ServerState::DisabledRemote { .. }) {
            entry.state = ServerState::Pending;
        }
        Some(id)
    }

    /// Starts `svc`'s close (`unregister` if it registered on the live
    /// connection) and keeps it until it is done.
    async fn close_session(&mut self, mut svc: Svc) {
        svc.session.close();
        let id = svc.id;
        self.closing.push(svc);
        self.drive(id).await;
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
                    if let Err(e) = sent {
                        tracing::debug!(error = %e, ?op, "could not send app message");
                        if let Some(s) = self.session_mut(id) {
                            s.on_send_failed(op);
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
    }

    /// Another connection took server `idx`'s name; the others stay up.
    fn taken_over(&mut self, idx: usize) {
        self.end_registration(
            idx,
            RegisterErrorCode::Other(TAKEN_OVER.into()),
            TAKEN_OVER_DETAIL.into(),
            format!("Taken over: {TAKEN_OVER_DETAIL}"),
        );
        self.servers[idx].taken_over = true;
    }

    fn end_registration(
        &mut self,
        idx: usize,
        code: RegisterErrorCode,
        message: String,
        line: String,
    ) {
        let entry = &mut self.servers[idx];
        if let Some(svc) = entry.session.take() {
            self.timers.retain(|(s, ..)| *s != svc.id);
        }
        let name = entry.cfg.name.clone();
        entry.state = ServerState::Rejected { code, message };
        self.routes.remove_server(&name);
        self.logs.push(&name, line);
    }

    fn drop_session(&mut self, id: u64) {
        self.closing.retain(|s| s.id != id);
        if let Some(idx) = self.owner(id) {
            self.servers[idx].session = None;
        }
        self.timers.retain(|(s, ..)| *s != id);
    }

    fn next_timer(&self) -> Option<Instant> {
        self.timers.iter().map(|(.., at)| *at).min()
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
        for (id, timer, _) in due {
            if let Some(s) = self.session_mut(id) {
                s.on_timer(timer);
            }
            self.drive(id).await;
        }
    }

    /// For shutdown: closes every live session, then reads events until
    /// the tunnel has confirmed every `unregister` or the budget is spent.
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
                    Some(Event::App(m)) if self.live.contains(&m.conn_id) => {
                        self.each_session(|s| s.on_app(m.conn_id, &m.body)).await;
                    }
                    Some(Event::Stream(s)) => s.refuse(),
                    Some(Event::Disconnected(r)) => {
                        if let Some(conn) = r.conn_id {
                            self.live.remove(&conn);
                        }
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
        for idx in 0..self.servers.len() {
            if self.servers[idx].session.is_none() {
                self.new_session(idx);
            }
        }
        let conn = c.conn_id;
        self.each_session(|s| s.on_welcome(conn)).await;
    }

    async fn on_disconnected(&mut self, r: DisconnectReason) {
        if let Some(conn) = r.conn_id {
            self.live.remove(&conn);
            // An older connection ending while the current one is up only
            // concerns sessions that saw it drained; one created since
            // (welcomed on the current connection only) never knew it.
            let older = self
                .current
                .is_some_and(|c| c != conn && self.live.contains(&c));
            self.each_session(|s| {
                if !older || s.is_superseded(conn) {
                    s.on_disconnected(conn);
                }
            })
            .await;
        }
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
        self.tunnel = classify_disconnect(&r);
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
                message,
            } => {
                tracing::warn!(message, "too many connections on this account");
                self.tunnel = TunnelState::Backoff {
                    retry_in_ms: None,
                    hint: Some(TunnelHint::ConnectionLimit { message }),
                };
            }
            InboundEnvelope::Error { code, message } => {
                tracing::warn!(%code, message, "tunnel reported an error");
            }
            InboundEnvelope::Registered { ref services, .. }
                if Some(msg.conn_id) == self.current =>
            {
                // A name this app no longer serves (removed or paused while
                // its register was in flight) is released again, unless a
                // closing session is already unregistering it.
                for s in services {
                    let ours = self
                        .find(&s.name)
                        .is_some_and(|i| self.servers[i].session.is_some());
                    let closing = self.closing.iter().any(|c| c.session.name() == s.name);
                    if !ours && !closing {
                        tracing::debug!(name = s.name, "releasing a stale registration");
                        if let Some(client) = &self.client {
                            let _ = client.send_app(encode_unregister(&s.name)).await;
                        }
                    }
                }
            }
            InboundEnvelope::Unregistered { ref services } if Some(msg.conn_id) == self.current => {
                // The tunnel handles app messages concurrently, so an
                // unregister can overtake the register sent after it.
                for s in services {
                    let Some(idx) = self.find(&s.name) else {
                        continue;
                    };
                    let entry = &self.servers[idx];
                    let live = entry.session.as_ref().is_some_and(|svc| {
                        matches!(
                            svc.session.state(),
                            ExposeState::Registering | ExposeState::Registered
                        )
                    });
                    if live && !matches!(entry.state, ServerState::DisabledRemote { .. }) {
                        tracing::info!(
                            name = s.name,
                            "re-registering a server released out of order"
                        );
                        self.start_session(idx).await;
                    }
                }
            }
            _ => {}
        }
        let conn = msg.conn_id;
        self.each_session(|s| s.on_app(conn, &msg.body)).await;
    }

    fn publish(&self) {
        let procs = self.proc_states.as_ref().map(|r| r.borrow().clone());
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
                                if s.cfg.enabled && !matches!(s.state, ServerState::Failed { .. }) {
                                    ProcessState::Starting
                                } else {
                                    ProcessState::Stopped
                                },
                            )
                    }),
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
