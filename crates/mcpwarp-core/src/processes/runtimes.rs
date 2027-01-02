//! The bundled Node.js and uv (docs/PHASE3.md §3): where they are, what a
//! bare `node`/`npx`/`uv` in a custom command runs, and the environment
//! every child starts with. Finding the directory is the app's job (it
//! knows the bundle); everything here takes paths.

use std::path::{Component, Path, PathBuf};

use serde::Deserialize;

/// The stage's manifest, written by `scripts/runtimes.mjs`.
pub const MANIFEST: &str = "runtimes.json";

/// The Rust target triple this build runs on; a stage's `triple` must match.
const TRIPLE: &str = env!("MCPWARP_TARGET");

/// Absolute paths to the bundled tools. A runtime is `None` when this copy
/// doesn't have it (a dev build without `pnpm runtimes`, a damaged install).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Runtimes {
    pub node: Option<Node>,
    pub uv: Option<Uv>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Node {
    pub version: String,
    pub exe: PathBuf,
    /// npm always runs as `node <npm_cli>`, never through `npm`/`npm.cmd`.
    pub npm_cli: PathBuf,
    pub npx_cli: PathBuf,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Uv {
    pub version: String,
    pub uv: PathBuf,
    pub uvx: PathBuf,
}

#[derive(Deserialize)]
struct Manifest {
    v: u32,
    /// Missing from an older stage, which then doesn't count.
    #[serde(default)]
    triple: Option<String>,
    node: Option<NodeEntry>,
    uv: Option<UvEntry>,
}

#[derive(Deserialize)]
struct NodeEntry {
    version: String,
    exe: String,
    npm_cli: String,
    npx_cli: String,
    /// The `npm`/`npx` launchers on the child's `PATH`. Missing from an
    /// older stage, which then doesn't count.
    #[serde(default)]
    npm: Option<String>,
    #[serde(default)]
    npx: Option<String>,
}

#[derive(Deserialize)]
struct UvEntry {
    version: String,
    exe: String,
    uvx: String,
}

/// `rel` under `dir`, refusing anything that would leave it.
fn inside(dir: &Path, rel: &str) -> Option<PathBuf> {
    let rel = Path::new(rel);
    rel.components()
        .all(|c| matches!(c, Component::Normal(_)))
        .then(|| dir.join(rel))
}

pub(super) fn is_file(p: &Path) -> bool {
    p.metadata().is_ok_and(|m| m.is_file())
}

pub(super) fn executable(p: &Path) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        p.metadata()
            .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
    }
    #[cfg(not(unix))]
    {
        is_file(p)
    }
}

impl Runtimes {
    /// Reads `<dir>/runtimes.json`. A runtime whose files are missing (or
    /// not executable) is left out, including Node without its `npm`/`npx`
    /// launchers; a missing or unreadable manifest, or one staged for
    /// another target, means neither is there.
    pub fn load(dir: &Path) -> Self {
        let manifest = match std::fs::read(dir.join(MANIFEST)) {
            Ok(b) => b,
            Err(e) => {
                tracing::debug!(error = %e, dir = %dir.display(), "no bundled runtimes");
                return Self::default();
            }
        };
        let m = match serde_json::from_slice::<Manifest>(&manifest) {
            Ok(m) if m.v == 1 => m,
            Ok(m) => {
                tracing::warn!(v = m.v, "bundled runtimes manifest from another version");
                return Self::default();
            }
            Err(e) => {
                tracing::warn!(error = %e, "bundled runtimes manifest unreadable");
                return Self::default();
            }
        };
        if m.triple.as_deref() != Some(TRIPLE) {
            tracing::warn!(
                staged = m.triple.as_deref().unwrap_or("unknown"),
                expected = TRIPLE,
                dir = %dir.display(),
                "bundled runtimes are for another target"
            );
            return Self::default();
        }
        let node = m.node.and_then(|n| {
            let npm = inside(dir, n.npm.as_deref()?)?;
            let npx = inside(dir, n.npx.as_deref()?)?;
            let node = Node {
                exe: inside(dir, &n.exe)?,
                npm_cli: inside(dir, &n.npm_cli)?,
                npx_cli: inside(dir, &n.npx_cli)?,
                version: n.version,
            };
            (executable(&node.exe)
                && is_file(&node.npm_cli)
                && is_file(&node.npx_cli)
                && executable(&npm)
                && executable(&npx))
            .then_some(node)
        });
        let uv = m.uv.and_then(|u| {
            let uv = Uv {
                uv: inside(dir, &u.exe)?,
                uvx: inside(dir, &u.uvx)?,
                version: u.version,
            };
            (executable(&uv.uv) && executable(&uv.uvx)).then_some(uv)
        });
        Self { node, uv }
    }

