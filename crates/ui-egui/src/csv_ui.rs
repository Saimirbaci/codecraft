//! The table tab for CSV/TSV files (engine `csvtable`): a toolbar over a spreadsheet-like grid.
//!
//! Scrolling is by row number, not pixels (a file can have hundreds of millions of rows, more
//! than a pixel offset can address), with our own scroll bars. Only the rows in view are asked
//! of the engine (`csvtable::want_rows`); rows still being read show as "…". Editing goes
//! through `csv.*` commands: double-click, Enter, F2 or typing edits a cell; Enter and Tab
//! commit and move; Escape cancels; Delete clears; paste fills a block from tab-separated text.

use std::collections::HashMap;

use egui::{Align2, Event, EventFilter, FontId, Id, Key, Rect, RichText, Sense, Stroke, StrokeKind, Ui, pos2, vec2};
use serde_json::json;

use codecraft_engine::Session;
use codecraft_engine::csvtable::{self, CellText};
use codecraft_engine::workspace::DocId;

use crate::theme::Theme;
use crate::{UiState, run_command};

const ROW_H: f32 = 22.0;
const HEADER_H: f32 = 24.0;
const BAR: f32 = 10.0;
const DEFAULT_W: f32 = 120.0;
const MIN_W: f32 = 40.0;
/// Characters of a cell painted (the rest is cut).
const SHOWN_CHARS: usize = 200;

#[derive(Default)]
pub struct CsvUi {
    views: HashMap<DocId, View>,
}

#[derive(Default)]
struct View {
    /// First data row shown (data rows exclude the header row) and the sub-row scroll remainder.
    top: u64,
    frac: f32,
    scroll_x: f32,
    widths: Vec<f32>,
    sized: bool,
    /// Selected cell (table row, column).
    sel: Option<(u64, usize)>,
    editing: Option<Edit>,
    find: String,
    goto: String,
}

struct Edit {
    row: u64,
    col: usize,
    text: String,
    focus: bool,
}

fn grid_id(doc: DocId) -> Id {
    Id::new(("csv-grid", doc.0))
}

/// Column letters: A … Z, AA …
fn letters(mut n: usize) -> String {
    let mut out = Vec::new();
    loop {
        out.push(char::from(b'A' + (n % 26) as u8));
        if n < 26 {
            break;
        }
        n = n / 26 - 1;
    }
    out.iter().rev().collect()
}

fn shown(text: &str) -> String {
    text.chars().take(SHOWN_CHARS).map(|c| if c == '\n' || c == '\r' { '↵' } else if c == '\t' { ' ' } else { c }).collect()
}

pub fn show(ui: &mut Ui, s: &mut Session, st: &mut UiState, doc: DocId) {
    let theme = st.theme.clone();
    let Some(t) = s.csv.table(doc) else {
        ui.label(RichText::new("The table is not available").color(theme.text_muted));
        return;
    };
    let path = t.path.display().to_string();
    toolbar(ui, s, st, &theme, doc, &path);
    if let Some(t) = s.csv.table(doc)
        && let Some(e) = &t.error
    {
        ui.colored_label(theme.error, e.clone());
    }
    ui.separator();
    grid(ui, s, st, &theme, doc, &path);
}

