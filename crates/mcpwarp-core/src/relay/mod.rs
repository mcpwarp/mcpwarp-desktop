//! Serves server-opened ws-mixer streams: one raw HTTP/1.1 request in, one
//! raw HTTP/1.1 response out, forwarded to the local target picked by `Host`.

mod body;
mod chunked;

use std::collections::HashMap;
use std::io;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use bytes::{Bytes, BytesMut};
use http::header::{self, HeaderName, HeaderValue};
use http::{Method, StatusCode};
use http_body_util::BodyExt;
use hyper_util::client::legacy::Client;
use hyper_util::client::legacy::connect::HttpConnector;
use hyper_util::rt::TokioExecutor;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;
use url::Url;
use ws_mixer::{Stream, StreamReadHalf, StreamWriteHalf};

pub(crate) use body::RelayBody;
pub(crate) use chunked::ChunkedDecoder;

use crate::logs::LogBook;

/// Where one public hostname goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Local server name, for logs.
    pub name: String,
    /// Path of the public URL (`/mcp`); requests for exactly this path go to
    /// the target's path, everything else passes through unchanged.
    pub public_path: String,
    /// `None`: the server has no local HTTP target (502).
    pub target: Option<Url>,
    /// `false`: paused locally or disabled on the dashboard (503).
    pub enabled: bool,
    /// Set while a server that runs here has nothing listening (a web
    /// server child starting, restarting or stopped): 503 with
    /// `Retry-After`, and never a connection to its old port.
    pub down: Option<RouteDown>,
}

/// Why a route answers 503 for now, and when to try again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RouteDown {
    /// Public text: never local details.
    pub reason: String,
    /// Seconds.
    pub retry_after: u64,
}

/// Public hostname (lowercase, no port) → route. Shared by the engine,
/// which writes it, and every relay task, which reads it.
#[derive(Clone, Debug, Default)]
pub struct RouteTable(Arc<RwLock<HashMap<String, Route>>>);

impl RouteTable {
    pub fn get(&self, host: &str) -> Option<Route> {
        self.0
            .read()
            .unwrap_or_else(|e| e.into_inner())
            .get(host)
            .cloned()
    }

    pub fn insert(&self, host: String, route: Route) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .insert(host, route);
    }

    /// Removes every route for server `name`.
    pub fn remove_server(&self, name: &str) {
        self.0
            .write()
            .unwrap_or_else(|e| e.into_inner())
            .retain(|_, r| r.name != name);
    }

    /// Makes `route` the only route for its server, under one lock so no
    /// reader sees the server missing in between.
    pub fn set_server(&self, host: String, route: Route) {
        let mut map = self.0.write().unwrap_or_else(|e| e.into_inner());
        map.retain(|_, r| r.name != route.name);
        map.insert(host, route);
    }

    /// Updates every route for server `name` in place.
    pub fn update_server(&self, name: &str, f: impl Fn(&mut Route)) {
        let mut map = self.0.write().unwrap_or_else(|e| e.into_inner());
        map.values_mut().filter(|r| r.name == name).for_each(f);
    }

    pub fn snapshot(&self) -> HashMap<String, Route> {
        self.0.read().unwrap_or_else(|e| e.into_inner()).clone()
    }
}

/// Hostname and path of a public URL, as the relay keys them.
pub fn route_key(public_url: &str) -> Option<(String, String)> {
    let url = Url::parse(public_url).ok()?;
    let host = url.host_str()?.to_ascii_lowercase();
    Some((host, url.path().to_owned()))
}

#[derive(Clone, Debug)]
pub struct RelayConfig {
    pub head_limit: usize,
    pub head_timeout: Duration,
    pub connect_timeout: Duration,
    pub header_timeout: Duration,
    /// How long to keep reading a request after the response is done,
    /// waiting for the peer's half-close.
    pub drain_timeout: Duration,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            head_limit: 64 * 1024,
            head_timeout: Duration::from_secs(10),
            connect_timeout: Duration::from_secs(5),
            header_timeout: Duration::from_secs(30),
            drain_timeout: Duration::from_secs(30),
        }
    }
}

