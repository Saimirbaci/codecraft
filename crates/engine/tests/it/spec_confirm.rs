//! `spec.link`, `spec.confirm`, `spec.config` and `spec.setConfig`.

#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used)]

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::agent_access::{AgentAccess, Capability};
use codecraft_engine::agent_tools::{self, Caller, command_capability, result_text};

const LONG: Duration = Duration::from_secs(60);

const REQS: &str = "# Requirements: Login\n\n## REQ-1: Sign in [inferred]\nWHEN valid credentials are given THE SYSTEM SHALL open a session.\n\n- Evidence: src/auth.rs: fn sign_in\n\n## REQ-2: Lockout [inferred]\nIF five attempts fail THEN THE SYSTEM SHALL lock the account.\n\n- Evidence: src/auth.rs: fn lock\n- Evidence: src/missing.rs: fn nope\n\n## REQ-3: Logout\nWHEN asked THE SYSTEM SHALL end the session.\n";
const AUTH: &str = "/// Signs in.\n#[inline]\npub fn sign_in() {}\n\nfn lock() {}\n";

fn project(files: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, Session) {
    let dir = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(dir.path()).unwrap().join("proj");
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    std::fs::create_dir_all(&root).unwrap();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.path().join("home"));
    s.execute("file.open", &json!({ "path": root })).unwrap();
    wait(&mut s, |s| !s.jobs_running());
    (dir, root, s)
}

