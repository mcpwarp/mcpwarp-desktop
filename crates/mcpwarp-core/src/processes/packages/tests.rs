use super::*;
use std::sync::atomic::{AtomicUsize, Ordering};

use serde_json::json;

use crate::processes::runtimes::{Node, Uv};

/// Writes what npm or uv would, from the job alone: no processes, no
/// network.
pub(crate) struct FakeRunner {
    pub(crate) runs: AtomicUsize,
    /// npm `bin` written into the package's `package.json`.
    pub(crate) npm_bin: serde_json::Value,
    /// Executables uv would put in `bin/`.
    pub(crate) pypi_bins: Vec<String>,
    pub(crate) delay: Duration,
    /// Fail with these last words.
    pub(crate) fail: Mutex<Option<String>>,
    /// Wait for a cancel instead of finishing.
    pub(crate) hang: bool,
    /// What the PyPI programs contain (written executable), for tests that
    /// really run them.
    pub(crate) pypi_script: Option<String>,
}

impl FakeRunner {
    pub(crate) fn new() -> Self {
        Self {
            runs: AtomicUsize::new(0),
            npm_bin: json!({"server-x": "dist/index.js"}),
            pypi_bins: vec!["server-x".into()],
            delay: Duration::ZERO,
            fail: Mutex::new(None),
            hang: false,
            pypi_script: None,
        }
    }

    pub(crate) fn runs(&self) -> usize {
        self.runs.load(Ordering::SeqCst)
    }
}

impl InstallRunner for FakeRunner {
    fn run<'a>(
        &'a self,
        job: &'a InstallJob,
        on_line: LineSink<'a>,
        mut cancel: Cancel,
    ) -> BoxFuture<'a, Result<(), InstallError>> {
        Box::pin(async move {
            self.runs.fetch_add(1, Ordering::SeqCst);
            on_line("Resolving dependencies".into());
            on_line(format!("Downloading {}", job.pkg.package));
            if self.hang {
                cancel.cancelled().await;
                return Err(InstallError::Cancelled);
            }
            tokio::time::sleep(self.delay).await;
            if let Some(words) = self.fail.lock().unwrap().clone() {
                return Err(InstallError::Failed {
                    detail: words.clone(),
                    tail: vec![words],
                });
            }
            match job.pkg.registry {
                Registry::Npm => {
                    let pkg_dir = job.dir.join("node_modules").join(&job.pkg.package);
                    std::fs::create_dir_all(pkg_dir.join("dist")).unwrap();
                    std::fs::write(
                        pkg_dir.join("package.json"),
                        json!({"name": job.pkg.package, "version": job.pkg.version, "bin": self.npm_bin})
                            .to_string(),
                    )
                    .unwrap();
                    std::fs::write(pkg_dir.join("dist/index.js"), "#!/usr/bin/env node\n").unwrap();
                }
                Registry::Pypi => {
                    std::fs::create_dir_all(job.dir.join("bin")).unwrap();
                    for b in &self.pypi_bins {
                        let file = if cfg!(windows) {
                            format!("{b}.exe")
                        } else {
                            b.clone()
                        };
                        let path = job.dir.join("bin").join(file);
                        std::fs::write(&path, self.pypi_script.as_deref().unwrap_or("")).unwrap();
                        #[cfg(unix)]
                        if self.pypi_script.is_some() {
                            use std::os::unix::fs::PermissionsExt;
                            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))
                                .unwrap();
                        }
                    }
                }
            }
            on_line("Installed 1 package".into());
            Ok(())
        })
    }
}

/// Paths only; nothing runs them.
pub(crate) fn fake_runtimes(dir: &Path) -> Runtimes {
    Runtimes {
        node: Some(Node {
            version: "24.21.0".into(),
            exe: dir.join("rt/node/bin/node"),
            npm_cli: dir.join("rt/npm-cli.js"),
            npx_cli: dir.join("rt/npx-cli.js"),
        }),
        uv: Some(Uv {
            version: "0.12.19".into(),
            uv: dir.join("rt/uv/uv"),
            uvx: dir.join("rt/uv/uvx"),
        }),
    }
}

pub(crate) fn npm(package: &str, version: &str) -> PackageRef {
    PackageRef {
        registry: Registry::Npm,
        package: package.into(),
        version: version.into(),
    }
}

fn pypi(package: &str, version: &str) -> PackageRef {
    PackageRef {
        registry: Registry::Pypi,
        package: package.into(),
        version: version.into(),
    }
}

