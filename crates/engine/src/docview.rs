//! The document viewer: PDF and DOCX files open in an editor tab that shows their pages
//! (read-only). The pages are rendered by `codecraft-docview`, a helper program built from the
//! Craft libraries in its own workspace (`docview/`), one process per open document, so a file
//! that trips a parser can only stop that helper, never the IDE.
//!
//! Protocol (JSON lines over the helper's stdin/stdout, `docview/README.md`): `open {path}` →
//! `{kind, pages: [{width, height}] (points), title, warnings}`; `render {page, scale, out}` writes
//! raw RGBA8 to `out` → `{width, height}`; `text {page}` → `{spans: [{text, x, y, width, height}]}`
//! (points, top-left origin); `shutdown`. Requests run on the helper; its replies are read on a
//! thread per document and reach the session through a channel drained in [`pump`].
//!
//! The view state (zoom, find) is engine state so commands and agents can drive it; the UI asks
//! for the pages it shows with [`want_pages`] every frame and paints what is there.

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use codecraft_workspace::DocId;

use crate::Session;

/// The helper's executable name.
pub const HELPER_BIN: &str = "codecraft-docview";
/// Overrides where the helper is (development builds: `docview/target-*/debug/codecraft-docview`).
pub const HELPER_ENV: &str = "CODECRAFT_DOCVIEW";
/// Zoom limits (1.0 = 100%: a point is 96/72 logical pixels).
pub const MIN_ZOOM: f32 = 0.1;
pub const MAX_ZOOM: f32 = 6.0;
/// Rendered pages kept per document (bytes of RGBA); the farthest from the view go first.
const IMAGE_BUDGET: usize = 384 << 20;
/// Renders in flight per document (the helper works one at a time; two keeps it busy).
const MAX_INFLIGHT: usize = 2;
/// A request that takes longer is treated as a hung helper: it is stopped and restarted.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(45);
/// Longest reply line read from the helper.
const MAX_LINE: u64 = 64 << 20;
/// Helper restarts after crashes before the view gives up (Reload starts over).
const MAX_RESTARTS: u32 = 3;

/// Whether a file opens in the document viewer instead of as text.
pub fn is_document_path(path: &Path) -> bool {
    path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("pdf") || e.eq_ignore_ascii_case("docx"))
}

/// A page's size in points.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct PageSize {
    pub width: f32,
    pub height: f32,
}

/// A rendered page: RGBA8, straight alpha.
#[derive(Clone, Debug, PartialEq)]
pub struct PageImage {
    pub width: u32,
    pub height: u32,
    /// The render scale (pixels per point) it was made at.
    pub scale: f32,
    pub rgba: Arc<Vec<u8>>,
    /// Changes whenever the page's image is replaced (the UI's texture key).
    pub generation: u64,
}

/// Positioned text on a page (points, top-left origin).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct TextSpan {
    pub text: String,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

/// A find match: a page and the boxes (points) of the spans it covers.
#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct FindMatch {
    pub page: usize,
    pub rects: Vec<[f32; 4]>,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct FindState {
    pub query: String,
    pub matches: Vec<FindMatch>,
    /// The match shown (index into `matches`).
    pub current: Option<usize>,
    /// Pages whose text is still being read for this query.
    pub pending_pages: usize,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "state", rename_all = "camelCase")]
pub enum ViewState {
    /// The helper is starting or reading the file.
    Opening,
    Ready,
    /// Why the document cannot be shown (the view offers Reload).
    Failed { message: String },
}

/// What a request was for.
#[derive(Clone, Debug)]
enum Pending {
    Open,
    Render { page: usize, scale: f32, out: PathBuf },
    Text { page: usize },
}

/// The helper of one document.
struct Link {
    child: Child,
    stdin: Arc<Mutex<ChildStdin>>,
}

