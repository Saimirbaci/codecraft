//! Drafting a spec from code: `spec.bootstrap` hands the code under a path to a coding agent that
//! writes `specs/<feature>/requirements.md` (every requirement `[inferred]`, with evidence lines),
//! and `spec.verifyDraft` checks that draft deterministically afterwards.
//!
//! `spec.bootstrap` validates its params at once (path, feature name, collisions, a running job,
//! backend, mode) and answers `{pending: true, ...}`. The files under the path are then read on a
//! worker thread (the same ignore rules as the project tree: not `target`, `.git`, `.codecraft`,
//! `specs/`, hidden files, binary or huge files, with caps), the inventory and the brief are built
//! there, and [`pump`] starts the agent job (an ordinary job, review mode by default). The outcome
//! is read from `spec.list`: `bootstraps[]` (one entry per feature, with `job`, `session`, counts,
//! or `error`) and `bootstrapJob` on the feature. Nothing here creates a file: the agent does.

use std::collections::{BTreeMap, BTreeSet};
use std::path::{Component, Path, PathBuf};

use crossbeam_channel::{Receiver, TryRecvError};
use serde_json::{Value, json};

use codecraft_agent::Backend;
use codecraft_spec as sp;

use crate::agents::{self, StartRequest, mode_id, parse_mode};
use crate::approvals::AgentMode;
use crate::commands::{CmdResult, CommandSpec, Context, has_project, spec};
use crate::params::{bool_or, opt_str, req_str};
use crate::spec_view::{self, AgentWork, SpecJob};
use crate::{CommandError, Session};

/// Most files read for one inventory.
const MAX_FILES: usize = 5000;
/// Most bytes read for one inventory.
const MAX_TOTAL_BYTES: u64 = 64 * 1024 * 1024;
/// Most tree entries visited.
const MAX_ENTRIES: usize = 100_000;
/// Most distinct evidence files `spec.verifyDraft` reads.
const MAX_VERIFY_FILES: usize = 200;

/// The brief and what it was built from, made on the worker.
struct Prepared {
    prompt: String,
    files: usize,
    public_items: usize,
    tests: usize,
}

/// A bootstrap whose files are still being read.
pub(crate) struct Pending {
    feature: String,
    rx: Receiver<Prepared>,
}

/// What `spec.list` reports about the latest bootstrap of a feature.
#[derive(Clone, Debug)]
pub(crate) struct Info {
    scope: String,
    backend: Backend,
    mode: AgentMode,
    extend: bool,
    files: usize,
    public_items: usize,
    tests: usize,
    session: Option<String>,
    error: Option<String>,
}

/// Bootstrap state of the session (part of `SpecState`).
#[derive(Default)]
pub(crate) struct BootState {
    pending: Vec<Pending>,
    info: BTreeMap<String, Info>,
}

// ---------------------------------------------------------------- reading the code

/// `path` as a clean relative path with normal components only.
fn clean_relative(root: &Path, path: &str) -> Result<PathBuf, CommandError> {
    let p = Path::new(path.trim());
    let rel = if p.is_absolute() {
        p.strip_prefix(root)
            .map_err(|_| CommandError::BadParams(format!("`{path}` is outside the project")))?
            .to_path_buf()
    } else {
        p.to_path_buf()
    };
    let mut out = PathBuf::new();
    for c in rel.components() {
        match c {
            Component::Normal(n) => out.push(n),
            Component::CurDir => {}
            _ => return Err(CommandError::BadParams(format!("`{path}` must stay inside the project (no `..`)"))),
        }
    }
    Ok(out)
}

