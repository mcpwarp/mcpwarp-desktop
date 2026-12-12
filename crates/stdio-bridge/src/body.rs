//! Response bodies and the sinks that feed SSE streams. A sink never makes
//! its sender wait: messages queue without bound up to a byte budget, and
//! a stream over budget is closed instead.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use bytes::Bytes;
use http_body::{Frame, SizeHint};
use serde_json::Value;
use tokio::sync::mpsc;
use tokio::time::Interval;

pub(crate) enum Item {
    Msg(Bytes),
    End,
}

/// The sending side of one response stream. Clones share the stream.
#[derive(Clone)]
pub(crate) struct Sink {
    tx: mpsc::UnboundedSender<Item>,
    queued: Arc<AtomicUsize>,
    closed: Arc<AtomicBool>,
    budget: usize,
    /// `false`: a JSON response; only the final response is delivered.
    pub(crate) sse: bool,
}

pub(crate) struct Stream {
    rx: mpsc::UnboundedReceiver<Item>,
    queued: Arc<AtomicUsize>,
}

impl Sink {
    pub(crate) fn new(budget: usize, sse: bool) -> (Self, Stream) {
        let (tx, rx) = mpsc::unbounded_channel();
        let queued = Arc::new(AtomicUsize::new(0));
        (
            Self {
                tx,
                queued: queued.clone(),
                closed: Arc::new(AtomicBool::new(false)),
                budget,
                sse,
            },
            Stream { rx, queued },
        )
    }

    /// Queues one message. `false` if the stream is gone or just went over
    /// its budget (and was closed). A message larger than the whole budget
    /// still goes out on an empty queue.
    pub(crate) fn send(&self, msg: &Value) -> bool {
        if self.is_closed() {
            return false;
        }
        let bytes = Bytes::from(serde_json::to_vec(msg).unwrap_or_default());
        let n = bytes.len();
        let before = self.queued.fetch_add(n, Ordering::SeqCst);
        if before > 0 && before + n > self.budget {
            self.queued.fetch_sub(n, Ordering::SeqCst);
            self.close();
            return false;
        }
        if self.tx.send(Item::Msg(bytes)).is_err() {
            self.closed.store(true, Ordering::SeqCst);
            return false;
        }
        true
    }

    /// Ends the stream after what is already queued.
    pub(crate) fn close(&self) {
        if !self.closed.swap(true, Ordering::SeqCst) {
            let _ = self.tx.send(Item::End);
        }
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst) || self.tx.is_closed()
    }

    pub(crate) fn same(&self, other: &Sink) -> bool {
        Arc::ptr_eq(&self.closed, &other.closed)
    }
}

impl Stream {
    /// The next message, or `None` once the stream ended.
    pub(crate) async fn next(&mut self) -> Option<Bytes> {
        match self.rx.recv().await {
            Some(Item::Msg(b)) => {
                self.queued.fetch_sub(b.len(), Ordering::SeqCst);
                Some(b)
            }
            Some(Item::End) | None => None,
        }
    }

    /// The next item as queued. The caller takes over the byte accounting:
    /// the message stays counted until [`SseBody::with_first`] emits it.
    pub(crate) async fn recv_item(&mut self) -> Option<Item> {
        self.rx.recv().await
    }
}

/// Runs a closure when dropped: tells the bridge a client went away.
pub(crate) struct DropGuard(Option<Box<dyn FnOnce() + Send + Sync>>);

impl DropGuard {
    pub(crate) fn new(f: impl FnOnce() + Send + Sync + 'static) -> Self {
        Self(Some(Box::new(f)))
    }

    /// Never runs the closure.
    pub(crate) fn disarm(mut self) {
        self.0 = None;
    }
}

impl Drop for DropGuard {
    fn drop(&mut self) {
        if let Some(f) = self.0.take() {
            f();
        }
    }
}

/// `event: message` per queued message, `: ping` while idle.
pub struct SseBody {
    stream: Stream,
    ping: Interval,
    done: bool,
    /// A message already taken off `stream`, to go out first.
    first: Option<Bytes>,
    _guard: Option<DropGuard>,
}

impl SseBody {
    pub(crate) fn new(stream: Stream, ping_every: Duration, guard: Option<DropGuard>) -> Self {
        let mut ping =
            tokio::time::interval_at(tokio::time::Instant::now() + ping_every, ping_every);
        ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        Self {
            stream,
            ping,
            done: false,
            first: None,
            _guard: guard,
        }
    }

    /// Sends `msg`, taken with [`Stream::recv_item`], before anything else.
    pub(crate) fn with_first(mut self, msg: Bytes) -> Self {
        self.first = Some(msg);
        self
    }

    /// A body over a stream whose end was already taken: no events at all.
    pub(crate) fn ended(mut self) -> Self {
        self.done = true;
        self
    }
}

fn sse_event(json: &[u8]) -> Bytes {
    let mut out = Vec::with_capacity(json.len() + 24);
    out.extend_from_slice(b"event: message\ndata: ");
    out.extend_from_slice(json);
    out.extend_from_slice(b"\n\n");
    Bytes::from(out)
}

/// A response body: fixed bytes, or an SSE stream.
pub enum Body {
    Full(Option<Bytes>),
    Sse(SseBody),
}

impl Body {
    pub(crate) fn empty() -> Self {
        Self::Full(None)
    }

    pub(crate) fn bytes(b: impl Into<Bytes>) -> Self {
        Self::Full(Some(b.into()))
    }
}

impl http_body::Body for Body {
    type Data = Bytes;
    type Error = Infallible;

    fn poll_frame(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Bytes>, Infallible>>> {
        match self.get_mut() {
            Body::Full(b) => Poll::Ready(b.take().map(|b| Ok(Frame::data(b)))),
            Body::Sse(s) => {
                if let Some(b) = s.first.take() {
                    s.stream.queued.fetch_sub(b.len(), Ordering::SeqCst);
                    s.ping.reset();
                    return Poll::Ready(Some(Ok(Frame::data(sse_event(&b)))));
                }
                if s.done {
                    return Poll::Ready(None);
                }
                match s.stream.rx.poll_recv(cx) {
                    Poll::Ready(Some(Item::Msg(b))) => {
                        s.stream.queued.fetch_sub(b.len(), Ordering::SeqCst);
                        s.ping.reset();
                        Poll::Ready(Some(Ok(Frame::data(sse_event(&b)))))
                    }
                    Poll::Ready(Some(Item::End)) | Poll::Ready(None) => {
                        s.done = true;
                        Poll::Ready(None)
                    }
                    Poll::Pending => match s.ping.poll_tick(cx) {
                        Poll::Ready(_) => {
                            Poll::Ready(Some(Ok(Frame::data(Bytes::from_static(b": ping\n\n")))))
                        }
                        Poll::Pending => Poll::Pending,
                    },
                }
            }
        }
    }

    fn is_end_stream(&self) -> bool {
        match self {
            Body::Full(b) => b.is_none(),
            Body::Sse(s) => s.done,
        }
    }

    fn size_hint(&self) -> SizeHint {
        match self {
            Body::Full(Some(b)) => SizeHint::with_exact(b.len() as u64),
            Body::Full(None) => SizeHint::with_exact(0),
            Body::Sse(_) => SizeHint::default(),
        }
    }
}
