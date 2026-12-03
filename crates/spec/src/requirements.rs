//! `requirements.md`: a list of requirements with stable ids.
//!
//! A requirement is a heading (`### REQ-12: Title`, or Kiro's `### Requirement 12`) whose body
//! runs to the next heading of the same or a higher level, or a bullet (`- REQ-12: WHEN … THE
//! SYSTEM SHALL …`) with its indented continuation lines. Ids are `REQ-<number>`; the number is
//! what identifies the requirement, whatever else changes.

use std::collections::BTreeMap;

use crate::hash::fingerprint;
use crate::markdown::{self, Line};
use crate::model::{Diagnostic, EarsKind, Evidence, Requirement, Severity};
use crate::{MAX_REQUIREMENTS, MAX_TEXT_CHARS};

/// What `requirements.md` parsed into.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RequirementsDoc {
    /// The first level-1 heading that is not a requirement.
    pub title: Option<String>,
    pub requirements: Vec<Requirement>,
    pub diagnostics: Vec<Diagnostic>,
}

const FILE: &str = "requirements.md";

/// Where a requirement starts and how it is written.
struct Start {
    index: usize,
    /// Heading level; 0 for the bullet form.
    level: u8,
    number: u32,
    /// Heading: the rest of the heading. Bullet: the first line of the text.
    rest: String,
    /// Tagged `[inferred]`.
    inferred: bool,
}

/// The tag that marks a requirement an agent drafted and no human has confirmed yet.
pub(crate) const INFERRED_TAG: &str = "[inferred]";
/// Most evidence lines kept per requirement, and the longest path and symbol.
const MAX_EVIDENCE: usize = 20;
const MAX_EVIDENCE_PATH: usize = 512;
const MAX_EVIDENCE_SYMBOL: usize = 200;

/// `s` without a leading `[inferred]` (any case).
fn strip_tag(s: &str) -> Option<&str> {
    markdown::strip_prefix_ci(s, INFERRED_TAG)
}

/// `s` without a trailing `[inferred]` (any case) and the whitespace before it.
fn strip_trailing_tag(s: &str) -> Option<&str> {
    let t = s.trim_end();
    let from = t.len().checked_sub(INFERRED_TAG.len())?;
    let tail = t.get(from..)?;
    tail.eq_ignore_ascii_case(INFERRED_TAG).then(|| t.get(..from).unwrap_or_default().trim_end())
}

/// Byte range of the `[inferred]` tag in a requirement's first line (heading or bullet), with the
/// whitespace before it, or `None` when the line carries none. Mirrors where the parser reads it.
pub(crate) fn tag_span(line: &str) -> Option<(usize, usize)> {
    let base = line.as_ptr() as usize;
    let off = |sub: &str| (sub.as_ptr() as usize).checked_sub(base);
    let heading = markdown::heading(line).map(|(_, h)| h);
    let content = heading.or_else(|| markdown::bullet(line))?;
    let prefix = ref_prefix(content);
    if prefix.is_empty() {
        return None;
    }
    let prefix_end = off(prefix)?.checked_add(prefix.len())?;
    let after = line.get(prefix_end..)?;
    let skipped = after.len().saturating_sub(after.trim_start_matches(['*', '_']).trim_start().len());
    let tag_at = if strip_tag(after.get(skipped..)?).is_some() {
        prefix_end.checked_add(skipped)?
    } else if heading.is_some() {
        let end = off(content)?.checked_add(content.len())?;
        let from = end.checked_sub(INFERRED_TAG.len())?;
        if from < prefix_end || !line.get(from..end)?.eq_ignore_ascii_case(INFERRED_TAG) {
            return None;
        }
        from
    } else {
        return None;
    };
    let tag_end = tag_at.checked_add(INFERRED_TAG.len())?;
    let start = line.get(..tag_at)?.trim_end().len().max(prefix_end);
    Some((start, tag_end))
}

/// `- Evidence: path` / `- Evidence: path: symbol` → the entry. Malformed or over-long entries
/// are `None`.
fn parse_evidence(line: &str) -> Option<Evidence> {
    let item = markdown::bullet(line)?.trim_start();
    let rest = markdown::strip_prefix_ci(item, "Evidence:")?.trim();
    let (path, symbol) = match rest.split_once(": ") {
        Some((p, s)) => (p.trim(), s.trim()),
        None => (rest, ""),
    };
    if path.is_empty() || path.chars().count() > MAX_EVIDENCE_PATH || symbol.chars().count() > MAX_EVIDENCE_SYMBOL {
        return None;
    }
    Some(Evidence { path: path.to_string(), symbol: (!symbol.is_empty()).then(|| symbol.to_string()) })
}

