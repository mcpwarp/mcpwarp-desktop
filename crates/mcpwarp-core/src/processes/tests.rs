use super::*;
use std::sync::atomic::{AtomicU32, AtomicUsize};

use serde_json::{Value, json};
use stdio_bridge::Bridge;
use stdio_bridge::testing::{FakeConfig, FakeEnd, FakeServer};

/// What one scripted child does.
#[derive(Clone, Debug)]
pub(crate) enum Act {
    /// Exits on its own after this long, with this code.
    Exit(Duration, i32),
    /// Runs until stopped.
    Forever,
    /// An in-process MCP server behind the real bridge; the `exit` tool
    /// kills it. Launched as a web server, it serves `/mcp` on `PORT`.
    Mcp,
    /// A web server: MCP at `path` on `port`, or on `PORT` when `None`
    /// (`Some` ignores `PORT` and says where it listens, as servers do).
    /// Launched as a stdio server it never answers and only says that.
    Web {
        path: &'static str,
        port: Option<u16>,
    },
    /// A web server that accepts connections on `PORT` and never answers.
    Hang,
    /// Launched as a web server, [`Act::Mcp`] that takes this long to stop,
    /// listening meanwhile, as a real graceful stop can.
    SlowStop(Duration),
    /// A plain web page on `PORT`: 200 HTML at `/`, no MCP anywhere.
    Html,
    /// The spawn fails.
    Fail(io::ErrorKind),
}

pub(crate) struct FakeLauncher {
    script: Mutex<VecDeque<Act>>,
    default: Act,
    pub(crate) launches: AtomicUsize,
    /// Children started and not yet exited or stopped.
    pub(crate) live: Arc<AtomicUsize>,
    pub(crate) specs: Mutex<Vec<LaunchSpec>>,
    /// Each stdio launch's event sink, to report what its bridge would.
    pub(crate) sinks: Mutex<Vec<EventSink>>,
    next_pid: AtomicU32,
}

impl FakeLauncher {
    pub(crate) fn new(default: Act) -> Arc<Self> {
        Arc::new(Self {
            script: Mutex::new(VecDeque::new()),
            default,
            launches: AtomicUsize::new(0),
            live: Arc::new(AtomicUsize::new(0)),
            specs: Mutex::new(Vec::new()),
            sinks: Mutex::new(Vec::new()),
            // Pids no OS hands out, so no pidfile is written for them.
            next_pid: AtomicU32::new(3_000_000_000),
        })
    }

    pub(crate) fn then(&self, acts: impl IntoIterator<Item = Act>) {
        self.script.lock().unwrap().extend(acts);
    }

    pub(crate) fn launches(&self) -> usize {
        self.launches.load(Ordering::SeqCst)
    }

    pub(crate) fn live(&self) -> usize {
        self.live.load(Ordering::SeqCst)
    }
}

struct FakeChild {
    pid: u32,
    started: Instant,
    act: Act,
    live: Arc<AtomicUsize>,
    mcp: Option<(Bridge, tokio::task::JoinHandle<FakeEnd>)>,
    /// A web server's listener, closed when the child ends.
    web: Option<tokio::task::JoinHandle<()>>,
    /// The other end of a stdio pipe nobody answers on.
    _silent: Option<tokio::io::DuplexStream>,
    gone: bool,
}

impl FakeChild {
    fn end(&mut self) {
        if let Some(w) = self.web.take() {
            w.abort();
        }
        if !std::mem::replace(&mut self.gone, true) {
            self.live.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Closes a web server's port before the exit is reported, as a real
    /// process's death does.
    async fn close_port(&mut self) {
        if let Some(w) = self.web.take() {
            w.abort();
            let _ = w.await;
            // A child another test forked while it was open has exec'd,
            // closing its copy.
            drop(
                stdio_bridge::FORK_LOCK
                    .read()
                    .unwrap_or_else(|e| e.into_inner()),
            );
        }
    }

    fn exit(&self, code: i32) -> stdio_bridge::Exit {
        stdio_bridge::Exit {
            code: Some(code),
            signal: None,
            uptime: self.started.elapsed(),
        }
    }
}

impl Drop for FakeChild {
    fn drop(&mut self) {
        self.end();
    }
}

impl RunningChild for FakeChild {
    fn pid(&self) -> u32 {
        self.pid
    }

    fn wait(&mut self) -> BoxFuture<'_, stdio_bridge::Exit> {
        Box::pin(async move {
            let code = match self.act.clone() {
                Act::Exit(d, code) => {
                    tokio::time::sleep_until(self.started + d).await;
                    code
                }
                Act::Mcp | Act::Web { .. } | Act::SlowStop(_) if self.mcp.is_some() => {
                    let (bridge, task) = self.mcp.as_mut().expect("an mcp child");
                    let end = task.await.unwrap_or(FakeEnd::Eof);
                    bridge.close();
                    match end {
                        FakeEnd::Exit(c) => c,
                        FakeEnd::Eof => 0,
                    }
                }
                Act::Mcp
                | Act::Web { .. }
                | Act::Hang
                | Act::Html
                | Act::SlowStop(_)
                | Act::Forever
                | Act::Fail(_) => std::future::pending().await,
            };
            self.close_port().await;
            self.end();
            self.exit(code)
        })
    }

    fn stop(mut self: Box<Self>) -> BoxFuture<'static, stdio_bridge::Exit> {
        Box::pin(async move {
            if let Act::SlowStop(d) = self.act {
                tokio::time::sleep(d).await;
            }
            if let Some((bridge, task)) = self.mcp.take() {
                bridge.close_input();
                let _ = task.await;
                bridge.close();
            }
            self.close_port().await;
            self.end();
            self.exit(0)
        })
    }
}

impl FakeLauncher {
    fn next_act(&self, spec: LaunchSpec) -> Act {
        self.launches.fetch_add(1, Ordering::SeqCst);
        self.specs.lock().unwrap().push(spec);
        self.script
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| self.default.clone())
    }

    fn child(
        &self,
        act: Act,
        mcp: Option<(Bridge, tokio::task::JoinHandle<FakeEnd>)>,
        web: Option<tokio::task::JoinHandle<()>>,
        silent: Option<tokio::io::DuplexStream>,
    ) -> Box<dyn RunningChild> {
        self.live.fetch_add(1, Ordering::SeqCst);
        Box::new(FakeChild {
            pid: self.next_pid.fetch_add(1, Ordering::SeqCst),
            started: Instant::now(),
            act,
            live: self.live.clone(),
            mcp,
            web,
            _silent: silent,
            gone: false,
        })
    }
}

/// The in-process MCP server behind a bridge, serving `path` on `listener`
/// like a package that is a web server.
pub(crate) fn fake_web_server(
    listener: tokio::net::TcpListener,
    path: &str,
) -> (
    (Bridge, tokio::task::JoinHandle<FakeEnd>),
    tokio::task::JoinHandle<()>,
) {
    let (rd, wr, task) = FakeServer::pipe(FakeConfig::default());
    let bridge = Bridge::new(
        rd,
        wr,
        stdio_bridge::BridgeConfig::default(),
        stdio_bridge::no_events(),
    );
    let b = bridge.clone();
    let web = tokio::spawn(stdio_bridge::testing::serve_http(
        listener,
        path.to_owned(),
        move |req| {
            let b = b.clone();
            async move { b.handle(req).await }
        },
    ));
    ((bridge, task), web)
}

impl Launcher for FakeLauncher {
    fn launch(
        &self,
        spec: LaunchSpec,
        endpoint: &Endpoint,
        events: EventSink,
    ) -> io::Result<Box<dyn RunningChild>> {
        let act = self.next_act(spec);
        self.sinks.lock().unwrap().push(events.clone());
        match act {
            Act::Fail(kind) => Err(io::Error::from(kind)),
            Act::Mcp => {
                let (rd, wr, task) = FakeServer::pipe(FakeConfig::default());
                let bridge = Bridge::new(rd, wr, endpoint.config().clone(), events);
                endpoint.attach(bridge.clone());
                Ok(self.child(act, Some((bridge, task)), None, None))
            }
            Act::Web { port, .. } => {
                // Talks HTTP, so it never answers on stdout.
                let (ours, theirs) = tokio::io::duplex(1024);
                let (rd, wr) = tokio::io::split(ours);
                let bridge = Bridge::new(rd, wr, endpoint.config().clone(), events.clone());
                endpoint.attach(bridge);
                events(stdio_bridge::BridgeEvent::Stderr(match port {
                    Some(p) => format!("Server listening on http://localhost:{p}"),
                    None => "Server listening".into(),
                }));
                Ok(self.child(act, None, None, Some(theirs)))
            }
            Act::Exit(..) | Act::Forever | Act::Hang | Act::Html | Act::SlowStop(_) => {
                Ok(self.child(act, None, None, None))
            }
        }
    }

    fn launch_web(&self, spec: LaunchSpec, events: EventSink) -> io::Result<Box<dyn RunningChild>> {
        let env_port = spec
            .env
            .iter()
            .find(|(k, _)| k == "PORT")
            .and_then(|(_, v)| v.parse::<u16>().ok());
        let act = self.next_act(spec);
        let (path, own) = match &act {
            Act::Fail(kind) => return Err(io::Error::from(*kind)),
            Act::Exit(..) | Act::Forever => return Ok(self.child(act, None, None, None)),
            Act::Mcp | Act::SlowStop(_) => ("/mcp", None),
            Act::Web { path, port } => (*path, *port),
            Act::Hang | Act::Html => ("/", None),
        };
        let Some(port) = own.or(env_port) else {
            return Ok(self.child(Act::Exit(Duration::ZERO, 2), None, None, None));
        };
        // In-process, unlike a real child's: no spawn may copy it.
        let bound = {
            let _no_fork = stdio_bridge::FORK_LOCK
                .read()
                .unwrap_or_else(|e| e.into_inner());
            std::net::TcpListener::bind(("127.0.0.1", port))
                .and_then(|l| l.set_nonblocking(true).map(|()| l))
                .and_then(tokio::net::TcpListener::from_std)
        };
        let Ok(listener) = bound else {
            // Port taken: it dies at once, as a real server would.
            events(stdio_bridge::BridgeEvent::Stderr(format!(
                "Error: listen EADDRINUSE 127.0.0.1:{port}"
            )));
            return Ok(self.child(Act::Exit(Duration::ZERO, 1), None, None, None));
        };
        if own.is_some() {
            events(stdio_bridge::BridgeEvent::Stderr(format!(
                "MCP server listening on http://127.0.0.1:{port}{path}"
            )));
        }
        match act {
            Act::Hang => {
                let web = tokio::spawn(async move {
                    let mut held = Vec::new();
                    while let Ok((sock, _)) = listener.accept().await {
                        held.push(sock);
                    }
                });
                Ok(self.child(act, None, Some(web), None))
            }
            Act::Html => {
                let web = tokio::spawn(stdio_bridge::testing::serve_http(
                    listener,
                    "/".into(),
                    |_| async {
                        http::Response::builder()
                            .header("content-type", "text/html")
                            .body(http_body_util::Full::new(bytes::Bytes::from_static(
                                b"<html><body>Welcome</body></html>",
                            )))
                            .unwrap()
                    },
                ));
                Ok(self.child(act, None, Some(web), None))
            }
            _ => {
                let (mcp, web) = fake_web_server(listener, path);
                Ok(self.child(act, Some(mcp), Some(web), None))
            }
        }
    }
}

pub(crate) fn manager(
    launcher: Arc<dyn Launcher>,
    dir: &std::path::Path,
    policy: RestartPolicy,
) -> ProcessManager {
    ProcessManager::new(
        launcher,
        Dirs {
            run: dir.join("run"),
            servers: dir.join("servers"),
            data: dir.join("data"),
            cache: dir.join("cache"),
        },
        Arc::new(MemorySecrets::default()),
        LogBook::default(),
    )
    .with_policy(policy)
}

pub(crate) fn spec(command: &str) -> RunSpec {
    RunSpec {
        command: command.into(),
        args: vec![],
        env_keys: vec![],
        cwd: None,
        package: None,
        transport: Transport::Stdio,
        mcp_version: VersionChoice::Automatic,
    }
}

pub(crate) fn web_spec(port: Option<u16>, path: Option<&str>) -> RunSpec {
    RunSpec {
        transport: Transport::Http {
            port,
            path: path.map(str::to_owned),
        },
        ..spec("srv")
    }
}

