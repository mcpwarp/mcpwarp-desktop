//! Rust → UI events. Payload shapes are mirrored in `src/lib/api.ts`.

use mcpwarp_core::auth::{AuthError, AuthStatus};
use mcpwarp_core::engine::{EngineSnapshot, TunnelState};
use serde::Serialize;

pub const AUTH_CHANGED: &str = "auth:changed";
pub const TUNNEL_STATE: &str = "tunnel:state";
pub const SERVERS_CHANGED: &str = "servers:changed";
pub const SERVER_LOG: &str = "server:log";
/// `{enabled, held}`, whenever the keep-awake setting or assertion changes.
pub const KEEP_AWAKE_CHANGED: &str = "keep_awake:changed";
/// `{enabled, available, install}`, when the update check is turned on or
/// off, a check changes what it shows, or an install moves on.
pub const UPDATE_CHANGED: &str = "update:changed";
/// No payload: the tray's Settings… asks the window to open its Settings.
pub const SETTINGS_OPEN: &str = "settings:open";
/// A plain-text message for a dismissible banner.
pub const NOTICE: &str = "notice";
/// `{test_id, name, phase, line?}` while a package installs or is tested.
pub const PACKAGE_PROGRESS: &str = "package:progress";

/// `auth:changed`. `flow` is set only when a device flow ends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct AuthChanged {
    pub status: AuthStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flow: Option<FlowOutcome>,
}

/// How a device flow ended.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum FlowOutcome {
    SignedIn,
    Expired,
    Denied,
    Cancelled,
    Network { message: String },
    Error { message: String },
}

impl FlowOutcome {
    pub fn from_error(e: &AuthError) -> Self {
        match e {
            AuthError::Expired | AuthError::InvalidGrant => Self::Expired,
            AuthError::AccessDenied => Self::Denied,
            AuthError::Discovery(_) | AuthError::Http(_) => Self::Network {
                message: crate::errors::auth(e),
            },
            _ => Self::Error {
                message: crate::errors::auth(e),
            },
        }
    }
}

/// An event derived from an engine snapshot change.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SnapshotEvent {
    /// `tunnel:state`
    Tunnel(TunnelState),
    /// `servers:changed`, carrying the whole snapshot.
    Servers(EngineSnapshot),
}

impl SnapshotEvent {
    pub fn name(&self) -> &'static str {
        match self {
            Self::Tunnel(_) => TUNNEL_STATE,
            Self::Servers(_) => SERVERS_CHANGED,
        }
    }
}

