use super::*;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::atomic::AtomicUsize;

use http_body_util::channel::{Channel, Sender};
use http_body_util::{BodyExt, Either};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use ws_mixer::ErrorCode;
use ws_mixer::test_util::{PeerEvent, PeerHandle};

const HOST: &str = "echo-alice.tunnel.mcpwarp.io";
const OTHER: &str = "files-alice.tunnel.mcpwarp.io";

#[derive(Default)]
struct Upstream {
    /// Released by the test to let the SSE handler send its second event.
    sse_gate: std::sync::Mutex<Option<mpsc::Receiver<()>>>,
    /// Requests that reached the server.
    requests: AtomicUsize,
    /// Connections it accepted.
    conns: AtomicUsize,
    /// Connections the server has finished serving.
    closed_conns: AtomicUsize,
    conn_closed: tokio::sync::Notify,
    /// Signalled when a `/stall` request reaches the handler.
    stall_entered: tokio::sync::Notify,
}

impl Upstream {
    fn requests(&self) -> usize {
        self.requests.load(Ordering::SeqCst)
    }

    fn closed_conns(&self) -> usize {
        self.closed_conns.load(Ordering::SeqCst)
    }

    /// Waits until the server has seen a connection end.
    async fn conn_closed(&self) {
        loop {
            let notified = self.conn_closed.notified();
            if self.closed_conns() > 0 {
                return;
            }
            notified.await;
        }
    }
}

type Resp = hyper::Response<Either<Full<Bytes>, Channel<Bytes>>>;

async fn handle(state: Arc<Upstream>, req: hyper::Request<Incoming>) -> Result<Resp, Infallible> {
    state.requests.fetch_add(1, Ordering::SeqCst);
    let path = req.uri().path().to_owned();
    match path.as_str() {
        "/sse" => {
            let gate = state.sse_gate.lock().unwrap().take();
            let (mut tx, body): (Sender<Bytes>, _) = Channel::new(4);
            tokio::spawn(async move {
                let _ = tx
                    .send_data(Bytes::from_static(b"id: 0\ndata: first\n\n"))
                    .await;
                if let Some(mut gate) = gate {
                    gate.recv().await;
                }
                let _ = tx
                    .send_data(Bytes::from_static(b"id: 1\ndata: second\n\n"))
                    .await;
            });
            Ok(hyper::Response::builder()
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .body(Either::Right(body))
                .unwrap())
        }
        // Holds its headers far longer than any test waits.
        "/stall" => {
            state.stall_entered.notify_one();
            tokio::time::sleep(Duration::from_secs(120)).await;
            Ok(hyper::Response::new(Either::Left(Full::new(Bytes::new()))))
        }
        _ => {
            let method = req.method().to_string();
            let uri = req.uri().to_string();
            let headers: serde_json::Map<String, Value> = req
                .headers()
                .iter()
                .map(|(k, v)| (k.to_string(), json!(v.to_str().unwrap_or(""))))
                .collect();
            let body = req.into_body().collect().await.unwrap().to_bytes();
            let out = json!({
                "method": method,
                "uri": uri,
                "headers": headers,
                "body": String::from_utf8_lossy(&body),
            });
            Ok(hyper::Response::builder()
                .header("content-type", "application/json")
                .header("keep-alive", "timeout=5")
                .body(Either::Left(Full::new(Bytes::from(out.to_string()))))
                .unwrap())
        }
    }
}

async fn upstream() -> (SocketAddr, Arc<Upstream>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(Upstream::default());
    let st = state.clone();
    tokio::spawn(async move {
        while let Ok((sock, _)) = listener.accept().await {
            st.conns.fetch_add(1, Ordering::SeqCst);
            let st = st.clone();
            tokio::spawn(async move {
                let s = st.clone();
                let svc = service_fn(move |req| handle(s.clone(), req));
                let _ = hyper::server::conn::http1::Builder::new()
                    .serve_connection(TokioIo::new(sock), svc)
                    .await;
                st.closed_conns.fetch_add(1, Ordering::SeqCst);
                st.conn_closed.notify_waiters();
            });
        }
    });
    (addr, state)
}

