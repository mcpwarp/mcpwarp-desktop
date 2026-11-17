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

// Protocol-version matrix: 2025 (`initialize`, sessions) and 2026-07-28
// (stateless, `_meta` on every request) clients against children of each era.
// The bridge translates nothing; these pin what each pairing does.

const META_CAPS: &str = "io.modelcontextprotocol/clientCapabilities";

/// How long to wait for a reply that is expected never to come.
const SILENCE: Duration = Duration::from_millis(300);

fn era_bridge(cfg: FakeConfig) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    let (rd, wr, task) = FakeServer::pipe(cfg);
    (
        Bridge::new(rd, wr, BridgeConfig::default(), recorder().0),
        task,
    )
}

fn era_fake(era: FakeEra) -> (Bridge, tokio::task::JoinHandle<FakeEnd>) {
    era_bridge(FakeConfig {
        era,
        ..FakeConfig::default()
    })
}

/// A request as a 2026-07-28 client sends it.
fn modern(msg: Value) -> Value {
    let mut msg = stateless(msg);
    msg["params"]["_meta"][META_CAPS] = json!({});
    msg
}

/// True if no SSE message arrives within [`SILENCE`].
async fn quiet(body: &mut Body) -> bool {
    let deadline = tokio::time::Instant::now() + SILENCE;
    loop {
        match tokio::time::timeout_at(deadline, body.frame()).await {
            Err(_) => return true,
            Ok(None) => return false,
            Ok(Some(frame)) => {
                let data = frame.unwrap().into_data().unwrap();
                if !data.starts_with(b":") {
                    return false;
                }
            }
        }
    }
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

async fn modern_stats(b: &Bridge) -> Value {
    let r = last(
        b.handle(post(&modern(tool(900, "stats", json!({}))), None))
            .await,
    )
    .await;
    r["result"]["structuredContent"].clone()
}

async fn modern_list(b: &Bridge, id: u64) -> Value {
    last(
        b.handle(post(&modern(rpc(id, "tools/list", json!({}))), None))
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
async fn matrix_2025_client_on_2026_child_fails_at_initialize_inside_a_200() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let resp = b.handle(post(&init_msg(1, "legacy-client"), None)).await;
    // A session id is minted although the child refused the handshake.
    let sid = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    expect(&wire(resp).await, StatusCode::OK, SSE, init_refused(1));

    // The failure isn't cached: the next initialize reaches the child again
    // and mints another session.
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    let sid2 = resp.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    assert_ne!(sid, sid2);
    expect(&wire(resp).await, StatusCode::OK, SSE, init_refused(2));
    // Two initializes and this one: all three reached the child.
    assert_eq!(modern_stats(&b).await["requests"], 3);

    // A client that ignores the error and goes on with its session.
    let r = last(
        b.handle(post(&rpc(3, "tools/list", json!({})), Some(&sid)))
            .await,
    )
    .await;
    assert_eq!(r, err(3, -32602, "Missing _meta protocolVersion"));
}

// Cell 3: 2026 client, 2025-only child.

#[tokio::test]
async fn matrix_2026_client_on_2025_child_gets_plain_errors_in_a_200() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    let r = last(
        b.handle(post(&modern(rpc(1, "server/discover", json!({}))), None))
            .await,
    )
    .await;
    assert_eq!(r, err(1, -32601, "Method not found"));
    // Not initialized, and nobody has: the child refuses era-ambiguous calls.
    assert_eq!(
        modern_list(&b, 2).await,
        err(2, -32602, "Server not initialized")
    );
}

// Cell 4: 2026 client, 2026-only child.

#[tokio::test]
async fn matrix_2026_client_on_2026_child_works() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let r = last(
        b.handle(post(&modern(rpc("d", "server/discover", json!({}))), None))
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
        b.handle(post(&modern(tool(3, "echo", json!({"text":"hi"}))), None))
            .await,
    )
    .await;
    assert_eq!(text(&r), "hi");
}

#[tokio::test]
async fn matrix_2026_client_dropping_its_stream_sends_the_child_a_cancellation_for_the_forwarded_id()
 {
    // Existing tests pin the drop-to-cancel mechanics on the lenient fake;
    // this pins what a 2026 child receives: the request with its `_meta`
    // intact, and a cancellation naming the id the bridge forwarded (not the
    // client's).
    let mut t = Scripted::new(BridgeConfig::default());
    let held =
        t.b.handle(post(&modern(tool(7, "slow", json!({}))), None))
            .await;
    let fwd = t.read().await;
    assert_eq!(fwd["method"], "tools/call");
    assert_ne!(fwd["id"], 7);
    assert_eq!(fwd["params"]["_meta"][META_VERSION], "2026-07-28");
    assert_eq!(fwd["params"]["_meta"][META_CAPS], json!({}));
    drop(held);
    let cancel = t.read().await;
    assert_eq!(cancel["method"], "notifications/cancelled");
    assert_eq!(cancel["params"]["requestId"], fwd["id"]);
    assert!(cancel["params"]["reason"].is_string());
    assert!(cancel.get("id").is_none());
    assert_eq!(t.b.pending_len(), 0);
}

