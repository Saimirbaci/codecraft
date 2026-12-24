//! A fake Docker engine (Docker Engine API over a Unix socket) and a fake CodeCraft engine control
//! socket, so the monitor is tested without OrbStack or the real engine.

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

#[derive(Default)]
pub struct Shared {
    /// Request lines received (`GET /containers/json?all=1`).
    pub requests: Mutex<Vec<String>>,
    pub stop: AtomicBool,
    /// Open stats streams right now.
    pub stats_open: AtomicUsize,
    /// Send one event on the next events connection.
    pub emit_event: AtomicBool,
}

pub struct FakeDocker {
    pub shared: Arc<Shared>,
}

impl FakeDocker {
    pub fn start(path: &Path) -> Self {
        let _ = std::fs::remove_file(path);
        let listener = UnixListener::bind(path).unwrap();
        listener.set_nonblocking(true).unwrap();
        let shared = Arc::new(Shared::default());
        let sh = Arc::clone(&shared);
        let p = path.to_path_buf();
        std::thread::spawn(move || {
            while !sh.stop.load(Ordering::SeqCst) {
                match listener.accept() {
                    Ok((s, _)) => {
                        let _ = s.set_nonblocking(false);
                        let sh = Arc::clone(&sh);
                        std::thread::spawn(move || serve(s, &sh));
                    }
                    Err(_) => std::thread::sleep(Duration::from_millis(5)),
                }
            }
            let _ = std::fs::remove_file(&p);
        });
        Self { shared }
    }

    pub fn requests(&self) -> Vec<String> {
        self.shared.requests.lock().unwrap().clone()
    }

    pub fn count(&self, prefix: &str) -> usize {
        self.requests().iter().filter(|r| r.starts_with(prefix)).count()
    }

    pub fn stop(&self) {
        self.shared.stop.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(50));
    }
}

impl Drop for FakeDocker {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

fn read_request(s: &UnixStream) -> Option<String> {
    let mut r = BufReader::new(s.try_clone().ok()?);
    let mut line = String::new();
    r.read_line(&mut line).ok()?;
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        if r.read_line(&mut h).ok()? == 0 {
            break;
        }
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap_or(0);
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).ok()?;
    let mut it = line.split_whitespace();
    Some(format!("{} {}", it.next()?, it.next()?))
}

