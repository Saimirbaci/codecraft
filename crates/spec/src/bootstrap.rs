//! What a project already has, as raw material for drafting a spec from code: public items,
//! tests and README headings. Pure over `(path, text)`; the caller reads the files.
//!
//! The scan is lexical (like the other scanners here): code inside strings and comments is not
//! mistaken for code, and every list is capped.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::code::{Syntax, masked_lines};
use crate::coverage::{PublicItem, public_items, python_masked};
use crate::links::scan_links;
use crate::markdown::{heading, line_no};
use crate::{MAX_FILE_BYTES, MAX_LINE_BYTES};

/// Most public items, tests and headings an inventory keeps.
pub const MAX_INVENTORY_ITEMS: usize = 500;
pub const MAX_INVENTORY_TESTS: usize = 500;
pub const MAX_INVENTORY_HEADINGS: usize = 200;
/// Most files an inventory looks at.
pub const MAX_INVENTORY_FILES: usize = 5000;
/// Longest test name or heading kept.
const MAX_NAME_CHARS: usize = 160;
/// Lines between a Rust `#[test]` attribute and its `fn`.
const MAX_ATTR_GAP: usize = 8;

/// A test found in a file.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TestItem {
    pub path: String,
    /// The function name, or the title of a `it("…")` / `test("…")` / `describe("…")` call.
    pub name: String,
    /// 1-based.
    pub line: u32,
}

/// A public item of a file (see [`PublicItem`]) with the file it is in.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct InventoryItem {
    pub path: String,
    #[serde(flatten)]
    pub item: PublicItem,
    /// A `// spec:` reference already covers the item.
    pub covered: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Inventory {
    /// Files examined.
    pub files: usize,
    pub public_items: Vec<InventoryItem>,
    pub tests: Vec<TestItem>,
    /// `(path, heading text)` of README-like Markdown files, levels 1 to 3.
    pub headings: Vec<(String, String)>,
}

