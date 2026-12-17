//! `ccengine install-cli`: the Docker CLI, the Compose and Buildx plugins and (macOS) the
//! keychain credential helper, as static binaries from Docker's official releases, installed
//! under the engine home so they survive uninstalling Docker Desktop/OrbStack. Nothing outside
//! the engine home is touched unless `--register-plugins` is given (it adds the engine's plugin
//! directory to `cliPluginsExtraDirs` in `~/.docker/config.json`).

use std::fs;
use std::io::Read;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use codecraft_engine_proto::paths::EnginePaths;
use sha2::{Digest, Sha256};

pub const DOCKER_VERSION: &str = "29.10.2";
pub const COMPOSE_VERSION: &str = "v5.8.1";
pub const BUILDX_VERSION: &str = "v0.39.1";
pub const CREDHELPER_VERSION: &str = "v0.9.14";

/// (os, arch) names used by Docker's download sites.
struct Platform {
    /// download.docker.com: `mac` | `linux`
    docker_os: &'static str,
    /// download.docker.com: `aarch64` | `x86_64`
    docker_arch: &'static str,
    /// GitHub release assets: `darwin` | `linux`
    gh_os: &'static str,
    /// compose: `aarch64` | `x86_64`; buildx/credhelpers: `arm64` | `amd64`
    compose_arch: &'static str,
    go_arch: &'static str,
}

fn platform() -> Platform {
    let mac = cfg!(target_os = "macos");
    let arm = cfg!(target_arch = "aarch64");
    Platform {
        docker_os: if mac { "mac" } else { "linux" },
        docker_arch: if arm { "aarch64" } else { "x86_64" },
        gh_os: if mac { "darwin" } else { "linux" },
        compose_arch: if arm { "aarch64" } else { "x86_64" },
        go_arch: if arm { "arm64" } else { "amd64" },
    }
}

/// Pinned SHA-256 of the docker CLI tarball, where we have verified one.
fn docker_tgz_sha(p: &Platform) -> Option<&'static str> {
    match (p.docker_os, p.docker_arch) {
        ("mac", "aarch64") => Some("d014808f55a299eb8f61c8c13c47fc673bf8092a92ff87c48b33dc975fe895f6"),
        _ => None,
    }
}

fn sha256(path: &Path) -> Result<String, String> {
    let mut f = fs::File::open(path).map_err(|e| e.to_string())?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 64 * 1024];
    loop {
        let n = f.read(&mut buf).map_err(|e| e.to_string())?;
        if n == 0 {
            break;
        }
        h.update(buf.get(..n).unwrap_or_default());
    }
    Ok(h.finalize().iter().map(|b| format!("{b:02x}")).collect())
}