fn bin(name: &str, path: &str) -> Bin {
    Bin {
        name: name.into(),
        path: path.into(),
    }
}

struct Setup {
    dir: tempfile::TempDir,
    runtimes: Runtimes,
    installs: Installs,
    runner: Arc<FakeRunner>,
}

impl Setup {
    fn new(runner: FakeRunner) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let runner = Arc::new(runner);
        Self {
            runtimes: fake_runtimes(dir.path()),
            installs: Installs::new(dir.path().join("data/packages"), runner.clone()),
            runner,
            dir,
        }
    }

    fn env(&self) -> InstallEnv<'_> {
        InstallEnv {
            runtimes: &self.runtimes,
            dirs: EnvDirs {
                data: self.dir.path(),
                cache: self.dir.path(),
            },
        }
    }

    async fn ensure(&self, pkg: &PackageRef) -> Result<Installed, InstallError> {
        self.installs
            .ensure(pkg, self.env(), &|_, _| {}, Cancel::never())
            .await
    }
}

#[test]
fn install_dirs_are_a_short_hash_per_name_and_version() {
    let a = npm("@modelcontextprotocol/server-everything", "2025.9.25");
    let h = a.hash8();
    assert_eq!(h.len(), 8);
    assert!(
        h.chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
    );
    // sha256("x@1.0.0") starts with these bytes.
    let d = ring::digest::digest(&ring::digest::SHA256, b"x@1.0.0");
    let want: String = d.as_ref()[..4].iter().map(|b| format!("{b:02x}")).collect();
    assert_eq!(npm("x", "1.0.0").hash8(), want);
    assert_eq!(a.key(), format!("npm/{h}"));
    assert_ne!(a.hash8(), npm(&a.package, "2025.9.26").hash8());
    let installs = Installs::new(PathBuf::from("/data/packages"), Arc::new(FakeRunner::new()));
    assert_eq!(
        installs.dir(&pypi("mcp-server-fetch", "2025.4.7")),
        PathBuf::from("/data/packages/pypi").join(pypi("mcp-server-fetch", "2025.4.7").hash8())
    );
    assert_eq!(
        a.describe(),
        "@modelcontextprotocol/server-everything 2025.9.25"
    );
}

#[test]
fn npm_bin_string_or_object() {
    let one = npm_bins("@scope/server-x", &json!({"bin": "./dist/cli.js"}));
    assert_eq!(
        one,
        [bin("server-x", "node_modules/@scope/server-x/dist/cli.js")]
    );
    let many = npm_bins(
        "tools",
        &json!({"bin": {"b-admin": "admin.js", "a-server": "./lib/srv.js",
                        "up": "./lib/../srv.js", "evil": "../../x", "abs": "/bin/sh"}}),
    );
    // Sorted by name; paths with `..` or a root are dropped.
    assert_eq!(
        many,
        [
            bin("a-server", "node_modules/tools/lib/srv.js"),
            bin("b-admin", "node_modules/tools/admin.js")
        ]
    );
    assert!(npm_bins("x", &json!({"name": "x"})).is_empty());
}

#[test]
fn picking_the_program() {
    let one = [bin("whatever", "a.js")];
    assert_eq!(
        pick_bin(Registry::Npm, "@s/x", &one, None),
        Pick::One(&one[0])
    );
    let many = [bin("server-x", "a.js"), bin("server-x-admin", "b.js")];
    assert_eq!(
        pick_bin(Registry::Npm, "@scope/server-x", &many, None),
        Pick::One(&many[0])
    );
    let other = [bin("b", "a.js"), bin("a", "b.js")];
    assert_eq!(
        pick_bin(Registry::Npm, "server-x", &other, None),
        Pick::Choose(vec!["a".into(), "b".into()])
    );
    assert_eq!(
        pick_bin(Registry::Npm, "server-x", &other, Some("b")),
        Pick::One(&other[0])
    );
    // A command the package doesn't have: pick again.
    assert_eq!(
        pick_bin(Registry::Npm, "server-x", &other, Some("c")),
        Pick::Choose(vec!["a".into(), "b".into()])
    );
    assert_eq!(pick_bin(Registry::Npm, "x", &[], None), Pick::None);
    // PyPI names match after PEP 503 normalisation.
    let py = [
        bin("mcp_server.fetch", "bin/mcp_server.fetch"),
        bin("other", "bin/other"),
    ];
    assert_eq!(
        pick_bin(Registry::Pypi, "MCP-Server-Fetch", &py, None),
        Pick::One(&py[0])
    );
    assert_eq!(normalize_pypi("A__b.-C"), "a-b-c");
}

