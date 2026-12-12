//! Change Signature for Rust functions: parse a function's signature and its calls from source
//! text, and rewrite both for a new parameter list and return type.
//!
//! rust-analyzer has no change-signature refactoring, so the engine does it: the server finds the
//! function and its callers (call hierarchy), this module edits the text. Parameters keep their
//! names (renaming one would have to rename its uses in the body: use Rename for that); their
//! types, order and the return type change, parameters are added (calls pass the given default
//! value) and removed (calls drop the argument). Offsets are byte offsets into the text.

use std::ops::Range;

use serde::{Deserialize, Serialize};

/// One parameter of the signature as written (`pattern: type`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Param {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
}

/// A parsed function signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Signature {
    pub name: String,
    /// `&self`, `&mut self`, `self: Box<Self>`, …
    pub self_param: Option<String>,
    pub params: Vec<Param>,
    /// The return type, empty for `()` written as nothing.
    pub ret: String,
}

impl Signature {
    /// `fn name(params) -> ret` for display.
    pub fn render(&self, params: &[Param], ret: &str) -> String {
        format!("fn {}({}){}", self.name, param_list(self.self_param.as_deref(), params), ret_text(ret))
    }
}

/// One parameter of the new signature.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct NewParam {
    pub name: String,
    #[serde(rename = "type")]
    pub ty: String,
    /// The index of the existing parameter (not counting `self`) it is; `None` for a new one.
    #[serde(default)]
    pub from: Option<usize>,
    /// What calls pass for a new parameter.
    #[serde(default)]
    pub default: String,
}

/// The new parameters and return type.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignatureChange {
    pub params: Vec<NewParam>,
    pub ret: String,
}

impl SignatureChange {
    /// The change that keeps `sig` as it is.
    pub fn unchanged(sig: &Signature) -> Self {
        Self {
            params: sig
                .params
                .iter()
                .enumerate()
                .map(|(i, p)| NewParam {
                    name: p.name.clone(),
                    ty: p.ty.clone(),
                    from: Some(i),
                    default: String::new(),
                })
                .collect(),
            ret: sig.ret.clone(),
        }
    }

    /// Why the change cannot be made, if it cannot.
    pub fn validate(&self, sig: &Signature) -> Result<(), String> {
        let mut seen = std::collections::BTreeSet::new();
        for p in &self.params {
            let name = p.name.trim();
            match p.from {
                Some(i) => {
                    let old = sig.params.get(i).ok_or_else(|| format!("there is no parameter {}", i + 1))?;
                    if name != old.name {
                        return Err(format!(
                            "parameter `{}` cannot be renamed here: use Refactor › Rename on it",
                            old.name
                        ));
                    }
                    if !seen.insert(i) {
                        return Err(format!("parameter `{}` appears twice", old.name));
                    }
                }
                None => {
                    if !is_pattern_name(name) {
                        return Err(format!("`{name}` is not a parameter name"));
                    }
                    if p.default.trim().is_empty() {
                        return Err(format!("give the value calls pass for the new parameter `{name}`"));
                    }
                }
            }
            if p.ty.trim().is_empty() {
                return Err(format!("give the type of parameter `{name}`"));
            }
        }
        let mut names = std::collections::BTreeSet::new();
        for p in &self.params {
            let n = p.name.trim();
            if n != "_" && !names.insert(n) {
                return Err(format!("two parameters are named `{n}`"));
            }
        }
        Ok(())
    }

    fn params(&self) -> Vec<Param> {
        self.params.iter().map(|p| Param { name: p.name.trim().into(), ty: p.ty.trim().into() }).collect()
    }
}

fn is_pattern_name(name: &str) -> bool {
    let name = name.strip_prefix("mut ").map(str::trim_start).unwrap_or(name);
    is_ident(name)
}

fn is_ident(name: &str) -> bool {
    let name = name.strip_prefix("r#").unwrap_or(name);
    let mut chars = name.chars();
    chars.next().is_some_and(|c| c.is_alphabetic() || c == '_') && chars.all(|c| c.is_alphanumeric() || c == '_')
}

fn param_list(self_param: Option<&str>, params: &[Param]) -> String {
    self_param
        .map(str::to_string)
        .into_iter()
        .chain(params.iter().map(|p| format!("{}: {}", p.name, p.ty)))
        .collect::<Vec<_>>()
        .join(", ")
}

