//! Refactor › Change Signature… (⌘F6): the dialog's state and the flow behind it. The language
//! server finds the function at the caret (on its definition or on a call) and its callers
//! through the call hierarchy; [`super::signature`] rewrites the text; the result is applied, or
//! opened in the refactoring preview when it spans files.

use std::collections::BTreeMap;
use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use codecraft_lsp::ResponseError;
use codecraft_lsp::lsp_types as lt;
use codecraft_text::Document;

use super::RefactorPending;
use super::signature::{self, NewParam, Signature, SignatureChange, Site};
use crate::{CommandError, Session, convert};

/// The Change Signature dialog.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ChangeSignatureDialog {
    /// The file of the definition.
    pub path: PathBuf,
    /// The signature as written.
    pub signature: Signature,
    /// The new parameters (in order) and return type, as edited.
    pub change: SignatureChange,
    /// Every call found, as `(file, range of the callee name)`; `None` while the search runs.
    pub calls: Option<Vec<CallSite>>,
    /// Why the search for calls failed.
    pub error: Option<String>,
    /// Where the definition's name is.
    pub name_range: lt::Range,
    #[serde(skip)]
    pub(crate) generation: u64,
    /// Apply as soon as the calls are known (`Some(preview)`): set when the command was given
    /// the new signature directly.
    #[serde(skip)]
    pub(crate) apply_when_ready: Option<bool>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallSite {
    pub path: PathBuf,
    pub range: lt::Range,
}

impl ChangeSignatureDialog {
    /// A dialog for `signature`, defined at `name_range` in `path`, unchanged so far; `calls`
    /// as the call hierarchy found them (`None`: still looking).
    pub fn new(path: PathBuf, signature: Signature, name_range: lt::Range, calls: Option<Vec<CallSite>>) -> Self {
        let change = SignatureChange::unchanged(&signature);
        Self { path, signature, change, calls, error: None, name_range, generation: 0, apply_when_ready: None }
    }

    /// The new signature as text.
    pub fn preview(&self) -> String {
        let params: Vec<signature::Param> = self
            .change
            .params
            .iter()
            .map(|p| signature::Param { name: p.name.trim().into(), ty: p.ty.trim().into() })
            .collect();
        self.signature.render(&params, &self.change.ret)
    }

    /// Whether `other` is a copy of this dialog (the same Change Signature run).
    pub fn generation_matches(&self, other: &Self) -> bool {
        self.generation == other.generation
    }

    /// Files the calls are in.
    pub fn call_files(&self) -> usize {
        self.calls.as_ref().map_or(0, |c| c.iter().map(|c| &c.path).collect::<std::collections::BTreeSet<_>>().len())
    }
}

/// Start Change Signature at the caret (or `{path, line, column}`). With `parameters` (and
/// optionally `returnType`, `preview`), the change is applied once the calls are found.
pub(crate) fn start(s: &mut Session, p: &Value) -> Result<(), CommandError> {
    let (_, path, _, pos) = super::position(s, p)?;
    let requested = requested_change(p)?;
    s.refactor.generation = s.refactor.generation.wrapping_add(1);
    let generation = s.refactor.generation;
    s.refactor.change_signature = None;
    s.refactor.signature_request = requested.map(|(change, preview)| (generation, change, preview));
    s.status = "Change Signature…".into();
    send_item(s, generation, path, pos, 0)
}

/// rust-analyzer answers "content modified" (-32801) to requests made right after an edit:
/// ask again, a few times.
const MAX_RETRIES: u8 = 5;
const CONTENT_MODIFIED: i64 = -32801;

fn send_item(
    s: &mut Session,
    generation: u64,
    path: PathBuf,
    pos: lt::Position,
    retries: u8,
) -> Result<(), CommandError> {
    let p = path.clone();
    s.lsp_send(
        |c| c.prepare_call_hierarchy(&p, pos.line, pos.character),
        crate::lsp::Pending::Refactor(RefactorPending::SignatureItem { generation, path, pos, retries }),
    )
}

fn send_callers(s: &mut Session, generation: u64, item: Value, retries: u8) -> Result<(), CommandError> {
    let i = item.clone();
    s.lsp_send(
        |c| c.call_hierarchy_incoming(i),
        crate::lsp::Pending::Refactor(RefactorPending::SignatureCallers { generation, item, retries }),
    )
}

