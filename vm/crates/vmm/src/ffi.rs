//! The only `unsafe` code on the host side: libkrun's C API, loaded with `dlopen`.
//!
//! Every function of the C API takes plain integers and NUL-terminated strings and returns an
//! `int32_t` (negative errno on failure). This module turns them into safe methods that take
//! `&CStr`, so callers cannot pass dangling or unterminated strings. Pointers handed to libkrun
//! are only borrowed for the duration of the call: libkrun copies the strings into its context
//! (`krun_set_exec` and friends build owned `CString`s on their side).
#![allow(unsafe_code)]

use std::ffi::{CStr, c_char};
use std::path::Path;
use std::ptr;

use libloading::Library;

use crate::VmmError;

type FnVoid = unsafe extern "C" fn() -> i32;
type FnCtx = unsafe extern "C" fn(u32) -> i32;
type FnCtxU32 = unsafe extern "C" fn(u32, u32) -> i32;
type FnVmConfig = unsafe extern "C" fn(u32, u8, u32) -> i32;
type FnCtxStr = unsafe extern "C" fn(u32, *const c_char) -> i32;
type FnCtxStrStr = unsafe extern "C" fn(u32, *const c_char, *const c_char) -> i32;
type FnCtxStr3 = unsafe extern "C" fn(u32, *const c_char, *const c_char, *const c_char) -> i32;
type FnAddDisk = unsafe extern "C" fn(u32, *const c_char, *const c_char, bool) -> i32;
type FnVirtiofs3 = unsafe extern "C" fn(u32, *const c_char, *const c_char, u64, bool) -> i32;
type FnVsockPort2 = unsafe extern "C" fn(u32, u32, *const c_char, bool) -> i32;
type FnSetExec = unsafe extern "C" fn(u32, *const c_char, *const *const c_char, *const *const c_char) -> i32;
type FnSetLogLevel = unsafe extern "C" fn(u32) -> i32;
type FnHasFeature = unsafe extern "C" fn(u64) -> i32;

/// Resolved libkrun entry points. Optional ones are missing in older releases.
pub(crate) struct Krun {
    set_log_level: FnSetLogLevel,
    create_ctx: FnVoid,
    set_vm_config: FnVmConfig,
    set_root: FnCtxStr,
    set_exec: FnSetExec,
    set_workdir: FnCtxStr,
    start_enter: FnCtx,
    add_virtiofs: FnCtxStrStr,
    add_virtiofs3: Option<FnVirtiofs3>,
    add_disk: Option<FnAddDisk>,
    set_root_disk_remount: Option<FnCtxStr3>,
    add_vsock_port2: Option<FnVsockPort2>,
    disable_implicit_vsock: Option<FnCtx>,
    add_vsock: Option<FnCtxU32>,
    set_console_output: Option<FnCtxStr>,
    set_free_page_reporting: Option<FnCtxU32>,
    get_max_vcpus: Option<FnVoid>,
    has_feature: Option<FnHasFeature>,
    // Keeps the function pointers above valid. Declared last so it is dropped last.
    _krunfw: Option<Library>,
    _lib: Library,
}

fn check(what: &'static str, rc: i32) -> Result<i32, VmmError> {
    if rc < 0 { Err(VmmError::Call { what, errno: rc }) } else { Ok(rc) }
}

/// Copies a function pointer out of `lib`.
///
/// SAFETY (for callers): `T` must be the exact C signature of `name` in libkrun.h.
unsafe fn sym<T: Copy>(lib: &Library, name: &str) -> Option<T> {
    // SAFETY: the caller guarantees `T` matches the symbol's C type; the pointer stays valid
    // while `lib` is loaded, and `Krun` keeps `lib` alive as long as the pointers.
    unsafe { lib.get::<T>(name.as_bytes()).ok().map(|s| *s) }
}