#[tokio::test]
async fn npm_install_writes_the_marker_and_is_reused() {
    let s = Setup::new(FakeRunner::new());
    let pkg = npm("@scope/server-x", "1.2.3");
    assert!(s.installs.find(&pkg).is_none());
    let i = s.ensure(&pkg).await.unwrap();
    assert_eq!(i.dir, s.installs.dir(&pkg));
    assert_eq!(
        i.bins,
        [bin(
            "server-x",
            "node_modules/@scope/server-x/dist/index.js"
        )]
    );
    let marker: serde_json::Value =
        serde_json::from_slice(&std::fs::read(i.dir.join(MARKER)).unwrap()).unwrap();
    assert_eq!(marker["registry"], "npm");
    assert_eq!(marker["package"], "@scope/server-x");
    assert_eq!(marker["version"], "1.2.3");
    assert!(marker["installed_at"].as_u64().unwrap() > 0);
    assert_eq!(s.ensure(&pkg).await.unwrap(), i);
    assert_eq!(s.runner.runs(), 1, "reused, not reinstalled");
    // A marker for another package (a hash clash, a hand edit) isn't ours.
    let mut m = marker.clone();
    m["version"] = json!("9.9.9");
    std::fs::write(i.dir.join(MARKER), m.to_string()).unwrap();
    assert!(s.installs.find(&pkg).is_none());
}

#[tokio::test]
async fn a_half_done_install_is_redone_and_a_failed_one_leaves_nothing() {
    let s = Setup::new(FakeRunner::new());
    let pkg = pypi("mcp-server-fetch", "2025.4.7");
    let dir = s.installs.dir(&pkg);
    std::fs::create_dir_all(dir.join("junk")).unwrap();
    let i = s.ensure(&pkg).await.unwrap();
    assert!(!dir.join("junk").exists(), "started over");
    assert_eq!(i.bins.len(), 1);
    assert_eq!(i.bins[0].name, "server-x");

    let other = pypi("mcp-server-time", "1.0.0");
    *s.runner.fail.lock().unwrap() = Some("No solution found when resolving".into());
    let e = s.ensure(&other).await.unwrap_err();
    assert_eq!(e.to_string(), "No solution found when resolving");
    assert_eq!(e.tail(), ["No solution found when resolving"]);
    assert!(!s.installs.dir(&other).exists());
}

#[tokio::test]
async fn the_same_package_twice_at_once_installs_once() {
    let mut r = FakeRunner::new();
    r.delay = Duration::from_millis(200);
    let s = Setup::new(r);
    let pkg = npm("server-x", "1.0.0");
    let (a, b) = tokio::join!(s.ensure(&pkg), s.ensure(&pkg));
    assert_eq!(a.unwrap(), b.unwrap());
    assert_eq!(s.runner.runs(), 1);
    // Different versions don't wait for each other's lock and get their own dirs.
    let (v1, v2) = (npm("server-x", "1.0.1"), npm("server-x", "1.0.2"));
    let (c, d) = tokio::join!(s.ensure(&v1), s.ensure(&v2));
    assert_ne!(c.unwrap().dir, d.unwrap().dir);
    assert_eq!(s.runner.runs(), 3);
}

#[tokio::test]
async fn progress_moves_forward_only_and_keeps_every_line() {
    let s = Setup::new(FakeRunner::new());
    let seen = Mutex::new(Vec::new());
    let progress = |p: ProgressPhase, l: Option<String>| seen.lock().unwrap().push((p, l));
    s.installs
        .ensure(
            &npm("server-x", "1.0.0"),
            s.env(),
            &progress,
            Cancel::never(),
        )
        .await
        .unwrap();
    let seen = seen.into_inner().unwrap();
    use ProgressPhase::*;
    assert_eq!(
        seen,
        [
            (Downloading, None),
            // "Resolving dependencies" says nothing about a phase.
            (Downloading, Some("Resolving dependencies".into())),
            (Downloading, Some("Downloading server-x".into())),
            (Installing, Some("Installed 1 package".into())),
            (Installing, None),
        ]
    );
    assert!(seen.windows(2).all(|w| w[0].0 <= w[1].0));
    assert_eq!(
        phase_of("npm http fetch GET 200 https://registry.npmjs.org/x 12ms"),
        Some(Downloading)
    );
    assert_eq!(phase_of("added 93 packages in 3s"), Some(Installing));
    assert_eq!(phase_of(" Downloaded cpython-3.13.7"), Some(Downloading));
    assert_eq!(phase_of("Using CPython 3.13.7"), None);
}

