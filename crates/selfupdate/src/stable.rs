//! One app path that stays the same across updates and rollbacks.
//!
//! The launcher is background-only, so the Dock (and anything else that pins an app by path)
//! only ever sees the payload it starts. Running each version from its own store folder gave
//! every update a new Dock tile and left a pinned tile pointing at an old version that starts
//! without the launcher. Instead the launcher clones the selected payload bundle to
//! `<base>/app/CodeCraft.app` (an APFS clone: no extra disk) and always starts it from there.
//! A payload started directly from that path (a pinned Dock tile) hands itself back to the
//! launcher recorded in `<base>/launcher.json`.
use crate::{Lock, Result, Store, atomic_write, invalid, read_json, write_json};
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

const BUNDLE: &str = "CodeCraft.app";

#[derive(Serialize, Deserialize, PartialEq, Eq, Debug)]
struct Installed {
    id: String,
    /// Source executable length and modification time, so a reinstalled factory app is
    /// copied again even though its id ("factory") is unchanged.
    fingerprint: String,
}

#[derive(Serialize, Deserialize)]
struct Launcher {
    path: String,
}

/// The `.app` bundle an executable at `<bundle>/Contents/MacOS/<exe>` belongs to.
fn bundle_of(exe: &Path) -> Option<PathBuf> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let bundle = contents.parent()?;
    (macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && bundle.extension().is_some_and(|e| e == "app"))
    .then(|| bundle.to_path_buf())
}

fn fingerprint(exe: &Path) -> Result<String> {
    let meta = fs::metadata(exe)?;
    let modified = meta
        .modified()?
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    Ok(format!("{}:{modified}", meta.len()))
}

/// Copy a directory tree, cloning files where the filesystem can (APFS, btrfs) and keeping
/// symlinks as symlinks and permissions as they are.
fn copy_tree(from: &Path, to: &Path) -> Result<()> {
    let meta = fs::symlink_metadata(from)?;
    let kind = meta.file_type();
    if kind.is_symlink() {
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink(fs::read_link(from)?, to)?;
            return Ok(());
        }
        #[cfg(not(unix))]
        return Err(invalid(format!("symlink in app bundle: {}", from.display())));
    }
    if kind.is_file() {
        fs::copy(from, to)?;
        return Ok(());
    }
    if !kind.is_dir() {
        return Err(invalid(format!("unsupported file in app bundle: {}", from.display())));
    }
    fs::create_dir(to)?;
    for entry in fs::read_dir(from)? {
        let entry = entry?;
        copy_tree(&entry.path(), &to.join(entry.file_name()))?;
    }
    fs::set_permissions(to, meta.permissions())
}

