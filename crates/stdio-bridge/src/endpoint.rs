//! The loopback HTTP listener. It lives as long as its server stays
//! enabled, so a restarted child keeps the port and the relay's route never
//! goes stale; while no child runs it answers 503 with `Retry-After`.

use std::convert::Infallible;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use bytes::Bytes;
use http::header::{self, HeaderValue};
use http::{Request, Response, StatusCode};
use http_body_util::{BodyExt, Limited};
use hyper::body::Incoming;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use crate::body::Body;
use crate::pipe::{Bridge, plain};
use crate::{BridgeConfig, random_hex};

enum Slot {
    Down { reason: String, retry_after: u64 },
    Up(Bridge),
}

struct Inner {
    port: u16,
    /// `/<token>/mcp`: a random path, so other local processes can't guess it.
    path: String,
    host: String,
    cfg: BridgeConfig,
    slot: Mutex<Slot>,
}

/// Dropping it closes the listener and every connection on it.
pub struct Endpoint {
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        self.task.abort();
        if let Slot::Up(b) = &*self.inner.slot.lock().unwrap_or_else(|e| e.into_inner()) {
            b.close();
        }
    }
}

impl Endpoint {
    /// Binds `127.0.0.1:0` with a fresh token. Starts down ("starting").
    pub async fn bind(cfg: BridgeConfig) -> std::io::Result<Self> {
        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0))).await?;
        let port = listener.local_addr()?.port();
        let inner = Arc::new(Inner {
            port,
            path: format!("/{}/mcp", random_hex()),
            host: format!("127.0.0.1:{port}"),
            cfg,
            slot: Mutex::new(Slot::Down {
                reason: "The server is starting.".into(),
                retry_after: 1,
            }),
        });
        let task = tokio::spawn(accept_loop(listener, inner.clone()));
        Ok(Self { inner, task })
    }

    /// `http://127.0.0.1:<port>/<token>/mcp`.
    pub fn url(&self) -> String {
        format!("http://{}{}", self.inner.host, self.inner.path)
    }

    pub fn port(&self) -> u16 {
        self.inner.port
    }

    pub fn config(&self) -> &BridgeConfig {
        &self.inner.cfg
    }

    /// Serves requests through `bridge` from now on.
    pub fn attach(&self, bridge: Bridge) {
        let old = std::mem::replace(&mut *self.slot(), Slot::Up(bridge));
        if let Slot::Up(b) = old {
            b.close();
        }
    }

    /// No child: POSTs get 503 with `reason` and `Retry-After`.
    pub fn set_down(&self, reason: impl Into<String>, retry_after: Duration) {
        let old = std::mem::replace(
            &mut *self.slot(),
            Slot::Down {
                reason: reason.into(),
                retry_after: retry_after.as_secs_f64().ceil().max(1.0) as u64,
            },
        );
        if let Slot::Up(b) = old {
            b.close();
        }
    }

    fn slot(&self) -> std::sync::MutexGuard<'_, Slot> {
        self.inner.slot.lock().unwrap_or_else(|e| e.into_inner())
    }
}

async fn accept_loop(listener: TcpListener, inner: Arc<Inner>) {
    // Dropped with this task, which aborts every connection.
    let mut conns = JoinSet::new();
    loop {
        tokio::select! {
            r = listener.accept() => {
                let Ok((sock, _)) = r else {
                    // Out of file descriptors and the like: don't spin.
                    tokio::time::sleep(Duration::from_millis(50)).await;
                    continue;
                };
                let _ = sock.set_nodelay(true);
                let inner = inner.clone();
                conns.spawn(async move {
                    let svc = service_fn(move |req| {
                        let inner = inner.clone();
                        async move { Ok::<_, Infallible>(serve(&inner, req).await) }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(sock), svc)
                        .await;
                });
            }
            Some(_) = conns.join_next(), if !conns.is_empty() => {}
        }
    }
}

async fn serve(inner: &Inner, req: Request<Incoming>) -> Response<Body> {
    // The relay rewrites Host to the target authority. Anything else is a
    // browser on a rebound name or a local process guessing: refuse.
    let host_ok = req
        .headers()
        .get(header::HOST)
        .is_some_and(|h| h.as_bytes() == inner.host.as_bytes());
    if !host_ok {
        return plain(StatusCode::FORBIDDEN, "Forbidden.");
    }
    if req.uri().path() != inner.path {
        return plain(StatusCode::NOT_FOUND, "Not found.");
    }
    let too_big = req
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.parse::<u64>().ok())
        .is_some_and(|n| n > inner.cfg.max_body as u64);
    if too_big {
        return plain(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
    }
    let (parts, body) = req.into_parts();
    let bytes: Bytes = match Limited::new(body, inner.cfg.max_body).collect().await {
        Ok(c) => c.to_bytes(),
        Err(e)
            if e.downcast_ref::<http_body_util::LengthLimitError>()
                .is_some() =>
        {
            return plain(StatusCode::PAYLOAD_TOO_LARGE, "Request body too large.");
        }
        Err(_) => return plain(StatusCode::BAD_REQUEST, "Couldn't read the request body."),
    };
    let req = Request::from_parts(parts, bytes);
    let (bridge, down) = {
        let slot = inner.slot.lock().unwrap_or_else(|e| e.into_inner());
        match &*slot {
            Slot::Up(b) if !b.is_closed() => (Some(b.clone()), None),
            Slot::Up(_) => (None, Some(("The server is restarting.".to_owned(), 1))),
            Slot::Down {
                reason,
                retry_after,
            } => (None, Some((reason.clone(), *retry_after))),
        }
    };
    let mut resp = match bridge {
        Some(b) => b.handle(req).await,
        None => {
            let (reason, _) = down.as_ref().expect("down when no bridge");
            plain(StatusCode::SERVICE_UNAVAILABLE, reason)
        }
    };
    if resp.status() == StatusCode::SERVICE_UNAVAILABLE
        && !resp.headers().contains_key(header::RETRY_AFTER)
    {
        let secs = down.map(|(_, s)| s).unwrap_or(1);
        resp.headers_mut()
            .insert(header::RETRY_AFTER, HeaderValue::from(secs));
    }
    resp
}

#[cfg(test)]
mod tests;
