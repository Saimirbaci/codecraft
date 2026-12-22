//! Coding agents other than Claude Code in terminal tabs (Codex, Antigravity's `agy`,
//! `prime-agent`), local and on a remote project's host (SSH): which session ran in a tab, so the
//! restored tab resumes it (`codex resume <id>`, `agy --conversation <id>`, `prime-agent -r <id>`).
//!
//! Claude Code tells CodeCraft its session through a SessionStart hook
//! ([`crate::terminal_shell`]); these agents have no such hook. Instead a shim with the agent's
//! name, first on the tab's `PATH`, writes a start record (`<key>.agent.json`: which agent, its
//! process, the directory) and `exec`s the real program, so the record's modification time is
//! when the agent started. The session is then the one in the agent's own session store that was
//! written since then, in that directory (for Codex and prime-agent, whose session files name
//! their directory; `agy`'s conversations are databases, so the most recent one).
//!
//! Locally [`resolve_local`] reads the stores (on a worker thread, see `terminal.rs`); on a host
//! [`POLL_SECTION`] lists the candidate files and their first lines in the same `ssh` lookup that
//! reads the Claude Code records, and [`parse_poll`] picks the session with the same rules.

use std::path::{Path, PathBuf};
use std::time::SystemTime;

use serde_json::Value;

use crate::terminal_shell::valid_id;

/// A start record is small; anything bigger is not ours.
const MAX_RECORD_BYTES: u64 = 4096;
/// The first line of a session file is read up to this many bytes (Codex puts its instructions
/// there too).
const MAX_FIRST_LINE: usize = 64 * 1024;
/// At most this many candidate files are looked at per tab.
const MAX_CANDIDATES: usize = 50;
/// The fields of a session file's first line that [`pick`] reads. A host sends only these
/// (`"key":"value"` pairs, the first of each), not the whole line: Codex puts its instructions
/// there (about 20 KB), and fifty of them per tab once outgrew the whole lookup's answer.
const SUMMARY_FIELDS: &str = "type|id|session_id|parent_thread_id|cwd";
/// At most this many files are sorted by age to find the newest [`MAX_CANDIDATES`].
const MAX_SORTED: usize = 2000;
/// A runaway store is not walked forever.
const MAX_WALK: usize = 50_000;

pub(crate) const AGENT_MARKER: &str = "@@codecraft-agent@@";
const FILE_MARKER: &str = "@@codecraft-agent-file@@";

/// A coding agent whose terminal sessions are resumed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Agent {
    Codex,
    Agy,
    Prime,
}

impl Agent {
    pub const ALL: [Agent; 3] = [Agent::Codex, Agent::Agy, Agent::Prime];

    /// The command name (also the shim's file name).
    pub fn name(self) -> &'static str {
        match self {
            Self::Codex => "codex",
            Self::Agy => "agy",
            Self::Prime => "prime-agent",
        }
    }

    pub fn from_name(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|a| a.name() == name)
    }

    /// The command line that resumes `session` (an id that passed [`valid_id`]).
    pub fn resume_command(self, session: &str) -> String {
        match self {
            Self::Codex => format!("codex resume {session}"),
            Self::Agy => format!("agy --conversation {session}"),
            Self::Prime => format!("prime-agent -r {session}"),
        }
    }

    /// Where the agent keeps its sessions, relative to `$HOME` (Codex: `$CODEX_HOME`), and the
    /// file-name suffix of a session.
    fn store(self) -> (&'static str, &'static str) {
        match self {
            Self::Codex => (".codex/sessions", ".jsonl"),
            Self::Agy => (".gemini/antigravity-cli/conversations", ".db"),
            Self::Prime => (".prime/agent/sessions", ".jsonl"),
        }
    }

    /// The store as a shell expression on a host.
    fn store_sh(self) -> String {
        let (rel, _) = self.store();
        match self {
            Self::Codex => "${CODEX_HOME:-$HOME/.codex}/sessions".to_string(),
            _ => format!("$HOME/{rel}"),
        }
    }

    /// The shim installed as `bin/<name>` in a tab's integration directory.
    pub fn shim(self) -> String {
        AGENT_SHIM.replace("@NAME@", self.name())
    }
}

