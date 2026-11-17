//! A small MCP server over any byte pair, for tests: in-process over
//! `tokio::io::duplex`, or as the `fake-mcp` binary over stdio. Speaks
//! newline-delimited JSON-RPC like a real stdio server.
//!
//! Tools: `echo {text}`, `slow {ms}` (cancellable), `progress {steps}`,
//! `sample` (asks the client for `sampling/createMessage`), `huge {bytes}`,
//! `notify` (sends `notifications/tools/list_changed`), `log {text}`,
//! `ping_client` (pings the client), `stats` (what the server has seen),
//! `exit {code}` (dies mid-request; the bridge must answer for it),
//! `fail {code, ms, steps}` (progress if asked, waits, then answers with
//! that JSON-RPC error), `touch {uri}` (sends `notifications/resources/updated`
//! to the open listens subscribed to `uri`) and `unlisten {mode}` (ends every
//! open listen: `"cancel"` sends `notifications/cancelled` for it, anything
//! else the graceful result); the last three are callable but not listed, and
//! `touch`, `unlisten` and the `listens` count in `stats` exist only in the
//! eras that serve listens.
//! `notify` from a 2026 request goes only to open listens that asked for tool
//! changes, tagged with their ids.
//!
//! [`serve_http`] puts any handler on a plain loopback HTTP port, for
//! servers that speak HTTP themselves.
//!
//! Self-contained (no `crate::` paths): `src/bin/fake-mcp.rs` includes it.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, oneshot};
use tokio::task::AbortHandle;

#[derive(Clone, Debug, Default)]
pub struct FakeConfig {
    /// `tools/list` length; the named tools come first.
    pub tools: usize,
    /// Exit (end the session) after this many requests.
    pub crash_after: Option<usize>,
    /// Print a banner on stdout before anything else (a common bug).
    pub stdout_noise: bool,
    /// Default delay of `slow`.
    pub slow_ms: u64,
    /// Send `notifications/tools/list_changed` this often.
    pub notify_every: Option<Duration>,
    /// Put the client's `clientInfo` in the `initialize` result's
    /// `serverInfo.title`.
    pub echo_client_info: bool,
    /// Which protocol era the server speaks.
    pub era: FakeEra,
    /// Error code a `Legacy` era answers requests before `initialize` with
    /// (real servers use -32601 or -32602). `None`: -32602 for everything
    /// except `server/discover`, which gets -32601 "Method not found". `Some`:
    /// that code, with "Server not initialized", for `server/discover` too.
    pub pre_init_code: Option<i32>,
    /// A slow start: nothing is answered until this long after the start.
    /// What arrived meanwhile is then handled in order, except requests
    /// the client cancelled in the meantime.
    pub boot: Option<Duration>,
}

/// The protocol era a [`FakeServer`] speaks.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum FakeEra {
    /// Answers anything, in either style, `server/discover` included;
    /// ignores `_meta`. What the bridge's own tests want. It also serves both
    /// eras at once like [`FakeEra::DualConcurrent`], which no SDK does.
    #[default]
    Lenient,
    /// 2025-style: nothing but `initialize` and `ping` before `initialize`,
    /// no `server/discover`, no `resultType`.
    Legacy,
    /// Like `Legacy`, but never answers a request made before `initialize`.
    LegacySilent,
    /// 2026-07-28: `server/discover`, `_meta` on every request, no
    /// `initialize`, `resultType` on every result. Serves
    /// `subscriptions/listen` (acknowledging only `toolsListChanged` and
    /// `resourceSubscriptions`) and ends a listen on `notifications/cancelled`.
    /// The `sample` and `ping_client` tools and `notify_every` still behave as
    /// in 2025, which a 2026 server must not do.
    Modern,
    /// Both, concurrently: a request is modern when it carries the
    /// protocol version in `_meta`, legacy otherwise. For tests of routing
    /// and ids that need both eras live at once. The spec allows a dual-era
    /// server to serve both eras in one process, but no SDK ships this.
    DualConcurrent,
    /// A dual-era server that locks the process to one era for life, as TS v2
    /// `serveStdio` does: `server/discover` is answered before the lock and
    /// does not lock (`supportedVersions: ["2026-07-28"]`); the first other
    /// request does, `initialize` or any claim-less request to 2025 and a
    /// request with the 2026 `_meta` to 2026. So does a notification: a
    /// claim-less one locks 2025, an enveloped one 2026, unless a discover was
    /// read before (the probe phase), when it claims nothing. After a
    /// 2025 lock `server/discover` is -32601 "Method not found"; after a 2026
    /// lock `initialize` is -32022 "Unsupported protocol version: <v>" with
    /// `data` `supported` and `requested`, or, if it carries the 2026
    /// envelope, -32601 "Method not found".
    DualTs,
    /// A dual-era server that locks on its very first request, discover
    /// included, as Python `mcp` 2.x does. A first `server/discover` locks
    /// 2026; a first `initialize` locks 2025, and then `server/discover` and
    /// any 2026 request are -32600 "this connection serves the handshake
    /// protocol era; ...". After a 2026 lock `initialize` is -32022 "connection
    /// is serving the 2026-07-28 protocol; the initialize handshake is not
    /// accepted" with `data` `supported` and, when the requested version is a
    /// string, `requested`. Notifications decide nothing, and an `initialize`
    /// carrying the 2026 envelope locks 2025 and is served.
    DualPy,
}

