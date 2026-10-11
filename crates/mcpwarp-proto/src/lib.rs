//! The mcpwarp app envelope carried in ws-mixer `app` messages on stream 0.
//!
//! Every message is `{"mcpwarp":{"v":1,"op":"<op>", ...}}`. Field names and
//! optionality mirror the tunnel's Go structs in
//! `mcpwarp-saas/apps/tunnel/internal/agentconn/agentconn.go`. No I/O here.

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

mod name;

pub use name::{MAX_NAME_LEN, NameError, validate_name};

/// The only `mcpwarp.v` this crate speaks.
pub const PROTOCOL_VERSION: u32 = 1;

/// The tunnel rejects a `register` naming more services than this with
/// `TOO_MANY_SERVICES`.
pub const MAX_SERVICES_PER_REGISTER: usize = 100;

/// The outer object: `{"mcpwarp": {...}}`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub mcpwarp: Message,
}

/// The inner object: protocol version plus the op-specific payload.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Message {
    pub v: u32,
    #[serde(flatten)]
    pub op: Op,
}

impl Message {
    pub fn new(op: Op) -> Self {
        Self {
            v: PROTOCOL_VERSION,
            op,
        }
    }
}

/// Every op of the envelope, tagged by `op`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Agent → tunnel: claim these names on this connection.
    Register { services: Vec<ServiceRef> },
    /// Tunnel → agent: outcome of a `register`.
    Registered {
        #[serde(default)]
        services: Vec<RegisteredService>,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        errors: Vec<ServiceError>,
    },
    /// Agent → tunnel: release these names.
    Unregister { services: Vec<ServiceRef> },
    /// Tunnel → agent: outcome of an `unregister`.
    Unregistered {
        #[serde(default)]
        services: Vec<UnregisteredService>,
    },
    /// Tunnel → agent: the dashboard disabled this server.
    Disable {
        id: String,
        #[serde(default)]
        reason: String,
    },
    /// Tunnel → agent: the dashboard re-enabled this server.
    Enable { id: String, name: String },
    /// Tunnel → agent: message-level error.
    Error {
        code: MessageErrorCode,
        #[serde(default)]
        message: String,
    },
    /// An op this crate does not know. Never sent.
    #[serde(other)]
    Unknown,
}

/// `{name, kind?}` in `register` and `{name}` in `unregister`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceRef {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<ServiceKind>,
}

/// What kind of local target backs a service.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ServiceKind {
    Stdio,
    Http,
    #[serde(other)]
    Unknown,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegisteredService {
    pub name: String,
    pub id: String,
    /// Public URL to display. Go marks it `omitempty`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub url: Option<String>,
    /// True only on the first-ever registration of this name.
    #[serde(default)]
    pub created: bool,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServiceError {
    pub name: String,
    pub code: ServiceErrorCode,
    #[serde(default)]
    pub message: String,
    /// Set only for `SERVER_DISABLED`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnregisteredService {
    pub name: String,
    pub id: String,
}

/// A string code with known variants plus `Other` for anything else, which
/// keeps the raw string and serialises it back unchanged.
macro_rules! wire_code {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $($(#[$vmeta:meta])* $variant:ident = $wire:literal,)*
        }
    ) => {
        $(#[$meta])*
        #[derive(Clone, Debug, PartialEq, Eq, Hash)]
        pub enum $name {
            $($(#[$vmeta])* $variant,)*
            /// A code this crate does not know, verbatim.
            Other(String),
        }

        impl $name {
            pub fn as_str(&self) -> &str {
                match self {
                    $(Self::$variant => $wire,)*
                    Self::Other(s) => s,
                }
            }
        }

        impl From<&str> for $name {
            fn from(s: &str) -> Self {
                match s {
                    $($wire => Self::$variant,)*
                    other => Self::Other(other.to_owned()),
                }
            }
        }

        impl std::fmt::Display for $name {
            fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str(self.as_str())
            }
        }

        impl Serialize for $name {
            fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
                s.serialize_str(self.as_str())
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
                Ok(Self::from(String::deserialize(d)?.as_str()))
            }
        }
    };
}

wire_code! {
    /// Per-service rejection codes in `registered.errors`.
    pub enum ServiceErrorCode {
        InvalidName = "INVALID_NAME",
        /// The user must pick a username on the dashboard once.
        UsernameRequired = "USERNAME_REQUIRED",
        ServerDisabled = "SERVER_DISABLED",
        /// Link the user to `{web}/settings`.
        QuotaExceeded = "QUOTA_EXCEEDED",
        Conflict = "CONFLICT",
        Internal = "INTERNAL",
    }
}

wire_code! {
    /// Message-level codes in an `error` op.
    pub enum MessageErrorCode {
        BadRequest = "BAD_REQUEST",
        /// Fatal: this client cannot talk to this tunnel.
        UnsupportedVersion = "UNSUPPORTED_VERSION",
        UnknownOp = "UNKNOWN_OP",
        TooManyServices = "TOO_MANY_SERVICES",
        /// Pause sends for about a second.
        Overloaded = "OVERLOADED",
        ConnectionLimit = "CONNECTION_LIMIT",
    }
}

/// Why an `app` body could not be decoded.
#[derive(Debug, thiserror::Error)]
pub enum DecodeError {
    /// The body has no `mcpwarp` key: not addressed to this layer.
    #[error("not an mcpwarp envelope")]
    NotMcpwarp,
    #[error("unsupported mcpwarp.v {0}, want {PROTOCOL_VERSION}")]
    UnsupportedVersion(u64),
    #[error("malformed mcpwarp envelope: {0}")]
    Malformed(#[from] serde_json::Error),
}

/// Encodes `op` as the JSON object to pass to `send_app`.
pub fn encode(op: Op) -> Value {
    serde_json::to_value(Envelope {
        mcpwarp: Message::new(op),
    })
    .expect("envelope types always serialise")
}

/// Decodes an `app` body. The version is checked before the payload so an
/// unknown version is reported as such rather than as a shape error.
pub fn decode(body: &Map<String, Value>) -> Result<Op, DecodeError> {
    let inner = body.get("mcpwarp").ok_or(DecodeError::NotMcpwarp)?;
    match inner.get("v").and_then(Value::as_u64) {
        Some(v) if v == u64::from(PROTOCOL_VERSION) => {}
        Some(v) => return Err(DecodeError::UnsupportedVersion(v)),
        None => {
            return Err(DecodeError::Malformed(serde::de::Error::missing_field("v")));
        }
    }
    let msg: Message = serde_json::from_value(inner.clone())?;
    Ok(msg.op)
}

/// [`decode`] for a JSON value that may not be an object.
pub fn decode_value(body: &Value) -> Result<Op, DecodeError> {
    match body {
        Value::Object(m) => decode(m),
        _ => Err(DecodeError::NotMcpwarp),
    }
}

/// A `register` for `services`, split into messages of at most
/// [`MAX_SERVICES_PER_REGISTER`].
pub fn register_batches(services: &[ServiceRef]) -> Vec<Value> {
    services
        .chunks(MAX_SERVICES_PER_REGISTER)
        .map(|c| {
            encode(Op::Register {
                services: c.to_vec(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests;
