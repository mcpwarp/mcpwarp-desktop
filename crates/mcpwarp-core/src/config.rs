//! Local server configuration, persisted as JSON with an atomic write.
//! Secrets never go here.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};

use mcpwarp_proto::{NameError, ServiceKind, validate_name};
use serde::{Deserialize, Serialize};
use url::Url;

use crate::settings::Endpoints;

/// What a public URL forwards to.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum Target {
    /// A local streamable-HTTP MCP server.
    Http { url: Url },
    /// A local stdio MCP server. Phase 3; not supported yet.
    Stdio {
        command: String,
        #[serde(default)]
        args: Vec<String>,
        #[serde(default)]
        env: BTreeMap<String, String>,
        #[serde(default)]
        cwd: Option<PathBuf>,
    },
}

impl Target {
    pub fn kind(&self) -> ServiceKind {
        match self {
            Self::Http { .. } => ServiceKind::Http,
            Self::Stdio { .. } => ServiceKind::Stdio,
        }
    }

    /// The local HTTP URL requests are forwarded to, if this target has one.
    pub fn http_url(&self) -> Option<&Url> {
        match self {
            Self::Http { url } => Some(url),
            Self::Stdio { .. } => None,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        match self {
            Self::Http { url } => {
                if url.scheme() != "http" {
                    return Err(ConfigError::UnsupportedScheme(url.scheme().to_owned()));
                }
                if url.host_str().is_none() {
                    return Err(ConfigError::MissingHost);
                }
                Ok(())
            }
            Self::Stdio { .. } => Err(ConfigError::StdioNotSupported),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerConfig {
    pub name: String,
    pub target: Target,
    #[serde(default = "yes")]
    pub enabled: bool,
}

fn yes() -> bool {
    true
}

impl ServerConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        validate_name(&self.name)?;
        self.target.validate()
    }
}

/// Everything in `config.json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AppConfig {
    #[serde(default)]
    pub servers: Vec<ServerConfig>,
    /// Endpoint overrides from the advanced settings; `None` = defaults/env.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoints: Option<Endpoints>,
    /// The kill switch: no tunnel connection until the user starts traffic.
    #[serde(default)]
    pub traffic_stopped: bool,
    /// Keep the computer from idle-sleeping while signed in and serving.
    #[serde(default)]
    pub keep_awake: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid name: {0}")]
    InvalidName(#[from] NameError),
    #[error("local commands are not supported yet")]
    StdioNotSupported,
    #[error("only http:// addresses are supported, not {0}://")]
    UnsupportedScheme(String),
    #[error("the address has no host")]
    MissingHost,
    #[error("config file is not valid JSON: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("config file I/O: {0}")]
    Io(#[from] std::io::Error),
}

impl AppConfig {
    /// Loads `path`; a missing file is an empty config.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read(path) {
            Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    /// Writes `path` atomically: a temp file in the same directory, fsync,
    /// then rename over the target. Creates the directory if needed.
    pub fn save(&self, path: &Path) -> Result<(), ConfigError> {
        let dir = path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or(Path::new("."));
        std::fs::create_dir_all(dir)?;
        // Dropped on error, which removes the temp file.
        let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
        tmp.write_all(&serde_json::to_vec_pretty(self)?)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn http(name: &str, url: &str) -> ServerConfig {
        ServerConfig {
            name: name.into(),
            target: Target::Http {
                url: url.parse().unwrap(),
            },
            enabled: true,
        }
    }

    #[test]
    fn validate() {
        assert!(http("echo", "http://127.0.0.1:3000/mcp").validate().is_ok());
        assert!(matches!(
            http("Echo", "http://127.0.0.1:3000/mcp").validate(),
            Err(ConfigError::InvalidName(_))
        ));
        assert!(matches!(
            http("echo", "https://127.0.0.1/mcp").validate(),
            Err(ConfigError::UnsupportedScheme(_))
        ));
        let stdio = ServerConfig {
            name: "fs".into(),
            target: Target::Stdio {
                command: "npx".into(),
                args: vec![],
                env: BTreeMap::new(),
                cwd: None,
            },
            enabled: true,
        };
        assert!(matches!(
            stdio.validate(),
            Err(ConfigError::StdioNotSupported)
        ));
        assert_eq!(stdio.target.kind(), ServiceKind::Stdio);
    }

    #[test]
    fn load_save_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        assert_eq!(AppConfig::load(&path).unwrap(), AppConfig::default());
        let mut cfg = AppConfig {
            servers: vec![http("echo", "http://127.0.0.1:3000/mcp")],
            ..AppConfig::default()
        };
        cfg.save(&path).unwrap();
        assert_eq!(AppConfig::load(&path).unwrap(), cfg);
        cfg.servers[0].enabled = false;
        cfg.endpoints = Some(Endpoints::dev());
        cfg.traffic_stopped = true;
        cfg.keep_awake = true;
        cfg.save(&path).unwrap();
        assert_eq!(AppConfig::load(&path).unwrap(), cfg);
        let leftovers: Vec<_> = std::fs::read_dir(path.parent().unwrap())
            .unwrap()
            .map(|e| e.unwrap().file_name())
            .collect();
        assert_eq!(leftovers, vec![std::ffi::OsString::from("config.json")]);
    }

    #[test]
    fn json_shape() {
        let v = serde_json::to_value(http("echo", "http://127.0.0.1:3000/mcp")).unwrap();
        assert_eq!(
            v,
            serde_json::json!({"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"},"enabled":true})
        );
        let parsed: ServerConfig = serde_json::from_value(serde_json::json!(
            {"name":"fs","target":{"type":"stdio","command":"npx"}}
        ))
        .unwrap();
        assert!(parsed.enabled);
    }

    #[test]
    fn switches_default_off_in_older_configs() {
        let old: AppConfig = serde_json::from_value(serde_json::json!({
            "servers": [{"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"}}]
        }))
        .unwrap();
        assert!(!old.traffic_stopped);
        assert!(!old.keep_awake);
        assert_eq!(old.servers.len(), 1);
        let v = serde_json::to_value(AppConfig {
            traffic_stopped: true,
            ..AppConfig::default()
        })
        .unwrap();
        assert_eq!(
            v,
            serde_json::json!({"servers": [], "traffic_stopped": true, "keep_awake": false})
        );
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(AppConfig::load(&path), Err(ConfigError::Parse(_))));
    }
}