const MODERN: &str = "2026-07-28";
const META_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";
const META_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SUBSCRIPTION: &str = "io.modelcontextprotocol/subscriptionId";

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeEnd {
    /// Stdin closed.
    Eof,
    /// The `exit` tool or `crash_after` asked for this exit code.
    Exit(i32),
}

/// The era a locking fake ([`FakeEra::DualTs`], [`FakeEra::DualPy`]) is
/// bound to.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Lock {
    Legacy,
    Modern,
}

#[derive(Default)]
struct Seen {
    locked: Option<Lock>,
    /// Methods of requests and notifications in arrival order; one carrying
    /// a 2026 `clientInfo` is suffixed with ` as <name>`, which tells the
    /// bridge's own probe from a client's.
    order: Vec<String>,
    initialize: u64,
    initialized: u64,
    cancelled: Vec<Value>,
    requests: usize,
    discover: u64,
    /// A `server/discover` has been read, answered or not.
    discovered: bool,
    client_info: Value,
    legacy_ready: bool,
}

/// One open `subscriptions/listen`.
struct Listen {
    id: Value,
    tools: bool,
    uris: Vec<String>,
}

struct Ctx {
    out: mpsc::UnboundedSender<Value>,
    seen: Mutex<Seen>,
    calls: Mutex<HashMap<String, AbortHandle>>,
    listens: Mutex<HashMap<String, Listen>>,
    asks: Mutex<HashMap<String, oneshot::Sender<Value>>>,
    next_ask: Mutex<u64>,
    end: Mutex<Option<oneshot::Sender<i32>>>,
    cfg: FakeConfig,
}

const NAMED: [&str; 10] = [
    "echo",
    "slow",
    "progress",
    "sample",
    "huge",
    "notify",
    "log",
    "ping_client",
    "stats",
    "exit",
];

pub struct FakeServer;

