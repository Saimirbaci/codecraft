//! Checkpoints of agent turns: the project's files are snapshotted before and after every turn
//! of an Auto or Ask job (they change the project directly), so the UI can show what each turn
//! changed and rewind the files to before any turn. See [`codecraft_agent::checkpoint`] for how
//! a snapshot is stored (hidden git refs; the user's branch, index and stash are untouched).
//!
//! - A turn waits for its "before" snapshot (the job shows Preparing, typically for tens of
//!   milliseconds), so an agent can never change a file before it is recorded. If the snapshot
//!   fails (not a git repository, …) the turn runs without one and the feed says why, once.
//! - The "after" snapshot is taken when the turn ends, in the background, together with the list
//!   of files the turn changed.
//! - A rewind snapshots the current files first, so it can be undone. The agent's conversation
//!   can't be rewound, so the next prompt starts with a note telling the agent which turn the
//!   files went back to.
//! - Review jobs work in a worktree and are reviewed file by file instead; they have no
//!   checkpoints.
//!
//! All git work runs on worker threads and reports through the agents' work channel.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use codecraft_agent::acp;
use codecraft_agent::checkpoint::{self, RestoreReport, TurnFile};
use codecraft_agent::{BackendInfo, truncate};

use crate::agents::{self, Job, JobId, Work};
use crate::approvals::AgentMode;
use crate::commands::{CmdResult, CommandSpec, Context, always, spec};
use crate::params::{req_str, req_usize};
use crate::{CommandError, Session};

/// Turns kept per job; older checkpoints are deleted.
pub const MAX_TURNS: usize = 50;
/// Turn diffs kept in memory per job.
const MAX_CACHED_DIFFS: usize = 16;

/// The snapshots of one turn.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TurnCheckpoint {
    /// 1-based turn number within the job.
    pub turn: u32,
    /// The start of the turn's prompt.
    pub prompt: String,
    /// The files before the turn (a commit id), once recorded.
    #[serde(default)]
    pub before: Option<String>,
    /// The files when the turn ended.
    #[serde(default)]
    pub after: Option<String>,
    /// What the turn changed (`before` → `after`).
    #[serde(default)]
    pub files: Vec<TurnFile>,
    #[serde(default)]
    pub created_ms: u64,
    /// The files were rewound to before this turn or an earlier one.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub rewound: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

/// One file of a turn, both sides as text (or `binary`).
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct TurnDiff {
    pub turn: u32,
    pub rel: PathBuf,
    pub old: Option<String>,
    pub new: Option<String>,
    /// Not text, or too large to show.
    pub binary: bool,
}

/// How a turn starts once its snapshot is recorded.
pub(crate) enum Turn {
    /// Start the agent process (a first turn, or a follow-up that resumes the session).
    Launch { prompt: String, follow_up: bool, resume: Option<acp::Resume> },
    /// Send the prompt to the live ACP session.
    Live { prompt: String },
}

/// Per-job bookkeeping that is not saved.
#[derive(Default)]
pub(crate) struct JobCheckpoints {
    pending: Option<Turn>,
    /// A rewind is running.
    pub(crate) busy: bool,
    /// Told to the agent with the next prompt.
    note: Option<String>,
    /// The snapshot taken just before the last rewind.
    pub(crate) undo: Option<String>,
    diffs: Vec<TurnDiff>,
    loading: Vec<(u32, PathBuf)>,
    /// "Checkpoints are off for this job" was said.
    told_off: bool,
}

impl JobCheckpoints {
    /// The job was stopped while its snapshot was being taken.
    pub(crate) fn cancel(&mut self) {
        self.pending = None;
    }

    pub(crate) fn diff(&self, turn: u32, rel: &Path) -> Option<&TurnDiff> {
        self.diffs.iter().find(|d| d.turn == turn && d.rel == rel)
    }

    /// The note for the agent about a rewind, if one is due (taken).
    pub(crate) fn take_note(&mut self) -> Option<String> {
        self.note.take()
    }
}

/// Results of background checkpoint work.
pub(crate) enum Done {
    Before { turn: u32, r: Result<String, String> },
    After { turn: u32, r: Result<(String, Vec<TurnFile>), String> },
    Rewound { turn: Option<u32>, r: Result<RestoreReport, String> },
    Diff { turn: u32, rel: PathBuf, r: Result<TurnDiff, String> },
}

fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
        .unwrap_or(0)
}

