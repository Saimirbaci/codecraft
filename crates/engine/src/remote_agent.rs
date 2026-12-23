//! Server mode for Remote Development: a `codecraft-server` process on the SSH host owns the
//! project (like the VS Code and Zed remote servers) and the local project folder is only a
//! cache of the files that were opened.
//!
//! - The tree and Find in Files come from the server ([`AgentLink::scan`], [`AgentLink::find`]).
//! - Files are fetched when opened ([`AgentLink::fetch`]); saves are uploaded with the hash of the
//!   version they were based on, and the server refuses them when the file changed there
//!   meanwhile ([`AgentLink::upload`]).
//! - The server pushes changes; cached files that changed there are fetched again unless they
//!   were edited here too, which is a conflict ([`AgentLink::refresh`]).
//! - The hash of each cached file's server version lives in `.codecraft/remote-files.json`;
//!   there is no snapshot or baseline copy of the project.
//!
//! Every method here blocks on the network: call them from worker threads only (the remote
//! operation queue), never from the UI thread.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use codecraft_remote::agent::{self, Changed, ErrorCode, HelloResult, ReadResult, Reply, Request, WireError};
use codecraft_remote::command as rcmd;
use codecraft_remote::{SshOptions, SshServer};
use crossbeam_channel::{Receiver, Sender, bounded, unbounded};
use serde_json::{Value, json};

/// Where the server's per-file hashes are kept, relative to the local project folder.
pub(crate) const BASES_FILE: &str = ".codecraft/remote-files.json";
/// The folder on the host the server binaries are installed under (like `~/.vscode-server`).
const INSTALL_DIR: &str = ".codecraft-server";
/// The message a conflicting upload fails with; `Follow::ProjectUpload` recognises it.
pub(crate) const CONFLICT: &str = "Remote file changed on the server since it was opened";

const CALL_TIMEOUT: Duration = Duration::from_secs(60);
const SLOW_TIMEOUT: Duration = Duration::from_secs(300);

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// What the server pushes, drained by the engine's pump.
#[derive(Debug)]
pub(crate) enum AgentEvent {
    Changed(Changed),
    /// The connection closed (the message says why).
    Lost(String),
}

/// A failed call.
#[derive(Debug, Clone)]
pub(crate) enum CallError {
    /// The server answered with an error.
    Server(WireError),
    /// No answer: not connected, lost, or timed out.
    Transport(String),
}

impl std::fmt::Display for CallError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            CallError::Server(e) => f.write_str(&e.message),
            CallError::Transport(e) => f.write_str(e),
        }
    }
}

struct Conn {
    stdin: Mutex<ChildStdin>,
    child: Mutex<Child>,
    pending: Arc<Mutex<HashMap<u64, Sender<Reply>>>>,
    alive: Arc<AtomicBool>,
}

impl Drop for Conn {
    fn drop(&mut self) {
        let mut child = lock(&self.child);
        let _ = child.kill();
        let _ = child.wait();
    }
}

/// What converting a mirror to server mode did.
#[derive(Debug, Default, Clone, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Converted {
    /// Unchanged mirror files dropped from the cache (fetched again when opened).
    pub dropped: usize,
    /// Files edited here, kept with the hash of the server version they started from.
    pub kept: usize,
    pub freed_bytes: u64,
}

/// What a refresh of cached files did.
#[derive(Debug, Default, Clone)]
pub(crate) struct Refreshed {
    /// Fetched again (changed on the server, unchanged here).
    pub updated: Vec<PathBuf>,
    /// Deleted on the server and unchanged here: removed from the cache.
    pub deleted: Vec<PathBuf>,
    /// Changed on both sides (relative paths); the server version is in [`AgentLink::incoming`].
    pub conflicts: Vec<PathBuf>,
}

/// One remote project's server: how to reach it and what the cache holds.
pub(crate) struct AgentLink {
    pub(crate) server: SshServer,
    pub(crate) options: SshOptions,
    /// The project directory on the host as configured (may start with `~`).
    pub(crate) remote_root: String,
    /// The local project folder (the cache).
    pub(crate) local_root: PathBuf,
    conn: Mutex<Option<Arc<Conn>>>,
    hello: Mutex<Option<HelloResult>>,
    next_id: AtomicU64,
    events: Sender<AgentEvent>,
    bases: Mutex<BTreeMap<String, String>>,
    stderr: Arc<Mutex<String>>,
    /// Where the server builds are (tests); None: [`server_binary`]'s usual places.
    binaries: Option<PathBuf>,
}

impl std::fmt::Debug for AgentLink {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AgentLink").field("server", &self.server.name).field("remote", &self.remote_root).finish()
    }
}

impl AgentLink {
    /// No I/O beyond reading the local hash file: safe on the UI thread.
    pub(crate) fn new(
        server: SshServer,
        options: SshOptions,
        remote_root: String,
        local_root: PathBuf,
        binaries: Option<PathBuf>,
    ) -> (Arc<Self>, Receiver<AgentEvent>) {
        let (events, rx) = unbounded();
        let bases = load_bases(&local_root);
        let link = Self {
            server,
            options,
            remote_root,
            local_root,
            conn: Mutex::new(None),
            hello: Mutex::new(None),
            next_id: AtomicU64::new(1),
            events,
            bases: Mutex::new(bases),
            stderr: Arc::new(Mutex::new(String::new())),
            binaries,
        };
        (Arc::new(link), rx)
    }

    pub(crate) fn connected(&self) -> bool {
        lock(&self.conn).as_ref().is_some_and(|c| c.alive.load(Ordering::Acquire))
    }

    pub(crate) fn hello(&self) -> Option<HelloResult> {
        lock(&self.hello).clone()
    }

