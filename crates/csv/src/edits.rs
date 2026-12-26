//! The edit overlay: what the table looks like after the user's changes, without touching the
//! file. Rows are a list of segments, each a run of the file's records or a run of new rows;
//! inserting or deleting rows splits segments, so it costs the same in a file of any size.
//! Columns are a list of ids (a file column or a new one); changed cells are kept by (file
//! record, column id), so they stay with their row and column whatever is inserted around them.

use std::collections::{BTreeMap, HashMap};

/// A column: one of the file's (by position in its records) or one added since.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum ColId {
    Source(usize),
    New(u32),
}

/// A row of the table: one of the file's records, or a new row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RowRef {
    Source(u64),
    New { seg: usize, i: usize },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum Seg {
    /// Records `start..end` of the file (`None`: to the end, however many there turn out to be).
    Source { start: u64, end: Option<u64> },
    New(Vec<BTreeMap<ColId, String>>),
}

/// The changes made to a table (cheap to clone for undo).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edits {
    pub(crate) segs: Vec<Seg>,
    /// Changed cells of the file's records.
    pub(crate) cells: HashMap<u64, BTreeMap<ColId, String>>,
    /// The columns, when columns were added or removed (`None`: the file's, all of them).
    pub(crate) cols: Option<Vec<ColId>>,
    next_col: u32,
}

impl Default for Edits {
    fn default() -> Self {
        Self { segs: vec![Seg::Source { start: 0, end: None }], cells: HashMap::new(), cols: None, next_col: 0 }
    }
}

impl Edits {
    /// Whether anything changed.
    pub fn is_dirty(&self) -> bool {
        self.segs != [Seg::Source { start: 0, end: None }] || !self.cells.is_empty() || self.cols.is_some()
    }

    /// Whether the columns were changed (inserted, deleted).
    pub fn columns_changed(&self) -> bool {
        self.cols.is_some()
    }

    fn seg_len(seg: &Seg, source_rows: u64) -> u64 {
        match seg {
            Seg::Source { start, end } => end.unwrap_or(source_rows).min(source_rows).saturating_sub(*start),
            Seg::New(rows) => rows.len() as u64,
        }
    }

    /// Rows in the table, given the file's record count (so far).
    pub fn rows(&self, source_rows: u64) -> u64 {
        self.segs.iter().map(|s| Self::seg_len(s, source_rows)).sum()
    }

    /// The columns, given the most fields in a record.
    pub fn columns(&self, source_fields: usize) -> Vec<ColId> {
        match &self.cols {
            Some(c) => c.clone(),
            None => (0..source_fields).map(ColId::Source).collect(),
        }
    }

    pub fn column_count(&self, source_fields: usize) -> usize {
        self.cols.as_ref().map_or(source_fields, Vec::len)
    }

    /// The column at a position.
    pub fn column(&self, col: usize, source_fields: usize) -> Option<ColId> {
        match &self.cols {
            Some(c) => c.get(col).copied(),
            None => (col < source_fields).then_some(ColId::Source(col)),
        }
    }

    /// Which row is at `row`.
    pub fn locate(&self, row: u64, source_rows: u64) -> Option<RowRef> {
        let mut at = row;
        for (k, seg) in self.segs.iter().enumerate() {
            let len = Self::seg_len(seg, source_rows);
            if at < len {
                return Some(match seg {
                    Seg::Source { start, .. } => RowRef::Source(start + at),
                    Seg::New(_) => RowRef::New { seg: k, i: usize::try_from(at).ok()? },
                });
            }
            at -= len;
        }
        None
    }

    /// The table row of file record `record`, if it is still in the table.
    pub fn row_of_record(&self, record: u64, source_rows: u64) -> Option<u64> {
        let mut base = 0u64;
        for seg in &self.segs {
            let len = Self::seg_len(seg, source_rows);
            if let Seg::Source { start, .. } = seg
                && record >= *start
                && record - start < len
            {
                return Some(base + (record - start));
            }
            base += len;
        }
        None
    }

    /// A cell's text: the changed value, else the record's field (`source`: the record's fields;
    /// `None` when not loaded, then only changed and new cells are known).
    pub fn cell<'a>(&'a self, row: RowRef, col: ColId, source: Option<&'a [String]>) -> Option<&'a str> {
        match row {
            RowRef::Source(r) => {
                if let Some(v) = self.cells.get(&r).and_then(|m| m.get(&col)) {
                    return Some(v);
                }
                match col {
                    ColId::Source(i) => source.map(|f| f.get(i).map_or("", String::as_str)),
                    ColId::New(_) => Some(""),
                }
            }
            RowRef::New { seg, i } => match self.segs.get(seg) {
                Some(Seg::New(rows)) => Some(rows.get(i).and_then(|m| m.get(&col)).map_or("", String::as_str)),
                _ => Some(""),
            },
        }
    }

