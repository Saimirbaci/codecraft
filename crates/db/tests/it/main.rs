//! Integration tests of `db`, compiled as one test program: each file under `tests/it/` is a
//! module (one link instead of one per file saves gigabytes of build output and minutes of
//! linking). Run one file's tests with `cargo test -p <crate> --test it <module>::`.
#![allow(
    clippy::panic,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::unreachable,
    clippy::indexing_slicing
)]

mod bind_params;
mod clickhouse;
mod duckdb;
mod mssql;
mod postgres;
mod redis;
mod schema_tools;
mod sqlite;
mod transactions;
