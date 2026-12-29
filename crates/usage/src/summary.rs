//! Totals, tables, a series and limits for a time range, computed from a [`Store`].

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::price::{Tokens, cache_savings, cost, price_for};
use crate::store::{Bucket, CodexLimit, LimitWindow, Store};
use crate::billing::Billing;
use crate::{Agent, time};

/// Claude Code's usage blocks are five hours long (as ccusage computes them).
pub const BLOCK_SECS: i64 = 5 * 3600;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum Range {
    #[serde(rename = "24h")]
    Day,
    #[serde(rename = "7d")]
    Week,
    #[serde(rename = "30d")]
    Month,
    #[serde(rename = "90d")]
    Quarter,
}

impl Range {
    pub const ALL: [Range; 4] = [Range::Day, Range::Week, Range::Month, Range::Quarter];

    pub fn id(self) -> &'static str {
        match self {
            Range::Day => "24h",
            Range::Week => "7d",
            Range::Month => "30d",
            Range::Quarter => "90d",
        }
    }

    pub fn parse(s: &str) -> Option<Range> {
        Range::ALL.into_iter().find(|r| r.id() == s)
    }

    pub fn secs(self) -> i64 {
        match self {
            Range::Day => 86_400,
            Range::Week => 7 * 86_400,
            Range::Month => 30 * 86_400,
            Range::Quarter => 90 * 86_400,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Query {
    pub range: Range,
    /// Only this agent.
    pub agent: Option<Agent>,
    /// Only these agents (the ones the user allowed).
    pub allowed: Vec<Agent>,
    pub now: i64,
    /// Local time zone offset from UTC, seconds (for day boundaries and hour labels).
    pub utc_offset: i64,
    /// How each agent is paid for (missing: [`Billing::default_for`]).
    pub billing: BTreeMap<Agent, Billing>,
}

impl Query {
    pub fn billing_of(&self, agent: Agent) -> Billing {
        self.billing.get(&agent).copied().unwrap_or_else(|| Billing::default_for(agent))
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Totals {
    pub tokens: u64,
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write: u64,
    pub messages: u64,
    /// API-equivalent value of the priced (or self-reported) part, USD, whatever the billing.
    pub cost_usd: f64,
    /// Estimated money spent per token: agents billed with an API key only (subscriptions are
    /// flat; OpenRouter's real cost is reported separately).
    pub spend_usd: f64,
    /// Tokens used on subscription plans.
    pub subscription_tokens: u64,
    /// Tokens of agents billed through OpenRouter.
    pub openrouter_tokens: u64,
    /// Tokens of models without a price: their cost is unknown and not in `cost_usd`.
    pub unpriced_tokens: u64,
    pub cache_savings_usd: f64,
}

impl Totals {
    fn add_bucket(&mut self, model: &str, b: &Bucket, billing: Billing) {
        let t = &b.tokens;
        self.tokens = self.tokens.saturating_add(t.total());
        self.input = self.input.saturating_add(t.input);
        self.output = self.output.saturating_add(t.output);
        self.cache_read = self.cache_read.saturating_add(t.cache_read);
        self.cache_write = self.cache_write.saturating_add(t.cache_write());
        self.messages = self.messages.saturating_add(b.messages);
        let (c, unpriced, saved) = bucket_cost(model, b);
        self.cost_usd += c;
        match billing {
            Billing::Api => self.spend_usd += c,
            Billing::Subscription => self.subscription_tokens = self.subscription_tokens.saturating_add(t.total()),
            Billing::Openrouter => self.openrouter_tokens = self.openrouter_tokens.saturating_add(t.total()),
        }
        self.unpriced_tokens = self.unpriced_tokens.saturating_add(unpriced);
        self.cache_savings_usd += saved;
    }
}

/// (cost USD, tokens without a price, cache savings USD) of a bucket.
fn bucket_cost(model: &str, b: &Bucket) -> (f64, u64, f64) {
    if let Some(p) = price_for(model) {
        return (cost(&b.tokens, &p), 0, cache_savings(&b.tokens, &p));
    }
    if b.reported_messages > 0 {
        // The agent logged its own cost (Grok); messages without one are unknown.
        let unpriced = if b.reported_messages >= b.messages {
            0
        } else {
            let share = (b.messages - b.reported_messages) as f64 / b.messages.max(1) as f64;
            (b.tokens.total() as f64 * share) as u64
        };
        return (b.reported_cost, unpriced, 0.0);
    }
    (0.0, b.tokens.total(), 0.0)
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AgentRow {
    pub agent: Agent,
    pub label: &'static str,
    pub billing: Billing,
    pub last_activity: Option<i64>,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ModelRow {
    pub agent: Agent,
    pub model: String,
    /// False when the price table does not know the model (and the agent logged no cost).
    pub priced: bool,
    #[serde(flatten)]
    pub totals: Totals,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Point {
    /// `YYYY-MM-DD` (days) or `HH:00` (hours), local time.
    pub label: String,
    /// Start, Unix seconds.
    pub start: i64,
    pub tokens: u64,
    /// API-equivalent value.
    pub cost_usd: f64,
    /// Estimated spend of API-key agents.
    pub spend_usd: f64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WindowView {
    pub used_percent: f64,
    pub remaining_percent: f64,
    pub window_minutes: Option<u64>,
    pub resets_at: Option<i64>,
    pub resets_in_secs: Option<i64>,
    /// The reset time passed since Codex logged this: the window has reset, the numbers are old.
    pub stale: bool,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct CodexLimitView {
    pub limit_id: String,
    pub plan_type: Option<String>,
    pub observed_at: i64,
    pub primary: Option<WindowView>,
    pub secondary: Option<WindowView>,
    pub credits_unlimited: Option<bool>,
    pub credits_balance: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Block {
    pub start: i64,
    pub end: i64,
    pub active: bool,
    pub resets_in_secs: i64,
    pub tokens: u64,
    pub cost_usd: f64,
    pub messages: u64,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ClaudeLimits {
    /// The current 5-hour block, if Claude Code was used in the last five hours.
    pub block: Option<Block>,
    /// The last seven days (rolling).
    pub week: Totals,
    pub note: &'static str,
}

pub const CLAUDE_LIMITS_NOTE: &str = "Claude Code does not save the plan's remaining limit to disk: the 5-hour block and the \
     weekly total are computed from local history, and the exact remaining percentage is not available locally.";

#[derive(Clone, Debug, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Limits {
    pub codex: Vec<CodexLimitView>,
    pub claude: Option<ClaudeLimits>,
}

#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Summary {
    pub range: Range,
    pub from: i64,
    pub to: i64,
    pub totals: Totals,
    pub agents: Vec<AgentRow>,
    pub models: Vec<ModelRow>,
    /// `hour` for 24h, else `day`.
    pub series_unit: &'static str,
    pub series: Vec<Point>,
    pub limits: Limits,
    pub scanned_at: Option<i64>,
    pub estimate_note: &'static str,
}

pub const ESTIMATE_NOTE: &str = "Subscriptions are flat plans: their usage is shown as tokens and plan limits, and \
     their API-equivalent value is an estimate from public per-token prices (Grok: the cost it logs). Spend counts only \
     agents billed per token with an API key; OpenRouter's own figures are shown separately.";

/// The summary of `q` over `store`.
pub fn summary(store: &Store, q: &Query) -> Summary {
    let to = q.now;
    let from = to - q.range.secs();
    let include = |a: Agent| q.allowed.contains(&a) && q.agent.is_none_or(|x| x == a);
    let hourly = q.range == Range::Day;
    // Series slots: 24 hours ending with the current one, or N local days ending today.
    let (slot_secs, slots) = if hourly { (3600, 24) } else { (86_400, q.range.secs() / 86_400) };
    let local_floor = |t: i64| (t + q.utc_offset).div_euclid(slot_secs) * slot_secs - q.utc_offset;
    let last_slot = local_floor(to);
    let first_slot = last_slot - (slots - 1) * slot_secs;
    let mut series: Vec<Point> = (0..slots)
        .map(|i| {
            let start = first_slot + i * slot_secs;
            let local = start + q.utc_offset;
            let label = if hourly {
                format!("{:02}:00", local.rem_euclid(86_400) / 3600)
            } else {
                time::date_label(local.div_euclid(86_400))
            };
            Point { label, start, tokens: 0, cost_usd: 0.0, spend_usd: 0.0 }
        })
        .collect();

    let mut totals = Totals::default();
    let mut agents: BTreeMap<Agent, Totals> = BTreeMap::new();
    let mut models: BTreeMap<(Agent, String), Totals> = BTreeMap::new();
    for (start, agent, model, b) in store.buckets() {
        // An hour counts when it overlaps the range.
        if start + 3600 <= from || start > to || !include(agent) {
            continue;
        }
        let billing = q.billing_of(agent);
        totals.add_bucket(model, b, billing);
        agents.entry(agent).or_default().add_bucket(model, b, billing);
        models.entry((agent, model.to_string())).or_default().add_bucket(model, b, billing);
        let ix = (local_floor(start) - first_slot).div_euclid(slot_secs);
        if let Some(p) = usize::try_from(ix).ok().and_then(|i| series.get_mut(i)) {
            p.tokens = p.tokens.saturating_add(b.tokens.total());
            let c = bucket_cost(model, b).0;
            p.cost_usd += c;
            if billing == Billing::Api {
                p.spend_usd += c;
            }
        }
    }
    let mut agent_rows: Vec<AgentRow> = agents
        .into_iter()
        .map(|(agent, totals)| AgentRow {
            agent,
            label: agent.label(),
            billing: q.billing_of(agent),
            last_activity: store.last_activity(agent),
            totals,
        })
        .collect();
    agent_rows
        .sort_by(|a, b| b.totals.cost_usd.total_cmp(&a.totals.cost_usd).then(b.totals.tokens.cmp(&a.totals.tokens)));
    let mut model_rows: Vec<ModelRow> = models
        .into_iter()
        .map(|((agent, model), totals)| ModelRow { priced: totals.unpriced_tokens == 0, agent, model, totals })
        .collect();
    model_rows
        .sort_by(|a, b| b.totals.cost_usd.total_cmp(&a.totals.cost_usd).then(b.totals.tokens.cmp(&a.totals.tokens)));

    let limits = Limits {
        codex: if include(Agent::Codex) {
            store.codex_limits().iter().map(|l| codex_view(l, q.now)).collect()
        } else {
            Vec::new()
        },
        claude: include(Agent::Claude).then(|| claude_limits(store, q.now)),
    };
    Summary {
        range: q.range,
        from,
        to,
        totals,
        agents: agent_rows,
        models: model_rows,
        series_unit: if hourly { "hour" } else { "day" },
        series,
        limits,
        scanned_at: store.scanned_at,
        estimate_note: ESTIMATE_NOTE,
    }
}

fn window_view(w: &LimitWindow, observed: i64, now: i64) -> WindowView {
    let stale = w.resets_at.is_some_and(|r| r <= now && r > observed);
    WindowView {
        used_percent: w.used_percent,
        remaining_percent: (100.0 - w.used_percent).clamp(0.0, 100.0),
        window_minutes: w.window_minutes,
        resets_at: w.resets_at,
        resets_in_secs: w.resets_at.map(|r| (r - now).max(0)),
        stale,
    }
}

fn codex_view(l: &CodexLimit, now: i64) -> CodexLimitView {
    CodexLimitView {
        limit_id: l.limit_id.clone(),
        plan_type: l.plan_type.clone(),
        observed_at: l.observed_at,
        primary: l.primary.as_ref().map(|w| window_view(w, l.observed_at, now)),
        secondary: l.secondary.as_ref().map(|w| window_view(w, l.observed_at, now)),
        credits_unlimited: l.credits_unlimited,
        credits_balance: l.credits_balance.clone(),
    }
}

/// Claude Code's current 5-hour block and rolling week. Blocks follow ccusage: a block starts at
/// the hour of the first message after a break, lasts five hours, and a new one starts with the
/// first message after it ends or after five idle hours. Buckets are hourly, so the idle-gap test
/// is to the hour.
pub fn claude_limits(store: &Store, now: i64) -> ClaudeLimits {
    let mut hours: BTreeMap<i64, (Tokens, u64, f64)> = BTreeMap::new();
    let mut week = Totals::default();
    for (start, agent, model, b) in store.buckets() {
        if agent != Agent::Claude || start > now {
            continue;
        }
        if start + 3600 > now - 7 * 86_400 {
            week.add_bucket(model, b, Billing::Subscription);
        }
        // Two days back is enough to find where the current block started.
        if start >= now - 2 * 86_400 {
            let e = hours.entry(start).or_default();
            e.0.add(&b.tokens);
            e.1 = e.1.saturating_add(b.messages);
            e.2 += bucket_cost(model, b).0;
        }
    }
    let mut block: Option<(i64, i64, Tokens, u64, f64)> = None; // (start, last hour, tokens, messages, cost)
    for (h, (t, m, c)) in hours {
        match &mut block {
            Some((start, last, tok, msgs, cost)) if h < *start + BLOCK_SECS && h - *last < BLOCK_SECS => {
                *last = h;
                tok.add(&t);
                *msgs = msgs.saturating_add(m);
                *cost += c;
            }
            _ => block = Some((h, h, t, m, c)),
        }
    }
    let block = block.and_then(|(start, last, tokens, messages, cost_usd)| {
        let end = start + BLOCK_SECS;
        let active = now < end && now - last < BLOCK_SECS;
        active.then_some(Block {
            start,
            end,
            active,
            resets_in_secs: (end - now).max(0),
            tokens: tokens.total(),
            cost_usd,
            messages,
        })
    });
    ClaudeLimits { block, week, note: CLAUDE_LIMITS_NOTE }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse::Record;

    // 2026-12-23T04:26:40Z
    const NOW: i64 = 1_798_000_000;

    fn add(s: &mut Store, agent: Agent, key: u64, ts: i64, model: &str, t: Tokens, cost: Option<f64>) {
        s.add(agent, &Record { key: Some(key), ts, model: model.into(), tokens: t, reported_cost: cost }, NOW);
    }

    fn tok(input: u64, output: u64, cache_read: u64) -> Tokens {
        Tokens { input, output, cache_read, ..Tokens::default() }
    }

    fn q(range: Range) -> Query {
        Query { range, agent: None, allowed: Agent::ALL.to_vec(), now: NOW, utc_offset: 0, billing: BTreeMap::new() }
    }

    #[test]
    fn range_filtering_series_and_costs() {
        let mut s = Store::new();
        add(&mut s, Agent::Claude, 1, NOW - 3600, "claude-opus-5-5", tok(1_000_000, 0, 1_000_000), None);
        add(&mut s, Agent::Claude, 2, NOW - 3 * 86_400, "claude-sonnet-5-5", tok(0, 1_000_000, 0), None);
        add(&mut s, Agent::Codex, 3, NOW - 20 * 86_400, "gpt-6.2-astra", tok(1_000_000, 0, 0), None);
        add(&mut s, Agent::Grok, 4, NOW - 60 * 86_400, "grok-x", tok(10, 10, 0), Some(1.5));
        add(&mut s, Agent::Prime, 5, NOW - 10, "unknown", tok(100, 0, 0), None);

        let d = summary(&s, &q(Range::Day));
        // Opus 1 MTok input ($4) + 1 MTok cache read ($0.20); Prime unpriced.
        assert!((d.totals.cost_usd - 4.2).abs() < 1e-9);
        assert!((d.totals.cache_savings_usd - 3.8).abs() < 1e-9);
        assert_eq!(d.totals.unpriced_tokens, 100);
        assert_eq!((d.series_unit, d.series.len()), ("hour", 24));
        assert_eq!(d.series.iter().map(|p| p.tokens).sum::<u64>(), 2_000_100);
        assert_eq!(d.series.last().map(|p| p.label.as_str()), Some("04:00"));

        let w = summary(&s, &q(Range::Week));
        assert!((w.totals.cost_usd - 14.2).abs() < 1e-9, "plus Sonnet 1 MTok output ($10)");
        assert_eq!((w.series_unit, w.series.len()), ("day", 7));
        assert_eq!(w.series.last().map(|p| p.label.as_str()), Some("2026-12-23"));
        assert_eq!(w.series.first().map(|p| p.label.as_str()), Some("2026-12-17"));

        let m = summary(&s, &q(Range::Month));
        assert!((m.totals.cost_usd - 22.2).abs() < 1e-9, "plus Codex 1 MTok input ($8)");
        let qq = summary(&s, &q(Range::Quarter));
        assert!((qq.totals.cost_usd - 23.7).abs() < 1e-9, "plus Grok's own $1.50");
        assert_eq!(qq.series.len(), 90);
        assert_eq!(qq.agents.first().map(|a| a.agent), Some(Agent::Claude), "sorted by cost");
        let prime = qq.models.iter().find(|m| m.agent == Agent::Prime).unwrap();
        assert!(!prime.priced);
        assert!(qq.models.iter().find(|m| m.agent == Agent::Grok).unwrap().priced);

        // One agent; disallowed agents are hidden.
        let only = summary(&s, &Query { agent: Some(Agent::Codex), ..q(Range::Quarter) });
        assert_eq!(only.agents.len(), 1);
        let allowed = summary(&s, &Query { allowed: vec![Agent::Grok], ..q(Range::Quarter) });
        assert!((allowed.totals.cost_usd - 1.5).abs() < 1e-9);
        assert!(allowed.limits.claude.is_none());
    }

    #[test]
    fn subscriptions_are_not_spend() {
        let mut s = Store::new();
        add(&mut s, Agent::Claude, 1, NOW - 3600, "claude-opus-5-5", tok(1_000_000, 0, 0), None);
        add(&mut s, Agent::Deepseek, 2, NOW - 3600, "claude-opus-5-5", tok(1_000_000, 0, 0), None);
        add(&mut s, Agent::Prime, 3, NOW - 3600, "claude-opus-5-5", tok(500, 0, 0), None);
        let sm = summary(&s, &q(Range::Week));
        let t = &sm.totals;
        // Claude (subscription) and DeepSeek (API key) used the same tokens: same value, but only
        // the API-key agent is spend.
        assert!(t.cost_usd > 0.0);
        let claude = sm.agents.iter().find(|a| a.agent == Agent::Claude).unwrap();
        let deepseek = sm.agents.iter().find(|a| a.agent == Agent::Deepseek).unwrap();
        assert_eq!(claude.billing, Billing::Subscription);
        assert_eq!(claude.totals.spend_usd, 0.0);
        assert_eq!(claude.totals.subscription_tokens, 1_000_000);
        assert!(deepseek.totals.spend_usd > 0.0);
        assert_eq!(deepseek.totals.spend_usd, deepseek.totals.cost_usd);
        assert_eq!(t.spend_usd, deepseek.totals.spend_usd);
        assert_eq!(t.openrouter_tokens, 500, "Prime defaults to OpenRouter");
        assert_eq!(sm.series.iter().map(|p| p.spend_usd).sum::<f64>(), t.spend_usd);
        // The user says Claude runs on an API key: now it is spend too.
        let mut billing = BTreeMap::new();
        billing.insert(Agent::Claude, Billing::Api);
        let sm = summary(&s, &Query { billing, ..q(Range::Week) });
        assert_eq!(sm.totals.subscription_tokens, 0);
        assert!((sm.totals.spend_usd - 2.0 * deepseek.totals.spend_usd).abs() < 1e-9);
    }

    #[test]
    fn local_day_boundaries() {
        let mut s = Store::new();
        // 2026-12-23T01:00Z is still 2026-12-22 at UTC−5.
        let t = time::parse_iso8601("2026-12-23T01:30:00Z").unwrap();
        add(&mut s, Agent::Claude, 1, t, "claude-opus-5-5", tok(1, 0, 0), None);
        let sm = summary(&s, &Query { utc_offset: -5 * 3600, ..q(Range::Week) });
        let day = sm.series.iter().find(|p| p.tokens > 0).unwrap();
        assert_eq!(day.label, "2026-12-22");
        let sm = summary(&s, &q(Range::Week));
        assert_eq!(sm.series.iter().find(|p| p.tokens > 0).unwrap().label, "2026-12-23");
    }

    #[test]
    fn five_hour_blocks() {
        let h = |n: i64| (NOW / 3600 - n) * 3600 + 60;
        let mut s = Store::new();
        // An old block 9..7 hours ago, a 6-hour idle gap? No: messages at −9h and −8h, then −2h and now.
        add(&mut s, Agent::Claude, 1, h(9), "claude-opus-5-5", tok(10, 0, 0), None);
        add(&mut s, Agent::Claude, 2, h(8), "claude-opus-5-5", tok(10, 0, 0), None);
        add(&mut s, Agent::Claude, 3, h(2), "claude-opus-5-5", tok(5, 0, 0), None);
        add(&mut s, Agent::Claude, 4, h(0), "claude-opus-5-5", tok(7, 0, 0), None);
        let l = claude_limits(&s, NOW);
        let b = l.block.unwrap();
        // −9h starts a block ending at −4h; −2h starts the current one.
        assert_eq!(b.start, (NOW / 3600 - 2) * 3600);
        assert_eq!(b.end, b.start + BLOCK_SECS);
        assert_eq!((b.tokens, b.messages), (12, 2));
        assert_eq!(b.resets_in_secs, b.end - NOW);
        assert_eq!(l.week.tokens, 32);

        // A block that ran out: no current block.
        let mut s = Store::new();
        add(&mut s, Agent::Claude, 1, h(6), "claude-opus-5-5", tok(10, 0, 0), None);
        assert!(claude_limits(&s, NOW).block.is_none());
        // Messages every 2 hours for 8 hours: blocks start at −8h and −3h? −8,−6,−4 in the first
        // (ends −3h), −2 and 0 in the second.
        let mut s = Store::new();
        for (k, n) in [8, 6, 4, 2, 0].into_iter().enumerate() {
            add(&mut s, Agent::Claude, k as u64, h(n), "claude-opus-5-5", tok(1, 0, 0), None);
        }
        let b = claude_limits(&s, NOW).block.unwrap();
        assert_eq!((b.start, b.messages), ((NOW / 3600 - 2) * 3600, 2));
    }

    #[test]
    fn codex_windows_remaining_and_stale() {
        let mut s = Store::new();
        s.note_codex_limit(CodexLimit {
            limit_id: "codex".into(),
            plan_type: Some("pro".into()),
            observed_at: NOW - 100,
            primary: Some(LimitWindow { used_percent: 30.0, window_minutes: Some(300), resets_at: Some(NOW + 600) }),
            secondary: Some(LimitWindow { used_percent: 90.0, window_minutes: Some(10080), resets_at: Some(NOW - 5) }),
            credits_unlimited: None,
            credits_balance: None,
        });
        let sm = summary(&s, &q(Range::Day));
        let c = sm.limits.codex.first().unwrap();
        let p = c.primary.as_ref().unwrap();
        assert_eq!((p.remaining_percent, p.resets_in_secs, p.stale), (70.0, Some(600), false));
        let w = c.secondary.as_ref().unwrap();
        assert!(w.stale);
        assert_eq!(w.resets_in_secs, Some(0));
        // JSON keys are camelCase and the range id is "24h".
        let v = serde_json::to_value(&sm).unwrap();
        assert_eq!(v["range"], "24h");
        assert!(v["limits"]["codex"][0]["primary"]["remainingPercent"].is_number());
        assert!(v["totals"]["cacheSavingsUsd"].is_number());
    }
}
