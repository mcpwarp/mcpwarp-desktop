//! The stdio bridge and the endpoint probe against real MCP SDK servers and
//! clients (TypeScript `@modelcontextprotocol/sdk` 1.x and
//! `@modelcontextprotocol/server`/`client` 2.x, Python `mcp` 1.x and 2.x),
//! with the bundled Node.js and uv. Network, so gated: `MCPWARP_SDK_E2E=1`
//! after `pnpm runtimes` (or `MCPWARP_RUNTIMES_DIR=<stage>`):
//!
//! ```sh
//! MCPWARP_SDK_E2E=1 cargo test -p mcpwarp-core --test sdk_e2e -- --nocapture
//! ```
//!
//! Versions are pinned under `tests/sdk_e2e/`; results are in
//! `docs/SDK-E2E.md`. Everything (installs, caches, uv's Python, the tap
//! logs) goes under a temp dir. Run it without `HTTP_PROXY`-style variables:
//! `probe_http` honours system proxies.
//!
//! Each case binds its own endpoint in front of a fresh child, started
//! through `stdin-tap.mjs` so the test can count what the bridge wrote to
//! it, and runs its steps in order. Cases run side by side. What follows
//! from our bridge and probe is asserted: the bridge's own `server/discover`
//! is the child's first line, and its answer decides one MCP version for the
//! whole process, whichever client arrives first. The `M-` cases run both
//! orders of every client pair; the `S-` cases hold the child's stdin past
//! the probe's deadline; the `O-` cases set the MCP version, so the bridge
//! sends no `server/discover` at all.

use std::collections::VecDeque;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use mcpwarp_core::probe::{ProbeResult, ToolsInfo, ToolsTimeouts, probe_http, probe_tools};
use mcpwarp_core::processes::Runtimes;
use serde_json::Value;
use stdio_bridge::{
    BridgeConfig, BridgeEvent, Endpoint, EventSink, LaunchSpec, McpVersion, StdioServer,
    StopTimings, VersionChoice,
};
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::Command;
use tokio::sync::Notify;
use tokio::task::JoinSet;

const GATE: &str = "MCPWARP_SDK_E2E";
const CLIENT_LIMIT: Duration = Duration::from_secs(90);
const INSTALL_LIMIT: Duration = Duration::from_secs(600);
const CASE_LIMIT: Duration = Duration::from_secs(300);
/// Every fixture server prints `e2e-<name> ready ...` on stderr once it can serve.
const READY_LINE: &str = " ready";
const READY_LIMIT: Duration = Duration::from_secs(60);
const STDERR_TAIL: usize = 20;
/// On Windows a child that outlasts this is terminated and exits with 1,
/// so it is well above a slow runner's wind-down.
const STOP_EOF_GRACE: Duration = Duration::from_secs(8);
const BRIDGE_PROBE_NAME: &str = "mcpwarp-stdio-bridge";
const MODERN: &str = "2026-07-28";
/// The bridge's probe deadline in a [`Start::Late`] case.
const LATE_PROBE_TIMEOUT: Duration = Duration::from_secs(1);
/// The bridge's note for a server set to MCP v2 that does not speak it.
const NOT_V2: &str = "This server is set to MCP v2 (protocol 2026-07-28), but it does not speak it. Set its MCP version to Automatic in Settings.";
/// The bridge's note for a server set to MCP v1 that accepts only 2026-07-28.
const NOT_V1: &str = "This server is set to MCP v1, but it does not speak it: it accepts only MCP v2 (protocol 2026-07-28). Set its MCP version to Automatic in Settings.";

fn stage() -> PathBuf {
    if let Some(d) = std::env::var_os("MCPWARP_RUNTIMES_DIR").filter(|v| !v.is_empty()) {
        return PathBuf::from(d);
    }
    let name = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "darwin-arm64",
        ("windows", "x86_64") => "win32-x64",
        ("linux", "x86_64") => "linux-x64",
        other => panic!("no runtimes stage for {other:?}"),
    };
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../../src-tauri/runtimes")
        .join(name)
}

fn fixtures() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sdk_e2e")
}

fn venv_python(dir: &Path) -> PathBuf {
    let rel = if cfg!(windows) {
        "Scripts/python.exe"
    } else {
        "bin/python"
    };
    dir.join(".venv").join(rel)
}

struct Out {
    code: Option<i32>,
    stdout: String,
    stderr: String,
}

/// Runs to the end or is killed at `limit`.
async fn run(
    program: &Path,
    args: &[String],
    cwd: Option<&Path>,
    envs: &[(&str, &OsStr)],
    limit: Duration,
) -> Out {
    let mut cmd = Command::new(program);
    cmd.args(args)
        .stdin(std::process::Stdio::null())
        .kill_on_drop(true);
    if let Some(cwd) = cwd {
        cmd.current_dir(cwd);
    }
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let out = tokio::time::timeout(limit, cmd.output())
        .await
        .unwrap_or_else(|_| panic!("{} timed out after {limit:?}: {args:?}", program.display()))
        .unwrap_or_else(|e| panic!("{}: {e}", program.display()));
    Out {
        code: out.status.code(),
        stdout: String::from_utf8_lossy(&out.stdout).into_owned(),
        stderr: String::from_utf8_lossy(&out.stderr).into_owned(),
    }
}

fn path_arg(p: &Path) -> String {
    p.to_str().expect("utf-8 path").to_owned()
}

struct Env {
    node: PathBuf,
    ts1: PathBuf,
    ts2: PathBuf,
    py1: PathBuf,
    py2: PathBuf,
    tmp: PathBuf,
}

async fn npm_ci(node: &Path, npm_cli: &Path, tmp: &Path, name: &str) -> PathBuf {
    let dir = tmp.join(name);
    std::fs::create_dir_all(&dir).unwrap();
    for f in ["package.json", "package-lock.json"] {
        std::fs::copy(fixtures().join(name).join(f), dir.join(f)).unwrap();
    }
    let cache = tmp.join("npm-cache");
    let out = run(
        node,
        &[
            path_arg(npm_cli),
            "ci".into(),
            "--ignore-scripts".into(),
            "--no-audit".into(),
            "--no-fund".into(),
        ],
        Some(&dir),
        &[("npm_config_cache", cache.as_os_str())],
        INSTALL_LIMIT,
    )
    .await;
    assert_eq!(out.code, Some(0), "npm ci {name}: {}", out.stderr);
    dir
}

