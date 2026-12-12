//! "Does this local URL speak MCP?": POST a `server/discover` (2026-07-28,
//! stateless) and, unless the server is recognisably modern, an `initialize`
//! (2025-06-18 and older), and look at the answer.

use std::future::Future;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// MCP revision sent in the probe's `initialize`.
pub const PROBE_PROTOCOL_VERSION: &str = "2025-06-18";
/// First stateless revision: no `initialize`, no sessions.
const MODERN_PROTOCOL_VERSION: &str = "2026-07-28";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
/// Of [`PROBE_TIMEOUT`], what `server/discover` may use.
const DISCOVER_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// Of [`ToolsTimeouts::hello`], what `server/discover` may use.
const DISCOVER_TOOLS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_PROBE_BODY: usize = 1024 * 1024;

const META_PROTOCOL_VERSION: &str = "io.modelcontextprotocol/protocolVersion";
const META_CLIENT_CAPABILITIES: &str = "io.modelcontextprotocol/clientCapabilities";
const META_CLIENT_INFO: &str = "io.modelcontextprotocol/clientInfo";
const META_SERVER_INFO: &str = "io.modelcontextprotocol/serverInfo";

const CODE_HEADER_MISMATCH: i64 = -32020;
const CODE_MISSING_CAPABILITY: i64 = -32021;
const CODE_UNSUPPORTED_VERSION: i64 = -32022;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct McpServerInfo {
    pub name: Option<String>,
    pub version: Option<String>,
    pub protocol_version: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(tag = "result", rename_all = "snake_case")]
pub enum ProbeResult {
    Ok(McpServerInfo),
    /// Something answered, but not like an MCP server.
    NotMcp {
        status: u16,
        detail: String,
    },
    /// Nothing answered.
    Unreachable {
        detail: String,
    },
    /// Not an address a server can use: the same rules as saving one.
    Invalid {
        detail: String,
    },
}

/// Paths tried, in order, for an address typed without one.
pub const DISCOVERY_PATHS: [&str; 2] = ["/mcp", "/"];

/// Where [`discover_http`] found an MCP server, or why it didn't.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Discovery {
    /// The URL that answered `Ok`; otherwise the first one tried.
    pub url: String,
    /// The result for `url`.
    pub result: ProbeResult,
    /// Every URL probed, in order.
    pub tried: Vec<String>,
}

/// Probes `url` with a JSON-RPC `server/discover`, then `initialize` for a
/// server that doesn't know it. Ends the MCP session `initialize` opens, if
/// any, best-effort.
pub async fn probe_http(url: &str) -> ProbeResult {
    let client = match crate::tls::http_client() {
        Ok(c) => c,
        Err(e) => {
            return ProbeResult::Unreachable {
                detail: e.to_string(),
            };
        }
    };
    probe_with(&client, url).await
}

/// Probes `base` at each of [`DISCOVERY_PATHS`] in turn, replacing its path,
/// and stops at the first `Ok`. Only a `NotMcp` answer moves on to the next
/// path.
pub async fn discover_http(base: &str) -> Discovery {
    match crate::tls::http_client() {
        Ok(client) => discover_with(&client, base).await,
        Err(e) => Discovery {
            url: base.to_owned(),
            result: ProbeResult::Unreachable {
                detail: e.to_string(),
            },
            tried: vec![base.to_owned()],
        },
    }
}

pub(crate) async fn discover_with(client: &reqwest::Client, base: &str) -> Discovery {
    let base_url = match url::Url::parse(base) {
        Ok(u) => u,
        Err(e) => {
            return Discovery {
                url: base.to_owned(),
                result: ProbeResult::Invalid {
                    detail: e.to_string(),
                },
                tried: Vec::new(),
            };
        }
    };
    let mut first: Option<(String, ProbeResult)> = None;
    let mut tried = Vec::new();
    for path in DISCOVERY_PATHS {
        let mut candidate = base_url.clone();
        candidate.set_path(path);
        let url = candidate.to_string();
        let result = probe_with(client, &url).await;
        tried.push(url.clone());
        match result {
            ProbeResult::Ok(_) => return Discovery { url, result, tried },
            ProbeResult::NotMcp { .. } => {
                first.get_or_insert((url, result));
            }
            // Invalid or Unreachable at /mcp: the address or the host:port
            // itself fails; another path won't help.
            _ if first.is_none() => return Discovery { url, result, tried },
            _ => {}
        }
    }
    let (url, result) = first.expect("DISCOVERY_PATHS is not empty");
    Discovery { url, result, tried }
}

pub(crate) async fn probe_with(client: &reqwest::Client, url: &str) -> ProbeResult {
    let valid = url::Url::parse(url)
        .map_err(|e| e.to_string())
        .and_then(|url| {
            crate::config::Target::Http { url }
                .validate()
                .map_err(|e| e.to_string())
        });
    if let Err(detail) = valid {
        return ProbeResult::Invalid { detail };
    }
    probe_budgeted(client, url, PROBE_TIMEOUT, DISCOVER_PROBE_TIMEOUT).await
}

/// An endpoint that is recognisably a modern MCP server but turned the probe
/// down is still an MCP endpoint to relay to: `Ok`, with what is known.
async fn probe_budgeted(
    client: &reqwest::Client,
    url: &str,
    total: Duration,
    discover_budget: Duration,
) -> ProbeResult {
    let negotiated = negotiate(client, url, total, discover_budget, |timeout| async move {
        let init = initialize_probe(client, url, timeout).await;
        (init.result, init.rpc_error)
    })
    .await;
    match negotiated {
        Negotiated::Legacy(result) => result,
        Negotiated::Modern { info, .. } => ProbeResult::Ok(info),
        Negotiated::Refused { version, .. } => ProbeResult::Ok(McpServerInfo {
            name: None,
            version: None,
            protocol_version: Some(version),
        }),
        Negotiated::NoConnection(detail) => ProbeResult::Unreachable { detail },
        Negotiated::Timeout { .. } => ProbeResult::Unreachable {
            detail: SendError::Timeout.detail(),
        },
    }
}

enum Negotiated<T> {
    /// Not modern: the result of the `initialize` leg.
    Legacy(T),
    Modern {
        info: McpServerInfo,
        version: String,
        /// The `initialize` result that discover then superseded.
        stale: Option<T>,
    },
    Refused {
        detail: String,
        /// The newest revision the server named, else the one asked for.
        version: String,
        stale: Option<T>,
    },
    NoConnection(String),
    /// Discover timed out twice around a refused `initialize`.
    Timeout {
        stale: Option<T>,
    },
}

