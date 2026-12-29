//! The aggregate: hourly buckets per agent × model, the de-duplication set, per-file read state
//! and the newest Codex limits. Persisted as one versioned JSON cache; a cache that does not parse
//! (or has another version) is dropped and rebuilt by a full rescan.

use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::Agent;
use crate::parse::{CodexContext, Record};
use crate::price::Tokens;

/// Days of hourly buckets kept.
pub const RETENTION_DAYS: i64 = 92;
/// Cache format version; another version is ignored and rebuilt.
pub const CACHE_VERSION: u32 = 1;
/// The cache is not read when larger than this (it is rebuilt instead).
pub const MAX_CACHE_BYTES: u64 = 256 << 20;
/// De-duplication entries kept at most (the oldest go first).
pub const MAX_SEEN: usize = 4_000_000;
const MAX_MODELS: usize = 4096;
const OTHER_MODEL: &str = "other";

/// Counts of one hour × agent × model.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Bucket {
    pub tokens: Tokens,
    pub messages: u64,
    /// Sum of costs the agent logged itself, USD, and how many messages carried one.
    pub reported_cost: f64,
    pub reported_messages: u64,
}

/// A record already counted: where, and with how many output tokens (a later copy of a streamed
/// message may carry more; the difference is added then).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
struct Seen(u32, u8, u16, u64);

/// How far a file has been read.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileState {
    pub agent: Agent,
    pub len: u64,
    pub offset: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex: Option<CodexContext>,
}

/// A rate-limit window: how much is used and when it resets.
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LimitWindow {
    pub used_percent: f64,
    pub window_minutes: Option<u64>,
    /// Unix seconds.
    pub resets_at: Option<i64>,
}

/// Codex's newest rate-limit snapshot for one limit id (written by Codex with every token count).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLimit {
    pub limit_id: String,
    pub plan_type: Option<String>,
    /// When Codex logged it (Unix seconds).
    pub observed_at: i64,
    pub primary: Option<LimitWindow>,
    pub secondary: Option<LimitWindow>,
    pub credits_unlimited: Option<bool>,
    pub credits_balance: Option<String>,
}

#[derive(Clone, Default, Debug)]
pub struct Store {
    models: Vec<String>,
    model_ix: HashMap<String, u16>,
    /// (hour since epoch, agent index, model index) → counts.
    buckets: BTreeMap<(u32, u8, u16), Bucket>,
    seen: HashMap<u64, Seen>,
    /// Keyed by a hash of the path (the cache keeps no paths).
    pub(crate) files: HashMap<u64, FileState>,
    pub(crate) codex_limits: Vec<CodexLimit>,
    /// Newest activity per agent (Unix seconds).
    last_activity: BTreeMap<Agent, i64>,
    /// When the last scan finished (Unix seconds).
    pub scanned_at: Option<i64>,
}

#[derive(Serialize, Deserialize)]
struct CacheFile {
    version: u32,
    models: Vec<String>,
    /// (hour, agent, model, [input, output, cache read, short write, long write, messages,
    /// reported messages], reported cost)
    buckets: Vec<(u32, u8, u16, [u64; 7], f64)>,
    seen: Vec<(u64, Seen)>,
    files: Vec<(u64, FileState)>,
    codex_limits: Vec<CodexLimit>,
    last_activity: Vec<(Agent, i64)>,
    scanned_at: Option<i64>,
}

fn hour_of(ts: i64) -> u32 {
    u32::try_from(ts.max(0) / 3600).unwrap_or(u32::MAX)
}

impl Store {
    pub fn new() -> Self {
        Self::default()
    }

    /// The model name for an index.
    pub fn model_name(&self, ix: u16) -> &str {
        self.models.get(usize::from(ix)).map_or(OTHER_MODEL, String::as_str)
    }

    fn intern(&mut self, model: &str) -> u16 {
        // The last slot is kept for "other" once the table is full.
        let model =
            if self.models.len() >= MAX_MODELS - 1 && !self.model_ix.contains_key(model) { OTHER_MODEL } else { model };
        if let Some(ix) = self.model_ix.get(model) {
            return *ix;
        }
        let ix = u16::try_from(self.models.len()).unwrap_or(u16::MAX);
        self.models.push(model.to_string());
        self.model_ix.insert(model.to_string(), ix);
        ix
    }

