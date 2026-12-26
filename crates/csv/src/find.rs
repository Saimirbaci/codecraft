//! Find text in a table without loading it: the file is streamed record by record from the
//! nearest checkpoint, with the edit overlay applied, case-insensitively.

use std::fs::File;
use std::io::{BufReader, Seek, SeekFrom};
use std::path::Path;

use crate::edits::RowRef;
use crate::save::RawRecords;
use crate::{Dialect, Edits, Index, Records, STRIDE};

/// Where a match is: table row and column position.
pub type Hit = (u64, usize);

/// The first match of `needle` at or after table row `from` (wrapping to the start), or `None`.
/// `keep_going` is asked every few thousand records (false stops: `Ok(None)`).
pub fn find(path: &Path, index: &Index, d: Dialect, edits: &Edits, from: u64, needle: &str, keep_going: &mut dyn FnMut() -> bool) -> Result<Option<Hit>, String> {
    let needle = needle.to_lowercase();
    if needle.is_empty() {
        return Ok(None);
    }
    let total = edits.rows(index.rows);
    let from = from.min(total);
    if let Some(hit) = scan(path, index, d, edits, from, total, &needle, keep_going)? {
        return Ok(Some(hit));
    }
    scan(path, index, d, edits, 0, from, &needle, keep_going)
}

#[allow(clippy::too_many_arguments)]
fn scan(path: &Path, index: &Index, d: Dialect, edits: &Edits, from: u64, to: u64, needle: &str, keep_going: &mut dyn FnMut() -> bool) -> Result<Option<Hit>, String> {
    let cols = edits.columns(index.max_fields);
    let matches = |row: RowRef, fields: Option<&[String]>| -> Option<usize> {
        cols.iter().position(|c| edits.cell(row, *c, fields).is_some_and(|v| v.to_lowercase().contains(needle)))
    };
    // Walk the table rows from..to; file records are read in order as the rows need them.
    let mut reader: Option<(RawRecords<File>, u64)> = None;
    let mut row = from;
    let mut checked = 0u64;
    while row < to {
        let Some(at) = edits.locate(row, index.rows) else { break };
        let fields = match at {
            RowRef::New { .. } => None,
            RowRef::Source(rec) => {
                // (Re)position the reader at `rec`: from its checkpoint, skipping forward.
                let need_seek = reader.as_ref().is_none_or(|(_, next)| *next > rec || rec - *next > STRIDE);
                if need_seek {
                    let block = rec / STRIDE;
                    let (start, _) = index.block_range(block).ok_or_else(|| format!("record {rec} is not indexed"))?;
                    let mut f = File::open(path).map_err(|e| e.to_string())?;
                    f.seek(SeekFrom::Start(start)).map_err(|e| e.to_string())?;
                    reader = Some((RawRecords::new(BufReader::with_capacity(1 << 20, f), d), block * STRIDE));
                }
                let Some((r, next)) = reader.as_mut() else { break };
                let mut fields = None;
                while *next <= rec {
                    let keep = *next == rec;
                    let raw = r.next(keep, *next).map_err(|e| e.to_string())?;
                    *next += 1;
                    match raw {
                        None => break,
                        Some((bytes, _)) if keep => fields = Records::new(bytes, d).next().map(|x| x.fields),
                        Some(_) => {}
                    }
                }
                Some(fields.unwrap_or_default())
            }
        };
        if let Some(col) = matches(at, fields.as_deref()) {
            return Ok(Some((row, col)));
        }
        row += 1;
        checked += 1;
        if checked.is_multiple_of(4096) && !keep_going() {
            return Ok(None);
        }
    }
    Ok(None)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_in_the_file_and_in_edits_wrapping_around() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("f.csv");
        let mut text = String::from("name,city\n");
        for i in 0..3000 {
            text.push_str(&format!("p{i},{}\n", if i == 2500 { "Tirana" } else { "Berlin" }));
        }
        std::fs::write(&path, text).unwrap();
        let d = Dialect::default();
        let idx = crate::index_file(&path, d, |_| true).unwrap();
        let mut e = Edits::default();
        let mut go = || true;
        assert_eq!(find(&path, &idx, d, &e, 0, "TIRANA", &mut go).unwrap(), Some((2501, 1)));
        assert_eq!(find(&path, &idx, d, &e, 2600, "tirana", &mut go).unwrap(), Some((2501, 1)), "wraps");
        e.set_cell(10, 0, "a Tirana fan".into(), idx.rows, idx.max_fields).unwrap();
        assert_eq!(find(&path, &idx, d, &e, 0, "tirana", &mut go).unwrap(), Some((10, 0)));
        e.insert_rows(5, 1, idx.rows).unwrap();
        e.set_cell(5, 1, "Tirana too".into(), idx.rows, idx.max_fields).unwrap();
        assert_eq!(find(&path, &idx, d, &e, 0, "tirana", &mut go).unwrap(), Some((5, 1)));
        e.delete_rows(2502, 1, idx.rows).unwrap(); // the file's Tirana row (shifted by one)
        assert_eq!(find(&path, &idx, d, &e, 12, "tirana", &mut go).unwrap(), Some((5, 1)), "deleted row skipped");
        assert_eq!(find(&path, &idx, d, &e, 0, "nowhere", &mut go).unwrap(), None);
        assert_eq!(find(&path, &idx, d, &e, 0, "x", &mut || false).unwrap(), None);
    }
}
