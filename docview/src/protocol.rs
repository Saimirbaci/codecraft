//! JSON-lines protocol: one request per line on stdin, one reply line per request on stdout.

use std::fs;
use std::io::{self, BufRead, Write};
use std::panic::{AssertUnwindSafe, catch_unwind};
use std::path::{Path, PathBuf};

use serde_json::{Map, Value, json};

use crate::doc::{self, Document, Opener};

/// Longest request line accepted (1 MiB, without the newline).
pub const MAX_LINE: usize = 1024 * 1024;

/// One line read from the input.
#[derive(Debug, PartialEq, Eq)]
pub enum Line {
    /// A complete line, without its `\n` (and `\r`).
    Text(Vec<u8>),
    /// A line longer than the cap; its bytes were skipped up to and including the newline.
    TooLong,
}

/// Read one line of at most `cap` bytes. `Ok(None)` at end of input. Memory stays within `cap`
/// whatever the input: an over-long line is discarded as it streams past.
pub fn read_line(r: &mut impl BufRead, cap: usize) -> io::Result<Option<Line>> {
    let mut buf = Vec::new();
    let mut too_long = false;
    let mut any = false;
    loop {
        let chunk = match r.fill_buf() {
            Ok(c) => c,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if chunk.is_empty() {
            // EOF: a final line without a newline still counts.
            if !any {
                return Ok(None);
            }
            break;
        }
        any = true;
        let (part, done) = match chunk.iter().position(|b| *b == b'\n') {
            Some(i) => (chunk.get(..i).unwrap_or_default(), Some(i + 1)),
            None => (chunk, None),
        };
        if !too_long {
            if buf.len().saturating_add(part.len()) > cap {
                too_long = true;
                buf = Vec::new();
            } else {
                buf.extend_from_slice(part);
            }
        }
        let consumed = done.unwrap_or(chunk.len());
        r.consume(consumed);
        if done.is_some() {
            break;
        }
    }
    if too_long {
        return Ok(Some(Line::TooLong));
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    Ok(Some(Line::Text(buf)))
}

/// What the caller does after a reply.
#[derive(Debug, PartialEq, Eq)]
pub enum Next {
    Continue,
    Exit,
}

/// The request handler: holds at most one open document.
pub struct Server<O: Opener> {
    opener: O,
    doc: Option<Box<dyn Document>>,
}

impl<O: Opener> Server<O> {
    pub fn new(opener: O) -> Self {
        Self { opener, doc: None }
    }

    /// Handle one input line; returns the reply (one JSON object, no newline) and what to do next.
    pub fn handle(&mut self, line: &Line) -> (String, Next) {
        let bytes = match line {
            Line::TooLong => {
                return (error(&Value::Null, &format!("request line longer than {MAX_LINE} bytes")), Next::Continue);
            }
            Line::Text(b) => b,
        };
        let req: Value = match serde_json::from_slice(bytes) {
            Ok(v) => v,
            Err(e) => return (error(&Value::Null, &format!("malformed request: {e}")), Next::Continue),
        };
        let Some(obj) = req.as_object() else {
            return (error(&Value::Null, "malformed request: not a JSON object"), Next::Continue);
        };
        let id = obj.get("id").cloned().unwrap_or(Value::Null);
        let Some(op) = obj.get("op").and_then(Value::as_str) else {
            return (error(&id, "request has no \"op\""), Next::Continue);
        };
        if op == "shutdown" {
            return (ok(&id, Map::new()), Next::Exit);
        }
        // Last resort: a panic in a backend becomes an error reply and drops the document, whose
        // state may be inconsistent after the unwind.
        let result = catch_unwind(AssertUnwindSafe(|| self.dispatch(op, obj)));
        let reply = match result {
            Ok(Ok(fields)) => ok(&id, fields),
            Ok(Err(msg)) => error(&id, &msg),
            Err(_) => {
                self.doc = None;
                error(&id, "the document renderer failed internally; the document was closed, open it again")
            }
        };
        (reply, Next::Continue)
    }

    fn dispatch(&mut self, op: &str, req: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        match op {
            "open" => self.open(req),
            "render" => self.render(req),
            "text" => self.text(req),
            "close" => {
                self.doc = None;
                Ok(Map::new())
            }
            other => Err(format!("unknown op \"{}\"", truncate(other, 64))),
        }
    }

    fn open(&mut self, req: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let path = abs_path(req, "path")?;
        // A second open replaces the first; free the old document before loading the new one.
        self.doc = None;
        let d = self.opener.open(&path)?;
        let pages: Vec<Value> = d.pages().iter().map(|p| json!({"width": p.width, "height": p.height})).collect();
        let mut m = Map::new();
        m.insert("kind".into(), d.kind().into());
        m.insert("pages".into(), Value::Array(pages));
        m.insert("title".into(), d.title().filter(|t| !t.trim().is_empty()).map_or(Value::Null, Value::String));
        m.insert("warnings".into(), d.warnings().iter().cloned().map(Value::String).collect());
        self.doc = Some(d);
        Ok(m)
    }

    fn page_of(&mut self, req: &Map<String, Value>) -> Result<(&mut Box<dyn Document>, usize), String> {
        let d = self.doc.as_mut().ok_or("no document is open")?;
        let page = req.get("page").and_then(Value::as_u64).ok_or("\"page\" must be a page index (0 or more)")?;
        let count = d.pages().len();
        let page = usize::try_from(page)
            .ok()
            .filter(|p| *p < count)
            .ok_or_else(|| format!("page {page} does not exist (the document has {count})"))?;
        Ok((d, page))
    }

    fn render(&mut self, req: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let out = abs_path(req, "out")?;
        let scale = req.get("scale").and_then(Value::as_f64).ok_or("\"scale\" must be a number")?;
        if !scale.is_finite() {
            return Err("\"scale\" must be a finite number".into());
        }
        let scale = (scale as f32).clamp(doc::MIN_SCALE, doc::MAX_SCALE);
        let (d, page) = self.page_of(req)?;
        let size = *d.pages().get(page).ok_or("page out of range")?;
        let (w, h) = doc::pixel_size(size, scale)?;
        let img = d.render(page, scale, w, h)?;
        if img.width != w || img.height != h || img.rgba.len() as u64 != u64::from(w) * u64::from(h) * 4 {
            return Err("the renderer returned an image of the wrong size".into());
        }
        write_atomic(&out, &img.rgba)?;
        let mut m = Map::new();
        m.insert("width".into(), w.into());
        m.insert("height".into(), h.into());
        Ok(m)
    }

    fn text(&mut self, req: &Map<String, Value>) -> Result<Map<String, Value>, String> {
        let (d, page) = self.page_of(req)?;
        let mut spans = d.text(page)?;
        doc::cap_spans(&mut spans);
        let spans: Vec<Value> = spans
            .into_iter()
            .map(|s| json!({"text": s.text, "x": finite(s.x), "y": finite(s.y), "width": finite(s.width), "height": finite(s.height)}))
            .collect();
        let mut m = Map::new();
        m.insert("spans".into(), Value::Array(spans));
        Ok(m)
    }
}

fn finite(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn abs_path(req: &Map<String, Value>, key: &str) -> Result<PathBuf, String> {
    let s = req.get(key).and_then(Value::as_str).ok_or_else(|| format!("\"{key}\" must be a path string"))?;
    let p = PathBuf::from(s);
    if !p.is_absolute() {
        return Err(format!("\"{key}\" must be an absolute path"));
    }
    Ok(p)
}

/// Write `bytes` to `out` + ".tmp", then rename it over `out`.
fn write_atomic(out: &Path, bytes: &[u8]) -> Result<(), String> {
    let mut tmp = out.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let res = (|| -> io::Result<()> {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.flush()?;
        drop(f);
        fs::rename(&tmp, out)
    })();
    res.map_err(|e| {
        let _ = fs::remove_file(&tmp);
        format!("cannot write {}: {e}", out.display())
    })
}

fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => s.get(..i).unwrap_or(s),
        None => s,
    }
}

fn ok(id: &Value, fields: Map<String, Value>) -> String {
    let mut m = Map::new();
    m.insert("id".into(), id.clone());
    m.insert("ok".into(), Value::Bool(true));
    m.extend(fields);
    Value::Object(m).to_string()
}

fn error(id: &Value, msg: &str) -> String {
    json!({"id": id, "ok": false, "error": msg}).to_string()
}

/// Serve requests from `input` until `shutdown` or end of input.
pub fn serve<O: Opener>(server: &mut Server<O>, input: &mut impl BufRead, output: &mut impl Write) -> io::Result<()> {
    while let Some(line) = read_line(input, MAX_LINE)? {
        if matches!(&line, Line::Text(b) if b.iter().all(u8::is_ascii_whitespace)) {
            continue;
        }
        let (reply, next) = server.handle(&line);
        output.write_all(reply.as_bytes())?;
        output.write_all(b"\n")?;
        output.flush()?;
        if next == Next::Exit {
            break;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::doc::{Image, PageSize, Span};
    use std::io::Cursor;

    struct Fake {
        pages: Vec<PageSize>,
        warnings: Vec<String>,
    }

    impl Document for Fake {
        fn kind(&self) -> &'static str {
            "pdf"
        }
        fn pages(&self) -> &[PageSize] {
            &self.pages
        }
        fn title(&self) -> Option<String> {
            Some("T".into())
        }
        fn warnings(&self) -> &[String] {
            &self.warnings
        }
        fn render(&mut self, page: usize, _scale: f32, width: u32, height: u32) -> Result<Image, String> {
            if page == 1 {
                panic!("boom");
            }
            Ok(Image { width, height, rgba: vec![255; width as usize * height as usize * 4] })
        }
        fn text(&mut self, _page: usize) -> Result<Vec<Span>, String> {
            Ok(vec![Span { text: "Hi".into(), x: 1.0, y: 2.0, width: 3.0, height: f32::NAN }])
        }
    }

    struct FakeOpener;
    impl Opener for FakeOpener {
        fn open(&self, path: &Path) -> Result<Box<dyn Document>, String> {
            if path.ends_with("missing.pdf") {
                return Err("cannot open".into());
            }
            Ok(Box::new(Fake {
                pages: vec![PageSize { width: 100.0, height: 50.0 }, PageSize { width: 10.0, height: 10.0 }],
                warnings: vec![],
            }))
        }
    }

    fn run(input: &str) -> Vec<Value> {
        let mut s = Server::new(FakeOpener);
        let mut out = Vec::new();
        serve(&mut s, &mut Cursor::new(input.as_bytes().to_vec()), &mut out).unwrap();
        String::from_utf8(out).unwrap().lines().map(|l| serde_json::from_str(l).unwrap()).collect()
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("docview-proto-{}", std::process::id()));
        fs::create_dir_all(&d).unwrap();
        d.join(name)
    }

    #[test]
    fn malformed_lines_get_null_id_and_keep_running() {
        let r = run("not json\n[1,2]\n{\"id\":5}\n{\"id\":6,\"op\":\"shutdown\"}\n{\"id\":7,\"op\":\"shutdown\"}\n");
        assert_eq!(r.len(), 4, "{r:?}");
        assert_eq!(r[0]["id"], Value::Null);
        assert_eq!(r[0]["ok"], false);
        assert_eq!(r[1]["id"], Value::Null);
        assert_eq!(r[2]["id"], 5);
        assert_eq!(r[2]["ok"], false);
        assert_eq!(r[3], json!({"id": 6, "ok": true}));
    }

    #[test]
    fn unknown_op_is_an_error_and_keeps_running() {
        let r = run("{\"id\":1,\"op\":\"frobnicate\"}\n{\"id\":2,\"op\":\"text\",\"page\":0}\n");
        assert_eq!(r[0]["ok"], false);
        assert!(r[0]["error"].as_str().unwrap().contains("unknown op"));
        assert_eq!(r[1]["ok"], false);
        assert!(r[1]["error"].as_str().unwrap().contains("no document"));
    }

    #[test]
    fn blank_lines_are_skipped_and_eof_ends() {
        let r = run("\n  \r\n");
        assert!(r.is_empty());
    }

    #[test]
    fn open_render_text_flow() {
        let out = tmp("p0.rgba");
        let input = format!(
            "{{\"id\":1,\"op\":\"open\",\"path\":\"/x/a.pdf\"}}\n{{\"id\":2,\"op\":\"render\",\"page\":0,\"scale\":2.0,\"out\":\"{}\"}}\n{{\"id\":3,\"op\":\"text\",\"page\":0}}\n",
            out.display()
        );
        let r = run(&input);
        assert_eq!(r[0]["ok"], true, "{r:?}");
        assert_eq!(r[0]["kind"], "pdf");
        assert_eq!(r[0]["pages"][0]["width"], 100.0);
        assert_eq!(r[0]["title"], "T");
        assert_eq!(r[1], json!({"id": 2, "ok": true, "width": 200, "height": 100}));
        assert_eq!(fs::metadata(&out).unwrap().len(), 200 * 100 * 4);
        assert!(!PathBuf::from(format!("{}.tmp", out.display())).exists());
        assert_eq!(r[2]["spans"][0]["text"], "Hi");
        assert_eq!(r[2]["spans"][0]["height"], 0.0);
        fs::remove_file(out).unwrap();
    }

    #[test]
    fn render_validates_params() {
        let out = tmp("v.rgba");
        let o = out.display();
        let input = format!(
            "{{\"id\":1,\"op\":\"open\",\"path\":\"/x/a.pdf\"}}\n\
             {{\"id\":2,\"op\":\"render\",\"page\":9,\"scale\":1,\"out\":\"{o}\"}}\n\
             {{\"id\":3,\"op\":\"render\",\"page\":0,\"scale\":\"x\",\"out\":\"{o}\"}}\n\
             {{\"id\":4,\"op\":\"render\",\"page\":0,\"scale\":1,\"out\":\"rel.rgba\"}}\n\
             {{\"id\":5,\"op\":\"render\",\"page\":-1,\"scale\":1,\"out\":\"{o}\"}}\n\
             {{\"id\":6,\"op\":\"render\",\"page\":0,\"scale\":1000,\"out\":\"{o}\"}}\n\
             {{\"id\":7,\"op\":\"render\",\"page\":0,\"scale\":0,\"out\":\"{o}\"}}\n\
             {{\"id\":8,\"op\":\"open\",\"path\":\"relative.pdf\"}}\n\
             {{\"id\":9,\"op\":\"open\",\"path\":\"/x/missing.pdf\"}}\n\
             {{\"id\":10,\"op\":\"text\",\"page\":0}}\n"
        );
        let r = run(&input);
        for i in [1, 2, 3, 4] {
            assert_eq!(r[i]["ok"], false, "{i}: {:?}", r[i]);
        }
        // Clamped to 8 → 800×400; clamped to 0.05 → 5×3 (2.5 rounds away from zero).
        assert_eq!(r[5]["width"], 800);
        assert_eq!(r[6]["width"], 5);
        assert_eq!(r[6]["height"], 3);
        assert_eq!(r[7]["ok"], false);
        assert_eq!(r[8]["ok"], false);
        // A failed open closed the previous document.
        assert_eq!(r[9]["ok"], false);
        let _ = fs::remove_file(out);
    }

    #[test]
    fn panic_in_backend_becomes_error_and_closes_document() {
        let out = tmp("panic.rgba");
        let input = format!(
            "{{\"id\":1,\"op\":\"open\",\"path\":\"/x/a.pdf\"}}\n{{\"id\":2,\"op\":\"render\",\"page\":1,\"scale\":1,\"out\":\"{}\"}}\n{{\"id\":3,\"op\":\"text\",\"page\":0}}\n",
            out.display()
        );
        let r = run(&input);
        assert_eq!(r[1]["ok"], false);
        assert!(r[1]["error"].as_str().unwrap().contains("failed internally"));
        assert_eq!(r[2]["ok"], false);
    }

    #[test]
    fn read_line_caps_length() {
        let long = "x".repeat(50);
        let mut c = Cursor::new(format!("{long}\nshort\r\nlast").into_bytes());
        assert_eq!(read_line(&mut c, 10).unwrap(), Some(Line::TooLong));
        assert_eq!(read_line(&mut c, 10).unwrap(), Some(Line::Text(b"short".to_vec())));
        assert_eq!(read_line(&mut c, 10).unwrap(), Some(Line::Text(b"last".to_vec())));
        assert_eq!(read_line(&mut c, 10).unwrap(), None);
    }

    #[test]
    fn too_long_request_gets_error_reply() {
        let mut input = "y".repeat(MAX_LINE + 10);
        input.push_str("\n{\"id\":1,\"op\":\"shutdown\"}\n");
        let r = run(&input);
        assert_eq!(r.len(), 2);
        assert_eq!(r[0]["id"], Value::Null);
        assert!(r[0]["error"].as_str().unwrap().contains("longer than"));
        assert_eq!(r[1]["ok"], true);
    }
}