impl Drop for Link {
    fn drop(&mut self) {
        // Ask it to stop, then make sure it does.
        if let Ok(mut w) = self.stdin.lock() {
            let _ = w.write_all(b"{\"id\":0,\"op\":\"shutdown\"}\n");
        }
        let deadline = Instant::now() + Duration::from_millis(300);
        while Instant::now() < deadline {
            if matches!(self.child.try_wait(), Ok(Some(_))) {
                return;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// A rendered page's pixels as read from the helper's file: (width, height, RGBA8).
type Pixels = (u32, u32, Vec<u8>);

/// A reply from a helper, read on its document's thread.
#[derive(Debug)]
pub(crate) struct Reply {
    doc: DocId,
    epoch: u64,
    body: Result<Value, String>,
    id: Option<u64>,
    /// A render's pixels, read from its file off the UI thread.
    image: Option<Result<Pixels, String>>,
}

/// One open document in the viewer.
pub struct DocView {
    pub path: PathBuf,
    pub kind: Option<String>,
    pub pages: Vec<PageSize>,
    pub title: Option<String>,
    pub warnings: Vec<String>,
    pub state: ViewState,
    pub zoom: f32,
    /// Ask the view to scroll to this page next frame.
    pub reveal_page: Option<usize>,
    pub images: BTreeMap<usize, PageImage>,
    pub text: HashMap<usize, Vec<TextSpan>>,
    pub find: FindState,
    /// Pages whose render failed (not asked again until Reload).
    pub failed_pages: BTreeSet<usize>,
    link: Option<Link>,
    /// Bumped on every (re)start: replies of an older helper are dropped.
    epoch: u64,
    inflight: HashMap<u64, (Pending, Instant)>,
    next_id: u64,
    restarts: u32,
    /// The pages the view showed last (eviction keeps the closest).
    last_wanted: Vec<usize>,
    disk_mtime: Option<SystemTime>,
}

impl DocView {
    fn new(path: PathBuf) -> Self {
        Self {
            disk_mtime: std::fs::metadata(&path).and_then(|m| m.modified()).ok(),
            path,
            kind: None,
            pages: Vec::new(),
            title: None,
            warnings: Vec::new(),
            state: ViewState::Opening,
            zoom: 1.0,
            reveal_page: None,
            images: BTreeMap::new(),
            text: HashMap::new(),
            find: FindState::default(),
            failed_pages: BTreeSet::new(),
            link: None,
            epoch: 0,
            inflight: HashMap::new(),
            next_id: 1,
            restarts: 0,
            last_wanted: Vec::new(),
        }
    }

    pub fn ready(&self) -> bool {
        self.state == ViewState::Ready
    }

    /// The best image of `page` there is (any scale).
    pub fn image(&self, page: usize) -> Option<&PageImage> {
        self.images.get(&page)
    }

    fn send(&mut self, op: Value, pending: Pending) -> Result<(), String> {
        let link = self.link.as_ref().ok_or("the viewer helper is not running")?;
        let id = self.next_id;
        self.next_id = self.next_id.wrapping_add(1).max(1);
        let mut line = op;
        if let Some(obj) = line.as_object_mut() {
            obj.insert("id".into(), json!(id));
        }
        let mut text = line.to_string();
        text.push('\n');
        {
            let mut w = link.stdin.lock().unwrap_or_else(PoisonError::into_inner);
            w.write_all(text.as_bytes()).and_then(|()| w.flush()).map_err(|e| format!("the viewer helper stopped: {e}"))?;
        }
        self.inflight.insert(id, (pending, Instant::now()));
        Ok(())
    }

    fn renders_inflight(&self) -> usize {
        self.inflight.values().filter(|(p, _)| matches!(p, Pending::Render { .. })).count()
    }

    fn rendering(&self, page: usize) -> bool {
        self.inflight.values().any(|(p, _)| matches!(p, Pending::Render { page: q, .. } if *q == page))
    }

    fn reading_text(&self, page: usize) -> bool {
        self.inflight.values().any(|(p, _)| matches!(p, Pending::Text { page: q } if *q == page))
    }
}

/// The viewer's state in the session.
pub struct DocViews {
    pub views: BTreeMap<DocId, DocView>,
    /// The helper to run (tests point it at a fake); `None` = [`find_helper`].
    pub program: Option<PathBuf>,
    /// Where rendered pages are handed over (default: the temp directory).
    pub cache_dir: Option<PathBuf>,
    tx: Sender<Reply>,
    rx: Receiver<Reply>,
    generation: u64,
    last_check: Option<Instant>,
}

impl Default for DocViews {
    fn default() -> Self {
        let (tx, rx) = mpsc::channel();
        Self { views: BTreeMap::new(), program: None, cache_dir: None, tx, rx, generation: 0, last_check: None }
    }
}

impl std::fmt::Debug for DocViews {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DocViews").field("views", &self.views.len()).field("program", &self.program).finish()
    }
}

impl DocViews {
    pub fn view(&self, doc: DocId) -> Option<&DocView> {
        self.views.get(&doc)
    }
}

/// Where the helper is: `$CODECRAFT_DOCVIEW`, next to the running executable (cargo's target
/// directory, Linux `bin/`, Windows), or the macOS bundle's `Contents/Resources/bin`.
pub fn helper_candidates(exe: &Path) -> Vec<PathBuf> {
    let name = format!("{HELPER_BIN}{}", std::env::consts::EXE_SUFFIX);
    let mut out = Vec::new();
    if let Some(p) = std::env::var_os(HELPER_ENV).filter(|p| !p.is_empty()) {
        out.push(PathBuf::from(p));
    }
    if let Some(dir) = exe.parent() {
        out.push(dir.join(&name));
        out.push(dir.join("../Resources/bin").join(&name));
        out.push(dir.join("..").join(&name));
    }
    out
}

pub fn find_helper() -> Option<PathBuf> {
    let exe = std::env::current_exe().ok()?;
    helper_candidates(&exe).into_iter().find(|p| p.is_file())
}

/// Called by `Session::open_file` for a new viewer document.
pub(crate) fn opened(s: &mut Session, doc: DocId, path: &Path) {
    s.docview.views.insert(doc, DocView::new(path.to_path_buf()));
    start(s, doc);
}

/// (Re)start the helper of `doc` and open its file.
fn start(s: &mut Session, doc: DocId) {
    let program = s.docview.program.clone().or_else(find_helper);
    let tx = s.docview.tx.clone();
    let cache = cache_dir(s);
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    v.link = None;
    v.inflight.clear();
    v.epoch = v.epoch.wrapping_add(1);
    v.state = ViewState::Opening;
    let Some(program) = program else {
        v.state = ViewState::Failed {
            message: format!(
                "The document viewer ({HELPER_BIN}) is not installed with this build. Use “Open in …” to view the file in another app."
            ),
        };
        return;
    };
    match spawn(&program, doc, v.epoch, tx, cache) {
        Ok(link) => {
            v.link = Some(link);
            let path = v.path.display().to_string();
            if let Err(e) = v.send(json!({ "op": "open", "path": path }), Pending::Open) {
                v.state = ViewState::Failed { message: e };
            }
        }
        Err(e) => v.state = ViewState::Failed { message: format!("Cannot start the document viewer: {e}") },
    }
}

fn spawn(program: &Path, doc: DocId, epoch: u64, tx: Sender<Reply>, cache: PathBuf) -> std::io::Result<Link> {
    let mut child = Command::new(program)
        .arg("--stdio")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let stdin = child.stdin.take().ok_or_else(|| std::io::Error::other("no stdin"))?;
    let stdout = child.stdout.take().ok_or_else(|| std::io::Error::other("no stdout"))?;
    if let Some(stderr) = child.stderr.take() {
        let _ = std::thread::Builder::new().name("docview-log".into()).spawn(move || {
            for line in BufReader::new(stderr).lines().take(10_000) {
                let Ok(line) = line else { break };
                log::debug!("{HELPER_BIN}: {line}");
            }
        });
    }
    std::thread::Builder::new().name("docview-replies".into()).spawn(move || read_replies(stdout, doc, epoch, &tx, &cache))?;
    Ok(Link { child, stdin: Arc::new(Mutex::new(stdin)) })
}

/// Read the helper's replies until it exits; a render's pixels are loaded here, off the UI thread.
/// The file a render request writes its pixels to (both sides derive it from the request).
fn render_out(cache: &Path, doc: DocId, epoch: u64, id: u64) -> PathBuf {
    cache.join(format!("cc-docview-{}-{}-{epoch}-{id}.rgba", std::process::id(), doc.0))
}

fn read_replies(stdout: impl Read, doc: DocId, epoch: u64, tx: &Sender<Reply>, cache: &Path) {
    let mut reader = BufReader::new(stdout);
    loop {
        let mut line = Vec::new();
        match reader.by_ref().take(MAX_LINE).read_until(b'\n', &mut line) {
            Ok(0) => {
                let _ = tx.send(Reply { doc, epoch, id: None, body: Err("the document viewer stopped".into()), image: None });
                return;
            }
            Ok(_) => {}
            Err(e) => {
                let _ = tx.send(Reply { doc, epoch, id: None, body: Err(format!("the document viewer failed: {e}")), image: None });
                return;
            }
        }
        let Ok(value) = serde_json::from_slice::<Value>(&line) else {
            log::debug!("{HELPER_BIN}: unreadable reply line");
            continue;
        };
        let id = value.get("id").and_then(Value::as_u64);
        let body = if value.get("ok").and_then(Value::as_bool) == Some(true) {
            Ok(value)
        } else {
            Err(value.get("error").and_then(Value::as_str).unwrap_or("the document viewer failed").to_string())
        };
        // A render's reply (it has the image's size): load its pixels here.
        let image = match (&body, id) {
            (Ok(v), Some(id)) if v.get("width").is_some() && v.get("height").is_some() => {
                Some(load_rgba(v, &render_out(cache, doc, epoch, id)))
            }
            _ => None,
        };
        if tx.send(Reply { doc, epoch, id, body, image }).is_err() {
            return;
        }
    }
}

fn load_rgba(v: &Value, out: &Path) -> Result<Pixels, String> {
    let w = v.get("width").and_then(Value::as_u64).unwrap_or(0);
    let h = v.get("height").and_then(Value::as_u64).unwrap_or(0);
    let expected = w.checked_mul(h).and_then(|n| n.checked_mul(4)).filter(|n| *n > 0 && *n <= (160 << 20));
    let result = match expected {
        None => Err(format!("the page image has an unusable size ({w}×{h})")),
        Some(n) => match std::fs::read(out) {
            Ok(bytes) if bytes.len() as u64 == n => {
                Ok((u32::try_from(w).unwrap_or(0), u32::try_from(h).unwrap_or(0), bytes))
            }
            Ok(bytes) => Err(format!("the page image has {} bytes, expected {n}", bytes.len())),
            Err(e) => Err(format!("cannot read the page image: {e}")),
        },
    };
    let _ = std::fs::remove_file(out);
    result
}

/// The pages the view shows now, at `scale` pixels per point: render what is missing (at most
/// [`MAX_INFLIGHT`] at a time) and drop the images farthest from them when over budget.
pub fn want_pages(s: &mut Session, doc: DocId, pages: &[usize], scale: f32) {
    let cache = cache_dir(s);
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    if !v.ready() {
        return;
    }
    let scale = scale.clamp(0.05, 8.0);
    v.last_wanted = pages.to_vec();
    for &page in pages {
        if page >= v.pages.len() || v.failed_pages.contains(&page) || v.rendering(page) {
            continue;
        }
        // Good enough if within 10% of the wanted sharpness.
        if v.images.get(&page).is_some_and(|i| (i.scale - scale).abs() <= scale * 0.1) {
            continue;
        }
        if v.renders_inflight() >= MAX_INFLIGHT {
            break;
        }
        let out = render_out(&cache, doc, v.epoch, v.next_id);
        let op = json!({ "op": "render", "page": page, "scale": scale, "out": out.display().to_string() });
        if let Err(e) = v.send(op, Pending::Render { page, scale, out }) {
            v.state = ViewState::Failed { message: e };
            return;
        }
    }
    evict(v);
}

fn evict(v: &mut DocView) {
    let mut total: usize = v.images.values().map(|i| i.rgba.len()).sum();
    if total <= IMAGE_BUDGET {
        return;
    }
    let center = v.last_wanted.first().copied().unwrap_or(0);
    let mut order: Vec<usize> = v.images.keys().copied().filter(|p| !v.last_wanted.contains(p)).collect();
    order.sort_by_key(|p| std::cmp::Reverse(p.abs_diff(center)));
    for page in order {
        if total <= IMAGE_BUDGET {
            break;
        }
        if let Some(img) = v.images.remove(&page) {
            total = total.saturating_sub(img.rgba.len());
        }
    }
}

fn cache_dir(s: &Session) -> PathBuf {
    s.docview.cache_dir.clone().unwrap_or_else(std::env::temp_dir)
}

/// Drain the helpers' replies, notice hung or vanished helpers, close views whose tab is gone
/// and reload files that changed on disk. True when something changed.
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    while let Ok(reply) = s.docview.rx.try_recv() {
        changed |= handle(s, reply);
    }
    // Tabs closed since: their helpers stop when the view is dropped.
    let gone: Vec<DocId> = s.docview.views.keys().copied().filter(|d| s.ws.doc(*d).is_none()).collect();
    for d in gone {
        s.docview.views.remove(&d);
        changed = true;
    }
    let now = Instant::now();
    let hung: Vec<DocId> = s
        .docview
        .views
        .iter()
        .filter(|(_, v)| v.inflight.values().any(|(_, at)| now.duration_since(*at) > REQUEST_TIMEOUT))
        .map(|(d, _)| *d)
        .collect();
    for d in hung {
        crashed(s, d, "the document viewer did not answer in time");
        changed = true;
    }
    if s.docview.last_check.is_none_or(|t| t.elapsed() > Duration::from_secs(2)) {
        s.docview.last_check = Some(now);
        let changed_on_disk: Vec<DocId> = s
            .docview
            .views
            .iter()
            .filter(|(_, v)| std::fs::metadata(&v.path).and_then(|m| m.modified()).ok() != v.disk_mtime)
            .map(|(d, _)| *d)
            .collect();
        for d in changed_on_disk {
            file_changed(s, d);
            changed = true;
        }
    }
    changed
}

/// The file of `doc` changed on disk (saved by PdfCraft or WordCraft, say): read it again.
pub(crate) fn file_changed(s: &mut Session, doc: DocId) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    let mtime = std::fs::metadata(&v.path).and_then(|m| m.modified()).ok();
    if mtime == v.disk_mtime {
        return;
    }
    v.disk_mtime = mtime;
    if let Some(od) = s.ws.doc_mut(doc) {
        od.disk_mtime = mtime;
    }
    reload(s, doc);
}

/// Read the file again with a fresh helper (keeps the zoom; find runs again).
pub fn reload(s: &mut Session, doc: DocId) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    v.images.clear();
    v.text.clear();
    v.failed_pages.clear();
    v.restarts = 0;
    v.find.matches.clear();
    v.find.current = None;
    start(s, doc);
}