/// The text files under `scope` that the spec scan would look at, read with caps. Paths are
/// below `root`. Blocking: runs on a worker thread.
pub(crate) fn gather(root: &Path, scope: &Path) -> Vec<(PathBuf, String)> {
    let Ok(canonical_root) = std::fs::canonicalize(root) else { return Vec::new() };
    let opts = codecraft_fs::ScanOptions { show_hidden: false, max_entries: MAX_ENTRIES, ..Default::default() };
    let Ok(tree) = codecraft_fs::scan(scope, &opts) else { return Vec::new() };
    let specs_dir = root.join(sp::SPEC_DIR);
    let mut paths: Vec<&Path> = tree
        .files()
        .map(|n| n.path.as_path())
        .filter(|p| !p.starts_with(&specs_dir) && !p.starts_with(root.join(".codecraft")))
        .collect();
    paths.sort_unstable();
    let mut out = Vec::new();
    let mut total = 0u64;
    for p in paths {
        if out.len() >= MAX_FILES || total >= MAX_TOTAL_BYTES {
            break;
        }
        let Ok(meta) = std::fs::metadata(p) else { continue };
        if !meta.is_file() || meta.len() > sp::MAX_FILE_BYTES {
            continue;
        }
        // A symlink may lead out of the project.
        if !std::fs::canonicalize(p).is_ok_and(|c| c.starts_with(&canonical_root)) {
            continue;
        }
        if let Ok(text) = codecraft_fs::read_text_file(p) {
            total = total.saturating_add(meta.len());
            out.push((p.to_path_buf(), text));
        }
    }
    out
}

/// Everything the worker does: read, inventory, brief.
fn prepare(root: &Path, scope: &Path, scope_label: &str, feature: &str, extend: bool) -> Prepared {
    let files = gather(root, scope);
    let inv = sp::inventory(&files);
    let all = sp::load_features(root);
    let first = sp::next_requirement_number(&all);
    let others: Vec<String> = all.iter().map(|f| f.name.clone()).filter(|n| n != feature).collect();
    Prepared {
        prompt: sp::bootstrap_prompt(root, feature, scope_label, &inv, first, &others, extend),
        files: inv.files,
        public_items: inv.public_items.len(),
        tests: inv.tests.len(),
    }
}

// ---------------------------------------------------------------- spec.bootstrap

fn is_busy(s: &Session, feature: &str) -> Option<String> {
    if s.spec.boot.pending.iter().any(|p| p.feature == feature) {
        return Some(format!("a draft for `{feature}` is still being prepared"));
    }
    let sj = s.spec.bootstraps.get(feature)?;
    let job = s.agents.job(sj.job)?;
    spec_view::is_working(job).then(|| {
        format!(
            "`{feature}` already has a drafting job ({}, job {}); let it finish, review its changes or stop it first",
            job.status.label(),
            sj.job.0
        )
    })
}

