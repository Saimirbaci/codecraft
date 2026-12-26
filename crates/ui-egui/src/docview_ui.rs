//! The document viewer tab (PDF and DOCX; engine `docview`): a toolbar (page, zoom, find, copy,
//! open in PdfCraft/WordCraft) over the pages, laid out one below the other. Only the pages in
//! view are asked for (`docview::want_pages`) and painted; their textures are cached here by the
//! engine's image generation and dropped with the images.

use std::collections::HashMap;

use egui::{Align, Color32, ColorImage, Id, Key, Layout, Rect, RichText, Sense, Stroke, TextureHandle, TextureOptions, Ui, pos2, vec2};
use serde_json::json;

use codecraft_engine::Session;
use codecraft_engine::docview::{self, DocView, ViewState};
use codecraft_engine::workspace::DocId;

use crate::theme::Theme;
use crate::{UiState, run_command};

/// Logical pixels per point at 100% (96 dpi screens over 72 points per inch).
const PX_PER_PT: f32 = 96.0 / 72.0;
const GAP: f32 = 12.0;
const MARGIN: f32 = 16.0;

#[derive(Default)]
pub struct DocViewUi {
    /// (doc, page) → (image generation, texture).
    textures: HashMap<(DocId, usize), (u64, TextureHandle)>,
    /// The find field's text, by document.
    find: HashMap<DocId, String>,
    /// Copy Page Text clicked: copy when the text has been read (doc, page).
    copy_pending: Option<(DocId, usize)>,
    /// The page at the top of the view, by document (toolbar's page number).
    top_page: HashMap<DocId, usize>,
}

fn find_id(doc: DocId) -> Id {
    Id::new(("docview-find", doc.0))
}

/// Show the viewer for `doc` (an open viewer document) in the editor area.
pub fn show(ui: &mut Ui, s: &mut Session, st: &mut UiState, doc: DocId) {
    let theme = st.theme.clone();
    let Some(v) = s.docview.view(doc) else {
        ui.label(RichText::new("The document viewer is not available").color(theme.text_muted));
        return;
    };
    let path = v.path.clone();
    let full_width = ui.available_width();
    toolbar(ui, s, st, &theme, doc, full_width);
    ui.separator();
    let Some(v) = s.docview.view(doc) else { return };
    match &v.state {
        ViewState::Failed { message } if v.pages.is_empty() => {
            let message = message.clone();
            failed(ui, s, st, &theme, &path, &message);
            return;
        }
        ViewState::Opening if v.pages.is_empty() => {
            ui.add_space(24.0);
            ui.vertical_centered(|ui| {
                ui.spinner();
                ui.label(RichText::new(format!("Opening {}…", file_name(&path))).color(theme.text_muted));
            });
            return;
        }
        _ => {}
    }
    pages(ui, s, st, &theme, doc);
    // Copy Page Text: once the engine has the text, put it on the clipboard.
    if let Some((d, page)) = st.docview.copy_pending
        && d == doc
        && let Some(text) = s.docview.view(doc).and_then(|v| docview::page_text(v, page))
    {
        ui.ctx().copy_text(text);
        s.status = format!("Copied the text of page {}", page + 1);
        st.docview.copy_pending = None;
    }
    // Textures of images the engine dropped (or of closed documents) go too.
    let alive: HashMap<(DocId, usize), u64> = s
        .docview
        .views
        .iter()
        .flat_map(|(d, v)| v.images.iter().map(move |(p, i)| ((*d, *p), i.generation)))
        .collect();
    st.docview.textures.retain(|k, (g, _)| alive.get(k) == Some(g));
}

fn file_name(path: &std::path::Path) -> String {
    path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn failed(ui: &mut Ui, s: &mut Session, st: &mut UiState, theme: &Theme, path: &std::path::Path, message: &str) {
    ui.add_space(24.0);
    ui.vertical_centered(|ui| {
        ui.label(RichText::new(format!("Cannot show {}", file_name(path))).strong());
        ui.label(RichText::new(message).color(theme.text_muted));
        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Reload").clicked() {
                run_command(s, st, "docview.reload", &json!({ "path": path.display().to_string() }));
            }
            let app = docview::editor_app(path).1;
            if ui.button(format!("Open in {app}")).clicked() {
                run_command(s, st, "docview.openExternal", &json!({ "path": path.display().to_string() }));
            }
        });
    });
}

