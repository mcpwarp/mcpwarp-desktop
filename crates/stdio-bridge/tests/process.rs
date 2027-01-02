//! The process layer against the real `fake-mcp` binary. Every test stops
//! its child (or waits for it to exit) before returning.

use std::sync::{Arc, Mutex};
use std::time::Duration;
#[cfg(unix)]
use std::time::Instant;

use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::{Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use stdio_bridge::{
    BridgeConfig, BridgeEvent, Endpoint, EventSink, LaunchSpec, McpVersion, StdioServer,
    StopTimings,
};

const FAKE: &str = env!("CARGO_BIN_EXE_fake-mcp");
const LIMIT: Duration = Duration::from_secs(10);

type Events = Arc<Mutex<Vec<BridgeEvent>>>;

fn recorder() -> (EventSink, Events) {
    let got: Events = Arc::default();
    let g = got.clone();
    (Arc::new(move |e| g.lock().unwrap().push(e)), got)
}

fn spec(args: &[&str]) -> LaunchSpec {
    LaunchSpec {
        program: FAKE.into(),
        args: args.iter().map(|s| (*s).to_owned()).collect(),
        ..LaunchSpec::default()
    }
}

struct Client {
    port: u16,
    path: String,
}

impl Client {
    fn new(ep: &Endpoint) -> Self {
        let url = ep.url();
        let path = url
            .strip_prefix(&format!("http://127.0.0.1:{}", ep.port()))
            .unwrap()
            .to_owned();
        Self {
            port: ep.port(),
            path,
        }
    }

    /// A 2026-07-28 request: the headers a client sends are derived from
    /// the body.
    async fn post_modern(&self, body: &Value) -> Response<Incoming> {
        let mut headers = vec![
            (
                "mcp-protocol-version",
                body["params"]["_meta"]["io.modelcontextprotocol/protocolVersion"]
                    .as_str()
                    .unwrap()
                    .to_owned(),
            ),
            ("mcp-method", body["method"].as_str().unwrap().to_owned()),
        ];
        if body["method"] == "tools/call" {
            headers.push((
                "mcp-name",
                body["params"]["name"].as_str().unwrap().to_owned(),
            ));
        }
        self.send(body, None, &headers).await
    }

    /// Response headers within [`LIMIT`].
    async fn post(&self, body: &Value, session: Option<&str>) -> Response<Incoming> {
        self.send(body, session, &[]).await
    }

    async fn send(
        &self,
        body: &Value,
        session: Option<&str>,
        extra: &[(&str, String)],
    ) -> Response<Incoming> {
        let send = async {
            let sock = tokio::net::TcpStream::connect(("127.0.0.1", self.port))
                .await
                .unwrap();
            let (mut tx, conn) = hyper::client::conn::http1::handshake(TokioIo::new(sock))
                .await
                .unwrap();
            tokio::spawn(conn);
            let mut b = Request::post(&self.path)
                .header("host", format!("127.0.0.1:{}", self.port))
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream");
            if let Some(s) = session {
                b = b.header("mcp-session-id", s);
            }
            for (k, v) in extra {
                b = b.header(*k, v);
            }
            tx.send_request(b.body(Full::new(Bytes::from(body.to_string()))).unwrap())
                .await
                .unwrap()
        };
        tokio::time::timeout(LIMIT, send)
            .await
            .expect("response headers in time")
    }
}

/// The SSE messages of a whole response.
async fn messages(r: Response<Incoming>) -> Vec<Value> {
    assert_eq!(r.status(), StatusCode::OK);
    let body = tokio::time::timeout(LIMIT, r.into_body().collect())
        .await
        .expect("the stream ends")
        .unwrap()
        .to_bytes();
    String::from_utf8_lossy(&body)
        .split("\n\n")
        .filter_map(|ev| ev.strip_prefix("event: message\ndata: "))
        .map(|d| serde_json::from_str(d).unwrap())
        .collect()
}

fn tool(id: u64, name: &str, args: Value) -> Value {
    json!({"jsonrpc":"2.0","id":id,"method":"tools/call","params":{"name":name,"arguments":args}})
}

async fn handshake(c: &Client) -> String {
    let r = c
        .post(
            &json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"it","version":"1"}}}),
            None,
        )
        .await;
    let sid = r.headers()["mcp-session-id"].to_str().unwrap().to_owned();
    let m = messages(r).await;
    assert_eq!(m[0]["result"]["serverInfo"]["name"], "fake-mcp");
    sid
}

