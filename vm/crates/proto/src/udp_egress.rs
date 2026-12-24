//! Outbound UDP for the guest and its containers.
//!
//! The VM has no network device, so the guest's uplink `cc0` is a TUN device owned by the agent.
//! Outbound TCP never reaches it (nftables redirects TCP to the agent's transparent proxy first);
//! UDP datagrams that the guest kernel routes to the uplink (after Docker's masquerade, so their
//! source is the guest's own address) are read by the agent as IPv4 packets and handed to
//! [`UdpEgress::handle_packet`].
//!
//! Each flow (source address and port, destination address and port) gets its own framed vsock
//! connection to the host daemon, opened with `connect udp <dst>` like a published UDP port in the
//! other direction ([`crate::udp`]): every `Data` frame is exactly one datagram, both ways. The
//! daemon sends the datagrams from a host UDP socket connected to the destination and returns its
//! replies; the agent writes each reply back into the TUN device as an IPv4 packet from the
//! destination to the flow's source, where conntrack undoes the masquerade and the kernel delivers
//! it to the container.
//!
//! Limits: at most [`Limits::max_flows`] flows (the least recently used one is closed to make
//! room); a flow that saw no datagram for [`Limits::idle`] (one-shot request/response, like DNS)
//! or [`Limits::idle_stream`] (traffic both ways, like a VPN tunnel) is closed. A destination the
//! host refuses (policy: `network_egress: false`, host loopback access off) gets an ICMP
//! "administratively prohibited" for each datagram for [`Limits::refused_for`], so applications
//! fail fast instead of waiting for a timeout.

use std::collections::HashMap;
use std::io::{self, Write};
use std::net::{Ipv4Addr, Shutdown, SocketAddrV4};
use std::sync::atomic::{AtomicBool, AtomicU16, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::packet::{self, ICMP_ADMIN_PROHIBITED};
use crate::splice::Stream;
use crate::wire::{self, FrameKind};

/// Where reply packets go: the TUN device in the guest, a datagram socket in tests. One call is
/// one whole IPv4 packet.
pub trait PacketSink: Send + Sync + 'static {
    fn send_packet(&self, packet: &[u8]) -> io::Result<()>;
}

impl PacketSink for std::fs::File {
    fn send_packet(&self, packet: &[u8]) -> io::Result<()> {
        (&*self).write(packet).map(drop)
    }
}

#[cfg(unix)]
impl PacketSink for std::os::unix::net::UnixDatagram {
    fn send_packet(&self, packet: &[u8]) -> io::Result<()> {
        self.send(packet).map(drop)
    }
}

/// Bounds of the flow table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Limits {
    /// Flows open at once.
    pub max_flows: usize,
    /// Idle timeout of a flow that has not carried traffic both ways (DNS, NTP, probes).
    pub idle: Duration,
    /// Idle timeout of a flow with at least two datagrams each way (VPN tunnels, QUIC, games).
    pub idle_stream: Duration,
    /// How long a refused destination is answered locally with ICMP before asking the host again.
    pub refused_for: Duration,
}

impl Default for Limits {
    /// Like Linux conntrack's UDP timeouts (30 s, 120 s), a little longer for streams so a VPN
    /// keepalive of 25 s (WireGuard's usual) never loses its flow.
    fn default() -> Self {
        Self {
            max_flows: 1024,
            idle: Duration::from_secs(30),
            idle_stream: Duration::from_secs(180),
            refused_for: Duration::from_secs(5),
        }
    }
}

/// Counters since start.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Stats {
    /// Flows open now.
    pub flows: u64,
    pub flows_opened: u64,
    /// Flows the host refused (policy) or could not open.
    pub flows_refused: u64,
    /// Flows closed early to stay within [`Limits::max_flows`].
    pub flows_evicted: u64,
    pub datagrams_out: u64,
    pub datagrams_in: u64,
    /// Packets read from the uplink that were not forwardable UDP, or lost on a failing flow.
    pub dropped: u64,
}

#[derive(Default)]
struct Counters {
    opened: AtomicU64,
    refused: AtomicU64,
    evicted: AtomicU64,
    out: AtomicU64,
    inn: AtomicU64,
    dropped: AtomicU64,
}

