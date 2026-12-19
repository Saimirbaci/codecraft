//! Sandboxes end to end: commands in the light (OS) sandbox, an agent job whose CLI runs in it,
//! and container sandboxes against a fake engine (a real engine with `CODECRAFT_LIVE_DOCKER=1`).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codecraft_engine::containers::sandbox::Light;
use codecraft_engine::Session;
use codecraft_engine::agents::{Activity, JobId, JobStatus};
use codecraft_engine::docker::api::ApiMode;
use serde_json::{Value, json};

/// World-writable on macOS, outside every sandbox policy (test folders are under the temp dirs,
/// which sandboxes may write).
const SHARED: &str = "/Users/Shared";

fn session(dir: &Path) -> (Session, PathBuf) {
    let root = std::fs::canonicalize(dir).unwrap().join("proj");
    std::fs::create_dir_all(&root).unwrap();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.join("home"));
    s.execute("file.open", &json!({ "path": root })).unwrap();
    (s, root)
}

fn wait(s: &mut Session, what: &str, cond: impl Fn(&Session) -> bool) {
    let deadline = Instant::now() + crate::patience(Duration::from_secs(60));
    while !cond(s) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn run_to_end(s: &mut Session, params: Value) -> Value {
    let run = s.execute("sandbox.exec", &params).unwrap()["run"].clone();
    wait(s, "the run", |s| s.sandbox.run(run.as_u64().unwrap()).is_some_and(|r| r.done));
    s.execute("sandbox.output", &json!({ "run": run })).unwrap()
}

/// A probe file outside every policy; `None` where there is no such place to try.
fn outside_probe(tag: &str) -> Option<PathBuf> {
    let shared = Path::new(SHARED);
    (cfg!(target_os = "macos") && shared.is_dir()).then(|| shared.join(format!("codecraft-sandbox-probe-{tag}-{}", std::process::id())))
}

#[test]
fn commands_in_the_light_sandbox_write_only_the_project() {
    if Light::detect().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut s, root) = session(dir.path());
    let out = run_to_end(&mut s, json!({ "command": "echo built > out.txt && cat out.txt && pwd" }));
    assert_eq!(out["exitCode"], 0, "{out}");
    assert!(out["stdout"].as_str().unwrap().contains("built"));
    assert!(out["stdout"].as_str().unwrap().contains(root.to_str().unwrap()), "runs in the project: {out}");
    assert_eq!(std::fs::read_to_string(root.join("out.txt")).unwrap(), "built\n");

    if let Some(probe) = outside_probe("cmd") {
        let out = run_to_end(&mut s, json!({ "command": format!("echo x > '{}'", probe.display()) }));
        let escaped = probe.exists();
        let _ = std::fs::remove_file(&probe);
        assert!(!escaped, "the sandbox let a write outside the project through");
        assert_ne!(out["exitCode"], 0);
    }

    let slow = run_to_end(&mut s, json!({ "command": "sleep 20", "timeoutSeconds": 1 }));
    assert!(slow["stderr"].as_str().unwrap().contains("killed after 1 s"), "{slow}");
    assert!(slow["seconds"].as_f64().unwrap() < 10.0);

    assert!(s.execute("sandbox.exec", &json!({ "command": "  " })).is_err());
    assert!(s.execute("sandbox.exec", &json!({ "command": "true", "sandbox": "nope" })).is_err());
    assert!(s.execute("sandbox.output", &json!({ "run": 999 })).is_err());
    let list = s.execute("sandbox.list", &Value::Null).unwrap();
    assert!(list["light"].is_string());
    assert!(list["runs"].as_array().unwrap().len() >= 3);
    s.shutdown();
}

