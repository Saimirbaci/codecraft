//! A PI Core run as the daemon's `snapshot` reports it: its state, gate scope and journal.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::scope::{GateScope, kind_label};

/// One journal row (`version`, `id`, `run_id`, `at`, `kind`, `payload`).
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Event {
    pub id: String,
    #[serde(default)]
    pub at: String,
    pub kind: String,
    #[serde(default)]
    pub payload: Value,
}

/// What a timeline row shows.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EventClass {
    /// A gated action proposal (its id is the pending action id).
    Action,
    /// A reviewer's decision.
    Decision,
    /// A message added to the conversation.
    Message,
    /// A tool started or finished.
    Tool,
    /// A human annotation.
    Annotation,
    /// The run ended.
    Terminal,
    /// Bookkeeping (timeline projections, checkpoints, memory, …).
    Detail,
}

impl Event {
    /// The PI-side kind: the row kind, or for wrapped rows (`timeline`, session rows) the
    /// payload's own `kind`/`type`.
    pub fn sub_kind(&self) -> &str {
        self.payload
            .get("type")
            .and_then(Value::as_str)
            .or_else(|| (self.kind == "timeline").then(|| self.payload.get("kind").and_then(Value::as_str)).flatten())
            .unwrap_or(&self.kind)
    }

    pub fn class(&self) -> EventClass {
        match (self.kind.as_str(), self.sub_kind()) {
            ("action", _) => EventClass::Action,
            ("decision", _) => EventClass::Decision,
            ("annotation", _) => EventClass::Annotation,
            (_, "message_appended") => EventClass::Message,
            (_, "tool_started" | "tool_completed") => EventClass::Tool,
            ("run_terminal", _) | (_, "work_submitted") => EventClass::Terminal,
            _ => EventClass::Detail,
        }
    }

    /// For an action: its kind (`llm_call`, `tool_call`, …).
    pub fn action_kind(&self) -> Option<&str> {
        (self.kind == "action").then(|| self.payload.get("kind").and_then(Value::as_str)).flatten()
    }

    /// For an action on a tool: the tool's name.
    pub fn tool(&self) -> Option<&str> {
        self.payload.get("tool").and_then(Value::as_str)
    }

    /// For an action: the proposed payload (tool input, LLM request, summary text, …).
    pub fn proposed(&self) -> Option<&Value> {
        (self.kind == "action").then(|| self.payload.get("payload")).flatten()
    }

    /// For a decision row: `proceed`/`modify`/`reject`/`abort`, and the replacement or feedback.
    /// PI Core records `"proceed"`, `{"modify": payload}`, `{"reject": feedback}` or `"abort"`.
    pub fn decision(&self) -> Option<(&str, Option<String>)> {
        if self.kind != "decision" {
            return None;
        }
        match self.payload.get("decision")? {
            Value::String(s) => Some((s.as_str(), None)),
            Value::Object(map) => {
                let (label, v) = map.iter().next()?;
                let detail = match v {
                    Value::String(s) => s.clone(),
                    Value::Null => return Some((label.as_str(), None)),
                    other => other.to_string(),
                };
                Some((label.as_str(), Some(detail)))
            }
            _ => None,
        }
    }

