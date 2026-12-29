//! The Usage screen's state: which agents' local histories the user allowed CodeCraft to read,
//! the aggregate ([`codecraft_usage::Store`]) and scans on a worker thread (load cache → read
//! appended bytes → save cache), drained in `Session::pump`. Nothing is read before the user
//! allows an agent; withdrawing permission forgets what was read for it.

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::mpsc::{Receiver, TryRecvError, channel};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use codecraft_usage::openrouter::{self, Credits, KeyInfo};
use codecraft_usage::{Agent, Billing, Query, Range, Roots, ScanReport, Store, scan, summary};

use crate::Session;

/// While the Usage window is open, a rescan (incremental: appended bytes only) runs this often.
pub const AUTO_REFRESH: Duration = Duration::from_secs(60);
const SETTINGS_FILE: &str = "settings.json";
const CACHE_FILE: &str = "cache.json";

/// Per-agent permission to read its local history. Absent: not asked yet.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct UsageSettings {
    #[serde(default)]
    pub agents: BTreeMap<Agent, bool>,
    /// How each agent is paid for (missing: [`Billing::default_for`]).
    #[serde(default)]
    pub billing: BTreeMap<Agent, Billing>,
    /// Ask OpenRouter for the key's usage and the account's credits (with the OpenRouter key
    /// from Settings or `OPENROUTER_API_KEY`).
    #[serde(default = "yes")]
    pub openrouter_account: bool,
}

fn yes() -> bool {
    true
}

impl Default for UsageSettings {
    fn default() -> Self {
        Self { agents: BTreeMap::new(), billing: BTreeMap::new(), openrouter_account: true }
    }
}

/// OpenRouter's figures for the configured key.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Account {
    pub key: Option<KeyInfo>,
    pub key_error: Option<String>,
    pub credits: Option<Credits>,
    pub credits_error: Option<String>,
    /// Unix seconds.
    pub checked_at: i64,
}

/// How often OpenRouter is asked while the window is open.
pub const ACCOUNT_REFRESH: Duration = Duration::from_secs(300);
const OPENROUTER_API: &str = "https://openrouter.ai/api/v1";

struct ScanDone {
    store: Store,
    report: ScanReport,
    utc_offset: i64,
    note: Option<String>,
    save_error: Option<String>,
}

#[derive(Default)]
pub struct UsageState {
    /// The Usage window is shown.
    pub open: bool,
    settings: Option<UsageSettings>,
    store: Option<Store>,
    rx: Option<Receiver<ScanDone>>,
    pub scanning: bool,
    /// A scan was asked for while one ran.
    rescan: bool,
    /// Agents whose data is dropped (before the next scan, by the worker).
    forget: Vec<Agent>,
    last_started: Option<Instant>,
    pub last_report: Option<ScanReport>,
    pub last_error: Option<String>,
    utc_offset: i64,
    /// Bumped whenever the data changes; views re-query only then.
    pub generation: u64,
    cache: HashMap<(Range, Option<Agent>), Value>,
    /// Tests: where settings and the cache live (instead of `~/.codecraft/usage`).
    pub dir_override: Option<PathBuf>,
    /// Tests: where the agents' histories are (instead of the home directory's).
    pub roots_override: Option<Roots>,
    /// OpenRouter's numbers for the key, and the request asking for them.
    pub account: Option<Account>,
    account_rx: Option<Receiver<Account>>,
    account_started: Option<Instant>,
    /// Tests: instead of `https://openrouter.ai/api/v1`.
    pub openrouter_api_override: Option<String>,
    /// Tests: ignore `OPENROUTER_API_KEY` from the environment.
    pub no_env_key: bool,
}

impl UsageState {
    fn dir(&self) -> Option<PathBuf> {
        if let Some(d) = &self.dir_override {
            return Some(d.clone());
        }
        if let Some(home) = std::env::var_os("CODECRAFT_HOME").filter(|h| !h.is_empty()) {
            return Some(PathBuf::from(home).join("usage"));
        }
        std::env::var_os("HOME").filter(|h| !h.is_empty()).map(|h| PathBuf::from(h).join(".codecraft").join("usage"))
    }

    fn roots(&self) -> Option<Roots> {
        self.roots_override.clone().or_else(Roots::from_process_env)
    }

