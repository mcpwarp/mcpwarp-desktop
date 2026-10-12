use super::*;
use std::time::Duration;

use http_body_util::BodyExt;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt};

use crate::testing::{FakeConfig, FakeEnd, FakeServer};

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

fn req(
    method: Method,
    body: Option<&Value>,
    session: Option<&str>,
    accept: &str,
) -> Request<Bytes> {
    let mut b = Request::builder()
        .method(method)
        .uri("/t/mcp")
        .header("accept", accept)
        .header("content-type", "application/json");
    if let Some(s) = session {
        b = b.header(SESSION_HEADER, s);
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

fn stateless(mut msg: Value) -> Value {
    msg["params"]["_meta"] = json!({META_VERSION: "2026-07-28"});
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
    let (b, _task, _) = fake(BridgeConfig::default());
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
    let (b, _task, _) = fake(BridgeConfig::default());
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
    let (b, _task, _) = fake(BridgeConfig::default());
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
        ..BridgeConfig::default()
    });
    let mut call = stateless(tool(1, "slow", json!({})));
    call["params"]["_meta"]["progressToken"] = json!("t");
    let _held = t.b.handle(post(&call, None)).await;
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
}
