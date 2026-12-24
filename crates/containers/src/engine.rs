//! The CodeCraft container engine (`vm/`, contract in `docs/engine-design.md` §5): where it is
//! installed, its status over the control socket, and starting and stopping it. Once running it
//! serves the Docker API on its own socket like any other engine.

use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::Error;

/// Overrides the engine's home (default `~/.codecraft/engine`).
pub const HOME_ENV: &str = "CODECRAFT_ENGINE_HOME";
/// How long `ccengine start` may take (the very first start builds the system image).
pub const START_TIMEOUT: Duration = Duration::from_secs(240);
/// Control requests other than start (stop waits for the VM to exit).
pub const CONTROL_TIMEOUT: Duration = Duration::from_secs(30);
/// Longest control reply read.
const MAX_REPLY: u64 = 1 << 20;

/// A published port the engine forwards from the host.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PortForward {
    pub host_ip: String,
    pub host_port: u16,
    pub protocol: String,
    pub container: String,
}

/// The engine's status (`{"op":"status"}`; fields are only ever added, so all are optional here).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Status {
    pub engine_version: String,
    /// `stopped`, `provisioning`, `starting`, `running`, `stopping` or `failed`.
    pub state: String,
    pub daemon_pid: Option<u32>,
    pub vm_pid: Option<u32>,
    pub uptime_secs: Option<u64>,
    pub last_boot_ms: Option<u64>,
    pub docker_host: String,
    pub containers_running: usize,
    pub active_connections: usize,
    pub ports: Vec<PortForward>,
    pub cpus: u32,
    pub memory_mib: u64,
    pub idle_timeout_secs: u64,
    pub last_error: Option<String>,
    /// Free bytes on the disk that holds the engine's data (`None`: unknown or the guard is off).
    pub disk_free_bytes: Option<u64>,
    /// The disk guard: `ok`, `low` (warning) or `critical` (containers stopped to protect volumes).
    pub disk_guard: String,
    /// Containers (names) the disk guard stopped; `disk_resume` restarts exactly these.
    pub disk_stopped_containers: Vec<String>,
    /// Thresholds of the disk guard in bytes (0 when unknown).
    pub disk_warn_free_bytes: u64,
    pub disk_stop_free_bytes: u64,
    pub disk_resume_free_bytes: u64,
    /// A sentence for the disk guard's current state.
    pub disk_guard_message: Option<String>,
}

impl Status {
    /// The status of an engine whose daemon is not running.
    pub fn down() -> Self {
        Self { state: "stopped".into(), ..Self::default() }
    }

    pub fn running(&self) -> bool {
        self.state == "running"
    }

    /// The disk guard needs attention: space is low or it stopped containers.
    pub fn disk_alert(&self) -> bool {
        matches!(self.disk_guard.as_str(), "low" | "critical") || !self.disk_stopped_containers.is_empty()
    }

    /// The Docker API socket the engine reported.
    pub fn socket(&self) -> Option<PathBuf> {
        crate::endpoint::unix_path(&self.docker_host)
    }
}

/// The engine's installation directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Home {
    pub root: PathBuf,
}

