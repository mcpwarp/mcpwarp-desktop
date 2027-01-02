//! The pipe layer: one stdio MCP server over a byte pair, shared by every
//! client. The server is served as one MCP version, decided by its answer to
//! the first `initialize` (a client's, or the bridge's own when a 2026 client
//! comes first) or by the setting: v2 (protocol 2026-07-28) serves 2026
//! clients only, v1 serves 2025 clients only. Client ids are replaced with the
//! bridge's own and restored on the way back; on v1 the first `initialize`
//! is forwarded and its result replayed to later sessions. Only `id`,
//! `method`, progress tokens, cancellation ids and subscription ids are ever
//! looked at or rewritten.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{HeaderMap, Method, Request, Response, StatusCode};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, watch};

use crate::body::{Body, DropGuard, Item, Sink, SseBody, Stream};
use crate::stderr::LineGate;
use crate::{BridgeConfig, BridgeEvent, EventSink, McpVersion, random_hex};

mod era;
use era::{
    EraCtx, EraEffect, EraEvent, MODERN, PROBE_ID, Probe, Question, Verdict, error_code, protocols,
};

/// Where a 2026-07-28 request carries its protocol version.
pub(crate) const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
pub(crate) const SESSION_HEADER: &str = "mcp-session-id";
const META_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
const META_INFO: &str = "io.modelcontextprotocol/clientInfo";
/// Where a 2026 server tags messages for a `subscriptions/listen` with that
/// request's id.
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";
const STOPPED: &str = "The server stopped while handling this request.";
const LISTEN_NEEDS_SSE: &str = "subscriptions/listen is answered only as an SSE stream; Accept must include text/event-stream.";
/// Bridge ids start here (the probe's is the first, the ones handed out
/// follow it), far above the small integers a child numbers its
/// own requests with, so a child's `notifications/cancelled` can be told
/// from a bridge id by value. Fits an `i32` and a `u32`, which some SDKs
/// (rmcp before 0.7) use for request ids, and leaves about 10^9 ids.
const FIRST_ID: u64 = 1 << 30;
/// The newest protocol revision with `initialize`.
const LEGACY: &str = "2025-11-25";

fn bridge_info() -> Value {
    json!({"name": "mcpwarp-stdio-bridge", "version": env!("CARGO_PKG_VERSION")})
}

/// The 2026 envelope on the bridge's own messages to a 2026 process.
fn envelope() -> Value {
    json!({META_VERSION: MODERN, META_CAPS: {}, META_INFO: bridge_info()})
}

/// The longest client name or version the bridge's `initialize` passes on.
const CLIENT_INFO_MAX: usize = 256;

/// The params of an `initialize` in the bridge's own name.
fn plain_params() -> Value {
    json!({"protocolVersion": LEGACY, "capabilities": {}, "clientInfo": bridge_info()})
}

/// The params of the bridge's `initialize` in the name of the 2026 client
/// that sent `msg`. Nothing has checked its `_meta` yet, so only what an
/// `initialize` may carry is taken from it.
fn params_for(msg: &Value) -> Value {
    let mut params = plain_params();
    let meta = |key| msg.pointer("/params/_meta").and_then(|m| m.get(key));
    let text = |key| {
        meta(META_INFO)
            .and_then(|i| i.get(key))
            .and_then(Value::as_str)
            .filter(|t| !t.is_empty() && t.len() <= CLIENT_INFO_MAX)
    };
    if let (Some(name), Some(version)) = (text("name"), text("version")) {
        params["clientInfo"] = json!({"name": name, "version": version});
    }
    if let Some(caps) = meta(META_CAPS).and_then(Value::as_object) {
        params["capabilities"] = caps
            .iter()
            .filter(|(_, v)| v.is_object())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect();
    }
    params
}

fn initialize_message(id: u64, params: Value) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "initialize", "params": params})
}

fn probe_message() -> Value {
    json!({"jsonrpc": "2.0", "id": PROBE_ID, "method": "server/discover",
        "params": {"_meta": envelope()}})
}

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
    /// Wakes whoever waits for the verdict, to ask for it again.
    wake: watch::Sender<()>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum Owner {
    /// The bridge's own `initialize`.
    Bridge,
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
    /// A `subscriptions/listen` (always also `stateless`): open until either
    /// side ends it; the child tags its messages for it with the bridge id in
    /// `_meta`.
    listen: bool,
    init: bool,
    /// A forwarded `server/discover`.
    discover: bool,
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
    InFlight(Joined),
    Done(Value),
}

/// Who waits for the reply to the `initialize` in flight.
#[derive(Default)]
struct Joined {
    /// Later `initialize` callers: their messages, with their ids.
    waiters: Vec<(Value, Sink)>,
    /// Handshakes whose head went out (past `init_hold`) with a session
    /// before the reply; the session goes if the reply is an error. All but
    /// the one in flight are among the waiters too.
    provisional: Vec<Provisional>,
}

/// One `initialize` caller, for handing out a provisional session.
struct Handshake {
    generation: u64,
    /// The client's message, with the client's id.
    msg: Value,
    sink: Sink,
}

struct Provisional {
    sid: String,
    /// As in [`Handshake`], for the error if there is no session after all.
    msg: Value,
    sink: Sink,
}

impl Provisional {
    /// Ends the stream with `msg`, unless it has ended.
    fn end(self, msg: &Value) {
        self.sink.send(msg);
        self.sink.close();
    }
}

