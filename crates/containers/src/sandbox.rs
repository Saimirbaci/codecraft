//! Sandboxes for agents and the commands they run.
//!
//! Two strengths:
//!
//! - **Light**: the program runs on this machine under the OS sandbox: macOS Seatbelt
//!   (`sandbox-exec`, the mechanism Claude Code and Codex use) or Linux bubblewrap (`bwrap`). It
//!   may write only its working tree, temp folders and its own state, cannot read secrets
//!   (`~/.ssh`, cloud credentials, …), and optionally has no network. Instant, nothing to
//!   install on macOS.
//! - **Container**: a long-lived container (any Docker-API engine) with only the working tree
//!   mounted (at the same path), no network unless asked, limited memory, CPUs and processes,
//!   no privilege escalation. Commands run in it with `exec`.
//!
//! This module builds policies, Seatbelt profiles, `bwrap` arguments and container specs; the
//! engine runs them.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::api::CreateSpec;

/// Label on every sandbox container (its value is the sandbox name).
pub const LABEL: &str = "codecraft.sandbox";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Network {
    /// No network at all (Linux light sandboxes and containers keep loopback).
    Off,
    /// Only this machine (`localhost`, Unix sockets). Light sandboxes on macOS; elsewhere Off.
    Local,
    /// Unrestricted.
    #[default]
    Full,
}

impl Network {
    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "off" | "none" => Self::Off,
            "local" => Self::Local,
            "full" | "on" => Self::Full,
            _ => return None,
        })
    }
}

/// What a light sandbox allows.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Policy {
    /// Directories (or files) the program may write; everything else is read-only.
    pub writable: Vec<PathBuf>,
    /// Directories (or files) it may not even read.
    pub hidden: Vec<PathBuf>,
    pub network: Network,
}

/// Credentials and keys under the home directory that sandboxed programs must not read.
pub fn secret_paths(home: &Path) -> Vec<PathBuf> {
    [
        ".ssh",
        ".gnupg",
        ".aws",
        ".azure",
        ".kube",
        ".config/gcloud",
        ".config/gh",
        ".config/hub",
        ".docker/config.json",
        ".netrc",
        ".pypirc",
        ".npmrc",
        ".cargo/credentials.toml",
        ".cargo/credentials",
        ".git-credentials",
        ".terraform.d/credentials.tfrc.json",
        ".vault-token",
    ]
    .iter()
    .map(|p| home.join(p))
    .collect()
}

/// Where agent CLIs and the build tools they run keep state and caches (writable).
pub fn agent_state_paths(home: &Path) -> Vec<PathBuf> {
    [
        ".claude",
        ".claude.json",
        ".claude.json.backup",
        ".codex",
        ".grok",
        ".gemini",
        ".agy",
        ".antigravity",
        ".config/claude",
        ".cache",
        ".npm",
        ".bun",
        ".cargo/registry",
        ".cargo/git",
        ".rustup/tmp",
        ".rustup/downloads",
        "go/pkg",
        ".m2",
        ".gradle",
        "Library/Caches",
        "Library/Logs",
        "Library/Application Support/Claude",
        "Library/Application Support/claude-cli-nodejs",
        ".local/state",
        ".local/share/claude",
    ]
    .iter()
    .map(|p| home.join(p))
    .collect()
}

/// The temp folders of this machine (and `$TMPDIR`).
pub fn temp_paths() -> Vec<PathBuf> {
    let mut v = vec![PathBuf::from("/tmp"), PathBuf::from("/private/tmp"), PathBuf::from("/private/var/folders")];
    if let Some(t) = std::env::var_os("TMPDIR") {
        v.push(PathBuf::from(t));
    }
    v.push(PathBuf::from("/dev"));
    v
}

