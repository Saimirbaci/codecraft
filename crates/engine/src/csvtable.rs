//! CSV and TSV files open as an editable table (`codecraft-csv` does the file work).
//!
//! The file is never loaded whole. A worker thread indexes it (where every 512th record starts)
//! while the table is already usable; the rows in view are read a block at a time on worker
//! threads and kept within a memory budget, the farthest dropped first. Edits are an overlay
//! (`codecraft_csv::Edits`) with undo/redo; saving streams the file through it into a new file
//! renamed over the original, on a worker thread. Untouched records keep their exact bytes.
//!
//! The tab's document is an empty, read-only "viewer" document (its text is never saved); this
//! module saves the table instead: on Save, when the tab closes and when the app quits. A file
//! changed on disk reloads the table when it has no unsaved edits; with edits, Save refuses
//! until the user reloads or saves anyway (`force`).

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde_json::{Value, json};

use codecraft_csv::{ColId, Dialect, Edits, Index, RowRef, STRIDE};
use codecraft_workspace::DocId;

use crate::Session;

/// Files bigger than this do not open in the text editor ("Open as Text").
pub const MAX_TEXT_BYTES: u64 = 50 << 20;
/// Parsed rows kept per table (approximate bytes).
const CACHE_BUDGET: usize = 96 << 20;
/// Block reads in flight per table.
const MAX_LOADS: usize = 3;
/// Undo steps kept.
const MAX_UNDO: usize = 200;

/// Whether a file opens as a table.
pub fn is_table_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| ["csv", "tsv", "tab"].iter().any(|x| e.eq_ignore_ascii_case(x)))
}

#[derive(Clone, Debug, PartialEq)]
pub enum Block {
    Rows(Arc<Vec<Vec<String>>>),
    Failed(String),
}