fn ret_text(ret: &str) -> String {
    let ret = ret.trim();
    if ret.is_empty() || ret == "()" { String::new() } else { format!(" -> {ret}") }
}

// ---------------------------------------------------------------- scanning

/// The end of the identifier starting at `at`.
fn ident_end(text: &str, at: usize) -> usize {
    let rest = text.get(at..).unwrap_or("");
    let rest_ident = rest.strip_prefix("r#").unwrap_or(rest);
    let skipped = rest.len() - rest_ident.len();
    at + skipped
        + rest_ident
            .char_indices()
            .find(|(_, c)| !(c.is_alphanumeric() || *c == '_'))
            .map_or(rest_ident.len(), |(i, _)| i)
}

fn skip_ws(text: &str, mut at: usize) -> usize {
    let b = text.as_bytes();
    loop {
        while b.get(at).is_some_and(|c| c.is_ascii_whitespace()) {
            at += 1;
        }
        if text.get(at..).is_some_and(|r| r.starts_with("//")) {
            at = text.get(at..).and_then(|r| r.find('\n')).map_or(text.len(), |n| at + n);
        } else if text.get(at..).is_some_and(|r| r.starts_with("/*")) {
            at = text.get(at + 2..).and_then(|r| r.find("*/")).map_or(text.len(), |n| at + 2 + n + 2);
        } else {
            return at;
        }
    }
}

/// The byte after a literal or comment starting at `at`, or `None` if none starts there.
fn skip_literal(text: &str, at: usize) -> Option<usize> {
    let b = text.as_bytes();
    let rest = text.get(at..)?;
    if rest.starts_with("//") || rest.starts_with("/*") {
        return Some(skip_ws(text, at).max(at + 1));
    }
    // Raw strings: r"…", r#"…"#, br"…".
    let raw = rest.strip_prefix('b').unwrap_or(rest);
    if let Some(after_r) = raw.strip_prefix('r') {
        let hashes = after_r.len() - after_r.trim_start_matches('#').len();
        if after_r.get(hashes..).is_some_and(|r| r.starts_with('"')) {
            let open = at + (rest.len() - after_r.len()) + hashes + 1;
            let close = format!("\"{}", "#".repeat(hashes));
            return Some(text.get(open..)?.find(&close).map_or(text.len(), |n| open + n + close.len()));
        }
    }
    let quoted = rest.strip_prefix('b').unwrap_or(rest);
    let start = at + (rest.len() - quoted.len());
    match b.get(start) {
        Some(b'"') => {
            let mut i = start + 1;
            while let Some(&c) = b.get(i) {
                match c {
                    b'\\' => i += 2,
                    b'"' => return Some(i + 1),
                    _ => i += 1,
                }
            }
            Some(text.len())
        }
        Some(b'\'') => {
            // A char literal ('x', '\n', '\u{..}'), else a lifetime ('a).
            if b.get(start + 1) == Some(&b'\\') {
                let mut i = start + 2;
                while b.get(i).is_some_and(|c| *c != b'\'') {
                    i += 1;
                }
                return Some((i + 1).min(text.len()));
            }
            let ch_len = text.get(start + 1..)?.chars().next()?.len_utf8();
            if b.get(start + 1 + ch_len) == Some(&b'\'') { Some(start + 2 + ch_len) } else { None }
        }
        _ => None,
    }
}

/// The byte of the bracket closing the one at `open`. With `angles`, `<…>` nest too (types).
fn matching(text: &str, open: usize, angles: bool) -> Option<usize> {
    let b = text.as_bytes();
    let mut stack: Vec<u8> = Vec::new();
    let mut i = open;
    while i < b.len() {
        if let Some(next) = skip_literal(text, i) {
            i = next;
            continue;
        }
        let c = *b.get(i)?;
        match c {
            b'(' | b'[' | b'{' => stack.push(c),
            b'<' if angles => stack.push(c),
            b'>' if angles && i > 0 && b.get(i - 1) == Some(&b'-') => {}
            b')' | b']' | b'}' | b'>' => {
                if c == b'>' && !angles {
                    i += 1;
                    continue;
                }
                let want = match c {
                    b')' => b'(',
                    b']' => b'[',
                    b'}' => b'{',
                    _ => b'<',
                };
                // A stray `>` inside parentheses of a type (`Fn() -> T`) was handled above;
                // anything else unbalanced ends the scan.
                if stack.last() != Some(&want) {
                    return None;
                }
                stack.pop();
                if stack.is_empty() {
                    return Some(i);
                }
            }
            _ => {}
        }
        i += 1;
    }
    None
}

