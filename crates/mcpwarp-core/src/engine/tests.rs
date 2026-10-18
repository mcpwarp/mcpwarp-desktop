use super::*;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicUsize, Ordering};

use serde_json::{Value, json};
use ws_mixer::test_util::PeerEvent;
use ws_mixer::{Phase, RedialCause, RedialNotice, SendAppError, Stream, TokenError};

use crate::config::Target;
use crate::processes::RestartPolicy;
use crate::processes::tests::{Act, FakeLauncher, init, manager, post, until};

const URL_ECHO: &str = "https://echo-alice.tunnel.mcpwarp.io/mcp";
const URL_FILES: &str = "https://files-alice.tunnel.mcpwarp.io/mcp";

const SEND_OK: u8 = 0;
const SEND_NOT_CONNECTED: u8 = 1;
const SEND_CLOSED: u8 = 2;

struct Fake {
    events: Mutex<Option<mpsc::UnboundedSender<Event>>>,
    sent: mpsc::UnboundedSender<Value>,
    closed: Arc<AtomicBool>,
    /// Set by `close_now`, the no-drain close.
    closed_now: Arc<AtomicBool>,
    /// Set by `close_immediate`, the take-over close.
    closed_immediate: Arc<AtomicBool>,
    connects: AtomicUsize,
    /// How `send_app` answers: one of the `SEND_*` values.
    send_mode: Arc<AtomicU8>,
    /// Makes `close` take a while, like a real graceful close.
    slow_close: Arc<AtomicBool>,
}

struct FakeSender {
    sent: mpsc::UnboundedSender<Value>,
    closed: Arc<AtomicBool>,
    closed_now: Arc<AtomicBool>,
    closed_immediate: Arc<AtomicBool>,
    send_mode: Arc<AtomicU8>,
    slow_close: Arc<AtomicBool>,
}

impl FakeSender {
    fn closing(&self) -> BoxFuture<'_, ()> {
        self.closed.store(true, Ordering::SeqCst);
        let slow = self.slow_close.load(Ordering::SeqCst);
        Box::pin(async move {
            if slow {
                tokio::time::sleep(Duration::from_secs(30)).await;
            }
        })
    }
}

impl AppSender for FakeSender {
    fn send_app(&self, body: Value) -> BoxFuture<'_, Result<(), SendAppError>> {
        Box::pin(async move {
            if self.closed.load(Ordering::SeqCst) {
                return Err(SendAppError::Closed);
            }
            match self.send_mode.load(Ordering::SeqCst) {
                SEND_NOT_CONNECTED => return Err(SendAppError::NotConnected),
                SEND_CLOSED => return Err(SendAppError::Closed),
                _ => {}
            }
            let _ = self.sent.send(body);
            Ok(())
        })
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        self.closing()
    }

    fn close_now(&self, reason: &str) -> BoxFuture<'_, ()> {
        assert_eq!(reason, STOPPED_REASON);
        self.closed_now.store(true, Ordering::SeqCst);
        self.closing()
    }

    fn close_immediate(&self, message: &str) -> BoxFuture<'_, ()> {
        assert_eq!(message, TAKEN_OVER_MESSAGE);
        self.closed_immediate.store(true, Ordering::SeqCst);
        self.closing()
    }
}

struct FakeEvents(mpsc::UnboundedReceiver<Event>);

impl EventSource for FakeEvents {
    fn recv(&mut self) -> BoxFuture<'_, Option<Event>> {
        Box::pin(self.0.recv())
    }
}

impl Connector for Fake {
    fn connect(&self) -> Result<TunnelClient, String> {
        self.connects.fetch_add(1, Ordering::SeqCst);
        // A fresh client is open again.
        self.closed.store(false, Ordering::SeqCst);
        let (tx, rx) = mpsc::unbounded_channel();
        *self.events.lock().unwrap() = Some(tx);
        Ok((
            Arc::new(FakeSender {
                sent: self.sent.clone(),
                closed: self.closed.clone(),
                closed_now: self.closed_now.clone(),
                closed_immediate: self.closed_immediate.clone(),
                send_mode: self.send_mode.clone(),
                slow_close: self.slow_close.clone(),
            }),
            Box::new(FakeEvents(rx)),
        ))
    }
}

struct Harness {
    h: EngineHandle,
    fake: Arc<Fake>,
    sent: mpsc::UnboundedReceiver<Value>,
}

fn http(name: &str, port: u16, enabled: bool) -> ServerConfig {
    ServerConfig {
        name: name.into(),
        target: Target::Http {
            url: format!("http://127.0.0.1:{port}/mcp").parse().unwrap(),
        },
        enabled,
    }
}

impl Harness {
    async fn new(servers: Vec<ServerConfig>) -> Self {
        let t = Self::spawn(servers, false);
        t.h.start().await.unwrap();
        assert_eq!(t.h.tunnel_state(), TunnelState::Dialing);
        t
    }

    /// Not started.
    fn spawn(servers: Vec<ServerConfig>, traffic_stopped: bool) -> Self {
        Self::spawn_with(servers, traffic_stopped, None)
    }

    fn spawn_with(
        servers: Vec<ServerConfig>,
        traffic_stopped: bool,
        processes: Option<ProcessManager>,
    ) -> Self {
        let (sent_tx, sent) = mpsc::unbounded_channel();
        let fake = Arc::new(Fake {
            events: Mutex::new(None),
            sent: sent_tx,
            closed: Arc::new(AtomicBool::new(false)),
            closed_now: Arc::new(AtomicBool::new(false)),
            closed_immediate: Arc::new(AtomicBool::new(false)),
            connects: AtomicUsize::new(0),
            send_mode: Arc::new(AtomicU8::new(SEND_OK)),
            slow_close: Arc::new(AtomicBool::new(false)),
        });
        let h = EngineHandle::spawn(EngineOptions {
            connector: fake.clone(),
            servers,
            relay: RelayConfig::default(),
            logs: LogBook::default(),
            traffic_stopped,
            processes,
        });
        Self { h, fake, sent }
    }

    fn connects(&self) -> usize {
        self.fake.connects.load(Ordering::SeqCst)
    }

    fn ev(&self, e: Event) {
        self.fake
            .events
            .lock()
            .unwrap()
            .as_ref()
            .expect("connected")
            .send(e)
            .unwrap();
    }

    fn connect(&self, id: u64, reconnect: bool) {
        self.ev(Event::Connected(
            Connected::new_for_test()
                .with_conn_id(ConnId::new_for_test(id))
                .with_reconnect(reconnect),
        ));
    }

    fn disconnect(&self, id: u64) {
        self.ev(Event::Disconnected(
            DisconnectReason::new_for_test()
                .with_conn_id(Some(ConnId::new_for_test(id)))
                .with_retry_in(Some(Duration::from_millis(500))),
        ));
    }

    fn drain(&self, id: u64, reason: DrainReason) {
        self.ev(Event::Drain(
            DrainNotice::new_for_test()
                .with_conn_id(ConnId::new_for_test(id))
                .with_reason(reason),
        ));
    }

    fn send_mode(&self, mode: u8) {
        self.fake.send_mode.store(mode, Ordering::SeqCst);
    }

    fn app(&self, id: u64, body: Value) {
        let Value::Object(map) = body else { panic!() };
        self.ev(Event::App(
            AppMessage::new_for_test()
                .with_conn_id(ConnId::new_for_test(id))
                .with_body(map),
        ));
    }

    async fn next_sent(&mut self) -> Value {
        self.next_sent_within(Duration::from_secs(5)).await
    }

    async fn next_sent_within(&mut self, limit: Duration) -> Value {
        tokio::time::timeout(limit, self.sent.recv())
            .await
            .unwrap_or_else(|_| panic!("a message within {limit:?}"))
            .unwrap()
    }

