//! Table commands for CSV/TSV tabs (`csvtable.rs`). They act on the active tab's table, or on
//! `path` (an open table). Rows and columns are 0-based positions in the table as shown; with
//! a header row (the default) row 0 is the header.

use std::path::PathBuf;

use serde_json::{Value, json};

use codecraft_workspace::DocId;

use crate::commands::{CmdResult, CommandSpec, Context, spec};
use crate::csvtable;
use crate::params::{opt_str, opt_usize};
use crate::{CommandError, Session};

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "csv.state",
            "Table: State",
            None,
            "{path?} → {path, delimiter, header, rows, columns, indexed, progress, dirty, saving, conflict, canUndo, \
             canRedo, error, find}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                s.csv.table(doc).map(csvtable::describe).ok_or_else(no_table)
            },
        ),
        spec(
            "csv.rows",
            "Table: Read Rows",
            None,
            "{start?: row (0), count?: number (100, at most 10000), path?} → {rows: [[string]], total}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let start = opt_u64(p, "start")?.unwrap_or(0);
                let count = opt_u64(p, "count")?.unwrap_or(100);
                let rows = csvtable::read_rows(s, doc, start, count).map_err(CommandError::Failed)?;
                Ok(json!({ "rows": rows, "total": s.csv.table(doc).map(csvtable::CsvTable::rows) }))
            },
        ),
        spec(
            "csv.setCell",
            "Table: Set Cell",
            None,
            "{row, column, value: string, path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let (row, col) = (need_u64(p, "row")?, need_usize(p, "column")?);
                let value = opt_str(p, "value").ok_or_else(|| CommandError::BadParams("value is required".into()))?.to_string();
                csvtable::set_cell(s, doc, row, col, value).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.setCells",
            "Table: Set Cells",
            None,
            "{cells: [{row, column, value}], path?} — one undo step (a paste); cells outside the table are skipped → {set}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let cells = p
                    .get("cells")
                    .and_then(Value::as_array)
                    .ok_or_else(|| CommandError::BadParams("cells is required".into()))?
                    .iter()
                    .take(1_000_000)
                    .map(|c| Ok((need_u64(c, "row")?, need_usize(c, "column")?, opt_str(c, "value").unwrap_or_default().to_string())))
                    .collect::<Result<Vec<_>, CommandError>>()?;
                let set = csvtable::set_cells(s, doc, cells).map_err(CommandError::Failed)?;
                Ok(json!({ "set": set }))
            },
        ),
        spec(
            "csv.insertRows",
            "Table: Insert Rows",
            None,
            "{at: row (the new rows go before it; the row count appends), count?: number (1), path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let at = need_u64(p, "at")?;
                let n = opt_usize(p, "count")?.unwrap_or(1);
                csvtable::insert_rows(s, doc, at, n).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.deleteRows",
            "Table: Delete Rows",
            None,
            "{at: row, count?: number (1), path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let at = need_u64(p, "at")?;
                let n = opt_u64(p, "count")?.unwrap_or(1);
                csvtable::delete_rows(s, doc, at, n).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.insertColumn",
            "Table: Insert Column",
            None,
            "{at: column (the new column goes before it; the column count appends), name?: header text, path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let at = need_usize(p, "at")?;
                let name = opt_str(p, "name").map(str::to_string);
                csvtable::insert_column(s, doc, at, name).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.deleteColumn",
            "Table: Delete Column",
            None,
            "{at: column, path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                csvtable::delete_column(s, doc, need_usize(p, "at")?).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec("csv.undo", "Table: Undo", None, "{path?}", Context::Global, table_open, |s, p| {
            let doc = target(s, p)?;
            Ok(json!({ "undone": csvtable::undo(s, doc) }))
        }),
        spec("csv.redo", "Table: Redo", None, "{path?}", Context::Global, table_open, |s, p| {
            let doc = target(s, p)?;
            Ok(json!({ "redone": csvtable::redo(s, doc) }))
        }),
        spec(
            "csv.save",
            "Table: Save",
            None,
            "{force?: bool (save even if the file changed on disk), path?} — saves in the background: poll \
             `csv.state` until saving is false",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let force = p.get("force").and_then(Value::as_bool).unwrap_or(false);
                let started = csvtable::save(s, doc, force).map_err(CommandError::Failed)?;
                Ok(json!({ "saving": started }))
            },
        ),
        spec(
            "csv.reload",
            "Table: Reload from Disk",
            None,
            "{path?} — discards unsaved changes",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                csvtable::reload(s, doc);
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.find",
            "Table: Find",
            None,
            "{query: string, from?: row (0), path?} — case-insensitive, wraps; runs in the background: poll \
             `csv.state` until find.running is false (find.hit: {row, column})",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let q = opt_str(p, "query").unwrap_or_default().to_string();
                let from = opt_u64(p, "from")?.unwrap_or(0);
                csvtable::find(s, doc, &q, from);
                Ok(Value::Null)
            },
        ),
        spec("csv.findNext", "Table: Find Next", None, "{path?}", Context::Global, table_open, |s, p| {
            let doc = target(s, p)?;
            csvtable::find_next(s, doc);
            Ok(Value::Null)
        }),
        spec(
            "csv.goToRow",
            "Table: Go to Row",
            None,
            "{row, column?: (0), path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let row = need_u64(p, "row")?;
                let col = opt_usize(p, "column")?.unwrap_or(0);
                let t = s.csv.tables.get_mut(&doc).ok_or_else(no_table)?;
                if row >= t.rows() {
                    return Err(CommandError::BadParams(format!("the table has {} rows", t.rows())));
                }
                t.reveal = Some((row, col));
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.setDelimiter",
            "Table: Set Delimiter",
            None,
            "{delimiter: \",\" | \";\" | \"tab\" | \"|\" | one ASCII character, path?} — reads the file again",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let d = match opt_str(p, "delimiter").unwrap_or_default() {
                    "tab" | "\t" => b'\t',
                    one if one.len() == 1 && one.is_ascii() && !matches!(one, "\"" | "\n" | "\r") => one.as_bytes().first().copied().unwrap_or(b','),
                    other => return Err(CommandError::BadParams(format!("`{other}` cannot separate fields"))),
                };
                csvtable::set_delimiter(s, doc, d).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "csv.header",
            "Table: First Row Is Header",
            None,
            "{on?: bool (toggle), path?}",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let t = s.csv.tables.get_mut(&doc).ok_or_else(no_table)?;
                t.header = p.get("on").and_then(Value::as_bool).unwrap_or(!t.header);
                Ok(json!({ "header": t.header }))
            },
        ),
        spec(
            "csv.openAsText",
            "Open as Text",
            None,
            "{path?} — reopen the table's file in the text editor (files up to 50 MB, no unsaved table changes)",
            Context::Global,
            table_open,
            |s, p| {
                let doc = target(s, p)?;
                let t = s.csv.table(doc).ok_or_else(no_table)?;
                if t.dirty() {
                    return Err(CommandError::Failed("save or undo the table's changes first".into()));
                }
                let path = t.path.clone();
                let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
                if size > csvtable::MAX_TEXT_BYTES {
                    return Err(CommandError::Failed(format!(
                        "{} is {} MB; the text editor opens files up to {} MB",
                        path.display(),
                        size >> 20,
                        csvtable::MAX_TEXT_BYTES >> 20
                    )));
                }
                reopen(s, doc, &path, true)
            },
        ),
        spec(
            "csv.openAsTable",
            "Open as Table",
            None,
            "{path?} — reopen a CSV/TSV file shown as text as an editable table (saves the text first)",
            Context::Global,
            |s| match s.ws.active() {
                Some((_, od)) if !od.viewer && od.path.as_deref().is_some_and(csvtable::is_table_path) => Ok(()),
                _ => Err("the active tab is not a CSV or TSV file".into()),
            },
            |s, p| {
                let path = match opt_str(p, "path") {
                    Some(p) => PathBuf::from(p),
                    None => s.ws.active().and_then(|(_, od)| od.path.clone()).ok_or_else(no_table)?,
                };
                let doc = s.ws.doc_by_path(&path).ok_or_else(|| CommandError::Failed(format!("{} is not open", path.display())))?;
                if s.ws.doc(doc).is_some_and(|d| d.doc.is_modified()) {
                    s.save_all()?;
                }
                reopen(s, doc, &path, false)
            },
        ),
    ]
}

