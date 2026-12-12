//! Package installs (docs/PHASE3.md §4): pre-install `name@version` once
//! into `<data>/packages/<registry>/<hash8>/`, then run its program from
//! there. Install dirs are shared by every server with the same
//! `name@version` and removed by [`Installs::gc`] when none uses them.
//!
//! npm: `node <npm_cli> install --prefix <dir> <pkg>@<version>` (install
//! scripts run: native prebuilds need them, and the add form's trust
//! warning covers it). PyPI: `uv tool install <pkg>==<version>` with a
//! per-install `UV_TOOL_DIR`/`UV_TOOL_BIN_DIR`, Python fetched by uv on
//! first use.
//!
//! An install is written in place and committed by `.mcpwarp.json`, written
//! last: a folder without it is half-done and is reinstalled. (Not a temp
//! folder renamed at the end: uv's virtualenvs hold absolute paths and
//! break when moved.)

pub mod input;
pub mod registry;

use std::collections::{HashMap, VecDeque};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};
use stdio_bridge::{ChildProcess, LaunchSpec, StopTimings};
use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};
use tokio::sync::watch;

use super::runtimes::{EnvDirs, Extra, Runtimes, child_env_with};
use crate::config::Registry;
use crate::engine::BoxFuture;

/// The marker that commits an install.
pub const MARKER: &str = ".mcpwarp.json";
/// The install hard cap (§4 "Test step").
pub const INSTALL_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// Lines of output kept for an error's details.
pub const TAIL: usize = 20;

pub const NO_RUNTIME: &str =
    "This copy of mcpwarp is missing its Node.js/Python tools. Reinstall mcpwarp.";

/// One exact package version.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct PackageRef {
    pub registry: Registry,
    pub package: String,
    pub version: String,
}

impl PackageRef {
    /// First 8 hex of sha256(`name@version`): short, so deep
    /// `node_modules` stay under Windows' `MAX_PATH`.
    /// PyPI names are PEP 503-normalised first, so `Mcp_Server` and
    /// `mcp-server` share one install.
    pub fn hash8(&self) -> String {
        let d = ring::digest::digest(
            &ring::digest::SHA256,
            format!("{}@{}", self.canonical_name(), self.version).as_bytes(),
        );
        d.as_ref()[..4].iter().map(|b| format!("{b:02x}")).collect()
    }

    /// `npm/1a2b3c4d`: the install dir under `<data>/packages`, and what
    /// GC keys on.
    pub fn key(&self) -> String {
        format!("{}/{}", self.registry, self.hash8())
    }

    /// The name as installs are keyed and compared.
    pub fn canonical_name(&self) -> String {
        match self.registry {
            Registry::Npm => self.package.clone(),
            Registry::Pypi => normalize_pypi(&self.package),
        }
    }

    /// `@scope/pkg 1.2.3`, for logs.
    pub fn describe(&self) -> String {
        format!("{} {}", self.package, self.version)
    }
}

/// Install and test progress, in the order it happens.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProgressPhase {
    Resolving,
    Downloading,
    Installing,
    Starting,
    /// `initialize`.
    Hello,
    /// `tools/list`.
    Listing,
}

/// `package:progress`: test installs carry `test_id`, background installs
/// of saved servers carry `name`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PackageProgress {
    pub test_id: Option<String>,
    pub name: Option<String>,
    pub phase: ProgressPhase,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub line: Option<String>,
}

/// A program a package provides. `path` is relative to the install dir.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Bin {
    pub name: String,
    pub path: String,
}

#[derive(Serialize, Deserialize)]
struct Marker {
    registry: Registry,
    package: String,
    version: String,
    bins: Vec<Bin>,
    installed_at: u64,
}

/// A committed install.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Installed {
    pub dir: PathBuf,
    pub pkg: PackageRef,
    pub bins: Vec<Bin>,
}

