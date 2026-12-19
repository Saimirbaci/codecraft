//! PI Core commands: start runs, decide gated actions, control runs, edit gate scopes, annotate
//! and export. A CodeCraft extension (RustRover has no equivalent). See [`crate::picore`].

use codecraft_picore::{Decision, GateMode, Policy, scope::ACTION_KINDS};
use serde_json::{Value, json};

use crate::commands::{CmdResult, CommandSpec, Context, always, spec};
use crate::params::{bool_or, opt_path, opt_str, req_str};
use crate::picore::{self, GatePreset, StartRequest};
use crate::{CommandError, Session};

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "picore.start",
            "Start PI Core Run",
            None,
            "{prompt: string, workspace?: path (default: the project), provider?: \"mock\"|\"anthropic\"|\"openai\"|\
             \"openrouter\"|\"ollama\"|\"spark\", model?: string, worktree?: bool, plan?: bool, \
             gates?: \"everything\"|\"tools\"|\"none\"} → {run} — defaults come from picore.settings",
            Context::Global,
            always,
            start,
        ),
        spec(
            "picore.runs",
            "PI Core Runs",
            None,
            "→ {runs: [summary], selected, daemon}",
            Context::Global,
            always,
            |s, _| {
                Ok(json!({
                    "runs": s.picore.runs.iter().map(picore::PiRun::summary).collect::<Vec<_>>(),
                    "selected": s.picore.selected,
                    "daemon": daemon_json(&s.picore.daemon_status),
                }))
            },
        ),
        spec(
            "picore.run",
            "PI Core Run Details",
            None,
            "{run?: int, events?: int (last N timeline rows, default 50)} → summary + {timeline: [{id, kind, summary}]}",
            Context::Global,
            always,
            run_detail,
        ),
        spec("picore.select", "Select PI Core Run", None, "{run: int}", Context::Global, always, |s, p| {
            let key = run_key(s, p)?;
            s.picore.selected = Some(key);
            Ok(Value::Null)
        }),
        spec(
            "picore.decide",
            "Decide PI Core Action",
            None,
            "{run?: int, decision: \"proceed\"|\"modify\"|\"reject\"|\"abort\", payload?: any (modify: replacement \
             tool input, full LLM request {messages, tools, model, system?}, or text), feedback?: string (reject), \
             action?: string (default: the parked action)} → {action}",
            Context::Global,
            has_pending,
            decide,
        ),
        spec("picore.pause", "Pause PI Core Run", None, "{run?: int}", Context::Global, has_live_run, |s, p| {
            control(s, p, "pause")
        }),
        spec("picore.resume", "Resume PI Core Run", None, "{run?: int}", Context::Global, has_live_run, |s, p| {
            control(s, p, "resume")
        }),
        spec(
            "picore.step",
            "Step PI Core Run",
            None,
            "{run?: int} — release exactly one parked action and stay paused",
            Context::Global,
            has_live_run,
            |s, p| control(s, p, "step"),
        ),
        spec("picore.stop", "Stop PI Core Run", None, "{run?: int}", Context::Global, has_live_run, |s, p| {
            control(s, p, "stop")
        }),
        spec(
            "picore.setGateMode",
            "Set PI Core Gate Mode",
            None,
            "{run?: int, mode: \"manual\"|\"auto\"} → {scope}",
            Context::Global,
            has_live_run,
            |s, p| {
                let mode = match req_str(p, "mode")? {
                    "manual" => GateMode::Manual,
                    "auto" => GateMode::Auto,
                    m => return Err(CommandError::BadParams(format!("mode must be manual or auto, not {m:?}"))),
                };
                let key = run_key(s, p)?;
                scope_result(picore::update_scope(s, key, |sc| sc.mode = mode))
            },
        ),
        spec(
            "picore.setGatePolicy",
            "Set PI Core Gate Policy",
            None,
            "{run?: int, kind: \"llm_call\"|\"tool_call\"|\"steering\"|\"compaction\"|\"submit\"|\"child_spawn\", \
             policy: \"block\"|\"auto\"} → {scope} — for tool_call this is the default for tools no rule names",
            Context::Global,
            has_live_run,
            |s, p| {
                let kind = req_str(p, "kind")?.to_string();
                if !ACTION_KINDS.contains(&kind.as_str()) {
                    return Err(CommandError::BadParams(format!("unknown action kind {kind:?}")));
                }
                let policy = policy(p)?;
                let key = run_key(s, p)?;
                scope_result(picore::update_scope(s, key, |sc| sc.set_kind(&kind, policy)))
            },
        ),
        spec(
            "picore.setToolRule",
            "Set PI Core Tool Rule",
            None,
            "{run?: int, pattern: string (tool name, or prefix ending in * such as mcp__*), \
             policy?: \"block\"|\"auto\"|\"remove\"} → {scope} — exact names beat the longest matching prefix",
            Context::Global,
            has_live_run,
            |s, p| {
                let pattern = req_str(p, "pattern")?.trim().to_string();
                if pattern.is_empty() || pattern == "*" {
                    return Err(CommandError::BadParams(
                        "the pattern is empty (use setGatePolicy for all tools)".into(),
                    ));
                }
                let key = run_key(s, p)?;
                if opt_str(p, "policy") == Some("remove") {
                    return scope_result(picore::update_scope(s, key, |sc| {
                        sc.remove_tool_rule(&pattern);
                    }));
                }
                let policy = policy(p)?;
                scope_result(picore::update_scope(s, key, |sc| sc.set_tool_rule(&pattern, policy)))
            },
        ),
        spec(
            "picore.annotate",
            "Annotate PI Core Event",
            None,
            "{run?: int, event: string, labels?: [string], note?: string}",
            Context::Global,
            has_started_run,
            |s, p| {
                let key = run_key(s, p)?;
                let event = req_str(p, "event")?.to_string();
                let labels: Vec<String> = p
                    .get("labels")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(Value::as_str)
                            .map(str::trim)
                            .filter(|l| !l.is_empty())
                            .map(str::to_string)
                            .collect()
                    })
                    .unwrap_or_default();
                let note = opt_str(p, "note").unwrap_or_default().to_string();
                if labels.is_empty() && note.trim().is_empty() {
                    return Err(CommandError::BadParams("give labels or a note".into()));
                }
                picore::annotate(s, key, event, labels, note).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "picore.export",
            "Export PI Core Run",
            None,
            "{run?: int, path?: path} — write the annotated journal (JSONL) to `path`, or keep it for picore.run \
             (`exported`)",
            Context::Global,
            has_started_run,
            |s, p| {
                let key = run_key(s, p)?;
                picore::export(s, key, opt_path(p, "path")).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "picore.close",
            "Close PI Core Run",
            None,
            "{run?: int} — forget a finished run",
            Context::Global,
            always,
            |s, p| {
                let key = run_key(s, p)?;
                picore::close(s, key).map_err(CommandError::Failed)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "picore.settings",
            "PI Core Settings",
            None,
            "{daemon?: path|\"\" (pi-daemon binary; \"\" = search), provider?: string, model?: string, \
             gates?: \"everything\"|\"tools\"|\"none\"} → the settings (saved)",
            Context::Global,
            always,
            settings,
        ),
        spec(
            "picore.stopDaemon",
            "Stop PI Core Daemon",
            None,
            "— stops every run; their journals stay in PI Core's data directory",
            Context::Global,
            always,
            |s, _| {
                s.picore.stop_daemon();
                Ok(Value::Null)
            },
        ),
    ]
}