// Cell 5: one child, a 2026 request before and after a 2025 client's handshake.

#[tokio::test]
async fn matrix_shared_2025_child_serves_2026_requests_only_once_a_2025_client_initialized_it() {
    let (b, _task) = era_fake(FakeEra::Legacy);
    assert_eq!(
        modern_list(&b, 1).await,
        err(1, -32602, "Server not initialized")
    );
    init(&b, "legacy-client").await;
    let r = modern_list(&b, 2).await;
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
    // A 2025 child's result, handed to a 2026 client as it is.
    assert!(r["result"].get("resultType").is_none());
}

#[tokio::test]
async fn matrix_shared_2026_child_ignores_a_failed_2025_handshake() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let before = modern_list(&b, 1).await;
    assert_eq!(before["result"]["resultType"], "complete");
    let resp = b.handle(post(&init_msg(2, "legacy-client"), None)).await;
    assert_eq!(last(resp).await["error"]["code"], -32601);
    assert_eq!(modern_list(&b, 3).await["result"], before["result"]);
}

#[tokio::test]
async fn matrix_shared_dual_child_serves_both_eras_in_either_order() {
    let (b, _task) = era_fake(FakeEra::Dual);
    let before = modern_list(&b, 1).await;
    assert_eq!(before["result"]["resultType"], "complete");
    let sid = init(&b, "legacy-client").await;
    let after = modern_list(&b, 2).await;
    assert_eq!(after["result"], before["result"]);
    // And the 2025 session still gets 2025-shaped results.
    let r = last(
        b.handle(post(&rpc(3, "tools/list", json!({})), Some(&sid)))
            .await,
    )
    .await;
    assert!(r["result"].get("resultType").is_none());
    assert_eq!(r["result"]["tools"], before["result"]["tools"]);
    let s = stats(&b, &sid).await;
    assert_eq!(s["initialize"], 1);
}

#[tokio::test]
async fn matrix_shared_dual_child_discovers_without_any_handshake() {
    let (b, _task) = era_fake(FakeEra::Dual);
    let r = last(
        b.handle(post(&modern(rpc(1, "server/discover", json!({}))), None))
            .await,
    )
    .await;
    assert_eq!(r["result"]["resultType"], "complete");
    assert_eq!(r["result"]["supportedVersions"], json!(["2026-07-28"]));
}

// Cell 3b: 2026 client, 2025-only child that never answers before `initialize`.
// The bridge has no request timeout, so the request just stays open.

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
async fn matrix_2026_client_on_a_silent_2025_child_hangs_in_a_200_and_holds_a_slot() {
    let (b, _task) = era_fake(FakeEra::LegacySilent);
    // SSE: headers at once, then nothing.
    let mut sse = b
        .handle(post(&modern(rpc(1, "tools/list", json!({}))), None))
        .await;
    assert_eq!(sse.status(), StatusCode::OK);
    assert_eq!(sse.headers()[header::CONTENT_TYPE], SSE);
    assert!(quiet(sse.body_mut()).await);
    assert_eq!(b.pending_len(), 1);

    // JSON: no response at all.
    let json = tokio::spawn({
        let b = b.clone();
        async move {
            b.handle(post_json(
                &modern(rpc(2, "server/discover", json!({}))),
                None,
            ))
            .await
        }
    });
    tokio::time::sleep(SILENCE).await;
    assert!(!json.is_finished());
    assert_eq!(b.pending_len(), 2);

    // Walking away frees both slots and tells the child.
    drop(sse);
    json.abort();
    for _ in 0..50 {
        if b.pending_len() == 0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(b.pending_len(), 0);
    let sid = init(&b, "legacy-client").await;
    assert_eq!(cancelled_count(&b, &sid, 2).await, 2);
}

#[tokio::test]
async fn matrix_shared_silent_2025_child_answers_2026_requests_only_after_a_2025_handshake() {
    let (b, _task) = era_fake(FakeEra::LegacySilent);
    let mut held = b
        .handle(post(&modern(rpc(1, "tools/list", json!({}))), None))
        .await;
    assert!(quiet(held.body_mut()).await);
    init(&b, "legacy-client").await;
    let r = modern_list(&b, 2).await;
    assert_eq!(r["result"]["tools"].as_array().unwrap().len(), 10);
    // The request sent before the handshake was swallowed for good.
    assert!(quiet(held.body_mut()).await);
    assert_eq!(b.pending_len(), 1);
}

// Concurrent handshakes against a 2026-only child.

#[tokio::test]
async fn concurrent_initializes_against_a_2026_child_all_get_its_error_and_each_a_session() {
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
    let sid = |r: &Response<Body>| r.headers()[SESSION_HEADER].to_str().unwrap().to_owned();
    assert_ne!(sid(&first), sid(&second));
    expect(&wire(first).await, StatusCode::OK, SSE, init_refused(1));
    expect(
        &wire(second).await,
        StatusCode::OK,
        SSE,
        init_refused("two"),
    );

    // Nothing is cached: the next initialize goes to the child again.
    let third = tokio::spawn({
        let b = t.b.clone();
        async move { b.handle(post(&init_msg(3, "c"), None)).await }
    });
    assert_eq!(t.read().await["method"], "initialize");
    third.abort();
}

#[tokio::test]
async fn a_2026_request_with_an_unknown_session_header_is_a_404_though_a_2026_server_ignores_it() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let msg = modern(tool(1, "echo", json!({"text":"hi"})));
    let (sse, json) = both_forms(&b, &msg, Some("nope")).await;
    let body = err(Value::Null, -32001, "Session not found");
    expect(&sse, StatusCode::NOT_FOUND, JSON_TYPE, body.clone());
    expect(&json, StatusCode::NOT_FOUND, JSON_TYPE, body);
    // Without the header the same request is served.
    assert_eq!(text(&last(b.handle(post(&msg, None)).await).await), "hi");
}

