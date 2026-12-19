//! Control protocol v1 over HTTP: `POST /v1/command` on IPv4 loopback with the daemon's
//! per-launch bearer token. Every call is blocking; callers run it on a worker thread.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::run::Snapshot;
use crate::scope::GateScope;
use crate::{PiCoreError, Result};

/// The daemon's connection descriptor (`connection-<port>.json`, owner-only).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Connection {
    pub port: u16,
    pub token: String,
}

impl std::fmt::Debug for Connection {
    // Never print the token.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Connection").field("port", &self.port).field("token", &"…").finish()
    }
}

impl Connection {
    pub fn read(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)?;
        serde_json::from_str(&text).map_err(|e| PiCoreError::Protocol(format!("{}: {e}", path.display())))
    }
}

/// How to start a run.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StartOptions {
    pub prompt: String,
    pub workspace: std::path::PathBuf,
    /// `mock`, `anthropic`, `openai`, `openrouter`, `ollama` or `spark`.
    pub provider: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Run in a detached git worktree of the workspace.
    #[serde(default)]
    pub worktree: bool,
    /// Use the grounded plan → verify → controller pipeline.
    #[serde(default)]
    pub plan: bool,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub skill_dirs: Vec<std::path::PathBuf>,
    /// Continue from an earlier run's checkpoint.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub resume_session_id: Option<String>,
}

/// The providers PI Core knows.
pub const PROVIDERS: [&str; 6] = ["mock", "anthropic", "openai", "openrouter", "ollama", "spark"];

/// A reviewer's decision on the parked action.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub enum Decision {
    /// Run it as proposed.
    Proceed,
    /// Run this replacement instead (tool input, whole LLM request, summary text, …).
    Modify(Value),
    /// Skip it; the feedback goes back to the model.
    Reject(Option<String>),
    /// Cancel the whole run.
    Abort,
}

impl Decision {
    pub fn id(&self) -> &'static str {
        match self {
            Self::Proceed => "proceed",
            Self::Modify(_) => "modify",
            Self::Reject(_) => "reject",
            Self::Abort => "abort",
        }
    }
}

const TIMEOUT: Duration = Duration::from_secs(15);

#[derive(Clone, Debug)]
pub struct Client {
    conn: Connection,
}

impl Client {
    pub fn new(conn: Connection) -> Self {
        Self { conn }
    }

    pub fn port(&self) -> u16 {
        self.conn.port
    }

    /// Send one command (`version: 1` is added) and return the reply.
    pub fn command(&self, command: &str, mut fields: Value) -> Result<Value> {
        let body = match fields.as_object_mut() {
            Some(map) => {
                map.insert("version".into(), json!(1));
                map.insert("command".into(), json!(command));
                fields
            }
            None => json!({ "version": 1, "command": command }),
        };
        let url = format!("http://127.0.0.1:{}/v1/command", self.conn.port);
        let resp = ureq::post(&url)
            .timeout(TIMEOUT)
            .set("Authorization", &format!("Bearer {}", self.conn.token))
            .send_json(body);
        match resp {
            Ok(r) => r.into_json::<Value>().map_err(|e| PiCoreError::Protocol(format!("bad reply: {e}"))),
            Err(ureq::Error::Status(401, _)) => Err(PiCoreError::Daemon("the daemon refused the token".into())),
            Err(ureq::Error::Status(code, r)) => {
                let text = r.into_string().unwrap_or_default();
                let msg = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|v| v.get("error").and_then(Value::as_str).map(str::to_string))
                    .unwrap_or_else(|| format!("HTTP {code}: {}", crate::first_line(&text)));
                Err(PiCoreError::Daemon(msg))
            }
            Err(e) => Err(PiCoreError::Unreachable(e.to_string())),
        }
    }

    /// Start a run; returns its id.
    pub fn start_run(&self, opts: &StartOptions) -> Result<String> {
        let fields = serde_json::to_value(opts).map_err(|e| PiCoreError::Protocol(e.to_string()))?;
        let reply = self.command("start_run", fields)?;
        reply
            .get("run_id")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| PiCoreError::Protocol("start_run returned no run_id".into()))
    }

    pub fn snapshot(&self, run: &str) -> Result<Snapshot> {
        let v = self.command("snapshot", json!({ "run_id": run }))?;
        serde_json::from_value(v).map_err(|e| PiCoreError::Protocol(format!("bad snapshot: {e}")))
    }

    /// `pause`, `resume`, `step` or `stop`.
    pub fn control(&self, run: &str, command: &str) -> Result<()> {
        if !matches!(command, "pause" | "resume" | "step" | "stop") {
            return Err(PiCoreError::Protocol(format!("not a run control: {command}")));
        }
        self.command(command, json!({ "run_id": run })).map(|_| ())
    }

    pub fn decide(&self, run: &str, action: &str, decision: &Decision) -> Result<()> {
        let mut fields = json!({ "run_id": run, "pending_action_id": action, "decision": decision.id() });
        match decision {
            Decision::Modify(payload) => fields["payload"] = payload.clone(),
            Decision::Reject(Some(feedback)) => fields["feedback"] = json!(feedback),
            _ => {}
        }
        self.command("decide", fields).map(|_| ())
    }

    pub fn set_gate_scope(&self, run: &str, scope: &GateScope) -> Result<()> {
        self.command("set_gate_scope", json!({ "run_id": run, "scope": scope })).map(|_| ())
    }

    /// Label an event; returns the annotation's id.
    pub fn annotate(&self, run: &str, event: &str, labels: &[String], note: &str) -> Result<String> {
        let reply =
            self.command("annotate", json!({ "run_id": run, "event_id": event, "labels": labels, "note": note }))?;
        Ok(reply.get("id").and_then(Value::as_str).unwrap_or_default().to_string())
    }

    /// The annotated journal as JSONL.
    pub fn export(&self, run: &str) -> Result<String> {
        let reply = self.command("export_run", json!({ "run_id": run }))?;
        Ok(reply.get("jsonl").and_then(Value::as_str).unwrap_or_default().to_string())
    }
}