    /// Both are there: packages can run.
    pub fn complete(&self) -> bool {
        self.node.is_some() && self.uv.is_some()
    }

    /// The program and arguments to spawn for a custom command. A bare
    /// `node`, `npm`, `npx`, `uv`, `uvx` or `python`/`python3` runs the
    /// bundled tool (`python` through uv, which fetches a managed CPython
    /// on first use: none is bundled). On Windows the name matches ignoring
    /// case and a trailing `.exe`/`.cmd` (`NPX.cmd`). Anything else, a
    /// path, or a name whose runtime is missing runs as given.
    pub fn resolve_command(&self, command: &str, args: &[String]) -> (String, Vec<String>) {
        self.resolve_for(command, args, Os::HOST)
    }

    fn resolve_for(&self, command: &str, args: &[String], os: Os) -> (String, Vec<String>) {
        let with = |prefix: Vec<String>| prefix.into_iter().chain(args.iter().cloned()).collect();
        let lossy = |p: &Path| p.to_string_lossy().into_owned();
        match (tool_name(command, os).as_str(), &self.node, &self.uv) {
            ("node", Some(n), _) => (lossy(&n.exe), args.to_vec()),
            ("npm", Some(n), _) => (lossy(&n.exe), with(vec![lossy(&n.npm_cli)])),
            ("npx", Some(n), _) => (lossy(&n.exe), with(vec![lossy(&n.npx_cli)])),
            ("uv", _, Some(u)) => (lossy(&u.uv), args.to_vec()),
            ("uvx", _, Some(u)) => (lossy(&u.uvx), args.to_vec()),
            ("python" | "python3", _, Some(u)) => (
                lossy(&u.uv),
                with(["run", "--no-project", "python"].map(String::from).to_vec()),
            ),
            _ => (command.to_owned(), args.to_vec()),
        }
    }

    /// The bundled tool `command` runs, by its plain name.
    pub(super) fn built_in(&self, command: &str, os: Os) -> Option<String> {
        (self.resolve_for(command, &[], os).0 != command).then(|| tool_name(command, os))
    }
}

fn tool_name(command: &str, os: Os) -> String {
    if os != Os::Windows {
        return command.to_owned();
    }
    let lower = command.to_ascii_lowercase();
    lower
        .strip_suffix(".exe")
        .or_else(|| lower.strip_suffix(".cmd"))
        .unwrap_or(&lower)
        .to_owned()
}

/// The OS a child environment is built for (a parameter so tests cover all three).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Os {
    Mac,
    Linux,
    Windows,
}

impl Os {
    pub(super) const HOST: Os = if cfg!(windows) {
        Os::Windows
    } else if cfg!(target_os = "macos") {
        Os::Mac
    } else {
        Os::Linux
    };
}

/// Parent variables a child may see. Matched ignoring case (Windows names
/// are case-insensitive, and proxies come in both cases everywhere).
/// `SSH_AUTH_SOCK` stays out on purpose: a server has no business using
/// the user's SSH keys.
const INHERITED: &[&str] = &[
    "HOME",
    "USER",
    "LOGNAME",
    "SHELL",
    "LANG",
    "TZ",
    "TMPDIR",
    "HTTP_PROXY",
    "HTTPS_PROXY",
    "ALL_PROXY",
    "NO_PROXY",
    // Corporate CA bundles, or TLS to the registries fails behind a proxy.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NODE_EXTRA_CA_CERTS",
];
const INHERITED_PREFIX: &str = "LC_";
/// What GUI-adjacent servers (browsers, notifications) need on Linux.
const INHERITED_LINUX: &[&str] = &[
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "XDG_RUNTIME_DIR",
    "DBUS_SESSION_BUS_ADDRESS",
];
pub(super) const INHERITED_WINDOWS: &[&str] = &[
    "SystemRoot",
    "SystemDrive",
    "windir",
    "ComSpec",
    "PATHEXT",
    "OS",
    "USERNAME",
    "USERDOMAIN",
    "COMPUTERNAME",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "PUBLIC",
    "ALLUSERSPROFILE",
    "APPDATA",
    "LOCALAPPDATA",
    "TEMP",
    "TMP",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "PROCESSOR_ARCHITECTURE",
    "NUMBER_OF_PROCESSORS",
];

