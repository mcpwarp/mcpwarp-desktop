//! The pipe layer: one stdio MCP server over a byte pair, shared by every
//! public session. Client ids are replaced with the bridge's own and
//! restored on the way back; the first `initialize` is forwarded and its
//! result replayed to later sessions. Only `id`, `method`, progress tokens
//! and cancellation ids are ever looked at or rewritten.

use std::collections::{HashMap, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Instant;

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use crate::body::{Body, DropGuard, Sink, SseBody, Stream};
use crate::stderr::LineGate;
use crate::{BridgeConfig, BridgeEvent, EventSink, random_hex};

/// Where a 2026-07-28 request carries its protocol version.
pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const SESSION_HEADER: &str = "mcp-session-id";
const STOPPED: &str = "The server stopped while handling this request.";

/// Cheap to clone; clones share one child.
#[derive(Clone)]
pub struct Bridge {
    shared: Arc<Shared>,
}

struct Shared {
    cfg: BridgeConfig,
    state: Mutex<State>,
    writer: mpsc::Sender<Bytes>,
    /// Reader-side writes waiting for stdin room (see [`OVERFLOW_CAP`]).
    overflow: AtomicUsize,
    events: EventSink,
    closed: watch::Sender<bool>,
    input_closed: watch::Sender<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
enum Owner {
    /// A stateless (2026-07-28) request, owned by itself (its bridge id), so
    /// no other client can claim it. `Anon(0)` is "no session yet".
    Anon(u64),
    Session(String),
}

struct Session {
    last_seen: Instant,
    get: Option<Sink>,
}

struct Pending {
    owner: Owner,
    orig_id: Value,
    sink: Sink,
    progress: Option<Value>,
    /// A 2026 request: a dropped stream is a cancellation.
    stateless: bool,
    init: bool,
}

/// A request from the child, forwarded to a client under a bridge id.
struct ChildRequest {
    child_id: Value,
    /// Only this client may answer it.
    owner: Owner,
    sink: Sink,
}

/// Requests whose (2025) client stopped reading, remembered so a later
/// `notifications/cancelled` still reaches the child under the right id.
const ABANDONED_CAP: usize = 256;
/// Ping replies from the stdout reader waiting for stdin room; beyond this
/// they are dropped (the child can live without them).
const OVERFLOW_CAP: usize = 64;

enum Init {
    None,
    /// Later `initialize` callers wait for the first one's result.
    InFlight {
        waiters: Vec<(Value, Sink)>,
    },
    Done(Value),
}

struct State {
    closed: bool,
    next_id: u64,
    sessions: HashMap<String, Session>,
    pending: HashMap<u64, Pending>,
    child_requests: HashMap<u64, ChildRequest>,
    /// `(owner, client id, bridge id)`, oldest first.
    abandoned: VecDeque<(Owner, Value, u64)>,
    init: Init,
    initialized_sent: bool,
}

impl State {
    /// Forgets a request nobody reads any more, so it doesn't hold an
    /// in-flight slot until the child answers. The handshake stays: its
    /// result is still cached for everyone else. Returns `true` for a
    /// stateless request: its stream closing is a cancellation, which the
    /// caller sends to the child (outside the lock).
    fn abandon(&mut self, id: u64) -> bool {
        let Some(p) = self.pending.get(&id) else {
            return false;
        };
        p.sink.close();
        if p.init {
            return false;
        }
        let Some(p) = self.pending.remove(&id) else {
            return false;
        };
        if p.stateless {
            return true;
        }
        if self.abandoned.len() == ABANDONED_CAP {
            self.abandoned.pop_front();
        }
        self.abandoned.push_back((p.owner, p.orig_id, id));
        false
    }

    /// The in-flight request whose POST stream is `sink`, if any.
    fn owner_of(&self, sink: &Sink) -> Option<u64> {
        self.pending
            .iter()
            .find(|(_, p)| p.sink.same(sink))
            .map(|(id, _)| *id)
    }

    /// Removes forwarded child requests whose client stream is gone and
    /// returns the child's ids, to be refused.
    fn reap_child_requests(&mut self) -> Vec<Value> {
        let dead: Vec<u64> = self
            .child_requests
            .iter()
            .filter(|(_, r)| r.sink.is_closed())
            .map(|(cid, _)| *cid)
            .collect();
        dead.into_iter()
            .filter_map(|cid| self.child_requests.remove(&cid))
            .map(|r| r.child_id)
            .collect()
    }

    fn next_id(&mut self) -> u64 {
        self.next_id += 1;
        self.next_id
    }

    /// Drops sessions idle past `idle` with no GET stream open.
    fn sweep(&mut self, cfg: &BridgeConfig, now: Instant) {
        self.sessions.retain(|_, s| {
            s.get.as_ref().is_some_and(|g| !g.is_closed())
                || now.duration_since(s.last_seen) < cfg.session_idle
        });
    }

    /// The session, touched, unless it is unknown or expired.
    fn touch(&mut self, cfg: &BridgeConfig, id: &str) -> bool {
        let now = Instant::now();
        self.sweep(cfg, now);
        match self.sessions.get_mut(id) {
            Some(s) => {
                s.last_seen = now;
                true
            }
            None => false,
        }
    }
}

enum Kind {
    Request,
    Notification,
    Response,
    Invalid,
}

fn kind(msg: &Value) -> Kind {
    // MCP: an id MUST NOT be null.
    if msg.get("id").is_some_and(Value::is_null) {
        return Kind::Invalid;
    }
    let has_method = msg.get("method").is_some_and(Value::is_string);
    let has_id = msg.get("id").is_some_and(|v| !v.is_null());
    match (has_method, has_id) {
        (true, true) => Kind::Request,
        (true, false) => Kind::Notification,
        (false, true) if msg.get("result").is_some() || msg.get("error").is_some() => {
            Kind::Response
        }
        _ => Kind::Invalid,
    }
}

fn method(msg: &Value) -> &str {
    msg.get("method").and_then(Value::as_str).unwrap_or("")
}

fn has_meta_version(msg: &Value) -> bool {
    msg.pointer("/params/_meta")
        .and_then(|m| m.get(META_VERSION))
        .is_some_and(Value::is_string)
}

fn stopped_error(id: &Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32603, "message": STOPPED}})
}

