//! The Docker API connection proxy: client (`docker.sock`) to dockerd in the guest.
//!
//! Everything passes through untouched, as with a plain splice, except that the client-to-guest
//! direction follows HTTP/1.1 request framing so the daemon can act on one request before
//! dockerd sees it: `POST /containers/{id}/start`. Published ports are forwarded by host
//! listeners the daemon opens after the container started; if a host port is already taken
//! (another engine, a dev server), dockerd inside the VM cannot know, the start would succeed and
//! the port would silently keep going to the other program. So the daemon checks the
//! container's host ports first and answers a taken one the way Docker does: HTTP 500,
//! `{"message": "... Bind for 127.0.0.1:8080 failed: port is already allocated"}`, with the
//! container left created, not running.
//!
//! The same hook lets the disk guard (`disk`) refuse requests that would grow the data disk
//! while free host disk space is critical ([`grows_data`]), with HTTP 507.
//!
//! Responses are never parsed (they flow guest-to-client on their own thread). The client sends
//! its next request only after reading the previous response (Docker's client does not
//! pipeline), so an answer the daemon writes itself cannot interleave with dockerd's. Anything
//! this module does not understand (a malformed head, an upgrade to a hijacked attach/exec
//! stream, BuildKit's session) switches the connection to a raw copy for the rest of its life:
//! the check is then skipped, and the port watcher's own check (`ports::reconcile`) still
//! catches a clash after the fact.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::Shutdown;
use std::os::unix::net::UnixStream;
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;

use codecraft_engine_proto::splice::{FramedEnd, framed_to_raw, raw_to_framed};
use codecraft_engine_proto::wire::{self, FrameKind};

/// Longest request head the proxy parses; longer ones are passed through raw.
const MAX_HEAD: usize = 64 * 1024;
const BUF: usize = 64 * 1024;

/// The parts of a request head the proxy needs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestHead {
    pub method: String,
    pub path: String,
    /// Header names lowercased.
    pub headers: Vec<(String, String)>,
}

/// How a request body is framed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Body {
    None,
    Length(u64),
    Chunked,
}

impl RequestHead {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn body(&self) -> Option<Body> {
        if self.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
            return Some(Body::Chunked);
        }
        match self.header("content-length") {
            Some(v) => v.trim().parse().ok().map(Body::Length),
            None => Some(Body::None),
        }
    }

    /// Whether the connection stops being HTTP after this request: an explicit upgrade, or the
    /// endpoints that hijack the stream (attach, exec start, BuildKit session/gRPC).
    pub fn hijacks(&self) -> bool {
        if self.header("upgrade").is_some()
            || self.header("connection").is_some_and(|v| v.to_ascii_lowercase().contains("upgrade"))
        {
            return true;
        }
        let path = strip_version(path_only(&self.path));
        path.ends_with("/attach")
            || (path.starts_with("/exec/") && path.ends_with("/start"))
            || path == "/session"
            || path.starts_with("/grpc")
    }

    /// The container reference of `POST [/v1.x]/containers/{id}/start`.
    pub fn start_target(&self) -> Option<&str> {
        if !self.method.eq_ignore_ascii_case("POST") {
            return None;
        }
        let path = strip_version(path_only(&self.path));
        let rest = path.strip_prefix("/containers/")?;
        let (id, tail) = rest.split_once('/')?;
        let ok = !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-%".contains(&b));
        (tail == "start" && ok).then_some(id)
    }
}

/// Whether a request makes the VM's data disk grow: starting or creating containers (their
/// writes), pulling, loading, building or committing images, creating volumes, copying files
/// in, exec. Reads, stops, kills, deletes and prunes are not: they are how space is freed.
pub fn grows_data(req: &RequestHead) -> bool {
    let method = req.method.to_ascii_uppercase();
    let path = strip_version(path_only(&req.path));
    if method == "PUT" {
        return path.starts_with("/containers/") && path.ends_with("/archive");
    }
    if method != "POST" {
        return false;
    }
    if matches!(
        path,
        "/containers/create"
            | "/images/create"
            | "/images/load"
            | "/build"
            | "/commit"
            | "/volumes/create"
            | "/session"
            | "/plugins/pull"
            | "/plugins/create"
    ) || path.starts_with("/grpc")
    {
        return true;
    }
    if let Some(rest) = path.strip_prefix("/containers/")
        && let Some((_, action)) = rest.split_once('/')
    {
        return matches!(action, "start" | "restart" | "unpause" | "exec" | "archive");
    }
    path.starts_with("/exec/") && path.ends_with("/start")
}

