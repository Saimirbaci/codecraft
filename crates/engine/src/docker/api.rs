//! The Docker panel over the engine's socket (Docker Engine API) instead of the `docker` program:
//! lists, container actions, inspect, logs, events and live stats. Used whenever the selected
//! connection is a local socket; the CLI stays for Compose, remote (`ssh://`, `tcp://`)
//! connections and anything not mapped here.

use std::collections::HashMap;
use std::path::PathBuf;

use codecraft_containers::api::{self as dapi, Client, Prune};
use codecraft_containers::endpoint::{self, Endpoint, Env};
use codecraft_containers::stream::Lines;
use codecraft_containers::{ContainerSummary, Sample, Stats};

use super::{Container, DockerContext, Image, Network, Snapshot, Volume};

/// Running containers sampled per stats round.
pub const MAX_STATS: usize = 64;

/// How the panel finds the engine's API.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum ApiMode {
    /// Discover sockets (DOCKER_HOST, Docker contexts, known engines) and use the selected one.
    #[default]
    Auto,
    /// Only the `docker` program (tests with a fake CLI; isolated sessions).
    Off,
    /// This socket (tests with a fake engine).
    Socket(PathBuf),
}

/// The client for a connection: `None` when the API is off or the connection has no local socket.
pub fn client_for(mode: &ApiMode, endpoints: &[Endpoint], connection: Option<&str>) -> Option<Client> {
    match mode {
        ApiMode::Off => None,
        ApiMode::Socket(p) => Some(Client::new(p)),
        ApiMode::Auto => endpoint::select(endpoints, connection).map(|e| Client::new(&e.socket)),
    }
}

/// The engines on this machine (`Auto` only).
pub fn discover(mode: &ApiMode) -> Vec<Endpoint> {
    match mode {
        ApiMode::Auto => endpoint::discover(&Env::current()),
        ApiMode::Socket(p) => vec![Endpoint {
            name: "socket".into(),
            product: endpoint::product_of(p),
            socket: p.clone(),
            context: false,
        }],
        ApiMode::Off => Vec::new(),
    }
}

/// Connections from Docker context files and discovered sockets (when the CLI is missing).
pub fn contexts_from(endpoints: &[Endpoint]) -> Vec<DockerContext> {
    endpoints
        .iter()
        .enumerate()
        .map(|(i, e)| DockerContext {
            name: e.name.clone(),
            description: e.product.clone(),
            endpoint: format!("unix://{}", e.socket.display()),
            current: i == 0,
            error: String::new(),
        })
        .collect()
}

/// The first 12 hex digits of an id, as `docker ps` shows it.
pub fn short_id(id: &str) -> String {
    id.trim_start_matches("sha256:").chars().take(12).collect()
}

/// `1.2GB`, `71MB`, `5kB` (decimal units, like the Docker CLI).
pub fn human_size(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1e9 {
        format!("{:.3}GB", b / 1e9).replace(".000", "")
    } else if b >= 1e6 {
        format!("{:.1}MB", b / 1e6).replace(".0MB", "MB")
    } else if b >= 1e3 {
        format!("{:.1}kB", b / 1e3).replace(".0kB", "kB")
    } else {
        format!("{bytes}B")
    }
}

/// Binary units for memory (`512MiB`, `1.5GiB`).
pub fn human_mem(bytes: u64) -> String {
    let b = bytes as f64;
    if b >= 1024.0 * 1024.0 * 1024.0 {
        format!("{:.2}GiB", b / (1024.0 * 1024.0 * 1024.0))
    } else if b >= 1024.0 * 1024.0 {
        format!("{:.1}MiB", b / (1024.0 * 1024.0))
    } else {
        format!("{:.0}KiB", b / 1024.0)
    }
}