/// The helper died or hung: forget what it was doing, mark the page it was rendering (so a
/// page that crashes it is not asked for again), and start a new one, a few times at most.
fn crashed(s: &mut Session, doc: DocId, why: &str) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    for (p, _) in v.inflight.values() {
        if let Pending::Render { page, out, .. } = p {
            v.failed_pages.insert(*page);
            let _ = std::fs::remove_file(out);
        }
    }
    v.inflight.clear();
    v.link = None;
    v.restarts += 1;
    if v.restarts > MAX_RESTARTS {
        v.state = ViewState::Failed { message: format!("{why}; Reload to try again") };
        return;
    }
    log::warn!("{HELPER_BIN} for {}: {why}; restarting", v.path.display());
    let (pages, images) = (std::mem::take(&mut v.pages), std::mem::take(&mut v.images));
    let restarts = v.restarts;
    start(s, doc);
    if let Some(v) = s.docview.views.get_mut(&doc) {
        // Keep what was already shown while the new helper opens the file.
        v.pages = pages;
        v.images = images;
        v.restarts = restarts;
    }
}

fn handle(s: &mut Session, r: Reply) -> bool {
    let Some(v) = s.docview.views.get_mut(&r.doc) else { return false };
    if r.epoch != v.epoch {
        return false;
    }
    let Some(id) = r.id else {
        // The helper's output ended (it exited or crashed).
        if v.link.is_some() {
            let why = r.body.err().unwrap_or_else(|| "the document viewer stopped".into());
            crashed(s, r.doc, &why);
            return true;
        }
        return false;
    };
    let Some((pending, _)) = v.inflight.remove(&id) else { return false };
    match pending {
        Pending::Open => match r.body {
            Ok(body) => {
                let pages: Vec<PageSize> = body
                    .get("pages")
                    .and_then(|p| serde_json::from_value::<Vec<PageSize>>(p.clone()).ok())
                    .unwrap_or_default()
                    .into_iter()
                    .filter(|p| p.width.is_finite() && p.height.is_finite() && p.width > 0.0 && p.height > 0.0)
                    .map(|p| PageSize { width: p.width.min(20_000.0), height: p.height.min(20_000.0) })
                    .collect();
                v.kind = body.get("kind").and_then(Value::as_str).map(str::to_string);
                v.title = body.get("title").and_then(Value::as_str).map(str::to_string);
                v.warnings = body
                    .get("warnings")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).take(50).map(str::to_string).collect())
                    .unwrap_or_default();
                if pages.is_empty() {
                    v.state = ViewState::Failed { message: "The document has no pages".into() };
                } else {
                    if v.pages.len() != pages.len() {
                        v.images.retain(|p, _| *p < pages.len());
                    }
                    v.pages = pages;
                    v.state = ViewState::Ready;
                    let query = v.find.query.clone();
                    if !query.is_empty() {
                        find(s, r.doc, &query);
                    }
                }
            }
            Err(e) => v.state = ViewState::Failed { message: e },
        },
        Pending::Render { page, scale, out } => {
            let _ = std::fs::remove_file(&out);
            match r.image {
                Some(Ok((width, height, rgba))) => {
                    s.docview.generation = s.docview.generation.wrapping_add(1);
                    let generation = s.docview.generation;
                    if let Some(v) = s.docview.views.get_mut(&r.doc) {
                        v.images.insert(page, PageImage { width, height, scale, rgba: Arc::new(rgba), generation });
                        evict(v);
                    }
                }
                Some(Err(e)) => {
                    log::warn!("page {} of {}: {e}", page + 1, v.path.display());
                    v.failed_pages.insert(page);
                }
                None => {
                    let e = r.body.err().unwrap_or_default();
                    log::warn!("page {} of {}: {e}", page + 1, v.path.display());
                    v.failed_pages.insert(page);
                }
            }
        }
        Pending::Text { page } => {
            let spans: Vec<TextSpan> = r
                .body
                .ok()
                .and_then(|b| b.get("spans").cloned())
                .and_then(|sp| serde_json::from_value(sp).ok())
                .unwrap_or_default();
            v.text.insert(page, spans);
            if !v.find.query.is_empty() {
                v.find.pending_pages = v.find.pending_pages.saturating_sub(1);
                let query = v.find.query.clone();
                add_matches(v, page, &query);
                read_more_text(v);
            }
        }
    }
    true
}