impl Policy {
    /// An agent working in `root`: writes there, in temp folders and its own state; no secrets.
    pub fn for_agent(root: &Path, home: &Path, network: Network) -> Self {
        let mut writable = vec![root.to_path_buf()];
        writable.extend(temp_paths());
        writable.extend(agent_state_paths(home));
        Self { writable, hidden: secret_paths(home), network }
    }

    /// A build or test command in `root`: writes there and in temp folders and build caches.
    pub fn for_command(root: &Path, home: &Path, network: Network) -> Self {
        let mut writable = vec![root.to_path_buf()];
        writable.extend(temp_paths());
        writable.extend(
            [".cache", ".npm", ".cargo/registry", ".cargo/git", "go/pkg", "Library/Caches"].iter().map(|p| home.join(p)),
        );
        Self { writable, hidden: secret_paths(home), network }
    }
}

/// A path as Seatbelt sees it: symlinks resolved (`/tmp` is `/private/tmp`), else as given.
fn real(p: &Path) -> PathBuf {
    std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
}

/// A Seatbelt string literal.
fn sb_str(p: &Path) -> String {
    let s = p.to_string_lossy();
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            c if c.is_control() => {}
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The Seatbelt (`sandbox-exec -p`) profile of a policy. Later rules win: everything is allowed,
/// then writing is denied, then the writable paths are allowed again, then secrets are hidden.
pub fn seatbelt_profile(policy: &Policy) -> String {
    let mut p = String::from("(version 1)\n(allow default)\n(deny file-write* (subpath \"/\"))\n");
    let mut paths: Vec<PathBuf> = policy.writable.iter().map(|w| real(w)).collect();
    // Terminals and `/dev/null` stay writable.
    paths.push(PathBuf::from("/dev"));
    paths.dedup();
    {
        p.push_str("(allow file-write*");
        for w in &paths {
            // A file (`~/.claude.json`) gets its siblings for atomic writes (`.claude.json.tmp…`).
            if w.is_file() || w.extension().is_some_and(|e| e == "json") {
                p.push_str(&format!(" (literal {})", sb_str(w)));
                let prefix = regex_escape(&w.to_string_lossy());
                p.push_str(&format!(" (regex #\"^{prefix}\\.\")"));
            } else {
                p.push_str(&format!(" (subpath {})", sb_str(w)));
            }
        }
        p.push_str(")\n");
    }
    let hidden: Vec<PathBuf> = policy.hidden.iter().map(|h| real(h)).collect();
    if !hidden.is_empty() {
        p.push_str("(deny file-read* file-write*");
        for h in &hidden {
            p.push_str(&format!(" (subpath {})", sb_str(h)));
        }
        p.push_str(")\n");
    }
    match policy.network {
        Network::Full => {}
        Network::Local => p.push_str(
            "(deny network*)\n(allow network* (remote ip \"localhost:*\") (remote unix-socket) (local ip \"localhost:*\"))\n",
        ),
        Network::Off => p.push_str("(deny network*)\n(allow network* (remote unix-socket))\n"),
    }
    p
}

/// Escape for a Seatbelt `#"…"` regex (POSIX ERE).
fn regex_escape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if "\\^$.|?*+()[]{}\"".contains(c) {
            out.push('\\');
        }
        if !c.is_control() {
            out.push(c);
        }
    }
    out
}

/// `bwrap` arguments (before `--` and the command) for a policy.
pub fn bwrap_args(policy: &Policy) -> Vec<String> {
    let mut a: Vec<String> = ["--ro-bind", "/", "/", "--dev", "/dev", "--proc", "/proc", "--die-with-parent"]
        .iter()
        .map(|s| (*s).to_string())
        .collect();
    for w in &policy.writable {
        let w = real(w);
        if w.exists() && !w.starts_with("/dev") && !w.starts_with("/proc") {
            let s = w.to_string_lossy().into_owned();
            a.extend(["--bind".into(), s.clone(), s]);
        }
    }
    for h in &policy.hidden {
        let h = real(h);
        if h.is_dir() {
            a.extend(["--tmpfs".into(), h.to_string_lossy().into_owned()]);
        } else if h.exists() {
            a.extend(["--ro-bind".into(), "/dev/null".into(), h.to_string_lossy().into_owned()]);
        }
    }
    if policy.network != Network::Full {
        a.push("--unshare-net".into());
    }
    a
}