    /// Install the server on the host when needed, start it and open the project.
    pub(crate) fn connect(&self) -> Result<HelloResult, String> {
        let mut slot = lock(&self.conn);
        if let Some(conn) = slot.as_ref()
            && conn.alive.load(Ordering::Acquire)
            && let Some(hello) = self.hello()
        {
            return Ok(hello);
        }
        *slot = None;
        let path = self.install()?;
        let script = format!("exec {path} --stdio");
        let mut args = rcmd::ssh_exec(&self.server, &self.options, &codecraft_remote::quote::sh_c(&script))
            .map_err(|e| e.to_string())?;
        args.insert(0, "-T".into());
        let mut child = Command::new(crate::remote::resolve_program(&self.options.program))
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("cannot start ssh: {e}"))?;
        let (Some(stdin), Some(stdout), Some(stderr)) = (child.stdin.take(), child.stdout.take(), child.stderr.take())
        else {
            let _ = child.kill();
            return Err("ssh has no stdio".into());
        };
        let pending: Arc<Mutex<HashMap<u64, Sender<Reply>>>> = Arc::default();
        let alive = Arc::new(AtomicBool::new(true));
        lock(&self.stderr).clear();
        spawn_stderr(stderr, self.stderr.clone());
        spawn_reader(stdout, pending.clone(), alive.clone(), self.events.clone(), self.stderr.clone());
        let conn = Arc::new(Conn { stdin: Mutex::new(stdin), child: Mutex::new(child), pending, alive });
        let hello = self
            .request(&conn, "hello", json!({ "root": self.remote_root }), CALL_TIMEOUT)
            .map_err(|e| format!("codecraft-server on {}: {e}", self.server.name))?;
        let hello: HelloResult = serde_json::from_value(hello).map_err(|e| e.to_string())?;
        if hello.protocol != agent::PROTOCOL {
            return Err(format!("codecraft-server on {} speaks protocol {}, expected {}", self.server.name, hello.protocol, agent::PROTOCOL));
        }
        self.request(&conn, "watch", Value::Null, CALL_TIMEOUT).map_err(|e| format!("watching the project: {e}"))?;
        *lock(&self.hello) = Some(hello.clone());
        *slot = Some(conn);
        Ok(hello)
    }

    /// The server binary's path on the host (`$HOME/.codecraft-server/<version>-<hash>/…`),
    /// uploading the matching build first when it is not there yet.
    fn install(&self) -> Result<String, String> {
        let builds: Vec<(&str, PathBuf, String)> = ["aarch64", "x86_64"]
            .into_iter()
            .filter_map(|arch| {
                let path = server_binary(self.binaries.as_deref(), arch)?;
                let bytes = std::fs::read(&path).ok()?;
                let tag = format!("{}-{}", env!("CARGO_PKG_VERSION"), agent::hash(&bytes).get(..12).unwrap_or(""));
                Some((arch, path, tag))
            })
            .collect();
        if builds.is_empty() {
            return Err("this CodeCraft build has no codecraft-server for Linux hosts (set CODECRAFT_SERVER_DIR)".into());
        }
        let checks: String = builds
            .iter()
            .map(|(_, _, tag)| format!("test -x \"$HOME\"/{INSTALL_DIR}/{tag}/codecraft-server && echo CODECRAFT-PRESENT={tag}; "))
            .collect();
        let probe = format!("uname -sm; {checks}true");
        let out = self.run(&probe, None)?;
        let mut lines = out.lines();
        let uname = lines.next().unwrap_or_default().trim().to_string();
        let present: BTreeSet<&str> = out.lines().filter_map(|l| l.strip_prefix("CODECRAFT-PRESENT=")).map(str::trim).collect();
        let arch = match uname.split_whitespace().collect::<Vec<_>>().as_slice() {
            ["Linux", "aarch64" | "arm64"] => "aarch64",
            ["Linux", "x86_64" | "amd64"] => "x86_64",
            _ => return Err(format!("codecraft-server runs on Linux aarch64 and x86_64 hosts, not `{uname}`")),
        };
        let (_, local, tag) = builds
            .iter()
            .find(|(a, _, _)| *a == arch)
            .ok_or_else(|| format!("this CodeCraft build has no codecraft-server for Linux {arch}"))?;
        let dir = format!("\"$HOME\"/{INSTALL_DIR}/{tag}");
        let path = format!("{dir}/codecraft-server");
        if !present.contains(tag.as_str()) {
            let install = format!(
                "umask 022; mkdir -p {dir} && cat > {dir}/.upload.$$ && chmod 755 {dir}/.upload.$$ && mv -f {dir}/.upload.$$ {path} && {path} --version"
            );
            self.run(&install, Some(local))?;
        }
        Ok(path)
    }

    fn run(&self, script: &str, stdin: Option<&Path>) -> Result<String, String> {
        let args = rcmd::ssh_exec(&self.server, &self.options, &codecraft_remote::quote::sh_c(script)).map_err(|e| e.to_string())?;
        crate::remote::run_process(&self.options.program, &args, stdin, None, &AtomicBool::new(false))
    }

    fn conn(&self) -> Result<Arc<Conn>, CallError> {
        if let Some(conn) = lock(&self.conn).as_ref().filter(|c| c.alive.load(Ordering::Acquire)) {
            return Ok(conn.clone());
        }
        self.connect().map_err(CallError::Transport)?;
        lock(&self.conn).clone().ok_or_else(|| CallError::Transport("not connected".into()))
    }

    fn request(&self, conn: &Conn, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = bounded(1);
        lock(&conn.pending).insert(id, tx);
        let mut line = serde_json::to_vec(&Request { id, method: method.into(), params })
            .map_err(|e| CallError::Transport(e.to_string()))?;
        line.push(b'\n');
        let sent = {
            let mut stdin = lock(&conn.stdin);
            stdin.write_all(&line).and_then(|()| stdin.flush())
        };
        if let Err(e) = sent {
            lock(&conn.pending).remove(&id);
            conn.alive.store(false, Ordering::Release);
            return Err(CallError::Transport(format!("connection to {} lost: {e}", self.server.name)));
        }
        match rx.recv_timeout(timeout) {
            Ok(reply) => match reply.error {
                Some(error) => Err(CallError::Server(error)),
                None => Ok(reply.result.unwrap_or(Value::Null)),
            },
            Err(crossbeam_channel::RecvTimeoutError::Timeout) => {
                lock(&conn.pending).remove(&id);
                let cancel = serde_json::to_vec(&Request { id: 0, method: "cancel".into(), params: json!({ "id": id }) });
                if let Ok(mut cancel) = cancel {
                    cancel.push(b'\n');
                    let _ = lock(&conn.stdin).write_all(&cancel);
                }
                Err(CallError::Transport(format!("{} did not answer `{method}` within {} s", self.server.name, timeout.as_secs())))
            }
            Err(crossbeam_channel::RecvTimeoutError::Disconnected) => {
                let why = tail(&lock(&self.stderr));
                Err(CallError::Transport(format!("connection to {} lost{}", self.server.name, if why.is_empty() { String::new() } else { format!(": {why}") })))
            }
        }
    }

    pub(crate) fn call(&self, method: &str, params: Value, timeout: Duration) -> Result<Value, CallError> {
        let conn = self.conn()?;
        self.request(&conn, method, params, timeout)
    }

    /// Stop the server (the window closes or the project switches back to the mirror).
    pub(crate) fn shutdown(&self) {
        if let Some(conn) = lock(&self.conn).take() {
            let _ = writeln!(lock(&conn.stdin), "{{\"id\":0,\"method\":\"shutdown\"}}");
            conn.alive.store(false, Ordering::Release);
        }
    }

    // ------------------------------------------------------------ paths and hashes

    /// The wire path for a local path inside the project.
    pub(crate) fn rel(&self, local: &Path) -> Option<String> {
        let rel = local.strip_prefix(&self.local_root).ok()?;
        let parts: Vec<&str> = rel.components().map(|c| match c {
            std::path::Component::Normal(p) => p.to_str(),
            _ => None,
        }).collect::<Option<_>>()?;
        let rel = parts.join("/");
        agent::check_rel(&rel).ok()?;
        Some(rel)
    }

    pub(crate) fn local(&self, rel: &str) -> PathBuf {
        self.local_root.join(rel)
    }

    pub(crate) fn base(&self, rel: &str) -> Option<String> {
        lock(&self.bases).get(rel).cloned()
    }

    /// Record the server version a cached file corresponds to (None: forget it).
    pub(crate) fn set_base(&self, rel: &str, hash: Option<String>) {
        let mut bases = lock(&self.bases);
        match hash {
            Some(h) => bases.insert(rel.to_string(), h),
            None => bases.remove(rel),
        };
        save_bases(&self.local_root, &bases);
    }

    /// Cached files whose server version is known.
    pub(crate) fn cached(&self) -> Vec<String> {
        lock(&self.bases).keys().cloned().collect()
    }

    /// Where the server's copy of a conflicting file is kept for comparing and merging.
    pub(crate) fn incoming(&self) -> PathBuf {
        let leaf = self.local_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        self.local_root.parent().unwrap_or(&self.local_root).join(".conflicts").join(leaf)
    }

    // ------------------------------------------------------------ operations

    /// The project tree, with local paths.
    pub(crate) fn scan(&self) -> Result<codecraft_fs::FileTree, String> {
        let result = self.call("scan", Value::Null, SLOW_TIMEOUT).map_err(|e| e.to_string())?;
        let scan: agent::ScanResult = serde_json::from_value(result).map_err(|e| e.to_string())?;
        tree_from_wire(&self.local_root, &scan)
    }

    /// Find in Files on the server, with local paths.
    pub(crate) fn find(&self, regex: &str, mask: Option<&str>, max_results: usize) -> Result<Vec<codecraft_fs::FileMatch>, String> {
        let result = self
            .call("find", json!({ "regex": regex, "mask": mask, "max_results": max_results }), SLOW_TIMEOUT)
            .map_err(|e| e.to_string())?;
        let matches: Vec<agent::WireMatch> =
            serde_json::from_value(result.get("matches").cloned().unwrap_or_default()).map_err(|e| e.to_string())?;
        Ok(matches
            .into_iter()
            .filter(|m| agent::check_rel(&m.path).is_ok())
            .map(|m| codecraft_fs::FileMatch {
                path: self.local(&m.path),
                line: m.line,
                column: m.column,
                end_column: m.end_column,
                line_text: m.text,
            })
            .collect())
    }

    /// Download a file into the cache (replacing what is there) and remember its version.
    pub(crate) fn fetch(&self, rel: &str) -> Result<PathBuf, String> {
        let (bytes, hash, mode) = self.read(rel)?;
        let local = self.local(rel);
        write_local(&local, &bytes, mode)?;
        self.set_base(rel, Some(hash));
        Ok(local)
    }

    fn read(&self, rel: &str) -> Result<(Vec<u8>, String, u32), String> {
        let result = self.call("read", json!({ "path": rel }), CALL_TIMEOUT).map_err(|e| e.to_string())?;
        let read: ReadResult = serde_json::from_value(result).map_err(|e| e.to_string())?;
        let bytes = agent::decode(&read.data).map_err(|e| e.to_string())?;
        if agent::hash(&bytes) != read.hash {
            return Err(format!("{rel}: corrupted in transfer"));
        }
        Ok((bytes, read.hash, read.mode))
    }

    /// Fetch the server's copy of `rel` next to the cache for comparing (None: deleted there).
    pub(crate) fn fetch_incoming(&self, rel: &str) -> Result<Option<String>, String> {
        let dest = self.incoming().join(rel);
        match self.read(rel) {
            Ok((bytes, hash, mode)) => {
                write_local(&dest, &bytes, mode)?;
                Ok(Some(hash))
            }
            Err(e) if e.contains("No such file") || e.contains("not a file") => {
                let _ = std::fs::remove_file(&dest);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    /// Upload a saved file, checked against the server version it was based on.
    pub(crate) fn upload(&self, local: &Path) -> Result<String, String> {
        let rel = self.rel(local).ok_or_else(|| format!("{} is outside the remote project", local.display()))?;
        let bytes = std::fs::read(local).map_err(|e| format!("{}: {e}", local.display()))?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > agent::MAX_FILE_BYTES {
            return Err(format!("{rel} is larger than 50 MiB"));
        }
        // A file never seen on the server must not exist there yet.
        let expect = self.base(&rel).unwrap_or_default();
        match self.call("write", json!({ "path": rel, "data": agent::encode(&bytes), "expect": expect }), CALL_TIMEOUT) {
            Ok(result) => {
                let hash = result.get("hash").and_then(Value::as_str).unwrap_or_default().to_string();
                self.set_base(&rel, Some(hash.clone()));
                Ok(hash)
            }
            Err(CallError::Server(e)) if e.code == ErrorCode::Conflict => {
                if agent::hash(&bytes) == e.current.clone().unwrap_or_default() {
                    // The server already has exactly this content.
                    self.set_base(&rel, e.current);
                    return Ok(agent::hash(&bytes));
                }
                let _ = self.fetch_incoming(&rel);
                Err(format!("{CONFLICT}: {rel}"))
            }
            Err(e) => Err(e.to_string()),
        }
    }

    pub(crate) fn mkdir(&self, rel: &str) -> Result<(), String> {
        self.call("mkdir", json!({ "path": rel }), CALL_TIMEOUT).map(drop).map_err(|e| e.to_string())
    }

    pub(crate) fn remove(&self, rel: &str, recursive: bool) -> Result<(), String> {
        match self.call("remove", json!({ "path": rel, "recursive": recursive }), CALL_TIMEOUT) {
            Ok(_) => {}
            Err(CallError::Server(e)) if e.code == ErrorCode::NotFound => {}
            Err(e) => return Err(e.to_string()),
        }
        let prefix = format!("{rel}/");
        let gone: Vec<String> = self.cached().into_iter().filter(|r| r == rel || r.starts_with(&prefix)).collect();
        for r in gone {
            self.set_base(&r, None);
        }
        Ok(())
    }

    pub(crate) fn rename(&self, from: &str, to: &str) -> Result<(), String> {
        self.call("rename", json!({ "from": from, "to": to }), CALL_TIMEOUT).map_err(|e| e.to_string())?;
        let prefix = format!("{from}/");
        let moved: Vec<(String, String)> = lock(&self.bases)
            .keys()
            .filter_map(|r| {
                if r == from {
                    Some((r.clone(), to.to_string()))
                } else {
                    r.strip_prefix(&prefix).map(|rest| (r.clone(), format!("{to}/{rest}")))
                }
            })
            .collect();
        for (old, new) in moved {
            let hash = self.base(&old);
            self.set_base(&old, None);
            self.set_base(&new, hash);
        }
        Ok(())
    }

    /// Bring cached files up to date with the server. `only`: just these (from a change event);
    /// None: every cached file. `dirty`: open with unsaved edits (never replaced).
    pub(crate) fn refresh(&self, only: Option<&[String]>, dirty: &BTreeSet<PathBuf>) -> Result<Refreshed, String> {
        let cached = self.cached();
        let paths: Vec<String> = match only {
            Some(only) => {
                let set: BTreeSet<&String> = only.iter().collect();
                cached.into_iter().filter(|r| set.contains(r)).collect()
            }
            None => cached,
        };
        let mut out = Refreshed::default();
        if paths.is_empty() {
            return Ok(out);
        }
        let result = self.call("hashes", json!({ "paths": paths }), SLOW_TIMEOUT).map_err(|e| e.to_string())?;
        let files: Vec<agent::FileHash> =
            serde_json::from_value(result.get("files").cloned().unwrap_or_default()).map_err(|e| e.to_string())?;
        for file in files {
            let Some(base) = self.base(&file.path) else { continue };
            if file.hash.as_deref() == Some(base.as_str()) {
                continue;
            }
            let local = self.local(&file.path);
            let here = std::fs::read(&local).ok().map(|b| agent::hash(&b));
            if here == file.hash {
                // Both sides already agree.
                self.set_base(&file.path, file.hash);
                continue;
            }
            let unchanged_here = here.as_deref() == Some(base.as_str()) && !dirty.contains(&local);
            if !unchanged_here {
                let _ = self.fetch_incoming(&file.path);
                out.conflicts.push(PathBuf::from(&file.path));
                continue;
            }
            match file.hash {
                Some(_) => {
                    self.fetch(&file.path)?;
                    out.updated.push(local);
                }
                None => {
                    let _ = std::fs::remove_file(&local);
                    self.set_base(&file.path, None);
                    out.deleted.push(local);
                }
            }
        }
        Ok(out)
    }

    /// Turn a mirror (working copy, `.snapshots`, `.baselines`) into a server-mode cache: drop
    /// files identical to their baseline unless open, keep edited ones with the baseline's hash,
    /// and delete the snapshot and baseline copies.
    pub(crate) fn convert_mirror(&self, open: &BTreeSet<PathBuf>, pending: &BTreeSet<PathBuf>) -> Result<Converted, String> {
        let (incoming, baseline) = crate::remote::mirror_paths(&self.local_root).map_err(|e| e.to_string())?;
        let mut out = Converted::default();
        if !incoming.exists() && !baseline.exists() {
            return Ok(out);
        }
        let mut dirs = vec![PathBuf::new()];
        let mut seen_dirs = Vec::new();
        while let Some(dir) = dirs.pop() {
            let Ok(entries) = std::fs::read_dir(self.local_root.join(&dir)) else { continue };
            for entry in entries.flatten() {
                let rel = dir.join(entry.file_name());
                if dir.as_os_str().is_empty() && entry.file_name() == ".codecraft" {
                    continue;
                }
                let Ok(ty) = entry.file_type() else { continue };
                if ty.is_dir() {
                    seen_dirs.push(rel.clone());
                    dirs.push(rel);
                    continue;
                }
                if !ty.is_file() {
                    continue;
                }
                let local = self.local_root.join(&rel);
                let Some(wire) = self.rel(&local) else { continue };
                let base_file = baseline.join(&rel);
                let Ok(base_bytes) = std::fs::read(&base_file) else {
                    // Created here and never uploaded: keep it as it is.
                    continue;
                };
                let base_hash = agent::hash(&base_bytes);
                let mine = std::fs::read(&local).map_err(|e| format!("{}: {e}", local.display()))?;
                if mine == base_bytes && !open.contains(&local) && !pending.contains(&local) {
                    out.freed_bytes = out.freed_bytes.saturating_add(u64::try_from(mine.len()).unwrap_or(0));
                    std::fs::remove_file(&local).map_err(|e| format!("{}: {e}", local.display()))?;
                    out.dropped += 1;
                } else {
                    self.set_base(&wire, Some(base_hash));
                    out.kept += 1;
                }
            }
        }
        // Empty folders go too, deepest first (the tree now comes from the server).
        seen_dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
        for dir in seen_dirs {
            let _ = std::fs::remove_dir(self.local_root.join(dir));
        }
        for copy in [&incoming, &baseline] {
            out.freed_bytes = out.freed_bytes.saturating_add(dir_size(copy));
            if copy.exists() {
                std::fs::remove_dir_all(copy).map_err(|e| format!("{}: {e}", copy.display()))?;
            }
        }
        if let Some(leaf) = baseline.file_name() {
            let marker = baseline.with_file_name(format!(".{}.shared", leaf.to_string_lossy()));
            let _ = std::fs::remove_file(marker);
        }
        Ok(out)
    }
}

/// The local `codecraft-server` build for a Linux architecture: `CODECRAFT_SERVER_DIR` (a
/// folder of `codecraft-server-<arch>-linux` files or a cargo target directory), else next to
/// the app (`Contents/Resources/server` in the macOS bundle, `server/` beside the binary).
pub(crate) fn server_binary(dir: Option<&Path>, arch: &str) -> Option<PathBuf> {
    let name = format!("codecraft-server-{arch}-linux");
    let mut candidates = Vec::new();
    if let Some(dir) = dir {
        return [dir.join(&name)].into_iter().find(|p| p.is_file());
    }
    if let Some(dir) = std::env::var_os("CODECRAFT_SERVER_DIR").map(PathBuf::from) {
        candidates.push(dir.join(&name));
        candidates.push(dir.join(format!("{arch}-unknown-linux-musl/release/codecraft-server")));
    }
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        candidates.push(dir.join("../Resources/server").join(&name));
        candidates.push(dir.join("server").join(&name));
        candidates.push(dir.join("../lib/codecraft/server").join(&name));
    }
    candidates.into_iter().find(|p| p.is_file())
}

/// Rebuild a [`codecraft_fs::FileTree`] under `local_root` from the server's pre-order nodes.
pub(crate) fn tree_from_wire(local_root: &Path, scan: &agent::ScanResult) -> Result<codecraft_fs::FileTree, String> {
    let mut nodes: Vec<codecraft_fs::Node> = Vec::with_capacity(scan.nodes.len());
    for (i, wire) in scan.nodes.iter().enumerate() {
        let node = match wire.parent {
            None if i == 0 => codecraft_fs::Node {
                name: local_root.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default(),
                path: local_root.to_path_buf(),
                is_dir: true,
                parent: None,
                children: Vec::new(),
                depth: 0,
            },
            Some(p) if p < i && agent::check_rel(&wire.name).is_ok() && !wire.name.contains('/') => {
                let parent = nodes.get_mut(p).filter(|n| n.is_dir).ok_or("the server's tree is malformed")?;
                parent.children.push(codecraft_fs::NodeId(i));
                let (path, depth) = (parent.path.join(&wire.name), parent.depth.saturating_add(1));
                codecraft_fs::Node {
                    name: wire.name.clone(),
                    path,
                    is_dir: wire.dir,
                    parent: Some(codecraft_fs::NodeId(p)),
                    children: Vec::new(),
                    depth,
                }
            }
            _ => return Err("the server's tree is malformed".into()),
        };
        nodes.push(node);
    }
    if nodes.is_empty() {
        return Err("the server sent an empty tree".into());
    }
    Ok(codecraft_fs::FileTree::from_nodes(nodes, scan.truncated))
}

fn spawn_reader(
    stdout: std::process::ChildStdout,
    pending: Arc<Mutex<HashMap<u64, Sender<Reply>>>>,
    alive: Arc<AtomicBool>,
    events: Sender<AgentEvent>,
    stderr: Arc<Mutex<String>>,
) {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stdout);
        let limit = u64::try_from(agent::MAX_LINE_BYTES).unwrap_or(u64::MAX);
        let why = loop {
            let mut line = Vec::new();
            match reader.by_ref().take(limit.saturating_add(1)).read_until(b'\n', &mut line) {
                Ok(0) => break "the server exited".to_string(),
                Ok(_) if line.len() > agent::MAX_LINE_BYTES => break "the server sent an over-long line".to_string(),
                Ok(_) => {}
                Err(e) => break e.to_string(),
            }
            let Ok(reply) = serde_json::from_slice::<Reply>(&line) else { continue };
            if let Some(id) = reply.id {
                if let Some(tx) = lock(&pending).remove(&id) {
                    let _ = tx.send(reply);
                }
            } else if reply.event.as_deref() == Some("changed")
                && let Ok(changed) = serde_json::from_value::<Changed>(reply.params)
            {
                let _ = events.send(AgentEvent::Changed(changed));
            }
        };
        alive.store(false, Ordering::Release);
        lock(&pending).clear();
        let detail = tail(&lock(&stderr));
        let _ = events.send(AgentEvent::Lost(if detail.is_empty() { why } else { format!("{why}: {detail}") }));
    });
}

