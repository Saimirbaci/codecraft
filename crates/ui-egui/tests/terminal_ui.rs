//! The Terminal tool window driven headlessly: typing goes to the shell (not the editor), Ctrl+C
//! reaches the program, Cmd+K clears, Cmd+digit still toggles tool windows.
//! Set `CODECRAFT_SNAPSHOT_DIR` to also write a PNG for a visual check.
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui::{Event, Key, Modifiers};
use egui_kittest::Harness;
use serde_json::json;

use codecraft_engine::workspace::ToolWindowId;
use codecraft_ui_egui::App;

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
    let text = h.state().session.terminal.active_tab().map(|t| t.screen.text()).unwrap_or_default();
    panic!("timed out waiting for {what}; terminal:\n{text}");
}

fn screen_has_line(app: &App, line: &str) -> bool {
    app.session.terminal.active_tab().is_some_and(|t| t.screen.text().lines().any(|l| l.trim_end() == line))
}

fn snapshot(h: &mut Harness<'_, App>, name: &str) {
    let Some(dir) = std::env::var_os("CODECRAFT_SNAPSHOT_DIR") else { return };
    let image = h.render().unwrap();
    image.save(PathBuf::from(dir).join(format!("{name}.png"))).unwrap();
}

fn type_text(h: &mut Harness<'_, App>, text: &str) {
    h.event(Event::Text(text.into()));
    h.run_steps(1);
}

#[test]
fn typing_in_the_terminal_runs_commands() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "keep me\n").unwrap();
    let file = root.join("notes.txt");
    let open = root.clone();
    let mut h =
        Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |_| App::ephemeral(Some(open)));
    h.run_steps(2);
    h.state_mut().session.execute("file.open", &json!({ "path": file })).unwrap();
    h.run_steps(2);

    // Opening a tab shows the window and focuses the grid.
    h.state_mut().session.execute("terminal.new", &json!({})).unwrap();
    settle(&mut h, "the shell prompt", |a| {
        a.session.terminal.active_tab().is_some_and(|t| t.screen.text().contains('$'))
    });
    settle(&mut h, "terminal focus", |a| a.session.terminal.tabs.len() == 1);
    h.run_steps(2);

    type_text(&mut h, "echo hi");
    h.key_press(Key::Enter);
    settle(&mut h, "`hi` from the shell", |a| screen_has_line(a, "hi"));
    let doc = h.state().session.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    assert_eq!(doc, "keep me\n", "keys went to the terminal, not the editor");

    // Ctrl+C reaches the program (the shell prints ^C and a fresh prompt).
    type_text(&mut h, "sleep 100");
    h.key_press(Key::Enter);
    h.run_steps(5);
    std::thread::sleep(Duration::from_millis(300));
    h.key_press_modifiers(Modifiers::CTRL, Key::C);
    type_text(&mut h, "echo done-$((2+3))");
    h.key_press(Key::Enter);
    settle(&mut h, "Ctrl+C then a command", |a| screen_has_line(a, "done-5"));
    snapshot(&mut h, "terminal");

    // Tab goes to the shell (completion), not to egui's focus traversal.
    type_text(&mut h, "echo tab");
    h.key_press(Key::Tab);
    h.run_steps(2);
    assert!(h.ctx.memory(|m| m.has_focus(egui::Id::new("codecraft-terminal-grid"))), "Tab kept the focus");
    type_text(&mut h, "-ok");
    h.key_press(Key::Enter);
    settle(&mut h, "the line typed around Tab", |a| screen_has_line(a, "tab-ok"));

    // Cmd+K clears the terminal (not Commit), Cmd+1 still toggles the Project window.
    h.key_press_modifiers(Modifiers::MAC_CMD | Modifiers::COMMAND, Key::K);
    settle(&mut h, "cleared", |a| a.session.terminal.active_tab().is_some_and(|t| !t.screen.text().contains("done-5")));
    let project_visible = h.state().session.ws.layout.is_visible(ToolWindowId::Project);
    h.key_press_modifiers(Modifiers::MAC_CMD | Modifiers::COMMAND, Key::Num1);
    h.run_steps(2);
    assert_ne!(h.state().session.ws.layout.is_visible(ToolWindowId::Project), project_visible);

    // Shutdown leaves nothing running.
    let pid = h.state().session.terminal.active_tab().and_then(|t| t.term.pid()).unwrap();
    h.state_mut().session.shutdown();
    let start = Instant::now();
    loop {
        let out = std::process::Command::new("/bin/ps").args(["-o", "stat=", "-p", &pid.to_string()]).output().unwrap();
        let stat = String::from_utf8_lossy(&out.stdout).trim().to_string();
        if stat.is_empty() || stat.starts_with('Z') {
            break;
        }
        assert!(start.elapsed() < Duration::from_secs(5), "the shell survived shutdown");
        std::thread::sleep(Duration::from_millis(30));
    }
}