fn toolbar(ui: &mut Ui, s: &mut Session, st: &mut UiState, theme: &Theme, doc: DocId, path: &str) {
    let Some(t) = s.csv.table(doc) else { return };
    let p = json!({ "path": path });
    let (rows, cols, indexed, progress, dirty, saving, conflict, header, read_only) =
        (t.rows(), t.columns(), t.indexed, t.progress, t.dirty(), t.saving, t.conflict, t.header, t.read_only);
    let delimiter = t.dialect.delimiter_name();
    let (can_undo, can_redo) = (t.can_undo(), t.can_redo());
    let find = t.find.clone();
    let data_rows = rows.saturating_sub(u64::from(header && rows > 0));
    let small = std::fs::metadata(&t.path).map(|m| m.len() <= csvtable::MAX_TEXT_BYTES).unwrap_or(false);
    let view = st.csv.views.entry(doc).or_default();
    let mut cmds: Vec<(&str, serde_json::Value)> = Vec::new();
    ui.horizontal(|ui| {
        let count = if indexed {
            format!("{} rows × {cols} columns", group(data_rows))
        } else {
            format!("{} rows so far × {cols} columns · reading {:.0}%", group(data_rows), progress * 100.0)
        };
        ui.label(RichText::new(count).color(theme.text_muted));
        if !indexed {
            ui.spinner();
        }
        ui.separator();
        egui::ComboBox::from_id_salt(("csv-delim", doc.0))
            .selected_text(format!("Delimiter: {delimiter}"))
            .width(110.0)
            .show_ui(ui, |ui| {
                for (label, d) in [(",", ","), (";", ";"), ("tab", "tab"), ("|", "|")] {
                    if ui.selectable_label(delimiter == label, label).clicked() && delimiter != label {
                        cmds.push(("csv.setDelimiter", json!({ "path": path, "delimiter": d })));
                    }
                }
            });
        let mut h = header;
        if ui.checkbox(&mut h, "Header row").changed() {
            cmds.push(("csv.header", json!({ "path": path, "on": h })));
        }
        ui.separator();
        let resp = ui.add(egui::TextEdit::singleline(&mut view.find).hint_text("Find").desired_width(140.0));
        let enter = resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter));
        if enter || (resp.changed() && view.find.is_empty()) {
            if find.query == view.find && find.hit.is_some() {
                cmds.push(("csv.findNext", p.clone()));
            } else {
                let from = view.sel.map_or(0, |(r, _)| r);
                cmds.push(("csv.find", json!({ "path": path, "query": view.find, "from": from })));
            }
            if enter {
                resp.request_focus();
            }
        }
        if find.running {
            ui.spinner();
        } else if let Some(m) = &find.message {
            ui.label(RichText::new(m).small().color(theme.text_muted));
        }
        let resp = ui.add(egui::TextEdit::singleline(&mut view.goto).hint_text("Go to row").desired_width(80.0));
        if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            if let Ok(n) = view.goto.trim().parse::<u64>() {
                // Data row numbers as shown (1-based, after the header).
                let row = n.saturating_sub(1) + u64::from(header && rows > 0);
                cmds.push(("csv.goToRow", json!({ "path": path, "row": row.min(rows.saturating_sub(1)) })));
            }
            view.goto.clear();
        }
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            let save = ui.add_enabled(dirty && !saving && indexed, egui::Button::new(if saving { "Saving…" } else { "Save" }));
            if save.on_hover_text("Write the changes to the file (⌘S)").clicked() {
                cmds.push(("csv.save", p.clone()));
            }
            if ui.add_enabled(can_redo, egui::Button::new("Redo")).clicked() {
                cmds.push(("csv.redo", p.clone()));
            }
            if ui.add_enabled(can_undo, egui::Button::new("Undo")).clicked() {
                cmds.push(("csv.undo", p.clone()));
            }
            if small && ui.add_enabled(!dirty, egui::Button::new("Open as Text")).clicked() {
                cmds.push(("csv.openAsText", p.clone()));
            }
            if dirty {
                ui.label(RichText::new("● Unsaved changes").color(theme.warning));
            }
            if read_only {
                ui.label(RichText::new("Read-only").color(theme.text_muted));
            }
        });
    });
    if conflict {
        ui.horizontal(|ui| {
            ui.colored_label(theme.warning, "The file changed on disk since it was opened.");
            if ui.button("Reload (discard my changes)").clicked() {
                cmds.push(("csv.reload", p.clone()));
            }
            if ui.button("Save Anyway").clicked() {
                cmds.push(("csv.save", json!({ "path": path, "force": true })));
            }
        });
    }
    for (id, params) in cmds {
        run_command(s, st, id, &params);
    }
}

