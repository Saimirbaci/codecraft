//! PI Core runs through the `picore.*` commands. The live test needs a real `pi-daemon`
//! (`PI_DAEMON=<path>`; build it in the pi_core repository) and uses PI Core's mock provider.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use serde_json::{Value, json};

fn session(home: &Path) -> Session {
    let mut s = Session::new();
    s.isolate_home(home);
    s
}

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&Session) -> bool) {
    let deadline = Instant::now() + Duration::from_secs(30);
    while !cond(s) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for {what}: {:?}",
            s.execute("picore.runs", &Value::Null)
        );
        s.pump();
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn pending_kind(s: &Session) -> Option<String> {
    let snap = s.picore.selected_run()?.snapshot.as_ref()?;
    snap.pending_action()?.action_kind().map(str::to_string)
}

#[test]
fn isolated_sessions_never_find_the_users_daemon() {
    let home = tempfile::tempdir().unwrap();
    let mut s = session(home.path());
    let err =
        s.execute("picore.start", &json!({"prompt": "hi", "workspace": home.path(), "provider": "mock"})).unwrap_err();
    assert!(err.to_string().contains("no PI Core daemon configured"), "{err}");
    assert!(s.picore.runs.is_empty());
}

#[test]
fn start_validates_its_params() {
    let home = tempfile::tempdir().unwrap();
    let mut s = session(home.path());
    let ws = home.path();
    let bad = [
        json!({"prompt": "  ", "workspace": ws, "provider": "mock"}),
        json!({"prompt": "x", "workspace": ws.join("missing"), "provider": "mock"}),
        json!({"prompt": "x", "workspace": ws, "provider": "gpt-unknown"}),
        json!({"prompt": "x", "workspace": ws, "provider": "anthropic"}),
        json!({"prompt": "x", "workspace": ws, "provider": "mock", "gates": "some"}),
    ];
    for p in bad {
        assert!(s.execute("picore.start", &p).is_err(), "{p}");
    }
    // Run commands need a run.
    assert!(s.execute("picore.decide", &json!({"decision": "proceed"})).is_err());
    assert!(s.execute("picore.pause", &Value::Null).is_err());
    assert!(s.execute("picore.run", &json!({"run": 99})).is_err());
}

#[test]
fn settings_are_saved_under_the_codecraft_home() {
    let home = tempfile::tempdir().unwrap();
    let mut s = session(home.path());
    let v = s
        .execute(
            "picore.settings",
            &json!({"daemon": "/opt/pi/pi-daemon", "provider": "ollama", "model": "qwen3", "gates": "tools"}),
        )
        .unwrap();
    assert_eq!(v["provider"], "ollama");
    assert!(s.execute("picore.settings", &json!({"provider": "nope"})).is_err());
    let text = std::fs::read_to_string(home.path().join("picore.json")).unwrap();
    assert!(text.contains("qwen3"));
    let mut again = session(home.path());
    let v = again.execute("picore.settings", &Value::Null).unwrap();
    assert_eq!(v, json!({"daemon": "/opt/pi/pi-daemon", "provider": "ollama", "model": "qwen3", "gates": "tools"}));
    // An explicit daemon that doesn't exist is reported, not searched around.
    let err = again
        .execute("picore.start", &json!({"prompt": "x", "workspace": home.path(), "provider": "mock"}))
        .unwrap_err();
    assert!(err.to_string().contains("/opt/pi/pi-daemon does not exist"), "{err}");
}

#[test]
fn a_daemon_that_never_answers_fails_the_run_not_the_ui() {
    let home = tempfile::tempdir().unwrap();
    let fake = home.path().join("pi-daemon");
    std::fs::write(&fake, "#!/bin/sh\nexit 3\n").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
    let mut s = session(home.path());
    s.execute("picore.settings", &json!({"daemon": fake})).unwrap();
    let started = Instant::now();
    let v = s.execute("picore.start", &json!({"prompt": "x", "workspace": home.path(), "provider": "mock"})).unwrap();
    assert!(started.elapsed() < Duration::from_secs(2), "start must not wait for the daemon");
    let key = v["run"].as_u64().unwrap();
    pump_until(&mut s, "the failure", |s| s.picore.run(key).is_some_and(|r| r.error.is_some()));
    assert!(s.picore.run(key).unwrap().finished());
    assert!(matches!(s.picore.daemon_status, codecraft_engine::picore::DaemonStatus::Failed(_)));
    s.execute("picore.close", &json!({"run": key})).unwrap();
    assert!(s.picore.runs.is_empty());
}

