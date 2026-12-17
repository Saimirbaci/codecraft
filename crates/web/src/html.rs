//! A small, forgiving HTML parser: tokens to a tree of elements and text, good enough for
//! reading pages (no scripts, no CSS). Malformed markup never fails: unknown end tags are
//! ignored, unclosed elements close at the end, and the usual implied ends (`<p>`, `<li>`,
//! `<td>`, …) are applied. Sizes are capped so a hostile page cannot exhaust memory.

/// At most this many nodes are kept; the rest of the page is dropped.
pub const MAX_NODES: usize = 400_000;
/// Elements nested deeper than this are flattened into their ancestor.
pub const MAX_DEPTH: usize = 256;

pub type NodeId = usize;

#[derive(Clone, Debug, PartialEq)]
pub enum NodeKind {
    Document,
    Element { name: String, attrs: Vec<(String, String)> },
    Text(String),
}

#[derive(Clone, Debug)]
pub struct Node {
    pub kind: NodeKind,
    pub children: Vec<NodeId>,
}

#[derive(Clone, Debug)]
pub struct Dom {
    pub nodes: Vec<Node>,
}

impl Dom {
    pub const ROOT: NodeId = 0;

    pub fn node(&self, id: NodeId) -> Option<&Node> {
        self.nodes.get(id)
    }

    pub fn name(&self, id: NodeId) -> Option<&str> {
        match &self.node(id)?.kind {
            NodeKind::Element { name, .. } => Some(name),
            _ => None,
        }
    }

    pub fn attr(&self, id: NodeId, key: &str) -> Option<&str> {
        match &self.node(id)?.kind {
            NodeKind::Element { attrs, .. } => attrs.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str()),
            _ => None,
        }
    }

    pub fn children(&self, id: NodeId) -> &[NodeId] {
        self.node(id).map(|n| n.children.as_slice()).unwrap_or(&[])
    }

    /// The first element named `name` in document order.
    pub fn find(&self, from: NodeId, name: &str) -> Option<NodeId> {
        self.descendants(from).into_iter().find(|&id| self.name(id) == Some(name))
    }

    /// Every element named `name`, in document order.
    pub fn find_all(&self, from: NodeId, name: &str) -> Vec<NodeId> {
        self.descendants(from).into_iter().filter(|&id| self.name(id) == Some(name)).collect()
    }

    /// `from` and everything below it, in document order (iterative: deep trees are fine).
    pub fn descendants(&self, from: NodeId) -> Vec<NodeId> {
        let mut out = Vec::new();
        let mut stack = vec![from];
        while let Some(id) = stack.pop() {
            out.push(id);
            stack.extend(self.children(id).iter().rev());
        }
        out
    }

    /// The text below `from`, whitespace collapsed.
    pub fn text(&self, from: NodeId) -> String {
        let mut raw = String::new();
        for id in self.descendants(from) {
            if let Some(Node { kind: NodeKind::Text(t), .. }) = self.node(id) {
                raw.push_str(t);
                raw.push(' ');
            }
        }
        collapse(&raw)
    }
}

