//! `codecraft-server`: the half of CodeCraft that runs on an SSH host, like the VS Code and
//! Zed remote servers. The IDE starts it over ssh and talks to it on stdio
//! ([`codecraft_remote::agent`]); it owns the project's files on the host, so the IDE needs no
//! local mirror: the tree, search and change notifications come from here and files are read
//! when they are opened.
//!
//! Requests are handled in order on the reading thread, except the slow ones (scan, find,
//! hashes), which get a thread each; replies carry the request id.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]

use std::collections::{BTreeSet, HashMap};
use std::io::{BufRead, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use codecraft_remote::agent::{
    self, Cancel, Changed, ErrorCode, FileHash, Find, Hashes, Hello, HelloResult, PathParam, ReadResult, Remove,
    Rename, Reply, Request, ScanResult, WireError, WireMatch, WireNode, Write as WriteParams,
};
use serde_json::{Value, json};

type Out = Arc<Mutex<Box<dyn Write + Send>>>;
type Answer = Result<Value, WireError>;

/// How often the watcher's batches are forwarded.
const WATCH_TICK: Duration = Duration::from_millis(250);

pub struct Server {
    root: OnceLock<PathBuf>,
    out: Out,
    cancels: Mutex<HashMap<u64, Arc<AtomicBool>>>,
    watching: AtomicBool,
}

/// Serve requests from `input` until it ends (the ssh connection closed) or `shutdown`.
pub fn serve(input: impl BufRead, output: Box<dyn Write + Send>) -> std::io::Result<()> {
    let server = Arc::new(Server {
        root: OnceLock::new(),
        out: Arc::new(Mutex::new(output)),
        cancels: Mutex::new(HashMap::new()),
        watching: AtomicBool::new(false),
    });
    let mut input = input;
    loop {
        let Some(line) = read_line(&mut input)? else { return Ok(()) };
        let line = match line {
            Ok(line) => line,
            Err(error) => {
                server.send(&Reply { error: Some(error), ..Default::default() });
                continue;
            }
        };
        if line.trim_ascii().is_empty() {
            continue;
        }
        let request: Request = match serde_json::from_slice(&line) {
            Ok(r) => r,
            Err(e) => {
                server.send(&Reply { error: Some(invalid(format!("bad request: {e}"))), ..Default::default() });
                continue;
            }
        };
        if request.method == "shutdown" {
            server.reply(request.id, Ok(Value::Null));
            return Ok(());
        }
        Server::dispatch(&server, request);
    }
}

/// One line, at most [`agent::MAX_LINE_BYTES`]; `None` at end of input. An over-long line is
/// skipped and reported as an error.
fn read_line(input: &mut impl BufRead) -> std::io::Result<Option<Result<Vec<u8>, WireError>>> {
    let mut line = Vec::new();
    let limit = u64::try_from(agent::MAX_LINE_BYTES).unwrap_or(u64::MAX);
    let n = input.by_ref().take(limit.saturating_add(1)).read_until(b'\n', &mut line)?;
    if n == 0 {
        return Ok(None);
    }
    if line.len() > agent::MAX_LINE_BYTES {
        // Skip the rest of the line.
        let mut rest = Vec::new();
        while !line.ends_with(b"\n") {
            rest.clear();
            if input.by_ref().take(1024 * 1024).read_until(b'\n', &mut rest)? == 0 {
                break;
            }
            line.clear();
            line.extend_from_slice(&rest);
        }
        return Ok(Some(Err(WireError::new(ErrorCode::TooLarge, "request line is too long"))));
    }
    Ok(Some(Ok(line)))
}

fn invalid(message: impl Into<String>) -> WireError {
    WireError::new(ErrorCode::Invalid, message)
}

fn io_error(path: &Path, e: &std::io::Error) -> WireError {
    let code = if e.kind() == std::io::ErrorKind::NotFound { ErrorCode::NotFound } else { ErrorCode::Io };
    WireError::new(code, format!("{}: {e}", path.display()))
}

fn params<T: serde::de::DeserializeOwned>(value: Value) -> Result<T, WireError> {
    serde_json::from_value(value).map_err(|e| invalid(format!("bad parameters: {e}")))
}

fn to_value<T: serde::Serialize>(value: &T) -> Answer {
    serde_json::to_value(value).map_err(|e| WireError::new(ErrorCode::Io, e.to_string()))
}

impl Server {
    fn send(&self, reply: &Reply) {
        let Ok(mut text) = serde_json::to_vec(reply) else { return };
        text.push(b'\n');
        let mut out = self.out.lock().unwrap_or_else(PoisonError::into_inner);
        // A closed stdout means the client is gone; the read loop ends with it.
        let _ = out.write_all(&text).and_then(|()| out.flush());
    }

    fn reply(&self, id: u64, answer: Answer) {
        let reply = match answer {
            Ok(result) => Reply { id: Some(id), result: Some(result), ..Default::default() },
            Err(error) => Reply { id: Some(id), error: Some(error), ..Default::default() },
        };
        self.send(&reply);
    }

    fn dispatch(server: &Arc<Self>, request: Request) {
        let Request { id, method, params: p } = request;
        match method.as_str() {
            // Slow: their own threads, so reads and saves are not stuck behind them.
            "scan" | "find" | "hashes" => {
                let cancel = Arc::new(AtomicBool::new(false));
                server.cancels.lock().unwrap_or_else(PoisonError::into_inner).insert(id, cancel.clone());
                let s = server.clone();
                std::thread::spawn(move || {
                    let answer = match method.as_str() {
                        "scan" => s.scan(),
                        "find" => params(p).and_then(|f| s.find(&f, &cancel)),
                        _ => params(p).and_then(|h| s.hashes(&h, &cancel)),
                    };
                    s.cancels.lock().unwrap_or_else(PoisonError::into_inner).remove(&id);
                    s.reply(id, answer);
                });
            }
            "watch" => {
                let answer = Self::watch(server);
                server.reply(id, answer);
            }
            _ => {
                let answer = match method.as_str() {
                    "hello" => params(p).and_then(|h| server.hello(&h)),
                    "read" => params(p).and_then(|r| server.read(&r)),
                    "write" => params(p).and_then(|w| server.write(&w)),
                    "mkdir" => params(p).and_then(|r| server.mkdir(&r)),
                    "remove" => params(p).and_then(|r| server.remove(&r)),
                    "rename" => params(p).and_then(|r| server.rename(&r)),
                    "cancel" => params::<Cancel>(p).map(|c| server.cancel(c.id)),
                    other => Err(invalid(format!("unknown method `{other}`"))),
                };
                server.reply(id, answer);
            }
        }
    }

    fn root(&self) -> Result<&Path, WireError> {
        self.root.get().map(PathBuf::as_path).ok_or_else(|| invalid("say hello with the project root first"))
    }

    /// The absolute path for a wire path (checked: normal components only).
    fn path(&self, rel: &str) -> Result<PathBuf, WireError> {
        Ok(self.root()?.join(agent::check_rel(rel)?))
    }

    fn rel(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(self.root.get()?).ok()?;
        let parts: Vec<_> = rel.components().map(|c| c.as_os_str().to_str()).collect::<Option<_>>()?;
        Some(parts.join("/"))
    }

    fn hello(&self, h: &Hello) -> Answer {
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_else(|| PathBuf::from("/"));
        let asked = h.root.trim();
        let root = match asked.strip_prefix("~") {
            Some(rest) if rest.is_empty() || rest.starts_with('/') => home.join(rest.trim_start_matches('/')),
            _ => home.join(asked),
        };
        let root = std::fs::canonicalize(&root).map_err(|e| io_error(&root, &e))?;
        if !root.is_dir() {
            return Err(invalid(format!("{} is not a directory", root.display())));
        }
        if let Some(existing) = self.root.get() {
            if *existing != root {
                return Err(invalid("this server already serves another project"));
            }
        } else {
            let _ = self.root.set(root.clone());
        }
        to_value(&HelloResult {
            protocol: agent::PROTOCOL,
            version: env!("CARGO_PKG_VERSION").into(),
            root: root.to_string_lossy().into_owned(),
            os: std::env::consts::OS.into(),
            arch: std::env::consts::ARCH.into(),
        })
    }

    fn scan(&self) -> Answer {
        let root = self.root()?;
        let tree = codecraft_fs::scan(root, &codecraft_fs::ScanOptions::default())
            .map_err(|e| WireError::new(ErrorCode::Io, e.to_string()))?;
        let mut nodes = Vec::with_capacity(tree.len());
        for (id, node) in tree.iter() {
            let parent = node.parent.map(|p| p.0);
            if parent.is_some_and(|p| p >= id.0) {
                return Err(WireError::new(ErrorCode::Io, "scan is not in pre-order"));
            }
            let name = if parent.is_none() { String::new() } else { node.name.clone() };
            nodes.push(WireNode { name, dir: node.is_dir, parent });
        }
        to_value(&ScanResult { nodes, truncated: tree.truncated() })
    }

    fn read(&self, r: &PathParam) -> Answer {
        let path = self.path(&r.path)?;
        let meta = std::fs::metadata(&path).map_err(|e| io_error(&path, &e))?;
        if !meta.is_file() {
            return Err(invalid(format!("{} is not a file", r.path)));
        }
        if meta.len() > agent::MAX_FILE_BYTES {
            return Err(WireError::new(ErrorCode::TooLarge, format!("{} is larger than 50 MiB", r.path)));
        }
        let bytes = read_capped(&path)?;
        to_value(&ReadResult { hash: agent::hash(&bytes), data: agent::encode(&bytes), mode: mode(&meta) })
    }

    fn write(&self, w: &WriteParams) -> Answer {
        let path = self.path(&w.path)?;
        let bytes = agent::decode(&w.data)?;
        if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > agent::MAX_FILE_BYTES {
            return Err(WireError::new(ErrorCode::TooLarge, "file is larger than 50 MiB"));
        }
        if let Some(expect) = &w.expect {
            let current = current_hash(&path)?;
            let ok = if expect.is_empty() { current.is_none() } else { current.as_deref() == Some(expect.as_str()) };
            if !ok {
                let mut error = WireError::new(ErrorCode::Conflict, format!("{} changed on the server", w.path));
                error.current = current;
                return Err(error);
            }
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(parent, &e))?;
        }
        codecraft_fs::write_file_atomic(&path, &bytes).map_err(|e| WireError::new(ErrorCode::Io, e.to_string()))?;
        to_value(&agent::HashResult { hash: agent::hash(&bytes) })
    }

    fn hashes(&self, h: &Hashes, cancel: &AtomicBool) -> Answer {
        let mut files = Vec::with_capacity(h.paths.len());
        for rel in h.paths.iter().take(100_000) {
            if cancel.load(Ordering::Relaxed) {
                return Err(WireError::new(ErrorCode::Cancelled, "cancelled"));
            }
            let hash = self.path(rel).ok().and_then(|p| current_hash(&p).ok().flatten());
            files.push(FileHash { path: rel.clone(), hash });
        }
        to_value(&json!({ "files": files }))
    }

    fn mkdir(&self, r: &PathParam) -> Answer {
        let path = self.path(&r.path)?;
        std::fs::create_dir_all(&path).map_err(|e| io_error(&path, &e))?;
        Ok(Value::Null)
    }

    fn remove(&self, r: &Remove) -> Answer {
        let path = self.path(&r.path)?;
        let meta = std::fs::symlink_metadata(&path).map_err(|e| io_error(&path, &e))?;
        let result = if meta.is_dir() {
            if r.recursive { std::fs::remove_dir_all(&path) } else { std::fs::remove_dir(&path) }
        } else {
            std::fs::remove_file(&path)
        };
        result.map_err(|e| io_error(&path, &e))?;
        Ok(Value::Null)
    }

    fn rename(&self, r: &Rename) -> Answer {
        let from = self.path(&r.from)?;
        let to = self.path(&r.to)?;
        if std::fs::symlink_metadata(&to).is_ok() {
            return Err(invalid(format!("{} already exists", r.to)));
        }
        if let Some(parent) = to.parent() {
            std::fs::create_dir_all(parent).map_err(|e| io_error(parent, &e))?;
        }
        std::fs::rename(&from, &to).map_err(|e| io_error(&from, &e))?;
        Ok(Value::Null)
    }

    fn find(&self, f: &Find, cancel: &AtomicBool) -> Answer {
        let root = self.root()?;
        let regex = regex::Regex::new(&f.regex).map_err(|e| invalid(e.to_string()))?;
        let opts = codecraft_fs::FindOptions {
            file_mask: f.mask.clone().filter(|m| !m.trim().is_empty()),
            max_results: f.max_results.clamp(1, 100_000),
            ..Default::default()
        };
        let found = codecraft_fs::find_in_files(root, &regex, &opts, cancel)
            .map_err(|e| WireError::new(ErrorCode::Io, e.to_string()))?;
        let matches: Vec<WireMatch> = found
            .into_iter()
            .filter_map(|m| {
                Some(WireMatch {
                    path: self.rel(&m.path)?,
                    line: m.line,
                    column: m.column,
                    end_column: m.end_column,
                    text: m.line_text,
                })
            })
            .collect();
        to_value(&json!({ "matches": matches, "cancelled": cancel.load(Ordering::Relaxed) }))
    }

    fn cancel(&self, id: u64) -> Value {
        if let Some(flag) = self.cancels.lock().unwrap_or_else(PoisonError::into_inner).get(&id) {
            flag.store(true, Ordering::Relaxed);
        }
        Value::Null
    }

    /// Start pushing `changed` events (once per server).
    fn watch(server: &Arc<Self>) -> Answer {
        let root = server.root()?.to_path_buf();
        if server.watching.swap(true, Ordering::SeqCst) {
            return Ok(Value::Null);
        }
        let excludes = codecraft_fs::ScanOptions::default().exclude_dirs;
        let watcher = match codecraft_fs::ProjectWatcher::start(&root, &excludes) {
            Ok(w) => w,
            Err(e) => {
                server.watching.store(false, Ordering::SeqCst);
                return Err(WireError::new(ErrorCode::Io, e.to_string()));
            }
        };
        let s = server.clone();
        std::thread::spawn(move || {
            loop {
                std::thread::sleep(WATCH_TICK);
                let changed = watcher.drain();
                if changed.is_empty() {
                    continue;
                }
                let paths: BTreeSet<String> = changed.iter().filter_map(|p| s.rel(p)).collect();
                let event = if paths.len() > agent::MAX_EVENT_PATHS {
                    Changed { paths: Vec::new(), overflow: true }
                } else {
                    Changed { paths: paths.into_iter().collect(), overflow: false }
                };
                let Ok(params) = serde_json::to_value(&event) else { continue };
                s.send(&Reply { event: Some("changed".into()), params, ..Default::default() });
            }
        });
        Ok(Value::Null)
    }
}

fn read_capped(path: &Path) -> Result<Vec<u8>, WireError> {
    let file = std::fs::File::open(path).map_err(|e| io_error(path, &e))?;
    let mut bytes = Vec::new();
    file.take(agent::MAX_FILE_BYTES.saturating_add(1)).read_to_end(&mut bytes).map_err(|e| io_error(path, &e))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > agent::MAX_FILE_BYTES {
        return Err(WireError::new(ErrorCode::TooLarge, format!("{} grew beyond 50 MiB", path.display())));
    }
    Ok(bytes)
}

/// The hash of a regular file, None when there is none.
fn current_hash(path: &Path) -> Result<Option<String>, WireError> {
    match std::fs::metadata(path) {
        Ok(m) if m.is_file() => Ok(Some(agent::hash(&read_capped(path)?))),
        Ok(_) => Err(invalid(format!("{} is a directory", path.display()))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(io_error(path, &e)),
    }
}

#[cfg(unix)]
fn mode(meta: &std::fs::Metadata) -> u32 {
    use std::os::unix::fs::PermissionsExt;
    meta.permissions().mode() & 0o7777
}

#[cfg(not(unix))]
fn mode(_: &std::fs::Metadata) -> u32 {
    0o644
}