fn bootstrap(s: &mut Session, p: &Value) -> CmdResult {
    let root = spec_view::project_root(s)?;
    // The spec state must belong to this project before anything is recorded in it (pump() resets
    // it when the project changed).
    spec_view::ensure_scan(s);
    let canonical_root = std::fs::canonicalize(&root).map_err(|e| CommandError::Failed(e.to_string()))?;
    let rel = clean_relative(&root, opt_str(p, "path").unwrap_or(""))?;
    if rel.starts_with(sp::SPEC_DIR) || rel.starts_with(".codecraft") {
        return Err(CommandError::BadParams("`path` must be code, not `specs/` or `.codecraft/`".into()));
    }
    let scope = root.join(&rel);
    // Resolving symlinks: the directory must exist and stay in the project.
    let canonical = std::fs::canonicalize(&scope)
        .map_err(|_| CommandError::BadParams(format!("`{}` does not exist", rel.display())))?;
    if !canonical.starts_with(&canonical_root) {
        return Err(CommandError::BadParams(format!("`{}` leads outside the project", rel.display())));
    }
    if !canonical.is_dir() {
        return Err(CommandError::BadParams(format!("`{}` is not a directory", rel.display())));
    }
    let label = rel.to_string_lossy().replace('\\', "/");

    let feature = match opt_str(p, "feature") {
        Some(f) => f.to_string(),
        None => {
            let base = rel.file_name().or_else(|| root.file_name()).map(|n| n.to_string_lossy().into_owned());
            sp::slug(&base.unwrap_or_default())
        }
    };
    if !sp::is_feature_name(&feature) {
        return Err(CommandError::BadParams(format!("`{feature}` is not a feature name; pass `feature`")));
    }
    let extend = bool_or(p, "extend", false);
    let dir = root.join(sp::SPEC_DIR).join(&feature);
    if extend {
        if sp::load_feature(&dir).is_none() {
            return Err(CommandError::BadParams(format!("no feature `{feature}` to extend")));
        }
    } else if std::fs::symlink_metadata(&dir).is_ok() {
        return Err(CommandError::BadParams(format!(
            "`specs/{feature}` already exists; pass `extend: true` to add requirements, or another `feature`"
        )));
    }
    if let Some(why) = is_busy(s, &feature) {
        return Err(CommandError::Failed(why));
    }
    let mode = opt_str(p, "mode").unwrap_or("review");
    let mode = parse_mode(mode)
        .ok_or_else(|| CommandError::BadParams(format!("unknown mode `{mode}` (auto, ask, review)")))?;
    let backend = spec_view::pick_backend(s, p, mode)?;

    let (tx, rx) = crossbeam_channel::bounded(1);
    let (w_root, w_feature, w_label) = (root.clone(), feature.clone(), label.clone());
    std::thread::Builder::new()
        .name("codecraft-spec-bootstrap".into())
        .spawn(move || {
            let _ = tx.send(prepare(&w_root, &scope, &w_label, &w_feature, extend));
        })
        .map_err(|e| CommandError::Failed(format!("cannot start the worker: {e}")))?;
    s.spec.boot.pending.push(Pending { feature: feature.clone(), rx });
    s.spec.boot.info.insert(
        feature.clone(),
        Info {
            scope: label.clone(),
            backend,
            mode,
            extend,
            files: 0,
            public_items: 0,
            tests: 0,
            session: None,
            error: None,
        },
    );
    s.spec.bootstraps.remove(&feature);
    Ok(json!({
        "pending": true,
        "feature": feature,
        "scope": label,
        "backend": backend.id(),
        "mode": mode_id(mode),
        "extend": extend,
    }))
}

/// Start the agent jobs whose briefs the workers finished (called from `spec_view::pump`).
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    let pending = std::mem::take(&mut s.spec.boot.pending);
    for p in pending {
        let prepared = match p.rx.try_recv() {
            Ok(v) => v,
            Err(TryRecvError::Empty) => {
                s.spec.boot.pending.push(p);
                continue;
            }
            Err(TryRecvError::Disconnected) => {
                fail(s, &p.feature, "the worker that reads the code stopped");
                changed = true;
                continue;
            }
        };
        changed = true;
        let Some(info) = s.spec.boot.info.get_mut(&p.feature) else { continue };
        info.files = prepared.files;
        info.public_items = prepared.public_items;
        info.tests = prepared.tests;
        let (backend, mode) = (info.backend, info.mode);
        let title: String = format!("Draft spec: {}", p.feature).chars().take(90).collect();
        let req = StartRequest {
            backend,
            mode,
            prompt: prepared.prompt,
            attachments: Vec::new(),
            cwd: None,
            title: Some(title),
            include_file: false,
            include_selection: false,
            sandbox: None,
            accept_edits: false,
        };
        match agents::start(s, req) {
            Ok(id) => {
                let session = s.agents.job(id).and_then(|j| j.session_key.clone());
                if let Some(info) = s.spec.boot.info.get_mut(&p.feature) {
                    info.session = session;
                }
                s.spec.bootstraps.insert(p.feature.clone(), SpecJob { job: id, work: AgentWork::Bootstrap });
                s.status = format!("Drafting specs/{}", p.feature);
            }
            Err(e) => fail(s, &p.feature, &e.to_string()),
        }
    }
    changed
}

fn fail(s: &mut Session, feature: &str, why: &str) {
    if let Some(info) = s.spec.boot.info.get_mut(feature) {
        info.error = Some(why.to_string());
    }
}

