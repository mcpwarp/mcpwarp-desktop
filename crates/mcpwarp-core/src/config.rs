//! Local server configuration, persisted as JSON with an atomic write.
//! Secrets never go here: env var values live in the keychain
//! (`processes::SecretStore`), only their names are kept.

use std::io::Write;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::Value;
use url::Url;
use ws_mixer_mcpwarp::{SERVICE_NAME_MAX, ServiceKind, is_valid_service_name};

use crate::settings::Endpoints;

/// What `config.json` is written as. A file without `version` is 1.
pub const CONFIG_VERSION: u32 = 2;

/// Why a server name is refused, for the person who typed it.
#[derive(Copy, Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum NameError {
    #[error("name is empty")]
    Empty,
    #[error("name is longer than {SERVICE_NAME_MAX} characters")]
    TooLong,
    #[error("name may only contain lowercase letters, digits and hyphens")]
    InvalidChar,
    #[error("name must start and end with a letter or digit")]
    EdgeHyphen,
}

/// The mcpwarp name rule is `ws_mixer_mcpwarp::is_valid_service_name`;
/// this only says which part of it a refused name breaks.
pub fn validate_name(name: &str) -> Result<(), NameError> {
    if is_valid_service_name(name) {
        return Ok(());
    }
    Err(if name.is_empty() {
        NameError::Empty
    } else if name.len() > SERVICE_NAME_MAX {
        NameError::TooLong
    } else if name
        .bytes()
        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
    {
        NameError::EdgeHyphen
    } else {
        NameError::InvalidChar
    })
}

/// What a public URL forwards to.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Target {
    /// A local streamable-HTTP MCP server.
    Http { url: Url },
    /// A program on this computer: runs `command` as typed, with `~` and, on
    /// Windows, `%NAME%` filled in at every start; a bare name runs a
    /// bundled tool or is looked up on the child's `PATH`.
    Stdio {
        command: String,
        args: Vec<String>,
        /// Names of the env vars set for it; values live in the keychain.
        env_keys: Vec<String>,
        cwd: Option<PathBuf>,
        transport: Transport,
        mcp_version: McpVersionSetting,
    },
    /// A server installed from npm or PyPI and run here. Stores intent
    /// only: the install dir and runtime paths are resolved at every start.
    Package {
        registry: Registry,
        package: String,
        /// The exact version, resolved when the server was added; it never
        /// floats.
        version: String,
        /// Which of the package's programs to run, when it has several.
        command: Option<String>,
        args: Vec<String>,
        env_keys: Vec<String>,
        cwd: Option<PathBuf>,
        transport: Transport,
        mcp_version: McpVersionSetting,
    },
    /// A target type, or an `mcp_version` on a stdio or package target, this
    /// version doesn't know (written by a newer app). Kept as is and written
    /// back unchanged; the server doesn't run.
    Unknown(Value),
}

/// How a process-backed server talks MCP (docs/PHASE3.md §10).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "mode", rename_all = "lowercase")]
pub enum Transport {
    /// Over stdin/stdout, behind the stdio bridge.
    #[default]
    Stdio,
    /// The program serves Streamable HTTP itself on a loopback port.
    Http {
        /// Fixed by the user (the program is told it in `PORT`); `None`:
        /// mcpwarp picks a free port at every start.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        port: Option<u16>,
        /// The MCP endpoint's path; `None`: found at start (`/mcp`, `/`).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
    },
}

impl Transport {
    pub fn is_stdio(&self) -> bool {
        matches!(self, Self::Stdio)
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        match self {
            Self::Stdio => Ok(()),
            Self::Http { port, path } => {
                if *port == Some(0) {
                    return Err(ConfigError::InvalidPort);
                }
                if let Some(p) = path
                    && !valid_http_path(p)
                {
                    return Err(ConfigError::InvalidPath(p.clone()));
                }
                Ok(())
            }
        }
    }
}

/// Who decides which MCP version a process-backed server that talks over
/// stdio is served as (docs/PHASE3.md §0); a web server child ignores it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum McpVersionSetting {
    /// MCP v1 if the server supports it, else v2.
    #[default]
    Auto,
    V1,
    V2,
}

impl McpVersionSetting {
    pub fn is_auto(&self) -> bool {
        matches!(self, Self::Auto)
    }
}

