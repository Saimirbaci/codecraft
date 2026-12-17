//! Terminal Mode commands: `view.terminalMode` and the `pane.*` commands that split, focus,
//! resize, swap, zoom, close and lay out the panes (see [`crate::panes`]).

use codecraft_workspace::panes::{Direction, PaneAxis, PaneLayout, PaneView};
use serde_json::{Value, json};

use crate::commands::{CmdResult, CommandError, CommandSpec, Context, always, ok, spec};
use crate::terminal::{self, NewTab};
use crate::{Session, panes};

/// How much one resize step moves a boundary (a share of the split).
const RESIZE_STEP: f32 = 0.05;

fn in_mode(s: &Session) -> Result<(), String> {
    if !s.panes.mode {
        return Err("Terminal Mode is off (View › Appearance › Terminal Mode)".into());
    }
    if s.panes.layout.is_empty() {
        return Err("no pane is open".into());
    }
    Ok(())
}

fn mode_on(s: &Session) -> Result<(), String> {
    if s.panes.mode { Ok(()) } else { Err("Terminal Mode is off (View › Appearance › Terminal Mode)".into()) }
}

fn failed(e: impl ToString) -> CommandError {
    CommandError::Failed(e.to_string())
}

fn bool_param(p: &Value, key: &str) -> Option<bool> {
    p.get(key).and_then(Value::as_bool)
}

pub(crate) fn specs() -> Vec<CommandSpec> {
    let mut v = vec![
        spec(
            "view.terminalMode",
            "Terminal Mode",
            Some("Ctrl+Cmd+T"),
            "{enabled?: bool} — show only a grid of terminal panes (toggles without `enabled`)",
            Context::Global,
            always,
            terminal_mode,
        ),
        spec("pane.splitRight", "Split Pane Right", None, "{} — a new terminal to the right of the focused pane", Context::Global, in_mode, |s, _| split(s, PaneAxis::Row)),
        spec("pane.splitDown", "Split Pane Down", None, "{} — a new terminal below the focused pane", Context::Global, in_mode, |s, _| split(s, PaneAxis::Column)),
        spec("pane.focusNext", "Next Pane", None, "{} — focus the next pane in reading order", Context::Global, in_mode, |s, _| cycle(s, true)),
        spec("pane.focusPrevious", "Previous Pane", None, "{} — focus the previous pane in reading order", Context::Global, in_mode, |s, _| cycle(s, false)),
        spec(
            "pane.focus",
            "Focus Pane",
            None,
            "{index?: int (1-based, reading order), pane?: int, direction?: left|right|up|down}",
            Context::Global,
            in_mode,
            focus,
        ),
        spec("pane.zoom", "Maximize Pane", None, "{enabled?: bool} — the focused pane fills the window (toggles)", Context::Global, in_mode, zoom),
        spec("pane.close", "Close Pane", None, "{pane?: int} — close the focused (or given) pane and what it shows", Context::Global, in_mode, close),
        spec("pane.equalize", "Equalize Pane Sizes", None, "{} — give every pane of each split the same share", Context::Global, in_mode, |s, _| {
            s.panes.layout.equalize();
            ok()
        }),
        spec(
            "pane.layout",
            "Pane Grid…",
            None,
            "{columns: int, rows?: int} — arrange the panes in a grid; opens terminals to fill `rows × columns`",
            Context::Global,
            mode_on,
            layout,
        ),
        spec("pane.tile", "Tile Panes", None, "{} — arrange the open panes in an even grid", Context::Global, in_mode, |s, _| {
            let n = s.panes.layout.len();
            arrange(s, PaneLayout::tile_columns(n), 0)
        }),
        spec("pane.list", "List Panes", None, "{} → {mode, zoomed, focus, panes: [{pane, index, view, title, focused, rect}], tree}", Context::Global, always, |s, _| {
            Ok(panes::describe(s))
        }),
        spec(
            "pane.broadcast",
            "Broadcast Input to All Panes",
            None,
            "{enabled?: bool} — keys typed in the focused terminal go to every terminal pane (toggles)",
            Context::Global,
            in_mode,
            |s, p| {
                s.panes.broadcast = bool_param(p, "enabled").unwrap_or(!s.panes.broadcast);
                Ok(json!({ "broadcast": s.panes.broadcast }))
            },
        ),
    ];
    for (id, label, dir) in [
        ("pane.focusLeft", "Focus Pane Left", Direction::Left),
        ("pane.focusRight", "Focus Pane Right", Direction::Right),
        ("pane.focusUp", "Focus Pane Above", Direction::Up),
        ("pane.focusDown", "Focus Pane Below", Direction::Down),
    ] {
        let mut c = spec(id, label, None, "{}", Context::Global, in_mode, |_, _| ok());
        c.run = match dir {
            Direction::Left => |s, _| focus_dir(s, Direction::Left),
            Direction::Right => |s, _| focus_dir(s, Direction::Right),
            Direction::Up => |s, _| focus_dir(s, Direction::Up),
            Direction::Down => |s, _| focus_dir(s, Direction::Down),
        };
        v.push(c);
    }
    for (id, label, dir) in [
        ("pane.resizeLeft", "Resize Pane Left", Direction::Left),
        ("pane.resizeRight", "Resize Pane Right", Direction::Right),
        ("pane.resizeUp", "Resize Pane Up", Direction::Up),
        ("pane.resizeDown", "Resize Pane Down", Direction::Down),
    ] {
        let mut c = spec(id, label, None, "{} — move the focused pane's nearest edge that way", Context::Global, in_mode, |_, _| ok());
        c.run = match dir {
            Direction::Left => |s, _| resize(s, Direction::Left),
            Direction::Right => |s, _| resize(s, Direction::Right),
            Direction::Up => |s, _| resize(s, Direction::Up),
            Direction::Down => |s, _| resize(s, Direction::Down),
        };
        v.push(c);
    }
    for (id, label, dir) in [
        ("pane.swapLeft", "Swap Pane Left", Direction::Left),
        ("pane.swapRight", "Swap Pane Right", Direction::Right),
        ("pane.swapUp", "Swap Pane Up", Direction::Up),
        ("pane.swapDown", "Swap Pane Down", Direction::Down),
    ] {
        let mut c = spec(id, label, None, "{} — exchange the focused pane with its neighbour", Context::Global, in_mode, |_, _| ok());
        c.run = match dir {
            Direction::Left => |s, _| swap(s, Direction::Left),
            Direction::Right => |s, _| swap(s, Direction::Right),
            Direction::Up => |s, _| swap(s, Direction::Up),
            Direction::Down => |s, _| swap(s, Direction::Down),
        };
        v.push(c);
    }
    for (id, label, cols, rows) in [
        ("pane.grid1x2", "Pane Grid 2 Side by Side", 2, 1),
        ("pane.grid2x2", "Pane Grid 2×2", 2, 2),
        ("pane.grid2x3", "Pane Grid 2×3", 3, 2),
        ("pane.grid3x3", "Pane Grid 3×3", 3, 3),
    ] {
        let mut c = spec(id, label, None, "{} — arrange the panes in this grid, opening terminals to fill it", Context::Global, mode_on, |_, _| ok());
        c.run = match (cols, rows) {
            (2, 1) => |s, _| arrange(s, 2, 1),
            (2, 2) => |s, _| arrange(s, 2, 2),
            (3, 2) => |s, _| arrange(s, 3, 2),
            _ => |s, _| arrange(s, 3, 3),
        };
        v.push(c);
    }
    v
}

