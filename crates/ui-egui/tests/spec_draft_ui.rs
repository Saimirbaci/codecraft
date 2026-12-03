//! The Spec View's drafting controls: the empty state, "Draft Spec from Code…", the draft chip and
//! "Check draft", linking and confirming inferred requirements, and the "Spec-driven" settings.
//! Nothing here launches a real agent: a fake `claude` is registered through `agent.settings`.
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

use codecraft_ui_egui::App;
use codecraft_workspace::ToolWindowId;

const DRAFT: &str = "# Requirements: Login\n\n\
## REQ-1: Sign in [inferred]\nWHEN valid credentials are given THE SYSTEM SHALL open a session.\n- Evidence: src/auth.rs: fn sign_in\n- Evidence: src/auth.rs: fn nope\n\n\
## REQ-2: Lockout [inferred]\nLock the account after five failures.\n\n\
## REQ-3: Plain\nWHEN asked THE SYSTEM SHALL answer.\n";

fn harness(root: &Path) -> Harness<'static, App> {
    let r = root.to_path_buf();
    let mut h = Harness::builder().with_size(egui::vec2(1280.0, 800.0)).build_eframe(move |_| App::ephemeral(Some(r)));
    h.run_steps(5);
    h.state_mut().session.ws.layout.show(ToolWindowId::Spec);
    h.state_mut().session.ws.layout.set_size(ToolWindowId::Spec, 520.0);
    h
}

