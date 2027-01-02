use super::*;
use std::time::Duration;

use http_body_util::BodyExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::testing::{FakeConfig, FakeEnd, FakeEra, FakeServer};
use crate::{McpVersion, VersionChoice};

type Events = Arc<Mutex<Vec<BridgeEvent>>>;

fn recorder() -> (EventSink, Events) {
    let got: Events = Arc::default();
    let g = got.clone();
    (Arc::new(move |e| g.lock().unwrap().push(e)), got)
}

fn fake(cfg: BridgeConfig) -> (Bridge, tokio::task::JoinHandle<FakeEnd>, Events) {
    let (rd, wr, task) = FakeServer::pipe(FakeConfig::default());
    let (sink, events) = recorder();
    (Bridge::new(rd, wr, cfg, sink), task, events)
}

/// Short timers, for tests that wait them out on purpose: use them only
/// where a timer expiring is the point, since a stall on a loaded runner
/// flips what the test expects otherwise.
fn quick() -> BridgeConfig {
    BridgeConfig {
        probe_timeout: Duration::from_millis(500),
        head_hold: Duration::from_millis(200),
        init_hold: Duration::from_millis(500),
        ..BridgeConfig::default()
    }
}

/// Only the head hold is short: for tests that call a slow tool and take
/// the 200 that follows; everything else is generous.
fn holds() -> BridgeConfig {
    BridgeConfig {
        head_hold: Duration::from_millis(200),
        ..patient()
    }
}

/// Generous timers, for tests that expect answers, not timeouts.
fn patient() -> BridgeConfig {
    BridgeConfig {
        probe_timeout: Duration::from_secs(30),
        head_hold: Duration::from_secs(30),
        init_hold: Duration::from_secs(30),
        ..BridgeConfig::default()
    }
}

/// A header value the way a 2026 client must send it: plain when it can be,
/// else base64 in the `=?base64?...?=` form.
fn header_value(v: &str) -> String {
    use base64::Engine;
    let plain = v.bytes().all(|c| (0x21..0x7f).contains(&c) || c == b' ')
        && v == v.trim()
        && !(v.starts_with("=?base64?") && v.ends_with("?="));
    if plain {
        v.to_owned()
    } else {
        let b64 = base64::engine::general_purpose::STANDARD.encode(v);
        format!("=?base64?{b64}?=")
    }
}

/// The headers a 2026 client sends with `body`; none for anything else.
fn derived(body: &Value) -> Vec<(String, String)> {
    let Some(version) = body["params"]["_meta"][META_VERSION].as_str() else {
        return Vec::new();
    };
    if body.get("id").is_none() {
        return Vec::new();
    }
    let method = body["method"].as_str().unwrap_or("");
    let mut h = vec![
        ("mcp-protocol-version".to_owned(), version.to_owned()),
        ("mcp-method".to_owned(), method.to_owned()),
    ];
    let key = match method {
        "tools/call" | "prompts/get" => Some("name"),
        "resources/read" => Some("uri"),
        _ => None,
    };
    if let Some(v) = key.and_then(|k| body["params"][k].as_str()) {
        h.push(("mcp-name".to_owned(), header_value(v)));
    }
    h
}

fn req(
    method: Method,
    body: Option<&Value>,
    session: Option<&str>,
    accept: &str,
) -> Request<Bytes> {
    let headers = body.map(derived).unwrap_or_default();
    req_with(method, body, session, accept, &headers)
}

fn req_with(
    method: Method,
    body: Option<&Value>,
    session: Option<&str>,
    accept: &str,
    headers: &[(String, String)],
) -> Request<Bytes> {
    let mut b = Request::builder()
        .method(method)
        .uri("/t/mcp")
        .header("accept", accept)
        .header("content-type", "application/json");
    if let Some(s) = session {
        b = b.header(SESSION_HEADER, s);
    }
    for (k, v) in headers {
        b = b.header(k.as_str(), v.as_str());
    }
    b.body(body.map(|v| Bytes::from(v.to_string())).unwrap_or_default())
        .unwrap()
}

const BOTH: &str = "application/json, text/event-stream";

fn post(body: &Value, session: Option<&str>) -> Request<Bytes> {
    req(Method::POST, Some(body), session, BOTH)
}

fn rpc(id: impl Into<Value>, method: &str, params: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"method":method,"params":params})
}

fn tool(id: impl Into<Value>, name: &str, args: Value) -> Value {
    rpc(id, "tools/call", json!({"name":name,"arguments":args}))
}

/// A request as a 2026-07-28 client sends it.
fn stateless(mut msg: Value) -> Value {
    msg["params"]["_meta"] = json!({META_VERSION: "2026-07-28", META_CAPS: {}});
    msg
}

/// The next SSE message, skipping pings; `None` when the stream ended.
async fn next(body: &mut Body) -> Option<Value> {
    loop {
        let frame = tokio::time::timeout(Duration::from_secs(5), body.frame())
            .await
            .expect("an SSE frame within 5 s")?;
        let data = frame.unwrap().into_data().unwrap();
        let s = std::str::from_utf8(&data).unwrap();
        if s.starts_with(':') {
            continue;
        }
        let json = s
            .strip_prefix("event: message\ndata: ")
            .and_then(|r| r.strip_suffix("\n\n"))
            .unwrap_or_else(|| panic!("not an SSE message: {s:?}"));
        return Some(serde_json::from_str(json).unwrap());
    }
}

async fn all(mut resp: Response<Body>) -> Vec<Value> {
    assert_eq!(resp.status(), StatusCode::OK);
    let mut out = Vec::new();
    while let Some(v) = next(resp.body_mut()).await {
        out.push(v);
    }
    out
}

async fn last(resp: Response<Body>) -> Value {
    all(resp).await.pop().expect("a final message")
}

async fn json_body(resp: Response<Body>) -> Value {
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    serde_json::from_slice(&b).unwrap()
}

fn init_msg(id: impl Into<Value>, client: &str) -> Value {
    rpc(
        id,
        "initialize",
        json!({"protocolVersion":"2025-06-18","capabilities":{},
               "clientInfo":{"name":client,"version":"1"}}),
    )
}

async fn init(b: &Bridge, client: &str) -> String {
    let resp = b.handle(post(&init_msg(1, client), None)).await;
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let r = last(resp).await;
    assert_eq!(r["id"], 1);
    assert_eq!(r["result"]["serverInfo"]["name"], "fake-mcp");
    let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    assert_eq!(
        b.handle(post(&note, Some(&sid))).await.status(),
        StatusCode::ACCEPTED
    );
    sid
}

async fn stats(b: &Bridge, sid: &str) -> Value {
    let r = last(
        b.handle(post(&tool(999, "stats", json!({})), Some(sid)))
            .await,
    )
    .await;
    r["result"]["structuredContent"].clone()
}

fn text(r: &Value) -> &str {
    r["result"]["content"][0]["text"].as_str().unwrap_or("")
}

#[tokio::test]
async fn correlation_across_two_sessions_with_clashing_ids() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "alice").await;
    let c = init(&b, "carol").await;
    assert_ne!(a, c);
    // The child saw one handshake: the first client's.
    let s = stats(&b, &a).await;
    assert_eq!(s["initialize"], 1);
    assert_eq!(s["initialized"], 1);
    assert_eq!(s["client_info"]["name"], "alice");

    // Same id from both, concurrently; the slow one answers last.
    let slow = b.handle(post(&tool(7, "slow", json!({"ms": 150})), Some(&a)));
    let fast = b.handle(post(&tool(7, "echo", json!({"text": "carol's"})), Some(&c)));
    let (slow, fast) = tokio::join!(slow, fast);
    let fast = last(fast).await;
    assert_eq!(fast["id"], 7);
    assert_eq!(text(&fast), "carol's");
    let slow = last(slow).await;
    assert_eq!(slow["id"], 7);
    assert_eq!(text(&slow), "slept 150");

    // String ids come back as strings.
    let r = last(
        b.handle(post(&tool("x-1", "echo", json!({"text":"s"})), Some(&c)))
            .await,
    )
    .await;
    assert_eq!(r["id"], "x-1");
}

#[tokio::test]
async fn session_rules() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let call = tool(1, "echo", json!({"text":"hi"}));
    let r = b.handle(post(&call, None)).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    let r = b.handle(post(&call, Some("nope"))).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    assert_eq!(json_body(r).await["error"]["code"], -32001);

    let a = init(&b, "a").await;
    assert_eq!(
        text(&last(b.handle(post(&call, Some(&a))).await).await),
        "hi"
    );
    let r = b.handle(req(Method::DELETE, None, Some(&a), BOTH)).await;
    assert_eq!(r.status(), StatusCode::NO_CONTENT);
    assert_eq!(
        b.handle(post(&call, Some(&a))).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        b.handle(req(Method::GET, None, None, BOTH)).await.status(),
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        b.handle(req(Method::DELETE, None, Some(&a), BOTH))
            .await
            .status(),
        StatusCode::NOT_FOUND
    );
}

#[tokio::test]
async fn a_2026_request_needs_no_session() {
    // No session, the version in `_meta`; passed through as is.
    let (b, _task) = era_fake(FakeEra::Modern);
    let call = tool(1, "echo", json!({"text":"hi"}));
    let r = last(b.handle(post(&stateless(call), None)).await).await;
    assert_eq!(r["id"], 1);
    assert_eq!(text(&r), "hi");
}

#[tokio::test]
async fn idle_and_surplus_sessions_are_dropped() {
    let cfg = BridgeConfig {
        max_sessions: 2,
        session_idle: Duration::from_millis(300),
        ..BridgeConfig::default()
    };
    let (b, _task, _) = fake(cfg);
    let call = tool(1, "echo", json!({"text":"hi"}));
    let s1 = init(&b, "1").await;
    let s2 = init(&b, "2").await;
    // s1 was used more recently than s2.
    assert_eq!(
        b.handle(post(&call, Some(&s1))).await.status(),
        StatusCode::OK
    );
    let s3 = init(&b, "3").await;
    assert_eq!(
        b.handle(post(&call, Some(&s2))).await.status(),
        StatusCode::NOT_FOUND
    );
    // A GET stream keeps a session alive while idle.
    let mut get = b.handle(req(Method::GET, None, Some(&s3), BOTH)).await;
    assert_eq!(get.status(), StatusCode::OK);
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert_eq!(
        b.handle(post(&call, Some(&s1))).await.status(),
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        b.handle(post(&call, Some(&s3))).await.status(),
        StatusCode::OK
    );
    let _ = get.body_mut();
}

#[tokio::test]
async fn progress_tokens_are_mapped_per_session() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let call = |id| {
        let mut m = tool(id, "progress", json!({"steps": 3}));
        m["params"]["_meta"] = json!({"progressToken": "t"});
        m
    };
    let (ra, rc) = tokio::join!(
        b.handle(post(&call(1), Some(&a))),
        b.handle(post(&call(1), Some(&c)))
    );
    for msgs in [all(ra).await, all(rc).await] {
        assert_eq!(msgs.len(), 4, "{msgs:?}");
        for (i, m) in msgs[..3].iter().enumerate() {
            assert_eq!(m["method"], "notifications/progress");
            assert_eq!(m["params"]["progressToken"], "t");
            assert_eq!(m["params"]["progress"], i + 1);
        }
        assert_eq!(text(&msgs[3]), "done");
    }
}

