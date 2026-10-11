//! The seam between the engine and ws-mixer, so the state machine can be
//! driven by synthetic events in tests.

use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use serde_json::{Value, json};
use ws_mixer::{Client, Event, Events, SendAppError, Token};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// The sending side of a tunnel client.
pub trait AppSender: Send + Sync + 'static {
    fn send_app(&self, body: Value) -> BoxFuture<'_, Result<(), SendAppError>>;
    /// Graceful close; returns once every connection has closed.
    fn close(&self) -> BoxFuture<'_, ()>;
    /// Immediate close with no drain: open streams fail at once. Returns
    /// once every connection has closed.
    fn close_now(&self, reason: &str) -> BoxFuture<'_, ()>;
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
}

impl EventSource for Events {
    fn recv(&mut self) -> BoxFuture<'_, Option<Event>> {
        Box::pin(Events::recv(self))
    }
}

/// The production connector: a ws-mixer client with the mcpwarp `hello.meta`.
pub struct WsMixerConnector {
    pub url: String,
    pub token: Token,
    pub app_version: String,
}

impl WsMixerConnector {
    pub fn hello_meta(&self) -> Value {
        json!({
            "client": "mcpwarp-desktop",
            "version": self.app_version,
            "os": std::env::consts::OS,
        })
    }
}

impl Connector for WsMixerConnector {
    fn connect(&self) -> Result<TunnelClient, String> {
        let (client, events) = Client::builder(&self.url)
            .token(self.token.clone())
            .hello_meta(self.hello_meta())
            .connect()
            .map_err(|e| e.to_string())?;
        Ok((Arc::new(client), Box::new(events)))
    }
}