fn daemon_json(status: &picore::DaemonStatus) -> Value {
    match status {
        picore::DaemonStatus::Stopped => json!({"status": "stopped"}),
        picore::DaemonStatus::Running { pid, port } => json!({"status": "running", "pid": pid, "port": port}),
        picore::DaemonStatus::Failed(e) => json!({"status": "failed", "error": e}),
    }
}

/// The `run` param, or the selected run.
fn run_key(s: &Session, p: &Value) -> Result<u64, CommandError> {
    let key = match p.get("run") {
        Some(v) => v.as_u64().ok_or_else(|| CommandError::BadParams("run must be a number".into()))?,
        None => s.picore.selected.ok_or_else(|| CommandError::Failed("no PI Core run is selected".into()))?,
    };
    if s.picore.run(key).is_none() {
        return Err(CommandError::Failed(format!("no PI Core run {key}")));
    }
    Ok(key)
}

fn policy(p: &Value) -> Result<Policy, CommandError> {
    let v = req_str(p, "policy")?;
    Policy::parse(v).ok_or_else(|| CommandError::BadParams(format!("policy must be block or auto, not {v:?}")))
}

fn scope_result(r: Result<codecraft_picore::GateScope, String>) -> CmdResult {
    let scope = r.map_err(CommandError::Failed)?;
    Ok(json!({ "scope": scope }))
}

fn has_live_run(s: &Session) -> Result<(), String> {
    match s.picore.selected_run() {
        Some(r) if r.run_id.is_some() && !r.finished() => Ok(()),
        _ => Err("no running PI Core run is selected".into()),
    }
}

fn has_started_run(s: &Session) -> Result<(), String> {
    match s.picore.selected_run() {
        Some(r) if r.run_id.is_some() => Ok(()),
        _ => Err("no PI Core run is selected".into()),
    }
}

