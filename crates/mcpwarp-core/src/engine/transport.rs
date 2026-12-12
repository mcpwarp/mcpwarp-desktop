//! The seam between the engine and ws-mixer, so the state machine can be
//! driven by synthetic events in tests.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::Value;
use ws_mixer::{Client, Event, Events, SendAppError, Token};
use ws_mixer_mcpwarp::{Agent, ConfigError, Identity};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Identifies mcpwarp desktop to the tunnel (`hello.meta.integration` and
/// `X-Mcpwarp-Integration`): one UUID for the product, the same on every
/// install and every version (MCPWARP.md §2.4). Never per install or user.
pub const INTEGRATION: &str = "1c5a98a4-37f7-4b64-b053-4af491005594";

/// The sending side of a tunnel client.
pub trait AppSender: Send + Sync + 'static {
    fn send_app(&self, body: Value) -> BoxFuture<'_, Result<(), SendAppError>>;
    /// Graceful close; returns once every connection has closed.
    fn close(&self) -> BoxFuture<'_, ()>;
    /// Immediate close with no drain: open streams fail at once. Returns
    /// once every connection has closed.
    fn close_now(&self, reason: &str) -> BoxFuture<'_, ()>;
    /// Take-over close (MCPWARP.md §3.3): `error{NO_ERROR}` and close 1000
    /// at once, no drain, nothing reconnects.
    fn close_immediate(&self, message: &str) -> BoxFuture<'_, ()>;
}

/// The event side of a tunnel client. Dropping it closes the client.
pub trait EventSource: Send + 'static {
    fn recv(&mut self) -> BoxFuture<'_, Option<Event>>;
}

/// A started tunnel client: its sending side and its event receiver.
pub type TunnelClient = (Arc<dyn AppSender>, Box<dyn EventSource>);

/// Creates tunnel clients.
pub trait Connector: Send + Sync + 'static {
    fn connect(&self) -> Result<TunnelClient, String>;
}

impl AppSender for Client {
    fn send_app(&self, body: Value) -> BoxFuture<'_, Result<(), SendAppError>> {
        Box::pin(Client::send_app(self, body))
    }

    fn close(&self) -> BoxFuture<'_, ()> {
        Box::pin(Client::close(self))
    }

    fn close_now(&self, reason: &str) -> BoxFuture<'_, ()> {
        Box::pin(Client::close_with(self, reason.to_owned()))
    }

    fn close_immediate(&self, message: &str) -> BoxFuture<'_, ()> {
        Box::pin(Client::close_immediate(self, message.to_owned()))
    }
}

impl EventSource for Events {
    fn recv(&mut self) -> BoxFuture<'_, Option<Event>> {
        Box::pin(Events::recv(self))
    }
}

/// The production connector: a ws-mixer client carrying the SDK identity.
pub struct WsMixerConnector {
    pub url: String,
    pub token: Token,
    pub app_version: String,
}

impl WsMixerConnector {
    /// `hello.meta` is the SDK's (`client: "sdk-rust"`); the product is
    /// [`INTEGRATION`] and `hello.agent.runtime`.
    pub fn identity(&self) -> Result<Identity, ConfigError> {
        Identity::new(
            INTEGRATION,
            &Agent {
                runtime: Some(format!("mcpwarp-desktop/{}", self.app_version)),
                os: None,
            },
        )
    }
}

impl Connector for WsMixerConnector {
    fn connect(&self) -> Result<TunnelClient, String> {
        let identity = self.identity().map_err(|e| e.to_string())?;
        let (client, events) = identity
            .apply(Client::builder(&self.url).token(self.token.clone()))
            .connect()
            .map_err(|e| e.to_string())?;
        Ok((Arc::new(client), Box::new(events)))
    }
}
