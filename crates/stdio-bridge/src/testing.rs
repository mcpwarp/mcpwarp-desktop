//! A small MCP server over any byte pair, for tests: in-process over
//! `tokio::io::duplex`, or as the `fake-mcp` binary over stdio. Speaks
//! newline-delimited JSON-RPC like a real stdio server.
//!
//! Tools: `echo {text}`, `slow {ms}` (cancellable), `progress {steps}`,
//! `sample` (asks the client for `sampling/createMessage`), `huge {bytes}`,
//! `notify` (sends `notifications/tools/list_changed`), `log {text}`,
//! `ping_client` (pings the client), `stats` (what the server has seen),
//! `exit {code}` (dies mid-request; the bridge must answer for it).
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
}

/// How a run ended.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FakeEnd {
    /// Stdin closed.
    Eof,
    /// The `exit` tool or `crash_after` asked for this exit code.
    Exit(i32),
}

#[derive(Default)]
struct Seen {
    initialize: u64,
    initialized: u64,
    cancelled: Vec<Value>,
    requests: usize,
    client_info: Value,
}

struct Ctx {
    out: mpsc::UnboundedSender<Value>,
    seen: Mutex<Seen>,
    calls: Mutex<HashMap<String, AbortHandle>>,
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
        let end = loop {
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

fn reply(ctx: &Ctx, id: &Value, result: Value) {
    let _ = ctx
        .out
        .send(json!({"jsonrpc":"2.0","id":id,"result":result}));
}

fn text(t: impl Into<String>) -> Value {
    json!({"content":[{"type":"text","text":t.into()}]})
}

fn die(ctx: &Ctx, code: i32) {
    if let Some(tx) = ctx.end.lock().unwrap().take() {
        let _ = tx.send(code);
    }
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
    let Some(id) = id else {
        match method.as_str() {
            "notifications/initialized" => ctx.seen.lock().unwrap().initialized += 1,
            "notifications/cancelled" => {
                let rid = msg["params"]["requestId"].clone();
                if let Some(h) = ctx.calls.lock().unwrap().remove(&rid.to_string()) {
                    h.abort();
                }
                ctx.seen.lock().unwrap().cancelled.push(rid);
            }
            _ => {}
        }
        return;
    };
    {
        let mut seen = ctx.seen.lock().unwrap();
        seen.requests += 1;
        if ctx.cfg.crash_after.is_some_and(|n| seen.requests > n) {
            drop(seen);
            die(ctx, 1);
            return;
        }
    }
    match method.as_str() {
        "initialize" => {
            let mut seen = ctx.seen.lock().unwrap();
            seen.initialize += 1;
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
            reply(ctx, &id, json!({ "tools": tools }));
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

async fn call(ctx: &Ctx, id: &Value, msg: &Value) {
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
            let _ = ctx
                .out
                .send(json!({"jsonrpc":"2.0","method":"notifications/tools/list_changed"}));
            reply(ctx, id, text("notified"));
        }
        "log" => {
            let _ = ctx
                .out
                .send(json!({"jsonrpc":"2.0","method":"notifications/message",
                "params":{"level":"info","data":args["text"]}}));
            reply(ctx, id, text("logged"));
        }
        "stats" => {
            let s = ctx.seen.lock().unwrap();
            let v = json!({"initialize":s.initialize,"initialized":s.initialized,
                "cancelled":s.cancelled,"requests":s.requests,"client_info":s.client_info});
            drop(s);
            reply(
                ctx,
                id,
                json!({"content":[{"type":"text","text":v.to_string()}],"structuredContent":v}),
            );
        }
        "exit" => die(ctx, args["code"].as_i64().unwrap_or(1) as i32),
        other => {
            let _ = ctx.out.send(json!({"jsonrpc":"2.0","id":id,
                "error":{"code":-32602,"message":format!("Unknown tool: {other}")}}));
        }
    }
}