/// `server/discover` for at most `discover_budget` (and half of `total`),
/// then `initialize` with what is left of `total`. If discover came back
/// non-modern and `initialize` is then refused with a JSON-RPC error (`init`
/// returns whether it was), the server is alive but may be modern and have
/// been slow, or been taken for legacy while booting: discover once more with
/// what is left.
async fn negotiate<T, Fut>(
    client: &reqwest::Client,
    url: &str,
    total: Duration,
    discover_budget: Duration,
    init: impl FnOnce(Duration) -> Fut,
) -> Negotiated<T>
where
    Fut: Future<Output = (T, bool)>,
{
    let deadline = Instant::now() + total;
    match discover(client, url, discover_budget.min(total / 2)).await {
        Discover::Found { info, version } => {
            return Negotiated::Modern {
                info,
                version,
                stale: None,
            };
        }
        Discover::Refused { detail, version } => {
            return Negotiated::Refused {
                detail,
                version,
                stale: None,
            };
        }
        Discover::NoConnection(detail) => return Negotiated::NoConnection(detail),
        Discover::Legacy { .. } => {}
    }
    let (init, refused) = init(remaining(deadline)).await;
    if !refused {
        return Negotiated::Legacy(init);
    }
    match discover(client, url, remaining(deadline)).await {
        Discover::Found { info, version } => Negotiated::Modern {
            info,
            version,
            stale: Some(init),
        },
        Discover::Refused { detail, version } => Negotiated::Refused {
            detail,
            version,
            stale: Some(init),
        },
        Discover::Legacy { timed_out: true } => Negotiated::Timeout { stale: Some(init) },
        Discover::NoConnection(_) | Discover::Legacy { .. } => Negotiated::Legacy(init),
    }
}

fn remaining(deadline: Instant) -> Duration {
    deadline.saturating_duration_since(Instant::now())
}

async fn end_session(client: &reqwest::Client, url: &str, id: &str) {
    let _ = client
        .delete(url)
        .timeout(Duration::from_secs(2))
        .header("mcp-session-id", id)
        .send()
        .await;
}

struct InitProbe {
    result: ProbeResult,
    /// It answered with a JSON-RPC error: alive, but not taking `initialize`.
    rpc_error: bool,
}

async fn initialize_probe(client: &reqwest::Client, url: &str, timeout: Duration) -> InitProbe {
    let init = initialize_request();
    let reply = match exchange(client, url, &init, &[], timeout, MAX_PROBE_BODY).await {
        Ok(r) => r,
        Err(e) => {
            return InitProbe {
                result: ProbeResult::Unreachable { detail: e.detail() },
                rpc_error: false,
            };
        }
    };
    let Reply {
        status,
        session,
        content_type,
        message,
    } = reply;

    let rpc_error = message.as_ref().is_some_and(|m| m.get("error").is_some());
    let result = match message.as_ref().and_then(server_info) {
        Some(info) => ProbeResult::Ok(info),
        None => ProbeResult::NotMcp {
            status,
            detail: match &message {
                Some(m) if m.get("error").is_some() => format!("JSON-RPC error: {}", m["error"]),
                Some(_) => "unexpected JSON-RPC response".into(),
                None if (200..300).contains(&status) => {
                    format!("response is not MCP (content-type {content_type:?})")
                }
                None => format!("HTTP {status}"),
            },
        },
    };

    if let Some(id) = session {
        end_session(client, url, &id).await;
    }
    InitProbe { result, rpc_error }
}

fn initialize_request() -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROBE_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": client_info(),
        },
    })
}

fn client_info() -> Value {
    json!({"name": "mcpwarp-desktop", "version": env!("CARGO_PKG_VERSION")})
}

/// A stateless request: the per-request `_meta` every one of them carries.
fn modern_request(id: usize, method: &str, version: &str, mut params: Value) -> Value {
    params["_meta"] = json!({
        META_PROTOCOL_VERSION: version,
        META_CLIENT_CAPABILITIES: {},
        META_CLIENT_INFO: client_info(),
    });
    json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params})
}

/// The HTTP headers a stateless request carries.
fn modern_headers<'a>(version: &'a str, method: &'a str) -> [(&'static str, &'a str); 2] {
    [("mcp-protocol-version", version), ("mcp-method", method)]
}

enum Discover {
    Found {
        info: McpServerInfo,
        /// The revision the server accepted; what stateless requests carry.
        version: String,
    },
    /// A modern server that turned the probe down, for this reason.
    Refused {
        detail: String,
        /// The newest revision it named, else the one asked for.
        version: String,
    },
    /// Not (recognisably) modern: speak `initialize`. `timed_out`: no answer
    /// at all within the budget.
    Legacy { timed_out: bool },
    /// Nothing is listening.
    NoConnection(String),
}

/// `server/discover` within `budget`. Classified by JSON-RPC error code, not
/// HTTP status: the body is read whatever the status, and the stdio bridge
/// answers 400/404 for modern errors and 400 -32600 for a legacy child.
async fn discover(client: &reqwest::Client, url: &str, budget: Duration) -> Discover {
    let deadline = Instant::now() + budget;
    let mut version = MODERN_PROTOCOL_VERSION.to_owned();
    let mut retried = false;
    loop {
        let method = "server/discover";
        let body = modern_request(1, method, &version, json!({}));
        let headers = modern_headers(&version, method);
        let reply = match exchange(
            client,
            url,
            &body,
            &headers,
            remaining(deadline),
            MAX_PROBE_BODY,
        )
        .await
        {
            Ok(r) => r,
            Err(SendError::Timeout) => return Discover::Legacy { timed_out: true },
            Err(SendError::Http {
                detail,
                connect: true,
            }) => return Discover::NoConnection(detail),
            Err(SendError::Http { .. }) => return Discover::Legacy { timed_out: false },
        };
        let Some(msg) = reply.message.as_ref() else {
            return Discover::Legacy { timed_out: false };
        };
        if let Some(info) = discover_info(msg, &version) {
            let version = info.protocol_version.clone().unwrap_or(version);
            return Discover::Found { info, version };
        }
        let Some(error) = msg.get("error") else {
            return Discover::Legacy { timed_out: false };
        };
        let refused = |what: &str, version: &str| Discover::Refused {
            detail: format!("modern MCP server {what}: JSON-RPC error: {error}"),
            version: version.to_owned(),
        };
        match error.get("code").and_then(Value::as_i64) {
            Some(CODE_HEADER_MISMATCH | CODE_MISSING_CAPABILITY) => {
                return refused("rejected the probe", &version);
            }
            Some(CODE_UNSUPPORTED_VERSION) => {
                let supported: Vec<&str> = error
                    .pointer("/data/supported")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                    .collect();
                if supported.iter().any(|v| *v < MODERN_PROTOCOL_VERSION) {
                    return Discover::Legacy { timed_out: false };
                }
                match supported.iter().max() {
                    Some(newest) if !retried && *newest != version => {
                        version = (*newest).to_owned();
                        retried = true;
                    }
                    Some(newest) if retried => {
                        let what = format!("rejected {version} right after naming it as supported");
                        return refused(&what, newest);
                    }
                    Some(newest) => {
                        let what = format!("rejected {version} and offered nothing newer");
                        return refused(&what, newest);
                    }
                    None => {
                        let what = format!("rejected {version} and named no revision");
                        return refused(&what, &version);
                    }
                }
            }
            _ => return Discover::Legacy { timed_out: false },
        }
    }
}