fn settle(h: &mut Harness<'static, App>, want_features: bool) {
    for _ in 0..300 {
        h.run_steps(1);
        let s = &h.state().session.spec;
        if !s.busy() && s.scanned() && (!want_features || !s.features.is_empty()) {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    h.run_steps(3);
}

fn project(with_draft: bool) -> (Harness<'static, App>, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::mem::forget(dir);
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname=\"d\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(root.join("src/auth.rs"), "pub fn sign_in() {}\n").unwrap();
    if with_draft {
        std::fs::create_dir_all(root.join("specs/login")).unwrap();
        std::fs::write(root.join("specs/login/requirements.md"), DRAFT).unwrap();
    }
    let mut h = harness(&root);
    settle(&mut h, with_draft);
    (h, root)
}

fn wait_for(h: &mut Harness<'static, App>, what: &str, mut done: impl FnMut(&Harness<'static, App>) -> bool) {
    for _ in 0..300 {
        h.run_steps(1);
        if done(h) {
            return;
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}");
}

#[cfg(unix)]
fn install_fake_agent(h: &mut Harness<'static, App>) {
    use std::os::unix::fs::PermissionsExt;
    let bin = tempfile::tempdir().unwrap();
    let dir = std::fs::canonicalize(bin.path()).unwrap();
    std::mem::forget(bin);
    let fake = dir.join("claude");
    std::fs::write(
        &fake,
        "#!/bin/sh\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"Done.\"}'\n",
    )
    .unwrap();
    std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    let settings = json!({ "binaries": { "claude": fake }, "worktreesDir": dir.join("worktrees") });
    h.state_mut().session.execute("agent.settings", &settings).unwrap();
}

#[cfg(unix)]
fn git_init(root: &Path) -> bool {
    let git = |args: &[&str]| {
        std::process::Command::new("git")
            .arg("-C")
            .arg(root)
            .args(["-c", "user.name=T", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .is_ok_and(|o| o.status.success())
    };
    git(&["init", "-q", "-b", "main"]) && git(&["add", "-A"]) && git(&["commit", "-q", "-m", "init"])
}

#[test]
fn the_empty_state_offers_both_ways_to_start_and_starts_nothing_by_itself() {
    let (mut h, root) = project(false);
    assert!(h.query_by_label("No specs yet.").is_some());
    assert!(h.query_by_label("New Spec…").is_some());
    assert!(h.query_by_label("Draft Spec from Code…").is_some());
    assert!(h.query_by_label("Spec-driven").is_some(), "the settings section, collapsed");
    // Opening the view did not start, create or ask for anything.
    assert!(h.state().session.agents.jobs.is_empty());
    assert!(h.query_by_label("Start Drafting").is_none(), "no form until it is asked for");
    assert!(h.query_by_label_contains("already has code").is_none(), "mode off: no drafting hint");
    assert!(!root.join("specs").exists());

    // New Spec… opens the existing name field.
    h.get_by_label("New Spec…").click();
    h.run_steps(3);
    assert!(h.query_by_label("Create").is_some());
}

#[test]
fn assist_mode_only_changes_the_empty_state_text() {
    let (mut h, _root) = project(false);
    h.state_mut().session.execute("spec.setConfig", &json!({ "mode": "assist" })).unwrap();
    h.run_steps(4);
    assert!(h.query_by_label_contains("already has code").is_some());
    assert!(h.state().session.agents.jobs.is_empty(), "a hint, not an action");
}

#[cfg(unix)]
#[test]
fn a_draft_that_cannot_start_shows_a_failed_chip_with_the_reason() {
    // A fake agent is there, but the project is not a repository: review mode cannot run.
    let (mut h, _root) = project(false);
    install_fake_agent(&mut h);
    h.get_by_label("Draft Spec from Code…").click();
    h.run_steps(3);
    assert!(h.query_by_label("Start Drafting").is_some());
    h.get_by_label("Start Drafting").click();
    wait_for(&mut h, "the failed chip", |h| h.query_by_label("Draft · failed").is_some());
    assert!(h.query_by_label_contains("repository").is_some(), "the reason is shown");
    assert!(h.state().session.agents.jobs.is_empty());
}

#[cfg(unix)]
#[test]
fn start_drafting_runs_spec_bootstrap_and_the_chip_follows_the_job_then_check_draft_renders() {
    let (mut h, root) = project(true);
    if !git_init(&root) {
        eprintln!("skipping: git not available");
        return;
    }
    install_fake_agent(&mut h);

    // Extend an existing feature from its header menu.
    h.get_by_label_contains("login").click_secondary();
    h.run_steps(3);
    h.get_by_label("Extend from code…").click();
    h.run_steps(3);
    assert!(h.query_by_label("Extend login from code").is_some());
    h.get_by_label("Start Drafting").click();
    wait_for(&mut h, "the draft chip", |h| h.query_by_label_contains("Draft · ").is_some());
    assert!(h.query_by_label("Start Drafting").is_none(), "the form closed");
    let list = h.state_mut().session.execute("spec.list", &json!({})).unwrap();
    assert_eq!(list["bootstraps"][0]["feature"], "login");
    assert_eq!(list["bootstraps"][0]["extend"], true);

    // The chip opens the job in the Agent tool window.
    wait_for(&mut h, "the job", |h| !h.state().session.agents.jobs.is_empty());
    let job = h.state().session.agents.jobs[0].id;
    h.state_mut().ui.agent.selected = None;
    h.get_all_by_label_contains("Draft · ").next().unwrap().click();
    h.run_steps(3);
    assert_eq!(h.state().ui.agent.selected, Some(job));

    // Check draft appears once the agent is done, and renders the result.
    wait_for(&mut h, "Check draft", |h| h.query_by_label("Check draft").is_some());
    h.get_by_label("Check draft").click();
    h.run_steps(4);
    assert!(h.query_by_label("Draft check").is_some());
    assert!(h.query_by_label_contains("3 requirement(s), 2 inferred").is_some());
    assert!(h.query_by_label_contains("coverage ").is_some());
    assert!(h.query_by_label("Without evidence (1)").is_some());
    assert!(h.query_by_label("Bad evidence (1)").is_some());
    assert!(h.query_by_label("Not in EARS form (1)").is_some());
    h.get_by_label("Bad evidence (1)").click();
    h.run_steps(3);
    h.get_by_label_contains("fn nope").click();
    h.run_steps(4);
    let (_, doc) = h.state().session.ws.active().unwrap();
    assert_eq!(doc.path.as_deref(), Some(root.join("src/auth.rs").as_path()));
}

#[test]
fn link_and_confirm_entries_exist_only_where_they_apply_and_run_their_commands() {
    let (mut h, root) = project(true);

    // REQ-1 has evidence and is inferred: both entries.
    h.get_by_label("Sign in").click_secondary();
    h.run_steps(3);
    assert!(h.query_by_label("Link Evidence").is_some());
    assert!(h.query_by_label("Confirm").is_some());
    h.key_press(egui::Key::Escape);
    h.run_steps(2);

    // REQ-2 is inferred without evidence: only Confirm.
    h.get_by_label("Lockout").click_secondary();
    h.run_steps(3);
    assert!(h.query_by_label("Link Evidence").is_none());
    assert!(h.query_by_label("Confirm").is_some());
    h.key_press(egui::Key::Escape);
    h.run_steps(2);

    // REQ-3 is plain: neither.
    h.get_by_label("Plain").click_secondary();
    h.run_steps(3);
    assert!(h.query_by_label("Link Evidence").is_none());
    assert!(h.query_by_label("Confirm").is_none());
    h.key_press(egui::Key::Escape);
    h.run_steps(2);

    // Link Evidence puts the marker above the item (the unresolvable `fn nope` is skipped).
    h.get_by_label("Sign in").click_secondary();
    h.run_steps(3);
    h.get_by_label("Link Evidence").click();
    wait_for(&mut h, "the marker", |_| {
        std::fs::read_to_string(root.join("src/auth.rs")).unwrap().contains("// spec: REQ-1")
    });
    wait_for(&mut h, "the result", |h| h.query_by_label_contains("Linked 1 item(s)").is_some());

    // Confirm removes the tag from that requirement only.
    h.get_by_label("Sign in").click_secondary();
    h.run_steps(3);
    h.get_by_label("Confirm").click();
    wait_for(&mut h, "the confirmation", |_| {
        !std::fs::read_to_string(root.join("specs/login/requirements.md")).unwrap().contains("Sign in [inferred]")
    });
    let text = std::fs::read_to_string(root.join("specs/login/requirements.md")).unwrap();
    assert!(text.contains("Lockout [inferred]"), "{text}");
}

#[test]
fn the_feature_menu_links_everything_and_confirm_all_asks_first() {
    let (mut h, root) = project(true);
    h.get_by_label_contains("login").click_secondary();
    h.run_steps(3);
    h.get_by_label("Link All Evidence").click();
    wait_for(&mut h, "the marker", |_| {
        std::fs::read_to_string(root.join("src/auth.rs")).unwrap().contains("// spec: REQ-1")
    });
    wait_for(&mut h, "the result", |h| h.query_by_label_contains("Linked 1 item(s)").is_some());
    settle(&mut h, true);

    h.get_by_label_contains("login").click_secondary();
    h.run_steps(3);
    h.get_by_label("Confirm All Inferred…").click();
    h.run_steps(3);
    // Nothing happened yet: it is a human decision.
    assert!(std::fs::read_to_string(root.join("specs/login/requirements.md")).unwrap().contains("[inferred]"));
    assert!(h.query_by_label_contains("I have read these 2 requirements").is_some());
    h.get_by_label("Cancel").click();
    h.run_steps(3);
    assert!(h.query_by_label_contains("I have read these").is_none());

    h.get_by_label_contains("login").click_secondary();
    h.run_steps(3);
    h.get_by_label("Confirm All Inferred…").click();
    h.run_steps(3);
    h.get_by_label("Confirm 2").click();
    wait_for(&mut h, "the confirmation", |_| {
        !std::fs::read_to_string(root.join("specs/login/requirements.md")).unwrap().contains("[inferred]")
    });
}

#[test]
fn evidence_is_listed_under_the_requirement_and_opens_the_file() {
    let (mut h, root) = project(true);
    h.get_by_label("◇ 2").click();
    h.run_steps(3);
    h.get_all_by_label_contains("evidence src/auth.rs:fn sign_in").next().unwrap().click();
    h.run_steps(4);
    let (_, doc) = h.state().session.ws.active().unwrap();
    assert_eq!(doc.path.as_deref(), Some(root.join("src/auth.rs").as_path()));
}

#[test]
fn the_settings_combos_write_the_config_file() {
    let (mut h, root) = project(false);
    h.get_by_label("Spec-driven").click();
    h.run_steps(3);
    assert!(
        h.query_by_label_contains("Spec-driven workflow is off. The Spec View only tracks specs; set Mode to Assist")
            .is_some()
    );
    assert!(!root.join("specs/config.toml").exists(), "opening the section writes nothing");

    // The main toolbar has a combo box too: ours are the last four.
    let combos = h.get_all_by_role(egui::accesskit::Role::ComboBox).count();
    assert!(combos >= 4);
    h.get_all_by_role(egui::accesskit::Role::ComboBox).nth(combos - 4).unwrap().click();
    h.run_steps(3);
    h.get_by_label("assist").click();
    wait_for(&mut h, "config.toml", |_| root.join("specs/config.toml").is_file());
    let text = std::fs::read_to_string(root.join("specs/config.toml")).unwrap();
    assert!(text.contains("assist"), "{text}");
    h.run_steps(4);
    assert!(
        h.query_by_label_contains("Spec-driven workflow is off").is_none(),
        "the note goes away once the mode is not off"
    );

    h.get_all_by_role(egui::accesskit::Role::ComboBox).last().unwrap().click();
    h.run_steps(3);
    h.get_by_label("5").click();
    wait_for(&mut h, "max rounds", |_| {
        std::fs::read_to_string(root.join("specs/config.toml")).is_ok_and(|t| t.contains("max_rounds = 5"))
    });
}

#[test]
fn a_project_with_default_config_and_specs_looks_as_it_did() {
    // The harness of spec_ui.rs: login with two requirements, one linked.
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap();
    std::mem::forget(dir);
    std::fs::create_dir_all(root.join("specs/login")).unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname=\"d\"\nversion=\"0.1.0\"\n").unwrap();
    std::fs::write(
        root.join("specs/login/requirements.md"),
        "# Requirements: Login\n\n## REQ-1: Sign in\nWHEN valid credentials are given THE SYSTEM SHALL open a session.\n\n## REQ-2: Lockout\nIF five attempts fail THEN THE SYSTEM SHALL lock the account.\n",
    )
    .unwrap();
    std::fs::write(root.join("src/auth.rs"), "// spec: REQ-1\nfn sign_in() {}\n").unwrap();
    let mut h = harness(&root);
    settle(&mut h, true);

    for label in ["REQ-1", "REQ-2", "Sign in", "Lockout", "Linked", "Unlinked", "⛓ 1"] {
        assert!(h.query_by_label(label).is_some(), "{label}");
    }
    // Nothing of the drafting UI shows up on its own.
    for label in [
        "Check draft",
        "Start Drafting",
        "Draft Spec from Code…",
        "Draft check",
        "Inferred",
        "Link Evidence",
        "Confirm",
    ] {
        assert!(h.query_by_label(label).is_none(), "{label}");
    }
    assert!(h.query_by_label_contains("Draft · ").is_none());
    assert!(h.query_by_label("No specs yet.").is_none());
    assert!(h.state().session.agents.jobs.is_empty());
    assert!(!root.join("specs/config.toml").exists());

    // The requirement menu has no drafting entries for a plain requirement.
    h.get_by_label("Lockout").click_secondary();
    h.run_steps(3);
    assert!(h.query_by_label("Edit…").is_some());
    assert!(h.query_by_label("Link Evidence").is_none());
    assert!(h.query_by_label("Confirm").is_none());
}
