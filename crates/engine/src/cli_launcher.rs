//! Tools | Create Command-line Launcher…: a `codecraft` script on the PATH, so
//! `codecraft data.csv`, `codecraft src/main.rs:12` or `codecraft ~/project` from any terminal
//! opens the path in the running Code Craft (files in its focused window, even outside the
//! project; folders as projects), or starts Code Craft with it.
//!
//! The script runs the installed app's stable executable (`~/.codecraft/app/…`, the same path
//! across updates), which hands the paths to the launcher; the launcher forwards them to the
//! running instance (`codecraft-handoff`) or starts one.

use std::path::{Path, PathBuf};

use serde_json::{Value, json};

use crate::commands::{CmdResult, CommandSpec, Context, spec};
use crate::params::opt_str;
use crate::{CommandError, Session};

/// The first line after the shebang: marks scripts we wrote (and may replace).
const MARKER: &str = "# Code Craft command-line launcher";

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![spec(
        "tools.createCommandLineLauncher",
        "Create Command-line Launcher…",
        None,
        "{path?: where to write the `codecraft` script (default: /usr/local/bin if writable, else ~/.local/bin), \
         replace?: bool (replace a file that is not ours)} → {path, target, onPath}",
        Context::Global,
        |_| if cfg!(windows) { Err("not available on Windows yet".into()) } else { Ok(()) },
        create,
    )]
}

fn create(s: &mut Session, p: &Value) -> CmdResult {
    let target = match opt_str(p, "target") {
        Some(t) => PathBuf::from(t),
        None => app_executable().ok_or_else(|| CommandError::Failed("cannot find the Code Craft executable".into()))?,
    };
    let home = std::env::var_os("HOME").map(PathBuf::from).unwrap_or_default();
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let on_path: Vec<PathBuf> = std::env::split_paths(&path_var).collect();
    let dest = match opt_str(p, "path") {
        Some(d) => PathBuf::from(d),
        None => default_location(&home, &on_path),
    };
    let replace = p.get("replace").and_then(Value::as_bool).unwrap_or(false);
    write_script(&dest, &target, replace).map_err(CommandError::Failed)?;
    let dir_on_path = dest.parent().is_some_and(|d| on_path.iter().any(|x| x == d));
    s.status = if dir_on_path {
        format!("Created {}: run `codecraft <file or folder>` in a terminal", dest.display())
    } else {
        format!("Created {}; add {} to your PATH to run `codecraft`", dest.display(), dest.parent().unwrap_or(Path::new("")).display())
    };
    Ok(json!({ "path": dest.display().to_string(), "target": target.display().to_string(), "onPath": dir_on_path }))
}

/// The executable the script runs: the stable app copy when installed through the launcher,
/// else this executable.
fn app_executable() -> Option<PathBuf> {
    if let Ok(base) = codecraft_selfupdate::default_base() {
        let stable = codecraft_selfupdate::Store::new(base, PathBuf::new()).stable_executable();
        if stable.is_file() {
            return Some(stable);
        }
    }
    std::env::current_exe().ok()?.canonicalize().ok()
}

/// `/usr/local/bin` if it is on the PATH and writable, else the first of `~/.local/bin`, `~/bin`
/// on the PATH, else `~/.local/bin`.
pub fn default_location(home: &Path, on_path: &[PathBuf]) -> PathBuf {
    let candidates = [PathBuf::from("/usr/local/bin"), home.join(".local/bin"), home.join("bin")];
    for dir in &candidates {
        if on_path.contains(dir) && writable_dir(dir) {
            return dir.join("codecraft");
        }
    }
    home.join(".local/bin/codecraft")
}

fn writable_dir(dir: &Path) -> bool {
    let probe = dir.join(format!(".codecraft-probe-{}", std::process::id()));
    let ok = std::fs::write(&probe, b"").is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

/// Write the script at `dest` running `target`; an existing file that is not ours is kept
/// unless `replace`.
pub fn write_script(dest: &Path, target: &Path, replace: bool) -> Result<(), String> {
    if dest.exists() && !replace {
        let ours = std::fs::read_to_string(dest).is_ok_and(|t| t.lines().nth(1).is_some_and(|l| l.starts_with(MARKER)));
        if !ours {
            return Err(format!("{} already exists and was not made by Code Craft (pass replace to overwrite it)", dest.display()));
        }
    }
    if let Some(dir) = dest.parent() {
        std::fs::create_dir_all(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    }
    let quoted = format!("'{}'", target.display().to_string().replace('\'', "'\\''"));
    let script = format!(
        "#!/bin/sh\n{MARKER} (Tools | Create Command-line Launcher…).\n\
         # codecraft [-r] [--no-restore] PATH[:LINE[:COL]]…  opens files in the running Code Craft\n\
         # (its focused window, even outside the project) and folders as projects.\n\
         exec {quoted} \"$@\"\n"
    );
    let tmp = dest.with_extension("codecraft-tmp");
    std::fs::write(&tmp, script).map_err(|e| format!("{}: {e}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())?;
    }
    std::fs::rename(&tmp, dest).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("{}: {e}", dest.display())
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    #[test]
    fn the_script_runs_the_target_with_the_arguments_and_respects_other_files() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("bin/codecraft");
        write_script(&dest, Path::new("/bin/echo"), false).unwrap();
        let out = std::process::Command::new(&dest).args(["data.csv", "it's here"]).output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "data.csv it's here\n");
        // Ours: replaced freely. Someone else's: kept unless asked.
        write_script(&dest, Path::new("/bin/echo"), false).unwrap();
        std::fs::write(&dest, "#!/bin/sh\necho mine\n").unwrap();
        assert!(write_script(&dest, Path::new("/bin/echo"), false).unwrap_err().contains("not made by Code Craft"));
        write_script(&dest, Path::new("/bin/echo"), true).unwrap();
        // A quote in the target path stays quoted.
        let odd = dir.path().join("it's");
        std::fs::write(&odd, "#!/bin/sh\necho odd \"$@\"\n").unwrap();
        std::fs::set_permissions(&odd, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();
        write_script(&dest, &odd, false).unwrap();
        let out = std::process::Command::new(&dest).arg("x").output().unwrap();
        assert_eq!(String::from_utf8_lossy(&out.stdout), "odd x\n");
    }

    #[test]
    fn the_default_location_is_a_writable_dir_on_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        std::fs::create_dir_all(home.join("bin")).unwrap();
        let on_path = vec![home.join("bin")];
        assert_eq!(default_location(home, &on_path), home.join("bin/codecraft"));
        assert_eq!(default_location(home, &[]), home.join(".local/bin/codecraft"));
    }
}
