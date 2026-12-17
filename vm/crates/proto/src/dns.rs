//! Just enough of the DNS wire format (RFC 1035) for the engine's resolver: parse a one-question
//! query, build an answer with A records, or an error response.
//!
//! The guest's DNS server forwards every query to the host daemon, which answers A queries with
//! the host's own resolver (so VPN split DNS and `/etc/hosts` work like they do for host apps),
//! answers AAAA with no records (the guest uplink is IPv4 only, so v6 answers would only cause
//! failed connects), and forwards other types upstream verbatim.

use std::net::Ipv4Addr;

pub const TYPE_A: u16 = 1;
pub const TYPE_AAAA: u16 = 28;
pub const CLASS_IN: u16 = 1;

pub const RCODE_NOERROR: u8 = 0;
pub const RCODE_FORMERR: u8 = 1;
pub const RCODE_SERVFAIL: u8 = 2;
pub const RCODE_NXDOMAIN: u8 = 3;
pub const RCODE_NOTIMP: u8 = 4;
pub const RCODE_REFUSED: u8 = 5;

const HEADER_LEN: usize = 12;
const MAX_NAME: usize = 255;

/// A parsed single-question query.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Query {
    pub id: u16,
    /// Recursion desired flag (echoed back).
    pub rd: bool,
    /// Lowercased name without the trailing dot.
    pub name: String,
    pub qtype: u16,
    pub qclass: u16,
    /// The question section bytes, copied verbatim into responses.
    question: Vec<u8>,
}

/// Why a packet is not a query we can answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DnsError {
    /// Shorter than a header: nothing can be answered.
    TooShort,
    /// Has a header (so it can get a FORMERR/NOTIMP response) but is not a plain query.
    Unsupported { id: u16, rcode: u8 },
}

fn u16_at(p: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes([*p.get(at)?, *p.get(at.checked_add(1)?)?]))
}

/// Parses a standard query with exactly one question.
pub fn parse_query(packet: &[u8]) -> Result<Query, DnsError> {
    let id = u16_at(packet, 0).ok_or(DnsError::TooShort)?;
    let flags = u16_at(packet, 2).ok_or(DnsError::TooShort)?;
    let qdcount = u16_at(packet, 4).ok_or(DnsError::TooShort)?;
    if packet.len() < HEADER_LEN {
        return Err(DnsError::TooShort);
    }
    let formerr = DnsError::Unsupported { id, rcode: RCODE_FORMERR };
    let is_response = flags & 0x8000 != 0;
    let opcode = (flags >> 11) & 0x0f;
    if is_response {
        return Err(formerr);
    }
    if opcode != 0 {
        return Err(DnsError::Unsupported { id, rcode: RCODE_NOTIMP });
    }
    if qdcount != 1 {
        return Err(formerr);
    }
    let mut at = HEADER_LEN;
    let mut labels: Vec<String> = Vec::new();
    let mut name_len = 0usize;
    loop {
        let len = usize::from(*packet.get(at).ok_or(formerr.clone())?);
        at += 1;
        if len == 0 {
            break;
        }
        if len > 63 {
            // Compression pointers never appear in a query's question; anything else is bogus.
            return Err(formerr);
        }
        let end = at.checked_add(len).ok_or(formerr.clone())?;
        let label = packet.get(at..end).ok_or(formerr.clone())?;
        name_len = name_len.saturating_add(len + 1);
        if name_len > MAX_NAME {
            return Err(formerr);
        }
        labels.push(String::from_utf8_lossy(label).to_ascii_lowercase());
        at = end;
    }
    let qtype = u16_at(packet, at).ok_or(formerr.clone())?;
    let qclass = u16_at(packet, at + 2).ok_or(formerr.clone())?;
    let question = packet.get(HEADER_LEN..at + 4).ok_or(formerr)?.to_vec();
    Ok(Query { id, rd: flags & 0x0100 != 0, name: labels.join("."), qtype, qclass, question })
}

