//! A streaming tar scanner that computes an order-independent manifest of an archive while the
//! bytes pass through ([`TarTee`]) or are drained ([`scan`]). Used to verify a volume copy:
//! the source archive is scanned on its way to the target, then the target volume is archived
//! again and scanned, and the two manifests must match.
//!
//! The manifest covers, per entry: path (without the first component, which is the archived
//! directory's own name), type, permission bits, uid, gid, mtime (not for directories: their
//! mtime changes as entries are extracted into them), link target, device numbers, xattrs and
//! the SHA-256 of regular file contents. Entries are combined with XOR, so the order (which
//! follows each filesystem's directory order) does not matter.
//!
//! Hard links: which name of a hard-linked group a tar writer stores as the file and which as
//! links depends on directory order, so a second, looser digest treats files and hard links
//! alike and adds contents separately. A copy whose strict digest differs but whose loose one
//! matches, with hard links present, is accepted ([`Verdict::SameButHardlinkOrder`]).
//!
//! Format support: ustar, GNU (long names `L`/`K`, base-256 numbers) and PAX (`x` records for
//! path, linkpath, size, uid, gid, mtime, `SCHILY.xattr.*`; `g` global headers are skipped).
//! Memory is bounded: one 512-byte header, PAX/long-name payloads up to 1 MiB.

use std::io::{self, Read};

use sha2::{Digest, Sha256};

const BLOCK: usize = 512;
const MAX_META: u64 = 1024 * 1024;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    /// Entries (files, dirs, links, devices…), metadata entries not counted.
    pub entries: u64,
    /// Regular files.
    pub files: u64,
    /// Bytes of regular file contents.
    pub bytes: u64,
    pub hardlinks: u64,
    strict: [u8; 32],
    loose_names: [u8; 32],
    loose_content: [u8; 32],
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    Same,
    SameButHardlinkOrder,
    Different,
}

impl Manifest {
    /// Hex digest of the strict accumulator plus counts (for the state file and reports).
    pub fn digest(&self) -> String {
        let mut h = Sha256::new();
        h.update(self.strict);
        h.update(self.entries.to_le_bytes());
        h.update(self.bytes.to_le_bytes());
        hex(&h.finalize())
    }

    pub fn compare(&self, other: &Manifest) -> Verdict {
        if self.entries != other.entries || self.files != other.files || self.bytes != other.bytes {
            return Verdict::Different;
        }
        if self.strict == other.strict {
            return Verdict::Same;
        }
        if (self.hardlinks > 0 || other.hardlinks > 0)
            && self.loose_names == other.loose_names
            && self.loose_content == other.loose_content
        {
            return Verdict::SameButHardlinkOrder;
        }
        Verdict::Different
    }
}

pub fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn xor_into(acc: &mut [u8; 32], d: &[u8]) {
    for (a, b) in acc.iter_mut().zip(d) {
        *a ^= b;
    }
}

#[derive(Debug, Default, Clone)]
struct Pending {
    path: Option<String>,
    linkpath: Option<String>,
    size: Option<u64>,
    uid: Option<u64>,
    gid: Option<u64>,
    mtime: Option<i64>,
    xattrs: Vec<(String, Vec<u8>)>,
}

#[derive(Debug, Clone)]
struct Entry {
    name: String,
    kind: u8,
    mode: u64,
    uid: u64,
    gid: u64,
    mtime: i64,
    link: String,
    dev: (u64, u64),
    xattrs: Vec<(String, Vec<u8>)>,
}

enum Data {
    /// A regular file's content being hashed.
    File(Box<Entry>, Sha256),
    /// PAX extended header (`x`), PAX global (`g`, discarded), GNU long name/link.
    Meta(u8, Vec<u8>),
    Skip,
}

enum State {
    Header,
    Data { left: u64, pad: u64, data: Data },
    End,
}

/// Incremental tar parser.
pub struct TarScanner {
    state: State,
    header: [u8; BLOCK],
    filled: usize,
    pending: Pending,
    manifest: Manifest,
    error: Option<String>,
    zero_blocks: u8,
    /// Content size of the entry being read.
    cur_size: u64,
}

impl Default for TarScanner {
    fn default() -> Self {
        Self::new()
    }
}

impl TarScanner {
    pub fn new() -> Self {
        Self {
            state: State::Header,
            header: [0; BLOCK],
            filled: 0,
            pending: Pending::default(),
            manifest: Manifest::default(),
            error: None,
            zero_blocks: 0,
            cur_size: 0,
        }
    }