async fn uv_venv(uv: &Path, tmp: &Path, name: &str) -> PathBuf {
    let dir = tmp.join(name);
    let (cache, pythons) = (tmp.join("uv-cache"), tmp.join("uv-python"));
    let envs = [
        ("UV_CACHE_DIR", cache.as_os_str()),
        ("UV_PYTHON_INSTALL_DIR", pythons.as_os_str()),
    ];
    let venv = dir.join(".venv");
    let out = run(
        uv,
        &[
            "venv".into(),
            "--python".into(),
            "3.13".into(),
            "--managed-python".into(),
            "-q".into(),
            path_arg(&venv),
        ],
        None,
        &envs,
        INSTALL_LIMIT,
    )
    .await;
    assert_eq!(out.code, Some(0), "uv venv {name}: {}", out.stderr);
    let py = venv_python(&dir);
    let out = run(
        uv,
        &[
            "pip".into(),
            "install".into(),
            "-q".into(),
            "--compile-bytecode".into(),
            "--require-hashes".into(),
            "--python".into(),
            path_arg(&py),
            "-r".into(),
            path_arg(&fixtures().join(name).join("requirements.txt")),
        ],
        None,
        &envs,
        INSTALL_LIMIT,
    )
    .await;
    assert_eq!(out.code, Some(0), "uv pip install {name}: {}", out.stderr);
    py
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Server {
    /// `@modelcontextprotocol/sdk` 1.32.2 `McpServer`: 2025 only.
    Ts1,
    /// `@modelcontextprotocol/server` 2.4.0 `serveStdio`, `legacy: 'serve'`.
    Ts2,
    /// The same with `legacy: 'reject'`: 2026 only.
    Ts2x,
    /// `mcp` 1.30.0 `FastMCP`: 2025 only.
    Py1,
    /// `mcp` 2.3.0 `MCPServer`.
    Py2,
}

impl Server {
    fn name(self) -> &'static str {
        match self {
            Server::Ts1 => "ts1",
            Server::Ts2 => "ts2",
            Server::Ts2x => "ts2x",
            Server::Py1 => "py1",
            Server::Py2 => "py2",
        }
    }

    fn command(self, env: &Env) -> Vec<String> {
        let f = fixtures();
        let node = path_arg(&env.node);
        match self {
            Server::Ts1 => vec![
                node,
                path_arg(&f.join("ts-v1-server.mjs")),
                path_arg(&env.ts1),
            ],
            Server::Ts2 | Server::Ts2x => vec![
                node,
                path_arg(&f.join("ts-v2-server.mjs")),
                path_arg(&env.ts2),
                if self == Server::Ts2 {
                    "serve"
                } else {
                    "reject"
                }
                .into(),
            ],
            Server::Py1 | Server::Py2 => vec![
                path_arg(if self == Server::Py1 {
                    &env.py1
                } else {
                    &env.py2
                }),
                "-I".into(),
                path_arg(&f.join("py-server.py")),
            ],
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Client {
    /// TypeScript SDK 1.x: 2025 only.
    C1,
    /// TypeScript SDK 2.x, `versionNegotiation: {mode: 'auto'}`: probes, falls back.
    C2a,
    /// The same, then `subscriptions/listen` and a `list_changed`.
    C2aListen,
    /// TypeScript SDK 2.x pinned to 2026-07-28: no fallback.
    C2p,
    /// TypeScript SDK 2.x with its default mode: the 2025 handshake.
    C2l,
    /// Python `mcp` 2.x `Client`, default mode `auto`.
    Cpy,
}

impl Client {
    fn name(self) -> &'static str {
        match self {
            Client::C1 => "c1",
            Client::C2a => "c2a",
            Client::C2aListen => "c2a+listen",
            Client::C2p => "c2p",
            Client::C2l => "c2l",
            Client::Cpy => "cpy",
        }
    }

    fn command(self, env: &Env, url: &str) -> (PathBuf, Vec<String>) {
        let f = fixtures();
        let ts = |gen_: &str, dir: &Path, mode: &str, extra: &[&str]| {
            let mut a = vec![
                path_arg(&f.join("ts-client.mjs")),
                gen_.into(),
                path_arg(dir),
                url.into(),
                mode.into(),
            ];
            a.extend(extra.iter().map(|s| s.to_string()));
            (env.node.clone(), a)
        };
        match self {
            Client::C1 => ts("v1", &env.ts1, "legacy", &[]),
            Client::C2a => ts("v2", &env.ts2, "auto", &[]),
            Client::C2aListen => ts("v2", &env.ts2, "auto", &["--listen"]),
            Client::C2p => ts("v2", &env.ts2, MODERN, &[]),
            Client::C2l => ts("v2", &env.ts2, "legacy", &[]),
            Client::Cpy => (
                env.py2.clone(),
                vec!["-I".into(), path_arg(&f.join("py-client.py")), url.into()],
            ),
        }
    }
}

struct ClientRun {
    client: Client,
    code: Option<i32>,
    lines: Vec<Value>,
    stderr: String,
}

impl ClientRun {
    fn http(&self) -> Vec<&Value> {
        self.lines.iter().filter(|l| l["kind"] == "http").collect()
    }

    fn line(&self, kind: &str) -> Option<&Value> {
        self.lines.iter().find(|l| l["kind"] == kind)
    }

    fn worked(&self) -> bool {
        self.code == Some(0) && self.line("call").is_some_and(|c| c["progressCount"] == 3)
    }

    fn version(&self) -> Option<String> {
        self.line("connected")?["protocolVersion"]
            .as_str()
            .map(str::to_owned)
    }

    fn error(&self) -> Option<String> {
        self.line("error").or_else(|| self.line("fatal")).map(|e| {
            e["message"]
                .as_str()
                .or(e["error"].as_str())
                .unwrap_or("")
                .to_owned()
        })
    }

    fn posts(&self, rpc: &str) -> Vec<&Value> {
        self.http()
            .into_iter()
            .filter(|h| h["verb"] == "POST" && h["rpc"] == rpc)
            .collect()
    }

    /// `server/discover` refused, then `initialize` sent.
    fn fell_back(&self) -> bool {
        let http = self.http();
        let refused = http.iter().position(|h| {
            h["rpc"] == "server/discover" && h["status"].as_u64().is_some_and(|s| s >= 400)
        });
        refused.is_some_and(|i| http[i..].iter().any(|h| h["rpc"] == "initialize"))
    }

    fn statuses(&self) -> String {
        let http = self.http();
        if http.is_empty() {
            return "no HTTP log".into();
        }
        http.iter()
            .map(|h| {
                format!(
                    "{} {} {}",
                    h["verb"].as_str().unwrap_or("?"),
                    h["rpc"].as_str().unwrap_or("-"),
                    h["status"]
                )
            })
            .collect::<Vec<_>>()
            .join(" > ")
    }

    fn texts(&self) -> impl Iterator<Item = &str> {
        self.lines
            .iter()
            .flat_map(|l| [l["body"].as_str(), l["message"].as_str()])
            .flatten()
    }
}

/// What a client gets from a server. It depends on the server's MCP version
/// and the kind of client only; the matrix checks every order of every pair
/// against it.
#[derive(Clone, Copy)]
enum Outcome {
    /// c1 on MCP v1.
    Works,
    /// c2a on MCP v1: its `server/discover` refused, then a 2025 session.
    FallsBack,
    /// c2p on MCP v1: it has no fallback.
    PinFails,
    /// c1 on MCP v2.
    RefusedByTheBridge,
    /// c2a or c2p on MCP v2.
    Modern,
}

/// The MCP version the bridge serves a matrix server as.
#[derive(Clone, Copy)]
enum Era {
    V1,
    V2,
}

/// The matrix's clients and what each gets from a server served as `era`.
fn expected(era: Era) -> [(Client, Outcome); 3] {
    match era {
        Era::V1 => [
            (Client::C1, Outcome::Works),
            (Client::C2a, Outcome::FallsBack),
            (Client::C2p, Outcome::PinFails),
        ],
        Era::V2 => [
            (Client::C1, Outcome::RefusedByTheBridge),
            (Client::C2a, Outcome::Modern),
            (Client::C2p, Outcome::Modern),
        ],
    }
}

/// An arrival-order case: its server's MCP version and what its two clients
/// get, in the order they run.
struct Matrix {
    era: Era,
    outcomes: [Outcome; 2],
}

/// How a case's child gets its stdin.
#[derive(PartialEq)]
enum Start {
    /// As the bridge writes it.
    Prompt,
    /// Held by the tap until the first `initialize`, which the bridge sends
    /// no earlier than its probe's deadline, so the deadline passes before
    /// the child has read anything.
    Late,
}

enum Step {
    Client(Client),
    /// `probe_http` then `probe_tools` on the bridge's URL.
    Probe,
    Wait(Duration),
}

struct ProbeRun {
    http: ProbeResult,
    http_ms: u128,
    tools: Result<ToolsInfo, mcpwarp_core::probe::ToolsError>,
    tools_ms: u128,
}

enum Done {
    Client(ClientRun),
    Probe(ProbeRun),
}

struct Tapped {
    method: String,
    bridge: bool,
    enveloped: bool,
}

struct Case {
    id: String,
    server: Server,
    setting: VersionChoice,
    matrix: Option<Matrix>,
    done: Vec<Done>,
    tapped: Vec<Tapped>,
    tap_error: Option<String>,
    notes: Vec<String>,
    /// What the bridge reported, in order.
    versions: Vec<McpVersion>,
    stderr_lines: usize,
    era_lines: Vec<String>,
    exit: stdio_bridge::Exit,
}

impl Case {
    fn clients(&self) -> Vec<&ClientRun> {
        self.done
            .iter()
            .filter_map(|d| match d {
                Done::Client(c) => Some(c),
                Done::Probe(_) => None,
            })
            .collect()
    }

    fn probes(&self) -> Vec<&ProbeRun> {
        self.done
            .iter()
            .filter_map(|d| match d {
                Done::Probe(p) => Some(p),
                Done::Client(_) => None,
            })
            .collect()
    }

    /// `server/discover` lines the bridge wrote.
    fn bridge_probes(&self) -> usize {
        self.tapped
            .iter()
            .filter(|t| t.bridge && t.method == "server/discover")
            .count()
    }

    fn client_discovers(&self) -> usize {
        self.tapped
            .iter()
            .filter(|t| !t.bridge && t.method == "server/discover")
            .count()
    }

    /// `notifications/cancelled` lines on the child's stdin as
    /// (from the bridge with its 2026 metadata, without any metadata).
    fn cancellations(&self) -> (usize, usize) {
        let cancelled = || {
            self.tapped
                .iter()
                .filter(|t| t.method == "notifications/cancelled")
        };
        (
            cancelled().filter(|t| t.bridge).count(),
            cancelled().filter(|t| !t.enveloped).count(),
        )
    }

    fn child_saw(&self, method: &str) -> bool {
        self.tapped.iter().any(|t| t.method == method)
    }

    /// The first line on the child's stdin is the bridge's own `server/discover`.
    fn first_line_is_the_bridge_probe(&self) -> bool {
        self.tapped
            .first()
            .is_some_and(|t| t.bridge && t.method == "server/discover")
    }
}

/// Every case sends its child at least the bridge's probe or a client's
/// first message, so a missing or empty log is a broken tap, not a quiet
/// child.
fn parse_tap(path: &Path) -> Result<Vec<Tapped>, String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("tap log {} unreadable: {e}", path.display()))?;
    let tapped: Vec<Tapped> = text
        .lines()
        .filter_map(|l| {
            let v: Value = serde_json::from_str(l).ok()?;
            let name = v["params"]["_meta"]["io.modelcontextprotocol/clientInfo"]["name"].as_str();
            Some(Tapped {
                method: v["method"].as_str()?.to_owned(),
                bridge: name == Some(BRIDGE_PROBE_NAME),
                enveloped: name.is_some(),
            })
        })
        .collect();
    if tapped.is_empty() {
        return Err(format!("tap log {} has no JSON-RPC lines", path.display()));
    }
    Ok(tapped)
}