/// Polls `cond` for up to `limit` (virtual time when paused).
pub(crate) async fn until(limit: Duration, mut cond: impl FnMut() -> bool) -> bool {
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline {
        if cond() {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    cond()
}

fn state(pm: &ProcessManager, name: &str) -> Option<ProcessState> {
    pm.states().get(name).cloned()
}

fn restarting_delays(logs: &LogBook, name: &str) -> Vec<String> {
    logs.lines(name)
        .into_iter()
        .filter_map(|l| l.line.strip_prefix("Restarting in ").map(str::to_owned))
        .collect()
}

#[tokio::test]
async fn ensure_with_the_same_spec_is_a_no_op() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let a = pm.ensure("echo", spec("srv")).await.unwrap();
    assert!(a.as_str().starts_with("http://127.0.0.1:"));
    assert!(until(Duration::from_secs(5), || l.launches() == 1).await);
    let b = pm.ensure("echo", spec("srv")).await.unwrap();
    assert_eq!(a, b);
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(l.launches(), 1);

    // A config edit replaces the child.
    let c = pm.ensure("echo", spec("srv2")).await.unwrap();
    assert_ne!(a, c);
    assert!(
        until(Duration::from_secs(5), || l.launches() == 2
            && l.live() == 1)
        .await
    );
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

fn version(pm: &ProcessManager, name: &str) -> Option<McpVersion> {
    pm.subscribe_versions().borrow().get(name).copied()
}

/// A 2025 client's `initialize`, sent again until the child behind `url` is
/// there to take it.
async fn connect(url: &Url) {
    for _ in 0..500 {
        if post(url, &init(), None).await.0 == 200 {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    panic!("{url} never took an initialize");
}

#[tokio::test]
async fn a_bridged_childs_mcp_version_is_known_once_a_client_connects_until_it_stops() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let url = pm.ensure("echo", spec("srv")).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == 1).await);
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert_eq!(version(&pm, "echo"), None, "no client has come");
    connect(&url).await;
    assert!(
        until(Duration::from_secs(5), || version(&pm, "echo")
            == Some(McpVersion::V1))
        .await
    );
    drop(pm.stop("echo"));
    assert_eq!(version(&pm, "echo"), None);
    pm.shutdown().await;
}

#[tokio::test]
async fn the_mcp_version_setting_reaches_the_bridge_and_a_change_replaces_the_child() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let set_to = |mcp_version| RunSpec {
        mcp_version,
        ..spec("srv")
    };
    pm.ensure("echo", set_to(VersionChoice::V2)).await.unwrap();
    // The fake child speaks MCP v1 only, but the setting decides.
    assert!(
        until(Duration::from_secs(5), || version(&pm, "echo")
            == Some(McpVersion::V2))
        .await
    );
    pm.ensure("echo", set_to(VersionChoice::V2)).await.unwrap();
    assert_eq!(l.launches(), 1, "the same setting keeps the child");
    let url = pm
        .ensure("echo", set_to(VersionChoice::Automatic))
        .await
        .unwrap();
    connect(&url).await;
    assert!(
        until(Duration::from_secs(5), || l.launches() == 2
            && l.live() == 1
            && version(&pm, "echo") == Some(McpVersion::V1))
        .await
    );
    pm.shutdown().await;
}

#[test]
fn the_mcp_version_setting_is_in_the_spec_of_a_stdio_child_only() {
    type Make = fn(Transport, McpVersionSetting) -> Target;
    let stdio: Make = |transport, mcp_version| Target::Stdio {
        command: "node".into(),
        args: vec![],
        env_keys: vec![],
        cwd: None,
        transport,
        mcp_version,
    };
    let package: Make = |transport, mcp_version| Target::Package {
        registry: Registry::Npm,
        package: "x".into(),
        version: "1.0.0".into(),
        command: None,
        args: vec![],
        env_keys: vec![],
        cwd: None,
        transport,
        mcp_version,
    };
    let web = Transport::Http {
        port: None,
        path: None,
    };
    for target in [stdio, package] {
        let run = |transport: &Transport, s| RunSpec::from_target(&target(transport.clone(), s));
        let auto = run(&web, McpVersionSetting::Auto).unwrap();
        assert_eq!(auto.mcp_version, VersionChoice::Automatic);
        for s in [McpVersionSetting::V1, McpVersionSetting::V2] {
            assert_eq!(run(&web, s), Some(auto.clone()), "{s:?}");
        }
        assert_eq!(
            run(&Transport::Stdio, McpVersionSetting::V2)
                .unwrap()
                .mcp_version,
            VersionChoice::V2
        );
    }
}

#[tokio::test]
async fn a_config_edit_forgets_the_old_childs_mcp_version() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        RestartPolicy::default(),
    );
    connect(&pm.ensure("echo", spec("srv")).await.unwrap()).await;
    assert!(until(Duration::from_secs(5), || version(&pm, "echo").is_some()).await);
    let url = pm.ensure("echo", spec("srv2")).await.unwrap();
    assert_eq!(version(&pm, "echo"), None);
    // The new child's bridge says it again.
    connect(&url).await;
    assert!(
        until(Duration::from_secs(5), || version(&pm, "echo")
            == Some(McpVersion::V1))
        .await
    );
    pm.shutdown().await;
}

#[tokio::test]
async fn shutdown_forgets_every_mcp_version() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        RestartPolicy::default(),
    );
    for name in ["a", "b"] {
        connect(&pm.ensure(name, spec("srv")).await.unwrap()).await;
    }
    let versions = pm.subscribe_versions();
    assert!(until(Duration::from_secs(5), || versions.borrow().len() == 2).await);
    pm.shutdown().await;
    assert!(pm.subscribe_versions().borrow().is_empty());
}

#[tokio::test]
async fn an_exit_forgets_the_mcp_version_and_a_stale_launch_writes_none() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(
        FakeLauncher::new(Act::Forever),
        dir.path(),
        RestartPolicy::default(),
    );
    pm.ensure("echo", spec("srv")).await.unwrap();
    let current = generation(&pm, "echo");
    let run1 = pm.inner.events("echo", current, None);

    run1(BridgeEvent::Spawned { pid: 1 });
    run1(BridgeEvent::McpVersion(McpVersion::V1));
    assert_eq!(version(&pm, "echo"), Some(McpVersion::V1));
    run1(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), Some(McpVersion::V2), "a late flip");
    run1(BridgeEvent::McpVersion(McpVersion::NotV1));
    assert_eq!(version(&pm, "echo"), Some(McpVersion::NotV1));
    run1(exited());
    assert_eq!(version(&pm, "echo"), None, "an exit forgets it");

    let run2 = pm.inner.events("echo", current, None);
    run2(BridgeEvent::Spawned { pid: 2 });
    assert_eq!(version(&pm, "echo"), None, "a respawn starts unknown");

    // A replaced launch's bridge, still talking, writes nothing.
    let stale = pm.inner.events("echo", current - 1, None);
    stale(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), None);
    run2(BridgeEvent::McpVersion(McpVersion::V1));
    stale(exited());
    assert_eq!(version(&pm, "echo"), Some(McpVersion::V1), "nor clears");

    // Nor does a stopped one bring it back.
    drop(pm.stop("echo"));
    run2(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), None);
    pm.shutdown().await;
}

fn exited() -> BridgeEvent {
    BridgeEvent::Exited(stdio_bridge::Exit {
        code: Some(0),
        signal: None,
        uptime: Duration::ZERO,
    })
}

#[tokio::test]
async fn a_version_reported_after_its_runs_exit_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(
        FakeLauncher::new(Act::Forever),
        dir.path(),
        RestartPolicy::default(),
    );
    pm.ensure("echo", spec("srv")).await.unwrap();
    let g = generation(&pm, "echo");

    let run1 = pm.inner.events("echo", g, None);
    run1(BridgeEvent::Spawned { pid: 1 });
    run1(BridgeEvent::McpVersion(McpVersion::V2));
    run1(exited());
    run1(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), None, "late, before the next run");

    let run2 = pm.inner.events("echo", g, None);
    run2(BridgeEvent::Spawned { pid: 2 });
    run1(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), None, "late, after the next spawn");

    run2(BridgeEvent::McpVersion(McpVersion::V1));
    assert_eq!(
        version(&pm, "echo"),
        Some(McpVersion::V1),
        "the new run's own"
    );
    run1(BridgeEvent::McpVersion(McpVersion::V2));
    assert_eq!(version(&pm, "echo"), Some(McpVersion::V1), "never over it");
    pm.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn backoff_then_keeps_stopping_after_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Exit(Duration::from_millis(10), 1));
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let logs = pm.inner.logs.clone();
    pm.ensure("echo", spec("srv")).await.unwrap();
    let gave_up = until(Duration::from_secs(120), || {
        matches!(
            state(&pm, "echo"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        )
    })
    .await;
    assert!(gave_up, "{:?}", state(&pm, "echo"));
    assert_eq!(l.launches(), 5);
    assert_eq!(
        restarting_delays(&logs, "echo"),
        ["1 s", "2 s", "5 s", "10 s"]
    );
    let lines: Vec<String> = logs.lines("echo").into_iter().map(|l| l.line).collect();
    assert!(
        lines.contains(&"Stopped (exit code 1) after 0 s".to_owned()),
        "{lines:?}"
    );
    assert_eq!(lines.last().unwrap(), "Gave up after 5 quick stops");
    match state(&pm, "echo").unwrap() {
        ProcessState::Crashed {
            last_exit, message, ..
        } => {
            assert_eq!(last_exit.unwrap().code, Some(1));
            assert_eq!(message, GAVE_UP);
        }
        s => panic!("{s:?}"),
    }
    // No more automatic restarts.
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(l.launches(), 5);

    // "Try again" clears the cap.
    l.then([Act::Forever]);
    pm.restart("echo");
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Running { .. })
        ))
        .await
    );
    assert_eq!(l.launches(), 6);
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

#[tokio::test(start_paused = true)]
async fn a_minute_of_uptime_resets_the_backoff() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let long = Act::Exit(Duration::from_secs(70), 1);
    let quick = Act::Exit(Duration::from_millis(10), 1);
    l.then([long.clone(), quick.clone(), quick.clone(), long, quick]);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let logs = pm.inner.logs.clone();
    pm.ensure("echo", spec("srv")).await.unwrap();
    assert!(until(Duration::from_secs(600), || l.launches() == 6).await);
    assert_eq!(
        restarting_delays(&logs, "echo"),
        ["1 s", "2 s", "5 s", "1 s", "2 s"]
    );
    pm.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn restarting_shows_the_countdown_and_the_last_exit() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    l.then([Act::Exit(Duration::from_secs(3), 2)]);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    pm.ensure("echo", spec("srv")).await.unwrap();
    assert!(
        until(Duration::from_secs(2), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Running { .. })
        ))
        .await
    );
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Restarting { .. })
        ))
        .await
    );
    assert_eq!(
        state(&pm, "echo").unwrap(),
        ProcessState::Restarting {
            in_ms: 1000,
            attempt: 1,
            last_exit: Exit {
                code: Some(2),
                signal: None,
                uptime_ms: 3000
            },
            message: None,
        }
    );
    assert_eq!(
        serde_json::to_value(state(&pm, "echo").unwrap()).unwrap(),
        json!({"state":"restarting","in_ms":1000,"attempt":1,
               "last_exit":{"code":2,"signal":null,"uptime_ms":3000},"message":null})
    );
    pm.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn spawn_errors_give_up_at_once() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Fail(io::ErrorKind::NotFound));
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    pm.ensure("echo", spec("nonesuch")).await.unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Crashed { .. })
        ))
        .await
    );
    let ProcessState::Crashed {
        last_exit,
        message,
        gave_up,
        retry_in_ms,
    } = state(&pm, "echo").unwrap()
    else {
        unreachable!()
    };
    assert!(gave_up && last_exit.is_none() && retry_in_ms.is_none());
    assert_eq!(
        message,
        "Couldn't find the program “nonesuch” on this computer."
    );
    tokio::time::sleep(Duration::from_secs(600)).await;
    assert_eq!(l.launches(), 1);
    pm.shutdown().await;
}

#[tokio::test]
async fn stop_and_shutdown_leave_no_child() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    pm.ensure("a", spec("srv")).await.unwrap();
    pm.ensure("b", spec("srv")).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.live() == 2).await);
    let stopping = pm.stop("a");
    assert!(state(&pm, "a").is_none(), "gone from the states at once");
    stopping.await;
    assert_eq!(l.live(), 1);
    pm.restart("a");
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(l.launches(), 2, "restart doesn't revive a stopped server");
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
    assert!(pm.states().is_empty());
    assert!(matches!(
        pm.ensure("a", spec("srv")).await,
        Err(ProcessError::ShuttingDown)
    ));
}

