//! Env var values for process-backed servers: one keychain item per server
//! (account `server-env:<name>`, a JSON object of `{NAME: value}`), names
//! only in `config.json`.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use crate::auth::CredentialStore;

/// The serialised values of one server must fit Windows Credential
/// Manager's blob limit (~2.5 KB) with room to spare.
pub const ENV_CAP: usize = 2048;

#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error(
        "the settings are too long to keep in the system keychain ({0} bytes, at most {ENV_CAP})"
    )]
    TooLarge(usize),
    #[error("system keychain: {0}")]
    Store(String),
}

/// Blocking, like [`CredentialStore`]: async callers use the blocking pool.
pub trait SecretStore: Send + Sync + 'static {
    /// Every value saved for `server`; empty when there are none.
    fn load_env(&self, server: &str) -> Result<BTreeMap<String, String>, SecretError>;
    /// Replaces every value for `server`. An empty map deletes the item.
    fn save_env(&self, server: &str, env: &BTreeMap<String, String>) -> Result<(), SecretError>;
}

fn account(server: &str) -> String {
    format!("server-env:{server}")
}

fn encode(env: &BTreeMap<String, String>) -> Result<String, SecretError> {
    let json = serde_json::to_string(env).map_err(|e| SecretError::Store(e.to_string()))?;
    if json.len() > ENV_CAP {
        return Err(SecretError::TooLarge(json.len()));
    }
    Ok(json)
}

/// [`SecretStore`] over a [`CredentialStore`]: the OS keychain in the app
/// (`KeychainSecrets::new(KeyringStore)`), memory in tests.
pub struct KeychainSecrets<S: CredentialStore> {
    store: S,
}

impl<S: CredentialStore> KeychainSecrets<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }
}

impl<S: CredentialStore> SecretStore for KeychainSecrets<S> {
    fn load_env(&self, server: &str) -> Result<BTreeMap<String, String>, SecretError> {
        match self
            .store
            .load(&account(server))
            .map_err(|e| SecretError::Store(e.0))?
        {
            Some(s) => serde_json::from_str(&s).map_err(|e| SecretError::Store(e.to_string())),
            None => Ok(BTreeMap::new()),
        }
    }

    fn save_env(&self, server: &str, env: &BTreeMap<String, String>) -> Result<(), SecretError> {
        if env.is_empty() {
            return self
                .store
                .delete(&account(server))
                .map_err(|e| SecretError::Store(e.0));
        }
        let json = encode(env)?;
        self.store
            .save(&account(server), &json)
            .map_err(|e| SecretError::Store(e.0))
    }
}

/// In-process values, for tests.
#[derive(Debug, Default)]
pub struct MemorySecrets {
    map: Mutex<HashMap<String, BTreeMap<String, String>>>,
}

impl SecretStore for MemorySecrets {
    fn load_env(&self, server: &str) -> Result<BTreeMap<String, String>, SecretError> {
        Ok(self
            .map
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(server)
            .cloned()
            .unwrap_or_default())
    }

    fn save_env(&self, server: &str, env: &BTreeMap<String, String>) -> Result<(), SecretError> {
        let mut map = self.map.lock().unwrap_or_else(|e| e.into_inner());
        if env.is_empty() {
            map.remove(server);
        } else {
            encode(env)?;
            map.insert(server.to_owned(), env.clone());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::MemoryStore;

    #[test]
    fn keychain_items_are_json_per_server_and_capped() {
        let s = KeychainSecrets::new(MemoryStore::new());
        assert!(s.load_env("gh").unwrap().is_empty());
        let env = BTreeMap::from([("TOKEN".to_owned(), "abc".to_owned())]);
        s.save_env("gh", &env).unwrap();
        assert_eq!(
            s.store.load("server-env:gh").unwrap().as_deref(),
            Some(r#"{"TOKEN":"abc"}"#)
        );
        assert_eq!(s.load_env("gh").unwrap(), env);
        let big = BTreeMap::from([("K".to_owned(), "v".repeat(ENV_CAP))]);
        assert!(matches!(
            s.save_env("gh", &big),
            Err(SecretError::TooLarge(_))
        ));
        assert_eq!(
            s.load_env("gh").unwrap(),
            env,
            "a refused save changes nothing"
        );
        s.save_env("gh", &BTreeMap::new()).unwrap();
        assert!(s.store.is_empty());
    }
}