impl FakeServer {
    /// Serves until `rd` ends or an exit is requested.
    pub async fn run<R, W>(rd: R, mut wr: W, cfg: FakeConfig) -> FakeEnd
    where
        R: AsyncRead + Unpin + Send + 'static,
        W: AsyncWrite + Unpin + Send + 'static,
    {
        let (out, mut out_rx) = mpsc::unbounded_channel::<Value>();
        let (end_tx, mut end_rx) = oneshot::channel();
        let ctx = Arc::new(Ctx {
            out,
            seen: Mutex::default(),
            calls: Mutex::default(),
            listens: Mutex::default(),
            asks: Mutex::default(),
            next_ask: Mutex::new(0),
            end: Mutex::new(Some(end_tx)),
            cfg: cfg.clone(),
        });
        if cfg.stdout_noise {
            let _ = wr.write_all(b"fake-mcp v1 starting up\n").await;
        }
        let writer = tokio::spawn(async move {
            while let Some(v) = out_rx.recv().await {
                let mut l = serde_json::to_vec(&v).unwrap();
                l.push(b'\n');
                if wr.write_all(&l).await.is_err() || wr.flush().await.is_err() {
                    break;
                }
            }
            let _ = wr.shutdown().await;
        });
        let ticker = cfg.notify_every.map(|every| {
            let c = ctx.clone();
            tokio::spawn(async move {
                loop {
                    tokio::time::sleep(every).await;
                    let _ = c
                        .out
                        .send(json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}));
                }
            })
        });
        let mut lines = BufReader::new(rd).lines();
        let mut early_eof = false;
        if let Some(boot) = cfg.boot {
            let until = tokio::time::Instant::now() + boot;
            let mut backlog = Vec::new();
            loop {
                tokio::select! {
                    () = tokio::time::sleep_until(until) => break,
                    l = lines.next_line() => match l {
                        Ok(Some(l)) => backlog.extend(serde_json::from_str::<Value>(&l).ok()),
                        _ => {
                            early_eof = true;
                            break;
                        }
                    },
                }
            }
            let cancelled: Vec<Value> = backlog
                .iter()
                .filter(|m| m["method"] == "notifications/cancelled")
                .map(|m| m["params"]["requestId"].clone())
                .collect();
            for msg in backlog {
                let is_request = msg.get("method").is_some() && msg.get("id").is_some();
                if is_request && cancelled.contains(&msg["id"]) {
                    // Read in arrival order like any other, then dropped.
                    let method = msg["method"].as_str().unwrap_or("");
                    record(&ctx, method, &msg);
                    lock_on_request(&ctx, method, &msg);
                } else {
                    handle(&ctx, msg);
                }
            }
        }
        let end = if early_eof {
            FakeEnd::Eof
        } else {
            loop {
                tokio::select! {
                    code = &mut end_rx => break FakeEnd::Exit(code.unwrap_or(1)),
                    l = lines.next_line() => match l {
                        Ok(Some(l)) => {
                            if let Ok(msg) = serde_json::from_str::<Value>(&l) {
                                handle(&ctx, msg);
                            }
                        }
                        _ => break FakeEnd::Eof,
                    },
                }
            }
        };
        if let Some(t) = ticker {
            t.abort();
        }
        for (_, h) in ctx.calls.lock().unwrap().drain() {
            h.abort();
        }
        // Dying: nothing more goes out, and the output closes.
        drop(ctx);
        if matches!(end, FakeEnd::Exit(_)) {
            writer.abort();
        } else {
            let _ = writer.await;
        }
        end
    }

    /// Runs a server in the background over an in-memory pipe. Returns
    /// what the bridge reads (the server's stdout) and writes (its stdin).
    pub fn pipe(
        cfg: FakeConfig,
    ) -> (
        tokio::io::ReadHalf<tokio::io::DuplexStream>,
        tokio::io::WriteHalf<tokio::io::DuplexStream>,
        tokio::task::JoinHandle<FakeEnd>,
    ) {
        let (ours, theirs) = tokio::io::duplex(1 << 20);
        let (srd, swr) = tokio::io::split(theirs);
        let task = tokio::spawn(Self::run(srd, swr, cfg));
        let (rd, wr) = tokio::io::split(ours);
        (rd, wr, task)
    }
}

/// What [`serve_http`] answers with.
pub type HttpBody = http_body_util::combinators::UnsyncBoxBody<
    bytes::Bytes,
    Box<dyn std::error::Error + Send + Sync>,
>;