/// Runs of whitespace to one space, trimmed.
pub fn collapse(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

const VOID: &[&str] =
    &["area", "base", "br", "col", "embed", "hr", "img", "input", "link", "meta", "param", "source", "track", "wbr"];
/// Elements whose content is raw text up to their end tag.
const RAW: &[&str] = &["script", "style", "textarea", "title", "xmp", "iframe", "noembed", "noframes", "noscript"];
/// Start tags that close an open `<p>`.
const CLOSES_P: &[&str] = &[
    "address", "article", "aside", "blockquote", "details", "div", "dl", "fieldset", "figcaption", "figure", "footer",
    "form", "h1", "h2", "h3", "h4", "h5", "h6", "header", "hr", "main", "nav", "ol", "p", "pre", "section", "table",
    "ul",
];

pub fn parse(html: &str) -> Dom {
    let mut b = Builder { dom: Dom { nodes: vec![Node { kind: NodeKind::Document, children: Vec::new() }] }, open: vec![0] };
    let mut rest = html;
    while !rest.is_empty() && b.dom.nodes.len() < MAX_NODES {
        let Some(lt) = rest.find('<') else {
            b.text(rest);
            break;
        };
        let (before, tag) = rest.split_at(lt);
        if !before.is_empty() {
            b.text(before);
        }
        rest = tag;
        if let Some(after) = rest.strip_prefix("<!--") {
            rest = after.find("-->").and_then(|i| after.get(i + 3..)).unwrap_or("");
            continue;
        }
        if rest.starts_with("<!") || rest.starts_with("<?") {
            rest = rest.find('>').and_then(|i| rest.get(i + 1..)).unwrap_or("");
            continue;
        }
        if let Some(after) = rest.strip_prefix("</") {
            let end = after.find('>').unwrap_or(after.len());
            let name = tag_name(after.get(..end).unwrap_or(""));
            if !name.is_empty() {
                b.end(&name);
            }
            rest = after.get(end + 1..).unwrap_or("");
            continue;
        }
        let after = rest.get(1..).unwrap_or("");
        if !after.starts_with(|c: char| c.is_ascii_alphabetic()) {
            // A lone `<` is text.
            b.text("<");
            rest = after;
            continue;
        }
        let (name, attrs, self_closing, consumed) = start_tag(after);
        rest = after.get(consumed..).unwrap_or("");
        if RAW.contains(&name.as_str()) {
            let (content, tail) = raw_text(rest, &name);
            let keep = matches!(name.as_str(), "title" | "textarea");
            let id = b.start(&name, attrs);
            if keep && let Some(id) = id {
                b.push_child(id, NodeKind::Text(decode_entities(content)));
            }
            if id.is_some() {
                b.open.pop();
            }
            rest = tail;
            continue;
        }
        let void = VOID.contains(&name.as_str());
        if b.start(&name, attrs).is_some() && (void || self_closing) {
            b.open.pop();
        }
    }
    b.dom
}

struct Builder {
    dom: Dom,
    /// Open elements, root first.
    open: Vec<NodeId>,
}

impl Builder {
    fn current(&self) -> NodeId {
        self.open.last().copied().unwrap_or(0)
    }

    fn push_child(&mut self, parent: NodeId, kind: NodeKind) -> Option<NodeId> {
        if self.dom.nodes.len() >= MAX_NODES {
            return None;
        }
        let id = self.dom.nodes.len();
        self.dom.nodes.push(Node { kind, children: Vec::new() });
        self.dom.nodes.get_mut(parent)?.children.push(id);
        Some(id)
    }

    fn text(&mut self, raw: &str) {
        let text = decode_entities(raw);
        let parent = self.current();
        // Merge with a text node just before (entities and `<` split text).
        if let Some(&last) = self.dom.children(parent).last()
            && let Some(Node { kind: NodeKind::Text(t), .. }) = self.dom.nodes.get_mut(last)
        {
            t.push_str(&text);
            return;
        }
        self.push_child(parent, NodeKind::Text(text));
    }

    fn open_names(&self) -> impl DoubleEndedIterator<Item = (usize, &str)> {
        self.open.iter().enumerate().filter_map(|(i, &id)| self.dom.name(id).map(|n| (i, n)))
    }

    /// Close the innermost open `name`, unless a `stop` element is nearer.
    fn close_implied(&mut self, name: &str, stop: &[&str]) {
        let mut found = None;
        for (i, n) in self.open_names().rev() {
            if n == name {
                found = Some(i);
                break;
            }
            if stop.contains(&n) {
                break;
            }
        }
        if let Some(i) = found {
            self.open.truncate(i);
        }
    }

    fn start(&mut self, name: &str, attrs: Vec<(String, String)>) -> Option<NodeId> {
        if CLOSES_P.contains(&name) {
            self.close_implied("p", &["button", "table", "td", "th", "li", "blockquote", "div", "section", "article"]);
        }
        match name {
            "li" => self.close_implied("li", &["ul", "ol", "menu"]),
            "dt" | "dd" => {
                self.close_implied("dt", &["dl"]);
                self.close_implied("dd", &["dl"]);
            }
            "tr" => self.close_implied("tr", &["table", "tbody", "thead", "tfoot"]),
            "td" | "th" => {
                self.close_implied("td", &["tr", "table"]);
                self.close_implied("th", &["tr", "table"]);
            }
            "tbody" | "thead" | "tfoot" => {
                for n in ["tbody", "thead", "tfoot"] {
                    self.close_implied(n, &["table"]);
                }
            }
            "option" => self.close_implied("option", &["select"]),
            _ => {}
        }
        let parent = self.current();
        let id = self.push_child(parent, NodeKind::Element { name: name.to_string(), attrs })?;
        if self.open.len() < MAX_DEPTH {
            self.open.push(id);
        } else {
            // Too deep: the element is kept, empty; its content goes to the parent.
            return None;
        }
        Some(id)
    }

    fn end(&mut self, name: &str) {
        if name == "br" {
            // `</br>` is a line break, as browsers treat it.
            let parent = self.current();
            self.push_child(parent, NodeKind::Element { name: "br".into(), attrs: Vec::new() });
            return;
        }
        let found = self.open_names().rev().find(|(_, n)| *n == name).map(|(i, _)| i);
        if let Some(i) = found {
            self.open.truncate(i.max(1));
        }
    }
}

fn tag_name(s: &str) -> String {
    s.trim_start()
        .chars()
        .take_while(|c| !c.is_whitespace() && *c != '/' && *c != '>')
        .collect::<String>()
        .to_ascii_lowercase()
}

/// Parse a start tag after its `<`: name, attributes, `/>`, and the bytes used (through `>`).
fn start_tag(s: &str) -> (String, Vec<(String, String)>, bool, usize) {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' && bytes[i] != b'/' {
        i += 1;
    }
    let name = s.get(..i).unwrap_or("").to_ascii_lowercase();
    let mut attrs = Vec::new();
    let mut self_closing = false;
    loop {
        while i < bytes.len() && (bytes[i].is_ascii_whitespace() || bytes[i] == b'/') {
            self_closing = bytes[i] == b'/';
            i += 1;
        }
        if i >= bytes.len() {
            return (name, attrs, self_closing, i);
        }
        if bytes[i] == b'>' {
            return (name, attrs, self_closing, i + 1);
        }
        self_closing = false;
        let start = i;
        while i < bytes.len() && !bytes[i].is_ascii_whitespace() && !matches!(bytes[i], b'=' | b'>' | b'/') {
            i += 1;
        }
        let key = s.get(start..i).unwrap_or("").to_ascii_lowercase();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        let mut value = String::new();
        if i < bytes.len() && bytes[i] == b'=' {
            i += 1;
            while i < bytes.len() && bytes[i].is_ascii_whitespace() {
                i += 1;
            }
            if i < bytes.len() && (bytes[i] == b'"' || bytes[i] == b'\'') {
                let quote = bytes[i];
                i += 1;
                let vstart = i;
                while i < bytes.len() && bytes[i] != quote {
                    i += 1;
                }
                value = decode_entities(s.get(vstart..i).unwrap_or(""));
                i = (i + 1).min(bytes.len());
            } else {
                let vstart = i;
                while i < bytes.len() && !bytes[i].is_ascii_whitespace() && bytes[i] != b'>' {
                    i += 1;
                }
                value = decode_entities(s.get(vstart..i).unwrap_or(""));
            }
        }
        if !key.is_empty() && attrs.len() < 64 && !attrs.iter().any(|(k, _)| *k == key) {
            attrs.push((key, value));
        }
        if i == start {
            // Nothing consumed (a stray character): skip it.
            i += s.get(i..).and_then(|r| r.chars().next()).map(char::len_utf8).unwrap_or(1);
        }
    }
}

