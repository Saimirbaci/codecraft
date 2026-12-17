//! Terminal Mode: the window shows only a grid of panes ([`codecraft_workspace::panes`]).
//!
//! Every terminal tab is a pane while the mode is on: [`sync`] adds a pane for each new tab
//! (next to the focused pane, split along its longer side) and drops the panes of closed tabs,
//! and the focused terminal pane is the active terminal tab, so the terminal's keyboard and
//! clipboard commands act on it. Closing the last pane leaves the mode.

use codecraft_workspace::panes::{PaneAxis, PaneId, PaneLayout, PaneRect, PaneView, PanesSnapshot};
use serde_json::{Value, json};

use crate::Session;

/// The gap between panes, in points (also the divider strip the UI drags).
pub const GAP: f32 = 4.0;

pub struct PaneState {
    /// Terminal Mode is on.
    pub mode: bool,
    pub layout: PaneLayout,
    /// The grid's area as the UI last laid it out (directions and automatic split axes use it).
    pub area: PaneRect,
    /// Keys and text typed in the focused terminal go to every terminal pane.
    pub broadcast: bool,
    /// The active terminal tab at the last sync (a tab switch moves the focus to its pane).
    last_active: Option<u64>,
}

impl Default for PaneState {
    fn default() -> Self {
        Self {
            mode: false,
            layout: PaneLayout::default(),
            area: PaneRect::new(0.0, 0.0, 1600.0, 1000.0),
            broadcast: false,
            last_active: None,
        }
    }
}

impl PaneState {
    /// Each pane's rectangle in the last known area.
    pub fn rects(&self) -> Vec<(PaneId, PaneRect)> {
        self.layout.rects(self.area, GAP)
    }

    /// The axis a new pane next to `id` should split along: the pane's longer side.
    pub fn split_axis(&self, id: Option<PaneId>) -> PaneAxis {
        let rect = id.and_then(|id| self.rects().into_iter().find(|(p, _)| *p == id).map(|(_, r)| r));
        match rect {
            // Terminal cells are about twice as tall as wide, so a pane splits sideways until it is
            // clearly narrower than tall.
            Some(r) if r.w < r.h * 1.2 => PaneAxis::Column,
            _ => PaneAxis::Row,
        }
    }
}

/// Bring the layout in line with the terminal tabs and the active tab. True if it changed.
pub(crate) fn sync(s: &mut Session) -> bool {
    if !s.panes.mode {
        return false;
    }
    let before = s.panes.layout.clone();
    let tabs: Vec<u64> = s.terminal.tabs.iter().map(|t| t.id).collect();
    let gone: Vec<PaneId> = s
        .panes
        .layout
        .panes()
        .iter()
        .filter(|p| match p.view {
            PaneView::Terminal { tab } => !tabs.contains(&tab),
            PaneView::Web { page } => s.web.page(page).is_none(),
        })
        .map(|p| p.id)
        .collect();
    for id in gone {
        s.panes.layout.remove(id);
    }
    let missing: Vec<PaneView> = tabs
        .iter()
        .map(|&tab| PaneView::Terminal { tab })
        .filter(|v| s.panes.layout.find(v).is_none())
        .collect();
    if s.panes.layout.is_empty() && missing.len() > 1 {
        let cols = PaneLayout::tile_columns(missing.len());
        s.panes.layout.grid(missing, cols);
    } else {
        for view in missing {
            let target = s.panes.layout.focus;
            let axis = s.panes.split_axis(target);
            let id = s.panes.layout.add(view, target, axis);
            if s.panes.layout.focus.is_none() {
                s.panes.layout.focus = Some(id);
            }
        }
    }
    if s.panes.layout.is_empty() {
        // The last pane closed: back to the IDE.
        s.panes.mode = false;
        s.panes.layout = PaneLayout::default();
        s.panes.last_active = None;
        return true;
    }
    // A tab switch (⇧⌘], a new tab, an agent) moves the focus to that tab's pane.
    let active = s.terminal.active_tab().map(|t| t.id);
    if active != s.panes.last_active {
        s.panes.last_active = active;
        if let Some(id) = active.and_then(|tab| s.panes.layout.find(&PaneView::Terminal { tab })) {
            s.panes.layout.focus = Some(id);
        }
    }
    if s.panes.layout.focused().is_none()
        && let Some(first) = s.panes.layout.panes().first().map(|p| p.id)
    {
        focus(s, first);
    }
    s.panes.layout != before
}

