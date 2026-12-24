//! View-model logic with no UI and no I/O: ring buffers, grouping by Compose project, live stats
//! (rates and histories), who uses which image or volume, formatting and the shell command.

use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::time::Instant;

use codecraft_containers::api::{ContainerSummary, Sample, Stats};

/// A bounded FIFO: pushing past the capacity drops the oldest item.
#[derive(Clone, Debug)]
pub struct Ring<T> {
    items: VecDeque<T>,
    cap: usize,
    /// Items dropped because the ring was full.
    pub dropped: u64,
}

impl<T> Ring<T> {
    pub fn new(cap: usize) -> Self {
        Self { items: VecDeque::with_capacity(cap.min(1024)), cap: cap.max(1), dropped: 0 }
    }

    pub fn push(&mut self, item: T) {
        if self.items.len() >= self.cap {
            self.items.pop_front();
            self.dropped = self.dropped.saturating_add(1);
        }
        self.items.push_back(item);
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    pub fn cap(&self) -> usize {
        self.cap
    }

    pub fn get(&self, i: usize) -> Option<&T> {
        self.items.get(i)
    }

    pub fn last(&self) -> Option<&T> {
        self.items.back()
    }

    pub fn iter(&self) -> impl DoubleEndedIterator<Item = &T> + ExactSizeIterator {
        self.items.iter()
    }

    pub fn clear(&mut self) {
        self.items.clear();
    }
}

// ---------------------------------------------------------------- containers

pub const PROJECT_LABEL: &str = "com.docker.compose.project";
pub const SERVICE_LABEL: &str = "com.docker.compose.service";

pub fn label<'a>(c: &'a ContainerSummary, key: &str) -> Option<&'a str> {
    c.labels.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
}

pub fn is_running(c: &ContainerSummary) -> bool {
    c.state == "running" || c.state == "restarting"
}

/// Containers of one Compose project (or the ungrouped ones, `project: None`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Group {
    pub project: Option<String>,
    /// Indices into the container list, sorted by service then name.
    pub members: Vec<usize>,
    pub running: usize,
}

impl Group {
    pub fn title(&self) -> &str {
        self.project.as_deref().unwrap_or("Other containers")
    }
}

/// Group by Compose project (alphabetical), ungrouped containers last. `filter` (case-insensitive)
/// keeps containers whose name, image, project or service contains it.
pub fn group(containers: &[ContainerSummary], filter: &str) -> Vec<Group> {
    let needle = filter.trim().to_lowercase();
    let keep = |c: &ContainerSummary| {
        needle.is_empty()
            || [c.name.as_str(), c.image.as_str(), label(c, PROJECT_LABEL).unwrap_or(""), label(c, SERVICE_LABEL).unwrap_or("")]
                .iter()
                .any(|s| s.to_lowercase().contains(&needle))
    };
    let mut by: HashMap<Option<String>, Vec<usize>> = HashMap::new();
    for (i, c) in containers.iter().enumerate().filter(|(_, c)| keep(c)) {
        by.entry(label(c, PROJECT_LABEL).filter(|p| !p.is_empty()).map(str::to_string)).or_default().push(i);
    }
    let mut groups: Vec<Group> = by
        .into_iter()
        .map(|(project, mut members)| {
            members.sort_by(|&a, &b| {
                let key = |i: usize| {
                    containers.get(i).map(|c| (label(c, SERVICE_LABEL).unwrap_or(&c.name).to_string(), c.name.clone()))
                };
                key(a).cmp(&key(b))
            });
            let running = members.iter().filter(|&&i| containers.get(i).is_some_and(is_running)).count();
            Group { project, members, running }
        })
        .collect();
    groups.sort_by(|a, b| match (&a.project, &b.project) {
        (None, None) => std::cmp::Ordering::Equal,
        (None, Some(_)) => std::cmp::Ordering::Greater,
        (Some(_), None) => std::cmp::Ordering::Less,
        (Some(x), Some(y)) => x.to_lowercase().cmp(&y.to_lowercase()),
    });
    groups
}

/// Host ports published over TCP (deduplicated, sorted): click-to-open candidates.
pub fn http_ports(c: &ContainerSummary) -> Vec<u16> {
    let mut ports: Vec<u16> =
        c.ports.iter().filter(|p| p.kind.is_empty() || p.kind == "tcp").filter_map(|p| p.public).collect();
    ports.sort_unstable();
    ports.dedup();
    ports
}

pub fn port_url(port: u16) -> String {
    format!("http://localhost:{port}")
}

/// Image id → names of the containers created from it.
pub fn image_users(containers: &[ContainerSummary]) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for c in containers.iter().filter(|c| !c.image_id.is_empty()) {
        out.entry(c.image_id.clone()).or_default().push(c.name.clone());
    }
    out
}