/// Raw text up to `</name` (case-insensitive), and what follows the end tag.
fn raw_text<'a>(s: &'a str, name: &str) -> (&'a str, &'a str) {
    let lower = s.to_ascii_lowercase();
    let needle = format!("</{name}");
    match lower.find(&needle) {
        Some(i) => {
            let content = s.get(..i).unwrap_or("");
            let after = s.get(i..).unwrap_or("");
            let tail = after.find('>').and_then(|j| after.get(j + 1..)).unwrap_or("");
            (content, tail)
        }
        None => (s, ""),
    }
}

/// Character references: numeric ones and the common named ones.
pub fn decode_entities(s: &str) -> String {
    if !s.contains('&') {
        return s.to_string();
    }
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(amp) = rest.find('&') {
        out.push_str(rest.get(..amp).unwrap_or(""));
        let after = rest.get(amp + 1..).unwrap_or("");
        let end = after.char_indices().take(32).find(|(_, c)| *c == ';' || c.is_whitespace() || *c == '&' || *c == '<');
        let decoded = match end {
            Some((i, ';')) => entity(after.get(..i).unwrap_or("")).map(|c| (c, i + 1)),
            _ => None,
        };
        match decoded {
            Some((c, used)) => {
                out.push_str(&c);
                rest = after.get(used..).unwrap_or("");
            }
            None => {
                out.push('&');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

fn entity(name: &str) -> Option<String> {
    if let Some(num) = name.strip_prefix('#') {
        let code = match num.strip_prefix(['x', 'X']) {
            Some(hex) => u32::from_str_radix(hex, 16).ok()?,
            None => num.parse::<u32>().ok()?,
        };
        return Some(char::from_u32(code).filter(|c| *c != '\0').unwrap_or('\u{FFFD}').to_string());
    }
    let c = match name {
        "amp" => "&",
        "lt" => "<",
        "gt" => ">",
        "quot" => "\"",
        "apos" => "'",
        "nbsp" => "\u{a0}",
        "copy" => "©",
        "reg" => "®",
        "trade" => "™",
        "hellip" => "…",
        "mdash" => "—",
        "ndash" => "–",
        "lsquo" => "‘",
        "rsquo" => "’",
        "ldquo" => "“",
        "rdquo" => "”",
        "laquo" => "«",
        "raquo" => "»",
        "bull" => "•",
        "middot" => "·",
        "times" => "×",
        "divide" => "÷",
        "euro" => "€",
        "pound" => "£",
        "yen" => "¥",
        "cent" => "¢",
        "deg" => "°",
        "plusmn" => "±",
        "para" => "¶",
        "sect" => "§",
        "larr" => "←",
        "rarr" => "→",
        "uarr" => "↑",
        "darr" => "↓",
        "harr" => "↔",
        "rArr" => "⇒",
        "lArr" => "⇐",
        "le" => "≤",
        "ge" => "≥",
        "ne" => "≠",
        "minus" => "−",
        "zwj" => "\u{200d}",
        "zwnj" => "\u{200c}",
        "shy" => "\u{ad}",
        "thinsp" => "\u{2009}",
        "ensp" => "\u{2002}",
        "emsp" => "\u{2003}",
        "check" => "✓",
        "star" => "☆",
        _ => return None,
    };
    Some(c.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(dom: &Dom, id: NodeId) -> Vec<String> {
        dom.children(id).iter().filter_map(|&c| dom.name(c).map(str::to_string)).collect()
    }

    #[test]
    fn elements_attributes_text_and_entities() {
        let dom = parse(r#"<!DOCTYPE html><html><body><a href="/x?a=1&amp;b=2" class=big>Tom &amp; Jerry&#33; &#x2192; &bogus;</a><!-- gone --></body></html>"#);
        let a = dom.find(Dom::ROOT, "a").unwrap();
        assert_eq!(dom.attr(a, "href"), Some("/x?a=1&b=2"));
        assert_eq!(dom.attr(a, "class"), Some("big"));
        assert_eq!(dom.text(a), "Tom & Jerry! → &bogus;");
        assert!(!dom.text(Dom::ROOT).contains("gone"));
    }

    #[test]
    fn implied_ends_void_elements_and_raw_text() {
        let dom = parse("<ul><li>one<li>two<p>a<p>b</ul><img src=x><br/><script>if (a < b) { x = '</div>' }</script><title>T &amp; U</title>");
        let ul = dom.find(Dom::ROOT, "ul").unwrap();
        assert_eq!(names(&dom, ul), ["li", "li"]);
        let second = dom.children(ul)[1];
        assert_eq!(names(&dom, second), ["p", "p"], "each <p> closes the one before");
        let img = dom.find(Dom::ROOT, "img").unwrap();
        assert!(dom.children(img).is_empty());
        let script = dom.find(Dom::ROOT, "script").unwrap();
        assert!(dom.children(script).is_empty(), "script text is dropped");
        assert_eq!(dom.text(dom.find(Dom::ROOT, "title").unwrap()), "T & U");
    }

    #[test]
    fn malformed_markup_never_fails() {
        for html in [
            "<", "<<<>>>", "</p></p>text", "<a href='unterminated", "<div", "&", "&#xFFFFFFFF;", "&#0;", "<p>é<b>ü</p>ñ",
            "<!--", "<script>never closed", "<a b c=d e='f' g=\"h\" / >x</a>",
        ] {
            let dom = parse(html);
            let _ = dom.text(Dom::ROOT);
        }
        let dom = parse("<table><tr><td>a<td>b<tr><td>c</table>");
        let table = dom.find(Dom::ROOT, "table").unwrap();
        assert_eq!(dom.find_all(table, "tr").len(), 2);
        assert_eq!(dom.find_all(table, "td").len(), 3);
    }

    #[test]
    fn deep_nesting_and_huge_pages_are_capped() {
        let deep = "<div>".repeat(10_000) + "x";
        let dom = parse(&deep);
        assert_eq!(dom.text(Dom::ROOT), "x");
        let many = "<i></i>".repeat(MAX_NODES + 10);
        assert!(parse(&many).nodes.len() <= MAX_NODES);
    }
}
