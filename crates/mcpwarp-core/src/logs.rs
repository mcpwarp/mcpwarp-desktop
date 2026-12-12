//! Bounded per-server log ring buffers, shared by the engine and the relay.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::Serialize;
use tokio::sync::broadcast;

/// Lines kept per server.
pub const LOG_CAPACITY: usize = 500;

/// Who wrote a line.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum LogSource {
    /// mcpwarp itself: requests, lifecycle.
    #[default]
    App,
    /// The server process's stderr.
    Stderr,
    /// The server process's stdout: non-MCP output and MCP log messages.
    Stdout,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct LogLine {
    /// Increases by one per line across all servers, so a reader can merge
    /// a fetched buffer with lines it was sent meanwhile.
    pub seq: u64,
    pub name: String,
    /// Unix milliseconds.
    pub ts: u64,
    pub line: String,
    pub source: LogSource,
}

#[derive(Default)]
struct Book {
    lines: HashMap<String, VecDeque<LogLine>>,
    next_seq: u64,
}

/// Cheap to clone; all clones share the buffers.
#[derive(Clone)]
pub struct LogBook {
    inner: Arc<Mutex<Book>>,
    tx: broadcast::Sender<LogLine>,
    capacity: usize,
}

impl Default for LogBook {
    fn default() -> Self {
        Self::with_capacity(LOG_CAPACITY)
    }
}

impl LogBook {
    pub fn with_capacity(capacity: usize) -> Self {
        let (tx, _) = broadcast::channel(256);
        Self {
            inner: Arc::default(),
            tx,
            capacity: capacity.max(1),
        }
    }

    pub fn push(&self, name: &str, line: impl Into<String>) {
        self.push_from(name, LogSource::App, line);
    }

    pub fn push_from(&self, name: &str, source: LogSource, line: impl Into<String>) {
        let line = line.into();
        tracing::debug!(server = name, ?source, "{}", line);
        let mut book = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        book.next_seq += 1;
        let entry = LogLine {
            seq: book.next_seq,
            name: name.to_owned(),
            ts: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or_default(),
            line,
            source,
        };
        let buf = book.lines.entry(name.to_owned()).or_default();
        if buf.len() == self.capacity {
            buf.pop_front();
        }
        buf.push_back(entry.clone());
        // Sent under the lock so subscribers see lines in `seq` order.
        let _ = self.tx.send(entry);
    }

    pub fn lines(&self, name: &str) -> Vec<LogLine> {
        let book = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        book.lines
            .get(name)
            .map(|b| b.iter().cloned().collect())
            .unwrap_or_default()
    }

    pub fn clear(&self, name: &str) {
        let mut book = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        book.lines.remove(name);
    }

    /// Every line pushed from now on.
    pub fn subscribe(&self) -> broadcast::Receiver<LogLine> {
        self.tx.subscribe()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn ring_is_bounded() {
        let book = LogBook::with_capacity(3);
        let mut rx = book.subscribe();
        for i in 0..5 {
            book.push("a", format!("l{i}"));
        }
        book.push_from("b", LogSource::Stderr, "other");
        assert_eq!(book.lines("b")[0].source, LogSource::Stderr);
        assert_eq!(
            serde_json::to_value(&book.lines("b")[0]).unwrap()["source"],
            "stderr"
        );
        let lines: Vec<String> = book.lines("a").into_iter().map(|l| l.line).collect();
        assert_eq!(lines, ["l2", "l3", "l4"]);
        let seqs: Vec<u64> = book.lines("a").into_iter().map(|l| l.seq).collect();
        assert_eq!(seqs, [3, 4, 5]);
        assert_eq!(book.lines("b")[0].seq, 6);
        let first = rx.recv().await.unwrap();
        assert_eq!((first.seq, first.line.as_str()), (1, "l0"));
        book.clear("a");
        assert!(book.lines("a").is_empty());
        assert_eq!(book.lines("b").len(), 1);
    }
}
