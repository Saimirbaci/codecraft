use codecraft_picore::run::{EventClass, Snapshot, message_text};
use serde_json::json;

fn fixture() -> Snapshot {
    let text = include_str!("fixtures/snapshot_tool_pending.json");
    serde_json::from_str(text).unwrap()
}

#[test]
fn a_real_snapshot_parses_with_its_pending_tool_call() {
    let s = fixture();
    assert!(!s.paused && !s.stopped && !s.finished());
    let pending = s.pending_action().expect("a parked action");
    assert_eq!(pending.class(), EventClass::Action);
    assert_eq!(pending.action_kind(), Some("tool_call"));
    assert_eq!(pending.tool(), Some("list"));
    assert_eq!(pending.proposed(), Some(&json!({"path": "."})));
    assert_eq!(pending.summary(), "Tool call: list");
    assert_eq!(s.status(), "Waiting for review: Tool call");
    assert_eq!(s.scope.mode, codecraft_picore::GateMode::Manual);
}

#[test]
fn timeline_rows_are_classified_and_summarized() {
    let s = fixture();
    let decision = s.events.iter().find(|e| e.class() == EventClass::Decision).unwrap();
    assert_eq!(decision.summary(), "Decision: proceed");
    let user = s.events.iter().find(|e| e.class() == EventClass::Message).unwrap();
    assert_eq!(user.summary(), "user: read a.txt");
    let llm = s.events.iter().find(|e| e.sub_kind() == "llm_response").unwrap();
    assert!(llm.summary().starts_with("LLM response ("), "{}", llm.summary());
    let first = &s.events[0];
    assert_eq!(first.sub_kind(), "run_parameters");
    assert_eq!(first.class(), EventClass::Detail);
}

#[test]
fn terminal_and_stopped_runs_report_it() {
    let mut s = fixture();
    s.events.push(
        serde_json::from_value(json!({"id":"t","kind":"run_terminal","payload":{"reason":"Submitted"}})).unwrap(),
    );
    assert!(s.finished());
    assert_eq!(s.status(), "Ended: Submitted");
    let mut s = fixture();
    s.pending = None;
    s.stopped = true;
    assert_eq!(s.status(), "Stopped");
    let mut s = fixture();
    s.pending = None;
    s.paused = true;
    assert_eq!(s.status(), "Paused");
}

#[test]
fn hostile_or_odd_payloads_never_panic() {
    let rows = [
        json!({"id":"a","kind":"action","payload":null}),
        json!({"id":"b","kind":"action","payload":{"kind":5,"tool":[]}}),
        json!({"id":"c","kind":"timeline","payload":"text"}),
        json!({"id":"d","kind":"annotation","payload":{"labels":"x","note":7}}),
        json!({"id":"e","kind":"message_appended","payload":{"type":"message_appended","message":{"content":[{"type":"text"}]}}}),
    ];
    for r in rows {
        let e: codecraft_picore::Event = serde_json::from_value(r).unwrap();
        let _ = (e.summary(), e.class(), e.action_kind(), e.tool(), e.proposed());
    }
    let s: Snapshot = serde_json::from_value(json!({"run_id":"x","pending":"missing"})).unwrap();
    assert!(s.pending_action().is_none());
    assert_eq!(s.status(), "Running");
}

#[test]
fn message_text_joins_blocks() {
    let m = json!({"content":[{"type":"text","text":"hi"},{"type":"tool_use","name":"list"},{"type":"tool_result","content":"ok"}]});
    assert_eq!(message_text(&m), "hi [tool list] [result] ok");
    assert_eq!(message_text(&json!({"content":"plain"})), "plain");
}

#[test]
fn decisions_in_every_recorded_shape() {
    let row = |d: serde_json::Value| -> codecraft_picore::Event {
        serde_json::from_value(json!({"id":"d","kind":"decision","payload":{"action_id":"a","decision":d}})).unwrap()
    };
    assert_eq!(row(json!("proceed")).summary(), "Decision: proceed");
    assert_eq!(row(json!("abort")).decision(), Some(("abort", None)));
    assert_eq!(row(json!({"reject":"use grep"})).summary(), "Decision: reject (use grep)");
    assert_eq!(row(json!({"modify":{"path":"."}})).summary(), r#"Decision: modify ({"path":"."})"#);
    assert_eq!(row(json!(5)).summary(), "Decision");
    assert_eq!(row(json!({})).summary(), "Decision");
}
