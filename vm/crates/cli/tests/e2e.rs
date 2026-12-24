//! End-to-end test against the installed engine (`~/.codecraft/engine`). Boots the VM, so it is
//! opt-in: it skips unless `CODECRAFT_ENGINE_E2E=1` and the engine and a docker CLI are
//! installed (`vm/scripts/install.sh`, `ccengine install-cli`). Pulls `alpine` and
//! `nginx:alpine` on first run. `CODECRAFT_ENGINE_E2E_INTERNET=1` adds checks that need a
//! public UDP resolver (direct DNS to 1.1.1.1), which some networks block.
#![allow(clippy::unwrap_used, clippy::panic)] // test helpers

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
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

fn ccengine(env: &Env, args: &[&str], fake_free: Option<&std::path::Path>) -> (bool, String) {
    let mut cmd = Command::new(&env.ccengine);
    cmd.args(args);
    if let Some(file) = fake_free {
        // Inherited by the daemon `ccengine start` spawns.
        cmd.env("CODECRAFT_ENGINE_TEST_FAKE_FREE_FILE", file);
    }
    let out = cmd.output().unwrap();
    let mut text = String::from_utf8_lossy(&out.stdout).to_string();
    text.push_str(&String::from_utf8_lossy(&out.stderr));
    (out.status.success(), text)
}

fn status(env: &Env) -> serde_json::Value {
    let (ok, text) = ccengine(env, &["status", "--json"], None);
    assert!(ok, "{text}");
    serde_json::from_str(text.trim()).unwrap()
}

fn wait_for(what: &str, secs: u64, mut f: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(secs);
    while Instant::now() < deadline {
        if f() {
            return;
        }
        std::thread::sleep(Duration::from_millis(250));
    }
    panic!("timed out waiting for {what}");
}

fn container_state(env: &Env, name: &str) -> String {
    docker(env, &["inspect", "-f", "{{.State.Status}} {{.State.ExitCode}}", name], None).1.trim().to_string()
}

fn psql(env: &Env, name: &str, sql: &str) -> (bool, String) {
    docker(env, &["exec", name, "psql", "-U", "postgres", "-tAc", sql], None)
}

const GIB: u64 = 1 << 30;