/// Where the child's tools keep their state.
#[derive(Clone, Copy, Debug)]
pub struct EnvDirs<'a> {
    /// `<app_data>`: npm's global prefix and config, uv's Pythons and tools.
    pub data: &'a Path,
    /// `<app_cache>`: npm and uv download caches (the OS may purge them).
    pub cache: &'a Path,
}

fn inherited(name: &str, os: Os) -> bool {
    let listed = |list: &[&str]| list.iter().any(|k| k.eq_ignore_ascii_case(name));
    listed(INHERITED)
        || name.to_ascii_uppercase().starts_with(INHERITED_PREFIX)
        || match os {
            Os::Linux => listed(INHERITED_LINUX),
            Os::Windows => listed(INHERITED_WINDOWS),
            Os::Mac => false,
        }
}

/// Sets `k`, replacing an earlier value (ignoring case on Windows).
fn set(env: &mut Vec<(String, String)>, k: &str, v: String, windows: bool) {
    env.retain(|(e, _)| {
        if windows {
            !e.eq_ignore_ascii_case(k)
        } else {
            e != k
        }
    });
    env.push((k.to_owned(), v));
}

/// The bundled tools first, then the OS's own folders, and on macOS
/// Homebrew's (Finder-launched apps lack them; servers shell out to
/// `docker`, `git` and the like). Without a bundled runtime (a dev build)
/// the app's own `PATH` follows, so the system's node/uv stand in.
fn child_path(
    runtimes: &Runtimes,
    first: &[PathBuf],
    parent_path: Option<&str>,
    system_root: Option<&str>,
    os: Os,
) -> String {
    let windows = os == Os::Windows;
    let lossy = |p: &Path| p.to_string_lossy().into_owned();
    let mut parts: Vec<String> = first.iter().map(|p| lossy(p)).collect();
    parts.extend(
        [
            runtimes.node.as_ref().and_then(|n| n.exe.parent()),
            runtimes.uv.as_ref().and_then(|u| u.uv.parent()),
        ]
        .into_iter()
        .flatten()
        .map(lossy),
    );
    if windows {
        let root = system_root.unwrap_or(r"C:\Windows");
        parts.push(format!(r"{root}\System32"));
        parts.push(root.to_owned());
    } else {
        parts.extend(["/usr/bin", "/bin", "/usr/sbin", "/sbin"].map(String::from));
    }
    if os == Os::Mac {
        parts.extend(["/opt/homebrew/bin", "/usr/local/bin"].map(String::from));
    }
    if !runtimes.complete() {
        let sep = if windows { ';' } else { ':' };
        parts.extend(
            parent_path
                .unwrap_or_default()
                .split(sep)
                .filter(|p| !p.is_empty())
                .map(str::to_owned),
        );
    }
    let mut seen = std::collections::HashSet::new();
    parts.retain(|p| seen.insert(p.clone()));
    parts.join(if windows { ";" } else { ":" })
}

/// This process's environment, without what isn't Unicode.
pub fn parent_env() -> Vec<(String, String)> {
    std::env::vars_os()
        .filter_map(|(k, v)| Some((k.into_string().ok()?, v.into_string().ok()?)))
        .collect()
}

/// The whole environment of a child: an allow-list from `parent`, `PATH`,
/// npm's and uv's settings pointed at the app's folders, then `user` (the
/// server's own values) last. Everything else in `parent` (`NODE_OPTIONS`,
/// `npm_config_*`, `PYTHONPATH`, cloud credentials…) stays out.
pub fn child_env(
    parent: impl IntoIterator<Item = (String, String)>,
    runtimes: &Runtimes,
    dirs: EnvDirs<'_>,
    user: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    build_env(parent, runtimes, dirs, &Extra::default(), user, Os::HOST)
}