/// Split `range` of `text` at commas outside brackets; empty pieces (a trailing comma) dropped.
fn split_top(text: &str, range: Range<usize>, angles: bool) -> Vec<Range<usize>> {
    let b = text.as_bytes();
    let mut out = Vec::new();
    let mut depth = 0usize;
    let mut start = range.start;
    let mut i = range.start;
    while i < range.end {
        if let Some(next) = skip_literal(text, i) {
            i = next;
            continue;
        }
        match b.get(i) {
            Some(b'(' | b'[' | b'{') => depth += 1,
            Some(b'<') if angles => depth += 1,
            Some(b'>') if angles && i > 0 && b.get(i - 1) == Some(&b'-') => {}
            Some(b')' | b']' | b'}') => depth = depth.saturating_sub(1),
            Some(b'>') if angles => depth = depth.saturating_sub(1),
            Some(b',') if depth == 0 => {
                out.push(start..i);
                start = i + 1;
            }
            _ => {}
        }
        i += 1;
    }
    out.push(start..range.end.min(text.len()));
    out.into_iter().map(|r| trim_range(text, r)).filter(|r| r.start < r.end).collect()
}

fn trim_range(text: &str, r: Range<usize>) -> Range<usize> {
    let piece = text.get(r.clone()).unwrap_or("");
    let lead = piece.len() - piece.trim_start().len();
    let trail = piece.len() - piece.trim_end().len();
    (r.start + lead)..(r.end - trail).max(r.start + lead)
}

/// The byte of the `:` between a parameter's pattern and type (not part of `::`).
fn type_colon(piece: &str) -> Option<usize> {
    let b = piece.as_bytes();
    let mut depth = 0usize;
    let mut i = 0;
    while i < b.len() {
        match b.get(i) {
            Some(b'(' | b'[' | b'{' | b'<') => depth += 1,
            Some(b')' | b']' | b'}' | b'>') => depth = depth.saturating_sub(1),
            Some(b':') if depth == 0 => {
                if b.get(i + 1) == Some(&b':') {
                    i += 2;
                    continue;
                }
                return Some(i);
            }
            _ => {}
        }
        i += 1;
    }
    None
}

fn is_self_param(piece: &str) -> bool {
    let head = piece.split(':').next().unwrap_or("").trim();
    let head = head.trim_start_matches('&').trim_start();
    let head = if head.starts_with('\'') { head.split_once(' ').map_or("", |(_, r)| r).trim_start() } else { head };
    let head = head.strip_prefix("mut ").map(str::trim_start).unwrap_or(head);
    head == "self"
}

// ---------------------------------------------------------------- the signature

/// Where the parts of a definition are.
#[derive(Clone, Debug, PartialEq, Eq)]
struct DefSpans {
    /// Inside the parentheses.
    params: Range<usize>,
    /// From after `)` to the end of the return type (empty at `)` when there is none).
    ret: Range<usize>,
}

/// Parse the signature of the function whose name starts at byte `name_at`.
pub fn parse_signature(text: &str, name_at: usize) -> Result<Signature, String> {
    parse_def(text, name_at).map(|(sig, _)| sig)
}

