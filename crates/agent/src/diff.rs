//! Line diffs for review and approval views (and, later, VCS), built on `similar`.
//!
//! [`diff`] groups changes into hunks with context; changed line pairs carry word-level
//! emphasis. [`side_by_side`] pairs a hunk's deletions with its insertions for a two-column view.

use std::time::Duration;

use serde::{Deserialize, Serialize};
use similar::{Algorithm, ChangeTag, TextDiff};

/// Inline (word) emphasis is computed only for replaced blocks up to this many lines.
const MAX_INLINE_LINES: usize = 60;
/// Longest a line diff may take before falling back to a coarser result.
const DIFF_TIMEOUT: Duration = Duration::from_millis(500);

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LineTag {
    Equal,
    Insert,
    Delete,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffLine {
    pub tag: LineTag,
    /// 1-based line number in the old text.
    pub old: Option<usize>,
    /// 1-based line number in the new text.
    pub new: Option<usize>,
    /// The line without its line break.
    pub text: String,
    /// Word-level pieces `(emphasized, text)`; empty when the whole line is one piece.
    pub segments: Vec<(bool, String)>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Hunk {
    pub old_start: usize,
    pub old_len: usize,
    pub new_start: usize,
    pub new_len: usize,
    pub lines: Vec<DiffLine>,
}

impl Hunk {
    /// `@@ -a,b +c,d @@`
    pub fn header(&self) -> String {
        format!("@@ -{},{} +{},{} @@", self.old_start, self.old_len, self.new_start, self.new_len)
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiffStats {
    pub added: usize,
    pub removed: usize,
}

fn strip_eol(s: &str) -> String {
    s.strip_suffix('\n').map(|s| s.strip_suffix('\r').unwrap_or(s)).unwrap_or(s).to_string()
}

/// Hunks with `context` unchanged lines around each change.
pub fn diff(old: &str, new: &str, context: usize) -> Vec<Hunk> {
    diff_with(old, new, context, false)
}

/// [`diff`], optionally ignoring whitespace: lines that differ only in spaces, tabs or line
/// endings count as equal (and show the new side's text).
pub fn diff_with(old: &str, new: &str, context: usize, ignore_whitespace: bool) -> Vec<Hunk> {
    if !ignore_whitespace {
        let td = TextDiff::configure().algorithm(Algorithm::Patience).timeout(DIFF_TIMEOUT).diff_lines(old, new);
        let groups = td.grouped_ops(context);
        return groups.iter().filter_map(|g| hunk(g, |op, lines| emit(&td, op, (0, 0), lines))).collect();
    }
    let (old_lines, new_lines) = (split_lines(old), split_lines(new));
    let ops = blank_insensitive_ops(&old_lines, &new_lines);
    let groups = similar::group_diff_ops(ops, context);
    groups
        .iter()
        .filter_map(|g| {
            hunk(g, |op, lines| match op.tag() {
                similar::DiffTag::Replace => {
                    // Compare the replaced block's real lines: word emphasis, and lines that differ
                    // only in whitespace show as equal.
                    let a: String = old_lines.get(op.old_range()).unwrap_or_default().concat();
                    let b: String = new_lines.get(op.new_range()).unwrap_or_default().concat();
                    let td =
                        TextDiff::configure().algorithm(Algorithm::Patience).timeout(DIFF_TIMEOUT).diff_lines(&a, &b);
                    for sub in td.ops() {
                        emit(&td, sub, (op.old_range().start, op.new_range().start), lines);
                    }
                }
                _ => {
                    for (o, n) in op_pairs(op) {
                        let text = n.and_then(|i| new_lines.get(i)).or_else(|| o.and_then(|i| old_lines.get(i)));
                        lines.push(DiffLine {
                            tag: match (o, n) {
                                (Some(_), Some(_)) => LineTag::Equal,
                                (Some(_), None) => LineTag::Delete,
                                _ => LineTag::Insert,
                            },
                            old: o.map(|i| i + 1),
                            new: n.map(|i| i + 1),
                            text: text.map(|t| strip_eol(t)).unwrap_or_default(),
                            segments: Vec::new(),
                        });
                    }
                }
            })
        })
        .collect()
}

/// Build one hunk from a group of ops; `lines` emits each op's rows.
fn hunk(group: &[similar::DiffOp], mut lines_of: impl FnMut(&similar::DiffOp, &mut Vec<DiffLine>)) -> Option<Hunk> {
    let (first, last) = (group.first()?, group.last()?);
    let old_range = first.old_range().start..last.old_range().end;
    let new_range = first.new_range().start..last.new_range().end;
    let mut lines = Vec::new();
    for op in group {
        lines_of(op, &mut lines);
    }
    Some(Hunk {
        old_start: old_range.start + usize::from(!old_range.is_empty()),
        old_len: old_range.len(),
        new_start: new_range.start + usize::from(!new_range.is_empty()),
        new_len: new_range.len(),
        lines,
    })
}

/// The rows of one op of `td`, with line indices shifted by `offset` (old, new).
fn emit<'a>(
    td: &'a TextDiff<'a, 'a, 'a, str>,
    op: &similar::DiffOp,
    offset: (usize, usize),
    lines: &mut Vec<DiffLine>,
) {
    let shift = |i: Option<usize>, by: usize| i.map(|i| i + by + 1);
    let small = op.old_range().len() <= MAX_INLINE_LINES && op.new_range().len() <= MAX_INLINE_LINES;
    if small && op.tag() == similar::DiffTag::Replace {
        for ch in td.iter_inline_changes(op) {
            let segments: Vec<(bool, String)> =
                ch.iter_strings_lossy().map(|(emph, s)| (emph, strip_eol(&s))).filter(|(_, s)| !s.is_empty()).collect();
            let text: String = segments.iter().map(|(_, s)| s.as_str()).collect();
            lines.push(DiffLine {
                tag: tag(ch.tag()),
                old: shift(ch.old_index(), offset.0),
                new: shift(ch.new_index(), offset.1),
                text,
                segments,
            });
        }
    } else {
        for ch in td.iter_changes(op) {
            lines.push(DiffLine {
                tag: tag(ch.tag()),
                old: shift(ch.old_index(), offset.0),
                new: shift(ch.new_index(), offset.1),
                text: strip_eol(ch.value()),
                segments: Vec::new(),
            });
        }
    }
}

/// `(old index, new index)` of each row of a non-replace op.
fn op_pairs(op: &similar::DiffOp) -> Vec<(Option<usize>, Option<usize>)> {
    let (o, n) = (op.old_range(), op.new_range());
    match op.tag() {
        similar::DiffTag::Equal => o.zip(n).map(|(a, b)| (Some(a), Some(b))).collect(),
        similar::DiffTag::Delete => o.map(|a| (Some(a), None)).collect(),
        similar::DiffTag::Insert => n.map(|b| (None, Some(b))).collect(),
        similar::DiffTag::Replace => o.map(|a| (Some(a), None)).chain(n.map(|b| (None, Some(b)))).collect(),
    }
}

/// Lines with their line breaks (the last one may have none).
fn split_lines(text: &str) -> Vec<&str> {
    text.split_inclusive('\n').collect()
}

/// Line ops comparing lines with all whitespace removed.
fn blank_insensitive_ops(old: &[&str], new: &[&str]) -> Vec<similar::DiffOp> {
    let key = |l: &&str| l.chars().filter(|c| !c.is_whitespace()).collect::<String>();
    let (a, b): (Vec<String>, Vec<String>) = (old.iter().map(key).collect(), new.iter().map(key).collect());
    let deadline = std::time::Instant::now().checked_add(DIFF_TIMEOUT);
    similar::capture_diff_slices_deadline(Algorithm::Patience, &a, &b, deadline)
}

/// One change: a run of changed lines, as 0-based line ranges of each side. A pure insertion
/// has an empty `old` range at the line it goes before; a pure deletion an empty `new` range.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Change {
    pub old: std::ops::Range<usize>,
    pub new: std::ops::Range<usize>,
}

impl Change {
    /// Whether a 1-based diff line (old or new number) belongs to this change.
    pub fn contains(&self, line: &DiffLine) -> bool {
        match line.tag {
            LineTag::Delete => line.old.and_then(|n| n.checked_sub(1)).is_some_and(|i| self.old.contains(&i)),
            LineTag::Insert => line.new.and_then(|n| n.checked_sub(1)).is_some_and(|i| self.new.contains(&i)),
            LineTag::Equal => false,
        }
    }
}

/// The changes between two texts, in order; with `ignore_whitespace` (like
/// [`diff_with`]), whitespace-only changes are not changes. The same for any context size, so a
/// change's index is a stable handle for acting on it.
pub fn changes(old: &str, new: &str, ignore_whitespace: bool) -> Vec<Change> {
    let ops: Vec<similar::DiffOp> = if ignore_whitespace {
        blank_insensitive_ops(&split_lines(old), &split_lines(new))
    } else {
        TextDiff::configure().algorithm(Algorithm::Patience).timeout(DIFF_TIMEOUT).diff_lines(old, new).ops().to_vec()
    };
    let mut out: Vec<Change> = Vec::new();
    let mut open = false;
    for op in ops {
        if op.tag() == similar::DiffTag::Equal {
            open = false;
            continue;
        }
        match out.last_mut() {
            Some(c) if open => {
                c.old.end = op.old_range().end;
                c.new.end = op.new_range().end;
            }
            _ => out.push(Change { old: op.old_range(), new: op.new_range() }),
        }
        open = true;
    }
    out
}

/// `new` with one change undone: its lines replaced by the old side's. The lines around it are
/// equal on both sides, so the result ends like `old` when the change is at the end. A line
/// without a break (a file's last) gets one when another line now follows it.
pub fn revert_change(old: &str, new: &str, change: &Change) -> String {
    let (old_lines, new_lines) = (split_lines(old), split_lines(new));
    let start = change.new.start.min(new_lines.len());
    let end = change.new.end.clamp(start, new_lines.len());
    let eol = if new.contains("\r\n") || (!new.contains('\n') && old.contains("\r\n")) { "\r\n" } else { "\n" };
    let pieces = new_lines
        .get(..start)
        .unwrap_or_default()
        .iter()
        .chain(old_lines.get(change.old.clone()).unwrap_or_default())
        .chain(new_lines.get(end..).unwrap_or_default());
    let mut out = String::with_capacity(new.len());
    for piece in pieces {
        if !out.is_empty() && !out.ends_with('\n') {
            out.push_str(eol);
        }
        out.push_str(piece);
    }
    out
}

fn tag(t: ChangeTag) -> LineTag {
    match t {
        ChangeTag::Equal => LineTag::Equal,
        ChangeTag::Insert => LineTag::Insert,
        ChangeTag::Delete => LineTag::Delete,
    }
}

pub fn stats(hunks: &[Hunk]) -> DiffStats {
    let mut s = DiffStats::default();
    for l in hunks.iter().flat_map(|h| &h.lines) {
        match l.tag {
            LineTag::Insert => s.added += 1,
            LineTag::Delete => s.removed += 1,
            LineTag::Equal => {}
        }
    }
    s
}

/// One row of a two-column view; a side is `None` where the other side has extra lines.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SideRow<'a> {
    pub left: Option<&'a DiffLine>,
    pub right: Option<&'a DiffLine>,
}

/// Pair each run of deletions with the insertions that follow it.
pub fn side_by_side(hunk: &Hunk) -> Vec<SideRow<'_>> {
    let mut rows = Vec::new();
    let lines = &hunk.lines;
    let mut i = 0;
    while let Some(line) = lines.get(i) {
        match line.tag {
            LineTag::Equal => {
                rows.push(SideRow { left: Some(line), right: Some(line) });
                i += 1;
            }
            LineTag::Delete | LineTag::Insert => {
                let start = i;
                while lines.get(i).is_some_and(|l| l.tag == LineTag::Delete) {
                    i += 1;
                }
                let dels = lines.get(start..i).unwrap_or_default();
                let ins_start = i;
                while lines.get(i).is_some_and(|l| l.tag == LineTag::Insert) {
                    i += 1;
                }
                let ins = lines.get(ins_start..i).unwrap_or_default();
                for k in 0..dels.len().max(ins.len()) {
                    rows.push(SideRow { left: dels.get(k), right: ins.get(k) });
                }
            }
        }
    }
    rows
}