fn terminal_mode(s: &mut Session, p: &Value) -> CmdResult {
    let on = bool_param(p, "enabled").unwrap_or(!s.panes.mode);
    if on && !s.panes.mode {
        if s.terminal.tabs.is_empty() {
            terminal::open(s, NewTab::default())?;
        }
        s.panes.mode = true;
        panes::sync(s);
        if let Some(id) = s.panes.layout.focus {
            panes::focus(s, id);
        }
    } else if !on {
        s.panes.mode = false;
        s.panes.layout.zoomed = false;
    }
    Ok(json!({ "mode": s.panes.mode }))
}

/// A new terminal for a pane, in the focused terminal's directory (a remote tab's new pane is a
/// shell on the same host).
fn new_terminal(s: &mut Session) -> Result<u64, CommandError> {
    let cwd = match s.panes.layout.focused().map(|p| p.view.clone()) {
        Some(PaneView::Terminal { tab }) => {
            s.terminal.tabs.iter().find(|t| t.id == tab).filter(|t| !t.remote).map(|t| t.cwd.clone())
        }
        _ => None,
    };
    terminal::open(s, NewTab { cwd, ..NewTab::default() })
}

fn split(s: &mut Session, axis: PaneAxis) -> CmdResult {
    let target = s.panes.layout.focus;
    let tab = new_terminal(s)?;
    let pane = s.panes.layout.add(PaneView::Terminal { tab }, target, axis);
    panes::focus(s, pane);
    Ok(json!({ "pane": pane, "tab": tab }))
}

fn cycle(s: &mut Session, forward: bool) -> CmdResult {
    let next = s.panes.layout.cycle(s.panes.layout.focus, forward).ok_or_else(|| failed("no pane is open"))?;
    panes::focus(s, next);
    Ok(json!({ "pane": next }))
}

fn focus_dir(s: &mut Session, dir: Direction) -> CmdResult {
    let from = s.panes.layout.focus.ok_or_else(|| failed("no pane has focus"))?;
    // No pane that way: stay (like tmux without wrapping).
    let Some(to) = s.panes.layout.neighbor(from, dir, s.panes.area) else { return Ok(json!({ "pane": from })) };
    // While maximized, the pane moved to is shown maximized instead.
    panes::focus(s, to);
    Ok(json!({ "pane": to }))
}

