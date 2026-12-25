//! The container engine that ships inside the app (`Contents/Resources/engine`, laid out by
//! `cargo xtask bundle`), and installing or updating it into the engine's home
//! (`~/.codecraft/engine`).
//!
//! Installing copies exactly the files `manifest.json` lists (`bin/`, `guest/`, `lib/`) and
//! nothing else: the engine's disks (`vm/`), `config.json`, logs, the `docker` CLI and anything
//! else in the home are never touched. Every file is copied next to its destination first and
//! compared with the bundle's copy; only then are the files swapped in, each with an atomic
//! rename, and a failure puts back the files already replaced. A running engine keeps running on
//! the files it has open; it uses the new ones after a restart.

use std::fs;
use std::io::Read;
use std::path::{Component, Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::Error;
use crate::engine::Home;

/// The bundle's folder relative to the app's `Contents/MacOS` executable.
pub const BUNDLE_DIR: &str = "../Resources/engine";
/// What an install records in the engine's home: the manifest it installed.
pub const INSTALLED: &str = ".bundle.json";
const MAX_MANIFEST: u64 = 1 << 20;
const MAX_FILES: usize = 256;

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManifestFile {
    pub path: String,
    pub size: u64,
    pub sha256: String,
    pub executable: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct ManifestLink {
    pub path: String,
    pub target: String,
}

/// `engine/manifest.json` (written by `cargo xtask bundle`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct Manifest {
    pub engine_version: String,
    pub app_version: String,
    /// Changes whenever any file changes.
    pub id: String,
    pub kernel: String,
    pub files: Vec<ManifestFile>,
    pub links: Vec<ManifestLink>,
}

/// How the installed engine compares with the bundled one.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum State {
    NotInstalled,
    /// Installed by hand (`vm/scripts/install.sh`) or by an older app: the bundle may differ.
    Unknown,
    UpdateAvailable,
    UpToDate,
}

/// What an install did.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Report {
    pub files: usize,
    pub bytes: u64,
    pub engine_version: String,
    /// The engine's daemon was running: it keeps using the old files until it restarts.
    pub restart_needed: bool,
}

/// The engine bundled with this app.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Bundle {
    pub root: PathBuf,
    pub manifest: Manifest,
}

/// Only `bin/`, `guest/` or `lib/` and plain names below them.
fn safe_rel(rel: &str) -> bool {
    let p = Path::new(rel);
    let mut parts = p.components();
    matches!(parts.next(), Some(Component::Normal(first)) if ["bin", "guest", "lib"].iter().any(|d| first == *d))
        && p.components().count() >= 2
        && p.components().all(|c| matches!(c, Component::Normal(_)))
}

fn read_manifest(path: &Path) -> Result<Manifest, Error> {
    let file = fs::File::open(path).map_err(Error::io)?;
    let mut text = String::new();
    file.take(MAX_MANIFEST).read_to_string(&mut text).map_err(Error::io)?;
    serde_json::from_str(&text).map_err(|e| Error::Protocol(format!("{}: {e}", path.display())))
}

impl Bundle {
    /// The bundle at `root` (`…/Resources/engine`), checked: a usable manifest whose paths stay
    /// inside the engine's `bin/`, `guest/` and `lib/`, and whose files are all there.
    pub fn open(root: &Path) -> Result<Self, Error> {
        let manifest = read_manifest(&root.join("manifest.json"))?;
        if manifest.id.is_empty() || manifest.files.is_empty() || manifest.files.len() + manifest.links.len() > MAX_FILES {
            return Err(Error::Invalid("the bundled engine's manifest is empty or too large".into()));
        }
        for f in &manifest.files {
            if !safe_rel(&f.path) {
                return Err(Error::Invalid(format!("the bundled engine lists an unsafe path: {}", f.path)));
            }
            let meta = fs::symlink_metadata(root.join(&f.path)).map_err(|e| Error::Io(format!("{}: {e}", f.path)))?;
            if !meta.is_file() || meta.len() != f.size {
                return Err(Error::Invalid(format!("the bundled engine's {} is damaged", f.path)));
            }
        }
        for l in &manifest.links {
            if !safe_rel(&l.path) || l.target.contains('/') || l.target.is_empty() || l.target.starts_with('.') {
                return Err(Error::Invalid(format!("the bundled engine lists an unsafe link: {}", l.path)));
            }
        }
        Ok(Self { root: root.to_path_buf(), manifest })
    }

