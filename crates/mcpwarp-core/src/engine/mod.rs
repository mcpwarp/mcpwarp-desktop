//! The tunnel state machine. One task owns the ws-mixer client and its
//! event receiver, applies the mcpwarp app protocol to per-server state,
//! hands server-opened streams to the relay, and publishes snapshots.

mod state;
mod transport;

use std::collections::{BTreeMap, BTreeSet, HashSet, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use mcpwarp_proto::{self as proto, Op, ServiceErrorCode, ServiceRef};
use serde_json::Value;
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio::time::Instant;
use url::Url;
use ws_mixer::{AppMessage, ConnId, Connected, DisconnectReason, Event, SendAppError};

pub use state::{
    EngineSnapshot, ServerState, ServerView, TunnelHint, TunnelState, classify_disconnect,
};
pub use transport::{AppSender, BoxFuture, Connector, EventSource, TunnelClient, WsMixerConnector};

use crate::config::{ConfigError, ServerConfig, Transport};
use crate::logs::{LogBook, LogLine};
use crate::processes::{ProcessManager, ProcessState, Reach, RunSpec};
use crate::relay::{Relay, RelayConfig, Route, RouteDown, RouteTable, route_key};

/// Why a process-backed server can't run when there is no manager.
const NO_PROCESSES: &str = "Local commands can't run here.";

/// How long sends pause after an `OVERLOADED` error.
pub const OVERLOAD_PAUSE: Duration = Duration::from_secs(1);
/// How often a transient per-service rejection (`INTERNAL` or a code this
/// app does not know) is retried while connected before it sticks.
pub const REGISTER_RETRIES: u32 = 3;
/// Delay before the first such retry; it doubles with each one.
pub const REGISTER_RETRY_BASE: Duration = Duration::from_secs(1);
/// The close reason the tunnel sees when the user stops all traffic. Starts
/// with a stable token, as WIRE.md §2.8 asks of application closes.
pub const STOPPED_REASON: &str = "CLIENT_STOPPED: traffic stopped by the user";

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
            outbox: VecDeque::new(),
            paused_until: None,
            resend_after_pause: false,
            unacked_unregisters: BTreeSet::new(),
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

    /// For app exit: unregisters every enabled server, then closes the
    /// tunnel and returns only once the close has finished. Callers bound
    /// it with a timeout; servers stay configured. Final: a later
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

    /// Registers a rejected server again, e.g. after the user fixed the
    /// cause on the dashboard. A no-op unless it is rejected and the tunnel
    /// is connected.
    pub async fn retry(&self, name: &str) -> Result<(), EngineError> {
        let name = name.to_owned();
        self.call(|tx| Cmd::Retry(Some(name), tx)).await?
    }

    /// [`retry`](Self::retry) for every rejected server, in one batch.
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

struct Entry {
    cfg: ServerConfig,
    state: ServerState,
    /// Server id from `registered`, or from a `SERVER_DISABLED` rejection.
    remote_id: Option<String>,
    /// Transient rejections retried since the last `Connected`.
    retries: u32,
    /// When the next retry of a transient rejection is due.
    retry_at: Option<Instant>,
    /// How a process-backed server's child is reached: its bridge, or the
    /// web server it runs (down while that isn't listening).
    local: Option<Reach>,
}

impl Entry {
    fn new(cfg: ServerConfig, state: ServerState) -> Self {
        Self {
            cfg,
            state,
            remote_id: None,
            retries: 0,
            retry_at: None,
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

    fn service_ref(&self) -> ServiceRef {
        ServiceRef {
            name: self.cfg.name.clone(),
            kind: Some(self.cfg.target.kind()),
        }
    }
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
    /// App messages waiting for the overload pause to end. Never kept
    /// across a reconnect: every `Connected` re-registers from scratch.
    outbox: VecDeque<Value>,
    paused_until: Option<Instant>,
    resend_after_pause: bool,
    /// Names sent in an `unregister` on this connection that no
    /// `unregistered` has confirmed; re-sent when an overload pause ends,
    /// since the tunnel may have dropped that message.
    unacked_unregisters: BTreeSet<String>,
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

fn unregister_msg(names: Vec<String>) -> Value {
    proto::encode(Op::Unregister {
        services: names
            .into_iter()
            .map(|name| ServiceRef { name, kind: None })
            .collect(),
    })
}

/// Closes `client`, refusing streams that arrive meanwhile. `now` skips the
/// drain.
async fn close_gracefully(
    client: Arc<dyn AppSender>,
    events: Option<Box<dyn EventSource>>,
    now: bool,
) {
    let close = if now {
        client.close_now(STOPPED_REASON)
    } else {
        client.close()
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
            let next_retry = self.servers.iter().filter_map(|s| s.retry_at).min();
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
                _ = wake_at(self.paused_until) => self.on_pause_end().await,
                _ = wake_at(next_retry) => self.on_retry_due().await,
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
                    self.release_client(true);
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
                let client = self.client.take();
                let events = self.events.take();
                if let Some(client) = client {
                    let names: Vec<String> = self
                        .servers
                        .iter()
                        .filter(|s| s.wants_registration())
                        .map(|s| s.cfg.name.clone())
                        .collect();
                    if self.connected() && !names.is_empty() {
                        // Best effort: the connection may already be gone.
                        let _ = client.send_app(unregister_msg(names)).await;
                    }
                    self.shutdown_client();
                    close_gracefully(client, events, false).await;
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
        let entry = &self.servers[idx];
        if was_failed && entry.wants_registration() {
            let r = entry.service_ref();
            self.send_register(vec![r]).await;
        }
        Ok(true)
    }

    async fn retry(&mut self, name: Option<&str>) -> Result<(), EngineError> {
        if let Some(name) = name
            && self.find(name).is_none()
        {
            return Err(EngineError::NotFound(name.to_owned()));
        }
        if !self.connected() {
            return Ok(());
        }
        let mut refs = Vec::new();
        for s in &mut self.servers {
            let picked = name.is_none_or(|n| s.cfg.name == n);
            if picked && s.wants_registration() && matches!(s.state, ServerState::Rejected { .. }) {
                s.state = ServerState::Pending;
                s.retries = 0;
                s.retry_at = None;
                self.logs.push(&s.cfg.name, "Trying again");
                refs.push(s.service_ref());
            }
        }
        self.send_register(refs).await;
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
        let entry = &self.servers[idx];
        let register = entry.wants_registration().then(|| entry.service_ref());
        if let Some(r) = register {
            self.send_register(vec![r]).await;
        }
        Ok(())
    }

    async fn remove(&mut self, name: &str) -> Result<(), EngineError> {
        let idx = self
            .find(name)
            .ok_or_else(|| EngineError::NotFound(name.to_owned()))?;
        self.stop_process(idx);
        let entry = self.servers.remove(idx);
        self.routes.remove_server(name);
        self.logs.clear(name);
        if entry.cfg.enabled {
            self.send_unregister(vec![name.to_owned()]).await;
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
        if enabled {
            entry.state = initial_state(&entry.cfg);
            self.logs.push(name, "Resumed");
            self.ensure_process(idx).await;
            if self.servers[idx].wants_registration() {
                let r = self.servers[idx].service_ref();
                self.send_register(vec![r]).await;
            }
        } else {
            entry.state = ServerState::DisabledLocal;
            entry.retry_at = None;
            self.routes.update_server(name, |r| r.enabled = false);
            self.logs.push(name, "Paused");
            self.stop_process(idx);
            self.send_unregister(vec![name.to_owned()]).await;
        }
        Ok(())
    }

    async fn on_event(&mut self, ev: Event) {
        match ev {
            Event::Connected(c) => self.on_connected(c).await,
            Event::Disconnected(r) => self.on_disconnected(r),
            Event::App(msg) => self.on_app(msg).await,
            Event::Stream(stream) => {
                let relay = self.relay.clone();
                self.relays.spawn(async move { relay.serve(stream).await });
            }
            Event::Drain(d) => {
                tracing::info!(conn = %d.conn_id, reason = %d.reason, "tunnel connection draining");
            }
            other => tracing::debug!(?other, "ignoring unknown tunnel event"),
        }
    }

    async fn on_connected(&mut self, c: Connected) {
        tracing::info!(conn = %c.conn_id, session = c.session, reconnect = c.reconnect, "tunnel connected");
        self.live.insert(c.conn_id);
        self.current = Some(c.conn_id);
        self.tunnel = TunnelState::Connected;
        self.outbox.clear();
        self.paused_until = None;
        self.resend_after_pause = false;
        self.unacked_unregisters.clear();
        let mut refs = Vec::new();
        for s in &mut self.servers {
            s.retries = 0;
            s.retry_at = None;
            if !s.wants_registration() {
                continue;
            }
            if !matches!(s.state, ServerState::DisabledRemote { .. }) {
                s.state = ServerState::Pending;
            }
            refs.push(s.service_ref());
        }
        self.send_register(refs).await;
    }

    fn on_disconnected(&mut self, r: DisconnectReason) {
        if let Some(id) = r.conn_id {
            self.live.remove(&id);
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
            self.outbox.clear();
            for s in &mut self.servers {
                if matches!(s.state, ServerState::Active { .. }) {
                    s.state = ServerState::Pending;
                }
            }
        }
        self.tunnel = classify_disconnect(&r);
    }

    fn on_client_finished(&mut self) {
        tracing::info!("tunnel client finished");
        self.client = None;
        self.events = None;
        self.live.clear();
        self.current = None;
        self.outbox.clear();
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
        self.release_client(false);
    }

    /// [`shutdown_client`](Self::shutdown_client); `now` closes without a
    /// drain, so open streams fail at once.
    fn release_client(&mut self, now: bool) {
        let client = self.client.take();
        let events = self.events.take();
        if let Some(client) = client {
            tokio::spawn(close_gracefully(client, events, now));
        }
        self.live.clear();
        self.current = None;
        self.outbox.clear();
        self.paused_until = None;
        for s in &mut self.servers {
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
        let op = match proto::decode(&msg.body) {
            Ok(op) => op,
            Err(proto::DecodeError::NotMcpwarp) => {
                tracing::debug!("ignoring non-mcpwarp app message");
                return;
            }
            Err(e) => {
                tracing::warn!(error = %e, "bad mcpwarp message from the tunnel");
                return;
            }
        };
        match op {
            Op::Registered { services, errors } => {
                let mut stale = Vec::new();
                for s in services {
                    let Some(idx) = self.find(&s.name) else {
                        stale.push(s.name);
                        continue;
                    };
                    let entry = &mut self.servers[idx];
                    if !entry.cfg.enabled {
                        stale.push(s.name);
                        continue;
                    }
                    let url = s.url.unwrap_or_default();
                    entry.remote_id = Some(s.id.clone());
                    entry.retries = 0;
                    entry.retry_at = None;
                    entry.state = ServerState::Active {
                        id: s.id,
                        url: url.clone(),
                    };
                    match route_key(&url) {
                        Some((host, public_path)) => {
                            self.routes.set_server(
                                host,
                                Route {
                                    name: s.name.clone(),
                                    public_path,
                                    target: entry.local_target(),
                                    enabled: true,
                                    down: entry.local_down(),
                                },
                            );
                            self.logs.push(&s.name, format!("Online at {url}"));
                        }
                        None => {
                            self.routes.remove_server(&s.name);
                            tracing::warn!(name = s.name, url, "registered without a usable url");
                            self.logs
                                .push(&s.name, "Registered, but the tunnel sent no public URL");
                        }
                    }
                }
                let connected = self.connected();
                for e in errors {
                    let Some(idx) = self.find(&e.name) else {
                        continue;
                    };
                    let entry = &mut self.servers[idx];
                    let transient = matches!(
                        e.code,
                        ServiceErrorCode::Internal | ServiceErrorCode::Other(_)
                    );
                    if e.code == ServiceErrorCode::ServerDisabled {
                        if e.id.is_some() {
                            entry.remote_id = e.id;
                        }
                        entry.state = ServerState::DisabledRemote {
                            reason: e.message.clone(),
                        };
                        self.routes.update_server(&e.name, |r| r.enabled = false);
                        self.logs.push(&e.name, "Disabled on the dashboard");
                    } else if transient
                        && connected
                        && entry.wants_registration()
                        && entry.retries < REGISTER_RETRIES
                    {
                        let delay = REGISTER_RETRY_BASE * 2u32.pow(entry.retries);
                        entry.retries += 1;
                        entry.retry_at = Some(Instant::now() + delay);
                        entry.state = ServerState::Pending;
                        tracing::warn!(name = e.name, code = %e.code, message = e.message, ?delay, "transient registration error; retrying");
                        self.logs.push(
                            &e.name,
                            format!(
                                "Could not go online ({}: {}); retrying in {} s",
                                e.code,
                                e.message,
                                delay.as_secs()
                            ),
                        );
                    } else {
                        entry.retry_at = None;
                        entry.state = ServerState::Rejected {
                            code: e.code,
                            message: e.message.clone(),
                        };
                        self.routes.remove_server(&e.name);
                        self.logs.push(&e.name, format!("Rejected: {}", e.message));
                    }
                }
                self.send_unregister(stale).await;
            }
            Op::Unregistered { services } => {
                let mut again = Vec::new();
                for s in services {
                    tracing::debug!(name = s.name, id = s.id, "unregistered");
                    self.unacked_unregisters.remove(&s.name);
                    if Some(msg.conn_id) != self.current {
                        continue;
                    }
                    // The tunnel handles app messages concurrently, so an
                    // unregister can overtake the register sent after it.
                    let Some(idx) = self.find(&s.name) else {
                        continue;
                    };
                    let entry = &mut self.servers[idx];
                    if entry.wants_registration()
                        && !matches!(entry.state, ServerState::DisabledRemote { .. })
                    {
                        entry.state = ServerState::Pending;
                        again.push(entry.service_ref());
                    }
                }
                if !again.is_empty() {
                    tracing::info!(
                        count = again.len(),
                        "re-registering servers released out of order"
                    );
                }
                self.send_register(again).await;
            }
            Op::Disable { id, reason } => {
                match self
                    .servers
                    .iter_mut()
                    .find(|s| s.remote_id.as_deref() == Some(id.as_str()))
                {
                    Some(entry) => {
                        let name = entry.cfg.name.clone();
                        entry.state = ServerState::DisabledRemote { reason };
                        self.routes.update_server(&name, |r| r.enabled = false);
                        self.logs.push(&name, "Disabled on the dashboard");
                    }
                    None => tracing::debug!(id, "disable for an unknown server"),
                }
            }
            Op::Enable { id, name } => {
                let idx = self.find(&name).or_else(|| {
                    self.servers
                        .iter()
                        .position(|s| s.remote_id.as_deref() == Some(id.as_str()))
                });
                if let Some(idx) = idx {
                    let entry = &mut self.servers[idx];
                    entry.remote_id = Some(id);
                    if entry.wants_registration() {
                        entry.state = ServerState::Pending;
                        let r = entry.service_ref();
                        self.logs.push(&name, "Enabled on the dashboard");
                        self.send_register(vec![r]).await;
                    }
                }
            }
            Op::Error { code, message } => self.on_app_error(code, message).await,
            Op::Register { .. } | Op::Unregister { .. } | Op::Unknown => {
                tracing::debug!("ignoring unexpected op from the tunnel");
            }
        }
    }

    async fn on_app_error(&mut self, code: proto::MessageErrorCode, message: String) {
        use proto::MessageErrorCode as C;
        match code {
            C::UnsupportedVersion => {
                tracing::error!(message, "tunnel does not support this app version");
                self.shutdown_client();
                self.tunnel = TunnelState::Closed {
                    fatal: true,
                    hint: Some(TunnelHint::UnsupportedVersion { message }),
                };
            }
            C::Overloaded => {
                tracing::warn!(message, "tunnel overloaded; pausing sends");
                // The tunnel dropped one of our messages without saying which.
                self.paused_until = Some(Instant::now() + OVERLOAD_PAUSE);
                self.resend_after_pause = true;
            }
            C::ConnectionLimit => {
                tracing::warn!(message, "too many connections on this account");
                self.tunnel = TunnelState::Backoff {
                    retry_in_ms: None,
                    hint: Some(TunnelHint::ConnectionLimit { message }),
                };
            }
            other => tracing::warn!(code = ?other, message, "tunnel reported an error"),
        }
    }

    async fn on_pause_end(&mut self) {
        self.paused_until = None;
        if std::mem::take(&mut self.resend_after_pause) && self.connected() {
            let refs: Vec<ServiceRef> = self
                .servers
                .iter()
                .filter(|s| {
                    s.wants_registration()
                        && s.state == ServerState::Pending
                        && s.retry_at.is_none()
                })
                .map(Entry::service_ref)
                .collect();
            let stale: Vec<String> = self
                .unacked_unregisters
                .iter()
                .filter(|n| {
                    self.find(n)
                        .is_none_or(|i| !self.servers[i].wants_registration())
                })
                .cloned()
                .collect();
            // Both are rebuilt from current state; queued copies are stale.
            self.outbox.retain(|m| {
                !matches!(m["mcpwarp"]["op"].as_str(), Some("register" | "unregister"))
            });
            if !stale.is_empty() {
                self.outbox.push_back(unregister_msg(stale));
            }
            for msg in proto::register_batches(&refs) {
                self.outbox.push_back(msg);
            }
        }
        self.flush().await;
    }

    /// Re-registers servers whose transient rejection is due for a retry.
    async fn on_retry_due(&mut self) {
        let now = Instant::now();
        let mut refs = Vec::new();
        for s in &mut self.servers {
            if s.retry_at.is_some_and(|t| t <= now) {
                s.retry_at = None;
                if s.wants_registration() && s.state == ServerState::Pending {
                    refs.push(s.service_ref());
                }
            }
        }
        self.send_register(refs).await;
    }

    async fn send_register(&mut self, refs: Vec<ServiceRef>) {
        for r in &refs {
            self.unacked_unregisters.remove(&r.name);
        }
        if !self.connected() || refs.is_empty() {
            return;
        }
        self.outbox.extend(proto::register_batches(&refs));
        self.flush().await;
    }

    async fn send_unregister(&mut self, names: Vec<String>) {
        if !self.connected() || names.is_empty() {
            return;
        }
        self.unacked_unregisters.extend(names.iter().cloned());
        self.outbox.push_back(unregister_msg(names));
        self.flush().await;
    }

    async fn flush(&mut self) {
        if self.paused_until.is_some() {
            return;
        }
        let Some(client) = self.client.clone() else {
            self.outbox.clear();
            return;
        };
        while let Some(msg) = self.outbox.pop_front() {
            match client.send_app(msg).await {
                Ok(()) => {}
                Err(SendAppError::NotConnected | SendAppError::Closed) => {
                    // Everything is re-registered on the next Connected.
                    self.outbox.clear();
                    return;
                }
                Err(e) => tracing::error!(error = %e, "could not send app message"),
            }
        }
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
