//! Spec View: the human steps after a spec was inferred from code, and the spec settings.
//!
//! * `spec.link`: put `// spec: REQ-n` into the code each requirement's evidence points at
//!   (CodeCraft places the marker, an agent never edits code for this);
//! * `spec.confirm`: a human decision that inferred requirements are right: drop the
//!   `[inferred]` tag and record them as in sync (human only: agents may not run it);
//! * `spec.config` / `spec.setConfig`: `specs/config.toml`.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::de::DeserializeOwned;
use serde_json::{Value, json};

use codecraft_spec as sp;

use crate::commands::{CmdResult, CommandSpec, Context, always, has_project, spec};
use crate::params::{opt_str, req_str};
use crate::spec_view::{current_text, named_feature, record_synced, project_root, require_scan, write_spec_file};
use crate::{CommandError, Session};

/// Most evidence items one `spec.link` call works through.
const MAX_LINKS: usize = 2000;

// ---------------------------------------------------------------- config

fn config_path(root: &Path) -> PathBuf {
    root.join(sp::SPEC_DIR).join(sp::CONFIG_FILE)
}

/// Read at most the cap plus one byte of a file; `None` when it cannot be read.
fn read_capped(path: &Path) -> Option<String> {
    let file = std::fs::File::open(path).ok()?;
    let mut bytes = Vec::new();
    file.take(64 * 1024 + 1).read_to_end(&mut bytes).ok()?;
    Some(String::from_utf8_lossy(&bytes).into_owned())
}

/// The project's spec settings as `{mode, verification, autonomy, maxRounds, exists, path}`.
/// Defaults when the file is missing or unreadable; never fails.
pub(crate) fn config_json(root: Option<&Path>) -> Value {
    let (config, exists, path) = match root {
        Some(root) => {
            let path = config_path(root);
            let text = read_capped(&path);
            (text.as_deref().map(sp::parse_config).unwrap_or_default(), text.is_some(), Some(path))
        }
        None => (sp::SpecConfig::default(), false, None),
    };
    let mut v = serde_json::to_value(config).unwrap_or_else(|_| json!({}));
    if let Some(o) = v.as_object_mut() {
        o.insert("exists".into(), json!(exists));
        o.insert("path".into(), json!(path));
    }
    v
}

fn enum_param<T: DeserializeOwned>(p: &Value, key: &str, allowed: &str) -> Result<Option<T>, CommandError> {
    let bad = |shown: String| CommandError::BadParams(format!("`{key}` is {allowed}, not {shown}"));
    match p.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => serde_json::from_value(json!(s)).map(Some).map_err(|_| bad(format!("`{s}`"))),
        Some(other) => Err(bad(other.to_string())),
    }
}

fn set_config(s: &mut Session, p: &Value) -> CmdResult {
    let root = project_root(s)?;
    let mode = enum_param::<sp::Mode>(p, "mode", "off, assist or driven")?;
    let verification = enum_param::<sp::Verification>(p, "verification", "tests, strong or formal")?;
    let autonomy = enum_param::<sp::Autonomy>(p, "autonomy", "manual, guided or autonomous")?;
    let rounds = match p.get("maxRounds") {
        None | Some(Value::Null) => None,
        Some(v) => match v.as_u64().filter(|n| (1..=10).contains(n)).and_then(|n| u32::try_from(n).ok()) {
            Some(n) => Some(n),
            None => {
                return Err(CommandError::BadParams(format!("`maxRounds` is a whole number from 1 to 10, not {v}")));
            }
        },
    };
    if mode.is_none() && verification.is_none() && autonomy.is_none() && rounds.is_none() {
        return Err(CommandError::BadParams("pass `mode`, `verification`, `autonomy` and/or `maxRounds`".into()));
    }
    let path = config_path(&root);
    // Never write through a link, nor into a `specs/` that leads out of the project.
    if std::fs::symlink_metadata(&path).is_ok_and(|m| !m.file_type().is_file()) {
        return Err(CommandError::Failed(format!("{} is not a regular file", path.display())));
    }
    if let (Ok(dir), Ok(base)) = (std::fs::canonicalize(root.join(sp::SPEC_DIR)), std::fs::canonicalize(&root))
        && !dir.starts_with(&base)
    {
        return Err(CommandError::Failed("specs/ leads out of the project".into()));
    }
    let mut config = read_capped(&path).as_deref().map(sp::parse_config).unwrap_or_default();
    config.mode = mode.unwrap_or(config.mode);
    config.verification = verification.unwrap_or(config.verification);
    config.autonomy = autonomy.unwrap_or(config.autonomy);
    config.max_rounds = rounds.unwrap_or(config.max_rounds);
    crate::ide_server::apply_edit(s, &path, &sp::render_config(&config)).map_err(CommandError::Failed)?;
    s.status = "Saved specs/config.toml".into();
    Ok(config_json(Some(&root)))
}