async fn run_client(env: &Env, client: Client, url: &str) -> ClientRun {
    let (program, args) = client.command(env, url);
    let loopback = OsStr::new("127.0.0.1,localhost");
    let envs = [("NO_PROXY", loopback), ("no_proxy", loopback)];
    let out = run(&program, &args, None, &envs, CLIENT_LIMIT).await;
    ClientRun {
        client,
        code: out.code,
        lines: out
            .stdout
            .lines()
            .filter_map(|l| serde_json::from_str(l).ok())
            .collect(),
        stderr: out.stderr,
    }
}

async fn run_probe(url: &str) -> ProbeRun {
    let started = Instant::now();
    let http = probe_http(url).await;
    let http_ms = started.elapsed().as_millis();
    let started = Instant::now();
    let tools = probe_tools(url, ToolsTimeouts::default(), |_| {}).await;
    ProbeRun {
        http,
        http_ms,
        tools,
        tools_ms: started.elapsed().as_millis(),
    }
}

/// A case to run.
struct Plan {
    id: String,
    server: Server,
    start: Start,
    setting: VersionChoice,
    matrix: Option<Matrix>,
    steps: Vec<Step>,
}

async fn run_case(env: Arc<Env>, plan: Plan) -> Case {
    let Plan {
        id,
        server,
        start,
        setting,
        matrix,
        steps,
    } = plan;
    let tap_log = env.tmp.join(format!("{id}.tap.log"));
    let mut command = vec![
        path_arg(&fixtures().join("stdin-tap.mjs")),
        path_arg(&tap_log),
    ];
    let mut config = BridgeConfig {
        mcp_version: setting,
        ..BridgeConfig::default()
    };
    if start == Start::Late {
        command.extend(["--hold-until".into(), "initialize".into()]);
        config.probe_timeout = LATE_PROBE_TIMEOUT;
    }
    command.push("--".into());
    command.extend(server.command(&env));
    let spec = LaunchSpec {
        program: path_arg(&env.node),
        args: command,
        ..LaunchSpec::default()
    };

    let notes = Arc::new(Mutex::new(Vec::new()));
    let versions = Arc::new(Mutex::new(Vec::new()));
    let era_lines = Arc::new(Mutex::new(Vec::new()));
    let stderr_lines = Arc::new(Mutex::new(0usize));
    let ready = Arc::new(Notify::new());
    let stderr_tail = Arc::new(Mutex::new(VecDeque::new()));
    let early_exit = Arc::new(Mutex::new(None));
    let sink: EventSink = {
        let (notes, versions, era_lines, stderr_lines, ready, stderr_tail, early_exit) = (
            notes.clone(),
            versions.clone(),
            era_lines.clone(),
            stderr_lines.clone(),
            ready.clone(),
            stderr_tail.clone(),
            early_exit.clone(),
        );
        Arc::new(move |e| match e {
            BridgeEvent::Note(n) => notes.lock().unwrap().push(n),
            BridgeEvent::McpVersion(v) => versions.lock().unwrap().push(v),
            BridgeEvent::Stderr(l) => {
                *stderr_lines.lock().unwrap() += 1;
                {
                    let mut tail = stderr_tail.lock().unwrap();
                    if tail.len() == STDERR_TAIL {
                        tail.pop_front();
                    }
                    tail.push_back(l.clone());
                }
                if l.starts_with("e2e-") && l.contains(READY_LINE) {
                    ready.notify_one();
                }
                if l.contains("factory era=") || l.contains("onerror") {
                    era_lines.lock().unwrap().push(l);
                }
            }
            BridgeEvent::Exited(exit) => {
                *early_exit.lock().unwrap() = Some(exit);
                ready.notify_one();
            }
            _ => {}
        })
    };
    let tail_text = move || {
        let tail: &VecDeque<String> = &stderr_tail.lock().unwrap();
        tail.iter().cloned().collect::<Vec<_>>().join("\n")
    };
    let endpoint = Endpoint::bind(config).await.unwrap();
    let timings = StopTimings {
        eof_grace: STOP_EOF_GRACE,
        ..StopTimings::default()
    };
    let child = StdioServer::start(&spec, &endpoint, timings, sink).unwrap();
    let url = endpoint.url();

    // The core probe gives `server/discover` 3 s; a child still starting
    // would make it fall back to `initialize` and pin a dual-era server to 2025.
    tokio::time::timeout(READY_LIMIT, ready.notified())
        .await
        .unwrap_or_else(|_| {
            panic!(
                "{id}: the child printed no `{READY_LINE}` line on stderr within {READY_LIMIT:?}; last stderr:\n{}",
                tail_text()
            )
        });
    if let Some(exit) = early_exit.lock().unwrap().as_ref() {
        panic!(
            "{id}: the child exited before it was ready: {exit:?}; last stderr:\n{}",
            tail_text()
        );
    }

    let mut done = Vec::new();
    for step in steps {
        match step {
            Step::Client(c) => done.push(Done::Client(run_client(&env, c, &url).await)),
            Step::Probe => done.push(Done::Probe(run_probe(&url).await)),
            Step::Wait(d) => tokio::time::sleep(d).await,
        }
    }
    let exit = tokio::time::timeout(Duration::from_secs(20), child.stop())
        .await
        .unwrap_or_else(|_| panic!("{id}: the child did not stop"));
    drop(endpoint);
    let take = |m: &Mutex<Vec<String>>| std::mem::take(&mut *m.lock().unwrap());
    let stderr_count = *stderr_lines.lock().unwrap();
    let (tapped, tap_error) = match parse_tap(&tap_log) {
        Ok(t) => (t, None),
        Err(e) => (Vec::new(), Some(e)),
    };
    let versions = std::mem::take(&mut *versions.lock().unwrap());
    Case {
        id,
        server,
        setting,
        matrix,
        done,
        tapped,
        tap_error,
        notes: take(&notes),
        versions,
        stderr_lines: stderr_count,
        era_lines: take(&era_lines),
        exit,
    }
}

