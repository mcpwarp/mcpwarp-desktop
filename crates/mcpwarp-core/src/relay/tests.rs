use super::*;
use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use http_body_util::Full;
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use ws_mixer::test_util::{PeerEvent, PeerHandle};

const HOST: &str = "echo-alice.tunnel.mcpwarp.io";

#[derive(Default)]
struct Upstream {
    /// Released by the test to let the SSE handler send its second event.
    sse_gate: Mutex<Option<mpsc::Receiver<()>>>,
    /// Connections the server has finished serving.
    closed_conns: AtomicUsize,
    conn_closed: tokio::sync::Notify,
    /// Signalled when a `/stall` request reaches the handler.
    stall_entered: tokio::sync::Notify,
}

impl Upstream {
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

type Resp = hyper::Response<http_body_util::Either<Full<Bytes>, RelayBody>>;

async fn handle(state: Arc<Upstream>, req: hyper::Request<Incoming>) -> Result<Resp, Infallible> {
    use http_body_util::Either;
    let path = req.uri().path().to_owned();
    match path.as_str() {
        "/sse" => {
            let gate = state.sse_gate.lock().unwrap().take();
            let (tx, rx) = mpsc::channel(4);
            tokio::spawn(async move {
                let _ = tx
                    .send(Ok(Bytes::from_static(b"id: 0\ndata: first\n\n")))
                    .await;
                if let Some(mut gate) = gate {
                    gate.recv().await;
                }
                let _ = tx
                    .send(Ok(Bytes::from_static(b"id: 1\ndata: second\n\n")))
                    .await;
            });
            Ok(hyper::Response::builder()
                .header("content-type", "text/event-stream")
                .header("cache-control", "no-cache")
                .body(Either::Right(RelayBody::channel(rx, None)))
                .unwrap())
        }
        // Answers at once with an SSE stream that echoes each request body
        // frame as it arrives.
        "/duplex" => {
            let (tx, rx) = mpsc::channel(4);
            let mut body = req.into_body();
            tokio::spawn(async move {
                while let Some(Ok(frame)) = body.frame().await {
                    let Ok(data) = frame.into_data() else {
                        continue;
                    };
                    let event = format!("data: {}\n\n", String::from_utf8_lossy(&data));
                    if tx.send(Ok(Bytes::from(event))).await.is_err() {
                        return;
                    }
                }
                let _ = tx.send(Ok(Bytes::from_static(b"data: end\n\n"))).await;
            });
            Ok(hyper::Response::builder()
                .header("content-type", "text/event-stream")
                .body(Either::Right(RelayBody::channel(rx, None)))
                .unwrap())
        }
        "/slow" => {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok(hyper::Response::new(Either::Left(Full::new(Bytes::new()))))
        }
        // Holds its headers far longer than any test waits.
        "/stall" => {
            state.stall_entered.notify_one();
            tokio::time::sleep(Duration::from_secs(120)).await;
            Ok(hyper::Response::new(Either::Left(Full::new(Bytes::new()))))
        }
        "/empty" => Ok(hyper::Response::builder()
            .status(204)
            .header("connection", "x-private")
            .header("x-private", "1")
            .body(Either::Left(Full::new(Bytes::new())))
            .unwrap()),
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
                "body_len": body.len(),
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

fn relay_for(addr: Option<SocketAddr>, enabled: bool, cfg: RelayConfig) -> (Relay, LogBook) {
    let routes = RouteTable::default();
    routes.insert(
        HOST.into(),
        Route {
            name: "echo".into(),
            public_path: "/mcp".into(),
            target: addr.map(|a| format!("http://{a}/api/mcp").parse().unwrap()),
            enabled,
            down: None,
        },
    );
    let logs = LogBook::default();
    (Relay::new(routes, logs.clone(), cfg), logs)
}

/// Sends `request` on a fresh in-memory stream served by `relay`.
fn start(relay: &Relay, request: &[u8]) -> PeerHandle {
    let (stream, peer) = Stream::new_in_memory(1);
    peer.write(request).unwrap();
    peer.close();
    let relay = relay.clone();
    tokio::spawn(async move { relay.serve(stream).await });
    peer
}

struct Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

impl Response {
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

fn parse_response(raw: &[u8]) -> Response {
    let mut headers = [httparse::EMPTY_HEADER; 64];
    let mut resp = httparse::Response::new(&mut headers);
    let httparse::Status::Complete(len) = resp.parse(raw).unwrap() else {
        panic!("incomplete head: {}", String::from_utf8_lossy(raw));
    };
    let headers: Vec<(String, String)> = resp
        .headers
        .iter()
        .map(|h| {
            (
                h.name.to_ascii_lowercase(),
                String::from_utf8_lossy(h.value).into(),
            )
        })
        .collect();
    let rest = &raw[len..];
    let chunked = headers
        .iter()
        .any(|(n, v)| n == "transfer-encoding" && v == "chunked");
    let body = if chunked {
        let mut dec = ChunkedDecoder::default();
        let mut buf = BytesMut::from(rest);
        let mut out = Vec::new();
        assert!(
            dec.decode(&mut buf, &mut out).unwrap(),
            "chunked body not terminated"
        );
        assert!(buf.is_empty());
        out.concat()
    } else {
        rest.to_vec()
    };
    Response {
        status: resp.code.unwrap(),
        headers,
        body,
    }
}

async fn roundtrip(relay: &Relay, request: &[u8]) -> Response {
    let mut peer = start(relay, request);
    let raw = tokio::time::timeout(Duration::from_secs(10), peer.read_to_end())
        .await
        .expect("response within 10 s")
        .expect("clean close");
    parse_response(&raw)
}

#[tokio::test]
async fn forwards_with_host_rewrite_path_mapping_and_hop_by_hop_stripped() {
    let (addr, _) = upstream().await;
    let (relay, logs) = relay_for(Some(addr), true, RelayConfig::default());
    let body = r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#;
    let req = format!(
        "POST /mcp?session=1 HTTP/1.1\r\nHost: {HOST}\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: keep-alive, X-Hop\r\nX-Hop: drop-me\r\n\
         Keep-Alive: timeout=5\r\nTE: trailers\r\nAccept-Encoding: gzip\r\nX-Custom: kept\r\n\r\n{body}",
        body.len()
    );
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("keep-alive"), None);
    assert_eq!(resp.header("content-type"), Some("application/json"));
    let echo = resp.json();
    assert_eq!(echo["method"], "POST");
    assert_eq!(echo["uri"], "/api/mcp?session=1");
    assert_eq!(echo["body"], body);
    let h = &echo["headers"];
    assert_eq!(h["host"], addr.to_string());
    assert_eq!(h["x-custom"], "kept");
    assert_eq!(h["accept-encoding"], "identity");
    assert_eq!(h["content-length"], body.len().to_string());
    for gone in [
        "connection",
        "x-hop",
        "keep-alive",
        "te",
        "transfer-encoding",
    ] {
        assert!(h.get(gone).is_none(), "{gone} was forwarded");
    }
    let lines = logs.lines("echo");
    assert!(lines[0].line.starts_with("POST /mcp → 200"), "{lines:?}");
}

#[tokio::test]
async fn other_paths_pass_through() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let req = format!(
        "GET /.well-known/oauth-protected-resource?a=b HTTP/1.1\r\nHost: {HOST}:443\r\n\r\n"
    );
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 200);
    assert_eq!(
        resp.json()["uri"],
        "/.well-known/oauth-protected-resource?a=b"
    );
}

#[tokio::test]
async fn chunked_request_body_is_decoded_and_large_bodies_survive() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let big = "x".repeat(256 * 1024);
    let mut req =
        format!("POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nTransfer-Encoding: chunked\r\n\r\n")
            .into_bytes();
    for piece in big.as_bytes().chunks(10_000) {
        req.extend_from_slice(format!("{:x}\r\n", piece.len()).as_bytes());
        req.extend_from_slice(piece);
        req.extend_from_slice(b"\r\n");
    }
    req.extend_from_slice(b"0\r\n\r\n");
    let resp = roundtrip(&relay, &req).await;
    assert_eq!(resp.status, 200);
    let echo = resp.json();
    assert_eq!(echo["body_len"], big.len());
    assert!(
        echo["headers"]
            .get("transfer-encoding")
            .is_some_and(|v| v == "chunked")
    );
}

