//! The gate scope of a PI Core run (`PiLabGateConfig` on the PI Core side): which actions park
//! for a human decision and which proceed on their own.
//!
//! [`GateScope::policy_for`] mirrors PI Core's resolution exactly, so CodeCraft can show what
//! the daemon will do before it does it: Auto mode never blocks; in Manual mode a per-kind entry
//! applies, and for `tool_call` a per-tool map where an exact name beats the longest matching
//! `prefix*` key, falling back to the default tool policy.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// Every action kind PI Core can gate.
pub const ACTION_KINDS: [&str; 6] = ["llm_call", "tool_call", "steering", "compaction", "submit", "child_spawn"];

/// A short human label for an action kind.
pub fn kind_label(kind: &str) -> &str {
    match kind {
        "llm_call" => "LLM call",
        "tool_call" => "Tool call",
        "steering" => "Steering message",
        "compaction" => "Compaction",
        "submit" => "Submit work",
        "child_spawn" => "Child agent",
        other => other,
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GateMode {
    /// Record every action and proceed.
    #[default]
    Auto,
    /// Park the actions whose policy is Block until a human decides.
    Manual,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Policy {
    /// Wait for a decision (Manual mode only).
    Block,
    /// Record and proceed.
    #[default]
    Auto,
}

impl Policy {
    pub fn id(self) -> &'static str {
        match self {
            Self::Block => "block",
            Self::Auto => "auto",
        }
    }

    pub fn parse(s: &str) -> Option<Self> {
        match s {
            "block" => Some(Self::Block),
            "auto" => Some(Self::Auto),
            _ => None,
        }
    }
}

/// One `gate` entry: a policy for the whole kind, or a per-tool map (for `tool_call` and
/// `child_spawn`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum GateEntry {
    Simple(Policy),
    PerTool(BTreeMap<String, Policy>),
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateScope {
    #[serde(default)]
    pub mode: GateMode,
    #[serde(default)]
    pub gate: BTreeMap<String, GateEntry>,
    #[serde(default = "default_true")]
    pub capture_full_context: bool,
    /// Policy for a tool no per-tool rule names.
    #[serde(default)]
    pub default_tool_policy: Policy,
    /// Policy for a kind with no `gate` entry (other than `tool_call`).
    #[serde(default)]
    pub default_action_policy: Policy,
}

impl Default for GateScope {
    fn default() -> Self {
        Self::review_everything()
    }
}

impl GateScope {
    /// Manual mode, every action blocks: what a local PI Core run starts with.
    pub fn review_everything() -> Self {
        Self {
            mode: GateMode::Manual,
            gate: BTreeMap::new(),
            capture_full_context: true,
            default_tool_policy: Policy::Block,
            default_action_policy: Policy::Block,
        }
    }

    /// Manual mode that blocks tool calls (and MCP tools) and child spawns, but lets LLM calls,
    /// steering, compaction and submit proceed.
    pub fn review_tools() -> Self {
        let mut s = Self::review_everything();
        s.default_action_policy = Policy::Auto;
        s.set_kind("child_spawn", Policy::Block);
        s
    }

    /// The policy for `kind` (and `tool`, for per-tool kinds), as PI Core resolves it.
    pub fn policy_for(&self, kind: &str, tool: Option<&str>) -> Policy {
        if self.mode == GateMode::Auto {
            return Policy::Auto;
        }
        match self.gate.get(kind) {
            Some(GateEntry::Simple(p)) => *p,
            Some(GateEntry::PerTool(map)) => tool
                .and_then(|t| map.get(t).copied().or_else(|| prefix_policy(map, t)))
                .unwrap_or(self.default_tool_policy),
            None if kind == "tool_call" => self.default_tool_policy,
            None => self.default_action_policy,
        }
    }

    /// The policy shown for a whole kind (its explicit entry, or the matching default).
    pub fn kind_policy(&self, kind: &str) -> Policy {
        match self.gate.get(kind) {
            Some(GateEntry::Simple(p)) => *p,
            _ if kind == "tool_call" => self.default_tool_policy,
            Some(GateEntry::PerTool(_)) => self.default_tool_policy,
            None => self.default_action_policy,
        }
    }

    /// Set a whole kind's policy. For `tool_call` this sets the default tool policy and keeps
    /// the per-tool rules.
    pub fn set_kind(&mut self, kind: &str, policy: Policy) {
        if kind == "tool_call" {
            self.default_tool_policy = policy;
            return;
        }
        self.gate.insert(kind.to_string(), GateEntry::Simple(policy));
    }

    /// The per-tool rules of `tool_call` (exact names and `prefix*` patterns).
    pub fn tool_rules(&self) -> Vec<(String, Policy)> {
        match self.gate.get("tool_call") {
            Some(GateEntry::PerTool(map)) => map.iter().map(|(k, p)| (k.clone(), *p)).collect(),
            _ => Vec::new(),
        }
    }

    /// Add or replace a per-tool rule (`pattern` is a tool name, or a prefix ending in `*`).
    pub fn set_tool_rule(&mut self, pattern: &str, policy: Policy) {
        let entry = self.gate.entry("tool_call".to_string()).or_insert_with(|| GateEntry::PerTool(BTreeMap::new()));
        if let GateEntry::Simple(_) = entry {
            *entry = GateEntry::PerTool(BTreeMap::new());
        }
        if let GateEntry::PerTool(map) = entry {
            map.insert(pattern.to_string(), policy);
        }
    }

    /// Remove a per-tool rule; true when it existed.
    pub fn remove_tool_rule(&mut self, pattern: &str) -> bool {
        match self.gate.get_mut("tool_call") {
            Some(GateEntry::PerTool(map)) => map.remove(pattern).is_some(),
            _ => false,
        }
    }
}

/// The longest `prefix*` key matching `tool`.
fn prefix_policy(map: &BTreeMap<String, Policy>, tool: &str) -> Option<Policy> {
    map.iter()
        .filter_map(|(k, p)| {
            let stem = k.strip_suffix('*')?;
            tool.starts_with(stem).then_some((stem.len(), *p))
        })
        .max_by_key(|(len, _)| *len)
        .map(|(_, p)| p)
}
