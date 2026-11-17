use super::*;
use std::time::Duration;

use http_body_util::BodyExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::testing::{FakeConfig, FakeEnd, FakeEra, FakeServer};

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
    let (b, _task) = era_fake(FakeEra::DualConcurrent);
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

    // 2026-07-28: no session, the version in `_meta`; passed through as is.
    let r = last(b.handle(post(&stateless(call.clone()), None)).await).await;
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
async fn cancellation_both_ways() {
    let (b, _task) = era_fake_with(FakeEra::DualConcurrent, holds());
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

    // 2026: dropping the stream is.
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
        seen = stats(&b, &a).await["cancelled"].as_array().unwrap().len();
        if seen == 2 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(seen, 2);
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

/// A bridge over a pipe the test plays the child on.
struct Scripted {
    b: Bridge,
    events: Events,
    from_bridge:
        tokio::io::Lines<tokio::io::BufReader<tokio::io::ReadHalf<tokio::io::DuplexStream>>>,
    to_bridge: tokio::io::WriteHalf<tokio::io::DuplexStream>,
}

impl Scripted {
    fn new(cfg: BridgeConfig) -> Self {
        Self::with_pipe(cfg, 1 << 20)
    }

    /// `pipe` bytes fit between the bridge and a child that doesn't read.
    fn with_pipe(cfg: BridgeConfig, pipe: usize) -> Self {
        Self::with_pipe_in(cfg, pipe, Role::Both)
    }

    fn in_role(cfg: BridgeConfig, role: Role) -> Self {
        Self::with_pipe_in(cfg, 1 << 20, role)
    }

    fn with_pipe_in(cfg: BridgeConfig, pipe: usize, role: Role) -> Self {
        let (ours, theirs) = tokio::io::duplex(pipe);
        let (rd, wr) = tokio::io::split(ours);
        let (sink, events) = recorder();
        let b = Bridge::with_role(rd, wr, cfg, sink, role);
        let (crd, cwr) = tokio::io::split(theirs);
        Self {
            b,
            events,
            from_bridge: tokio::io::BufReader::new(crd).lines(),
            to_bridge: cwr,
        }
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
        let probe = self.read().await;
        assert_eq!(probe["method"], "server/discover");
        let meta = &probe["params"]["_meta"];
        assert_eq!(meta[META_VERSION], "2026-07-28");
        assert_eq!(meta[META_CAPS], json!({}));
        assert_eq!(meta[META_INFO]["name"], "mcpwarp-stdio-bridge");
        let reply = json!({"jsonrpc":"2.0","id":probe["id"],
            "result":{"supportedVersions":versions,"capabilities":{}}});
        self.write(format!("{reply}\n").as_bytes()).await;
        probe["id"].as_u64().unwrap()
    }
}

#[tokio::test]
async fn concurrent_initializes_share_one_handshake() {
    let mut t = Scripted::new(BridgeConfig::default());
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
    let r1 = last(first.await.unwrap()).await;
    let r2 = last(second.await.unwrap()).await;
    assert_eq!(
        (r1["id"].clone(), r2["id"].clone()),
        (json!(1), json!("two"))
    );
    assert_eq!(r1["result"], r2["result"]);
    // Only the one initialize reached the child.
    let call = stateless(tool(5, "echo", json!({})));
    let pending = tokio::spawn({
        let b = b.clone();
        async move { b.handle(post(&call, None)).await }
    });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(BridgeConfig {
        max_line: 256,
        ..BridgeConfig::default()
    });
    let call = stateless(tool(1, "echo", json!({})));
    let b = t.b.clone();
    let pending = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(BridgeConfig::default());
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
    let t = Scripted::with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..BridgeConfig::default()
        },
        64,
    );
    t.b.assume(Verdict::Modern {
        supported: vec!["2026-07-28".into()],
    });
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
    let mut t = Scripted::new(BridgeConfig::default());
    // A 2026 request in flight; the child asks for sampling meanwhile.
    let b = t.b.clone();
    let call = stateless(tool(1, "slow", json!({})));
    let _pending = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let (b, _task) = era_fake_with(FakeEra::DualConcurrent, holds());
    let a = init(&b, "observer").await;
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
    assert_eq!(stats(&b, &a).await["cancelled"], json!([]));
    assert_eq!(b.pending_len(), 1);
    // Its own stream closing is what cancels it.
    drop(held);
    let mut n = 0;
    for _ in 0..50 {
        n = stats(&b, &a).await["cancelled"].as_array().unwrap().len();
        if n == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(n, 1);
}

/// A scripted child with a 2025 session already set up.
async fn scripted_session(cfg: BridgeConfig) -> (Scripted, String) {
    let mut t = Scripted::new(cfg);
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
    let mut t = Scripted::new(BridgeConfig {
        post_budget: 300,
        ..patient()
    });
    let mut call = stateless(tool(1, "slow", json!({})));
    call["params"]["_meta"]["progressToken"] = json!("t");
    let b = t.b.clone();
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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

fn era_bridge(cfg: FakeConfig) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    era_bridge_with(cfg, patient())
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

/// What the bridge answers a 2026 request for a child it took for a 2025 one
/// that has not negotiated anything.
fn refused_legacy(id: impl Into<Value>) -> Value {
    err(
        id,
        -32600,
        "This MCP server needs the initialize handshake of an earlier protocol version; it does not support protocol version 2026-07-28.",
    )
}

/// What the bridge itself answers 2025 traffic for a child known to speak
/// only 2026-07-28.
fn refused_modern_only(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32600,
        "message":"This server speaks only MCP protocol version 2026-07-28 and has no initialize handshake.",
        "data":{"supported":["2026-07-28"]}}})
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
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
    assert!(r["result"].get("resultType").is_none());
}

// Cell 2: 2025 client, 2026-only child.

#[tokio::test]
async fn matrix_2025_client_on_2026_child_gets_a_400_naming_its_versions_and_no_session() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        init_refused(1),
    );

    // Known to be modern-only now: the next initialize is answered without
    // reaching the child.
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(2),
    );
    // The one initialize, the bridge's probe and this call reached the child.
    assert_eq!(modern_stats(&b).await["requests"], 3);

    // A client that ignores the error and goes on with a session of its own
    // making gets the same answer.
    let w = wire(
        b.handle(post(&rpc(3, "tools/list", json!({})), Some("made-up")))
            .await,
    )
    .await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(3),
    );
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
    // The child saw the probe and nothing else.
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        (s["discover"].clone(), s["requests"].clone()),
        (json!(1), json!(3))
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
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
    let r = last(
        b.handle(post(
            &stateless(tool(3, "echo", json!({"text":"hi"}))),
            None,
        ))
        .await,
    )
    .await;
    assert_eq!(text(&r), "hi");
}

#[tokio::test]
async fn matrix_2026_client_dropping_its_stream_sends_the_child_a_cancellation_for_the_forwarded_id()
 {
    // Existing tests pin the drop-to-cancel mechanics on 2025 children;
    // this pins what a 2026 child receives: the request with its `_meta`
    // intact, and a cancellation naming the id the bridge forwarded (not the
    // client's).
    let mut t = Scripted::new(holds());
    let b = t.b.clone();
    let call = stateless(tool(7, "slow", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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

// Cell 5: one child, a 2026 request before and after a 2025 client's handshake.

#[tokio::test]
async fn matrix_shared_2025_child_refuses_2026_requests_before_and_after_a_2025_handshake() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let list = |id: u64| stateless(rpc(id, "tools/list", json!({})));
    let w = wire(b.handle(post(&list(1), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    init(&b, "legacy-client").await;
    let w = wire(b.handle(post(&list(2), None)).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(2),
    );
}

#[tokio::test]
async fn matrix_shared_2026_child_ignores_a_failed_2025_handshake() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let before = modern_list(&b, 1).await;
    assert_eq!(before["result"]["resultType"], "complete");
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    let w = wire(resp).await;
    assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
    assert_eq!(w.body["error"]["code"], -32601);
    assert_eq!(modern_list(&b, 3).await["result"], before["result"]);
}

// Dual-era children that lock one era for life, as the real SDKs do (see
// `FakeEra::DualTs` and `DualPy`): what the bridge does today when a 2025 and
// a 2026 client share one such child. Two arrival orders per style, plus a
// 2026 client that starts with `server/discover`. One child serves one era;
// the other era's client is refused. That is today's behaviour, expected to
// change with one child process per era: the refused client of the other era
// then gets served by a second process, so those refusals, and the counts and
// `order` of what the one child saw, are the outcomes that flip.

/// The bridge's refusal of a 2026 request once a 2025 client has initialized
/// the child.
fn refused_after_2025_handshake(id: impl Into<Value>) -> Value {
    err(
        id,
        -32600,
        "This MCP server needs the initialize handshake; it does not support protocol version 2026-07-28 (it negotiated 2025-06-18).",
    )
}

/// The methods a locking fake saw, in arrival order, from its `stats`.
fn order(stats: &Value) -> Vec<&str> {
    stats["order"]
        .as_array()
        .unwrap()
        .iter()
        .map(|m| m.as_str().unwrap())
        .collect()
}

/// The bridge's own probe in [`order`].
const PROBE: &str = "server/discover as mcpwarp-stdio-bridge";

/// What a TS-style child locked to 2026 answers `init_msg`'s `initialize`.
fn ts_locked_to_2026(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32022,
        "message":"Unsupported protocol version: 2025-06-18",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}})
}

/// What a Python-style child locked to 2026 answers `init_msg`'s `initialize`.
fn py_locked_to_2026(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32022,
        "message":"connection is serving the 2026-07-28 protocol; the initialize handshake is not accepted",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}})
}

async fn post_wire(b: &Bridge, msg: &Value) -> Wire {
    wire(b.handle(post(msg, None)).await).await
}

/// Whether the bridge holds a legacy verdict on the child that it will ask
/// about again later (an error other than -32601), as opposed to for good.
fn probe_is_soft(b: &Bridge) -> bool {
    matches!(b.state().probe, Probe::Done { soft: true, .. })
}

/// A 2025 client first, then a 2026 client: the 2026 client gets the
/// bridge's own 400 and the child never sees its request.
async fn two_clients_2025_first(era: FakeEra) -> (Bridge, String) {
    let (b, _task) = era_fake(era);
    let sid = init(&b, "legacy-client").await;
    let list = |id: u64| stateless(rpc(id, "tools/list", json!({})));
    let w = post_wire(&b, &list(2)).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(2),
    );
    let w = post_wire(&b, &list(3)).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(3),
    );
    // The 2025 session is unharmed.
    let r = last(
        b.handle(post(&rpc(4, "tools/list", json!({})), Some(&sid)))
            .await,
    )
    .await;
    assert!(r["result"].get("resultType").is_none());
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
    (b, sid)
}