    /// Counts a record (once per key; a copy with more output tokens adds the difference).
    /// Records older than the retention window are ignored. Returns true when anything changed.
    pub fn add(&mut self, agent: Agent, r: &Record, now: i64) -> bool {
        if r.ts < now - RETENTION_DAYS * 86_400 {
            return false;
        }
        let hour = hour_of(r.ts);
        if let Some(key) = r.key
            && let Some(seen) = self.seen.get_mut(&key)
        {
            if r.tokens.output <= seen.3 {
                return false;
            }
            let delta = r.tokens.output - seen.3;
            seen.3 = r.tokens.output;
            let b = self.buckets.entry((seen.0, seen.1, seen.2)).or_default();
            b.tokens.output = b.tokens.output.saturating_add(delta);
            return true;
        }
        let model = self.intern(&r.model);
        if let Some(key) = r.key
            && self.seen.len() < MAX_SEEN
        {
            self.seen.insert(key, Seen(hour, agent.index(), model, r.tokens.output));
        }
        let b = self.buckets.entry((hour, agent.index(), model)).or_default();
        b.tokens.add(&r.tokens);
        b.messages = b.messages.saturating_add(1);
        if let Some(c) = r.reported_cost.filter(|c| c.is_finite() && *c >= 0.0) {
            b.reported_cost += c;
            b.reported_messages = b.reported_messages.saturating_add(1);
        }
        let last = self.last_activity.entry(agent).or_insert(r.ts);
        *last = (*last).max(r.ts);
        true
    }

    /// Keeps the newest snapshot per limit id.
    pub fn note_codex_limit(&mut self, l: CodexLimit) {
        let full = self.codex_limits.len() >= 16;
        match self.codex_limits.iter_mut().find(|x| x.limit_id == l.limit_id) {
            Some(x) if x.observed_at <= l.observed_at => *x = l,
            Some(_) => {}
            None if !full => self.codex_limits.push(l),
            None => {}
        }
    }

    /// Drops buckets and de-duplication entries older than the retention window.
    pub fn prune(&mut self, now: i64) {
        let cutoff = hour_of(now - RETENTION_DAYS * 86_400);
        self.buckets.retain(|(h, _, _), _| *h >= cutoff);
        self.seen.retain(|_, s| s.0 >= cutoff);
    }

    /// Forgets everything read for `agent` (its permission was withdrawn).
    pub fn forget(&mut self, agent: Agent) {
        let a = agent.index();
        self.buckets.retain(|(_, ag, _), _| *ag != a);
        self.seen.retain(|_, s| s.1 != a);
        self.files.retain(|_, f| f.agent != agent);
        self.last_activity.remove(&agent);
        if agent == Agent::Codex {
            self.codex_limits.clear();
        }
    }

    /// Buckets as (hour start in Unix seconds, agent, model, counts).
    pub fn buckets(&self) -> impl Iterator<Item = (i64, Agent, &str, &Bucket)> {
        self.buckets
            .iter()
            .filter_map(|((h, a, m), b)| Some((i64::from(*h) * 3600, Agent::from_index(*a)?, self.model_name(*m), b)))
    }

    pub fn codex_limits(&self) -> &[CodexLimit] {
        &self.codex_limits
    }

    pub fn last_activity(&self, agent: Agent) -> Option<i64> {
        self.last_activity.get(&agent).copied()
    }

    /// Files tracked for `agent`.
    pub fn file_count(&self, agent: Agent) -> usize {
        self.files.values().filter(|f| f.agent == agent).count()
    }

    pub fn seen_len(&self) -> usize {
        self.seen.len()
    }

    // ------------------------------------------------------------ cache

    pub fn to_json(&self) -> Result<String, String> {
        let mut seen: Vec<(u64, Seen)> = self.seen.iter().map(|(k, s)| (*k, *s)).collect();
        seen.sort_unstable_by_key(|(k, _)| *k);
        let mut files: Vec<(u64, FileState)> = self.files.iter().map(|(k, f)| (*k, f.clone())).collect();
        files.sort_unstable_by_key(|(k, _)| *k);
        let file = CacheFile {
            version: CACHE_VERSION,
            models: self.models.clone(),
            buckets: self
                .buckets
                .iter()
                .map(|((h, a, m), b)| {
                    let t = &b.tokens;
                    (
                        *h,
                        *a,
                        *m,
                        [
                            t.input,
                            t.output,
                            t.cache_read,
                            t.cache_write_short,
                            t.cache_write_long,
                            b.messages,
                            b.reported_messages,
                        ],
                        b.reported_cost,
                    )
                })
                .collect(),
            seen,
            files,
            codex_limits: self.codex_limits.clone(),
            last_activity: self.last_activity.iter().map(|(a, t)| (*a, *t)).collect(),
            scanned_at: self.scanned_at,
        };
        serde_json::to_string(&file).map_err(|e| e.to_string())
    }