struct State {
    closed: bool,
    /// The last id handed out; starts at [`PROBE_ID`], so the next one is
    /// the first past it.
    next_id: u64,
    sessions: HashMap<String, Session>,
    pending: HashMap<u64, Pending>,
    child_requests: HashMap<u64, ChildRequest>,
    /// `(owner, client id, bridge id)`, oldest first.
    abandoned: VecDeque<(Owner, Value, u64)>,
    init: Init,
    /// Counts handshakes forwarded, so a provisional session cannot join
    /// a later one than it was handed out for.
    init_gen: u64,
    initialized_sent: bool,
    probe: Probe,
    /// The version last reported.
    version: Option<McpVersion>,
    /// The first question the bridge has not asked.
    next_question: Option<Question>,
    /// What [`Question::Initialize`] is asked with.
    client_params: Value,
    /// Clients (by `clientInfo` name, `None` for no name) already noted for
    /// each [`Noted`] kind of refusal.
    noted: HashSet<(Noted, Option<String>)>,
}

/// The refusals that are logged, once per client name.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Noted {
    /// An `initialize` that carried the 2026 envelope, to an MCP v1 process.
    EnvelopedInitialize,
    /// An `initialize` to an MCP v2 process.
    InitializeOnV2,
    /// A 2026 request to an MCP v1 process.
    RequestOnV1,
}

/// Clients remembered by [`State::noted`]; once full, no new client is noted.
const NOTED_CLIENTS_CAP: usize = 16;
/// How much of a client's name a note keeps.
const NOTED_NAME_MAX: usize = 64;
const ENVELOPED_INITIALIZE: &str =
    "An initialize request must not carry the 2026-07-28 request metadata.";
const LEGACY_REFUSAL: &str = "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests.";

/// What an MCP v2 process says when a client speaks MCP v1.
fn v2_initialize_text(supported: &[String]) -> String {
    format!(
        "This server speaks {} and does not accept the older MCP v1 initialize handshake.",
        protocols(supported)
    )
}

fn v2_request_text(supported: &[String]) -> String {
    format!(
        "This server speaks {} and does not accept older MCP v1 requests.",
        protocols(supported)
    )
}

fn v2_no_sessions_text(supported: &[String]) -> String {
    format!(
        "This server speaks {}, which has no sessions and no GET stream.",
        protocols(supported)
    )
}

fn v2_refused_client_note(supported: &[String]) -> String {
    format!(
        "uses MCP v1 and was refused: this server speaks {}.",
        protocols(supported)
    )
}

const V1_REFUSED_CLIENT_NOTE: &str = "sent an MCP v2 request and was refused: this server is served as MCP v1 (protocol 2025-11-25 and earlier).";
/// Added unless the setting chose v1.
const V1_REFUSED_CLIENT_HINT: &str = " If the client cannot connect with v1 and the server supports v2, set its MCP version to v2 in Settings.";

/// The bridge's own refusal of 2025 traffic on an MCP v2 process.
enum Refusal {
    /// An `initialize`: `requested` is its `protocolVersion`, or `""`.
    Initialize {
        supported: Vec<String>,
        requested: String,
    },
    /// Any other POST.
    Other { supported: Vec<String> },
}

impl Refusal {
    /// The JSON-RPC error for a message with client id `id`; a notification
    /// has none.
    fn message(&self, id: Option<&Value>) -> Value {
        let (code, message, data) = match self {
            Refusal::Initialize {
                supported,
                requested,
            } => (
                -32022,
                v2_initialize_text(supported),
                json!({"supported": supported, "requested": requested}),
            ),
            Refusal::Other { supported } => (
                -32600,
                v2_request_text(supported),
                json!({"supported": supported}),
            ),
        };
        refusal_message(id, json!({"code": code, "message": message, "data": data}))
    }

    /// [`message`](Self::message) as a 400.
    fn response(&self, id: Option<&Value>) -> Response<Body> {
        json_response(StatusCode::BAD_REQUEST, &self.message(id))
    }
}

/// A JSON-RPC `error` answering client id `id`; for a notification, which has
/// none, it has no `id` member.
fn refusal_message(id: Option<&Value>, error: Value) -> Value {
    let mut body = json!({"jsonrpc": "2.0", "error": error});
    if let Some(id) = id {
        body["id"] = id.clone();
    }
    body
}

fn with_session(mut r: Response<Body>, sid: &str) -> Response<Body> {
    if let Ok(v) = HeaderValue::from_str(sid) {
        r.headers_mut().insert(SESSION_HEADER, v);
    }
    r
}

impl State {
    /// Runs one era event under the caller's lock. A version is left in the
    /// effects only if it differs from the last one reported.
    fn era_step(&mut self, cfg: &BridgeConfig, ev: EraEvent) -> Vec<EraEffect> {
        let ctx = EraCtx {
            closed: self.closed,
            probe_timeout: cfg.probe_timeout,
            init_in_flight: matches!(self.init, Init::InFlight(_)),
            next: self.next_question,
        };
        let mut effects = era::step(&mut self.probe, ev, &ctx);
        effects.retain(|e| match e {
            EraEffect::Version(v) => self.version.replace(*v) != Some(*v),
            _ => true,
        });
        effects
    }

    /// Puts a new `initialize` in flight, the bridge's own if there is no
    /// `client_id`; the caller writes it under the id returned.
    fn start_init(&mut self, client_id: Option<Value>, sink: Sink) -> u64 {
        self.init_gen += 1;
        self.put_init(client_id, sink, Joined::default())
    }

    /// The same for an `initialize` that `joined` wait for already.
    fn put_init(&mut self, client_id: Option<Value>, sink: Sink, joined: Joined) -> u64 {
        let id = self.next_id();
        let (owner, orig_id) = match client_id {
            Some(client_id) => (Owner::Anon(id), client_id),
            None => (Owner::Bridge, Value::Null),
        };
        self.pending.insert(
            id,
            Pending {
                owner,
                orig_id,
                sink,
                progress: None,
                stateless: false,
                listen: false,
                init: true,
                discover: false,
            },
        );
        self.init = Init::InFlight(joined);
        id
    }

    /// The versions the process speaks, if the verdict is MCP v2 and 2025
    /// traffic (a POST, GET, DELETE or any other method) is therefore
    /// refused.
    fn v2_supported(&mut self, cfg: &BridgeConfig) -> Option<Vec<String>> {
        self.era_step(cfg, EraEvent::Traffic2025)
            .into_iter()
            .find_map(|effect| match effect {
                EraEffect::Refuse2025 { supported } => Some(supported),
                _ => None,
            })
    }

