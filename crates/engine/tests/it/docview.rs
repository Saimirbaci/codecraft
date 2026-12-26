//! The document viewer (PDF/DOCX tabs) through the session, against a fake helper: this test
//! binary itself, run as `fake_helper` (`CODECRAFT_TEST_DOCVIEW_HELPER=1`), speaks the helper's
//! protocol. A file named `crash.pdf` makes it die when page 2 is rendered.
#![cfg(unix)]

use std::io::{BufRead, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use serde_json::{Value, json};

/// The fake helper (only when the wrapper runs it).
#[test]
fn fake_helper() {
    if std::env::var_os("CODECRAFT_TEST_DOCVIEW_HELPER").is_none() {
        return;
    }
    let mut path = String::new();
    let stdin = std::io::stdin();
    let mut out = std::io::stdout();
    for line in stdin.lock().lines() {
        let Ok(line) = line else { return };
        let Ok(req) = serde_json::from_str::<Value>(&line) else { continue };
        let id = req["id"].clone();
        let reply = match req["op"].as_str() {
            Some("open") => {
                path = req["path"].as_str().unwrap_or_default().to_string();
                json!({ "id": id, "ok": true, "kind": "pdf", "title": "Fake", "warnings": [],
                    "pages": [{ "width": 100.0, "height": 200.0 }, { "width": 100.0, "height": 200.0 }, { "width": 50.0, "height": 50.0 }] })
            }
            Some("render") => {
                let page = req["page"].as_u64().unwrap_or(0);
                if path.ends_with("crash.pdf") && page == 1 {
                    std::process::exit(3);
                }
                let scale = req["scale"].as_f64().unwrap_or(1.0);
                let (pw, ph) = if page == 2 { (50.0, 50.0) } else { (100.0, 200.0) };
                let (w, h) = ((pw * scale).round() as u64, (ph * scale).round() as u64);
                let out_path = req["out"].as_str().unwrap_or_default().to_string();
                let tmp = format!("{out_path}.tmp");
                std::fs::write(&tmp, vec![200u8; (w * h * 4) as usize]).unwrap();
                std::fs::rename(&tmp, &out_path).unwrap();
                json!({ "id": id, "ok": true, "width": w, "height": h })
            }
            Some("text") => {
                let page = req["page"].as_u64().unwrap_or(0);
                let spans = match page {
                    0 => json!([{ "text": "Invoice total", "x": 10.0, "y": 20.0, "width": 60.0, "height": 10.0 }, { "text": "due", "x": 72.0, "y": 20.0, "width": 15.0, "height": 10.0 }]),
                    1 => json!([{ "text": "TOTAL again", "x": 10.0, "y": 50.0, "width": 50.0, "height": 10.0 }]),
                    _ => json!([]),
                };
                json!({ "id": id, "ok": true, "spans": spans })
            }
            Some("shutdown") => {
                let _ = writeln!(out, "{}", json!({ "id": id, "ok": true }));
                return;
            }
            _ => json!({ "id": id, "ok": false, "error": "unknown op" }),
        };
        writeln!(out, "{reply}").unwrap();
        out.flush().unwrap();
    }
}

fn wrapper(dir: &Path) -> PathBuf {
    let exe = std::env::current_exe().unwrap();
    let script = dir.join("fake-docview");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nCODECRAFT_TEST_DOCVIEW_HELPER=1 exec '{}' --exact docview::fake_helper --nocapture --quiet --test-threads=1\n",
            exe.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    script
}

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&mut Session) -> bool) {
    let start = Instant::now();
    while !cond(s) {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(20)), "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn session(dir: &Path) -> Session {
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.join("home"));
    s.docview.program = Some(wrapper(dir));
    s.docview.cache_dir = Some(dir.join("cache"));
    std::fs::create_dir_all(dir.join("cache")).unwrap();
    s
}

