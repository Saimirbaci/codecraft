//! Published container ports on the host.
//!
//! A watcher follows the Docker event stream of the running VM. On every container event (and
//! every 30 s as a safety net) it lists the running containers and reconciles host listeners
//! with their published TCP and UDP ports. A host connection to a published TCP port is carried
//! over vsock to the same port on the guest's loopback, where dockerd's userland proxy forwards it
//! to the container; UDP datagrams travel the same way, one vsock association per host peer
//! ([`codecraft_engine_proto::udp`]).
//!
//! dockerd only sees the guest's ports, so a host port taken by another program (another
//! container engine, a dev server) is invisible to it. Two checks make that fail like Docker:
//! - before a start: the API proxy (`api`) asks [`check_start`], which tries the container's
//!   host ports and refuses the start with Docker's "port is already allocated" error;
//! - after the fact (a start that bypassed the proxy: restart policies, `docker restart`): when
//!   [`reconcile`] cannot listen on a new forward, it stops the container and records the error
//!   in `status.last_error`, instead of leaving it running with the port going elsewhere.
//!
//! UDP ports are checked with a bind only (nothing to connect to).

use std::collections::BTreeSet;
use std::io::{BufRead, BufReader};
use std::net::{IpAddr, SocketAddr, TcpListener, TcpStream, ToSocketAddrs, UdpSocket};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::control::{PortForward, VmState};
use codecraft_engine_proto::http;
use codecraft_engine_proto::splice::{FramedIo, splice};
use codecraft_engine_proto::udp;
use codecraft_engine_proto::wire::{GUEST_DOCKER_SOCK, Target};

use crate::engine::Engine;
use crate::log;

/// A host listener for one published port.
pub struct Forwarder {
    pub info: PortForward,
    stop: Arc<AtomicBool>,
    /// TCP listening addresses (woken on close); UDP sockets notice `stop` by themselves.
    addrs: Vec<SocketAddr>,
}

/// `tcp` or `udp` from a Docker port spec (`80/tcp`, `53/udp`, `80`); `None` for others (sctp).
fn protocol_of(spec: &str) -> Option<&'static str> {
    match spec.rsplit_once('/').map(|(_, p)| p) {
        None | Some("tcp") => Some("tcp"),
        Some("udp") => Some("udp"),
        Some(_) => None,
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The host address a published port listens on, for the address the container asked for.
/// "All interfaces" means loopback unless `publish_on_all_interfaces` is on.
pub fn host_ip(requested: &str, all_interfaces: bool) -> &str {
    match requested {
        "" | "0.0.0.0" | "::" => {
            if all_interfaces {
                "0.0.0.0"
            } else {
                "127.0.0.1"
            }
        }
        "::1" => "127.0.0.1",
        other => other,
    }
}

/// The fixed host ports a container will publish, from its `/containers/{id}/json`:
/// `(host_ip, host_port, protocol)` after [`host_ip`] mapping. Random ports (`-p 80`), port
/// ranges, SCTP, and containers in the host's or another container's network namespace are
/// skipped.
pub fn wanted_bindings(inspect: &serde_json::Value, all_interfaces: bool) -> Vec<(String, u16, String)> {
    let mut out: Vec<(String, u16, String)> = Vec::new();
    let host_config = inspect.get("HostConfig");
    let mode = host_config.and_then(|h| h.get("NetworkMode")).and_then(|m| m.as_str()).unwrap_or("");
    if mode == "host" || mode == "none" || mode.starts_with("container:") {
        return out;
    }
    let Some(bindings) = host_config.and_then(|h| h.get("PortBindings")).and_then(|b| b.as_object()) else {
        return out;
    };
    for (port, list) in bindings {
        let Some(protocol) = protocol_of(port) else { continue };
        for b in list.as_array().map(Vec::as_slice).unwrap_or_default() {
            let Some(host_port) = b
                .get("HostPort")
                .and_then(|v| v.as_str())
                .and_then(|v| v.trim().parse::<u16>().ok())
                .filter(|p| *p != 0)
            else {
                continue;
            };
            let ip = host_ip(b.get("HostIp").and_then(|v| v.as_str()).unwrap_or(""), all_interfaces).to_string();
            let binding = (ip, host_port, protocol.to_string());
            if !out.contains(&binding) {
                out.push(binding);
            }
        }
    }
    out
}

/// Why a host TCP port cannot be published, or `None` if it is free. Something accepting
/// connections there counts as taken even when a bind would succeed (macOS lets a specific
/// address be bound over another program's wildcard listener, which would steal its loopback
/// traffic); then the bind itself is tried.
pub fn port_unavailable(ip: &str, port: u16) -> Option<String> {
    let probe_ip: IpAddr = match ip.parse::<IpAddr>() {
        Ok(a) if a.is_unspecified() => IpAddr::from([127, 0, 0, 1]),
        Ok(a) => a,
        Err(_) => return Some(format!("invalid host address {ip:?}")),
    };
    if TcpStream::connect_timeout(&SocketAddr::new(probe_ip, port), Duration::from_millis(300)).is_ok() {
        return Some("port is already allocated".into());
    }
    match TcpListener::bind((ip, port)) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Some("port is already allocated".into()),
        Err(e) => Some(e.to_string()),
    }
}

