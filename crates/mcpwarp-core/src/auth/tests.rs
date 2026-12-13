use super::*;
use serde_json::json;
use wiremock::matchers::{body_string_contains, method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const REALM: &str = "/realms/test";

fn jwt(claims: serde_json::Value) -> String {
    format!(
        "eyJhbGciOiJub25lIn0.{}.sig",
        URL_SAFE_NO_PAD.encode(claims.to_string())
    )
}

async fn setup() -> (MockServer, AuthManager, Arc<MemoryStore>) {
    let server = MockServer::start().await;
    let issuer = format!("{}{REALM}", server.uri());
    Mock::given(method("GET"))
        .and(path(format!("{REALM}/.well-known/openid-configuration")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "issuer": issuer,
            "device_authorization_endpoint": format!("{issuer}/device"),
            "token_endpoint": format!("{issuer}/token"),
            "end_session_endpoint": format!("{issuer}/logout"),
        })))
        .mount(&server)
        .await;
    let store = Arc::new(MemoryStore::new());
    let mgr = AuthManager::with_http(
        AuthConfig {
            issuer,
            client_id: "mcpwarp-cli".into(),
            interval_unit: Duration::from_millis(5),
        },
        store.clone(),
        crate::tls::http_client().unwrap(),
    );
    (server, mgr, store)
}

fn token_ok(access: &str, refresh: &str, expires_in: u64) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_in": expires_in,
        "token_type": "Bearer",
    }))
}

fn oauth_err(code: &str) -> ResponseTemplate {
    ResponseTemplate::new(400).set_body_json(json!({"error": code}))
}

async fn mount_device(server: &MockServer) {
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/device")))
        .and(body_string_contains("client_id=mcpwarp-cli"))
        .and(body_string_contains("code_challenge_method=S256"))
        .and(body_string_contains("scope=openid+offline_access"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "dev-code",
            "user_code": "ABCD-EFGH",
            "verification_uri": "https://auth.example/device",
            "verification_uri_complete": "https://auth.example/device?user_code=ABCD-EFGH",
            "expires_in": 600,
            "interval": 1,
        })))
        .mount(server)
        .await;
}

/// Seeds an entry in the older format that also stored the access token.
fn seed(store: &dyn CredentialStore, mgr: &AuthManager, creds: &StoredCredentials) {
    let mut v = serde_json::to_value(creds).unwrap();
    if let StoredCredentials::Oauth(t) = creds {
        v["access_token"] = json!(t.access_token);
        v["expires_at"] = json!(t.expires_at);
    }
    store
        .save(&account_for_issuer(&mgr.config().issuer), &v.to_string())
        .unwrap();
}

fn saved(store: &dyn CredentialStore, mgr: &AuthManager) -> Option<serde_json::Value> {
    store
        .load(&account_for_issuer(&mgr.config().issuer))
        .unwrap()
        .map(|s| serde_json::from_str(&s).unwrap())
}

/// A store whose writes, or reads, can be made to fail.
#[derive(Default)]
struct FlakyStore {
    inner: MemoryStore,
    fail: std::sync::atomic::AtomicBool,
    fail_loads: std::sync::atomic::AtomicBool,
}

impl FlakyStore {
    fn set_failing(&self, fail: bool) {
        self.fail.store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn set_failing_loads(&self, fail: bool) {
        self.fail_loads
            .store(fail, std::sync::atomic::Ordering::SeqCst);
    }

    fn check(&self) -> Result<(), StoreError> {
        if self.fail.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError("keychain locked".into()));
        }
        Ok(())
    }
}

impl CredentialStore for FlakyStore {
    fn load(&self, account: &str) -> Result<Option<String>, StoreError> {
        if self.fail_loads.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(StoreError("keychain locked".into()));
        }
        self.inner.load(account)
    }

    fn save(&self, account: &str, secret: &str) -> Result<(), StoreError> {
        self.check()?;
        self.inner.save(account, secret)
    }

    fn delete(&self, account: &str) -> Result<(), StoreError> {
        self.check()?;
        self.inner.delete(account)
    }
}