#[test]
fn a_pdf_opens_as_pages_renders_finds_and_is_never_saved() {
    let dir = tempfile::tempdir().unwrap();
    let pdf = dir.path().join("report.pdf");
    let original = b"%PDF-1.7 original bytes".to_vec();
    std::fs::write(&pdf, &original).unwrap();
    let mut s = session(dir.path());

    let editor = s.open_file(&pdf).unwrap();
    let doc = s.ws.editor(editor).unwrap().doc;
    assert!(s.ws.doc(doc).unwrap().viewer && s.ws.doc(doc).unwrap().read_only);
    pump_until(&mut s, "the open", |s| s.docview.view(doc).is_some_and(|v| v.ready()));
    let st = s.execute("docview.state", &Value::Null).unwrap();
    assert_eq!((st["pages"].as_u64(), st["kind"].as_str(), st["title"].as_str()), (Some(3), Some("pdf"), Some("Fake")));

    // The view asks for the pages it shows; at most two render at once; all arrive.
    codecraft_engine::docview::want_pages(&mut s, doc, &[0, 1, 2], 1.5);
    pump_until(&mut s, "three pages", |s| {
        codecraft_engine::docview::want_pages(s, doc, &[0, 1, 2], 1.5);
        s.docview.view(doc).is_some_and(|v| v.images.len() == 3)
    });
    let v = s.docview.view(doc).unwrap();
    let img = v.image(0).unwrap();
    assert_eq!((img.width, img.height, img.rgba.len()), (150, 300, 150 * 300 * 4));
    assert_eq!(v.image(2).unwrap().width, 75);
    let leftovers: Vec<_> = std::fs::read_dir(dir.path().join("cache")).unwrap().collect();
    assert!(leftovers.is_empty(), "render files are removed: {leftovers:?}");

    // Find reads every page's text, case-insensitively, in page order.
    s.execute("docview.find", &json!({ "query": "total" })).unwrap();
    pump_until(&mut s, "find", |s| s.docview.view(doc).is_some_and(|v| v.find.pending_pages == 0));
    let f = &s.docview.view(doc).unwrap().find;
    assert_eq!(f.matches.iter().map(|m| m.page).collect::<Vec<_>>(), vec![0, 1]);
    assert_eq!(f.current, Some(0));
    let next = s.execute("docview.findNext", &Value::Null).unwrap();
    assert_eq!((next["current"].as_u64(), next["page"].as_u64()), (Some(2), Some(2)));
    let text = s.execute("docview.pageText", &json!({ "page": 1 })).unwrap();
    assert_eq!(text["text"], "Invoice total due");

    // Zoom is clamped; saving never writes the file; text commands refuse the viewer tab.
    let z = s.execute("docview.zoom", &json!({ "zoom": 100.0 })).unwrap();
    assert_eq!(z["zoom"].as_f64(), Some(f64::from(codecraft_engine::docview::MAX_ZOOM)));
    let _ = s.save_all();
    assert_eq!(std::fs::read(&pdf).unwrap(), original, "the PDF is never overwritten");
    // Add BOM would rewrite the file's bytes: refused for a viewer tab.
    assert!(s.execute("file.fileProperties.addBom", &Value::Null).is_err());
    assert_eq!(std::fs::read(&pdf).unwrap(), original);

    // A change on disk (PdfCraft saved it) reloads the view.
    std::thread::sleep(Duration::from_millis(20));
    std::fs::write(&pdf, b"%PDF-1.7 edited").unwrap();
    let t = std::time::SystemTime::now() + Duration::from_secs(5);
    std::fs::File::options().write(true).open(&pdf).unwrap().set_modified(t).unwrap();
    pump_until(&mut s, "the reload", |s| s.docview.view(doc).is_some_and(|v| v.ready() && v.images.is_empty()));

    // Closing the tab stops the helper and forgets the view.
    s.ws.close_editor(editor);
    pump_until(&mut s, "the view to go", |s| s.docview.views.is_empty());
}

