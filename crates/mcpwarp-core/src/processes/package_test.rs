//! The package test step (docs/PHASE3.md §4, "Test step"): resolve the
//! version, install (or reuse), start a temporary bridge and child that
//! nothing is registered for, `initialize` + `tools/list` through the
//! bridge, then stop it and keep the install for the Add that follows.

use std::collections::{BTreeMap, VecDeque};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::Serialize;
use stdio_bridge::{BridgeEvent, Endpoint, EventSink};
use tokio::sync::watch;

use super::packages::registry::{Lookup, MissReason};
use super::packages::{
    self, Cancel, InstallError, PackageProgress, PackageRef, Pick, ProgressPhase,
};
use super::{Exit, NO_PROGRAM, ProcessManager, spawn_error};
use crate::config::{Registry, exact_version, valid_package_name};
use crate::probe::{self, McpServerInfo, ToolsError, ToolsPhase, ToolsTimeouts};

/// What the form tests (or installs, with `install_only`).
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
    /// Install only (Add without a test): stop before starting it.
    pub install_only: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TimeoutPhase {
    Install,
    Hello,
    Listing,
}

/// `log_tail` is the last [`packages::TAIL`] lines of the installer's or
/// the server's own output.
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
    },
    /// `install_only`: installed, not started.
    Installed {
        package: String,
        version: String,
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
    Cancelled,
}

/// Tool names returned at most.
pub const TOOL_NAMES: usize = 20;
/// Start to `initialize` answer. Servers that start a web server instead
/// never answer, so this is kept short; each request's own client timeout
/// is 5 s past it (`probe::rpc`).
pub const HELLO_TIMEOUT: Duration = Duration::from_secs(20);

/// Whether a server's output reads like a web server starting (`listening
/// on port 3000`, `Uvicorn running on http://127.0.0.1:8000`, Nest's
/// `Mapped {/, POST} route`): `None` if not, else the first plausible port
/// it names. A bare URL isn't a sign (servers print the APIs they call);
/// lines about stdio, stdin or stdout are a stdio server talking.
pub fn http_chatter(lines: &[String]) -> Option<Option<u16>> {
    const SIGNS: [&str; 7] = [
        "listening",
        "mapped {",
        "started on",
        "server running",
        "running on http",
        "listening on http",
        "available at http",
    ];
    let mut seen = false;
    let mut port = None;
    for line in lines {
        let l = line.to_ascii_lowercase();
        if ["stdio", "stdin", "stdout"].iter().any(|s| l.contains(s)) {
            continue;
        }
        let named = named_port(&l);
        if named.is_some() || SIGNS.iter().any(|s| l.contains(s)) {
            seen = true;
            let in_url = ["http://", "https://"].iter().find_map(|scheme| {
                l.match_indices(scheme)
                    .find_map(|(i, s)| url_port(&l[i + s.len()..]))
            });
            port = port.or(in_url).or(named);
        }
    }
    seen.then_some(port)
}

/// `port 3000` as a word of its own (not `report 2026`, `support 12`).
fn named_port(l: &str) -> Option<u16> {
    l.match_indices("port ").find_map(|(i, s)| {
        let word_start = l[..i]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_alphanumeric());
        word_start.then(|| number(&l[i + s.len()..])).flatten()
    })
}

/// `host:port/…` (also `[::1]:port`) → the port.
fn url_port(rest: &str) -> Option<u16> {
    let authority = rest.split(['/', ' ', ')', ',']).next()?;
    let (host, port) = authority.rsplit_once(':')?;
    if host.is_empty() {
        return None;
    }
    number(port)
}

/// 2–5 digits making a port a server would listen on (80 and up).
fn number(s: &str) -> Option<u16> {
    let digits: String = s.chars().take_while(char::is_ascii_digit).collect();
    if !(2..=5).contains(&digits.len()) {
        return None;
    }
    digits.parse::<u16>().ok().filter(|p| *p >= 80)
}

struct Tail(Mutex<VecDeque<String>>);

impl Tail {
    fn new() -> Arc<Self> {
        Arc::new(Self(Mutex::new(VecDeque::new())))
    }

    fn push(&self, line: &str) {
        let mut t = self.0.lock().unwrap_or_else(|e| e.into_inner());
        if t.len() == packages::TAIL {
            t.pop_front();
        }
        t.push_back(line.to_owned());
    }

    fn lines(&self) -> Vec<String> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .cloned()
            .collect()
    }
}

