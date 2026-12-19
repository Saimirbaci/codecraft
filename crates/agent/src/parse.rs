//! Stream parsers: one JSON line from a headless CLI → zero or more [`AgentEvent`]s.
//!
//! - Claude Code `--output-format stream-json --verbose`: `system/init` (session id),
//!   `assistant` / `user` messages with `text`, `tool_use` and `tool_result` blocks, and a final
//!   `result` (cost, duration, `is_error`).
//! - Grok `--output-format streaming-messages-json`: Anthropic Messages wire format. Parsed with
//!   the Claude parser, which also accepts bare `{role, content}` messages.
//! - Codex `exec --json`: `thread.started`, `item.started|updated|completed` (command_execution,
//!   file_change, agent_message, mcp_tool_call, web_search, todo_list, error), `turn.completed`,
//!   `turn.failed`, `error`.
//! - Antigravity (`agy -p … --output-format stream-json`): `init` (conversation id), `step_update`
//!   (`agent_response` text deltas; `tool` steps going ACTIVE then DONE), `result`.
//! - Prime Agent (`prime-agent -p --mode json`): `session` (id, cwd), `agent_start`,
//!   `turn_start`, `message_start|update|end` (assistant `text_delta`s in `assistantMessageEvent`;
//!   finished messages with `text`, `thinking` and `toolCall` blocks, `stopReason`,
//!   `errorMessage`, `usage.cost.total`; `toolResult` messages), `tool_execution_start|end`,
//!   `turn_end`, `auto_retry_start|end` around a provider retry, and `agent_end` (more than once
//!   when a retry runs). There is no final event: the process exit ends the run.
//! - DeepSeek Harness (`dsh --profile headless --json`): `session` (sessionId), `status`
//!   (turn/step start and end; `turn_end` carries the turn's `reason`), `text` and `thinking`
//!   (committed per step, not per token), `tool_call` (callId, tool, input), `tool_result`
//!   (callId, status `completed`|`error`, result), `final` (reason, answer) and `error` (a failure
//!   outside a turn, with no `final`).
//!
//! Every parser tolerates unknown lines: non-JSON becomes [`AgentEvent::Log`], unknown JSON is
//! ignored.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use serde_json::Value;

use crate::backend::Backend;
use crate::event::{
    AgentEvent, ChangeKind, PlanEntry, command_text, describe_tool, edited_path, is_edit_tool, output_text,
};
use crate::truncate;

/// Longest non-JSON line kept as a log event.
const MAX_LOG_CHARS: usize = 2000;

pub struct StreamParser {
    backend: Backend,
    cwd: PathBuf,
    /// Tool call id → the file it edits (reported as a change once the call succeeds).
    pending_edits: HashMap<String, PathBuf>,
    session_seen: bool,
    /// Antigravity tool steps already reported as started (a step is updated more than once).
    open_steps: HashSet<u64>,
    /// Tool call id → the files a multi-file patch (`apply_patch`) changes.
    pending_patches: HashMap<String, Vec<(PathBuf, ChangeKind)>>,
    /// Prime Agent reports a tool call twice (its execution and the message that holds it).
    tools_started: HashSet<String>,
    tools_finished: HashSet<String>,
    /// Prime Agent: the current assistant message's text already arrived as deltas.
    streamed: bool,
    /// Prime Agent: a provider retry is running (its `agent_end` is not the run's end).
    retrying: bool,
    /// Prime Agent: the cost of the run's assistant messages so far.
    cost: f64,
    /// DeepSeek Harness: the failure was already reported (as an `Error`).
    error_reported: bool,
}

impl StreamParser {
    pub fn new(backend: Backend, cwd: &Path) -> Self {
        Self {
            backend,
            cwd: cwd.to_path_buf(),
            pending_edits: HashMap::new(),
            session_seen: false,
            open_steps: HashSet::new(),
            pending_patches: HashMap::new(),
            tools_started: HashSet::new(),
            tools_finished: HashSet::new(),
            streamed: false,
            retrying: false,
            cost: 0.0,
            error_reported: false,
        }
    }