/// A cell as the view shows it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CellText<'a> {
    Text { text: &'a str, changed: bool },
    /// Its rows are being read.
    Loading,
    Failed,
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct FindState {
    pub query: String,
    pub running: bool,
    /// The last match (table row, column).
    pub hit: Option<(u64, usize)>,
    pub message: Option<String>,
}

pub enum Reply {
    Indexed { doc: DocId, epoch: u64, result: Result<(), String> },
    Progress { doc: DocId, epoch: u64 },
    Block { doc: DocId, epoch: u64, block: u64, result: Result<Vec<Vec<String>>, String> },
    Saved { doc: DocId, epoch: u64, result: Result<(), String> },
    Found { doc: DocId, epoch: u64, query: String, result: Result<Option<(u64, usize)>, String> },
}

/// One table.
pub struct CsvTable {
    pub path: PathBuf,
    pub dialect: Dialect,
    /// Show the first row as the column names.
    pub header: bool,
    /// The index as far as the scan got (shared with the indexing thread).
    index: Arc<Mutex<Index>>,
    /// A copy of the index's totals for the view (updated in the pump).
    pub rows_indexed: u64,
    pub fields: usize,
    pub progress: f32,
    pub indexed: bool,
    pub error: Option<String>,
    blocks: HashMap<u64, Block>,
    lru: VecDeque<u64>,
    cached_bytes: usize,
    loading: HashSet<u64>,
    pub edits: Edits,
    undo: Vec<Edits>,
    redo: Vec<Edits>,
    pub saving: bool,
    /// The file is read-only on disk: the table cannot be edited.
    pub read_only: bool,
    /// The file changed on disk while there are unsaved edits.
    pub conflict: bool,
    pub find: FindState,
    /// Ask the view to show this (row, column) next frame.
    pub reveal: Option<(u64, usize)>,
    epoch: u64,
    cancel: Arc<AtomicBool>,
    disk: Option<(SystemTime, u64)>,
}

impl CsvTable {
    fn new(path: PathBuf, dialect: Dialect) -> Self {
        let read_only = std::fs::metadata(&path).map(|m| m.permissions().readonly()).unwrap_or(false);
        Self {
            read_only,
            path,
            dialect,
            header: true,
            index: Arc::new(Mutex::new(Index::default())),
            rows_indexed: 0,
            fields: 0,
            progress: 0.0,
            indexed: false,
            error: None,
            blocks: HashMap::new(),
            lru: VecDeque::new(),
            cached_bytes: 0,
            loading: HashSet::new(),
            edits: Edits::default(),
            undo: Vec::new(),
            redo: Vec::new(),
            saving: false,
            conflict: false,
            find: FindState::default(),
            reveal: None,
            epoch: 0,
            cancel: Arc::new(AtomicBool::new(false)),
            disk: None,
        }
    }

    /// Rows in the table (header row included).
    pub fn rows(&self) -> u64 {
        self.edits.rows(self.rows_indexed)
    }

    pub fn columns(&self) -> usize {
        self.edits.column_count(self.fields)
    }

    pub fn dirty(&self) -> bool {
        self.edits.is_dirty()
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }

    /// Whether table row `row` was added (not in the file).
    pub fn is_new_row(&self, row: u64) -> bool {
        matches!(self.edits.locate(row, self.rows_indexed), Some(RowRef::New { .. }))
    }

    /// Take the pending reveal request (the view scrolls to it).
    pub fn take_reveal(&mut self) -> Option<(u64, usize)> {
        self.reveal.take()
    }

    /// A cell's text, if its rows are loaded.
    pub fn cell(&self, row: u64, col: usize) -> CellText<'_> {
        let (Some(at), Some(id)) = (self.edits.locate(row, self.rows_indexed), self.edits.column(col, self.fields)) else {
            return CellText::Text { text: "", changed: false };
        };
        let fields = match at {
            RowRef::Source(rec) => match self.blocks.get(&(rec / STRIDE)) {
                Some(Block::Rows(rows)) => rows.get(usize::try_from(rec % STRIDE).unwrap_or(usize::MAX)).map(Vec::as_slice),
                Some(Block::Failed(_)) => return CellText::Failed,
                None => None,
            },
            RowRef::New { .. } => None,
        };
        match self.edits.cell(at, id, fields) {
            Some(text) => CellText::Text { text, changed: self.edits.is_changed(at, id) },
            None => CellText::Loading,
        }
    }

    /// The text of a whole row (loaded rows only).
    pub fn row_values(&self, row: u64) -> Option<Vec<String>> {
        (0..self.columns())
            .map(|c| match self.cell(row, c) {
                CellText::Text { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect()
    }

    /// Why a block could not be read (shown over its rows).
    pub fn block_error(&self, row: u64) -> Option<&str> {
        match self.edits.locate(row, self.rows_indexed)? {
            RowRef::Source(rec) => match self.blocks.get(&(rec / STRIDE))? {
                Block::Failed(e) => Some(e),
                Block::Rows(_) => None,
            },
            RowRef::New { .. } => None,
        }
    }

    /// Change the edits, keeping the old ones for undo.
    fn change(&mut self, f: impl FnOnce(&mut Edits, u64, usize) -> Result<(), String>) -> Result<(), String> {
        if self.saving {
            return Err("the table is being saved".into());
        }
        if self.read_only {
            return Err("the file is read-only".into());
        }
        let before = self.edits.clone();
        f(&mut self.edits, self.rows_indexed, self.fields)?;
        if self.edits != before {
            self.undo.push(before);
            if self.undo.len() > MAX_UNDO {
                self.undo.remove(0);
            }
            self.redo.clear();
        }
        Ok(())
    }

    fn put_block(&mut self, block: u64, b: Block) {
        let bytes = block_bytes(&b);
        if let Some(old) = self.blocks.insert(block, b) {
            self.cached_bytes = self.cached_bytes.saturating_sub(block_bytes(&old));
        }
        self.cached_bytes += bytes;
        self.lru.retain(|x| *x != block);
        self.lru.push_back(block);
    }

    fn touch(&mut self, block: u64) {
        if self.lru.back() != Some(&block) && self.blocks.contains_key(&block) {
            self.lru.retain(|x| *x != block);
            self.lru.push_back(block);
        }
    }

    fn evict(&mut self, keep: &BTreeSet<u64>) {
        while self.cached_bytes > CACHE_BUDGET {
            let Some(pos) = self.lru.iter().position(|b| !keep.contains(b)) else { break };
            let Some(block) = self.lru.remove(pos) else { break };
            if let Some(old) = self.blocks.remove(&block) {
                self.cached_bytes = self.cached_bytes.saturating_sub(block_bytes(&old));
            }
        }
    }
}

fn block_bytes(b: &Block) -> usize {
    match b {
        Block::Rows(rows) => rows.iter().map(|r| r.iter().map(|f| f.len() + 24).sum::<usize>() + 24).sum(),
        Block::Failed(e) => e.len(),
    }
}

/// The tables in the session.
pub struct CsvTables {
    pub tables: BTreeMap<DocId, CsvTable>,
    /// Table files the user chose to open as text.
    pub as_text: BTreeSet<PathBuf>,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    last_check: Option<Instant>,
}

impl Default for CsvTables {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { tables: BTreeMap::new(), as_text: BTreeSet::new(), tx, rx, last_check: None }
    }
}

impl std::fmt::Debug for CsvTables {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("CsvTables").field("tables", &self.tables.len()).finish()
    }
}

impl CsvTables {
    pub fn table(&self, doc: DocId) -> Option<&CsvTable> {
        self.tables.get(&doc)
    }
}

/// Whether `path` opens as a table now (not switched to text by the user).
pub(crate) fn opens_as_table(s: &Session, path: &Path) -> bool {
    is_table_path(path) && !s.csv.as_text.contains(path)
}

/// The active tab's table.
pub fn active(s: &Session) -> Option<DocId> {
    let (_, od) = s.ws.active()?;
    (od.viewer && s.csv.tables.contains_key(&od.id)).then_some(od.id)
}

fn disk_stamp(path: &Path) -> Option<(SystemTime, u64)> {
    let m = std::fs::metadata(path).ok()?;
    Some((m.modified().ok()?, m.len()))
}

/// Called by `Session::open_file` for a new table document.
pub(crate) fn opened(s: &mut Session, doc: DocId, path: &Path) {
    let sample = read_sample(path);
    let ext = path.extension().and_then(|e| e.to_str());
    let dialect = codecraft_csv::sniff(&sample, ext);
    s.csv.tables.insert(doc, CsvTable::new(path.to_path_buf(), dialect));
    start_index(s, doc);
}

fn read_sample(path: &Path) -> Vec<u8> {
    use std::io::Read;
    let mut buf = Vec::new();
    if let Ok(f) = std::fs::File::open(path) {
        let _ = f.take(64 << 10).read_to_end(&mut buf);
    }
    buf
}

/// (Re)index the file: drops loaded rows and unsaved edits.
fn start_index(s: &mut Session, doc: DocId) {
    let tx = s.csv.tx.clone();
    let Some(t) = s.csv.tables.get_mut(&doc) else { return };
    t.cancel.store(true, Ordering::Relaxed);
    t.cancel = Arc::new(AtomicBool::new(false));
    t.epoch = t.epoch.wrapping_add(1);
    t.index = Arc::new(Mutex::new(Index::default()));
    t.blocks.clear();
    t.lru.clear();
    t.cached_bytes = 0;
    t.loading.clear();
    t.rows_indexed = 0;
    t.fields = 0;
    t.progress = 0.0;
    t.indexed = false;
    t.error = None;
    t.edits = Edits::default();
    t.undo.clear();
    t.redo.clear();
    t.conflict = false;
    t.find.hit = None;
    t.disk = disk_stamp(&t.path);
    let (path, dialect, shared, cancel, epoch) = (t.path.clone(), t.dialect, t.index.clone(), t.cancel.clone(), t.epoch);
    let spawned = std::thread::Builder::new().name("csv-index".into()).spawn(move || {
        let mut last = Instant::now();
        let result = codecraft_csv::index_file(&path, dialect, |partial| {
            {
                let mut idx = shared.lock().unwrap_or_else(PoisonError::into_inner);
                let have = idx.checkpoints.len();
                idx.checkpoints.extend(partial.checkpoints.iter().skip(have).copied());
                let checkpoints = std::mem::take(&mut idx.checkpoints);
                *idx = Index { checkpoints, ..partial.totals() };
            }
            if last.elapsed() > Duration::from_millis(100) {
                last = Instant::now();
                let _ = tx.send(Reply::Progress { doc, epoch });
            }
            !cancel.load(Ordering::Relaxed)
        });
        let _ = tx.send(Reply::Indexed { doc, epoch, result: result.map(|_| ()).map_err(|e| e.to_string()) });
    });
    if let Err(e) = spawned {
        t.error = Some(format!("cannot read the file: {e}"));
    }
}

/// The rows the view shows (table rows `first..=last`): read the blocks they need.
pub fn want_rows(s: &mut Session, doc: DocId, first: u64, last: u64) {
    let tx = s.csv.tx.clone();
    let Some(t) = s.csv.tables.get_mut(&doc) else { return };
    let last = last.min(t.rows().saturating_sub(1)).min(first.saturating_add(2000));
    let mut wanted = BTreeSet::new();
    let mut row = first;
    while row <= last {
        if let Some(RowRef::Source(rec)) = t.edits.locate(row, t.rows_indexed) {
            wanted.insert(rec / STRIDE);
        }
        row += 1;
    }
    // One block ahead and behind, for smooth scrolling.
    if let (Some(lo), Some(hi)) = (wanted.first().copied(), wanted.last().copied()) {
        wanted.insert(hi + 1);
        if lo > 0 {
            wanted.insert(lo - 1);
        }
    }
    for &block in &wanted {
        t.touch(block);
    }
    for &block in &wanted {
        if t.blocks.contains_key(&block) || t.loading.contains(&block) || t.loading.len() >= MAX_LOADS {
            continue;
        }
        let span = {
            let idx = t.index.lock().unwrap_or_else(PoisonError::into_inner);
            // Only blocks the scan has fully passed (or the last one once it is done).
            let complete = idx.done || idx.checkpoints.len() as u64 > block + 1;
            match idx.block_span(block) {
                Some(span) if complete && span.rows > 0 => span,
                _ => continue,
            }
        };
        t.loading.insert(block);
        let (path, d, epoch) = (t.path.clone(), t.dialect, t.epoch);
        let tx = tx.clone();
        let _ = std::thread::Builder::new().name("csv-block".into()).spawn(move || {
            let result = codecraft_csv::read_records(&path, span.start, span.end, span.rows, d);
            let _ = tx.send(Reply::Block { doc, epoch, block, result });
        });
    }
    t.evict(&wanted);
}

/// Drain the workers' replies, notice files changed on disk, forget closed tabs.
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    while let Ok(reply) = s.csv.rx.try_recv() {
        changed |= handle(s, reply);
    }
    let gone: Vec<DocId> = s.csv.tables.keys().copied().filter(|d| s.ws.doc(*d).is_none()).collect();
    for d in gone {
        if let Some(t) = s.csv.tables.remove(&d) {
            t.cancel.store(true, Ordering::Relaxed);
        }
        changed = true;
    }
    if s.csv.last_check.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
        s.csv.last_check = Some(Instant::now());
        let docs: Vec<DocId> = s.csv.tables.keys().copied().collect();
        for d in docs {
            changed |= check_disk(s, d);
        }
    }
    changed
}

