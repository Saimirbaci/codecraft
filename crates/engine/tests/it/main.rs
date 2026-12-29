//! Integration tests of `engine`, compiled as one test program: each file under `tests/it/` is a
//! module (one link instead of one per file saves gigabytes of build output and minutes of
//! linking). Run one file's tests with `cargo test -p <crate> --test it <module>::`.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::indexing_slicing
)]

/// One Instruments (`xctrace`) recording at a time across all modules: concurrent recordings
/// fail or see each other's samples.
pub static XCTRACE: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// How long a test may wait for background work to finish: a deadline for a polling loop, never
/// a sleep, so a generous value costs nothing when things work. `base` is what the work needs on
/// a quiet machine; it is multiplied by `CODECRAFT_TEST_PATIENCE` (default 4) because all of this
/// crate's tests run at once in one program, often while other builds load the machine, and a
/// git, cargo or sqlite step that takes 2 s alone then takes 20 s or more.
pub fn patience(base: std::time::Duration) -> std::time::Duration {
    let factor = std::env::var("CODECRAFT_TEST_PATIENCE").ok().and_then(|v| v.parse::<u32>().ok()).unwrap_or(4);
    base.saturating_mul(factor.max(1))
}

mod agent_everywhere;
mod agent_checkpoints;
mod agent_jobs;
mod agent_prime_deepseek;
mod agent_results_camel_case;
mod agent_sessions;
mod agent_sessions_sr;
mod agent_tools;
mod analysis_ca;
mod analysis_editor;
mod analysis_live;
mod app_update;
mod completion_e2e;
mod cpp_clion;
mod csvtable;
mod database;
mod database_dq;
mod database_dx;
mod database_schema;
mod database_sources;
mod database_tx;
mod debugger;
mod debugger_dbg;
mod debugger_dm;
mod debugger_values;
mod debugger_views;
mod docker_api;
mod docker_engine;
mod docview;
mod picore;
mod hot_exit;
mod ide_server;
mod inspections;
mod notebook;
mod optimize_imports;
mod panes;
mod panic_hunt;
mod polyglot_lsp;
mod profiler_pp;
mod profiler_real;
mod python;
mod python_tools;
mod qa_m14;
mod qa_m15;
mod refactor;
mod remote_targets;
mod run_config_rc;
mod run_configurations;
mod rust_analyzer;
mod rust_depth;
mod sandbox;
mod selfupdate;
mod session_restore;
mod spec_agents;
mod spec_bootstrap;
mod spec_confirm;
mod spec_implement;
mod split_decorations;
mod sql_editor;
mod sql_lang;
mod terminal;
mod terminal_remote_restore;
mod terminal_restore;
mod testing;
mod usage;
mod vcs;
mod vcs_changes;
mod vcs_more;
mod web_panes;
