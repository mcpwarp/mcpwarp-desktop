//! The pipe layer: one stdio MCP server over a byte pair, shared by every
//! public session. Client ids are replaced with the bridge's own and
//! restored on the way back; the first `initialize` is forwarded and its
//! result replayed to later sessions. Only `id`, `method`, progress tokens,
//! cancellation ids and subscription ids are ever looked at or rewritten.

use std::collections::{HashMap, VecDeque};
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
use crate::{BridgeConfig, BridgeEvent, EventSink, random_hex};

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
/// Bridge ids start here, far above the small integers a child numbers its
/// own requests with, so a child's `notifications/cancelled` can be told
/// from a bridge id by value. Fits an `i32` and a `u32`, which some SDKs
/// (rmcp before 0.7) use for request ids, and leaves about 10^9 ids.
const FIRST_ID: u64 = 1 << 30;
/// First protocol revision without `initialize`.
const MODERN: &str = "2026-07-28";

#[derive(Clone, Debug, PartialEq, Eq)]
enum Verdict {
    /// A `DiscoverResult`, or -32020/-32021/-32022. Dual-era if any
    /// version in `supported` sorts before [`MODERN`].
    Modern { supported: Vec<String> },
    /// Any other error, a result without `supportedVersions`, or no answer.
    Legacy,
}

/// The bridge's own `server/discover` to this child process.
enum Probe {
    NotSent,
    /// `stale`: the first `initialize` succeeded meanwhile, so the answer
    /// goes to whoever waits but is not kept.
    InFlight {
        id: u64,
        stale: bool,
    },
    /// `soft`: the verdict is [`Verdict::Legacy`] only for now, because no
    /// answer came in time or the child answered with an error that does
    /// not say "no such method" (see [`is_soft`]); not because it said it
    /// does not speak 2026. Only then are the rest set: `late` holds the ids
    /// of the probes still outstanding (oldest first, at most
    /// [`PROBE_IDS`]), any of whose answers may upgrade the verdict or make
    /// it explicit; `since` is when the newest probe that was written timed
    /// out or was answered softly; `reprobe` is the id of a background probe
    /// in flight, if any. `soft_answers` counts the soft answers since the
    /// last timeout, which stretch the interval ([`State::reprobe_wait`]).
    Done {
        verdict: Verdict,
        soft: bool,
        soft_answers: u32,
        late: Vec<u64>,
        since: Instant,
        reprobe: Option<u64>,
    },
}

impl Probe {
    /// A verdict the child gave for good, not one taken from its silence or
    /// from an error that may pass.
    fn settled(verdict: Verdict) -> Self {
        Probe::Done {
            verdict,
            soft: false,
            soft_answers: 0,
            late: Vec::new(),
            since: Instant::now(),
            reprobe: None,
        }
    }
}

/// Outstanding probe ids kept for late answers.
const PROBE_IDS: usize = 4;
/// The longest a soft verdict waits to be asked again, however many soft
/// answers came in a row.
const MAX_REPROBE_WAIT: Duration = Duration::from_secs(600);