/// The shim for one agent (`@NAME@` is replaced): finds the real program further down `PATH`,
/// writes the tab's start record unless it runs inside another agent, and `exec`s the program
/// (so the recorded process is the agent itself).
const AGENT_SHIM: &str = r#"# `@NAME@` in a CodeCraft terminal tab: the real one; records that it started here, so the
# restored tab resumes its session.
set -f
self_dir=$(cd "$(dirname "$0")" && pwd -P)
real=
IFS=:
for d in $PATH; do
  [ -n "$d" ] || continue
  [ "$(cd "$d" 2>/dev/null && pwd -P)" = "$self_dir" ] && continue
  if [ -x "$d/@NAME@" ] && [ ! -d "$d/@NAME@" ]; then real="$d/@NAME@"; break; fi
done
unset IFS
set +f
if [ -z "$real" ]; then echo "@NAME@: command not found" >&2; exit 127; fi
# Not for an agent started by another one (or by Claude Code).
if [ -n "$CODECRAFT_AGENT_STATE" ] && [ -z "$CODECRAFT_AGENT_PID" ] && [ -z "$CODECRAFT_CLAUDE_PID" ] && [ -z "$CLAUDECODE" ]; then
  CODECRAFT_AGENT_PID=$$
  export CODECRAFT_AGENT_PID
  p=$(pwd -P 2>/dev/null)
  case "$PWD$p" in
    *[\"\\]*) ;;
    *)
      tmp="$CODECRAFT_AGENT_STATE.$$"
      printf '{"agent":"@NAME@","pid":"%s","cwd":"%s","pcwd":"%s"}\n' "$$" "$PWD" "$p" >"$tmp" 2>/dev/null &&
        mv -f "$tmp" "$CODECRAFT_AGENT_STATE" 2>/dev/null
      ;;
  esac
fi
exec "$real" "$@"
"#;

/// What a shim recorded.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentRecord {
    pub agent: Agent,
    pub pid: Option<u32>,
    /// The directory it started in, as the shell saw it and resolved.
    pub cwd: Option<String>,
    pub pcwd: Option<String>,
}

pub(crate) fn parse_record(text: &str) -> Option<AgentRecord> {
    let v: Value = serde_json::from_str(text.trim()).ok()?;
    let agent = Agent::from_name(v.get("agent")?.as_str()?)?;
    let pid = v.get("pid").and_then(Value::as_str).and_then(|p| p.parse::<u32>().ok()).filter(|p| *p > 0);
    let dir = |k: &str| {
        v.get(k).and_then(Value::as_str).filter(|p| p.starts_with('/') && p.len() <= 4096).map(str::to_string)
    };
    Some(AgentRecord { agent, pid, cwd: dir("cwd"), pcwd: dir("pcwd") })
}

/// The agent session running in a tab.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentSession {
    pub agent: Agent,
    pub session: String,
    pub pid: Option<u32>,
    /// The directory the agent ran in (on the host for a remote tab).
    pub cwd: Option<String>,
}

/// A session file written since the agent started, newest first: its path and first line.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Candidate {
    pub path: String,
    pub first_line: String,
}

