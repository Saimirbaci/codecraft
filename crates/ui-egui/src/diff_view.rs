//! A reusable diff widget: unified or side-by-side, with line numbers, hunk headers and
//! word-level emphasis. Used by VCS diffs, agent reviews, approval cards and compare windows.
//!
//! [`show_interactive`] adds a toolbar (previous/next change with F7/⇧F7 while the pointer is
//! over the diff, "change k of n", side by side, ignore whitespace, all lines) and buttons on each
//! change; the caller turns a click into a command (stage, roll back, revert…). Changes are
//! counted like [`diff::changes`], so a click's index is what the engine command takes.
//!
//! The diff itself comes from `codecraft_agent::diff` (the `similar` crate) and is cached in egui
//! memory per widget id, so it is computed once per content change, not every frame. Rows are
//! virtualized (`show_rows`), so large files stay cheap to draw.

use std::hash::{Hash, Hasher};
use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat};
use egui::{Color32, FontId, Id, Rect, ScrollArea, Sense, Ui, pos2, vec2};

use codecraft_engine::agent::diff::{self, Change, DiffLine, DiffStats, Hunk, LineTag};

use crate::theme::Theme;

#[derive(Clone, Copy, Debug)]
pub struct DiffOptions {
    pub side_by_side: bool,
    /// Unchanged lines around each change.
    pub context: usize,
    /// Height of the scroll area (rows beyond it scroll).
    pub max_height: f32,
}

impl Default for DiffOptions {
    fn default() -> Self {
        Self { side_by_side: false, context: 3, max_height: 400.0 }
    }
}

/// A button shown on every change of an interactive diff.
#[derive(Clone, Copy, Debug)]
pub struct DiffAction {
    pub label: &'static str,
    pub hover: &'static str,
}

/// A change button that was clicked: `action` indexes the actions given, `change` the diff's
/// changes as the engine counts them with `ignore_whitespace`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct DiffClick {
    pub change: usize,
    pub action: usize,
    pub ignore_whitespace: bool,
}

/// Toolbar settings shared by every interactive diff (kept across restarts).
#[derive(Clone, Copy, Debug, Default, serde::Serialize, serde::Deserialize)]
struct Prefs {
    ignore_whitespace: bool,
    all_lines: bool,
}

fn prefs_id() -> Id {
    Id::new("diff-view-prefs")
}

/// "All lines": enough context that a file is one hunk.
const ALL_LINES: usize = usize::MAX / 4;

/// Where a diff's navigation stands (per widget).
#[derive(Clone, Copy, Debug, Default)]
struct Nav {
    current: usize,
    /// Scroll to `current` on the next frame.
    jump: bool,
}

/// Find in diff (per widget): rows whose text contains `query`, ignoring case.
#[derive(Clone, Debug, Default)]
struct Find {
    query: String,
    /// The current match (index into the matches).
    current: usize,
    /// Matches found on the last frame (for the toolbar label).
    count: usize,
    /// Scroll to the current match on the next frame.
    jump: bool,
    /// Focus the field on the next frame (⌘F over the diff).
    focus: bool,
}

struct Cached {
    key: u64,
    hunks: Vec<Hunk>,
    stats: DiffStats,
    changes: Vec<Change>,
}

fn content_key(old: &str, new: &str, context: usize, ignore_whitespace: bool) -> u64 {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    old.hash(&mut h);
    new.hash(&mut h);
    context.hash(&mut h);
    ignore_whitespace.hash(&mut h);
    h.finish()
}

/// The diff for `old` → `new`, cached under `id`.
fn hunks(ui: &Ui, id: Id, old: &str, new: &str, context: usize, ignore_whitespace: bool) -> Arc<Cached> {
    let key = content_key(old, new, context, ignore_whitespace);
    if let Some(c) = ui.ctx().data(|d| d.get_temp::<Arc<Cached>>(id)).filter(|c| c.key == key) {
        return c;
    }
    let hunks = diff::diff_with(old, new, context, ignore_whitespace);
    let stats = diff::stats(&hunks);
    let changes = diff::changes(old, new, ignore_whitespace);
    let c = Arc::new(Cached { key, hunks, stats, changes });
    ui.ctx().data_mut(|d| d.insert_temp(id, Arc::clone(&c)));
    c
}