impl Krun {
    /// Loads `libkrun` from `path`. When `krunfw` is given, it is loaded first: libkrun opens
    /// libkrunfw by its bare file name, and an already-loaded image with that install name
    /// satisfies the lookup without `DYLD_LIBRARY_PATH`/`LD_LIBRARY_PATH`.
    pub(crate) fn load(path: &Path, krunfw: Option<&Path>) -> Result<Self, VmmError> {
        // SAFETY: loading a library runs its initializers; libkrun and libkrunfw have no
        // initializers with preconditions on the caller.
        let krunfw_lib = match krunfw {
            Some(p) if p.exists() => Some(
                unsafe { Library::new(p) }
                    .map_err(|e| VmmError::Library(format!("cannot load {}: {e}", p.display())))?,
            ),
            _ => None,
        };
        // SAFETY: as above.
        let lib = unsafe { Library::new(path) }
            .map_err(|e| VmmError::Library(format!("cannot load {}: {e}", path.display())))?;
        let missing = |n: &str| VmmError::Library(format!("{} lacks {n}", path.display()));
        // SAFETY: every type below is the signature from libkrun.h (1.x ABI).
        unsafe {
            Ok(Self {
                set_log_level: sym(&lib, "krun_set_log_level").ok_or_else(|| missing("krun_set_log_level"))?,
                create_ctx: sym(&lib, "krun_create_ctx").ok_or_else(|| missing("krun_create_ctx"))?,
                set_vm_config: sym(&lib, "krun_set_vm_config").ok_or_else(|| missing("krun_set_vm_config"))?,
                set_root: sym(&lib, "krun_set_root").ok_or_else(|| missing("krun_set_root"))?,
                set_exec: sym(&lib, "krun_set_exec").ok_or_else(|| missing("krun_set_exec"))?,
                set_workdir: sym(&lib, "krun_set_workdir").ok_or_else(|| missing("krun_set_workdir"))?,
                start_enter: sym(&lib, "krun_start_enter").ok_or_else(|| missing("krun_start_enter"))?,
                add_virtiofs: sym(&lib, "krun_add_virtiofs").ok_or_else(|| missing("krun_add_virtiofs"))?,
                add_virtiofs3: sym(&lib, "krun_add_virtiofs3"),
                add_disk: sym(&lib, "krun_add_disk"),
                set_root_disk_remount: sym(&lib, "krun_set_root_disk_remount"),
                add_vsock_port2: sym(&lib, "krun_add_vsock_port2"),
                disable_implicit_vsock: sym(&lib, "krun_disable_implicit_vsock"),
                add_vsock: sym(&lib, "krun_add_vsock"),
                set_console_output: sym(&lib, "krun_set_console_output"),
                set_free_page_reporting: sym(&lib, "krun_set_balloon_free_page_reporting_mode"),
                get_max_vcpus: sym(&lib, "krun_get_max_vcpus"),
                has_feature: sym(&lib, "krun_has_feature"),
                _krunfw: krunfw_lib,
                _lib: lib,
            })
        }
    }

    pub(crate) fn set_log_level(&self, level: u32) -> Result<(), VmmError> {
        // SAFETY: plain integer argument.
        check("krun_set_log_level", unsafe { (self.set_log_level)(level) }).map(drop)
    }

    pub(crate) fn create_ctx(&self) -> Result<u32, VmmError> {
        // SAFETY: no arguments.
        let id = check("krun_create_ctx", unsafe { (self.create_ctx)() })?;
        u32::try_from(id).map_err(|_| VmmError::Call { what: "krun_create_ctx", errno: -22 })
    }

    pub(crate) fn set_vm_config(&self, ctx: u32, cpus: u8, ram_mib: u32) -> Result<(), VmmError> {
        // SAFETY: plain integer arguments.
        check("krun_set_vm_config", unsafe { (self.set_vm_config)(ctx, cpus, ram_mib) }).map(drop)
    }

    pub(crate) fn set_root(&self, ctx: u32, path: &CStr) -> Result<(), VmmError> {
        // SAFETY: `path` is a valid NUL-terminated string for the duration of the call.
        check("krun_set_root", unsafe { (self.set_root)(ctx, path.as_ptr()) }).map(drop)
    }

    pub(crate) fn add_disk(&self, ctx: u32, id: &CStr, path: &CStr, read_only: bool) -> Result<(), VmmError> {
        let f = self.add_disk.ok_or_else(|| VmmError::Library("libkrun built without block device support".into()))?;
        // SAFETY: valid C strings for the duration of the call.
        check("krun_add_disk", unsafe { f(ctx, id.as_ptr(), path.as_ptr(), read_only) }).map(drop)
    }

    pub(crate) fn set_root_disk_remount(&self, ctx: u32, device: &CStr, fstype: &CStr) -> Result<(), VmmError> {
        let f = self
            .set_root_disk_remount
            .ok_or_else(|| VmmError::Library("libkrun lacks krun_set_root_disk_remount (need >= 1.15)".into()))?;
        // SAFETY: valid C strings; NULL options is documented as allowed.
        check("krun_set_root_disk_remount", unsafe { f(ctx, device.as_ptr(), fstype.as_ptr(), ptr::null()) })
            .map(drop)
    }

