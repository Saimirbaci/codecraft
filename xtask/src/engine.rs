//! The CodeCraft container engine (`vm/`) inside the macOS app: `bundle` builds its host programs
//! and the guest agent, and lays them out with libkrun and the CodeCraft guest kernel in
//! `Contents/Resources/engine/{bin,guest,lib}` plus `manifest.json`. The IDE's Install/Update
//! Engine copies exactly the files the manifest lists into `~/.codecraft/engine`
//! (`codecraft_containers::bundle`), never the engine's disks, config or logs.
//!
//! libkrun and libkrunfw are not built here (they need a C toolchain, a Linux sysroot and, for
//! the kernel, a running engine): `vm/scripts/build-libkrun.sh` and `vm/scripts/build-kernel.sh`
//! with `CODECRAFT_ENGINE_HOME=vm/dist` stage them in `vm/dist/lib` (or set `LIBS_ENV`). A bundle
//! refuses the stock kernel: gluetun and kind need the CodeCraft one (docs/engine-design.md,
//! "Guest kernel").
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::package::{self, Options};

/// Set to bundle without the engine.
pub const SKIP_ENV: &str = "CODECRAFT_SKIP_ENGINE";
/// Where the staged libkrun/libkrunfw are (default `vm/dist/lib`).
pub const LIBS_ENV: &str = "CODECRAFT_ENGINE_LIBS";
/// The engine's folder inside the app.
pub const BUNDLE_DIR: &str = "Contents/Resources/engine";
/// Host programs (`bin/`).
pub const HOST_BINARIES: [&str; 3] = ["ccengine", "codecraft-engined", "codecraft-vmm"];
pub const GUEST_BINARY: &str = "codecraft-guest";
/// Libraries and license texts taken from the staged `lib/` (all required).
pub const LIB_FILES: [&str; 6] = [
    "libkrun.1.dylib",
    "libkrunfw.5.dylib",
    "libkrunfw-kernel.config",
    "LICENSE-libkrun",
    "LICENSE-GPL-2.0-only",
    "LICENSE-LGPL-2.1-only",
];
/// Symlinks the engine's loader also accepts (name, target).
pub const LIB_LINKS: [(&str, &str); 2] = [("libkrun.dylib", "libkrun.1.dylib"), ("libkrunfw.dylib", "libkrunfw.5.dylib")];
/// What `codecraft-vmm` is signed with: the Hypervisor.framework entitlement.
pub const VMM_ENTITLEMENTS: &str = "vm/hvf-entitlements.plist";
/// The same plus `disable-library-validation`, for ad-hoc signing: without a Team ID the hardened
/// runtime refuses to load libkrun/libkrunfw ("different Team IDs").
pub const VMM_ENTITLEMENTS_AD_HOC: &str = "vm/hvf-entitlements-adhoc.plist";
/// The kernel config additions that make it the CodeCraft kernel.
const KERNEL_ADDITIONS: &str = "vm/scripts/kernel/libkrunfw-5.6.4-codecraft.config";

/// The guest target for this host's architecture.
pub fn guest_target() -> &'static str {
    if cfg!(target_arch = "x86_64") { "x86_64-unknown-linux-musl" } else { "aarch64-unknown-linux-musl" }
}

pub fn libs_dir(root: &Path) -> PathBuf {
    std::env::var_os(LIBS_ENV).map(PathBuf::from).unwrap_or_else(|| root.join("vm/dist/lib"))
}

/// The engine's own target directory (its own workspace and lock file).
fn target_dir(root: &Path) -> PathBuf {
    package::target_dir(root).join("engine")
}

fn cargo() -> String {
    std::env::var("CARGO").unwrap_or_else(|_| "cargo".into())
}

/// `cargo build --release` of the host programs, then of the static guest agent.
pub fn build_cmds(root: &Path) -> Vec<crate::sign::Cmd> {
    let manifest = root.join("vm/Cargo.toml");
    let base = || {
        crate::sign::Cmd::new(&cargo())
            .args(["build", "--release", "--locked", "--manifest-path"])
            .arg(&manifest)
            .arg("--target-dir")
            .arg(target_dir(root))
    };
    vec![
        base().args(["-p", "codecraft-vmm", "-p", "codecraft-engined", "-p", "ccengine"]),
        base().args(["-p", "codecraft-guest", "--target", guest_target()]),
    ]
}

