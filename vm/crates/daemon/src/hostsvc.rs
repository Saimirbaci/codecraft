//! Host services for the guest, on `run/host.sock` (the guest reaches it as vsock port
//! [`HOST_PORT`](codecraft_engine_proto::wire::HOST_PORT)):
//! - `connect tcp`: outbound TCP of the guest and its containers. The gateway address
//!   (`host.docker.internal`) maps to the host's loopback.
//! - `connect udp`: one outbound UDP flow of the guest or a container (the guest side is
//!   [`codecraft_engine_proto::udp_egress`]): datagrams go out of a host socket connected to the
//!   destination, replies come back as frames. Same address mapping and policy as TCP.
//! - `dns`: A queries resolved with the host's resolver (`getaddrinfo`: VPN split DNS,
//!   `/etc/hosts`, mDNS all work like for host apps), AAAA answered empty (IPv4-only uplink),
//!   anything else forwarded to the host's upstream nameservers.

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4, TcpStream, ToSocketAddrs, UdpSocket};
use std::os::unix::net::{UnixListener, UnixStream};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use codecraft_engine_proto::dns::{self, DnsError};
use codecraft_engine_proto::splice::splice;
use codecraft_engine_proto::udp;
use codecraft_engine_proto::wire::{self, GATEWAY_IP, Request, Response, Target};

use crate::engine::Engine;
use crate::log;

/// Outbound UDP flows served at once (the guest keeps at most 1024; this guards the host if a
/// guest misbehaves).
pub const MAX_UDP_FLOWS: usize = 2048;
/// Socket buffers of an outbound UDP flow: room for a 64 KiB datagram and a burst behind it.
const UDP_SOCKET_BUFFER: usize = 256 * 1024;

/// Names that resolve to the host.
const HOST_NAMES: &[&str] = &["host.docker.internal", "gateway.docker.internal", "host.codecraft.internal"];

/// Binds `run/host.sock` and serves it on a background thread.
pub fn start(engine: Arc<Engine>) -> io::Result<()> {
    let path = engine.paths.host_sock();
    let _ = std::fs::remove_file(&path);
    let listener = UnixListener::bind(&path)?;
    let policy = Arc::new(Policy {
        upstreams: upstream_nameservers(&std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default()),
        egress: engine.config.network_egress,
        host_loopback: engine.config.host_loopback_access,
        udp_flows: AtomicUsize::new(0),
    });
    thread::Builder::new().name("host-services".into()).spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let policy = Arc::clone(&policy);
            let _ = thread::Builder::new().name("host-svc".into()).spawn(move || handle(conn, &policy));
        }
    })?;
    Ok(())
}

/// What the guest may reach.
pub struct Policy {
    pub upstreams: Vec<SocketAddr>,
    /// Outbound network (TCP and DNS for non-host names).
    pub egress: bool,
    /// The host's loopback through the gateway address.
    pub host_loopback: bool,
    /// Outbound UDP flows open now.
    pub udp_flows: AtomicUsize,
}

impl Policy {
    /// Whether a mapped destination is allowed.
    pub fn allows(&self, dst: &SocketAddr) -> bool {
        if dst.ip().is_loopback() { self.host_loopback } else { self.egress }
    }
}

fn handle(mut conn: UnixStream, policy: &Policy) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
    let req: Request = match wire::read_json(&mut conn) {
        Ok(r) => r,
        Err(_) => return,
    };
    let _ = conn.set_read_timeout(None);
    match req {
        Request::Connect { target: Target::Tcp(addr) } => match connect_out(&addr, policy) {
            Ok(tcp) => {
                if wire::write_json(&mut conn, &Response::ok()).is_ok() {
                    let _ = splice(tcp, conn);
                }
            }
            Err(e) => {
                let _ = wire::write_json(&mut conn, &Response::err(format!("{addr}: {e}")));
            }
        },
        Request::Connect { target: Target::Udp(addr) } => {
            let Some(_slot) = FlowSlot::take(&policy.udp_flows) else {
                let _ = wire::write_json(&mut conn, &Response::err(format!("{addr}: too many UDP flows")));
                return;
            };
            match udp_out(&addr, policy) {
                Ok(socket) => {
                    if wire::write_json(&mut conn, &Response::ok()).is_ok() {
                        let _ = udp::relay_connected(conn, socket);
                    }
                }
                Err(e) => {
                    let _ = wire::write_json(&mut conn, &Response::err(format!("{addr}: {e}")));
                }
            }
        }
        Request::Dns { query } => {
            let answer = wire::hex_decode(&query)
                .and_then(|q| {
                    if policy.egress {
                        resolve(&q, system_lookup, |p| forward_upstream(p, &policy.upstreams))
                    } else {
                        resolve_offline(&q)
                    }
                })
                .map(|a| Response::ok_with(serde_json::json!({ "answer": wire::hex_encode(&a) })))
                .unwrap_or_else(|| Response::err("unanswerable query"));
            let _ = wire::write_json(&mut conn, &answer);
        }
        Request::Ping => {
            let _ = wire::write_json(&mut conn, &Response::ok());
        }
        other => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("unsupported host request {other:?}")));
        }
    }
}