    /// Parses a cache. `Err` for corrupt input or another version (rebuild then).
    pub fn from_json(text: &str) -> Result<Store, String> {
        let file: CacheFile = serde_json::from_str(text).map_err(|e| e.to_string())?;
        if file.version != CACHE_VERSION {
            return Err(format!("cache version {} (expected {CACHE_VERSION})", file.version));
        }
        if file.models.len() > MAX_MODELS || file.seen.len() > MAX_SEEN {
            return Err("cache is over its limits".into());
        }
        let mut s = Store { models: file.models, ..Store::default() };
        for (i, m) in s.models.iter().enumerate() {
            s.model_ix.insert(m.clone(), u16::try_from(i).map_err(|e| e.to_string())?);
        }
        let n_models = s.models.len();
        for (h, a, m, n, cost) in file.buckets {
            if Agent::from_index(a).is_none() || usize::from(m) >= n_models {
                return Err("cache refers to an unknown agent or model".into());
            }
            let [input, output, cache_read, cache_write_short, cache_write_long, messages, reported_messages] = n;
            s.buckets.insert(
                (h, a, m),
                Bucket {
                    tokens: Tokens { input, output, cache_read, cache_write_short, cache_write_long },
                    messages,
                    reported_cost: if cost.is_finite() { cost } else { 0.0 },
                    reported_messages,
                },
            );
        }
        s.seen = file.seen.into_iter().filter(|(_, x)| usize::from(x.2) < n_models).collect();
        s.files = file.files.into_iter().collect();
        s.codex_limits = file.codex_limits;
        s.last_activity = file.last_activity.into_iter().collect();
        s.scanned_at = file.scanned_at;
        Ok(s)
    }

    /// Loads the cache at `path`: an empty store when it is missing, too large or corrupt (the
    /// next scan rebuilds it). The second value says why it was dropped, if it was.
    pub fn load(path: &Path) -> (Store, Option<String>) {
        let Ok(meta) = std::fs::metadata(path) else { return (Store::new(), None) };
        if meta.len() > MAX_CACHE_BYTES {
            return (Store::new(), Some("usage cache too large; rebuilding".into()));
        }
        match std::fs::read_to_string(path).map_err(|e| e.to_string()).and_then(|t| Store::from_json(&t)) {
            Ok(s) => (s, None),
            Err(e) => (Store::new(), Some(format!("usage cache unreadable ({e}); rebuilding"))),
        }
    }

