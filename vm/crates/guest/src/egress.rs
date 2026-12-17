//! Outbound networking for the guest and its containers, carried to the host over vsock:
//! - a transparent TCP proxy (nftables redirects outbound TCP to it; it recovers the original
//!   destination with `SO_ORIGINAL_DST` and asks the host daemon to connect there);
//! - a DNS server on `GUEST_IP:53` (UDP and TCP) that forwards each query to the host daemon.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream, UdpSocket};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::Duration;

use codecraft_engine_proto::splice::splice;
use codecraft_engine_proto::wire::{self, EGRESS_PROXY_PORT, GUEST_IP, HOST_PORT, Request, Target};

use crate::sys;

const MAX_DNS_IN_FLIGHT: usize = 256;

/// Starts the egress proxy and the DNS server on background threads.
pub fn start() -> Result<(), String> {
    let proxy = TcpListener::bind(("0.0.0.0", EGRESS_PROXY_PORT))
        .map_err(|e| format!("cannot listen on :{EGRESS_PROXY_PORT}: {e}"))?;
    spawn("egress-proxy", move || {
        for conn in proxy.incoming() {
            match conn {
                Ok(c) => spawn("egress-conn", move || proxy_conn(c)),
                Err(e) => eprintln!("codecraft-guest: egress accept: {e}"),
            }
        }
    });

    let ip: Ipv4Addr = GUEST_IP.parse().map_err(|_| "bad GUEST_IP".to_string())?;
    let udp = UdpSocket::bind((ip, 53)).map_err(|e| format!("cannot bind DNS {ip}:53/udp: {e}"))?;
    let tcp = TcpListener::bind((ip, 53)).map_err(|e| format!("cannot bind DNS {ip}:53/tcp: {e}"))?;
    let in_flight = Arc::new(AtomicUsize::new(0));
    spawn("dns-udp", move || dns_udp(udp, in_flight));
    spawn("dns-tcp", move || {
        for conn in tcp.incoming().flatten() {
            spawn("dns-tcp-conn", move || dns_tcp(conn));
        }
    });
    Ok(())
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new().name(name.to_string()).spawn(f) {
        eprintln!("codecraft-guest: cannot spawn {name}: {e}");
    }
}

fn proxy_conn(client: TcpStream) {
    let dst = match sys::original_dst(&client) {
        Ok(d) => d,
        Err(e) => {
            eprintln!("codecraft-guest: egress without original destination: {e}");
            return;
        }
    };
    let _ = client.set_nodelay(true);
    let upstream = sys::vsock_connect_host(HOST_PORT).and_then(|mut v| {
        wire::call(&mut v, &Request::Connect { target: Target::Tcp(dst.to_string()) })?;
        Ok(v)
    });
    match upstream {
        Ok(v) => {
            let _ = splice(client, v);
        }
        Err(_) => {
            // Make the failure look like "connection refused" rather than an empty reply.
            sys::set_linger_zero(&client);
        }
    }
}

/// Asks the host to resolve one DNS query. `None` on failure (the client retries/times out).
pub fn resolve_via_host(query: &[u8]) -> Option<Vec<u8>> {
    let mut v = sys::vsock_connect_host(HOST_PORT).ok()?;
    let _ = v.set_read_timeout(Some(Duration::from_secs(10)));
    let data = wire::call(&mut v, &Request::Dns { query: wire::hex_encode(query) }).ok()??;
    wire::hex_decode(data.get("answer")?.as_str()?)
}

fn dns_udp(sock: UdpSocket, in_flight: Arc<AtomicUsize>) {
    let Ok(sock) = sock.try_clone().map(Arc::new) else { return };
    let mut buf = vec![0u8; 4096];
    loop {
        let (n, peer) = match sock.recv_from(&mut buf) {
            Ok(x) => x,
            Err(_) => continue,
        };
        if in_flight.load(Ordering::Relaxed) >= MAX_DNS_IN_FLIGHT {
            continue; // shed load; the client retries
        }
        let Some(query) = buf.get(..n).map(<[u8]>::to_vec) else { continue };
        let sock = Arc::clone(&sock);
        let counter = Arc::clone(&in_flight);
        counter.fetch_add(1, Ordering::Relaxed);
        spawn("dns-query", move || {
            if let Some(answer) = resolve_via_host(&query) {
                let _ = send_udp_answer(&sock, &answer, peer);
            }
            counter.fetch_sub(1, Ordering::Relaxed);
        });
    }
}

fn send_udp_answer(sock: &UdpSocket, answer: &[u8], peer: SocketAddr) -> std::io::Result<usize> {
    // Classic DNS over UDP is limited to 512 bytes without EDNS; our answers are small, and
    // forwarded ones already respect the client's EDNS size. Set TC if something is too big.
    if answer.len() > 4096 {
        let mut truncated = answer.get(..12).unwrap_or_default().to_vec();
        if let Some(flags) = truncated.get_mut(2) {
            *flags |= 0x02;
        }
        return sock.send_to(&truncated, peer);
    }
    sock.send_to(answer, peer)
}

fn dns_tcp(mut conn: TcpStream) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(30)));
    loop {
        let mut len = [0u8; 2];
        if conn.read_exact(&mut len).is_err() {
            return;
        }
        let mut query = vec![0u8; usize::from(u16::from_be_bytes(len))];
        if conn.read_exact(&mut query).is_err() {
            return;
        }
        let Some(answer) = resolve_via_host(&query) else { return };
        let Ok(alen) = u16::try_from(answer.len()) else { return };
        if conn.write_all(&alen.to_be_bytes()).and_then(|_| conn.write_all(&answer)).is_err() {
            return;
        }
    }
}
