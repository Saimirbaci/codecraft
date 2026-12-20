//! Drafting a spec from code: `spec.bootstrap` (a fake agent CLI receives the brief) and
//! `spec.verifyDraft` (the deterministic check of a draft).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::agent_access::Capability;
use codecraft_engine::agent_tools::command_capability;
use codecraft_engine::agents::{JobId, JobStatus};

const LOGIN: &str = "# Requirements: Login\n\n## REQ-1: Sign in\nWHEN valid credentials are given THE SYSTEM SHALL open a session.\n\n## REQ-2: Lockout\nIF five attempts fail THEN THE SYSTEM SHALL lock the account.\n";
const BILLING: &str =
    "# Requirements: Billing\n\n## REQ-7: Invoice\nWHEN an order is paid THE SYSTEM SHALL issue an invoice.\n";
const AUTH_RS: &str = "pub fn sign_in(user: &str) -> bool {\n    !user.is_empty()\n}\n\npub struct Session;\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn rejects_an_empty_user() {}\n}\n";

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .is_ok_and(|o| o.status.success());
    assert!(ok, "git {args:?}");
}

fn write(root: &Path, rel: &str, text: &str) {
    let p = root.join(rel);
    std::fs::create_dir_all(p.parent().unwrap()).unwrap();
    std::fs::write(p, text).unwrap();
}

/// Two features (next free number: REQ-8), the code of `auth` and of billing, a git repository.
fn project(root: &Path) {
    write(root, "specs/login/requirements.md", LOGIN);
    write(root, "specs/billing/requirements.md", BILLING);
    write(root, "crates/auth/src/lib.rs", AUTH_RS);
    write(root, "crates/auth/README.md", "# Auth\n\n## Sessions\n");
    write(root, "crates/billing/src/lib.rs", "pub fn issue_invoice() {}\n");
    write(root, "target/debug/junk.rs", "pub fn in_target() {}\n");
    write(root, "specs/login/notes.rs", "pub fn in_specs() {}\n");
    git(root, &["init", "-q", "-b", "main"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "init"]);
}

fn session(home: &Path, root: &Path, fake: &Path, worktrees: &Path) -> Session {
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(home);
    s.execute("file.open", &json!({ "path": root })).unwrap();
    s.execute("agent.settings", &json!({ "binaries": { "claude": fake }, "worktreesDir": worktrees })).unwrap();
    s
}

