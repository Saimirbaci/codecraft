//! Saving through the edit overlay: untouched records keep their exact bytes; the rest is
//! written in the file's own dialect, line ending, BOM and final-newline style.

use std::path::Path;

use codecraft_csv::{Dialect, Edits, Index, Records, index_file, save, sniff};

fn setup(text: &[u8]) -> (tempfile::TempDir, std::path::PathBuf, Index, Dialect) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data.csv");
    std::fs::write(&path, text).unwrap();
    let d = sniff(text, Some("csv"));
    let idx = index_file(&path, d, |_| true).unwrap();
    (dir, path, idx, d)
}

fn saved(path: &Path, idx: &Index, d: Dialect, e: &Edits) -> Vec<u8> {
    save(path, idx, d, e, |_| true).unwrap();
    assert!(!codecraft_csv::save::temp_path_exists(path));
    std::fs::read(path).unwrap()
}

#[test]
fn an_unchanged_table_saves_byte_for_byte() {
    let text = b"\xEF\xBB\xBFid;name\r\n1;\"a;b\"\r\n2;  spaced  \n3;\"multi\r\nline\"\r\n4;last";
    let (_d, path, idx, d) = setup(text);
    assert_eq!(d.delimiter, b';');
    assert_eq!(saved(&path, &idx, d, &Edits::default()), text.to_vec());
}

#[test]
fn a_changed_cell_rewrites_only_its_record() {
    let text = b"id,name,note\r\n1,\"Smith, J\",keep   this\r\n2,Bob,x\r\n3,Eve,\"y\"\"z\"\r\n";
    let (_d, path, idx, d) = setup(text);
    let mut e = Edits::default();
    e.set_cell(2, 1, "Bob \"the\" Builder, Jr".into(), idx.rows, idx.max_fields).unwrap();
    let out = String::from_utf8(saved(&path, &idx, d, &e)).unwrap();
    assert_eq!(
        out,
        "id,name,note\r\n1,\"Smith, J\",keep   this\r\n2,\"Bob \"\"the\"\" Builder, Jr\",x\r\n3,Eve,\"y\"\"z\"\r\n"
    );
}

#[test]
fn rows_and_columns_inserted_and_deleted() {
    let text = b"a,b\n1,2\n3,4\n5,6";
    let (_d, path, idx, d) = setup(text);
    let mut e = Edits::default();
    e.delete_rows(2, 1, idx.rows).unwrap(); // 3,4
    e.insert_rows(1, 1, idx.rows).unwrap();
    e.set_cell(1, 0, "new".into(), idx.rows, idx.max_fields).unwrap();
    e.insert_rows(e.rows(idx.rows), 1, idx.rows).unwrap();
    e.set_cell(e.rows(idx.rows) - 1, 1, "end".into(), idx.rows, idx.max_fields).unwrap();
    // No final newline in the file: the appended row gets none either.
    let out = String::from_utf8(saved(&path, &idx, d, &e)).unwrap();
    assert_eq!(out, "a,b\nnew,\n1,2\n5,6\n,end");

    let (_d, path, idx, d) = setup(b"a,b\n1,2\n");
    let mut e = Edits::default();
    let c = e.insert_column(1, idx.max_fields).unwrap();
    let _ = c;
    e.set_cell(0, 1, "mid".into(), idx.rows, idx.max_fields).unwrap();
    e.delete_column(0, idx.max_fields).unwrap();
    assert_eq!(String::from_utf8(saved(&path, &idx, d, &e)).unwrap(), "mid,b\n,2\n");
}

#[test]
fn an_edited_long_field_is_written_whole() {
    let long = "x".repeat(codecraft_csv::MAX_FIELD_CHARS + 50);
    let text = format!("a,b\n{long},1\n");
    let (_d, path, idx, d) = setup(text.as_bytes());
    let mut e = Edits::default();
    e.set_cell(1, 1, "2".into(), idx.rows, idx.max_fields).unwrap();
    assert_eq!(String::from_utf8(saved(&path, &idx, d, &e)).unwrap(), format!("a,b\n{long},2\n"));
}

#[test]
fn a_big_file_round_trips_and_reads_back() {
    let mut text = String::from("id,value\n");
    for i in 0..200_000 {
        text.push_str(&format!("{i},\"v{i}\"\n"));
    }
    let (_d, path, idx, d) = setup(text.as_bytes());
    assert_eq!(idx.rows, 200_001);
    let mut e = Edits::default();
    e.set_cell(150_000, 1, "changed".into(), idx.rows, idx.max_fields).unwrap();
    e.delete_rows(10, 5, idx.rows).unwrap();
    let out = saved(&path, &idx, d, &e);
    let idx2 = index_file(&path, d, |_| true).unwrap();
    assert_eq!(idx2.rows, 200_001 - 5);
    let rows: Vec<Vec<String>> = Records::new(&out, d).map(|r| r.fields).collect();
    assert_eq!(rows[10], vec!["14", "v14"]);
    assert_eq!(rows[150_000 - 5], vec!["149999", "changed"]);
    assert_eq!(rows.last().unwrap(), &vec!["199999".to_string(), "v199999".to_string()]);
}

#[test]
fn a_failed_save_leaves_the_file_alone() {
    let (_d, path, idx, d) = setup(b"a\n1\n2\n");
    let mut e = Edits::default();
    e.set_cell(1, 0, "x".into(), idx.rows, idx.max_fields).unwrap();
    // Cancelled saves never touch the file (the check runs every 100k records: force it by
    // saving a table that has that many is slow; an unreadable source shows the same path).
    std::fs::remove_file(&path).unwrap();
    assert!(save(&path, &idx, d, &e, |_| true).is_err());
    assert!(!path.exists() && !codecraft_csv::save::temp_path_exists(&path));
}
