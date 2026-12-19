//! Loads the installed libkrun (no VM is booted: that needs a binary signed with the hypervisor
//! entitlement, see the CLI's e2e test). Skips when libkrun is not installed.

use std::path::PathBuf;

use codecraft_vmm::libkrun::Libkrun;
use codecraft_vmm::{VmmError, default_backend};

fn lib_dir() -> Option<PathBuf> {
    let dir = match std::env::var_os("CODECRAFT_ENGINE_HOME") {
        Some(h) => PathBuf::from(h).join("lib"),
        None => PathBuf::from(std::env::var_os("HOME")?).join(".codecraft/engine/lib"),
    };
    dir.join(Libkrun::library_names().0).exists().then_some(dir)
}

#[test]
fn installed_libkrun_loads_and_reports() {
    let Some(dir) = lib_dir() else {
        eprintln!("skipping: libkrun is not installed");
        return;
    };
    let backend = default_backend(Some(&dir)).unwrap();
    let report = backend.report();
    assert!(report.block_devices, "libkrun must be built with block device support: {report:?}");
    assert!(report.max_vcpus.unwrap_or(0) > 0);
}

#[test]
fn missing_library_is_an_error_not_a_crash() {
    let err = match Libkrun::load(Some(std::path::Path::new("/nonexistent/codecraft"))) {
        Ok(_) => panic!("loading from a missing directory must fail"),
        Err(e) => e,
    };
    if cfg!(all(target_env = "musl", target_feature = "crt-static")) {
        // A static binary cannot load any library and says so before trying.
        assert!(matches!(err, VmmError::Unsupported(_)), "{err}");
    } else {
        assert!(matches!(err, VmmError::Library(_)), "{err}");
    }
}
