//! CSV/TSV files as editable tables through the session: open, read lazily, edit, undo, save
//! (byte-preserving), conflicts with changes on disk, close-saves, and switching to text.

use std::path::Path;
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use serde_json::{Value, json};

fn session(dir: &Path) -> Session {
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.join("home"));
    s
}

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&Session) -> bool) {
    let start = Instant::now();
    while !cond(s) {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(20)), "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn state(s: &mut Session) -> Value {
    s.execute("csv.state", &Value::Null).unwrap()
}

fn open(s: &mut Session, path: &Path) -> codecraft_engine::workspace::DocId {
    let editor = s.open_file(path).unwrap();
    let doc = s.ws.editor(editor).unwrap().doc;
    pump_until(s, "the index", |s| s.csv.table(doc).is_some_and(|t| t.indexed));
    doc
}

fn rows(s: &mut Session, start: u64, count: u64) -> Vec<Vec<String>> {
    let r = s.execute("csv.rows", &json!({ "start": start, "count": count })).unwrap();
    serde_json::from_value(r["rows"].clone()).unwrap()
}

fn save(s: &mut Session) {
    s.save_all().unwrap();
    // Saved, then read again from the new file.
    pump_until(s, "the save", |s| s.csv.tables.values().all(|t| !t.saving && !t.dirty() && t.indexed));
}

#[test]
fn a_csv_opens_as_a_table_and_edits_save_byte_for_byte_elsewhere() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("people.csv");
    let original = "name;city;note\r\nAna;Tirana;\"likes; semicolons\"\r\nBen;Berlin;  spaced  \r\nCy;Rome;x\r\n";
    std::fs::write(&path, original).unwrap();
    let mut s = session(dir.path());
    let doc = open(&mut s, &path);
    assert!(s.ws.doc(doc).unwrap().viewer, "the text buffer is never used");
    let st = state(&mut s);
    assert_eq!((st["rows"].as_u64(), st["columns"].as_u64(), st["delimiter"].as_str()), (Some(4), Some(3), Some(";")));
    assert_eq!(rows(&mut s, 1, 1), vec![vec!["Ana", "Tirana", "likes; semicolons"]]);

    s.execute("csv.setCell", &json!({ "row": 2, "column": 1, "value": "Bonn" })).unwrap();
    s.execute("csv.insertRows", &json!({ "at": 4 })).unwrap();
    s.execute("csv.setCells", &json!({ "cells": [{ "row": 4, "column": 0, "value": "Dee" }, { "row": 4, "column": 1, "value": "Oslo" }, { "row": 99, "column": 0, "value": "skipped" }] })).unwrap();
    assert!(state(&mut s)["dirty"].as_bool().unwrap());
    // Undo goes through the IDE's Undo too.
    s.execute("edit.undo", &Value::Null).unwrap();
    assert_eq!(rows(&mut s, 4, 1), vec![vec!["", "", ""]]);
    s.execute("edit.redo", &Value::Null).unwrap();
    save(&mut s);
    let saved = std::fs::read_to_string(&path).unwrap();
    assert_eq!(saved, "name;city;note\r\nAna;Tirana;\"likes; semicolons\"\r\nBen;Bonn;  spaced  \r\nCy;Rome;x\r\nDee;Oslo;\r\n");
    // Read back from the saved file.
    assert_eq!(state(&mut s)["rows"].as_u64(), Some(5));
    assert!(!state(&mut s)["dirty"].as_bool().unwrap());
}

#[test]
fn a_big_file_is_read_in_blocks_within_the_memory_budget() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("big.csv");
    let mut text = String::from("id,payload\n");
    let pad = "p".repeat(200);
    for i in 0..400_000 {
        text.push_str(&format!("{i},{pad}{i}\n"));
    }
    std::fs::write(&path, &text).unwrap();
    drop(text);
    let mut s = session(dir.path());
    let doc = open(&mut s, &path);
    assert_eq!(state(&mut s)["rows"].as_u64(), Some(400_001));
    // Jump around like a scroll bar would.
    for start in [399_990u64, 0, 200_000, 123_457] {
        codecraft_engine::csvtable::want_rows(&mut s, doc, start, start + 40);
        pump_until(&mut s, "visible rows", |s| {
            let t = s.csv.table(doc).unwrap();
            matches!(t.cell(start, 0), codecraft_engine::csvtable::CellText::Text { .. })
        });
        let t = s.csv.table(doc).unwrap();
        let codecraft_engine::csvtable::CellText::Text { text, .. } = t.cell(start, 0) else { unreachable!() };
        let expected = if start == 0 { "id".to_string() } else { (start - 1).to_string() };
        assert_eq!(text, expected);
    }
    let cached = state(&mut s)["cachedBytes"].as_u64().unwrap();
    assert!(cached < 120 << 20, "cached {cached}");
    // Find streams the file.
    s.execute("csv.find", &json!({ "query": format!("{pad}399998") })).unwrap();
    pump_until(&mut s, "find", |s| s.csv.table(doc).is_some_and(|t| !t.find.running));
    assert_eq!(s.csv.table(doc).unwrap().find.hit, Some((399_999, 1)));
}

