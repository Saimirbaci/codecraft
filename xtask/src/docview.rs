//! The document viewer's helper (`docview/`, its own workspace) inside the app: `bundle` builds
//! `codecraft-docview` and puts it in the running app's `Contents/Resources/bin/`, where the IDE
//! looks for it (`codecraft_engine::docview::helper_candidates`), with the OFL licence texts of
//! the fonts it embeds in `Contents/Resources/docview-licenses/`. Signed with the app (nested code).
use std::path::{Path, PathBuf};

use crate::package::{self, Options};

/// Set to bundle without the document viewer (PDF/DOCX tabs then offer the other apps only).
pub const SKIP_ENV: &str = "CODECRAFT_SKIP_DOCVIEW";
pub const BINARY: &str = "codecraft-docview";
const LICENSES: &str = "docview/licenses";

fn target_dir(root: &Path) -> PathBuf {
    package::target_dir(root).join("docview")
}

pub fn build_cmd(root: &Path) -> crate::sign::Cmd {
    let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".into());
    crate::sign::Cmd::new(&cargo)
        .args(["build", "--release", "--locked", "--manifest-path"])
        .arg(root.join("docview/Cargo.toml"))
        .arg("--target-dir")
        .arg(target_dir(root))
}

pub fn build(root: &Path, opts: &Options) -> Result<PathBuf, String> {
    let cmd = build_cmd(root);
    println!("$ {cmd}");
    if !opts.dry_run {
        let status = cmd.command().current_dir(root).env("CARGO_INCREMENTAL", "0").status().map_err(|e| format!("{cmd}: {e}"))?;
        if !status.success() {
            return Err(format!("{cmd} failed ({status}); set {SKIP_ENV}=1 to bundle without the document viewer"));
        }
    }
    Ok(target_dir(root).join("release").join(BINARY))
}

/// Copy the helper and the font licences into `app`.
pub fn install_into(root: &Path, app: &Path, binary: &Path) -> Result<(), String> {
    let bin = app.join("Contents/Resources/bin");
    std::fs::create_dir_all(&bin).map_err(|e| format!("{}: {e}", bin.display()))?;
    let dest = bin.join(BINARY);
    std::fs::copy(binary, &dest).map_err(|e| format!("{} -> {}: {e}", binary.display(), dest.display()))?;
    package::make_executable(&dest)?;
    let licenses = app.join("Contents/Resources/docview-licenses");
    std::fs::create_dir_all(&licenses).map_err(|e| format!("{}: {e}", licenses.display()))?;
    let src = root.join(LICENSES);
    let entries = std::fs::read_dir(&src).map_err(|e| format!("{}: {e}", src.display()))?;
    let mut copied = 0;
    for entry in entries.flatten() {
        let p = entry.path();
        if p.extension().is_some_and(|e| e == "txt") {
            std::fs::copy(&p, licenses.join(entry.file_name())).map_err(|e| format!("{}: {e}", p.display()))?;
            copied += 1;
        }
    }
    if copied == 0 {
        return Err(format!("{}: no font licence texts (the helper embeds OFL fonts)", src.display()));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_helper_lands_where_the_ide_looks_with_its_font_licences() {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("..");
        let dir = tempfile::tempdir().unwrap();
        let binary = dir.path().join(BINARY);
        std::fs::write(&binary, "helper").unwrap();
        let app = dir.path().join("CodeCraft.app");
        install_into(&root, &app, &binary).unwrap();
        // The IDE looks beside its executable's `../Resources/bin`.
        let exe = app.join("Contents/MacOS/codecraft");
        std::fs::create_dir_all(exe.parent().unwrap()).unwrap();
        assert!(exe.parent().unwrap().join("../Resources/bin").join(BINARY).is_file());
        let licences: Vec<_> = std::fs::read_dir(app.join("Contents/Resources/docview-licenses")).unwrap().flatten().collect();
        assert!(licences.len() >= 4, "{licences:?}");
        let engine = std::fs::read_to_string(root.join("crates/engine/src/docview.rs")).unwrap();
        assert!(engine.contains(&format!("pub const HELPER_BIN: &str = \"{BINARY}\";")));
        assert!(build_cmd(&root).to_string().contains("--release --locked --manifest-path"));
    }
}