fn spawn(s: &Session, id: JobId, name: &str, f: impl FnOnce() -> Done + Send + 'static) -> Result<(), String> {
    let tx = s.agents.work_tx.clone();
    std::thread::Builder::new()
        .name(format!("codecraft-checkpoint-{name}"))
        .spawn(move || {
            let _ = tx.send((id, Work::Checkpoint(f())));
        })
        .map(|_| ())
        .map_err(|e| format!("cannot start a thread: {e}"))
}

/// Jobs that change the project directly get checkpoints, when the project is in a git
/// repository.
fn applies(s: &Session, job: &Job) -> bool {
    s.agents.settings.checkpoints
        && matches!(job.mode, AgentMode::Auto | AgentMode::Ask)
        && job.worktree.is_none()
        && in_git_repo(&job.project)
}

/// A `.git` directory or file in `dir` or above (a quick check on the UI thread; no git process).
fn in_git_repo(dir: &Path) -> bool {
    dir.ancestors().take(64).any(|d| d.join(".git").exists())
}

/// Start a turn: snapshot the files first (in the background), then run it.
pub(crate) fn begin_turn(
    s: &Session,
    job: &mut Job,
    info: &BackendInfo,
    user_prompt: &str,
    turn: Turn,
) -> Result<(), CommandError> {
    let n = job.checkpoints.last().map_or(1, |c| c.turn.saturating_add(1));
    let refname = job.session_key.as_deref().and_then(|k| checkpoint::ref_name(k, &format!("t{n}-before")));
    let (true, Some(refname)) = (applies(s, job), refname) else { return run_turn(s, job, info, turn) };
    let dir = job.project.clone();
    let message = format!("CodeCraft checkpoint: before turn {n} of \"{}\"", truncate(&job.title, 80));
    let id = job.id;
    let spawned = spawn(s, id, "before", move || Done::Before {
        turn: n,
        r: checkpoint::snapshot(&dir, &refname, &message).map_err(|e| e.to_string()),
    });
    if let Err(e) = spawned {
        job.push_info(format!("No checkpoint for this turn: {e}"));
        return run_turn(s, job, info, turn);
    }
    job.checkpoints.push(TurnCheckpoint {
        turn: n,
        prompt: truncate(user_prompt.trim(), 200),
        before: None,
        after: None,
        files: Vec::new(),
        created_ms: now_ms(),
        rewound: false,
        error: None,
    });
    job.ckpt.pending = Some(turn);
    job.set_preparing();
    Ok(())
}

fn run_turn(s: &Session, job: &mut Job, info: &BackendInfo, turn: Turn) -> Result<(), CommandError> {
    match turn {
        Turn::Launch { prompt, follow_up, resume } => agents::launch(s, job, info, prompt, follow_up, resume),
        Turn::Live { prompt } => agents::prompt_live(job, &prompt),
    }
}

/// The turn ended: snapshot the result and list what it changed (background).
pub(crate) fn after_turn(s: &mut Session, id: JobId) {
    let Some(job) = s.agents.job(id) else { return };
    let Some(c) = job.checkpoints.last().filter(|c| c.after.is_none()) else { return };
    let Some(before) = c.before.clone() else { return };
    let turn = c.turn;
    let Some(refname) = job.session_key.as_deref().and_then(|k| checkpoint::ref_name(k, &format!("t{turn}-after")))
    else {
        return;
    };
    let dir = job.project.clone();
    let message = format!("CodeCraft checkpoint: after turn {turn}");
    // Older turns beyond the limit go now (their refs with them).
    let mut prune = Vec::new();
    if job.checkpoints.len() > MAX_TURNS
        && let Some(key) = job.session_key.as_deref()
    {
        let excess = job.checkpoints.len() - MAX_TURNS;
        for c in job.checkpoints.iter().take(excess) {
            for side in ["before", "after"] {
                if let Some(r) = checkpoint::ref_name(key, &format!("t{}-{side}", c.turn)) {
                    prune.push(r);
                }
            }
        }
        if let Some(job) = s.agents.job_mut(id) {
            job.checkpoints.drain(..excess);
        }
    }
    let r = spawn(s, id, "after", move || {
        for r in prune {
            let _ = checkpoint::delete_ref(&dir, &r);
        }
        let r = checkpoint::snapshot(&dir, &refname, &message)
            .and_then(|after| Ok((after.clone(), checkpoint::changes(&dir, &before, &after)?)))
            .map_err(|e| e.to_string());
        Done::After { turn, r }
    });
    if let Err(e) = r {
        log::warn!("agent job {}: {e}", id.0);
    }
}