/// Cheap to clone; clones share the connection pool.
#[derive(Clone)]
pub struct Relay {
    routes: RouteTable,
    logs: LogBook,
    client: Client<HttpConnector, RelayBody>,
    cfg: Arc<RelayConfig>,
}

const MAX_HEADERS: usize = 128;

/// Hop-by-hop headers (RFC 9110 §7.6.1) plus the proxy ones.
const HOP_BY_HOP: [&str; 9] = [
    "connection",
    "keep-alive",
    "proxy-connection",
    "proxy-authenticate",
    "proxy-authorization",
    "te",
    "trailer",
    "transfer-encoding",
    "upgrade",
];

struct Head {
    method: Method,
    target: String,
    headers: Vec<(HeaderName, HeaderValue)>,
    /// Bytes read past the head: the start of the body.
    rest: BytesMut,
}

enum HeadError {
    TooLarge,
    Malformed(String),
    Io(io::Error),
}

enum Framing {
    None,
    Length(u64),
    Chunked,
}

/// The request-body task. Aborted on drop, so a relay task that is itself
/// aborted mid-request takes it along; [`detach`](Self::detach) lets it
/// finish draining instead.
struct Feeder(Option<tokio::task::JoinHandle<()>>);

impl Feeder {
    fn abort(mut self) {
        if let Some(t) = self.0.take() {
            t.abort();
        }
    }

    fn detach(mut self) {
        self.0 = None;
    }
}

impl Drop for Feeder {
    fn drop(&mut self) {
        if let Some(t) = self.0.take() {
            t.abort();
        }
    }
}

impl Relay {
    pub fn new(routes: RouteTable, logs: LogBook, cfg: RelayConfig) -> Self {
        let mut connector = HttpConnector::new();
        connector.set_connect_timeout(Some(cfg.connect_timeout));
        connector.set_nodelay(true);
        connector.enforce_http(true);
        let client = Client::builder(TokioExecutor::new())
            .pool_idle_timeout(Duration::from_secs(30))
            .build(connector);
        Self {
            routes,
            logs,
            client,
            cfg: Arc::new(cfg),
        }
    }

    pub fn routes(&self) -> &RouteTable {
        &self.routes
    }

