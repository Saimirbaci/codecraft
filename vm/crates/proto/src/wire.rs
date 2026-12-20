//! Host <-> guest wire protocol, carried over vsock.
//!
//! Every connection starts with one JSON [`Request`] line from the side that connected and one
//! JSON [`Response`] line back. For [`Request::Connect`] and [`Request::Exec`] the rest of the
//! connection is a stream of [frames](write_frame) in both directions.
//!
//! Why frames and not raw bytes: libkrun's vsock-to-unix-socket bridge turns a half-close
//! (`shutdown(SHUT_WR)`) on the host side into a full reset of the guest connection. Docker's
//! attach protocol relies on half-close to deliver stdin EOF (`echo x | docker run -i …`), so we
//! carry EOF in-band as a frame and never half-close the vsock connection itself.

use std::io::{self, Read, Write};

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};

/// Guest vsock port the agent listens on; the host connects to it (Docker API, port forwards,
/// exec, shutdown). libkrun exposes it on the host as the unix socket `run/agent.sock`.
pub const AGENT_PORT: u32 = 1024;
/// Guest vsock port the guest connects to; the host daemon serves it on `run/host.sock`
/// (outbound TCP and DNS for the guest and its containers).
pub const HOST_PORT: u32 = 1025;
/// Wire protocol version, reported by [`Request::Ping`].
pub const PROTOCOL_VERSION: u32 = 1;
/// Longest request/response line accepted.
pub const MAX_LINE: usize = 256 * 1024;
/// Largest frame payload accepted (writers split larger buffers).
pub const MAX_FRAME: usize = 1 << 20;
/// The guest's view of the host. TCP to this address reaches the host's loopback
/// (`host.docker.internal`).
pub const GATEWAY_IP: &str = "10.200.0.1";
/// The guest's own address on its (dummy) uplink; it also serves DNS on port 53.
pub const GUEST_IP: &str = "10.200.0.2";
/// Prefix length of the uplink network.
pub const UPLINK_PREFIX: u8 = 24;
/// Port of the guest's transparent egress proxy (nftables redirects outbound TCP here).
pub const EGRESS_PROXY_PORT: u16 = 15001;
/// The Docker Engine API socket inside the guest.
pub const GUEST_DOCKER_SOCK: &str = "/var/run/docker.sock";

/// A request: the first line of every vsock connection.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Request {
    /// Liveness and version check. Answered, then the connection closes.
    Ping,
    /// Open a byte stream to `target` (then frames).
    Connect { target: Target },
    /// Run a command (then frames; the guest sends [`FrameKind::Exit`] last).
    Exec {
        argv: Vec<String>,
        #[serde(default)]
        tty: bool,
        #[serde(default)]
        rows: u16,
        #[serde(default)]
        cols: u16,
        #[serde(default)]
        env: Vec<String>,
    },
    /// Resolve one DNS query (hex-encoded wire format); the response carries `{"answer": hex}`.
    Dns { query: String },
    /// Guest facts (memory, load, disk) as JSON data.
    Info,
    /// Stop dockerd cleanly, sync and power the VM off.
    Shutdown,
}

/// Where a [`Request::Connect`] goes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Target {
    /// `ip:port`.
    Tcp(String),
    /// Absolute unix socket path.
    Unix(String),
    /// `ip:port` over UDP: each `Data` frame is one datagram, both ways ([`crate::udp`]).
    Udp(String),
}

