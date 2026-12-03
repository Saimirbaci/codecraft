//! Putting a `// spec: REQ-n` reference into code: CodeCraft places the marker itself (from the
//! evidence of an inferred requirement) so that the agent never edits code.
//!
//! The marker goes on the line above the item, above its doc comments and attributes or
//! decorators, which is where [`crate::scan_links`] + [`crate::attach_symbols`] look for it. The
//! item is found by its signature (as `attach_symbols` names it) or else by its name; when that
//! is not exactly one item nothing is changed and an error says why.

use std::path::Path;

use crate::code::{Syntax, extent, item_start, masked_lines, signature};
use crate::coverage::python_masked;
use crate::links::scan_links;
use crate::store::SpecError;
use crate::{MAX_FILE_BYTES, MAX_LINE_BYTES, MAX_SYMBOL_WORK};

/// Lines above an item that are searched for its attributes and comments.
const MAX_HEADER_LINES: usize = 40;

fn invalid<T>(message: impl Into<String>) -> Result<T, SpecError> {
    Err(SpecError::Invalid(message.into()))
}

/// The comment marker of the language of `path`.
fn comment_prefix(path: &Path) -> Option<&'static str> {
    let ext = path.extension().and_then(|e| e.to_str())?.to_ascii_lowercase();
    match ext.as_str() {
        "rs" | "c" | "h" | "cc" | "cpp" | "cxx" | "hpp" | "hh" | "cs" | "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx"
        | "mts" | "cts" | "go" | "java" | "kt" | "kts" | "swift" | "scala" | "dart" => Some("//"),
        "py" | "pyi" | "pyw" | "rb" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml" => Some("#"),
        "sql" | "lua" | "hs" => Some("--"),
        _ => None,
    }
}

const KEYWORDS: [&str; 14] = [
    "fn",
    "struct",
    "enum",
    "trait",
    "union",
    "type",
    "const",
    "static",
    "mod",
    "def",
    "class",
    "function",
    "interface",
    "func",
];
/// Words that may precede the keyword of an item.
const MODIFIERS: [&str; 14] = [
    "pub", "crate", "super", "in", "export", "default", "declare", "abstract", "async", "unsafe", "extern", "final",
    "public", "private",
];
/// Words that may sit between the keyword and the name.
const AFTER_KEYWORD: [&str; 8] = ["mut", "fn", "async", "unsafe", "enum", "function", "class", "def"];

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_' || c == '$'
}

/// The name of the item that starts on the (masked) line, if it looks like one.
fn item_name(line: &str) -> Option<String> {
    let t = line.trim_start();
    if let Some(after_func) = t.strip_prefix("func (") {
        // Go method: skip the receiver.
        let rest = after_func.split_once(')')?.1.trim_start();
        let end = rest.find(|c: char| !is_word(c)).unwrap_or(rest.len());
        let name = rest.get(..end)?;
        return (!name.is_empty()).then(|| name.to_string());
    }
    let words: Vec<&str> = t.split(|c: char| !is_word(c)).filter(|w| !w.is_empty()).take(12).collect();
    for (k, w) in words.iter().enumerate() {
        if KEYWORDS.contains(w) {
            let mut j = k + 1;
            while words.get(j).is_some_and(|n| AFTER_KEYWORD.contains(n)) {
                j += 1;
            }
            return words.get(j).map(|s| (*s).to_string());
        }
        if !MODIFIERS.contains(w) {
            return None;
        }
    }
    None
}