fn wait(s: &mut Session, done: impl Fn(&Session) -> bool) {
    let start = Instant::now();
    while !done(s) {
        assert!(start.elapsed() < LONG, "timed out");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn list(s: &mut Session) -> Value {
    s.execute("spec.list", &json!({})).unwrap();
    wait(s, |s| !s.spec.busy());
    s.execute("spec.list", &json!({})).unwrap()
}

fn status(v: &Value, id: &str) -> String {
    v["features"][0]["requirements"]
        .as_array()
        .and_then(|rs| rs.iter().find(|r| r["id"] == id))
        .and_then(|r| r["status"].as_str())
        .unwrap_or("?")
        .to_string()
}

fn standard() -> (tempfile::TempDir, PathBuf, Session) {
    let (d, root, mut s) = project(&[("specs/login/requirements.md", REQS), ("src/auth.rs", AUTH)]);
    list(&mut s);
    (d, root, s)
}

/// The rescan a write starts has finished (commands that need the scan refuse until then).
fn idle(s: &mut Session) {
    wait(s, |s| s.spec.scanned());
}

fn rd(root: &Path, rel: &str) -> String {
    std::fs::read_to_string(root.join(rel)).unwrap()
}

#[test]
fn link_places_markers_and_the_scan_shows_the_requirement_linked() {
    let (_d, root, mut s) = standard();
    assert_eq!(status(&list(&mut s), "REQ-1"), "inferred");
    let r = s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([{ "id": "REQ-1", "path": "src/auth.rs", "symbol": "fn sign_in" }]), "{r:#}");
    assert_eq!(r["alreadyLinked"], json!([]));
    assert_eq!(r["skipped"], json!([]));
    assert_eq!(
        rd(&root, "src/auth.rs"),
        "// spec: REQ-1\n/// Signs in.\n#[inline]\npub fn sign_in() {}\n\nfn lock() {}\n"
    );
    // The view learns about it without a manual refresh.
    wait(&mut s, |s| s.spec.link_count() == 1 && s.spec.feature("login").is_some());
    let v = s.execute("spec.show", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    assert_eq!(v["links"].as_array().map(Vec::len), Some(1), "{v:#}");
    // Inferred requirements stay "inferred" until a human confirms them.
    assert_eq!(status(&list(&mut s), "REQ-1"), "inferred");
    s.shutdown();
}

#[test]
fn link_without_an_id_does_every_requirement_with_evidence_and_skips_without_aborting() {
    let (_d, root, mut s) = standard();
    let r = s.execute("spec.link", &json!({ "feature": "login" })).unwrap();
    assert_eq!(r["linked"].as_array().map(Vec::len), Some(2), "{r:#}");
    let skipped = r["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 1, "{r:#}");
    assert_eq!(skipped[0]["id"], "REQ-2");
    assert_eq!(skipped[0]["path"], "src/missing.rs");
    assert!(skipped[0]["reason"].as_str().unwrap().contains("does not exist"), "{r:#}");
    let code = rd(&root, "src/auth.rs");
    assert!(code.contains("// spec: REQ-1\n/// Signs in."), "{code}");
    assert!(code.contains("// spec: REQ-2\nfn lock()"), "{code}");
    s.shutdown();
}

#[test]
fn link_twice_changes_nothing_the_second_time() {
    let (_d, root, mut s) = standard();
    s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    let once = rd(&root, "src/auth.rs");
    idle(&mut s);
    let r = s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([]), "{r:#}");
    assert_eq!(r["alreadyLinked"].as_array().map(Vec::len), Some(1), "{r:#}");
    assert_eq!(rd(&root, "src/auth.rs"), once);
    s.shutdown();
}

#[test]
fn link_never_guesses_a_missing_or_ambiguous_symbol() {
    let reqs = "## REQ-1: A [inferred]\nx\n\n- Evidence: src/a.rs: fn twice\n- Evidence: src/a.rs: fn ghost\n- Evidence: src/a.rs\n- Evidence: notes.xyz: fn q\n";
    let code = "fn twice() {}\nmod m {\n    fn twice() {}\n}\n";
    let (_d, root, mut s) =
        project(&[("specs/f/requirements.md", reqs), ("src/a.rs", code), ("notes.xyz", "fn q() {}\n")]);
    list(&mut s);
    let r = s.execute("spec.link", &json!({ "feature": "f", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([]), "{r:#}");
    let skipped = r["skipped"].as_array().unwrap();
    assert_eq!(skipped.len(), 4, "{r:#}");
    assert!(skipped.iter().all(|x| !x["reason"].as_str().unwrap_or("").is_empty()), "{r:#}");
    let twice = skipped.iter().find(|x| x["symbol"] == "fn twice").unwrap();
    assert!(twice["reason"].as_str().unwrap().contains("2 items"), "{r:#}");
    assert_eq!(rd(&root, "src/a.rs"), code, "nothing written");
    assert_eq!(rd(&root, "notes.xyz"), "fn q() {}\n");
    s.shutdown();
}

#[test]
fn link_refuses_paths_that_leave_the_project_or_name_private_directories() {
    let reqs = "## REQ-1: A [inferred]\nx\n\n- Evidence: ../outside.rs: fn out\n- Evidence: /etc/hosts: fn out\n- Evidence: specs/f/x.rs: fn x\n- Evidence: .codecraft/y.rs: fn y\n";
    let (d, root, mut s) = project(&[
        ("specs/f/requirements.md", reqs),
        ("specs/f/x.rs", "fn x() {}\n"),
        (".codecraft/y.rs", "fn y() {}\n"),
    ]);
    std::fs::write(d.path().join("proj/../outside.rs"), "fn out() {}\n").unwrap();
    list(&mut s);
    let r = s.execute("spec.link", &json!({ "feature": "f", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([]), "{r:#}");
    assert_eq!(r["skipped"].as_array().map(Vec::len), Some(4), "{r:#}");
    assert_eq!(std::fs::read_to_string(d.path().join("proj/../outside.rs")).unwrap(), "fn out() {}\n");
    assert_eq!(rd(&root, "specs/f/x.rs"), "fn x() {}\n");
    assert_eq!(rd(&root, ".codecraft/y.rs"), "fn y() {}\n");
    s.shutdown();
}

#[cfg(unix)]
#[test]
fn link_refuses_a_symlink_that_leaves_the_project() {
    let reqs = "## REQ-1: A [inferred]\nx\n\n- Evidence: src/link.rs: fn out\n- Evidence: elsewhere/z.rs: fn z\n";
    let (d, root, mut s) = project(&[("specs/f/requirements.md", reqs)]);
    let outside = d.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("t.rs"), "fn out() {}\n").unwrap();
    std::fs::write(outside.join("z.rs"), "fn z() {}\n").unwrap();
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::os::unix::fs::symlink(outside.join("t.rs"), root.join("src/link.rs")).unwrap();
    std::os::unix::fs::symlink(&outside, root.join("elsewhere")).unwrap();
    list(&mut s);
    let r = s.execute("spec.link", &json!({ "feature": "f", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([]), "{r:#}");
    assert_eq!(r["skipped"].as_array().map(Vec::len), Some(2), "{r:#}");
    assert_eq!(std::fs::read_to_string(outside.join("t.rs")).unwrap(), "fn out() {}\n");
    assert_eq!(std::fs::read_to_string(outside.join("z.rs")).unwrap(), "fn z() {}\n");
    s.shutdown();
}

#[test]
fn link_skips_files_over_the_size_cap() {
    let reqs = "## REQ-1: A [inferred]\nx\n\n- Evidence: src/big.rs: fn f\n";
    let big = format!("fn f() {{}}\n{}", "// pad\n".repeat(200_000));
    let (_d, root, mut s) = project(&[("specs/f/requirements.md", reqs), ("src/big.rs", &big)]);
    list(&mut s);
    let r = s.execute("spec.link", &json!({ "feature": "f", "id": "REQ-1" })).unwrap();
    assert_eq!(r["linked"], json!([]), "{r:#}");
    assert!(r["skipped"][0]["reason"].as_str().unwrap().contains("too large"), "{r:#}");
    assert_eq!(rd(&root, "src/big.rs"), big);
    s.shutdown();
}

#[test]
fn link_goes_through_the_open_editor_as_one_undo_step_and_keeps_unsaved_edits() {
    let (_d, root, mut s) = standard();
    s.execute("file.open", &json!({ "path": root.join("src/auth.rs") })).unwrap();
    s.execute("editor.type", &json!({ "text": "// mine\n" })).unwrap();
    let r = s.execute("spec.link", &json!({ "feature": "login" })).unwrap();
    assert_eq!(r["linked"].as_array().map(Vec::len), Some(2), "{r:#}");
    let in_editor = s.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    // The marker goes above the comment lines that sit directly on the item.
    assert!(in_editor.starts_with("// spec: REQ-1\n// mine\n/// Signs in."), "{in_editor}");
    assert!(in_editor.contains("// spec: REQ-2\nfn lock()"), "{in_editor}");
    assert_eq!(rd(&root, "src/auth.rs"), in_editor, "saved");
    s.execute("edit.undo", &json!({})).unwrap();
    let undone = s.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    assert!(!undone.contains("// spec:"), "both markers went in one step: {undone}");
    assert!(undone.starts_with("// mine\n"), "{undone}");
    s.shutdown();
}

#[test]
fn link_keeps_crlf_line_endings() {
    let crlf = AUTH.replace('\n', "\r\n");
    let (_d, root, mut s) = project(&[("specs/login/requirements.md", REQS), ("src/auth.rs", &crlf)]);
    list(&mut s);
    s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    let text = rd(&root, "src/auth.rs");
    assert_eq!(text, "// spec: REQ-1\r\n/// Signs in.\r\n#[inline]\r\npub fn sign_in() {}\r\n\r\nfn lock() {}\r\n");
    // And through the editor.
    idle(&mut s);
    s.execute("file.open", &json!({ "path": root.join("src/auth.rs") })).unwrap();
    s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-2" })).unwrap();
    let text = rd(&root, "src/auth.rs");
    assert!(text.contains("// spec: REQ-2\r\nfn lock()"), "{text:?}");
    assert_eq!(text.matches('\n').count(), text.matches("\r\n").count(), "{text:?}");
    s.shutdown();
}

#[test]
fn link_bad_requests() {
    let (_d, _root, mut s) = standard();
    for params in [
        json!({ "feature": "login", "id": "REQ-3" }),
        json!({ "feature": "login", "id": "REQ-9" }),
        json!({ "feature": "nope" }),
        json!({ "id": "REQ-1" }),
    ] {
        assert!(s.execute("spec.link", &params).is_err(), "{params}");
    }
    s.shutdown();
}

#[test]
fn confirm_removes_the_tag_and_records_the_sync() {
    let (_d, root, mut s) = standard();
    s.execute("spec.link", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    wait(&mut s, |s| s.spec.link_count() == 1);
    let r = s.execute("spec.confirm", &json!({ "feature": "login", "id": "REQ-1" })).unwrap();
    assert_eq!(r, json!({ "confirmed": ["REQ-1"], "feature": "login" }));
    let text = rd(&root, "specs/login/requirements.md");
    assert_eq!(text, REQS.replacen("## REQ-1: Sign in [inferred]", "## REQ-1: Sign in", 1));
    assert!(root.join(".codecraft/spec-state.json").exists());
    // Linked and recorded: in sync. REQ-2 is still inferred.
    wait(&mut s, |s| {
        s.spec.feature("login").is_some_and(|f| {
            f.requirement("REQ-1").is_some_and(|r| s.spec.status_of(f, r) == codecraft_spec::SpecStatus::InSync)
        })
    });
    assert_eq!(status(&list(&mut s), "REQ-2"), "inferred");
    s.shutdown();
}

#[test]
fn confirm_without_an_id_does_every_inferred_requirement_and_an_unlinked_one_is_unlinked() {
    let (_d, root, mut s) = standard();
    let r = s.execute("spec.confirm", &json!({ "feature": "login" })).unwrap();
    assert_eq!(r["confirmed"], json!(["REQ-1", "REQ-2"]));
    assert!(!rd(&root, "specs/login/requirements.md").contains("[inferred]"));
    let v = list(&mut s);
    // Nothing points at them, and the sync does not make that better.
    assert_eq!(status(&v, "REQ-1"), "unlinked", "{v:#}");
    assert_eq!(status(&v, "REQ-2"), "unlinked", "{v:#}");
    // Nothing left to confirm.
    let again = s.execute("spec.confirm", &json!({ "feature": "login" })).unwrap();
    assert_eq!(again["confirmed"], json!([]));
    s.shutdown();
}

#[test]
fn confirm_refuses_requirements_that_are_not_inferred() {
    let (_d, root, mut s) = standard();
    let err = s.execute("spec.confirm", &json!({ "feature": "login", "id": "REQ-3" })).unwrap_err().to_string();
    assert!(err.contains("not inferred"), "{err}");
    assert!(s.execute("spec.confirm", &json!({ "feature": "login", "id": "REQ-9" })).is_err());
    assert!(s.execute("spec.confirm", &json!({ "feature": "../x" })).is_err());
    assert_eq!(rd(&root, "specs/login/requirements.md"), REQS);
    s.shutdown();
}

#[test]
fn confirm_waits_for_the_scan_like_mark_synced() {
    let (_d, root, mut s) = project(&[("specs/login/requirements.md", REQS)]);
    let err = s.execute("spec.confirm", &json!({ "feature": "login" })).unwrap_err().to_string();
    assert!(err.contains("still being scanned"), "{err}");
    assert_eq!(rd(&root, "specs/login/requirements.md"), REQS, "nothing was edited");
    s.shutdown();
}

#[test]
fn confirm_goes_through_the_open_requirements_file_one_edit_per_requirement() {
    let (_d, root, mut s) = standard();
    s.execute("spec.open", &json!({ "feature": "login", "id": "REQ-2" })).unwrap();
    s.execute("spec.confirm", &json!({ "feature": "login" })).unwrap();
    let in_editor = s.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    assert!(!in_editor.contains("[inferred]"), "{in_editor}");
    assert_eq!(rd(&root, "specs/login/requirements.md"), in_editor);
    s.execute("edit.undo", &json!({})).unwrap();
    let undone = s.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    assert!(undone.contains("REQ-2: Lockout [inferred]") && !undone.contains("REQ-1: Sign in [inferred]"), "{undone}");
    s.shutdown();
}

fn agent(s: &mut Session, id: &str, params: Value) -> codecraft_engine::mcp::ToolResult {
    agent_tools::call_blocking(
        s,
        Caller::new("test agent"),
        "codecraft_execute",
        json!({ "id": id, "params": params }),
        LONG,
    )
}

#[test]
fn agents_may_link_and_read_the_config_but_not_confirm_or_change_the_settings() {
    assert_eq!(command_capability("spec.link"), Some(Capability::Write));
    assert_eq!(command_capability("spec.config"), Some(Capability::Read));
    assert_eq!(command_capability("spec.confirm"), None);
    assert_eq!(command_capability("spec.setConfig"), None);

    let (_d, root, mut s) = standard();
    s.agent_access = AgentAccess::headless(&[Capability::Read, Capability::Write]);
    for (id, params) in [
        ("spec.confirm", json!({ "feature": "login" })),
        ("spec.setConfig", json!({ "autonomy": "autonomous" })),
        ("spec.setConfig", json!({ "mode": "driven" })),
    ] {
        let r = agent(&mut s, id, params);
        assert!(r.is_error, "{id} ran: {}", result_text(&r));
        assert!(result_text(&r).contains(&format!("agents may not run `{id}`")), "{}", result_text(&r));
    }
    assert_eq!(rd(&root, "specs/login/requirements.md"), REQS);
    assert!(!root.join("specs/config.toml").exists());
    let r = agent(&mut s, "spec.link", json!({ "feature": "login", "id": "REQ-1" }));
    assert!(!r.is_error, "{}", result_text(&r));
    assert!(rd(&root, "src/auth.rs").contains("// spec: REQ-1"));
    let r = agent(&mut s, "spec.config", json!({}));
    assert!(!r.is_error, "{}", result_text(&r));
    s.shutdown();
}

#[test]
fn config_defaults_then_round_trips_atomically() {
    let (_d, root, mut s) = standard();
    let c = s.execute("spec.config", &json!({})).unwrap();
    assert_eq!(
        c,
        json!({ "mode": "off", "verification": "tests", "autonomy": "guided", "maxRounds": 3, "exists": false,
                "path": root.join("specs/config.toml") })
    );
    let c = s.execute("spec.setConfig", &json!({ "mode": "assist", "maxRounds": 5 })).unwrap();
    assert_eq!(
        (c["mode"].as_str(), c["maxRounds"].as_u64(), c["exists"].as_bool()),
        (Some("assist"), Some(5), Some(true))
    );
    // A second change merges with the first.
    let c = s.execute("spec.setConfig", &json!({ "autonomy": "manual", "verification": "formal" })).unwrap();
    assert_eq!(
        (c["mode"].as_str(), c["autonomy"].as_str(), c["verification"].as_str()),
        (Some("assist"), Some("manual"), Some("formal"))
    );
    let file = rd(&root, "specs/config.toml");
    assert_eq!(
        codecraft_spec::parse_config(&file),
        serde_json::from_value(json!({
        "mode": "assist", "verification": "formal", "autonomy": "manual", "maxRounds": 5 }))
        .unwrap()
    );
    let leftovers: Vec<_> = std::fs::read_dir(root.join("specs"))
        .unwrap()
        .filter_map(|e| e.ok())
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .filter(|n| n.contains("tmp") || n.starts_with('.'))
        .collect();
    assert!(leftovers.is_empty(), "{leftovers:?}");
    s.shutdown();
}

#[test]
fn set_config_names_the_allowed_values() {
    let (_d, root, mut s) = standard();
    for (params, expected) in [
        (json!({ "mode": "fast" }), "off, assist or driven"),
        (json!({ "verification": "x" }), "tests, strong or formal"),
        (json!({ "autonomy": 3 }), "manual, guided or autonomous"),
        (json!({ "maxRounds": 0 }), "1 to 10"),
        (json!({ "maxRounds": 11 }), "1 to 10"),
        (json!({ "maxRounds": "3" }), "1 to 10"),
        (json!({}), "pass `mode`"),
    ] {
        let err = s.execute("spec.setConfig", &params).unwrap_err().to_string();
        assert!(err.contains("bad parameters") && err.contains(expected), "{params}: {err}");
    }
    assert!(!root.join("specs/config.toml").exists());
    s.shutdown();
}

#[test]
fn a_hostile_config_file_reads_as_defaults_and_is_replaced_by_a_set() {
    let (_d, root, mut s) = standard();
    std::fs::write(
        root.join("specs/config.toml"),
        "mode = \"\u{0}\"\n[[[\nmax_rounds = 99999999999999999999\n\u{fffd}\u{fffd}",
    )
    .unwrap();
    let c = s.execute("spec.config", &json!({})).unwrap();
    assert_eq!(
        (c["mode"].as_str(), c["maxRounds"].as_u64(), c["exists"].as_bool()),
        (Some("off"), Some(3), Some(true))
    );
    std::fs::write(root.join("specs/config.toml"), vec![b'x'; 200_000]).unwrap();
    assert_eq!(s.execute("spec.config", &json!({})).unwrap()["mode"], "off");
    let c = s.execute("spec.setConfig", &json!({ "mode": "driven" })).unwrap();
    assert_eq!(c["mode"], "driven");
    assert!(rd(&root, "specs/config.toml").contains("mode = \"driven\""));
    s.shutdown();
}

#[test]
fn set_config_works_through_the_open_file_and_creates_specs() {
    let (_d, root, mut s) = project(&[("src/a.rs", "fn a() {}\n")]);
    s.execute("spec.setConfig", &json!({ "mode": "assist" })).unwrap();
    assert!(rd(&root, "specs/config.toml").contains("mode = \"assist\""));
    s.execute("file.open", &json!({ "path": root.join("specs/config.toml") })).unwrap();
    s.execute("spec.setConfig", &json!({ "mode": "driven" })).unwrap();
    let in_editor = s.ws.active().map(|(_, d)| d.doc.text()).unwrap();
    assert!(in_editor.contains("mode = \"driven\""), "{in_editor}");
    assert_eq!(rd(&root, "specs/config.toml"), in_editor);
    s.execute("edit.undo", &json!({})).unwrap();
    assert!(s.ws.active().map(|(_, d)| d.doc.text()).unwrap().contains("mode = \"assist\""));
    s.shutdown();
}

#[test]
fn spec_list_carries_the_config() {
    let (_d, root, mut s) = standard();
    let v = list(&mut s);
    assert_eq!(v["config"]["mode"], "off");
    assert_eq!(v["config"]["exists"], json!(false));
    s.execute("spec.setConfig", &json!({ "mode": "driven" })).unwrap();
    assert_eq!(s.execute("spec.list", &json!({})).unwrap()["config"]["mode"], "driven");
    assert_eq!(s.execute("spec.list", &json!({})).unwrap()["config"]["path"], json!(root.join("specs/config.toml")));
    s.shutdown();
}
