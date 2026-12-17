//! The hypervisor layer of the CodeCraft container engine.
//!
//! A [`VmSpec`] describes one VM (vCPUs, RAM, root, disks, virtio-fs shares, vsock ports, console,
//! workload). A [`Hypervisor`] backend boots it. The process that calls [`Hypervisor::run`] *becomes*
//! the VM: on success it never returns and the process exits with the guest's exit code when the
//! guest powers off. That is why the daemon runs the VM in a separate `codecraft-vmm` process.
//!
//! Backends:
//! - [`libkrun`](crate::libkrun) (macOS: Hypervisor.framework; Linux: KVM), loaded at run time
//!   with `dlopen`, so building the engine does not need libkrun installed.
//! - Windows (WHPX / Hyper-V) is not implemented yet; [`default_backend`] reports it as
//!   unsupported. A new backend implements [`Hypervisor`] and maps the same [`VmSpec`].

mod ffi;
pub mod libkrun;

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The VM's root filesystem.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Root {
    /// A host directory, shared with virtio-fs (used to provision the system disk).
    Dir { path: PathBuf },
    /// A block device of the guest (one of [`VmSpec::disks`], e.g. `/dev/vda`).
    Disk { device: String, fstype: String },
}

/// A raw disk image attached as virtio-blk (`/dev/vda`, `/dev/vdb`, … in order).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Disk {
    pub id: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// A host directory shared with virtio-fs under `tag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FsShare {
    pub tag: String,
    pub path: PathBuf,
    #[serde(default)]
    pub read_only: bool,
}

/// A vsock port bridged to a host unix socket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VsockPort {
    pub port: u32,
    pub path: PathBuf,
    /// `true`: the guest listens and the host connects to `path` (the VMM creates the socket).
    /// `false`: the guest connects and the host must be listening on `path`.
    pub listen: bool,
}

/// Guest networking.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Network {
    /// libkrun's transparent socket impersonation: guest sockets become host sockets. Simple and
    /// fine for a single workload (provisioning), wrong for container networking (it hijacks
    /// sockets inside container network namespaces too).
    Tsi,
    /// vsock only; the guest agent provides egress through the host daemon.
    VsockOnly,
}

/// The workload: the first process of the guest (after the VMM's init).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Exec {
    pub path: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default)]
    pub env: Vec<String>,
    #[serde(default)]
    pub workdir: Option<String>,
}

/// Everything needed to boot one VM.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VmSpec {
    pub cpus: u8,
    pub memory_mib: u32,
    pub root: Root,
    #[serde(default)]
    pub disks: Vec<Disk>,
    #[serde(default)]
    pub shares: Vec<FsShare>,
    #[serde(default)]
    pub vsock_ports: Vec<VsockPort>,
    pub network: Network,
    pub exec: Exec,
    /// Where the guest console goes (stdin is ignored). `None`: the VMM's stdout.
    #[serde(default)]
    pub console_log: Option<PathBuf>,
    /// Return memory the guest frees to the host (virtio-balloon free page reporting).
    #[serde(default)]
    pub free_page_reporting: bool,
    /// VMM log level (0 off … 5 trace).
    #[serde(default)]
    pub log_level: u32,
}

/// A hypervisor error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmmError {
    /// The spec cannot describe a bootable VM.
    InvalidSpec(String),
    /// The hypervisor library could not be loaded or lacks a required symbol.
    Library(String),
    /// A configuration call failed (`what`, negative errno).
    Call { what: &'static str, errno: i32 },
    /// This platform has no backend yet.
    Unsupported(String),
}

impl fmt::Display for VmmError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidSpec(m) => write!(f, "invalid VM spec: {m}"),
            Self::Library(m) => write!(f, "hypervisor library: {m}"),
            Self::Call { what, errno } => {
                write!(f, "{what} failed: {}", std::io::Error::from_raw_os_error(errno.saturating_abs()))
            }
            Self::Unsupported(m) => write!(f, "unsupported: {m}"),
        }
    }
}

impl std::error::Error for VmmError {}

