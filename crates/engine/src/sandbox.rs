//! Sandboxes agents (and people) run commands in ([`codecraft_containers::sandbox`]).
//!
//! - **Container sandboxes**: a container on the selected engine with only a working tree
//!   mounted (at the same path), no network unless asked, capped memory/CPUs/processes and no
//!   privilege escalation. `sandbox.exec` runs a shell command in it and collects the output.
//! - **The light sandbox** (`sandbox: "light"`): the command runs on this machine under the OS
//!   sandbox (Seatbelt / bubblewrap): writes only to the tree, temp folders and build caches; no
//!   keys or credentials; no network unless asked.
//!
//! Engine calls and commands run on worker threads; [`pump`] applies their results.

use std::collections::VecDeque;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::Serialize;

use codecraft_containers::sandbox::{self as policy, Light, Limits, Network, Policy};
use codecraft_containers::{Client, ExecOutput};
use codecraft_workspace::NotificationLevel;

use crate::Session;

/// The name of the light (OS) sandbox in `sandbox.exec`.
pub const LIGHT: &str = "light";
/// Output kept per stream of one run.
pub const MAX_OUTPUT: usize = 1024 * 1024;
/// Runs kept (oldest finished dropped first).
const MAX_RUNS: usize = 100;
/// Default and largest run time.
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(10 * 60);
pub const MAX_TIMEOUT: Duration = Duration::from_secs(2 * 60 * 60);
/// Run a command with a kill timer when the image has `timeout` (coreutils or busybox).
const TIMED: &str = "if command -v timeout >/dev/null 2>&1; then exec timeout -s KILL \"$1\" sh -c \"$0\"; else exec sh -c \"$0\"; fi";

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase", tag = "state", content = "error")]
pub enum Status {
    Creating,
    Ready,
    Failed(String),
    Removing,
}

#[derive(Clone, Debug, Serialize)]
pub struct Sandbox {
    pub name: String,
    pub image: String,
    /// The tree mounted in it (empty when found on the engine without a known tree).
    pub root: PathBuf,
    pub limits: Limits,
    /// The container id once created.
    pub container: Option<String>,
    pub status: Status,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Run {
    pub id: u64,
    pub sandbox: String,
    pub command: String,
    pub done: bool,
    pub exit_code: Option<i64>,
    pub stdout: String,
    pub stderr: String,
    pub truncated: bool,
    pub error: Option<String>,
    #[serde(skip)]
    pub started: Instant,
    pub seconds: f64,
}

enum Msg {
    Created { name: String, result: Result<String, String> },
    Removed { name: String, result: Result<(), String> },
    Found(Vec<(String, String, String)>),
    Done { id: u64, result: Result<ExecOutput, String> },
}

#[derive(Default)]
pub struct SandboxState {
    pub sandboxes: Vec<Sandbox>,
    pub runs: VecDeque<Run>,
    next_run: u64,
    pending: usize,
    channel: Option<(Sender<Msg>, Receiver<Msg>)>,
}

impl std::fmt::Debug for SandboxState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SandboxState").field("sandboxes", &self.sandboxes).field("runs", &self.runs.len()).finish()
    }
}

impl SandboxState {
    pub fn busy(&self) -> bool {
        self.pending > 0
    }

    pub fn get(&self, name: &str) -> Option<&Sandbox> {
        self.sandboxes.iter().find(|s| s.name == name)
    }

    pub fn run(&self, id: u64) -> Option<&Run> {
        self.runs.iter().find(|r| r.id == id)
    }

    fn spawn(&mut self, job: impl FnOnce() -> Msg + Send + 'static) {
        let (tx, _) = self.channel.get_or_insert_with(unbounded);
        let tx = tx.clone();
        self.pending += 1;
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
    }
}

/// A sandbox name: letters, digits, `-`, `_` (it becomes part of a container name).
pub fn valid_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 40
        && name != LIGHT
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
}

/// `uid:gid` of the tree's owner for a native Linux engine (files the container writes then
/// belong to the user); VM engines (macOS, Docker Desktop) map ownership themselves.
fn user_for(client: &Client, root: &Path) -> Option<String> {
    #[cfg(target_os = "linux")]
    {
        use std::os::unix::fs::MetadataExt;
        let native = client.socket.starts_with("/var/run") || client.socket.starts_with("/run");
        let meta = std::fs::metadata(root).ok()?;
        return native.then(|| format!("{}:{}", meta.uid(), meta.gid()));
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (client, root);
        None
    }
}