fn quick() -> StopTimings {
    StopTimings {
        eof_grace: Duration::from_millis(300),
        term_grace: Duration::from_millis(300),
    }
}

#[tokio::test]
async fn round_trip_through_a_real_child_and_a_clean_stop() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    // A clean stop is the point here: room for a loaded machine to see EOF
    // before SIGTERM.
    let timings = StopTimings {
        eof_grace: Duration::from_secs(5),
        term_grace: Duration::from_secs(2),
    };
    let server = StdioServer::start(&spec(&["--stdout-noise"]), &ep, timings, sink).unwrap();
    assert!(server.pid() > 0);
    let c = Client::new(&ep);
    let sid = handshake(&c).await;
    let m = messages(
        c.post(&tool(1, "echo", json!({"text":"hi"})), Some(&sid))
            .await,
    )
    .await;
    assert_eq!(m[0]["result"]["content"][0]["text"], "hi");

    let exit = tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    // Closing stdin was enough: a clean exit, no signal.
    assert_eq!(
        (exit.code, exit.signal.as_deref()),
        (Some(0), None),
        "{exit:?}"
    );
    let r = c.post(&tool(2, "echo", json!({})), Some(&sid)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);

    let events = events.lock().unwrap();
    assert!(matches!(events[0], BridgeEvent::Spawned { .. }));
    assert!(events.contains(&BridgeEvent::Stderr("fake-mcp starting".into())));
    assert!(events.contains(&BridgeEvent::StdoutNoise("fake-mcp v1 starting up".into())));
    assert!(matches!(events.last(), Some(BridgeEvent::Exited(_))));
}

/// A child that serves HTTP itself: no bridge, it listens on `$PORT`, its
/// output lands as events, and the stop takes it down (stdin closing
/// alone doesn't: it never reads it).
#[tokio::test]
async fn a_web_child_serves_its_own_port_and_stops() {
    // Opened and closed with no spawn in between, so no other test's child
    // keeps it.
    let port = {
        let _no_fork = stdio_bridge::FORK_LOCK
            .read()
            .unwrap_or_else(|e| e.into_inner());
        std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port()
    };
    let (sink, events) = recorder();
    let mut s = spec(&["--http"]);
    s.env = vec![("PORT".into(), port.to_string())];
    let server = StdioServer::start_web(&s, quick(), sink).unwrap();
    let announced = format!("fake-mcp listening on http://127.0.0.1:{port}/mcp");
    let deadline = std::time::Instant::now() + LIMIT;
    while !events
        .lock()
        .unwrap()
        .contains(&BridgeEvent::Stderr(announced.clone()))
    {
        assert!(
            std::time::Instant::now() < deadline,
            "{:?}",
            events.lock().unwrap()
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let c = Client {
        port,
        path: "/mcp".into(),
    };
    let sid = handshake(&c).await;
    let m = messages(
        c.post(&tool(1, "echo", json!({"text":"web"})), Some(&sid))
            .await,
    )
    .await;
    assert_eq!(m[0]["result"]["content"][0]["text"], "web");

    tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    assert!(
        tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .is_err(),
        "the port is closed"
    );
    let events = events.lock().unwrap();
    assert!(matches!(events[0], BridgeEvent::Spawned { .. }));
    assert!(matches!(events.last(), Some(BridgeEvent::Exited(_))));
}

#[tokio::test]
async fn child_death_answers_in_flight_requests_with_an_error() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, _) = recorder();
    let mut server = StdioServer::start(&spec(&[]), &ep, quick(), sink).unwrap();
    let c = Client::new(&ep);
    let a = handshake(&c).await;
    let b = handshake(&c).await;
    let slow_call = tool(1, "slow", json!({"ms": 10_000}));
    let slow = c.post(&slow_call, Some(&a));
    let die = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        c.post(&tool(2, "exit", json!({"code": 3})), Some(&b)).await
    };
    let (slow, die) = tokio::join!(slow, die);
    for (r, id) in [(slow, 1), (die, 2)] {
        let m = messages(r).await;
        assert_eq!(m.last().unwrap()["id"], id);
        assert_eq!(m.last().unwrap()["error"]["code"], -32603);
    }
    let exit = tokio::time::timeout(LIMIT, server.wait()).await.unwrap();
    assert_eq!(exit.code, Some(3));
    let r = c.post(&tool(3, "echo", json!({})), Some(&a)).await;
    assert_eq!(r.status(), StatusCode::SERVICE_UNAVAILABLE);
    assert!(r.headers().contains_key("retry-after"));
}

