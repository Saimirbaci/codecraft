//! Checkpoints of agent turns end to end with a fake Claude Code CLI: what each turn changed,
//! rewinding the files to before a turn, undoing the rewind, telling the agent, and deleting the
//! refs with the session.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use serde_json::json;

use codecraft_agent::ChangeKind;
use codecraft_engine::Session;
use codecraft_engine::agents::{JobId, JobStatus};

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

fn wait(s: &mut Session, what: &str, mut cond: impl FnMut(&Session) -> bool) {
    let deadline = Instant::now() + crate::patience(Duration::from_secs(90));
    while !cond(s) {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn git(dir: &Path, args: &[&str]) -> String {
    let o = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=T", "-c", "user.email=t@t", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(o.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8_lossy(&o.stdout).trim().to_string()
}

fn have_git() -> bool {
    Command::new("git").arg("--version").output().is_ok_and(|o| o.status.success())
}

const STREAM: &str = r#"{"type":"system","subtype":"init","session_id":"sess-c","cwd":"."}
{"type":"result","subtype":"success","is_error":false,"duration_ms":5,"total_cost_usd":0.01,"result":"Done.","session_id":"sess-c"}"#;

/// After every turn's snapshot is recorded.
fn turn_done(s: &Session, id: u64, turns: usize) -> bool {
    s.agents.job(JobId(id)).is_some_and(|j| {
        j.status == JobStatus::Finished
            && j.checkpoints.len() == turns
            && j.checkpoints.iter().all(|c| c.after.is_some() || c.error.is_some())
    })
}

#[test]
fn turns_are_checkpointed_listed_and_rewound() {
    if !have_git() {
        eprintln!("skipping: git not found");
        return;
    }
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(proj.join("src")).unwrap();
    std::fs::write(proj.join("src/a.rs"), "fn a() {}\n").unwrap();
    std::fs::write(proj.join(".gitignore"), ".codecraft/\n").unwrap();
    git(&proj, &["init", "-q", "-b", "main"]);
    git(&proj, &["add", "-A"]);
    git(&proj, &["commit", "-q", "-m", "init"]);
    let args_log = tmp.path().join("args.log");
    // Every turn appends a line to a.rs; the first also adds gen/new.rs.
    let fake = script(
        tmp.path(),
        "claude",
        &format!(
            "printf '%s\\n' \"$@\" >> '{log}'\necho ---- >> '{log}'\necho '// turn' >> src/a.rs\n\
             if [ ! -e gen ]; then mkdir gen && echo new > gen/new.rs; fi\ncat <<'EOF'\n{STREAM}\nEOF\n",
            log = args_log.display()
        ),
    );
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.execute("file.open", &json!({ "path": proj })).unwrap();
    s.execute("agent.settings", &json!({ "binaries": { "claude": fake } })).unwrap();

    let r = s.execute("agent.start", &json!({ "backend": "claude", "mode": "auto", "prompt": "first" })).unwrap();
    let id = r["job"].as_u64().unwrap();
    // The turn waits for its snapshot.
    assert!(matches!(s.agents.job(JobId(id)).unwrap().status, JobStatus::Preparing | JobStatus::Running));
    wait(&mut s, "turn 1", |s| turn_done(s, id, 1));
    s.execute("agent.followUp", &json!({ "job": id, "prompt": "second" })).unwrap();
    wait(&mut s, "turn 2", |s| turn_done(s, id, 2));

    let list = s.execute("agent.checkpoints", &json!({ "job": id })).unwrap();
    assert_eq!(list["enabled"], true);
    let turns = list["turns"].as_array().unwrap();
    assert_eq!(turns.len(), 2);
    assert_eq!(turns[0]["prompt"], "first");
    let job = s.agents.job(JobId(id)).unwrap();
    let mut t1: Vec<_> = job.checkpoints[0].files.iter().map(|f| (f.rel.clone(), f.change)).collect();
    t1.sort_by(|a, b| a.0.cmp(&b.0));
    assert_eq!(
        t1,
        vec![(PathBuf::from("gen/new.rs"), ChangeKind::Added), (PathBuf::from("src/a.rs"), ChangeKind::Modified)]
    );
    let t2: Vec<_> = job.checkpoints[1].files.iter().map(|f| f.rel.clone()).collect();
    assert_eq!(t2, vec![PathBuf::from("src/a.rs")]);
    let key = job.session_key.clone().unwrap();
    let refs = git(&proj, &["for-each-ref", "--format=%(refname)", "refs/codecraft/checkpoints"]);
    assert_eq!(refs.lines().count(), 4, "{refs}");
    assert!(refs.lines().all(|r| r.contains(&key)));
    assert_eq!(git(&proj, &["branch", "--list"]), "* main", "no branches added");

    // One file of a turn, loaded in the background.
    let p = json!({ "job": id, "turn": 1, "path": "src/a.rs" });
    assert_eq!(s.execute("agent.checkpoint.diff", &p).unwrap()["loading"], true);
    let deadline = Instant::now() + crate::patience(Duration::from_secs(30));
    let diff = loop {
        s.pump();
        let d = s.execute("agent.checkpoint.diff", &p).unwrap();
        if d.get("loading").is_none() {
            break d;
        }
        assert!(Instant::now() < deadline, "the diff never loaded");
        std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(diff["old"], "fn a() {}\n");
    assert_eq!(diff["new"], "fn a() {}\n// turn\n");
    assert!(s.execute("agent.checkpoint.diff", &json!({ "job": id, "turn": 9, "path": "x" })).is_err());

    // Rewind to before turn 2: turn 1's changes stay.
    s.execute("agent.checkpoint.rewind", &json!({ "job": id, "turn": 2 })).unwrap();
    assert!(s.execute("agent.followUp", &json!({ "job": id, "prompt": "x" })).is_err(), "busy while rewinding");
    wait(&mut s, "the rewind", |s| !s.agents.job(JobId(id)).unwrap().checkpoint_busy());
    assert_eq!(std::fs::read_to_string(proj.join("src/a.rs")).unwrap(), "fn a() {}\n// turn\n");
    assert!(proj.join("gen/new.rs").exists());
    // Then before turn 1: back to the commit, the new folder gone, git sees nothing changed.
    s.execute("agent.checkpoint.rewind", &json!({ "job": id, "turn": 1 })).unwrap();
    wait(&mut s, "the rewind", |s| !s.agents.job(JobId(id)).unwrap().checkpoint_busy());
    assert_eq!(std::fs::read_to_string(proj.join("src/a.rs")).unwrap(), "fn a() {}\n");
    assert!(!proj.join("gen").exists());
    assert_eq!(git(&proj, &["status", "--porcelain"]), "");
    let job = s.agents.job(JobId(id)).unwrap();
    assert!(job.checkpoints.iter().all(|c| c.rewound));
    assert!(job.can_undo_rewind());

    // Undo puts back the state just before the last rewind (after turn 1).
    s.execute("agent.checkpoint.undoRewind", &json!({ "job": id })).unwrap();
    wait(&mut s, "the undo", |s| !s.agents.job(JobId(id)).unwrap().checkpoint_busy());
    assert_eq!(std::fs::read_to_string(proj.join("src/a.rs")).unwrap(), "fn a() {}\n// turn\n");
    assert!(proj.join("gen/new.rs").exists());
    assert!(s.execute("agent.checkpoint.undoRewind", &json!({ "job": id })).is_err(), "nothing left to undo");

    // Rewind again, then the next prompt tells the agent.
    s.execute("agent.checkpoint.rewind", &json!({ "job": id, "turn": 1 })).unwrap();
    wait(&mut s, "the rewind", |s| !s.agents.job(JobId(id)).unwrap().checkpoint_busy());
    s.execute("agent.followUp", &json!({ "job": id, "prompt": "third" })).unwrap();
    wait(&mut s, "turn 3", |s| turn_done(s, id, 3));
    let args = std::fs::read_to_string(&args_log).unwrap();
    let third = args.split("----").nth(2).unwrap();
    assert!(third.contains("rewound the project's files"), "{third}");
    assert!(third.contains("message #1 (\"first\")"), "{third}");
    let fourth_note = s.agents.job(JobId(id)).unwrap().checkpoints.len();
    assert_eq!(fourth_note, 3);

    // Bad params.
    assert!(s.execute("agent.checkpoint.rewind", &json!({ "job": id, "turn": 42 })).is_err());
    assert!(s.execute("agent.checkpoint.rewind", &json!({ "job": 999, "turn": 1 })).is_err());

    // Deleting the saved session deletes its refs.
    s.execute("agent.sessions.delete", &json!({ "session": key })).unwrap();
    let deadline = Instant::now() + crate::patience(Duration::from_secs(30));
    while !git(&proj, &["for-each-ref", "refs/codecraft"]).is_empty() {
        assert!(Instant::now() < deadline, "refs not deleted");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn checkpoints_can_be_turned_off_and_skip_non_git_projects() {
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("proj");
    std::fs::create_dir_all(&proj).unwrap();
    let fake = script(tmp.path(), "claude", &format!("echo x > f.txt\ncat <<'EOF'\n{STREAM}\nEOF\n"));
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.execute("file.open", &json!({ "path": proj })).unwrap();
    s.execute("agent.settings", &json!({ "binaries": { "claude": fake } })).unwrap();
    let r = s.execute("agent.start", &json!({ "backend": "claude", "mode": "auto", "prompt": "go" })).unwrap();
    let id = r["job"].as_u64().unwrap();
    assert_eq!(s.agents.job(JobId(id)).unwrap().status, JobStatus::Running, "no snapshot to wait for");
    wait(&mut s, "the job", |s| s.agents.job(JobId(id)).unwrap().status == JobStatus::Finished);
    let list = s.execute("agent.checkpoints", &json!({ "job": id })).unwrap();
    assert_eq!(list["enabled"], false);
    assert_eq!(list["turns"].as_array().unwrap().len(), 0);

    if !have_git() {
        return;
    }
    git(&proj, &["init", "-q"]);
    s.execute("agent.settings", &json!({ "checkpoints": false })).unwrap();
    let r = s.execute("agent.start", &json!({ "backend": "claude", "mode": "auto", "prompt": "go" })).unwrap();
    let id = r["job"].as_u64().unwrap();
    assert_eq!(s.agents.job(JobId(id)).unwrap().status, JobStatus::Running);
    wait(&mut s, "the job", |s| s.agents.job(JobId(id)).unwrap().status == JobStatus::Finished);
    assert!(s.agents.job(JobId(id)).unwrap().checkpoints.is_empty());
    assert_eq!(git(&proj, &["for-each-ref", "refs/codecraft"]), "");
}

#[test]
fn accept_edits_skips_edit_cards_while_commands_still_ask() {
    let have_python = Command::new("python3").arg("--version").output().is_ok_and(|o| o.status.success());
    if !have_python || !have_git() {
        eprintln!("skipping: python3 or git not found");
        return;
    }
    let fake = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agent/tests/fixtures/fake_acp.py");
    let tmp = tempfile::tempdir().unwrap();
    let proj = tmp.path().join("p");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("hello.txt"), "hello\n").unwrap();
    git(&proj, &["init", "-q", "-b", "main"]);
    git(&proj, &["add", "-A"]);
    git(&proj, &["commit", "-q", "-m", "init"]);
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.execute("file.open", &json!({ "path": proj })).unwrap();
    s.execute("agent.settings", &json!({ "acp": { "antigravity": ["python3", fake] } })).unwrap();
    let r = s
        .execute(
            "agent.start",
            &json!({ "backend": "antigravity", "mode": "ask", "prompt": "shout", "acceptEdits": true }),
        )
        .unwrap();
    let id = r["job"].as_u64().unwrap();
    wait(&mut s, "the turn", |s| turn_done(s, id, 1));
    assert!(s.approvals.is_empty(), "the edit needed no card");
    assert_eq!(std::fs::read_to_string(proj.join("hello.txt")).unwrap(), "HELLO\n");
    let job = s.agents.job(JobId(id)).unwrap();
    assert!(job.accept_edits);
    assert_eq!(job.checkpoints[0].files.len(), 1, "Ask turns are checkpointed too");

    // A command still asks, on the live ACP session (whose turn is checkpointed as well).
    s.execute("agent.followUp", &json!({ "job": id, "prompt": "run the tests" })).unwrap();
    wait(&mut s, "a command approval", |s| !s.approvals.is_empty());
    let req = s.approvals.pending().next().cloned().unwrap();
    s.execute("agent.approve", &json!({ "id": req.id.0, "decision": "deny" })).unwrap();
    wait(&mut s, "turn 2", |s| turn_done(s, id, 2));

    // Turned off: the next edit asks again. Only Ask jobs can turn it on.
    s.execute("agent.setAcceptEdits", &json!({ "job": id, "on": false })).unwrap();
    s.execute("agent.checkpoint.rewind", &json!({ "job": id, "turn": 1 })).unwrap();
    wait(&mut s, "the rewind", |s| !s.agents.job(JobId(id)).unwrap().checkpoint_busy());
    assert_eq!(std::fs::read_to_string(proj.join("hello.txt")).unwrap(), "hello\n");
    s.execute("agent.followUp", &json!({ "job": id, "prompt": "shout" })).unwrap();
    wait(&mut s, "an edit approval", |s| !s.approvals.is_empty());
    s.execute("agent.discard", &json!({ "job": id })).unwrap();
    assert!(s.execute("agent.setAcceptEdits", &json!({ "job": 999, "on": true })).is_err());
    s.shutdown();
}

#[test]
fn publishing_commands_are_recognized() {
    use codecraft_engine::agents::publishes;
    for yes in [
        "git push",
        "git push origin main --force",
        "cd x && git push",
        "git -C repo push",
        "git -c core.x=y push -u origin HEAD",
        "sh -c 'git push'",
        "/usr/bin/git push",
        "gh pr create --fill",
        "gh pr merge 12",
        "glab mr create",
    ] {
        assert!(publishes(yes), "{yes}");
    }
    for no in ["git status", "git commit -m push", "echo git push-notes", "gh pr view", "cargo test", "", "git"] {
        assert!(!publishes(no), "{no}");
    }
}