pub(crate) fn plain(status: StatusCode, msg: &str) -> Response<Body> {
    let mut r = Response::new(Body::bytes(format!("{msg}\n")));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    r
}

/// An HTTP error whose body is a JSON-RPC error with no id.
fn rpc_error(status: StatusCode, code: i64, msg: &str) -> Response<Body> {
    let body = json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": msg}});
    let mut r = Response::new(Body::bytes(body.to_string()));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

fn status(s: StatusCode) -> Response<Body> {
    let mut r = Response::new(Body::empty());
    *r.status_mut() = s;
    r
}

fn header_str<'a>(req: &'a Request<Bytes>, name: &str) -> Option<&'a str> {
    req.headers().get(name).and_then(|v| v.to_str().ok())
}

/// `text/event-stream` listed in `Accept` and not refused with `q=0`.
fn accepts_sse(req: &Request<Bytes>) -> bool {
    req.headers()
        .get_all(header::ACCEPT)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|range| {
            let mut parts = range.split(';').map(str::trim);
            let media = parts.next().unwrap_or("");
            let refused = parts.any(|p| {
                p.split_once('=').is_some_and(|(k, v)| {
                    k.trim().eq_ignore_ascii_case("q")
                        && v.trim().parse::<f32>().is_ok_and(|q| q == 0.0)
                })
            });
            media.eq_ignore_ascii_case("text/event-stream") && !refused
        })
}

fn cancellation(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "method": "notifications/cancelled",
        "params": {"requestId": id, "reason": "The client closed the stream."}})
}

fn refusal(child_id: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": child_id,
        "error": {"code": -32603, "message": "no client connected"}})
}

fn line(msg: &Value) -> Bytes {
    let mut v = serde_json::to_vec(msg).unwrap_or_default();
    v.push(b'\n');
    Bytes::from(v)
}

