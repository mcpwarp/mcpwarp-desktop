//! Serves server-opened ws-mixer streams. The HTTP side is the SDK's
//! (`ws_mixer_mcpwarp::bridge::serve_stream`: head limits, `/mcp` only,
//! buffered body, response framing); this module picks the local server by
//! `Host` and forwards to it through a cached `Target`.

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use bytes::Bytes;
use http::{Request, Response, StatusCode, header};
use http_body_util::Full;
use tower_service::Service;
use url::Url;
use ws_mixer::Stream;
use ws_mixer_mcpwarp::bridge::{
    BoxError, DEFAULT_TARGET_TIMEOUT, RegistrationState, RequestBody, RequestInfo, ServeContext,
    ServeState, Target, TargetBody, TargetReply, serve_stream, target_reply,
};

use crate::logs::LogBook;

/// Where one public hostname goes.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Route {
    /// Local server name, for logs and the target cache.
    pub name: String,
    /// `None`: the server has no local HTTP target (502).
    pub target: Option<Url>,
    /// Set while paused here or disabled on the dashboard (503).
    pub off: Option<Off>,
    /// Set while a server that runs here has nothing listening (a web
    /// server child starting, restarting or stopped): 503 with
    /// `Retry-After`, and never a connection to its old port.
    pub down: Option<RouteDown>,
    /// Another connection took this name (`conflict`, MCPWARP.md §3.3):
    /// its streams are reset, not answered, until it registers here again.
    pub taken_over: bool,
}

/// Who turned a route off.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Off {
    /// Paused in this app.
    Paused,
    /// Disabled on the mcpwarp dashboard.
    Dashboard,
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
/// which writes it, and every request, which reads it.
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

/// The hostname of a public URL, as the relay keys it.
pub fn route_host(public_url: &str) -> Option<String> {
    let url = Url::parse(public_url).ok()?;
    Some(normalize_host(url.host_str()?))
}

fn normalize_host(host: &str) -> String {
    host.trim_end_matches('.').to_ascii_lowercase()
}

/// The route key of a received `Host` header, which keeps case and port.
fn request_host(host: &str) -> String {
    normalize_host(host.rsplit_once(':').map_or(host, |(name, _port)| name))
}

fn off_reason(off: Off) -> &'static str {
    match off {
        Off::Paused => "server is paused",
        Off::Dashboard => "disabled on the dashboard",
    }
}

/// The SDK's state for one request, read after the head and before the
/// body (MCPWARP.md §4.4): a taken-over host is reset (row 0) and a turned
/// off one answered `503` (row 3) without reading its body. Anything else,
/// an unknown host included, goes on to `Dispatch`.
fn request_state(routes: &RouteTable, logs: &LogBook, req: &RequestInfo<'_>) -> ServeState {
    let registered = ServeState::new(RegistrationState::Registered);
    let Some(route) = routes.get(&request_host(req.host())) else {
        return registered;
    };
    if route.taken_over {
        tracing::debug!(
            name = route.name,
            "resetting a stream for a taken-over name"
        );
        return registered.conflict(true);
    }
    let Some(off) = route.off else {
        return registered;
    };
    // Other paths are the SDK's 404 (row 2 comes first).
    if req.target().split('?').next() == Some("/mcp") {
        logs.push(
            &route.name,
            format!("{} /mcp → 503 {}", req.method(), off_reason(off)),
        );
    }
    RegistrationState::Disabled.into()
}

#[derive(Clone, Debug)]
pub struct RelayConfig {
    /// How long a local server has to send its response headers (504).
    pub target_timeout: Duration,
    /// The SDK's request head deadline. Its spec value is 10 s; tests
    /// shorten it.
    pub head_deadline: Option<Duration>,
}

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            target_timeout: DEFAULT_TARGET_TIMEOUT,
            head_deadline: None,
        }
    }
}

/// Cheap to clone; clones share the routes and the target cache.
#[derive(Clone)]
pub struct Relay {
    ctx: ServeContext,
    dispatch: Dispatch,
    taken_over: Arc<AtomicBool>,
}

impl Relay {
    pub fn new(routes: RouteTable, logs: LogBook, cfg: RelayConfig) -> Self {
        let taken_over = Arc::new(AtomicBool::new(false));
        let flag = taken_over.clone();
        let (state_routes, state_logs) = (routes.clone(), logs.clone());
        let mut ctx = ServeContext::new(move || {
            ServeState::new(RegistrationState::Registered).conflict(flag.load(Ordering::Relaxed))
        })
        .state_for_request(move |req| request_state(&state_routes, &state_logs, req))
        .on_error(|e| tracing::warn!(error = %e, "serving a tunnel request failed"));
        if let Some(d) = cfg.head_deadline {
            ctx = ctx.head_deadline(d);
        }
        Self {
            ctx,
            dispatch: Dispatch(Arc::new(Inner {
                routes,
                logs,
                timeout: cfg.target_timeout,
                targets: Mutex::new(HashMap::new()),
            })),
            taken_over,
        }
    }