/// Which program to run.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Pick<'a> {
    One(&'a Bin),
    /// More than one and none named like the package: the user picks.
    Choose(Vec<String>),
    /// The package has no program at all.
    None,
}

/// The unscoped npm name; PyPI names normalised (PEP 503: lowercase, runs
/// of `-_.` as one `-`).
fn base_name(registry: Registry, package: &str) -> String {
    match registry {
        Registry::Npm => package.rsplit('/').next().unwrap_or(package).to_owned(),
        Registry::Pypi => normalize_pypi(package),
    }
}

pub fn normalize_pypi(name: &str) -> String {
    let mut out = String::new();
    let mut sep = false;
    for c in name.chars() {
        if matches!(c, '-' | '_' | '.') {
            sep = true;
        } else {
            if sep && !out.is_empty() {
                out.push('-');
            }
            sep = false;
            out.push(c.to_ascii_lowercase());
        }
    }
    out
}

/// `command` (the user's choice) wins; else the single program; else the
/// one named like the package; else the user picks.
pub fn pick_bin<'a>(
    registry: Registry,
    package: &str,
    bins: &'a [Bin],
    command: Option<&str>,
) -> Pick<'a> {
    let options = || {
        let mut o: Vec<String> = bins.iter().map(|b| b.name.clone()).collect();
        o.sort();
        o
    };
    if bins.is_empty() {
        return Pick::None;
    }
    if let Some(c) = command.map(str::trim).filter(|c| !c.is_empty()) {
        return match bins.iter().find(|b| b.name == c) {
            Some(b) => Pick::One(b),
            None => Pick::Choose(options()),
        };
    }
    if let [only] = bins {
        return Pick::One(only);
    }
    let want = base_name(registry, package);
    let named = bins.iter().find(|b| match registry {
        Registry::Npm => b.name == want,
        Registry::Pypi => normalize_pypi(&b.name) == want,
    });
    match named {
        Some(b) => Pick::One(b),
        None => Pick::Choose(options()),
    }
}

/// A relative path that stays inside its folder, `./` dropped.
fn clean_rel(p: &str) -> Option<String> {
    let path = Path::new(p);
    let mut parts = Vec::new();
    for c in path.components() {
        match c {
            Component::Normal(s) => parts.push(s.to_str()?.to_owned()),
            Component::CurDir => {}
            _ => return None,
        }
    }
    (!parts.is_empty()).then(|| parts.join("/"))
}

/// `bin` from an npm `package.json`: a string is one program named like
/// the unscoped package; an object maps names to paths. Paths are made
/// relative to the install dir; ones leaving the package are dropped.
pub fn npm_bins(package: &str, manifest: &serde_json::Value) -> Vec<Bin> {
    let prefix = format!("node_modules/{package}");
    let entry = |name: &str, path: &str| {
        clean_rel(path).map(|p| Bin {
            name: name.to_owned(),
            path: format!("{prefix}/{p}"),
        })
    };
    match manifest.get("bin") {
        Some(serde_json::Value::String(p)) => entry(&base_name(Registry::Npm, package), p)
            .into_iter()
            .collect(),
        Some(serde_json::Value::Object(m)) => {
            let mut bins: Vec<Bin> = m
                .iter()
                .filter_map(|(k, v)| entry(k, v.as_str()?))
                .collect();
            bins.sort_by(|a, b| a.name.cmp(&b.name));
            bins
        }
        _ => Vec::new(),
    }
}

/// The executables uv put in `<dir>/bin` (Windows: `.exe`, shown without it).
fn pypi_bins(dir: &Path) -> Vec<Bin> {
    let mut bins: Vec<Bin> = std::fs::read_dir(dir.join("bin"))
        .map(|it| {
            it.flatten()
                .filter_map(|e| {
                    let file = e.file_name().into_string().ok()?;
                    if file.starts_with('.') {
                        return None;
                    }
                    let name = if cfg!(windows) {
                        let lower = file.to_ascii_lowercase();
                        lower.strip_suffix(".exe")?;
                        file[..file.len() - 4].to_owned()
                    } else {
                        file.clone()
                    };
                    Some(Bin {
                        name,
                        path: format!("bin/{file}"),
                    })
                })
                .collect()
        })
        .unwrap_or_default();
    bins.sort_by(|a, b| a.name.cmp(&b.name));
    bins
}