#[tokio::test]
async fn notifications_reach_every_get_stream_and_logging_the_log() {
    let (b, _task, events) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let mut ga = b.handle(req(Method::GET, None, Some(&a), BOTH)).await;
    let mut gc = b.handle(req(Method::GET, None, Some(&c), BOTH)).await;
    assert_eq!(ga.headers()["content-type"], "text/event-stream");
    last(
        b.handle(post(&tool(1, "notify", json!({})), Some(&c)))
            .await,
    )
    .await;
    for g in [&mut ga, &mut gc] {
        let n = next(g.body_mut()).await.unwrap();
        assert_eq!(n["method"], "notifications/tools/list_changed");
    }
    last(
        b.handle(post(&tool(2, "log", json!({"text":"hello log"})), Some(&a)))
            .await,
    )
    .await;
    let n = next(ga.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/message");
    assert!(
        events
            .lock()
            .unwrap()
            .contains(&BridgeEvent::ServerLog("info: hello log".into()))
    );
    // A second GET replaces the first.
    let mut ga2 = b.handle(req(Method::GET, None, Some(&a), BOTH)).await;
    assert!(next(ga.body_mut()).await.is_none());
    last(
        b.handle(post(&tool(3, "notify", json!({})), Some(&c)))
            .await,
    )
    .await;
    assert!(next(ga2.body_mut()).await.is_some());
    // GET needs SSE.
    let r = b
        .handle(req(Method::GET, None, Some(&a), "application/json"))
        .await;
    assert_eq!(r.status(), StatusCode::NOT_ACCEPTABLE);
}

#[tokio::test]
async fn server_requests_go_to_the_caller_and_back() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let mut gc = b.handle(req(Method::GET, None, Some(&c), BOTH)).await;
    let mut ra = b
        .handle(post(&tool(5, "sample", json!({})), Some(&a)))
        .await;
    let ask = next(ra.body_mut()).await.unwrap();
    assert_eq!(ask["method"], "sampling/createMessage");
    let ask_id = ask["id"].clone();
    assert!(ask_id.is_u64(), "the bridge's own id: {ask_id}");
    let answer = json!({"jsonrpc":"2.0","id":ask_id,
        "result":{"role":"assistant","content":{"type":"text","text":"from alice"},"model":"m"}});
    assert_eq!(
        b.handle(post(&answer, Some(&a))).await.status(),
        StatusCode::ACCEPTED
    );
    let r = next(ra.body_mut()).await.unwrap();
    assert_eq!(r["id"], 5);
    assert_eq!(text(&r), "from alice");
    assert!(next(ra.body_mut()).await.is_none());

    // Nothing in flight elsewhere: the newest GET stream gets it. Here the
    // caller asks in JSON mode, so carol's GET stream is the only route.
    let call = b.handle(req(
        Method::POST,
        Some(&tool(6, "sample", json!({}))),
        Some(&a),
        "application/json",
    ));
    let reader = async {
        let ask = next(gc.body_mut()).await.unwrap();
        assert_eq!(ask["method"], "sampling/createMessage");
        let answer = json!({"jsonrpc":"2.0","id":ask["id"],
            "result":{"role":"assistant","content":{"type":"text","text":"from carol"},"model":"m"}});
        b.handle(post(&answer, Some(&c))).await.status()
    };
    let (r, st) = tokio::join!(call, reader);
    assert_eq!(st, StatusCode::ACCEPTED);
    assert_eq!(text(&json_body(r).await), "from carol");

    // Nowhere to send it: the child hears "no client connected".
    drop(gc);
    let r = json_body(
        b.handle(req(
            Method::POST,
            Some(&tool(7, "sample", json!({}))),
            Some(&a),
            "application/json",
        ))
        .await,
    )
    .await;
    assert!(text(&r).contains("no client connected"), "{r}");

    // The bridge answers the child's pings itself.
    let r = last(
        b.handle(post(&tool(8, "ping_client", json!({})), Some(&a)))
            .await,
    )
    .await;
    assert!(text(&r).contains(r#""result":{}"#), "{r}");
}

#[tokio::test]
async fn cancellation_on_a_2025_server() {
    let (b, _task) = era_fake_with(FakeEra::Legacy, holds());
    let a = init(&b, "a").await;
    // 2025: notifications/cancelled, with the client's id.
    let mut r = b
        .handle(post(&tool(9, "slow", json!({"ms": 5000})), Some(&a)))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":9}});
    assert_eq!(
        b.handle(post(&cancel, Some(&a))).await.status(),
        StatusCode::ACCEPTED
    );
    assert!(next(r.body_mut()).await.is_none(), "the stream ends");
    let s = stats(&b, &a).await;
    let cancelled = s["cancelled"].as_array().unwrap();
    assert_eq!(cancelled.len(), 1);
    assert!(cancelled[0].is_u64(), "rewritten to the bridge id");

    // 2025: dropping the stream is not a cancellation.
    let r = b
        .handle(post(&tool(10, "slow", json!({"ms": 50})), Some(&a)))
        .await;
    drop(r);
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert_eq!(
        stats(&b, &a).await["cancelled"].as_array().unwrap().len(),
        1
    );
}

#[tokio::test]
async fn cancellation_on_a_2026_server() {
    // 2026: dropping the stream is one.
    let (b, _task) = era_fake_with(FakeEra::Modern, holds());
    let r = b
        .handle(post(
            &stateless(tool(11, "slow", json!({"ms": 5000}))),
            None,
        ))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    drop(r);
    let mut seen = 0;
    for _ in 0..50 {
        seen = modern_stats(&b).await["cancelled"]
            .as_array()
            .unwrap()
            .len();
        if seen == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(seen, 1);
}

#[tokio::test]
async fn a_slow_get_reader_is_dropped_and_nobody_else_waits() {
    let cfg = BridgeConfig {
        get_budget: 4096,
        ..BridgeConfig::default()
    };
    let (b, _task, _) = fake(cfg);
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let mut slow = b.handle(req(Method::GET, None, Some(&a), BOTH)).await;
    let mut quick = b.handle(req(Method::GET, None, Some(&c), BOTH)).await;
    for i in 0..10 {
        let r = b
            .handle(post(
                &tool(i, "log", json!({"text": "y".repeat(1000)})),
                Some(&c),
            ))
            .await;
        last(r).await;
        // The quick reader keeps up.
        assert_eq!(
            next(quick.body_mut()).await.unwrap()["method"],
            "notifications/message"
        );
    }
    // The slow one got a few and was then closed.
    let mut got = 0;
    while next(slow.body_mut()).await.is_some() {
        got += 1;
    }
    assert!((1..10).contains(&got), "{got}");
}

#[tokio::test]
async fn http_shapes() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let batch = json!([tool(1, "echo", json!({}))]);
    let r = b.handle(post(&batch, Some(&a))).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(r).await["error"]["code"], -32600);
    let mut r = post(&tool(1, "echo", json!({})), Some(&a));
    r.headers_mut()
        .insert("content-type", HeaderValue::from_static("text/plain"));
    assert_eq!(
        b.handle(r).await.status(),
        StatusCode::UNSUPPORTED_MEDIA_TYPE
    );
    let r = b
        .handle(req(
            Method::POST,
            Some(&tool(2, "echo", json!({"text":"j"}))),
            Some(&a),
            "application/json",
        ))
        .await;
    assert_eq!(r.headers()["content-type"], "application/json");
    let v = json_body(r).await;
    assert_eq!(
        (v["id"].clone(), text(&v).to_owned()),
        (json!(2), "j".into())
    );
    let r = b.handle(req(Method::PUT, None, Some(&a), BOTH)).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers()[header::ALLOW], "GET, POST, DELETE");
    let mut bad = post(&json!({}), Some(&a));
    *bad.body_mut() = Bytes::from_static(b"{nope");
    assert_eq!(b.handle(bad).await.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn in_flight_cap() {
    let cfg = BridgeConfig {
        max_in_flight: 2,
        ..BridgeConfig::default()
    };
    let (b, _task, _) = fake(cfg);
    let a = init(&b, "a").await;
    let _r1 = b
        .handle(post(&tool(1, "slow", json!({"ms": 500})), Some(&a)))
        .await;
    let _r2 = b
        .handle(post(&tool(2, "slow", json!({"ms": 500})), Some(&a)))
        .await;
    let r3 = b.handle(post(&tool(3, "echo", json!({})), Some(&a))).await;
    assert_eq!(r3.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn child_death_fails_every_request_in_flight_and_ends_sessions() {
    let (b, task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let mut ga = b.handle(req(Method::GET, None, Some(&a), BOTH)).await;
    let slow = b
        .handle(post(&tool(1, "slow", json!({"ms": 10_000})), Some(&a)))
        .await;
    let exit = b
        .handle(post(&tool(2, "exit", json!({"code": 3})), Some(&c)))
        .await;
    for (r, id) in [(slow, 1), (exit, 2)] {
        let m = last(r).await;
        assert_eq!(m["id"], id);
        assert_eq!(m["error"]["code"], -32603);
        assert_eq!(m["error"]["message"], STOPPED);
    }
    assert!(next(ga.body_mut()).await.is_none(), "GET streams close");
    assert_eq!(task.await.unwrap(), FakeEnd::Exit(3));
    b.closed().await;
    let r = b.handle(post(&tool(3, "echo", json!({})), Some(&a))).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

/// What a child that speaks MCP v2 lists in its `server/discover` answer.
const V2: &[&str] = &["2026-07-28"];

/// A bridge over a pipe the test plays the child on.
struct Scripted {
    b: Bridge,
    events: Events,
    from_bridge:
        tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    to_bridge: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

impl Scripted {
    /// A child no client has reached yet: the test reads and answers
    /// everything itself.
    fn raw(cfg: BridgeConfig) -> Self {
        Self::raw_with_pipe(cfg, 1 << 20)
    }

    /// As [`Scripted::raw`]; `pipe` bytes fit between the bridge and a child
    /// that doesn't read.
    fn raw_with_pipe(cfg: BridgeConfig, pipe: usize) -> Self {
        let (ours, theirs) = tokio::io::duplex(pipe);
        let (rd, wr) = tokio::io::split(ours);
        let (sink, events) = recorder();
        let b = Bridge::new(rd, wr, cfg, sink);
        let (crd, cwr) = tokio::io::split(theirs);
        Self {
            b,
            events,
            from_bridge: tokio::io::BufReader::new(crd).lines(),
            to_bridge: cwr,
        }
    }

    /// A child that answered the probe with -32601: MCP v1, with no
    /// `initialize` accepted yet.
    async fn v1(cfg: BridgeConfig) -> Self {
        let mut t = Self::raw(cfg);
        t.ask();
        t.refuse_probe().await;
        t.settled().await;
        t
    }

    /// A child that answered the probe as one supporting `versions`.
    async fn v2(cfg: BridgeConfig, versions: &[&str]) -> Self {
        let mut t = Self::raw(cfg);
        t.ask();
        t.answer_probe(versions).await;
        t.settled().await;
        t
    }

    /// Makes the bridge ask the child for its version, with a 2026 message
    /// that is never forwarded or noted: a cancellation of nothing.
    fn ask(&self) {
        let b = self.b.clone();
        tokio::spawn(async move { b.handle(post(&enveloped(cancel_note(0)), None)).await });
    }

    /// Returns once the child's answer has decided the verdict.
    async fn settled(&self) {
        for _ in 0..500 {
            if matches!(self.b.state().probe, Probe::Settled(_)) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("the bridge never settled");
    }

    /// Reads the bridge's own `initialize`. Returns it.
    async fn read_own_initialize(&mut self) -> Value {
        let own = self.read().await;
        assert_eq!(own["method"], "initialize");
        assert_eq!(own["params"]["protocolVersion"], "2025-11-25");
        own
    }

    /// Rejects the bridge's own `initialize`, and the one in its own name if
    /// that was a client's, naming no version, which makes it send its
    /// `server/discover`; reads that and checks it is the envelope the bridge
    /// sends. Returns it.
    async fn read_probe(&mut self) -> Value {
        loop {
            let own = self.read_own_initialize().await;
            let reply = err(own["id"].clone(), -32601, "Method not found");
            self.write(format!("{reply}\n").as_bytes()).await;
            if own["params"] == plain_params() {
                break;
            }
        }
        let probe = self.read().await;
        assert_eq!(probe["method"], "server/discover");
        let meta = &probe["params"]["_meta"];
        assert_eq!(meta[META_VERSION], "2026-07-28");
        assert_eq!(meta[META_CAPS], json!({}));
        assert_eq!(meta[META_INFO]["name"], "mcpwarp-stdio-bridge");
        probe
    }

    /// Reads the probe and answers it as an MCP v1 server does: "Method not
    /// found". Returns the probe's id.
    async fn refuse_probe(&mut self) -> u64 {
        let probe = self.read_probe().await;
        let reply = json!({"jsonrpc":"2.0","id":probe["id"],
            "error":{"code":-32601,"message":"Method not found"}});
        self.write(format!("{reply}\n").as_bytes()).await;
        probe["id"].as_u64().unwrap()
    }

    async fn read(&mut self) -> Value {
        let l = tokio::time::timeout(Duration::from_secs(5), self.from_bridge.next_line())
            .await
            .expect("a line within 5 s")
            .unwrap()
            .unwrap();
        serde_json::from_str(&l).unwrap()
    }

    async fn write(&mut self, raw: &[u8]) {
        self.to_bridge.write_all(raw).await.unwrap();
        self.to_bridge.flush().await.unwrap();
    }

    /// Reads the bridge's `server/discover` and answers it as a child that
    /// supports `versions`. Returns the probe's id.
    async fn answer_probe(&mut self, versions: &[&str]) -> u64 {
        let probe = self.read_probe().await;
        let reply = json!({"jsonrpc":"2.0","id":probe["id"],
            "result":{"supportedVersions":versions,"capabilities":{}}});
        self.write(format!("{reply}\n").as_bytes()).await;
        probe["id"].as_u64().unwrap()
    }
}

#[tokio::test]
async fn concurrent_initializes_share_one_handshake() {
    let mut t = Scripted::v1(BridgeConfig::default()).await;
    let b = t.b.clone();
    let first = tokio::spawn({
        let b = b.clone();
        async move { b.handle(post(&init_msg(1, "a"), None)).await }
    });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let second = tokio::spawn({
        let b = b.clone();
        async move { b.handle(post(&init_msg("two", "b"), None)).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let first = first.await.unwrap();
    let sid = first.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let r1 = last(first).await;
    let r2 = last(second.await.unwrap()).await;
    assert_eq!(
        (r1["id"].clone(), r2["id"].clone()),
        (json!(1), json!("two"))
    );
    assert_eq!(r1["result"], r2["result"]);
    // Only the one initialize reached the child.
    let call = tool(5, "echo", json!({}));
    let pending = tokio::spawn({
        let b = b.clone();
        async move { b.handle(post(&call, Some(&sid))).await }
    });
    let next_line = t.read().await;
    assert_eq!(next_line["method"], "tools/call");
    // Answered inside a top-level array, after a banner and a CRLF.
    t.write(b"Server ready!\r\n\x1b[1;32mcoloured\x1b[0m\n\x1b[2K\n")
        .await;
    let long = "z".repeat(crate::stderr::LINE_CAP + 10);
    t.write(format!("{long}\n").as_bytes()).await;
    // JSON that isn't JSON-RPC is noise too, capped the same way.
    let not_rpc = json!({"note": long}).to_string();
    t.write(format!("{not_rpc}\n").as_bytes()).await;
    let reply = json!([{"jsonrpc":"2.0","id":next_line["id"],"result":{"ok":true}}]);
    t.write(format!("{reply}\r\n").as_bytes()).await;
    let r = last(pending.await.unwrap()).await;
    assert_eq!(r["id"], 5);
    assert_eq!(r["result"]["ok"], true);
    // Escapes are stripped; a line that was only one is dropped; a long
    // line is capped like stderr's.
    let noise: Vec<BridgeEvent> = t
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| matches!(e, BridgeEvent::StdoutNoise(_)))
        .cloned()
        .collect();
    assert_eq!(
        noise,
        [
            BridgeEvent::StdoutNoise("Server ready!".into()),
            BridgeEvent::StdoutNoise("coloured".into()),
            BridgeEvent::StdoutNoise(format!("{} …", &long[..crate::stderr::LINE_CAP])),
            BridgeEvent::StdoutNoise(format!("{} …", &not_rpc[..crate::stderr::LINE_CAP]))
        ]
    );
}

#[tokio::test]
async fn oversize_lines_are_dropped_and_reading_goes_on() {
    let mut t = Scripted::v2(
        BridgeConfig {
            max_line: 256,
            ..BridgeConfig::default()
        },
        V2,
    )
    .await;
    let call = stateless(tool(1, "echo", json!({})));
    let b = t.b.clone();
    let pending = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    let mut big = vec![b'x'; 1000];
    big.push(b'\n');
    t.write(&big).await;
    // An unknown id is dropped too.
    t.write(b"{\"jsonrpc\":\"2.0\",\"id\":424242,\"result\":{}}\n")
        .await;
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"small":true}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let r = last(pending.await.unwrap()).await;
    assert_eq!(r["result"]["small"], true);
    let events = t.events.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|e| matches!(e, BridgeEvent::Note(n) if n.contains("too large"))),
        "{events:?}"
    );
}

#[tokio::test]
async fn closing_input_ends_the_childs_stdin() {
    let mut t = Scripted::raw(BridgeConfig::default());
    t.b.close_input();
    let l = tokio::time::timeout(Duration::from_secs(5), t.from_bridge.next_line())
        .await
        .unwrap()
        .unwrap();
    assert!(l.is_none(), "EOF");
    // The child going away closes the bridge.
    t.to_bridge.shutdown().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), t.b.closed())
        .await
        .unwrap();
}

#[tokio::test]
async fn abandoned_streams_free_their_slot_and_can_still_be_cancelled() {
    let cfg = BridgeConfig {
        max_in_flight: 2,
        ..BridgeConfig::default()
    };
    let (b, _task, _) = fake(cfg);
    let a = init(&b, "a").await;
    // Three 2025 requests the client walks away from (not cancellations).
    for id in 1..=3 {
        let r = b
            .handle(post(&tool(id, "slow", json!({"ms": 5000})), Some(&a)))
            .await;
        assert_eq!(r.status(), StatusCode::OK, "request {id}");
        drop(r);
    }
    assert_eq!(b.pending_len(), 0);
    let r = last(
        b.handle(post(&tool(4, "echo", json!({"text":"ok"})), Some(&a)))
            .await,
    )
    .await;
    assert_eq!(text(&r), "ok");
    // A later cancel by the client's own id still reaches the child.
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":2}});
    b.handle(post(&cancel, Some(&a))).await;
    let cancelled = stats(&b, &a).await["cancelled"].clone();
    assert_eq!(cancelled.as_array().unwrap().len(), 1, "{cancelled}");
    assert!(cancelled[0].is_u64());
}

#[tokio::test]
async fn an_over_budget_stream_frees_its_slot() {
    let cfg = BridgeConfig {
        max_in_flight: 2,
        post_budget: 300,
        ..BridgeConfig::default()
    };
    let (b, _task, _) = fake(cfg);
    let a = init(&b, "a").await;
    let mut call = tool(1, "progress", json!({"steps": 40}));
    call["params"]["_meta"] = json!({"progressToken": "t"});
    // Held but never read.
    let _unread = b.handle(post(&call, Some(&a))).await;
    let mut freed = false;
    for _ in 0..100 {
        if b.pending_len() == 0 {
            freed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(freed);
}

#[tokio::test]
async fn a_request_dropped_while_waiting_for_stdin_leaves_nothing_behind() {
    // A child that never reads: one line fills the pipe, one more the queue.
    let mut t = Scripted::raw_with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..BridgeConfig::default()
        },
        64,
    );
    t.ask();
    t.answer_probe(V2).await;
    let big = stateless(tool(1, "echo", json!({"text": "z".repeat(200)})));
    let b = t.b.clone();
    let first = tokio::spawn(async move { b.handle(post(&big, None)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let b = t.b.clone();
    let filler = stateless(tool(2, "echo", json!({})));
    let second = tokio::spawn(async move { b.handle(post(&filler, None)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let blocked = stateless(tool(3, "echo", json!({})));
    let r =
        tokio::time::timeout(Duration::from_millis(100), t.b.handle(post(&blocked, None))).await;
    assert!(r.is_err(), "still waiting for room");
    // Gave up mid-write: only the two that reached the pipe or queue remain.
    assert_eq!(t.b.pending_len(), 2);
    first.abort();
    second.abort();
}

#[tokio::test]
async fn server_requests_skip_stateless_clients_and_dead_streams() {
    let mut t = Scripted::v2(BridgeConfig::default(), V2).await;
    // A 2026 request in flight; the child asks for sampling meanwhile.
    let b = t.b.clone();
    let call = stateless(tool(1, "slow", json!({})));
    let _pending = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.read().await;
    let ask = json!({"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}});
    t.write(format!("{ask}\n").as_bytes()).await;
    let refused = t.read().await;
    assert_eq!(refused["id"], "s1");
    assert_eq!(refused["error"]["message"], "no client connected");
}

#[tokio::test]
async fn only_the_asked_client_may_answer_and_a_gone_one_is_refused() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let c = init(&b, "c").await;
    let mut ga = b.handle(req(Method::GET, None, Some(&a), BOTH)).await;
    let call = b.handle(req(
        Method::POST,
        Some(&tool(1, "sample", json!({}))),
        Some(&c),
        "application/json",
    ));
    let other = async {
        let ask = next(ga.body_mut()).await.unwrap();
        // Carol can't answer a request sent to alice.
        let forged = json!({"jsonrpc":"2.0","id":ask["id"],
            "result":{"role":"assistant","content":{"type":"text","text":"forged"},"model":"m"}});
        b.handle(post(&forged, Some(&c))).await;
        // Alice walks away instead of answering.
        drop(ga);
    };
    let (r, ()) = tokio::join!(call, other);
    let r = json_body(r).await;
    assert!(text(&r).contains("no client connected"), "{r}");
}

#[tokio::test]
async fn null_ids_and_refused_sse_are_handled() {
    let (b, _task, _) = fake(BridgeConfig::default());
    let a = init(&b, "a").await;
    let r = b
        .handle(post(&tool(Value::Null, "echo", json!({})), Some(&a)))
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert_eq!(json_body(r).await["error"]["code"], -32600);
    let r = b
        .handle(req(
            Method::POST,
            Some(&tool(2, "echo", json!({"text":"j"}))),
            Some(&a),
            "application/json, text/event-stream;q=0",
        ))
        .await;
    assert_eq!(r.headers()["content-type"], "application/json");
}

#[tokio::test]
async fn stateless_clients_cannot_cancel_each_others_requests() {
    let (b, _task) = era_fake_with(FakeEra::Modern, holds());
    let held = b
        .handle(post(&stateless(tool(7, "slow", json!({"ms": 5000}))), None))
        .await;
    assert_eq!(held.status(), StatusCode::OK);
    // Another stateless client guesses the id.
    let mut guess =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":7}});
    guess["params"]["_meta"] = json!({META_VERSION: "2026-07-28"});
    assert_eq!(
        b.handle(post(&guess, None)).await.status(),
        StatusCode::ACCEPTED
    );
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(modern_stats(&b).await["cancelled"], json!([]));
    assert_eq!(b.pending_len(), 1);
    drop(held);
}

/// A scripted MCP v1 child with a 2025 session already set up.
async fn scripted_session(cfg: BridgeConfig) -> (Scripted, String) {
    let mut t = Scripted::v1(cfg).await;
    let b = t.b.clone();
    let pending = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let resp = pending.await.unwrap();
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    last(resp).await;
    (t, sid)
}

#[tokio::test]
async fn a_server_request_that_overflows_a_post_stream_takes_the_request_with_it() {
    let (mut t, sid) = scripted_session(BridgeConfig {
        post_budget: 300,
        ..BridgeConfig::default()
    })
    .await;
    // Held, never read.
    let _held =
        t.b.handle(post(&tool(1, "slow", json!({})), Some(&sid)))
            .await;
    t.read().await;
    assert_eq!(t.b.pending_len(), 1);
    let pad = "p".repeat(400);
    for id in ["s1", "s2"] {
        let ask =
            json!({"jsonrpc":"2.0","id":id,"method":"sampling/createMessage","params":{"pad":pad}});
        t.write(format!("{ask}\n").as_bytes()).await;
    }
    // The first fits an empty queue; the second overflows and is refused...
    let refused = t.read().await;
    assert_eq!(refused["id"], "s2");
    assert_eq!(refused["error"]["code"], -32603);
    // ...and the request whose stream it was no longer holds a slot.
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn an_overflowing_stateless_stream_is_cancelled_at_the_child() {
    let mut t = Scripted::v2(
        BridgeConfig {
            post_budget: 300,
            ..patient()
        },
        V2,
    )
    .await;
    let mut call = stateless(tool(1, "slow", json!({})));
    call["params"]["_meta"]["progressToken"] = json!("t");
    let b = t.b.clone();
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    let token = fwd["params"]["_meta"]["progressToken"].clone();
    let pad = "p".repeat(400);
    for i in 1..=2 {
        let p = json!({"jsonrpc":"2.0","method":"notifications/progress",
            "params":{"progressToken":token,"progress":i,"message":pad}});
        t.write(format!("{p}\n").as_bytes()).await;
    }
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert_eq!(t.b.pending_len(), 0);
    drop(held);
}

// Protocol-version matrix: 2025 (`initialize`, sessions) and 2026-07-28
// (stateless, `_meta` on every request) clients against children of each era.
// The bridge translates nothing; these pin what each pairing does.

/// How long to wait for a reply that is expected never to come.
const SILENCE: Duration = Duration::from_millis(300);

fn era_bridge_with(
    cfg: FakeConfig,
    bridge: BridgeConfig,
) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    let (rd, wr, task) = FakeServer::pipe(cfg);
    (Bridge::new(rd, wr, bridge, recorder().0), task)
}

fn era_fake_with(era: FakeEra, bridge: BridgeConfig) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    era_bridge_with(
        FakeConfig {
            era,
            ..FakeConfig::default()
        },
        bridge,
    )
}

fn era_fake(era: FakeEra) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    era_fake_with(era, patient())
}

/// The `initialize` error of a 2026-only child: it names what it supports.
fn init_refused(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32601,
        "message":"Method not found: initialize (supported versions: 2026-07-28)",
        "data":{"supported":["2026-07-28"]}}})
}

/// What a `Modern` fake answers `init_msg`'s `initialize`.
fn fake_rejection(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32022,
        "message":"connection is serving the 2026-07-28 protocol; the initialize handshake is not accepted",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}})
}

/// What the bridge answers `init_msg`'s `initialize` for a child that speaks
/// MCP v2 (protocol 2026-07-28) only.
fn refused_initialize(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32022,
        "message":"This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake.",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}})
}

/// What the bridge answers any other 2025 POST for such a child; a
/// notification has no `id` member.
fn refused_v1_request(id: Option<Value>) -> Value {
    let mut body = json!({"jsonrpc":"2.0","error":{"code":-32600,
        "message":"This server speaks MCP v2 (protocol 2026-07-28) and does not accept older MCP v1 requests.",
        "data":{"supported":["2026-07-28"]}}});
    if let Some(id) = id {
        body["id"] = id;
    }
    body
}

const NO_SESSIONS_TEXT: &str =
    "This server speaks MCP v2 (protocol 2026-07-28), which has no sessions and no GET stream.\n";

fn post_json(body: &Value, session: Option<&str>) -> Request<Bytes> {
    req(Method::POST, Some(body), session, "application/json")
}

/// What the HTTP client sees: status, content type, the one JSON-RPC message.
#[derive(Debug)]
struct Wire {
    status: StatusCode,
    ctype: String,
    body: Value,
}

async fn wire(mut resp: Response<Body>) -> Wire {
    let status = resp.status();
    let ctype = resp
        .headers()
        .get(header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let body = if ctype == "text/event-stream" {
        let mut msgs = Vec::new();
        while let Some(v) = next(resp.body_mut()).await {
            msgs.push(v);
        }
        assert_eq!(msgs.len(), 1, "{msgs:?}");
        msgs.remove(0)
    } else {
        json_body(resp).await
    };
    Wire {
        status,
        ctype,
        body,
    }
}

/// Both HTTP forms of one request: SSE first, then `Accept: application/json`.
async fn both_forms(b: &Bridge, msg: &Value, session: Option<&str>) -> (Wire, Wire) {
    let sse = wire(b.handle(post(msg, session)).await).await;
    let json = wire(b.handle(post_json(msg, session)).await).await;
    (sse, json)
}

fn expect(w: &Wire, status: StatusCode, ctype: &str, body: Value) {
    assert_eq!(w.status, status, "{w:?}");
    assert_eq!(w.ctype, ctype, "{w:?}");
    assert_eq!(w.body, body, "{w:?}");
}

const SSE: &str = "text/event-stream";
const JSON_TYPE: &str = "application/json";

fn err(id: impl Into<Value>, code: i32, message: &str) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":code,"message":message}})
}

/// What the bridge answers a 2026 request for a child it took for a 2025 one.
fn refused_legacy(id: impl Into<Value>) -> Value {
    err(
        id,
        -32600,
        "This server speaks MCP v1 (protocol 2025-11-25 and earlier) and does not accept MCP v2 requests.",
    )
}

/// The same refusal for a 2026 notification: no `id` member at all.
fn expect_refused_legacy_notification(w: &Wire) {
    let error = refused_legacy(0)["error"].clone();
    expect(
        w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        json!({"jsonrpc":"2.0","error":error}),
    );
}

async fn modern_stats(b: &Bridge) -> Value {
    let r = last(
        b.handle(post(&stateless(tool(900, "stats", json!({}))), None))
            .await,
    )
    .await;
    r["result"]["structuredContent"].clone()
}

async fn modern_list(b: &Bridge, id: u64) -> Value {
    last(
        b.handle(post(&stateless(rpc(id, "tools/list", json!({}))), None))
            .await,
    )
    .await
}

// Cell 1: 2025 client, 2025-only child.

#[tokio::test]
async fn matrix_2025_client_on_2025_child_works() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let sid = init(&b, "legacy-client").await;
    let r = last(
        b.handle(post(&rpc(2, "tools/list", json!({})), Some(&sid)))
            .await,
    )
    .await;
    assert_eq!(r["id"], 2);
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 9);
    assert!(r["result"].get("resultType").is_none());
}

// Cell 2: 2025 client, 2026-only child.

#[tokio::test]
async fn matrix_2025_client_on_2026_child_is_refused_by_the_child_then_by_the_bridge() {
    let (b, _task) = era_fake(FakeEra::Modern);
    for (id, body) in [(1, fake_rejection(1)), (2, refused_initialize(2))] {
        let resp = b.handle(post(&init_msg(id, "legacy-client"), None)).await;
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        expect(&wire(resp).await, StatusCode::BAD_REQUEST, JSON_TYPE, body);
    }
    // Only the first `initialize` and this call reached the child.
    let s = modern_stats(&b).await;
    assert_eq!(s["requests"], 2);
    assert_eq!(s["initialize"], 0);
    assert!(b.state().sessions.is_empty());
}

// Cell 3: 2026 client, 2025-only child.