/// Volume name → names of the containers that mount it.
pub fn volume_users(containers: &[ContainerSummary]) -> HashMap<String, Vec<String>> {
    let mut out: HashMap<String, Vec<String>> = HashMap::new();
    for c in containers {
        for v in &c.volumes {
            out.entry(v.clone()).or_default().push(c.name.clone());
        }
    }
    out
}

// ---------------------------------------------------------------- live stats

/// Points kept per sparkline (one a second: the last minute).
pub const HISTORY: usize = 60;

/// One container's latest numbers and recent history.
#[derive(Clone, Debug)]
pub struct Live {
    pub stats: Stats,
    /// Bytes/s since the previous sample.
    pub net_rx_rate: f64,
    pub net_tx_rate: f64,
    pub blk_read_rate: f64,
    pub blk_write_rate: f64,
    pub cpu: Ring<f32>,
    pub mem: Ring<f32>,
    /// Network (rx + tx) and block I/O (read + write) bytes/s.
    pub net: Ring<f32>,
    pub blk: Ring<f32>,
    last: Sample,
    at: Instant,
}

/// Live stats of the containers being watched.
#[derive(Debug, Default)]
pub struct StatsBook {
    pub by_id: HashMap<String, Live>,
}

fn rate(prev: u64, cur: u64, secs: f64) -> f64 {
    if secs <= 0.0 { 0.0 } else { cur.saturating_sub(prev) as f64 / secs }
}

impl StatsBook {
    /// Record a sample taken at `at`.
    pub fn record(&mut self, id: &str, sample: Sample, at: Instant) {
        match self.by_id.get_mut(id) {
            Some(live) => {
                let secs = at.saturating_duration_since(live.at).as_secs_f64();
                let stats = Stats::between(Some(&live.last), &sample);
                live.net_rx_rate = rate(live.last.net_rx, sample.net_rx, secs);
                live.net_tx_rate = rate(live.last.net_tx, sample.net_tx, secs);
                live.blk_read_rate = rate(live.last.blk_read, sample.blk_read, secs);
                live.blk_write_rate = rate(live.last.blk_write, sample.blk_write, secs);
                live.stats = stats;
                live.cpu.push(stats.cpu_percent as f32);
                live.mem.push(stats.mem_used as f32);
                live.net.push((live.net_rx_rate + live.net_tx_rate) as f32);
                live.blk.push((live.blk_read_rate + live.blk_write_rate) as f32);
                live.last = sample;
                live.at = at;
            }
            None => {
                let stats = Stats::between(None, &sample);
                let mut mem = Ring::new(HISTORY);
                mem.push(stats.mem_used as f32);
                self.by_id.insert(
                    id.to_string(),
                    Live {
                        stats,
                        net_rx_rate: 0.0,
                        net_tx_rate: 0.0,
                        blk_read_rate: 0.0,
                        blk_write_rate: 0.0,
                        cpu: Ring::new(HISTORY),
                        mem,
                        net: Ring::new(HISTORY),
                        blk: Ring::new(HISTORY),
                        last: sample,
                        at,
                    },
                );
            }
        }
    }

    pub fn get(&self, id: &str) -> Option<&Live> {
        self.by_id.get(id)
    }

    /// Forget containers no longer watched.
    pub fn retain(&mut self, ids: &HashSet<String>) {
        self.by_id.retain(|id, _| ids.contains(id));
    }

    /// Sum of CPU % and memory of the watched containers.
    pub fn totals(&self) -> (f64, u64) {
        self.by_id.values().fold((0.0, 0u64), |(c, m), l| (c + l.stats.cpu_percent, m.saturating_add(l.stats.mem_used)))
    }
}

// ---------------------------------------------------------------- formatting

/// `1.5 GB` (decimal units, like `docker` and Finder).
pub fn bytes(n: u64) -> String {
    const UNITS: [&str; 6] = ["B", "kB", "MB", "GB", "TB", "PB"];
    let mut v = n as f64;
    let mut unit = 0;
    while v >= 1000.0 && unit + 1 < UNITS.len() {
        v /= 1000.0;
        unit += 1;
    }
    let u = UNITS.get(unit).copied().unwrap_or("B");
    if unit == 0 {
        format!("{n} B")
    } else if v < 10.0 {
        format!("{v:.2} {u}")
    } else if v < 100.0 {
        format!("{v:.1} {u}")
    } else {
        format!("{v:.0} {u}")
    }
}

/// Free disk space in GiB with one decimal (`4.0 GiB`), the unit the engine's disk guard and its
/// messages use, so the monitor and the engine never show the same number two ways.
pub fn gib(n: u64) -> String {
    format!("{:.1} GiB", n as f64 / f64::from(1u32 << 30))
}