fn handle(s: &mut Session, reply: Reply) -> bool {
    let (doc, epoch) = match &reply {
        Reply::Indexed { doc, epoch, .. }
        | Reply::Progress { doc, epoch }
        | Reply::Block { doc, epoch, .. }
        | Reply::Saved { doc, epoch, .. }
        | Reply::Found { doc, epoch, .. } => (*doc, *epoch),
    };
    let Some(t) = s.csv.tables.get_mut(&doc) else { return false };
    if t.epoch != epoch {
        return false;
    }
    match reply {
        Reply::Progress { .. } => sync_totals(t),
        Reply::Indexed { result, .. } => {
            sync_totals(t);
            match result {
                Ok(()) => t.indexed = true,
                Err(e) if e == "stopped" => {}
                Err(e) => t.error = Some(format!("cannot read {}: {e}", t.path.display())),
            }
        }
        Reply::Block { block, result, .. } => {
            t.loading.remove(&block);
            t.put_block(block, match result {
                Ok(rows) => Block::Rows(Arc::new(rows)),
                Err(e) => Block::Failed(e),
            });
        }
        Reply::Saved { result, .. } => {
            t.saving = false;
            match result {
                Ok(()) => {
                    let name = t.path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
                    s.status = format!("Saved {name}");
                    start_index(s, doc);
                    if let Some(od) = s.ws.doc_mut(doc)
                        && let Some(p) = od.path.clone()
                    {
                        od.disk_mtime = std::fs::metadata(p).and_then(|m| m.modified()).ok();
                    }
                }
                Err(e) => {
                    s.status = format!("Cannot save {}: {e}", t.path.display());
                    let msg = s.status.clone();
                    s.notify(crate::NotificationLevel::Error, "Save failed", msg);
                }
            }
        }
        Reply::Found { query, result, .. } => {
            if t.find.query == query {
                t.find.running = false;
                match result {
                    Ok(Some(hit)) => {
                        t.find.hit = Some(hit);
                        t.find.message = None;
                        t.reveal = Some(hit);
                    }
                    Ok(None) => {
                        t.find.hit = None;
                        t.find.message = Some("No matches".into());
                    }
                    Err(e) => t.find.message = Some(e),
                }
            }
        }
    }
    true
}

