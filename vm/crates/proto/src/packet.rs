//! Just enough IPv4 to carry outbound UDP through the guest's TUN uplink: parse the UDP datagrams
//! the guest kernel routes to the uplink, and build the reply datagrams (and ICMP "unreachable"
//! errors) the agent writes back. Everything here works on untrusted bytes and never panics.

use std::net::{Ipv4Addr, SocketAddrV4};

/// IP protocol number of UDP.
pub const PROTO_UDP: u8 = 17;
/// IP protocol number of ICMP.
pub const PROTO_ICMP: u8 = 1;
/// IPv4 header length without options.
pub const IPV4_HEADER: usize = 20;
/// UDP header length.
pub const UDP_HEADER: usize = 8;
/// Largest UDP payload that fits one IPv4 packet.
pub const MAX_UDP_PAYLOAD: usize = 65_535 - IPV4_HEADER - UDP_HEADER;
/// ICMP "destination unreachable".
pub const ICMP_UNREACHABLE: u8 = 3;
/// Code: port unreachable (the application sees `ECONNREFUSED`).
pub const ICMP_PORT_UNREACHABLE: u8 = 3;
/// Code: communication administratively prohibited (the application sees `EHOSTUNREACH`).
pub const ICMP_ADMIN_PROHIBITED: u8 = 13;

/// A UDP datagram read from the uplink.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UdpDatagram<'a> {
    pub src: SocketAddrV4,
    pub dst: SocketAddrV4,
    pub payload: &'a [u8],
}

/// Why a packet was not a UDP datagram we forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    /// Not IPv4, truncated or inconsistent lengths.
    Malformed,
    /// Another protocol (`TCP`, `ICMP`, …).
    NotUdp(u8),
    /// A fragment (the kernel reassembles before forwarding, so these are not expected).
    Fragment,
}

fn be16(b: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*b.get(at)?, *b.get(at.checked_add(1)?)?]))
}

fn ip_at(b: &[u8], at: usize) -> Option<Ipv4Addr> {
    let s = b.get(at..at.checked_add(4)?)?;
    Some(Ipv4Addr::new(*s.first()?, *s.get(1)?, *s.get(2)?, *s.get(3)?))
}

/// Parses an IPv4 packet carrying one whole UDP datagram.
pub fn parse_udp(packet: &[u8]) -> Result<UdpDatagram<'_>, Skip> {
    let first = *packet.first().ok_or(Skip::Malformed)?;
    if first >> 4 != 4 {
        return Err(Skip::Malformed);
    }
    let ihl = usize::from(first & 0x0f) * 4;
    let total = usize::from(be16(packet, 2).ok_or(Skip::Malformed)?);
    if ihl < IPV4_HEADER || total < ihl || total > packet.len() {
        return Err(Skip::Malformed);
    }
    let frag = be16(packet, 6).ok_or(Skip::Malformed)?;
    // More-fragments flag or a non-zero offset.
    if frag & 0x3fff != 0 {
        return Err(Skip::Fragment);
    }
    let proto = *packet.get(9).ok_or(Skip::Malformed)?;
    if proto != PROTO_UDP {
        return Err(Skip::NotUdp(proto));
    }
    let src_ip = ip_at(packet, 12).ok_or(Skip::Malformed)?;
    let dst_ip = ip_at(packet, 16).ok_or(Skip::Malformed)?;
    let udp = packet.get(ihl..total).ok_or(Skip::Malformed)?;
    let src_port = be16(udp, 0).ok_or(Skip::Malformed)?;
    let dst_port = be16(udp, 2).ok_or(Skip::Malformed)?;
    let udp_len = usize::from(be16(udp, 4).ok_or(Skip::Malformed)?);
    if udp_len < UDP_HEADER || udp_len > udp.len() {
        return Err(Skip::Malformed);
    }
    let payload = udp.get(UDP_HEADER..udp_len).ok_or(Skip::Malformed)?;
    Ok(UdpDatagram { src: SocketAddrV4::new(src_ip, src_port), dst: SocketAddrV4::new(dst_ip, dst_port), payload })
}

/// One's-complement sum of `data` as big-endian 16-bit words, added to `acc`.
fn sum16(mut acc: u32, data: &[u8]) -> u32 {
    let (pairs, rest) = data.as_chunks::<2>();
    for pair in pairs {
        acc = acc.wrapping_add(u32::from(u16::from_be_bytes(*pair)));
    }
    if let [last] = rest {
        acc = acc.wrapping_add(u32::from(u16::from_be_bytes([*last, 0])));
    }
    acc
}

fn fold(mut acc: u32) -> u16 {
    while acc >> 16 != 0 {
        acc = (acc & 0xffff) + (acc >> 16);
    }
    !(acc as u16)
}

/// The Internet checksum of `data`.
pub fn checksum(data: &[u8]) -> u16 {
    fold(sum16(0, data))
}