    /// Handles one stream to completion.
    pub async fn serve(&self, stream: Stream) {
        let id = stream.id();
        let (mut rd, mut wr) = stream.into_split();
        let head = match tokio::time::timeout(
            self.cfg.head_timeout,
            read_head(&mut rd, self.cfg.head_limit),
        )
        .await
        {
            Ok(Ok(h)) => h,
            Ok(Err(HeadError::Io(e))) => {
                tracing::debug!(stream = id, error = %e, "stream failed before the request head");
                return;
            }
            Ok(Err(HeadError::TooLarge)) => {
                return self
                    .reject(
                        rd,
                        wr,
                        StatusCode::REQUEST_HEADER_FIELDS_TOO_LARGE,
                        "request head too large",
                    )
                    .await;
            }
            Ok(Err(HeadError::Malformed(m))) => {
                return self.reject(rd, wr, StatusCode::BAD_REQUEST, &m).await;
            }
            Err(_) => {
                return self
                    .reject(
                        rd,
                        wr,
                        StatusCode::REQUEST_TIMEOUT,
                        "request head timed out",
                    )
                    .await;
            }
        };

        let framing = match framing(&head.headers) {
            Ok(f) => f,
            Err(m) => return self.reject(rd, wr, StatusCode::BAD_REQUEST, m).await,
        };
        let Some(host) = request_host(&head) else {
            return self
                .reject(rd, wr, StatusCode::BAD_REQUEST, "missing Host header")
                .await;
        };
        let Some(route) = self.routes.get(&host) else {
            tracing::debug!(stream = id, host, "no route");
            return self
                .reject(rd, wr, StatusCode::NOT_FOUND, "no such server")
                .await;
        };
        let log_prefix = format!("{} {}", head.method, path_only(&head.target));
        if !route.enabled {
            self.logs
                .push(&route.name, format!("{log_prefix} → 503 server is paused"));
            return self
                .reject(rd, wr, StatusCode::SERVICE_UNAVAILABLE, "server is paused")
                .await;
        }
        if let Some(down) = &route.down {
            self.logs
                .push(&route.name, format!("{log_prefix} → 503 {}", down.reason));
            return self
                .reject_retry(
                    rd,
                    wr,
                    StatusCode::SERVICE_UNAVAILABLE,
                    &down.reason,
                    Some(down.retry_after),
                )
                .await;
        }
        let Some(target) = route.target.clone() else {
            self.logs
                .push(&route.name, format!("{log_prefix} → 502 no local target"));
            return self
                .reject(
                    rd,
                    wr,
                    StatusCode::BAD_GATEWAY,
                    "server has no local target",
                )
                .await;
        };

        // The target comes from the request line: `*`, a path without a
        // leading `/` and the like do not map to a URI.
        let Some(uri) = map_uri(&head.target, &route.public_path, &target)
            .and_then(|u| http::Uri::try_from(u).ok())
        else {
            self.logs.push(
                &route.name,
                format!("{log_prefix} → 400 invalid request target"),
            );
            return self
                .reject(rd, wr, StatusCode::BAD_REQUEST, "invalid request target")
                .await;
        };
        let is_head = head.method == Method::HEAD;
        let mut headers = http::HeaderMap::new();
        copy_request_headers(&head.headers, &mut headers, &framing);
        if let Ok(v) = HeaderValue::from_str(&authority(&target)) {
            headers.insert(header::HOST, v);
        }
        headers.insert(
            header::ACCEPT_ENCODING,
            HeaderValue::from_static("identity"),
        );

        let (body, feeder) = self.spawn_body_feeder(rd, head.rest, framing);
        let mut req = http::Request::new(body);
        *req.method_mut() = head.method.clone();
        *req.uri_mut() = uri;
        *req.headers_mut() = headers;

        let started = Instant::now();
        // Covers connecting too: the connector runs inside `request`.
        // Dropping the request future on a reset closes the local connection.
        let pending = tokio::time::timeout(self.cfg.header_timeout, self.client.request(req));
        let resp = tokio::select! {
            r = pending => r,
            reason = wr.closed() => {
                tracing::debug!(stream = id, ?reason, "stream ended before the response head");
                feeder.abort();
                return;
            }
        };
        let resp = match resp {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => {
                let (status, msg) = if is_timeout(&e) {
                    (
                        StatusCode::GATEWAY_TIMEOUT,
                        "local server did not answer in time",
                    )
                } else {
                    (StatusCode::BAD_GATEWAY, "local server is unreachable")
                };
                self.logs.push(
                    &route.name,
                    format!(
                        "{log_prefix} → {} {msg}: {}",
                        status.as_u16(),
                        error_chain(&e)
                    ),
                );
                write_error(&mut wr, status, msg).await;
                feeder.detach();
                return;
            }
            Err(_) => {
                self.logs.push(
                    &route.name,
                    format!(
                        "{log_prefix} → 504 no response headers within {:?}",
                        self.cfg.header_timeout
                    ),
                );
                write_error(
                    &mut wr,
                    StatusCode::GATEWAY_TIMEOUT,
                    "local server did not answer in time",
                )
                .await;
                feeder.detach();
                return;
            }
        };

        let status = resp.status();
        let no_body = is_head
            || status.is_informational()
            || status == StatusCode::NO_CONTENT
            || status == StatusCode::NOT_MODIFIED;
        let (parts, mut body) = resp.into_parts();
        let mut out = format!(
            "HTTP/1.1 {} {}\r\n",
            status.as_u16(),
            status.canonical_reason().unwrap_or("")
        )
        .into_bytes();
        let dropped = connection_tokens(&parts.headers);
        for (name, value) in &parts.headers {
            let n = name.as_str();
            if HOP_BY_HOP.contains(&n) || dropped.iter().any(|d| d == n) {
                continue;
            }
            if !no_body && n == "content-length" {
                continue;
            }
            out.extend_from_slice(n.as_bytes());
            out.extend_from_slice(b": ");
            out.extend_from_slice(value.as_bytes());
            out.extend_from_slice(b"\r\n");
        }
        if !no_body {
            out.extend_from_slice(b"transfer-encoding: chunked\r\n");
        }
        out.extend_from_slice(b"\r\n");
        self.logs.push(
            &route.name,
            format!(
                "{log_prefix} → {} ({} ms)",
                status.as_u16(),
                started.elapsed().as_millis()
            ),
        );

        if let Err(e) = write_flush(&mut wr, &out).await {
            tracing::debug!(stream = id, error = %e, "peer went away before the response head");
            feeder.abort();
            return;
        }
        if !no_body {
            loop {
                // Our write side is still open here, so this resolves only on
                // a reset or a lost connection, never on the peer's
                // half-close. Returning drops `body`, which closes the local
                // connection.
                let frame = tokio::select! {
                    f = body.frame() => f,
                    reason = wr.closed() => {
                        tracing::debug!(stream = id, ?reason, "stream ended mid-response");
                        feeder.abort();
                        return;
                    }
                };
                match frame {
                    None => break,
                    Some(Ok(frame)) => {
                        let Ok(data) = frame.into_data() else {
                            continue;
                        };
                        if data.is_empty() {
                            continue;
                        }
                        let mut chunk = format!("{:x}\r\n", data.len()).into_bytes();
                        chunk.extend_from_slice(&data);
                        chunk.extend_from_slice(b"\r\n");
                        if let Err(e) = write_flush(&mut wr, &chunk).await {
                            tracing::debug!(stream = id, error = %e, "peer went away mid-response");
                            feeder.abort();
                            return;
                        }
                    }
                    Some(Err(e)) => {
                        self.logs
                            .push(&route.name, format!("{log_prefix} response cut short: {e}"));
                        // Dropping both halves unclosed resets the stream, so
                        // the peer sees a truncated response, not a clean end.
                        feeder.abort();
                        return;
                    }
                }
            }
            if let Err(e) = write_flush(&mut wr, b"0\r\n\r\n").await {
                tracing::debug!(stream = id, error = %e, "peer went away at the end");
                feeder.abort();
                return;
            }
        }
        if let Err(e) = wr.shutdown().await {
            tracing::debug!(stream = id, error = %e, "close_write failed");
        }
        feeder.detach();
    }

