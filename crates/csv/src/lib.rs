//! CSV and TSV tables of any size, for CodeCraft's table editor.
//!
//! A file is never read whole. [`IndexBuilder`] scans it once (on a worker thread, a chunk at a
//! time) and keeps the byte offset of every [`STRIDE`]th record, a few bytes per thousand rows.
//! [`read_block`] then parses one block of rows on demand. Edits live in an [`Edits`] overlay
//! (changed cells, inserted and deleted rows and columns) over the file, and [`save`] streams the
//! file through the overlay into a new file: records nobody touched are copied byte for byte, so
//! their quoting, spacing and line endings stay as they were.
//!
//! The record grammar is RFC 4180, leniently: a field that starts with the quote character is
//! quoted (doubled quotes inside are one quote, line breaks are data); a quote anywhere else is
//! data (`12" pipe`); records end at `\n` or `\r\n`; a lone `\r` is data. The indexer and the
//! parser share one state machine ([`Scanner`]), so they always agree on where records start.

#![forbid(unsafe_code)]

mod edits;
mod find;
pub mod save;

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

pub use edits::{ColId, Edits, RowRef};
pub use find::{Hit, find};
pub use save::{SaveError, save, write_record};

/// Records between two index checkpoints (and rows per block read).
pub const STRIDE: u64 = 512;
/// Largest block of rows read at once; a block over this (a runaway quoted field) is refused.
pub const MAX_BLOCK_BYTES: u64 = 256 << 20;
/// Characters of one field kept for display; the rest is cut (saving uses the file's bytes).
pub const MAX_FIELD_CHARS: usize = 100_000;

/// How fields are separated and quoted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Dialect {
    pub delimiter: u8,
    pub quote: u8,
}

impl Default for Dialect {
    fn default() -> Self {
        Self { delimiter: b',', quote: b'"' }
    }
}

impl Dialect {
    pub fn with_delimiter(delimiter: u8) -> Self {
        Self { delimiter, ..Self::default() }
    }

    /// A short name for the delimiter (`,` `;` `tab` `|` or the character).
    pub fn delimiter_name(&self) -> String {
        match self.delimiter {
            b'\t' => "tab".into(),
            d => char::from(d).to_string(),
        }
    }
}

/// The delimiters [`sniff`] considers.
pub const DELIMITERS: [u8; 4] = *b",;\t|";

/// Guess the dialect from the start of a file: `.tsv`/`.tab` are tab-separated; otherwise the
/// candidate that splits the first lines into the same number (> 1) of fields most consistently.
pub fn sniff(sample: &[u8], extension: Option<&str>) -> Dialect {
    let ext = extension.map(str::to_ascii_lowercase);
    if matches!(ext.as_deref(), Some("tsv" | "tab")) {
        return Dialect::with_delimiter(b'\t');
    }
    let sample = strip_bom(sample);
    let mut best = (0usize, 0usize, b',');
    for d in DELIMITERS {
        let dialect = Dialect::with_delimiter(d);
        let counts: Vec<usize> = Records::new(sample, dialect).take(30).map(|r| r.fields.len()).collect();
        // A last line cut by the sample's end may be short: judge it only if it is alone.
        let judged = if counts.len() > 1 { counts.get(..counts.len() - 1).unwrap_or(&counts) } else { counts.as_slice() };
        let Some(&first) = judged.first() else { continue };
        if first < 2 {
            continue;
        }
        let same = judged.iter().filter(|c| **c == first).count();
        // More consistent lines first, then more fields; ties keep the earlier (comma first).
        if (same, first) > (best.0, best.1) {
            best = (same, first, d);
        }
    }
    Dialect::with_delimiter(best.2)
}

/// The UTF-8 byte order mark.
pub const BOM: &[u8] = b"\xEF\xBB\xBF";

fn strip_bom(b: &[u8]) -> &[u8] {
    b.strip_prefix(BOM).unwrap_or(b)
}