fn ipv4_header(src: Ipv4Addr, dst: Ipv4Addr, proto: u8, payload_len: usize, id: u16) -> Option<[u8; IPV4_HEADER]> {
    let total = u16::try_from(IPV4_HEADER.checked_add(payload_len)?).ok()?;
    let mut h = [0u8; IPV4_HEADER];
    h[0] = 0x45;
    h[2..4].copy_from_slice(&total.to_be_bytes());
    h[4..6].copy_from_slice(&id.to_be_bytes());
    h[8] = 64; // TTL
    h[9] = proto;
    h[12..16].copy_from_slice(&src.octets());
    h[16..20].copy_from_slice(&dst.octets());
    let c = checksum(&h);
    h[10..12].copy_from_slice(&c.to_be_bytes());
    Some(h)
}

/// Builds an IPv4 packet carrying a UDP datagram from `src` to `dst`. `None` if the payload is
/// larger than one IPv4 packet can carry.
pub fn build_udp(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8], id: u16) -> Option<Vec<u8>> {
    if payload.len() > MAX_UDP_PAYLOAD {
        return None;
    }
    let udp_len = UDP_HEADER.checked_add(payload.len())?;
    let header = ipv4_header(*src.ip(), *dst.ip(), PROTO_UDP, udp_len, id)?;
    let udp_len16 = u16::try_from(udp_len).ok()?;
    let mut out = Vec::with_capacity(IPV4_HEADER + udp_len);
    out.extend_from_slice(&header);
    out.extend_from_slice(&src.port().to_be_bytes());
    out.extend_from_slice(&dst.port().to_be_bytes());
    out.extend_from_slice(&udp_len16.to_be_bytes());
    out.extend_from_slice(&[0, 0]);
    out.extend_from_slice(payload);
    // Pseudo-header: source, destination, zero, protocol, UDP length.
    let mut acc = sum16(0, &src.ip().octets());
    acc = sum16(acc, &dst.ip().octets());
    acc = acc.wrapping_add(u32::from(PROTO_UDP)).wrapping_add(u32::from(udp_len16));
    acc = sum16(acc, out.get(IPV4_HEADER..)?);
    let mut c = fold(acc);
    if c == 0 {
        c = 0xffff; // 0 means "no checksum" in UDP over IPv4
    }
    out.get_mut(IPV4_HEADER + 6..IPV4_HEADER + 8)?.copy_from_slice(&c.to_be_bytes());
    Some(out)
}

/// Builds an ICMP "destination unreachable" (`code`) answering `original` (the offending
/// packet), sent from `from`. It quotes the original IP header and the first 8 bytes after it,
/// which is what the kernel needs to match it to the sender's socket (and conntrack to the flow).
pub fn build_icmp_unreachable(original: &[u8], from: Ipv4Addr, code: u8, id: u16) -> Option<Vec<u8>> {
    let first = *original.first()?;
    let ihl = usize::from(first & 0x0f) * 4;
    if first >> 4 != 4 || ihl < IPV4_HEADER {
        return None;
    }
    let to = ip_at(original, 12)?;
    let quoted = original.get(..ihl.checked_add(8)?.min(original.len()))?;
    let mut icmp = Vec::with_capacity(8 + quoted.len());
    icmp.extend_from_slice(&[ICMP_UNREACHABLE, code, 0, 0, 0, 0, 0, 0]);
    icmp.extend_from_slice(quoted);
    let c = checksum(&icmp);
    icmp.get_mut(2..4)?.copy_from_slice(&c.to_be_bytes());
    let header = ipv4_header(from, to, PROTO_ICMP, icmp.len(), id)?;
    let mut out = Vec::with_capacity(IPV4_HEADER + icmp.len());
    out.extend_from_slice(&header);
    out.extend_from_slice(&icmp);
    Some(out)
}