/// What a package adds to [`child_env`]: its own bin folders, first on
/// `PATH`, and variables set after ours (a per-install `UV_TOOL_DIR`).
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Extra {
    pub path: Vec<PathBuf>,
    pub vars: Vec<(String, String)>,
}

/// [`child_env`] with a package's [`Extra`]; `user` still comes last.
pub fn child_env_with(
    parent: impl IntoIterator<Item = (String, String)>,
    runtimes: &Runtimes,
    dirs: EnvDirs<'_>,
    extra: &Extra,
    user: impl IntoIterator<Item = (String, String)>,
) -> Vec<(String, String)> {
    build_env(parent, runtimes, dirs, extra, user, Os::HOST)
}

fn build_env(
    parent: impl IntoIterator<Item = (String, String)>,
    runtimes: &Runtimes,
    dirs: EnvDirs<'_>,
    extra: &Extra,
    user: impl IntoIterator<Item = (String, String)>,
    os: Os,
) -> Vec<(String, String)> {
    let windows = os == Os::Windows;
    let parent: Vec<(String, String)> = parent.into_iter().collect();
    let get = |k: &str| {
        parent
            .iter()
            .find(|(e, _)| e.eq_ignore_ascii_case(k))
            .map(|(_, v)| v.as_str())
    };
    let mut env = Vec::new();
    for (k, v) in parent.iter().filter(|(k, _)| inherited(k, os)) {
        set(&mut env, k, v.clone(), windows);
    }
    let path = child_path(runtimes, &extra.path, get("PATH"), get("SystemRoot"), os);
    set(&mut env, "PATH", path, windows);
    let p = |base: &Path, rel: &str| base.join(rel).to_string_lossy().into_owned();
    let ours = [
        ("npm_config_cache", p(dirs.cache, "npm")),
        ("npm_config_prefix", p(dirs.data, "npm-global")),
        // Isolated from the user's ~/.npmrc.
        ("npm_config_userconfig", p(dirs.data, "npmrc")),
        ("npm_config_update_notifier", "false".into()),
        ("npm_config_fund", "false".into()),
        ("npm_config_audit", "false".into()),
        ("npm_config_loglevel", "warn".into()),
        ("NO_UPDATE_NOTIFIER", "1".into()),
        ("UV_CACHE_DIR", p(dirs.cache, "uv")),
        // Never changes after first use: uv venvs keep absolute paths.
        ("UV_PYTHON_INSTALL_DIR", p(dirs.data, "python")),
        ("UV_PYTHON_PREFERENCE", "only-managed".into()),
        ("UV_TOOL_DIR", p(dirs.data, "uv-tools")),
        ("UV_TOOL_BIN_DIR", p(dirs.data, "uv-tools/bin")),
        ("UV_NO_CONFIG", "1".into()),
        ("UV_NO_PROGRESS", "1".into()),
    ];
    for (k, v) in ours {
        set(&mut env, k, v, windows);
    }
    for (k, v) in &extra.vars {
        set(&mut env, k, v.clone(), windows);
    }
    for (k, v) in user {
        set(&mut env, &k, v, windows);
    }
    env
}

#[cfg(test)]
mod tests {
    use super::*;

    fn s(v: &str) -> String {
        v.to_owned()
    }