/// Quit drains while an `ensure` is past its first shutting-down check and
/// blocked on the processes lock the test holds (its clearing `tested`
/// marks it past the check); `shutdown` sets its flag before the lock is
/// released. The `ensure` is refused and leaves no entry behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_ensure_in_flight_at_shutdown_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let pm = package_manager(
        FakeLauncher::new(Act::Forever),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let pkg = npm("server-x", "1.0.0");
    *pm.inner.tested.lock().unwrap() = Some(pkg.key());
    let rt = tokio::runtime::Handle::current();
    let held = pm.procs();
    let ensuring = {
        let (pm, rt) = (pm.clone(), rt.clone());
        let spec = package_spec(&pkg, &[]);
        std::thread::spawn(move || rt.block_on(pm.ensure("late", spec)))
    };
    let deadline = Instant::now() + Duration::from_secs(10);
    while pm.inner.tested.lock().unwrap().is_some() {
        assert!(
            Instant::now() < deadline,
            "ensure never got past its first check"
        );
        std::thread::yield_now();
    }
    let quitting = {
        let pm = pm.clone();
        std::thread::spawn(move || rt.block_on(pm.shutdown()))
    };
    while !pm.inner.shut_down.load(Ordering::SeqCst) {
        assert!(Instant::now() < deadline, "shutdown never set its flag");
        std::thread::yield_now();
    }
    drop(held);
    quitting.join().unwrap();
    let r = ensuring.join().unwrap();
    assert!(matches!(r, Err(ProcessError::ShuttingDown)), "{r:?}");
    assert!(pm.procs().is_empty());
    assert!(pm.states().is_empty());
}

/// A stopped server's child is an entry or a stopping record at every
/// moment, and its state goes with its entry. With the stopping records
/// held, `stop` blocks retiring the child: the processes lock is still
/// held there and the state already cleared.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stopped_child_is_an_entry_or_stopping_throughout() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    pm.ensure("first", spec("srv")).await.unwrap();
    assert!(running_now(&pm, "first").await);
    let (outcome, stopping) = {
        let held = pm.inner.stopping.lock().unwrap();
        assert!(held.is_empty());
        let stopping = {
            let (pm, rt) = (pm.clone(), tokio::runtime::Handle::current());
            std::thread::spawn(move || rt.block_on(pm.stop("first")))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = loop {
            let entry = pm.inner.procs.try_lock().map(|p| p.contains_key("first"));
            match entry {
                Ok(false) => {
                    break Err("first is in neither the entries nor the stopping records");
                }
                Err(std::sync::TryLockError::WouldBlock) if !pm.states().contains_key("first") => {
                    break Ok(());
                }
                _ if Instant::now() >= deadline => {
                    break Err("first's state was never cleared with its entry");
                }
                _ => std::thread::yield_now(),
            }
        };
        (outcome, stopping)
    };
    stopping.join().unwrap();
    outcome.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(l.live(), 0);
    pm.shutdown().await;
}

/// The same for a config edit: the replaced child is the entry or a
/// stopping record at every moment, and `Starting` lands with the new
/// entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_child_is_an_entry_or_stopping_throughout() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    pm.ensure("first", spec("srv")).await.unwrap();
    assert!(running_now(&pm, "first").await);
    let old = generation(&pm, "first");
    let (outcome, ensuring) = {
        let held = pm.inner.stopping.lock().unwrap();
        assert!(held.is_empty());
        let ensuring = {
            let (pm, rt) = (pm.clone(), tokio::runtime::Handle::current());
            std::thread::spawn(move || rt.block_on(pm.ensure("first", spec("other"))))
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        let outcome = loop {
            let entry = pm
                .inner
                .procs
                .try_lock()
                .map(|p| p.get("first").map(|p| p.generation));
            match entry {
                Ok(g) if g != Some(old) => {
                    break Err(
                        "the replaced child is in neither the entries nor the stopping records",
                    );
                }
                Err(std::sync::TryLockError::WouldBlock)
                    if matches!(state(&pm, "first"), Some(ProcessState::Starting)) =>
                {
                    break Ok(());
                }
                _ if Instant::now() >= deadline => {
                    break Err("Starting never landed with the new entry");
                }
                _ => std::thread::yield_now(),
            }
        };
        (outcome, ensuring)
    };
    let r = ensuring.join().unwrap();
    outcome.unwrap_or_else(|e| panic!("{e}"));
    r.unwrap();
    assert!(running_now(&pm, "first").await);
    assert!(until(Duration::from_secs(5), || l.live() == 1).await);
    pm.shutdown().await;
}

#[tokio::test]
async fn env_values_come_from_the_secret_store_and_cwd_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    pm.secrets()
        .save_env(
            "gh",
            &BTreeMap::from([
                ("TOKEN".to_owned(), "s3cret".to_owned()),
                ("STALE".to_owned(), "old".to_owned()),
            ]),
        )
        .unwrap();
    let mut s = spec("srv");
    s.args = vec!["--flag".into()];
    s.env_keys = vec!["TOKEN".into(), "MISSING".into()];
    pm.ensure("gh", s).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == 1).await);
    let launched = l.specs.lock().unwrap()[0].clone();
    assert_eq!(launched.program, "srv");
    assert_eq!(launched.args, ["--flag"]);
    // An isolated environment, the server's own value last; others stay out.
    assert!(launched.clear_env);
    assert_eq!(
        launched.env.last(),
        Some(&("TOKEN".to_owned(), "s3cret".to_owned()))
    );
    assert!(
        launched
            .env
            .iter()
            .all(|(k, _)| k != "STALE" && k != "MISSING")
    );
    let npm_cache = dir
        .path()
        .join("cache")
        .join("npm")
        .to_string_lossy()
        .into_owned();
    assert!(
        launched
            .env
            .contains(&("npm_config_cache".to_owned(), npm_cache))
    );
    let cwd = launched.cwd.unwrap();
    assert_eq!(cwd, dir.path().join("servers/gh"));
    assert!(cwd.is_dir());
    // Values never reach the log.
    assert!(
        pm.inner
            .logs
            .lines("gh")
            .iter()
            .all(|l| !l.line.contains("s3cret"))
    );
    pm.shutdown().await;
}

#[tokio::test]
async fn bare_tool_names_run_the_bundled_runtimes() {
    use super::runtimes::{Node, Uv};
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let bin = dir.path().join("rt");
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default()).with_runtimes(Runtimes {
        node: Some(Node {
            version: "24.21.0".into(),
            exe: bin.join("node/bin/node"),
            npm_cli: bin.join("npm-cli.js"),
            npx_cli: bin.join("npx-cli.js"),
        }),
        uv: Some(Uv {
            version: "0.12.19".into(),
            uv: bin.join("uv/uv"),
            uvx: bin.join("uv/uvx"),
        }),
    });
    let mut s = spec("npx");
    s.args = vec!["-y".into(), "pkg".into()];
    pm.ensure("n", s).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == 1).await);
    let launched = l.specs.lock().unwrap()[0].clone();
    let lossy = |p: PathBuf| p.to_string_lossy().into_owned();
    assert_eq!(launched.program, lossy(bin.join("node/bin/node")));
    assert_eq!(
        launched.args,
        [lossy(bin.join("npx-cli.js")), "-y".into(), "pkg".into()]
    );
    let path = launched.env.iter().find(|(k, _)| k == "PATH").unwrap();
    assert!(
        path.1.starts_with(&lossy(bin.join("node/bin"))),
        "{}",
        path.1
    );
    pm.shutdown().await;
}

async fn launched(pm: &ProcessManager, l: &FakeLauncher, name: &str, s: RunSpec) -> LaunchSpec {
    let before = l.launches();
    pm.ensure(name, s).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == before + 1).await);
    l.specs.lock().unwrap().last().unwrap().clone()
}

#[tokio::test]
async fn a_custom_commands_home_folder_is_filled_in_but_never_in_env_values() {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    pm.secrets()
        .save_env("own", &BTreeMap::from([("DIR".into(), "~/keep".into())]))
        .unwrap();
    let mut s = spec("srv");
    s.args = vec!["~".into(), "~/a b".into(), "--dir=~/x".into()];
    s.env_keys = vec!["DIR".into()];
    s.cwd = Some("~".into());
    let got = launched(&pm, &l, "own", s).await;
    let in_home = Path::new(&home).join("a b").to_string_lossy().into_owned();
    assert_eq!(got.args, [home.clone(), in_home, "--dir=~/x".into()]);
    assert_eq!(got.cwd, Some(home.into()));
    assert_eq!(got.env.last(), Some(&("DIR".into(), "~/keep".into())));
    pm.shutdown().await;
}

#[tokio::test]
async fn a_custom_command_with_nothing_to_fill_in_runs_as_saved() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let exe = std::env::current_exe().unwrap();
    for command in [&exe.to_string_lossy(), "deno", "python"] {
        let mut s = spec(command);
        s.args = vec!["a b".into(), "".into(), "$HOME".into(), "x~".into()];
        s.cwd = Some(dir.path().into());
        let want = pm.inner.assemble(
            None,
            command,
            &s.args,
            std::iter::empty(),
            dir.path().into(),
        );
        assert!(launched(&pm, &l, "own", s).await == want, "{command}");
    }
    pm.shutdown().await;
}

#[tokio::test]
async fn a_missing_program_or_folder_gives_up_without_a_launch() {
    let home = std::env::var(if cfg!(windows) { "USERPROFILE" } else { "HOME" }).unwrap();
    let gone = Path::new(&home).join("mcpwarp-no-such-thing");
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let program = spec("~/mcpwarp-no-such-thing");
    let mut folder = spec("srv");
    folder.cwd = Some("~/mcpwarp-no-such-thing".into());
    for (name, s, want) in [
        (
            "program",
            program,
            format!(
                "Couldn't find the program “{}” on this computer.",
                gone.display()
            ),
        ),
        (
            "folder",
            folder,
            format!("Couldn't find the folder “{}”.", gone.display()),
        ),
    ] {
        pm.ensure(name, s).await.unwrap();
        assert!(
            until(Duration::from_secs(5), || matches!(
                state(&pm, name),
                Some(ProcessState::Crashed { gave_up: true, message, .. }) if message == want
            ))
            .await,
            "{:?}",
            state(&pm, name)
        );
    }
    assert_eq!(l.launches(), 0);
    pm.shutdown().await;
}

/// Counts reads, to show when the keychain is left alone.
#[derive(Default)]
struct CountingSecrets {
    loads: AtomicUsize,
}

impl SecretStore for CountingSecrets {
    fn load_env(&self, _: &str) -> Result<BTreeMap<String, String>, SecretError> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        Ok(BTreeMap::new())
    }

    fn save_env(&self, _: &str, _: &BTreeMap<String, String>) -> Result<(), SecretError> {
        Ok(())
    }
}

#[tokio::test]
async fn no_env_names_means_no_keychain_read() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let secrets = Arc::new(CountingSecrets::default());
    let pm = ProcessManager::new(
        l.clone(),
        Dirs {
            run: dir.path().join("run"),
            servers: dir.path().join("servers"),
            data: dir.path().join("data"),
            cache: dir.path().join("cache"),
        },
        secrets.clone(),
        LogBook::default(),
    );
    pm.ensure("plain", spec("srv")).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == 1).await);
    pm.restart("plain");
    assert!(until(Duration::from_secs(5), || l.launches() == 2).await);
    assert_eq!(secrets.loads.load(Ordering::SeqCst), 0);
    let mut with_env = spec("srv");
    with_env.env_keys = vec!["TOKEN".into()];
    pm.ensure("keyed", with_env).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.launches() == 3).await);
    assert_eq!(secrets.loads.load(Ordering::SeqCst), 1);
    pm.shutdown().await;
}

pub(crate) async fn post(
    url: &Url,
    body: &Value,
    session: Option<&str>,
) -> (u16, Option<String>, String) {
    use http_body_util::{BodyExt, Full};
    let port = url.port().unwrap();
    let sock = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();
    let (mut tx, conn) = hyper::client::conn::http1::handshake(hyper_util::rt::TokioIo::new(sock))
        .await
        .unwrap();
    tokio::spawn(conn);
    let mut b = http::Request::post(url.path())
        .header("host", format!("127.0.0.1:{port}"))
        .header("content-type", "application/json")
        .header("accept", "application/json, text/event-stream");
    if let Some(s) = session {
        b = b.header("mcp-session-id", s);
    }
    let r = tx
        .send_request(
            b.body(Full::new(bytes::Bytes::from(body.to_string())))
                .unwrap(),
        )
        .await
        .unwrap();
    let status = r.status().as_u16();
    let sid = r
        .headers()
        .get("mcp-session-id")
        .map(|v| v.to_str().unwrap().to_owned());
    let body = r.into_body().collect().await.unwrap().to_bytes();
    (status, sid, String::from_utf8_lossy(&body).into_owned())
}