    pub(crate) fn add_virtiofs(&self, ctx: u32, tag: &CStr, path: &CStr, read_only: bool) -> Result<(), VmmError> {
        match (self.add_virtiofs3, read_only) {
            // SAFETY: valid C strings; shm_size 0 = no DAX window.
            (Some(f), _) => check("krun_add_virtiofs3", unsafe { f(ctx, tag.as_ptr(), path.as_ptr(), 0, read_only) }),
            (None, false) => {
                // SAFETY: valid C strings.
                check("krun_add_virtiofs", unsafe { (self.add_virtiofs)(ctx, tag.as_ptr(), path.as_ptr()) })
            }
            (None, true) => Err(VmmError::Library("libkrun lacks read-only virtio-fs (krun_add_virtiofs3)".into())),
        }
        .map(drop)
    }

    pub(crate) fn add_vsock_port(&self, ctx: u32, port: u32, path: &CStr, listen: bool) -> Result<(), VmmError> {
        let f = self.add_vsock_port2.ok_or_else(|| VmmError::Library("libkrun lacks krun_add_vsock_port2".into()))?;
        // SAFETY: valid C string.
        check("krun_add_vsock_port2", unsafe { f(ctx, port, path.as_ptr(), listen) }).map(drop)
    }

    /// Replaces the implicit vsock device (which enables TSI) with one without socket hijacking.
    pub(crate) fn vsock_without_tsi(&self, ctx: u32) -> Result<(), VmmError> {
        let (Some(disable), Some(add)) = (self.disable_implicit_vsock, self.add_vsock) else {
            return Err(VmmError::Library("libkrun lacks krun_add_vsock (need >= 1.16)".into()));
        };
        // SAFETY: plain integer arguments.
        check("krun_disable_implicit_vsock", unsafe { disable(ctx) })?;
        // SAFETY: plain integer arguments; 0 = no TSI features.
        check("krun_add_vsock", unsafe { add(ctx, 0) }).map(drop)
    }

    pub(crate) fn set_exec(&self, ctx: u32, path: &CStr, args: &[&CStr], env: &[&CStr]) -> Result<(), VmmError> {
        let argv: Vec<*const c_char> = args.iter().map(|s| s.as_ptr()).chain(std::iter::once(ptr::null())).collect();
        let envp: Vec<*const c_char> = env.iter().map(|s| s.as_ptr()).chain(std::iter::once(ptr::null())).collect();
        // SAFETY: `argv`/`envp` are NULL-terminated arrays of valid C strings that outlive the
        // call; libkrun copies them.
        check("krun_set_exec", unsafe { (self.set_exec)(ctx, path.as_ptr(), argv.as_ptr(), envp.as_ptr()) })
            .map(drop)
    }

    pub(crate) fn set_workdir(&self, ctx: u32, path: &CStr) -> Result<(), VmmError> {
        // SAFETY: valid C string.
        check("krun_set_workdir", unsafe { (self.set_workdir)(ctx, path.as_ptr()) }).map(drop)
    }

    pub(crate) fn set_console_output(&self, ctx: u32, path: &CStr) -> Result<(), VmmError> {
        let f = self.set_console_output.ok_or_else(|| VmmError::Library("libkrun lacks krun_set_console_output".into()))?;
        // SAFETY: valid C string.
        check("krun_set_console_output", unsafe { f(ctx, path.as_ptr()) }).map(drop)
    }

    /// Best effort: `false` when this libkrun cannot do it.
    pub(crate) fn set_free_page_reporting_replace(&self, ctx: u32) -> bool {
        match self.set_free_page_reporting {
            // SAFETY: plain integers; 1 = KRUN_FREE_PAGE_REPORTING_MODE_REPLACE.
            Some(f) => (unsafe { f(ctx, 1) }) >= 0,
            None => false,
        }
    }

    pub(crate) fn max_vcpus(&self) -> Option<i32> {
        // SAFETY: no arguments.
        self.get_max_vcpus.map(|f| unsafe { f() })
    }

    pub(crate) fn has_feature(&self, feature: u64) -> bool {
        // SAFETY: plain integer argument; unknown features return a negative error.
        self.has_feature.is_some_and(|f| (unsafe { f(feature) }) == 1)
    }

    /// Boots the VM. Returns only on a configuration error.
    pub(crate) fn start_enter(&self, ctx: u32) -> VmmError {
        // SAFETY: `ctx` came from `create_ctx`; on success this never returns (libkrun exits
        // the process when the guest powers off).
        let rc = unsafe { (self.start_enter)(ctx) };
        VmmError::Call { what: "krun_start_enter", errno: if rc < 0 { rc } else { -5 } }
    }
}
