//! Which hosts the engine runs on, and why this one does not.
//!
//! - macOS on Apple silicon: Hypervisor.framework through libkrun.
//! - Linux (aarch64, x86_64): KVM through libkrun; the user must be able to open `/dev/kvm`
//!   read-write (usually the `kvm` group).
//! - Windows: not yet. The binaries build and say so; the plan (a WHPX/Hyper-V backend or WSL2)
//!   is in `docs/engine-design.md`, "Linux and Windows".

use std::io;
use std::path::Path;

/// What the CLI and the daemon print on a host without a backend.
pub const UNSUPPORTED: &str = "the CodeCraft engine runs on macOS (Apple silicon) and Linux (KVM) hosts; \
Windows is not supported yet (planned: a Hyper-V/WHPX backend or WSL2, see docs/engine-design.md)";

/// The KVM device on Linux.
pub const KVM_DEVICE: &str = "/dev/kvm";

/// Can this host run the engine's VM? `Err` is a message a user can act on.
pub fn check() -> Result<(), String> {
    if cfg!(target_os = "linux") {
        check_kvm(Path::new(KVM_DEVICE))
    } else if cfg!(target_os = "macos") {
        if cfg!(target_arch = "aarch64") {
            Ok(())
        } else {
            Err("the CodeCraft engine needs a Mac with Apple silicon (Intel Macs are not supported)".into())
        }
    } else {
        Err(UNSUPPORTED.into())
    }
}

/// KVM is usable when the device opens read-write (that is what the hypervisor does).
pub fn check_kvm(device: &Path) -> Result<(), String> {
    match std::fs::OpenOptions::new().read(true).write(true).open(device) {
        Ok(_) => Ok(()),
        Err(e) => Err(kvm_problem(device, &e)),
    }
}

/// The message for a KVM device that does not open.
pub fn kvm_problem(device: &Path, e: &io::Error) -> String {
    let d = device.display();
    match e.kind() {
        io::ErrorKind::NotFound => format!(
            "{d} does not exist: enable virtualization (VT-x/AMD-V, or nested virtualization in a VM) \
             and load the kvm module (`modprobe kvm_intel` / `kvm_amd`)"
        ),
        io::ErrorKind::PermissionDenied => format!(
            "cannot open {d}: permission denied; add yourself to its group (`sudo usermod -aG kvm $USER`) \
             and log in again"
        ),
        _ => format!("cannot open {d}: {e}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_or_forbidden_kvm_says_what_to_do() {
        let missing = check_kvm(Path::new("/nonexistent/kvm")).unwrap_err();
        assert!(missing.contains("does not exist") && missing.contains("modprobe"), "{missing}");
        let denied = kvm_problem(Path::new("/dev/kvm"), &io::Error::from(io::ErrorKind::PermissionDenied));
        assert!(denied.contains("usermod -aG kvm"), "{denied}");
        let other = kvm_problem(Path::new("/dev/kvm"), &io::Error::other("busy"));
        assert!(other.contains("busy"), "{other}");
    }

    #[cfg(unix)]
    #[test]
    fn a_device_that_opens_read_write_is_usable() {
        let dir = std::env::temp_dir().join(format!("cc-kvm-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let dev = dir.join("kvm");
        std::fs::write(&dev, "").unwrap();
        assert_eq!(check_kvm(&dev), Ok(()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn this_host() {
        let r = check();
        if cfg!(all(target_os = "macos", target_arch = "aarch64")) {
            assert_eq!(r, Ok(()));
        }
        if !cfg!(any(target_os = "macos", target_os = "linux")) {
            assert_eq!(r, Err(UNSUPPORTED.to_string()));
        }
    }
}