#[test]
fn renaming_a_tab_in_place() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    std::fs::write(root.join("notes.txt"), "keep me\n").unwrap();
    let file = root.join("notes.txt");
    let open = root.clone();
    let mut h =
        Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |_| App::ephemeral(Some(open)));
    h.run_steps(2);
    h.state_mut().session.execute("file.open", &json!({ "path": file })).unwrap();
    let tab = h.state_mut().session.execute("terminal.new", &json!({})).unwrap()["tab"].as_u64().unwrap();
    settle(&mut h, "the shell prompt", |a| {
        a.session.terminal.active_tab().is_some_and(|t| t.screen.text().contains('$'))
    });

    // Rename Tab… (no title) opens the name field with the name selected; typing replaces it.
    h.state_mut().session.execute("terminal.rename", &json!({})).unwrap();
    h.run_steps(3);
    assert!(h.ctx.memory(|m| m.has_focus(egui::Id::new("codecraft-terminal-rename"))), "the field has focus");
    type_text(&mut h, "API server");
    h.key_press(Key::Enter);
    h.run_steps(3);
    let t = h.state().session.terminal.active_tab().unwrap();
    assert_eq!((t.id, t.title(), t.renamed), (tab, "API server", true));
    assert_eq!(h.state().session.ws.active().map(|(_, d)| d.doc.text()).unwrap(), "keep me\n");
    assert!(!t.screen.text().contains("API server"), "the name was not typed into the shell");
    assert!(h.ctx.memory(|m| m.has_focus(egui::Id::new("codecraft-terminal-grid"))), "back to the shell");
    snapshot(&mut h, "terminal-renamed");

    // Escape cancels.
    h.state_mut().session.execute("terminal.rename", &json!({})).unwrap();
    h.run_steps(3);
    type_text(&mut h, "never");
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert_eq!(h.state().session.terminal.active_tab().unwrap().title(), "API server");
    h.state_mut().session.shutdown();
}

/// Shift+Enter sends a line feed (a new line in Claude Code's prompt), Enter a carriage return.
#[test]
fn shift_enter_sends_a_line_feed() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let mut h =
        Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |_| App::ephemeral(Some(root)));
    h.run_steps(2);
    h.state_mut().session.execute("terminal.new", &json!({})).unwrap();
    settle(&mut h, "the shell prompt", |a| {
        a.session.terminal.active_tab().is_some_and(|t| t.screen.text().contains('$'))
    });
    h.run_steps(2);

    // Raw mode: the program sees the keys' bytes untranslated and prints them in hex.
    type_text(&mut h, "stty raw -echo; v=$(head -c 2 | od -An -tx1); stty sane; echo \"bytes:$v\" | tr -s ' '");
    h.key_press(Key::Enter);
    h.run_steps(5);
    std::thread::sleep(Duration::from_millis(300));
    h.key_press_modifiers(Modifiers::SHIFT, Key::Enter);
    h.key_press(Key::Enter);
    settle(&mut h, "the bytes of Shift+Enter, Enter", |a| screen_has_line(a, "bytes: 0a 0d"));
}

#[derive(Debug)]
struct Dropped(PathBuf);

impl egui::DroppedFile for Dropped {
    fn path(&self) -> &std::path::Path {
        &self.0
    }
    fn bytes(&self) -> Result<Vec<u8>, String> {
        std::fs::read(&self.0).map_err(|e| e.to_string())
    }
}

fn drop_file(h: &mut Harness<'_, App>, path: &std::path::Path) {
    h.input_mut().dropped_files.push(std::sync::Arc::new(Dropped(path.to_path_buf())));
    h.run_steps(2);
}

#[test]
fn files_dropped_on_the_focused_terminal_type_their_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let root = tmp.path().canonicalize().unwrap();
    let shot = root.join("Screenshot 2026-12-11 at 10.00.00.png");
    std::fs::write(&shot, b"\x89PNG").unwrap();
    let open = root.clone();
    let mut h =
        Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |_| App::ephemeral(Some(open)));
    h.run_steps(2);
    h.state_mut().session.execute("terminal.new", &json!({})).unwrap();
    settle(&mut h, "the shell prompt", |a| {
        a.session.terminal.active_tab().is_some_and(|t| t.screen.text().contains('$'))
    });
    h.run_steps(2);
    assert!(h.ctx.memory(|m| m.has_focus(egui::Id::new("codecraft-terminal-grid"))));

    // As in `claude`: the path arrives as typed text, escaped for the shell; no editor opens.
    type_text(&mut h, "printf '<%s>' ");
    drop_file(&mut h, &shot);
    type_text(&mut h, "; echo");
    h.key_press(Key::Enter);
    let line = format!("<{}>", shot.display());
    settle(&mut h, "the dropped path", |a| screen_has_line(a, &line));
    assert!(h.state().session.ws.tabs().is_empty(), "the drop did not open an editor");

    // With the focus elsewhere (and no pointer over the terminal) a drop opens the file as before.
    h.ctx.memory_mut(|m| m.surrender_focus(egui::Id::new("codecraft-terminal-grid")));
    h.run_steps(1);
    let notes = root.join("notes.txt");
    std::fs::write(&notes, "hi\n").unwrap();
    drop_file(&mut h, &notes);
    assert_eq!(h.state().session.ws.tabs().len(), 1, "opened in an editor");
}