#[tokio::test]
async fn sse_arrives_incrementally() {
    let (addr, state) = upstream().await;
    let (gate_tx, gate_rx) = mpsc::channel(1);
    *state.sse_gate.lock().unwrap() = Some(gate_rx);
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let req = format!("GET /sse HTTP/1.1\r\nHost: {HOST}\r\nAccept: text/event-stream\r\n\r\n");
    let mut peer = start(&relay, req.as_bytes());

    // The first event must reach the peer while the upstream is still
    // holding back the second one.
    let mut got = Vec::new();
    let first = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            match peer.recv().await {
                Some(PeerEvent::Data(d)) => {
                    got.extend_from_slice(&d);
                    if String::from_utf8_lossy(&got).contains("data: first") {
                        break;
                    }
                }
                other => panic!("stream ended early: {other:?}"),
            }
        }
    })
    .await;
    assert!(first.is_ok(), "first event never arrived");
    assert!(!String::from_utf8_lossy(&got).contains("second"));

    gate_tx.send(()).await.unwrap();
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

#[tokio::test]
async fn request_body_keeps_flowing_while_the_response_streams() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let (stream, mut peer) = Stream::new_in_memory(1);
    peer.write(
        format!(
            "POST /duplex HTTP/1.1\r\nHost: {HOST}\r\nTransfer-Encoding: chunked\r\n\r\n5\r\nfirst\r\n"
        )
        .as_bytes(),
    )
    .unwrap();
    let r = relay.clone();
    let task = tokio::spawn(async move { r.serve(stream).await });

    // The response is already streaming while the body is incomplete...
    let mut got = Vec::new();
    read_until(&mut peer, &mut got, "data: first").await;
    // ...and later body chunks still reach the upstream through the feeder.
    peer.write(b"6\r\nsecond\r\n").unwrap();
    read_until(&mut peer, &mut got, "data: second").await;
    peer.write(b"0\r\n\r\n").unwrap();
    peer.close();
    let rest = tokio::time::timeout(Duration::from_secs(10), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    got.extend_from_slice(&rest);
    let resp = parse_response(&got);
    assert_eq!(resp.status, 200);
    assert_eq!(
        String::from_utf8_lossy(&resp.body),
        "data: first\n\ndata: second\n\ndata: end\n\n"
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("relay task finished")
        .unwrap();
}

#[tokio::test]
async fn no_body_statuses_are_not_chunked() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let req = format!("DELETE /empty HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 204);
    assert_eq!(resp.header("transfer-encoding"), None);
    assert_eq!(resp.header("x-private"), None);
    assert!(resp.body.is_empty());
}

#[tokio::test]
async fn unknown_host_is_404() {
    let (relay, _) = relay_for(None, true, RelayConfig::default());
    let resp = roundtrip(
        &relay,
        b"GET /mcp HTTP/1.1\r\nHost: other.tunnel.mcpwarp.io\r\n\r\n",
    )
    .await;
    assert_eq!(resp.status, 404);
}

#[tokio::test]
async fn disabled_is_503() {
    let (addr, _) = upstream().await;
    let (relay, logs) = relay_for(Some(addr), false, RelayConfig::default());
    let req = format!("POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 2\r\n\r\n{{}}");
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 503);
    assert!(logs.lines("echo")[0].line.contains("503"));
}