/// Where a guest TCP destination goes on the host.
pub fn map_destination(addr: &str) -> io::Result<SocketAddr> {
    let sa: SocketAddrV4 = addr.parse().map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "bad address"))?;
    let gateway: Ipv4Addr = GATEWAY_IP.parse().map_err(|_| io::Error::other("bad gateway"))?;
    if *sa.ip() == gateway {
        return Ok(SocketAddr::from((Ipv4Addr::LOCALHOST, sa.port())));
    }
    Ok(SocketAddr::V4(sa))
}

fn connect_out(addr: &str, policy: &Policy) -> io::Result<TcpStream> {
    let dst = map_destination(addr)?;
    if !policy.allows(&dst) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "blocked by the engine's network policy"));
    }
    let s = TcpStream::connect_timeout(&dst, Duration::from_secs(15))?;
    let _ = s.set_nodelay(true);
    Ok(s)
}

/// A UDP socket connected to the mapped destination, if the policy allows it.
pub fn udp_out(addr: &str, policy: &Policy) -> io::Result<UdpSocket> {
    let dst = map_destination(addr)?;
    if !policy.allows(&dst) {
        return Err(io::Error::new(io::ErrorKind::PermissionDenied, "blocked by the engine's network policy"));
    }
    let socket = UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
    if let Err(e) = crate::sys::set_socket_buffers(&socket, UDP_SOCKET_BUFFER) {
        log!("udp egress: cannot raise socket buffers: {e}");
    }
    socket.connect(dst)?;
    Ok(socket)
}

/// One of [`MAX_UDP_FLOWS`]; given back on drop.
struct FlowSlot<'a>(&'a AtomicUsize);

impl<'a> FlowSlot<'a> {
    fn take(count: &'a AtomicUsize) -> Option<Self> {
        let mut n = count.load(Ordering::SeqCst);
        loop {
            if n >= MAX_UDP_FLOWS {
                return None;
            }
            match count.compare_exchange(n, n + 1, Ordering::SeqCst, Ordering::SeqCst) {
                Ok(_) => return Some(Self(count)),
                Err(current) => n = current,
            }
        }
    }
}

impl Drop for FlowSlot<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn system_lookup(name: &str) -> io::Result<Vec<Ipv4Addr>> {
    let addrs = (name, 0u16).to_socket_addrs()?;
    let mut v4: Vec<Ipv4Addr> = addrs
        .filter_map(|a| match a.ip() {
            IpAddr::V4(ip) => Some(ip),
            IpAddr::V6(_) => None,
        })
        .collect();
    v4.dedup();
    Ok(v4)
}

/// Answers one DNS query. `None` if the packet cannot even get an error response.
pub fn resolve(
    packet: &[u8],
    lookup: impl Fn(&str) -> io::Result<Vec<Ipv4Addr>>,
    forward: impl Fn(&[u8]) -> Option<Vec<u8>>,
) -> Option<Vec<u8>> {
    let q = match dns::parse_query(packet) {
        Ok(q) => q,
        Err(DnsError::TooShort) => return None,
        Err(DnsError::Unsupported { rcode, .. }) => return dns::error_for_packet(packet, rcode),
    };
    if q.qclass != dns::CLASS_IN {
        return Some(forward(packet).unwrap_or_else(|| dns::error_for(&q, dns::RCODE_SERVFAIL)));
    }
    if HOST_NAMES.contains(&q.name.as_str()) {
        let gw: Ipv4Addr = GATEWAY_IP.parse().unwrap_or(Ipv4Addr::LOCALHOST);
        return Some(dns::answer_a(&q, &[gw], 60));
    }
    match q.qtype {
        dns::TYPE_A => Some(match lookup(&q.name) {
            Ok(ips) => dns::answer_a(&q, &ips, 30),
            Err(_) => dns::error_for(&q, dns::RCODE_NXDOMAIN),
        }),
        dns::TYPE_AAAA => Some(dns::answer_a(&q, &[], 30)),
        _ => Some(forward(packet).unwrap_or_else(|| dns::error_for(&q, dns::RCODE_SERVFAIL))),
    }
}