/// Focus a pane; a terminal pane's tab becomes the active tab and takes the keyboard.
pub(crate) fn focus(s: &mut Session, id: PaneId) -> bool {
    let Some(view) = s.panes.layout.pane(id).map(|p| p.view.clone()) else { return false };
    s.panes.layout.focus = Some(id);
    match view {
        PaneView::Terminal { tab } => {
            if let Some(i) = s.terminal.index_of(tab) {
                s.terminal.active = i;
                if let Some(t) = s.terminal.tabs.get_mut(i) {
                    t.bell = false;
                }
                s.terminal.focus_requested = true;
            }
            s.panes.last_active = Some(tab);
        }
        PaneView::Web { .. } => s.web.focus_requested = true,
    }
    true
}

/// The layout for agents: the panes in reading order with their views and rectangles.
pub(crate) fn describe(s: &Session) -> Value {
    let rects = s.panes.rects();
    let panes: Vec<Value> = s
        .panes
        .layout
        .panes()
        .iter()
        .enumerate()
        .map(|(i, p)| {
            let rect = rects.iter().find(|(id, _)| *id == p.id).map(|(_, r)| *r);
            let title = match p.view {
                PaneView::Terminal { tab } => s.terminal.tabs.iter().find(|t| t.id == tab).map(|t| t.title().to_string()),
                PaneView::Web { page } => s.web.page(page).map(|w| w.title()),
            };
            json!({
                "pane": p.id,
                "index": i + 1,
                "view": p.view,
                "title": title,
                "focused": s.panes.layout.focus == Some(p.id),
                "rect": rect,
            })
        })
        .collect();
    json!({
        "mode": s.panes.mode,
        "zoomed": s.panes.layout.zoomed,
        "broadcast": s.panes.broadcast,
        "focus": s.panes.layout.focus,
        "panes": panes,
        "tree": s.panes.layout.root,
    })
}

/// Terminal Mode for the session snapshot: terminal panes refer to the saved terminals by
/// index, web panes to `web` (panes of tabs that are not saved are left out).
pub(crate) fn snapshot(s: &Session) -> Option<PanesSnapshot> {
    if s.panes.layout.is_empty() {
        return None;
    }
    let saved = crate::terminal::snapshot_ids(s);
    let mut web = Vec::new();
    let mut layout = s.panes.layout.clone();
    layout.map_views(|v| match v {
        PaneView::Terminal { tab } => saved.iter().position(|t| t == tab).map(|i| PaneView::Terminal { tab: i as u64 }),
        PaneView::Web { page } => {
            let url = s.web.page(*page).map(|p| p.url.clone()).filter(|u| !u.is_empty())?;
            web.push(url);
            Some(PaneView::Web { page: (web.len() - 1) as u64 })
        }
    });
    (!layout.is_empty()).then_some(PanesSnapshot { mode: s.panes.mode, layout, web })
}

/// Bring Terminal Mode back from a snapshot: `ids` are the reopened terminals' ids by saved
/// index; web panes load their pages again.
pub(crate) fn restore(s: &mut Session, saved: &PanesSnapshot, ids: &[Option<u64>]) {
    let mut layout = saved.layout.clone();
    let mut pages = Vec::new();
    layout.map_views(|v| match v {
        PaneView::Terminal { tab } => {
            let i = usize::try_from(*tab).ok()?;
            ids.get(i).copied().flatten().map(|tab| PaneView::Terminal { tab })
        }
        PaneView::Web { page } => {
            let url = usize::try_from(*page).ok().and_then(|i| saved.web.get(i))?;
            let url = codecraft_web::Url::parse(url).ok()?;
            let id = s.web.create();
            pages.push((id, url));
            Some(PaneView::Web { page: id })
        }
    });
    if layout.is_empty() {
        return;
    }
    for (id, url) in pages {
        crate::web::navigate(s, id, url, true, false);
    }
    s.panes.layout = layout;
    s.panes.layout.zoomed = false;
    s.panes.mode = saved.mode;
    s.panes.last_active = None;
    sync(s);
}
