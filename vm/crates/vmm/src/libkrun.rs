//! The libkrun backend: Hypervisor.framework on macOS (Apple silicon), KVM on Linux.
//!
//! libkrun (Apache-2.0) is a library VMM. Its guest kernel comes from libkrunfw (kernel GPL-2.0,
//! library LGPL-2.1), which libkrun opens by file name at context creation. Both live in the
//! engine's `lib/` directory; see `docs/engine-design.md` for licensing.

use std::ffi::CString;
use std::path::{Path, PathBuf};

use crate::ffi::Krun;
use crate::{HostReport, Hypervisor, Network, Root, VmSpec, VmmError};

#[cfg(target_os = "macos")]
const LIBKRUN: &str = "libkrun.1.dylib";
#[cfg(not(target_os = "macos"))]
const LIBKRUN: &str = "libkrun.so.1";
#[cfg(target_os = "macos")]
const LIBKRUNFW: &str = "libkrunfw.5.dylib";
#[cfg(not(target_os = "macos"))]
const LIBKRUNFW: &str = "libkrunfw.so.5";

/// `KRUN_FEATURE_BLK` from libkrun.h.
const FEATURE_BLK: u64 = 1;

/// A loaded libkrun.
pub struct Libkrun {
    krun: Krun,
    library: PathBuf,
}

fn cstr(what: &str, s: &str) -> Result<CString, VmmError> {
    CString::new(s).map_err(|_| VmmError::InvalidSpec(format!("{what} contains NUL")))
}

fn cpath(what: &str, p: &Path) -> Result<CString, VmmError> {
    let s = p.to_str().ok_or_else(|| VmmError::InvalidSpec(format!("{what} is not UTF-8: {}", p.display())))?;
    cstr(what, s)
}

impl Libkrun {
    /// The library file names for this platform: (libkrun, libkrunfw).
    pub fn library_names() -> (&'static str, &'static str) {
        (LIBKRUN, LIBKRUNFW)
    }

    /// Loads libkrun from `lib_dir`, or from the system search path.
    pub fn load(lib_dir: Option<&Path>) -> Result<Self, VmmError> {
        // A fully static binary (musl's default, e.g. built on Alpine) cannot dlopen anything.
        if cfg!(all(target_env = "musl", target_feature = "crt-static")) {
            return Err(VmmError::Unsupported(
                "codecraft-vmm was linked statically (musl) and cannot load libkrun; rebuild it with \
                 RUSTFLAGS=\"-C target-feature=-crt-static\" (vm/scripts/install.sh does this on musl hosts)"
                    .into(),
            ));
        }
        let (library, krunfw) = match lib_dir {
            Some(dir) => (dir.join(LIBKRUN), Some(dir.join(LIBKRUNFW))),
            None => (PathBuf::from(LIBKRUN), None),
        };
        let krun = Krun::load(&library, krunfw.as_deref())?;
        Ok(Self { krun, library })
    }

    fn configure(&self, spec: &VmSpec) -> Result<u32, VmmError> {
        let k = &self.krun;
        k.set_log_level(spec.log_level.min(5))?;
        let ctx = k.create_ctx()?;
        k.set_vm_config(ctx, spec.cpus, spec.memory_mib)?;

        // Disks first: they appear as /dev/vda, /dev/vdb, … in this order.
        for d in &spec.disks {
            k.add_disk(ctx, &cstr("disk id", &d.id)?, &cpath("disk path", &d.path)?, d.read_only)?;
        }
        match &spec.root {
            Root::Dir { path } => k.set_root(ctx, &cpath("root", path)?)?,
            Root::Disk { device, fstype } => {
                k.set_root_disk_remount(ctx, &cstr("root device", device)?, &cstr("fstype", fstype)?)?
            }
        }
        for s in &spec.shares {
            k.add_virtiofs(ctx, &cstr("share tag", &s.tag)?, &cpath("share path", &s.path)?, s.read_only)?;
        }
        if spec.network == Network::VsockOnly {
            k.vsock_without_tsi(ctx)?;
        }
        for v in &spec.vsock_ports {
            k.add_vsock_port(ctx, v.port, &cpath("vsock socket", &v.path)?, v.listen)?;
        }
        if let Some(log) = &spec.console_log {
            k.set_console_output(ctx, &cpath("console log", log)?)?;
        }
        if spec.free_page_reporting {
            // Best effort: older libkrun or non-macOS hosts use the default mode.
            let _ = k.set_free_page_reporting_replace(ctx);
        }
        if let Some(dir) = &spec.exec.workdir {
            k.set_workdir(ctx, &cstr("workdir", dir)?)?;
        }
        let path = cstr("exec path", &spec.exec.path)?;
        let args: Vec<CString> = spec.exec.args.iter().map(|a| cstr("exec arg", a)).collect::<Result<_, _>>()?;
        let env: Vec<CString> = spec.exec.env.iter().map(|e| cstr("exec env", e)).collect::<Result<_, _>>()?;
        let args_ref: Vec<&std::ffi::CStr> = args.iter().map(CString::as_c_str).collect();
        let env_ref: Vec<&std::ffi::CStr> = env.iter().map(CString::as_c_str).collect();
        k.set_exec(ctx, &path, &args_ref, &env_ref)?;
        Ok(ctx)
    }
}

impl Hypervisor for Libkrun {
    fn name(&self) -> &'static str {
        if cfg!(target_os = "macos") { "libkrun (Hypervisor.framework)" } else { "libkrun (KVM)" }
    }

    fn run(&self, spec: &VmSpec) -> Result<std::convert::Infallible, VmmError> {
        spec.validate()?;
        let ctx = self.configure(spec)?;
        Err(self.krun.start_enter(ctx))
    }

    fn report(&self) -> HostReport {
        let mut problems = Vec::new();
        let block_devices = self.krun.has_feature(FEATURE_BLK);
        if !block_devices {
            problems.push("libkrun was built without block device support (build with BLK=1)".to_string());
        }
        if cfg!(target_os = "linux") && !Path::new("/dev/kvm").exists() {
            problems.push("/dev/kvm is missing: enable KVM and add your user to the kvm group".to_string());
        }
        HostReport {
            backend: self.name().to_string(),
            library: Some(self.library.clone()),
            max_vcpus: self.krun.max_vcpus(),
            block_devices,
            problems,
        }
    }
}