fn strings(v: &Value) -> Vec<String> {
    v.as_array()
        .map(|a| {
            a.iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default()
}

fn classify(msg: &Value) -> Verdict {
    if let Some(v) = msg
        .pointer("/result/supportedVersions")
        .filter(|v| v.is_array())
    {
        return Verdict::Modern {
            supported: strings(v),
        };
    }
    match msg.pointer("/error/code").and_then(error_code) {
        Some(-32022) => Verdict::Modern {
            supported: strings(msg.pointer("/error/data/supported").unwrap_or(&Value::Null)),
        },
        Some(-32020 | -32021) => Verdict::Modern {
            supported: Vec::new(),
        },
        _ => Verdict::Legacy,
    }
}

/// How long a soft verdict waits to be asked again: `base` after silence
/// and after the first soft answer, then doubled with each consecutive soft
/// answer, up to [`MAX_REPROBE_WAIT`].
fn reprobe_wait(base: Duration, soft_answers: u32) -> Duration {
    let doublings = soft_answers.saturating_sub(1).min(20);
    base.saturating_mul(1 << doublings)
        .min(MAX_REPROBE_WAIT)
        .max(base)
}

/// Whether a legacy answer to the probe may pass: an error other than -32601
/// (a booting modern server can answer -32603 or -32602 once). A result
/// without `supportedVersions` and -32601 are the child saying it has no
/// `server/discover`.
fn is_soft(msg: &Value) -> bool {
    msg.get("error").is_some() && msg.pointer("/error/code").and_then(error_code) != Some(-32601)
}

fn verdict_note(v: &Verdict) -> String {
    match v {
        Verdict::Modern { supported } if supported.is_empty() => {
            format!("The server speaks MCP {MODERN}.")
        }
        Verdict::Modern { supported } => {
            format!("The server speaks MCP {}.", supported.join(", "))
        }
        Verdict::Legacy => "The server speaks a pre-2026 MCP version.".to_owned(),
    }
}

fn probe_message(id: u64) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "method": "server/discover",
        "params": {"_meta": {
            META_VERSION: MODERN,
            META_CAPS: {},
            META_INFO: {"name": "mcpwarp-stdio-bridge", "version": env!("CARGO_PKG_VERSION")}}}})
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
    /// `(probe id, verdict)` of the last probe to finish.
    probe_tx: watch::Sender<Option<(u64, Verdict)>>,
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
    /// A `subscriptions/listen` (always also `stateless`): open until either
    /// side ends it; the child tags its messages for it with the bridge id in
    /// `_meta`.
    listen: bool,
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
        /// Handshakes whose head went out (past `init_hold`) with a session
        /// before the reply; the session goes if the reply is an error.
        provisional: Vec<Provisional>,
    },
    Done(Value),
}

/// One `initialize` caller, for handing out a provisional session.
struct Handshake {
    generation: u64,
    client_id: Value,
    sink: Sink,
}

struct Provisional {
    sid: String,
    /// The client's id, for the error if the child stops first.
    id: Value,
    sink: Sink,
}

impl Provisional {
    /// The child stopped before replying: the stream says so.
    fn stopped(self) {
        self.sink.send(&stopped_error(&self.id));
        self.sink.close();
    }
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
    /// Counts handshakes forwarded, so a provisional session cannot join
    /// a later one than it was handed out for.
    init_gen: u64,
    initialized_sent: bool,
    probe: Probe,
    /// The child's error to the last `initialize`, while `init` is
    /// `Init::None`.
    init_rejected: Option<Value>,
}

/// The versions in a `data.supported` list, if there are some and all of
/// them are 2026-07-28 or later.
fn modern_versions(v: Option<&Value>) -> Option<Vec<String>> {
    let v = v?;
    let list = strings(v);
    let all_strings = v.as_array().is_some_and(|a| a.len() == list.len());
    (all_strings && !list.is_empty() && list.iter().all(|s| s.as_str() >= MODERN)).then_some(list)
}

/// The bridge's own refusal of 2025 traffic for a child known to speak only
/// 2026-07-28 or later.
fn modern_only_error(supported: &[String], id: &Value) -> Value {
    let (noun, list) = (
        if supported.len() == 1 {
            "version"
        } else {
            "versions"
        },
        supported.join(", "),
    );
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": -32600,
        "message": format!("This server speaks only MCP protocol {noun} {list} and has no initialize handshake."),
        "data": {"supported": supported}}})
}

/// 400 with [`modern_only_error`], if the child is known to be modern-only.
fn modern_only_answer(st: &State, id: &Value) -> Option<Response<Body>> {
    let supported = st.modern_only()?;
    Some(json_response(
        StatusCode::BAD_REQUEST,
        &modern_only_error(&supported, id),
    ))
}

/// An `initialize` error that says "there is no `initialize` here": method
/// not found, an unsupported version, or a list of supported versions.
fn looks_modern(error: &Value) -> bool {
    matches!(
        error.get("code").and_then(error_code),
        Some(-32601 | -32022)
    ) || error.pointer("/data/supported").is_some()
}