fn wait(s: &mut Session, what: &str, mut cond: impl FnMut(&mut Session) -> bool) {
    let deadline = Instant::now() + crate::patience(Duration::from_secs(90));
    while !cond(s) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn list(s: &mut Session) -> Value {
    let mut last = Value::Null;
    wait(s, "the spec scan", |s| {
        last = s.execute("spec.list", &json!({})).unwrap();
        last["pending"] == json!(false)
    });
    last
}

/// The `bootstraps[]` entry of `feature`.
fn entry(s: &mut Session, feature: &str) -> Value {
    let v = s.execute("spec.list", &json!({})).unwrap();
    v["bootstraps"].as_array().unwrap().iter().find(|b| b["feature"] == feature).cloned().unwrap_or(Value::Null)
}

/// Wait until the job of the bootstrap of `feature` has started (or failed) and return its entry.
fn started(s: &mut Session, feature: &str) -> Value {
    let mut e = Value::Null;
    wait(s, "the drafting job", |s| {
        e = entry(s, feature);
        !e["job"].is_null() || !e["error"].is_null()
    });
    e
}

fn err(s: &mut Session, id: &str, p: Value) -> String {
    s.execute(id, &p).unwrap_err().to_string()
}

fn noop_agent(dir: &Path) -> PathBuf {
    script(dir, "claude", "echo '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n")
}

#[test]
fn bootstrapping_starts_a_review_job_with_a_brief_built_from_the_code_under_the_path() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
    project(&root);
    let log = tmp.path().join("args.log");
    // The agent writes the draft (and nothing else).
    let fake = script(
        tmp.path(),
        "claude",
        &format!(
            r#"printf '%s\n' "$@" > '{log}'
mkdir -p specs/auth
cat > specs/auth/requirements.md <<'SPEC'
# Requirements: Auth

## REQ-8: Sign in [inferred]
WHEN a user name is given, THE SYSTEM SHALL accept it.
- Evidence: crates/auth/src/lib.rs: pub fn sign_in(user: &str) -> bool
- Evidence: crates/auth/src/lib.rs: rejects_an_empty_user

## REQ-9: Sessions [inferred]
THE SYSTEM SHALL have a session type.
- Evidence: crates/auth/src/lib.rs: Session
SPEC
echo '{{"type":"result","subtype":"success","is_error":false,"result":"Drafted."}}'
"#,
            log = log.display()
        ),
    );
    let mut s = session(&tmp.path().join("home"), &root, &fake, &tmp.path().join("worktrees"));
    list(&mut s);

    let r = s.execute("spec.bootstrap", &json!({ "path": "crates/auth" })).unwrap();
    // The command answers before anything was read: the job starts from pump().
    assert_eq!(
        (r["pending"].clone(), r["feature"].as_str(), r["scope"].as_str(), r["mode"].as_str(), r["extend"].clone()),
        (json!(true), Some("auth"), Some("crates/auth"), Some("review"), json!(false)),
        "{r:#}"
    );
    assert!(entry(&mut s, "auth")["job"].is_null());
    let e = started(&mut s, "auth");
    assert_eq!(e["error"], Value::Null, "{e:#}");
    let job = e["job"].as_u64().unwrap();
    assert_eq!((e["backend"].as_str(), e["mode"].as_str()), (Some("claude"), Some("review")), "{e:#}");
    assert!(e["session"].is_string(), "{e:#}");
    assert_eq!(e["counts"]["files"], 2, "lib.rs and README.md only: {e:#}");
    assert_eq!(e["counts"]["tests"], 1, "{e:#}");
    assert!(e["counts"]["publicItems"].as_u64().unwrap() >= 2, "{e:#}");
    // The job is an ordinary one, titled for the feature.
    let detail = s.execute("agent.job", &json!({ "job": job })).unwrap();
    assert_eq!(detail["title"], "Draft spec: auth", "{detail:#}");
    // `bootstrapJob` has the shape of `agentJob`.
    let v = s.execute("spec.list", &json!({})).unwrap();
    assert_eq!(v["bootstraps"][0]["bootstrapJob"]["kind"], "bootstrap");

    wait(&mut s, "the review", |s| {
        s.agents.job(JobId(job)).is_some_and(|j| j.status == JobStatus::Reviewing && !j.review.is_empty())
    });
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(args.contains("Draft a spec for the feature `auth`"), "{args}");
    assert!(args.contains("Scope: crates/auth"), "{args}");
    assert!(args.contains("sign_in"), "inventory item: {args}");
    assert!(args.contains("rejects_an_empty_user"), "inventory test: {args}");
    assert!(args.contains("Sessions"), "README heading: {args}");
    assert!(args.contains("REQ-8"), "the next free number across features: {args}");
    assert!(!args.contains("REQ-7:") || args.contains("`REQ-8`"), "{args}");
    assert!(!args.contains("issue_invoice"), "code outside the path is not in the brief: {args}");
    assert!(!args.contains("in_target") && !args.contains("in_specs"), "{args}");
    // Review mode: the project is untouched until the diff is accepted.
    assert!(!root.join("specs/auth").exists());

    s.execute("agent.review.acceptAll", &json!({ "job": job })).unwrap();
    let r = s.execute("spec.verifyDraft", &json!({ "feature": "auth" })).unwrap();
    assert_eq!(r["requirements"], 2, "{r:#}");
    assert_eq!(r["inferred"], 2, "{r:#}");
    assert_eq!(r["withoutEvidence"], json!([]), "{r:#}");
    assert_eq!(r["badEvidence"], json!([]), "{r:#}");
    assert_eq!(r["notEars"], json!([]), "{r:#}");
    assert_eq!(r["coverage"], json!({ "covered": 2, "total": 2 }), "{r:#}");
    s.shutdown();
}

