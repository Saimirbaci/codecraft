//! Acting on one change of a diff (the diff viewer's per-change buttons): stage, unstage or roll
//! back a change in the Commit preview and the compare window (Show Diff, Compare with
//! Revision/Branch), and undo one change of an agent's proposal (agent review, Claude Code's
//! `openDiff` card) before accepting the rest.
//!
//! A change is addressed by its index in [`crate::agent::diff::changes`] of the two texts the view
//! shows, with the same `ignoreWhitespace` as the view: the same list for any context size, so
//! the UI and agents count alike.

use std::ops::Range;

use serde_json::{Value, json};

use crate::agent::diff::{self, Change};
use crate::agents::JobId;
use crate::approvals::{ApprovalId, ApprovalKind};
use crate::commands::{CmdResult, CommandSpec, Context, always, spec};
use crate::params::{bool_or, opt_str, req_str, req_usize};
use crate::vcs::{self, FileDiff};
use crate::{CommandError, Session};

const VIEW_PARAMS: &str = "{view?: \"preview\"|\"compare\", change: int, ignoreWhitespace?: bool} — `change` indexes \
     the view's changes (0-based, top to bottom; whitespace-only changes don't count with ignoreWhitespace). \
     preview: the Commit tool window's diff (default); compare: the Show Diff / Compare window";

pub(crate) fn specs() -> Vec<CommandSpec> {
    let g = Context::Global;
    vec![
        spec("vcs.diff.stageChange", "Stage Change", None, VIEW_PARAMS, g, has_view, |s, p| stage(s, p, true)),
        spec("vcs.diff.unstageChange", "Unstage Change", None, VIEW_PARAMS, g, has_view, |s, p| stage(s, p, false)),
        spec("vcs.diff.rollbackChange", "Rollback Change", None, VIEW_PARAMS, g, has_view, rollback),
        spec(
            "agent.review.revertChange",
            "Revert Agent Change",
            None,
            "{job: int, path: string, change: int, ignoreWhitespace?: bool} — undo one change of a pending review \
             file's agent version (accepting the file writes the rest); `change` as in vcs.diff.stageChange",
            g,
            always,
            |s, p| {
                let job = JobId(u64::try_from(req_usize(p, "job")?).unwrap_or(u64::MAX));
                let path = req_str(p, "path")?.to_string();
                let left = crate::agents::review_revert_change(
                    s,
                    job,
                    &path,
                    req_usize(p, "change")?,
                    bool_or(p, "ignoreWhitespace", false),
                )?;
                Ok(json!({ "changesLeft": left }))
            },
        ),
        spec(
            "agent.approval.revertChange",
            "Revert Proposed Change",
            None,
            "{id: int, change: int, ignoreWhitespace?: bool} — undo one change of a pending file-edit approval \
             before allowing the rest (Claude Code's proposed diffs); `change` as in vcs.diff.stageChange",
            g,
            always,
            revert_approval,
        ),
    ]
}

fn has_view(s: &Session) -> Result<(), String> {
    if s.vcs.preview.is_some() || s.vcs.compare.is_some() { Ok(()) } else { Err("no diff is open".into()) }
}

/// `new` with change `index` undone, and how many changes are left.
pub(crate) fn revert_nth(
    old: &str,
    new: &str,
    index: usize,
    ignore_whitespace: bool,
) -> Result<(String, usize), CommandError> {
    let all = diff::changes(old, new, ignore_whitespace);
    let change = nth(&all, index)?;
    let text = diff::revert_change(old, new, change);
    Ok((text, all.len().saturating_sub(1)))
}

fn nth(all: &[Change], index: usize) -> Result<&Change, CommandError> {
    all.get(index).ok_or_else(|| {
        CommandError::BadParams(match all.len() {
            0 => "the diff has no changes".into(),
            n => format!("change {index} does not exist (the diff has {n}, numbered from 0)"),
        })
    })
}

fn revert_approval(s: &mut Session, p: &Value) -> CmdResult {
    s.approvals.pump();
    let id = ApprovalId(u64::try_from(req_usize(p, "id")?).unwrap_or(u64::MAX));
    let req = s.approvals.get(id).ok_or_else(|| CommandError::Failed(format!("approval {} is not pending", id.0)))?;
    let ApprovalKind::FileEdit { original, proposed, .. } = &req.kind else {
        return Err(CommandError::Failed(format!("approval {} is not a file edit", id.0)));
    };
    let (text, left) = revert_nth(original, proposed, req_usize(p, "change")?, bool_or(p, "ignoreWhitespace", false))?;
    s.approvals.set_proposed(id, text.clone()).map_err(CommandError::Failed)?;
    crate::ide_server::set_proposed(s, id, &text);
    Ok(json!({ "changesLeft": left }))
}

// ---------------------------------------------------------------- VCS views

enum View {
    Preview,
    Compare,
}