/// "3 hours ago" from Unix seconds.
pub fn ago(created: i64, now: i64) -> String {
    let d = now.saturating_sub(created).max(0);
    let (n, unit) = match d {
        0..60 => return "Less than a minute ago".into(),
        60..3600 => (d / 60, "minute"),
        3600..86_400 => (d / 3600, "hour"),
        86_400..2_592_000 => (d / 86_400, "day"),
        2_592_000..31_536_000 => (d / 2_592_000, "month"),
        _ => (d / 31_536_000, "year"),
    };
    if n == 1 { format!("1 {unit} ago") } else { format!("{n} {unit}s ago") }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0)
}

pub fn container(c: &ContainerSummary, now: i64) -> Container {
    Container {
        id: short_id(&c.id),
        name: c.name.clone(),
        image: c.image.clone(),
        command: c.command.clone(),
        state: c.state.to_ascii_lowercase(),
        status: c.status.clone(),
        ports: c.ports.iter().map(dapi::Port::display).collect::<Vec<_>>().join(", "),
        created: if c.created > 0 { ago(c.created, now) } else { String::new() },
        labels: c.labels.clone(),
    }
}

/// Everything the panel lists, over the API.
pub fn load_snapshot(client: &Client) -> Result<Snapshot, String> {
    let now = now();
    let containers = client.containers(true).map_err(|e| e.to_string())?;
    let mut images = Vec::new();
    for im in client.images().unwrap_or_default() {
        let size = human_size(im.size);
        let created = if im.created > 0 { ago(im.created, now) } else { String::new() };
        if im.tags.is_empty() {
            images.push(Image {
                id: short_id(&im.id),
                repository: "<none>".into(),
                tag: "<none>".into(),
                size,
                created,
            });
            continue;
        }
        for t in &im.tags {
            let (repo, tag) = dapi::split_tag(t);
            images.push(Image {
                id: short_id(&im.id),
                repository: repo.into(),
                tag: tag.into(),
                size: size.clone(),
                created: created.clone(),
            });
        }
    }
    let volumes = client
        .volumes()
        .unwrap_or_default()
        .into_iter()
        .map(|v| Volume { name: v.name, driver: v.driver, mountpoint: v.mountpoint })
        .collect();
    let networks = client
        .networks()
        .unwrap_or_default()
        .into_iter()
        .map(|n| Network { id: short_id(&n.id), name: n.name, driver: n.driver, scope: n.scope })
        .collect();
    Ok(Snapshot { containers: containers.iter().map(|c| container(c, now)).collect(), images, volumes, networks })
}

pub fn dev_containers(client: &Client) -> Result<Vec<Container>, String> {
    let now = now();
    client
        .containers_labelled("devcontainer.local_folder")
        .map(|l| l.iter().map(|c| container(c, now)).collect())
        .map_err(|e| e.to_string())
}

/// Run a `docker …` operation over the API when it maps onto one; `None` = use the CLI.
pub fn op(client: &Client, args: &[String]) -> Option<Result<String, String>> {
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let done = |r: Result<(), codecraft_containers::Error>, what: &str| r.map(|()| what.to_string()).map_err(|e| e.to_string());
    Some(match a.as_slice() {
        [verb @ ("start" | "stop" | "restart" | "pause" | "unpause" | "kill"), id] => {
            done(client.container_action(id, verb), id)
        }
        ["rm", rest @ ..] => {
            let force = rest.iter().any(|x| *x == "-f" || *x == "--force");
            let volumes = rest.iter().any(|x| *x == "-v" || *x == "--volumes");
            let ids: Vec<&&str> = rest.iter().filter(|x| !x.starts_with('-')).collect();
            let [id] = ids.as_slice() else { return None };
            done(client.remove_container(id, force, volumes), id)
        }
        ["rmi", rest @ ..] | ["image", "rm", rest @ ..] => {
            let force = rest.iter().any(|x| *x == "-f" || *x == "--force");
            let ids: Vec<&&str> = rest.iter().filter(|x| !x.starts_with('-')).collect();
            let [id] = ids.as_slice() else { return None };
            done(client.remove_image(id, force), id)
        }
        ["volume", "rm", name] => done(client.remove_volume(name), name),
        ["network", "rm", id] => done(client.remove_network(id), id),
        ["pull", image] => client.pull_wait(image).map_err(|e| e.to_string()),
        [kind @ ("container" | "image" | "volume" | "network" | "system"), "prune", "-f"] => {
            let what: &[Prune] = match *kind {
                "container" => &[Prune::Containers],
                "image" => &[Prune::Images],
                "volume" => &[Prune::Volumes],
                "network" => &[Prune::Networks],
                _ => &[Prune::Containers, Prune::Networks, Prune::Images, Prune::BuildCache],
            };
            let mut total = 0u64;
            for w in what {
                match client.prune(*w) {
                    Ok(n) => total = total.saturating_add(n),
                    Err(e) => return Some(Err(e.to_string())),
                }
            }
            Ok(format!("Total reclaimed space: {}", human_size(total)))
        }
        _ => return None,
    })
}

