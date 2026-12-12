//! The child's stderr as log lines: split on `\n`, lossy UTF-8, each line
//! capped, and rate limited so a chatty server can't flood the log ring or
//! the UI. What the limit drops becomes one "(… N lines skipped)" line.

use std::time::{Duration, Instant};

use tokio::io::{AsyncBufReadExt, AsyncRead, BufReader};

use crate::{BridgeEvent, EventSink};

pub(crate) const LINE_CAP: usize = 4096;

/// A token bucket: `rate` lines per second, bursts up to `burst`.
pub(crate) struct RateLimit {
    rate: f64,
    burst: f64,
    tokens: f64,
    last: Instant,
    pub(crate) skipped: u64,
}

impl RateLimit {
    pub(crate) fn new(rate: f64, burst: f64) -> Self {
        Self {
            rate,
            burst,
            tokens: burst,
            last: Instant::now(),
            skipped: 0,
        }
    }

    /// Whether a line may go out at `now`; counts it as skipped if not.
    pub(crate) fn allow(&mut self, now: Instant) -> bool {
        let dt = now.saturating_duration_since(self.last).as_secs_f64();
        self.last = now;
        self.tokens = (self.tokens + dt * self.rate).min(self.burst);
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            self.skipped += 1;
            false
        }
    }
}

fn skipped_line(n: u64) -> String {
    format!("(… {n} lines skipped)")
}

/// `line` without terminal escape sequences (colours, cursor moves, titles,
/// hyperlinks) and without a trailing `\r`: CSI `ESC [ params intermediates
/// final`, OSC and the other string sequences `ESC ] … BEL` or
/// `ESC ] … ESC \`, and the other two- and three-character `ESC`
/// sequences. A sequence that is malformed or cut off loses only its
/// introducer (`ESC [`, `ESC ]`); the text after it stays. A lone `ESC`
/// never swallows a following `ESC`.
pub fn strip_ansi(line: &str) -> String {
    let c: Vec<char> = line.chars().collect();
    let mut out = String::with_capacity(line.len());
    let mut i = 0;
    while i < c.len() {
        if c[i] != '\x1b' {
            out.push(c[i]);
            i += 1;
            continue;
        }
        let rest = c.get(i + 2..).unwrap_or(&[]);
        i += match c.get(i + 1) {
            Some('[') => 2 + csi_len(rest).unwrap_or(0),
            Some(']' | 'P' | 'X' | '^' | '_') => 2 + string_len(rest).unwrap_or(0),
            // Character set designations: one more character.
            Some('(' | ')' | '*' | '+' | '-' | '.' | '/' | '#' | '%') => {
                if rest.first().is_some_and(|n| *n != '\x1b') {
                    3
                } else {
                    2
                }
            }
            Some('\x1b') | None => 1,
            Some(_) => 2,
        };
    }
    let kept = out.trim_end_matches('\r').len();
    out.truncate(kept);
    out
}

/// The length of a CSI's body (after `ESC [`), if it is one: parameter
/// bytes, intermediate bytes, then a final byte.
fn csi_len(s: &[char]) -> Option<usize> {
    let mut n = 0;
    while s.get(n).is_some_and(|c| ('\x30'..='\x3f').contains(c)) {
        n += 1;
    }
    while s.get(n).is_some_and(|c| ('\x20'..='\x2f').contains(c)) {
        n += 1;
    }
    s.get(n)
        .filter(|c| ('\x40'..='\x7e').contains(*c))
        .map(|_| n + 1)
}

/// The length of a string sequence's body (after `ESC ]`), terminator
/// included, if it has one: BEL or ST (`ESC \`).
fn string_len(s: &[char]) -> Option<usize> {
    s.iter().enumerate().find_map(|(n, c)| match c {
        '\x07' => Some(n + 1),
        '\x1b' if s.get(n + 1) == Some(&'\\') => Some(n + 2),
        _ => None,
    })
}

/// What a captured line goes through, on stderr and for stdout noise
/// alike: capped at [`LINE_CAP`] bytes, escapes stripped, then the rate
/// limit (100 lines/s, bursts of 200).
pub(crate) struct LineGate {
    limit: RateLimit,
}

impl LineGate {
    pub(crate) fn new() -> Self {
        Self {
            limit: RateLimit::new(100.0, 200.0),
        }
    }