/// `+added −removed` for a pair of texts (cached like the diff).
pub fn stats(ui: &Ui, id_salt: impl Hash + std::fmt::Debug, old: &str, new: &str) -> DiffStats {
    let id = Id::new(("diff-view-stats", id_salt));
    hunks(ui, id, old, new, 3, false).stats.clone()
}

/// Whether a diff under the pointer takes `key` (F7 / ⇧F7: next / previous change), so the global
/// shortcut for it (Step Into) is skipped. Set by [`show_interactive`] on the previous frame.
pub fn takes_key(ctx: &egui::Context, key: egui::Key, modifiers: &egui::Modifiers) -> bool {
    let nav_key = key == egui::Key::F7 && !modifiers.command && !modifiers.alt && !modifiers.ctrl;
    nav_key && ctx.data(|d| d.get_temp::<u64>(hover_id())).is_some_and(|f| f + 1 >= ctx.cumulative_frame_nr())
}

fn hover_id() -> Id {
    Id::new("diff-view-hovered")
}

/// A small `+n −m` label.
pub fn stats_label(ui: &mut Ui, theme: &Theme, stats: &DiffStats) {
    ui.label(egui::RichText::new(format!("+{}", stats.added)).color(theme.diff_added).small());
    ui.label(egui::RichText::new(format!("−{}", stats.removed)).color(theme.diff_removed).small());
}

enum Row<'a> {
    Header(String),
    Line(&'a DiffLine),
    Pair(Option<&'a DiffLine>, Option<&'a DiffLine>),
}

/// Draw the diff of `old` → `new` (no toolbar, no buttons).
pub fn show(
    ui: &mut Ui,
    theme: &Theme,
    font: &FontId,
    id_salt: impl Hash + std::fmt::Debug,
    old: &str,
    new: &str,
    opts: &DiffOptions,
) {
    let id = Id::new(("diff-view", id_salt));
    let cached = hunks(ui, id, old, new, opts.context, false);
    body(ui, theme, font, id, &cached, opts, &[], None, None, None);
}

