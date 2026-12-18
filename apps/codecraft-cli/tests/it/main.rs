//! Integration tests of `codecraft-cli`, compiled as one test program: each file under `tests/it/` is a
//! module (one link instead of one per file saves gigabytes of build output and minutes of
//! linking). Run one file's tests with `cargo test -p <crate> --test it <module>::`.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::indexing_slicing
)]

mod agent_cli;
mod agent_connect;
mod agent_playbook;
mod agent_workflows;
