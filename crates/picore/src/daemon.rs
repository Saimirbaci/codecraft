//! Finding and starting the PI Core daemon (`pi-daemon <data dir>`).
//!
//! The daemon binds a random loopback port, writes an owner-only connection descriptor into its
//! data directory and prints `Connection descriptor <path>` on stderr. We wait (bounded) for that
//! line, read the descriptor, and keep draining stderr into a short log so the pipe never fills.
//!
//! PI Core's terminal front-end is called `pi`, a name another coding agent also uses
//! (`@mariozechner/pi-coding-agent`), so we only ever look for `pi-daemon`.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use crate::client::{Client, Connection};
use crate::{PiCoreError, Result};

pub const DAEMON_BINARY: &str = "pi-daemon";

/// How long the daemon may take to print its descriptor.
const START_TIMEOUT: Duration = Duration::from_secs(20);
/// Lines of daemon stderr kept for diagnostics.
const LOG_LINES: usize = 200;

/// Where to look for `pi-daemon`, most specific first: an explicit path, `$PI_CORE_HOME`'s build
/// output, `~/.cargo/bin`, `~/.local/bin`, Homebrew and the inherited `PATH`.
pub fn find_daemon(explicit: Option<&Path>) -> Option<PathBuf> {
    if let Some(p) = explicit {
        return p.is_file().then(|| p.to_path_buf());
    }
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(home) = std::env::var_os("PI_CORE_HOME").map(PathBuf::from) {
        dirs.push(home.join("target/release"));
        dirs.push(home.join("target/debug"));
    }
    if let Some(home) = std::env::var_os("HOME").map(PathBuf::from) {
        dirs.push(home.join(".cargo/bin"));
        dirs.push(home.join(".local/bin"));
    }
    dirs.push(PathBuf::from("/opt/homebrew/bin"));
    dirs.push(PathBuf::from("/usr/local/bin"));
    if let Some(path) = std::env::var_os("PATH") {
        dirs.extend(std::env::split_paths(&path));
    }
    dirs.into_iter().map(|d| d.join(DAEMON_BINARY)).find(|p| p.is_file())
}

/// A daemon this process started. Dropping it stops the daemon.
pub struct Daemon {
    child: Child,
    client: Client,
    descriptor: PathBuf,
    log: Arc<Mutex<Vec<String>>>,
}

impl Daemon {
    /// Start `program <data_dir>` and connect to it.
    pub fn start(program: &Path, data_dir: &Path) -> Result<Self> {
        Self::start_within(program, data_dir, START_TIMEOUT)
    }

    /// [`Daemon::start`], waiting at most `timeout` for the descriptor.
    pub fn start_within(program: &Path, data_dir: &Path, timeout: Duration) -> Result<Self> {
        std::fs::create_dir_all(data_dir)?;
        let mut child = Command::new(program)
            .arg(data_dir)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|source| PiCoreError::Spawn { program: program.display().to_string(), source })?;
        let log = Arc::new(Mutex::new(Vec::new()));
        let (tx, rx) = std::sync::mpsc::channel::<PathBuf>();
        if let Some(stderr) = child.stderr.take() {
            let log = Arc::clone(&log);
            std::thread::Builder::new().name("pi-daemon-stderr".into()).spawn(move || {
                for line in BufReader::new(stderr).lines().map_while(std::io::Result::ok) {
                    if let Some(path) = descriptor_line(&line) {
                        let _ = tx.send(path);
                    }
                    let mut log = log.lock().unwrap_or_else(PoisonError::into_inner);
                    log.push(line);
                    let excess = log.len().saturating_sub(LOG_LINES);
                    log.drain(..excess);
                }
            })?;
        }
        let descriptor = match rx.recv_timeout(timeout) {
            Ok(p) => p,
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let tail = log.lock().unwrap_or_else(PoisonError::into_inner).join("\n");
                return Err(PiCoreError::Daemon(format!(
                    "{} did not report a connection within {:.1}s{}",
                    program.display(),
                    timeout.as_secs_f32(),
                    if tail.is_empty() { String::new() } else { format!(":\n{tail}") }
                )));
            }
        };
        let client = match Connection::read(&descriptor) {
            Ok(conn) => Client::new(conn),
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e);
            }
        };
        Ok(Self { child, client, descriptor, log })
    }

    pub fn client(&self) -> &Client {
        &self.client
    }

    pub fn pid(&self) -> u32 {
        self.child.id()
    }

    pub fn descriptor(&self) -> &Path {
        &self.descriptor
    }

    /// Recent stderr lines.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// Still running?
    pub fn alive(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }

    /// Ask the daemon to shut down cleanly (SIGINT: it stops its runs and journals their end),
    /// then kill it if it hasn't exited after `grace`.
    pub fn shutdown(&mut self, grace: Duration) {
        if !self.alive() {
            return;
        }
        #[cfg(unix)]
        {
            let _ = Command::new("kill")
                .arg("-INT")
                .arg(self.child.id().to_string())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
            let deadline = std::time::Instant::now() + grace;
            while std::time::Instant::now() < deadline {
                if !self.alive() {
                    return;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
        }
        #[cfg(not(unix))]
        let _ = grace;
        let _ = self.child.kill();
        let _ = self.child.wait();
        // A killed daemon leaves its descriptor behind; it names a dead port.
        let _ = std::fs::remove_file(&self.descriptor);
    }
}

impl Drop for Daemon {
    fn drop(&mut self) {
        self.shutdown(Duration::from_secs(3));
    }
}

/// `Connection descriptor <path>` → the path.
pub fn descriptor_line(line: &str) -> Option<PathBuf> {
    let path = line.trim().strip_prefix("Connection descriptor ")?.trim();
    (!path.is_empty()).then(|| PathBuf::from(path))
}
