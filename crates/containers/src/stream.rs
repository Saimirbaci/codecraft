//! Reading the engine's streams: Docker's multiplexed stdout/stderr framing (8-byte headers) or a
//! raw stream (TTY containers, events, pull progress), and splitting bytes into lines.

use std::io::Read;

use crate::Error;
use crate::http::Body;

/// Largest frame accepted (a frame is one write of the container).
const MAX_FRAME: usize = 16 * 1024 * 1024;
/// Longest line kept whole; longer ones are cut.
pub const MAX_LINE: usize = 64 * 1024;

/// A piece of output: `stream` is 0 (stdin echo), 1 (stdout) or 2 (stderr).
#[derive(Debug, PartialEq, Eq)]
pub struct Frame {
    pub stream: u8,
    pub data: Vec<u8>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    Unknown,
    Mux,
    Raw,
}

/// Turns a response body into [`Frame`]s.
#[derive(Debug)]
pub struct Demux {
    body: Option<Body>,
    /// For tests: frames from bytes.
    bytes: Option<std::io::Cursor<Vec<u8>>>,
    mode: Mode,
    pending: Vec<u8>,
}

impl Demux {
    /// `mux`: what the `Content-Type` said (`None` = guess from the first bytes).
    pub fn new(body: Body, mux: Option<bool>) -> Self {
        Self { body: Some(body), bytes: None, mode: mode_of(mux), pending: Vec::new() }
    }

    pub fn from_bytes(data: Vec<u8>, mux: Option<bool>) -> Self {
        Self { body: None, bytes: Some(std::io::Cursor::new(data)), mode: mode_of(mux), pending: Vec::new() }
    }

    /// Treat the stream as raw whatever its first bytes look like (JSON streams).
    pub fn raw(mut self) -> Self {
        self.mode = Mode::Raw;
        self
    }

    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        match (&mut self.body, &mut self.bytes) {
            (Some(b), _) => b.read(buf),
            (None, Some(c)) => c.read(buf),
            (None, None) => Ok(0),
        }
    }

    fn read_exact_or_eof(&mut self, buf: &mut [u8]) -> Result<usize, Error> {
        let mut n = 0;
        while n < buf.len() {
            let got = self.read(buf.get_mut(n..).unwrap_or_default()).map_err(Error::io)?;
            if got == 0 {
                break;
            }
            n += got;
        }
        Ok(n)
    }

    /// The next frame; `None` at the end of the stream.
    pub fn next_frame(&mut self) -> Result<Option<Frame>, Error> {
        if self.mode == Mode::Unknown {
            let mut head = [0u8; 8];
            let n = self.read_exact_or_eof(&mut head)?;
            let looks_mux = n == 8 && head[0] <= 2 && head[1..4] == [0, 0, 0];
            self.mode = if looks_mux { Mode::Mux } else { Mode::Raw };
            self.pending = head.get(..n).unwrap_or_default().to_vec();
            if n == 0 {
                return Ok(None);
            }
        }
        match self.mode {
            Mode::Raw | Mode::Unknown => {
                if !self.pending.is_empty() {
                    return Ok(Some(Frame { stream: 1, data: std::mem::take(&mut self.pending) }));
                }
                let mut buf = vec![0u8; 32 * 1024];
                let n = self.read(&mut buf).map_err(Error::io)?;
                if n == 0 {
                    return Ok(None);
                }
                buf.truncate(n);
                Ok(Some(Frame { stream: 1, data: buf }))
            }
            Mode::Mux => {
                let mut head = [0u8; 8];
                let n = if self.pending.len() == 8 {
                    head.copy_from_slice(&self.pending);
                    self.pending.clear();
                    8
                } else {
                    self.read_exact_or_eof(&mut head)?
                };
                if n == 0 {
                    return Ok(None);
                }
                if n < 8 {
                    return Err(Error::Protocol("a stream frame header was cut short".into()));
                }
                let len = u32::from_be_bytes([head[4], head[5], head[6], head[7]]) as usize;
                if len > MAX_FRAME {
                    return Err(Error::Protocol(format!("a stream frame of {len} bytes is too large")));
                }
                let mut data = vec![0u8; len];
                let got = self.read_exact_or_eof(&mut data)?;
                data.truncate(got);
                Ok(Some(Frame { stream: head[0], data }))
            }
        }
    }
}