    /// The child of a process set to MCP v2 has shown it does not speak it.
    fn v2_refuted(&self) -> bool {
        matches!(
            self.probe,
            Probe::Forced {
                verdict: Verdict::Modern { .. },
                refuted: true
            }
        )
    }

    /// `true` the first time `name` is noted for `kind`, as long as the table
    /// of clients has room.
    fn first_note(&mut self, kind: Noted, name: Option<String>) -> bool {
        self.noted.len() < NOTED_CLIENTS_CAP && self.noted.insert((kind, name))
    }

    /// Forgets a request nobody reads any more, so it doesn't hold an
    /// in-flight slot until the child answers. The handshake stays: its
    /// result is still cached for everyone else. Returns the id to cancel for
    /// a stateless request: its stream closing is a cancellation, which the
    /// caller sends to the child (outside the lock), unless it was a
    /// `server/discover`.
    fn abandon(&mut self, id: u64) -> Option<u64> {
        let p = self.pending.get(&id)?;
        p.sink.close();
        if p.init {
            return None;
        }
        let p = self.pending.remove(&id)?;
        if p.stateless {
            // A discover costs the child nothing worth cancelling.
            return (!p.discover).then_some(id);
        }
        if self.abandoned.len() == ABANDONED_CAP {
            self.abandoned.pop_front();
        }
        self.abandoned.push_back((p.owner, p.orig_id, id));
        None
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

    /// Open `subscriptions/listen` streams.
    fn open_listens(&self) -> usize {
        self.pending.values().filter(|p| p.listen).count()
    }

    /// Requests waiting on the child, listens apart.
    fn requests_in_flight(&self) -> usize {
        self.pending.values().filter(|p| !p.listen).count()
    }

    fn drop_session(&mut self, sid: &str) {
        if let Some(s) = self.sessions.remove(sid)
            && let Some(g) = s.get
        {
            g.close();
        }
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

/// `v` as a bridge id: an integer, or a float with exactly that integer
/// value (a child that echoes the tag through a double). Never a string.
fn as_bridge_id(v: &Value) -> Option<u64> {
    v.as_u64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && (0.0..9_007_199_254_740_992.0).contains(f))
            .map(|f| f as u64)
    })
}

fn method(msg: &Value) -> &str {
    msg.get("method").and_then(Value::as_str).unwrap_or("")
}

fn has_meta_version(msg: &Value) -> bool {
    msg.pointer("/params/_meta")
        .and_then(|m| m.get(META_VERSION))
        .is_some_and(Value::is_string)
}

