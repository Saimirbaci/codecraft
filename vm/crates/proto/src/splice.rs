//! Joining a raw byte stream to a framed one, in both directions, with half-close carried as an
//! `Eof` frame (see [`crate::wire`]).

use std::io::{self, Read, Write};
use std::net::{Shutdown, TcpStream};
#[cfg(unix)]
use std::os::unix::net::UnixStream;
use std::thread;

use crate::wire::{self, FrameKind};

/// A connected, cloneable, half-closable byte stream.
pub trait Stream: Read + Write + Send + Sized + 'static {
    fn try_clone_stream(&self) -> io::Result<Self>;
    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()>;
}

impl Stream for TcpStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()> {
        self.shutdown(how)
    }
}

#[cfg(unix)]
impl Stream for UnixStream {
    fn try_clone_stream(&self) -> io::Result<Self> {
        self.try_clone()
    }
    fn shutdown_stream(&self, how: Shutdown) -> io::Result<()> {
        self.shutdown(how)
    }
}

/// Byte counts of a finished splice.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct SpliceStats {
    /// Bytes read from the raw side and sent as frames.
    pub raw_to_framed: u64,
    /// Bytes received as frames and written to the raw side.
    pub framed_to_raw: u64,
}

const BUF: usize = 64 * 1024;

/// Copies `raw` into `Data` frames on `framed`, then sends `Eof`. Returns the byte count.
/// Errors on either side end the copy (an `Eof` is still attempted).
pub fn raw_to_framed(raw: &mut impl Read, framed: &mut impl Write) -> u64 {
    let mut buf = vec![0u8; BUF];
    let mut total = 0u64;
    loop {
        match raw.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let Some(chunk) = buf.get(..n) else { break };
                if wire::write_data(framed, chunk).is_err() {
                    return total;
                }
                total = total.saturating_add(n as u64);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = wire::write_frame(framed, FrameKind::Eof, &[]);
    total
}

/// What ended a [`framed_to_raw`] copy.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramedEnd {
    /// The peer sent `Eof`.
    Eof,
    /// The peer sent `Exit` with this code.
    Exit(i32),
    /// The framed connection closed or failed without `Eof`.
    Closed,
    /// Writing to the raw side failed.
    RawFailed,
}

/// Copies frames from `framed` to `raw` until `Eof`/`Exit`/close. `on_resize` receives `Resize`
/// frames. Returns how it ended and the byte count.
pub fn framed_to_raw(
    framed: &mut impl Read,
    raw: &mut impl Write,
    mut on_resize: impl FnMut(u16, u16),
) -> (FramedEnd, u64) {
    let mut payload = Vec::with_capacity(BUF);
    let mut total = 0u64;
    loop {
        match wire::read_frame(framed, &mut payload) {
            Ok(Some(FrameKind::Data)) => {
                if raw.write_all(&payload).and_then(|_| raw.flush()).is_err() {
                    return (FramedEnd::RawFailed, total);
                }
                total = total.saturating_add(payload.len() as u64);
            }
            Ok(Some(FrameKind::Eof)) => return (FramedEnd::Eof, total),
            Ok(Some(FrameKind::Resize)) => {
                if let Some((rows, cols)) = wire::parse_resize(&payload) {
                    on_resize(rows, cols);
                }
            }
            Ok(Some(FrameKind::Exit)) => return (FramedEnd::Exit(wire::parse_exit(&payload).unwrap_or(-1)), total),
            Ok(None) | Err(_) => return (FramedEnd::Closed, total),
        }
    }
}

/// Splices `raw` (a plain socket) with `framed` (a vsock connection speaking frames) until both
/// directions have ended. Half-close travels as `Eof`; the framed connection itself is only ever
/// fully closed, at the end.
pub fn splice<R: Stream, F: Stream>(raw: R, framed: F) -> io::Result<SpliceStats> {
    let mut raw_reader = raw.try_clone_stream()?;
    let mut framed_writer = framed.try_clone_stream()?;
    let raw_for_up = raw.try_clone_stream()?;
    let framed_for_up = framed.try_clone_stream()?;

    // Upstream: raw -> framed, on its own thread.
    let up = thread::Builder::new().name("splice-up".into()).spawn(move || {
        let n = raw_to_framed(&mut raw_reader, &mut framed_writer);
        let _ = raw_for_up.shutdown_stream(Shutdown::Read);
        let _ = framed_for_up; // kept alive until the upstream finishes
        n
    })?;

    // Downstream: framed -> raw, here.
    let mut framed_reader = framed;
    let mut raw_writer = raw;
    let (end, down) = framed_to_raw(&mut framed_reader, &mut raw_writer, |_, _| {});
    match end {
        FramedEnd::Eof | FramedEnd::Exit(_) => {
            let _ = raw_writer.shutdown_stream(Shutdown::Write);
        }
        FramedEnd::Closed | FramedEnd::RawFailed => {
            // Nothing more can flow either way: unblock the upstream reader.
            let _ = raw_writer.shutdown_stream(Shutdown::Both);
            let _ = framed_reader.shutdown_stream(Shutdown::Both);
        }
    }
    let up_bytes = up.join().unwrap_or(0);
    let _ = framed_reader.shutdown_stream(Shutdown::Both);
    let _ = raw_writer.shutdown_stream(Shutdown::Both);
    Ok(SpliceStats { raw_to_framed: up_bytes, framed_to_raw: down })
}