#[tokio::test]
async fn matrix_ts_style_dual_child_2025_client_first_locks_out_the_2026_client() {
    let (b, sid) = two_clients_2025_first(FakeEra::DualTs).await;
    // -32601 to the bridge's probe says "no such method": settled for good.
    assert!(!probe_is_soft(&b));
    let s = stats(&b, &sid).await;
    // The handshake, one probe (the second 2026 request reused its verdict),
    // the 2025 `tools/list` and this call; no 2026 request got through.
    assert_eq!(
        (
            s["initialize"].clone(),
            s["discover"].clone(),
            s["requests"].clone()
        ),
        (json!(1), json!(1), json!(4))
    );
    assert_eq!(
        order(&s),
        [
            "initialize",
            "notifications/initialized",
            PROBE,
            "tools/list",
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn matrix_py_style_dual_child_2025_client_first_locks_out_the_2026_client() {
    let (b, sid) = two_clients_2025_first(FakeEra::DualPy).await;
    // -32600 to the probe is an error other than "no such method": the
    // bridge takes the child for a 2025 one only for now and will ask again.
    // Today's behaviour, expected to change with one process per era.
    assert!(probe_is_soft(&b));
    let s = stats(&b, &sid).await;
    assert_eq!(
        (
            s["initialize"].clone(),
            s["discover"].clone(),
            s["requests"].clone()
        ),
        (json!(1), json!(1), json!(4))
    );
    assert_eq!(
        order(&s),
        [
            "initialize",
            "notifications/initialized",
            PROBE,
            "tools/list",
            "tools/call"
        ]
    );
}

/// A 2026 client first, then a 2025 client: the `initialize` reaches the
/// child once and its own error comes back as the 400; after that the bridge
/// refuses 2025 traffic itself.
async fn two_clients_2026_first(era: FakeEra, locked_error: fn(u64) -> Value) {
    let (b, _task) = era_fake(era);
    let before = modern_list(&b, 1).await;
    assert_eq!(before["result"]["resultType"], "complete");
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        locked_error(2),
    );
    let resp = b.handle(post(&init_msg(3, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(3),
    );
    assert!(b.state().sessions.is_empty());
    // The 2026 client is unharmed.
    assert_eq!(modern_list(&b, 4).await["result"], before["result"]);
    // The probe, `tools/list` twice, the one `initialize` that reached the
    // child, and this call.
    let s = modern_stats(&b).await;
    assert_eq!(
        (
            s["initialize"].clone(),
            s["discover"].clone(),
            s["requests"].clone()
        ),
        (json!(0), json!(1), json!(5))
    );
    assert_eq!(
        order(&s),
        [
            PROBE,
            "tools/list",
            "initialize",
            "tools/list",
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn matrix_ts_style_dual_child_2026_client_first_locks_out_the_2025_client() {
    two_clients_2026_first(FakeEra::DualTs, ts_locked_to_2026).await;
}

#[tokio::test]
async fn matrix_py_style_dual_child_2026_client_first_locks_out_the_2025_client() {
    two_clients_2026_first(FakeEra::DualPy, py_locked_to_2026).await;
}

/// A 2026 client whose first request is `server/discover`, then a 2025
/// client. The bridge's own probe goes first and the client's discover
/// follows it, so the child sees two.
async fn discover_first(era: FakeEra) -> Bridge {
    let (b, _task) = era_fake(era);
    let w = post_wire(&b, &stateless(rpc(1, "server/discover", json!({})))).await;
    assert_eq!(w.status, StatusCode::OK, "{w:?}");
    assert_eq!(w.ctype, SSE);
    assert_eq!(w.body["id"], 1);
    assert_eq!(w.body["result"]["resultType"], "complete");
    assert_eq!(w.body["result"]["supportedVersions"], json!(["2026-07-28"]));
    b
}

#[tokio::test]
async fn matrix_ts_style_dual_child_discover_does_not_lock_so_the_2025_client_still_gets_in() {
    let b = discover_first(FakeEra::DualTs).await;
    let sid = init(&b, "legacy-client").await;
    // Now it is locked to 2025: the verdict from before is dropped, the
    // next 2026 request probes again and is refused. That a 2026 client which
    // already got a discover result is refused is today's behaviour, expected
    // to change with one process per era.
    let w = post_wire(&b, &stateless(rpc(2, "server/discover", json!({})))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(2),
    );
    let s = stats(&b, &sid).await;
    // Discovers: the probe, the client's, the probe again.
    assert_eq!(
        (s["initialize"].clone(), s["discover"].clone()),
        (json!(1), json!(3))
    );
    assert_eq!(
        order(&s),
        [
            PROBE,
            "server/discover",
            "initialize",
            "notifications/initialized",
            PROBE,
            "tools/call"
        ]
    );
}

#[tokio::test]
async fn matrix_py_style_dual_child_discover_locks_it_to_2026_before_the_2025_client_arrives() {
    let b = discover_first(FakeEra::DualPy).await;
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        py_locked_to_2026(2),
    );
    let s = modern_stats(&b).await;
    // Both discovers, the rejected `initialize`, this call.
    assert_eq!(
        (
            s["initialize"].clone(),
            s["discover"].clone(),
            s["requests"].clone()
        ),
        (json!(0), json!(2), json!(4))
    );
    // The bridge's own probe was the child's first request, and it locked
    // the child.
    assert_eq!(
        order(&s),
        [PROBE, "server/discover", "initialize", "tools/call"]
    );
}

#[tokio::test(start_paused = true)]
async fn matrix_py_style_dual_child_booting_with_both_eras_queued_serves_the_first_to_arrive() {
    let (b, _task) = era_bridge(FakeConfig {
        era: FakeEra::DualPy,
        boot: Some(Duration::from_millis(300)),
        ..FakeConfig::default()
    });
    // Both messages sit in the child's backlog until it boots, the
    // `initialize` first.
    let c = b.clone();
    let handshake =
        tokio::spawn(async move { c.handle(post(&init_msg(1, "legacy-client"), None)).await });
    for _ in 0..100 {
        if b.pending_len() == 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(b.pending_len(), 1, "the initialize is in flight");
    let w = post_wire(&b, &stateless(rpc(2, "tools/list", json!({})))).await;
    // The 2026 client gets the bridge's own refusal, not the child's.
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(2),
    );
    // The 2025 client gets its session.
    let resp = handshake.await.unwrap();
    assert_eq!(resp.status(), StatusCode::OK);
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    let r = last(resp).await;
    assert_eq!(r["id"], 1);
    assert_eq!(r["result"]["protocolVersion"], "2025-06-18");
    // The probe's answer predates the handshake's: it went to the waiter and
    // was not kept, so the next 2026 request asks again.
    assert!(matches!(b.state().probe, Probe::NotSent));
    let s = stats(&b, &sid).await;
    assert_eq!(order(&s), ["initialize", PROBE, "tools/call"]);
}

// Cell 3b: 2026 client, 2025-only child that never answers before `initialize`.
// The bridge takes it for a 2025 child once its probe times out.

async fn cancelled_count(b: &Bridge, sid: &str, want: usize) -> usize {
    let mut n = 0;
    for _ in 0..50 {
        n = stats(b, sid).await["cancelled"].as_array().unwrap().len();
        if n == want {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    n
}

#[tokio::test]
async fn matrix_2026_client_on_a_silent_2025_child_gets_a_400_after_the_probe_times_out() {
    let (b, _task) = era_fake_with(FakeEra::LegacySilent, quick());
    // SSE: the probe goes unanswered, then the 400.
    let started = Instant::now();
    let w = wire(
        b.handle(post(&stateless(rpc(1, "tools/list", json!({}))), None))
            .await,
    )
    .await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(started.elapsed() >= Duration::from_millis(400));
    assert_eq!(b.pending_len(), 0);

    // JSON: the verdict is cached, so no second wait.
    let started = Instant::now();
    let w = wire(
        b.handle(post_json(
            &stateless(rpc(2, "server/discover", json!({}))),
            None,
        ))
        .await,
    )
    .await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(2));
    assert!(started.elapsed() < Duration::from_millis(200));
    assert_eq!(b.pending_len(), 0);

    // The probe is left outstanding, not cancelled.
    let sid = init(&b, "legacy-client").await;
    assert_eq!(stats(&b, &sid).await["cancelled"], json!([]));
}

#[tokio::test]
async fn matrix_shared_silent_2025_child_refuses_2026_requests_before_and_after_a_2025_handshake() {
    let (b, _task) = era_fake_with(FakeEra::LegacySilent, quick());
    let w = wire(
        b.handle(post(&stateless(rpc(1, "tools/list", json!({}))), None))
            .await,
    )
    .await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let sid = init(&b, "legacy-client").await;
    // Asked again after the handshake; the answer is still no.
    let w = wire(
        b.handle(post(&stateless(rpc(2, "tools/list", json!({}))), None))
            .await,
    )
    .await;
    assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
    assert_eq!(w.body["error"]["code"], -32600);
    assert_eq!(b.pending_len(), 0);
    // The silent probe, and a second one after the handshake that the child
    // answers with an error this time.
    assert_eq!(stats(&b, &sid).await["discover"], 2);
}

// Concurrent handshakes against a 2026-only child.

#[tokio::test]
async fn concurrent_initializes_against_a_2026_child_all_get_a_400_and_no_session() {
    let mut t = Scripted::new(BridgeConfig::default());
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

    // Cached as modern-only: a third one is answered, not forwarded.
    let third = t.b.handle(post(&init_msg(3, "c"), None)).await;
    expect(
        &wire(third).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(3),
    );
    assert!(nothing_more(&mut t).await);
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
        let (b, _task) = era_bridge(FakeConfig {
            era: FakeEra::Legacy,
            pre_init_code,
            ..FakeConfig::default()
        });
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
    // The probe and this call: the refused requests never arrived.
    assert_eq!(modern_stats(&b).await["requests"], 2);
}

#[tokio::test]
async fn http_status_a_2026_childs_rejection_of_initialize_is_a_400_without_a_session_id() {
    let (b, _task) = era_fake(FakeEra::Modern);
    // The child's own error the first time, the bridge's own once it knows.
    for (accept, body) in [
        (BOTH, init_refused(1)),
        ("application/json", refused_modern_only(1)),
    ] {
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
        expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, body);
    }
}

#[tokio::test]
async fn http_status_a_silent_2025_child_gets_a_400_after_the_probe_times_out() {
    let (b, _task) = era_fake_with(FakeEra::LegacySilent, quick());
    let (sse, json) = both_forms(&b, &stateless(rpc(1, "server/discover", json!({}))), None).await;
    expect(&sse, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    expect(&json, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert_eq!(b.pending_len(), 0);
}

#[tokio::test]
async fn http_status_the_bridges_own_errors_are_4xx_json_in_both_forms() {
    let (b, _task) = era_fake(FakeEra::Modern);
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

// The probe: the bridge's own `server/discover`, and what it makes of the answer.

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
        Probe::Done { verdict, .. } => verdict.clone(),
        _ => panic!("no verdict yet"),
    }
}

async fn until_modern(b: &Bridge) {
    for _ in 0..500 {
        if matches!(
            b.state().probe,
            Probe::Done {
                verdict: Verdict::Modern { .. },
                ..
            }
        ) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the verdict never became modern");
}

/// A scripted child that answers the probe of one request with `reply`
/// (an object without `jsonrpc` or `id`).
async fn answered_probe(reply: Value) -> (Scripted, tokio::task::JoinHandle<Response<Body>>) {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let call = modern_call(1, "x");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    let mut reply = reply;
    reply["jsonrpc"] = json!("2.0");
    reply["id"] = probe["id"].clone();
    t.write(format!("{reply}\n").as_bytes()).await;
    (t, task)
}

#[tokio::test]
async fn the_probe_is_sent_once_and_requests_wait_behind_it() {
    let mut t = Scripted::new(BridgeConfig::default());
    let tasks: Vec<_> = (1..=3)
        .map(|i| {
            let b = t.b.clone();
            let call = modern_call(i, &format!("r{i}"));
            tokio::spawn(async move { b.handle(post(&call, None)).await })
        })
        .collect();
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    let meta = &probe["params"]["_meta"];
    assert_eq!(meta[META_VERSION], "2026-07-28");
    assert_eq!(meta[META_CAPS], json!({}));
    assert_eq!(meta[META_INFO]["name"], "mcpwarp-stdio-bridge");
    let more = tokio::time::timeout(SILENCE, t.from_bridge.next_line()).await;
    assert!(more.is_err(), "nothing but the probe: {more:?}");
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
    let mut t = Scripted::new(quick());
    let b = t.b.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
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
    match &t.b.state().probe {
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: true,
            late,
            ..
        } => assert_eq!(json!(late), json!([probe["id"]])),
        _ => panic!("legacy by timeout, probe outstanding"),
    }
}

/// True if the child gets no line within [`SILENCE`].
async fn nothing_more(t: &mut Scripted) -> bool {
    tokio::time::timeout(SILENCE, t.from_bridge.next_line())
        .await
        .is_err()
}

#[tokio::test]
async fn a_late_probe_answer_upgrades_the_verdict() {
    let mut t = Scripted::new(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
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
    let notes = t.events.lock().unwrap();
    assert!(
        notes
            .iter()
            .any(|e| matches!(e, BridgeEvent::Note(n) if n.contains("late"))),
        "{notes:?}"
    );
}

#[tokio::test]
async fn a_late_upgrade_does_not_replay_requests_refused_while_legacy() {
    let mut t = Scripted::new(quick());
    let refused: Vec<_> = (1..=2)
        .map(|i| {
            let b = t.b.clone();
            let call = stateless(tool(i, "refused_tool", json!({})));
            tokio::spawn(async move { b.handle(post(&call, None)).await })
        })
        .collect();
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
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
    assert_eq!(b.pending_len(), 0);
    until_modern(&b).await;
    // Served now; the child never heard a cancellation, nor the refused request.
    let s = modern_stats(&b).await;
    assert_eq!(s["cancelled"], json!([]));
    assert_eq!(
        (s["discover"].clone(), s["requests"].clone()),
        (json!(1), json!(2))
    );
    assert_eq!(
        text(&last(b.handle(post(&modern_call(2, "y"), None)).await).await),
        "y"
    );
}

#[tokio::test]
async fn a_late_answer_that_predates_the_handshake_is_not_kept() {
    let mut t = Scripted::new(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let old = t.read().await;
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

    // Only now the first probe's answer arrives. It is not the verdict.
    let late = json!({"jsonrpc":"2.0","id":old["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{late}\n").as_bytes()).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "z"), None)).await });
    let id = t.answer_probe(&["2026-07-28"]).await;
    assert_ne!(json!(id), old["id"], "a fresh probe");
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "z");
}

#[tokio::test]
async fn a_child_that_exits_during_the_probe_fails_the_waiters_with_503() {
    let mut t = Scripted::new(BridgeConfig::default());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    assert_eq!(t.read().await["method"], "server/discover");
    t.to_bridge.shutdown().await.unwrap();
    let r = task.await.unwrap();
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
}

#[tokio::test]
async fn a_dual_era_answer_to_the_probe_is_modern_and_forwards_requests() {
    for versions in [vec!["2026-07-28", "2025-11-25"], vec!["2026-07-28"]] {
        let (mut t, task) = answered_probe(json!({"result":{"supportedVersions":versions}})).await;
        answer_echo(&mut t).await;
        assert_eq!(text(&last(task.await.unwrap()).await), "x");
        assert_eq!(
            verdict_of(&t.b),
            Verdict::Modern {
                supported: versions.iter().map(|v| (*v).to_owned()).collect()
            }
        );
    }
}

#[tokio::test]
async fn an_unsupported_version_error_to_the_probe_is_modern_and_keeps_the_versions() {
    let reply = json!({"error":{"code":-32022,"message":"Unsupported protocol version",
        "data":{"supported":["2026-07-28","2025-06-18"]}}});
    let (mut t, task) = answered_probe(reply).await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into(), "2025-06-18".into()]
        }
    );
}

#[tokio::test]
async fn header_and_capability_errors_to_the_probe_are_modern() {
    for code in [-32020, -32021] {
        let reply = json!({"error":{"code":code,"message":"nope"}});
        let (mut t, task) = answered_probe(reply).await;
        answer_echo(&mut t).await;
        assert_eq!(text(&last(task.await.unwrap()).await), "x");
        assert_eq!(verdict_of(&t.b), Verdict::Modern { supported: vec![] });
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
        // The silent one is only taken for legacy once the probe times out.
        let timers = if era == FakeEra::Legacy {
            patient()
        } else {
            quick()
        };
        let (b, _task) = era_fake_with(era, timers);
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
        assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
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
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let mut call = stateless(tool(1, "slow", json!({})));
    call["params"]["_meta"]["progressToken"] = json!("tok");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(BridgeConfig {
        head_hold: Duration::from_secs(5),
        ..patient()
    });
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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

#[tokio::test]
async fn a_modern_request_with_a_known_session_header_is_stateless() {
    let (b, _task) = era_fake_with(FakeEra::DualConcurrent, holds());
    let sid = init(&b, "legacy-client").await;
    let call = stateless(tool(2, "slow", json!({"ms": 5000})));
    let held = b.handle(post(&call, Some(&sid))).await;
    assert_eq!(held.status(), StatusCode::OK);
    drop(held);
    // Stateless: closing the stream cancels it at the child.
    assert_eq!(cancelled_count(&b, &sid, 1).await, 1);
    // `_meta` reached the child intact: it answered in the 2026 style.
    let r = last(b.handle(post(&modern_call(3, "hi"), Some(&sid))).await).await;
    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(text(&r), "hi");
}

// A child that refuses `initialize`: what the bridge makes of it.

/// A 2025 client's `initialize`, rejected by a modern-only child.
async fn rejected_by_modern_only(b: &Bridge) {
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    assert_eq!(resp.status(), StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn get_and_delete_are_405_on_a_modern_only_child() {
    let (b, _task) = era_fake(FakeEra::Modern);
    // Not known yet: as for any child, and a probe alone does not change it.
    let r = b.handle(req(Method::GET, None, None, BOTH)).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    last(b.handle(post(&modern_call(1, "hi"), None)).await).await;
    let r = b.handle(req(Method::GET, None, None, BOTH)).await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    rejected_by_modern_only(&b).await;
    for r in [
        b.handle(req(Method::GET, None, None, BOTH)).await,
        b.handle(req(Method::GET, None, Some("x"), BOTH)).await,
        b.handle(req(Method::DELETE, None, Some("x"), BOTH)).await,
    ] {
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(r.headers()[header::ALLOW], "POST");
    }
}

#[tokio::test]
async fn a_modern_only_child_refuses_all_2025_traffic_naming_its_versions() {
    let (b, _task) = era_fake(FakeEra::Modern);
    rejected_by_modern_only(&b).await;
    for session in [None, Some("made-up")] {
        let w = wire(
            b.handle(post(&rpc(7, "tools/list", json!({})), session))
                .await,
        )
        .await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_modern_only(7),
        );
        let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
        let w = wire(b.handle(post(&note, session)).await).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_modern_only(Value::Null),
        );
        let reply = json!({"jsonrpc":"2.0","id":1,"result":{}});
        let w = wire(b.handle(post(&reply, session)).await).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_modern_only(Value::Null),
        );
    }
    // 2026 requests are unaffected.
    assert_eq!(
        text(&last(b.handle(post(&modern_call(2, "hi"), None)).await).await),
        "hi"
    );
}

#[tokio::test]
async fn a_provisional_session_is_removed_when_the_late_initialize_reply_is_a_rejection() {
    let mut t = Scripted::new(quick());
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

    t.write(format!("{}\n", init_refused(fwd["id"].clone())).as_bytes())
        .await;
    assert_eq!(next(resp.body_mut()).await.unwrap(), init_refused(1));
    assert!(next(resp.body_mut()).await.is_none());
    assert!(!t.b.state().sessions.contains_key(&sid));
    // Known to be modern-only now: no session, no GET, nothing forwarded.
    assert_eq!(
        t.b.handle(req(Method::GET, None, Some(&sid), BOTH))
            .await
            .status(),
        StatusCode::METHOD_NOT_ALLOWED
    );
    let w = wire(t.b.handle(post(&init_msg(2, "b"), None)).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(2),
    );
    assert!(nothing_more(&mut t).await);
}

#[tokio::test]
async fn a_provisional_session_is_kept_when_the_late_initialize_reply_is_a_result() {
    let mut t = Scripted::new(quick());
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
    let mut t = Scripted::new(BridgeConfig::default());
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
    let mut t = Scripted::new(BridgeConfig {
        probe_timeout: Duration::from_millis(500),
        ..patient()
    });
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    assert_eq!(t.read().await["method"], "server/discover");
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
async fn an_initialize_rejection_never_overrides_a_legacy_answer_from_the_child() {
    let reply = json!({"error":{"code":-32601,"message":"Method not found"}});
    let (mut t, task) = answered_probe(reply).await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

    let rejection = |id: Value| {
        json!({"jsonrpc":"2.0","id":id,"error":{"code":-32601,"message":"nope",
            "data":{"supported":["2026-07-28"]}}})
    };
    for n in 2..=3 {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(n, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["method"], "initialize");
        t.write(format!("{}\n", rejection(fwd["id"].clone())).as_bytes())
            .await;
        // The child's error as it is, and not cached: the next one is forwarded.
        let resp = task.await.unwrap();
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        let mut expected = rejection(json!(n));
        expected["error"]["message"] = json!("nope");
        expect(
            &wire(resp).await,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            expected,
        );
    }
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);
    let w = wire(t.b.handle(post(&modern_call(4, "z"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(4));
}

#[tokio::test]
async fn a_rejected_initialize_on_a_dual_child_is_a_400_and_not_cached() {
    let reply = json!({"result":{"supportedVersions":["2026-07-28","2025-11-25"]}});
    let (mut t, task) = answered_probe(reply).await;
    answer_echo(&mut t).await;
    last(task.await.unwrap()).await;
    for n in 2..=3 {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(n, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["method"], "initialize");
        let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
            "error":{"code":-32602,"message":"bad params"}});
        t.write(format!("{rejection}\n").as_bytes()).await;
        let resp = task.await.unwrap();
        assert!(!resp.headers().contains_key(SESSION_HEADER));
        expect(
            &wire(resp).await,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            err(n, -32602, "bad params"),
        );
    }
    assert!(t.b.state().sessions.is_empty());
}

#[tokio::test]
async fn a_modern_looking_rejection_starts_a_probe_and_the_child_is_then_known_modern_only() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    // The 400 does not wait for the probe, which has not been answered yet.
    let resp = task.await.unwrap();
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    // The child's error, not rewritten.
    let body = err(1, -32601, "Method not found");
    expect(&wire(resp).await, StatusCode::BAD_REQUEST, JSON_TYPE, body);
    assert!(t.b.state().modern_only().is_none());
    // No versions in the error: the bridge asked the child itself.
    t.answer_probe(&["2026-07-28"]).await;
    for _ in 0..100 {
        if t.b.state().modern_only().is_some() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let w = wire(t.b.handle(post(&init_msg(2, "b"), None)).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(2),
    );
    assert!(nothing_more(&mut t).await);
}

#[tokio::test]
async fn a_rejection_that_is_not_about_a_missing_initialize_never_starts_a_probe() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32602,"message":"bad params"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        err(1, -32602, "bad params"),
    );
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(nothing_more(&mut t).await, "no server/discover was written");
}

#[tokio::test]
async fn a_modern_looking_rejection_is_answered_at_once_and_a_discover_is_written() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let started = Instant::now();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(t.read().await["method"], "server/discover");
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        err(1, -32601, "Method not found"),
    );
    // The probe is still unanswered (and has 30 s): the 400 did not wait.
    assert!(started.elapsed() < Duration::from_secs(5));
    // Nothing was cached: the next `initialize` is forwarded.
    let b = t.b.clone();
    let _next = tokio::spawn(async move { b.handle(post(&init_msg(2, "b"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
}

#[tokio::test]
async fn a_probe_started_by_a_rejection_times_out_and_upgrades_like_any_other() {
    let mut t = Scripted::new(BridgeConfig {
        probe_timeout: Duration::from_millis(500),
        ..patient()
    });
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    // It takes no slot, and a silent child makes it legacy for now.
    assert_eq!(t.b.pending_len(), 0);
    for _ in 0..100 {
        if matches!(t.b.state().probe, Probe::Done { soft: true, .. }) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);
    // The late answer upgrades it.
    let late = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"],"capabilities":{}}});
    t.write(format!("{late}\n").as_bytes()).await;
    until_modern(&t.b).await;
    assert_eq!(t.b.state().modern_only(), Some(vec!["2026-07-28".into()]));
}

#[tokio::test]
async fn a_successful_sse_initialize_does_not_wait_for_init_hold() {
    let mut t = Scripted::new(patient());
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
async fn a_child_listing_only_2026_is_not_locked_by_a_rejection_that_is_not_about_a_missing_initialize()
 {
    let (mut t, task) =
        answered_probe(json!({"result":{"supportedVersions":["2026-07-28"]}})).await;
    answer_echo(&mut t).await;
    last(task.await.unwrap()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32602,"message":"bad params"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let resp = task.await.unwrap();
    assert!(!resp.headers().contains_key(SESSION_HEADER));
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        err(2, -32602, "bad params"),
    );
    assert!(t.b.state().modern_only().is_none());

    // Not cached: the next one goes to the child, and works.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(3, "b"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let reply = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{reply}\n").as_bytes()).await;
    let resp = task.await.unwrap();
    assert!(resp.headers().contains_key(SESSION_HEADER));
}

#[tokio::test]
async fn a_probe_listing_a_legacy_version_beats_a_rejection_naming_only_modern_ones() {
    let reply = json!({"result":{"supportedVersions":["2026-07-28","2025-11-25"]}});
    let (mut t, task) = answered_probe(reply).await;
    answer_echo(&mut t).await;
    last(task.await.unwrap()).await;
    for n in 2..=3 {
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(n, "a"), None)).await });
        let fwd = t.read().await;
        assert_eq!(fwd["method"], "initialize");
        let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],"error":{"code":-32601,
            "message":"no","data":{"supported":["2026-07-28"]}}});
        t.write(format!("{rejection}\n").as_bytes()).await;
        let w = wire(task.await.unwrap()).await;
        assert_eq!(w.status, StatusCode::BAD_REQUEST, "{w:?}");
        assert_eq!(w.body["error"]["message"], "no");
    }
    assert!(t.b.state().modern_only().is_none());
    // Not modern-only: GET answers as for any child.
    assert_eq!(
        t.b.handle(req(Method::GET, None, None, BOTH))
            .await
            .status(),
        StatusCode::BAD_REQUEST
    );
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
    let mut t = Scripted::new(patient());
    let hello = "Hello, 世界";
    let call = |id: u64, name: &str| stateless(tool(id, name, json!({})));
    let send = |t: &Scripted, body: Value, name: &str| {
        let b = t.b.clone();
        let mut headers = without(&body, "mcp-name");
        headers.push(("mcp-name".to_owned(), name.to_owned()));
        let request = req_with(Method::POST, Some(&body), None, BOTH, &headers);
        tokio::spawn(async move { b.handle(request).await })
    };
    // The one that gets through also answers the probe.
    let task = send(&t, call(1, hello), "=?base64?SGVsbG8sIOS4lueVjA==?=");
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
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
async fn a_probe_that_never_left_the_bridge_is_sent_again() {
    // stdin is full for the whole probe timeout: a 1-line queue behind a
    // child that does not read.
    let mut t = Scripted::with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..quick()
        },
        32,
    );
    fill_stdin(&t).await;
    let w = wire(t.b.handle(post(&modern_call(1, "x"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    // Never written, so nothing can answer it late: not a standing verdict.
    assert!(matches!(t.b.state().probe, Probe::NotSent));
    // The child reads again.
    assert_eq!(t.read().await["method"], "notifications/x");
    assert_eq!(t.read().await["method"], "notifications/x");
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(2, "y"), None)).await });
    t.answer_probe(&["2026-07-28"]).await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
}