/// Find `query` in the document (case-insensitive); reads the pages' text as needed.
pub fn find(s: &mut Session, doc: DocId, query: &str) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    v.find = FindState { query: query.to_string(), ..FindState::default() };
    if query.trim().is_empty() || !v.ready() {
        return;
    }
    for page in 0..v.pages.len() {
        if v.text.contains_key(&page) {
            add_matches(v, page, query);
        } else {
            v.find.pending_pages += 1;
        }
    }
    read_more_text(v);
}

/// Ask for the next pages' text (a few at a time).
fn read_more_text(v: &mut DocView) {
    let wanted: Vec<usize> =
        (0..v.pages.len()).filter(|p| !v.text.contains_key(p) && !v.reading_text(*p)).take(4).collect();
    let reading = v.inflight.values().filter(|(p, _)| matches!(p, Pending::Text { .. })).count();
    for page in wanted.into_iter().take(4usize.saturating_sub(reading)) {
        if v.send(json!({ "op": "text", "page": page }), Pending::Text { page }).is_err() {
            return;
        }
    }
}

/// Add the matches of `query` on `page` (keeping the list in page order).
fn add_matches(v: &mut DocView, page: usize, query: &str) {
    let Some(spans) = v.text.get(&page) else { return };
    let found = matches_in(spans, query);
    let mut all = std::mem::take(&mut v.find.matches);
    all.extend(found.into_iter().map(|rects| FindMatch { page, rects }));
    all.sort_by_key(|m| m.page);
    v.find.matches = all;
    if v.find.current.is_none() && !v.find.matches.is_empty() {
        v.find.current = Some(0);
        v.reveal_page = v.find.matches.first().map(|m| m.page);
    }
}