    /// Feeds bytes. After a format error the scanner stops (see [`TarScanner::finish`]).
    pub fn feed(&mut self, mut buf: &[u8]) {
        while !buf.is_empty() && self.error.is_none() {
            match &mut self.state {
                State::End => return,
                State::Header => {
                    let take = (BLOCK - self.filled).min(buf.len());
                    let (head, rest) = buf.split_at(take);
                    if let Some(dst) = self.header.get_mut(self.filled..self.filled + take) {
                        dst.copy_from_slice(head);
                    }
                    self.filled += take;
                    buf = rest;
                    if self.filled == BLOCK {
                        self.filled = 0;
                        if let Err(e) = self.on_header() {
                            self.error = Some(e);
                        }
                    }
                }
                State::Data { left, pad, data } => {
                    if *left > 0 {
                        let take = usize::try_from(*left).unwrap_or(usize::MAX).min(buf.len());
                        let (chunk, rest) = buf.split_at(take);
                        match data {
                            Data::File(_, h) => h.update(chunk),
                            Data::Meta(_, v) => v.extend_from_slice(chunk),
                            Data::Skip => {}
                        }
                        *left -= take as u64;
                        buf = rest;
                    } else if *pad > 0 {
                        let take = usize::try_from(*pad).unwrap_or(usize::MAX).min(buf.len());
                        *pad -= take as u64;
                        buf = buf.get(take..).unwrap_or_default();
                    }
                    if let State::Data { left: 0, pad: 0, .. } = self.state {
                        self.end_data();
                    }
                }
            }
        }
    }

    /// The manifest, or the reason the archive could not be read. A stream that ends before
    /// its end-of-archive marker is an error.
    pub fn finish(self) -> Result<Manifest, String> {
        if let Some(e) = self.error {
            return Err(e);
        }
        match self.state {
            // Docker's archives end with two zero blocks; accept EOF right after the first too.
            State::End => Ok(self.manifest),
            State::Header if self.filled == 0 && self.zero_blocks > 0 => Ok(self.manifest),
            _ => Err("the archive ended early (truncated stream)".into()),
        }
    }

    fn on_header(&mut self) -> Result<(), String> {
        let h = self.header;
        if h.iter().all(|&b| b == 0) {
            self.zero_blocks += 1;
            if self.zero_blocks >= 2 {
                self.state = State::End;
            }
            return Ok(());
        }
        self.zero_blocks = 0;
        verify_checksum(&h)?;
        let kind = *h.get(156).unwrap_or(&0);
        let size = self.pending.size.take().map_or_else(|| num(field(&h, 124, 12)), Ok)?;
        let pad = (BLOCK as u64 - size % BLOCK as u64) % BLOCK as u64;
        self.cur_size = size;
        let data = match kind {
            b'x' | b'g' | b'L' | b'K' => {
                if size > MAX_META {
                    return Err(format!("tar metadata entry of {size} bytes is too large"));
                }
                Data::Meta(kind, Vec::new())
            }
            _ => {
                let entry = self.make_entry(&h, kind)?;
                if matches!(kind, b'0' | 0 | b'7') {
                    Data::File(Box::new(entry), Sha256::new())
                } else {
                    self.record(&entry, None, size);
                    Data::Skip
                }
            }
        };
        self.state = State::Data { left: size, pad, data };
        if size == 0 {
            self.end_data();
        }
        Ok(())
    }

    fn end_data(&mut self) {
        let state = std::mem::replace(&mut self.state, State::Header);
        let State::Data { data, .. } = state else {
            self.state = state;
            return;
        };
        match data {
            Data::File(entry, h) => {
                let content = h.finalize();
                let size = self.cur_size;
                self.record(&entry, Some(&content), size);
            }
            Data::Meta(b'x', v) => self.parse_pax(&v),
            Data::Meta(b'L', v) => self.pending.path = Some(cstr(&v)),
            Data::Meta(b'K', v) => self.pending.linkpath = Some(cstr(&v)),
            Data::Meta(..) | Data::Skip => {}
        }
    }