/// `{id, kind, status, backend, mode, working}` like `agentJob`, or `null`.
pub(crate) fn job_json(s: &Session, feature: &str) -> Value {
    let Some(info) = s.spec.boot.info.get(feature) else { return Value::Null };
    if let Some(sj) = s.spec.bootstraps.get(feature)
        && let Some(job) = s.agents.job(sj.job)
    {
        return json!({
            "id": sj.job.0,
            "kind": sj.work.id(),
            "status": job.status.label(),
            "backend": job.backend.id(),
            "mode": mode_id(job.mode),
            "working": spec_view::is_working(job),
        });
    }
    let (status, working) = match (&info.error, s.spec.boot.pending.iter().any(|p| p.feature == feature)) {
        (Some(_), _) => ("failed", false),
        (None, true) => ("preparing", true),
        // The job was discarded.
        (None, false) => return Value::Null,
    };
    json!({
        "id": Value::Null,
        "kind": "bootstrap",
        "status": status,
        "backend": info.backend.id(),
        "mode": mode_id(info.mode),
        "working": working,
    })
}

/// One entry per feature that was drafted this session: the final result of `spec.bootstrap`.
pub(crate) fn list_json(s: &Session) -> Value {
    let rows: Vec<Value> = s
        .spec
        .boot
        .info
        .iter()
        .map(|(feature, i)| {
            let job = s.spec.bootstraps.get(feature).map(|j| j.job.0);
            json!({
                "feature": feature,
                "scope": i.scope,
                "backend": i.backend.id(),
                "mode": mode_id(i.mode),
                "extend": i.extend,
                "job": job,
                "session": i.session,
                "counts": { "files": i.files, "publicItems": i.public_items, "tests": i.tests },
                "error": i.error,
                "bootstrapJob": job_json(s, feature),
            })
        })
        .collect();
    Value::Array(rows)
}

// ---------------------------------------------------------------- spec.verifyDraft

fn words(s: &str) -> BTreeSet<&str> {
    s.split(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).filter(|w| !w.is_empty()).collect()
}

/// Why `path` cannot be read as evidence, or its text.
fn evidence_text(root: &Path, canonical_root: &Path, path: &str) -> Result<(PathBuf, String), String> {
    let rel = clean_relative(root, path).map_err(|_| "path is outside the project".to_string())?;
    if rel.as_os_str().is_empty() {
        return Err("path is the project root, not a file".into());
    }
    let abs = root.join(&rel);
    let canonical = std::fs::canonicalize(&abs).map_err(|_| "path does not exist".to_string())?;
    if !canonical.starts_with(canonical_root) {
        return Err("path is outside the project".into());
    }
    let meta = std::fs::metadata(&canonical).map_err(|_| "path does not exist".to_string())?;
    if !meta.is_file() {
        return Err("path is not a file".into());
    }
    if meta.len() > sp::MAX_FILE_BYTES {
        return Err("file is too large to check".into());
    }
    let text = codecraft_fs::read_text_file(&abs).map_err(|_| "file is not readable text".to_string())?;
    Ok((abs, text))
}

