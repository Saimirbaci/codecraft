//! UDP port forwarding over the framed vsock protocol.
//!
//! The VM has no network device, so a published UDP port is carried like TCP: the daemon listens
//! on the host port, and each host peer (client address) gets its own vsock connection to the
//! guest agent ([`crate::wire::Target::Udp`]). On that connection every `Data` frame is exactly
//! one datagram, in both directions. The agent sends each datagram from a socket connected to the
//! published port on the guest's loopback (where dockerd's userland proxy forwards it to the
//! container) and sends the replies back as frames; the daemon returns them to the peer from the
//! published port.
//!
//! A peer's association ends after [`SESSION_IDLE`] without traffic, when the forward is closed,
//! or when either side closes the vsock connection. At most [`MAX_SESSIONS`] peers are served at
//! once per listening socket; datagrams from more peers are dropped (UDP may drop).

use std::collections::HashMap;
use std::io::{self, ErrorKind};
use std::net::{Shutdown, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::splice::Stream;
use crate::wire::{self, FrameKind};

/// Largest UDP payload.
pub const MAX_DATAGRAM: usize = 65_535;
/// A peer's association is dropped after this long without a datagram either way (Docker's
/// userland proxy uses 90 s; DNS-like request/response traffic needs far less).
pub const SESSION_IDLE: Duration = Duration::from_secs(90);
/// Concurrent peers per listening socket.
pub const MAX_SESSIONS: usize = 1024;
/// How often blocked sockets wake up to check for a stop or an idle session.
const TICK: Duration = Duration::from_millis(250);

fn is_timeout(e: &io::Error) -> bool {
    matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut | ErrorKind::Interrupted)
}

/// Relays between the framed connection `conn` and the connected `socket` until `conn` ends.
/// Used by the guest for a published port (`socket` is connected to the port on the guest's
/// loopback) and by the host for outbound UDP ([`crate::udp_egress`]: `socket` is connected to
/// the destination). Returns the datagrams relayed `(to socket, from socket)`.
pub fn relay_connected<S: Stream>(conn: S, socket: UdpSocket) -> io::Result<(u64, u64)> {
    socket.set_read_timeout(Some(TICK))?;
    let done = Arc::new(AtomicBool::new(false));
    let mut writer = conn.try_clone_stream()?;
    let replies = {
        let done = Arc::clone(&done);
        let socket = socket.try_clone()?;
        thread::Builder::new().name("udp-replies".into()).spawn(move || {
            let mut buf = vec![0u8; MAX_DATAGRAM];
            let mut n_out = 0u64;
            while !done.load(Ordering::SeqCst) {
                match socket.recv(&mut buf) {
                    Ok(n) => {
                        let Some(datagram) = buf.get(..n) else { continue };
                        if wire::write_frame(&mut writer, FrameKind::Data, datagram).is_err() {
                            break;
                        }
                        n_out += 1;
                    }
                    // Nothing yet, or an ICMP "port unreachable" from an earlier send: keep going.
                    Err(e) if is_timeout(&e) || e.kind() == ErrorKind::ConnectionRefused => {}
                    Err(_) => break,
                }
            }
            n_out
        })?
    };
    let mut reader = conn;
    let mut payload = Vec::new();
    let mut n_in = 0u64;
    loop {
        match wire::read_frame(&mut reader, &mut payload) {
            Ok(Some(FrameKind::Data)) => {
                // A send error (nothing listening yet) loses this datagram, like UDP does.
                let _ = socket.send(&payload);
                n_in += 1;
            }
            Ok(Some(FrameKind::Eof)) | Ok(None) | Err(_) => break,
            Ok(Some(_)) => {}
        }
    }
    done.store(true, Ordering::SeqCst);
    let _ = reader.shutdown_stream(Shutdown::Both);
    let n_out = replies.join().unwrap_or(0);
    Ok((n_in, n_out))
}