/// What to spawn for a picked program, and what the package adds to the
/// child's environment.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Prepared {
    pub program: String,
    /// Before the server's own arguments (the script, for `node`).
    pub prefix: Vec<String>,
    pub extra: Extra,
}

/// A script `node` should run: a `.js`/`.mjs`/`.cjs` file, a `node`
/// shebang, or no shebang at all (npm's own shims assume node).
fn runs_with_node(path: &Path) -> bool {
    if path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| matches!(e, "js" | "mjs" | "cjs"))
    {
        return true;
    }
    let mut head = [0u8; 128];
    let n = std::fs::File::open(path)
        .and_then(|mut f| std::io::Read::read(&mut f, &mut head))
        .unwrap_or(0);
    let head = &head[..n];
    match head.strip_prefix(b"#!") {
        Some(rest) => {
            let line = rest.split(|b| *b == b'\n').next().unwrap_or_default();
            String::from_utf8_lossy(line).contains("node")
        }
        None => !head.starts_with(b"\x7fELF") && !head.starts_with(b"MZ") && !is_macho(head),
    }
}

fn is_macho(head: &[u8]) -> bool {
    head.len() >= 4
        && matches!(
            u32::from_be_bytes([head[0], head[1], head[2], head[3]]),
            0xfeedface | 0xfeedfacf | 0xcefaedfe | 0xcffaedfe | 0xcafebabe
        )
}

impl Installed {
    pub fn prepare(&self, bin: &Bin, runtimes: &Runtimes) -> Result<Prepared, String> {
        let lossy = |p: &Path| p.to_string_lossy().into_owned();
        let path = self.dir.join(&bin.path);
        match self.pkg.registry {
            Registry::Npm => {
                let node = runtimes.node.as_ref().ok_or(NO_RUNTIME)?;
                let extra = Extra {
                    path: vec![self.dir.join("node_modules").join(".bin")],
                    vars: vec![],
                };
                Ok(if runs_with_node(&path) {
                    Prepared {
                        program: lossy(&node.exe),
                        prefix: vec![lossy(&path)],
                        extra,
                    }
                } else {
                    Prepared {
                        program: lossy(&path),
                        prefix: vec![],
                        extra,
                    }
                })
            }
            Registry::Pypi => Ok(Prepared {
                program: lossy(&path),
                prefix: vec![],
                extra: Extra {
                    path: vec![self.dir.join("bin")],
                    vars: uv_tool_vars(&self.dir),
                },
            }),
        }
    }
}