#[test]
fn a_file_changed_on_disk_reloads_or_blocks_the_save() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.csv");
    std::fs::write(&path, "a,b\n1,2\n").unwrap();
    let mut s = session(dir.path());
    let doc = open(&mut s, &path);
    // No edits: a change on disk just reloads.
    std::fs::write(&path, "a,b\n1,2\n3,4\n").unwrap();
    bump_mtime(&path);
    pump_until(&mut s, "the reload", |s| s.csv.table(doc).is_some_and(|t| t.indexed && t.rows() == 3));
    // With edits: Save refuses until forced.
    s.execute("csv.setCell", &json!({ "row": 1, "column": 0, "value": "mine" })).unwrap();
    std::fs::write(&path, "a,b\ntheirs,2\n3,4\n").unwrap();
    bump_mtime(&path);
    pump_until(&mut s, "the conflict", |s| s.csv.table(doc).is_some_and(|t| t.conflict));
    assert!(s.execute("csv.save", &Value::Null).is_err());
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a,b\ntheirs,2\n3,4\n");
    s.execute("csv.save", &json!({ "force": true })).unwrap();
    pump_until(&mut s, "the save", |s| s.csv.table(doc).is_some_and(|t| !t.saving && !t.dirty() && t.indexed));
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a,b\nmine,2\n3,4\n");
}

fn bump_mtime(path: &Path) {
    let t = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options().write(true).open(path).unwrap().set_modified(t).unwrap();
}

#[test]
fn closing_the_tab_saves_and_text_mode_round_trips() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("t.tsv");
    std::fs::write(&path, "a\tb\n1\t2\n").unwrap();
    let mut s = session(dir.path());
    let doc = open(&mut s, &path);
    assert_eq!(state(&mut s)["delimiter"], "tab");
    s.execute("csv.setCell", &json!({ "row": 1, "column": 1, "value": "two" })).unwrap();
    let editor = s.ws.editor_for_doc(doc).unwrap();
    s.ws.set_active_editor(editor);
    s.execute("window.editorTabs.closeTab", &Value::Null).unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "a\tb\n1\ttwo\n");

    // Open as text, then back as a table.
    let doc = open(&mut s, &path);
    s.execute("csv.openAsText", &Value::Null).unwrap();
    let (_, od) = s.ws.active().unwrap();
    assert!(!od.viewer && od.doc.text() == "a\tb\n1\ttwo\n");
    assert!(s.csv.table(doc).is_none());
    s.execute("csv.openAsTable", &Value::Null).unwrap();
    pump_until(&mut s, "the table", |s| s.csv.tables.values().any(|t| t.indexed));
    assert_eq!(rows(&mut s, 1, 1), vec![vec!["1", "two"]]);
}

#[test]
fn bad_params_and_read_only_files_are_errors_not_crashes() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ro.csv");
    std::fs::write(&path, "a\n1\n").unwrap();
    let mut perms = std::fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    std::fs::set_permissions(&path, perms).unwrap();
    let mut s = session(dir.path());
    let _doc = open(&mut s, &path);
    assert!(s.execute("csv.setCell", &json!({ "row": 1, "column": 0, "value": "x" })).is_err());
    assert!(s.execute("csv.setCell", &json!({ "row": -1, "column": 0, "value": "x" })).is_err());
    assert!(s.execute("csv.deleteRows", &json!({ "at": 50 })).is_err());
    assert!(s.execute("csv.setDelimiter", &json!({ "delimiter": "\"" })).is_err());
    assert!(s.execute("csv.goToRow", &json!({ "row": 9 })).is_err());
    assert_eq!(rows(&mut s, 0, 1000).len(), 2);
}