    /// The permissions (read from disk the first time).
    pub fn settings(&mut self) -> &UsageSettings {
        if self.settings.is_none() {
            let loaded = self
                .dir()
                .and_then(|d| std::fs::read_to_string(d.join(SETTINGS_FILE)).ok())
                .and_then(|t| serde_json::from_str::<UsageSettings>(&t).ok())
                .unwrap_or_default();
            self.settings = Some(loaded);
        }
        self.settings.get_or_insert_with(UsageSettings::default)
    }

    /// The ledger of CodeCraft's own OpenRouter requests.
    pub fn ledger_path(&self) -> Option<PathBuf> {
        self.dir().map(|d| d.join(openrouter::LEDGER_FILE))
    }

    fn save_settings(&mut self, s: UsageSettings) -> Result<(), String> {
        if let Some(dir) = self.dir() {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
            std::fs::write(dir.join(SETTINGS_FILE), text).map_err(|e| e.to_string())?;
        }
        self.settings = Some(s);
        self.cache.clear();
        self.generation = self.generation.wrapping_add(1);
        Ok(())
    }

    /// How each agent is paid for.
    pub fn billing(&mut self) -> BTreeMap<Agent, Billing> {
        let set = self.settings().billing.clone();
        Agent::ALL.into_iter().map(|a| (a, set.get(&a).copied().unwrap_or_else(|| Billing::default_for(a)))).collect()
    }

    pub fn set_billing(&mut self, changes: &[(Agent, Billing)]) -> Result<(), String> {
        let mut s = self.settings().clone();
        for (a, b) in changes {
            s.billing.insert(*a, *b);
        }
        self.save_settings(s)
    }

    pub fn set_openrouter_account(&mut self, on: bool) -> Result<(), String> {
        let mut s = self.settings().clone();
        s.openrouter_account = on;
        if !on {
            self.account = None;
        }
        self.save_settings(s)
    }

    /// Ask OpenRouter for the key's usage and the account's credits (worker thread). `force`
    /// ignores [`ACCOUNT_REFRESH`] but not a request in flight or one in the last 15 seconds.
    pub fn refresh_account(&mut self, key: Option<String>, force: bool) -> bool {
        if !self.settings().openrouter_account || self.account_rx.is_some() {
            return false;
        }
        let Some(key) = key.filter(|k| !k.trim().is_empty()) else {
            self.account = None;
            return false;
        };
        let min = if force { Duration::from_secs(15) } else { ACCOUNT_REFRESH };
        if self.account_started.is_some_and(|t| t.elapsed() < min) {
            return false;
        }
        let base = self.openrouter_api_override.clone().unwrap_or_else(|| OPENROUTER_API.to_string());
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new().name("usage-openrouter".into()).spawn(move || {
            let headers = vec![("Authorization".to_string(), format!("Bearer {}", key.trim()))];
            let mut a = Account { checked_at: codecraft_usage::time::now_secs(), ..Account::default() };
            match crate::commit_ai::get(&format!("{base}/key"), &headers).and_then(|r| openrouter::parse_key(&r)) {
                Ok(k) => a.key = Some(k),
                Err(e) => a.key_error = Some(e),
            }
            match crate::commit_ai::get(&format!("{base}/credits"), &headers).and_then(|r| openrouter::parse_credits(&r))
            {
                Ok(c) => a.credits = Some(c),
                Err(e) => a.credits_error = Some(e),
            }
            let _ = tx.send(a);
        });
        if spawned.is_ok() {
            self.account_rx = Some(rx);
            self.account_started = Some(Instant::now());
        }
        spawned.is_ok()
    }

    /// The OpenRouter part of a summary: CodeCraft's own requests (exact costs from the ledger)
    /// and the key's figures.
    pub fn openrouter_json(&mut self, range: Range, key_configured: bool) -> Value {
        let now = codecraft_usage::time::now_secs();
        let entries = self.ledger_path().map(|p| openrouter::read(&p)).unwrap_or_default();
        let ledger = openrouter::ledger_view(&entries, now - range.secs(), now);
        json!({
            "enabled": self.settings().openrouter_account,
            "keyConfigured": key_configured,
            "checking": self.account_rx.is_some(),
            "ledger": ledger,
            "account": self.account,
        })
    }