fn uv_tool_vars(dir: &Path) -> Vec<(String, String)> {
    let lossy = |p: PathBuf| p.to_string_lossy().into_owned();
    vec![
        ("UV_TOOL_DIR".into(), lossy(dir.join("tools"))),
        ("UV_TOOL_BIN_DIR".into(), lossy(dir.join("bin"))),
    ]
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum InstallError {
    #[error("{NO_RUNTIME}")]
    NoRuntime,
    /// The installer itself (this copy's npm or uv) couldn't be started:
    /// mcpwarp's own tools, not the package.
    #[error("{0}")]
    NotStarted(String),
    /// `detail` is the installer's own last words.
    #[error("{detail}")]
    Failed { detail: String, tail: Vec<String> },
    #[error("The install took longer than {} minutes.", INSTALL_TIMEOUT.as_secs() / 60)]
    Timeout { tail: Vec<String> },
    #[error("The install was cancelled.")]
    Cancelled,
}

/// What npm, uv and the OS print when the network, not the package, is the
/// problem.
const NETWORK_SIGNS: [&str; 14] = [
    "ENOTFOUND",
    "EAI_AGAIN",
    "ECONNREFUSED",
    "ECONNRESET",
    "ETIMEDOUT",
    "ENETUNREACH",
    "EHOSTUNREACH",
    "network request",
    "request to https",
    "error sending request",
    "dns error",
    "Failed to fetch",
    "Could not connect",
    "connection refused",
];

/// What they print when the package itself is the problem: retrying the
/// same version won't help.
const PACKAGE_SIGNS: [&str; 6] = [
    "E404",
    "ETARGET",
    "No solution found",
    "not found in the package registry",
    "Failed to build",
    "gyp ERR",
];

impl InstallError {
    /// Offline, DNS, a refused or reset connection: worth retrying later,
    /// for as long as it takes. Everything else (no such version, a build
    /// that fails, a timeout) is the installer refusing.
    pub fn is_network(&self) -> bool {
        let Self::Failed { detail, tail } = self else {
            return false;
        };
        let lines = || tail.iter().map(String::as_str).chain([detail.as_str()]);
        let has = |signs: &[&str]| lines().any(|l| signs.iter().any(|s| l.contains(s)));
        has(&NETWORK_SIGNS) && !has(&PACKAGE_SIGNS)
    }

    pub fn tail(&self) -> Vec<String> {
        match self {
            Self::Failed { tail, .. } | Self::Timeout { tail } => tail.clone(),
            _ => Vec::new(),
        }
    }
}

/// A stop signal: `true` on the watched channel. A dropped sender never
/// cancels.
pub struct Cancel(Option<watch::Receiver<bool>>);

impl Cancel {
    pub fn never() -> Self {
        Self(None)
    }

    pub fn new(rx: watch::Receiver<bool>) -> Self {
        Self(Some(rx))
    }

    pub fn is_cancelled(&self) -> bool {
        self.0.as_ref().is_some_and(|r| *r.borrow())
    }

    pub async fn cancelled(&mut self) {
        match &mut self.0 {
            Some(r) => {
                if r.wait_for(|v| *v).await.is_err() {
                    std::future::pending::<()>().await;
                }
            }
            None => std::future::pending().await,
        }
    }

    pub fn clone_signal(&self) -> Self {
        Self(self.0.clone())
    }
}

/// One install to run: the package, its dir, and the installer command.
#[derive(Clone, Debug)]
pub struct InstallJob {
    pub pkg: PackageRef,
    pub dir: PathBuf,
    pub spec: LaunchSpec,
}

pub type LineSink<'a> = &'a (dyn Fn(String) + Send + Sync);

/// Runs installer commands. The seam tests use to install without npm,
/// uv or the network.
pub trait InstallRunner: Send + Sync + 'static {
    /// Runs `job.spec` to the end, feeding each output line to `on_line`.
    fn run<'a>(
        &'a self,
        job: &'a InstallJob,
        on_line: LineSink<'a>,
        cancel: Cancel,
    ) -> BoxFuture<'a, Result<(), InstallError>>;
}

/// Real installer processes, in their own process group so a cancel ends
/// npm's and uv's children too.
#[derive(Clone, Debug)]
pub struct ProcessRunner {
    pub timeout: Duration,
    /// Where each installer gets a pidfile (`.install.<n>.json`) while it
    /// runs, so a crash of mcpwarp mid-install leaves it to the next
    /// start's sweep. `None`: no pidfiles.
    pub run_dir: Option<PathBuf>,
}

impl Default for ProcessRunner {
    fn default() -> Self {
        Self {
            timeout: INSTALL_TIMEOUT,
            run_dir: None,
        }
    }
}

/// Removes an installer's pidfile however its run ends (a dropped future too).
struct InstallPidfile {
    dir: PathBuf,
    key: String,
}

impl Drop for InstallPidfile {
    fn drop(&mut self) {
        super::pidfile::remove(&self.dir, &self.key);
    }
}