fn parse_def(text: &str, name_at: usize) -> Result<(Signature, DefSpans), String> {
    let not_fn = || "the caret is not on a function".to_string();
    let end = ident_end(text, name_at);
    if end == name_at {
        return Err(not_fn());
    }
    // `fn` must come right before the name.
    let before = text.get(..name_at).ok_or_else(not_fn)?.trim_end();
    if !before.ends_with("fn")
        || before[..before.len() - 2].chars().last().is_some_and(|c| c.is_alphanumeric() || c == '_')
    {
        return Err(not_fn());
    }
    let name = text.get(name_at..end).unwrap_or("").to_string();
    let mut at = skip_ws(text, end);
    if text.as_bytes().get(at) == Some(&b'<') {
        at = skip_ws(text, matching(text, at, true).ok_or("unbalanced generic parameters")? + 1);
    }
    if text.as_bytes().get(at) != Some(&b'(') {
        return Err(format!("cannot find the parameters of `{name}`"));
    }
    let close = matching(text, at, true).ok_or_else(|| format!("unbalanced parameters of `{name}`"))?;
    let params_range = (at + 1)..close;
    let mut self_param = None;
    let mut params = Vec::new();
    for (i, r) in split_top(text, params_range.clone(), true).into_iter().enumerate() {
        let piece = text.get(r).unwrap_or("").trim();
        if i == 0 && is_self_param(piece) {
            self_param = Some(piece.to_string());
            continue;
        }
        if piece.starts_with("#[") {
            return Err("parameters with attributes are not supported".into());
        }
        let colon = type_colon(piece).ok_or_else(|| format!("cannot read parameter `{piece}`"))?;
        params.push(Param {
            name: piece.get(..colon).unwrap_or("").trim().to_string(),
            ty: piece.get(colon + 1..).unwrap_or("").trim().to_string(),
        });
    }
    // The return type runs to the body, `where` or `;` at depth 0.
    let after = close + 1;
    let arrow = skip_ws(text, after);
    let (ret, ret_range) = if text.get(arrow..).is_some_and(|r| r.starts_with("->")) {
        let start = skip_ws(text, arrow + 2);
        let b = text.as_bytes();
        let mut depth = 0usize;
        let mut i = start;
        while i < b.len() {
            if let Some(next) = skip_literal(text, i) {
                i = next;
                continue;
            }
            let c = b.get(i).copied().unwrap_or(b';');
            match c {
                b'(' | b'[' | b'<' => depth += 1,
                b'>' if i > 0 && b.get(i - 1) == Some(&b'-') => {}
                b')' | b']' | b'>' => depth = depth.saturating_sub(1),
                b'{' | b';' if depth == 0 => break,
                b'w' if depth == 0
                    && text.get(i..).is_some_and(|r| r.starts_with("where"))
                    && !b.get(i + 5).is_some_and(|c| c.is_ascii_alphanumeric() || *c == b'_')
                    && i > 0
                    && b.get(i - 1).is_some_and(u8::is_ascii_whitespace) =>
                {
                    break;
                }
                _ => {}
            }
            i += 1;
        }
        let r = trim_range(text, start..i);
        (text.get(r.clone()).unwrap_or("").to_string(), after..r.end)
    } else {
        (String::new(), after..after)
    };
    Ok((Signature { name, self_param, params, ret }, DefSpans { params: params_range, ret: ret_range }))
}

// ---------------------------------------------------------------- calls

/// A call of the function: where its arguments are and whether it is `receiver.name(…)`.
#[derive(Clone, Debug, PartialEq, Eq)]
struct CallSpans {
    args: Range<usize>,
    method: bool,
}

/// The call whose callee name starts at `name_at`; `None` when the name is not called there
/// (a function pointer, an import).
fn parse_call(text: &str, name_at: usize) -> Option<CallSpans> {
    let end = ident_end(text, name_at);
    if end == name_at {
        return None;
    }
    let mut at = skip_ws(text, end);
    if text.get(at..).is_some_and(|r| r.starts_with("::")) {
        let lt = skip_ws(text, at + 2);
        if text.as_bytes().get(lt) != Some(&b'<') {
            return None;
        }
        at = skip_ws(text, matching(text, lt, true)? + 1);
    }
    if text.as_bytes().get(at) != Some(&b'(') {
        return None;
    }
    let close = matching(text, at, false)?;
    let before = text.get(..name_at).unwrap_or("").trim_end();
    Some(CallSpans { args: (at + 1)..close, method: before.ends_with('.') && !before.ends_with("..") })
}

// ---------------------------------------------------------------- rewriting

/// A place in a file the change rewrites.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Site {
    /// The definition; its name starts at this byte.
    Definition(usize),
    /// A call; the callee name starts at this byte.
    Call(usize),
}

impl Site {
    fn at(self) -> usize {
        match self {
            Self::Definition(a) | Self::Call(a) => a,
        }
    }
}

