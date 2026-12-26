//! DOCX backend: WordCraft's reader (`wordcraft-docx`), page layout (`wordcraft-layout`) and
//! vello_cpu rasteriser (`wordcraft-render`), with fonts from `wordcraft-fonts` (bundled OFL
//! families, then the system's fonts).

use std::path::Path;
use std::sync::Arc;

use kurbo::Affine;
use wordcraft_doc::Document as WordDoc;
use wordcraft_layout::display::{DisplayOptions, Draw, page_layers};
use wordcraft_layout::{DocLayout, LayoutCache, LayoutOptions};
use wordcraft_render::RenderOptions;

use crate::doc::{self, Document, Image, MAX_PAGES, PageSize, Span};

pub struct DocxDocument {
    doc: WordDoc,
    layout: DocLayout,
    sizes: Vec<PageSize>,
    title: Option<String>,
    warnings: Vec<String>,
}

/// Print view as Word prints it: headers and footers at full strength, formatting marks off.
fn display_options() -> DisplayOptions {
    DisplayOptions { dim_header: false, marks: false, placeholders: false, ..DisplayOptions::default() }
}

impl DocxDocument {
    pub fn open(bytes: &[u8], path: &Path) -> Result<Self, String> {
        if wordcraft_docx::is_encrypted(bytes) {
            return Err("the Word document is password-protected, which is not supported".into());
        }
        // An OLE compound file that isn't a recognised encrypted package: a legacy binary .doc,
        // or encryption the check above doesn't know.
        if bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
            return Err("the file is a legacy Word (.doc) or a password-protected document; only unprotected .docx files can be shown".into());
        }
        let doc = wordcraft_docx::read(bytes).map_err(|e| format!("cannot read the Word document: {e}"))?;
        let name = path.file_name().map(|n| Arc::<str>::from(n.to_string_lossy().as_ref()));
        let opts = LayoutOptions {
            output_page_refs: true,
            filename: name,
            filepath: Some(Arc::from(path.to_string_lossy().as_ref())),
            ..LayoutOptions::default()
        };
        let mut cache = LayoutCache::new();
        let mut layout = wordcraft_layout::layout(&doc, &mut cache, &opts);
        let mut warnings = Vec::new();
        if layout.pages.is_empty() {
            return Err("the Word document has no pages".into());
        }
        if layout.pages.len() > MAX_PAGES {
            warnings
                .push(format!("the document has {} pages; only the first {MAX_PAGES} are shown", layout.pages.len()));
            layout.pages.truncate(MAX_PAGES);
        }
        let sizes = layout
            .pages
            .iter()
            .map(|p| {
                if p.w.is_finite() && p.h.is_finite() && p.w > 0.0 && p.h > 0.0 {
                    PageSize { width: p.w, height: p.h }
                } else {
                    PageSize { width: 612.0, height: 792.0 }
                }
            })
            .collect();
        let title = Some(doc.core.title.trim().to_string()).filter(|t| !t.is_empty());
        Ok(Self { doc, layout, sizes, title, warnings })
    }
}

impl Document for DocxDocument {
    fn kind(&self) -> &'static str {
        "docx"
    }

    fn pages(&self) -> &[PageSize] {
        &self.sizes
    }

    fn title(&self) -> Option<String> {
        self.title.clone()
    }

    fn warnings(&self) -> &[String] {
        &self.warnings
    }

    fn render(&mut self, page: usize, scale: f32, width: u32, height: u32) -> Result<Image, String> {
        let p = self.layout.pages.get(page).ok_or("page out of range")?;
        if width > wordcraft_render::MAX_SIDE || height > wordcraft_render::MAX_SIDE {
            return Err(format!(
                "the page is wider or taller than {} pixels at this scale",
                wordcraft_render::MAX_SIDE
            ));
        }
        let opts = RenderOptions { display: display_options(), ..RenderOptions::default() };
        let r = wordcraft_render::render_region(&self.doc, p, width, height, Affine::scale(f64::from(scale)), &opts);
        if r.width != width || r.height != height || r.pixels.len() as u64 != u64::from(width) * u64::from(height) * 4 {
            return Err(format!("cannot render page {} at this size", page + 1));
        }
        let mut rgba = r.pixels;
        doc::flatten_premultiplied_over_white(&mut rgba);
        Ok(Image { width, height, rgba })
    }

    fn text(&mut self, page: usize) -> Result<Vec<Span>, String> {
        let p = self.layout.pages.get(page).ok_or("page out of range")?;
        let mut spans = Vec::new();
        // Headers and footers first, then the body, each in layout order.
        for (_, items) in page_layers(&self.doc, p, &display_options()) {
            collect(&items, &mut spans);
        }
        doc::cap_spans(&mut spans);
        Ok(spans)
    }
}

/// One span per run of glyphs (a run of same-format text on one line).
fn collect(items: &[Draw], out: &mut Vec<Span>) {
    for it in items {
        if out.len() >= doc::MAX_SPANS {
            return;
        }
        match it {
            Draw::Glyphs { face, size, glyphs, text, x_scale, .. } => {
                let (Some(first), Some(last)) = (glyphs.first(), glyphs.last()) else { continue };
                let text = text.trim();
                if text.is_empty() {
                    continue;
                }
                let f = face.get();
                let upem = f.units_per_em().max(1.0);
                let (ascent, descent) = f.vertical_metrics();
                let size = f64::from(*size);
                let x_scale = if x_scale.is_finite() && *x_scale > 0.0 { f64::from(*x_scale) } else { 1.0 };
                let last_adv = f.advance(last.0) / upem * size * x_scale;
                let x0 = f64::from(first.1);
                let x1 = f64::from(last.1) + last_adv;
                let top = f64::from(first.2) - ascent / upem * size;
                let height = (ascent + descent) / upem * size;
                let vals = [x0, x1, top, height];
                if vals.iter().all(|v| v.is_finite()) {
                    out.push(Span {
                        text: text.to_string(),
                        x: x0.min(x1) as f32,
                        y: top as f32,
                        width: (x1 - x0).abs() as f32,
                        height: height.max(0.0) as f32,
                    });
                }
            }
            Draw::Clip { items, .. } => collect(items, out),
            Draw::Figure { draws, .. } => collect(draws, out),
            // Turned (vertical) and rotated text would need their transforms; left out.
            _ => {}
        }
    }
}