fn header(id: u16, rd: bool, rcode: u8, qdcount: u16, ancount: u16) -> [u8; HEADER_LEN] {
    // QR=1, opcode 0, AA=0, TC=0, RD echoed, RA=1.
    let mut flags: u16 = 0x8000 | 0x0080 | u16::from(rcode & 0x0f);
    if rd {
        flags |= 0x0100;
    }
    let mut h = [0u8; HEADER_LEN];
    h[0..2].copy_from_slice(&id.to_be_bytes());
    h[2..4].copy_from_slice(&flags.to_be_bytes());
    h[4..6].copy_from_slice(&qdcount.to_be_bytes());
    h[6..8].copy_from_slice(&ancount.to_be_bytes());
    h
}

/// A response to `q` with the given A records (ignored unless the query is A/IN).
pub fn answer_a(q: &Query, addrs: &[Ipv4Addr], ttl: u32) -> Vec<u8> {
    let records: Vec<&Ipv4Addr> =
        if q.qtype == TYPE_A && q.qclass == CLASS_IN { addrs.iter().take(32).collect() } else { Vec::new() };
    let count = u16::try_from(records.len()).unwrap_or(0);
    let mut out = Vec::with_capacity(HEADER_LEN + q.question.len() + records.len() * 16);
    out.extend_from_slice(&header(q.id, q.rd, RCODE_NOERROR, 1, count));
    out.extend_from_slice(&q.question);
    for ip in records {
        out.extend_from_slice(&[0xc0, 0x0c]); // pointer to the question name
        out.extend_from_slice(&TYPE_A.to_be_bytes());
        out.extend_from_slice(&CLASS_IN.to_be_bytes());
        out.extend_from_slice(&ttl.to_be_bytes());
        out.extend_from_slice(&4u16.to_be_bytes());
        out.extend_from_slice(&ip.octets());
    }
    out
}

/// An error (or empty NOERROR) response to `q`.
pub fn error_for(q: &Query, rcode: u8) -> Vec<u8> {
    let mut out = header(q.id, q.rd, rcode, 1, 0).to_vec();
    out.extend_from_slice(&q.question);
    out
}

/// A header-only error response for a packet that could not be parsed; `None` if it has no
/// header to answer.
pub fn error_for_packet(packet: &[u8], rcode: u8) -> Option<Vec<u8>> {
    let id = u16_at(packet, 0)?;
    let rd = u16_at(packet, 2).is_some_and(|f| f & 0x0100 != 0);
    Some(header(id, rd, rcode, 0, 0).to_vec())
}

/// The response code of a response packet.
pub fn rcode_of(packet: &[u8]) -> Option<u8> {
    Some((u16_at(packet, 2)? & 0x0f) as u8)
}

/// The A records in a response built by [`answer_a`] (for tests and diagnostics).
pub fn a_records(packet: &[u8]) -> Vec<Ipv4Addr> {
    let Ok(q) = parse_question_of_response(packet) else { return Vec::new() };
    let ancount = u16_at(packet, 6).unwrap_or(0);
    let mut at = HEADER_LEN + q;
    let mut out = Vec::new();
    for _ in 0..ancount {
        // Only handles the pointer form we emit.
        let (Some(rtype), Some(rdlen)) = (u16_at(packet, at + 2), u16_at(packet, at + 10)) else { break };
        let data = at + 12;
        if rtype == TYPE_A
            && rdlen == 4
            && let Some(o) = packet.get(data..data + 4)
        {
            out.push(Ipv4Addr::new(o[0], o[1], o[2], o[3]));
        }
        at = data + usize::from(rdlen);
    }
    out
}

fn parse_question_of_response(packet: &[u8]) -> Result<usize, ()> {
    let mut at = HEADER_LEN;
    loop {
        let len = usize::from(*packet.get(at).ok_or(())?);
        at += 1;
        if len == 0 {
            break;
        }
        at += len;
    }
    Ok(at + 4 - HEADER_LEN)
}