    /// Reads the request body per `framing` into a channel body, then keeps
    /// reading until the peer half-closes so the stream ends cleanly.
    fn spawn_body_feeder(
        &self,
        mut rd: StreamReadHalf,
        mut buf: BytesMut,
        framing: Framing,
    ) -> (RelayBody, Feeder) {
        let drain_timeout = self.cfg.drain_timeout;
        let (tx, rx) = mpsc::channel::<io::Result<Bytes>>(8);
        let body = match framing {
            Framing::None | Framing::Length(0) => RelayBody::empty(),
            Framing::Length(n) => RelayBody::channel(rx, Some(n)),
            Framing::Chunked => RelayBody::channel(rx, None),
        };
        let task = tokio::spawn(async move {
            let result = match framing {
                Framing::None | Framing::Length(0) => Ok(()),
                Framing::Length(n) => feed_fixed(&mut rd, &mut buf, n, &tx).await,
                Framing::Chunked => feed_chunked(&mut rd, &mut buf, &tx).await,
            };
            if let Err(e) = result {
                let _ = tx.send(Err(e)).await;
                return;
            }
            drop(tx);
            let _ = tokio::time::timeout(drain_timeout, drain(&mut rd)).await;
        });
        (body, Feeder(Some(task)))
    }

    async fn reject(&self, rd: StreamReadHalf, wr: StreamWriteHalf, status: StatusCode, msg: &str) {
        self.reject_retry(rd, wr, status, msg, None).await;
    }