pub(crate) fn init() -> Value {
    json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{
        "protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"t","version":"1"}}})
}

#[tokio::test]
async fn child_death_errors_sessions_restarts_and_keeps_the_url() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let policy = RestartPolicy {
        backoff: vec![Duration::from_millis(300)],
        running_after: Duration::from_millis(50),
        ..RestartPolicy::default()
    };
    let pm = manager(l.clone(), dir.path(), policy);
    let url = pm.ensure("echo", spec("srv")).await.unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Running { .. })
        ))
        .await
    );
    let (status, sid, body) = post(&url, &init(), None).await;
    assert_eq!(status, 200, "{body}");
    let sid = sid.unwrap();
    let die = json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"exit","arguments":{"code":4}}});
    let (status, _, body) = post(&url, &die, Some(&sid)).await;
    assert_eq!(status, 200);
    assert!(body.contains("-32603"), "{body}");
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Restarting { .. })
        ))
        .await
    );
    // While no child runs: 503 with Retry-After.
    let (status, _, body) = post(&url, &init(), None).await;
    assert_eq!(status, 503, "{body}");
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Running { .. })
        ))
        .await
    );
    assert_eq!(
        pm.ensure("echo", spec("srv")).await.unwrap(),
        url,
        "same URL"
    );
    // The old session belonged to the dead child.
    let ping = json!({"jsonrpc":"2.0","id":3,"method":"ping"});
    let (status, _, _) = post(&url, &ping, Some(&sid)).await;
    assert_eq!(status, 404);
    let (status, _, _) = post(&url, &init(), None).await;
    assert_eq!(status, 200);
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

#[tokio::test]
async fn the_public_503_never_carries_local_details() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Fail(io::ErrorKind::NotFound));
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default());
    let url = pm
        .ensure("echo", spec("/Users/me/secret-tool"))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "echo"),
            Some(ProcessState::Crashed { .. })
        ))
        .await
    );
    let (status, _, body) = post(&url, &init(), None).await;
    assert_eq!(status, 503);
    assert_eq!(body, "The server couldn't start.\n");
    pm.shutdown().await;
}

/// Spawned the way the launcher spawns, so it never takes along a socket
/// another test is opening or closing.
#[cfg(unix)]
fn sleeper() -> std::process::Child {
    use std::os::unix::process::CommandExt;
    let child = {
        let _fork = stdio_bridge::FORK_LOCK
            .write()
            .unwrap_or_else(|e| e.into_inner());
        std::process::Command::new("sleep")
            .arg("30")
            .process_group(0)
            .spawn()
    };
    child.unwrap()
}

#[cfg(unix)]
async fn reaped(child: &mut std::process::Child) -> Option<std::process::ExitStatus> {
    for _ in 0..250 {
        if let Some(s) = child.try_wait().unwrap() {
            return Some(s);
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    None
}

#[cfg(unix)]
#[tokio::test]
async fn pidfile_sweep_kills_a_leftover_and_spares_a_reused_pid() {
    use std::os::unix::process::ExitStatusExt;
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    std::fs::create_dir_all(&run).unwrap();
    let mut leftover = sleeper();
    let mut stranger = sleeper();
    let write = |name: &str, pid: u32, start_time: u64| {
        let f = PidFile {
            pid,
            pgid: pid,
            start_time,
            exe: "sleep".into(),
        };
        std::fs::write(
            run.join(format!("{name}.json")),
            serde_json::to_vec(&f).unwrap(),
        )
        .unwrap();
    };
    let t = process_start_time(leftover.id()).unwrap();
    write("old", leftover.id(), t);
    // Same pid, different start time: someone else's process now.
    let t2 = process_start_time(stranger.id()).unwrap();
    write("reused", stranger.id(), t2 + 1000);

    // "Restart" the app: a new manager sweeps.
    let pm = manager(
        FakeLauncher::new(Act::Forever),
        dir.path(),
        RestartPolicy::default(),
    );
    let status = reaped(&mut leftover)
        .await
        .expect("the leftover was killed");
    assert_eq!(status.signal(), Some(libc::SIGKILL));
    assert!(stranger.try_wait().unwrap().is_none(), "the stranger lives");
    assert_eq!(
        std::fs::read_dir(&run).unwrap().count(),
        0,
        "pidfiles removed"
    );
    stranger.kill().unwrap();
    stranger.wait().unwrap();
    pm.shutdown().await;
}

#[cfg(unix)]
fn pidfiles(dir: &std::path::Path) -> Vec<PidFile> {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter_map(|e| std::fs::read(e.path()).ok())
                .filter_map(|b| serde_json::from_slice(&b).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Pause → resume while the old child is still stopping: the old run must
/// not delete the new child's pidfile.
#[cfg(unix)]
#[tokio::test]
async fn a_slow_stop_never_removes_the_next_childs_pidfile() {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    // `sleep` ignores stdin EOF, so each stop takes the whole grace.
    let launcher = ProcessLauncher {
        timings: StopTimings {
            eof_grace: Duration::from_millis(500),
            term_grace: Duration::from_millis(500),
        },
    };
    let pm = manager(Arc::new(launcher), dir.path(), RestartPolicy::default());
    let mut s = spec("sleep");
    s.args = vec!["30".into()];
    pm.ensure("nap", s.clone()).await.unwrap();
    assert!(until(Duration::from_secs(5), || pidfiles(&run).len() == 1).await);
    let old = pidfiles(&run)[0].pid;

    let stopping = pm.stop("nap");
    pm.ensure("nap", s).await.unwrap();
    assert!(
        until(Duration::from_secs(5), || pidfiles(&run)
            .iter()
            .any(|f| f.pid != old))
        .await
    );
    let new = pidfiles(&run)
        .into_iter()
        .find(|f| f.pid != old)
        .unwrap()
        .pid;
    tokio::time::timeout(Duration::from_secs(5), stopping)
        .await
        .unwrap();
    let left = pidfiles(&run);
    assert_eq!(left.len(), 1, "{left:?}");
    assert_eq!(left[0].pid, new, "the live child's pidfile survived");
    assert!(process_start_time(new).is_some());
    tokio::time::timeout(Duration::from_secs(5), pm.shutdown())
        .await
        .unwrap();
    assert!(pidfiles(&run).is_empty());
    assert!(until(Duration::from_secs(5), || process_start_time(new).is_none()).await);
}

#[cfg(unix)]
#[tokio::test]
async fn real_children_get_a_pidfile_until_they_stop() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = ProcessLauncher {
        timings: StopTimings {
            eof_grace: Duration::from_millis(100),
            term_grace: Duration::from_millis(500),
        },
    };
    let pm = manager(Arc::new(launcher), dir.path(), RestartPolicy::default());
    let mut s = spec("sleep");
    s.args = vec!["30".into()];
    pm.ensure("nap", s).await.unwrap();
    let run = dir.path().join("run");
    assert!(until(Duration::from_secs(5), || pidfiles(&run).len() == 1).await);
    let names: Vec<_> = std::fs::read_dir(&run)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(
        names[0].starts_with("nap.") && names[0].ends_with(".json"),
        "{names:?}"
    );
    let f = pidfiles(&run).remove(0);
    assert_eq!(f.exe, "sleep");
    assert!(process_start_time(f.pid).is_some());
    tokio::time::timeout(Duration::from_secs(5), pm.stop("nap"))
        .await
        .unwrap();
    assert!(pidfiles(&run).is_empty());
    assert!(
        until(Duration::from_secs(5), || process_start_time(f.pid)
            .is_none())
        .await,
        "the child is gone"
    );
    pm.shutdown().await;
}

// ---- packages ----

use super::packages::tests::{FakeRunner, fake_runtimes, npm};

fn package_manager(
    launcher: Arc<dyn Launcher>,
    dir: &std::path::Path,
    runner: Arc<FakeRunner>,
    policy: RestartPolicy,
) -> ProcessManager {
    manager(launcher, dir, policy)
        .with_runtimes(fake_runtimes(dir))
        .with_install_runner(runner)
}

fn package_spec(pkg: &PackageRef, args: &[&str]) -> RunSpec {
    RunSpec::from_target(&Target::Package {
        registry: pkg.registry,
        package: pkg.package.clone(),
        version: pkg.version.clone(),
        command: None,
        args: args.iter().map(|a| (*a).to_owned()).collect(),
        env_keys: vec![],
        cwd: None,
        transport: Transport::Stdio,
        mcp_version: McpVersionSetting::Auto,
    })
    .unwrap()
}

/// Every state `name` goes through, recorded from the watch.
fn record_states(pm: &ProcessManager, name: &str) -> Arc<Mutex<Vec<ProcessState>>> {
    let seen = Arc::new(Mutex::new(Vec::new()));
    let mut rx = pm.subscribe();
    let (s, name) = (seen.clone(), name.to_owned());
    tokio::spawn(async move {
        while rx.changed().await.is_ok() {
            if let Some(st) = rx.borrow_and_update().get(&name).cloned() {
                let mut v = s.lock().unwrap();
                if v.last() != Some(&st) {
                    v.push(st);
                }
            }
        }
    });
    seen
}

#[tokio::test]
async fn a_package_installs_first_then_runs_its_program() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let runner = Arc::new(FakeRunner::new());
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    let mut progress = pm.subscribe_progress();
    let seen = record_states(&pm, "x");
    let pkg = npm("@scope/server-x", "1.2.3");
    pm.ensure("x", package_spec(&pkg, &["~/docs", "--flag"]))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "x"),
            Some(ProcessState::Running { .. })
        ))
        .await
    );
    assert!(
        seen.lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, ProcessState::Installing { .. })),
        "{:?}",
        seen.lock().unwrap()
    );
    let launched = l.specs.lock().unwrap()[0].clone();
    let install = pm.installs().dir(&pkg);
    let lossy = |p: PathBuf| p.to_string_lossy().into_owned();
    assert_eq!(launched.program, lossy(dir.path().join("rt/node/bin/node")));
    assert_eq!(
        launched.args[0],
        lossy(install.join("node_modules/@scope/server-x/dist/index.js"))
    );
    let home = launched
        .env
        .iter()
        .find(|(k, _)| k == "HOME")
        .map(|(_, v)| v.clone());
    if let Some(h) = home {
        assert_eq!(
            launched.args[1],
            lossy(PathBuf::from(h).join("docs")),
            "~ is the home folder"
        );
    }
    assert_eq!(launched.args[2], "--flag");
    let path = launched.env.iter().find(|(k, _)| k == "PATH").unwrap();
    assert!(
        path.1
            .starts_with(&lossy(install.join("node_modules").join(".bin"))),
        "{}",
        path.1
    );
    let lines: Vec<String> = pm
        .inner
        .logs
        .lines("x")
        .into_iter()
        .map(|l| l.line)
        .collect();
    assert_eq!(lines[0], "Installing @scope/server-x 1.2.3");
    assert!(lines.contains(&"Installed".to_owned()), "{lines:?}");
    let first = progress.recv().await.unwrap();
    assert_eq!((first.name.as_deref(), first.test_id), (Some("x"), None));
    // A restart reuses the install.
    pm.restart("x");
    assert!(until(Duration::from_secs(5), || l.launches() == 2).await);
    assert_eq!(runner.runs(), 1);
    pm.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_install_that_fails_is_tried_again_later() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let runner = Arc::new(FakeRunner::new());
    *runner.fail.lock().unwrap() = Some("npm error network".into());
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    pm.ensure("x", package_spec(&npm("server-x", "1.0.0"), &[]))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "x"),
            Some(ProcessState::Crashed { gave_up: false, .. })
        ))
        .await
    );
    let Some(ProcessState::Crashed {
        message,
        retry_in_ms,
        last_exit,
        ..
    }) = state(&pm, "x")
    else {
        unreachable!()
    };
    assert_eq!(message, "Couldn't install server-x 1.0.0.");
    assert_eq!((retry_in_ms, last_exit), (Some(30_000), None));
    // The next try is a minute later; this one works.
    *runner.fail.lock().unwrap() = None;
    tokio::time::sleep(Duration::from_secs(31)).await;
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "x"),
            Some(ProcessState::Running { .. })
        ))
        .await,
        "{:?}",
        state(&pm, "x")
    );
    assert_eq!(runner.runs(), 2);
    pm.shutdown().await;
}

#[tokio::test]
async fn two_servers_of_one_package_share_one_install_and_gc_waits_for_both() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let mut r = FakeRunner::new();
    r.delay = Duration::from_millis(100);
    let runner = Arc::new(r);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    let shared = npm("server-x", "1.0.0");
    let other = npm("server-x", "2.0.0");
    pm.ensure("a", package_spec(&shared, &[])).await.unwrap();
    pm.ensure("b", package_spec(&shared, &[])).await.unwrap();
    pm.ensure("c", package_spec(&other, &[])).await.unwrap();
    assert!(until(Duration::from_secs(5), || l.live() == 3).await);
    assert_eq!(runner.runs(), 2, "one install per name@version");

    // Nothing referenced, but running children keep their installs.
    assert!(pm.gc_installs([]).await.is_empty());
    pm.stop("a").await;
    assert!(pm.gc_installs([]).await.is_empty(), "b still runs from it");
    // Removing c: its install goes once it stopped, even unawaited.
    drop(pm.stop("c"));
    let removed = pm.gc_installs([shared.clone()]).await;
    assert_eq!(removed, [other.key()]);
    assert!(pm.installs().find(&shared).is_some());
    pm.stop("b").await;
    assert_eq!(pm.gc_installs([]).await, [shared.key()]);
    pm.shutdown().await;
}