// ------------------------------------------------------------------------------ scanning

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    FieldStart,
    Unquoted,
    Quoted,
    /// A quote inside a quoted field: the field's end or the first of a doubled quote.
    QuoteInQuoted,
    /// A `\r` outside quotes: a record end if `\n` follows, else data.
    Cr { quoted_field: bool },
}

/// What one byte did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// Part of a field (or of a terminator).
    None,
    /// The byte is field data (`push` it).
    Data(u8),
    /// `\r` held back turned out to be data: push `\r`, then this byte (if any).
    CrData(Option<u8>),
    /// `\r` held back was data, and this byte (a delimiter) ended the field: push `\r`, end it.
    CrDataFieldEnd,
    /// A field ended (at a delimiter).
    FieldEnd,
    /// The record ended with this byte (its `\n`).
    RecordEnd,
}

/// The record state machine shared by the indexer, the parser and the saver.
#[derive(Clone, Copy, Debug)]
pub struct Scanner {
    d: Dialect,
    state: State,
    /// Bytes seen since the record started (0: between records).
    pub record_bytes: u64,
}

impl Scanner {
    pub fn new(d: Dialect) -> Self {
        Self { d, state: State::FieldStart, record_bytes: 0 }
    }

    /// Feed one byte.
    #[inline]
    pub fn step(&mut self, b: u8) -> Step {
        self.record_bytes += 1;
        let d = self.d;
        match self.state {
            State::FieldStart | State::Unquoted => {
                if self.state == State::FieldStart && b == d.quote {
                    self.state = State::Quoted;
                    Step::None
                } else if b == d.delimiter {
                    self.state = State::FieldStart;
                    Step::FieldEnd
                } else if b == b'\n' {
                    self.end_record()
                } else if b == b'\r' {
                    self.state = State::Cr { quoted_field: false };
                    Step::None
                } else {
                    self.state = State::Unquoted;
                    Step::Data(b)
                }
            }
            State::Quoted => {
                if b == d.quote {
                    self.state = State::QuoteInQuoted;
                    Step::None
                } else {
                    Step::Data(b)
                }
            }
            State::QuoteInQuoted => {
                if b == d.quote {
                    self.state = State::Quoted;
                    Step::Data(b)
                } else if b == d.delimiter {
                    self.state = State::FieldStart;
                    Step::FieldEnd
                } else if b == b'\n' {
                    self.end_record()
                } else if b == b'\r' {
                    self.state = State::Cr { quoted_field: true };
                    Step::None
                } else {
                    // `"ab"c`: lenient, the rest is data.
                    self.state = State::Unquoted;
                    Step::Data(b)
                }
            }
            State::Cr { quoted_field } => {
                if b == b'\n' {
                    return self.end_record();
                }
                // A lone `\r` is data; this byte continues the (now unquoted) field.
                let _ = quoted_field;
                self.state = State::Unquoted;
                if b == d.delimiter {
                    self.state = State::FieldStart;
                    return Step::CrDataFieldEnd;
                }
                if b == b'\r' {
                    self.state = State::Cr { quoted_field: false };
                    return Step::CrData(None);
                }
                Step::CrData(Some(b))
            }
        }
    }

    fn end_record(&mut self) -> Step {
        self.state = State::FieldStart;
        self.record_bytes = 0;
        Step::RecordEnd
    }

    /// The input ended: whether a record was in progress (it ends here). A held `\r` is data.
    pub fn finish(&mut self) -> bool {
        let open = self.record_bytes > 0;
        self.state = State::FieldStart;
        self.record_bytes = 0;
        open
    }

    /// Whether the scanner holds back a `\r` (the caller pushes it as data at the end).
    pub fn pending_cr(&self) -> bool {
        matches!(self.state, State::Cr { .. })
    }

    /// Whether the scanner is between records.
    pub fn at_record_start(&self) -> bool {
        self.record_bytes == 0
    }
}

// ------------------------------------------------------------------------------ parsing

/// A parsed record: its fields and where it is in the input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Record {
    pub fields: Vec<String>,
    /// Byte range of the record in the input, terminator included.
    pub start: usize,
    pub end: usize,
}