fn toolbar(ui: &mut Ui, s: &mut Session, st: &mut UiState, theme: &Theme, doc: DocId, full_width: f32) {
    let Some(v) = s.docview.view(doc) else { return };
    let path = v.path.display().to_string();
    let pages = v.pages.len();
    let zoom = v.zoom;
    let kind = v.kind.clone().unwrap_or_default().to_uppercase();
    let (current, total) = (v.find.current, v.find.matches.len());
    let pending = v.find.pending_pages;
    let warnings = v.warnings.clone();
    let app = docview::editor_app(&v.path).1;
    let top = st.docview.top_page.get(&doc).copied().unwrap_or(0);
    let p = json!({ "path": path });
    let mut cmds: Vec<(&str, serde_json::Value)> = Vec::new();
    ui.horizontal(|ui| {
        if !kind.is_empty() {
            ui.label(RichText::new(kind).small().color(theme.text_muted));
        }
        ui.label(format!("Page {} of {pages}", (top + 1).min(pages.max(1))));
        ui.separator();
        if ui.small_button("−").on_hover_text("Zoom out").clicked() {
            cmds.push(("docview.zoomOut", p.clone()));
        }
        if ui.small_button(format!("{:.0}%", zoom * 100.0)).on_hover_text("Actual size (100%)").clicked() {
            cmds.push(("docview.zoom", json!({ "path": path, "zoom": 1.0 })));
        }
        if ui.small_button("+").on_hover_text("Zoom in").clicked() {
            cmds.push(("docview.zoomIn", p.clone()));
        }
        if ui.small_button("Fit Width").clicked() {
            let widest = s.docview.view(doc).map(|v| v.pages.iter().map(|p| p.width).fold(0.0f32, f32::max)).unwrap_or(0.0);
            if widest > 0.0 {
                // The widest page fills the tab (less the margins and a scroll bar).
                let z = (full_width - 2.0 * MARGIN - 16.0).max(100.0) / (widest * PX_PER_PT);
                cmds.push(("docview.zoom", json!({ "path": path, "zoom": z })));
            }
        }
        ui.separator();
        let text = st.docview.find.entry(doc).or_default();
        let resp = ui.add(egui::TextEdit::singleline(text).id(find_id(doc)).hint_text("Find in document").desired_width(160.0));
        if resp.changed() {
            cmds.push(("docview.find", json!({ "path": path, "query": text.clone() })));
        }
        if resp.lost_focus() && ui.input(|i| i.key_pressed(Key::Enter)) {
            let back = ui.input(|i| i.modifiers.shift);
            cmds.push((if back { "docview.findPrevious" } else { "docview.findNext" }, p.clone()));
            resp.request_focus();
        }
        if !text.is_empty() {
            let label = match (current, total) {
                (_, 0) if pending > 0 => "searching…".to_string(),
                (_, 0) => "no matches".to_string(),
                (Some(c), n) => format!("{} of {n}{}", c + 1, if pending > 0 { "+" } else { "" }),
                (None, n) => format!("{n}"),
            };
            ui.label(RichText::new(label).small().color(theme.text_muted));
            if ui.small_button("↑").on_hover_text("Previous match (⇧↩)").clicked() {
                cmds.push(("docview.findPrevious", p.clone()));
            }
            if ui.small_button("↓").on_hover_text("Next match (↩)").clicked() {
                cmds.push(("docview.findNext", p.clone()));
            }
        }
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.button(format!("Open in {app}")).on_hover_text(format!("Edit the file in {app}; this view reloads when it is saved")).clicked() {
                cmds.push(("docview.openExternal", p.clone()));
            }
            if ui.button("Copy Page Text").on_hover_text("Copy the text of the page at the top of the view").clicked() {
                st.docview.copy_pending = Some((doc, top));
                cmds.push(("docview.pageText", json!({ "path": path, "page": top + 1 })));
            }
            if !warnings.is_empty() {
                ui.label(RichText::new("⚠").color(theme.warning)).on_hover_text(warnings.join("\n"));
            }
        });
    });
    for (id, params) in cmds {
        run_command(s, st, id, &params);
    }
}

/// Where each page goes at `zoom`: (top, size) in logical pixels within the content.
fn layout(v: &DocView, zoom: f32) -> (Vec<(f32, egui::Vec2)>, f32, f32) {
    let mut y = MARGIN;
    let mut widest: f32 = 0.0;
    let mut out = Vec::with_capacity(v.pages.len());
    for p in &v.pages {
        let size = vec2(p.width * PX_PER_PT * zoom, p.height * PX_PER_PT * zoom);
        out.push((y, size));
        y += size.y + GAP;
        widest = widest.max(size.x);
    }
    (out, y + MARGIN - GAP, widest + 2.0 * MARGIN)
}