/// Create (pull the image if needed) and start a container sandbox in the background.
pub fn create(s: &mut Session, name: String, image: String, root: PathBuf, limits: Limits) -> Result<(), String> {
    let client = s.docker.client().ok_or("no container engine socket (start OrbStack, Docker, Colima, Podman or the CodeCraft engine)")?;
    if s.sandbox.get(&name).is_some_and(|b| b.status != Status::Removing) {
        return Err(format!("a sandbox named {name} exists"));
    }
    s.sandbox.sandboxes.retain(|b| b.name != name);
    s.sandbox.sandboxes.push(Sandbox {
        name: name.clone(),
        image: image.clone(),
        root: root.clone(),
        limits: limits.clone(),
        container: None,
        status: Status::Creating,
    });
    let user = user_for(&client, &root);
    s.sandbox.spawn(move || {
        let result = (|| {
            if !client.image_exists(&image).map_err(|e| e.to_string())? {
                client.pull_wait(&image).map_err(|e| format!("pulling {image}: {e}"))?;
            }
            let spec = policy::container_spec(&name, &image, &root, &limits, user);
            let id = client.create(&spec).map_err(|e| e.to_string())?;
            if let Err(e) = client.container_action(&id, "start") {
                let _ = client.remove_container(&id, true, true);
                return Err(e.to_string());
            }
            Ok(id)
        })();
        Msg::Created { name, result }
    });
    Ok(())
}

/// Remove a container sandbox (and its container).
pub fn remove(s: &mut Session, name: &str) -> Result<(), String> {
    let b = s.sandbox.sandboxes.iter_mut().find(|b| b.name == name).ok_or_else(|| format!("no sandbox {name}"))?;
    let Some(id) = b.container.clone() else {
        s.sandbox.sandboxes.retain(|b| b.name != name);
        return Ok(());
    };
    b.status = Status::Removing;
    let client = s.docker.client().ok_or("no container engine socket")?;
    let name = name.to_string();
    s.sandbox.spawn(move || Msg::Removed { name, result: client.remove_container(&id, true, true).map_err(|e| e.to_string()) });
    Ok(())
}

/// Find sandbox containers left from earlier sessions.
pub fn discover(s: &mut Session) {
    let Some(client) = s.docker.client() else { return };
    s.sandbox.spawn(move || {
        let found = client
            .containers_labelled(policy::LABEL)
            .map(|list| {
                list.into_iter()
                    .filter(|c| c.state == "running")
                    .filter_map(|c| {
                        let name = c.labels.iter().find(|(k, _)| k == policy::LABEL).map(|(_, v)| v.clone())?;
                        Some((name, c.id, c.image))
                    })
                    .collect()
            })
            .unwrap_or_default();
        Msg::Found(found)
    });
}

fn new_run(s: &mut Session, sandbox: &str, command: &str) -> u64 {
    s.sandbox.next_run += 1;
    let id = s.sandbox.next_run;
    while s.sandbox.runs.len() >= MAX_RUNS {
        match s.sandbox.runs.iter().position(|r| r.done) {
            Some(i) => {
                s.sandbox.runs.remove(i);
            }
            None => break,
        }
    }
    s.sandbox.runs.push_back(Run {
        id,
        sandbox: sandbox.to_string(),
        command: command.to_string(),
        done: false,
        exit_code: None,
        stdout: String::new(),
        stderr: String::new(),
        truncated: false,
        error: None,
        started: Instant::now(),
        seconds: 0.0,
    });
    id
}

/// Run `command` (a shell command line) in a sandbox; returns the run id. `root` and `network`
/// apply to the light sandbox (a container sandbox has its own).
pub fn exec(
    s: &mut Session,
    sandbox: &str,
    command: &str,
    timeout: Duration,
    root: PathBuf,
    network: Network,
) -> Result<u64, String> {
    if sandbox == LIGHT {
        let light = Light::detect().ok_or("no OS sandbox on this machine (macOS sandbox-exec or Linux bwrap)")?;
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let (program, mut args) = light.wrap(&Policy::for_command(&root, &home, network));
        args.extend(["/bin/sh".into(), "-c".into(), command.to_string()]);
        let id = new_run(s, sandbox, command);
        s.sandbox.spawn(move || Msg::Done { id, result: run_local(&program, &args, &root, timeout) });
        return Ok(id);
    }
    let b = s.sandbox.get(sandbox).ok_or_else(|| format!("no sandbox {sandbox}"))?;
    let container = match (&b.status, &b.container) {
        (Status::Ready, Some(c)) => c.clone(),
        (Status::Creating, _) => return Err(format!("sandbox {sandbox} is still being created")),
        (Status::Failed(e), _) => return Err(format!("sandbox {sandbox} failed: {e}")),
        _ => return Err(format!("sandbox {sandbox} is not running")),
    };
    let workdir = Some(b.root.display().to_string()).filter(|r| !r.is_empty());
    let client = s.docker.client().ok_or("no container engine socket")?;
    let id = new_run(s, sandbox, command);
    let cmd = vec!["sh".into(), "-c".into(), TIMED.into(), command.to_string(), timeout.as_secs().to_string()];
    s.sandbox.spawn(move || Msg::Done {
        id,
        result: client.exec(&container, &cmd, &[], workdir.as_deref(), None, MAX_OUTPUT).map_err(|e| e.to_string()),
    });
    Ok(id)
}