/// The files that go in the bundle: (path inside `engine/`, source).
pub fn sources(root: &Path) -> Vec<(String, PathBuf)> {
    let target = target_dir(root);
    let libs = libs_dir(root);
    let mut out: Vec<(String, PathBuf)> =
        HOST_BINARIES.iter().map(|b| (format!("bin/{b}"), target.join("release").join(b))).collect();
    out.push((format!("guest/{GUEST_BINARY}"), target.join(guest_target()).join("release").join(GUEST_BINARY)));
    out.extend(LIB_FILES.iter().map(|f| (format!("lib/{f}"), libs.join(f))));
    out
}

/// Build the engine (unless `layout_only`); prints the commands in a dry run.
pub fn build(root: &Path, opts: &Options) -> Result<(), String> {
    let linker = format!("CARGO_TARGET_{}_LINKER", guest_target().to_uppercase().replace('-', "_"));
    for cmd in build_cmds(root) {
        if opts.dry_run {
            println!("$ {linker}=rust-lld CARGO_INCREMENTAL=0 {cmd}");
            continue;
        }
        println!("$ {cmd}");
        let mut command = cmd.command();
        command.current_dir(root).env("CARGO_INCREMENTAL", "0");
        if std::env::var_os(&linker).is_none() {
            command.env(&linker, "rust-lld");
        }
        let status = command.status().map_err(|e| format!("{cmd}: {e}"))?;
        if !status.success() {
            return Err(format!("{cmd} failed ({status}); set {SKIP_ENV}=1 to bundle without the container engine"));
        }
    }
    Ok(())
}

#[derive(Serialize)]
struct ManifestFile {
    path: String,
    size: u64,
    sha256: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    executable: bool,
}

#[derive(Serialize)]
struct ManifestLink {
    path: String,
    target: String,
}

/// `engine/manifest.json`: what Install/Update Engine copies, and the id it compares.
#[derive(Serialize)]
struct Manifest {
    /// The engine's version (`vm/` workspace) and the app's.
    engine_version: String,
    app_version: String,
    /// Hash over every file's path and SHA-256: a different id means an update.
    id: String,
    kernel: &'static str,
    files: Vec<ManifestFile>,
    links: Vec<ManifestLink>,
}

fn engine_version(root: &Path) -> String {
    let text = std::fs::read_to_string(root.join("vm/Cargo.toml")).unwrap_or_default();
    text.lines()
        .skip_while(|l| l.trim() != "[workspace.package]")
        .find_map(|l| l.trim().strip_prefix("version = ").map(|v| v.trim_matches('"').to_string()))
        .unwrap_or_else(|| "0.0.0".into())
}

/// The kernel library must be the CodeCraft build: its config holds our additions.
pub fn check_kernel(root: &Path, libs: &Path) -> Result<(), String> {
    let config = libs.join("libkrunfw-kernel.config");
    let have = std::fs::read_to_string(&config).map_err(|_| {
        format!(
            "{} is missing: the bundle needs the CodeCraft guest kernel (gluetun, kind). Stage it with \
             `CODECRAFT_ENGINE_HOME=vm/dist vm/scripts/build-libkrun.sh` and `vm/scripts/build-kernel.sh`, \
             or set {SKIP_ENV}=1",
            config.display()
        )
    })?;
    let additions = std::fs::read_to_string(root.join(KERNEL_ADDITIONS)).map_err(|e| format!("{KERNEL_ADDITIONS}: {e}"))?;
    let missing: Vec<&str> = additions
        .lines()
        .map(str::trim)
        .filter(|l| l.starts_with("CONFIG_") && l.ends_with("=y"))
        .filter(|want| !have.lines().any(|l| l.trim() == *want))
        .collect();
    if missing.is_empty() {
        Ok(())
    } else {
        Err(format!("{}: not the CodeCraft kernel (missing {})", libs.join("libkrunfw.5.dylib").display(), missing.join(", ")))
    }
}

const SOURCES_MD: &str = "# CodeCraft container engine: components and sources\n\n\
The engine's own programs (`bin/`, `guest/`) are MIT licensed: https://github.com/Saimirbaci/codecraft (`vm/`).\n\n\
- `lib/libkrun.1.dylib`: libkrun 1.19.8 (Apache-2.0, `LICENSE-libkrun`), built from\n  \
https://github.com/containers/libkrun/tree/v1.19.8 with the patches in `vm/scripts/patches/`.\n\
- `lib/libkrunfw.5.dylib`: libkrunfw 5.6.4 (library LGPL-2.1-only, `LICENSE-LGPL-2.1-only`) holding a\n  \
Linux 6.12.115 kernel (GPL-2.0-only, `LICENSE-GPL-2.0-only`). Kernel source: the libkrun tree\n  \
https://github.com/libkrun/linux/archive/refs/tags/v5.6.4-6.12.115.tar.gz, unmodified; libkrunfw\n  \
source: https://github.com/containers/libkrunfw/archive/refs/tags/v5.6.4.tar.gz. Configuration:\n  \
`lib/libkrunfw-kernel.config` (the full `.config` used), built by `vm/scripts/build-kernel.sh`.\n  \
On request we provide the complete corresponding source (GPL-2.0 section 3); see the release\n  \
assets or open an issue on the repository.\n";