/// A request the daemon answers itself: HTTP status and Docker-style message.
pub type Refusal = (u16, String);

fn path_only(target: &str) -> &str {
    target.split(['?', '#']).next().unwrap_or(target)
}

/// `/v1.47/containers/…` -> `/containers/…`.
fn strip_version(path: &str) -> &str {
    if let Some(rest) = path.strip_prefix("/v")
        && let Some((version, tail)) = rest.split_once('/')
        && !version.is_empty()
        && version.bytes().all(|b| b.is_ascii_digit() || b == b'.')
    {
        return path.get(path.len() - tail.len() - 1..).unwrap_or(path);
    }
    path
}

/// Parses a request head (request line + headers, CRLF CRLF included).
pub fn parse_head(raw: &[u8]) -> Option<RequestHead> {
    let text = std::str::from_utf8(raw).ok()?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next().filter(|m| !m.is_empty() && m.bytes().all(|b| b.is_ascii_uppercase()))?;
    let path = first.next().filter(|p| p.starts_with('/'))?;
    if !first.next().is_some_and(|v| v.starts_with("HTTP/1.")) {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            break;
        }
        let (k, v) = line.split_once(':')?;
        headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
    }
    Some(RequestHead { method: method.to_string(), path: path.to_string(), headers })
}

/// Reads one request head. `Ok(None)` at a clean EOF before any byte; `Err` with the bytes read
/// so far when the head is too long or the stream ends inside it.
fn read_head(r: &mut impl BufRead) -> Result<Option<Vec<u8>>, Vec<u8>> {
    let mut head = Vec::new();
    loop {
        let before = head.len();
        match r.read_until(b'\n', &mut head) {
            Ok(0) if head.is_empty() => return Ok(None),
            Ok(0) => return Err(head),
            Ok(_) => {}
            Err(_) => return Err(head),
        }
        if head.len() > MAX_HEAD {
            return Err(head);
        }
        let line = head.get(before..).unwrap_or_default();
        // Tolerate stray CRLFs between requests (RFC 9112 §2.2).
        if (line == b"\r\n" || line == b"\n") && before == 0 {
            head.clear();
            continue;
        }
        if line == b"\r\n" || line == b"\n" {
            return Ok(Some(head));
        }
    }
}

/// A writer to the client shared by both directions (whole writes under the lock).
#[derive(Clone)]
struct Shared(Arc<Mutex<UnixStream>>);

impl Write for Shared {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut s = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        s.write_all(buf)?;
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner).flush()
    }
}

/// A Docker-style error response that keeps the connection open.
pub fn error_response(status: u16, message: &str) -> Vec<u8> {
    let reason = match status {
        400 => "Bad Request",
        404 => "Not Found",
        409 => "Conflict",
        503 => "Service Unavailable",
        507 => "Insufficient Storage",
        _ => "Internal Server Error",
    };
    let body = serde_json::json!({ "message": message }).to_string();
    format!(
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn copy_exact(r: &mut impl Read, w: &mut impl Write, mut n: u64) -> io::Result<()> {
    let mut buf = vec![0u8; BUF];
    while n > 0 {
        let want = usize::try_from(n.min(BUF as u64)).unwrap_or(BUF);
        let slot = buf.get_mut(..want).unwrap_or_default();
        let got = r.read(slot)?;
        if got == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "request body ended early"));
        }
        w.write_all(slot.get(..got).unwrap_or_default())?;
        n = n.saturating_sub(got as u64);
    }
    Ok(())
}

/// Copies a chunked body verbatim (sizes, extensions, trailers).
fn copy_chunked(r: &mut impl BufRead, w: &mut impl Write) -> io::Result<()> {
    let bad = || io::Error::new(io::ErrorKind::InvalidData, "bad chunked request body");
    loop {
        let mut line = Vec::new();
        if r.by_ref().take(1024).read_until(b'\n', &mut line)? == 0 || !line.ends_with(b"\n") {
            return Err(bad());
        }
        w.write_all(&line)?;
        let text = std::str::from_utf8(&line).map_err(|_| bad())?;
        let size_text = text.trim().split(';').next().unwrap_or_default();
        let size = u64::from_str_radix(size_text, 16).map_err(|_| bad())?;
        if size == 0 {
            // Trailers until the empty line.
            loop {
                let mut t = Vec::new();
                if r.by_ref().take(8 * 1024).read_until(b'\n', &mut t)? == 0 {
                    return Err(bad());
                }
                w.write_all(&t)?;
                if t == b"\r\n" || t == b"\n" {
                    return Ok(());
                }
            }
        }
        copy_exact(r, w, size.saturating_add(2))?;
    }
}