fn spawn_stderr(stderr: std::process::ChildStderr, keep: Arc<Mutex<String>>) {
    std::thread::spawn(move || {
        let mut buf = [0u8; 4096];
        let mut stderr = stderr;
        while let Ok(n) = stderr.read(&mut buf) {
            if n == 0 {
                break;
            }
            let mut text = lock(&keep);
            text.push_str(&String::from_utf8_lossy(buf.get(..n).unwrap_or_default()));
            if text.len() > 16 * 1024 {
                let cut = text.len() - 8 * 1024;
                let cut = (cut..text.len()).find(|&i| text.is_char_boundary(i)).unwrap_or(text.len());
                text.drain(..cut);
            }
        }
    });
}

fn tail(text: &str) -> String {
    text.lines().rfind(|l| !l.trim().is_empty()).unwrap_or_default().trim().to_string()
}

fn write_local(dest: &Path, bytes: &[u8], mode: u32) -> Result<(), String> {
    let parent = dest.parent().ok_or("no parent folder")?;
    std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
    let tmp = dest.with_file_name(format!(".{}.codecraft-fetch", dest.file_name().unwrap_or_default().to_string_lossy()));
    let _ = std::fs::remove_file(&tmp);
    let result = (|| {
        let mut file = std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp)?;
        file.write_all(bytes)?;
        file.flush()?;
        #[cfg(unix)]
        if mode != 0 {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(mode & 0o777))?;
        }
        #[cfg(not(unix))]
        let _ = mode;
        std::fs::rename(&tmp, dest)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.map_err(|e| format!("{}: {e}", dest.display()))
}