/// A route marked down never connects to its target (whoever owns that
/// port now): 503 with Retry-After and the public reason.
#[tokio::test]
async fn down_is_503_with_retry_after_and_never_reaches_the_target() {
    let (addr, state) = upstream().await;
    let (relay, logs) = relay_for(Some(addr), true, RelayConfig::default());
    relay.routes().update_server("echo", |r| {
        r.down = Some(RouteDown {
            reason: "The server is restarting.".into(),
            retry_after: 2,
        })
    });
    let req = format!("POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 2\r\n\r\n{{}}");
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 503);
    assert_eq!(resp.header("retry-after"), Some("2"));
    assert_eq!(resp.body, b"The server is restarting.\n");
    assert!(logs.lines("echo")[0].line.contains("503"));
    assert_eq!(state.closed_conns(), 0, "the target was never contacted");
}

#[tokio::test]
async fn no_target_is_502() {
    let (relay, _) = relay_for(None, true, RelayConfig::default());
    let req = format!("GET /mcp HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    assert_eq!(roundtrip(&relay, req.as_bytes()).await.status, 502);
}

#[tokio::test]
async fn unreachable_target_is_502() {
    let port = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap()
    };
    let (relay, logs) = relay_for(Some(port), true, RelayConfig::default());
    let req = format!("GET /mcp HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    assert_eq!(roundtrip(&relay, req.as_bytes()).await.status, 502);
    assert!(logs.lines("echo")[0].line.contains("502"));
}

#[tokio::test]
async fn slow_headers_are_504() {
    let (addr, _) = upstream().await;
    let cfg = RelayConfig {
        header_timeout: Duration::from_millis(200),
        ..RelayConfig::default()
    };
    let (relay, _) = relay_for(Some(addr), true, cfg);
    let req = format!("GET /slow HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    assert_eq!(roundtrip(&relay, req.as_bytes()).await.status, 504);
}

#[tokio::test]
async fn malformed_and_oversized_heads() {
    let (relay, _) = relay_for(
        None,
        true,
        RelayConfig {
            head_limit: 1024,
            ..RelayConfig::default()
        },
    );
    assert_eq!(roundtrip(&relay, b"NOT HTTP\r\n\r\n").await.status, 400);
    assert_eq!(
        roundtrip(&relay, b"GET /mcp HTTP/1.1\r\nHo").await.status,
        400
    );
    assert_eq!(
        roundtrip(&relay, b"GET /mcp HTTP/1.1\r\n\r\n").await.status,
        400
    );
    let big = format!(
        "GET /mcp HTTP/1.1\r\nHost: {HOST}\r\nX-Big: {}\r\n\r\n",
        "a".repeat(2000)
    );
    assert_eq!(roundtrip(&relay, big.as_bytes()).await.status, 431);
    let both = format!(
        "POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"
    );
    assert_eq!(roundtrip(&relay, both.as_bytes()).await.status, 400);
}

#[tokio::test]
async fn head_deadline_is_408() {
    let (relay, _) = relay_for(
        None,
        true,
        RelayConfig {
            head_timeout: Duration::from_millis(100),
            ..RelayConfig::default()
        },
    );
    let (stream, mut peer) = Stream::new_in_memory(1);
    peer.write(b"GET /mcp HTTP/1.1\r\n").unwrap();
    let r = relay.clone();
    tokio::spawn(async move { r.serve(stream).await });
    let mut got = Vec::new();
    while let Some(PeerEvent::Data(d)) = peer.recv().await {
        got.extend_from_slice(&d);
    }
    assert_eq!(parse_response(&got).status, 408);
}

#[test]
fn uri_mapping() {
    let map_uri = |inbound: &str, public: &str, t: &Url| map_uri(inbound, public, t).unwrap();
    let t: Url = "http://127.0.0.1:3000/api/mcp".parse().unwrap();
    assert_eq!(map_uri("/mcp", "/mcp", &t), "http://127.0.0.1:3000/api/mcp");
    assert_eq!(
        map_uri("/mcp?x=1", "/mcp", &t),
        "http://127.0.0.1:3000/api/mcp?x=1"
    );
    assert_eq!(
        map_uri("/mcp/sub", "/mcp", &t),
        "http://127.0.0.1:3000/mcp/sub"
    );
    assert_eq!(map_uri("/", "/mcp", &t), "http://127.0.0.1:3000/");
    assert_eq!(
        map_uri("http://h.example/mcp", "/mcp", &t),
        "http://127.0.0.1:3000/api/mcp"
    );
    // A target at the root gets the root.
    let t2: Url = "http://localhost:8080/?token=a".parse().unwrap();
    assert_eq!(
        map_uri("/mcp", "/mcp", &t2),
        "http://localhost:8080/?token=a"
    );
    let t3: Url = "http://localhost:8080".parse().unwrap();
    assert_eq!(
        map_uri("/mcp?x=1", "/mcp", &t3),
        "http://localhost:8080/?x=1"
    );
    let root: Url = "http://127.0.0.1:3141/".parse().unwrap();
    assert_eq!(map_uri("/mcp", "/mcp", &root), "http://127.0.0.1:3141/");
    // Queries merge; the inbound value wins on a clash.
    let t4: Url = "http://h:1/api?token=a&mode=b".parse().unwrap();
    assert_eq!(
        map_uri("/mcp?mode=c&x", "/mcp", &t4),
        "http://h:1/api?token=a&mode=c&x"
    );
    assert_eq!(
        map_uri("/mcp", "/mcp", &t4),
        "http://h:1/api?token=a&mode=b"
    );
    // Passed-through paths do not get the target's query.
    assert_eq!(map_uri("/other?q", "/mcp", &t4), "http://h:1/other?q");
    for bad in ["*", "mcp", ""] {
        assert_eq!(super::map_uri(bad, "/mcp", &t), None, "{bad:?}");
    }
}

/// Starts an SSE request whose upstream goes idle after the first event
/// until `gate` is released, and waits for that first event. The peer has
/// half-closed after the request, as the tunnel does. Also returns a clone
/// of the relay: holding it keeps the connection pool alive, so a closed
/// upstream connection means the request was dropped, not the pool.
async fn idle_sse() -> (
    PeerHandle,
    tokio::task::JoinHandle<()>,
    Arc<Upstream>,
    mpsc::Sender<()>,
    Vec<u8>,
    Relay,
) {
    let (addr, state) = upstream().await;
    let (gate_tx, gate_rx) = mpsc::channel(1);
    *state.sse_gate.lock().unwrap() = Some(gate_rx);
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let pool = relay.clone();
    let (stream, mut peer) = Stream::new_in_memory(1);
    peer.write(format!("GET /sse HTTP/1.1\r\nHost: {HOST}\r\n\r\n").as_bytes())
        .unwrap();
    peer.close();
    let task = tokio::spawn(async move { relay.serve(stream).await });
    let mut got = Vec::new();
    read_until(&mut peer, &mut got, "data: first").await;
    (peer, task, state, gate_tx, got, pool)
}

#[tokio::test]
async fn idle_sse_reset_stops_the_relay_and_the_upstream() {
    let (peer, task, state, _gate, _, _pool) = idle_sse().await;
    assert_eq!(state.closed_conns(), 0);

    // The public client went away: the tunnel resets the stream.
    peer.reset(ws_mixer::ErrorCode::CANCEL, "client gone");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("relay task ended after the reset")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the reset");
}

#[tokio::test]
async fn idle_sse_connection_loss_stops_the_relay_and_the_upstream() {
    let (peer, task, state, _gate, _, _pool) = idle_sse().await;
    assert_eq!(state.closed_conns(), 0);

    drop(peer);
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("relay task ended after the connection loss")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the connection loss");
}

#[tokio::test]
async fn reset_while_waiting_for_headers_stops_the_relay_and_the_upstream() {
    let (addr, state) = upstream().await;
    let (relay, logs) = relay_for(Some(addr), true, RelayConfig::default());
    // Keeps the pool alive past the task (see `idle_sse`).
    let _pool = relay.clone();
    let (stream, peer) = Stream::new_in_memory(1);
    peer.write(format!("GET /stall HTTP/1.1\r\nHost: {HOST}\r\n\r\n").as_bytes())
        .unwrap();
    peer.close();
    let task = tokio::spawn(async move { relay.serve(stream).await });

    // The request reached the upstream, which now sits on its headers.
    tokio::time::timeout(Duration::from_secs(5), state.stall_entered.notified())
        .await
        .expect("request reached the upstream");
    assert!(!task.is_finished());
    assert_eq!(state.closed_conns(), 0);

    peer.reset(ws_mixer::ErrorCode::CANCEL, "client gone");
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("relay task ended after the reset")
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), state.conn_closed())
        .await
        .expect("local connection closed after the reset");
    assert!(logs.lines("echo").is_empty(), "no response was logged");
}