fn describe(case: &Case) -> String {
    let mut s = format!(
        "--- {} on {:?}, set to {:?}\n",
        case.id, case.server, case.setting
    );
    for d in &case.done {
        match d {
            Done::Client(c) => {
                s += &format!(
                    "  {:<10} exit {:?} | {} | negotiated {} | progress {}{}\n",
                    c.client.name(),
                    c.code,
                    c.statuses(),
                    c.version().as_deref().unwrap_or("-"),
                    c.line("call")
                        .map_or(0, |l| l["progressCount"].as_u64().unwrap_or(0)),
                    if c.fell_back() {
                        " | FELL BACK to initialize"
                    } else {
                        ""
                    },
                );
                if c.client == Client::C2aListen
                    && let Some(open) = c.line("listenOpen")
                {
                    s += &format!(
                        "             listen: honored {} | list_changed {} | closed {}\n",
                        open["honored"],
                        c.line("listChanged").is_some(),
                        c.line("listenClosed")
                            .map_or(Value::Null, |l| l["how"].clone()),
                    );
                }
                if let Some(e) = c.error() {
                    s += &format!("             error: {}\n", clip(&e, 300));
                }
                for h in c
                    .http()
                    .iter()
                    .filter(|h| h["status"].as_u64() >= Some(400))
                {
                    s += &format!(
                        "             {} {} -> {} {}\n",
                        h["rpc"].as_str().unwrap_or("-"),
                        h["status"],
                        h["ctype"].as_str().unwrap_or("-"),
                        clip(h["body"].as_str().unwrap_or(""), 300),
                    );
                }
            }
            Done::Probe(p) => {
                s += &format!("  probe_http  ({} ms): {:?}\n", p.http_ms, p.http);
                s += &format!("  probe_tools ({} ms): {:?}\n", p.tools_ms, p.tools);
            }
        }
    }
    let mut methods: Vec<(String, usize)> = Vec::new();
    for t in &case.tapped {
        let name = if t.bridge {
            format!("{} (bridge)", t.method)
        } else {
            t.method.clone()
        };
        match methods.iter_mut().find(|(m, _)| *m == name) {
            Some((_, n)) => *n += 1,
            None => methods.push((name, 1)),
        }
    }
    s += &format!(
        "  child stdin: {}\n",
        methods
            .iter()
            .map(|(m, n)| format!("{m} x{n}"))
            .collect::<Vec<_>>()
            .join(", ")
    );
    s += &format!(
        "  bridge probes {}, client discovers {}, stderr lines {}, stop {:?}\n",
        case.bridge_probes(),
        case.client_discovers(),
        case.stderr_lines,
        case.exit.code.map(|c| format!("exit {c}")).or(case
            .exit
            .signal
            .as_ref()
            .map(|s| format!("signal {s}")))
    );
    for l in &case.era_lines {
        s += &format!("  child: {l}\n");
    }
    for n in &case.notes {
        s += &format!("  bridge note: {n}\n");
    }
    s += &format!("  bridge versions: {:?}\n", case.versions);
    s
}

