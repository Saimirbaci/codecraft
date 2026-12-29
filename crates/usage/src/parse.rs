//! One history line → usage records. Each parser takes only token counts, model names, timestamps
//! and ids; everything else in the line (the conversation) is skipped by serde unread.
//!
//! Formats (observed from the CLIs' files; see `docs/usage.md`):
//! - Claude Code `projects/**/*.jsonl`: `{"type":"assistant","timestamp","requestId","message":
//!   {"id","model","usage":{input_tokens, output_tokens, cache_creation_input_tokens,
//!   cache_read_input_tokens, cache_creation:{ephemeral_5m_input_tokens, ephemeral_1h_input_tokens}}}}`.
//!   A streamed reply is written once per content block with the same message id and request id;
//!   the store keeps one record per (id, request id), the one with the most output tokens.
//! - Codex `sessions/**/rollout-*.jsonl`: `{"type":"turn_context","payload":{"model"}}` and
//!   `{"type":"event_msg","payload":{"type":"token_count","info":{total_token_usage,
//!   last_token_usage},"rate_limits":{…}}}`; `input_tokens` includes `cached_input_tokens`.
//! - Grok `sessions/*/*/updates.jsonl`: `params.update.sessionUpdate == "turn_completed"` with
//!   `usage.modelUsage.<model>` (`inputTokens` includes `cachedReadTokens`; `costUsdTicks`, 1e-10 USD).
//! - Antigravity `brain/*/.system_generated/logs/transcript.jsonl`: `{"type":"PLANNER_RESPONSE",
//!   "model","input_tokens","cache_read_tokens","output_tokens","created_at","step_index"}`.
//! - Prime Agent `agent/telemetry.jsonl`: `{"name":"agent session ended","properties":{…tokens}}`.

use serde::Deserialize;
use serde_json::Value;

use crate::price::{HAIKU_LONG_SUFFIX, HAIKU_LONG_THRESHOLD, Tokens, normalize};
use crate::store::{CodexLimit, LimitWindow};
use crate::{fnv1a, lines::contains, time};

/// One model call (or turn) worth of usage.
#[derive(Clone, Debug, PartialEq)]
pub struct Record {
    /// De-duplication key (hashed ids); `None`: never de-duplicated.
    pub key: Option<u64>,
    pub ts: i64,
    pub model: String,
    pub tokens: Tokens,
    /// Cost the agent itself logged, USD.
    pub reported_cost: Option<f64>,
}

const UNKNOWN_MODEL: &str = "unknown";

fn model_or_unknown(m: Option<&str>) -> String {
    match m.map(str::trim) {
        Some(m) if !m.is_empty() => m.chars().take(120).collect(),
        _ => UNKNOWN_MODEL.to_string(),
    }
}

// ---------------------------------------------------------------- Claude Code

#[derive(Deserialize)]
struct ClaudeLine {
    #[serde(rename = "type")]
    kind: Option<String>,
    timestamp: Option<String>,
    #[serde(rename = "requestId")]
    request_id: Option<String>,
    message: Option<ClaudeMessage>,
}

#[derive(Deserialize)]
struct ClaudeMessage {
    id: Option<String>,
    model: Option<String>,
    usage: Option<ClaudeUsage>,
}

#[derive(Deserialize, Default)]
struct ClaudeUsage {
    input_tokens: Option<u64>,
    output_tokens: Option<u64>,
    cache_creation_input_tokens: Option<u64>,
    cache_read_input_tokens: Option<u64>,
    cache_creation: Option<ClaudeCacheCreation>,
}

#[derive(Deserialize, Default)]
struct ClaudeCacheCreation {
    ephemeral_5m_input_tokens: Option<u64>,
    ephemeral_1h_input_tokens: Option<u64>,
}

