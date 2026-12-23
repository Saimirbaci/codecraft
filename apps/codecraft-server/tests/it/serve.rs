//! Drives the server the way the IDE does: JSON lines in, JSON lines out.
use std::io::{BufRead, BufReader, Write};
use std::sync::mpsc;
use std::time::Duration;

use codecraft_remote::agent::{self, Reply};
use serde_json::{Value, json};

/// A running server on pipes: send requests, wait for replies by id.
struct Client {
    input: std::io::PipeWriter,
    replies: mpsc::Receiver<Reply>,
    pending: Vec<Reply>,
    next: u64,
}

impl Client {
    fn start() -> Self {
        let (reader, input) = std::io::pipe().unwrap();
        let (out_reader, out_writer) = std::io::pipe().unwrap();
        std::thread::spawn(move || codecraft_server::serve(BufReader::new(reader), Box::new(out_writer)));
        let (tx, replies) = mpsc::channel();
        std::thread::spawn(move || {
            for line in BufReader::new(out_reader).lines() {
                let Ok(line) = line else { return };
                if tx.send(serde_json::from_str::<Reply>(&line).unwrap()).is_err() {
                    return;
                }
            }
        });
        Self { input, replies, pending: Vec::new(), next: 0 }
    }

    fn send(&mut self, method: &str, params: Value) -> u64 {
        self.next += 1;
        let line = json!({"id": self.next, "method": method, "params": params}).to_string();
        writeln!(self.input, "{line}").unwrap();
        self.next
    }

    fn wait(&mut self, id: u64) -> Reply {
        if let Some(i) = self.pending.iter().position(|r| r.id == Some(id)) {
            return self.pending.remove(i);
        }
        loop {
            let r = self.replies.recv_timeout(Duration::from_secs(20)).expect("reply");
            if r.id == Some(id) {
                return r;
            }
            self.pending.push(r);
        }
    }

    fn call(&mut self, method: &str, params: Value) -> Result<Value, agent::WireError> {
        let id = self.send(method, params);
        let r = self.wait(id);
        match r.error {
            Some(e) => Err(e),
            None => Ok(r.result.unwrap_or(Value::Null)),
        }
    }

    fn event(&mut self, timeout: Duration) -> Option<Reply> {
        if let Some(i) = self.pending.iter().position(|r| r.event.is_some()) {
            return Some(self.pending.remove(i));
        }
        let deadline = std::time::Instant::now() + timeout;
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match self.replies.recv_timeout(left) {
                Ok(r) if r.event.is_some() => return Some(r),
                Ok(r) => self.pending.push(r),
                Err(_) => return None,
            }
        }
        None
    }
}

fn project() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(dir.path().join("src")).unwrap();
    std::fs::create_dir_all(dir.path().join("target/debug")).unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    std::fs::write(dir.path().join("src/main.rs"), "fn main() {\n    println!(\"needle\");\n}\n").unwrap();
    std::fs::write(dir.path().join("target/debug/junk"), "needle").unwrap();
    std::fs::write(dir.path().join(".gitignore"), "data/\n").unwrap();
    std::fs::create_dir_all(dir.path().join("data")).unwrap();
    std::fs::write(dir.path().join("data/huge.csv"), "needle").unwrap();
    dir
}

#[test]
fn hello_resolves_the_root_and_everything_else_needs_it() {
    let dir = project();
    let mut c = Client::start();
    let err = c.call("scan", json!({})).unwrap_err();
    assert_eq!(err.code, agent::ErrorCode::Invalid);
    let hello: agent::HelloResult =
        serde_json::from_value(c.call("hello", json!({"root": dir.path()})).unwrap()).unwrap();
    assert_eq!(hello.protocol, agent::PROTOCOL);
    assert_eq!(hello.root, std::fs::canonicalize(dir.path()).unwrap().to_string_lossy());
    assert!(c.call("hello", json!({"root": "/"})).is_err(), "one project per server");
    assert_eq!(c.call("nope", json!({})).unwrap_err().code, agent::ErrorCode::Invalid);
}

#[test]
fn scan_is_preorder_and_leaves_out_ignored_and_build_folders() {
    let dir = project();
    let mut c = Client::start();
    c.call("hello", json!({"root": dir.path()})).unwrap();
    let scan: agent::ScanResult = serde_json::from_value(c.call("scan", json!({})).unwrap()).unwrap();
    let mut paths = vec![String::new()];
    for (i, n) in scan.nodes.iter().enumerate().skip(1) {
        let parent = n.parent.unwrap();
        assert!(parent < i);
        let base = &paths[parent];
        paths.push(if base.is_empty() { n.name.clone() } else { format!("{base}/{}", n.name) });
    }
    assert!(paths.contains(&"src/main.rs".to_string()), "{paths:?}");
    assert!(paths.contains(&"Cargo.toml".to_string()));
    assert!(!paths.iter().any(|p| p.starts_with("target") || p.starts_with("data")), "{paths:?}");
}

