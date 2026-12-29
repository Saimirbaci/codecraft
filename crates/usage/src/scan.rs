//! Finding the agents' history files and reading what was appended since the last scan.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::Serialize;

use crate::lines::{MAX_LINE, read_lines};
use crate::store::{FileState, Store};
use crate::{Agent, fnv1a, parse};

/// Files looked at per agent at most (a runaway directory is cut, not walked forever).
pub const MAX_FILES: usize = 200_000;
const MAX_DEPTH: usize = 10;

/// Where each agent keeps its history.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Roots {
    pub claude: Vec<PathBuf>,
    pub codex: Vec<PathBuf>,
    pub grok: Vec<PathBuf>,
    pub antigravity: Vec<PathBuf>,
    /// Files, not directories.
    pub prime: Vec<PathBuf>,
    /// Detected only: DeepSeek Harness logs no token usage locally.
    pub deepseek: Vec<PathBuf>,
}

impl Roots {
    /// The default locations under `home`, honouring `CLAUDE_CONFIG_DIR` (comma-separated) and
    /// `CODEX_HOME` the way the CLIs do.
    pub fn from_env(home: &Path, claude_config_dir: Option<&str>, codex_home: Option<&str>) -> Roots {
        let claude = match claude_config_dir.map(str::trim).filter(|s| !s.is_empty()) {
            Some(dirs) => dirs
                .split(',')
                .map(str::trim)
                .filter(|d| !d.is_empty())
                .map(|d| PathBuf::from(d).join("projects"))
                .collect(),
            None => vec![home.join(".config/claude/projects"), home.join(".claude/projects")],
        };
        let codex_home = codex_home
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".codex"));
        Roots {
            claude,
            codex: vec![codex_home.join("sessions"), codex_home.join("archived_sessions")],
            grok: vec![home.join(".grok/sessions")],
            antigravity: vec![home.join(".gemini/antigravity-cli/brain"), home.join(".gemini/antigravity/brain")],
            prime: vec![home.join(".prime/agent/telemetry.jsonl")],
            deepseek: vec![home.join(".dsh")],
        }
    }

    /// From the process environment (`HOME`, `CLAUDE_CONFIG_DIR`, `CODEX_HOME`).
    pub fn from_process_env() -> Option<Roots> {
        let home = std::env::var_os("HOME").filter(|h| !h.is_empty())?;
        let ccd = std::env::var("CLAUDE_CONFIG_DIR").ok();
        let ch = std::env::var("CODEX_HOME").ok();
        Some(Roots::from_env(Path::new(&home), ccd.as_deref(), ch.as_deref()))
    }

    pub fn of(&self, agent: Agent) -> &[PathBuf] {
        match agent {
            Agent::Claude => &self.claude,
            Agent::Codex => &self.codex,
            Agent::Grok => &self.grok,
            Agent::Antigravity => &self.antigravity,
            Agent::Prime => &self.prime,
            Agent::Deepseek => &self.deepseek,
        }
    }

    /// True when the agent's history location exists (it is installed / has been used).
    pub fn detected(&self, agent: Agent) -> bool {
        self.of(agent).iter().any(|p| p.exists())
    }
}

/// True when CodeCraft can read token usage from this agent's local files.
pub fn has_local_usage(agent: Agent) -> bool {
    agent != Agent::Deepseek
}

fn wanted(agent: Agent, path: &Path) -> bool {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match agent {
        Agent::Claude => name.ends_with(".jsonl"),
        Agent::Codex => name.starts_with("rollout-") && name.ends_with(".jsonl"),
        Agent::Grok => name == "updates.jsonl",
        Agent::Antigravity => {
            name == "transcript.jsonl"
                && path.parent().and_then(Path::file_name).and_then(|n| n.to_str()) == Some("logs")
        }
        Agent::Prime => name == "telemetry.jsonl",
        Agent::Deepseek => false,
    }
}

/// The agent's history files (symlinked directories are not followed).
pub fn files(agent: Agent, roots: &Roots) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for root in roots.of(agent) {
        if root.is_file() {
            if wanted(agent, root) {
                out.push(root.clone());
            }
            continue;
        }
        let mut stack = vec![(root.clone(), 0usize)];
        while let Some((dir, depth)) = stack.pop() {
            let Ok(entries) = std::fs::read_dir(&dir) else { continue };
            for e in entries.flatten() {
                if out.len() >= MAX_FILES {
                    return out;
                }
                let Ok(ft) = e.file_type() else { continue };
                let path = e.path();
                if ft.is_dir() && depth < MAX_DEPTH {
                    stack.push((path, depth + 1));
                } else if ft.is_file() && wanted(agent, &path) {
                    out.push(path);
                }
            }
        }
    }
    out.sort();
    out
}

