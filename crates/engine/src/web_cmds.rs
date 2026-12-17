//! Web pane commands: open a page in a pane, navigate, go back and forward, follow numbered
//! links, read a page as Markdown (for agents) and hand it to the system browser.

use codecraft_workspace::panes::PaneView;
use serde_json::{Value, json};

use crate::commands::{CmdResult, CommandError, CommandSpec, Context, always, spec};
use crate::{Effect, Session, panes, web};

fn failed(e: impl ToString) -> CommandError {
    CommandError::Failed(e.to_string())
}

fn focused_page(s: &Session) -> Option<u64> {
    match s.panes.layout.focused().map(|p| &p.view) {
        Some(PaneView::Web { page }) => Some(*page),
        _ => None,
    }
}

/// The `page` param, else the focused web pane.
fn target(s: &Session, p: &Value) -> Result<u64, CommandError> {
    match p.get("page").and_then(Value::as_u64) {
        Some(id) => s.web.page(id).map(|_| id).ok_or_else(|| CommandError::BadParams(format!("no web page {id}"))),
        None => focused_page(s).ok_or_else(|| failed("no web pane has focus (give `page`)")),
    }
}

fn address(p: &Value) -> Result<Option<codecraft_web::Url>, CommandError> {
    match p.get("url").and_then(Value::as_str).map(str::trim).filter(|u| !u.is_empty()) {
        Some(u) => codecraft_web::address(u).map(Some).map_err(|e| CommandError::BadParams(e.to_string())),
        None => Ok(None),
    }
}

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "web.open",
            "Open Web Page in Pane",
            None,
            "{url?: string (an address or search words), split?: bool} → {page, pane} — a web pane next to the focused pane (Terminal Mode turns on); without `url` the address bar takes focus",
            Context::Global,
            always,
            open,
        ),
        spec("web.navigate", "Go to Address", None, "{url: string, page?: int} — load an address or search in the web pane", Context::Global, always, |s, p| {
            let id = target(s, p)?;
            let url = address(p)?.ok_or_else(|| CommandError::BadParams("`url` is required".into()))?;
            web::navigate(s, id, url.clone(), true, false);
            Ok(json!({ "page": id, "url": url.to_string() }))
        }),
        spec("web.back", "Web Back", None, "{page?: int}", Context::Global, always, |s, p| {
            let id = target(s, p)?;
            Ok(json!({ "moved": web::step(s, id, -1) }))
        }),
        spec("web.forward", "Web Forward", None, "{page?: int}", Context::Global, always, |s, p| {
            let id = target(s, p)?;
            Ok(json!({ "moved": web::step(s, id, 1) }))
        }),
        spec("web.reload", "Reload Web Page", None, "{page?: int}", Context::Global, always, |s, p| {
            let id = target(s, p)?;
            let url = s.web.page(id).and_then(|w| codecraft_web::Url::parse(&w.url).ok()).ok_or_else(|| failed("nothing to reload"))?;
            web::navigate(s, id, url, false, true);
            Ok(json!({ "page": id }))
        }),
        spec(
            "web.read",
            "Read Web Page",
            None,
            "{page?: int} → {page, url, title, loading, error, markdown, links: [url], blocked}",
            Context::Global,
            always,
            |s, p| {
                let id = target(s, p)?;
                let w = s.web.page(id).ok_or_else(|| failed("no such page"))?;
                Ok(json!({
                    "page": id,
                    "url": w.url,
                    "title": w.title(),
                    "loading": w.loading,
                    "error": w.error,
                    "markdown": w.page.as_ref().map(|p| p.markdown()),
                    "links": w.page.as_ref().map(|p| p.links.clone()).unwrap_or_default(),
                    "blocked": w.page.as_ref().map(|p| p.blocked).unwrap_or(0),
                }))
            },
        ),
        spec(
            "web.followLink",
            "Follow Link",
            None,
            "{link: int (1-based, as numbered by link hints), page?: int, newPane?: bool}",
            Context::Global,
            always,
            follow,
        ),
        spec("web.openExternal", "Open Page in Browser", None, "{page?: int, url?: string} — the system browser (sites that need JavaScript or a login)", Context::Global, always, |s, p| {
            let url = match p.get("url").and_then(Value::as_str) {
                Some(u) => u.to_string(),
                None => {
                    let id = target(s, p)?;
                    s.web.page(id).map(|w| w.url.clone()).filter(|u| !u.is_empty()).ok_or_else(|| failed("the pane has no page"))?
                }
            };
            s.effects.push(Effect::OpenUrl(url.clone()));
            Ok(json!({ "url": url }))
        }),
        spec("web.toggleBlocking", "Block Ads and Trackers", None, "{enabled?: bool} — applies to pages loaded from now on (toggles)", Context::Global, always, |s, p| {
            s.web.blocking = p.get("enabled").and_then(Value::as_bool).unwrap_or(!s.web.blocking);
            Ok(json!({ "blocking": s.web.blocking }))
        }),
        spec("web.focusAddress", "Focus Address Bar", None, "{page?: int}", Context::Global, always, |s, p| {
            let id = target(s, p)?;
            if let Some(w) = s.web.page_mut(id) {
                w.focus_address = true;
            }
            Ok(json!({ "page": id }))
        }),
    ]
}

/// A new web pane beside the focused pane (Terminal Mode turns on; the terminals come along).
fn open(s: &mut Session, p: &Value) -> CmdResult {
    let url = address(p)?;
    let id = s.web.create();
    let target = s.panes.layout.focus;
    s.panes.mode = true;
    let axis = s.panes.split_axis(target);
    let pane = s.panes.layout.add(PaneView::Web { page: id }, target, axis);
    panes::sync(s);
    panes::focus(s, pane);
    if let Some(url) = url {
        web::navigate(s, id, url, true, false);
    }
    Ok(json!({ "page": id, "pane": pane }))
}

fn follow(s: &mut Session, p: &Value) -> CmdResult {
    let id = target(s, p)?;
    let n = p.get("link").and_then(Value::as_u64).ok_or_else(|| CommandError::BadParams("`link` is required".into()))?;
    let url = s
        .web
        .page(id)
        .and_then(|w| w.page.as_ref())
        .and_then(|page| usize::try_from(n).ok().and_then(|n| n.checked_sub(1)).and_then(|i| page.links.get(i)).cloned())
        .ok_or_else(|| CommandError::BadParams(format!("no link {n}")))?;
    let parsed = codecraft_web::Url::parse(&url).map_err(failed)?;
    if p.get("newPane").and_then(Value::as_bool).unwrap_or(false) {
        return open(s, &json!({ "url": url }));
    }
    web::navigate(s, id, parsed, true, false);
    Ok(json!({ "page": id, "url": url }))
}
