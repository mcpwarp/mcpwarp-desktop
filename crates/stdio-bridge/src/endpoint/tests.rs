use super::*;

use http_body_util::Full;
use serde_json::{Value, json};

use crate::testing::{FakeConfig, FakeServer};
use crate::{Bridge, no_events};

async fn send(port: u16, req: Request<Full<Bytes>>) -> Response<Incoming> {
    let sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(sock))
        .await
        .unwrap();
    tokio::spawn(conn);
    tx.send_request(req).await.unwrap()
}

fn post(url: &str, host: &str, body: &Value) -> Request<Full<Bytes>> {
    Request::post(url)
        .header("host", host)
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream")
        .body(Full::new(Bytes::from(body.to_string())))
        .unwrap()
}

fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize",
           "params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
}

#[tokio::test]
async fn checks_host_path_size_and_answers_503_while_down() {
    let ep = Endpoint::bind(BridgeConfig {
        max_body: 1024,
        ..BridgeConfig::default()
    })
    .await
    .unwrap();
    let url = ep.url();
    let path = url
        .strip_prefix(&format!("http://127.0.0.1:{}", ep.port()))
        .unwrap()
        .to_owned();
    assert!(path.len() == "/".len() + 32 + "/mcp".len(), "{path}");
    let host = format!("127.0.0.1:{}", ep.port());

    // Down until a bridge is attached.
    let r = send(ep.port(), post(&path, &host, &init())).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert_eq!(r.headers()["retry-after"], "1");
    ep.set_down("Restarting in 5 s", Duration::from_millis(4500));
    let r = send(ep.port(), post(&path, &host, &init())).await;
    assert_eq!(r.headers()["retry-after"], "5");
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"Restarting in 5 s\n");

    let (rd, wr, _task) = FakeServer::pipe(FakeConfig::default());
    let bridge = Bridge::new(rd, wr, ep.config().clone(), no_events());
    ep.attach(bridge.clone());
    let r = send(ep.port(), post(&path, &host, &init())).await;
    assert_eq!(r.status(), StatusCode::OK);
    assert!(r.headers().contains_key("mcp-session-id"));
    let body = r.into_body().collect().await.unwrap().to_bytes();
    assert!(String::from_utf8_lossy(&body).contains("fake-mcp"));

    // DNS rebinding and other names: refused.
    for bad in ["localhost", "evil.example", "127.0.0.1"] {
        let host = if bad == "localhost" {
            format!("localhost:{}", ep.port())
        } else {
            bad.to_owned()
        };
        let r = send(ep.port(), post(&path, &host, &init())).await;
        assert_eq!(r.status(), StatusCode::FORBIDDEN, "{host}");
    }
    let r = send(ep.port(), post("/mcp", &host, &init())).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);
    let wrong = format!("/{}/mcp", "0".repeat(32));
    let r = send(ep.port(), post(&wrong, &host, &init())).await;
    assert_eq!(r.status(), StatusCode::NOT_FOUND);

    let huge = json!({"x": "y".repeat(2000)});
    let r = send(ep.port(), post(&path, &host, &huge)).await;
    assert_eq!(r.status(), StatusCode::PAYLOAD_TOO_LARGE);

    // A closed bridge (the child died) is 503 too, until the next attach.
    bridge.close();
    let r = send(ep.port(), post(&path, &host, &init())).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.headers().contains_key("retry-after"));

    // Dropping the endpoint closes the port.
    let port = ep.port();
    drop(ep);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err()
    );
}
