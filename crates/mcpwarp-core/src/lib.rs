//! mcpwarp desktop core: auth, tunnel engine, request relay and local
//! config. No Tauri dependency; the app layer is glue around this crate.

pub mod auth;
pub mod config;
pub mod engine;
pub mod logs;
pub mod probe;
pub mod processes;
pub mod relay;
pub mod settings;
mod tls;

pub use mcpwarp_proto as proto;
