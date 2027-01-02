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

/// How long a 2026 message waits for the child's answer by default. Long,
/// because a cold-starting modern child that has not answered by then is
/// served as MCP v1 until it answers.
const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(15);

/// Limits and timings of one bridge. The defaults are the documented ones.
#[derive(Clone, Debug)]
pub struct BridgeConfig {
    /// POST body cap (413 beyond).
    pub max_body: usize,
    /// Longest stdout line read from the child; longer ones are dropped.
    pub max_line: usize,
    /// Requests forwarded and not yet answered, listens apart (503 beyond).
    pub max_in_flight: usize,
    /// Open `subscriptions/listen` streams (503 beyond).
    pub max_listens: usize,
    /// Bytes queued for one POST stream before it is closed.
    pub post_budget: usize,
    /// Bytes queued for one GET or listen stream before it is closed.
    pub get_budget: usize,
    /// A session with no request and no GET stream for this long is gone.
    pub session_idle: Duration,
    pub max_sessions: usize,
    /// `: ping` comment interval on idle SSE streams.
    pub ping_interval: Duration,
    /// Lines queued for the child's stdin; POST handlers wait beyond.
    pub stdin_queue: usize,
    /// On [`VersionChoice::Automatic`]: longest wait for the child to show its
    /// version, from the first 2026 message that waits, however many
    /// questions the bridge asks. With `head_hold` it must stay below the
    /// relay's 30 s for a response head.
    pub probe_timeout: Duration,
    /// SSE answer to a stateless request: longest wait for the first message
    /// before committing 200.
    pub head_hold: Duration,
    /// SSE answer to `initialize`: longest wait for the child's reply before
    /// committing 200 with a provisional session. Tuned with the package
    /// test's `HELLO_TIMEOUT` (25 s = its 5 s discover budget + the default 20 s).
    pub init_hold: Duration,
    /// Who decides which MCP version the child is served as.
    pub mcp_version: VersionChoice,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            max_body: 16 * 1024 * 1024,
            max_line: 16 * 1024 * 1024,
            max_in_flight: 256,
            max_listens: 64,
            post_budget: 8 * 1024 * 1024,
            get_budget: 1024 * 1024,
            session_idle: Duration::from_secs(30 * 60),
            max_sessions: 32,
            ping_interval: Duration::from_secs(15),
            stdin_queue: 64,
            probe_timeout: DEFAULT_PROBE_TIMEOUT,
            head_hold: Duration::from_secs(2),
            init_hold: Duration::from_secs(20),
            mcp_version: VersionChoice::Automatic,
        }
    }
}

/// Who decides which MCP version a child process is served as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VersionChoice {
    /// The child's answer to the first `initialize`: MCP v1 if it accepts one
    /// of a 2025 version, also when it speaks both. The bridge sends one
    /// itself if a 2026 client comes first.
    Automatic,
    /// MCP v1 from the start: the bridge asks the child nothing.
    V1,
    /// MCP v2 (protocol 2026-07-28) from the start: the bridge asks the child
    /// nothing.
    V2,
}

/// What a bridge and its child report, for logs, supervision and the UI.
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
    /// The MCP version the child is served as now: once a client has connected
    /// and the child's answer, or its deadline, decided it, and again only if
    /// that changes; at the start when [`BridgeConfig::mcp_version`] decides
    /// it.
    McpVersion(McpVersion),
}

/// The MCP version one child process is served as.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpVersion {
    /// 2025-11-25 and earlier.
    V1,
    /// 2026-07-28 and later.
    V2,
    /// Set to [`VersionChoice::V1`], and the child rejected the 2025
    /// `initialize` naming only 2026 versions: it does not speak MCP v1.
    NotV1,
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