fn sync_totals(t: &mut CsvTable) {
    let idx = t.index.lock().unwrap_or_else(PoisonError::into_inner);
    t.rows_indexed = idx.rows;
    t.fields = idx.max_fields.max(usize::from(idx.rows > 0));
    t.progress = idx.progress();
}

fn check_disk(s: &mut Session, doc: DocId) -> bool {
    let Some(t) = s.csv.tables.get_mut(&doc) else { return false };
    if t.saving || disk_stamp(&t.path) == t.disk {
        return false;
    }
    if t.dirty() {
        if !t.conflict {
            t.conflict = true;
            return true;
        }
        return false;
    }
    start_index(s, doc);
    true
}

/// The file of `doc` changed on disk (the watcher saw it).
pub(crate) fn file_changed(s: &mut Session, doc: DocId) {
    check_disk(s, doc);
}

// ------------------------------------------------------------------------------ editing

pub fn set_cell(s: &mut Session, doc: DocId, row: u64, col: usize, value: String) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    t.change(|e, rows, fields| e.set_cell(row, col, value, rows, fields))
}

/// Set several cells as one undo step (a paste); cells past the table's edge are skipped.
pub fn set_cells(s: &mut Session, doc: DocId, cells: Vec<(u64, usize, String)>) -> Result<usize, String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    let mut set = 0;
    t.change(|e, rows, fields| {
        let (n_rows, n_cols) = (e.rows(rows), e.column_count(fields));
        for (r, c, v) in cells {
            if r < n_rows && c < n_cols {
                e.set_cell(r, c, v, rows, fields)?;
                set += 1;
            }
        }
        Ok(())
    })?;
    Ok(set)
}