/// Draw the diff with buttons on each change; with `toolbar`, also navigation and view settings
/// (side by side edits `opts.side_by_side`; whitespace and all lines are shared by every diff).
/// Returns the change button clicked this frame.
#[allow(clippy::too_many_arguments)]
pub fn show_interactive(
    ui: &mut Ui,
    theme: &Theme,
    font: &FontId,
    id_salt: impl Hash + std::fmt::Debug,
    old: &str,
    new: &str,
    opts: &mut DiffOptions,
    toolbar: bool,
    actions: &[DiffAction],
) -> Option<DiffClick> {
    let id = Id::new(("diff-view", id_salt));
    let mut prefs: Prefs =
        if toolbar { ui.ctx().data_mut(|d| d.get_persisted(prefs_id())).unwrap_or_default() } else { Prefs::default() };
    let context = if prefs.all_lines { ALL_LINES } else { opts.context };
    let cached = hunks(ui, id, old, new, context, prefs.ignore_whitespace);
    let nav_id = id.with("nav");
    let mut nav: Nav = ui.ctx().data(|d| d.get_temp(nav_id)).unwrap_or_default();
    let find_id = id.with("find");
    let mut find: Find = ui.ctx().data(|d| d.get_temp(find_id)).unwrap_or_default();
    let count = cached.changes.len();
    nav.current = nav.current.min(count.saturating_sub(1));
    let top = ui.cursor().min;
    if toolbar {
        let before = prefs;
        ui.horizontal(|ui| {
            let step = |nav: &mut Nav, forward: bool| {
                if count == 0 {
                    return;
                }
                nav.current = if forward { (nav.current + 1) % count } else { (nav.current + count - 1) % count };
                nav.jump = true;
            };
            if ui
                .add_enabled(count > 0, egui::Button::new("▲").small())
                .on_hover_text("Previous change (⇧F7)")
                .clicked()
            {
                step(&mut nav, false);
            }
            if ui.add_enabled(count > 0, egui::Button::new("▼").small()).on_hover_text("Next change (F7)").clicked() {
                step(&mut nav, true);
            }
            let label = match count {
                0 => "no changes".to_string(),
                1 => "1 change".to_string(),
                n => format!("{} of {n} changes", nav.current + 1),
            };
            ui.label(egui::RichText::new(label).small().color(theme.text_muted));
            stats_label(ui, theme, &cached.stats);
            ui.separator();
            ui.toggle_value(&mut opts.side_by_side, egui::RichText::new("Side by side").small());
            ui.toggle_value(&mut prefs.ignore_whitespace, egui::RichText::new("Ignore whitespace").small())
                .on_hover_text("Lines that differ only in spaces, tabs or line endings are not changes");
            ui.toggle_value(&mut prefs.all_lines, egui::RichText::new("All lines").small())
                .on_hover_text("Show the whole file, not just the lines around each change");
            ui.separator();
            find_field(ui, theme, &mut find);
        });
        if before.ignore_whitespace != prefs.ignore_whitespace || before.all_lines != prefs.all_lines {
            ui.ctx().data_mut(|d| d.insert_persisted(prefs_id(), prefs));
            nav = Nav::default();
        }
    }
    let ignore_whitespace = prefs.ignore_whitespace;
    let context = if prefs.all_lines { ALL_LINES } else { opts.context };
    let cached = hunks(ui, id, old, new, context, ignore_whitespace);
    let click = body(
        ui,
        theme,
        font,
        id,
        &cached,
        opts,
        actions,
        toolbar.then_some(&mut nav),
        Some(top),
        toolbar.then_some(&mut find),
    );
    if toolbar {
        ui.ctx().data_mut(|d| {
            d.insert_temp(nav_id, nav);
            d.insert_temp(find_id, find);
        });
    }
    click.map(|(change, action)| DiffClick { change, action, ignore_whitespace })
}