fn clip(s: &str, n: usize) -> String {
    let flat = s.replace('\n', " ");
    match flat.char_indices().nth(n) {
        Some((i, _)) => format!("{}...", &flat[..i]),
        None => flat,
    }
}

struct Checks<'a> {
    id: &'a str,
    failed: Vec<String>,
}

impl Checks<'_> {
    fn that(&mut self, ok: bool, what: impl FnOnce() -> String) {
        if !ok {
            self.failed.push(format!("{}: {}", self.id, what()));
        }
    }
}

fn probed(p: &ProbeRun, name: &str, tools: &[&str]) -> Result<Option<String>, String> {
    let ProbeResult::Ok(info) = &p.http else {
        return Err(format!("probe_http: {:?}", p.http));
    };
    if info.name.as_deref() != Some(name) {
        return Err(format!("probe_http named {:?}", info.name));
    }
    let t = p
        .tools
        .as_ref()
        .map_err(|e| format!("probe_tools: {e:?}"))?;
    let mut got = t.tools.clone();
    got.sort();
    if got != tools {
        return Err(format!("probe_tools listed {got:?}"));
    }
    Ok(info.protocol_version.clone())
}

fn check(case: &Case) -> Vec<String> {
    let mut c = Checks {
        id: &case.id,
        failed: Vec::new(),
    };
    let clients = case.clients();

    // A -32020 on a 2026 probe makes the TypeScript v2 client fall back to
    // `initialize` quietly, so it is looked for in every logged body and error.
    for run in &clients {
        for t in run.texts() {
            c.that(
                !t.contains("-32020")
                    && !(t.contains("Missing") && t.contains("clientCapabilities")),
                || {
                    format!(
                        "{} saw a header or envelope error: {}",
                        run.client.name(),
                        clip(t, 200)
                    )
                },
            );
        }
        c.that(
            run.http().iter().all(|h| h["status"].as_u64() < Some(500)),
            || format!("{} got a 5xx: {}", run.client.name(), run.statuses()),
        );
    }
    c.that(case.tap_error.is_none(), || {
        case.tap_error.clone().unwrap_or_default()
    });
    if case.setting == VersionChoice::Automatic {
        c.that(case.first_line_is_the_bridge_probe(), || {
            format!(
                "the child's first line is {:?}, not the bridge's server/discover",
                case.tapped.first().map(|t| &t.method)
            )
        });
    } else {
        c.that(case.bridge_probes() == 0, || {
            format!("bridge probes {} under the setting", case.bridge_probes())
        });
    }
    // The tap exits non-zero when the child dies by a signal, so 0 means
    // the child saw stdin close and left on its own.
    c.that(case.exit.code == Some(0), || {
        format!(
            "the child did not exit cleanly on stdin EOF: {:?}",
            case.exit
        )
    });

    let readable = |run: &ClientRun| {
        let inits = run.posts("initialize");
        run.code != Some(0)
            && run.error().is_some_and(|e| e.contains(MODERN))
            && !inits.is_empty()
            && inits.iter().all(|h| h["status"] == 400)
    };
    let modern_stateless = |c: &mut Checks, run: &ClientRun| {
        c.that(run.worked(), || {
            format!("2026 client failed: {:?}", run.error())
        });
        c.that(run.version().as_deref() == Some(MODERN), || {
            format!("negotiated {:?}", run.version())
        });
        c.that(
            !run.fell_back() && run.posts("initialize").is_empty(),
            || format!("fell back: {}", run.statuses()),
        );
        let discovers = run.posts("server/discover");
        c.that(
            !discovers.is_empty()
                && discovers.iter().all(|h| h["status"] == 200)
                && run.http().iter().all(|h| h["session"] == "no"),
            || format!("not stateless: {}", run.statuses()),
        );
    };

    // A 2025 client on an MCP v2 server: the bridge's own -32022 as a 400 that
    // names 2026-07-28, and no `initialize` ever reaches the child.
    let refused_by_the_bridge = |c: &mut Checks, run: &ClientRun| {
        c.that(readable(run), || {
            format!(
                "{}: {:?} {}",
                run.client.name(),
                run.error(),
                run.statuses()
            )
        });
        let inits = run.posts("initialize");
        c.that(
            !inits.is_empty()
                && inits.iter().all(|h| {
                    h["body"].as_str().is_some_and(|t| {
                        t.contains("-32022")
                            && t.contains("This server speaks MCP v2 (protocol 2026-07-28)")
                    })
                }),
            || "400 body is not the bridge's -32022".into(),
        );
        c.that(!case.child_saw("initialize"), || {
            "an initialize reached a 2026 child".into()
        });
        // Only a server whose own answer made it MCP v2 may also speak v1.
        let tail = if case.setting == VersionChoice::Automatic {
            "(protocol 2026-07-28). If the server also supports v1, set its MCP version to v1 in Settings."
        } else {
            "(protocol 2026-07-28)."
        };
        let refused: Vec<&String> = case
            .notes
            .iter()
            .filter(|n| n.contains(" uses MCP v1 and was refused: this server speaks MCP v2 "))
            .collect();
        c.that(
            !refused.is_empty() && refused.iter().all(|n| n.ends_with(tail)),
            || format!("refused-client notes {refused:?}"),
        );
    };

    // A dual-era client on an MCP v1 server: its first exchange is a
    // `server/discover` refused with 400, then a 2025 session that works.
    let falls_back = |c: &mut Checks, run: &ClientRun| {
        c.that(run.worked() && run.fell_back(), || {
            format!("{}: {}", run.client.name(), run.statuses())
        });
        c.that(
            run.http()
                .first()
                .is_some_and(|h| h["rpc"] == "server/discover" && h["status"] == 400),
            || format!("discover answer: {}", run.statuses()),
        );
        c.that(run.version().is_some_and(|v| v.starts_with("2025")), || {
            format!("negotiated {:?}", run.version())
        });
    };

    if let Some(m) = &case.matrix {
        c.that(clients.len() == m.outcomes.len(), || {
            format!("{} clients ran", clients.len())
        });
        for (run, outcome) in clients.iter().zip(m.outcomes) {
            match outcome {
                Outcome::Works => c.that(run.worked(), || {
                    format!("{}: {:?}", run.client.name(), run.error())
                }),
                Outcome::FallsBack => falls_back(&mut c, run),
                Outcome::PinFails => {
                    c.that(
                        run.code != Some(0) && run.error().is_some_and(|e| e.contains(MODERN)),
                        || format!("c2p on a 2025 server: {:?}", run.error()),
                    );
                    c.that(run.posts("initialize").is_empty(), || {
                        "pinned client sent initialize".into()
                    });
                }
                Outcome::RefusedByTheBridge => refused_by_the_bridge(&mut c, run),
                Outcome::Modern => modern_stateless(&mut c, run),
            }
        }
        c.that(case.bridge_probes() == 1, || {
            format!("bridge probes {}", case.bridge_probes())
        });
        if let Era::V1 = m.era {
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a 2025 child".into()
            });
        }
        return c.failed;
    }
    match case.id.as_str() {
        "P2" => {
            c.that(clients.iter().all(|r| r.worked()), || {
                "a client failed".into()
            });
            c.that(clients[0].fell_back() && clients[1].fell_back(), || {
                "a 2026 client did not fall back".into()
            });
            // The one probe settled the verdict for every client after it;
            // c1 sends no discover.
            c.that(case.bridge_probes() == 1, || {
                format!("bridge probes {}", case.bridge_probes())
            });
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a 2025 child".into()
            });
        }
        "P3" => {
            let (a, b) = (clients[0], clients[1]);
            modern_stateless(&mut c, a);
            let tools_call = a.posts("tools/call");
            c.that(
                !tools_call.is_empty()
                    && tools_call.iter().all(|h| {
                        h["mcpMethod"] == "tools/call"
                            && h["mcpName"].is_string()
                            && h["protoHdr"] == MODERN
                    }),
                || format!("2026 headers: {tools_call:?}"),
            );
            c.that(
                a.line("listenOpen")
                    .is_some_and(|l| l["honored"]["toolsListChanged"] == true)
                    && a.line("listChanged").is_some()
                    && a.http().iter().any(|h| {
                        h["verb"] == "POST"
                            && h["rpc"] == "subscriptions/listen"
                            && h["status"] == 200
                    }),
                || "listen did not deliver".into(),
            );
            refused_by_the_bridge(&mut c, b);
            c.that(case.cancellations() == (1, 0), || {
                format!(
                    "(bridge-enveloped, bare) cancellations at the child: {:?}",
                    case.cancellations()
                )
            });
        }
        "P6" => {
            let (a, b) = (clients[0], clients[1]);
            modern_stateless(&mut c, a);
            refused_by_the_bridge(&mut c, b);
            c.that(case.cancellations() == (1, 0), || {
                format!(
                    "(bridge-enveloped, bare) cancellations at the child: {:?}",
                    case.cancellations()
                )
            });
        }
        "P8" => {
            let r = clients[0];
            c.that(r.worked(), || format!("cpy: {:?} {}", r.error(), r.stderr));
            // The Python client logs no HTTP, so the child's stdin says it fell back.
            c.that(case.child_saw("initialize"), || {
                "cpy never reached the child's initialize".into()
            });
            c.that(case.bridge_probes() == 1, || {
                format!("bridge probes {}", case.bridge_probes())
            });
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a 2025 child".into()
            });
        }
        "P9" => {
            let r = clients[0];
            c.that(r.worked(), || format!("cpy: {:?} {}", r.error(), r.stderr));
            c.that(!case.child_saw("initialize"), || {
                "cpy fell back to initialize on a 2026 child".into()
            });
        }
        "P10" => modern_stateless(&mut c, clients[0]),
        "P12" => {
            refused_by_the_bridge(&mut c, clients[0]);
        }
        "P13" => {
            c.that(clients.iter().all(|r| r.worked()), || {
                "a soak client failed".into()
            });
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a 2025 child".into()
            });
            // The probe's -32602 settles the verdict for good: one probe for
            // all five clients.
            c.that(case.bridge_probes() == 1, || {
                format!("bridge probes {}", case.bridge_probes())
            });
        }
        // The probe's deadline passes, c1's `initialize` is forwarded, and the
        // child reads the probe and the `initialize` together: what it does
        // with the second decides.
        "S-ts2" | "S-py2" => {
            let (first, second) = (clients[0], clients[1]);
            let timed_out = format!(
                "No answer from the server within {} s; serving it as MCP v1 until it answers.",
                LATE_PROBE_TIMEOUT.as_secs_f64()
            );
            let tails: &[&[&str]] = if case.server == Server::Ts2 {
                // TS v2 answers the probe and serves the `initialize` as 2025.
                c.that(
                    first.worked() && first.version().is_some_and(|v| v.starts_with("2025")),
                    || format!("c1: {:?} {}", first.error(), first.statuses()),
                );
                falls_back(&mut c, second);
                c.that(case.client_discovers() == 0, || {
                    "a client discover reached a 2025 child".into()
                });
                // Whichever of the two replies it writes first, the
                // `initialize` settles MCP v1 and the probe's answer stays.
                &[&[
                    "The server speaks MCP v1 (protocol 2025-11-25 and earlier).",
                    "The server said it speaks MCP v2 (protocol 2026-07-28) after an MCP v1 client had connected; it stays MCP v1 until it restarts.",
                ]]
            } else {
                // Python 2.x was pinned by the probe and refuses the `initialize`
                // itself; the bridge passes that on.
                let inits = first.posts("initialize");
                c.that(
                    first.code != Some(0)
                        && !inits.is_empty()
                        && inits.iter().all(|h| {
                            h["status"] == 400
                                && h["body"].as_str().is_some_and(|t| {
                                    t.contains("-32022") && !t.contains("This server speaks")
                                })
                        }),
                    || format!("c1 did not get the child's -32022: {}", first.statuses()),
                );
                modern_stateless(&mut c, second);
                // Which of the probe's answer and the `initialize` error Python
                // writes first is its own; either gives MCP v2, noted differently.
                &[
                    &["The server answered late; it speaks MCP v2 (protocol 2026-07-28)."],
                    &["The server speaks MCP v2 (protocol 2026-07-28)."],
                ]
            };
            c.that(case.bridge_probes() == 1, || {
                format!("bridge probes {}", case.bridge_probes())
            });
            c.that(
                case.notes.first() == Some(&timed_out)
                    && tails.iter().any(|tail| case.notes[1..] == **tail),
                || format!("notes {:?}", case.notes),
            );
        }
        "Q-ts1" => {
            let p = case.probes()[0];
            match probed(p, "e2e-ts-v1", &["echo", "progress"]) {
                Ok(v) => c.that(v.as_ref().is_some_and(|v| v.starts_with("2025")), || {
                    format!("version {v:?}")
                }),
                Err(e) => c.that(false, || e),
            }
        }
        "Q-py1" => {
            let p = case.probes()[0];
            match probed(p, "e2e-py-v1", &["echo", "poke", "progress"]) {
                Ok(v) => c.that(v.as_ref().is_some_and(|v| v.starts_with("2025")), || {
                    format!("version {v:?}")
                }),
                Err(e) => c.that(false, || e),
            }
        }
        "Q-ts2" | "Q-ts2x" => {
            let p = case.probes()[0];
            match probed(p, "e2e-ts-v2", &["echo", "poke", "progress"]) {
                Ok(v) => c.that(v.as_deref() == Some(MODERN), || format!("version {v:?}")),
                Err(e) => c.that(false, || e),
            }
        }
        "Q-py2" => {
            let p = case.probes()[0];
            match probed(p, "e2e-py-v2", &["echo", "poke", "progress"]) {
                Ok(v) => c.that(v.as_deref() == Some(MODERN), || format!("version {v:?}")),
                Err(e) => c.that(false, || e),
            }
        }
        "Q-ts2-after-c1" | "Q-py2-after-c1" => {
            refused_by_the_bridge(&mut c, clients[0]);
            let name = if case.server == Server::Ts2 {
                "e2e-ts-v2"
            } else {
                "e2e-py-v2"
            };
            match probed(case.probes()[0], name, &["echo", "poke", "progress"]) {
                Ok(v) => c.that(v.as_deref() == Some(MODERN), || format!("version {v:?}")),
                Err(e) => c.that(false, || e),
            }
        }
        // Set to v1: the child's first line is c2a's `initialize`, after the
        // bridge refused its `server/discover`, so a dual server serves 2025.
        "O-ts2-v1" | "O-py2-v1" => {
            let (a, b) = (clients[0], clients[1]);
            falls_back(&mut c, a);
            c.that(
                b.worked() && b.version().is_some_and(|v| v.starts_with("2025")),
                || format!("c1: {:?} {}", b.error(), b.statuses()),
            );
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a child set to v1".into()
            });
            c.that(case.versions == [McpVersion::V1], || {
                format!("versions {:?}", case.versions)
            });
        }
        // Set to v1 on a 2026-only server: the child refuses `initialize`
        // itself, the bridge passes that on and says so once, and stays v1.
        "O-ts2x-v1" => {
            let (a, b) = (clients[0], clients[1]);
            let childs_rejection = |run: &ClientRun| {
                let inits = run.posts("initialize");
                run.code != Some(0)
                    && !inits.is_empty()
                    && inits.iter().all(|h| {
                        h["status"] == 400
                            && h["body"].as_str().is_some_and(|t| {
                                t.contains(MODERN) && !t.contains("This server speaks")
                            })
                    })
            };
            c.that(childs_rejection(a), || {
                format!("c1 did not get the child's rejection: {}", a.statuses())
            });
            c.that(
                b.http()
                    .first()
                    .is_some_and(|h| h["rpc"] == "server/discover" && h["status"] == 400),
                || format!("c2a's discover was not the v1 fallback: {}", b.statuses()),
            );
            c.that(childs_rejection(b), || {
                format!("c2a did not get the child's rejection: {}", b.statuses())
            });
            c.that(case.client_discovers() == 0, || {
                "a client discover reached a child set to v1".into()
            });
            c.that(case.versions == [McpVersion::V1, McpVersion::NotV1], || {
                format!("versions {:?}", case.versions)
            });
            c.that(case.notes == [NOT_V1], || format!("notes {:?}", case.notes));
        }
        "O-ts2-v2" | "O-py2-v2" => {
            let (a, b) = (clients[0], clients[1]);
            refused_by_the_bridge(&mut c, a);
            c.that(
                a.posts("initialize").iter().all(|h| {
                    h["body"]
                        .as_str()
                        .is_some_and(|t| t.contains(r#""supported":["2026-07-28"]"#))
                }),
                || "the refusal does not name exactly 2026-07-28".into(),
            );
            modern_stateless(&mut c, b);
            c.that(case.client_discovers() >= 1, || {
                "no client discover reached the child".into()
            });
            c.that(case.versions == [McpVersion::V2], || {
                format!("versions {:?}", case.versions)
            });
            c.that(!case.notes.iter().any(|n| n == NOT_V2), || {
                "a 2026 server was noted as not speaking it".into()
            });
        }
        // Set to v2 on a 2025-only server: its discovers reach the child,
        // whose own errors pass on; one note for the process.
        "O-ts1-v2" => {
            c.that(clients.iter().all(|r| !r.worked()), || {
                "a client worked on a 2025-only child set to v2".into()
            });
            c.that(case.client_discovers() >= clients.len(), || {
                format!("client discovers {}", case.client_discovers())
            });
            for run in &clients {
                let discovers = run.posts("server/discover");
                c.that(
                    !discovers.is_empty()
                        && discovers.iter().all(|h| {
                            h["status"] == 404
                                && h["body"]
                                    .as_str()
                                    .and_then(|t| serde_json::from_str::<Value>(t).ok())
                                    .is_some_and(|b| b["error"]["code"] == -32601)
                        }),
                    || {
                        format!(
                            "{}'s discovers did not get the child's -32601: {}",
                            run.client.name(),
                            run.statuses()
                        )
                    },
                );
            }
            c.that(!case.child_saw("initialize"), || {
                "an initialize reached a child set to v2".into()
            });
            c.that(case.notes == [NOT_V2], || format!("notes {:?}", case.notes));
            c.that(case.versions == [McpVersion::V2], || {
                format!("versions {:?}", case.versions)
            });
        }
        other => panic!("case {other} has no assertions"),
    }
    c.failed
}