    /// The next `n` messages, each an `op` for one service: their names.
    async fn sent_names(&mut self, op: &str, n: usize) -> Vec<String> {
        self.sent_names_within(op, n, Duration::from_secs(5)).await
    }

    async fn sent_names_within(&mut self, op: &str, n: usize, limit: Duration) -> Vec<String> {
        let mut out = Vec::new();
        for _ in 0..n {
            out.push(name(&self.next_sent_within(limit).await, op));
        }
        out
    }

    fn assert_nothing_sent(&mut self) {
        assert!(self.sent.try_recv().is_err(), "unexpected message sent");
    }

    async fn wait(&self, pred: impl Fn(&EngineSnapshot) -> bool) -> EngineSnapshot {
        let mut rx = self.h.subscribe();
        let r = tokio::time::timeout(Duration::from_secs(5), rx.wait_for(|s| pred(s))).await;
        match r {
            Ok(Ok(s)) => s.clone(),
            _ => panic!(
                "condition not reached; last snapshot {:#?}",
                self.h.snapshot()
            ),
        }
    }

    fn state(&self, name: &str) -> ServerState {
        self.h
            .list()
            .into_iter()
            .find(|s| s.name == name)
            .unwrap()
            .state
    }

    /// Shuts down on connection `conn`, confirming the `n` unregisters it
    /// sends.
    async fn shutdown_confirming(&mut self, conn: u64, n: usize) {
        let h = self.h.clone();
        let done = tokio::spawn(async move { h.shutdown().await });
        for _ in 0..n {
            let svc = name(&self.next_sent().await, "unregister");
            self.app(conn, unregistered(json!([{"name": svc, "id": "srv"}])));
        }
        tokio::time::timeout(Duration::from_secs(5), done)
            .await
            .expect("shutdown within 5 s")
            .unwrap()
            .unwrap();
    }
}

/// The one service an `op` message names (MCPWARP.md §2.1: exactly one).
fn name(msg: &Value, op: &str) -> String {
    assert_eq!(msg["mcpwarp"]["v"], 1);
    assert_eq!(msg["mcpwarp"]["op"], op, "{msg}");
    let services = msg["mcpwarp"]["services"].as_array().unwrap();
    assert_eq!(services.len(), 1, "{msg}");
    services[0]["name"].as_str().unwrap().to_owned()
}

fn registered(services: Value, errors: Value) -> Value {
    json!({"mcpwarp":{"v":1,"op":"registered","services":services,"errors":errors}})
}

fn unregistered(services: Value) -> Value {
    json!({"mcpwarp":{"v":1,"op":"unregistered","services":services}})
}

fn overloaded() -> Value {
    json!({"mcpwarp":{"v":1,"op":"error","code":"OVERLOADED","message":"try again"}})
}

fn active(s: &EngineSnapshot, name: &str) -> bool {
    s.servers
        .iter()
        .any(|v| v.name == name && matches!(v.state, ServerState::Active { .. }))
}

#[tokio::test]
async fn registers_on_every_connected_keyed_on_conn_id() {
    let mut t = Harness::new(vec![
        http("echo", 3000, true),
        http("files", 3001, true),
        http("off", 3002, false),
    ])
    .await;
    assert_eq!(t.state("off"), ServerState::DisabledLocal);

    t.connect(1, false);
    let reg = t.next_sent().await;
    assert_eq!(
        reg.to_string(),
        r#"{"mcpwarp":{"v":1,"op":"register","services":[{"name":"echo","kind":"http"}]}}"#
    );
    assert_eq!(t.sent_names("register", 1).await, ["files"]);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;

    t.app(
        1,
        registered(
            json!([
                {"name":"echo","id":"srv_1","url":URL_ECHO,"created":true},
                {"name":"files","id":"srv_2","url":URL_FILES,"created":false},
            ]),
            json!([]),
        ),
    );
    let snap = t.wait(|s| active(s, "echo") && active(s, "files")).await;
    assert_eq!(
        snap.servers[0].state,
        ServerState::Active {
            id: "srv_1".into(),
            url: URL_ECHO.into()
        }
    );
    let route = t.h.routes().get("echo-alice.tunnel.mcpwarp.io").unwrap();
    assert_eq!(route.target.unwrap().as_str(), "http://127.0.0.1:3000/mcp");

    // A drain replacement is welcomed before the old connection ends.
    t.drain(1, DrainReason::Rollout);
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 2).await, ["echo", "files"]);
    t.disconnect(1);
    t.app(
        2,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO,"created":false}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;
    assert_eq!(t.h.tunnel_state(), TunnelState::Connected);
    assert!(t.h.logs("echo").iter().any(|l| l.line.contains(URL_ECHO)));

    // Losing the live connection backs off and resets server state.
    t.ev(Event::Disconnected(
        DisconnectReason::new_for_test()
            .with_conn_id(Some(ConnId::new_for_test(2)))
            .with_retry_in(Some(Duration::from_millis(1500))),
    ));
    let snap = t
        .wait(|s| matches!(s.tunnel, TunnelState::Backoff { .. }))
        .await;
    assert_eq!(
        snap.tunnel,
        TunnelState::Backoff {
            retry_in_ms: Some(1500),
            hint: None
        }
    );
    assert!(
        snap.servers[..2]
            .iter()
            .all(|s| s.state == ServerState::Pending)
    );
    // Routes survive reconnects: the public URL does not change.
    assert!(t.h.routes().get("echo-alice.tunnel.mcpwarp.io").is_some());

    t.connect(3, true);
    assert_eq!(t.sent_names("register", 2).await, ["echo", "files"]);
    t.assert_nothing_sent();
}

#[tokio::test]
async fn rejections_disable_and_enable() {
    let mut t = Harness::new(vec![http("echo", 3000, true), http("nouser", 3001, true)]).await;
    t.connect(1, false);
    t.sent_names("register", 2).await;
    t.app(1, registered(json!([]), json!([
        {"name":"echo","code":"SERVER_DISABLED","message":"server is disabled","id":"srv_1"},
        {"name":"nouser","code":"USERNAME_REQUIRED","message":"pick a username"},
    ])));
    t.wait(|s| s.servers.iter().all(|v| v.state != ServerState::Pending))
        .await;
    // The spec ignores SERVER_DISABLED's message; the UI says it plainly.
    assert_eq!(
        t.state("echo"),
        ServerState::DisabledRemote {
            reason: String::new()
        }
    );
    assert_eq!(
        t.state("nouser"),
        ServerState::Rejected {
            code: RegisterErrorCode::UsernameRequired,
            message: "pick a username".into()
        }
    );

    // The dashboard re-enables it: re-register just that one.
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"enable","id":"srv_1","name":"echo"}}),
    );
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO,"created":false}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;
    assert_eq!(
        t.h.routes()
            .get("echo-alice.tunnel.mcpwarp.io")
            .unwrap()
            .off,
        None
    );

    // Then disables it again: stop serving (503), keep the config.
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"disable","id":"srv_1","reason":"maintenance"}}),
    );
    let snap = t
        .wait(|s| matches!(s.servers[0].state, ServerState::DisabledRemote { .. }))
        .await;
    assert!(snap.servers[0].enabled);
    assert_eq!(
        snap.servers[0].state,
        ServerState::DisabledRemote {
            reason: "maintenance".into()
        }
    );
    assert_eq!(
        t.h.routes()
            .get("echo-alice.tunnel.mcpwarp.io")
            .unwrap()
            .off,
        Some(crate::relay::Off::Dashboard)
    );
}