/// `{parameters: [{name, type, from?, default?}], returnType?, preview?}` from the params, if
/// the caller gave the new signature.
fn requested_change(p: &Value) -> Result<Option<(RequestedChange, bool)>, CommandError> {
    let Some(params) = p.get("parameters") else { return Ok(None) };
    let params: Vec<NewParam> = serde_json::from_value(params.clone()).map_err(|e| {
        CommandError::BadParams(format!("parameters: {e} (expected [{{name, type, from?, default?}}])"))
    })?;
    let ret = match p.get("returnType") {
        None | Some(Value::Null) => None,
        Some(Value::String(r)) => Some(r.clone()),
        Some(_) => return Err(CommandError::BadParams("returnType must be a string".into())),
    };
    let preview = p.get("preview").and_then(Value::as_bool).unwrap_or(false);
    Ok(Some((RequestedChange { params, ret }, preview)))
}

/// A change given with the command (the return type defaults to the current one).
#[derive(Clone, Debug)]
pub(crate) struct RequestedChange {
    params: Vec<NewParam>,
    ret: Option<String>,
}

/// The function at the caret arrived: open the dialog and look for its callers.
pub(crate) fn on_item(
    s: &mut Session,
    generation: u64,
    (path, pos, retries): (PathBuf, lt::Position, u8),
    result: Result<Value, ResponseError>,
) {
    if s.refactor.generation != generation {
        return;
    }
    let item = match result {
        Err(e) if e.code == CONTENT_MODIFIED && retries < MAX_RETRIES => {
            if let Err(e) = send_item(s, generation, path, pos, retries + 1) {
                fail(s, &e.to_string());
            }
            return;
        }
        Ok(v) => v.as_array().and_then(|a| a.first().cloned()),
        Err(e) => return fail(s, &e.message),
    };
    let Some(item) = item else {
        return fail(s, "put the caret on a function or on a call of one");
    };
    let found = (|| {
        let uri: lt::Uri = item.get("uri")?.as_str()?.parse().ok()?;
        let path = codecraft_lsp::uri_to_path(&uri)?;
        let range: lt::Range = serde_json::from_value(item.get("selectionRange")?.clone()).ok()?;
        Some((path, range))
    })();
    let Some((path, name_range)) = found else {
        return fail(s, "the language server did not say where the function is");
    };
    let Some(text) = s.current_text(&path) else { return fail(s, &format!("cannot read {}", path.display())) };
    let Some(at) = byte_at(&text, &name_range.start) else {
        return fail(s, "the function is not where the server says");
    };
    let sig = match signature::parse_signature(&text, at) {
        Ok(sig) => sig,
        Err(e) => return fail(s, &e),
    };
    let mut change = SignatureChange::unchanged(&sig);
    let mut apply_when_ready = None;
    if let Some((g, requested, preview)) = s.refactor.signature_request.take()
        && g == generation
    {
        change.params = requested.params;
        if let Some(ret) = requested.ret {
            change.ret = ret;
        }
        apply_when_ready = Some(preview);
    }
    s.status.clear();
    s.refactor.change_signature = Some(ChangeSignatureDialog {
        path,
        signature: sig,
        change,
        calls: None,
        error: None,
        name_range,
        generation,
        apply_when_ready,
    });
    if let Err(e) = send_callers(s, generation, item, 0)
        && let Some(d) = s.refactor.change_signature.as_mut()
    {
        d.error = Some(e.to_string());
    }
}

/// The callers arrived.
pub(crate) fn on_callers(
    s: &mut Session,
    generation: u64,
    (item, retries): (Value, u8),
    result: Result<Value, ResponseError>,
) {
    if !s.refactor.change_signature.as_ref().is_some_and(|d| d.generation == generation) {
        return;
    }
    if let Err(e) = &result
        && e.code == CONTENT_MODIFIED
        && retries < MAX_RETRIES
    {
        if let Err(e) = send_callers(s, generation, item, retries + 1)
            && let Some(d) = s.refactor.change_signature.as_mut()
        {
            d.error = Some(e.to_string());
            d.calls = Some(Vec::new());
        }
        return;
    }
    let Some(d) = s.refactor.change_signature.as_mut() else { return };
    let value = match result {
        Ok(v) => v,
        Err(e) => {
            d.error = Some(format!("cannot find the calls: {}", e.message));
            d.calls = Some(Vec::new());
            return;
        }
    };
    let mut calls = Vec::new();
    for call in value.as_array().into_iter().flatten() {
        let Some(path) = call
            .get("from")
            .and_then(|f| f.get("uri"))
            .and_then(Value::as_str)
            .and_then(|u| u.parse::<lt::Uri>().ok())
            .and_then(|u| codecraft_lsp::uri_to_path(&u))
        else {
            continue;
        };
        let ranges: Vec<lt::Range> =
            call.get("fromRanges").and_then(|r| serde_json::from_value(r.clone()).ok()).unwrap_or_default();
        calls.extend(ranges.into_iter().map(|range| CallSite { path: path.clone(), range }));
    }
    calls.sort_by(|a, b| {
        (&a.path, a.range.start.line, a.range.start.character).cmp(&(
            &b.path,
            b.range.start.line,
            b.range.start.character,
        ))
    });
    calls.dedup();
    d.calls = Some(calls);
    if let Some(preview) = d.apply_when_ready.take() {
        let change = d.change.clone();
        if let Err(e) = apply(s, Some(change), preview) {
            s.status = format!("Change Signature: {e}");
        }
    }
}