/// Apply background results (on the UI thread).
pub(crate) fn apply(s: &mut Session, id: JobId, done: Done) {
    match done {
        Done::Before { turn, r } => {
            let Some(info) = s.agents.job(id).map(|j| j.backend).and_then(|b| agents::backend_info(s, b)) else {
                return;
            };
            let Some(pos) = s.agents.jobs.iter().position(|j| j.id == id) else { return };
            let mut job = s.agents.jobs.remove(pos);
            match r {
                Ok(commit) => {
                    if let Some(c) = job.checkpoints.iter_mut().find(|c| c.turn == turn) {
                        c.before = Some(commit);
                    }
                }
                Err(e) => {
                    job.checkpoints.retain(|c| c.turn != turn);
                    if !std::mem::replace(&mut job.ckpt.told_off, true) {
                        job.push_info(format!("Checkpoints are off for this job ({}).", truncate(&e, 300)));
                    }
                }
            }
            let ran = match job.ckpt.pending.take() {
                Some(t) if !job.is_stop_requested() => match run_turn(s, &mut job, &info, t) {
                    Ok(()) => true,
                    Err(e) => {
                        job.fail(e.to_string());
                        false
                    }
                },
                _ => {
                    job.set_stopped();
                    false
                }
            };
            if !ran {
                // Nothing ran: the turn has nothing to show (its ref goes with the session).
                job.checkpoints.retain(|c| c.turn != turn);
            }
            s.agents.jobs.insert(pos.min(s.agents.jobs.len()), job);
        }
        Done::After { turn, r } => {
            let Some(job) = s.agents.job_mut(id) else { return };
            let Some(c) = job.checkpoints.iter_mut().find(|c| c.turn == turn) else { return };
            match r {
                Ok((after, files)) => {
                    c.after = Some(after);
                    c.files = files;
                }
                Err(e) => c.error = Some(truncate(&e, 300)),
            }
        }
        Done::Rewound { turn, r } => {
            let Some(job) = s.agents.job_mut(id) else { return };
            job.ckpt.busy = false;
            match r {
                Ok(rep) => {
                    let (restored, deleted) = (rep.restored.len(), rep.deleted.len());
                    match turn {
                        Some(n) => {
                            job.ckpt.undo = Some(rep.safety);
                            for c in job.checkpoints.iter_mut().filter(|c| c.turn >= n) {
                                c.rewound = true;
                            }
                            let head = job.checkpoints.iter().find(|c| c.turn == n).map(|c| c.prompt.clone());
                            job.ckpt.note = Some(format!(
                                "[Note from CodeCraft: the user rewound the project's files to how they were before \
                                 their message #{n}{}. Every file change made since then was undone. Continue from the \
                                 files as they are now.]\n\n",
                                head.map(|h: String| format!(" (\"{}\")", truncate(&h, 120))).unwrap_or_default()
                            ));
                            job.push_info(format!(
                                "Rewound the files to before turn {n}: {restored} restored, {deleted} removed. \
                                 The agent is told with your next message."
                            ));
                        }
                        None => {
                            job.ckpt.undo = None;
                            job.ckpt.note = None;
                            for c in &mut job.checkpoints {
                                c.rewound = false;
                            }
                            job.push_info(format!("Rewind undone: {restored} restored, {deleted} removed."));
                        }
                    }
                    // Open editors show the files as they are now.
                    if let Err(e) = s.execute("file.synchronize", &Value::Null) {
                        log::warn!("checkpoint: synchronize: {e}");
                    }
                    s.status = format!("Agent job {}: files rewound", id.0);
                }
                Err(e) => {
                    job.push_error(format!("Cannot rewind the files: {e}"));
                }
            }
        }
        Done::Diff { turn, rel, r } => {
            let Some(job) = s.agents.job_mut(id) else { return };
            job.ckpt.loading.retain(|(t, p)| !(*t == turn && *p == rel));
            let d = r.unwrap_or_else(|e| TurnDiff { turn, rel, old: Some(format!("({e})")), new: None, binary: true });
            job.ckpt.diffs.retain(|x| !(x.turn == d.turn && x.rel == d.rel));
            job.ckpt.diffs.push(d);
            if job.ckpt.diffs.len() > MAX_CACHED_DIFFS {
                job.ckpt.diffs.remove(0);
            }
        }
    }
}