/// A Claude Code transcript line → its assistant message's usage.
pub fn claude(line: &[u8]) -> Option<Record> {
    if !contains(line, b"\"usage\"") || !contains(line, b"\"assistant\"") {
        return None;
    }
    let l: ClaudeLine = serde_json::from_slice(line).ok()?;
    if l.kind.as_deref() != Some("assistant") {
        return None;
    }
    let msg = l.message?;
    let u = msg.usage?;
    let model = msg.model.as_deref().unwrap_or(UNKNOWN_MODEL);
    if model == "<synthetic>" {
        return None;
    }
    let ts = time::parse_iso8601(l.timestamp.as_deref()?)?;
    let created = u.cache_creation_input_tokens.unwrap_or(0);
    let (short, long) = match &u.cache_creation {
        Some(c) => {
            let s = c.ephemeral_5m_input_tokens.unwrap_or(0);
            let l = c.ephemeral_1h_input_tokens.unwrap_or(0);
            // Anything the split does not cover counts as a 5-minute write.
            (s.saturating_add(created.saturating_sub(s.saturating_add(l))), l)
        }
        None => (created, 0),
    };
    let tokens = Tokens {
        input: u.input_tokens.unwrap_or(0),
        output: u.output_tokens.unwrap_or(0),
        cache_read: u.cache_read_input_tokens.unwrap_or(0),
        cache_write_short: short,
        cache_write_long: long,
    };
    let mut model = model_or_unknown(Some(model));
    let prompt = tokens.input.saturating_add(tokens.cache_read).saturating_add(tokens.cache_write());
    if normalize(&model).starts_with("claude-haiku-5-5") && prompt > HAIKU_LONG_THRESHOLD {
        model.push_str(HAIKU_LONG_SUFFIX);
    }
    // ccusage's rule: de-duplicate by message id + request id when both are present.
    let key = match (msg.id.as_deref(), l.request_id.as_deref()) {
        (Some(id), Some(req)) => Some(fnv1a(&[b"claude", id.as_bytes(), req.as_bytes()])),
        (Some(id), None) => Some(fnv1a(&[b"claude", id.as_bytes()])),
        _ => None,
    };
    Some(Record { key, ts, model, tokens, reported_cost: None })
}

// ---------------------------------------------------------------- Codex

/// Cumulative OpenAI-style usage (`input_tokens` includes cached and cache-written tokens).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct CodexUsage {
    #[serde(default)]
    pub input_tokens: u64,
    #[serde(default)]
    pub cached_input_tokens: u64,
    #[serde(default)]
    pub cache_write_input_tokens: u64,
    #[serde(default)]
    pub output_tokens: u64,
    #[serde(default)]
    pub total_tokens: u64,
}

impl CodexUsage {
    fn minus(&self, p: &CodexUsage) -> CodexUsage {
        CodexUsage {
            input_tokens: self.input_tokens.saturating_sub(p.input_tokens),
            cached_input_tokens: self.cached_input_tokens.saturating_sub(p.cached_input_tokens),
            cache_write_input_tokens: self.cache_write_input_tokens.saturating_sub(p.cache_write_input_tokens),
            output_tokens: self.output_tokens.saturating_sub(p.output_tokens),
            total_tokens: self.total_tokens.saturating_sub(p.total_tokens),
        }
    }

    fn tokens(&self) -> Tokens {
        Tokens {
            input: self
                .input_tokens
                .saturating_sub(self.cached_input_tokens)
                .saturating_sub(self.cache_write_input_tokens),
            output: self.output_tokens,
            cache_read: self.cached_input_tokens,
            cache_write_short: self.cache_write_input_tokens,
            cache_write_long: 0,
        }
    }
}

/// What a Codex rollout file's earlier lines established (kept between incremental reads).
#[derive(Clone, Debug, Default, PartialEq, Eq, serde::Serialize, Deserialize)]
pub struct CodexContext {
    pub model: Option<String>,
    pub prev_total: Option<CodexUsage>,
}

/// What a Codex line yielded.
#[derive(Debug, Default, PartialEq)]
pub struct CodexLine {
    pub record: Option<Record>,
    pub limits: Vec<CodexLimit>,
}

