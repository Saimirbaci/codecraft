//! `cargo xtask server`: the static Linux builds of `codecraft-server` (musl, linked with the
//! toolchain's `rust-lld`, so no cross compiler is needed) that the app installs on SSH hosts for
//! Remote Development, like VS Code's and Zed's remote servers. `bundle` puts them in the app's
//! `Contents/Resources/server/codecraft-server-<arch>-linux`, where the engine looks for them.
use std::path::{Path, PathBuf};

use crate::package::{self, Options};

/// (architecture as `uname -m` names it, Rust target).
pub const TARGETS: [(&str, &str); 2] =
    [("aarch64", "aarch64-unknown-linux-musl"), ("x86_64", "x86_64-unknown-linux-musl")];

/// Set to skip the server builds (a bundle without Remote Development server mode).
pub const SKIP_ENV: &str = "CODECRAFT_SKIP_SERVER";

fn linker_env(target: &str) -> String {
    format!("CARGO_TARGET_{}_LINKER", target.to_uppercase().replace('-', "_"))
}

/// `cargo build --release -p codecraft-server --target <target>` with `rust-lld` as the linker.
pub fn build_cmd(target: &str, locked: bool) -> crate::sign::Cmd {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    let mut cmd = crate::sign::Cmd::new(&cargo).args(["build", "--release", "-p", "codecraft-server", "--target", target]);
    if locked {
        cmd = cmd.arg("--locked");
    }
    cmd
}

/// Build both targets; returns (arch, binary).
pub fn build(root: &Path, opts: &Options) -> Result<Vec<(&'static str, PathBuf)>, String> {
    let target_dir = package::target_dir(root);
    let mut out = Vec::new();
    for (arch, target) in TARGETS {
        let cmd = build_cmd(target, opts.version_payload.is_some());
        let linker = linker_env(target);
        if opts.dry_run {
            println!("$ {linker}=rust-lld {cmd}");
        } else {
            println!("$ {cmd}");
            let mut command = cmd.command();
            command.current_dir(root);
            if std::env::var_os(&linker).is_none() {
                command.env(&linker, "rust-lld");
            }
            let status = command.status().map_err(|e| format!("{cmd}: {e}"))?;
            if !status.success() {
                return Err(format!(
                    "{cmd} failed ({status}); install the target with `rustup target add {target}`, or set {SKIP_ENV}=1 to bundle without the server"
                ));
            }
        }
        out.push((arch, target_dir.join(target).join("release").join("codecraft-server")));
    }
    Ok(out)
}

/// Copy the builds into `<app>/Contents/Resources/server/`.
pub fn install_into(app: &Path, builds: &[(&str, PathBuf)]) -> Result<(), String> {
    let dir = app.join("Contents/Resources/server");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    for (arch, binary) in builds {
        let dest = dir.join(format!("codecraft-server-{arch}-linux"));
        std::fs::copy(binary, &dest).map_err(|e| format!("{} -> {}: {e}", binary.display(), dest.display()))?;
        package::make_executable(&dest)?;
    }
    Ok(())
}

/// `cargo xtask server`: build and print where the binaries are.
pub fn run(root: &Path, opts: &Options) -> Result<(), String> {
    for (arch, path) in build(root, opts)? {
        println!("{arch}: {}", path.display());
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builds_are_static_musl_with_rust_lld_and_land_where_the_engine_looks() {
        assert_eq!(linker_env("aarch64-unknown-linux-musl"), "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_MUSL_LINKER");
        let cmd = build_cmd("x86_64-unknown-linux-musl", true).to_string();
        assert!(cmd.contains("build --release -p codecraft-server --target x86_64-unknown-linux-musl --locked"), "{cmd}");
        let dir = tempfile::tempdir().unwrap();
        let build = dir.path().join("codecraft-server");
        std::fs::write(&build, "elf").unwrap();
        let app = dir.path().join("CodeCraft.app");
        install_into(&app, &[("aarch64", build.clone()), ("x86_64", build)]).unwrap();
        for arch in ["aarch64", "x86_64"] {
            assert!(app.join(format!("Contents/Resources/server/codecraft-server-{arch}-linux")).is_file());
        }
    }
}