fn dir_size(dir: &Path) -> u64 {
    let mut total = 0u64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            match e.file_type() {
                Ok(t) if t.is_dir() => stack.push(e.path()),
                Ok(t) if t.is_file() => total = total.saturating_add(e.metadata().map(|m| m.len()).unwrap_or(0)),
                _ => {}
            }
        }
    }
    total
}

#[derive(serde::Serialize, serde::Deserialize, Default)]
struct BasesFile {
    version: u32,
    files: BTreeMap<String, String>,
}

fn load_bases(root: &Path) -> BTreeMap<String, String> {
    let Ok(file) = std::fs::File::open(root.join(BASES_FILE)) else { return BTreeMap::new() };
    let mut text = String::new();
    if file.take(32 * 1024 * 1024).read_to_string(&mut text).is_err() {
        return BTreeMap::new();
    }
    serde_json::from_str::<BasesFile>(&text)
        .map(|f| f.files.into_iter().filter(|(rel, _)| agent::check_rel(rel).is_ok()).collect())
        .unwrap_or_default()
}

fn save_bases(root: &Path, bases: &BTreeMap<String, String>) {
    let file = BasesFile { version: 1, files: bases.clone() };
    let Ok(text) = serde_json::to_string(&file) else { return };
    if let Err(e) = crate::remote::write_atomic(&root.join(BASES_FILE), &text) {
        log::warn!("remote file versions: {e}");
    }
}