/// Why a host UDP port cannot be published, or `None` if it is free.
pub fn udp_port_unavailable(ip: &str, port: u16) -> Option<String> {
    if ip.parse::<IpAddr>().is_err() {
        return Some(format!("invalid host address {ip:?}"));
    }
    match UdpSocket::bind((ip, port)) {
        Ok(_) => None,
        Err(e) if e.kind() == std::io::ErrorKind::AddrInUse => Some("port is already allocated".into()),
        Err(e) => Some(e.to_string()),
    }
}

/// [`port_unavailable`] or [`udp_port_unavailable`] by protocol.
fn unavailable(ip: &str, port: u16, protocol: &str) -> Option<String> {
    if protocol == "udp" { udp_port_unavailable(ip, port) } else { port_unavailable(ip, port) }
}

/// Docker's wording for a port that cannot be published.
fn bind_error(container: &str, ip: &str, port: u16, why: &str) -> String {
    let addr = (ip, port).to_socket_addrs().ok().and_then(|mut a| a.next()).map(|a| a.to_string());
    let addr = addr.unwrap_or_else(|| format!("{ip}:{port}"));
    format!(
        "driver failed programming external connectivity on endpoint {container}: Bind for {addr} failed: {why} \
         (the host port is in use outside the CodeCraft engine)"
    )
}

/// Before `POST /containers/{id}/start`: `Err(message)` if one of the container's host ports
/// is taken on the host by something other than this engine. Problems talking to dockerd are
/// not this check's business (`Ok`, dockerd answers the start itself).
pub fn check_start(engine: &Arc<Engine>, container: &str) -> Result<(), String> {
    let Ok(resp) = engine.docker_request("GET", &format!("/containers/{container}/json")) else { return Ok(()) };
    if resp.head.status != 200 {
        return Ok(());
    }
    let Ok(inspect) = serde_json::from_slice::<serde_json::Value>(&resp.body) else { return Ok(()) };
    if inspect.pointer("/State/Running").and_then(|v| v.as_bool()) == Some(true) {
        return Ok(());
    }
    let name = inspect.get("Name").and_then(|n| n.as_str()).unwrap_or(container).trim_start_matches('/').to_string();
    let wanted = wanted_bindings(&inspect, engine.config.publish_on_all_interfaces);
    let ours: BTreeSet<(String, u16, String)> = lock(&engine.forwards).keys().cloned().collect();
    for (ip, port, protocol) in wanted {
        // Already forwarded by us (another container of this engine): dockerd decides.
        if ours.contains(&(ip.clone(), port, protocol.clone())) {
            continue;
        }
        if let Some(why) = unavailable(&ip, port, &protocol) {
            let message = bind_error(&name, &ip, port, &why);
            log!("refused to start {name}: {message}");
            return Err(message);
        }
    }
    Ok(())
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
            let Some(protocol) = p.get("Type").and_then(|t| t.as_str()).filter(|t| matches!(*t, "tcp" | "udp")) else {
                continue;
            };
            let Some(public) = p.get("PublicPort").and_then(|v| v.as_u64()).and_then(|v| u16::try_from(v).ok()) else {
                continue;
            };
            if public == 0 {
                continue;
            }
            let ip = p.get("IP").and_then(|v| v.as_str()).unwrap_or("");
            out.insert(PortForward {
                host_ip: host_ip(ip, all_interfaces).to_string(),
                host_port: public,
                protocol: protocol.into(),
                container: name.clone(),
            });
        }
    }
    // One listener per (ip, port, protocol) even if several entries (v4 + v6) map to it.
    let mut seen = BTreeSet::new();
    let out = out.into_iter().filter(|f| seen.insert(forward_key(f))).collect();
    (running, out)
}