#[tokio::test]
async fn matrix_2026_client_on_2025_child_gets_a_400_that_is_not_a_modern_error() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let discover = stateless(rpc(1, "server/discover", json!({})));
    let w = wire(b.handle(post(&discover, None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let list = stateless(rpc(2, "tools/list", json!({})));
    let w = wire(b.handle(post(&list, None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    // The child saw the bridge's `initialize` and nothing else; a 2025 client
    // gets its cached result.
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
}

// Cell 4: 2026 client, 2026-only child.

#[tokio::test]
async fn matrix_2026_client_on_2026_child_works() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let r = last(
        b.handle(post(
            &stateless(rpc("d", "server/discover", json!({}))),
            None,
        ))
        .await,
    )
    .await;
    assert_eq!(r["id"], "d");
    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(r["result"]["supportedVersions"], json!(["2026-07-28"]));
    assert_eq!(
        r["result"]["_meta"]["io.modelcontextprotocol/serverInfo"]["name"],
        "fake-mcp"
    );
    assert_eq!(r["result"]["ttlMs"], 0);
    assert_eq!(r["result"]["cacheScope"], "public");
    let r = modern_list(&b, 2).await;
    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(r["result"]["ttlMs"], 0);
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 9);
    let r = last(
        b.handle(post(
            &stateless(tool(3, "echo", json!({"text":"hi"}))),
            None,
        ))
        .await,
    )
    .await;
    assert_eq!(text(&r), "hi");
    assert_eq!(
        order(&modern_stats(&b).await),
        [
            "initialize",
            "server/discover",
            "tools/list",
            "tools/call",
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn matrix_2026_client_dropping_its_stream_sends_the_child_a_cancellation_for_the_forwarded_id()
 {
    // Existing tests pin the drop-to-cancel mechanics on 2025 children;
    // this pins what a 2026 child receives: the request with its `_meta`
    // intact, and a cancellation naming the id the bridge forwarded (not the
    // client's).
    let mut t = Scripted::v2(holds(), V2).await;
    let b = t.b.clone();
    let call = stateless(tool(7, "slow", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "tools/call");
    assert_ne!(fwd["id"], 7);
    assert_eq!(fwd["params"]["_meta"][META_VERSION], "2026-07-28");
    assert_eq!(fwd["params"]["_meta"][META_CAPS], json!({}));
    drop(held.await.unwrap());
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert!(cancel["params"]["reason"].is_string());
    assert!(cancel.get("id").is_none());
    assert_eq!(t.b.pending_len(), 0);
}

/// The methods a fake saw, in arrival order, from its `stats`.
fn order(stats: &Value) -> Vec<&str> {
    stats["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect()
}

async fn post_wire(b: &Bridge, msg: &Value) -> Wire {
    wire(b.handle(post(msg, None)).await).await
}

/// Whether the child's answer decided that it is served as MCP v1.
fn is_settled_legacy(b: &Bridge) -> bool {
    b.state().probe == Probe::Settled(Verdict::Legacy)
}

// Cell 3b: 2026 client, 2025-only child that never answers before `initialize`.
// The bridge's own `initialize` is what it does answer.

#[tokio::test]
async fn matrix_2026_client_on_a_silent_2025_child_gets_the_400_without_a_timeout() {
    let (b, _task) = era_fake(FakeEra::LegacySilent);
    let started = Instant::now();
    let msg = stateless(rpc(1, "server/discover", json!({})));
    let (sse, json) = both_forms(&b, &msg, None).await;
    expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(b.pending_len(), 0);
}

// Concurrent handshakes that the child rejects.

#[tokio::test]
async fn concurrent_initializes_the_child_rejects_all_get_a_400_and_no_session() {
    let mut t = Scripted::v1(BridgeConfig::default()).await;
    let first = tokio::spawn({
        let b = t.b.clone();
        async move { b.handle(post(&init_msg(1, "a"), None)).await }
    });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let second = tokio::spawn({
        let b = t.b.clone();
        async move { b.handle(post(&init_msg("two", "b"), None)).await }
    });
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.write(format!("{}\n", init_refused(fwd["id"].clone())).as_bytes())
        .await;
    let (first, second) = (first.await.unwrap(), second.await.unwrap());
    for r in [&first, &second] {
        assert!(!r.headers().contains_key(SESSION_HEADER));
    }
    expect(
        &wire(first).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        init_refused(1),
    );
    expect(
        &wire(second).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        init_refused("two"),
    );
    assert!(t.b.state().sessions.is_empty());

    // It named only 2026 versions: the bridge refuses a third one itself.
    expect(
        &post_wire(&t.b, &init_msg(3, "c")).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(3),
    );
    assert!(nothing_more(&mut t).await, "the third was forwarded");
}

#[tokio::test]
async fn a_2026_request_ignores_the_session_header() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(tool(1, "echo", json!({"text":"hi"})));
    let (sse, json) = both_forms(&b, &msg, Some("nope")).await;
    for (w, ctype) in [(&sse, SSE), (&json, JSON_TYPE)] {
        assert_eq!(
            (w.status, w.ctype.as_str()),
            (StatusCode::OK, ctype),
            "{w:?}"
        );
        assert_eq!(text(&w.body), "hi");
    }
}

// HTTP status of error replies, in both response forms. The errors a 2026
// server reports by status get it; every other error of the child travels in
// a 200.

#[tokio::test]
async fn http_status_a_2025_child_refuses_2026_requests_with_a_400_that_is_not_a_modern_error() {
    // Legacy servers answer an unknown pre-initialize request with either
    // -32601 or -32602. A 2026 HTTP server answers -32601 with a 404, so a
    // client that read it would take the legacy child for a modern one; the
    // bridge answers all three the same way, with an error that is none of
    // the modern ones.
    let msg = stateless(rpc(1, "server/discover", json!({})));
    for pre_init_code in [None, Some(-32601), Some(-32602)] {
        let (b, _task) = era_bridge_with(
            FakeConfig {
                era: FakeEra::Legacy,
                pre_init_code,
                ..FakeConfig::default()
            },
            patient(),
        );
        let (sse, json) = both_forms(&b, &msg, None).await;
        expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
        expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    }
}

#[tokio::test]
async fn http_status_a_2026_childs_unsupported_version_is_a_400() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let mut msg = stateless(rpc(1, "tools/list", json!({})));
    msg["params"]["_meta"][META_VERSION] = json!("2025-06-18");
    let (sse, json) = both_forms(&b, &msg, None).await;
    let body = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32022,
        "message":"Unsupported protocol version",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}});
    expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, body.clone());
    expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, body);
}

#[tokio::test]
async fn http_status_a_2026_request_without_capabilities_is_a_400_and_never_reaches_the_child() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let mut msg = stateless(rpc(1, "tools/list", json!({})));
    msg["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove(META_CAPS);
    let (sse, json) = both_forms(&b, &msg, None).await;
    let body = err(
        1,
        -32602,
        "Missing io.modelcontextprotocol/clientCapabilities in _meta",
    );
    expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, body.clone());
    expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, body);
    // The bridge's `initialize` and this call: the refused requests never
    // arrived.
    assert_eq!(modern_stats(&b).await["requests"], 2);
}

#[tokio::test]
async fn http_status_the_refusal_of_initialize_by_a_2026_child_is_a_400_without_a_session_id() {
    let (b, _task) = era_fake(FakeEra::Modern);
    modern_list(&b, 9).await;
    // The bridge's own error, in both forms.
    for accept in [BOTH, "application/json"] {
        let resp = b
            .handle(req(
                Method::POST,
                Some(&init_msg(1, "legacy-client")),
                None,
                accept,
            ))
            .await;
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        let w = wire(resp).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_initialize(1),
        );
    }
}

#[tokio::test]
async fn http_status_the_bridges_own_errors_are_4xx_json_in_both_forms() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let call = tool(1, "echo", json!({}));
    let batch = json!([call.clone()]);
    let cases = [
        (
            &call,
            Some("nope"),
            StatusCode::NOT_FOUND,
            err(Value::Null, -32001, "Session not found"),
        ),
        (
            &call,
            None,
            StatusCode::BAD_REQUEST,
            err(Value::Null, -32600, "Bad Request: missing Mcp-Session-Id"),
        ),
        (
            &batch,
            None,
            StatusCode::BAD_REQUEST,
            err(
                Value::Null,
                -32600,
                "Batches are not supported; send one message per request.",
            ),
        ),
    ];
    for (msg, session, status, body) in cases {
        let (sse, json) = both_forms(&b, msg, session).await;
        expect(&sse, status, JSON_TYPE, body.clone());
        expect(&json, status, JSON_TYPE, body);
    }
}

// The probe: the bridge's own `server/discover`, sent when the child rejects
// its `initialize` naming no version, and what it makes of the answer.

fn modern_call(id: u64, text: &str) -> Value {
    stateless(tool(id, "echo", json!({"text": text})))
}

/// The child's side of one forwarded `echo`.
async fn answer_echo(t: &mut Scripted) {
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "tools/call");
    let text = fwd["params"]["arguments"]["text"].clone();
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],
        "result":{"content":[{"type":"text","text":text}]}});
    t.write(format!("{reply}\n").as_bytes()).await;
}

fn verdict_of(b: &Bridge) -> Verdict {
    match &b.state().probe {
        Probe::Settled(verdict) => verdict.clone(),
        _ => panic!("no verdict yet"),
    }
}