// ---------------------------------------------------------------- the engine side

use crate::remote::{ConnectionState, Follow, Step, start_op};
use crate::{CommandError, Session};
use codecraft_workspace::NotificationLevel;

/// Server-mode work for the remote operation queue (see [`Step::Agent`]).
#[derive(Clone, Debug)]
pub(crate) enum AgentStep {
    /// Install, start and say hello; convert a mirror first (open and pending-upload paths are
    /// kept); then bring every cached file up to date (`dirty` buffers are never replaced).
    Connect { convert: Option<(BTreeSet<PathBuf>, BTreeSet<PathBuf>)>, dirty: BTreeSet<PathBuf> },
    Fetch(String),
    /// Fetch when the server has the file; nothing when it does not.
    FetchIfExists(String),
    Upload(PathBuf),
    Mkdir(String),
    Remove { rel: String, recursive: bool },
    Rename { from: String, to: String },
    Refresh { only: Option<Vec<String>>, dirty: BTreeSet<PathBuf> },
}

fn report(refreshed: &Refreshed) -> Value {
    json!({ "updated": refreshed.updated, "deleted": refreshed.deleted, "conflicts": refreshed.conflicts })
}

/// Run one step on the worker thread; the output is what the matching [`Follow`] reads.
pub(crate) fn run_step(link: &AgentLink, step: &AgentStep) -> Result<String, String> {
    match step {
        AgentStep::Connect { convert, dirty } => {
            let hello = link.connect()?;
            let converted = match convert {
                Some((open, pending)) => link.convert_mirror(open, pending)?,
                None => Converted::default(),
            };
            let refreshed = link.refresh(None, dirty)?;
            Ok(json!({ "hello": hello, "converted": converted, "refreshed": report(&refreshed) }).to_string())
        }
        AgentStep::Fetch(rel) => link.fetch(rel).map(|p| p.display().to_string()),
        AgentStep::FetchIfExists(rel) => match link.fetch(rel) {
            Ok(p) => Ok(p.display().to_string()),
            Err(e) if e.contains("No such file") || e.contains("not a file") => Ok(String::new()),
            Err(e) => Err(e),
        },
        AgentStep::Upload(local) => link.upload(local),
        AgentStep::Mkdir(rel) => link.mkdir(rel).map(|()| String::new()),
        AgentStep::Remove { rel, recursive } => link.remove(rel, *recursive).map(|()| String::new()),
        AgentStep::Rename { from, to } => link.rename(from, to).map(|()| String::new()),
        AgentStep::Refresh { only, dirty } => link.refresh(only.as_deref(), dirty).map(|r| report(&r).to_string()),
    }
}

/// When a remote project opens: use its server unless the project keeps the mirror
/// (`"serverMode": false`) or this build has no server binaries. No network work here.
pub(crate) fn attach(s: &mut Session, root: &Path, cfg: &codecraft_remote::DeploymentConfig, name: &str, remote: &str) {
    detach(s);
    if cfg.server_mode == Some(false) || !available(s.remote.server_dir.as_deref()) {
        return;
    }
    let Some(server) = s.remote.server(name) else { return };
    let options = s.remote.ssh_options(name);
    let (link, events) = AgentLink::new(server, options, remote.to_string(), root.to_path_buf(), s.remote.server_dir.clone());
    s.remote.agent = Some(link);
    s.remote.agent_events = Some(events);
}

/// Stop the server and forget it (closing the project, disconnecting, back to the mirror).
pub(crate) fn detach(s: &mut Session) {
    if let Some(link) = s.remote.agent.take() {
        std::thread::spawn(move || link.shutdown());
    }
    s.remote.agent_events = None;
    s.remote.agent_changed.clear();
    s.remote.agent_changed_at = None;
}

/// This build carries a server for at least one Linux architecture.
pub(crate) fn available(dir: Option<&Path>) -> bool {
    ["aarch64", "x86_64"].into_iter().any(|arch| server_binary(dir, arch).is_some())
}

fn dirty_paths(s: &Session) -> BTreeSet<PathBuf> {
    s.ws.docs().filter(|d| d.doc.is_modified()).filter_map(|d| d.path.clone()).collect()
}

/// Connect (and convert an old mirror). Replaces the mirror refresh in server mode.
pub(crate) fn start(s: &mut Session) -> Result<u64, CommandError> {
    let link = s.remote.agent.clone().ok_or_else(|| CommandError::Failed("not in server mode".into()))?;
    let project = s.remote.project.clone().ok_or_else(|| CommandError::Failed("no remote project".into()))?;
    let (incoming, baseline) = crate::remote::mirror_paths(&link.local_root)?;
    let convert = (incoming.exists() || baseline.exists()).then(|| {
        let open: BTreeSet<PathBuf> = s.ws.docs().filter_map(|d| d.path.clone()).collect();
        (open, project.pending_uploads.clone())
    });
    let summary = if convert.is_some() {
        format!("Start codecraft-server on {} (converting the local mirror)", project.server)
    } else {
        format!("Start codecraft-server on {}", project.server)
    };
    let step = Step::Agent { link, step: AgentStep::Connect { convert, dirty: dirty_paths(s) } };
    s.remote.agent_rescanned = Some(std::time::Instant::now());
    start_op(s, &project.server, summary, vec![step], Follow::AgentReady, true)
}

fn json_paths(v: &Value, key: &str) -> Vec<PathBuf> {
    v.get(key).and_then(Value::as_array).map(|a| a.iter().filter_map(Value::as_str).map(PathBuf::from).collect()).unwrap_or_default()
}

/// Apply a refresh report: reload updated buffers, record conflicts.
fn apply(s: &mut Session, refreshed: &Value) {
    let mut changed = json_paths(refreshed, "updated");
    changed.extend(json_paths(refreshed, "deleted"));
    if !changed.is_empty() {
        s.remote_files_changed(&changed);
        crate::remote::start_reload(s, changed);
    }
    let conflicts = json_paths(refreshed, "conflicts");
    if !conflicts.is_empty() {
        let names = conflicts.iter().take(10).map(|p| p.display().to_string()).collect::<Vec<_>>().join(", ");
        for c in conflicts {
            if !s.remote.conflicts.contains(&c) {
                s.remote.conflicts.push(c);
            }
        }
        s.notify(
            NotificationLevel::Warning,
            "Remote changes conflict with your edits",
            format!("Changed on the server and here: {names}. Your version is kept; compare, merge or choose a side in Remote Conflicts."),
        );
    }
}

