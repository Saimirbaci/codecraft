//! OpenRouter's own figures, used instead of price-table estimates for anything billed through
//! OpenRouter:
//!
//! - **Ledger**: every OpenRouter reply carries the request's cost in `usage.cost` (always
//!   included; <https://openrouter.ai/docs/use-cases/usage-accounting>). CodeCraft's own requests
//!   (commit messages, inline completion, Modify Code) append one line per request to
//!   `openrouter.jsonl` next to the usage cache: time, feature, model, tokens and that cost.
//! - **Key**: `GET /api/v1/key` (any API key) reports the key's usage (total, today, this week,
//!   this month) and its limit and remaining limit, in USD. That covers every app using the key,
//!   agents like Prime Agent included.
//! - **Credits**: `GET /api/v1/credits` reports the account's purchased and used credits (a
//!   personal key works; organization accounts need a management key, so a 403 is expected
//!   there and shown as "not available").
//!
//! The network calls themselves are made by the engine; this module only parses and keeps
//! numbers. The ledger never holds prompts or replies.

use std::io::{BufRead, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use serde_json::Value;

pub const LEDGER_FILE: &str = "openrouter.jsonl";
/// The ledger is rotated (to `openrouter.1.jsonl`) beyond this size.
pub const MAX_LEDGER_BYTES: u64 = 8 << 20;
const MAX_LINE: usize = 4096;
const MAX_FEATURE: usize = 40;
const MAX_MODEL: usize = 120;

/// One request through OpenRouter.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Entry {
    /// Unix seconds.
    pub ts: i64,
    /// What made the request (`commit-message`, `inline-completion`, `modify-code`, …).
    pub feature: String,
    pub model: String,
    #[serde(default)]
    pub prompt_tokens: u64,
    #[serde(default)]
    pub completion_tokens: u64,
    #[serde(default)]
    pub cached_tokens: u64,
    /// What OpenRouter charged, USD (its credits).
    pub cost: f64,
    /// Bring-your-own-key request (the provider bills the inference; `cost` is OpenRouter's fee).
    #[serde(default)]
    pub byok: bool,
}

fn clip(s: &str, max: usize) -> String {
    s.chars().filter(|c| !c.is_control()).take(max).collect()
}

/// The ledger entry for an OpenRouter chat-completions reply (`None` if it has no cost: an
/// error, or not OpenRouter).
pub fn entry_from_reply(raw: &str, feature: &str, ts: i64) -> Option<Entry> {
    let v: Value = serde_json::from_str(raw.trim()).ok()?;
    let usage = v.get("usage")?;
    let cost = usage.get("cost").and_then(Value::as_f64).filter(|c| c.is_finite() && *c >= 0.0)?;
    let n = |p: &str| usage.pointer(p).and_then(Value::as_u64).unwrap_or(0);
    Some(Entry {
        ts,
        feature: clip(feature, MAX_FEATURE),
        model: clip(v.get("model").and_then(Value::as_str).unwrap_or("unknown"), MAX_MODEL),
        prompt_tokens: n("/prompt_tokens"),
        completion_tokens: n("/completion_tokens"),
        cached_tokens: n("/prompt_tokens_details/cached_tokens"),
        cost,
        byok: usage.get("is_byok").and_then(Value::as_bool).unwrap_or(false),
    })
}

fn rotated(path: &Path) -> PathBuf {
    path.with_file_name("openrouter.1.jsonl")
}

/// Append an entry (creating the folder, rotating a full ledger). The file is private (0600).
pub fn append(path: &Path, e: &Entry) -> std::io::Result<()> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_LEDGER_BYTES) {
        std::fs::rename(path, rotated(path))?;
    }
    let mut line = serde_json::to_string(e).map_err(std::io::Error::other)?;
    line.push('\n');
    let mut opts = std::fs::OpenOptions::new();
    opts.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    opts.open(path)?.write_all(line.as_bytes())
}