fn bump(c: &AtomicU64) {
    c.fetch_add(1, Ordering::Relaxed);
}

type Key = (SocketAddrV4, SocketAddrV4);

struct Flow<S> {
    /// `None`: the host refused this destination until `refused_until` (ms since epoch).
    conn: Option<S>,
    refused_until: u64,
    /// Milliseconds since the epoch of the last datagram either way.
    last: Arc<AtomicU64>,
    sent: u64,
    received: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

impl<S: Stream> Flow<S> {
    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        if let Some(conn) = &self.conn {
            // Ends the host's relay and this flow's reply thread.
            let _ = conn.shutdown_stream(Shutdown::Both);
        }
    }

    fn idle_limit(&self, limits: &Limits) -> Duration {
        if self.sent >= 2 && self.received.load(Ordering::Relaxed) >= 2 { limits.idle_stream } else { limits.idle }
    }
}

/// The flow table. Shared between the thread reading the uplink ([`Self::handle_packet`]), a
/// sweeper ([`Self::sweep`], about once a second) and one reply thread per flow.
pub struct UdpEgress<S, C, P> {
    flows: Mutex<HashMap<Key, Flow<S>>>,
    connect: C,
    sink: Arc<P>,
    limits: Limits,
    epoch: Instant,
    ip_id: Arc<AtomicU16>,
    counters: Arc<Counters>,
}

