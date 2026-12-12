//! The package test step (docs/PHASE3.md §4, "Test step"): resolve the
//! version, install (or reuse), start a temporary bridge and child that
//! nothing is registered for, `initialize` + `tools/list` through the
//! bridge, then stop it and keep the install for the Add that follows.
//! A web server package (§10) runs without the bridge: the test waits for
//! its port, finds the MCP path, and probes it there.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use stdio_bridge::{BridgeEvent, Endpoint, EventSink};
use tokio::sync::watch;

use super::packages::registry::{Lookup, MissReason};
use super::packages::{Cancel, InstallError, PackageProgress, PackageRef, Pick, ProgressPhase};
use super::web::{self, Tail, http_chatter};
use super::{Exit, NO_PROGRAM, ProcessManager, spawn_error};
use crate::config::{Registry, Transport, exact_version, valid_package_name};
use crate::probe::{self, McpServerInfo, ToolsError, ToolsPhase, ToolsTimeouts};

/// What the form tests.
#[derive(Clone, Debug, Default)]
pub struct TestSpec {
    pub registry: Option<Registry>,
    pub package: String,
    /// Empty or a tag: the latest.
    pub version: Option<String>,
    pub command: Option<String>,
    pub args: Vec<String>,
    /// Values typed in the form; nothing is saved yet.
    pub env: BTreeMap<String, String>,
    pub cwd: Option<PathBuf>,
    pub transport: Transport,
    /// Web server mode: a port an earlier test saw it announce, also
    /// watched while waiting for it to listen (it still gets `PORT`).
    pub port_hint: Option<u16>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutPhase {
    Install,
    Hello,
    Listing,
}

/// Which program this computer wouldn't start.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum StartPhase {
    /// The installer: this copy of mcpwarp's own tools, not the package.
    Install,
    /// The package's program.
    Start,
}

/// `log_tail` is the last [`packages::TAIL`](super::packages::TAIL) lines
/// of the installer's or the server's own output.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum PackageTestResult {
    Ok {
        package: String,
        version: String,
        server_info: McpServerInfo,
        tool_count: usize,
        /// The first [`TOOL_NAMES`].
        tool_names: Vec<String>,
        /// How it ran, to save with it: for a web server the path it
        /// answered at, and the port only if it's fixed (set by the user,
        /// or the program ignores `PORT`).
        transport: Transport,
    },
    /// More than one program and none named like the package.
    ChooseCommand {
        package: String,
        version: String,
        options: Vec<String>,
    },
    /// No such package (or version) on the registry.
    NotFound {
        detail: String,
    },
    InstallFailed {
        detail: String,
        log_tail: Vec<String>,
    },
    /// A program couldn't be started at all (not found, not allowed, no
    /// local port for it); `detail` says why. Nothing ran, so there is no
    /// output. Testing again helps only when the cause was passing (no
    /// free port); a program the computer won't run stays that way until
    /// the user fixes it.
    StartFailed {
        phase: StartPhase,
        detail: String,
    },
    /// The server stopped before it answered (often a missing key).
    Exited {
        exit: Exit,
        log_tail: Vec<String>,
    },
    NotMcp {
        detail: String,
        log_tail: Vec<String>,
    },
    Timeout {
        phase: TimeoutPhase,
        log_tail: Vec<String>,
    },
    /// No hello in time, the child still running and its output reads like
    /// a web server's: it serves HTTP on `port` instead of stdio.
    LooksLikeHttp {
        port: Option<u16>,
        log_tail: Vec<String>,
    },
    /// Web server mode: the fixed `port` is another program's; nothing
    /// was started.
    PortInUse {
        port: u16,
    },
    /// Web server mode: nothing listened on `port` within the hello time.
    NotListening {
        port: u16,
        log_tail: Vec<String>,
    },
    /// Web server mode: it listens on `port`, but no path `tried` there
    /// answered like an MCP server.
    NoEndpoint {
        port: u16,
        tried: Vec<String>,
        log_tail: Vec<String>,
    },
    Cancelled,
}

/// Tool names returned at most.
pub const TOOL_NAMES: usize = 20;
/// Start to first answer (`server/discover` or `initialize`). The stdio
/// bridge forwards an `initialize` to a server silent on its probe only at
/// the 15 s probe deadline, which leaves the server about 10 s. The probe's
/// own timer bounds each request; the HTTP client's timeout sits 5 s behind
/// it as a backstop (`probe::exchange`). A web server package gets as long
/// to start listening. Tuned with the bridge's `BridgeConfig::init_hold`:
/// 25 s = the 5 s discover budget + its 20 s.
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(25);