impl VmSpec {
    /// Checks the spec before any hypervisor call.
    pub fn validate(&self) -> Result<(), VmmError> {
        let bad = |m: String| Err(VmmError::InvalidSpec(m));
        if self.cpus == 0 {
            return bad("cpus must be at least 1".into());
        }
        if self.memory_mib < 128 {
            return bad("memory_mib must be at least 128".into());
        }
        if !self.exec.path.starts_with('/') {
            return bad(format!("exec path must be absolute: {}", self.exec.path));
        }
        for s in self.exec.args.iter().chain(&self.exec.env).chain(std::iter::once(&self.exec.path)) {
            if s.contains('\0') {
                return bad("exec strings must not contain NUL".into());
            }
        }
        match &self.root {
            Root::Dir { path } => {
                if !path.is_absolute() {
                    return bad(format!("root dir must be absolute: {}", path.display()));
                }
            }
            Root::Disk { device, .. } => {
                if !device.starts_with("/dev/") {
                    return bad(format!("root device must be a /dev path: {device}"));
                }
                if self.disks.is_empty() {
                    return bad("a disk root needs at least one disk".into());
                }
            }
        }
        let mut ids: Vec<&str> = Vec::new();
        for d in &self.disks {
            if d.id.is_empty() || ids.contains(&d.id.as_str()) {
                return bad(format!("disk ids must be unique and non-empty: {:?}", d.id));
            }
            ids.push(&d.id);
            if !d.path.is_absolute() {
                return bad(format!("disk path must be absolute: {}", d.path.display()));
            }
        }
        let mut tags: Vec<&str> = Vec::new();
        for s in &self.shares {
            if s.tag.is_empty() || s.tag.len() > 36 || tags.contains(&s.tag.as_str()) {
                return bad(format!("share tags must be unique, 1-36 bytes: {:?}", s.tag));
            }
            tags.push(&s.tag);
            if !s.path.is_absolute() {
                return bad(format!("share path must be absolute: {}", s.path.display()));
            }
        }
        let mut ports: Vec<u32> = Vec::new();
        for v in &self.vsock_ports {
            if ports.contains(&v.port) {
                return bad(format!("vsock port {} listed twice", v.port));
            }
            ports.push(v.port);
            if v.path.as_os_str().len() >= 104 {
                return bad(format!("unix socket path too long: {}", v.path.display()));
            }
        }
        Ok(())
    }
}

/// A host capability report (for `ccengine doctor`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostReport {
    pub backend: String,
    pub library: Option<PathBuf>,
    pub max_vcpus: Option<i32>,
    pub block_devices: bool,
    pub problems: Vec<String>,
}

/// A way to boot a [`VmSpec`].
pub trait Hypervisor {
    fn name(&self) -> &'static str;

    /// Boots the VM. On success this does not return: the calling process becomes the VM and
    /// exits with the guest's exit code. Only configuration errors come back.
    fn run(&self, spec: &VmSpec) -> Result<std::convert::Infallible, VmmError>;

    /// What this host supports.
    fn report(&self) -> HostReport;
}

/// The backend for this platform. `lib_dir` is where the hypervisor libraries live (e.g.
/// `~/.codecraft/engine/lib`); `None` searches the system paths.
pub fn default_backend(lib_dir: Option<&Path>) -> Result<Box<dyn Hypervisor>, VmmError> {
    if cfg!(any(target_os = "macos", target_os = "linux")) {
        Ok(Box::new(libkrun::Libkrun::load(lib_dir)?))
    } else {
        Err(VmmError::Unsupported(
            "this platform has no hypervisor backend yet (Windows: WHPX/Hyper-V backend planned)".into(),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    pub(crate) fn sample() -> VmSpec {
        VmSpec {
            cpus: 2,
            memory_mib: 1024,
            root: Root::Disk { device: "/dev/vda".into(), fstype: "ext4".into() },
            disks: vec![
                Disk { id: "system".into(), path: "/e/vm/system.img".into(), read_only: false },
                Disk { id: "data".into(), path: "/e/vm/data.img".into(), read_only: false },
            ],
            shares: vec![FsShare { tag: "home".into(), path: "/Users/me".into(), read_only: false }],
            vsock_ports: vec![VsockPort { port: 1024, path: "/e/run/agent.sock".into(), listen: true }],
            network: Network::VsockOnly,
            exec: Exec { path: "/sbin/codecraft-boot".into(), args: vec![], env: vec!["A=b".into()], workdir: None },
            console_log: Some("/e/logs/console.log".into()),
            free_page_reporting: true,
            log_level: 1,
        }
    }

    #[test]
    fn sample_is_valid_and_round_trips() {
        let s = sample();
        s.validate().unwrap();
        let back: VmSpec = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back, s);
    }

    #[test]
    fn invalid_specs_are_rejected() {
        let cases: Vec<fn(&mut VmSpec)> = vec![
            |s| s.cpus = 0,
            |s| s.memory_mib = 64,
            |s| s.exec.path = "relative".into(),
            |s| s.exec.args.push("a\0b".into()),
            |s| s.root = Root::Dir { path: "rel".into() },
            |s| s.root = Root::Disk { device: "vda".into(), fstype: "ext4".into() },
            |s| s.disks.clear(),
            |s| s.disks.push(Disk { id: "data".into(), path: "/x".into(), read_only: false }),
            |s| s.disks[0].path = "rel.img".into(),
            |s| s.shares.push(FsShare { tag: "home".into(), path: "/y".into(), read_only: true }),
            |s| s.shares[0].tag = "x".repeat(40),
            |s| s.vsock_ports.push(VsockPort { port: 1024, path: "/z".into(), listen: false }),
            |s| s.vsock_ports[0].path = PathBuf::from(format!("/{}", "p".repeat(120))),
        ];
        for (i, mutate) in cases.into_iter().enumerate() {
            let mut s = sample();
            mutate(&mut s);
            assert!(s.validate().is_err(), "case {i} should be rejected");
        }
    }

    #[test]
    fn errors_display() {
        let e = VmmError::Call { what: "krun_set_root", errno: -22 };
        assert!(e.to_string().starts_with("krun_set_root failed"));
    }
}
