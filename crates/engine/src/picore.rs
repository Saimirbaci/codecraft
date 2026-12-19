//! PI Core runs: CodeCraft as the reviewer of a human-controlled agent harness.
//!
//! PI Core runs in its own process (`pi-daemon`, started on first use and stopped with the
//! session). Each run gets a worker thread that owns the protocol client: it executes the
//! commands the UI queues (decide, pause, scope changes, annotate, export) and polls the run's
//! snapshot, sending changes back through a channel that [`pump`] drains. Nothing here blocks the
//! UI thread.
//!
//! Gates: every LLM call, tool call, steering message, compaction, submit and child spawn can
//! park until the user proceeds, modifies (edits the tool input, the whole LLM request or the
//! proposed text), rejects with feedback, or aborts the run. The gate scope (Manual/Auto, a policy
//! per action kind, per-tool rules with `prefix*` patterns) can change while the run is live.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use codecraft_picore::{Client, Daemon, Decision, GateScope, Snapshot, StartOptions};
use crossbeam_channel::{Receiver, RecvTimeoutError, Sender, unbounded};
use serde::{Deserialize, Serialize};

use crate::Session;

pub const SETTINGS_FILE: &str = "picore.json";
/// The daemon's data directory (run journals, sessions, checkpoints) under `$CODECRAFT_HOME`.
pub const DATA_DIR: &str = "picore";
/// How often a live run is polled.
const POLL: Duration = Duration::from_millis(300);

/// Which gates block when a run starts.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatePreset {
    /// Every action waits for a decision (PI Core's default for local runs).
    #[default]
    Everything,
    /// Tool calls and child agents wait; LLM calls, compaction, steering and submit proceed.
    Tools,
    /// Nothing waits (recorded only); switch to Manual any time.
    None,
}

impl GatePreset {
    pub const ALL: [GatePreset; 3] = [Self::Everything, Self::Tools, Self::None];

    pub fn id(self) -> &'static str {
        match self {
            Self::Everything => "everything",
            Self::Tools => "tools",
            Self::None => "none",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Everything => "Review every action",
            Self::Tools => "Review tool calls",
            Self::None => "Record only (Auto)",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|p| p.id() == s)
    }

    pub fn scope(self) -> GateScope {
        match self {
            Self::Everything => GateScope::review_everything(),
            Self::Tools => GateScope::review_tools(),
            Self::None => {
                let mut s = GateScope::review_everything();
                s.mode = codecraft_picore::GateMode::Auto;
                s
            }
        }
    }
}

/// Saved in `$CODECRAFT_HOME/picore.json`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct PiCoreSettings {
    /// The `pi-daemon` binary; found on the usual paths when unset.
    pub daemon: Option<PathBuf>,
    pub provider: String,
    pub model: Option<String>,
    pub gates: GatePreset,
}

