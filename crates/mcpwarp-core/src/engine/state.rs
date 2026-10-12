use mcpwarp_proto::ServiceErrorCode;
use serde::Serialize;
use std::time::Duration;
use ws_mixer::{DisconnectReason, ErrorCode, TokenError};

use crate::config::{ServerConfig, Target, serialize_target_for_ui};
use crate::processes::ProcessState;

/// Tunnel connection state, as the UI shows it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum TunnelState {
    /// Not started.
    Idle,
    Dialing,
    Connected,
    /// Waiting to redial.
    Backoff {
        retry_in_ms: Option<u64>,
        hint: Option<TunnelHint>,
    },
    /// Stopped for good (until started again).
    Closed {
        fatal: bool,
        hint: Option<TunnelHint>,
    },
    /// The tunnel rejected the credentials: show the sign-in screen.
    SignedOut,
    /// The user stopped all traffic; nothing dials until they start it.
    Stopped,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TunnelHint {
    /// Too many agents on this account.
    ConnectionLimit {
        message: String,
    },
    /// This app is too old for the tunnel.
    UnsupportedVersion {
        message: String,
    },
    Error {
        message: String,
    },
}

/// Per-server state.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum ServerState {
    /// Enabled; waiting for the tunnel to confirm registration.
    Pending,
    Active {
        id: String,
        url: String,
    },
    Rejected {
        code: ServiceErrorCode,
        message: String,
    },
    /// Disabled on the dashboard; config kept.
    DisabledRemote {
        reason: String,
    },
    /// Paused in this app.
    DisabledLocal,
    Failed {
        message: String,
    },
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ServerView {
    pub name: String,
    #[serde(serialize_with = "serialize_target_for_ui")]
    pub target: Target,
    pub enabled: bool,
    /// Tunnel registration.
    pub state: ServerState,
    /// The child process, for process-backed servers; `None` for HTTP ones.
    pub process: Option<ProcessState>,
}

impl ServerView {
    pub fn config(&self) -> ServerConfig {
        ServerConfig {
            name: self.name.clone(),
            target: self.target.clone(),
            enabled: self.enabled,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct EngineSnapshot {
    pub tunnel: TunnelState,
    pub servers: Vec<ServerView>,
}

/// Maps a `Disconnected` to what the UI should show.
pub fn classify_disconnect(r: &DisconnectReason) -> TunnelState {
    if r.fatal && is_auth_failure(r) {
        return TunnelState::SignedOut;
    }
    let retry_in_ms = r.retry_in.map(|d: Duration| d.as_millis() as u64);
    if let Some(reason) = r
        .close_reason
        .as_deref()
        .filter(|c| c.starts_with("CONNECTION_LIMIT:"))
    {
        let hint = Some(TunnelHint::ConnectionLimit {
            message: reason
                .trim_start_matches("CONNECTION_LIMIT:")
                .trim()
                .to_owned(),
        });
        return if r.fatal {
            TunnelState::Closed { fatal: true, hint }
        } else {
            TunnelState::Backoff { retry_in_ms, hint }
        };
    }
    if r.fatal {
        let hint = if r.ws_code == Some(4010) || r.error_code == Some(ErrorCode::UNSUPPORTED) {
            TunnelHint::UnsupportedVersion {
                message: r.message.clone(),
            }
        } else {
            TunnelHint::Error {
                message: r.message.clone(),
            }
        };
        return TunnelState::Closed {
            fatal: true,
            hint: Some(hint),
        };
    }
    match r.retry_in {
        Some(_) => TunnelState::Backoff {
            retry_in_ms,
            hint: None,
        },
        None => TunnelState::Closed {
            fatal: false,
            hint: None,
        },
    }
}

fn is_auth_failure(r: &DisconnectReason) -> bool {
    matches!(r.http_status, Some(401 | 403))
        || r.ws_code == Some(4011)
        || r.error_code == Some(ErrorCode::UNAUTHORIZED)
        || r.cause.as_ref().is_some_and(|c| {
            let c: &(dyn std::error::Error + 'static) = &**c;
            matches!(c.downcast_ref::<TokenError>(), Some(TokenError::Fatal(_)))
        })
}
