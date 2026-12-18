//! The Git UI driven headlessly on temp repositories: the commit flow in the Commit tool window
//! (Cmd+K, check an unversioned file, type a message, Commit) and gutter change markers after an
//! edit (marker popup, Rollback).
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use egui::accesskit::Role;
use egui::{Key, Modifiers};
use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

use codecraft_engine::vcs_git::{FileState, LineChangeKind};
use codecraft_ui_egui::App;
use codecraft_workspace::ToolWindowId;

const CMD: Modifiers = Modifiers { alt: false, ctrl: false, shift: false, mac_cmd: true, command: true };

fn git_available() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn env(home: &Path) -> Vec<(String, String)> {
    vec![
        ("HOME".into(), home.display().to_string()),
        ("GIT_CONFIG_GLOBAL".into(), home.join(".gitconfig").display().to_string()),
        ("GIT_CONFIG_NOSYSTEM".into(), "1".into()),
    ]
}

fn git(dir: &Path, home: &Path, args: &[&str]) -> String {
    let out = Command::new("git").args(args).current_dir(dir).envs(env(home)).output().unwrap();
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8_lossy(&out.stdout).into_owned()
}

/// A repository with one commit of `files`; returns (root, home).
fn repo(dir: &Path, files: &[(&str, &str)]) -> (PathBuf, PathBuf) {
    let base = dir.canonicalize().unwrap();
    let home = base.join("home");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::write(
        home.join(".gitconfig"),
        "[user]\n\tname = Test User\n\temail = test@example.com\n[commit]\n\tgpgsign = false\n",
    )
    .unwrap();
    let root = base.join("project");
    std::fs::create_dir_all(&root).unwrap();
    git(&root, &home, &["init", "-q", "-b", "main"]);
    for (f, t) in files {
        std::fs::write(root.join(f), t).unwrap();
    }
    git(&root, &home, &["add", "-A"]);
    git(&root, &home, &["commit", "-qm", "initial"]);
    (root, home)
}

fn settle(h: &mut Harness<'_, App>, what: &str, mut done: impl FnMut(&App) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        h.run_steps(1);
        if done(h.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}: {}", h.state().session.status);
}

fn harness(root: &Path, home: &Path) -> Harness<'static, App> {
    let mut h = Harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_eframe({
        let root = root.to_path_buf();
        move |_| App::ephemeral(Some(root))
    });
    h.state_mut().session.vcs.set_git_env(env(home));
    settle(&mut h, "repository", |a| a.session.vcs.repo.is_some() && a.session.vcs.status.branch.head.is_some());
    h
}

#[test]
fn commit_flow_in_the_commit_tool_window() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = repo(dir.path(), &[("a.txt", "a\n")]);
    std::fs::write(root.join("a.txt"), "a2\n").unwrap();
    std::fs::write(root.join("new.txt"), "new\n").unwrap();
    let mut h = harness(&root, &home);
    h.state_mut().session.execute("vcs.refresh", &json!({})).unwrap();
    settle(&mut h, "changes", |a| a.session.vcs.status.files.len() == 2);

    // Cmd+K shows the Commit tool window with the message box focused.
    h.key_press_modifiers(CMD, Key::K);
    h.run_steps(3);
    assert!(h.state().session.ws.layout.is_visible(ToolWindowId::Commit));
    assert!(h.get_by_label("Commit Message").is_focused());
    // The unversioned file is not included until checked.
    assert_eq!(h.state().session.vcs.included_paths(), vec!["a.txt".to_string()]);
    h.get_by_label("Include new.txt").click();
    h.run_steps(2);
    assert_eq!(h.state().session.vcs.included_paths(), vec!["a.txt".to_string(), "new.txt".to_string()]);
    // Selecting a change previews its diff.
    h.get_by_label("a.txt").click();
    settle(&mut h, "preview", |a| a.session.vcs.preview.as_ref().is_some_and(|p| !p.loading && p.new == "a2\n"));
    // Type the message and commit.
    h.get_by_label("Commit Message").focus();
    h.run_steps(1);
    h.get_by_label("Commit Message").type_text("Add new.txt");
    h.run_steps(2);
    assert_eq!(h.state().session.vcs.commit.message, "Add new.txt");
    h.get_by_role_and_label(Role::Button, "Commit").click();
    h.run_steps(1);
    settle(&mut h, "commit", |a| {
        a.session.vcs.op.is_none() && a.session.vcs.status.files.is_empty() && a.session.vcs.commit.message.is_empty()
    });
    assert_eq!(git(&root, &home, &["log", "-1", "--format=%s"]).trim(), "Add new.txt");
    assert_eq!(git(&root, &home, &["show", "--name-only", "--format=", "HEAD"]).trim(), "a.txt\nnew.txt");
    // Cmd+Enter in the message box commits too.
    std::fs::write(root.join("a.txt"), "a3\n").unwrap();
    h.state_mut().session.execute("vcs.refresh", &json!({})).unwrap();
    settle(&mut h, "modified", |a| a.session.vcs.status.files.len() == 1);
    h.get_by_label("Commit Message").focus();
    h.run_steps(1);
    h.get_by_label("Commit Message").type_text("Third");
    h.run_steps(1);
    h.key_press_modifiers(CMD, Key::Enter);
    settle(&mut h, "second commit", |a| a.session.vcs.op.is_none() && a.session.vcs.status.files.is_empty());
    assert_eq!(git(&root, &home, &["log", "-1", "--format=%s"]).trim(), "Third");
    h.state_mut().session.shutdown();
}