fn json(s: &mut UnixStream, body: &str) {
    let _ = s.write_all(
        format!("HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes(),
    );
}

fn status(s: &mut UnixStream, code: &str, body: &str) {
    let _ = s.write_all(format!("HTTP/1.1 {code}\r\nContent-Length: {}\r\n\r\n{body}", body.len()).as_bytes());
}

fn chunk(s: &mut UnixStream, data: &[u8]) -> bool {
    let mut out = format!("{:x}\r\n", data.len()).into_bytes();
    out.extend_from_slice(data);
    out.extend_from_slice(b"\r\n");
    s.write_all(&out).is_ok()
}

fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![stream, 0, 0, 0];
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

pub const CONTAINERS: &str = r#"[
 {"Id":"c1","Names":["/shop-web-1"],"Image":"nginx:1","ImageID":"sha256:img1","State":"running","Status":"Up 5 minutes",
  "Ports":[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":18080,"Type":"tcp"}],
  "Labels":{"com.docker.compose.project":"shop","com.docker.compose.service":"web"},
  "Mounts":[{"Type":"volume","Name":"pgdata"}]},
 {"Id":"c2","Names":["/shop-db-1"],"Image":"postgres:16","ImageID":"sha256:img2","State":"exited","Status":"Exited (0) 1 hour ago",
  "Labels":{"com.docker.compose.project":"shop","com.docker.compose.service":"db"}},
 {"Id":"c3","Names":["/lonely"],"Image":"alpine","ImageID":"sha256:img3","State":"running","Status":"Up 1 second","Labels":{}}
]"#;

fn serve(mut s: UnixStream, sh: &Shared) {
    let Some(req) = read_request(&s) else { return };
    sh.requests.lock().unwrap().push(req.clone());
    let (method, path) = req.split_once(' ').unwrap_or_default();
    let stopped = || sh.stop.load(Ordering::SeqCst);
    match (method, path) {
        ("GET", "/_ping") => status(&mut s, "200 OK", "OK"),
        ("GET", "/version") => json(&mut s, r#"{"Version":"29.1","ApiVersion":"1.52","Arch":"arm64","Platform":{"Name":"Fake Engine"}}"#),
        ("GET", "/info") => json(&mut s, r#"{"NCPU":4,"MemTotal":4294967296,"OperatingSystem":"Fake OS"}"#),
        ("GET", "/containers/json?all=1") => json(&mut s, CONTAINERS),
        ("GET", "/images/json") => json(
            &mut s,
            r#"[{"Id":"sha256:img1","RepoTags":["nginx:1"],"Size":50000000},{"Id":"sha256:img9","RepoTags":["old:1"],"Size":9000}]"#,
        ),
        ("GET", "/volumes") => json(
            &mut s,
            r#"{"Volumes":[{"Name":"pgdata","Driver":"local","Mountpoint":"/v/pgdata"},{"Name":"scratch","Driver":"local","Mountpoint":"/v/scratch"}]}"#,
        ),
        ("GET", "/networks") => json(&mut s, r#"[{"Id":"n1","Name":"bridge","Driver":"bridge","Scope":"local"},{"Id":"n2","Name":"shop_default","Driver":"bridge","Scope":"local"}]"#),
        ("GET", "/system/df") => json(
            &mut s,
            r#"{"LayersSize":60000000,"Images":[{"Id":"sha256:img1","Size":50000000,"Containers":1}],
                "Volumes":[{"Name":"pgdata","UsageData":{"Size":123456789,"RefCount":1}},{"Name":"scratch","UsageData":{"Size":4096,"RefCount":0}}],
                "Containers":[],"BuildCache":[{"Size":1000}]}"#,
        ),
        ("GET", "/events") => {
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
            if sh.emit_event.swap(false, Ordering::SeqCst) {
                chunk(&mut s, br#"{"Type":"container","Action":"start","Actor":{"ID":"c3","Attributes":{"name":"lonely"}},"time":1700000000}
"#);
            }
            // Hold until the client hangs up or the engine "stops".
            let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
            let mut b = [0u8; 16];
            while !stopped() {
                match s.read(&mut b) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => break,
                }
            }
        }
        ("GET", p) if p.starts_with("/containers/") && p.contains("/stats?stream=1") => {
            sh.stats_open.fetch_add(1, Ordering::SeqCst);
            let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nTransfer-Encoding: chunked\r\n\r\n");
            let mut n: u64 = 0;
            while !stopped() {
                n += 1;
                let line = format!(
                    "{{\"cpu_stats\":{{\"cpu_usage\":{{\"total_usage\":{}}},\"system_cpu_usage\":{},\"online_cpus\":2}},\
                     \"memory_stats\":{{\"usage\":{},\"limit\":1000000000}},\"networks\":{{\"eth0\":{{\"rx_bytes\":{},\"tx_bytes\":0}}}},\
                     \"blkio_stats\":{{\"io_service_bytes_recursive\":[{{\"op\":\"read\",\"value\":{}}}]}},\"pids_stats\":{{\"current\":3}}}}\n",
                    n * 50_000_000,
                    n * 100_000_000,
                    10_000_000 + n,
                    n * 1000,
                    n * 4096
                );
                if !chunk(&mut s, line.as_bytes()) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(100));
            }
            sh.stats_open.fetch_sub(1, Ordering::SeqCst);
        }
        ("GET", p) if p.starts_with("/containers/c1/logs") => {
            let _ = s.write_all(
                b"HTTP/1.1 200 OK\r\nContent-Type: application/vnd.docker.multiplexed-stream\r\nTransfer-Encoding: chunked\r\n\r\n",
            );
            let mut f = frame(1, b"hello from web\nready\n");
            f.extend(frame(2, b"a warning\n"));
            chunk(&mut s, &f);
            let _ = s.set_read_timeout(Some(Duration::from_millis(50)));
            let mut b = [0u8; 16];
            while !stopped() {
                match s.read(&mut b) {
                    Ok(0) => break,
                    Ok(_) => {}
                    Err(e) if matches!(e.kind(), std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut) => {}
                    Err(_) => break,
                }
            }
        }
        ("POST", p) if p.starts_with("/containers/") => status(&mut s, "204 No Content", ""),
        ("DELETE", "/volumes/pgdata") => status(&mut s, "409 Conflict", r#"{"message":"volume is in use"}"#),
        ("DELETE", _) => status(&mut s, "204 No Content", ""),
        ("POST", p) if p.ends_with("/prune") => json(&mut s, r#"{"SpaceReclaimed":2048}"#),
        _ => status(&mut s, "404 Not Found", r#"{"message":"no such thing"}"#),
    }
}

/// A fake CodeCraft engine home: `engine.sock` answers with `status` (editable), `bin/ccengine` exists.
pub struct FakeEngine {
    pub status: Arc<Mutex<serde_json::Value>>,
    pub ops: Arc<Mutex<Vec<String>>>,
    stop: Arc<AtomicBool>,
}

impl FakeEngine {
    pub fn start(home: &Path, status: serde_json::Value, ccengine_script: &str) -> Self {
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let prog = home.join("bin/ccengine");
        std::fs::write(&prog, ccengine_script).unwrap();
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&prog, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let sock = home.join("engine.sock");
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        listener.set_nonblocking(true).unwrap();
        let status = Arc::new(Mutex::new(status));
        let ops = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (st, op, sp) = (Arc::clone(&status), Arc::clone(&ops), Arc::clone(&stop));
        std::thread::spawn(move || {
            while !sp.load(Ordering::SeqCst) {
                let Ok((s, _)) = listener.accept() else {
                    std::thread::sleep(Duration::from_millis(5));
                    continue;
                };
                let _ = s.set_nonblocking(false);
                let mut line = String::new();
                if BufReader::new(s.try_clone().unwrap()).read_line(&mut line).is_err() {
                    continue;
                }
                let v: serde_json::Value = serde_json::from_str(&line).unwrap_or_default();
                let name = v["op"].as_str().unwrap_or_default().to_string();
                op.lock().unwrap().push(name.clone());
                let data = st.lock().unwrap().clone();
                let reply = serde_json::json!({"ok": true, "data": data});
                let _ = (&s).write_all(format!("{reply}\n").as_bytes());
            }
        });
        Self { status, ops, stop }
    }

    pub fn set(&self, status: serde_json::Value) {
        *self.status.lock().unwrap() = status;
    }

    pub fn ops(&self) -> Vec<String> {
        self.ops.lock().unwrap().clone()
    }
}

impl Drop for FakeEngine {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
    }
}