#[tokio::test]
async fn a_provisional_session_ends_with_an_error_event_when_the_child_dies() {
    let mut t = Scripted::new(quick());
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
    let t = Scripted::with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            ..quick()
        },
        32,
    );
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
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let _first = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    assert_eq!(t.read().await["method"], "initialize");
    let (sink, stream) = Sink::new(1024, true);
    let stale = Handshake {
        generation: 0,
        client_id: json!(9),
        sink,
    };
    let r =
        t.b.commit_provisional(&stale, stream, DropGuard::new(|| {}), None);
    assert!(r.is_err());
    assert!(t.b.state().sessions.is_empty());
}

#[tokio::test]
async fn a_probe_waiter_accepts_the_result_of_a_later_probe() {
    let mut t = Scripted::new(BridgeConfig::default());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    // A newer probe finished first, so this probe's own entry was replaced.
    let newer = probe["id"].as_u64().unwrap() + 10;
    t.b.shared.probe_tx.send_replace(Some((
        newer,
        Verdict::Modern {
            supported: vec!["2026-07-28".into()],
        },
    )));
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "x");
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
    assert_eq!(s["discover"], 1);
    // The probe, `initialize` and this call: the listens never arrived.
    assert_eq!(s["requests"], 3);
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
    // The probe and the stats call.
    assert_eq!(s["requests"], 2);
    assert_eq!(s["listens"], 0);
}