fn verify_draft(s: &mut Session, p: &Value) -> CmdResult {
    let root = spec_view::project_root(s)?;
    let name = req_str(p, "feature")?;
    if !sp::is_feature_name(name) {
        return Err(CommandError::BadParams(format!("`{name}` is not a feature name")));
    }
    let feature = sp::load_feature(&root.join(sp::SPEC_DIR).join(name))
        .ok_or_else(|| CommandError::BadParams(format!("no feature `{name}`")))?;
    let canonical_root = std::fs::canonicalize(&root).map_err(|e| CommandError::Failed(e.to_string()))?;

    let mut texts: BTreeMap<String, Result<(PathBuf, String), String>> = BTreeMap::new();
    let (mut without, mut not_ears, mut bad) = (Vec::new(), Vec::new(), Vec::new());
    let mut unchecked = 0usize;
    let mut checked_evidence: Vec<(&str, &sp::Evidence)> = Vec::new();
    for r in &feature.requirements {
        if r.inferred {
            if r.evidence.is_empty() {
                without.push(r.id.clone());
            }
            if r.ears == sp::EarsKind::Unstructured {
                not_ears.push(r.id.clone());
            }
        }
        for e in &r.evidence {
            if !texts.contains_key(&e.path) {
                if texts.len() >= MAX_VERIFY_FILES {
                    unchecked += 1;
                    continue;
                }
                texts.insert(e.path.clone(), evidence_text(&root, &canonical_root, &e.path));
            }
            let reason = match texts.get(&e.path) {
                Some(Err(why)) => Some(why.clone()),
                Some(Ok((abs, text))) => match e.symbol.as_deref() {
                    // Only the path is claimed.
                    None => None,
                    Some(sym) => match sp::insert_marker(text, abs, Some(sym), "REQ-0") {
                        Ok(_) => None,
                        Err(sp::SpecError::Invalid(m) | sp::SpecError::Io(m)) => Some(m),
                    },
                },
                None => None,
            };
            match reason {
                Some(reason) => {
                    bad.push(json!({ "id": r.id, "path": e.path, "symbol": e.symbol, "reason": reason }));
                }
                None => checked_evidence.push((r.id.as_str(), e)),
            }
        }
    }

    // Public items in the files the evidence points at, and which of them something covers.
    let files: Vec<(PathBuf, String)> =
        texts.values().filter_map(|t| t.as_ref().ok()).map(|(abs, text)| (abs.clone(), text.clone())).collect();
    let inv = sp::inventory(&files);
    let total = inv.public_items.len();
    let covered = inv
        .public_items
        .iter()
        .filter(|i| {
            i.covered
                || checked_evidence.iter().any(|(_, e)| {
                    e.symbol.as_deref().is_some_and(|sym| {
                        root.join(&e.path) == Path::new(&i.path) && words(sym).contains(i.item.name.as_str())
                    })
                })
        })
        .count();

    Ok(json!({
        "feature": feature.name,
        "requirements": feature.requirements.len(),
        "inferred": feature.requirements.iter().filter(|r| r.inferred).count(),
        "withoutEvidence": without,
        "badEvidence": bad,
        "notEars": not_ears,
        "coverage": { "covered": covered, "total": total },
        "unchecked": unchecked,
        "diagnostics": feature.diagnostics,
    }))
}

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "spec.bootstrap",
            "Draft Spec from Code…",
            None,
            "{path?: project-relative directory (default the project root; no `..`, no symlink out of the project, not specs/), feature?: name of specs/<feature>/ (default: slug of the directory's name), extend?: bool (add requirements for what is not covered yet to an existing feature; without it the feature must not exist), backend?, mode?: auto|ask|review (default review)} → {pending: true, feature, scope, backend, mode, extend} at once: the code is read on a worker thread, then the agent job `Draft spec: <feature>` is started with a brief built from the inventory (public items, tests, README headings; ids continue from the next free REQ number of all features). Read the outcome from spec.list: `bootstraps[]` and the feature's `bootstrapJob` carry {job, session, feature, scope, backend, mode, extend, counts: {files, publicItems, tests}, error}. Refused while a job for the feature is working. The agent writes only specs/<feature>/; CodeCraft creates nothing. Not callable by agents",
            Context::Global,
            has_project,
            bootstrap,
        ),
        spec(
            "spec.verifyDraft",
            "Verify Drafted Spec",
            None,
            "{feature} → {feature, requirements, inferred, withoutEvidence: [ids], badEvidence: [{id, path, symbol, reason}] (path missing or outside the project, symbol not found or ambiguous), notEars: [ids], coverage: {covered, total} (public items in the evidence files that a requirement's evidence or a `// spec:` reference covers), unchecked, diagnostics}. Reads at most 200 evidence files; never fails on bad content; starts no agent",
            Context::Global,
            has_project,
            verify_draft,
        ),
    ]
}