/// Apply the dialog's change (or `change`), or open it in the preview (`preview`, or when it
/// spans files). Returns the number of calls updated.
// `lt::WorkspaceEdit::changes` is a map keyed by `Uri` (hashed by its text).
#[allow(clippy::mutable_key_type)]
pub(crate) fn apply(s: &mut Session, change: Option<SignatureChange>, preview: bool) -> Result<usize, CommandError> {
    let d = s
        .refactor
        .change_signature
        .as_mut()
        .ok_or_else(|| CommandError::Failed("no Change Signature dialog is open".into()))?;
    if let Some(change) = change {
        d.change = change;
    }
    let d = d.clone();
    let Some(calls) = d.calls.clone() else {
        return Err(CommandError::Failed("still looking for the calls: try again in a moment".into()));
    };
    d.change.validate(&d.signature).map_err(CommandError::Failed)?;
    let mut sites: BTreeMap<PathBuf, Vec<lt::Position>> = BTreeMap::new();
    sites.entry(d.path.clone()).or_default();
    for c in &calls {
        sites.entry(c.path.clone()).or_default().push(c.range.start);
    }
    let mut changes: std::collections::HashMap<lt::Uri, Vec<lt::TextEdit>> = std::collections::HashMap::new();
    let (mut updated, mut skipped) = (0usize, 0usize);
    for (path, starts) in &sites {
        let text =
            s.current_text(path).ok_or_else(|| CommandError::Failed(format!("cannot read {}", path.display())))?;
        let mut list: Vec<Site> = starts.iter().filter_map(|p| byte_at(&text, p)).map(Site::Call).collect();
        skipped += starts.len() - list.len();
        if *path == d.path {
            let at = byte_at(&text, &d.name_range.start)
                .ok_or_else(|| CommandError::Failed("the function moved: run Change Signature again".into()))?;
            list.push(Site::Definition(at));
        }
        let out = signature::rewrite(&text, &d.signature, &d.change, &list).map_err(CommandError::Failed)?;
        updated += out.calls;
        skipped += out.skipped.len();
        if let Some((range, new_text)) = signature::minimal_edit(&text, &out.text) {
            let doc = Document::from_text(&text);
            let uri = codecraft_lsp::path_to_uri(path).map_err(|e| CommandError::Failed(e.to_string()))?;
            changes.entry(uri).or_default().push(lt::TextEdit { range: convert::lsp_range(&doc, range), new_text });
        }
    }
    let edit = lt::WorkspaceEdit { changes: Some(changes), ..Default::default() };
    super::apply_or_preview(s, "Change Signature", &edit, preview)?;
    s.refactor.change_signature = None;
    let mut msg = format!("Change Signature: updated the definition and {updated} call(s)");
    if skipped > 0 {
        msg.push_str(&format!("; {skipped} use(s) left as they were (not calls, or too few arguments)"));
    }
    if s.refactor.preview.is_some() {
        msg = format!(
            "Change Signature: review {} file(s), then Apply",
            s.refactor.preview.as_ref().map_or(0, |p| p.files())
        );
    }
    s.status = msg;
    Ok(updated)
}

fn fail(s: &mut Session, message: &str) {
    s.refactor.change_signature = None;
    s.refactor.signature_request = None;
    super::cannot("Change Signature", s, message);
}

/// The byte offset of an LSP position in `text`.
fn byte_at(text: &str, pos: &lt::Position) -> Option<usize> {
    let doc = Document::from_text(text);
    if pos.line as usize >= doc.len_lines() {
        return None;
    }
    let chars = convert::from_lsp_pos(&doc, pos);
    Some(text.char_indices().nth(chars).map_or(text.len(), |(b, _)| b))
}