#[tokio::test]
async fn a_listen_to_a_child_without_it_is_a_404() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let msg = listen(1, json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(BridgeConfig {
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
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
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

/// A scripted child that has taken a listen and acknowledged it; the
/// client's response, the listen as the child saw it, and the child's ack.
async fn scripted_listen(
    t: &mut Scripted,
    id: impl Into<Value>,
    filter: Value,
) -> (Response<Body>, Value) {
    let b = t.b.clone();
    let msg = listen(id, filter);
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let filter = json!({"resourceSubscriptions": ["file:///x"]});
    let msg = listen("L", filter.clone());
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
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
async fn get_streams_and_listens_on_a_dual_child_each_get_only_their_own() {
    let (b, _task) = era_fake(FakeEra::DualConcurrent);
    let sid = init(&b, "a").await;
    let mut g = b.handle(req(Method::GET, None, Some(&sid), BOTH)).await;
    let (mut l, _) = open_listen(&b, 9, json!({"toolsListChanged": true})).await;

    last(
        b.handle(post(&tool(2, "notify", json!({})), Some(&sid)))
            .await,
    )
    .await;
    let n = next(g.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/tools/list_changed");
    assert!(n.pointer("/params/_meta").is_none());
    assert!(quiet(l.body_mut(), SILENCE).await);

    last(
        b.handle(post(&stateless(tool(3, "notify", json!({}))), None))
            .await,
    )
    .await;
    let n = next(l.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/tools/list_changed");
    assert_eq!(n["params"]["_meta"][META_SUBSCRIPTION], 9);
    assert!(quiet(g.body_mut(), SILENCE).await);

    last(
        b.handle(post(&tool(4, "log", json!({"text": "x"})), Some(&sid)))
            .await,
    )
    .await;
    let n = next(g.body_mut()).await.unwrap();
    assert_eq!(n["method"], "notifications/message");
    assert!(quiet(l.body_mut(), SILENCE).await);
}

#[tokio::test]
async fn a_slow_listener_is_cut_and_cancelled_at_the_child() {
    let mut t = Scripted::new(BridgeConfig {
        get_budget: 4096,
        ..patient()
    });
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
    let mut t = Scripted::new(BridgeConfig {
        head_hold: Duration::from_millis(200),
        ping_interval: Duration::from_millis(100),
        ..patient()
    });
    let b = t.b.clone();
    let msg = listen("L", json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(BridgeConfig {
        head_hold: hold,
        ..patient()
    });
    let b = t.b.clone();
    let msg = listen(1, json!({"toolsListChanged": true}));
    let start = Instant::now();
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
    let (_r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    let id = fwd["id"].as_u64().unwrap();
    assert!(id > 1 << 30 && id <= i32::MAX as u64, "{id}");
}

#[tokio::test]
async fn a_childs_cancel_naming_a_child_request_wins_over_a_listen_with_that_id() {
    let (mut t, sid) = scripted_session(patient()).await;
    let mut g = t.b.handle(req(Method::GET, None, Some(&sid), BOTH)).await;
    let (mut l, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    let n = fwd["id"].clone();
    next(l.body_mut()).await.unwrap();
    // The contrived case: the child numbers its own request like the listen.
    let ask = json!({"jsonrpc":"2.0","id":n,"method":"sampling/createMessage","params":{}});
    t.write(format!("{ask}\n").as_bytes()).await;
    let got = next(g.body_mut()).await.unwrap();
    assert_eq!(got["method"], "sampling/createMessage");
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":n}});
    t.write(format!("{cancel}\n").as_bytes()).await;
    let c = next(g.body_mut()).await.unwrap();
    assert_eq!(c["method"], "notifications/cancelled");
    assert_eq!(c["params"]["requestId"], got["id"]);
    let note = tagged("notifications/tools/list_changed", &n, json!({}));
    t.write(format!("{note}\n").as_bytes()).await;
    let m = next(l.body_mut()).await.unwrap();
    assert_eq!(m["params"]["_meta"][META_SUBSCRIPTION], "L");
    // The child request is gone, so the same cancel now names the listen.
    t.write(format!("{cancel}\n").as_bytes()).await;
    assert!(next(l.body_mut()).await.is_none());
}

#[tokio::test]
async fn a_late_child_cancel_naming_a_small_id_does_not_close_a_listen() {
    let (mut t, sid) = scripted_session(patient()).await;
    let mut g = t.b.handle(req(Method::GET, None, Some(&sid), BOTH)).await;
    let ask = json!({"jsonrpc":"2.0","id":1,"method":"sampling/createMessage","params":{}});
    t.write(format!("{ask}\n").as_bytes()).await;
    assert_eq!(
        next(g.body_mut()).await.unwrap()["method"],
        "sampling/createMessage"
    );
    let cancel =
        json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}});
    t.write(format!("{cancel}\n").as_bytes()).await;
    assert_eq!(
        next(g.body_mut()).await.unwrap()["method"],
        "notifications/cancelled"
    );
    let (mut l, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    next(l.body_mut()).await.unwrap();
    // The same cancel again, late, for a request that is long answered.
    t.write(format!("{cancel}\n").as_bytes()).await;
    barrier(&mut t).await;
    assert_eq!(t.b.state().open_listens(), 1);
    let note = tagged("notifications/tools/list_changed", &fwd["id"], json!({}));
    t.write(format!("{note}\n").as_bytes()).await;
    let m = next(l.body_mut()).await.unwrap();
    assert_eq!(m["params"]["_meta"][META_SUBSCRIPTION], "L");
}

#[tokio::test]
async fn a_tag_naming_a_plain_request_is_dropped() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let call = stateless(tool(5, "echo", json!({})));
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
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
    let mut t = Scripted::new(patient());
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
    let mut t = Scripted::new(patient());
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
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let msg = listen("L", json!({"toolsListChanged": true}));
    let task = tokio::spawn(async move { b.handle(post(&msg, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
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
    let mut t = Scripted::new(patient());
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
    let mut t = Scripted::new(patient());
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
async fn open_listens_do_not_block_initialize() {
    let (b, _task) = era_fake_with(
        FakeEra::DualConcurrent,
        BridgeConfig {
            max_in_flight: 1,
            max_listens: 2,
            ..patient()
        },
    );
    let tools = json!({"toolsListChanged": true});
    let (_a, _) = open_listen(&b, 1, tools.clone()).await;
    let (_c, _) = open_listen(&b, 2, tools).await;
    assert_eq!(b.state().open_listens(), 2);
    init(&b, "a").await;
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

// Probes that went unanswered: the cached verdict, and asking again.

/// For the tests that wait a probe out. Nothing they assert depends on a
/// gap between two requests: the interval is aged or restarted by hand.
fn reprobing() -> BridgeConfig {
    BridgeConfig {
        probe_timeout: Duration::from_millis(400),
        ..patient()
    }
}

fn set_since(b: &Bridge, at: Instant) {
    match &mut b.state().probe {
        Probe::Done { since, .. } => *since = at,
        _ => panic!("no verdict yet"),
    }
}

/// The interval has passed since the last probe timed out.
fn interval_passed(b: &Bridge) {
    let at = Instant::now()
        .checked_sub(Duration::from_secs(120))
        .expect("a clock that has run for two minutes");
    set_since(b, at);
}

/// The last probe has just timed out. Nothing awaits between this and the
/// request that follows it, so no stall can age it.
fn interval_started(b: &Bridge) {
    set_since(b, Instant::now());
}

/// The ids of the probes still outstanding and the one in flight, if any.
fn outstanding(b: &Bridge) -> (Vec<u64>, Option<u64>) {
    match &b.state().probe {
        Probe::Done { late, reprobe, .. } => (late.clone(), *reprobe),
        _ => panic!("no verdict yet"),
    }
}

async fn reprobe_idle(b: &Bridge) {
    for _ in 0..500 {
        if outstanding(b).1.is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the background probe never timed out");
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

/// A 2026 request that gets the cached 400.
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
    let mut t = Scripted::new(cfg);
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    (t, probe["id"].clone())
}

/// A child whose first probe went unanswered, with the verdict its timeout
/// leaves but without waiting for it (the timeout is the generous 30 s).
async fn silenced_child() -> (Scripted, Value) {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    let id = probe["id"].as_u64().unwrap();
    t.b.state().probe = Probe::Done {
        verdict: Verdict::Legacy,
        soft: true,
        soft_answers: 0,
        late: vec![id],
        since: Instant::now(),
        reprobe: None,
    };
    t.b.publish_probe(id, Verdict::Legacy);
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    (t, probe["id"].clone())
}

/// As [`silenced_child`], then the interval passes and a request starts a
/// background probe, which is returned too. It stays in flight.
async fn reprobing_child() -> (Scripted, Value, Value) {
    let (mut t, first) = silenced_child().await;
    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    let second = t.read().await;
    assert_eq!(second["method"], "server/discover");
    assert_ne!(second["id"], first);
    (t, first, second["id"].clone())
}

#[tokio::test]
async fn a_bare_initialize_rejection_after_a_silent_probe_probes_again() {
    let (mut t, first) = after_a_silent_probe(reprobing()).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    assert_ne!(probe["id"], first);
    // The rejection itself is not held up, and the probe takes no slot.
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(t.b.pending_len(), 0);

    t.write(&discover_result(&probe["id"], &["2026-07-28"]))
        .await;
    until_modern(&t.b).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(2, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
    let w = wire(t.b.handle(post(&init_msg(3, "a"), None)).await).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(3),
    );
}

#[tokio::test]
async fn a_request_asks_again_only_once_the_interval_has_passed() {
    let (mut t, _first) = silenced_child().await;
    // Within the interval: the cached 400, and the child hears nothing.
    interval_started(&t.b);
    refused_at_once(&t.b, 2).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);

    interval_passed(&t.b);
    refused_at_once(&t.b, 3).await;
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    assert_eq!(t.b.pending_len(), 0);

    t.write(&discover_result(&probe["id"], &["2026-07-28"]))
        .await;
    until_modern(&t.b).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(4, "z"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "z");
}

#[tokio::test]
async fn requests_do_not_wait_for_or_repeat_a_background_probe() {
    let (mut t, _first, second) = reprobing_child().await;
    assert_eq!(outstanding(&t.b).1, second.as_u64());
    for id in 3..6 {
        refused_at_once(&t.b, id).await;
    }
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    assert_eq!(t.b.pending_len(), 0);
}

#[tokio::test]
async fn a_late_modern_answer_to_any_outstanding_probe_upgrades_once() {
    let (mut t, first, second) = reprobing_child().await;
    assert_eq!(outstanding(&t.b).0.len(), 2);
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    until_modern(&t.b).await;
    // The other id is no probe's any more: its answer changes nothing and
    // goes nowhere.
    t.write(&discover_result(&second, &["2026-07-28", "2025-06-18"]))
        .await;
    barrier(&mut t).await;
    assert_eq!(
        verdict_of(&t.b),
        Verdict::Modern {
            supported: vec!["2026-07-28".into()]
        }
    );
    assert_eq!(t.b.pending_len(), 0);
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test]
async fn an_explicit_answer_to_an_outstanding_probe_settles_the_verdict_as_legacy() {
    let (mut t, first, second) = reprobing_child().await;
    let rejection = json!({"jsonrpc":"2.0","id":second,
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    barrier(&mut t).await;
    assert!(matches!(
        t.b.state().probe,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: false,
            ..
        }
    ));
    // The older probe's answer comes too late to matter.
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    barrier(&mut t).await;
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);
}

#[tokio::test]
async fn nothing_probes_after_an_explicit_legacy_answer() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":probe["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    let w = wire(task.await.unwrap()).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));

    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);

    // Nor does a modern-looking rejection of `initialize`.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(3, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test]
async fn a_background_probe_that_times_out_leaves_the_verdict_and_can_be_repeated() {
    let (mut t, first) = after_a_silent_probe(reprobing()).await;
    let timed_out_at = match &t.b.state().probe {
        Probe::Done { since, .. } => *since,
        _ => panic!("no verdict yet"),
    };
    interval_passed(&t.b);
    refused(&t.b, 2).await;
    let second = t.read().await["id"].clone();
    reprobe_idle(&t.b).await;
    assert!(matches!(
        t.b.state().probe,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: true,
            ..
        }
    ));
    assert_eq!(
        outstanding(&t.b).0,
        vec![first.as_u64().unwrap(), second.as_u64().unwrap()]
    );
    // Its timeout started the interval again.
    match &t.b.state().probe {
        Probe::Done { since, .. } => assert!(*since > timed_out_at),
        _ => unreachable!(),
    }
    interval_started(&t.b);
    refused(&t.b, 3).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);

    interval_passed(&t.b);
    refused(&t.b, 4).await;
    let third = t.read().await;
    assert_eq!(third["method"], "server/discover");
    assert_eq!(outstanding(&t.b).0.len(), 3);
    // Any of the three still upgrades it.
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    until_modern(&t.b).await;
}

#[tokio::test]
async fn outstanding_probe_ids_are_capped_and_stop_at_close() {
    let cfg = BridgeConfig {
        probe_timeout: Duration::from_millis(100),
        ..patient()
    };
    let (mut t, first) = after_a_silent_probe(cfg).await;
    for i in 0..6 {
        reprobe_idle(&t.b).await;
        interval_passed(&t.b);
        refused(&t.b, 10 + i).await;
        assert_eq!(t.read().await["method"], "server/discover");
        assert_eq!(t.b.pending_len(), 0);
        assert_eq!(t.b.state().requests_in_flight(), 0);
    }
    let (late, _) = outstanding(&t.b);
    assert_eq!(late.len(), PROBE_IDS);
    assert!(!late.contains(&first.as_u64().unwrap()));
    // The dropped id is no probe's any more.
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    barrier(&mut t).await;
    assert_eq!(verdict_of(&t.b), Verdict::Legacy);

    t.b.close();
    tokio::time::sleep(Duration::from_millis(350)).await;
    let w = t.b.handle(post(&modern_call(99, "z"), None)).await;
    assert_eq!(w.status(), StatusCode::SERVICE_UNAVAILABLE);
    while let Ok(Ok(Some(l))) =
        tokio::time::timeout(Duration::from_millis(100), t.from_bridge.next_line()).await
    {
        let m: Value = serde_json::from_str(&l).unwrap();
        assert_ne!(m["method"], "server/discover", "a probe after close: {l}");
    }
}

#[tokio::test]
async fn a_background_probe_that_never_left_the_bridge_does_not_start_the_interval() {
    // The first probe is accepted by the queue; then stdin stays full.
    let t = Scripted::with_pipe(
        BridgeConfig {
            stdin_queue: 1,
            probe_timeout: Duration::from_millis(300),
            ..patient()
        },
        32,
    );
    let w = wire(t.b.handle(post(&modern_call(1, "x"), None)).await).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(matches!(t.b.state().probe, Probe::Done { soft: true, .. }));
    fill_stdin(&t).await;
    interval_passed(&t.b);
    refused(&t.b, 2).await;
    assert!(outstanding(&t.b).1.is_some());
    reprobe_idle(&t.b).await;
    // Never written: not an outstanding probe, and no interval to wait out.
    assert_eq!(outstanding(&t.b).0.len(), 1);
    let since = match &t.b.state().probe {
        Probe::Done { since, .. } => *since,
        _ => unreachable!(),
    };
    assert!(since.elapsed() > Duration::from_secs(100));
    refused(&t.b, 3).await;
    assert!(outstanding(&t.b).1.is_some());
}

#[tokio::test]
async fn a_listen_on_a_silent_verdict_gets_the_400_and_starts_a_background_probe() {
    let (mut t, _first) = silenced_child().await;
    interval_passed(&t.b);
    let started = Instant::now();
    let w = wire(
        t.b.handle(post(&listen(5, json!({"toolsListChanged": true})), None))
            .await,
    )
    .await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(5));
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(t.read().await["method"], "server/discover");
    assert_eq!(t.b.state().open_listens(), 0);
}

#[tokio::test]
async fn a_successful_initialize_while_a_background_probe_is_in_flight_forgets_both() {
    let (mut t, first, second) = reprobing_child().await;
    let old = second.as_u64().unwrap();
    assert_eq!(outstanding(&t.b).1, Some(old));
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let ok = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{ok}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::OK);
    assert!(matches!(t.b.state().probe, Probe::NotSent));

    // The old probe's timer firing, and answers to both old probes, change
    // nothing.
    t.b.probe_timed_out(old, true);
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    t.write(&discover_result(&second, &["2026-07-28"])).await;
    barrier(&mut t).await;
    assert!(matches!(t.b.state().probe, Probe::NotSent));
    assert_eq!(t.b.pending_len(), 0);

    // A modern request waits behind a fresh first probe.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(7, "q"), None)).await });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    assert!(probe["id"].as_u64().unwrap() > old);
    t.b.probe_timed_out(old, true);
    assert!(matches!(t.b.state().probe, Probe::InFlight { .. }));
    assert!(!task.is_finished());
    t.write(&discover_result(
        &probe["id"],
        &["2025-06-18", "2026-07-28"],
    ))
    .await;
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "q");
}

#[tokio::test]
async fn modern_only_evidence_settles_the_verdict_while_a_background_probe_is_in_flight() {
    let (mut t, first, second) = reprobing_child().await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "initialize");
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found",
                 "data":{"supported":["2026-07-28"]}}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    let modern = Verdict::Modern {
        supported: vec!["2026-07-28".into()],
    };
    assert_eq!(verdict_of(&t.b), modern);
    assert_eq!(t.b.state().modern_only(), Some(vec!["2026-07-28".into()]));

    // The probe in flight times out, and both old ids are answered: nothing
    // changes, and nothing more is probed.
    t.b.probe_timed_out(second.as_u64().unwrap(), true);
    t.write(&discover_result(&second, &["2025-06-18", "2026-07-28"]))
        .await;
    t.write(&discover_result(&first, &["2025-06-18", "2026-07-28"]))
        .await;
    barrier(&mut t).await;
    assert_eq!(verdict_of(&t.b), modern);
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    // The next line the child gets is the request itself, not a probe.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(2, "y"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "y");
}

// Soft and explicit legacy answers to the probe.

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

fn is_soft_legacy(b: &Bridge) -> bool {
    matches!(
        b.state().probe,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: true,
            ..
        }
    )
}

fn is_explicit_legacy(b: &Bridge) -> bool {
    matches!(
        b.state().probe,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: false,
            ..
        }
    )
}