/// The records of a complete input (a block, a sample).
pub struct Records<'a> {
    buf: &'a [u8],
    pos: usize,
    d: Dialect,
    /// Cut long fields to [`MAX_FIELD_CHARS`] (display); off for saving.
    cut: bool,
}

impl<'a> Records<'a> {
    /// Records for display: very long fields are cut.
    pub fn new(buf: &'a [u8], d: Dialect) -> Self {
        Self { buf, pos: 0, d, cut: true }
    }

    /// Records with every field whole.
    pub fn full(buf: &'a [u8], d: Dialect) -> Self {
        Self { buf, pos: 0, d, cut: false }
    }
}

impl Iterator for Records<'_> {
    type Item = Record;

    fn next(&mut self) -> Option<Record> {
        if self.pos >= self.buf.len() {
            return None;
        }
        let start = self.pos;
        let mut scanner = Scanner::new(self.d);
        let mut fields = Vec::new();
        let mut field: Vec<u8> = Vec::new();
        let cut = self.cut;
        let rest = self.buf.get(start..).unwrap_or_default();
        for (i, &b) in rest.iter().enumerate() {
            match scanner.step(b) {
                Step::None => {}
                Step::Data(x) => push(cut, &mut field, x),
                Step::CrDataFieldEnd => {
                    push(cut, &mut field, b'\r');
                    fields.push(text(cut, &field));
                    field.clear();
                }
                Step::CrData(x) => {
                    push(cut, &mut field, b'\r');
                    if let Some(x) = x {
                        push(cut, &mut field, x);
                    }
                }
                Step::FieldEnd => {
                    fields.push(text(cut, &field));
                    field.clear();
                }
                Step::RecordEnd => {
                    fields.push(text(cut, &field));
                    self.pos = start + i + 1;
                    return Some(Record { fields, start, end: self.pos });
                }
            }
        }
        if scanner.pending_cr() {
            push(cut, &mut field, b'\r');
        }
        fields.push(text(cut, &field));
        self.pos = self.buf.len();
        Some(Record { fields, start, end: self.pos })
    }
}

#[inline]
fn push(cut: bool, field: &mut Vec<u8>, b: u8) {
    // For display keep at most a few bytes per shown char (the field is cut anyway).
    if !cut || field.len() < MAX_FIELD_CHARS * 4 {
        field.push(b);
    }
}

fn text(cut: bool, field: &[u8]) -> String {
    let s = String::from_utf8_lossy(field);
    if cut && s.chars().nth(MAX_FIELD_CHARS).is_some() { s.chars().take(MAX_FIELD_CHARS).collect() } else { s.into_owned() }
}

// ------------------------------------------------------------------------------ indexing

/// Where the records are: the offset of every [`STRIDE`]th record, and totals.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Index {
    /// `checkpoints[k]` is the byte offset of record `k * STRIDE`.
    pub checkpoints: Vec<u64>,
    /// Records found so far (all of them once `done`).
    pub rows: u64,
    /// Most fields in a record so far.
    pub max_fields: usize,
    /// Bytes scanned so far, and the file's size.
    pub scanned: u64,
    pub total: u64,
    pub done: bool,
    /// The first record's terminator was `\r\n`.
    pub crlf: bool,
    /// The file ends with a record terminator (or is empty).
    pub ends_with_newline: bool,
    /// The file starts with a UTF-8 byte order mark (records start after it).
    pub bom: bool,
}

impl Index {
    /// The byte range of the block holding record `block * STRIDE`, if known.
    pub fn block_range(&self, block: u64) -> Option<(u64, u64)> {
        let start = *self.checkpoints.get(usize::try_from(block).ok()?)?;
        let end = match self.checkpoints.get(usize::try_from(block + 1).ok()?) {
            Some(e) => *e,
            None if self.done => self.total,
            // The last indexed rows of a scan in progress: up to where it got.
            None => self.scanned,
        };
        Some((start, end.max(start)))
    }

    /// Rows in block `block` (the last one may be short).
    pub fn block_rows(&self, block: u64) -> u64 {
        self.rows.saturating_sub(block.saturating_mul(STRIDE)).min(STRIDE)
    }