/// How this machine sandboxes light: the program and its arguments before the command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Light {
    Seatbelt(PathBuf),
    Bubblewrap(PathBuf),
}

impl Light {
    /// The sandbox available here, if any.
    pub fn detect() -> Option<Self> {
        if cfg!(target_os = "macos") {
            let p = PathBuf::from("/usr/bin/sandbox-exec");
            return p.is_file().then_some(Self::Seatbelt(p));
        }
        if cfg!(target_os = "linux") {
            let path = std::env::var_os("PATH").unwrap_or_default();
            return std::env::split_paths(&path)
                .map(|d| d.join("bwrap"))
                .find(|p| p.is_file())
                .map(Self::Bubblewrap);
        }
        None
    }

    /// `(program, args)` that run `command…` under `policy`.
    pub fn wrap(&self, policy: &Policy) -> (PathBuf, Vec<String>) {
        match self {
            Self::Seatbelt(p) => (p.clone(), vec!["-p".into(), seatbelt_profile(policy), "--".into()]),
            Self::Bubblewrap(p) => {
                let mut a = bwrap_args(policy);
                a.push("--".into());
                (p.clone(), a)
            }
        }
    }

    pub fn name(&self) -> &'static str {
        match self {
            Self::Seatbelt(_) => "macOS Seatbelt",
            Self::Bubblewrap(_) => "bubblewrap",
        }
    }
}

/// An image that can build the project in `root` (its marker files decide).
pub fn image_for(root: &Path) -> &'static str {
    let has = |f: &str| root.join(f).exists();
    if has("Cargo.toml") {
        "rust:1-slim"
    } else if has("package.json") {
        "node:22-slim"
    } else if has("pyproject.toml") || has("requirements.txt") || has("setup.py") {
        "python:3.12-slim"
    } else if has("go.mod") {
        "golang:1"
    } else if has("pom.xml") || has("build.gradle") || has("build.gradle.kts") {
        "eclipse-temurin:21"
    } else {
        "debian:stable-slim"
    }
}

/// Resources and network of a container sandbox.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Limits {
    /// Bytes.
    pub memory: u64,
    /// CPUs × 1000 (1500 = one and a half).
    pub millicpus: u64,
    pub pids: i64,
    pub network: Network,
}

impl Default for Limits {
    fn default() -> Self {
        Self { memory: 4 << 30, millicpus: 2000, pids: 2048, network: Network::Off }
    }
}

