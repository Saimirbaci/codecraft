//! `ccengine migrate`: move images, volumes, networks and containers from OrbStack, Docker
//! Desktop or any Docker Engine API socket to this engine, without touching the source's data.
//!
//! Safety rules (see `docs/engine-design.md`, "Migrating from OrbStack / Docker Desktop"):
//! - the source is only read, except for short-lived helper containers (never started, labelled
//!   `dev.codecraft.migrate`, volumes mounted read-only, removed afterwards) and, with
//!   `--stop-source`, stopping (never removing or restarting) containers that use a volume;
//! - `--dry-run` opens the source with a client that refuses anything but `GET`;
//! - a volume used by a running source container is never copied (it would be inconsistent);
//! - a non-empty target volume is never overwritten; only volumes this tool created are ever
//!   emptied (by removing and recreating them, when resuming an interrupted copy);
//! - every volume copy is verified (an order-independent manifest of both archives);
//! - migrated containers are created, never started, with restart policy `no`;
//! - the host must keep 5 GB free after the copy.

pub mod api;
pub mod container;
pub mod plan;
pub mod run;
pub mod state;
pub mod tarscan;

#[cfg(test)]
mod fake;
#[cfg(test)]
mod tests;

use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};
use std::time::Instant;

use codecraft_engine_proto::config::EngineConfig;
use codecraft_engine_proto::paths::EnginePaths;
use serde_json::{Value, json};

use self::api::{Api, Side};
use self::plan::{HostFacts, Inventory, gb, s};
use self::run::Runner;
use self::state::StateFile;

pub const USAGE: &str = "\
ccengine migrate --from <orbstack | desktop-linux | docker context | unix socket path> [options]
ccengine migrate --restore-restart-policies

Copies images, volumes, networks and containers from another Docker engine to this one. The
source is only read; migrated containers are created but not started.

  --from SRC            docker context name (read from ~/.docker/contexts, honours DOCKER_CONFIG)
                        or the path of a Docker API unix socket
  --dry-run             print the plan only (sends nothing but GET requests to the source)
  --only KIND           images | volumes | networks | containers
  --volume NAME         only this volume (repeatable)
  --project NAME        only this compose project: its containers, volumes, networks, images
                        (repeatable)
  --stop-source         stop (never remove) running source containers that use a volume to copy
  --json                JSON lines on stdout (plan, item, progress, warning, error, done)
  --restore-restart-policies
                        give migrated containers their original restart policies back (run this
                        after the source engine is stopped; nothing is started)

