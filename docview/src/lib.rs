//! codecraft-docview: the read-only PDF/DOCX renderer CodeCraft runs as a child process.
//!
//! The IDE talks to it with JSON lines over stdin/stdout (see `README.md` for the protocol). It
//! is a separate process so that a crash or a runaway allocation in a document backend never
//! takes the IDE down with it; inside the process every request is still guarded so that one bad
//! page becomes an error reply instead of a dead helper.

pub mod doc;
pub mod docx;
pub mod pdf;
pub mod protocol;

/// Protocol version printed by `--version` and documented in `README.md`.
pub const PROTOCOL: u32 = 1;

/// `codecraft-docview <version> protocol <n>`.
pub fn version_line() -> String {
    format!("codecraft-docview {} protocol {PROTOCOL}", env!("CARGO_PKG_VERSION"))
}