/// What rewriting a file did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Rewrite {
    pub text: String,
    pub calls: usize,
    /// Call sites left as they were (not a call of the name, or too few arguments), as byte
    /// offsets into the original text.
    pub skipped: Vec<usize>,
}

/// Rewrite the definition and calls among `sites` in `text`.
pub fn rewrite(text: &str, sig: &Signature, change: &SignatureChange, sites: &[Site]) -> Result<Rewrite, String> {
    change.validate(sig)?;
    let mut sites = sites.to_vec();
    sites.sort_by_key(|s| std::cmp::Reverse(s.at()));
    sites.dedup();
    let mut out = text.to_string();
    let mut report = Rewrite::default();
    let params = change.params();
    // Last first: an edit never moves the sites before it, and a call nested in another's
    // arguments is rewritten before the outer call reads them.
    for site in sites {
        if text.get(site.at()..ident_end(text, site.at())) != Some(sig.name.as_str()) {
            report.skipped.push(site.at());
            continue;
        }
        match site {
            Site::Definition(at) => {
                let (_, spans) = parse_def(&out, at)?;
                let new_ret = ret_text(&change.ret);
                out.replace_range(spans.ret.clone(), &new_ret);
                out.replace_range(spans.params.clone(), &param_list(sig.self_param.as_deref(), &params));
            }
            Site::Call(at) => {
                let Some(call) = parse_call(&out, at) else {
                    report.skipped.push(at);
                    continue;
                };
                let args: Vec<String> = split_top(&out, call.args.clone(), false)
                    .into_iter()
                    .map(|r| out.get(r).unwrap_or("").to_string())
                    .collect();
                let Some(new_args) = call_args(&args, call.method, sig.self_param.is_some(), change) else {
                    report.skipped.push(at);
                    continue;
                };
                // Keep a multi-line argument list's layout when nothing changed.
                if new_args != args {
                    out.replace_range(call.args.clone(), &new_args.join(", "));
                }
                report.calls += 1;
            }
        }
    }
    report.skipped.reverse();
    report.text = out;
    Ok(report)
}

/// The new arguments of a call; `None` if it has too few to map.
fn call_args(args: &[String], method: bool, has_self: bool, change: &SignatureChange) -> Option<Vec<String>> {
    // `Type::method(receiver, …)` passes `self` first; `receiver.method(…)` does not.
    let offset = usize::from(has_self && !method);
    let mut out: Vec<String> = args.get(..offset)?.to_vec();
    for p in &change.params {
        out.push(match p.from {
            Some(i) => args.get(i + offset)?.clone(),
            None => p.default.trim().to_string(),
        });
    }
    Some(out)
}

