//! Terminal Mode in the window: the pane grid with real shells (⌘D, ⌘⌥arrows, ⌘digit,
//! broadcast, the layout strip), and a web pane served locally (⌘L, typing an address, link
//! hints, back).
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::io::{Read, Write};
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

use codecraft_engine::workspace::panes::PaneView;
use codecraft_ui_egui::App;

const CMD: Modifiers = Modifiers { alt: false, ctrl: false, shift: false, mac_cmd: true, command: true };

fn settle(h: &mut Harness<'_, App>, what: &str, mut done: impl FnMut(&App) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        h.run_steps(1);
        if done(h.state()) {
            h.run_steps(1);
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    let tabs: Vec<String> = h.state().session.terminal.tabs.iter().map(|t| t.screen.text()).collect();
    panic!("timed out waiting for {what}; terminals:\n{}", tabs.join("\n-----\n"));
}

fn type_line(h: &mut Harness<'_, App>, text: &str) {
    h.event(Event::Text(text.into()));
    h.run_steps(1);
    h.key_press(Key::Enter);
    h.run_steps(1);
}

fn tab_has_line(app: &App, tab: u64, line: &str) -> bool {
    app.session.terminal.tabs.iter().find(|t| t.id == tab).is_some_and(|t| t.screen.text().lines().any(|l| l.trim_end() == line))
}

fn focused_tab(app: &App) -> Option<u64> {
    match app.session.panes.layout.focused()?.view {
        PaneView::Terminal { tab } => Some(tab),
        PaneView::Web { .. } => None,
    }
}

fn app(h_size: egui::Vec2) -> (Harness<'static, App>, tempfile::TempDir) {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut h = Harness::builder().with_size(h_size).build_eframe(move |_| App::ephemeral(Some(root)));
    h.state_mut().session.terminal.shell = Some("/bin/sh".into());
    h.run_steps(2);
    (h, tmp)
}

#[test]
fn the_pane_grid_splits_focuses_and_broadcasts_with_the_keyboard() {
    let (mut h, _dir) = app(egui::vec2(1400.0, 900.0));
    h.key_press_modifiers(Modifiers { ctrl: true, ..CMD }, Key::T);
    settle(&mut h, "Terminal Mode with a shell", |a| a.session.panes.mode && a.session.terminal.tabs.len() == 1);
    assert!(h.query_by_label("Terminal Mode").is_some(), "the strip shows");
    let first = focused_tab(h.state()).unwrap();
    settle(&mut h, "the prompt", |a| a.session.terminal.tabs[0].screen.text().contains('$'));
    type_line(&mut h, "echo one");
    settle(&mut h, "`one`", |a| tab_has_line(a, first, "one"));

    // ⌘D splits right; the new pane takes the keyboard.
    h.key_press_modifiers(CMD, Key::D);
    settle(&mut h, "a second pane", |a| a.session.panes.layout.len() == 2);
    let second = focused_tab(h.state()).unwrap();
    assert_ne!(second, first);
    settle(&mut h, "its prompt", |a| a.session.terminal.tabs.iter().any(|t| t.id == second && t.screen.text().contains('$')));
    type_line(&mut h, "echo two");
    settle(&mut h, "`two` in the second pane", |a| tab_has_line(a, second, "two"));
    assert!(!tab_has_line(h.state(), first, "two"));

    // ⌘⌥← goes back to the first pane, ⌘2 to the second.
    h.key_press_modifiers(Modifiers { alt: true, ..CMD }, Key::ArrowLeft);
    h.run_steps(2);
    assert_eq!(focused_tab(h.state()), Some(first));
    type_line(&mut h, "echo left");
    settle(&mut h, "`left` in the first pane", |a| tab_has_line(a, first, "left"));
    h.key_press_modifiers(CMD, Key::Num2);
    h.run_steps(2);
    assert_eq!(focused_tab(h.state()), Some(second));

    // Broadcast: one line typed, both shells run it.
    h.key_press_modifiers(Modifiers { alt: true, ..CMD }, Key::I);
    h.run_steps(2);
    assert!(h.state().session.panes.broadcast);
    type_line(&mut h, "echo everyone");
    settle(&mut h, "`everyone` in both panes", |a| tab_has_line(a, first, "everyone") && tab_has_line(a, second, "everyone"));
    h.key_press_modifiers(Modifiers { alt: true, ..CMD }, Key::I);
    h.run_steps(1);

    // The strip's 2×2 fills a grid; Exit leaves the mode and keeps the shells.
    h.get_by_label("2×2").click();
    settle(&mut h, "four panes", |a| a.session.panes.layout.len() == 4);
    let rects = h.state().session.panes.rects();
    assert!(rects.iter().all(|(_, r)| (r.w - rects[0].1.w).abs() < 1.0 && r.w > 300.0), "{rects:?}");
    // The idle panes were sized to their panes (the PTY follows once the size settles).
    std::thread::sleep(Duration::from_millis(200));
    h.run_steps(3);
    let sizes: Vec<(u16, u16)> = h.state().session.terminal.tabs.iter().map(|t| t.term.size()).collect();
    assert!(sizes.iter().all(|s| *s == sizes[0]), "{sizes:?}");
    h.get_by_label("Exit").click();
    h.run_steps(2);
    assert!(!h.state().session.panes.mode);
    assert_eq!(h.state().session.terminal.tabs.len(), 4);
    h.state_mut().session.shutdown();
}

fn serve() -> String {
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://127.0.0.1:{}", listener.local_addr().unwrap().port());
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut s) = stream else { continue };
            let mut buf = [0u8; 4096];
            let n = s.read(&mut buf).unwrap_or(0);
            let req = String::from_utf8_lossy(&buf[..n]).to_string();
            let body = if req.starts_with("GET /second") {
                "<title>Second</title><main><h1>Second</h1><p>The second page.</p></main>"
            } else {
                "<title>Start</title><main><h1>Start</h1><p>See <a href='/second'>the second page</a>.</p></main>"
            };
            let _ = write!(s, "HTTP/1.1 200 OK\r\nContent-Type: text/html\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
        }
    });
    base
}

