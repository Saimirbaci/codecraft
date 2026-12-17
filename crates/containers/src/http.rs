//! A small HTTP/1.1 client over a local socket: just what the Docker Engine API needs (JSON
//! requests, `Content-Length`, chunked and read-to-end bodies, long-lived streams that another
//! thread can close).

use std::io::{BufRead, BufReader, Read, Write};
use std::path::Path;
use std::time::Duration;

use crate::Error;

/// Longest status line plus headers.
const MAX_HEAD: usize = 64 * 1024;
/// Largest body read whole ([`Response::body`]); streams have no cap.
pub const MAX_BODY: u64 = 64 * 1024 * 1024;

#[cfg(unix)]
type Socket = std::os::unix::net::UnixStream;

#[cfg(unix)]
fn connect(path: &Path, timeout: Option<Duration>) -> Result<Socket, Error> {
    let s = Socket::connect(path).map_err(|e| Error::Connect(path.display().to_string(), e.to_string()))?;
    s.set_read_timeout(timeout).map_err(Error::io)?;
    s.set_write_timeout(Some(timeout.unwrap_or(Duration::from_secs(30)))).map_err(Error::io)?;
    Ok(s)
}

#[cfg(not(unix))]
type Socket = std::fs::File;

/// Windows named pipes and other transports come with the Windows engine.
#[cfg(not(unix))]
fn connect(path: &Path, _timeout: Option<Duration>) -> Result<Socket, Error> {
    Err(Error::Connect(path.display().to_string(), "only Unix sockets are supported on this platform".into()))
}

/// Closes a stream from another thread (the reader's blocking `read` then returns).
#[derive(Debug)]
pub struct Closer(Option<Socket>);

impl Closer {
    pub fn close(&self) {
        #[cfg(unix)]
        if let Some(s) = &self.0 {
            let _ = s.shutdown(std::net::Shutdown::Both);
        }
    }
}

#[derive(Debug)]
enum Framing {
    Length(u64),
    Chunked { left: u64, done: bool },
    Eof,
}

/// A response body being read (`Read`), with chunked decoding.
#[derive(Debug)]
pub struct Body {
    inner: BufReader<Socket>,
    framing: Framing,
}

impl Body {
    fn next_chunk(&mut self) -> std::io::Result<u64> {
        let mut line = String::new();
        let mut take = (&mut self.inner).take(1024);
        take.read_line(&mut line)?;
        let size = line.trim().split(';').next().unwrap_or_default().trim();
        if size.is_empty() {
            return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunked body ended early"));
        }
        u64::from_str_radix(size, 16)
            .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("bad chunk size {size:?}")))
    }

    fn skip_crlf(&mut self) -> std::io::Result<()> {
        let mut line = String::new();
        (&mut self.inner).take(1024).read_line(&mut line)?;
        Ok(())
    }

    /// The rest of the body, at most `cap` bytes.
    pub fn read_all(&mut self, cap: u64) -> Result<Vec<u8>, Error> {
        let mut out = Vec::new();
        self.take(cap.saturating_add(1)).read_to_end(&mut out).map_err(Error::io)?;
        if out.len() as u64 > cap {
            return Err(Error::TooLarge(cap));
        }
        Ok(out)
    }
}

impl Read for Body {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        loop {
            match &mut self.framing {
                Framing::Eof => return self.inner.read(buf),
                Framing::Length(0) => return Ok(0),
                Framing::Length(left) => {
                    let max = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                    let n = self.inner.read(buf.get_mut(..max).unwrap_or_default())?;
                    *left = left.saturating_sub(n as u64);
                    return Ok(n);
                }
                Framing::Chunked { done: true, .. } => return Ok(0),
                Framing::Chunked { left: 0, .. } => {
                    let size = self.next_chunk()?;
                    if size == 0 {
                        // Trailers until the empty line.
                        loop {
                            let mut line = String::new();
                            let n = (&mut self.inner).take(8 * 1024).read_line(&mut line)?;
                            if n == 0 || line.trim().is_empty() {
                                break;
                            }
                        }
                        self.framing = Framing::Chunked { left: 0, done: true };
                        return Ok(0);
                    }
                    self.framing = Framing::Chunked { left: size, done: false };
                }
                Framing::Chunked { left, .. } => {
                    let max = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                    let n = self.inner.read(buf.get_mut(..max).unwrap_or_default())?;
                    if n == 0 {
                        return Err(std::io::Error::new(std::io::ErrorKind::UnexpectedEof, "chunk ended early"));
                    }
                    *left = left.saturating_sub(n as u64);
                    if *left == 0 {
                        self.skip_crlf()?;
                    }
                    return Ok(n);
                }
            }
        }
    }
}

/// Status and headers; the body is read separately.
#[derive(Debug)]
pub struct Head {
    pub status: u16,
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k.eq_ignore_ascii_case(name)).map(|(_, v)| v.as_str())
    }

    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status) || self.status == 101
    }
}

/// A request in flight: its head, its body and a closer for the socket.
#[derive(Debug)]
pub struct Exchange {
    pub head: Head,
    pub body: Body,
    pub closer: Closer,
}

/// A whole response.
#[derive(Debug)]
pub struct Response {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Response {
    pub fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }
}