impl Default for PiCoreSettings {
    fn default() -> Self {
        Self { daemon: None, provider: "anthropic".into(), model: None, gates: GatePreset::Everything }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum DaemonStatus {
    Stopped,
    Running { pid: u32, port: u16 },
    Failed(String),
}

/// A command for a run's worker.
#[derive(Debug)]
enum RunCmd {
    Decide { action: String, decision: Decision },
    Control(&'static str),
    Scope(GateScope),
    Annotate { event: String, labels: Vec<String>, note: String },
    Export(Option<PathBuf>),
}

/// What a worker reports.
#[derive(Debug)]
enum Update {
    Started {
        key: u64,
        run_id: String,
    },
    Snapshot {
        key: u64,
        snapshot: Box<Snapshot>,
    },
    Failed {
        key: u64,
        error: String,
    },
    /// A command finished; `message` is shown as the run's last result.
    Done {
        key: u64,
        message: String,
    },
    Exported {
        key: u64,
        path: Option<PathBuf>,
        jsonl: String,
    },
    Daemon(DaemonStatus),
}

/// One run.
pub struct PiRun {
    /// CodeCraft's id for the run (commands' `run` param).
    pub key: u64,
    /// PI Core's run id once started.
    pub run_id: Option<String>,
    pub prompt: String,
    pub workspace: PathBuf,
    pub provider: String,
    pub model: Option<String>,
    pub snapshot: Option<Snapshot>,
    pub error: Option<String>,
    /// The last command result ("Annotated", "Exported to …").
    pub message: Option<String>,
    /// The last export (JSONL) when it wasn't written to a file.
    pub exported: Option<String>,
    cmd_tx: Option<Sender<RunCmd>>,
}

impl PiRun {
    pub fn status(&self) -> String {
        if let Some(e) = &self.error {
            return format!("Error: {}", codecraft_picore::first_line(e));
        }
        match (&self.snapshot, &self.run_id) {
            (Some(s), _) => s.status(),
            (None, Some(_)) => "Running".into(),
            (None, None) => "Starting…".into(),
        }
    }

    pub fn title(&self) -> String {
        codecraft_picore::first_line(&self.prompt)
    }

    /// The scope as last reported (or about to be applied).
    pub fn scope(&self) -> Option<&GateScope> {
        self.snapshot.as_ref().map(|s| &s.scope)
    }

    pub fn finished(&self) -> bool {
        (self.error.is_some() && self.run_id.is_none()) || self.snapshot.as_ref().is_some_and(Snapshot::finished)
    }

    pub fn summary(&self) -> serde_json::Value {
        let s = self.snapshot.as_ref();
        serde_json::json!({
            "run": self.key,
            "runId": self.run_id,
            "title": self.title(),
            "status": self.status(),
            "workspace": self.workspace,
            "provider": self.provider,
            "model": self.model,
            "pending": s.and_then(Snapshot::pending_action).map(|a| serde_json::json!({
                "id": a.id, "kind": a.action_kind(), "tool": a.tool(), "proposed": a.proposed(),
            })),
            "paused": s.is_some_and(|s| s.paused),
            "events": s.map_or(0, |s| s.events.len()),
            "scope": s.map(|s| &s.scope),
            "error": self.error,
            "message": self.message,
        })
    }
}

pub struct PiCoreState {
    pub settings: PiCoreSettings,
    pub runs: Vec<PiRun>,
    pub selected: Option<u64>,
    pub daemon_status: DaemonStatus,
    /// `$CODECRAFT_HOME` override (tests, `Session::isolate_home`).
    pub home_override: Option<PathBuf>,
    /// Never search for the real daemon (tests point `settings.daemon` at a fake).
    pub isolated: bool,
    loaded: bool,
    next_key: u64,
    daemon: Arc<Mutex<Option<Daemon>>>,
    tx: Sender<Update>,
    rx: Receiver<Update>,
}

impl Default for PiCoreState {
    fn default() -> Self {
        let (tx, rx) = unbounded();
        Self {
            settings: PiCoreSettings::default(),
            runs: Vec::new(),
            selected: None,
            daemon_status: DaemonStatus::Stopped,
            home_override: None,
            isolated: false,
            loaded: false,
            next_key: 1,
            daemon: Arc::new(Mutex::new(None)),
            tx,
            rx,
        }
    }
}

impl PiCoreState {
    fn home(&self) -> Option<PathBuf> {
        if let Some(h) = &self.home_override {
            return Some(h.clone());
        }
        if let Some(h) = std::env::var_os("CODECRAFT_HOME").filter(|h| !h.is_empty()) {
            return Some(PathBuf::from(h));
        }
        std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".codecraft"))
    }

    pub fn ensure_loaded(&mut self) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        let Some(path) = self.home().map(|h| h.join(SETTINGS_FILE)) else { return };
        if let Ok(text) = std::fs::read_to_string(&path)
            && let Ok(settings) = serde_json::from_str(&text)
        {
            self.settings = settings;
        }
    }

    pub fn save(&self) -> Result<(), String> {
        let home = self.home().ok_or("no home directory")?;
        std::fs::create_dir_all(&home).map_err(|e| e.to_string())?;
        let text = serde_json::to_string_pretty(&self.settings).map_err(|e| e.to_string())?;
        std::fs::write(home.join(SETTINGS_FILE), text).map_err(|e| e.to_string())
    }

    pub fn data_dir(&self) -> Option<PathBuf> {
        self.home().map(|h| h.join(DATA_DIR))
    }

    /// The daemon binary to use, or why there is none.
    pub fn daemon_program(&self) -> Result<PathBuf, String> {
        let explicit = self.settings.daemon.as_deref();
        if self.isolated && explicit.is_none() {
            return Err("no PI Core daemon configured".into());
        }
        codecraft_picore::daemon::find_daemon(explicit).ok_or_else(|| match explicit {
            Some(p) => format!("{} does not exist", p.display()),
            None => "pi-daemon not found: build it in the pi_core repository (cargo build --release -p pi_daemon) \
                     and set its path with PI Core › Settings, or set PI_CORE_HOME"
                .into(),
        })
    }