fn has_pending(s: &Session) -> Result<(), String> {
    match s.picore.selected_run().and_then(|r| r.snapshot.as_ref()) {
        Some(snap) if snap.pending.is_some() => Ok(()),
        _ => Err("no PI Core action is waiting for a decision".into()),
    }
}

fn start(s: &mut Session, p: &Value) -> CmdResult {
    s.picore.ensure_loaded();
    let prompt = req_str(p, "prompt")?.to_string();
    let workspace = opt_path(p, "workspace")
        .or_else(|| s.project_root())
        .ok_or_else(|| CommandError::BadParams("no workspace: open a project or pass workspace".into()))?;
    let defaults = s.picore.settings.clone();
    let gates = match opt_str(p, "gates") {
        Some(g) => {
            GatePreset::parse(g).ok_or_else(|| CommandError::BadParams(format!("unknown gates preset {g:?}")))?
        }
        None => defaults.gates,
    };
    let req = StartRequest {
        prompt,
        workspace,
        provider: opt_str(p, "provider").map(str::to_string).unwrap_or(defaults.provider),
        model: opt_str(p, "model").map(str::to_string).or(defaults.model),
        worktree: bool_or(p, "worktree", false),
        plan: bool_or(p, "plan", false),
        gates,
    };
    let key = picore::start(s, req).map_err(CommandError::Failed)?;
    s.ws.layout.show(codecraft_workspace::ToolWindowId::PiCore);
    Ok(json!({ "run": key }))
}

fn run_detail(s: &mut Session, p: &Value) -> CmdResult {
    let key = run_key(s, p)?;
    let n = p.get("events").and_then(Value::as_u64).unwrap_or(50).min(10_000) as usize;
    let run = s.picore.run(key).ok_or_else(|| CommandError::Failed(format!("no PI Core run {key}")))?;
    let mut v = run.summary();
    let timeline: Vec<Value> = run
        .snapshot
        .as_ref()
        .map(|snap| {
            let skip = snap.events.len().saturating_sub(n);
            snap.events
                .iter()
                .skip(skip)
                .map(|e| json!({"id": e.id, "kind": e.sub_kind(), "summary": e.summary()}))
                .collect()
        })
        .unwrap_or_default();
    v["timeline"] = json!(timeline);
    v["exported"] = json!(run.exported);
    Ok(v)
}

fn decide(s: &mut Session, p: &Value) -> CmdResult {
    let key = run_key(s, p)?;
    let decision = match req_str(p, "decision")? {
        "proceed" => Decision::Proceed,
        "modify" => Decision::Modify(p.get("payload").cloned().unwrap_or(Value::Null)),
        "reject" => Decision::Reject(opt_str(p, "feedback").map(str::to_string).filter(|f| !f.trim().is_empty())),
        "abort" => Decision::Abort,
        d => return Err(CommandError::BadParams(format!("unknown decision {d:?}"))),
    };
    let action =
        picore::decide(s, key, opt_str(p, "action").map(str::to_string), decision).map_err(CommandError::Failed)?;
    Ok(json!({ "action": action }))
}

fn control(s: &mut Session, p: &Value, command: &'static str) -> CmdResult {
    let key = run_key(s, p)?;
    picore::control(s, key, command).map_err(CommandError::Failed)?;
    Ok(Value::Null)
}

fn settings(s: &mut Session, p: &Value) -> CmdResult {
    s.picore.ensure_loaded();
    let mut next = s.picore.settings.clone();
    if let Some(d) = opt_str(p, "daemon") {
        next.daemon = (!d.trim().is_empty()).then(|| std::path::PathBuf::from(d.trim()));
    }
    if let Some(provider) = opt_str(p, "provider") {
        if !codecraft_picore::client::PROVIDERS.contains(&provider) {
            return Err(CommandError::BadParams(format!("unknown provider {provider:?}")));
        }
        next.provider = provider.to_string();
    }
    if let Some(m) = opt_str(p, "model") {
        next.model = (!m.trim().is_empty()).then(|| m.trim().to_string());
    }
    if let Some(g) = opt_str(p, "gates") {
        next.gates =
            GatePreset::parse(g).ok_or_else(|| CommandError::BadParams(format!("unknown gates preset {g:?}")))?;
    }
    let touched = ["daemon", "provider", "model", "gates"].iter().any(|k| p.get(*k).is_some());
    if touched {
        s.picore.settings = next;
        s.picore.save().map_err(CommandError::Failed)?;
    }
    serde_json::to_value(&s.picore.settings).map_err(|e| CommandError::Failed(e.to_string()))
}