/// A framed connection seen as a plain byte stream: writes become `Data` frames, reads return
/// `Data` payloads and end (0) at `Eof`/`Exit`/close. For request/response use (HTTP to the
/// Docker API through the agent) where half-close is not needed.
pub struct FramedIo<S> {
    inner: S,
    pending: Vec<u8>,
    offset: usize,
    ended: bool,
}

impl<S: Read + Write> FramedIo<S> {
    pub fn new(inner: S) -> Self {
        Self { inner, pending: Vec::new(), offset: 0, ended: false }
    }

    /// Sends `Eof` (half-close of the logical stream).
    pub fn finish(&mut self) -> io::Result<()> {
        wire::write_frame(&mut self.inner, FrameKind::Eof, &[])
    }

    pub fn get_ref(&self) -> &S {
        &self.inner
    }
}

impl<S: Read + Write> Read for FramedIo<S> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        loop {
            if self.offset < self.pending.len() {
                let avail = self.pending.get(self.offset..).unwrap_or_default();
                let n = avail.len().min(buf.len());
                if let (Some(dst), Some(src)) = (buf.get_mut(..n), avail.get(..n)) {
                    dst.copy_from_slice(src);
                }
                self.offset += n;
                return Ok(n);
            }
            if self.ended || buf.is_empty() {
                return Ok(0);
            }
            self.offset = 0;
            match wire::read_frame(&mut self.inner, &mut self.pending)? {
                Some(FrameKind::Data) => {}
                Some(FrameKind::Resize) => self.pending.clear(),
                Some(FrameKind::Eof) | Some(FrameKind::Exit) | None => {
                    self.pending.clear();
                    self.ended = true;
                }
            }
        }
    }
}