pub fn insert_rows(s: &mut Session, doc: DocId, at: u64, n: usize) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    t.change(|e, rows, _| e.insert_rows(at, n, rows))
}

pub fn delete_rows(s: &mut Session, doc: DocId, at: u64, n: u64) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    t.change(|e, rows, _| e.delete_rows(at, n, rows))
}

pub fn insert_column(s: &mut Session, doc: DocId, at: usize, name: Option<String>) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    if !t.indexed {
        return Err("columns can be added once the whole file has been read".into());
    }
    let header = t.header && t.rows() > 0;
    t.change(|e, rows, fields| {
        e.insert_column(at, fields)?;
        match name {
            Some(n) if header => e.set_cell(0, at, n, rows, fields),
            _ => Ok(()),
        }
    })
}

pub fn delete_column(s: &mut Session, doc: DocId, at: usize) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    if !t.indexed {
        return Err("columns can be removed once the whole file has been read".into());
    }
    t.change(|e, _, fields| e.delete_column(at, fields))
}

pub fn undo(s: &mut Session, doc: DocId) -> bool {
    let Some(t) = s.csv.tables.get_mut(&doc) else { return false };
    if t.saving {
        return false;
    }
    let Some(prev) = t.undo.pop() else { return false };
    t.redo.push(std::mem::replace(&mut t.edits, prev));
    true
}