/// The name of the 2026 client that sent `msg`.
fn meta_client_name(msg: &Value) -> Option<&str> {
    msg.pointer("/params/_meta")?
        .get(META_INFO)?
        .get("name")?
        .as_str()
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

/// An HTTP error whose body is a JSON-RPC error with `"id": null`.
fn rpc_error(status: StatusCode, code: i64, msg: &str) -> Response<Body> {
    json_response(
        status,
        &json!({"jsonrpc": "2.0", "id": null, "error": {"code": code, "message": msg}}),
    )
}

enum Held {
    Msg(Bytes),
    Ended,
    TimedOut,
}

/// The next message on `stream`, waiting at most `bound` (`None`: no limit).
async fn hold(stream: &mut Stream, bound: Option<Duration>) -> Held {
    let item = match bound {
        Some(d) => match tokio::time::timeout(d, stream.recv_item()).await {
            Ok(item) => item,
            Err(_) => return Held::TimedOut,
        },
        None => stream.recv_item().await,
    };
    match item {
        Some(Item::Msg(b)) => Held::Msg(b),
        Some(Item::End) | None => Held::Ended,
    }
}

/// 400 or 404 for the errors a 2026 HTTP server reports by status; else 200.
fn mapped_status(msg: &[u8]) -> StatusCode {
    let Ok(msg) = serde_json::from_slice::<Value>(msg) else {
        return StatusCode::OK;
    };
    if msg.get("id").is_none() {
        return StatusCode::OK;
    }
    match msg.pointer("/error/code").and_then(error_code) {
        Some(-32022..=-32020) => StatusCode::BAD_REQUEST,
        Some(-32601) => StatusCode::NOT_FOUND,
        _ => StatusCode::OK,
    }
}

fn sse_response(body: SseBody) -> Response<Body> {
    let mut r = Response::new(Body::Sse(body));
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    r.headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    r
}

fn json_response(status: StatusCode, body: &Value) -> Response<Body> {
    json_bytes_response(status, body.to_string())
}

fn json_bytes_response(status: StatusCode, body: impl Into<Bytes>) -> Response<Body> {
    let mut r = Response::new(Body::bytes(body));
    *r.status_mut() = status;
    r.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    r
}

/// 400 with a JSON-RPC error for `msg`, which the bridge refused itself.
fn rpc_error_for(msg: &Value, code: i64, message: &str) -> Response<Body> {
    let error = json!({"code": code, "message": message});
    json_response(
        StatusCode::BAD_REQUEST,
        &refusal_message(msg.get("id"), error),
    )
}

/// The value `Mcp-Name` carries: plain, or `=?base64?...?=` when the client
/// had to encode it. `None` if it is encoded wrongly.
fn decode_header_value(raw: &str) -> Option<String> {
    use base64::Engine;
    match raw
        .strip_prefix("=?base64?")
        .and_then(|r| r.strip_suffix("?="))
    {
        Some(b64) => {
            let bytes = base64::engine::general_purpose::STANDARD.decode(b64).ok()?;
            String::from_utf8(bytes).ok()
        }
        None => Some(raw.to_owned()),
    }
}

/// The mirrored-header rules of 2026-07-28 Streamable HTTP; `Err` is the
/// HeaderMismatch message.
fn check_headers(headers: &HeaderMap, msg: &Value) -> Result<(), String> {
    let text = |name: &str, label: &str| -> Result<String, String> {
        let v = headers
            .get(name)
            .ok_or_else(|| format!("Header mismatch: {label} header is missing"))?;
        v.to_str()
            .map(str::to_owned)
            .map_err(|_| format!("Header mismatch: {label} header value is not valid"))
    };
    let mismatch = |label: &str, h: &str, b: &str| {
        format!("Header mismatch: {label} header value '{h}' does not match body value '{b}'")
    };
    let version = msg
        .pointer("/params/_meta")
        .and_then(|m| m.get(META_VERSION))
        .and_then(Value::as_str)
        .unwrap_or("");
    let h = text("mcp-protocol-version", "MCP-Protocol-Version")?;
    if h != version {
        return Err(mismatch("MCP-Protocol-Version", &h, version));
    }
    let m = method(msg);
    let h = text("mcp-method", "Mcp-Method")?;
    if h != m {
        return Err(mismatch("Mcp-Method", &h, m));
    }
    let key = match m {
        "tools/call" | "prompts/get" => "name",
        "resources/read" => "uri",
        _ => return Ok(()),
    };
    // A body without it is malformed; the child will say so.
    let Some(body) = msg
        .pointer("/params")
        .and_then(|p| p.get(key))
        .and_then(Value::as_str)
    else {
        return Ok(());
    };
    let raw = text("mcp-name", "Mcp-Name")?;
    let h = decode_header_value(&raw)
        .ok_or_else(|| "Header mismatch: Mcp-Name header value is not valid".to_owned())?;
    if h != body {
        return Err(mismatch("Mcp-Name", &h, body));
    }
    Ok(())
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
        "params": {"requestId": id, "reason": "The client closed the stream.",
            "_meta": envelope()}})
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
    /// Nothing is written to the child before a client's first message. On
    /// [`crate::VersionChoice::Automatic`] that one starts finding out which
    /// MCP version to serve; otherwise the setting decides it, reported at
    /// once.
    /// It closes itself when `rd` ends or a write to `wr` fails.
    pub fn new<R, W>(rd: R, wr: W, cfg: BridgeConfig, events: EventSink) -> Self
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (writer, rx) = mpsc::channel(cfg.stdin_queue.max(1));
        let probe = era::start(cfg.mcp_version);
        let version = match &probe {
            Probe::Forced { verdict, .. } => Some(verdict.version()),
            _ => None,
        };
        let shared = Arc::new(Shared {
            cfg,
            state: Mutex::new(State {
                closed: false,
                next_id: PROBE_ID,
                sessions: HashMap::new(),
                pending: HashMap::new(),
                child_requests: HashMap::new(),
                abandoned: VecDeque::new(),
                init: Init::None,
                init_gen: 0,
                initialized_sent: false,
                probe,
                version,
                next_question: Some(Question::Initialize),
                client_params: Value::Null,
                noted: HashSet::new(),
            }),
            writer,
            overflow: AtomicUsize::new(0),
            events,
            closed: watch::Sender::new(false),
            input_closed: watch::Sender::new(false),
            wake: watch::Sender::new(()),
        });
        tokio::spawn(write_loop(
            wr,
            rx,
            shared.input_closed.subscribe(),
            Arc::downgrade(&shared),
        ));
        if let Some(v) = version {
            (shared.events)(BridgeEvent::McpVersion(v));
        }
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

    /// Ends everything: in-flight requests get an error (listens just end),
    /// GET streams close, sessions and the handshake cache are dropped.
    /// Idempotent.
    pub fn close(&self) {
        let mut st = self.state();
        if st.closed {
            return;
        }
        st.closed = true;
        self.stop_init(&mut st);
        for (_, p) in st.pending.drain() {
            // An `initialize` handler that still holds its head sees the
            // stream end and says so itself; a listen just ends, as a
            // subscription does when its transport closes.
            if !p.init && !p.listen {
                p.sink.send(&stopped_error(&p.orig_id));
            }
            p.sink.close();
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
                let allow = if self.state().v2_supported(self.cfg()).is_some() {
                    "POST"
                } else {
                    "GET, POST, DELETE"
                };
                let mut r = plain(StatusCode::METHOD_NOT_ALLOWED, "Method not allowed.");
                r.headers_mut()
                    .insert(header::ALLOW, HeaderValue::from_static(allow));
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
        // 2026-07-28 has no sessions: a session header on such a message is
        // ignored.
        let modern = has_meta_version(&msg);
        if !modern {
            let supported = self.state().v2_supported(self.cfg());
            if let Some(supported) = supported {
                if matches!(kind, Kind::Invalid) {
                    return rpc_error(StatusCode::BAD_REQUEST, -32600, "Invalid Request");
                }
                return Refusal::Other { supported }.response(msg.get("id"));
            }
        }
        let owner = if modern {
            Owner::Anon(0)
        } else {
            match header_str(&req, SESSION_HEADER) {
                Some(sid) => {
                    if !self.state().touch(self.cfg(), sid) {
                        return rpc_error(StatusCode::NOT_FOUND, -32001, "Session not found");
                    }
                    Owner::Session(sid.to_owned())
                }
                None => {
                    return rpc_error(
                        StatusCode::BAD_REQUEST,
                        -32600,
                        "Bad Request: missing Mcp-Session-Id",
                    );
                }
            }
        };
        match kind {
            Kind::Request if modern => self.modern_request(msg, sse, req.headers()).await,
            Kind::Request => self.forward_request(owner, msg, sse, false, false).await,
            Kind::Notification if modern => match self.await_verdict(&msg).await {
                Err(r) => *r,
                Ok(Verdict::Legacy) => rpc_error_for(&msg, -32600, LEGACY_REFUSAL),
                Ok(Verdict::Modern { .. }) => {
                    self.client_notification(owner, &mut msg).await;
                    status(StatusCode::ACCEPTED)
                }
            },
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

    /// Logs `what` about a refused client, the first time for each client
    /// name and kind.
    fn note_refused_client(&self, kind: Noted, name: Option<&str>, what: &str) {
        let name = name.map(|n| n.chars().take(NOTED_NAME_MAX).collect::<String>());
        if !self.state().first_note(kind, name.clone()) {
            return;
        }
        let who = match name {
            Some(n) => format!("The client {n:?}"),
            None => "A client".to_owned(),
        };
        self.event(BridgeEvent::Note(format!("{who} {what}")));
    }

    /// 400 for an `initialize` that carries the 2026 envelope, which never
    /// reaches the MCP v1 child; the first such one per client is noted.
    fn refuse_enveloped_initialize(&self, msg: &Value) -> Response<Body> {
        self.note_refused_client(
            Noted::EnvelopedInitialize,
            meta_client_name(msg),
            "sent an initialize request with the 2026-07-28 request metadata; it was refused and not forwarded.",
        );
        rpc_error_for(msg, -32600, ENVELOPED_INITIALIZE)
    }

    /// The bridge's refusal of an `initialize` to an MCP v2 process; the first
    /// such one per client is noted, unless the process is set to MCP v2 and
    /// its child has shown it does not speak it.
    fn refuse_initialize(&self, msg: &Value, supported: Vec<String>) -> Refusal {
        let name = msg
            .pointer("/params/clientInfo/name")
            .and_then(Value::as_str);
        let refuted = self.state().v2_refuted();
        if !refuted {
            self.note_refused_client(
                Noted::InitializeOnV2,
                name,
                &v2_refused_client_note(&supported),
            );
        }
        let requested = msg
            .pointer("/params/protocolVersion")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_owned();
        Refusal::Initialize {
            supported,
            requested,
        }
    }

    /// A 2026-07-28 request: forwarded only to a child known to speak it,
    /// and only if its headers and `_meta` are what the spec requires, which
    /// the child behind the bridge cannot see (stdio has no headers).
    async fn modern_request(&self, msg: Value, sse: bool, headers: &HeaderMap) -> Response<Body> {
        match self.await_verdict(&msg).await {
            Err(r) => *r,
            Ok(Verdict::Legacy) => self.refuse_modern_request(&msg),
            Ok(Verdict::Modern { .. }) => {
                if let Err(m) = check_headers(headers, &msg) {
                    return rpc_error_for(&msg, -32020, &m);
                }
                let caps = msg.pointer("/params/_meta").and_then(|m| m.get(META_CAPS));
                if !caps.is_some_and(Value::is_object) {
                    let m = format!("Missing {META_CAPS} in _meta");
                    return rpc_error_for(&msg, -32602, &m);
                }
                let listen = method(&msg) == "subscriptions/listen";
                if listen && !sse {
                    let mut r = rpc_error_for(&msg, -32600, LISTEN_NEEDS_SSE);
                    *r.status_mut() = StatusCode::NOT_ACCEPTABLE;
                    return r;
                }
                self.forward_request(Owner::Anon(0), msg, sse, true, listen)
                    .await
            }
        }
    }

    /// 400 with an error no 2026 server would send, so a client that can
    /// fall back to `initialize` does; the first such request per client is
    /// noted.
    fn refuse_modern_request(&self, msg: &Value) -> Response<Body> {
        let hint = match self.state().probe {
            Probe::Forced { .. } => "",
            _ => V1_REFUSED_CLIENT_HINT,
        };
        self.note_refused_client(
            Noted::RequestOnV1,
            meta_client_name(msg),
            &format!("{V1_REFUSED_CLIENT_NOTE}{hint}"),
        );
        rpc_error_for(msg, -32600, LEGACY_REFUSAL)
    }

    /// This child's verdict for the 2026 message `msg`. If there is none yet,
    /// waits for the answer to the `initialize` in flight, or to one the
    /// bridge sends itself.
    async fn await_verdict(&self, msg: &Value) -> Result<Verdict, Box<Response<Body>>> {
        loop {
            let (effects, woken) = {
                let mut st = self.state();
                let effects = st.era_step(self.cfg(), EraEvent::NeedVerdict);
                if effects.contains(&EraEffect::StartDeadline) {
                    st.client_params = params_for(msg);
                }
                self.ask(&mut st, &effects);
                (effects, self.shared.wake.subscribe())
            };
            match effects.first() {
                Some(EraEffect::Answer(verdict)) => return Ok(verdict.clone()),
                Some(EraEffect::Unavailable) => {
                    return Err(Box::new(plain(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The server is not running.",
                    )));
                }
                _ => self.after_era(effects),
            }
            self.woken(woken).await;
        }
    }

    /// Writes the question among `effects`, if there is one.
    fn ask(&self, st: &mut State, effects: &[EraEffect]) {
        let Some(question) = effects.iter().find_map(|e| match e {
            EraEffect::Ask(question) => Some(*question),
            _ => None,
        }) else {
            return;
        };
        let params = match question {
            Question::Initialize => std::mem::take(&mut st.client_params),
            Question::PlainInitialize => plain_params(),
            Question::Discover => {
                st.next_question = None;
                self.send_later(vec![probe_message()]);
                return;
            }
        };
        st.next_question = Some(if params == plain_params() {
            Question::Discover
        } else {
            Question::PlainInitialize
        });
        // Nobody reads the reply: it is for the era and the cache.
        let (sink, _) = Sink::new(self.cfg().post_budget, false);
        let id = st.start_init(None, sink);
        self.send_later(vec![initialize_message(id, params)]);
    }

    /// Waits for a wake-up since `rx` was subscribed, or for the bridge to
    /// close.
    async fn woken(&self, mut rx: watch::Receiver<()>) {
        tokio::select! {
            _ = rx.changed() => {}
            () = self.closed() => {}
        }
    }

    fn start_deadline(&self) {
        let deadline = tokio::time::Instant::now() + self.cfg().probe_timeout;
        let weak = Arc::downgrade(&self.shared);
        tokio::spawn(async move {
            tokio::time::sleep_until(deadline).await;
            if let Some(shared) = weak.upgrade() {
                Bridge { shared }.deadline_passed();
            }
        });
    }

    fn deadline_passed(&self) {
        let effects = self.state().era_step(self.cfg(), EraEvent::ProbeDeadline);
        self.after_era(effects);
    }

    /// Carries out what `step` left for after the lock, in order. The caller
    /// has already acted on the answers, waits and refusals, and sent what
    /// there was to ask or forward.
    fn after_era(&self, effects: Vec<EraEffect>) {
        for effect in effects {
            match effect {
                EraEffect::Wake => {
                    self.shared.wake.send_replace(());
                }
                EraEffect::StartDeadline => self.start_deadline(),
                EraEffect::Note(n) => self.event(BridgeEvent::Note(n.text())),
                EraEffect::Version(v) => self.event(BridgeEvent::McpVersion(v)),
                _ => {}
            }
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

    async fn finish(&self, r: SseOrJson) -> Response<Body> {
        match r {
            SseOrJson::Sse(body) => sse_response(body),
            SseOrJson::Json(mut stream, guard) => {
                let msg = stream.next().await;
                drop(guard);
                match msg {
                    Some(b) => json_bytes_response(StatusCode::OK, b),
                    None => plain(StatusCode::BAD_GATEWAY, "The server sent no response."),
                }
            }
        }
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
        self.after_abandon(cancel, dead);
    }

    /// Sends what [`State::abandon`] and a reap left to tell the child.
    fn after_abandon(&self, cancelled: Option<u64>, dead: Vec<Value>) {
        let mut msgs: Vec<Value> = cancelled.into_iter().map(cancellation).collect();
        msgs.extend(dead.into_iter().map(refusal));
        self.send_later(msgs);
    }

    /// A new session, evicting the idlest ones past `max_sessions`.
    fn mint_session(&self, st: &mut State) -> String {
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
        let sid = random_hex();
        st.sessions.insert(
            sid.clone(),
            Session {
                last_seen: now,
                get: None,
            },
        );
        sid
    }

    /// 200 with a session handed out before the child has replied; it goes
    /// again if the reply is an error. `Err` gives the stream and guard back
    /// when this handshake is no longer the one in flight: its reply came
    /// meanwhile, or it stopped.
    fn commit_provisional(
        &self,
        handshake: &Handshake,
        stream: Stream,
        guard: DropGuard,
    ) -> Result<Response<Body>, (Stream, DropGuard)> {
        let mut st = self.state();
        if !matches!(st.init, Init::InFlight(_)) || st.init_gen != handshake.generation {
            return Err((stream, guard));
        }
        let sid = self.mint_session(&mut st);
        if let Init::InFlight(joined) = &mut st.init {
            joined.provisional.push(Provisional {
                sid: sid.clone(),
                msg: handshake.msg.clone(),
                sink: handshake.sink.clone(),
            });
        }
        drop(st);
        Ok(with_session(
            sse_response(self.sse_body(stream, guard)),
            &sid,
        ))
    }

    async fn initialize(&self, msg: Value, sse: bool) -> Response<Body> {
        // The clock of `init_hold` starts here: a backed-up stdin must not
        // push the head past the relay's own limit.
        let init_deadline = tokio::time::Instant::now() + self.cfg().init_hold;
        // Never forwarded, so it cannot be what the child is asked with.
        if has_meta_version(&msg) {
            match self.await_verdict(&msg).await {
                Err(r) => return *r,
                Ok(Verdict::Legacy) => return self.refuse_enveloped_initialize(&msg),
                Ok(Verdict::Modern { .. }) => {}
            }
        }
        let (sink, mut stream) = Sink::new(self.cfg().post_budget, sse);
        let (generation, forward_id) = loop {
            let woken = {
                let mut st = self.state();
                if st.closed {
                    return plain(
                        StatusCode::SERVICE_UNAVAILABLE,
                        "The server is not running.",
                    );
                }
                let effect = st
                    .era_step(self.cfg(), EraEvent::Initialize)
                    .into_iter()
                    .next();
                match effect {
                    Some(EraEffect::Refuse2025 { supported }) => {
                        drop(st);
                        return self
                            .refuse_initialize(&msg, supported)
                            .response(Some(&msg["id"]));
                    }
                    Some(_) => self.shared.wake.subscribe(),
                    None => {
                        let mut forward_id = None;
                        match &mut st.init {
                            Init::Done(result) => {
                                sink.send(
                                    &json!({"jsonrpc": "2.0", "id": msg["id"], "result": result}),
                                );
                                sink.close();
                            }
                            Init::InFlight(joined) => {
                                joined.waiters.retain(|(_, s)| !s.is_closed());
                                joined.waiters.push((msg.clone(), sink.clone()));
                            }
                            Init::None => {
                                if st.requests_in_flight() >= self.cfg().max_in_flight {
                                    return plain(
                                        StatusCode::SERVICE_UNAVAILABLE,
                                        "Too many requests.",
                                    );
                                }
                                forward_id =
                                    Some(st.start_init(Some(msg["id"].clone()), sink.clone()));
                            }
                        }
                        break (st.init_gen, forward_id);
                    }
                }
            };
            self.woken(woken).await;
        };
        let handshake = Handshake {
            generation,
            msg,
            sink,
        };
        let mut guard = match forward_id {
            Some(id) => {
                let mut msg = handshake.msg.clone();
                msg["id"] = json!(id);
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

        let left = init_deadline.saturating_duration_since(tokio::time::Instant::now());
        let mut held = hold(&mut stream, sse.then_some(left)).await;
        if matches!(held, Held::TimedOut) {
            match self.commit_provisional(&handshake, stream, guard) {
                Ok(r) => return r,
                // No longer in flight: the reply is queued, or the stream
                // has ended.
                Err((s, g)) => (stream, guard) = (s, g),
            }
            held = hold(&mut stream, None).await;
        }
        let Held::Msg(b) = held else {
            // The child stopped, or took the `initialize` as MCP v2.
            let supported = {
                let mut st = self.state();
                if st.closed {
                    None
                } else {
                    st.v2_supported(self.cfg())
                }
            };
            return match supported {
                Some(supported) => self
                    .refuse_initialize(&handshake.msg, supported)
                    .response(Some(&handshake.msg["id"])),
                None => plain(StatusCode::SERVICE_UNAVAILABLE, STOPPED),
            };
        };
        let reply: Value = serde_json::from_slice(&b).unwrap_or(Value::Null);
        if reply.get("result").is_some() {
            let sid = self.mint_session(&mut self.state());
            let r = if sse {
                sse_response(self.sse_body(stream, guard).with_first(b))
            } else {
                drop(guard);
                json_bytes_response(StatusCode::OK, b)
            };
            return with_session(r, &sid);
        }
        // Rejected, and the child's error goes out as it is.
        drop(guard);
        json_bytes_response(StatusCode::BAD_REQUEST, b)
    }

    /// The child will not reply to the handshake in flight. Handlers still
    /// holding their head see the stream end and answer 503; those whose
    /// head is out get an error event and lose their provisional session.
    fn stop_init(&self, st: &mut State) {
        let Init::InFlight(Joined {
            waiters,
            provisional,
        }) = std::mem::replace(&mut st.init, Init::None)
        else {
            return;
        };
        for p in provisional {
            st.drop_session(&p.sid);
            let error = stopped_error(&p.msg["id"]);
            p.end(&error);
        }
        for (_, sink) in waiters {
            sink.close();
        }
    }

    /// The first `initialize` never reached the child: forget it, and tell
    /// whoever queued behind it.
    fn init_unsent(&self, id: u64) {
        let mut st = self.state();
        if st.pending.remove(&id).is_none() {
            return;
        }
        self.stop_init(&mut st);
        let effects = st.era_step(self.cfg(), EraEvent::InitUnsent);
        self.ask(&mut st, &effects);
        drop(st);
        self.after_era(effects);
    }

    async fn forward_request(
        &self,
        owner: Owner,
        mut msg: Value,
        sse: bool,
        stateless: bool,
        listen: bool,
    ) -> Response<Body> {
        let budget = if listen {
            self.cfg().get_budget
        } else {
            self.cfg().post_budget
        };
        let (sink, stream) = Sink::new(budget, sse);
        let id = {
            let mut st = self.state();
            if st.closed {
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server is not running.",
                );
            }
            if listen {
                if st.open_listens() >= self.cfg().max_listens {
                    return plain(StatusCode::SERVICE_UNAVAILABLE, "Too many subscriptions.");
                }
            } else if st.requests_in_flight() >= self.cfg().max_in_flight {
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
                    listen,
                    init: false,
                    discover: method(&msg) == "server/discover",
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
        if stateless {
            return self.finish_stateless(sse, stream, guard).await;
        }
        let r = self.respond(sink, stream, guard);
        self.finish(r).await
    }

    /// The answer to a 2026 request. Errors a 2026 server reports by HTTP
    /// status get it, which needs the child's first message before the head
    /// goes out: for SSE that wait is bounded by [`BridgeConfig::head_hold`].
    /// The locals live on this future, so a client that disconnects while
    /// it waits cancels the request like one that drops its stream.
    async fn finish_stateless(
        &self,
        sse: bool,
        mut stream: Stream,
        guard: DropGuard,
    ) -> Response<Body> {
        let bound = sse.then_some(self.cfg().head_hold);
        match hold(&mut stream, bound).await {
            Held::Msg(b) => {
                let code = mapped_status(&b);
                if sse && code == StatusCode::OK {
                    return sse_response(self.sse_body(stream, guard).with_first(b));
                }
                drop(guard);
                json_bytes_response(code, b)
            }
            Held::Ended if sse => sse_response(self.sse_body(stream, guard).ended()),
            Held::Ended => {
                drop(guard);
                plain(StatusCode::BAD_GATEWAY, "The server sent no response.")
            }
            Held::TimedOut => sse_response(self.sse_body(stream, guard)),
        }
    }

    fn sse_body(&self, stream: Stream, guard: DropGuard) -> SseBody {
        SseBody::new(stream, self.cfg().ping_interval, Some(guard))
    }

    /// Forwards a client notification.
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
                        // The handshake and stateless requests are owned by
                        // their own bridge id, which no client's cancel carries.
                        .find(|(_, p)| p.owner == owner && Some(&p.orig_id) == target.as_ref())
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

    /// Forwards a client's answer to a server request.
    async fn client_response(&self, owner: &Owner, mut msg: Value) {
        let found = {
            let mut st = self.state();
            // Only the client the request went to may answer it.
            msg.get("id")
                .and_then(as_bridge_id)
                .and_then(|cid| match st.child_requests.get(&cid) {
                    Some(r) if r.owner == *owner => st.child_requests.remove(&cid),
                    _ => None,
                })
        };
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

    /// 405 for GET and DELETE on an MCP v2 process.
    fn no_sessions(&self) -> Option<Response<Body>> {
        let supported = self.state().v2_supported(self.cfg())?;
        let mut r = plain(
            StatusCode::METHOD_NOT_ALLOWED,
            &v2_no_sessions_text(&supported),
        );
        r.headers_mut()
            .insert(header::ALLOW, HeaderValue::from_static("POST"));
        Some(r)
    }

    fn get(&self, req: &Request<Bytes>) -> Response<Body> {
        if let Some(r) = self.no_sessions() {
            return r;
        }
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
        sse_response(self.sse_body(stream, guard))
    }

    fn delete(&self, req: &Request<Bytes>) -> Response<Body> {
        if let Some(r) = self.no_sessions() {
            return r;
        }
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
        let Some(id) = msg.get("id").and_then(as_bridge_id) else {
            tracing::debug!("response with an id the bridge never sent");
            return;
        };
        let mut st = self.state();
        if let Some(effects) = take_probe_answer(&mut st, self.cfg(), id, &msg) {
            drop(st);
            self.after_era(effects);
            return;
        }
        let Some(p) = st.pending.remove(&id) else {
            tracing::debug!(id, "response to an unknown or cancelled request");
            return;
        };
        let mut effects = Vec::new();
        if p.discover {
            let verdict = era::classify(&msg);
            effects = st.era_step(self.cfg(), EraEvent::DiscoverReply { verdict });
        }
        if p.init {
            let result = msg.get("result").cloned();
            let mut joined = match std::mem::replace(&mut st.init, Init::None) {
                Init::InFlight(joined) => joined,
                _ => Joined::default(),
            };
            let waiting = joined.waiters.iter().position(|(_, s)| !s.is_closed());
            let error = msg.get("error").cloned();
            effects = st.era_step(
                self.cfg(),
                EraEvent::InitReply {
                    result: result.clone(),
                    error: error.clone(),
                    joined: p.owner == Owner::Bridge && waiting.is_some(),
                },
            );
            if effects.contains(&EraEffect::ForwardJoined)
                && let Some(i) = waiting
            {
                let (mut first, sink) = joined.waiters.remove(i);
                let id = st.put_init(Some(first["id"].take()), sink, joined);
                first["id"] = json!(id);
                self.send_later(vec![first]);
                drop(st);
                self.after_era(effects);
                return;
            }
            self.ask(&mut st, &effects);
            let Joined {
                waiters,
                provisional,
            } = joined;
            if result.is_some()
                && let Some(supported) = st.v2_supported(self.cfg())
            {
                // The child took the `initialize` as MCP v2. A handler that
                // still holds its head sees the stream end and refuses it.
                for p in &provisional {
                    st.drop_session(&p.sid);
                }
                drop(st);
                self.after_era(effects);
                for p in provisional {
                    let refusal = self.refuse_initialize(&p.msg, supported.clone());
                    let error = refusal.message(Some(&p.msg["id"]));
                    p.end(&error);
                }
                for (_, sink) in waiters {
                    sink.close();
                }
                p.sink.close();
                return;
            }
            if error.is_some() {
                for p in provisional {
                    st.drop_session(&p.sid);
                }
            }
            if let Some(r) = result {
                st.init = Init::Done(r);
            }
            for (mut waiter, sink) in waiters {
                let mut reply = msg.clone();
                reply["id"] = waiter["id"].take();
                sink.send(&reply);
                sink.close();
            }
        }
        drop(st);
        self.after_era(effects);
        if p.listen
            && let Some(tag) = msg
                .pointer_mut("/result/_meta")
                .and_then(|m| m.get_mut(META_SUBSCRIPTION))
            && as_bridge_id(tag) == Some(id)
        {
            *tag = p.orig_id.clone();
        }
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
                if let Some(id) = st.owner_of(&sink) {
                    cancelled = st.abandon(id);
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
                    if !p.sink.send(&msg) {
                        // Over budget or gone: the entry goes with the
                        // stream (a stateless one is cancelled).
                        cancelled = st.abandon(id);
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
                } else if let Some(id) = target.as_ref().and_then(as_bridge_id)
                    && st.pending.get(&id).is_some_and(|p| p.listen)
                    && let Some(p) = st.pending.remove(&id)
                {
                    // The child ended the subscription; on HTTP the stream
                    // closing says so.
                    p.sink.close();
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
                let tag = msg
                    .pointer("/params/_meta")
                    .and_then(|meta| meta.get(META_SUBSCRIPTION))
                    .cloned();
                match tag {
                    None => {
                        for s in st.sessions.values() {
                            if let Some(g) = &s.get {
                                g.send(&msg);
                            }
                        }
                    }
                    // A tagged message belongs to one subscription, never to
                    // a GET stream.
                    Some(tag) => {
                        if let Some(id) = as_bridge_id(&tag)
                            && let Some(p) = st.pending.get(&id).filter(|p| p.listen)
                        {
                            msg["params"]["_meta"][META_SUBSCRIPTION] = p.orig_id.clone();
                            if !p.sink.send(&msg) {
                                cancelled = st.abandon(id);
                            }
                        } else {
                            tracing::debug!(%tag, "notification for no open listen; dropped");
                        }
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

/// Applies the child's answer to the bridge's own probe, if `id` is it.
/// `Some(effects)`: it was; they are for [`Bridge::after_era`].
fn take_probe_answer(
    st: &mut State,
    cfg: &BridgeConfig,
    id: u64,
    msg: &Value,
) -> Option<Vec<EraEffect>> {
    let verdict = era::classify(msg);
    let effects = st.era_step(cfg, EraEvent::Response { id, verdict });
    (!effects.contains(&EraEffect::NotAProbe)).then_some(effects)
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

/// Feeds the child's stdin. A write that fails ends the bridge, which then
/// answers its waiters with 503: a child that cannot be written to has no
/// verdict and cannot serve.
async fn write_loop<W: AsyncWrite + Unpin>(
    mut wr: W,
    mut rx: mpsc::Receiver<Bytes>,
    mut input_closed: watch::Receiver<bool>,
    bridge: Weak<Shared>,
) {
    while !*input_closed.borrow_and_update() {
        tokio::select! {
            l = rx.recv() => match l {
                Some(l) => {
                    if wr.write_all(&l).await.is_err() || wr.flush().await.is_err() {
                        if let Some(shared) = bridge.upgrade() {
                            Bridge { shared }.close();
                        }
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