    fn make_entry(&mut self, h: &[u8; BLOCK], kind: u8) -> Result<Entry, String> {
        let p = std::mem::take(&mut self.pending);
        let name = match p.path {
            Some(n) => n,
            None => {
                let name = cstr(field(h, 0, 100));
                let magic = field(h, 257, 6);
                let prefix = if magic.starts_with(b"ustar") { cstr(field(h, 345, 155)) } else { String::new() };
                if prefix.is_empty() { name } else { format!("{prefix}/{name}") }
            }
        };
        Ok(Entry {
            name: normalize(&name),
            kind: match kind {
                0 | b'7' => b'0',
                k => k,
            },
            mode: num(field(h, 100, 8))? & 0o7777,
            uid: p.uid.map_or_else(|| num(field(h, 108, 8)), Ok)?,
            gid: p.gid.map_or_else(|| num(field(h, 116, 8)), Ok)?,
            mtime: p.mtime.map_or_else(|| num(field(h, 136, 12)).map(|v| i64::try_from(v).unwrap_or(i64::MAX)), Ok)?,
            link: normalize(&p.linkpath.unwrap_or_else(|| cstr(field(h, 157, 100)))),
            dev: if matches!(kind, b'3' | b'4') { (num(field(h, 329, 8))?, num(field(h, 337, 8))?) } else { (0, 0) },
            xattrs: {
                let mut x = p.xattrs;
                x.sort();
                x
            },
        })
    }

    fn parse_pax(&mut self, v: &[u8]) {
        // Records: "<len> <key>=<value>\n", len counts the whole record.
        let mut rest = v;
        while !rest.is_empty() {
            let Some(sp) = rest.iter().position(|&b| b == b' ') else { break };
            let Some(len) =
                std::str::from_utf8(rest.get(..sp).unwrap_or_default()).ok().and_then(|s| s.parse::<usize>().ok())
            else {
                break;
            };
            let Some(rec) = rest.get(sp + 1..len) else { break };
            rest = rest.get(len..).unwrap_or_default();
            let rec = rec.strip_suffix(b"\n").unwrap_or(rec);
            let Some(eq) = rec.iter().position(|&b| b == b'=') else { continue };
            let key = String::from_utf8_lossy(rec.get(..eq).unwrap_or_default()).to_string();
            let val = rec.get(eq + 1..).unwrap_or_default();
            let s = || String::from_utf8_lossy(val).to_string();
            match key.as_str() {
                "path" => self.pending.path = Some(s()),
                "linkpath" => self.pending.linkpath = Some(s()),
                "size" => self.pending.size = s().parse().ok(),
                "uid" => self.pending.uid = s().parse().ok(),
                "gid" => self.pending.gid = s().parse().ok(),
                "mtime" => self.pending.mtime = s().split('.').next().and_then(|t| t.parse().ok()),
                k if k.starts_with("SCHILY.xattr.") => {
                    let name = k.trim_start_matches("SCHILY.xattr.").to_string();
                    if self.pending.xattrs.len() < 1024 {
                        self.pending.xattrs.push((name, val.to_vec()));
                    }
                }
                _ => {}
            }
        }
    }

    fn record(&mut self, e: &Entry, content: Option<&[u8]>, size: u64) {
        let m = &mut self.manifest;
        m.entries += 1;
        let is_dir = e.kind == b'5';
        let mut meta = Sha256::new();
        meta.update(e.name.as_bytes());
        meta.update([0]);
        meta.update(e.mode.to_le_bytes());
        meta.update(e.uid.to_le_bytes());
        meta.update(e.gid.to_le_bytes());
        if !is_dir {
            meta.update(e.mtime.to_le_bytes());
        }
        meta.update(e.dev.0.to_le_bytes());
        meta.update(e.dev.1.to_le_bytes());
        for (k, v) in &e.xattrs {
            meta.update(k.as_bytes());
            meta.update([0]);
            meta.update((v.len() as u64).to_le_bytes());
            meta.update(v);
        }
        // Loose: files and hard links look alike; contents are added on their own.
        let mut loose = meta.clone();
        loose.update([if matches!(e.kind, b'0' | b'1') { b'f' } else { e.kind }]);
        if !matches!(e.kind, b'0' | b'1') {
            loose.update(e.link.as_bytes());
        }
        xor_into(&mut m.loose_names, &loose.finalize());
        // Strict: type, link target and content bound to the name.
        meta.update([e.kind]);
        meta.update(e.link.as_bytes());
        meta.update([0]);
        if let Some(c) = content {
            m.files += 1;
            m.bytes = m.bytes.saturating_add(size);
            meta.update(size.to_le_bytes());
            meta.update(c);
            let mut lc = Sha256::new();
            lc.update(size.to_le_bytes());
            lc.update(c);
            xor_into(&mut m.loose_content, &lc.finalize());
        }
        if e.kind == b'1' {
            m.hardlinks += 1;
        }
        xor_into(&mut m.strict, &meta.finalize());
    }
}

