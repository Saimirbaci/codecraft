//! The monitor end to end: lists grouped by Compose project, live stats only for rows on screen,
//! logs, an explicit typed confirmation before deleting a volume, reconnecting after the engine
//! goes away, the CodeCraft engine gate and disk-guard banner, and the migration panel.

use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use egui::vec2;
use egui_kittest::Harness;
use egui_kittest::kittest::{NodeT, Queryable};
use serde_json::json;

use codecraft_containers_app::app::{Conn, Tab};
use codecraft_containers_app::backend::Notify;
use codecraft_containers_app::migrate::Phase;
use codecraft_containers_app::{Args, MonitorApp};

use crate::fake::{FakeDocker, FakeEngine};

fn harness<'a>(app: MonitorApp) -> Harness<'a, MonitorApp> {
    Harness::builder().with_size(vec2(1500.0, 950.0)).build_ui_state(|ui, app: &mut MonitorApp| app.ui(ui), app)
}

fn settle(h: &mut Harness<'_, MonitorApp>, what: &str, mut done: impl FnMut(&MonitorApp) -> bool) {
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(30) {
        h.run_steps(1);
        if done(h.state()) {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    panic!("timed out waiting for {what}: conn {:?}, messages {:?}", h.state().conn, h.state().messages.iter().collect::<Vec<_>>());
}

fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let start = Instant::now();
    while !done() {
        assert!(start.elapsed() < Duration::from_secs(30), "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn containers_stats_logs_volumes_and_reconnects() {
    let dir = tempfile::tempdir().unwrap();
    let sock = dir.path().join("d.sock");
    let fake = FakeDocker::start(&sock);
    let args = Args { socket: Some(sock.clone()), engine_home: Some(dir.path().join("no-engine")), ..Args::default() };
    let app = MonitorApp::build(Notify(None), args, Vec::new(), None);
    assert!(!app.on_engine());
    let mut h = harness(app);
    settle(&mut h, "the lists", |a| a.containers.len() == 3 && a.volumes.len() == 2 && a.conn == Conn::Up);

    // Grouped by Compose project; services are shown by their service name.
    assert!(h.query_by_label_contains("1 of 2 running").is_some(), "the shop project's header");
    assert!(h.query_by_label("web").is_some() && h.query_by_label("db").is_some());
    assert!(h.query_by_label_contains("Other containers").is_some());

    // Live stats stream for the two running containers on screen, not for the stopped one.
    settle(&mut h, "stats", |a| a.stats.get("c1").is_some_and(|l| l.cpu.len() >= 2) && a.stats.get("c3").is_some());
    assert_eq!(fake.shared.stats_open.load(Ordering::SeqCst), 2);
    assert_eq!(fake.count("GET /containers/c2/stats"), 0, "no stats for a stopped container");
    let live = h.state().stats.get("c1").unwrap();
    assert!((live.stats.cpu_percent - 100.0).abs() < 1.0, "{}", live.stats.cpu_percent);
    assert!(live.net_rx_rate > 0.0 && live.blk_read_rate > 0.0);

    // The log of a selected container, stderr marked.
    h.get_by_label("web").click();
    settle(&mut h, "log lines", |a| a.log.as_ref().is_some_and(|(_, l)| l.lines.len() == 3));
    let (_, log) = h.state().log.as_ref().unwrap();
    assert_eq!(log.lines.iter().filter(|l| l.stderr).count(), 1);
    assert!(h.query_by_label("hello from web").is_some());

    // Other tabs: stats streams close once their rows are gone (after a short linger).
    h.get_by_label("Volumes 2").click();
    settle(&mut h, "volume sizes", |a| a.disk.is_some());
    assert_eq!(h.state().tab, Tab::Volumes);
    wait_for("stats streams to close", || {
        h.run_steps(1);
        fake.shared.stats_open.load(Ordering::SeqCst) == 0
    });

    // Deleting a volume: the in-use one cannot be deleted; the other needs its name typed.
    let deletes = h.get_all_by_label("Delete…").collect::<Vec<_>>();
    assert_eq!(deletes.len(), 2);
    assert_eq!(deletes.iter().filter(|d| d.accesskit_node().is_disabled()).count(), 1, "pgdata is in use");
    deletes.into_iter().find(|d| !d.accesskit_node().is_disabled()).unwrap().click();
    h.run_steps(2);
    assert!(h.state().confirm.as_ref().is_some_and(|c| c.title.contains("Delete this volume")));
    assert!(h.get_by_label("Delete Volume").accesskit_node().is_disabled(), "not before the name is typed");
    h.state_mut().confirm.as_mut().unwrap().typed = "scratch".into();
    h.run_steps(2);
    h.get_by_label("Delete Volume").click();
    h.run_steps(2);
    assert!(h.state().confirm.is_none());
    wait_for("the delete", || fake.count("DELETE /volumes/scratch") == 1);
    assert_eq!(fake.count("DELETE /volumes/pgdata"), 0);

    // The engine goes away: shown as unreachable, then reconnects with backoff.
    let before = fake.count("GET /containers/json");
    fake.stop();
    settle(&mut h, "the engine to be down", |a| matches!(a.conn, Conn::Down(_)));
    let back = FakeDocker::start(&sock);
    back.shared.emit_event.store(true, Ordering::SeqCst);
    settle(&mut h, "reconnecting", |a| a.conn == Conn::Up);
    // An engine event reloads the lists (debounced).
    settle(&mut h, "the event", |a| a.events.iter().any(|e| e.event.action == "start" && e.event.name == "lonely"));
    wait_for("a reload after the event", || {
        h.run_steps(1);
        back.count("GET /containers/json") >= 2
    });
    assert!(before >= 1);
}

const MIGRATE: &str = r#"#!/bin/sh
echo "$@" >> "$CODECRAFT_ENGINE_HOME/calls"
case "$*" in
  *--dry-run*)
    echo '{"event":"plan","items":[{"kind":"volume","name":"pgdata","action":"copy","size_bytes":1000},{"kind":"network","name":"bridge","action":"skip"}],"estimated_bytes":1000,"host_free_bytes":99999999,"ok":true}'
    exit 0;;
  *--restore-restart-policies*) exit 0;;
  *)
    echo '{"event":"plan","items":[{"kind":"volume","name":"pgdata","action":"copy","size_bytes":1000}],"estimated_bytes":1000,"ok":true}'
    echo '{"event":"item","kind":"volume","name":"pgdata","status":"start","bytes":1000}'
    echo '{"event":"progress","kind":"volume","name":"pgdata","bytes":500,"total_bytes":1000,"rate_bytes_per_sec":500}'
    echo '{"event":"item","kind":"volume","name":"pgdata","status":"done"}'
    echo '{"event":"done","ok":true,"done":1,"skipped":1,"failed":0,"bytes":1000,"secs":1.5}'
    exit 0;;