async fn setup_flaky() -> (MockServer, AuthManager, Arc<FlakyStore>) {
    let (server, mgr, _) = setup().await;
    let store = Arc::new(FlakyStore::default());
    let mgr = AuthManager::with_http(
        mgr.config().clone(),
        store.clone(),
        crate::tls::http_client().unwrap(),
    );
    (server, mgr, store)
}

fn provider(mgr: &AuthManager) -> Arc<dyn TokenProvider> {
    let Token::Provider(p) = mgr.token() else {
        panic!()
    };
    p
}

fn oauth_creds(mgr: &AuthManager, expires_at: u64) -> StoredCredentials {
    StoredCredentials::Oauth(OAuthTokens {
        access_token: "old-access".into(),
        refresh_token: "old-refresh".into(),
        expires_at,
        sub: "user-1".into(),
        email: Some("a@example.com".into()),
        preferred_username: None,
        issuer: mgr.config().issuer.clone(),
        client_id: "mcpwarp-cli".into(),
    })
}

#[tokio::test]
async fn discovery_requires_endpoints() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({"token_endpoint": "x"})))
        .mount(&server)
        .await;
    let mgr = AuthManager::with_http(
        AuthConfig {
            issuer: server.uri(),
            client_id: "c".into(),
            interval_unit: Duration::from_millis(1),
        },
        Arc::new(MemoryStore::new()),
        crate::tls::http_client().unwrap(),
    );
    assert!(matches!(mgr.discover().await, Err(AuthError::Discovery(_))));
}

#[tokio::test]
async fn device_flow_pending_slow_down_then_success() {
    let (server, mgr, store) = setup().await;
    mount_device(&server).await;
    let grant = "grant_type=urn%3Aietf%3Aparams%3Aoauth%3Agrant-type%3Adevice_code";
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains(grant))
        .and(body_string_contains("code_verifier="))
        .respond_with(oauth_err("authorization_pending"))
        .up_to_n_times(1)
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(oauth_err("slow_down"))
        .up_to_n_times(1)
        .with_priority(2)
        .mount(&server)
        .await;
    let access = jwt(json!({"sub": "user-1", "email": "a@example.com"}));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(token_ok(&access, "r1", 300))
        .with_priority(3)
        .mount(&server)
        .await;

    let flow = mgr.begin_device_flow().await.unwrap();
    assert_eq!(flow.user_code, "ABCD-EFGH");
    assert_eq!(
        flow.verification_url(),
        "https://auth.example/device?user_code=ABCD-EFGH"
    );
    let started = Instant::now();
    let status = mgr.complete_device_flow(flow).await.unwrap();
    // 1 + 1 + (1 + 5) units after slow_down.
    assert!(started.elapsed() >= Duration::from_millis(5 * 8));
    assert_eq!(
        status,
        AuthStatus::SignedIn {
            method: AuthMethod::Browser,
            account: Some("a@example.com".into())
        }
    );
    assert_eq!(store.len(), 1);
    assert_eq!(mgr.access_token().await.unwrap(), access);

    // The verifier sent while polling matches the challenge sent at start.
    let reqs = server.received_requests().await.unwrap();
    let form = |needle: &str| -> String {
        reqs.iter()
            .find_map(|r| {
                let body = String::from_utf8_lossy(&r.body).to_string();
                body.split('&')
                    .find_map(|kv| kv.strip_prefix(needle).map(str::to_owned))
            })
            .unwrap()
    };
    assert_eq!(
        pkce::challenge_for(&form("code_verifier=")),
        form("code_challenge=")
    );
}

