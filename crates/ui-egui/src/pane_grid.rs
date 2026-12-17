//! Terminal Mode: the window is a grid of panes (`Session::panes`). A strip of layout buttons,
//! then the panes, each with a header (number, title, close) and its view: the focused terminal
//! is fully interactive, the others are painted from their last snapshot. Dividers drag; holding
//! ⌘ shows each pane's number for ⌘1…9.

use egui::{Align2, FontId, Key, Modifiers, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::panes::GAP;
use codecraft_engine::terminal::TabStatus;
use codecraft_engine::workspace::panes::{PaneAxis, PaneRect, PaneView};

use crate::{UiState, run_command, terminal_panel, web_ui};

const STRIP_H: f32 = 26.0;
const HEADER_H: f32 = 20.0;

/// The keyboard shortcuts of Terminal Mode, shown by the strip's "?".
pub(crate) const SHORTCUTS: &[(&str, &str)] = &[
    ("⌘D / ⇧⌘D", "Split right / down (a new terminal)"),
    ("⌘⌥ ← → ↑ ↓", "Focus the pane that way"),
    ("⌘1 … ⌘9", "Focus pane 1…9 (hold ⌘ to see the numbers)"),
    ("⌘] / ⌘[", "Next / previous pane"),
    ("⇧⌘↩", "Maximize / restore the focused pane"),
    ("⌃⌘ ← → ↑ ↓", "Resize the focused pane"),
    ("⇧⌘⌥ ← → ↑ ↓", "Swap with the pane that way"),
    ("⌥⌘I", "Broadcast typing to all terminal panes"),
    ("⌘L", "Web: the address bar (a new web pane from a terminal)"),
    ("f / ⇧F", "Web: number the links; type a number to follow (⇧F: new pane)"),
    ("j k ␣ g G", "Web: scroll; H / L back / forward; ⇧O system browser"),
    ("⌘W", "Close the focused pane"),
    ("⌃⌘T", "Leave Terminal Mode"),
];

/// The command a key runs in Terminal Mode (all of them use ⌘, so shells keep Ctrl and Alt).
pub(crate) fn shortcut(s: &Session, key: Key, m: &Modifiers) -> Option<(&'static str, Value)> {
    if !s.panes.mode || !m.command {
        return None;
    }
    let dir = match key {
        Key::ArrowLeft => Some("Left"),
        Key::ArrowRight => Some("Right"),
        Key::ArrowUp => Some("Up"),
        Key::ArrowDown => Some("Down"),
        _ => None,
    };
    if let Some(dir) = dir {
        let id = match (m.alt, m.ctrl, m.shift) {
            (true, false, false) => focus_id(dir),
            (false, true, false) => resize_id(dir),
            (true, false, true) => swap_id(dir),
            _ => return None,
        };
        return Some((id, Value::Null));
    }
    let digit = match key {
        Key::Num1 => Some(1),
        Key::Num2 => Some(2),
        Key::Num3 => Some(3),
        Key::Num4 => Some(4),
        Key::Num5 => Some(5),
        Key::Num6 => Some(6),
        Key::Num7 => Some(7),
        Key::Num8 => Some(8),
        Key::Num9 => Some(9),
        _ => None,
    };
    Some(match (key, m.alt, m.ctrl, m.shift) {
        (_, false, false, false) if digit.is_some() => ("pane.focus", json!({ "index": digit })),
        (Key::D, false, false, false) => ("pane.splitRight", Value::Null),
        (Key::D, false, false, true) => ("pane.splitDown", Value::Null),
        (Key::CloseBracket, false, false, false) => ("pane.focusNext", Value::Null),
        (Key::OpenBracket, false, false, false) => ("pane.focusPrevious", Value::Null),
        (Key::Enter, false, false, true) => ("pane.zoom", Value::Null),
        (Key::I, true, false, false) => ("pane.broadcast", Value::Null),
        // ⌘L: the focused web pane's address bar, else a new web pane.
        (Key::L, false, false, false) => match s.panes.layout.focused().map(|p| &p.view) {
            Some(PaneView::Web { page }) => ("web.focusAddress", json!({ "page": page })),
            _ => ("web.open", json!({ "split": true })),
        },
        // A terminal pane closes its tab itself (⌘W in the terminal); this covers the others.
        (Key::W, false, false, false) if !focused_is_terminal(s) => ("pane.close", Value::Null),
        _ => return None,
    })
}

fn focused_is_terminal(s: &Session) -> bool {
    matches!(s.panes.layout.focused().map(|p| &p.view), Some(PaneView::Terminal { .. }))
}

fn focus_id(dir: &str) -> &'static str {
    match dir {
        "Left" => "pane.focusLeft",
        "Right" => "pane.focusRight",
        "Up" => "pane.focusUp",
        _ => "pane.focusDown",
    }
}
fn resize_id(dir: &str) -> &'static str {
    match dir {
        "Left" => "pane.resizeLeft",
        "Right" => "pane.resizeRight",
        "Up" => "pane.resizeUp",
        _ => "pane.resizeDown",
    }
}
fn swap_id(dir: &str) -> &'static str {
    match dir {
        "Left" => "pane.swapLeft",
        "Right" => "pane.swapRight",
        "Up" => "pane.swapUp",
        _ => "pane.swapDown",
    }
}

