//! Against the real PI Core daemon with its mock provider. Skips unless `PI_DAEMON` names a
//! `pi-daemon` binary (build it in the pi_core repo: `cargo build -p pi_daemon`).

use std::time::{Duration, Instant};

use codecraft_picore::{Daemon, Decision, GateMode, Snapshot, StartOptions};

fn wait_for(c: &codecraft_picore::Client, run: &str, what: impl Fn(&Snapshot) -> bool) -> Snapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let s = c.snapshot(run).unwrap();
        if what(&s) || Instant::now() > deadline {
            return s;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

#[test]
fn mock_run_through_every_gate_kind() {
    let Some(program) = std::env::var_os("PI_DAEMON").map(std::path::PathBuf::from) else {
        eprintln!("skipped: set PI_DAEMON to a pi-daemon binary");
        return;
    };
    let dir = tempfile::tempdir().unwrap();
    let ws = dir.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.txt"), "hi").unwrap();
    let daemon = Daemon::start(&program, &dir.path().join("data")).unwrap();
    let c = daemon.client();
    let run = c
        .start_run(&StartOptions {
            prompt: "read a.txt".into(),
            workspace: ws,
            provider: "mock".into(),
            ..Default::default()
        })
        .unwrap();
    // Parks at the first LLM call; reject-with-feedback is not offered for it here, proceed.
    let s = wait_for(c, &run, |s| s.pending.is_some());
    assert_eq!(s.scope.mode, GateMode::Manual);
    assert_eq!(s.pending_action().and_then(|a| a.action_kind()), Some("llm_call"));
    c.decide(&run, s.pending.as_deref().unwrap(), &Decision::Proceed).unwrap();
    // The tool call: modify its input.
    let s = wait_for(c, &run, |s| s.pending_action().and_then(|a| a.action_kind()) == Some("tool_call"));
    let action = s.pending.clone().unwrap();
    c.decide(&run, &action, &Decision::Modify(serde_json::json!({"path": "."}))).unwrap();
    // A stale decision is an error, not a crash.
    assert!(c.decide(&run, &action, &Decision::Proceed).is_err());
    c.annotate(&run, &action, &["checked".into()], "path ok").unwrap();
    // Switch to auto: the rest runs through.
    let mut scope = s.scope.clone();
    scope.mode = GateMode::Auto;
    c.set_gate_scope(&run, &scope).unwrap();
    let s = wait_for(c, &run, Snapshot::finished);
    assert!(s.finished(), "{}", s.status());
    let jsonl = c.export(&run).unwrap();
    assert!(jsonl.contains("\"annotation\""));
    assert!(jsonl.contains("\"modify\""));
}
