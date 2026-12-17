//! Where container engines listen: `DOCKER_HOST`, Docker CLI contexts and the usual sockets of
//! OrbStack, Docker Desktop, Colima, Podman, Rancher Desktop, Linux Docker and the CodeCraft
//! engine.

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

/// The CodeCraft engine's socket, relative to the home directory.
pub const CODECRAFT_SOCKET: &str = ".codecraft/engine/docker.sock";

/// A container engine reachable over a local socket.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Endpoint {
    /// A Docker context name, or the engine's name for a discovered socket.
    pub name: String,
    /// Which product serves it ("OrbStack", "Docker Desktop", "CodeCraft Engine", …).
    pub product: String,
    pub socket: PathBuf,
    /// Found as a Docker CLI context (`docker --context <name>` works).
    pub context: bool,
}

/// The socket path of a `unix://` URL; other schemes (`tcp://`, `ssh://`, `npipe://`) are `None`.
pub fn unix_path(host: &str) -> Option<PathBuf> {
    host.strip_prefix("unix://").filter(|p| !p.is_empty()).map(PathBuf::from)
}

/// The product behind a socket path, from where it lives.
pub fn product_of(socket: &Path) -> String {
    let s = socket.to_string_lossy();
    let name = if s.contains(".codecraft/engine") {
        "CodeCraft Engine"
    } else if s.contains(".orbstack") {
        "OrbStack"
    } else if s.contains(".colima") {
        "Colima"
    } else if s.contains("podman") {
        "Podman"
    } else if s.contains(".rd/") {
        "Rancher Desktop"
    } else if s.contains(".docker/run") || s.contains("docker.raw.sock") {
        "Docker Desktop"
    } else {
        "Docker"
    };
    name.into()
}

/// Inputs of discovery (the environment, as values, so tests can fake it).
#[derive(Clone, Debug, Default)]
pub struct Env {
    pub home: Option<PathBuf>,
    /// `$DOCKER_HOST`.
    pub docker_host: Option<String>,
    /// `$DOCKER_CONFIG` (else `~/.docker`).
    pub docker_config: Option<PathBuf>,
    /// `$XDG_RUNTIME_DIR` (Linux rootless Docker and Podman).
    pub runtime_dir: Option<PathBuf>,
    /// Look at system-wide sockets (`/var/run/docker.sock`, `/run/podman/podman.sock`).
    pub system: bool,
}

impl Env {
    pub fn current() -> Self {
        let var = |k: &str| std::env::var_os(k).filter(|v| !v.is_empty());
        Self {
            home: var("HOME").or_else(|| var("USERPROFILE")).map(PathBuf::from),
            docker_host: var("DOCKER_HOST").map(|v| v.to_string_lossy().into_owned()),
            docker_config: var("DOCKER_CONFIG").map(PathBuf::from),
            runtime_dir: var("XDG_RUNTIME_DIR").map(PathBuf::from),
            system: true,
        }
    }

    fn config_dir(&self) -> Option<PathBuf> {
        self.docker_config.clone().or_else(|| self.home.as_ref().map(|h| h.join(".docker")))
    }
}

/// `(name, host)` of every Docker CLI context in `<config>/contexts/meta/*/meta.json`.
pub fn contexts(config_dir: &Path) -> Vec<(String, String)> {
    let Ok(dirs) = std::fs::read_dir(config_dir.join("contexts").join("meta")) else { return Vec::new() };
    let mut out: Vec<(String, String)> = dirs
        .flatten()
        .filter_map(|d| {
            let text = std::fs::read_to_string(d.path().join("meta.json")).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            let name = v.get("Name")?.as_str()?.to_string();
            let host = v.pointer("/Endpoints/docker/Host").and_then(|h| h.as_str()).unwrap_or_default().to_string();
            Some((name, host))
        })
        .collect();
    out.sort();
    out
}

/// The Docker CLI's current context (`currentContext` in `config.json`), if not `default`.
pub fn current_context(config_dir: &Path) -> Option<String> {
    let text = std::fs::read_to_string(config_dir.join("config.json")).ok()?;
    let v: serde_json::Value = serde_json::from_str(&text).ok()?;
    v.get("currentContext").and_then(|c| c.as_str()).filter(|c| !c.is_empty() && *c != "default").map(str::to_string)
}

fn exists(p: &Path) -> bool {
    std::fs::symlink_metadata(p).is_ok()
}