/// `Follow::AgentReady`.
pub(crate) fn ready(s: &mut Session, result: Result<Vec<String>, String>) {
    let Some(link) = s.remote.agent.clone() else { return };
    match result {
        Ok(outputs) => {
            let report: Value = outputs.last().and_then(|t| serde_json::from_str(t).ok()).unwrap_or_default();
            if let Some(root) = report.pointer("/hello/root").and_then(Value::as_str) {
                s.remote.absolute_root = Some(root.to_string());
            }
            if let Some(p) = &mut s.remote.project {
                p.error = None;
            }
            let dropped = report.pointer("/converted/dropped").and_then(Value::as_u64).unwrap_or(0);
            let freed = report.pointer("/converted/freedBytes").and_then(Value::as_u64).unwrap_or(0);
            if dropped > 0 || freed > 0 {
                s.notify(
                    NotificationLevel::Info,
                    "Remote project now runs on codecraft-server",
                    format!(
                        "The project is served from {} instead of a full local copy: {dropped} unchanged file(s) and the snapshot and baseline copies were removed, freeing {:.1} GB. Files download when you open them.",
                        link.server.name,
                        freed as f64 / 1e9
                    ),
                );
            }
            s.status = format!("Connected to codecraft-server on {}", link.server.name);
            if let Some(refreshed) = report.get("refreshed") {
                apply(s, refreshed);
            }
            s.jobs_rescan();
        }
        Err(error) => {
            let unsupported = error.contains("has no codecraft-server") || error.contains("runs on Linux");
            if unsupported && !link.local_root.join(BASES_FILE).exists() {
                // Never used server mode here: the mirror still works for this host.
                detach(s);
                s.notify(NotificationLevel::Warning, "Using the local mirror", format!("{error}. The project is mirrored instead."));
                if let Err(e) = s.execute("remote.syncFromRemote", &Value::Null) {
                    s.notify(NotificationLevel::Error, "Remote Development", e.to_string());
                }
                return;
            }
            crate::remote::connection_lost(s, &error);
        }
    }
}

/// `Follow::AgentRefresh`.
pub(crate) fn refreshed(s: &mut Session, result: Result<Vec<String>, String>) {
    match result {
        Ok(outputs) => {
            if let Some(report) = outputs.last().and_then(|t| serde_json::from_str::<Value>(t).ok()) {
                apply(s, &report);
            }
        }
        Err(error) => log::warn!("remote refresh: {error}"),
    }
}

/// Wait this long after the last change before refreshing (changes come in bursts).
const SETTLE: Duration = Duration::from_millis(400);
/// Rescan the tree at most this often.
const RESCAN_SPACING: Duration = Duration::from_secs(2);
/// Retry a failed start no more often than this (the SSH reconnect has its own backoff).
const START_RETRY: Duration = Duration::from_secs(15);

/// Server-mode part of the remote pump: events, (re)starting the server, refreshing.
pub(crate) fn pump(s: &mut Session) -> bool {
    let Some(link) = s.remote.agent.clone() else { return false };
    let mut changed = false;
    let mut lost = None;
    if let Some(rx) = &s.remote.agent_events {
        for event in rx.try_iter() {
            match event {
                AgentEvent::Changed(c) => {
                    if c.overflow {
                        s.remote.agent_changed.insert(String::new());
                    }
                    s.remote.agent_changed.extend(c.paths);
                    s.remote.agent_changed_at = Some(std::time::Instant::now());
                }
                AgentEvent::Lost(why) => lost = Some(why),
            }
        }
    }
    if let Some(why) = lost {
        crate::remote::connection_lost(s, &format!("codecraft-server: {why}"));
        changed = true;
    }
    let connected = s.remote.project.as_ref().is_some_and(|p| p.connection == ConnectionState::Connected);
    if !connected || s.remote.agent_busy() {
        return changed;
    }
    if !link.connected() {
        if s.remote.agent_rescanned.is_none_or(|at| at.elapsed() >= START_RETRY) {
            if let Err(e) = start(s) {
                s.notify(NotificationLevel::Error, "codecraft-server", e.to_string());
            }
            changed = true;
        }
        return changed;
    }
    let settled = s.remote.agent_changed_at.is_some_and(|at| at.elapsed() >= SETTLE);
    if settled && !s.remote.agent_changed.is_empty() {
        let paths: Vec<String> = std::mem::take(&mut s.remote.agent_changed).into_iter().collect();
        s.remote.agent_changed_at = None;
        let everything = paths.iter().any(String::is_empty);
        let cached: BTreeSet<String> = link.cached().into_iter().collect();
        let structural = everything || paths.iter().any(|p| !cached.contains(p));
        let only = (!everything).then_some(paths);
        let dirty = dirty_paths(s);
        let server = link.server.name.clone();
        let step = Step::Agent { link, step: AgentStep::Refresh { only, dirty } };
        if let Err(e) = start_op(s, &server, "Refresh from codecraft-server", vec![step], Follow::AgentRefresh, false) {
            log::warn!("remote refresh: {e}");
        }
        if structural {
            if s.remote.agent_rescanned.is_none_or(|at| at.elapsed() >= RESCAN_SPACING) {
                s.remote.agent_rescanned = Some(std::time::Instant::now());
                s.jobs_rescan();
            } else {
                // Too soon: come back for the tree on a later pump.
                s.remote.agent_changed.insert(String::new());
                s.remote.agent_changed_at = Some(std::time::Instant::now());
            }
        }
        changed = true;
    }
    changed
}

/// Opening a project file that is not cached yet: download it, then open it at the position.
pub(crate) fn fetch_for_open(s: &mut Session, local: &Path, line: usize, column: usize, utf16: bool) -> Result<bool, CommandError> {
    let Some(link) = s.remote.agent.clone() else { return Ok(false) };
    if local.exists() || !local.starts_with(&link.local_root) {
        return Ok(false);
    }
    let Some(rel) = link.rel(local) else { return Ok(false) };
    if rel.starts_with(".codecraft/") {
        return Ok(false);
    }
    let server = link.server.name.clone();
    let step = Step::Agent { link, step: AgentStep::Fetch(rel.clone()) };
    start_op(s, &server, format!("Open {rel}"), vec![step], Follow::ExternalSource { local: local.to_path_buf(), line, column, utf16 }, true)?;
    Ok(true)
}

/// Create, rename, move or delete in the project tree: the local change is made; mirror it on
/// the server through the queue.
pub(crate) fn tree_operation(s: &mut Session, link: &Arc<AgentLink>, from: &Path, to: Option<&Path>, directory: bool, create: bool) -> Result<(), CommandError> {
    let fail = |what: &str| CommandError::Failed(format!("{what} is outside the remote project"));
    let from_rel = link.rel(from).ok_or_else(|| fail("the path"))?;
    let step = if create && !directory {
        crate::remote::after_save(s, &[from.to_path_buf()]);
        return Ok(());
    } else if create {
        AgentStep::Mkdir(from_rel)
    } else if let Some(to) = to {
        let to_rel = link.rel(to).ok_or_else(|| fail("the destination"))?;
        if let Some(project) = &mut s.remote.project {
            let moved: Vec<_> = project.pending_uploads.iter().filter_map(|p| p.strip_prefix(from).ok().map(|rest| (p.clone(), to.join(rest)))).collect();
            for (old, new) in moved {
                project.pending_uploads.remove(&old);
                project.pending_uploads.insert(new);
            }
        }
        AgentStep::Rename { from: from_rel, to: to_rel }
    } else {
        if let Some(project) = &mut s.remote.project {
            project.pending_uploads.retain(|p| !p.starts_with(from));
        }
        AgentStep::Remove { rel: from_rel, recursive: directory }
    };
    crate::remote::persist_uploads(s);
    s.remote.queue_tree(link.server.name.clone(), Step::Agent { link: link.clone(), step });
    Ok(())
}