/// The scrolling rows. `nav`: highlight its change, scroll to it when asked, and take F7 while
/// the pointer is over the diff (from `top`, the toolbar included).
#[allow(clippy::too_many_arguments)]
fn body(
    ui: &mut Ui,
    theme: &Theme,
    font: &FontId,
    id: Id,
    cached: &Cached,
    opts: &DiffOptions,
    actions: &[DiffAction],
    mut nav: Option<&mut Nav>,
    top: Option<egui::Pos2>,
    mut find: Option<&mut Find>,
) -> Option<(usize, usize)> {
    if cached.hunks.is_empty() {
        ui.label(egui::RichText::new("No differences.").color(theme.text_muted));
        return None;
    }
    // Rows, each with the change it belongs to; `first[c]` is change c's first row.
    let mut rows: Vec<(Row<'_>, Option<usize>)> = Vec::new();
    let mut first: Vec<Option<usize>> = vec![None; cached.changes.len()];
    let mut next = 0usize;
    let mut owner = |lines: &[Option<&DiffLine>]| -> Option<usize> {
        let changed: Vec<&DiffLine> = lines.iter().flatten().copied().filter(|l| l.tag != LineTag::Equal).collect();
        if changed.is_empty() {
            return None;
        }
        while let Some(c) = cached.changes.get(next) {
            if changed.iter().any(|l| c.contains(l)) {
                return Some(next);
            }
            next += 1;
        }
        None
    };
    for h in &cached.hunks {
        rows.push((Row::Header(h.header()), None));
        if opts.side_by_side {
            for r in diff::side_by_side(h) {
                let c = owner(&[r.left, r.right]);
                rows.push((Row::Pair(r.left, r.right), c));
            }
        } else {
            for l in &h.lines {
                let c = owner(&[Some(l)]);
                rows.push((Row::Line(l), c));
            }
        }
    }
    for (i, (_, c)) in rows.iter().enumerate() {
        if let Some(slot) = c.and_then(|c| first.get_mut(c)) {
            slot.get_or_insert(i);
        }
    }
    let row_h = ui.fonts_mut(|f| f.row_height(font)) + 2.0;
    let digits = cached
        .hunks
        .last()
        .map(|h| (h.old_start + h.old_len).max(h.new_start + h.new_len))
        .unwrap_or(1)
        .max(1)
        .to_string()
        .len();
    let char_w = ui.fonts_mut(|f| f.glyph_width(font, '0'));
    let gutter = char_w * digits as f32 + 8.0;
    let current = nav.as_ref().map(|n| n.current);
    // Rows matching the find query, and the current one.
    let matches: Vec<usize> = match find.as_deref() {
        Some(f) if !f.query.is_empty() => matching_rows(&rows, &f.query),
        _ => Vec::new(),
    };
    let mut current_match = None;
    if let Some(f) = find.as_deref_mut() {
        f.count = matches.len();
        f.current = f.current.min(matches.len().saturating_sub(1));
        current_match = matches.get(f.current).copied();
    }
    let mut scroll =
        ScrollArea::vertical().id_salt(id.with("scroll")).max_height(opts.max_height).auto_shrink([false, true]);
    if let Some(n) = nav.as_deref_mut()
        && n.jump
    {
        n.jump = false;
        if let Some(row) = first.get(n.current).copied().flatten() {
            scroll = scroll.vertical_scroll_offset((row.saturating_sub(2) as f32 * row_h).max(0.0));
        }
    }
    if let Some(f) = find.as_deref_mut()
        && f.jump
    {
        f.jump = false;
        if let Some(row) = current_match {
            scroll = scroll.vertical_scroll_offset((row.saturating_sub(2) as f32 * row_h).max(0.0));
        }
    }
    let mut clicked = None;
    let frame = egui::Frame::new().fill(theme.editor_bg).corner_radius(4).show(ui, |ui| {
        scroll.show_rows(ui, row_h, rows.len(), |ui, range| {
            ui.spacing_mut().item_spacing.y = 0.0;
            let start = range.start;
            for (k, (row, change)) in rows.get(range).unwrap_or_default().iter().enumerate() {
                let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::hover());
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                match row {
                    Row::Header(text) => {
                        ui.painter().rect_filled(rect, 0.0, theme.hover);
                        paint_text(ui, rect.left() + 4.0, rect, text, font, theme.text_muted);
                    }
                    Row::Line(line) => {
                        let nums = [line.old, line.new];
                        paint_line(ui, theme, font, rect, &nums, gutter, line, true);
                    }
                    Row::Pair(left, right) => {
                        let half = rect.width() / 2.0;
                        let l = Rect::from_min_size(rect.min, vec2(half - 1.0, rect.height()));
                        let r = Rect::from_min_size(
                            pos2(rect.left() + half + 1.0, rect.top()),
                            vec2(half - 1.0, rect.height()),
                        );
                        ui.painter().vline(rect.left() + half, rect.y_range(), egui::Stroke::new(1.0, theme.separator));
                        if let Some(line) = left {
                            paint_line(ui, theme, font, l, &[line.old], gutter, line, false);
                        }
                        if let Some(line) = right {
                            paint_line(ui, theme, font, r, &[line.new], gutter, line, false);
                        }
                    }
                }
                let row_index = start + k;
                if matches.binary_search(&row_index).is_ok() {
                    let (w, color) = if current_match == Some(row_index) {
                        (2.0, theme.find_match_current)
                    } else {
                        (1.0, theme.find_match)
                    };
                    ui.painter().rect_stroke(rect.shrink(1.0), 2.0, egui::Stroke::new(w, color), egui::StrokeKind::Inside);
                }
                let Some(c) = *change else { continue };
                if current == Some(c) {
                    let bar = Rect::from_min_size(rect.min, vec2(3.0, rect.height()));
                    ui.painter().rect_filled(bar, 0.0, theme.accent);
                }
                if actions.is_empty() || first.get(c).copied().flatten() != Some(start + k) {
                    continue;
                }
                // The change's buttons, at the right end of its first row.
                let mut x = rect.right() - 4.0;
                for (a, action) in actions.iter().enumerate().rev() {
                    let text = egui::RichText::new(action.label).small();
                    let w = ui.fonts_mut(|f| {
                        f.layout_no_wrap(action.label.to_string(), egui::FontId::proportional(11.0), theme.text)
                            .size()
                            .x
                    }) + 10.0;
                    let r = Rect::from_min_size(pos2(x - w, rect.top()), vec2(w, rect.height()));
                    x -= w + 3.0;
                    let resp = ui.put(r, egui::Button::new(text).small()).on_hover_text(action.hover);
                    if resp.clicked() {
                        clicked = Some((c, a));
                    }
                }
            }
        });
    });
    if let Some(n) = nav {
        let area = top.map(|t| Rect::from_min_max(t, frame.response.rect.max)).unwrap_or(frame.response.rect);
        if ui.ctx().pointer_hover_pos().is_some_and(|p| area.contains(p)) {
            let frame_nr = ui.ctx().cumulative_frame_nr();
            ui.ctx().data_mut(|d| d.insert_temp(hover_id(), frame_nr));
            let count = cached.changes.len();
            // ⇧F7 first: a plain F7 pattern also matches with Shift held.
            let (back, fwd) = ui.input_mut(|i| {
                let back = i.consume_key(egui::Modifiers::SHIFT, egui::Key::F7);
                (back, !back && i.consume_key(egui::Modifiers::NONE, egui::Key::F7))
            });
            if count > 0 && (fwd || back) {
                n.current = if fwd { (n.current + 1) % count } else { (n.current + count - 1) % count };
                n.jump = true;
                ui.ctx().request_repaint();
            }
            if let Some(f) = find
                && ui.input_mut(|i| i.consume_key(egui::Modifiers::COMMAND, egui::Key::F))
            {
                f.focus = true;
                ui.ctx().request_repaint();
            }
        }
    }
    clicked
}

