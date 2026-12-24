//! A Docker Engine API client over a unix socket for `ccengine migrate`: JSON calls and streamed
//! bodies in both directions (one connection per request, `Connection: close`).
//!
//! A client made with [`Api::read_only`] refuses every method but `GET` before it opens a
//! connection: the migration source is opened that way for `--dry-run`, so a dry run cannot
//! change the source whatever the code above it does.

use std::io::{self, BufReader, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::time::Duration;

use codecraft_engine_proto::http::{self, ChunkedWriter, Head};
use serde_json::Value;

/// Most bytes of an error or JSON body we read.
const MAX_JSON: u64 = 64 * 1024 * 1024;
/// Size of one chunk of a streamed request body.
pub const STREAM_BUF: usize = 256 * 1024;
/// A stalled peer fails the request after this long without a byte.
const IO_TIMEOUT: Duration = Duration::from_secs(600);

/// Which engine an [`Api`] talks to (for messages).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Source,
    Target,
}

impl Side {
    pub fn as_str(self) -> &'static str {
        match self {
            Side::Source => "source",
            Side::Target => "target",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Api {
    sock: PathBuf,
    side: Side,
    read_only: bool,
}

/// A streamed response body (owns its connection).
pub type BodyReader = Box<dyn Read>;

impl Api {
    pub fn new(sock: impl Into<PathBuf>, side: Side) -> Self {
        Self { sock: sock.into(), side, read_only: false }
    }

    /// A client that only ever sends `GET`.
    pub fn read_only(sock: impl Into<PathBuf>, side: Side) -> Self {
        Self { sock: sock.into(), side, read_only: true }
    }

    pub fn side(&self) -> Side {
        self.side
    }

    fn guard(&self, method: &str, path: &str) -> Result<(), String> {
        if self.read_only && method != "GET" {
            return Err(format!("refusing {method} {path}: the {} is opened read-only", self.side.as_str()));
        }
        Ok(())
    }

    fn connect(&self) -> Result<UnixStream, String> {
        let s = UnixStream::connect(&self.sock)
            .map_err(|e| format!("cannot connect to the {} ({}): {e}", self.side.as_str(), self.sock.display()))?;
        let _ = s.set_read_timeout(Some(IO_TIMEOUT));
        let _ = s.set_write_timeout(Some(IO_TIMEOUT));
        Ok(s)
    }

    fn err(&self, method: &str, path: &str, status: u16, body: &[u8]) -> String {
        let msg = serde_json::from_slice::<Value>(body)
            .ok()
            .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
            .unwrap_or_else(|| String::from_utf8_lossy(body).trim().chars().take(500).collect());
        format!("{} {method} {}: HTTP {status}: {msg}", self.side.as_str(), path_only(path))
    }

    /// One request with an optional JSON body; returns the status and the parsed body
    /// (`Value::Null` when empty or not JSON).
    pub fn call(&self, method: &str, path: &str, body: Option<&Value>) -> Result<(u16, Value, Vec<u8>), String> {
        self.guard(method, path)?;
        let mut s = self.connect()?;
        let bytes = match body {
            Some(v) => Some(serde_json::to_vec(v).map_err(|e| e.to_string())?),
            None => None,
        };
        let io_err = |e: io::Error| format!("{} {method} {}: {e}", self.side.as_str(), path_only(path));
        http::write_request(&mut s, method, path, bytes.as_deref()).map_err(io_err)?;
        let mut r = BufReader::new(s);
        let head = http::read_head(&mut r).map_err(io_err)?;
        let mut raw = Vec::new();
        http::body_reader(&head, &mut r).take(MAX_JSON).read_to_end(&mut raw).map_err(io_err)?;
        let v = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        Ok((head.status, v, raw))
    }

    /// Like [`Api::call`] but a non-2xx status is an error.
    pub fn ok(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Value, String> {
        let (status, v, raw) = self.call(method, path, body)?;
        if (200..300).contains(&status) || status == 304 { Ok(v) } else { Err(self.err(method, path, status, &raw)) }
    }

    pub fn get(&self, path: &str) -> Result<Value, String> {
        self.ok("GET", path, None)
    }

    /// `GET` with the body as a stream (for archives and image tars).
    pub fn get_stream(&self, path: &str) -> Result<BodyReader, String> {
        let mut s = self.connect()?;
        let io_err = |e: io::Error| format!("{} GET {}: {e}", self.side.as_str(), path_only(path));
        http::write_request(&mut s, "GET", path, None).map_err(io_err)?;
        let mut r = BufReader::with_capacity(STREAM_BUF, s);
        let head = http::read_head(&mut r).map_err(io_err)?;
        if !(200..300).contains(&head.status) {
            let mut raw = Vec::new();
            let _ = http::body_reader(&head, &mut r).take(64 * 1024).read_to_end(&mut raw);
            return Err(self.err("GET", path, head.status, &raw));
        }
        Ok(body_reader_owned(&head, r))
    }

    /// Sends `body` as a chunked request body in [`STREAM_BUF`] pieces (never more in memory),
    /// calling `progress` with the running byte count; returns the status and response body.
    /// A non-2xx status is an error.
    pub fn send_stream(
        &self,
        method: &str,
        path: &str,
        content_type: &str,
        body: &mut dyn Read,
        progress: &mut dyn FnMut(u64),
    ) -> Result<Vec<u8>, String> {
        self.guard(method, path)?;
        let s = self.connect()?;
        let label = format!("{} {method} {}", self.side.as_str(), path_only(path));
        let mut w = s.try_clone().map_err(|e| format!("{label}: {e}"))?;
        let sent = (|| -> Result<(), String> {
            http::write_head(&mut w, method, path, &[("Content-Type", content_type), ("Transfer-Encoding", "chunked")])
                .map_err(|e| format!("{label}: {e}"))?;
            let mut cw = ChunkedWriter::new(&mut w);
            let mut buf = vec![0u8; STREAM_BUF];
            let mut total = 0u64;
            loop {
                let n = match body.read(&mut buf) {
                    Ok(0) => break,
                    Ok(n) => n,
                    Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                    Err(e) => return Err(format!("{label}: reading the data to send: {e}")),
                };
                cw.write_all(buf.get(..n).unwrap_or_default()).map_err(|e| format!("{label}: {e}"))?;
                total = total.saturating_add(n as u64);
                progress(total);
            }
            cw.finish().map_err(|e| format!("{label}: {e}"))?;
            Ok(())
        })();
        // Read the answer even when sending failed: the server may have refused early.
        let mut r = BufReader::new(s);
        let answer = http::read_head(&mut r).and_then(|head| {
            let mut raw = Vec::new();
            http::body_reader(&head, &mut r).take(MAX_JSON).read_to_end(&mut raw)?;
            Ok((head, raw))
        });
        match (sent, answer) {
            (Ok(()), Ok((head, raw))) if (200..300).contains(&head.status) => Ok(raw),
            (_, Ok((head, raw))) if !(200..300).contains(&head.status) => {
                Err(self.err(method, path, head.status, &raw))
            }
            (Err(e), _) => Err(e),
            (Ok(()), Err(e)) => Err(format!("{label}: {e}")),
            (Ok(()), Ok(_)) => Err(format!("{label}: unexpected answer")),
        }
    }
}

fn body_reader_owned(head: &Head, r: BufReader<UnixStream>) -> BodyReader {
    if head.is_chunked() {
        Box::new(http::ChunkedReader::new(r))
    } else if let Some(len) = head.content_length() {
        Box::new(r.take(len as u64))
    } else {
        Box::new(r)
    }
}

fn path_only(path: &str) -> &str {
    path.split('?').next().unwrap_or(path)
}

/// `?k=v&k2=v2` with escaped values.
pub fn query(pairs: &[(&str, &str)]) -> String {
    let mut out = String::new();
    for (i, (k, v)) in pairs.iter().enumerate() {
        out.push(if i == 0 { '?' } else { '&' });
        out.push_str(k);
        out.push('=');
        out.push_str(&http::query_escape(v));
    }
    out
}

/// A path segment (container/volume/image name or id).
pub fn seg(s: &str) -> String {
    http::query_escape(s)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn read_only_client_refuses_writes_without_connecting() {
        let api = Api::read_only("/nonexistent/docker.sock", Side::Source);
        for m in ["POST", "PUT", "DELETE", "HEAD", "PATCH"] {
            let e = api.call(m, "/containers/x/stop", None).unwrap_err();
            assert!(e.contains("read-only"), "{e}");
        }
        let e = api.send_stream("PUT", "/x", "application/x-tar", &mut io::empty(), &mut |_| {}).unwrap_err();
        assert!(e.contains("read-only"), "{e}");
        // GET goes on to connect (and fails on the missing socket, not on the guard).
        assert!(api.get("/info").unwrap_err().contains("cannot connect"));
    }

    #[test]
    fn query_strings_escape_values() {
        assert_eq!(query(&[("names", "a/b:1"), ("x", "y")]), "?names=a%2Fb%3A1&x=y");
        assert_eq!(seg("my vol"), "my%20vol");
    }
}