/// The session among `candidates` (newest first) that the recorded agent is running.
pub(crate) fn pick(record: &AgentRecord, candidates: &[Candidate]) -> Option<String> {
    let here = |dir: Option<&str>| {
        let dir = dir.map(|d| d.trim_end_matches('/'));
        dir.is_some_and(|d| [&record.cwd, &record.pcwd].into_iter().flatten().any(|c| c.trim_end_matches('/') == d))
    };
    for c in candidates.iter().take(MAX_CANDIDATES) {
        let id = match record.agent {
            Agent::Codex => {
                let Ok(v) = serde_json::from_str::<Value>(&c.first_line) else { continue };
                // The full first line nests the fields under `payload`; a host's summary
                // ([`SUMMARY_FIELDS`]) has them at the top.
                let meta = v.get("payload").unwrap_or(&v);
                if v.get("type").and_then(Value::as_str) != Some("session_meta")
                    || !here(meta.get("cwd").and_then(Value::as_str))
                {
                    continue;
                }
                // A helper thread (Codex's Guardian review) belongs to the conversation that
                // started it, which is the one to resume.
                ["parent_thread_id", "id", "session_id"]
                    .into_iter()
                    .find_map(|k| meta.get(k).and_then(Value::as_str))
                    .map(str::to_string)
            }
            Agent::Prime => {
                let Ok(v) = serde_json::from_str::<Value>(&c.first_line) else { continue };
                if v.get("type").and_then(Value::as_str) != Some("session")
                    || !here(v.get("cwd").and_then(Value::as_str))
                {
                    continue;
                }
                v.get("id").and_then(Value::as_str).map(str::to_string)
            }
            Agent::Agy => Path::new(&c.path).file_stem().map(|s| s.to_string_lossy().into_owned()),
        };
        if let Some(id) = id.filter(|id| valid_id(id)) {
            return Some(id);
        }
    }
    None
}

// ---------------------------------------------------------------- local tabs

/// The session of a local tab from its start record at `record_path`, reading the agent's store
/// under `home` (`codex_home`: `$CODEX_HOME` when set). Blocking: run it off the UI thread.
pub(crate) fn resolve_local(record_path: &Path, home: &Path, codex_home: Option<&Path>) -> Option<AgentSession> {
    let meta = std::fs::metadata(record_path).ok()?;
    if !meta.is_file() || meta.len() > MAX_RECORD_BYTES {
        return None;
    }
    let record = parse_record(&std::fs::read_to_string(record_path).ok()?)?;
    let started = meta.modified().ok()?;
    let (rel, suffix) = record.agent.store();
    let store = match (record.agent, codex_home) {
        (Agent::Codex, Some(c)) => c.join("sessions"),
        _ => home.join(rel),
    };
    let candidates = local_candidates(&store, suffix, started);
    let session = pick(&record, &candidates)?;
    Some(AgentSession { agent: record.agent, session, pid: record.pid, cwd: record.cwd.or(record.pcwd) })
}

/// Files under `store` ending in `suffix` modified since `since`, newest first, with their first
/// lines (none for databases).
fn local_candidates(store: &Path, suffix: &str, since: SystemTime) -> Vec<Candidate> {
    let mut found: Vec<(SystemTime, PathBuf)> = Vec::new();
    let mut stack = vec![(store.to_path_buf(), 0usize)];
    let mut seen = 0usize;
    while let Some((dir, depth)) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            seen += 1;
            if seen > MAX_WALK {
                break;
            }
            let Ok(ft) = entry.file_type() else { continue };
            let path = entry.path();
            if ft.is_dir() && depth < 4 {
                stack.push((path, depth + 1));
            } else if ft.is_file()
                && path.to_string_lossy().ends_with(suffix)
                && let Ok(m) = entry.metadata().and_then(|m| m.modified())
                && m >= since
            {
                found.push((m, path));
            }
        }
    }
    found.sort_by_key(|f| std::cmp::Reverse(f.0));
    found
        .into_iter()
        .take(MAX_CANDIDATES)
        .map(|(_, p)| Candidate {
            first_line: if suffix == ".db" { String::new() } else { first_line(&p) },
            path: p.to_string_lossy().into_owned(),
        })
        .collect()
}

fn first_line(path: &Path) -> String {
    use std::io::Read;
    let Ok(file) = std::fs::File::open(path) else { return String::new() };
    let mut buf = Vec::new();
    let _ = file.take(MAX_FIRST_LINE as u64).read_to_end(&mut buf);
    let text = String::from_utf8_lossy(&buf);
    text.lines().next().unwrap_or_default().to_string()
}

// ---------------------------------------------------------------- remote tabs