/// Lines a symbol could be, as 0-based indexes: those whose signature is exactly `symbol`, else
/// those that declare an item called `symbol`.
fn find_item(lines: &[&str], masked: &[String], syntax: Syntax, symbol: &str) -> Result<usize, SpecError> {
    let wanted: String = symbol.split_whitespace().collect::<Vec<_>>().join(" ");
    let skip = |m: &str| {
        m.is_empty()
            || m.starts_with("#[")
            || m.starts_with("#![")
            || m.starts_with('@')
            || m.starts_with("//")
            || (syntax == Syntax::Indent && m.starts_with('#'))
    };
    let mut exact = Vec::new();
    let mut work = 0usize;
    for (i, m) in masked.iter().enumerate() {
        let m = m.trim();
        if skip(m) {
            continue;
        }
        let head = match syntax {
            Syntax::Indent => m,
            Syntax::Rust | Syntax::CLike => m.split(['{', ';']).next().unwrap_or(""),
        };
        let head: String = head.split_whitespace().collect::<Vec<_>>().join(" ");
        if head.is_empty() || !(wanted.starts_with(&head) || head.starts_with(&wanted)) {
            continue;
        }
        if work > MAX_SYMBOL_WORK {
            break;
        }
        if let Some(e) = extent(lines, i, syntax) {
            work = work.saturating_add(e.end.saturating_sub(i).saturating_add(1));
            if signature(&e.code, syntax) == wanted {
                exact.push(i);
            }
        }
    }
    match exact.as_slice() {
        [one] => return Ok(*one),
        [] => {}
        _ => return invalid(format!("`{symbol}` matches {} items; name one exactly", exact.len())),
    }
    // By name: a bare name (`sign_in`) or a keyword and a name (`fn sign_in`, `pub struct Gate`),
    // never something with parameters, which must match a signature exactly.
    let wanted = if !wanted.is_empty() && wanted.chars().all(is_word) {
        wanted
    } else if !wanted.is_empty() && !wanted.contains(['(', '{', ':', '<', '=']) {
        match item_name(&wanted) {
            Some(name) => name,
            None => return invalid(format!("no item with the signature `{symbol}`")),
        }
    } else {
        return invalid(format!("no item with the signature `{symbol}`"));
    };
    let by_name: Vec<usize> = masked
        .iter()
        .enumerate()
        .filter(|(_, m)| !skip(m.trim()) && item_name(m).is_some_and(|n| n == wanted))
        .map(|(i, _)| i)
        .collect();
    match by_name.as_slice() {
        [one] => Ok(*one),
        [] => invalid(format!("no item called `{symbol}`")),
        _ => invalid(format!("`{symbol}` names {} items; give its full signature", by_name.len())),
    }
}

/// Does an item already carry a reference to `id`?
fn already_marked(text: &str, lines: &[&str], syntax: Syntax, item: usize, id: &str) -> bool {
    scan_links(text).iter().any(|l| {
        let same = l.id == id || l.feature.as_ref().is_some_and(|f| format!("{f}/{}", l.id) == id);
        same && usize::try_from(l.line.saturating_sub(1)).ok().and_then(|i| item_start(lines, i, syntax)) == Some(item)
    })
}

/// The line index the marker goes before: above the attributes and comments that sit directly
/// on the item, as far as the reference still binds to the item.
fn marker_line(lines: &[&str], item: usize, syntax: Syntax, probe: &str) -> usize {
    let mut best = item;
    let mut p = item;
    let floor = item.saturating_sub(MAX_HEADER_LINES);
    while p > floor {
        let above = p - 1;
        if lines.get(above).is_none_or(|l| l.trim().is_empty() || l.len() > MAX_LINE_BYTES) {
            break;
        }
        p = above;
        // Would a marker before line `p` still bind to the item?
        let mut probe_lines: Vec<&str> = vec![probe];
        probe_lines.extend(lines.get(p..=item).unwrap_or(&[]));
        if item_start(&probe_lines, 0, syntax) == Some(item - p + 1) {
            best = p;
        }
    }
    best
}