/// A `diff -u` style text (for copying and for agents reading command results).
pub fn unified_text(old: &str, new: &str, old_name: &str, new_name: &str) -> String {
    let hunks = diff(old, new, 3);
    if hunks.is_empty() {
        return String::new();
    }
    let mut out = format!("--- {old_name}\n+++ {new_name}\n");
    for h in &hunks {
        out.push_str(&h.header());
        out.push('\n');
        for l in &h.lines {
            out.push(match l.tag {
                LineTag::Equal => ' ',
                LineTag::Insert => '+',
                LineTag::Delete => '-',
            });
            out.push_str(&l.text);
            out.push('\n');
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    #[test]
    fn hunks_and_stats() {
        let old = "a\nb\nc\nd\ne\nf\ng\nh\n";
        let new = "a\nb\nC\nd\ne\nf\ng\nh\ni\n";
        let h = diff(old, new, 1);
        assert_eq!(h.len(), 2);
        assert_eq!(h[0].header(), "@@ -2,3 +2,3 @@");
        assert_eq!(stats(&h), DiffStats { added: 2, removed: 1 });
        let del = h[0].lines.iter().find(|l| l.tag == LineTag::Delete).unwrap();
        assert_eq!((del.old, del.new, del.text.as_str()), (Some(3), None, "c"));
    }

    #[test]
    fn inline_emphasis_on_changed_words() {
        let h = diff("let x = 1;\n", "let x = 2;\n", 3);
        let ins = h[0].lines.iter().find(|l| l.tag == LineTag::Insert).unwrap();
        assert_eq!(ins.text, "let x = 2;");
        assert!(ins.segments.iter().any(|(e, s)| *e && s.contains('2')));
        assert!(ins.segments.iter().any(|(e, _)| !*e));
    }

    #[test]
    fn side_by_side_pairs_changes() {
        let h = diff("a\nb\nc\n", "a\nB\nB2\nc\n", 3);
        let rows = side_by_side(&h[0]);
        assert_eq!(rows.len(), 4);
        assert_eq!(rows[1].left.map(|l| l.text.as_str()), Some("b"));
        assert_eq!(rows[1].right.map(|l| l.text.as_str()), Some("B"));
        assert!(rows[2].left.is_none());
        assert_eq!(rows[2].right.map(|l| l.text.as_str()), Some("B2"));
    }

    #[test]
    fn edge_cases() {
        assert!(diff("same\n", "same\n", 3).is_empty());
        let added = diff("", "x\ny", 3);
        assert_eq!(added[0].header(), "@@ -0,0 +1,2 @@");
        let removed = diff("x\r\ny\r\n", "", 3);
        assert_eq!(removed[0].lines[0].text, "x");
        assert_eq!(unified_text("a\n", "b\n", "a/f", "b/f"), "--- a/f\n+++ b/f\n@@ -1,1 +1,1 @@\n-a\n+b\n");
        // Non-ASCII and no trailing newline.
        let h = diff("héllo wörld", "héllo wörld!", 0);
        assert_eq!(stats(&h), DiffStats { added: 1, removed: 1 });
    }

    #[test]
    fn changes_are_runs_of_changed_lines() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nB\nc\nd\nx\ne\n";
        let c = changes(old, new, false);
        assert_eq!(c, vec![Change { old: 1..2, new: 1..2 }, Change { old: 4..4, new: 4..5 }]);
        // Same handles whatever the context: every changed row belongs to exactly one change.
        for ctx in [0, 3, usize::MAX / 2] {
            for l in diff(old, new, ctx).iter().flat_map(|h| &h.lines).filter(|l| l.tag != LineTag::Equal) {
                assert_eq!(c.iter().filter(|ch| ch.contains(l)).count(), 1, "{l:?}");
            }
        }
        assert!(changes("same\n", "same\n", false).is_empty());
    }

    #[test]
    fn reverting_one_change_keeps_the_others() {
        let old = "a\nb\nc\nd\ne\n";
        let new = "a\nB\nc\nd\nx\ne\n";
        let c = changes(old, new, false);
        assert_eq!(revert_change(old, new, &c[0]), "a\nb\nc\nd\nx\ne\n");
        assert_eq!(revert_change(old, new, &c[1]), "a\nB\nc\nd\ne\n");
        // Deletion, and changes at the ends of the file.
        let c = changes("a\nb\nc\n", "a\nc\n", false);
        assert_eq!(revert_change("a\nb\nc\n", "a\nc\n", &c[0]), "a\nb\nc\n");
        for (old, new) in
            [("a\n", "a\nb"), ("a\nb", "a\n"), ("a", "b"), ("x\na", "x\nb\n"), ("", "new\n"), ("gone\n", "")]
        {
            let c = changes(old, new, false);
            assert_eq!(c.len(), 1, "{old:?} -> {new:?}");
            assert_eq!(revert_change(old, new, &c[0]), old, "{old:?} -> {new:?}");
        }
        // Inserting old lines before the new side's last line (which has no break).
        let c = changes("a\nz", "Q\nz", false);
        assert_eq!(revert_change("a\nz", "Q\nz", &c[0]), "a\nz");
        // CRLF files stay CRLF.
        let c = changes("a\r\nb\r\n", "a\r\nB\r\n", false);
        assert_eq!(revert_change("a\r\nb\r\n", "a\r\nB\r\n", &c[0]), "a\r\nb\r\n");
        // A stale handle never panics.
        let stale = Change { old: 40..90, new: 70..80 };
        assert_eq!(revert_change("a\n", "b\n", &stale), "b\n");
    }

    #[test]
    fn ignoring_whitespace() {
        let old = "fn f() {\n  let x = 1;\n  let y = 2;\n}\n";
        let new = "fn f() {\n    let x = 1;\n    let y = 3;\n}\n";
        assert_eq!(changes(old, new, false).len(), 1);
        let c = changes(old, new, true);
        assert_eq!(c, vec![Change { old: 2..3, new: 2..3 }]);
        let h = diff_with(old, new, 3, true);
        assert_eq!(stats(&h), DiffStats { added: 1, removed: 1 });
        let ins = h[0].lines.iter().find(|l| l.tag == LineTag::Insert).unwrap();
        assert_eq!((ins.new, ins.text.as_str()), (Some(3), "    let y = 3;"));
        assert!(ins.segments.iter().any(|(e, s)| *e && s.contains('3')), "word emphasis kept: {h:?}");
        let eq = h[0].lines.iter().find(|l| l.new == Some(2)).unwrap();
        assert_eq!((eq.tag, eq.text.as_str()), (LineTag::Equal, "    let x = 1;"));
        // Reverting in that mode restores the old line, whitespace and all.
        assert_eq!(revert_change(old, new, &c[0]), "fn f() {\n    let x = 1;\n  let y = 2;\n}\n");
        assert!(diff_with("a b\n", "a  b\r\n", 3, true).is_empty());
        assert!(changes("a b\n", "ab\n", true).is_empty());
    }
}