/// `docker inspect` over the API, pretty-printed.
pub fn inspect(client: &Client, kind: &str, id: &str) -> Result<String, String> {
    let v = client.inspect(kind, id).map_err(|e| e.to_string())?;
    // `docker inspect` prints a list.
    serde_json::to_string_pretty(&serde_json::Value::Array(vec![v])).map_err(|e| e.to_string())
}

/// Follow a container's log into `tx` as lines until the stream ends or is closed.
pub fn follow_logs(
    stream: dapi::Stream,
    tx: crossbeam_channel::Sender<codecraft_cargo::RunEvent>,
) -> codecraft_containers::http::Closer {
    let dapi::Stream { mut demux, closer } = stream;
    std::thread::spawn(move || {
        let (mut out, mut err) = (Lines::default(), Lines::default());
        let end = loop {
            match demux.next_frame() {
                Ok(Some(f)) => {
                    let lines = if f.stream == 2 { err.push(&f.data) } else { out.push(&f.data) };
                    for l in lines {
                        let ev = if f.stream == 2 {
                            codecraft_cargo::RunEvent::Stderr(l)
                        } else {
                            codecraft_cargo::RunEvent::Stdout(l)
                        };
                        if tx.send(ev).is_err() {
                            return;
                        }
                    }
                }
                Ok(None) => break None,
                Err(e) => break Some(e.to_string()),
            }
        };
        for l in out.finish().into_iter().chain(err.finish()) {
            let _ = tx.send(codecraft_cargo::RunEvent::Stdout(l));
        }
        if let Some(e) = end {
            let _ = tx.send(codecraft_cargo::RunEvent::Error(format!("log stream: {e}")));
        }
        let _ = tx.send(codecraft_cargo::RunEvent::Exited {
            code: None,
            success: true,
            duration: std::time::Duration::ZERO,
        });
    });
    closer
}

/// Watch engine events; each container/image/volume/network change sends `()` on `tx`.
pub fn watch_events(client: &Client, tx: crossbeam_channel::Sender<()>) -> Result<codecraft_containers::http::Closer, String> {
    let dapi::Stream { mut demux, closer } = client.events().map_err(|e| e.to_string())?;
    std::thread::spawn(move || {
        let mut lines = Lines::default();
        while let Ok(Some(f)) = demux.next_frame() {
            for l in lines.push(&f.data) {
                let v: serde_json::Value = serde_json::from_str(&l).unwrap_or(serde_json::Value::Null);
                let ev = codecraft_containers::Event::parse(&v);
                // exec_* and health checks fire constantly and change nothing listed.
                if ev.action.starts_with("exec_") || ev.action.starts_with("health_status") {
                    continue;
                }
                if matches!(ev.kind.as_str(), "container" | "image" | "volume" | "network") && tx.send(()).is_err() {
                    return;
                }
            }
        }
    });
    Ok(closer)
}

/// One sample of each running container (at most [`MAX_STATS`]).
pub fn sample_all(client: &Client, ids: &[String]) -> Vec<(String, Sample)> {
    ids.iter().take(MAX_STATS).filter_map(|id| client.sample(id).ok().map(|s| (id.clone(), s))).collect()
}