fn path_string(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

fn clip(s: &str) -> String {
    s.chars().take(MAX_NAME_CHARS).collect()
}

/// Scan `files` (path, text). Order is by path, then line; capped.
pub fn inventory(files: &[(PathBuf, String)]) -> Inventory {
    let mut order: Vec<&(PathBuf, String)> = files.iter().collect();
    order.sort_by(|a, b| a.0.cmp(&b.0));
    order.truncate(MAX_INVENTORY_FILES);
    let mut inv = Inventory { files: order.len(), ..Inventory::default() };
    for (path, text) in order {
        if text.len() as u64 > MAX_FILE_BYTES {
            continue;
        }
        let shown = path_string(path);
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if inv.public_items.len() < MAX_INVENTORY_ITEMS {
            let mut links = scan_links(text);
            crate::code::attach_symbols(text, path, &mut links);
            let room = MAX_INVENTORY_ITEMS - inv.public_items.len();
            for (item, covered) in public_items(text, path, &links, room) {
                inv.public_items.push(InventoryItem { path: shown.clone(), item, covered });
            }
        }
        if inv.tests.len() < MAX_INVENTORY_TESTS {
            for (name, line) in find_tests(text, &ext) {
                if inv.tests.len() >= MAX_INVENTORY_TESTS {
                    break;
                }
                inv.tests.push(TestItem { path: shown.clone(), name, line });
            }
        }
        if inv.headings.len() < MAX_INVENTORY_HEADINGS && is_readme(path) {
            for h in readme_headings(text) {
                if inv.headings.len() >= MAX_INVENTORY_HEADINGS {
                    break;
                }
                inv.headings.push((shown.clone(), h));
            }
        }
    }
    inv
}

// ---------------------------------------------------------------- headings

fn is_readme(path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("").to_ascii_lowercase();
    name.starts_with("readme") && (name.ends_with(".md") || name.ends_with(".markdown"))
}

fn readme_headings(text: &str) -> Vec<String> {
    crate::markdown::lines(text)
        .into_iter()
        .filter(|l| !l.fenced && l.text.len() <= MAX_LINE_BYTES)
        .filter_map(|l| heading(l.text))
        .filter(|(level, t)| *level <= 3 && !t.trim().is_empty())
        .map(|(_, t)| clip(t.trim()))
        .collect()
}

// ---------------------------------------------------------------- tests

fn find_tests(text: &str, ext: &str) -> Vec<(String, u32)> {
    let lines: Vec<&str> = text.lines().collect();
    match ext {
        "rs" => rust_tests(&lines),
        "py" | "pyi" => python_tests(&lines),
        "js" | "jsx" | "mjs" | "cjs" | "ts" | "tsx" | "mts" | "cts" => script_tests(&lines),
        "go" => go_tests(&lines),
        _ => Vec::new(),
    }
}

/// The identifier at the start of `s`.
fn ident(s: &str) -> &str {
    let end = s.find(|c: char| !(c.is_alphanumeric() || c == '_' || c == '$')).unwrap_or(s.len());
    s.get(..end).unwrap_or_default()
}

fn rust_tests(lines: &[&str]) -> Vec<(String, u32)> {
    let masked = masked_lines(lines, Syntax::Rust);
    let mut out = Vec::new();
    for (i, m) in masked.iter().enumerate() {
        let t = m.trim();
        let is_test_attr = t.starts_with("#[")
            && (t.starts_with("#[test]")
                || t.starts_with("#[test ")
                || t.strip_prefix("#[").is_some_and(|r| {
                    let path = r.split(['(', ']', ' ']).next().unwrap_or("");
                    path.ends_with("::test")
                }));
        if !is_test_attr {
            continue;
        }
        for (j, next) in masked.iter().enumerate().skip(i + 1).take(MAX_ATTR_GAP) {
            let n = next.trim();
            let n = n.strip_prefix("pub ").unwrap_or(n);
            let n = n.strip_prefix("async ").unwrap_or(n);
            if let Some(rest) = n.strip_prefix("fn ") {
                let name = ident(rest.trim_start());
                if !name.is_empty() {
                    out.push((name.to_string(), line_no(j)));
                }
                break;
            }
            if !(n.is_empty() || n.starts_with("#[") || n.starts_with(')') || n.starts_with(']')) && !n.ends_with(',') {
                break;
            }
        }
    }
    out
}

fn python_tests(lines: &[&str]) -> Vec<(String, u32)> {
    let masked = python_masked(lines);
    let mut out = Vec::new();
    for (i, m) in masked.iter().enumerate() {
        let t = m.trim_start();
        let Some(rest) = t.strip_prefix("def ").or_else(|| t.strip_prefix("async def ")) else { continue };
        let name = ident(rest.trim_start());
        if name.starts_with("test_") || name == "test" {
            out.push((name.to_string(), line_no(i)));
        }
    }
    out
}

fn go_tests(lines: &[&str]) -> Vec<(String, u32)> {
    let masked = masked_lines(lines, Syntax::CLike);
    let mut out = Vec::new();
    for (i, m) in masked.iter().enumerate() {
        let Some(rest) = m.strip_prefix("func Test") else { continue };
        // `TestFoo`, not `Testing`.
        if rest.chars().next().is_some_and(char::is_lowercase) {
            continue;
        }
        let name = format!("Test{}", ident(rest));
        out.push((name, line_no(i)));
    }
    out
}

/// `it("x"`, `test.only('x'`, `describe(\`x\``.
fn script_test_title(line: &str) -> Option<String> {
    let t = line.trim_start();
    let word = ident(t);
    if !matches!(word, "it" | "test" | "describe") {
        return None;
    }
    let mut rest = t.get(word.len()..)?;
    // `.only`, `.skip`, `.each` modifiers
    while let Some(after) = rest.strip_prefix('.') {
        let m = ident(after);
        if m.is_empty() {
            return None;
        }
        rest = after.get(m.len()..)?;
    }
    let rest = rest.trim_start().strip_prefix('(')?.trim_start();
    let quote = rest.chars().next().filter(|c| matches!(c, '"' | '\'' | '`'))?;
    let body = rest.get(quote.len_utf8()..)?;
    let end = body.find(quote)?;
    let title = body.get(..end)?.trim();
    (!title.is_empty()).then(|| clip(title))
}

fn script_tests(lines: &[&str]) -> Vec<(String, u32)> {
    let mut out = Vec::new();
    let mut in_block = false;
    for (i, line) in lines.iter().enumerate() {
        if line.len() > MAX_LINE_BYTES {
            continue;
        }
        let t = line.trim_start();
        if in_block {
            if t.contains("*/") {
                in_block = false;
            }
            continue;
        }
        if t.starts_with("/*") {
            in_block = !t.contains("*/");
            continue;
        }
        if t.starts_with("//") {
            continue;
        }
        if let Some(title) = script_test_title(line) {
            out.push((title, line_no(i)));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn file(p: &str, t: &str) -> (PathBuf, String) {
        (PathBuf::from(p), t.to_string())
    }

    #[test]
    fn rust_tests_and_public_items() {
        let src = "// spec: REQ-1\npub fn covered() {}\n\npub fn open() {}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn adds() {}\n\n    #[tokio::test]\n    #[ignore]\n    async fn later() {}\n}\n\nconst S: &str = \"\n#[test]\nfn in_string() {}\n\";\n// #[test]\n// fn in_comment() {}\n";
        let inv = inventory(&[file("src/a.rs", src)]);
        assert_eq!(inv.files, 1);
        let items: Vec<(&str, bool)> = inv.public_items.iter().map(|i| (i.item.name.as_str(), i.covered)).collect();
        assert_eq!(items, [("covered", true), ("open", false)]);
        assert_eq!(inv.public_items[0].path, "src/a.rs");
        let tests: Vec<(&str, u32)> = inv.tests.iter().map(|t| (t.name.as_str(), t.line)).collect();
        assert_eq!(tests, [("adds", 9), ("later", 13)]);
    }

    #[test]
    fn public_items_do_not_need_the_required_opt_in() {
        let inv = inventory(&[file("a.rs", "pub fn a() {}\n")]);
        assert_eq!(inv.public_items.len(), 1);
        assert!(!inv.public_items[0].covered);
    }

    #[test]
    fn other_languages() {
        let py = "class TestX:\n    def test_a(self):\n        pass\n\ndef test_b():\n    \"\"\"\ndef test_in_doc():\n    \"\"\"\nasync def test_c(): pass\ndef helper(): pass\n";
        let ts = "describe('suite', () => {\n  it(\"does a\", () => {});\n  test.only(`does b`, () => {});\n  // it('commented', () => {});\n  it(name, () => {});\n  /*\n  it('in block', () => {});\n  */\n});\n";
        let go = "package x\nfunc TestParse(t *testing.T) {}\nfunc Testing() {}\nfunc helper() {}\nfunc Test(t *testing.T) {}\n";
        let inv = inventory(&[file("t.py", py), file("t.test.ts", ts), file("x_test.go", go)]);
        let names: Vec<(&str, &str, u32)> =
            inv.tests.iter().map(|t| (t.path.as_str(), t.name.as_str(), t.line)).collect();
        assert_eq!(
            names,
            [
                ("t.py", "test_a", 2),
                ("t.py", "test_b", 5),
                ("t.py", "test_c", 9),
                ("t.test.ts", "suite", 1),
                ("t.test.ts", "does a", 2),
                ("t.test.ts", "does b", 3),
                ("x_test.go", "TestParse", 2),
                ("x_test.go", "Test", 5),
            ]
        );
    }

    #[test]
    fn headings_come_from_readmes_only_up_to_level_three() {
        let md = "# Title\n\n## Usage\n\n```\n# not a heading\n```\n\n### Deep\n#### Too deep\n";
        let inv = inventory(&[file("docs/guide.md", md), file("README.md", md)]);
        let h: Vec<&str> = inv.headings.iter().map(|(_, t)| t.as_str()).collect();
        assert_eq!(h, ["Title", "Usage", "Deep"]);
        assert_eq!(inv.headings[0].0, "README.md");
    }

    #[test]
    fn order_is_by_path_and_caps_hold() {
        let many = "pub fn f() {}\n".repeat(MAX_INVENTORY_ITEMS + 40);
        let tests = "#[test]\nfn t() {}\n".repeat(MAX_INVENTORY_TESTS + 40);
        let heads = "## h\n".repeat(MAX_INVENTORY_HEADINGS + 40);
        let inv = inventory(&[file("z.rs", &many), file("b.rs", &tests), file("README.md", &heads)]);
        assert_eq!(inv.public_items.len(), MAX_INVENTORY_ITEMS);
        assert_eq!(inv.tests.len(), MAX_INVENTORY_TESTS);
        assert_eq!(inv.headings.len(), MAX_INVENTORY_HEADINGS);
        assert_eq!(inv.public_items[0].path, "z.rs");
        let two = inventory(&[file("b.rs", "pub fn b() {}\n"), file("a.rs", "pub fn a() {}\n")]);
        assert_eq!(two.public_items[0].path, "a.rs");
        let files: Vec<(PathBuf, String)> =
            (0..MAX_INVENTORY_FILES + 10).map(|i| file(&format!("f{i}.txt"), "x")).collect();
        assert_eq!(inventory(&files).files, MAX_INVENTORY_FILES);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        let long = format!("it('{}', f);\npub fn {}() {{}}\n", "x".repeat(10_000), "y".repeat(10_000));
        let texts = [
            "",
            "#[test]",
            "#[test]\nfn",
            "#[tokio::test",
            "it(",
            "it('",
            "it('unterminated",
            "describe.",
            "func Test",
            "def test_",
            "\"\"\"",
            "\u{0}\u{1}\u{2}\u{ff}",
            "pub fn \u{0}",
            "## ",
            "#",
            &long,
        ];
        for t in texts {
            for p in ["a.rs", "a.py", "a.ts", "a.go", "README.md", "a.bin"] {
                let _ = inventory(&[file(p, t)]);
            }
        }
        assert_eq!(inventory(&[]), Inventory::default());
        let big = "x".repeat(MAX_FILE_BYTES as usize + 1);
        assert!(inventory(&[file("a.rs", &big)]).public_items.is_empty());
    }
}
