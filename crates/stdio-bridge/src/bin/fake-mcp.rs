//! `fake-mcp`: the test MCP server (`stdio_bridge::testing`) as a real
//! stdio process, for the process-layer tests.
//!
//! Flags: `--tools N`, `--crash-after N`, `--exit-on-start CODE`,
//! `--stdout-noise`, `--stderr-flood`, `--slow MS`, `--notify-every MS`,
//! `--ignore-eof`, `--ignore-sigterm`, `--grandchild`, `--echo-client-info`,
//! `--close-stdout` (closes stdout at once and keeps running).
//! `--sleep-forever` is the grandchild itself. Nothing here outlives
//! [`MAX_LIFE`], so a test that fails to reap leaks nothing for long.

#[path = "../testing.rs"]
#[allow(dead_code)]
mod testing;

use std::time::Duration;

use testing::{FakeConfig, FakeEnd, FakeServer};

const MAX_LIFE: Duration = Duration::from_secs(60);

fn linger_then_exit() -> ! {
    std::thread::sleep(MAX_LIFE);
    std::process::exit(0);
}

fn main() {
    let mut cfg = FakeConfig::default();
    let mut exit_on_start = None;
    let mut stderr_flood = false;
    let mut ignore_eof = false;
    let mut ignore_sigterm = false;
    let mut grandchild = false;
    let mut close_stdout = false;
    let mut args = std::env::args().skip(1);
    let num = |v: Option<String>| -> u64 { v.and_then(|s| s.parse().ok()).unwrap_or(0) };
    while let Some(a) = args.next() {
        match a.as_str() {
            "--tools" => cfg.tools = num(args.next()) as usize,
            "--crash-after" => cfg.crash_after = Some(num(args.next()) as usize),
            "--exit-on-start" => exit_on_start = Some(num(args.next()) as i32),
            "--stdout-noise" => cfg.stdout_noise = true,
            "--stderr-flood" => stderr_flood = true,
            "--slow" => cfg.slow_ms = num(args.next()),
            "--notify-every" => cfg.notify_every = Some(Duration::from_millis(num(args.next()))),
            "--ignore-eof" => ignore_eof = true,
            "--ignore-sigterm" => ignore_sigterm = true,
            "--grandchild" => grandchild = true,
            "--echo-client-info" => cfg.echo_client_info = true,
            "--close-stdout" => close_stdout = true,
            "--sleep-forever" => linger_then_exit(),
            other => {
                eprintln!("fake-mcp: unknown flag {other}");
                std::process::exit(2);
            }
        }
    }
    eprintln!("fake-mcp starting");
    if let Some(code) = exit_on_start {
        eprintln!("fake-mcp: exiting with {code} as asked");
        std::process::exit(code);
    }
    #[cfg(unix)]
    if ignore_sigterm {
        // SAFETY: setting a signal disposition before any threads start.
        unsafe {
            libc::signal(libc::SIGTERM, libc::SIG_IGN);
        }
    }
    #[cfg(not(unix))]
    let _ = ignore_sigterm;
    if close_stdout {
        #[cfg(unix)]
        // SAFETY: nothing else uses fd 1 in this process.
        unsafe {
            libc::close(1);
        }
        eprintln!("fake-mcp: stdout closed, staying up");
        linger_then_exit();
    }
    if grandchild {
        let me = std::env::current_exe().expect("own path");
        // Left running on purpose: the tests check the group kill reaps it.
        #[allow(clippy::zombie_processes)]
        let child = std::process::Command::new(me)
            .arg("--sleep-forever")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .spawn()
            .expect("spawn the grandchild");
        eprintln!("grandchild {}", child.id());
    }
    if stderr_flood {
        std::thread::spawn(|| {
            for i in 0..2000 {
                eprintln!("flood line {i}");
            }
        });
    }
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime");
    let end = rt.block_on(FakeServer::run(
        tokio::io::stdin(),
        tokio::io::stdout(),
        cfg,
    ));
    match end {
        FakeEnd::Exit(code) => std::process::exit(code),
        FakeEnd::Eof if ignore_eof => {
            eprintln!("fake-mcp: stdin closed, staying up");
            linger_then_exit();
        }
        FakeEnd::Eof => {
            eprintln!("fake-mcp: stdin closed, bye");
        }
    }
}