fn focus(s: &mut Session, p: &Value) -> CmdResult {
    if let Some(dir) = p.get("direction").and_then(Value::as_str) {
        let dir = Direction::parse(dir).ok_or_else(|| CommandError::BadParams("`direction` must be left, right, up or down".into()))?;
        return focus_dir(s, dir);
    }
    let id = if let Some(index) = p.get("index").and_then(Value::as_u64) {
        let panes = s.panes.layout.panes();
        let i = usize::try_from(index).ok().and_then(|i| i.checked_sub(1));
        i.and_then(|i| panes.get(i)).map(|p| p.id).ok_or_else(|| CommandError::BadParams(format!("no pane {index}")))?
    } else if let Some(id) = p.get("pane").and_then(Value::as_u64) {
        s.panes.layout.pane(id).map(|p| p.id).ok_or_else(|| CommandError::BadParams(format!("no pane {id}")))?
    } else {
        return Err(CommandError::BadParams("give `index`, `pane` or `direction`".into()));
    };
    panes::focus(s, id);
    Ok(json!({ "pane": id }))
}

fn zoom(s: &mut Session, p: &Value) -> CmdResult {
    s.panes.layout.zoomed = bool_param(p, "enabled").unwrap_or(!s.panes.layout.zoomed);
    if let Some(id) = s.panes.layout.focus {
        panes::focus(s, id);
    }
    Ok(json!({ "zoomed": s.panes.layout.zoomed }))
}

fn close(s: &mut Session, p: &Value) -> CmdResult {
    let id = match p.get("pane").and_then(Value::as_u64) {
        Some(id) => id,
        None => s.panes.layout.focus.ok_or_else(|| failed("no pane has focus"))?,
    };
    let view = s.panes.layout.pane(id).map(|p| p.view.clone()).ok_or_else(|| CommandError::BadParams(format!("no pane {id}")))?;
    match view {
        PaneView::Terminal { tab } => {
            if let Some(i) = s.terminal.index_of(tab) {
                terminal::close(s, i);
            }
        }
        PaneView::Web { page } => crate::web::close(s, page),
    }
    s.panes.layout.remove(id);
    if let Some(next) = s.panes.layout.focus {
        panes::focus(s, next);
    }
    panes::sync(s);
    Ok(json!({ "closed": id }))
}

fn resize(s: &mut Session, dir: Direction) -> CmdResult {
    let id = s.panes.layout.focus.ok_or_else(|| failed("no pane has focus"))?;
    Ok(json!({ "resized": s.panes.layout.resize(id, dir, RESIZE_STEP) }))
}

fn swap(s: &mut Session, dir: Direction) -> CmdResult {
    let from = s.panes.layout.focus.ok_or_else(|| failed("no pane has focus"))?;
    let Some(to) = s.panes.layout.neighbor(from, dir, s.panes.area) else { return Ok(json!({ "swapped": false })) };
    s.panes.layout.swap(from, to);
    // The focus moves with the view.
    panes::focus(s, to);
    Ok(json!({ "swapped": true }))
}

fn layout(s: &mut Session, p: &Value) -> CmdResult {
    let int = |key: &str| p.get(key).and_then(Value::as_u64).and_then(|n| usize::try_from(n).ok());
    let cols = int("columns").filter(|c| (1..=8).contains(c)).ok_or_else(|| CommandError::BadParams("`columns` must be 1 to 8".into()))?;
    let rows = match p.get("rows") {
        None | Some(Value::Null) => 0,
        Some(_) => int("rows").filter(|r| (1..=8).contains(r)).ok_or_else(|| CommandError::BadParams("`rows` must be 1 to 8".into()))?,
    };
    arrange(s, cols, rows)
}

/// Lay the panes out `cols` wide; with `rows`, open terminals until there are `rows × cols`
/// panes. More panes than cells add rows. The focused view keeps the focus.
fn arrange(s: &mut Session, cols: usize, rows: usize) -> CmdResult {
    let want = cols.saturating_mul(rows);
    let mut opened = 0;
    let mut error = None;
    while s.panes.layout.len() + opened < want {
        match new_terminal(s) {
            Ok(_) => opened += 1,
            Err(e) => {
                error = Some(e);
                break;
            }
        }
    }
    let focused = s.panes.layout.focused().map(|p| p.view.clone());
    let mut views: Vec<PaneView> = s.panes.layout.panes().iter().map(|p| p.view.clone()).collect();
    // The terminals just opened are not in the layout yet.
    for t in &s.terminal.tabs {
        let v = PaneView::Terminal { tab: t.id };
        if !views.contains(&v) {
            views.push(v);
        }
    }
    s.panes.layout.grid(views, cols);
    if let Some(id) = focused.and_then(|v| s.panes.layout.find(&v)) {
        panes::focus(s, id);
    } else if let Some(id) = s.panes.layout.focus {
        panes::focus(s, id);
    }
    if let Some(e) = error
        && opened == 0
        && want > s.panes.layout.len()
    {
        return Err(e);
    }
    Ok(json!({ "panes": s.panes.layout.len(), "opened": opened }))
}
