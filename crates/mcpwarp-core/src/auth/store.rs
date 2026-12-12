//! Where credentials live: the OS keychain in the app, memory in tests.

use std::collections::HashMap;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

/// Keychain service name for every entry this app writes.
pub const KEYRING_SERVICE: &str = "io.mcpwarp.desktop";

/// What is persisted per account (one per issuer).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum StoredCredentials {
    Oauth(OAuthTokens),
    Pat { token: String, issuer: String },
}

impl std::fmt::Debug for StoredCredentials {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Oauth(t) => f.debug_tuple("Oauth").field(t).finish(),
            Self::Pat { issuer, .. } => f
                .debug_struct("Pat")
                .field("issuer", issuer)
                .finish_non_exhaustive(),
        }
    }
}

/// The access token and its expiry stay in memory only: the keychain entry
/// must fit Windows Credential Manager's ~2.5 KB blob limit. A loaded entry
/// therefore has an empty, expired access token and is refreshed on first use.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OAuthTokens {
    #[serde(default, skip_serializing)]
    pub access_token: String,
    pub refresh_token: String,
    /// Unix seconds.
    #[serde(default, skip_serializing)]
    pub expires_at: u64,
    #[serde(default)]
    pub sub: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub email: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preferred_username: Option<String>,
    pub issuer: String,
    pub client_id: String,
}

impl std::fmt::Debug for OAuthTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("OAuthTokens")
            .field("expires_at", &self.expires_at)
            .field("sub", &self.sub)
            .field("email", &self.email)
            .field("issuer", &self.issuer)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, thiserror::Error)]
#[error("credential store: {0}")]
pub struct StoreError(pub String);

/// Blocking key/value secret storage. Calls may block (keychain prompts), so
/// async callers run them on the blocking pool.
pub trait CredentialStore: Send + Sync + 'static {
    fn load(&self, account: &str) -> Result<Option<String>, StoreError>;
    fn save(&self, account: &str, secret: &str) -> Result<(), StoreError>;
    /// Deleting a missing entry is not an error.
    fn delete(&self, account: &str) -> Result<(), StoreError>;
}

/// The OS keychain via the `keyring` crate, service [`KEYRING_SERVICE`].
#[derive(Debug, Default, Clone, Copy)]
pub struct KeyringStore;

impl KeyringStore {
    fn entry(account: &str) -> Result<keyring::Entry, StoreError> {
        keyring::Entry::new(KEYRING_SERVICE, account).map_err(|e| StoreError(e.to_string()))
    }
}

impl CredentialStore for KeyringStore {
    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        match Self::entry(account)?.get_password() {
            Ok(s) => Ok(Some(s)),
            Err(keyring::Error::NoEntry) => Ok(None),
            Err(e) => Err(StoreError(e.to_string())),
        }
    }

    fn save(&self, account: &str, secret: &str) -> Result<(), StoreError> {
        Self::entry(account)?
            .set_password(secret)
            .map_err(|e| StoreError(e.to_string()))
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        match Self::entry(account)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(e) => Err(StoreError(e.to_string())),
        }
    }
}

/// In-process storage for tests.
#[derive(Debug, Default)]
pub struct MemoryStore {
    map: Mutex<HashMap<String, String>>,
}

impl MemoryStore {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn len(&self) -> usize {
        self.map.lock().unwrap_or_else(|e| e.into_inner()).len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

impl CredentialStore for MemoryStore {
    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        Ok(self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(account)
            .cloned())
    }

    fn save(&self, account: &str, secret: &str) -> Result<(), StoreError> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(account.to_owned(), secret.to_owned());
        Ok(())
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        self.map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(account);
        Ok(())
    }
}

/// Keychain account for an issuer: hex SHA-256 of the issuer URL.
pub fn account_for_issuer(issuer: &str) -> String {
    let digest = ring::digest::digest(&ring::digest::SHA256, issuer.as_bytes());
    digest.as_ref().iter().map(|b| format!("{b:02x}")).collect()
}