    pub fn run(&self, key: u64) -> Option<&PiRun> {
        self.runs.iter().find(|r| r.key == key)
    }

    fn run_mut(&mut self, key: u64) -> Option<&mut PiRun> {
        self.runs.iter_mut().find(|r| r.key == key)
    }

    pub fn selected_run(&self) -> Option<&PiRun> {
        self.selected.and_then(|k| self.run(k))
    }

    pub fn any_active(&self) -> bool {
        self.runs.iter().any(|r| r.cmd_tx.is_some() && !r.finished())
    }

    /// Stop the daemon (its runs end; their journals stay in the data directory).
    pub fn stop_daemon(&mut self) {
        let daemon = self.daemon.lock().unwrap_or_else(PoisonError::into_inner).take();
        if let Some(mut d) = daemon {
            d.shutdown(Duration::from_secs(3));
        }
        self.daemon_status = DaemonStatus::Stopped;
    }
}

impl Drop for PiCoreState {
    fn drop(&mut self) {
        for run in &mut self.runs {
            run.cmd_tx = None;
        }
        self.stop_daemon();
    }
}

/// What `picore.start` needs.
#[derive(Clone, Debug)]
pub struct StartRequest {
    pub prompt: String,
    pub workspace: PathBuf,
    pub provider: String,
    pub model: Option<String>,
    pub worktree: bool,
    pub plan: bool,
    pub gates: GatePreset,
}

/// Start a run in the background; returns its key.
pub fn start(s: &mut Session, req: StartRequest) -> Result<u64, String> {
    s.picore.ensure_loaded();
    if req.prompt.trim().is_empty() {
        return Err("the prompt is empty".into());
    }
    if !req.workspace.is_dir() {
        return Err(format!("{} is not a directory", req.workspace.display()));
    }
    if !codecraft_picore::client::PROVIDERS.contains(&req.provider.as_str()) {
        return Err(format!(
            "unknown provider {:?} (one of {})",
            req.provider,
            codecraft_picore::client::PROVIDERS.join(", ")
        ));
    }
    if req.provider != "mock" && req.model.as_deref().is_none_or(|m| m.trim().is_empty()) {
        return Err(format!("{} needs a model", req.provider));
    }
    let program = s.picore.daemon_program()?;
    let data_dir = s.picore.data_dir().ok_or("no home directory for PI Core's data")?;
    let key = s.picore.next_key;
    s.picore.next_key += 1;
    let (cmd_tx, cmd_rx) = unbounded();
    s.picore.runs.push(PiRun {
        key,
        run_id: None,
        prompt: req.prompt.clone(),
        workspace: req.workspace.clone(),
        provider: req.provider.clone(),
        model: req.model.clone(),
        snapshot: None,
        error: None,
        message: None,
        exported: None,
        cmd_tx: Some(cmd_tx),
    });
    s.picore.selected = Some(key);
    let opts = StartOptions {
        prompt: req.prompt,
        workspace: req.workspace,
        provider: req.provider,
        model: req.model.filter(|m| !m.trim().is_empty()),
        worktree: req.worktree,
        plan: req.plan,
        ..Default::default()
    };
    let scope = req.gates.scope();
    let daemon = Arc::clone(&s.picore.daemon);
    let tx = s.picore.tx.clone();
    let spawned = std::thread::Builder::new().name(format!("picore-run-{key}")).spawn(move || {
        let client = match ensure_daemon(&daemon, &program, &data_dir, &tx) {
            Ok(c) => c,
            Err(error) => {
                let _ = tx.send(Update::Failed { key, error });
                return;
            }
        };
        let run_id = match client.start_run(&opts) {
            Ok(id) => id,
            Err(e) => {
                let _ = tx.send(Update::Failed { key, error: e.to_string() });
                return;
            }
        };
        let _ = tx.send(Update::Started { key, run_id: run_id.clone() });
        // The preset replaces PI Core's start scope before the first gate is decided.
        if let Err(e) = client.set_gate_scope(&run_id, &scope) {
            let _ = tx.send(Update::Failed { key, error: e.to_string() });
        }
        worker(key, &client, &run_id, &cmd_rx, &tx);
    });
    if let Err(e) = spawned
        && let Some(run) = s.picore.run_mut(key)
    {
        run.error = Some(e.to_string());
        run.cmd_tx = None;
    }
    Ok(key)
}