    /// Writes the cache atomically (temporary file, then rename).
    pub fn save(&self, path: &Path) -> Result<(), String> {
        let text = self.to_json()?;
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir).map_err(|e| e.to_string())?;
        }
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, text).map_err(|e| e.to_string())?;
        std::fs::rename(&tmp, path).map_err(|e| e.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(key: Option<u64>, ts: i64, model: &str, output: u64) -> Record {
        Record {
            key,
            ts,
            model: model.into(),
            tokens: Tokens { input: 10, output, ..Tokens::default() },
            reported_cost: None,
        }
    }

    const NOW: i64 = 1_798_000_000;

    #[test]
    fn dedupe_keeps_the_largest_output() {
        let mut s = Store::new();
        assert!(s.add(Agent::Claude, &rec(Some(1), NOW - 10, "m", 5), NOW));
        assert!(!s.add(Agent::Claude, &rec(Some(1), NOW - 10, "m", 5), NOW), "exact duplicate");
        assert!(!s.add(Agent::Claude, &rec(Some(1), NOW - 10, "m", 3), NOW), "smaller copy");
        assert!(s.add(Agent::Claude, &rec(Some(1), NOW - 10, "m", 9), NOW), "streamed copy with more output");
        let b: Vec<_> = s.buckets().collect();
        assert_eq!(b.len(), 1);
        let (_, a, m, bucket) = b.first().copied().unwrap();
        assert_eq!((a, m, bucket.messages, bucket.tokens.input, bucket.tokens.output), (Agent::Claude, "m", 1, 10, 9));
        // No key: never de-duplicated.
        s.add(Agent::Prime, &rec(None, NOW - 10, "unknown", 1), NOW);
        s.add(Agent::Prime, &rec(None, NOW - 10, "unknown", 1), NOW);
        assert_eq!(s.buckets().filter(|b| b.1 == Agent::Prime).map(|b| b.3.messages).sum::<u64>(), 2);
    }

    #[test]
    fn retention_and_prune() {
        let mut s = Store::new();
        assert!(!s.add(Agent::Codex, &rec(Some(1), NOW - 93 * 86_400, "m", 1), NOW));
        assert!(s.add(Agent::Codex, &rec(Some(2), NOW - 91 * 86_400, "m", 1), NOW));
        s.prune(NOW + 2 * 86_400);
        assert_eq!(s.buckets().count(), 0);
        assert_eq!(s.seen_len(), 0);
    }

    #[test]
    fn cache_round_trip_and_corruption() {
        let mut s = Store::new();
        s.add(Agent::Claude, &rec(Some(1), NOW - 10, "claude-opus-5-5", 5), NOW);
        let mut g = rec(Some(2), NOW - 7200, "grok-x", 5);
        g.reported_cost = Some(0.25);
        s.add(Agent::Grok, &g, NOW);
        s.files.insert(
            7,
            FileState {
                agent: Agent::Codex,
                len: 10,
                offset: 8,
                codex: Some(CodexContext { model: Some("gpt".into()), prev_total: None }),
            },
        );
        s.note_codex_limit(CodexLimit {
            limit_id: "codex".into(),
            plan_type: None,
            observed_at: 5,
            primary: None,
            secondary: None,
            credits_unlimited: None,
            credits_balance: None,
        });
        s.scanned_at = Some(NOW);
        let text = s.to_json().unwrap();
        let back = Store::from_json(&text).unwrap();
        assert_eq!(back.to_json().unwrap(), text);
        assert_eq!(back.buckets().count(), 2);
        assert_eq!(back.buckets().find(|b| b.1 == Agent::Grok).map(|b| b.3.reported_cost), Some(0.25));
        // Corrupt, truncated, wrong version, inconsistent: errors, not panics.
        assert!(Store::from_json(&text[..text.len() / 2]).is_err());
        assert!(Store::from_json("null").is_err());
        assert!(Store::from_json(&text.replacen("\"version\":1", "\"version\":99", 1)).is_err());
        let bad = r#"{"version":1,"models":[],"buckets":[[1,0,5,[1,1,1,1,1,1,1],0.0]],"seen":[],"files":[],"codex_limits":[],"last_activity":[],"scanned_at":null}"#;
        assert!(Store::from_json(bad).is_err());
        // load() turns a corrupt file into an empty store with a reason.
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cache.json");
        std::fs::write(&p, b"{not json").unwrap();
        let (st, why) = Store::load(&p);
        assert_eq!(st.buckets().count(), 0);
        assert!(why.is_some());
        s.save(&p).unwrap();
        let (st, why) = Store::load(&p);
        assert_eq!((st.buckets().count(), why), (2, None));
        let (st, why) = Store::load(&dir.path().join("missing.json"));
        assert_eq!((st.buckets().count(), why), (0, None));
    }

    #[test]
    fn newest_codex_limit_wins_and_forget_clears() {
        let mut s = Store::new();
        let l = |t| CodexLimit {
            limit_id: "codex".into(),
            plan_type: None,
            observed_at: t,
            primary: None,
            secondary: None,
            credits_unlimited: None,
            credits_balance: None,
        };
        s.note_codex_limit(l(10));
        s.note_codex_limit(l(5));
        assert_eq!(s.codex_limits().first().map(|l| l.observed_at), Some(10));
        s.note_codex_limit(l(20));
        assert_eq!(s.codex_limits().len(), 1);
        assert_eq!(s.codex_limits().first().map(|l| l.observed_at), Some(20));
        s.add(Agent::Codex, &rec(Some(1), NOW, "m", 1), NOW);
        s.add(Agent::Claude, &rec(Some(2), NOW, "m", 1), NOW);
        s.forget(Agent::Codex);
        assert!(s.codex_limits().is_empty());
        assert!(s.buckets().all(|b| b.1 == Agent::Claude));
        assert_eq!(s.last_activity(Agent::Codex), None);
    }
}