/// Run a program here with a timeout, collecting at most [`MAX_OUTPUT`] per stream.
fn run_local(program: &Path, args: &[String], cwd: &Path, timeout: Duration) -> Result<ExecOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    fn reader<R: Read + Send + 'static>(r: Option<R>) -> Receiver<(String, bool)> {
        let (tx, rx) = crossbeam_channel::bounded(1);
        std::thread::spawn(move || {
            let mut buf = Vec::new();
            if let Some(r) = r {
                let _ = r.take(MAX_OUTPUT as u64 + 1).read_to_end(&mut buf);
            }
            let cut = buf.len() > MAX_OUTPUT;
            buf.truncate(MAX_OUTPUT);
            let _ = tx.send((String::from_utf8_lossy(&buf).into_owned(), cut));
        });
        rx
    }
    let (out, err) = (reader(child.stdout.take()), reader(child.stderr.take()));
    let start = Instant::now();
    let code = loop {
        match child.try_wait() {
            Ok(Some(st)) => break st.code().map(i64::from).unwrap_or(-1),
            Ok(None) => {}
            Err(e) => return Err(e.to_string()),
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break -1;
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    let grace = Duration::from_secs(2);
    let (stdout, c1) = out.recv_timeout(grace).unwrap_or_default();
    let (mut stderr, c2) = err.recv_timeout(grace).unwrap_or_default();
    if start.elapsed() > timeout {
        stderr.push_str(&format!("\n[killed after {} s]", timeout.as_secs()));
    }
    Ok(ExecOutput { exit_code: code, stdout, stderr, truncated: c1 || c2 })
}

/// Apply background results. Returns true if anything changed.
pub(crate) fn pump(s: &mut Session) -> bool {
    let msgs: Vec<Msg> = s.sandbox.channel.as_ref().map(|(_, rx)| rx.try_iter().collect()).unwrap_or_default();
    let changed = !msgs.is_empty();
    for m in msgs {
        s.sandbox.pending = s.sandbox.pending.saturating_sub(1);
        match m {
            Msg::Created { name, result } => {
                let Some(b) = s.sandbox.sandboxes.iter_mut().find(|b| b.name == name) else { continue };
                match result {
                    Ok(id) => {
                        b.container = Some(id);
                        b.status = Status::Ready;
                        s.status = format!("Sandbox {name} is ready");
                    }
                    Err(e) => {
                        b.status = Status::Failed(e.clone());
                        s.notify(NotificationLevel::Error, &format!("Sandbox {name}"), e);
                    }
                }
            }
            Msg::Removed { name, result } => match result {
                Ok(()) => s.sandbox.sandboxes.retain(|b| b.name != name),
                Err(e) => {
                    if let Some(b) = s.sandbox.sandboxes.iter_mut().find(|b| b.name == name) {
                        b.status = Status::Failed(e.clone());
                    }
                    s.notify(NotificationLevel::Error, &format!("Removing sandbox {name}"), e);
                }
            },
            Msg::Found(found) => {
                for (name, id, image) in found {
                    if s.sandbox.get(&name).is_none() {
                        s.sandbox.sandboxes.push(Sandbox {
                            name,
                            image,
                            root: PathBuf::new(),
                            limits: Limits::default(),
                            container: Some(id),
                            status: Status::Ready,
                        });
                    }
                }
            }
            Msg::Done { id, result } => {
                let Some(r) = s.sandbox.runs.iter_mut().find(|r| r.id == id) else { continue };
                r.done = true;
                r.seconds = (r.started.elapsed().as_secs_f64() * 10.0).round() / 10.0;
                match result {
                    Ok(out) => {
                        r.exit_code = Some(out.exit_code);
                        r.stdout = out.stdout;
                        r.stderr = out.stderr;
                        r.truncated = out.truncated;
                    }
                    Err(e) => r.error = Some(e),
                }
            }
        }
    }
    changed
}
