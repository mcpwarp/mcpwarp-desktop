//! Finds the bundled Node.js and uv (docs/PHASE3.md §3, "Resolution at
//! runtime"). Order, in debug builds only: `MCPWARP_RUNTIMES_DIR`, then the
//! stage `pnpm runtimes` writes (`src-tauri/runtimes/current`), so a
//! fresh one wins over a stale copy in `target/debug/runtimes`; then, in
//! every build, the app's resources (`<Resource>/runtimes`, from
//! `bundle.resources`). The first folder with a `runtimes.json` wins; none,
//! or one staged for another target, means "missing" and custom commands
//! use the system's tools.

use std::path::{Path, PathBuf};

use mcpwarp_core::processes::Runtimes;
use mcpwarp_core::processes::runtimes::MANIFEST;
use serde::Serialize;
use tauri::path::BaseDirectory;
use tauri::{AppHandle, Manager};

/// Where `scripts/runtimes.mjs` stages, whichever target it staged for.
fn dev_stage() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("runtimes/current")
}

/// The first candidate holding a manifest. On Windows, as a drive path:
/// Tauri canonicalizes the exe, so the resource folder comes as `\\?\C:\…`,
/// and cmd.exe can't run the `npx.cmd`/`npm.cmd` shims from such a `PATH`.
pub fn locate(
    override_dir: Option<PathBuf>,
    dev_dir: Option<PathBuf>,
    resource_dir: Option<PathBuf>,
) -> Option<PathBuf> {
    [override_dir, dev_dir, resource_dir]
        .into_iter()
        .flatten()
        .find(|d| d.join(MANIFEST).is_file())
        .map(|d| dunce::simplified(&d).to_path_buf())
}

/// Resolved once at startup: the bundle doesn't move while it runs, and a
/// new location after an update or App Translocation is picked up at the
/// next launch.
pub fn resolve(app: &AppHandle) -> (Runtimes, Option<PathBuf>) {
    // Debug builds only: a release must never run binaries from wherever
    // an environment variable points.
    let override_dir = cfg!(debug_assertions)
        .then(|| std::env::var_os("MCPWARP_RUNTIMES_DIR"))
        .flatten()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from);
    let resource_dir = app.path().resolve("runtimes", BaseDirectory::Resource).ok();
    let dev_dir = cfg!(debug_assertions).then(dev_stage);
    match locate(override_dir, dev_dir, resource_dir) {
        Some(dir) => (Runtimes::load(&dir), Some(dir)),
        None => (Runtimes::default(), None),
    }
}

/// One runtime in `runtimes_status`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimeView {
    pub present: bool,
    pub version: Option<String>,
    pub path: Option<String>,
}

/// What `runtimes_status` returns.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct RuntimesStatus {
    pub node: RuntimeView,
    pub uv: RuntimeView,
    /// A debug build, where the fix for a missing runtime is `pnpm
    /// runtimes` rather than reinstalling.
    pub debug_build: bool,
}

impl From<&Runtimes> for RuntimesStatus {
    fn from(r: &Runtimes) -> Self {
        let view = |v: Option<(&str, &Path)>| RuntimeView {
            present: v.is_some(),
            version: v.map(|(ver, _)| ver.to_owned()),
            path: v.map(|(_, p)| p.display().to_string()),
        };
        Self {
            node: view(
                r.node
                    .as_ref()
                    .map(|n| (n.version.as_str(), n.exe.as_path())),
            ),
            uv: view(r.uv.as_ref().map(|u| (u.version.as_str(), u.uv.as_path()))),
            debug_build: cfg!(debug_assertions),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn manifest(dir: &Path) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join(MANIFEST), b"{\"v\":1}").unwrap();
    }

    #[test]
    fn the_first_folder_with_a_manifest_wins() {
        let root = tempfile::tempdir().unwrap();
        let (ov, res, dev) = (
            root.path().join("override"),
            root.path().join("Resources/runtimes"),
            root.path().join("src-tauri/runtimes/current"),
        );
        // Release: no dev folder is passed, the bundle's resources win.
        manifest(&res);
        assert_eq!(locate(None, None, Some(res.clone())), Some(res.clone()));
        // Dev: the fresh stage wins over a (possibly stale) resource copy.
        manifest(&dev);
        assert_eq!(
            locate(None, Some(dev.clone()), Some(res.clone())),
            Some(dev.clone())
        );
        // Dev before `pnpm runtimes`: the stage has only its `.keep`.
        assert_eq!(
            locate(None, Some(root.path().join("empty")), Some(res.clone())),
            Some(res.clone())
        );
        assert_eq!(locate(None, Some(root.path().join("empty")), None), None);
        // The env override wins when it has one.
        manifest(&ov);
        assert_eq!(
            locate(Some(ov.clone()), Some(dev.clone()), Some(res.clone())),
            Some(ov)
        );
        assert_eq!(
            locate(Some(root.path().join("nope")), None, Some(res.clone())),
            Some(res)
        );
        // Missing everywhere.
        assert_eq!(locate(None, None, None), None);
    }

