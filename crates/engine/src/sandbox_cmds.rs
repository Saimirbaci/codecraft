//! `sandbox.*`: container sandboxes and the light (OS) sandbox, for agents and people.

use std::path::PathBuf;
use std::time::Duration;

use serde_json::{Value, json};

use codecraft_containers::sandbox::{self as policy, Light, Limits, Network};

use crate::commands::{CmdResult, CommandError, CommandSpec, Context, always, spec};
use crate::params::{opt_path, opt_str, req_str};
use crate::sandbox::{self, LIGHT};
use crate::Session;

fn failed(e: impl ToString) -> CommandError {
    CommandError::Failed(e.to_string())
}

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "sandbox.create",
            "Sandbox: Create",
            None,
            "{name?: string, image?: string (default: from the project, e.g. rust:1-slim), root?: path (default: the \
             project), network?: \"off\"|\"full\" (default off), memoryMb?: number (default 4096), cpus?: number \
             (default 2)} — a container on the selected engine with only `root` mounted (same path), capped \
             resources and no privilege escalation; created in the background → {sandbox, image, root}",
            Context::Global,
            always,
            create,
        ),
        spec(
            "sandbox.list",
            "Sandbox: List",
            None,
            "{} — container sandboxes (also ones left from earlier sessions), the light sandbox of this machine and \
             recent runs → {sandboxes, light, runs}",
            Context::Global,
            always,
            list,
        ),
        spec(
            "sandbox.exec",
            "Sandbox: Run Command",
            None,
            "{command: string (a shell command line), sandbox?: string (a container sandbox, or \"light\": this \
             machine under the OS sandbox; default light), timeoutSeconds?: number (default 600), root?: path and \
             network?: \"off\"|\"local\"|\"full\" (light only; default the project, off)} — runs in the background → \
             {run}; poll sandbox.output",
            Context::Global,
            always,
            exec,
        ),
        spec(
            "sandbox.output",
            "Sandbox: Run Output",
            None,
            "{run: number} → {id, sandbox, command, done, exitCode, stdout, stderr, truncated, error, seconds}",
            Context::Global,
            always,
            output,
        ),
        spec(
            "sandbox.terminal",
            "Sandbox: Open Terminal",
            None,
            "{sandbox?: string (default light)} — a Terminal tab inside the sandbox (a shell in the container, or \
             your shell under the OS sandbox in the project) → {tab}",
            Context::Global,
            always,
            terminal,
        ),
        spec(
            "sandbox.remove",
            "Sandbox: Remove",
            None,
            "{sandbox: string} — stop and delete a container sandbox (the mounted tree is kept)",
            Context::Global,
            always,
            remove,
        ),
    ]
}

fn project_root(s: &Session, p: &Value) -> Result<PathBuf, CommandError> {
    match opt_path(p, "root") {
        Some(r) if r.is_dir() => Ok(r),
        Some(r) => Err(CommandError::BadParams(format!("{} is not a directory", r.display()))),
        None => s.project_root().ok_or_else(|| failed("no project is open (give `root`)")),
    }
}

fn network(p: &Value, default: Network) -> Result<Network, CommandError> {
    match opt_str(p, "network") {
        None => Ok(default),
        Some(n) => Network::parse(n).ok_or_else(|| CommandError::BadParams(format!("unknown network {n:?}"))),
    }
}

fn number(p: &Value, key: &str) -> Result<Option<f64>, CommandError> {
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(v) => v
            .as_f64()
            .filter(|n| n.is_finite() && *n > 0.0)
            .map(Some)
            .ok_or_else(|| CommandError::BadParams(format!("`{key}` must be a positive number"))),
    }
}

/// A free default name from the tree's folder name.
fn default_name(s: &Session, root: &std::path::Path) -> String {
    let base: String = root
        .file_name()
        .map(|n| n.to_string_lossy().chars().filter(|c| c.is_ascii_alphanumeric() || *c == '-').take(24).collect())
        .filter(|n: &String| !n.is_empty())
        .unwrap_or_else(|| "sandbox".into());
    (1..).map(|i| format!("{base}-{i}")).find(|n| s.sandbox.get(n).is_none()).unwrap_or(base)
}