fn test_spec(pkg: &PackageRef) -> TestSpec {
    TestSpec {
        registry: Some(pkg.registry),
        package: pkg.package.clone(),
        version: Some(pkg.version.clone()),
        ..TestSpec::default()
    }
}

fn no_cancel() -> watch::Receiver<bool> {
    watch::channel(false).1
}

#[tokio::test]
async fn the_test_step_installs_starts_and_lists_tools_in_order() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let runner = Arc::new(FakeRunner::new());
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    let mut progress = pm.subscribe_progress();
    let pkg = npm("@scope/server-x", "1.2.3");
    let r = pm.test_package("t1", test_spec(&pkg), no_cancel()).await;
    let PackageTestResult::Ok {
        package,
        version,
        tool_count,
        tool_names,
        server_info,
        transport,
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(transport, Transport::Stdio);
    assert_eq!(
        (package.as_str(), version.as_str()),
        ("@scope/server-x", "1.2.3")
    );
    assert!(tool_count > 0 && tool_names.len() == tool_count.min(super::package_test::TOOL_NAMES));
    assert!(server_info.name.is_some());
    assert_eq!(l.live(), 0, "the test child is stopped");
    let mut phases = Vec::new();
    while let Ok(p) = progress.try_recv() {
        assert_eq!((p.test_id.as_deref(), p.name), (Some("t1"), None));
        if phases.last() != Some(&p.phase) {
            phases.push(p.phase);
        }
    }
    use ProgressPhase::*;
    assert_eq!(
        phases,
        [Resolving, Downloading, Installing, Starting, Hello, Listing]
    );
    // The install stays for the Add that follows, and survives a GC.
    assert!(pm.installs().find(&pkg).is_some());
    assert!(pm.gc_installs([]).await.is_empty());
    // Tested again: reused, and only installing is skipped.
    let r = pm.test_package("t2", test_spec(&pkg), no_cancel()).await;
    assert!(matches!(r, PackageTestResult::Ok { .. }), "{r:?}");
    assert_eq!(runner.runs(), 1);
    assert_eq!(serde_json::to_value(&r).unwrap()["result"], "ok");
}

#[tokio::test]
async fn the_test_step_reports_a_server_that_stops_right_away() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Exit(Duration::from_millis(20), 1));
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let r = pm
        .test_package("t", test_spec(&npm("server-x", "1.0.0")), no_cancel())
        .await;
    match r {
        PackageTestResult::Exited { exit, .. } => assert_eq!(exit.code, Some(1)),
        r => panic!("{r:?}"),
    }
    assert_eq!(
        serde_json::to_value(PackageTestResult::Exited {
            exit: Exit {
                code: Some(1),
                signal: None,
                uptime_ms: 20
            },
            log_tail: vec!["Error: GITHUB_TOKEN is not set".into()],
        })
        .unwrap(),
        json!({"result": "exited", "exit": {"code": 1, "signal": null, "uptime_ms": 20},
               "log_tail": ["Error: GITHUB_TOKEN is not set"]})
    );
}

/// A program the computer won't start is its own outcome, not an install
/// failure: the install went fine.
#[tokio::test]
async fn the_test_step_reports_a_program_that_cannot_start() {
    for (kind, said) in [
        (
            io::ErrorKind::PermissionDenied,
            "This computer doesn't allow running",
        ),
        (io::ErrorKind::NotFound, "Couldn't find the program"),
        (io::ErrorKind::Other, "Couldn't start"),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let l = FakeLauncher::new(Act::Fail(kind));
        let runner = Arc::new(FakeRunner::new());
        let pm = package_manager(
            l.clone(),
            dir.path(),
            runner.clone(),
            RestartPolicy::default(),
        );
        let mut progress = pm.subscribe_progress();
        let r = pm
            .test_package("t", test_spec(&npm("server-x", "1.0.0")), no_cancel())
            .await;
        let PackageTestResult::StartFailed {
            phase: StartPhase::Start,
            detail,
        } = &r
        else {
            panic!("{kind:?}: {r:?}")
        };
        assert!(detail.starts_with(said), "{detail}");
        assert_eq!((runner.runs(), l.launches(), l.live()), (1, 1, 0));
        let mut last = None;
        while let Ok(p) = progress.try_recv() {
            last = Some(p.phase);
        }
        assert_eq!(last, Some(ProgressPhase::Starting), "it failed at starting");
    }
    assert_eq!(
        serde_json::to_value(PackageTestResult::StartFailed {
            phase: StartPhase::Start,
            detail: "This computer doesn't allow running “node”.".into(),
        })
        .unwrap(),
        json!({"result": "start_failed", "phase": "start",
               "detail": "This computer doesn't allow running “node”."})
    );
}

/// The installer itself not starting is this copy of mcpwarp's problem,
/// not the package's or the network's: a missing tool says so, any other
/// refusal gives the computer's reason.
#[tokio::test]
async fn the_test_step_reports_an_installer_that_cannot_start() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default())
        .with_runtimes(fake_runtimes(dir.path()))
        .with_install_runner(Arc::new(ProcessRunner::default()));
    let pkg = npm("server-x", "1.0.0");
    // The bundled node isn't there.
    let r = pm.test_package("t1", test_spec(&pkg), no_cancel()).await;
    assert_eq!(
        r,
        PackageTestResult::StartFailed {
            phase: StartPhase::Install,
            detail: packages::NO_RUNTIME.into(),
        }
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        // There, but not runnable.
        let node = &fake_runtimes(dir.path()).node.unwrap().exe;
        std::fs::create_dir_all(node.parent().unwrap()).unwrap();
        std::fs::write(node, "").unwrap();
        std::fs::set_permissions(node, std::fs::Permissions::from_mode(0o644)).unwrap();
        let r = pm.test_package("t2", test_spec(&pkg), no_cancel()).await;
        assert_eq!(
            r,
            PackageTestResult::StartFailed {
                phase: StartPhase::Install,
                detail: "This computer doesn't allow running “node”.".into(),
            }
        );
    }
    assert_eq!(l.launches(), 0, "nothing else ran");
    assert!(pm.installs().find(&pkg).is_none());
}

/// A server whose installer can't start gives up at once, like one with no
/// runtimes: trying again won't help.
#[tokio::test]
async fn a_server_whose_installer_cannot_start_is_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), RestartPolicy::default())
        .with_runtimes(fake_runtimes(dir.path()))
        .with_install_runner(Arc::new(ProcessRunner::default()));
    pm.ensure("x", package_spec(&npm("server-x", "1.0.0"), &[]))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(5), || matches!(
            state(&pm, "x"),
            Some(ProcessState::Crashed { .. })
        ))
        .await
    );
    assert_eq!(
        state(&pm, "x"),
        Some(ProcessState::Crashed {
            last_exit: None,
            message: packages::NO_RUNTIME.into(),
            gave_up: true,
            retry_in_ms: None,
        })
    );
    let lines: Vec<String> = pm
        .inner
        .logs
        .lines("x")
        .into_iter()
        .map(|l| l.line)
        .collect();
    assert!(
        !lines
            .iter()
            .any(|l| l.starts_with("Trying the install again")),
        "{lines:?}"
    );
    assert_eq!(l.launches(), 0);
    pm.shutdown().await;
}

#[tokio::test]
async fn the_test_step_asks_which_program_when_unclear() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let mut r = FakeRunner::new();
    r.npm_bin = json!({"tool-a": "dist/index.js", "tool-b": "dist/index.js"});
    let pm = package_manager(l.clone(), dir.path(), Arc::new(r), RestartPolicy::default());
    let pkg = npm("server-x", "1.0.0");
    let r = pm.test_package("t", test_spec(&pkg), no_cancel()).await;
    assert_eq!(
        r,
        PackageTestResult::ChooseCommand {
            package: "server-x".into(),
            version: "1.0.0".into(),
            options: vec!["tool-a".into(), "tool-b".into()],
        }
    );
    assert_eq!(l.launches(), 0);
    let mut spec = test_spec(&pkg);
    spec.command = Some("tool-b".into());
    assert!(matches!(
        pm.test_package("t", spec, no_cancel()).await,
        PackageTestResult::Ok { .. }
    ));
    assert_eq!(l.launches(), 1);
}

#[tokio::test]
async fn the_test_step_can_be_cancelled_mid_install() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = FakeRunner::new();
    r.hang = true;
    let pm = package_manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        Arc::new(r),
        RestartPolicy::default(),
    );
    let (tx, rx) = watch::channel(false);
    let pkg = npm("server-x", "1.0.0");
    let test = pm.test_package("t", test_spec(&pkg), rx);
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(true).unwrap();
    };
    let (r, ()) = tokio::join!(test, cancel);
    assert_eq!(r, PackageTestResult::Cancelled);
    assert!(!pm.installs().dir(&pkg).exists());
}

#[tokio::test]
async fn gc_keeps_the_install_a_test_is_using() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = FakeRunner::new();
    r.delay = Duration::from_millis(200);
    let pm = package_manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        Arc::new(r),
        RestartPolicy::default(),
    );
    let pkg = npm("server-x", "1.0.0");
    let gc = async {
        // Mid-install, then again while the test child runs.
        tokio::time::sleep(Duration::from_millis(50)).await;
        let a = pm.gc_installs([]).await;
        tokio::time::sleep(Duration::from_millis(250)).await;
        let b = pm.gc_installs([]).await;
        (a, b)
    };
    let (r, (a, b)) = tokio::join!(pm.test_package("t", test_spec(&pkg), no_cancel()), gc);
    assert!(matches!(r, PackageTestResult::Ok { .. }), "{r:?}");
    assert!(a.is_empty() && b.is_empty(), "{a:?} {b:?}");
    assert!(pm.installs().find(&pkg).is_some());
}

#[tokio::test]
async fn the_test_step_checks_the_name_even_with_a_version() {
    let dir = tempfile::tempdir().unwrap();
    let runner = Arc::new(FakeRunner::new());
    let pm = package_manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    let r = pm
        .test_package("t", test_spec(&npm("-rf", "1.0.0")), no_cancel())
        .await;
    assert_eq!(
        r,
        PackageTestResult::NotFound {
            detail: "“-rf” isn't a npm package name.".into()
        }
    );
    assert_eq!(runner.runs(), 0);
}

#[tokio::test]
async fn one_test_at_a_time() {
    let dir = tempfile::tempdir().unwrap();
    let pm = manager(
        FakeLauncher::new(Act::Forever),
        dir.path(),
        RestartPolicy::default(),
    );
    let first = pm.begin_test("a");
    assert!(!*first.cancel_signal().borrow());
    // An unknown id does nothing.
    pm.cancel_test("zzz");
    assert!(!*first.cancel_signal().borrow());
    // A new test cancels the old one…
    let second = pm.begin_test("b");
    assert!(*first.cancel_signal().borrow());
    // …and the old one ending leaves the new one's slot alone.
    drop(first);
    pm.cancel_test("b");
    assert!(*second.cancel_signal().borrow());
    drop(second);
    pm.cancel_test("b");
}

/// The UI's cancel can overtake its `package_test` (both are commands):
/// a test begun under an id cancelled before ends cancelled at once.
#[tokio::test]
async fn a_cancel_that_arrives_before_the_test_still_cancels_it() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = FakeLauncher::new(Act::Mcp);
    let runner = Arc::new(FakeRunner::new());
    let pm = package_manager(
        launcher.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    pm.cancel_test("early");
    let guard = pm.begin_test("early");
    assert!(*guard.cancel_signal().borrow());
    let pkg = npm("server-x", "1.0.0");
    assert_eq!(
        pm.test_package("early", test_spec(&pkg), guard.cancel_signal())
            .await,
        PackageTestResult::Cancelled
    );
    assert_eq!(launcher.launches(), 0, "no child");
    assert_eq!(runner.runs(), 0, "no install");
    drop(guard);
    // Remembered once: the same id again runs normally.
    assert!(!*pm.begin_test("early").cancel_signal().borrow());
    // Only the last few unknown ids are kept.
    for i in 0..EARLY_CANCELS + 1 {
        pm.cancel_test(&format!("gone-{i}"));
    }
    assert!(!*pm.begin_test("gone-0").cancel_signal().borrow());
    assert!(*pm.begin_test("gone-1").cancel_signal().borrow());
}