fn route(name: &str, target: Option<String>) -> Route {
    Route {
        name: name.into(),
        target: target.map(|t| t.parse().unwrap()),
        off: None,
        down: None,
        taken_over: false,
    }
}

fn relay_with(routes: Vec<(&str, Route)>, cfg: RelayConfig) -> (Relay, LogBook) {
    let table = RouteTable::default();
    for (host, r) in routes {
        table.insert(host.into(), r);
    }
    let logs = LogBook::default();
    (Relay::new(table, logs.clone(), cfg), logs)
}

/// One route, `HOST` → `echo` at `http://<addr><path>`.
fn relay_for(addr: SocketAddr, path: &str) -> (Relay, LogBook) {
    relay_with(
        vec![(HOST, route("echo", Some(format!("http://{addr}{path}"))))],
        RelayConfig::default(),
    )
}

/// Sends `request` on a fresh in-memory stream served by `relay`.
fn start(relay: &Relay, request: &[u8]) -> PeerHandle {
    let (stream, peer) = Stream::new_in_memory(1);
    peer.write(request).unwrap();
    peer.close();
    tokio::spawn(relay.serve(stream));
    peer
}

struct Parsed {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Parsed {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn json(&self) -> Value {
        serde_json::from_slice(&self.body).unwrap()
    }
}

/// Parses a whole HTTP/1.1 response, decoding a chunked body.
fn parse_response(raw: &[u8]) -> Parsed {
    let text = String::from_utf8_lossy(raw);
    let (head, rest) = text.split_once("\r\n\r\n").expect("a complete head");
    let mut lines = head.split("\r\n");
    let status = lines.next().unwrap().split(' ').nth(1).unwrap();
    let headers: Vec<(String, String)> = lines
        .map(|l| {
            let (n, v) = l.split_once(':').unwrap();
            (n.trim().to_ascii_lowercase(), v.trim().to_owned())
        })
        .collect();
    let chunked = headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v == "chunked");
    let body = if chunked {
        let mut out = Vec::new();
        let mut rest = rest;
        loop {
            let (size, after) = rest.split_once("\r\n").expect("chunk size line");
            let size = usize::from_str_radix(size, 16).unwrap();
            if size == 0 {
                break;
            }
            out.extend_from_slice(&after.as_bytes()[..size]);
            rest = &after[size + 2..];
        }
        out
    } else {
        rest.as_bytes().to_vec()
    };
    Parsed {
        status: status.parse().unwrap(),
        headers,
        body,
    }
}

async fn raw_roundtrip(relay: &Relay, request: &[u8]) -> Vec<u8> {
    let mut peer = start(relay, request);
    tokio::time::timeout(Duration::from_secs(10), peer.read_to_end())
        .await
        .expect("response within 10 s")
        .expect("clean close")
}

async fn roundtrip(relay: &Relay, request: &[u8]) -> Parsed {
    parse_response(&raw_roundtrip(relay, request).await)
}