#[test]
fn reads_and_checked_writes_detect_changes_made_on_the_server() {
    let dir = project();
    let mut c = Client::start();
    c.call("hello", json!({"root": dir.path()})).unwrap();
    let read: agent::ReadResult = serde_json::from_value(c.call("read", json!({"path": "src/main.rs"})).unwrap()).unwrap();
    let text = agent::decode(&read.data).unwrap();
    assert!(String::from_utf8_lossy(&text).contains("needle"));
    assert_eq!(read.hash, agent::hash(&text));

    // Saving over the version we read works and returns the new hash.
    let new = b"fn main() {}\n";
    let written = c.call("write", json!({"path": "src/main.rs", "data": agent::encode(new), "expect": read.hash})).unwrap();
    assert_eq!(written["hash"], agent::hash(new));
    assert_eq!(std::fs::read(dir.path().join("src/main.rs")).unwrap(), new);

    // Someone changes it on the server: a save based on the old version is refused.
    std::fs::write(dir.path().join("src/main.rs"), "edited on the server").unwrap();
    let err = c.call("write", json!({"path": "src/main.rs", "data": agent::encode(b"mine"), "expect": agent::hash(new)})).unwrap_err();
    assert_eq!(err.code, agent::ErrorCode::Conflict);
    assert_eq!(err.current.as_deref(), Some(agent::hash(b"edited on the server").as_str()));
    assert_eq!(std::fs::read_to_string(dir.path().join("src/main.rs")).unwrap(), "edited on the server");

    // Creating a file that must not exist yet.
    c.call("write", json!({"path": "src/new/mod.rs", "data": agent::encode(b"x"), "expect": ""})).unwrap();
    assert_eq!(c.call("write", json!({"path": "src/new/mod.rs", "data": "", "expect": ""})).unwrap_err().code, agent::ErrorCode::Conflict);

    // Paths cannot leave the project.
    for bad in ["../escape", "/etc/passwd", "src/../../x"] {
        assert_eq!(c.call("read", json!({"path": bad})).unwrap_err().code, agent::ErrorCode::Invalid, "{bad}");
        assert!(c.call("write", json!({"path": bad, "data": ""})).is_err(), "{bad}");
    }
    assert_eq!(c.call("read", json!({"path": "missing.rs"})).unwrap_err().code, agent::ErrorCode::NotFound);
}

#[test]
fn hashes_tree_operations_and_find() {
    let dir = project();
    let mut c = Client::start();
    c.call("hello", json!({"root": dir.path()})).unwrap();
    let hashes = c.call("hashes", json!({"paths": ["Cargo.toml", "missing", "src"]})).unwrap();
    assert_eq!(hashes["files"][0]["hash"], agent::hash(b"[package]\nname = \"p\"\n"));
    assert!(hashes["files"][1]["hash"].is_null() && hashes["files"][2]["hash"].is_null());

    c.call("mkdir", json!({"path": "a/b"})).unwrap();
    assert!(dir.path().join("a/b").is_dir());
    c.call("rename", json!({"from": "a", "to": "moved/a"})).unwrap();
    assert!(dir.path().join("moved/a/b").is_dir());
    assert!(c.call("rename", json!({"from": "Cargo.toml", "to": "src/main.rs"})).is_err(), "no overwrite");
    assert!(c.call("remove", json!({"path": "moved"})).is_err(), "not empty without recursive");
    c.call("remove", json!({"path": "moved", "recursive": true})).unwrap();
    assert!(!dir.path().join("moved").exists());

    let found = c.call("find", json!({"regex": "needle"})).unwrap();
    let matches = found["matches"].as_array().unwrap();
    assert_eq!(matches.len(), 1, "{found}");
    assert_eq!(matches[0]["path"], "src/main.rs");
    assert_eq!(matches[0]["line"], 1);
    assert!(c.call("find", json!({"regex": "("})).is_err());
}

#[test]
fn changes_on_the_server_are_pushed() {
    let dir = project();
    let mut c = Client::start();
    c.call("hello", json!({"root": dir.path()})).unwrap();
    c.call("watch", json!({})).unwrap();
    std::thread::sleep(Duration::from_millis(300));
    std::fs::write(dir.path().join("src/lib.rs"), "pub fn f() {}").unwrap();
    let mut seen = Vec::new();
    let deadline = std::time::Instant::now() + Duration::from_secs(15);
    while std::time::Instant::now() < deadline && !seen.iter().any(|p: &String| p == "src/lib.rs") {
        let Some(event) = c.event(Duration::from_secs(5)) else { continue };
        assert_eq!(event.event.as_deref(), Some("changed"));
        let changed: agent::Changed = serde_json::from_value(event.params).unwrap();
        seen.extend(changed.paths);
    }
    assert!(seen.iter().any(|p| p == "src/lib.rs"), "{seen:?}");
}

#[test]
fn shutdown_ends_the_session_and_bad_lines_are_answered() {
    let (reader, mut input) = std::io::pipe().unwrap();
    let (out_reader, out_writer) = std::io::pipe().unwrap();
    let server = std::thread::spawn(move || codecraft_server::serve(BufReader::new(reader), Box::new(out_writer)));
    writeln!(input, "not json").unwrap();
    writeln!(input, "{{\"id\":7,\"method\":\"shutdown\"}}").unwrap();
    server.join().unwrap().unwrap();
    let lines: Vec<Reply> =
        BufReader::new(out_reader).lines().map(|l| serde_json::from_str(&l.unwrap()).unwrap()).collect();
    assert!(lines[0].error.is_some() && lines[0].id.is_none());
    assert_eq!(lines[1].id, Some(7));
}
