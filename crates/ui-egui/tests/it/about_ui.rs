//! The About window's update line: what it says for each state of the update check.

use egui_kittest::Harness;
use egui_kittest::kittest::Queryable;
use serde_json::json;

use codecraft_engine::app_update::LastCheck;
use codecraft_ui_egui::App;

fn harness(home: &std::path::Path) -> Harness<'static, App> {
    let home = home.to_path_buf();
    let mut h = Harness::builder().with_size(egui::vec2(1200.0, 800.0)).build_eframe(move |_| {
        let mut app = App::ephemeral(None);
        app.session.isolate_home(&home);
        app
    });
    h.run_steps(2);
    h
}

fn open_about(h: &mut Harness<'static, App>) {
    h.state_mut().session.execute("app.aboutRustRover", &json!(null)).unwrap();
    h.run_steps(3);
}

fn shows(h: &Harness<'static, App>, text: &str) -> bool {
    h.query_all_by_label_contains(text).next().is_some()
}

#[test]
fn about_says_when_an_update_is_available_and_offers_it() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = harness(tmp.path());
    h.state_mut().session.app_update.available = Some(codecraft_update::Manifest {
        format: 1,
        version: "9.9.9".into(),
        commit: "abcdef123456".into(),
        platform: codecraft_update::platform(),
        url: "https://github.com/Saimirbaci/codecraft/releases/download/v9.9.9/p.tar.gz".into(),
        sha256: "0".repeat(64),
        size: 1,
        min_launcher: String::new(),
        notes: String::new(),
    });
    open_about(&mut h);
    assert!(shows(&h, "9.9.9 is available"), "the new version is named");
    assert!(shows(&h, &format!("you have {}", env!("CARGO_PKG_VERSION"))));
    assert!(shows(&h, "What's new"));
    // An isolated session stands in for an installed app, so it can install in place.
    assert!(shows(&h, "Install Update"));
}

#[test]
fn about_says_why_a_check_failed_and_offers_to_try_again() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = harness(tmp.path());
    h.state_mut().session.app_update.last_check =
        Some(LastCheck { at: codecraft_selfupdate::now(), error: Some("network: no route to github.com".into()) });
    open_about(&mut h);
    assert!(shows(&h, "Couldn't check for updates"));
    assert!(shows(&h, "no route to github.com"), "the reason is shown");
    assert!(shows(&h, "Try Again"));
}

#[test]
fn about_says_up_to_date_after_a_successful_check() {
    let tmp = tempfile::tempdir().unwrap();
    let mut h = harness(tmp.path());
    h.state_mut().session.app_update.last_check = Some(LastCheck { at: codecraft_selfupdate::now(), error: None });
    open_about(&mut h);
    assert!(shows(&h, "Up to date (checked just now)"));
    assert!(shows(&h, "Check Again"));
    // Without a check yet, and not an installed app, it only offers the button (no network).
    h.state_mut().session.app_update.last_check = None;
    h.run_steps(2);
    assert!(shows(&h, "Check for Updates"));
    assert!(!h.state().session.app_update.busy, "a test session never checks on its own");
}
