//! "Does this local URL speak MCP?": POST an `initialize` and look at the answer.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

/// MCP revision sent in the probe's `initialize`.
pub const PROBE_PROTOCOL_VERSION: &str = "2025-06-18";
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const MAX_PROBE_BODY: usize = 1024 * 1024;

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

/// Probes `url` with a JSON-RPC `initialize`. Ends the MCP session it opens,
/// if any, best-effort.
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
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROBE_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "mcpwarp-desktop", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let resp = match client
        .post(url)
        .timeout(PROBE_TIMEOUT)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(init.to_string())
        .send()
        .await
    {
        Ok(r) => r,
        Err(e) => {
            return ProbeResult::Unreachable {
                detail: error_chain(&e),
            };
        }
    };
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

    let message = read_message(resp, &content_type).await;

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
        let _ = client
            .delete(url)
            .timeout(Duration::from_secs(2))
            .header("mcp-session-id", id)
            .send()
            .await;
    }
    result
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
async fn read_message(resp: reqwest::Response, content_type: &str) -> Option<Value> {
    read_message_capped(resp, content_type, MAX_PROBE_BODY).await
}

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
    /// For the `initialize` result. The package test uses its own, shorter
    /// `processes::package_test::HELLO_TIMEOUT`.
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
    /// `initialize`.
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

/// `initialize`, `notifications/initialized`, `tools/list` (following
/// `nextCursor`, at most [`MAX_TOOL_PAGES`] pages), then `DELETE` of the
/// session. For the package test step, through the bridge's loopback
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
    let init = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "initialize",
        "params": {
            "protocolVersion": PROBE_PROTOCOL_VERSION,
            "capabilities": {},
            "clientInfo": {"name": "mcpwarp-desktop", "version": env!("CARGO_PKG_VERSION")},
        },
    });
    let (session, msg) = rpc(&client, url, &init, None, timeouts.hello, MAX_PROBE_BODY)
        .await
        .map_err(|e| e.into_tools(ToolsPhase::Hello))?;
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
    let result = list_tools(&client, url, session.as_deref(), timeouts, &mut on_phase).await;
    if let Some(id) = session {
        let _ = client
            .delete(url)
            .timeout(Duration::from_secs(2))
            .header("mcp-session-id", id)
            .send()
            .await;
    }
    result.map(|tools| ToolsInfo { info, tools })
}

async fn list_tools(
    client: &reqwest::Client,
    url: &str,
    session: Option<&str>,
    timeouts: ToolsTimeouts,
    on_phase: &mut impl FnMut(ToolsPhase),
) -> Result<Vec<String>, ToolsError> {
    let initialized = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
    // Best effort: a 202 with no body, nothing to read.
    let mut req = client
        .post(url)
        .timeout(timeouts.list)
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(initialized.to_string());
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    let _ = req.send().await;
    on_phase(ToolsPhase::Listing);
    let mut tools = Vec::new();
    let mut cursor: Option<String> = None;
    for page in 0..MAX_TOOL_PAGES {
        let mut params = json!({});
        if let Some(c) = &cursor {
            params["cursor"] = json!(c);
        }
        let body =
            json!({"jsonrpc": "2.0", "id": 2 + page, "method": "tools/list", "params": params});
        let (_, msg) = rpc(client, url, &body, session, timeouts.list, MAX_TOOLS_BODY)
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
    Status(u16),
}

impl RpcError {
    fn into_tools(self, phase: ToolsPhase) -> ToolsError {
        match self {
            Self::Timeout => ToolsError::Timeout { phase },
            Self::Http(detail) => ToolsError::Unreachable { detail },
            Self::Status(s) => ToolsError::NotMcp {
                detail: format!("HTTP {s}"),
            },
        }
    }
}

/// One JSON-RPC request; the session id from the response headers and
/// the response message.
async fn rpc(
    client: &reqwest::Client,
    url: &str,
    body: &Value,
    session: Option<&str>,
    timeout: Duration,
    cap: usize,
) -> Result<(Option<String>, Option<Value>), RpcError> {
    // reqwest's own timeout a little later than ours, so a stream that's
    // still pinging at the deadline reads as a timeout below, not as a
    // body that ended without an answer.
    let mut req = client
        .post(url)
        .timeout(timeout + Duration::from_secs(5))
        .header("accept", "application/json, text/event-stream")
        .header("content-type", "application/json")
        .body(body.to_string());
    if let Some(s) = session {
        req = req.header("mcp-session-id", s);
    }
    let send = async {
        let resp = req.send().await.map_err(|e| {
            if e.is_timeout() {
                RpcError::Timeout
            } else {
                RpcError::Http(error_chain(&e))
            }
        })?;
        let status = resp.status().as_u16();
        if !(200..300).contains(&status) {
            return Err(RpcError::Status(status));
        }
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
        Ok((session, read_message_capped(resp, &content_type, cap).await))
    };
    // The client's timeout also covers the body, but a stream that keeps
    // sending pings must not outlive it either.
    tokio::time::timeout(timeout, send)
        .await
        .unwrap_or(Err(RpcError::Timeout))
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
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let r = probe_with(&client(), &format!("http://{addr}/mcp")).await;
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
            .expect(1)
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
        let addr = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap();
        let d = discover_with(&client(), &format!("http://{addr}")).await;
        assert!(matches!(d.result, ProbeResult::Unreachable { .. }), "{d:?}");
        assert_eq!(d.tried, [format!("http://{addr}/mcp")]);
    }

    #[tokio::test]
    async fn rejects_what_config_rejects() {
        for url in ["https://127.0.0.1:3000/mcp", "not a url", "file:///tmp/x"] {
            let r = probe_with(&client(), url).await;
            assert!(matches!(r, ProbeResult::Invalid { .. }), "{url}: {r:?}");
        }
    }
}
