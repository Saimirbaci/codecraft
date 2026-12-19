//! The PI Core tool window. The live test drives a real `pi-daemon` (`PI_DAEMON=<path>`, mock
//! provider) by clicking the review card's buttons.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

use codecraft_ui_egui::App;

fn settle(h: &mut Harness<'_, App>, what: &str, mut done: impl FnMut(&App) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(60) {
        h.run_steps(1);
        if done(h.state()) {
            h.run_steps(2);
            return;
        }
        std::thread::sleep(Duration::from_millis(15));
    }
    panic!("timed out waiting for {what}");
}

fn pending_kind(a: &App) -> Option<String> {
    let run = a.session.picore.selected_run()?;
    run.snapshot.as_ref()?.pending_action()?.action_kind().map(str::to_string)
}

fn harness(home: &std::path::Path, open: PathBuf) -> Harness<'static, App> {
    let home = home.to_path_buf();
    let mut h =
        Harness::builder().with_size(egui::vec2(1440.0, 900.0)).with_pixels_per_point(2.0).build_eframe(move |_| {
            let mut app = App::ephemeral(Some(open));
            app.session.isolate_home(&home);
            app
        });
    h.run_steps(2);
    h.state_mut().session.execute("view.toolWindows.piCore", &json!(null)).unwrap();
    h.run_steps(2);
    h
}

#[test]
fn empty_window_offers_a_new_run_and_says_why_it_cannot_start() {
    let tmp = tempfile::tempdir().unwrap();
    let file = tmp.path().join("a.txt");
    std::fs::write(&file, "hi").unwrap();
    let mut h = harness(tmp.path(), file);
    assert!(h.query_by_label_contains("New PI Core run").is_some());
    assert!(h.query_by_label_contains("Daemon: stopped").is_some());
    h.get_by_label("Settings").click();
    h.run_steps(2);
    assert!(h.query_by_label_contains("no PI Core daemon configured").is_some());
}

#[test]
fn review_card_buttons_drive_a_live_run() {
    let Some(daemon) = std::env::var_os("PI_DAEMON").map(PathBuf::from).filter(|p| p.is_file()) else {
        eprintln!("skipped: set PI_DAEMON to a pi-daemon binary");
        return;
    };
    let tmp = tempfile::tempdir().unwrap();
    let ws = tmp.path().join("ws");
    std::fs::create_dir_all(&ws).unwrap();
    std::fs::write(ws.join("a.txt"), "hi").unwrap();
    let mut h = harness(tmp.path(), ws.join("a.txt"));
    let s = &mut h.state_mut().session;
    s.execute("picore.settings", &json!({ "daemon": daemon })).unwrap();
    s.execute(
        "picore.start",
        &json!({ "prompt": "read a.txt", "workspace": ws, "provider": "mock", "gates": "everything" }),
    )
    .unwrap();
    settle(&mut h, "the LLM call gate", |a| pending_kind(a).as_deref() == Some("llm_call"));
    assert!(h.query_all_by_label_contains("Waiting for review: LLM call").next().is_some());
    h.get_by_label("✓ Proceed").click();
    settle(&mut h, "the tool call gate", |a| pending_kind(a).as_deref() == Some("tool_call"));
    assert!(h.query_all_by_label_contains("Waiting for review: Tool call").next().is_some());
    h.get_by_label("✗ Reject").click();
    // The model sees the rejection and asks again (mock): proceed through the rest in Auto.
    settle(&mut h, "the next gate", |a| pending_kind(a).is_some());
    h.get_by_label("Mode: Manual").click();
    settle(&mut h, "the end", |a| a.session.picore.selected_run().is_some_and(|r| r.finished()));
    let detail = h.state_mut().session.execute("picore.run", &json!({ "events": 1000 })).unwrap();
    let decisions: Vec<String> = detail["timeline"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|e| e["kind"] == "decision")
        .map(|e| e["summary"].as_str().unwrap_or_default().to_string())
        .collect();
    assert!(decisions.iter().any(|d| d == "Decision: proceed"), "{decisions:?}");
    assert!(decisions.iter().any(|d| d.starts_with("Decision: reject")), "{decisions:?}");
    assert!(h.query_all_by_label_contains("Ended:").next().is_some());
    h.state_mut().session.execute("picore.stopDaemon", &json!(null)).unwrap();
}