/// `/` then printable ASCII with no spaces or fragment, as a request path.
pub fn valid_http_path(p: &str) -> bool {
    p.starts_with('/') && p.len() <= 512 && p.bytes().all(|b| b.is_ascii_graphic() && b != b'#')
}

/// Where a package comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Registry {
    Npm,
    Pypi,
}

impl Registry {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Npm => "npm",
            Self::Pypi => "pypi",
        }
    }
}

impl std::fmt::Display for Registry {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The known target shapes, as serde sees them.
#[derive(Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
enum Known {
    Http {
        url: Url,
    },
    Stdio {
        command: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Transport::is_stdio")]
        transport: Transport,
        #[serde(default, skip_serializing_if = "McpVersionSetting::is_auto")]
        mcp_version: McpVersionSetting,
    },
    Package {
        registry: Registry,
        package: String,
        version: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        command: Option<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        args: Vec<String>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        env_keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cwd: Option<PathBuf>,
        #[serde(default, skip_serializing_if = "Transport::is_stdio")]
        transport: Transport,
        #[serde(default, skip_serializing_if = "McpVersionSetting::is_auto")]
        mcp_version: McpVersionSetting,
    },
}

const KNOWN_TYPES: [&str; 3] = ["http", "stdio", "package"];

impl Serialize for Target {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self.clone() {
            Self::Http { url } => Known::Http { url }.serialize(s),
            Self::Stdio {
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Known::Stdio {
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            }
            .serialize(s),
            Self::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Known::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            }
            .serialize(s),
            Self::Unknown(v) => v.serialize(s),
        }
    }
}

impl<'de> Deserialize<'de> for Target {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        use serde::de::Error;
        let v = Value::deserialize(d)?;
        if !v.is_object() {
            return Err(D::Error::custom("target must be an object"));
        }
        let known = v
            .get("type")
            .and_then(Value::as_str)
            .is_some_and(|t| KNOWN_TYPES.contains(&t));
        let has_version = matches!(
            v.get("type").and_then(Value::as_str),
            Some("stdio" | "package")
        );
        let known_version = !has_version
            || v.get("mcp_version")
                .is_none_or(|m| McpVersionSetting::deserialize(m).is_ok());
        if !known || !known_version {
            return Ok(Self::Unknown(v));
        }
        Ok(match Known::deserialize(v).map_err(D::Error::custom)? {
            Known::Http { url } => Self::Http { url },
            Known::Stdio {
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Self::Stdio {
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            },
            Known::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            } => Self::Package {
                registry,
                package,
                version,
                command,
                args,
                env_keys,
                cwd,
                transport,
                mcp_version,
            },
        })
    }
}

/// `Target` as the UI sees it: an unknown target is just `{"type":"unknown"}`.
pub fn serialize_target_for_ui<S: Serializer>(t: &Target, s: S) -> Result<S::Ok, S::Error> {
    match t {
        Target::Unknown(_) => serde_json::json!({"type": "unknown"}).serialize(s),
        t => t.serialize(s),
    }
}

/// `^[A-Za-z_][A-Za-z0-9_]*$`, the portable env var name.
pub fn valid_env_name(name: &str) -> bool {
    let mut c = name.chars();
    c.next()
        .is_some_and(|f| f.is_ascii_alphabetic() || f == '_')
        && c.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// An npm name (`pkg`, `@scope/pkg`) or a PyPI project name, as the
/// registries accept them.
pub fn valid_package_name(registry: Registry, name: &str) -> bool {
    let part = |s: &str, extra: &[char]| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || extra.contains(&c))
    };
    match registry {
        Registry::Npm => {
            let bare = match name.strip_prefix('@') {
                Some(rest) => match rest.split_once('/') {
                    Some((scope, n)) if part(scope, &['-', '.', '_', '~']) => n,
                    _ => return false,
                },
                None => name,
            };
            // A leading `-` would read as an option on the installer's command line.
            let scope_ok = !name.starts_with("@-");
            name.len() <= 214
                && scope_ok
                && !bare.starts_with(['.', '_', '-'])
                && part(bare, &['-', '.', '_', '~'])
        }
        Registry::Pypi => {
            part(name, &['-', '.', '_'])
                && name.starts_with(|c: char| c.is_ascii_alphanumeric())
                && name.ends_with(|c: char| c.is_ascii_alphanumeric())
        }
    }
}