/// One peer's association on the host side.
struct Session<S> {
    conn: S,
    /// Milliseconds since `epoch` of the last datagram either way.
    last: Arc<AtomicU64>,
    closed: Arc<AtomicBool>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Host side: serves the published port's `socket` until `stop` is set. For each new peer it
/// calls `connect` for a framed connection to the guest (already past the `Connect` request) and
/// relays datagrams both ways. `idle` is how long a quiet peer keeps its association.
pub fn serve_host<S, C>(socket: UdpSocket, connect: C, stop: Arc<AtomicBool>, idle: Duration) -> io::Result<()>
where
    S: Stream,
    C: Fn() -> io::Result<S>,
{
    socket.set_read_timeout(Some(TICK))?;
    let epoch = Instant::now();
    let now_ms = move || u64::try_from(epoch.elapsed().as_millis()).unwrap_or(u64::MAX);
    let sessions: Arc<Mutex<HashMap<SocketAddr, Session<S>>>> = Arc::new(Mutex::new(HashMap::new()));
    let mut buf = vec![0u8; MAX_DATAGRAM];
    let mut last_sweep = Instant::now();
    while !stop.load(Ordering::SeqCst) {
        match socket.recv_from(&mut buf) {
            Ok((n, peer)) => {
                let Some(datagram) = buf.get(..n) else { continue };
                let mut map = lock(&sessions);
                if map.get(&peer).is_some_and(|s| s.closed.load(Ordering::SeqCst)) {
                    map.remove(&peer);
                }
                if !map.contains_key(&peer) {
                    if map.len() >= MAX_SESSIONS {
                        continue;
                    }
                    let Ok(conn) = connect() else { continue };
                    let Ok(session) = start_session(conn, &socket, peer, now_ms()) else { continue };
                    map.insert(peer, session);
                }
                if let Some(s) = map.get_mut(&peer) {
                    if wire::write_frame(&mut s.conn, FrameKind::Data, datagram).is_ok() {
                        s.last.store(now_ms(), Ordering::SeqCst);
                    } else if let Some(s) = map.remove(&peer) {
                        close(&s);
                    }
                }
            }
            Err(e) if is_timeout(&e) => {}
            // ICMP errors for earlier replies to a peer that went away are reported on the
            // socket (Linux); they concern that peer, not the forward.
            Err(e) if matches!(e.kind(), ErrorKind::ConnectionRefused | ErrorKind::ConnectionReset) => {}
            Err(e) => {
                close_all(&sessions);
                return Err(e);
            }
        }
        if last_sweep.elapsed() >= TICK {
            last_sweep = Instant::now();
            let cutoff = now_ms().saturating_sub(u64::try_from(idle.as_millis()).unwrap_or(u64::MAX));
            lock(&sessions).retain(|_, s| {
                let keep = !s.closed.load(Ordering::SeqCst) && s.last.load(Ordering::SeqCst) >= cutoff;
                if !keep {
                    close(s);
                }
                keep
            });
        }
    }
    close_all(&sessions);
    Ok(())
}

fn start_session<S: Stream>(conn: S, socket: &UdpSocket, peer: SocketAddr, now: u64) -> io::Result<Session<S>> {
    let last = Arc::new(AtomicU64::new(now));
    let closed = Arc::new(AtomicBool::new(false));
    let mut reader = conn.try_clone_stream()?;
    let socket = socket.try_clone()?;
    let (last2, closed2) = (Arc::clone(&last), Arc::clone(&closed));
    let started = Instant::now();
    thread::Builder::new().name("udp-session".into()).spawn(move || {
        let mut payload = Vec::new();
        loop {
            match wire::read_frame(&mut reader, &mut payload) {
                Ok(Some(FrameKind::Data)) => {
                    if socket.send_to(&payload, peer).is_err() {
                        break;
                    }
                    let ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    last2.fetch_max(now.saturating_add(ms), Ordering::SeqCst);
                }
                Ok(Some(FrameKind::Eof)) | Ok(None) | Err(_) => break,
                Ok(Some(_)) => {}
            }
        }
        closed2.store(true, Ordering::SeqCst);
    })?;
    Ok(Session { conn, last, closed })
}

fn close<S: Stream>(s: &Session<S>) {
    s.closed.store(true, Ordering::SeqCst);
    // Ends the guest's relay and this session's reader thread.
    let _ = s.conn.shutdown_stream(Shutdown::Both);
}

fn close_all<S: Stream>(sessions: &Mutex<HashMap<SocketAddr, Session<S>>>) {
    for (_, s) in lock(sessions).drain() {
        close(&s);
    }
}

#[cfg(test)]
#[cfg(unix)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use std::sync::atomic::AtomicUsize;

    /// A UDP echo server on loopback ("the container"); answers `echo:<payload>`.
    fn echo_server() -> (SocketAddr, Arc<AtomicBool>) {
        let s = UdpSocket::bind("127.0.0.1:0").unwrap();
        s.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let addr = s.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        thread::spawn(move || {
            let mut buf = [0u8; 2048];
            while !stop2.load(Ordering::SeqCst) {
                if let Ok((n, from)) = s.recv_from(&mut buf) {
                    let mut out = b"echo:".to_vec();
                    out.extend_from_slice(&buf[..n]);
                    let _ = s.send_to(&out, from);
                }
            }
        });
        (addr, stop)
    }

