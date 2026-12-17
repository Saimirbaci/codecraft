//! A tiny HTTP/1.1 client, enough for the daemon to talk to the Docker Engine API inside the VM
//! (`/_ping`, `/containers/json`, the `/events` stream). Requests use `Connection: close`.

use std::io::{self, BufRead, BufReader, Read, Write};

/// Most bytes of a non-streaming body we keep.
pub const MAX_BODY: usize = 64 * 1024 * 1024;
const MAX_HEAD: usize = 64 * 1024;

/// Status line and headers of a response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Head {
    pub status: u16,
    /// Header names lowercased.
    pub headers: Vec<(String, String)>,
}

impl Head {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str())
    }

    pub fn is_chunked(&self) -> bool {
        self.header("transfer-encoding").is_some_and(|v| v.to_ascii_lowercase().contains("chunked"))
    }

    pub fn content_length(&self) -> Option<usize> {
        self.header("content-length").and_then(|v| v.trim().parse().ok())
    }
}

/// A complete response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Response {
    pub head: Head,
    pub body: Vec<u8>,
}

/// Writes a request. `body` is sent as JSON.
pub fn write_request(w: &mut impl Write, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<()> {
    let mut req =
        format!("{method} {path} HTTP/1.1\r\nHost: docker\r\nUser-Agent: codecraft-engine\r\nConnection: close\r\n");
    if let Some(body) = body {
        req.push_str(&format!("Content-Type: application/json\r\nContent-Length: {}\r\n", body.len()));
    }
    req.push_str("\r\n");
    w.write_all(req.as_bytes())?;
    if let Some(body) = body {
        w.write_all(body)?;
    }
    w.flush()
}

/// Reads the status line and headers.
pub fn read_head(r: &mut impl BufRead) -> io::Result<Head> {
    let mut total = 0usize;
    let mut line = String::new();
    let bad = |m: &str| io::Error::new(io::ErrorKind::InvalidData, m.to_string());
    total += r.read_line(&mut line)?;
    if line.is_empty() {
        return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "empty HTTP response"));
    }
    let mut parts = line.split_whitespace();
    let version = parts.next().unwrap_or_default();
    if !version.starts_with("HTTP/1.") {
        return Err(bad("not an HTTP/1.x response"));
    }
    let status: u16 = parts.next().and_then(|s| s.parse().ok()).ok_or_else(|| bad("bad status line"))?;
    let mut headers = Vec::new();
    loop {
        line.clear();
        let n = r.read_line(&mut line)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated HTTP headers"));
        }
        total += n;
        if total > MAX_HEAD {
            return Err(bad("HTTP headers too large"));
        }
        let l = line.trim_end_matches(['\r', '\n']);
        if l.is_empty() {
            break;
        }
        if let Some((k, v)) = l.split_once(':') {
            headers.push((k.trim().to_ascii_lowercase(), v.trim().to_string()));
        }
    }
    Ok(Head { status, headers })
}

/// Decodes a chunked body as a plain `Read`.
pub struct ChunkedReader<R> {
    inner: R,
    remaining: usize,
    done: bool,
}

impl<R: BufRead> ChunkedReader<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, remaining: 0, done: false }
    }

    fn next_chunk(&mut self) -> io::Result<()> {
        let mut line = String::new();
        if self.inner.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunked body"));
        }
        let size_str = line.trim().split(';').next().unwrap_or_default();
        let size = usize::from_str_radix(size_str, 16)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad chunk size"))?;
        if size == 0 {
            // Trailers until the empty line.
            loop {
                line.clear();
                if self.inner.read_line(&mut line)? == 0 || line.trim().is_empty() {
                    break;
                }
            }
            self.done = true;
        }
        self.remaining = size;
        Ok(())
    }
}

impl<R: BufRead> Read for ChunkedReader<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.done || buf.is_empty() {
            return Ok(0);
        }
        if self.remaining == 0 {
            self.next_chunk()?;
            if self.done {
                return Ok(0);
            }
        }
        let want = buf.len().min(self.remaining);
        let slot = buf.get_mut(..want).unwrap_or_default();
        let n = self.inner.read(slot)?;
        if n == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated chunk"));
        }
        self.remaining -= n;
        if self.remaining == 0 {
            // CRLF after the chunk data.
            let mut crlf = String::new();
            self.inner.read_line(&mut crlf)?;
        }
        Ok(n)
    }
}

/// The body of a response as a reader (chunked, sized or until EOF).
pub fn body_reader<'a, R: BufRead + 'a>(head: &Head, r: R) -> Box<dyn Read + 'a> {
    if head.is_chunked() {
        Box::new(ChunkedReader::new(r))
    } else if let Some(len) = head.content_length() {
        Box::new(r.take(len as u64))
    } else {
        Box::new(r)
    }
}

/// Sends a request on `stream` and reads the whole response (body capped at [`MAX_BODY`]).
pub fn request<S: Read + Write>(stream: S, method: &str, path: &str, body: Option<&[u8]>) -> io::Result<Response> {
    let mut stream = stream;
    write_request(&mut stream, method, path, body)?;
    let mut reader = BufReader::new(stream);
    let head = read_head(&mut reader)?;
    let mut out = Vec::new();
    body_reader(&head, &mut reader).take(MAX_BODY as u64).read_to_end(&mut out)?;
    Ok(Response { head, body: out })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    struct Duplex {
        input: Cursor<Vec<u8>>,
        output: Vec<u8>,
    }
    impl Read for Duplex {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            self.input.read(buf)
        }
    }
    impl Write for Duplex {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.output.write(buf)
        }
        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn content_length_response() {
        let mut d = Duplex {
            input: Cursor::new(b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nApi-Version: 1.57\r\n\r\nOKextra".to_vec()),
            output: Vec::new(),
        };
        let r = request(&mut d, "GET", "/_ping", None).unwrap();
        assert_eq!(r.head.status, 200);
        assert_eq!(r.head.header("api-version"), Some("1.57"));
        assert_eq!(r.body, b"OK");
        let sent = String::from_utf8(d.output).unwrap();
        assert!(sent.starts_with("GET /_ping HTTP/1.1\r\n"));
        assert!(sent.contains("Connection: close"));
    }

    #[test]
    fn chunked_response_with_extensions_and_trailers() {
        let raw =
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n5;x=y\r\nhello\r\n1\r\n!\r\n0\r\nTrailer: v\r\n\r\n";
        let r = request(Duplex { input: Cursor::new(raw.to_vec()), output: Vec::new() }, "GET", "/", None).unwrap();
        assert_eq!(r.body, b"hello!");
    }

    #[test]
    fn body_until_eof_and_post_body() {
        let mut d = Duplex { input: Cursor::new(b"HTTP/1.0 204 No\r\n\r\nrest".to_vec()), output: Vec::new() };
        let r = request(&mut d, "POST", "/x", Some(b"{}")).unwrap();
        assert_eq!(r.head.status, 204);
        assert_eq!(r.body, b"rest");
        assert!(String::from_utf8(d.output).unwrap().ends_with("Content-Length: 2\r\n\r\n{}"));
    }

    #[test]
    fn malformed_responses_are_errors() {
        for raw in [
            &b""[..],
            b"SSH-2.0 nope\r\n\r\n",
            b"HTTP/1.1 abc OK\r\n\r\n",
            b"HTTP/1.1 200 OK\r\nX: y\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n",
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\n10\r\nshort",
        ] {
            let d = Duplex { input: Cursor::new(raw.to_vec()), output: Vec::new() };
            assert!(request(d, "GET", "/", None).is_err(), "{:?}", String::from_utf8_lossy(raw));
        }
    }
}