/// Every entry in the ledger (and its rotated part); bad lines are skipped.
pub fn read(path: &Path) -> Vec<Entry> {
    let mut out = Vec::new();
    for p in [rotated(path), path.to_path_buf()] {
        let Ok(f) = std::fs::File::open(&p) else { continue };
        for line in std::io::BufReader::new(f).lines().map_while(Result::ok) {
            if line.len() <= MAX_LINE
                && let Ok(e) = serde_json::from_str::<Entry>(&line)
                && e.cost.is_finite()
            {
                out.push(e);
            }
        }
    }
    out
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Group {
    pub name: String,
    pub requests: u64,
    pub tokens: u64,
    pub cost_usd: f64,
}

/// CodeCraft's own OpenRouter requests in a time range.
#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LedgerView {
    pub requests: u64,
    pub tokens: u64,
    pub cost_usd: f64,
    pub by_feature: Vec<Group>,
    pub by_model: Vec<Group>,
}

/// Sum the entries with `from <= ts <= to`.
pub fn ledger_view(entries: &[Entry], from: i64, to: i64) -> LedgerView {
    let mut v = LedgerView::default();
    let add = |groups: &mut Vec<Group>, name: &str, e: &Entry| {
        let i = match groups.iter().position(|g| g.name == name) {
            Some(i) => i,
            None => {
                groups.push(Group { name: name.to_string(), ..Group::default() });
                groups.len() - 1
            }
        };
        if let Some(g) = groups.get_mut(i) {
            g.requests += 1;
            g.tokens = g.tokens.saturating_add(e.prompt_tokens.saturating_add(e.completion_tokens));
            g.cost_usd += e.cost;
        }
    };
    for e in entries.iter().filter(|e| e.ts >= from && e.ts <= to) {
        v.requests += 1;
        v.tokens = v.tokens.saturating_add(e.prompt_tokens.saturating_add(e.completion_tokens));
        v.cost_usd += e.cost;
        add(&mut v.by_feature, &e.feature, e);
        add(&mut v.by_model, &e.model, e);
    }
    for g in [&mut v.by_feature, &mut v.by_model] {
        g.sort_by(|a, b| b.cost_usd.total_cmp(&a.cost_usd));
    }
    v
}

/// `GET /api/v1/key`: the key's spend and limit, USD.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct KeyInfo {
    pub label: Option<String>,
    pub usage: f64,
    pub usage_daily: Option<f64>,
    pub usage_weekly: Option<f64>,
    pub usage_monthly: Option<f64>,
    /// `None`: no limit on the key.
    pub limit: Option<f64>,
    pub limit_remaining: Option<f64>,
    /// `daily`, `weekly`, `monthly` or none.
    pub limit_reset: Option<String>,
    pub is_free_tier: bool,
}

/// `GET /api/v1/credits`: the account's credits, USD.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credits {
    pub total_credits: f64,
    pub total_usage: f64,
    pub remaining: f64,
}

/// OpenRouter's error message, if the reply is an error.
fn error_of(v: &Value) -> Option<String> {
    let e = v.get("error")?;
    let msg = e.get("message").and_then(Value::as_str).or_else(|| e.as_str()).unwrap_or("request failed");
    let code = e.get("code").and_then(Value::as_i64);
    Some(match code {
        Some(c) => format!("{} ({c})", clip(msg, 200)),
        None => clip(msg, 200),
    })
}

fn data_of(raw: &str) -> Result<Value, String> {
    let v: Value = serde_json::from_str(raw.trim()).map_err(|_| {
        let head = clip(raw.trim(), 120);
        if head.is_empty() { "OpenRouter sent an empty reply".to_string() } else { format!("unexpected reply: {head}") }
    })?;
    if let Some(e) = error_of(&v) {
        return Err(e);
    }
    v.get("data").cloned().ok_or_else(|| "OpenRouter's reply has no data".to_string())
}

fn num(v: &Value, k: &str) -> Option<f64> {
    v.get(k).and_then(Value::as_f64).filter(|x| x.is_finite())
}

pub fn parse_key(raw: &str) -> Result<KeyInfo, String> {
    let d = data_of(raw)?;
    Ok(KeyInfo {
        label: d.get("label").and_then(Value::as_str).map(|s| clip(s, 80)),
        usage: num(&d, "usage").unwrap_or(0.0),
        usage_daily: num(&d, "usage_daily"),
        usage_weekly: num(&d, "usage_weekly"),
        usage_monthly: num(&d, "usage_monthly"),
        limit: num(&d, "limit"),
        limit_remaining: num(&d, "limit_remaining"),
        limit_reset: d.get("limit_reset").and_then(Value::as_str).map(|s| clip(s, 20)),
        is_free_tier: d.get("is_free_tier").and_then(Value::as_bool).unwrap_or(false),
    })
}