    /// Whether a cell was changed.
    pub fn is_changed(&self, row: RowRef, col: ColId) -> bool {
        match row {
            RowRef::Source(r) => self.cells.get(&r).is_some_and(|m| m.contains_key(&col)),
            RowRef::New { .. } => false,
        }
    }

    /// Changed cells of file record `record`.
    pub fn record_changes(&self, record: u64) -> Option<&BTreeMap<ColId, String>> {
        self.cells.get(&record)
    }

    /// Set a cell.
    pub fn set_cell(&mut self, row: u64, col: usize, value: String, source_rows: u64, source_fields: usize) -> Result<(), String> {
        let at = self.locate(row, source_rows).ok_or_else(|| format!("row {} is not in the table", row + 1))?;
        let id = self.column(col, source_fields).ok_or_else(|| format!("column {} is not in the table", col + 1))?;
        match at {
            RowRef::Source(r) => {
                self.cells.entry(r).or_default().insert(id, value);
            }
            RowRef::New { seg, i } => {
                if let Some(Seg::New(rows)) = self.segs.get_mut(seg)
                    && let Some(m) = rows.get_mut(i)
                {
                    m.insert(id, value);
                }
            }
        }
        Ok(())
    }

    /// Split so that a segment boundary falls at table row `row`; returns the index of the
    /// segment that starts there (`segs.len()` at the end).
    fn split_at(&mut self, row: u64, source_rows: u64) -> usize {
        let mut at = row;
        let mut k = 0;
        while k < self.segs.len() {
            let len = self.segs.get(k).map_or(0, |s| Self::seg_len(s, source_rows));
            if at == 0 {
                return k;
            }
            if at < len {
                let Some(seg) = self.segs.get_mut(k) else { break };
                let tail = match seg {
                    Seg::Source { start, end } => {
                        let mid = *start + at;
                        let tail = Seg::Source { start: mid, end: *end };
                        *end = Some(mid);
                        tail
                    }
                    Seg::New(rows) => Seg::New(rows.split_off(usize::try_from(at).unwrap_or(rows.len()))),
                };
                self.segs.insert(k + 1, tail);
                return k + 1;
            }
            at -= len;
            k += 1;
        }
        self.segs.len()
    }

    /// Insert `n` empty rows before table row `at` (`at` = rows: append).
    pub fn insert_rows(&mut self, at: u64, n: usize, source_rows: u64) -> Result<(), String> {
        if at > self.rows(source_rows) {
            return Err(format!("row {} is past the end of the table", at + 1));
        }
        let n = n.min(1_000_000);
        let k = self.split_at(at, source_rows);
        self.segs.insert(k, Seg::New(vec![BTreeMap::new(); n]));
        self.normalize(source_rows);
        Ok(())
    }

    /// Delete `n` rows from table row `at`.
    pub fn delete_rows(&mut self, at: u64, n: u64, source_rows: u64) -> Result<(), String> {
        let total = self.rows(source_rows);
        if at >= total {
            return Err(format!("row {} is not in the table", at + 1));
        }
        let n = n.min(total - at);
        let first = self.split_at(at, source_rows);
        let last = self.split_at(at + n, source_rows);
        for seg in self.segs.drain(first..last) {
            if let Seg::Source { start, end } = seg {
                let end = end.unwrap_or(source_rows);
                self.cells.retain(|r, _| !(start..end).contains(r));
            }
        }
        // Deleting the open-ended tail while the file is still being indexed: the records the
        // index finds later belong to it too, so keep an empty open segment out of the table.
        self.normalize(source_rows);
        Ok(())
    }

    /// Insert an empty column before position `at` (`at` = column count: append).
    pub fn insert_column(&mut self, at: usize, source_fields: usize) -> Result<ColId, String> {
        let mut cols = self.columns(source_fields);
        if at > cols.len() {
            return Err(format!("column {} is past the last column", at + 1));
        }
        let id = ColId::New(self.next_col);
        self.next_col = self.next_col.saturating_add(1);
        cols.insert(at, id);
        self.cols = Some(cols);
        Ok(id)
    }