fn with_session(mut r: Response<Body>, sid: &str) -> Response<Body> {
    if let Ok(v) = HeaderValue::from_str(sid) {
        r.headers_mut().insert(SESSION_HEADER, v);
    }
    r
}

impl State {
    /// The versions a child supports, if it is known to be modern-only. In
    /// order: a probe answer listing a version before 2026-07-28, or an
    /// explicit legacy answer to it, rules it out whatever else was said;
    /// the last `initialize` must have been refused in a way that says
    /// "there is no `initialize` here" ([`looks_modern`]); then it either
    /// names only modern versions itself or, naming none, the probe found no
    /// legacy one. A legacy verdict that was only silence or a soft error
    /// ([`is_soft`]) does not count.
    fn modern_only(&self) -> Option<Vec<String>> {
        match &self.probe {
            Probe::Done {
                verdict: Verdict::Modern { supported },
                ..
            } if supported.iter().any(|v| v.as_str() < MODERN) => return None,
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: false,
                ..
            } => return None,
            _ => {}
        }
        let rejected = self.init_rejected.as_ref().filter(|e| looks_modern(e))?;
        if let Some(named) = rejected.pointer("/data/supported") {
            return modern_versions(Some(named));
        }
        match &self.probe {
            Probe::Done {
                verdict: Verdict::Modern { supported },
                ..
            } if !supported.is_empty() => Some(supported.clone()),
            _ => None,
        }
    }

    /// An `initialize` rejection that names only modern versions settles a
    /// verdict that was only silence or a soft error.
    fn adopt_init_evidence(&mut self) {
        let Some(supported) = self
            .init_rejected
            .as_ref()
            .and_then(|e| modern_versions(e.pointer("/data/supported")))
        else {
            return;
        };
        if matches!(
            self.probe,
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: true,
                ..
            }
        ) {
            self.probe = Probe::settled(Verdict::Modern { supported });
        }
    }

    /// Starts a background probe for a soft verdict, if none is in flight
    /// and the last one timed out or was answered at least `wait` ago.
    /// Returns its id, to be handed to [`Bridge::start_probe`] outside the
    /// lock.
    fn start_reprobe(&mut self, base: Duration, at_once: bool, now: Instant) -> Option<u64> {
        let due = match &self.probe {
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: true,
                reprobe: None,
                soft_answers,
                since,
                ..
            } => {
                // `at_once`: a modern-looking `initialize` rejection asks
                // without waiting, unless the child has already answered
                // softly, which a client repeating rejected calls must not
                // be able to turn into a probe per call.
                let wait = if at_once && *soft_answers == 0 {
                    Duration::ZERO
                } else {
                    reprobe_wait(base, *soft_answers)
                };
                now.saturating_duration_since(*since) >= wait
            }
            _ => false,
        };
        if !due || self.closed {
            return None;
        }
        let id = self.next_id();
        if let Probe::Done { late, reprobe, .. } = &mut self.probe {
            if late.len() >= PROBE_IDS {
                late.remove(0);
            }
            late.push(id);
            *reprobe = Some(id);
        }
        Some(id)
    }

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

    /// Open `subscriptions/listen` streams.
    fn open_listens(&self) -> usize {
        self.pending.values().filter(|p| p.listen).count()
    }

    /// Requests waiting on the child, listens apart.
    fn requests_in_flight(&self) -> usize {
        self.pending.values().filter(|p| !p.listen).count()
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

/// A JSON-RPC error code: an integer, or a float with exactly that integer
/// value (`-32601.0`, from a child that went through a double).
fn error_code(v: &Value) -> Option<i64> {
    v.as_i64().or_else(|| {
        v.as_f64()
            .filter(|f| f.fract() == 0.0 && f.abs() < 9_007_199_254_740_992.0)
            .map(|f| f as i64)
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
    json_response(
        StatusCode::BAD_REQUEST,
        &json!({"jsonrpc": "2.0", "id": msg["id"], "error": {"code": code, "message": message}}),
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
                next_id: FIRST_ID,
                sessions: HashMap::new(),
                pending: HashMap::new(),
                child_requests: HashMap::new(),
                abandoned: VecDeque::new(),
                init: Init::None,
                init_gen: 0,
                initialized_sent: false,
                probe: Probe::NotSent,
                init_rejected: None,
            }),
            writer,
            overflow: AtomicUsize::new(0),
            events,
            closed: watch::Sender::new(false),
            input_closed: watch::Sender::new(false),
            probe_tx: watch::Sender::new(None),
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
        // 2026-07-28 has no sessions: a session header on such a message is
        // ignored.
        let modern = has_meta_version(&msg);
        if !modern {
            let id = match kind {
                Kind::Request => msg["id"].clone(),
                _ => Value::Null,
            };
            if let Some(r) = modern_only_answer(&self.state(), &id) {
                return r;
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

    /// A 2026-07-28 request: forwarded only to a child known to speak it,
    /// and only if its headers and `_meta` are what the spec requires, which
    /// the child behind the bridge cannot see (stdio has no headers).
    async fn modern_request(&self, msg: Value, sse: bool, headers: &HeaderMap) -> Response<Body> {
        match self.await_probe().await {
            Err(r) => *r,
            Ok(Verdict::Legacy) => self.legacy_refusal(&msg),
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
    /// fall back to `initialize` does.
    fn legacy_refusal(&self, msg: &Value) -> Response<Body> {
        let negotiated = match &self.state().init {
            Init::Done(result) => result
                .get("protocolVersion")
                .and_then(Value::as_str)
                .map(str::to_owned),
            _ => None,
        };
        let message = match negotiated {
            Some(v) => format!(
                "This MCP server needs the initialize handshake; it does not support protocol version {MODERN} (it negotiated {v})."
            ),
            None => format!(
                "This MCP server needs the initialize handshake of an earlier protocol version; it does not support protocol version {MODERN}."
            ),
        };
        rpc_error_for(msg, -32600, &message)
    }

    /// This child's verdict, probing it first if nobody has.
    async fn await_probe(&self) -> Result<Verdict, Box<Response<Body>>> {
        let not_running = || {
            Box::new(plain(
                StatusCode::SERVICE_UNAVAILABLE,
                "The server is not running.",
            ))
        };
        let (id, mut rx, start) = {
            let mut st = self.state();
            if st.closed {
                return Err(not_running());
            }
            match &st.probe {
                // A verdict that is only silence is answered from the cache,
                // never waited for; it may start a probe in the background.
                Probe::Done { verdict, .. } => {
                    let verdict = verdict.clone();
                    let again = st.start_reprobe(self.cfg().probe_timeout, false, Instant::now());
                    drop(st);
                    if let Some(id) = again {
                        self.start_probe(id);
                    }
                    return Ok(verdict);
                }
                Probe::InFlight { id, .. } => {
                    let id = *id;
                    (id, self.shared.probe_tx.subscribe(), false)
                }
                Probe::NotSent => {
                    let id = st.next_id();
                    st.probe = Probe::InFlight { id, stale: false };
                    (id, self.shared.probe_tx.subscribe(), true)
                }
            }
        };
        if start {
            self.start_probe(id);
        }
        // Ids only grow, so a result of a later probe also settles this wait.
        let answer = async {
            let r = rx
                .wait_for(|v| v.as_ref().is_some_and(|(pid, _)| *pid >= id))
                .await;
            r.ok().and_then(|r| r.as_ref().map(|(_, v)| v.clone()))
        };
        tokio::select! {
            v = answer => v.ok_or_else(not_running),
            () = self.closed() => Err(not_running()),
        }
    }

    /// Sends the probe and gives the child [`BridgeConfig::probe_timeout`]
    /// to answer. Independent of the request that triggered it.
    fn start_probe(&self, id: u64) {
        let writer = self.shared.writer.clone();
        let weak: Weak<Shared> = Arc::downgrade(&self.shared);
        let probe = line(&probe_message(id));
        let deadline = tokio::time::Instant::now() + self.cfg().probe_timeout;
        tokio::spawn(async move {
            let sent = matches!(
                tokio::time::timeout_at(deadline, writer.send(probe)).await,
                Ok(Ok(()))
            );
            drop(writer);
            tokio::time::sleep_until(deadline).await;
            if let Some(shared) = weak.upgrade() {
                Bridge { shared }.probe_timed_out(id, sent);
            }
        });
    }

    /// Hands a probe's verdict to whoever waits; never replaces the result
    /// of a newer probe.
    fn publish_probe(&self, id: u64, verdict: Verdict) {
        self.shared.probe_tx.send_if_modified(|cur| {
            if cur.as_ref().is_some_and(|(newest, _)| *newest > id) {
                return false;
            }
            *cur = Some((id, verdict));
            true
        });
    }

    fn probe_timed_out(&self, id: u64, sent: bool) {
        let mut st = self.state();
        if st.closed {
            return;
        }
        let stale = match st.probe {
            Probe::InFlight { id: pid, stale } if pid == id => stale,
            Probe::Done {
                ref mut late,
                ref mut since,
                ref mut reprobe,
                ref mut soft_answers,
                ..
            } if *reprobe == Some(id) => {
                // A background probe went unanswered: the verdict stays as
                // it was, and a later request may probe again. One that
                // never left the bridge does not count as sent. Silence
                // ends a run of soft answers.
                *reprobe = None;
                if sent {
                    *since = Instant::now();
                    *soft_answers = 0;
                } else {
                    late.retain(|l| *l != id);
                }
                return;
            }
            _ => return,
        };
        // A probe that never left the bridge can never be answered late: the
        // next request asks again.
        st.probe = if stale || !sent {
            Probe::NotSent
        } else {
            Probe::Done {
                verdict: Verdict::Legacy,
                soft: true,
                soft_answers: 0,
                late: vec![id],
                since: Instant::now(),
                reprobe: None,
            }
        };
        drop(st);
        self.publish_probe(id, Verdict::Legacy);
        self.event(BridgeEvent::Note(format!(
            "No answer to server/discover within {} s; taking the server for a pre-2026 one for now.",
            self.cfg().probe_timeout.as_secs_f64()
        )));
    }

    #[cfg(test)]
    fn assume(&self, verdict: Verdict) {
        self.state().probe = Probe::settled(verdict);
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
        self.after_abandon(cancel.then_some(id), dead);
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
    /// again if the reply is an error. `None` if the reply came meanwhile.
    fn commit_provisional(
        &self,
        handshake: &Handshake,
        stream: Stream,
        guard: DropGuard,
        first: Option<Bytes>,
    ) -> Result<Response<Body>, (Stream, DropGuard)> {
        let mut st = self.state();
        if !matches!(st.init, Init::InFlight { .. }) || st.init_gen != handshake.generation {
            return Err((stream, guard));
        }
        let sid = self.mint_session(&mut st);
        if let Init::InFlight { provisional, .. } = &mut st.init {
            provisional.push(Provisional {
                sid: sid.clone(),
                id: handshake.client_id.clone(),
                sink: handshake.sink.clone(),
            });
        }
        drop(st);
        let mut body = self.sse_body(stream, guard);
        if let Some(b) = first {
            body = body.with_first(b);
        }
        Ok(with_session(sse_response(body), &sid))
    }

    async fn initialize(&self, mut msg: Value, sse: bool) -> Response<Body> {
        // The clock of `init_hold` starts here: a backed-up stdin must not
        // push the head past the relay's own limit.
        let init_deadline = tokio::time::Instant::now() + self.cfg().init_hold;
        let (sink, mut stream) = Sink::new(self.cfg().post_budget, sse);
        let orig = msg["id"].take();
        let client_id = orig.clone();
        let generation;
        let mut forward_id = None;
        {
            let mut st = self.state();
            if st.closed {
                return plain(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "The server is not running.",
                );
            }
            if let Some(r) = modern_only_answer(&st, &orig) {
                return r;
            }
            match &mut st.init {
                Init::Done(result) => {
                    sink.send(&json!({"jsonrpc": "2.0", "id": orig, "result": result}));
                    sink.close();
                }
                Init::InFlight { waiters, .. } => {
                    waiters.retain(|(_, s)| !s.is_closed());
                    waiters.push((orig, sink.clone()));
                }
                Init::None => {
                    if st.requests_in_flight() >= self.cfg().max_in_flight {
                        return plain(StatusCode::SERVICE_UNAVAILABLE, "Too many requests.");
                    }
                    let id = st.next_id();
                    msg["id"] = json!(id);
                    st.pending.insert(
                        id,
                        Pending {
                            owner: Owner::Anon(id),
                            orig_id: orig,
                            sink: sink.clone(),
                            progress: None,
                            stateless: false,
                            listen: false,
                            init: true,
                        },
                    );
                    st.init = Init::InFlight {
                        waiters: Vec::new(),
                        provisional: Vec::new(),
                    };
                    st.init_gen += 1;
                    forward_id = Some(id);
                }
            }
            generation = st.init_gen;
        }
        let handshake = Handshake {
            generation,
            client_id,
            sink: sink.clone(),
        };
        let mut guard = match forward_id {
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
            match self.commit_provisional(&handshake, stream, guard, None) {
                Ok(r) => return r,
                // The reply came meanwhile and is queued.
                Err((s, g)) => (stream, guard) = (s, g),
            }
            held = hold(&mut stream, None).await;
        }
        let Held::Msg(b) = held else {
            return plain(StatusCode::SERVICE_UNAVAILABLE, STOPPED);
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
        let Some(error) = reply.get("error") else {
            // Not a reply: nothing routes anything else to this stream, but
            // if it happens the head must not go out without a session.
            return match self.commit_provisional(&handshake, stream, guard, Some(b)) {
                Ok(r) => r,
                Err(_) => plain(StatusCode::SERVICE_UNAVAILABLE, STOPPED),
            };
        };
        // Rejected, and the child's error goes out as it is. If it says
        // there is no `initialize` here but names no versions, start the probe
        // that may show the child to be modern-only, for the next caller.
        let probe = {
            let mut st = self.state();
            let wanted = !st.closed
                && st.modern_only().is_none()
                && error.pointer("/data/supported").is_none()
                && looks_modern(error);
            if !wanted {
                None
            } else if matches!(st.probe, Probe::NotSent) {
                let id = st.next_id();
                st.probe = Probe::InFlight { id, stale: false };
                Some(id)
            } else {
                // A verdict that is only silence is asked again.
                st.start_reprobe(self.cfg().probe_timeout, true, Instant::now())
            }
        };
        if let Some(id) = probe {
            self.start_probe(id);
        }
        drop(guard);
        json_bytes_response(StatusCode::BAD_REQUEST, b)
    }

    /// The child will not reply to the handshake in flight. Handlers still
    /// holding their head see the stream end and answer 503; those whose
    /// head is out get an error event and lose their provisional session.
    fn stop_init(&self, st: &mut State) {
        let Init::InFlight {
            waiters,
            provisional,
        } = std::mem::replace(&mut st.init, Init::None)
        else {
            return;
        };
        for p in provisional {
            if let Some(s) = st.sessions.remove(&p.sid)
                && let Some(g) = s.get
            {
                g.close();
            }
            p.stopped();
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
        let found = msg.get("id").and_then(as_bridge_id).and_then(|cid| {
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

    /// 405 for GET and DELETE on a child known to be modern-only.
    fn no_sessions(&self) -> Option<Response<Body>> {
        self.state().modern_only()?;
        let mut r = plain(
            StatusCode::METHOD_NOT_ALLOWED,
            "This server speaks only MCP 2026-07-28 or later: no sessions, no GET stream.",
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
        if let Some((publish, note)) = take_probe_answer(&mut st, id, &msg) {
            drop(st);
            if let Some(v) = publish {
                self.publish_probe(id, v);
            }
            if let Some(n) = note {
                self.event(BridgeEvent::Note(n));
            }
            return;
        }
        let Some(p) = st.pending.remove(&id) else {
            tracing::debug!(id, "response to an unknown or cancelled request");
            return;
        };
        if p.init {
            let result = msg.get("result").cloned();
            let (waiters, provisional) = match std::mem::replace(&mut st.init, Init::None) {
                Init::InFlight {
                    waiters,
                    provisional,
                } => (waiters, provisional),
                _ => (Vec::new(), Vec::new()),
            };
            if let Some(error) = msg.get("error").cloned() {
                st.init_rejected = Some(error);
                for p in provisional {
                    if let Some(s) = st.sessions.remove(&p.sid)
                        && let Some(g) = s.get
                    {
                        g.close();
                    }
                }
                st.adopt_init_evidence();
            }
            if let Some(r) = result {
                st.init = Init::Done(r);
                st.init_rejected = None;
                // A dual-era child may answer differently now: ask again.
                // A verdict that only came from silence or a soft error is
                // as good as none, and the old probes' late answers are no
                // longer evidence.
                match &mut st.probe {
                    Probe::Done {
                        verdict: Verdict::Modern { .. },
                        ..
                    }
                    | Probe::Done { soft: true, .. } => st.probe = Probe::NotSent,
                    Probe::InFlight { stale, .. } => *stale = true,
                    _ => {}
                }
            }
            for (wid, sink) in waiters {
                let mut reply = msg.clone();
                reply["id"] = wid;
                sink.send(&reply);
                sink.close();
            }
        }
        drop(st);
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
                            if !p.sink.send(&msg) && st.abandon(id) {
                                cancelled = Some(id);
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
/// `Some((publish, note))`: it was; `publish` is the verdict for whoever
/// waits, `note` a line for the log.
fn take_probe_answer(
    st: &mut State,
    id: u64,
    msg: &Value,
) -> Option<(Option<Verdict>, Option<String>)> {
    match st.probe {
        Probe::InFlight { id: pid, stale } if pid == id => {
            let verdict = classify(msg);
            let soft = verdict == Verdict::Legacy && is_soft(msg);
            let note = if soft {
                "The server answered server/discover with an error; taking it for a pre-2026 one for now.".to_owned()
            } else {
                verdict_note(&verdict)
            };
            st.probe = if stale {
                Probe::NotSent
            } else if soft {
                // The verdict is legacy at once, for whoever waits, and
                // asked again after the interval.
                Probe::Done {
                    verdict: Verdict::Legacy,
                    soft: true,
                    soft_answers: 1,
                    late: Vec::new(),
                    since: Instant::now(),
                    reprobe: None,
                }
            } else {
                Probe::settled(verdict.clone())
            };
            Some((Some(verdict), Some(note)))
        }
        // Any outstanding probe's modern or explicit answer settles the
        // verdict once; the others' are then no probe's answers at all. A
        // soft answer only consumes its own probe: the others stay valid.
        Probe::Done { ref late, .. } if late.contains(&id) => {
            let verdict = classify(msg);
            if matches!(verdict, Verdict::Modern { .. }) {
                st.probe = Probe::settled(verdict);
                let note =
                    format!("The server answered server/discover late; it speaks MCP {MODERN}.");
                Some((None, Some(note)))
            } else if is_soft(msg) {
                if let Probe::Done {
                    late,
                    since,
                    reprobe,
                    soft_answers,
                    ..
                } = &mut st.probe
                {
                    late.retain(|l| *l != id);
                    if *reprobe == Some(id) {
                        *reprobe = None;
                    }
                    *since = Instant::now();
                    *soft_answers = soft_answers.saturating_add(1);
                }
                Some((None, None))
            } else {
                st.probe = Probe::settled(Verdict::Legacy);
                Some((None, None))
            }
        }
        _ => None,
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