/// The answer line to a [`Request`].
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Response {
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl Response {
    pub fn ok() -> Self {
        Self { ok: true, error: None, data: None }
    }

    pub fn ok_with(data: serde_json::Value) -> Self {
        Self { ok: true, error: None, data: Some(data) }
    }

    pub fn err(message: impl Into<String>) -> Self {
        Self { ok: false, error: Some(message.into()), data: None }
    }

    /// Turns a negative response into an `io::Error`.
    pub fn into_result(self) -> io::Result<Option<serde_json::Value>> {
        if self.ok {
            Ok(self.data)
        } else {
            Err(io::Error::other(self.error.unwrap_or_else(|| "request failed".to_string())))
        }
    }
}

/// Reads one `\n`-terminated line, byte by byte so nothing after the newline is consumed (frames
/// may follow). `Ok(None)` on EOF before the first byte.
pub fn read_line(r: &mut impl Read) -> io::Result<Option<String>> {
    let mut line = Vec::new();
    let mut byte = [0u8; 1];
    loop {
        match r.read(&mut byte) {
            Ok(0) => {
                if line.is_empty() {
                    return Ok(None);
                }
                return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed mid-line"));
            }
            Ok(_) => {
                if byte[0] == b'\n' {
                    break;
                }
                if line.len() >= MAX_LINE {
                    return Err(io::Error::new(io::ErrorKind::InvalidData, "line too long"));
                }
                line.push(byte[0]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    if line.last() == Some(&b'\r') {
        line.pop();
    }
    String::from_utf8(line).map(Some).map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "line is not UTF-8"))
}

/// Reads one JSON line into `T`. EOF is an `UnexpectedEof` error.
pub fn read_json<T: DeserializeOwned>(r: &mut impl Read) -> io::Result<T> {
    let line = read_line(r)?.ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "connection closed"))?;
    serde_json::from_str(&line).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, format!("bad message: {e}")))
}

/// Writes `value` as one JSON line and flushes.
pub fn write_json<T: Serialize>(w: &mut impl Write, value: &T) -> io::Result<()> {
    let mut line = serde_json::to_vec(value).map_err(io::Error::other)?;
    line.push(b'\n');
    w.write_all(&line)?;
    w.flush()
}

/// Sends `request` and reads the response, failing on a negative one.
pub fn call(stream: &mut (impl Read + Write), request: &Request) -> io::Result<Option<serde_json::Value>> {
    write_json(stream, request)?;
    let response: Response = read_json(stream)?;
    response.into_result()
}

/// Frame types. A frame is `kind: u8`, `len: u32` (big endian), then `len` payload bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum FrameKind {
    /// Stream bytes.
    Data = 0,
    /// The sender will send no more data (half-close). Empty payload.
    Eof = 1,
    /// Terminal size: `rows: u16`, `cols: u16`, big endian.
    Resize = 2,
    /// Exit status of an exec'd process: `i32`, big endian. Last frame of an exec.
    Exit = 3,
}

impl FrameKind {
    fn from_byte(b: u8) -> Option<Self> {
        match b {
            0 => Some(Self::Data),
            1 => Some(Self::Eof),
            2 => Some(Self::Resize),
            3 => Some(Self::Exit),
            _ => None,
        }
    }
}

/// Writes one frame. Payloads over [`MAX_FRAME`] are rejected; use [`write_data`] for data.
pub fn write_frame(w: &mut impl Write, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    if payload.len() > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidInput, "frame too large"));
    }
    let len =
        u32::try_from(payload.len()).map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "frame too large"))?;
    let mut header = [0u8; 5];
    header[0] = kind as u8;
    header[1..].copy_from_slice(&len.to_be_bytes());
    // One write for small frames keeps packets together on the vsock.
    if payload.len() <= 16 * 1024 {
        let mut buf = Vec::with_capacity(5 + payload.len());
        buf.extend_from_slice(&header);
        buf.extend_from_slice(payload);
        w.write_all(&buf)?;
    } else {
        w.write_all(&header)?;
        w.write_all(payload)?;
    }
    w.flush()
}

/// Writes `data` as one or more `Data` frames.
pub fn write_data(w: &mut impl Write, data: &[u8]) -> io::Result<()> {
    for chunk in data.chunks(MAX_FRAME) {
        write_frame(w, FrameKind::Data, chunk)?;
    }
    Ok(())
}

/// Writes a `Resize` frame.
pub fn write_resize(w: &mut impl Write, rows: u16, cols: u16) -> io::Result<()> {
    let mut p = [0u8; 4];
    p[..2].copy_from_slice(&rows.to_be_bytes());
    p[2..].copy_from_slice(&cols.to_be_bytes());
    write_frame(w, FrameKind::Resize, &p)
}

