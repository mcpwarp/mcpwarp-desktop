//! Remote endpoints, with production defaults and env overrides.

use serde::{Deserialize, Serialize};

pub const DEFAULT_AUTH_URL: &str = "https://auth.mcpwarp.io";
pub const DEFAULT_AUTH_REALM: &str = "mcpwarp";
pub const DEFAULT_CLIENT_ID: &str = "mcpwarp-cli";
pub const DEFAULT_CONNECT_URL: &str = "wss://connect.mcpwarp.io";
pub const DEFAULT_WEB_URL: &str = "https://web.mcpwarp.io";

/// Where the app talks to. The OIDC issuer is `{auth_url}/realms/{auth_realm}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoints {
    pub auth_url: String,
    pub auth_realm: String,
    pub client_id: String,
    pub connect_url: String,
    pub web_url: String,
}

impl Default for Endpoints {
    fn default() -> Self {
        Self {
            auth_url: DEFAULT_AUTH_URL.into(),
            auth_realm: DEFAULT_AUTH_REALM.into(),
            client_id: DEFAULT_CLIENT_ID.into(),
            connect_url: DEFAULT_CONNECT_URL.into(),
            web_url: DEFAULT_WEB_URL.into(),
        }
    }
}

impl Endpoints {
    /// The dev environment, mirrored under `*.dev.mcpwarp.io`.
    pub fn dev() -> Self {
        Self {
            auth_url: "https://auth.dev.mcpwarp.io".into(),
            connect_url: "wss://connect.dev.mcpwarp.io".into(),
            web_url: "https://web.dev.mcpwarp.io".into(),
            ..Self::default()
        }
    }

    /// Defaults with `MCPWARP_*` environment overrides applied.
    pub fn from_env() -> Self {
        Self::default().with_overrides(|k| std::env::var(k).ok())
    }

    /// Applies overrides from `lookup` (env-style keys). Empty values are ignored.
    pub fn with_overrides(mut self, lookup: impl Fn(&str) -> Option<String>) -> Self {
        let get = |k: &str| lookup(k).filter(|v| !v.trim().is_empty());
        if let Some(v) = get("MCPWARP_AUTH_URL") {
            self.auth_url = v;
        }
        if let Some(v) = get("MCPWARP_AUTH_REALM") {
            self.auth_realm = v;
        }
        if let Some(v) = get("MCPWARP_AUTH_CLIENT_ID") {
            self.client_id = v;
        }
        if let Some(v) = get("MCPWARP_CONNECT_URL") {
            self.connect_url = v;
        }
        if let Some(v) = get("MCPWARP_WEB_URL") {
            self.web_url = v;
        }
        self
    }

    pub fn issuer(&self) -> String {
        format!(
            "{}/realms/{}",
            self.auth_url.trim_end_matches('/'),
            self.auth_realm.trim_matches('/')
        )
    }

    /// Where `QUOTA_EXCEEDED` sends the user.
    pub fn settings_url(&self) -> String {
        format!("{}/settings", self.web_url.trim_end_matches('/'))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn defaults() {
        let e = Endpoints::default();
        assert_eq!(e.issuer(), "https://auth.mcpwarp.io/realms/mcpwarp");
        assert_eq!(e.client_id, "mcpwarp-cli");
        assert_eq!(e.connect_url, "wss://connect.mcpwarp.io");
        assert_eq!(e.settings_url(), "https://web.mcpwarp.io/settings");
        assert_eq!(
            Endpoints::dev().issuer(),
            "https://auth.dev.mcpwarp.io/realms/mcpwarp"
        );
    }

    #[test]
    fn overrides() {
        let env: HashMap<&str, &str> = [
            ("MCPWARP_AUTH_URL", "http://localhost:8080/"),
            ("MCPWARP_AUTH_REALM", "dev"),
            ("MCPWARP_AUTH_CLIENT_ID", "other"),
            ("MCPWARP_CONNECT_URL", "ws://localhost:9000"),
            ("MCPWARP_WEB_URL", ""),
        ]
        .into();
        let e = Endpoints::default().with_overrides(|k| env.get(k).map(|v| v.to_string()));
        assert_eq!(e.issuer(), "http://localhost:8080/realms/dev");
        assert_eq!(e.client_id, "other");
        assert_eq!(e.connect_url, "ws://localhost:9000");
        assert_eq!(e.web_url, DEFAULT_WEB_URL);
    }
}