// ---------------------------------------------------------------- link

/// The reason `rel` (an evidence path) may not be written, or its absolute path and the one
/// to look the open document up by.
fn safe_code_path(root: &Path, rel: &str) -> Result<PathBuf, String> {
    let p = Path::new(rel);
    if rel.trim().is_empty() || rel.contains('\0') {
        return Err("the evidence path is empty".into());
    }
    if p.is_absolute() {
        return Err("the path is absolute; evidence paths are relative to the project".into());
    }
    if !p.components().all(|c| matches!(c, Component::Normal(_))) {
        return Err("the path leaves the project (`..`) or is not a plain relative path".into());
    }
    let private = |q: &Path| {
        q.components().next().is_some_and(|c| {
            let c = c.as_os_str().to_string_lossy();
            c.eq_ignore_ascii_case(sp::SPEC_DIR) || c.eq_ignore_ascii_case(".codecraft")
        })
    };
    if private(p) {
        return Err("code is not linked inside specs/ or .codecraft/".into());
    }
    let joined = root.join(p);
    let meta = std::fs::symlink_metadata(&joined).map_err(|_| "the file does not exist".to_string())?;
    let real = std::fs::canonicalize(&joined).map_err(|e| format!("cannot resolve the path: {e}"))?;
    let base = std::fs::canonicalize(root).map_err(|e| format!("cannot resolve the project: {e}"))?;
    let inside = real.strip_prefix(&base).map_err(|_| "the path leads out of the project (symlink)".to_string())?;
    if private(inside) {
        return Err("code is not linked inside specs/ or .codecraft/".into());
    }
    if !real.is_file() {
        return Err("not a file".into());
    }
    if meta.file_type().is_symlink() {
        // A link that stays inside the project: edit the file it names, not the link.
        return Ok(base.join(inside));
    }
    Ok(joined)
}

struct Task {
    id: String,
    path: String,
    symbol: Option<String>,
}

fn entry(t: &Task) -> Value {
    json!({ "id": t.id, "path": t.path, "symbol": t.symbol })
}

fn skipped(t: &Task, reason: impl Into<String>) -> Value {
    json!({ "id": t.id, "path": t.path, "symbol": t.symbol, "reason": reason.into() })
}

/// Link one file: every marker is inserted into the running text and the file is written once.
fn link_file(
    s: &mut Session,
    root: &Path,
    rel: &str,
    tasks: &[Task],
    out: &mut (Vec<Value>, Vec<Value>, Vec<Value>),
) -> Option<PathBuf> {
    let (linked, already, skips) = out;
    let path = match safe_code_path(root, rel) {
        Ok(p) => p,
        Err(why) => {
            skips.extend(tasks.iter().map(|t| skipped(t, why.clone())));
            return None;
        }
    };
    // The open document (unsaved edits included) wins over the disk.
    let open = s.ws.doc_by_path(&path).is_some();
    if !open && std::fs::metadata(&path).is_ok_and(|m| m.len() > sp::MAX_FILE_BYTES) {
        skips.extend(tasks.iter().map(|t| skipped(t, "the file is too large")));
        return None;
    }
    let original = match current_text(s, &path) {
        Ok(t) if t.len() as u64 <= sp::MAX_FILE_BYTES => t,
        Ok(_) => {
            skips.extend(tasks.iter().map(|t| skipped(t, "the file is too large")));
            return None;
        }
        Err(e) => {
            skips.extend(tasks.iter().map(|t| skipped(t, e.to_string())));
            return None;
        }
    };
    let mut text = original.clone();
    let mut done: Vec<&Task> = Vec::new();
    for t in tasks {
        let placed = sp::insert_marker(&text, Path::new(rel), t.symbol.as_deref(), &t.id).or_else(|e| {
            // Evidence may read `fn sign_in`: the keyword and the name, which is not a signature.
            match bare_name(t.symbol.as_deref()) {
                Some(name) => sp::insert_marker(&text, Path::new(rel), Some(name), &t.id),
                None => Err(e),
            }
        });
        match placed {
            Ok(next) if next == text => already.push(entry(t)),
            Ok(next) => {
                text = next;
                done.push(t);
            }
            Err(e) => skips.push(skipped(t, error_message(&e))),
        }
    }
    if text == original {
        return None;
    }
    match crate::ide_server::apply_edit(s, &path, &text) {
        Ok(()) => {
            linked.extend(done.iter().map(|t| entry(t)));
            Some(path)
        }
        Err(e) => {
            skips.extend(done.iter().map(|t| skipped(t, format!("cannot write the file: {e}"))));
            None
        }
    }
}