/// What a scan did for one agent.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentScan {
    pub agent: Agent,
    pub files: usize,
    pub files_read: usize,
    pub bytes_read: u64,
    pub records: u64,
    pub skipped_long_lines: u64,
    pub errors: usize,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ScanReport {
    pub agents: Vec<AgentScan>,
    pub duration_ms: u64,
}

/// Reads what was appended to the allowed agents' files since the last scan into `store`.
pub fn scan(store: &mut Store, roots: &Roots, allowed: &[Agent], now: i64) -> ScanReport {
    let started = Instant::now();
    let mut report = ScanReport::default();
    for &agent in allowed {
        if !has_local_usage(agent) {
            continue;
        }
        report.agents.push(scan_agent(store, roots, agent, now));
    }
    store.prune(now);
    store.scanned_at = Some(now);
    report.duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
    report
}

fn scan_agent(store: &mut Store, roots: &Roots, agent: Agent, now: i64) -> AgentScan {
    let mut out = AgentScan { agent, ..AgentScan::default() };
    let paths = files(agent, roots);
    out.files = paths.len();
    let mut visited = HashSet::new();
    for path in paths {
        let key = fnv1a(&[path.as_os_str().as_encoded_bytes()]);
        visited.insert(key);
        let Ok(meta) = std::fs::metadata(&path) else {
            out.errors += 1;
            continue;
        };
        let len = meta.len();
        let mut state = store
            .files
            .remove(&key)
            .filter(|s| s.agent == agent)
            .unwrap_or(FileState { agent, ..FileState::default() });
        if len < state.offset || len < state.len {
            // Truncated or replaced: read it again (de-duplication keeps counts right).
            state = FileState { agent, ..FileState::default() };
        }
        if len > state.offset {
            let mut records = 0u64;
            let result = {
                let st = &mut *store;
                let codex = &mut state.codex;
                read_lines(&path, state.offset, len, MAX_LINE, |line| {
                    let mut add = |r: &parse::Record| {
                        if st.add(agent, r, now) {
                            records += 1;
                        }
                    };
                    match agent {
                        Agent::Claude => parse::claude(line).iter().for_each(&mut add),
                        Agent::Codex => {
                            let ctx = codex.get_or_insert_with(Default::default);
                            let got = parse::codex(line, key, ctx);
                            got.record.iter().for_each(&mut add);
                            for l in got.limits {
                                st.note_codex_limit(l);
                            }
                        }
                        Agent::Grok => parse::grok(line, key).iter().for_each(&mut add),
                        Agent::Antigravity => parse::antigravity(line, key).iter().for_each(&mut add),
                        Agent::Prime => parse::prime(line).iter().for_each(&mut add),
                        Agent::Deepseek => {}
                    }
                })
            };
            match result {
                Ok(stats) => {
                    state.offset = stats.offset;
                    out.files_read += 1;
                    out.bytes_read = out.bytes_read.saturating_add(stats.bytes);
                    out.skipped_long_lines = out.skipped_long_lines.saturating_add(stats.skipped_long);
                }
                Err(_) => out.errors += 1,
            }
            out.records = out.records.saturating_add(records);
        }
        state.len = len;
        store.files.insert(key, state);
    }
    // Files that are gone: forget their read state (their counts stay).
    store.files.retain(|k, f| f.agent != agent || visited.contains(k));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::claude_line;
    use std::io::Write;

    const NOW: i64 = 1_798_000_000; // 2026-12-23

    fn ts(offset_secs: i64) -> String {
        let t = NOW - offset_secs;
        let day = t.div_euclid(86_400);
        let s = t.rem_euclid(86_400);
        format!("{}T{:02}:{:02}:{:02}Z", crate::time::date_label(day), s / 3600, s % 3600 / 60, s % 60)
    }

    fn roots(home: &Path) -> Roots {
        Roots::from_env(home, None, None)
    }

    fn totals(s: &Store, a: Agent) -> (u64, u64) {
        s.buckets().filter(|b| b.1 == a).fold((0, 0), |(m, o), b| (m + b.3.messages, o + b.3.tokens.output))
    }

    #[test]
    fn claude_incremental_rescan_reads_only_appended_bytes_and_dedupes_across_files() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".claude/projects/p1");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("s.jsonl");
        let mut text = String::new();
        text.push_str(&claude_line("m1", "r1", &ts(100), "claude-opus-5-5", 5));
        text.push('\n');
        // A streamed copy with more output tokens.
        text.push_str(&claude_line("m1", "r1", &ts(100), "claude-opus-5-5", 9));
        text.push('\n');
        text.push_str("{\"type\":\"user\",\"message\":{\"content\":\"synthetic\"}}\n");
        text.push_str("{\"type\":\"assistant\",\"usage\" truncated garbage\n");
        std::fs::write(&f, &text).unwrap();
        let mut s = Store::new();
        let r = scan(&mut s, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(totals(&s, Agent::Claude), (1, 9));
        let first = r.agents.first().unwrap().clone();
        assert_eq!((first.files, first.files_read, first.bytes_read), (1, 1, text.len() as u64));

        // Nothing new: nothing read.
        let r = scan(&mut s, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(r.agents.first().unwrap().bytes_read, 0);

        // Appended: only the new bytes are read; a half-written line waits.
        let more = format!(
            "{}\n{}",
            claude_line("m2", "r2", &ts(50), "claude-sonnet-5-5", 4),
            &claude_line("m3", "r3", &ts(40), "x", 1)[..20]
        );
        std::fs::OpenOptions::new().append(true).open(&f).unwrap().write_all(more.as_bytes()).unwrap();
        let r = scan(&mut s, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(r.agents.first().unwrap().bytes_read, more.len() as u64);
        assert_eq!(totals(&s, Agent::Claude), (2, 13));

        // A resumed session copies old lines into a new file: not counted twice.
        std::fs::write(dir.join("copy.jsonl"), &text).unwrap();
        scan(&mut s, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(totals(&s, Agent::Claude), (2, 13));

        // Truncated and rewritten: re-read, still no double counting.
        std::fs::write(&f, claude_line("m1", "r1", &ts(100), "claude-opus-5-5", 9) + "\n").unwrap();
        scan(&mut s, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(totals(&s, Agent::Claude), (2, 13));

        // Survives the cache.
        let back = Store::from_json(&s.to_json().unwrap()).unwrap();
        let mut back = back;
        let r = scan(&mut back, &roots(home.path()), &[Agent::Claude], NOW);
        assert_eq!(r.agents.first().unwrap().bytes_read, 0);
        assert_eq!(totals(&back, Agent::Claude), (2, 13));
    }

    #[test]
    fn only_allowed_agents_are_read() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".claude/projects/p");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("a.jsonl"), claude_line("m", "r", &ts(10), "m", 1) + "\n").unwrap();
        let mut s = Store::new();
        let r = scan(&mut s, &roots(home.path()), &[Agent::Codex, Agent::Deepseek], NOW);
        assert_eq!(s.buckets().count(), 0);
        assert_eq!(r.agents.len(), 1, "DeepSeek has no local usage to read");
        assert!(roots(home.path()).detected(Agent::Claude));
        assert!(!roots(home.path()).detected(Agent::Grok));
    }

    #[test]
    fn codex_file_context_persists_between_scans() {
        let home = tempfile::tempdir().unwrap();
        let dir = home.path().join(".codex/sessions/2026/12/23");
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("rollout-x.jsonl");
        let turn =
            format!(r#"{{"timestamp":"{}","type":"turn_context","payload":{{"model":"gpt-6.2-astra"}}}}"#, ts(300));
        let tc = |t: i64, total: u64| {
            format!(
                r#"{{"timestamp":"{}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{{"input_tokens":{total},"cached_input_tokens":0,"output_tokens":0,"total_tokens":{total}}}}},"rate_limits":{{"primary":{{"used_percent":{},"window_minutes":300,"resets_at":{}}}}}}}}}"#,
                ts(t),
                total / 10,
                NOW + 1000
            )
        };
        std::fs::write(&f, format!("{turn}\n{}\n", tc(200, 100))).unwrap();
        let mut s = Store::new();
        scan(&mut s, &roots(home.path()), &[Agent::Codex], NOW);
        std::fs::OpenOptions::new()
            .append(true)
            .open(&f)
            .unwrap()
            .write_all(format!("{}\n", tc(100, 250)).as_bytes())
            .unwrap();
        let mut s = Store::from_json(&s.to_json().unwrap()).unwrap();
        scan(&mut s, &roots(home.path()), &[Agent::Codex], NOW);
        let input: u64 = s.buckets().filter(|b| b.2 == "gpt-6.2-astra").map(|b| b.3.tokens.input).sum();
        assert_eq!(input, 250, "100 then the delta 150, under the model from the first scan");
        assert_eq!(s.codex_limits().first().and_then(|l| l.primary).map(|p| p.used_percent), Some(25.0));
        // Other names in the sessions tree are ignored.
        std::fs::write(dir.join("notes.jsonl"), tc(10, 999)).unwrap();
        scan(&mut s, &roots(home.path()), &[Agent::Codex], NOW);
        assert_eq!(s.file_count(Agent::Codex), 1);
    }

    #[test]
    fn env_overrides() {
        let r = Roots::from_env(Path::new("/h"), Some("/a, /b"), Some("/c"));
        assert_eq!(r.claude, [PathBuf::from("/a/projects"), PathBuf::from("/b/projects")]);
        assert_eq!(r.codex.first(), Some(&PathBuf::from("/c/sessions")));
        let r = Roots::from_env(Path::new("/h"), Some(" "), None);
        assert_eq!(r.claude.len(), 2);
    }
}