/// Removes the first path component (the archived directory's name), `./` and trailing `/`.
fn normalize(name: &str) -> String {
    let n = name.trim_start_matches("./").trim_start_matches('/').trim_end_matches('/');
    match n.split_once('/') {
        Some((_, rest)) => rest.to_string(),
        None => String::new(),
    }
}

fn field(h: &[u8; BLOCK], at: usize, len: usize) -> &[u8] {
    h.get(at..at + len).unwrap_or_default()
}

fn cstr(b: &[u8]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf8_lossy(b.get(..end).unwrap_or_default()).to_string()
}

/// Octal (NUL/space terminated) or GNU base-256 (high bit set) number.
fn num(b: &[u8]) -> Result<u64, String> {
    if let Some(&first) = b.first()
        && first & 0x80 != 0
    {
        if first & 0x40 != 0 {
            return Err("negative base-256 number in a tar header".into());
        }
        let mut v: u64 = u64::from(first & 0x3f);
        for &c in b.get(1..).unwrap_or_default() {
            v = v.checked_mul(256).and_then(|x| x.checked_add(u64::from(c))).ok_or("tar number overflows")?;
        }
        return Ok(v);
    }
    let s: String = b.iter().take_while(|&&c| c != 0).map(|&c| char::from(c)).collect();
    let s = s.trim();
    if s.is_empty() {
        return Ok(0);
    }
    u64::from_str_radix(s, 8).map_err(|_| format!("bad number {s:?} in a tar header"))
}

fn verify_checksum(h: &[u8; BLOCK]) -> Result<(), String> {
    let want = num(field(h, 148, 8))?;
    let sum: u64 =
        h.iter().enumerate().map(|(i, &b)| if (148..156).contains(&i) { u64::from(b' ') } else { u64::from(b) }).sum();
    if sum == want { Ok(()) } else { Err("bad tar header checksum (not a tar stream or corrupted)".into()) }
}

/// A reader that scans everything read through it.
pub struct TarTee<R> {
    inner: R,
    scanner: TarScanner,
}

impl<R: Read> TarTee<R> {
    pub fn new(inner: R) -> Self {
        Self { inner, scanner: TarScanner::new() }
    }

    pub fn finish(self) -> Result<Manifest, String> {
        self.scanner.finish()
    }
}

impl<R: Read> Read for TarTee<R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.inner.read(buf)?;
        self.scanner.feed(buf.get(..n).unwrap_or_default());
        Ok(n)
    }
}