async fn pump(r: impl AsyncRead + Unpin, on_line: LineSink<'_>) {
    let mut lines = BufReader::new(r).split(b'\n');
    while let Ok(Some(l)) = lines.next_segment().await {
        let s = stdio_bridge::strip_ansi(&String::from_utf8_lossy(&l));
        let s = s.trim_end();
        if !s.is_empty() {
            on_line(s.chars().take(1000).collect());
        }
    }
}

/// The installer's last few lines that say something (not npm's `http`
/// fetch log), for an error's details.
fn last_words(tail: &[String]) -> String {
    let said: Vec<&str> = tail
        .iter()
        .map(String::as_str)
        .filter(|l| !l.starts_with("npm http"))
        .collect();
    let start = said.len().saturating_sub(4);
    let words = said[start..].join("\n");
    if words.is_empty() {
        "The installer stopped with an error.".into()
    } else {
        words
    }
}

/// Why the installer `exe` didn't start. Not found: the bundled tool is
/// gone from this copy of mcpwarp.
fn installer_not_started(exe: &str, e: &std::io::Error) -> String {
    match e.kind() {
        std::io::ErrorKind::NotFound => NO_RUNTIME.to_owned(),
        _ => super::spawn_error(exe, e),
    }
}

impl InstallRunner for ProcessRunner {
    fn run<'a>(
        &'a self,
        job: &'a InstallJob,
        on_line: LineSink<'a>,
        mut cancel: Cancel,
    ) -> BoxFuture<'a, Result<(), InstallError>> {
        Box::pin(async move {
            let tail = Mutex::new(VecDeque::new());
            let keep = |l: String| {
                {
                    let mut t = tail.lock().unwrap_or_else(|e| e.into_inner());
                    if t.len() == TAIL {
                        t.pop_front();
                    }
                    t.push_back(l.clone());
                }
                on_line(l);
            };
            let tail_now = || -> Vec<String> {
                tail.lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .iter()
                    .cloned()
                    .collect()
            };
            let exe = Path::new(&job.spec.program)
                .file_name()
                .map(|f| f.to_string_lossy().into_owned())
                .unwrap_or_else(|| job.spec.program.clone());
            let (mut child, pipes) = ChildProcess::spawn(&job.spec)
                .map_err(|e| InstallError::NotStarted(installer_not_started(&exe, &e)))?;
            drop(pipes.stdin);
            let _pidfile = self.run_dir.as_ref().map(|dir| {
                static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
                let key = format!(
                    ".install.{}",
                    N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                );
                super::pidfile::write(dir, &key, child.pid(), &exe);
                InstallPidfile {
                    dir: dir.clone(),
                    key,
                }
            });
            enum End {
                Exited(stdio_bridge::Exit),
                Cancelled,
                TimedOut,
            }
            let end = {
                let run = async {
                    let (_, _, exit) = tokio::join!(
                        pump(pipes.stdout, &keep),
                        pump(pipes.stderr, &keep),
                        child.wait()
                    );
                    exit
                };
                tokio::select! {
                    e = run => End::Exited(e),
                    () = cancel.cancelled() => End::Cancelled,
                    () = tokio::time::sleep(self.timeout) => End::TimedOut,
                }
            };
            let quick = StopTimings {
                eof_grace: Duration::from_millis(100),
                term_grace: Duration::from_secs(2),
            };
            match end {
                End::Exited(e) if e.code == Some(0) => Ok(()),
                End::Exited(_) => {
                    let tail = tail_now();
                    Err(InstallError::Failed {
                        detail: last_words(&tail),
                        tail,
                    })
                }
                End::Cancelled => {
                    child.stop(quick).await;
                    Err(InstallError::Cancelled)
                }
                End::TimedOut => {
                    child.stop(quick).await;
                    Err(InstallError::Timeout { tail: tail_now() })
                }
            }
        })
    }
}

