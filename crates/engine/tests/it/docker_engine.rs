//! Starting and stopping the CodeCraft container engine from the Docker panel, against a fake
//! `ccengine` and a fake control socket: the panel switches to the engine once it runs (reached
//! with `docker --host`, since it has no Docker context) and back when it stops.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::UnixListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use codecraft_engine::docker;
use serde_json::{Value, json};

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&Session) -> bool) {
    let start = Instant::now();
    while !cond(s) {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(60)), "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn script(path: &Path, body: &str) {
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
}

/// Answers status and shutdown on `engine.sock` like the engine's daemon.
fn control_socket(path: &Path, ops: Arc<Mutex<Vec<String>>>) {
    let listener = UnixListener::bind(path).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut conn) = conn else { return };
            let mut line = String::new();
            BufReader::new(conn.try_clone().unwrap()).read_line(&mut line).unwrap();
            let op = serde_json::from_str::<Value>(&line).unwrap()["op"].as_str().unwrap().to_string();
            let state = if op == "shutdown" { "stopped" } else { "running" };
            ops.lock().unwrap().push(op);
            let reply = json!({ "ok": true, "data": { "state": state, "daemon_pid": 1, "docker_host": "unix:///x", "cpus": 4, "memory_mib": 4096, "idle_timeout_secs": 600 } });
            let _ = conn.write_all(format!("{reply}\n").as_bytes());
        }
    });
}

#[test]
fn the_engine_starts_shows_in_the_panel_and_stops() {
    // Short paths: Unix socket paths are limited to ~104 bytes.
    let tmp = tempfile::tempdir_in("/tmp").unwrap();
    let home = tmp.path().join("h");
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&home);
    let engine = home.join("engine-isolated");
    let docker_calls = tmp.path().join("docker-calls");
    let fake_docker = tmp.path().join("bin/docker");
    script(
        &fake_docker,
        &format!(
            "echo \"$@\" >> '{}'\ncase \"$*\" in *'context ls'*) echo '{{\"Name\":\"default\",\"Current\":true,\"DockerEndpoint\":\"unix:///var/run/docker.sock\"}}';; esac",
            docker_calls.display()
        ),
    );
    s.docker.program = fake_docker.display().to_string();

    // Not installed: start is disabled, status says so.
    assert!(s.execute("docker.engine.start", &Value::Null).is_err());
    let st = s.execute("docker.engine.status", &Value::Null).unwrap();
    assert_eq!(st["installed"], false);

    let sock = engine.join("docker.sock");
    script(
        &engine.join("bin/ccengine"),
        &format!(
            "echo \"$@\" >> '{calls}'\n: > '{sock}'\necho 'Starting…'\necho '{{\"engine_version\":\"0.1.0\",\"state\":\"running\",\"daemon_pid\":7,\"docker_host\":\"unix://{sock}\",\"containers_running\":2,\"cpus\":4,\"memory_mib\":4096,\"idle_timeout_secs\":600}}'",
            calls = engine.join("calls").display(),
            sock = sock.display()
        ),
    );
    docker::load_contexts(&mut s);
    pump_until(&mut s, "the contexts", |s| !s.docker.contexts.is_empty());
    let st = s.execute("docker.engine.status", &Value::Null).unwrap();
    assert_eq!(st["installed"], true);
    pump_until(&mut s, "the first status", |s| s.docker.local.status.is_some());
    assert!(!s.docker.local.running(), "no daemon yet: stopped");
    // The daemon's control socket (status answers "running" from now on; a status poll may land
    // at any time).
    let ops = Arc::new(Mutex::new(Vec::new()));
    control_socket(&engine.join("engine.sock"), ops.clone());

    s.execute("docker.engine.start", &Value::Null).unwrap();
    assert!(s.docker.busy());
    pump_until(&mut s, "the start", |s| s.docker.local.action.is_none());
    assert_eq!(s.docker.local.error, None);
    assert!(s.docker.local.running());
    assert_eq!(std::fs::read_to_string(engine.join("calls")).unwrap().trim(), "start --json");
    assert_eq!(s.docker.connection.as_deref(), Some("codecraft"), "the panel switched to the engine");
    assert!(docker::showing_engine(&s.docker));
    assert!(s.docker.contexts.iter().any(|c| c.name == "codecraft" && c.description == "CodeCraft Engine"));
    assert!(s.docker.contexts.iter().any(|c| c.name == "default"), "the CLI's contexts stay");
    let host = format!("unix://{}", sock.display());
    assert_eq!(s.docker.base_args(), vec!["--host".to_string(), host.clone()]);
    pump_until(&mut s, "a refresh through the engine", |_| {
        std::fs::read_to_string(&docker_calls).unwrap_or_default().contains(&format!("--host {host} "))
    });
    let st = s.execute("docker.engine.status", &Value::Null).unwrap();
    assert_eq!(st["status"]["containers_running"], 2);
    assert_eq!(st["selected"], true);

    // Stop: the panel goes back to the current connection, then the engine shuts down.
    s.execute("docker.engine.stop", &Value::Null).unwrap();
    assert_eq!(s.docker.connection, None, "the panel left the engine before stopping it");
    pump_until(&mut s, "the stop", |s| s.docker.local.action.is_none());
    assert_eq!(s.docker.local.error, None);
    assert!(!s.docker.local.running());
    let asked: Vec<String> = ops.lock().unwrap().iter().filter(|o| *o != "status").cloned().collect();
    assert_eq!(asked, ["shutdown"]);
    assert!(!s.docker.contexts.iter().any(|c| c.name == "codecraft"), "a stopped engine is no connection");
    assert!(s.docker.contexts.iter().any(|c| c.name == "default"));

    // A failing start is reported, not a panic.
    script(&engine.join("bin/ccengine"), "echo 'no hypervisor' >&2\nexit 3");
    s.execute("docker.engine.start", &Value::Null).unwrap();
    pump_until(&mut s, "the failed start", |s| s.docker.local.action.is_none());
    assert!(s.docker.local.error.as_deref().is_some_and(|e| e.contains("no hypervisor")), "{:?}", s.docker.local.error);
    assert_eq!(s.docker.connection, None);
}

/// The real engine (opt-in: `CODECRAFT_LIVE_ENGINE=1`, needs `~/.codecraft/engine`): start it
/// from the panel, list its containers over its socket, stop it.
#[test]
fn live_engine_start_list_stop() {
    if std::env::var_os("CODECRAFT_LIVE_ENGINE").is_none() {
        return;
    }
    let mut s = Session::new();
    s.lsp_enabled = false;
    assert!(s.docker.local.installed(), "the engine is installed");
    s.execute("docker.engine.start", &Value::Null).unwrap();
    pump_until(&mut s, "the start", |s| s.docker.local.action.is_none());
    assert_eq!(s.docker.local.error, None);
    assert!(docker::showing_engine(&s.docker), "connection {:?}", s.docker.connection);
    assert_eq!(s.docker.product(), Some("CodeCraft Engine"));
    pump_until(&mut s, "the first list", |s| s.docker.loaded && !s.docker.loading);
    assert_eq!(s.docker.error, None);
    let engines = s.execute("docker.engines", &Value::Null).unwrap();
    eprintln!("selected engine: {}", engines["engine"]);
    s.execute("docker.engine.stop", &Value::Null).unwrap();
    pump_until(&mut s, "the stop", |s| s.docker.local.action.is_none());
    assert_eq!(s.docker.local.error, None);
    assert!(!s.docker.local.running());
}