/// Remote Conflicts in server mode: the server's copy is in [`AgentLink::incoming`]; there is no
/// stored common ancestor, so Merge starts from an empty base.
pub(crate) fn resolve_conflict(s: &mut Session, link: &Arc<AgentLink>, rel: &Path, action: &str) -> Result<(), CommandError> {
    let failed = |e: String| CommandError::Failed(e);
    let local = link.local_root.join(rel);
    let wire = link.rel(&local).ok_or_else(|| failed("the conflict is outside the project".into()))?;
    let theirs = link.incoming().join(rel);
    let read = |p: &Path| -> Result<String, CommandError> {
        if !p.exists() { return Ok(String::new()); }
        codecraft_fs::read_text_file(p).map_err(|e| failed(e.to_string()))
    };
    let ours = match s.ws.doc_by_path(&local).and_then(|id| s.ws.doc(id)) {
        Some(d) => d.doc.text(),
        None => read(&local)?,
    };
    let their_hash = std::fs::read(&theirs).ok().map(|b| agent::hash(&b));
    match action {
        "compare" => {
            s.misc.compare = Some(crate::misc::CompareView {
                title: format!("Remote conflict: {}", rel.display()),
                left_title: "Mine".into(),
                right_title: format!("On {}", link.server.name),
                left: ours,
                right: read(&theirs)?,
            });
            return Ok(());
        }
        "merge" => {
            let label = if theirs.is_file() { "Remote" } else { "Remote (deleted)" };
            s.vcs.merge = Some(crate::vcs_merge::MergeView::new(wire, local, String::new(), ours, read(&theirs)?, ("Mine".into(), label.into())));
            return Ok(());
        }
        "keepMine" => {
            // Overwrite exactly the server version that was reviewed; a newer one conflicts again.
            link.set_base(&wire, Some(their_hash.unwrap_or_default()).filter(|h| !h.is_empty()));
            if s.ws.doc_by_path(&local).and_then(|id| s.ws.doc(id)).is_some_and(|d| d.doc.is_modified()) {
                s.save_all()?;
            }
            if local.exists() {
                crate::remote::after_save(s, std::slice::from_ref(&local));
            } else {
                tree_operation(s, link, &local, None, false, false)?;
            }
        }
        "takeRemote" => {
            if let Some(project) = &mut s.remote.project {
                project.pending_uploads.remove(&local);
            }
            if theirs.is_file() {
                let bytes = std::fs::read(&theirs).map_err(|e| failed(e.to_string()))?;
                write_local(&local, &bytes, 0).map_err(failed)?;
            } else if local.is_file() {
                std::fs::remove_file(&local).map_err(|e| failed(e.to_string()))?;
            }
            link.set_base(&wire, their_hash);
            let text = read(&theirs)?;
            if let Some(id) = s.ws.doc_by_path(&local) && let Some(d) = s.ws.doc_mut(id) {
                d.doc.replace_all(&text, &codecraft_text::SelectionSet::caret(0)).map_err(|e| failed(e.to_string()))?;
                d.doc.mark_saved();
            }
            crate::remote::persist_uploads(s);
            let _ = s.execute("file.synchronize", &Value::Null);
        }
        _ => return Err(failed("action must be compare, keepMine, takeRemote or merge".into())),
    }
    s.remote.conflicts.retain(|r| r != rel);
    let _ = std::fs::remove_file(&theirs);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote_cmds::tests::{Fake, fake, pump_until};

    /// The engine's test binary doubles as the fake host's `codecraft-server`.
    #[test]
    fn serve_stdio() {
        if std::env::var_os("CODECRAFT_TEST_SERVE").is_none() {
            return;
        }
        let code = i32::from(codecraft_server::serve(std::io::stdin().lock(), Box::new(std::io::stdout())).is_err());
        std::process::exit(code);
    }

    fn executable(path: &Path, text: &str) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    /// The fake SSH host is "Linux aarch64" and this test binary is its server build.
    fn server_mode(f: &Fake, s: &mut Session) {
        let root = f.dir.path().canonicalize().unwrap();
        let builds = root.join("server-builds");
        std::fs::create_dir_all(&builds).unwrap();
        let exe = std::env::current_exe().unwrap();
        executable(
            &builds.join("codecraft-server-aarch64-linux"),
            &format!(
                "#!/bin/sh\ncase \"$1\" in --version) echo codecraft-server test; exit 0;; esac\nCODECRAFT_TEST_SERVE=1 exec '{}' --exact remote_agent::tests::serve_stdio --nocapture --quiet --test-threads=1\n",
                exe.display()
            ),
        );
        executable(&root.join("bin/uname"), "#!/bin/sh\necho Linux aarch64\n");
        s.remote.server_dir = Some(builds);
    }

    fn run(s: &mut Session, id: &str, p: Value) -> Value {
        s.execute(id, &p).unwrap_or_else(|e| panic!("{id}: {e}"))
    }

    fn settle(s: &mut Session) {
        pump_until(s, |s| !s.remote.operations_pending());
    }

    fn in_tree(s: &Session, path: &Path) -> bool {
        s.ws.project.as_ref().is_some_and(|p| p.tree.find(path).is_some())
    }

    fn doc_text(s: &Session, path: &Path) -> Option<String> {
        s.ws.doc_by_path(path).and_then(|id| s.ws.doc(id)).map(|d| d.doc.text())
    }

    fn open_remote(f: &Fake, s: &mut Session) -> PathBuf {
        let response = run(s, "file.remoteDevelopment", json!({"server": "web", "path": "~/proj"}));
        settle(s);
        let root = PathBuf::from(response["local"].as_str().unwrap());
        s.open_project(&root);
        pump_until(s, |s| s.remote.agent.as_ref().is_some_and(|l| l.connected()) && !s.remote.operations_pending() && !s.jobs_running());
        let _ = f;
        root
    }

    #[test]
    fn server_mode_serves_the_tree_files_saves_changes_and_search_from_the_host() {
        let (f, mut s) = fake();
        server_mode(&f, &mut s);
        let proj = f.remote.join("proj");
        std::fs::create_dir_all(proj.join("src")).unwrap();
        std::fs::write(proj.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
        std::fs::write(proj.join("src/main.rs"), "fn main() {}\n").unwrap();
        std::fs::write(proj.join("notes.txt"), "one needle\n").unwrap();
        let root = open_remote(&f, &mut s);

        // The tree comes from the host; only the manifest was downloaded.
        let main = root.join("src/main.rs");
        pump_until(&mut s, |s| in_tree(s, &main));
        assert!(root.join("Cargo.toml").is_file());
        assert!(!main.exists() && !root.join("notes.txt").exists());
        let mirror = crate::remote::mirror_paths(&root).unwrap();
        assert!(!mirror.0.exists() && !mirror.1.exists(), "no snapshot or baseline copies");
        assert!(!f.argv().contains("rsync "), "{}", f.argv());

        // Opening downloads the file, then opens it.
        assert!(s.open_file(&main).is_err(), "fetching first");
        pump_until(&mut s, |s| doc_text(s, &main).is_some());
        assert_eq!(doc_text(&s, &main).unwrap(), "fn main() {}\n");

        // Saving uploads, checked against the version that was opened.
        run(&mut s, "editor.type", json!({"text": "// edited\n"}));
        s.save_all().unwrap();
        pump_until(&mut s, |_| std::fs::read_to_string(proj.join("src/main.rs")).unwrap().contains("// edited"));
        settle(&mut s);

        // A change made on the host reaches the clean open buffer.
        std::fs::write(proj.join("src/main.rs"), "fn main() { println!(\"host\"); }\n").unwrap();
        pump_until(&mut s, |s| doc_text(s, &main).is_some_and(|t| t.contains("host")));

        // A file created on the host appears in the tree.
        std::fs::write(proj.join("src/lib.rs"), "pub fn f() {}\n").unwrap();
        pump_until(&mut s, |s| in_tree(s, &root.join("src/lib.rs")));

        // Find in Files searches the host, not the cache.
        s.start_find_in_files(codecraft_text::search::SearchQuery::plain("needle"), None).unwrap();
        pump_until(&mut s, |s| s.ws.find.as_ref().is_some_and(|f| !f.searching));
        let found = &s.ws.find.as_ref().unwrap().matches;
        assert_eq!(found.len(), 1, "{found:?}");
        assert_eq!(found[0].path, root.join("notes.txt"));

        // Edited on both sides: the host's version is not overwritten, mine is not replaced.
        let notes = root.join("notes.txt");
        assert!(s.open_file(&notes).is_err());
        pump_until(&mut s, |s| doc_text(s, &notes).is_some());
        settle(&mut s);
        run(&mut s, "editor.type", json!({"text": "mine "}));
        std::fs::write(proj.join("notes.txt"), "theirs\n").unwrap();
        pump_until(&mut s, |s| s.remote.conflicts.contains(&PathBuf::from("notes.txt")));
        assert!(doc_text(&s, &notes).unwrap().starts_with("mine "));
        s.save_all().unwrap();
        settle(&mut s);
        assert_eq!(std::fs::read_to_string(proj.join("notes.txt")).unwrap(), "theirs\n");

        // Keep mine: uploads over exactly the reviewed host version.
        run(&mut s, "remote.project.resolve", json!({"path": "notes.txt", "action": "keepMine"}));
        pump_until(&mut s, |_| std::fs::read_to_string(proj.join("notes.txt")).unwrap().starts_with("mine "));
        assert!(s.remote.conflicts.is_empty());

        // Tree operations happen on the host too.
        std::fs::create_dir_all(root.join("docs")).unwrap();
        crate::remote::tree_operation(&mut s, &root.join("docs"), None, true, true).unwrap();
        settle(&mut s);
        assert!(proj.join("docs").is_dir());
        crate::remote::tree_operation(&mut s, &root.join("docs"), None, true, false).unwrap();
        settle(&mut s);
        assert!(!proj.join("docs").exists());
    }

    /// Against a real host, read-only: `CODECRAFT_E2E_HOST=<ssh host> CODECRAFT_E2E_PATH=<project>
    /// CODECRAFT_SERVER_DIR=<builds> cargo test -p codecraft-engine --lib real_host -- --ignored --nocapture`.
    /// Nothing in the project is written; the cache lives in a temp folder.
    #[test]
    #[ignore = "needs a real SSH host"]
    fn real_host_opens_searches_and_fetches_without_a_mirror() {
        let (Some(host), Some(path), Some(builds)) = (
            std::env::var("CODECRAFT_E2E_HOST").ok(),
            std::env::var("CODECRAFT_E2E_PATH").ok(),
            std::env::var_os("CODECRAFT_SERVER_DIR").map(PathBuf::from),
        ) else {
            eprintln!("set CODECRAFT_E2E_HOST, CODECRAFT_E2E_PATH and CODECRAFT_SERVER_DIR");
            return;
        };
        let home = tempfile::tempdir().unwrap();
        let mut s = Session::new();
        s.lsp_enabled = false;
        s.isolate_home(home.path());
        s.remote.home_override = Some(home.path().to_path_buf());
        s.remote.server_dir = Some(builds);
        s.remote.ssh_config_override = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".ssh/config"));
        let started = std::time::Instant::now();
        let response = run(&mut s, "file.remoteDevelopment", json!({"server": host, "path": path}));
        settle(&mut s);
        let root = PathBuf::from(response["local"].as_str().unwrap());
        s.open_project(&root);
        pump_until(&mut s, |s| s.remote.agent.as_ref().is_some_and(|l| l.connected()) && !s.remote.operations_pending() && !s.jobs_running());
        let tree = &s.ws.project.as_ref().unwrap().tree;
        let files = tree.files().count();
        eprintln!("opened in {:?}: {} nodes, {files} files", started.elapsed(), tree.len());
        assert!(files > 0);
        let cached = |dir: &Path| -> u64 {
            let mut n = 0;
            for e in walk(dir) { n += std::fs::metadata(&e).map(|m| m.len()).unwrap_or(0); }
            n
        };
        eprintln!("local cache: {} bytes", cached(&root));
        let first = tree.files().map(|n| n.path.clone()).find(|p| p.extension().is_some_and(|e| e == "md" || e == "rs" || e == "toml") && !p.exists()).unwrap();
        let t = std::time::Instant::now();
        assert!(s.open_file(&first).is_err());
        pump_until(&mut s, |s| doc_text(s, &first).is_some());
        eprintln!("fetched {} in {:?}", first.display(), t.elapsed());
        let t = std::time::Instant::now();
        s.start_find_in_files(codecraft_text::search::SearchQuery::plain("fn main"), None).unwrap();
        pump_until(&mut s, |s| s.ws.find.as_ref().is_some_and(|f| !f.searching));
        eprintln!("find: {} matches in {:?}", s.ws.find.as_ref().unwrap().matches.len(), t.elapsed());
        assert!(s.remote.conflicts.is_empty());
    }

    fn walk(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).into_iter().flatten().flatten() {
                let p = e.path();
                if p.is_dir() { stack.push(p) } else { out.push(p) }
            }
        }
        out
    }

    #[test]
    fn an_old_mirror_is_converted_once_and_its_copies_are_deleted() {
        let (f, mut s) = fake();
        let proj = f.remote.join("proj");
        std::fs::create_dir_all(proj.join("sub")).unwrap();
        std::fs::write(proj.join("a.txt"), "one").unwrap();
        std::fs::write(proj.join("sub/b.txt"), "two").unwrap();
        // First the old way: a full mirror.
        let response = run(&mut s, "file.remoteDevelopment", json!({"server": "web", "path": "~/proj"}));
        settle(&mut s);
        let root = PathBuf::from(response["local"].as_str().unwrap());
        assert_eq!(std::fs::read_to_string(root.join("a.txt")).unwrap(), "one");
        let (incoming, baseline) = crate::remote::mirror_paths(&root).unwrap();
        assert!(incoming.exists() && baseline.exists());
        // An edit that was never uploaded.
        std::fs::write(root.join("sub/b.txt"), "mine").unwrap();

        // Then this build, with a server for the host.
        server_mode(&f, &mut s);
        s.open_project(&root);
        pump_until(&mut s, |s| s.remote.agent.as_ref().is_some_and(|l| l.connected()) && !s.remote.operations_pending() && !s.jobs_running());
        assert!(!incoming.exists() && !baseline.exists(), "snapshot and baseline copies are gone");
        assert!(!root.join("a.txt").exists(), "unchanged files leave the cache");
        assert_eq!(std::fs::read_to_string(root.join("sub/b.txt")).unwrap(), "mine", "edits stay");
        assert!(in_tree(&s, &root.join("a.txt")), "but the tree still shows everything");
        let link = s.remote.agent.clone().unwrap();
        assert_eq!(link.base("sub/b.txt"), Some(agent::hash(b"two")));
        // Uploading the kept edit is checked against the version it started from.
        crate::remote::after_save(&mut s, &[root.join("sub/b.txt")]);
        pump_until(&mut s, |_| std::fs::read_to_string(proj.join("sub/b.txt")).unwrap() == "mine");
    }

    #[test]
    fn wire_trees_map_to_local_paths_and_malformed_ones_are_refused() {
        let scan = agent::ScanResult {
            nodes: vec![
                agent::WireNode { name: String::new(), dir: true, parent: None },
                agent::WireNode { name: "src".into(), dir: true, parent: Some(0) },
                agent::WireNode { name: "main.rs".into(), dir: false, parent: Some(1) },
                agent::WireNode { name: "Cargo.toml".into(), dir: false, parent: Some(0) },
            ],
            truncated: false,
        };
        let tree = tree_from_wire(Path::new("/cache/p"), &scan).unwrap();
        let files: Vec<_> = tree.files().map(|n| n.path.clone()).collect();
        assert_eq!(files, [PathBuf::from("/cache/p/src/main.rs"), PathBuf::from("/cache/p/Cargo.toml")]);
        assert_eq!(tree.node(tree.find(Path::new("/cache/p/src/main.rs")).unwrap()).unwrap().depth, 2);
        for bad in [
            vec![agent::WireNode { name: "x".into(), dir: false, parent: Some(0) }],
            vec![
                agent::WireNode { name: String::new(), dir: true, parent: None },
                agent::WireNode { name: "..".into(), dir: false, parent: Some(0) },
            ],
            vec![
                agent::WireNode { name: String::new(), dir: true, parent: None },
                agent::WireNode { name: "f".into(), dir: false, parent: Some(0) },
                agent::WireNode { name: "g".into(), dir: false, parent: Some(1) },
            ],
            vec![
                agent::WireNode { name: String::new(), dir: true, parent: None },
                agent::WireNode { name: "a/b".into(), dir: false, parent: Some(0) },
            ],
        ] {
            assert!(tree_from_wire(Path::new("/c"), &agent::ScanResult { nodes: bad, truncated: false }).is_err());
        }
    }
}