    #[cfg(windows)]
    #[test]
    fn a_verbatim_folder_comes_back_as_a_drive_path() {
        let root = tempfile::tempdir().unwrap();
        let res = root.path().join("runtimes");
        manifest(&res);
        let verbatim = std::fs::canonicalize(&res).unwrap();
        assert!(
            verbatim.to_str().unwrap().starts_with(r"\\?\"),
            "{verbatim:?}"
        );
        let found = locate(None, None, Some(verbatim.clone())).unwrap();
        assert!(!found.to_str().unwrap().starts_with(r"\\"), "{found:?}");
        assert_eq!(found, PathBuf::from(&verbatim.to_str().unwrap()[4..]));
    }

    #[test]
    fn status_shows_versions_and_paths() {
        use mcpwarp_core::processes::runtimes::Node;
        let r = Runtimes {
            node: Some(Node {
                version: "24.21.0".into(),
                exe: PathBuf::from("/r/node/bin/node"),
                npm_cli: PathBuf::from("/r/npm-cli.js"),
                npx_cli: PathBuf::from("/r/npx-cli.js"),
            }),
            uv: None,
        };
        assert_eq!(
            serde_json::to_value(RuntimesStatus::from(&r)).unwrap(),
            serde_json::json!({
                "node": {"present": true, "version": "24.21.0", "path": "/r/node/bin/node"},
                "uv": {"present": false, "version": null, "path": null},
                "debug_build": cfg!(debug_assertions)
            })
        );
    }

    /// Runs the staged tools for real, with the child environment the app
    /// gives servers. `MCPWARP_RUNTIMES_TEST=1` after `pnpm runtimes`;
    /// `MCPWARP_RUNTIMES_DIR` points at a copy elsewhere (CI: a Windows
    /// profile path with a space in it).
    #[test]
    fn staged_runtimes_run() {
        if std::env::var("MCPWARP_RUNTIMES_TEST").as_deref() != Ok("1") {
            return;
        }
        let dir = std::env::var_os("MCPWARP_RUNTIMES_DIR")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(dev_stage);
        // Canonical, as Tauri resolves the bundle's resources (`\\?\C:\…`
        // on Windows), then through `locate`, as the app finds it.
        let dir = std::fs::canonicalize(&dir)
            .ok()
            .and_then(|d| locate(Some(d), None, None))
            .unwrap_or_else(|| panic!("nothing staged in {}; run `pnpm runtimes`", dir.display()));
        let r = Runtimes::load(&dir);
        assert!(
            r.complete(),
            "nothing staged in {}; run `pnpm runtimes`",
            dir.display()
        );
        let scratch = tempfile::tempdir().unwrap();
        let env = mcpwarp_core::processes::runtimes::child_env(
            std::env::vars(),
            &r,
            mcpwarp_core::processes::runtimes::EnvDirs {
                data: &scratch.path().join("data"),
                cache: &scratch.path().join("cache"),
            },
            [],
        );
        let run = |cmd: &str, args: &[&str]| {
            let args: Vec<String> = args.iter().map(|s| (*s).to_owned()).collect();
            let (program, args) = r.resolve_command(cmd, &args);
            let out = std::process::Command::new(&program)
                .args(&args)
                .env_clear()
                .envs(env.iter().map(|(k, v)| (k, v)))
                .current_dir(scratch.path())
                .output()
                .unwrap_or_else(|e| panic!("{program}: {e}"));
            let text = format!(
                "{}{}",
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
            println!(
                "$ {cmd} {} -> {} {}",
                args.join(" "),
                out.status,
                text.trim()
            );
            assert!(out.status.success(), "{cmd}: {text}");
            text
        };
        run("node", &["-e", "process.exit(0)"]);
        let v = run("node", &["--version"]);
        assert_eq!(v.trim(), format!("v{}", r.node.as_ref().unwrap().version));
        let uv = run("uv", &["--version"]);
        assert!(uv.contains(&r.uv.as_ref().unwrap().version), "{uv}");
        run("uvx", &["--version"]);
        run("npm", &["--version"]);
        run("npx", &["--version"]);
        // `npm`/`npx` by name from the child's PATH, as scripts and servers
        // that shell out call them (the shims; `.cmd` on Windows).
        #[cfg(unix)]
        {
            run("sh", &["-c", "npx --version && npm --version"]);
            let found = run("sh", &["-c", "command -v npx"]);
            let found = Path::new(found.trim());
            assert!(
                found.starts_with(&dir),
                "npx resolves to {} outside {}",
                found.display(),
                dir.display()
            );
        }
        #[cfg(windows)]
        {
            assert!(
                env.iter().all(|(_, v)| !v.contains(r"\\?\")),
                "verbatim path in the child's environment: {env:?}"
            );
            run("cmd", &["/C", "npx --version && npm --version"]);
        }
        // The isolation reaches npm: its cache is ours, not ~/.npm.
        let cache = run("npm", &["config", "get", "cache"]);
        assert_eq!(
            cache.trim(),
            // Joined per part: `cache/npm` keeps its `/` on Windows.
            scratch.path().join("cache").join("npm").to_string_lossy()
        );
    }
}
