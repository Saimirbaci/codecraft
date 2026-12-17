//! Web panes: pages fetched on a worker (no cookies, no JavaScript), reduced to readable text and
//! cleaned of ads and trackers by `codecraft-web`, with back/forward history per pane. They live
//! in Terminal Mode's grid next to the terminals ([`crate::panes`]).

use std::path::PathBuf;
use std::sync::{Arc, OnceLock};

use crossbeam_channel::{Receiver, bounded};
use codecraft_web::{Blocker, Page, Url};

use crate::Session;

/// Pages kept for instant back/forward (by URL).
const CACHE: usize = 24;
/// The user's own filter rules (filter-list syntax), next to the settings.
pub const FILTERS_FILE: &str = "web-filters.txt";

/// One web pane's page and history.
pub struct WebPage {
    pub id: u64,
    /// The address shown (the page's final URL once loaded).
    pub url: String,
    pub page: Option<Arc<Page>>,
    pub loading: bool,
    pub error: Option<String>,
    /// Bumped whenever `page` changes (the UI lays a page out once per change).
    pub seq: u64,
    /// The UI should focus the address bar (a new, empty pane; ⌘L).
    pub focus_address: bool,
    /// The UI should scroll to the top (a new page).
    pub scroll_top: bool,
    history: Vec<String>,
    pos: usize,
    rx: Option<Receiver<(String, Result<Page, String>)>>,
}

impl WebPage {
    pub fn title(&self) -> String {
        match &self.page {
            Some(p) if !p.title.is_empty() => p.title.clone(),
            _ if self.url.is_empty() => "New Page".into(),
            _ => self.url.clone(),
        }
    }
    pub fn can_back(&self) -> bool {
        self.pos > 0
    }
    pub fn can_forward(&self) -> bool {
        self.pos + 1 < self.history.len()
    }
}

pub struct WebState {
    pub pages: Vec<WebPage>,
    /// The UI should give the focused web pane the keyboard.
    pub focus_requested: bool,
    /// Ads and trackers are dropped.
    pub blocking: bool,
    /// The user's filter list (default: `web-filters.txt` in the config directory).
    pub filters: Option<PathBuf>,
    blocker: Arc<OnceLock<Blocker>>,
    cache: Vec<(String, Arc<Page>)>,
    next_id: u64,
}

impl Default for WebState {
    fn default() -> Self {
        Self {
            pages: Vec::new(),
            focus_requested: false,
            blocking: true,
            filters: crate::session_store::config_dir().map(|d| d.join(FILTERS_FILE)),
            blocker: Arc::new(OnceLock::new()),
            cache: Vec::new(),
            next_id: 1,
        }
    }
}

impl WebState {
    pub fn page(&self, id: u64) -> Option<&WebPage> {
        self.pages.iter().find(|p| p.id == id)
    }
    pub fn page_mut(&mut self, id: u64) -> Option<&mut WebPage> {
        self.pages.iter_mut().find(|p| p.id == id)
    }
    pub fn loading(&self) -> bool {
        self.pages.iter().any(|p| p.loading)
    }

    /// A new, empty page; returns its id.
    pub(crate) fn create(&mut self) -> u64 {
        let id = self.next_id;
        self.next_id += 1;
        self.pages.push(WebPage {
            id,
            url: String::new(),
            page: None,
            loading: false,
            error: None,
            seq: 0,
            focus_address: true,
            scroll_top: true,
            history: Vec::new(),
            pos: 0,
            rx: None,
        });
        id
    }
}

pub(crate) fn close(s: &mut Session, id: u64) {
    s.web.pages.retain(|p| p.id != id);
}

/// Go to `url` in page `id`; `push`: a new history entry (not Back/Forward/Reload).
pub(crate) fn navigate(s: &mut Session, id: u64, url: Url, push: bool, reload: bool) -> bool {
    let key = url.to_string();
    let cached = (!reload).then(|| s.web.cache.iter().find(|(u, _)| *u == key).map(|(_, p)| p.clone())).flatten();
    let blocker = s.web.blocker.clone();
    let filters = s.web.filters.clone();
    let blocking = s.web.blocking;
    let Some(page) = s.web.page_mut(id) else { return false };
    if push {
        page.history.truncate(page.pos.saturating_add(1).min(page.history.len()));
        page.history.push(key.clone());
        page.pos = page.history.len() - 1;
    }
    page.url = key.clone();
    page.error = None;
    page.focus_address = false;
    page.scroll_top = true;
    if let Some(p) = cached {
        page.page = Some(p);
        page.loading = false;
        page.rx = None;
        page.seq += 1;
        return true;
    }
    page.loading = true;
    let (tx, rx) = bounded(1);
    page.rx = Some(rx);
    let spawned = std::thread::Builder::new().name("web-load".into()).spawn(move || {
        let rules = blocker.get_or_init(|| build_blocker(filters.as_deref()));
        let off = Blocker::default();
        let result = codecraft_web::load(&url, if blocking { rules } else { &off }).map_err(|e| e.to_string());
        let _ = tx.send((key, result));
    });
    if let Err(e) = spawned {
        page.loading = false;
        page.rx = None;
        page.error = Some(e.to_string());
    }
    true
}

/// The built-in rules plus the user's filter list, when there is one.
fn build_blocker(filters: Option<&std::path::Path>) -> Blocker {
    let mut b = Blocker::new();
    if let Some(text) = filters.and_then(|p| std::fs::read_to_string(p).ok()) {
        b.add_list(&text);
    }
    b
}

/// Move through page `id`'s history (`delta` -1 back, +1 forward).
pub(crate) fn step(s: &mut Session, id: u64, delta: isize) -> bool {
    let Some(page) = s.web.page_mut(id) else { return false };
    let Some(pos) = page.pos.checked_add_signed(delta).filter(|p| *p < page.history.len()) else { return false };
    let Some(url) = page.history.get(pos).and_then(|u| Url::parse(u).ok()) else { return false };
    page.pos = pos;
    navigate(s, id, url, false, false)
}

/// Collect finished loads. True if a page changed.
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    let mut loaded = Vec::new();
    for page in &mut s.web.pages {
        let Some(rx) = &page.rx else { continue };
        let (requested, result) = match rx.try_recv() {
            Ok(r) => r,
            Err(crossbeam_channel::TryRecvError::Empty) => continue,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                page.rx = None;
                page.loading = false;
                page.error = Some("the page load stopped".into());
                changed = true;
                continue;
            }
        };
        page.rx = None;
        page.loading = false;
        changed = true;
        match result {
            Ok(p) => {
                let p = Arc::new(p);
                // A redirect lands elsewhere: show where.
                page.url = p.url.clone();
                if let Some(entry) = page.history.get_mut(page.pos) {
                    *entry = p.url.clone();
                }
                page.page = Some(p.clone());
                page.seq += 1;
                loaded.push((requested, p));
            }
            Err(e) => page.error = Some(e),
        }
    }
    for (requested, p) in loaded {
        let final_url = p.url.clone();
        for key in [requested, final_url] {
            s.web.cache.retain(|(u, _)| *u != key);
            s.web.cache.push((key, p.clone()));
        }
        let excess = s.web.cache.len().saturating_sub(CACHE);
        s.web.cache.drain(..excess);
    }
    changed
}