A rerun resumes: finished items are skipped, an interrupted volume copy is redone.
";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Image,
    Volume,
    Network,
    Container,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::Image => "image",
            Kind::Volume => "volume",
            Kind::Network => "network",
            Kind::Container => "container",
        }
    }

    fn parse(s: &str) -> Option<Self> {
        match s.trim_end_matches('s') {
            "image" => Some(Kind::Image),
            "volume" => Some(Kind::Volume),
            "network" => Some(Kind::Network),
            "container" => Some(Kind::Container),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Options {
    pub from: String,
    pub dry_run: bool,
    pub only: Option<Kind>,
    pub volumes: Vec<String>,
    pub projects: Vec<String>,
    pub stop_source: bool,
    pub json: bool,
    pub restore_restart_policies: bool,
}

pub fn parse_args(args: &[String]) -> Result<Options, String> {
    let mut o = Options::default();
    let mut it = args.iter();
    while let Some(a) = it.next() {
        let mut value = |flag: &str| it.next().cloned().ok_or_else(|| format!("{flag} needs a value"));
        let (flag, inline) = match a.split_once('=') {
            Some((f, v)) if f.starts_with("--") => (f, Some(v.to_string())),
            _ => (a.as_str(), None),
        };
        let mut val = |flag: &str| inline.clone().map_or_else(|| value(flag), Ok);
        match flag {
            "--from" => o.from = val("--from")?,
            "--dry-run" => o.dry_run = true,
            "--only" => {
                let v = val("--only")?;
                o.only = Some(Kind::parse(&v).ok_or_else(|| format!("--only: unknown kind {v:?}"))?);
            }
            "--volume" => o.volumes.push(val("--volume")?),
            "--project" => o.projects.push(val("--project")?),
            "--stop-source" => o.stop_source = true,
            "--json" => o.json = true,
            "--restore-restart-policies" => o.restore_restart_policies = true,
            other => return Err(format!("unknown option {other:?}")),
        }
    }
    if o.from.is_empty() && !o.restore_restart_policies {
        return Err("--from is required".into());
    }
    Ok(o)
}

/// Resolves `--from` to a unix socket path: a path (or `unix://` URL), or a docker context name
/// looked up read-only in `$DOCKER_CONFIG/contexts/meta/*/meta.json` (default `~/.docker`).
pub fn resolve_source(from: &str, docker_config: Option<&Path>) -> Result<PathBuf, String> {
    if let Some(p) = from.strip_prefix("unix://") {
        return Ok(PathBuf::from(p));
    }
    if from.contains('/') {
        return Ok(PathBuf::from(from));
    }
    let dir = docker_config
        .map(Path::to_path_buf)
        .or_else(|| std::env::var_os("DOCKER_CONFIG").filter(|v| !v.is_empty()).map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")))
        .ok_or("no home directory")?;
    let meta = dir.join("contexts").join("meta");
    if let Ok(entries) = fs::read_dir(&meta) {
        for e in entries.flatten() {
            let Ok(text) = fs::read(e.path().join("meta.json")) else { continue };
            let Ok(v) = serde_json::from_slice::<Value>(&text) else { continue };
            if s(&v, "Name") != from {
                continue;
            }
            let host = v.pointer("/Endpoints/docker/Host").and_then(Value::as_str).unwrap_or_default();
            return host
                .strip_prefix("unix://")
                .map(PathBuf::from)
                .ok_or_else(|| format!("docker context {from:?} points at {host:?}; only unix sockets are supported"));
        }
    }
    if from == "default" {
        return Ok(PathBuf::from("/var/run/docker.sock"));
    }
    Err(format!("no docker context named {from:?} in {}", meta.display()))
}

/// Output: JSON lines on stdout with `--json` (human text then goes to stderr), else text.
pub struct Out {
    json: bool,
    tty: bool,
    /// Tests capture events here instead of printing.
    pub captured: Option<Vec<Value>>,
}

impl Out {
    pub fn new(json: bool) -> Self {
        Self { json, tty: io::stderr().is_terminal(), captured: None }
    }

    #[cfg(test)]
    pub fn capture() -> Self {
        Self { json: true, tty: false, captured: Some(Vec::new()) }
    }

    fn emit(&mut self, v: Value) {
        if let Some(c) = &mut self.captured {
            c.push(v);
        } else if self.json {
            let mut o = io::stdout().lock();
            let _ = writeln!(o, "{v}");
            let _ = o.flush();
        }
    }

    pub fn human(&mut self, line: &str) {
        if self.captured.is_some() {
            return;
        }
        if self.json {
            eprintln!("{line}");
        } else {
            if self.tty {
                eprint!("\r\x1b[K");
            }
            println!("{line}");
        }
    }

    pub fn item(&mut self, kind: Kind, name: &str, status: &str, message: Option<String>, bytes: Option<u64>) {
        let mut v = json!({"event": "item", "kind": kind.as_str(), "name": name, "status": status});
        if let Some(m) = &message {
            v["message"] = json!(m);
        }
        if let Some(b) = bytes {
            v["bytes"] = json!(b);
        }
        self.emit(v);
        if status != "skipped" || !self.json {
            let tail = message.map(|m| format!(": {m}")).unwrap_or_default();
            self.human(&format!("{:<9} {:<8} {name}{tail}", kind.as_str(), status));
        }
    }

    pub fn progress(&mut self, kind: Kind, name: &str, bytes: u64, total: Option<u64>, rate: u64) {
        self.emit(json!({"event": "progress", "kind": kind.as_str(), "name": name, "bytes": bytes,
                         "total_bytes": total, "rate_bytes_per_sec": rate}));
        if self.captured.is_none() && !self.json {
            let of = total.map(|t| format!(" of ~{}", gb(t))).unwrap_or_default();
            let line = format!("  {name}: {}{of} at {:.0} MB/s", gb(bytes), rate as f64 / 1e6);
            if self.tty {
                eprint!("\r\x1b[K{line}");
            } else {
                eprintln!("{line}");
            }
        }
    }

    pub fn warning(&mut self, about: Option<(Kind, &str)>, message: &str) {
        let mut v = json!({"event": "warning", "message": message});
        if let Some((k, n)) = about {
            v["kind"] = json!(k.as_str());
            v["name"] = json!(n);
        }
        self.emit(v);
        let who = about.map(|(k, n)| format!("{} {n}: ", k.as_str())).unwrap_or_default();
        self.human(&format!("warning: {who}{message}"));
    }

    pub fn error(&mut self, about: Option<(Kind, &str)>, message: &str) {
        let mut v = json!({"event": "error", "message": message});
        if let Some((k, n)) = about {
            v["kind"] = json!(k.as_str());
            v["name"] = json!(n);
        }
        self.emit(v);
    }

    pub fn raw(&mut self, v: Value) {
        self.emit(v);
    }
}

/// Free bytes on the filesystem holding `path` (`df -Pk`).
pub fn free_bytes(path: &Path) -> Option<u64> {
    let mut p = path.to_path_buf();
    while !p.exists() {
        p = p.parent()?.to_path_buf();
    }
    let out = Command::new("df").arg("-Pk").arg(&p).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let avail: u64 = text.lines().nth(1)?.split_whitespace().nth(3)?.parse().ok()?;
    avail.checked_mul(1024)
}

/// What a migration ended with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Outcome {
    /// Everything planned succeeded or was skipped (or the dry run's plan is acceptable).
    Ok,
    /// The plan was refused (in use, disk) or some items failed.
    Failed,
}

/// Plans and (unless `--dry-run`) runs a migration between two API sockets. The source is
/// opened read-only for a dry run.
pub fn migrate(
    source_sock: &Path,
    target_sock: &Path,
    home: &Path,
    opts: &Options,
    facts: &HostFacts,
    shares: Vec<String>,
    out: &mut Out,
) -> Result<Outcome, String> {
    let t0 = Instant::now();
    let src =
        if opts.dry_run { Api::read_only(source_sock, Side::Source) } else { Api::new(source_sock, Side::Source) };
    let dst =
        if opts.dry_run { Api::read_only(target_sock, Side::Target) } else { Api::new(target_sock, Side::Target) };
    let source_key = source_sock.display().to_string();
    let mut state = StateFile::load(home, &source_key)?;

    let source = Inventory::load(&src)?;
    let target = Inventory::load(&dst)?;
    let (sid, tid) = (s(&source.info, "ID"), s(&target.info, "ID"));
    if !sid.is_empty() && sid == tid {
        return Err("the source and the target are the same engine".into());
    }
    let plan = plan::build(&src, &source, &target, opts, &state.state, facts)?;
    out.raw(plan.to_json(&source_sock.display().to_string(), &target_sock.display().to_string()));
    out.human(&format!(
        "plan: {} to copy, {} to create, {} skipped, {} blocked; ~{} to copy; host free {}",
        plan.items.iter().filter(|i| i.action == plan::Action::Copy).count(),
        plan.items.iter().filter(|i| i.action == plan::Action::Create).count(),
        plan.items.iter().filter(|i| i.action == plan::Action::Skip).count(),
        plan.items.iter().filter(|i| i.action == plan::Action::Blocked).count(),
        gb(plan.estimated_bytes),
        plan.host_free.map_or("unknown".into(), gb),
    ));
    if opts.dry_run || !out.json {
        for it in &plan.items {
            let reason = it.reason.as_deref().map(|r| format!(" ({r})")).unwrap_or_default();
            let size = it.size.map(|b| format!(" {}", gb(b))).unwrap_or_default();
            out.human(&format!("  {:<8} {:<9} {}{size}{reason}", it.action.as_str(), it.kind.as_str(), it.name));
        }
    }
    if let Some(r) = &plan.refusal {
        out.error(None, r);
        out.human(&format!("refused: {r}"));
        let skipped = plan.items.len() as u64;
        out.raw(json!({"event": "done", "ok": false, "done": 0, "skipped": skipped, "failed": 0, "bytes": 0,
                       "secs": t0.elapsed().as_secs_f64(), "stopped_source_containers": []}));
        return Ok(Outcome::Failed);
    }
    if opts.dry_run {
        out.raw(json!({"event": "done", "ok": true, "dry_run": true, "done": 0, "skipped": 0, "failed": 0, "bytes": 0,
                       "secs": t0.elapsed().as_secs_f64(), "stopped_source_containers": []}));
        return Ok(Outcome::Ok);
    }
    let mut runner = Runner::new(&src, &dst, &mut state, out, shares);
    let result = runner.run(&plan, &source);
    let totals = runner.totals;
    let stopped = std::mem::take(&mut runner.stopped);
    if let Err(e) = &result {
        out.error(None, e);
    }
    let ok = result.is_ok() && totals.failed == 0;
    out.raw(json!({"event": "done", "ok": ok, "done": totals.done, "skipped": totals.skipped, "failed": totals.failed,
                   "bytes": totals.bytes, "secs": t0.elapsed().as_secs_f64(), "stopped_source_containers": stopped,
                   "state_file": state.path().display().to_string()}));
    out.human(&format!(
        "{}: {} done, {} skipped, {} failed, {} copied in {:.0} s{}",
        if ok { "migration finished" } else { "migration finished with errors" },
        totals.done,
        totals.skipped,
        totals.failed,
        gb(totals.bytes),
        t0.elapsed().as_secs_f64(),
        if stopped.is_empty() { String::new() } else { format!("; stopped on the source: {}", stopped.join(", ")) },
    ));
    if ok {
        out.human(
            "containers were created but not started. Stop the source engine, then `ccengine migrate \
             --restore-restart-policies` and start them (`docker start …` / `docker compose up -d`).",
        );
    }
    Ok(if ok { Outcome::Ok } else { Outcome::Failed })
}

/// The `ccengine migrate` command.
pub fn cmd(paths: &EnginePaths, args: &[String]) -> ExitCode {
    if args.iter().any(|a| a == "--help" || a == "-h") {
        print!("{USAGE}");
        return ExitCode::SUCCESS;
    }
    let opts = match parse_args(args) {
        Ok(o) => o,
        Err(e) => {
            eprintln!("ccengine migrate: {e}\n\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    let mut out = Out::new(opts.json);
    match cmd_inner(paths, &opts, &mut out) {
        Ok(Outcome::Ok) => ExitCode::SUCCESS,
        Ok(Outcome::Failed) => ExitCode::FAILURE,
        Err(e) => {
            out.error(None, &e);
            eprintln!("ccengine migrate: {e}");
            ExitCode::FAILURE
        }
    }
}

fn cmd_inner(paths: &EnginePaths, opts: &Options, out: &mut Out) -> Result<Outcome, String> {
    crate::app::start_engine(paths)?;
    let target_sock = paths.docker_sock();
    if opts.restore_restart_policies {
        let n = run::restore_restart_policies(&Api::new(&target_sock, Side::Target), out)?;
        out.raw(json!({"event": "done", "ok": true, "restored": n}));
        out.human(&format!("restored the restart policy of {n} container(s)"));
        return Ok(Outcome::Ok);
    }
    let source_sock = resolve_source(&opts.from, None)?;
    let same = |a: &Path, b: &Path| match (fs::canonicalize(a), fs::canonicalize(b)) {
        (Ok(a), Ok(b)) => a == b,
        _ => a == b,
    };
    if same(&source_sock, &target_sock) {
        return Err("the source is this engine's own socket".into());
    }
    let config = EngineConfig::load(&paths.config_file()).unwrap_or_default();
    let mut shares = Vec::new();
    for sh in &config.shares {
        shares.push(sh.host_path.clone());
        shares.extend(sh.aliases.iter().cloned());
    }
    let facts = HostFacts {
        host_free: free_bytes(&paths.vm_dir()),
        guest_free: crate::app::guest_disk_free(paths),
        arch: plan::host_arch(),
    };
    migrate(&source_sock, &target_sock, paths.root(), opts, &facts, shares, out)
}
