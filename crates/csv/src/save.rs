//! Writing a table: the file streamed through its [`Edits`] into a new file beside it, then
//! renamed over it. Untouched records are copied byte for byte; changed and new ones are written
//! in the file's dialect and line ending. Memory stays at one record, whatever the file's size.

use std::collections::BTreeMap;
use std::fs::File;
use std::io::{BufRead, BufReader, BufWriter, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};

use crate::edits::Seg;
use crate::{BOM, ColId, Dialect, Edits, Index, Records, Scanner, Step};

/// Longest record that can be rewritten (one with a changed cell, or any when columns changed).
const MAX_RECORD: usize = 256 << 20;

#[derive(Debug, PartialEq, Eq)]
pub enum SaveError {
    Io(String),
    /// A record to rewrite is too long (a quote that never closes?).
    TooLarge { record: u64 },
    /// Stopped by the caller.
    Cancelled,
}

impl std::fmt::Display for SaveError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Io(e) => f.write_str(e),
            Self::TooLarge { record } => write!(f, "record {} is too long to rewrite (a quote that never closes?)", record + 1),
            Self::Cancelled => f.write_str("saving was stopped"),
        }
    }
}

impl std::error::Error for SaveError {}

fn io(e: std::io::Error) -> SaveError {
    SaveError::Io(e.to_string())
}

/// Write one record in `d`, quoting fields that need it, then `terminator`.
pub fn write_record(out: &mut impl Write, fields: &[&str], d: Dialect, terminator: &[u8]) -> std::io::Result<()> {
    let q = char::from(d.quote);
    for (i, f) in fields.iter().enumerate() {
        if i > 0 {
            out.write_all(&[d.delimiter])?;
        }
        let needs = f.bytes().any(|b| b == d.delimiter || b == d.quote || b == b'\n' || b == b'\r');
        if needs {
            let doubled = f.replace(q, &format!("{q}{q}"));
            out.write_all(&[d.quote])?;
            out.write_all(doubled.as_bytes())?;
            out.write_all(&[d.quote])?;
        } else {
            out.write_all(f.as_bytes())?;
        }
    }
    // A record of one empty field would read back as a blank line, which is what it is.
    out.write_all(terminator)
}

/// Reads a file's records one at a time, raw.
pub(crate) struct RawRecords<R> {
    r: BufReader<R>,
    scanner: Scanner,
    buf: Vec<u8>,
}

impl<R: std::io::Read> RawRecords<R> {
    pub(crate) fn new(r: BufReader<R>, d: Dialect) -> Self {
        Self { r, scanner: Scanner::new(d), buf: Vec::new() }
    }

    /// The next record's bytes (terminator included), or `None` at the end. `keep`: collect the
    /// bytes (else only count them; a skipped record of any size costs nothing).
    pub(crate) fn next(&mut self, keep: bool, record: u64) -> Result<Option<(&[u8], bool)>, SaveError> {
        self.buf.clear();
        let mut seen = false;
        loop {
            let chunk = self.r.fill_buf().map_err(io)?;
            if chunk.is_empty() {
                self.scanner.finish();
                return Ok(seen.then_some((self.buf.as_slice(), false)));
            }
            seen = true;
            let mut used = chunk.len();
            let mut ended = false;
            for (i, &b) in chunk.iter().enumerate() {
                if self.scanner.step(b) == Step::RecordEnd {
                    used = i + 1;
                    ended = true;
                    break;
                }
            }
            if keep {
                if self.buf.len() + used > MAX_RECORD {
                    return Err(SaveError::TooLarge { record });
                }
                self.buf.extend_from_slice(chunk.get(..used).unwrap_or_default());
            }
            self.r.consume(used);
            if ended {
                return Ok(Some((self.buf.as_slice(), true)));
            }
        }
    }
}

/// The record's text without its terminator, and the terminator.
fn split_terminator(raw: &[u8], terminated: bool) -> (&[u8], &[u8]) {
    if !terminated {
        return (raw, b"");
    }
    let cut = if raw.ends_with(b"\r\n") { 2 } else if raw.ends_with(b"\n") { 1 } else { 0 };
    raw.split_at(raw.len() - cut)
}

/// The temporary file a save writes before renaming it over the original.
pub fn temp_path(path: &Path) -> PathBuf {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    path.with_file_name(format!(".{name}.codecraft-save"))
}

/// Whether a save's temporary file is left over (tests).
pub fn temp_path_exists(path: &Path) -> bool {
    temp_path(path).exists()
}