#[tokio::test]
async fn every_error_but_method_not_found_is_a_soft_answer() {
    for reply in [
        error_reply(-32603),
        error_reply(-32602),
        error_reply(-32600),
        error_reply(-32000),
        error_reply(-32019),
        error_reply(42),
        json!({"error":{"message":"no code"}}),
    ] {
        let t = answered_at_once(reply.clone()).await;
        assert!(is_soft_legacy(&t.b), "{reply}");
        assert!(outstanding(&t.b).0.is_empty());
    }
}

#[tokio::test]
async fn a_soft_answer_is_legacy_at_once_for_everyone_waiting_and_asked_again_later() {
    let mut t = Scripted::new(patient());
    let mut tasks = Vec::new();
    for id in 1..=3 {
        let b = t.b.clone();
        let call = modern_call(id, "x");
        tasks.push(tokio::spawn(
            async move { b.handle(post(&call, None)).await },
        ));
    }
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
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
    assert!(is_soft_legacy(&t.b));
    assert_eq!(t.b.pending_len(), 0);

    // Within the interval, which the answer started: nothing is asked.
    refused_at_once(&t.b, 4).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    // After it, another probe.
    interval_passed(&t.b);
    refused_at_once(&t.b, 5).await;
    assert_eq!(t.read().await["method"], "server/discover");
}

#[tokio::test]
async fn a_soft_answer_then_a_modern_answer_to_a_reprobe_upgrades() {
    let mut t = answered_at_once(error_reply(-32603)).await;
    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    t.write(&discover_result(&probe["id"], &["2026-07-28"]))
        .await;
    until_modern(&t.b).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(3, "z"), None)).await });
    answer_echo(&mut t).await;
    assert_eq!(text(&last(task.await.unwrap()).await), "z");
}

#[tokio::test]
async fn an_explicit_answer_is_permanent() {
    for reply in [error_reply(-32601), json!({"result":{"capabilities":{}}})] {
        let mut t = answered_at_once(reply.clone()).await;
        assert!(is_explicit_legacy(&t.b), "{reply}");
        interval_passed(&t.b);
        refused_at_once(&t.b, 2).await;
        assert!(nothing_for(&mut t, Duration::from_millis(80)).await);

        // Nor does a modern-looking rejection of `initialize` ask again.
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
        assert!(is_explicit_legacy(&t.b));
    }
}

#[tokio::test]
async fn an_explicit_answer_to_a_reprobe_makes_a_soft_verdict_permanent() {
    let mut t = answered_at_once(error_reply(-32603)).await;
    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    let probe = t.read().await;
    t.write(&discover_error(&probe["id"], -32601)).await;
    barrier(&mut t).await;
    assert!(is_explicit_legacy(&t.b));
    interval_passed(&t.b);
    refused_at_once(&t.b, 3).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test]
async fn a_second_soft_answer_keeps_it_soft_and_restarts_the_interval() {
    let mut t = answered_at_once(error_reply(-32603)).await;
    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    let probe = t.read().await;
    assert!(outstanding(&t.b).1.is_some());
    t.write(&discover_error(&probe["id"], -32603)).await;
    barrier(&mut t).await;
    assert!(is_soft_legacy(&t.b));
    // The in-flight marker is cleared, and the interval runs from the answer.
    assert_eq!(outstanding(&t.b), (Vec::new(), None));
    refused_at_once(&t.b, 3).await;
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
    interval_passed(&t.b);
    refused_at_once(&t.b, 4).await;
    assert_eq!(t.read().await["method"], "server/discover");
}