/// Turn new samples into stats, using the previous sample of each container for CPU.
pub fn update_stats(
    prev: &mut HashMap<String, Sample>,
    stats: &mut HashMap<String, Stats>,
    samples: Vec<(String, Sample)>,
) {
    let live: std::collections::HashSet<&String> = samples.iter().map(|(id, _)| id).collect();
    stats.retain(|id, _| live.contains(id));
    let mut next = HashMap::new();
    for (id, s) in &samples {
        stats.insert(id.clone(), Stats::between(prev.get(id), s));
        next.insert(id.clone(), *s);
    }
    *prev = next;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rows_look_like_the_cli() {
        assert_eq!(short_id("sha256:15541b430d4e0123"), "15541b430d4e");
        assert_eq!(human_size(71_000_000), "71MB");
        assert_eq!(human_size(1_200_000_000), "1.200GB");
        assert_eq!(human_size(2_000_000_000), "2GB");
        assert_eq!(human_size(512), "512B");
        assert_eq!(human_mem(512 * 1024 * 1024), "512.0MiB");
        assert_eq!(ago(100, 100), "Less than a minute ago");
        assert_eq!(ago(0, 7200), "2 hours ago");
        assert_eq!(ago(0, 86_400), "1 day ago");
        assert_eq!(ago(500, 0), "Less than a minute ago", "clock skew is not negative");
    }

    #[test]
    fn cli_arguments_map_onto_api_calls_or_fall_back() {
        let c = Client::new("/nonexistent.sock");
        let args = |a: &[&str]| a.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        for mapped in [
            &["stop", "web"][..],
            &["rm", "-f", "web"],
            &["rmi", "alpine"],
            &["volume", "rm", "data"],
            &["network", "rm", "n"],
            &["pull", "alpine:3"],
            &["system", "prune", "-f"],
        ] {
            let r = op(&c, &args(mapped));
            assert!(matches!(r, Some(Err(_))), "{mapped:?} goes to the (missing) socket: {r:?}");
        }
        for unmapped in [&["run", "-d", "nginx"][..], &["compose", "up"], &["rm", "a", "b"], &["exec", "x", "sh"]] {
            assert!(op(&c, &args(unmapped)).is_none(), "{unmapped:?} stays on the CLI");
        }
    }

    #[test]
    fn stats_keep_only_running_containers() {
        let mut prev = HashMap::new();
        let mut stats = HashMap::new();
        let s = |cpu, sys| Sample { cpu_total: cpu, system_total: sys, online_cpus: 2, ..Sample::default() };
        update_stats(&mut prev, &mut stats, vec![("a".into(), s(0, 0)), ("b".into(), s(0, 0))]);
        assert_eq!(stats["a"].cpu_percent, 0.0);
        update_stats(&mut prev, &mut stats, vec![("a".into(), s(50, 100))]);
        assert!((stats["a"].cpu_percent - 100.0).abs() < 1e-9);
        assert!(!stats.contains_key("b") && !prev.contains_key("b"), "stopped containers drop out");
    }

    #[test]
    fn modes_choose_the_client() {
        assert!(client_for(&ApiMode::Off, &[], None).is_none());
        let p = PathBuf::from("/tmp/x.sock");
        assert_eq!(client_for(&ApiMode::Socket(p.clone()), &[], None).map(|c| c.socket), Some(p.clone()));
        let eps = vec![Endpoint { name: "orbstack".into(), product: "OrbStack".into(), socket: p.clone(), context: true }];
        assert!(client_for(&ApiMode::Auto, &eps, Some("remote")).is_none(), "an ssh context uses the CLI");
        assert!(client_for(&ApiMode::Auto, &eps, None).is_some());
        assert_eq!(contexts_from(&eps)[0].endpoint, "unix:///tmp/x.sock");
        assert!(discover(&ApiMode::Off).is_empty());
    }
}
