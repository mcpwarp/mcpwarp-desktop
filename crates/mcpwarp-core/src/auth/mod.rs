//! Sign-in: OIDC discovery, OAuth device flow with PKCE S256, refresh-token
//! rotation, personal access tokens, and the ws-mixer token provider.

mod pkce;
mod store;

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use tokio::sync::{Mutex, watch};
use tokio::time::Instant;
use ws_mixer::{Token, TokenError, TokenProvider};

pub use store::{
    CredentialStore, KEYRING_SERVICE, KeyringStore, MemoryStore, OAuthTokens, StoreError,
    StoredCredentials, account_for_issuer,
};

use crate::settings::Endpoints;

/// A token is refreshed this long before it expires.
pub const STALE_BEFORE: Duration = Duration::from_secs(60);
/// Each discovery or token-endpoint request gives up after this. A cold
/// start does discovery and then a refresh, so a provider call can take up
/// to twice this and outlive ws-mixer's `connect_timeout`; the refresh runs
/// in its own task (see `token_task`), so a timed-out call loses no rotated
/// token and the next call gets the cached one.
pub const TOKEN_REQUEST_TIMEOUT: Duration = Duration::from_secs(8);
/// A provider call this soon after it handed out a cached token means the
/// tunnel rejected that token, so it is refreshed instead of handed out again.
/// At least ws-mixer's `connect_timeout`, since a rejection can arrive that
/// late after the token was handed out.
pub const FORCE_REFRESH_WINDOW: Duration = Duration::from_secs(15);
const DEFAULT_POLL_INTERVAL: u64 = 5;
const SLOW_DOWN_STEP: u64 = 5;
const DEVICE_GRANT: &str = "urn:ietf:params:oauth:grant-type:device_code";
const PAT_PREFIX: &str = "mcpwarp_pat_";
const PAT_ID_LEN: usize = 12;
const PAT_MAX_LEN: usize = 200;

#[derive(Clone, Debug)]
pub struct AuthConfig {
    pub issuer: String,
    pub client_id: String,
    /// One "second" of the device-flow poll interval. Tests shrink it.
    pub interval_unit: Duration,
}