fn copy_body(r: &mut impl BufRead, w: &mut impl Write, body: Body) -> io::Result<()> {
    match body {
        Body::None => Ok(()),
        Body::Length(n) => copy_exact(r, w, n),
        Body::Chunked => copy_chunked(r, w),
    }
}

/// How [`forward_requests`] ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum End {
    /// The client finished sending (EOF between requests).
    Closed,
    /// The rest of the client's stream is not HTTP requests (a hijacked attach/exec stream, an
    /// unparseable head): copy it through raw. What was read of it has been forwarded.
    Raw,
}

/// Reads requests from `client`, forwards them to `upstream` (raw bytes; the caller frames
/// them), and asks `check` about each first: `Some((status, message))` answers the client on
/// `reply` instead of forwarding (the request's body is read and dropped). `upstream` is
/// flushed after every request.
pub fn forward_requests(
    client: &mut impl BufRead,
    upstream: &mut impl Write,
    reply: &mut impl Write,
    check: &dyn Fn(&RequestHead) -> Option<Refusal>,
) -> io::Result<End> {
    loop {
        let head = match read_head(client) {
            Ok(Some(h)) => h,
            Ok(None) => return Ok(End::Closed),
            Err(partial) => {
                upstream.write_all(&partial)?;
                upstream.flush()?;
                return Ok(End::Raw);
            }
        };
        let req = parse_head(&head);
        let body = req.as_ref().and_then(RequestHead::body);
        let (Some(req), Some(body)) = (req, body) else {
            upstream.write_all(&head)?;
            upstream.flush()?;
            return Ok(End::Raw);
        };
        if let Some((status, message)) = check(&req) {
            copy_body(client, &mut io::sink(), body)?;
            reply.write_all(&error_response(status, &message))?;
            reply.flush()?;
            continue;
        }
        upstream.write_all(&head)?;
        copy_body(client, upstream, body)?;
        upstream.flush()?;
        if req.hijacks() {
            return Ok(End::Raw);
        }
    }
}

/// Collects plain bytes into `Data` frames of up to [`BUF`] bytes; `flush` sends what is
/// pending. (Writing each piece of a request as its own frame, a chunk-size line here, a CRLF
/// there, made uploads through the vsock bridge four times slower.)
struct Framer<W: Write> {
    inner: W,
    pending: Vec<u8>,
}

impl<W: Write> Framer<W> {
    fn new(inner: W) -> Self {
        Self { inner, pending: Vec::with_capacity(BUF) }
    }
}

impl<W: Write> Write for Framer<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.pending.extend_from_slice(buf);
        if self.pending.len() >= BUF {
            self.flush()?;
        }
        Ok(buf.len())
    }
    fn flush(&mut self) -> io::Result<()> {
        if !self.pending.is_empty() {
            wire::write_data(&mut self.inner, &self.pending)?;
            self.pending.clear();
        }
        self.inner.flush()
    }
}

