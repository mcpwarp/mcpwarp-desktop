//! Tracing: stderr in debug builds, a daily-rotated file in the app log dir
//! (7 kept) in release builds. `RUST_LOG` overrides the filter.

use std::path::Path;

use tracing_appender::non_blocking::WorkerGuard;
use tracing_subscriber::EnvFilter;

/// The updater plugin logs an error for every check made offline; `update.rs`
/// logs what matters.
const DEFAULT_FILTER: &str = "info,mcpwarp_lib=debug,mcpwarp_core=debug,tauri_plugin_updater=off";

/// Keeps the file writer flushing; dropped at exit.
pub struct LogGuard {
    _guard: Option<WorkerGuard>,
}

fn filter() -> EnvFilter {
    EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new(DEFAULT_FILTER))
}

pub fn init(log_dir: Option<&Path>) -> LogGuard {
    if cfg!(debug_assertions) {
        let _ = tracing_subscriber::fmt()
            .with_env_filter(filter())
            .with_writer(std::io::stderr)
            .try_init();
        return LogGuard { _guard: None };
    }
    let appender = log_dir.and_then(|dir| {
        tracing_appender::rolling::Builder::new()
            .rotation(tracing_appender::rolling::Rotation::DAILY)
            .filename_prefix("mcpwarp")
            .filename_suffix("log")
            .max_log_files(7)
            .build(dir)
            .map_err(|e| eprintln!("mcpwarp: file logging unavailable: {e}"))
            .ok()
    });
    match appender {
        Some(appender) => {
            let (writer, guard) = tracing_appender::non_blocking(appender);
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter())
                .with_ansi(false)
                .with_writer(writer)
                .try_init();
            LogGuard {
                _guard: Some(guard),
            }
        }
        None => {
            let _ = tracing_subscriber::fmt()
                .with_env_filter(filter())
                .with_writer(std::io::stderr)
                .try_init();
            LogGuard { _guard: None }
        }
    }
}
