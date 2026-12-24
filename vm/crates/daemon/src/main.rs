//! `codecraft-engined`: the CodeCraft container engine daemon.
//!
//! Owns `~/.codecraft/engine/docker.sock` (Docker Engine API) and `engine.sock` (control),
//! starts the VM on the first Docker API connection, forwards published ports, serves egress and
//! DNS to the guest, and stops the VM after `idle_timeout_secs` with nothing running.
//!
//! Usually started by `ccengine start` (detached, logging to `logs/daemon.log`); run it in a
//! terminal with `codecraft-engined` to watch it. SIGTERM/SIGINT stop the VM cleanly and exit.
//!
//! Unix hosts only (macOS, Linux): on Windows it builds and explains that the host is not
//! supported yet.

#[cfg(unix)]
mod api;
#[cfg(unix)]
mod app;
#[cfg(unix)]
mod disk;
#[cfg(unix)]
mod engine;
#[cfg(unix)]
mod hostsvc;
#[cfg_attr(not(unix), allow(dead_code))]
mod log;
#[cfg(unix)]
mod ports;
#[cfg(unix)]
mod provision;
#[cfg(unix)]
mod server;
#[cfg(unix)]
mod sys;

use std::process::ExitCode;

#[cfg(unix)]
pub use app::shutdown;

#[cfg(unix)]
fn main() -> ExitCode {
    app::main()
}

#[cfg(not(unix))]
fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--version") {
        println!("codecraft-engined {}", codecraft_engine_proto::ENGINE_VERSION);
        return ExitCode::SUCCESS;
    }
    eprintln!("codecraft-engined: {}", codecraft_engine_proto::host::UNSUPPORTED);
    ExitCode::FAILURE
}