/// The find field of the toolbar: Enter / ⇧Enter move between matches, Escape clears.
fn find_field(ui: &mut Ui, theme: &Theme, find: &mut Find) {
    let resp = ui.add(
        egui::TextEdit::singleline(&mut find.query)
            .hint_text("Find in diff")
            .desired_width(130.0)
            .font(egui::TextStyle::Small),
    );
    if std::mem::take(&mut find.focus) {
        resp.request_focus();
    }
    if resp.changed() {
        find.current = 0;
        find.jump = true;
    }
    let (enter, shift, escape) =
        ui.input(|i| (i.key_pressed(egui::Key::Enter), i.modifiers.shift, i.key_pressed(egui::Key::Escape)));
    if resp.lost_focus() && escape {
        find.query.clear();
    } else if resp.lost_focus() && enter && find.count > 0 {
        let n = find.count;
        find.current = if shift { (find.current + n - 1) % n } else { (find.current + 1) % n };
        find.jump = true;
        resp.request_focus();
    }
    if !find.query.is_empty() {
        let label = match find.count {
            0 => "no matches".to_string(),
            n => format!("{} of {n}", find.current.min(n - 1) + 1),
        };
        let color = if find.count == 0 { theme.warning } else { theme.text_muted };
        ui.label(egui::RichText::new(label).small().color(color)).on_hover_text("Enter: next match · ⇧Enter: previous");
    }
}

