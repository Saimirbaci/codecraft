//! The light sandbox for real: Seatbelt on macOS, bubblewrap on Linux (skipped when neither exists).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::Command;

use codecraft_containers::sandbox::{Light, Network, Policy};

fn run(light: &Light, policy: &Policy, script: &str) -> (bool, String) {
    let (program, mut args) = light.wrap(policy);
    args.extend(["/bin/sh".into(), "-c".into(), script.into()]);
    let out = Command::new(program).args(args).output().unwrap();
    (out.status.success(), format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr)))
}

#[test]
fn writes_stay_in_the_tree_and_secrets_stay_hidden() {
    let Some(light) = Light::detect() else { return };
    let dir = tempfile::tempdir().unwrap();
    let base = std::fs::canonicalize(dir.path()).unwrap();
    let root = base.join("proj");
    let home = base.join("home");
    let outside = base.join("outside");
    std::fs::create_dir_all(&root).unwrap();
    std::fs::create_dir_all(home.join(".ssh")).unwrap();
    std::fs::write(home.join(".ssh/id_ed25519"), "secret").unwrap();
    std::fs::create_dir_all(&outside).unwrap();
    // The temp dir itself is writable in agent policies, so only the tree, not its parent.
    let policy = Policy { writable: vec![root.clone()], hidden: vec![home.join(".ssh")], network: Network::Off };

    let q = |p: &Path| p.display().to_string();
    let (ok, out) = run(&light, &policy, &format!("echo hi > '{}/made' && cat '{}/made'", q(&root), q(&root)));
    assert!(ok && out.contains("hi"), "{} could not write the tree: {out}", light.name());
    let (ok, _) = run(&light, &policy, &format!("echo x > '{}/escaped'", q(&outside)));
    assert!(!ok && !outside.join("escaped").exists(), "writes outside the tree are refused");
    let (ok, out) = run(&light, &policy, &format!("cat '{}/.ssh/id_ed25519'", q(&home)));
    assert!(!ok || !out.contains("secret"), "secrets are hidden: {out}");
    let (ok, _) = run(&light, &policy, "echo fine > /dev/null");
    assert!(ok, "/dev/null stays usable");
}

/// Opt-in (`CODECRAFT_LIVE_AGENT=1`): the installed agent CLIs start under the agent policy.
#[test]
fn agent_clis_start_inside_the_agent_policy() {
    if std::env::var_os("CODECRAFT_LIVE_AGENT").is_none() {
        return;
    }
    let Some(light) = Light::detect() else { return };
    let home = std::path::PathBuf::from(std::env::var_os("HOME").unwrap());
    let dir = tempfile::tempdir().unwrap();
    let policy = Policy::for_agent(dir.path(), &home, Network::Full);
    for cli in ["claude", "codex", "grok"] {
        let Ok(path) = Command::new("/bin/sh").args(["-lc", &format!("command -v {cli}")]).output() else { continue };
        let path = String::from_utf8_lossy(&path.stdout).trim().to_string();
        if path.is_empty() {
            continue;
        }
        let (ok, out) = run(&light, &policy, &format!("'{path}' --version"));
        eprintln!("{cli}: ok={ok} {}", out.trim());
        assert!(ok, "{cli} --version failed in the sandbox: {out}");
    }
}