/// The rectangles of each match of `query` in `spans` (joined with spaces, case-insensitive).
pub fn matches_in(spans: &[TextSpan], query: &str) -> Vec<Vec<[f32; 4]>> {
    let needle: Vec<char> = query.to_lowercase().chars().collect();
    if needle.is_empty() {
        return Vec::new();
    }
    // The page's text with the span of each char.
    let mut chars: Vec<(char, usize)> = Vec::new();
    for (i, span) in spans.iter().enumerate() {
        if i > 0 {
            chars.push((' ', i));
        }
        for c in span.text.to_lowercase().chars() {
            chars.push((c, i));
        }
    }
    let mut out = Vec::new();
    let mut start = 0;
    while start + needle.len() <= chars.len() {
        let hit = chars.get(start..start + needle.len()).is_some_and(|w| w.iter().map(|(c, _)| *c).eq(needle.iter().copied()));
        if hit {
            let mut covered: Vec<usize> = chars.get(start..start + needle.len()).map(|w| w.iter().map(|(_, i)| *i).collect()).unwrap_or_default();
            covered.dedup();
            out.push(covered.iter().filter_map(|i| spans.get(*i)).map(|s| [s.x, s.y, s.width, s.height]).collect());
            start += needle.len();
        } else {
            start += 1;
        }
        if out.len() >= 10_000 {
            break;
        }
    }
    out
}

