//! PDF backend: craft-pdf (hayro) for pages, a hayro-interpret device for positioned text.

use std::sync::Arc;

use craft_pdf::interpret::font::Glyph;
use craft_pdf::interpret::hayro_cmap::BfString;
use craft_pdf::interpret::{
    BlendMode, ClipPath, Context, Device, GlyphDrawMode, Image as PdfImage, InterpreterCache, InterpreterSettings,
    Paint, PathDrawMode, SoftMask,
};
use craft_pdf::raster::{self, RenderCache};
use craft_pdf::syntax::{LoadPdfError, Pdf};
use craft_pdf::{OpenError, OpenOptions};
use kurbo::{Affine, BezPath, Point, Rect};

use crate::doc::{self, Document, Image, MAX_PAGES, PageSize, Span};

pub struct PdfDocument {
    pdf: Pdf,
    sizes: Vec<PageSize>,
    title: Option<String>,
    warnings: Vec<String>,
}

impl PdfDocument {
    pub fn open(bytes: Vec<u8>) -> Result<Self, String> {
        let options = OpenOptions { max_input_bytes: doc::MAX_FILE_BYTES as usize, ..OpenOptions::default() };
        let pdf = craft_pdf::open_with_options(Arc::new(bytes), None, &options).map_err(|e| match e {
            OpenError::Load(LoadPdfError::Decryption(_)) => {
                "the PDF is encrypted and could not be opened (password-protected PDFs are not supported)".to_string()
            }
            OpenError::Load(LoadPdfError::Invalid) => "the file is not a readable PDF (it may be damaged)".to_string(),
            other => format!("cannot open the PDF: {other}"),
        })?;
        let mut warnings = Vec::new();
        let pages = pdf.pages();
        if pages.is_empty() {
            return Err("the PDF has no pages".into());
        }
        if pages.len() > MAX_PAGES {
            warnings.push(format!("the PDF has {} pages; only the first {MAX_PAGES} are shown", pages.len()));
        }
        let mut bad = 0usize;
        let sizes = pages
            .iter()
            .take(MAX_PAGES)
            .map(|p| {
                let (w, h) = p.render_dimensions();
                if w.is_finite() && h.is_finite() && w > 0.0 && h > 0.0 {
                    PageSize { width: w, height: h }
                } else {
                    bad += 1;
                    PageSize { width: 612.0, height: 792.0 }
                }
            })
            .collect();
        if bad > 0 {
            warnings.push(format!("{bad} page(s) have no usable size"));
        }
        let title = pdf.metadata().title.as_deref().map(decode_text_string);
        Ok(Self { pdf, sizes, title, warnings })
    }
}

impl Document for PdfDocument {
    fn kind(&self) -> &'static str {
        "pdf"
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
        let pages = self.pdf.pages();
        let p = pages.get(page).ok_or("page out of range")?;
        let len = usize::try_from(u64::from(width) * u64::from(height) * 4).map_err(|_| "page too large")?;
        let mut rgba = Vec::new();
        rgba.try_reserve_exact(len).map_err(|_| "not enough memory for the page image")?;
        rgba.resize(len, 0);
        let cache = RenderCache::new();
        let settings = InterpreterSettings::default();
        let options = raster::Options {
            scale: [scale, scale],
            size: Some([width, height]),
            background: [255, 255, 255, 255],
            ..raster::Options::default()
        };
        let diag = raster::render_into(p, &cache, &settings, &options, &mut rgba)
            .map_err(|e| format!("cannot render page {}: {e}", page + 1))?;
        if !diag.is_empty() {
            eprintln!("docview: page {}: {diag:?}", page + 1);
        }
        doc::flatten_premultiplied_over_white(&mut rgba);
        Ok(Image { width, height, rgba })
    }

    fn text(&mut self, page: usize) -> Result<Vec<Span>, String> {
        let pages = self.pdf.pages();
        let p = pages.get(page).ok_or("page out of range")?;
        let (w, h) = p.render_dimensions();
        let cache = InterpreterCache::new();
        let mut ctx = Context::new(
            Affine::new(p.initial_transform(true).as_coeffs()),
            Rect::new(0.0, 0.0, f64::from(w.max(1.0)), f64::from(h.max(1.0))),
            &cache,
            p.xref(),
            InterpreterSettings::default(),
        );
        let mut dev = TextCollector::default();
        craft_pdf::interpret_page(p, &mut ctx, &mut dev)
            .map_err(|e| format!("cannot read the text of page {}: {e}", page + 1))?;
        dev.finish();
        Ok(dev.spans)
    }
}

/// A PDF text string: UTF-16BE with a byte-order mark, UTF-8 with one, else PDFDocEncoding
/// (read as Latin-1, which it matches for printable characters).
fn decode_text_string(b: &[u8]) -> String {
    let s = if let Some(rest) = b.strip_prefix(&[0xFE, 0xFF]) {
        let units: Vec<u16> = rest.as_chunks::<2>().0.iter().map(|c| u16::from_be_bytes(*c)).collect();
        String::from_utf16_lossy(&units)
    } else if let Some(rest) = b.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        String::from_utf8_lossy(rest).into_owned()
    } else {
        b.iter().map(|&c| char::from(c)).collect()
    };
    s.chars().filter(|c| !c.is_control()).take(1024).collect::<String>().trim().to_string()
}

/// One glyph's placement in page points (top-left origin).
struct Placed {
    /// Baseline origin.
    origin: Point,
    /// Where the next glyph would start.
    end: Point,
    /// Glyph box (descender to ascender, origin to advance), axis-aligned.
    bbox: Rect,
    em: f64,
}

/// A word being collected.
struct Word {
    text: String,
    bbox: Rect,
    origin_y: f64,
    end: Point,
    em: f64,
}