/// Why the files of `job` can't be rewound now.
fn can_rewind(s: &Session, job: &Job) -> Result<(), CommandError> {
    if job.is_running() || job.ckpt.busy {
        return Err(CommandError::Failed("the agent is still working; stop it first".into()));
    }
    if !job.pending_approvals().is_empty() {
        return Err(CommandError::Failed("answer the agent's pending approvals first".into()));
    }
    let dirty: Vec<String> = s
        .ws
        .docs()
        .filter(|d| d.doc.is_modified() && d.path.as_deref().is_some_and(|p| p.starts_with(&job.project)))
        .filter_map(|d| d.path.as_ref().and_then(|p| p.file_name()).map(|n| n.to_string_lossy().into_owned()))
        .collect();
    if !dirty.is_empty() {
        return Err(CommandError::Failed(format!(
            "save or revert the unsaved changes in {} first (a rewind changes files on disk)",
            dirty.join(", ")
        )));
    }
    Ok(())
}

/// Rewind the files of job `id` to before turn `turn` (background).
pub(crate) fn rewind(s: &mut Session, id: JobId, turn: u32) -> Result<(), CommandError> {
    let job = s.agents.job(id).ok_or_else(|| no_job(id))?;
    can_rewind(s, job)?;
    let c = job
        .checkpoints
        .iter()
        .find(|c| c.turn == turn)
        .ok_or_else(|| CommandError::BadParams(format!("job {} has no checkpoint for turn {turn}", id.0)))?;
    let target = c.before.clone().ok_or_else(|| CommandError::Failed("that turn's checkpoint was not recorded".into()))?;
    start_restore(s, id, target, Some(turn))
}

/// Undo the last rewind (background).
pub(crate) fn undo_rewind(s: &mut Session, id: JobId) -> Result<(), CommandError> {
    let job = s.agents.job(id).ok_or_else(|| no_job(id))?;
    can_rewind(s, job)?;
    let target = job.ckpt.undo.clone().ok_or_else(|| CommandError::Failed("there is no rewind to undo".into()))?;
    start_restore(s, id, target, None)
}

fn start_restore(s: &mut Session, id: JobId, target: String, turn: Option<u32>) -> Result<(), CommandError> {
    let job = s.agents.job(id).ok_or_else(|| no_job(id))?;
    let key = job.session_key.clone().unwrap_or_default();
    let safety = checkpoint::ref_name(&key, &format!("rewind-{}", now_ms()))
        .ok_or_else(|| CommandError::Failed("the job has no session id".into()))?;
    let dir = job.project.clone();
    spawn(s, id, "rewind", move || Done::Rewound {
        turn,
        r: checkpoint::restore(&dir, &target, &safety).map_err(|e| e.to_string()),
    })
    .map_err(CommandError::Failed)?;
    if let Some(job) = s.agents.job_mut(id) {
        job.ckpt.busy = true;
        job.push_info(match turn {
            Some(n) => format!("Rewinding the files to before turn {n}…"),
            None => "Undoing the rewind…".into(),
        });
    }
    Ok(())
}

/// The cached diff of one file of a turn, loading it in the background if needed (`None` while
/// it loads).
pub(crate) fn diff(s: &mut Session, id: JobId, turn: u32, rel: &Path) -> Result<Option<TurnDiff>, CommandError> {
    let job = s.agents.job(id).ok_or_else(|| no_job(id))?;
    if let Some(d) = job.ckpt.diffs.iter().find(|d| d.turn == turn && d.rel == rel) {
        return Ok(Some(d.clone()));
    }
    if job.ckpt.loading.iter().any(|(t, p)| *t == turn && p == rel) {
        return Ok(None);
    }
    let c = job
        .checkpoints
        .iter()
        .find(|c| c.turn == turn)
        .ok_or_else(|| CommandError::BadParams(format!("job {} has no checkpoint for turn {turn}", id.0)))?;
    let (Some(before), Some(after)) = (c.before.clone(), c.after.clone()) else {
        return Err(CommandError::Failed("the turn's changes are not recorded yet".into()));
    };
    let dir = job.project.clone();
    let rel = rel.to_path_buf();
    let rel2 = rel.clone();
    spawn(s, id, "diff", move || {
        let side = |commit: &str| -> Result<(Option<String>, bool), String> {
            match checkpoint::blob(&dir, commit, &rel2).map_err(|e| e.to_string())? {
                None => Ok((None, false)),
                Some(bytes) if bytes.contains(&0) => Ok((None, true)),
                Some(bytes) => match String::from_utf8(bytes) {
                    Ok(t) => Ok((Some(t), false)),
                    Err(_) => Ok((None, true)),
                },
            }
        };
        let r = side(&before).and_then(|(old, b1)| {
            let (new, b2) = side(&after)?;
            Ok(TurnDiff { turn, rel: rel2.clone(), old, new, binary: b1 || b2 })
        });
        Done::Diff { turn, rel: rel2, r }
    })
    .map_err(CommandError::Failed)?;
    if let Some(job) = s.agents.job_mut(id) {
        job.ckpt.loading.push((turn, rel));
    }
    Ok(None)
}