    /// One line, without its `\n`; `truncated` if the reader already cut
    /// it. Returns what to emit, in order: a "lines skipped" summary first
    /// once the limit lets lines through again. A line that was only
    /// escapes (a cursor move, a colour reset) says nothing and is dropped.
    pub(crate) fn pass(&mut self, raw: &[u8], truncated: bool, now: Instant) -> Vec<String> {
        let cut = raw.len() > LINE_CAP;
        let raw_kept = &raw[..raw.len().min(LINE_CAP)];
        let mut line = strip_ansi(&String::from_utf8_lossy(raw_kept));
        if line.trim().is_empty() && raw_kept.iter().any(|b| !b.is_ascii_whitespace()) {
            return Vec::new();
        }
        if !self.limit.allow(now) {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(2);
        if self.limit.skipped > 0 {
            out.push(skipped_line(self.limit.skipped));
            self.limit.skipped = 0;
        }
        if truncated || cut {
            line.push_str(" …");
        }
        out.push(line);
        out
    }

    /// At the end of the stream: the summary of lines skipped since the
    /// last one through, if any.
    pub(crate) fn finish(&mut self) -> Option<String> {
        (self.limit.skipped > 0).then(|| skipped_line(std::mem::take(&mut self.limit.skipped)))
    }
}

pub(crate) async fn pump<R: AsyncRead + Unpin>(rd: R, events: EventSink) {
    pump_as(rd, events, BridgeEvent::Stderr).await;
}

/// [`pump`] for any output stream, each line reported as `kind(line)`.
pub(crate) async fn pump_as<R: AsyncRead + Unpin>(
    rd: R,
    events: EventSink,
    kind: fn(String) -> BridgeEvent,
) {
    let mut rd = BufReader::new(rd);
    let mut gate = LineGate::new();
    let mut buf = Vec::new();
    loop {
        buf.clear();
        let mut truncated = false;
        let ended = loop {
            let avail = match rd.fill_buf().await {
                Ok(a) => a,
                Err(_) => break true,
            };
            if avail.is_empty() {
                break true;
            }
            let (take, done) = match avail.iter().position(|b| *b == b'\n') {
                Some(i) => (i + 1, true),
                None => (avail.len(), false),
            };
            let room = LINE_CAP.saturating_sub(buf.len());
            let content = &avail[..if done { take - 1 } else { take }];
            if content.len() > room {
                truncated = true;
            }
            buf.extend_from_slice(&content[..content.len().min(room)]);
            rd.consume(take);
            if done {
                break false;
            }
        };
        if !buf.is_empty() || !ended {
            for line in gate.pass(&buf, truncated, Instant::now()) {
                events(kind(line));
            }
        }
        if ended {
            break;
        }
    }
    if let Some(line) = gate.finish() {
        events(kind(line));
    }
}

/// How long `pump` may lag behind a dead child before the glue gives up
/// on the rest (a grandchild can hold stderr open).
pub(crate) const DRAIN: Duration = Duration::from_millis(300);

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};

    #[test]
    fn bucket_allows_a_burst_then_the_rate() {
        let mut l = RateLimit::new(100.0, 200.0);
        let t = Instant::now();
        l.last = t;
        assert_eq!((0..300).filter(|_| l.allow(t)).count(), 200);
        assert_eq!(l.skipped, 100);
        // 100 ms later: ten more.
        let t2 = t + Duration::from_millis(100);
        assert!(l.allow(t2));
        assert_eq!((0..20).filter(|_| l.allow(t2)).count(), 9);
    }

    #[tokio::test]
    async fn lines_are_split_capped_and_flood_limited() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let sink: EventSink = Arc::new(move |e| {
            if let BridgeEvent::Stderr(l) = e {
                g.lock().unwrap().push(l);
            }
        });
        let mut input = b"one\r\ntwo\n".to_vec();
        input.extend(vec![b'x'; LINE_CAP + 10]);
        input.push(b'\n');
        for i in 0..400 {
            input.extend(format!("flood {i}\n").into_bytes());
        }
        input.extend(b"last without newline");
        pump(&input[..], sink).await;
        let got = got.lock().unwrap();
        assert_eq!(got[0], "one");
        assert_eq!(got[1], "two");
        assert_eq!(got[2].len(), LINE_CAP + " …".len());
        // 404 lines in a burst of 200 (plus whatever refilled meanwhile),
        // then one summary line.
        assert!((201..=220).contains(&got.len()), "{}", got.len());
        assert!(got.last().unwrap().ends_with(" lines skipped)"));
        let (mut shown, mut skipped) = (0, 0);
        for l in got.iter() {
            match l
                .strip_prefix("(… ")
                .and_then(|s| s.strip_suffix(" lines skipped)"))
            {
                Some(n) => skipped += n.parse::<usize>().unwrap(),
                None => shown += 1,
            }
        }
        assert_eq!(shown + skipped, 404);
    }

    #[test]
    fn escapes_are_stripped() {
        // Nest's coloured log line.
        assert_eq!(
            strip_ansi(
                "\x1b[32m[Nest] 4242  - \x1b[39m10/11/2026, 9:00:00 AM \x1b[32m    LOG\x1b[39m \x1b[33m[RouterExplorer] \x1b[39m\x1b[32mMapped {/mcp, POST} route\x1b[39m\x1b[38;5;3m +2ms\x1b[39m"
            ),
            "[Nest] 4242  - 10/11/2026, 9:00:00 AM     LOG [RouterExplorer] Mapped {/mcp, POST} route +2ms"
        );
        // Back-to-back and nested: bold inside colour, a hyperlink (OSC 8,
        // ended by ST and by BEL) around coloured text, a title.
        assert_eq!(
            strip_ansi("\x1b[1m\x1b[31mERR\x1b[22m!\x1b[0m done"),
            "ERR! done"
        );
        assert_eq!(
            strip_ansi(
                "see \x1b]8;;https://x.example\x1b\\\x1b[4mdocs\x1b[24m\x1b]8;;\x1b\\ or \x1b]8;;https://y\x07here\x1b]8;;\x07"
            ),
            "see docs or here"
        );
        assert_eq!(strip_ansi("\x1b]0;my title\x07ready"), "ready");
        // Cursor moves and erases, charset switches, a keypad mode.
        assert_eq!(strip_ansi("\x1b[2K\x1b[1G\x1b(B\x1b=50%"), "50%");
        // Only an escape: nothing left.
        assert_eq!(strip_ansi("\x1b[0m"), "");
        assert_eq!(strip_ansi("\x1b[?25l"), "");
        // CRLF, also with a reset after the CR; a cut-off sequence.
        assert_eq!(strip_ansi("\x1b[32mok\x1b[0m\r"), "ok");
        assert_eq!(strip_ansi("ok\r\x1b[0m"), "ok");
        assert_eq!(strip_ansi("plain, unicode ✓"), "plain, unicode ✓");
        // Cut off or malformed: only the introducer goes, the text stays.
        assert_eq!(strip_ansi("half \x1b[3"), "half 3");
        assert_eq!(strip_ansi("a\x1b[31\u{e9}t\u{e9} b"), "a31été b");
        assert_eq!(
            strip_ansi("title \x1b]0;never ended"),
            "title 0;never ended"
        );
        assert_eq!(strip_ansi("end\x1b"), "end");
        // A lone ESC doesn't swallow the ESC after it.
        assert_eq!(strip_ansi("\x1b\x1b[32mgreen\x1b[0m"), "green");
        assert_eq!(strip_ansi("\x1b(\x1b[1mbold"), "bold");
    }

    #[test]
    fn the_gate_caps_strips_and_limits() {
        let mut g = LineGate::new();
        let t = Instant::now();
        g.limit.last = t;
        let long = vec![b'y'; LINE_CAP + 50];
        assert_eq!(g.pass(&long, false, t)[0].len(), LINE_CAP + " …".len());
        assert_eq!(g.pass(b"\x1b[2K", false, t), Vec::<String>::new());
        assert_eq!(g.pass(b"", false, t), [""]);
        for _ in 0..300 {
            g.pass(b"flood", false, t);
        }
        let later = t + Duration::from_secs(1);
        assert_eq!(g.pass(b"after", false, later)[1], "after");
        assert!(g.pass(b"after", false, later).len() == 1);
        assert_eq!(g.finish(), None);
    }

    #[tokio::test]
    async fn pumped_lines_come_out_clean() {
        let got = Arc::new(Mutex::new(Vec::new()));
        let g = got.clone();
        let sink: EventSink = Arc::new(move |e| {
            if let BridgeEvent::Stderr(l) = e {
                g.lock().unwrap().push(l);
            }
        });
        let input =
            b"\x1b[32mINFO\x1b[0m:     Uvicorn running on http://127.0.0.1:8000\r\n\x1b[2K\n\nend";
        pump(&input[..], sink).await;
        assert_eq!(
            *got.lock().unwrap(),
            [
                "INFO:     Uvicorn running on http://127.0.0.1:8000",
                "",
                "end"
            ]
        );
    }
}