/// Which phase an installer line shows, if any. uv prints `Downloading …`
/// and `Installed …`; npm at `--loglevel=http` logs each fetch.
fn phase_of(line: &str) -> Option<ProgressPhase> {
    let l = line.trim_start();
    if l.starts_with("npm http fetch")
        || l.starts_with("Downloading")
        || l.starts_with("Downloaded")
    {
        Some(ProgressPhase::Downloading)
    } else if [
        "Resolved",
        "Prepared",
        "Installed",
        "Built",
        "Uninstalled",
        "added ",
    ]
    .iter()
    .any(|p| l.starts_with(p))
    {
        Some(ProgressPhase::Installing)
    } else {
        None
    }
}

/// Where the installers run and what they may use.
#[derive(Clone, Copy)]
pub struct InstallEnv<'a> {
    pub runtimes: &'a Runtimes,
    pub dirs: EnvDirs<'a>,
}

/// The install store under `<data>/packages`. Cheap to share behind an `Arc`.
pub struct Installs {
    root: PathBuf,
    runner: Arc<dyn InstallRunner>,
    /// One install per key at a time; a second caller waits and reuses it.
    locks: Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>,
    /// Keys being installed right now; GC leaves them alone.
    busy: Mutex<HashMap<String, usize>>,
}

struct Busy<'a> {
    installs: &'a Installs,
    key: String,
}

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        let mut b = self.installs.busy.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(n) = b.get_mut(&self.key) {
            *n -= 1;
            if *n == 0 {
                b.remove(&self.key);
            }
        }
    }
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or_default()
}

impl Installs {
    pub fn new(root: PathBuf, runner: Arc<dyn InstallRunner>) -> Self {
        Self {
            root,
            runner,
            locks: Mutex::new(HashMap::new()),
            busy: Mutex::new(HashMap::new()),
        }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn dir(&self, pkg: &PackageRef) -> PathBuf {
        self.root.join(pkg.registry.as_str()).join(pkg.hash8())
    }

    /// The committed install of `pkg`, if there is one.
    pub fn find(&self, pkg: &PackageRef) -> Option<Installed> {
        let dir = self.dir(pkg);
        let m: Marker = serde_json::from_slice(&std::fs::read(dir.join(MARKER)).ok()?).ok()?;
        // A hash collision, or a folder edited by hand: not ours.
        let same = PackageRef {
            registry: m.registry,
            package: m.package,
            version: m.version.clone(),
        }
        .canonical_name()
            == pkg.canonical_name();
        (m.registry == pkg.registry && same && m.version == pkg.version).then(|| Installed {
            dir,
            pkg: pkg.clone(),
            bins: m.bins,
        })
    }

    fn lock(&self, key: &str) -> Arc<tokio::sync::Mutex<()>> {
        self.locks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default()
            .clone()
    }

    fn busy(&self, key: &str) -> Busy<'_> {
        *self
            .busy
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .entry(key.to_owned())
            .or_default() += 1;
        Busy {
            installs: self,
            key: key.to_owned(),
        }
    }