/// The container of a sandbox: the tree mounted at the same path, idle until commands are run in
/// it. `user`: `uid:gid` so files written on a native Linux engine belong to the user.
pub fn container_spec(name: &str, image: &str, root: &Path, limits: &Limits, user: Option<String>) -> CreateSpec {
    let path = root.to_string_lossy().into_owned();
    CreateSpec {
        name: Some(format!("codecraft-sandbox-{name}")),
        image: image.to_string(),
        cmd: vec!["sleep".into(), "infinity".into()],
        env: vec!["CODECRAFT_SANDBOX=1".into(), format!("HOME={}", if user.is_some() { "/tmp" } else { "/root" })],
        working_dir: Some(path.clone()),
        user,
        binds: vec![format!("{path}:{path}")],
        labels: vec![(LABEL.into(), name.into())],
        memory: limits.memory,
        nano_cpus: limits.millicpus.saturating_mul(1_000_000),
        pids_limit: limits.pids,
        network: Some(match limits.network {
            Network::Full => "bridge".into(),
            Network::Off | Network::Local => "none".into(),
        }),
        no_new_privileges: true,
        ..CreateSpec::default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn profiles_deny_writes_then_allow_the_tree_and_hide_secrets() {
        let home = Path::new("/Users/me");
        let policy = Policy::for_agent(Path::new("/w/proj"), home, Network::Local);
        let p = seatbelt_profile(&policy);
        let deny = p.find("(deny file-write* (subpath \"/\"))").unwrap();
        let allow = p.find("(subpath \"/w/proj\")").unwrap();
        let hide = p.find("(subpath \"/Users/me/.ssh\")").unwrap();
        assert!(deny < allow && allow < hide, "later rules win:\n{p}");
        assert!(p.contains("(literal \"/Users/me/.claude.json\")"), "{p}");
        assert!(p.contains("(regex #\"^/Users/me/\\.claude\\.json\\.\")"), "{p}");
        assert!(p.contains("(deny network*)") && p.contains("localhost"));
        assert!(!seatbelt_profile(&Policy { network: Network::Full, ..policy.clone() }).contains("network"));
        let odd = Policy { writable: vec![PathBuf::from("/a\"b\\c\nd")], ..Policy::default() };
        assert!(seatbelt_profile(&odd).contains("(subpath \"/a\\\"b\\\\cd\")"), "quotes cannot end the string");
    }

    #[test]
    fn bwrap_binds_the_tree_and_masks_secrets() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("proj");
        let ssh = dir.path().join(".ssh");
        let netrc = dir.path().join(".netrc");
        std::fs::create_dir_all(&root).unwrap();
        std::fs::create_dir_all(&ssh).unwrap();
        std::fs::write(&netrc, "x").unwrap();
        let policy = Policy { writable: vec![root.clone()], hidden: vec![ssh.clone(), netrc.clone(), dir.path().join("none")], network: Network::Off };
        let a = bwrap_args(&policy).join(" ");
        let real = |p: &Path| std::fs::canonicalize(p).unwrap().display().to_string();
        assert!(a.starts_with("--ro-bind / / --dev /dev"), "{a}");
        assert!(a.contains(&format!("--bind {r} {r}", r = real(&root))), "{a}");
        assert!(a.contains(&format!("--tmpfs {}", real(&ssh))), "{a}");
        assert!(a.contains(&format!("--ro-bind /dev/null {}", real(&netrc))), "{a}");
        assert!(a.ends_with("--unshare-net"));
        assert!(!a.contains("none"), "missing paths are skipped");
    }

    #[test]
    fn images_and_container_specs() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(image_for(dir.path()), "debian:stable-slim");
        std::fs::write(dir.path().join("package.json"), "{}").unwrap();
        assert_eq!(image_for(dir.path()), "node:22-slim");
        std::fs::write(dir.path().join("Cargo.toml"), "").unwrap();
        assert_eq!(image_for(dir.path()), "rust:1-slim");

        let spec = container_spec("job7", "rust:1-slim", Path::new("/w/proj"), &Limits::default(), None);
        let b = spec.body();
        assert_eq!(b["HostConfig"]["Binds"][0], "/w/proj:/w/proj");
        assert_eq!(b["HostConfig"]["NetworkMode"], "none");
        assert_eq!(b["HostConfig"]["SecurityOpt"][0], "no-new-privileges");
        assert_eq!(b["HostConfig"]["NanoCpus"], 2_000_000_000u64);
        assert_eq!(b["WorkingDir"], "/w/proj");
        assert_eq!(b["Labels"][LABEL], "job7");
        let open = Limits { network: Network::Full, ..Limits::default() };
        let spec = container_spec("x", "alpine", Path::new("/p"), &open, Some("1000:1000".into()));
        assert_eq!(spec.body()["HostConfig"]["NetworkMode"], "bridge");
        assert_eq!(spec.body()["User"], "1000:1000");
        assert_eq!(Network::parse("none"), Some(Network::Off));
    }
}
