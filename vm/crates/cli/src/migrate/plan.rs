//! Planning: what the source has, what the target already has, what will be copied, skipped or
//! refused, and whether the host has room. Planning only sends `GET` requests.

use std::collections::{BTreeMap, BTreeSet, HashMap};

use serde_json::{Value, json};

use super::api::{Api, query, seg};
use super::state::State;
use super::{Kind, Options};

/// Label on helper containers this tool creates (on either side).
pub const HELPER_LABEL: &str = "dev.codecraft.migrate";
pub const COMPOSE_PROJECT: &str = "com.docker.compose.project";
/// Free host disk that must remain after the copy.
pub const HOST_RESERVE: u64 = 5 * 1024 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Action {
    /// Copy data (images, volumes).
    Copy,
    /// Recreate without data (networks, containers, bind-backed volumes).
    Create,
    Skip,
    Blocked,
}

impl Action {
    pub fn as_str(self) -> &'static str {
        match self {
            Action::Copy => "copy",
            Action::Create => "create",
            Action::Skip => "skip",
            Action::Blocked => "blocked",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Item {
    pub kind: Kind,
    pub name: String,
    pub action: Action,
    pub reason: Option<String>,
    pub size: Option<u64>,
    pub project: Option<String>,
    /// Image: `{id, names}`; volume: the volume object; network: its inspect; container: its
    /// inspect.
    pub data: Value,
}

impl Item {
    pub fn to_json(&self) -> Value {
        let mut v = json!({"kind": self.kind.as_str(), "name": self.name, "action": self.action.as_str()});
        if let Some(r) = &self.reason {
            v["reason"] = json!(r);
        }
        if let Some(s) = self.size {
            v["size_bytes"] = json!(s);
        }
        if let Some(p) = &self.project {
            v["project"] = json!(p);
        }
        v
    }
}

#[derive(Debug, Clone, Default)]
pub struct Plan {
    pub items: Vec<Item>,
    pub estimated_bytes: u64,
    pub host_free: Option<u64>,
    pub guest_free: Option<u64>,
    /// Why the migration must not run (volumes in use, not enough disk).
    pub refusal: Option<String>,
    /// Running source containers to stop first (`--stop-source`): (id, name).
    pub to_stop: Vec<(String, String)>,
}

impl Plan {
    pub fn to_json(&self, source: &str, target: &str) -> Value {
        let mut v = json!({
            "event": "plan",
            "source": format!("unix://{source}"),
            "target": format!("unix://{target}"),
            "items": self.items.iter().map(Item::to_json).collect::<Vec<_>>(),
            "estimated_bytes": self.estimated_bytes,
            "host_free_bytes": self.host_free,
            "guest_free_bytes": self.guest_free,
            "ok": self.refusal.is_none(),
            "to_stop": self.to_stop.iter().map(|(_, n)| n.clone()).collect::<Vec<_>>(),
        });
        if let Some(r) = &self.refusal {
            v["refusal"] = json!(r);
        }
        v
    }
}

/// Everything listed from one engine.
#[derive(Debug, Clone, Default)]
pub struct Inventory {
    pub info: Value,
    pub images: Vec<Value>,
    /// `/containers/json?all=1` summaries (helpers excluded).
    pub containers: Vec<Value>,
    pub volumes: Vec<Value>,
    pub networks: Vec<Value>,
    /// Volume name → (size, ref count) from `/system/df` (size -1 = unknown → `None`).
    pub volume_usage: HashMap<String, (Option<u64>, i64)>,
}

fn arr(v: &Value) -> Vec<Value> {
    v.as_array().cloned().unwrap_or_default()
}

pub fn s<'a>(v: &'a Value, k: &str) -> &'a str {
    v.get(k).and_then(Value::as_str).unwrap_or_default()
}

pub fn container_name(c: &Value) -> String {
    // Summaries have `Names: ["/x"]`, inspects `Name: "/x"`.
    let n = c
        .get("Name")
        .and_then(Value::as_str)
        .or_else(|| c.get("Names").and_then(Value::as_array).and_then(|a| a.first()).and_then(Value::as_str));
    n.unwrap_or_default().trim_start_matches('/').to_string()
}

pub fn labels(v: &Value) -> BTreeMap<String, String> {
    v.get("Labels")
        .and_then(Value::as_object)
        .map(|m| m.iter().map(|(k, v)| (k.clone(), v.as_str().unwrap_or_default().to_string())).collect())
        .unwrap_or_default()
}

pub fn is_helper(c: &Value) -> bool {
    labels(c).contains_key(HELPER_LABEL)
}

pub fn is_running(c: &Value) -> bool {
    matches!(s(c, "State"), "running" | "paused" | "restarting")
}