    /// The installer command for `pkg` into `dir`.
    pub fn job(&self, pkg: &PackageRef, env: InstallEnv<'_>) -> Result<InstallJob, InstallError> {
        let dir = self.dir(pkg);
        let lossy = |p: &Path| p.to_string_lossy().into_owned();
        let parent = std::env::vars_os()
            .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)));
        let (program, args, extra) = match pkg.registry {
            Registry::Npm => {
                let node = env.runtimes.node.as_ref().ok_or(InstallError::NoRuntime)?;
                let args = vec![
                    lossy(&node.npm_cli),
                    "install".into(),
                    "--prefix".into(),
                    lossy(&dir),
                    "--omit=dev".into(),
                    "--no-audit".into(),
                    "--no-fund".into(),
                    "--loglevel=http".into(),
                    // Nothing after this is read as an option.
                    "--".into(),
                    format!("{}@{}", pkg.package, pkg.version),
                ];
                (lossy(&node.exe), args, Extra::default())
            }
            Registry::Pypi => {
                let uv = env.runtimes.uv.as_ref().ok_or(InstallError::NoRuntime)?;
                let args = vec![
                    "tool".into(),
                    "install".into(),
                    "--".into(),
                    format!("{}=={}", pkg.package, pkg.version),
                ];
                // Bytecode compiled now, not on the first start (which would
                // eat into the test's hello timeout).
                let mut vars = uv_tool_vars(&dir);
                vars.push(("UV_COMPILE_BYTECODE".into(), "1".into()));
                let extra = Extra { path: vec![], vars };
                (lossy(&uv.uv), args, extra)
            }
        };
        Ok(InstallJob {
            pkg: pkg.clone(),
            dir: dir.clone(),
            spec: LaunchSpec {
                program,
                args,
                env: child_env_with(parent, env.runtimes, env.dirs, &extra, []),
                clear_env: true,
                cwd: Some(dir),
            },
        })
    }

    /// The install of `pkg`, installing it first if needed. Concurrent
    /// callers for one `name@version` share one install. `progress` gets
    /// `downloading`/`installing` and each installer line, in order; the
    /// phase never goes back.
    pub async fn ensure(
        &self,
        pkg: &PackageRef,
        env: InstallEnv<'_>,
        progress: &(dyn Fn(ProgressPhase, Option<String>) + Send + Sync),
        mut cancel: Cancel,
    ) -> Result<Installed, InstallError> {
        let key = pkg.key();
        // From here GC leaves the dir alone (it checks `busy` under the
        // same lock it renames under), including while this looks. Callers
        // that go on using the install are kept by GC's `keep` (a running
        // server, the tested install), also asked under that lock.
        let _busy = self.busy(&key);
        if let Some(i) = self.find(pkg) {
            return Ok(i);
        }
        let lock = self.lock(&key);
        let _guard = tokio::select! {
            g = lock.lock() => g,
            () = cancel.cancelled() => return Err(InstallError::Cancelled),
        };
        // Another caller may have installed it while we waited.
        if let Some(i) = self.find(pkg) {
            return Ok(i);
        }
        let job = self.job(pkg, env)?;
        let dir = job.dir.clone();
        // Half-done from a crash or a cancel: start over.
        let _ = tokio::fs::remove_dir_all(&dir).await;
        tokio::fs::create_dir_all(&dir)
            .await
            .map_err(|e| InstallError::Failed {
                detail: format!("Couldn't create the install folder: {e}."),
                tail: vec![],
            })?;
        let phase = Mutex::new(ProgressPhase::Downloading);
        progress(ProgressPhase::Downloading, None);
        let on_line = |line: String| {
            let mut p = phase.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(next) = phase_of(&line)
                && next > *p
            {
                *p = next;
            }
            progress(*p, Some(line));
        };
        let result = self
            .runner
            .run(&job, &on_line, cancel.clone_signal())
            .await
            .and_then(|()| {
                if cancel.is_cancelled() {
                    return Err(InstallError::Cancelled);
                }
                progress(ProgressPhase::Installing, None);
                self.commit(pkg, &dir)
            });
        if result.is_err() {
            let _ = tokio::fs::remove_dir_all(&dir).await;
        }
        result
    }

    /// Finds the programs and writes the marker, last.
    fn commit(&self, pkg: &PackageRef, dir: &Path) -> Result<Installed, InstallError> {
        let failed = |detail: String| InstallError::Failed {
            detail,
            tail: vec![],
        };
        let bins = match pkg.registry {
            Registry::Npm => {
                let manifest = dir
                    .join("node_modules")
                    .join(&pkg.package)
                    .join("package.json");
                let v: serde_json::Value = std::fs::read(&manifest)
                    .ok()
                    .and_then(|b| serde_json::from_slice(&b).ok())
                    .ok_or_else(|| failed("npm finished, but the package isn't there.".into()))?;
                npm_bins(&pkg.package, &v)
            }
            Registry::Pypi => pypi_bins(dir),
        };
        let marker = Marker {
            registry: pkg.registry,
            package: pkg.package.clone(),
            version: pkg.version.clone(),
            bins: bins.clone(),
            installed_at: now_ms(),
        };
        let tmp = dir.join(format!("{MARKER}.tmp"));
        std::fs::write(
            &tmp,
            serde_json::to_vec_pretty(&marker).map_err(|e| failed(e.to_string()))?,
        )
        .and_then(|()| std::fs::rename(&tmp, dir.join(MARKER)))
        .map_err(|e| failed(format!("Couldn't finish the install: {e}.")))?;
        Ok(Installed {
            dir: dir.to_owned(),
            pkg: pkg.clone(),
            bins,
        })
    }

    /// Removes every install dir that `keep` doesn't want and that isn't
    /// being installed right now, including leftovers that aren't install
    /// dirs. Returns the removed keys. Blocking.
    ///
    /// Per dir, under the same lock an install takes to start: `keep` is
    /// asked (so a server or test that picks an install up mid-GC keeps it),
    /// the installs in progress are checked, the marker is removed, then the
    /// dir is renamed to `.trash-*`. So an install can't begin in a dir being
    /// deleted, and a crash mid-delete never leaves a marker on a
    /// half-deleted tree. The trash is deleted after the loop, with no lock
    /// held. Callers run one GC at a time (`ProcessManager::gc_installs`).
    pub fn gc(&self, keep: impl Fn(&str) -> bool) -> Vec<String> {
        self.sweep_trash();
        let mut removed = Vec::new();
        let mut trashed = Vec::new();
        for registry in [Registry::Npm, Registry::Pypi] {
            let Ok(entries) = std::fs::read_dir(self.root.join(registry.as_str())) else {
                continue;
            };
            for e in entries.flatten() {
                let Ok(name) = e.file_name().into_string() else {
                    continue;
                };
                let key = format!("{registry}/{name}");
                let path = e.path();
                let trash = self.root.join(trash_name());
                let moved = {
                    let busy = self.busy.lock().unwrap_or_else(|e| e.into_inner());
                    if busy.contains_key(&key) || keep(&key) {
                        continue;
                    }
                    if path.is_dir() {
                        let _ = std::fs::remove_file(path.join(MARKER));
                        std::fs::rename(&path, &trash).map(|()| Some(trash))
                    } else {
                        std::fs::remove_file(&path).map(|()| None)
                    }
                };
                match moved {
                    Ok(t) => {
                        trashed.extend(t);
                        removed.push(key);
                    }
                    Err(err) => {
                        tracing::warn!(error = %err, dir = %path.display(), "could not remove an unused install")
                    }
                }
            }
        }
        for t in trashed {
            if let Err(err) = std::fs::remove_dir_all(&t) {
                tracing::warn!(error = %err, dir = %t.display(), "could not empty the trash; next start tries again");
            }
        }
        removed
    }

    /// Deletes what an earlier GC moved aside and couldn't finish (a crash,
    /// a locked file). Blocking.
    pub fn sweep_trash(&self) {
        let Ok(entries) = std::fs::read_dir(&self.root) else {
            return;
        };
        for e in entries.flatten() {
            if e.file_name().to_string_lossy().starts_with(".trash-") {
                let _ = std::fs::remove_dir_all(e.path());
            }
        }
    }
}

/// `.trash-<pid>-<nanos>-<n>`: unique within and across runs.
fn trash_name() -> String {
    static N: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    format!(
        ".trash-{}-{nanos}-{}",
        std::process::id(),
        N.fetch_add(1, std::sync::atomic::Ordering::Relaxed)
    )
}

#[cfg(test)]
pub(crate) mod tests;