#[test]
fn a_second_bootstrap_is_refused_while_the_first_is_preparing_or_working() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
    project(&root);
    let fake = script(
        tmp.path(),
        "claude",
        "sleep 5\necho '{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}'\n",
    );
    let mut s = session(&tmp.path().join("home"), &root, &fake, &tmp.path().join("worktrees"));
    let p = json!({ "path": "crates/auth", "mode": "auto" });
    s.execute("spec.bootstrap", &p).unwrap();
    // Still being prepared.
    assert!(err(&mut s, "spec.bootstrap", p.clone()).contains("still being prepared"));
    let e = started(&mut s, "auth");
    assert!(e["error"].is_null(), "{e:#}");
    // The job runs now.
    let msg = err(&mut s, "spec.bootstrap", p.clone());
    assert!(msg.contains("already has a drafting job"), "{msg}");
    // Another feature is free.
    s.execute("spec.bootstrap", &json!({ "path": "crates/billing", "feature": "invoicing", "mode": "auto" })).unwrap();
    s.shutdown();
}

#[test]
fn paths_that_leave_the_project_or_are_not_code_directories_are_refused() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
    project(&root);
    let outside = tmp.path().join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("x.rs"), "pub fn secret() {}\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("link")).unwrap();
    let fake = noop_agent(tmp.path());
    let mut s = session(&tmp.path().join("home"), &root, &fake, &tmp.path().join("worktrees"));

    for (p, needle) in [
        (json!({ "path": "../outside", "feature": "x" }), "inside the project"),
        (json!({ "path": "crates/../../outside", "feature": "x" }), "inside the project"),
        (json!({ "path": outside.to_string_lossy(), "feature": "x" }), "outside the project"),
        (json!({ "path": "link", "feature": "x" }), "leads outside the project"),
        (json!({ "path": "nope", "feature": "x" }), "does not exist"),
        (json!({ "path": "crates/auth/src/lib.rs", "feature": "x" }), "not a directory"),
        (json!({ "path": "specs/login", "feature": "x" }), "not `specs/`"),
        (json!({ "path": "crates/auth", "feature": "../x" }), "not a feature name"),
        (json!({ "path": "crates/auth", "feature": "x", "mode": "yolo" }), "unknown mode"),
    ] {
        let msg = err(&mut s, "spec.bootstrap", p.clone());
        assert!(msg.contains(needle), "{p}: {msg}");
    }
    assert!(s.agents.jobs.is_empty());
    s.shutdown();
}

#[test]
fn a_feature_that_exists_needs_extend_and_extend_needs_a_feature() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("proj");
    project(&root);
    let log = tmp.path().join("args.log");
    let fake = script(
        tmp.path(),
        "claude",
        &format!(
            "printf '%s\\n' \"$@\" > '{}'\necho '{{\"type\":\"result\",\"subtype\":\"success\",\"is_error\":false,\"result\":\"ok\"}}'\n",
            log.display()
        ),
    );
    let mut s = session(&tmp.path().join("home"), &root, &fake, &tmp.path().join("worktrees"));
    let m = err(&mut s, "spec.bootstrap", json!({ "path": "crates/auth", "feature": "login" }));
    assert!(m.contains("already exists") && m.contains("extend"), "{m}");
    let m = err(&mut s, "spec.bootstrap", json!({ "path": "crates/auth", "feature": "ghost", "extend": true }));
    assert!(m.contains("no feature `ghost` to extend"), "{m}");

    let r = s
        .execute(
            "spec.bootstrap",
            &json!({ "path": "crates/auth", "feature": "login", "extend": true, "mode": "auto" }),
        )
        .unwrap();
    assert_eq!((r["extend"].clone(), r["mode"].as_str()), (json!(true), Some("auto")), "{r:#}");
    let e = started(&mut s, "login");
    assert!(e["error"].is_null(), "{e:#}");
    wait(&mut s, "the agent", |s| !s.agents.any_active());
    let args = std::fs::read_to_string(&log).unwrap();
    assert!(args.contains("Extend the spec of the feature `login`"), "{args}");
    assert!(args.contains("Public items not covered yet"), "{args}");
    assert!(args.contains("REQ-8"), "{args}");
    s.shutdown();
}