fn pages(ui: &mut Ui, s: &mut Session, st: &mut UiState, theme: &Theme, doc: DocId) {
    let Some(v) = s.docview.view(doc) else { return };
    let zoom = v.zoom;
    let (slots, height, width) = layout(v, zoom);
    let reveal = v.reveal_page;
    let ppp = ui.ctx().pixels_per_point();
    let mut area = egui::ScrollArea::both().id_salt(("docview", doc.0)).auto_shrink([false, false]);
    if let Some(page) = reveal
        && let Some((y, _)) = slots.get(page)
    {
        area = area.vertical_scroll_offset((*y - MARGIN).max(0.0));
    }
    let mut visible: Vec<usize> = Vec::new();
    let mut top_page = 0usize;
    area.show_viewport(ui, |ui, viewport| {
        let avail = ui.available_width();
        let (rect, _) = ui.allocate_exact_size(vec2(width.max(avail), height), Sense::hover());
        let origin = rect.min;
        let x0 = |w: f32| origin.x + ((width.max(avail) - w) / 2.0).max(MARGIN);
        let Some(v) = s.docview.view(doc) else { return };
        let current = v.find.current.and_then(|c| v.find.matches.get(c)).cloned();
        let mut top_found = false;
        for (page, (y, size)) in slots.iter().enumerate() {
            let page_rect = Rect::from_min_size(pos2(x0(size.x), origin.y + y), *size);
            let view_rect = viewport.translate(origin.to_vec2());
            if !page_rect.intersects(view_rect.expand(size.y * 0.5)) {
                continue;
            }
            if !top_found && page_rect.max.y > view_rect.min.y + 1.0 {
                top_page = page;
                top_found = true;
            }
            visible.push(page);
            let painter = ui.painter_at(page_rect.expand(4.0));
            painter.rect_filled(page_rect.translate(vec2(2.0, 2.0)), 2.0, theme.border);
            let texture = v.image(page).and_then(|img| texture(ui, st, doc, page, img));
            match texture {
                Some(t) => {
                    painter.image(t.id(), page_rect, Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)), Color32::WHITE);
                }
                None => {
                    painter.rect_filled(page_rect, 2.0, theme.panel_bg);
                    let label = if v.failed_pages.contains(&page) { "This page could not be shown" } else { "Rendering…" };
                    painter.text(page_rect.center(), egui::Align2::CENTER_CENTER, label, egui::FontId::proportional(12.0), theme.text_muted);
                }
            }
            painter.rect_stroke(page_rect, 2.0, Stroke::new(1.0, theme.separator), egui::StrokeKind::Outside);
            // Find matches on this page; the current one stronger.
            let scale = PX_PER_PT * zoom;
            for m in v.find.matches.iter().filter(|m| m.page == page) {
                let strong = current.as_ref().is_some_and(|c| c == m);
                let color = if strong { theme.find_match_current } else { theme.find_match };
                for r in &m.rects {
                    let hl = Rect::from_min_size(page_rect.min + vec2(r[0], r[1]) * scale, vec2(r[2], r[3]) * scale);
                    painter.rect_filled(hl, 1.0, color.gamma_multiply(0.45));
                }
            }
        }
    });
    if reveal.is_some()
        && let Some(v) = s.docview.views.get_mut(&doc)
    {
        v.reveal_page = None;
    }
    st.docview.top_page.insert(doc, top_page);
    // Render what is in view, sharp for this screen.
    docview::want_pages(s, doc, &visible, PX_PER_PT * zoom * ppp);
    if s.docview.view(doc).is_some_and(|v| visible.iter().any(|p| v.image(*p).is_none() && !v.failed_pages.contains(p))) {
        ui.ctx().request_repaint_after(std::time::Duration::from_millis(50));
    }
}

/// The texture of a page image, uploaded once per image generation.
fn texture(ui: &Ui, st: &mut UiState, doc: DocId, page: usize, img: &docview::PageImage) -> Option<TextureHandle> {
    if let Some((g, t)) = st.docview.textures.get(&(doc, page))
        && *g == img.generation
    {
        return Some(t.clone());
    }
    let (w, h) = (img.width as usize, img.height as usize);
    if w == 0 || h == 0 || img.rgba.len() != w.saturating_mul(h).saturating_mul(4) {
        return None;
    }
    let color = ColorImage::from_rgba_unmultiplied([w, h], &img.rgba);
    let t = ui.ctx().load_texture(format!("docview-{}-{page}-{}", doc.0, img.generation), color, TextureOptions::LINEAR);
    st.docview.textures.insert((doc, page), (img.generation, t.clone()));
    Some(t)
}
