//! Document viewer commands (PDF and DOCX tabs; `docview.rs`). They act on the active tab when it
//! is a viewer, or on `path` (an open document).

use std::path::PathBuf;

use serde_json::{Value, json};

use codecraft_workspace::DocId;

use crate::commands::{CmdResult, CommandSpec, Context, spec};
use crate::docview;
use crate::params::{opt_str, opt_usize};
use crate::{CommandError, Session};

const ZOOM_STEP: f32 = 1.25;

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "docview.state",
            "Document Viewer: State",
            None,
            "{path?} — the PDF/DOCX open in the active tab (or `path`): {path, kind: pdf|docx, title, pages, view: \
             {state: opening|ready|failed, message?}, zoom, warnings, rendered, failedPages, find}",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                s.docview.view(doc).map(docview::describe).ok_or_else(not_viewer)
            },
        ),
        spec("docview.zoomIn", "Zoom In (Document)", None, "{path?}", Context::Global, viewer_open, |s, p| zoom_by(s, p, ZOOM_STEP)),
        spec("docview.zoomOut", "Zoom Out (Document)", None, "{path?}", Context::Global, viewer_open, |s, p| zoom_by(s, p, 1.0 / ZOOM_STEP)),
        spec(
            "docview.zoom",
            "Set Document Zoom",
            None,
            "{zoom: number (1 = 100%), path?}",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                let zoom = p.get("zoom").and_then(Value::as_f64).ok_or_else(|| CommandError::BadParams("zoom is required".into()))?;
                docview::set_zoom(s, doc, zoom as f32);
                Ok(json!({ "zoom": s.docview.view(doc).map(|v| v.zoom) }))
            },
        ),
        spec(
            "docview.goToPage",
            "Go to Page (Document)",
            None,
            "{page: number (1-based), path?}",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                let page = opt_usize(p, "page")?.filter(|n| *n >= 1).ok_or_else(|| CommandError::BadParams("page (1-based) is required".into()))?;
                let v = s.docview.views.get_mut(&doc).ok_or_else(not_viewer)?;
                if page > v.pages.len() {
                    return Err(CommandError::BadParams(format!("the document has {} pages", v.pages.len())));
                }
                v.reveal_page = Some(page - 1);
                Ok(json!({ "page": page }))
            },
        ),
        spec(
            "docview.find",
            "Find in Document",
            None,
            "{query: string, path?} — case-insensitive; reads the pages' text in the background: call `docview.state` \
             until find.pendingPages is 0 → {matches, pendingPages}",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                let query = opt_str(p, "query").unwrap_or_default();
                docview::find(s, doc, query);
                let f = s.docview.view(doc).map(|v| v.find.clone()).unwrap_or_default();
                Ok(json!({ "matches": f.matches.len(), "pendingPages": f.pending_pages }))
            },
        ),
        spec("docview.findNext", "Next Match (Document)", None, "{path?}", Context::Global, viewer_open, |s, p| step(s, p, true)),
        spec("docview.findPrevious", "Previous Match (Document)", None, "{path?}", Context::Global, viewer_open, |s, p| step(s, p, false)),
        spec(
            "docview.pageText",
            "Copy Page Text (Document)",
            None,
            "{page: number (1-based), path?} → {text} once the page's text has been read, else {pending: true} (call again)",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                let page = opt_usize(p, "page")?.filter(|n| *n >= 1).ok_or_else(|| CommandError::BadParams("page (1-based) is required".into()))? - 1;
                let v = s.docview.view(doc).ok_or_else(not_viewer)?;
                if page >= v.pages.len() {
                    return Err(CommandError::BadParams(format!("the document has {} pages", v.pages.len())));
                }
                if let Some(text) = docview::page_text(v, page) {
                    return Ok(json!({ "text": text }));
                }
                docview::want_text(s, doc, page);
                Ok(json!({ "pending": true }))
            },
        ),
        spec(
            "docview.openExternal",
            "Open in PdfCraft / WordCraft",
            None,
            "{path?} — open the file in PdfCraft (PDF) or WordCraft (DOCX) to edit it, else in the default app; \
             the viewer reloads when the file changes",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                let path: PathBuf = s.docview.view(doc).map(|v| v.path.clone()).ok_or_else(not_viewer)?;
                let how = docview::open_external(&path).map_err(CommandError::Failed)?;
                s.status = format!("Opened {} in {}", path.display(), docview::editor_app(&path).1);
                Ok(json!({ "command": how }))
            },
        ),
        spec(
            "docview.reload",
            "Reload Document",
            None,
            "{path?} — read the file again (a new viewer helper)",
            Context::Global,
            viewer_open,
            |s, p| {
                let doc = target(s, p)?;
                docview::reload(s, doc);
                Ok(json!({ "reloaded": true }))
            },
        ),
    ]
}

fn not_viewer() -> CommandError {
    CommandError::Disabled("no PDF or DOCX is open in the document viewer".into())
}

fn viewer_open(s: &Session) -> Result<(), String> {
    if s.docview.views.is_empty() { Err("no PDF or DOCX is open".into()) } else { Ok(()) }
}

/// The document: `path` if given (must be open in the viewer), else the active tab's.
fn target(s: &Session, p: &Value) -> Result<DocId, CommandError> {
    if let Some(raw) = opt_str(p, "path") {
        let path = PathBuf::from(raw);
        return s.docview.views.iter().find(|(_, v)| v.path == path).map(|(d, _)| *d).ok_or_else(not_viewer);
    }
    let (_, od) = s.ws.active().ok_or_else(not_viewer)?;
    if od.viewer && s.docview.views.contains_key(&od.id) { Ok(od.id) } else { Err(not_viewer()) }
}

fn zoom_by(s: &mut Session, p: &Value, factor: f32) -> CmdResult {
    let doc = target(s, p)?;
    let zoom = s.docview.view(doc).map(|v| v.zoom).unwrap_or(1.0) * factor;
    docview::set_zoom(s, doc, zoom);
    Ok(json!({ "zoom": s.docview.view(doc).map(|v| v.zoom) }))
}

fn step(s: &mut Session, p: &Value, forward: bool) -> CmdResult {
    let doc = target(s, p)?;
    docview::find_step(s, doc, forward);
    let f = s.docview.view(doc).map(|v| v.find.clone()).unwrap_or_default();
    Ok(json!({ "current": f.current.map(|c| c + 1), "matches": f.matches.len(), "page": f.current.and_then(|c| f.matches.get(c)).map(|m| m.page + 1) }))
}