fn group(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

#[allow(clippy::too_many_lines)]
fn grid(ui: &mut Ui, s: &mut Session, st: &mut UiState, theme: &Theme, doc: DocId, path: &str) {
    let Some(t) = s.csv.table(doc) else { return };
    let rows = t.rows();
    let cols = t.columns();
    let header = t.header && rows > 0;
    let first_data = u64::from(header);
    let data_rows = rows - first_data;
    let gutter = 12.0 + 8.0 * (group(data_rows.max(1)).len() as f32);
    let area = ui.available_rect_before_wrap();
    let body = Rect::from_min_max(pos2(area.min.x, area.min.y + HEADER_H), pos2(area.max.x - BAR, area.max.y - BAR));
    let visible = ((body.height() / ROW_H).floor().max(1.0)) as u64;
    let id = grid_id(doc);
    let resp = ui.interact(area, id, Sense::click_and_drag());
    let pointer = ui.input(|i| i.pointer.hover_pos());
    let view = st.csv.views.entry(doc).or_default();
    if view.widths.len() < cols {
        view.widths.resize(cols, DEFAULT_W);
    }
    // Scroll to a find hit or Go to Row.
    if let Some(tm) = s.csv.tables.get_mut(&doc)
        && let Some((row, col)) = tm.take_reveal()
    {
        let data = row.saturating_sub(first_data);
        if data < view.top || data >= view.top + visible {
            view.top = data.saturating_sub(visible / 3);
        }
        view.sel = Some((row, col));
        let x: f32 = view.widths.iter().take(col).sum();
        let w = view.widths.get(col).copied().unwrap_or(DEFAULT_W);
        if x < view.scroll_x || x + w > view.scroll_x + body.width() - gutter {
            view.scroll_x = (x - 40.0).max(0.0);
        }
        ui.memory_mut(|m| m.request_focus(id));
    }
    // Wheel and trackpad.
    if pointer.is_some_and(|p| area.contains(p)) && view.editing.is_none() {
        let d = ui.input(|i| i.smooth_scroll_delta);
        if d.y != 0.0 {
            let rows_f = view.frac - d.y / ROW_H;
            let whole = rows_f.floor();
            view.frac = rows_f - whole;
            view.top = if whole < 0.0 { view.top.saturating_sub((-whole) as u64) } else { view.top.saturating_add(whole as u64) };
        }
        view.scroll_x = (view.scroll_x - d.x).max(0.0);
    }
    let total_w: f32 = view.widths.iter().sum();
    view.scroll_x = view.scroll_x.min((total_w - (body.width() - gutter) + 40.0).max(0.0));
    view.top = view.top.min(data_rows.saturating_sub(visible.saturating_sub(1)).min(data_rows.saturating_sub(1)));
    if view.top == 0 && view.frac < 0.0 {
        view.frac = 0.0;
    }
    let top = view.top;
    let last = (top + visible).min(data_rows);
    // Ask for the rows in view (and the header).
    csvtable::want_rows(s, doc, first_data + top, first_data + last);
    if header {
        csvtable::want_rows(s, doc, 0, 0);
    }
    let Some(t) = s.csv.table(doc) else { return };
    let view = st.csv.views.entry(doc).or_default();
    // Size the columns once some rows are in.
    if !view.sized && last > top && matches!(t.cell(first_data + top, 0), CellText::Text { .. }) {
        for c in 0..cols {
            let mut w: f32 = 0.0;
            for r in (0..=first_data.min(rows - 1)).chain(first_data + top..last.min(first_data + top + 40)) {
                if let CellText::Text { text, .. } = t.cell(r, c) {
                    w = w.max(text.chars().take(40).count() as f32 * 7.2 + 18.0);
                }
            }
            if let Some(slot) = view.widths.get_mut(c) {
                *slot = w.clamp(MIN_W + 20.0, 320.0);
            }
        }
        view.sized = true;
    }
    let painter = ui.painter_at(area);
    painter.rect_filled(area, 0.0, theme.editor_bg);
    let x0 = body.min.x + gutter - view.scroll_x;
    // Column x ranges in view.
    let mut col_x = Vec::with_capacity(cols);
    let mut x = x0;
    for c in 0..cols {
        let w = view.widths.get(c).copied().unwrap_or(DEFAULT_W);
        col_x.push((x, w));
        x += w;
    }
    let in_view = |(x, w): (f32, f32)| x + w >= body.min.x + gutter && x <= body.max.x;
    let mut loading = false;
    // Body.
    let cells_clip = Rect::from_min_max(pos2(body.min.x + gutter, body.min.y), body.max);
    for (i, data) in (top..last).enumerate() {
        let row = first_data + data;
        let y = body.min.y + i as f32 * ROW_H;
        let new_row = t.is_new_row(row);
        let row_rect = Rect::from_min_size(pos2(body.min.x, y), vec2(body.width(), ROW_H));
        if new_row {
            painter.rect_filled(row_rect.intersect(cells_clip), 0.0, theme.diff_added_bg);
        }
        if let Some(err) = t.block_error(row) {
            painter.text(pos2(cells_clip.min.x + 6.0, y + ROW_H / 2.0), Align2::LEFT_CENTER, err, FontId::proportional(12.0), theme.error);
            continue;
        }
        for (c, &(cx, w)) in col_x.iter().enumerate() {
            if !in_view((cx, w)) {
                continue;
            }
            let cell = Rect::from_min_size(pos2(cx, y), vec2(w, ROW_H));
            let clip = cell.intersect(cells_clip);
            let p = painter.with_clip_rect(clip);
            let selected = view.sel == Some((row, c));
            match t.cell(row, c) {
                CellText::Text { text, changed } => {
                    if changed {
                        p.rect_filled(cell, 0.0, theme.diff_modified_bg);
                    }
                    if selected {
                        p.rect_filled(cell, 0.0, theme.list_selection);
                    }
                    p.text(pos2(cx + 6.0, y + ROW_H / 2.0), Align2::LEFT_CENTER, shown(text), FontId::proportional(13.0), theme.text_editor);
                }
                CellText::Loading => {
                    loading = true;
                    p.text(pos2(cx + 6.0, y + ROW_H / 2.0), Align2::LEFT_CENTER, "…", FontId::proportional(13.0), theme.text_disabled);
                }
                CellText::Failed => {}
            }
            p.line_segment([pos2(cell.max.x, y), pos2(cell.max.x, y + ROW_H)], Stroke::new(1.0, theme.separator));
        }
        painter.with_clip_rect(cells_clip).line_segment([pos2(cells_clip.min.x, y + ROW_H), pos2(body.max.x, y + ROW_H)], Stroke::new(1.0, theme.separator));
        // Row number.
        let num = Rect::from_min_size(pos2(body.min.x, y), vec2(gutter, ROW_H));
        painter.rect_filled(num, 0.0, theme.panel_bg);
        let selected_row = view.sel.is_some_and(|(r, _)| r == row);
        painter.text(
            pos2(num.max.x - 6.0, y + ROW_H / 2.0),
            Align2::RIGHT_CENTER,
            group(data + 1),
            FontId::monospace(11.0),
            if selected_row { theme.text } else { theme.line_number },
        );
    }
    // Header.
    let head = Rect::from_min_size(area.min, vec2(area.width(), HEADER_H));
    painter.rect_filled(head, 0.0, theme.header_bg);
    let head_clip = Rect::from_min_max(pos2(area.min.x + gutter, area.min.y), pos2(body.max.x, area.min.y + HEADER_H));
    for (c, &(cx, w)) in col_x.iter().enumerate() {
        if !in_view((cx, w)) {
            continue;
        }
        let cell = Rect::from_min_size(pos2(cx, area.min.y), vec2(w, HEADER_H));
        let p = painter.with_clip_rect(cell.intersect(head_clip));
        if header && view.sel == Some((0, c)) {
            p.rect_filled(cell, 0.0, theme.list_selection);
        }
        let label = if header {
            match t.cell(0, c) {
                CellText::Text { text, changed } => {
                    if changed {
                        p.rect_filled(cell, 0.0, theme.diff_modified_bg);
                    }
                    shown(text)
                }
                _ => "…".into(),
            }
        } else {
            letters(c)
        };
        p.text(pos2(cx + 6.0, area.min.y + HEADER_H / 2.0), Align2::LEFT_CENTER, label, FontId::proportional(13.0), theme.text);
        p.line_segment([pos2(cell.max.x, cell.min.y), pos2(cell.max.x, cell.max.y)], Stroke::new(1.0, theme.border));
    }
    painter.line_segment([pos2(area.min.x, area.min.y + HEADER_H), pos2(area.max.x, area.min.y + HEADER_H)], Stroke::new(1.0, theme.border));
    // Column resizing (drag a header edge).
    for (c, &(cx, w)) in col_x.iter().enumerate() {
        let edge = Rect::from_center_size(pos2(cx + w, area.min.y + HEADER_H / 2.0), vec2(6.0, HEADER_H));
        if !head_clip.expand(3.0).contains(edge.center()) {
            continue;
        }
        let r = ui.interact(edge, id.with(("edge", c)), Sense::drag());
        if r.hovered() || r.dragged() {
            ui.ctx().set_cursor_icon(egui::CursorIcon::ResizeColumn);
        }
        if r.dragged()
            && let Some(slot) = view.widths.get_mut(c)
        {
            *slot = (*slot + r.drag_delta().x).max(MIN_W);
        }
    }
    // Scroll bars.
    let vbar = Rect::from_min_max(pos2(area.max.x - BAR, body.min.y), pos2(area.max.x, body.max.y));
    if data_rows > visible {
        let frac_view = (visible as f32 / data_rows as f32).max(0.02);
        let pos = top as f64 / (data_rows - visible.min(data_rows)).max(1) as f64;
        let thumb_h = (vbar.height() * frac_view).max(24.0);
        let thumb = Rect::from_min_size(pos2(vbar.min.x + 2.0, vbar.min.y + (vbar.height() - thumb_h) * pos as f32), vec2(BAR - 4.0, thumb_h));
        let r = ui.interact(vbar, id.with("vbar"), Sense::click_and_drag());
        painter.rect_filled(thumb, 3.0, if r.dragged() { theme.text_muted } else { theme.weak });
        if (r.dragged() || r.clicked())
            && let Some(p) = r.interact_pointer_pos()
        {
            let at = ((p.y - vbar.min.y - thumb_h / 2.0) / (vbar.height() - thumb_h).max(1.0)).clamp(0.0, 1.0);
            view.top = ((data_rows - visible) as f64 * f64::from(at)).round() as u64;
            view.frac = 0.0;
        }
    }
    let hbar = Rect::from_min_max(pos2(body.min.x + gutter, area.max.y - BAR), pos2(body.max.x, area.max.y));
    let span = body.width() - gutter;
    if total_w > span {
        let thumb_w = (hbar.width() * span / total_w).max(24.0);
        let pos = view.scroll_x / (total_w - span + 40.0).max(1.0);
        let thumb = Rect::from_min_size(pos2(hbar.min.x + (hbar.width() - thumb_w) * pos.clamp(0.0, 1.0), hbar.min.y + 2.0), vec2(thumb_w, BAR - 4.0));
        let r = ui.interact(hbar, id.with("hbar"), Sense::click_and_drag());
        painter.rect_filled(thumb, 3.0, if r.dragged() { theme.text_muted } else { theme.weak });
        if (r.dragged() || r.clicked())
            && let Some(p) = r.interact_pointer_pos()
        {
            let at = ((p.x - hbar.min.x - thumb_w / 2.0) / (hbar.width() - thumb_w).max(1.0)).clamp(0.0, 1.0);
            view.scroll_x = at * (total_w - span + 40.0);
        }
    }
    // Which cell is under a point.
    let hit = |p: egui::Pos2| -> Option<(u64, usize)> {
        let col = col_x.iter().position(|&(cx, w)| p.x >= cx && p.x < cx + w && p.x >= body.min.x + gutter)?;
        if p.y >= area.min.y && p.y < area.min.y + HEADER_H {
            return header.then_some((0, col));
        }
        if !body.contains(p) {
            return None;
        }
        let data = top + ((p.y - body.min.y) / ROW_H) as u64;
        (data < data_rows).then_some((first_data + data, col))
    };
    let mut cmds: Vec<(&str, serde_json::Value)> = Vec::new();
    if (resp.clicked() || resp.secondary_clicked() || resp.double_clicked())
        && let Some(p) = resp.interact_pointer_pos()
    {
        if let Some(cell) = hit(p) {
            commit(view, path, &mut cmds);
            view.sel = Some(cell);
            if resp.double_clicked() {
                start_edit(view, t, cell, None);
            }
        }
        ui.memory_mut(|m| m.request_focus(id));
    }
    // Context menu.
    let sel = view.sel;
    resp.context_menu(|ui| {
        let Some((row, col)) = sel else {
            ui.label("Select a cell first");
            return;
        };
        if ui.button("Insert Row Above").clicked() {
            cmds.push(("csv.insertRows", json!({ "path": path, "at": row.max(first_data) })));
            ui.close();
        }
        if ui.button("Insert Row Below").clicked() {
            cmds.push(("csv.insertRows", json!({ "path": path, "at": row + 1 })));
            ui.close();
        }
        if ui.add_enabled(row >= first_data, egui::Button::new("Delete Row")).clicked() {
            cmds.push(("csv.deleteRows", json!({ "path": path, "at": row })));
            ui.close();
        }
        ui.separator();
        if ui.button("Insert Column Left").clicked() {
            cmds.push(("csv.insertColumn", json!({ "path": path, "at": col, "name": "" })));
            ui.close();
        }
        if ui.button("Insert Column Right").clicked() {
            cmds.push(("csv.insertColumn", json!({ "path": path, "at": col + 1, "name": "" })));
            ui.close();
        }
        if ui.button("Delete Column").clicked() {
            cmds.push(("csv.deleteColumn", json!({ "path": path, "at": col })));
            ui.close();
        }
        ui.separator();
        if ui.button("Copy Row").clicked() {
            if let Some(values) = t.row_values(row) {
                ui.ctx().copy_text(values.join("\t"));
            }
            ui.close();
        }
    });
    // The cell editor.
    let mut editing_done = false;
    if let Some(edit) = &mut view.editing {
        let (row, col) = (edit.row, edit.col);
        let data_y = if row == 0 && header { Some(area.min.y) } else if row >= first_data + top && row < first_data + last { Some(body.min.y + (row - first_data - top) as f32 * ROW_H) } else { None };
        match (data_y, col_x.get(col)) {
            (Some(y), Some(&(cx, w))) => {
                let rect = Rect::from_min_size(pos2(cx.max(body.min.x + gutter), y), vec2(w.max(160.0), ROW_H));
                let edit_id = id.with("edit");
                let r = ui.put(rect, egui::TextEdit::singleline(&mut edit.text).id(edit_id).margin(vec2(5.0, 3.0)));
                if edit.focus {
                    r.request_focus();
                    edit.focus = false;
                }
                let (enter, tab, esc) = ui.input(|i| (i.key_pressed(Key::Enter), i.key_pressed(Key::Tab), i.key_pressed(Key::Escape)));
                if esc {
                    view.editing = None;
                    ui.memory_mut(|m| m.request_focus(id));
                } else if enter || tab || r.lost_focus() {
                    commit(view, path, &mut cmds);
                    editing_done = true;
                    if enter || tab {
                        let next = if tab { (row, (col + 1).min(cols.saturating_sub(1))) } else { ((row + 1).min(rows.saturating_sub(1)), col) };
                        view.sel = Some(next);
                        ui.memory_mut(|m| m.request_focus(id));
                    }
                }
            }
            _ => commit(view, path, &mut cmds),
        }
    }
    // Keys while the grid has the focus.
    let focused = ui.memory(|m| m.has_focus(id));
    if focused && view.editing.is_none() && !editing_done {
        ui.memory_mut(|m| m.set_focus_lock_filter(id, EventFilter { tab: true, horizontal_arrows: true, vertical_arrows: true, escape: false }));
        let events = ui.input(|i| i.events.clone());
        for ev in events {
            let Some((row, col)) = view.sel else {
                view.sel = Some((first_data, 0));
                continue;
            };
            match ev {
                Event::Key { key, pressed: true, modifiers, .. } => {
                    let page = visible.saturating_sub(1).max(1);
                    let target = match key {
                        Key::ArrowUp => Some((row.saturating_sub(1), col)),
                        Key::ArrowDown => Some(((row + 1).min(rows.saturating_sub(1)), col)),
                        Key::ArrowLeft => Some((row, col.saturating_sub(1))),
                        Key::ArrowRight | Key::Tab => Some((row, (col + 1).min(cols.saturating_sub(1)))),
                        Key::PageUp => Some((row.saturating_sub(page), col)),
                        Key::PageDown => Some(((row + page).min(rows.saturating_sub(1)), col)),
                        Key::Home if modifiers.command => Some((first_data, 0)),
                        Key::End if modifiers.command => Some((rows.saturating_sub(1), cols.saturating_sub(1))),
                        Key::Home => Some((row, 0)),
                        Key::End => Some((row, cols.saturating_sub(1))),
                        _ => None,
                    };
                    if let Some(tg) = target {
                        view.sel = Some(tg);
                        keep_visible(view, tg.0.saturating_sub(first_data), visible);
                        continue;
                    }
                    match key {
                        Key::Enter | Key::F2 => start_edit(view, t, (row, col), None),
                        Key::Delete | Key::Backspace => {
                            cmds.push(("csv.setCell", json!({ "path": path, "row": row, "column": col, "value": "" })));
                        }
                        _ => {}
                    }
                }
                Event::Text(text) if !text.is_empty() => start_edit(view, t, (row, col), Some(text)),
                Event::Copy => {
                    if let CellText::Text { text, .. } = t.cell(row, col) {
                        ui.ctx().copy_text(text.to_string());
                    }
                }
                Event::Paste(text) => {
                    let cells: Vec<serde_json::Value> = text
                        .trim_end_matches(['\n', '\r'])
                        .split('\n')
                        .enumerate()
                        .flat_map(|(dr, line)| {
                            line.trim_end_matches('\r')
                                .split('\t')
                                .enumerate()
                                .map(move |(dc, v)| json!({ "row": row + dr as u64, "column": col + dc, "value": v }))
                                .collect::<Vec<_>>()
                        })
                        .take(100_000)
                        .collect();
                    cmds.push(("csv.setCells", json!({ "path": path, "cells": cells })));
                }
                _ => {}
            }
        }
    }
    if loading || !t.indexed || t.saving || t.find.running {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(if loading { 30 } else { 200 }));
    }
    ui.advance_cursor_after_rect(area);
    for (id, params) in cmds {
        run_command(s, st, id, &params);
    }
    let _ = StrokeKind::Inside;
}