/// A `server/discover` result. There is no `protocolVersion` and no
/// top-level `serverInfo`: that lives in `result._meta`, and may be absent.
fn discover_info(msg: &Value, version: &str) -> Option<McpServerInfo> {
    if msg.get("jsonrpc")? != "2.0" {
        return None;
    }
    let result = msg.get("result")?;
    if result
        .get("resultType")
        .and_then(Value::as_str)
        .is_some_and(|t| t != "complete")
    {
        return None;
    }
    let supported: Vec<&str> = result
        .get("supportedVersions")?
        .as_array()?
        .iter()
        .filter_map(Value::as_str)
        .collect();
    let protocol_version = if supported.contains(&version) {
        Some(version)
    } else {
        supported.iter().max().copied()
    };
    let info = result.get("_meta").and_then(|m| m.get(META_SERVER_INFO));
    let s = |k: &str| {
        info.and_then(|i| i.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Some(McpServerInfo {
        name: s("name"),
        version: s("version"),
        protocol_version: protocol_version.map(str::to_owned),
    })
}

fn server_info(msg: &Value) -> Option<McpServerInfo> {
    if msg.get("jsonrpc")? != "2.0" {
        return None;
    }
    let result = msg.get("result")?;
    let protocol_version = result.get("protocolVersion").and_then(Value::as_str);
    let info = result.get("serverInfo");
    if protocol_version.is_none() && info.is_none() {
        return None;
    }
    let s = |v: Option<&Value>, k: &str| {
        v.and_then(|i| i.get(k))
            .and_then(Value::as_str)
            .map(str::to_owned)
    };
    Some(McpServerInfo {
        name: s(info, "name"),
        version: s(info, "version"),
        protocol_version: protocol_version.map(str::to_owned),
    })
}

/// The whole body, or `None` past `cap` bytes.
pub(crate) async fn read_capped(mut resp: reqwest::Response, cap: usize) -> Option<Vec<u8>> {
    let mut buf = Vec::new();
    while let Ok(Some(chunk)) = resp.chunk().await {
        buf.extend_from_slice(&chunk);
        if buf.len() > cap {
            return None;
        }
    }
    Some(buf)
}

/// The JSON-RPC message in a response body, plain JSON or SSE.
async fn read_message_capped(
    resp: reqwest::Response,
    content_type: &str,
    cap: usize,
) -> Option<Value> {
    if content_type.starts_with("text/event-stream") {
        sse_response(resp, cap).await
    } else {
        read_capped(resp, cap)
            .await
            .and_then(|b| serde_json::from_slice(&b).ok())
    }
}

/// The first `data:` event that is a JSON-RPC response (a result or an
/// error); notifications and requests sent before it are skipped.
async fn sse_response(mut resp: reqwest::Response, cap: usize) -> Option<Value> {
    let mut buf = String::new();
    let mut seen = 0usize;
    loop {
        while let Some(end) = buf.find("\n\n").or_else(|| buf.find("\r\n\r\n")) {
            let event: String = buf.drain(..end).collect();
            let data: Vec<&str> = event
                .lines()
                .filter_map(|l| l.strip_prefix("data:"))
                .map(|d| d.strip_prefix(' ').unwrap_or(d))
                .collect();
            buf = buf.trim_start_matches(['\r', '\n']).to_owned();
            if let Ok(v) = serde_json::from_str::<Value>(&data.join("\n"))
                && v.get("jsonrpc").is_some()
                && (v.get("result").is_some() || v.get("error").is_some())
            {
                return Some(v);
            }
        }
        let chunk = resp.chunk().await.ok()??;
        seen += chunk.len();
        buf.push_str(&String::from_utf8_lossy(&chunk));
        if seen > cap {
            return None;
        }
    }
}

/// How long [`probe_tools`] waits for each answer.
#[derive(Clone, Copy, Debug)]
pub struct ToolsTimeouts {
    /// For the first answer: `server/discover`, then `initialize`. The package
    /// test uses its own, shorter `processes::package_test::HELLO_TIMEOUT`.
    pub hello: Duration,
    /// For each `tools/list` page.
    pub list: Duration,
}

impl Default for ToolsTimeouts {
    fn default() -> Self {
        Self {
            hello: Duration::from_secs(60),
            list: Duration::from_secs(30),
        }
    }
}

/// Where [`probe_tools`] is.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolsPhase {
    /// `server/discover` or `initialize`.
    Hello,
    /// `tools/list`.
    Listing,
}

/// What a server offers, from [`probe_tools`].
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct ToolsInfo {
    pub info: McpServerInfo,
    pub tools: Vec<String>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolsError {
    /// It answered, but not like an MCP server.
    NotMcp {
        detail: String,
    },
    /// Nothing answered.
    Unreachable {
        detail: String,
    },
    Timeout {
        phase: ToolsPhase,
    },
}

/// `tools/list` pages followed through `nextCursor`, at most.
pub const MAX_TOOL_PAGES: usize = 10;
/// A tool list can be large (schemas); this is per page.
const MAX_TOOLS_BODY: usize = 8 * 1024 * 1024;

/// `server/discover` then `tools/list` (following `nextCursor`, at most
/// [`MAX_TOOL_PAGES`] pages); for a server that doesn't know discover,
/// `initialize`, `notifications/initialized`, `tools/list`, then `DELETE` of
/// the session. For the package test step, through the bridge's loopback
/// endpoint. `on_phase` is told before each step.
pub async fn probe_tools(
    url: &str,
    timeouts: ToolsTimeouts,
    mut on_phase: impl FnMut(ToolsPhase),
) -> Result<ToolsInfo, ToolsError> {
    let client = crate::tls::loopback_client().map_err(|e| ToolsError::Unreachable {
        detail: e.to_string(),
    })?;
    on_phase(ToolsPhase::Hello);
    let init = initialize_request();
    let (client_ref, init_ref) = (&client, &init);
    let negotiated = negotiate(
        &client,
        url,
        timeouts.hello,
        DISCOVER_TOOLS_TIMEOUT,
        |timeout| async move {
            let reply = rpc(client_ref, url, init_ref, &[], timeout, MAX_PROBE_BODY).await;
            let refused = match &reply {
                Ok((_, Some(m))) => m.get("error").is_some(),
                Err(RpcError::Status { error, .. }) => error.is_some(),
                _ => false,
            };
            (reply, refused)
        },
    )
    .await;
    let init_reply = match negotiated {
        Negotiated::Legacy(reply) => reply,
        Negotiated::Modern {
            info,
            version,
            stale,
        } => {
            end_stale_session(&client, url, stale).await;
            return list_modern(&client, url, info, &version, timeouts, &mut on_phase).await;
        }
        Negotiated::Refused { detail, stale, .. } => {
            end_stale_session(&client, url, stale).await;
            return Err(ToolsError::NotMcp { detail });
        }
        Negotiated::NoConnection(detail) => return Err(ToolsError::Unreachable { detail }),
        Negotiated::Timeout { stale } => {
            end_stale_session(&client, url, stale).await;
            return Err(ToolsError::Timeout {
                phase: ToolsPhase::Hello,
            });
        }
    };
    let (session, msg) = init_reply.map_err(|e| e.into_tools(ToolsPhase::Hello))?;
    let info = match msg.as_ref().and_then(server_info) {
        Some(i) => i,
        None => {
            return Err(ToolsError::NotMcp {
                detail: match msg {
                    Some(m) if m.get("error").is_some() => {
                        format!("JSON-RPC error: {}", m["error"])
                    }
                    Some(_) => "unexpected answer to initialize".into(),
                    None => "no JSON-RPC answer to initialize".into(),
                },
            });
        }
    };
    let headers: Vec<(&str, &str)> = session
        .as_deref()
        .map(|s| ("mcp-session-id", s))
        .into_iter()
        .collect();
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    // Best effort: a 202 with no body, nothing to read.
    let mut req = client
        .post(url)
        .timeout(timeouts.list)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(initialized.to_string());
    for (k, v) in &headers {
        req = req.header(*k, *v);
    }
    let _ = req.send().await;
    let result = list_tools(
        &client,
        url,
        Dialect::Legacy(&headers),
        timeouts,
        &mut on_phase,
    )
    .await;
    if let Some(id) = &session {
        end_session(&client, url, id).await;
    }
    result.map(|tools| ToolsInfo { info, tools })
}

/// Ends the session an `initialize` opened that discover then superseded.
async fn end_stale_session(
    client: &reqwest::Client,
    url: &str,
    stale: Option<Result<RpcReply, RpcError>>,
) {
    if let Some(Ok((Some(id), _))) = stale {
        end_session(client, url, &id).await;
    }
}

/// `tools/list` on a stateless server: no session, no `initialized`, no
/// `DELETE`.
async fn list_modern(
    client: &reqwest::Client,
    url: &str,
    info: McpServerInfo,
    version: &str,
    timeouts: ToolsTimeouts,
    on_phase: &mut impl FnMut(ToolsPhase),
) -> Result<ToolsInfo, ToolsError> {
    list_tools(client, url, Dialect::Modern(version), timeouts, on_phase)
        .await
        .map(|tools| ToolsInfo { info, tools })
}

enum Dialect<'a> {
    /// Extra headers: the session id, if any.
    Legacy(&'a [(&'a str, &'a str)]),
    /// The revision the server accepted.
    Modern(&'a str),
}

async fn list_tools(
    client: &reqwest::Client,
    url: &str,
    dialect: Dialect<'_>,
    timeouts: ToolsTimeouts,
    on_phase: &mut impl FnMut(ToolsPhase),
) -> Result<Vec<String>, ToolsError> {
    on_phase(ToolsPhase::Listing);
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_TOOL_PAGES {
        let mut params = json!({});
        if let Some(c) = &cursor {
            params["cursor"] = json!(c);
        }
        let method = "tools/list";
        let (body, headers) = match dialect {
            Dialect::Legacy(headers) => (
                json!({"jsonrpc": "2.0", "id": 2 + page, "method": method, "params": params}),
                headers.to_vec(),
            ),
            Dialect::Modern(version) => (
                modern_request(2 + page, method, version, params),
                modern_headers(version, method).to_vec(),
            ),
        };
        let (_, msg) = rpc(client, url, &body, &headers, timeouts.list, MAX_TOOLS_BODY)
            .await
            .map_err(|e| e.into_tools(ToolsPhase::Listing))?;
        let Some(result) = msg.as_ref().and_then(|m| m.get("result")) else {
            return Err(ToolsError::NotMcp {
                detail: match msg {
                    Some(m) if m.get("error").is_some() => {
                        format!("JSON-RPC error: {}", m["error"])
                    }
                    _ => "no answer to tools/list".into(),
                },
            });
        };
        let Some(list) = result.get("tools").and_then(Value::as_array) else {
            return Err(ToolsError::NotMcp {
                detail: "tools/list answered without a tool list".into(),
            });
        };
        tools.extend(
            list.iter()
                .filter_map(|t| t.get("name").and_then(Value::as_str))
                .map(str::to_owned),
        );
        cursor = result
            .get("nextCursor")
            .and_then(Value::as_str)
            .filter(|c| !c.is_empty())
            .map(str::to_owned);
        if cursor.is_none() {
            break;
        }
    }
    Ok(tools)
}

enum RpcError {
    Timeout,
    Http(String),
    Status {
        status: u16,
        /// The JSON-RPC error in the body, if it was one.
        error: Option<Value>,
    },
}

impl RpcError {
    fn into_tools(self, phase: ToolsPhase) -> ToolsError {
        match self {
            Self::Timeout => ToolsError::Timeout { phase },
            Self::Http(detail) => ToolsError::Unreachable { detail },
            Self::Status {
                status,
                error: Some(e),
            } => ToolsError::NotMcp {
                detail: format!("HTTP {status}: JSON-RPC error: {e}"),
            },
            Self::Status { status, .. } => ToolsError::NotMcp {
                detail: format!("HTTP {status}"),
            },
        }
    }
}

/// The session id from the response headers and the response message.
type RpcReply = (Option<String>, Option<Value>);

/// One JSON-RPC request. A non-2xx is an error.
async fn rpc(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
    timeout: Duration,
    cap: usize,
) -> Result<RpcReply, RpcError> {
    let reply = exchange(client, url, body, headers, timeout, cap)
        .await
        .map_err(|e| match e {
            SendError::Timeout => RpcError::Timeout,
            SendError::Http { detail, .. } => RpcError::Http(detail),
        })?;
    if !(200..300).contains(&reply.status) {
        return Err(RpcError::Status {
            status: reply.status,
            error: reply
                .message
                .and_then(|mut m| m.get_mut("error").map(Value::take)),
        });
    }
    Ok((reply.session, reply.message))
}

enum SendError {
    Timeout,
    Http {
        detail: String,
        /// Could not connect at all.
        connect: bool,
    },
}

impl SendError {
    fn detail(self) -> String {
        match self {
            Self::Timeout => "request timed out".into(),
            Self::Http { detail, .. } => detail,
        }
    }
}

struct Reply {
    status: u16,
    session: Option<String>,
    content_type: String,
    /// The JSON-RPC message in the body, whatever the status.
    message: Option<Value>,
}

/// POSTs `body` and reads the answer, status and all.
async fn exchange(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    headers: &[(&str, &str)],
    timeout: Duration,
    cap: usize,
) -> Result<Reply, SendError> {
    // reqwest's own timeout a little later than ours, so a stream that's
    // still pinging at the deadline reads as a timeout below, not as a
    // body that ended without an answer.
    let mut req = client
        .post(url)
        .timeout(timeout + Duration::from_secs(5))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(body.to_string());
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let send = async {
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                SendError::Timeout
            } else {
                SendError::Http {
                    detail: error_chain(&e),
                    connect: e.is_connect(),
                }
            }
        })?;
        let status = resp.status().as_u16();
        let session = resp
            .headers()
            .get("mcp-session-id")
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned);
        let content_type = resp
            .headers()
            .get("content-type")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("")
            .to_ascii_lowercase();
        let message = read_message_capped(resp, &content_type, cap).await;
        Ok(Reply {
            status,
            session,
            content_type,
            message,
        })
    };
    // The client's timeout also covers the body, but a stream that keeps
    // sending pings must not outlive it either.
    tokio::time::timeout(timeout, send)
        .await
        .unwrap_or(Err(SendError::Timeout))
}

