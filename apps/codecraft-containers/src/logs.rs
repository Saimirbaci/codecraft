//! A container's log as the viewer holds it: a bounded ring of lines, follow and search.

use crate::model::Ring;

/// Lines kept per log view (older lines are dropped; the view says how many).
pub const MAX_LINES: usize = 10_000;
/// History asked for when a log opens.
pub const TAIL: usize = 1_000;
/// Longest line kept (longer lines are cut; a binary blob must not cost megabytes per line).
pub const MAX_LINE_CHARS: usize = 4_000;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Line {
    pub text: String,
    pub stderr: bool,
}

#[derive(Debug)]
pub struct LogView {
    pub container_id: String,
    pub container: String,
    pub lines: Ring<Line>,
    /// Keep the newest line in view.
    pub follow: bool,
    pub search: String,
    /// The stream is open.
    pub live: bool,
    /// Why the stream ended, if it failed.
    pub error: Option<String>,
    /// Matches the search (indices into `lines`), rebuilt when lines or the search change.
    matches: Vec<usize>,
    matched_for: Option<(String, usize, u64)>,
}

impl LogView {
    pub fn new(container_id: &str, container: &str) -> Self {
        Self {
            container_id: container_id.to_string(),
            container: container.to_string(),
            lines: Ring::new(MAX_LINES),
            follow: true,
            search: String::new(),
            live: true,
            error: None,
            matches: Vec::new(),
            matched_for: None,
        }
    }

    pub fn push(&mut self, text: String, stderr: bool) {
        let text = match text.char_indices().nth(MAX_LINE_CHARS) {
            Some((cut, _)) => format!("{}…", text.get(..cut).unwrap_or_default()),
            None => text,
        };
        self.lines.push(Line { text, stderr });
    }

    /// Indices of the lines containing the search (case-insensitive); all lines without one.
    pub fn visible(&mut self) -> &[usize] {
        let key = (self.search.clone(), self.lines.len(), self.lines.dropped);
        if self.matched_for.as_ref() != Some(&key) {
            let needle = self.search.trim().to_lowercase();
            self.matches = self
                .lines
                .iter()
                .enumerate()
                .filter(|(_, l)| needle.is_empty() || l.text.to_lowercase().contains(&needle))
                .map(|(i, _)| i)
                .collect();
            self.matched_for = Some(key);
        }
        &self.matches
    }

    /// The whole (filtered) text, for Copy.
    pub fn text(&mut self) -> String {
        let idx = self.visible().to_vec();
        idx.iter().filter_map(|&i| self.lines.get(i)).map(|l| l.text.as_str()).collect::<Vec<_>>().join("\n")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn logs_are_bounded_and_searchable() {
        let mut v = LogView::new("c1", "web");
        for i in 0..(MAX_LINES + 5) {
            v.push(format!("line {i}"), i % 2 == 1);
        }
        assert_eq!((v.lines.len(), v.lines.dropped), (MAX_LINES, 5));
        assert_eq!(v.visible().len(), MAX_LINES);
        v.search = "LINE 1000".into();
        let idx = v.visible().to_vec();
        let hits: Vec<String> = idx.iter().map(|&i| v.lines.get(i).unwrap().text.clone()).collect();
        assert!(hits.contains(&"line 1000".to_string()) && hits.iter().all(|h| h.contains("line 1000")));
        v.push("line 10009 new".into(), false);
        assert!(v.visible().len() > hits.len(), "new lines are searched too");
        assert!(v.text().lines().all(|l| l.contains("line 1000")));
    }

    #[test]
    fn huge_lines_are_cut_at_a_char_boundary() {
        let mut v = LogView::new("c1", "web");
        v.push("é".repeat(MAX_LINE_CHARS * 3), false);
        let t = &v.lines.get(0).unwrap().text;
        assert_eq!(t.chars().count(), MAX_LINE_CHARS + 1);
        assert!(t.ends_with('…'));
    }
}