/// The bridge's era verdict belongs to one child process: a respawn is
/// undecided again, and the same rule gives the same verdict, whichever
/// client comes first.
#[tokio::test]
async fn a_respawned_child_is_undecided_again_and_gets_the_same_verdict() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let c = Client::new(&ep);
    let versions = |events: &Mutex<Vec<BridgeEvent>>| -> Vec<McpVersion> {
        events
            .lock()
            .unwrap()
            .iter()
            .filter_map(|e| match e {
                BridgeEvent::McpVersion(v) => Some(*v),
                _ => None,
            })
            .collect()
    };
    let mut discover = json!({"jsonrpc":"2.0","id":1,"method":"server/discover","params":{}});
    discover["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    for modern_first in [false, true] {
        let (sink, events) = recorder();
        let mut server = StdioServer::start(&spec(&["--era", "dual"]), &ep, quick(), sink).unwrap();
        if modern_first {
            let r = c.post_modern(&discover).await;
            assert_eq!(r.status(), StatusCode::BAD_REQUEST);
        } else {
            assert_eq!(versions(&events), []);
        }
        let sid = handshake(&c).await;
        assert_eq!(versions(&events), [McpVersion::V1]);
        messages(c.post(&tool(2, "exit", json!({})), Some(&sid)).await).await;
        tokio::time::timeout(LIMIT, server.wait()).await.unwrap();
    }
}

/// A child that speaks MCP v2 only (`--era modern`). Its own rejection of a
/// 2025 `initialize` goes to that client, the next one is refused by the
/// bridge itself, and a 2026 request is served.
#[tokio::test]
async fn a_modern_child_refuses_a_2025_initialize_and_serves_a_2026_request() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, _) = recorder();
    let server = StdioServer::start(&spec(&["--era", "modern"]), &ep, quick(), sink).unwrap();
    let c = Client::new(&ep);
    let r = c
        .post(
            &json!({"jsonrpc":"2.0","id":0,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"it","version":"1"}}}),
            None,
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(!r.headers().contains_key("mcp-session-id"));
    let r = c
        .post(
            &json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
                "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"it","version":"1"}}}),
            None,
        )
        .await;
    assert_eq!(r.status(), StatusCode::BAD_REQUEST);
    assert!(!r.headers().contains_key("mcp-session-id"));
    let body = tokio::time::timeout(LIMIT, r.into_body().collect())
        .await
        .expect("the body")
        .unwrap()
        .to_bytes();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["id"], 1);
    assert_eq!(body["error"]["code"], -32022);
    assert_eq!(
        body["error"]["message"],
        "This server speaks MCP v2 (protocol 2026-07-28) and does not accept the older MCP v1 initialize handshake."
    );
    assert_eq!(body["error"]["data"]["supported"], json!(["2026-07-28"]));
    assert_eq!(body["error"]["data"]["requested"], "2025-06-18");

    let mut call = tool(2, "stats", json!({}));
    call["params"]["_meta"] = json!({
        "io.modelcontextprotocol/protocolVersion": "2026-07-28",
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let m = messages(c.post_modern(&call).await).await;
    let stats = &m.last().unwrap()["result"]["structuredContent"];
    // The child saw the first `initialize` only.
    assert_eq!(stats["order"], json!(["initialize", "tools/call"]));
    tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn ignoring_eof_gets_sigterm() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, _) = recorder();
    let server = StdioServer::start(&spec(&["--ignore-eof"]), &ep, quick(), sink).unwrap();
    handshake(&Client::new(&ep)).await;
    let started = Instant::now();
    let exit = tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    assert_eq!(exit.signal.as_deref(), Some("SIGTERM"), "{exit:?}");
    assert!(started.elapsed() >= Duration::from_millis(300));
}