/// Named volumes a container summary or inspect mounts.
pub fn volume_mounts(c: &Value) -> Vec<String> {
    arr(c.get("Mounts").unwrap_or(&Value::Null))
        .iter()
        .filter(|m| s(m, "Type") == "volume")
        .map(|m| s(m, "Name").to_string())
        .filter(|n| !n.is_empty())
        .collect()
}

pub fn container_networks(c: &Value) -> Vec<String> {
    c.pointer("/NetworkSettings/Networks")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default()
}

pub fn is_builtin_network(name: &str) -> bool {
    matches!(name, "bridge" | "host" | "none")
}

/// Tags of an image summary without the `<none>` placeholders.
pub fn image_tags(img: &Value) -> Vec<String> {
    arr(img.get("RepoTags").unwrap_or(&Value::Null))
        .iter()
        .filter_map(Value::as_str)
        .filter(|t| !t.contains("<none>"))
        .map(str::to_string)
        .collect()
}

impl Inventory {
    pub fn load(api: &Api) -> Result<Self, String> {
        let info = api.get("/info")?;
        let images = arr(&api.get("/images/json")?);
        let containers = arr(&api.get(&format!("/containers/json{}", query(&[("all", "1")])))?)
            .into_iter()
            .filter(|c| !is_helper(c))
            .collect();
        let volumes = arr(api.get("/volumes")?.get("Volumes").unwrap_or(&Value::Null));
        let networks = arr(&api.get("/networks")?);
        let df = api.get(&format!("/system/df{}", query(&[("type", "volume")])))?;
        let volume_usage = arr(df.get("Volumes").unwrap_or(&Value::Null))
            .iter()
            .map(|v| {
                let size = v.pointer("/UsageData/Size").and_then(Value::as_i64).unwrap_or(-1);
                let refs = v.pointer("/UsageData/RefCount").and_then(Value::as_i64).unwrap_or(-1);
                (s(v, "Name").to_string(), (u64::try_from(size).ok(), refs))
            })
            .collect();
        Ok(Self { info, images, containers, volumes, networks, volume_usage })
    }

    pub fn volume(&self, name: &str) -> Option<&Value> {
        self.volumes.iter().find(|v| s(v, "Name") == name)
    }

    pub fn network(&self, name: &str) -> Option<&Value> {
        self.networks.iter().find(|n| s(n, "Name") == name)
    }

    pub fn container_by_name(&self, name: &str) -> Option<&Value> {
        self.containers.iter().find(|c| container_name(c) == name)
    }

    pub fn image_by_id(&self, id: &str) -> Option<&Value> {
        self.images.iter().find(|i| s(i, "Id") == id)
    }

    pub fn has_tag(&self, tag: &str) -> bool {
        self.images.iter().any(|i| image_tags(i).iter().any(|t| t == tag))
    }
}

/// Host facts the plan needs (measured by the caller; tests pass their own).
#[derive(Debug, Clone, Default)]
pub struct HostFacts {
    /// Free bytes on the filesystem holding the engine's disks.
    pub host_free: Option<u64>,
    /// Free bytes on the engine's data disk.
    pub guest_free: Option<u64>,
    /// `arm64` or `amd64`.
    pub arch: String,
}

pub fn host_arch() -> String {
    match std::env::consts::ARCH {
        "aarch64" => "arm64".into(),
        "x86_64" => "amd64".into(),
        other => other.into(),
    }
}