impl<S, C, P> UdpEgress<S, C, P>
where
    S: Stream,
    C: Fn(SocketAddrV4) -> io::Result<S> + Send + Sync,
    P: PacketSink,
{
    /// `connect(dst)` opens a framed connection to the host that is past its `connect udp` request
    /// (an error means the host refused or cannot be reached); `sink` takes the reply packets.
    pub fn new(connect: C, sink: Arc<P>, limits: Limits) -> Self {
        Self {
            flows: Mutex::new(HashMap::new()),
            connect,
            sink,
            limits,
            epoch: Instant::now(),
            ip_id: Arc::new(AtomicU16::new(1)),
            counters: Arc::new(Counters::default()),
        }
    }

    fn now_ms(&self) -> u64 {
        u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX)
    }

    fn table(&self) -> MutexGuard<'_, HashMap<Key, Flow<S>>> {
        self.flows.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Handles one IPv4 packet read from the uplink: forwards a UDP datagram on its flow (opening
    /// the flow first), answers a refused destination with ICMP, drops anything else.
    pub fn handle_packet(&self, packet: &[u8]) {
        let Ok(d) = packet::parse_udp(packet) else {
            bump(&self.counters.dropped);
            return;
        };
        if !packet::is_forwardable(*d.dst.ip()) {
            bump(&self.counters.dropped);
            return;
        }
        let now = self.now_ms();
        let key = (d.src, d.dst);
        let mut flows = self.table();
        let stale =
            flows.get(&key).map(|f| f.closed.load(Ordering::SeqCst) || (f.conn.is_none() && now >= f.refused_until));
        if stale == Some(true)
            && let Some(f) = flows.remove(&key)
        {
            f.close();
        }
        if !flows.contains_key(&key) {
            if flows.len() >= self.limits.max_flows.max(1) {
                self.evict_one(&mut flows);
            }
            let flow = self.open(d.src, d.dst, now);
            flows.insert(key, flow);
        }
        let Some(flow) = flows.get_mut(&key) else { return };
        let Some(conn) = flow.conn.as_mut() else {
            drop(flows);
            self.refuse(packet, *d.dst.ip());
            return;
        };
        if wire::write_frame(conn, FrameKind::Data, d.payload).is_ok() {
            flow.sent = flow.sent.saturating_add(1);
            flow.last.fetch_max(now, Ordering::Relaxed);
            bump(&self.counters.out);
        } else {
            bump(&self.counters.dropped);
            if let Some(f) = flows.remove(&key) {
                f.close();
            }
        }
    }

    fn open(&self, src: SocketAddrV4, dst: SocketAddrV4, now: u64) -> Flow<S> {
        let last = Arc::new(AtomicU64::new(now));
        let received = Arc::new(AtomicU64::new(0));
        let closed = Arc::new(AtomicBool::new(false));
        let refused = |this: &Self| {
            bump(&this.counters.refused);
            let until = now.saturating_add(u64::try_from(this.limits.refused_for.as_millis()).unwrap_or(u64::MAX));
            Flow {
                conn: None,
                refused_until: until,
                last: Arc::clone(&last),
                sent: 0,
                received: Arc::clone(&received),
                closed: Arc::clone(&closed),
            }
        };
        let Ok(conn) = (self.connect)(dst) else { return refused(self) };
        let Ok(reader) = conn.try_clone_stream() else {
            let _ = conn.shutdown_stream(Shutdown::Both);
            return refused(self);
        };
        let replies = Replies {
            sink: Arc::clone(&self.sink),
            from: dst,
            to: src,
            epoch: self.epoch,
            last: Arc::clone(&last),
            received: Arc::clone(&received),
            closed: Arc::clone(&closed),
            ip_id: Arc::clone(&self.ip_id),
            counters: Arc::clone(&self.counters),
        };
        let spawned = thread::Builder::new()
            .name("udp-egress-flow".into())
            .stack_size(64 * 1024)
            .spawn(move || replies.run(reader));
        if spawned.is_err() {
            let _ = conn.shutdown_stream(Shutdown::Both);
            return refused(self);
        }
        bump(&self.counters.opened);
        Flow { conn: Some(conn), refused_until: 0, last, sent: 0, received, closed }
    }

    /// Closes the least recently used flow (refused and closed entries first).
    fn evict_one(&self, flows: &mut HashMap<Key, Flow<S>>) {
        let victim = flows
            .iter()
            .min_by_key(|(_, f)| (f.conn.is_some() && !f.closed.load(Ordering::SeqCst), f.last.load(Ordering::Relaxed)))
            .map(|(k, _)| *k);
        if let Some(f) = victim.and_then(|k| flows.remove(&k)) {
            if f.conn.is_some() && !f.closed.load(Ordering::SeqCst) {
                bump(&self.counters.evicted);
            }
            f.close();
        }
    }

    fn refuse(&self, packet: &[u8], from: Ipv4Addr) {
        let id = self.ip_id.fetch_add(1, Ordering::Relaxed);
        if let Some(icmp) = packet::build_icmp_unreachable(packet, from, ICMP_ADMIN_PROHIBITED, id) {
            let _ = self.sink.send_packet(&icmp);
        }
    }

    /// Closes flows that ended or went idle. Call about once a second.
    pub fn sweep(&self) {
        let now = self.now_ms();
        let limits = self.limits;
        self.table().retain(|_, f| {
            let keep = if f.conn.is_none() {
                now < f.refused_until
            } else {
                let idle = u64::try_from(f.idle_limit(&limits).as_millis()).unwrap_or(u64::MAX);
                !f.closed.load(Ordering::SeqCst) && now.saturating_sub(f.last.load(Ordering::Relaxed)) < idle
            };
            if !keep {
                f.close();
            }
            keep
        });
    }

    /// Closes every flow.
    pub fn close_all(&self) {
        for (_, f) in self.table().drain() {
            f.close();
        }
    }

    pub fn stats(&self) -> Stats {
        let c = &self.counters;
        let flows = self.table().values().filter(|f| f.conn.is_some()).count();
        Stats {
            flows: u64::try_from(flows).unwrap_or(u64::MAX),
            flows_opened: c.opened.load(Ordering::Relaxed),
            flows_refused: c.refused.load(Ordering::Relaxed),
            flows_evicted: c.evicted.load(Ordering::Relaxed),
            datagrams_out: c.out.load(Ordering::Relaxed),
            datagrams_in: c.inn.load(Ordering::Relaxed),
            dropped: c.dropped.load(Ordering::Relaxed),
        }
    }
}

/// A flow's reply direction: frames from the host become packets into the sink.
struct Replies<P> {
    sink: Arc<P>,
    from: SocketAddrV4,
    to: SocketAddrV4,
    epoch: Instant,
    last: Arc<AtomicU64>,
    received: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
    ip_id: Arc<AtomicU16>,
    counters: Arc<Counters>,
}