fn to_rect(r: PaneRect) -> Rect {
    Rect::from_min_size(pos2(r.x, r.y), vec2(r.w, r.h))
}

/// The whole window in Terminal Mode.
pub(crate) fn show(ui: &mut Ui, s: &mut Session, st: &mut UiState) {
    let started = std::time::Instant::now();
    egui::CentralPanel::default().frame(egui::Frame::new().fill(st.theme.panel_bg)).show(ui, |ui| {
        terminal_panel::install(ui.ctx(), s, st);
        let mut actions: Vec<(&'static str, Value)> = Vec::new();
        strip(ui, s, st, &mut actions);
        let avail = ui.available_rect_before_wrap();
        ui.advance_cursor_after_rect(avail);
        let area = PaneRect::new(avail.left(), avail.top(), avail.width(), avail.height());
        if s.panes.area != area {
            s.panes.area = area;
        }
        dividers(ui, s, st, area);
        let rects = s.panes.layout.rects(area, GAP);
        let numbers = rects.len() > 1 && ui.input(|i| i.modifiers.command);
        let tabs: Vec<u64> = s.terminal.tabs.iter().map(|t| t.id).collect();
        terminal_panel::retain_panes(st, &tabs);
        let pages: Vec<u64> = s.web.pages.iter().map(|p| p.id).collect();
        web_ui::retain(st, &pages);
        let order: Vec<u64> = s.panes.layout.panes().iter().map(|p| p.id).collect();
        // The focused pane last, so its popups and focus requests win.
        let mut rects = rects;
        let focus = s.panes.layout.focus;
        rects.sort_by_key(|(id, _)| Some(*id) == focus);
        for (id, r) in rects {
            let number = order.iter().position(|p| *p == id).map(|i| i + 1).unwrap_or(0);
            let Some(view) = s.panes.layout.pane(id).map(|p| p.view.clone()) else { continue };
            pane(ui, s, st, id, number, &view, to_rect(r), Some(id) == focus, numbers, &mut actions);
        }
        for (id, params) in actions {
            run_command(s, st, id, &params);
            ui.ctx().request_repaint();
        }
    });
    s.record_frame_section("pane grid", started.elapsed());
}

fn strip(ui: &mut Ui, s: &Session, st: &UiState, actions: &mut Vec<(&'static str, Value)>) {
    let theme = &st.theme;
    ui.allocate_ui(vec2(ui.available_width(), STRIP_H), |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            ui.label(RichText::new("Terminal Mode").strong().color(theme.text));
            ui.separator();
            for (label, id, tip) in [
                ("⇥ Split Right", "pane.splitRight", "⌘D"),
                ("⤓ Split Down", "pane.splitDown", "⇧⌘D"),
                ("🌐 Web", "web.open", "⌘L — open a page in a new pane"),
            ] {
                if ui.small_button(label).on_hover_text(tip).clicked() {
                    let params = if id == "web.open" { json!({ "split": true }) } else { Value::Null };
                    actions.push((id, params));
                }
            }
            ui.separator();
            for (label, id) in [
                ("Tile", "pane.tile"),
                ("1×2", "pane.grid1x2"),
                ("2×2", "pane.grid2x2"),
                ("2×3", "pane.grid2x3"),
                ("3×3", "pane.grid3x3"),
                ("Equalize", "pane.equalize"),
            ] {
                if ui.small_button(label).clicked() {
                    actions.push((id, Value::Null));
                }
            }
            ui.separator();
            let zoomed = s.panes.layout.zoomed;
            if ui.selectable_label(zoomed, "⤢ Maximize").on_hover_text("⇧⌘↩").clicked() {
                actions.push(("pane.zoom", Value::Null));
            }
            let broadcast = s.panes.broadcast;
            let label = RichText::new("📡 Broadcast").color(if broadcast { theme.warning } else { theme.text });
            if ui.selectable_label(broadcast, label).on_hover_text("⌥⌘I — typing goes to every terminal pane").clicked() {
                actions.push(("pane.broadcast", Value::Null));
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui.small_button("Exit").on_hover_text("Leave Terminal Mode (⌃⌘T)").clicked() {
                    actions.push(("view.terminalMode", json!({ "enabled": false })));
                }
                ui.label(RichText::new("?").color(theme.text_muted)).on_hover_ui(|ui| {
                    egui::Grid::new("pane-shortcuts").num_columns(2).spacing([16.0, 4.0]).show(ui, |ui| {
                        for (keys, what) in SHORTCUTS {
                            ui.label(RichText::new(*keys).monospace());
                            ui.label(*what);
                            ui.end_row();
                        }
                    });
                });
            });
        });
    });
}