/// Splices a Docker API client with dockerd's framed stream (like `splice::splice`), running
/// the client's requests through [`forward_requests`].
pub fn proxy(
    client: UnixStream,
    framed: UnixStream,
    check: impl Fn(&RequestHead) -> Option<Refusal> + Send + 'static,
) -> io::Result<()> {
    let shared = Shared(Arc::new(Mutex::new(client.try_clone()?)));
    let mut reply = shared.clone();
    let client_reader = client.try_clone()?;
    let mut framed_writer = framed.try_clone()?;
    let up = thread::Builder::new().name("api-up".into()).spawn(move || {
        let mut reader = BufReader::with_capacity(BUF, client_reader);
        let mut framer = Framer::new(&mut framed_writer);
        let result = forward_requests(&mut reader, &mut framer, &mut reply, &check);
        let flushed = framer.flush();
        drop(framer);
        match (result, flushed) {
            (Ok(End::Closed), Ok(())) => {
                let _ = wire::write_frame(&mut framed_writer, FrameKind::Eof, &[]);
            }
            // Raw from here: what is buffered in `reader` first, then the socket. An error
            // mid-request cannot be recovered either, so the rest goes through as is.
            _ => {
                let _ = raw_to_framed(&mut reader, &mut framed_writer);
            }
        }
        let _ = reader.get_ref().shutdown(Shutdown::Read);
    })?;

    let mut framed_reader = framed;
    let mut writer = shared.clone();
    let (end, _) = framed_to_raw(&mut framed_reader, &mut writer, |_, _| {});
    match end {
        FramedEnd::Eof | FramedEnd::Exit(_) => {
            let _ = client.shutdown(Shutdown::Write);
        }
        FramedEnd::Closed | FramedEnd::RawFailed => {
            let _ = client.shutdown(Shutdown::Both);
            let _ = framed_reader.shutdown(Shutdown::Both);
        }
    }
    let _ = up.join();
    let _ = framed_reader.shutdown(Shutdown::Both);
    let _ = client.shutdown(Shutdown::Both);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    fn head(raw: &str) -> RequestHead {
        parse_head(raw.as_bytes()).unwrap()
    }

    #[test]
    fn parses_heads_and_finds_start_requests() {
        let h =
            head("POST /v1.47/containers/abc123/start?detachKeys=x HTTP/1.1\r\nHost: d\r\nContent-Length: 0\r\n\r\n");
        assert_eq!(h.start_target(), Some("abc123"));
        assert_eq!(h.body(), Some(Body::Length(0)));
        assert!(!h.hijacks());
        assert_eq!(head("POST /containers/web-1/start HTTP/1.1\r\n\r\n").start_target(), Some("web-1"));
        assert_eq!(head("POST /containers/web/stop HTTP/1.1\r\n\r\n").start_target(), None);
        assert_eq!(head("GET /containers/web/start HTTP/1.1\r\n\r\n").start_target(), None);
        assert_eq!(head("POST /containers//start HTTP/1.1\r\n\r\n").start_target(), None);
        assert_eq!(head("POST /containers/a/../start HTTP/1.1\r\n\r\n").start_target(), None);
        assert_eq!(head("POST /vx/containers/a/start HTTP/1.1\r\n\r\n").start_target(), None);
        assert_eq!(head("POST /exec/abc/start HTTP/1.1\r\n\r\n").start_target(), None);
        assert!(parse_head(b"garbage\r\n\r\n").is_none());
        assert!(parse_head(b"GET nopath HTTP/1.1\r\n\r\n").is_none());
        assert!(parse_head(b"GET / SPDY\r\n\r\n").is_none());
        assert!(parse_head(b"GET / HTTP/1.1\r\nno-colon\r\n\r\n").is_none());
        assert!(parse_head(&[0xff, 0xfe, b'\r', b'\n']).is_none());
    }

    #[test]
    fn body_framing_and_hijacks() {
        assert_eq!(head("POST /build HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n").body(), Some(Body::Chunked));
        assert_eq!(head("GET /_ping HTTP/1.1\r\n\r\n").body(), Some(Body::None));
        assert_eq!(head("POST /x HTTP/1.1\r\nContent-Length: nope\r\n\r\n").body(), None);
        assert!(head("POST /v1.47/containers/a/attach?stream=1 HTTP/1.1\r\n\r\n").hijacks());
        assert!(head("POST /exec/abc/start HTTP/1.1\r\n\r\n").hijacks());
        assert!(head("POST /session HTTP/1.1\r\n\r\n").hijacks());
        assert!(head("POST /grpc HTTP/1.1\r\n\r\n").hijacks());
        assert!(head("POST /x HTTP/1.1\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n\r\n").hijacks());
        assert!(!head("GET /containers/json HTTP/1.1\r\nConnection: keep-alive\r\n\r\n").hijacks());
    }

    /// The ports check as the server wires it: container starts only, 500.
    fn starts(check: &dyn Fn(&str) -> Result<(), String>) -> impl Fn(&RequestHead) -> Option<Refusal> + '_ {
        move |req: &RequestHead| req.start_target().and_then(|id| check(id).err()).map(|m| (500, m))
    }

    fn run(input: &[u8], check: &dyn Fn(&str) -> Result<(), String>) -> (Vec<u8>, Vec<u8>) {
        run_with(input, &starts(check))
    }

    fn run_with(input: &[u8], check: &dyn Fn(&RequestHead) -> Option<Refusal>) -> (Vec<u8>, Vec<u8>) {
        let mut client = Cursor::new(input.to_vec());
        let (mut up, mut reply) = (Vec::new(), Vec::new());
        if forward_requests(&mut client, &mut up, &mut reply, check).unwrap() == End::Raw {
            io::copy(&mut client, &mut up).unwrap();
        }
        (up, reply)
    }

    #[test]
    fn refused_start_is_answered_and_the_connection_goes_on() {
        let ping = "GET /_ping HTTP/1.1\r\nHost: d\r\n\r\n";
        let start_a = "POST /v1.47/containers/aaa/start HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        let start_b = "POST /containers/bbb/start HTTP/1.1\r\nContent-Length: 0\r\n\r\n";
        let build = "POST /build HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n3;x\r\nabc\r\n0\r\nT: 1\r\n\r\n";
        let input = format!("{ping}{start_a}\r\n{start_b}{build}");
        let check = |id: &str| if id == "aaa" { Err("Bind for 127.0.0.1:8080 failed".to_string()) } else { Ok(()) };
        let (up, reply) = run(input.as_bytes(), &check);
        assert_eq!(String::from_utf8(up).unwrap(), format!("{ping}{start_b}{build}"));
        let reply = String::from_utf8(reply).unwrap();
        assert!(reply.starts_with("HTTP/1.1 500 Internal Server Error\r\n"), "{reply}");
        let body = reply.split("\r\n\r\n").nth(1).unwrap();
        let v: serde_json::Value = serde_json::from_str(body).unwrap();
        assert_eq!(v["message"], "Bind for 127.0.0.1:8080 failed");
        assert!(reply.contains(&format!("Content-Length: {}\r\n", body.len())));
    }

    #[test]
    fn data_growing_requests() {
        let grows = |raw: &str| grows_data(&head(&format!("{raw} HTTP/1.1\r\n\r\n")));
        for yes in [
            "POST /v1.47/containers/create?name=x",
            "POST /containers/db/start",
            "POST /containers/db/restart?t=1",
            "POST /containers/db/unpause",
            "POST /containers/db/exec",
            "POST /exec/abc/start",
            "PUT /containers/db/archive?path=/x",
            "POST /images/create?fromImage=alpine",
            "POST /images/load",
            "POST /build?t=x",
            "POST /commit?container=db",
            "POST /volumes/create",
            "POST /session",
            "POST /grpc",
            "POST /plugins/pull",
        ] {
            assert!(grows(yes), "{yes}");
        }
        for no in [
            "GET /containers/json",
            "GET /containers/db/archive?path=/x",
            "HEAD /containers/db/archive?path=/x",
            "POST /containers/db/stop",
            "POST /containers/db/kill",
            "POST /containers/db/wait",
            "POST /containers/db/pause",
            "POST /containers/db/rename?name=y",
            "DELETE /containers/db?v=1",
            "DELETE /images/alpine",
            "DELETE /volumes/v",
            "POST /containers/prune",
            "POST /images/prune",
            "POST /volumes/prune",
            "POST /build/prune",
            "POST /networks/prune",
            "GET /system/df",
            "GET /_ping",
            "GET /events",
        ] {
            assert!(!grows(no), "{no}");
        }
    }

    #[test]
    fn refusals_answer_any_request_with_its_status_and_drop_its_body() {
        let pull = "POST /images/create?fromImage=x HTTP/1.1\r\nContent-Length: 4\r\n\r\nbody";
        let exec = "POST /exec/abc/start HTTP/1.1\r\nContent-Length: 2\r\n\r\n{}";
        let list = "GET /containers/json HTTP/1.1\r\n\r\n";
        let check = |req: &RequestHead| grows_data(req).then(|| (507, "disk full".to_string()));
        let (up, reply) = run_with(format!("{pull}{exec}{list}").as_bytes(), &check);
        // The exec start is refused before it can hijack the connection: the list still goes up.
        assert_eq!(String::from_utf8(up).unwrap(), list);
        let reply = String::from_utf8(reply).unwrap();
        assert_eq!(reply.matches("HTTP/1.1 507 Insufficient Storage\r\n").count(), 2, "{reply}");
        assert!(reply.contains(r#"{"message":"disk full"}"#));
    }

    #[test]
    fn hijacked_and_unparseable_streams_pass_through_raw() {
        let check = |_: &str| -> Result<(), String> { Err("must not be asked".into()) };
        let attach = "POST /containers/a/attach?stdin=1 HTTP/1.1\r\nUpgrade: tcp\r\nConnection: Upgrade\r\n\r\n";
        let after = "POST /containers/a/start HTTP/1.1\r\n\r\nraw stdin bytes \x00\x01";
        let (up, reply) = run(format!("{attach}{after}").as_bytes(), &check);
        assert_eq!(String::from_utf8(up).unwrap(), format!("{attach}{after}"));
        assert!(reply.is_empty());

        for input in [
            &b"\x16\x03\x01 TLS hello, not HTTP\r\n\r\nPOST /containers/a/start HTTP/1.1\r\n\r\n"[..],
            b"POST /x HTTP/1.1\r\nContent-Length: zz\r\n\r\nPOST /containers/a/start HTTP/1.1\r\n\r\n",
            b"GET / HTTP/1.1\r\nHost: truncated",
        ] {
            let (up, reply) = run(input, &check);
            assert_eq!(up, input);
            assert!(reply.is_empty());
        }
        // A head larger than MAX_HEAD is passed through too.
        let big = format!("GET / HTTP/1.1\r\nX: {}\r\n\r\n", "a".repeat(MAX_HEAD + 10));
        let (up, _) = run(big.as_bytes(), &check);
        assert_eq!(up, big.as_bytes());
    }

    #[test]
    fn truncated_bodies_are_errors_not_hangs() {
        let mut client = Cursor::new(b"POST /x HTTP/1.1\r\nContent-Length: 10\r\n\r\nshort".to_vec());
        let r = forward_requests(&mut client, &mut Vec::new(), &mut Vec::new(), &|_| None);
        assert!(r.is_err());
        let mut client = Cursor::new(b"POST /x HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n".to_vec());
        let r = forward_requests(&mut client, &mut Vec::new(), &mut Vec::new(), &|_| None);
        assert!(r.is_err());
    }

    #[test]
    fn framer_coalesces_small_writes_into_large_frames() {
        let mut out = Vec::new();
        let mut f = Framer::new(&mut out);
        for _ in 0..3 {
            f.write_all(b"5\r\n").unwrap();
            f.write_all(b"hello").unwrap();
            f.write_all(b"\r\n").unwrap();
        }
        f.write_all(&vec![7u8; BUF]).unwrap(); // crosses the threshold: one frame
        f.write_all(b"tail").unwrap();
        f.flush().unwrap();
        f.flush().unwrap(); // nothing pending: no empty frame
        drop(f);
        let mut cursor = Cursor::new(out);
        let mut payload = Vec::new();
        let mut sizes = Vec::new();
        while let Some(kind) = wire::read_frame(&mut cursor, &mut payload).unwrap() {
            assert_eq!(kind, FrameKind::Data);
            sizes.push(payload.len());
        }
        assert_eq!(sizes, vec![30 + BUF, 4]);
    }

    /// The whole proxy over socket pairs: framing, the error answer, half-close.
    #[test]
    fn proxy_frames_requests_and_answers_refused_starts() {
        let (mut docker_cli, client_end) = UnixStream::pair().unwrap();
        let (framed_end, mut guest) = UnixStream::pair().unwrap();
        let t = thread::spawn(move || {
            proxy(client_end, framed_end, |req: &RequestHead| {
                (req.start_target() == Some("bad")).then(|| (500, "taken".to_string()))
            })
            .unwrap()
        });
        docker_cli.write_all(b"POST /containers/bad/start HTTP/1.1\r\n\r\n").unwrap();
        let mut reply = vec![0u8; 512];
        let n = docker_cli.read(&mut reply).unwrap();
        let reply = String::from_utf8_lossy(&reply[..n]).to_string();
        assert!(reply.starts_with("HTTP/1.1 500"), "{reply}");
        assert!(reply.ends_with(r#"{"message":"taken"}"#), "{reply}");

        docker_cli.write_all(b"POST /containers/good/start HTTP/1.1\r\n\r\n").unwrap();
        docker_cli.shutdown(Shutdown::Write).unwrap();
        let mut got = Vec::new();
        let (end, _) = framed_to_raw(&mut guest, &mut got, |_, _| {});
        assert_eq!(end, FramedEnd::Eof);
        assert_eq!(got, b"POST /containers/good/start HTTP/1.1\r\n\r\n");
        wire::write_data(&mut guest, b"HTTP/1.1 204 No Content\r\n\r\n").unwrap();
        wire::write_frame(&mut guest, FrameKind::Eof, &[]).unwrap();
        let mut rest = Vec::new();
        docker_cli.read_to_end(&mut rest).unwrap();
        assert_eq!(rest, b"HTTP/1.1 204 No Content\r\n\r\n");
        drop(guest);
        t.join().unwrap();
    }
}