#[tokio::test]
async fn device_flow_terminal_errors() {
    for (code, check) in [
        ("expired_token", "expired"),
        ("access_denied", "denied"),
        ("invalid_grant", "invalid_grant"),
        ("unsupported_grant_type", "other"),
    ] {
        let (server, mgr, store) = setup().await;
        mount_device(&server).await;
        Mock::given(method("POST"))
            .and(path(format!("{REALM}/token")))
            .respond_with(oauth_err(code))
            .mount(&server)
            .await;
        let flow = mgr.begin_device_flow().await.unwrap();
        let err = mgr.complete_device_flow(flow).await.unwrap_err();
        let ok = match check {
            "expired" => matches!(err, AuthError::Expired),
            "denied" => matches!(err, AuthError::AccessDenied),
            "invalid_grant" => matches!(err, AuthError::InvalidGrant),
            _ => matches!(err, AuthError::OAuth { .. }),
        };
        assert!(ok, "{code}: {err:?}");
        assert!(store.is_empty());
        assert_eq!(mgr.status(), AuthStatus::SignedOut);
    }
}

#[tokio::test]
async fn device_flow_gives_up_at_expiry() {
    let (server, mgr, _) = setup().await;
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/device")))
        .respond_with(ResponseTemplate::new(200).set_body_json(json!({
            "device_code": "d", "user_code": "U", "verification_uri": "https://x",
            "expires_in": 0,
        })))
        .mount(&server)
        .await;
    let flow = mgr.begin_device_flow().await.unwrap();
    assert!(matches!(
        mgr.complete_device_flow(flow).await,
        Err(AuthError::Expired)
    ));
}

#[tokio::test]
async fn fresh_token_is_not_refreshed() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 3600));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(token_ok("new", "r2", 300))
        .expect(0)
        .mount(&server)
        .await;
    assert_eq!(mgr.access_token().await.unwrap(), "old-access");
    assert!(matches!(mgr.status(), AuthStatus::SignedIn { .. }));
}

#[tokio::test]
async fn stale_token_refreshes_once_for_concurrent_callers() {
    let (server, mgr, store) = setup().await;
    // Inside the 60 s staleness window.
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 30));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains("grant_type=refresh_token"))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(
            token_ok("new-access", "new-refresh", 300).set_delay(Duration::from_millis(50)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let calls = (0..8).map(|_| {
        let m = mgr.clone();
        tokio::spawn(async move { m.access_token().await })
    });
    for c in calls {
        assert_eq!(c.await.unwrap().unwrap(), "new-access");
    }
    let raw = saved(&*store, &mgr).unwrap();
    // Only the refresh token and metadata are persisted.
    assert!(raw.get("access_token").is_none(), "{raw}");
    assert!(raw.get("expires_at").is_none(), "{raw}");
    let StoredCredentials::Oauth(t) = serde_json::from_value(raw).unwrap() else {
        panic!()
    };
    assert_eq!(t.refresh_token, "new-refresh");
    // Claims survive a refresh whose token carries none.
    assert_eq!(t.email.as_deref(), Some("a@example.com"));
    assert_eq!(t.sub, "user-1");
}

#[tokio::test]
async fn loaded_entry_without_access_token_refreshes_on_first_use() {
    let (server, mgr, store) = setup().await;
    let StoredCredentials::Oauth(mut t) = oauth_creds(&mgr, now_secs() + 3600) else {
        panic!()
    };
    t.access_token.clear();
    t.expires_at = 0;
    store
        .save(
            &account_for_issuer(&mgr.config().issuer),
            &serde_json::to_string(&StoredCredentials::Oauth(t)).unwrap(),
        )
        .unwrap();
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(token_ok("new-access", "new-refresh", 300))
        .expect(1)
        .mount(&server)
        .await;
    assert!(matches!(
        mgr.init().await.unwrap(),
        AuthStatus::SignedIn { .. }
    ));
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");
}

#[tokio::test]
async fn provider_cancelled_mid_refresh_keeps_rotated_token() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 30));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(
            token_ok("new-access", "new-refresh", 300).set_delay(Duration::from_millis(300)),
        )
        .expect(1)
        .mount(&server)
        .await;
    let p = provider(&mgr);
    // The caller gives up while the token endpoint is still answering.
    assert!(
        tokio::time::timeout(Duration::from_millis(50), p.token())
            .await
            .is_err()
    );
    tokio::time::timeout(Duration::from_secs(5), async {
        while saved(&*store, &mgr).unwrap()["refresh_token"] != "new-refresh" {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the rotated refresh token was saved");
    // Served from memory; the spent refresh token is never sent again.
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");
}

#[tokio::test]
async fn store_failure_after_refresh_keeps_new_token_in_memory() {
    let (server, mgr, store) = setup_flaky().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 30));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(token_ok("new-access", "new-refresh", 300))
        .expect(1)
        .mount(&server)
        .await;
    store.set_failing(true);
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");
    assert!(matches!(mgr.status(), AuthStatus::SignedIn { .. }));
    assert_eq!(
        saved(&*store, &mgr).unwrap()["refresh_token"],
        "old-refresh"
    );
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");

    // The next lookup retries the save once the store works again.
    store.set_failing(false);
    assert_eq!(mgr.access_token().await.unwrap(), "new-access");
    assert_eq!(
        saved(&*store, &mgr).unwrap()["refresh_token"],
        "new-refresh"
    );
}

