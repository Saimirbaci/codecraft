//! `codecraft-vmm`: boots one VM and becomes it.
//!
//! ```text
//! codecraft-vmm --spec run/vm.json [--lib-dir DIR]   boot (exits with the guest's exit code)
//! codecraft-vmm --check [--lib-dir DIR]             print a JSON HostReport
//! ```
//!
//! On macOS this binary must be signed with the `com.apple.security.hypervisor` entitlement
//! (`codesign --entitlements vm/hvf-entitlements.plist -s - codecraft-vmm`).

use std::path::PathBuf;
use std::process::ExitCode;

use codecraft_vmm::{VmSpec, default_backend};

fn main() -> ExitCode {
    let mut spec_path: Option<PathBuf> = None;
    let mut lib_dir: Option<PathBuf> = None;
    let mut check = false;
    let mut args = std::env::args().skip(1);
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--spec" => spec_path = args.next().map(PathBuf::from),
            "--lib-dir" => lib_dir = args.next().map(PathBuf::from),
            "--check" => check = true,
            "--version" => {
                println!("codecraft-vmm {}", env!("CARGO_PKG_VERSION"));
                return ExitCode::SUCCESS;
            }
            other => {
                eprintln!("codecraft-vmm: unknown argument {other:?}");
                return ExitCode::from(2);
            }
        }
    }
    let backend = match default_backend(lib_dir.as_deref()) {
        Ok(b) => b,
        Err(e) => {
            eprintln!("codecraft-vmm: {e}");
            return ExitCode::from(3);
        }
    };
    if check {
        match serde_json::to_string_pretty(&backend.report()) {
            Ok(s) => println!("{s}"),
            Err(e) => eprintln!("codecraft-vmm: {e}"),
        }
        return ExitCode::SUCCESS;
    }
    let Some(spec_path) = spec_path else {
        eprintln!("usage: codecraft-vmm --spec FILE [--lib-dir DIR] | --check [--lib-dir DIR]");
        return ExitCode::from(2);
    };
    let spec: VmSpec = match std::fs::read_to_string(&spec_path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(s) => s,
        Err(e) => {
            eprintln!("codecraft-vmm: cannot read {}: {e}", spec_path.display());
            return ExitCode::from(2);
        }
    };
    match backend.run(&spec) {
        Ok(never) => match never {},
        Err(e) => {
            eprintln!("codecraft-vmm: {e}");
            ExitCode::from(4)
        }
    }
}