fn create(s: &mut Session, p: &Value) -> CmdResult {
    let root = project_root(s, p)?;
    let name = match opt_str(p, "name") {
        Some(n) if sandbox::valid_name(n) => n.to_string(),
        Some(n) => return Err(CommandError::BadParams(format!("bad sandbox name {n:?} (letters, digits, - and _)"))),
        None => default_name(s, &root),
    };
    let image = opt_str(p, "image").map(str::trim).filter(|i| !i.is_empty()).map(str::to_string);
    if image.as_deref().is_some_and(|i| i.starts_with('-') || i.contains(char::is_whitespace)) {
        return Err(CommandError::BadParams("bad image name".into()));
    }
    let image = image.unwrap_or_else(|| policy::image_for(&root).to_string());
    let mut limits = Limits { network: network(p, Network::Off)?, ..Limits::default() };
    if let Some(mb) = number(p, "memoryMb")? {
        limits.memory = (mb.min(1024.0 * 1024.0) * 1024.0 * 1024.0) as u64;
    }
    if let Some(c) = number(p, "cpus")? {
        limits.millicpus = (c.min(1024.0) * 1000.0) as u64;
    }
    sandbox::create(s, name.clone(), image.clone(), root.clone(), limits).map_err(failed)?;
    Ok(json!({ "sandbox": name, "image": image, "root": root }))
}

fn list(s: &mut Session, _: &Value) -> CmdResult {
    sandbox::discover(s);
    let runs: Vec<Value> = s
        .sandbox
        .runs
        .iter()
        .map(|r| json!({ "run": r.id, "sandbox": r.sandbox, "command": r.command, "done": r.done, "exitCode": r.exit_code }))
        .collect();
    Ok(json!({
        "sandboxes": s.sandbox.sandboxes,
        "light": Light::detect().map(|l| l.name()),
        "runs": runs,
    }))
}

fn exec(s: &mut Session, p: &Value) -> CmdResult {
    let command = req_str(p, "command")?.trim();
    if command.is_empty() {
        return Err(CommandError::BadParams("`command` is empty".into()));
    }
    let name = opt_str(p, "sandbox").unwrap_or(LIGHT);
    let secs = number(p, "timeoutSeconds")?.map(|n| n.min(sandbox::MAX_TIMEOUT.as_secs_f64()));
    let timeout = secs.map(Duration::from_secs_f64).unwrap_or(sandbox::DEFAULT_TIMEOUT);
    let root = if name == LIGHT { project_root(s, p)? } else { PathBuf::new() };
    let net = network(p, Network::Off)?;
    let run = sandbox::exec(s, name, command, timeout, root, net).map_err(failed)?;
    Ok(json!({ "run": run }))
}

fn output(s: &mut Session, p: &Value) -> CmdResult {
    let id = p.get("run").and_then(Value::as_u64).ok_or_else(|| CommandError::BadParams("`run` must be a run id".into()))?;
    let r = s.sandbox.run(id).ok_or_else(|| CommandError::BadParams(format!("no run {id}")))?;
    serde_json::to_value(r).map_err(failed)
}

fn terminal(s: &mut Session, p: &Value) -> CmdResult {
    let name = opt_str(p, "sandbox").unwrap_or(LIGHT);
    if name == LIGHT {
        let light = Light::detect().ok_or_else(|| failed("no OS sandbox on this machine"))?;
        let root = project_root(s, p)?;
        let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
        let (program, mut args) = light.wrap(&codecraft_containers::sandbox::Policy::for_command(&root, &home, Network::Full));
        let shell = std::env::var("SHELL").ok().filter(|s| !s.is_empty()).unwrap_or_else(|| "/bin/sh".into());
        args.extend([shell, "-l".into()]);
        let tab = crate::terminal::open_command(s, "Sandbox", &program.display().to_string(), &args, Some(root))?;
        return Ok(json!({ "tab": tab }));
    }
    let b = s.sandbox.get(name).ok_or_else(|| CommandError::BadParams(format!("no sandbox {name}")))?;
    let container = b.container.clone().ok_or_else(|| failed(format!("sandbox {name} is not running")))?;
    let docker = s.docker.program_path();
    if !docker.is_file() {
        return Err(failed("a terminal in a container needs the docker CLI (the CodeCraft engine installs one)"));
    }
    let mut args = s.docker.base_args();
    args.extend(["exec".into(), "-it".into(), container, "sh".into(), "-c".into(), crate::docker::devcontainer::SHELL_SCRIPT.into()]);
    let tab = crate::terminal::open_command(s, &format!("Sandbox {name}"), &docker.display().to_string(), &args, None)?;
    Ok(json!({ "tab": tab }))
}

fn remove(s: &mut Session, p: &Value) -> CmdResult {
    let name = req_str(p, "sandbox")?;
    sandbox::remove(s, name).map_err(failed)?;
    Ok(Value::Null)
}