/// Every engine socket that exists, the preferred first: `DOCKER_HOST`, the current context,
/// the CodeCraft engine, then other contexts and well-known sockets. Duplicates are dropped.
pub fn discover(env: &Env) -> Vec<Endpoint> {
    let mut out: Vec<Endpoint> = Vec::new();
    let mut push = |name: &str, socket: PathBuf, context: bool| {
        if exists(&socket) && !out.iter().any(|e| e.socket == socket) {
            out.push(Endpoint { name: name.to_string(), product: product_of(&socket), socket, context });
        }
    };
    if let Some(p) = env.docker_host.as_deref().and_then(unix_path) {
        push("DOCKER_HOST", p, false);
    }
    let config = env.config_dir();
    let ctxs = config.as_deref().map(contexts).unwrap_or_default();
    if let Some(cur) = config.as_deref().and_then(current_context)
        && let Some((name, host)) = ctxs.iter().find(|(n, _)| *n == cur)
        && let Some(p) = unix_path(host)
    {
        push(name, p, true);
    }
    if let Some(home) = &env.home {
        push("codecraft", home.join(CODECRAFT_SOCKET), false);
    }
    for (name, host) in &ctxs {
        if let Some(p) = unix_path(host) {
            push(name, p, true);
        }
    }
    if let Some(home) = &env.home {
        for (name, rel) in [
            ("orbstack", ".orbstack/run/docker.sock"),
            ("desktop-linux", ".docker/run/docker.sock"),
            ("colima", ".colima/default/docker.sock"),
            ("rancher-desktop", ".rd/docker.sock"),
            ("podman", ".local/share/containers/podman/machine/podman.sock"),
        ] {
            push(name, home.join(rel), false);
        }
    }
    if let Some(run) = &env.runtime_dir {
        push("rootless", run.join("docker.sock"), false);
        push("podman", run.join("podman").join("podman.sock"), false);
    }
    if env.system {
        push("default", PathBuf::from("/var/run/docker.sock"), false);
        push("podman", PathBuf::from("/run/podman/podman.sock"), false);
    }
    out
}

/// The endpoint for a Docker context name (or a discovered engine name); `None` = the first.
pub fn select<'a>(endpoints: &'a [Endpoint], name: Option<&str>) -> Option<&'a Endpoint> {
    match name {
        Some(n) => endpoints.iter().find(|e| e.name == n),
        None => endpoints.first(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn contexts_and_sockets_are_found_in_preference_order() {
        let home = tempfile::tempdir().unwrap();
        let h = home.path();
        let sock = |rel: &str| {
            let p = h.join(rel);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, "").unwrap();
            p
        };
        let orb = sock(".orbstack/run/docker.sock");
        let desktop = sock(".docker/run/docker.sock");
        let ours = sock(CODECRAFT_SOCKET);
        let meta = |dir: &str, name: &str, host: &str| {
            let d = h.join(".docker/contexts/meta").join(dir);
            std::fs::create_dir_all(&d).unwrap();
            std::fs::write(
                d.join("meta.json"),
                format!(r#"{{"Name":"{name}","Endpoints":{{"docker":{{"Host":"{host}"}}}}}}"#),
            )
            .unwrap();
        };
        meta("a", "orbstack", &format!("unix://{}", orb.display()));
        meta("b", "desktop-linux", &format!("unix://{}", desktop.display()));
        meta("c", "remote", "ssh://me@box");
        meta("d", "broken", "unix:///nowhere/docker.sock");
        std::fs::write(h.join(".docker/config.json"), r#"{"currentContext":"desktop-linux"}"#).unwrap();

        let env = Env { home: Some(h.to_path_buf()), ..Env::default() };
        let found = discover(&env);
        let names: Vec<_> = found.iter().map(|e| (e.name.as_str(), e.product.as_str())).collect();
        assert_eq!(
            names,
            [("desktop-linux", "Docker Desktop"), ("codecraft", "CodeCraft Engine"), ("orbstack", "OrbStack")],
            "current context, then ours, then the rest; no duplicates, no missing sockets"
        );
        assert!(found[0].context && !found[1].context);
        assert_eq!(found[1].socket, ours);
        assert_eq!(select(&found, Some("orbstack")).map(|e| &e.socket), Some(&orb));
        assert_eq!(select(&found, None).map(|e| e.name.as_str()), Some("desktop-linux"));
        assert!(select(&found, Some("remote")).is_none(), "ssh contexts have no socket");

        let env = Env { docker_host: Some(format!("unix://{}", orb.display())), ..env };
        assert_eq!(discover(&env)[0].name, "DOCKER_HOST");
        assert!(discover(&Env::default()).is_empty());
    }

    #[test]
    fn hosts_and_products() {
        assert_eq!(unix_path("unix:///var/run/docker.sock"), Some(PathBuf::from("/var/run/docker.sock")));
        assert_eq!(unix_path("tcp://1.2.3.4:2375"), None);
        assert_eq!(unix_path("unix://"), None);
        assert_eq!(product_of(Path::new("/Users/x/.colima/default/docker.sock")), "Colima");
        assert_eq!(product_of(Path::new("/var/run/docker.sock")), "Docker");
    }
}
