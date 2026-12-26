//! The format-independent document interface and the limits every backend shares.

use std::fs::File;
use std::io::Read;
use std::path::Path;

/// Largest input file accepted (512 MiB).
pub const MAX_FILE_BYTES: u64 = 512 * 1024 * 1024;
/// Most pages a document reports; later pages are dropped with a warning.
pub const MAX_PAGES: usize = 10_000;
/// Largest render output in pixels.
pub const MAX_PIXELS: u64 = 40_000_000;
/// Scale clamp for `render`.
pub const MIN_SCALE: f32 = 0.05;
pub const MAX_SCALE: f32 = 8.0;
/// Most text spans returned for one page (protects the reply line from pathological pages).
pub const MAX_SPANS: usize = 100_000;
/// Most text bytes returned for one page.
pub const MAX_TEXT_BYTES: usize = 8 * 1024 * 1024;

/// Page size in points (1/72 inch).
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

/// A run of text on a page, in points, origin at the page's top-left, `y` the top of its box.
#[derive(Clone, Debug, PartialEq)]
pub struct Span {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A rendered page: straight-alpha RGBA8, row-major, `width * height * 4` bytes.
#[derive(Debug)]
pub struct Image {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// An open document.
pub trait Document {
    /// `"pdf"` or `"docx"`.
    fn kind(&self) -> &'static str;
    fn pages(&self) -> &[PageSize];
    fn title(&self) -> Option<String>;
    fn warnings(&self) -> &[String];
    /// Render page `page` into `width`×`height` pixels at `scale` pixels per point.
    fn render(&mut self, page: usize, scale: f32, width: u32, height: u32) -> Result<Image, String>;
    /// Positioned text of page `page`, in reading order.
    fn text(&mut self, page: usize) -> Result<Vec<Span>, String>;
}

/// Opens documents (a seam so the protocol can be tested with a fake).
pub trait Opener {
    fn open(&self, path: &Path) -> Result<Box<dyn Document>, String>;
}

/// The real opener: sniffs the file and hands it to the PDF or DOCX backend.
pub struct FileOpener;

impl Opener for FileOpener {
    fn open(&self, path: &Path) -> Result<Box<dyn Document>, String> {
        let bytes = read_capped(path, MAX_FILE_BYTES)?;
        match sniff(&bytes, path) {
            Some(Kind::Pdf) => Ok(Box::new(crate::pdf::PdfDocument::open(bytes)?)),
            Some(Kind::Docx) => Ok(Box::new(crate::docx::DocxDocument::open(&bytes, path)?)),
            None => Err("the file is neither a PDF nor a Word (.docx) document".to_string()),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Pdf,
    Docx,
}

/// Content first (`%PDF-` within the first KiB, a zip or OLE container), then the extension.
pub fn sniff(bytes: &[u8], path: &Path) -> Option<Kind> {
    let head = bytes.get(..bytes.len().min(1024)).unwrap_or_default();
    if head.windows(5).any(|w| w == b"%PDF-") {
        return Some(Kind::Pdf);
    }
    // A .docx is a zip; an encrypted one is an OLE compound file (reported by the backend).
    if bytes.starts_with(b"PK\x03\x04") || bytes.starts_with(&[0xD0, 0xCF, 0x11, 0xE0]) {
        return Some(Kind::Docx);
    }
    let ext = path.extension().and_then(|e| e.to_str()).map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("pdf") => Some(Kind::Pdf),
        Some("docx" | "docm" | "dotx" | "dotm") => Some(Kind::Docx),
        _ => None,
    }
}

/// Read a whole file, refusing one larger than `limit` without reading it.
pub fn read_capped(path: &Path, limit: u64) -> Result<Vec<u8>, String> {
    let file = File::open(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    let meta = file.metadata().map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if !meta.is_file() {
        return Err(format!("{} is not a regular file", path.display()));
    }
    if meta.len() > limit {
        return Err(format!(
            "{} is {} MiB, larger than the {} MiB limit",
            path.display(),
            meta.len() / (1024 * 1024),
            limit / (1024 * 1024)
        ));
    }
    let mut bytes = Vec::new();
    let want = usize::try_from(meta.len()).map_err(|_| "file too large".to_string())?;
    bytes.try_reserve_exact(want).map_err(|_| "not enough memory to read the file".to_string())?;
    // `take` guards against a file that grows while it is read.
    file.take(limit.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    if u64::try_from(bytes.len()).unwrap_or(u64::MAX) > limit {
        return Err(format!("{} grew past the size limit while it was read", path.display()));
    }
    Ok(bytes)
}

/// Pixel size of `page` at `scale`: `round(size × scale)`, at least 1, and within [`MAX_PIXELS`].
pub fn pixel_size(page: PageSize, scale: f32) -> Result<(u32, u32), String> {
    let w = (f64::from(page.width) * f64::from(scale)).round().max(1.0);
    let h = (f64::from(page.height) * f64::from(scale)).round().max(1.0);
    if !w.is_finite() || !h.is_finite() || w * h > MAX_PIXELS as f64 {
        return Err(format!(
            "the page would be {:.0}×{:.0} pixels at scale {scale}, more than the {} million pixel limit",
            w,
            h,
            MAX_PIXELS / 1_000_000
        ));
    }
    // Both are ≤ MAX_PIXELS here, so they fit in u32.
    Ok((w as u32, h as u32))
}

/// Convert premultiplied RGBA8 to opaque straight RGBA8 drawn over white, in place.
pub fn flatten_premultiplied_over_white(px: &mut [u8]) {
    for [r, g, b, a] in px.as_chunks_mut::<4>().0 {
        if *a == 255 {
            continue;
        }
        let rest = 255 - u16::from(*a);
        for c in [r, g, b] {
            // premultiplied c + white × (1 − a)
            *c = u8::try_from((u16::from(*c) + rest).min(255)).unwrap_or(255);
        }
        *a = 255;
    }
}

/// Keep spans within [`MAX_SPANS`] and [`MAX_TEXT_BYTES`].
pub fn cap_spans(spans: &mut Vec<Span>) {
    let mut bytes = 0usize;
    let mut keep = 0usize;
    for s in spans.iter() {
        bytes = bytes.saturating_add(s.text.len());
        if keep >= MAX_SPANS || bytes > MAX_TEXT_BYTES {
            break;
        }
        keep += 1;
    }
    spans.truncate(keep);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pixel_size_rounds_and_caps() {
        let letter = PageSize { width: 612.0, height: 792.0 };
        assert_eq!(pixel_size(letter, 2.0), Ok((1224, 1584)));
        assert_eq!(pixel_size(letter, 1.0), Ok((612, 792)));
        assert_eq!(pixel_size(PageSize { width: 10.4, height: 0.1 }, 1.0), Ok((10, 1)));
        assert!(pixel_size(PageSize { width: 14400.0, height: 14400.0 }, 1.0).is_err());
    }

    #[test]
    fn flatten_makes_opaque() {
        let mut px = vec![0, 0, 0, 0, 100, 0, 0, 128, 1, 2, 3, 255];
        flatten_premultiplied_over_white(&mut px);
        assert_eq!(px, vec![255, 255, 255, 255, 227, 127, 127, 255, 1, 2, 3, 255]);
    }

    #[test]
    fn sniff_by_content_then_extension() {
        assert_eq!(sniff(b"%PDF-1.7\n", Path::new("x.bin")), Some(Kind::Pdf));
        assert_eq!(sniff(b"PK\x03\x04rest", Path::new("x")), Some(Kind::Docx));
        assert_eq!(sniff(b"", Path::new("a.PDF")), Some(Kind::Pdf));
        assert_eq!(sniff(b"hello", Path::new("a.txt")), None);
    }

    #[test]
    fn cap_spans_limits_count() {
        let mut v: Vec<Span> =
            (0..MAX_SPANS + 5).map(|_| Span { text: "a".into(), x: 0.0, y: 0.0, width: 1.0, height: 1.0 }).collect();
        cap_spans(&mut v);
        assert_eq!(v.len(), MAX_SPANS);
    }

    #[test]
    fn read_capped_refuses_large_and_missing() {
        let dir = std::env::temp_dir().join(format!("docview-read-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("f.bin");
        std::fs::write(&p, [0u8; 100]).unwrap();
        assert!(read_capped(&p, 99).is_err());
        assert_eq!(read_capped(&p, 100).unwrap().len(), 100);
        assert!(read_capped(&dir.join("missing"), 100).is_err());
        assert!(read_capped(&dir, 100).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