async fn until_modern(b: &Bridge) {
    for _ in 0..500 {
        if matches!(b.state().probe, Probe::Settled(Verdict::Modern { .. })) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the verdict never became modern");
}

/// A scripted child that answers the probe of one request with `reply`
/// (an object without `jsonrpc` or `id`).
async fn answered_probe(reply: Value) -> (Scripted, tokio::task::JoinHandle<Response<Body>>) {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let call = modern_call(1, "x");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let probe = t.read_probe().await;
    let mut reply = reply;
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = probe["id"].clone();
    t.write(format!("{reply}\n").as_bytes()).await;
    (t, task)
}

#[tokio::test]
async fn the_probe_is_sent_once_and_requests_wait_behind_it() {
    let mut t = Scripted::raw(BridgeConfig::default());
    let tasks: Vec<_> = (1..=3)
        .map(|i| {
            let b = t.b.clone();
            let call = modern_call(i, &format!("r{i}"));
            tokio::spawn(async move { b.handle(post(&call, None)).await })
        })
        .collect();
    let probe = t.read_probe().await;
    assert!(nothing_more(&mut t).await, "nothing but the probe");
    assert_eq!(t.b.pending_len(), 0, "the probe takes no slot");

    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    for _ in 0..3 {
        answer_echo(&mut t).await;
    }
    for (i, task) in (1..=3).zip(tasks) {
        let r = last(task.await.unwrap()).await;
        assert_eq!(
            (r["id"].clone(), text(&r)),
            (json!(i), format!("r{i}").as_str())
        );
    }
}

#[tokio::test]
async fn a_silent_legacy_child_is_taken_legacy_when_the_probe_times_out() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(t.b.pending_len(), 0);

    // Cached: answered at once. The probe is not cancelled, and the child
    // hears nothing more.
    let started = Instant::now();
    let w = wire(t.b.handle(post_json(&modern_call(2, "y"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    assert!(started.elapsed() < Duration::from_millis(200));
    assert!(nothing_more(&mut t).await);
    assert_eq!(t.b.pending_len(), 0);
    assert_eq!(probe["id"], json!(PROBE_ID));
    assert_eq!(t.b.state().probe, Probe::Silent);
}

/// True if the child gets no line within [`SILENCE`].
async fn nothing_more(t: &mut Scripted) -> bool {
    tokio::time::timeout(SILENCE, t.from_bridge.next_line())
        .await
        .is_err()
}

#[tokio::test]
async fn a_late_probe_answer_upgrades_the_verdict() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(nothing_more(&mut t).await, "the probe is not cancelled");

    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    until_modern(&t.b).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(2, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
    assert_eq!(versions(&t.events), [McpVersion::V1, McpVersion::V2]);
    let notes = t.events.lock().unwrap();
    assert!(
        notes
            .iter()
            .any(|e| matches!(e, BridgeEvent::Note(n) if n.contains("late"))),
        "{notes:?}"
    );
}

#[tokio::test]
async fn a_late_v1_probe_answer_settles_v1_and_logs_the_verdict() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

    t.write(&discover_error(&probe["id"], -32601)).await;
    for _ in 0..500 {
        if is_settled_legacy(&t.b) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(is_settled_legacy(&t.b));
    let w = wire(t.b.handle(post(&modern_call(2, "y"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    assert!(nothing_more(&mut t).await, "no second probe");
    assert_eq!(
        server_notes(&t.events),
        [
            "No answer from the server within 0.5 s; serving it as MCP v1 until it answers.",
            "The server speaks MCP v1 (protocol 2025-11-25 and earlier).",
        ]
    );
    assert_eq!(versions(&t.events), [McpVersion::V1], "reported once");
}

#[tokio::test]
async fn a_late_upgrade_does_not_replay_requests_refused_while_legacy() {
    let mut t = Scripted::raw(quick());
    let refused: Vec<_> = (1..=2)
        .map(|i| {
            let b = t.b.clone();
            let call = stateless(tool(i, "refused_tool", json!({})));
            tokio::spawn(async move { b.handle(post(&call, None)).await })
        })
        .collect();
    let probe = t.read_probe().await;
    for (i, task) in (1..=2).zip(refused) {
        let w = wire(task.await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(i));
    }
    assert!(nothing_more(&mut t).await, "the probe is not cancelled");

    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    until_modern(&t.b).await;
    assert!(nothing_more(&mut t).await, "a refused request was replayed");
    assert_eq!(t.b.pending_len(), 0);

    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "third"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["params"]["arguments"]["text"], "third");
    assert!(fwd["id"].as_u64().unwrap() > probe["id"].as_u64().unwrap());
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"content":[]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    assert_eq!(last(task.await.unwrap()).await["id"], 3);
}

#[tokio::test]
async fn a_slow_starting_modern_child_is_upgraded_once_it_answers() {
    let (b, _task) = era_bridge_with(
        FakeConfig {
            era: FakeEra::Modern,
            boot: Some(Duration::from_millis(2000)),
            ..FakeConfig::default()
        },
        quick(),
    );
    let started = Instant::now();
    let w = wire(b.handle(post(&modern_call(1, "x"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(started.elapsed() >= Duration::from_millis(400));
    // The bridge's own `initialize` awaits its late answer.
    assert_eq!(b.pending_len(), 1);
    until_modern(&b).await;
    // Served now; the child never heard a cancellation, nor the refused request.
    let s = modern_stats(&b).await;
    assert_eq!(order(&s), ["initialize", "tools/call"]);
    assert_eq!(
        text(&last(b.handle(post(&modern_call(2, "y"), None)).await).await),
        "y"
    );
}

#[tokio::test]
async fn a_late_modern_answer_after_a_successful_handshake_does_not_flip_the_verdict() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let old = t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

    // A 2025 client initializes the child meanwhile.
    let b = t.b.clone();
    let handshake = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    last(handshake.await.unwrap()).await;

    // Only now the first probe's answer arrives: it is dropped.
    let late = json!({"jsonrpc":"2.0","id":old["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{late}\n").as_bytes()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let w = wire(t.b.handle(post(&modern_call(3, "z"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(3));
    assert!(nothing_more(&mut t).await, "no second probe");
    assert_eq!(
        server_notes(&t.events),
        [
            "No answer from the server within 0.5 s; serving it as MCP v1 until it answers.",
            "The server speaks MCP v1 (protocol 2025-11-25 and earlier).",
        ]
    );
}

#[tokio::test]
async fn a_child_that_exits_during_the_probe_fails_the_waiters_with_503() {
    let mut t = Scripted::raw(BridgeConfig::default());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    t.read_probe().await;
    t.to_bridge.shutdown().await.unwrap();
    let r = task.await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_dual_child_is_served_as_v1_whichever_client_comes_first() {
    for era in [FakeEra::Dual, FakeEra::DualStudio] {
        for modern_first in [false, true] {
            let (rd, wr, _task) = FakeServer::pipe(FakeConfig {
                era,
                ..FakeConfig::default()
            });
            let (sink, events) = recorder();
            let b = Bridge::new(rd, wr, patient(), sink);
            assert!(versions(&events).is_empty(), "undecided before any client");
            let list = stateless(rpc(1, "tools/list", json!({})));
            if modern_first {
                let w = post_wire(&b, &list).await;
                expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
            }
            let sid = init(&b, "legacy-client").await;
            let w = post_wire(&b, &list).await;
            expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
            assert_eq!(
                order(&stats(&b, &sid).await),
                ["initialize", "notifications/initialized", "tools/call"],
                "{era:?}, 2026 client first: {modern_first}"
            );
            assert_eq!(versions(&events), [McpVersion::V1]);
        }
    }
}

#[tokio::test]
async fn an_answer_to_the_probe_naming_both_eras_is_modern_and_keeps_only_the_2026_versions() {
    let reply = json!({"result":{"supportedVersions":["2026-07-28","2025-11-25"]}});
    let (mut t, task) = answered_probe(reply).await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
}

#[tokio::test]
async fn an_unsupported_version_error_to_the_probe_is_modern_and_keeps_only_the_2026_versions() {
    let reply = json!({"error":{"code":-32022,"message":"Unsupported protocol version",
        "data":{"supported":["2026-07-28","2025-06-18"]}}});
    let (mut t, task) = answered_probe(reply).await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    assert_eq!(versions(&t.events), [McpVersion::V2]);
}

#[tokio::test]
async fn header_and_capability_errors_to_the_probe_are_legacy() {
    for code in [-32020, -32021] {
        let reply = json!({"error":{"code":code,"message":"nope"}});
        let (t, task) = answered_probe(reply).await;
        let w = wire(task.await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
        assert_eq!(verdict_of(&t.b), Verdict::Legacy);
    }
}

#[tokio::test]
async fn any_error_answer_to_the_probe_is_final_legacy_and_is_never_asked_again() {
    for code in [-32603, -32602, -32600, -32022] {
        let reply = json!({"error":{"code":code,"message":"nope"}});
        let (mut t, task) = answered_probe(reply).await;
        let w = wire(task.await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
        assert!(is_settled_legacy(&t.b));
        // A later 2026 request is refused at once, with no second probe.
        let w = wire(t.b.handle(post(&modern_call(2, "y"), None)).await).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
        assert!(nothing_more(&mut t).await, "{code}: a second probe");
    }
}

#[tokio::test]
async fn a_result_without_supported_versions_is_legacy() {
    let (t, task) = answered_probe(json!({"result":{"ok":true}})).await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);
    let reply = json!({"error":{"code":-32601,"message":"Method not found"}});
    let (t, task) = answered_probe(reply).await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);
}

// A client that can do both eras: tries 2026, falls back on the 400.

#[tokio::test]
async fn a_dual_era_client_falls_back_to_initialize_on_a_legacy_child() {
    for era in [FakeEra::Legacy, FakeEra::LegacySilent] {
        let (b, _task) = era_fake(era);
        let w = wire(
            b.handle(post(&stateless(rpc(1, "tools/list", json!({}))), None))
                .await,
        )
        .await;
        assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
        let code = w.body["error"]["code"].as_i64().unwrap();
        assert!(
            ![-32601, -32602, -32020, -32021, -32022].contains(&code),
            "{w:?}"
        );
        let sid = init(&b, "dual-client").await;
        let r = last(
            b.handle(post(&rpc(3, "tools/list", json!({})), Some(&sid)))
                .await,
        )
        .await;
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 9);
    }
}

// Head-hold: a 2026 server's errors get their HTTP status when the child's
// first message comes within `head_hold`; later ones stay inside the 200.

fn failing(id: u64, code: i64, ms: u64, steps: u64, token: bool) -> Value {
    let mut call = stateless(tool(
        id,
        "fail",
        json!({"code": code, "ms": ms, "steps": steps}),
    ));
    if token {
        call["params"]["_meta"]["progressToken"] = json!("tok");
    }
    call
}

#[tokio::test]
async fn a_modern_error_inside_the_window_gets_its_http_status() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let mut wrong = stateless(rpc(1, "tools/list", json!({})));
    wrong["params"]["_meta"][META_VERSION] = json!("2025-06-18");
    let (sse, json) = both_forms(&b, &wrong, None).await;
    for w in [&sse, &json] {
        assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
        assert_eq!(w.ctype, JSON_TYPE);
        assert_eq!(w.body["error"]["code"], -32022);
    }
    let unknown = stateless(rpc(2, "nope/method", json!({})));
    let (sse, json) = both_forms(&b, &unknown, None).await;
    for w in [&sse, &json] {
        assert_eq!(w.status, StatusCode::NOT_FOUND, "{w:?}");
        assert_eq!(w.ctype, JSON_TYPE);
        assert_eq!(w.body["id"], 2);
        assert_eq!(w.body["error"]["code"], -32601);
    }
    assert_eq!(b.pending_len(), 0);
}

#[tokio::test]
async fn an_error_after_the_window_stays_in_the_200_for_sse_only() {
    // The head goes out at 200 ms, the error comes at 1.5 s: a stall of over
    // a second on either side is needed to change the outcome.
    let (b, _task) = era_fake_with(FakeEra::Modern, holds());
    let slow = failing(1, -32601, 1500, 0, false);
    let (sse, json) = tokio::join!(
        async { wire(b.handle(post(&slow, None)).await).await },
        async { wire(b.handle(post_json(&slow, None)).await).await },
    );
    expect(&sse, StatusCode::OK, SSE, err(1, -32601, "failed as asked"));
    expect(
        &json,
        StatusCode::NOT_FOUND,
        JSON_TYPE,
        err(1, -32601, "failed as asked"),
    );
}

#[tokio::test]
async fn progress_before_an_error_commits_the_200() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let resp = b.handle(post(&failing(1, -32022, 0, 1, true), None)).await;
    assert_eq!(resp.status(), StatusCode::OK);
    let msgs = all(resp).await;
    assert_eq!(msgs.len(), 2, "{msgs:?}");
    assert_eq!(msgs[0]["method"], "notifications/progress");
    assert_eq!(msgs[0]["params"]["progressToken"], "tok");
    assert_eq!(msgs[1]["error"]["code"], -32022);
}

#[tokio::test]
async fn progress_streams_at_once_after_the_head_is_committed() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let mut call = stateless(tool(1, "slow", json!({})));
    call["params"]["_meta"]["progressToken"] = json!("tok");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    let token = fwd["params"]["_meta"]["progressToken"].clone();
    let progress = json!({"jsonrpc":"2.0","method":"notifications/progress",
        "params":{"progressToken":token,"progress":1}});
    t.write(format!("{progress}\n").as_bytes()).await;
    let mut resp = task.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], SSE);
    let first = next(resp.body_mut()).await.unwrap();
    assert_eq!(first["params"]["progressToken"], "tok");
    // Committed: a second one goes straight out, with no result yet.
    let progress = json!({"jsonrpc":"2.0","method":"notifications/progress",
        "params":{"progressToken":token,"progress":2}});
    t.write(format!("{progress}\n").as_bytes()).await;
    let second = next(resp.body_mut()).await.unwrap();
    assert_eq!(second["params"]["progress"], 2);
    let result = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"content":[]}});
    t.write(format!("{result}\n").as_bytes()).await;
    let last = next(resp.body_mut()).await.unwrap();
    assert_eq!(last["id"], 1);
    assert!(next(resp.body_mut()).await.is_none());
}

#[tokio::test]
async fn a_client_leaving_during_the_hold_cancels_the_request() {
    let mut t = Scripted::v2(
        BridgeConfig {
            head_hold: Duration::from_secs(5),
            ..patient()
        },
        V2,
    )
    .await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let fwd = t.read().await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(t.b.pending_len(), 1);
    task.abort();
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn invalid_params_stay_in_the_200() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let call = stateless(tool(1, "no_such_tool", json!({})));
    let (sse, json) = both_forms(&b, &call, None).await;
    let body = err(1, -32602, "Unknown tool: no_such_tool");
    expect(&sse, StatusCode::OK, SSE, body.clone());
    expect(&json, StatusCode::OK, JSON_TYPE, body);
}

// A child that refuses `initialize`: what the bridge makes of it.

#[tokio::test]
async fn a_provisional_session_is_removed_when_the_late_initialize_reply_is_a_rejection() {
    let mut t = Scripted::v1(quick()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    // No reply within `init_hold`: the head goes out with a session.
    let mut resp = task.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    assert_eq!(resp.headers()[header::CONTENT_TYPE], SSE);
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    assert!(t.b.state().sessions.contains_key(&sid));

    t.write(format!("{}\n", init_bad_params(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(
        next(resp.body_mut()).await.unwrap(),
        init_bad_params(json!(1))
    );
    assert!(next(resp.body_mut()).await.is_none());
    assert!(!t.b.state().sessions.contains_key(&sid));
    // Nothing is remembered: the next initialize is forwarded.
    let b = t.b.clone();
    let _next = tokio::spawn(async move { b.handle(post(&init_msg(2, "b"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
}

#[tokio::test]
async fn a_provisional_session_is_kept_when_the_late_initialize_reply_is_a_result() {
    let mut t = Scripted::v1(quick()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let mut resp = task.await.unwrap();
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    assert_eq!(next(resp.body_mut()).await.unwrap()["id"], 1);
    assert!(next(resp.body_mut()).await.is_none());
    assert!(t.b.state().sessions.contains_key(&sid));
    let b = t.b.clone();
    let call = post(&tool(2, "echo", json!({"text":"hi"})), Some(&sid));
    let task = tokio::spawn(async move { b.handle(call).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "hi");
}

#[tokio::test]
async fn a_child_that_dies_during_initialize_gets_a_503_and_no_session() {
    let mut t = Scripted::v1(BridgeConfig::default()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
    t.to_bridge.shutdown().await.unwrap();
    let resp = task.await.unwrap();
    assert_eq!(resp.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    assert!(t.b.state().sessions.is_empty());
}

#[tokio::test]
async fn an_initialize_rejection_naming_modern_versions_settles_a_probe_that_only_timed_out() {
    let mut t = Scripted::raw(BridgeConfig {
        probe_timeout: Duration::from_millis(500),
        ..patient()
    });
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    t.write(format!("{}\n", init_refused(fwd["id"].clone())).as_bytes())
        .await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, init_refused(2));
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    // Modern requests go through now, without a new probe.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
}

#[tokio::test]
async fn an_initialize_rejection_naming_modern_versions_overrides_a_legacy_answer_to_the_probe() {
    let mut t = Scripted::v1(patient()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    t.write(format!("{}\n", init_refused(fwd["id"].clone())).as_bytes())
        .await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, init_refused(2));
    assert_eq!(versions(&t.events), [McpVersion::V1, McpVersion::V2]);
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
}

#[tokio::test]
async fn a_rejected_initialize_on_a_v1_child_is_a_400_and_asks_nothing_more() {
    for (code, message) in [(-32602, "bad params"), (-32601, "Method not found")] {
        let mut t = Scripted::v1(patient()).await;
        let b = t.b.clone();
        let started = Instant::now();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
        let fwd = t.read().await;
        let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
            "error":{"code":code,"message":message}});
        t.write(format!("{rejection}\n").as_bytes()).await;
        let w = wire(task.await.unwrap()).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            err(1, code, message),
        );
        assert!(started.elapsed() < Duration::from_secs(5));
        assert!(nothing_more(&mut t).await, "no server/discover was written");
        assert!(is_settled_legacy(&t.b));
        assert!(t.b.state().sessions.is_empty());
    }
}

#[tokio::test]
async fn a_successful_sse_initialize_does_not_wait_for_init_hold() {
    let mut t = Scripted::v1(patient()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    // `init_hold` is 30 s here.
    let resp = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the head without waiting for init_hold")
        .unwrap();
    assert!(resp.headers().contains_key(SESSION_HEADER));
    assert_eq!(last(resp).await["id"], 1);
}

#[tokio::test]
async fn an_initialize_its_client_cancels_and_leaves_is_never_cancelled_at_the_child() {
    let mut t = Scripted::v1(quick()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    // No reply within `init_hold`: the head goes out with a session.
    let resp = task.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    // The session is valid, and a cancel that names nothing it may cancel
    // is accepted and dropped.
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}});
    assert_eq!(
        t.b.handle(post(&cancel, Some(&sid))).await.status(),
        StatusCode::ACCEPTED
    );
    drop(resp);
    assert!(nothing_more(&mut t).await, "no cancellation was written");
    assert_eq!(t.b.pending_len(), 1);
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    barrier(&mut t).await;
    assert!(matches!(t.b.state().init, Init::Done(_)));
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn an_initialize_whose_client_leaves_during_the_hold_is_never_cancelled_at_the_child() {
    let mut t = Scripted::v1(patient()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(t.b.pending_len(), 1);
    task.abort();
    assert!(task.await.is_err_and(|e| e.is_cancelled()));
    assert!(nothing_more(&mut t).await, "no cancellation was written");
    assert_eq!(t.b.pending_len(), 1);
    assert!(matches!(t.b.state().init, Init::InFlight { .. }));
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    barrier(&mut t).await;
    assert!(matches!(t.b.state().init, Init::Done(_)));
    assert_eq!(t.b.pending_len(), 0);
}

// Mirrored headers and `clientCapabilities` of a 2026 request.

/// Both forms of one 2026 request sent with exactly `headers`.
async fn with_headers(b: &Bridge, msg: &Value, headers: &[(String, String)]) -> (Wire, Wire) {
    let sse = wire(
        b.handle(req_with(Method::POST, Some(msg), None, BOTH, headers))
            .await,
    )
    .await;
    let json = wire(
        b.handle(req_with(
            Method::POST,
            Some(msg),
            None,
            "application/json",
            headers,
        ))
        .await,
    )
    .await;
    (sse, json)
}

fn without(msg: &Value, header: &str) -> Vec<(String, String)> {
    let mut h = derived(msg);
    h.retain(|(k, _)| k != header);
    h
}

fn replaced(msg: &Value, header: &str, value: &str) -> Vec<(String, String)> {
    let mut h = without(msg, header);
    h.push((header.to_owned(), value.to_owned()));
    h
}

fn mismatch(id: u64, message: &str) -> Value {
    err(id, -32020, message)
}

fn expect_both(w: &(Wire, Wire), status: StatusCode, body: Value) {
    expect(&w.0, status, JSON_TYPE, body.clone());
    expect(&w.1, status, JSON_TYPE, body);
}

#[tokio::test]
async fn a_missing_protocol_version_header_is_a_400_header_mismatch() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(rpc(1, "tools/list", json!({})));
    let w = with_headers(&b, &msg, &without(&msg, "mcp-protocol-version")).await;
    let body = mismatch(1, "Header mismatch: MCP-Protocol-Version header is missing");
    expect_both(&w, StatusCode::BAD_REQUEST, body);
    // Only the probe and this call reached the child.
    assert_eq!(modern_stats(&b).await["requests"], 2);
}

#[tokio::test]
async fn a_mismatched_protocol_version_header_is_a_400() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(rpc(1, "tools/list", json!({})));
    let w = with_headers(
        &b,
        &msg,
        &replaced(&msg, "mcp-protocol-version", "2026-07-29"),
    )
    .await;
    let body = mismatch(
        1,
        "Header mismatch: MCP-Protocol-Version header value '2026-07-29' does not match body value '2026-07-28'",
    );
    expect_both(&w, StatusCode::BAD_REQUEST, body);
}

#[tokio::test]
async fn a_missing_or_mismatched_method_header_is_a_400() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(rpc(1, "tools/list", json!({})));
    let w = with_headers(&b, &msg, &without(&msg, "mcp-method")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(1, "Header mismatch: Mcp-Method header is missing"),
    );
    let w = with_headers(&b, &msg, &replaced(&msg, "mcp-method", "tools/List")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(
            1,
            "Header mismatch: Mcp-Method header value 'tools/List' does not match body value 'tools/list'",
        ),
    );
}

#[tokio::test]
async fn header_names_are_case_insensitive() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(tool(1, "echo", json!({"text":"hi"})));
    let headers = [
        ("mcp-PROTOCOL-version", "2026-07-28"),
        ("MCP-METHOD", "tools/call"),
        ("mcp-name", "echo"),
    ]
    .map(|(k, v)| (k.to_owned(), v.to_owned()));
    let (sse, json) = with_headers(&b, &msg, &headers).await;
    assert_eq!((sse.status, text(&sse.body)), (StatusCode::OK, "hi"));
    assert_eq!((json.status, text(&json.body)), (StatusCode::OK, "hi"));
}

#[tokio::test]
async fn mcp_name_is_required_for_named_methods() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(tool(1, "echo", json!({"text":"hi"})));
    let w = with_headers(&b, &msg, &without(&msg, "mcp-name")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(1, "Header mismatch: Mcp-Name header is missing"),
    );
    let w = with_headers(&b, &msg, &replaced(&msg, "mcp-name", "other")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(
            1,
            "Header mismatch: Mcp-Name header value 'other' does not match body value 'echo'",
        ),
    );
    let (sse, json) = with_headers(&b, &msg, &derived(&msg)).await;
    assert_eq!((text(&sse.body), text(&json.body)), ("hi", "hi"));
    // Methods without a name need none.
    let list = stateless(rpc(2, "tools/list", json!({})));
    let (sse, json) = with_headers(&b, &list, &derived(&list)).await;
    assert_eq!((sse.status, json.status), (StatusCode::OK, StatusCode::OK));
}

#[tokio::test]
async fn mcp_name_in_base64_form_is_decoded() {
    let mut t = Scripted::v2(patient(), V2).await;
    let hello = "Hello, 世界";
    let call = |id: u64, name: &str| stateless(tool(id, name, json!({})));
    let send = |t: &Scripted, body: Value, name: &str| {
        let b = t.b.clone();
        let mut headers = without(&body, "mcp-name");
        headers.push(("mcp-name".to_owned(), name.to_owned()));
        let request = req_with(Method::POST, Some(&body), None, BOTH, &headers);
        tokio::spawn(async move { b.handle(request).await })
    };
    let task = send(&t, call(1, hello), "=?base64?SGVsbG8sIOS4lueVjA==?=");
    let fwd = t.read().await;
    assert_eq!(fwd["params"]["name"], hello);
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"content":[]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    assert_eq!(last(task.await.unwrap()).await["id"], 1);

    for (name, message) in [
        (
            "=?base64?Zm9v?=",
            "Header mismatch: Mcp-Name header value 'foo' does not match body value 'Hello, 世界'",
        ),
        (
            "=?base64?!!!?=",
            "Header mismatch: Mcp-Name header value is not valid",
        ),
        (
            "=?BASE64?SGVsbG8sIOS4lueVjA==?=",
            "Header mismatch: Mcp-Name header value '=?BASE64?SGVsbG8sIOS4lueVjA==?=' does not match body value 'Hello, 世界'",
        ),
    ] {
        let w = wire(send(&t, call(2, hello), name).await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, mismatch(2, message));
    }

    // A plain name with a plain header, and a resource URI.
    let task = send(&t, call(3, "plain"), "plain");
    let fwd = t.read().await;
    assert_eq!(fwd["params"]["name"], "plain");
    t.write(format!("{}\n", json!({"jsonrpc":"2.0","id":fwd["id"],"result":{}})).as_bytes())
        .await;
    assert_eq!(last(task.await.unwrap()).await["id"], 3);
    let read = |id: u64| stateless(rpc(id, "resources/read", json!({"uri":"file:///a b"})));
    let task = send(&t, read(4), "file:///a b");
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "resources/read");
    t.write(format!("{}\n", json!({"jsonrpc":"2.0","id":fwd["id"],"result":{}})).as_bytes())
        .await;
    assert_eq!(last(task.await.unwrap()).await["id"], 4);
    let w = wire(send(&t, read(5), "file:///other").await.unwrap()).await;
    let message = "Header mismatch: Mcp-Name header value 'file:///other' does not match body value 'file:///a b'";
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, mismatch(5, message));
}

#[tokio::test]
async fn a_legacy_child_answers_400_minus_32600_whatever_the_headers() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    // No MCP headers and no `clientCapabilities`: still the legacy refusal.
    let mut msg = stateless(rpc(1, "tools/list", json!({})));
    msg["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove(META_CAPS);
    let w = with_headers(&b, &msg, &[]).await;
    expect_both(&w, StatusCode::BAD_REQUEST, refused_legacy(1));
    init(&b, "dual-client").await;
}

#[tokio::test]
async fn notification_posts_are_not_header_checked() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let note = json!({"jsonrpc":"2.0","method":"notifications/something",
        "params":{"_meta":{META_VERSION: "2026-07-28"}}});
    let r = b
        .handle(req_with(Method::POST, Some(&note), None, BOTH, &[]))
        .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
}

#[tokio::test]
async fn the_bridges_own_probe_is_not_header_checked() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let call = modern_call(1, "x");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    // The probe carries `_meta` but no headers, and is never refused.
    t.answer_probe(&["2026-07-28"]).await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
}

#[tokio::test]
async fn a_header_failure_takes_no_slot() {
    let (b, _task) = era_fake_with(
        FakeEra::Modern,
        BridgeConfig {
            max_in_flight: 1,
            ..holds()
        },
    );
    let held = b
        .handle(post(&stateless(tool(1, "slow", json!({"ms": 5000}))), None))
        .await;
    assert_eq!(held.status(), StatusCode::OK);
    assert_eq!(b.pending_len(), 1);
    let msg = stateless(rpc(2, "tools/list", json!({})));
    let w = with_headers(&b, &msg, &without(&msg, "mcp-method")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(2, "Header mismatch: Mcp-Method header is missing"),
    );
    // The slot really is taken.
    let r = b.handle(post(&msg, None)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn prompts_get_needs_its_mcp_name() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(rpc(1, "prompts/get", json!({"name":"greeting"})));
    // The child has no prompts: -32601 from it means the headers passed.
    let (sse, json) = with_headers(&b, &msg, &derived(&msg)).await;
    for w in [&sse, &json] {
        assert_eq!(w.status, StatusCode::NOT_FOUND, "{w:?}");
        assert_eq!(w.body["error"]["code"], -32601);
    }
    let w = with_headers(&b, &msg, &without(&msg, "mcp-name")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(1, "Header mismatch: Mcp-Name header is missing"),
    );
    let w = with_headers(&b, &msg, &replaced(&msg, "mcp-name", "other")).await;
    expect_both(
        &w,
        StatusCode::BAD_REQUEST,
        mismatch(
            1,
            "Header mismatch: Mcp-Name header value 'other' does not match body value 'greeting'",
        ),
    );
}

/// A named method whose body has no name gives the header nothing to mirror
/// (the spec derives `Mcp-Name` from `params.name` / `params.uri`), so the
/// bridge leaves it to the child, which knows what the malformed params are.
#[tokio::test]
async fn a_named_method_without_a_name_in_the_body_is_left_to_the_child() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = stateless(rpc(1, "tools/call", json!({})));
    let (sse, json) = with_headers(&b, &msg, &derived(&msg)).await;
    for w in [&sse, &json] {
        assert_eq!(w.status, StatusCode::OK, "{w:?}");
        assert_eq!(w.body["error"]["code"], -32602);
    }
}

/// Two notifications to a child that does not read: one fills the pipe, the
/// other the one-line queue, so the next write waits for room.
async fn fill_stdin(t: &Scripted) {
    let pad = "p".repeat(100);
    for n in ["one", "two"] {
        let b = t.b.clone();
        let body = json!({"jsonrpc":"2.0","method":"notifications/x",
            "params":{"_meta":{META_VERSION:"2026-07-28"},"n":n,"pad":pad}});
        tokio::spawn(async move { b.write(&body).await });
        tokio::time::sleep(Duration::from_millis(30)).await;
    }
}

#[tokio::test]
async fn a_provisional_session_ends_with_an_error_event_when_the_child_dies() {
    let mut t = Scripted::v1(quick()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
    let mut resp = task.await.unwrap();
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    t.to_bridge.shutdown().await.unwrap();
    assert_eq!(
        next(resp.body_mut()).await.unwrap(),
        stopped_error(&json!(1))
    );
    assert!(next(resp.body_mut()).await.is_none());
    assert!(!t.b.state().sessions.contains_key(&sid));
}

#[tokio::test]
async fn a_provisional_session_ends_with_an_error_event_when_the_first_initialize_never_got_out() {
    // Two lines fill the pipe and the queue; the first `initialize` then
    // waits for stdin room while a second caller queues behind it.
    let mut t = Scripted::raw_with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..quick()
        },
        32,
    );
    t.ask();
    t.refuse_probe().await;
    t.settled().await;
    fill_stdin(&t).await;
    let b = t.b.clone();
    let first = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let b = t.b.clone();
    let second = tokio::spawn(async move { b.handle(post(&init_msg(2, "b"), None)).await });
    // The second caller's head goes out at `init_hold`, with a session.
    let mut resp = second.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    first.abort();
    assert_eq!(
        next(resp.body_mut()).await.unwrap(),
        stopped_error(&json!(2))
    );
    assert!(next(resp.body_mut()).await.is_none());
    assert!(!t.b.state().sessions.contains_key(&sid));
}

#[tokio::test]
async fn a_provisional_session_cannot_join_a_later_handshake() {
    let mut t = Scripted::v1(patient()).await;
    let b = t.b.clone();
    let _first = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
    let (sink, stream) = Sink::new(1024, true);
    let stale = Handshake {
        generation: 0,
        msg: init_msg(9, "b"),
        sink,
    };
    let r =
        t.b.commit_provisional(&stale, stream, DropGuard::new(|| {}));
    assert!(r.is_err());
    assert!(t.b.state().sessions.is_empty());
}

// `subscriptions/listen` (2026-07-28).

fn listen(id: impl Into<Value>, filter: Value) -> Value {
    stateless(rpc(
        id,
        "subscriptions/listen",
        json!({"notifications": filter}),
    ))
}

#[tokio::test]
async fn a_listen_to_a_legacy_child_gets_the_400() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let (sse, json) = both_forms(&b, &listen(1, json!({"toolsListChanged": true})), None).await;
    expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let sid = init(&b, "a").await;
    let s = stats(&b, &sid).await;
    // `initialize` and this call: the listens never arrived.
    assert_eq!(s["requests"], 2);
}

#[tokio::test]
async fn a_listen_without_sse_is_a_406_and_never_reaches_the_child() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = listen(1, json!({"toolsListChanged": true}));
    let w = wire(b.handle(post_json(&msg, None)).await).await;
    expect(
        &w,
        StatusCode::NOT_ACCEPTABLE,
        JSON_TYPE,
        err(1, -32600, LISTEN_NEEDS_SSE),
    );
    let s = modern_stats(&b).await;
    // The bridge's `initialize` and the stats call.
    assert_eq!(s["requests"], 2);
    assert_eq!(s["listens"], 0);
}

#[tokio::test]
async fn a_listen_to_a_child_without_it_is_a_404() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let msg = listen(1, json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "subscriptions/listen");
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"no listening here"}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::NOT_FOUND,
        JSON_TYPE,
        err(1, -32601, "no listening here"),
    );
}

#[tokio::test]
async fn a_listen_waits_behind_the_probe_and_counts_only_once_forwarded() {
    let mut t = Scripted::raw(BridgeConfig {
        max_listens: 1,
        ..patient()
    });
    let mut tasks = Vec::new();
    for uri in ["file:///a", "file:///b"] {
        let b = t.b.clone();
        let msg = listen(uri, json!({"resourceSubscriptions": [uri]}));
        tasks.push((
            uri,
            tokio::spawn(async move { b.handle(post(&msg, None)).await }),
        ));
    }
    let probe = t.read_probe().await;
    let more = tokio::time::timeout(SILENCE, t.from_bridge.next_line()).await;
    assert!(more.is_err(), "only the probe is written: {more:?}");
    // Two listens wait, and neither holds a slot of the one `max_listens` has.
    assert_eq!(t.b.state().open_listens(), 0);
    assert_eq!(t.b.pending_len(), 0);

    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "subscriptions/listen");
    assert_eq!(t.b.state().open_listens(), 1);
    // The other found the one slot taken.
    let won = fwd["params"]["notifications"]["resourceSubscriptions"][0]
        .as_str()
        .unwrap();
    let (lost, winner): (Vec<_>, Vec<_>) = tasks.into_iter().partition(|(uri, _)| *uri != won);
    let r = tokio::time::timeout(Duration::from_secs(5), lost.into_iter().next().unwrap().1)
        .await
        .expect("a refusal within 5 s")
        .unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"Too many subscriptions.\n");
    assert_eq!(t.b.state().open_listens(), 1);
    winner.into_iter().for_each(|(_, h)| h.abort());
}

/// Opens a listen and takes its acknowledgement, checking the tag.
async fn open_listen(b: &Bridge, id: impl Into<Value>, filter: Value) -> (Response<Body>, Value) {
    let id = id.into();
    let mut r = b.handle(post(&listen(id.clone(), filter), None)).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], SSE);
    let ack = next(r.body_mut()).await.expect("an acknowledgement");
    assert_eq!(ack["method"], "notifications/subscriptions/acknowledged");
    assert_eq!(ack["params"]["_meta"][META_SUBSCRIPTION], id);
    (r, ack)
}

/// `true` if nothing but pings arrives for `d` and the stream stays open.
async fn quiet(body: &mut Body, d: Duration) -> bool {
    tokio::time::timeout(d, next(body)).await.is_err()
}

fn tagged(method: &str, sub: &Value, mut params: Value) -> Value {
    params["_meta"] = json!({META_SUBSCRIPTION: sub});
    json!({"jsonrpc":"2.0","method":method,"params":params})
}

/// Returns once the bridge has handled everything the child wrote before.
async fn barrier(t: &mut Scripted) {
    t.write(b"{\"jsonrpc\":\"2.0\",\"id\":\"barrier\",\"method\":\"ping\"}\n")
        .await;
    assert_eq!(t.read().await["id"], "barrier");
}