/// A Codex rollout line. `file_key` distinguishes files in the de-duplication key.
pub fn codex(line: &[u8], file_key: u64, ctx: &mut CodexContext) -> CodexLine {
    let mut out = CodexLine::default();
    if !contains(line, b"token_count") && !contains(line, b"turn_context") && !contains(line, b"session_meta") {
        return out;
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return out };
    let payload = v.get("payload").unwrap_or(&Value::Null);
    match v.get("type").and_then(Value::as_str) {
        Some("turn_context" | "session_meta") => {
            if let Some(m) = payload.get("model").and_then(Value::as_str).filter(|m| !m.is_empty()) {
                ctx.model = Some(model_or_unknown(Some(m)));
            }
            return out;
        }
        Some("event_msg") if payload.get("type").and_then(Value::as_str) == Some("token_count") => {}
        _ => return out,
    }
    let Some(ts) = v.get("timestamp").and_then(time::from_json) else { return out };
    if let Some(rl) = payload.get("rate_limits") {
        out.limits = codex_limits(rl, ts);
    }
    let info = payload.get("info").unwrap_or(&Value::Null);
    let usage = |k: &str| info.get(k).and_then(|u| serde_json::from_value::<CodexUsage>(u.clone()).ok());
    let total = usage("total_token_usage");
    let last = usage("last_token_usage");
    if total.is_some() && total == ctx.prev_total {
        // The same cumulative count again: a repeated event, not new usage.
        return out;
    }
    let delta = match (last, total, ctx.prev_total) {
        (Some(l), _, _) => Some(l),
        (None, Some(t), Some(p)) if t.total_tokens >= p.total_tokens => Some(t.minus(&p)),
        (None, Some(t), _) => Some(t),
        (None, None, _) => None,
    };
    if let Some(t) = total {
        ctx.prev_total = Some(t);
    }
    let Some(delta) = delta else { return out };
    let tokens = delta.tokens();
    if tokens.total() == 0 {
        return out;
    }
    let key_total = total.map_or(0, |t| t.total_tokens).to_le_bytes();
    let ts_bytes = ts.to_le_bytes();
    out.record = Some(Record {
        key: Some(fnv1a(&[
            b"codex",
            &file_key.to_le_bytes(),
            &ts_bytes,
            &key_total,
            &delta.total_tokens.to_le_bytes(),
        ])),
        ts,
        model: ctx.model.clone().unwrap_or_else(|| UNKNOWN_MODEL.to_string()),
        tokens,
        reported_cost: None,
    });
    out
}

fn codex_limits(rl: &Value, observed: i64) -> Vec<CodexLimit> {
    let window = |w: &Value| -> Option<LimitWindow> {
        let used = w.get("used_percent").and_then(Value::as_f64)?;
        let minutes = w.get("window_minutes").and_then(Value::as_u64);
        let resets_at = w
            .get("resets_at")
            .and_then(time::from_json)
            .or_else(|| w.get("resets_in_seconds").and_then(Value::as_i64).map(|s| observed.saturating_add(s)));
        Some(LimitWindow { used_percent: used.clamp(0.0, 100.0), window_minutes: minutes, resets_at })
    };
    let one = |rl: &Value| -> Option<CodexLimit> {
        let primary = rl.get("primary").and_then(window);
        let secondary = rl.get("secondary").and_then(window);
        if primary.is_none() && secondary.is_none() {
            return None;
        }
        let credits = rl.get("credits");
        Some(CodexLimit {
            limit_id: rl.get("limit_id").and_then(Value::as_str).unwrap_or("codex").chars().take(60).collect(),
            plan_type: rl.get("plan_type").and_then(Value::as_str).map(|s| s.chars().take(60).collect()),
            observed_at: observed,
            primary,
            secondary,
            credits_unlimited: credits.and_then(|c| c.get("unlimited")).and_then(Value::as_bool),
            credits_balance: credits.and_then(|c| c.get("balance")).and_then(|b| match b {
                Value::String(s) => Some(s.chars().take(40).collect()),
                Value::Number(n) => Some(n.to_string()),
                _ => None,
            }),
        })
    };
    match rl {
        Value::Array(items) => items.iter().filter_map(one).collect(),
        Value::Object(_) => one(rl).into_iter().collect(),
        _ => Vec::new(),
    }
}

// ---------------------------------------------------------------- Grok