/// Reads `r` to the end and returns its manifest; `progress` gets the running byte count.
pub fn scan(r: &mut dyn Read, progress: &mut dyn FnMut(u64)) -> Result<Manifest, String> {
    let mut s = TarScanner::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut total = 0u64;
    loop {
        let n = match r.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(format!("reading the archive: {e}")),
        };
        s.feed(buf.get(..n).unwrap_or_default());
        total = total.saturating_add(n as u64);
        progress(total);
    }
    s.finish()
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// Builds tar archives for tests (ustar headers, optional PAX records).
    #[derive(Default)]
    pub struct TarBuilder {
        pub out: Vec<u8>,
    }

    #[derive(Clone)]
    pub struct E<'a> {
        pub name: &'a str,
        pub kind: u8,
        pub mode: u64,
        pub uid: u64,
        pub gid: u64,
        pub mtime: u64,
        pub link: &'a str,
        pub data: &'a [u8],
        pub pax: Vec<(&'a str, &'a [u8])>,
    }

    impl<'a> E<'a> {
        pub fn file(name: &'a str, data: &'a [u8]) -> Self {
            E { name, kind: b'0', mode: 0o644, uid: 0, gid: 0, mtime: 1_700_000_000, link: "", data, pax: vec![] }
        }
        pub fn dir(name: &'a str) -> Self {
            E { kind: b'5', mode: 0o755, ..E::file(name, b"") }
        }
        pub fn link(name: &'a str, kind: u8, target: &'a str) -> Self {
            E { kind, link: target, mode: 0o777, ..E::file(name, b"") }
        }
    }

    fn octal(dst: &mut [u8], v: u64) {
        let s = format!("{:0width$o}\0", v, width = dst.len() - 1);
        dst.copy_from_slice(s.as_bytes());
    }

    impl TarBuilder {
        fn header(&mut self, name: &str, kind: u8, e: &E, size: u64) {
            let mut h = [0u8; 512];
            h[..name.len().min(100)].copy_from_slice(&name.as_bytes()[..name.len().min(100)]);
            octal(&mut h[100..108], e.mode);
            octal(&mut h[108..116], e.uid);
            octal(&mut h[116..124], e.gid);
            octal(&mut h[124..136], size);
            octal(&mut h[136..148], e.mtime);
            h[156] = kind;
            h[157..157 + e.link.len().min(100)].copy_from_slice(&e.link.as_bytes()[..e.link.len().min(100)]);
            h[257..263].copy_from_slice(b"ustar\0");
            h[263..265].copy_from_slice(b"00");
            h[148..156].copy_from_slice(b"        ");
            let sum: u64 = h.iter().map(|&b| u64::from(b)).sum();
            octal(&mut h[148..155], sum);
            h[155] = b' ';
            self.out.extend_from_slice(&h);
        }

        fn body(&mut self, data: &[u8]) {
            self.out.extend_from_slice(data);
            let pad = (512 - data.len() % 512) % 512;
            self.out.extend(std::iter::repeat_n(0u8, pad));
        }

        pub fn add(&mut self, e: E) -> &mut Self {
            if !e.pax.is_empty() {
                let mut recs = Vec::new();
                for (k, v) in &e.pax {
                    let body_len = 1 + k.len() + 1 + v.len() + 1;
                    let mut len = body_len + 1;
                    while format!("{len}").len() + body_len != len {
                        len = format!("{len}").len() + body_len;
                    }
                    recs.extend_from_slice(format!("{len} {k}=").as_bytes());
                    recs.extend_from_slice(v);
                    recs.push(b'\n');
                }
                self.header("PaxHeader", b'x', &E::file("", b""), recs.len() as u64);
                self.body(&recs);
            }
            self.header(e.name, e.kind, &e, e.data.len() as u64);
            self.body(e.data);
            self
        }

        pub fn finish(&mut self) -> Vec<u8> {
            self.out.extend(std::iter::repeat_n(0u8, 1024));
            std::mem::take(&mut self.out)
        }
    }

    fn manifest(bytes: &[u8]) -> Result<Manifest, String> {
        scan(&mut &bytes[..], &mut |_| {})
    }

    fn sample(order_reversed: bool, data: &[u8]) -> Vec<u8> {
        let mut entries = vec![
            E { mode: 0o700, uid: 999, gid: 999, ..E::dir("v/") },
            E { uid: 999, gid: 999, mode: 0o600, ..E::file("v/PG_VERSION", b"16\n") },
            E::file("v/base/1/big", data),
            E::link("v/latest", b'2', "PG_VERSION"),
            E { pax: vec![("SCHILY.xattr.user.k", b"v1"), ("mtime", b"1700000001.5")], ..E::file("v/x", b"xx") },
        ];
        if order_reversed {
            entries[1..].reverse();
        }
        let mut b = TarBuilder::default();
        for e in entries {
            b.add(e);
        }
        b.finish()
    }

    #[test]
    fn manifests_ignore_order_and_see_every_change() {
        let data = vec![7u8; 5000];
        let a = manifest(&sample(false, &data)).unwrap();
        let b = manifest(&sample(true, &data)).unwrap();
        assert_eq!((a.entries, a.files, a.bytes), (5, 3, 5005));
        assert_eq!(a.compare(&b), Verdict::Same);
        assert_eq!(a.digest(), b.digest());
        let mut other = data.clone();
        other[4999] = 8;
        assert_eq!(a.compare(&manifest(&sample(false, &other)).unwrap()), Verdict::Different);
        // Ownership of the volume root matters (Postgres refuses a data dir it does not own).
        let mut t = TarBuilder::default();
        t.add(E { mode: 0o700, uid: 0, gid: 999, ..E::dir("v/") });
        let wrong_owner = manifest(&t.finish()).unwrap();
        let mut t = TarBuilder::default();
        t.add(E { mode: 0o700, uid: 999, gid: 999, ..E::dir("v/") });
        assert_eq!(wrong_owner.compare(&manifest(&t.finish()).unwrap()), Verdict::Different);
        // The first component (the archived dir's name) does not matter.
        let mut t = TarBuilder::default();
        t.add(E { mode: 0o700, uid: 999, gid: 999, ..E::dir("data/") });
        let mut u = TarBuilder::default();
        u.add(E { mode: 0o700, uid: 999, gid: 999, ..E::dir("v/") });
        assert_eq!(manifest(&t.finish()).unwrap().compare(&manifest(&u.finish()).unwrap()), Verdict::Same);
    }

    #[test]
    fn xattrs_and_pax_overrides_count() {
        let mut a = TarBuilder::default();
        a.add(E { pax: vec![("SCHILY.xattr.user.k", b"v1")], ..E::file("v/f", b"x") });
        let mut b = TarBuilder::default();
        b.add(E { pax: vec![("SCHILY.xattr.user.k", b"v2")], ..E::file("v/f", b"x") });
        let mut c = TarBuilder::default();
        c.add(E { pax: vec![("uid", b"1000")], ..E::file("v/f", b"x") });
        let (a, b, c) =
            (manifest(&a.finish()).unwrap(), manifest(&b.finish()).unwrap(), manifest(&c.finish()).unwrap());
        assert_eq!(a.compare(&b), Verdict::Different);
        assert_eq!(a.compare(&c), Verdict::Different);
        // A long PAX path is used as the name.
        let long = format!("v/{}", "d/".repeat(80) + "f");
        let mut d = TarBuilder::default();
        d.add(E { pax: vec![("path", long.as_bytes())], ..E::file("v/short", b"x") });
        let mut e = TarBuilder::default();
        e.add(E { pax: vec![("path", long.as_bytes())], ..E::file("v/other", b"x") });
        assert_eq!(manifest(&d.finish()).unwrap().compare(&manifest(&e.finish()).unwrap()), Verdict::Same);
    }

    #[test]
    fn hardlink_order_is_tolerated_but_content_is_not() {
        let mut a = TarBuilder::default();
        // Hard link entries carry the file's metadata.
        let hl = |name, target| E { mode: 0o644, ..E::link(name, b'1', target) };
        a.add(E::file("v/a", b"same")).add(hl("v/b", "v/a"));
        let mut b = TarBuilder::default();
        b.add(E::file("v/b", b"same")).add(hl("v/a", "v/b"));
        let (ma, mb) = (manifest(&a.finish()).unwrap(), manifest(&b.finish()).unwrap());
        assert_eq!(ma.hardlinks, 1);
        assert_eq!(ma.compare(&mb), Verdict::SameButHardlinkOrder);
        let mut c = TarBuilder::default();
        c.add(E::file("v/b", b"diff")).add(hl("v/a", "v/b"));
        assert_eq!(ma.compare(&manifest(&c.finish()).unwrap()), Verdict::Different);
    }

    #[test]
    fn byte_by_byte_feeding_gives_the_same_manifest() {
        let tar = sample(false, &vec![3u8; 1500]);
        let whole = manifest(&tar).unwrap();
        let mut s = TarScanner::new();
        for b in &tar {
            s.feed(std::slice::from_ref(b));
        }
        assert_eq!(s.finish().unwrap(), whole);
        // The tee passes bytes through unchanged.
        let mut tee = TarTee::new(&tar[..]);
        let mut copy = Vec::new();
        tee.read_to_end(&mut copy).unwrap();
        assert_eq!(copy, tar);
        assert_eq!(tee.finish().unwrap(), whole);
    }

    #[test]
    fn truncated_or_garbage_streams_are_errors_not_panics() {
        let tar = sample(false, &vec![1u8; 3000]);
        for cut in [0, 100, 512, 1000, tar.len() - 1024 - 1] {
            assert!(manifest(&tar[..cut]).is_err(), "cut at {cut}");
        }
        assert!(manifest(&vec![0x41u8; 4096]).is_err());
        // Huge PAX metadata is refused, not buffered.
        let mut h = TarBuilder::default();
        h.header("PaxHeader", b'x', &E::file("", b""), 2 * 1024 * 1024);
        assert!(manifest(&h.out).is_err());
        // Arbitrary bytes never panic.
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for len in [1usize, 511, 512, 513, 2048, 5000] {
            let junk: Vec<u8> = (0..len)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    x as u8
                })
                .collect();
            let _ = manifest(&junk);
        }
    }

    #[test]
    fn base256_numbers() {
        assert_eq!(num(&[0x80, 0, 0, 0, 0, 0, 1, 0]).unwrap(), 256);
        assert!(num(&[0xC0, 0, 0, 0]).is_err());
        assert_eq!(num(b"0000644\0").unwrap(), 0o644);
        assert_eq!(num(b"       \0").unwrap(), 0);
        assert!(num(b"99x").is_err());
    }
}