#[test]
fn a_page_that_crashes_the_helper_is_skipped_and_the_rest_still_render() {
    let dir = tempfile::tempdir().unwrap();
    let pdf = dir.path().join("crash.pdf");
    std::fs::write(&pdf, b"%PDF").unwrap();
    let mut s = session(dir.path());
    let editor = s.open_file(&pdf).unwrap();
    let doc = s.ws.editor(editor).unwrap().doc;
    pump_until(&mut s, "the open", |s| s.docview.view(doc).is_some_and(|v| v.ready()));
    pump_until(&mut s, "pages 1 and 3", |s| {
        codecraft_engine::docview::want_pages(s, doc, &[0, 1, 2], 1.0);
        s.docview.view(doc).is_some_and(|v| v.image(0).is_some() && v.image(2).is_some() && v.failed_pages.contains(&1))
    });
    let v = s.docview.view(doc).unwrap();
    assert!(v.ready(), "the view recovered with a new helper: {:?}", v.state);
    assert!(v.image(1).is_none());
}

#[test]
fn without_a_helper_the_tab_explains_and_offers_another_app() {
    let dir = tempfile::tempdir().unwrap();
    let doc_path = dir.path().join("letter.docx");
    std::fs::write(&doc_path, b"PK").unwrap();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.path().join("home"));
    s.docview.program = Some(dir.path().join("missing-helper"));
    let editor = s.open_file(&doc_path).unwrap();
    let doc = s.ws.editor(editor).unwrap().doc;
    pump_until(&mut s, "the failure", |s| {
        s.docview.view(doc).is_some_and(|v| matches!(v.state, codecraft_engine::docview::ViewState::Failed { .. }))
    });
    assert_eq!(codecraft_engine::docview::editor_app(&doc_path).1, "WordCraft");
}

/// The real helper (opt-in: `CODECRAFT_DOCVIEW=<built codecraft-docview>`) on its own fixtures:
/// both formats open, render with ink on the page, and find their text.
#[test]
fn the_real_helper_shows_the_pdf_and_docx_fixtures() {
    let Some(helper) = std::env::var_os("CODECRAFT_DOCVIEW").map(PathBuf::from) else { return };
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../docview/tests/fixtures");
    for (name, pages, kind) in [("hello.pdf", 2, "pdf"), ("hello.docx", 1, "docx")] {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join(name);
        std::fs::copy(fixtures.join(name), &file).unwrap();
        let mut s = session(dir.path());
        s.docview.program = Some(helper.clone());
        let editor = s.open_file(&file).unwrap();
        let doc = s.ws.editor(editor).unwrap().doc;
        pump_until(&mut s, "the open", |s| s.docview.view(doc).is_some_and(|v| v.ready() || matches!(v.state, codecraft_engine::docview::ViewState::Failed { .. })));
        let st = s.execute("docview.state", &Value::Null).unwrap();
        assert_eq!((st["pages"].as_u64(), st["kind"].as_str()), (Some(pages), Some(kind)), "{st}");
        pump_until(&mut s, "page 1", |s| {
            codecraft_engine::docview::want_pages(s, doc, &[0], 2.0);
            s.docview.view(doc).is_some_and(|v| v.image(0).is_some())
        });
        let img = s.docview.view(doc).unwrap().image(0).unwrap().clone();
        assert!(img.rgba.chunks(4).any(|px| px[0] < 128), "{name}: the page has ink");
        s.execute("docview.find", &json!({ "query": "hello docview" })).unwrap();
        pump_until(&mut s, "find", |s| s.docview.view(doc).is_some_and(|v| v.find.pending_pages == 0));
        assert_eq!(s.docview.view(doc).unwrap().find.matches.len(), 1, "{name}");
        let _ = s.save_all();
        assert_eq!(std::fs::read(&file).unwrap(), std::fs::read(fixtures.join(name)).unwrap(), "{name} is unchanged");
    }
}