#[tokio::test]
async fn store_failure_after_device_flow_still_signs_in() {
    let (server, mgr, store) = setup_flaky().await;
    mount_device(&server).await;
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(token_ok("access", "r1", 300))
        .mount(&server)
        .await;
    store.set_failing(true);
    let flow = mgr.begin_device_flow().await.unwrap();
    let status = mgr.complete_device_flow(flow).await.unwrap();
    assert!(matches!(status, AuthStatus::SignedIn { .. }));
    assert_eq!(mgr.access_token().await.unwrap(), "access");
    assert!(saved(&*store, &mgr).is_none());

    // Logout refuses when the store cannot forget the credentials.
    assert!(matches!(mgr.logout().await, Err(AuthError::Store(_))));
    assert!(matches!(mgr.status(), AuthStatus::SignedIn { .. }));
}

#[tokio::test]
async fn provider_forces_refresh_when_called_again_right_away() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 3600));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(token_ok("new-access", "new-refresh", 300))
        .expect(1)
        .mount(&server)
        .await;
    // Plain lookups never force a refresh.
    assert_eq!(mgr.access_token().await.unwrap(), "old-access");
    assert_eq!(mgr.access_token().await.unwrap(), "old-access");
    let p = provider(&mgr);
    assert_eq!(p.token().await.unwrap(), "old-access");
    // ws-mixer asks again at once after the tunnel answered 401.
    assert_eq!(p.token().await.unwrap(), "new-access");
    assert_eq!(
        saved(&*store, &mgr).unwrap()["refresh_token"],
        "new-refresh"
    );
}

#[tokio::test]
async fn forced_refresh_failure_reuses_valid_token() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 3600));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    let p = provider(&mgr);
    assert_eq!(p.token().await.unwrap(), "old-access");
    assert_eq!(p.token().await.unwrap(), "old-access");
}

#[tokio::test]
async fn refresh_invalid_grant_signs_out() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, 0));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(oauth_err("invalid_grant"))
        .mount(&server)
        .await;
    let mut rx = mgr.subscribe();
    assert!(matches!(
        mgr.access_token().await,
        Err(AccessError::SignedOut)
    ));
    assert!(store.is_empty());
    assert_eq!(*rx.borrow_and_update(), AuthStatus::SignedOut);
    // The provider reports it as fatal.
    let Token::Provider(p) = mgr.token() else {
        panic!()
    };
    assert!(matches!(p.token().await, Err(TokenError::Fatal(_))));
}

#[tokio::test]
async fn refresh_server_error_is_transient() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, 0));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/token")))
        .respond_with(ResponseTemplate::new(503))
        .mount(&server)
        .await;
    assert!(matches!(
        mgr.access_token().await,
        Err(AccessError::Unavailable(_))
    ));
    assert_eq!(store.len(), 1);
    let Token::Provider(p) = mgr.token() else {
        panic!()
    };
    assert!(matches!(p.token().await, Err(TokenError::Unavailable(_))));
}