pub fn redo(s: &mut Session, doc: DocId) -> bool {
    let Some(t) = s.csv.tables.get_mut(&doc) else { return false };
    if t.saving {
        return false;
    }
    let Some(next) = t.redo.pop() else { return false };
    t.undo.push(std::mem::replace(&mut t.edits, next));
    true
}

/// Discard unsaved edits and read the file again.
pub fn reload(s: &mut Session, doc: DocId) {
    start_index(s, doc);
}

/// Change the delimiter (reads the file again; refused with unsaved edits).
pub fn set_delimiter(s: &mut Session, doc: DocId, delimiter: u8) -> Result<(), String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    if t.dirty() {
        return Err("save or undo the changes first".into());
    }
    t.dialect = Dialect { delimiter, ..t.dialect };
    start_index(s, doc);
    Ok(())
}

// ------------------------------------------------------------------------------ saving

/// Start saving `doc` on a worker thread. `force`: even if the file changed on disk meanwhile.
pub fn save(s: &mut Session, doc: DocId, force: bool) -> Result<bool, String> {
    let tx = s.csv.tx.clone();
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    if t.saving {
        return Ok(true);
    }
    if !t.dirty() {
        return Ok(false);
    }
    if !t.indexed {
        return Err("the file is still being read; save when it is done".into());
    }
    if (t.conflict || disk_stamp(&t.path) != t.disk) && !force {
        t.conflict = true;
        return Err(format!("{} changed on disk since it was opened: Reload to see it, or Save Anyway", t.path.display()));
    }
    let index = t.index.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let (path, d, edits, epoch) = (t.path.clone(), t.dialect, t.edits.clone(), t.epoch);
    t.saving = true;
    t.conflict = false;
    std::thread::Builder::new()
        .name("csv-save".into())
        .spawn(move || {
            let result = codecraft_csv::save(&path, &index, d, &edits, |_| true).map_err(|e| e.to_string());
            let _ = tx.send(Reply::Saved { doc, epoch, result });
        })
        .map_err(|e| {
            t.saving = false;
            e.to_string()
        })?;
    Ok(true)
}

/// Save every table with unsaved edits (Save All); errors are reported, not returned.
pub(crate) fn save_all(s: &mut Session) -> usize {
    let docs: Vec<DocId> = s.csv.tables.iter().filter(|(_, t)| t.dirty() && !t.saving).map(|(d, _)| *d).collect();
    let mut started = 0;
    for d in docs {
        match save(s, d, false) {
            Ok(true) => started += 1,
            Ok(false) => {}
            Err(e) => s.status = format!("Cannot save: {e}"),
        }
    }
    started
}