/// `text` with `// spec: <id>` (or the language's comment) on the line above the item `symbol`
/// names (its signature as [`crate::attach_symbols`] gives it, or just its name), above its
/// attributes, decorators and doc comments, indented like the item. Unchanged if the item
/// already carries a reference to `id`. Errors, without guessing, when the language is unknown,
/// `symbol` is missing, or it matches no item or several.
pub fn insert_marker(text: &str, path: &Path, symbol: Option<&str>, id: &str) -> Result<String, SpecError> {
    let Some(prefix) = comment_prefix(path) else {
        return invalid(format!("cannot place a marker in {}: unknown comment syntax", path.display()));
    };
    let id = id.trim();
    if id.is_empty() || !id.chars().all(|c| c.is_alphanumeric() || matches!(c, '-' | '_' | '/' | '.')) {
        return invalid(format!("`{id}` is not a requirement id"));
    }
    let Some(symbol) = symbol.map(str::trim).filter(|s| !s.is_empty()) else {
        return invalid("no symbol to attach the marker to");
    };
    if text.len() as u64 > MAX_FILE_BYTES {
        return invalid(format!("{} is too large", path.display()));
    }
    let syntax = Syntax::of_path(path);
    let lines: Vec<&str> = text.lines().collect();
    let masked = if syntax == Syntax::Indent { python_masked(&lines) } else { masked_lines(&lines, syntax) };
    let item = find_item(&lines, &masked, syntax, symbol)?;
    if already_marked(text, &lines, syntax, item, id) {
        return Ok(text.to_string());
    }
    let marker = format!("{prefix} spec: {id}");
    let at = marker_line(&lines, item, syntax, &marker);

    let segments: Vec<&str> = text.split_inclusive('\n').collect();
    let eol = match segments.get(item) {
        Some(s) if s.ends_with("\r\n") => "\r\n",
        Some(s) if s.ends_with('\n') => "\n",
        _ if text.contains("\r\n") => "\r\n",
        _ => "\n",
    };
    let item_line = lines.get(item).copied().unwrap_or("");
    let indent: String = item_line.chars().take_while(|c| *c == ' ' || *c == '\t').collect();
    let mut out = String::with_capacity(text.len().saturating_add(marker.len()).saturating_add(indent.len() + 2));
    for (i, seg) in segments.iter().enumerate() {
        if i == at {
            out.push_str(&indent);
            out.push_str(&marker);
            out.push_str(eol);
        }
        out.push_str(seg);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Insert, then check the reference binds to the item starting on `item_line` (1-based) and
    /// return the new text.
    fn bound(text: &str, path: &str, symbol: &str, id: &str, signature: &str, item_line: u32) -> String {
        let out = insert_marker(text, Path::new(path), Some(symbol), id).unwrap();
        let mut links = scan_links(&out);
        crate::attach_symbols(&out, Path::new(path), &mut links);
        let link = links.iter().find(|l| l.id == id).unwrap_or_else(|| panic!("no link in\n{out}"));
        let sym = link.symbol.as_ref().unwrap_or_else(|| panic!("unbound in\n{out}"));
        assert_eq!(sym.signature, signature, "{out}");
        assert_eq!(sym.start_line, item_line + 1, "{out}");
        assert_eq!(links.iter().filter(|l| l.id == id).count(), 1);
        out
    }

    #[test]
    fn rust_function_above_docs_and_attributes() {
        let text = "use x;\n\n/// Docs.\n/// More.\n#[inline]\n#[derive(\n    Debug,\n)]\npub fn sign_in(user: &str) -> bool {\n    true\n}\n\nfn other() {}\n";
        let out =
            bound(text, "a.rs", "pub fn sign_in(user: &str) -> bool", "REQ-1", "pub fn sign_in(user: &str) -> bool", 9);
        assert!(out.starts_with("use x;\n\n// spec: REQ-1\n/// Docs.\n"), "{out}");
        // By name too.
        let out = bound(text, "a.rs", "sign_in", "REQ-1", "pub fn sign_in(user: &str) -> bool", 9);
        assert!(out.contains("// spec: REQ-1\n/// Docs."));
    }

    #[test]
    fn rust_methods_in_impl_blocks_keep_their_indentation() {
        let text = "struct S;\nimpl S {\n    /// Runs.\n    #[must_use]\n    pub fn run(&self) -> u8 {\n        1\n    }\n\n    fn stop(&self) {}\n}\nimpl T for S {\n    fn stop(&self) {}\n}\n";
        let out = bound(text, "a.rs", "pub fn run(&self) -> u8", "REQ-2", "pub fn run(&self) -> u8", 5);
        assert!(out.contains("impl S {\n    // spec: REQ-2\n    /// Runs.\n"), "{out}");
        // `stop` is declared twice: refuse to guess.
        let err = insert_marker(text, Path::new("a.rs"), Some("stop"), "REQ-2").unwrap_err();
        assert!(err.to_string().contains("2 items"), "{err}");
        let err = insert_marker(text, Path::new("a.rs"), Some("fn stop(&self)"), "REQ-2").unwrap_err();
        assert!(err.to_string().contains("matches 2"), "{err}");
    }

    #[test]
    fn python_decorators_and_methods() {
        let text = "import os\n\n@app.route(\"/\")\n@cached(\n    ttl=3,\n)\ndef index():\n    return 1\n\nclass W:\n    @property\n    def size(self):\n        return 2\n";
        let out = bound(text, "a.py", "def index():", "REQ-3", "def index():", 7);
        assert!(out.contains("\n# spec: REQ-3\n@app.route"), "{out}");
        let out = bound(text, "a.py", "size", "REQ-4", "def size(self):", 12);
        assert!(out.contains("    # spec: REQ-4\n    @property\n"), "{out}");
    }

    #[test]
    fn typescript_and_go() {
        let ts = "import a from 'a';\n\n/** Doc */\nexport function open(path: string): void {\n  go();\n}\n";
        bound(ts, "a.ts", "open", "REQ-5", "export function open(path: string): void", 4);
        let go = "package x\n\n// Handle serves.\nfunc (s *Server) Handle() {\n}\n\nfunc Open() {}\n";
        let out = bound(go, "a.go", "Handle", "REQ-6", "func (s *Server) Handle()", 4);
        assert!(out.contains("// spec: REQ-6\n// Handle serves.\nfunc"), "{out}");
        bound(go, "a.go", "func Open()", "REQ-6", "func Open()", 7);
    }

    #[test]
    fn line_endings_and_missing_trailing_newline() {
        let crlf = "use x;\r\n\r\n/// Docs\r\npub fn a() {}\r\n";
        let out = bound(crlf, "a.rs", "a", "REQ-1", "pub fn a()", 4);
        assert_eq!(out, "use x;\r\n\r\n// spec: REQ-1\r\n/// Docs\r\npub fn a() {}\r\n");
        let bare = "pub fn a() {}";
        let out = bound(bare, "a.rs", "a", "REQ-1", "pub fn a()", 1);
        assert_eq!(out, "// spec: REQ-1\npub fn a() {}");
        let crlf_bare = "x\r\npub fn a() {}";
        assert_eq!(
            insert_marker(crlf_bare, Path::new("a.rs"), Some("a"), "REQ-1").unwrap(),
            "x\r\n// spec: REQ-1\r\npub fn a() {}"
        );
    }

    #[test]
    fn it_is_idempotent() {
        let text =
            "// spec: REQ-1\n/// Docs\n#[inline]\npub fn a() {}\n\n#[spec(\"REQ-2\")]\npub fn b() {}\n\nfn c() {}\n";
        assert_eq!(insert_marker(text, Path::new("a.rs"), Some("a"), "REQ-1").unwrap(), text);
        assert_eq!(insert_marker(text, Path::new("a.rs"), Some("b"), "REQ-2").unwrap(), text);
        // A different requirement on the same item is added.
        let two = insert_marker(text, Path::new("a.rs"), Some("a"), "REQ-9").unwrap();
        assert!(two.contains("// spec: REQ-9"));
        assert_eq!(insert_marker(&two, Path::new("a.rs"), Some("a"), "REQ-9").unwrap(), two);
        // A reference elsewhere does not count.
        let c = insert_marker(text, Path::new("a.rs"), Some("c"), "REQ-1").unwrap();
        assert_eq!(c.matches("spec: REQ-1").count(), 2);
    }

    #[test]
    fn other_comment_syntaxes() {
        let sql = "-- users\nCREATE TABLE users (id int);\n";
        let lua = "function go()\nend\n";
        assert_eq!(
            insert_marker(lua, Path::new("a.lua"), Some("go"), "REQ-1").unwrap_or_default().lines().next(),
            Some("-- spec: REQ-1")
        );
        let _ = insert_marker(sql, Path::new("a.sql"), Some("users"), "REQ-1");
    }

    #[test]
    fn a_keyword_and_a_name_find_the_item() {
        let p = Path::new("a.rs");
        let text = "/// Docs\n#[inline]\npub fn sign_in(user: &str) -> bool {\n    true\n}\n\nstruct Gate;\n";
        for symbol in ["fn sign_in", "pub fn sign_in", "sign_in"] {
            let out = insert_marker(text, p, Some(symbol), "REQ-1").unwrap();
            assert!(out.starts_with("// spec: REQ-1\n/// Docs\n"), "{symbol}: {out}");
        }
        let out = insert_marker(text, p, Some("struct Gate"), "REQ-2").unwrap();
        assert!(out.contains("// spec: REQ-2\nstruct Gate;"), "{out}");
        // Parameters mean an exact signature, which this is not.
        assert!(insert_marker(text, p, Some("fn sign_in(user: u8)"), "REQ-1").is_err());
    }

    #[test]
    fn errors_do_not_guess() {
        let p = Path::new("a.rs");
        let text = "fn a() {}\n// fn commented() {}\nconst S: &str = \"fn in_string() {}\";\n";
        assert!(insert_marker(text, p, None, "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("  "), "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("missing"), "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("commented"), "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("in_string"), "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("fn a() -> u8"), "REQ-1").is_err());
        assert!(insert_marker(text, Path::new("a.unknown"), Some("a"), "REQ-1").is_err());
        assert!(insert_marker(text, Path::new("noext"), Some("a"), "REQ-1").is_err());
        assert!(insert_marker(text, p, Some("a"), "").is_err());
        assert!(insert_marker(text, p, Some("a"), "REQ-1\nfn").is_err());
        assert!(insert_marker(&"x".repeat(MAX_FILE_BYTES as usize + 1), p, Some("a"), "REQ-1").is_err());
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let long = format!("pub fn {}() {{}}\n", "a".repeat(100_000));
        let many = "fn f() {}\n".repeat(5000);
        for text in [
            "",
            "\n",
            "fn",
            "fn a(",
            "pub fn a() {\n",
            "#[derive(\npub fn a() {}",
            "\u{0}\u{1}fn a() {}\u{ff}",
            "\"\"\"\ndef a():",
            "fn a() { /* ",
            "func (",
            &long,
            &many,
        ] {
            for path in ["a.rs", "a.py", "a.ts", "a.go", "a.sql"] {
                for sym in ["a", "fn a()", "f", "def a():", "func (", ""] {
                    let _ = insert_marker(text, Path::new(path), Some(sym), "REQ-1");
                }
            }
        }
        // Many attribute lines above an item do not make the search run away.
        let attrs = format!("{}pub fn a() {{}}\n", "#[x]\n".repeat(500));
        let out = insert_marker(&attrs, Path::new("a.rs"), Some("a"), "REQ-1").unwrap();
        assert_eq!(out.matches("spec: REQ-1").count(), 1);
    }
}