    /// The bundle of the app whose executable is `exe` (`Contents/MacOS/…`), if it has one.
    pub fn for_executable(exe: &Path) -> Option<Self> {
        let root = exe.parent()?.join(BUNDLE_DIR);
        root.join("manifest.json").is_file().then(|| Self::open(&root).ok()).flatten()
    }

    pub fn state(&self, home: &Home) -> State {
        if !home.installed() {
            return State::NotInstalled;
        }
        match read_manifest(&home.root.join(INSTALLED)) {
            Ok(m) if m.id == self.manifest.id => State::UpToDate,
            Ok(_) => State::UpdateAvailable,
            Err(_) => State::Unknown,
        }
    }

    /// Install or update the engine in `home` (see the module docs). `running`: whether its
    /// daemon is up (reported as `restart_needed`).
    pub fn install(&self, home: &Home, running: bool) -> Result<Report, Error> {
        fs::create_dir_all(&home.root).map_err(Error::io)?;
        // 1. Stage every file next to its destination and check it against the bundle.
        let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
        let result = self.stage(home, &mut staged);
        if let Err(e) = result {
            for (tmp, _) in &staged {
                let _ = fs::remove_file(tmp);
            }
            return Err(e);
        }
        // 2. Swap them in; on failure put back what was replaced.
        let mut swapped: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
        for (tmp, dest) in &staged {
            let backup = dest.with_file_name(format!(".{}.cc-old", file_name(dest)));
            let had = fs::symlink_metadata(dest).is_ok();
            let step = (|| {
                if had {
                    fs::rename(dest, &backup)?;
                }
                fs::rename(tmp, dest)
            })();
            match step {
                Ok(()) => swapped.push((dest.clone(), had.then_some(backup))),
                Err(e) => {
                    if had && fs::symlink_metadata(dest).is_err() {
                        let _ = fs::rename(&backup, dest);
                    }
                    for (dest, backup) in swapped.iter().rev() {
                        match backup {
                            Some(b) => {
                                let _ = fs::rename(b, dest);
                            }
                            None => {
                                let _ = fs::remove_file(dest);
                            }
                        }
                    }
                    for (tmp, _) in &staged {
                        let _ = fs::remove_file(tmp);
                    }
                    return Err(Error::Io(format!("installing {}: {e}; the previous engine files were kept", dest.display())));
                }
            }
        }
        for (_, backup) in &swapped {
            if let Some(b) = backup {
                let _ = fs::remove_file(b);
            }
        }
        // 3. Links, then the record of what is installed.
        for l in &self.manifest.links {
            let dest = home.root.join(&l.path);
            if fs::symlink_metadata(&dest).is_ok_and(|m| m.file_type().is_symlink() || m.is_file()) {
                fs::remove_file(&dest).map_err(Error::io)?;
            }
            #[cfg(unix)]
            std::os::unix::fs::symlink(&l.target, &dest).map_err(Error::io)?;
        }
        let record = serde_json::to_vec_pretty(&self.manifest).map_err(|e| Error::Protocol(e.to_string()))?;
        let tmp = home.root.join(format!("{INSTALLED}.tmp"));
        fs::write(&tmp, record).map_err(Error::io)?;
        fs::rename(&tmp, home.root.join(INSTALLED)).map_err(Error::io)?;
        Ok(Report {
            files: self.manifest.files.len(),
            bytes: self.manifest.files.iter().map(|f| f.size).sum(),
            engine_version: self.manifest.engine_version.clone(),
            restart_needed: running,
        })
    }

    fn stage(&self, home: &Home, staged: &mut Vec<(PathBuf, PathBuf)>) -> Result<(), Error> {
        for f in &self.manifest.files {
            let src = self.root.join(&f.path);
            let dest = home.root.join(&f.path);
            let dir = dest.parent().ok_or_else(|| Error::Invalid(f.path.clone()))?;
            fs::create_dir_all(dir).map_err(Error::io)?;
            if fs::symlink_metadata(&dest).is_ok_and(|m| m.is_dir()) {
                return Err(Error::Invalid(format!("{} is a folder; move it away first", dest.display())));
            }
            let tmp = dir.join(format!(".{}.cc-new", file_name(&dest)));
            let _ = fs::remove_file(&tmp);
            staged.push((tmp.clone(), dest));
            fs::copy(&src, &tmp).map_err(|e| Error::Io(format!("{}: {e}", f.path)))?;
            if !same_contents(&src, &tmp).map_err(Error::io)? {
                return Err(Error::Io(format!("{}: the copy differs from the bundle", f.path)));
            }
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = if f.executable { 0o755 } else { 0o644 };
                fs::set_permissions(&tmp, fs::Permissions::from_mode(mode)).map_err(Error::io)?;
            }
        }
        Ok(())
    }
}

fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

fn same_contents(a: &Path, b: &Path) -> std::io::Result<bool> {
    let (mut fa, mut fb) = (fs::File::open(a)?, fs::File::open(b)?);
    if fa.metadata()?.len() != fb.metadata()?.len() {
        return Ok(false);
    }
    let (mut ba, mut bb) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    loop {
        let n = read_full(&mut fa, &mut ba)?;
        let m = read_full(&mut fb, &mut bb)?;
        if n != m || ba.get(..n) != bb.get(..m) {
            return Ok(false);
        }
        if n == 0 {
            return Ok(true);
        }
    }
}

fn read_full(f: &mut fs::File, buf: &mut [u8]) -> std::io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let Some(rest) = buf.get_mut(n..) else { break };
        match f.read(rest)? {
            0 => break,
            k => n += k,
        }
    }
    Ok(n)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bundle(dir: &Path, version: &str, id: &str) -> PathBuf {
        let root = dir.join(format!("app-{id}/Contents/Resources/engine"));
        let files = [("bin/ccengine", true), ("bin/codecraft-vmm", true), ("guest/codecraft-guest", true), ("lib/libkrunfw.5.dylib", true), ("lib/LICENSE-GPL-2.0-only", false)];
        let mut list = Vec::new();
        for (rel, executable) in files {
            let p = root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            let body = format!("{rel} {version}");
            fs::write(&p, &body).unwrap();
            list.push(ManifestFile { path: rel.into(), size: body.len() as u64, sha256: "x".into(), executable });
        }
        let m = Manifest {
            engine_version: version.into(),
            id: id.into(),
            kernel: "codecraft".into(),
            files: list,
            links: vec![ManifestLink { path: "lib/libkrunfw.dylib".into(), target: "libkrunfw.5.dylib".into() }],
            ..Manifest::default()
        };
        fs::write(root.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        fs::create_dir_all(root.parent().unwrap().parent().unwrap().join("MacOS")).unwrap();
        root
    }

    #[test]
    fn installing_copies_only_the_engine_files_and_keeps_the_data() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("home"));
        // An existing engine with data that must survive.
        for (rel, body) in [("vm/data.img", "volumes"), ("config.json", "{\"cpus\":8}"), ("bin/docker", "cli"), ("lib/libkrunfw.5.dylib.stock", "stock"), ("bin/ccengine", "old")] {
            let p = home.root.join(rel);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, body).unwrap();
        }
        let root = bundle(dir.path(), "0.2.0", "aaa");
        let exe = root.join("../../MacOS/codecraft");
        let b = Bundle::for_executable(&exe).unwrap();
        assert_eq!(b.state(&home), State::Unknown);
        let report = b.install(&home, true).unwrap();
        assert_eq!((report.files, report.restart_needed, report.engine_version.as_str()), (5, true, "0.2.0"));
        assert_eq!(fs::read_to_string(home.root.join("bin/ccengine")).unwrap(), "bin/ccengine 0.2.0");
        assert_eq!(fs::read_link(home.root.join("lib/libkrunfw.dylib")).unwrap(), PathBuf::from("libkrunfw.5.dylib"));
        for (rel, body) in [("vm/data.img", "volumes"), ("config.json", "{\"cpus\":8}"), ("bin/docker", "cli"), ("lib/libkrunfw.5.dylib.stock", "stock")] {
            assert_eq!(fs::read_to_string(home.root.join(rel)).unwrap(), body, "{rel} must not change");
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(fs::metadata(home.root.join("bin/codecraft-vmm")).unwrap().permissions().mode() & 0o777, 0o755);
            assert_eq!(fs::metadata(home.root.join("lib/LICENSE-GPL-2.0-only")).unwrap().permissions().mode() & 0o777, 0o644);
        }
        let leftovers: Vec<_> = walk(&home.root).into_iter().filter(|p| p.contains(".cc-")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
        assert_eq!(b.state(&home), State::UpToDate);
        let newer = Bundle::open(&bundle(dir.path(), "0.3.0", "bbb")).unwrap();
        assert_eq!(newer.state(&home), State::UpdateAvailable);
        newer.install(&home, false).unwrap();
        assert_eq!(fs::read_to_string(home.root.join("guest/codecraft-guest")).unwrap(), "guest/codecraft-guest 0.3.0");
        assert_eq!(newer.state(&home), State::UpToDate);
        assert_eq!(Bundle::open(&root).unwrap().state(&Home::new(dir.path().join("none"))), State::NotInstalled);
    }

    #[test]
    fn a_damaged_or_hostile_bundle_is_refused_and_changes_nothing() {
        let dir = tempfile::tempdir().unwrap();
        let root = bundle(dir.path(), "0.2.0", "aaa");
        fs::write(root.join("bin/ccengine"), "truncated").unwrap();
        assert!(Bundle::open(&root).unwrap_err().to_string().contains("damaged"));
        for bad in ["../evil", "/etc/passwd", "vm/data.img", "bin/../../x", "config.json", "bin"] {
            let root = bundle(dir.path(), "0.2.0", "bbb");
            let mut m = read_manifest(&root.join("manifest.json")).unwrap();
            m.files[0].path = bad.into();
            fs::write(root.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
            assert!(Bundle::open(&root).is_err(), "{bad} must be refused");
        }
        let root = bundle(dir.path(), "0.2.0", "ccc");
        let mut m = read_manifest(&root.join("manifest.json")).unwrap();
        m.links[0].target = "../../../etc".into();
        fs::write(root.join("manifest.json"), serde_json::to_vec(&m).unwrap()).unwrap();
        assert!(Bundle::open(&root).is_err());
        assert!(Bundle::for_executable(&dir.path().join("elsewhere/codecraft")).is_none());
    }

    #[test]
    fn a_failed_install_keeps_the_previous_engine() {
        let dir = tempfile::tempdir().unwrap();
        let home = Home::new(dir.path().join("home"));
        let old = Bundle::open(&bundle(dir.path(), "0.1.0", "old")).unwrap();
        old.install(&home, false).unwrap();
        let new = Bundle::open(&bundle(dir.path(), "0.2.0", "new")).unwrap();
        // A folder where a file should go makes staging fail before anything is swapped.
        fs::remove_file(home.root.join("lib/libkrunfw.5.dylib")).unwrap();
        fs::create_dir(home.root.join("lib/libkrunfw.5.dylib")).unwrap();
        assert!(new.install(&home, false).is_err());
        assert_eq!(fs::read_to_string(home.root.join("bin/ccengine")).unwrap(), "bin/ccengine 0.1.0");
        assert_eq!(old.state(&home), State::UpToDate);
        let leftovers: Vec<_> = walk(&home.root).into_iter().filter(|p| p.contains(".cc-")).collect();
        assert!(leftovers.is_empty(), "{leftovers:?}");
    }

    /// `CODECRAFT_REAL_ENGINE_BUNDLE=<app>/Contents/Resources/engine CODECRAFT_ENGINE_HOME=<scratch>`:
    /// install a bundle `cargo xtask bundle` made into a scratch engine home.
    #[test]
    #[ignore = "needs a real bundle and a scratch engine home"]
    fn a_real_bundle_installs() {
        let (Some(bundle), Some(home)) = (std::env::var_os("CODECRAFT_REAL_ENGINE_BUNDLE"), std::env::var_os("CODECRAFT_ENGINE_HOME")) else {
            return;
        };
        let b = Bundle::open(Path::new(&bundle)).unwrap();
        let home = Home::new(PathBuf::from(home));
        assert!(!home.root.ends_with(".codecraft/engine"), "never the real engine home in a test");
        let report = b.install(&home, false).unwrap();
        eprintln!("{report:?}");
        assert_eq!(b.state(&home), State::UpToDate);
    }

    fn walk(dir: &Path) -> Vec<String> {
        let mut out = Vec::new();
        for e in fs::read_dir(dir).unwrap().flatten() {
            let p = e.path();
            if p.is_dir() && !p.is_symlink() {
                out.extend(walk(&p));
            } else {
                out.push(p.display().to_string());
            }
        }
        out
    }
}