#[tokio::test]
async fn local_add_remove_pause_resume() {
    let mut t = Harness::new(vec![]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.assert_nothing_sent();

    t.h.add(http("echo", 3000, true)).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    assert!(matches!(
        t.h.add(http("echo", 3001, true)).await,
        Err(EngineError::Duplicate(_))
    ));
    assert!(matches!(
        t.h.add(http("Bad_Name", 3001, true)).await,
        Err(EngineError::InvalidConfig(_))
    ));
    let unknown = ServerConfig {
        name: "pkg".into(),
        target: Target::Unknown(json!({"type": "package"})),
        enabled: true,
    };
    assert!(matches!(
        t.h.add(unknown).await,
        Err(EngineError::InvalidConfig(ConfigError::NeedsNewerVersion))
    ));
    t.h.add(http("later", 3002, false)).await.unwrap();
    t.assert_nothing_sent();

    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;

    t.h.set_enabled("echo", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    assert_eq!(t.state("echo"), ServerState::DisabledLocal);
    assert_eq!(
        t.h.routes()
            .get("echo-alice.tunnel.mcpwarp.io")
            .unwrap()
            .off,
        Some(crate::relay::Off::Paused)
    );
    t.h.set_enabled("echo", false).await.unwrap();
    t.assert_nothing_sent();

    t.h.set_enabled("echo", true).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    assert_eq!(t.state("echo"), ServerState::Pending);

    t.h.remove("echo").await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    assert!(t.h.routes().get("echo-alice.tunnel.mcpwarp.io").is_none());
    assert!(matches!(
        t.h.remove("echo").await,
        Err(EngineError::NotFound(_))
    ));
    assert_eq!(t.h.list().len(), 1);

    // A late `registered` while its unregister is still out: that
    // unregister releases it, nothing more is sent.
    let late = || {
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        )
    };
    t.app(1, late());
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.assert_nothing_sent();
    // Once that is confirmed, a late `registered` for a server that is
    // gone gets its own unregister.
    t.app(1, unregistered(json!([{"name":"echo","id":"srv_1"}])));
    t.app(1, late());
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    assert!(t.h.routes().get("echo-alice.tunnel.mcpwarp.io").is_none());
}

#[tokio::test(start_paused = true)]
async fn overloaded_resends_only_the_outstanding_message() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.app(1, overloaded());
    // Nothing to observe in the snapshot, so give the engine a moment.
    tokio::time::sleep(Duration::from_millis(10)).await;
    // No global pause: a new server registers at once.
    let started = Instant::now();
    t.h.add(http("files", 3001, true)).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["files"]);
    assert!(started.elapsed() < Duration::from_millis(100));
    // The register that was in flight goes again, once, after the pause.
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    assert!(started.elapsed() >= Duration::from_millis(900));
    tokio::time::sleep(Duration::from_secs(5)).await;
    t.assert_nothing_sent();

    // An unregister in flight is re-sent the same way.
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO},
                   {"name":"files","id":"srv_2","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo") && active(s, "files")).await;
    t.h.remove("echo").await.unwrap();
    t.h.set_enabled("files", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 2).await, ["echo", "files"]);
    t.app(1, overloaded());
    let started = Instant::now();
    assert_eq!(t.sent_names("unregister", 2).await, ["echo", "files"]);
    assert!(started.elapsed() >= Duration::from_millis(900));
    tokio::time::sleep(Duration::from_secs(5)).await;
    t.assert_nothing_sent();
}