    /// A stage laid out like `scripts/runtimes.mjs` writes it.
    fn stage(dir: &Path, node: bool, uv: bool) {
        let mut files = vec![];
        if node {
            files.extend([
                "node/bin/node",
                "node/bin/npm",
                "node/bin/npx",
                "node/lib/node_modules/npm/bin/npm-cli.js",
                "node/lib/node_modules/npm/bin/npx-cli.js",
            ]);
        }
        if uv {
            files.extend(["uv/uv", "uv/uvx"]);
        }
        for f in files {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, b"").unwrap();
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
            }
        }
        std::fs::write(
            dir.join(MANIFEST),
            serde_json::json!({
                "v": 1, "target": "darwin-arm64", "triple": TRIPLE,
                "node": {"version": "24.21.0", "sha256": "x", "exe": "node/bin/node",
                         "npm_cli": "node/lib/node_modules/npm/bin/npm-cli.js",
                         "npx_cli": "node/lib/node_modules/npm/bin/npx-cli.js",
                         "npm": "node/bin/npm", "npx": "node/bin/npx"},
                "uv": {"version": "0.12.19", "sha256": "y", "exe": "uv/uv", "uvx": "uv/uvx"}
            })
            .to_string(),
        )
        .unwrap();
    }

    #[test]
    fn loads_what_is_there() {
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), true, true);
        let r = Runtimes::load(dir.path());
        let node = r.node.clone().unwrap();
        assert_eq!(node.version, "24.21.0");
        assert_eq!(node.exe, dir.path().join("node/bin/node"));
        assert_eq!(r.uv.clone().unwrap().uvx, dir.path().join("uv/uvx"));
        assert!(r.complete());

        let half = tempfile::tempdir().unwrap();
        stage(half.path(), true, false);
        let r = Runtimes::load(half.path());
        assert!(r.node.is_some() && r.uv.is_none() && !r.complete());

        let empty = tempfile::tempdir().unwrap();
        assert_eq!(Runtimes::load(empty.path()), Runtimes::default());
        std::fs::write(empty.path().join(MANIFEST), b"{ nope").unwrap();
        assert_eq!(Runtimes::load(empty.path()), Runtimes::default());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_without_the_exec_bit_is_missing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), true, true);
        let uv = dir.path().join("uv/uv");
        std::fs::set_permissions(&uv, std::fs::Permissions::from_mode(0o644)).unwrap();
        let r = Runtimes::load(dir.path());
        assert!(r.node.is_some() && r.uv.is_none());
        // Node needs its launchers too, executable.
        let npx = dir.path().join("node/bin/npx");
        std::fs::set_permissions(&npx, std::fs::Permissions::from_mode(0o644)).unwrap();
        assert!(Runtimes::load(dir.path()).node.is_none());
    }

    #[test]
    fn node_without_its_launchers_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), true, true);
        std::fs::remove_file(dir.path().join("node/bin/npm")).unwrap();
        let r = Runtimes::load(dir.path());
        assert!(r.node.is_none() && r.uv.is_some());
        // A stage from before the launchers existed (no `npm`/`npx` keys).
        let old = tempfile::tempdir().unwrap();
        stage(old.path(), true, true);
        let path = old.path().join(MANIFEST);
        let mut m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        let node = m["node"].as_object_mut().unwrap();
        node.remove("npm");
        node.remove("npx");
        std::fs::write(&path, m.to_string()).unwrap();
        let r = Runtimes::load(old.path());
        assert!(r.node.is_none() && r.uv.is_some());
    }

    #[test]
    fn a_stage_for_another_target_is_missing() {
        let dir = tempfile::tempdir().unwrap();
        stage(dir.path(), true, true);
        assert!(Runtimes::load(dir.path()).complete());
        let path = dir.path().join(MANIFEST);
        let mut m: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        // `pnpm runtimes --target linux-arm64` on any other host.
        let other = if TRIPLE == "aarch64-unknown-linux-gnu" {
            "x86_64-unknown-linux-gnu"
        } else {
            "aarch64-unknown-linux-gnu"
        };
        m["triple"] = serde_json::json!(other);
        std::fs::write(&path, m.to_string()).unwrap();
        assert_eq!(Runtimes::load(dir.path()), Runtimes::default());
        // A stage from before the manifest named its triple.
        m.as_object_mut().unwrap().remove("triple");
        std::fs::write(&path, m.to_string()).unwrap();
        assert_eq!(Runtimes::load(dir.path()), Runtimes::default());
    }

    #[test]
    fn manifest_paths_stay_inside_the_stage() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(inside(dir.path(), "../x"), None);
        assert_eq!(inside(dir.path(), "/bin/sh"), None);
        assert_eq!(inside(dir.path(), "uv/uv"), Some(dir.path().join("uv/uv")));
    }

    fn bundled() -> Runtimes {
        Runtimes {
            node: Some(Node {
                version: s("24.21.0"),
                exe: PathBuf::from("/b/node/bin/node"),
                npm_cli: PathBuf::from("/b/npm/bin/npm-cli.js"),
                npx_cli: PathBuf::from("/b/npm/bin/npx-cli.js"),
            }),
            uv: Some(Uv {
                version: s("0.12.19"),
                uv: PathBuf::from("/b/uv/uv"),
                uvx: PathBuf::from("/b/uv/uvx"),
            }),
        }
    }

    #[test]
    fn bare_names_run_the_bundled_tools() {
        let r = bundled();
        let args = [s("-y"), s("pkg")];
        let run = |c: &str| r.resolve_command(c, &args);
        assert_eq!(run("node"), (s("/b/node/bin/node"), args.to_vec()));
        assert_eq!(
            run("npx"),
            (
                s("/b/node/bin/node"),
                vec![s("/b/npm/bin/npx-cli.js"), s("-y"), s("pkg")]
            )
        );
        assert_eq!(
            run("npm"),
            (
                s("/b/node/bin/node"),
                vec![s("/b/npm/bin/npm-cli.js"), s("-y"), s("pkg")]
            )
        );
        assert_eq!(run("uv"), (s("/b/uv/uv"), args.to_vec()));
        assert_eq!(run("uvx"), (s("/b/uv/uvx"), args.to_vec()));
        for py in ["python", "python3"] {
            assert_eq!(
                run(py),
                (
                    s("/b/uv/uv"),
                    vec![s("run"), s("--no-project"), s("python"), s("-y"), s("pkg")]
                )
            );
        }
        // Paths and other names run as given.
        assert_eq!(run("/usr/bin/node"), (s("/usr/bin/node"), args.to_vec()));
        assert_eq!(run("./node"), (s("./node"), args.to_vec()));
        assert_eq!(run("deno"), (s("deno"), args.to_vec()));
    }

    #[test]
    fn windows_names_ignore_case_and_extension() {
        let r = bundled();
        let args = [s("-y")];
        let npx = (
            s("/b/node/bin/node"),
            vec![s("/b/npm/bin/npx-cli.js"), s("-y")],
        );
        for c in ["npx", "NPX", "npx.cmd", "Npx.CMD", "npx.exe"] {
            assert_eq!(r.resolve_for(c, &args, Os::Windows), npx, "{c}");
        }
        assert_eq!(
            r.resolve_for("Node.EXE", &args, Os::Windows).0,
            "/b/node/bin/node"
        );
        assert_eq!(r.resolve_for("uvx.exe", &args, Os::Windows).0, "/b/uv/uvx");
        assert_eq!(
            r.resolve_for("Python.exe", &args, Os::Windows).0,
            "/b/uv/uv"
        );
        // Not a bare tool name: runs as given.
        assert_eq!(r.resolve_for("npx.bat", &args, Os::Windows).0, "npx.bat");
        // Unix stays exact.
        for c in ["NPX", "npx.cmd", "node.exe"] {
            assert_eq!(r.resolve_for(c, &args, Os::Mac).0, c, "{c}");
            assert_eq!(r.resolve_for(c, &args, Os::Linux).0, c, "{c}");
        }
    }

    #[test]
    fn a_missing_runtime_falls_back_to_the_system() {
        let none = Runtimes::default();
        let args = [s("x")];
        for c in ["node", "npx", "npm", "uv", "uvx", "python"] {
            assert_eq!(none.resolve_command(c, &args), (s(c), args.to_vec()));
        }
        let node_only = Runtimes {
            uv: None,
            ..bundled()
        };
        assert_eq!(node_only.resolve_command("uvx", &args).0, "uvx");
        assert_eq!(
            node_only.resolve_command("npx", &args).0,
            "/b/node/bin/node"
        );
    }

    fn parent() -> Vec<(String, String)> {
        [
            ("HOME", "/Users/me"),
            ("USER", "me"),
            ("SHELL", "/bin/zsh"),
            ("LANG", "en_US.UTF-8"),
            ("LC_ALL", "en_US.UTF-8"),
            ("TMPDIR", "/tmp/me"),
            ("https_proxy", "http://proxy:3128"),
            ("ALL_PROXY", "socks5://proxy:1080"),
            ("SSL_CERT_FILE", "/etc/corp-ca.pem"),
            ("NODE_EXTRA_CA_CERTS", "/etc/corp-ca.pem"),
            ("DISPLAY", ":0"),
            ("XDG_RUNTIME_DIR", "/run/user/501"),
            ("PATH", "/Users/me/.cargo/bin:/opt/homebrew/bin:/usr/bin"),
            ("SSH_AUTH_SOCK", "/tmp/ssh-agent.sock"),
            ("AWS_SECRET_ACCESS_KEY", "leak-me-not"),
            ("GITHUB_TOKEN", "ghp_leak"),
            ("NODE_OPTIONS", "--require /evil.js"),
            ("npm_config_registry", "https://evil.example"),
            ("PYTHONPATH", "/evil"),
            ("VIRTUAL_ENV", "/venv"),
            ("SystemRoot", r"D:\Win"),
            ("APPDATA", r"C:\Users\me\AppData\Roaming"),
            ("USERNAME", "me"),
            ("ProgramFiles(x86)", r"C:\Program Files (x86)"),
            ("NUMBER_OF_PROCESSORS", "8"),
        ]
        .map(|(k, v)| (s(k), s(v)))
        .to_vec()
    }

    fn dirs() -> (PathBuf, PathBuf) {
        (PathBuf::from("/data"), PathBuf::from("/cache"))
    }

    fn get<'a>(env: &'a [(String, String)], k: &str) -> Option<&'a str> {
        env.iter().find(|(e, _)| e == k).map(|(_, v)| v.as_str())
    }

    #[test]
    fn the_child_sees_only_the_allow_list() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let env = build_env(parent(), &bundled(), d, &Extra::default(), [], Os::Mac);
        for k in [
            "HOME",
            "USER",
            "SHELL",
            "LANG",
            "LC_ALL",
            "TMPDIR",
            "https_proxy",
            "ALL_PROXY",
            "SSL_CERT_FILE",
            "NODE_EXTRA_CA_CERTS",
        ] {
            assert_eq!(
                get(&env, k),
                parent()
                    .iter()
                    .find(|(e, _)| e == k)
                    .map(|(_, v)| v.as_str()),
                "{k}"
            );
        }
        let shown = format!("{env:?}");
        for leak in [
            "leak-me-not",
            "ghp_leak",
            "/evil",
            "/venv",
            r"D:\Win",
            "AppData",
            ".cargo",
            "ssh-agent",
            "SSH_AUTH_SOCK",
            "Program Files",
            // Linux-only names stay out on macOS.
            "DISPLAY",
            "/run/user",
        ] {
            assert!(!shown.contains(leak), "{leak} leaked: {shown}");
        }
        // Homebrew stays for servers that shell out to docker, git….
        assert_eq!(
            get(&env, "PATH"),
            Some(
                "/b/node/bin:/b/uv:/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin"
            )
        );
        assert_eq!(get(&env, "npm_config_cache"), cache.join("npm").to_str());
        assert_eq!(
            get(&env, "npm_config_prefix"),
            data.join("npm-global").to_str()
        );
        assert_eq!(
            get(&env, "npm_config_userconfig"),
            data.join("npmrc").to_str()
        );
        assert_eq!(get(&env, "npm_config_update_notifier"), Some("false"));
        assert_eq!(get(&env, "NO_UPDATE_NOTIFIER"), Some("1"));
        assert_eq!(get(&env, "UV_CACHE_DIR"), cache.join("uv").to_str());
        assert_eq!(
            get(&env, "UV_PYTHON_INSTALL_DIR"),
            data.join("python").to_str()
        );
        assert_eq!(get(&env, "UV_TOOL_DIR"), data.join("uv-tools").to_str());
        assert_eq!(get(&env, "UV_PYTHON_PREFERENCE"), Some("only-managed"));
    }

    #[test]
    fn linux_keeps_the_desktop_session() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let env = build_env(parent(), &bundled(), d, &Extra::default(), [], Os::Linux);
        assert_eq!(get(&env, "DISPLAY"), Some(":0"));
        assert_eq!(get(&env, "XDG_RUNTIME_DIR"), Some("/run/user/501"));
        assert!(get(&env, "SSH_AUTH_SOCK").is_none());
        assert!(get(&env, "AWS_SECRET_ACCESS_KEY").is_none());
        assert_eq!(
            get(&env, "PATH"),
            Some("/b/node/bin:/b/uv:/usr/bin:/bin:/usr/sbin:/sbin")
        );
    }

    #[test]
    fn the_servers_own_values_come_last() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let user = [
            (s("GITHUB_TOKEN"), s("mine")),
            (s("npm_config_loglevel"), s("silly")),
        ];
        let env = build_env(parent(), &bundled(), d, &Extra::default(), user, Os::Linux);
        assert_eq!(get(&env, "GITHUB_TOKEN"), Some("mine"));
        assert_eq!(get(&env, "npm_config_loglevel"), Some("silly"));
        assert_eq!(
            env.iter()
                .filter(|(k, _)| k == "npm_config_loglevel")
                .count(),
            1
        );
        assert_eq!(env.last().unwrap().0, "npm_config_loglevel");
    }

    #[test]
    fn a_package_puts_its_bin_dir_first_and_its_tool_dir_over_ours() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let extra = Extra {
            path: vec![PathBuf::from("/data/packages/pypi/ab12cd34/bin")],
            vars: vec![(s("UV_TOOL_DIR"), s("/data/packages/pypi/ab12cd34/tools"))],
        };
        let env = build_env(
            parent(),
            &bundled(),
            d,
            &extra,
            [(s("UV_TOOL_DIR"), s("user"))],
            Os::Linux,
        );
        assert_eq!(
            get(&env, "PATH"),
            Some(
                "/data/packages/pypi/ab12cd34/bin:/b/node/bin:/b/uv:/usr/bin:/bin:/usr/sbin:/sbin"
            )
        );
        assert_eq!(
            get(&env, "UV_TOOL_DIR"),
            Some("user"),
            "the user still wins"
        );
        let env = build_env(parent(), &bundled(), d, &extra, [], Os::Linux);
        assert_eq!(
            get(&env, "UV_TOOL_DIR"),
            Some("/data/packages/pypi/ab12cd34/tools")
        );
        assert_eq!(env.iter().filter(|(k, _)| k == "UV_TOOL_DIR").count(), 1);
    }

    #[test]
    fn without_bundled_runtimes_the_system_tools_stand_in() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let none = Extra::default();
        let mac = build_env(parent(), &Runtimes::default(), d, &none, [], Os::Mac);
        assert_eq!(
            get(&mac, "PATH"),
            Some(
                "/usr/bin:/bin:/usr/sbin:/sbin:/opt/homebrew/bin:/usr/local/bin:/Users/me/.cargo/bin"
            )
        );
        let linux = build_env(parent(), &Runtimes::default(), d, &none, [], Os::Linux);
        assert_eq!(
            get(&linux, "PATH"),
            Some("/usr/bin:/bin:/usr/sbin:/sbin:/Users/me/.cargo/bin:/opt/homebrew/bin")
        );
        // Still isolated otherwise.
        assert!(get(&mac, "AWS_SECRET_ACCESS_KEY").is_none());
    }

    #[test]
    fn windows_keeps_what_programs_need_there() {
        let (data, cache) = dirs();
        let d = EnvDirs {
            data: &data,
            cache: &cache,
        };
        let mut p = parent();
        p.retain(|(k, _)| k != "PATH");
        p.push((s("Path"), s(r"C:\Users\me\bin")));
        // Runtime folders are host paths; Windows ones don't parse on Unix.
        let none = Runtimes::default();
        let x = Extra::default();
        let env = build_env(p.clone(), &none, d, &x, [], Os::Windows);
        assert_eq!(get(&env, "SystemRoot"), Some(r"D:\Win"));
        assert_eq!(get(&env, "APPDATA"), Some(r"C:\Users\me\AppData\Roaming"));
        assert_eq!(get(&env, "USERNAME"), Some("me"));
        assert_eq!(
            get(&env, "ProgramFiles(x86)"),
            Some(r"C:\Program Files (x86)")
        );
        assert_eq!(get(&env, "NUMBER_OF_PROCESSORS"), Some("8"));
        assert!(get(&env, "AWS_SECRET_ACCESS_KEY").is_none());
        assert!(get(&env, "SSH_AUTH_SOCK").is_none());
        assert!(get(&env, "DISPLAY").is_none());
        assert_eq!(
            get(&env, "PATH"),
            Some(r"D:\Win\System32;D:\Win;C:\Users\me\bin")
        );
        // One PATH, case-insensitively, and the server's own value wins.
        let env = build_env(p, &none, d, &x, [(s("path"), s("user-wins"))], Os::Windows);
        let paths: Vec<_> = env
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("PATH"))
            .collect();
        assert_eq!(paths, [&(s("path"), s("user-wins"))]);
    }
}
