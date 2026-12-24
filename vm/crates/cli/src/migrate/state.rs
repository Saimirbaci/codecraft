//! What a migration has finished, so a rerun resumes instead of starting over:
//! `<engine home>/migrate/<source key>.json`, written atomically after every step.

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeState {
    /// This tool created the target volume (only such volumes are ever emptied or removed).
    pub created: bool,
    /// The copy finished and verified.
    pub done: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub digest: Option<String>,
    #[serde(default)]
    pub bytes: u64,
    #[serde(default)]
    pub entries: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default)]
    pub source: String,
    /// Source image id → target image id.
    #[serde(default)]
    pub images: BTreeMap<String, String>,
    /// Network name → target network id.
    #[serde(default)]
    pub networks: BTreeMap<String, String>,
    #[serde(default)]
    pub volumes: BTreeMap<String, VolumeState>,
    /// Container name → target container id.
    #[serde(default)]
    pub containers: BTreeMap<String, String>,
    /// Source containers this tool stopped (`--stop-source`); never restarted by it.
    #[serde(default)]
    pub stopped_source: Vec<String>,
}

#[derive(Debug)]
pub struct StateFile {
    path: PathBuf,
    pub state: State,
}

/// `migrate/` under the engine home.
pub fn dir(home: &Path) -> PathBuf {
    home.join("migrate")
}

fn key(source: &str) -> String {
    let d = Sha256::digest(source.as_bytes());
    super::tarscan::hex(d.get(..8).unwrap_or_default())
}

impl StateFile {
    /// Loads the state for `source` (a fresh one when there is none). A corrupt file is an error
    /// (it is never silently replaced: it says which volumes this tool created).
    pub fn load(home: &Path, source: &str) -> Result<Self, String> {
        let path = dir(home).join(format!("{}.json", key(source)));
        let state = match fs::read(&path) {
            Ok(b) => serde_json::from_slice(&b)
                .map_err(|e| format!("{} is damaged ({e}); move it away to start over", path.display()))?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => State { source: source.to_string(), ..State::default() },
            Err(e) => return Err(format!("cannot read {}: {e}", path.display())),
        };
        Ok(Self { path, state })
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Writes the state atomically (temp file, fsync, rename).
    pub fn save(&self) -> Result<(), String> {
        let err = |e: io::Error| format!("cannot write {}: {e}", self.path.display());
        if let Some(d) = self.path.parent() {
            fs::create_dir_all(d).map_err(err)?;
        }
        let tmp = self.path.with_extension("json.tmp");
        let bytes = serde_json::to_vec_pretty(&self.state).map_err(|e| e.to_string())?;
        let mut f = fs::File::create(&tmp).map_err(err)?;
        f.write_all(&bytes).map_err(err)?;
        f.sync_all().map_err(err)?;
        fs::rename(&tmp, &self.path).map_err(err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_trips_and_refuses_damaged_files() {
        let home = std::env::temp_dir().join(format!("ccm-state-{}", std::process::id()));
        let _ = fs::remove_dir_all(&home);
        let mut s = StateFile::load(&home, "/a/docker.sock").unwrap();
        assert_eq!(s.state.source, "/a/docker.sock");
        s.state.volumes.insert("db".into(), VolumeState { created: true, ..Default::default() });
        s.save().unwrap();
        let again = StateFile::load(&home, "/a/docker.sock").unwrap();
        assert_eq!(again.state, s.state);
        // Another source has its own file.
        assert!(StateFile::load(&home, "/b/docker.sock").unwrap().state.volumes.is_empty());
        fs::write(s.path(), b"{not json").unwrap();
        assert!(StateFile::load(&home, "/a/docker.sock").unwrap_err().contains("damaged"));
        let _ = fs::remove_dir_all(&home);
    }
}