impl<S: Read + Write> Write for FramedIo<S> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        wire::write_data(&mut self.inner, buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Copies bytes both ways between two plain streams until both directions end.
pub fn copy_bidirectional<A: Stream, B: Stream>(a: A, b: B) -> io::Result<(u64, u64)> {
    let mut a_r = a.try_clone_stream()?;
    let mut b_w = b.try_clone_stream()?;
    let up = thread::Builder::new().name("copy-up".into()).spawn(move || {
        let n = io::copy(&mut a_r, &mut b_w).unwrap_or(0);
        let _ = b_w.shutdown_stream(Shutdown::Write);
        n
    })?;
    let mut b_r = b;
    let mut a_w = a;
    let down = io::copy(&mut b_r, &mut a_w).unwrap_or(0);
    let _ = a_w.shutdown_stream(Shutdown::Write);
    let up = up.join().unwrap_or(0);
    let _ = a_w.shutdown_stream(Shutdown::Both);
    let _ = b_r.shutdown_stream(Shutdown::Both);
    Ok((up, down))
}

// The tests join real socket pairs (unix sockets).
#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn raw_to_framed_then_back_preserves_bytes_and_eof() {
        let input: Vec<u8> = (0..200_000u32).map(|i| (i % 251) as u8).collect();
        let mut framed = Vec::new();
        let n = raw_to_framed(&mut Cursor::new(input.clone()), &mut framed);
        assert_eq!(n, input.len() as u64);
        let mut out = Vec::new();
        let (end, m) = framed_to_raw(&mut Cursor::new(framed), &mut out, |_, _| {});
        assert_eq!(end, FramedEnd::Eof);
        assert_eq!(m, input.len() as u64);
        assert_eq!(out, input);
    }

    #[test]
    fn framed_to_raw_reports_resize_exit_and_close() {
        let mut framed = Vec::new();
        wire::write_resize(&mut framed, 10, 20).unwrap();
        wire::write_data(&mut framed, b"x").unwrap();
        wire::write_exit(&mut framed, 7).unwrap();
        let mut sizes = Vec::new();
        let mut out = Vec::new();
        let (end, _) = framed_to_raw(&mut Cursor::new(framed), &mut out, |r, c| sizes.push((r, c)));
        assert_eq!(end, FramedEnd::Exit(7));
        assert_eq!(sizes, vec![(10, 20)]);
        assert_eq!(out, b"x");

        let (end, _) = framed_to_raw(&mut Cursor::new(Vec::new()), &mut Vec::new(), |_, _| {});
        assert_eq!(end, FramedEnd::Closed);
    }

    /// Full splice over real sockets: a client half-closes, the "guest" sees EOF as a frame,
    /// answers, and the client reads the answer after its own half-close.
    #[test]
    fn splice_carries_half_close_in_band() {
        let (client, raw_end) = UnixStream::pair().unwrap();
        let (framed_end, mut guest) = UnixStream::pair().unwrap();
        let splicer = thread::spawn(move || splice(raw_end, framed_end).unwrap());

        let mut client_w = client.try_clone().unwrap();
        client_w.write_all(b"ping").unwrap();
        client_w.shutdown(Shutdown::Write).unwrap();

        // Guest side: read frames until Eof.
        let mut got = Vec::new();
        let (end, _) = framed_to_raw(&mut guest, &mut got, |_, _| {});
        assert_eq!(end, FramedEnd::Eof);
        assert_eq!(got, b"ping");
        // The guest can still answer after the client's half-close.
        wire::write_data(&mut guest, b"pong").unwrap();
        wire::write_frame(&mut guest, FrameKind::Eof, &[]).unwrap();

        let mut answer = Vec::new();
        let mut client_r = client;
        client_r.read_to_end(&mut answer).unwrap();
        assert_eq!(answer, b"pong");
        drop(guest);
        let stats = splicer.join().unwrap();
        assert_eq!(stats, SpliceStats { raw_to_framed: 4, framed_to_raw: 4 });
    }

    #[test]
    fn splice_ends_when_framed_side_dies() {
        let (client, raw_end) = UnixStream::pair().unwrap();
        let (framed_end, guest) = UnixStream::pair().unwrap();
        let splicer = thread::spawn(move || splice(raw_end, framed_end).unwrap());
        drop(guest); // the VM went away
        let mut buf = Vec::new();
        let mut client = client;
        client.read_to_end(&mut buf).unwrap();
        assert!(buf.is_empty());
        splicer.join().unwrap();
    }

    #[test]
    fn framed_io_reads_data_until_eof_and_writes_frames() {
        let mut framed = Vec::new();
        wire::write_data(&mut framed, b"HTTP/1.1 200 OK\r\n").unwrap();
        wire::write_resize(&mut framed, 1, 1).unwrap();
        wire::write_data(&mut framed, b"\r\n").unwrap();
        wire::write_frame(&mut framed, FrameKind::Eof, &[]).unwrap();
        wire::write_data(&mut framed, b"ignored").unwrap();
        struct Pipe(Cursor<Vec<u8>>, Vec<u8>);
        impl Read for Pipe {
            fn read(&mut self, b: &mut [u8]) -> io::Result<usize> {
                self.0.read(b)
            }
        }
        impl Write for Pipe {
            fn write(&mut self, b: &[u8]) -> io::Result<usize> {
                self.1.write(b)
            }
            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let mut io = FramedIo::new(Pipe(Cursor::new(framed), Vec::new()));
        let mut s = String::new();
        let mut small = [0u8; 3];
        let n = io.read(&mut small).unwrap();
        assert_eq!(&small[..n], b"HTT");
        io.read_to_string(&mut s).unwrap();
        assert_eq!(s, "P/1.1 200 OK\r\n\r\n");
        io.write_all(b"GET").unwrap();
        let mut p = Vec::new();
        let sent = io.get_ref().1.clone();
        assert_eq!(wire::read_frame(&mut Cursor::new(sent), &mut p).unwrap(), Some(FrameKind::Data));
        assert_eq!(p, b"GET");
    }

    #[test]
    fn copy_bidirectional_moves_both_ways() {
        let (a_client, a) = UnixStream::pair().unwrap();
        let (b, mut b_peer) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || copy_bidirectional(a, b).unwrap());
        let mut c = a_client;
        c.write_all(b"up").unwrap();
        c.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        b_peer.read_to_end(&mut got).unwrap();
        assert_eq!(got, b"up");
        b_peer.write_all(b"down").unwrap();
        b_peer.shutdown(Shutdown::Write).unwrap();
        let mut back = Vec::new();
        c.read_to_end(&mut back).unwrap();
        assert_eq!(back, b"down");
        assert_eq!(t.join().unwrap(), (2, 4));
    }
}
