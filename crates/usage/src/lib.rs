//! What coding agents used and spent, read from their own local history files.
//!
//! CodeCraft drives several agent CLIs (Claude Code, Codex, Grok, Antigravity, Prime Agent,
//! DeepSeek Harness). Most of them log every model call's token usage to JSON-lines files under
//! the user's home. This crate reads those files **read-only**, incrementally (a [`Store`] remembers
//! each file's length and the offset it read up to, so a rescan reads only appended bytes), and
//! aggregates per hour × agent × model: tokens by kind, messages and (for agents that log it) the
//! reported cost. [`summary`] turns that into totals, per-agent and per-model tables, a per-day or
//! per-hour series, Claude's 5-hour blocks and the newest Codex rate-limit windows.
//!
//! Privacy: only token counts, model names, timestamps, request ids (hashed, for de-duplication)
//! and Codex's rate-limit numbers are taken from a line; conversation text is never kept. The
//! cache holds hashes of file paths, not the paths. Nothing here reads credentials or makes a
//! network call. Costs are API-equivalent **estimates** from [`price`].

#![forbid(unsafe_code)]

pub mod billing;
pub mod lines;
pub mod openrouter;
pub mod parse;
pub mod price;
pub mod scan;
pub mod store;
pub mod summary;
pub mod time;

pub use billing::Billing;
pub use price::{Price, Tokens, price_for};
pub use scan::{AgentScan, Roots, ScanReport, scan};
pub use store::{CodexLimit, LimitWindow, Store};
pub use summary::{Query, Range, Summary, summary};

use serde::{Deserialize, Serialize};

/// The agent CLIs CodeCraft drives.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Agent {
    #[default]
    Claude,
    Codex,
    Grok,
    Antigravity,
    Prime,
    Deepseek,
}

impl Agent {
    pub const ALL: [Agent; 6] =
        [Agent::Claude, Agent::Codex, Agent::Grok, Agent::Antigravity, Agent::Prime, Agent::Deepseek];

    /// The stable id used in commands, settings and the cache.
    pub fn id(self) -> &'static str {
        match self {
            Agent::Claude => "claude",
            Agent::Codex => "codex",
            Agent::Grok => "grok",
            Agent::Antigravity => "antigravity",
            Agent::Prime => "prime",
            Agent::Deepseek => "deepseek",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Agent::Claude => "Claude Code",
            Agent::Codex => "Codex",
            Agent::Grok => "Grok",
            Agent::Antigravity => "Antigravity",
            Agent::Prime => "Prime Agent",
            Agent::Deepseek => "DeepSeek Harness",
        }
    }

    pub fn from_id(id: &str) -> Option<Agent> {
        Agent::ALL.into_iter().find(|a| a.id() == id)
    }

    pub(crate) fn index(self) -> u8 {
        self as u8
    }

    pub(crate) fn from_index(i: u8) -> Option<Agent> {
        Agent::ALL.get(usize::from(i)).copied()
    }
}

/// 64-bit FNV-1a: stable across runs and Rust versions (the cache keys on it).
pub fn fnv1a(parts: &[&[u8]]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for (i, part) in parts.iter().enumerate() {
        if i > 0 {
            h ^= 0xff;
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
        for b in *part {
            h ^= u64::from(*b);
            h = h.wrapping_mul(0x0100_0000_01b3);
        }
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn agent_ids_round_trip() {
        for a in Agent::ALL {
            assert_eq!(Agent::from_id(a.id()), Some(a));
            assert_eq!(Agent::from_index(a.index()), Some(a));
        }
        assert_eq!(Agent::from_id("nope"), None);
        assert_eq!(Agent::from_index(200), None);
    }

    #[test]
    fn fnv_is_stable_and_separates_parts() {
        assert_eq!(fnv1a(&[b""]), 0xcbf2_9ce4_8422_2325);
        assert_ne!(fnv1a(&[b"ab", b"c"]), fnv1a(&[b"a", b"bc"]));
    }
}