/// Whether `line` is a well-formed evidence line.
pub(crate) fn is_evidence_line(line: &str) -> bool {
    parse_evidence(line).is_some()
}

/// `REQ-12: Title` / `Requirement 12 - Title` → `(12, "Title")`. The prefix must be followed by
/// digits and then the end or a non-alphanumeric character (`REQ-12b` is not a requirement).
fn parse_ref(text: &str) -> Option<(u32, String, bool)> {
    let t = text.trim_start_matches(['*', '_']).trim_start();
    let rest = markdown::strip_prefix_ci(t, "REQ-")
        .or_else(|| markdown::strip_prefix_ci(t, "REQ "))
        .or_else(|| markdown::strip_prefix_ci(t, "Requirement "))?;
    let digits = rest.chars().take_while(char::is_ascii_digit).count();
    if digits == 0 || digits > 9 {
        return None;
    }
    let number: u32 = rest.get(..digits)?.parse().ok()?;
    let after = rest.get(digits..)?;
    if after.chars().next().is_some_and(char::is_alphanumeric) {
        return None;
    }
    // The tag directly follows the id (`REQ-4 [inferred]: …`).
    let (after, inferred) = match strip_tag(after.trim_start_matches(['*', '_']).trim_start()) {
        Some(r) => (r, true),
        None => (after, false),
    };
    let title =
        after.trim_start_matches(|c: char| c.is_whitespace() || matches!(c, ':' | '-' | '–' | '—' | '.' | '*' | '_'));
    Some((number, title.trim().to_string(), inferred))
}

/// The reference as written at the start of `text` (`REQ-12`, `Requirement 12`), without the
/// emphasis around it; empty when `text` does not start with one.
pub(crate) fn ref_prefix(text: &str) -> &str {
    let t = text.trim_start_matches(['*', '_']).trim_start();
    let lead = ["REQ-", "REQ ", "Requirement "]
        .iter()
        .find(|p| markdown::strip_prefix_ci(t, p).is_some())
        .map_or(0, |p| p.len());
    let digits = t.get(lead..).unwrap_or_default().chars().take_while(char::is_ascii_digit).count();
    if lead == 0 || digits == 0 { "" } else { t.get(..lead.saturating_add(digits)).unwrap_or_default() }
}

/// The EARS template a sentence follows.
pub fn ears_kind(text: &str) -> EarsKind {
    let words: Vec<&str> = text.split(|c: char| !c.is_alphanumeric()).filter(|w| !w.is_empty()).collect();
    if !words.contains(&"SHALL") {
        return EarsKind::Unstructured;
    }
    let has = |w: &str| words.contains(&w);
    let triggers = ["WHEN", "WHILE", "WHERE"].iter().filter(|w| has(w)).count();
    if triggers > 1 {
        EarsKind::Complex
    } else if has("IF") && has("THEN") {
        EarsKind::Unwanted
    } else if has("WHEN") {
        EarsKind::EventDriven
    } else if has("WHILE") {
        EarsKind::StateDriven
    } else if has("WHERE") {
        EarsKind::Optional
    } else {
        EarsKind::Ubiquitous
    }
}