    /// The totals without the checkpoints.
    pub fn totals(&self) -> Index {
        // The other fields are all `Copy`.
        Index { checkpoints: Vec::new(), ..*self }
    }

    /// Progress of the scan, 0.0 to 1.0.
    pub fn progress(&self) -> f32 {
        if self.done || self.total == 0 { 1.0 } else { (self.scanned as f64 / self.total as f64) as f32 }
    }
}

/// Builds an [`Index`] from a file fed in chunks.
pub struct IndexBuilder {
    pub index: Index,
    scanner: Scanner,
    pos: u64,
    fields: usize,
    first_record: bool,
    last_byte: Option<u8>,
    prev_byte: Option<u8>,
}

impl IndexBuilder {
    /// `total`: the file's size; `bom`: whether it starts with a byte order mark (skip it, then
    /// feed from offset 3).
    pub fn new(d: Dialect, total: u64, bom: bool) -> Self {
        let start = if bom { BOM.len() as u64 } else { 0 };
        Self {
            index: Index { checkpoints: vec![start], total, bom, ..Index::default() },
            scanner: Scanner::new(d),
            pos: start,
            fields: 1,
            first_record: true,
            last_byte: None,
            prev_byte: None,
        }
    }

    pub fn feed(&mut self, chunk: &[u8]) {
        for &b in chunk {
            self.pos += 1;
            match self.scanner.step(b) {
                Step::FieldEnd | Step::CrDataFieldEnd => self.fields += 1,
                Step::RecordEnd => {
                    if self.first_record {
                        self.index.crlf = self.prev_byte == Some(b'\r');
                        self.first_record = false;
                    }
                    self.end_record();
                }
                _ => {}
            }
            self.prev_byte = Some(b);
        }
        if let Some(&b) = chunk.last() {
            self.last_byte = Some(b);
        }
        self.index.scanned = self.pos;
    }

    fn end_record(&mut self) {
        self.index.rows += 1;
        self.index.max_fields = self.index.max_fields.max(self.fields);
        self.fields = 1;
        if self.index.rows.is_multiple_of(STRIDE) {
            self.index.checkpoints.push(self.pos);
        }
    }

    pub fn finish(mut self) -> Index {
        if self.scanner.finish() {
            self.end_record();
            // The record without terminator ended the file; a checkpoint at EOF is no block.
            if self.index.rows.is_multiple_of(STRIDE) {
                self.index.checkpoints.pop();
            }
        } else if self.index.rows > 0 && self.index.rows.is_multiple_of(STRIDE) {
            // A checkpoint right at the end of the file starts no block.
            self.index.checkpoints.pop();
        }
        if self.index.rows == 0 {
            self.index.checkpoints.truncate(1);
        }
        self.index.ends_with_newline = self.last_byte.is_none_or(|b| b == b'\n');
        self.index.scanned = self.pos;
        self.index.total = self.pos;
        self.index.done = true;
        self.index
    }
}

/// Index a whole file (tests and small files); `progress` gets each partial index and may stop
/// the scan by returning false.
pub fn index_file(path: &Path, d: Dialect, mut progress: impl FnMut(&Index) -> bool) -> std::io::Result<Index> {
    let mut file = File::open(path)?;
    let total = file.metadata()?.len();
    let mut head = [0u8; 3];
    let n = read_up_to(&mut file, &mut head)?;
    let bom = head.get(..n) == Some(BOM);
    file.seek(SeekFrom::Start(if bom { 3 } else { 0 }))?;
    let mut b = IndexBuilder::new(d, total, bom);
    let mut buf = vec![0u8; 1 << 20];
    let mut since = 0usize;
    loop {
        let n = file.read(&mut buf)?;
        if n == 0 {
            break;
        }
        b.feed(buf.get(..n).unwrap_or_default());
        since += n;
        if since >= 8 << 20 {
            since = 0;
            if !progress(&b.index) {
                return Err(std::io::Error::new(std::io::ErrorKind::Interrupted, "stopped"));
            }
        }
    }
    let index = b.finish();
    progress(&index);
    Ok(index)
}