    /// One line for the timeline.
    pub fn summary(&self) -> String {
        let p = &self.payload;
        let s = |k: &str| p.get(k).and_then(Value::as_str).unwrap_or_default();
        match (self.kind.as_str(), self.sub_kind()) {
            ("action", _) => {
                let kind = self.action_kind().map(kind_label).unwrap_or("Action");
                match self.tool() {
                    Some(t) => format!("{kind}: {t}"),
                    None => kind.to_string(),
                }
            }
            ("decision", _) => match self.decision() {
                Some((label, Some(detail))) => format!("Decision: {label} ({})", crate::first_line(&detail)),
                Some((label, None)) => format!("Decision: {label}"),
                None => "Decision".into(),
            },
            ("annotation", _) => {
                let labels: Vec<&str> = p
                    .get("labels")
                    .and_then(Value::as_array)
                    .map(|a| a.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                format!("Annotation [{}] {}", labels.join(", "), crate::first_line(s("note")))
            }
            (_, "message_appended") => {
                let role = s("role");
                let text = message_text(p.get("message").unwrap_or(&Value::Null));
                format!("{role}: {}", crate::first_line(&text))
            }
            (_, "tool_started") => {
                let name = p.pointer("/call/name").and_then(Value::as_str).unwrap_or("tool");
                format!("Tool started: {name}")
            }
            (_, "tool_completed") => {
                let ok = p.get("ok").and_then(Value::as_bool).unwrap_or(false);
                format!("Tool {}: {}", if ok { "done" } else { "failed" }, crate::first_line(s("output_head")))
            }
            (_, "work_submitted") => format!("Work submitted: {}", crate::first_line(s("summary"))),
            ("run_terminal", _) => format!("Run ended: {}", s("reason")),
            (_, "llm_response") => {
                let n = |k: &str| p.get(k).and_then(Value::as_u64).unwrap_or(0);
                format!("LLM response ({} in / {} out tokens)", n("input_tokens"), n("output_tokens"))
            }
            (_, sub) => sub.replace('_', " "),
        }
    }
}

/// The text blocks of a PI message (`content: [{type: "text", text}, {type: "tool_use", name}, …]`).
pub fn message_text(message: &Value) -> String {
    let Some(blocks) = message.get("content").and_then(Value::as_array) else {
        return message.get("content").and_then(Value::as_str).unwrap_or_default().to_string();
    };
    let parts: Vec<String> = blocks
        .iter()
        .filter_map(|b| match b.get("type").and_then(Value::as_str) {
            Some("text") => b.get("text").and_then(Value::as_str).map(str::to_string),
            Some("tool_use") => b.get("name").and_then(Value::as_str).map(|n| format!("[tool {n}]")),
            Some("tool_result") => b.get("content").and_then(Value::as_str).map(|c| format!("[result] {c}")),
            _ => None,
        })
        .collect();
    parts.join(" ")
}

/// A run's live state.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub run_id: String,
    #[serde(default)]
    pub paused: bool,
    #[serde(default)]
    pub stopped: bool,
    /// The parked action's id, when one waits for a decision.
    #[serde(default)]
    pub pending: Option<String>,
    #[serde(default)]
    pub scope: GateScope,
    #[serde(default)]
    pub events: Vec<Event>,
    /// The runtime state (working set, checkpoints, children), when the run is live.
    #[serde(default)]
    pub runtime: Option<Value>,
}

impl Snapshot {
    pub fn event(&self, id: &str) -> Option<&Event> {
        self.events.iter().find(|e| e.id == id)
    }

    /// The parked action's proposal.
    pub fn pending_action(&self) -> Option<&Event> {
        self.pending.as_deref().and_then(|id| self.event(id))
    }

    /// Why the run ended, once it has.
    pub fn terminal_reason(&self) -> Option<String> {
        self.events
            .iter()
            .rev()
            .find(|e| e.kind == "run_terminal")
            .map(|e| e.payload.get("reason").and_then(Value::as_str).unwrap_or("ended").to_string())
    }

    pub fn finished(&self) -> bool {
        self.stopped || self.terminal_reason().is_some()
    }

    /// Short status for lists: Waiting for review / Paused / Running / ended reason.
    pub fn status(&self) -> String {
        if let Some(reason) = self.terminal_reason() {
            return format!("Ended: {reason}");
        }
        if self.stopped {
            return "Stopped".into();
        }
        match (self.pending_action(), self.paused) {
            (Some(a), _) => {
                let kind = a.action_kind().map(kind_label).unwrap_or("action");
                format!("Waiting for review: {kind}")
            }
            (None, true) => "Paused".into(),
            (None, false) => "Running".into(),
        }
    }
}