#[tokio::test]
async fn init_evidence_overwrites_a_soft_verdict_but_never_an_explicit_one() {
    for (reply, settles) in [(error_reply(-32602), true), (error_reply(-32601), false)] {
        let mut t = answered_at_once(reply).await;
        let b = t.b.clone();
        let task = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
        let fwd = t.read().await;
        let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
            "error":{"code":-32601,"message":"Method not found",
                     "data":{"supported":["2026-07-28"]}}});
        t.write(format!("{rejection}\n").as_bytes()).await;
        assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
        if settles {
            assert_eq!(
                verdict_of(&t.b),
                Verdict::Modern {
                    supported: vec!["2026-07-28".into()]
                }
            );
            assert_eq!(t.b.state().modern_only(), Some(vec!["2026-07-28".into()]));
        } else {
            assert!(is_explicit_legacy(&t.b));
            assert_eq!(t.b.state().modern_only(), None);
        }
    }
}

#[tokio::test]
async fn a_successful_initialize_resets_a_soft_verdict() {
    let mut t = answered_at_once(error_reply(-32602)).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    let ok = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{ok}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::OK);
    assert!(matches!(t.b.state().probe, Probe::NotSent));
}

#[tokio::test]
async fn a_soft_answer_leaves_the_other_outstanding_ids_valid() {
    let (mut t, first, second) = reprobing_child().await;
    assert_eq!(outstanding(&t.b).0.len(), 2);
    // The older id answers softly: it is consumed, the re-probe in flight
    // and the verdict are not.
    t.write(&discover_error(&first, -32603)).await;
    barrier(&mut t).await;
    assert!(is_soft_legacy(&t.b));
    assert_eq!(
        outstanding(&t.b),
        (vec![second.as_u64().unwrap()], second.as_u64())
    );
    // The first id is spent; the other still upgrades.
    t.write(&discover_result(&first, &["2026-07-28"])).await;
    barrier(&mut t).await;
    assert!(is_soft_legacy(&t.b));
    t.write(&discover_result(&second, &["2026-07-28"])).await;
    until_modern(&t.b).await;
}

// Backoff between probes of a soft verdict, driven by injected time.

fn soft_answers(b: &Bridge) -> u32 {
    match &b.state().probe {
        Probe::Done { soft_answers, .. } => *soft_answers,
        _ => panic!("no verdict yet"),
    }
}

/// A soft verdict as the first soft answer leaves it, `since` at `at`.
fn soft_state(b: &Bridge, answers: u32, at: Instant) {
    b.state().probe = Probe::Done {
        verdict: Verdict::Legacy,
        soft: true,
        soft_answers: answers,
        late: Vec::new(),
        since: at,
        reprobe: None,
    };
}

/// What a child answers every probe with that says "no such method" the
/// Python SDK way.
fn soft_reply(id: u64) -> Value {
    json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"x"}})
}

/// Starts a probe if one is due at `now`, and has the child answer it
/// softly at once, which restarts the interval at `now`.
fn probe_and_answer_softly(b: &Bridge, base: Duration, at_once: bool, now: Instant) -> bool {
    let mut st = b.state();
    let Some(id) = st.start_reprobe(base, at_once, now) else {
        return false;
    };
    assert!(take_probe_answer(&mut st, id, &soft_reply(id)).is_some());
    match &mut st.probe {
        Probe::Done { since, .. } => *since = now,
        _ => panic!("the verdict went"),
    }
    true
}

#[test]
fn the_wait_doubles_with_each_soft_answer_up_to_the_cap() {
    let base = Duration::from_secs(15);
    let waits: Vec<u64> = (0..9).map(|n| reprobe_wait(base, n).as_secs()).collect();
    assert_eq!(waits, [15, 15, 30, 60, 120, 240, 480, 600, 600]);
    assert_eq!(reprobe_wait(base, u32::MAX), MAX_REPROBE_WAIT);
    // A base above the cap stays as it is.
    let long = Duration::from_secs(1200);
    assert_eq!(reprobe_wait(long, 5), long);
}

#[tokio::test]
async fn a_child_answering_every_probe_softly_is_probed_ever_less_often() {
    let t = Scripted::new(patient());
    let base = Duration::from_secs(15);
    let t0 = Instant::now();
    soft_state(&t.b, 1, t0);
    let mut probes = Vec::new();
    // Steady modern traffic: a request every 5 s for three hours.
    for k in 1..=2160u64 {
        let now = t0 + Duration::from_secs(5 * k);
        if probe_and_answer_softly(&t.b, base, false, now) {
            probes.push(5 * k);
        }
    }
    assert_eq!(probes[..7], [15, 45, 105, 225, 465, 945, 1545]);
    assert!(
        probes.windows(2).skip(5).all(|w| w[1] - w[0] == 600),
        "{probes:?}"
    );
    // 6 probes while the wait doubles, then one per 600 s up to 10 800 s.
    assert_eq!(probes.len(), 22, "{probes:?}");
}

#[tokio::test]
async fn repeated_rejected_initializes_cannot_defeat_the_backoff() {
    let t = Scripted::new(patient());
    let base = Duration::from_secs(15);
    let t0 = Instant::now();
    soft_state(&t.b, 1, t0);
    let mut probes = Vec::new();
    for k in 1..=1000u64 {
        if probe_and_answer_softly(&t.b, base, true, t0 + Duration::from_secs(k)) {
            probes.push(k);
        }
    }
    assert_eq!(probes, [15, 45, 105, 225, 465, 945]);
}

#[tokio::test]
async fn a_rejected_initialize_asks_a_silent_verdict_at_once_but_only_one_probe_at_a_time() {
    let t = Scripted::new(patient());
    let base = Duration::from_secs(15);
    let t0 = Instant::now();
    soft_state(&t.b, 0, t0);
    let mut st = t.b.state();
    assert!(st.start_reprobe(base, true, t0).is_some());
    assert!(
        st.start_reprobe(base, true, t0 + Duration::from_secs(1))
            .is_none()
    );
}

#[tokio::test]
async fn a_timeout_ends_a_run_of_soft_answers() {
    let t = Scripted::new(patient());
    let base = Duration::from_secs(15);
    let t0 = Instant::now();
    soft_state(&t.b, 5, t0);
    let id =
        t.b.state()
            .start_reprobe(base, false, t0 + Duration::from_secs(480));
    let id = id.expect("due after 8 minutes");
    assert_eq!(
        reprobe_wait(base, soft_answers(&t.b)),
        Duration::from_secs(240)
    );
    t.b.probe_timed_out(id, true);
    assert_eq!(soft_answers(&t.b), 0);
    assert_eq!(reprobe_wait(base, soft_answers(&t.b)), base);
    // One that never left the bridge is no evidence either way.
    soft_state(&t.b, 3, t0);
    let id =
        t.b.state()
            .start_reprobe(base, false, t0 + Duration::from_secs(60))
            .unwrap();
    t.b.probe_timed_out(id, false);
    assert_eq!(soft_answers(&t.b), 3);
}

#[tokio::test]
async fn the_first_probe_timing_out_starts_the_run_at_zero() {
    let (t, _first) = after_a_silent_probe(reprobing()).await;
    assert_eq!(soft_answers(&t.b), 0);
}

#[tokio::test]
async fn soft_answers_count_through_the_bridge_and_reset_after_an_upgrade_and_an_initialize() {
    let mut t = answered_at_once(error_reply(-32602)).await;
    assert_eq!(soft_answers(&t.b), 1);
    interval_passed(&t.b);
    refused_at_once(&t.b, 2).await;
    let second = t.read().await;
    t.write(&discover_error(&second["id"], -32602)).await;
    barrier(&mut t).await;
    assert_eq!(soft_answers(&t.b), 2);
    interval_passed(&t.b);
    refused_at_once(&t.b, 3).await;
    let third = t.read().await;
    t.write(&discover_result(&third["id"], &["2026-07-28"]))
        .await;
    until_modern(&t.b).await;

    // A successful `initialize` forgets all of it; a later soft verdict
    // starts from the base again.
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post_json(&init_msg(4, "a"), None)).await });
    let fwd = t.read().await;
    let ok = json!({"jsonrpc":"2.0","id":fwd["id"],"result":{"protocolVersion":"2025-06-18",
        "capabilities":{},"serverInfo":{"name":"s","version":"1"}}});
    t.write(format!("{ok}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::OK);
    assert!(matches!(t.b.state().probe, Probe::NotSent));
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(5, "x"), None)).await });
    let probe = t.read().await;
    t.write(&discover_error(&probe["id"], -32603)).await;
    // Refused as a legacy child that has negotiated a version now.
    let w = wire(task.await.unwrap()).await;
    assert_eq!(w.status, StatusCode::BAD_REQUEST);
    assert_eq!(w.body["id"], 5);
    assert_eq!(w.body["error"]["code"], -32600);
    assert_eq!(soft_answers(&t.b), 1);
}

#[tokio::test]
async fn a_late_soft_answer_to_an_older_id_counts_like_any_other() {
    let (mut t, first, second) = reprobing_child().await;
    t.write(&discover_error(&first, -32603)).await;
    barrier(&mut t).await;
    assert_eq!(soft_answers(&t.b), 1);
    t.write(&discover_error(&second, -32603)).await;
    barrier(&mut t).await;
    assert_eq!(soft_answers(&t.b), 2);
}

#[tokio::test]
async fn a_soft_verdict_with_a_bare_initialize_rejection_does_not_become_modern_only() {
    let mut t = answered_at_once(error_reply(-32602)).await;
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(2, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    assert_eq!(t.b.state().modern_only(), None);
    assert!(is_soft_legacy(&t.b));
    // It answered softly just now, so the rejection does not ask at once.
    assert!(nothing_for(&mut t, Duration::from_millis(80)).await);
}

#[tokio::test]
async fn the_first_probes_own_timer_after_a_soft_answer_changes_nothing() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&modern_call(1, "x"), None)).await });
    let probe = t.read().await;
    t.write(&discover_error(&probe["id"], -32602)).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
    let snapshot = |b: &Bridge| match &b.state().probe {
        Probe::Done {
            soft,
            soft_answers,
            since,
            late,
            reprobe,
            ..
        } => (*soft, *soft_answers, *since, late.clone(), *reprobe),
        _ => panic!("no verdict yet"),
    };
    let before = snapshot(&t.b);
    let id = probe["id"].as_u64().unwrap();
    t.b.probe_timed_out(id, true);
    t.b.probe_timed_out(id, false);
    assert_eq!(snapshot(&t.b), before);
}

#[tokio::test]
async fn error_codes_that_come_back_as_floats_are_read_as_integers() {
    // -32601.0 to the probe: explicit legacy.
    let t = answered_at_once(json!({"error":{"code":-32601.0,"message":"x"}})).await;
    assert!(is_explicit_legacy(&t.b));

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

#[tokio::test]
async fn a_float_code_in_an_initialize_rejection_still_looks_modern() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move { b.handle(post(&init_msg(1, "a"), None)).await });
    let fwd = t.read().await;
    let rejection = json!({"jsonrpc":"2.0","id":fwd["id"],
        "error":{"code":-32601.0,"message":"Method not found"}});
    t.write(format!("{rejection}\n").as_bytes()).await;
    assert_eq!(t.read().await["method"], "server/discover");
    assert_eq!(task.await.unwrap().status(), StatusCode::BAD_REQUEST);
}

// A child that echoes a bridge id through a double.

#[tokio::test]
async fn a_response_whose_id_comes_back_as_a_float_completes_the_request() {
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let call = modern_call(5, "x");
    let task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
    let mut t = Scripted::new(patient());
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

// Bridges that serve one era (`Role`): what the child sees first, and what
// the other era's traffic gets.

fn role_fake_with(
    cfg: FakeConfig,
    role: Role,
    bridge: BridgeConfig,
) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    let (rd, wr, task) = FakeServer::pipe(cfg);
    (Bridge::with_role(rd, wr, bridge, recorder().0, role), task)
}

fn role_fake(era: FakeEra, role: Role) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    let cfg = FakeConfig {
        era,
        ..FakeConfig::default()
    };
    role_fake_with(cfg, role, patient())
}