/// A Grok session update line: one record per model of a completed turn.
pub fn grok(line: &[u8], file_key: u64) -> Vec<Record> {
    if !contains(line, b"turn_completed") || !contains(line, b"\"usage\"") {
        return Vec::new();
    }
    let Ok(v) = serde_json::from_slice::<Value>(line) else { return Vec::new() };
    let update = v.pointer("/params/update").unwrap_or(&Value::Null);
    if update.get("sessionUpdate").and_then(Value::as_str) != Some("turn_completed") {
        return Vec::new();
    }
    let Some(usage) = update.get("usage") else { return Vec::new() };
    let Some(ts) = v
        .get("timestamp")
        .and_then(time::from_json)
        .or_else(|| v.pointer("/params/_meta/agentTimestampMs").and_then(time::from_json))
    else {
        return Vec::new();
    };
    let event = v
        .pointer("/params/_meta/eventId")
        .and_then(Value::as_str)
        .map(|s| fnv1a(&[s.as_bytes()]))
        .unwrap_or_else(|| fnv1a(&[&file_key.to_le_bytes(), &ts.to_le_bytes()]));
    let record = |model: &str, u: &Value| -> Option<Record> {
        let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
        let read = n("cachedReadTokens");
        let write = n("cacheCreationTokens");
        let tokens = Tokens {
            input: n("inputTokens").saturating_sub(read).saturating_sub(write),
            output: n("outputTokens"),
            cache_read: read,
            cache_write_short: write,
            cache_write_long: 0,
        };
        if tokens.total() == 0 {
            return None;
        }
        Some(Record {
            key: Some(fnv1a(&[b"grok", &event.to_le_bytes(), model.as_bytes()])),
            ts,
            model: model_or_unknown(Some(model)),
            tokens,
            reported_cost: u.get("costUsdTicks").and_then(Value::as_f64).map(|t| t / 1e10),
        })
    };
    match usage.get("modelUsage").and_then(Value::as_object) {
        Some(per_model) if !per_model.is_empty() => per_model.iter().filter_map(|(m, u)| record(m, u)).collect(),
        _ => record(UNKNOWN_MODEL, usage).into_iter().collect(),
    }
}

// ---------------------------------------------------------------- Antigravity