#[test]
fn a_sandboxed_agent_job_cannot_write_outside_its_tree() {
    let Some(probe) = outside_probe("agent") else { return };
    if Light::detect().is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut s, root) = session(dir.path());
    let fake = dir.path().join("claude");
    let stream = r#"{"type":"system","subtype":"init","session_id":"s1","cwd":"."}
{"type":"result","subtype":"success","is_error":false,"duration_ms":1,"result":"Done.","session_id":"s1"}"#;
    std::fs::write(
        &fake,
        format!("#!/bin/sh\necho inside > inside.txt\necho outside > '{}' 2>/dev/null\ncat <<'EOF'\n{stream}\nEOF\n", probe.display()),
    )
    .unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    s.execute("agent.settings", &json!({ "binaries": { "claude": fake } })).unwrap();

    let id = s
        .execute("agent.start", &json!({ "backend": "claude", "mode": "auto", "prompt": "x", "sandbox": true }))
        .unwrap()["job"]
        .as_u64()
        .unwrap();
    wait(&mut s, "the job", |s| s.agents.job(JobId(id)).is_some_and(|j| j.status != JobStatus::Running));
    let escaped = probe.exists();
    let _ = std::fs::remove_file(&probe);
    let job = s.agents.job(JobId(id)).unwrap();
    assert_eq!(job.status, JobStatus::Finished, "{:?}", job.error);
    assert!(job.sandboxed);
    assert!(job.activity.iter().any(|a| matches!(a, Activity::Info { text } if text.starts_with("Sandboxed"))));
    assert_eq!(std::fs::read_to_string(root.join("inside.txt")).unwrap(), "inside\n", "the project stays writable");
    assert!(!escaped, "the sandboxed agent wrote outside its tree");

    // Without the sandbox the same CLI can (the probe proves the check above means something).
    let id = s
        .execute("agent.start", &json!({ "backend": "claude", "mode": "auto", "prompt": "x", "sandbox": false }))
        .unwrap()["job"]
        .as_u64()
        .unwrap();
    wait(&mut s, "the job", |s| s.agents.job(JobId(id)).is_some_and(|j| j.status != JobStatus::Running));
    let wrote = probe.exists();
    let _ = std::fs::remove_file(&probe);
    assert!(wrote, "an unsandboxed job writes where it likes");
    s.shutdown();
}

// ------------------------------------------------------------ container sandboxes (fake engine)

#[derive(Default)]
struct Fake {
    calls: Vec<(String, String)>,
}

fn respond(s: &mut UnixStream, status: &str, headers: &str, body: &[u8]) {
    let _ = s.write_all(format!("HTTP/1.1 {status}\r\n{headers}\r\n").as_bytes());
    let _ = s.write_all(body);
}

fn json_body(s: &mut UnixStream, v: &Value) {
    let b = v.to_string();
    respond(s, "200 OK", &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()), b.as_bytes());
}

fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![stream, 0, 0, 0];
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

fn serve(mut s: UnixStream, fake: Arc<Mutex<Fake>>) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).unwrap();
    let target = line.split(' ').nth(1).unwrap_or_default().to_string();
    let method = line.split(' ').next().unwrap_or_default().to_string();
    fake.lock().unwrap().calls.push((format!("{method} {target}"), String::from_utf8_lossy(&body).into_owned()));
    match (method.as_str(), target.as_str()) {
        ("GET", t) if t.starts_with("/images/") => {
            respond(&mut s, "404 Not Found", "Content-Length: 27\r\n", br#"{"message":"No such image"}"#)
        }
        ("POST", t) if t.starts_with("/images/create") => {
            let b = b"{\"status\":\"Pulled\"}\n";
            respond(&mut s, "200 OK", &format!("Content-Length: {}\r\n", b.len()), b);
        }
        ("POST", t) if t.starts_with("/containers/create") => json_body(&mut s, &json!({"Id": "sbx1"})),
        ("POST", "/containers/sbx1/start") => respond(&mut s, "204 No Content", "", b""),
        ("POST", "/containers/sbx1/exec") => json_body(&mut s, &json!({"Id": "ex1"})),
        ("POST", "/exec/ex1/start") => {
            respond(&mut s, "101 UPGRADED", "Connection: Upgrade\r\nUpgrade: tcp\r\n", b"");
            let _ = s.write_all(&frame(1, b"ran in the box\n"));
            let _ = s.shutdown(std::net::Shutdown::Write);
        }
        ("GET", "/exec/ex1/json") => json_body(&mut s, &json!({"ExitCode": 0})),
        ("DELETE", t) if t.starts_with("/containers/sbx1") => respond(&mut s, "204 No Content", "", b""),
        _ => respond(&mut s, "500 Internal Server Error", "Content-Length: 2\r\n", b"{}"),
    }
}

fn engine(dir: &Path) -> (PathBuf, Arc<Mutex<Fake>>) {
    let path = dir.join("engine.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fake = Arc::new(Mutex::new(Fake::default()));
    let f = fake.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let fake = f.clone();
            std::thread::spawn(move || serve(conn, fake));
        }
    });
    (path, fake)
}

