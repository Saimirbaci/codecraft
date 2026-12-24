//! End-to-end test against the installed engine (`~/.codecraft/engine`). Boots the VM, so it is
//! opt-in: it skips unless `CODECRAFT_ENGINE_E2E=1` and the engine and a docker CLI are
//! installed (`vm/scripts/install.sh`, `ccengine install-cli`). Pulls `alpine` and
//! `nginx:alpine` on first run.
#![allow(clippy::unwrap_used)] // test helpers

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use codecraft_engine_proto::paths::EnginePaths;

mod migrate;

struct Env {
    ccengine: PathBuf,
    docker: PathBuf,
    docker_host: String,
}

fn env() -> Option<Env> {
    if std::env::var("CODECRAFT_ENGINE_E2E").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CODECRAFT_ENGINE_E2E=1 to run the engine end-to-end test");
        return None;
    }
    let paths = EnginePaths::from_env()?;
    let ccengine = paths.bin_dir().join("ccengine");
    let docker = paths.bin_dir().join("docker");
    if !ccengine.exists() || !docker.exists() {
        eprintln!("skipping: engine or docker CLI not installed in {}", paths.bin_dir().display());
        return None;
    }
    Some(Env { ccengine, docker, docker_host: paths.docker_host() })
}

fn docker(env: &Env, args: &[&str], stdin: Option<&str>) -> (bool, String) {
    let mut cmd = Command::new(&env.docker);
    cmd.args(args)
        .env("DOCKER_HOST", &env.docker_host)
        // An isolated, empty CLI config: no credential helper prompts.
        .env("DOCKER_CONFIG", std::env::temp_dir().join("ccengine-e2e-docker-config"))
        .stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd.spawn().unwrap();
    if let Some(input) = stdin {
        child.stdin.take().unwrap().write_all(input.as_bytes()).unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    if !out.status.success() {
        text.push_str(&String::from_utf8_lossy(&out.stderr));
    }
    (out.status.success(), text)
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port()
}

fn http_get(port: u16) -> Option<String> {
    let mut s = TcpStream::connect_timeout(&([127, 0, 0, 1], port).into(), Duration::from_secs(2)).ok()?;
    s.set_read_timeout(Some(Duration::from_secs(5))).ok()?;
    s.write_all(b"GET / HTTP/1.0\r\nHost: localhost\r\n\r\n").ok()?;
    let mut body = String::new();
    s.read_to_string(&mut body).ok()?;
    Some(body)
}

#[test]
fn engine_runs_containers_end_to_end() {
    let Some(env) = env() else { return };

    let out = Command::new(&env.ccengine).args(["start", "--json"]).output().unwrap();
    assert!(out.status.success(), "start failed: {}", String::from_utf8_lossy(&out.stderr));
    let status: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(status["state"], "running");

    let (ok, text) = docker(&env, &["run", "--rm", "alpine", "echo", "hi"], None);
    assert!(ok, "{text}");
    assert_eq!(text.trim(), "hi");

    // stdin EOF must reach the container (half-close through the vsock bridge).
    let (ok, text) = docker(&env, &["run", "--rm", "-i", "alpine", "sh", "-c", "cat; echo eof"], Some("piped\n"));
    assert!(ok, "{text}");
    assert_eq!(text, "piped\neof\n");

    // Egress and DNS from a container.
    let (ok, text) = docker(&env, &["run", "--rm", "alpine", "nslookup", "dl-cdn.alpinelinux.org"], None);
    assert!(ok, "{text}");

    // Published port reachable on the host.
    let port = free_port();
    let name = format!("ccengine-e2e-{port}");
    let (ok, text) = docker(&env, &["run", "-d", "--name", &name, "-p", &format!("{port}:80"), "nginx:alpine"], None);
    assert!(ok, "{text}");
    let deadline = Instant::now() + Duration::from_secs(20);
    let mut body = None;
    while Instant::now() < deadline {
        body = http_get(port).filter(|b| b.contains("nginx"));
        if body.is_some() {
            break;
        }
        std::thread::sleep(Duration::from_millis(200));
    }
    let _ = docker(&env, &["rm", "-f", &name], None);
    assert!(body.is_some(), "published port {port} did not answer");
}

/// A host port taken by another program makes `docker run -p` fail like Docker ("port is
/// already allocated") and leaves the container created, not running with its port going to
/// the other program.
#[test]
fn taken_host_port_fails_the_start() {
    let Some(env) = env() else { return };
    let out = Command::new(&env.ccengine).args(["start", "--json"]).output().unwrap();
    assert!(out.status.success(), "start failed: {}", String::from_utf8_lossy(&out.stderr));

    for (holder, publish) in [("127.0.0.1", "127.0.0.1:{port}:80"), ("0.0.0.0", "{port}:80")] {
        let held = TcpListener::bind((holder, 0)).unwrap();
        let port = held.local_addr().unwrap().port();
        let publish = publish.replace("{port}", &port.to_string());
        let name = format!("ccengine-e2e-clash-{port}");
        let (ok, text) = docker(&env, &["run", "-d", "--name", &name, "-p", &publish, "alpine", "sleep", "60"], None);
        let (_, state) = docker(&env, &["inspect", "-f", "{{.State.Status}}", &name], None);
        let _ = docker(&env, &["rm", "-f", &name], None);
        assert!(!ok, "run with a taken port {publish} succeeded: {text}");
        assert!(text.contains("port is already allocated"), "{text}");
        assert_eq!(state.trim(), "created", "{name}");
        drop(held);
    }
}