#[tokio::test]
async fn quitting_stops_a_test_mid_install_and_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = FakeRunner::new();
    r.hang = true;
    let pm = package_manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        Arc::new(r),
        RestartPolicy::default(),
    );
    let pkg = npm("server-x", "1.0.0");
    let running = {
        let pm = pm.clone();
        let pkg = pkg.clone();
        tokio::spawn(async move {
            let guard = pm.begin_test("t");
            let r = pm
                .test_package("t", test_spec(&pkg), guard.cancel_signal())
                .await;
            drop(guard);
            r
        })
    };
    tokio::time::sleep(Duration::from_millis(50)).await;
    tokio::time::timeout(Duration::from_secs(5), pm.shutdown())
        .await
        .expect("shutdown waits for the test, within its bound");
    assert!(
        running.is_finished(),
        "the test ended before shutdown returned"
    );
    assert_eq!(running.await.unwrap(), PackageTestResult::Cancelled);
    // A test begun after Quit starts cancelled.
    assert!(*pm.begin_test("late").cancel_signal().borrow());
}

#[tokio::test(start_paused = true)]
async fn an_install_the_installer_refuses_gives_up_after_three_tries() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let runner = Arc::new(FakeRunner::new());
    *runner.fail.lock().unwrap() = Some("npm error code E404".into());
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    pm.ensure("x", package_spec(&npm("server-x", "1.0.0"), &[]))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(600), || matches!(
            state(&pm, "x"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await,
        "{:?}",
        state(&pm, "x")
    );
    let Some(ProcessState::Crashed { message, .. }) = state(&pm, "x") else {
        unreachable!()
    };
    assert_eq!(
        message,
        "mcpwarp couldn't install server-x 1.0.0 after 3 tries. The logs say why."
    );
    assert_eq!(runner.runs(), INSTALLER_TRIES);
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert_eq!(runner.runs(), INSTALLER_TRIES, "no more tries");
    pm.shutdown().await;
}

#[tokio::test(start_paused = true)]
async fn an_install_that_is_offline_keeps_trying() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let runner = Arc::new(FakeRunner::new());
    *runner.fail.lock().unwrap() = Some("npm error code ENOTFOUND".into());
    let pm = package_manager(
        l.clone(),
        dir.path(),
        runner.clone(),
        RestartPolicy::default(),
    );
    pm.ensure("x", package_spec(&npm("server-x", "1.0.0"), &[]))
        .await
        .unwrap();
    // 30 s, 60 s, then every 5 min: well past three tries in an hour.
    tokio::time::sleep(Duration::from_secs(3600)).await;
    assert!(runner.runs() > INSTALLER_TRIES, "{}", runner.runs());
    match state(&pm, "x") {
        Some(ProcessState::Crashed {
            gave_up: false,
            message,
            ..
        }) => assert_eq!(
            message,
            "Couldn't install server-x 1.0.0. Check your internet connection."
        ),
        s => panic!("{s:?}"),
    }
    pm.shutdown().await;
}

#[tokio::test]
async fn the_test_step_resolves_latest_from_the_registry() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/pypi/mcp-server-fetch/json"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "info": {"name": "mcp-server-fetch", "version": "2025.4.7", "summary": "Fetch"},
            "releases": {"2025.4.7": [{"yanked": false}]}
        })))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let pm = package_manager(
        FakeLauncher::new(Act::Mcp),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    )
    .with_registries(Registries {
        npm: server.uri(),
        pypi: server.uri(),
    });
    let spec = TestSpec {
        registry: Some(crate::config::Registry::Pypi),
        package: "mcp-server-fetch".into(),
        version: Some("latest".into()),
        ..TestSpec::default()
    };
    let r = pm.test_package("t", spec.clone(), no_cancel()).await;
    let PackageTestResult::Ok {
        package, version, ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert_eq!(
        (package.as_str(), version.as_str()),
        ("mcp-server-fetch", "2025.4.7")
    );
    let missing = TestSpec {
        package: "nope".into(),
        ..spec
    };
    assert_eq!(
        pm.test_package("t", missing, no_cancel()).await,
        PackageTestResult::NotFound {
            detail: "No PyPI package called “nope”.".into()
        }
    );
}

/// A real test child (a script that never answers) has a pidfile while the
/// test waits for its hello, and none after.
#[cfg(unix)]
#[tokio::test]
async fn a_test_child_has_a_pidfile_while_it_runs() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = FakeRunner::new();
    r.pypi_script = Some("#!/bin/sh\nexec sleep 30\n".into());
    let launcher = ProcessLauncher {
        timings: StopTimings {
            eof_grace: Duration::from_millis(100),
            term_grace: Duration::from_millis(500),
        },
    };
    let pm = package_manager(
        Arc::new(launcher),
        dir.path(),
        Arc::new(r),
        RestartPolicy::default(),
    );
    let run = dir.path().join("run");
    let test_files = || -> Vec<PidFile> {
        std::fs::read_dir(&run)
            .map(|it| {
                it.flatten()
                    .filter(|e| {
                        e.file_name()
                            .to_string_lossy()
                            .starts_with(".package-test.")
                    })
                    .filter_map(|e| serde_json::from_slice(&std::fs::read(e.path()).ok()?).ok())
                    .collect()
            })
            .unwrap_or_default()
    };
    let mut progress = pm.subscribe_progress();
    let spec = TestSpec {
        registry: Some(crate::config::Registry::Pypi),
        package: "server-x".into(),
        version: Some("1.0.0".into()),
        ..TestSpec::default()
    };
    let timeouts = crate::probe::ToolsTimeouts {
        hello: Duration::from_millis(1500),
        list: Duration::from_millis(500),
    };
    let during = async {
        loop {
            let p = progress.recv().await.unwrap();
            if p.phase == ProgressPhase::Hello {
                break;
            }
        }
        let files = test_files();
        assert_eq!(files.len(), 1, "a pidfile during hello");
        assert!(process_start_time(files[0].pid).is_some());
        files[0].pid
    };
    let (result, pid) = tokio::join!(
        pm.test_package_with("t", spec, no_cancel(), timeouts),
        during
    );
    assert!(
        matches!(
            result,
            PackageTestResult::Timeout {
                phase: TimeoutPhase::Hello,
                ..
            }
        ),
        "{result:?}"
    );
    assert!(test_files().is_empty(), "gone after the test");
    assert!(until(Duration::from_secs(5), || process_start_time(pid).is_none()).await);
}

/// A package that starts a web server instead of talking over stdio: no
/// hello, still running, and its (coloured) output names the address.
#[cfg(unix)]
#[tokio::test]
async fn a_web_server_package_is_told_apart_from_a_slow_one() {
    let dir = tempfile::tempdir().unwrap();
    let mut r = FakeRunner::new();
    r.pypi_script = Some(
        "#!/bin/sh\nprintf '\\033[32mINFO\\033[0m:     Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)\\n' >&2\nexec sleep 30\n"
            .into(),
    );
    let launcher = ProcessLauncher {
        timings: StopTimings {
            eof_grace: Duration::from_millis(100),
            term_grace: Duration::from_millis(500),
        },
    };
    let pm = package_manager(
        Arc::new(launcher),
        dir.path(),
        Arc::new(r),
        RestartPolicy::default(),
    );
    let spec = TestSpec {
        registry: Some(crate::config::Registry::Pypi),
        package: "server-x".into(),
        version: Some("1.0.0".into()),
        ..TestSpec::default()
    };
    // A shell can take several seconds to start on a heavily loaded
    // machine, and the line only counts if it's out before the hello gives
    // up. The verdict comes when the hello expires, so this is the test's
    // running time.
    let timeouts = crate::probe::ToolsTimeouts {
        hello: Duration::from_secs(10),
        list: Duration::from_millis(500),
    };
    let result = pm.test_package_with("t", spec, no_cancel(), timeouts).await;
    assert_eq!(
        result,
        PackageTestResult::LooksLikeHttp {
            port: Some(8000),
            log_tail: vec![
                "INFO:     Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)".into()
            ],
        }
    );
}

// ---- web server children (docs/PHASE3.md §10) ----

fn env_port(l: &FakeLauncher, launch: usize) -> Option<u16> {
    l.specs.lock().unwrap()[launch]
        .env
        .iter()
        .find(|(k, _)| k == "PORT")
        .and_then(|(_, v)| v.parse().ok())
}

/// A free port for a test to fix, outside the OS's ephemeral ranges
/// (macOS 49152+, Linux 32768+), so no `free_port` elsewhere in the suite
/// and no outgoing connection can land on it meanwhile.
async fn fixed_test_port() -> u16 {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let seed = std::process::id()
        ^ SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .subsec_nanos();
    loop {
        let p =
            20_000 + ((seed.wrapping_add(NEXT.fetch_add(7919, Ordering::SeqCst))) % 10_000) as u16;
        if !web::port_taken(p).await {
            return p;
        }
    }
}

fn quick_web_policy() -> RestartPolicy {
    RestartPolicy {
        running_after: Duration::from_millis(20),
        ..RestartPolicy::default()
    }
}

async fn running_now(pm: &ProcessManager, name: &str) -> bool {
    until(Duration::from_secs(10), || {
        matches!(state(pm, name), Some(ProcessState::Running { .. }))
    })
    .await
}

#[tokio::test]
async fn a_web_server_child_gets_a_port_and_keeps_it_across_restarts() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let url = pm.ensure("web", web_spec(None, None)).await.unwrap();
    let port = url.port().unwrap();
    assert_eq!(url.as_str(), format!("http://127.0.0.1:{port}/mcp"));
    assert!(running_now(&pm, "web").await, "{:?}", state(&pm, "web"));
    assert_eq!(pm.target("web"), Some(url.clone()));
    assert_eq!(env_port(&l, 0), Some(port), "told its port in PORT");
    let tools = crate::probe::probe_tools(url.as_str(), Default::default(), |_| {})
        .await
        .unwrap();
    assert!(!tools.tools.is_empty());
    assert!(
        pm.inner
            .logs
            .lines("web")
            .iter()
            .any(|l| l.line == format!("Listening on port {port}"))
    );
    // A restart reuses the port, so the route stays as it was.
    pm.restart("web");
    assert!(until(Duration::from_secs(5), || l.launches() == 2).await);
    assert!(running_now(&pm, "web").await);
    assert_eq!(env_port(&l, 1), Some(port));
    assert_eq!(pm.target("web"), Some(url.clone()));
    assert_eq!(
        pm.subscribe_targets().borrow().get("web"),
        Some(&Reach::Up(url.clone()))
    );
    // `ensure` with the same spec: the same child, the same URL.
    assert_eq!(pm.ensure("web", web_spec(None, None)).await.unwrap(), url);
    assert_eq!(l.launches(), 2);
    // A fixed port is used as given.
    let fixed = fixed_test_port().await;
    let u = pm
        .ensure("fixed", web_spec(Some(fixed), None))
        .await
        .unwrap();
    assert_eq!(u.port(), Some(fixed));
    assert!(running_now(&pm, "fixed").await);
    assert_eq!(env_port(&l, 2), Some(fixed));
    pm.stop("web").await;
    assert!(!pm.subscribe_targets().borrow().contains_key("web"));
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
    assert!(pm.subscribe_targets().borrow().is_empty());
}

#[tokio::test]
async fn a_web_server_childs_own_port_and_path_are_found_and_published() {
    let dir = tempfile::tempdir().unwrap();
    let own = web::free_port().unwrap();
    let l = FakeLauncher::new(Act::Web {
        path: "/",
        port: Some(own),
    });
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let mut targets = pm.subscribe_targets();
    let first = pm.ensure("nest", web_spec(None, None)).await.unwrap();
    assert_ne!(first.port(), Some(own));
    assert!(running_now(&pm, "nest").await, "{:?}", state(&pm, "nest"));
    let found: Url = format!("http://127.0.0.1:{own}/").parse().unwrap();
    assert_eq!(pm.target("nest"), Some(found.clone()));
    assert!(
        tokio::time::timeout(
            Duration::from_secs(5),
            targets.wait_for(|m| m.get("nest") == Some(&Reach::Up(found.clone())))
        )
        .await
        .is_ok(),
        "the new address goes out"
    );
    pm.shutdown().await;
}