/// Builds a query packet (used by tests and the CLI's diagnostics).
pub fn build_query(id: u16, name: &str, qtype: u16) -> Vec<u8> {
    let mut out = vec![0u8; HEADER_LEN];
    out[0..2].copy_from_slice(&id.to_be_bytes());
    out[2..4].copy_from_slice(&0x0100u16.to_be_bytes());
    out[4..6].copy_from_slice(&1u16.to_be_bytes());
    for label in name.trim_end_matches('.').split('.').filter(|l| !l.is_empty()) {
        let bytes = label.as_bytes();
        let len = bytes.len().min(63);
        out.push(len as u8);
        out.extend_from_slice(bytes.get(..len).unwrap_or_default());
    }
    out.push(0);
    out.extend_from_slice(&qtype.to_be_bytes());
    out.extend_from_slice(&CLASS_IN.to_be_bytes());
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_a_query() {
        let p = build_query(0x1234, "Example.COM.", TYPE_A);
        let q = parse_query(&p).unwrap();
        assert_eq!(q.id, 0x1234);
        assert!(q.rd);
        assert_eq!(q.name, "example.com");
        assert_eq!((q.qtype, q.qclass), (TYPE_A, CLASS_IN));
    }

    #[test]
    fn answers_a_with_records() {
        let q = parse_query(&build_query(7, "host.docker.internal", TYPE_A)).unwrap();
        let ips = [Ipv4Addr::new(10, 200, 0, 1), Ipv4Addr::new(1, 2, 3, 4)];
        let r = answer_a(&q, &ips, 30);
        assert_eq!(u16_at(&r, 0), Some(7));
        assert_eq!(rcode_of(&r), Some(RCODE_NOERROR));
        assert_eq!(u16_at(&r, 2).unwrap() & 0x8000, 0x8000);
        assert_eq!(a_records(&r), ips);
    }

    #[test]
    fn aaaa_gets_an_empty_answer() {
        let q = parse_query(&build_query(9, "example.com", TYPE_AAAA)).unwrap();
        let r = answer_a(&q, &[Ipv4Addr::LOCALHOST], 30);
        assert_eq!(u16_at(&r, 6), Some(0));
        assert_eq!(rcode_of(&r), Some(RCODE_NOERROR));
    }

    #[test]
    fn errors_echo_the_question() {
        let q = parse_query(&build_query(3, "nope.invalid", TYPE_A)).unwrap();
        let r = error_for(&q, RCODE_NXDOMAIN);
        assert_eq!(rcode_of(&r), Some(RCODE_NXDOMAIN));
        assert_eq!(u16_at(&r, 4), Some(1));
        assert!(r.ends_with(&q.question));
    }

    #[test]
    fn hostile_packets_do_not_panic() {
        assert_eq!(parse_query(&[]), Err(DnsError::TooShort));
        assert_eq!(parse_query(&[1, 2, 3]), Err(DnsError::TooShort));
        // Header claims one question but there is none.
        let mut p = vec![0u8; 12];
        p[5] = 1;
        assert!(matches!(parse_query(&p), Err(DnsError::Unsupported { rcode: RCODE_FORMERR, .. })));
        // Compression pointer in a question.
        let mut p = build_query(1, "a.b", TYPE_A);
        p[12] = 0xc0;
        assert!(parse_query(&p).is_err());
        // Label running past the end.
        let mut p = build_query(1, "abc", TYPE_A);
        p.truncate(14);
        assert!(parse_query(&p).is_err());
        // A response is not a query; a non-zero opcode is not implemented.
        let mut p = build_query(1, "a", TYPE_A);
        p[2] |= 0x80;
        assert!(parse_query(&p).is_err());
        let mut p = build_query(1, "a", TYPE_A);
        p[2] |= 0x28;
        assert_eq!(parse_query(&p), Err(DnsError::Unsupported { id: 1, rcode: RCODE_NOTIMP }));
        // Overlong names.
        let long = (0..40).map(|_| "abcdefgh").collect::<Vec<_>>().join(".");
        assert!(parse_query(&build_query(1, &long, TYPE_A)).is_err());
        assert_eq!(error_for_packet(&[0], RCODE_SERVFAIL), None);
        assert_eq!(rcode_of(&error_for_packet(&[0, 5, 1, 0], RCODE_SERVFAIL).unwrap()), Some(RCODE_SERVFAIL));
        assert!(a_records(&[1, 2]).is_empty());
    }
}