enum Outcome {
    Probe(Result<probe::ToolsInfo, ToolsError>),
    /// Web server mode: probed at `addr` + `path`.
    Served {
        result: Result<probe::ToolsInfo, ToolsError>,
        addr: SocketAddr,
        path: String,
    },
    NotListening,
    NoEndpoint {
        addr: SocketAddr,
        tried: Vec<String>,
    },
    Died(stdio_bridge::Exit),
    Cancelled,
}

/// A web server test's port: the one it's told in `PORT`, and whether
/// the user fixed it.
struct WebPort {
    port: u16,
    fixed: bool,
    path: Option<String>,
}

impl ProcessManager {
    /// Runs the test step. Progress goes out as [`PackageProgress`] with
    /// `test_id`; `cancel` (set to `true`) ends it at any point.
    pub async fn test_package(
        &self,
        test_id: &str,
        spec: TestSpec,
        cancel: watch::Receiver<bool>,
    ) -> PackageTestResult {
        let timeouts = ToolsTimeouts {
            hello: HELLO_TIMEOUT,
            ..ToolsTimeouts::default()
        };
        self.test_package_with(test_id, spec, cancel, timeouts)
            .await
    }

    pub(crate) async fn test_package_with(
        &self,
        test_id: &str,
        spec: TestSpec,
        cancel: watch::Receiver<bool>,
        timeouts: ToolsTimeouts,
    ) -> PackageTestResult {
        let inner = &self.inner;
        // The server's own lines carry whatever phase the test is in.
        let current = Arc::new(Mutex::new(ProgressPhase::Resolving));
        let emit = |phase: ProgressPhase, line: Option<String>| {
            *current.lock().unwrap_or_else(|e| e.into_inner()) = phase;
            let _ = inner.progress.send(PackageProgress {
                test_id: Some(test_id.to_owned()),
                name: None,
                phase,
                line,
            });
        };
        let mut cancel = Cancel::new(cancel);
        // Cancelled before it began: nothing is looked up, installed or started.
        if cancel.is_cancelled() {
            return PackageTestResult::Cancelled;
        }
        let Some(registry) = spec.registry else {
            return PackageTestResult::NotFound {
                detail: "Choose npm or PyPI.".into(),
            };
        };
        // Checked here too, not only by the callers: the name reaches argv
        // and the install dir.
        if !valid_package_name(registry, spec.package.trim()) {
            return PackageTestResult::NotFound {
                detail: format!(
                    "“{}” isn't a {} package name.",
                    spec.package.trim(),
                    match registry {
                        Registry::Npm => "npm",
                        Registry::Pypi => "PyPI",
                    }
                ),
            };
        }
        // The callers check it in the user's words; this is the backstop.
        if let Err(e) = spec.transport.validate() {
            return PackageTestResult::InstallFailed {
                detail: e.to_string(),
                log_tail: vec![],
            };
        }
        emit(ProgressPhase::Resolving, None);
        let wanted = spec
            .version
            .as_deref()
            .map(str::trim)
            .filter(|v| exact_version(registry, v));
        let (package, version) = match wanted {
            Some(v) => (spec.package.trim().to_owned(), v.to_owned()),
            None => {
                let lookup = self.lookup(registry, &spec.package, None);
                let found = tokio::select! {
                    l = lookup => l,
                    () = cancel.cancelled() => return PackageTestResult::Cancelled,
                };
                match found {
                    Lookup::Found(f) => (f.package, f.version),
                    Lookup::Missing(m) if m.reason == MissReason::Offline => {
                        return PackageTestResult::InstallFailed {
                            detail: m.detail,
                            log_tail: vec![],
                        };
                    }
                    Lookup::Missing(m) => return PackageTestResult::NotFound { detail: m.detail },
                }
            }
        };
        let pkg = PackageRef {
            registry,
            package: package.clone(),
            version: version.clone(),
        };
        // Kept from GC from before the install until a server uses it (or
        // the next test): the Add that follows runs from it.
        *inner.tested.lock().unwrap_or_else(|e| e.into_inner()) = Some(pkg.key());
        let install_tail = Tail::new();
        let progress = |phase: ProgressPhase, line: Option<String>| {
            if let Some(l) = &line {
                install_tail.push(l);
            }
            emit(phase, line);
        };
        let installed = match inner
            .installs
            .ensure(&pkg, inner.install_env(), &progress, cancel.clone_signal())
            .await
        {
            Ok(i) => i,
            Err(InstallError::Cancelled) => return PackageTestResult::Cancelled,
            Err(InstallError::Timeout { tail }) => {
                return PackageTestResult::Timeout {
                    phase: TimeoutPhase::Install,
                    log_tail: tail,
                };
            }
            Err(InstallError::NotStarted(detail)) => {
                return PackageTestResult::StartFailed {
                    phase: StartPhase::Install,
                    detail,
                };
            }
            Err(e) => {
                let mut log_tail = e.tail();
                if log_tail.is_empty() {
                    log_tail = install_tail.lines();
                }
                return PackageTestResult::InstallFailed {
                    detail: e.to_string(),
                    log_tail,
                };
            }
        };
        let bin = match super::packages::pick_bin(
            registry,
            &package,
            &installed.bins,
            spec.command.as_deref(),
        ) {
            Pick::One(b) => b.clone(),
            Pick::Choose(options) => {
                return PackageTestResult::ChooseCommand {
                    package,
                    version,
                    options,
                };
            }
            Pick::None => {
                return PackageTestResult::InstallFailed {
                    detail: NO_PROGRAM.into(),
                    log_tail: vec![],
                };
            }
        };
        let prepared = match installed.prepare(&bin, &inner.runtimes) {
            Ok(p) => p,
            Err(detail) => {
                return PackageTestResult::InstallFailed {
                    detail,
                    log_tail: vec![],
                };
            }
        };

        emit(ProgressPhase::Starting, None);
        let not_started = |detail: String| PackageTestResult::StartFailed {
            phase: StartPhase::Start,
            detail,
        };
        let no_port = |e: std::io::Error| {
            not_started(format!("Couldn't open a local port for the test: {e}."))
        };
        // A bridge for a stdio server; a port for a web server.
        let (endpoint, web) = match &spec.transport {
            Transport::Stdio => match Endpoint::bind(inner.bridge.clone()).await {
                Ok(e) => (Some(e), None),
                Err(e) => return no_port(e),
            },
            Transport::Http { port, path } => {
                let chosen = match port {
                    // Another program on it would look like the server.
                    Some(p) if web::port_taken(*p).await => {
                        return PackageTestResult::PortInUse { port: *p };
                    }
                    Some(p) => *p,
                    None => match web::pick_port().await {
                        Ok(p) => p,
                        Err(e) => return no_port(e),
                    },
                };
                let w = WebPort {
                    port: chosen,
                    fixed: port.is_some(),
                    path: path.clone(),
                };
                (None, Some(w))
            }
        };
        // A hint that another program already answers on is that program.
        let foreign = match (&web, spec.port_hint) {
            (Some(_), Some(h)) => web::listening_now([h]).await,
            _ => Vec::new(),
        };
        let cwd = spec
            .cwd
            .clone()
            .unwrap_or_else(|| inner.work_dir(".package-test"));
        let port_env = web
            .as_ref()
            .map(|w| ("PORT".to_owned(), w.port.to_string()));
        let launch = inner.assemble(
            Some(&prepared),
            &package,
            &spec.args,
            spec.env.clone().into_iter().chain(port_env),
            cwd,
        );
        let tail = Tail::new();
        let events: EventSink = {
            let tail = tail.clone();
            let progress = inner.progress.clone();
            let test_id = test_id.to_owned();
            let current = current.clone();
            Arc::new(move |e| {
                let line = match e {
                    BridgeEvent::Stderr(l)
                    | BridgeEvent::StdoutNoise(l)
                    | BridgeEvent::ServerLog(l) => l,
                    _ => return,
                };
                tail.push(&line);
                let phase = *current.lock().unwrap_or_else(|e| e.into_inner());
                let _ = progress.send(PackageProgress {
                    test_id: Some(test_id.clone()),
                    name: None,
                    phase,
                    line: Some(line),
                });
            })
        };
        let program = launch.program.clone();
        let launched = match &endpoint {
            Some(ep) => inner.launcher.launch(launch, ep, events),
            None => inner.launcher.launch_web(launch, events),
        };
        let mut child = match launched {
            Ok(c) => c,
            Err(e) => return not_started(spawn_error(&program, &e)),
        };
        // Like a server's: a crash of mcpwarp leaves a pidfile the next
        // start (or a Quit that runs out of time) sweeps.
        let pid_key = format!(
            ".package-test.{}",
            inner
                .next_gen
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
        );
        super::pidfile::write(&inner.dirs.run, &pid_key, child.pid(), &program);
        let on_phase = |p: ToolsPhase| {
            emit(
                match p {
                    ToolsPhase::Hello => ProgressPhase::Hello,
                    ToolsPhase::Listing => ProgressPhase::Listing,
                },
                None,
            );
        };
        let outcome = match (&endpoint, &web) {
            (Some(ep), _) => {
                let url = ep.url();
                let probe = probe::probe_tools(&url, timeouts, on_phase);
                tokio::select! {
                    r = probe => Outcome::Probe(r),
                    exit = child.wait() => Outcome::Died(exit),
                    () = cancel.cancelled() => Outcome::Cancelled,
                }
            }
            (None, Some(w)) => {
                // "Saying hello" covers waiting for the port and the first probe.
                let served = async {
                    emit(ProgressPhase::Hello, None);
                    let Some(addr) = web::wait_listening(
                        w.port,
                        spec.port_hint,
                        &foreign,
                        &tail,
                        timeouts.hello,
                    )
                    .await
                    else {
                        return Outcome::NotListening;
                    };
                    let path = match web::find_endpoint(addr, w.path.as_deref()).await {
                        Ok(p) => p,
                        Err(tried) => return Outcome::NoEndpoint { addr, tried },
                    };
                    let url = web::local_url(addr, &path);
                    let result = probe::probe_tools(url.as_str(), timeouts, on_phase).await;
                    Outcome::Served { result, addr, path }
                };
                tokio::select! {
                    o = served => o,
                    exit = child.wait() => Outcome::Died(exit),
                    () = cancel.cancelled() => Outcome::Cancelled,
                }
            }
            (None, None) => unreachable!("a stdio test has a bridge"),
        };
        // A failed answer is often the child dying under it: say that instead.
        let outcome = match outcome {
            Outcome::Probe(Err(
                e @ (ToolsError::NotMcp { .. } | ToolsError::Unreachable { .. }),
            )) => match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
                Ok(exit) => Outcome::Died(exit),
                Err(_) => Outcome::Probe(Err(e)),
            },
            Outcome::Served {
                result: Err(e @ (ToolsError::NotMcp { .. } | ToolsError::Unreachable { .. })),
                addr,
                path,
            } => match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
                Ok(exit) => Outcome::Died(exit),
                Err(_) => Outcome::Served {
                    result: Err(e),
                    addr,
                    path,
                },
            },
            o => o,
        };
        let _ = child.stop().await;
        super::pidfile::remove(&inner.dirs.run, &pid_key);
        drop(endpoint);
        let log_tail = tail.lines();
        let ok = |t: probe::ToolsInfo, transport: Transport| PackageTestResult::Ok {
            package: package.clone(),
            version: version.clone(),
            server_info: t.info,
            tool_count: t.tools.len(),
            tool_names: t.tools.into_iter().take(TOOL_NAMES).collect(),
            transport,
        };
        match outcome {
            Outcome::Probe(Ok(t)) => ok(t, Transport::Stdio),
            Outcome::Probe(Err(ToolsError::Timeout { phase })) => match phase {
                // Still running but never said hello: often a web server.
                ToolsPhase::Hello => match http_chatter(&log_tail) {
                    Some(port) => PackageTestResult::LooksLikeHttp { port, log_tail },
                    None => PackageTestResult::Timeout {
                        phase: TimeoutPhase::Hello,
                        log_tail,
                    },
                },
                ToolsPhase::Listing => PackageTestResult::Timeout {
                    phase: TimeoutPhase::Listing,
                    log_tail,
                },
            },
            Outcome::Probe(Err(
                ToolsError::NotMcp { detail } | ToolsError::Unreachable { detail },
            ))
            | Outcome::Served {
                result: Err(ToolsError::NotMcp { detail } | ToolsError::Unreachable { detail }),
                ..
            } => PackageTestResult::NotMcp { detail, log_tail },
            Outcome::Served {
                result: Ok(t),
                addr,
                path,
            } => {
                let w = web.as_ref().expect("a web server test");
                // A program that ignored `PORT` keeps the port it chose.
                let fixed = w.fixed || addr.port() != w.port;
                ok(
                    t,
                    Transport::Http {
                        port: fixed.then_some(addr.port()),
                        path: Some(path),
                    },
                )
            }
            Outcome::Served {
                result: Err(ToolsError::Timeout { phase }),
                ..
            } => PackageTestResult::Timeout {
                phase: match phase {
                    ToolsPhase::Hello => TimeoutPhase::Hello,
                    ToolsPhase::Listing => TimeoutPhase::Listing,
                },
                log_tail,
            },
            Outcome::NotListening => PackageTestResult::NotListening {
                port: web.as_ref().map_or(0, |w| w.port),
                log_tail,
            },
            Outcome::NoEndpoint { addr, tried } => PackageTestResult::NoEndpoint {
                port: addr.port(),
                tried: tried
                    .iter()
                    .filter_map(|u| url::Url::parse(u).ok().map(|u| u.path().to_owned()))
                    .collect(),
                log_tail,
            },
            Outcome::Died(exit) => PackageTestResult::Exited {
                exit: Exit::from(&exit),
                log_tail,
            },
            Outcome::Cancelled => PackageTestResult::Cancelled,
        }
    }
}