#[test]
fn gutter_markers_after_an_edit_and_hunk_rollback() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = repo(dir.path(), &[("main.rs", "fn main() {\n    let x = 1;\n}\n")]);
    let mut h = harness(&root, &home);
    let file = root.join("main.rs");
    h.state_mut().session.execute("file.open", &json!({ "path": file })).unwrap();
    h.run_steps(2);
    let doc = h.state().session.ws.active().unwrap().1.id;
    // Edit line 2 through the editor: a modified marker appears.
    h.state_mut().session.execute("editor.setSelection", &json!({ "anchor": 20, "head": 21 })).unwrap();
    h.state_mut().session.execute("editor.type", &json!({ "text": "42" })).unwrap();
    settle(&mut h, "marker", |a| {
        a.session.vcs.markers(doc).iter().any(|c| c.kind == LineChangeKind::Modified && c.start == 1)
    });
    // The tab shows the file as modified (blue).
    assert_eq!(h.state().session.vcs.file_state(&file), None, "not saved yet: git sees no change");
    h.run_steps(2);
    // The marker popup: Rollback restores the committed line.
    h.state_mut().session.execute("vcs.showHunk", &json!({ "line": 1 })).unwrap();
    h.run_steps(2);
    assert!(h.query_by_label("Modified lines").is_some());
    h.get_by_label("Rollback").click();
    h.run_steps(2);
    assert_eq!(h.state().session.ws.active().unwrap().1.doc.text(), "fn main() {\n    let x = 1;\n}\n");
    settle(&mut h, "no markers", |a| a.session.vcs.markers(doc).is_empty());
    assert!(h.state().session.vcs.hunk.is_none());
    // Saving a change colours the file as modified.
    h.state_mut().session.execute("editor.type", &json!({ "text": "// x\n" })).unwrap();
    h.state_mut().session.save_all().unwrap();
    h.state_mut().session.execute("vcs.refresh", &json!({})).unwrap();
    settle(&mut h, "modified state", |a| a.session.vcs.file_state(&file) == Some(FileState::Modified));
    h.state_mut().session.shutdown();
}

fn right_click(h: &mut Harness<'_, App>, pos: egui::Pos2) {
    h.event(egui::Event::PointerMoved(pos));
    h.run_steps(1);
    for pressed in [true, false] {
        h.event(egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        });
        h.run_steps(1);
    }
    h.run_steps(2);
}

#[test]
fn editor_context_menu_git_show_diff_opens_the_diff() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = repo(dir.path(), &[("a.txt", "one\ntwo\n")]);
    std::fs::write(root.join("a.txt"), "one\nTWO\n").unwrap();
    let mut h = harness(&root, &home);
    // The Git windows were drawn by the toolbar's branch widget, so with the toolbar hidden Show
    // Diff loaded the diff and never showed it.
    h.state_mut().session.ws.settings.show_toolbar = false;
    h.state_mut().session.execute("file.open", &json!({ "path": root.join("a.txt") })).unwrap();
    h.run_steps(3);
    right_click(&mut h, egui::pos2(700.0, 300.0));
    h.get_by_label("Git ⏵").hover();
    h.run_steps(3);
    h.get_by_label("Show Diff").click();
    h.run_steps(2);
    settle(&mut h, "the diff", |a| a.session.vcs.compare.as_ref().is_some_and(|c| !c.loading));
    h.run_steps(2);
    let c = h.state().session.vcs.compare.clone().unwrap();
    assert_eq!((c.old.as_str(), c.new.as_str()), ("one\ntwo\n", "one\nTWO\n"));
    assert!(h.query_by_label_contains("a.txt: HEAD ↔").is_some(), "the compare window is shown");
}