/// Collects glyphs into word spans, in content-stream order.
#[derive(Default)]
struct TextCollector {
    spans: Vec<Span>,
    cur: Option<Word>,
    bytes: usize,
}

impl TextCollector {
    fn full(&self) -> bool {
        self.spans.len() >= doc::MAX_SPANS || self.bytes >= doc::MAX_TEXT_BYTES
    }

    fn finish(&mut self) {
        if let Some(w) = self.cur.take() {
            let text = w.text.trim();
            if !text.is_empty() && !self.full() {
                self.bytes = self.bytes.saturating_add(text.len());
                self.spans.push(Span {
                    text: text.to_string(),
                    x: w.bbox.x0 as f32,
                    y: w.bbox.y0 as f32,
                    width: w.bbox.width() as f32,
                    height: w.bbox.height() as f32,
                });
            }
        }
    }

    fn add(&mut self, text: &str, g: Placed) {
        if self.full() {
            return;
        }
        if text.chars().all(char::is_whitespace) {
            self.finish();
            return;
        }
        let joins = self.cur.as_ref().is_some_and(|w| {
            let tol = w.em.max(g.em).max(0.1);
            let same_line = (g.origin.y - w.origin_y).abs() < 0.3 * tol;
            let dx = g.origin.x - w.end.x;
            same_line && dx > -0.3 * tol && dx < 0.2 * tol
        });
        if !joins {
            self.finish();
        }
        match &mut self.cur {
            Some(w) if joins => {
                w.text.push_str(text);
                w.bbox = w.bbox.union(g.bbox);
                w.end = g.end;
                w.em = w.em.max(g.em);
            }
            _ => {
                self.cur =
                    Some(Word { text: text.to_string(), bbox: g.bbox, origin_y: g.origin.y, end: g.end, em: g.em });
            }
        }
    }
}

impl<'a> Device<'a> for TextCollector {
    fn set_soft_mask(&mut self, _: Option<SoftMask<'a>>) {}
    fn set_blend_mode(&mut self, _: BlendMode) {}
    fn draw_path(&mut self, _: &BezPath, _: Affine, _: &Paint<'a>, _: &PathDrawMode) {}
    fn push_clip_path(&mut self, _: &ClipPath) {}
    fn push_transparency_group(&mut self, _: f32, _: Option<SoftMask<'a>>, _: BlendMode) {}
    fn draw_image(&mut self, _: PdfImage<'a, '_>, _: Affine) {}
    fn pop_clip_path(&mut self) {}
    fn pop_transparency_group(&mut self) {}

    fn draw_glyph(
        &mut self,
        glyph: &Glyph<'a>,
        transform: Affine,
        glyph_transform: Affine,
        _: &Paint<'a>,
        _: &GlyphDrawMode,
    ) {
        let Some(text) = glyph.as_unicode() else {
            return;
        };
        let text = match &text {
            BfString::Char(c) => c.to_string(),
            BfString::String(s) => s.clone(),
        };
        let advance = match glyph {
            Glyph::Outline(g) => g.advance_width(),
            Glyph::Type3(g) => g.advance_width(),
        };
        let advance = f64::from(advance.filter(|a| a.is_finite() && *a > 0.0).unwrap_or(500.0));
        // Glyph space is 1000 units per em, y up.
        let full = transform * glyph_transform;
        let origin = full * Point::new(0.0, 0.0);
        let end = full * Point::new(advance, 0.0);
        let em_top = full * Point::new(0.0, 1000.0);
        let em = (em_top - origin).hypot();
        let corners =
            [(0.0, -200.0), (advance, -200.0), (0.0, 800.0), (advance, 800.0)].map(|(x, y)| full * Point::new(x, y));
        let mut bbox = Rect::from_points(corners[0], corners[1]);
        for c in &corners[2..] {
            bbox = bbox.union_pt(*c);
        }
        let finite =
            [origin.x, origin.y, end.x, end.y, em, bbox.x0, bbox.y0, bbox.x1, bbox.y1].iter().all(|v| v.is_finite());
        if !finite {
            return;
        }
        self.add(&text, Placed { origin, end, bbox, em });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_pdf_text_strings() {
        assert_eq!(decode_text_string(b"Hello"), "Hello");
        assert_eq!(decode_text_string(&[0xFE, 0xFF, 0x00, 0x48, 0x00, 0xE9]), "Hé");
        assert_eq!(decode_text_string(&[0xFE, 0xFF, 0x00]), "");
        assert_eq!(decode_text_string(b"\xEF\xBB\xBFok\x01"), "ok");
    }

    #[test]
    fn collector_groups_words_and_lines() {
        let mut c = TextCollector::default();
        let glyph = |x: f64, y: f64| Placed {
            origin: Point::new(x, y),
            end: Point::new(x + 5.0, y),
            bbox: Rect::new(x, y - 8.0, x + 5.0, y + 2.0),
            em: 10.0,
        };
        c.add("H", glyph(0.0, 20.0));
        c.add("i", glyph(5.0, 20.0));
        c.add(" ", glyph(10.0, 20.0));
        c.add("y", glyph(15.0, 20.0));
        // A gap of several em without a space glyph still splits.
        c.add("o", glyph(60.0, 20.0));
        // Next line.
        c.add("z", glyph(0.0, 40.0));
        c.finish();
        let t: Vec<&str> = c.spans.iter().map(|s| s.text.as_str()).collect();
        assert_eq!(t, ["Hi", "y", "o", "z"]);
        assert_eq!(c.spans[0].x, 0.0);
        assert_eq!(c.spans[0].y, 12.0);
        assert_eq!(c.spans[0].width, 10.0);
        assert_eq!(c.spans[0].height, 10.0);
    }
}
