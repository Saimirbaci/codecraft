//! Streams the complete lines of a file from an offset, a chunk at a time, never holding more than
//! one line (capped) in memory.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// Lines longer than this are skipped without being buffered (tool outputs, pasted files).
pub const MAX_LINE: usize = 8 << 20;
const CHUNK: usize = 256 << 10;

/// What one read did.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ReadStats {
    /// The offset after the last complete line: the next read starts here. A trailing line without
    /// a newline (being written) is left for the next read.
    pub offset: u64,
    pub bytes: u64,
    pub lines: u64,
    pub skipped_long: u64,
}

/// Calls `f` with each complete line (without the newline) between `start` and `end` (the length
/// seen when the scan began; bytes appended meanwhile wait for the next scan).
pub fn read_lines(
    path: &Path,
    start: u64,
    end: u64,
    max_line: usize,
    mut f: impl FnMut(&[u8]),
) -> std::io::Result<ReadStats> {
    let mut stats = ReadStats { offset: start, ..ReadStats::default() };
    if end <= start {
        return Ok(stats);
    }
    let mut file = File::open(path)?;
    file.seek(SeekFrom::Start(start))?;
    let mut reader = file.take(end - start);
    let mut chunk = vec![0u8; CHUNK];
    let mut line: Vec<u8> = Vec::new();
    // True while discarding the rest of a line that went over `max_line`.
    let mut skipping = false;
    let mut pos = start;
    loop {
        let n = match reader.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => n,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        stats.bytes = stats.bytes.saturating_add(n as u64);
        let data = chunk.get(..n).unwrap_or_default();
        let mut from = 0;
        while from < data.len() {
            let rest = data.get(from..).unwrap_or_default();
            match rest.iter().position(|b| *b == b'\n') {
                Some(i) => {
                    let piece = rest.get(..i).unwrap_or_default();
                    if skipping {
                        skipping = false;
                        stats.skipped_long += 1;
                    } else if line.is_empty() {
                        stats.lines += 1;
                        f(trim_cr(piece));
                    } else if line.len().saturating_add(piece.len()) > max_line {
                        stats.skipped_long += 1;
                    } else {
                        line.extend_from_slice(piece);
                        stats.lines += 1;
                        f(trim_cr(&line));
                    }
                    line.clear();
                    from += i + 1;
                    pos = pos.saturating_add((i + 1) as u64);
                    stats.offset = pos;
                }
                None => {
                    if !skipping {
                        if line.len().saturating_add(rest.len()) > max_line {
                            skipping = true;
                            line = Vec::new();
                        } else {
                            line.extend_from_slice(rest);
                        }
                    }
                    pos = pos.saturating_add(rest.len() as u64);
                    from = data.len();
                }
            }
        }
    }
    // A partial last line (no newline yet) is not consumed, unless it is one being skipped:
    // then the offset stays before it too, and the next scan skips it again (cheaply).
    Ok(stats)
}

fn trim_cr(l: &[u8]) -> &[u8] {
    l.strip_suffix(b"\r").unwrap_or(l)
}

/// True when `needle` occurs in `hay`. Scans for the needle's rarest byte (JSON is full of quotes
/// and common letters), then compares around it: history lines are megabytes, most of them not
/// the ones wanted.
pub fn contains(hay: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() {
        return true;
    }
    if needle.len() > hay.len() {
        return false;
    }
    let (at, rare) = needle.iter().enumerate().max_by_key(|(_, b)| rarity(**b)).map_or((0, 0), |(i, b)| (i, *b));
    // Candidate positions of the rare byte: from `at` (room before it) to the last that fits.
    let last = hay.len() - needle.len() + at;
    let mut i = at;
    while i <= last {
        let Some(p) = hay.get(i..=last).and_then(|h| h.iter().position(|b| *b == rare)) else { return false };
        let pos = i + p;
        let start = pos - at;
        if hay.get(start..start + needle.len()) == Some(needle) {
            return true;
        }
        i = pos + 1;
    }
    false
}

/// Higher is rarer in JSON text.
fn rarity(b: u8) -> u8 {
    match b {
        b'"' | b' ' | b':' | b',' | b'e' | b't' | b'a' | b'o' | b'i' | b'n' | b's' | b'r' => 0,
        b'h' | b'l' | b'd' | b'c' | b'u' | b'm' | b'_' | b'{' | b'}' => 1,
        b'f' | b'p' | b'g' | b'w' | b'y' | b'b' | b'v' | b'.' | b'-' => 2,
        b'k' | b'x' | b'j' | b'q' | b'z' => 3,
        b'A'..=b'Z' => 4,
        _ => 1,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    fn collect(path: &Path, start: u64, max: usize) -> (Vec<String>, ReadStats) {
        let end = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
        let mut out = Vec::new();
        let st = read_lines(path, start, end, max, |l| out.push(String::from_utf8_lossy(l).into_owned())).unwrap();
        (out, st)
    }

    #[test]
    fn reads_complete_lines_and_resumes_after_appends() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("a.jsonl");
        std::fs::write(&p, b"one\r\ntwo\nthr").unwrap();
        let (lines, st) = collect(&p, 0, MAX_LINE);
        assert_eq!(lines, ["one", "two"]);
        assert_eq!(st.offset, 9, "the partial line is left for later");
        std::fs::OpenOptions::new().append(true).open(&p).unwrap().write_all(b"ee\nfour\n").unwrap();
        let (lines, st2) = collect(&p, st.offset, MAX_LINE);
        assert_eq!(lines, ["three", "four"]);
        assert_eq!(st2.offset, std::fs::metadata(&p).unwrap().len());
        let (lines, _) = collect(&p, st2.offset, MAX_LINE);
        assert!(lines.is_empty());
    }

    #[test]
    fn long_lines_are_skipped_across_chunks() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("b.jsonl");
        let mut data = b"short\n".to_vec();
        data.extend(std::iter::repeat_n(b'x', CHUNK * 3 + 17));
        data.extend_from_slice(b"\nafter\n");
        std::fs::write(&p, &data).unwrap();
        let (lines, st) = collect(&p, 0, 1000);
        assert_eq!(lines, ["short", "after"]);
        assert_eq!(st.skipped_long, 1);
        assert_eq!(st.offset, data.len() as u64);
        // A line just under the cap spanning chunks is kept.
        let mut data = vec![b'y'; CHUNK + 10];
        data.push(b'\n');
        std::fs::write(&p, &data).unwrap();
        let (lines, _) = collect(&p, 0, CHUNK + 10);
        assert_eq!(lines.len(), 1);
        assert_eq!(lines.first().map(String::len), Some(CHUNK + 10));
    }

    #[test]
    fn substring_search() {
        assert!(contains(b"{\"type\":\"assistant\"}", b"\"assistant\""));
        assert!(!contains(b"assistan", b"assistant"));
        assert!(contains(b"aab", b"ab"));
        assert!(contains(b"x", b""));
        assert!(!contains(b"", b"x"));
        assert!(contains(b"turn_completed", b"turn_completed"));
        assert!(contains(b"xxturn_completed", b"turn_completed"));
        assert!(!contains(b"turn_complete", b"turn_completed"));
        assert!(contains(b"kk\"token_count\"", b"token_count"));
        assert!(!contains(b"k_tokenxcount", b"token_count"));
    }
}
