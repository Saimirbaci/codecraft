//! Reader view: a parsed page reduced to its readable content (headings, paragraphs, lists,
//! code, quotes, tables, links), without navigation, scripts, styles, forms or ads.

use serde::Serialize;
use url::Url;

use crate::block::Blocker;
use crate::html::{Dom, NodeId, NodeKind, collapse};

/// Caps that keep a page small whatever the source.
pub const MAX_BLOCKS: usize = 20_000;
pub const MAX_LINKS: usize = 10_000;
const MAX_BLOCK_CHARS: usize = 20_000;
const MAX_CELLS: usize = 32;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
pub struct SpanStyle {
    pub bold: bool,
    pub italic: bool,
    pub code: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Span {
    pub text: String,
    #[serde(skip_serializing_if = "is_plain")]
    pub style: SpanStyle,
    /// Index into [`Page::links`].
    #[serde(skip_serializing_if = "Option::is_none")]
    pub link: Option<usize>,
}

fn is_plain(s: &SpanStyle) -> bool {
    *s == SpanStyle::default()
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub enum Block {
    Heading { level: u8, spans: Vec<Span> },
    Paragraph { spans: Vec<Span> },
    /// A list item; `depth` 1 is a top-level item, `marker` is "•" or "3.".
    Item { depth: u8, marker: String, spans: Vec<Span> },
    Quote { spans: Vec<Span> },
    Code { text: String, lang: Option<String> },
    Row { cells: Vec<Vec<Span>>, header: bool },
    Rule,
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
pub struct Page {
    pub url: String,
    pub title: String,
    pub blocks: Vec<Block>,
    /// Absolute link targets, numbered for link hints.
    pub links: Vec<String>,
    /// Links, images and elements dropped by the blocker.
    pub blocked: usize,
}

impl Page {
    /// The page as Markdown (for agents and copying).
    pub fn markdown(&self) -> String {
        let mut out = format!("# {}\n\n", self.title);
        let spans = |spans: &[Span]| -> String {
            spans
                .iter()
                .map(|s| {
                    let mut t = s.text.clone();
                    if s.style.code {
                        t = format!("`{t}`");
                    }
                    if s.style.bold {
                        t = format!("**{t}**");
                    }
                    if s.style.italic {
                        t = format!("_{t}_");
                    }
                    match s.link.and_then(|i| self.links.get(i)) {
                        Some(url) => format!("[{t}]({url})"),
                        None => t,
                    }
                })
                .collect()
        };
        for b in &self.blocks {
            match b {
                Block::Heading { level, spans: s } => {
                    out.push_str(&"#".repeat(usize::from((*level).clamp(1, 6))));
                    out.push(' ');
                    out.push_str(&spans(s));
                }
                Block::Paragraph { spans: s } => out.push_str(&spans(s)),
                Block::Item { depth, marker, spans: s } => {
                    out.push_str(&"  ".repeat(usize::from(depth.saturating_sub(1))));
                    out.push_str(if marker == "•" { "-" } else { marker });
                    out.push(' ');
                    out.push_str(&spans(s));
                }
                Block::Quote { spans: s } => {
                    out.push_str("> ");
                    out.push_str(&spans(s));
                }
                Block::Code { text, lang } => {
                    out.push_str("```");
                    out.push_str(lang.as_deref().unwrap_or(""));
                    out.push('\n');
                    out.push_str(text.trim_end());
                    out.push_str("\n```");
                }
                Block::Row { cells, .. } => {
                    out.push_str("| ");
                    out.push_str(&cells.iter().map(|c| spans(c)).collect::<Vec<_>>().join(" | "));
                    out.push_str(" |");
                }
                Block::Rule => out.push_str("---"),
            }
            out.push_str("\n\n");
        }
        out
    }

    /// Plain text of every block (for find in page).
    pub fn block_text(block: &Block) -> String {
        let join = |spans: &[Span]| spans.iter().map(|s| s.text.as_str()).collect::<String>();
        match block {
            Block::Heading { spans, .. } | Block::Paragraph { spans } | Block::Item { spans, .. } | Block::Quote { spans } => {
                join(spans)
            }
            Block::Code { text, .. } => text.clone(),
            Block::Row { cells, .. } => cells.iter().map(|c| join(c)).collect::<Vec<_>>().join(" | "),
            Block::Rule => String::new(),
        }
    }
}

/// Elements never shown.
const SKIP: &[&str] = &[
    "head", "script", "style", "noscript", "template", "iframe", "svg", "canvas", "object", "embed", "button", "input",
    "select", "textarea", "nav", "footer", "aside", "dialog", "form", "video", "audio", "picture", "source", "map",
    "link", "meta",
];

/// Reduce `dom` (fetched from `base`) to a [`Page`].
pub fn read(dom: &Dom, base: &Url, blocker: &Blocker) -> Page {
    let title = dom
        .find(Dom::ROOT, "title")
        .map(|t| dom.text(t))
        .filter(|t| !t.is_empty())
        .or_else(|| meta(dom, "og:title"))
        .or_else(|| dom.find(Dom::ROOT, "h1").map(|h| dom.text(h)))
        .unwrap_or_else(|| base.to_string());
    let mut r = Reader::default_for(dom, base, blocker);
    r.page = Page { url: base.to_string(), title, ..Page::default() };
    let root = main_content(dom, blocker);
    r.walk(root, Ctx::default(), 0);
    r.flush();
    // A "main" that turned out nearly empty: read the whole body instead.
    let chars: usize = r.page.blocks.iter().map(|b| Page::block_text(b).len()).sum();
    if chars < 200 && root != body(dom) {
        let title = std::mem::take(&mut r.page.title);
        r = Reader::default_for(dom, base, blocker);
        r.page = Page { url: base.to_string(), title, ..Page::default() };
        r.walk(body(dom), Ctx::default(), 0);
        r.flush();
    }
    r.page
}

/// A plain-text document as a page (one code block, or paragraphs for prose).
pub fn read_text(text: &str, url: &Url) -> Page {
    let text: String = text.chars().take(4_000_000).collect();
    Page {
        url: url.to_string(),
        title: url.path_segments().and_then(|mut s| s.next_back()).filter(|s| !s.is_empty()).unwrap_or(url.as_str()).to_string(),
        blocks: vec![Block::Code { text, lang: None }],
        links: Vec::new(),
        blocked: 0,
    }
}

fn meta(dom: &Dom, property: &str) -> Option<String> {
    dom.find_all(Dom::ROOT, "meta")
        .into_iter()
        .find(|&m| dom.attr(m, "property") == Some(property) || dom.attr(m, "name") == Some(property))
        .and_then(|m| dom.attr(m, "content"))
        .map(collapse)
        .filter(|t| !t.is_empty())
}

fn body(dom: &Dom) -> NodeId {
    dom.find(Dom::ROOT, "body").unwrap_or(Dom::ROOT)
}

/// `<main>` or `[role=main]`, else the `<article>` with the most text, else the body.
fn main_content(dom: &Dom, blocker: &Blocker) -> NodeId {
    let all = dom.descendants(Dom::ROOT);
    if let Some(&m) = all.iter().find(|&&id| dom.name(id) == Some("main") || dom.attr(id, "role") == Some("main")) {
        return m;
    }
    let articles: Vec<NodeId> = all
        .iter()
        .copied()
        .filter(|&id| dom.name(id) == Some("article") && !blocker.blocks_element(dom.attr(id, "class"), dom.attr(id, "id")))
        .collect();
    // Several articles (a feed, search results): the whole body reads better.
    if articles.len() == 1
        && let Some(&a) = articles.first()
    {
        return a;
    }
    body(dom)
}

#[derive(Clone, Default)]
struct Ctx {
    style: SpanStyle,
    link: Option<usize>,
    lists: Vec<(bool, usize)>,
    quote: bool,
}

struct Reader<'a> {
    dom: &'a Dom,
    base: &'a Url,
    blocker: &'a Blocker,
    page: Page,
    spans: Vec<Span>,
    /// The block the pending spans become.
    pending: Pending,
}

#[derive(Clone, Default)]
enum Pending {
    #[default]
    Paragraph,
    Heading(u8),
    Item(u8, String),
    Quote,
}

impl<'a> Reader<'a> {
    fn default_for(dom: &'a Dom, base: &'a Url, blocker: &'a Blocker) -> Self {
        Reader { dom, base, blocker, page: Page::default(), spans: Vec::new(), pending: Pending::Paragraph }
    }

    fn push_block(&mut self, b: Block) {
        if self.page.blocks.len() < MAX_BLOCKS {
            self.page.blocks.push(b);
        }
    }

    /// Turn the pending spans into a block.
    fn flush(&mut self) {
        let mut spans = std::mem::take(&mut self.spans);
        let pending = std::mem::take(&mut self.pending);
        // Trim the edges; drop empty spans.
        if let Some(first) = spans.first_mut() {
            first.text = first.text.trim_start().to_string();
        }
        if let Some(last) = spans.last_mut() {
            last.text = last.text.trim_end().to_string();
        }
        spans.retain(|s| !s.text.is_empty());
        if spans.is_empty() {
            return;
        }
        let block = match pending {
            Pending::Paragraph => Block::Paragraph { spans },
            Pending::Heading(level) => Block::Heading { level, spans },
            Pending::Item(depth, marker) => Block::Item { depth, marker, spans },
            Pending::Quote => Block::Quote { spans },
        };
        self.push_block(block);
    }

    fn add_text(&mut self, text: &str, ctx: &Ctx) {
        let len: usize = self.spans.iter().map(|s| s.text.len()).sum();
        if len > MAX_BLOCK_CHARS {
            return;
        }
        // Collapse whitespace, keeping one space at the edges so words stay apart.
        let mut t = String::with_capacity(text.len());
        let mut space = false;
        for c in text.chars() {
            if c.is_whitespace() && c != '\u{a0}' {
                space = true;
            } else {
                if space && !t.is_empty() {
                    t.push(' ');
                }
                if space && t.is_empty() && self.spans.last().is_some_and(|s| !s.text.ends_with(' ')) {
                    t.push(' ');
                }
                space = false;
                t.push(c);
            }
        }
        if space && !t.is_empty() {
            t.push(' ');
        }
        if t.is_empty() {
            if space && let Some(last) = self.spans.last_mut() && !last.text.ends_with(' ') {
                last.text.push(' ');
            }
            return;
        }
        if let Some(last) = self.spans.last_mut()
            && last.style == ctx.style
            && last.link == ctx.link
        {
            last.text.push_str(&t);
            return;
        }
        self.spans.push(Span { text: t, style: ctx.style, link: ctx.link });
    }

    fn link(&mut self, href: &str) -> Option<usize> {
        let href = href.trim();
        if href.is_empty() || href.starts_with("javascript:") || href.starts_with("mailto:") && href.len() > 2000 {
            return None;
        }
        let url = self.base.join(href).ok()?;
        if !matches!(url.scheme(), "http" | "https" | "file" | "mailto") {
            return None;
        }
        if self.blocker.blocks_url(&url) {
            self.page.blocked += 1;
            return None;
        }
        let s = url.to_string();
        if let Some(i) = self.page.links.iter().position(|l| *l == s) {
            return Some(i);
        }
        if self.page.links.len() >= MAX_LINKS {
            return None;
        }
        self.page.links.push(s);
        Some(self.page.links.len() - 1)
    }

    fn walk(&mut self, id: NodeId, ctx: Ctx, depth: usize) {
        let Some(node) = self.dom.node(id) else { return };
        let (name, attrs_class, attrs_id) = match &node.kind {
            NodeKind::Text(t) => {
                self.add_text(t, &ctx);
                return;
            }
            NodeKind::Document => ("", None, None),
            NodeKind::Element { name, .. } => (name.as_str(), self.dom.attr(id, "class"), self.dom.attr(id, "id")),
        };
        if depth > 200 || SKIP.contains(&name) {
            return;
        }
        if self.dom.attr(id, "hidden").is_some()
            || self.dom.attr(id, "aria-hidden") == Some("true")
            || self.dom.attr(id, "style").is_some_and(|s| s.replace(' ', "").contains("display:none"))
        {
            return;
        }
        if name != "body" && name != "html" && self.blocker.blocks_element(attrs_class, attrs_id) {
            self.page.blocked += 1;
            return;
        }
        let children = self.dom.children(id).to_vec();
        let walk_children = |r: &mut Self, ctx: &Ctx| {
            for &c in &children {
                r.walk(c, ctx.clone(), depth + 1);
            }
        };
        match name {
            "br" => {
                let pending = self.pending.clone();
                self.flush();
                // A line break inside an item or quote continues it.
                self.pending = match pending {
                    Pending::Item(d, _) => Pending::Item(d, String::new()),
                    p @ Pending::Quote => p,
                    _ => Pending::Paragraph,
                };
            }
            "h1" | "h2" | "h3" | "h4" | "h5" | "h6" => {
                self.flush();
                let level = name.get(1..).and_then(|l| l.parse().ok()).unwrap_or(2);
                self.pending = Pending::Heading(level);
                walk_children(self, &ctx);
                self.flush();
            }
            "pre" => {
                self.flush();
                let text = pre_text(self.dom, id);
                let lang = self.lang(id);
                if !text.trim().is_empty() {
                    self.push_block(Block::Code { text: text.trim_matches('\n').to_string(), lang });
                }
            }
            "hr" => {
                self.flush();
                self.push_block(Block::Rule);
            }
            "ul" | "ol" | "menu" => {
                self.flush();
                let start = self.dom.attr(id, "start").and_then(|s| s.trim().parse::<usize>().ok()).unwrap_or(1);
                let mut c = ctx.clone();
                c.lists.push((name == "ol", start));
                for &child in &children {
                    let is_item = self.dom.name(child) == Some("li");
                    self.walk(child, c.clone(), depth + 1);
                    if is_item && let Some(last) = c.lists.last_mut() {
                        last.1 += 1;
                    }
                }
                self.flush();
            }
            "li" => {
                self.flush();
                let (ordered, n) = ctx.lists.last().copied().unwrap_or((false, 1));
                let marker = if ordered { format!("{n}.") } else { "•".to_string() };
                let d = u8::try_from(ctx.lists.len().clamp(1, 8)).unwrap_or(1);
                self.pending = Pending::Item(d, marker);
                walk_children(self, &ctx);
                self.flush();
            }
            "blockquote" => {
                self.flush();
                let mut c = ctx.clone();
                c.quote = true;
                self.pending = Pending::Quote;
                walk_children(self, &c);
                self.flush();
            }
            "table" => {
                self.flush();
                self.table(id, &ctx, depth);
            }
            "img" => {
                let alt = self.dom.attr(id, "alt").map(collapse).unwrap_or_default();
                let tiny = ["width", "height"].iter().any(|a| {
                    self.dom.attr(id, a).and_then(|v| v.trim_end_matches("px").trim().parse::<u32>().ok()).is_some_and(|v| v <= 2)
                });
                let src = self.dom.attr(id, "src").unwrap_or("");
                let blocked = self.base.join(src).ok().is_some_and(|u| self.blocker.blocks_url(&u));
                if blocked || tiny {
                    self.page.blocked += usize::from(blocked);
                    return;
                }
                if !alt.is_empty() {
                    let mut c = ctx.clone();
                    c.style.italic = true;
                    self.add_text(&format!(" [image: {alt}] "), &c);
                }
            }
            "a" => {
                let mut c = ctx.clone();
                if let Some(href) = self.dom.attr(id, "href") {
                    c.link = self.link(href).or(ctx.link);
                }
                walk_children(self, &c);
            }
            "strong" | "b" => {
                let mut c = ctx.clone();
                c.style.bold = true;
                walk_children(self, &c);
            }
            "em" | "i" | "cite" | "dfn" => {
                let mut c = ctx.clone();
                c.style.italic = true;
                walk_children(self, &c);
            }
            "code" | "kbd" | "samp" | "tt" | "var" => {
                let mut c = ctx.clone();
                c.style.code = true;
                walk_children(self, &c);
            }
            "p" | "div" | "section" | "article" | "main" | "header" | "figure" | "figcaption" | "dl" | "dt" | "dd"
            | "center" | "details" | "summary" | "address" | "fieldset" | "legend" | "caption" | "body" | "html" => {
                let pending = self.pending.clone();
                self.flush();
                // Paragraphs inside an item or quote keep belonging to it.
                if matches!(pending, Pending::Quote) || ctx.quote {
                    self.pending = Pending::Quote;
                }
                walk_children(self, &ctx);
                self.flush();
                if ctx.quote {
                    self.pending = Pending::Quote;
                }
            }
            _ => walk_children(self, &ctx),
        }
    }

    fn lang(&self, pre: NodeId) -> Option<String> {
        let class = |id| self.dom.attr(id, "class").unwrap_or("").to_string();
        let mut classes = class(pre);
        if let Some(code) = self.dom.find(pre, "code") {
            classes.push(' ');
            classes.push_str(&class(code));
        }
        classes
            .split_whitespace()
            .find_map(|c| c.strip_prefix("language-").or_else(|| c.strip_prefix("lang-")))
            .map(str::to_string)
    }

    fn table(&mut self, table: NodeId, ctx: &Ctx, depth: usize) {
        for row in self.dom.find_all(table, "tr") {
            let mut cells = Vec::new();
            let mut header = false;
            for &cell in self.dom.children(row).iter().take(MAX_CELLS) {
                let name = self.dom.name(cell);
                if !matches!(name, Some("td" | "th")) {
                    continue;
                }
                header |= name == Some("th");
                // Each cell's inline content (nested blocks are flattened into it).
                let saved = std::mem::take(&mut self.spans);
                let saved_pending = std::mem::take(&mut self.pending);
                let blocks_before = self.page.blocks.len();
                for &c in self.dom.children(cell) {
                    self.walk(c, ctx.clone(), depth + 1);
                }
                // Blocks a cell produced (paragraphs, lists) become its text.
                let produced: Vec<Block> = self.page.blocks.drain(blocks_before..).collect();
                let mut spans = Vec::new();
                for b in produced {
                    if let Block::Paragraph { spans: s } | Block::Item { spans: s, .. } | Block::Heading { spans: s, .. } | Block::Quote { spans: s } = b {
                        spans.extend(s);
                        spans.push(Span { text: " ".into(), style: SpanStyle::default(), link: None });
                    } else if let Block::Code { text, .. } = b {
                        spans.push(Span { text: collapse(&text), style: SpanStyle { code: true, ..SpanStyle::default() }, link: None });
                    }
                }
                spans.append(&mut self.spans);
                self.spans = saved;
                self.pending = saved_pending;
                for s in &mut spans {
                    s.text = s.text.replace('\n', " ");
                }
                if let Some(f) = spans.first_mut() {
                    f.text = f.text.trim_start().to_string();
                }
                if let Some(l) = spans.last_mut() {
                    l.text = l.text.trim_end().to_string();
                }
                spans.retain(|s| !s.text.is_empty());
                cells.push(spans);
            }
            if cells.iter().any(|c| !c.is_empty()) {
                self.push_block(Block::Row { cells, header });
            }
        }
    }
}

/// The text of a `<pre>`, line breaks kept.
fn pre_text(dom: &Dom, id: NodeId) -> String {
    let mut out = String::new();
    for d in dom.descendants(id) {
        match dom.node(d).map(|n| &n.kind) {
            Some(NodeKind::Text(t)) => out.push_str(t),
            Some(NodeKind::Element { name, .. }) if name == "br" => out.push('\n'),
            _ => {}
        }
        if out.len() > 1_000_000 {
            break;
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::html::parse;

    fn page(html: &str) -> Page {
        read(&parse(html), &Url::parse("https://example.com/docs/page.html").unwrap(), &Blocker::new())
    }

    #[test]
    fn readable_blocks_with_styles_and_numbered_links() {
        let p = page(
            r#"<html><head><title>Guide &amp; More</title><script>evil()</script></head><body>
            <nav><a href="/home">Home</a></nav>
            <main><h1>Getting  started</h1>
            <p>Read <a href="intro.html">the <b>intro</b></a> and <code>cargo build</code>.</p>
            <ul><li>one</li><li>two<ul><li>nested</li></ul></li></ul>
            <ol start="3"><li>three</li><li>four</li></ol>
            <pre class="language-rust"><code>fn main() {
    println!("hi");
}</code></pre>
            <blockquote><p>quoted</p></blockquote><hr>
            <table><tr><th>Name</th><th>Size</th></tr><tr><td><a href="https://docs.rs">docs</a></td><td>3</td></tr></table>
            <p>Again <a href="intro.html">intro</a>.</p>
            </main><footer>© 2026</footer></body></html>"#,
        );
        assert_eq!(p.title, "Guide & More");
        assert_eq!(p.links, ["https://example.com/docs/intro.html", "https://docs.rs/"]);
        let md = p.markdown();
        assert!(!md.contains("Home") && !md.contains("©") && !md.contains("evil"), "{md}");
        assert!(md.contains("# Getting started"), "{md}");
        assert!(md.contains("Read [the ](https://example.com/docs/intro.html)[**intro**](https://example.com/docs/intro.html) and `cargo build`."), "{md}");
        assert!(md.contains("- one\n\n- two\n\n  - nested"), "{md}");
        assert!(md.contains("3. three\n\n4. four"), "{md}");
        assert!(md.contains("```rust\nfn main() {\n    println!(\"hi\");\n}\n```"), "{md}");
        assert!(md.contains("> quoted"), "{md}");
        assert!(md.contains("| **Name** | **Size** |") || md.contains("| Name | Size |"), "{md}");
        assert!(md.contains("| [docs](https://docs.rs/) | 3 |"), "{md}");
    }

    #[test]
    fn ads_trackers_and_hidden_boxes_are_dropped() {
        let p = page(
            r#"<body><article>
            <p>Real content that is long enough to count as the main text of this article, more than two hundred characters in total so that the reader keeps the article as the main content of the page and does not fall back to the body.</p>
            <div class="ad-slot"><a href="https://shop.example">Buy now</a></div>
            <div id="cookie-banner">We use cookies</div>
            <p hidden>secret</p><p style="display: none">gone</p>
            <a href="https://ad.doubleclick.net/click">tracked</a>
            <img src="https://pixel.example/p.gif" width="1" height="1">
            <img src="https://www.google-analytics.com/collect" alt="beacon">
            <img src="/pic.png" alt="A cat">
            </article></body>"#,
        );
        let md = p.markdown();
        assert!(!md.contains("Buy now") && !md.contains("cookies") && !md.contains("secret") && !md.contains("gone"), "{md}");
        assert!(md.contains("tracked") && !md.contains("doubleclick"), "the text stays, the link goes: {md}");
        assert!(!md.contains("beacon"));
        assert!(md.contains("[image: A cat]"));
        assert_eq!(p.blocked, 4, "ad box, cookie banner, tracker link, tracker image");
    }

    #[test]
    fn a_thin_main_falls_back_to_the_body_and_feeds_read_whole() {
        let p = page("<body><main><p>tiny</p></main><div><p>Results</p><a href='/a'>A</a></div></body>");
        assert!(p.markdown().contains("Results"));
        let p = page("<body><article><p>one</p></article><article><p>two</p></article></body>");
        let md = p.markdown();
        assert!(md.contains("one") && md.contains("two"));
        let t = read_text("plain\ntext", &Url::parse("https://x.org/a/readme.txt").unwrap());
        assert_eq!(t.title, "readme.txt");
        assert!(matches!(&t.blocks[0], Block::Code { text, .. } if text == "plain\ntext"));
    }

    #[test]
    fn javascript_links_and_bad_urls_are_not_links() {
        let p = page("<body><p><a href='javascript:alert(1)'>js</a> <a href='http://[bad'>bad</a> <a href='#frag'>frag</a></p></body>");
        assert_eq!(p.links, ["https://example.com/docs/page.html#frag"]);
    }
}
