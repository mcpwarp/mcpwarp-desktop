//! The real package flow against npm and PyPI, with the bundled Node.js
//! and uv. Network, so gated: `MCPWARP_PACKAGES_TEST=1` after `pnpm
//! runtimes` (or `MCPWARP_RUNTIMES_DIR=<stage>`):
//!
//! ```sh
//! MCPWARP_PACKAGES_TEST=1 cargo test -p mcpwarp-core --test packages -- --nocapture
//! ```
//!
//! Everything (installs, caches, uv's Python) goes under a temp dir.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use mcpwarp_core::config::{Registry, Target};
use mcpwarp_core::logs::LogBook;
use mcpwarp_core::processes::{
    Dirs, MemorySecrets, PackageRef, PackageTestResult, ProcessLauncher, ProcessManager,
    ProcessState, RunSpec, Runtimes, TestSpec,
};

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

async fn test_one(pm: &ProcessManager, registry: Registry, package: &str) -> (String, String) {
    let started = Instant::now();
    let (_tx, rx) = tokio::sync::watch::channel(false);
    let mut progress = pm.subscribe_progress();
    let printer = tokio::spawn(async move {
        let mut last = None;
        while let Ok(p) = progress.recv().await {
            if last != Some(p.phase) {
                println!("  [{:?}]", p.phase);
                last = Some(p.phase);
            }
        }
    });
    let r = pm
        .test_package(
            "it",
            TestSpec {
                registry: Some(registry),
                package: package.into(),
                ..TestSpec::default()
            },
            rx,
        )
        .await;
    printer.abort();
    match r {
        PackageTestResult::Ok {
            package,
            version,
            tool_count,
            tool_names,
            server_info,
            ..
        } => {
            println!(
                "{registry} {package} {version}: Works: {tool_count} tools in {:.1} s ({:?} {:?}) {tool_names:?}",
                started.elapsed().as_secs_f64(),
                server_info.name,
                server_info.version,
            );
            assert!(tool_count > 0);
            (package, version)
        }
        other => panic!("{registry} {package}: {other:?}"),
    }
}

fn spec(registry: Registry, package: &str, version: &str) -> RunSpec {
    RunSpec::from_target(&Target::Package {
        registry,
        package: package.into(),
        version: version.into(),
        command: None,
        args: vec![],
        env_keys: vec![],
        cwd: None,
        transport: Default::default(),
        mcp_version: Default::default(),
    })
    .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn npm_and_pypi_packages_install_test_run_and_are_collected() {
    if std::env::var("MCPWARP_PACKAGES_TEST").as_deref() != Ok("1") {
        eprintln!("skipped: set MCPWARP_PACKAGES_TEST=1 (needs the network and `pnpm runtimes`)");
        return;
    }
    let runtimes = Runtimes::load(&stage());
    assert!(
        runtimes.complete(),
        "no runtimes in {}; run `pnpm runtimes`",
        stage().display()
    );
    let tmp = tempfile::tempdir().unwrap();
    let data = tmp.path().join("data");
    let pm = ProcessManager::new(
        Arc::new(ProcessLauncher::default()),
        Dirs {
            run: data.join("run"),
            servers: data.join("servers"),
            data: data.clone(),
            cache: tmp.path().join("cache"),
        },
        Arc::new(MemorySecrets::default()),
        LogBook::default(),
    )
    .with_runtimes(runtimes);
    let all = Instant::now();

    let (npm_pkg, npm_ver) = test_one(
        &pm,
        Registry::Npm,
        "@modelcontextprotocol/server-everything",
    )
    .await;
    let (py_pkg, py_ver) = test_one(&pm, Registry::Pypi, "mcp-server-fetch").await;

    // Added as servers: they start from the tested installs, no reinstall.
    let refs = [
        PackageRef {
            registry: Registry::Npm,
            package: npm_pkg.clone(),
            version: npm_ver.clone(),
        },
        PackageRef {
            registry: Registry::Pypi,
            package: py_pkg.clone(),
            version: py_ver.clone(),
        },
    ];
    for r in &refs {
        assert!(pm.installs().find(r).is_some(), "{r:?} installed");
        assert!(pm.installs().dir(r).starts_with(tmp.path()));
    }
    pm.ensure("everything", spec(Registry::Npm, &npm_pkg, &npm_ver))
        .await
        .unwrap();
    pm.ensure("fetch", spec(Registry::Pypi, &py_pkg, &py_ver))
        .await
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        let s = pm.states();
        let running = |n: &str| matches!(s.get(n), Some(ProcessState::Running { .. }));
        if running("everything") && running("fetch") {
            break;
        }
        assert!(Instant::now() < deadline, "not running: {s:?}");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    println!("both running as servers");

    // Removed: their installs go.
    pm.stop("everything").await;
    pm.stop("fetch").await;
    let mut removed = pm.gc_installs([]).await;
    removed.sort();
    let mut want: Vec<String> = refs.iter().map(PackageRef::key).collect();
    want.sort();
    assert_eq!(removed, want);
    for r in &refs {
        assert!(!pm.installs().dir(r).exists());
    }
    pm.shutdown().await;
    println!("total {:.1} s", all.elapsed().as_secs_f64());
}