/// Parse `requirements.md`. Never fails: problems come back as diagnostics.
pub fn parse_requirements(text: &str) -> RequirementsDoc {
    let lines = markdown::lines(text);
    let mut doc = RequirementsDoc::default();

    let mut starts: Vec<Start> = Vec::new();
    for (index, l) in lines.iter().enumerate() {
        if l.fenced {
            continue;
        }
        if let Some((level, h)) = markdown::heading(l.text) {
            match parse_ref(h) {
                Some((number, rest, inferred)) => {
                    // In a heading the tag may also trail it (`## REQ-4: Title [inferred]`).
                    let (rest, trailing) = match strip_trailing_tag(&rest) {
                        Some(r) => (r.to_string(), true),
                        None => (rest, false),
                    };
                    starts.push(Start { index, level, number, rest, inferred: inferred || trailing });
                }
                None if level == 1 && doc.title.is_none() && !h.is_empty() => doc.title = Some(h.to_string()),
                None => {}
            }
        } else if let Some((number, rest, inferred)) = markdown::bullet(l.text).and_then(parse_ref) {
            starts.push(Start { index, level: 0, number, rest, inferred });
        }
    }

    let mut first_line: BTreeMap<u32, u32> = BTreeMap::new();
    for (n, start) in starts.iter().enumerate() {
        if doc.requirements.len() >= MAX_REQUIREMENTS {
            let line = lines.get(start.index).map_or(0, |l| l.no);
            doc.diagnostics.push(diag(
                line,
                Severity::Warning,
                format!("more than {MAX_REQUIREMENTS} requirements: the rest are ignored"),
            ));
            break;
        }
        let next_start = starts.get(n + 1).map(|s| s.index);
        let end = body_end(&lines, start, next_start);
        let (title, body, evidence) = split(&lines, start, end);
        let line = lines.get(start.index).map_or(0, |l| l.no);
        let end_line = last_content_line(&lines, start.index, end);
        let id = format!("REQ-{}", start.number);
        if let Some(&first) = first_line.get(&start.number) {
            doc.diagnostics.push(diag(line, Severity::Error, format!("{id} is already defined on line {first}")));
            continue;
        }
        first_line.insert(start.number, line);
        if body.trim().is_empty() && title.is_empty() {
            doc.diagnostics.push(diag(line, Severity::Warning, format!("{id} has no text")));
        }
        let hash = fingerprint(&[&title, &body]);
        let ears = ears_kind(&body);
        doc.requirements.push(Requirement {
            id,
            number: start.number,
            title,
            text: body,
            line,
            end_line,
            ears,
            hash,
            inferred: start.inferred,
            evidence,
        });
    }
    doc
}

fn diag(line: u32, severity: Severity, message: String) -> Diagnostic {
    Diagnostic { file: FILE.into(), line, severity, message }
}

