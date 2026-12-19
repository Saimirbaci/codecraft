//! CodeCraft's link to PI Core, the human-controlled agent harness (L0, no workspace deps).
//!
//! PI Core runs in its own process (`pi-daemon`) and is driven over its local control protocol
//! v1: JSON commands over HTTP on IPv4 loopback with a per-launch bearer token. Every LLM call,
//! tool call, steering message, compaction, submit and child spawn can park at a gate until a
//! human proceeds, modifies, rejects or aborts it.
//!
//! - [`daemon`]: find `pi-daemon`, start it, read its connection descriptor, stop it.
//! - [`client`]: the protocol commands (start, snapshot, pause/resume/step/stop, decide, gate
//!   scope, annotate, export).
//! - [`run`]: a run's snapshot and journal events.
//! - [`scope`]: gate policies, resolved exactly as PI Core resolves them.
#![deny(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::unimplemented,
    clippy::todo,
    clippy::unreachable
)]

pub mod client;
pub mod daemon;
pub mod run;
pub mod scope;

pub use client::{Client, Connection, Decision, StartOptions};
pub use daemon::Daemon;
pub use run::{Event, EventClass, Snapshot};
pub use scope::{GateMode, GateScope, Policy};

#[derive(Debug, thiserror::Error)]
pub enum PiCoreError {
    #[error("cannot start {program}: {source}")]
    Spawn { program: String, source: std::io::Error },
    /// The daemon answered with an error.
    #[error("PI Core: {0}")]
    Daemon(String),
    /// No answer (daemon gone, connection refused, timeout).
    #[error("PI Core daemon unreachable: {0}")]
    Unreachable(String),
    #[error("PI Core protocol: {0}")]
    Protocol(String),
    #[error(transparent)]
    Io(#[from] std::io::Error),
}

pub type Result<T> = std::result::Result<T, PiCoreError>;

/// The first line of `s`, at most 160 chars.
pub fn first_line(s: &str) -> String {
    let line = s.lines().find(|l| !l.trim().is_empty()).unwrap_or_default().trim();
    if line.chars().count() <= 160 {
        return line.to_string();
    }
    let mut out: String = line.chars().take(159).collect();
    out.push('…');
    out
}
