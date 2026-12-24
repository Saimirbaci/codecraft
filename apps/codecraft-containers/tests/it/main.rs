//! Integration tests of the container monitor, compiled as one test program: the backend and the
//! UI (driven headlessly with egui_kittest) against a fake Docker engine and a fake CodeCraft
//! engine control socket. Never OrbStack, never the real engine.
#![cfg(unix)]
#![allow(clippy::panic, clippy::unwrap_used, clippy::expect_used, clippy::unreachable, clippy::indexing_slicing)]

mod fake;
mod monitor;