#[test]
fn the_default_feature_name_comes_from_the_directory_or_the_project() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let root = std::fs::canonicalize(tmp.path()).unwrap().join("My Project");
    project(&root);
    let fake = noop_agent(tmp.path());
    let mut s = session(&tmp.path().join("home"), &root, &fake, &tmp.path().join("worktrees"));
    let r = s.execute("spec.bootstrap", &json!({ "mode": "auto" })).unwrap();
    assert_eq!((r["feature"].as_str(), r["scope"].as_str()), (Some("my-project"), Some("")), "{r:#}");
    let e = started(&mut s, "my-project");
    assert!(e["error"].is_null(), "{e:#}");
    // Nothing was created by CodeCraft itself.
    assert!(
        !root.join("specs/my-project").exists()
            || std::fs::read_dir(root.join("specs/my-project")).unwrap().count() == 0
    );
    s.shutdown();
}

#[test]
fn bootstrap_is_not_callable_by_agents_and_verify_is_a_read() {
    assert_eq!(command_capability("spec.bootstrap"), None);
    assert_eq!(command_capability("spec.verifyDraft"), Some(Capability::Read));
}

// ---------------------------------------------------------------- spec.verifyDraft

fn verify_session(tmp: &Path, draft: &str) -> (Session, PathBuf) {
    let root = std::fs::canonicalize(tmp).unwrap().join("proj");
    write(&root, "specs/login/requirements.md", LOGIN);
    write(&root, "src/lib.rs", AUTH_RS);
    write(&root, "src/other.py", "def helper():\n    pass\n\ndef helper2():\n    pass\n");
    write(&root, "src/dup.rs", "pub fn twice() {}\nimpl A {\n    pub fn twice() {}\n}\n");
    write(&root, "specs/draft/requirements.md", draft);
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&tmp.join("home"));
    s.execute("file.open", &json!({ "path": root })).unwrap();
    (s, root)
}

#[test]
fn a_good_draft_verifies_clean_and_counts_coverage() {
    let tmp = tempfile::tempdir().unwrap();
    let draft = "# Requirements: Draft\n\n## REQ-3: Sign in [inferred]\nWHEN a user is given, THE SYSTEM SHALL accept it.\n- Evidence: src/lib.rs: pub fn sign_in(user: &str) -> bool\n- Evidence: src/lib.rs: rejects_an_empty_user\n";
    let (mut s, _root) = verify_session(tmp.path(), draft);
    let r = s.execute("spec.verifyDraft", &json!({ "feature": "draft" })).unwrap();
    assert_eq!(r["feature"], "draft");
    assert_eq!((r["requirements"].clone(), r["inferred"].clone()), (json!(1), json!(1)), "{r:#}");
    assert_eq!(r["badEvidence"], json!([]), "{r:#}");
    assert_eq!(r["withoutEvidence"], json!([]));
    assert_eq!(r["notEars"], json!([]));
    // `sign_in` is covered, the public `Session` struct is not.
    assert_eq!(r["coverage"], json!({ "covered": 1, "total": 2 }), "{r:#}");
    s.shutdown();
}