/// A scripted MCP v2 child that has taken a listen and acknowledged it; the
/// client's response, the listen as the child saw it, and the child's ack.
async fn scripted_listen(
    t: &mut Scripted,
    id: impl Into<Value>,
    filter: Value,
) -> (Response<Body>, Value) {
    let b = t.b.clone();
    let msg = listen(id, filter);
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "subscriptions/listen");
    let ack = tagged(
        "notifications/subscriptions/acknowledged",
        &fwd["id"],
        json!({"notifications": {}}),
    );
    t.write(format!("{ack}\n").as_bytes()).await;
    (task.await.unwrap(), fwd)
}

#[tokio::test]
async fn listen_delivers_the_ack_and_notifications_tagged_with_the_clients_id() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let filter = json!({"toolsListChanged": true, "promptsListChanged": true});
    let (mut l, ack) = open_listen(&b, "sub-a", filter).await;
    assert_eq!(
        ack["params"]["notifications"],
        json!({"toolsListChanged": true})
    );
    let notify = stateless(tool(2, "notify", json!({})));
    last(b.handle(post(&notify, None)).await).await;
    let n = next(l.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/tools/list_changed");
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], "sub-a");
    assert!(quiet(l.body_mut(), SILENCE).await);
}

#[tokio::test]
async fn listen_ids_are_rewritten_both_ways() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let filter = json!({"resourceSubscriptions": ["file:///x"]});
    let msg = listen("L", filter.clone());
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "subscriptions/listen");
    let sub = fwd["id"].clone();
    assert!(sub.is_u64());
    assert_eq!(fwd["params"]["notifications"], filter);
    assert_eq!(fwd["params"]["_meta"][META_VERSION], "2026-07-28");

    let ack = tagged(
        "notifications/subscriptions/acknowledged",
        &sub,
        json!({"notifications": filter}),
    );
    t.write(format!("{ack}\n").as_bytes()).await;
    let mut r = task.await.unwrap();
    let ack = next(r.body_mut()).await.unwrap();
    assert_eq!(ack["params"]["_meta"][META_SUBSCRIPTION], "L");
    assert_eq!(ack["params"]["notifications"], filter);

    let n = tagged(
        "notifications/resources/updated",
        &sub,
        json!({"uri": "file:///x"}),
    );
    t.write(format!("{n}\n").as_bytes()).await;
    let n = next(r.body_mut()).await.unwrap();
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], "L");
    assert_eq!(n["params"]["uri"], "file:///x");

    let end = json!({"jsonrpc":"2.0","id":sub,
        "result":{"resultType":"complete","_meta":{META_SUBSCRIPTION: sub}}});
    t.write(format!("{end}\n").as_bytes()).await;
    let end = next(r.body_mut()).await.unwrap();
    assert_eq!(end["id"], "L");
    assert_eq!(end["result"]["resultType"], "complete");
    assert_eq!(end["result"]["_meta"][META_SUBSCRIPTION], "L");
    assert!(next(r.body_mut()).await.is_none());
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn two_listeners_are_isolated_even_with_the_same_id() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let (mut a, _) = open_listen(&b, 1, json!({"toolsListChanged": true})).await;
    let (mut c, ack) = open_listen(&b, 1, json!({"resourceSubscriptions": ["file:///x"]})).await;
    assert_eq!(
        ack["params"]["notifications"],
        json!({"resourceSubscriptions": ["file:///x"]})
    );
    let notify = stateless(tool(2, "notify", json!({})));
    last(b.handle(post(&notify, None)).await).await;
    let n = next(a.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/tools/list_changed");
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], 1);
    assert!(quiet(c.body_mut(), SILENCE).await);

    let touch = stateless(tool(3, "touch", json!({"uri": "file:///x"})));
    assert_eq!(
        text(&last(b.handle(post(&touch, None)).await).await),
        "touched 1"
    );
    let n = next(c.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/resources/updated");
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], 1);
    assert_eq!(n["params"]["uri"], "file:///x");
    assert!(quiet(a.body_mut(), SILENCE).await);
}

#[tokio::test]
async fn closing_a_listen_cancels_it_at_the_child_and_frees_its_entry() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let (l, _) = open_listen(&b, 1, json!({"toolsListChanged": true})).await;
    assert_eq!(modern_stats(&b).await["listens"], 1);
    drop(l);
    let mut s = Value::Null;
    for _ in 0..50 {
        s = modern_stats(&b).await;
        if s["cancelled"].as_array().is_some_and(|c| c.len() == 1) && s["listens"] == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(s["cancelled"].as_array().unwrap().len(), 1, "{s}");
    assert_eq!(s["listens"], 0);
    assert_eq!(b.pending_len(), 0);
}

#[tokio::test]
async fn closing_a_listen_sends_the_child_a_cancellation_for_the_forwarded_id() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    drop(r);
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert!(cancel["params"]["reason"].is_string());
    assert!(cancel.get("id").is_none());
    assert_eq!(t.b.pending_len(), 0);

    // Late traffic for it is dropped.
    let late = tagged("notifications/tools/list_changed", &fwd["id"], json!({}));
    t.write(format!("{late}\n").as_bytes()).await;
    let end = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"resultType":"complete"}});
    t.write(format!("{end}\n").as_bytes()).await;
    barrier(&mut t).await;
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_slow_listener_is_cut_and_cancelled_at_the_child() {
    let mut t = Scripted::v2(
        BridgeConfig {
            get_budget: 4096,
            ..patient()
        },
        V2,
    )
    .await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    let sub = fwd["id"].clone();
    // Not read until the stream is cut.
    for _ in 0..10 {
        let n = tagged(
            "notifications/tools/list_changed",
            &sub,
            json!({"pad": "p".repeat(1000)}),
        );
        t.write(format!("{n}\n").as_bytes()).await;
    }
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], sub);
    assert_eq!(t.b.pending_len(), 0);
    let mut got = Vec::new();
    while let Some(m) = next(r.body_mut()).await {
        got.push(m);
    }
    assert!((2..=10).contains(&got.len()), "{} messages", got.len());
    assert!(got.iter().all(|m| m.get("id").is_none()));
}

#[tokio::test]
async fn a_listen_stream_outlives_the_head_hold() {
    let mut t = Scripted::v2(
        BridgeConfig {
            head_hold: Duration::from_millis(200),
            ping_interval: Duration::from_millis(100),
            ..patient()
        },
        V2,
    )
    .await;
    let b = t.b.clone();
    let msg = listen("L", json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    let fwd = t.read().await;
    let mut r = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("a head within 5 s")
        .unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], SSE);
    let frame = tokio::time::timeout(Duration::from_secs(5), r.body_mut().frame())
        .await
        .expect("a frame within 5 s")
        .unwrap()
        .unwrap()
        .into_data()
        .unwrap();
    assert!(frame.starts_with(b":"), "{frame:?}");

    let sub = fwd["id"].clone();
    let ack = tagged(
        "notifications/subscriptions/acknowledged",
        &sub,
        json!({"notifications": {}}),
    );
    t.write(format!("{ack}\n").as_bytes()).await;
    let ack = next(r.body_mut()).await.unwrap();
    assert_eq!(ack["params"]["_meta"][META_SUBSCRIPTION], "L");
    tokio::time::sleep(Duration::from_millis(300)).await;
    let n = tagged("notifications/tools/list_changed", &sub, json!({}));
    t.write(format!("{n}\n").as_bytes()).await;
    let n = next(r.body_mut()).await.unwrap();
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], "L");
    assert_eq!(t.b.pending_len(), 1);
}

#[tokio::test]
async fn tagged_notifications_never_reach_get_streams() {
    let (mut t, sid) = scripted_session(patient()).await;
    let mut g = t.b.handle(req(Method::GET, None, Some(&sid), BOTH)).await;
    for sub in [json!(999), json!("x")] {
        let n = tagged("notifications/tools/list_changed", &sub, json!({}));
        t.write(format!("{n}\n").as_bytes()).await;
    }
    t.write(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n")
        .await;
    let n = next(g.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/tools/list_changed");
    assert!(n.pointer("/params/_meta").is_none());
    assert!(quiet(g.body_mut(), SILENCE).await);
}

#[tokio::test]
async fn child_exit_ends_listens_without_an_error() {
    let (b, task) = era_fake(FakeEra::Modern);
    let (mut l, _) = open_listen(&b, 1, json!({"toolsListChanged": true})).await;
    let exit = stateless(tool(2, "exit", json!({"code": 3})));
    let r = last(b.handle(post(&exit, None)).await).await;
    assert_eq!(r["error"]["message"], STOPPED);
    assert!(next(l.body_mut()).await.is_none());
    assert_eq!(task.await.unwrap(), FakeEnd::Exit(3));
}

#[tokio::test]
async fn the_childs_graceful_end_reaches_the_client_with_its_ids() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let (mut l, _) = open_listen(&b, "s", json!({"toolsListChanged": true})).await;
    let end = stateless(tool(2, "unlisten", json!({"mode": "result"})));
    last(b.handle(post(&end, None)).await).await;
    let m = next(l.body_mut()).await.unwrap();
    assert_eq!(m["id"], "s");
    assert_eq!(m["result"]["resultType"], "complete");
    assert_eq!(m["result"]["_meta"][META_SUBSCRIPTION], "s");
    assert!(next(l.body_mut()).await.is_none());
    // Only dropping the body could make the bridge cancel it.
    drop(l);
    let s = modern_stats(&b).await;
    assert_eq!(s["listens"], 0);
    assert_eq!(s["cancelled"], json!([]));
    assert_eq!(b.pending_len(), 0);
}

#[tokio::test]
async fn a_child_cancelling_a_listen_ends_the_stream() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let (mut l, _) = open_listen(&b, 1, json!({"toolsListChanged": true})).await;
    let end = stateless(tool(2, "unlisten", json!({"mode": "cancel"})));
    last(b.handle(post(&end, None)).await).await;
    assert!(next(l.body_mut()).await.is_none());
    drop(l);
    let s = modern_stats(&b).await;
    assert_eq!(s["cancelled"], json!([]));
    assert_eq!(b.pending_len(), 0);
}

#[tokio::test]
async fn listens_have_their_own_cap_and_leave_requests_room() {
    let (b, _task) = era_fake_with(
        FakeEra::Modern,
        BridgeConfig {
            max_in_flight: 1,
            max_listens: 1,
            ..patient()
        },
    );
    let tools = json!({"toolsListChanged": true});
    let (first, _) = open_listen(&b, 1, tools.clone()).await;
    assert_eq!(modern_list(&b, 2).await["id"], 2);
    let r = b.handle(post(&listen(3, tools.clone()), None)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"Too many subscriptions.\n");
    drop(first);
    for _ in 0..50 {
        if b.pending_len() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(b.pending_len(), 0);
    open_listen(&b, 3, tools).await;
}

#[tokio::test]
async fn a_listen_to_a_slow_booting_child_gets_its_head_once_it_acknowledges() {
    let cfg = BridgeConfig {
        probe_timeout: Duration::from_secs(10),
        head_hold: Duration::from_secs(1),
        ..patient()
    };
    let bound = cfg.probe_timeout + cfg.head_hold;
    let boot = Duration::from_millis(150);
    let (b, _task) = era_bridge_with(
        FakeConfig {
            era: FakeEra::Modern,
            boot: Some(boot),
            ..FakeConfig::default()
        },
        cfg,
    );
    let start = Instant::now();
    let (l, ack) = open_listen(&b, 1, json!({"toolsListChanged": true})).await;
    let took = start.elapsed();
    assert!(
        took >= boot,
        "the head went out before the child booted: {took:?}"
    );
    assert!(
        took < bound,
        "{took:?} is past the probe timeout and the hold"
    );
    assert_eq!(
        ack["params"]["notifications"],
        json!({"toolsListChanged": true})
    );
    drop(l);
}

#[tokio::test]
async fn a_listen_the_child_never_acknowledges_still_gets_its_head_at_the_hold() {
    let hold = Duration::from_millis(300);
    let mut t = Scripted::v2(
        BridgeConfig {
            head_hold: hold,
            ..patient()
        },
        V2,
    )
    .await;
    let b = t.b.clone();
    let msg = listen(1, json!({"toolsListChanged": true}));
    let start = Instant::now();
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    assert_eq!(t.read().await["method"], "subscriptions/listen");
    let r = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("a head within 5 s")
        .unwrap();
    let took = start.elapsed();
    assert!(took >= hold, "{took:?}");
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], SSE);
    assert_eq!(t.b.pending_len(), 1);
}

/// What the child sends to end listen `sub`: its cancel and its result.
fn ending(sub: &Value) -> (Value, Value) {
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":sub}});
    let result = json!({"jsonrpc":"2.0","id":sub,
        "result":{"resultType":"complete","_meta":{META_SUBSCRIPTION: sub}}});
    (cancel, result)
}

/// Nothing more reaches the child for `SILENCE`.
async fn child_hears_nothing(t: &mut Scripted) {
    let more = tokio::time::timeout(SILENCE, t.from_bridge.next_line()).await;
    assert!(more.is_err(), "the bridge wrote: {more:?}");
}

#[tokio::test]
async fn bridge_ids_start_far_above_a_childs_own_ids() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (_r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    let id = fwd["id"].as_u64().unwrap();
    assert!(id > 1 << 30 && id <= i32::MAX as u64, "{id}");
}

#[tokio::test]
async fn a_tag_naming_a_plain_request_is_dropped() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let call = stateless(tool(5, "echo", json!({})));
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    let n = tagged("notifications/tools/list_changed", &fwd["id"], json!({}));
    t.write(format!("{n}\n").as_bytes()).await;
    barrier(&mut t).await;
    assert_eq!(t.b.pending_len(), 1);
    let reply =
        json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"resultType":"complete","content":[]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let mut r = task.await.unwrap();
    let first = next(r.body_mut()).await.unwrap();
    assert_eq!(first["id"], 5, "{first}");
    assert!(next(r.body_mut()).await.is_none());
}

#[tokio::test]
async fn no_cancel_goes_back_after_the_child_ended_a_listen_and_the_client_drops() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    t.write(format!("{}\n", ending(&fwd["id"]).0).as_bytes())
        .await;
    assert!(next(r.body_mut()).await.is_none());
    drop(r);
    barrier(&mut t).await;
    child_hears_nothing(&mut t).await;
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_result_then_a_cancel_from_the_child_keeps_the_graceful_result() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    let (cancel, result) = ending(&fwd["id"]);
    t.write(format!("{result}\n{cancel}\n").as_bytes()).await;
    let m = next(r.body_mut()).await.unwrap();
    assert_eq!(m["id"], "L");
    assert_eq!(m["result"]["_meta"][META_SUBSCRIPTION], "L");
    assert!(next(r.body_mut()).await.is_none());
    drop(r);
    barrier(&mut t).await;
    child_hears_nothing(&mut t).await;
}

#[tokio::test]
async fn a_cancel_before_the_result_ends_the_stream_without_it() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    let (cancel, result) = ending(&fwd["id"]);
    t.write(format!("{cancel}\n{result}\n").as_bytes()).await;
    assert!(next(r.body_mut()).await.is_none());
    barrier(&mut t).await;
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_listen_the_child_cancels_while_the_head_is_held_gets_an_empty_200() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let msg = listen("L", json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    let fwd = t.read().await;
    t.write(format!("{}\n", ending(&fwd["id"]).0).as_bytes())
        .await;
    let mut r = task.await.unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert_eq!(r.headers()[header::CONTENT_TYPE], SSE);
    assert!(next(r.body_mut()).await.is_none());
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn numeric_client_ids_come_back_as_the_same_json_numbers() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, 7, json!({"toolsListChanged": true})).await;
    let sub = fwd["id"].clone();
    assert_ne!(sub.as_u64(), Some(7));
    let ack = next(r.body_mut()).await.unwrap();
    assert_eq!(ack["params"]["_meta"][META_SUBSCRIPTION], json!(7));
    assert!(ack["params"]["_meta"][META_SUBSCRIPTION].is_u64());

    let n = tagged("notifications/tools/list_changed", &sub, json!({}));
    t.write(format!("{n}\n").as_bytes()).await;
    let n = next(r.body_mut()).await.unwrap();
    let tag = &n["params"]["_meta"][META_SUBSCRIPTION];
    assert_eq!((tag, tag.is_u64()), (&json!(7), true));

    let (_, result) = ending(&sub);
    t.write(format!("{result}\n").as_bytes()).await;
    let end = next(r.body_mut()).await.unwrap();
    assert_eq!((&end["id"], end["id"].is_u64()), (&json!(7), true));
    let tag = &end["result"]["_meta"][META_SUBSCRIPTION];
    assert_eq!((tag, tag.is_u64()), (&json!(7), true));
    assert!(next(r.body_mut()).await.is_none());
}

#[tokio::test]
async fn a_float_echo_of_the_subscription_id_is_routed_and_rewritten() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    let sub = fwd["id"].as_u64().unwrap();
    let float = json!(sub as f64);
    assert!(float.is_f64());

    let n = tagged("notifications/tools/list_changed", &float, json!({}));
    t.write(format!("{n}\n").as_bytes()).await;
    let n = next(r.body_mut()).await.unwrap();
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], "L");

    let end = json!({"jsonrpc":"2.0","id":sub,
        "result":{"resultType":"complete","_meta":{META_SUBSCRIPTION: float}}});
    t.write(format!("{end}\n").as_bytes()).await;
    let end = next(r.body_mut()).await.unwrap();
    assert_eq!(end["id"], "L");
    assert_eq!(end["result"]["_meta"][META_SUBSCRIPTION], "L");
}

#[tokio::test]
async fn string_and_fractional_tags_are_dropped() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    let sub = fwd["id"].as_u64().unwrap();
    for tag in [json!(sub.to_string()), json!(sub as f64 + 0.5)] {
        let n = tagged("notifications/tools/list_changed", &tag, json!({}));
        t.write(format!("{n}\n").as_bytes()).await;
    }
    barrier(&mut t).await;
    assert!(quiet(r.body_mut(), SILENCE).await);
    assert_eq!(t.b.state().open_listens(), 1);
}

#[tokio::test]
async fn a_2025_session_posting_listen_is_ordinary_traffic() {
    let (mut t, sid) = scripted_session(patient()).await;
    let b = t.b.clone();
    let call = rpc(5, "subscriptions/listen", json!({"notifications": {}}));
    let task = tokio::spawn(async move { b.handle(post_json(&call, Some(&sid))).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "subscriptions/listen");
    assert!(fwd["params"].get("_meta").is_none());
    assert_eq!(t.b.state().open_listens(), 0);
    assert_eq!(t.b.state().requests_in_flight(), 1);
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::OK,
        JSON_TYPE,
        err(5, -32601, "Method not found"),
    );
}

// Probes that went unanswered: the verdict served meanwhile, and what changes it.

/// For the tests that wait a probe out.
fn short_probe() -> BridgeConfig {
    BridgeConfig {
        probe_timeout: Duration::from_millis(400),
        ..patient()
    }
}

fn discover_result(id: &Value, versions: &[&str]) -> Vec<u8> {
    let reply = json!({"jsonrpc":"2.0","id":id,
        "result":{"supportedVersions":versions,"capabilities":{}}});
    format!("{reply}\n").into_bytes()
}

/// True if the child gets no line within `d`.
async fn nothing_for(t: &mut Scripted, d: Duration) -> bool {
    tokio::time::timeout(d, t.from_bridge.next_line())
        .await
        .is_err()
}

/// A 2026 request that gets the bridge's MCP v1 refusal, a 400.
async fn refused(b: &Bridge, id: u64) {
    let w = wire(b.handle(post(&modern_call(id, "y"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(id));
}

/// As [`refused`], and it did not wait for a probe: only for bridges whose
/// probe timeout is the generous 30 s, far above the bound.
async fn refused_at_once(b: &Bridge, id: u64) {
    let started = Instant::now();
    refused(b, id).await;
    assert!(started.elapsed() < Duration::from_secs(5));
}

/// A child whose first probe went unanswered; returns that probe's id.
async fn after_a_silent_probe(cfg: BridgeConfig) -> (Scripted, Value) {
    let mut t = Scripted::raw(cfg);
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    (t, probe["id"].clone())
}

/// A child whose first probe went unanswered, with the verdict its deadline
/// leaves but without waiting for it (the timeout is the generous 30 s).
async fn silenced_child() -> (Scripted, Value) {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    t.b.deadline_passed();
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    (t, probe["id"].clone())
}

#[tokio::test]
async fn a_second_2026_request_after_the_deadline_sends_no_second_discover() {
    let (mut t, _first) = after_a_silent_probe(short_probe()).await;
    for id in 2..5 {
        refused(&t.b, id).await;
    }
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    assert_eq!(t.b.pending_len(), 0);
    assert_eq!(t.b.state().probe, Probe::Silent);
}

fn init_ok(id: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}})
}

fn init_bad_params(id: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"bad params"}})
}

/// A 2026-only child's rejection of a 2025 `initialize`, naming only 2026
/// versions.
fn init_unsupported(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32022,
        "message":"unsupported protocol version",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}})
}

#[tokio::test]
async fn a_late_probe_answer_while_an_initialize_is_in_flight_counts_until_the_initialize_succeeds()
{
    let (mut t, first) = after_a_silent_probe(short_probe()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    t.write(&discover_result(&first, V2)).await;
    until_modern(&t.b).await;
    let b = t.b.clone();
    let second = tokio::spawn(async move { b.handle(post_json(&init_msg(4, "b"), None)).await });
    until_waiting_for_the_verdict(&t.b, 1).await;
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(task.await.unwrap().status(), StatusCode::OK);
    let second = second.await.unwrap();
    assert!(second.headers().contains_key(SESSION_HEADER));
    assert_eq!(json_body(second).await, init_ok(json!(4)));
    assert!(is_settled_legacy(&t.b));
    refused(&t.b, 3).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    assert_eq!(
        server_notes(&t.events),
        [
            "No answer from the server within 0.4 s; serving it as MCP v1 until it answers.",
            "The server answered late; it speaks MCP v2 (protocol 2026-07-28).",
            "The server speaks MCP v1 (protocol 2025-11-25 and earlier).",
        ]
    );
}

#[tokio::test]
async fn a_client_waiting_for_the_initialize_in_flight_on_a_v2_child_is_refused_when_that_fails() {
    for reply in [init_bad_params, init_unsupported, init_as_v2] {
        let (mut t, first) = after_a_silent_probe(short_probe()).await;
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
        let fwd = t.read().await;
        t.write(&discover_result(&first, V2)).await;
        until_modern(&t.b).await;
        let b = t.b.clone();
        let second =
            tokio::spawn(async move { b.handle(post_json(&init_msg(4, "b"), None)).await });
        until_waiting_for_the_verdict(&t.b, 1).await;
        t.write(format!("{}\n", reply(fwd["id"].clone())).as_bytes())
            .await;
        assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
        let w = wire(second.await.unwrap()).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_initialize(4),
        );
        assert!(nothing_more(&mut t).await);
        assert_eq!(versions(&t.events), [McpVersion::V1, McpVersion::V2]);
    }
}