/// The part of the remote lookup script that reports the agents: for every tab's start record,
/// a marker line (key, 1 when the process still runs), the record, then each candidate session
/// file (newest first) as a marker line with its path, followed by its first line. `$d` is the
/// terminals directory.
pub(crate) fn poll_section() -> String {
    let mut s = String::new();
    s.push_str("for f in \"$d\"/*.agent.json; do\n");
    s.push_str("  [ -f \"$f\" ] || continue\n");
    s.push_str("  k=${f##*/}; k=${k%.agent.json}\n");
    s.push_str("  pid=$(sed -n 's/.*\"pid\":\"\\([0-9][0-9]*\\)\".*/\\1/p' \"$f\" | head -n 1)\n");
    s.push_str("  alive=0; [ -n \"$pid\" ] && kill -0 \"$pid\" 2>/dev/null && alive=1\n");
    s.push_str(&format!("  printf '%s %s %s\\n' '{AGENT_MARKER}' \"$k\" \"$alive\"\n"));
    s.push_str("  head -c 4096 \"$f\"; echo\n");
    s.push_str("  a=$(sed -n 's/.*\"agent\":\"\\([a-z-]*\\)\".*/\\1/p' \"$f\" | head -n 1)\n");
    s.push_str("  case $a in\n");
    for agent in Agent::ALL {
        let (_, suffix) = agent.store();
        s.push_str(&format!("    {}) st=\"{}\"; sx='*{suffix}' ;;\n", agent.name(), agent.store_sh()));
    }
    s.push_str("    *) continue ;;\n  esac\n");
    // Sorted by age before the newest are kept (`find` lists in directory order).
    s.push_str(&format!(
        "  l=$(find \"$st\" -type f -name \"$sx\" -newer \"$f\" 2>/dev/null | head -n {MAX_SORTED})\n"
    ));
    s.push_str("  [ -n \"$l\" ] || continue\n");
    s.push_str("  set -f; o=$IFS; IFS='\n'\n");
    s.push_str(&format!("  for p in $(ls -t $l 2>/dev/null | head -n {MAX_CANDIDATES}); do\n"));
    s.push_str(&format!("    printf '%s %s\\n' '{FILE_MARKER}' \"$p\"\n"));
    // Only the fields `pick` reads, as a small JSON object (the first of each key).
    s.push_str(&format!(
        "    case $p in *.db) echo ;; *) head -n 1 \"$p\" 2>/dev/null | head -c {MAX_FIRST_LINE} | \
         grep -oE '\"({SUMMARY_FIELDS})\":\"[^\"\\\\]*\"' | awk '!s[substr($0, 1, index($0, \":\"))]++' | \
         paste -sd, - | sed 's/^/{{/; s/$/}}/' ;; esac\n"
    ));
    s.push_str("  done\n  IFS=$o; set +f\ndone\n");
    s
}

