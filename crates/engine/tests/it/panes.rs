//! Terminal Mode end to end: every terminal tab is a pane; split, focus, resize, swap, zoom,
//! grids and closing drive real shells.
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::time::{Duration, Instant};

use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::workspace::panes::PaneView;

fn session(root: &std::path::Path) -> Session {
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.terminal.shell = Some("/bin/sh".into());
    s.execute("file.open", &json!({ "path": root })).unwrap();
    let start = Instant::now();
    while s.jobs_running() && start.elapsed() < crate::patience(Duration::from_secs(30)) {
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
    s
}

fn run(s: &mut Session, id: &str, p: Value) -> Value {
    let r = s.execute(id, &p).unwrap_or_else(|e| panic!("{id}: {e:?}"));
    s.pump();
    r
}

fn focused_tab(s: &Session) -> u64 {
    match s.panes.layout.focused().unwrap().view {
        PaneView::Terminal { tab } => tab,
        PaneView::Web { .. } => panic!("web pane focused"),
    }
}

fn pane_tabs(s: &Session) -> Vec<u64> {
    s.panes
        .layout
        .panes()
        .iter()
        .filter_map(|p| match p.view {
            PaneView::Terminal { tab } => Some(tab),
            PaneView::Web { .. } => None,
        })
        .collect()
}

#[test]
fn terminal_mode_splits_focuses_and_closes_panes() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    assert!(s.execute("pane.splitRight", &Value::Null).is_err(), "pane commands need Terminal Mode");
    run(&mut s, "view.terminalMode", Value::Null);
    assert!(s.panes.mode);
    assert_eq!(s.terminal.tabs.len(), 1, "entering the mode opens a terminal");
    assert_eq!(pane_tabs(&s), [s.terminal.tabs[0].id]);

    let r = run(&mut s, "pane.splitRight", Value::Null);
    let right = r["tab"].as_u64().unwrap();
    assert_eq!(focused_tab(&s), right, "the new pane takes focus");
    assert_eq!(s.terminal.active_tab().unwrap().id, right, "and its tab is the active terminal");
    run(&mut s, "pane.splitDown", Value::Null);
    let below = focused_tab(&s);
    assert_eq!(pane_tabs(&s).len(), 3);

    // Directions: up from the lower-right pane is the upper-right one, left is the first pane.
    run(&mut s, "pane.focusUp", Value::Null);
    assert_eq!(focused_tab(&s), right);
    run(&mut s, "pane.focusLeft", Value::Null);
    let first = focused_tab(&s);
    assert_eq!(first, s.terminal.tabs[0].id);
    run(&mut s, "pane.focus", json!({ "index": 3 }));
    assert_eq!(focused_tab(&s), below);
    run(&mut s, "pane.focusNext", Value::Null);
    assert_eq!(focused_tab(&s), first, "next wraps around");

    // A tab switched elsewhere (⇧⌘], an agent) moves the focus to its pane.
    run(&mut s, "terminal.activate", json!({ "tab": below }));
    assert_eq!(focused_tab(&s), below);

    // A tab opened any other way gets a pane too.
    let other = run(&mut s, "terminal.new", Value::Null)["tab"].as_u64().unwrap();
    assert!(pane_tabs(&s).contains(&other));
    assert_eq!(focused_tab(&s), other);

    // Zoom shows one pane.
    run(&mut s, "pane.zoom", Value::Null);
    assert_eq!(s.panes.rects().len(), 1);
    run(&mut s, "pane.zoom", Value::Null);
    assert_eq!(s.panes.rects().len(), 4);

    // Closing a pane closes its terminal; closing a terminal closes its pane.
    run(&mut s, "pane.close", Value::Null);
    assert!(s.terminal.index_of(other).is_none());
    assert_eq!(pane_tabs(&s).len(), 3);
    run(&mut s, "terminal.close", json!({ "tab": right }));
    assert!(!pane_tabs(&s).contains(&right));
    let list = run(&mut s, "pane.list", Value::Null);
    assert_eq!(list["panes"].as_array().unwrap().len(), 2);
    assert_eq!(list["mode"], true);

    // The last pane closed leaves the mode.
    run(&mut s, "pane.close", Value::Null);
    run(&mut s, "pane.close", Value::Null);
    assert!(!s.panes.mode);
    assert!(s.terminal.tabs.is_empty());
}