    async fn reject_retry(
        &self,
        mut rd: StreamReadHalf,
        mut wr: StreamWriteHalf,
        status: StatusCode,
        msg: &str,
        retry_after: Option<u64>,
    ) {
        write_error_retry(&mut wr, status, msg, retry_after).await;
        let _ = tokio::time::timeout(self.cfg.drain_timeout, drain(&mut rd)).await;
    }
}

async fn read_head<R: AsyncRead + Unpin>(rd: &mut R, limit: usize) -> Result<Head, HeadError> {
    let mut buf = BytesMut::with_capacity(4096);
    loop {
        if buf.len() >= limit {
            return Err(HeadError::TooLarge);
        }
        let want = (limit - buf.len()).min(16 * 1024);
        let mut chunk = vec![0u8; want];
        let n = rd.read(&mut chunk).await.map_err(HeadError::Io)?;
        if n == 0 {
            return Err(HeadError::Malformed(
                "request ended before the head was complete".into(),
            ));
        }
        buf.extend_from_slice(&chunk[..n]);

        let mut headers = [httparse::EMPTY_HEADER; MAX_HEADERS];
        let mut req = httparse::Request::new(&mut headers);
        match req.parse(&buf) {
            Ok(httparse::Status::Partial) => continue,
            Ok(httparse::Status::Complete(len)) => {
                let method = Method::from_bytes(req.method.unwrap_or("").as_bytes())
                    .map_err(|_| HeadError::Malformed("invalid method".into()))?;
                let target = req.path.unwrap_or("/").to_owned();
                let mut out = Vec::with_capacity(req.headers.len());
                for h in req.headers.iter() {
                    let name = HeaderName::from_bytes(h.name.as_bytes()).map_err(|_| {
                        HeadError::Malformed(format!("invalid header name {:?}", h.name))
                    })?;
                    let value = HeaderValue::from_bytes(h.value).map_err(|_| {
                        HeadError::Malformed(format!("invalid value for {}", h.name))
                    })?;
                    out.push((name, value));
                }
                let rest = buf.split_off(len);
                return Ok(Head {
                    method,
                    target,
                    headers: out,
                    rest,
                });
            }
            Err(httparse::Error::TooManyHeaders) => return Err(HeadError::TooLarge),
            Err(e) => return Err(HeadError::Malformed(format!("bad request head: {e}"))),
        }
    }
}

fn header_str<'a>(headers: &'a [(HeaderName, HeaderValue)], name: &HeaderName) -> Option<&'a str> {
    headers
        .iter()
        .find(|(n, _)| n == name)
        .and_then(|(_, v)| v.to_str().ok())
}

/// The request's host, lowercase and without a port.
fn request_host(head: &Head) -> Option<String> {
    let raw = match head
        .target
        .strip_prefix("http://")
        .or_else(|| head.target.strip_prefix("https://"))
    {
        Some(abs) => abs.split('/').next().unwrap_or(""),
        None => header_str(&head.headers, &header::HOST)?,
    };
    let raw = raw.trim();
    let host = if let Some(v6) = raw.strip_prefix('[') {
        v6.split(']').next().unwrap_or("")
    } else {
        raw.split(':').next().unwrap_or("")
    };
    (!host.is_empty()).then(|| host.trim_end_matches('.').to_ascii_lowercase())
}