/// What to send.
#[derive(Clone, Copy, Debug)]
pub struct Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub body: Option<&'a [u8]>,
    /// Ask for a raw two-way stream (`docker exec` / attach).
    pub upgrade: bool,
    /// Read timeout; `None` waits forever (streams).
    pub timeout: Option<Duration>,
}

impl<'a> Request<'a> {
    pub fn new(method: &'a str, path: &'a str) -> Self {
        Self { method, path, body: None, upgrade: false, timeout: Some(Duration::from_secs(60)) }
    }
}

fn parse_head(raw: &str) -> Result<Head, Error> {
    let mut lines = raw.split("\r\n");
    let status_line = lines.next().unwrap_or_default();
    let mut parts = status_line.splitn(3, ' ');
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(Error::Protocol(format!("not an HTTP response: {status_line:?}")));
    }
    let status = parts
        .next()
        .and_then(|s| s.parse::<u16>().ok())
        .ok_or_else(|| Error::Protocol(format!("bad status line {status_line:?}")))?;
    let headers = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_string(), v.trim().to_string()))
        .collect();
    Ok(Head { status, headers })
}

/// Send a request and read the head; the body is left to the caller.
pub fn send(socket: &Path, req: &Request<'_>) -> Result<Exchange, Error> {
    let stream = connect(socket, req.timeout)?;
    #[cfg(unix)]
    let closer = Closer(stream.try_clone().ok());
    #[cfg(not(unix))]
    let closer = Closer(None);
    let mut head = format!("{} {} HTTP/1.1\r\nHost: docker\r\nUser-Agent: CodeCraft\r\n", req.method, req.path);
    if req.upgrade {
        head.push_str("Connection: Upgrade\r\nUpgrade: tcp\r\n");
    } else {
        head.push_str("Connection: close\r\n");
    }
    if let Some(body) = req.body {
        head.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    } else if matches!(req.method, "POST" | "PUT") {
        head.push_str("Content-Length: 0\r\n");
    }
    head.push_str("\r\n");
    let mut writer = &stream;
    writer.write_all(head.as_bytes()).map_err(Error::io)?;
    if let Some(body) = req.body {
        writer.write_all(body).map_err(Error::io)?;
    }
    writer.flush().map_err(Error::io)?;
    let mut inner = BufReader::new(stream);
    let mut raw = Vec::new();
    loop {
        let mut line = Vec::new();
        let n = (&mut inner).take(MAX_HEAD as u64).read_until(b'\n', &mut line).map_err(Error::io)?;
        if n == 0 {
            return Err(Error::Protocol("the connection closed before the response".into()));
        }
        let end = line == b"\r\n" || line == b"\n";
        raw.extend_from_slice(&line);
        if raw.len() > MAX_HEAD {
            return Err(Error::Protocol("response headers are too long".into()));
        }
        if end {
            break;
        }
    }
    let head = parse_head(String::from_utf8_lossy(&raw).trim_end())?;
    let framing = if head.status == 101 || req.method == "HEAD" || head.status == 204 || head.status == 304 {
        if head.status == 101 { Framing::Eof } else { Framing::Length(0) }
    } else if head.header("Transfer-Encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked")) {
        Framing::Chunked { left: 0, done: false }
    } else if let Some(len) = head.header("Content-Length").and_then(|v| v.parse::<u64>().ok()) {
        Framing::Length(len)
    } else {
        Framing::Eof
    };
    Ok(Exchange { head, body: Body { inner, framing }, closer })
}

/// Send a request and read the whole response (at most [`MAX_BODY`]).
pub fn call(socket: &Path, req: &Request<'_>) -> Result<Response, Error> {
    let mut ex = send(socket, req)?;
    let body = ex.body.read_all(MAX_BODY)?;
    Ok(Response { status: ex.head.status, body })
}

/// Write to a hijacked (upgraded) connection, e.g. stdin of `docker exec`.
#[derive(Debug)]
pub struct Writer(Option<Socket>);

impl Writer {
    pub fn from_closer(c: &Closer) -> Self {
        #[cfg(unix)]
        {
            Self(c.0.as_ref().and_then(|s| s.try_clone().ok()))
        }
        #[cfg(not(unix))]
        {
            let _ = c;
            Self(None)
        }
    }

    pub fn write_all(&mut self, data: &[u8]) -> Result<(), Error> {
        match &mut self.0 {
            Some(s) => s.write_all(data).map_err(Error::io),
            None => Err(Error::Protocol("the connection cannot be written".into())),
        }
    }

    /// Close our sending half (end of stdin).
    pub fn finish(&mut self) {
        #[cfg(unix)]
        if let Some(s) = &self.0 {
            let _ = s.shutdown(std::net::Shutdown::Write);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn heads_parse_and_reject_garbage() {
        let h = parse_head("HTTP/1.1 200 OK\r\nContent-Length: 5\r\nApi-Version: 1.47").unwrap();
        assert_eq!(h.status, 200);
        assert_eq!(h.header("content-length"), Some("5"));
        assert_eq!(h.header("API-VERSION"), Some("1.47"));
        assert!(parse_head("SSH-2.0-OpenSSH").is_err());
        assert!(parse_head("HTTP/1.1 abc").is_err());
        assert!(parse_head("").is_err());
    }
}