    /// Parse one line of output.
    pub fn line(&mut self, line: &str) -> Vec<AgentEvent> {
        let line = line.trim();
        if line.is_empty() {
            return Vec::new();
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else {
            return vec![AgentEvent::Log { line: truncate(line, MAX_LOG_CHARS) }];
        };
        if !v.is_object() {
            return vec![AgentEvent::Log { line: truncate(line, MAX_LOG_CHARS) }];
        }
        let mut out = Vec::new();
        match self.backend {
            Backend::Claude | Backend::Grok => self.anthropic(&v, &mut out),
            Backend::Codex => self.codex(&v, &mut out),
            Backend::Antigravity => self.antigravity(&v, &mut out),
            Backend::Prime => self.prime(&v, &mut out),
            Backend::DeepSeek => self.deepseek(&v, &mut out),
        }
        out
    }

    fn session(&mut self, id: Option<&str>, out: &mut Vec<AgentEvent>) {
        if let Some(id) = id.filter(|s| !s.is_empty())
            && !self.session_seen
        {
            self.session_seen = true;
            out.push(AgentEvent::Session { id: id.to_string() });
        }
    }

    fn tool_use(&mut self, id: &str, tool: &str, input: &Value, out: &mut Vec<AgentEvent>) {
        if is_edit_tool(tool)
            && let Some(p) = edited_path(input, &self.cwd)
        {
            self.pending_edits.insert(id.to_string(), p);
        }
        out.push(AgentEvent::ToolUse {
            id: id.to_string(),
            tool: tool.to_string(),
            summary: describe_tool(tool, input, &self.cwd),
            input: input.clone(),
        });
    }

    fn tool_result(&mut self, id: &str, ok: bool, output: String, out: &mut Vec<AgentEvent>) {
        let edit = self.pending_edits.remove(id);
        let patch = self.pending_patches.remove(id);
        out.push(AgentEvent::ToolResult { id: id.to_string(), ok, output });
        if ok && let Some(path) = edit {
            out.push(AgentEvent::FileChanged { path, kind: ChangeKind::Modified });
        }
        if ok {
            for (path, kind) in patch.unwrap_or_default() {
                out.push(AgentEvent::FileChanged { path, kind });
            }
        }
    }

    // ------------------------------------------------------------------ Claude Code / Grok

    fn anthropic(&mut self, v: &Value, out: &mut Vec<AgentEvent>) {
        let session = v.get("session_id").or_else(|| v.get("sessionId")).and_then(Value::as_str);
        self.session(session, out);
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "assistant" | "user" => {
                if let Some(content) = v.pointer("/message/content") {
                    self.anthropic_content(ty, content, out);
                }
            }
            "message" => {
                let role = v.get("role").and_then(Value::as_str).unwrap_or("assistant");
                if let Some(content) = v.get("content") {
                    self.anthropic_content(role, content, out);
                }
            }
            "result" => {
                let subtype = v.get("subtype").and_then(Value::as_str).unwrap_or("success");
                let is_error = v.get("is_error").and_then(Value::as_bool).unwrap_or(subtype != "success");
                out.push(AgentEvent::Result {
                    is_error,
                    cost_usd: v.get("total_cost_usd").or_else(|| v.get("cost_usd")).and_then(Value::as_f64),
                    duration_ms: v.get("duration_ms").and_then(Value::as_u64),
                    text: v.get("result").and_then(Value::as_str).map(str::to_string),
                });
            }
            "error" => {
                let msg = v
                    .pointer("/error/message")
                    .or_else(|| v.get("message"))
                    .and_then(Value::as_str)
                    .unwrap_or("unknown error");
                out.push(AgentEvent::Error { message: msg.to_string() });
            }
            "" => {
                // A bare Messages-API message: `{"role": …, "content": …}`.
                if let (Some(role), Some(content)) = (v.get("role").and_then(Value::as_str), v.get("content")) {
                    self.anthropic_content(role, content, out);
                }
            }
            _ => {}
        }
    }

    fn anthropic_content(&mut self, role: &str, content: &Value, out: &mut Vec<AgentEvent>) {
        let items: Vec<&Value> = match content {
            Value::Array(a) => a.iter().collect(),
            Value::String(text) => {
                if role == "assistant" && !text.trim().is_empty() {
                    out.push(AgentEvent::Text { text: text.clone() });
                }
                return;
            }
            _ => return,
        };
        for item in items {
            match item.get("type").and_then(Value::as_str) {
                Some("text") if role == "assistant" => {
                    let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                    if !text.trim().is_empty() {
                        out.push(AgentEvent::Text { text: text.to_string() });
                    }
                }
                Some("tool_use" | "server_tool_use") => {
                    let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                    let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                    let input = item.get("input").cloned().unwrap_or(Value::Null);
                    self.tool_use(id, name, &input, out);
                }
                Some("tool_result") => {
                    let id = item.get("tool_use_id").and_then(Value::as_str).unwrap_or("");
                    let ok = !item.get("is_error").and_then(Value::as_bool).unwrap_or(false);
                    self.tool_result(id, ok, output_text(item.get("content")), out);
                }
                _ => {}
            }
        }
    }

    // ------------------------------------------------------------------ Codex

    fn codex(&mut self, v: &Value, out: &mut Vec<AgentEvent>) {
        let ty = v.get("type").and_then(Value::as_str).unwrap_or("");
        match ty {
            "thread.started" => self.session(v.get("thread_id").and_then(Value::as_str), out),
            "turn.completed" => {
                out.push(AgentEvent::Result { is_error: false, cost_usd: None, duration_ms: None, text: None })
            }
            "turn.failed" => {
                let msg = v.pointer("/error/message").and_then(Value::as_str).unwrap_or("the turn failed");
                out.push(AgentEvent::Error { message: msg.to_string() });
                out.push(AgentEvent::Result {
                    is_error: true,
                    cost_usd: None,
                    duration_ms: None,
                    text: Some(msg.to_string()),
                });
            }
            "error" => {
                let msg = v.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                out.push(AgentEvent::Error { message: msg.to_string() });
            }
            "item.started" | "item.updated" | "item.completed" => {
                if let Some(item) = v.get("item") {
                    self.codex_item(ty, item, out);
                }
            }
            _ => {}
        }
    }