fn read_up_to(r: &mut impl Read, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let Some(rest) = buf.get_mut(n..) else { break };
        match r.read(rest)? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

/// Read and parse block `block` (records `block * STRIDE ..`) of `path`.
pub fn read_block(path: &Path, index: &Index, d: Dialect, block: u64) -> Result<Vec<Vec<String>>, String> {
    let (start, end) = index.block_range(block).ok_or_else(|| format!("block {block} is not indexed yet"))?;
    read_records(path, start, end, index.block_rows(block), d)
}

/// What reading one block needs: its byte range and row count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BlockSpan {
    pub start: u64,
    pub end: u64,
    pub rows: u64,
}

impl Index {
    pub fn block_span(&self, block: u64) -> Option<BlockSpan> {
        let (start, end) = self.block_range(block)?;
        Some(BlockSpan { start, end, rows: self.block_rows(block) })
    }
}

/// Parse the first `rows` records in bytes `start..end` of `path`.
pub fn read_records(path: &Path, start: u64, end: u64, rows: u64, d: Dialect) -> Result<Vec<Vec<String>>, String> {
    let len = end.saturating_sub(start);
    if len > MAX_BLOCK_BYTES {
        return Err(format!("these rows take {} MB (a quote that never closes?); they are not shown", len >> 20));
    }
    let mut file = File::open(path).map_err(|e| e.to_string())?;
    file.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
    let mut buf = vec![0u8; usize::try_from(len).map_err(|e| e.to_string())?];
    let n = read_up_to(&mut file, &mut buf).map_err(|e| e.to_string())?;
    buf.truncate(n);
    let want = usize::try_from(rows).unwrap_or(0);
    Ok(Records::new(&buf, d).take(want).map(|r| r.fields).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(s: &str) -> Vec<Vec<String>> {
        Records::new(s.as_bytes(), Dialect::default()).map(|r| r.fields).collect()
    }

    fn v(rows: &[&[&str]]) -> Vec<Vec<String>> {
        rows.iter().map(|r| r.iter().map(|f| f.to_string()).collect()).collect()
    }

    #[test]
    fn records_follow_rfc4180_leniently() {
        assert_eq!(parse("a,b\n1,2\n"), v(&[&["a", "b"], &["1", "2"]]));
        assert_eq!(parse("a,b\r\n1,2"), v(&[&["a", "b"], &["1", "2"]]));
        assert_eq!(parse("\"x,y\",\"say \"\"hi\"\"\"\n"), v(&[&["x,y", "say \"hi\""]]));
        assert_eq!(parse("\"multi\nline\",z\n"), v(&[&["multi\nline", "z"]]));
        assert_eq!(parse("12\" pipe,b\n"), v(&[&["12\" pipe", "b"]]));
        assert_eq!(parse("\"ab\"c,d\n"), v(&[&["abc", "d"]]));
        assert_eq!(parse("a\rb,c\n"), v(&[&["a\rb", "c"]]));
        assert_eq!(parse("a\r,c\n"), v(&[&["a\r", "c"]]));
        let latin: Vec<Vec<String>> = Records::new(b"a\r\xff,c\n", Dialect::default()).map(|r| r.fields).collect();
        assert_eq!(latin, v(&[&["a\r\u{fffd}", "c"]]));
        assert_eq!(parse(",\n\n"), v(&[&["", ""], &[""]]));
        assert_eq!(parse("\"unterminated\nrest"), v(&[&["unterminated\nrest"]]));
        assert!(parse("").is_empty());
    }

    #[test]
    fn sniffing_picks_the_consistent_delimiter() {
        assert_eq!(sniff(b"a,b,c\n1,2,3\n", Some("csv")).delimiter, b',');
        assert_eq!(sniff(b"a;b;c\n1,5;2;3\n4;5;6\n", Some("csv")).delimiter, b';');
        assert_eq!(sniff(b"a\tb\n1\t2\n", None).delimiter, b'\t');
        assert_eq!(sniff(b"a|b|c\n1|2|3\n", None).delimiter, b'|');
        assert_eq!(sniff(b"anything", Some("TSV")).delimiter, b'\t');
        assert_eq!(sniff(b"single\ncolumn\n", None).delimiter, b',');
        assert_eq!(sniff(b"\xEF\xBB\xBFa;b\n1;2\n", None).delimiter, b';');
    }

    fn index_of(s: &[u8], chunk: usize) -> Index {
        let bom = s.starts_with(BOM);
        let mut b = IndexBuilder::new(Dialect::default(), s.len() as u64, bom);
        for c in s.get(if bom { 3 } else { 0 }..).unwrap().chunks(chunk.max(1)) {
            b.feed(c);
        }
        b.finish()
    }

    #[test]
    fn the_index_agrees_with_the_parser_at_any_chunk_size() {
        let mut text = String::new();
        for i in 0..(STRIDE * 3 + 7) {
            match i % 4 {
                0 => text.push_str(&format!("{i},\"q,{i}\"\r\n")),
                1 => text.push_str(&format!("{i},\"multi\nline\"\n")),
                2 => text.push_str(&format!("{i},12\" x,extra\n")),
                _ => text.push_str(&format!("{i},plain\n")),
            }
        }
        let records: Vec<Record> = Records::new(text.as_bytes(), Dialect::default()).collect();
        for chunk in [1, 7, 4096, 1 << 20] {
            let idx = index_of(text.as_bytes(), chunk);
            assert_eq!(idx.rows, records.len() as u64, "chunk {chunk}");
            assert_eq!(idx.max_fields, 3);
            assert!(idx.crlf && idx.ends_with_newline && idx.done);
            for (k, cp) in idx.checkpoints.iter().enumerate() {
                assert_eq!(*cp as usize, records[k * STRIDE as usize].start, "checkpoint {k}, chunk {chunk}");
            }
            assert_eq!(idx.checkpoints.len(), 4);
        }
    }

    #[test]
    fn index_edges() {
        let empty = index_of(b"", 10);
        assert_eq!((empty.rows, empty.checkpoints.clone(), empty.ends_with_newline), (0, vec![0], true));
        let no_nl = index_of(b"a,b\n1,2", 3);
        assert_eq!((no_nl.rows, no_nl.ends_with_newline, no_nl.crlf), (2, false, false));
        let bom = index_of(b"\xEF\xBB\xBFh\n1\n", 2);
        assert_eq!((bom.rows, bom.checkpoints[0], bom.bom), (2, 3, true));
        // Exactly STRIDE records: no checkpoint at EOF.
        let exact: String = (0..STRIDE).map(|i| format!("{i}\n")).collect();
        assert_eq!(index_of(exact.as_bytes(), 64).checkpoints.len(), 1);
        let exact_open: String = (0..STRIDE).map(|i| format!("{i}\n")).collect::<String>() + "last";
        let idx = index_of(exact_open.as_bytes(), 64);
        assert_eq!((idx.rows, idx.checkpoints.len()), (STRIDE + 1, 2));
    }

    #[test]
    fn blocks_read_back_the_right_rows() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.csv");
        let text: String = std::iter::once("\u{feff}id,name\n".to_string())
            .chain((0..1500).map(|i| format!("{i},\"n{i}\nx\"\n")))
            .collect();
        std::fs::write(&path, &text).unwrap();
        let idx = index_file(&path, Dialect::default(), |_| true).unwrap();
        assert_eq!(idx.rows, 1501);
        let b0 = read_block(&path, &idx, Dialect::default(), 0).unwrap();
        assert_eq!(b0[0], vec!["id", "name"]);
        assert_eq!(b0.len(), STRIDE as usize);
        let b2 = read_block(&path, &idx, Dialect::default(), 2).unwrap();
        assert_eq!(b2.len(), 1501 - 2 * STRIDE as usize);
        assert_eq!(b2.last().unwrap(), &vec!["1499".to_string(), "n1499\nx".to_string()]);
        assert!(read_block(&path, &idx, Dialect::default(), 3).is_err());
    }
}
