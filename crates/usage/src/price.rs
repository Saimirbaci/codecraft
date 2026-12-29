//! API-equivalent prices, USD per million tokens. **Estimates**: subscription plans (Claude Pro /
//! Max, ChatGPT plans) are not billed per token; these say what the same tokens would cost on the
//! pay-as-you-go API. Update this table when providers change prices; nothing else needs to change.
//!
//! Sources (checked 2026-12-28):
//! - Anthropic: <https://platform.claude.com/docs/en/about-claude/pricing> (model pricing table;
//!   Claude Haiku 5.5 has a second price tier for prompts over 100,000 tokens, see
//!   [`HAIKU_LONG_SUFFIX`]).
//! - OpenAI: <https://developers.openai.com/api/docs/pricing> (standard tier, short context; the
//!   30-minute cache write is used for the short-write slot, the 12-hour write for the long one;
//!   models without a listed cache-write price use the input price).
//! - Grok writes its own cost into its logs (`costUsdTicks`), so it needs no row here.
//!
//! Not modelled: fast mode, batch, data-residency (1.1x) and long-context surcharges for OpenAI.

/// USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    /// Short-lived cache write (Anthropic 5 minutes, OpenAI 30 minutes).
    pub cache_write_short: f64,
    /// Long-lived cache write (Anthropic 1 hour, OpenAI 12 hours).
    pub cache_write_long: f64,
    pub cache_read: f64,
}

const fn p(input: f64, cache_write_short: f64, cache_write_long: f64, cache_read: f64, output: f64) -> Price {
    Price { input, output, cache_write_short, cache_write_long, cache_read }
}

/// Model names recorded for Claude Haiku 5.5 requests whose prompt was over 100,000 tokens get this
/// suffix, so they are priced at the long-prompt tier.
pub const HAIKU_LONG_SUFFIX: &str = " (>100k)";
/// The prompt size (input + cache read + cache write tokens) above which Haiku 5.5's second tier applies.
pub const HAIKU_LONG_THRESHOLD: u64 = 100_000;

/// `(model id, price)`. A logged model matches an id exactly or with a `-YYYYMMDD` date suffix.
const TABLE: &[(&str, Price)] = &[
    // Anthropic: input, 5m write, 1h write, cache read, output.
    ("claude-fable-5-2", p(8.0, 10.0, 16.0, 0.20, 40.0)),
    ("claude-mythos-5-2", p(8.0, 10.0, 16.0, 0.20, 40.0)),
    ("claude-fable-5-1", p(10.0, 12.5, 20.0, 0.25, 50.0)),
    ("claude-mythos-5-1", p(10.0, 12.5, 20.0, 0.25, 50.0)),
    ("claude-fable-5", p(10.0, 12.5, 20.0, 1.0, 50.0)),
    ("claude-mythos-5", p(10.0, 12.5, 20.0, 1.0, 50.0)),
    ("claude-opus-5-6", p(4.0, 5.0, 8.0, 0.20, 20.0)),
    ("claude-opus-5-5", p(4.0, 5.0, 8.0, 0.20, 20.0)),
    ("claude-opus-5", p(5.0, 6.25, 10.0, 0.50, 25.0)),
    ("claude-opus-4-8", p(5.0, 6.25, 10.0, 0.50, 25.0)),
    ("claude-opus-4-7", p(5.0, 6.25, 10.0, 0.50, 25.0)),
    ("claude-opus-4-6", p(5.0, 6.25, 10.0, 0.50, 25.0)),
    ("claude-opus-4-5", p(5.0, 6.25, 10.0, 0.50, 25.0)),
    ("claude-opus-4-1", p(15.0, 18.75, 30.0, 1.50, 75.0)),
    ("claude-opus-4", p(15.0, 18.75, 30.0, 1.50, 75.0)),
    ("claude-sonnet-5-6", p(2.0, 2.5, 4.0, 0.10, 10.0)),
    ("claude-sonnet-5-5", p(2.0, 2.5, 4.0, 0.10, 10.0)),
    ("claude-sonnet-5", p(2.0, 2.5, 4.0, 0.20, 10.0)),
    ("claude-sonnet-4-6", p(3.0, 3.75, 6.0, 0.30, 15.0)),
    ("claude-sonnet-4-5", p(3.0, 3.75, 6.0, 0.30, 15.0)),
    ("claude-sonnet-4", p(3.0, 3.75, 6.0, 0.30, 15.0)),
    ("claude-haiku-5-5 (>100k)", p(0.50, 0.625, 1.0, 0.05, 2.50)),
    ("claude-haiku-5-5", p(0.10, 0.125, 0.20, 0.01, 0.50)),
    ("claude-haiku-4-5", p(1.0, 1.25, 2.0, 0.10, 5.0)),
    // OpenAI: input, 30m write, 12h write, cached input, output.
    ("gpt-6.3-astra", p(8.0, 10.0, 20.0, 0.40, 40.0)),
    ("gpt-6.2-astra", p(8.0, 10.0, 20.0, 0.40, 40.0)),
    ("gpt-6-astra", p(10.0, 12.5, 25.0, 1.0, 50.0)),
    ("gpt-6.2-sol", p(2.0, 2.5, 5.0, 0.10, 10.0)),
    ("gpt-6.1-sol", p(2.0, 2.5, 5.0, 0.10, 10.0)),
    ("gpt-6-sol", p(2.0, 2.5, 5.0, 0.20, 10.0)),
    ("gpt-6.1-terra", p(1.0, 1.25, 2.5, 0.05, 5.0)),
    ("gpt-6-luna", p(0.10, 0.125, 0.25, 0.01, 0.50)),
    ("gpt-5.6-sol", p(5.0, 6.25, 12.5, 0.50, 30.0)),
    ("gpt-5.6-terra", p(2.0, 2.5, 5.0, 0.20, 12.0)),
    ("gpt-5.6-luna", p(0.20, 0.25, 0.50, 0.02, 1.20)),
    ("gpt-5.3-codex", p(1.75, 1.75, 1.75, 0.175, 14.0)),
];