#[tokio::test]
async fn a_silent_child_rejecting_initialize_with_only_2026_versions_becomes_modern() {
    let (mut t, _first) = after_a_silent_probe(short_probe()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found",
            "data":{"supported":["2026-07-28"]}}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
    assert_eq!(
        server_notes(&t.events),
        [
            "No answer from the server within 0.4 s; serving it as MCP v1 until it answers.",
            "The server answered late; it speaks MCP v2 (protocol 2026-07-28).",
        ]
    );
}

/// Returns once `n` clients wait for the reply to the `initialize` in flight.
async fn until_queued(b: &Bridge, n: usize) {
    for _ in 0..500 {
        if matches!(&b.state().init, Init::InFlight(joined) if joined.waiters.len() == n) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{n} clients never waited");
}

#[tokio::test]
async fn initializes_queued_behind_one_a_silent_child_rejects_as_2026_only_share_its_rejection_and_get_no_session()
 {
    let (mut t, _first) = after_a_silent_probe(short_probe()).await;
    let b = t.b.clone();
    let first = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let mut tasks = vec![(json!(1), first)];
    for (id, client) in [(json!("two"), "b"), (json!(3), "c")] {
        let b = t.b.clone();
        let msg = init_msg(id.clone(), client);
        tasks.push((
            id,
            tokio::spawn(async move { b.handle(post(&msg, None)).await }),
        ));
    }
    until_queued(&t.b, 2).await;
    assert!(
        nothing_more(&mut t).await,
        "the waiting ones are not forwarded"
    );

    t.write(format!("{}\n", init_unsupported(fwd["id"].clone())).as_bytes())
        .await;
    for (id, task) in tasks {
        let resp = task.await.unwrap();
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        expect(
            &wire(resp).await,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            init_unsupported(id),
        );
    }
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    let w = post_wire(&t.b, &init_msg(4, "d")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(4),
    );
    assert!(
        nothing_more(&mut t).await,
        "only the first initialize reached the child"
    );
    assert!(t.b.state().sessions.is_empty());
    let r = t.b.handle(req(Method::GET, None, Some("any"), BOTH)).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(text_body(r).await, NO_SESSIONS_TEXT);
    assert_eq!(versions(&t.events), [McpVersion::V1, McpVersion::V2]);
    assert_eq!(
        client_notes(&t.events)[1..],
        [
            r#"The client "d" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#
        ]
    );
}

#[tokio::test]
async fn a_2025_request_left_running_when_a_silent_child_turns_v2_cannot_be_cancelled_and_still_gets_its_answer()
 {
    let (mut t, _first) = after_a_silent_probe(quick()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    // No reply within `init_hold`: the head goes out with a session.
    let mut handshake = task.await.unwrap();
    assert_eq!(handshake.status(), StatusCode::OK);
    let sid = handshake.headers()[SESSION_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    let mut call =
        t.b.handle(post(&tool(7, "slow", json!({})), Some(&sid)))
            .await;
    assert_eq!(call.status(), StatusCode::OK);
    let leftover = t.read().await;
    assert_eq!(leftover["method"], "tools/call");

    t.write(format!("{}\n", init_unsupported(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(
        next(handshake.body_mut()).await.unwrap(),
        init_unsupported(1)
    );
    assert!(next(handshake.body_mut()).await.is_none());
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    assert!(t.b.state().sessions.is_empty());

    // A 2026 cancel names no 2025 request; a 2025 one is refused.
    let r = t.b.handle(post(&enveloped(cancel_note(7)), None)).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(text_body(r).await, "");
    let w = wire(t.b.handle(post(&cancel_note(7), Some(&sid))).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_v1_request(None),
    );
    assert!(w.body.get("id").is_none(), "{w:?}");
    assert!(nothing_more(&mut t).await, "no cancellation was written");
    assert_eq!(t.b.pending_len(), 1);

    // A server request goes out on the leftover stream; its answer is refused.
    let ask = json!({"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}});
    t.write(format!("{ask}\n").as_bytes()).await;
    let asked = next(call.body_mut()).await.unwrap();
    assert_eq!(asked["method"], "sampling/createMessage");
    let answer = json!({"jsonrpc":"2.0","id":asked["id"],
        "result":{"role":"assistant","content":{"type":"text","text":"x"},"model":"m"}});
    let w = wire(t.b.handle(post(&answer, Some(&sid))).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_v1_request(Some(asked["id"].clone())),
    );
    assert!(nothing_more(&mut t).await, "the answer was not written");

    let reply = json!({"jsonrpc":"2.0","id":leftover["id"],
        "result":{"content":[{"type":"text","text":"done"}]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let r = next(call.body_mut()).await.unwrap();
    assert_eq!((r["id"].clone(), text(&r)), (json!(7), "done"));
    assert!(next(call.body_mut()).await.is_none());
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_listen_on_a_silent_verdict_gets_the_400_and_writes_nothing() {
    let (mut t, _first) = silenced_child().await;
    let started = Instant::now();
    let w = wire(
        t.b.handle(post(&listen(5, json!({"toolsListChanged": true})), None))
            .await,
    )
    .await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(5));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    assert_eq!(t.b.state().open_listens(), 0);
}

// Answers to the probe.

fn error_reply(code: i32) -> Value {
    json!({"error":{"code":code,"message":"x"}})
}

fn discover_error(id: &Value, code: i32) -> Vec<u8> {
    let mut reply = error_reply(code);
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = id.clone();
    format!("{reply}\n").into_bytes()
}

/// A child that answers the probe of a waiting request with `reply`; the
/// request gets its 400 at once, long before the generous probe timeout.
async fn answered_at_once(reply: Value) -> Scripted {
    let (t, task) = answered_probe(reply).await;
    let r = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("the 400 without waiting out the probe")
        .unwrap();
    expect(
        &wire(r).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_legacy(1),
    );
    t
}

#[tokio::test]
async fn every_error_answer_is_final_legacy() {
    for reply in [
        error_reply(-32603),
        error_reply(-32602),
        error_reply(-32600),
        error_reply(-32601),
        error_reply(-32000),
        error_reply(-32019),
        error_reply(42),
        json!({"error":{"message":"no code"}}),
    ] {
        let t = answered_at_once(reply.clone()).await;
        assert!(is_settled_legacy(&t.b), "{reply}");
    }
}

#[tokio::test]
async fn an_error_answer_is_legacy_at_once_for_everyone_waiting_and_never_asked_again() {
    let mut t = Scripted::raw(patient());
    let mut tasks = Vec::new();
    for id in 1..=3 {
        let b = t.b.clone();
        let call = modern_call(id, "x");
        tasks.push(tokio::spawn(
            async move { b.handle(post(&call, None)).await },
        ));
    }
    let probe = t.read_probe().await;
    t.write(&discover_error(&probe["id"], -32602)).await;
    for (i, task) in tasks.into_iter().enumerate() {
        let r = tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .expect("a 400 without waiting out the probe")
            .unwrap();
        let id = i as u64 + 1;
        expect(
            &wire(r).await,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_legacy(id),
        );
    }
    assert!(is_settled_legacy(&t.b));
    assert_eq!(t.b.pending_len(), 0);
    assert_eq!(versions(&t.events), [McpVersion::V1]);

    // Nothing is asked again, however much later.
    refused_at_once(&t.b, 4).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test]
async fn a_legacy_answer_is_never_asked_again_not_even_after_an_initialize_rejection() {
    for reply in [error_reply(-32601), json!({"result":{"capabilities":{}}})] {
        let mut t = answered_at_once(reply.clone()).await;
        assert!(is_settled_legacy(&t.b), "{reply}");
        refused_at_once(&t.b, 2).await;
        assert!(nothing_for(&mut t, Duration::from_millis(80)).await);

        // Nor does a rejection of `initialize` that names no version.
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(3, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["method"], "initialize");
        let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
            "error":{"code":-32601,"message":"Method not found"}});
        t.write(format!("{rejection}\n").as_bytes()).await;
        assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
        assert!(
            nothing_for(&mut t, Duration::from_millis(80)).await,
            "{reply}"
        );
        assert!(is_settled_legacy(&t.b));
    }
}

#[tokio::test]
async fn the_probes_own_timer_after_an_answer_changes_nothing() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read_probe().await;
    t.write(&discover_error(&probe["id"], -32602)).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    let before = t.b.state().probe.clone();
    t.b.deadline_passed();
    assert_eq!(t.b.state().probe, before);
}

#[tokio::test]
async fn error_codes_that_come_back_as_floats_are_read_as_integers() {
    // -32601.0 to the probe: legacy.
    let t = answered_at_once(json!({"error":{"code":-32601.0,"message":"x"}})).await;
    assert!(is_settled_legacy(&t.b));

    // -32022.0 with the versions: modern.
    let (mut t, task) = answered_probe(
        json!({"error":{"code":-32022.0,"message":"x","data":{"supported":["2026-07-28"]}}}),
    )
    .await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );

    // A modern child's float codes map to a status like the integers.
    for (code, status) in [
        (-32601.0, StatusCode::NOT_FOUND),
        (-32021.0, StatusCode::BAD_REQUEST),
    ] {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&modern_call(2, "y"), None)).await });
        let fwd = t.read().await;
        let reply = json!({"jsonrpc":"2.0","id":fwd["id"],
            "error":{"code":code,"message":"x"}});
        t.write(format!("{reply}\n").as_bytes()).await;
        assert_eq!(task.await.unwrap().status(), status, "{code}");
    }
}

// A child that echoes a bridge id through a double.

#[tokio::test]
async fn a_response_whose_id_comes_back_as_a_float_completes_the_request() {
    let mut t = Scripted::v2(patient(), V2).await;
    let b = t.b.clone();
    let call = modern_call(5, "x");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    let id = json!(fwd["id"].as_u64().unwrap() as f64);
    assert!(id.is_f64());
    let reply = json!({"jsonrpc":"2.0","id":id,
        "result":{"resultType":"complete","content":[{"type":"text","text":"x"}]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let r = last(task.await.unwrap()).await;
    assert_eq!(r["id"], json!(5));
    assert_eq!(text(&r), "x");
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_float_request_id_in_a_childs_cancel_ends_the_listen() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    let id = json!(fwd["id"].as_u64().unwrap() as f64);
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}});
    t.write(format!("{cancel}\n").as_bytes()).await;
    assert!(next(r.body_mut()).await.is_none());
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_client_response_to_a_server_request_may_echo_the_id_as_a_float() {
    let (mut t, sid) = scripted_session(patient()).await;
    let mut g = t.b.handle(req(Method::GET, None, Some(&sid), BOTH)).await;
    let ask = json!({"jsonrpc":"2.0","id":"s1","method":"sampling/createMessage","params":{}});
    t.write(format!("{ask}\n").as_bytes()).await;
    let got = next(g.body_mut()).await.unwrap();
    let id = json!(got["id"].as_u64().unwrap() as f64);
    let reply = json!({"jsonrpc":"2.0","id":id,"result":{}});
    let r = t.b.handle(post(&reply, Some(&sid))).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let to_child = t.read().await;
    assert_eq!(to_child["id"], "s1");
}

// One server process, one MCP version: what the child sees first, and what
// the other version's traffic gets.

fn refused_enveloped_initialize(id: impl Into<Value>) -> Value {
    err(
        id,
        -32600,
        "An initialize request must not carry the 2026-07-28 request metadata.",
    )
}

/// An `initialize` carrying the 2026 envelope, with `client` as its
/// `clientInfo` name if given.
fn enveloped_init(id: u64, client: Option<&str>) -> Value {
    let mut meta = json!({META_VERSION: "2026-07-28", META_CAPS: {}});
    if let Some(name) = client {
        meta[META_INFO] = json!({"name": name, "version": "1"});
    }
    let mut msg = init_msg(id, "a");
    msg["params"]["_meta"] = meta;
    msg
}

fn notes(events: &Events) -> Vec<String> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            BridgeEvent::Note(n) => Some(n.clone()),
            _ => None,
        })
        .collect()
}

fn versions(events: &Events) -> Vec<McpVersion> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|e| match e {
            BridgeEvent::McpVersion(v) => Some(*v),
            _ => None,
        })
        .collect()
}

fn about_client(note: &str) -> bool {
    note.starts_with("The client ") || note.starts_with("A client ")
}

/// The notes about a refused client, not those about the server.
fn client_notes(events: &Events) -> Vec<String> {
    let mut notes = notes(events);
    notes.retain(|n| about_client(n));
    notes
}

/// The notes about the server, not those about a refused client.
fn server_notes(events: &Events) -> Vec<String> {
    let mut notes = notes(events);
    notes.retain(|n| !about_client(n));
    notes
}

async fn text_body(resp: Response<Body>) -> String {
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(b.to_vec()).unwrap()
}

#[tokio::test]
async fn a_2025_only_child_sees_one_initialize_and_no_2026_traffic() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let w = post_wire(&b, &stateless(rpc(1, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let sid = init(&b, "legacy-client").await;
    let w = post_wire(&b, &stateless(rpc(2, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
    assert!(is_settled_legacy(&b));
}

#[tokio::test]
async fn a_v1_bridge_writes_no_2026_traffic_and_asks_nothing_more() {
    let mut t = Scripted::v1(patient()).await;
    let w = post_wire(&t.b, &stateless(rpc(1, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let note = json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed",
        "params":{"_meta":envelope()}});
    let w = post_wire(&t.b, &note).await;
    expect_refused_legacy_notification(&w);
    assert!(nothing_more(&mut t).await, "nothing reached the child");

    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    assert!(fwd["params"].get("_meta").is_none());
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        err(2, -32601, "Method not found"),
    );
    assert!(nothing_more(&mut t).await, "no server/discover was written");
    let w = post_wire(&t.b, &stateless(rpc(3, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(3));
    assert!(nothing_more(&mut t).await, "no server/discover was written");
    assert!(is_settled_legacy(&t.b));
}

#[tokio::test]
async fn a_v1_bridge_refuses_a_2026_notification() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let note = json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed",
        "params":{"_meta":envelope()}});
    let w = post_wire(&b, &note).await;
    expect_refused_legacy_notification(&w);
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
}

#[tokio::test]
async fn an_enveloped_message_with_a_null_id_is_an_invalid_request_on_v1_and_before_the_verdict() {
    let msg = stateless(rpc(Value::Null, "tools/list", json!({})));
    let want =
        json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}});
    let mut t = Scripted::v1(patient()).await;
    let w = post_wire(&t.b, &msg).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want.clone());
    assert!(nothing_more(&mut t).await, "nothing reached the child");

    // The probe still unanswered: the same answer, without waiting for it.
    let mut t = Scripted::raw(patient());
    t.ask();
    t.read_probe().await;
    let w = tokio::time::timeout(Duration::from_secs(2), post_wire(&t.b, &msg))
        .await
        .expect("answered without waiting for the verdict");
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    assert_eq!(t.b.state().probe, Probe::Discovering);
}