/// The running daemon's client, starting the daemon first if needed.
fn ensure_daemon(
    daemon: &Mutex<Option<Daemon>>,
    program: &Path,
    data_dir: &Path,
    tx: &Sender<Update>,
) -> Result<Client, String> {
    let mut guard = daemon.lock().unwrap_or_else(PoisonError::into_inner);
    if let Some(d) = guard.as_mut()
        && d.alive()
    {
        return Ok(d.client().clone());
    }
    match Daemon::start(program, data_dir) {
        Ok(d) => {
            let client = d.client().clone();
            let _ = tx.send(Update::Daemon(DaemonStatus::Running { pid: d.pid(), port: client.port() }));
            *guard = Some(d);
            Ok(client)
        }
        Err(e) => {
            let _ = tx.send(Update::Daemon(DaemonStatus::Failed(e.to_string())));
            Err(e.to_string())
        }
    }
}

/// A run's worker: run queued commands, poll while the run is live, exit when the run is dropped.
fn worker(key: u64, client: &Client, run_id: &str, cmds: &Receiver<RunCmd>, tx: &Sender<Update>) {
    let mut last: Option<Snapshot> = None;
    loop {
        let live = !last.as_ref().is_some_and(Snapshot::finished);
        let cmd = if live {
            match cmds.recv_timeout(POLL) {
                Ok(c) => Some(c),
                Err(RecvTimeoutError::Timeout) => None,
                Err(RecvTimeoutError::Disconnected) => return,
            }
        } else {
            match cmds.recv() {
                Ok(c) => Some(c),
                Err(_) => return,
            }
        };
        if let Some(cmd) = cmd {
            let update = execute(key, client, run_id, cmd);
            if tx.send(update).is_err() {
                return;
            }
        }
        match client.snapshot(run_id) {
            Ok(snap) => {
                if last.as_ref().is_none_or(|l| changed(l, &snap)) {
                    last = Some(snap.clone());
                    if tx.send(Update::Snapshot { key, snapshot: Box::new(snap) }).is_err() {
                        return;
                    }
                }
            }
            Err(e) => {
                let _ = tx.send(Update::Failed { key, error: e.to_string() });
                // The daemon is gone or the run unknown: stop polling, keep serving commands.
                last = Some(Snapshot { stopped: true, ..last.unwrap_or_default() });
            }
        }
    }
}

fn changed(a: &Snapshot, b: &Snapshot) -> bool {
    a.events.len() != b.events.len()
        || a.pending != b.pending
        || a.paused != b.paused
        || a.stopped != b.stopped
        || a.scope != b.scope
}

fn execute(key: u64, client: &Client, run_id: &str, cmd: RunCmd) -> Update {
    let result = match cmd {
        RunCmd::Decide { action, decision } => {
            let label = decision.id();
            client.decide(run_id, &action, &decision).map(|()| format!("Decision sent: {label}"))
        }
        RunCmd::Control(c) => client.control(run_id, c).map(|()| format!("{c} sent")),
        RunCmd::Scope(scope) => client.set_gate_scope(run_id, &scope).map(|()| "Gate scope updated".into()),
        RunCmd::Annotate { event, labels, note } => {
            client.annotate(run_id, &event, &labels, &note).map(|_| "Annotated".into())
        }
        RunCmd::Export(path) => {
            return match client.export(run_id) {
                Ok(jsonl) => match &path {
                    Some(p) => match std::fs::write(p, &jsonl) {
                        Ok(()) => Update::Exported { key, path, jsonl: String::new() },
                        Err(e) => Update::Failed { key, error: format!("{}: {e}", p.display()) },
                    },
                    None => Update::Exported { key, path: None, jsonl },
                },
                Err(e) => Update::Failed { key, error: e.to_string() },
            };
        }
    };
    match result {
        Ok(message) => Update::Done { key, message },
        Err(e) => Update::Failed { key, error: e.to_string() },
    }
}