/// Remove a saved session's checkpoint refs (background; the project may be gone).
pub(crate) fn forget_session(s: &Session, project: &Path, key: &str) {
    let (dir, key) = (project.to_path_buf(), key.to_string());
    let tx = s.agents.work_tx.clone();
    let _ = std::thread::Builder::new().name("codecraft-checkpoint-forget".into()).spawn(move || {
        if dir.is_dir()
            && let Err(e) = checkpoint::delete_session(&dir, &key)
        {
            log::debug!("checkpoints of {key}: {e}");
        }
        drop(tx);
    });
}

fn no_job(id: JobId) -> CommandError {
    CommandError::BadParams(format!("no agent job {}", id.0))
}

// ------------------------------------------------------------------------------ commands

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "agent.checkpoints",
            "Agent Turn Checkpoints",
            None,
            "{job: int} → {enabled, canUndoRewind, busy, turns: [{turn, prompt, recorded, files: [{rel, change}], rewound, error?}]} \
             — the snapshots taken before and after each turn of an Auto or Ask job",
            Context::Global,
            always,
            list,
        ),
        spec(
            "agent.checkpoint.diff",
            "Agent Turn Diff",
            None,
            "{job: int, turn: int, path: string (relative to the project)} → {loading: true} while it loads, then \
             {turn, rel, old, new, binary} (old/new null for an added/deleted file)",
            Context::Global,
            always,
            |s, p| {
                let (id, turn) = (job(p)?, turn(p)?);
                let rel = PathBuf::from(req_str(p, "path")?);
                match diff(s, id, turn, &rel)? {
                    Some(d) => Ok(json!(d)),
                    None => Ok(json!({ "loading": true })),
                }
            },
        ),
        spec(
            "agent.checkpoint.rewind",
            "Rewind Files to Before Turn",
            None,
            "{job: int, turn: int} — put the project's files back the way they were before that turn (the current \
             files are snapshotted first; see agent.checkpoint.undoRewind). Refused while the agent works or while \
             an editor of the project has unsaved changes. The agent is told with the next follow-up.",
            Context::Global,
            always,
            |s, p| {
                rewind(s, job(p)?, turn(p)?)?;
                Ok(Value::Null)
            },
        ),
        spec(
            "agent.checkpoint.undoRewind",
            "Undo Rewind",
            None,
            "{job: int} — restore the files as they were just before the last rewind",
            Context::Global,
            always,
            |s, p| {
                undo_rewind(s, job(p)?)?;
                Ok(Value::Null)
            },
        ),
    ]
}

fn job(p: &Value) -> Result<JobId, CommandError> {
    let n = req_usize(p, "job")?;
    Ok(JobId(u64::try_from(n).unwrap_or(u64::MAX)))
}

fn turn(p: &Value) -> Result<u32, CommandError> {
    let n = req_usize(p, "turn")?;
    u32::try_from(n).map_err(|_| CommandError::BadParams("`turn` is too large".into()))
}

fn list(s: &mut Session, p: &Value) -> CmdResult {
    let id = job(p)?;
    let j = s.agents.job(id).ok_or_else(|| no_job(id))?;
    Ok(json!({
        "enabled": applies(s, j),
        "canUndoRewind": j.ckpt.undo.is_some(),
        "busy": j.ckpt.busy,
        "turns": j.checkpoints.iter().map(|c| json!({
            "turn": c.turn,
            "prompt": c.prompt,
            "recorded": c.before.is_some(),
            "finished": c.after.is_some(),
            "files": c.files,
            "rewound": c.rewound,
            "error": c.error,
        })).collect::<Vec<_>>(),
    }))
}
