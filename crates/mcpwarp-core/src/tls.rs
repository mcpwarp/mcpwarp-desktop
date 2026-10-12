//! The rustls config shared by every HTTPS client in this crate: ring as the
//! crypto provider (never aws-lc-rs) and the OS trust store, like ws-mixer.

use std::sync::Arc;

use rustls_platform_verifier::BuilderVerifierExt;

pub(crate) fn client_config() -> Result<rustls::ClientConfig, rustls::Error> {
    Ok(rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_platform_verifier()?
    .with_no_client_auth())
}

/// A reqwest client on [`client_config`].
pub(crate) fn http_client() -> Result<reqwest::Client, reqwest::Error> {
    build(reqwest::Client::builder())
}

/// For loopback endpoints (the bridge): never through the user's proxy.
pub(crate) fn loopback_client() -> Result<reqwest::Client, reqwest::Error> {
    build(reqwest::Client::builder().no_proxy())
}

fn build(builder: reqwest::ClientBuilder) -> Result<reqwest::Client, reqwest::Error> {
    let builder = builder
        .user_agent(concat!("mcpwarp-desktop/", env!("CARGO_PKG_VERSION")))
        .connect_timeout(std::time::Duration::from_secs(10))
        .timeout(std::time::Duration::from_secs(30));
    match client_config() {
        Ok(cfg) => builder.tls_backend_preconfigured(cfg).build(),
        Err(e) => {
            tracing::error!(error = %e, "TLS setup failed; HTTPS requests will fail");
            builder.build()
        }
    }
}