/// The index just past the last line of the requirement that starts at `start`.
fn body_end(lines: &[Line<'_>], start: &Start, next_start: Option<usize>) -> usize {
    let limit = next_start.unwrap_or(lines.len());
    for i in start.index.saturating_add(1)..limit {
        let Some(l) = lines.get(i) else { break };
        if l.fenced {
            continue;
        }
        if start.level > 0 {
            // A heading of the same or a higher level ends the requirement; deeper ones
            // (`#### Acceptance Criteria`) belong to it.
            if markdown::heading(l.text).is_some_and(|(level, _)| level <= start.level) {
                return i;
            }
        } else if l.text.trim().is_empty() || markdown::heading(l.text).is_some() || markdown::indent_width(l.text) == 0
        {
            // A bullet's text continues on indented lines only.
            return i;
        }
    }
    limit
}

/// Title, text and evidence of the requirement spanning `lines[start.index..end]`. Evidence
/// lines are metadata: they are not part of the text.
fn split(lines: &[Line<'_>], start: &Start, end: usize) -> (String, String, Vec<Evidence>) {
    let mut evidence: Vec<Evidence> = Vec::new();
    let body_from = start.index.saturating_add(1);
    let mut body: Vec<&str> = Vec::new();
    if start.level == 0 && !start.rest.is_empty() {
        body.push(start.rest.as_str());
    }
    for l in lines.get(body_from..end).unwrap_or_default() {
        if !l.fenced
            && let Some(e) = parse_evidence(l.text)
        {
            if evidence.len() < MAX_EVIDENCE {
                evidence.push(e);
            }
            continue;
        }
        body.push(l.text.trim_end());
    }
    let joined = body.join("\n");
    let text: String = joined.trim_matches(|c| c == '\n' || c == '\r').trim().chars().take(MAX_TEXT_CHARS).collect();
    let title = if start.level == 0 { String::new() } else { start.rest.chars().take(200).collect() };
    (title, dedent(&text), evidence)
}

/// Remove the indentation the lines share (a bullet's continuation lines are indented).
fn dedent(text: &str) -> String {
    let common = text.lines().skip(1).filter(|l| !l.trim().is_empty()).map(markdown::indent_width).min().unwrap_or(0);
    if common == 0 {
        return text.to_string();
    }
    let mut out = String::new();
    for (i, l) in text.lines().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        let skip = if i == 0 { 0 } else { l.chars().take(common).take_while(|c| c.is_whitespace()).count() };
        out.extend(l.chars().skip(skip));
    }
    out
}

fn last_content_line(lines: &[Line<'_>], from: usize, end: usize) -> u32 {
    (from..end)
        .rev()
        .filter_map(|i| lines.get(i))
        .find(|l| !l.text.trim().is_empty())
        .or_else(|| lines.get(from))
        .map_or(0, |l| l.no)
}

#[cfg(test)]
mod tests {
    use super::*;

    const KIRO: &str = "# Requirements: Login\n\n\
### Requirement 1\n\n**User Story:** As a user, I want to sign in.\n\n#### Acceptance Criteria\n\n\
1. WHEN the user submits valid credentials THEN the system SHALL open a session\n\n\
### REQ-2: Lockout\nIF there are five failures THEN THE SYSTEM SHALL lock the account.\n\n\
## Notes\nnothing here\n";

    #[test]
    fn reads_headings_titles_bodies_and_lines() {
        let doc = parse_requirements(KIRO);
        assert_eq!(doc.title.as_deref(), Some("Requirements: Login"));
        assert_eq!(doc.requirements.len(), 2);
        let r1 = &doc.requirements[0];
        assert_eq!((r1.id.as_str(), r1.number, r1.line), ("REQ-1", 1, 3));
        assert!(r1.text.contains("Acceptance Criteria"), "deeper headings stay in the body: {r1:?}");
        assert!(r1.text.contains("open a session"));
        let r2 = &doc.requirements[1];
        assert_eq!((r2.id.as_str(), r2.title.as_str(), r2.line, r2.end_line), ("REQ-2", "Lockout", 11, 12));
        assert_eq!(r2.ears, EarsKind::Unwanted);
        assert!(!r2.text.contains("Notes"), "a same-level heading ends the requirement");
        assert!(doc.diagnostics.is_empty(), "{:?}", doc.diagnostics);
    }

    #[test]
    fn bullets_continue_on_indented_lines() {
        let doc = parse_requirements(
            "- **REQ-7:** WHEN a file is saved THE SYSTEM SHALL\n  format it.\n- REQ-8 THE SYSTEM SHALL log.\n\nplain\n",
        );
        let ids: Vec<_> = doc.requirements.iter().map(|r| (r.id.as_str(), r.text.as_str())).collect();
        assert_eq!(
            ids,
            [("REQ-7", "WHEN a file is saved THE SYSTEM SHALL\nformat it."), ("REQ-8", "THE SYSTEM SHALL log.")]
        );
        assert_eq!(doc.requirements[0].ears, EarsKind::EventDriven);
        assert_eq!(doc.requirements[0].display_title(), "WHEN a file is saved THE SYSTEM SHALL");
    }

    #[test]
    fn duplicate_ids_are_reported_and_the_first_wins() {
        let doc = parse_requirements("## REQ-1: A\nTHE SYSTEM SHALL a.\n## REQ-1: B\nTHE SYSTEM SHALL b.\n");
        assert_eq!(doc.requirements.len(), 1);
        assert_eq!(doc.requirements[0].title, "A");
        assert_eq!(doc.diagnostics.len(), 1);
        assert_eq!(doc.diagnostics[0].severity, Severity::Error);
        assert_eq!(doc.diagnostics[0].line, 3);
    }

    #[test]
    fn code_fences_hide_requirements() {
        let doc = parse_requirements("# T\n```\n## REQ-1: not real\n```\n## REQ-2: real\nTHE SYSTEM SHALL x.\n");
        let ids: Vec<_> = doc.requirements.iter().map(|r| r.id.as_str()).collect();
        assert_eq!(ids, ["REQ-2"]);
    }

    #[test]
    fn near_misses_are_not_requirements() {
        let doc =
            parse_requirements("## REQ-12b: no\n## REQ-: no\n## Requirements overview\n## REQ-99999999999: too big\n");
        assert!(doc.requirements.is_empty(), "{:?}", doc.requirements);
    }

    #[test]
    fn ears_templates() {
        assert_eq!(ears_kind("THE SYSTEM SHALL do it"), EarsKind::Ubiquitous);
        assert_eq!(ears_kind("WHEN a THE SYSTEM SHALL b"), EarsKind::EventDriven);
        assert_eq!(ears_kind("WHILE a THE SYSTEM SHALL b"), EarsKind::StateDriven);
        assert_eq!(ears_kind("WHERE a THE SYSTEM SHALL b"), EarsKind::Optional);
        assert_eq!(ears_kind("WHILE a WHEN b THE SYSTEM SHALL c"), EarsKind::Complex);
        assert_eq!(ears_kind("IF a THEN THE SYSTEM SHALL b"), EarsKind::Unwanted);
        assert_eq!(ears_kind("when a the system shall b"), EarsKind::Unstructured, "keywords are upper case");
        assert_eq!(ears_kind("it should work"), EarsKind::Unstructured);
    }

    #[test]
    fn the_hash_ignores_layout_but_not_words() {
        let a = parse_requirements("## REQ-1: T\nTHE SYSTEM SHALL do  x.\n");
        let b = parse_requirements("## REQ-1: T\n\n   THE SYSTEM SHALL\ndo x.\n\n");
        let c = parse_requirements("## REQ-1: T\nTHE SYSTEM SHALL do y.\n");
        assert_eq!(a.requirements[0].hash, b.requirements[0].hash);
        assert_ne!(a.requirements[0].hash, c.requirements[0].hash);
    }

    #[test]
    fn hostile_input_does_not_panic() {
        for input in [
            "",
            "\0\0\0",
            "##",
            "## REQ-1",
            "- REQ-1",
            "- REQ-1\n\t\t\t",
            "```",
            "## REQ-4294967295: max\nTHE SYSTEM SHALL x.",
            "## REQ-4294967296: over",
            "## Requirement 1é: boundary\n## REQ-2é",
            "\r\n\r\n## REQ-1\r\ntext\r\n",
            "- REQ-1: é\n  é\n   é",
        ] {
            let _ = parse_requirements(input);
        }
        let many = "## REQ-1\n".repeat(10) + &"- REQ-2: x\n".repeat(5);
        assert_eq!(parse_requirements(&many).requirements.len(), 2);
        let huge: String = (1..=crate::MAX_REQUIREMENTS + 50).map(|n| format!("## REQ-{n}\nx\n")).collect();
        let doc = parse_requirements(&huge);
        assert_eq!(doc.requirements.len(), crate::MAX_REQUIREMENTS);
        assert!(doc.diagnostics.iter().any(|d| d.message.contains("ignored")));
    }

    #[test]
    fn long_text_is_capped() {
        let long = "word ".repeat(crate::MAX_TEXT_CHARS);
        let doc = parse_requirements(&format!("## REQ-1: T\n{long}\n"));
        assert!(doc.requirements[0].text.chars().count() <= crate::MAX_TEXT_CHARS);
    }
}

#[cfg(test)]
mod inferred_tests {
    use super::*;

    fn one(text: &str) -> Requirement {
        parse_requirements(text).requirements.into_iter().next().unwrap()
    }

    #[test]
    fn the_tag_in_heading_form_trails_the_heading() {
        let r = one("## REQ-4: Lockout [inferred]\nTHE SYSTEM SHALL lock.\n");
        assert!(r.inferred);
        assert_eq!(r.title, "Lockout");
        assert_eq!(r.text, "THE SYSTEM SHALL lock.");
        let r = one("### REQ-4 [INFERRED]\nx\n");
        assert!(r.inferred);
        assert_eq!(r.title, "");
        assert!(one("## REQ-4: Lockout [Inferred] ##\nx\n").inferred);
        assert!(!one("## REQ-4: Lockout\nx\n").inferred);
        assert!(!one("## REQ-4: Lockout [inferred] more\nx\n").inferred, "only a trailing tag counts in a title");
    }

    #[test]
    fn the_tag_in_bullet_form_follows_the_id() {
        let r = one("- REQ-4 [inferred]: WHEN a THE SYSTEM SHALL b.\n  more\n");
        assert!(r.inferred);
        assert_eq!(r.text, "WHEN a THE SYSTEM SHALL b.\nmore");
        assert!(one("- **REQ-4** [Inferred]: THE SYSTEM SHALL b.\n").inferred);
        assert!(!one("- REQ-4: THE SYSTEM SHALL b [inferred].\n").inferred);
    }

    #[test]
    fn the_tag_is_not_part_of_the_hash() {
        let plain = one("## REQ-4: Lockout\nTHE SYSTEM SHALL lock.\n");
        let heading = one("## REQ-4: Lockout [inferred]\nTHE SYSTEM SHALL lock.\n");
        assert_eq!(plain.hash, heading.hash);
        let a = one("- REQ-4: THE SYSTEM SHALL lock.\n");
        let b = one("- REQ-4 [inferred]: THE SYSTEM SHALL lock.\n");
        assert_eq!(a.hash, b.hash);
        assert_eq!(a.text, b.text);
    }

    #[test]
    fn evidence_lines_are_metadata() {
        let src = "## REQ-1: A\nTHE SYSTEM SHALL a.\n- Evidence: src/auth.rs\n- evidence: src/lock.rs: fn sign_in(user: &str)\n  - Evidence: a b/c.rs:  Type \n";
        let r = one(src);
        assert_eq!(r.text, "THE SYSTEM SHALL a.");
        assert_eq!(
            r.evidence,
            [
                Evidence { path: "src/auth.rs".into(), symbol: None },
                Evidence { path: "src/lock.rs".into(), symbol: Some("fn sign_in(user: &str)".into()) },
                Evidence { path: "a b/c.rs".into(), symbol: Some("Type".into()) },
            ]
        );
        let bare = one("## REQ-1: A\nTHE SYSTEM SHALL a.\n");
        assert_eq!(r.hash, bare.hash, "evidence is not wording");
        assert!(bare.evidence.is_empty());
    }

    #[test]
    fn evidence_in_bullet_form_and_malformed_evidence() {
        let r = one("- REQ-1: THE SYSTEM SHALL a.\n  - Evidence: src/a.rs: fn a\n- REQ-2: x\n");
        assert_eq!(r.evidence.len(), 1);
        assert_eq!(r.text, "THE SYSTEM SHALL a.");
        let r = one("## REQ-1\n- Evidence:\n- Evidence:   \nEvidence: no bullet\n");
        assert!(r.evidence.is_empty(), "{:?}", r.evidence);
        assert!(r.text.contains("no bullet"));
    }

    #[test]
    fn evidence_is_capped() {
        let many: String = (0..30).map(|n| format!("- Evidence: f{n}.rs\n")).collect();
        let r = one(&format!("## REQ-1\nx\n{many}"));
        assert_eq!(r.evidence.len(), 20);
        assert_eq!(r.evidence[19].path, "f19.rs");
        assert_eq!(r.text, "x", "the surplus lines are metadata too");
        let long_path = "p".repeat(513);
        let long_sym = "s".repeat(201);
        let ok_path = "p".repeat(512);
        let ok_sym = "s".repeat(200);
        let r = one(&format!(
            "## REQ-1\nx\n- Evidence: {long_path}\n- Evidence: a.rs: {long_sym}\n- Evidence: {ok_path}: {ok_sym}\n"
        ));
        assert_eq!(r.evidence.len(), 1);
        assert_eq!(r.evidence[0].path.len(), 512);
    }

    #[test]
    fn evidence_in_a_code_fence_is_ignored() {
        let r = one("## REQ-1\nx\n```\n- Evidence: src/a.rs\n```\n");
        assert!(r.evidence.is_empty());
        assert!(r.text.contains("- Evidence: src/a.rs"));
    }

    #[test]
    fn odd_input_does_not_panic() {
        for input in [
            "## REQ-1 [inferred]",
            "## REQ-1: [inferred]",
            "- REQ-1 [inferred]",
            "- REQ-1 [inferred",
            "## REQ-1 [INFERRÉD]\n- Evidence: é: é\n",
            "## REQ-1\n- Evidence: \u{0}\n- Evidence: é: ",
            "- Evidence: x\n## REQ-1\n",
        ] {
            let _ = parse_requirements(input);
        }
        let huge = format!("## REQ-1\n- Evidence: {}\n", "é".repeat(100_000));
        assert!(one(&huge).evidence.is_empty());
        assert!(one("## REQ-1 [inferred] [inferred]\n").inferred);
        assert_eq!(tag_span(""), None);
        assert_eq!(tag_span("## REQ-1 [inferred]"), Some((8, 19)));
        assert_eq!(tag_span("é## REQ-1 [inferred]"), None);
    }
}