fn framing(headers: &[(HeaderName, HeaderValue)]) -> Result<Framing, &'static str> {
    if let Some(te) = header_str(headers, &header::TRANSFER_ENCODING) {
        return if te
            .rsplit(',')
            .next()
            .is_some_and(|last| last.trim().eq_ignore_ascii_case("chunked"))
        {
            Ok(Framing::Chunked)
        } else {
            Err("unsupported transfer-encoding")
        };
    }
    let lengths: Vec<&HeaderValue> = headers
        .iter()
        .filter(|(n, _)| n == header::CONTENT_LENGTH)
        .map(|(_, v)| v)
        .collect();
    match lengths.as_slice() {
        [] => Ok(Framing::None),
        [v] => v
            .to_str()
            .ok()
            .and_then(|s| s.trim().parse().ok())
            .map(Framing::Length)
            .ok_or("invalid content-length"),
        _ => Err("multiple content-length headers"),
    }
}

/// Header names listed in `Connection`, lowercase.
fn connection_tokens(headers: &http::HeaderMap) -> Vec<String> {
    headers
        .get_all(header::CONNECTION)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(|t| t.trim().to_ascii_lowercase())
        .filter(|t| !t.is_empty())
        .collect()
}

fn copy_request_headers(
    src: &[(HeaderName, HeaderValue)],
    dst: &mut http::HeaderMap,
    framing: &Framing,
) {
    let mut conn = http::HeaderMap::new();
    for (n, v) in src.iter().filter(|(n, _)| n == header::CONNECTION) {
        conn.append(n.clone(), v.clone());
    }
    let dropped = connection_tokens(&conn);
    for (name, value) in src {
        let n = name.as_str();
        if HOP_BY_HOP.contains(&n)
            || dropped.iter().any(|d| d == n)
            || name == header::HOST
            || name == header::ACCEPT_ENCODING
            // The tunnel already sent the whole body; nothing to wait for.
            || name == header::EXPECT
            || (name == header::CONTENT_LENGTH && !matches!(framing, Framing::Length(_)))
        {
            continue;
        }
        dst.append(name.clone(), value.clone());
    }
}

/// `/mcp?x=1` with public path `/mcp` and target `http://h:1/api/mcp?k=v` →
/// `http://h:1/api/mcp?k=v&x=1`: the target's query is merged in, and the
/// inbound value wins when both name the same key. A target at `/` gets `/`.
/// Any other path passes through unchanged.
/// `None` unless `inbound` is in origin form (`/…`) or absolute form.
fn map_uri(inbound: &str, public_path: &str, target: &Url) -> Option<String> {
    let path_and_query = match inbound.find("://") {
        Some(i) => {
            let after = &inbound[i + 3..];
            after.find('/').map(|j| &after[j..]).unwrap_or("/")
        }
        None if inbound.starts_with('/') => inbound,
        None => return None,
    };
    let (path, query) = match path_and_query.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path_and_query, None),
    };
    let base = format!("{}://{}", target.scheme(), authority(target));
    if path == public_path {
        let path = target.path();
        Some(match merge_query(target.query(), query) {
            Some(q) => format!("{base}{path}?{q}"),
            None => format!("{base}{path}"),
        })
    } else {
        Some(format!("{base}{path_and_query}"))
    }
}

/// `target` pairs whose key `inbound` does not set, then all of `inbound`.
/// Pairs are kept as sent, without decoding.
fn merge_query(target: Option<&str>, inbound: Option<&str>) -> Option<String> {
    fn pairs(q: Option<&str>) -> impl Iterator<Item = &str> {
        q.into_iter()
            .flat_map(|q| q.split('&'))
            .filter(|p| !p.is_empty())
    }
    fn key(pair: &str) -> &str {
        pair.split('=').next().unwrap_or(pair)
    }
    let mut out: Vec<&str> = pairs(target)
        .filter(|t| !pairs(inbound).any(|i| key(i) == key(t)))
        .collect();
    out.extend(pairs(inbound));
    (!out.is_empty()).then(|| out.join("&"))
}