fn no_session_header(resp: &Response<Body>) {
    assert!(!resp.headers().contains_key(SESSION_HEADER));
}

/// What a `Role::Modern` bridge answers 2025 traffic once the child is
/// known to speak 2026-07-28.
fn refused_by_modern_role(id: impl Into<Value>) -> Value {
    json!({"jsonrpc":"2.0","id":id.into(),"error":{"code":-32600,
        "message":"This endpoint takes only MCP protocol version 2026-07-28; it has no initialize handshake.",
        "data":{"supported":["2026-07-28"]}}})
}

/// The same, once the probe found that the child speaks no 2026 version.
fn refused_by_modern_role_without_a_2026_server(id: impl Into<Value>) -> Value {
    err(
        id,
        -32600,
        "This endpoint takes only MCP protocol version 2026-07-28, which its server does not speak.",
    )
}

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

async fn text_body(resp: Response<Body>) -> String {
    let b = resp.into_body().collect().await.unwrap().to_bytes();
    String::from_utf8(b.to_vec()).unwrap()
}

async fn legacy_role_on_a_2025_capable_child(era: FakeEra) {
    let (b, _task) = role_fake(era, Role::Legacy);
    let w = post_wire(&b, &stateless(rpc(1, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let sid = init(&b, "legacy-client").await;
    let w = post_wire(&b, &stateless(rpc(2, "tools/list", json!({})))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_after_2025_handshake(2),
    );
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(s["discover"], 0);
    assert!(matches!(b.state().probe, Probe::NotSent));
}

#[tokio::test]
async fn a_legacy_role_bridge_on_a_ts_style_child_sees_the_initialize_first_and_never_probes() {
    legacy_role_on_a_2025_capable_child(FakeEra::DualTs).await;
}

#[tokio::test]
async fn a_legacy_role_bridge_on_a_py_style_child_sees_the_initialize_first_and_never_probes() {
    legacy_role_on_a_2025_capable_child(FakeEra::DualPy).await;
}

#[tokio::test]
async fn a_legacy_role_bridge_on_a_2025_only_child_sees_the_initialize_first_and_never_probes() {
    legacy_role_on_a_2025_capable_child(FakeEra::Legacy).await;
}

#[tokio::test]
async fn a_legacy_role_bridge_on_a_2026_only_child_gets_the_childs_own_rejection_and_never_probes()
{
    let (b, _task) = role_fake(FakeEra::Modern, Role::Legacy);
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    no_session_header(&resp);
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        init_refused(1),
    );
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    no_session_header(&resp);
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_modern_only(2),
    );
    let w = post_wire(&b, &stateless(rpc(3, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(3));
    assert!(matches!(b.state().probe, Probe::NotSent));
}

#[tokio::test]
async fn a_legacy_role_bridge_never_probes() {
    let mut t = Scripted::in_role(patient(), Role::Legacy);
    let w = post_wire(&t.b, &stateless(rpc(1, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    let note = json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed",
        "params":{"_meta":envelope()}});
    let w = post_wire(&t.b, &note).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_legacy(Value::Null),
    );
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
    // A shared bridge would write a discover now.
    assert!(nothing_more(&mut t).await, "no server/discover was written");
    let w = post_wire(&t.b, &stateless(rpc(3, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(3));
    assert!(nothing_more(&mut t).await, "no server/discover was written");
    assert!(matches!(t.b.state().probe, Probe::NotSent));
}

#[tokio::test]
async fn a_legacy_role_bridge_refuses_a_2026_notification() {
    let (b, _task) = role_fake(FakeEra::DualTs, Role::Legacy);
    let note = json!({"jsonrpc":"2.0","method":"notifications/roots/list_changed",
        "params":{"_meta":envelope()}});
    let w = post_wire(&b, &note).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_legacy(Value::Null),
    );
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
}

#[tokio::test]
async fn a_legacy_role_bridge_refuses_an_initialize_with_the_2026_envelope_and_notes_it_once_per_client()
 {
    // A TS-style child would lock to 2026 on it.
    let (rd, wr, _task) = FakeServer::pipe(locking(FakeEra::DualTs));
    let (sink, events) = recorder();
    let b = Bridge::with_role(rd, wr, patient(), sink, Role::Legacy);

    let w = post_wire(&b, &enveloped_init(11, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(11),
    );
    assert_eq!(notes(&events).len(), 1);
    assert!(notes(&events)[0].contains("\"cursor\""));
    let w = post_wire(&b, &enveloped_init(12, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_enveloped_initialize(12),
    );
    assert_eq!(notes(&events).len(), 1);

    post_wire(&b, &enveloped_init(13, Some("other"))).await;
    assert_eq!(notes(&events).len(), 2);
    post_wire(&b, &enveloped_init(14, None)).await;
    assert_eq!(notes(&events).len(), 3);
    post_wire(&b, &enveloped_init(15, None)).await;
    assert_eq!(notes(&events).len(), 3);

    // A plain `initialize` is served, and the child saw nothing before it.
    let sid = init(&b, "legacy-client").await;
    let s = stats(&b, &sid).await;
    assert_eq!(
        order(&s),
        ["initialize", "notifications/initialized", "tools/call"]
    );
    assert_eq!(s["initialize"], 1);
    assert_eq!(notes(&events).len(), 3);
}

#[tokio::test]
async fn a_legacy_role_bridge_stops_noting_new_clients_at_the_cap() {
    let mut t = Scripted::in_role(patient(), Role::Legacy);
    for n in 0..ENVELOPED_INIT_NOTED_CAP + 4 {
        let w = post_wire(&t.b, &enveloped_init(1, Some(&format!("client-{n}")))).await;
        expect(
            &w,
            StatusCode::BAD_REQUEST,
            JSON_TYPE,
            refused_enveloped_initialize(1),
        );
    }
    assert_eq!(notes(&t.events).len(), ENVELOPED_INIT_NOTED_CAP);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

/// A 2026 role bridge on a child that serves 2026: 2025 traffic of every
/// kind is refused without reaching it, and its first line is the bridge's
/// own probe.
async fn modern_role_on_a_2026_capable_child(era: FakeEra) {
    let (b, _task) = role_fake(era, Role::Modern);
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    no_session_header(&resp);
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(1),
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
        refused_by_modern_role(2),
    );
    for method in [Method::GET, Method::DELETE] {
        let r = b.handle(req(method, None, Some("made-up"), BOTH)).await;
        assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(r.headers()[header::ALLOW], "POST");
        assert_eq!(
            text_body(r).await,
            "This endpoint takes only MCP 2026-07-28 or later: no sessions, no GET stream.\n"
        );
    }
    // An `initialize` with the 2026 envelope is still a handshake.
    let w = post_wire(&b, &stateless(init_msg(3, "legacy-client"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(3),
    );
    assert!(matches!(b.state().probe, Probe::NotSent));

    let r = modern_list(&b, 4).await;
    assert_eq!(r["result"]["resultType"], "complete");
    let s = modern_stats(&b).await;
    assert_eq!(order(&s), [PROBE, "tools/list", "tools/call"]);
    assert_eq!(s["initialize"], 0);
}

#[tokio::test]
async fn a_modern_role_bridge_on_a_ts_style_child_refuses_2025_traffic_and_probes_first() {
    modern_role_on_a_2026_capable_child(FakeEra::DualTs).await;
}

#[tokio::test]
async fn a_modern_role_bridge_on_a_py_style_child_refuses_2025_traffic_and_probes_first() {
    modern_role_on_a_2026_capable_child(FakeEra::DualPy).await;
}

#[tokio::test]
async fn a_modern_role_bridge_on_a_2026_only_child_refuses_2025_traffic_and_probes_first() {
    modern_role_on_a_2026_capable_child(FakeEra::Modern).await;
}

#[tokio::test]
async fn a_modern_role_bridge_on_a_2025_only_child_gets_the_probes_refusal_and_refuses_the_2026_client()
 {
    let (b, _task) = role_fake(FakeEra::Legacy, Role::Modern);
    let w = post_wire(&b, &stateless(rpc(1, "tools/list", json!({})))).await;
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, refused_legacy(1));
    assert!(matches!(
        b.state().probe,
        Probe::Done {
            verdict: Verdict::Legacy,
            soft: false,
            ..
        }
    ));
    // The 2025 client is told the server does not speak 2026, with no
    // version to try.
    let w = post_wire(&b, &init_msg(2, "a")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role_without_a_2026_server(2),
    );
    let w = wire(
        b.handle(post(&rpc(3, "tools/list", json!({})), Some("made-up")))
            .await,
    )
    .await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role_without_a_2026_server(3),
    );
    let r = b
        .handle(req(Method::GET, None, Some("made-up"), BOTH))
        .await;
    assert_eq!(r.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        text_body(r).await,
        "This endpoint takes only MCP 2026-07-28 or later: no sessions, no GET stream.\n"
    );
}

#[tokio::test]
async fn a_modern_role_bridge_does_not_forward_an_initialize() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let resp = t.b.handle(post(&init_msg(1, "a"), None)).await;
    expect(
        &wire(resp).await,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    let b = t.b.clone();
    let call = stateless(tool(2, "echo", json!({"text":"x"})));
    let _task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    assert_eq!(t.read().await["method"], "server/discover");
}

#[tokio::test]
async fn a_modern_role_bridge_refuses_an_initialize_with_the_2026_envelope_without_forwarding_it() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let w = post_wire(&t.b, &enveloped_init(1, Some("cursor"))).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(1),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
    assert!(notes(&t.events).is_empty());
}

#[tokio::test]
async fn a_modern_role_bridge_refuses_a_notification_without_the_envelope() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let note = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let w = post_wire(&t.b, &note).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(Value::Null),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn a_modern_role_bridge_names_only_the_2026_versions_it_was_told() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let b = t.b.clone();
    let call = stateless(tool(1, "echo", json!({"text":"x"})));
    let _task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2025-06-18", "2026-07-28"]).await;
    t.read().await;
    let w = post_wire(&t.b, &init_msg(2, "a")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_by_modern_role(2),
    );
}

#[tokio::test]
async fn a_modern_role_bridge_names_several_2026_versions_in_the_plural() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let b = t.b.clone();
    let call = stateless(tool(1, "echo", json!({"text":"x"})));
    let _task = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28", "2027-01-01"]).await;
    t.read().await;
    let w = post_wire(&t.b, &init_msg(2, "a")).await;
    let want = json!({"jsonrpc":"2.0","id":2,"error":{"code":-32600,
        "message":"This endpoint takes only MCP protocol versions 2026-07-28, 2027-01-01; it has no initialize handshake.",
        "data":{"supported":["2026-07-28","2027-01-01"]}}});
    expect(&w, StatusCode::BAD_REQUEST, JSON_TYPE, want);
}

// Cancellations the bridge writes itself.

#[tokio::test]
async fn a_modern_role_bridge_cancels_with_the_envelope() {
    let mut t = Scripted::in_role(holds(), Role::Modern);
    let b = t.b.clone();
    let call = stateless(tool(7, "slow", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
async fn a_modern_role_bridge_does_not_cancel_a_forwarded_discover() {
    let mut t = Scripted::in_role(holds(), Role::Modern);
    let b = t.b.clone();
    let discover = stateless(rpc(7, "server/discover", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&discover, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "server/discover");
    drop(held.await.unwrap());
    assert_eq!(t.b.pending_len(), 0);
    assert!(nothing_more(&mut t).await, "no cancellation was written");
}

#[tokio::test]
async fn a_shared_bridge_cancels_a_2026_request_with_the_envelope() {
    let mut t = Scripted::new(holds());
    let b = t.b.clone();
    let call = stateless(tool(7, "slow", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&call, None)).await });
    t.answer_probe(&["2026-07-28"]).await;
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
async fn a_shared_bridge_does_not_cancel_a_forwarded_discover() {
    let mut t = Scripted::new(holds());
    t.b.assume(Verdict::Modern {
        supported: vec![MODERN.into()],
    });
    let b = t.b.clone();
    let discover = stateless(rpc(8, "server/discover", json!({})));
    let held = tokio::spawn(async move { b.handle(post(&discover, None)).await });
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "server/discover");
    drop(held.await.unwrap());
    assert_eq!(t.b.pending_len(), 0);
    assert!(nothing_more(&mut t).await, "no cancellation was written");
}

#[tokio::test]
async fn a_shared_bridge_cancels_a_dropped_listen_with_the_envelope() {
    let mut t = Scripted::new(patient());
    let (r, fwd) = scripted_listen(&mut t, "L", json!({"toolsListChanged": true})).await;
    drop(r);
    let cancel = t.read().await;
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert_eq!(cancel["params"]["_meta"], envelope());
}

#[tokio::test]
async fn a_shared_bridge_cancels_a_2025_request_only_when_the_client_does_and_without_the_envelope()
{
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

#[tokio::test(start_paused = true)]
async fn a_ts_style_child_is_not_locked_2025_by_a_discover_dropped_through_a_shared_bridge() {
    let (b, _task) = role_fake_with(
        FakeConfig {
            era: FakeEra::DualTs,
            boot: Some(Duration::from_millis(500)),
            ..FakeConfig::default()
        },
        Role::Both,
        holds(),
    );
    b.assume(Verdict::Modern {
        supported: vec![MODERN.into()],
    });
    let resp = b
        .handle(post(&stateless(rpc(7, "server/discover", json!({}))), None))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let r = modern_list(&b, 8).await;
    assert_eq!(r["result"]["resultType"], "complete");
    let s = modern_stats(&b).await;
    assert_eq!(order(&s), ["server/discover", "tools/list", "tools/call"]);
    assert_eq!(s["cancelled"], json!([]));
}

// A 2026 notification waits for the verdict like a 2026 request does.

fn modern_note(method: &str) -> Value {
    json!({"jsonrpc":"2.0","method":method,"params":{"_meta":{META_VERSION:"2026-07-28"}}})
}

#[tokio::test]
async fn a_shared_bridge_sends_the_probe_before_a_2026_notification() {
    let (b, _task) = era_fake(FakeEra::DualTs);
    let r = b
        .handle(post(&modern_note("notifications/roots/list_changed"), None))
        .await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    let s = modern_stats(&b).await;
    assert_eq!(
        order(&s),
        [PROBE, "notifications/roots/list_changed", "tools/call"]
    );
}

#[tokio::test]
async fn a_2026_notification_waits_for_the_probe_and_takes_no_slot() {
    let mut t = Scripted::new(BridgeConfig {
        max_in_flight: 1,
        ..patient()
    });
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    let probe = t.read().await;
    assert_eq!(probe["method"], "server/discover");
    assert_eq!(t.b.pending_len(), 0);
    let reply = json!({"jsonrpc":"2.0","id":probe["id"],
        "result":{"supportedVersions":["2026-07-28"]}});
    t.write(format!("{reply}\n").as_bytes()).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(t.read().await["method"], "notifications/roots/list_changed");
}

#[tokio::test]
async fn a_2026_notification_after_a_legacy_verdict_is_refused_and_not_written() {
    let mut t = Scripted::new(patient());
    t.b.assume(Verdict::Legacy);
    let w = post_wire(&t.b, &modern_note("notifications/roots/list_changed")).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_legacy(Value::Null),
    );
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn a_2026_notification_is_refused_when_the_probe_times_out() {
    let mut t = Scripted::new(quick());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    assert_eq!(t.read().await["method"], "server/discover");
    let w = wire(task.await.unwrap()).await;
    expect(
        &w,
        StatusCode::BAD_REQUEST,
        JSON_TYPE,
        refused_legacy(Value::Null),
    );
    assert!(
        nothing_more(&mut t).await,
        "the notification was not written"
    );
}

#[tokio::test]
async fn a_2026_notification_after_a_modern_verdict_is_forwarded_without_header_checks() {
    let mut t = Scripted::new(BridgeConfig {
        max_in_flight: 1,
        ..patient()
    });
    t.b.assume(Verdict::Modern {
        supported: vec![MODERN.into()],
    });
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
    let mut t = Scripted::new(patient());
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    assert_eq!(t.read().await["method"], "server/discover");
    t.b.close();
    assert_eq!(
        task.await.unwrap().status(),
        StatusCode::SERVICE_UNAVAILABLE
    );
}

#[tokio::test]
async fn a_modern_role_bridge_sends_the_probe_before_a_2026_notification() {
    let mut t = Scripted::in_role(patient(), Role::Modern);
    let b = t.b.clone();
    let task = tokio::spawn(async move {
        b.handle(post(&modern_note("notifications/roots/list_changed"), None))
            .await
    });
    t.answer_probe(&["2026-07-28"]).await;
    assert_eq!(task.await.unwrap().status(), StatusCode::ACCEPTED);
    assert_eq!(t.read().await["method"], "notifications/roots/list_changed");
}

#[tokio::test]
async fn a_2026_cancellation_from_a_client_is_accepted_and_not_forwarded() {
    let mut t = Scripted::new(patient());
    t.b.assume(Verdict::Modern {
        supported: vec![MODERN.into()],
    });
    let r = t.b.handle(post(&enveloped(cancel_note(1)), None)).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert!(nothing_more(&mut t).await, "nothing reached the child");
}

#[tokio::test]
async fn an_enveloped_initialized_never_takes_the_2025_clients_turn() {
    let (mut t, sid) = scripted_session(patient()).await;
    t.b.assume(Verdict::Modern {
        supported: vec![MODERN.into(), "2025-06-18".into()],
    });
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
    let real = json!({"jsonrpc":"2.0","method":"notifications/initialized"});
    let r = t.b.handle(post(&real, Some(&sid))).await;
    assert_eq!(r.status(), StatusCode::ACCEPTED);
    assert_eq!(t.read().await, real);
    assert!(nothing_more(&mut t).await);
}

fn enveloped(mut msg: Value) -> Value {
    msg["params"]["_meta"] = envelope();
    msg
}

fn cancel_note(id: u64) -> Value {
    json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":id}})
}

/// The lines written to a fake of `cfg`, then the next `replies` lines it
/// answers with.
async fn raw(cfg: FakeConfig, lines: &[Value], replies: usize) -> Vec<Value> {
    let (rd, mut wr, _task) = FakeServer::pipe(cfg);
    let mut out = tokio::io::BufReader::new(rd).lines();
    for l in lines {
        wr.write_all(format!("{l}\n").as_bytes()).await.unwrap();
    }
    wr.flush().await.unwrap();
    let mut got = Vec::new();
    for _ in 0..replies {
        let l = tokio::time::timeout(Duration::from_secs(5), out.next_line())
            .await
            .expect("a line within 5 s")
            .unwrap()
            .unwrap();
        got.push(serde_json::from_str(&l).unwrap());
    }
    got
}

fn locking(era: FakeEra) -> FakeConfig {
    FakeConfig {
        era,
        ..FakeConfig::default()
    }
}

fn list_2026(id: u64) -> Value {
    stateless(rpc(id, "tools/list", json!({})))
}

#[tokio::test(start_paused = true)]
async fn a_ts_style_child_is_not_locked_2025_by_a_dropped_discover() {
    let (b, _task) = role_fake_with(
        FakeConfig {
            era: FakeEra::DualTs,
            boot: Some(Duration::from_millis(500)),
            ..FakeConfig::default()
        },
        Role::Modern,
        holds(),
    );
    b.assume(Verdict::Modern {
        supported: vec![MODERN.into()],
    });
    let resp = b
        .handle(post(&stateless(rpc(7, "server/discover", json!({}))), None))
        .await;
    assert_eq!(resp.status(), StatusCode::OK);
    drop(resp);
    tokio::time::sleep(Duration::from_secs(1)).await;
    let r = modern_list(&b, 8).await;
    assert_eq!(r["result"]["resultType"], "complete");
    let s = modern_stats(&b).await;
    assert_eq!(order(&s), ["server/discover", "tools/list", "tools/call"]);
    assert_eq!(s["cancelled"], json!([]));
}

fn discover_2026(id: u64) -> Value {
    stateless(rpc(id, "server/discover", json!({})))
}

/// The reply with id `id` among `replies`.
fn reply_to(replies: &[Value], id: u64) -> &Value {
    replies
        .iter()
        .find(|r| r["id"] == id)
        .unwrap_or_else(|| panic!("no reply to {id} in {replies:?}"))
}

#[tokio::test]
async fn a_ts_style_fake_in_its_probe_phase_is_locked_2025_by_a_claimless_cancellation() {
    let got = raw(
        locking(FakeEra::DualTs),
        &[discover_2026(1), cancel_note(7), list_2026(8)],
        2,
    )
    .await;
    assert_eq!(reply_to(&got, 1)["result"]["resultType"], "complete");
    assert_eq!(reply_to(&got, 8)["error"]["code"], -32602);
}

#[tokio::test]
async fn a_ts_style_fake_in_its_probe_phase_is_not_locked_by_an_enveloped_cancellation() {
    let got = raw(
        locking(FakeEra::DualTs),
        &[discover_2026(1), enveloped(cancel_note(7)), list_2026(8)],
        2,
    )
    .await;
    assert_eq!(reply_to(&got, 1)["result"]["resultType"], "complete");
    assert_eq!(reply_to(&got, 8)["result"]["resultType"], "complete");
}

#[tokio::test(start_paused = true)]
async fn a_cancelled_request_in_a_fakes_boot_backlog_is_read_in_order_and_locks() {
    let cfg = FakeConfig {
        era: FakeEra::DualTs,
        boot: Some(Duration::from_millis(500)),
        ..FakeConfig::default()
    };
    // An enveloped call locks 2026 before its cancellation arrives, though
    // the call itself is then dropped; a claim-less `initialize` is refused.
    let call = stateless(tool(7, "slow", json!({})));
    let got = raw(
        cfg,
        &[
            call,
            enveloped(cancel_note(7)),
            init_msg(8, "a"),
            stateless(tool(9, "stats", json!({}))),
        ],
        2,
    )
    .await;
    assert_eq!(reply_to(&got, 8)["error"]["code"], -32022);
    let seen = &reply_to(&got, 9)["result"]["structuredContent"];
    assert_eq!(
        order(seen),
        [
            "tools/call",
            "notifications/cancelled as mcpwarp-stdio-bridge",
            "initialize",
            "tools/call"
        ]
    );
}

// The lock rules of the locking fakes.

#[tokio::test]
async fn a_ts_style_fake_is_locked_2025_by_a_claimless_notification_and_2026_by_an_enveloped_one_before_a_discover()
 {
    let cfg = locking(FakeEra::DualTs);
    let got = raw(cfg.clone(), &[cancel_note(5), list_2026(1)], 1).await;
    assert_eq!(got[0]["error"]["code"], -32602);
    // Locked to 2026, so a handshake is refused.
    let got = raw(
        cfg.clone(),
        &[enveloped(cancel_note(5)), init_msg(1, "a")],
        1,
    )
    .await;
    assert_eq!(got[0]["error"]["code"], -32022);
    // Once locked, a notification changes nothing.
    let got = raw(cfg, &[list_2026(1), cancel_note(5), list_2026(2)], 2).await;
    assert_eq!(got[1]["result"]["resultType"], "complete");
}

#[tokio::test]
async fn an_enveloped_notification_claims_nothing_from_a_ts_style_fake_in_its_probe_phase() {
    let got = raw(
        locking(FakeEra::DualTs),
        &[
            discover_2026(1),
            enveloped(cancel_note(5)),
            init_msg(2, "a"),
        ],
        2,
    )
    .await;
    assert_eq!(reply_to(&got, 2)["result"]["protocolVersion"], "2025-06-18");
}

#[tokio::test]
async fn a_py_style_fake_is_not_locked_by_notifications() {
    let cfg = locking(FakeEra::DualPy);
    let discover = stateless(rpc(1, "server/discover", json!({})));
    let got = raw(cfg.clone(), &[cancel_note(5), discover], 1).await;
    assert_eq!(got[0]["result"]["resultType"], "complete");
    let got = raw(cfg, &[cancel_note(5), init_msg(1, "a")], 1).await;
    assert_eq!(got[0]["result"]["protocolVersion"], "2025-06-18");
}

#[tokio::test]
async fn an_initialize_with_the_2026_envelope_locks_ts_to_2026_and_py_to_2025() {
    let init = stateless(init_msg(1, "a"));
    let got = raw(locking(FakeEra::DualTs), &[init.clone(), list_2026(2)], 2).await;
    assert_eq!(got[0]["error"]["code"], -32601);
    assert_eq!(got[0]["error"]["message"], "Method not found");
    assert_eq!(got[1]["result"]["resultType"], "complete");

    let got = raw(locking(FakeEra::DualPy), &[init, list_2026(2)], 2).await;
    assert_eq!(got[0]["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(got[1]["error"]["code"], -32600);
}