#[tokio::test]
async fn a_cancelled_install_stops_and_leaves_nothing() {
    let mut r = FakeRunner::new();
    r.hang = true;
    let s = Setup::new(r);
    let pkg = npm("server-x", "1.0.0");
    let (tx, rx) = watch::channel(false);
    let run = s
        .installs
        .ensure(&pkg, s.env(), &|_, _| {}, Cancel::new(rx));
    let cancel = async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        tx.send(true).unwrap();
    };
    let (r, ()) = tokio::join!(run, cancel);
    assert_eq!(r.unwrap_err(), InstallError::Cancelled);
    assert!(!s.installs.dir(&pkg).exists());
}

#[test]
fn pypi_names_share_an_install_whatever_the_spelling() {
    let a = pypi("Mcp_Server.Fetch", "2025.4.7");
    let b = pypi("mcp-server-fetch", "2025.4.7");
    assert_eq!(a.key(), b.key());
    // npm names are exact.
    assert_ne!(
        npm("Server-X", "1.0.0").key(),
        npm("server-x", "1.0.0").key()
    );
}

#[tokio::test]
async fn a_pypi_install_is_found_under_another_spelling() {
    let s = Setup::new(FakeRunner::new());
    s.ensure(&pypi("Mcp_Server_Fetch", "2025.4.7"))
        .await
        .unwrap();
    assert!(
        s.installs
            .find(&pypi("mcp-server-fetch", "2025.4.7"))
            .is_some()
    );
    assert_eq!(s.runner.runs(), 1);
}