/// The disk guard end to end, with simulated free space (the daemon reads it from a file in
/// test mode; the real disk is never filled): a Postgres container writing data is stopped
/// cleanly below 5 GiB, growth requests are refused, a VM boot is refused (and a `--low-disk`
/// boot keeps a restart-policy container stopped), and after recovery `resume-disk` brings the
/// containers back with their data. Restarts the engine's daemon twice, so it has its own
/// opt-in and must run alone:
/// `CODECRAFT_ENGINE_E2E=1 CODECRAFT_ENGINE_E2E_DISK=1 cargo test -p ccengine --test e2e disk_guard`.
#[test]
fn disk_guard_stops_and_resumes_containers() {
    let Some(env) = env() else { return };
    if std::env::var("CODECRAFT_ENGINE_E2E_DISK").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CODECRAFT_ENGINE_E2E_DISK=1 too (restarts the daemon; run it alone)");
        return;
    }
    let dir = std::env::temp_dir().join(format!("ccengine-e2e-disk-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let free_file = dir.join("free-bytes");
    let set_free = |bytes: u64| std::fs::write(&free_file, bytes.to_string()).unwrap();
    set_free(100 * GIB);

    // A daemon in test mode.
    let _ = ccengine(&env, &["shutdown"], None);
    let (ok, text) = ccengine(&env, &["start", "--json"], Some(&free_file));
    assert!(ok, "start failed: {text}");

    let (pg, always) = ("ccengine-e2e-disk-pg", "ccengine-e2e-disk-always");
    let _ = docker(&env, &["rm", "-fv", pg, always], None);
    let (ok, text) =
        docker(&env, &["run", "-d", "--name", pg, "-e", "POSTGRES_PASSWORD=e2e", "postgres:16-alpine"], None);
    assert!(ok, "{text}");
    let (ok, text) =
        docker(&env, &["run", "-d", "--name", always, "--restart", "always", "alpine", "sleep", "3600"], None);
    assert!(ok, "{text}");
    wait_for("postgres", 90, || psql(&env, pg, "select 1").0);
    let (ok, text) = psql(
        &env,
        pg,
        "create table guard(v text); insert into guard select 'row-' || g from generate_series(1, 50000) g;",
    );
    assert!(ok, "{text}");

    // Below the stop level: both stopped cleanly, recorded, Postgres shut down normally.
    set_free(4 * GIB);
    wait_for("the guard to stop the containers", 120, || {
        let s = status(&env);
        s["disk_guard"] == "critical"
            && s["disk_stopped_containers"].as_array().is_some_and(|a| a.len() == 2)
            && container_state(&env, pg).starts_with("exited")
            && container_state(&env, always).starts_with("exited")
    });
    assert_eq!(container_state(&env, pg), "exited 0");
    let (_, logs) = docker(&env, &["logs", "--tail", "20", pg], None);
    let (_, err_logs) = {
        let out = Command::new(&env.docker)
            .args(["logs", "--tail", "20", pg])
            .env("DOCKER_HOST", &env.docker_host)
            .env("DOCKER_CONFIG", std::env::temp_dir().join("ccengine-e2e-docker-config"))
            .output()
            .unwrap();
        (out.status.success(), String::from_utf8_lossy(&out.stderr).to_string())
    };
    assert!(
        logs.contains("database system is shut down") || err_logs.contains("database system is shut down"),
        "{logs}{err_logs}"
    );

    // Growth is refused with the guard's message; reads and listing still work.
    let (ok, text) = docker(&env, &["start", pg], None);
    assert!(!ok, "{text}");
    assert!(text.contains("only 4.0 GiB free on disk") && text.contains("resume-disk"), "{text}");
    let (ok, text) = docker(&env, &["volume", "create", "ccengine-e2e-disk-vol"], None);
    assert!(!ok && text.contains("only 4.0 GiB free"), "{text}");
    let (ok, text) = docker(&env, &["ps", "-a"], None);
    assert!(ok && text.contains(pg), "{text}");
    let (ok, text) = ccengine(&env, &["resume-disk"], None);
    assert!(!ok && text.contains("only 4.0 GiB free"), "{text}");

    // A VM boot is refused; a maintenance boot works and the restart policy cannot win.
    let (ok, text) = ccengine(&env, &["stop"], None);
    assert!(ok, "{text}");
    let (ok, text) = ccengine(&env, &["start"], None);
    assert!(!ok && text.contains("will not start the VM: only 4.0 GiB free"), "{text}");
    let (ok, text) = ccengine(&env, &["start", "--low-disk"], None);
    assert!(ok, "{text}");
    std::thread::sleep(Duration::from_secs(4));
    wait_for("the restart-policy container to be stopped again", 60, || {
        container_state(&env, always).starts_with("exited")
    });
    assert!(container_state(&env, pg).starts_with("exited"));

    // Between the stop and the resume level: still critical (hysteresis).
    set_free(5 * GIB + GIB / 2);
    std::thread::sleep(Duration::from_secs(3));
    assert_eq!(status(&env)["disk_guard"], "critical");

    // Recovered: nothing restarts by itself; resume-disk restarts exactly those two.
    set_free(50 * GIB);
    wait_for("recovery", 30, || status(&env)["disk_guard"] == "ok");
    std::thread::sleep(Duration::from_secs(2));
    assert!(container_state(&env, pg).starts_with("exited"));
    let (ok, text) = ccengine(&env, &["resume-disk"], None);
    assert!(ok, "{text}");
    assert!(status(&env)["disk_stopped_containers"].as_array().is_some_and(|a| a.is_empty()));
    assert!(container_state(&env, pg).starts_with("running"));
    assert!(container_state(&env, always).starts_with("running"));
    wait_for("postgres after resume", 90, || psql(&env, pg, "select 1").0);
    let (ok, text) = psql(&env, pg, "select count(*) from guard");
    assert!(ok, "{text}");
    assert_eq!(text.trim(), "50000", "data intact after the guarded stop");

    let _ = docker(&env, &["rm", "-fv", pg, always], None);
    // Leave no daemon in test mode behind.
    let _ = ccengine(&env, &["shutdown"], None);
    let _ = std::fs::remove_dir_all(dir);
}

/// Outbound UDP from a container (not DNS through the engine's resolver): a datagram to a UDP
/// echo server on the host's loopback through `host.docker.internal`, and its reply.
#[test]
fn containers_send_udp_to_the_host() {
    let Some(env) = env() else { return };
    let out = Command::new(&env.ccengine).args(["start", "--json"]).output().unwrap();
    assert!(out.status.success(), "start failed: {}", String::from_utf8_lossy(&out.stderr));

    let server = UdpSocket::bind("127.0.0.1:0").unwrap();
    let port = server.local_addr().unwrap().port();
    server.set_read_timeout(Some(Duration::from_millis(200))).unwrap();
    let stop = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop2 = std::sync::Arc::clone(&stop);
    let echo = std::thread::spawn(move || {
        let mut buf = [0u8; 2048];
        let mut seen = 0;
        while !stop2.load(std::sync::atomic::Ordering::SeqCst) {
            if let Ok((n, from)) = server.recv_from(&mut buf) {
                let mut reply = b"echo:".to_vec();
                reply.extend_from_slice(&buf[..n]);
                let _ = server.send_to(&reply, from);
                seen += 1;
            }
        }
        seen
    });
    let script = format!("echo hello | nc -u -w 2 host.docker.internal {port}");
    let (ok, text) = docker(&env, &["run", "--rm", "alpine", "sh", "-c", &script], None);
    stop.store(true, std::sync::atomic::Ordering::SeqCst);
    let seen = echo.join().unwrap();
    assert!(ok, "{text}");
    assert_eq!(text.trim(), "echo:hello", "reply to the container");
    assert!(seen >= 1);

    // DNS to the gateway address is the engine's resolver (kind points its nodes there).
    let (ok, text) = docker(&env, &["run", "--rm", "alpine", "nslookup", "host.docker.internal", "10.200.0.1"], None);
    assert!(ok, "{text}");
    assert!(text.contains("10.200.0.1"), "{text}");
}

/// With the CodeCraft guest kernel (`vm/scripts/build-kernel.sh`): policy routing, iptables
/// matches through nft_compat and WireGuard, which gluetun and kind need. Opt-in with
/// `CODECRAFT_ENGINE_E2E_KERNEL=1`; the stock libkrunfw kernel has none of them.
#[test]
fn codecraft_kernel_has_vpn_and_kubernetes_features() {
    let Some(env) = env() else { return };
    if std::env::var("CODECRAFT_ENGINE_E2E_KERNEL").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CODECRAFT_ENGINE_E2E_KERNEL=1 when the engine runs the CodeCraft kernel");
        return;
    }
    let out = Command::new(&env.ccengine).args(["start", "--json"]).output().unwrap();
    assert!(out.status.success(), "start failed: {}", String::from_utf8_lossy(&out.stderr));
    let script = "ip rule add fwmark 0xca6c table 200 && ip rule del fwmark 0xca6c table 200 \
        && iptables -A OUTPUT -m conntrack --ctstate ESTABLISHED -m comment --comment e2e -j ACCEPT \
        && iptables -D OUTPUT -m conntrack --ctstate ESTABLISHED -m comment --comment e2e -j ACCEPT \
        && ip link add e2ewg type wireguard && ip link del e2ewg && echo kernel-ok";
    let (ok, text) = docker(
        &env,
        &[
            "run",
            "--rm",
            "--cap-add",
            "NET_ADMIN",
            "alpine",
            "sh",
            "-c",
            &format!("apk add -q iptables >/dev/null && {script}"),
        ],
        None,
    );
    assert!(ok, "{text}");
    assert!(text.contains("kernel-ok"), "{text}");
}

