//! One stdio MCP server process exposed as a Streamable HTTP endpoint on
//! loopback (docs/PHASE3.md §1). No Tauri and no mcpwarp-core dependency.
//!
//! | Layer | Type |
//! |---|---|
//! | Pipe | [`Bridge`]: JSON-RPC framing, id mapping, sessions, HTTP semantics over any byte pair |
//! | Process | [`ChildProcess`]: spawn in a process group / job object, graceful stop, exit status |
//! | Listener | [`Endpoint`]: `127.0.0.1:<port>/<token>/mcp`, outlives child restarts |
//! | Glue | [`StdioServer`]: one child run attached to an endpoint, reported as [`BridgeEvent`]s; or one that serves HTTP itself ([`StdioServer::start_web`]) |

mod body;
mod endpoint;
mod pipe;
mod process;
mod server;
mod stderr;
#[cfg(any(test, feature = "test-util"))]
pub mod testing;

use std::sync::Arc;
use std::time::Duration;

pub use body::Body;
pub use endpoint::Endpoint;
pub use pipe::Bridge;
pub use process::{ChildPipes, ChildProcess, Exit, FORK_LOCK, LaunchSpec, StopTimings};
pub use server::StdioServer;
pub use stderr::strip_ansi;

/// Limits and timings of one bridge. The defaults are the documented ones.
#[derive(Clone, Debug)]
pub struct BridgeConfig {
    /// POST body cap (413 beyond).
    pub max_body: usize,
    /// Longest stdout line read from the child; longer ones are dropped.
    pub max_line: usize,
    /// Requests forwarded and not yet answered (503 beyond).
    pub max_in_flight: usize,
    /// Bytes queued for one POST stream before it is closed.
    pub post_budget: usize,
    /// Bytes queued for one GET stream before it is closed.
    pub get_budget: usize,
    /// A session with no request and no GET stream for this long is gone.
    pub session_idle: Duration,
    pub max_sessions: usize,
    /// `: ping` comment interval on idle SSE streams.
    pub ping_interval: Duration,
    /// Lines queued for the child's stdin; POST handlers wait beyond.
    pub stdin_queue: usize,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            max_body: 16 * 1024 * 1024,
            max_line: 16 * 1024 * 1024,
            max_in_flight: 256,
            post_budget: 8 * 1024 * 1024,
            get_budget: 1024 * 1024,
            session_idle: Duration::from_secs(30 * 60),
            max_sessions: 32,
            ping_interval: Duration::from_secs(15),
            stdin_queue: 64,
        }
    }
}

/// What a bridge and its child report, for logs and supervision.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum BridgeEvent {
    Spawned {
        pid: u32,
    },
    Exited(Exit),
    /// One stderr line (lossy UTF-8, capped, rate limited).
    Stderr(String),
    /// A stdout line that is not JSON-RPC (a banner, a stray print).
    StdoutNoise(String),
    /// A `notifications/message` (MCP logging) from the server.
    ServerLog(String),
    /// Something the bridge itself wants in the log.
    Note(String),
}

/// Receives [`BridgeEvent`]s. Called from I/O tasks: must not block.
pub type EventSink = Arc<dyn Fn(BridgeEvent) + Send + Sync>;

/// An [`EventSink`] that drops everything.
pub fn no_events() -> EventSink {
    Arc::new(|_| {})
}

/// 128 random bits as lowercase hex.
pub(crate) fn random_hex() -> String {
    let mut b = [0u8; 16];
    getrandom::fill(&mut b).expect("the OS random source is unavailable");
    b.iter().map(|x| format!("{x:02x}")).collect()
}