#[test]
fn container_sandboxes_mount_only_the_tree_and_run_commands() {
    let dir = tempfile::tempdir().unwrap();
    let (mut s, root) = session(dir.path());
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"p\"\n").unwrap();
    let (sock, fake) = engine(dir.path());
    s.docker.api = ApiMode::Socket(sock);

    let made = s.execute("sandbox.create", &json!({ "name": "box", "memoryMb": 512, "cpus": 1.5 })).unwrap();
    assert_eq!(made["image"], "rust:1-slim", "the image follows the project");
    assert!(s.execute("sandbox.create", &json!({ "name": "box" })).is_err(), "names are unique");
    assert!(s.execute("sandbox.create", &json!({ "name": "../x" })).is_err());
    assert!(s.execute("sandbox.exec", &json!({ "sandbox": "box", "command": "true" })).is_err(), "still being created");
    wait(&mut s, "the sandbox", |s| s.sandbox.get("box").is_some_and(|b| b.container.is_some()));

    let calls = fake.lock().unwrap().calls.clone();
    assert!(calls.iter().any(|(c, _)| c.starts_with("POST /images/create?fromImage=rust&tag=1-slim")), "the image was pulled");
    let (_, create) = calls.iter().find(|(c, _)| c.starts_with("POST /containers/create?name=codecraft-sandbox-box")).unwrap();
    let create: Value = serde_json::from_str(create).unwrap();
    let path = root.display().to_string();
    assert_eq!(create["HostConfig"]["Binds"], json!([format!("{path}:{path}")]), "only the tree is mounted");
    assert_eq!(create["HostConfig"]["NetworkMode"], "none");
    assert_eq!(create["HostConfig"]["Memory"], 512 * 1024 * 1024);
    assert_eq!(create["HostConfig"]["NanoCpus"], 1_500_000_000u64);
    assert_eq!(create["HostConfig"]["SecurityOpt"], json!(["no-new-privileges"]));
    assert_eq!(create["WorkingDir"], path);

    let out = run_to_end(&mut s, json!({ "sandbox": "box", "command": "cargo build" }));
    assert_eq!((out["exitCode"].clone(), out["stdout"].clone()), (json!(0), json!("ran in the box\n")));
    let (_, exec) = fake.lock().unwrap().calls.iter().find(|(c, _)| c == "POST /containers/sbx1/exec").cloned().unwrap();
    let exec: Value = serde_json::from_str(&exec).unwrap();
    assert_eq!(exec["Cmd"][3], "cargo build", "the command line is passed as an argument, not spliced into a script");
    assert_eq!(exec["WorkingDir"], path);

    s.execute("sandbox.remove", &json!({ "sandbox": "box" })).unwrap();
    wait(&mut s, "the removal", |s| s.sandbox.get("box").is_none());
    assert!(fake.lock().unwrap().calls.iter().any(|(c, _)| c.starts_with("DELETE /containers/sbx1?force=1&v=1")));
    s.shutdown();
}

/// Opt-in: `CODECRAFT_LIVE_DOCKER=1` makes an `alpine` sandbox on the first engine found.
#[test]
fn live_container_sandbox() {
    if std::env::var_os("CODECRAFT_LIVE_DOCKER").is_none() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (mut s, root) = session(dir.path());
    s.docker.api = ApiMode::Auto;
    s.docker.program = "docker".into();
    s.execute("sandbox.create", &json!({ "name": "live", "image": "alpine:latest" })).unwrap();
    wait(&mut s, "the sandbox", |s| s.sandbox.get("live").is_some_and(|b| b.container.is_some() || matches!(b.status, codecraft_engine::sandbox::Status::Failed(_))));
    assert_eq!(s.sandbox.get("live").unwrap().status, codecraft_engine::sandbox::Status::Ready);
    let out = run_to_end(
        &mut s,
        json!({ "sandbox": "live", "command": "echo hi > made.txt; cat made.txt; wget -q -T 3 -O- http://example.com >/dev/null 2>&1 && echo net || echo nonet; ls /Users 2>/dev/null | head -1" }),
    );
    let stdout = out["stdout"].as_str().unwrap();
    assert!(stdout.contains("hi") && stdout.contains("nonet"), "{out}");
    assert_eq!(std::fs::read_to_string(root.join("made.txt")).unwrap(), "hi\n", "writes reach the tree");
    s.execute("sandbox.remove", &json!({ "sandbox": "live" })).unwrap();
    wait(&mut s, "the removal", |s| s.sandbox.get("live").is_none());
    s.shutdown();
}