/// The key of a forward in `Engine::forwards`.
fn forward_key(f: &PortForward) -> (String, u16, String) {
    (f.host_ip.clone(), f.host_port, f.protocol.clone())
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
    let want_keys: BTreeSet<(String, u16, String)> = want.iter().map(forward_key).collect();
    let stale: Vec<(String, u16, String)> = forwards.keys().filter(|k| !want_keys.contains(*k)).cloned().collect();
    for key in stale {
        if let Some(f) = forwards.remove(&key) {
            f.close();
            log!("unpublished {}:{}/{}", key.0, key.1, key.2);
        }
    }
    let mut failed: Vec<(String, String)> = Vec::new();
    for f in want {
        let key = forward_key(&f);
        if forwards.contains_key(&key) {
            continue;
        }
        let opened = match unavailable(&f.host_ip, f.host_port, &f.protocol) {
            Some(why) => Err(why),
            None => Forwarder::open(Arc::clone(engine), f.clone()).map_err(|e| e.to_string()),
        };
        match opened {
            Ok(fw) => {
                log!("published {}:{}/{} -> {}", f.host_ip, f.host_port, f.protocol, f.container);
                forwards.insert(key, fw);
            }
            Err(why) => {
                if lock(&engine.clash_stops).contains(&f.container) {
                    continue;
                }
                let message = bind_error(&f.container, &f.host_ip, f.host_port, &why);
                log!("cannot publish {}:{} for {}: {why}; stopping it", f.host_ip, f.host_port, f.container);
                if !failed.iter().any(|(c, _)| *c == f.container) {
                    failed.push((f.container.clone(), message));
                }
            }
        }
    }
    drop(forwards);
    // A container whose port goes to another program must not look healthy: stop it, as
    // Docker would have refused to start it, and say why in the engine status.
    for (container, message) in failed {
        if !lock(&engine.clash_stops).insert(container.clone()) {
            continue;
        }
        engine.set_last_error(format!("stopped container {container}: {message}"));
        let (e2, c2) = (Arc::clone(engine), container.clone());
        let spawned = thread::Builder::new().name("port-clash".into()).spawn(move || {
            if let Err(e) = e2.docker_request("POST", &format!("/containers/{c2}/stop?t=2")) {
                log!("cannot stop {c2}: {e}");
            }
            lock(&e2.clash_stops).remove(&c2);
        });
        if spawned.is_err() {
            lock(&engine.clash_stops).remove(&container);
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
        if info.protocol == "udp" {
            return Self::open_udp(engine, info);
        }
        let stop = Arc::new(AtomicBool::new(false));
        let mut listeners = vec![TcpListener::bind((info.host_ip.as_str(), info.host_port))?];
        // Browsers try ::1 first for "localhost"; listen there too when we can.
        if info.host_ip == "127.0.0.1"
            && let Ok(l6) = TcpListener::bind(("::1", info.host_port))
        {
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
                    let _ =
                        thread::Builder::new().name(format!("fwd-{port}")).spawn(move || forward(engine, conn, port));
                }
            })?;
        }
        Ok(Self { info, stop, addrs })
    }

    /// UDP: a socket per address; each host peer gets its own association with the guest.
    fn open_udp(engine: Arc<Engine>, info: PortForward) -> std::io::Result<Self> {
        let stop = Arc::new(AtomicBool::new(false));
        let mut sockets = vec![UdpSocket::bind((info.host_ip.as_str(), info.host_port))?];
        if info.host_ip == "127.0.0.1"
            && let Ok(s6) = UdpSocket::bind(("::1", info.host_port))
        {
            sockets.push(s6);
        }
        let port = info.host_port;
        for socket in sockets {
            let (stop, engine) = (Arc::clone(&stop), Arc::clone(&engine));
            thread::Builder::new().name(format!("udp-{port}")).spawn(move || {
                let connect = || {
                    let _guard = engine.activity();
                    engine.agent_connect(Target::Udp(format!("127.0.0.1:{port}")))
                };
                if let Err(e) = udp::serve_host(socket, connect, stop, udp::SESSION_IDLE) {
                    log!("udp port {port}: {e}");
                }
            })?;
        }
        Ok(Self { info, stop, addrs: Vec::new() })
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
                && engine.state() == VmState::Running
            {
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
        let got: Vec<(String, u16, String, String)> =
            fwd.into_iter().map(|f| (f.host_ip, f.host_port, f.protocol, f.container)).collect();
        let f =
            |port: u16, protocol: &str, c: &str| ("127.0.0.1".to_string(), port, protocol.to_string(), c.to_string());
        assert_eq!(got, vec![f(5353, "udp", "web"), f(8080, "tcp", "web"), f(15432, "tcp", "db")]);
    }

    #[test]
    fn all_interfaces_mode_keeps_explicit_loopback() {
        let (_, fwd) = desired(&containers(), true);
        let got: Vec<(String, u16)> = fwd.into_iter().map(|f| (f.host_ip, f.host_port)).collect();
        assert_eq!(got, vec![("0.0.0.0".into(), 5353), ("0.0.0.0".into(), 8080), ("127.0.0.1".into(), 15432)]);
    }

    #[test]
    fn wanted_bindings_from_inspect() {
        let inspect = serde_json::json!({
            "Name": "/web",
            "HostConfig": {
                "NetworkMode": "bridge",
                "PortBindings": {
                    "80/tcp": [{"HostIp": "", "HostPort": "8080"}, {"HostIp": "::", "HostPort": "8080"}],
                    "443/tcp": [{"HostIp": "127.0.0.1", "HostPort": "8443"}],
                    "53/udp": [{"HostIp": "", "HostPort": "5353"}],
                    "81/tcp": [{"HostIp": "", "HostPort": ""}],
                    "82/tcp": [{"HostIp": "", "HostPort": "9000-9010"}],
                    "83/tcp": [{"HostIp": "10.0.0.5", "HostPort": "83"}],
                    "84/tcp": null
                }
            }
        });
        let got = wanted_bindings(&inspect, false);
        let b = |ip: &str, port: u16, protocol: &str| (ip.to_string(), port, protocol.to_string());
        assert_eq!(
            got,
            vec![
                b("127.0.0.1", 8443, "tcp"),
                b("127.0.0.1", 5353, "udp"),
                b("127.0.0.1", 8080, "tcp"),
                b("10.0.0.5", 83, "tcp")
            ]
        );
        let all = wanted_bindings(&inspect, true);
        assert!(all.contains(&b("0.0.0.0", 8080, "tcp")));
        assert!(all.contains(&b("0.0.0.0", 5353, "udp")));
        // SCTP is not forwarded.
        let sctp = serde_json::json!({"HostConfig": {"PortBindings": {"9/sctp": [{"HostPort": "9"}]}}});
        assert!(wanted_bindings(&sctp, false).is_empty());
        for mode in ["host", "none", "container:abc"] {
            let mut i = inspect.clone();
            i["HostConfig"]["NetworkMode"] = serde_json::json!(mode);
            assert!(wanted_bindings(&i, false).is_empty(), "{mode}");
        }
        assert!(wanted_bindings(&serde_json::json!({"HostConfig": 3}), false).is_empty());
        assert!(wanted_bindings(&serde_json::json!([]), false).is_empty());
    }

    #[test]
    fn a_port_held_by_another_listener_is_unavailable() {
        let held = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        assert_eq!(port_unavailable("127.0.0.1", port).as_deref(), Some("port is already allocated"));
        // All-interfaces publishing collides with a loopback listener too.
        assert_eq!(port_unavailable("0.0.0.0", port).as_deref(), Some("port is already allocated"));
        drop(held);
        assert_eq!(port_unavailable("127.0.0.1", port), None);
        assert!(port_unavailable("not-an-ip", port).is_some());
    }

    #[test]
    fn a_udp_port_held_by_another_socket_is_unavailable() {
        let held = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = held.local_addr().unwrap().port();
        assert_eq!(udp_port_unavailable("127.0.0.1", port).as_deref(), Some("port is already allocated"));
        assert_eq!(unavailable("127.0.0.1", port, "udp").as_deref(), Some("port is already allocated"));
        drop(held);
        assert_eq!(udp_port_unavailable("127.0.0.1", port), None);
        assert!(udp_port_unavailable("nope", port).is_some());
        // The same number over TCP is a different port.
        let tcp = TcpListener::bind("127.0.0.1:0").unwrap();
        let tcp_port = tcp.local_addr().unwrap().port();
        if UdpSocket::bind(("127.0.0.1", tcp_port)).is_ok() {
            assert_eq!(unavailable("127.0.0.1", tcp_port, "udp"), None);
        }
    }

    #[test]
    fn protocols_of_port_specs() {
        assert_eq!(protocol_of("80/tcp"), Some("tcp"));
        assert_eq!(protocol_of("80"), Some("tcp"));
        assert_eq!(protocol_of("53/udp"), Some("udp"));
        assert_eq!(protocol_of("9/sctp"), None);
    }

    #[test]
    fn a_wildcard_listener_blocks_a_loopback_publish() {
        // Another program on *:port: binding 127.0.0.1:port may succeed on macOS, but the port
        // is not free (Docker on Linux would refuse it).
        let Ok(held) = TcpListener::bind("0.0.0.0:0") else { return };
        let port = held.local_addr().unwrap().port();
        assert_eq!(port_unavailable("127.0.0.1", port).as_deref(), Some("port is already allocated"));
    }

    #[test]
    fn bind_errors_read_like_docker() {
        let m = bind_error("web", "127.0.0.1", 18089, "port is already allocated");
        assert!(m.starts_with("driver failed programming external connectivity on endpoint web: "), "{m}");
        assert!(m.contains("Bind for 127.0.0.1:18089 failed: port is already allocated"), "{m}");
        let v6 = bind_error("web", "::1", 80, "x");
        assert!(v6.contains("Bind for [::1]:80 failed"), "{v6}");
    }

    #[test]
    fn host_ip_mapping() {
        assert_eq!(host_ip("", false), "127.0.0.1");
        assert_eq!(host_ip("::", true), "0.0.0.0");
        assert_eq!(host_ip("::1", true), "127.0.0.1");
        assert_eq!(host_ip("192.168.1.2", false), "192.168.1.2");
    }

    #[test]
    fn garbage_lists_are_ignored() {
        assert_eq!(desired(&serde_json::json!({"not": "a list"}), false).0, 0);
        assert_eq!(desired(&serde_json::json!([1, "x", {"State": "running"}]), false).0, 1);
    }
}