fn download(url: &str, to: &Path) -> Result<(), String> {
    println!("  downloading {url}");
    let status = Command::new("curl")
        .args(["-fsSL", "--retry", "3", "-o"])
        .arg(to)
        .arg(url)
        .status()
        .map_err(|e| format!("cannot run curl: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("download failed: {url}")) }
}

fn download_text(url: &str) -> Result<String, String> {
    let out = Command::new("curl").args(["-fsSL", "--retry", "3", url]).output().map_err(|e| e.to_string())?;
    if !out.status.success() {
        return Err(format!("download failed: {url}"));
    }
    String::from_utf8(out.stdout).map_err(|e| e.to_string())
}

/// The checksum of `file` in a `sha256sum`-style listing (`<hex> [*]<name>`).
pub fn checksum_for(listing: &str, file: &str) -> Option<String> {
    listing.lines().find_map(|l| {
        let mut parts = l.split_whitespace();
        let sum = parts.next()?;
        let name = parts.next()?.trim_start_matches('*');
        (name == file && sum.len() == 64).then(|| sum.to_ascii_lowercase())
    })
}

fn verify(path: &Path, want: &str) -> Result<(), String> {
    let got = sha256(path)?;
    if got == want {
        Ok(())
    } else {
        let _ = fs::remove_file(path);
        Err(format!("checksum mismatch for {}: got {got}, want {want}", path.display()))
    }
}

fn make_executable(path: &Path) -> Result<(), String> {
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).map_err(|e| e.to_string())
}

fn install_file(from: &Path, to: &Path) -> Result<(), String> {
    let tmp = to.with_extension("new");
    fs::copy(from, &tmp).map_err(|e| format!("cannot copy to {}: {e}", tmp.display()))?;
    make_executable(&tmp)?;
    fs::rename(&tmp, to).map_err(|e| e.to_string())
}

/// A GitHub release asset verified against the release's checksum listing (buildx lists its
/// signed macOS binaries in `checksums-signed.txt`).
fn github_asset(repo: &str, tag: &str, asset: &str, work: &Path) -> Result<PathBuf, String> {
    let base = format!("https://github.com/{repo}/releases/download/{tag}");
    let to = work.join(asset);
    download(&format!("{base}/{asset}"), &to)?;
    for listing_name in ["checksums.txt", "checksums-signed.txt"] {
        let Ok(listing) = download_text(&format!("{base}/{listing_name}")) else { continue };
        if let Some(want) = checksum_for(&listing, asset) {
            verify(&to, &want)?;
            return Ok(to);
        }
    }
    let _ = fs::remove_file(&to);
    Err(format!("no published checksum for {asset}"))
}

/// Installs docker, docker-compose, docker-buildx (and the keychain helper on macOS).
pub fn install_cli(paths: &EnginePaths, register_plugins: bool) -> Result<(), String> {
    let p = platform();
    let bin = paths.bin_dir();
    let plugins = paths.cli_plugins_dir();
    let work = paths.cache_dir().join("cli-download");
    for d in [&bin, &plugins, &work] {
        fs::create_dir_all(d).map_err(|e| format!("cannot create {}: {e}", d.display()))?;
    }

    // docker CLI.
    let tgz = work.join("docker.tgz");
    download(
        &format!(
            "https://download.docker.com/{}/static/stable/{}/docker-{DOCKER_VERSION}.tgz",
            p.docker_os, p.docker_arch
        ),
        &tgz,
    )?;
    match docker_tgz_sha(&p) {
        Some(sum) => verify(&tgz, sum)?,
        None => println!("  note: no pinned checksum for this platform; relying on HTTPS"),
    }
    let status = Command::new("tar").arg("-xzf").arg(&tgz).arg("-C").arg(&work).status().map_err(|e| e.to_string())?;
    if !status.success() {
        return Err("cannot extract the docker CLI".into());
    }
    install_file(&work.join("docker/docker"), &bin.join("docker"))?;

    // Compose (plugin + standalone `docker-compose`).
    let compose_asset = format!("docker-compose-{}-{}", p.gh_os, p.compose_arch);
    let compose = github_asset("docker/compose", COMPOSE_VERSION, &compose_asset, &work)?;
    install_file(&compose, &plugins.join("docker-compose"))?;
    install_file(&compose, &bin.join("docker-compose"))?;

    // Buildx (`docker build` needs it).
    let buildx_asset = format!("buildx-{BUILDX_VERSION}.{}-{}", p.gh_os, p.go_arch);
    let buildx = github_asset("docker/buildx", BUILDX_VERSION, &buildx_asset, &work)?;
    install_file(&buildx, &plugins.join("docker-buildx"))?;

    // Keychain credential helper: ~/.docker/config.json usually says `"credsStore": "osxkeychain"`,
    // and pulls fail if the helper is gone with the app that provided it.
    if cfg!(target_os = "macos") {
        let asset = format!("docker-credential-osxkeychain-{CREDHELPER_VERSION}.darwin-{}", p.go_arch);
        let helper = github_asset("docker/docker-credential-helpers", CREDHELPER_VERSION, &asset, &work)?;
        install_file(&helper, &bin.join("docker-credential-osxkeychain"))?;
    }
    let _ = fs::remove_dir_all(&work);

    println!(
        "installed in {}: docker {DOCKER_VERSION}, docker-compose {COMPOSE_VERSION}, buildx {BUILDX_VERSION}",
        bin.display()
    );
    if register_plugins {
        register_plugin_dir(&plugins)?;
    } else {
        println!(
            "`docker compose` / `docker buildx` need the plugin directory registered once:\n  ccengine install-cli --register-plugins   (adds {} to cliPluginsExtraDirs in ~/.docker/config.json)\n`docker-compose` (standalone) works without it.",
            plugins.display()
        );
    }
    Ok(())
}

/// Adds `dir` to `cliPluginsExtraDirs` in `~/.docker/config.json` (keeping everything else,
/// with a backup).
pub fn register_plugin_dir(dir: &Path) -> Result<(), String> {
    let home = std::env::var("HOME").map_err(|_| "HOME is not set".to_string())?;
    let config_dir =
        std::env::var("DOCKER_CONFIG").map(PathBuf::from).unwrap_or_else(|_| PathBuf::from(home).join(".docker"));
    let path = config_dir.join("config.json");
    let text = fs::read_to_string(&path).unwrap_or_else(|_| "{}".to_string());
    let updated = with_plugin_dir(&text, &dir.to_string_lossy())?;
    if updated == text {
        println!("{} already lists {}", path.display(), dir.display());
        return Ok(());
    }
    fs::create_dir_all(&config_dir).map_err(|e| e.to_string())?;
    if path.exists() {
        let backup = path.with_extension("json.codecraft-backup");
        fs::copy(&path, &backup).map_err(|e| format!("cannot back up {}: {e}", path.display()))?;
    }
    fs::write(&path, updated).map_err(|e| format!("cannot write {}: {e}", path.display()))?;
    println!("added {} to cliPluginsExtraDirs in {}", dir.display(), path.display());
    Ok(())
}

/// Pure part of [`register_plugin_dir`].
pub fn with_plugin_dir(config_json: &str, dir: &str) -> Result<String, String> {
    let mut v: serde_json::Value =
        serde_json::from_str(config_json).map_err(|e| format!("~/.docker/config.json is not valid JSON: {e}"))?;
    let obj = v.as_object_mut().ok_or("~/.docker/config.json is not a JSON object")?;
    let dirs = obj.entry("cliPluginsExtraDirs").or_insert_with(|| serde_json::json!([]));
    let list = dirs.as_array_mut().ok_or("cliPluginsExtraDirs is not a list")?;
    if list.iter().any(|d| d.as_str() == Some(dir)) {
        return Ok(config_json.to_string());
    }
    list.insert(0, serde_json::json!(dir));
    serde_json::to_string_pretty(&v).map(|s| s + "\n").map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksum_listing_lookup() {
        let l = "aaaa  other\n775ddf9cfad37b21a29dd83707481d3806c2a83ed2139bc5f19543857d341d81 *docker-compose-darwin-aarch64\n";
        assert_eq!(
            checksum_for(l, "docker-compose-darwin-aarch64").as_deref(),
            Some("775ddf9cfad37b21a29dd83707481d3806c2a83ed2139bc5f19543857d341d81")
        );
        assert_eq!(checksum_for(l, "other"), None, "short sums are ignored");
        assert_eq!(checksum_for(l, "missing"), None);
    }

    #[test]
    fn plugin_dir_is_prepended_once_and_other_keys_survive() {
        let cfg = r#"{"credsStore":"osxkeychain","cliPluginsExtraDirs":["/x"]}"#;
        let out = with_plugin_dir(cfg, "/e/cli-plugins").unwrap();
        let v: serde_json::Value = serde_json::from_str(&out).unwrap();
        assert_eq!(v["credsStore"], "osxkeychain");
        assert_eq!(v["cliPluginsExtraDirs"], serde_json::json!(["/e/cli-plugins", "/x"]));
        assert_eq!(with_plugin_dir(&out, "/e/cli-plugins").unwrap(), out);
        assert!(with_plugin_dir("[]", "/e").is_err());
        assert!(with_plugin_dir("nope", "/e").is_err());
        assert!(with_plugin_dir(r#"{"cliPluginsExtraDirs": 3}"#, "/e").is_err());
        let fresh: serde_json::Value = serde_json::from_str(&with_plugin_dir("{}", "/e").unwrap()).unwrap();
        assert_eq!(fresh["cliPluginsExtraDirs"], serde_json::json!(["/e"]));
    }
}