fn error_chain(e: &dyn std::error::Error) -> String {
    let mut out = e.to_string();
    let mut src = e.source();
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use wiremock::matchers::{body_string_contains, header, headers, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn client() -> reqwest::Client {
        crate::tls::http_client().unwrap()
    }

    #[tokio::test]
    async fn json_response() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .and(headers(
                "accept",
                vec!["application/json", "text/event-stream"],
            ))
            .and(body_string_contains("\"method\":\"initialize\""))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("mcp-session-id", "s1")
                    .set_body_json(json!({
                        "jsonrpc": "2.0", "id": 1,
                        "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                                   "serverInfo": {"name": "echo", "version": "1.2.3"}}
                    })),
            )
            .mount(&server)
            .await;
        Mock::given(method("DELETE"))
            .and(header("mcp-session-id", "s1"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let r = probe_with(&client(), &format!("{}/mcp", server.uri())).await;
        assert_eq!(
            r,
            ProbeResult::Ok(McpServerInfo {
                name: Some("echo".into()),
                version: Some("1.2.3".into()),
                protocol_version: Some("2025-06-18".into()),
            })
        );
    }

    #[tokio::test]
    async fn sse_response() {
        let server = MockServer::start().await;
        let body = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"protocolVersion\":\"2025-03-26\",\"serverInfo\":{\"name\":\"sse\"}}}\n\n";
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_raw(body, "text/event-stream"))
            .mount(&server)
            .await;
        let r = probe_with(&client(), &server.uri()).await;
        assert!(
            matches!(&r, ProbeResult::Ok(i) if i.name.as_deref() == Some("sse")),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn not_mcp() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/html"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/missing"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        let r = probe_with(&client(), &format!("{}/html", server.uri())).await;
        assert!(
            matches!(r, ProbeResult::NotMcp { status: 200, .. }),
            "{r:?}"
        );
        let r = probe_with(&client(), &format!("{}/missing", server.uri())).await;
        assert!(
            matches!(r, ProbeResult::NotMcp { status: 404, .. }),
            "{r:?}"
        );
    }

    #[tokio::test]
    async fn unreachable() {
        let port = crate::processes::web::free_port().unwrap();
        let r = probe_with(&client(), &format!("http://127.0.0.1:{port}/mcp")).await;
        assert!(matches!(r, ProbeResult::Unreachable { .. }), "{r:?}");
    }

    fn mcp_ok(name: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {"protocolVersion": "2025-06-18", "serverInfo": {"name": name}}
        }))
    }

    #[tokio::test]
    async fn discovery_falls_back_to_root() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(mcp_ok("root"))
            .mount(&server)
            .await;
        let d = discover_with(&client(), &server.uri()).await;
        assert_eq!(d.url, format!("{}/", server.uri()));
        assert!(
            matches!(&d.result, ProbeResult::Ok(i) if i.name.as_deref() == Some("root")),
            "{d:?}"
        );
        assert_eq!(
            d.tried,
            [
                format!("{}/mcp", server.uri()),
                format!("{}/", server.uri())
            ]
        );
    }

    #[tokio::test]
    async fn discovery_prefers_mcp() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(mcp_ok("mcp"))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(mcp_ok("root"))
            .expect(0)
            .mount(&server)
            .await;
        let d = discover_with(&client(), &format!("{}/mcp", server.uri())).await;
        assert_eq!(d.url, format!("{}/mcp", server.uri()));
        assert!(
            matches!(&d.result, ProbeResult::Ok(i) if i.name.as_deref() == Some("mcp")),
            "{d:?}"
        );
        assert_eq!(d.tried.len(), 1);
    }

    #[tokio::test]
    async fn discovery_failure_reports_mcp() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/mcp"))
            .respond_with(ResponseTemplate::new(404))
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .and(path("/"))
            .respond_with(ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"))
            .expect(2)
            .mount(&server)
            .await;
        let d = discover_with(&client(), &server.uri()).await;
        assert_eq!(d.url, format!("{}/mcp", server.uri()));
        assert!(
            matches!(d.result, ProbeResult::NotMcp { status: 404, .. }),
            "{d:?}"
        );
        assert_eq!(d.tried.len(), 2);

        let d = discover_with(&client(), "https://127.0.0.1:3000").await;
        assert!(matches!(d.result, ProbeResult::Invalid { .. }), "{d:?}");
        assert_eq!(d.tried.len(), 1);
    }

    #[tokio::test]
    async fn discovery_reports_mcp_when_root_hangs_up() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        // 404 at /mcp; hangs up without answering anywhere else, so `/` comes
        // back Unreachable.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut buf = [0u8; 4096];
                let n = sock.read(&mut buf).await.unwrap_or(0);
                if buf[..n].starts_with(b"POST /mcp ") {
                    let _ = sock
                        .write_all(b"HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n")
                        .await;
                }
            }
        });
        let d = discover_with(&client(), &base).await;
        assert_eq!(d.url, format!("{base}/mcp"));
        assert!(
            matches!(d.result, ProbeResult::NotMcp { status: 404, .. }),
            "{d:?}"
        );
        assert_eq!(d.tried.len(), 2);
    }

    #[tokio::test]
    async fn discovery_stops_when_nothing_answers() {
        let port = crate::processes::web::free_port().unwrap();
        let base = format!("http://127.0.0.1:{port}");
        let d = discover_with(&client(), &base).await;
        assert!(matches!(d.result, ProbeResult::Unreachable { .. }), "{d:?}");
        assert_eq!(d.tried, [format!("{base}/mcp")]);
    }

    #[tokio::test]
    async fn rejects_what_config_rejects() {
        for url in ["https://127.0.0.1:3000/mcp", "not a url", "file:///tmp/x"] {
            let r = probe_with(&client(), url).await;
            assert!(matches!(r, ProbeResult::Invalid { .. }), "{url}: {r:?}");
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum Via {
        Probe,
        Tools,
    }

    const BOTH: [Via; 2] = [Via::Probe, Via::Tools];

    #[derive(Debug)]
    enum Outcome {
        /// The server, and the tools for [`Via::Tools`].
        Ok(McpServerInfo, Option<Vec<String>>),
        NotMcp(String),
        Unreachable,
        Timeout,
    }

    /// Both entry points on a 2 s budget, 1 s of it for `server/discover`.
    async fn run(via: Via, url: &str) -> Outcome {
        match via {
            Via::Probe => {
                let budget = (Duration::from_secs(2), Duration::from_secs(1));
                match probe_budgeted(&client(), url, budget.0, budget.1).await {
                    ProbeResult::Ok(i) => Outcome::Ok(i, None),
                    ProbeResult::NotMcp { detail, .. } => Outcome::NotMcp(detail),
                    ProbeResult::Unreachable { .. } | ProbeResult::Invalid { .. } => {
                        Outcome::Unreachable
                    }
                }
            }
            Via::Tools => {
                let timeouts = ToolsTimeouts {
                    hello: Duration::from_secs(2),
                    list: Duration::from_secs(5),
                };
                match probe_tools(url, timeouts, |_| {}).await {
                    Ok(t) => Outcome::Ok(t.info, Some(t.tools)),
                    Err(ToolsError::NotMcp { detail }) => Outcome::NotMcp(detail),
                    Err(ToolsError::Unreachable { .. }) => Outcome::Unreachable,
                    Err(ToolsError::Timeout { .. }) => Outcome::Timeout,
                }
            }
        }
    }

    fn url(server: &MockServer) -> String {
        format!("{}/mcp", server.uri())
    }

    async fn on_method(server: &MockServer, rpc_method: &str, resp: ResponseTemplate) {
        Mock::given(method("POST"))
            .and(body_string_contains(format!("\"method\":\"{rpc_method}\"")))
            .respond_with(resp)
            .mount(server)
            .await;
    }

    fn discover_result(name: &str) -> Value {
        json!({
            "jsonrpc": "2.0", "id": 1,
            "result": {
                "resultType": "complete",
                "supportedVersions": ["2026-07-28"],
                "capabilities": {"tools": {}},
                "_meta": {"io.modelcontextprotocol/serverInfo": {"name": name, "version": "2.0.0"}}
            }
        })
    }

    fn discover_ok(name: &str) -> ResponseTemplate {
        ResponseTemplate::new(200).set_body_json(discover_result(name))
    }

    fn rpc_error(status: u16, code: i64, data: Value) -> ResponseTemplate {
        ResponseTemplate::new(status).set_body_json(json!({
            "jsonrpc": "2.0", "id": 1,
            "error": {"code": code, "message": "nope", "data": data}
        }))
    }

    fn legacy_init(name: &str) -> ResponseTemplate {
        ResponseTemplate::new(200)
            .insert_header("mcp-session-id", "s1")
            .set_body_json(json!({
                "jsonrpc": "2.0", "id": 1,
                "result": {"protocolVersion": "2025-06-18", "capabilities": {},
                           "serverInfo": {"name": name, "version": "1.0.0"}}
            }))
    }

    /// `initialize` answered, and a one-tool `tools/list`, the 2025 way.
    async fn legacy_server(server: &MockServer, name: &str) {
        on_method(server, "initialize", legacy_init(name)).await;
        on_method(
            server,
            "notifications/initialized",
            ResponseTemplate::new(202),
        )
        .await;
        on_method(
            server,
            "tools/list",
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "echo"}]}
            })),
        )
        .await;
        Mock::given(method("DELETE"))
            .respond_with(ResponseTemplate::new(204))
            .mount(server)
            .await;
    }

    /// Two `tools/list` pages, stateless.
    async fn modern_tools(server: &MockServer) {
        on_method(server, "server/discover", discover_ok("modern")).await;
        Mock::given(method("POST"))
            .and(body_string_contains("\"method\":\"tools/list\""))
            .and(body_string_contains("\"cursor\":\"p2\""))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 3,
                "result": {"resultType": "complete", "tools": [{"name": "c"}]}
            })))
            .mount(server)
            .await;
        on_method(
            server,
            "tools/list",
            ResponseTemplate::new(200).set_body_json(json!({
                "jsonrpc": "2.0", "id": 2,
                "result": {"resultType": "complete", "tools": [{"name": "a"}, {"name": "b"}],
                           "nextCursor": "p2"}
            })),
        )
        .await;
    }

    /// What the server was sent, in order: the JSON-RPC method, or the HTTP
    /// method for a request with no body.
    async fn sent(server: &MockServer) -> Vec<String> {
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .map(|r| {
                serde_json::from_slice::<Value>(&r.body)
                    .ok()
                    .and_then(|v| v["method"].as_str().map(str::to_owned))
                    .unwrap_or_else(|| r.method.to_string())
            })
            .collect()
    }

    /// Every request for `rpc_method` carried the stateless `_meta` and
    /// headers for `version`, and no session.
    async fn assert_stateless(server: &MockServer, rpc_method: &str, version: &str) {
        let reqs = server.received_requests().await.unwrap();
        let mut n = 0;
        for r in reqs.iter().filter(|r| {
            serde_json::from_slice::<Value>(&r.body).is_ok_and(|v| v["method"] == rpc_method)
        }) {
            n += 1;
            let header = |k: &str| r.headers.get(k).and_then(|v| v.to_str().ok());
            assert_eq!(header("mcp-protocol-version"), Some(version));
            assert_eq!(header("mcp-method"), Some(rpc_method));
            assert_eq!(header("mcp-session-id"), None);
            let body: Value = serde_json::from_slice(&r.body).unwrap();
            let meta = &body["params"]["_meta"];
            assert_eq!(meta["io.modelcontextprotocol/protocolVersion"], version);
            assert!(meta["io.modelcontextprotocol/clientCapabilities"].is_object());
            assert_eq!(
                meta["io.modelcontextprotocol/clientInfo"]["name"],
                "mcpwarp-desktop"
            );
        }
        assert!(n > 0, "no {rpc_method} was sent");
    }

    fn assert_ok(o: Outcome, via: Via, name: &str, protocol: &str, tools: &[&str]) {
        match (o, via) {
            (Outcome::Ok(info, listed), _) => {
                assert_eq!(info.name.as_deref(), Some(name));
                assert_eq!(info.protocol_version.as_deref(), Some(protocol));
                match via {
                    Via::Probe => assert_eq!(listed, None),
                    Via::Tools => assert_eq!(
                        listed.as_deref(),
                        Some(
                            tools
                                .iter()
                                .map(|t| t.to_string())
                                .collect::<Vec<_>>()
                                .as_slice()
                        )
                    ),
                }
            }
            (o, via) => panic!("{via:?}: {o:?}"),
        }
    }

    #[tokio::test]
    async fn a_2026_only_server_is_found_by_discover() {
        for via in BOTH {
            let server = MockServer::start().await;
            modern_tools(&server).await;
            on_method(&server, "initialize", rpc_error(400, -32601, json!(null))).await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "modern", "2026-07-28", &["a", "b", "c"]);
            assert_stateless(&server, "server/discover", "2026-07-28").await;
            let sent = sent(&server).await;
            assert!(!sent.iter().any(|m| m == "initialize"), "{via:?}: {sent:?}");
            match via {
                Via::Probe => assert_eq!(sent, ["server/discover"]),
                Via::Tools => {
                    assert_stateless(&server, "tools/list", "2026-07-28").await;
                    assert_eq!(
                        sent,
                        ["server/discover", "tools/list", "tools/list"],
                        "no initialized, no DELETE"
                    );
                }
            }
        }
    }

    #[tokio::test]
    async fn a_2025_only_server_falls_back_on_method_not_found() {
        for via in BOTH {
            for status in [404, 200] {
                let server = MockServer::start().await;
                on_method(
                    &server,
                    "server/discover",
                    rpc_error(status, -32601, json!(null)),
                )
                .await;
                legacy_server(&server, "old").await;
                let o = run(via, &url(&server)).await;
                assert_ok(o, via, "old", "2025-06-18", &["echo"]);
                let sent = sent(&server).await;
                assert_eq!(
                    sent[..2],
                    ["server/discover", "initialize"],
                    "{via:?} {status}"
                );
                assert_eq!(sent.last().unwrap(), "DELETE");
            }
        }
    }

    #[tokio::test]
    async fn a_dual_server_is_taken_modern() {
        for via in BOTH {
            let server = MockServer::start().await;
            modern_tools(&server).await;
            legacy_server(&server, "old").await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "modern", "2026-07-28", &["a", "b", "c"]);
            assert!(!sent(&server).await.iter().any(|m| m == "initialize"));
        }
    }

    #[tokio::test]
    async fn discover_without_server_info_is_still_a_server() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {"supportedVersions": ["2026-07-28"], "capabilities": {}}
                })),
            )
            .await;
            on_method(
                &server,
                "tools/list",
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 2, "result": {"tools": []}
                })),
            )
            .await;
            match run(via, &url(&server)).await {
                Outcome::Ok(info, _) => assert_eq!(
                    info,
                    McpServerInfo {
                        name: None,
                        version: None,
                        protocol_version: Some("2026-07-28".into())
                    }
                ),
                o => panic!("{via:?}: {o:?}"),
            }
        }
    }

    #[tokio::test]
    async fn a_non_mcp_endpoint_is_not_mcp_after_both_attempts() {
        for via in BOTH {
            for resp in [
                ResponseTemplate::new(200).set_body_raw("<html></html>", "text/html"),
                ResponseTemplate::new(404),
            ] {
                let server = MockServer::start().await;
                Mock::given(method("POST"))
                    .respond_with(resp)
                    .mount(&server)
                    .await;
                let o = run(via, &url(&server)).await;
                assert!(matches!(o, Outcome::NotMcp(_)), "{via:?}: {o:?}");
                assert_eq!(sent(&server).await.len(), 2);
            }
        }
    }

    #[tokio::test]
    async fn a_modern_server_refused_quickly_while_booting_is_found_by_the_second_discover() {
        for via in BOTH {
            let server = MockServer::start().await;
            // Not a timeout: an answer, as the stdio bridge gives while it
            // takes a booting child for a legacy one.
            Mock::given(method("POST"))
                .and(body_string_contains("\"method\":\"server/discover\""))
                .respond_with(rpc_error(400, -32600, json!(null)))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            modern_tools(&server).await;
            on_method(&server, "initialize", rpc_error(400, -32601, json!(null))).await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "modern", "2026-07-28", &["a", "b", "c"]);
            let sent = sent(&server).await;
            assert_eq!(
                sent[..3],
                ["server/discover", "initialize", "server/discover"]
            );
        }
    }

    #[tokio::test]
    async fn an_unsupported_version_with_a_legacy_one_falls_to_initialize() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                rpc_error(
                    400,
                    -32022,
                    json!({"supported": ["2025-06-18", "2025-03-26"], "requested": "2026-07-28"}),
                ),
            )
            .await;
            legacy_server(&server, "old").await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "old", "2025-06-18", &["echo"]);
            assert_eq!(sent(&server).await[..2], ["server/discover", "initialize"]);
        }
    }

    #[tokio::test]
    async fn an_unsupported_version_with_only_newer_ones_retries_discover_once() {
        for via in BOTH {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("\"method\":\"server/discover\""))
                .and(body_string_contains(
                    "\"io.modelcontextprotocol/protocolVersion\":\"2027-01-01\"",
                ))
                .respond_with(ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 1,
                    "result": {"supportedVersions": ["2027-01-01"], "capabilities": {},
                               "_meta": {"io.modelcontextprotocol/serverInfo": {"name": "future"}}}
                })))
                .mount(&server)
                .await;
            on_method(
                &server,
                "server/discover",
                rpc_error(
                    400,
                    -32022,
                    json!({"supported": ["2027-01-01"], "requested": "2026-07-28"}),
                ),
            )
            .await;
            on_method(
                &server,
                "tools/list",
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "f"}]}
                })),
            )
            .await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "future", "2027-01-01", &["f"]);
            let sent = sent(&server).await;
            assert_eq!(sent.iter().filter(|m| *m == "server/discover").count(), 2);
            assert!(!sent.iter().any(|m| m == "initialize"), "{sent:?}");
            if let Via::Tools = via {
                assert_stateless(&server, "tools/list", "2027-01-01").await;
            }
        }
    }

    /// A modern server that turned the probe down: the plain probe still
    /// calls it MCP (to relay to); listing tools can't work.
    fn assert_refused(o: Outcome, via: Via, protocol: &str, detail: &str) {
        match (via, o) {
            (Via::Probe, Outcome::Ok(info, None)) => assert_eq!(
                info,
                McpServerInfo {
                    name: None,
                    version: None,
                    protocol_version: Some(protocol.into())
                }
            ),
            (Via::Tools, Outcome::NotMcp(d)) => assert!(d.contains(detail), "{d}"),
            (via, o) => panic!("{via:?}: {o:?}"),
        }
    }

    #[tokio::test]
    async fn a_second_unsupported_version_is_reported_without_initialize() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                rpc_error(
                    400,
                    -32022,
                    json!({"supported": ["2027-01-01"], "requested": "2026-07-28"}),
                ),
            )
            .await;
            legacy_server(&server, "old").await;
            let o = run(via, &url(&server)).await;
            assert_refused(o, via, "2027-01-01", "right after naming it as supported");
            assert_eq!(sent(&server).await, ["server/discover", "server/discover"]);
        }
    }

    #[tokio::test]
    async fn a_modern_rejection_does_not_fall_back() {
        for via in BOTH {
            for code in [-32020, -32021] {
                let server = MockServer::start().await;
                on_method(&server, "server/discover", rpc_error(400, code, json!({}))).await;
                legacy_server(&server, "old").await;
                let o = run(via, &url(&server)).await;
                assert_refused(o, via, "2026-07-28", &code.to_string());
                assert_eq!(sent(&server).await, ["server/discover"]);
            }
        }
    }

    #[tokio::test]
    async fn a_modern_rejection_ends_discovery_at_the_first_path() {
        let server = MockServer::start().await;
        on_method(
            &server,
            "server/discover",
            rpc_error(400, -32020, json!({})),
        )
        .await;
        let d = discover_with(&client(), &server.uri()).await;
        assert!(matches!(d.result, ProbeResult::Ok(_)), "{d:?}");
        assert_eq!(d.tried, [format!("{}/mcp", server.uri())]);
    }

    #[tokio::test]
    async fn the_commonest_legacy_answer_to_discover_falls_back() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                rpc_error(400, -32000, json!(null)),
            )
            .await;
            legacy_server(&server, "old").await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "old", "2025-06-18", &["echo"]);
            assert_eq!(sent(&server).await[..2], ["server/discover", "initialize"]);
        }
    }

    #[tokio::test]
    async fn a_legacy_server_that_hangs_up_on_discover_falls_back() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let base = format!("http://{}/mcp", listener.local_addr().unwrap());
        tokio::spawn(async move {
            while let Ok((mut sock, _)) = listener.accept().await {
                let mut raw = Vec::new();
                loop {
                    let mut chunk = [0u8; 4096];
                    match sock.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => raw.extend_from_slice(&chunk[..n]),
                    }
                    let text = String::from_utf8_lossy(&raw);
                    if let Some((head, body)) = text.split_once("\r\n\r\n") {
                        let want = head
                            .lines()
                            .find_map(|l| {
                                let (k, v) = l.split_once(':')?;
                                k.eq_ignore_ascii_case("content-length")
                                    .then(|| v.trim().parse::<usize>().ok())?
                            })
                            .unwrap_or(0);
                        if body.len() >= want {
                            break;
                        }
                    }
                }
                let req = String::from_utf8_lossy(&raw).into_owned();
                let (status, extra, body) = if req.contains("\"method\":\"server/discover\"") {
                    continue;
                } else if req.contains("\"method\":\"initialize\"") {
                    (
                        "200 OK",
                        "content-type: application/json\r\nmcp-session-id: s1\r\n",
                        r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-06-18","serverInfo":{"name":"rude"}}}"#,
                    )
                } else if req.contains("\"method\":\"tools/list\"") {
                    (
                        "200 OK",
                        "content-type: application/json\r\n",
                        r#"{"jsonrpc":"2.0","id":2,"result":{"tools":[{"name":"echo"}]}}"#,
                    )
                } else {
                    ("202 Accepted", "", "")
                };
                let reply = format!(
                    "HTTP/1.1 {status}\r\n{extra}content-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = sock.write_all(reply.as_bytes()).await;
            }
        });
        for via in BOTH {
            let o = run(via, &base).await;
            assert_ok(o, via, "rude", "2025-06-18", &["echo"]);
        }
    }

    #[tokio::test]
    async fn a_slow_2026_server_that_times_out_twice_is_a_timeout() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                discover_ok("slow").set_delay(Duration::from_secs(30)),
            )
            .await;
            on_method(&server, "initialize", rpc_error(200, -32600, json!(null))).await;
            let o = run(via, &url(&server)).await;
            match (via, o) {
                (Via::Probe, Outcome::Unreachable) | (Via::Tools, Outcome::Timeout) => {}
                (via, o) => panic!("{via:?}: {o:?}"),
            }
            assert_eq!(
                sent(&server).await[..3],
                ["server/discover", "initialize", "server/discover"]
            );
        }
    }

    #[tokio::test]
    async fn discover_over_sse() {
        for via in BOTH {
            let server = MockServer::start().await;
            let event = format!("event: message\ndata: {}\n\n", discover_result("streamed"));
            on_method(
                &server,
                "server/discover",
                ResponseTemplate::new(200).set_body_raw(event, "text/event-stream"),
            )
            .await;
            on_method(
                &server,
                "tools/list",
                ResponseTemplate::new(200).set_body_raw(
                    "data: {\"jsonrpc\":\"2.0\",\"id\":2,\"result\":{\"tools\":[{\"name\":\"s\"}]}}\n\n",
                    "text/event-stream",
                ),
            )
            .await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "streamed", "2026-07-28", &["s"]);
        }
    }

    #[tokio::test]
    async fn a_server_that_ignores_discover_is_taken_legacy() {
        for via in BOTH {
            let server = MockServer::start().await;
            on_method(
                &server,
                "server/discover",
                ResponseTemplate::new(200).set_delay(Duration::from_secs(30)),
            )
            .await;
            legacy_server(&server, "quiet").await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "quiet", "2025-06-18", &["echo"]);
            let sent = sent(&server).await;
            assert_eq!(sent[..2], ["server/discover", "initialize"]);
        }
    }

    #[tokio::test]
    async fn a_slow_2026_server_is_not_reported_not_mcp() {
        for via in BOTH {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .and(body_string_contains("\"method\":\"server/discover\""))
                .respond_with(discover_ok("slow").set_delay(Duration::from_secs(30)))
                .up_to_n_times(1)
                .mount(&server)
                .await;
            on_method(&server, "server/discover", discover_ok("slow")).await;
            on_method(&server, "initialize", rpc_error(200, -32600, json!(null))).await;
            on_method(
                &server,
                "tools/list",
                ResponseTemplate::new(200).set_body_json(json!({
                    "jsonrpc": "2.0", "id": 2, "result": {"tools": [{"name": "t"}]}
                })),
            )
            .await;
            let o = run(via, &url(&server)).await;
            assert_ok(o, via, "slow", "2026-07-28", &["t"]);
            assert_eq!(
                sent(&server).await[..3],
                ["server/discover", "initialize", "server/discover"]
            );
        }
    }

    #[tokio::test]
    async fn a_dead_port_costs_one_attempt() {
        // Production budgets: a refusal can take ~2 s on Windows, and must
        // still read as a refusal, not as a discover that timed out.
        let port = crate::processes::web::free_port().unwrap();
        let url = format!("http://127.0.0.1:{port}/mcp");
        let started = Instant::now();
        let r = probe_budgeted(&client(), &url, PROBE_TIMEOUT, DISCOVER_PROBE_TIMEOUT).await;
        assert!(matches!(r, ProbeResult::Unreachable { .. }), "{r:?}");
        assert!(
            started.elapsed() < DISCOVER_PROBE_TIMEOUT,
            "{:?}",
            started.elapsed()
        );
        let started = Instant::now();
        let t = probe_tools(&url, ToolsTimeouts::default(), |_| {}).await;
        assert!(matches!(t, Err(ToolsError::Unreachable { .. })), "{t:?}");
        assert!(
            started.elapsed() < DISCOVER_TOOLS_TIMEOUT,
            "{:?}",
            started.elapsed()
        );
    }
}