fn mode_of(mux: Option<bool>) -> Mode {
    match mux {
        Some(true) => Mode::Mux,
        Some(false) => Mode::Raw,
        None => Mode::Unknown,
    }
}

/// Splits bytes into lines across pushes (`\n`, a trailing `\r` dropped; invalid UTF-8 replaced).
#[derive(Debug, Default)]
pub struct Lines {
    buf: Vec<u8>,
}

impl Lines {
    pub fn push(&mut self, data: &[u8]) -> Vec<String> {
        let mut out = Vec::new();
        for &b in data {
            if b == b'\n' {
                out.push(Self::text(&std::mem::take(&mut self.buf)));
            } else if self.buf.len() < MAX_LINE {
                self.buf.push(b);
            }
        }
        out
    }

    /// The unfinished last line, if any (end of stream).
    pub fn finish(&mut self) -> Option<String> {
        (!self.buf.is_empty()).then(|| Self::text(&std::mem::take(&mut self.buf)))
    }

    fn text(b: &[u8]) -> String {
        let b = b.strip_suffix(b"\r").unwrap_or(b);
        String::from_utf8_lossy(b).into_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
        let mut v = vec![stream, 0, 0, 0];
        v.extend_from_slice(&(data.len() as u32).to_be_bytes());
        v.extend_from_slice(data);
        v
    }

    #[test]
    fn multiplexed_and_raw_streams_are_told_apart() {
        let mut bytes = frame(1, b"out\n");
        bytes.extend(frame(2, b"err\n"));
        let mut d = Demux::from_bytes(bytes.clone(), None);
        assert_eq!(d.next_frame().unwrap(), Some(Frame { stream: 1, data: b"out\n".to_vec() }));
        assert_eq!(d.next_frame().unwrap(), Some(Frame { stream: 2, data: b"err\n".to_vec() }));
        assert_eq!(d.next_frame().unwrap(), None);

        let mut d = Demux::from_bytes(b"hello from a tty\n".to_vec(), None);
        let mut all = Vec::new();
        while let Some(f) = d.next_frame().unwrap() {
            all.extend(f.data);
        }
        assert_eq!(all, b"hello from a tty\n");

        let mut d = Demux::from_bytes(b"hi".to_vec(), None);
        assert_eq!(d.next_frame().unwrap().map(|f| f.data), Some(b"hi".to_vec()), "short raw streams survive");
        assert!(Demux::from_bytes(Vec::new(), None).next_frame().unwrap().is_none());
    }

    #[test]
    fn hostile_frames_are_errors_not_crashes() {
        let mut huge = vec![1, 0, 0, 0];
        huge.extend_from_slice(&u32::MAX.to_be_bytes());
        assert!(Demux::from_bytes(huge, Some(true)).next_frame().is_err());
        assert!(Demux::from_bytes(vec![1, 0, 0], Some(true)).next_frame().is_err());
        let mut cut = frame(1, b"abcdef");
        cut.truncate(10);
        assert_eq!(Demux::from_bytes(cut, Some(true)).next_frame().unwrap().map(|f| f.data), Some(b"ab".to_vec()));
    }

    #[test]
    fn lines_join_pieces_and_cap_length() {
        let mut l = Lines::default();
        assert!(l.push(b"par").is_empty());
        assert_eq!(l.push(b"tial\r\nnext\n"), ["partial", "next"]);
        assert!(l.push(b"tail").is_empty());
        assert_eq!(l.finish().as_deref(), Some("tail"));
        assert_eq!(l.finish(), None);
        let long = vec![b'x'; MAX_LINE * 2];
        let mut l = Lines::default();
        l.push(&long);
        assert_eq!(l.push(b"\n")[0].len(), MAX_LINE);
    }
}