/// DNS without egress: only the host names resolve; everything else is refused.
pub fn resolve_offline(packet: &[u8]) -> Option<Vec<u8>> {
    resolve(
        packet,
        |_| Err(io::Error::new(io::ErrorKind::PermissionDenied, "offline")),
        |p| dns::parse_query(p).ok().map(|q| dns::error_for(&q, dns::RCODE_REFUSED)),
    )
}

/// Nameservers from a resolv.conf, with public fallbacks.
pub fn upstream_nameservers(resolv_conf: &str) -> Vec<SocketAddr> {
    let mut out: Vec<SocketAddr> = resolv_conf
        .lines()
        .filter_map(|l| l.trim().strip_prefix("nameserver"))
        .filter_map(|ip| ip.trim().parse::<IpAddr>().ok())
        .map(|ip| SocketAddr::new(ip, 53))
        .collect();
    for fallback in [Ipv4Addr::new(1, 1, 1, 1), Ipv4Addr::new(8, 8, 8, 8)] {
        let sa = SocketAddr::from((fallback, 53));
        if !out.contains(&sa) {
            out.push(sa);
        }
    }
    out
}

fn forward_upstream(packet: &[u8], upstreams: &[SocketAddr]) -> Option<Vec<u8>> {
    for server in upstreams {
        let bind: SocketAddr = if server.is_ipv4() { ([0, 0, 0, 0], 0).into() } else { ([0u16; 8], 0).into() };
        let Ok(sock) = UdpSocket::bind(bind) else { continue };
        let _ = sock.set_read_timeout(Some(Duration::from_secs(3)));
        if sock.send_to(packet, server).is_err() {
            continue;
        }
        let mut buf = vec![0u8; 4096];
        if let Ok((n, from)) = sock.recv_from(&mut buf)
            && from == *server
        {
            buf.truncate(n);
            return Some(buf);
        }
    }
    log!("dns: no upstream answered");
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_lookup(name: &str) -> io::Result<Vec<Ipv4Addr>> {
        match name {
            "example.com" => Ok(vec![Ipv4Addr::new(93, 184, 215, 14)]),
            _ => Err(io::Error::other("nx")),
        }
    }

    #[test]
    fn a_queries_use_the_host_resolver() {
        let q = dns::build_query(1, "example.com", dns::TYPE_A);
        let r = resolve(&q, fake_lookup, |_| None).unwrap();
        assert_eq!(dns::a_records(&r), vec![Ipv4Addr::new(93, 184, 215, 14)]);
        let q = dns::build_query(2, "nope.invalid", dns::TYPE_A);
        assert_eq!(dns::rcode_of(&resolve(&q, fake_lookup, |_| None).unwrap()), Some(dns::RCODE_NXDOMAIN));
    }

    #[test]
    fn host_names_resolve_to_the_gateway() {
        let q = dns::build_query(3, "host.docker.internal", dns::TYPE_A);
        let r = resolve(&q, fake_lookup, |_| None).unwrap();
        assert_eq!(dns::a_records(&r), vec![Ipv4Addr::new(10, 200, 0, 1)]);
    }

    #[test]
    fn aaaa_is_empty_and_other_types_are_forwarded() {
        let q = dns::build_query(4, "example.com", dns::TYPE_AAAA);
        let r = resolve(&q, fake_lookup, |_| panic!("not forwarded")).unwrap();
        assert_eq!(dns::rcode_of(&r), Some(dns::RCODE_NOERROR));
        assert!(dns::a_records(&r).is_empty());
        let mx = dns::build_query(5, "example.com", 15);
        assert_eq!(resolve(&mx, fake_lookup, |p| Some(p.to_vec())).unwrap(), mx);
        assert_eq!(dns::rcode_of(&resolve(&mx, fake_lookup, |_| None).unwrap()), Some(dns::RCODE_SERVFAIL));
    }

    #[test]
    fn garbage_gets_an_error_or_nothing() {
        assert_eq!(resolve(&[1, 2], fake_lookup, |_| None), None);
        let mut p = dns::build_query(6, "a", dns::TYPE_A);
        p[2] |= 0x80; // a response, not a query
        assert_eq!(dns::rcode_of(&resolve(&p, fake_lookup, |_| None).unwrap()), Some(dns::RCODE_FORMERR));
    }

    #[test]
    fn gateway_maps_to_host_loopback() {
        assert_eq!(map_destination("10.200.0.1:5432").unwrap(), "127.0.0.1:5432".parse().unwrap());
        assert_eq!(map_destination("1.2.3.4:443").unwrap(), "1.2.3.4:443".parse().unwrap());
        assert!(map_destination("[::1]:80").is_err());
        assert!(map_destination("nonsense").is_err());
    }

    #[test]
    fn offline_policy_blocks_egress_but_keeps_host_names() {
        let p = Policy { upstreams: vec![], egress: false, host_loopback: true, udp_flows: AtomicUsize::new(0) };
        assert!(p.allows(&"127.0.0.1:80".parse().unwrap()));
        assert!(!p.allows(&"1.2.3.4:443".parse().unwrap()));
        let closed = Policy { upstreams: vec![], egress: true, host_loopback: false, udp_flows: AtomicUsize::new(0) };
        assert!(!closed.allows(&map_destination("10.200.0.1:5432").unwrap()));
        assert!(closed.allows(&"1.2.3.4:443".parse().unwrap()));
        let q = dns::build_query(1, "host.docker.internal", dns::TYPE_A);
        assert_eq!(dns::a_records(&resolve_offline(&q).unwrap()), vec![Ipv4Addr::new(10, 200, 0, 1)]);
        let q = dns::build_query(2, "example.com", dns::TYPE_A);
        assert_eq!(dns::rcode_of(&resolve_offline(&q).unwrap()), Some(dns::RCODE_NXDOMAIN));
        let mx = dns::build_query(3, "example.com", 15);
        assert_eq!(dns::rcode_of(&resolve_offline(&mx).unwrap()), Some(dns::RCODE_REFUSED));
    }

    #[test]
    fn udp_flows_follow_the_policy_and_relay_datagrams() {
        use codecraft_engine_proto::wire::FrameKind;
        let offline = Policy { upstreams: vec![], egress: false, host_loopback: false, udp_flows: AtomicUsize::new(0) };
        let e = udp_out("1.2.3.4:53", &offline).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(udp_out("10.200.0.1:53", &offline).unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        assert!(udp_out("nonsense", &offline).is_err());

        // A host service on loopback, reached through the gateway address.
        let echo = UdpSocket::bind("127.0.0.1:0").unwrap();
        let port = echo.local_addr().unwrap().port();
        thread::spawn(move || {
            let mut buf = [0u8; 1500];
            while let Ok((n, from)) = echo.recv_from(&mut buf) {
                let _ = echo.send_to(&buf[..n], from);
            }
        });
        let open = Policy { upstreams: vec![], egress: false, host_loopback: true, udp_flows: AtomicUsize::new(0) };
        let socket = udp_out(&format!("10.200.0.1:{port}"), &open).unwrap();
        let (mut guest, host) = UnixStream::pair().unwrap();
        let relay = thread::spawn(move || udp::relay_connected(host, socket));
        wire::write_frame(&mut guest, FrameKind::Data, b"ping").unwrap();
        let mut payload = Vec::new();
        assert_eq!(wire::read_frame(&mut guest, &mut payload).unwrap(), Some(FrameKind::Data));
        assert_eq!(payload, b"ping");
        drop(guest);
        assert_eq!(relay.join().unwrap().unwrap(), (1, 1));
    }

    #[test]
    fn udp_flow_slots_are_bounded() {
        let count = AtomicUsize::new(MAX_UDP_FLOWS - 1);
        let slot = FlowSlot::take(&count).unwrap();
        assert!(FlowSlot::take(&count).is_none());
        drop(slot);
        assert_eq!(count.load(Ordering::SeqCst), MAX_UDP_FLOWS - 1);
        assert!(FlowSlot::take(&count).is_some());
    }

    #[test]
    fn nameserver_list() {
        let ns = upstream_nameservers("nameserver 192.168.1.1\nnameserver ::1\n# c\nnameserver 1.1.1.1\n");
        assert_eq!(ns.first(), Some(&"192.168.1.1:53".parse().unwrap()));
        assert!(ns.contains(&"[::1]:53".parse().unwrap()));
        assert_eq!(ns.iter().filter(|s| **s == "1.1.1.1:53".parse::<SocketAddr>().unwrap()).count(), 1);
        assert!(ns.contains(&"8.8.8.8:53".parse().unwrap()));
    }
}