/// The agent sessions in a lookup answer: `(tab key, session, the process still runs)`.
pub(crate) fn parse_poll(output: &str) -> Vec<(String, AgentSession, bool)> {
    struct Tab {
        key: String,
        alive: bool,
        record: String,
        files: Vec<Candidate>,
    }
    let mut tabs: Vec<Tab> = Vec::new();
    let mut in_file = false;
    for line in output.lines() {
        if let Some(rest) = line.strip_prefix(AGENT_MARKER) {
            let mut words = rest.split_whitespace();
            match (words.next(), words.next()) {
                (Some(key), Some(alive)) if valid_id(key) => tabs.push(Tab {
                    key: key.to_string(),
                    alive: alive == "1",
                    record: String::new(),
                    files: Vec::new(),
                }),
                // Unreadable: what follows belongs to no tab.
                _ => tabs.push(Tab { key: String::new(), alive: false, record: String::new(), files: Vec::new() }),
            }
            in_file = false;
        } else if let Some(path) = line.strip_prefix(FILE_MARKER) {
            if let Some(t) = tabs.last_mut() {
                t.files.push(Candidate { path: path.trim().to_string(), first_line: String::new() });
            }
            in_file = true;
        } else if line.starts_with("@@codecraft-") {
            // Another section of the lookup (Claude Code records).
            tabs.push(Tab { key: String::new(), alive: false, record: String::new(), files: Vec::new() });
            in_file = false;
        } else if let Some(t) = tabs.last_mut() {
            if in_file {
                if let Some(c) = t.files.last_mut()
                    && c.first_line.is_empty()
                {
                    c.first_line = line.to_string();
                }
            } else if t.record.len() < MAX_RECORD_BYTES as usize {
                t.record.push_str(line);
            }
        }
    }
    tabs.into_iter()
        .filter(|t| !t.key.is_empty())
        .filter_map(|t| {
            let record = parse_record(&t.record)?;
            let session = pick(&record, &t.files)?;
            let s = AgentSession { agent: record.agent, session, pid: record.pid, cwd: record.cwd.or(record.pcwd) };
            Some((t.key, s, t.alive))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(agent: &str, cwd: &str) -> AgentRecord {
        parse_record(&format!(r#"{{"agent":"{agent}","pid":"42","cwd":"{cwd}","pcwd":"/private{cwd}"}}"#)).unwrap()
    }

    fn codex_line(id: &str, cwd: &str) -> String {
        format!(
            r#"{{"timestamp":"t","type":"session_meta","payload":{{"session_id":"{id}","id":"{id}","cwd":"{cwd}"}}}}"#
        )
    }

    #[test]
    fn records_are_read_defensively() {
        let r = record("codex", "/srv/app");
        assert_eq!((r.agent, r.pid, r.cwd.as_deref()), (Agent::Codex, Some(42), Some("/srv/app")));
        for bad in ["", "{", r#"{"agent":"rm -rf"}"#, r#"{"pid":"1"}"#] {
            assert_eq!(parse_record(bad), None, "{bad}");
        }
        let r = parse_record(r#"{"agent":"agy","pid":"x","cwd":"relative"}"#).unwrap();
        assert_eq!((r.pid, r.cwd), (None, None));
    }

    #[test]
    fn the_session_in_the_agents_directory_is_picked() {
        let c = |path: &str, line: String| Candidate { path: path.into(), first_line: line };
        let codex = [
            c("/h/.codex/sessions/b.jsonl", codex_line("other-dir", "/elsewhere")),
            c("/h/.codex/sessions/a.jsonl", codex_line("01a24288-e2db", "/private/srv/app/")),
            c("/h/.codex/sessions/c.jsonl", "not json".into()),
        ];
        assert_eq!(pick(&record("codex", "/srv/app"), &codex).as_deref(), Some("01a24288-e2db"));
        assert_eq!(pick(&record("codex", "/nowhere"), &codex), None);
        let prime = [
            c("/h/.prime/agent/sessions/x.jsonl", r#"{"type":"session","id":"$(boom)","cwd":"/srv/app"}"#.into()),
            c("/h/.prime/agent/sessions/y.jsonl", r#"{"type":"session","id":"01a0909f-d88e","cwd":"/srv/app"}"#.into()),
        ];
        assert_eq!(pick(&record("prime-agent", "/srv/app"), &prime).as_deref(), Some("01a0909f-d88e"));
        let agy = [c("/h/.gemini/antigravity-cli/conversations/d51f77e9-ad5b.db", String::new())];
        assert_eq!(pick(&record("agy", "/srv/app"), &agy).as_deref(), Some("d51f77e9-ad5b"));
        assert_eq!(pick(&record("agy", "/srv/app"), &[]), None);
    }

    #[test]
    fn a_codex_helper_thread_resolves_to_its_conversation() {
        let c = |line: &str| Candidate { path: "/h/.codex/sessions/x.jsonl".into(), first_line: line.into() };
        // Codex 0.179's Guardian review: its own id, the conversation as parent and session.
        let guardian = c(r#"{"timestamp":"t","type":"session_meta","payload":{"session_id":"01a26d47-main","id":"01a29f25-guard","parent_thread_id":"01a26d47-main","cwd":"/srv/app","source":{"subagent":{"other":"guardian"}}}}"#);
        assert_eq!(pick(&record("codex", "/srv/app"), &[guardian]).as_deref(), Some("01a26d47-main"));
        // A host's summary: the same fields, flat.
        let flat = c(r#"{"type":"session_meta","session_id":"01a26d47-main","id":"01a26d47-main","cwd":"/srv/app"}"#);
        assert_eq!(pick(&record("codex", "/srv/app"), &[flat]).as_deref(), Some("01a26d47-main"));
        let elsewhere = c(r#"{"type":"session_meta","id":"x-1","cwd":"/other"}"#);
        assert_eq!(pick(&record("codex", "/srv/app"), &[elsewhere]), None);
    }

    #[test]
    fn resume_commands_and_shims() {
        assert_eq!(Agent::Codex.resume_command("s-1"), "codex resume s-1");
        assert_eq!(Agent::Agy.resume_command("s-1"), "agy --conversation s-1");
        assert_eq!(Agent::Prime.resume_command("s-1"), "prime-agent -r s-1");
        for a in Agent::ALL {
            let shim = a.shim();
            assert!(!shim.contains("@NAME@") && shim.contains(&format!("\"$d/{}\"", a.name())), "{shim}");
        }
    }

    #[test]
    fn local_stores_are_read_newest_first() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let rec = home.join("tab.agent.json");
        std::fs::write(&rec, r#"{"agent":"codex","pid":"7","cwd":"/srv/app","pcwd":"/srv/app"}"#).unwrap();
        // Older than the record: not this tab's session.
        let day = home.join(".codex/sessions/2026/12/11");
        std::fs::create_dir_all(&day).unwrap();
        let old = day.join("rollout-old.jsonl");
        std::fs::write(&old, codex_line("old-session", "/srv/app")).unwrap();
        let past = SystemTime::now() - std::time::Duration::from_secs(3600);
        std::fs::File::options().write(true).open(&old).unwrap().set_modified(past).unwrap();
        std::fs::File::options()
            .write(true)
            .open(&rec)
            .unwrap()
            .set_modified(past + std::time::Duration::from_secs(60))
            .unwrap();
        assert_eq!(resolve_local(&rec, home, None), None);
        std::fs::write(
            day.join("rollout-new.jsonl"),
            format!("{}\n{{\"more\":1}}\n", codex_line("new-session", "/srv/app")),
        )
        .unwrap();
        let s = resolve_local(&rec, home, None).unwrap();
        assert_eq!((s.agent, s.session.as_str(), s.pid), (Agent::Codex, "new-session", Some(7)));
        // $CODEX_HOME moves the store.
        assert_eq!(resolve_local(&rec, home, Some(&home.join("nowhere"))), None);
        assert_eq!(resolve_local(&home.join("missing.json"), home, None), None);
    }

    #[test]
    fn poll_answers_are_read_defensively() {
        let out = format!(
            "{AGENT_MARKER} tab-1 1\n{{\"agent\":\"codex\",\"pid\":\"9\",\"cwd\":\"/srv/app\",\"pcwd\":\"/srv/app\"}}\n\
             {FILE_MARKER} /h/.codex/sessions/2026/12/11/rollout-x.jsonl\n{}\n\
             {AGENT_MARKER} tab-2 0\n{{\"agent\":\"agy\",\"pid\":\"10\",\"cwd\":\"/srv\",\"pcwd\":\"/srv\"}}\n\
             {FILE_MARKER} /h/.gemini/antigravity-cli/conversations/conv-1.db\n\n\
             {AGENT_MARKER} ../bad 1\n{{\"agent\":\"agy\",\"pid\":\"1\"}}\n{FILE_MARKER} /x/conv-2.db\n\n\
             {AGENT_MARKER} tab-3 1\nnot json\n\
             @@codecraft-claude@@ tab-9 1\n{{\"hook\":{{}}}}\n",
            codex_line("sess-9", "/srv/app")
        );
        let found = parse_poll(&out);
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!((found[0].0.as_str(), found[0].1.session.as_str(), found[0].2), ("tab-1", "sess-9", true));
        assert_eq!(
            (found[1].0.as_str(), found[1].1.agent, found[1].1.session.as_str(), found[1].2),
            ("tab-2", Agent::Agy, "conv-1", false)
        );
        assert!(parse_poll("").is_empty() && parse_poll("garbage\n").is_empty());
    }

    /// The lookup script against real files: `sh` with a home of its own.
    #[cfg(unix)]
    #[test]
    fn the_poll_section_finds_sessions_written_since_the_start() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = home.join(".codecraft/terminals");
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("tab-1.agent.json");
        std::fs::write(&rec, r#"{"agent":"prime-agent","pid":"999999","cwd":"/srv/app","pcwd":"/srv/app"}"#).unwrap();
        let past = SystemTime::now() - std::time::Duration::from_secs(60);
        std::fs::File::options().write(true).open(&rec).unwrap().set_modified(past).unwrap();
        let store = home.join(".prime/agent/sessions");
        std::fs::create_dir_all(&store).unwrap();
        std::fs::write(store.join("01a1.jsonl"), "{\"type\":\"session\",\"id\":\"01a1\",\"cwd\":\"/srv/app\"}\n{}\n")
            .unwrap();
        let script = format!("d=\"$HOME/.codecraft/terminals\"\n{}", poll_section());
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(&script).env("HOME", home).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        let found = parse_poll(&text);
        assert_eq!(found.len(), 1, "{text}");
        assert_eq!((found[0].1.session.as_str(), found[0].2), ("01a1", false));
    }

    /// Codex's session headers are ~20 KB and a busy store has hundreds of them: the host sends
    /// a small summary of the newest, so the lookup's answer stays small and finds the
    /// conversation (not a helper thread, not whichever files `find` listed first).
    #[cfg(unix)]
    #[test]
    fn the_poll_section_summarises_big_codex_stores() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let d = home.join(".codecraft/terminals");
        std::fs::create_dir_all(&d).unwrap();
        let rec = d.join("tab-1.agent.json");
        std::fs::write(&rec, r#"{"agent":"codex","pid":"999999","cwd":"/srv/app","pcwd":"/srv/app"}"#).unwrap();
        let now = SystemTime::now();
        let at = |secs_ago: u64| now - std::time::Duration::from_secs(secs_ago);
        let touch = |p: &Path, t: SystemTime| std::fs::File::options().write(true).open(p).unwrap().set_modified(t).unwrap();
        touch(&rec, at(10_000));
        // Instructions mention ids and directories in escaped JSON: never mistaken for fields.
        let instructions = format!("{}\\\"id\\\":\\\"evil\\\",\\\"cwd\\\":\\\"/srv/app\\\"", "x".repeat(20_000));
        let header = |id: &str, extra: &str| {
            format!(
                r#"{{"timestamp":"t","type":"session_meta","payload":{{"account_scoped":true,"creator_user_id":"u-1","session_id":"{id}","id":"{id}"{extra},"cwd":"/srv/app","base_instructions":"{instructions}"}}}}"#
            )
        };
        let day = home.join(".codex/sessions/2026/12/22");
        std::fs::create_dir_all(&day).unwrap();
        // Sixty older sessions of other conversations, still newer than the tab's start.
        for i in 0..60 {
            let p = day.join(format!("rollout-old-{i:02}.jsonl"));
            std::fs::write(&p, header(&format!("old-{i:02}"), "")).unwrap();
            touch(&p, at(9_000 - i));
        }
        // The conversation, then its helper thread written last.
        let main = day.join("rollout-main.jsonl");
        std::fs::write(&main, format!("{}\n{{}}\n", header("01a26d47-main", ""))).unwrap();
        touch(&main, at(100));
        let guardian = day.join("rollout-guardian.jsonl");
        std::fs::write(&guardian, header("01a29f25-guard", r#","parent_thread_id":"01a26d47-main""#)).unwrap();
        touch(&guardian, at(10));

        let script = format!("d=\"$HOME/.codecraft/terminals\"\n{}", poll_section());
        let out = std::process::Command::new("/bin/sh").arg("-c").arg(&script).env("HOME", home).env_remove("CODEX_HOME").output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(text.len() < 20_000, "the answer is a summary, not the headers ({} bytes)", text.len());
        assert!(!text.contains("evil"), "escaped text inside a value is not a field");
        let found = parse_poll(&text);
        assert_eq!(found.len(), 1, "{text}");
        assert_eq!((found[0].1.session.as_str(), found[0].2), ("01a26d47-main", false), "{text}");
    }
}