impl<P: PacketSink> Replies<P> {
    fn run<S: Stream>(self, mut reader: S) {
        let mut payload = Vec::new();
        loop {
            match wire::read_frame(&mut reader, &mut payload) {
                Ok(Some(FrameKind::Data)) => {
                    let id = self.ip_id.fetch_add(1, Ordering::Relaxed);
                    match packet::build_udp(self.from, self.to, &payload, id) {
                        Some(p) if self.sink.send_packet(&p).is_ok() => {
                            self.received.fetch_add(1, Ordering::Relaxed);
                            let now = u64::try_from(self.epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
                            self.last.fetch_max(now, Ordering::Relaxed);
                            bump(&self.counters.inn);
                        }
                        _ => bump(&self.counters.dropped),
                    }
                }
                Ok(Some(FrameKind::Eof)) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        self.closed.store(true, Ordering::SeqCst);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use crate::packet::{ICMP_UNREACHABLE, PROTO_ICMP, build_udp, parse_udp};
    use crate::udp::relay_connected;
    use std::net::UdpSocket;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;
    use std::sync::mpsc;

    /// The "TUN device": packets the agent writes arrive on the receiver. (A datagram socket pair
    /// would do on Linux, but macOS caps local datagrams at 2 KiB.)
    struct ChanSink(Mutex<mpsc::Sender<Vec<u8>>>);

    impl PacketSink for ChanSink {
        fn send_packet(&self, packet: &[u8]) -> io::Result<()> {
            self.0.lock().unwrap().send(packet.to_vec()).map_err(|_| io::Error::other("closed"))
        }
    }

    fn tun_pair() -> (Arc<ChanSink>, mpsc::Receiver<Vec<u8>>) {
        let (tx, rx) = mpsc::channel();
        (Arc::new(ChanSink(Mutex::new(tx))), rx)
    }

    /// A UDP echo server ("the internet"); answers `echo:<payload>` to whoever sent it.
    fn echo_server() -> (SocketAddrV4, Arc<AtomicBool>) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_millis(50))).unwrap();
        let std::net::SocketAddr::V4(addr) = s.local_addr().unwrap() else { panic!("bound to IPv4") };
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        thread::spawn(move || {
            let mut buf = vec![0u8; 70_000];
            while !stop2.load(Ordering::SeqCst) {
                if let Ok((n, from)) = s.recv_from(&mut buf) {
                    let mut out = b"echo:".to_vec();
                    out.extend_from_slice(&buf[..n]);
                    out.truncate(65_507);
                    let _ = s.send_to(&out, from);
                }
            }
        });
        (addr, stop)
    }

    /// The "host daemon": a framed connection relayed to a UDP socket connected to `dst`, unless
    /// `dst`'s port is in `refused`.
    fn host_connect(dst: SocketAddrV4, refused: u16) -> io::Result<UnixStream> {
        if dst.port() == refused {
            return Err(io::Error::new(io::ErrorKind::PermissionDenied, "policy"));
        }
        let (guest_end, host_end) = UnixStream::pair()?;
        let socket = UdpSocket::bind("127.0.0.1:0")?;
        socket.connect(dst)?;
        thread::spawn(move || relay_connected(host_end, socket));
        Ok(guest_end)
    }

    type TestConnector = Box<dyn Fn(SocketAddrV4) -> io::Result<UnixStream> + Send + Sync>;

    struct Rig {
        egress: Arc<UdpEgress<UnixStream, TestConnector, ChanSink>>,
        /// The "TUN device" seen from the kernel side: reply packets arrive here.
        tun: mpsc::Receiver<Vec<u8>>,
        connects: Arc<AtomicUsize>,
    }

    fn rig(limits: Limits, refused: u16) -> Rig {
        let (agent_side, kernel_side) = tun_pair();
        let connects = Arc::new(AtomicUsize::new(0));
        let c2 = Arc::clone(&connects);
        let connect: TestConnector = Box::new(move |dst| {
            c2.fetch_add(1, Ordering::SeqCst);
            host_connect(dst, refused)
        });
        Rig { egress: Arc::new(UdpEgress::new(connect, agent_side, limits)), tun: kernel_side, connects }
    }

    fn sa(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    fn recv_packet(tun: &mpsc::Receiver<Vec<u8>>) -> Vec<u8> {
        tun.recv_timeout(Duration::from_secs(10)).unwrap()
    }

    #[test]
    fn datagrams_go_out_and_replies_come_back_as_packets() {
        let (server, stop) = echo_server();
        let r = rig(Limits::default(), 0);
        let client = sa("172.17.0.2:40000");
        r.egress.handle_packet(&build_udp(client, server, b"hello", 1).unwrap());
        let reply = recv_packet(&r.tun);
        let d = parse_udp(&reply).unwrap();
        assert_eq!((d.src, d.dst), (server, client), "reply from the destination to the client");
        assert_eq!(d.payload, b"echo:hello");
        // Same flow: no new connection. Large datagrams keep their boundaries.
        // (macOS caps UDP sends at 9216 bytes unless SO_SNDBUF is raised.)
        let big = vec![b'x'; 9000];
        r.egress.handle_packet(&build_udp(client, server, &big, 2).unwrap());
        let reply = recv_packet(&r.tun);
        assert_eq!(parse_udp(&reply).unwrap().payload.len(), 9005);
        r.egress.handle_packet(&build_udp(client, server, b"", 3).unwrap());
        assert_eq!(parse_udp(&recv_packet(&r.tun)).unwrap().payload, b"echo:");
        assert_eq!(r.connects.load(Ordering::SeqCst), 1);
        // Another source port is another flow.
        r.egress.handle_packet(&build_udp(sa("172.17.0.2:40001"), server, b"b", 4).unwrap());
        assert_eq!(parse_udp(&recv_packet(&r.tun)).unwrap().dst, sa("172.17.0.2:40001"));
        assert_eq!(r.connects.load(Ordering::SeqCst), 2);
        let s = r.egress.stats();
        assert_eq!((s.flows, s.flows_opened, s.datagrams_out, s.datagrams_in), (2, 2, 4, 4));
        r.egress.close_all();
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn refused_destinations_get_icmp_and_are_not_retried_at_once() {
        let r = rig(Limits { refused_for: Duration::from_millis(300), ..Limits::default() }, 9);
        let pkt = build_udp(sa("172.17.0.2:5000"), sa("1.2.3.4:9"), b"x", 1).unwrap();
        r.egress.handle_packet(&pkt);
        let icmp = recv_packet(&r.tun);
        assert_eq!(icmp[9], PROTO_ICMP);
        assert_eq!((icmp[20], icmp[21]), (ICMP_UNREACHABLE, ICMP_ADMIN_PROHIBITED));
        assert_eq!(&icmp[12..16], &[1, 2, 3, 4]);
        assert_eq!(&icmp[16..20], &[172, 17, 0, 2]);
        r.egress.handle_packet(&pkt);
        let _ = recv_packet(&r.tun);
        assert_eq!(r.connects.load(Ordering::SeqCst), 1, "refusal is remembered");
        thread::sleep(Duration::from_millis(400));
        r.egress.handle_packet(&pkt);
        let _ = recv_packet(&r.tun);
        assert_eq!(r.connects.load(Ordering::SeqCst), 2, "asked again after refused_for");
        assert_eq!(r.egress.stats().flows_refused, 2);
        assert_eq!(r.egress.stats().flows, 0);
    }

    #[test]
    fn idle_flows_are_swept_and_reopened() {
        let (server, stop) = echo_server();
        let r = rig(Limits { idle: Duration::from_millis(200), ..Limits::default() }, 0);
        let client = sa("172.17.0.3:1000");
        r.egress.handle_packet(&build_udp(client, server, b"a", 1).unwrap());
        let _ = recv_packet(&r.tun);
        r.egress.sweep();
        assert_eq!(r.egress.stats().flows, 1, "not idle yet");
        thread::sleep(Duration::from_millis(300));
        r.egress.sweep();
        assert_eq!(r.egress.stats().flows, 0);
        r.egress.handle_packet(&build_udp(client, server, b"b", 2).unwrap());
        assert_eq!(parse_udp(&recv_packet(&r.tun)).unwrap().payload, b"echo:b");
        assert_eq!(r.connects.load(Ordering::SeqCst), 2);
        r.egress.close_all();
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn streams_get_the_longer_timeout() {
        let (server, stop) = echo_server();
        let limits =
            Limits { idle: Duration::from_millis(150), idle_stream: Duration::from_secs(30), ..Limits::default() };
        let r = rig(limits, 0);
        let client = sa("172.17.0.3:2000");
        for i in 0..2u16 {
            r.egress.handle_packet(&build_udp(client, server, b"k", i).unwrap());
            let _ = recv_packet(&r.tun);
        }
        thread::sleep(Duration::from_millis(250));
        r.egress.sweep();
        assert_eq!(r.egress.stats().flows, 1, "a two-way flow survives the short timeout");
        r.egress.close_all();
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn the_table_is_bounded_and_evicts_the_least_recent_flow() {
        let (server, stop) = echo_server();
        let r = rig(Limits { max_flows: 3, ..Limits::default() }, 0);
        for port in 1..=5u16 {
            r.egress.handle_packet(
                &build_udp(SocketAddrV4::new(Ipv4Addr::new(172, 17, 0, 2), port), server, b"p", port).unwrap(),
            );
            let _ = recv_packet(&r.tun);
            thread::sleep(Duration::from_millis(5));
        }
        let s = r.egress.stats();
        assert_eq!((s.flows, s.flows_opened, s.flows_evicted), (3, 5, 2));
        // The newest flow still works.
        r.egress
            .handle_packet(&build_udp(SocketAddrV4::new(Ipv4Addr::new(172, 17, 0, 2), 5), server, b"q", 9).unwrap());
        assert_eq!(parse_udp(&recv_packet(&r.tun)).unwrap().payload, b"echo:q");
        assert_eq!(r.connects.load(Ordering::SeqCst), 5);
        r.egress.close_all();
        stop.store(true, Ordering::SeqCst);
    }

    #[test]
    fn garbage_multicast_and_non_udp_are_dropped() {
        let r = rig(Limits::default(), 0);
        r.egress.handle_packet(&[]);
        r.egress.handle_packet(&[0x45; 10]);
        r.egress.handle_packet(&build_udp(sa("172.17.0.2:5353"), sa("224.0.0.251:5353"), b"m", 1).unwrap());
        r.egress.handle_packet(&build_udp(sa("172.17.0.2:68"), sa("255.255.255.255:67"), b"d", 1).unwrap());
        let mut tcp = build_udp(sa("172.17.0.2:1"), sa("1.1.1.1:2"), b"t", 1).unwrap();
        tcp[9] = 6;
        r.egress.handle_packet(&tcp);
        assert_eq!(r.connects.load(Ordering::SeqCst), 0);
        assert_eq!(r.egress.stats().dropped, 5);
    }

    #[test]
    fn a_host_that_closes_ends_the_flow() {
        let (agent_side, kernel_side) = tun_pair();
        let hosts: Arc<Mutex<Vec<UnixStream>>> = Arc::default();
        let h2 = Arc::clone(&hosts);
        let egress = UdpEgress::new(
            move |_dst| {
                let (g, h) = UnixStream::pair()?;
                h2.lock().unwrap().push(h);
                Ok(g)
            },
            agent_side,
            Limits::default(),
        );
        let pkt = build_udp(sa("172.17.0.2:7"), sa("9.9.9.9:7"), b"z", 1).unwrap();
        egress.handle_packet(&pkt);
        let mut host = hosts.lock().unwrap().pop().unwrap();
        let mut payload = Vec::new();
        assert_eq!(wire::read_frame(&mut host, &mut payload).unwrap(), Some(FrameKind::Data));
        assert_eq!(payload, b"z");
        // A garbage frame from the host ends the flow; the next datagram opens a new one.
        use std::io::Write as _;
        host.write_all(&[42, 0, 0, 0, 0]).unwrap();
        for _ in 0..100 {
            egress.sweep();
            if egress.stats().flows == 0 {
                break;
            }
            thread::sleep(Duration::from_millis(10));
        }
        assert_eq!(egress.stats().flows, 0);
        egress.handle_packet(&pkt);
        assert_eq!(egress.stats().flows_opened, 2);
        assert!(kernel_side.recv_timeout(Duration::from_millis(200)).is_err(), "nothing was sent to the client");
        egress.close_all();
    }
}
