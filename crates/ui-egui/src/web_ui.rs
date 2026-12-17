//! A web pane: address bar, then the page as readable text. The page is laid out once per page
//! and width (galleys cached here) and only the blocks in view are painted, so a long page or
//! nine panes cost little. Keyboard (content focused): j/k or arrows scroll, Space/⇧Space page,
//! g/G top/bottom, f shows numbered link hints (type the number; ⇧F opens in a new pane),
//! H/L or ⌘←/⌘→ back/forward, r reload, o or ⌘L the address bar, ⇧O the system browser.

use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use egui::text::{LayoutJob, TextFormat};
use egui::{Align2, Event, FontId, Galley, Id, Key, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::web::WebPage;
use codecraft_engine::webpage::{Block, Span};

use crate::theme::Theme;
use crate::{UiState, run_command};

const PAD: f32 = 14.0;
const MAX_WIDTH: f32 = 860.0;
const BAR_H: f32 = 26.0;

/// View state of the web panes (kept in [`UiState`]).
#[derive(Default)]
pub struct WebUi {
    laid: HashMap<u64, Laid>,
    /// The address bar's text while editing, by page.
    address: HashMap<u64, String>,
    /// Link hints: the page and the digits typed so far (and "open in a new pane").
    hints: Option<(u64, String, bool)>,
    scroll: HashMap<u64, Scroll>,
}

#[derive(Clone, Copy)]
enum Scroll {
    By(f32),
    Pages(f32),
    Top,
    Bottom,
}

struct Laid {
    key: (u64, u32, bool, u32),
    items: Vec<Item>,
    height: f32,
}

struct Item {
    y: f32,
    x: f32,
    galley: Arc<Galley>,
    /// Character ranges of the galley that are links (index into `Page::links`).
    links: Vec<(Range<usize>, usize)>,
    kind: ItemKind,
}

#[derive(Clone, Copy, PartialEq)]
enum ItemKind {
    Text,
    Code,
    Quote,
    Rule,
}

/// The content area's widget id (keyboard focus).
fn content_id(page: u64) -> Id {
    Id::new(("web-content", page))
}
fn address_id(page: u64) -> Id {
    Id::new(("web-address", page))
}

/// The focused web page whose content has keyboard focus.
pub(crate) fn focused_content(ctx: &egui::Context, s: &Session) -> Option<u64> {
    let page = match s.panes.layout.focused().map(|p| &p.view) {
        Some(codecraft_engine::workspace::panes::PaneView::Web { page }) => *page,
        _ => return None,
    };
    ctx.memory(|m| m.has_focus(content_id(page))).then_some(page)
}

/// Paint web page `id` in `rect`. True when the pane was clicked.
pub(crate) fn pane(ui: &mut Ui, s: &mut Session, st: &mut UiState, id: u64, rect: Rect, focused: bool) -> bool {
    let theme = st.theme.clone();
    let Some(page) = s.web.page(id) else { return false };
    let mut actions: Vec<(&'static str, Value)> = Vec::new();
    let bar = Rect::from_min_size(rect.min, vec2(rect.width(), BAR_H));
    let body = Rect::from_min_max(pos2(rect.left(), bar.bottom()), rect.max);
    let mut clicked = false;

    // Address bar.
    let (focus_address, url, loading, can_back, can_forward, blocked) = (
        page.focus_address && focused,
        page.url.clone(),
        page.loading,
        page.can_back(),
        page.can_forward(),
        page.page.as_ref().map(|p| p.blocked).unwrap_or(0),
    );
    ui.scope_builder(egui::UiBuilder::new().max_rect(bar.shrink2(vec2(4.0, 2.0))).id_salt(("web-bar", id)), |ui| {
        ui.horizontal_centered(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            if ui.add_enabled(can_back, egui::Button::new("←").small()).on_hover_text("Back (H, ⌘←)").clicked() {
                actions.push(("web.back", json!({ "page": id })));
            }
            if ui.add_enabled(can_forward, egui::Button::new("→").small()).on_hover_text("Forward (L, ⌘→)").clicked() {
                actions.push(("web.forward", json!({ "page": id })));
            }
            if ui.small_button("⟳").on_hover_text("Reload (r)").clicked() {
                actions.push(("web.reload", json!({ "page": id })));
            }
            let right = 60.0 + if blocked > 0 { 40.0 } else { 0.0 };
            let text = st.web.address.entry(id).or_insert_with(|| url.clone());
            let editing = ui.memory(|m| m.has_focus(address_id(id)));
            if !editing && *text != url {
                *text = url.clone();
            }
            let resp = ui.add(
                egui::TextEdit::singleline(text)
                    .id(address_id(id))
                    .hint_text("Address or search words")
                    .desired_width((ui.available_width() - right).max(60.0))
                    .font(FontId::proportional(12.5)),
            );
            if focus_address {
                resp.request_focus();
                if let Some(mut state) = egui::TextEdit::load_state(ui.ctx(), address_id(id)) {
                    let all = egui::text::CCursorRange::two(egui::text::CCursor::new(0), egui::text::CCursor::new(text.chars().count()));
                    state.cursor.set_char_range(Some(all));
                    state.store(ui.ctx(), address_id(id));
                }
            }
            if resp.lost_focus() {
                if ui.input(|i| i.key_pressed(Key::Enter)) && !text.trim().is_empty() {
                    actions.push(("web.navigate", json!({ "page": id, "url": text.trim() })));
                    ui.memory_mut(|m| m.request_focus(content_id(id)));
                } else if ui.input(|i| i.key_pressed(Key::Escape)) {
                    *text = url.clone();
                    ui.memory_mut(|m| m.request_focus(content_id(id)));
                }
            }
            if resp.clicked() {
                clicked = true;
            }
            if loading {
                ui.spinner();
            }
            if blocked > 0 {
                ui.label(RichText::new(format!("🛡{blocked}")).small().color(theme.text_muted))
                    .on_hover_text(format!("{blocked} ads, trackers or boxes removed"));
            }
            if ui.small_button("⇗").on_hover_text("Open in your browser (⇧O)").clicked() {
                actions.push(("web.openExternal", json!({ "page": id })));
            }
        });
    });
    if focus_address && let Some(p) = s.web.page_mut(id) {
        p.focus_address = false;
    }

    // Content.
    let painter = ui.painter_at(body);
    painter.rect_filled(body, 0.0, theme.editor_bg);
    let resp = ui.interact(body, content_id(id), Sense::click());
    if resp.clicked() || resp.secondary_clicked() {
        clicked = true;
        resp.request_focus();
    }
    if focused && s.web.focus_requested {
        s.web.focus_requested = false;
        if !ui.memory(|m| m.has_focus(address_id(id))) {
            ui.memory_mut(|m| m.request_focus(content_id(id)));
        }
    }
    let Some(page) = s.web.page(id) else { return clicked };
    if let Some(e) = &page.error {
        let mut child = ui.new_child(egui::UiBuilder::new().max_rect(body.shrink(PAD)));
        child.label(RichText::new("Could not load the page").strong().color(theme.error));
        child.label(RichText::new(e).color(theme.text_muted));
        child.horizontal(|ui| {
            if ui.button("Retry").clicked() {
                actions.push(("web.reload", json!({ "page": id })));
            }
            if ui.button("Open in Browser").clicked() {
                actions.push(("web.openExternal", json!({ "page": id })));
            }
        });
    } else if page.page.is_none() {
        let msg = if page.loading { "Loading…".to_string() } else { "Type an address or search words above (⌘L).".to_string() };
        painter.text(body.center(), Align2::CENTER_CENTER, msg, FontId::proportional(13.0), theme.text_muted);
    } else {
        content(ui, s, st, id, body, &theme, &mut actions);
    }
    for (cmd, params) in actions {
        run_command(s, st, cmd, &params);
        ui.ctx().request_repaint();
    }
    clicked
}

fn content(ui: &mut Ui, s: &mut Session, st: &mut UiState, id: u64, body: Rect, theme: &Theme, actions: &mut Vec<(&'static str, Value)>) {
    let Some(web) = s.web.page(id) else { return };
    let hints = st.web.hints.as_ref().is_some_and(|(p, ..)| *p == id);
    let font = s.ws.settings.editor_font_size.clamp(8.0, 32.0) + 1.0;
    let width = (body.width() - 2.0 * PAD - 10.0).clamp(80.0, MAX_WIDTH);
    let key = (web.seq, width.to_bits(), hints, font.to_bits());
    if st.web.laid.get(&id).is_none_or(|l| l.key != key) {
        let laid = layout(ui, web, width, hints, font, theme, key);
        st.web.laid.insert(id, laid);
    }
    let scroll_top = web.scroll_top;
    if scroll_top && let Some(p) = s.web.page_mut(id) {
        p.scroll_top = false;
    }
    let Some(laid) = st.web.laid.get(&id) else { return };
    let pending = st.web.scroll.remove(&id);
    let left = body.left() + ((body.width() - width) / 2.0).max(PAD);
    let mut area = egui::ScrollArea::vertical().id_salt(("web-scroll", id)).auto_shrink([false, false]);
    if scroll_top {
        area = area.vertical_scroll_offset(0.0);
    }
    let mut hovered_link: Option<(usize, bool)> = None;
    ui.scope_builder(egui::UiBuilder::new().max_rect(body).id_salt(("web-body", id)), |ui| {
        area.show_viewport(ui, |ui, viewport| {
            ui.set_min_size(vec2(body.width() - 12.0, laid.height + PAD));
            match pending {
                Some(Scroll::By(dy)) => ui.scroll_with_delta(vec2(0.0, -dy)),
                Some(Scroll::Pages(n)) => ui.scroll_with_delta(vec2(0.0, -n * (body.height() - 40.0).max(40.0))),
                Some(Scroll::Top) => ui.scroll_with_delta(vec2(0.0, 1e9)),
                Some(Scroll::Bottom) => ui.scroll_with_delta(vec2(0.0, -1e9)),
                None => {}
            }
            let origin = ui.min_rect().min;
            let top = origin.y;
            let painter = ui.painter();
            let pointer = ui.input(|i| i.pointer.hover_pos()).filter(|p| body.contains(*p));
            let clicked = ui.input(|i| i.pointer.primary_clicked());
            let cmd = ui.input(|i| i.modifiers.command);
            // The first item that ends below the viewport's top.
            let first = laid.items.partition_point(|it| it.y + it.galley.size().y < viewport.top());
            for item in laid.items.iter().skip(first) {
                if item.y > viewport.bottom() {
                    break;
                }
                let pos = pos2(left + item.x, top + item.y);
                let size = item.galley.size();
                match item.kind {
                    ItemKind::Code => {
                        let r = Rect::from_min_size(pos - vec2(6.0, 4.0), vec2(width - item.x + 12.0, size.y + 8.0));
                        painter.rect_filled(r, 4.0, theme.caret_row);
                    }
                    ItemKind::Quote => {
                        painter.rect_filled(Rect::from_min_size(pos - vec2(10.0, 0.0), vec2(3.0, size.y)), 0.0, theme.border);
                    }
                    ItemKind::Rule => {
                        painter.hline(left..=left + width, pos.y + 6.0, Stroke::new(1.0, theme.separator));
                        continue;
                    }
                    ItemKind::Text => {}
                }
                painter.galley(pos, item.galley.clone(), theme.text_editor);
                if let Some(p) = pointer
                    && !item.links.is_empty()
                    && Rect::from_min_size(pos, size).contains(p)
                {
                    let c = item.galley.cursor_from_pos(p - pos).index.0;
                    if let Some((_, link)) = item.links.iter().find(|(r, _)| r.contains(&c)) {
                        hovered_link = Some((*link, clicked));
                        if clicked {
                            let page_url = s.web.page(id).and_then(|w| w.page.as_ref()).and_then(|p| p.links.get(*link).cloned());
                            if let Some(url) = page_url {
                                if cmd {
                                    actions.push(("web.open", json!({ "url": url })));
                                } else {
                                    actions.push(("web.followLink", json!({ "page": id, "link": link + 1 })));
                                }
                            }
                        }
                    }
                }
            }
        });
    });
    if let Some((link, _)) = hovered_link {
        ui.ctx().set_cursor_icon(egui::CursorIcon::PointingHand);
        if let Some(url) = s.web.page(id).and_then(|w| w.page.as_ref()).and_then(|p| p.links.get(link)) {
            let p = ui.painter_at(body);
            let galley = ui.fonts_mut(|f| f.layout_no_wrap(url.clone(), FontId::proportional(11.5), theme.text_muted));
            let r = Rect::from_min_size(pos2(body.left() + 2.0, body.bottom() - galley.size().y - 6.0), galley.size() + vec2(10.0, 4.0));
            p.rect_filled(r, 3.0, theme.popup_bg);
            p.galley(r.min + vec2(5.0, 2.0), galley, theme.text_muted);
        }
    }
}

fn layout(ui: &Ui, web: &WebPage, width: f32, hints: bool, font: f32, theme: &Theme, key: (u64, u32, bool, u32)) -> Laid {
    let mut items = Vec::new();
    let mut y = PAD;
    let Some(page) = web.page.as_ref() else { return Laid { key, items, height: y } };
    let body = FontId::proportional(font);
    let mono = FontId::monospace(font - 1.0);
    let gap = font * 0.7;
    for block in &page.blocks {
        let (job, links, x, kind) = match block {
            Block::Heading { level, spans } => {
                let size = match level {
                    1 => font * 1.6,
                    2 => font * 1.35,
                    3 => font * 1.15,
                    _ => font * 1.05,
                };
                y += gap * 0.6;
                let (job, links) = spans_job(spans, &FontId::proportional(size), theme, hints, true, String::new());
                (job, links, 0.0, ItemKind::Text)
            }
            Block::Paragraph { spans } => {
                let (job, links) = spans_job(spans, &body, theme, hints, false, String::new());
                (job, links, 0.0, ItemKind::Text)
            }
            Block::Item { depth, marker, spans } => {
                let indent = 18.0 * f32::from(*depth);
                let prefix = if marker.is_empty() { String::new() } else { format!("{marker} ") };
                let (job, links) = spans_job(spans, &body, theme, hints, false, prefix);
                (job, links, indent, ItemKind::Text)
            }
            Block::Quote { spans } => {
                let (job, links) = spans_job(spans, &body, theme, hints, false, String::new());
                (job, links, 14.0, ItemKind::Quote)
            }
            Block::Code { text, .. } => {
                let mut job = LayoutJob::single_section(text.clone(), TextFormat::simple(mono.clone(), theme.text_editor));
                job.wrap.max_width = width - 12.0;
                (job, Vec::new(), 6.0, ItemKind::Code)
            }
            Block::Row { cells, header } => {
                let mut job = LayoutJob::default();
                let mut links = Vec::new();
                let mut chars = 0usize;
                for (i, cell) in cells.iter().enumerate() {
                    if i > 0 {
                        let sep = "   │   ";
                        job.append(sep, 0.0, TextFormat::simple(body.clone(), theme.separator));
                        chars += sep.chars().count();
                    }
                    let (cj, cl) = spans_job(cell, &body, theme, hints, *header, String::new());
                    for (r, l) in cl {
                        links.push((r.start + chars..r.end + chars, l));
                    }
                    chars += cj.text.chars().count();
                    for s in cj.sections {
                        let text = cj.text.get(s.byte_range.start.0..s.byte_range.end.0).unwrap_or("");
                        job.append(text, 0.0, s.format);
                    }
                }
                (job, links, 0.0, ItemKind::Text)
            }
            Block::Rule => {
                items.push(Item { y, x: 0.0, galley: ui.fonts_mut(|f| f.layout_job(LayoutJob::default())), links: Vec::new(), kind: ItemKind::Rule });
                y += 12.0 + gap;
                continue;
            }
        };
        let mut job = job;
        if kind != ItemKind::Code {
            job.wrap.max_width = (width - x).max(40.0);
        }
        let galley = ui.fonts_mut(|f| f.layout_job(job));
        let h = galley.size().y;
        let extra = if kind == ItemKind::Code { 8.0 } else { 0.0 };
        items.push(Item { y: y + extra / 2.0, x, galley, links, kind });
        y += h + extra + if matches!(block, Block::Item { .. } | Block::Row { .. }) { gap * 0.4 } else { gap };
    }
    Laid { key, items, height: y }
}

/// The spans as one job, with the char ranges that are links; with `hints`, each link starts
/// with its number.
fn spans_job(spans: &[Span], font: &FontId, theme: &Theme, hints: bool, strong: bool, prefix: String) -> (LayoutJob, Vec<(Range<usize>, usize)>) {
    let mut job = LayoutJob::default();
    let mut links = Vec::new();
    let mut chars = 0usize;
    if !prefix.is_empty() {
        chars += prefix.chars().count();
        job.append(&prefix, 0.0, TextFormat::simple(font.clone(), theme.text_muted));
    }
    let mut last_link = None;
    for span in spans {
        if hints && let Some(l) = span.link
            && last_link != Some(l)
        {
            let tag = format!("[{}]", l + 1);
            let mut f = TextFormat::simple(FontId::monospace(font.size * 0.8), theme.editor_bg);
            f.background = theme.warning;
            chars += tag.chars().count();
            job.append(&tag, 0.0, f);
            job.append(" ", 0.0, TextFormat::simple(font.clone(), theme.text_editor));
            chars += 1;
        }
        last_link = span.link;
        let mut f = TextFormat::simple(
            if span.style.code { FontId::monospace(font.size * 0.92) } else { font.clone() },
            if span.link.is_some() {
                theme.link
            } else if strong || span.style.bold {
                theme.text
            } else {
                theme.text_editor
            },
        );
        f.italics = span.style.italic;
        if span.style.code {
            f.background = theme.inlay_bg;
        }
        if span.link.is_some() {
            f.underline = Stroke::new(1.0, theme.link.gamma_multiply(0.5));
        }
        let n = span.text.chars().count();
        if let Some(l) = span.link {
            links.push((chars..chars + n, l));
        }
        chars += n;
        job.append(&span.text, 0.0, f);
    }
    (job, links)
}

/// Keys while a web page's content has focus. Terminal Mode's pane shortcuts come first.
pub(crate) fn handle_keys(ctx: &egui::Context, events: &[Event], s: &mut Session, st: &mut UiState, page: u64) {
    for ev in events {
        let Event::Key { key, pressed: true, modifiers: m, .. } = ev else { continue };
        if let Some((id, params)) = crate::pane_grid::shortcut(s, *key, m) {
            ctx.input_mut(|i| i.consume_key(*m, *key));
            run_command(s, st, id, &params);
            continue;
        }
        // Link hints take digits, Enter and Escape.
        if let Some((p, digits, new_pane)) = st.web.hints.clone()
            && p == page
        {
            match key {
                Key::Escape => st.web.hints = None,
                Key::Backspace => {
                    let mut d = digits;
                    d.pop();
                    st.web.hints = Some((p, d, new_pane));
                }
                Key::Enter => {
                    st.web.hints = None;
                    follow(s, st, page, &digits, new_pane);
                }
                _ => {
                    if let Some(d) = digit(*key) {
                        let typed = format!("{digits}{d}");
                        let links = s.web.page(page).and_then(|w| w.page.as_ref()).map(|p| p.links.len()).unwrap_or(0);
                        // Follow as soon as no longer number could start with these digits.
                        let n: usize = typed.parse().unwrap_or(0);
                        if n.saturating_mul(10) > links {
                            st.web.hints = None;
                            follow(s, st, page, &typed, new_pane);
                        } else {
                            st.web.hints = Some((p, typed, new_pane));
                        }
                    }
                }
            }
            ctx.request_repaint();
            continue;
        }
        if m.command {
            match key {
                Key::ArrowLeft if !m.alt && !m.ctrl => run_command(s, st, "web.back", &json!({ "page": page })),
                Key::ArrowRight if !m.alt && !m.ctrl => run_command(s, st, "web.forward", &json!({ "page": page })),
                Key::ArrowUp => scroll(st, page, Scroll::Top),
                Key::ArrowDown => scroll(st, page, Scroll::Bottom),
                Key::C => {
                    if let Some(url) = s.web.page(page).map(|w| w.url.clone()) {
                        ctx.copy_text(url);
                    }
                }
                _ => {
                    // Other ⌘ shortcuts run their IDE commands, as in the terminal.
                    let found = st
                        .bindings
                        .iter()
                        .find(|b| b.context == codecraft_engine::Context::Global && b.shortcut.matches(*key, m) && !b.id.starts_with("edit."))
                        .map(|b| b.id);
                    if let Some(id) = found {
                        ctx.input_mut(|i| i.consume_key(*m, *key));
                        run_command(s, st, id, &Value::Null);
                    }
                }
            }
            continue;
        }
        if m.ctrl || m.alt {
            continue;
        }
        match (key, m.shift) {
            (Key::J, false) | (Key::ArrowDown, _) => scroll(st, page, Scroll::By(48.0)),
            (Key::K, false) | (Key::ArrowUp, _) => scroll(st, page, Scroll::By(-48.0)),
            (Key::Space, false) | (Key::PageDown, _) => scroll(st, page, Scroll::Pages(1.0)),
            (Key::Space, true) | (Key::PageUp, _) => scroll(st, page, Scroll::Pages(-1.0)),
            (Key::G, false) | (Key::Home, _) => scroll(st, page, Scroll::Top),
            (Key::G, true) | (Key::End, _) => scroll(st, page, Scroll::Bottom),
            (Key::F, shift) => st.web.hints = Some((page, String::new(), shift)),
            (Key::H, true) => run_command(s, st, "web.back", &json!({ "page": page })),
            (Key::L, true) => run_command(s, st, "web.forward", &json!({ "page": page })),
            (Key::R, false) => run_command(s, st, "web.reload", &json!({ "page": page })),
            (Key::O, false) => run_command(s, st, "web.focusAddress", &json!({ "page": page })),
            (Key::O, true) => run_command(s, st, "web.openExternal", &json!({ "page": page })),
            _ => {}
        }
        ctx.request_repaint();
    }
}

fn scroll(st: &mut UiState, page: u64, how: Scroll) {
    st.web.scroll.insert(page, how);
}

fn digit(key: Key) -> Option<char> {
    Some(match key {
        Key::Num0 => '0',
        Key::Num1 => '1',
        Key::Num2 => '2',
        Key::Num3 => '3',
        Key::Num4 => '4',
        Key::Num5 => '5',
        Key::Num6 => '6',
        Key::Num7 => '7',
        Key::Num8 => '8',
        Key::Num9 => '9',
        _ => return None,
    })
}

fn follow(s: &mut Session, st: &mut UiState, page: u64, digits: &str, new_pane: bool) {
    let Ok(n) = digits.parse::<u64>() else { return };
    run_command(s, st, "web.followLink", &json!({ "page": page, "link": n, "newPane": new_pane }));
}

/// Forget layouts of closed pages.
pub(crate) fn retain(st: &mut UiState, pages: &[u64]) {
    st.web.laid.retain(|id, _| pages.contains(id));
    st.web.address.retain(|id, _| pages.contains(id));
    st.web.scroll.retain(|id, _| pages.contains(id));
}