#[tokio::test]
async fn unsupported_version_is_fatal() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"error","code":"UNSUPPORTED_VERSION","message":"want 2"}}),
    );
    let snap = t
        .wait(|s| matches!(s.tunnel, TunnelState::Closed { .. }))
        .await;
    assert_eq!(
        snap.tunnel,
        TunnelState::Closed {
            fatal: true,
            hint: Some(TunnelHint::UnsupportedVersion {
                message: "want 2".into()
            })
        }
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while !t.fake.closed.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(t.state("echo"), ServerState::Pending);
    // Start again makes a fresh client.
    t.h.start().await.unwrap();
    assert_eq!(t.fake.connects.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn fatal_auth_disconnect_signs_out() {
    let t = Harness::new(vec![]).await;
    t.ev(Event::Disconnected(
        DisconnectReason::new_for_test()
            .with_conn_id(None)
            .with_phase(Phase::Dial)
            .with_fatal(true)
            .with_cause(Some(Arc::new(TokenError::fatal("signed out")))),
    ));
    t.wait(|s| s.tunnel == TunnelState::SignedOut).await;
    // The client then finishes; the state stays SignedOut.
    *t.fake.events.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(t.h.tunnel_state(), TunnelState::SignedOut);
}

#[tokio::test]
async fn redials_are_consumed_without_changing_the_state() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.disconnect(1);
    let mut rx = t.h.subscribe();
    t.wait(|s| matches!(s.tunnel, TunnelState::Backoff { .. }))
        .await;
    rx.borrow_and_update();
    for cause in [
        RedialCause::Failure,
        RedialCause::Drain,
        RedialCause::TokenRefresh,
    ] {
        t.ev(Event::Redial(
            RedialNotice::new_for_test()
                .with_attempt(2)
                .with_delay(Duration::from_millis(500))
                .with_cause(cause),
        ));
    }
    // Events are handled in order: once the Connected behind them lands,
    // the redials were read, and none of them published a change.
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    rx.changed().await.unwrap();
    assert_eq!(rx.borrow_and_update().tunnel, TunnelState::Connected);
}

#[tokio::test]
async fn streams_are_relayed() {
    let t = Harness::new(vec![]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    let (stream, peer) = Stream::new_in_memory(3);
    peer.write(b"GET /mcp HTTP/1.1\r\nHost: nobody.tunnel.mcpwarp.io\r\n\r\n")
        .unwrap();
    peer.close();
    t.ev(Event::Stream(stream));
    let mut peer = peer;
    let raw = tokio::time::timeout(Duration::from_secs(5), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 404 "), "{text}");
    assert!(text.ends_with(r#"{"error":"not_found"}"#), "{text}");
}

#[tokio::test]
async fn stop_returns_to_idle() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.h.stop().await.unwrap();
    let snap = t.wait(|s| s.tunnel == TunnelState::Idle).await;
    assert_eq!(snap.servers[0].state, ServerState::Pending);
    // Adding while stopped sends nothing.
    t.h.add(http("files", 3001, true)).await.unwrap();
    t.assert_nothing_sent();
}

#[tokio::test]
async fn shutdown_waits_for_unregistered_then_closes() {
    let mut t = Harness::new(vec![
        http("echo", 3000, true),
        http("off", 3001, false),
        http("files", 3002, true),
    ])
    .await;
    t.connect(1, false);
    t.sent_names("register", 2).await;
    let h = t.h.clone();
    let done = tokio::spawn(async move { h.shutdown().await });
    assert_eq!(t.sent_names("unregister", 2).await, ["echo", "files"]);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(
        !t.fake.closed.load(Ordering::SeqCst),
        "waits for the tunnel to confirm"
    );
    t.app(1, unregistered(json!([{"name":"echo","id":"srv_1"}])));
    t.app(1, unregistered(json!([{"name":"files","id":"srv_2"}])));
    tokio::time::timeout(Duration::from_secs(5), done)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert!(t.fake.closed.load(Ordering::SeqCst));
    assert_eq!(t.h.tunnel_state(), TunnelState::Idle);
    assert_eq!(t.h.list().len(), 3, "servers stay configured");
}

#[tokio::test(start_paused = true)]
async fn shutdown_gives_up_waiting_after_the_unregister_budget() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    let started = Instant::now();
    let h = t.h.clone();
    let done = tokio::spawn(async move { h.shutdown().await });
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    done.await.unwrap().unwrap();
    assert!(started.elapsed() >= UNREGISTER_BUDGET);
    assert!(started.elapsed() < UNREGISTER_BUDGET + Duration::from_secs(1));
    assert!(t.fake.closed.load(Ordering::SeqCst));
}

#[tokio::test(start_paused = true)]
async fn shutdown_waits_for_a_slow_close_within_its_budget() {
    let t = Harness::new(vec![]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.fake.slow_close.store(true, Ordering::SeqCst);
    let started = Instant::now();
    let h = t.h.clone();
    let done = tokio::spawn(async move { h.shutdown().await });
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(!done.is_finished(), "waits for the close");
    assert!(t.fake.closed.load(Ordering::SeqCst));
    done.await.unwrap().unwrap();
    assert!(started.elapsed() >= SHUTDOWN_CLOSE_BUDGET);
    assert!(started.elapsed() < SHUTDOWN_BUDGET);
}

#[tokio::test]
async fn command_replies_follow_the_snapshot() {
    let t = Harness::new(vec![]).await;
    for i in 0..20 {
        let name = format!("s{i}");
        t.h.add(http(&name, 3000, true)).await.unwrap();
        assert!(
            t.h.list().iter().any(|s| s.name == name),
            "{name} missing right after add"
        );
        t.h.set_enabled(&name, false).await.unwrap();
        assert_eq!(t.state(&name), ServerState::DisabledLocal);
        t.h.remove(&name).await.unwrap();
        assert!(t.h.list().iter().all(|s| s.name != name));
    }
    t.h.stop().await.unwrap();
    assert_eq!(t.h.tunnel_state(), TunnelState::Idle);
}

#[tokio::test]
async fn retry_re_registers_rejected_servers() {
    let mut t = Harness::new(vec![
        http("nouser", 3000, true),
        http("quota", 3001, true),
        http("echo", 3002, true),
    ])
    .await;

    // Not connected yet: a no-op, but unknown names are still an error.
    t.h.retry_rejected().await.unwrap();
    assert!(matches!(
        t.h.retry("ghost").await,
        Err(EngineError::NotFound(_))
    ));

    t.connect(1, false);
    t.sent_names("register", 3).await;
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_3","url":URL_ECHO}]),
            json!([
                {"name":"nouser","code":"USERNAME_REQUIRED","message":"pick a username"},
                {"name":"quota","code":"QUOTA_EXCEEDED","message":"limit"},
            ]),
        ),
    );
    t.wait(|s| s.servers.iter().all(|v| v.state != ServerState::Pending))
        .await;

    // One server: just that one, and it goes back to Pending.
    t.h.retry("nouser").await.unwrap();
    assert_eq!(t.state("nouser"), ServerState::Pending);
    assert_eq!(t.sent_names("register", 1).await, ["nouser"]);
    assert!(t.h.logs("nouser").iter().any(|l| l.line == "Trying again"));

    // Retrying a server that isn't rejected sends nothing.
    t.h.retry("echo").await.unwrap();
    t.h.retry("nouser").await.unwrap();
    t.assert_nothing_sent();
    assert!(active(&t.h.snapshot(), "echo"));

    // Every rejected server goes again, one message each.
    t.app(
        1,
        registered(
            json!([]),
            json!([{"name":"nouser","code":"USERNAME_REQUIRED","message":"pick a username"}]),
        ),
    );
    t.wait(|s| s.servers[0].state != ServerState::Pending).await;
    t.h.retry_rejected().await.unwrap();
    assert_eq!(t.sent_names("register", 2).await, ["nouser", "quota"]);
    t.assert_nothing_sent();
    t.app(1, registered(
        json!([{"name":"nouser","id":"srv_1","url":"https://nouser-alice.tunnel.mcpwarp.io/mcp"},
               {"name":"quota","id":"srv_2","url":URL_FILES}]),
        json!([]),
    ));
    t.wait(|s| active(s, "nouser") && active(s, "quota")).await;

    // Paused servers are never retried.
    t.h.set_enabled("quota", false).await.unwrap();
    t.next_sent().await;
    t.h.retry_rejected().await.unwrap();
    t.assert_nothing_sent();
}

#[tokio::test(start_paused = true)]
async fn start_after_shutdown_is_ignored() {
    let t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.h.shutdown().await.unwrap();
    assert_eq!(t.fake.connects.load(Ordering::SeqCst), 1);
    t.h.start().await.unwrap();
    assert_eq!(t.fake.connects.load(Ordering::SeqCst), 1);
    assert_eq!(t.h.tunnel_state(), TunnelState::Idle);
}

#[tokio::test]
async fn failed_sends_are_dropped_until_the_next_connected() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);

    t.send_mode(SEND_NOT_CONNECTED);
    t.h.add(http("files", 3001, true)).await.unwrap();
    t.send_mode(SEND_CLOSED);
    t.h.set_enabled("echo", false).await.unwrap();
    t.send_mode(SEND_OK);
    t.assert_nothing_sent();
    assert_eq!(t.state("files"), ServerState::Pending);
    assert_eq!(t.state("echo"), ServerState::DisabledLocal);

    // Nothing that failed is replayed on the same connection...
    t.h.add(http("db", 3002, true)).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["db"]);
    t.assert_nothing_sent();
    // ...the next Connected registers every enabled server.
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 2).await, ["files", "db"]);
    t.assert_nothing_sent();
}

#[tokio::test]
async fn unregister_overtaking_register_re_registers() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    let echo = || {
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        )
    };
    t.app(1, echo());
    t.wait(|s| active(s, "echo")).await;

    t.h.set_enabled("echo", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    t.h.set_enabled("echo", true).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    // The tunnel ran the register first and the unregister second.
    t.app(1, echo());
    t.app(1, unregistered(json!([{"name":"echo","id":"srv_1"}])));
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.wait(|s| s.servers[0].state == ServerState::Pending).await;
    t.app(1, echo());
    t.wait(|s| active(s, "echo")).await;

    // For a paused server it is just the confirmation.
    t.h.set_enabled("echo", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    t.app(1, unregistered(json!([{"name":"echo","id":"srv_1"}])));
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.assert_nothing_sent();
    assert_eq!(t.state("echo"), ServerState::DisabledLocal);
}

#[tokio::test(start_paused = true)]
async fn transient_rejections_back_off_and_never_stick() {
    let mut t = Harness::new(vec![
        http("echo", 3000, true),
        http("files", 3001, true),
        http("nouser", 3002, true),
    ])
    .await;
    t.connect(1, false);
    t.sent_names("register", 3).await;
    let errors = || {
        registered(
            json!([]),
            json!([
                {"name":"echo","code":"INTERNAL","message":"could not record server presence; retry"},
                {"name":"files","code":"NO_RESPONDERS","message":"no responders"},
            ]),
        )
    };
    t.app(
        1,
        registered(
            json!([]),
            json!([
                {"name":"echo","code":"INTERNAL","message":"could not record server presence; retry"},
                {"name":"files","code":"NO_RESPONDERS","message":"no responders"},
                {"name":"nouser","code":"USERNAME_REQUIRED","message":"pick a username"},
            ]),
        ),
    );
    // MCPWARP.md §3.2: 1 s, 2 s, 4 s … capped at 30 s, for as long as it takes.
    let minute = Duration::from_secs(60);
    for wait_ms in [1000, 2000, 4000, 8000, 16000, 30000, 30000] {
        let started = Instant::now();
        assert_eq!(
            t.sent_names_within("register", 2, minute).await,
            ["echo", "files"]
        );
        assert!(started.elapsed() >= Duration::from_millis(wait_ms - 100));
        assert!(started.elapsed() < Duration::from_millis(wait_ms + 100));
        assert_eq!(t.state("echo"), ServerState::Pending);
        assert_eq!(t.state("files"), ServerState::Pending);
        t.app(1, errors());
    }
    assert!(
        t.h.logs("files").iter().any(
            |l| l.line == "Could not go online (NO_RESPONDERS: no responders); retrying in 1 s"
        )
    );
    assert!(matches!(t.state("nouser"), ServerState::Rejected { .. }));

    // A reconnect registers everything at once; the backoff carries over.
    t.connect(2, true);
    assert_eq!(
        t.sent_names("register", 3).await,
        ["echo", "files", "nouser"]
    );
    t.app(2, errors());
    let started = Instant::now();
    assert_eq!(
        t.sent_names_within("register", 2, minute).await,
        ["echo", "files"]
    );
    assert!(started.elapsed() >= Duration::from_millis(29_900));
}

#[tokio::test(start_paused = true)]
async fn unknown_codes_are_refusals() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([]),
            json!([{"name":"echo","code":"RATE_LIMITED","message":"slow down"}]),
        ),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    assert_eq!(
        t.state("echo"),
        ServerState::Rejected {
            code: RegisterErrorCode::Other("RATE_LIMITED".into()),
            message: "slow down".into()
        }
    );
    assert!(
        t.h.logs("echo")
            .iter()
            .any(|l| l.line == "Rejected: slow down")
    );
    tokio::time::sleep(Duration::from_secs(60)).await;
    t.assert_nothing_sent();
}