#[test]
fn a_web_pane_beside_a_terminal_takes_an_address_and_follows_hinted_links() {
    let base = serve();
    let (mut h, _dir) = app(egui::vec2(1400.0, 900.0));
    h.state_mut().session.execute("view.terminalMode", &json!({ "enabled": true })).unwrap();
    settle(&mut h, "the terminal pane", |a| a.session.panes.layout.len() == 1);
    // ⌘L from the terminal: a web pane with its address bar focused.
    h.key_press_modifiers(CMD, Key::L);
    settle(&mut h, "a web pane", |a| a.session.panes.layout.len() == 2 && !a.session.web.pages.is_empty());
    h.run_steps(3);
    h.event(Event::Text(format!("{base}/")));
    h.run_steps(1);
    h.key_press(Key::Enter);
    settle(&mut h, "the page", |a| a.session.web.pages[0].page.as_ref().is_some_and(|p| p.title == "Start"));
    h.run_steps(3);
    // f numbers the links; 1 follows the only one.
    h.key_press(Key::F);
    h.run_steps(2);
    h.key_press(Key::Num1);
    settle(&mut h, "the second page", |a| a.session.web.pages[0].page.as_ref().is_some_and(|p| p.title == "Second"));
    // ⇧H goes back (from the cache).
    h.key_press_modifiers(Modifiers::SHIFT, Key::H);
    settle(&mut h, "back", |a| a.session.web.pages[0].page.as_ref().is_some_and(|p| p.title == "Start"));
    // ⌘⌥← to the terminal still works from a web pane.
    h.key_press_modifiers(Modifiers { alt: true, ..CMD }, Key::ArrowLeft);
    h.run_steps(2);
    assert!(focused_tab(h.state()).is_some());
    h.state_mut().session.shutdown();
}