#[tokio::test]
async fn unreachable_issuer_is_transient() {
    let port = crate::processes::web::free_port().unwrap();
    let mgr = AuthManager::with_http(
        AuthConfig {
            issuer: format!("http://127.0.0.1:{port}/realms/x"),
            client_id: "c".into(),
            interval_unit: Duration::from_millis(1),
        },
        Arc::new(MemoryStore::new()),
        crate::tls::http_client().unwrap(),
    );
    assert!(matches!(
        mgr.access_token().await,
        Err(AccessError::SignedOut)
    ));
    let store = Arc::new(MemoryStore::new());
    let mgr = AuthManager::with_http(
        mgr.config().clone(),
        store.clone(),
        crate::tls::http_client().unwrap(),
    );
    seed(&*store, &mgr, &oauth_creds(&mgr, 0));
    assert!(matches!(
        mgr.access_token().await,
        Err(AccessError::Unavailable(_))
    ));
}

#[tokio::test]
async fn signed_out_provider_is_fatal() {
    let (_server, mgr, _) = setup().await;
    assert_eq!(mgr.init().await.unwrap(), AuthStatus::SignedOut);
    let Token::Provider(p) = mgr.token() else {
        panic!()
    };
    assert!(matches!(p.token().await, Err(TokenError::Fatal(_))));
}

#[tokio::test]
async fn pat_sign_in_and_logout() {
    let (server, mgr, store) = setup().await;
    assert!(matches!(
        mgr.use_pat("not-a-token").await,
        Err(AuthError::InvalidPat)
    ));
    let pat = format!("mcpwarp_pat_abc123def456_{}", "s".repeat(43));
    let status = mgr.use_pat(&format!("  {pat}\n")).await.unwrap();
    assert_eq!(
        status,
        AuthStatus::SignedIn {
            method: AuthMethod::AccessToken,
            account: None
        }
    );
    assert_eq!(mgr.access_token().await.unwrap(), pat);
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/logout")))
        .respond_with(ResponseTemplate::new(204))
        .expect(0)
        .mount(&server)
        .await;
    mgr.logout().await.unwrap();
    assert!(store.is_empty());
    assert_eq!(mgr.status(), AuthStatus::SignedOut);
}

fn stored_pat(mgr: &AuthManager) -> StoredCredentials {
    StoredCredentials::Pat {
        token: format!("mcpwarp_pat_abc123def456_{}", "s".repeat(43)),
        issuer: mgr.config().issuer.clone(),
    }
}

#[tokio::test]
async fn load_reports_only_the_read_that_succeeds() {
    let (_server, mgr, store) = setup_flaky().await;
    seed(&*store, &mgr, &stored_pat(&mgr));
    store.set_failing_loads(true);
    assert!(matches!(mgr.load().await, Err(AuthError::Store(_))));
    assert_eq!(mgr.status(), AuthStatus::SignedOut);
    store.set_failing_loads(false);
    assert!(matches!(
        mgr.load().await.unwrap(),
        Some(AuthStatus::SignedIn { .. })
    ));
    assert_eq!(mgr.load().await.unwrap(), None);
    assert!(matches!(
        mgr.init().await.unwrap(),
        AuthStatus::SignedIn { .. }
    ));
    assert_eq!(mgr.load().await.unwrap(), None);
}

#[tokio::test]
async fn load_after_init_or_given_credentials_reports_nothing() {
    let (_server, mgr, store) = setup_flaky().await;
    seed(&*store, &mgr, &stored_pat(&mgr));
    assert!(matches!(
        mgr.init().await.unwrap(),
        AuthStatus::SignedIn { .. }
    ));
    assert_eq!(mgr.load().await.unwrap(), None);

    // Credentials given after a failed read are never read over.
    let (_server, mgr, store) = setup_flaky().await;
    store.set_failing_loads(true);
    assert!(mgr.load().await.is_err());
    let StoredCredentials::Pat { token, .. } = stored_pat(&mgr) else {
        panic!()
    };
    mgr.use_pat(&token).await.unwrap();
    assert_eq!(mgr.load().await.unwrap(), None);

    // So is a sign-out.
    let (_server, mgr, store) = setup_flaky().await;
    seed(&*store, &mgr, &stored_pat(&mgr));
    mgr.logout().await.unwrap();
    assert_eq!(mgr.load().await.unwrap(), None);
    assert_eq!(mgr.status(), AuthStatus::SignedOut);
}