/// The smallest replacement turning `old` into `new`: `(char range in old, new text)`.
pub fn minimal_edit(old: &str, new: &str) -> Option<(Range<usize>, String)> {
    if old == new {
        return None;
    }
    let a: Vec<char> = old.chars().collect();
    let b: Vec<char> = new.chars().collect();
    let prefix = a.iter().zip(&b).take_while(|(x, y)| x == y).count();
    let max_suffix = a.len().min(b.len()) - prefix;
    let suffix = a.iter().rev().zip(b.iter().rev()).take(max_suffix).take_while(|(x, y)| x == y).count();
    let text: String = b.get(prefix..b.len() - suffix).unwrap_or(&[]).iter().collect();
    Some((prefix..a.len() - suffix, text))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn at(text: &str, needle: &str) -> usize {
        text.find(needle).unwrap()
    }

    #[test]
    fn signatures_are_parsed() {
        let t = "pub fn greet<'a, T: Into<String>>(name: &'a str, (x, y): (i32, i32), f: impl Fn(u8) -> u8) -> Result<String, Box<dyn Error>> where T: Clone {}";
        let sig = parse_signature(t, at(t, "greet")).unwrap();
        assert_eq!(sig.name, "greet");
        assert_eq!(sig.self_param, None);
        let names: Vec<_> = sig.params.iter().map(|p| (p.name.as_str(), p.ty.as_str())).collect();
        assert_eq!(names, [("name", "&'a str"), ("(x, y)", "(i32, i32)"), ("f", "impl Fn(u8) -> u8")]);
        assert_eq!(sig.ret, "Result<String, Box<dyn Error>>");

        let t = "impl S {\n    fn get(&mut self, key: &str,\n    ) -> Option<&V>;\n}";
        let sig = parse_signature(t, at(t, "get")).unwrap();
        assert_eq!(sig.self_param.as_deref(), Some("&mut self"));
        assert_eq!(sig.params, [Param { name: "key".into(), ty: "&str".into() }]);
        assert_eq!(sig.ret, "Option<&V>");

        for t in ["fn f(&'a self) {}", "fn f(mut self: Box<Self>) {}"] {
            assert!(parse_signature(t, 3).unwrap().self_param.is_some(), "{t}");
        }
        assert_eq!(parse_signature("fn main() {}", 3).unwrap().ret, "");
        assert!(parse_signature("let greet = 1;", 4).is_err());
        assert!(parse_signature("greet(x)", 0).is_err());
        assert!(parse_signature("fn broken(a: i32", 3).is_err());
        assert!(parse_signature("", 0).is_err());
        assert!(parse_signature("fn", 99).is_err());
    }

    #[test]
    fn calls_are_parsed_past_literals_and_turbofish() {
        let t = r#"x.go::<Vec<u8>>(")", ')', r"(", f(a, b)) + 1"#;
        let call = parse_call(t, at(t, "go")).unwrap();
        assert!(call.method);
        let args: Vec<_> = split_top(t, call.args, false).into_iter().map(|r| &t[r]).collect();
        assert_eq!(args, [r#"")""#, "')'", r#"r"(""#, "f(a, b)"]);
        let t = "Self::go(self, a < b, c > d)";
        let call = parse_call(t, at(t, "go")).unwrap();
        assert!(!call.method);
        assert_eq!(split_top(t, call.args, false).len(), 3);
        assert_eq!(parse_call("let p = go;", 8), None);
        assert_eq!(parse_call("use crate::go;", 11), None);
    }

    fn sig_of(t: &str, name: &str) -> Signature {
        parse_signature(t, at(t, &format!("fn {name}")) + 3).unwrap()
    }

    #[test]
    fn rewrite_reorders_adds_removes_and_retypes() {
        let t = "fn add(a: i32, b: i32, c: i32) -> i32 { a + b + c }\nfn main() { add(1, add(2, 3, 4), 5); let f = add; }\n";
        let sig = sig_of(t, "add");
        let change = SignatureChange {
            params: vec![
                NewParam { name: "c".into(), ty: "i64".into(), from: Some(2), default: String::new() },
                NewParam { name: "a".into(), ty: "i32".into(), from: Some(0), default: String::new() },
                NewParam { name: "scale".into(), ty: "f32".into(), from: None, default: "1.0".into() },
            ],
            ret: "i64".into(),
        };
        let def = at(t, "fn add") + 3;
        let first = at(t, "add(1");
        let inner = at(t, "add(2");
        let pointer = at(t, "add; }");
        let r = rewrite(
            t,
            &sig,
            &change,
            &[Site::Definition(def), Site::Call(first), Site::Call(inner), Site::Call(pointer)],
        )
        .unwrap();
        assert_eq!(
            r.text,
            "fn add(c: i64, a: i32, scale: f32) -> i64 { a + b + c }\nfn main() { add(5, 1, 1.0); let f = add; }\n"
        );
        assert_eq!(r.calls, 2);
        assert_eq!(r.skipped, [pointer]);
    }

    #[test]
    fn nested_calls_keep_their_rewritten_arguments() {
        let t = "fn f(a: i32, b: i32) -> i32 { a }\nfn main() { f(f(1, 2), 3); }\n";
        let sig = sig_of(t, "f");
        let mut change = SignatureChange::unchanged(&sig);
        change.params.swap(0, 1);
        let sites = [Site::Definition(at(t, "fn f") + 3), Site::Call(at(t, "f(f(")), Site::Call(at(t, "f(1"))];
        let r = rewrite(t, &sig, &change, &sites).unwrap();
        assert_eq!(r.text, "fn f(b: i32, a: i32) -> i32 { a }\nfn main() { f(3, f(2, 1)); }\n");
    }

    #[test]
    fn methods_keep_the_receiver() {
        let t = "impl S {\n    fn m(&self, x: u8) {}\n}\nfn main() { s.m(1); S::m(&s, 2); }\n";
        let sig = sig_of(t, "m");
        let change = SignatureChange {
            params: vec![
                NewParam { name: "y".into(), ty: "bool".into(), from: None, default: "true".into() },
                NewParam { name: "x".into(), ty: "u8".into(), from: Some(0), default: String::new() },
            ],
            ret: "String".into(),
        };
        let sites = [Site::Definition(at(t, "fn m") + 3), Site::Call(at(t, "m(1)")), Site::Call(at(t, "S::m(") + 3)];
        let r = rewrite(t, &sig, &change, &sites).unwrap();
        assert_eq!(
            r.text,
            "impl S {\n    fn m(&self, y: bool, x: u8) -> String {}\n}\nfn main() { s.m(true, 1); S::m(&s, true, 2); }\n"
        );
    }

    #[test]
    fn removing_the_return_type_and_where_clauses() {
        let t = "fn g<T>(t: T) -> Vec<T>\nwhere\n    T: Clone,\n{ vec![t] }\n";
        let sig = sig_of(t, "g");
        assert_eq!(sig.ret, "Vec<T>");
        let mut change = SignatureChange::unchanged(&sig);
        change.ret = "()".into();
        let r = rewrite(t, &sig, &change, &[Site::Definition(at(t, "fn g") + 3)]).unwrap();
        assert_eq!(r.text, "fn g<T>(t: T)\nwhere\n    T: Clone,\n{ vec![t] }\n");
    }

    #[test]
    fn invalid_changes_are_refused() {
        let t = "fn f(a: i32) {}";
        let sig = sig_of(t, "f");
        let mut change = SignatureChange::unchanged(&sig);
        change.params[0].name = "b".into();
        assert!(change.validate(&sig).unwrap_err().contains("Rename"));
        let new = |name: &str, ty: &str, default: &str| NewParam {
            name: name.into(),
            ty: ty.into(),
            from: None,
            default: default.into(),
        };
        for p in [new("x", "u8", ""), new("1x", "u8", "0"), new("x", "", "0"), new("a", "u8", "0")] {
            let mut change = SignatureChange::unchanged(&sig);
            change.params.push(p.clone());
            assert!(change.validate(&sig).is_err(), "{p:?}");
        }
        let mut change = SignatureChange::unchanged(&sig);
        change.params.push(change.params[0].clone());
        assert!(change.validate(&sig).is_err());
        let mut change = SignatureChange::unchanged(&sig);
        change.params[0].from = Some(5);
        assert!(change.validate(&sig).is_err());
    }

    #[test]
    fn calls_with_too_few_arguments_are_skipped() {
        let t = "fn f(a: i32, b: i32) {}\nfn main() { f(1); }\n";
        let sig = sig_of(t, "f");
        let mut change = SignatureChange::unchanged(&sig);
        change.params.swap(0, 1);
        let call = at(t, "f(1)");
        let r = rewrite(t, &sig, &change, &[Site::Call(call)]).unwrap();
        assert_eq!(r.text, t);
        assert_eq!(r.skipped, [call]);
    }

    #[test]
    fn minimal_edits() {
        assert_eq!(minimal_edit("abc", "abc"), None);
        assert_eq!(minimal_edit("f(a, b)", "f(b, a)"), Some((2..6, "b, a".into())));
        assert_eq!(minimal_edit("ééx", "éx"), Some((1..2, String::new())));
        assert_eq!(minimal_edit("aa", "aaa"), Some((2..2, "a".into())));
    }

    #[test]
    fn hostile_text_does_not_panic() {
        for t in [
            "fn f(",
            "fn f(a: \"",
            "fn f('",
            "fn f(a: [u8; {)",
            "fn f() -> ",
            "fn f(/* ) */ a: i32) {}",
            "fn ü(é: ü) -> ü {}",
        ] {
            for i in 0..=t.len() {
                if t.is_char_boundary(i) {
                    let _ = parse_signature(t, i);
                    let _ = parse_call(t, i);
                }
            }
        }
        let t = "fn ü(é: ü) -> ü {}";
        let sig = sig_of(t, "ü");
        assert_eq!(sig.params, [Param { name: "é".into(), ty: "ü".into() }]);
    }
}
