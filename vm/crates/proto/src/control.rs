//! The daemon's control protocol on `engine.sock`: one JSON [`ControlRequest`] line, one JSON
//! [`crate::wire::Response`] line back (its `data` is a [`Status`] for `status`, `start` and
//! `stop`). This is the contract the IDE and `ccengine` use.
//!
//! `tunnel` is special: after the `ok` response, the connection is spliced to a fresh guest agent
//! connection (the client then speaks [`crate::wire`] to the agent), and the VM counts as busy
//! while it is open. `ccengine shell` uses it.

use serde::{Deserialize, Serialize};

/// A control request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum ControlRequest {
    /// Current [`Status`].
    Status,
    /// Start the VM (provisioning it first if needed) and wait until Docker answers.
    Start,
    /// Stop the VM (containers stop with it). The daemon keeps running and starts the VM again
    /// on the next Docker API connection.
    Stop,
    /// Stop the VM and exit the daemon.
    Shutdown,
    /// Splice this connection to the guest agent (see module docs).
    Tunnel,
    /// Restart exactly the containers the disk guard stopped (refused while free space is
    /// still below the resume level). Answers a [`Status`].
    DiskResume,
    /// Like `Start`, but boots the VM even when free disk space is below the disk guard's stop
    /// level ("maintenance": containers stay stopped, only requests that free space or read
    /// are served), so images and volumes can be pruned. Answers a [`Status`].
    StartLowDisk,
}

/// The disk guard's state (see `disk_guard` in [`Status`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskGuard {
    /// Enough free space (or the guard is off).
    #[default]
    Ok,
    /// Below the warning level: the user was notified.
    Low,
    /// Below the stop level: containers were stopped and requests that grow the data disk are
    /// refused until free space is back above the resume level.
    Critical,
}

impl DiskGuard {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Low => "low",
            Self::Critical => "critical",
        }
    }
}

/// VM lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VmState {
    Stopped,
    Provisioning,
    Starting,
    Running,
    Stopping,
    Failed,
}

impl VmState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stopped => "stopped",
            Self::Provisioning => "provisioning",
            Self::Starting => "starting",
            Self::Running => "running",
            Self::Stopping => "stopping",
            Self::Failed => "failed",
        }
    }
}

/// A published container port the daemon forwards from the host.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct PortForward {
    /// Host address the daemon listens on.
    pub host_ip: String,
    pub host_port: u16,
    /// `tcp` or `udp`.
    pub protocol: String,
    /// Container name (first name, without the leading slash).
    pub container: String,
}

/// Daemon and VM status.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub engine_version: String,
    pub state: VmState,
    pub daemon_pid: u32,
    #[serde(default)]
    pub vm_pid: Option<u32>,
    /// Seconds since the VM became ready.
    #[serde(default)]
    pub uptime_secs: Option<u64>,
    /// Milliseconds from VM process start to Docker answering, for the last start.
    #[serde(default)]
    pub last_boot_ms: Option<u64>,
    pub docker_host: String,
    #[serde(default)]
    pub containers_running: usize,
    /// Open Docker API / tunnel connections.
    #[serde(default)]
    pub active_connections: usize,
    #[serde(default)]
    pub ports: Vec<PortForward>,
    pub cpus: u8,
    pub memory_mib: u32,
    pub idle_timeout_secs: u64,
    #[serde(default)]
    pub last_error: Option<String>,
    /// Free bytes on the disk holding the engine home (`data.img`); `None` when unknown or
    /// the disk guard is off.
    #[serde(default)]
    pub disk_free_bytes: Option<u64>,
    #[serde(default)]
    pub disk_guard: DiskGuard,
    /// Names of the containers the disk guard stopped; `disk_resume` restarts them.
    #[serde(default)]
    pub disk_stopped_containers: Vec<String>,
    /// The guard's levels in bytes (0 when the guard is off).
    #[serde(default)]
    pub disk_warn_free_bytes: u64,
    #[serde(default)]
    pub disk_stop_free_bytes: u64,
    #[serde(default)]
    pub disk_resume_free_bytes: u64,
    /// A sentence describing the disk guard's state when it is not `ok`.
    #[serde(default)]
    pub disk_guard_message: Option<String>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn requests_are_tagged() {
        assert_eq!(serde_json::to_string(&ControlRequest::Status).unwrap(), r#"{"op":"status"}"#);
        let r: ControlRequest = serde_json::from_str(r#"{"op":"tunnel"}"#).unwrap();
        assert_eq!(r, ControlRequest::Tunnel);
    }

    #[test]
    fn status_round_trips_and_tolerates_missing_optionals() {
        let s = Status {
            engine_version: "0.1.0".into(),
            state: VmState::Running,
            daemon_pid: 1,
            vm_pid: Some(2),
            uptime_secs: Some(3),
            last_boot_ms: Some(900),
            docker_host: "unix:///x".into(),
            containers_running: 1,
            active_connections: 0,
            ports: vec![PortForward {
                host_ip: "127.0.0.1".into(),
                host_port: 8080,
                protocol: "tcp".into(),
                container: "web".into(),
            }],
            cpus: 4,
            memory_mib: 4096,
            idle_timeout_secs: 600,
            last_error: None,
            disk_free_bytes: Some(12 << 30),
            disk_guard: DiskGuard::Critical,
            disk_stopped_containers: vec!["db".into()],
            disk_warn_free_bytes: 10 << 30,
            disk_stop_free_bytes: 5 << 30,
            disk_resume_free_bytes: 6 << 30,
            disk_guard_message: Some("x".into()),
        };
        let text = serde_json::to_string(&s).unwrap();
        assert!(text.contains(r#""disk_guard":"critical""#), "{text}");
        assert!(text.contains(r#""disk_stopped_containers":["db"]"#), "{text}");
        let back: Status = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
        let minimal: Status = serde_json::from_str(
            r#"{"engine_version":"x","state":"stopped","daemon_pid":1,"docker_host":"d","cpus":1,"memory_mib":512,"idle_timeout_secs":0}"#,
        )
        .unwrap();
        assert_eq!(minimal.state, VmState::Stopped);
        assert!(minimal.ports.is_empty());
        assert_eq!(minimal.disk_guard, DiskGuard::Ok);
        assert_eq!(minimal.disk_free_bytes, None);
        assert!(minimal.disk_stopped_containers.is_empty());
        let r: ControlRequest = serde_json::from_str(r#"{"op":"disk_resume"}"#).unwrap();
        assert_eq!(r, ControlRequest::DiskResume);
        assert_eq!(serde_json::to_string(&ControlRequest::StartLowDisk).unwrap(), r#"{"op":"start_low_disk"}"#);
    }
}