impl Bridge {
    /// Starts the bridge over the child's stdout (`rd`) and stdin (`wr`).
    /// It closes itself when `rd` ends.
    pub fn new<R, W>(rd: R, wr: W, cfg: BridgeConfig, events: EventSink) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (writer, rx) = mpsc::channel(cfg.stdin_queue.max(1));
        let shared = Arc::new(Shared {
            cfg,
            state: Mutex::new(State {
                closed: false,
                next_id: 0,
                sessions: HashMap::new(),
                pending: HashMap::new(),
                child_requests: HashMap::new(),
                abandoned: VecDeque::new(),
                init: Init::None,
                initialized_sent: false,
            }),
            writer,
            overflow: AtomicUsize::new(0),
            events,
            closed: watch::Sender::new(false),
            input_closed: watch::Sender::new(false),
        });
        tokio::spawn(write_loop(wr, rx, shared.input_closed.subscribe()));
        let bridge = Self { shared };
        tokio::spawn(bridge.clone().read_loop(rd));
        bridge
    }

    fn state(&self) -> std::sync::MutexGuard<'_, State> {
        self.shared.state.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn cfg(&self) -> &BridgeConfig {
        &self.shared.cfg
    }

    fn event(&self, e: BridgeEvent) {
        (self.shared.events)(e);
    }

    #[cfg(test)]
    fn pending_len(&self) -> usize {
        self.state().pending.len()
    }

    pub fn is_closed(&self) -> bool {
        *self.shared.closed.borrow()
    }

    /// Resolves once the bridge has closed.
    pub async fn closed(&self) {
        let mut rx = self.shared.closed.subscribe();
        let _ = rx.wait_for(|c| *c).await;
    }

    /// Closes the child's stdin (well-behaved servers exit on EOF).
    pub fn close_input(&self) {
        self.shared.input_closed.send_replace(true);
    }

    /// Ends everything: in-flight requests get an error, GET streams close,
    /// sessions and the handshake cache are dropped. Idempotent.
    pub fn close(&self) {
        let mut st = self.state();
        if st.closed {
            return;
        }
        st.closed = true;
        for (_, p) in st.pending.drain() {
            p.sink.send(&stopped_error(&p.orig_id));
            p.sink.close();
        }
        if let Init::InFlight { waiters } = std::mem::replace(&mut st.init, Init::None) {
            for (id, sink) in waiters {
                sink.send(&stopped_error(&id));
                sink.close();
            }
        }
        for (_, s) in st.sessions.drain() {
            if let Some(g) = s.get {
                g.close();
            }
        }
        st.child_requests.clear();
        st.abandoned.clear();
        drop(st);
        self.close_input();
        self.shared.closed.send_replace(true);
    }

    /// Handles one HTTP request for the MCP endpoint (path and `Host`
    /// already checked, body already read).
    pub async fn handle(&self, req: Request<Bytes>) -> Response<Body> {
        if self.is_closed() {
            return plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "The server is not running.",
            );
        }
        match *req.method() {
            Method::POST => self.post(req).await,
            Method::GET => self.get(&req),
            Method::DELETE => self.delete(&req),
            _ => {
                let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.");
                r.headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static("GET, POST, DELETE"));
                r
            }
        }
    }

    async fn post(&self, req: Request<Bytes>) -> Response<Body> {
        let json_type = header_str(&req, "content-type").is_some_and(|ct| {
            ct.split(';')
                .next()
                .is_some_and(|m| m.trim().eq_ignore_ascii_case("application/json"))
        });
        if !json_type {
            return plain(
                StatusCode::UNSUPPORTED_MEDIA_TYPE,
                "Content-Type must be application/json.",
            );
        }
        let mut msg: Value = match serde_json::from_slice(req.body()) {
            Ok(v) => v,
            Err(_) => return rpc_error(StatusCode::BAD_REQUEST, -32700, "Parse error"),
        };
        if msg.is_array() {
            return rpc_error(
                StatusCode::BAD_REQUEST,
                -32600,
                "Batches are not supported; send one message per request.",
            );
        }
        if !msg.is_object() {
            return rpc_error(StatusCode::BAD_REQUEST, -32600, "Invalid Request");
        }
        let sse = accepts_sse(&req);
        let kind = kind(&msg);
        if matches!(kind, Kind::Request) && method(&msg) == "initialize" {
            return self.initialize(msg, sse).await;
        }
        let owner = match header_str(&req, SESSION_HEADER) {
            Some(sid) => {
                if !self.state().touch(self.cfg(), sid) {
                    return rpc_error(StatusCode::NOT_FOUND, -32001, "Session not found");
                }
                Owner::Session(sid.to_owned())
            }
            None if has_meta_version(&msg) => Owner::Anon(0),
            None => {
                return rpc_error(
                    StatusCode::BAD_REQUEST,
                    -32600,
                    "Bad Request: missing Mcp-Session-Id",
                );
            }
        };
        match kind {
            Kind::Request => {
                let stateless = has_meta_version(&msg);
                self.forward_request(owner, msg, sse, stateless).await
            }
            Kind::Notification => {
                self.client_notification(owner, &mut msg).await;
                status(StatusCode::ACCEPTED)
            }
            Kind::Response => {
                self.client_response(&owner, msg).await;
                status(StatusCode::ACCEPTED)
            }
            Kind::Invalid => rpc_error(StatusCode::BAD_REQUEST, -32600, "Invalid Request"),
        }
    }

    async fn write(&self, msg: &Value) -> bool {
        self.shared.writer.send(line(msg)).await.is_ok()
    }

    /// For the stdout reader, which must never wait on the child's stdin.
    fn write_now(&self, msg: &Value) {
        match self.shared.writer.try_send(line(msg)) {
            Ok(()) => {}
            Err(mpsc::error::TrySendError::Full(l)) => {
                if self.shared.overflow.fetch_add(1, Ordering::SeqCst) >= OVERFLOW_CAP {
                    self.shared.overflow.fetch_sub(1, Ordering::SeqCst);
                    tracing::debug!("the server's stdin is full; dropping a bridge reply");
                    return;
                }
                let shared = self.shared.clone();
                tokio::spawn(async move {
                    let _ = shared.writer.send(l).await;
                    shared.overflow.fetch_sub(1, Ordering::SeqCst);
                });
            }
            Err(mpsc::error::TrySendError::Closed(_)) => {}
        }
    }

    /// Refuses child requests whose client went away, and cancels requests
    /// whose stateless client did. Few and important, so they wait for
    /// stdin room (off the caller's task) rather than being dropped.
    fn refuse(&self, child_ids: Vec<Value>) {
        self.send_later(child_ids.into_iter().map(refusal).collect());
    }

    fn send_later(&self, msgs: Vec<Value>) {
        if msgs.is_empty() {
            return;
        }
        let writer = self.shared.writer.clone();
        tokio::spawn(async move {
            for m in msgs {
                if writer.send(line(&m)).await.is_err() {
                    break;
                }
            }
        });
    }

    /// Removes `id` from `pending` if dropped before it was handed on.
    fn unsent_guard(&self, id: u64) -> DropGuard {
        let weak: Weak<Shared> = Arc::downgrade(&self.shared);
        DropGuard::new(move || {
            if let Some(shared) = weak.upgrade() {
                Bridge { shared }.state().pending.remove(&id);
            }
        })
    }

    fn respond(&self, sink: Sink, stream: Stream, guard: DropGuard) -> SseOrJson {
        if sink.sse {
            SseOrJson::Sse(SseBody::new(stream, self.cfg().ping_interval, Some(guard)))
        } else {
            SseOrJson::Json(stream, guard)
        }
    }

    async fn finish(&self, r: SseOrJson, session: Option<&str>) -> Response<Body> {
        let mut resp = match r {
            SseOrJson::Sse(body) => {
                let mut r = Response::new(Body::Sse(body));
                r.headers_mut().insert(
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("text/event-stream"),
                );
                r.headers_mut()
                    .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
                r
            }
            SseOrJson::Json(mut stream, guard) => {
                let msg = stream.next().await;
                drop(guard);
                match msg {
                    Some(b) => {
                        let mut r = Response::new(Body::bytes(b));
                        r.headers_mut().insert(
                            header::CONTENT_TYPE,
                            HeaderValue::from_static("application/json"),
                        );
                        r
                    }
                    None => plain(StatusCode::BAD_GATEWAY, "The server sent no response."),
                }
            }
        };
        if let Some(sid) = session
            && let Ok(v) = HeaderValue::from_str(sid)
        {
            resp.headers_mut().insert(SESSION_HEADER, v);
        }
        resp
    }

    fn post_guard(&self, id: u64) -> DropGuard {
        let weak: Weak<Shared> = Arc::downgrade(&self.shared);
        DropGuard::new(move || {
            if let Some(shared) = weak.upgrade() {
                Bridge { shared }.post_dropped(id);
            }
        })
    }

    /// The client stopped reading a POST response.
    fn post_dropped(&self, id: u64) {
        // 2026-07-28: closing the stream cancels the request. 2025: it
        // doesn't; the request runs on and its answer is dropped.
        let mut st = self.state();
        let cancel = st.abandon(id);
        let dead = st.reap_child_requests();
        drop(st);
        self.after_abandon(cancel.then_some(id), dead);
    }

    /// Sends what [`State::abandon`] and a reap left to tell the child.
    fn after_abandon(&self, cancelled: Option<u64>, dead: Vec<Value>) {
        let mut msgs: Vec<Value> = cancelled.into_iter().map(cancellation).collect();
        msgs.extend(dead.into_iter().map(refusal));
        self.send_later(msgs);
    }

    async fn initialize(&self, mut msg: Value, sse: bool) -> Response<Body> {
        let sid = random_hex();
        let (sink, stream) = Sink::new(self.cfg().post_budget, sse);
        let orig = msg["id"].take();
        let mut forward_id = None;
        {
            let mut st = self.state();
            if st.closed {
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server is not running.",
                );
            }
            let now = Instant::now();
            st.sweep(self.cfg(), now);
            while st.sessions.len() >= self.cfg().max_sessions {
                let Some(lru) = st
                    .sessions
                    .iter()
                    .min_by_key(|(_, s)| s.last_seen)
                    .map(|(k, _)| k.clone())
                else {
                    break;
                };
                if let Some(s) = st.sessions.remove(&lru)
                    && let Some(g) = s.get
                {
                    g.close();
                }
            }
            match &mut st.init {
                Init::Done(result) => {
                    sink.send(&json!({"jsonrpc": "2.0", "id": orig, "result": result}));
                    sink.close();
                }
                Init::InFlight { waiters } => waiters.push((orig, sink.clone())),
                Init::None => {
                    if st.pending.len() >= self.cfg().max_in_flight {
                        return plain(StatusCode::SERVICE_UNAVAILABLE, "Too many requests.");
                    }
                    let id = st.next_id();
                    msg["id"] = json!(id);
                    st.pending.insert(
                        id,
                        Pending {
                            owner: Owner::Session(sid.clone()),
                            orig_id: orig,
                            sink: sink.clone(),
                            progress: None,
                            stateless: false,
                            init: true,
                        },
                    );
                    st.init = Init::InFlight {
                        waiters: Vec::new(),
                    };
                    forward_id = Some(id);
                }
            }
            st.sessions.insert(
                sid.clone(),
                Session {
                    last_seen: now,
                    get: None,
                },
            );
        }
        let guard = match forward_id {
            Some(id) => {
                // Dropped while waiting for stdin room: the child never got
                // it, so nobody may wait on it.
                let weak: Weak<Shared> = Arc::downgrade(&self.shared);
                let unsent = DropGuard::new(move || {
                    if let Some(shared) = weak.upgrade() {
                        Bridge { shared }.init_unsent(id);
                    }
                });
                if !self.write(&msg).await {
                    drop(unsent);
                    self.state().sessions.remove(&sid);
                    return plain(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The server is not running.",
                    );
                }
                unsent.disarm();
                self.post_guard(id)
            }
            None => DropGuard::new(|| {}),
        };
        let r = self.respond(sink, stream, guard);
        self.finish(r, Some(&sid)).await
    }

    /// The first `initialize` never reached the child: forget it, and tell
    /// whoever queued behind it.
    fn init_unsent(&self, id: u64) {
        let mut st = self.state();
        if st.pending.remove(&id).is_none() {
            return;
        }
        if let Init::InFlight { waiters } = std::mem::replace(&mut st.init, Init::None) {
            for (wid, sink) in waiters {
                sink.send(&stopped_error(&wid));
                sink.close();
            }
        }
    }

    async fn forward_request(
        &self,
        owner: Owner,
        mut msg: Value,
        sse: bool,
        stateless: bool,
    ) -> Response<Body> {
        let (sink, stream) = Sink::new(self.cfg().post_budget, sse);
        let id = {
            let mut st = self.state();
            if st.closed {
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server is not running.",
                );
            }
            if st.pending.len() >= self.cfg().max_in_flight {
                return plain(StatusCode::SERVICE_UNAVAILABLE, "Too many requests.");
            }
            let id = st.next_id();
            let orig_id = msg["id"].take();
            msg["id"] = json!(id);
            // Two sessions may pick the same token.
            let progress = msg
                .pointer_mut("/params/_meta")
                .and_then(Value::as_object_mut)
                .and_then(|m| {
                    m.get_mut("progressToken")
                        .map(|t| std::mem::replace(t, json!(format!("b{id}"))))
                });
            let owner = match owner {
                Owner::Anon(_) => Owner::Anon(id),
                o => o,
            };
            st.pending.insert(
                id,
                Pending {
                    owner,
                    orig_id,
                    sink: sink.clone(),
                    progress,
                    stateless,
                    init: false,
                },
            );
            id
        };
        // Only once the child has it does a dropped stream mean "abandoned"
        // or "cancelled"; before that the entry just goes.
        let unsent = self.unsent_guard(id);
        if !self.write(&msg).await {
            drop(unsent);
            return plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "The server is not running.",
            );
        }
        unsent.disarm();
        let guard = self.post_guard(id);
        let r = self.respond(sink, stream, guard);
        self.finish(r, None).await
    }

    async fn client_notification(&self, owner: Owner, msg: &mut Value) {
        let forward = {
            let mut st = self.state();
            match method(msg) {
                "notifications/initialized" => {
                    let first = matches!(st.init, Init::Done(_)) && !st.initialized_sent;
                    if first {
                        st.initialized_sent = true;
                    }
                    first
                }
                "notifications/cancelled" => {
                    let target = msg.pointer("/params/requestId").cloned();
                    let found = st
                        .pending
                        .iter()
                        .find(|(_, p)| {
                            // Stateless requests cancel by closing their stream.
                            !p.init
                                && !p.stateless
                                && p.owner == owner
                                && Some(&p.orig_id) == target.as_ref()
                        })
                        .map(|(id, _)| *id);
                    let abandoned = || {
                        st.abandoned
                            .iter()
                            .position(|(o, orig, _)| *o == owner && Some(orig) == target.as_ref())
                    };
                    let id = match found {
                        Some(id) => {
                            if let Some(p) = st.pending.remove(&id) {
                                p.sink.close();
                            }
                            Some(id)
                        }
                        None => abandoned()
                            .and_then(|i| st.abandoned.remove(i))
                            .map(|(_, _, id)| id),
                    };
                    match id {
                        Some(id) => {
                            msg["params"]["requestId"] = json!(id);
                            true
                        }
                        None => false,
                    }
                }
                _ => true,
            }
        };
        if forward {
            self.write(msg).await;
        }
    }

    async fn client_response(&self, owner: &Owner, mut msg: Value) {
        let found = msg.get("id").and_then(Value::as_u64).and_then(|cid| {
            let mut st = self.state();
            // Only the client the request went to may answer it.
            match st.child_requests.get(&cid) {
                Some(r) if r.owner == *owner => st.child_requests.remove(&cid),
                _ => None,
            }
        });
        match found {
            Some(r) => {
                msg["id"] = r.child_id;
                self.write(&msg).await;
            }
            None => tracing::debug!("dropping a response to an unknown server request"),
        }
    }

    fn session_of(&self, req: &Request<Bytes>) -> Result<String, Box<Response<Body>>> {
        match header_str(req, SESSION_HEADER) {
            None => Err(Box::new(rpc_error(
                StatusCode::BAD_REQUEST,
                -32600,
                "Bad Request: missing Mcp-Session-Id",
            ))),
            Some(sid) if self.state().touch(self.cfg(), sid) => Ok(sid.to_owned()),
            Some(_) => Err(Box::new(rpc_error(
                StatusCode::NOT_FOUND,
                -32001,
                "Session not found",
            ))),
        }
    }

    fn get(&self, req: &Request<Bytes>) -> Response<Body> {
        let sid = match self.session_of(req) {
            Ok(s) => s,
            Err(r) => return *r,
        };
        if !accepts_sse(req) {
            return plain(
                StatusCode::NOT_ACCEPTABLE,
                "Accept must include text/event-stream.",
            );
        }
        let (sink, stream) = Sink::new(self.cfg().get_budget, true);
        {
            let mut st = self.state();
            let Some(s) = st.sessions.get_mut(&sid) else {
                return rpc_error(StatusCode::NOT_FOUND, -32001, "Session not found");
            };
            if let Some(old) = s.get.replace(sink.clone()) {
                old.close();
            }
        }
        let weak = Arc::downgrade(&self.shared);
        let mine = sink.clone();
        let guard = DropGuard::new(move || {
            let Some(shared) = weak.upgrade() else { return };
            let b = Bridge { shared };
            let mut st = b.state();
            if let Some(s) = st.sessions.get_mut(&sid)
                && s.get.as_ref().is_some_and(|g| g.same(&mine))
            {
                s.get = None;
                s.last_seen = Instant::now();
            }
            let dead = st.reap_child_requests();
            drop(st);
            b.refuse(dead);
        });
        let mut r = Response::new(Body::Sse(SseBody::new(
            stream,
            self.cfg().ping_interval,
            Some(guard),
        )));
        r.headers_mut().insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        r.headers_mut()
            .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        r
    }

    fn delete(&self, req: &Request<Bytes>) -> Response<Body> {
        let sid = match self.session_of(req) {
            Ok(s) => s,
            Err(r) => return *r,
        };
        let dead = {
            let mut st = self.state();
            if let Some(s) = st.sessions.remove(&sid)
                && let Some(g) = s.get
            {
                g.close();
            }
            st.reap_child_requests()
        };
        self.refuse(dead);
        status(StatusCode::NO_CONTENT)
    }

    // ---- child → bridge ----

    async fn read_loop<R: AsyncRead + Unpin>(self, rd: R) {
        let mut rd = BufReader::with_capacity(64 * 1024, rd);
        let mut buf = Vec::new();
        // Non-MCP output is capped and rate limited like stderr.
        let mut noise = LineGate::new();
        loop {
            match read_line(&mut rd, &mut buf, self.cfg().max_line).await {
                Ok(Line::Complete) => {
                    if buf.last() == Some(&b'\r') {
                        buf.pop();
                    }
                    if !buf.iter().all(u8::is_ascii_whitespace) {
                        self.on_child_line(&buf, &mut noise);
                    }
                }
                Ok(Line::TooLarge(n)) => {
                    self.event(BridgeEvent::Note(format!(
                        "The server sent a message too large to handle ({n} bytes); it was dropped."
                    )));
                }
                Ok(Line::Eof) | Err(_) => break,
            }
        }
        if let Some(line) = noise.finish() {
            self.event(BridgeEvent::StdoutNoise(line));
        }
        self.close();
    }

    fn on_child_line(&self, raw: &[u8], noise: &mut LineGate) {
        match serde_json::from_slice::<Value>(raw) {
            Ok(Value::Array(items)) => {
                for m in items {
                    self.dispatch(m, noise);
                }
            }
            Ok(m @ Value::Object(_)) => self.dispatch(m, noise),
            _ => self.noise(raw, noise),
        }
    }

    /// Non-MCP output, through the same cap, stripping and rate limit as stderr.
    fn noise(&self, raw: &[u8], gate: &mut LineGate) {
        for line in gate.pass(raw, false, Instant::now()) {
            self.event(BridgeEvent::StdoutNoise(line));
        }
    }

    fn dispatch(&self, msg: Value, noise: &mut LineGate) {
        match kind(&msg) {
            Kind::Response => self.child_response(msg),
            Kind::Request => self.child_request(msg),
            Kind::Notification => self.child_notification(msg),
            // JSON, but not JSON-RPC: noise like any other.
            Kind::Invalid => self.noise(msg.to_string().as_bytes(), noise),
        }
    }

    fn child_response(&self, mut msg: Value) {
        let Some(id) = msg.get("id").and_then(Value::as_u64) else {
            tracing::debug!("response with an id the bridge never sent");
            return;
        };
        let mut st = self.state();
        let Some(p) = st.pending.remove(&id) else {
            tracing::debug!(id, "response to an unknown or cancelled request");
            return;
        };
        if p.init {
            let result = msg.get("result").cloned();
            let waiters = match std::mem::replace(&mut st.init, Init::None) {
                Init::InFlight { waiters } => waiters,
                _ => Vec::new(),
            };
            if let Some(r) = result {
                st.init = Init::Done(r);
            }
            for (wid, sink) in waiters {
                let mut reply = msg.clone();
                reply["id"] = wid;
                sink.send(&reply);
                sink.close();
            }
        }
        drop(st);
        msg["id"] = p.orig_id;
        p.sink.send(&msg);
        p.sink.close();
    }

    fn child_request(&self, mut msg: Value) {
        if method(&msg) == "ping" {
            self.write_now(&json!({"jsonrpc": "2.0", "id": msg["id"], "result": {}}));
            return;
        }
        let mut st = self.state();
        let mut dead = st.reap_child_requests();
        let target = route_child_request(&st);
        let mut cancelled = None;
        let delivered = target.and_then(|(owner, sink)| {
            let cid = st.next_id();
            let child_id = std::mem::replace(&mut msg["id"], json!(cid));
            if sink.send(&msg) {
                st.child_requests.insert(
                    cid,
                    ChildRequest {
                        child_id,
                        owner,
                        sink,
                    },
                );
                Some(())
            } else {
                // The stream just went over budget: if it was a request's
                // POST stream, that request goes with it.
                if let Some(id) = st.owner_of(&sink)
                    && st.abandon(id)
                {
                    cancelled = Some(id);
                }
                msg["id"] = child_id;
                None
            }
        });
        if delivered.is_none() {
            dead.push(msg["id"].take());
        }
        dead.extend(st.reap_child_requests());
        drop(st);
        self.after_abandon(cancelled, dead);
    }

    fn child_notification(&self, mut msg: Value) {
        let mut st = self.state();
        let mut log = None;
        let mut cancelled = None;
        match method(&msg) {
            "notifications/progress" => {
                let id = msg
                    .pointer("/params/progressToken")
                    .and_then(Value::as_str)
                    .and_then(|t| t.strip_prefix('b'))
                    .and_then(|n| n.parse::<u64>().ok());
                if let Some(id) = id
                    && let Some(p) = st.pending.get(&id)
                    && p.sink.sse
                    && let Some(orig) = p.progress.clone()
                {
                    msg["params"]["progressToken"] = orig;
                    if !p.sink.send(&msg) && st.abandon(id) {
                        // Over budget or gone: the entry goes with the
                        // stream (a stateless one is cancelled).
                        cancelled = Some(id);
                    }
                }
            }
            "notifications/cancelled" => {
                let target = msg.pointer("/params/requestId").cloned();
                let cid = st
                    .child_requests
                    .iter()
                    .find(|(_, r)| Some(&r.child_id) == target.as_ref())
                    .map(|(cid, _)| *cid);
                if let Some(r) = cid.and_then(|cid| st.child_requests.remove(&cid)) {
                    msg["params"]["requestId"] = json!(cid);
                    r.sink.send(&msg);
                }
            }
            m => {
                if m == "notifications/message" {
                    let level = msg
                        .pointer("/params/level")
                        .and_then(Value::as_str)
                        .unwrap_or("info");
                    let data = match msg.pointer("/params/data") {
                        Some(Value::String(s)) => s.clone(),
                        Some(v) => v.to_string(),
                        None => String::new(),
                    };
                    log = Some(format!("{level}: {}", crate::strip_ansi(&data)));
                }
                for s in st.sessions.values() {
                    if let Some(g) = &s.get {
                        g.send(&msg);
                    }
                }
            }
        }
        st.sessions
            .values_mut()
            .filter(|s| s.get.as_ref().is_some_and(Sink::is_closed))
            .for_each(|s| s.get = None);
        let dead = st.reap_child_requests();
        drop(st);
        if let Some(l) = log {
            self.event(BridgeEvent::ServerLog(l));
        }
        self.after_abandon(cancelled, dead);
    }
}

