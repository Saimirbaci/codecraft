use std::io::{BufRead, BufReader, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, ChildStdout, Command, Stdio};

use serde_json::{Value, json};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
}

fn scratch(name: &str) -> PathBuf {
    let d = std::env::temp_dir().join(format!("docview-it-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d.join(name)
}

struct Helper {
    child: Child,
    stdin: ChildStdin,
    stdout: BufReader<ChildStdout>,
}

impl Helper {
    fn spawn() -> Self {
        let mut child = Command::new(env!("CARGO_BIN_EXE_codecraft-docview"))
            .arg("--stdio")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .unwrap();
        let stdin = child.stdin.take().unwrap();
        let stdout = BufReader::new(child.stdout.take().unwrap());
        Self { child, stdin, stdout }
    }

    fn raw(&mut self, line: &str) -> Value {
        self.stdin.write_all(line.as_bytes()).unwrap();
        self.stdin.write_all(b"\n").unwrap();
        self.stdin.flush().unwrap();
        let mut reply = String::new();
        self.stdout.read_line(&mut reply).unwrap();
        serde_json::from_str(&reply).unwrap_or_else(|e| panic!("bad reply {reply:?}: {e}"))
    }

    fn call(&mut self, req: Value) -> Value {
        let id = req["id"].clone();
        let r = self.raw(&req.to_string());
        assert_eq!(r["id"], id, "{r}");
        r
    }

    fn shutdown(mut self) {
        let r = self.call(json!({"id": 999, "op": "shutdown"}));
        assert_eq!(r, json!({"id": 999, "ok": true}));
        let status = self.child.wait().unwrap();
        assert!(status.success());
    }
}

/// Fraction of pixels that are not white.
fn ink(rgba: &[u8]) -> f64 {
    let px = rgba.as_chunks::<4>().0;
    let n = px.len().max(1);
    px.iter().filter(|p| p[0] < 200 || p[1] < 200 || p[2] < 200).count() as f64 / n as f64
}

fn render(h: &mut Helper, id: u64, page: u64, scale: f64, name: &str) -> (u64, u64, Vec<u8>) {
    let out = scratch(name);
    let r = h.call(json!({"id": id, "op": "render", "page": page, "scale": scale, "out": out}));
    assert_eq!(r["ok"], true, "{r}");
    let (w, hh) = (r["width"].as_u64().unwrap(), r["height"].as_u64().unwrap());
    let bytes = std::fs::read(&out).unwrap();
    assert_eq!(bytes.len() as u64, w * hh * 4);
    assert!(bytes.as_chunks::<4>().0.iter().all(|p| p[3] == 255), "output must be opaque");
    std::fs::remove_file(&out).unwrap();
    (w, hh, bytes)
}

#[test]
fn version_flag() {
    let out = Command::new(env!("CARGO_BIN_EXE_codecraft-docview")).arg("--version").output().unwrap();
    assert!(out.status.success());
    let s = String::from_utf8(out.stdout).unwrap();
    assert!(s.starts_with("codecraft-docview ") && s.trim_end().ends_with(" protocol 1"), "{s}");
}

#[test]
fn pdf_open_render_text_shutdown() {
    let mut h = Helper::spawn();
    let r = h.call(json!({"id": 1, "op": "open", "path": fixture("hello.pdf")}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["kind"], "pdf");
    assert_eq!(r["title"], "Fixture Title");
    assert_eq!(r["pages"], json!([{"width": 612.0, "height": 792.0}, {"width": 612.0, "height": 792.0}]));
    assert_eq!(r["warnings"], json!([]));

    let (w, hh, px) = render(&mut h, 2, 0, 2.0, "pdf0.rgba");
    assert_eq!((w, hh), (1224, 1584));
    let total = ink(&px);
    assert!(total > 0.0005 && total < 0.1, "ink {total}");
    // The text sits near the top (baseline 92 pt from the top): the lower half is blank.
    let half = px.len() / 2;
    assert_eq!(ink(&px[half..]), 0.0);

    let (w, hh, _) = render(&mut h, 3, 1, 1.0, "pdf1.rgba");
    assert_eq!((w, hh), (612, 792));

    let r = h.call(json!({"id": 4, "op": "text", "page": 0}));
    assert_eq!(r["ok"], true, "{r}");
    let spans = r["spans"].as_array().unwrap();
    let words: Vec<&str> = spans.iter().map(|s| s["text"].as_str().unwrap()).collect();
    assert_eq!(words, ["Hello", "Docview"]);
    let hello = &spans[0];
    assert!((hello["x"].as_f64().unwrap() - 72.0).abs() < 0.5, "{hello}");
    // Baseline at 792 − 700 = 92 pt; the box top is about 0.8 em (24 pt) above it.
    let y = hello["y"].as_f64().unwrap();
    assert!((y - (92.0 - 19.2)).abs() < 1.0, "{hello}");
    assert!((hello["height"].as_f64().unwrap() - 24.0).abs() < 0.5, "{hello}");
    let width = hello["width"].as_f64().unwrap();
    assert!(width > 50.0 && width < 70.0, "{hello}");

    let r = h.call(json!({"id": 5, "op": "text", "page": 1}));
    let words: Vec<&str> = r["spans"].as_array().unwrap().iter().map(|s| s["text"].as_str().unwrap()).collect();
    assert_eq!(words, ["Second", "page"]);

    let r = h.call(json!({"id": 6, "op": "render", "page": 2, "scale": 1.0, "out": scratch("nope.rgba")}));
    assert_eq!(r["ok"], false);
    h.shutdown();
}

#[test]
fn docx_open_render_text() {
    let mut h = Helper::spawn();
    let r = h.call(json!({"id": 1, "op": "open", "path": fixture("hello.docx")}));
    assert_eq!(r["ok"], true, "{r}");
    assert_eq!(r["kind"], "docx");
    assert_eq!(r["title"], "Docx Fixture");
    let pages = r["pages"].as_array().unwrap();
    assert_eq!(pages.len(), 1);
    assert!((pages[0]["width"].as_f64().unwrap() - 612.0).abs() < 0.01, "{r}");
    assert!((pages[0]["height"].as_f64().unwrap() - 792.0).abs() < 0.01, "{r}");

    let (w, hh, px) = render(&mut h, 2, 0, 1.5, "docx0.rgba");
    assert_eq!((w, hh), (918, 1188));
    let total = ink(&px);
    assert!(total > 0.0005 && total < 0.1, "ink {total}");

    let r = h.call(json!({"id": 3, "op": "text", "page": 0}));
    assert_eq!(r["ok"], true, "{r}");
    let spans = r["spans"].as_array().unwrap();
    let all: String = spans.iter().map(|s| s["text"].as_str().unwrap()).collect::<Vec<_>>().join(" ");
    assert!(all.contains("Hello Docview") && all.contains("Second paragraph"), "{all}");
    let first = &spans[0];
    // Left margin 1 inch; first line in the top margin area.
    assert!((first["x"].as_f64().unwrap() - 72.0).abs() < 1.0, "{first}");
    let y = first["y"].as_f64().unwrap();
    assert!(y > 60.0 && y < 110.0, "{first}");
    assert!(first["height"].as_f64().unwrap() > 15.0, "{first}");
    h.shutdown();
}

#[test]
fn errors_keep_the_helper_alive() {
    let mut h = Helper::spawn();
    let r = h.raw("this is not json");
    assert_eq!(r["id"], Value::Null);
    assert_eq!(r["ok"], false);
    let r = h.call(json!({"id": 1, "op": "open", "path": fixture("garbage.pdf")}));
    assert_eq!(r["ok"], false);
    let r = h.call(json!({"id": 2, "op": "open", "path": fixture("encrypted.docx")}));
    assert_eq!(r["ok"], false);
    assert!(r["error"].as_str().unwrap().contains("password"), "{r}");
    let r = h.call(json!({"id": 3, "op": "open", "path": fixture("does-not-exist.pdf")}));
    assert_eq!(r["ok"], false);
    let r = h.call(json!({"id": 4, "op": "nope"}));
    assert_eq!(r["ok"], false);
    // A second open replaces the first.
    let r = h.call(json!({"id": 5, "op": "open", "path": fixture("hello.docx")}));
    assert_eq!(r["kind"], "docx");
    let r = h.call(json!({"id": 6, "op": "open", "path": fixture("hello.pdf")}));
    assert_eq!(r["kind"], "pdf");
    // Letter at the largest scale (8×) is 31 Mpx, inside the 40 Mpx limit.
    let big = scratch("big.rgba");
    let r = h.call(json!({"id": 7, "op": "render", "page": 0, "scale": 8.0, "out": big}));
    assert_eq!(r["ok"], true, "8× Letter is 31 Mpx: {r}");
    std::fs::remove_file(&big).unwrap();
    h.shutdown();
}

#[test]
fn eof_exits_cleanly() {
    let h = Helper::spawn();
    let Helper { mut child, stdin, .. } = h;
    drop(stdin);
    assert!(child.wait().unwrap().success());
}

/// Truncated and byte-flipped copies of the fixtures: every request gets a reply and the helper
/// stays alive (a damaged file is an error, never a crash).
#[test]
fn damaged_files_never_kill_the_helper() {
    let mut h = Helper::spawn();
    let out = scratch("damaged.rgba");
    let mut id = 0u64;
    for name in ["hello.pdf", "hello.docx"] {
        let good = std::fs::read(fixture(name)).unwrap();
        let ext = name.rsplit('.').next().unwrap();
        let mut variants: Vec<Vec<u8>> = Vec::new();
        for cut in (0..good.len()).step_by(37) {
            variants.push(good[..cut].to_vec());
        }
        for at in (0..good.len()).step_by(29) {
            let mut v = good.clone();
            v[at] ^= 0xA5;
            variants.push(v);
        }
        for (i, v) in variants.iter().enumerate() {
            let path = scratch(&format!("damaged-{i}.{ext}"));
            std::fs::write(&path, v).unwrap();
            id += 1;
            let r = h.call(json!({"id": id, "op": "open", "path": path}));
            if r["ok"] == true {
                id += 1;
                h.call(json!({"id": id, "op": "render", "page": 0, "scale": 0.5, "out": out}));
                id += 1;
                h.call(json!({"id": id, "op": "text", "page": 0}));
            } else {
                assert!(r["error"].as_str().is_some_and(|e| !e.is_empty()), "{r}");
            }
            std::fs::remove_file(&path).unwrap();
        }
    }
    let _ = std::fs::remove_file(&out);
    h.shutdown();
}