fn real_daemon() -> Option<PathBuf> {
    std::env::var_os("PI_DAEMON").map(PathBuf::from).filter(|p| p.is_file())
}

#[test]
fn live_run_is_reviewed_gate_by_gate() {
    let Some(daemon) = real_daemon() else {
        eprintln!("skipped: set PI_DAEMON to a pi-daemon binary");
        return;
    };
    let home = tempfile::tempdir().unwrap();
    let ws = home.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.txt"), "hi").unwrap();
    let mut s = session(home.path());
    s.execute("picore.settings", &json!({"daemon": daemon})).unwrap();
    s.execute(
        "picore.start",
        &json!({"prompt": "read a.txt", "workspace": ws, "provider": "mock", "gates": "everything"}),
    )
    .unwrap();
    pump_until(&mut s, "the first LLM call", |s| pending_kind(s).as_deref() == Some("llm_call"));
    assert!(matches!(s.picore.daemon_status, codecraft_engine::picore::DaemonStatus::Running { .. }));
    s.execute("picore.decide", &json!({"decision": "proceed"})).unwrap();
    pump_until(&mut s, "the tool call", |s| pending_kind(s).as_deref() == Some("tool_call"));

    // Edit the tool input; let `list` through from now on, and LLM calls too.
    let action =
        s.execute("picore.decide", &json!({"decision": "modify", "payload": {"path": "."}})).unwrap()["action"]
            .as_str()
            .unwrap()
            .to_string();
    assert!(s.execute("picore.decide", &json!({"decision": "modify"})).is_err(), "modify needs a payload");
    let scope = s.execute("picore.setToolRule", &json!({"pattern": "list", "policy": "auto"})).unwrap();
    assert_eq!(scope["scope"]["gate"]["tool_call"]["list"], "auto");
    s.execute("picore.setGatePolicy", &json!({"kind": "llm_call", "policy": "auto"})).unwrap();
    s.execute("picore.annotate", &json!({"event": action, "labels": ["good-call"], "note": "fine"})).unwrap();
    assert!(s.execute("picore.annotate", &json!({"event": "nope", "labels": ["x"]})).is_err());

    // The mock ends with submit_work: still gated (submit blocks), reject it with feedback once.
    pump_until(&mut s, "the submit", |s| pending_kind(s).as_deref() == Some("submit"));
    let detail = s.execute("picore.run", &json!({"events": 500})).unwrap();
    let decisions: Vec<&str> = detail["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "decision")
        .filter_map(|e| e["summary"].as_str())
        .collect();
    assert!(decisions.iter().any(|d| d.starts_with("Decision: modify")), "{decisions:?}");
    s.execute("picore.setGateMode", &json!({"mode": "auto"})).unwrap();
    pump_until(&mut s, "the end", |s| s.picore.selected_run().is_some_and(|r| r.finished()));

    let out = home.path().join("run.jsonl");
    s.execute("picore.export", &json!({"path": out})).unwrap();
    pump_until(&mut s, "the export", |s| {
        s.picore.selected_run().and_then(|r| r.message.as_deref()).is_some_and(|m| m.starts_with("Exported"))
    });
    let jsonl = std::fs::read_to_string(&out).unwrap();
    assert!(jsonl.contains("good-call"));
    assert!(jsonl.lines().all(|l| serde_json::from_str::<Value>(l).is_ok()));
    s.execute("picore.stopDaemon", &Value::Null).unwrap();
    assert_eq!(s.picore.daemon_status, codecraft_engine::picore::DaemonStatus::Stopped);
}
