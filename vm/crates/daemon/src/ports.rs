//! Published container ports on the host.
//!
//! A watcher follows the Docker event stream of the running VM. On every container event (and
//! every 30 s as a safety net) it lists the running containers and reconciles host listeners
//! with their published TCP ports. A host connection to a published port is carried over vsock
//! to the same port on the guest's loopback, where dockerd's userland proxy forwards it to the
//! container.

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::control::{PortForward, VmState};
use codecraft_engine_proto::http;
use codecraft_engine_proto::splice::{FramedIo, splice};
use codecraft_engine_proto::wire::{GUEST_DOCKER_SOCK, Target};

use crate::engine::Engine;
use crate::log;

/// A host listener for one published port.
pub struct Forwarder {
    pub info: PortForward,
    stop: Arc<AtomicBool>,
    addrs: Vec<SocketAddr>,
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Running container count and the forwards they ask for, from a `/containers/json` body.
pub fn desired(containers: &serde_json::Value, all_interfaces: bool) -> (usize, BTreeSet<PortForward>) {
    let mut running = 0;
    let mut out = BTreeSet::new();
    let Some(list) = containers.as_array() else { return (0, out) };
    for c in list {
        if c.get("State").and_then(|s| s.as_str()) != Some("running") {
            continue;
        }
        running += 1;
        let name = c
            .get("Names")
            .and_then(|n| n.as_array())
            .and_then(|n| n.first())
            .and_then(|n| n.as_str())
            .unwrap_or("")
            .trim_start_matches('/')
            .to_string();
        let Some(ports) = c.get("Ports").and_then(|p| p.as_array()) else { continue };
        for p in ports {
            if p.get("Type").and_then(|t| t.as_str()) != Some("tcp") {
                continue;
            }
            let Some(public) = p.get("PublicPort").and_then(|v| v.as_u64()).and_then(|v| u16::try_from(v).ok()) else {
                continue;
            };
            if public == 0 {
                continue;
            }
            let ip = p.get("IP").and_then(|v| v.as_str()).unwrap_or("");
            let host_ip = match ip {
                "" | "0.0.0.0" | "::" => {
                    if all_interfaces {
                        "0.0.0.0"
                    } else {
                        "127.0.0.1"
                    }
                }
                "::1" => "127.0.0.1",
                other => other,
            };
            out.insert(PortForward {
                host_ip: host_ip.to_string(),
                host_port: public,
                protocol: "tcp".into(),
                container: name.clone(),
            });
        }
    }
    // One listener per (ip, port) even if several entries (v4 + v6) map to it.
    let mut seen = BTreeSet::new();
    let out = out.into_iter().filter(|f| seen.insert((f.host_ip.clone(), f.host_port))).collect();
    (running, out)
}

/// Lists running containers and makes the host listeners match.
pub fn reconcile(engine: &Arc<Engine>) -> std::io::Result<()> {
    let resp = engine.docker_request("GET", "/containers/json")?;
    if resp.head.status != 200 {
        return Err(std::io::Error::other(format!("/containers/json returned {}", resp.head.status)));
    }
    let value: serde_json::Value = serde_json::from_slice(&resp.body).map_err(std::io::Error::other)?;
    let (running, want) = desired(&value, engine.config.publish_on_all_interfaces);
    engine.set_containers_running(running);
    if engine.state() != VmState::Running {
        return Ok(());
    }
    let mut forwards = lock(&engine.forwards);
    let want_keys: BTreeSet<(String, u16)> = want.iter().map(|f| (f.host_ip.clone(), f.host_port)).collect();
    let stale: Vec<(String, u16)> = forwards.keys().filter(|k| !want_keys.contains(*k)).cloned().collect();
    for key in stale {
        if let Some(f) = forwards.remove(&key) {
            f.close();
            log!("unpublished {}:{}", key.0, key.1);
        }
    }
    for f in want {
        let key = (f.host_ip.clone(), f.host_port);
        if forwards.contains_key(&key) {
            continue;
        }
        match Forwarder::open(Arc::clone(engine), f.clone()) {
            Ok(fw) => {
                log!("published {}:{} -> {}", f.host_ip, f.host_port, f.container);
                forwards.insert(key, fw);
            }
            Err(e) => log!("cannot publish {}:{} for {}: {e}", f.host_ip, f.host_port, f.container),
        }
    }
    Ok(())
}

/// Closes every forward (VM stopping).
pub fn clear(engine: &Engine) {
    let mut forwards = lock(&engine.forwards);
    for (_, f) in std::mem::take(&mut *forwards) {
        f.close();
    }
}

impl Forwarder {
    fn open(engine: Arc<Engine>, info: PortForward) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut listeners = vec![TcpListener::bind((info.host_ip.as_str(), info.host_port))?];
        // Browsers try ::1 first for "localhost"; listen there too when we can.
        if info.host_ip == "127.0.0.1"
            && let Ok(l6) = TcpListener::bind(("::1", info.host_port)) {
                listeners.push(l6);
            }
        let mut addrs = Vec::new();
        for listener in listeners {
            addrs.push(listener.local_addr()?);
            let stop = Arc::clone(&stop);
            let engine = Arc::clone(&engine);
            let port = info.host_port;
            thread::Builder::new().name(format!("port-{port}")).spawn(move || {
                for conn in listener.incoming() {
                    if stop.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(conn) = conn else { continue };
                    let engine = Arc::clone(&engine);
                    let _ = thread::Builder::new().name(format!("fwd-{port}")).spawn(move || forward(engine, conn, port));
                }
            })?;
        }
        Ok(Self { info, stop, addrs })
    }

    fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        // Wake the blocking accept() so the thread sees the flag and drops the listener.
        for addr in &self.addrs {
            let wake = match addr {
                SocketAddr::V4(a) if a.ip().is_unspecified() => SocketAddr::from(([127, 0, 0, 1], a.port())),
                other => *other,
            };
            let _ = TcpStream::connect_timeout(&wake, Duration::from_millis(200));
        }
    }
}

fn forward(engine: Arc<Engine>, conn: TcpStream, port: u16) {
    let _guard = engine.activity();
    let _ = conn.set_nodelay(true);
    match engine.agent_connect(Target::Tcp(format!("127.0.0.1:{port}"))) {
        Ok(upstream) => {
            let _ = splice(conn, upstream);
        }
        Err(e) => log!("port {port}: cannot reach the guest: {e}"),
    }
}

/// Follows Docker events for VM generation `generation` and reconciles forwards.
pub fn start_watcher(engine: Arc<Engine>, generation: u64) {
    let e2 = Arc::clone(&engine);
    // Periodic safety net (also keeps the running-container count fresh for the idle stop).
    let _ = thread::Builder::new().name("ports-refresh".into()).spawn(move || {
        while e2.generation() == generation && e2.state() == VmState::Running {
            let _ = reconcile(&e2);
            let until = Instant::now() + Duration::from_secs(30);
            while Instant::now() < until && e2.generation() == generation && e2.state() == VmState::Running {
                thread::sleep(Duration::from_millis(500));
            }
        }
    });
    let _ = thread::Builder::new().name("docker-events".into()).spawn(move || {
        while engine.generation() == generation && engine.state() == VmState::Running {
            if let Err(e) = follow_events(&engine)
                && engine.state() == VmState::Running {
                    log!("event stream: {e}; reconnecting");
                }
            thread::sleep(Duration::from_secs(1));
        }
    });
}

fn follow_events(engine: &Arc<Engine>) -> std::io::Result<()> {
    let s = engine.agent_connect(Target::Unix(GUEST_DOCKER_SOCK.into()))?;
    let mut io = FramedIo::new(s);
    http::write_request(&mut io, "GET", "/events?filters=%7B%22type%22%3A%5B%22container%22%5D%7D", None)?;
    let mut reader = BufReader::new(io);
    let head = http::read_head(&mut reader)?;
    if head.status != 200 {
        return Err(std::io::Error::other(format!("/events returned {}", head.status)));
    }
    reconcile(engine)?;
    let body = BufReader::new(http::body_reader(&head, reader));
    for line in body.lines() {
        let line = line?;
        let Ok(event) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
        let action = event.get("Action").and_then(|a| a.as_str()).unwrap_or("");
        let interesting = ["start", "die", "stop", "kill", "pause", "unpause", "destroy", "restart"];
        if interesting.contains(&action) {
            let _ = reconcile(engine);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn containers() -> serde_json::Value {
        serde_json::json!([
            {"Names": ["/web"], "State": "running", "Ports": [
                {"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
                {"IP": "::", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"},
                {"PrivatePort": 443, "Type": "tcp"},
                {"IP": "0.0.0.0", "PrivatePort": 53, "PublicPort": 5353, "Type": "udp"}
            ]},
            {"Names": ["/db"], "State": "running", "Ports": [
                {"IP": "127.0.0.1", "PrivatePort": 5432, "PublicPort": 15432, "Type": "tcp"}
            ]},
            {"Names": ["/old"], "State": "exited", "Ports": [
                {"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 9999, "Type": "tcp"}
            ]},
            {"Names": ["/weird"], "State": "running", "Ports": [
                {"IP": "0.0.0.0", "PrivatePort": 1, "PublicPort": 70000, "Type": "tcp"}
            ]}
        ])
    }

    #[test]
    fn desired_forwards_from_container_list() {
        let (running, fwd) = desired(&containers(), false);
        assert_eq!(running, 3);
        let got: Vec<(String, u16, String)> = fwd.into_iter().map(|f| (f.host_ip, f.host_port, f.container)).collect();
        assert_eq!(
            got,
            vec![("127.0.0.1".into(), 8080, "web".into()), ("127.0.0.1".into(), 15432, "db".into())]
        );
    }

    #[test]
    fn all_interfaces_mode_keeps_explicit_loopback() {
        let (_, fwd) = desired(&containers(), true);
        let got: Vec<(String, u16)> = fwd.into_iter().map(|f| (f.host_ip, f.host_port)).collect();
        assert_eq!(got, vec![("0.0.0.0".into(), 8080), ("127.0.0.1".into(), 15432)]);
    }

    #[test]
    fn garbage_lists_are_ignored() {
        assert_eq!(desired(&serde_json::json!({"not": "a list"}), false).0, 0);
        assert_eq!(desired(&serde_json::json!([1, "x", {"State": "running"}]), false).0, 1);
    }
}