fn path_only(target: &str) -> &str {
    target.split('?').next().unwrap_or(target)
}

fn authority(url: &Url) -> String {
    let host = url.host_str().unwrap_or("localhost");
    let host = if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]")
    } else {
        host.to_owned()
    };
    match url.port() {
        Some(p) => format!("{host}:{p}"),
        None => host,
    }
}

fn is_timeout(e: &hyper_util::client::legacy::Error) -> bool {
    let mut src: Option<&(dyn std::error::Error + 'static)> = Some(e);
    while let Some(s) = src {
        if let Some(io) = s.downcast_ref::<io::Error>()
            && io.kind() == io::ErrorKind::TimedOut
        {
            return true;
        }
        src = s.source();
    }
    false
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

async fn write_flush(wr: &mut StreamWriteHalf, bytes: &[u8]) -> io::Result<()> {
    wr.write_all(bytes).await?;
    wr.flush().await
}

async fn write_error(wr: &mut StreamWriteHalf, status: StatusCode, msg: &str) {
    write_error_retry(wr, status, msg, None).await;
}

/// [`write_error`] with a `Retry-After` (seconds).
async fn write_error_retry(
    wr: &mut StreamWriteHalf,
    status: StatusCode,
    msg: &str,
    retry_after: Option<u64>,
) {
    let body = format!("{msg}\n");
    let retry = retry_after
        .map(|s| format!("retry-after: {s}\r\n"))
        .unwrap_or_default();
    let head = format!(
        "HTTP/1.1 {} {}\r\ncontent-type: text/plain; charset=utf-8\r\n{retry}content-length: {}\r\n\r\n",
        status.as_u16(),
        status.canonical_reason().unwrap_or(""),
        body.len()
    );
    let mut out = head.into_bytes();
    out.extend_from_slice(body.as_bytes());
    if write_flush(wr, &out).await.is_ok() {
        let _ = wr.shutdown().await;
    }
}

async fn read_more<R: AsyncRead + Unpin>(rd: &mut R, buf: &mut BytesMut) -> io::Result<()> {
    buf.reserve(16 * 1024);
    let n = rd.read_buf(buf).await?;
    if n == 0 {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "request body truncated",
        ));
    }
    Ok(())
}

async fn feed_fixed<R: AsyncRead + Unpin>(
    rd: &mut R,
    buf: &mut BytesMut,
    mut remaining: u64,
    tx: &mpsc::Sender<io::Result<Bytes>>,
) -> io::Result<()> {
    while remaining > 0 {
        if buf.is_empty() {
            read_more(rd, buf).await?;
        }
        let take = (buf.len() as u64).min(remaining) as usize;
        remaining -= take as u64;
        if tx.send(Ok(buf.split_to(take).freeze())).await.is_err() {
            return Ok(());
        }
    }
    Ok(())
}

async fn feed_chunked<R: AsyncRead + Unpin>(
    rd: &mut R,
    buf: &mut BytesMut,
    tx: &mpsc::Sender<io::Result<Bytes>>,
) -> io::Result<()> {
    let mut dec = ChunkedDecoder::default();
    let mut out = Vec::new();
    loop {
        let done = dec.decode(buf, &mut out)?;
        for chunk in out.drain(..) {
            if tx.send(Ok(chunk)).await.is_err() {
                return Ok(());
            }
        }
        if done {
            return Ok(());
        }
        read_more(rd, buf).await?;
    }
}

async fn drain<R: AsyncRead + Unpin>(rd: &mut R) {
    let mut sink = [0u8; 8192];
    while let Ok(n) = rd.read(&mut sink).await {
        if n == 0 {
            break;
        }
    }
}

#[cfg(test)]
mod tests;