/// An exact version: no tag (`latest`), range or spaces. npm: full semver,
/// `MAJOR.MINOR.PATCH[-pre][+build]`. PyPI: PEP 440-ish, starting with a
/// digit.
pub fn exact_version(registry: Registry, v: &str) -> bool {
    if v.is_empty() || v.len() > 64 {
        return false;
    }
    match registry {
        Registry::Npm => semver(v),
        Registry::Pypi => {
            v.starts_with(|c: char| c.is_ascii_digit())
                && v.chars()
                    .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '+' | '_' | '!'))
        }
    }
}

/// `^\d+\.\d+\.\d+(-[0-9A-Za-z.-]+)?(\+[0-9A-Za-z.-]+)?$`
fn semver(v: &str) -> bool {
    let tag = |s: &str| {
        !s.is_empty()
            && s.chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-'))
    };
    let (rest, build) = match v.split_once('+') {
        Some((r, b)) => (r, Some(b)),
        None => (v, None),
    };
    let (core, pre) = match rest.split_once('-') {
        Some((c, p)) => (c, Some(p)),
        None => (rest, None),
    };
    let nums: Vec<&str> = core.split('.').collect();
    nums.len() == 3
        && nums
            .iter()
            .all(|n| !n.is_empty() && n.chars().all(|c| c.is_ascii_digit()))
        && pre.is_none_or(tag)
        && build.is_none_or(tag)
}

impl Target {
    /// `register.services[].kind`; `None` for a target this app can't run.
    pub fn kind(&self) -> Option<ServiceKind> {
        match self {
            Self::Http { .. } => Some(ServiceKind::Http),
            Self::Stdio { .. } | Self::Package { .. } => Some(ServiceKind::Stdio),
            Self::Unknown(_) => None,
        }
    }

    /// The local HTTP URL requests are forwarded to, if this target has a
    /// fixed one (a process-backed target gets its URL when it starts).
    pub fn http_url(&self) -> Option<&Url> {
        match self {
            Self::Http { url } => Some(url),
            Self::Stdio { .. } | Self::Package { .. } | Self::Unknown(_) => None,
        }
    }

    /// Whether this target runs a child process.
    pub fn is_process(&self) -> bool {
        matches!(self, Self::Stdio { .. } | Self::Package { .. })
    }

    pub fn env_keys(&self) -> &[String] {
        match self {
            Self::Stdio { env_keys, .. } | Self::Package { env_keys, .. } => env_keys,
            _ => &[],
        }
    }

    /// `None` for targets without env vars.
    pub fn env_keys_mut(&mut self) -> Option<&mut Vec<String>> {
        match self {
            Self::Stdio { env_keys, .. } | Self::Package { env_keys, .. } => Some(env_keys),
            _ => None,
        }
    }

    /// `None` for targets that don't run a process.
    pub fn transport(&self) -> Option<&Transport> {
        match self {
            Self::Stdio { transport, .. } | Self::Package { transport, .. } => Some(transport),
            _ => None,
        }
    }

    pub fn transport_mut(&mut self) -> Option<&mut Transport> {
        match self {
            Self::Stdio { transport, .. } | Self::Package { transport, .. } => Some(transport),
            _ => None,
        }
    }

    /// `None` for targets that don't run a process.
    pub fn mcp_version(&self) -> Option<McpVersionSetting> {
        match self {
            Self::Stdio { mcp_version, .. } | Self::Package { mcp_version, .. } => {
                Some(*mcp_version)
            }
            _ => None,
        }
    }

    pub fn mcp_version_mut(&mut self) -> Option<&mut McpVersionSetting> {
        match self {
            Self::Stdio { mcp_version, .. } | Self::Package { mcp_version, .. } => {
                Some(mcp_version)
            }
            _ => None,
        }
    }