/// Builds the plan. `src`/`dst` are the two engines (only `GET`s are sent).
pub fn build(
    src: &Api,
    source: &Inventory,
    target: &Inventory,
    opts: &Options,
    state: &State,
    facts: &HostFacts,
) -> Result<Plan, String> {
    let filtered = !opts.projects.is_empty() || !opts.volumes.is_empty();
    let in_projects = |v: &Value| opts.projects.iter().any(|p| labels(v).get(COMPOSE_PROJECT) == Some(p));
    let want = |k: Kind| opts.only.is_none_or(|o| o == k);

    // Selection.
    let containers: Vec<&Value> = source.containers.iter().filter(|c| !filtered || in_projects(c)).collect();
    let mut volume_names: BTreeSet<String> = BTreeSet::new();
    if filtered {
        volume_names.extend(opts.volumes.iter().cloned());
        for c in &containers {
            volume_names.extend(volume_mounts(c));
        }
        for v in &source.volumes {
            if in_projects(v) {
                volume_names.insert(s(v, "Name").to_string());
            }
        }
    } else {
        volume_names.extend(source.volumes.iter().map(|v| s(v, "Name").to_string()));
    }
    let mut network_names: BTreeSet<String> = BTreeSet::new();
    for c in &containers {
        network_names.extend(container_networks(c).into_iter().filter(|n| !is_builtin_network(n)));
    }
    for n in &source.networks {
        let name = s(n, "Name");
        if !is_builtin_network(name) && (!filtered || in_projects(n)) {
            network_names.insert(name.to_string());
        }
    }
    let mut image_ids: BTreeSet<String> = BTreeSet::new();
    for c in &containers {
        image_ids.insert(s(c, "ImageID").to_string());
    }
    if !filtered {
        for i in &source.images {
            if !image_tags(i).is_empty() {
                image_ids.insert(s(i, "Id").to_string());
            }
        }
    }
    image_ids.remove("");

    let mut plan = Plan { host_free: facts.host_free, guest_free: facts.guest_free, ..Plan::default() };

    // Images.
    let mut skipped_images: HashMap<String, String> = HashMap::new();
    for id in &image_ids {
        // Intermediate build images are not in `/images/json`; inspect finds them.
        let (status, inspect, _) = src.call("GET", &format!("/images/{}/json", seg(id)), None)?;
        if status != 200 {
            skipped_images.insert(id.clone(), "image no longer on the source".into());
            continue;
        }
        let img = source.image_by_id(id).unwrap_or(&inspect);
        let tags = image_tags(img);
        let name = tags.first().cloned().unwrap_or_else(|| short_id(id));
        let size = img.get("Size").and_then(Value::as_u64);
        let arch = s(&inspect, "Architecture");
        let (action, reason) = if !arch.is_empty() && arch != facts.arch {
            let r = format!("linux/{arch} image; only linux/{} images run on this engine (no Rosetta)", facts.arch);
            skipped_images.insert(id.clone(), r.clone());
            (Action::Skip, Some(r))
        } else if state.images.get(id).is_some_and(|t| target.image_by_id(t).is_some()) {
            (Action::Skip, Some("already migrated".into()))
        } else if !tags.is_empty() && tags.iter().all(|t| target.has_tag(t)) {
            (Action::Skip, Some("already on the target".into()))
        } else if target.image_by_id(id).is_some() {
            (Action::Skip, Some("already on the target (same id)".into()))
        } else {
            (Action::Copy, None)
        };
        if want(Kind::Image) {
            plan.items.push(Item {
                kind: Kind::Image,
                name,
                action,
                reason,
                size,
                project: None,
                data: json!({"id": id, "names": if tags.is_empty() { vec![id.clone()] } else { tags }}),
            });
        }
    }

    // Networks.
    for name in &network_names {
        let Some(net) = source.network(name) else { continue };
        let (action, reason) = if target.network(name).is_some() {
            (
                Action::Skip,
                Some(
                    if state.networks.contains_key(name) { "already migrated" } else { "exists on the target" }.into(),
                ),
            )
        } else if s(net, "Driver") != "bridge" {
            (Action::Blocked, Some(format!("network driver {:?} is not supported", s(net, "Driver"))))
        } else {
            (Action::Create, None)
        };
        if want(Kind::Network) {
            let full = src.get(&format!("/networks/{}", seg(s(net, "Id"))))?;
            plan.items.push(Item {
                kind: Kind::Network,
                name: name.clone(),
                action,
                reason,
                size: None,
                project: labels(net).get(COMPOSE_PROJECT).cloned(),
                data: full,
            });
        }
    }

    // Volumes.
    let mut in_use: Vec<String> = Vec::new();
    let mut stop: BTreeMap<String, String> = BTreeMap::new();
    let mut volume_ok: HashMap<String, bool> = HashMap::new();
    for name in &volume_names {
        let Some(vol) = source.volume(name) else {
            if want(Kind::Volume) {
                plan.items.push(Item {
                    kind: Kind::Volume,
                    name: name.clone(),
                    action: Action::Blocked,
                    reason: Some("no such volume on the source".into()),
                    size: None,
                    project: None,
                    data: Value::Null,
                });
            }
            volume_ok.insert(name.clone(), false);
            continue;
        };
        let size = source.volume_usage.get(name).and_then(|u| u.0);
        let vs = state.volumes.get(name);
        let opts_map = vol.get("Options").and_then(Value::as_object);
        let bind_backed = opts_map.is_some_and(|o| o.contains_key("device"));
        let users: Vec<&Value> =
            source.containers.iter().filter(|c| is_running(c) && volume_mounts(c).iter().any(|v| v == name)).collect();
        let (mut action, mut reason) = if s(vol, "Driver") != "local" {
            (Action::Blocked, Some(format!("volume driver {:?} is not supported", s(vol, "Driver"))))
        } else if target.volume(name).is_some() {
            let usage = target.volume_usage.get(name).copied();
            if vs.is_some_and(|v| v.done) {
                (Action::Skip, Some("already migrated".into()))
            } else if vs.is_some_and(|v| v.created) {
                (Action::Copy, Some("resuming: an interrupted copy is replaced".into()))
            } else if usage.is_some_and(|(sz, refs)| sz == Some(0) && refs == 0) && !bind_backed {
                (Action::Copy, Some("exists on the target but is empty and unused; replaced".into()))
            } else {
                (Action::Skip, Some("exists on the target and is not empty or in use (never overwritten)".into()))
            }
        } else if bind_backed {
            let dev = opts_map.and_then(|o| o.get("device")).and_then(Value::as_str).unwrap_or_default();
            (Action::Create, Some(format!("bind-backed volume (device {dev}): recreated, data stays in place")))
        } else {
            (Action::Copy, None)
        };
        if action == Action::Copy && !users.is_empty() && want(Kind::Volume) {
            let names: Vec<String> = users.iter().map(|c| container_name(c)).collect();
            if opts.stop_source {
                for c in &users {
                    stop.insert(s(c, "Id").to_string(), container_name(c));
                }
                reason = Some(format!("source container(s) {} will be stopped first", names.join(", ")));
            } else {
                in_use.push(format!("{name} (used by {})", names.join(", ")));
                action = Action::Blocked;
                reason = Some(format!("in use by running source container(s): {}", names.join(", ")));
            }
        }
        volume_ok.insert(name.clone(), action != Action::Blocked);
        if want(Kind::Volume) {
            plan.items.push(Item {
                kind: Kind::Volume,
                name: name.clone(),
                action,
                reason,
                size,
                project: labels(vol).get(COMPOSE_PROJECT).cloned(),
                data: vol.clone(),
            });
        }
    }

    // Containers.
    if want(Kind::Container) {
        for c in &containers {
            let name = container_name(c);
            let id = s(c, "Id");
            let mut blockers = Vec::new();
            if let Some(r) = skipped_images.get(s(c, "ImageID")) {
                blockers.push(format!("its image is not migrated: {r}"));
            }
            for v in volume_mounts(c) {
                let ok =
                    target.volume(&v).is_some() || (want(Kind::Volume) && volume_ok.get(&v).copied().unwrap_or(false));
                if !ok {
                    blockers.push(format!("volume {v} is not migrated"));
                }
            }
            let (action, reason) = if target.container_by_name(&name).is_some() {
                (
                    Action::Skip,
                    Some(
                        if state.containers.contains_key(&name) {
                            "already migrated"
                        } else {
                            "a container with this name exists on the target"
                        }
                        .into(),
                    ),
                )
            } else if !blockers.is_empty() {
                (Action::Blocked, Some(blockers.join("; ")))
            } else {
                (Action::Create, Some("created, not started".into()))
            };
            let inspect = if action == Action::Create {
                src.get(&format!("/containers/{}/json", seg(id)))?
            } else {
                (*c).clone()
            };
            plan.items.push(Item {
                kind: Kind::Container,
                name,
                action,
                reason,
                size: None,
                project: labels(c).get(COMPOSE_PROJECT).cloned(),
                data: inspect,
            });
        }
    }

    plan.to_stop = stop.into_iter().collect();
    plan.estimated_bytes = plan.items.iter().filter(|i| i.action == Action::Copy).filter_map(|i| i.size).sum();

    // Refusals.
    let mut refusals = Vec::new();
    if !in_use.is_empty() {
        refusals.push(format!(
            "volumes in use by running source containers: {}. Stop those containers (e.g. `docker compose stop` in \
             the project) or rerun with --stop-source (stops them, never removes or restarts them), or leave the \
             volumes out with --project/--volume.",
            in_use.join(", ")
        ));
    }
    let need = plan.estimated_bytes.saturating_add(plan.estimated_bytes / 10);
    if let Some(free) = facts.host_free
        && free < need.saturating_add(HOST_RESERVE)
    {
        refusals.push(format!(
            "not enough disk space: the copy needs ~{} and {} must stay free, but only {} is free on the host",
            gb(need),
            gb(HOST_RESERVE),
            gb(free)
        ));
    }
    if let Some(free) = facts.guest_free
        && free < need
    {
        refusals.push(format!(
            "not enough space on the engine's data disk: the copy needs ~{} but {} is free (raise data_disk_gib)",
            gb(need),
            gb(free)
        ));
    }
    if !refusals.is_empty() {
        plan.refusal = Some(refusals.join(" "));
    }
    Ok(plan)
}

pub fn short_id(id: &str) -> String {
    id.trim_start_matches("sha256:").chars().take(12).collect()
}

/// A byte count for people (`812 MB`, `22.4 GB`).
pub fn gb(b: u64) -> String {
    if b >= 1_000_000_000 {
        format!("{:.1} GB", b as f64 / 1e9)
    } else if b >= 1_000_000 {
        format!("{} MB", b / 1_000_000)
    } else {
        format!("{} kB", b.div_ceil(1000))
    }
}
