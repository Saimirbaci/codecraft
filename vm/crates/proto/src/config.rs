//! `config.json`: user-tunable engine settings. Every field has a default, so a missing file or a
//! partial file is fine; unknown fields are ignored.

use std::fs;
use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

/// A host directory shared into the VM with virtio-fs, so bind mounts (`-v $PWD:/app`) work with
/// host paths.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Share {
    /// Absolute host path.
    pub host_path: String,
    /// Where it appears in the guest; defaults to `host_path` (same paths on both sides).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guest_path: Option<String>,
    /// Extra guest paths bind-mounted to the same share (macOS: `/tmp` for `/private/tmp`).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub aliases: Vec<String>,
    #[serde(default)]
    pub read_only: bool,
}

impl Share {
    pub fn new(host_path: impl Into<String>) -> Self {
        Self { host_path: host_path.into(), guest_path: None, aliases: Vec::new(), read_only: false }
    }

    pub fn guest_path(&self) -> &str {
        self.guest_path.as_deref().unwrap_or(&self.host_path)
    }
}

/// Engine settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EngineConfig {
    /// vCPUs of the VM.
    pub cpus: u8,
    /// Guest RAM in MiB. Host memory is only used as the guest touches it, and returned through
    /// free page reporting when the guest frees it.
    pub memory_mib: u32,
    /// Size of the sparse data disk (`/var/lib/docker`) in GiB. It only grows on write.
    pub data_disk_gib: u64,
    /// Stop the VM after this many seconds with no API client connected and no container
    /// running. 0 disables the idle stop.
    pub idle_timeout_secs: u64,
    /// Host directories shared with the VM.
    pub shares: Vec<Share>,
    /// Publish container ports on all host interfaces (`0.0.0.0`) when the container asks for
    /// all interfaces. Off by default: published ports bind to 127.0.0.1 only.
    pub publish_on_all_interfaces: bool,
    /// Extra dockerd `daemon.json` settings, merged over the engine's defaults.
    pub dockerd: serde_json::Map<String, serde_json::Value>,
    /// libkrun log level (0 off … 5 trace).
    pub vmm_log_level: u32,
    /// Let the guest and containers reach the network (outbound TCP and DNS). Turn off for an
    /// offline sandbox: only the host services below stay reachable.
    pub network_egress: bool,
    /// Let containers reach services on the host's loopback through `host.docker.internal`.
    pub host_loopback_access: bool,
    /// Disk guard: below this much free space (GiB) on the disk holding the engine (and its
    /// sparse `data.img`), the user is warned.
    pub disk_warn_free_gib: u64,
    /// Disk guard: below this much free space (GiB) every container is stopped cleanly and
    /// requests that grow the data disk are refused, so a full host disk cannot corrupt
    /// volumes. 0 turns the disk guard off.
    pub disk_stop_free_gib: u64,
    /// Disk guard: free space (GiB) at which the guard leaves the critical state; default
    /// `disk_stop_free_gib + 1` (hysteresis).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub disk_resume_free_gib: Option<u64>,
    /// Restart the containers the guard stopped as soon as the disk has recovered. Off by
    /// default: `ccengine resume-disk` restarts them.
    pub disk_restart_after_recovery: bool,
}

impl Default for EngineConfig {
    fn default() -> Self {
        let cpus = std::thread::available_parallelism().map(|n| n.get()).unwrap_or(2).clamp(1, 4);
        Self {
            cpus: u8::try_from(cpus).unwrap_or(2),
            memory_mib: 4096,
            data_disk_gib: 64,
            idle_timeout_secs: 600,
            shares: default_shares(std::env::var("HOME").ok().as_deref()),
            publish_on_all_interfaces: false,
            dockerd: serde_json::Map::new(),
            vmm_log_level: 1,
            network_egress: true,
            host_loopback_access: true,
            disk_warn_free_gib: 10,
            disk_stop_free_gib: 5,
            disk_resume_free_gib: None,
            disk_restart_after_recovery: false,
        }
    }
}

/// Shares that make bind mounts work like Docker Desktop / OrbStack: the home directory and the
/// temp directories tools put test fixtures in. A home the guest needs for itself (`/root` when
/// the engine runs as root on a Linux server) is not shared: it would make the default config
/// invalid; share another directory in `shares` instead.
pub fn default_shares(home: Option<&str>) -> Vec<Share> {
    let mut shares = Vec::new();
    if let Some(home) = home.filter(|h| h.starts_with('/') && *h != "/" && !is_reserved_guest_path(h)) {
        shares.push(Share::new(home));
    }
    if cfg!(target_os = "macos") {
        shares.push(Share { aliases: vec!["/tmp".into()], ..Share::new("/private/tmp") });
        shares.push(Share { aliases: vec!["/var/folders".into()], ..Share::new("/private/var/folders") });
    } else {
        shares.push(Share::new("/tmp"));
    }
    shares
}