/// Whether a destination can be reached through the host at all (unicast, not this network's
/// broadcast, not "this host").
pub fn is_forwardable(dst: Ipv4Addr) -> bool {
    !(dst.is_multicast() || dst.is_broadcast() || dst.is_unspecified() || dst.octets()[0] == 0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sa(s: &str) -> SocketAddrV4 {
        s.parse().unwrap()
    }

    #[test]
    fn build_then_parse_round_trips() {
        let p = build_udp(sa("172.17.0.2:40000"), sa("1.1.1.1:53"), b"query", 7).unwrap();
        assert_eq!(p.len(), 20 + 8 + 5);
        assert_eq!(checksum(&p[..20]), 0, "valid IPv4 header checksum");
        let d = parse_udp(&p).unwrap();
        assert_eq!(d.src, sa("172.17.0.2:40000"));
        assert_eq!(d.dst, sa("1.1.1.1:53"));
        assert_eq!(d.payload, b"query");
        // The UDP checksum verifies over the pseudo-header.
        let mut acc = sum16(0, &[172, 17, 0, 2, 1, 1, 1, 1]);
        acc = acc + 17 + 13;
        acc = sum16(acc, &p[20..]);
        assert_eq!(fold(acc), 0);
    }

    #[test]
    fn checksum_matches_a_known_header() {
        // Example from RFC 1071 discussions / Wikipedia: header checksum 0xb861.
        let h = [
            0x45, 0x00, 0x00, 0x73, 0x00, 0x00, 0x40, 0x00, 0x40, 0x11, 0x00, 0x00, 0xc0, 0xa8, 0x00, 0x01, 0xc0, 0xa8,
            0x00, 0xc7,
        ];
        assert_eq!(checksum(&h), 0xb861);
        assert_eq!(checksum(&[0xff]), !0xff00u16);
    }

    #[test]
    fn empty_and_largest_payloads() {
        let p = build_udp(sa("10.0.0.1:1"), sa("10.0.0.2:2"), b"", 0).unwrap();
        assert_eq!(parse_udp(&p).unwrap().payload, b"");
        let big = vec![1u8; MAX_UDP_PAYLOAD];
        let p = build_udp(sa("10.0.0.1:1"), sa("10.0.0.2:2"), &big, 0).unwrap();
        assert_eq!(p.len(), 65_535);
        assert_eq!(parse_udp(&p).unwrap().payload.len(), MAX_UDP_PAYLOAD);
        assert!(build_udp(sa("10.0.0.1:1"), sa("10.0.0.2:2"), &vec![0; MAX_UDP_PAYLOAD + 1], 0).is_none());
    }

    #[test]
    fn hostile_packets_are_skipped_not_panics() {
        assert_eq!(parse_udp(&[]), Err(Skip::Malformed));
        assert_eq!(parse_udp(&[0x60; 40]), Err(Skip::Malformed), "IPv6");
        assert_eq!(parse_udp(&[0x45, 0, 0]), Err(Skip::Malformed));
        let good = build_udp(sa("10.0.0.1:1"), sa("10.0.0.2:2"), b"abc", 0).unwrap();
        // Total length beyond the buffer, and shorter than the header.
        let mut p = good.clone();
        p[2..4].copy_from_slice(&1000u16.to_be_bytes());
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        let mut p = good.clone();
        p[2..4].copy_from_slice(&10u16.to_be_bytes());
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        // IHL below 5 and beyond the packet.
        let mut p = good.clone();
        p[0] = 0x41;
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        let mut p = good.clone();
        p[0] = 0x4f;
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        // UDP length lies.
        let mut p = good.clone();
        p[24..26].copy_from_slice(&500u16.to_be_bytes());
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        let mut p = good.clone();
        p[24..26].copy_from_slice(&3u16.to_be_bytes());
        assert_eq!(parse_udp(&p), Err(Skip::Malformed));
        // Truncated UDP header.
        assert_eq!(parse_udp(&good[..24]), Err(Skip::Malformed));
        // Fragments and other protocols.
        let mut p = good.clone();
        p[6] = 0x20; // MF
        assert_eq!(parse_udp(&p), Err(Skip::Fragment));
        let mut p = good.clone();
        p[9] = 6;
        assert_eq!(parse_udp(&p), Err(Skip::NotUdp(6)));
        // Trailing bytes beyond the IP total length are ignored.
        let mut p = good.clone();
        p.extend_from_slice(&[9, 9, 9]);
        assert_eq!(parse_udp(&p).unwrap().payload, b"abc");
        // Every truncation of a valid packet is handled.
        for n in 0..good.len() {
            let _ = parse_udp(&good[..n]);
        }
    }

    #[test]
    fn icmp_unreachable_quotes_the_original() {
        let orig = build_udp(sa("172.17.0.2:40000"), sa("8.8.8.8:123"), b"0123456789", 1).unwrap();
        let icmp = build_icmp_unreachable(&orig, Ipv4Addr::new(8, 8, 8, 8), ICMP_ADMIN_PROHIBITED, 2).unwrap();
        assert_eq!(checksum(&icmp[..20]), 0);
        assert_eq!(icmp[9], PROTO_ICMP);
        assert_eq!(&icmp[12..16], &[8, 8, 8, 8]);
        assert_eq!(&icmp[16..20], &[172, 17, 0, 2]);
        assert_eq!(icmp[20], ICMP_UNREACHABLE);
        assert_eq!(icmp[21], ICMP_ADMIN_PROHIBITED);
        assert_eq!(checksum(&icmp[20..]), 0, "valid ICMP checksum");
        assert_eq!(&icmp[28..], &orig[..28], "IP header + 8 bytes quoted");
        assert!(build_icmp_unreachable(&[], Ipv4Addr::LOCALHOST, 3, 0).is_none());
        assert!(build_icmp_unreachable(&[0x60; 40], Ipv4Addr::LOCALHOST, 3, 0).is_none());
        // A short original quotes what there is.
        assert!(build_icmp_unreachable(&orig[..22], Ipv4Addr::LOCALHOST, 3, 0).is_some());
    }

    #[test]
    fn forwardable_destinations() {
        assert!(is_forwardable(Ipv4Addr::new(1, 1, 1, 1)));
        assert!(is_forwardable(Ipv4Addr::new(10, 200, 0, 1)));
        assert!(!is_forwardable(Ipv4Addr::new(224, 0, 0, 251)));
        assert!(!is_forwardable(Ipv4Addr::BROADCAST));
        assert!(!is_forwardable(Ipv4Addr::UNSPECIFIED));
        assert!(!is_forwardable(Ipv4Addr::new(0, 1, 2, 3)));
    }
}