/// Direct DNS to a public resolver over UDP (bypassing the engine's resolver). Needs the
/// internet and a network that lets UDP 53 out: opt-in with `CODECRAFT_ENGINE_E2E_INTERNET=1`.
#[test]
fn containers_reach_a_public_resolver_over_udp() {
    let Some(env) = env() else { return };
    if std::env::var("CODECRAFT_ENGINE_E2E_INTERNET").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CODECRAFT_ENGINE_E2E_INTERNET=1 for checks against public servers");
        return;
    }
    let (ok, text) = docker(&env, &["run", "--rm", "alpine", "nslookup", "-type=a", "example.com", "1.1.1.1"], None);
    assert!(ok, "{text}");
    assert!(text.contains("Address:"), "{text}");
}

/// `docker network create --ipv6` (kind creates its network this way) needs IPv6 forwarding in
/// the guest.
#[test]
fn ipv6_networks_can_be_created() {
    let Some(env) = env() else { return };
    let out = Command::new(&env.ccengine).args(["start", "--json"]).output().unwrap();
    assert!(out.status.success(), "start failed: {}", String::from_utf8_lossy(&out.stderr));
    let name = format!("ccengine-e2e-v6-{}", free_port());
    let (ok, text) = docker(&env, &["network", "create", "--ipv6", "--subnet", "fd00:cce2:e:1::/64", &name], None);
    let _ = docker(&env, &["network", "rm", &name], None);
    assert!(ok, "{text}");
}