    pub fn routes(&self) -> &RouteTable {
        &self.dispatch.0.routes
    }

    /// Handles one stream to completion. Dropping the future drops the
    /// local request and resets the stream.
    pub fn serve(&self, stream: Stream) -> impl Future<Output = ()> + Send + 'static {
        serve_stream(stream, &self.ctx, &self.dispatch)
    }

    /// The whole connection was taken over: every stream that arrives from
    /// now on is reset (MCPWARP.md §3.3).
    pub fn set_taken_over(&self, taken_over: bool) {
        self.taken_over.store(taken_over, Ordering::Relaxed);
    }

    /// Drops the cached target of a removed server.
    pub fn forget(&self, name: &str) {
        self.dispatch.0.lock_targets().remove(name);
    }
}

struct Inner {
    routes: RouteTable,
    logs: LogBook,
    timeout: Duration,
    /// Server name → the local URL its `Target` was built for. A `Target`
    /// holds a connection pool, so it is reused until the URL changes.
    targets: Mutex<HashMap<String, (Url, Target)>>,
}

impl Inner {
    fn lock_targets(&self) -> std::sync::MutexGuard<'_, HashMap<String, (Url, Target)>> {
        self.targets.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn target(&self, name: &str, url: &Url) -> Option<Target> {
        let mut targets = self.lock_targets();
        if let Some((cached, t)) = targets.get(name)
            && cached == url
        {
            return Some(t.clone());
        }
        let uri = url.as_str().parse().ok()?;
        let t = Target::try_new(uri, self.timeout).ok()?;
        targets.insert(name.to_owned(), (url.clone(), t.clone()));
        Some(t)
    }

    async fn handle(&self, req: Request<RequestBody>) -> Result<Response<TargetBody>, BoxError> {
        let host = normalize_host(req.uri().host().unwrap_or_default());
        // `taken_over` and `off` are normally settled by `request_state`;
        // here they cover a route that changed while the body was read.
        let Some(route) = self.routes.get(&host).filter(|r| !r.taken_over) else {
            tracing::debug!(host, "no route");
            return json_error(StatusCode::NOT_FOUND, "not_found");
        };
        let line = format!("{} {}", req.method(), req.uri().path());
        if let Some(off) = route.off {
            self.logs
                .push(&route.name, format!("{line} → 503 {}", off_reason(off)));
            return json_error(StatusCode::SERVICE_UNAVAILABLE, "service disabled");
        }
        if let Some(down) = &route.down {
            self.logs
                .push(&route.name, format!("{line} → 503 {}", down.reason));
            let body = format!("{}\n", down.reason);
            return Ok(Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "text/plain; charset=utf-8")
                .header(header::RETRY_AFTER, down.retry_after)
                .header(header::CONTENT_LENGTH, body.len())
                .body(TargetBody::new(Full::new(Bytes::from(body))))?);
        }
        let Some(target) = route
            .target
            .as_ref()
            .and_then(|url| self.target(&route.name, url))
        else {
            self.logs
                .push(&route.name, format!("{line} → 502 no local target"));
            return json_error(StatusCode::BAD_GATEWAY, "local server unreachable");
        };
        let started = Instant::now();
        let resp = target.clone().call(req).await?;
        let status = resp.status();
        let note = match target_reply(&resp) {
            Some(TargetReply::Unreachable { .. }) => " local server is unreachable",
            Some(TargetReply::Timeout) => " local server did not answer in time",
            _ => "",
        };
        self.logs.push(
            &route.name,
            format!(
                "{line} → {}{note} ({} ms)",
                status.as_u16(),
                started.elapsed().as_millis()
            ),
        );
        Ok(resp)
    }
}

/// The `Host`-dispatching application handed to `serve_stream`. A tower
/// service, so it is a `bridge::Handler`.
#[derive(Clone)]
struct Dispatch(Arc<Inner>);

impl Service<Request<RequestBody>> for Dispatch {
    type Response = Response<TargetBody>;
    type Error = BoxError;
    type Future = Pin<Box<dyn Future<Output = Result<Self::Response, BoxError>> + Send>>;

    fn poll_ready(&mut self, _: &mut Context<'_>) -> Poll<Result<(), BoxError>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<RequestBody>) -> Self::Future {
        let inner = self.0.clone();
        Box::pin(async move { inner.handle(req).await })
    }
}

/// `{"error":"<message>"}`, the SDK's error body (MCPWARP.md §4.5), as an
/// app response.
fn json_error(status: StatusCode, message: &str) -> Result<Response<TargetBody>, BoxError> {
    let body = serde_json::json!({ "error": message }).to_string();
    Ok(Response::builder()
        .status(status)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, body.len())
        .body(TargetBody::new(Full::new(Bytes::from(body))))?)
}

#[cfg(test)]
mod tests;
