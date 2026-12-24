//! Shared building blocks of the CodeCraft container engine.
//!
//! The engine is three host processes and one guest process:
//!
//! - `codecraft-engined` (daemon) owns `~/.codecraft/engine/docker.sock`, starts the VM on demand,
//!   forwards published ports and stops the VM when idle;
//! - `codecraft-vmm` turns itself into the VM (libkrun: HVF on macOS, KVM on Linux);
//! - `ccengine` is the CLI;
//! - `codecraft-guest` is PID 2 in the VM: it sets the guest up, supervises dockerd and serves the
//!   host over vsock.
//!
//! This crate holds what they share: [`paths`], [`config`], the host/guest [`wire`] protocol,
//! the daemon [`control`] protocol, which [`host`]s are supported, the stream [`splice`], [`udp`] port forwarding and
//! outbound UDP ([`udp_egress`], [`packet`]), a tiny [`dns`] codec and a tiny
//! [`http`] client for the Docker Engine API. Everything here is plain `std` and is unit tested
//! without a VM.

pub mod boot;
pub mod config;
pub mod control;
pub mod dns;
pub mod host;
pub mod http;
pub mod packet;
pub mod paths;
pub mod splice;
pub mod udp;
pub mod udp_egress;
pub mod wire;

/// Version of the engine (all binaries share it).
pub const ENGINE_VERSION: &str = env!("CARGO_PKG_VERSION");
