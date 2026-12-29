//! Agent Usage through the session: nothing is read before the user allows an agent, a scan runs
//! on a worker and lands in `pump`, summaries for each range, and withdrawing permission forgets.

use std::path::Path;
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use serde_json::{Value, json};

fn session(dir: &Path) -> Session {
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(&dir.join("home"));
    s
}

fn pump_until(s: &mut Session, what: &str, mut cond: impl FnMut(&mut Session) -> bool) {
    let start = Instant::now();
    while !cond(s) {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(20)), "timed out waiting for {what}");
        s.pump();
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Synthetic Claude Code and Codex histories under the isolated home, timestamped `now`-ish.
fn write_histories(home: &Path) {
    let now = codecraft_usage::time::now_secs() - 120;
    let day = now.div_euclid(86_400);
    let secs = now.rem_euclid(86_400);
    let ts = format!(
        "{}T{:02}:{:02}:{:02}Z",
        codecraft_usage::time::date_label(day),
        secs / 3600,
        secs % 3600 / 60,
        secs % 60
    );
    let claude = home.join(".claude/projects/p");
    std::fs::create_dir_all(&claude).unwrap();
    let line = format!(
        r#"{{"type":"assistant","timestamp":"{ts}","requestId":"r1","message":{{"id":"m1","model":"claude-opus-5-5","content":[],"usage":{{"input_tokens":1000000,"output_tokens":0,"cache_read_input_tokens":1000000}}}}}}"#
    );
    std::fs::write(claude.join("s.jsonl"), format!("{line}\n{line}\n")).unwrap();
    let codex = home.join(".codex/sessions/2026/12/28");
    std::fs::create_dir_all(&codex).unwrap();
    let turn = format!(r#"{{"timestamp":"{ts}","type":"turn_context","payload":{{"model":"gpt-6.2-astra"}}}}"#);
    let resets = now + 3600;
    let count = format!(
        r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":1000000,"cached_input_tokens":0,"output_tokens":0,"total_tokens":1000000}}}},"rate_limits":{{"primary":{{"used_percent":25.0,"window_minutes":300,"resets_at":{resets}}},"plan_type":"pro"}}}}}}"#
    );
    let rollout = format!("{turn}\n{count}\n");
    std::fs::write(codex.join("rollout-1.jsonl"), rollout).unwrap();
}

#[test]
fn asks_first_then_scans_summarizes_and_forgets() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    write_histories(&dir.path().join("home"));

    // First open: both agents are detected and pending; nothing is scanned.
    let v = s.execute("usage.open", &json!({})).unwrap();
    assert_eq!(v["pending"], json!(["claude", "codex"]));
    assert!(s.usage.open);
    assert!(!s.usage.scanning);
    assert!(s.execute("usage.refresh", &json!({})).is_err(), "no agent allowed yet");
    let sm = s.execute("usage.summary", &json!({ "range": "24h" })).unwrap();
    assert_eq!(sm["totals"], Value::Null);
    let deepseek = sm["sources"].as_array().unwrap().iter().find(|x| x["agent"] == "deepseek").unwrap().clone();
    assert_eq!(deepseek["localUsage"], false);

    // Allow both: a scan starts on a worker and lands in pump.
    let v = s.execute("usage.settings", &json!({ "allow": { "claude": true, "codex": true } })).unwrap();
    assert_eq!(v["pending"], json!([]));
    pump_until(&mut s, "the scan", |s| !s.usage.scanning && s.usage.scanned_at().is_some());
    let sm = s.execute("usage.summary", &json!({ "range": "24h" })).unwrap();
    // Opus: 1 MTok input $4 + 1 MTok cache read $0.20 (the duplicate line counts once); Codex 1 MTok $8.
    let cost = sm["totals"]["costUsd"].as_f64().unwrap();
    assert!((cost - 12.2).abs() < 1e-6, "{cost}");
    assert_eq!(sm["agents"].as_array().unwrap().len(), 2);
    assert_eq!(sm["limits"]["codex"][0]["primary"]["remainingPercent"], 75.0);
    assert_eq!(sm["limits"]["codex"][0]["planType"], "pro");
    assert!(sm["limits"]["claude"]["block"]["tokens"].as_u64().unwrap() >= 2_000_000);
    for r in ["7d", "30d", "90d"] {
        let x = s.execute("usage.summary", &json!({ "range": r })).unwrap();
        assert!((x["totals"]["costUsd"].as_f64().unwrap() - 12.2).abs() < 1e-6, "{r}");
    }
    let only = s.execute("usage.summary", &json!({ "range": "7d", "agent": "codex" })).unwrap();
    assert_eq!(only["agents"].as_array().unwrap().len(), 1);
    assert!(dir.path().join("home/usage/cache.json").exists());
    assert!(dir.path().join("home/usage/settings.json").exists());

    // Withdraw Codex: its data and limits are gone at once.
    s.execute("usage.settings", &json!({ "allow": { "codex": false } })).unwrap();
    let sm = s.execute("usage.summary", &json!({ "range": "7d" })).unwrap();
    assert!((sm["totals"]["costUsd"].as_f64().unwrap() - 4.2).abs() < 1e-6);
    assert_eq!(sm["limits"]["codex"], json!([]));
    pump_until(&mut s, "the rescan", |s| !s.usage.scanning);

    // A new session reads the settings and the cache.
    let mut s2 = session(dir.path());
    s2.execute("usage.refresh", &json!({})).unwrap();
    pump_until(&mut s2, "the cached scan", |s| !s.usage.scanning && s.usage.scanned_at().is_some());
    let sm = s2.execute("usage.summary", &json!({ "range": "30d" })).unwrap();
    assert!((sm["totals"]["costUsd"].as_f64().unwrap() - 4.2).abs() < 1e-6);
}

#[test]
fn bad_params_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = session(dir.path());
    assert!(s.execute("usage.summary", &json!({ "range": "1y" })).is_err());
    assert!(s.execute("usage.summary", &json!({ "agent": "nobody" })).is_err());
    assert!(s.execute("usage.settings", &json!({ "allow": { "nobody": true } })).is_err());
    assert!(s.execute("usage.settings", &json!({ "allow": { "claude": "yes" } })).is_err());
    assert!(s.execute("usage.settings", &json!({ "allow": [] })).is_err());
}

#[test]
fn corrupt_cache_is_rebuilt() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("home");
    write_histories(&home);
    std::fs::create_dir_all(home.join("usage")).unwrap();
    std::fs::write(home.join("usage/cache.json"), b"{\"version\":1,\"models\":[").unwrap();
    let mut s = session(dir.path());
    s.execute("usage.settings", &json!({ "allow": { "claude": true } })).unwrap();
    pump_until(&mut s, "the scan", |s| !s.usage.scanning && s.usage.scanned_at().is_some());
    let sm = s.execute("usage.summary", &json!({ "range": "24h" })).unwrap();
    assert!((sm["totals"]["costUsd"].as_f64().unwrap() - 4.2).abs() < 1e-6);
    assert!(sm["lastError"].as_str().unwrap_or("").contains("rebuilding"));
}