#[tokio::test]
async fn a_v1_bridge_refuses_an_initialize_with_the_2026_envelope_and_notes_it_once_per_client() {
    let (rd, wr, _task) = FakeServer::pipe(FakeConfig::default());
    let (sink, events) = recorder();
    let b = Bridge::new(rd, wr, patient(), sink);

    let w = post_wire(&b, &enveloped_init(11, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(11),
    );
    assert_eq!(client_notes(&events).len(), 1);
    assert!(client_notes(&events)[0].contains("\"cursor\""));
    let w = post_wire(&b, &enveloped_init(12, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(12),
    );
    assert_eq!(client_notes(&events).len(), 1);

    post_wire(&b, &enveloped_init(13, Some("other"))).await;
    assert_eq!(client_notes(&events).len(), 2);
    post_wire(&b, &enveloped_init(14, None)).await;
    assert_eq!(client_notes(&events).len(), 3);
    post_wire(&b, &enveloped_init(15, None)).await;
    assert_eq!(client_notes(&events).len(), 3);

    // A plain `initialize` is served, from the result of the bridge's own.
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(client_notes(&events).len(), 3);
}

#[tokio::test]
async fn a_v1_bridge_stops_noting_new_clients_at_the_cap() {
    let mut t = Scripted::v1(patient()).await;
    for n in 0..NOTED_CLIENTS_CAP + 4 {
        let w = post_wire(&t.b, &enveloped_init(1, Some(&format!("client-{n}")))).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_enveloped_initialize(1),
        );
    }
    assert_eq!(client_notes(&t.events).len(), NOTED_CLIENTS_CAP);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

/// An MCP v2 bridge on a child that serves 2026: 2025 traffic of every kind
/// is refused without reaching it, and its first line is the bridge's own
/// `initialize`.
#[tokio::test]
async fn a_v2_bridge_on_a_modern_child_refuses_2025_traffic() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let r = modern_list(&b, 4).await;
    assert_eq!(r["result"]["resultType"], "complete");
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    let w = wire(
        b.handle(post(&rpc(2, "tools/list", json!({})), Some("made-up")))
            .await,
    )
    .await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_v1_request(Some(json!(2))),
    );
    for method in [Method::GET, Method::DELETE] {
        let r = b.handle(req(method, None, Some("made-up"), BOTH)).await;
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(r.headers()[header::ALLOW], "POST");
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(text_body(r).await, NO_SESSIONS_TEXT);
    }
    // An `initialize` with the 2026 envelope is still a handshake.
    let w = post_wire(&b, &stateless(init_msg(3, "legacy-client"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(3),
    );
    assert!(matches!(
        b.state().probe,
        Probe::Settled(Verdict::Modern { .. })
    ));
    let s = modern_stats(&b).await;
    assert_eq!(order(&s), ["initialize", "tools/list", "tools/call"]);
    assert_eq!(s["initialize"], 0);
}

#[tokio::test]
async fn a_v2_bridge_does_not_forward_an_initialize() {
    let mut t = Scripted::v2(patient(), V2).await;
    let resp = t.b.handle(post(&init_msg(1, "a"), None)).await;
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    let b = t.b.clone();
    let call = stateless(tool(2, "echo", json!({"text":"x"})));
    let _task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    assert_eq!(t.read().await["method"], "tools/call");
}

#[tokio::test]
async fn a_v2_bridge_refuses_an_initialize_with_the_2026_envelope_without_forwarding_it() {
    let mut t = Scripted::v2(patient(), V2).await;
    let w = post_wire(&t.b, &enveloped_init(1, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    // The client is named by `params.clientInfo`, not by the envelope.
    assert_eq!(
        client_notes(&t.events),
        [
            r#"The client "a" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#
        ]
    );
}

#[tokio::test]
async fn a_v2_bridge_refuses_a_notification_without_the_envelope_with_no_id_member() {
    let mut t = Scripted::v2(patient(), V2).await;
    for method in ["notifications/initialized", "notifications/cancelled"] {
        let note = json!({"jsonrpc":"2.0","method":method,"params":{"requestId":1}});
        let w = post_wire(&t.b, &note).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_v1_request(None),
        );
        assert!(w.body.get("id").is_none(), "{w:?}");
    }
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn a_v2_bridge_refuses_every_other_2025_post_naming_the_versions() {
    let mut t = Scripted::v2(patient(), V2).await;
    let request = rpc(5, "tools/list", json!({}));
    let response = json!({"jsonrpc":"2.0","id":"s1","result":{}});
    for (msg, session, id) in [
        (&request, None, json!(5)),
        (&request, Some("made-up"), json!(5)),
        (&response, Some("made-up"), json!("s1")),
    ] {
        let w = wire(t.b.handle(post(msg, session)).await).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_v1_request(Some(id)),
        );
        assert_eq!(w.body["error"]["data"]["supported"], json!(["2026-07-28"]));
    }
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    assert!(
        client_notes(&t.events).is_empty(),
        "only an initialize is noted"
    );
}

#[tokio::test]
async fn a_v2_bridge_names_only_the_2026_versions_the_child_listed() {
    let mut t = Scripted::v2(patient(), &["2025-06-18", "2026-07-28"]).await;
    let w = post_wire(&t.b, &init_msg(2, "a")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(2),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

/// The three refusals of an MCP v2 process that lists two versions, in the
/// plural.
#[tokio::test]
async fn a_v2_bridge_names_several_2026_versions_in_the_plural() {
    let t = Scripted::v2(patient(), &["2026-07-28", "2027-01-01"]).await;
    let supported = json!(["2026-07-28", "2027-01-01"]);
    let w = post_wire(&t.b, &init_msg(2, "a")).await;
    let want = json!({"jsonrpc":"2.0","id":2,"error":{"code":-32022,
        "message":"This server speaks MCP v2 (protocols 2026-07-28, 2027-01-01) and does not accept the older MCP v1 initialize handshake.",
        "data":{"supported":supported,"requested":"2025-06-18"}}});
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want);
    let w = post_wire(&t.b, &rpc(3, "tools/list", json!({}))).await;
    let want = json!({"jsonrpc":"2.0","id":3,"error":{"code":-32600,
        "message":"This server speaks MCP v2 (protocols 2026-07-28, 2027-01-01) and does not accept older MCP v1 requests.",
        "data":{"supported":supported}}});
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want);
    let r = t.b.handle(req(Method::GET, None, None, BOTH)).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        text_body(r).await,
        "This server speaks MCP v2 (protocols 2026-07-28, 2027-01-01), which has no sessions and no GET stream.\n"
    );
}

#[tokio::test]
async fn a_v2_bridge_answers_get_and_delete_with_405_allow_post() {
    let (b, _task) = era_fake(FakeEra::Modern);
    // Once the child has its verdict.
    modern_list(&b, 1).await;
    for method in [Method::GET, Method::DELETE] {
        for session in [None, Some("made-up")] {
            let r = b.handle(req(method.clone(), None, session, BOTH)).await;
            assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
            assert_eq!(r.headers()[header::ALLOW], "POST");
            assert_eq!(text_body(r).await, NO_SESSIONS_TEXT);
        }
    }
    // Any other method gets the plain 405 of every process, but lists only POST.
    let r = b.handle(req(Method::PUT, None, None, BOTH)).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers()[header::ALLOW], "POST");
    assert_eq!(text_body(r).await, "Method not allowed.\n");
}

#[tokio::test]
async fn a_v2_bridge_answers_an_invalid_message_with_the_invalid_request_error_of_a_v1_one() {
    let mut t = Scripted::v2(patient(), V2).await;
    let want =
        json!({"jsonrpc":"2.0","id":null,"error":{"code":-32600,"message":"Invalid Request"}});
    for msg in [
        json!({"jsonrpc":"2.0","id":null,"method":"tools/list"}),
        json!({"jsonrpc":"2.0","id":null,"result":{}}),
        json!({"jsonrpc":"2.0"}),
    ] {
        let w = post_wire(&t.b, &msg).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want.clone());
    }
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn the_requested_version_of_a_refused_initialize_is_empty_unless_it_is_a_string() {
    let t = Scripted::v2(patient(), V2).await;
    let without = {
        let mut m = init_msg(1, "a");
        m["params"]
            .as_object_mut()
            .unwrap()
            .remove("protocolVersion");
        m
    };
    let number = {
        let mut m = init_msg(2, "a");
        m["params"]["protocolVersion"] = json!(20250618);
        m
    };
    let named = {
        let mut m = init_msg(3, "a");
        m["params"]["protocolVersion"] = json!("2024-11-05");
        m
    };
    for (msg, requested) in [(without, ""), (number, ""), (named, "2024-11-05")] {
        let w = post_wire(&t.b, &msg).await;
        assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
        assert_eq!(w.body["id"], msg["id"]);
        assert_eq!(w.body["error"]["code"], -32022);
        assert_eq!(w.body["error"]["data"]["requested"], requested, "{w:?}");
    }
}

#[tokio::test]
async fn the_note_about_a_refused_client_is_written_once_per_name() {
    let t = Scripted::v2(patient(), V2).await;
    let named = |id: u64, name: &str| init_msg(id, name);
    let mut unnamed = init_msg(9, "x");
    unnamed["params"]
        .as_object_mut()
        .unwrap()
        .remove("clientInfo");
    for msg in [
        named(1, "Claude"),
        named(2, "Claude"),
        named(3, "quote\"d"),
        unnamed.clone(),
        unnamed,
    ] {
        post_wire(&t.b, &msg).await;
    }
    assert_eq!(
        client_notes(&t.events),
        [
            r#"The client "Claude" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#,
            r#"The client "quote\"d" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#,
            "A client uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).",
        ]
    );
}

#[tokio::test]
async fn a_noted_client_name_is_cut_and_escaped() {
    let t = Scripted::v2(patient(), V2).await;
    let long = "é".repeat(NOTED_NAME_MAX);
    for (id, name) in [
        (1, long.clone()),
        (2, format!("{long}1")),
        (3, format!("{long}2")),
        (4, "a\nb\u{1b}[31m\u{202e}\\".to_owned()),
    ] {
        post_wire(&t.b, &init_msg(id, &name)).await;
    }
    let rest = "uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28).";
    assert_eq!(
        client_notes(&t.events),
        [
            format!("The client \"{long}\" {rest}"),
            format!(r#"The client "a\nb\u{{1b}}[31m\u{{202e}}\\" {rest}"#),
        ]
    );
}

// Cancellations the bridge writes itself.

#[tokio::test]
async fn a_v2_bridge_cancels_with_the_envelope() {
    let mut t = Scripted::v2(holds(), V2).await;
    let b = t.b.clone();
    let call = stateless(tool(7, "slow", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "tools/call");
    drop(held.await.unwrap());
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert_eq!(cancel["params"]["_meta"], envelope());
    assert!(cancel.get("id").is_none());
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_v2_bridge_does_not_cancel_a_forwarded_discover() {
    let mut t = Scripted::v2(holds(), V2).await;
    let b = t.b.clone();
    let discover = stateless(rpc(7, "server/discover", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&discover, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "server/discover");
    drop(held.await.unwrap());
    assert_eq!(t.b.pending_len(), 0);
    assert!(nothing_more(&mut t).await, "no cancellation was written");
}

#[tokio::test]
async fn a_v2_bridge_cancels_a_dropped_listen_with_the_envelope() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    drop(r);
    let cancel = t.read().await;
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert_eq!(cancel["params"]["_meta"], envelope());
}

#[tokio::test]
async fn a_v1_bridge_cancels_a_2025_request_only_when_the_client_does_and_without_the_envelope() {
    let (mut t, sid) = scripted_session(holds()).await;
    let b = t.b.clone();
    let call = tool(5, "slow", json!({}));
    let held = tokio::spawn({
        let sid = sid.clone();
        async move { b.handle(post(&call, Some(&sid))).await }
    });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "tools/call");
    drop(held.await.unwrap());
    assert!(
        nothing_more(&mut t).await,
        "a dropped 2025 stream cancels nothing"
    );
    let r = t.b.handle(post(&cancel_note(5), Some(&sid))).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert!(cancel["params"].get("_meta").is_none());
}

// A 2026 notification waits for the verdict like a 2026 request does.

fn modern_note(method: &str) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":{"_meta":{META_VERSION:"2026-07-28"}}})
}

#[tokio::test]
async fn the_bridges_initialize_goes_before_a_2026_notification() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let r = b
        .handle(post(&modern_note("notifications/roots/list_changed"), None))
        .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let s = modern_stats(&b).await;
    assert_eq!(
        order(&s),
        [
            "initialize",
            "notifications/roots/list_changed",
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn a_2026_notification_waits_for_the_probe() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    let probe = t.read_probe().await;
    assert!(nothing_more(&mut t).await, "the notification is held back");
    assert!(!task.is_finished());
    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(t.read().await["method"], "notifications/roots/list_changed");
}

#[tokio::test]
async fn a_2026_notification_after_a_legacy_verdict_is_refused_and_not_written() {
    let mut t = Scripted::v1(patient()).await;
    let w = post_wire(&t.b, &modern_note("notifications/roots/list_changed")).await;
    expect_refused_legacy_notification(&w);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn a_2026_notification_is_refused_when_the_probe_times_out() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    t.read_probe().await;
    let w = wire(task.await.unwrap()).await;
    expect_refused_legacy_notification(&w);
    assert!(
        nothing_more(&mut t).await,
        "the notification was not written"
    );
}

#[tokio::test]
async fn a_2026_notification_after_a_modern_verdict_is_forwarded_without_header_checks() {
    let mut t = Scripted::v2(
        BridgeConfig {
            max_in_flight: 1,
            ..patient()
        },
        V2,
    )
    .await;
    let b = t.b.clone();
    let _slow = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    assert_eq!(t.read().await["method"], "tools/call");
    // The slot is taken, and the note has no capabilities, no headers.
    let r = t.b.handle(post(&modern_call(2, "y"), None)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    let note = modern_note("notifications/roots/list_changed");
    let r = t.b.handle(post(&note, None)).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(t.read().await, note);
}

#[tokio::test]
async fn a_2026_notification_waiting_for_the_probe_gets_the_503_of_a_closing_bridge() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    t.read_probe().await;
    t.b.close();
    assert_eq!(
        task.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn a_2026_cancellation_from_a_client_is_accepted_and_not_forwarded() {
    let mut t = Scripted::v2(patient(), V2).await;
    let r = t.b.handle(post(&enveloped(cancel_note(1)), None)).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn an_enveloped_initialized_is_accepted_and_never_forwarded() {
    let mut t = Scripted::v2(patient(), V2).await;
    let r =
        t.b.handle(post(
            &enveloped(json!({"jsonrpc":"2.0","method":"notifications/initialized"})),
            None,
        ))
        .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert!(
        nothing_more(&mut t).await,
        "the enveloped one was not written"
    );
}

fn enveloped(mut msg: Value) -> Value {
    msg["params"]["_meta"] = envelope();
    msg
}

fn cancel_note(id: u64) -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})
}

// The first line, the wait for the verdict, and what a dead stdin does.

#[tokio::test]
async fn nothing_is_written_or_reported_before_a_client_comes() {
    let mut t = Scripted::raw(quick());
    assert!(nothing_for(&mut t, Duration::from_millis(700)).await);
    assert_eq!(t.b.state().probe, Probe::Undecided);
    assert!(t.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn the_bridges_initialize_carries_the_2026_clients_name_and_capabilities() {
    let info = json!({"name":"cursor","version":"3"});
    let caps = json!({"sampling":{}});
    let mut full = modern_call(1, "x");
    full["params"]["_meta"][META_INFO] = info.clone();
    full["params"]["_meta"][META_CAPS] = caps.clone();
    let mut bare = modern_call(1, "x");
    bare["params"]["_meta"] = json!({META_VERSION: "2026-07-28"});
    for (call, info, caps) in [(full, info, caps), (bare, bridge_info(), json!({}))] {
        let mut t = Scripted::raw(patient());
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
        let own = t.read_own_initialize().await;
        assert_eq!(
            own["params"],
            json!({"protocolVersion":"2025-11-25","capabilities":caps,"clientInfo":info})
        );
        t.write(format!("{}\n", init_ok(own["id"].clone())).as_bytes())
            .await;
        let w = wire(task.await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

        // A 2025 client gets the same result, and its `initialized` is the
        // first the child hears of.
        let w = t.b.handle(post_json(&init_msg(2, "a"), None)).await;
        let sid = w.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
        assert_eq!(json_body(w).await, init_ok(json!(2)));
        assert!(nothing_more(&mut t).await, "no second initialize");
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        t.b.handle(post(&note, Some(&sid))).await;
        assert_eq!(t.read().await, note);
    }
}

#[test]
fn the_bridges_initialize_takes_only_what_one_may_carry() {
    let text = |n| "x".repeat(n);
    let longest = json!({"name": text(CLIENT_INFO_MAX), "version": "1"});
    let plain = bridge_info();
    for (info, sent) in [
        (longest.clone(), longest),
        (
            json!({"name":"a","version":"1","title":5,"icons":"x"}),
            json!({"name":"a","version":"1"}),
        ),
        (
            json!({"name": text(CLIENT_INFO_MAX + 1), "version": "1"}),
            plain.clone(),
        ),
        (json!({"name":"","version":"1"}), plain.clone()),
        (json!({"name":"a","version":1}), plain.clone()),
        (json!({"name":"a"}), plain.clone()),
        (json!("a"), plain.clone()),
    ] {
        let msg = json!({"params":{"_meta":{META_INFO: info}}});
        assert_eq!(params_for(&msg)["clientInfo"], sent, "{info}");
    }
    for (caps, sent) in [
        (
            json!({"sampling":{},"roots":5,"elicitation":null,"experimental":{"x":{}}}),
            json!({"sampling":{},"experimental":{"x":{}}}),
        ),
        (json!([1]), json!({})),
        (Value::Null, json!({})),
    ] {
        let msg = json!({"params":{"_meta":{META_CAPS: caps}}});
        assert_eq!(params_for(&msg)["capabilities"], sent, "{caps}");
    }
    for msg in [json!({}), json!({"params":{"_meta":"x"}})] {
        assert_eq!(params_for(&msg), plain_params());
    }
}

#[tokio::test]
async fn a_malformed_2026_request_first_leaves_a_child_that_speaks_both_on_v1() {
    for (key, bad, asked) in [
        (META_INFO, json!({"name":1,"version":"1"}), 1),
        (META_CAPS, json!({"roots":5}), 1),
        (META_CAPS, json!({"roots":{"listChanged":"yes"}}), 2),
    ] {
        let (b, _task) = era_fake(FakeEra::Dual);
        let mut msg = modern_call(1, "x");
        msg["params"]["_meta"][key] = bad.clone();
        let w = post_wire(&b, &msg).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
        let sid = init(&b, "a").await;
        let s = stats(&b, &sid).await;
        let mut seen = vec!["initialize"; asked];
        seen.extend(["notifications/initialized", "tools/call"]);
        assert_eq!(order(&s), seen, "{bad}");
    }
}

/// A 2026 request (id 1) from "cursor".
fn named_call() -> Value {
    let mut msg = modern_call(1, "x");
    msg["params"]["_meta"][META_INFO] = json!({"name":"cursor","version":"1"});
    msg
}

/// Rejects the `initialize` `id` naming no version.
async fn reject_unclearly(t: &mut Scripted, id: &Value) {
    t.write(format!("{}\n", init_bad_params(id.clone())).as_bytes())
        .await;
}

#[tokio::test]
async fn the_bridge_asks_again_in_its_own_name_before_the_probe() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&named_call(), None)).await });
    let own = t.read_own_initialize().await;
    assert_eq!(own["params"]["clientInfo"]["name"], "cursor");
    reject_unclearly(&mut t, &own["id"]).await;
    let own = t.read_own_initialize().await;
    assert_eq!(own["params"], plain_params());
    t.write(format!("{}\n", init_ok(own["id"].clone())).as_bytes())
        .await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(nothing_more(&mut t).await);
    assert_eq!(versions(&t.events), [McpVersion::V1]);
}

#[tokio::test]
async fn all_questions_share_one_deadline() {
    let mut t = Scripted::raw(BridgeConfig {
        probe_timeout: Duration::from_secs(1),
        ..patient()
    });
    let started = Instant::now();
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&named_call(), None)).await });
    for _ in 0..2 {
        let own = t.read_own_initialize().await;
        tokio::time::sleep(Duration::from_millis(400)).await;
        reject_unclearly(&mut t, &own["id"]).await;
    }
    assert_eq!(t.read().await["method"], "server/discover");
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(started.elapsed() < Duration::from_millis(1600));
    assert_eq!(t.b.state().probe, Probe::Silent);
}

#[tokio::test]
async fn a_silent_child_is_asked_each_question_once_and_holds_no_request() {
    let mut t = Scripted::raw(short_probe());
    let w = post_wire(&t.b, &named_call()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    for _ in 0..2 {
        let own = t.read_own_initialize().await;
        reject_unclearly(&mut t, &own["id"]).await;
    }
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");

    for id in [2, 3] {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(id, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["params"]["clientInfo"]["name"], "a");
        reject_unclearly(&mut t, &fwd["id"]).await;
        let w = wire(task.await.unwrap()).await;
        assert_eq!(w.body, init_bad_params(json!(id)));
        assert_eq!(t.b.state().probe, Probe::Silent);
        refused(&t.b, 4).await;
    }
    assert!(nothing_more(&mut t).await, "nothing is asked twice");
    t.write(&discover_result(&probe["id"], V2)).await;
    until_modern(&t.b).await;
}

/// The bridge's own `initialize`, read and unanswered, and behind it: a
/// client that has left, one ("c", id 3) whose head went out with the session
/// returned, and one ("d", id 4) still waiting for its head.
async fn clients_behind_the_bridges_initialize() -> (
    Scripted,
    Value,
    Response<Body>,
    String,
    tokio::task::JoinHandle<Response<Body>>,
) {
    let mut t = Scripted::raw(BridgeConfig {
        init_hold: Duration::from_millis(200),
        ..patient()
    });
    t.ask();
    let own = t.read_own_initialize().await;
    let b = t.b.clone();
    let gone = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "gone"), None)).await });
    until_queued(&t.b, 1).await;
    let early = t.b.handle(post(&init_msg(3, "c"), None)).await;
    let sid = early.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let b = t.b.clone();
    let held = tokio::spawn(async move { b.handle(post_json(&init_msg(4, "d"), None)).await });
    until_queued(&t.b, 3).await;
    gone.abort();
    assert!(gone.await.is_err_and(|e| e.is_cancelled()));
    (t, own["id"].clone(), early, sid, held)
}

#[tokio::test]
async fn clients_behind_the_bridges_rejected_initialize_go_on_with_their_own() {
    let (mut t, own, mut early, sid, held) = clients_behind_the_bridges_initialize().await;
    reject_unclearly(&mut t, &own).await;
    let fwd = t.read().await;
    assert_eq!(fwd["params"], init_msg(0, "c")["params"]);
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(next(early.body_mut()).await.unwrap(), init_ok(json!(3)));
    assert!(t.b.state().sessions.contains_key(&sid));
    let held = held.await.unwrap();
    assert!(held.headers().contains_key(SESSION_HEADER));
    assert_eq!(json_body(held).await, init_ok(json!(4)));
    assert!(is_settled_legacy(&t.b));
    assert!(nothing_more(&mut t).await);
}

#[tokio::test]
async fn the_probe_follows_when_the_child_rejects_the_clients_initialize_too() {
    let (mut t, own, mut early, sid, held) = clients_behind_the_bridges_initialize().await;
    reject_unclearly(&mut t, &own).await;
    let fwd = t.read().await;
    reject_unclearly(&mut t, &fwd["id"]).await;
    assert_eq!(
        next(early.body_mut()).await.unwrap(),
        init_bad_params(json!(3))
    );
    assert!(!t.b.state().sessions.contains_key(&sid));
    let w = wire(held.await.unwrap()).await;
    assert_eq!(w.body, init_bad_params(json!(4)));
    assert_eq!(t.read().await["method"], "server/discover");
}

#[tokio::test]
async fn a_rejection_naming_a_2025_version_is_v1_and_a_clients_initialize_still_succeeds() {
    let reply = |id: &Value| {
        let error = json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,
            "message":"Unsupported protocol version",
            "data":{"supported":["2025-06-18","2026-07-28"]}}});
        format!("{error}\n").into_bytes()
    };
    for joined in [false, true] {
        let mut t = Scripted::raw(patient());
        let b = t.b.clone();
        let call = tokio::spawn(async move { b.handle(post(&named_call(), None)).await });
        let own = t.read_own_initialize().await;
        if !joined {
            t.write(&reply(&own["id"])).await;
            t.settled().await;
        }
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
        if joined {
            until_queued(&t.b, 1).await;
            t.write(&reply(&own["id"])).await;
        }
        let fwd = t.read().await;
        assert_eq!(fwd["params"], init_msg(0, "a")["params"]);
        let w = wire(call.await.unwrap()).await;
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
        t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
            .await;
        let resp = task.await.unwrap();
        assert!(resp.headers().contains_key(SESSION_HEADER));
        assert_eq!(json_body(resp).await, init_ok(json!(2)));
        assert!(nothing_more(&mut t).await);
        assert_eq!(versions(&t.events), [McpVersion::V1]);
    }
}

#[tokio::test]
async fn a_child_that_exits_on_an_unknown_method_serves_v1_whichever_client_comes_first() {
    for modern_first in [false, true] {
        let mut t = Scripted::raw(patient());
        let b = t.b.clone();
        tokio::spawn(async move {
            loop {
                let msg = t.read().await;
                match msg["method"].as_str().unwrap() {
                    "initialize" => {
                        t.write(format!("{}\n", init_ok(msg["id"].clone())).as_bytes())
                            .await;
                    }
                    "notifications/initialized" => {}
                    "tools/call" => {
                        let reply = json!({"jsonrpc":"2.0","id":msg["id"],"result":{"content":[]}});
                        t.write(format!("{reply}\n").as_bytes()).await;
                    }
                    _ => return,
                }
            }
        });
        if modern_first {
            refused(&b, 1).await;
        }
        let resp = b.handle(post(&init_msg(2, "a"), None)).await;
        let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
        last(resp).await;
        refused(&b, 3).await;
        let r = last(b.handle(post(&tool(4, "x", json!({})), Some(&sid))).await).await;
        assert_eq!(r["id"], 4);
        assert!(!b.is_closed());
    }
}

#[tokio::test]
async fn a_client_joins_the_bridges_initialize_to_a_child_that_did_not_answer_in_time() {
    let mut t = Scripted::raw(short_probe());
    refused(&t.b, 1).await;
    assert_eq!(t.b.state().probe, Probe::Silent);
    let own = t.read_own_initialize().await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    until_queued(&t.b, 1).await;
    assert!(nothing_more(&mut t).await, "no second initialize");
    t.write(format!("{}\n", init_ok(own["id"].clone())).as_bytes())
        .await;
    let resp = task.await.unwrap();
    assert!(resp.headers().contains_key(SESSION_HEADER));
    assert_eq!(json_body(resp).await["id"], 2);
    assert!(is_settled_legacy(&t.b));
    assert_eq!(versions(&t.events), [McpVersion::V1]);
    assert_eq!(
        server_notes(&t.events),
        [
            "No answer from the server within 0.4 s; serving it as MCP v1 until it answers.",
            "The server speaks MCP v1 (protocol 2025-11-25 and earlier).",
        ]
    );
}

#[tokio::test]
async fn a_late_unclear_answer_to_the_bridges_initialize_is_followed_by_the_probe() {
    let mut t = Scripted::raw(short_probe());
    refused(&t.b, 1).await;
    t.answer_probe(V2).await;
    until_modern(&t.b).await;
    assert_eq!(versions(&t.events), [McpVersion::V1, McpVersion::V2]);
}

/// A client's `initialize` (id 1) the child has read, and a 2026 `tools/call`
/// (id 2, from "cursor") waiting for its answer.
async fn a_2026_request_behind_an_initialize() -> (
    Scripted,
    Value,
    tokio::task::JoinHandle<Response<Body>>,
    tokio::task::JoinHandle<Response<Body>>,
) {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let init = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    assert_eq!(fwd["params"]["clientInfo"]["name"], "a");
    let b = t.b.clone();
    let mut msg = modern_call(2, "b");
    msg["params"]["_meta"][META_INFO] = json!({"name":"cursor","version":"1"});
    let call = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    until_waiting_for_the_verdict(&t.b, 1).await;
    assert!(nothing_more(&mut t).await, "no second initialize");
    (t, fwd["id"].clone(), init, call)
}