    pub fn allowed(&mut self) -> Vec<Agent> {
        self.settings().agents.iter().filter(|(_, ok)| **ok).map(|(a, _)| *a).collect()
    }

    /// Sets permissions; returns the agents newly denied (their data is forgotten).
    pub fn set_allowed(&mut self, changes: &[(Agent, bool)]) -> Result<Vec<Agent>, String> {
        let mut s = self.settings().clone();
        let mut denied = Vec::new();
        for (a, ok) in changes {
            if s.agents.insert(*a, *ok) == Some(true) && !ok {
                denied.push(*a);
            }
        }
        if let Some(dir) = self.dir() {
            std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
            let text = serde_json::to_string_pretty(&s).map_err(|e| e.to_string())?;
            std::fs::write(dir.join(SETTINGS_FILE), text).map_err(|e| e.to_string())?;
        }
        self.settings = Some(s);
        if let Some(store) = &mut self.store {
            for a in &denied {
                store.forget(*a);
            }
        }
        self.forget.extend(denied.iter().copied());
        self.cache.clear();
        self.generation = self.generation.wrapping_add(1);
        Ok(denied)
    }

    /// Starts a scan of the allowed agents on a worker thread (or queues one after the running
    /// scan). Returns false when no agent is allowed.
    pub fn refresh(&mut self) -> bool {
        let allowed = self.allowed();
        if allowed.is_empty() && self.forget.is_empty() {
            return false;
        }
        if self.scanning {
            self.rescan = true;
            return true;
        }
        let Some(roots) = self.roots() else {
            self.last_error = Some("HOME is not set: cannot find the agents' histories".into());
            return false;
        };
        let cache_path = self.dir().map(|d| d.join(CACHE_FILE));
        let base = self.store.clone();
        let forget = std::mem::take(&mut self.forget);
        let (tx, rx) = channel();
        let spawned = std::thread::Builder::new().name("usage-scan".into()).spawn(move || {
            let (mut store, mut note) = match (base, &cache_path) {
                (Some(s), _) => (s, None),
                (None, Some(p)) => Store::load(p),
                (None, None) => (Store::new(), None),
            };
            for a in forget {
                store.forget(a);
            }
            let now = codecraft_usage::time::now_secs();
            let report = scan(&mut store, &roots, &allowed, now);
            let save_error = cache_path.as_ref().and_then(|p| store.save(p).err());
            if note.is_none() && report.agents.iter().any(|a| a.errors > 0) {
                note = Some("some history files could not be read".into());
            }
            let _ = tx.send(ScanDone { store, report, utc_offset: local_utc_offset(), note, save_error });
        });
        match spawned {
            Ok(_) => {
                self.rx = Some(rx);
                self.scanning = true;
                self.last_started = Some(Instant::now());
                true
            }
            Err(e) => {
                self.last_error = Some(format!("cannot start the usage scan: {e}"));
                false
            }
        }
    }

    /// The summary for `range` (and one agent), cached until the data changes.
    pub fn summary(&mut self, range: Range, agent: Option<Agent>) -> Value {
        if let Some(v) = self.cache.get(&(range, agent)) {
            return v.clone();
        }
        let allowed = self.allowed();
        let billing = self.settings().billing.clone();
        let Some(store) = &self.store else { return Value::Null };
        let q = Query {
            range,
            agent,
            allowed,
            now: codecraft_usage::time::now_secs(),
            utc_offset: self.utc_offset,
            billing,
        };
        let v = serde_json::to_value(summary(store, &q)).unwrap_or(Value::Null);
        self.cache.insert((range, agent), v.clone());
        v
    }

    /// One row per agent: permission, whether its history exists, whether it logs usage.
    pub fn sources(&mut self) -> Vec<Value> {
        let roots = self.roots();
        let settings = self.settings().clone();
        Agent::ALL
            .into_iter()
            .map(|a| {
                json!({
                    "agent": a,
                    "label": a.label(),
                    "allowed": settings.agents.get(&a),
                    "detected": roots.as_ref().is_some_and(|r| r.detected(a)),
                    "localUsage": codecraft_usage::scan::has_local_usage(a),
                    "files": self.store.as_ref().map_or(0, |s| s.file_count(a)),
                })
            })
            .collect()
    }