#[cfg(unix)]
#[tokio::test]
async fn ignoring_sigterm_too_gets_sigkill() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, _) = recorder();
    let server = StdioServer::start(
        &spec(&["--ignore-eof", "--ignore-sigterm"]),
        &ep,
        quick(),
        sink,
    )
    .unwrap();
    handshake(&Client::new(&ep)).await;
    let started = Instant::now();
    let exit = tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    assert_eq!(exit.signal.as_deref(), Some("SIGKILL"), "{exit:?}");
    assert!(started.elapsed() >= Duration::from_millis(600));
}

#[cfg(unix)]
fn alive(pid: i32) -> bool {
    // SAFETY: signal 0 only checks that the process exists.
    unsafe { libc::kill(pid, 0) == 0 }
}

/// The pid fake-mcp prints for its grandchild, waiting for the line.
#[cfg(unix)]
async fn grandchild_pid(events: &Events) -> i32 {
    let deadline = Instant::now() + LIMIT;
    loop {
        let found = events.lock().unwrap().iter().find_map(|e| match e {
            BridgeEvent::Stderr(l) => l.strip_prefix("grandchild ").map(|p| p.parse().unwrap()),
            _ => None,
        });
        if let Some(pid) = found {
            return pid;
        }
        assert!(Instant::now() < deadline, "no grandchild pid on stderr");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[cfg(unix)]
#[tokio::test]
async fn a_child_that_closes_stdout_is_stopped() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    let mut server = StdioServer::start(&spec(&["--close-stdout"]), &ep, quick(), sink).unwrap();
    let exit = tokio::time::timeout(LIMIT, server.wait())
        .await
        .expect("stopped instead of lingering");
    // It ignored stdin EOF (it's sleeping), so SIGTERM ended it.
    assert_eq!(exit.signal.as_deref(), Some("SIGTERM"), "{exit:?}");
    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|e| matches!(e, BridgeEvent::Exited(_)))
    );
}

#[cfg(unix)]
#[tokio::test]
async fn the_whole_group_goes_including_grandchildren() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    let server = StdioServer::start(&spec(&["--grandchild"]), &ep, quick(), sink).unwrap();
    handshake(&Client::new(&ep)).await;
    let grandchild = grandchild_pid(&events).await;
    assert!(alive(grandchild));
    tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(grandchild) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(grandchild), "grandchild {grandchild} survived");
}

#[cfg(unix)]
#[tokio::test]
async fn a_crash_takes_the_grandchildren_too() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    let mut server = StdioServer::start(&spec(&["--grandchild"]), &ep, quick(), sink).unwrap();
    let c = Client::new(&ep);
    let sid = handshake(&c).await;
    let grandchild = grandchild_pid(&events).await;
    messages(
        c.post(&tool(1, "exit", json!({"code": 9})), Some(&sid))
            .await,
    )
    .await;
    let exit = tokio::time::timeout(LIMIT, server.wait()).await.unwrap();
    assert_eq!(exit.code, Some(9));
    let deadline = Instant::now() + Duration::from_secs(5);
    while alive(grandchild) && Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(!alive(grandchild), "grandchild {grandchild} survived");
}

#[tokio::test]
async fn stderr_floods_are_rate_limited() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    let server = StdioServer::start(&spec(&["--stderr-flood"]), &ep, quick(), sink).unwrap();
    handshake(&Client::new(&ep)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
    let events = events.lock().unwrap();
    let lines: Vec<&String> = events
        .iter()
        .filter_map(|e| match e {
            BridgeEvent::Stderr(l) => Some(l),
            _ => None,
        })
        .collect();
    assert!(lines.len() < 400, "{}", lines.len());
    assert!(
        lines.iter().any(|l| l.ends_with(" lines skipped)")),
        "{:?}",
        &lines[lines.len().saturating_sub(3)..]
    );
}