    /// Delete the column at position `at`.
    pub fn delete_column(&mut self, at: usize, source_fields: usize) -> Result<(), String> {
        let mut cols = self.columns(source_fields);
        if at >= cols.len() {
            return Err(format!("column {} is not in the table", at + 1));
        }
        let id = cols.remove(at);
        for m in self.cells.values_mut() {
            m.remove(&id);
        }
        self.cells.retain(|_, m| !m.is_empty());
        self.cols = Some(cols);
        Ok(())
    }

    /// Merge neighbouring runs and drop empty ones (keeps `is_dirty` honest after undoing by hand).
    fn normalize(&mut self, source_rows: u64) {
        let mut out: Vec<Seg> = Vec::with_capacity(self.segs.len());
        for seg in self.segs.drain(..) {
            let empty = match &seg {
                Seg::New(rows) => rows.is_empty(),
                Seg::Source { start, end: Some(end) } => end <= start,
                Seg::Source { end: None, .. } => false,
            };
            if empty {
                continue;
            }
            match (out.last_mut(), seg) {
                (Some(Seg::New(a)), Seg::New(b)) => a.extend(b),
                (Some(Seg::Source { end: Some(e), .. }), Seg::Source { start, end }) if *e == start => {
                    if let Some(Seg::Source { end: last_end, .. }) = out.last_mut() {
                        *last_end = end;
                    }
                }
                (_, seg) => out.push(seg),
            }
        }
        let _ = source_rows;
        self.segs = out;
    }

    /// The segments in order (for saving).
    pub(crate) fn segments(&self) -> &[Seg] {
        &self.segs
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn src(e: &Edits, rows: u64) -> Vec<String> {
        (0..e.rows(rows))
            .map(|r| match e.locate(r, rows).unwrap() {
                RowRef::Source(x) => format!("s{x}"),
                RowRef::New { .. } => "new".into(),
            })
            .collect()
    }

    #[test]
    fn rows_insert_and_delete_by_splitting_segments() {
        let mut e = Edits::default();
        assert!(!e.is_dirty());
        assert_eq!(e.rows(5), 5);
        e.insert_rows(2, 1, 5).unwrap();
        assert_eq!(src(&e, 5), ["s0", "s1", "new", "s2", "s3", "s4"]);
        e.delete_rows(0, 2, 5).unwrap();
        assert_eq!(src(&e, 5), ["new", "s2", "s3", "s4"]);
        e.insert_rows(4, 2, 5).unwrap();
        assert_eq!(src(&e, 5), ["new", "s2", "s3", "s4", "new", "new"]);
        e.delete_rows(1, 4, 5).unwrap();
        assert_eq!(src(&e, 5), ["new", "new"]);
        assert!(e.is_dirty());
        assert!(e.insert_rows(9, 1, 5).is_err() && e.delete_rows(9, 1, 5).is_err());
        assert_eq!(e.row_of_record(3, 5), None);
    }

    #[test]
    fn the_open_tail_grows_while_the_file_is_indexed() {
        let mut e = Edits::default();
        e.insert_rows(1, 1, 3).unwrap();
        assert_eq!(src(&e, 3), ["s0", "new", "s1", "s2"]);
        // More records indexed since: they belong to the open tail.
        assert_eq!(src(&e, 5), ["s0", "new", "s1", "s2", "s3", "s4"]);
        assert_eq!(e.row_of_record(4, 5), Some(5));
    }

    #[test]
    fn cells_follow_their_row_and_column() {
        let mut e = Edits::default();
        let rec = vec!["a".to_string(), "b".to_string()];
        e.set_cell(1, 1, "B!".into(), 3, 2).unwrap();
        e.insert_rows(0, 1, 3).unwrap();
        let new_col = e.insert_column(0, 2).unwrap();
        // Record 1 is now table row 2; its column 1 is now position 2.
        let r = e.locate(2, 3).unwrap();
        let c = e.column(2, 2).unwrap();
        assert_eq!(e.cell(r, c, Some(&rec)), Some("B!"));
        assert!(e.is_changed(r, c));
        assert_eq!(e.cell(r, new_col, Some(&rec)), Some(""));
        assert_eq!(e.cell(r, ColId::Source(0), None), None, "not loaded");
        e.set_cell(0, 0, "fresh".into(), 3, 2).unwrap();
        assert_eq!(e.cell(e.locate(0, 3).unwrap(), new_col, None), Some("fresh"));
        e.delete_column(2, 2).unwrap();
        assert!(e.record_changes(1).is_none(), "the deleted column's edits go");
        assert!(e.set_cell(0, 9, "x".into(), 3, 2).is_err());
    }
}