enum Outcome {
    Probe(Result<probe::ToolsInfo, ToolsError>),
    Died(stdio_bridge::Exit),
    Cancelled,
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
        let bin = match packages::pick_bin(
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
        if spec.install_only {
            return PackageTestResult::Installed { package, version };
        }

        emit(ProgressPhase::Starting, None);
        let endpoint = match Endpoint::bind(inner.bridge.clone()).await {
            Ok(e) => e,
            Err(e) => {
                return PackageTestResult::InstallFailed {
                    detail: format!("Couldn't open a local port for the test: {e}."),
                    log_tail: vec![],
                };
            }
        };
        let cwd = spec
            .cwd
            .clone()
            .unwrap_or_else(|| inner.work_dir(".package-test"));
        let launch = inner.assemble(Some(&prepared), &package, &spec.args, spec.env.clone(), cwd);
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
        let mut child = match inner.launcher.launch(launch, &endpoint, events) {
            Ok(c) => c,
            Err(e) => {
                return PackageTestResult::InstallFailed {
                    detail: spawn_error(&program, &e),
                    log_tail: vec![],
                };
            }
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
        let url = endpoint.url();
        let outcome = {
            let probe = probe::probe_tools(&url, timeouts, |p| {
                emit(
                    match p {
                        ToolsPhase::Hello => ProgressPhase::Hello,
                        ToolsPhase::Listing => ProgressPhase::Listing,
                    },
                    None,
                );
            });
            tokio::select! {
                r = probe => Outcome::Probe(r),
                exit = child.wait() => Outcome::Died(exit),
                () = cancel.cancelled() => Outcome::Cancelled,
            }
        };
        // A failed answer is often the child dying under it: say that instead.
        let outcome = match outcome {
            Outcome::Probe(Err(
                e @ (ToolsError::NotMcp { .. } | ToolsError::Unreachable { .. }),
            )) => match tokio::time::timeout(Duration::from_secs(1), child.wait()).await {
                Ok(exit) => Outcome::Died(exit),
                Err(_) => Outcome::Probe(Err(e)),
            },
            o => o,
        };
        let _ = child.stop().await;
        super::pidfile::remove(&inner.dirs.run, &pid_key);
        drop(endpoint);
        let log_tail = tail.lines();
        match outcome {
            Outcome::Probe(Ok(t)) => PackageTestResult::Ok {
                package,
                version,
                server_info: t.info,
                tool_count: t.tools.len(),
                tool_names: t.tools.into_iter().take(TOOL_NAMES).collect(),
            },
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
            )) => PackageTestResult::NotMcp { detail, log_tail },
            Outcome::Died(exit) => PackageTestResult::Exited {
                exit: Exit::from(&exit),
                log_tail,
            },
            Outcome::Cancelled => PackageTestResult::Cancelled,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn lines(s: &[&str]) -> Vec<String> {
        s.iter().map(|l| (*l).to_owned()).collect()
    }

    #[test]
    fn web_servers_are_told_from_stdio_servers() {
        let nest = lines(&[
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [NestFactory] Starting Nest application...",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [RoutesResolver] McpController {/}:",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [RouterExplorer] Mapped {/, POST} route +2ms",
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [NestApplication] Nest application successfully started +1ms",
        ]);
        assert_eq!(http_chatter(&nest), Some(None));
        let express = lines(&["Loaded 12 tools", "MCP server listening on port 3000"]);
        assert_eq!(http_chatter(&express), Some(Some(3000)));
        let uvicorn = lines(&[
            "INFO:     Started server process [4242]",
            "INFO:     Waiting for application startup.",
            "INFO:     Application startup complete.",
            "INFO:     Uvicorn running on http://127.0.0.1:8000 (Press CTRL+C to quit)",
        ]);
        assert_eq!(http_chatter(&uvicorn), Some(Some(8000)));
        // The address beats a port named elsewhere; IPv6 works too.
        assert_eq!(
            http_chatter(&lines(&[
                "port 99999 is taken, trying another",
                "Server running at http://[::1]:5173/"
            ])),
            Some(Some(5173))
        );
        assert_eq!(
            http_chatter(&lines(&["Started on PORT 8080"])),
            Some(Some(8080))
        );
        // Normal stdio servers, including ones that say "server running".
        let stdio = lines(&[
            "Secure MCP Filesystem Server running on stdio",
            "Allowed directories: [ '/Users/me/Documents' ]",
            "GitHub MCP Server running on stdio",
            "Starting server with 3 tools",
            "Using API key from GITHUB_PERSONAL_ACCESS_TOKEN",
            "Error: missing token, see the README",
        ]);
        assert_eq!(http_chatter(&stdio), None);
        assert_eq!(http_chatter(&[]), None);
        // "port" only as a word of its own, and only a port from 80 up.
        assert_eq!(http_chatter(&lines(&["support 12 file types"])), None);
        assert_eq!(http_chatter(&lines(&["report 2026"])), None);
        assert_eq!(http_chatter(&lines(&["retrying in port 12 s"])), None);
        // A URL it talks to isn't one it serves; `route` alone says nothing.
        assert_eq!(
            http_chatter(&lines(&["Connecting to Ollama at http://localhost:11434"])),
            None
        );
        assert_eq!(http_chatter(&lines(&["registered tool plan_route"])), None);
        assert_eq!(
            http_chatter(&lines(&[
                "Reading requests from stdin, answering on stdout"
            ])),
            None
        );
        // https too.
        assert_eq!(
            http_chatter(&lines(&["Listening on https://0.0.0.0:8443"])),
            Some(Some(8443))
        );
        assert_eq!(
            http_chatter(&lines(&["Docs available at http://localhost:4000/docs"])),
            Some(Some(4000))
        );
    }
}