fn dividers(ui: &mut Ui, s: &mut Session, st: &UiState, area: PaneRect) {
    for (i, d) in s.panes.layout.dividers(area, GAP).into_iter().enumerate() {
        let strip = to_rect(d.rect).expand(1.0);
        let resp = ui.interact(strip, egui::Id::new(("pane-divider", &d.path, d.index, i)), Sense::drag());
        let row = d.axis == PaneAxis::Row;
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(if row { egui::CursorIcon::ResizeHorizontal } else { egui::CursorIcon::ResizeVertical });
        }
        if resp.dragged()
            && let Some(p) = resp.interact_pointer_pos()
        {
            let frac = if row { (p.x - d.outer.x) / d.outer.w.max(1.0) } else { (p.y - d.outer.y) / d.outer.h.max(1.0) };
            s.panes.layout.set_divider(&d.path, d.index, frac);
        }
        let color = if resp.dragged() || resp.hovered() { st.theme.accent } else { st.theme.panel_bg };
        ui.painter().rect_filled(to_rect(d.rect), 0.0, color);
    }
}

#[allow(clippy::too_many_arguments)]
fn pane(
    ui: &mut Ui,
    s: &mut Session,
    st: &mut UiState,
    id: u64,
    number: usize,
    view: &PaneView,
    rect: Rect,
    focused: bool,
    numbers: bool,
    actions: &mut Vec<(&'static str, Value)>,
) {
    let theme = st.theme.clone();
    let header = Rect::from_min_size(rect.min, vec2(rect.width(), HEADER_H.min(rect.height())));
    let body = Rect::from_min_max(pos2(rect.left(), header.bottom()), rect.max);
    // Header: number, status, title, close.
    let (title, mark) = match view {
        PaneView::Terminal { tab } => match s.terminal.tabs.iter().find(|t| t.id == *tab) {
            Some(t) => {
                let mark = match &t.status {
                    TabStatus::Running if t.bell => ("● ", theme.warning),
                    TabStatus::Running => ("", theme.text),
                    TabStatus::Exited(i) if i.code == Some(0) => ("✓ ", theme.success),
                    TabStatus::Exited(_) => ("✗ ", theme.error),
                };
                (t.title().to_string(), mark)
            }
            None => (String::new(), ("", theme.text)),
        },
        PaneView::Web { page } => (s.web.page(*page).map(|p| p.title()).unwrap_or_default(), ("🌐 ", theme.text_muted)),
    };
    let painter = ui.painter_at(rect);
    let header_bg = if focused { theme.selection } else { theme.panel_bg };
    painter.rect_filled(header, 0.0, header_bg);
    let text_color = if focused { theme.text } else { theme.text_muted };
    let mut job = egui::text::LayoutJob::default();
    let font = FontId::proportional(12.0);
    job.append(&format!("{number}  "), 0.0, egui::TextFormat::simple(FontId::monospace(11.5), theme.text_muted));
    if !mark.0.is_empty() {
        job.append(mark.0, 0.0, egui::TextFormat::simple(font.clone(), mark.1));
    }
    job.append(&title, 0.0, egui::TextFormat::simple(font, text_color));
    job.wrap.max_width = (header.width() - 40.0).max(10.0);
    job.wrap.max_rows = 1;
    job.wrap.break_anywhere = true;
    let galley = ui.fonts_mut(|f| f.layout_job(job));
    painter.galley(pos2(header.left() + 6.0, header.center().y - galley.size().y / 2.0), galley, text_color);
    let close = Rect::from_center_size(pos2(header.right() - 11.0, header.center().y), vec2(16.0, 16.0));
    let close_resp = ui.interact(close, egui::Id::new(("pane-close", id)), Sense::click()).on_hover_text("Close pane (⌘W)");
    painter.text(close.center(), Align2::CENTER_CENTER, "×", FontId::proportional(14.0), if close_resp.hovered() { theme.text } else { theme.text_muted });
    if close_resp.clicked() {
        actions.push(("pane.close", json!({ "pane": id })));
    } else if ui.interact(header, egui::Id::new(("pane-header", id)), Sense::click()).clicked() && !focused {
        actions.push(("pane.focus", json!({ "pane": id })));
    }

    // Body.
    match view {
        PaneView::Terminal { tab } => {
            let index = s.terminal.index_of(*tab);
            let interactive = focused && index == Some(s.terminal.active);
            if interactive {
                ui.scope_builder(egui::UiBuilder::new().max_rect(body).id_salt(("pane", id)), |ui| {
                    ui.set_clip_rect(body.intersect(ui.clip_rect()));
                    terminal_panel::focused_pane(ui, s, st);
                });
            } else if let Some(i) = index
                && terminal_panel::passive_pane(ui, s, st, i, body)
            {
                actions.push(("pane.focus", json!({ "pane": id })));
            }
        }
        PaneView::Web { page } => {
            if web_ui::pane(ui, s, st, *page, body, focused) && !focused {
                actions.push(("pane.focus", json!({ "pane": id })));
            }
        }
    }
    let border = if focused { Stroke::new(1.5, theme.accent) } else { Stroke::new(1.0, theme.border) };
    ui.painter().rect_stroke(rect, 0.0, border, egui::StrokeKind::Inside);
    if numbers && number <= 9 {
        let p = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Foreground, egui::Id::new(("pane-number", id))));
        let badge = Rect::from_center_size(rect.center(), vec2(56.0, 56.0));
        p.rect_filled(badge, 10.0, theme.popup_bg.gamma_multiply(0.92));
        p.rect_stroke(badge, 10.0, Stroke::new(1.5, theme.accent), egui::StrokeKind::Inside);
        p.text(badge.center(), Align2::CENTER_CENTER, number.to_string(), FontId::proportional(30.0), theme.text);
    }
}