impl Store {
    /// The app bundle the launcher always starts, whatever version is selected.
    pub fn stable_bundle(&self) -> PathBuf {
        self.base.join("app").join(BUNDLE)
    }
    pub fn stable_executable(&self) -> PathBuf {
        self.stable_bundle().join("Contents/MacOS/codecraft")
    }
    fn stable_marker(&self) -> PathBuf {
        self.base.join("app").join(".installed.json")
    }
    fn stable_lock_path(&self) -> PathBuf {
        self.base.join("running").join("app.lock")
    }
    /// Held (shared) by a payload running from the stable bundle, so the launcher never
    /// replaces the bundle under it.
    pub fn stable_lease(&self) -> Result<Lock> {
        Lock::shared(&self.stable_lock_path())
    }
    /// The version id the stable bundle holds, if any.
    pub fn stable_id(&self) -> Option<String> {
        read_json::<Installed>(&self.stable_marker()).map(|i| i.id)
    }
    /// The executable to start for `id`: the stable bundle, updated to hold `id` first.
    /// Payloads that are not a macOS `.app` bundle run where they are. Errors leave the
    /// previous stable bundle in place; the caller then starts the store copy directly.
    pub fn materialize(&self, id: &str) -> Result<PathBuf> {
        let source = self.executable(id)?;
        let Some(bundle) = bundle_of(&source) else {
            return Ok(source);
        };
        let want = Installed { id: id.to_string(), fingerprint: fingerprint(&source)? };
        let stable = self.stable_bundle();
        let exe = self.stable_executable();
        let _exclusive = Lock::acquire(&self.stable_lock_path())
            .map_err(|e| invalid(format!("the stable app is still running: {e}")))?;
        if read_json::<Installed>(&self.stable_marker()).as_ref() == Some(&want) && exe.is_file() {
            return Ok(exe);
        }
        let dir = self.base.join("app");
        fs::create_dir_all(&dir)?;
        let fresh = dir.join(format!(".{BUNDLE}.new"));
        let old = dir.join(format!(".{BUNDLE}.old"));
        for leftover in [&fresh, &old] {
            if fs::symlink_metadata(leftover).is_ok() {
                fs::remove_dir_all(leftover)?;
            }
        }
        copy_tree(&bundle, &fresh)?;
        // A stale marker must never vouch for a half-swapped bundle.
        match fs::remove_file(self.stable_marker()) {
            Ok(()) => (),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        let had_old = fs::symlink_metadata(&stable).is_ok();
        if had_old {
            fs::rename(&stable, &old)?;
        }
        if let Err(e) = fs::rename(&fresh, &stable) {
            if had_old {
                let _ = fs::rename(&old, &stable);
            }
            return Err(e);
        }
        if had_old {
            let _ = fs::remove_dir_all(&old);
        }
        write_json(&self.stable_marker(), &want)?;
        Ok(exe)
    }
    /// Remember where the launcher is, for a payload started without it.
    pub fn record_launcher(&self, path: &Path) -> Result<()> {
        let Some(path) = path.to_str() else {
            return Err(invalid("launcher path is not UTF-8"));
        };
        fs::create_dir_all(&self.base)?;
        let bytes = serde_json::to_vec(&Launcher { path: path.into() }).map_err(|e| invalid(e.to_string()))?;
        atomic_write(&self.base.join("launcher.json"), &bytes)
    }
    /// The recorded launcher, when it still exists.
    pub fn launcher_path(&self) -> Option<PathBuf> {
        let path = PathBuf::from(read_json::<Launcher>(&self.base.join("launcher.json"))?.path);
        path.is_file().then_some(path)
    }
    /// True when `exe` is a payload inside this store (a version, or the stable bundle):
    /// started directly, it should go through the launcher instead.
    pub fn owns_executable(&self, exe: &Path) -> bool {
        let (Ok(exe), Ok(base)) = (exe.canonicalize(), self.base.canonicalize()) else {
            return false;
        };
        exe.starts_with(base.join("app")) || exe.starts_with(base.join("versions"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn payload(store: &Store, id: &str, body: &str) {
        let exe = store.version_dir(id).unwrap().join("payload").join(BUNDLE).join("Contents/MacOS/codecraft");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, body).unwrap();
        fs::write(exe.parent().unwrap().parent().unwrap().join("Info.plist"), id).unwrap();
    }

    #[test]
    fn every_version_runs_from_the_same_bundle_path() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into(), dir.path().join("factory"));
        payload(&store, "0.5.27-aaaaaaaaaaaa-1", "old");
        payload(&store, "0.5.28-bbbbbbbbbbbb-2", "new");

        let first = store.materialize("0.5.27-aaaaaaaaaaaa-1").unwrap();
        assert_eq!(first, store.stable_executable());
        assert_eq!(fs::read_to_string(&first).unwrap(), "old");
        assert_eq!(store.stable_id().as_deref(), Some("0.5.27-aaaaaaaaaaaa-1"));

        let second = store.materialize("0.5.28-bbbbbbbbbbbb-2").unwrap();
        assert_eq!(second, first, "the Dock keeps one tile: the path never changes");
        assert_eq!(fs::read_to_string(&second).unwrap(), "new");
        assert_eq!(fs::read_to_string(store.stable_bundle().join("Contents/Info.plist")).unwrap(), "0.5.28-bbbbbbbbbbbb-2");
        assert!(store.owns_executable(&second));
        let names: Vec<_> = fs::read_dir(dir.path().join("app")).unwrap().map(|e| e.unwrap().file_name()).collect();
        assert_eq!(names.len(), 2, "no leftover temporary bundles: {names:?}");

        // Rolling back copies the older version into the same place.
        store.materialize("0.5.27-aaaaaaaaaaaa-1").unwrap();
        assert_eq!(fs::read_to_string(store.stable_executable()).unwrap(), "old");
    }

    #[test]
    fn a_running_stable_app_is_never_replaced() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into(), dir.path().join("factory"));
        payload(&store, "0.5.27-aaaaaaaaaaaa-1", "old");
        payload(&store, "0.5.28-bbbbbbbbbbbb-2", "new");
        store.materialize("0.5.27-aaaaaaaaaaaa-1").unwrap();
        let lease = store.stable_lease().unwrap();
        assert!(store.materialize("0.5.28-bbbbbbbbbbbb-2").is_err());
        assert_eq!(fs::read_to_string(store.stable_executable()).unwrap(), "old");
        drop(lease);
        assert_eq!(fs::read_to_string(store.materialize("0.5.28-bbbbbbbbbbbb-2").unwrap()).unwrap(), "new");
    }

    #[test]
    fn a_reinstalled_factory_app_is_copied_again() {
        let dir = tempfile::tempdir().unwrap();
        let factory = dir.path().join("factory");
        let exe = factory.join(BUNDLE).join("Contents/MacOS/codecraft");
        fs::create_dir_all(exe.parent().unwrap()).unwrap();
        fs::write(&exe, "first").unwrap();
        let store = Store::new(dir.path().join("home"), factory);
        assert_eq!(fs::read_to_string(store.materialize(crate::FACTORY).unwrap()).unwrap(), "first");
        fs::write(&exe, "second install").unwrap();
        assert_eq!(fs::read_to_string(store.materialize(crate::FACTORY).unwrap()).unwrap(), "second install");
    }

    /// `CODECRAFT_REAL_PAYLOAD=<dir holding CodeCraft.app>`: copy a real signed build and
    /// check its signature still verifies (`codesign`, macOS).
    #[test]
    #[ignore = "needs a real signed build"]
    fn a_real_signed_bundle_still_verifies_after_the_copy() {
        let Some(payload) = std::env::var_os("CODECRAFT_REAL_PAYLOAD") else { return };
        let dir = tempfile::tempdir().unwrap();
        let store = Store::new(dir.path().into(), payload.into());
        store.materialize(crate::FACTORY).unwrap();
        let out = std::process::Command::new("codesign")
            .args(["--verify", "--deep", "--strict"])
            .arg(store.stable_bundle())
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stderr));
    }

    #[test]
    fn non_bundle_payloads_run_in_place_and_the_launcher_is_remembered() {
        let dir = tempfile::tempdir().unwrap();
        let factory = dir.path().join("factory");
        fs::create_dir_all(&factory).unwrap();
        let exe = factory.join(if cfg!(windows) { "codecraft.exe" } else { "codecraft" });
        fs::write(&exe, "bin").unwrap();
        let store = Store::new(dir.path().join("home"), factory);
        assert_eq!(store.materialize(crate::FACTORY).unwrap(), exe);
        assert!(!store.owns_executable(&exe));

        assert_eq!(store.launcher_path(), None);
        let launcher = dir.path().join("launcher");
        fs::write(&launcher, "").unwrap();
        store.record_launcher(&launcher).unwrap();
        assert_eq!(store.launcher_path(), Some(launcher.clone()));
        fs::remove_file(&launcher).unwrap();
        assert_eq!(store.launcher_path(), None, "a moved launcher is not used");
    }
}