#[tokio::test]
async fn a_web_server_with_no_mcp_endpoint_fails_naming_the_port() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Web {
        path: "/api/mcp",
        port: None,
    });
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let url = pm.ensure("odd", web_spec(None, None)).await.unwrap();
    let port = url.port().unwrap();
    assert!(
        until(Duration::from_secs(10), || matches!(
            state(&pm, "odd"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await,
        "{:?}",
        state(&pm, "odd")
    );
    let Some(ProcessState::Crashed { message, .. }) = state(&pm, "odd") else {
        unreachable!()
    };
    assert_eq!(
        message,
        format!(
            "Nothing on port {port} answered like an MCP server (mcpwarp tried /mcp, /). The logs may say why."
        )
    );
    assert!(
        until(Duration::from_secs(5), || l.live() == 0).await,
        "stopped"
    );
    assert!(
        matches!(pm.reach("odd"), Some(Reach::Down { .. })),
        "nothing is forwarded to a port nobody owns"
    );
    // The user's path is used as given.
    let u = pm
        .ensure("odd", web_spec(None, Some("/api/mcp")))
        .await
        .unwrap();
    assert_eq!(u.path(), "/api/mcp");
    assert!(running_now(&pm, "odd").await, "{:?}", state(&pm, "odd"));
    assert_eq!(pm.target("odd").unwrap().path(), "/api/mcp");
    pm.shutdown().await;
}

#[tokio::test]
async fn a_web_server_that_never_listens_is_restarted_then_given_up_on() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let policy = RestartPolicy {
        ready_timeout: Duration::from_millis(300),
        backoff: vec![Duration::from_millis(50)],
        crash_cap: 2,
        // Shorter than the wait: a not-ready stop still counts as quick.
        healthy_after: Duration::from_millis(100),
        ..quick_web_policy()
    };
    let pm = manager(l.clone(), dir.path(), policy);
    let seen = record_states(&pm, "mute");
    let url = pm.ensure("mute", web_spec(None, None)).await.unwrap();
    // Not forwarded anywhere while it doesn't listen.
    assert!(matches!(pm.reach("mute"), Some(Reach::Down { .. })));
    assert_eq!(pm.target("mute"), None);
    assert!(
        until(Duration::from_secs(10), || matches!(
            state(&pm, "mute"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await,
        "{:?}",
        state(&pm, "mute")
    );
    assert_eq!(l.launches(), 2);
    assert_eq!(l.live(), 0);
    // Said as what happened, not "it stopped unexpectedly".
    assert!(
        seen.lock().unwrap().iter().any(|s| matches!(
            s,
            ProcessState::Restarting { message: Some(m), .. }
                if m == "Its web address didn't open within 1 s. mcpwarp is trying again."
        )),
        "{:?}",
        seen.lock().unwrap()
    );
    assert_eq!(
        state(&pm, "mute"),
        Some(ProcessState::Crashed {
            last_exit: None,
            message: NEVER_OPENED.into(),
            gave_up: true,
            retry_in_ms: None,
        })
    );
    let port = url.port().unwrap();
    let lines: Vec<String> = pm
        .inner
        .logs
        .lines("mute")
        .into_iter()
        .map(|l| l.line)
        .collect();
    assert!(
        lines.contains(&format!("Nothing listened on port {port} within 1 s")),
        "{lines:?}"
    );
    assert!(
        lines.iter().any(|l| l.starts_with("Restarting in ")),
        "{lines:?}"
    );
    pm.shutdown().await;
}

fn web_test_spec(pkg: &PackageRef, port: Option<u16>, hint: Option<u16>) -> TestSpec {
    TestSpec {
        transport: Transport::Http { port, path: None },
        port_hint: hint,
        ..test_spec(pkg)
    }
}

#[tokio::test]
async fn the_test_step_runs_a_web_server_package() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let mut progress = pm.subscribe_progress();
    let pkg = npm("nest-mcp", "1.0.0");
    let r = pm
        .test_package("t", web_test_spec(&pkg, None, None), no_cancel())
        .await;
    let PackageTestResult::Ok {
        tool_count,
        transport,
        ..
    } = r
    else {
        panic!("{r:?}")
    };
    assert!(tool_count > 0);
    // Discovered path saved; the port isn't, so each start picks a free one.
    assert_eq!(
        transport,
        Transport::Http {
            port: None,
            path: Some("/mcp".into())
        }
    );
    assert!(env_port(&l, 0).is_some());
    assert_eq!(l.live(), 0, "the test child is stopped");
    let mut phases = Vec::new();
    while let Ok(p) = progress.try_recv() {
        if phases.last() != Some(&p.phase) {
            phases.push(p.phase);
        }
    }
    use ProgressPhase::*;
    assert_eq!(
        phases,
        [Resolving, Downloading, Installing, Starting, Hello, Listing]
    );
}

/// The stdio test says "looks like a web server" with the port it named;
/// testing again as a web server works, and the port it insists on is
/// kept since it ignores `PORT`.
#[tokio::test]
async fn looks_like_http_then_testing_it_as_a_web_server_works() {
    let dir = tempfile::tempdir().unwrap();
    let own = web::free_port().unwrap();
    let l = FakeLauncher::new(Act::Web {
        path: "/",
        port: Some(own),
    });
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let pkg = npm("nest-mcp", "1.0.0");
    let short = crate::probe::ToolsTimeouts {
        hello: Duration::from_millis(500),
        list: Duration::from_secs(5),
    };
    let r = pm
        .test_package_with("t1", test_spec(&pkg), no_cancel(), short)
        .await;
    let PackageTestResult::LooksLikeHttp { port, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(port, Some(own));
    let r = pm
        .test_package("t2", web_test_spec(&pkg, None, port), no_cancel())
        .await;
    let PackageTestResult::Ok { transport, .. } = r else {
        panic!("{r:?}")
    };
    assert_eq!(
        transport,
        Transport::Http {
            port: Some(own),
            path: Some("/".into())
        }
    );
    assert_ne!(env_port(&l, 1), Some(own), "it still got a PORT of its own");
    assert_eq!(l.live(), 0);
}

#[tokio::test]
async fn a_web_server_test_says_when_nothing_listens_or_answers() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let pkg = npm("nest-mcp", "1.0.0");
    let short = crate::probe::ToolsTimeouts {
        hello: Duration::from_millis(300),
        list: Duration::from_secs(5),
    };
    let fixed = fixed_test_port().await;
    let r = pm
        .test_package_with(
            "t1",
            web_test_spec(&pkg, Some(fixed), None),
            no_cancel(),
            short,
        )
        .await;
    assert!(
        matches!(r, PackageTestResult::NotListening { port, .. } if port == fixed),
        "{r:?}"
    );
    l.then([Act::Web {
        path: "/api",
        port: None,
    }]);
    let r = pm
        .test_package_with("t2", web_test_spec(&pkg, None, None), no_cancel(), short)
        .await;
    let PackageTestResult::NoEndpoint { port, tried, .. } = &r else {
        panic!("{r:?}")
    };
    assert_eq!(Some(*port), env_port(&l, 1));
    assert_eq!(tried, &["/mcp", "/"]);
    assert_eq!(serde_json::to_value(&r).unwrap()["result"], "no_endpoint");
    assert_eq!(l.live(), 0);
}

/// A web page that answers 200 at `/` isn't an MCP server.
#[tokio::test]
async fn a_plain_web_page_is_no_endpoint_not_a_server() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Html);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let pkg = npm("site", "1.0.0");
    let r = pm
        .test_package("t", web_test_spec(&pkg, None, None), no_cancel())
        .await;
    assert!(
        matches!(&r, PackageTestResult::NoEndpoint { tried, .. } if tried == &["/mcp", "/"]),
        "{r:?}"
    );
    // The same as a server: it never counts as running.
    let url = pm.ensure("site", web_spec(None, None)).await.unwrap();
    assert!(
        until(Duration::from_secs(10), || matches!(
            state(&pm, "site"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await
    );
    assert_eq!(pm.target("site"), None);
    assert_ne!(url.port(), None);
    pm.shutdown().await;
    assert_eq!(l.live(), 0);
}

/// Node's default bind: all interfaces. A fixed port held like that is
/// another program, never the server, and nothing is started on it.
#[tokio::test]
async fn a_fixed_port_another_program_holds_is_an_error_not_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let squatter = std::net::TcpListener::bind(("0.0.0.0", 0)).unwrap();
    let taken = squatter.local_addr().unwrap().port();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        quick_web_policy(),
    );
    pm.ensure("fixed", web_spec(Some(taken), None))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(10), || matches!(
            state(&pm, "fixed"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await,
        "{:?}",
        state(&pm, "fixed")
    );
    let Some(ProcessState::Crashed { message, .. }) = state(&pm, "fixed") else {
        unreachable!()
    };
    assert_eq!(
        message,
        format!(
            "Port {taken} is in use by another program. Close it, or set another port under More options."
        )
    );
    assert_eq!(l.launches(), 0);
    assert!(matches!(pm.reach("fixed"), Some(Reach::Down { .. })));
    // The test step says so too, before starting anything.
    let r = pm
        .test_package(
            "t",
            web_test_spec(&npm("nest-mcp", "1.0.0"), Some(taken), None),
            no_cancel(),
        )
        .await;
    assert_eq!(r, PackageTestResult::PortInUse { port: taken });
    assert_eq!(serde_json::to_value(&r).unwrap()["result"], "port_in_use");
    assert_eq!(l.launches(), 0);
    pm.shutdown().await;
    drop(squatter);
}

/// A hinted port another program already answers on is that program's.
#[tokio::test]
async fn a_hint_another_program_holds_is_not_taken_for_the_server() {
    let dir = tempfile::tempdir().unwrap();
    let other = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let hint = other.local_addr().unwrap().port();
    let l = FakeLauncher::new(Act::Forever);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let short = crate::probe::ToolsTimeouts {
        hello: Duration::from_millis(400),
        list: Duration::from_secs(5),
    };
    let r = pm
        .test_package_with(
            "t",
            web_test_spec(&npm("nest-mcp", "1.0.0"), None, Some(hint)),
            no_cancel(),
            short,
        )
        .await;
    assert!(
        matches!(r, PackageTestResult::NotListening { port, .. } if port != hint),
        "{r:?}"
    );
    drop(other);
}

/// Cancelled before it starts, while waiting for the port, and while
/// finding the path: `cancelled` each time, quickly, with no child left.
#[tokio::test]
async fn a_web_server_test_can_be_cancelled_at_every_step() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Forever);
    let pm = package_manager(
        l.clone(),
        dir.path(),
        Arc::new(FakeRunner::new()),
        RestartPolicy::default(),
    );
    let pkg = npm("nest-mcp", "1.0.0");
    let early = watch::channel(true).1;
    assert_eq!(
        pm.test_package("t0", web_test_spec(&pkg, None, None), early)
            .await,
        PackageTestResult::Cancelled
    );
    assert_eq!(l.launches(), 0);
    // Forever never listens; Hang listens and never answers (discovery).
    for (id, act) in [("t1", Act::Forever), ("t2", Act::Hang)] {
        l.then([act]);
        let (tx, rx) = watch::channel(false);
        let mut progress = pm.subscribe_progress();
        let canceller = tokio::spawn(async move {
            while let Ok(p) = progress.recv().await {
                if p.phase == ProgressPhase::Hello {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(300)).await;
            let _ = tx.send(true);
        });
        let started = Instant::now();
        let r = pm
            .test_package(id, web_test_spec(&pkg, None, None), rx)
            .await;
        assert_eq!(r, PackageTestResult::Cancelled, "{id}");
        assert!(started.elapsed() < Duration::from_secs(5), "{id}");
        assert_eq!(l.live(), 0, "{id}");
        canceller.await.unwrap();
    }
}

/// A settings change on a fixed-port server: the new child waits for the
/// old one to let go of the port, so no fake "it stopped" shows.
#[tokio::test]
async fn a_replaced_fixed_port_child_waits_for_its_predecessor() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let port = fixed_test_port().await;
    pm.ensure("fixed", web_spec(Some(port), None))
        .await
        .unwrap();
    assert!(running_now(&pm, "fixed").await);
    let seen = record_states(&pm, "fixed");
    pm.ensure("fixed", web_spec(Some(port), Some("/mcp")))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(10), || l.launches() == 2).await,
        "{:?} {:?}",
        seen.lock().unwrap(),
        pm.inner
            .logs
            .lines("fixed")
            .iter()
            .map(|l| l.line.clone())
            .collect::<Vec<_>>()
    );
    assert!(
        running_now(&pm, "fixed").await,
        "{:?}",
        seen.lock().unwrap()
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, ProcessState::Restarting { .. })),
        "{:?}",
        seen.lock().unwrap()
    );
    assert_eq!(l.live(), 1);
    pm.shutdown().await;
}

/// A fixed-port server paused and resumed (or removed and added again)
/// while its old child is still stopping: the new child waits for the
/// port, rather than taking the old one for another program.
#[tokio::test]
async fn a_fixed_port_child_resumed_while_the_old_one_stops_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    l.then([Act::SlowStop(Duration::from_millis(500))]);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let port = fixed_test_port().await;
    pm.ensure("fixed", web_spec(Some(port), None))
        .await
        .unwrap();
    assert!(running_now(&pm, "fixed").await);
    let stopping = pm.stop("fixed");
    let seen = record_states(&pm, "fixed");
    pm.ensure("fixed", web_spec(Some(port), None))
        .await
        .unwrap();
    assert!(
        running_now(&pm, "fixed").await,
        "{:?}",
        seen.lock().unwrap()
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, ProcessState::Crashed { .. })),
        "{:?}",
        seen.lock().unwrap()
    );
    stopping.await;
    assert_eq!(l.launches(), 2);
    assert_eq!(l.live(), 1);
    pm.shutdown().await;
}