#[test]
fn grids_open_terminals_to_fill_them_and_panes_resize_and_swap() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    run(&mut s, "view.terminalMode", json!({ "enabled": true }));
    s.panes.area = codecraft_engine::workspace::panes::PaneRect::new(0.0, 0.0, 1200.0, 900.0);
    let r = run(&mut s, "pane.grid3x3", Value::Null);
    assert_eq!(r["panes"], 9);
    assert_eq!(s.terminal.tabs.len(), 9);
    let rects = s.panes.rects();
    assert_eq!(rects.len(), 9);
    let w0 = rects[0].1.w;
    assert!(rects.iter().all(|(_, r)| (r.w - w0).abs() < 0.5), "equal columns");

    // A smaller grid keeps every pane (more rows).
    run(&mut s, "pane.grid2x2", Value::Null);
    assert_eq!(s.panes.rects().len(), 9);
    assert!(s.execute("pane.layout", &json!({ "columns": 0 })).is_err());
    run(&mut s, "pane.layout", json!({ "columns": 3 }));

    run(&mut s, "pane.focus", json!({ "index": 1 }));
    let before = s.panes.rects()[0].1.w;
    run(&mut s, "pane.resizeRight", Value::Null);
    assert!(s.panes.rects()[0].1.w > before + 10.0);
    run(&mut s, "pane.equalize", Value::Null);
    assert!((s.panes.rects()[0].1.w - before).abs() < 0.5);

    let first = focused_tab(&s);
    run(&mut s, "pane.swapRight", Value::Null);
    assert_eq!(pane_tabs(&s)[1], first, "the view moved right");
    assert_eq!(focused_tab(&s), first, "and kept the focus");

    run(&mut s, "pane.broadcast", Value::Null);
    assert!(s.panes.broadcast);
    run(&mut s, "view.terminalMode", Value::Null);
    assert!(!s.panes.mode);
    assert_eq!(s.terminal.tabs.len(), 9, "leaving the mode keeps the terminals");
    // Back in: the layout is kept.
    run(&mut s, "view.terminalMode", Value::Null);
    assert_eq!(pane_tabs(&s)[1], first);
}

#[test]
fn terminal_mode_and_its_layout_come_back_with_the_session() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    run(&mut s, "view.terminalMode", Value::Null);
    run(&mut s, "pane.splitRight", Value::Null);
    run(&mut s, "pane.splitDown", Value::Null);
    run(&mut s, "pane.resizeLeft", Value::Null);
    let before = s.panes.layout.clone();
    // A web pane with no address yet is not saved.
    s.execute("web.open", &Value::Null).unwrap();
    s.pump();
    let snap = codecraft_engine::session_store::snapshot(&s);
    let saved = snap.panes.clone().expect("the grid is saved");
    assert!(saved.mode);
    assert_eq!(saved.layout.len(), 3, "the empty web pane is left out");
    assert!(saved.web.is_empty());
    s.shutdown();

    let mut again = session(dir.path());
    // Opening the project may already have restored it; restore explicitly into a fresh session.
    if again.terminal.tabs.is_empty() {
        codecraft_engine::session_store::restore(&mut again, &snap);
    }
    again.pump();
    assert!(again.panes.mode, "Terminal Mode is back");
    assert_eq!(again.terminal.tabs.len(), 3);
    assert_eq!(again.panes.layout.len(), 3);
    let shape = |l: &codecraft_engine::workspace::panes::PaneLayout| {
        let area = codecraft_engine::workspace::panes::PaneRect::new(0.0, 0.0, 1000.0, 800.0);
        l.rects(area, 0.0).into_iter().map(|(_, r)| (r.x.round(), r.y.round(), r.w.round(), r.h.round())).collect::<Vec<_>>()
    };
    assert_eq!(shape(&before).len(), 3);
    // The same three-pane shape: the resized column and the split below it.
    let rects = shape(&again.panes.layout);
    assert!(rects[0].2 < 500.0, "the first pane kept its smaller width: {rects:?}");
    assert_eq!(rects[1].0, rects[2].0, "the right column is split in two: {rects:?}");
    again.shutdown();
}
