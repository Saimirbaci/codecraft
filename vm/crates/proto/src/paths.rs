//! The engine's on-disk layout, rooted at `~/.codecraft/engine` (override with
//! `CODECRAFT_ENGINE_HOME`).
//!
//! ```text
//! ~/.codecraft/engine/
//!   docker.sock          Docker Engine API (DOCKER_HOST=unix://…/docker.sock)
//!   engine.sock          daemon control socket (JSON lines, see `control`)
//!   config.json          EngineConfig
//!   bin/                 ccengine, codecraft-engined, codecraft-vmm, docker, docker-compose
//!   cli-plugins/         docker-compose (for `docker compose`)
//!   lib/                 libkrun, libkrunfw
//!   guest/               codecraft-guest (mounted read-only in the VM) + boot.json
//!   vm/                  system.img (Alpine + dockerd), data.img (/var/lib/docker)
//!   run/                 agent.sock, host.sock (vsock bridges), vm.json, daemon.lock
//!   logs/                daemon.log, console.log, provision.log
//!   cache/               downloaded Alpine minirootfs
//! ```

use std::env;
use std::path::{Path, PathBuf};

/// Environment variable overriding the engine home.
pub const HOME_ENV: &str = "CODECRAFT_ENGINE_HOME";

/// Resolved engine paths.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnginePaths {
    root: PathBuf,
}

impl EnginePaths {
    /// Paths under an explicit root.
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    /// `$CODECRAFT_ENGINE_HOME`, else `$HOME/.codecraft/engine`. `None` without a home directory.
    pub fn from_env() -> Option<Self> {
        if let Some(root) = env::var_os(HOME_ENV).filter(|v| !v.is_empty()) {
            return Some(Self::new(PathBuf::from(root)));
        }
        let home = env::var_os("HOME").filter(|v| !v.is_empty())?;
        Some(Self::new(PathBuf::from(home).join(".codecraft").join("engine")))
    }

    pub fn root(&self) -> &Path {
        &self.root
    }
    pub fn docker_sock(&self) -> PathBuf {
        self.root.join("docker.sock")
    }
    /// `unix://…/docker.sock`, ready for `DOCKER_HOST`.
    pub fn docker_host(&self) -> String {
        format!("unix://{}", self.docker_sock().display())
    }
    pub fn control_sock(&self) -> PathBuf {
        self.root.join("engine.sock")
    }
    pub fn config_file(&self) -> PathBuf {
        self.root.join("config.json")
    }
    pub fn bin_dir(&self) -> PathBuf {
        self.root.join("bin")
    }
    pub fn cli_plugins_dir(&self) -> PathBuf {
        self.root.join("cli-plugins")
    }
    pub fn lib_dir(&self) -> PathBuf {
        self.root.join("lib")
    }
    pub fn guest_dir(&self) -> PathBuf {
        self.root.join("guest")
    }
    pub fn guest_agent(&self) -> PathBuf {
        self.guest_dir().join("codecraft-guest")
    }
    pub fn boot_config(&self) -> PathBuf {
        self.guest_dir().join("boot.json")
    }
    pub fn vm_dir(&self) -> PathBuf {
        self.root.join("vm")
    }
    pub fn system_img(&self) -> PathBuf {
        self.vm_dir().join("system.img")
    }
    pub fn data_img(&self) -> PathBuf {
        self.vm_dir().join("data.img")
    }
    /// Marker written after a successful provisioning; holds the system image version.
    pub fn system_stamp(&self) -> PathBuf {
        self.vm_dir().join("system.version")
    }
    pub fn stage_dir(&self) -> PathBuf {
        self.vm_dir().join("stage")
    }
    pub fn run_dir(&self) -> PathBuf {
        self.root.join("run")
    }
    /// Host end of the guest agent's vsock port ([`crate::wire::AGENT_PORT`]).
    pub fn agent_sock(&self) -> PathBuf {
        self.run_dir().join("agent.sock")
    }
    /// Host service the guest connects to ([`crate::wire::HOST_PORT`]).
    pub fn host_sock(&self) -> PathBuf {
        self.run_dir().join("host.sock")
    }
    pub fn vm_spec(&self) -> PathBuf {
        self.run_dir().join("vm.json")
    }
    pub fn lock_file(&self) -> PathBuf {
        self.run_dir().join("daemon.lock")
    }
    pub fn logs_dir(&self) -> PathBuf {
        self.root.join("logs")
    }
    pub fn daemon_log(&self) -> PathBuf {
        self.logs_dir().join("daemon.log")
    }
    pub fn console_log(&self) -> PathBuf {
        self.logs_dir().join("console.log")
    }
    pub fn provision_log(&self) -> PathBuf {
        self.logs_dir().join("provision.log")
    }
    pub fn cache_dir(&self) -> PathBuf {
        self.root.join("cache")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn layout_is_rooted() {
        let p = EnginePaths::new("/x/engine");
        assert_eq!(p.docker_sock(), Path::new("/x/engine/docker.sock"));
        assert_eq!(p.docker_host(), "unix:///x/engine/docker.sock");
        assert_eq!(p.agent_sock(), Path::new("/x/engine/run/agent.sock"));
        assert_eq!(p.guest_agent(), Path::new("/x/engine/guest/codecraft-guest"));
        assert_eq!(p.data_img(), Path::new("/x/engine/vm/data.img"));
        assert_eq!(p.console_log(), Path::new("/x/engine/logs/console.log"));
    }

    #[test]
    fn unix_socket_paths_fit_sun_path_for_a_typical_home() {
        // macOS limits sun_path to 104 bytes.
        let p = EnginePaths::new("/Users/some.rather-long-user-name/.codecraft/engine");
        for s in [p.docker_sock(), p.control_sock(), p.agent_sock(), p.host_sock()] {
            assert!(s.as_os_str().len() < 104, "{}", s.display());
        }
    }
}