/// The view named by `view`, its diff, and the change asked for.
fn target(s: &Session, p: &Value) -> Result<(View, FileDiff, Change), CommandError> {
    let view = match opt_str(p, "view").unwrap_or("preview") {
        "preview" => View::Preview,
        "compare" => View::Compare,
        other => return Err(CommandError::BadParams(format!("unknown view `{other}` (preview, compare)"))),
    };
    let d = match view {
        View::Preview => s.vcs.preview.clone(),
        View::Compare => s.vcs.compare.clone(),
    }
    .ok_or_else(|| CommandError::Failed("that diff is not open".into()))?;
    if d.loading {
        return Err(CommandError::Failed("the diff is still loading".into()));
    }
    if let Some(note) = &d.note {
        return Err(CommandError::Failed(format!("{}: {note}", d.path)));
    }
    let all = diff::changes(&d.old, &d.new, bool_or(p, "ignoreWhitespace", false));
    let change = nth(&all, req_usize(p, "change")?)?.clone();
    Ok((view, d, change))
}

fn stage(s: &mut Session, p: &Value, stage: bool) -> CmdResult {
    let (_, d, change) = target(s, p)?;
    if d.old_title != "HEAD" {
        return Err(CommandError::Failed(format!(
            "staging works on a diff against HEAD; this one compares with {}",
            d.old_title
        )));
    }
    vcs::stage_lines(s, &d.path, change.new.clone(), change.old.clone(), stage)?;
    Ok(json!({ "path": d.path, "lines": range_json(&change.new) }))
}

/// Put the old side's lines of one change back into the working copy: the open document as an
/// undoable edit, else the file on disk. The view then reloads.
fn rollback(s: &mut Session, p: &Value) -> CmdResult {
    let (view, d, change) = target(s, p)?;
    let abs =
        s.vcs.abs(&d.path).ok_or_else(|| CommandError::Failed(format!("{} is outside the repository", d.path)))?;
    let stale = || CommandError::Failed(format!("{} changed since the diff was shown; it is reloading", d.path));
    if let Some(doc) = s.ws.doc_by_path(&abs) {
        let current = s.ws.doc(doc).map(|od| od.doc.text()).unwrap_or_default();
        if current != d.new {
            reload(s, &view, &d);
            return Err(stale());
        }
        let text = diff::revert_change(&d.old, &current, &change);
        replace_doc_text(s, doc, &text)?;
    } else {
        let current = std::fs::read_to_string(&abs).map_err(|e| CommandError::Failed(format!("{}: {e}", d.path)))?;
        if current.replace("\r\n", "\n") != d.new {
            reload(s, &view, &d);
            return Err(stale());
        }
        let old = if current.contains("\r\n") { d.old.replace('\n', "\r\n") } else { d.old.clone() };
        let text = diff::revert_change(&old, &current, &change);
        codecraft_fs::write_text_file_atomic(&abs, &text).map_err(|e| CommandError::Failed(e.to_string()))?;
    }
    reload(s, &view, &d);
    s.status = format!("Rolled back {} line(s) of {}", change.new.len().max(change.old.len()).max(1), d.path);
    Ok(json!({ "path": d.path, "lines": range_json(&change.new) }))
}

fn reload(s: &mut Session, view: &View, d: &FileDiff) {
    match view {
        View::Preview => vcs::select_change(s, &d.path),
        View::Compare => vcs::compare_with(s, &d.path, &d.old_title),
    }
}

fn range_json(r: &Range<usize>) -> Value {
    json!({ "start": r.start, "end": r.end })
}

/// Replace a document's text with `text` as one undoable edit spanning only what differs.
fn replace_doc_text(s: &mut Session, doc: codecraft_workspace::DocId, text: &str) -> Result<(), CommandError> {
    let editor = s.ws.editor_for_doc(doc);
    let sels = editor.and_then(|e| s.ws.editor(e)).map(|e| e.selections.clone()).unwrap_or_default();
    let od = s.ws.doc_mut(doc).ok_or_else(|| CommandError::Failed("the document is closed".into()))?;
    if od.read_only {
        return Err(CommandError::Failed("the file is read-only".into()));
    }
    let current: Vec<char> = od.doc.text().chars().collect();
    let wanted: Vec<char> = text.chars().collect();
    let prefix = current.iter().zip(&wanted).take_while(|(a, b)| a == b).count();
    let max_suffix = current.len().min(wanted.len()).saturating_sub(prefix);
    let suffix = current.iter().rev().zip(wanted.iter().rev()).take(max_suffix).take_while(|(a, b)| a == b).count();
    let end = current.len().saturating_sub(suffix);
    let insert: String = wanted.get(prefix..wanted.len().saturating_sub(suffix)).unwrap_or_default().iter().collect();
    if prefix == end && insert.is_empty() {
        return Ok(());
    }
    let changes = codecraft_text::ChangeSet::single(prefix, end, insert);
    let len_after = changes.len_after(current.len());
    let caret = codecraft_text::SelectionSet::caret(prefix.min(len_after));
    let edit = codecraft_text::Edit { changes, selections: caret };
    od.doc
        .apply(&edit, &sels, codecraft_text::EditGroup::Standalone)
        .map_err(|e| CommandError::Failed(e.to_string()))?;
    if let Some(e) = editor {
        s.after_text_change(e);
    }
    vcs::refresh_markers(s, doc);
    Ok(())
}