/// Save `edits` over `path` (indexed as `index`, in dialect `d`). `keep_going` is asked now and
/// then (false stops, the file untouched). On any error the original file is left as it was.
pub fn save(path: &Path, index: &Index, d: Dialect, edits: &Edits, mut keep_going: impl FnMut(u64) -> bool) -> Result<(), SaveError> {
    let tmp = temp_path(path);
    let result = write_to(path, &tmp, index, d, edits, &mut keep_going);
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
        return result;
    }
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        io(e)
    })
}

fn write_to(path: &Path, tmp: &Path, index: &Index, d: Dialect, edits: &Edits, keep_going: &mut dyn FnMut(u64) -> bool) -> Result<(), SaveError> {
    let mut src = File::open(path).map_err(io)?;
    let perms = src.metadata().map_err(io)?.permissions();
    if index.bom {
        src.seek(SeekFrom::Start(BOM.len() as u64)).map_err(io)?;
    }
    let file = File::create(tmp).map_err(io)?;
    let _ = file.set_permissions(perms);
    let mut out = BufWriter::with_capacity(1 << 20, file);
    if index.bom {
        out.write_all(BOM).map_err(io)?;
    }
    let nl: &[u8] = if index.crlf { b"\r\n" } else { b"\n" };
    let mut records = RawRecords { r: BufReader::with_capacity(1 << 20, src), scanner: Scanner::new(d), buf: Vec::new() };
    let mut next_record = 0u64;
    // The terminator owed by the last record written (written before the next one).
    let mut pending: Vec<u8> = Vec::new();
    let mut last_raw_unterminated = false;
    let mut last_was_new = false;
    let columns = edits.cols.clone();
    let source_fields = index.max_fields;
    let mut written = 0u64;
    for seg in edits.segments() {
        match seg {
            Seg::New(rows) => {
                for row in rows {
                    out.write_all(&pending).map_err(io)?;
                    let cols = columns.clone().unwrap_or_else(|| (0..source_fields.max(1)).map(ColId::Source).collect());
                    let vals: Vec<&str> = cols.iter().map(|c| row.get(c).map_or("", String::as_str)).collect();
                    write_record(&mut out, &vals, d, b"").map_err(io)?;
                    pending = nl.to_vec();
                    last_raw_unterminated = false;
                    last_was_new = true;
                }
            }
            Seg::Source { start, end } => {
                // Skip the deleted records before this run.
                while next_record < *start {
                    if records.next(false, next_record)?.is_none() {
                        break;
                    }
                    next_record += 1;
                }
                loop {
                    if end.is_some_and(|e| next_record >= e) {
                        break;
                    }
                    let changes = edits.record_changes(next_record);
                    let rewrite = changes.is_some() || columns.is_some();
                    let Some((raw, terminated)) = records.next(true, next_record)? else { break };
                    let (body, term) = split_terminator(raw, terminated);
                    out.write_all(&pending).map_err(io)?;
                    if rewrite {
                        let fields_buf = Records::full(body, d).next().map(|r| r.fields).unwrap_or_default();
                        let vals = rewritten(&fields_buf, changes, columns.as_deref());
                        write_record(&mut out, &vals, d, b"").map_err(io)?;
                    } else {
                        out.write_all(body).map_err(io)?;
                    }
                    pending = if term.is_empty() { nl.to_vec() } else { term.to_vec() };
                    last_raw_unterminated = term.is_empty();
                    last_was_new = false;
                    next_record += 1;
                    written += 1;
                    if written.is_multiple_of(100_000) && !keep_going(written) {
                        return Err(SaveError::Cancelled);
                    }
                }
            }
        }
    }
    // The file's last record keeps its (missing) final line break.
    let file_had_final_newline = index.ends_with_newline || index.rows == 0;
    let final_break = if last_was_new { file_had_final_newline } else { !last_raw_unterminated };
    if final_break {
        out.write_all(&pending).map_err(io)?;
    }
    let file = out.into_inner().map_err(|e| io(e.into_error()))?;
    file.sync_all().map_err(io)?;
    Ok(())
}

fn rewritten<'a>(fields: &'a [String], changes: Option<&'a BTreeMap<ColId, String>>, columns: Option<&[ColId]>) -> Vec<&'a str> {
    let value = |c: &ColId| -> &'a str {
        if let Some(v) = changes.and_then(|m| m.get(c)) {
            return v;
        }
        match c {
            ColId::Source(i) => fields.get(*i).map_or("", String::as_str),
            ColId::New(_) => "",
        }
    };
    match columns {
        Some(cols) => cols.iter().map(value).collect(),
        None => {
            let width = changes
                .and_then(|m| m.keys().filter_map(|c| if let ColId::Source(i) = c { Some(i + 1) } else { None }).max())
                .unwrap_or(0)
                .max(fields.len());
            (0..width).map(|i| value(&ColId::Source(i))).collect()
        }
    }
}