pub fn rate_text(bytes_per_sec: f64) -> String {
    if !bytes_per_sec.is_finite() || bytes_per_sec < 0.5 {
        return "0 B/s".into();
    }
    format!("{}/s", bytes(bytes_per_sec.min(u64::MAX as f64) as u64))
}

pub fn percent(p: f64) -> String {
    if !p.is_finite() { "–".into() } else if p < 10.0 { format!("{p:.1} %") } else { format!("{p:.0} %") }
}

/// `3d 4h`, `2h 5m`, `4m 10s`, `12s`.
pub fn duration(secs: u64) -> String {
    let (d, h, m, s) = (secs / 86_400, secs / 3600 % 24, secs / 60 % 60, secs % 60);
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else if m > 0 {
        format!("{m}m {s}s")
    } else {
        format!("{s}s")
    }
}

/// The first 12 hex digits of an id (`sha256:` dropped).
pub fn short_id(id: &str) -> &str {
    let id = id.strip_prefix("sha256:").unwrap_or(id);
    id.get(..12).unwrap_or(id)
}

/// Quote for a POSIX shell when needed.
pub fn sh_quote(s: &str) -> String {
    if !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric() || b"-_./:=@+,".contains(&b)) {
        s.to_string()
    } else {
        format!("'{}'", s.replace('\'', r"'\''"))
    }
}