#[test]
fn a_bad_draft_lists_every_problem_and_never_fails() {
    let tmp = tempfile::tempdir().unwrap();
    let draft = [
        "# Requirements: Draft\n",
        "## REQ-3: No evidence [inferred]\nTHE SYSTEM SHALL do a thing.\n",
        "## REQ-4: Missing path [inferred]\nTHE SYSTEM SHALL do a thing.\n- Evidence: src/gone.rs: pub fn x()\n",
        "## REQ-5: Unknown symbol [inferred]\nTHE SYSTEM SHALL do a thing.\n- Evidence: src/lib.rs: pub fn nonexistent()\n",
        "## REQ-6: Escape [inferred]\nTHE SYSTEM SHALL do a thing.\n- Evidence: ../../etc/passwd: root\n- Evidence: /etc/passwd\n",
        "## REQ-7: Ambiguous [inferred]\nTHE SYSTEM SHALL do a thing.\n- Evidence: src/dup.rs: twice\n",
        "## REQ-8: Prose [inferred]\nIt is nice when saving works.\n- Evidence: src/lib.rs\n",
        "## REQ-9: Hostile [inferred]\nTHE SYSTEM SHALL \u{0}\u{202e}x.\n- Evidence: src/\u{0}lib.rs: \u{202e}fn\n- Evidence: src/other.py: helper\n",
        "## REQ-10: A file that is a directory [inferred]\nTHE SYSTEM SHALL x.\n- Evidence: src: main\n",
    ]
    .join("\n");
    let (mut s, root) = verify_session(tmp.path(), &draft);
    // A symlink out of the project.
    let outside = tmp.path().join("secret.rs");
    std::fs::write(&outside, "pub fn leak() {}\n").unwrap();
    std::os::unix::fs::symlink(&outside, root.join("src/leak.rs")).unwrap();
    let mut with_link = std::fs::read_to_string(root.join("specs/draft/requirements.md")).unwrap();
    with_link.push_str("\n## REQ-11: Link [inferred]\nTHE SYSTEM SHALL x.\n- Evidence: src/leak.rs: leak\n");
    std::fs::write(root.join("specs/draft/requirements.md"), with_link).unwrap();

    let r = s.execute("spec.verifyDraft", &json!({ "feature": "draft" })).unwrap();
    assert_eq!(r["withoutEvidence"], json!(["REQ-3"]), "{r:#}");
    assert_eq!(r["notEars"], json!(["REQ-8"]), "{r:#}");
    let bad = r["badEvidence"].as_array().unwrap();
    let reason = |id: &str, path: &str| -> String {
        bad.iter()
            .find(|b| b["id"] == id && b["path"] == path)
            .unwrap_or_else(|| panic!("no bad evidence for {id} {path}: {r:#}"))["reason"]
            .as_str()
            .unwrap()
            .to_string()
    };
    assert!(reason("REQ-4", "src/gone.rs").contains("does not exist"));
    assert!(reason("REQ-5", "src/lib.rs").contains("no item"));
    assert!(reason("REQ-6", "../../etc/passwd").contains("outside"));
    assert!(reason("REQ-6", "/etc/passwd").contains("outside"));
    assert!(reason("REQ-7", "src/dup.rs").contains("2 items"));
    assert!(reason("REQ-10", "src").contains("not a file"));
    assert!(reason("REQ-11", "src/leak.rs").contains("outside"));
    // A hostile path is reported, not trusted; an item that exists passes (helper is unambiguous).
    assert!(bad.iter().any(|b| b["id"] == "REQ-9" && b["path"].as_str().unwrap().contains('\u{0}')), "{r:#}");
    assert!(!bad.iter().any(|b| b["id"] == "REQ-9" && b["path"] == "src/other.py"), "{r:#}");
    // Path-only evidence of an existing file passes.
    assert!(!bad.iter().any(|b| b["id"] == "REQ-8"), "{r:#}");
    s.shutdown();
}

#[test]
fn verifying_an_unknown_or_malformed_feature_is_a_param_error_not_a_panic() {
    let tmp = tempfile::tempdir().unwrap();
    let (mut s, _root) = verify_session(tmp.path(), "not a spec \u{0}\n");
    assert!(err(&mut s, "spec.verifyDraft", json!({ "feature": "ghost" })).contains("no feature"));
    assert!(err(&mut s, "spec.verifyDraft", json!({ "feature": "../x" })).contains("not a feature name"));
    assert!(err(&mut s, "spec.verifyDraft", json!({})).contains("missing"));
    // A draft with no requirements at all verifies as empty.
    let r = s.execute("spec.verifyDraft", &json!({ "feature": "draft" })).unwrap();
    assert_eq!(r["requirements"], 0, "{r:#}");
    s.shutdown();
}