#[tokio::test]
async fn load_of_an_empty_store_reports_signed_out() {
    let (_server, mgr, _) = setup().await;
    assert_eq!(mgr.load().await.unwrap(), Some(AuthStatus::SignedOut));
    assert_eq!(mgr.load().await.unwrap(), None);
}

#[tokio::test]
async fn concurrent_loads_report_once() {
    let (_server, mgr, store) = setup().await;
    seed(&*store, &mgr, &stored_pat(&mgr));
    let (a, b) = tokio::join!(mgr.load(), mgr.load());
    let reported = [a.unwrap(), b.unwrap()];
    assert_eq!(reported.iter().filter(|s| s.is_some()).count(), 1);
    assert!(
        reported
            .iter()
            .flatten()
            .all(|s| matches!(s, AuthStatus::SignedIn { .. }))
    );
}

#[tokio::test]
async fn load_after_a_provider_read_reports_nothing() {
    let (_server, mgr, store) = setup().await;
    seed(&*store, &mgr, &stored_pat(&mgr));
    provider(&mgr).token().await.unwrap();
    assert_eq!(mgr.load().await.unwrap(), None);
    assert!(matches!(mgr.status(), AuthStatus::SignedIn { .. }));
}

#[tokio::test]
async fn oauth_logout_ends_session() {
    let (server, mgr, store) = setup().await;
    seed(&*store, &mgr, &oauth_creds(&mgr, now_secs() + 3600));
    Mock::given(method("POST"))
        .and(path(format!("{REALM}/logout")))
        .and(body_string_contains("refresh_token=old-refresh"))
        .respond_with(ResponseTemplate::new(204))
        .expect(1)
        .mount(&server)
        .await;
    mgr.logout().await.unwrap();
    assert!(store.is_empty());
    assert!(matches!(
        mgr.access_token().await,
        Err(AccessError::SignedOut)
    ));
}

#[test]
fn pat_shape() {
    assert!(valid_pat_shape("mcpwarp_pat_abc123def456_supersecret"));
    assert!(valid_pat_shape(&format!(
        "mcpwarp_pat_abc123def456_{}",
        "x".repeat(43)
    )));
    assert!(!valid_pat_shape("mcpwarp_pat_abc123def456_"));
    assert!(!valid_pat_shape("mcpwarp_pat_short_secret"));
    assert!(!valid_pat_shape("pat_abc123def456_secret"));
    assert!(!valid_pat_shape(&format!(
        "mcpwarp_pat_abc123def456_{}",
        "x".repeat(200)
    )));
}

#[test]
fn debug_redacts_secrets() {
    let pat = StoredCredentials::Pat {
        token: "mcpwarp_pat_abc123def456_topsecret".into(),
        issuer: "https://auth.example".into(),
    };
    let s = format!("{pat:?}");
    assert!(
        !s.contains("topsecret") && s.contains("auth.example"),
        "{s}"
    );
    let oauth = StoredCredentials::Oauth(OAuthTokens {
        access_token: "acc-secret".into(),
        refresh_token: "ref-secret".into(),
        expires_at: 1,
        sub: "u".into(),
        email: None,
        preferred_username: None,
        issuer: "i".into(),
        client_id: "c".into(),
    });
    let s = format!("{oauth:?}");
    assert!(!s.contains("secret"), "{s}");
}

#[test]
fn claims_from_jwt() {
    let c = jwt_claims(&jwt(json!({"sub":"s","preferred_username":"bob"}))).unwrap();
    assert_eq!(c.sub.as_deref(), Some("s"));
    assert_eq!(c.preferred_username.as_deref(), Some("bob"));
    assert!(jwt_claims("opaque").is_none());
}

#[test]
fn account_is_issuer_hash() {
    let a = account_for_issuer("https://auth.mcpwarp.io/realms/mcpwarp");
    assert_eq!(a.len(), 64);
    assert_ne!(
        a,
        account_for_issuer("https://auth.dev.mcpwarp.io/realms/mcpwarp")
    );
}