    /// The "guest": a framed connection relayed to a socket connected to `target`.
    fn guest(target: SocketAddr) -> UnixStream {
        let (host_end, guest_end) = UnixStream::pair().unwrap();
        thread::spawn(move || {
            let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
            socket.connect(target).unwrap();
            let _ = relay_connected(guest_end, socket);
        });
        host_end
    }

    struct Forward {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        connects: Arc<AtomicUsize>,
        done: thread::JoinHandle<io::Result<()>>,
    }

    fn forward(target: SocketAddr, idle: Duration) -> Forward {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let connects = Arc::new(AtomicUsize::new(0));
        let (stop2, connects2) = (Arc::clone(&stop), Arc::clone(&connects));
        let done = thread::spawn(move || {
            serve_host(
                socket,
                move || {
                    connects2.fetch_add(1, Ordering::SeqCst);
                    Ok(guest(target))
                },
                stop2,
                idle,
            )
        });
        Forward { addr, stop, connects, done }
    }

    fn client() -> UdpSocket {
        let c = UdpSocket::bind("127.0.0.1:0").unwrap();
        c.set_read_timeout(Some(Duration::from_secs(10))).unwrap();
        c
    }

    fn ask(c: &UdpSocket, to: SocketAddr, msg: &[u8]) -> Vec<u8> {
        c.send_to(msg, to).unwrap();
        let mut buf = [0u8; 2048];
        let (n, from) = c.recv_from(&mut buf).unwrap();
        assert_eq!(from, to, "replies come from the published port");
        buf[..n].to_vec()
    }

    #[test]
    fn datagrams_round_trip_one_association_per_peer() {
        let (target, stop_echo) = echo_server();
        let f = forward(target, Duration::from_secs(30));
        let (a, b) = (client(), client());
        assert_eq!(ask(&a, f.addr, b"one"), b"echo:one");
        assert_eq!(ask(&a, f.addr, b"two"), b"echo:two");
        assert_eq!(ask(&b, f.addr, b"three"), b"echo:three");
        // Boundaries are kept: an empty datagram and a large one.
        assert_eq!(ask(&b, f.addr, b""), b"echo:");
        let big = vec![7u8; 1500];
        assert_eq!(ask(&a, f.addr, &big).len(), 1505);
        assert_eq!(f.connects.load(Ordering::SeqCst), 2, "one guest connection per peer");
        f.stop.store(true, Ordering::SeqCst);
        f.done.join().unwrap().unwrap();
        stop_echo.store(true, Ordering::SeqCst);
    }

    #[test]
    fn an_idle_peer_gets_a_new_association() {
        let (target, stop_echo) = echo_server();
        let f = forward(target, Duration::from_millis(300));
        let a = client();
        assert_eq!(ask(&a, f.addr, b"x"), b"echo:x");
        thread::sleep(Duration::from_millis(1200));
        assert_eq!(ask(&a, f.addr, b"y"), b"echo:y");
        assert_eq!(f.connects.load(Ordering::SeqCst), 2);
        f.stop.store(true, Ordering::SeqCst);
        f.done.join().unwrap().unwrap();
        stop_echo.store(true, Ordering::SeqCst);
    }

    #[test]
    fn a_guest_that_cannot_be_reached_drops_datagrams_and_keeps_serving() {
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        let addr = socket.local_addr().unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let stop2 = Arc::clone(&stop);
        let done = thread::spawn(move || {
            serve_host::<UnixStream, _>(socket, || Err(io::Error::other("VM down")), stop2, SESSION_IDLE)
        });
        let c = client();
        c.set_read_timeout(Some(Duration::from_millis(300))).unwrap();
        c.send_to(b"lost", addr).unwrap();
        assert!(c.recv_from(&mut [0u8; 16]).is_err());
        stop.store(true, Ordering::SeqCst);
        done.join().unwrap().unwrap();
    }

    #[test]
    fn the_guest_relay_ends_when_the_host_closes() {
        let (target, stop_echo) = echo_server();
        let (mut host_end, guest_end) = UnixStream::pair().unwrap();
        let socket = UdpSocket::bind("127.0.0.1:0").unwrap();
        socket.connect(target).unwrap();
        let relay = thread::spawn(move || relay_connected(guest_end, socket));
        wire::write_frame(&mut host_end, FrameKind::Data, b"hi").unwrap();
        let mut payload = Vec::new();
        assert_eq!(wire::read_frame(&mut host_end, &mut payload).unwrap(), Some(FrameKind::Data));
        assert_eq!(payload, b"echo:hi");
        drop(host_end);
        assert_eq!(relay.join().unwrap().unwrap(), (1, 1));
        stop_echo.store(true, Ordering::SeqCst);
    }
}