/// The name of a `<keyword> <name>` symbol such as `fn sign_in` or `pub struct User`.
fn bare_name(symbol: Option<&str>) -> Option<&str> {
    let words: Vec<&str> = symbol?.split_whitespace().collect();
    let name = words.last().copied()?;
    let plain = |w: &str| !w.is_empty() && w.chars().all(|c| c.is_alphanumeric() || c == '_' || c == '$');
    (words.len() > 1 && words.len() <= 4 && words.iter().all(|w| plain(w))).then_some(name)
}

fn error_message(e: &sp::SpecError) -> String {
    match e {
        sp::SpecError::Invalid(m) | sp::SpecError::Io(m) => m.clone(),
    }
}

fn link(s: &mut Session, p: &Value) -> CmdResult {
    let root = project_root(s)?;
    require_scan(s)?;
    let f = named_feature(s, p)?;
    let name = f.name.clone();
    let wanted = opt_str(p, "id");
    let reqs: Vec<&sp::Requirement> = match wanted {
        Some(id) => {
            let r =
                f.requirement(id).ok_or_else(|| CommandError::BadParams(format!("{name} has no requirement {id}")))?;
            if r.evidence.is_empty() {
                return Err(CommandError::BadParams(format!("{id} has no evidence to link from")));
            }
            vec![r]
        }
        None => f.requirements.iter().filter(|r| !r.evidence.is_empty()).collect(),
    };
    let mut by_file: BTreeMap<String, Vec<Task>> = BTreeMap::new();
    let mut count = 0usize;
    let mut out = (Vec::new(), Vec::new(), Vec::new());
    for r in reqs {
        for ev in &r.evidence {
            count += 1;
            let t = Task { id: r.id.clone(), path: ev.path.clone(), symbol: ev.symbol.clone() };
            if count > MAX_LINKS {
                out.2.push(skipped(&t, "too many evidence items in one call"));
            } else {
                by_file.entry(ev.path.clone()).or_default().push(t);
            }
        }
    }
    let mut changed = Vec::new();
    for (rel, tasks) in &by_file {
        changed.extend(link_file(s, &root, rel, tasks, &mut out));
    }
    if !changed.is_empty() {
        // What the watcher would report: the view shows the new links.
        crate::spec_view::files_changed(s, &changed);
    }
    let (linked, already, skips) = out;
    s.status = format!("Linked {} reference{}", linked.len(), if linked.len() == 1 { "" } else { "s" });
    Ok(json!({ "feature": name, "linked": linked, "alreadyLinked": already, "skipped": skips }))
}

// ---------------------------------------------------------------- confirm