    pub fn validate(&self) -> Result<(), ConfigError> {
        if let Some(t) = self.transport() {
            t.validate()?;
        }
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
            Self::Stdio {
                command, env_keys, ..
            } => {
                if command.trim().is_empty() {
                    return Err(ConfigError::EmptyCommand);
                }
                if let Some(bad) = env_keys.iter().find(|k| !valid_env_name(k)) {
                    return Err(ConfigError::InvalidEnvName(bad.clone()));
                }
                Ok(())
            }
            Self::Package {
                registry,
                package,
                version,
                env_keys,
                ..
            } => {
                if !valid_package_name(*registry, package) {
                    return Err(ConfigError::InvalidPackage(package.clone()));
                }
                if !exact_version(*registry, version) {
                    return Err(ConfigError::InvalidVersion(version.clone()));
                }
                if let Some(bad) = env_keys.iter().find(|k| !valid_env_name(k)) {
                    return Err(ConfigError::InvalidEnvName(bad.clone()));
                }
                Ok(())
            }
            Self::Unknown(_) => Err(ConfigError::NeedsNewerVersion),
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

/// Everything in `config.json` (besides `version`, which only the file has).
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
    /// Hides the menu-bar / system-tray icon. Overridden by `tray_only`.
    #[serde(default)]
    pub hide_tray_icon: bool,
    /// No Dock icon (macOS) or taskbar button (Windows): mcpwarp lives in
    /// the tray only, which therefore stays visible.
    #[serde(default)]
    pub tray_only: bool,
    /// No daily check for a newer release on GitHub. Off when missing, so
    /// the check is on.
    #[serde(default)]
    pub skip_update_check: bool,
}

/// The file as written: `version` first, then the config.
#[derive(Serialize)]
struct OnDisk<'a> {
    version: u32,
    #[serde(flatten)]
    cfg: &'a AppConfig,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("invalid name: {0}")]
    InvalidName(#[from] NameError),
    #[error("the command is empty")]
    EmptyCommand,
    #[error("{0:?} can't be used as a setting name; use letters, numbers and _")]
    InvalidEnvName(String),
    #[error("“{0}” isn't a package name the registry accepts")]
    InvalidPackage(String),
    #[error("“{0}” isn't an exact version, like 1.2.3")]
    InvalidVersion(String),
    #[error("this server needs a newer version of mcpwarp")]
    NeedsNewerVersion,
    #[error("the port must be a number from 1 to 65535")]
    InvalidPort,
    #[error("“{0}” isn't a path; it starts with / and has no spaces")]
    InvalidPath(String),
    #[error("only http:// addresses are supported, not {0}://")]
    UnsupportedScheme(String),
    #[error("the address has no host")]
    MissingHost,
    #[error("config file is not valid JSON: {0}")]
    Parse(#[from] serde_json::Error),
    /// Written by a newer app (`version` above [`CONFIG_VERSION`]); left
    /// untouched rather than read as an older shape and overwritten.
    #[error("config file version {0} is newer than this app understands")]
    TooNew(String),
    #[error("config file I/O: {0}")]
    Io(#[from] std::io::Error),
}

/// Brings a parsed file from version `from` up to [`CONFIG_VERSION`].
/// 1 → 2 only added fields, so it changes nothing; the next change goes
/// here.
fn migrate(value: Value, from: u32) -> Value {
    match from {
        0..=1 => value,
        _ => value,
    }
}

impl AppConfig {
    /// Loads `path`; a missing file is an empty config.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match std::fs::read(path) {
            Ok(bytes) => Self::from_slice(&bytes),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(e.into()),
        }
    }

    pub fn from_slice(bytes: &[u8]) -> Result<Self, ConfigError> {
        let value: Value = serde_json::from_slice(bytes)?;
        let from = match value.get("version") {
            None => 1,
            // Not a number this app knows how to read: assume newer.
            Some(v) => v
                .as_u64()
                .and_then(|n| u32::try_from(n).ok())
                .ok_or_else(|| ConfigError::TooNew(v.to_string()))?,
        };
        if from > CONFIG_VERSION {
            return Err(ConfigError::TooNew(from.to_string()));
        }
        Ok(serde_json::from_value(migrate(value, from))?)
    }

    /// The JSON written to disk, with `version`.
    pub fn to_json(&self) -> Value {
        serde_json::to_value(OnDisk {
            version: CONFIG_VERSION,
            cfg: self,
        })
        .unwrap_or_default()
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
        tmp.write_all(&serde_json::to_vec_pretty(&OnDisk {
            version: CONFIG_VERSION,
            cfg: self,
        })?)?;
        tmp.write_all(b"\n")?;
        tmp.as_file().sync_all()?;
        tmp.persist(path).map_err(|e| e.error)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn http(name: &str, url: &str) -> ServerConfig {
        ServerConfig {
            name: name.into(),
            target: Target::Http {
                url: url.parse().unwrap(),
            },
            enabled: true,
        }
    }

    fn stdio(name: &str, command: &str, env_keys: &[&str]) -> ServerConfig {
        ServerConfig {
            name: name.into(),
            target: Target::Stdio {
                command: command.into(),
                args: vec![],
                env_keys: env_keys.iter().map(|s| (*s).to_owned()).collect(),
                cwd: None,
                transport: Transport::Stdio,
                mcp_version: McpVersionSetting::Auto,
            },
            enabled: true,
        }
    }

    #[test]
    fn name_reasons_follow_the_sdk_rule() {
        for ok in ["a", "0", "ab", "a-b", "a--b", "abc123", &"a".repeat(30)] {
            assert_eq!(validate_name(ok), Ok(()), "{ok}");
        }
        assert_eq!(validate_name(""), Err(NameError::Empty));
        assert_eq!(validate_name(&"a".repeat(31)), Err(NameError::TooLong));
        for edge in ["-a", "a-", "-"] {
            assert_eq!(validate_name(edge), Err(NameError::EdgeHyphen), "{edge}");
        }
        for bad in ["A", "a_b", "a.b", "a b", "é", "-A"] {
            assert_eq!(validate_name(bad), Err(NameError::InvalidChar), "{bad}");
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
        let fs = stdio("fs", "npx", &["GITHUB_TOKEN", "_X1"]);
        assert!(fs.validate().is_ok());
        assert_eq!(fs.target.kind(), Some(ServiceKind::Stdio));
        assert!(matches!(
            stdio("fs", "  ", &[]).validate(),
            Err(ConfigError::EmptyCommand)
        ));
        assert!(matches!(
            stdio("fs", "npx", &["1BAD"]).validate(),
            Err(ConfigError::InvalidEnvName(_))
        ));
        assert!(matches!(
            stdio("fs", "npx", &["A-B"]).validate(),
            Err(ConfigError::InvalidEnvName(_))
        ));
        let unknown = Target::Unknown(json!({"type":"package"}));
        assert!(matches!(
            unknown.validate(),
            Err(ConfigError::NeedsNewerVersion)
        ));
    }

    #[test]
    fn load_save_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("nested/config.json");
        assert_eq!(AppConfig::load(&path).unwrap(), AppConfig::default());
        let mut cfg = AppConfig {
            servers: vec![
                http("echo", "http://127.0.0.1:3000/mcp"),
                stdio("fs", "npx", &["TOKEN"]),
            ],
            ..AppConfig::default()
        };
        cfg.save(&path).unwrap();
        assert_eq!(AppConfig::load(&path).unwrap(), cfg);
        cfg.servers[0].enabled = false;
        cfg.endpoints = Some(Endpoints::dev());
        cfg.traffic_stopped = true;
        cfg.keep_awake = true;
        cfg.hide_tray_icon = true;
        cfg.tray_only = true;
        cfg.skip_update_check = true;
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
            json!({"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"},"enabled":true})
        );
        let parsed: ServerConfig = serde_json::from_value(json!(
            {"name":"fs","target":{"type":"stdio","command":"npx"}}
        ))
        .unwrap();
        assert!(parsed.enabled);
        // Empty optional fields are left out.
        assert_eq!(
            serde_json::to_value(&parsed.target).unwrap(),
            json!({"type":"stdio","command":"npx"})
        );
        let full = Target::Stdio {
            command: "node".into(),
            args: vec!["server.js".into()],
            env_keys: vec!["KEY".into()],
            cwd: Some("/tmp".into()),
            transport: Transport::Stdio,
            mcp_version: McpVersionSetting::Auto,
        };
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            json!({"type":"stdio","command":"node","args":["server.js"],"env_keys":["KEY"],"cwd":"/tmp"})
        );
        // A known type with bad fields is still an error.
        assert!(
            serde_json::from_value::<Target>(json!({"type":"http","url":"not a url"})).is_err()
        );
        assert!(serde_json::from_value::<Target>(json!("http")).is_err());
    }

    #[test]
    fn v1_file_migrates_to_v2_and_round_trips() {
        // What phase 2 wrote: no version.
        let v1 = br#"{
          "servers": [{"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"},"enabled":false}],
          "traffic_stopped": true,
          "keep_awake": true
        }"#;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, v1).unwrap();
        let cfg = AppConfig::load(&path).unwrap();
        assert_eq!(cfg.servers.len(), 1);
        assert!(!cfg.servers[0].enabled);
        assert!(cfg.traffic_stopped && cfg.keep_awake);
        assert!(!cfg.skip_update_check);
        cfg.save(&path).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["version"], 2);
        assert_eq!(
            written["servers"],
            json!([{"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"},"enabled":false}])
        );
        assert_eq!(AppConfig::load(&path).unwrap(), cfg);
    }

    #[test]
    fn unknown_targets_survive_a_save() {
        let newer = json!({
            "version": 2,
            "servers": [
                {"name":"github","enabled":true,
                 "target":{"type":"docker","image":"ghcr.io/github/github-mcp-server",
                           "args":[],"env_keys":["GITHUB_PERSONAL_ACCESS_TOKEN"],
                           "future_field":{"nested":[1,2]}}},
                {"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"}}
            ]
        });
        let cfg = AppConfig::from_slice(newer.to_string().as_bytes()).unwrap();
        assert!(matches!(cfg.servers[0].target, Target::Unknown(_)));
        assert!(matches!(
            cfg.servers[0].validate(),
            Err(ConfigError::NeedsNewerVersion)
        ));
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        cfg.save(&path).unwrap();
        let written: Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(written["servers"][0], newer["servers"][0]);
        // The UI sees only that it is unknown.
        #[derive(Serialize)]
        struct View<'a>(#[serde(serialize_with = "serialize_target_for_ui")] &'a Target);
        assert_eq!(
            serde_json::to_value(View(&cfg.servers[0].target)).unwrap(),
            json!({"type":"unknown"})
        );
    }

    #[test]
    fn package_targets_round_trip_with_the_pinned_version() {
        // The shapes from docs/PHASE3.md §5.
        let doc = json!({
            "version": 2,
            "servers": [
                {"name":"github","enabled":true,
                 "target":{"type":"package","registry":"npm","package":"@modelcontextprotocol/server-github",
                           "version":"2025.4.8","env_keys":["GITHUB_PERSONAL_ACCESS_TOKEN"]}},
                {"name":"fetch","enabled":true,
                 "target":{"type":"package","registry":"pypi","package":"mcp-server-fetch","version":"2025.4.7",
                           "command":"mcp-server-fetch","args":["--ignore-robots-txt"]}}
            ]
        });
        let cfg = AppConfig::from_slice(doc.to_string().as_bytes()).unwrap();
        assert_eq!(
            cfg.servers[1].target,
            Target::Package {
                registry: Registry::Pypi,
                package: "mcp-server-fetch".into(),
                version: "2025.4.7".into(),
                command: Some("mcp-server-fetch".into()),
                args: vec!["--ignore-robots-txt".into()],
                env_keys: vec![],
                cwd: None,
                transport: Transport::Stdio,
                mcp_version: McpVersionSetting::Auto,
            }
        );
        for s in &cfg.servers {
            s.validate().unwrap();
            assert!(s.target.is_process());
            assert_eq!(s.target.kind(), Some(ServiceKind::Stdio));
        }
        assert_eq!(cfg.to_json()["servers"], doc["servers"]);
        assert_eq!(
            cfg.servers[0].target.env_keys(),
            ["GITHUB_PERSONAL_ACCESS_TOKEN"]
        );
    }

    #[test]
    fn package_names_and_versions_are_checked() {
        for (r, ok) in [
            (Registry::Npm, "@modelcontextprotocol/server-everything"),
            (Registry::Npm, "server-x"),
            (Registry::Npm, "a.b_c~d"),
            (Registry::Pypi, "mcp-server-fetch"),
            (Registry::Pypi, "Mcp_Server.Fetch2"),
        ] {
            assert!(valid_package_name(r, ok), "{ok}");
        }
        for (r, bad) in [
            (Registry::Npm, ""),
            (Registry::Npm, "@scope"),
            (Registry::Npm, "@/x"),
            (Registry::Npm, ".hidden"),
            (Registry::Npm, "a b"),
            (Registry::Npm, "../etc"),
            (Registry::Npm, "-rf"),
            (Registry::Npm, "@-x/y"),
            (Registry::Npm, "@x/-y"),
            (Registry::Pypi, "@scope/x"),
            (Registry::Pypi, "-x"),
            (Registry::Pypi, "x y"),
        ] {
            assert!(!valid_package_name(r, bad), "{bad}");
        }
        for v in ["1.2.3", "2025.4.8", "1.0.0-beta.1+build", "10.20.30-rc.1"] {
            assert!(exact_version(Registry::Npm, v), "{v}");
        }
        for v in [
            "1.2", "1", "1.2.3.4", "01.2.3x", "1.2.3-", "1.2.3+", "1!2.0",
        ] {
            assert!(!exact_version(Registry::Npm, v), "npm {v}");
        }
        for v in ["1.2.3", "2025.4.8", "1!2.0", "0.6rc1", "1.0"] {
            assert!(exact_version(Registry::Pypi, v), "{v}");
        }
        for v in ["", "latest", "^1.2.0", "~1", ">=1", "1.x || 2", "1 2"] {
            assert!(!exact_version(Registry::Npm, v), "{v}");
            assert!(!exact_version(Registry::Pypi, v), "{v}");
        }
        let t = |version: &str| Target::Package {
            registry: Registry::Npm,
            package: "x".into(),
            version: version.into(),
            command: None,
            args: vec![],
            env_keys: vec![],
            cwd: None,
            transport: Transport::Stdio,
            mcp_version: McpVersionSetting::Auto,
        };
        assert!(matches!(
            t("latest").validate(),
            Err(ConfigError::InvalidVersion(_))
        ));
        assert!(t("1.0.0").validate().is_ok());
    }

    #[test]
    fn web_server_packages_keep_their_mode_and_old_files_read_as_stdio() {
        let doc = json!({
            "version": 2,
            "servers": [
                {"name":"nest","enabled":true,
                 "target":{"type":"package","registry":"npm","package":"nest-mcp","version":"1.0.0",
                           "transport":{"mode":"http","path":"/mcp"}}},
                {"name":"fixed","enabled":true,
                 "target":{"type":"stdio","command":"node",
                           "transport":{"mode":"http","port":8080}}},
                {"name":"plain","enabled":true,
                 "target":{"type":"package","registry":"npm","package":"x","version":"1.0.0"}}
            ]
        });
        let cfg = AppConfig::from_slice(doc.to_string().as_bytes()).unwrap();
        assert_eq!(
            cfg.servers[0].target.transport(),
            Some(&Transport::Http {
                port: None,
                path: Some("/mcp".into())
            })
        );
        assert_eq!(
            cfg.servers[1].target.transport(),
            Some(&Transport::Http {
                port: Some(8080),
                path: None
            })
        );
        assert_eq!(cfg.servers[2].target.transport(), Some(&Transport::Stdio));
        // Stdio is the default and never written, so old files round-trip byte for byte.
        assert_eq!(cfg.to_json()["servers"], doc["servers"]);
        for s in &cfg.servers {
            s.validate().unwrap();
        }
        assert_eq!(
            serde_json::to_value(Transport::Stdio).unwrap(),
            json!({"mode":"stdio"})
        );

        let with = |transport: Transport| Target::Stdio {
            command: "node".into(),
            args: vec![],
            env_keys: vec![],
            cwd: None,
            transport,
            mcp_version: McpVersionSetting::Auto,
        };
        let http = |port: Option<u16>, path: Option<&str>| Transport::Http {
            port,
            path: path.map(str::to_owned),
        };
        assert!(matches!(
            with(http(Some(0), None)).validate(),
            Err(ConfigError::InvalidPort)
        ));
        for bad in ["mcp", "/a b", "/x#y", ""] {
            assert!(
                matches!(
                    with(http(None, Some(bad))).validate(),
                    Err(ConfigError::InvalidPath(_))
                ),
                "{bad}"
            );
        }
        for good in ["/", "/mcp", "/api/v1/mcp?x=1"] {
            assert!(
                with(http(Some(3000), Some(good))).validate().is_ok(),
                "{good}"
            );
        }
        assert_eq!(
            Target::Http {
                url: "http://127.0.0.1:1/".parse().unwrap()
            }
            .transport(),
            None
        );
    }

    #[test]
    fn the_mcp_version_setting_round_trips_and_auto_is_never_written() {
        let doc = json!({
            "version": 2,
            "servers": [
                {"name":"one","enabled":true,
                 "target":{"type":"stdio","command":"node","mcp_version":"v1"}},
                {"name":"two","enabled":true,
                 "target":{"type":"package","registry":"npm","package":"x","version":"1.0.0",
                           "mcp_version":"v2"}},
                {"name":"plain","enabled":true,
                 "target":{"type":"package","registry":"npm","package":"x","version":"1.0.0"}}
            ]
        });
        let mut cfg = AppConfig::from_slice(doc.to_string().as_bytes()).unwrap();
        let settings: Vec<_> = cfg.servers.iter().map(|s| s.target.mcp_version()).collect();
        assert_eq!(
            settings,
            [
                Some(McpVersionSetting::V1),
                Some(McpVersionSetting::V2),
                Some(McpVersionSetting::Auto)
            ]
        );
        assert_eq!(cfg.to_json()["servers"], doc["servers"]);
        *cfg.servers[0].target.mcp_version_mut().unwrap() = McpVersionSetting::Auto;
        assert_eq!(
            cfg.to_json()["servers"][0]["target"],
            json!({"type":"stdio","command":"node"})
        );
        // An `mcp_version` this build doesn't know makes the target unknown;
        // the rest of the file loads.
        let newer = json!({
            "version": 2,
            "servers": [
                {"name":"three","enabled":true,
                 "target":{"type":"stdio","command":"node","mcp_version":"v3"}},
                {"name":"number","enabled":false,
                 "target":{"type":"package","registry":"npm","package":"x","version":"1.0.0",
                           "mcp_version":2}},
                {"name":"one","enabled":true,
                 "target":{"type":"stdio","command":"node","mcp_version":"v1"}}
            ]
        });
        let cfg = AppConfig::from_slice(newer.to_string().as_bytes()).unwrap();
        for s in &cfg.servers[..2] {
            assert!(matches!(s.target, Target::Unknown(_)), "{}", s.name);
            assert!(matches!(s.validate(), Err(ConfigError::NeedsNewerVersion)));
        }
        assert_eq!(
            cfg.servers[2].target.mcp_version(),
            Some(McpVersionSetting::V1)
        );
        assert_eq!(cfg.to_json()["servers"], newer["servers"]);
        // An http target has no such setting: the key is ignored, whatever
        // its value.
        let web = json!({
            "version": 2,
            "servers": [
                {"name":"web","enabled":true,
                 "target":{"type":"http","url":"http://127.0.0.1:1/","mcp_version":"v3"}}
            ]
        });
        let cfg = AppConfig::from_slice(web.to_string().as_bytes()).unwrap();
        assert!(matches!(cfg.servers[0].target, Target::Http { .. }));
        assert_eq!(cfg.servers[0].target.mcp_version(), None);
        let mut http = Target::Http {
            url: "http://127.0.0.1:1/".parse().unwrap(),
        };
        assert_eq!(http.mcp_version(), None);
        assert!(http.mcp_version_mut().is_none());
    }

    #[test]
    fn switches_default_off_in_older_configs() {
        let old: AppConfig = serde_json::from_value(json!({
            "servers": [{"name":"echo","target":{"type":"http","url":"http://127.0.0.1:3000/mcp"}}]
        }))
        .unwrap();
        assert!(!old.traffic_stopped);
        assert!(!old.keep_awake);
        assert!(!old.hide_tray_icon && !old.tray_only);
        assert!(!old.skip_update_check, "the update check is on");
        assert_eq!(old.servers.len(), 1);
        let v = AppConfig {
            traffic_stopped: true,
            ..AppConfig::default()
        }
        .to_json();
        assert_eq!(
            v,
            json!({"version": 2, "servers": [], "traffic_stopped": true, "keep_awake": false,
                   "hide_tray_icon": false, "tray_only": false, "skip_update_check": false})
        );
    }

    #[test]
    fn the_old_custom_command_switch_is_dropped() {
        let old = json!({
            "version": 2, "dev_custom_command": true,
            "servers": [{"name":"fs","target":{"type":"stdio","command":"npx"},"enabled":true}]
        });
        let cfg = AppConfig::from_slice(old.to_string().as_bytes()).unwrap();
        assert_eq!(cfg.servers, [stdio("fs", "npx", &[])]);
        assert_eq!(cfg.to_json().get("dev_custom_command"), None);
    }

    #[test]
    fn newer_files_are_refused_not_downgraded() {
        for v in [
            json!(3),
            json!(u64::from(u32::MAX) + 1),
            json!("2"),
            json!(-1),
        ] {
            let file = json!({"version": v, "servers": []}).to_string();
            assert!(
                matches!(
                    AppConfig::from_slice(file.as_bytes()),
                    Err(ConfigError::TooNew(_))
                ),
                "{v}"
            );
        }
        assert!(AppConfig::from_slice(br#"{"version":2}"#).is_ok());
    }

    #[test]
    fn corrupt_file_is_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        std::fs::write(&path, b"{not json").unwrap();
        assert!(matches!(AppConfig::load(&path), Err(ConfigError::Parse(_))));
    }
}