/// Writes an `Exit` frame.
pub fn write_exit(w: &mut impl Write, code: i32) -> io::Result<()> {
    write_frame(w, FrameKind::Exit, &code.to_be_bytes())
}

/// Reads one frame into `payload` (replacing its contents). `Ok(None)` on a clean EOF between
/// frames.
pub fn read_frame(r: &mut impl Read, payload: &mut Vec<u8>) -> io::Result<Option<FrameKind>> {
    let mut header = [0u8; 5];
    let mut filled = 0;
    while filled < header.len() {
        let Some(slot) = header.get_mut(filled..) else { break };
        match r.read(slot) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "truncated frame header")),
            Ok(n) => filled += n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => {}
            Err(e) => return Err(e),
        }
    }
    let kind = FrameKind::from_byte(header[0])
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("unknown frame kind {}", header[0])))?;
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    payload.clear();
    payload.resize(len, 0);
    r.read_exact(payload)?;
    Ok(Some(kind))
}

/// Decodes a `Resize` payload.
pub fn parse_resize(payload: &[u8]) -> Option<(u16, u16)> {
    match payload {
        [a, b, c, d] => Some((u16::from_be_bytes([*a, *b]), u16::from_be_bytes([*c, *d]))),
        _ => None,
    }
}

/// Decodes an `Exit` payload.
pub fn parse_exit(payload: &[u8]) -> Option<i32> {
    match payload {
        [a, b, c, d] => Some(i32::from_be_bytes([*a, *b, *c, *d])),
        _ => None,
    }
}

/// Lowercase hex encoding (for DNS packets in JSON).
pub fn hex_encode(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        s.push(char::from(DIGITS[usize::from(b >> 4)]));
        s.push(char::from(DIGITS[usize::from(b & 0x0f)]));
    }
    s
}