#[tokio::test]
async fn a_2026_request_behind_a_clients_initialize_is_refused_when_it_succeeds() {
    let (mut t, id, init, call) = a_2026_request_behind_an_initialize().await;
    t.write(format!("{}\n", init_ok(id)).as_bytes()).await;
    assert_eq!(init.await.unwrap().status(), StatusCode::OK);
    let w = wire(call.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    assert!(nothing_more(&mut t).await);
}

#[tokio::test]
async fn a_2026_request_behind_a_clients_initialize_is_forwarded_when_only_2026_is_named() {
    let (mut t, id, init, call) = a_2026_request_behind_an_initialize().await;
    t.write(format!("{}\n", init_unsupported(id)).as_bytes())
        .await;
    let w = wire(init.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, init_unsupported(1));
    answer_echo(&mut t).await;
    assert_eq!(text(&last(call.await.unwrap()).await), "b");
    assert_eq!(versions(&t.events), [McpVersion::V2]);
}

#[tokio::test]
async fn a_2026_request_behind_a_clients_initialize_has_the_bridge_ask_when_the_rejection_is_unclear()
 {
    let (mut t, id, init, call) = a_2026_request_behind_an_initialize().await;
    t.write(format!("{}\n", init_bad_params(id)).as_bytes())
        .await;
    let w = wire(init.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        init_bad_params(json!(1)),
    );
    let own = t.read_own_initialize().await;
    assert_eq!(own["params"]["clientInfo"]["name"], "cursor");
    t.write(format!("{}\n", init_ok(own["id"].clone())).as_bytes())
        .await;
    let w = wire(call.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
}

#[tokio::test]
async fn an_unclear_rejection_of_a_clients_initialize_leaves_the_version_undecided() {
    let mut t = Scripted::raw(patient());
    for id in [1, 2] {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(id, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["method"], "initialize");
        t.write(format!("{}\n", init_bad_params(fwd["id"].clone())).as_bytes())
            .await;
        let w = wire(task.await.unwrap()).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            init_bad_params(json!(id)),
        );
        assert_eq!(t.b.state().probe, Probe::Undecided);
    }
    assert!(t.events.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_2026_request_has_the_bridge_ask_when_the_initialize_before_it_never_got_out() {
    let mut t = Scripted::raw_with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..patient()
        },
        32,
    );
    fill_stdin(&t).await;
    let b = t.b.clone();
    let init = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    tokio::time::sleep(Duration::from_millis(50)).await;
    let b = t.b.clone();
    let _call = tokio::spawn(async move { b.handle(post(&modern_call(2, "b"), None)).await });
    until_waiting_for_the_verdict(&t.b, 1).await;
    init.abort();
    for n in ["one", "two"] {
        assert_eq!(t.read().await["params"]["n"], n);
    }
    let own = t.read_own_initialize().await;
    assert_eq!(own["params"]["clientInfo"], bridge_info());
}

#[tokio::test]
async fn the_bridges_initialize_outlives_the_client_it_was_sent_for() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let own = t.read_own_initialize().await;
    task.abort();
    assert!(task.await.is_err_and(|e| e.is_cancelled()));
    t.write(format!("{}\n", init_ok(own["id"].clone())).as_bytes())
        .await;
    t.settled().await;
    assert!(is_settled_legacy(&t.b));
    let w = wire(t.b.handle(post_json(&init_msg(2, "a"), None)).await).await;
    expect(&w, StatusCode::OK, JSON_TYPE, init_ok(json!(2)));
    assert!(nothing_more(&mut t).await);
}

fn init_as_v2(id: Value) -> Value {
    let mut reply = init_ok(id);
    reply["result"]["protocolVersion"] = json!("2026-07-28");
    reply
}

#[tokio::test]
async fn a_child_that_takes_a_clients_initialize_as_mcp_v2_gives_nobody_a_session() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let first = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let b = t.b.clone();
    let queued = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "b"), None)).await });
    // No reply within `init_hold`: this one's head goes out with a session.
    let mut provisional = t.b.handle(post(&init_msg(3, "c"), None)).await;
    let sid = provisional.headers()[SESSION_HEADER]
        .to_str()
        .unwrap()
        .to_owned();
    until_queued(&t.b, 2).await;

    t.write(format!("{}\n", init_as_v2(fwd["id"].clone())).as_bytes())
        .await;
    for (id, task) in [(1, first), (2, queued)] {
        let resp = task.await.unwrap();
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        let w = wire(resp).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_initialize(id),
        );
    }
    assert_eq!(
        next(provisional.body_mut()).await.unwrap(),
        refused_initialize(3)
    );
    assert!(next(provisional.body_mut()).await.is_none());
    assert!(!t.b.state().sessions.contains_key(&sid));
    assert!(t.b.state().sessions.is_empty());
    assert!(matches!(t.b.state().init, Init::None));
    assert_eq!(versions(&t.events), [McpVersion::V2]);
    assert_eq!(client_notes(&t.events).len(), 3);

    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(4, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
}

#[tokio::test]
async fn a_child_that_takes_the_bridges_initialize_as_mcp_v2_gets_the_2026_request() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let own = t.read_own_initialize().await;
    t.write(format!("{}\n", init_as_v2(own["id"].clone())).as_bytes())
        .await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
    assert_eq!(versions(&t.events), [McpVersion::V2]);
}

#[tokio::test]
async fn a_client_whose_2026_requests_are_refused_is_noted_once_per_name() {
    let named = |id: u64, name: &str| {
        let mut msg = modern_call(id, "x");
        msg["params"]["_meta"][META_INFO] = json!({"name":name,"version":"1"});
        msg
    };
    let note = "sent an MCP v2 request and was refused: this server is served as MCP v1 (protocol 2025-11-25 and earlier).";
    let hint = " If the client cannot connect with v1 and the server supports v2, set its MCP version to v2 in Settings.";
    for (choice, hint) in [(VersionChoice::Automatic, hint), (VersionChoice::V1, "")] {
        let (b, events) = fake_set_to(FakeEra::Legacy, choice);
        for msg in [
            named(1, "Claude"),
            named(2, "Claude"),
            named(3, "cursor"),
            modern_call(4, "x"),
            modern_call(5, "x"),
        ] {
            post_wire(&b, &msg).await;
        }
        assert_eq!(
            client_notes(&events),
            [
                format!("The client \"Claude\" {note}{hint}"),
                format!("The client \"cursor\" {note}{hint}"),
                format!("A client {note}{hint}"),
            ]
        );
    }
}

#[tokio::test]
async fn an_initialize_waits_for_the_probes_answer_and_is_forwarded_to_a_v1_child() {
    let mut t = Scripted::raw(patient());
    t.ask();
    let probe = t.read_probe().await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    assert!(nothing_more(&mut t).await, "the initialize is held back");
    assert!(!task.is_finished());
    t.write(&discover_error(&probe["id"], -32601)).await;
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    assert!(fwd["id"].as_u64().unwrap() > probe["id"].as_u64().unwrap());
    task.abort();
}

#[tokio::test]
async fn an_initialize_waiting_for_a_v2_verdict_is_refused_and_never_written() {
    let mut t = Scripted::raw(patient());
    t.ask();
    let probe = t.read_probe().await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    assert!(nothing_more(&mut t).await, "the initialize is held back");
    t.write(&discover_result(&probe["id"], V2)).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

/// A 2025 `initialize` (id 1) and a 2026 `tools/call` (id 2) both waiting for
/// the verdict on one child that has read the probe and not answered it yet.
/// Returns the probe and the two handlers' tasks.
async fn an_initialize_and_a_2026_request_waiting() -> (
    Scripted,
    Value,
    tokio::task::JoinHandle<Response<Body>>,
    tokio::task::JoinHandle<Response<Body>>,
) {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let call = tokio::spawn(async move { b.handle(post(&modern_call(2, "b"), None)).await });
    let probe = t.read_probe().await;
    let b = t.b.clone();
    let init = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    until_waiting_for_the_verdict(&t.b, 2).await;
    assert!(nothing_more(&mut t).await, "both are held back");
    (t, probe, init, call)
}

#[tokio::test]
async fn on_a_v2_verdict_the_waiting_initialize_is_refused_and_only_the_waiting_2026_request_reaches_the_child()
 {
    let (mut t, probe, init, call) = an_initialize_and_a_2026_request_waiting().await;
    t.write(&discover_result(&probe["id"], V2)).await;
    let w = wire(init.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    answer_echo(&mut t).await;
    let r = last(call.await.unwrap()).await;
    assert_eq!((r["id"].clone(), text(&r)), (json!(2), "b"));
    assert!(nothing_more(&mut t).await, "nothing more reached the child");
}

#[tokio::test]
async fn on_a_v1_verdict_the_waiting_2026_request_is_refused_and_only_the_waiting_initialize_reaches_the_child()
 {
    let (mut t, probe, init, call) = an_initialize_and_a_2026_request_waiting().await;
    t.write(&discover_error(&probe["id"], -32601)).await;
    let w = wire(call.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(init.await.unwrap().status(), StatusCode::OK);
    assert!(is_settled_legacy(&t.b));
}

#[tokio::test]
async fn an_enveloped_initialize_waits_for_the_verdict_and_is_refused_on_v1() {
    let mut t = Scripted::raw(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post_json(&enveloped_init(1, Some("cursor")), None))
            .await
    });
    let probe = t.read_probe().await;
    assert!(nothing_more(&mut t).await, "the initialize is held back");
    assert!(!task.is_finished());
    t.write(&discover_error(&probe["id"], -32601)).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn an_initialize_to_a_silent_child_is_forwarded_when_the_probe_times_out() {
    let mut t = Scripted::raw(quick());
    let b = t.b.clone();
    let started = Instant::now();
    t.ask();
    t.read_probe().await;
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    assert!(started.elapsed() >= Duration::from_millis(400));
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    let resp = task.await.unwrap();
    assert!(resp.headers().contains_key(SESSION_HEADER));
    assert_eq!(json_body(resp).await["id"], 1);
    // The success settles the silent child as v1.
    assert!(is_settled_legacy(&t.b));
}

/// A child that never answered the probe, once the deadline, counted from
/// the probe, has passed on the paused clock. The timeout is
/// the generous 30 s: a request that waited a deadline of its own would take
/// another 30 s of that clock, well past the bounds the callers assert.
async fn past_a_silent_deadline() -> Scripted {
    let cfg = patient();
    let deadline = cfg.probe_timeout;
    let mut t = Scripted::raw(cfg);
    t.ask();
    t.read_probe().await;
    tokio::time::sleep(deadline + Duration::from_millis(1)).await;
    assert_eq!(t.b.state().probe, Probe::Silent);
    t
}

#[tokio::test(start_paused = true)]
async fn an_initialize_after_the_deadline_of_a_silent_child_is_forwarded_at_once() {
    let mut t = past_a_silent_deadline().await;
    let b = t.b.clone();
    let started = tokio::time::Instant::now();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    assert!(started.elapsed() < Duration::from_secs(1));
    t.write(format!("{}\n", init_ok(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(task.await.unwrap().status(), StatusCode::OK);
}

#[tokio::test(start_paused = true)]
async fn a_2026_request_after_the_deadline_of_a_silent_child_gets_the_v1_400_at_once() {
    let mut t = past_a_silent_deadline().await;
    let started = tokio::time::Instant::now();
    tokio::time::timeout(Duration::from_secs(5), refused(&t.b, 1))
        .await
        .expect("the 400 within 5 s");
    assert!(started.elapsed() < Duration::from_secs(1));
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test(start_paused = true)]
async fn a_slow_child_that_rejects_the_forwarded_initialize_with_2026_versions_becomes_v2() {
    let (rd, wr, _task) = FakeServer::pipe(FakeConfig {
        era: FakeEra::Modern,
        boot: Some(Duration::from_secs(2)),
        ..FakeConfig::default()
    });
    let b = Bridge::new(rd, wr, quick(), recorder().0);
    // Rejected by the child once it boots: its own error comes back as it is.
    let w = wire(b.handle(post_json(&init_msg(1, "a"), None)).await).await;
    assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
    assert_eq!(w.body["error"]["data"]["supported"], json!(["2026-07-28"]));
    assert!(matches!(
        b.state().probe,
        Probe::Settled(Verdict::Modern { .. })
    ));
    // From now on the bridge refuses 2025 clients itself and serves 2026.
    let w = post_wire(&b, &init_msg(2, "a")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(2),
    );
    let r = modern_list(&b, 3).await;
    assert_eq!(r["result"]["resultType"], "complete");
}

#[tokio::test]
async fn get_delete_and_2025_posts_do_not_wait_for_a_verdict() {
    let t = Scripted::raw(patient());
    let soon = Duration::from_secs(2);
    let call = tool(1, "echo", json!({}));
    let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    for (what, session) in [
        ("without a session", None),
        ("with an unknown one", Some("x")),
    ] {
        let (want_get, want_post) = match session {
            None => (StatusCode::BAD_REQUEST, StatusCode::BAD_REQUEST),
            Some(_) => (StatusCode::NOT_FOUND, StatusCode::NOT_FOUND),
        };
        for method in [Method::GET, Method::DELETE] {
            let r = tokio::time::timeout(soon, t.b.handle(req(method, None, session, BOTH)))
                .await
                .unwrap_or_else(|_| panic!("{what}: waited"));
            assert_eq!(r.status(), want_get, "{what}");
        }
        for msg in [&call, &note] {
            let r = tokio::time::timeout(soon, t.b.handle(post(msg, session)))
                .await
                .unwrap_or_else(|_| panic!("{what}: waited"));
            assert_eq!(r.status(), want_post, "{what}");
        }
    }
    // While undecided, any other method lists all three.
    let r = t.b.handle(req(Method::PUT, None, None, BOTH)).await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(r.headers()[header::ALLOW], "GET, POST, DELETE");
    assert_eq!(t.b.state().probe, Probe::Undecided);
}

#[tokio::test]
async fn a_closing_bridge_answers_an_initialize_waiting_for_the_verdict_with_503() {
    let mut t = Scripted::raw(patient());
    t.ask();
    t.read_probe().await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    until_waiting_for_the_verdict(&t.b, 2).await;
    t.b.close();
    assert_eq!(
        task.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

/// Returns once `n` handlers wait for the verdict.
async fn until_waiting_for_the_verdict(b: &Bridge, n: usize) {
    for _ in 0..500 {
        if b.shared.wake.receiver_count() == n {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("{n} handlers never waited for the verdict");
}

#[tokio::test]
async fn a_failed_write_to_stdin_closes_the_bridge_with_no_verdict() {
    // The child's stdout stays open: only the write can end the bridge.
    let (ours, _child_end) = tokio::io::duplex(1 << 20);
    let (rd, _unused) = tokio::io::split(ours);
    // The bridge's `initialize` does not fit this pipe, so its write waits
    // until the child reads it or goes away.
    let (stdin, child_stdin) = tokio::io::duplex(16);
    let (_unread, wr) = tokio::io::split(stdin);
    let b = Bridge::new(rd, wr, patient(), recorder().0);
    let bridge = b.clone();
    let waiting =
        tokio::spawn(async move { bridge.handle(post_json(&modern_call(1, "x"), None)).await });
    until_waiting_for_the_verdict(&b, 1).await;
    drop(child_stdin);
    tokio::time::timeout(Duration::from_secs(5), b.closed())
        .await
        .expect("the bridge closes when its initialize cannot be written");
    assert_eq!(
        waiting.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
    assert_eq!(b.state().probe, Probe::Initializing);
    let r = b.handle(post_json(&init_msg(2, "a"), None)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn untagged_child_notifications_on_a_v2_process_are_dropped() {
    let mut t = Scripted::v2(patient(), V2).await;
    let (mut r, _fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(r.body_mut()).await.unwrap();
    t.write(b"{\"jsonrpc\":\"2.0\",\"method\":\"notifications/tools/list_changed\"}\n")
        .await;
    barrier(&mut t).await;
    // No GET stream exists, and a listen takes only what is tagged for it.
    assert!(quiet(r.body_mut(), SILENCE).await);
    assert!(t.b.state().sessions.is_empty());
}

#[tokio::test]
async fn the_notes_about_one_client_name_for_the_two_kinds_of_refusal_do_not_collide() {
    // A silent child: its enveloped `initialize` is refused as MCP v1; then a
    // rejection naming only 2026 versions makes it MCP v2.
    let mut t = Scripted::raw(quick());
    let w = post_wire(&t.b, &enveloped_init(1, Some("x"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(1),
    );
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "x"), None)).await });
    until_queued(&t.b, 1).await;
    let own = t.read_own_initialize().await;
    t.write(format!("{}\n", init_refused(own["id"].clone())).as_bytes())
        .await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, init_refused(2));
    let w = post_wire(&t.b, &init_msg(3, "x")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(3),
    );
    assert_eq!(
        client_notes(&t.events),
        [
            r#"The client "x" sent an initialize request with the 2026-07-28 request metadata; it was refused and not forwarded."#,
            r#"The client "x" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#,
        ]
    );
}

// The MCP version setting: the verdict from the start, nothing asked.

fn set_to(choice: VersionChoice) -> BridgeConfig {
    BridgeConfig {
        mcp_version: choice,
        ..patient()
    }
}

fn fake_set_to(era: FakeEra, choice: VersionChoice) -> (Bridge, Events) {
    let (rd, wr, _task) = FakeServer::pipe(FakeConfig {
        era,
        ..FakeConfig::default()
    });
    let (sink, events) = recorder();
    (Bridge::new(rd, wr, set_to(choice), sink), events)
}

#[tokio::test]
async fn set_to_v1_the_childs_first_line_is_the_initialize_and_2026_requests_fall_back() {
    let mut t = Scripted::raw(set_to(VersionChoice::V1));
    assert_eq!(versions(&t.events), [McpVersion::V1]);
    let discover = stateless(rpc(1, "server/discover", json!({})));
    let w = post_wire(&t.b, &discover).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"dual","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    assert_eq!(w.status, StatusCode::OK, "{w:?}");
    assert_eq!(w.body["result"]["serverInfo"]["name"], "dual");
    assert_eq!(versions(&t.events), [McpVersion::V1]);
    assert!(server_notes(&t.events).is_empty());
}

#[tokio::test]
async fn set_to_v1_a_2026_only_child_is_reported_once_and_its_rejections_pass_unchanged() {
    let (b, events) = fake_set_to(FakeEra::Modern, VersionChoice::V1);
    for id in [1, 2] {
        let w = post_wire(&b, &init_msg(id, "a")).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            json!({"jsonrpc":"2.0","id":id,"error":{"code":-32022,
                "message":"connection is serving the 2026-07-28 protocol; the initialize handshake is not accepted",
                "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}}),
        );
    }
    // No flip: 2026 traffic still gets the MCP v1 fallback.
    let w = post_wire(&b, &stateless(rpc(3, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(3));
    assert_eq!(versions(&events), [McpVersion::V1, McpVersion::NotV1]);
    assert_eq!(
        server_notes(&events),
        [
            "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings."
        ]
    );
}

#[tokio::test]
async fn set_to_v2_the_bridge_refuses_2025_and_takes_no_response_for_a_probe_answer() {
    let mut t = Scripted::raw(set_to(VersionChoice::V2));
    assert_eq!(versions(&t.events), [McpVersion::V2]);
    let w = post_wire(&t.b, &init_msg(1, "Claude")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(1),
    );
    assert_eq!(
        client_notes(&t.events),
        [
            r#"The client "Claude" uses MCP v1 and was refused: this server speaks MCP v2 (protocol 2026-07-28)."#
        ]
    );
    let b = t.b.clone();
    let discover = stateless(rpc(2, "server/discover", json!({})));
    let task = tokio::spawn(async move { b.handle(post_json(&discover, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "server/discover");
    assert_ne!(
        fwd["id"], PROBE_ID,
        "the child's first line is the client's"
    );
    let stray =
        json!({"jsonrpc":"2.0","id":PROBE_ID,"result":{"supportedVersions":["2025-06-18"]}});
    t.write(format!("{stray}\n").as_bytes()).await;
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"supportedVersions":["2026-07-28"],
        "capabilities":{}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    assert_eq!(w.status, StatusCode::OK, "{w:?}");
    assert_eq!(w.body["id"], 2);
    assert_eq!(versions(&t.events), [McpVersion::V2]);
    assert_eq!(notes(&t.events).len(), 1, "{:?}", notes(&t.events));
}

#[tokio::test]
async fn set_to_v2_a_2025_only_child_answers_discovers_itself_and_is_noted_once() {
    let (b, events) = fake_set_to(FakeEra::Legacy, VersionChoice::V2);
    for id in [1, 2] {
        let w = post_wire(&b, &stateless(rpc(id, "server/discover", json!({})))).await;
        assert_eq!(w.status, StatusCode::NOT_FOUND, "{w:?}");
        assert_eq!(w.body["id"], id);
        assert_eq!(w.body["error"]["code"], -32601, "the child's own error");
    }
    assert_eq!(
        notes(&events),
        [
            "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings."
        ]
    );
    assert_eq!(versions(&events), [McpVersion::V2]);
}

#[tokio::test]
async fn an_enveloped_initialized_is_accepted_set_to_v2_and_refused_set_to_v1_or_on_a_silent_probe_and_never_written()
 {
    let note = modern_note("notifications/initialized");
    let mut t = Scripted::raw(set_to(VersionChoice::V2));
    let r = t.b.handle(post(&note, None)).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(text_body(r).await, "");
    assert!(
        nothing_more(&mut t).await,
        "neither it nor a server/discover was written"
    );

    let mut t = Scripted::raw(set_to(VersionChoice::V1));
    let w = post_wire(&t.b, &note).await;
    expect_refused_legacy_notification(&w);
    assert!(nothing_more(&mut t).await, "nothing reached the child");

    let (mut t, _first) = silenced_child().await;
    let w = post_wire(&t.b, &note).await;
    expect_refused_legacy_notification(&w);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn set_to_v2_a_client_refused_after_the_child_showed_it_does_not_speak_v2_is_not_noted() {
    let (b, events) = fake_set_to(FakeEra::Legacy, VersionChoice::V2);
    let w = post_wire(&b, &stateless(rpc(1, "server/discover", json!({})))).await;
    assert_eq!(w.status, StatusCode::NOT_FOUND, "{w:?}");
    assert_eq!(w.body["error"]["code"], -32601, "the child's own error");
    let w = post_wire(&b, &init_msg(2, "Claude")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_initialize(2),
    );
    assert_eq!(
        notes(&events),
        [
            "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings."
        ]
    );
}
