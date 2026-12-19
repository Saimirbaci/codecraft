//! Starting and stopping a daemon (a shell-script stand-in for `pi-daemon`).

#![cfg(unix)]

use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

use codecraft_picore::Daemon;
use codecraft_picore::daemon::{descriptor_line, find_daemon};

fn script(dir: &Path, body: &str) -> PathBuf {
    let p = dir.join("fake-pi-daemon");
    std::fs::write(&p, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&p, std::fs::Permissions::from_mode(0o755)).unwrap();
    p
}

#[test]
fn reads_the_descriptor_it_announces_and_stops_on_drop() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("stopped");
    let program = script(
        dir.path(),
        &format!(
            r#"d="$1"; echo '{{"port":4321,"token":"tok"}}' > "$d/connection-4321.json"
echo "starting" >&2
echo "Connection descriptor $d/connection-4321.json" >&2
trap 'touch {m}; rm -f "$d/connection-4321.json"; exit 0' INT
while :; do sleep 0.05; done"#,
            m = marker.display()
        ),
    );
    let data = dir.path().join("data");
    let mut d = Daemon::start_within(&program, &data, Duration::from_secs(10)).unwrap();
    assert_eq!(d.client().port(), 4321);
    assert!(d.alive());
    assert!(d.log().iter().any(|l| l == "starting"));
    assert_eq!(d.descriptor(), data.join("connection-4321.json"));
    d.shutdown(Duration::from_secs(5));
    assert!(!d.alive());
    assert!(marker.exists(), "SIGINT lets the daemon finish its runs");
    drop(d);
}

#[test]
fn a_silent_daemon_times_out_with_its_stderr() {
    let dir = tempfile::tempdir().unwrap();
    let program = script(dir.path(), "echo 'no provider configured' >&2; sleep 30");
    let started = std::time::Instant::now();
    let err = match Daemon::start_within(&program, &dir.path().join("data"), Duration::from_millis(500)) {
        Ok(_) => panic!("expected a timeout"),
        Err(e) => e.to_string(),
    };
    assert!(started.elapsed() < Duration::from_secs(10));
    assert!(err.contains("did not report a connection"), "{err}");
    assert!(err.contains("no provider configured"), "{err}");
}

#[test]
fn a_missing_program_is_a_spawn_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = Daemon::start_within(&dir.path().join("nope"), &dir.path().join("data"), Duration::from_secs(1));
    assert!(matches!(err, Err(codecraft_picore::PiCoreError::Spawn { .. })));
}

#[test]
fn explicit_path_must_exist_and_descriptor_lines_parse() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(find_daemon(Some(&dir.path().join("missing"))), None);
    let p = script(dir.path(), "true");
    assert_eq!(find_daemon(Some(&p)), Some(p));
    assert_eq!(descriptor_line("Connection descriptor /x/c-1.json"), Some(PathBuf::from("/x/c-1.json")));
    assert_eq!(descriptor_line("Connection descriptor "), None);
    assert_eq!(descriptor_line("other"), None);
}