/// Save and wait (closing a tab, quitting): at most `limit`.
pub(crate) fn save_and_wait(s: &mut Session, only: Option<DocId>, limit: Duration) {
    let docs: Vec<DocId> = s.csv.tables.iter().filter(|(d, t)| t.dirty() && only.is_none_or(|o| o == **d)).map(|(d, _)| *d).collect();
    for d in &docs {
        if let Err(e) = save(s, *d, false) {
            log::warn!("saving a table: {e}");
        }
    }
    let deadline = Instant::now() + limit;
    while Instant::now() < deadline && docs.iter().any(|d| s.csv.tables.get(d).is_some_and(|t| t.saving)) {
        match s.csv.rx.recv_timeout(Duration::from_millis(50)) {
            Ok(reply) => {
                handle(s, reply);
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
    }
}

/// A table's tab is closing: save its edits first (like text tabs).
pub(crate) fn closing(s: &mut Session, doc: DocId) {
    if s.csv.tables.get(&doc).is_some_and(CsvTable::dirty) {
        save_and_wait(s, Some(doc), Duration::from_secs(600));
    }
}

// ------------------------------------------------------------------------------ find

/// Find `query` from table row `from` (wrapping) on a worker thread.
pub fn find(s: &mut Session, doc: DocId, query: &str, from: u64) {
    let tx = s.csv.tx.clone();
    let Some(t) = s.csv.tables.get_mut(&doc) else { return };
    t.find.query = query.to_string();
    t.find.message = None;
    if query.is_empty() {
        t.find.hit = None;
        t.find.running = false;
        return;
    }
    if !t.indexed {
        t.find.message = Some("Searching once the file has been read…".into());
    }
    t.find.running = true;
    let index = t.index.lock().unwrap_or_else(PoisonError::into_inner).clone();
    let (path, d, edits, epoch, cancel, q) = (t.path.clone(), t.dialect, t.edits.clone(), t.epoch, t.cancel.clone(), query.to_string());
    let _ = std::thread::Builder::new().name("csv-find".into()).spawn(move || {
        let result = codecraft_csv::find(&path, &index, d, &edits, from, &q, &mut || !cancel.load(Ordering::Relaxed));
        let _ = tx.send(Reply::Found { doc, epoch, query: q, result });
    });
}

/// Find the next match after the current one.
pub fn find_next(s: &mut Session, doc: DocId) {
    let Some(t) = s.csv.tables.get(&doc) else { return };
    let from = t.find.hit.map_or(0, |(r, _)| r + 1);
    let q = t.find.query.clone();
    find(s, doc, &q, from);
}

// ------------------------------------------------------------------------------ describing

pub fn describe(t: &CsvTable) -> Value {
    json!({
        "path": t.path.display().to_string(),
        "delimiter": t.dialect.delimiter_name(),
        "header": t.header,
        "rows": t.rows(),
        "columns": t.columns(),
        "indexed": t.indexed,
        "progress": t.progress,
        "dirty": t.dirty(),
        "saving": t.saving,
        "conflict": t.conflict,
        "canUndo": t.can_undo(),
        "canRedo": t.can_redo(),
        "error": t.error,
        "find": { "query": t.find.query, "running": t.find.running, "hit": t.find.hit.map(|(r, c)| json!({ "row": r, "column": c })), "message": t.find.message },
        "loadedBlocks": t.blocks.len(),
        "cachedBytes": t.cached_bytes,
    })
}

/// Rows `start..start+count` read now (agents and tests; the view uses [`want_rows`]).
pub fn read_rows(s: &mut Session, doc: DocId, start: u64, count: u64) -> Result<Vec<Vec<String>>, String> {
    let t = s.csv.tables.get_mut(&doc).ok_or("no table")?;
    let end = start.saturating_add(count.min(10_000)).min(t.rows());
    let mut need = BTreeSet::new();
    for row in start..end {
        if let Some(RowRef::Source(rec)) = t.edits.locate(row, t.rows_indexed) {
            need.insert(rec / STRIDE);
        }
    }
    for block in need {
        if matches!(t.blocks.get(&block), Some(Block::Rows(_))) {
            continue;
        }
        let span = t.index.lock().unwrap_or_else(PoisonError::into_inner).block_span(block).ok_or("those rows are not read yet")?;
        let rows = codecraft_csv::read_records(&t.path, span.start, span.end, span.rows, t.dialect)?;
        t.put_block(block, Block::Rows(Arc::new(rows)));
    }
    let out = (start..end).map(|r| t.row_values(r).unwrap_or_default()).collect();
    t.evict(&BTreeSet::new());
    Ok(out)
}

/// The column ids (for tests of column edits).
pub fn column_ids(t: &CsvTable) -> Vec<ColId> {
    t.edits.columns(t.fields)
}