esac
"#;

fn status(state: &str, running: usize, guard: &str, stopped: &[&str]) -> serde_json::Value {
    json!({
        "engine_version": "0.9.0", "state": state, "daemon_pid": 1, "cpus": 2, "memory_mib": 2048,
        "uptime_secs": 125, "last_boot_ms": 800, "containers_running": running,
        "disk_free_bytes": 4_000_000_000u64, "disk_guard": guard, "disk_stopped_containers": stopped,
        "disk_stop_free_bytes": 5_000_000_000u64, "disk_resume_free_bytes": 0,
        "disk_guard_message": if guard == "ok" { serde_json::Value::Null } else { json!("Only 4 GB free") }
    })
}

#[test]
fn codecraft_engine_gate_disk_guard_and_migration() {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().join("e");
    std::fs::create_dir_all(&home).unwrap();
    let engine = FakeEngine::start(&home, status("stopped", 0, "critical", &["shop-db-1"]), MIGRATE);
    let docker = FakeDocker::start(&home.join("docker.sock"));
    let args = Args { engine_home: Some(home.clone()), ..Args::default() };
    let app = MonitorApp::build(Notify(None), args, Vec::new(), None);
    assert!(app.on_engine(), "the engine's own socket is found and preferred");
    let mut h = harness(app);
    settle(&mut h, "the engine status", |a| a.engine.is_some());
    assert_eq!(h.state().conn, Conn::EngineStopped);
    // A stopped engine's Docker socket is left alone: connecting would boot its VM.
    for _ in 0..20 {
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(10));
    }
    assert!(docker.requests().is_empty(), "{:?}", docker.requests());

    // The disk guard banner and its Resume.
    assert!(h.query_by_label_contains("Disk space critical").is_some());
    assert!(h.query_by_label_contains("shop-db-1").is_some());
    assert!(h.query_by_label("Start in Maintenance Mode").is_some());
    engine.set(status("running", 1, "ok", &[]));
    h.get_by_label("Resume").click();
    wait_for("disk_resume", || {
        h.run_steps(1);
        engine.ops().iter().any(|o| o == "disk_resume")
    });
    settle(&mut h, "the containers once the engine runs", |a| a.conn == Conn::Up && a.containers.len() == 3);
    assert!(h.query_by_label_contains("Disk space critical").is_none(), "the banner goes once the guard is ok");
    assert!(h.query_by_label_contains("v0.9.0").is_some());

    // Migration: a dry run first, an explicit confirmation, then the real run with progress.
    h.state_mut().tab = Tab::Migrate;
    h.run_steps(2);
    h.get_by_label("Check What Would Be Migrated").click();
    settle(&mut h, "the plan", |a| a.migration.phase == Phase::Planned);
    assert_eq!(h.state().migration.work_items(), 1);
    assert!(h.get_by_label("Migrate Now").accesskit_node().is_disabled(), "never without the confirmation");
    h.get_by_label_contains("I want to copy 1 item").click();
    h.run_steps(2);
    assert!(h.state().migration.confirmed);
    h.get_by_label("Migrate Now").click();
    settle(&mut h, "the migration", |a| a.migration.phase == Phase::Finished);
    let sum = h.state().migration.summary.clone().unwrap();
    assert!(sum.ok && sum.done == 1);
    let calls = std::fs::read_to_string(home.join("calls")).unwrap();
    let lines: Vec<&str> = calls.lines().collect();
    assert_eq!(lines, ["migrate --from orbstack --json --dry-run", "migrate --from orbstack --json"]);
    h.run_steps(2);
    assert!(h.query_by_label_contains("Migration finished: 1 done").is_some());
}