// HTTP status of error replies, in both response forms. The child's errors
// always travel in a 200; only the bridge's own errors are 4xx.

#[tokio::test]
async fn http_status_a_2025_childs_error_to_a_2026_discover_is_a_200_not_a_4xx() {
    // Legacy servers answer an unknown pre-initialize request with either
    // -32601 or -32602. A 2026 HTTP server answers -32601 with a 404, so a
    // client that reads the body of this 200 can take the legacy child for a
    // modern one; -32602 doesn't look modern.
    let msg = modern(rpc(1, "server/discover", json!({})));
    for (pre_init_code, code, message) in [
        (None, -32601, "Method not found"),
        (Some(-32601), -32601, "Server not initialized"),
        (Some(-32602), -32602, "Server not initialized"),
    ] {
        let (b, _task) = era_bridge(FakeConfig {
            era: FakeEra::Legacy,
            pre_init_code,
            ..FakeConfig::default()
        });
        let (sse, json) = both_forms(&b, &msg, None).await;
        let body = err(1, code, message);
        expect(&sse, StatusCode::OK, SSE, body.clone());
        expect(&json, StatusCode::OK, JSON_TYPE, body);
    }
}

#[tokio::test]
async fn http_status_a_2026_childs_unsupported_version_is_a_200_not_a_400() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let mut msg = modern(rpc(1, "tools/list", json!({})));
    msg["params"]["_meta"][META_VERSION] = json!("2025-06-18");
    let (sse, json) = both_forms(&b, &msg, None).await;
    let body = json!({"jsonrpc":"2.0","id":1,"error":{"code":-32022,
        "message":"Unsupported protocol version",
        "data":{"supported":["2026-07-28"],"requested":"2025-06-18"}}});
    expect(&sse, StatusCode::OK, SSE, body.clone());
    expect(&json, StatusCode::OK, JSON_TYPE, body);
}

#[tokio::test]
async fn http_status_a_2026_childs_missing_capabilities_error_is_a_200_not_a_400() {
    let (b, _task) = era_fake(FakeEra::Modern);
    let mut msg = modern(rpc(1, "tools/list", json!({})));
    msg["params"]["_meta"]
        .as_object_mut()
        .unwrap()
        .remove(META_CAPS);
    let (sse, json) = both_forms(&b, &msg, None).await;
    let body = err(1, -32602, "Missing _meta clientCapabilities");
    expect(&sse, StatusCode::OK, SSE, body.clone());
    expect(&json, StatusCode::OK, JSON_TYPE, body);
}

#[tokio::test]
async fn http_status_a_2026_childs_rejection_of_initialize_is_a_200_with_a_session_id() {
    let (b, _task) = era_fake(FakeEra::Modern);
    for accept in [BOTH, "application/json"] {
        let resp = b
            .handle(req(
                Method::POST,
                Some(&init_msg(1, "legacy-client")),
                None,
                accept,
            ))
            .await;
        assert!(resp.headers().contains_key(SESSION_HEADER));
        let w = wire(resp).await;
        let ctype = if accept == BOTH { SSE } else { JSON_TYPE };
        expect(&w, StatusCode::OK, ctype, init_refused(1));
    }
}

#[tokio::test]
async fn http_status_a_silent_2025_child_leaves_a_200_open_or_a_json_request_hanging() {
    let (b, _task) = era_fake(FakeEra::LegacySilent);
    // SSE: the headers go out at once, and no message ever follows.
    let mut sse = b
        .handle(post(&modern(rpc(1, "server/discover", json!({}))), None))
        .await;
    assert_eq!(sse.status(), StatusCode::OK);
    assert_eq!(sse.headers()[header::CONTENT_TYPE], SSE);
    assert!(quiet(sse.body_mut()).await);
    // JSON: no response at all, so the client sees neither status nor body.
    let json = tokio::spawn({
        let b = b.clone();
        async move {
            b.handle(post_json(&modern(rpc(2, "tools/list", json!({}))), None))
                .await
        }
    });
    tokio::time::sleep(SILENCE).await;
    assert!(!json.is_finished());
    assert_eq!(b.pending_len(), 2);
    json.abort();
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