#[tokio::test]
async fn gc_during_an_install_leaves_it_alone() {
    let mut r = FakeRunner::new();
    r.delay = Duration::from_millis(300);
    let s = Setup::new(r);
    let pkg = npm("server-x", "1.0.0");
    let gc_mid_install = async {
        // The install has started (its dir exists) but isn't done.
        let dir = s.installs.dir(&pkg);
        for _ in 0..100 {
            if dir.exists() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(dir.exists());
        s.installs.gc(|_| false)
    };
    let (installed, removed) = tokio::join!(s.ensure(&pkg), gc_mid_install);
    assert!(removed.is_empty(), "{removed:?}");
    installed.unwrap();
    assert!(s.installs.find(&pkg).is_some());
}

#[tokio::test]
async fn gc_goes_through_the_trash_and_a_crash_leaves_no_marker() {
    let s = Setup::new(FakeRunner::new());
    let pkg = npm("server-x", "1.0.0");
    s.ensure(&pkg).await.unwrap();
    // What a GC that crashed after the rename leaves behind.
    let leftover = s.installs.root().join(".trash-1-2-3");
    std::fs::create_dir_all(leftover.join("node_modules/x")).unwrap();
    std::fs::write(leftover.join(MARKER), b"{}").unwrap();
    assert_eq!(s.installs.gc(|_| false), [pkg.key()]);
    let left: Vec<_> = std::fs::read_dir(s.installs.root())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    assert!(left.iter().all(|n| !n.starts_with(".trash-")), "{left:?}");
    // The sweep on its own, as a start runs it.
    std::fs::create_dir_all(&leftover).unwrap();
    s.installs.sweep_trash();
    assert!(!leftover.exists());
}

#[cfg(unix)]
fn pidfiles_named(dir: &Path, prefix: &str) -> Vec<String> {
    std::fs::read_dir(dir)
        .map(|it| {
            it.flatten()
                .filter_map(|e| e.file_name().into_string().ok())
                .filter(|n| n.starts_with(prefix) && n.ends_with(".json"))
                .collect()
        })
        .unwrap_or_default()
}

/// A real installer (here `sleep`) has a pidfile while it runs, and none
/// once it's cancelled; the process group is gone too.
#[cfg(unix)]
#[tokio::test]
async fn a_running_installer_has_a_pidfile_until_it_ends() {
    let dir = tempfile::tempdir().unwrap();
    let run = dir.path().join("run");
    let runner = ProcessRunner {
        run_dir: Some(run.clone()),
        ..ProcessRunner::default()
    };
    let job = InstallJob {
        pkg: npm("server-x", "1.0.0"),
        dir: dir.path().to_owned(),
        spec: LaunchSpec {
            program: "sleep".into(),
            args: vec!["30".into()],
            env: vec![("PATH".into(), "/usr/bin:/bin".into())],
            clear_env: true,
            cwd: Some(dir.path().to_owned()),
        },
    };
    let (tx, rx) = watch::channel(false);
    let check = async {
        let mut seen = Vec::new();
        for _ in 0..200 {
            seen = pidfiles_named(&run, ".install.");
            if !seen.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let f: super::super::PidFile =
            serde_json::from_slice(&std::fs::read(run.join(&seen[0])).unwrap()).unwrap();
        assert_eq!(f.exe, "sleep");
        tx.send(true).unwrap();
        f.pid
    };
    let (r, pid) = tokio::join!(runner.run(&job, &|_| {}, Cancel::new(rx)), check);
    assert_eq!(r.unwrap_err(), InstallError::Cancelled);
    assert!(
        pidfiles_named(&run, ".install.").is_empty(),
        "removed when it ended"
    );
    for _ in 0..250 {
        if super::super::process_start_time(pid).is_none() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("the installer {pid} still runs");
}

/// Pins the order: the marker goes before the rename. With the packages
/// folder read-only the rename fails, so GC stops between the two steps
/// (where a crash would): the marker must already be gone, leaving a dir
/// that reads as half-done and is reinstalled, never a committed-looking
/// half-deleted tree.
#[cfg(unix)]
#[tokio::test]
async fn gc_removes_the_marker_before_it_moves_the_dir() {
    use std::os::unix::fs::PermissionsExt;
    let s = Setup::new(FakeRunner::new());
    let pkg = npm("server-x", "1.0.0");
    let i = s.ensure(&pkg).await.unwrap();
    let root = s.installs.root().to_owned();
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o555)).unwrap();
    let removed = s.installs.gc(|_| false);
    std::fs::set_permissions(&root, std::fs::Permissions::from_mode(0o755)).unwrap();
    if !removed.is_empty() {
        // Running as root: permissions don't stop the rename.
        return;
    }
    assert!(i.dir.exists(), "the rename failed, the dir stays");
    assert!(!i.dir.join(MARKER).exists(), "but its marker is gone");
    assert!(s.installs.find(&pkg).is_none());
}

#[test]
fn network_trouble_is_told_from_a_refusal() {
    let failed = |lines: &[&str]| InstallError::Failed {
        detail: lines.last().unwrap().to_string(),
        tail: lines.iter().map(|l| l.to_string()).collect(),
    };
    assert!(
        failed(&[
            "npm error code ENOTFOUND",
            "npm error network request to https://registry.npmjs.org failed"
        ])
        .is_network()
    );
    assert!(
        failed(&[
            "error: Failed to fetch: `https://pypi.org/simple/x/`",
            "dns error"
        ])
        .is_network()
    );
    assert!(
        !failed(&[
            "npm error code E404",
            "npm error 404 Not Found - GET https://registry.npmjs.org/x"
        ])
        .is_network()
    );
    assert!(!failed(&["npm error code ETARGET", "No matching version found"]).is_network());
    assert!(!failed(&["× No solution found when resolving tool dependencies"]).is_network());
    assert!(!failed(&["gyp ERR! build error"]).is_network());
    assert!(!InstallError::Timeout { tail: vec![] }.is_network());
}

#[tokio::test]
async fn gc_removes_what_nothing_uses() {
    let s = Setup::new(FakeRunner::new());
    let keep = npm("server-x", "1.0.0");
    let drop1 = npm("server-x", "0.9.0");
    let drop2 = pypi("mcp-server-fetch", "2025.4.7");
    for p in [&keep, &drop1, &drop2] {
        s.ensure(p).await.unwrap();
    }
    std::fs::write(s.installs.root().join("npm/stray-file"), b"").unwrap();
    let mut removed = s.installs.gc(|k| k == keep.key());
    removed.sort();
    let mut want = vec![drop1.key(), drop2.key(), "npm/stray-file".to_owned()];
    want.sort();
    assert_eq!(removed, want);
    assert!(s.installs.find(&keep).is_some());
    assert!(!s.installs.dir(&drop1).exists() && !s.installs.dir(&drop2).exists());
    // An install in progress is left alone.
    let busy = s.installs.busy(&drop1.key());
    std::fs::create_dir_all(s.installs.dir(&drop1)).unwrap();
    assert!(s.installs.gc(|_| false).iter().all(|k| *k != drop1.key()));
    assert!(s.installs.dir(&drop1).exists());
    drop(busy);
    assert!(s.installs.gc(|_| false).contains(&drop1.key()));
    assert!(s.installs.gc(|_| false).is_empty());
}

#[test]
fn installer_commands() {
    let s = Setup::new(FakeRunner::new());
    let lossy = |p: PathBuf| p.to_string_lossy().into_owned();
    let pkg = npm("@scope/server-x", "1.2.3");
    let job = s.installs.job(&pkg, s.env()).unwrap();
    let dir = s.installs.dir(&pkg);
    assert_eq!(
        job.spec.program,
        lossy(s.dir.path().join("rt/node/bin/node"))
    );
    assert_eq!(
        job.spec.args,
        [
            lossy(s.dir.path().join("rt/npm-cli.js")),
            "install".into(),
            "--prefix".into(),
            lossy(dir.clone()),
            "--omit=dev".into(),
            "--no-audit".into(),
            "--no-fund".into(),
            "--loglevel=http".into(),
            "--".into(),
            "@scope/server-x@1.2.3".into(),
        ]
    );
    assert!(job.spec.clear_env);
    assert_eq!(job.spec.cwd.as_deref(), Some(dir.as_path()));

    let pkg = pypi("mcp-server-fetch", "2025.4.7");
    let job = s.installs.job(&pkg, s.env()).unwrap();
    let dir = s.installs.dir(&pkg);
    assert_eq!(job.spec.program, lossy(s.dir.path().join("rt/uv/uv")));
    assert_eq!(
        job.spec.args,
        ["tool", "install", "--", "mcp-server-fetch==2025.4.7"]
    );
    let get = |k: &str| {
        job.spec
            .env
            .iter()
            .find(|(e, _)| e == k)
            .map(|(_, v)| v.clone())
    };
    assert_eq!(get("UV_TOOL_DIR"), Some(lossy(dir.join("tools"))));
    assert_eq!(get("UV_TOOL_BIN_DIR"), Some(lossy(dir.join("bin"))));
    assert_eq!(get("UV_COMPILE_BYTECODE"), Some("1".into()));
    assert_eq!(
        get("UV_PYTHON_INSTALL_DIR"),
        Some(lossy(s.dir.path().join("python")))
    );

    let bare = Installs::new(s.dir.path().join("p"), Arc::new(FakeRunner::new()));
    let none = Runtimes::default();
    let env = InstallEnv {
        runtimes: &none,
        dirs: s.env().dirs,
    };
    assert_eq!(bare.job(&pkg, env).unwrap_err(), InstallError::NoRuntime);
}

#[tokio::test]
async fn what_runs_for_each_registry() {
    let s = Setup::new(FakeRunner::new());
    let lossy = |p: PathBuf| p.to_string_lossy().into_owned();
    let i = s.ensure(&npm("server-x", "1.0.0")).await.unwrap();
    let p = i.prepare(&i.bins[0], &s.runtimes).unwrap();
    assert_eq!(p.program, lossy(s.dir.path().join("rt/node/bin/node")));
    assert_eq!(
        p.prefix,
        [lossy(i.dir.join("node_modules/server-x/dist/index.js"))]
    );
    assert_eq!(p.extra.path, [i.dir.join("node_modules").join(".bin")]);
    // A native program in an npm package runs as is.
    let native = i.dir.join("node_modules/server-x/native");
    std::fs::write(&native, b"\x7fELF\x02\x01").unwrap();
    let p = i
        .prepare(&bin("native", "node_modules/server-x/native"), &s.runtimes)
        .unwrap();
    assert_eq!((p.program, p.prefix.len()), (lossy(native), 0));

    let i = s
        .ensure(&pypi("mcp-server-fetch", "2025.4.7"))
        .await
        .unwrap();
    let p = i.prepare(&i.bins[0], &s.runtimes).unwrap();
    assert_eq!(p.program, lossy(i.dir.join(&i.bins[0].path)));
    assert!(p.prefix.is_empty());
    assert_eq!(p.extra.path, [i.dir.join("bin")]);
    assert!(
        p.extra
            .vars
            .contains(&("UV_TOOL_DIR".into(), lossy(i.dir.join("tools"))))
    );

    let i = s.ensure(&npm("server-y", "1.0.0")).await.unwrap();
    assert_eq!(
        i.prepare(&i.bins[0], &Runtimes::default()).unwrap_err(),
        NO_RUNTIME
    );
}