#[tokio::test]
async fn a_refusal_after_registering_ends_that_server_only() {
    let mut t = Harness::new(vec![http("echo", 3000, true), http("files", 3001, true)]).await;
    t.connect(1, false);
    t.sent_names("register", 2).await;
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO},
                   {"name":"files","id":"srv_2","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo") && active(s, "files")).await;
    // The dashboard enables it while the quota is gone: refused now.
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"enable","id":"srv_1","name":"echo"}}),
    );
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.app(
        1,
        registered(
            json!([]),
            json!([{"name":"echo","code":"QUOTA_EXCEEDED","message":"limit"}]),
        ),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    assert!(t.h.routes().get("echo-alice.tunnel.mcpwarp.io").is_none());
    assert!(active(&t.h.snapshot(), "files"));
    assert!(!t.fake.closed.load(Ordering::SeqCst));
}

#[tokio::test]
async fn a_conflict_takes_one_server_over_and_keeps_the_others() {
    let mut t = Harness::new(vec![http("echo", 3000, true), http("files", 3001, true)]).await;
    t.connect(1, false);
    t.sent_names("register", 2).await;
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO},
                   {"name":"files","id":"srv_2","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo") && active(s, "files")).await;

    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"conflict","id":"srv_1","name":"echo","reason":"taken_over"}}),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    let ServerState::Rejected { code, .. } = t.state("echo") else {
        unreachable!()
    };
    assert_eq!(code.as_str(), TAKEN_OVER);
    // Its streams are reset from now on, not answered 404.
    assert!(
        t.h.routes()
            .get("echo-alice.tunnel.mcpwarp.io")
            .unwrap()
            .taken_over
    );
    assert!(
        !t.h.routes()
            .get("files-alice.tunnel.mcpwarp.io")
            .unwrap()
            .taken_over
    );
    assert!(active(&t.h.snapshot(), "files"));
    assert!(
        !t.fake.closed.load(Ordering::SeqCst),
        "the connection stays up for the others"
    );
    // No unregister after a take-over (MCPWARP.md §3.3).
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.assert_nothing_sent();

    // Sticky: no ping-pong. Retrying every rejected server (what a window
    // focus does) leaves it alone, and so does a reconnect...
    t.h.retry_rejected().await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.assert_nothing_sent();
    assert!(
        matches!(t.state("echo"), ServerState::Rejected { code, .. } if code.as_str() == TAKEN_OVER)
    );
    t.disconnect(1);
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 1).await, ["files"]);
    t.assert_nothing_sent();
    // ...until the user asks for it back.
    t.h.retry("echo").await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    assert_eq!(t.state("echo"), ServerState::Pending);
    t.app(
        2,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;
    assert!(
        !t.h.routes()
            .get("echo-alice.tunnel.mcpwarp.io")
            .unwrap()
            .taken_over
    );
}

/// The edge sends `disable` to every connection of the owner, so one that
/// arrives before `registered` may name another service: only the server
/// whose `registered` carries that id is disabled.
#[tokio::test]
async fn a_disable_before_registered_disables_only_the_server_it_names() {
    let mut t = Harness::new(vec![http("echo", 3000, true), http("files", 3001, true)]).await;
    t.connect(1, false);
    assert_eq!(t.sent_names("register", 2).await, ["echo", "files"]);
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"disable","id":"srv_2","reason":"maintenance"}}),
    );
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO},
                   {"name":"files","id":"srv_2","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| {
        active(s, "echo") && matches!(s.servers[1].state, ServerState::DisabledRemote { .. })
    })
    .await;
    assert_eq!(
        t.state("files"),
        ServerState::DisabledRemote {
            reason: "maintenance".into()
        }
    );
    let routes = t.h.routes();
    assert_eq!(
        routes.get("echo-alice.tunnel.mcpwarp.io").unwrap().off,
        None
    );
    assert_eq!(
        routes.get("files-alice.tunnel.mcpwarp.io").unwrap().off,
        Some(crate::relay::Off::Dashboard)
    );
}

/// The engine welcomes a session made on an already-live connection
/// itself: add, resume, re-add and Try again all register at once.
#[tokio::test]
async fn every_session_made_while_connected_registers_at_once() {
    let mut t = Harness::new(vec![]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;

    t.h.add(http("echo", 3000, true)).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);

    t.h.set_enabled("echo", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    t.h.set_enabled("echo", true).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);

    t.h.remove("echo").await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
    t.h.add(http("echo", 3000, true)).await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);

    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"conflict","id":"srv_1","name":"echo"}}),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    t.h.retry("echo").await.unwrap();
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.assert_nothing_sent();
}

#[tokio::test]
async fn try_again_on_a_taken_over_server_while_offline_waits_for_the_welcome() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        json!({"mcpwarp":{"v":1,"op":"conflict","id":"srv_1","name":"echo"}}),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    t.disconnect(1);
    t.wait(|s| matches!(s.tunnel, TunnelState::Backoff { .. }))
        .await;
    t.h.retry("echo").await.unwrap();
    assert_eq!(t.state("echo"), ServerState::Pending);
    t.assert_nothing_sent();
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
}

#[tokio::test]
async fn a_session_made_during_a_drain_ignores_the_old_connections_end() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([]),
            json!([{"name":"echo","code":"QUOTA_EXCEEDED","message":"limit"}]),
        ),
    );
    t.wait(|s| matches!(s.servers[0].state, ServerState::Rejected { .. }))
        .await;
    // The rejected server gets a fresh session on the replacement, which
    // never saw connection 1 drain.
    t.drain(1, DrainReason::Rollout);
    t.connect(2, true);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.app(
        2,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;
    t.disconnect(1);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(active(&t.h.snapshot(), "echo"));
    // Still registered on 2 as far as it knows: a pause unregisters.
    t.h.set_enabled("echo", false).await.unwrap();
    assert_eq!(t.sent_names("unregister", 1).await, ["echo"]);
}