/// Plain HTTP/1.1 on `listener`: requests to `path` go to `handler` (body
/// read whole), anything else is a 404. No Host or token check: a stand-in
/// for a package that serves MCP over HTTP itself (put a `Bridge` over
/// [`FakeServer::pipe`] behind it). Runs until the task is dropped.
pub async fn serve_http<F, Fut, B>(listener: tokio::net::TcpListener, path: String, handler: F)
where
    F: Fn(http::Request<bytes::Bytes>) -> Fut + Clone + Send + Sync + 'static,
    Fut: std::future::Future<Output = http::Response<B>> + Send + 'static,
    B: http_body::Body<Data = bytes::Bytes> + Send + 'static,
    B::Error: Into<Box<dyn std::error::Error + Send + Sync>>,
{
    use http_body_util::BodyExt;
    let mut conns = tokio::task::JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => {
                let Ok((sock, _)) = r else { continue };
                let (handler, path) = (handler.clone(), path.clone());
                conns.spawn(async move {
                    let svc = hyper::service::service_fn(move |req: http::Request<hyper::body::Incoming>| {
                        let (handler, path) = (handler.clone(), path.clone());
                        async move {
                            let resp: http::Response<HttpBody> = if req.uri().path() != path {
                                let body = http_body_util::Full::new(bytes::Bytes::from_static(b"Not found.\n"))
                                    .map_err(|never| match never {})
                                    .boxed_unsync();
                                let mut r = http::Response::new(body);
                                *r.status_mut() = http::StatusCode::NOT_FOUND;
                                r
                            } else {
                                let (parts, body) = req.into_parts();
                                let bytes = body.collect().await.map(|c| c.to_bytes()).unwrap_or_default();
                                handler(http::Request::from_parts(parts, bytes))
                                    .await
                                    .map(|b| b.map_err(Into::into).boxed_unsync())
                            };
                            Ok::<_, std::convert::Infallible>(resp)
                        }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(hyper_util::rt::TokioIo::new(sock), svc)
                        .await;
                });
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

fn is_modern(ctx: &Ctx, msg: &Value) -> bool {
    match ctx.cfg.era {
        FakeEra::Modern => true,
        FakeEra::DualConcurrent => msg["params"]["_meta"][META_VERSION].is_string(),
        FakeEra::DualTs | FakeEra::DualPy => ctx.seen.lock().unwrap().locked == Some(Lock::Modern),
        FakeEra::Lenient | FakeEra::Legacy | FakeEra::LegacySilent => false,
    }
}

/// The eras with `subscriptions/listen`, and the tools that go with it.
fn serves_listen(ctx: &Ctx) -> bool {
    matches!(
        ctx.cfg.era,
        FakeEra::Modern | FakeEra::DualConcurrent | FakeEra::DualTs | FakeEra::DualPy
    )
}

/// What a request does to the lock of [`FakeEra::DualTs`] and
/// [`FakeEra::DualPy`]; every other era has none. An `initialize` carrying
/// the 2026 envelope locks Python to 2025 and TS to 2026.
fn lock_on_request(ctx: &Ctx, method: &str, msg: &Value) {
    let era = ctx.cfg.era;
    if !matches!(era, FakeEra::DualTs | FakeEra::DualPy) {
        return;
    }
    let mut seen = ctx.seen.lock().unwrap();
    seen.discovered |= method == "server/discover";
    if seen.locked.is_some() {
        return;
    }
    let enveloped = msg["params"]["_meta"][META_VERSION].is_string();
    seen.locked = if method == "server/discover" {
        (era == FakeEra::DualPy).then_some(Lock::Modern)
    } else if enveloped && !(era == FakeEra::DualPy && method == "initialize") {
        Some(Lock::Modern)
    } else {
        Some(Lock::Legacy)
    };
}

/// What a notification does to the lock: only [`FakeEra::DualTs`] is locked by
/// one. One without the 2026 envelope locks 2025; one with it locks 2026,
/// except in the probe phase, after a `server/discover`, where it claims
/// nothing. [`FakeEra::DualPy`] lets requests decide.
fn lock_on_notification(ctx: &Ctx, msg: &Value) {
    if ctx.cfg.era != FakeEra::DualTs {
        return;
    }
    let enveloped = msg["params"]["_meta"][META_VERSION].is_string();
    let mut seen = ctx.seen.lock().unwrap();
    if enveloped && seen.discovered {
        return;
    }
    seen.locked.get_or_insert(if enveloped {
        Lock::Modern
    } else {
        Lock::Legacy
    });
}

/// Answers a request the lock refuses; `false` when it may proceed.
fn refused_by_lock(
    ctx: &Ctx,
    id: &Value,
    method: &str,
    msg: &Value,
    not_initialized: impl Fn(&Ctx) -> bool,
) -> bool {
    let py = ctx.cfg.era == FakeEra::DualPy;
    let locked = ctx.seen.lock().unwrap().locked;
    let enveloped = msg["params"]["_meta"][META_VERSION].is_string();
    match locked {
        None => false,
        Some(Lock::Modern) => {
            if method != "initialize" {
                return !check_meta(ctx, id, msg);
            }
            if !py && enveloped {
                fail(ctx, id, -32601, "Method not found", None);
                return true;
            }
            let requested = msg["params"]["protocolVersion"].as_str().unwrap_or("");
            let (message, data) = if py {
                let mut data = json!({"supported":[MODERN]});
                if let Some(v) = msg["params"]["protocolVersion"].as_str() {
                    data["requested"] = json!(v);
                }
                (
                    format!(
                        "connection is serving the {MODERN} protocol; the initialize handshake is not accepted"
                    ),
                    data,
                )
            } else {
                (
                    format!("Unsupported protocol version: {requested}"),
                    json!({"supported":[MODERN],"requested":requested}),
                )
            };
            fail(ctx, id, -32022, &message, Some(data));
            true
        }
        Some(Lock::Legacy) => {
            if py && method != "initialize" && (enveloped || method == "server/discover") {
                let message = format!(
                    "this connection serves the handshake protocol era; requests carrying the {MODERN} envelope are not accepted on it"
                );
                fail(ctx, id, -32600, &message, None);
                true
            } else if method == "server/discover" {
                fail(ctx, id, -32601, "Method not found", None);
                true
            } else {
                !matches!(method, "initialize" | "ping") && not_initialized(ctx)
            }
        }
    }
}

fn reply_in_era(ctx: &Ctx, msg: &Value, id: &Value, mut result: Value) {
    if is_modern(ctx, msg) && result.is_object() {
        result["resultType"] = json!("complete");
    }
    let _ = ctx
        .out
        .send(json!({"jsonrpc":"2.0","id":id,"result":result}));
}

fn fail(ctx: &Ctx, id: &Value, code: i32, message: &str, data: Option<Value>) {
    let mut error = json!({"code":code,"message":message});
    if let Some(d) = data {
        error["data"] = d;
    }
    let _ = ctx.out.send(json!({"jsonrpc":"2.0","id":id,"error":error}));
}

/// The per-request `_meta` a 2026-07-28 server insists on.
fn check_meta(ctx: &Ctx, id: &Value, msg: &Value) -> bool {
    let meta = &msg["params"]["_meta"];
    let Some(version) = meta[META_VERSION].as_str() else {
        fail(ctx, id, -32602, "Missing _meta protocolVersion", None);
        return false;
    };
    if version != MODERN {
        let data = json!({"supported":[MODERN],"requested":version});
        fail(ctx, id, -32022, "Unsupported protocol version", Some(data));
        return false;
    }
    if !meta[META_CAPS].is_object() {
        fail(ctx, id, -32602, "Missing _meta clientCapabilities", None);
        return false;
    }
    true
}

/// Answers a request the era rules refuse; `false` when it may proceed.
fn refused_by_era(ctx: &Ctx, id: &Value, method: &str, msg: &Value) -> bool {
    let not_initialized = |ctx: &Ctx| {
        if ctx.seen.lock().unwrap().legacy_ready {
            return false;
        }
        if ctx.cfg.era != FakeEra::LegacySilent {
            let code = ctx.cfg.pre_init_code.unwrap_or(-32602);
            fail(ctx, id, code, "Server not initialized", None);
        }
        true
    };
    match ctx.cfg.era {
        FakeEra::Lenient => false,
        FakeEra::Legacy | FakeEra::LegacySilent => {
            let answers_unknown = ctx.cfg.era == FakeEra::Legacy && ctx.cfg.pre_init_code.is_none();
            let exempt = matches!(method, "initialize" | "ping")
                || (method == "server/discover" && answers_unknown);
            !exempt && not_initialized(ctx)
        }
        FakeEra::Modern => {
            if method == "initialize" {
                let message =
                    format!("Method not found: initialize (supported versions: {MODERN})");
                let data = json!({"supported":[MODERN]});
                fail(ctx, id, -32601, &message, Some(data));
                return true;
            }
            !check_meta(ctx, id, msg)
        }
        FakeEra::DualConcurrent => {
            if msg["params"]["_meta"][META_VERSION].is_string() {
                !check_meta(ctx, id, msg)
            } else {
                !matches!(method, "initialize" | "ping") && not_initialized(ctx)
            }
        }
        FakeEra::DualTs | FakeEra::DualPy => refused_by_lock(ctx, id, method, msg, not_initialized),
    }
}

fn text(t: impl Into<String>) -> Value {
    json!({"content":[{"type":"text","text":t.into()}]})
}

fn die(ctx: &Ctx, code: i32) {
    if let Some(tx) = ctx.end.lock().unwrap().take() {
        let _ = tx.send(code);
    }
}

/// Notes a request or notification in [`Seen::order`].
fn record(ctx: &Ctx, method: &str, msg: &Value) {
    let entry = match msg["params"]["_meta"][META_INFO]["name"].as_str() {
        Some(name) => format!("{method} as {name}"),
        None => method.to_owned(),
    };
    ctx.seen.lock().unwrap().order.push(entry);
}

fn handle(ctx: &Arc<Ctx>, msg: Value) {
    let method = msg["method"].as_str().unwrap_or("").to_owned();
    let id = msg.get("id").cloned().filter(|v| !v.is_null());
    if method.is_empty() {
        // A response to one of our requests.
        if let Some(id) = id.and_then(|i| i.as_str().map(str::to_owned))
            && let Some(tx) = ctx.asks.lock().unwrap().remove(&id)
        {
            let _ = tx.send(msg);
        }
        return;
    }
    record(ctx, &method, &msg);
    let Some(id) = id else {
        lock_on_notification(ctx, &msg);
        match method.as_str() {
            "notifications/initialized" => ctx.seen.lock().unwrap().initialized += 1,
            "notifications/cancelled" => {
                let rid = msg["params"]["requestId"].clone();
                if let Some(h) = ctx.calls.lock().unwrap().remove(&rid.to_string()) {
                    h.abort();
                }
                ctx.listens.lock().unwrap().remove(&rid.to_string());
                ctx.seen.lock().unwrap().cancelled.push(rid);
            }
            _ => {}
        }
        return;
    };
    {
        let mut seen = ctx.seen.lock().unwrap();
        seen.requests += 1;
        if method == "server/discover" {
            seen.discover += 1;
        }
        if ctx.cfg.crash_after.is_some_and(|n| seen.requests > n) {
            drop(seen);
            die(ctx, 1);
            return;
        }
    }
    lock_on_request(ctx, &method, &msg);
    if refused_by_era(ctx, &id, &method, &msg) {
        return;
    }
    let reply = |ctx: &Ctx, id: &Value, result: Value| reply_in_era(ctx, &msg, id, result);
    match method.as_str() {
        "initialize" => {
            let mut seen = ctx.seen.lock().unwrap();
            seen.initialize += 1;
            seen.legacy_ready = true;
            seen.client_info = msg["params"]["clientInfo"].clone();
            let mut info = json!({"name":"fake-mcp","version":"1.0.0"});
            if ctx.cfg.echo_client_info {
                info["title"] = json!(seen.client_info.to_string());
            }
            let version = msg["params"]["protocolVersion"]
                .as_str()
                .unwrap_or("2025-06-18")
                .to_owned();
            drop(seen);
            reply(
                ctx,
                &id,
                json!({"protocolVersion":version,
                       "capabilities":{"tools":{"listChanged":true},"logging":{}},
                       "serverInfo":info}),
            );
        }
        "ping" => reply(ctx, &id, json!({})),
        "server/discover"
            if matches!(
                ctx.cfg.era,
                FakeEra::Lenient
                    | FakeEra::Modern
                    | FakeEra::DualConcurrent
                    | FakeEra::DualTs
                    | FakeEra::DualPy
            ) =>
        {
            let both = matches!(ctx.cfg.era, FakeEra::Lenient | FakeEra::DualConcurrent);
            let supported = if both {
                json!([MODERN, "2025-06-18"])
            } else {
                json!([MODERN])
            };
            reply(
                ctx,
                &id,
                json!({"supportedVersions":supported,
                       "capabilities":{"tools":{"listChanged":true},"logging":{}},
                       "ttlMs":0,"cacheScope":"public","resultType":"complete",
                       "_meta":{"io.modelcontextprotocol/serverInfo":
                                {"name":"fake-mcp","version":"1.0.0"}}}),
            );
        }
        "subscriptions/listen" if is_modern(ctx, &msg) => {
            let filter = &msg["params"]["notifications"];
            if !filter.is_object() {
                fail(ctx, &id, -32602, "Missing notifications filter", None);
                return;
            }
            let tools = filter["toolsListChanged"] == true;
            let uris: Vec<String> = filter["resourceSubscriptions"]
                .as_array()
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(str::to_owned)
                        .collect()
                })
                .unwrap_or_default();
            let mut agreed = json!({});
            if tools {
                agreed["toolsListChanged"] = json!(true);
            }
            if !uris.is_empty() {
                agreed["resourceSubscriptions"] = json!(uris);
            }
            ctx.listens.lock().unwrap().insert(
                id.to_string(),
                Listen {
                    id: id.clone(),
                    tools,
                    uris,
                },
            );
            let _ = ctx.out.send(json!({"jsonrpc":"2.0",
                "method":"notifications/subscriptions/acknowledged",
                "params":{"_meta":{META_SUBSCRIPTION:id},"notifications":agreed}}));
        }
        "tools/list" => {
            let n = ctx.cfg.tools.max(NAMED.len());
            let tools: Vec<Value> = (0..n)
                .map(|i| {
                    let name = NAMED
                        .get(i)
                        .map(|s| (*s).to_owned())
                        .unwrap_or_else(|| format!("tool_{i}"));
                    json!({"name":name,"inputSchema":{"type":"object"}})
                })
                .collect();
            let mut result = json!({ "tools": tools });
            if is_modern(ctx, &msg) {
                result["ttlMs"] = json!(0);
                result["cacheScope"] = json!("public");
            }
            reply(ctx, &id, result);
        }
        "tools/call" => {
            let c = ctx.clone();
            let key = id.to_string();
            let task = tokio::spawn(async move {
                call(&c, &id, &msg).await;
                c.calls.lock().unwrap().remove(&id.to_string());
            });
            ctx.calls.lock().unwrap().insert(key, task.abort_handle());
        }
        _ => {
            let _ = ctx.out.send(json!({"jsonrpc":"2.0","id":id,
                "error":{"code":-32601,"message":"Method not found"}}));
        }
    }
}

async fn ask(ctx: &Ctx, method: &str, params: Value) -> Value {
    let id = {
        let mut n = ctx.next_ask.lock().unwrap();
        *n += 1;
        format!("s{n}")
    };
    let (tx, rx) = oneshot::channel();
    ctx.asks.lock().unwrap().insert(id.clone(), tx);
    let _ = ctx
        .out
        .send(json!({"jsonrpc":"2.0","id":id,"method":method,"params":params}));
    rx.await.unwrap_or(Value::Null)
}

/// Sends `method` to every open listen `wants`, tagged with its id; how many got it.
fn publish(ctx: &Ctx, method: &str, params: &Value, wants: impl Fn(&Listen) -> bool) -> usize {
    let listens = ctx.listens.lock().unwrap();
    let mut n = 0;
    for l in listens.values().filter(|l| wants(l)) {
        let mut p = params.clone();
        p["_meta"] = json!({META_SUBSCRIPTION: l.id});
        let _ = ctx
            .out
            .send(json!({"jsonrpc":"2.0","method":method,"params":p}));
        n += 1;
    }
    n
}

async fn call(ctx: &Ctx, id: &Value, msg: &Value) {
    let reply = |ctx: &Ctx, id: &Value, result: Value| reply_in_era(ctx, msg, id, result);
    let args = &msg["params"]["arguments"];
    match msg["params"]["name"].as_str().unwrap_or("") {
        "echo" => reply(ctx, id, text(args["text"].as_str().unwrap_or(""))),
        "slow" => {
            let ms = args["ms"].as_u64().unwrap_or(ctx.cfg.slow_ms);
            tokio::time::sleep(Duration::from_millis(ms)).await;
            reply(ctx, id, text(format!("slept {ms}")));
        }
        "progress" => {
            let steps = args["steps"].as_u64().unwrap_or(3);
            let token = msg["params"]["_meta"]["progressToken"].clone();
            for i in 1..=steps {
                if !token.is_null() {
                    let _ = ctx
                        .out
                        .send(json!({"jsonrpc":"2.0","method":"notifications/progress",
                        "params":{"progressToken":token,"progress":i,"total":steps}}));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            reply(ctx, id, text("done"));
        }
        "sample" => {
            let r = ask(
                ctx,
                "sampling/createMessage",
                json!({"messages":[{"role":"user","content":{"type":"text","text":"hi"}}],"maxTokens":10}),
            )
            .await;
            let answer = r["result"]["content"]["text"]
                .as_str()
                .map(str::to_owned)
                .unwrap_or_else(|| format!("error: {}", r["error"]));
            reply(ctx, id, text(answer));
        }
        "ping_client" => {
            let r = ask(ctx, "ping", json!({})).await;
            reply(ctx, id, text(r.to_string()));
        }
        "huge" => {
            let n = args["bytes"].as_u64().unwrap_or(1024) as usize;
            reply(ctx, id, text("x".repeat(n)));
        }
        "notify" => {
            if is_modern(ctx, msg) {
                publish(ctx, "notifications/tools/list_changed", &json!({}), |l| {
                    l.tools
                });
            } else {
                let _ = ctx
                    .out
                    .send(json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}));
            }
            reply(ctx, id, text("notified"));
        }
        "touch" if serves_listen(ctx) => {
            let uri = args["uri"].as_str().unwrap_or("");
            let n = publish(
                ctx,
                "notifications/resources/updated",
                &json!({"uri": uri}),
                |l| l.uris.iter().any(|u| u == uri),
            );
            reply(ctx, id, text(format!("touched {n}")));
        }
        "unlisten" if serves_listen(ctx) => {
            let cancel = args["mode"] == "cancel";
            let ended: Vec<Listen> = ctx
                .listens
                .lock()
                .unwrap()
                .drain()
                .map(|(_, l)| l)
                .collect();
            for l in &ended {
                let msg = if cancel {
                    json!({"jsonrpc":"2.0","method":"notifications/cancelled",
                        "params":{"requestId":l.id}})
                } else {
                    json!({"jsonrpc":"2.0","id":l.id,
                        "result":{"resultType":"complete","_meta":{META_SUBSCRIPTION:l.id}}})
                };
                let _ = ctx.out.send(msg);
            }
            reply(ctx, id, text(format!("ended {}", ended.len())));
        }
        "log" => {
            let _ = ctx
                .out
                .send(json!({"jsonrpc":"2.0","method":"notifications/message",
                "params":{"level":"info","data":args["text"]}}));
            reply(ctx, id, text("logged"));
        }
        "stats" => {
            let listens = ctx.listens.lock().unwrap().len();
            let s = ctx.seen.lock().unwrap();
            let mut v = json!({"initialize":s.initialize,"initialized":s.initialized,
                "cancelled":s.cancelled,"requests":s.requests,"discover":s.discover,
                "client_info":s.client_info,"order":s.order});
            drop(s);
            if serves_listen(ctx) {
                v["listens"] = json!(listens);
            }
            reply(
                ctx,
                id,
                json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v}),
            );
        }
        "exit" => die(ctx, args["code"].as_i64().unwrap_or(1) as i32),
        "fail" => {
            let code = args["code"].as_i64().unwrap_or(-32603);
            let ms = args["ms"].as_u64().unwrap_or(0);
            let steps = args["steps"].as_u64().unwrap_or(0);
            let token = msg["params"]["_meta"]["progressToken"].clone();
            for i in 1..=steps {
                if !token.is_null() {
                    let _ = ctx
                        .out
                        .send(json!({"jsonrpc":"2.0","method":"notifications/progress",
                        "params":{"progressToken":token,"progress":i,"total":steps}}));
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            tokio::time::sleep(Duration::from_millis(ms)).await;
            let _ = ctx.out.send(json!({"jsonrpc":"2.0","id":id,
                "error":{"code":code,"message":"failed as asked"}}));
        }
        other => {
            let _ = ctx.out.send(json!({"jsonrpc":"2.0","id":id,
                "error":{"code":-32602,"message":format!("Unknown tool: {other}")}}));
        }
    }
}