/// What to emit when the engine snapshot goes from `prev` to `next`. The
/// first snapshot (`prev == None`) emits both events so a fresh listener can
/// rebuild everything.
pub fn snapshot_events(prev: Option<&EngineSnapshot>, next: &EngineSnapshot) -> Vec<SnapshotEvent> {
    let mut out = Vec::new();
    if prev.is_none_or(|p| p.tunnel != next.tunnel) {
        out.push(SnapshotEvent::Tunnel(next.tunnel.clone()));
    }
    if prev.is_none_or(|p| p.servers != next.servers) {
        out.push(SnapshotEvent::Servers(next.clone()));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use mcpwarp_core::config::Target;
    use mcpwarp_core::engine::{ServerState, ServerView, TunnelHint};
    use mcpwarp_core::logs::LogSource;
    use mcpwarp_core::processes::{Exit, ProcessState};
    use serde_json::json;
    use stdio_bridge::McpVersion;

    fn snap(tunnel: TunnelState, states: &[(&str, ServerState)]) -> EngineSnapshot {
        EngineSnapshot {
            tunnel,
            servers: states
                .iter()
                .map(|(name, state)| ServerView {
                    name: (*name).into(),
                    target: Target::Http {
                        url: "http://127.0.0.1:3000/mcp".parse().unwrap(),
                    },
                    enabled: !matches!(state, ServerState::DisabledLocal),
                    state: state.clone(),
                    process: None,
                    mcp_version: None,
                })
                .collect(),
        }
    }

    #[test]
    fn first_snapshot_emits_everything() {
        let s = snap(TunnelState::Idle, &[]);
        let evs = snapshot_events(None, &s);
        assert_eq!(
            evs.iter().map(SnapshotEvent::name).collect::<Vec<_>>(),
            [TUNNEL_STATE, SERVERS_CHANGED]
        );
    }

    #[test]
    fn only_changed_parts_are_emitted() {
        let a = snap(TunnelState::Dialing, &[("echo", ServerState::Pending)]);
        let b = snap(TunnelState::Connected, &[("echo", ServerState::Pending)]);
        assert_eq!(
            snapshot_events(Some(&a), &b),
            [SnapshotEvent::Tunnel(TunnelState::Connected)]
        );
        let c = snap(
            TunnelState::Connected,
            &[(
                "echo",
                ServerState::Active {
                    id: "s1".into(),
                    url: "https://echo-alice.tunnel.mcpwarp.io/mcp".into(),
                },
            )],
        );
        assert_eq!(
            snapshot_events(Some(&b), &c),
            [SnapshotEvent::Servers(c.clone())]
        );
        assert!(snapshot_events(Some(&c), &c).is_empty());
    }

    #[test]
    fn payload_shapes_match_the_ts_mirror() {
        let s = snap(
            TunnelState::Backoff {
                retry_in_ms: Some(1200),
                hint: Some(TunnelHint::ConnectionLimit {
                    message: "3 of 3".into(),
                }),
            },
            &[
                ("off", ServerState::DisabledLocal),
                (
                    "bad",
                    ServerState::Rejected {
                        code: "QUOTA_EXCEEDED".into(),
                        message: "limit".into(),
                    },
                ),
            ],
        );
        assert_eq!(
            serde_json::to_value(&s).unwrap(),
            json!({
                "tunnel": {"state": "backoff", "retry_in_ms": 1200,
                           "hint": {"kind": "connection_limit", "message": "3 of 3"}},
                "servers": [
                    {"name": "off", "target": {"type": "http", "url": "http://127.0.0.1:3000/mcp"},
                     "enabled": false, "state": {"state": "disabled_local"}, "process": null,
                     "mcp_version": null},
                    {"name": "bad", "target": {"type": "http", "url": "http://127.0.0.1:3000/mcp"},
                     "enabled": true,
                     "state": {"state": "rejected", "code": "QUOTA_EXCEEDED", "message": "limit"},
                     "process": null, "mcp_version": null},
                ]
            })
        );
        let cmd = ServerView {
            name: "cmd".into(),
            target: Target::Stdio {
                command: "npx".into(),
                args: vec!["-y".into()],
                env_keys: vec!["TOKEN".into()],
                cwd: None,
                transport: Default::default(),
                mcp_version: Default::default(),
            },
            enabled: true,
            state: ServerState::Pending,
            process: Some(ProcessState::Crashed {
                last_exit: Some(Exit {
                    code: Some(1),
                    signal: None,
                    uptime_ms: 200,
                }),
                message: "m".into(),
                gave_up: true,
                retry_in_ms: None,
            }),
            mcp_version: None,
        };
        assert_eq!(
            serde_json::to_value(&cmd).unwrap(),
            json!({"name": "cmd",
                   "target": {"type": "stdio", "command": "npx", "args": ["-y"], "env_keys": ["TOKEN"]},
                   "enabled": true, "state": {"state": "pending"},
                   "process": {"state": "crashed", "message": "m", "gave_up": true, "retry_in_ms": null,
                               "last_exit": {"code": 1, "signal": null, "uptime_ms": 200}},
                   "mcp_version": null})
        );
        for (version, wire) in [
            (McpVersion::V1, "v1"),
            (McpVersion::V2, "v2"),
            (McpVersion::NotV1, "not_v1"),
        ] {
            let running = ServerView {
                process: Some(ProcessState::Running {
                    pid: 7,
                    since_ms: 1,
                }),
                mcp_version: Some(version),
                ..cmd.clone()
            };
            assert_eq!(serde_json::to_value(&running).unwrap()["mcp_version"], wire);
        }
        let pkg = ServerView {
            target: Target::Package {
                registry: mcpwarp_core::config::Registry::Pypi,
                package: "mcp-server-fetch".into(),
                version: "2025.4.7".into(),
                command: None,
                args: vec![],
                env_keys: vec![],
                cwd: None,
                transport: Default::default(),
                mcp_version: Default::default(),
            },
            process: Some(ProcessState::Installing {
                phase: mcpwarp_core::processes::ProgressPhase::Downloading,
            }),
            ..cmd.clone()
        };
        assert_eq!(
            serde_json::to_value(&pkg).unwrap(),
            json!({"name": "cmd",
                   "target": {"type": "package", "registry": "pypi", "package": "mcp-server-fetch",
                              "version": "2025.4.7"},
                   "enabled": true, "state": {"state": "pending"},
                   "process": {"state": "installing", "phase": "downloading"},
                   "mcp_version": null})
        );
        let mut web = pkg.clone();
        if let Some(t) = web.target.transport_mut() {
            *t = mcpwarp_core::config::Transport::Http {
                port: Some(3000),
                path: None,
            };
        }
        assert_eq!(
            serde_json::to_value(&web).unwrap()["target"]["transport"],
            json!({"mode": "http", "port": 3000})
        );
        let mut pinned = pkg.clone();
        if let Some(v) = pinned.target.mcp_version_mut() {
            *v = mcpwarp_core::config::McpVersionSetting::V1;
        }
        assert_eq!(
            serde_json::to_value(&pinned).unwrap()["target"]["mcp_version"],
            "v1"
        );
        assert_eq!(
            serde_json::to_value(mcpwarp_core::processes::PackageProgress {
                test_id: Some("t1".into()),
                name: None,
                phase: mcpwarp_core::processes::ProgressPhase::Hello,
                line: None,
            })
            .unwrap(),
            json!({"test_id": "t1", "name": null, "phase": "hello"})
        );
        let unknown = ServerView {
            target: Target::Unknown(json!({"type": "docker", "image": "x"})),
            process: None,
            ..cmd
        };
        assert_eq!(
            serde_json::to_value(&unknown).unwrap()["target"],
            json!({"type": "unknown"})
        );
        let line = mcpwarp_core::logs::LogBook::default();
        line.push_from("cmd", LogSource::Stderr, "boom");
        assert_eq!(
            serde_json::to_value(&line.lines("cmd")[0]).unwrap()["source"],
            "stderr"
        );
        assert_eq!(
            serde_json::to_value(TunnelState::Stopped).unwrap(),
            json!({"state": "stopped"})
        );
        let changed = AuthChanged {
            status: AuthStatus::SignedOut,
            flow: Some(FlowOutcome::Network {
                message: "offline".into(),
            }),
        };
        assert_eq!(
            serde_json::to_value(&changed).unwrap(),
            json!({"status": {"state": "signed_out"},
                   "flow": {"result": "network", "message": "offline"}})
        );
        assert_eq!(
            serde_json::to_value(AuthChanged {
                status: AuthStatus::SignedOut,
                flow: None
            })
            .unwrap(),
            json!({"status": {"state": "signed_out"}})
        );
    }

    #[test]
    fn flow_errors_map_to_outcomes() {
        assert_eq!(
            FlowOutcome::from_error(&AuthError::Expired),
            FlowOutcome::Expired
        );
        assert_eq!(
            FlowOutcome::from_error(&AuthError::AccessDenied),
            FlowOutcome::Denied
        );
        assert!(matches!(
            FlowOutcome::from_error(&AuthError::Discovery("x".into())),
            FlowOutcome::Network { .. }
        ));
        assert!(matches!(
            FlowOutcome::from_error(&AuthError::Protocol("x".into())),
            FlowOutcome::Error { .. }
        ));
    }
}