impl Home {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$CODECRAFT_ENGINE_HOME`, else `$HOME/.codecraft/engine`.
    pub fn current() -> Option<Self> {
        if let Some(p) = std::env::var_os(HOME_ENV).filter(|p| !p.is_empty()) {
            return Some(Self::new(p));
        }
        std::env::var_os("HOME")
            .filter(|h| !h.is_empty())
            .map(|h| Self::new(PathBuf::from(h).join(".codecraft/engine")))
    }

    pub fn ccengine(&self) -> PathBuf {
        self.root.join("bin").join("ccengine")
    }

    pub fn docker_sock(&self) -> PathBuf {
        self.root.join("docker.sock")
    }

    pub fn control_sock(&self) -> PathBuf {
        self.root.join("engine.sock")
    }

    pub fn installed(&self) -> bool {
        self.ccengine().is_file()
    }

    /// The status; an engine whose daemon is not running is [`Status::down`].
    pub fn status(&self) -> Result<Status, Error> {
        if !self.control_sock().exists() {
            return Ok(Status::down());
        }
        match control(&self.control_sock(), "status", CONTROL_TIMEOUT) {
            Err(Error::Connect(..)) => Ok(Status::down()),
            r => r,
        }
    }

    /// Start the engine (idempotent): `ccengine start --json` launches the daemon when needed
    /// and returns once Docker answers.
    pub fn start(&self) -> Result<Status, Error> {
        if !self.installed() {
            return Err(Error::Invalid(format!(
                "the CodeCraft engine is not installed ({})",
                self.ccengine().display()
            )));
        }
        let out = run(&self.ccengine(), &["start", "--json"], &self.root, START_TIMEOUT)?;
        parse_status(&out)
    }

    /// Stop the VM and the daemon (`shutdown`); nothing restarts it until the next start.
    pub fn shutdown(&self) -> Result<Status, Error> {
        if !self.control_sock().exists() {
            return Ok(Status::down());
        }
        match control(&self.control_sock(), "shutdown", CONTROL_TIMEOUT) {
            Ok(_) | Err(Error::Connect(..)) => Ok(Status::down()),
            Err(e) => Err(e),
        }
    }
}

impl Home {
    /// Send one control op (`stop`, `disk_resume`, `start_low_disk`, …) and return the status it
    /// answers with. Unlike [`Home::status`], a daemon that is not running is an error.
    pub fn request(&self, op: &str) -> Result<Status, Error> {
        if !op.bytes().all(|b| b.is_ascii_lowercase() || b == b'_') || op.is_empty() || op.len() > 64 {
            return Err(Error::Invalid(format!("bad control op {op:?}")));
        }
        control(&self.control_sock(), op, CONTROL_TIMEOUT)
    }

    /// Stop the VM; the daemon stays and boots it again on the next Docker connection.
    pub fn stop(&self) -> Result<Status, Error> {
        self.request("stop")
    }

    /// Restart the containers the disk guard stopped (refused while space is still short).
    pub fn disk_resume(&self) -> Result<Status, Error> {
        self.request("disk_resume")
    }

    /// Boot in maintenance mode below the disk guard's stop level (container starts stay refused),
    /// so images and the build cache can be pruned.
    pub fn start_low_disk(&self) -> Result<Status, Error> {
        self.request("start_low_disk")
    }
}

/// A status from `ccengine start --json` output (the last JSON line).
fn parse_status(text: &str) -> Result<Status, Error> {
    text.lines()
        .rev()
        .map(str::trim)
        .find(|l| l.starts_with('{'))
        .ok_or_else(|| Error::Protocol(format!("no status in ccengine output: {}", text.trim())))
        .and_then(|l| serde_json::from_str(l).map_err(|e| Error::Protocol(format!("engine status: {e}"))))
}

/// One control request: a JSON line out, `{"ok":true,"data":…}` or `{"ok":false,"error":…}` back.
#[cfg(unix)]
fn control(sock: &Path, op: &str, timeout: Duration) -> Result<Status, Error> {
    use std::os::unix::net::UnixStream;
    let mut stream =
        UnixStream::connect(sock).map_err(|e| Error::Connect(sock.display().to_string(), e.to_string()))?;
    stream.set_read_timeout(Some(timeout)).map_err(Error::io)?;
    stream.set_write_timeout(Some(timeout)).map_err(Error::io)?;
    stream.write_all(format!("{}\n", serde_json::json!({ "op": op })).as_bytes()).map_err(Error::io)?;
    let mut line = String::new();
    BufReader::new(stream.take(MAX_REPLY)).read_line(&mut line).map_err(Error::io)?;
    parse_reply(&line)
}

#[cfg(not(unix))]
fn control(sock: &Path, _op: &str, _timeout: Duration) -> Result<Status, Error> {
    Err(Error::Connect(sock.display().to_string(), "the CodeCraft engine needs macOS or Linux".into()))
}

fn parse_reply(line: &str) -> Result<Status, Error> {
    let v: serde_json::Value =
        serde_json::from_str(line.trim()).map_err(|e| Error::Protocol(format!("engine reply: {e}")))?;
    if v.get("ok").and_then(|o| o.as_bool()) != Some(true) {
        let msg = v.get("error").and_then(|e| e.as_str()).unwrap_or("the engine refused the request");
        return Err(Error::Api { status: 500, message: msg.to_string() });
    }
    match v.get("data") {
        Some(d) if !d.is_null() => {
            serde_json::from_value(d.clone()).map_err(|e| Error::Protocol(format!("engine status: {e}")))
        }
        _ => Ok(Status::down()),
    }
}

/// Run a program with a deadline; stdout on success, stderr (or stdout) as the error otherwise.
fn run(program: &Path, args: &[&str], dir: &Path, timeout: Duration) -> Result<String, Error> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(if dir.is_dir() { dir } else { Path::new("/") })
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| Error::Connect(program.display().to_string(), e.to_string()))?;
    // Readers on threads: a full pipe must not stall the child; a detached grandchild (the daemon)
    // may keep the pipes open, so the reads are only waited for briefly after the exit.
    let reader = |pipe: Option<Box<dyn Read + Send>>| {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(mut p) = pipe {
                let mut chunk = [0u8; 8192];
                while let Ok(n) = p.read(&mut chunk) {
                    if n == 0 || buf.len() > MAX_REPLY as usize {
                        break;
                    }
                    buf.extend_from_slice(chunk.get(..n).unwrap_or_default());
                    // A complete status line is all `start --json` prints.
                    if buf.ends_with(b"}\n") {
                        let _ = tx.send(buf.clone());
                    }
                }
            }
            let _ = tx.send(buf);
        });
        rx
    };
    let out = reader(child.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let err = reader(child.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>));
    let started = Instant::now();
    let status = loop {
        if let Some(st) = child.try_wait().map_err(Error::io)? {
            break st;
        }
        if started.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            return Err(Error::Io(format!(
                "{} {} took longer than {}s",
                program.display(),
                args.join(" "),
                timeout.as_secs()
            )));
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let latest = |rx: std::sync::mpsc::Receiver<Vec<u8>>| {
        let mut last = Vec::new();
        let deadline = Instant::now() + Duration::from_secs(2);
        while let Ok(b) = rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            last = b;
        }
        String::from_utf8_lossy(&last).into_owned()
    };
    let (stdout, stderr) = (latest(out), latest(err));
    if status.success() {
        Ok(stdout)
    } else {
        let msg = if stderr.trim().is_empty() { stdout } else { stderr };
        Err(Error::Invalid(format!("ccengine: {}", msg.trim())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replies_and_statuses_parse_leniently() {
        let s = parse_reply(
            r#"{"ok":true,"data":{"engine_version":"0.1.0","state":"running","daemon_pid":5,"docker_host":"unix:///e/docker.sock","cpus":4,"memory_mib":4096,"idle_timeout_secs":600,"ports":[{"host_ip":"127.0.0.1","host_port":8080,"protocol":"tcp","container":"web"}],"future_field":1}}"#,
        )
        .unwrap();
        assert!(s.running());
        assert_eq!(s.socket(), Some(PathBuf::from("/e/docker.sock")));
        assert_eq!(s.ports.first().map(|p| p.host_port), Some(8080));
        let e = parse_reply(r#"{"ok":false,"error":"no hypervisor"}"#).unwrap_err();
        assert!(e.to_string().contains("no hypervisor"), "{e}");
        assert!(parse_reply("garbage").is_err());
        assert_eq!(parse_reply(r#"{"ok":true}"#).unwrap(), Status::down());
        let started = parse_status("starting…\n{\"state\":\"running\",\"docker_host\":\"unix:///s\"}\n").unwrap();
        assert!(started.running());
        assert!(parse_status("boom").is_err());
    }

    #[test]
    fn disk_guard_fields_are_optional() {
        let old = parse_reply(r#"{"ok":true,"data":{"state":"running"}}"#).unwrap();
        assert!(!old.disk_alert() && old.disk_free_bytes.is_none());
        let s = parse_reply(
            r#"{"ok":true,"data":{"state":"running","disk_free_bytes":4000000000,"disk_guard":"critical","disk_stopped_containers":["db","web"],"disk_stop_free_bytes":5000000000,"disk_guard_message":"only 4 GB free"}}"#,
        )
        .unwrap();
        assert!(s.disk_alert());
        assert_eq!(s.disk_stopped_containers, ["db", "web"]);
        assert_eq!(s.disk_stop_free_bytes, 5_000_000_000);
        let low = parse_reply(r#"{"ok":true,"data":{"disk_guard":"low"}}"#).unwrap();
        assert!(low.disk_alert());
    }

    #[cfg(unix)]
    #[test]
    fn control_ops_go_over_the_socket() {
        use std::os::unix::net::UnixListener;
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        assert!(home.request("disk_resume").is_err(), "no daemon: an error, not a fake status");
        assert!(home.request("bad op\n").is_err());
        let listener = UnixListener::bind(home.control_sock()).unwrap();
        let server = std::thread::spawn(move || {
            let mut ops = Vec::new();
            for _ in 0..2 {
                let (s, _) = listener.accept().unwrap();
                let mut line = String::new();
                BufReader::new(s.try_clone().unwrap()).read_line(&mut line).unwrap();
                let v: serde_json::Value = serde_json::from_str(&line).unwrap();
                let op = v["op"].as_str().unwrap().to_string();
                let reply = if op == "disk_resume" {
                    r#"{"ok":false,"error":"only 3 GB free"}"#
                } else {
                    r#"{"ok":true,"data":{"state":"stopped"}}"#
                };
                (&s).write_all(format!("{reply}\n").as_bytes()).unwrap();
                ops.push(op);
            }
            ops
        });
        assert_eq!(home.stop().unwrap().state, "stopped");
        let e = home.disk_resume().unwrap_err();
        assert!(e.to_string().contains("only 3 GB free"), "{e}");
        assert_eq!(server.join().unwrap(), ["stop", "disk_resume"]);
    }

    #[test]
    fn a_missing_engine_is_down_not_an_error() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path());
        assert!(!home.installed());
        assert_eq!(home.status().unwrap(), Status::down());
        assert_eq!(home.shutdown().unwrap(), Status::down());
        assert!(home.start().is_err());
    }
}