/// Close every tab of `doc` and open `path` again, as text or as a table.
fn reopen(s: &mut Session, doc: DocId, path: &std::path::Path, as_text: bool) -> CmdResult {
    if as_text {
        s.csv.as_text.insert(path.to_path_buf());
    } else {
        s.csv.as_text.remove(path);
    }
    let editors = s.ws.editors_for_doc(doc);
    for e in editors {
        crate::window_cmds::close(s, e);
    }
    s.csv.tables.remove(&doc);
    s.open_file(path)?;
    Ok(Value::Null)
}

fn no_table() -> CommandError {
    CommandError::Disabled("no CSV or TSV table is open".into())
}

fn table_open(s: &Session) -> Result<(), String> {
    if s.csv.tables.is_empty() { Err("no CSV or TSV table is open".into()) } else { Ok(()) }
}

fn target(s: &Session, p: &Value) -> Result<DocId, CommandError> {
    if let Some(raw) = opt_str(p, "path") {
        let path = PathBuf::from(raw);
        return s.csv.tables.iter().find(|(_, t)| t.path == path).map(|(d, _)| *d).ok_or_else(no_table);
    }
    csvtable::active(s).ok_or_else(no_table)
}

fn opt_u64(p: &Value, key: &str) -> Result<Option<u64>, CommandError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v.as_u64().map(Some).ok_or_else(|| CommandError::BadParams(format!("{key} must be a non-negative number"))),
    }
}

fn need_u64(p: &Value, key: &str) -> Result<u64, CommandError> {
    opt_u64(p, key)?.ok_or_else(|| CommandError::BadParams(format!("{key} is required")))
}

fn need_usize(p: &Value, key: &str) -> Result<usize, CommandError> {
    opt_usize(p, key)?.ok_or_else(|| CommandError::BadParams(format!("{key} is required")))
}