    fn codex_item(&mut self, phase: &str, item: &Value, out: &mut Vec<AgentEvent>) {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("");
        let kind = item.get("type").and_then(Value::as_str).unwrap_or("");
        let started = phase == "item.started";
        let completed = phase == "item.completed";
        let status = item.get("status").and_then(Value::as_str).unwrap_or("");
        match kind {
            "agent_message" if completed => {
                let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    out.push(AgentEvent::Text { text: text.to_string() });
                }
            }
            "command_execution" => {
                if started {
                    let cmd = command_text(item.get("command")).unwrap_or_default();
                    self.tool_use(id, "shell", &serde_json::json!({ "command": cmd }), out);
                } else if completed {
                    let ok = match item.get("exit_code").and_then(Value::as_i64) {
                        Some(code) => code == 0,
                        None => status != "failed",
                    };
                    self.tool_result(id, ok, output_text(item.get("aggregated_output")), out);
                }
            }
            "file_change" => {
                let changes: Vec<(PathBuf, ChangeKind)> = item
                    .get("changes")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .filter_map(|c| {
                                let p = c.get("path").and_then(Value::as_str)?;
                                let kind = match c.get("kind").and_then(Value::as_str) {
                                    Some("add") => ChangeKind::Added,
                                    Some("delete") => ChangeKind::Deleted,
                                    _ => ChangeKind::Modified,
                                };
                                let p = PathBuf::from(p);
                                Some((if p.is_absolute() { p } else { self.cwd.join(p) }, kind))
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                if started {
                    let names: Vec<String> = changes
                        .iter()
                        .map(|(p, _)| crate::event::display_path(&p.to_string_lossy(), &self.cwd))
                        .collect();
                    out.push(AgentEvent::ToolUse {
                        id: id.to_string(),
                        tool: "apply_patch".into(),
                        summary: format!("Editing {}", truncate(&names.join(", "), 140)),
                        input: item.get("changes").cloned().unwrap_or(Value::Null),
                    });
                } else if completed {
                    let ok = status != "failed";
                    out.push(AgentEvent::ToolResult { id: id.to_string(), ok, output: String::new() });
                    if ok {
                        for (path, kind) in changes {
                            out.push(AgentEvent::FileChanged { path, kind });
                        }
                    }
                }
            }
            "mcp_tool_call" => {
                if started {
                    let server = item.get("server").and_then(Value::as_str).unwrap_or("");
                    let tool = item.get("tool").and_then(Value::as_str).unwrap_or("tool");
                    out.push(AgentEvent::ToolUse {
                        id: id.to_string(),
                        tool: format!("{server}.{tool}"),
                        summary: format!("Using {server} › {tool}"),
                        input: item.get("arguments").cloned().unwrap_or(Value::Null),
                    });
                } else if completed {
                    let output = item.get("result").map(|r| output_text(r.get("content").or(Some(r))));
                    let output =
                        output.or_else(|| item.pointer("/error/message").and_then(Value::as_str).map(str::to_string));
                    out.push(AgentEvent::ToolResult {
                        id: id.to_string(),
                        ok: status != "failed",
                        output: output.unwrap_or_default(),
                    });
                }
            }
            "web_search" if started => {
                let q = item.get("query").and_then(Value::as_str).unwrap_or("");
                out.push(AgentEvent::ToolUse {
                    id: id.to_string(),
                    tool: "web_search".into(),
                    summary: format!("Searching the web: {}", truncate(q, 100)),
                    input: Value::Null,
                });
            }
            "web_search" if completed => {
                out.push(AgentEvent::ToolResult { id: id.to_string(), ok: true, output: String::new() })
            }
            "todo_list" => {
                let entries = item
                    .get("items")
                    .and_then(Value::as_array)
                    .map(|a| {
                        a.iter()
                            .map(|e| PlanEntry {
                                content: e.get("text").and_then(Value::as_str).unwrap_or("").to_string(),
                                status: if e.get("completed").and_then(Value::as_bool).unwrap_or(false) {
                                    "completed".into()
                                } else {
                                    "pending".into()
                                },
                            })
                            .collect()
                    })
                    .unwrap_or_default();
                out.push(AgentEvent::Plan { entries });
            }
            "error" => {
                let msg = item.get("message").and_then(Value::as_str).unwrap_or("error");
                out.push(AgentEvent::Error { message: msg.to_string() });
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ Antigravity

    fn antigravity(&mut self, v: &Value, out: &mut Vec<AgentEvent>) {
        match v.get("event").and_then(Value::as_str).unwrap_or("") {
            "init" => self.session(v.get("conversation_id").and_then(Value::as_str), out),
            "step_update" => {
                let Some(step) = v.get("step_update") else { return };
                match step.get("step_type").and_then(Value::as_str).unwrap_or("") {
                    "agent_response" => {
                        let text = step.get("text_delta").and_then(Value::as_str).unwrap_or("");
                        if !text.is_empty() {
                            out.push(AgentEvent::TextDelta { text: text.to_string() });
                        }
                    }
                    "tool" => self.antigravity_tool(step, out),
                    _ => {}
                }
            }
            "error" => {
                let msg = v.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                out.push(AgentEvent::Error { message: msg.to_string() });
            }
            "result" => {
                let r = v.get("result").unwrap_or(v);
                let is_error = r.get("status").and_then(Value::as_str) != Some("SUCCESS");
                // The reply was already streamed; only a failure carries text of its own.
                let text = if is_error { r.get("response").and_then(Value::as_str).map(str::to_string) } else { None };
                out.push(AgentEvent::Result {
                    is_error,
                    cost_usd: None,
                    duration_ms: r.get("duration_seconds").and_then(Value::as_f64).map(|s| (s * 1000.0) as u64),
                    text,
                });
            }
            _ => {}
        }
    }

    // ------------------------------------------------------------------ Prime Agent

    fn prime(&mut self, v: &Value, out: &mut Vec<AgentEvent>) {
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "session" => self.session(v.get("id").and_then(Value::as_str), out),
            "message_start" => self.streamed = false,
            "message_update" => {
                let Some(ev) = v.get("assistantMessageEvent") else { return };
                if ev.get("type").and_then(Value::as_str) == Some("text_delta") {
                    let text = ev.get("delta").and_then(Value::as_str).unwrap_or("");
                    if !text.is_empty() {
                        self.streamed = true;
                        out.push(AgentEvent::TextDelta { text: text.to_string() });
                    }
                }
            }
            "message_end" => {
                if let Some(m) = v.get("message") {
                    self.prime_message(m, out);
                }
            }
            "tool_execution_start" => {
                let id = v.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                let name = v.get("toolName").and_then(Value::as_str).unwrap_or("tool");
                let args = v.get("args").cloned().unwrap_or(Value::Null);
                self.prime_tool_start(id, name, &args, out);
            }
            "tool_execution_end" => {
                let id = v.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                let ok = !v.get("isError").and_then(Value::as_bool).unwrap_or(false);
                let result = v.get("result");
                let output = output_text(result.and_then(|r| r.get("content")).or(result));
                self.prime_tool_end(id, ok, output, out);
            }
            "auto_retry_start" => {
                self.retrying = true;
                let attempt = v.get("attempt").and_then(Value::as_u64).unwrap_or(1);
                let max = v.get("maxAttempts").and_then(Value::as_u64).unwrap_or(attempt);
                let why = v.get("errorMessage").and_then(Value::as_str).unwrap_or("an error");
                out.push(AgentEvent::Log {
                    line: format!("Retrying after {} (attempt {attempt} of {max})", truncate(why, 300)),
                });
            }
            "auto_retry_end" => self.retrying = false,
            "agent_end" => {
                if self.retrying {
                    return;
                }
                // The last assistant message says how the run ended.
                let last = v
                    .get("messages")
                    .and_then(Value::as_array)
                    .and_then(|a| a.iter().rev().find(|m| m.get("role").and_then(Value::as_str) == Some("assistant")));
                let stop = last.and_then(|m| m.get("stopReason")).and_then(Value::as_str).unwrap_or("");
                let is_error = matches!(stop, "error" | "aborted");
                if is_error {
                    let msg = last
                        .and_then(|m| m.get("errorMessage"))
                        .and_then(Value::as_str)
                        .filter(|m| !m.is_empty())
                        .unwrap_or(if stop == "aborted" { "the run was aborted" } else { "the run failed" });
                    out.push(AgentEvent::Error { message: msg.to_string() });
                }
                let cost = std::mem::take(&mut self.cost);
                out.push(AgentEvent::Result {
                    is_error,
                    cost_usd: (cost > 0.0).then_some(cost),
                    duration_ms: None,
                    text: None,
                });
            }
            _ => {}
        }
    }

    fn prime_message(&mut self, m: &Value, out: &mut Vec<AgentEvent>) {
        match m.get("role").and_then(Value::as_str).unwrap_or("") {
            "assistant" => {
                if let Some(c) = m.pointer("/usage/cost/total").and_then(Value::as_f64)
                    && c.is_finite()
                    && c > 0.0
                {
                    self.cost += c;
                }
                let streamed = std::mem::take(&mut self.streamed);
                for item in m.get("content").and_then(Value::as_array).into_iter().flatten() {
                    match item.get("type").and_then(Value::as_str) {
                        Some("text") if !streamed => {
                            let text = item.get("text").and_then(Value::as_str).unwrap_or("");
                            if !text.trim().is_empty() {
                                out.push(AgentEvent::Text { text: text.to_string() });
                            }
                        }
                        Some("toolCall") => {
                            let id = item.get("id").and_then(Value::as_str).unwrap_or("");
                            let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                            let args = item.get("arguments").cloned().unwrap_or(Value::Null);
                            self.prime_tool_start(id, name, &args, out);
                        }
                        _ => {}
                    }
                }
            }
            "toolResult" => {
                let id = m.get("toolCallId").and_then(Value::as_str).unwrap_or("");
                let ok = !m.get("isError").and_then(Value::as_bool).unwrap_or(false);
                self.prime_tool_end(id, ok, output_text(m.get("content")), out);
            }
            _ => {}
        }
    }

    fn prime_tool_start(&mut self, id: &str, name: &str, args: &Value, out: &mut Vec<AgentEvent>) {
        if id.is_empty() || self.tools_started.insert(id.to_string()) {
            self.tool_use(id, name, args, out);
        }
    }

    fn prime_tool_end(&mut self, id: &str, ok: bool, output: String, out: &mut Vec<AgentEvent>) {
        if id.is_empty() || self.tools_finished.insert(id.to_string()) {
            self.tool_result(id, ok, output, out);
        }
    }

    // ------------------------------------------------------------------ DeepSeek Harness

    fn deepseek(&mut self, v: &Value, out: &mut Vec<AgentEvent>) {
        match v.get("type").and_then(Value::as_str).unwrap_or("") {
            "session" => self.session(v.get("sessionId").and_then(Value::as_str), out),
            "text" => {
                let text = v.get("text").and_then(Value::as_str).unwrap_or("");
                if !text.trim().is_empty() {
                    out.push(AgentEvent::Text { text: text.to_string() });
                }
            }
            "tool_call" => {
                let id = v.get("callId").and_then(Value::as_str).unwrap_or("");
                let tool = v.get("tool").and_then(Value::as_str).unwrap_or("tool");
                let input = v.get("input").cloned().unwrap_or(Value::Null);
                if tool == "apply_patch" {
                    let text = input.get("input").and_then(Value::as_str).or_else(|| input.as_str()).unwrap_or("");
                    let files = patch_files(text, &self.cwd);
                    let names: Vec<String> = files
                        .iter()
                        .map(|(p, _)| crate::event::display_path(&p.to_string_lossy(), &self.cwd))
                        .collect();
                    self.pending_patches.insert(id.to_string(), files);
                    out.push(AgentEvent::ToolUse {
                        id: id.to_string(),
                        tool: tool.to_string(),
                        summary: format!("Editing {}", truncate(&names.join(", "), 140)),
                        input,
                    });
                } else {
                    self.tool_use(id, tool, &input, out);
                }
            }
            "tool_result" => {
                let id = v.get("callId").and_then(Value::as_str).unwrap_or("");
                let ok = v.get("status").and_then(Value::as_str) == Some("completed");
                let mut output = output_text(v.get("result"));
                if output.is_empty()
                    && let Some(e) = v.pointer("/error/message").and_then(Value::as_str)
                {
                    output = truncate(e, MAX_LOG_CHARS);
                }
                self.tool_result(id, ok, output, out);
            }
            "status" => {
                if v.get("phase").and_then(Value::as_str) == Some("turn_end")
                    && let Some(msg) = deepseek_failure(v.get("reason"))
                {
                    self.error_reported = true;
                    out.push(AgentEvent::Error { message: msg });
                }
            }
            "final" => {
                let reason = v.get("reason");
                let completed = reason.and_then(|r| r.get("kind")).and_then(Value::as_str) == Some("completed");
                // The answer was already streamed as `text`; a failure not yet reported says why.
                let text = if completed || self.error_reported {
                    None
                } else {
                    Some(deepseek_failure(reason).unwrap_or_else(|| "the run ended without finishing its turn".into()))
                };
                out.push(AgentEvent::Result { is_error: !completed, cost_usd: None, duration_ms: None, text });
            }
            "error" => {
                let msg = v.get("message").and_then(Value::as_str).unwrap_or("unknown error");
                self.error_reported = true;
                out.push(AgentEvent::Error { message: msg.to_string() });
            }
            _ => {}
        }
    }

    fn antigravity_tool(&mut self, step: &Value, out: &mut Vec<AgentEvent>) {
        let Some(index) = step.get("step_index").and_then(Value::as_u64) else { return };
        let id = format!("step-{index}");
        let name = step.get("tool_name").and_then(Value::as_str).unwrap_or("tool");
        // agy capitalises its parameter names (`Path`); the shared helpers look for lowercase ones.
        let input = match step.pointer("/tool_info/parameters") {
            Some(Value::Object(m)) => {
                Value::Object(m.iter().map(|(k, v)| (k.to_ascii_lowercase(), v.clone())).collect())
            }
            _ => Value::Null,
        };
        let state = step.get("state").and_then(Value::as_str).unwrap_or("");
        if state != "DONE" && !matches!(state, "ERROR" | "FAILED" | "CANCELED" | "CANCELLED") {
            if self.open_steps.insert(index) {
                self.tool_use(&id, name, &input, out);
            }
            return;
        }
        if self.open_steps.insert(index) {
            self.tool_use(&id, name, &input, out);
        }
        self.open_steps.remove(&index);
        let ok = state == "DONE";
        let output = if ok { String::new() } else { format!("tool {state}") };
        self.tool_result(&id, ok, output, out);
    }
}

/// Why a DeepSeek Harness turn failed (`None` when it completed): its `reason` is
/// `{kind: completed|aborted|error, error?: {message, code}}`.
fn deepseek_failure(reason: Option<&Value>) -> Option<String> {
    let reason = reason?;
    let kind = reason.get("kind").and_then(Value::as_str).unwrap_or("");
    match kind {
        "completed" => None,
        "aborted" => Some("the run was aborted".into()),
        _ => {
            let msg = reason.pointer("/error/message").and_then(Value::as_str).unwrap_or("the run failed");
            Some(match reason.pointer("/error/code").and_then(Value::as_str) {
                Some(code) if !code.is_empty() => format!("{code}: {msg}"),
                _ => msg.to_string(),
            })
        }
    }
}

/// The files a Codex-style patch (`*** Add File: p`, `*** Update File: p`, `*** Delete File: p`,
/// `*** Move to: p`) changes, resolved against `cwd`.
fn patch_files(patch: &str, cwd: &Path) -> Vec<(PathBuf, ChangeKind)> {
    let mut out: Vec<(PathBuf, ChangeKind)> = Vec::new();
    for line in patch.lines() {
        let Some(rest) = line.trim_end().strip_prefix("*** ") else { continue };
        let (kind, path) = if let Some(p) = rest.strip_prefix("Add File:") {
            (ChangeKind::Added, p)
        } else if let Some(p) = rest.strip_prefix("Update File:") {
            (ChangeKind::Modified, p)
        } else if let Some(p) = rest.strip_prefix("Delete File:") {
            (ChangeKind::Deleted, p)
        } else if let Some(p) = rest.strip_prefix("Move to:") {
            (ChangeKind::Added, p)
        } else {
            continue;
        };
        let path = path.trim();
        if path.is_empty() || out.len() >= 1000 {
            continue;
        }
        let p = PathBuf::from(path);
        let p = if p.is_absolute() { p } else { cwd.join(p) };
        if !out.iter().any(|(q, _)| *q == p) {
            out.push((p, kind));
        }
    }
    out
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn parse_all(backend: Backend, lines: &str) -> Vec<AgentEvent> {
        let mut p = StreamParser::new(backend, Path::new("/proj"));
        lines.lines().flat_map(|l| p.line(l)).collect()
    }

    #[test]
    fn claude_stream() {
        let lines = r#"{"type":"system","subtype":"hook_started","hook_id":"x","session_id":"abc"}
{"type":"system","subtype":"init","cwd":"/proj","session_id":"abc","tools":["Read"]}
{"type":"assistant","message":{"content":[{"type":"text","text":"I'll fix it."},{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/proj/src/a.rs"}}]},"session_id":"abc"}
{"type":"user","message":{"content":[{"tool_use_id":"t1","type":"tool_result","content":"fn a() {}"}]}}
{"type":"assistant","message":{"content":[{"type":"thinking","thinking":""},{"type":"tool_use","id":"t2","name":"Edit","input":{"file_path":"/proj/src/a.rs","old_string":"a","new_string":"b"}}]}}
{"type":"user","message":{"content":[{"tool_use_id":"t2","type":"tool_result","content":[{"type":"text","text":"ok"}]}]}}
{"type":"rate_limit_event","rate_limit_info":{}}
not json at all
{"type":"result","subtype":"success","is_error":false,"duration_ms":45798,"total_cost_usd":0.61,"result":"Done.","session_id":"abc"}"#;
        let ev = parse_all(Backend::Claude, lines);
        assert_eq!(ev.first(), Some(&AgentEvent::Session { id: "abc".into() }));
        assert!(ev.contains(&AgentEvent::Text { text: "I'll fix it.".into() }));
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Reading src/a.rs")));
        assert!(ev.contains(&AgentEvent::ToolResult { id: "t1".into(), ok: true, output: "fn a() {}".into() }));
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/src/a.rs".into(), kind: ChangeKind::Modified }));
        assert!(ev.contains(&AgentEvent::Log { line: "not json at all".into() }));
        assert_eq!(
            ev.last(),
            Some(&AgentEvent::Result {
                is_error: false,
                cost_usd: Some(0.61),
                duration_ms: Some(45798),
                text: Some("Done.".into())
            })
        );
        // Only one session event although every line carries the id.
        assert_eq!(ev.iter().filter(|e| matches!(e, AgentEvent::Session { .. })).count(), 1);
    }

    #[test]
    fn claude_error_result_and_failed_edit() {
        let lines = r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t","name":"Write","input":{"file_path":"x.rs"}}]}}
{"type":"user","message":{"content":[{"tool_use_id":"t","type":"tool_result","content":"denied","is_error":true}]}}
{"type":"result","subtype":"error_max_turns","duration_ms":5}"#;
        let ev = parse_all(Backend::Claude, lines);
        assert!(!ev.iter().any(|e| matches!(e, AgentEvent::FileChanged { .. })));
        assert!(matches!(ev.last(), Some(AgentEvent::Result { is_error: true, .. })));
    }

    #[test]
    fn grok_messages_format() {
        let lines = r#"{"role":"assistant","content":[{"type":"text","text":"Looking."},{"type":"tool_use","id":"g1","name":"edit_file","input":{"path":"src/m.rs"}}],"session_id":"g-s"}
{"type":"message","role":"user","content":[{"type":"tool_result","tool_use_id":"g1","content":"done"}]}
{"type":"stream_event","event":{"type":"content_block_delta"}}
{"type":"result","is_error":false,"duration_ms":10}"#;
        let ev = parse_all(Backend::Grok, lines);
        assert_eq!(ev.first(), Some(&AgentEvent::Session { id: "g-s".into() }));
        assert!(ev.contains(&AgentEvent::Text { text: "Looking.".into() }));
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/src/m.rs".into(), kind: ChangeKind::Modified }));
        assert!(matches!(ev.last(), Some(AgentEvent::Result { is_error: false, .. })));
    }

    #[test]
    fn codex_stream() {
        let lines = r#"Reading additional input from stdin...
{"type":"thread.started","thread_id":"th-1"}
{"type":"turn.started"}
{"type":"item.completed","item":{"id":"item_0","type":"agent_message","text":"Inspecting."}}
{"type":"item.started","item":{"id":"item_1","type":"command_execution","command":"/bin/zsh -lc 'cargo test'","aggregated_output":"","exit_code":null,"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_1","type":"command_execution","command":"/bin/zsh -lc 'cargo test'","aggregated_output":"ok\n","exit_code":0,"status":"completed"}}
{"type":"item.started","item":{"id":"item_2","type":"file_change","changes":[{"path":"/proj/src/types.rs","kind":"update"}],"status":"in_progress"}}
{"type":"item.completed","item":{"id":"item_2","type":"file_change","changes":[{"path":"/proj/src/types.rs","kind":"update"},{"path":"new.rs","kind":"add"}],"status":"completed"}}
{"type":"item.updated","item":{"id":"item_3","type":"todo_list","items":[{"text":"Plan","completed":true},{"text":"Do","completed":false}]}}
{"type":"item.started","item":{"id":"item_4","type":"reasoning","text":"hmm"}}
{"type":"turn.completed","usage":{"input_tokens":1}}"#;
        let ev = parse_all(Backend::Codex, lines);
        assert_eq!(ev.first(), Some(&AgentEvent::Log { line: "Reading additional input from stdin...".into() }));
        assert!(ev.contains(&AgentEvent::Session { id: "th-1".into() }));
        assert!(ev.contains(&AgentEvent::Text { text: "Inspecting.".into() }));
        assert!(
            ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Running `cargo test`"))
        );
        assert!(ev.contains(&AgentEvent::ToolResult { id: "item_1".into(), ok: true, output: "ok\n".into() }));
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/new.rs".into(), kind: ChangeKind::Added }));
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::Plan { entries } if entries.len() == 2)));
        assert!(matches!(ev.last(), Some(AgentEvent::Result { is_error: false, .. })));

        let failed = parse_all(Backend::Codex, r#"{"type":"turn.failed","error":{"message":"quota"}}"#);
        assert!(failed.contains(&AgentEvent::Error { message: "quota".into() }));
    }

    #[test]
    fn antigravity_stream() {
        let lines = r#"{"event":"init","conversation_id":"c-1","init":{"cwd":"/proj","tools":[]}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":0,"state":"DONE","step_type":"user_input"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":1,"state":"ACTIVE","step_type":"agent_response","text_delta":"Sure"}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/proj/a.py"}}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":2,"state":"DONE","step_type":"tool","tool_name":"write_file","tool_info":{"name":"write_file","parameters":{"Path":"/proj/a.py"}}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":3,"state":"DONE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"pytest"}}}}
{"event":"step_update","step_update":{"conversation_id":"c-1","step_index":4,"state":"ERROR","step_type":"tool","tool_name":"view_file","tool_info":{"name":"view_file","parameters":{}}}}
{"event":"result","result":{"conversation_id":"c-1","status":"SUCCESS","response":"done","duration_seconds":1.5,"num_turns":1}}"#;
        let ev = parse_all(Backend::Antigravity, lines);
        assert_eq!(ev.first(), Some(&AgentEvent::Session { id: "c-1".into() }));
        assert!(ev.contains(&AgentEvent::TextDelta { text: "Sure".into() }));
        assert_eq!(ev.iter().filter(|e| matches!(e, AgentEvent::ToolUse { id, .. } if id == "step-2")).count(), 1);
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/a.py".into(), kind: ChangeKind::Modified }));
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Running `pytest`")));
        assert!(ev.contains(&AgentEvent::ToolResult { id: "step-4".into(), ok: false, output: "tool ERROR".into() }));
        assert_eq!(
            ev.last(),
            Some(&AgentEvent::Result { is_error: false, cost_usd: None, duration_ms: Some(1500), text: None })
        );
        let failed =
            parse_all(Backend::Antigravity, r#"{"event":"result","result":{"status":"FAILED","response":"quota"}}"#);
        assert!(
            matches!(failed.last(), Some(AgentEvent::Result { is_error: true, text: Some(t), .. }) if t == "quota")
        );
    }

    #[test]
    fn prime_stream() {
        let ev = parse_all(Backend::Prime, include_str!("../tests/fixtures/prime_tools.synthetic.jsonl"));
        assert_eq!(ev.first(), Some(&AgentEvent::Session { id: "01a2909b-0000-7000-8000-000000000001".into() }));
        // Deltas stream the text; the finished message does not repeat it, a non-streamed one does.
        let deltas: String = ev
            .iter()
            .filter_map(|e| if let AgentEvent::TextDelta { text } = e { Some(text.as_str()) } else { None })
            .collect();
        assert_eq!(deltas, "Looking at it.");
        assert!(!ev.contains(&AgentEvent::Text { text: "Looking at it.".into() }));
        assert!(ev.contains(&AgentEvent::Text { text: "Done: x is 2.".into() }));
        // Each tool once, although the message and the execution both report it.
        assert_eq!(ev.iter().filter(|e| matches!(e, AgentEvent::ToolUse { id, .. } if id == "call_1")).count(), 1);
        assert_eq!(ev.iter().filter(|e| matches!(e, AgentEvent::ToolResult { id, .. } if id == "call_1")).count(), 1);
        assert!(ev.iter().any(
            |e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Running Python: print(open('a.py').read())")
        ));
        assert!(ev.contains(&AgentEvent::ToolResult { id: "call_1".into(), ok: true, output: "x = 1\n".into() }));
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Editing a.py")));
        assert_eq!(
            ev.iter().filter(|e| matches!(e, AgentEvent::FileChanged { .. })).collect::<Vec<_>>(),
            [&AgentEvent::FileChanged { path: "/proj/a.py".into(), kind: ChangeKind::Modified }]
        );
        assert_eq!(
            ev.last(),
            Some(&AgentEvent::Result { is_error: false, cost_usd: Some(0.75), duration_ms: None, text: None })
        );
    }

    #[test]
    fn prime_auth_failure_after_a_retry() {
        // Recorded from prime-agent 0.10.10 with an expired key (digest trimmed).
        let ev = parse_all(Backend::Prime, include_str!("../tests/fixtures/prime_auth_error.jsonl"));
        assert!(matches!(ev.first(), Some(AgentEvent::Session { .. })));
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::Log { line } if line.starts_with("Retrying after 401"))));
        // The `agent_end` before the retry is not the run's end: one result, a failure.
        let results: Vec<&AgentEvent> = ev.iter().filter(|e| matches!(e, AgentEvent::Result { .. })).collect();
        assert_eq!(results, [&AgentEvent::Result { is_error: true, cost_usd: None, duration_ms: None, text: None }]);
        assert_eq!(
            ev.iter().filter(|e| matches!(e, AgentEvent::Error { .. })).collect::<Vec<_>>(),
            [&AgentEvent::Error { message: "401 API key expired.".into() }]
        );
        assert!(!ev.iter().any(|e| matches!(e, AgentEvent::Text { .. } | AgentEvent::TextDelta { .. })));
    }

    #[test]
    fn deepseek_stream() {
        let ev = parse_all(Backend::DeepSeek, include_str!("../tests/fixtures/dsh_tools.synthetic.jsonl"));
        assert_eq!(
            ev.first(),
            Some(&AgentEvent::Session { id: "session-00000000-0000-4000-8000-000000000001".into() })
        );
        assert!(ev.contains(&AgentEvent::Text { text: "Reading a.py.".into() }));
        assert!(!ev.iter().any(|e| matches!(e, AgentEvent::Text { text } if text.contains("first"))), "no thinking");
        assert!(ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Reading a.py")));
        assert!(ev.contains(&AgentEvent::ToolResult { id: "call_0".into(), ok: true, output: "x = 1\n".into() }));
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/a.py".into(), kind: ChangeKind::Modified }));
        assert!(
            ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Editing b.py, old.py"))
        );
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/b.py".into(), kind: ChangeKind::Added }));
        assert!(ev.contains(&AgentEvent::FileChanged { path: "/proj/old.py".into(), kind: ChangeKind::Deleted }));
        assert!(
            ev.iter().any(|e| matches!(e, AgentEvent::ToolUse { summary, .. } if summary == "Running `pytest -q`"))
        );
        assert!(ev.iter().any(
            |e| matches!(e, AgentEvent::ToolResult { id, ok: false, output } if id == "call_3" && output.contains("sandbox"))
        ));
        assert_eq!(
            ev.last(),
            Some(&AgentEvent::Result { is_error: false, cost_usd: None, duration_ms: None, text: None })
        );
    }

    #[test]
    fn deepseek_auth_failure() {
        // Recorded from dsh 0.3.0-rc.4 without an API key.
        let ev = parse_all(Backend::DeepSeek, include_str!("../tests/fixtures/dsh_auth_error.jsonl"));
        assert!(matches!(ev.first(), Some(AgentEvent::Session { id }) if id.starts_with("session-")));
        let errors: Vec<&AgentEvent> = ev.iter().filter(|e| matches!(e, AgentEvent::Error { .. })).collect();
        assert_eq!(errors.len(), 1);
        assert!(
            matches!(errors[0], AgentEvent::Error { message } if message.starts_with("AUTH: Authentication Fails"))
        );
        assert_eq!(
            ev.last(),
            Some(&AgentEvent::Result { is_error: true, cost_usd: None, duration_ms: None, text: None })
        );
        // A failure outside a turn: an `error` line and no `final`.
        let ev = parse_all(Backend::DeepSeek, r#"{"type":"error","message":"unknown option '--bogus'"}"#);
        assert_eq!(ev, [AgentEvent::Error { message: "unknown option '--bogus'".into() }]);
        // A `final` without a terminal turn is a failure that says so.
        let ev = parse_all(Backend::DeepSeek, r#"{"type":"final","sessionId":"s","reason":null,"text":""}"#);
        assert!(matches!(ev.last(), Some(AgentEvent::Result { is_error: true, text: Some(_), .. })));
        let ev = parse_all(Backend::DeepSeek, r#"{"type":"final","reason":{"kind":"aborted"},"text":""}"#);
        assert!(
            matches!(ev.last(), Some(AgentEvent::Result { is_error: true, text: Some(t), .. }) if t.contains("aborted"))
        );
    }

    #[test]
    fn patch_files_are_read_defensively() {
        let cwd = Path::new("/p");
        assert_eq!(
            patch_files(
                "*** Update File: src/a.rs\n*** Move to: src/b.rs\n*** Update File: src/a.rs\n*** Add File:\n",
                cwd
            ),
            [(PathBuf::from("/p/src/a.rs"), ChangeKind::Modified), (PathBuf::from("/p/src/b.rs"), ChangeKind::Added)]
        );
        assert!(patch_files("", cwd).is_empty());
        assert!(patch_files("***", cwd).is_empty());
    }

    #[test]
    fn hostile_lines_never_panic() {
        let junk = [
            "",
            "{",
            "[]",
            "42",
            "null",
            r#"{"type":5}"#,
            r#"{"type":"assistant","message":{"content":"plain"}}"#,
            r#"{"type":"assistant","message":{"content":[1,null,{"type":"tool_use"}]}}"#,
            r#"{"type":"item.completed","item":{"type":"file_change","changes":[{"path":5}]}}"#,
            r#"{"type":"item.completed","item":null}"#,
            r#"{"type":"tool_result","tool_id":null}"#,
            r#"{"type":"result","stats":"x"}"#,
            r#"{"type":"message_end","message":{"role":"assistant","content":[{"type":"toolCall"},5],"usage":{"cost":{"total":"x"}}}}"#,
            r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":7}}"#,
            r#"{"type":"tool_execution_end","result":5,"isError":"no"}"#,
            r#"{"type":"agent_end","messages":"x"}"#,
            r#"{"type":"auto_retry_start","attempt":-1}"#,
            r#"{"type":"tool_call","tool":"apply_patch","input":{"input":5}}"#,
            r#"{"type":"tool_result","status":null,"error":7}"#,
            r#"{"type":"status","phase":"turn_end","reason":[]}"#,
            r#"{"type":"final","reason":{"kind":5,"error":"x"}}"#,
            "\u{0}\u{1b}[31m",
        ];
        for b in Backend::ALL {
            let mut p = StreamParser::new(b, Path::new("/"));
            for j in junk {
                let _ = p.line(j);
            }
        }
    }
}