enum SseOrJson {
    Sse(SseBody),
    Json(Stream, DropGuard),
}

/// The POST stream of the newest request when exactly one session has
/// requests in flight; else the GET stream of the most recently active
/// session. Stateless (2026) clients take server requests inside results,
/// never on a stream, so they are never picked.
fn route_child_request(st: &State) -> Option<(Owner, Sink)> {
    let live = st
        .pending
        .iter()
        .filter(|(_, p)| p.sink.sse && !p.init && !p.stateless && !p.sink.is_closed());
    let mut owner: Option<&Owner> = None;
    let mut single = true;
    let mut newest: Option<(u64, &Sink)> = None;
    for (id, p) in live {
        match owner {
            None => owner = Some(&p.owner),
            Some(o) if *o != p.owner => single = false,
            Some(_) => {}
        }
        if newest.is_none_or(|(n, _)| *id > n) {
            newest = Some((*id, &p.sink));
        }
    }
    if single && let (Some(o), Some((_, sink))) = (owner, newest) {
        return Some((o.clone(), sink.clone()));
    }
    st.sessions
        .iter()
        .filter_map(|(sid, s)| {
            s.get
                .as_ref()
                .filter(|g| !g.is_closed())
                .map(|g| (s.last_seen, sid, g))
        })
        .max_by_key(|(t, _, _)| *t)
        .map(|(_, sid, g)| (Owner::Session(sid.clone()), g.clone()))
}