/// Move to the next (or previous) match.
pub fn find_step(s: &mut Session, doc: DocId, forward: bool) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    let n = v.find.matches.len();
    if n == 0 {
        return;
    }
    let next = match (v.find.current, forward) {
        (None, _) => 0,
        (Some(i), true) => (i + 1) % n,
        (Some(i), false) => (i + n - 1) % n,
    };
    v.find.current = Some(next);
    v.reveal_page = v.find.matches.get(next).map(|m| m.page);
}

/// A page's text as lines (spans on about the same baseline joined), once it has been read.
pub fn page_text(v: &DocView, page: usize) -> Option<String> {
    let spans = v.text.get(&page)?;
    let mut sorted: Vec<&TextSpan> = spans.iter().collect();
    sorted.sort_by(|a, b| a.y.total_cmp(&b.y));
    // Lines: spans whose tops are within half a line of the line's first span; each line is
    // then read left to right.
    let mut lines: Vec<Vec<&TextSpan>> = Vec::new();
    for sp in sorted {
        match lines.last_mut() {
            Some(line) if line.first().is_some_and(|f| (sp.y - f.y).abs() <= f.height.max(1.0) * 0.5) => line.push(sp),
            _ => lines.push(vec![sp]),
        }
    }
    let text: Vec<String> = lines
        .into_iter()
        .map(|mut line| {
            line.sort_by(|a, b| a.x.total_cmp(&b.x));
            line.iter().map(|sp| sp.text.as_str()).collect::<Vec<_>>().join(" ")
        })
        .collect();
    Some(text.join("\n"))
}

