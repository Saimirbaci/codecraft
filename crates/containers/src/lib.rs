//! CodeCraft containers: talk to a container engine over its socket with the Docker Engine API.
//!
//! OrbStack, Docker Desktop, Colima, Rancher Desktop, Podman and the CodeCraft engine all serve
//! this API on a local socket, so one small client covers them all and the IDE does not need
//! the `docker` program for lists, start/stop, logs, stats, events, pulls or exec. Everything
//! here blocks; callers run it on worker threads.
//!
//! - [`endpoint`]: find the engines on this machine (`DOCKER_HOST`, Docker contexts, known sockets).
//! - [`http`]: a minimal HTTP/1.1 client over a Unix socket.
//! - [`api`]: the calls and their data ([`api::Client`]).
//! - [`stream`]: multiplexed log streams and line splitting.
//! - [`engine`]: the CodeCraft engine's status, start and stop.
//! - [`bundle`]: the engine shipped inside the app, and installing or updating it.

pub mod api;
pub mod bundle;
pub mod endpoint;
pub mod engine;
pub mod http;
pub mod sandbox;
pub mod stream;

pub use api::{Client, ContainerSummary, CreateSpec, DiskUsage, EngineInfo, Event, ExecOutput, Sample, Stats};
pub use endpoint::{Endpoint, Env};

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("cannot connect to {0}: {1}")]
    Connect(String, String),
    #[error("{0}")]
    Io(String),
    #[error("unexpected answer from the engine: {0}")]
    Protocol(String),
    #[error("{message} ({status})")]
    Api { status: u16, message: String },
    #[error("the answer is larger than {0} bytes")]
    TooLarge(u64),
    #[error("{0}")]
    Invalid(String),
}

impl Error {
    pub(crate) fn io(e: std::io::Error) -> Self {
        Self::Io(e.to_string())
    }

    /// The engine said the thing does not exist.
    pub fn is_not_found(&self) -> bool {
        matches!(self, Self::Api { status: 404, .. })
    }
}