/// `docker --host unix://… exec -it <name> sh -c '…'`: a shell in the container, bash when it has one.
pub fn exec_command(docker: &str, socket: &Path, container: &str) -> String {
    format!(
        "{} --host {} exec -it {} sh -c {}",
        sh_quote(docker),
        sh_quote(&format!("unix://{}", socket.display())),
        sh_quote(container),
        sh_quote("command -v bash >/dev/null && exec bash || exec sh")
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use codecraft_containers::api::Port;

    use super::*;

    fn c(name: &str, project: Option<&str>, service: Option<&str>, state: &str) -> ContainerSummary {
        let mut labels = Vec::new();
        if let Some(p) = project {
            labels.push((PROJECT_LABEL.to_string(), p.to_string()));
        }
        if let Some(s) = service {
            labels.push((SERVICE_LABEL.to_string(), s.to_string()));
        }
        ContainerSummary { id: format!("id-{name}"), name: name.into(), state: state.into(), labels, ..Default::default() }
    }

    #[test]
    fn disk_space_is_shown_in_the_engine_guard_units() {
        assert_eq!(gib(4 << 30), "4.0 GiB");
        assert_eq!(gib(5 << 30), "5.0 GiB");
        assert_eq!(gib(4_600_000_000), "4.3 GiB");
        assert_eq!(gib(0), "0.0 GiB");
    }

    #[test]
    fn rings_drop_the_oldest() {
        let mut r = Ring::new(3);
        for i in 0..5 {
            r.push(i);
        }
        assert_eq!(r.iter().copied().collect::<Vec<_>>(), [2, 3, 4]);
        assert_eq!((r.len(), r.dropped, r.last()), (3, 2, Some(&4)));
        let mut z = Ring::new(0);
        z.push(1);
        z.push(2);
        assert_eq!(z.len(), 1, "a zero capacity still keeps the newest item");
        r.clear();
        assert!(r.is_empty());
    }

    #[test]
    fn containers_group_by_compose_project() {
        let list = vec![
            c("solo", None, None, "exited"),
            c("shop-web-1", Some("shop"), Some("web"), "running"),
            c("shop-db-1", Some("shop"), Some("db"), "running"),
            c("api-1", Some("Alpha"), Some("api"), "exited"),
            c("empty-label", Some(""), None, "running"),
        ];
        let g = group(&list, "");
        let titles: Vec<_> = g.iter().map(Group::title).collect();
        assert_eq!(titles, ["Alpha", "shop", "Other containers"]);
        let shop = &g[1];
        assert_eq!(shop.members.iter().map(|&i| list[i].name.as_str()).collect::<Vec<_>>(), ["shop-db-1", "shop-web-1"]);
        assert_eq!((shop.running, g[2].members.len(), g[2].running), (2, 2, 1));
        let f = group(&list, "WEB");
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].members.len(), 1);
        assert!(group(&list, "nothing matches").is_empty());
        assert!(group(&[], "").is_empty());
    }

    #[test]
    fn ports_and_users() {
        let mut web = c("web", None, None, "running");
        web.ports = vec![
            Port { private: 80, public: Some(8080), ip: "0.0.0.0".into(), kind: "tcp".into() },
            Port { private: 80, public: Some(8080), ip: "::".into(), kind: "tcp".into() },
            Port { private: 53, public: Some(5353), ip: "".into(), kind: "udp".into() },
            Port { private: 443, public: None, ip: "".into(), kind: "tcp".into() },
        ];
        web.image_id = "sha256:1".into();
        web.volumes = vec!["data".into()];
        let mut db = c("db", None, None, "exited");
        db.image_id = "sha256:1".into();
        db.volumes = vec!["data".into(), "logs".into()];
        assert_eq!(http_ports(&web), [8080]);
        assert_eq!(port_url(8080), "http://localhost:8080");
        let list = [web, db];
        assert_eq!(image_users(&list)["sha256:1"], ["web", "db"]);
        let v = volume_users(&list);
        assert_eq!((v["data"].len(), v["logs"].as_slice()), (2, ["db".to_string()].as_slice()));
    }

    #[test]
    fn stats_rates_and_histories() {
        let t0 = Instant::now();
        let mut book = StatsBook::default();
        let s0 = Sample {
            cpu_total: 0,
            system_total: 0,
            online_cpus: 2,
            mem_used: 100,
            mem_limit: 1000,
            net_rx: 1000,
            net_tx: 0,
            blk_read: 0,
            blk_write: 0,
            pids: 1,
        };
        book.record("a", s0, t0);
        assert_eq!(book.get("a").map(|l| l.stats.cpu_percent), Some(0.0), "one sample: no CPU yet");
        let s1 = Sample {
            cpu_total: 1_000_000_000,
            system_total: 2_000_000_000,
            net_rx: 3000,
            blk_write: 4000,
            mem_used: 200,
            ..s0
        };
        book.record("a", s1, t0 + Duration::from_secs(2));
        let l = book.get("a").unwrap();
        assert!((l.stats.cpu_percent - 100.0).abs() < 1e-9, "{}", l.stats.cpu_percent);
        assert!((l.net_rx_rate - 1000.0).abs() < 1e-9 && (l.blk_write_rate - 2000.0).abs() < 1e-9);
        assert_eq!((l.cpu.len(), l.mem.len()), (1, 2));
        // A restarted container's counters go back: rates are 0, never negative.
        book.record("a", Sample { net_rx: 0, ..s0 }, t0 + Duration::from_secs(3));
        assert_eq!(book.get("a").unwrap().net_rx_rate, 0.0);
        // Same instant: no division by zero.
        book.record("a", s1, t0 + Duration::from_secs(3));
        assert!(book.get("a").unwrap().net_rx_rate.is_finite());
        for i in 0..200 {
            book.record("a", s1, t0 + Duration::from_secs(4 + i));
        }
        assert_eq!(book.get("a").unwrap().cpu.len(), HISTORY);
        book.record("b", s0, t0);
        assert_eq!(book.totals().1, 300);
        book.retain(&HashSet::from(["b".to_string()]));
        assert!(book.get("a").is_none() && book.get("b").is_some());
    }

    #[test]
    fn formatting() {
        assert_eq!(bytes(0), "0 B");
        assert_eq!(bytes(999), "999 B");
        assert_eq!(bytes(1_500), "1.50 kB");
        assert_eq!(bytes(52_300_000), "52.3 MB");
        assert_eq!(bytes(5_000_000_000), "5.00 GB");
        assert_eq!(bytes(u64::MAX), "18447 PB", "no panic at the top");
        assert_eq!(rate_text(f64::NAN), "0 B/s");
        assert_eq!(rate_text(2048.0), "2.05 kB/s");
        assert_eq!(percent(2.345), "2.3 %");
        assert_eq!(percent(250.0), "250 %");
        assert_eq!(duration(12), "12s");
        assert_eq!(duration(250), "4m 10s");
        assert_eq!(duration(7500), "2h 5m");
        assert_eq!(duration(3 * 86_400 + 4 * 3600), "3d 4h");
        assert_eq!(short_id("sha256:0123456789abcdef"), "0123456789ab");
        assert_eq!(short_id("abc"), "abc");
    }

    #[test]
    fn shell_commands_are_quoted() {
        assert_eq!(sh_quote("web-1"), "web-1");
        assert_eq!(sh_quote("it's"), r"'it'\''s'");
        assert_eq!(sh_quote(""), "''");
        let cmd = exec_command("/Users/me/My Engine/bin/docker", Path::new("/e/docker.sock"), "shop-web-1");
        assert_eq!(
            cmd,
            "'/Users/me/My Engine/bin/docker' --host unix:///e/docker.sock exec -it shop-web-1 sh -c \
             'command -v bash >/dev/null && exec bash || exec sh'"
        );
    }
}