fn post(host: &str, target: &str, body: &str) -> Vec<u8> {
    format!(
        "POST {target} HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nAccept-Encoding: gzip\r\nMcp-Session-Id: s1\r\nConnection: x-private\r\nX-Private: 1\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

#[tokio::test]
async fn dispatches_by_host_to_each_servers_target() {
    let (addr, state) = upstream().await;
    let (relay, logs) = relay_with(
        vec![
            (
                HOST,
                route("echo", Some(format!("http://{addr}/a/mcp?k=v"))),
            ),
            (OTHER, route("files", Some(format!("http://{addr}/b/mcp")))),
        ],
        RelayConfig::default(),
    );

    let resp = roundtrip(&relay, &post(HOST, "/mcp?x=1", r#"{"id":1}"#)).await;
    assert_eq!(resp.status, 200);
    let echo = resp.json();
    assert_eq!(echo["method"], "POST");
    // `/mcp` maps onto the target's whole path; its query comes first.
    assert_eq!(echo["uri"], "/a/mcp?k=v&x=1");
    assert_eq!(echo["body"], r#"{"id":1}"#);
    let headers = &echo["headers"];
    assert_eq!(headers["host"], addr.to_string());
    assert_eq!(headers["x-forwarded-host"], HOST);
    assert_eq!(headers["x-forwarded-proto"], "https");
    assert_eq!(headers["accept-encoding"], "identity");
    assert_eq!(headers["mcp-session-id"], "s1");
    assert!(headers.get("x-private").is_none(), "Connection-listed");
    assert!(resp.header("keep-alive").is_none(), "hop-by-hop");

    let resp = roundtrip(&relay, &post(OTHER, "/mcp", "{}")).await;
    assert_eq!(resp.json()["uri"], "/b/mcp");
    // Host is matched without case, port or trailing dot.
    let resp = roundtrip(
        &relay,
        &post("FILES-alice.tunnel.mcpwarp.io.:443", "/mcp", "{}"),
    )
    .await;
    assert_eq!(resp.json()["uri"], "/b/mcp");
    assert_eq!(state.requests(), 3);

    let lines = logs.lines("echo");
    assert_eq!(lines.len(), 1);
    assert!(
        lines[0].line.starts_with("POST /mcp → 200 ("),
        "{}",
        lines[0].line
    );
    assert_eq!(logs.lines("files").len(), 2);
}

#[tokio::test]
async fn unknown_hosts_and_other_paths_are_404_and_never_reach_a_target() {
    let (addr, state) = upstream().await;
    let (relay, _) = relay_for(addr, "/mcp");
    let raw = raw_roundtrip(&relay, &post("nobody.tunnel.mcpwarp.io", "/mcp", "{}")).await;
    let resp = parse_response(&raw);
    assert_eq!(resp.status, 404);
    assert_eq!(resp.json(), json!({"error": "not_found"}));
    // Host is matched exactly: no prefix, suffix or subdomain lookalikes.
    for host in [
        "xecho-alice.tunnel.mcpwarp.io",
        "echo-alice.tunnel.mcpwarp.io.evil",
        "echo-alice.tunnel.mcpwarp.io.evil.example",
        "a.echo-alice.tunnel.mcpwarp.io",
        "echo-alice.tunnel.mcpwarp",
    ] {
        let resp = roundtrip(&relay, &post(host, "/mcp", "{}")).await;
        assert_eq!(resp.status, 404, "{host}");
    }
    for path in [
        "/",
        "/mcp/",
        "/MCP",
        "/healthz",
        "/.well-known/oauth-protected-resource",
    ] {
        let resp = roundtrip(&relay, &post(HOST, path, "{}")).await;
        assert_eq!(resp.status, 404, "{path}");
    }
    assert_eq!(state.requests(), 0);
}

#[tokio::test]
async fn a_route_turned_off_is_503_service_disabled() {
    let (addr, state) = upstream().await;
    for (off, logged) in [
        (Off::Paused, "POST /mcp → 503 server is paused"),
        (Off::Dashboard, "POST /mcp → 503 disabled on the dashboard"),
    ] {
        let mut r = route("echo", Some(format!("http://{addr}/mcp")));
        r.off = Some(off);
        let (relay, logs) = relay_with(vec![(HOST, r)], RelayConfig::default());
        let resp = roundtrip(&relay, &post(HOST, "/mcp", "{}")).await;
        assert_eq!(resp.status, 503);
        assert_eq!(resp.json(), json!({"error": "service disabled"}));
        assert!(resp.header("retry-after").is_none());
        assert_eq!(logs.lines("echo")[0].line, logged);
    }
    assert_eq!(state.requests(), 0);
}

/// §4.4: the `503` (row 3) beats the body cap's `413` (row 4).
#[tokio::test]
async fn a_route_turned_off_is_503_before_an_oversized_body() {
    let (addr, state) = upstream().await;
    let mut paused = route("echo", Some(format!("http://{addr}/mcp")));
    paused.off = Some(Off::Paused);
    let (relay, logs) = relay_with(
        vec![
            (HOST, paused),
            (OTHER, route("files", Some(format!("http://{addr}/mcp")))),
        ],
        RelayConfig::default(),
    );
    let big = "x".repeat(4 * 1024 * 1024 + 1);
    let resp = roundtrip(&relay, &post(HOST, "/mcp", &big)).await;
    assert_eq!(resp.status, 503);
    assert_eq!(resp.json(), json!({"error": "service disabled"}));
    assert_eq!(
        logs.lines("echo")[0].line,
        "POST /mcp → 503 server is paused"
    );
    // A served host still gets the cap.
    let resp = roundtrip(&relay, &post(OTHER, "/mcp", &big)).await;
    assert_eq!(resp.status, 413);
    assert_eq!(state.requests(), 0);
}

/// §3.3 / §4.4 row 0: a name another connection took is reset on any path,
/// while the connection's other hosts are served.
#[tokio::test]
async fn a_taken_over_host_is_reset_and_the_others_are_served() {
    let (addr, state) = upstream().await;
    let mut taken = route("echo", Some(format!("http://{addr}/mcp")));
    taken.taken_over = true;
    let (relay, logs) = relay_with(
        vec![
            (HOST, taken),
            (OTHER, route("files", Some(format!("http://{addr}/mcp")))),
        ],
        RelayConfig::default(),
    );
    for path in ["/mcp", "/elsewhere"] {
        let mut peer = start(
            &relay,
            &post("Echo-Alice.tunnel.mcpwarp.io:443", path, "{}"),
        );
        let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
            .await
            .unwrap();
        assert!(
            matches!(ev, Some(PeerEvent::Reset { code, .. }) if code == ErrorCode::CANCEL),
            "{path}: {ev:?}"
        );
    }
    assert_eq!(state.requests(), 0);
    assert!(logs.lines("echo").is_empty());
    assert_eq!(
        roundtrip(&relay, &post(OTHER, "/mcp", "{}")).await.status,
        200
    );
}

#[tokio::test]
async fn down_is_503_with_retry_after_and_never_reaches_the_target() {
    let (addr, state) = upstream().await;
    let mut r = route("echo", Some(format!("http://{addr}/mcp")));
    r.down = Some(RouteDown {
        reason: "The server is restarting.".into(),
        retry_after: 7,
    });
    let (relay, logs) = relay_with(vec![(HOST, r)], RelayConfig::default());
    let resp = roundtrip(&relay, &post(HOST, "/mcp", "{}")).await;
    assert_eq!(resp.status, 503);
    assert_eq!(resp.header("retry-after"), Some("7"));
    assert_eq!(
        resp.header("content-type"),
        Some("text/plain; charset=utf-8")
    );
    assert_eq!(resp.body, b"The server is restarting.\n");
    assert_eq!(state.requests(), 0);
    assert_eq!(state.conns.load(Ordering::SeqCst), 0);
    assert_eq!(
        logs.lines("echo")[0].line,
        "POST /mcp → 503 The server is restarting."
    );
}

#[tokio::test]
async fn no_target_is_502() {
    let (relay, _) = relay_with(vec![(HOST, route("echo", None))], RelayConfig::default());
    let resp = roundtrip(&relay, &post(HOST, "/mcp", "{}")).await;
    assert_eq!(resp.status, 502);
    assert_eq!(resp.json(), json!({"error": "local server unreachable"}));
}

#[tokio::test]
async fn an_unreachable_target_is_the_sdks_exact_502() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    let (relay, logs) = relay_with(
        vec![(
            HOST,
            route("echo", Some(format!("http://127.0.0.1:{port}/mcp"))),
        )],
        RelayConfig::default(),
    );
    let raw = raw_roundtrip(&relay, &post(HOST, "/mcp", "{}")).await;
    let body = r#"{"error":"local server unreachable (ECONNREFUSED)"}"#;
    assert_eq!(
        String::from_utf8_lossy(&raw),
        format!(
            "HTTP/1.1 502 Bad Gateway\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
    );
    let line = &logs.lines("echo")[0].line;
    assert!(
        line.starts_with("POST /mcp → 502 local server is unreachable ("),
        "{line}"
    );
}

#[tokio::test]
async fn slow_headers_are_504() {
    let (addr, _state) = upstream().await;
    let (relay, logs) = relay_with(
        vec![(HOST, route("echo", Some(format!("http://{addr}/stall"))))],
        RelayConfig {
            target_timeout: Duration::from_millis(200),
            ..RelayConfig::default()
        },
    );
    let resp = roundtrip(&relay, &post(HOST, "/mcp", "{}")).await;
    assert_eq!(resp.status, 504);
    assert_eq!(resp.json(), json!({"error": "local server timed out"}));
    assert!(
        logs.lines("echo")[0]
            .line
            .contains("→ 504 local server did not answer in time")
    );
}

/// Reads from `peer` until the bytes so far contain `needle`.
async fn read_until(peer: &mut PeerHandle, got: &mut Vec<u8>, needle: &str) {
    tokio::time::timeout(Duration::from_secs(10), async {
        while !String::from_utf8_lossy(got).contains(needle) {
            match peer.recv().await {
                Some(PeerEvent::Data(d)) => got.extend_from_slice(&d),
                other => panic!("stream ended before {needle:?}: {other:?}"),
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{needle:?} never arrived"));
}

/// Starts an SSE request whose upstream goes idle after the first event
/// until the returned gate is released, and waits for that first event.
/// The peer has half-closed after the request, as the tunnel does. The
/// relay is returned too: holding it keeps the target's connection pool
/// alive, so a closed upstream connection means the request was dropped.
async fn idle_sse() -> (PeerHandle, Arc<Upstream>, mpsc::Sender<()>, Vec<u8>, Relay) {
    let (addr, state) = upstream().await;
    let (gate_tx, gate_rx) = mpsc::channel(1);
    *state.sse_gate.lock().unwrap() = Some(gate_rx);
    let (relay, _) = relay_for(addr, "/sse");
    let mut peer = start(
        &relay,
        format!("POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nAccept: text/event-stream\r\nContent-Length: 2\r\n\r\n{{}}")
            .as_bytes(),
    );
    let mut got = Vec::new();
    read_until(&mut peer, &mut got, "data: first").await;
    (peer, state, gate_tx, got, relay)
}

#[tokio::test]
async fn sse_arrives_incrementally_past_the_half_close() {
    let (mut peer, _state, gate, mut got, _relay) = idle_sse().await;
    // The first event reached the peer while the upstream holds the second.
    assert!(!String::from_utf8_lossy(&got).contains("second"));
    gate.send(()).await.unwrap();
    let rest = tokio::time::timeout(Duration::from_secs(10), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    got.extend_from_slice(&rest);
    let resp = parse_response(&got);
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("content-type"), Some("text/event-stream"));
    assert_eq!(
        String::from_utf8_lossy(&resp.body),
        "id: 0\ndata: first\n\nid: 1\ndata: second\n\n"
    );
}

#[tokio::test]
async fn a_reset_mid_stream_closes_the_upstream_request() {
    let (peer, state, _gate, _, _relay) = idle_sse().await;
    assert_eq!(state.closed_conns(), 0);
    // The public client went away: the tunnel resets the stream.
    peer.reset(ErrorCode::CANCEL, "client gone");
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the reset");
}

#[tokio::test]
async fn losing_the_connection_mid_stream_closes_the_upstream_request() {
    let (peer, state, _gate, _, _relay) = idle_sse().await;
    drop(peer);
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the connection loss");
}

#[tokio::test]
async fn a_reset_while_waiting_for_headers_closes_the_upstream_request() {
    let (addr, state) = upstream().await;
    let (relay, logs) = relay_for(addr, "/stall");
    let peer = start(&relay, &post(HOST, "/mcp", "{}"));
    tokio::time::timeout(Duration::from_secs(5), state.stall_entered.notified())
        .await
        .expect("request reached the upstream");
    assert_eq!(state.closed_conns(), 0);
    peer.reset(ErrorCode::CANCEL, "client gone");
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the reset");
    assert!(logs.lines("echo").is_empty(), "no response was logged");
}

#[tokio::test]
async fn a_target_is_reused_for_one_url_and_replaced_for_a_new_one() {
    let (a, state_a) = upstream().await;
    let (b, state_b) = upstream().await;
    let (relay, _) = relay_for(a, "/mcp");
    for _ in 0..3 {
        assert_eq!(
            roundtrip(&relay, &post(HOST, "/mcp", "{}")).await.status,
            200
        );
    }
    assert_eq!(state_a.requests(), 3);
    assert_eq!(
        state_a.conns.load(Ordering::SeqCst),
        1,
        "one pooled connection"
    );

    // The child restarted on another port: the route follows, so does the
    // target.
    relay.routes().update_server("echo", |r| {
        r.target = Some(format!("http://{b}/mcp").parse().unwrap());
    });
    assert_eq!(
        roundtrip(&relay, &post(HOST, "/mcp", "{}")).await.status,
        200
    );
    assert_eq!((state_a.requests(), state_b.requests()), (3, 1));

    relay.forget("echo");
    assert!(relay.dispatch.0.lock_targets().is_empty());
}

#[tokio::test]
async fn a_slow_head_is_reset_at_the_deadline() {
    let (addr, _state) = upstream().await;
    let (relay, _) = relay_with(
        vec![(HOST, route("echo", Some(format!("http://{addr}/mcp"))))],
        RelayConfig {
            head_deadline: Some(Duration::from_millis(100)),
            ..RelayConfig::default()
        },
    );
    let (stream, mut peer) = Stream::new_in_memory(1);
    peer.write(b"POST /mcp HTTP/1.1\r\nHost: ").unwrap();
    tokio::spawn(relay.serve(stream));
    let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .unwrap();
    assert!(
        matches!(ev, Some(PeerEvent::Reset { code, .. }) if code == ErrorCode::CANCEL),
        "{ev:?}"
    );
}

#[tokio::test]
async fn after_a_take_over_every_stream_is_reset() {
    let (addr, state) = upstream().await;
    let (relay, _) = relay_for(addr, "/mcp");
    relay.set_taken_over(true);
    let mut peer = start(&relay, &post(HOST, "/mcp", "{}"));
    let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .unwrap();
    assert!(
        matches!(ev, Some(PeerEvent::Reset { code, .. }) if code == ErrorCode::CANCEL),
        "{ev:?}"
    );
    assert_eq!(state.requests(), 0);
    relay.set_taken_over(false);
    assert_eq!(
        roundtrip(&relay, &post(HOST, "/mcp", "{}")).await.status,
        200
    );
}

#[test]
fn route_hosts() {
    assert_eq!(
        route_host("https://Echo-Alice.tunnel.mcpwarp.io/mcp").as_deref(),
        Some("echo-alice.tunnel.mcpwarp.io")
    );
    assert_eq!(
        route_host("https://echo-alice.tunnel.mcpwarp.io.:8443/mcp").as_deref(),
        Some("echo-alice.tunnel.mcpwarp.io")
    );
    assert_eq!(route_host("not a url"), None);
}