pub fn parse_credits(raw: &str) -> Result<Credits, String> {
    let d = data_of(raw)?;
    let total_credits = num(&d, "total_credits").ok_or("OpenRouter's reply has no total_credits")?;
    let total_usage = num(&d, "total_usage").unwrap_or(0.0);
    Ok(Credits { total_credits, total_usage, remaining: total_credits - total_usage })
}

#[cfg(test)]
mod tests {
    use super::*;

    const REPLY: &str = r#"{"id":"gen-1","model":"openai/gpt-4o-mini","choices":[{"message":{"content":"x"}}],
        "usage":{"prompt_tokens":120,"completion_tokens":30,"total_tokens":150,"cost":0.000123,
        "prompt_tokens_details":{"cached_tokens":100},"is_byok":false}}"#;

    #[test]
    fn reply_cost_is_taken_from_openrouter() {
        let e = entry_from_reply(REPLY, "commit-message", 1000).unwrap();
        assert_eq!(e.model, "openai/gpt-4o-mini");
        assert_eq!((e.prompt_tokens, e.completion_tokens, e.cached_tokens), (120, 30, 100));
        assert!((e.cost - 0.000123).abs() < 1e-12);
        assert!(!e.byok);
        // No cost (an error, another provider): nothing to record.
        assert!(entry_from_reply(r#"{"error":{"message":"no"}}"#, "x", 1).is_none());
        assert!(entry_from_reply(r#"{"usage":{"prompt_tokens":1}}"#, "x", 1).is_none());
        assert!(entry_from_reply(r#"{"usage":{"cost":-1}}"#, "x", 1).is_none());
        assert!(entry_from_reply("not json", "x", 1).is_none());
    }

    #[test]
    fn ledger_appends_rotates_and_sums() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("usage").join(LEDGER_FILE);
        let mut e = entry_from_reply(REPLY, "commit-message", 100).unwrap();
        append(&path, &e).unwrap();
        e.ts = 200;
        e.feature = "inline-completion".into();
        e.cost = 0.5;
        append(&path, &e).unwrap();
        std::fs::OpenOptions::new().append(true).open(&path).unwrap().write_all(b"garbage\n{\"ts\":1}\n").unwrap();
        let all = read(&path);
        assert_eq!(all.len(), 2);
        let v = ledger_view(&all, 150, 300);
        assert_eq!(v.requests, 1);
        assert_eq!(v.by_feature[0].name, "inline-completion");
        let v = ledger_view(&all, 0, 300);
        assert_eq!(v.requests, 2);
        assert!((v.cost_usd - 0.500123).abs() < 1e-9);
        assert_eq!(v.by_model.len(), 1);
        assert_eq!(v.by_feature[0].name, "inline-completion", "most expensive first");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // A full ledger is rotated; both parts are still read.
        let f = std::fs::OpenOptions::new().append(true).open(&path).unwrap();
        f.set_len(MAX_LEDGER_BYTES + 1).unwrap();
        append(&path, &e).unwrap();
        assert!(rotated(&path).exists());
        assert!(read(&path).len() >= 3);
    }

    #[test]
    fn key_and_credits_replies() {
        let k = parse_key(
            r#"{"data":{"label":"sk-or-v1-abc...","usage":12.5,"usage_daily":0.25,"usage_weekly":3.0,
            "usage_monthly":9.0,"limit":20,"limit_remaining":7.5,"limit_reset":"monthly","is_free_tier":false}}"#,
        )
        .unwrap();
        assert_eq!(k.usage, 12.5);
        assert_eq!(k.limit_remaining, Some(7.5));
        assert_eq!(k.limit_reset.as_deref(), Some("monthly"));
        let unlimited = parse_key(r#"{"data":{"usage":1,"limit":null,"limit_remaining":null}}"#).unwrap();
        assert_eq!(unlimited.limit, None);
        let c = parse_credits(r#"{"data":{"total_credits":50,"total_usage":12.25}}"#).unwrap();
        assert!((c.remaining - 37.75).abs() < 1e-9);
        let denied = parse_credits(r#"{"error":{"code":403,"message":"Only management keys can perform this operation"}}"#);
        assert_eq!(denied.unwrap_err(), "Only management keys can perform this operation (403)");
        assert!(parse_key("").is_err());
        assert!(parse_key("<html>").is_err());
        assert!(parse_key(r#"{"nodata":1}"#).is_err());
    }
}