/// The disk guard's levels in bytes (see [`EngineConfig::disk_levels`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DiskLevels {
    pub warn: u64,
    pub stop: u64,
    pub resume: u64,
}

const GIB: u64 = 1 << 30;

impl EngineConfig {
    /// The disk guard's levels in bytes; `None` when the guard is off (`disk_stop_free_gib`
    /// 0). Always `stop <= resume` and `stop <= warn`.
    pub fn disk_levels(&self) -> Option<DiskLevels> {
        if self.disk_stop_free_gib == 0 {
            return None;
        }
        let stop = self.disk_stop_free_gib.saturating_mul(GIB);
        let warn = self.disk_warn_free_gib.saturating_mul(GIB).max(stop);
        let resume = self
            .disk_resume_free_gib
            .unwrap_or_else(|| self.disk_stop_free_gib.saturating_add(1))
            .saturating_mul(GIB)
            .max(stop);
        Some(DiskLevels { warn, stop, resume })
    }
}

/// A config problem.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConfigError(pub String);

impl std::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ConfigError {}

impl EngineConfig {
    /// Reads `path`; a missing file gives the defaults.
    pub fn load(path: &Path) -> Result<Self, ConfigError> {
        match fs::read_to_string(path) {
            Ok(text) => Self::parse(&text),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Self::default()),
            Err(e) => Err(ConfigError(format!("cannot read {}: {e}", path.display()))),
        }
    }

    /// Parses and validates JSON text.
    pub fn parse(text: &str) -> Result<Self, ConfigError> {
        let config: Self = serde_json::from_str(text).map_err(|e| ConfigError(format!("invalid config.json: {e}")))?;
        config.validate()?;
        Ok(config)
    }

    /// Writes the config as pretty JSON.
    pub fn save(&self, path: &Path) -> io::Result<()> {
        let text = serde_json::to_string_pretty(self).map_err(io::Error::other)?;
        if let Some(dir) = path.parent() {
            fs::create_dir_all(dir)?;
        }
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, text)?;
        fs::rename(tmp, path)
    }

    /// Rejects values the VM cannot boot with.
    pub fn validate(&self) -> Result<(), ConfigError> {
        if self.cpus == 0 {
            return Err(ConfigError("cpus must be at least 1".into()));
        }
        if self.memory_mib < 512 {
            return Err(ConfigError("memory_mib must be at least 512".into()));
        }
        if self.data_disk_gib < 4 {
            return Err(ConfigError("data_disk_gib must be at least 4".into()));
        }
        if self.disk_stop_free_gib > 0 {
            if self.disk_warn_free_gib < self.disk_stop_free_gib {
                return Err(ConfigError("disk_warn_free_gib must be at least disk_stop_free_gib".into()));
            }
            if self.disk_resume_free_gib.is_some_and(|r| r < self.disk_stop_free_gib) {
                return Err(ConfigError("disk_resume_free_gib must be at least disk_stop_free_gib".into()));
            }
        }
        if self.disk_warn_free_gib > 1 << 20 || self.disk_resume_free_gib.is_some_and(|r| r > 1 << 20) {
            return Err(ConfigError("disk guard levels must be at most 1048576 GiB".into()));
        }
        let mut seen: Vec<&str> = Vec::new();
        for share in &self.shares {
            for p in std::iter::once(share.host_path.as_str())
                .chain(std::iter::once(share.guest_path()))
                .chain(share.aliases.iter().map(String::as_str))
            {
                if !p.starts_with('/') || p.contains('\0') || p.contains('\n') {
                    return Err(ConfigError(format!("share path must be absolute: {p:?}")));
                }
            }
            for p in std::iter::once(share.guest_path()).chain(share.aliases.iter().map(String::as_str)) {
                if is_reserved_guest_path(p) {
                    return Err(ConfigError(format!("share cannot be mounted over the guest's {p}")));
                }
                if seen.contains(&p) {
                    return Err(ConfigError(format!("two shares use the guest path {p}")));
                }
                seen.push(p);
            }
        }
        Ok(())
    }
}

