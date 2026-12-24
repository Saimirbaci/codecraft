//! The Docker Engine API calls CodeCraft uses (unversioned paths: every engine serves its newest
//! API there, Podman included).

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::Error;
use crate::http::{self, Closer, Exchange, Request, Response};
use crate::stream::{Demux, Frame};

/// Most items kept from one list.
const MAX_ITEMS: usize = 5_000;

/// Percent-encode a query value.
pub fn enc(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || b"-_.~".contains(&b) {
            out.push(char::from(b));
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// A path segment from an id or name (ids never contain `/`; names may not either).
fn seg(id: &str) -> Result<String, Error> {
    if id.is_empty() || id.contains('/') {
        return Err(Error::Invalid(format!("bad id {id:?}")));
    }
    Ok(enc(id))
}

fn s(v: &Value, key: &str) -> String {
    match v.get(key) {
        Some(Value::String(x)) => x.clone(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

fn u(v: &Value, key: &str) -> u64 {
    v.get(key).and_then(Value::as_u64).unwrap_or(0)
}

fn i(v: &Value, key: &str) -> i64 {
    v.get(key).and_then(Value::as_i64).unwrap_or(0)
}

/// A published port.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Port {
    pub private: u16,
    pub public: Option<u16>,
    pub ip: String,
    /// `tcp`, `udp`, `sctp`.
    pub kind: String,
}

impl Port {
    /// `0.0.0.0:8080->80/tcp` or `80/tcp`.
    pub fn display(&self) -> String {
        match self.public {
            Some(p) if self.ip.is_empty() => format!("{p}->{}/{}", self.private, self.kind),
            Some(p) => format!("{}:{p}->{}/{}", self.ip, self.private, self.kind),
            None => format!("{}/{}", self.private, self.kind),
        }
    }
}

/// One row of `GET /containers/json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContainerSummary {
    pub id: String,
    /// Without the leading `/`.
    pub name: String,
    pub image: String,
    pub command: String,
    /// Unix seconds.
    pub created: i64,
    pub state: String,
    pub status: String,
    pub ports: Vec<Port>,
    pub labels: Vec<(String, String)>,
    /// The image's id (`sha256:…`; `image` is the name it was started from).
    #[serde(default)]
    pub image_id: String,
    /// Names of the named volumes it mounts.
    #[serde(default)]
    pub volumes: Vec<String>,
}

fn labels(v: &Value) -> Vec<(String, String)> {
    let mut l: Vec<(String, String)> = v
        .as_object()
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default();
    l.sort();
    l
}

pub fn parse_containers(v: &Value) -> Vec<ContainerSummary> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .take(MAX_ITEMS)
        .map(|c| ContainerSummary {
            id: s(c, "Id"),
            name: c
                .get("Names")
                .and_then(Value::as_array)
                .and_then(|n| n.first())
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim_start_matches('/')
                .to_string(),
            image: s(c, "Image"),
            command: s(c, "Command"),
            created: i(c, "Created"),
            state: s(c, "State"),
            status: s(c, "Status"),
            ports: c
                .get("Ports")
                .and_then(Value::as_array)
                .map(|ps| {
                    ps.iter()
                        .map(|p| Port {
                            private: u16::try_from(u(p, "PrivatePort")).unwrap_or(0),
                            public: u16::try_from(u(p, "PublicPort")).ok().filter(|p| *p != 0),
                            ip: s(p, "IP"),
                            kind: s(p, "Type"),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            labels: c.get("Labels").map(labels).unwrap_or_default(),
            image_id: s(c, "ImageID"),
            volumes: c
                .get("Mounts")
                .and_then(Value::as_array)
                .map(|ms| {
                    ms.iter()
                        .filter(|m| m.get("Type").and_then(Value::as_str) == Some("volume"))
                        .map(|m| s(m, "Name"))
                        .filter(|n| !n.is_empty())
                        .take(256)
                        .collect()
                })
                .unwrap_or_default(),
        })
        .collect()
}

/// One row of `GET /images/json`.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageSummary {
    pub id: String,
    /// `repo:tag` names (empty for a dangling image).
    pub tags: Vec<String>,
    pub size: u64,
    pub created: i64,
}

pub fn parse_images(v: &Value) -> Vec<ImageSummary> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .take(MAX_ITEMS)
        .map(|im| ImageSummary {
            id: s(im, "Id"),
            tags: im
                .get("RepoTags")
                .and_then(Value::as_array)
                .map(|t| t.iter().filter_map(Value::as_str).filter(|t| *t != "<none>:<none>").map(str::to_string).collect())
                .unwrap_or_default(),
            size: u(im, "Size"),
            created: i(im, "Created"),
        })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeSummary {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
}

pub fn parse_volumes(v: &Value) -> Vec<VolumeSummary> {
    let Some(list) = v.get("Volumes").and_then(Value::as_array) else { return Vec::new() };
    list.iter()
        .take(MAX_ITEMS)
        .map(|x| VolumeSummary { name: s(x, "Name"), driver: s(x, "Driver"), mountpoint: s(x, "Mountpoint") })
        .collect()
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct NetworkSummary {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
}

pub fn parse_networks(v: &Value) -> Vec<NetworkSummary> {
    let Some(list) = v.as_array() else { return Vec::new() };
    list.iter()
        .take(MAX_ITEMS)
        .map(|x| NetworkSummary { id: s(x, "Id"), name: s(x, "Name"), driver: s(x, "Driver"), scope: s(x, "Scope") })
        .collect()
}

/// `GET /version` plus the parts of `GET /info` worth showing.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct EngineInfo {
    pub version: String,
    pub api_version: String,
    pub os: String,
    pub arch: String,
    pub kernel: String,
    /// "Docker Engine - Community", "OrbStack", "podman", … (`Platform.Name` / `Components`).
    pub platform: String,
    pub cpus: u64,
    pub memory: u64,
    pub containers_running: u64,
}

/// One sample of `GET /containers/{id}/stats?stream=false&one-shot=true`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Sample {
    pub cpu_total: u64,
    pub system_total: u64,
    pub online_cpus: u64,
    pub mem_used: u64,
    pub mem_limit: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub pids: u64,
    /// Bytes read from and written to block devices (cumulative).
    #[serde(default)]
    pub blk_read: u64,
    #[serde(default)]
    pub blk_write: u64,
}

impl Sample {
    pub fn parse(v: &Value) -> Self {
        let cpu = v.get("cpu_stats").cloned().unwrap_or(Value::Null);
        let usage = cpu.get("cpu_usage").cloned().unwrap_or(Value::Null);
        let online = match u(&cpu, "online_cpus") {
            0 => usage.get("percpu_usage").and_then(Value::as_array).map(|a| a.len() as u64).unwrap_or(1),
            n => n,
        };
        let mem = v.get("memory_stats").cloned().unwrap_or(Value::Null);
        let stats = mem.get("stats").cloned().unwrap_or(Value::Null);
        // What `docker stats` shows: usage minus the page cache (cgroup v2: inactive_file).
        let cache = match u(&stats, "inactive_file") {
            0 => u(&stats, "total_inactive_file").max(u(&stats, "cache")),
            n => n,
        };
        let (mut rx, mut tx) = (0u64, 0u64);
        if let Some(nets) = v.get("networks").and_then(Value::as_object) {
            for n in nets.values() {
                rx = rx.saturating_add(u(n, "rx_bytes"));
                tx = tx.saturating_add(u(n, "tx_bytes"));
            }
        }
        let (mut blk_read, mut blk_write) = (0u64, 0u64);
        if let Some(ios) = v.pointer("/blkio_stats/io_service_bytes_recursive").and_then(Value::as_array) {
            for io in ios.iter().take(1024) {
                let n = u(io, "value");
                match io.get("op").and_then(Value::as_str).map(str::to_ascii_lowercase).as_deref() {
                    Some("read") => blk_read = blk_read.saturating_add(n),
                    Some("write") => blk_write = blk_write.saturating_add(n),
                    _ => {}
                }
            }
        }
        Self {
            blk_read,
            blk_write,
            cpu_total: u(&usage, "total_usage"),
            system_total: u(&cpu, "system_cpu_usage"),
            online_cpus: online.max(1),
            mem_used: u(&mem, "usage").saturating_sub(cache),
            mem_limit: u(&mem, "limit"),
            net_rx: rx,
            net_tx: tx,
            pids: v.get("pids_stats").map(|p| u(p, "current")).unwrap_or(0),
        }
    }
}

/// A container's resource use, as `docker stats` shows it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Stats {
    /// 100 = one CPU busy.
    pub cpu_percent: f64,
    pub mem_used: u64,
    pub mem_limit: u64,
    pub net_rx: u64,
    pub net_tx: u64,
    pub pids: u64,
    #[serde(default)]
    pub blk_read: u64,
    #[serde(default)]
    pub blk_write: u64,
}

impl Stats {
    /// CPU between two samples (0 without a previous one).
    pub fn between(prev: Option<&Sample>, cur: &Sample) -> Self {
        let cpu_percent = prev
            .map(|p| {
                let cpu = cur.cpu_total.saturating_sub(p.cpu_total) as f64;
                let sys = cur.system_total.saturating_sub(p.system_total) as f64;
                if sys > 0.0 { cpu / sys * cur.online_cpus as f64 * 100.0 } else { 0.0 }
            })
            .unwrap_or(0.0);
        Self {
            cpu_percent,
            mem_used: cur.mem_used,
            mem_limit: cur.mem_limit,
            net_rx: cur.net_rx,
            net_tx: cur.net_tx,
            pids: cur.pids,
            blk_read: cur.blk_read,
            blk_write: cur.blk_write,
        }
    }

    pub fn mem_percent(&self) -> f64 {
        if self.mem_limit == 0 { 0.0 } else { self.mem_used as f64 / self.mem_limit as f64 * 100.0 }
    }
}

/// `GET /system/df`: what images, containers, volumes and the build cache take on disk.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DiskUsage {
    /// Sum of the image layers (shared layers counted once).
    pub layers_size: u64,
    pub images: Vec<ImageUsage>,
    pub volumes: Vec<VolumeUsage>,
    /// Container id → writable layer size.
    pub containers: Vec<(String, u64)>,
    pub build_cache: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImageUsage {
    pub id: String,
    pub size: u64,
    pub shared_size: u64,
    /// Containers using it (`-1` from the engine = unknown, kept as `None`).
    pub containers: Option<u64>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct VolumeUsage {
    pub name: String,
    /// Bytes (`None` when the engine did not compute it).
    pub size: Option<u64>,
    /// Containers mounting it (`None` = unknown).
    pub ref_count: Option<u64>,
}

/// A non-negative count, `None` for the engine's `-1` (not computed) or a missing field.
fn known(v: &Value, key: &str) -> Option<u64> {
    v.get(key).and_then(Value::as_i64).and_then(|n| u64::try_from(n).ok())
}

pub fn parse_disk_usage(v: &Value) -> DiskUsage {
    let list = |key: &str| v.get(key).and_then(Value::as_array).map(|a| a.iter().take(MAX_ITEMS).collect::<Vec<_>>()).unwrap_or_default();
    DiskUsage {
        layers_size: u(v, "LayersSize"),
        images: list("Images")
            .into_iter()
            .map(|im| ImageUsage {
                id: s(im, "Id"),
                size: u(im, "Size"),
                shared_size: known(im, "SharedSize").unwrap_or(0),
                containers: known(im, "Containers"),
            })
            .collect(),
        volumes: list("Volumes")
            .into_iter()
            .map(|vol| {
                let usage = vol.get("UsageData").cloned().unwrap_or(Value::Null);
                VolumeUsage { name: s(vol, "Name"), size: known(&usage, "Size"), ref_count: known(&usage, "RefCount") }
            })
            .collect(),
        containers: list("Containers").into_iter().map(|c| (s(c, "Id"), u(c, "SizeRw"))).collect(),
        build_cache: list("BuildCache").into_iter().fold(0u64, |acc, b| acc.saturating_add(u(b, "Size"))),
    }
}

/// An engine event (`GET /events`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    /// `container`, `image`, `volume`, `network`, …
    pub kind: String,
    /// `start`, `die`, `destroy`, `pull`, …
    pub action: String,
    pub id: String,
    pub name: String,
}

impl Event {
    pub fn parse(v: &Value) -> Self {
        let actor = v.get("Actor").cloned().unwrap_or(Value::Null);
        Self {
            kind: s(v, "Type"),
            action: s(v, "Action"),
            id: s(&actor, "ID"),
            name: actor.get("Attributes").map(|a| s(a, "name")).unwrap_or_default(),
        }
    }
}

/// What to prune.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Prune {
    Containers,
    Images,
    Volumes,
    Networks,
    BuildCache,
}

/// A container to create (`POST /containers/create`): the parts sandboxes and runs need.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateSpec {
    pub name: Option<String>,
    pub image: String,
    pub cmd: Vec<String>,
    pub env: Vec<String>,
    pub working_dir: Option<String>,
    pub user: Option<String>,
    /// `host:container[:ro]`.
    pub binds: Vec<String>,
    pub labels: Vec<(String, String)>,
    /// Bytes; 0 = no limit.
    pub memory: u64,
    /// CPUs × 1e9; 0 = no limit.
    pub nano_cpus: u64,
    /// 0 = no limit.
    pub pids_limit: i64,
    /// `none`, `bridge`, a network name; `None` = the engine's default.
    pub network: Option<String>,
    pub read_only_root: bool,
    /// Drop every capability (`--cap-drop ALL`) and forbid gaining privileges.
    pub drop_capabilities: bool,
    /// Forbid gaining privileges (setuid binaries, `sudo`) but keep the default capabilities.
    pub no_new_privileges: bool,
    pub tty: bool,
    pub auto_remove: bool,
    /// `private:public` TCP ports published on 127.0.0.1.
    pub ports: Vec<(u16, u16)>,
}

impl CreateSpec {
    pub fn body(&self) -> Value {
        let mut host = json!({ "Binds": self.binds, "AutoRemove": self.auto_remove, "ReadonlyRootfs": self.read_only_root });
        if self.memory > 0 {
            host["Memory"] = json!(self.memory);
            host["MemorySwap"] = json!(self.memory);
        }
        if self.nano_cpus > 0 {
            host["NanoCpus"] = json!(self.nano_cpus);
        }
        if self.pids_limit > 0 {
            host["PidsLimit"] = json!(self.pids_limit);
        }
        if let Some(n) = &self.network {
            host["NetworkMode"] = json!(n);
        }
        if self.drop_capabilities {
            host["CapDrop"] = json!(["ALL"]);
        }
        if self.drop_capabilities || self.no_new_privileges {
            host["SecurityOpt"] = json!(["no-new-privileges"]);
        }
        let mut exposed = serde_json::Map::new();
        let mut bindings = serde_json::Map::new();
        for (private, public) in &self.ports {
            let key = format!("{private}/tcp");
            exposed.insert(key.clone(), json!({}));
            bindings.insert(key, json!([{ "HostIp": "127.0.0.1", "HostPort": public.to_string() }]));
        }
        if !bindings.is_empty() {
            host["PortBindings"] = Value::Object(bindings);
        }
        let labels: serde_json::Map<String, Value> =
            self.labels.iter().map(|(k, v)| (k.clone(), Value::String(v.clone()))).collect();
        let mut body = json!({
            "Image": self.image,
            "Env": self.env,
            "Labels": labels,
            "Tty": self.tty,
            "OpenStdin": self.tty,
            "HostConfig": host,
        });
        if !self.cmd.is_empty() {
            body["Cmd"] = json!(self.cmd);
        }
        if !exposed.is_empty() {
            body["ExposedPorts"] = Value::Object(exposed);
        }
        if let Some(w) = &self.working_dir {
            body["WorkingDir"] = json!(w);
        }
        if let Some(u) = &self.user {
            body["User"] = json!(u);
        }
        body
    }
}

/// The result of a command run with [`Client::exec`].
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExecOutput {
    pub exit_code: i64,
    pub stdout: String,
    pub stderr: String,
    /// Output beyond the cap was dropped.
    pub truncated: bool,
}

/// A long-lived response (logs, events, pull progress) and the means to stop it.
#[derive(Debug)]
pub struct Stream {
    pub demux: Demux,
    pub closer: Closer,
}

/// A client for one engine socket. Cheap to clone; every call opens its own connection.
#[derive(Clone, Debug)]
pub struct Client {
    pub socket: PathBuf,
    pub timeout: Duration,
}

impl Client {
    pub fn new(socket: impl Into<PathBuf>) -> Self {
        Self { socket: socket.into(), timeout: Duration::from_secs(60) }
    }

    pub fn socket(&self) -> &Path {
        &self.socket
    }

    fn call(&self, method: &str, path: &str, body: Option<&Value>, timeout: Duration) -> Result<Response, Error> {
        let bytes = body.map(|b| b.to_string().into_bytes());
        let mut req = Request::new(method, path);
        req.body = bytes.as_deref();
        req.timeout = Some(timeout);
        let r = http::call(&self.socket, &req)?;
        if r.ok() { Ok(r) } else { Err(api_error(r.status, &r.body)) }
    }

    fn get_json(&self, path: &str) -> Result<Value, Error> {
        let r = self.call("GET", path, None, self.timeout)?;
        serde_json::from_slice(&r.body).map_err(|e| Error::Protocol(format!("{path}: {e}")))
    }

    fn post(&self, path: &str, body: Option<&Value>) -> Result<Response, Error> {
        self.call("POST", path, body, self.timeout)
    }

    fn stream(&self, method: &str, path: &str, body: Option<&Value>) -> Result<Stream, Error> {
        let bytes = body.map(|b| b.to_string().into_bytes());
        let mut req = Request::new(method, path);
        req.body = bytes.as_deref();
        req.timeout = None;
        let Exchange { head, mut body, closer } = http::send(&self.socket, &req)?;
        if !head.ok() {
            let text = body.read_all(64 * 1024).unwrap_or_default();
            return Err(api_error(head.status, &text));
        }
        let mux = head.header("Content-Type").map(|t| t.contains("multiplexed"));
        Ok(Stream { demux: Demux::new(body, mux), closer })
    }

    /// `GET /_ping`: the engine answers.
    pub fn ping(&self) -> Result<(), Error> {
        let mut req = Request::new("GET", "/_ping");
        req.timeout = Some(Duration::from_secs(5));
        let r = http::call(&self.socket, &req)?;
        if r.ok() { Ok(()) } else { Err(api_error(r.status, &r.body)) }
    }

    pub fn info(&self) -> Result<EngineInfo, Error> {
        let v = self.get_json("/version")?;
        let info = self.get_json("/info").unwrap_or(Value::Null);
        Ok(EngineInfo {
            version: s(&v, "Version"),
            api_version: s(&v, "ApiVersion"),
            os: s(&info, "OperatingSystem").chars().take(200).collect::<String>().trim().to_string(),
            arch: s(&v, "Arch"),
            kernel: s(&v, "KernelVersion"),
            platform: v.pointer("/Platform/Name").and_then(Value::as_str).unwrap_or_default().to_string(),
            cpus: u(&info, "NCPU"),
            memory: u(&info, "MemTotal"),
            containers_running: u(&info, "ContainersRunning"),
        })
    }

    pub fn containers(&self, all: bool) -> Result<Vec<ContainerSummary>, Error> {
        Ok(parse_containers(&self.get_json(&format!("/containers/json?all={}", u8::from(all)))?))
    }

    /// Containers with a label (`key` or `key=value`).
    pub fn containers_labelled(&self, label: &str) -> Result<Vec<ContainerSummary>, Error> {
        let filters = json!({ "label": [label] }).to_string();
        Ok(parse_containers(&self.get_json(&format!("/containers/json?all=1&filters={}", enc(&filters)))?))
    }

    pub fn images(&self) -> Result<Vec<ImageSummary>, Error> {
        Ok(parse_images(&self.get_json("/images/json")?))
    }

    pub fn volumes(&self) -> Result<Vec<VolumeSummary>, Error> {
        Ok(parse_volumes(&self.get_json("/volumes")?))
    }

    pub fn networks(&self) -> Result<Vec<NetworkSummary>, Error> {
        Ok(parse_networks(&self.get_json("/networks")?))
    }

    /// `GET /{containers|images|volumes|networks}/{id}[/json]` as JSON.
    pub fn inspect(&self, kind: &str, id: &str) -> Result<Value, Error> {
        let id = seg(id)?;
        let path = match kind {
            "image" => format!("/images/{id}/json"),
            "volume" => format!("/volumes/{id}"),
            "network" => format!("/networks/{id}"),
            _ => format!("/containers/{id}/json"),
        };
        self.get_json(&path)
    }

    /// `start`, `stop`, `restart`, `pause`, `unpause`, `kill`.
    pub fn container_action(&self, id: &str, action: &str) -> Result<(), Error> {
        if !["start", "stop", "restart", "pause", "unpause", "kill"].contains(&action) {
            return Err(Error::Invalid(format!("unknown container action {action:?}")));
        }
        // `stop`/`restart` wait up to the container's grace period (10 s by default).
        let r = self.call("POST", &format!("/containers/{}/{action}", seg(id)?), None, Duration::from_secs(120))?;
        let _ = r;
        Ok(())
    }

    pub fn remove_container(&self, id: &str, force: bool, volumes: bool) -> Result<(), Error> {
        let path = format!("/containers/{}?force={}&v={}", seg(id)?, u8::from(force), u8::from(volumes));
        self.call("DELETE", &path, None, Duration::from_secs(120)).map(|_| ())
    }

    pub fn remove_image(&self, id: &str, force: bool) -> Result<(), Error> {
        let path = format!("/images/{}?force={}", seg(id)?, u8::from(force));
        self.call("DELETE", &path, None, self.timeout).map(|_| ())
    }

    pub fn remove_volume(&self, name: &str) -> Result<(), Error> {
        self.call("DELETE", &format!("/volumes/{}", seg(name)?), None, self.timeout).map(|_| ())
    }

    pub fn remove_network(&self, id: &str) -> Result<(), Error> {
        self.call("DELETE", &format!("/networks/{}", seg(id)?), None, self.timeout).map(|_| ())
    }

    /// Prune; returns the bytes reclaimed.
    pub fn prune(&self, what: Prune) -> Result<u64, Error> {
        let path = match what {
            Prune::Containers => "/containers/prune",
            Prune::Images => "/images/prune",
            Prune::Volumes => "/volumes/prune",
            Prune::Networks => "/networks/prune",
            Prune::BuildCache => "/build/prune",
        };
        let r = self.call("POST", path, None, Duration::from_secs(600))?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        Ok(u(&v, "SpaceReclaimed"))
    }

    /// One stats sample (no streaming, no 1 s wait).
    pub fn sample(&self, id: &str) -> Result<Sample, Error> {
        let v = self.get_json(&format!("/containers/{}/stats?stream=false&one-shot=true", seg(id)?))?;
        Ok(Sample::parse(&v))
    }

    /// Stats every second until closed: one JSON sample per line (parse with [`Sample::parse`]).
    pub fn stats_stream(&self, id: &str) -> Result<Stream, Error> {
        let mut s = self.stream("GET", &format!("/containers/{}/stats?stream=1", seg(id)?), None)?;
        s.demux = s.demux.raw();
        Ok(s)
    }

    /// `GET /system/df` (the engine walks every volume: can take seconds on big ones).
    pub fn disk_usage(&self) -> Result<DiskUsage, Error> {
        Ok(parse_disk_usage(&self.get_json("/system/df")?))
    }

    /// Follow a container's log (`tail` lines first).
    pub fn logs(&self, id: &str, tail: usize, follow: bool) -> Result<Stream, Error> {
        let path = format!(
            "/containers/{}/logs?stdout=1&stderr=1&follow={}&tail={tail}",
            seg(id)?,
            u8::from(follow)
        );
        self.stream("GET", &path, None)
    }

    /// Engine events (one JSON object per line).
    pub fn events(&self) -> Result<Stream, Error> {
        let mut s = self.stream("GET", "/events", None)?;
        s.demux = s.demux.raw();
        Ok(s)
    }

    /// Pull `image` (`name[:tag]`); progress is JSON lines.
    pub fn pull(&self, image: &str) -> Result<Stream, Error> {
        let (name, tag) = split_tag(image);
        let path = format!("/images/create?fromImage={}&tag={}", enc(name), enc(tag));
        let mut s = self.stream("POST", &path, None)?;
        s.demux = s.demux.raw();
        Ok(s)
    }

    /// Pull and wait; returns the last status line, or the error the engine reported.
    pub fn pull_wait(&self, image: &str) -> Result<String, Error> {
        let mut st = self.pull(image)?;
        let mut last = String::new();
        let mut lines = crate::stream::Lines::default();
        while let Some(frame) = st.demux.next_frame()? {
            for line in lines.push(&frame.data) {
                let v: Value = serde_json::from_str(&line).unwrap_or(Value::Null);
                if let Some(e) = v.get("error").and_then(Value::as_str) {
                    return Err(Error::Api { status: 500, message: e.to_string() });
                }
                if let Some(status) = v.get("status").and_then(Value::as_str) {
                    last = status.to_string();
                }
            }
        }
        Ok(last)
    }

    pub fn image_exists(&self, image: &str) -> Result<bool, Error> {
        match self.call("GET", &format!("/images/{}/json", enc(image)), None, self.timeout) {
            Ok(_) => Ok(true),
            Err(Error::Api { status: 404, .. }) => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Create a container; returns its id.
    pub fn create(&self, spec: &CreateSpec) -> Result<String, Error> {
        let path = match &spec.name {
            Some(n) => format!("/containers/create?name={}", enc(n)),
            None => "/containers/create".to_string(),
        };
        let r = self.post(&path, Some(&spec.body()))?;
        let v: Value = serde_json::from_slice(&r.body).map_err(|e| Error::Protocol(e.to_string()))?;
        let id = s(&v, "Id");
        if id.is_empty() { Err(Error::Protocol("the engine returned no container id".into())) } else { Ok(id) }
    }

    /// Run `cmd` in a running container and collect its output (at most `cap` bytes per stream).
    pub fn exec(
        &self,
        id: &str,
        cmd: &[String],
        env: &[String],
        workdir: Option<&str>,
        stdin: Option<&[u8]>,
        cap: usize,
    ) -> Result<ExecOutput, Error> {
        let mut body = json!({
            "Cmd": cmd,
            "Env": env,
            "AttachStdout": true,
            "AttachStderr": true,
            "AttachStdin": stdin.is_some(),
            "Tty": false,
        });
        if let Some(w) = workdir {
            body["WorkingDir"] = json!(w);
        }
        let r = self.post(&format!("/containers/{}/exec", seg(id)?), Some(&body))?;
        let v: Value = serde_json::from_slice(&r.body).map_err(|e| Error::Protocol(e.to_string()))?;
        let exec_id = s(&v, "Id");
        if exec_id.is_empty() {
            return Err(Error::Protocol("the engine returned no exec id".into()));
        }
        let start = json!({ "Detach": false, "Tty": false }).to_string().into_bytes();
        let mut req = Request::new("POST", "");
        let path = format!("/exec/{}/start", seg(&exec_id)?);
        req.path = &path;
        req.body = Some(&start);
        req.upgrade = true;
        req.timeout = None;
        let Exchange { head, mut body, closer } = http::send(&self.socket, &req)?;
        if !head.ok() {
            let text = body.read_all(64 * 1024).unwrap_or_default();
            return Err(api_error(head.status, &text));
        }
        let mut w = http::Writer::from_closer(&closer);
        if let Some(input) = stdin {
            w.write_all(input)?;
        }
        w.finish();
        let mut demux = Demux::new(body, Some(true));
        let mut out = ExecOutput::default();
        let (mut so, mut se) = (Vec::new(), Vec::new());
        while let Some(Frame { stream, data }) = demux.next_frame()? {
            let buf = if stream == 2 { &mut se } else { &mut so };
            let room = cap.saturating_sub(buf.len());
            if data.len() > room {
                out.truncated = true;
            }
            buf.extend_from_slice(data.get(..room.min(data.len())).unwrap_or_default());
        }
        out.stdout = String::from_utf8_lossy(&so).into_owned();
        out.stderr = String::from_utf8_lossy(&se).into_owned();
        let info = self.get_json(&format!("/exec/{}/json", seg(&exec_id)?))?;
        out.exit_code = i(&info, "ExitCode");
        Ok(out)
    }

    /// Wait for a container to stop; returns its exit code.
    pub fn wait(&self, id: &str, timeout: Duration) -> Result<i64, Error> {
        let r = self.call("POST", &format!("/containers/{}/wait", seg(id)?), None, timeout)?;
        let v: Value = serde_json::from_slice(&r.body).unwrap_or(Value::Null);
        Ok(i(&v, "StatusCode"))
    }

    /// A container's whole output so far (stdout and stderr interleaved), at most `cap` bytes.
    pub fn output(&self, id: &str, cap: usize) -> Result<String, Error> {
        let mut st = self.logs(id, usize::MAX, false)?;
        let mut out = Vec::new();
        while let Some(f) = st.demux.next_frame()? {
            let room = cap.saturating_sub(out.len());
            out.extend_from_slice(f.data.get(..room.min(f.data.len())).unwrap_or_default());
        }
        Ok(String::from_utf8_lossy(&out).into_owned())
    }
}

/// `name[:tag]` → (`name`, `tag`), `latest` by default; a registry port is not a tag.
pub fn split_tag(image: &str) -> (&str, &str) {
    if image.contains('@') {
        return (image, "");
    }
    match image.rsplit_once(':') {
        Some((name, tag)) if !tag.contains('/') => (name, tag),
        _ => (image, "latest"),
    }
}

fn api_error(status: u16, body: &[u8]) -> Error {
    let message = serde_json::from_slice::<Value>(body)
        .ok()
        .and_then(|v| v.get("message").and_then(Value::as_str).map(str::to_string))
        .unwrap_or_else(|| String::from_utf8_lossy(body).trim().chars().take(500).collect());
    Error::Api { status, message }
}

/// Read a whole stream's text (tests and small outputs).
pub fn read_text(r: &mut impl Read, cap: u64) -> String {
    let mut out = Vec::new();
    let _ = r.take(cap).read_to_end(&mut out);
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lists_parse_from_engine_json() {
        let v: Value = serde_json::from_str(
            r#"[{"Id":"abc","Names":["/web"],"Image":"nginx","Command":"nginx -g","Created":1700000000,
                "State":"running","Status":"Up 2 minutes",
                "Ports":[{"IP":"0.0.0.0","PrivatePort":80,"PublicPort":8080,"Type":"tcp"},{"PrivatePort":443,"Type":"tcp"}],
                "Labels":{"com.docker.compose.project":"site"}},
               {"Id":"def"}, 7]"#,
        )
        .unwrap();
        let c = parse_containers(&v);
        assert_eq!(c.len(), 3, "odd rows become empty rows, never a failure");
        assert_eq!(c[0].name, "web");
        assert_eq!(c[0].ports[0].display(), "0.0.0.0:8080->80/tcp");
        assert_eq!(c[0].ports[1].display(), "443/tcp");
        assert_eq!(c[0].labels, [("com.docker.compose.project".to_string(), "site".to_string())]);
        let m = parse_containers(&json!([{"Id":"a","ImageID":"sha256:9","Mounts":[
            {"Type":"volume","Name":"pgdata"},{"Type":"bind","Source":"/x"},{"Type":"volume"}]}]));
        assert_eq!((m[0].image_id.as_str(), m[0].volumes.as_slice()), ("sha256:9", ["pgdata".to_string()].as_slice()));
        assert!(parse_containers(&json!({"not": "a list"})).is_empty());

        let im = parse_images(&json!([{"Id":"sha256:1","RepoTags":["rust:1","<none>:<none>"],"Size":10,"Created":5}]));
        assert_eq!(im[0].tags, ["rust:1"]);
        let vol = parse_volumes(&json!({"Volumes":[{"Name":"data","Driver":"local","Mountpoint":"/v"}]}));
        assert_eq!(vol[0].name, "data");
        let net = parse_networks(&json!([{"Id":"n1","Name":"bridge","Driver":"bridge","Scope":"local"}]));
        assert_eq!(net[0].driver, "bridge");
    }

    #[test]
    fn stats_match_docker_stats() {
        let a = Sample::parse(&json!({
            "cpu_stats": {"cpu_usage": {"total_usage": 1_000_000_000u64}, "system_cpu_usage": 10_000_000_000u64, "online_cpus": 4},
            "memory_stats": {"usage": 300, "limit": 1000, "stats": {"inactive_file": 100}},
            "networks": {"eth0": {"rx_bytes": 5, "tx_bytes": 7}, "eth1": {"rx_bytes": 1, "tx_bytes": 1}},
            "pids_stats": {"current": 3}
        }));
        assert_eq!((a.mem_used, a.mem_limit, a.net_rx, a.net_tx, a.pids, a.online_cpus), (200, 1000, 6, 8, 3, 4));
        let b = Sample { cpu_total: 1_500_000_000, system_total: 12_000_000_000, ..a };
        let st = Stats::between(Some(&a), &b);
        assert!((st.cpu_percent - 100.0).abs() < 1e-9, "0.5 s of 2 s across 4 CPUs = one CPU");
        assert!((st.mem_percent() - 20.0).abs() < 1e-9);
        assert_eq!(Stats::between(None, &b).cpu_percent, 0.0);
        assert_eq!(Stats::between(Some(&b), &a).cpu_percent, 0.0, "counters going back are not negative");
        assert_eq!(Sample::parse(&Value::Null).online_cpus, 1);
        let io = Sample::parse(&json!({"blkio_stats": {"io_service_bytes_recursive": [
            {"major":8,"op":"read","value":10},{"op":"Read","value":5},{"op":"write","value":7},{"op":"total","value":99}]}}));
        assert_eq!((io.blk_read, io.blk_write), (15, 7));
        assert_eq!(Sample::parse(&json!({"blkio_stats": {"io_service_bytes_recursive": null}})).blk_read, 0);
    }

    #[test]
    fn disk_usage_parses_and_unknowns_stay_unknown() {
        let d = parse_disk_usage(&json!({
            "LayersSize": 1000,
            "Images": [{"Id":"sha256:1","Size":600,"SharedSize":100,"Containers":2},{"Id":"sha256:2","Size":5,"SharedSize":-1,"Containers":-1}],
            "Volumes": [{"Name":"pg","UsageData":{"Size":4096,"RefCount":1}},{"Name":"x","UsageData":{"Size":-1,"RefCount":-1}},{"Name":"y"}],
            "Containers": [{"Id":"c1","SizeRw":12}],
            "BuildCache": [{"Size":3},{"Size":4}]
        }));
        assert_eq!(d.layers_size, 1000);
        assert_eq!(d.images[0].containers, Some(2));
        assert_eq!((d.images[1].containers, d.images[1].shared_size), (None, 0));
        assert_eq!((d.volumes[0].size, d.volumes[0].ref_count), (Some(4096), Some(1)));
        assert_eq!((d.volumes[1].size, d.volumes[2].size), (None, None));
        assert_eq!(d.containers, [("c1".to_string(), 12)]);
        assert_eq!(d.build_cache, 7);
        assert_eq!(parse_disk_usage(&json!("nonsense")), DiskUsage::default());
    }

    #[test]
    fn create_specs_lock_a_sandbox_down() {
        let spec = CreateSpec {
            image: "rust:1".into(),
            cmd: vec!["sleep".into(), "infinity".into()],
            binds: vec!["/w:/work".into()],
            memory: 1 << 30,
            nano_cpus: 2_000_000_000,
            pids_limit: 512,
            network: Some("none".into()),
            drop_capabilities: true,
            read_only_root: true,
            ports: vec![(80, 8080)],
            labels: vec![("codecraft.sandbox".into(), "1".into())],
            ..CreateSpec::default()
        };
        let b = spec.body();
        assert_eq!(b["HostConfig"]["NetworkMode"], "none");
        assert_eq!(b["HostConfig"]["CapDrop"], json!(["ALL"]));
        assert_eq!(b["HostConfig"]["Memory"], json!(1u64 << 30));
        assert_eq!(b["HostConfig"]["PortBindings"]["80/tcp"][0]["HostIp"], "127.0.0.1");
        assert_eq!(b["Labels"]["codecraft.sandbox"], "1");
        assert_eq!(b["Cmd"], json!(["sleep", "infinity"]));
        assert!(CreateSpec::default().body()["HostConfig"].get("Memory").is_none());
    }

    #[test]
    fn names_and_query_values() {
        assert_eq!(split_tag("rust:1.80"), ("rust", "1.80"));
        assert_eq!(split_tag("localhost:5000/app"), ("localhost:5000/app", "latest"));
        assert_eq!(split_tag("alpine"), ("alpine", "latest"));
        assert_eq!(split_tag("a@sha256:00"), ("a@sha256:00", ""));
        assert_eq!(enc("label=a b/c"), "label%3Da%20b%2Fc");
        assert!(seg("../x").is_err() && seg("").is_err());
        assert_eq!(api_error(404, br#"{"message":"No such container: x"}"#).to_string(), "No such container: x (404)");
    }
}