/// Lay out `<app>/Contents/Resources/engine/` from the builds and the staged libraries. With a
/// `signer` (macOS), the Mach-O files are signed here, `codecraft-vmm` with the hypervisor
/// entitlement, before the manifest records their sizes and hashes: the app's inside-out signing
/// leaves this folder alone (`sign::nested_code`), so the manifest stays true, and the app's seal
/// still covers every file.
pub fn install_into(root: &Path, app: &Path, signer: Option<(&crate::sign::Runner, &crate::sign::Signer)>) -> Result<PathBuf, String> {
    let libs = libs_dir(root);
    check_kernel(root, &libs)?;
    let dir = app.join(BUNDLE_DIR);
    if dir.exists() {
        std::fs::remove_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let mut files = Vec::new();
    for (rel, src) in sources(root) {
        let dest = dir.join(&rel);
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("{}: {e}", parent.display()))?;
        }
        std::fs::copy(&src, &dest).map_err(|e| format!("{} -> {}: {e}", src.display(), dest.display()))?;
        let executable = !rel.ends_with(".config") && !rel.contains("LICENSE");
        if executable {
            package::make_executable(&dest)?;
        }
        if let Some((runner, signer)) = signer
            && crate::sign::is_mach_o(&dest)
        {
            let file = if signer.is_ad_hoc() { VMM_ENTITLEMENTS_AD_HOC } else { VMM_ENTITLEMENTS };
            let entitlements = rel.ends_with("/codecraft-vmm").then(|| root.join(file));
            runner.run(&signer.sign_code(&dest, entitlements.as_deref()))?;
        }
        let size = std::fs::metadata(&dest).map_err(|e| format!("{}: {e}", dest.display()))?.len();
        let sha256 = codecraft_update::sha256_file(&dest).map_err(|e| format!("{}: {e}", dest.display()))?;
        files.push(ManifestFile { path: rel, size, sha256, executable });
    }
    // The links are only listed: Install creates them in the engine's home. The app itself holds
    // no links (self-update payloads must be plain files and folders).
    let links: Vec<ManifestLink> =
        LIB_LINKS.iter().map(|(name, target)| ManifestLink { path: format!("lib/{name}"), target: (*target).into() }).collect();
    std::fs::write(dir.join("SOURCES.md"), SOURCES_MD).map_err(|e| format!("SOURCES.md: {e}"))?;
    let id_input: String = files.iter().map(|f| format!("{} {}\n", f.path, f.sha256)).collect();
    let id_file = dir.join(".id-input");
    std::fs::write(&id_file, id_input).map_err(|e| format!("{}: {e}", id_file.display()))?;
    let id = codecraft_update::sha256_file(&id_file).map_err(|e| format!("{}: {e}", id_file.display()))?;
    std::fs::remove_file(&id_file).map_err(|e| format!("{}: {e}", id_file.display()))?;
    let manifest = Manifest {
        engine_version: engine_version(root),
        app_version: package::version().to_string(),
        id,
        kernel: "codecraft",
        files,
        links,
    };
    let json = serde_json::to_string_pretty(&manifest).map_err(|e| e.to_string())?;
    std::fs::write(dir.join("manifest.json"), json).map_err(|e| format!("manifest.json: {e}"))?;
    Ok(dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fake_root(dir: &Path, kernel_config: &str) -> PathBuf {
        let root = dir.join("repo");
        std::fs::create_dir_all(root.join("vm/scripts/kernel")).unwrap();
        std::fs::write(root.join("vm/Cargo.toml"), "[workspace]\n[workspace.package]\nversion = \"0.2.0\"\n").unwrap();
        std::fs::write(root.join(KERNEL_ADDITIONS), "# ours\nCONFIG_WIREGUARD=y\nCONFIG_IP_MULTIPLE_TABLES=y\n").unwrap();
        for (rel, src) in sources(&root) {
            std::fs::create_dir_all(src.parent().unwrap()).unwrap();
            std::fs::write(&src, format!("contents of {rel}")).unwrap();
        }
        std::fs::write(libs_dir(&root).join("libkrunfw-kernel.config"), kernel_config).unwrap();
        root
    }

    #[test]
    fn the_bundle_holds_the_engine_its_kernel_and_a_manifest() {
        if std::env::var_os(LIBS_ENV).is_some() {
            return; // the test lays out its own vm/dist
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fake_root(dir.path(), "CONFIG_X=y\nCONFIG_WIREGUARD=y\nCONFIG_IP_MULTIPLE_TABLES=y\n");
        let app = dir.path().join("CodeCraft.app");
        let engine = install_into(&root, &app, None).unwrap();
        assert_eq!(engine, app.join(BUNDLE_DIR));
        for f in ["bin/ccengine", "bin/codecraft-engined", "bin/codecraft-vmm", "guest/codecraft-guest", "lib/libkrunfw.5.dylib", "SOURCES.md"] {
            assert!(engine.join(f).is_file(), "{f}");
        }
        // No links in the app (update payloads refuse them); the manifest lists them for Install.
        let mut stack = vec![engine.clone()];
        while let Some(d) = stack.pop() {
            for e in std::fs::read_dir(&d).unwrap().flatten() {
                let ft = std::fs::symlink_metadata(e.path()).unwrap().file_type();
                assert!(!ft.is_symlink(), "{} is a link", e.path().display());
                if ft.is_dir() {
                    stack.push(e.path());
                }
            }
        }
        let m: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(engine.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(m["engine_version"], "0.2.0");
        assert_eq!(m["kernel"], "codecraft");
        assert_eq!(m["files"].as_array().unwrap().len(), HOST_BINARIES.len() + 1 + LIB_FILES.len());
        assert_eq!(m["id"].as_str().unwrap().len(), 64);
        assert_eq!(m["links"][0], serde_json::json!({ "path": "lib/libkrun.dylib", "target": "libkrun.1.dylib" }));
        let vmm = m["files"].as_array().unwrap().iter().find(|f| f["path"] == "bin/codecraft-vmm").unwrap();
        assert_eq!(vmm["executable"], true);
        assert_eq!(vmm["sha256"].as_str().unwrap(), codecraft_update::sha256_file(&engine.join("bin/codecraft-vmm")).unwrap());
        // Same inputs, same id; a changed file, a new id.
        let first = m["id"].clone();
        install_into(&root, &app, None).unwrap();
        let again: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(engine.join("manifest.json")).unwrap()).unwrap();
        assert_eq!(again["id"], first);
        std::fs::write(target_dir(&root).join("release/ccengine"), "new").unwrap();
        install_into(&root, &app, None).unwrap();
        let changed: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(engine.join("manifest.json")).unwrap()).unwrap();
        assert_ne!(changed["id"], first);
    }

    #[test]
    fn the_stock_kernel_is_refused() {
        if std::env::var_os(LIBS_ENV).is_some() {
            return;
        }
        let dir = tempfile::tempdir().unwrap();
        let root = fake_root(dir.path(), "CONFIG_X=y\nCONFIG_WIREGUARD=y\n");
        let err = install_into(&root, &dir.path().join("CodeCraft.app"), None).unwrap_err();
        assert!(err.contains("CONFIG_IP_MULTIPLE_TABLES"), "{err}");
        std::fs::remove_file(libs_dir(&root).join("libkrunfw-kernel.config")).unwrap();
        let err = check_kernel(&root, &libs_dir(&root)).unwrap_err();
        assert!(err.contains("build-kernel.sh"), "{err}");
    }

    #[test]
    fn both_vmm_entitlement_files_grant_the_hypervisor() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let release = std::fs::read_to_string(root.join(VMM_ENTITLEMENTS)).unwrap();
        let ad_hoc = std::fs::read_to_string(root.join(VMM_ENTITLEMENTS_AD_HOC)).unwrap();
        assert!(release.contains("com.apple.security.hypervisor") && !release.contains("disable-library-validation"));
        assert!(ad_hoc.contains("com.apple.security.hypervisor") && ad_hoc.contains("disable-library-validation"));
    }

    #[test]
    fn builds_are_release_locked_with_a_static_guest() {
        let cmds: Vec<String> = build_cmds(Path::new("/r")).iter().map(|c| c.to_string()).collect();
        assert!(cmds[0].contains("-p codecraft-vmm -p codecraft-engined -p ccengine") && cmds[0].contains("--locked"), "{}", cmds[0]);
        assert!(cmds[1].contains(&format!("-p codecraft-guest --target {}", guest_target())), "{}", cmds[1]);
    }
}
