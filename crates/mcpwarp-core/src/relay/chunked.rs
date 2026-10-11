use std::io;

use bytes::{Buf, Bytes, BytesMut};

const MAX_LINE: usize = 4096;

/// Incremental decoder for HTTP/1.1 chunked transfer coding. Trailers are
/// read and discarded.
#[derive(Debug, Default)]
pub(crate) struct ChunkedDecoder {
    state: State,
}

#[derive(Debug, Default)]
enum State {
    #[default]
    Size,
    Data(u64),
    DataEnd,
    Trailers,
    Done,
}

fn bad(msg: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("chunked body: {msg}"))
}

/// Takes one CRLF-terminated line (without the CRLF), if complete.
fn take_line(buf: &mut BytesMut) -> io::Result<Option<BytesMut>> {
    match buf.windows(2).position(|w| w == b"\r\n") {
        Some(pos) => {
            let line = buf.split_to(pos);
            buf.advance(2);
            Ok(Some(line))
        }
        None if buf.len() > MAX_LINE => Err(bad("line too long")),
        None => Ok(None),
    }
}

impl ChunkedDecoder {
    /// Consumes what it can from `buf`, appending decoded data to `out`.
    /// Returns `true` once the terminating chunk and trailers are consumed.
    pub(crate) fn decode(&mut self, buf: &mut BytesMut, out: &mut Vec<Bytes>) -> io::Result<bool> {
        loop {
            match self.state {
                State::Size => {
                    let Some(line) = take_line(buf)? else {
                        return Ok(false);
                    };
                    let line = std::str::from_utf8(&line).map_err(|_| bad("size is not ASCII"))?;
                    let hex = line.split(';').next().unwrap_or("").trim();
                    if hex.is_empty() || !hex.bytes().all(|b| b.is_ascii_hexdigit()) {
                        return Err(bad("invalid size"));
                    }
                    let size = u64::from_str_radix(hex, 16).map_err(|_| bad("invalid size"))?;
                    self.state = if size == 0 {
                        State::Trailers
                    } else {
                        State::Data(size)
                    };
                }
                State::Data(n) => {
                    if buf.is_empty() {
                        return Ok(false);
                    }
                    let take = (buf.len() as u64).min(n) as usize;
                    out.push(buf.split_to(take).freeze());
                    let left = n - take as u64;
                    self.state = if left == 0 {
                        State::DataEnd
                    } else {
                        State::Data(left)
                    };
                }
                State::DataEnd => {
                    if buf.len() < 2 {
                        return Ok(false);
                    }
                    if &buf[..2] != b"\r\n" {
                        return Err(bad("missing CRLF after data"));
                    }
                    buf.advance(2);
                    self.state = State::Size;
                }
                State::Trailers => {
                    let Some(line) = take_line(buf)? else {
                        return Ok(false);
                    };
                    if line.is_empty() {
                        self.state = State::Done;
                    }
                }
                State::Done => return Ok(true),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn decode_all(input: &[u8], step: usize) -> (Vec<u8>, bool) {
        let mut dec = ChunkedDecoder::default();
        let mut buf = BytesMut::new();
        let mut out = Vec::new();
        let mut done = false;
        for piece in input.chunks(step) {
            buf.extend_from_slice(piece);
            done = dec.decode(&mut buf, &mut out).unwrap();
        }
        (out.concat(), done)
    }

    #[test]
    fn decodes_in_any_split() {
        let input = b"5;ext=1\r\nhello\r\n7\r\n, world\r\n0\r\nX-Trailer: y\r\n\r\n";
        for step in [1, 2, 3, 7, input.len()] {
            let (data, done) = decode_all(input, step);
            assert_eq!(data, b"hello, world", "step {step}");
            assert!(done);
        }
    }

    #[test]
    fn incomplete_is_not_done() {
        let (data, done) = decode_all(b"5\r\nhel", 100);
        assert_eq!(data, b"hel");
        assert!(!done);
    }

    #[test]
    fn rejects_garbage() {
        let mut dec = ChunkedDecoder::default();
        let mut out = Vec::new();
        assert!(
            dec.decode(&mut BytesMut::from(&b"zz\r\n"[..]), &mut out)
                .is_err()
        );
        let mut dec = ChunkedDecoder::default();
        assert!(
            dec.decode(&mut BytesMut::from(&b"1\r\nabc"[..]), &mut out)
                .is_err()
        );
        let mut dec = ChunkedDecoder::default();
        assert!(
            dec.decode(&mut BytesMut::from(&b"+5\r\nhello\r\n"[..]), &mut out)
                .is_err()
        );
    }
}