/// An Antigravity transcript line (`input_tokens` excludes cache reads).
pub fn antigravity(line: &[u8], file_key: u64) -> Option<Record> {
    if !contains(line, b"\"output_tokens\"") {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    let n = |k: &str| v.get(k).and_then(Value::as_u64).unwrap_or(0);
    let tokens = Tokens {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_read: n("cache_read_tokens"),
        cache_write_short: n("cache_write_tokens"),
        cache_write_long: 0,
    };
    if tokens.total() == 0 {
        return None;
    }
    let ts = v.get("created_at").and_then(time::from_json)?;
    let step = v.get("step_index").and_then(Value::as_i64).unwrap_or(ts);
    Some(Record {
        key: Some(fnv1a(&[b"agy", &file_key.to_le_bytes(), &step.to_le_bytes()])),
        ts,
        model: model_or_unknown(v.get("model").and_then(Value::as_str)),
        tokens,
        reported_cost: None,
    })
}

// ---------------------------------------------------------------- Prime Agent

/// A Prime Agent telemetry line: the totals of an ended session (no model is logged).
pub fn prime(line: &[u8]) -> Option<Record> {
    if !contains(line, b"agent session ended") {
        return None;
    }
    let v: Value = serde_json::from_slice(line).ok()?;
    if v.get("name").and_then(Value::as_str) != Some("agent session ended") {
        return None;
    }
    let p = v.get("properties")?;
    let n = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
    let tokens = Tokens {
        input: n("input_tokens"),
        output: n("output_tokens"),
        cache_read: n("cache_read_tokens"),
        cache_write_short: n("cache_write_tokens"),
        cache_write_long: 0,
    };
    if tokens.total() == 0 {
        return None;
    }
    let ts = v.get("timestamp").and_then(time::from_json)?;
    let key = v.get("id").and_then(Value::as_str).map(|id| fnv1a(&[b"prime", id.as_bytes()]));
    Some(Record { key, ts, model: UNKNOWN_MODEL.to_string(), tokens, reported_cost: None })
}

#[cfg(test)]
pub(crate) use tests::claude_line;

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn claude_line(id: &str, req: &str, ts: &str, model: &str, out: u64) -> String {
        format!(
            r#"{{"type":"assistant","timestamp":"{ts}","requestId":"{req}","message":{{"id":"{id}","model":"{model}","role":"assistant","content":[{{"type":"text","text":"synthetic reply"}}],"usage":{{"input_tokens":10,"output_tokens":{out},"cache_creation_input_tokens":300,"cache_read_input_tokens":1000,"cache_creation":{{"ephemeral_5m_input_tokens":100,"ephemeral_1h_input_tokens":200}}}}}}}}"#
        )
    }

    #[test]
    fn claude_assistant_usage() {
        let r = claude(claude_line("msg_1", "req_1", "2026-12-28T10:00:00.000Z", "claude-opus-5-5", 50).as_bytes())
            .unwrap();
        assert_eq!(r.model, "claude-opus-5-5");
        assert_eq!(
            r.tokens,
            Tokens { input: 10, output: 50, cache_read: 1000, cache_write_short: 100, cache_write_long: 200 }
        );
        assert_eq!(
            r.key,
            claude(claude_line("msg_1", "req_1", "2026-12-28T11:00:00Z", "x", 1).as_bytes()).unwrap().key
        );
        assert_ne!(
            r.key,
            claude(claude_line("msg_1", "req_2", "2026-12-28T11:00:00Z", "x", 1).as_bytes()).unwrap().key
        );
        // Not an assistant line, synthetic, no usage, truncated or garbage: nothing.
        assert_eq!(claude(br#"{"type":"user","message":{"usage":{}},"x":"assistant"}"#), None);
        assert_eq!(claude(claude_line("m", "r", "2026-12-28T10:00:00Z", "<synthetic>", 1).as_bytes()), None);
        let full = claude_line("m", "r", "2026-12-28T10:00:00Z", "claude-opus-5-5", 1);
        assert_eq!(claude(&full.as_bytes()[..full.len() / 2]), None);
        assert_eq!(claude(b"\xff\xfe\"usage\" \"assistant\""), None);
        // Without the split, all cache writes are 5-minute ones.
        let r = claude(br#"{"type":"assistant","timestamp":"2026-12-28T10:00:00Z","message":{"model":"m","usage":{"cache_creation_input_tokens":7}}}"#).unwrap();
        assert_eq!((r.tokens.cache_write_short, r.tokens.cache_write_long, r.key), (7, 0, None));
    }

    #[test]
    fn claude_haiku_long_prompts_get_their_own_model_row() {
        let line = r#"{"type":"assistant","timestamp":"2026-12-28T10:00:00Z","message":{"id":"a","model":"claude-haiku-5-5","usage":{"input_tokens":5,"cache_read_input_tokens":100000}}}"#;
        assert_eq!(claude(line.as_bytes()).unwrap().model, "claude-haiku-5-5 (>100k)");
        let line = line.replace("100000", "99995");
        assert_eq!(claude(line.as_bytes()).unwrap().model, "claude-haiku-5-5");
    }

    fn token_count(ts: &str, total: (u64, u64, u64), last: Option<(u64, u64, u64)>) -> String {
        let u = |(i, c, o): (u64, u64, u64)| {
            format!(
                r#"{{"input_tokens":{i},"cached_input_tokens":{c},"cache_write_input_tokens":0,"output_tokens":{o},"reasoning_output_tokens":0,"total_tokens":{}}}"#,
                i + o
            )
        };
        let last = last.map(|l| format!(r#","last_token_usage":{}"#, u(l))).unwrap_or_default();
        format!(
            r#"{{"timestamp":"{ts}","type":"event_msg","payload":{{"type":"token_count","info":{{"total_token_usage":{}{last}}},"rate_limits":{{"limit_id":"codex","primary":{{"used_percent":42.5,"window_minutes":300,"resets_at":1798000000}},"secondary":{{"used_percent":10.0,"window_minutes":10080,"resets_in_seconds":3600}},"credits":{{"has_credits":true,"unlimited":false,"balance":"12.5"}},"plan_type":"pro"}}}}}}"#,
            u(total)
        )
    }

    #[test]
    fn codex_deltas_models_and_rate_limits() {
        let mut ctx = CodexContext::default();
        let turn = br#"{"timestamp":"2026-12-28T10:00:00Z","type":"turn_context","payload":{"model":"gpt-6.2-astra","cwd":"/x"}}"#;
        assert_eq!(codex(turn, 1, &mut ctx), CodexLine::default());
        assert_eq!(ctx.model.as_deref(), Some("gpt-6.2-astra"));
        // First event without last_token_usage: the whole total.
        let a = codex(token_count("2026-12-28T10:00:01Z", (1000, 800, 50), None).as_bytes(), 1, &mut ctx);
        let r = a.record.unwrap();
        assert_eq!(
            r.tokens,
            Tokens { input: 200, output: 50, cache_read: 800, cache_write_short: 0, cache_write_long: 0 }
        );
        assert_eq!(r.model, "gpt-6.2-astra");
        let lim = a.limits.first().unwrap();
        assert_eq!(lim.plan_type.as_deref(), Some("pro"));
        assert_eq!(lim.primary.unwrap().used_percent, 42.5);
        assert_eq!(lim.primary.unwrap().resets_at, Some(1_798_000_000));
        let observed = time::parse_iso8601("2026-12-28T10:00:01Z").unwrap();
        assert_eq!(lim.secondary.unwrap().resets_at, Some(observed + 3600));
        assert_eq!(lim.credits_balance.as_deref(), Some("12.5"));
        // The same cumulative total repeated: skipped.
        let dup = codex(token_count("2026-12-28T10:00:02Z", (1000, 800, 50), None).as_bytes(), 1, &mut ctx);
        assert_eq!(dup.record, None);
        // Next: the delta of the totals.
        let b =
            codex(token_count("2026-12-28T10:00:03Z", (1500, 1200, 80), None).as_bytes(), 1, &mut ctx).record.unwrap();
        assert_eq!((b.tokens.input, b.tokens.cache_read, b.tokens.output), (100, 400, 30));
        // last_token_usage wins when present.
        let c =
            codex(token_count("2026-12-28T10:00:04Z", (1600, 1200, 90), Some((100, 0, 10))).as_bytes(), 1, &mut ctx)
                .record
                .unwrap();
        assert_eq!((c.tokens.input, c.tokens.output), (100, 10));
        // Garbage and other lines are ignored.
        assert_eq!(codex(b"{\"token_count\"", 1, &mut ctx), CodexLine::default());
        assert_eq!(
            codex(br#"{"type":"response_item","payload":{"text":"token_count"}}"#, 1, &mut ctx),
            CodexLine::default()
        );
    }

    #[test]
    fn codex_limits_with_info_null() {
        let mut ctx = CodexContext::default();
        let line = br#"{"timestamp":"2026-12-28T10:00:00Z","type":"event_msg","payload":{"type":"token_count","info":null,"rate_limits":{"primary":{"used_percent":150.0,"window_minutes":10080,"resets_at":1798000000},"secondary":null}}}"#;
        let out = codex(line, 1, &mut ctx);
        assert_eq!(out.record, None);
        let l = out.limits.first().unwrap();
        assert_eq!(l.primary.unwrap().used_percent, 100.0, "clamped");
        assert_eq!(l.limit_id, "codex");
        assert!(l.secondary.is_none());
    }

    #[test]
    fn grok_turns_per_model_with_reported_cost() {
        let line = br#"{"timestamp":1798000000000,"method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"turn_completed","usage":{"inputTokens":1100,"outputTokens":20,"cachedReadTokens":1000,"cacheCreationTokens":0,"costUsdTicks":20000000000,"modelUsage":{"grok-4.6-build":{"inputTokens":1100,"outputTokens":20,"cachedReadTokens":1000,"cacheCreationTokens":0,"costUsdTicks":20000000000}}}},"_meta":{"eventId":"e1"}}}"#;
        let rs = grok(line, 9);
        assert_eq!(rs.len(), 1);
        let r = rs.first().unwrap();
        assert_eq!((r.tokens.input, r.tokens.cache_read, r.tokens.output), (100, 1000, 20));
        assert_eq!(r.reported_cost, Some(2.0));
        assert_eq!(r.ts, 1_798_000_000);
        assert_eq!(r.model, "grok-4.6-build");
        assert!(
            grok(
                br#"{"params":{"update":{"sessionUpdate":"agent_message_chunk","usage":{}}},"x":"turn_completed"}"#,
                9
            )
            .is_empty()
        );
    }

    #[test]
    fn antigravity_and_prime() {
        let a = antigravity(br#"{"step_index":3,"type":"PLANNER_RESPONSE","created_at":"2026-12-28T10:00:00Z","model":"gemini-x","input_tokens":5,"cache_read_tokens":50,"output_tokens":7}"#, 4).unwrap();
        assert_eq!((a.tokens.input, a.tokens.cache_read, a.tokens.output, a.model.as_str()), (5, 50, 7, "gemini-x"));
        assert_eq!(antigravity(br#"{"output_tokens":0,"created_at":"2026-12-28T10:00:00Z"}"#, 4), None);
        let p = prime(br#"{"id":"e","name":"agent session ended","timestamp":"2026-12-28T10:00:00Z","properties":{"input_tokens":3,"output_tokens":4,"cache_read_tokens":5,"cache_write_tokens":6}}"#).unwrap();
        assert_eq!(p.tokens.total(), 18);
        assert_eq!(p.model, "unknown");
        assert_eq!(
            prime(br#"{"name":"agent run completed","x":"agent session ended","properties":{"output_tokens":4}}"#),
            None
        );
    }
}