async fn write_loop<W: AsyncWrite + Unpin>(
    mut wr: W,
    mut rx: mpsc::Receiver<Bytes>,
    mut input_closed: watch::Receiver<bool>,
) {
    while !*input_closed.borrow_and_update() {
        tokio::select! {
            l = rx.recv() => match l {
                Some(l) => {
                    if wr.write_all(&l).await.is_err() || wr.flush().await.is_err() {
                        break;
                    }
                }
                None => break,
            },
            r = input_closed.changed() => if r.is_err() { break },
        }
    }
    let _ = wr.shutdown().await;
}

enum Line {
    Complete,
    TooLarge(usize),
    Eof,
}

/// One `\n`-terminated line into `buf` (without the `\n`). A line longer
/// than `cap` is skipped up to its end. A last line without `\n` counts.
async fn read_line<R: AsyncRead + Unpin>(
    rd: &mut BufReader<R>,
    buf: &mut Vec<u8>,
    cap: usize,
) -> std::io::Result<Line> {
    buf.clear();
    let mut dropped: Option<usize> = None;
    loop {
        let avail = rd.fill_buf().await?;
        if avail.is_empty() {
            return Ok(match dropped {
                Some(n) => Line::TooLarge(n),
                None if buf.is_empty() => Line::Eof,
                None => Line::Complete,
            });
        }
        match avail.iter().position(|b| *b == b'\n') {
            Some(i) => {
                let res = match &mut dropped {
                    Some(n) => {
                        *n += i;
                        Line::TooLarge(*n)
                    }
                    None if buf.len() + i > cap => Line::TooLarge(buf.len() + i),
                    None => {
                        buf.extend_from_slice(&avail[..i]);
                        Line::Complete
                    }
                };
                rd.consume(i + 1);
                if matches!(res, Line::TooLarge(_)) {
                    buf.clear();
                }
                return Ok(res);
            }
            None => {
                let n = avail.len();
                match &mut dropped {
                    Some(d) => *d += n,
                    None if buf.len() + n > cap => {
                        dropped = Some(buf.len() + n);
                        buf.clear();
                    }
                    None => buf.extend_from_slice(avail),
                }
                rd.consume(n);
            }
        }
    }
}

#[cfg(test)]
mod tests;