#[tokio::test]
async fn half_closed_peer_still_gets_the_whole_response() {
    let (mut peer, task, state, gate, mut got, _pool) = idle_sse().await;

    // The peer half-closed long ago; an idle response must survive that.
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(!task.is_finished(), "relay stopped on a half-close");
    assert_eq!(state.closed_conns(), 0);

    gate.send(()).await.unwrap();
    let rest = tokio::time::timeout(Duration::from_secs(10), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    got.extend_from_slice(&rest);
    assert_eq!(
        String::from_utf8_lossy(&parse_response(&got).body),
        "id: 0\ndata: first\n\nid: 1\ndata: second\n\n"
    );
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("relay task finished")
        .unwrap();
}

#[tokio::test]
async fn head_is_relayed_without_a_body() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let req = format!("HEAD /mcp HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 200);
    assert_eq!(resp.header("transfer-encoding"), None);
    assert!(resp.header("content-length").is_some());
    assert!(resp.body.is_empty());
}

#[tokio::test]
async fn invalid_request_targets_are_400() {
    let (addr, _) = upstream().await;
    let (relay, logs) = relay_for(Some(addr), true, RelayConfig::default());
    // httparse accepts `<` in a path but `http::Uri` does not (raw UTF-8
    // such as `/é` passes both), so `/a<b` passes `map_uri` and covers the
    // `try_from` branch.
    let targets = ["*", "mcp", "@evil/mcp", ":99999/x", "/a<b"];
    let t: Url = format!("http://{addr}/mcp").parse().unwrap();
    let mapped = super::map_uri("/a<b", "/mcp", &t).expect("passes map_uri");
    assert!(http::Uri::try_from(mapped).is_err());
    for target in targets {
        let req = format!("OPTIONS {target} HTTP/1.1\r\nHost: {HOST}\r\n\r\n");
        let resp = roundtrip(&relay, req.as_bytes()).await;
        assert_eq!(resp.status, 400, "{target}");
    }
    let lines = logs.lines("echo");
    assert_eq!(lines.len(), targets.len(), "every target reached the route");
    assert!(lines.iter().all(|l| l.line.contains("400")));
}

#[tokio::test]
async fn expect_header_is_not_forwarded() {
    let (addr, _) = upstream().await;
    let (relay, _) = relay_for(Some(addr), true, RelayConfig::default());
    let req = format!(
        "POST /mcp HTTP/1.1\r\nHost: {HOST}\r\nExpect: 100-continue\r\nContent-Length: 2\r\n\r\n{{}}"
    );
    let resp = roundtrip(&relay, req.as_bytes()).await;
    assert_eq!(resp.status, 200);
    let echo = resp.json();
    assert!(echo["headers"].get("expect").is_none(), "{echo}");
    assert_eq!(echo["body"], "{}");
}

#[test]
fn route_keys() {
    assert_eq!(
        route_key("https://Echo-Alice.tunnel.mcpwarp.io/mcp"),
        Some(("echo-alice.tunnel.mcpwarp.io".into(), "/mcp".into()))
    );
    assert_eq!(route_key("not a url"), None);
}