/// The logged model name reduced to a table id: lower case, without a provider prefix
/// (`anthropic/`, `us.anthropic.`), a context tag (`[1m]`) or a version suffix (`-v1:0`).
pub fn normalize(model: &str) -> String {
    let mut m = model.trim().to_ascii_lowercase();
    if let Some(i) = m.find('[') {
        m.truncate(i);
    }
    for prefix in ["anthropic/", "openai/", "us.anthropic.", "eu.anthropic.", "global.anthropic.", "anthropic."] {
        if let Some(rest) = m.strip_prefix(prefix) {
            m = rest.to_string();
        }
    }
    if let Some(i) = m.find("-v1:") {
        m.truncate(i);
    }
    m
}

/// The price of `model`, if the table knows it.
pub fn price_for(model: &str) -> Option<Price> {
    let m = normalize(model);
    TABLE.iter().find(|(id, _)| matches_id(&m, id)).map(|(_, p)| *p)
}

fn matches_id(m: &str, id: &str) -> bool {
    if m == id {
        return true;
    }
    // A date suffix: `claude-haiku-4-5-20251001`, `gpt-6.2-astra-2026-11-20`.
    let Some(rest) = m.strip_prefix(id).and_then(|r| r.strip_prefix('-')) else { return false };
    rest.len() >= 8 && rest.bytes().all(|b| b.is_ascii_digit() || b == b'-')
}

/// Token counts by kind. `input` excludes cache reads and writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tokens {
    pub input: u64,
    pub output: u64,
    pub cache_read: u64,
    pub cache_write_short: u64,
    pub cache_write_long: u64,
}

impl Tokens {
    pub fn total(&self) -> u64 {
        self.input
            .saturating_add(self.output)
            .saturating_add(self.cache_read)
            .saturating_add(self.cache_write_short)
            .saturating_add(self.cache_write_long)
    }

    pub fn cache_write(&self) -> u64 {
        self.cache_write_short.saturating_add(self.cache_write_long)
    }

    pub fn add(&mut self, o: &Tokens) {
        self.input = self.input.saturating_add(o.input);
        self.output = self.output.saturating_add(o.output);
        self.cache_read = self.cache_read.saturating_add(o.cache_read);
        self.cache_write_short = self.cache_write_short.saturating_add(o.cache_write_short);
        self.cache_write_long = self.cache_write_long.saturating_add(o.cache_write_long);
    }
}

const MTOK: f64 = 1_000_000.0;

/// API-equivalent cost of `t` at `p`, USD.
pub fn cost(t: &Tokens, p: &Price) -> f64 {
    (t.input as f64 * p.input
        + t.output as f64 * p.output
        + t.cache_read as f64 * p.cache_read
        + t.cache_write_short as f64 * p.cache_write_short
        + t.cache_write_long as f64 * p.cache_write_long)
        / MTOK
}

/// What the cache reads saved against paying full input price for the same tokens, USD.
pub fn cache_savings(t: &Tokens, p: &Price) -> f64 {
    t.cache_read as f64 * (p.input - p.cache_read).max(0.0) / MTOK
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lookup_handles_dates_prefixes_and_near_misses() {
        assert_eq!(price_for("claude-opus-5-5").map(|p| p.input), Some(4.0));
        assert_eq!(price_for("claude-opus-5").map(|p| p.input), Some(5.0));
        assert_eq!(price_for("claude-haiku-4-5-20251001").map(|p| p.output), Some(5.0));
        assert_eq!(price_for("us.anthropic.claude-sonnet-4-5-20250929-v1:0").map(|p| p.input), Some(3.0));
        assert_eq!(price_for("claude-opus-5-6[1m]").map(|p| p.output), Some(20.0));
        assert_eq!(price_for("CLAUDE-FABLE-5-2").map(|p| p.cache_read), Some(0.20));
        assert_eq!(price_for("claude-haiku-5-5 (>100k)").map(|p| p.input), Some(0.50));
        assert_eq!(price_for("gpt-6.2-astra").map(|p| p.cache_read), Some(0.40));
        // `claude-opus-5-9` is not `claude-opus-5` with a date.
        assert_eq!(price_for("claude-opus-5-9"), None);
        assert_eq!(price_for("<synthetic>"), None);
        assert_eq!(price_for(""), None);
        assert_eq!(price_for("grok-4.6-build"), None);
    }

    #[test]
    fn cost_and_savings_math() {
        let p = price_for("claude-opus-5-5").unwrap_or(p(0.0, 0.0, 0.0, 0.0, 0.0));
        let t = Tokens {
            input: 1_000_000,
            output: 500_000,
            cache_read: 2_000_000,
            cache_write_short: 1_000_000,
            cache_write_long: 1_000_000,
        };
        // 4 + 10 + 0.4 + 5 + 8
        assert!((cost(&t, &p) - 27.4).abs() < 1e-9);
        // 2 MTok × (4 − 0.2)
        assert!((cache_savings(&t, &p) - 7.6).abs() < 1e-9);
        assert_eq!(t.total(), 5_500_000);
        let mut s = Tokens { input: u64::MAX, ..Tokens::default() };
        s.add(&t);
        assert_eq!(s.input, u64::MAX, "saturates");
    }
}