/// Queue a command for a run's worker.
fn send(s: &mut Session, key: u64, cmd: RunCmd) -> Result<(), String> {
    let run = s.picore.run_mut(key).ok_or_else(|| format!("no PI Core run {key}"))?;
    if run.run_id.is_none() {
        return Err("the run has not started yet".into());
    }
    let tx = run.cmd_tx.as_ref().ok_or("the run's worker has stopped")?;
    tx.send(cmd).map_err(|_| "the run's worker has stopped".to_string())?;
    run.error = None;
    Ok(())
}

/// Decide the parked action (`action` defaults to the current pending one).
pub fn decide(s: &mut Session, key: u64, action: Option<String>, decision: Decision) -> Result<String, String> {
    let pending = s.picore.run(key).and_then(|r| r.snapshot.as_ref()).and_then(|snap| snap.pending.clone());
    let action = action.or(pending).ok_or("no action is waiting for a decision")?;
    if let Decision::Modify(v) = &decision
        && v.is_null()
    {
        return Err("modify needs a replacement payload".into());
    }
    send(s, key, RunCmd::Decide { action: action.clone(), decision })?;
    // Don't offer the same action twice while the decision travels.
    if let Some(snap) = s.picore.run_mut(key).and_then(|r| r.snapshot.as_mut())
        && snap.pending.as_deref() == Some(action.as_str())
    {
        snap.pending = None;
    }
    Ok(action)
}

/// `pause`, `resume`, `step` or `stop`.
pub fn control(s: &mut Session, key: u64, command: &'static str) -> Result<(), String> {
    send(s, key, RunCmd::Control(command))
}

/// Change the run's gate scope (applied optimistically, confirmed by the next snapshot).
pub fn update_scope(s: &mut Session, key: u64, edit: impl FnOnce(&mut GateScope)) -> Result<GateScope, String> {
    let run = s.picore.run_mut(key).ok_or_else(|| format!("no PI Core run {key}"))?;
    let snap = run.snapshot.as_mut().ok_or("the run has not reported its scope yet")?;
    edit(&mut snap.scope);
    let scope = snap.scope.clone();
    send(s, key, RunCmd::Scope(scope.clone()))?;
    Ok(scope)
}

pub fn annotate(s: &mut Session, key: u64, event: String, labels: Vec<String>, note: String) -> Result<(), String> {
    let known = s.picore.run(key).and_then(|r| r.snapshot.as_ref()).is_some_and(|snap| snap.event(&event).is_some());
    if !known {
        return Err(format!("no event {event} in this run"));
    }
    send(s, key, RunCmd::Annotate { event, labels, note })
}

pub fn export(s: &mut Session, key: u64, path: Option<PathBuf>) -> Result<(), String> {
    send(s, key, RunCmd::Export(path))
}

/// Forget a finished run (its journal stays in PI Core's data directory).
pub fn close(s: &mut Session, key: u64) -> Result<(), String> {
    let run = s.picore.run(key).ok_or_else(|| format!("no PI Core run {key}"))?;
    if !run.finished() && run.run_id.is_some() {
        return Err("stop the run first".into());
    }
    s.picore.runs.retain(|r| r.key != key);
    if s.picore.selected == Some(key) {
        s.picore.selected = s.picore.runs.last().map(|r| r.key);
    }
    Ok(())
}

/// Drain worker updates.
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    while let Ok(update) = s.picore.rx.try_recv() {
        changed = true;
        match update {
            Update::Daemon(status) => s.picore.daemon_status = status,
            Update::Started { key, run_id } => {
                if let Some(r) = s.picore.run_mut(key) {
                    r.run_id = Some(run_id);
                }
            }
            Update::Snapshot { key, snapshot } => {
                if let Some(r) = s.picore.run_mut(key) {
                    r.snapshot = Some(*snapshot);
                }
            }
            Update::Failed { key, error } => {
                if let Some(r) = s.picore.run_mut(key) {
                    if r.run_id.is_none() {
                        r.cmd_tx = None;
                    }
                    r.error = Some(error);
                }
            }
            Update::Done { key, message } => {
                if let Some(r) = s.picore.run_mut(key) {
                    r.message = Some(message);
                }
            }
            Update::Exported { key, path, jsonl } => {
                if let Some(r) = s.picore.run_mut(key) {
                    match path {
                        Some(p) => r.message = Some(format!("Exported to {}", p.display())),
                        None => {
                            r.message = Some(format!("Exported {} journal rows", jsonl.lines().count()));
                            r.exported = Some(jsonl);
                        }
                    }
                }
            }
        }
    }
    changed
}