/// Ask for a page's text (Copy Page Text waits for it).
pub fn want_text(s: &mut Session, doc: DocId, page: usize) {
    let Some(v) = s.docview.views.get_mut(&doc) else { return };
    if v.ready() && page < v.pages.len() && !v.text.contains_key(&page) && !v.reading_text(page) {
        let _ = v.send(json!({ "op": "text", "page": page }), Pending::Text { page });
    }
}

pub fn set_zoom(s: &mut Session, doc: DocId, zoom: f32) {
    if let Some(v) = s.docview.views.get_mut(&doc) {
        v.zoom = if zoom.is_finite() { zoom.clamp(MIN_ZOOM, MAX_ZOOM) } else { 1.0 };
    }
}

/// The app that edits this kind of file: (macOS bundle id, display name).
pub fn editor_app(path: &Path) -> (&'static str, &'static str) {
    let docx = path.extension().and_then(|e| e.to_str()).is_some_and(|e| e.eq_ignore_ascii_case("docx"));
    if docx { ("ai.storyteller.wordcraft", "WordCraft") } else { ("ai.storyteller.pdfcraft", "PdfCraft") }
}

/// Open the file in PdfCraft or WordCraft (else the system's default app). The command that ran
/// is returned. Never waits for the app.
pub fn open_external(path: &Path) -> Result<String, String> {
    let (bundle, _) = editor_app(path);
    let attempts: Vec<Vec<String>> = if cfg!(target_os = "macos") {
        vec![
            vec!["open".into(), "-b".into(), bundle.into(), path.display().to_string()],
            vec!["open".into(), path.display().to_string()],
        ]
    } else if cfg!(windows) {
        vec![vec!["cmd".into(), "/C".into(), "start".into(), String::new(), path.display().to_string()]]
    } else {
        vec![vec!["xdg-open".into(), path.display().to_string()]]
    };
    let mut last = String::from("no way to open files");
    for argv in attempts {
        let Some((program, args)) = argv.split_first() else { continue };
        match Command::new(program).args(args).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status() {
            Ok(st) if st.success() => return Ok(argv.join(" ")),
            Ok(st) => last = format!("{} exited with {st}", argv.join(" ")),
            Err(e) => last = format!("{program}: {e}"),
        }
    }
    Err(last)
}