/// Another server edited onto a fixed port whose child is still stopping
/// (its own old child was a stdio one, on no port): it waits for that
/// port too.
#[tokio::test]
async fn a_server_edited_onto_a_port_still_stopping_waits_for_it() {
    let dir = tempfile::tempdir().unwrap();
    let l = FakeLauncher::new(Act::Mcp);
    l.then([Act::SlowStop(Duration::from_millis(500))]);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let port = fixed_test_port().await;
    pm.ensure("first", web_spec(Some(port), None))
        .await
        .unwrap();
    assert!(running_now(&pm, "first").await);
    pm.ensure("second", spec("srv")).await.unwrap();
    assert!(running_now(&pm, "second").await);
    let stopping = pm.stop("first");
    let seen = record_states(&pm, "second");
    pm.ensure("second", web_spec(Some(port), None))
        .await
        .unwrap();
    assert!(
        until(Duration::from_secs(10), || l.launches() == 3).await,
        "{:?}",
        seen.lock().unwrap()
    );
    assert!(
        running_now(&pm, "second").await,
        "{:?}",
        seen.lock().unwrap()
    );
    assert!(
        !seen
            .lock()
            .unwrap()
            .iter()
            .any(|s| matches!(s, ProcessState::Crashed { .. })),
        "{:?}",
        seen.lock().unwrap()
    );
    stopping.await;
    assert!(until(Duration::from_secs(5), || l.live() == 1).await);
    pm.shutdown().await;
}

/// Real web server children (a script that never listens) have a pidfile
/// while they run, as a server and as a test child, and none after.
#[cfg(unix)]
#[tokio::test]
async fn web_children_have_a_pidfile_until_they_stop() {
    let dir = tempfile::tempdir().unwrap();
    let launcher = ProcessLauncher {
        timings: StopTimings {
            eof_grace: Duration::from_millis(100),
            term_grace: Duration::from_millis(500),
        },
    };
    let mut r = FakeRunner::new();
    r.pypi_script = Some("#!/bin/sh\nexec sleep 30\n".into());
    let policy = RestartPolicy {
        ready_timeout: Duration::from_millis(800),
        crash_cap: 1,
        ..quick_web_policy()
    };
    let pm = package_manager(Arc::new(launcher), dir.path(), Arc::new(r), policy);
    let run = dir.path().join("run");
    let mut s = web_spec(None, None);
    s.command = "sleep".into();
    s.args = vec!["30".into()];
    pm.ensure("nap", s).await.unwrap();
    assert!(until(Duration::from_secs(5), || pidfiles(&run).len() == 1).await);
    let pid = pidfiles(&run)[0].pid;
    assert!(
        until(Duration::from_secs(10), || matches!(
            state(&pm, "nap"),
            Some(ProcessState::Crashed { gave_up: true, .. })
        ))
        .await,
        "{:?}",
        state(&pm, "nap")
    );
    assert!(pidfiles(&run).is_empty());
    assert!(until(Duration::from_secs(5), || process_start_time(pid).is_none()).await);

    let mut progress = pm.subscribe_progress();
    let spec = TestSpec {
        registry: Some(crate::config::Registry::Pypi),
        package: "server-x".into(),
        version: Some("1.0.0".into()),
        transport: Transport::Http {
            port: None,
            path: None,
        },
        ..TestSpec::default()
    };
    let timeouts = crate::probe::ToolsTimeouts {
        hello: Duration::from_millis(1500),
        list: Duration::from_millis(500),
    };
    let during = async {
        loop {
            if progress.recv().await.unwrap().phase == ProgressPhase::Hello {
                break;
            }
        }
        let files = pidfiles(&run);
        assert_eq!(files.len(), 1, "a pidfile while it waits for the port");
        files[0].pid
    };
    let (result, pid) = tokio::join!(
        pm.test_package_with("t", spec, no_cancel(), timeouts),
        during
    );
    assert!(
        matches!(result, PackageTestResult::NotListening { .. }),
        "{result:?}"
    );
    assert!(pidfiles(&run).is_empty(), "gone after the test");
    assert!(until(Duration::from_secs(5), || process_start_time(pid).is_none()).await);
    pm.shutdown().await;
}

fn generation(pm: &ProcessManager, name: &str) -> u64 {
    pm.procs().get(name).unwrap().generation
}

/// A replaced or stopped supervisor's late `set_reach` never changes the
/// targets: not the successor's entry, not a removed one. Then the same
/// with the late writes racing the replacements from another thread: the
/// watch always ends equal to the current child's reach.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_replaced_supervisors_late_reach_never_lands() {
    let dir = tempfile::tempdir().unwrap();
    // Never listens: each child stays Down.
    let l = FakeLauncher::new(Act::Forever);
    let pm = manager(l.clone(), dir.path(), quick_web_policy());
    let stale: Url = "http://127.0.0.1:1/mcp".parse().unwrap();
    pm.ensure("web", web_spec(None, None)).await.unwrap();
    let old = generation(&pm, "web");
    pm.ensure("web", web_spec(None, Some("/x"))).await.unwrap();
    let mut rx = pm.subscribe_targets();
    let current = rx.borrow_and_update().get("web").cloned();
    assert!(matches!(current, Some(Reach::Down { .. })));
    pm.inner.set_reach("web", old, Reach::Up(stale.clone()));
    assert!(
        !rx.has_changed().unwrap(),
        "the old generation's Up never lands"
    );
    assert_eq!(rx.borrow().get("web").cloned(), current);
    let new = generation(&pm, "web");
    pm.stop("web").await;
    pm.inner.set_reach("web", new, Reach::Up(stale.clone()));
    assert!(!pm.subscribe_targets().borrow().contains_key("web"));

    // Racing: late Ups from old generations while children are replaced.
    let inner = pm.inner.clone();
    let stop = Arc::new(AtomicBool::new(false));
    let (stop2, stale2) = (stop.clone(), stale.clone());
    let writer = std::thread::spawn(move || {
        while !stop2.load(Ordering::SeqCst) {
            // Generations before the newest one handed out: all replaced.
            let g = inner.next_gen.load(Ordering::SeqCst);
            for old in g.saturating_sub(4)..g.saturating_sub(1) {
                inner.set_reach("race", old, Reach::Up(stale2.clone()));
            }
        }
    });
    for i in 0..50 {
        let path = format!("/p{i}");
        pm.ensure("race", web_spec(None, Some(&path)))
            .await
            .unwrap();
    }
    stop.store(true, Ordering::SeqCst);
    writer.join().unwrap();
    let mine = pm.reach("race");
    assert_eq!(pm.subscribe_targets().borrow().get("race").cloned(), mine);
    assert!(matches!(mine, Some(Reach::Down { .. })), "{mine:?}");
    pm.shutdown().await;
}

// ---- probe_tools against children of each protocol era ----

/// `probe_tools` against a 3-tool fake child of `era` that takes `boot` to
/// start answering, through the bridge's HTTP handling with `bridge_cfg` and
/// `hello` for the probe. Also returns what reached the bridge over HTTP, in
/// order (the HTTP method, or the JSON-RPC method of a POST).
async fn probe_era_logged(
    era: stdio_bridge::testing::FakeEra,
    boot: Option<Duration>,
    bridge_cfg: stdio_bridge::BridgeConfig,
    hello: Duration,
) -> (
    Result<crate::probe::ToolsInfo, crate::probe::ToolsError>,
    Vec<String>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (rd, wr, task) = FakeServer::pipe(FakeConfig {
        era,
        boot,
        ..FakeConfig::default()
    });
    let bridge = Bridge::new(rd, wr, bridge_cfg, stdio_bridge::no_events());
    let log = Arc::new(Mutex::new(Vec::<String>::new()));
    let (b, seen) = (bridge.clone(), log.clone());
    let web = tokio::spawn(stdio_bridge::testing::serve_http(
        listener,
        "/mcp".to_owned(),
        move |req| {
            let (b, seen) = (b.clone(), seen.clone());
            async move {
                let rpc = serde_json::from_slice::<Value>(req.body())
                    .ok()
                    .and_then(|v| v["method"].as_str().map(str::to_owned));
                seen.lock()
                    .unwrap()
                    .push(rpc.unwrap_or_else(|| req.method().to_string()));
                b.handle(req).await
            }
        },
    ));
    let timeouts = crate::probe::ToolsTimeouts {
        hello,
        list: Duration::from_secs(5),
    };
    let r =
        crate::probe::probe_tools(&format!("http://127.0.0.1:{port}/mcp"), timeouts, |_| {}).await;
    web.abort();
    task.abort();
    let log = log.lock().unwrap().clone();
    (r, log)
}

/// The child turns down the bridge's own `initialize` as 2026 only, so the
/// probe's `server/discover` reaches it.
#[tokio::test]
async fn a_modern_child_is_listed_through_discover() {
    let (t, log) = probe_era_logged(
        stdio_bridge::testing::FakeEra::Modern,
        None,
        stdio_bridge::BridgeConfig::default(),
        Duration::from_secs(2),
    )
    .await;
    let t = t.unwrap();
    assert_eq!(t.info.protocol_version.as_deref(), Some("2026-07-28"));
    assert!(t.tools.iter().any(|n| n == "echo"), "{:?}", t.tools);
    assert_eq!(log, ["server/discover", "tools/list"]);
}

#[tokio::test]
async fn a_legacy_child_that_errors_before_initialize_is_listed_after_fallback() {
    let (t, log) = probe_era_logged(
        stdio_bridge::testing::FakeEra::Legacy,
        None,
        stdio_bridge::BridgeConfig::default(),
        Duration::from_secs(2),
    )
    .await;
    let t = t.unwrap();
    assert_ne!(t.info.protocol_version.as_deref(), Some("2026-07-28"));
    assert!(t.tools.iter().any(|n| n == "echo"), "{:?}", t.tools);
    // Refused at once by the bridge, then the 2025 handshake, and the probe's
    // session ended.
    assert_eq!(
        log,
        [
            "server/discover",
            "initialize",
            "notifications/initialized",
            "tools/list",
            "DELETE"
        ]
    );
}

#[tokio::test]
async fn a_child_that_speaks_both_versions_is_listed_over_v1() {
    for era in [
        stdio_bridge::testing::FakeEra::Dual,
        stdio_bridge::testing::FakeEra::DualStudio,
    ] {
        let (t, log) = probe_era_logged(
            era,
            None,
            stdio_bridge::BridgeConfig::default(),
            Duration::from_secs(2),
        )
        .await;
        let t = t.unwrap();
        assert_eq!(
            t.info.protocol_version.as_deref(),
            Some("2025-11-25"),
            "{era:?}"
        );
        assert!(t.tools.iter().any(|n| n == "echo"), "{:?}", t.tools);
        assert_eq!(
            log,
            [
                "server/discover",
                "initialize",
                "notifications/initialized",
                "tools/list",
                "DELETE"
            ]
        );
    }
}

/// A modern child that has not answered the bridge's own `initialize` in time
/// is taken for a legacy one for now, and the probe's `initialize` waits for
/// the same answer. Once booted the child turns it down with -32022, which
/// makes the child modern, and the probe retries `server/discover`.
#[tokio::test]
async fn a_modern_child_that_boots_slowly_is_found() {
    let (t, log) = probe_era_logged(
        stdio_bridge::testing::FakeEra::Modern,
        Some(Duration::from_millis(1500)),
        stdio_bridge::BridgeConfig {
            probe_timeout: Duration::from_millis(300),
            ..stdio_bridge::BridgeConfig::default()
        },
        Duration::from_secs(8),
    )
    .await;
    let t = t.unwrap();
    assert_eq!(t.info.protocol_version.as_deref(), Some("2026-07-28"));
    assert!(t.tools.iter().any(|n| n == "echo"), "{:?}", t.tools);
    assert_eq!(
        log,
        [
            "server/discover",
            "initialize",
            "server/discover",
            "tools/list"
        ]
    );
}

#[tokio::test]
async fn a_legacy_child_that_ignores_discover_is_listed() {
    let (t, _) = probe_era_logged(
        stdio_bridge::testing::FakeEra::LegacySilent,
        None,
        stdio_bridge::BridgeConfig::default(),
        Duration::from_secs(2),
    )
    .await;
    let t = t.unwrap();
    assert_ne!(t.info.protocol_version.as_deref(), Some("2026-07-28"));
    assert!(t.tools.iter().any(|n| n == "echo"), "{:?}", t.tools);
}