#[test]
fn branches_popup_opens_without_the_toolbar() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let (root, home) = repo(dir.path(), &[("a.txt", "a\n")]);
    let mut h = harness(&root, &home);
    // The popup hung off the toolbar's branch widget, so without the toolbar Git › Branches…,
    // VCS Operations (Ctrl+V) and the editor menu's Git › Branches… did nothing.
    h.state_mut().session.ws.settings.show_toolbar = false;
    h.run_steps(2);
    let shown = |h: &Harness<'_, App>| h.query_by_label_contains("Update Project…").is_some();
    assert!(!shown(&h));
    h.state_mut().session.execute("git.branches", &json!({})).unwrap();
    h.run_steps(3);
    assert!(shown(&h), "the command (native menu, shortcut) opens it");
    h.key_press(Key::Escape);
    h.run_steps(3);
    assert!(!shown(&h), "Escape closes it");
    assert!(!h.state().session.vcs.branches_popup);

    // From the in-window menu bar: the click on the item must not close the popup it opens.
    h.get_by_label("Git").click();
    h.run_steps(2);
    h.get_by_label_contains("Branches…").click();
    h.run_steps(3);
    assert!(shown(&h), "Git › Branches… opens it");
}

/// The diff viewer: "change k of n" with F7 stepping while the pointer is over the diff, and the
/// buttons on each change stage it or roll it back.
#[test]
fn diff_window_steps_through_changes_and_acts_on_one() {
    if !git_available() {
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let lines: Vec<String> = (1..=60).map(|i| format!("line {i}")).collect();
    let committed = lines.join("\n") + "\n";
    let (root, home) = repo(dir.path(), &[("a.txt", &committed)]);
    let mut edited = lines.clone();
    for i in [1, 29, 57] {
        edited[i] = format!("CHANGED {i}");
    }
    let edited = edited.join("\n") + "\n";
    std::fs::write(root.join("a.txt"), &edited).unwrap();
    let mut h = harness(&root, &home);
    h.state_mut().session.ws.settings.show_toolbar = false;
    h.state_mut().session.execute("vcs.compare", &json!({ "path": "a.txt", "rev": "HEAD" })).unwrap();
    settle(&mut h, "the diff", |a| a.session.vcs.compare.as_ref().is_some_and(|c| !c.loading));
    h.run_steps(3);
    assert!(h.query_by_label("1 of 3 changes").is_some(), "the toolbar counts the changes");
    // F7 over the diff goes to the next change (not the debugger's Step Into).
    h.get_by_label("Ignore whitespace").hover();
    h.run_steps(2);
    h.key_press(Key::F7);
    h.run_steps(2);
    assert!(h.query_by_label("2 of 3 changes").is_some(), "F7 steps to the next change");
    h.key_press_modifiers(Modifiers::SHIFT, Key::F7);
    h.run_steps(2);
    assert!(h.query_by_label("1 of 3 changes").is_some(), "⇧F7 steps back");
    // Each change has its buttons; stage the first change only.
    assert_eq!(h.query_all_by_label("Stage").count(), 3);
    h.get_all_by_label("Stage").next().unwrap().click();
    h.run_steps(1);
    settle(&mut h, "staging", |a| a.session.vcs.op.is_none());
    let cached = git(&root, &home, &["diff", "--cached"]);
    assert!(cached.contains("+CHANGED 1") && !cached.contains("CHANGED 29"), "{cached}");
    // Roll back the last change: the file keeps the other two.
    h.get_all_by_label("Rollback").last().unwrap().click();
    h.run_steps(1);
    let text = std::fs::read_to_string(root.join("a.txt")).unwrap();
    assert!(text.contains("CHANGED 1\n") && text.contains("CHANGED 29\n") && text.contains("line 58\n"), "{text}");
    settle(&mut h, "reload", |a| a.session.vcs.compare.as_ref().is_some_and(|c| !c.loading && c.new == text));
    h.run_steps(3);
    assert_eq!(h.query_all_by_label("Rollback").count(), 2);
    h.state_mut().session.shutdown();
}