/// Guest paths a share must not hide.
fn is_reserved_guest_path(p: &str) -> bool {
    let p = p.trim_end_matches('/');
    matches!(
        p,
        "" | "/bin"
            | "/sbin"
            | "/usr"
            | "/lib"
            | "/etc"
            | "/var"
            | "/var/lib"
            | "/var/lib/docker"
            | "/var/run"
            | "/run"
            | "/proc"
            | "/sys"
            | "/dev"
            | "/data"
            | "/opt"
            | "/opt/codecraft"
            | "/root"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_valid_and_round_trip() {
        let c = EngineConfig::default();
        c.validate().unwrap();
        let text = serde_json::to_string(&c).unwrap();
        assert_eq!(EngineConfig::parse(&text).unwrap(), c);
    }

    #[test]
    fn partial_files_fill_defaults_and_ignore_unknown_fields() {
        let c = EngineConfig::parse(r#"{"cpus": 2, "future_field": true}"#).unwrap();
        assert_eq!(c.cpus, 2);
        assert_eq!(c.memory_mib, EngineConfig::default().memory_mib);
    }

    #[test]
    fn invalid_values_are_rejected() {
        assert!(EngineConfig::parse(r#"{"cpus": 0}"#).is_err());
        assert!(EngineConfig::parse(r#"{"memory_mib": 100}"#).is_err());
        assert!(EngineConfig::parse(r#"{"cpus": 300}"#).is_err()); // u8 overflow
        assert!(EngineConfig::parse(r#"{"shares": [{"host_path": "relative"}]}"#).is_err());
        assert!(EngineConfig::parse(r#"{"shares": [{"host_path": "/x", "guest_path": "/etc"}]}"#).is_err());
        assert!(
            EngineConfig::parse(
                r#"{"shares": [{"host_path": "/a", "guest_path": "/m"}, {"host_path": "/b", "guest_path": "/m"}]}"#
            )
            .is_err()
        );
        assert!(EngineConfig::parse("not json").is_err());
    }

    #[test]
    fn disk_guard_levels() {
        let c = EngineConfig::default();
        assert_eq!(c.disk_levels(), Some(DiskLevels { warn: 10 * GIB, stop: 5 * GIB, resume: 6 * GIB }));
        let c =
            EngineConfig::parse(r#"{"disk_warn_free_gib": 20, "disk_stop_free_gib": 2, "disk_resume_free_gib": 8}"#)
                .unwrap();
        assert_eq!(c.disk_levels(), Some(DiskLevels { warn: 20 * GIB, stop: 2 * GIB, resume: 8 * GIB }));
        assert_eq!(EngineConfig::parse(r#"{"disk_stop_free_gib": 0}"#).unwrap().disk_levels(), None);
        assert!(EngineConfig::parse(r#"{"disk_warn_free_gib": 3}"#).is_err(), "warn below stop");
        assert!(EngineConfig::parse(r#"{"disk_resume_free_gib": 4}"#).is_err(), "resume below stop");
        assert!(EngineConfig::parse(r#"{"disk_warn_free_gib": 18446744073709551615}"#).is_err());
        // Off: the other levels are not checked against it.
        assert!(EngineConfig::parse(r#"{"disk_stop_free_gib": 0, "disk_warn_free_gib": 0}"#).is_ok());
    }

    #[test]
    fn default_shares_use_same_paths() {
        let shares = default_shares(Some("/Users/me"));
        assert_eq!(shares.first().map(|s| s.guest_path()), Some("/Users/me"));
        assert!(default_shares(Some("/")).iter().all(|s| s.host_path != "/"));
        assert!(default_shares(None).iter().all(|s| s.host_path != "/Users/me"));
        // Running as root on Linux: /root is the guest's own; the defaults stay valid.
        for home in ["/root", "/root/", "/etc"] {
            let shares = default_shares(Some(home));
            assert!(shares.iter().all(|s| !s.host_path.starts_with(home.trim_end_matches('/'))), "{home}");
            let c = EngineConfig { shares, ..EngineConfig::default() };
            assert_eq!(c.validate(), Ok(()), "{home}");
        }
    }

    #[test]
    fn missing_file_gives_defaults_and_save_load_round_trips() {
        let dir = std::env::temp_dir().join(format!("cc-engine-config-{}", std::process::id()));
        let path = dir.join("config.json");
        assert_eq!(EngineConfig::load(&path).unwrap(), EngineConfig::default());
        let c = EngineConfig { cpus: 3, idle_timeout_secs: 0, ..EngineConfig::default() };
        c.save(&path).unwrap();
        assert_eq!(EngineConfig::load(&path).unwrap(), c);
        let _ = fs::remove_dir_all(dir);
    }
}