/// The SDK's own HTTP server, probed directly.
async fn probe_direct(env: &Env, legacy: &str) -> (String, Vec<String>) {
    let mut child = Command::new(&env.node)
        .arg(fixtures().join("ts-v2-http-server.mjs"))
        .arg(&env.ts2)
        .arg(legacy)
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
    let port = tokio::time::timeout(Duration::from_secs(30), lines.next_line())
        .await
        .expect("the http server printed no port")
        .unwrap()
        .expect("the http server exited");
    let url = format!("http://127.0.0.1:{}/mcp", port.trim());
    let p = tokio::time::timeout(Duration::from_secs(120), run_probe(&url))
        .await
        .expect("direct probe timed out");
    let _ = child.kill().await;
    let report = format!(
        "--- direct HTTP server, legacy: '{legacy}'\n  probe_http  ({} ms): {:?}\n  probe_tools ({} ms): {:?}\n",
        p.http_ms, p.http, p.tools_ms, p.tools
    );
    let mut failed = Vec::new();
    match probed(&p, "e2e-ts-v2-http", &["echo"]) {
        Ok(v) if v.as_deref() == Some(MODERN) => {}
        other => failed.push(format!("direct {legacy}: {other:?}")),
    }
    (report, failed)
}

fn proxy_vars() -> Vec<&'static str> {
    [
        "HTTP_PROXY",
        "HTTPS_PROXY",
        "ALL_PROXY",
        "http_proxy",
        "https_proxy",
        "all_proxy",
    ]
    .into_iter()
    .filter(|k| std::env::var_os(k).is_some())
    .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn real_sdk_servers_and_clients_through_the_bridge_and_the_probe() {
    if std::env::var(GATE).as_deref() != Ok("1") {
        eprintln!("skipped: set {GATE}=1 (needs the network and `pnpm runtimes`)");
        return;
    }
    let runtimes = Runtimes::load(&stage());
    assert!(
        runtimes.complete(),
        "no runtimes in {}; run `pnpm runtimes`",
        stage().display()
    );
    let (node, uv) = (runtimes.node.unwrap(), runtimes.uv.unwrap());
    let proxies = proxy_vars();
    if !proxies.is_empty() {
        println!("warning: {proxies:?} set; probe_http would go through the proxy");
    }
    let tmp = tempfile::tempdir().unwrap();
    let all = Instant::now();

    let started = Instant::now();
    let (ts1, ts2, (py1, py2)) = tokio::join!(
        npm_ci(&node.exe, &node.npm_cli, tmp.path(), "ts-v1"),
        npm_ci(&node.exe, &node.npm_cli, tmp.path(), "ts-v2"),
        async {
            let py1 = uv_venv(&uv.uv, tmp.path(), "py-v1").await;
            let py2 = uv_venv(&uv.uv, tmp.path(), "py-v2").await;
            (py1, py2)
        },
    );
    println!(
        "installed in {:.1} s (node {}, uv {})",
        started.elapsed().as_secs_f64(),
        node.version,
        uv.version
    );
    let env = Arc::new(Env {
        node: node.exe,
        ts1,
        ts2,
        py1,
        py2,
        tmp: tmp.path().to_owned(),
    });

    use Client::{C1, C2a, C2aListen, C2l, C2p, Cpy};
    use Server::{Py1, Py2, Ts1, Ts2, Ts2x};
    let c = Step::Client;
    let mut soak: Vec<Step> = (0..5)
        .flat_map(|_| [c(C2a), Step::Wait(Duration::from_secs(2))])
        .collect();
    soak.pop();
    let mut cases: Vec<Plan> = [
        ("P2", Py1, vec![c(C2a), c(C2a), c(C1)]),
        ("P3", Ts2x, vec![c(C2aListen), c(C1)]),
        ("P6", Py2, vec![c(C2aListen), c(C1)]),
        ("P8", Ts1, vec![c(Cpy)]),
        ("P9", Ts2x, vec![c(Cpy)]),
        ("P10", Ts2x, vec![c(C2p)]),
        ("P12", Ts2x, vec![c(C2l)]),
        ("P13", Py1, soak),
        ("Q-ts1", Ts1, vec![Step::Probe]),
        ("Q-py1", Py1, vec![Step::Probe]),
        ("Q-ts2", Ts2, vec![Step::Probe]),
        ("Q-ts2x", Ts2x, vec![Step::Probe]),
        ("Q-py2", Py2, vec![Step::Probe]),
        ("Q-ts2-after-c1", Ts2, vec![c(C1), Step::Probe]),
        ("Q-py2-after-c1", Py2, vec![c(C1), Step::Probe]),
    ]
    .into_iter()
    .map(|(id, server, steps)| Plan {
        id: id.to_owned(),
        server,
        start: Start::Prompt,
        setting: VersionChoice::Automatic,
        matrix: None,
        steps,
    })
    .collect();
    // The MCP version set by hand: no probe, the setting decides.
    for (server, setting, steps) in [
        (Ts2, VersionChoice::V1, vec![c(C2a), c(C1)]),
        (Py2, VersionChoice::V1, vec![c(C2a), c(C1)]),
        (Ts2x, VersionChoice::V1, vec![c(C1), c(C2a)]),
        (Ts2, VersionChoice::V2, vec![c(C1), c(C2a)]),
        (Py2, VersionChoice::V2, vec![c(C1), c(C2a)]),
        (Ts1, VersionChoice::V2, vec![c(C2a), c(C2a)]),
    ] {
        let version = if setting == VersionChoice::V1 {
            "v1"
        } else {
            "v2"
        };
        cases.push(Plan {
            id: format!("O-{}-{version}", server.name()),
            server,
            start: Start::Prompt,
            setting,
            matrix: None,
            steps,
        });
    }
    // Which client arrives first: both orders of every pair, each on a fresh child.
    for (server, era) in [
        (Ts1, Era::V1),
        (Py1, Era::V1),
        (Ts2, Era::V2),
        (Py2, Era::V2),
    ] {
        let clients = expected(era);
        for (a, b) in [(0, 1), (0, 2), (1, 2)] {
            for (first, second) in [(clients[a], clients[b]), (clients[b], clients[a])] {
                cases.push(Plan {
                    id: format!("M-{}-{}-{}", server.name(), first.0.name(), second.0.name()),
                    server,
                    start: Start::Prompt,
                    setting: VersionChoice::Automatic,
                    matrix: Some(Matrix {
                        era,
                        outcomes: [first.1, second.1],
                    }),
                    steps: vec![c(first.0), c(second.0)],
                });
            }
        }
    }
    for server in [Ts2, Py2] {
        cases.push(Plan {
            id: format!("S-{}", server.name()),
            server,
            start: Start::Late,
            setting: VersionChoice::Automatic,
            matrix: None,
            steps: vec![c(C1), c(C2a)],
        });
    }
    let mut set = JoinSet::new();
    for plan in cases {
        let env = env.clone();
        let id = plan.id.clone();
        set.spawn(async move {
            tokio::time::timeout(CASE_LIMIT, run_case(env, plan))
                .await
                .unwrap_or_else(|_| panic!("{id} timed out"))
        });
    }
    let mut finished = Vec::new();
    while let Some(case) = set.join_next().await {
        finished.push(case.unwrap());
    }
    finished.sort_by_key(|c| {
        let group = "PMSQO".find(&c.id[..1]);
        let n = c.id[1..].parse::<u32>().unwrap_or(0);
        (group, n, c.id.clone())
    });

    let mut failures = Vec::new();
    for case in &finished {
        println!("{}", describe(case));
        failures.extend(check(case));
    }
    for legacy in ["stateless", "reject"] {
        let (report, failed) = probe_direct(&env, legacy).await;
        println!("{report}");
        failures.extend(failed);
    }
    println!("total {:.1} s", all.elapsed().as_secs_f64());
    assert!(
        failures.is_empty(),
        "failed cells:\n{}",
        failures.join("\n")
    );
}