fn confirm(s: &mut Session, p: &Value) -> CmdResult {
    project_root(s)?;
    let name = req_str(p, "feature")?;
    if !sp::is_feature_name(name) {
        return Err(CommandError::BadParams(format!("`{name}` is not a feature name")));
    }
    // Recording the sync needs the scan: fail before the first edit, not after.
    require_scan(s)?;
    let f = named_feature(s, p)?;
    let path =
        f.requirements_file.clone().ok_or_else(|| CommandError::Failed(format!("{name} has no requirements.md")))?;
    let mut text = current_text(s, &path)?;
    let doc = sp::parse_requirements(&text);
    let ids: Vec<String> = match opt_str(p, "id") {
        Some(id) => match doc.requirements.iter().find(|r| r.id == id) {
            None => return Err(CommandError::BadParams(format!("{name} has no requirement {id}"))),
            Some(r) if !r.inferred => return Err(CommandError::BadParams(format!("{id} is not inferred"))),
            Some(_) => vec![id.to_string()],
        },
        None => doc.requirements.iter().filter(|r| r.inferred).map(|r| r.id.clone()).collect(),
    };
    let mut confirmed = Vec::new();
    for id in &ids {
        let next = sp::confirm_requirement(&text, id).map_err(|e| CommandError::BadParams(error_message(&e)))?;
        write_spec_file(s, &path, &next)?;
        text = next;
        confirmed.push(id.clone());
    }
    // Record them as implemented, as `spec.markSynced` does (the files are on disk by now).
    for id in &confirmed {
        record_synced(s, &json!({ "feature": name, "id": id }))?;
    }
    s.status = format!("Confirmed {} requirement{}", confirmed.len(), if confirmed.len() == 1 { "" } else { "s" });
    Ok(json!({ "confirmed": confirmed, "feature": name }))
}

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "spec.link",
            "Link Requirement Evidence",
            None,
            "{feature, id?} → {feature, linked: [{id, path, symbol}], alreadyLinked: [...], skipped: [{id, path, symbol, reason}]} — puts `// spec: <id>` above the item each evidence entry of the requirement (or of every requirement of the feature that has evidence) names, above its attributes and doc comments. Evidence paths are relative to the project and may not leave it (`..`, absolute, symlinks), nor point into specs/ or .codecraft/. Goes through the open editor when the file is open (one undo step per file, saved). Never guesses: a missing or ambiguous symbol, an unknown language or an unreadable file is skipped with the reason and the others still run. Fails while the scan runs",
            Context::Global,
            has_project,
            link,
        ),
        spec(
            "spec.confirm",
            "Confirm Inferred Requirements",
            None,
            "{feature, id?} → {confirmed: [ids], feature} — a human decision that inferred requirements are right: removes the `[inferred]` tag (one edit each, through the open editor when the file is open) and records them as in sync like spec.markSynced. `id` must be inferred; without it every inferred requirement of the feature. Agents may not run it. Fails while the scan runs",
            Context::Global,
            has_project,
            confirm,
        ),
        spec(
            "spec.config",
            "Spec Settings",
            None,
            "→ {mode: off|assist|driven, verification: tests|strong|formal, autonomy: manual|guided|autonomous, maxRounds, exists, path} — specs/config.toml; the defaults when it is missing or unreadable",
            Context::Global,
            always,
            |s, _| -> CmdResult { Ok(config_json(s.ws.project.as_ref().map(|p| p.root.as_path()))) },
        ),
        spec(
            "spec.setConfig",
            "Change Spec Settings",
            None,
            "{mode?, verification?, autonomy?, maxRounds? (1-10)} → the new config (see spec.config) — merges into specs/config.toml and writes it atomically (through the editor when the file is open). Agents may not run it",
            Context::Global,
            has_project,
            set_config,
        ),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn evidence_paths_that_leave_the_project_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let root = std::fs::canonicalize(dir.path()).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::create_dir_all(root.join("specs")).unwrap();
        std::fs::write(root.join("src/a.rs"), "fn a() {}\n").unwrap();
        std::fs::write(root.join("specs/x.rs"), "").unwrap();
        assert!(safe_code_path(&root, "src/a.rs").is_ok());
        for bad in [
            "",
            "../x.rs",
            "src/../../x.rs",
            "/etc/passwd",
            "specs/x.rs",
            "./specs/x.rs",
            ".codecraft/a.rs",
            "src",
            "nope.rs",
            "a\0b",
        ] {
            assert!(safe_code_path(&root, bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn config_json_defaults_when_there_is_no_project_or_file() {
        let v = config_json(None);
        assert_eq!(
            (v["mode"].as_str(), v["maxRounds"].as_u64(), v["exists"].as_bool()),
            (Some("off"), Some(3), Some(false))
        );
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(config_json(Some(dir.path()))["exists"], json!(false));
    }

    #[test]
    fn config_json_survives_a_hostile_file() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("specs")).unwrap();
        std::fs::write(dir.path().join("specs/config.toml"), [0xff_u8, 0x00, b'=', b'\n'].repeat(100_000)).unwrap();
        let v = config_json(Some(dir.path()));
        assert_eq!(v["mode"], "off");
        assert_eq!(v["exists"], json!(true));
        // A directory where the file should be.
        let other = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(other.path().join("specs/config.toml")).unwrap();
        assert_eq!(config_json(Some(other.path()))["exists"], json!(false));
    }
}