/// Inverse of [`hex_encode`]; `None` on odd length or a non-hex digit.
pub fn hex_decode(s: &str) -> Option<Vec<u8>> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return None;
    }
    let nibble = |c: u8| -> Option<u8> {
        match c {
            b'0'..=b'9' => Some(c - b'0'),
            b'a'..=b'f' => Some(c - b'a' + 10),
            b'A'..=b'F' => Some(c - b'A' + 10),
            _ => None,
        }
    };
    bytes.chunks(2).map(|pair| Some((nibble(*pair.first()?)? << 4) | nibble(*pair.get(1)?)?)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;

    #[test]
    fn requests_round_trip_as_tagged_json() {
        let cases = vec![
            Request::Ping,
            Request::Connect { target: Target::Tcp("127.0.0.1:8080".into()) },
            Request::Connect { target: Target::Unix("/var/run/docker.sock".into()) },
            Request::Exec { argv: vec!["sh".into()], tty: true, rows: 24, cols: 80, env: vec![] },
            Request::Dns { query: "abcd".into() },
            Request::Info,
            Request::Shutdown,
        ];
        for req in cases {
            let mut buf = Vec::new();
            write_json(&mut buf, &req).unwrap();
            assert_eq!(buf.last(), Some(&b'\n'));
            let back: Request = read_json(&mut Cursor::new(buf)).unwrap();
            assert_eq!(back, req);
        }
        let json = serde_json::to_string(&Request::Connect { target: Target::Tcp("1.2.3.4:5".into()) }).unwrap();
        assert_eq!(json, r#"{"op":"connect","target":{"tcp":"1.2.3.4:5"}}"#);
    }

    #[test]
    fn exec_defaults_optional_fields() {
        let req: Request = serde_json::from_str(r#"{"op":"exec","argv":["ls"]}"#).unwrap();
        assert_eq!(req, Request::Exec { argv: vec!["ls".into()], tty: false, rows: 0, cols: 0, env: vec![] });
    }

    #[test]
    fn read_line_stops_at_newline_and_leaves_the_rest() {
        let mut c = Cursor::new(b"{\"ok\":true}\r\nREST".to_vec());
        assert_eq!(read_line(&mut c).unwrap().as_deref(), Some("{\"ok\":true}"));
        let mut rest = String::new();
        c.read_to_string(&mut rest).unwrap();
        assert_eq!(rest, "REST");
    }

    #[test]
    fn read_line_eof_handling() {
        assert_eq!(read_line(&mut Cursor::new(Vec::new())).unwrap(), None);
        let err = read_line(&mut Cursor::new(b"partial".to_vec())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
        let err = read_json::<Response>(&mut Cursor::new(Vec::new())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::UnexpectedEof);
    }

    #[test]
    fn read_line_rejects_garbage() {
        let long = vec![b'a'; MAX_LINE + 10];
        assert_eq!(read_line(&mut Cursor::new(long)).unwrap_err().kind(), io::ErrorKind::InvalidData);
        assert_eq!(
            read_line(&mut Cursor::new(vec![0xff, 0xfe, b'\n'])).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        let err = read_json::<Request>(&mut Cursor::new(b"{\"op\":\"nope\"}\n".to_vec())).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn response_into_result() {
        assert!(Response::ok().into_result().unwrap().is_none());
        assert_eq!(Response::ok_with(serde_json::json!(1)).into_result().unwrap(), Some(serde_json::json!(1)));
        assert_eq!(Response::err("boom").into_result().unwrap_err().to_string(), "boom");
        let r: Response = serde_json::from_str(r#"{"ok":false}"#).unwrap();
        assert_eq!(r.into_result().unwrap_err().to_string(), "request failed");
    }

    #[test]
    fn frames_round_trip() {
        let mut buf = Vec::new();
        write_data(&mut buf, b"hello").unwrap();
        write_resize(&mut buf, 40, 120).unwrap();
        write_frame(&mut buf, FrameKind::Eof, &[]).unwrap();
        write_exit(&mut buf, -3).unwrap();
        let big = vec![7u8; MAX_FRAME + 5];
        write_data(&mut buf, &big).unwrap();

        let mut c = Cursor::new(buf);
        let mut p = Vec::new();
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Data));
        assert_eq!(p, b"hello");
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Resize));
        assert_eq!(parse_resize(&p), Some((40, 120)));
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Eof));
        assert!(p.is_empty());
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Exit));
        assert_eq!(parse_exit(&p), Some(-3));
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Data));
        assert_eq!(p.len(), MAX_FRAME);
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), Some(FrameKind::Data));
        assert_eq!(p.len(), 5);
        assert_eq!(read_frame(&mut c, &mut p).unwrap(), None);
    }

    #[test]
    fn hostile_frames_are_errors_not_panics() {
        let mut p = Vec::new();
        // Unknown kind.
        assert!(read_frame(&mut Cursor::new(vec![9, 0, 0, 0, 0]), &mut p).is_err());
        // Length beyond the cap: must not allocate 4 GiB.
        assert!(read_frame(&mut Cursor::new(vec![0, 0xff, 0xff, 0xff, 0xff]), &mut p).is_err());
        // Truncated header and payload.
        assert!(read_frame(&mut Cursor::new(vec![0, 0]), &mut p).is_err());
        assert!(read_frame(&mut Cursor::new(vec![0, 0, 0, 0, 4, 1]), &mut p).is_err());
        assert_eq!(parse_resize(&[1, 2, 3]), None);
        assert_eq!(parse_exit(&[]), None);
        assert!(write_frame(&mut Vec::new(), FrameKind::Data, &vec![0; MAX_FRAME + 1]).is_err());
    }

    #[test]
    fn hex_round_trip() {
        let data = [0u8, 1, 0x7f, 0x80, 0xff];
        let s = hex_encode(&data);
        assert_eq!(s, "00017f80ff");
        assert_eq!(hex_decode(&s).unwrap(), data);
        assert_eq!(hex_decode("ABcd").unwrap(), vec![0xab, 0xcd]);
        assert_eq!(hex_decode("abc"), None);
        assert_eq!(hex_decode("zz"), None);
    }
}