fn keep_visible(view: &mut View, data_row: u64, visible: u64) {
    if data_row < view.top {
        view.top = data_row;
    } else if data_row >= view.top + visible {
        view.top = data_row + 1 - visible;
    }
}

fn start_edit(view: &mut View, t: &csvtable::CsvTable, (row, col): (u64, usize), typed: Option<String>) {
    if t.read_only || t.saving {
        return;
    }
    let text = match typed {
        Some(s) => s,
        None => match t.cell(row, col) {
            CellText::Text { text, .. } => text.to_string(),
            _ => return,
        },
    };
    view.editing = Some(Edit { row, col, text, focus: true });
}

fn commit(view: &mut View, path: &str, cmds: &mut Vec<(&str, serde_json::Value)>) {
    if let Some(e) = view.editing.take() {
        cmds.push(("csv.setCell", json!({ "path": path, "row": e.row, "column": e.col, "value": e.text })));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn column_letters_and_grouping() {
        assert_eq!(letters(0), "A");
        assert_eq!(letters(25), "Z");
        assert_eq!(letters(26), "AA");
        assert_eq!(letters(701), "ZZ");
        assert_eq!(letters(702), "AAA");
        assert_eq!(group(0), "0");
        assert_eq!(group(1234567), "1,234,567");
        assert_eq!(shown("a\nb\tc"), "a↵b c");
    }
}
