//! Integration tests of `selfupdate`, compiled as one test program: each file under `tests/it/` is a
//! module (one link instead of one per file saves gigabytes of build output and minutes of
//! linking). Run one file's tests with `cargo test -p <crate> --test it <module>::`.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::indexing_slicing
)]

mod atomic;
mod failure_streak;
mod health;
mod nonregular;
mod provenance;
mod rollback;