/// Batch files go through the standard library's own rules for them: no
/// command line is put together here.
#[cfg(windows)]
mod batch {
    use super::*;

    /// `<tmp>/<dir>/mcp.bat`, which runs fake-mcp with the arguments it got.
    fn bat(dir: &str) -> std::path::PathBuf {
        let dir = std::path::Path::new(env!("CARGO_TARGET_TMPDIR")).join(dir);
        std::fs::create_dir_all(&dir).unwrap();
        let bat = dir.join("mcp.bat");
        std::fs::write(&bat, format!("@echo off\r\n\"{FAKE}\" %*\r\n")).unwrap();
        bat
    }

    fn run(program: &str, args: &[&str]) -> LaunchSpec {
        LaunchSpec {
            program: program.into(),
            ..spec(args)
        }
    }

    /// A session works, and these are the arguments fake-mcp got.
    async fn args_of(s: LaunchSpec) -> Vec<String> {
        let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
        let (sink, events) = recorder();
        let server = StdioServer::start(&s, &ep, quick(), sink).unwrap();
        handshake(&Client::new(&ep)).await;
        tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
        let events = events.lock().unwrap();
        events
            .iter()
            .filter_map(|e| match e {
                BridgeEvent::Stderr(l) => l.strip_prefix("arg ").map(str::to_owned),
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn arguments_arrive_unchanged_from_any_folder() {
        let args = ["two words", "%PATH%", "a&b", "& echo arg injected"];
        for dir in ["batch direct", "batch (x) & y"] {
            let bat = bat(dir);
            let got = args_of(run(
                &bat.to_string_lossy(),
                &[&["--args"], &args[..]].concat(),
            ))
            .await;
            assert_eq!(got, args, "{dir}");
        }
    }

    #[tokio::test]
    async fn both_cmd_forms_run_from_a_folder_with_a_space() {
        let bat = bat("batch through cmd");
        args_of(run("cmd.exe", &["/c", &bat.to_string_lossy()])).await;
        let there = format!(
            r"cd /d {} && .\mcp.bat",
            bat.parent().unwrap().to_string_lossy()
        );
        args_of(run("cmd.exe", &["/c", &there])).await;
    }

    #[tokio::test]
    async fn a_stop_ends_what_the_batch_file_started() {
        let bat = bat("batch stop");
        let (sink, events) = recorder();
        let s = run(&bat.to_string_lossy(), &["--http"]);
        let server = StdioServer::start_web(&s, quick(), sink).unwrap();
        let deadline = std::time::Instant::now() + LIMIT;
        let port: u16 = loop {
            let found = events.lock().unwrap().iter().find_map(|e| match e {
                BridgeEvent::Stderr(l) => l
                    .strip_prefix("fake-mcp listening on http://127.0.0.1:")?
                    .strip_suffix("/mcp")?
                    .parse()
                    .ok(),
                _ => None,
            });
            if let Some(p) = found {
                break p;
            }
            assert!(std::time::Instant::now() < deadline, "it never listened");
            tokio::time::sleep(Duration::from_millis(20)).await;
        };
        tokio::time::timeout(LIMIT, server.stop()).await.unwrap();
        assert!(
            tokio::net::TcpStream::connect(("127.0.0.1", port))
                .await
                .is_err(),
            "the port is closed"
        );
    }
}

#[tokio::test]
async fn exit_codes_and_spawn_errors_are_reported() {
    let ep = Endpoint::bind(BridgeConfig::default()).await.unwrap();
    let (sink, events) = recorder();
    let mut server =
        StdioServer::start(&spec(&["--exit-on-start", "7"]), &ep, quick(), sink).unwrap();
    let exit = tokio::time::timeout(LIMIT, server.wait()).await.unwrap();
    assert_eq!((exit.code, exit.signal), (Some(7), None));
    assert!(events.lock().unwrap().contains(&BridgeEvent::Stderr(
        "fake-mcp: exiting with 7 as asked".into()
    )));

    let missing = LaunchSpec {
        program: "/definitely/not/here".into(),
        ..LaunchSpec::default()
    };
    let err = StdioServer::start(&missing, &ep, quick(), stdio_bridge::no_events())
        .err()
        .expect("a spawn error");
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}