/// Indices of the rows whose text contains `query` (ignoring case), ascending.
fn matching_rows(rows: &[(Row<'_>, Option<usize>)], query: &str) -> Vec<usize> {
    let q = query.to_lowercase();
    let has = |l: &Option<&DiffLine>| l.is_some_and(|l| l.text.to_lowercase().contains(&q));
    rows.iter()
        .enumerate()
        .filter(|(_, (row, _))| match row {
            Row::Header(_) => false,
            Row::Line(l) => l.text.to_lowercase().contains(&q),
            Row::Pair(a, b) => has(a) || has(b),
        })
        .map(|(i, _)| i)
        .collect()
}

fn paint_text(ui: &Ui, x: f32, rect: Rect, text: &str, font: &FontId, color: Color32) {
    let galley = ui.painter().layout_no_wrap(text.to_string(), font.clone(), color);
    let y = rect.center().y - galley.size().y / 2.0;
    ui.painter().with_clip_rect(rect).galley(pos2(x, y), galley, color);
}

#[allow(clippy::too_many_arguments)]
fn paint_line(
    ui: &Ui,
    theme: &Theme,
    font: &FontId,
    rect: Rect,
    numbers: &[Option<usize>],
    gutter: f32,
    line: &DiffLine,
    sign: bool,
) {
    let (bg, fg, mark) = match line.tag {
        LineTag::Equal => (None, theme.text_editor, ' '),
        LineTag::Insert => (Some(theme.diff_added_bg), theme.text_editor, '+'),
        LineTag::Delete => (Some(theme.diff_removed_bg), theme.text_editor, '−'),
    };
    if let Some(bg) = bg {
        ui.painter().rect_filled(rect, 0.0, bg);
    }
    let mut x = rect.left() + 2.0;
    for n in numbers {
        let text = n.map(|n| n.to_string()).unwrap_or_default();
        let galley = ui.painter().layout_no_wrap(text, font.clone(), theme.line_number);
        let y = rect.center().y - galley.size().y / 2.0;
        ui.painter().galley(pos2(x + gutter - 6.0 - galley.size().x, y), galley, theme.line_number);
        x += gutter;
    }
    if sign {
        let color = match line.tag {
            LineTag::Insert => theme.diff_added,
            LineTag::Delete => theme.diff_removed,
            LineTag::Equal => theme.text_muted,
        };
        paint_text(ui, x, rect, &mark.to_string(), font, color);
    }
    x += ui.fonts_mut(|f| f.glyph_width(font, '0')) * 1.5;
    let mut job = LayoutJob::default();
    let emph_bg = match line.tag {
        LineTag::Insert => theme.diff_added.gamma_multiply(0.35),
        LineTag::Delete => theme.diff_removed.gamma_multiply(0.35),
        LineTag::Equal => Color32::TRANSPARENT,
    };
    let fmt = |background: Color32| TextFormat { font_id: font.clone(), color: fg, background, ..Default::default() };
    if line.segments.is_empty() {
        job.append(&expand_tabs(&line.text), 0.0, fmt(Color32::TRANSPARENT));
    } else {
        for (emph, seg) in &line.segments {
            job.append(&expand_tabs(seg), 0.0, fmt(if *emph { emph_bg } else { Color32::TRANSPARENT }));
        }
    }
    let galley = ui.painter().layout_job(job);
    let y = rect.center().y - galley.size().y / 2.0;
    let clip = Rect::from_min_max(pos2(x, rect.top()), rect.max);
    ui.painter().with_clip_rect(clip).galley(pos2(x, y), galley, fg);
}

fn expand_tabs(s: &str) -> String {
    if s.contains('\t') { s.replace('\t', "    ") } else { s.to_string() }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn line(tag: LineTag, text: &str) -> DiffLine {
        DiffLine { tag, old: None, new: None, text: text.into(), segments: Vec::new() }
    }

    #[test]
    fn find_matches_rows_ignoring_case_and_skips_headers() {
        let a = line(LineTag::Equal, "fn Alpha() {}");
        let b = line(LineTag::Insert, "let beta = 1;");
        let c = line(LineTag::Delete, "ALPHA");
        let rows = vec![
            (Row::Header("@@ alpha @@".into()), None),
            (Row::Line(&a), None),
            (Row::Line(&b), Some(0)),
            (Row::Pair(Some(&c), None), Some(1)),
            (Row::Pair(None, None), None),
        ];
        assert_eq!(matching_rows(&rows, "alpha"), vec![1, 3]);
        assert_eq!(matching_rows(&rows, "BETA"), vec![2]);
        assert!(matching_rows(&rows, "gamma").is_empty());
    }
}
