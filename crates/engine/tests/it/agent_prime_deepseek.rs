//! Prime Agent (`prime-agent`) and DeepSeek Harness (`dsh`) jobs: detection with native ACP for
//! Ask mode, the headless command lines (Auto/Review), their JSON streams in the job's feed,
//! follow-ups that resume the agent's session, and how CodeCraft's tools reach each (a `--patch`
//! overlay for dsh, the user's own `prime-agent mcp add` plus the job's environment for Prime).
//! Fake CLIs only (shell scripts); never the real ones or the user's ~/.prime, ~/.dsh.
#![cfg(unix)]

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::agent_tools;
use codecraft_engine::agents::{Activity, JobId, JobStatus};

const LONG: Duration = Duration::from_secs(120);

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&Session) -> bool) {
    let start = Instant::now();
    while !cond(s) {
        assert!(start.elapsed() < LONG, "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn script(dir: &Path, name: &str, body: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let p = dir.join(name);
    std::fs::write(&p, format!("#!/bin/sh\n{body}")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

/// A session on a fresh project with the IDE server running (lock files in the temp dir).
fn ide_session(root: &Path) -> (Session, PathBuf) {
    let dir = root.join("proj");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("a.py"), "x = 1\n").unwrap();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&root.join("home"));
    s.db.set_secret_store(Arc::new(codecraft_engine::db::MemoryStore::default()));
    s.ide.set_lock_dir(Some(root.join("locks")));
    s.execute("file.open", &json!({ "path": dir })).unwrap();
    pump_until(&mut s, "the project scan", |s| !s.jobs_running());
    pump_until(&mut s, "the IDE server", |s| s.ide.port().is_some());
    (s, dir)
}

fn tmpdir() -> (tempfile::TempDir, PathBuf) {
    let t = tempfile::tempdir().unwrap();
    let p = t.path().canonicalize().unwrap();
    (t, p)
}

fn done(s: &Session, job: u64) -> bool {
    !s.agents.job(JobId(job)).unwrap().is_running()
}

/// Each run's arguments, one per line, runs separated by `--run--`.
fn runs(path: &Path) -> Vec<Vec<String>> {
    let text = std::fs::read_to_string(path).unwrap();
    text.split("--run--\n").filter(|r| !r.is_empty()).map(|r| r.lines().map(str::to_string).collect()).collect()
}

fn texts(s: &Session, job: u64) -> Vec<String> {
    let job = s.agents.job(JobId(job)).unwrap();
    job.activity
        .iter()
        .filter_map(|a| if let Activity::Text { text } = a { Some(text.clone()) } else { None })
        .collect()
}

#[test]
fn both_are_detected_with_native_acp_for_ask_mode() {
    let (_t, root) = tmpdir();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&root.join("home"));
    let prime = script(&root, "prime-agent", "exit 0\n");
    let dsh = script(&root, "dsh", "exit 0\n");
    s.execute("agent.settings", &json!({ "binaries": { "prime": prime, "deepseek": dsh } })).unwrap();
    let backends = s.execute("agent.backends", &json!({ "refresh": true })).unwrap();
    for (id, label) in [("prime", "Prime Agent"), ("deepseek", "DeepSeek Harness")] {
        let b = backends.as_array().unwrap().iter().find(|b| b["id"] == id).unwrap_or_else(|| panic!("{id}"));
        assert_eq!(b["label"], label);
        assert_eq!(b["installed"], true, "{b}");
        let modes = b["modes"].as_array().unwrap();
        for m in ["auto", "ask", "review"] {
            assert!(modes.contains(&json!(m)), "{id} supports {m}: {b}");
        }
    }
    assert!(s.execute("agent.start", &json!({ "backend": "pi", "mode": "auto", "prompt": "x" })).is_err());
}

#[test]
fn prime_jobs_run_headless_and_resume_their_session() {
    let (_t, root) = tmpdir();
    let (mut s, dir) = ide_session(&root);
    let args = root.join("prime.args");
    let env = root.join("prime.env");
    let fake = script(
        &root,
        "prime-agent",
        &format!(
            "printf '%s\\n' \"$@\" >> '{args}'; echo '--run--' >> '{args}'\n\
             echo \"CODECRAFT_JOB_KEY=$CODECRAFT_JOB_KEY\" > '{env}'\n\
             echo '{{\"type\":\"session\",\"version\":3,\"id\":\"01a2-prime\",\"cwd\":\"/x\"}}'\n\
             echo '{{\"type\":\"agent_start\"}}'\n\
             echo '{{\"type\":\"message_update\",\"assistantMessageEvent\":{{\"type\":\"text_delta\",\"delta\":\"Hello \"}}}}'\n\
             echo '{{\"type\":\"message_update\",\"assistantMessageEvent\":{{\"type\":\"text_delta\",\"delta\":\"there\"}}}}'\n\
             echo '{{\"type\":\"tool_execution_start\",\"toolCallId\":\"c1\",\"toolName\":\"edit\",\"args\":{{\"path\":\"a.py\",\"old_str\":\"1\",\"new_str\":\"2\"}}}}'\n\
             echo '{{\"type\":\"tool_execution_end\",\"toolCallId\":\"c1\",\"toolName\":\"edit\",\"result\":{{\"content\":[{{\"type\":\"text\",\"text\":\"ok\"}}]}},\"isError\":false}}'\n\
             echo '{{\"type\":\"message_end\",\"message\":{{\"role\":\"assistant\",\"content\":[{{\"type\":\"text\",\"text\":\"Hello there\"}}],\"usage\":{{\"cost\":{{\"total\":0.5}}}},\"stopReason\":\"stop\"}}}}'\n\
             echo '{{\"type\":\"agent_end\",\"messages\":[{{\"role\":\"assistant\",\"stopReason\":\"stop\"}}]}}'\n",
            args = args.display(),
            env = env.display(),
        ),
    );
    s.execute("agent.settings", &json!({ "binaries": { "prime": fake } })).unwrap();
    let r = s.execute("agent.start", &json!({ "backend": "prime", "mode": "auto", "prompt": "look around" })).unwrap();
    let job = r["job"].as_u64().unwrap();
    pump_until(&mut s, "the fake Prime job", |s| done(s, job));
    let j = s.agents.job(JobId(job)).unwrap();
    assert_eq!(j.status, JobStatus::Finished, "{:?}", j.activity);
    assert_eq!(j.session_id.as_deref(), Some("01a2-prime"));
    assert_eq!(j.cost_usd, Some(0.5));
    assert!(j.changed_files.contains(&dir.join("a.py")), "{:?}", j.changed_files);
    assert_eq!(texts(&s, job), ["Hello there"], "streamed once, not repeated by the finished message");
    let hint = j.activity.iter().any(
        |a| matches!(a, Activity::Info { text } if text.contains("prime-agent mcp add") && text.contains("--ide")),
    );
    assert!(hint, "the job says how to give Prime Agent the tools");
    // The job's environment reaches a bridge the user registered.
    let logged = std::fs::read_to_string(&env).unwrap();
    assert_eq!(logged.trim(), format!("CODECRAFT_JOB_KEY={}", agent_tools::job_key(&s, JobId(job))));

    s.execute("agent.followUp", &json!({ "job": job, "prompt": "and now?" })).unwrap();
    pump_until(&mut s, "the follow-up", |s| done(s, job));
    let runs = runs(&args);
    assert_eq!(runs.len(), 2, "{runs:?}");
    let cwd = dir.to_string_lossy().into_owned();
    assert_eq!(runs[0][..5], ["-p", "--mode", "json", "--cwd", cwd.as_str()]);
    assert_eq!(runs[0][5], "--");
    assert!(runs[0][6].ends_with("look around"), "{:?}", runs[0]);
    assert!(!runs[0].iter().any(|a| a.contains("mcp")), "no MCP flag: {:?}", runs[0]);
    assert_eq!(runs[1][5..7], ["--resume", "01a2-prime"], "{:?}", runs[1]);
    assert!(runs[1].last().unwrap().ends_with("and now?"));
    s.shutdown();
}

#[test]
fn deepseek_jobs_get_the_tools_through_a_patch_and_resume_their_session() {
    let (_t, root) = tmpdir();
    let (mut s, _dir) = ide_session(&root);
    let args = root.join("dsh.args");
    let fake = script(
        &root,
        "dsh",
        &format!(
            "printf '%s\\n' \"$@\" >> '{args}'; echo '--run--' >> '{args}'\n\
             echo '{{\"type\":\"session\",\"sessionId\":\"session-d1\",\"cwd\":\"/x\"}}'\n\
             echo '{{\"type\":\"status\",\"phase\":\"turn_start\",\"turn\":1}}'\n\
             echo '{{\"type\":\"text\",\"text\":\"Looked.\"}}'\n\
             echo '{{\"type\":\"tool_call\",\"callId\":\"t1\",\"tool\":\"bash\",\"input\":{{\"command\":\"ls\"}}}}'\n\
             echo '{{\"type\":\"tool_result\",\"callId\":\"t1\",\"status\":\"completed\",\"result\":\"a.py\"}}'\n\
             echo '{{\"type\":\"status\",\"phase\":\"turn_end\",\"turn\":1,\"reason\":{{\"kind\":\"completed\"}}}}'\n\
             echo '{{\"type\":\"final\",\"sessionId\":\"session-d1\",\"reason\":{{\"kind\":\"completed\"}},\"text\":\"Looked.\"}}'\n",
            args = args.display(),
        ),
    );
    s.execute("agent.settings", &json!({ "binaries": { "deepseek": fake } })).unwrap();
    let r =
        s.execute("agent.start", &json!({ "backend": "deepseek", "mode": "auto", "prompt": "look around" })).unwrap();
    let job = r["job"].as_u64().unwrap();
    pump_until(&mut s, "the fake DeepSeek job", |s| done(s, job));
    let j = s.agents.job(JobId(job)).unwrap();
    assert_eq!(j.status, JobStatus::Finished, "{:?}", j.activity);
    assert_eq!(j.session_id.as_deref(), Some("session-d1"));
    assert_eq!(texts(&s, job), ["Looked."]);
    assert!(
        j.activity.iter().any(
            |a| matches!(a, Activity::Tool { summary, output, .. } if summary == "Running `ls`" && output == "a.py")
        )
    );
    assert!(!j.activity.iter().any(|a| matches!(a, Activity::Info { text } if text.contains("mcp add"))));

    let first = &runs(&args)[0];
    assert_eq!(first[..3], ["--profile", "headless", "--patch"], "{first:?}");
    assert_eq!(first[4..7], ["--json", "--approval-policy", "never"], "{first:?}");
    // The overlay inserts CodeCraft's bridge for this job, with the job's key.
    let patch: Value = serde_json::from_str(&std::fs::read_to_string(&first[3]).unwrap()).unwrap();
    let row = &patch[0]["insert"][0];
    assert_eq!(row["name"], "@deepseek-ai/dsh-mcp-client");
    assert_eq!(row["config"]["transport"], "stdio");
    assert_eq!(row["config"]["env"]["CODECRAFT_JOB_KEY"], agent_tools::job_key(&s, JobId(job)));
    assert!(row["config"]["args"].as_array().unwrap().contains(&json!(job.to_string())), "{row}");

    s.execute("agent.followUp", &json!({ "job": job, "prompt": "and now?" })).unwrap();
    pump_until(&mut s, "the follow-up", |s| done(s, job));
    let runs = runs(&args);
    assert_eq!(runs.len(), 2, "{runs:?}");
    let i = runs[1].iter().position(|a| a == "--session-id").unwrap();
    assert_eq!(runs[1][i + 1], "session-d1");
    assert!(runs[1].last().unwrap().ends_with("and now?"));
    s.shutdown();
}

#[test]
fn a_failed_deepseek_run_fails_the_job_with_its_reason() {
    let (_t, root) = tmpdir();
    let (mut s, _dir) = ide_session(&root);
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../agent/tests/fixtures/dsh_auth_error.jsonl");
    let fake = script(&root, "dsh", &format!("cat '{}'\nexit 1\n", fixture.display()));
    s.execute("agent.settings", &json!({ "binaries": { "deepseek": fake } })).unwrap();
    let r = s.execute("agent.start", &json!({ "backend": "deepseek", "mode": "auto", "prompt": "x" })).unwrap();
    let job = r["job"].as_u64().unwrap();
    pump_until(&mut s, "the failing job", |s| done(s, job));
    let j = s.agents.job(JobId(job)).unwrap();
    assert_eq!(j.status, JobStatus::Failed);
    assert!(j.error.as_deref().is_some_and(|e| e.starts_with("AUTH: Authentication Fails")), "{:?}", j.error);
    s.shutdown();
}