/// A summary for commands and agents.
pub fn describe(v: &DocView) -> Value {
    json!({
        "path": v.path.display().to_string(),
        "kind": v.kind,
        "title": v.title,
        "pages": v.pages.len(),
        "view": v.state,
        "zoom": v.zoom,
        "warnings": v.warnings,
        "rendered": v.images.keys().collect::<Vec<_>>(),
        "failedPages": v.failed_pages,
        "find": v.find,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn span(text: &str, x: f32, y: f32) -> TextSpan {
        TextSpan { text: text.into(), x, y, width: 10.0 * text.len() as f32, height: 12.0 }
    }

    #[test]
    fn documents_are_pdf_and_docx_in_any_case() {
        for p in ["a.pdf", "B.PDF", "c.docx", "d.DocX"] {
            assert!(is_document_path(Path::new(p)), "{p}");
        }
        for p in ["a.doc", "a.txt", "pdf", "a.pdf.rs", "a.docm"] {
            assert!(!is_document_path(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn find_matches_within_and_across_spans_case_insensitively() {
        let spans = vec![span("Hello", 10.0, 20.0), span("World", 70.0, 20.0), span("hello again", 10.0, 40.0)];
        let m = matches_in(&spans, "hello");
        assert_eq!(m.len(), 2);
        assert_eq!(m[0], vec![[10.0, 20.0, 50.0, 12.0]]);
        let across = matches_in(&spans, "o wor");
        assert_eq!(across.len(), 1);
        assert_eq!(across[0].len(), 2, "covers both spans");
        assert!(matches_in(&spans, "").is_empty());
        assert!(matches_in(&spans, "missing").is_empty());
        assert!(matches_in(&[], "x").is_empty());
    }

    #[test]
    fn page_text_joins_spans_into_lines() {
        let mut v = DocView::new(PathBuf::from("/x.pdf"));
        v.text.insert(0, vec![span("World", 70.0, 20.0), span("Hello", 10.0, 20.5), span("Next", 10.0, 40.0)]);
        assert_eq!(page_text(&v, 0).as_deref(), Some("Hello World\nNext"));
        assert_eq!(page_text(&v, 1), None);
    }

    #[test]
    fn eviction_keeps_the_pages_in_view() {
        let mut v = DocView::new(PathBuf::from("/x.pdf"));
        let big = Arc::new(vec![0u8; 100 << 20]);
        for p in 0..6 {
            v.images.insert(p, PageImage { width: 1, height: 1, scale: 1.0, rgba: big.clone(), generation: p as u64 });
        }
        v.last_wanted = vec![4, 5];
        evict(&mut v);
        let kept: Vec<usize> = v.images.keys().copied().collect();
        assert!(kept.contains(&4) && kept.contains(&5));
        assert!(v.images.values().map(|i| i.rgba.len()).sum::<usize>() <= IMAGE_BUDGET);
        assert!(!kept.contains(&0), "the farthest page goes first: {kept:?}");
    }

    #[test]
    fn helper_is_looked_for_beside_the_app_and_in_the_bundle() {
        let c = helper_candidates(Path::new("/A/CodeCraft.app/Contents/MacOS/codecraft"));
        assert!(c.contains(&PathBuf::from("/A/CodeCraft.app/Contents/MacOS/codecraft-docview")));
        assert!(c.contains(&PathBuf::from("/A/CodeCraft.app/Contents/MacOS/../Resources/bin/codecraft-docview")));
        assert_eq!(editor_app(Path::new("a.DOCX")).1, "WordCraft");
        assert_eq!(editor_app(Path::new("a.pdf")).1, "PdfCraft");
    }

    #[test]
    fn a_render_file_of_the_wrong_size_is_refused_and_removed() {
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("p.rgba");
        std::fs::write(&out, vec![0u8; 10]).unwrap();
        let err = load_rgba(&json!({ "width": 2, "height": 2 }), &out).unwrap_err();
        assert!(err.contains("expected 16"), "{err}");
        assert!(!out.exists());
        std::fs::write(&out, vec![7u8; 16]).unwrap();
        assert_eq!(load_rgba(&json!({ "width": 2, "height": 2 }), &out).unwrap(), (2, 2, vec![7u8; 16]));
        assert!(load_rgba(&json!({ "width": 100000, "height": 100000 }), &out).is_err(), "too large");
    }
}