    /// Agents found on this machine that the user has not answered for yet.
    pub fn pending(&mut self) -> Vec<Agent> {
        let roots = self.roots();
        let settings = self.settings().clone();
        Agent::ALL
            .into_iter()
            .filter(|a| !settings.agents.contains_key(a) && roots.as_ref().is_some_and(|r| r.detected(*a)))
            .collect()
    }

    /// Nothing loaded or scanned yet (and no scan running).
    pub fn store_missing(&self) -> bool {
        self.store.is_none() && !self.scanning
    }

    pub fn scanned_at(&self) -> Option<i64> {
        self.store.as_ref().and_then(|s| s.scanned_at)
    }
}

/// The local zone's offset from UTC in seconds (`date +%z`, once per process; 0 if unknown).
fn local_utc_offset() -> i64 {
    static OFFSET: OnceLock<i64> = OnceLock::new();
    *OFFSET.get_or_init(|| {
        let Ok(out) = std::process::Command::new("date").arg("+%z").output() else { return 0 };
        parse_offset(String::from_utf8_lossy(&out.stdout).trim()).unwrap_or(0)
    })
}

fn parse_offset(s: &str) -> Option<i64> {
    let (sign, rest) = match s.as_bytes().first()? {
        b'+' => (1, s.get(1..)?),
        b'-' => (-1, s.get(1..)?),
        _ => return None,
    };
    let rest = rest.replace(':', "");
    if rest.len() != 4 || !rest.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    let h: i64 = rest.get(..2)?.parse().ok()?;
    let m: i64 = rest.get(2..)?.parse().ok()?;
    (h <= 18 && m < 60).then_some(sign * (h * 3600 + m * 60))
}

/// Drains a finished scan; starts the periodic rescan while the window is open.
/// The OpenRouter key CodeCraft knows: Settings (the AI provider keys), else `OPENROUTER_API_KEY`.
pub(crate) fn openrouter_key(s: &Session) -> Option<String> {
    s.ws.settings
        .commit_ai_keys
        .get("openrouter")
        .map(|k| k.trim().to_string())
        .filter(|k| !k.is_empty())
        .or_else(|| {
            (!s.usage.no_env_key)
                .then(|| std::env::var("OPENROUTER_API_KEY").ok())
                .flatten()
                .map(|k| k.trim().to_string())
                .filter(|k| !k.is_empty())
        })
}

pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    if s.usage.open && s.usage.account_rx.is_none() {
        let key = openrouter_key(s);
        if s.usage.refresh_account(key, false) {
            changed = true;
        }
    }
    let u = &mut s.usage;
    if let Some(rx) = &u.account_rx {
        match rx.try_recv() {
            Ok(a) => {
                u.account = Some(a);
                u.account_rx = None;
                u.generation = u.generation.wrapping_add(1);
                changed = true;
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                u.account_rx = None;
                changed = true;
            }
        }
    }
    if let Some(rx) = &u.rx {
        match rx.try_recv() {
            Ok(done) => {
                u.rx = None;
                u.scanning = false;
                u.store = Some(done.store);
                u.utc_offset = done.utc_offset;
                u.last_report = Some(done.report);
                u.last_error = done.save_error.map(|e| format!("cannot save the usage cache: {e}")).or(done.note);
                // Permissions withdrawn while it ran.
                let forget = std::mem::take(&mut u.forget);
                if let Some(store) = &mut u.store {
                    for a in &forget {
                        store.forget(*a);
                    }
                }
                u.forget = forget;
                u.cache.clear();
                u.generation = u.generation.wrapping_add(1);
                changed = true;
                if std::mem::take(&mut u.rescan) || !u.forget.is_empty() {
                    u.refresh();
                }
            }
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                u.rx = None;
                u.scanning = false;
                u.last_error = Some("the usage scan stopped unexpectedly".into());
                changed = true;
            }
        }
    }
    if u.open && !u.scanning && u.last_started.is_none_or(|t| t.elapsed() >= AUTO_REFRESH) && u.refresh() {
        changed = true;
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offsets() {
        assert_eq!(parse_offset("+0200"), Some(7200));
        assert_eq!(parse_offset("-05:30"), Some(-19_800));
        assert_eq!(parse_offset("+0000"), Some(0));
        for bad in ["", "0200", "+02", "+ab00", "+9900", "+02000"] {
            assert_eq!(parse_offset(bad), None, "{bad}");
        }
    }
}