#[tokio::test]
async fn a_replaced_drain_takes_the_connection_over() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;

    t.drain(1, DrainReason::Replaced);
    let snap = t
        .wait(|s| matches!(s.tunnel, TunnelState::Closed { .. }))
        .await;
    assert_eq!(
        snap.tunnel,
        TunnelState::Closed {
            fatal: false,
            hint: Some(TunnelHint::Error {
                message: TAKEN_OVER_HINT.into()
            })
        }
    );
    assert_eq!(snap.servers[0].state, ServerState::Pending);
    assert!(
        until(Duration::from_secs(5), || t
            .fake
            .closed_immediate
            .load(Ordering::SeqCst))
        .await
    );
    assert!(!t.fake.closed_now.load(Ordering::SeqCst));
    tokio::time::sleep(Duration::from_millis(50)).await;
    t.assert_nothing_sent();

    // Reconnect is the user's call, and starts from scratch.
    t.h.start().await.unwrap();
    assert_eq!(t.connects(), 2);
    t.connect(2, false);
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
}

#[tokio::test]
async fn late_app_from_a_closed_connection_is_ignored() {
    let mut t = Harness::new(vec![http("echo", 3000, true), http("files", 3001, true)]).await;
    t.connect(1, false);
    t.sent_names("register", 2).await;
    t.drain(1, DrainReason::Rollout);
    t.connect(2, true);
    t.sent_names("register", 2).await;
    t.disconnect(1);
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.app(
        2,
        registered(
            json!([{"name":"files","id":"srv_2","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "files")).await;
    assert_eq!(t.state("echo"), ServerState::Pending);
    assert!(t.h.routes().get("echo-alice.tunnel.mcpwarp.io").is_none());
}

#[tokio::test]
async fn losing_the_newest_connection_falls_back_to_a_draining_one() {
    let mut t = Harness::new(vec![]).await;
    t.connect(1, false);
    t.connect(2, true);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.disconnect(2);
    // Still connected through 1: a stale `registered` gets its unregister.
    t.app(
        1,
        registered(
            json!([{"name":"ghost","id":"srv_9","url":URL_ECHO}]),
            json!([]),
        ),
    );
    assert_eq!(t.sent_names("unregister", 1).await, ["ghost"]);
    assert_eq!(t.h.tunnel_state(), TunnelState::Connected);
    t.disconnect(1);
    t.wait(|s| matches!(s.tunnel, TunnelState::Backoff { .. }))
        .await;
}

#[tokio::test]
async fn closing_refuses_new_streams() {
    let t = Harness::new(vec![]).await;
    t.fake.slow_close.store(true, Ordering::SeqCst);
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.h.stop().await.unwrap();
    let (stream, mut peer) = Stream::new_in_memory(3);
    t.ev(Event::Stream(stream));
    let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .expect("the stream was answered while the client closes");
    assert!(matches!(ev, Some(PeerEvent::Reset { .. })), "{ev:?}");
}

#[tokio::test]
async fn stopped_traffic_blocks_redial_and_start_re_registers() {
    let mut t = Harness::new(vec![
        http("echo", 3000, true),
        http("off", 3001, false),
        http("files", 3002, true),
    ])
    .await;
    t.connect(1, false);
    assert_eq!(t.sent_names("register", 2).await, ["echo", "files"]);
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;

    t.h.set_traffic_stopped(true).await.unwrap();
    let snap = t.h.snapshot();
    assert_eq!(snap.tunnel, TunnelState::Stopped);
    assert!(
        t.fake.closed_now.load(Ordering::SeqCst),
        "closed without a drain"
    );
    assert_eq!(snap.servers.len(), 3, "servers stay configured");
    assert!(snap.servers[0].enabled && !snap.servers[1].enabled && snap.servers[2].enabled);
    assert_eq!(snap.servers[0].state, ServerState::Pending);
    t.assert_nothing_sent();

    // Every redial path goes through start or stop + start.
    t.h.start().await.unwrap();
    t.h.stop().await.unwrap();
    t.h.start().await.unwrap();
    t.h.retry_rejected().await.unwrap();
    assert_eq!(t.connects(), 1);
    assert_eq!(t.h.tunnel_state(), TunnelState::Stopped);
    // Changes while stopped are kept for the next start, not sent.
    t.h.add(http("db", 3003, true)).await.unwrap();
    t.assert_nothing_sent();

    t.h.set_traffic_stopped(false).await.unwrap();
    assert_eq!(t.h.tunnel_state(), TunnelState::Idle);
    assert_eq!(t.connects(), 1, "lifting the block does not dial by itself");
    t.h.start().await.unwrap();
    assert_eq!(t.connects(), 2);
    assert_eq!(t.h.tunnel_state(), TunnelState::Dialing);
    t.connect(2, false);
    assert_eq!(t.sent_names("register", 3).await, ["echo", "files", "db"]);
}

#[tokio::test]
async fn a_late_connected_after_stopping_registers_nothing() {
    let mut t = Harness::new(vec![http("echo", 3000, true)]).await;
    // Keeps the stopped client's event channel open while it closes.
    t.fake.slow_close.store(true, Ordering::SeqCst);
    t.h.set_traffic_stopped(true).await.unwrap();
    t.connect(1, false);
    let (stream, mut peer) = Stream::new_in_memory(3);
    t.ev(Event::Stream(stream));
    let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .expect("the stream was answered while the client closes");
    assert!(matches!(ev, Some(PeerEvent::Reset { .. })), "{ev:?}");
    t.assert_nothing_sent();
    assert_eq!(t.h.tunnel_state(), TunnelState::Stopped);
    assert_eq!(t.connects(), 1);
}

#[tokio::test]
async fn engine_can_start_with_traffic_stopped() {
    let t = Harness::spawn(vec![http("echo", 3000, true)], true);
    assert_eq!(t.h.tunnel_state(), TunnelState::Stopped);
    t.h.start().await.unwrap();
    assert_eq!(t.connects(), 0);
    t.h.shutdown().await.unwrap();
    assert_eq!(t.h.tunnel_state(), TunnelState::Stopped);
}

#[tokio::test]
async fn stopping_traffic_aborts_requests_in_flight() {
    // A local server that accepts and never answers: without the abort the
    // relay would wait for response headers for 30 s.
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted) = oneshot::channel();
    tokio::spawn(async move {
        let (sock, _) = listener.accept().await.unwrap();
        let _ = accepted_tx.send(());
        tokio::time::sleep(Duration::from_secs(60)).await;
        drop(sock);
    });

    let mut t = Harness::new(vec![http("echo", port, true)]).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([{"name":"echo","id":"srv_1","url":URL_ECHO}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "echo")).await;

    let (stream, mut peer) = Stream::new_in_memory(3);
    peer.write(b"GET /mcp HTTP/1.1\r\nHost: echo-alice.tunnel.mcpwarp.io\r\n\r\n")
        .unwrap();
    peer.close();
    t.ev(Event::Stream(stream));
    tokio::time::timeout(Duration::from_secs(5), accepted)
        .await
        .expect("the request reached the local server")
        .unwrap();

    t.h.set_traffic_stopped(true).await.unwrap();
    let ev = tokio::time::timeout(Duration::from_secs(5), peer.recv())
        .await
        .expect("the request was cut at once");
    assert!(matches!(ev, Some(PeerEvent::Reset { .. })), "{ev:?}");
}

#[test]
fn disconnect_classification() {
    let base = || DisconnectReason::new_for_test();
    assert_eq!(
        classify_disconnect(&base().with_fatal(true).with_ws_code(Some(4011))),
        TunnelState::SignedOut
    );
    assert_eq!(
        classify_disconnect(
            &base()
                .with_fatal(true)
                .with_http_status(Some(401))
                .with_phase(Phase::Dial)
        ),
        TunnelState::SignedOut
    );
    assert_eq!(
        classify_disconnect(&base().with_fatal(true).with_http_status(Some(403))),
        TunnelState::SignedOut
    );
    assert_eq!(
        classify_disconnect(
            &base()
                .with_ws_code(Some(4014))
                .with_close_reason(Some("CONNECTION_LIMIT: 3 agents max".into()))
                .with_retry_in(Some(Duration::from_secs(2)))
        ),
        TunnelState::Backoff {
            retry_in_ms: Some(2000),
            hint: Some(TunnelHint::ConnectionLimit {
                message: "3 agents max".into()
            })
        }
    );
    assert!(matches!(
        classify_disconnect(&base().with_fatal(true).with_ws_code(Some(4010))),
        TunnelState::Closed {
            fatal: true,
            hint: Some(TunnelHint::UnsupportedVersion { .. })
        }
    ));
    assert!(matches!(
        classify_disconnect(&base().with_fatal(true).with_message("boom".into())),
        TunnelState::Closed {
            fatal: true,
            hint: Some(TunnelHint::Error { .. })
        }
    ));
    assert_eq!(
        classify_disconnect(&base().with_retry_in(Some(Duration::from_millis(250)))),
        TunnelState::Backoff {
            retry_in_ms: Some(250),
            hint: None
        }
    );
    // Unavailable token errors are not sign-outs.
    assert!(matches!(
        classify_disconnect(
            &base()
                .with_phase(Phase::Dial)
                .with_cause(Some(Arc::new(TokenError::unavailable("offline"))))
                .with_retry_in(Some(Duration::from_secs(1)))
        ),
        TunnelState::Backoff { .. }
    ));
    assert_eq!(
        classify_disconnect(&base()),
        TunnelState::Closed {
            fatal: false,
            hint: None
        }
    );
}

fn stdio(name: &str, enabled: bool) -> ServerConfig {
    ServerConfig {
        name: name.into(),
        target: Target::Stdio {
            command: "fake".into(),
            args: vec![],
            env_keys: vec![],
            cwd: None,
            transport: Transport::Stdio,
        },
        enabled,
    }
}

fn web(name: &str) -> ServerConfig {
    let mut cfg = stdio(name, true);
    if let Some(t) = cfg.target.transport_mut() {
        *t = Transport::Http {
            port: None,
            path: None,
        };
    }
    cfg
}

fn process(s: &EngineSnapshot, name: &str) -> Option<ProcessState> {
    s.servers
        .iter()
        .find(|v| v.name == name)
        .and_then(|v| v.process.clone())
}

fn running(s: &EngineSnapshot, name: &str) -> Option<u32> {
    match process(s, name) {
        Some(ProcessState::Running { pid, .. }) => Some(pid),
        _ => None,
    }
}

fn quick_policy() -> RestartPolicy {
    RestartPolicy {
        running_after: Duration::from_millis(20),
        ..RestartPolicy::default()
    }
}

#[tokio::test]
async fn a_process_server_is_served_through_its_bridge_and_survives_an_engine_restart() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), quick_policy());
    let mut t = Harness::spawn_with(
        vec![stdio("files", true), http("echo", 3000, true)],
        false,
        Some(pm.clone()),
    );
    t.h.start().await.unwrap();
    let snap = t.wait(|s| running(s, "files").is_some()).await;
    assert_eq!(
        snap.servers[1].process, None,
        "HTTP servers have no process"
    );
    let pid = running(&snap, "files").unwrap();

    t.connect(1, false);
    let reg = t.next_sent().await;
    assert_eq!(name(&reg, "register"), "files");
    assert_eq!(reg["mcpwarp"]["services"][0]["kind"], "stdio");
    assert_eq!(t.sent_names("register", 1).await, ["echo"]);
    t.app(
        1,
        registered(
            json!([{"name":"files","id":"srv_1","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "files")).await;
    let bridge_url =
        t.h.routes()
            .get("files-alice.tunnel.mcpwarp.io")
            .unwrap()
            .target
            .unwrap();
    assert!(bridge_url.as_str().starts_with("http://127.0.0.1:"));
    assert!(bridge_url.path().ends_with("/mcp"));

    // A public POST reaches the child; SSE streams back with a session.
    let body = json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
    .to_string();
    let (stream, mut peer) = Stream::new_in_memory(3);
    peer.write(
        format!(
            "POST /mcp HTTP/1.1\r\nHost: files-alice.tunnel.mcpwarp.io\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    peer.close();
    t.ev(Event::Stream(stream));
    let raw = tokio::time::timeout(Duration::from_secs(5), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw);
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
    let lower = text.to_ascii_lowercase();
    assert!(lower.contains("mcp-session-id: "), "{text}");
    assert!(lower.contains("content-type: text/event-stream"), "{text}");
    assert!(text.contains("fake-mcp"), "{text}");

    // An endpoint change in Settings: a new engine, same servers, same child.
    t.shutdown_confirming(1, 2).await;
    let servers = t.h.list().iter().map(|s| s.config()).collect();
    let mut t2 = Harness::spawn_with(servers, false, Some(pm.clone()));
    t2.h.start().await.unwrap();
    let snap = t2.wait(|s| running(s, "files").is_some()).await;
    assert_eq!(running(&snap, "files"), Some(pid), "same child");
    assert_eq!(l.launches(), 1);
    t2.connect(1, false);
    t2.sent_names("register", 2).await;
    t2.app(
        1,
        registered(
            json!([{"name":"files","id":"srv_1","url":URL_FILES}]),
            json!([]),
        ),
    );
    t2.wait(|s| active(s, "files")).await;
    assert_eq!(
        t2.h.routes()
            .get("files-alice.tunnel.mcpwarp.io")
            .unwrap()
            .target
            .unwrap(),
        bridge_url
    );
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

#[tokio::test]
async fn pause_resume_remove_and_env_changes_start_and_stop_children() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), quick_policy());
    let mut t = Harness::spawn_with(vec![stdio("files", true)], false, Some(pm.clone()));
    t.h.start().await.unwrap();
    t.wait(|s| running(s, "files").is_some()).await;
    t.connect(1, false);
    t.next_sent().await;

    // Stop all traffic cuts the tunnel, not the children.
    t.h.set_traffic_stopped(true).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(l.live(), 1);
    assert!(running(&t.h.snapshot(), "files").is_some());
    t.h.set_traffic_stopped(false).await.unwrap();

    t.h.set_enabled("files", false).await.unwrap();
    assert_eq!(
        process(&t.h.snapshot(), "files"),
        Some(ProcessState::Stopped)
    );
    assert!(until(Duration::from_secs(5), || l.live() == 0).await);

    t.h.set_enabled("files", true).await.unwrap();
    assert!(
        until(Duration::from_secs(5), || l.live() == 1
            && l.launches() == 2)
        .await
    );
    t.wait(|s| running(s, "files").is_some()).await;

    // New env names: a new spec, so a new child.
    assert!(
        t.h.set_env_keys("files", vec!["TOKEN".into()])
            .await
            .unwrap()
    );
    assert!(
        until(Duration::from_secs(5), || l.live() == 1
            && l.launches() == 3)
        .await
    );
    assert!(
        !t.h.set_env_keys("files", vec!["TOKEN".into()])
            .await
            .unwrap()
    );
    assert!(matches!(
        t.h.set_env_keys("files", vec!["no-dash".into()]).await,
        Err(EngineError::InvalidConfig(ConfigError::InvalidEnvName(_)))
    ));
    assert_eq!(
        t.h.list()[0].config().target.env_keys(),
        ["TOKEN".to_owned()]
    );

    t.h.remove("files").await.unwrap();
    assert!(until(Duration::from_secs(5), || l.live() == 0).await);
    assert!(pm.states().is_empty());
    pm.shutdown().await;
}

#[tokio::test]
async fn the_public_url_answers_503_while_the_child_is_starting() {
    let dir = tempfile::tempdir().unwrap();
    // Never attaches a bridge: stays "starting" from the endpoint's view.
    let l = FakeLauncher::new(Act::Forever);
    let policy = RestartPolicy {
        running_after: Duration::from_secs(3600),
        ..RestartPolicy::default()
    };
    let pm = manager(l.clone(), dir.path(), policy);
    let mut t = Harness::spawn_with(vec![stdio("files", true)], false, Some(pm.clone()));
    // Enabled with no state yet, or the manager's first state: Starting.
    assert!(matches!(
        process(&t.h.snapshot(), "files"),
        Some(ProcessState::Starting)
    ));
    t.h.start().await.unwrap();
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([{"name":"files","id":"srv_1","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "files")).await;
    assert_eq!(
        process(&t.h.snapshot(), "files"),
        Some(ProcessState::Starting)
    );
    let (stream, mut peer) = Stream::new_in_memory(3);
    peer.write(
        b"POST /mcp HTTP/1.1\r\nHost: files-alice.tunnel.mcpwarp.io\r\nContent-Type: application/json\r\nContent-Length: 2\r\n\r\n{}",
    )
    .unwrap();
    peer.close();
    t.ev(Event::Stream(stream));
    let raw = tokio::time::timeout(Duration::from_secs(5), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    let text = String::from_utf8_lossy(&raw).to_ascii_lowercase();
    assert!(text.starts_with("http/1.1 503 "), "{text}");
    assert!(text.contains("retry-after: 1"), "{text}");
    assert!(text.contains("the server is starting."), "{text}");
    pm.shutdown().await;
}

/// A public `initialize` through the relay; the raw response.
async fn relay_initialize(t: &Harness, host: &str) -> String {
    let body = init().to_string();
    let (stream, mut peer) = Stream::new_in_memory(3);
    peer.write(
        format!(
            "POST /mcp HTTP/1.1\r\nHost: {host}\r\nContent-Type: application/json\r\nAccept: application/json, text/event-stream\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        )
        .as_bytes(),
    )
    .unwrap();
    peer.close();
    t.ev(Event::Stream(stream));
    let raw = tokio::time::timeout(Duration::from_secs(5), peer.read_to_end())
        .await
        .unwrap()
        .unwrap();
    String::from_utf8_lossy(&raw).into_owned()
}

/// A web server child is reached without a bridge, on its own port. It
/// dies, something else takes that port meanwhile: while it's down the
/// public URL answers 503 and never reaches the squatter, and the
/// restarted child gets another port, which the route follows.
#[tokio::test]
async fn a_web_server_childs_route_follows_it_across_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    // Room for a slow CI machine to take the port before the restart.
    let policy = RestartPolicy {
        backoff: vec![Duration::from_secs(3)],
        ..quick_policy()
    };
    let pm = manager(l.clone(), dir.path(), policy);
    let mut t = Harness::spawn_with(vec![web("files")], false, Some(pm.clone()));
    t.h.start().await.unwrap();
    t.wait(|s| running(s, "files").is_some()).await;
    t.connect(1, false);
    t.next_sent().await;
    t.app(
        1,
        registered(
            json!([{"name":"files","id":"srv_1","url":URL_FILES}]),
            json!([]),
        ),
    );
    t.wait(|s| active(s, "files")).await;
    let host = "files-alice.tunnel.mcpwarp.io";
    let first = t.h.routes().get(host).unwrap().target.unwrap();
    assert_eq!(
        (first.host_str(), first.path()),
        (Some("127.0.0.1"), "/mcp")
    );
    assert_eq!(pm.target("files"), Some(first.clone()));
    let text = relay_initialize(&t, host).await;
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(text.contains("fake-mcp"), "{text}");

    // It dies; while it waits to restart, another program takes its port.
    let pid = running(&t.h.snapshot(), "files").expect("running");
    let (_, sid, _) = post(&first, &init(), None).await;
    let die = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"exit","arguments":{"code":3}}});
    post(&first, &die, sid.as_deref()).await;
    t.wait(|s| matches!(process(s, "files"), Some(ProcessState::Restarting { .. })))
        .await;
    let port = first.port().unwrap();
    let mut squatter = None;
    assert!(
        until(Duration::from_millis(2500), || {
            squatter = std::net::TcpListener::bind(("127.0.0.1", port)).ok();
            squatter.is_some()
        })
        .await,
        "the dead child's port frees up"
    );
    let squatter = squatter.unwrap();
    squatter.set_nonblocking(true).unwrap();
    let route = t.h.routes().get(host).unwrap();
    assert_eq!(route.target, None);
    assert!(route.down.is_some());
    let text = relay_initialize(&t, host).await;
    assert!(text.starts_with("HTTP/1.1 503 "), "{text}");
    assert!(
        text.to_ascii_lowercase().contains("retry-after: "),
        "{text}"
    );
    assert!(
        squatter.accept().is_err(),
        "the public request never reached the program on the old port"
    );
    t.wait(|s| running(s, "files").is_some_and(|p| p != pid))
        .await;
    assert!(
        until(Duration::from_secs(5), || t
            .h
            .routes()
            .get(host)
            .and_then(|r| r.target)
            .is_some_and(|u| u.port() != Some(port)))
        .await,
        "the route moved off the taken port"
    );
    let moved = t.h.routes().get(host).unwrap().target.unwrap();
    assert_eq!(pm.target("files"), Some(moved.clone()));
    assert_eq!(moved.path(), "/mcp");
    let text = relay_initialize(&t, host).await;
    assert!(text.starts_with("HTTP/1.1 200 "), "{text}");
    assert!(text.contains("fake-mcp"), "{text}");
    drop(squatter);
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

/// A server that failed on a bad transport from disk starts once fixed,
/// and is registered then.
#[tokio::test]
async fn fixing_a_bad_transport_starts_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), quick_policy());
    let mut bad = web("files");
    if let Some(t) = bad.target.transport_mut() {
        *t = Transport::Http {
            port: Some(0),
            path: None,
        };
    }
    let mut t = Harness::spawn_with(vec![bad], false, Some(pm.clone()));
    t.h.start().await.unwrap();
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    assert!(matches!(t.state("files"), ServerState::Failed { .. }));
    assert_eq!(l.launches(), 0);
    let fixed = Transport::Http {
        port: None,
        path: None,
    };
    assert!(t.h.set_transport("files", fixed).await.unwrap());
    t.wait(|s| running(s, "files").is_some()).await;
    assert_eq!(t.sent_names("register", 1).await, ["files"]);
    pm.shutdown().await;
}

#[tokio::test]
async fn without_a_process_manager_a_command_server_fails_visibly() {
    let mut t = Harness::new(vec![stdio("files", true)]).await;
    t.connect(1, false);
    t.wait(|s| s.tunnel == TunnelState::Connected).await;
    t.assert_nothing_sent();
    assert_eq!(
        t.state("files"),
        ServerState::Failed {
            message: NO_PROCESSES.into()
        }
    );
}

#[test]
fn identity_is_the_sdks_with_the_product_integration() {
    let c = WsMixerConnector {
        url: "wss://connect.mcpwarp.io".into(),
        token: ws_mixer::Token::from("t"),
        app_version: "0.1.0".into(),
    };
    let id = c.identity().unwrap();
    let meta = id.hello_meta();
    assert_eq!(meta["client"], "sdk-rust");
    assert_eq!(meta["version"], ws_mixer_mcpwarp::VERSION);
    assert_eq!(meta["integration"], INTEGRATION);
    assert_eq!(id.runtime(), "mcpwarp-desktop/0.1.0");
    assert!(id.user_agent().contains("(mcpwarp-desktop/0.1.0 "));
    // One lowercase UUIDv4 for the product.
    assert!(ws_mixer_mcpwarp::is_valid_integration_id(INTEGRATION));
    assert_eq!(INTEGRATION, INTEGRATION.to_ascii_lowercase());
    assert_eq!(INTEGRATION.as_bytes()[14], b'4');
}