impl AuthConfig {
    pub fn from_endpoints(e: &Endpoints) -> Self {
        Self {
            issuer: e.issuer(),
            client_id: e.client_id.clone(),
            interval_unit: Duration::from_secs(1),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AuthStatus {
    SignedOut,
    SignedIn {
        method: AuthMethod,
        /// Email or username, for display.
        account: Option<String>,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum AuthMethod {
    Browser,
    AccessToken,
}

/// The endpoints discovery yields.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct OidcConfig {
    pub device_authorization_endpoint: String,
    pub token_endpoint: String,
    #[serde(default)]
    pub end_session_endpoint: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum AuthError {
    #[error("sign-in service discovery failed: {0}")]
    Discovery(String),
    #[error("network error: {0}")]
    Http(#[from] reqwest::Error),
    #[error("the sign-in code expired")]
    Expired,
    #[error("sign-in was denied")]
    AccessDenied,
    #[error("the sign-in grant is no longer valid")]
    InvalidGrant,
    #[error("sign-in failed: {error}{}", description.as_deref().map(|d| format!(" ({d})")).unwrap_or_default())]
    OAuth {
        error: String,
        description: Option<String>,
    },
    #[error("unexpected response from the sign-in service: {0}")]
    Protocol(String),
    #[error("that does not look like an mcpwarp access token")]
    InvalidPat,
    #[error(transparent)]
    Store(#[from] StoreError),
}

/// Why [`AuthManager::access_token`] has no token.
#[derive(Debug, thiserror::Error)]
pub enum AccessError {
    /// No credentials, or the refresh token is dead. The user must sign in.
    #[error("signed out")]
    SignedOut,
    /// Transient: network or server trouble. Retry later.
    #[error("token temporarily unavailable: {0}")]
    Unavailable(String),
}

/// A started device authorization. Show [`verification_url`](Self::verification_url)
/// and [`user_code`](Self::user_code), then pass it to
/// [`AuthManager::complete_device_flow`].
#[derive(Clone)]
pub struct DeviceFlow {
    pub verification_uri: String,
    pub verification_uri_complete: Option<String>,
    pub user_code: String,
    pub expires_in: Duration,
    device_code: String,
    verifier: String,
    interval: u64,
    deadline: Instant,
}

impl std::fmt::Debug for DeviceFlow {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DeviceFlow")
            .field("verification_uri", &self.verification_uri)
            .field("user_code", &self.user_code)
            .field("expires_in", &self.expires_in)
            .finish_non_exhaustive()
    }
}

impl DeviceFlow {
    /// The URL to open: `verification_uri_complete` when the server sent one.
    pub fn verification_url(&self) -> &str {
        self.verification_uri_complete
            .as_deref()
            .unwrap_or(&self.verification_uri)
    }
}

#[derive(Deserialize)]
struct DeviceAuthResponse {
    device_code: String,
    user_code: String,
    verification_uri: String,
    #[serde(default)]
    verification_uri_complete: Option<String>,
    expires_in: u64,
    #[serde(default)]
    interval: Option<u64>,
}

#[derive(Deserialize)]
struct TokenResponse {
    access_token: String,
    #[serde(default)]
    refresh_token: Option<String>,
    #[serde(default)]
    expires_in: Option<u64>,
    #[serde(default)]
    id_token: Option<String>,
}

#[derive(Deserialize)]
struct OAuthErrorBody {
    error: String,
    #[serde(default)]
    error_description: Option<String>,
}

#[derive(Default, Deserialize)]
struct Claims {
    #[serde(default)]
    sub: Option<String>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    preferred_username: Option<String>,
}

enum TokenOutcome {
    Ok(TokenResponse),
    OAuth(OAuthErrorBody),
}

/// Loaded lazily from the store on first use.
enum Cache {
    Unloaded,
    Loaded(Option<StoredCredentials>),
}

struct Creds {
    cache: Cache,
    /// When the token provider last handed out the cached access token.
    handed_out: Option<Instant>,
    /// The store failed to save the cached credentials; retried on next use.
    unsaved: bool,
}

struct Inner {
    cfg: AuthConfig,
    account: String,
    http: reqwest::Client,
    store: Arc<dyn CredentialStore>,
    /// Holding this lock is what serialises refreshes.
    creds: Mutex<Creds>,
    oidc: Mutex<Option<OidcConfig>>,
    status: watch::Sender<AuthStatus>,
}

/// Cheap to clone; clones share state.
#[derive(Clone)]
pub struct AuthManager {
    inner: Arc<Inner>,
}

impl AuthManager {
    pub fn new(cfg: AuthConfig, store: Arc<dyn CredentialStore>) -> Result<Self, AuthError> {
        Ok(Self::with_http(cfg, store, crate::tls::http_client()?))
    }

    pub fn with_http(
        cfg: AuthConfig,
        store: Arc<dyn CredentialStore>,
        http: reqwest::Client,
    ) -> Self {
        let account = account_for_issuer(&cfg.issuer);
        Self {
            inner: Arc::new(Inner {
                cfg,
                account,
                http,
                store,
                creds: Mutex::new(Creds {
                    cache: Cache::Unloaded,
                    handed_out: None,
                    unsaved: false,
                }),
                oidc: Mutex::new(None),
                status: watch::Sender::new(AuthStatus::SignedOut),
            }),
        }
    }

    pub fn config(&self) -> &AuthConfig {
        &self.inner.cfg
    }

    /// Loads stored credentials and publishes the resulting status.
    pub async fn init(&self) -> Result<AuthStatus, AuthError> {
        let mut creds = self.inner.creds.lock().await;
        self.ensure_loaded(&mut creds).await?;
        Ok(self.status())
    }

    /// Like [`init`](Self::init), but the status comes back only from the
    /// call that read the store: the first that succeeds, once per manager.
    /// `None` after that, and once credentials were given or forgotten.
    pub async fn load(&self) -> Result<Option<AuthStatus>, AuthError> {
        let mut creds = self.inner.creds.lock().await;
        Ok(self.ensure_loaded(&mut creds).await?.then(|| self.status()))
    }

    pub fn status(&self) -> AuthStatus {
        self.inner.status.borrow().clone()
    }

    pub fn subscribe(&self) -> watch::Receiver<AuthStatus> {
        self.inner.status.subscribe()
    }

    /// `GET {issuer}/.well-known/openid-configuration`, cached.
    pub async fn discover(&self) -> Result<OidcConfig, AuthError> {
        let mut cached = self.inner.oidc.lock().await;
        if let Some(c) = cached.as_ref() {
            return Ok(c.clone());
        }
        let url = format!(
            "{}/.well-known/openid-configuration",
            self.inner.cfg.issuer.trim_end_matches('/')
        );
        let resp = self
            .inner
            .http
            .get(&url)
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .send()
            .await?;
        if !resp.status().is_success() {
            return Err(AuthError::Discovery(format!(
                "{url}: HTTP {}",
                resp.status()
            )));
        }
        let cfg: OidcConfig = resp
            .json()
            .await
            .map_err(|e| AuthError::Discovery(format!("{url}: {e}")))?;
        if cfg.device_authorization_endpoint.is_empty() || cfg.token_endpoint.is_empty() {
            return Err(AuthError::Discovery(
                "missing device_authorization_endpoint or token_endpoint".into(),
            ));
        }
        *cached = Some(cfg.clone());
        Ok(cfg)
    }

    /// Starts a device authorization with PKCE S256.
    pub async fn begin_device_flow(&self) -> Result<DeviceFlow, AuthError> {
        let oidc = self.discover().await?;
        let pkce = pkce::Pkce::generate();
        let resp = self
            .inner
            .http
            .post(&oidc.device_authorization_endpoint)
            .form(&[
                ("client_id", self.inner.cfg.client_id.as_str()),
                ("scope", "openid offline_access"),
                ("code_challenge", pkce.challenge.as_str()),
                ("code_challenge_method", "S256"),
            ])
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if !status.is_success() {
            return Err(oauth_error(status, &body));
        }
        let d: DeviceAuthResponse = serde_json::from_slice(&body)
            .map_err(|e| AuthError::Protocol(format!("device authorization: {e}")))?;
        let expires_in = Duration::from_secs(d.expires_in);
        Ok(DeviceFlow {
            verification_uri: d.verification_uri,
            verification_uri_complete: d.verification_uri_complete,
            user_code: d.user_code,
            expires_in,
            device_code: d.device_code,
            verifier: pkce.verifier,
            interval: d
                .interval
                .filter(|i| *i > 0)
                .unwrap_or(DEFAULT_POLL_INTERVAL),
            deadline: Instant::now() + expires_in,
        })
    }

    /// Polls the token endpoint until the user approves, denies, or the code
    /// expires. Cancel by dropping the future.
    pub async fn complete_device_flow(&self, flow: DeviceFlow) -> Result<AuthStatus, AuthError> {
        let oidc = self.discover().await?;
        let unit = self.inner.cfg.interval_unit;
        let mut interval = flow.interval;
        loop {
            let wake = Instant::now() + unit * interval as u32;
            if wake > flow.deadline {
                return Err(AuthError::Expired);
            }
            tokio::time::sleep_until(wake).await;
            let outcome = self
                .token_request(
                    &oidc.token_endpoint,
                    &[
                        ("grant_type", DEVICE_GRANT),
                        ("device_code", &flow.device_code),
                        ("client_id", &self.inner.cfg.client_id),
                        ("code_verifier", &flow.verifier),
                    ],
                )
                .await;
            match outcome {
                Ok(TokenOutcome::Ok(t)) => {
                    let tokens = self.tokens_from_response(t, None)?;
                    let mut creds = self.inner.creds.lock().await;
                    self.persist(&mut creds, Some(StoredCredentials::Oauth(tokens)))
                        .await?;
                    return Ok(self.status());
                }
                Ok(TokenOutcome::OAuth(e)) => match e.error.as_str() {
                    "authorization_pending" => {}
                    "slow_down" => interval += SLOW_DOWN_STEP,
                    "expired_token" => return Err(AuthError::Expired),
                    "access_denied" => return Err(AuthError::AccessDenied),
                    "invalid_grant" => return Err(AuthError::InvalidGrant),
                    _ => {
                        return Err(AuthError::OAuth {
                            error: e.error,
                            description: e.error_description,
                        });
                    }
                },
                Err(e) => tracing::warn!(error = %e, "device flow poll failed; retrying"),
            }
        }
    }

    /// A bearer token for the tunnel, refreshing it first if it is within
    /// [`STALE_BEFORE`] of expiry. Concurrent callers share one refresh.
    pub async fn access_token(&self) -> Result<String, AccessError> {
        self.token_task(false).await
    }

    /// Runs the token lookup in its own task: a caller that gives up (ws-mixer
    /// bounds the provider by its connect timeout) must not abort a refresh
    /// after the server has rotated the single-use refresh token.
    async fn token_task(&self, from_provider: bool) -> Result<String, AccessError> {
        let this = self.clone();
        tokio::spawn(async move { this.token_locked(from_provider).await })
            .await
            .map_err(|e| AccessError::Unavailable(format!("token task failed: {e}")))?
    }

    async fn token_locked(&self, from_provider: bool) -> Result<String, AccessError> {
        let mut creds = self.inner.creds.lock().await;
        self.ensure_loaded(&mut creds)
            .await
            .map_err(|e| AccessError::Unavailable(e.to_string()))?;
        self.save_pending(&mut creds).await;
        let tokens = match &creds.cache {
            Cache::Loaded(Some(StoredCredentials::Pat { token, .. })) => return Ok(token.clone()),
            Cache::Loaded(Some(StoredCredentials::Oauth(t))) => t.clone(),
            _ => return Err(AccessError::SignedOut),
        };
        let fresh = now_secs() + STALE_BEFORE.as_secs() < tokens.expires_at;
        let rejected = from_provider
            && creds
                .handed_out
                .is_some_and(|t| t.elapsed() < FORCE_REFRESH_WINDOW);
        if fresh && !rejected {
            if from_provider {
                creds.handed_out = Some(Instant::now());
            }
            return Ok(tokens.access_token);
        }
        if rejected {
            tracing::info!("token provider called again right away; forcing a refresh");
        }
        let result = match self.refresh(&mut creds, &tokens).await {
            // A forced refresh is best-effort while the cached token is valid.
            Err(AccessError::Unavailable(e)) if fresh => {
                tracing::warn!(error = %e, "forced refresh failed; reusing the cached token");
                Ok(tokens.access_token)
            }
            other => other,
        };
        if from_provider && result.is_ok() {
            creds.handed_out = Some(Instant::now());
        }
        result
    }

    async fn refresh(
        &self,
        creds: &mut Creds,
        tokens: &OAuthTokens,
    ) -> Result<String, AccessError> {
        let oidc = self
            .discover()
            .await
            .map_err(|e| AccessError::Unavailable(e.to_string()))?;
        let outcome = self
            .token_request(
                &oidc.token_endpoint,
                &[
                    ("grant_type", "refresh_token"),
                    ("refresh_token", &tokens.refresh_token),
                    ("client_id", &self.inner.cfg.client_id),
                ],
            )
            .await
            .map_err(|e| AccessError::Unavailable(e.to_string()))?;
        match outcome {
            TokenOutcome::Ok(t) => {
                let fresh = self
                    .tokens_from_response(t, Some(tokens))
                    .map_err(|e| AccessError::Unavailable(e.to_string()))?;
                let access = fresh.access_token.clone();
                self.persist(creds, Some(StoredCredentials::Oauth(fresh)))
                    .await
                    .map_err(|e| AccessError::Unavailable(e.to_string()))?;
                Ok(access)
            }
            TokenOutcome::OAuth(e) if e.error == "invalid_grant" => {
                tracing::info!("refresh token rejected; signing out");
                if let Err(err) = self.persist(creds, None).await {
                    // The refresh token is dead either way: forget it here.
                    tracing::warn!(error = %err, "could not clear stored credentials");
                    self.publish(None);
                    creds.cache = Cache::Loaded(None);
                    creds.unsaved = false;
                }
                Err(AccessError::SignedOut)
            }
            TokenOutcome::OAuth(e) => Err(AccessError::Unavailable(format!(
                "refresh failed: {}",
                e.error
            ))),
        }
    }

    /// Signs in with a pasted personal access token, sent verbatim as the bearer.
    pub async fn use_pat(&self, token: &str) -> Result<AuthStatus, AuthError> {
        let token = token.trim();
        if !valid_pat_shape(token) {
            return Err(AuthError::InvalidPat);
        }
        let mut creds = self.inner.creds.lock().await;
        self.persist(
            &mut creds,
            Some(StoredCredentials::Pat {
                token: token.to_owned(),
                issuer: self.inner.cfg.issuer.clone(),
            }),
        )
        .await?;
        Ok(self.status())
    }

    /// Forgets the credentials. Ends the OIDC session best-effort first.
    pub async fn logout(&self) -> Result<(), AuthError> {
        let mut creds = self.inner.creds.lock().await;
        let _ = self.ensure_loaded(&mut creds).await;
        if let Cache::Loaded(Some(StoredCredentials::Oauth(t))) = &creds.cache
            && let Ok(oidc) = self.discover().await
            && let Some(end) = oidc.end_session_endpoint
        {
            let res = self
                .inner
                .http
                .post(&end)
                .timeout(Duration::from_secs(5))
                .form(&[
                    ("client_id", self.inner.cfg.client_id.as_str()),
                    ("refresh_token", t.refresh_token.as_str()),
                ])
                .send()
                .await;
            if let Err(e) = res {
                tracing::warn!(error = %e, "end_session call failed");
            }
        }
        self.persist(&mut creds, None).await
    }

    /// A ws-mixer token provider backed by this manager.
    pub fn token(&self) -> Token {
        Token::Provider(Arc::new(AuthTokenProvider(self.clone())))
    }

    /// Whether this call read the store.
    async fn ensure_loaded(&self, creds: &mut Creds) -> Result<bool, AuthError> {
        if let Cache::Loaded(_) = creds.cache {
            return Ok(false);
        }
        let store = self.inner.store.clone();
        let account = self.inner.account.clone();
        let raw = blocking(move || store.load(&account)).await?;
        let loaded = match raw {
            None => None,
            Some(s) => match serde_json::from_str::<StoredCredentials>(&s) {
                Ok(c) => Some(c),
                Err(e) => {
                    tracing::warn!(error = %e, "ignoring unreadable stored credentials");
                    None
                }
            },
        };
        self.publish(loaded.as_ref());
        creds.cache = Cache::Loaded(loaded);
        Ok(true)
    }

    /// New credentials take effect in memory at once and are saved
    /// best-effort; a failed save is retried on the next token lookup. Only
    /// forgetting them (`None`) fails when the store does.
    async fn persist(
        &self,
        creds: &mut Creds,
        new: Option<StoredCredentials>,
    ) -> Result<(), AuthError> {
        creds.handed_out = None;
        match new {
            Some(c) => {
                self.publish(Some(&c));
                creds.cache = Cache::Loaded(Some(c));
                creds.unsaved = true;
                self.save_pending(creds).await;
            }
            None => {
                let store = self.inner.store.clone();
                let account = self.inner.account.clone();
                blocking(move || store.delete(&account)).await?;
                self.publish(None);
                creds.cache = Cache::Loaded(None);
                creds.unsaved = false;
            }
        }
        Ok(())
    }

    async fn save_pending(&self, creds: &mut Creds) {
        if !creds.unsaved {
            return;
        }
        let Cache::Loaded(Some(c)) = &creds.cache else {
            creds.unsaved = false;
            return;
        };
        let json = serde_json::to_string(c).expect("credentials serialise");
        let store = self.inner.store.clone();
        let account = self.inner.account.clone();
        match blocking(move || store.save(&account, &json)).await {
            Ok(()) => creds.unsaved = false,
            Err(e) => tracing::warn!(
                error = %e,
                "could not save credentials; keeping them in memory and retrying later"
            ),
        }
    }

    fn publish(&self, creds: Option<&StoredCredentials>) {
        let status = match creds {
            None => AuthStatus::SignedOut,
            Some(StoredCredentials::Pat { .. }) => AuthStatus::SignedIn {
                method: AuthMethod::AccessToken,
                account: None,
            },
            Some(StoredCredentials::Oauth(t)) => AuthStatus::SignedIn {
                method: AuthMethod::Browser,
                account: t
                    .email
                    .clone()
                    .or_else(|| t.preferred_username.clone())
                    .or_else(|| (!t.sub.is_empty()).then(|| t.sub.clone())),
            },
        };
        self.inner.status.send_if_modified(|s| {
            let changed = *s != status;
            *s = status;
            changed
        });
    }

    async fn token_request(
        &self,
        endpoint: &str,
        form: &[(&str, &str)],
    ) -> Result<TokenOutcome, AuthError> {
        let resp = self
            .inner
            .http
            .post(endpoint)
            .timeout(TOKEN_REQUEST_TIMEOUT)
            .form(form)
            .send()
            .await?;
        let status = resp.status();
        let body = resp.bytes().await?;
        if status.is_success() {
            return serde_json::from_slice(&body)
                .map(TokenOutcome::Ok)
                .map_err(|e| AuthError::Protocol(format!("token response: {e}")));
        }
        match serde_json::from_slice::<OAuthErrorBody>(&body) {
            Ok(e) => Ok(TokenOutcome::OAuth(e)),
            Err(_) => Err(AuthError::Protocol(format!(
                "token endpoint: HTTP {status}"
            ))),
        }
    }

    fn tokens_from_response(
        &self,
        t: TokenResponse,
        previous: Option<&OAuthTokens>,
    ) -> Result<OAuthTokens, AuthError> {
        let refresh_token = t
            .refresh_token
            .or_else(|| previous.map(|p| p.refresh_token.clone()))
            .ok_or_else(|| AuthError::Protocol("no refresh_token in token response".into()))?;
        let claims = t
            .id_token
            .as_deref()
            .and_then(jwt_claims)
            .or_else(|| jwt_claims(&t.access_token))
            .unwrap_or_default();
        let keep = |new: Option<String>, old: Option<&Option<String>>| {
            new.or_else(|| old.cloned().flatten())
        };
        Ok(OAuthTokens {
            expires_at: now_secs() + t.expires_in.unwrap_or(300),
            sub: claims
                .sub
                .or_else(|| previous.map(|p| p.sub.clone()))
                .unwrap_or_default(),
            email: keep(claims.email, previous.map(|p| &p.email)),
            preferred_username: keep(
                claims.preferred_username,
                previous.map(|p| &p.preferred_username),
            ),
            access_token: t.access_token,
            refresh_token,
            issuer: self.inner.cfg.issuer.clone(),
            client_id: self.inner.cfg.client_id.clone(),
        })
    }
}

/// Maps [`AccessError`] onto ws-mixer's retry semantics.
struct AuthTokenProvider(AuthManager);

impl TokenProvider for AuthTokenProvider {
    fn token(&self) -> Pin<Box<dyn Future<Output = Result<String, TokenError>> + Send + '_>> {
        Box::pin(async move {
            match self.0.token_task(true).await {
                Ok(t) => Ok(t),
                Err(e @ AccessError::SignedOut) => Err(TokenError::fatal(e)),
                Err(e @ AccessError::Unavailable(_)) => Err(TokenError::unavailable(e)),
            }
        })
    }
}

/// The tunnel's local PAT check: `mcpwarp_pat_<12-char id>_<secret>`, at most
/// 200 bytes.
pub fn valid_pat_shape(token: &str) -> bool {
    if token.len() > PAT_MAX_LEN {
        return false;
    }
    let Some(rest) = token.strip_prefix(PAT_PREFIX) else {
        return false;
    };
    rest.len() > PAT_ID_LEN + 1
        && rest.as_bytes()[PAT_ID_LEN] == b'_'
        && rest.is_char_boundary(PAT_ID_LEN)
        && !token.chars().any(char::is_whitespace)
}

fn oauth_error(status: reqwest::StatusCode, body: &[u8]) -> AuthError {
    match serde_json::from_slice::<OAuthErrorBody>(body) {
        Ok(e) => AuthError::OAuth {
            error: e.error,
            description: e.error_description,
        },
        Err(_) => AuthError::Protocol(format!("HTTP {status}")),
    }
}

/// Unverified JWT payload, for display only.
fn jwt_claims(jwt: &str) -> Option<Claims> {
    let payload = jwt.split('.').nth(1)?;
    let bytes = URL_SAFE_NO_PAD.decode(payload.trim_end_matches('=')).ok()?;
    serde_json::from_slice(&bytes).ok()
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or_default()
}

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, StoreError> + Send + 'static,
) -> Result<T, StoreError> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| StoreError(format!("store task failed: {e}")))?
}

#[cfg(test)]
mod tests;
