//! Carrying out a plan: images, networks, volumes, containers, in that order. Every step is
//! recorded in the state file as soon as it finishes, so an interrupted run resumes.

use std::collections::HashMap;
use std::io::Read;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use serde_json::{Value, json};

use super::api::{Api, query, seg};
use super::container::{self, Ctx};
use super::plan::{self, Action, HELPER_LABEL, Inventory, Item, Plan, container_name, image_tags, s};
use super::state::{StateFile, VolumeState};
use super::tarscan::{self, TarTee, Verdict};
use super::{Kind, Out};

/// Where helper containers mount the volume they carry.
const HELPER_DIR: &str = "/ccmigrate";
const HELPER_MOUNT: &str = "/ccmigrate/v";
const TARGET_HELPER_IMAGE: &str = "alpine:latest";

static HELPER_SEQ: AtomicU64 = AtomicU64::new(0);

#[derive(Debug, Default, Clone, Copy)]
pub struct Totals {
    pub done: u64,
    pub skipped: u64,
    pub failed: u64,
    pub bytes: u64,
}

pub struct Runner<'a> {
    pub src: &'a Api,
    pub dst: &'a Api,
    pub state: &'a mut StateFile,
    pub out: &'a mut Out,
    pub shares: Vec<String>,
    pub totals: Totals,
    /// Source containers stopped by this run.
    pub stopped: Vec<String>,
    src_helper_image: Option<(String, Vec<String>)>,
    dst_helper_image: Option<(String, Vec<String>)>,
}

/// Removes helper containers (label [`HELPER_LABEL`]) left by an interrupted run. Only those:
/// the filter is applied by the engine and checked again here.
pub fn cleanup_helpers(api: &Api, out: &mut Out) -> Result<u64, String> {
    let filters = json!({"label": [HELPER_LABEL]}).to_string();
    let list = api.get(&format!("/containers/json{}", query(&[("all", "1"), ("filters", &filters)])))?;
    let mut n = 0;
    for c in list.as_array().into_iter().flatten().filter(|c| plan::is_helper(c)) {
        let id = s(c, "Id");
        // v=0: never remove volumes; force=1 only matters if a helper was somehow started.
        api.ok("DELETE", &format!("/containers/{}{}", seg(id), query(&[("v", "0"), ("force", "1")])), None)?;
        out.human(&format!("removed leftover helper container {} on the {}", plan::short_id(id), api.side().as_str()));
        n += 1;
    }
    Ok(n)
}

/// Picks an image for helper containers: the smallest tagged one (helpers are never started, so
/// any image works); returns it with the paths it declares as volumes (covered by tmpfs mounts
/// so that creating the helper makes no anonymous volumes).
fn pick_helper_image(api: &Api) -> Result<Option<(String, Vec<String>)>, String> {
    let mut images: Vec<Value> = api.get("/images/json")?.as_array().cloned().unwrap_or_default();
    images.sort_by_key(|i| i.get("Size").and_then(Value::as_u64).unwrap_or(u64::MAX));
    let Some(img) = images.iter().find(|i| !image_tags(i).is_empty()).or(images.first()) else {
        return Ok(None);
    };
    let id = s(img, "Id").to_string();
    let inspect = api.get(&format!("/images/{}/json", seg(&id)))?;
    let vols = inspect
        .pointer("/Config/Volumes")
        .and_then(Value::as_object)
        .map(|m| m.keys().cloned().collect())
        .unwrap_or_default();
    Ok(Some((id, vols)))
}

fn create_helper(api: &Api, image: &(String, Vec<String>), volume: &str, read_only: bool) -> Result<String, String> {
    let n = HELPER_SEQ.fetch_add(1, Ordering::Relaxed);
    let name = format!("ccmigrate-{}-{}-{n}", api.side().as_str(), std::process::id());
    let tmpfs: serde_json::Map<String, Value> = image.1.iter().map(|p| (p.clone(), json!(""))).collect();
    let body = json!({
        "Image": image.0,
        "Entrypoint": ["/ccmigrate-never-started"],
        "Cmd": [],
        "Labels": {HELPER_LABEL: "1"},
        "NetworkDisabled": true,
        "HostConfig": {
            "NetworkMode": "none",
            "Mounts": [{"Type": "volume", "Source": volume, "Target": HELPER_MOUNT, "ReadOnly": read_only,
                        "VolumeOptions": {"NoCopy": true}}],
            "Tmpfs": tmpfs,
        },
    });
    let v = api.ok("POST", &format!("/containers/create{}", query(&[("name", &name)])), Some(&body))?;
    let id = s(&v, "Id").to_string();
    if id.is_empty() {
        return Err(format!("{}: helper container create returned no id", api.side().as_str()));
    }
    Ok(id)
}

fn remove_helper(api: &Api, id: &str) -> Result<(), String> {
    api.ok("DELETE", &format!("/containers/{}{}", seg(id), query(&[("v", "0"), ("force", "1")])), None).map(|_| ())
}

/// Calls `f` about once a second with (bytes, rate).
struct Ticker {
    start: Instant,
    last: Instant,
}

impl Ticker {
    fn new() -> Self {
        let now = Instant::now();
        Self { start: now, last: now }
    }
    fn due(&mut self) -> bool {
        if self.last.elapsed().as_millis() >= 1000 {
            self.last = Instant::now();
            true
        } else {
            false
        }
    }
    fn rate(&self, bytes: u64) -> u64 {
        let secs = self.start.elapsed().as_secs_f64();
        if secs > 0.0 { (bytes as f64 / secs) as u64 } else { 0 }
    }
}

impl<'a> Runner<'a> {
    pub fn new(src: &'a Api, dst: &'a Api, state: &'a mut StateFile, out: &'a mut Out, shares: Vec<String>) -> Self {
        Self {
            src,
            dst,
            state,
            out,
            shares,
            totals: Totals::default(),
            stopped: Vec::new(),
            src_helper_image: None,
            dst_helper_image: None,
        }
    }

    fn save(&mut self) {
        if let Err(e) = self.state.save() {
            self.out.warning(None, &e);
        }
    }

    fn item_done(&mut self, it: &Item, msg: Option<String>, bytes: Option<u64>) {
        self.totals.done += 1;
        self.out.item(it.kind, &it.name, "done", msg, bytes);
    }

    fn item_failed(&mut self, it: &Item, e: String) {
        self.totals.failed += 1;
        self.out.error(Some((it.kind, &it.name)), &e);
        self.out.item(it.kind, &it.name, "failed", Some(e), None);
    }

    pub fn run(&mut self, plan: &Plan, source_inv: &Inventory) -> Result<(), String> {
        for it in plan.items.iter().filter(|i| matches!(i.action, Action::Skip | Action::Blocked)) {
            self.totals.skipped += 1;
            self.out.item(it.kind, &it.name, "skipped", it.reason.clone(), None);
        }
        let n = cleanup_helpers(self.src, self.out)? + cleanup_helpers(self.dst, self.out)?;
        if n > 0 {
            self.out.human(&format!("cleaned up {n} helper container(s) from an earlier run"));
        }
        for (id, name) in &plan.to_stop {
            self.out.human(&format!("stopping source container {name} (it is not removed and will not be restarted)"));
            self.src.ok("POST", &format!("/containers/{}/stop{}", seg(id), query(&[("t", "60")])), None)?;
            self.stopped.push(name.clone());
            if !self.state.state.stopped_source.contains(name) {
                self.state.state.stopped_source.push(name.clone());
            }
            self.save();
        }
        let active = |k: Kind| {
            plan.items.iter().filter(move |i| i.kind == k && matches!(i.action, Action::Copy | Action::Create))
        };
        for it in active(Kind::Image) {
            match self.copy_image(it) {
                Ok(bytes) => self.item_done(it, None, Some(bytes)),
                Err(e) => self.item_failed(it, e),
            }
        }
        let target_nets = Inventory::load(self.dst)?.networks;
        for it in active(Kind::Network) {
            match self.create_network(it, &target_nets) {
                Ok(msg) => self.item_done(it, msg, None),
                Err(e) => self.item_failed(it, e),
            }
        }
        for it in active(Kind::Volume) {
            let r = if it.action == Action::Create { self.create_bind_volume(it) } else { self.copy_volume(it) };
            match r {
                Ok((msg, bytes)) => self.item_done(it, msg, bytes),
                Err(e) => self.item_failed(it, e),
            }
        }
        let containers: Vec<&Item> = active(Kind::Container).collect();
        if !containers.is_empty() {
            self.create_containers(&containers, source_inv);
        }
        Ok(())
    }

    // ---- images ----

    fn copy_image(&mut self, it: &Item) -> Result<u64, String> {
        let id = s(&it.data, "id").to_string();
        let names: Vec<String> = it
            .data
            .get("names")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(Value::as_str)
            .map(str::to_string)
            .collect();
        self.out.item(Kind::Image, &it.name, "start", None, it.size);
        let pairs: Vec<(&str, &str)> = names.iter().map(|n| ("names", n.as_str())).collect();
        let mut body = self.src.get_stream(&format!("/images/get{}", query(&pairs)))?;
        let mut tick = Ticker::new();
        let total = it.size;
        let (kind, name) = (it.kind, it.name.clone());
        let out = &mut *self.out;
        let mut sent = 0u64;
        let resp = self.dst.send_stream(
            "POST",
            &format!("/images/load{}", query(&[("quiet", "1")])),
            "application/x-tar",
            &mut body,
            &mut |n| {
                sent = n;
                if tick.due() {
                    out.progress(kind, &name, n, total, tick.rate(n));
                }
            },
        )?;
        // The answer is a JSON message stream; errors arrive in-band.
        let mut loaded_id = None;
        for line in resp.split(|&b| b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(v) = serde_json::from_slice::<Value>(line) else { continue };
            if let Some(e) = v.get("errorDetail").or(v.get("error")) {
                return Err(format!(
                    "image load failed: {}",
                    e.get("message").and_then(Value::as_str).unwrap_or(&e.to_string())
                ));
            }
            if let Some(idl) = s(&v, "stream").trim().strip_prefix("Loaded image ID: ") {
                loaded_id = Some(idl.to_string());
            }
        }
        let target_id = match names.first().filter(|n| !n.starts_with("sha256:")) {
            Some(tag) => s(&self.dst.get(&format!("/images/{}/json", seg(tag)))?, "Id").to_string(),
            None => loaded_id.unwrap_or_else(|| id.clone()),
        };
        self.state.state.images.insert(id, target_id);
        self.save();
        self.totals.bytes = self.totals.bytes.saturating_add(sent);
        Ok(sent)
    }

    // ---- networks ----

    fn create_network(&mut self, it: &Item, target_nets: &[Value]) -> Result<Option<String>, String> {
        let n = &it.data;
        let mut options = n.get("Options").and_then(Value::as_object).cloned().unwrap_or_default();
        options.remove("com.docker.network.bridge.name");
        let ipam_cfg: Vec<Value> = n.pointer("/IPAM/Config").and_then(Value::as_array).cloned().unwrap_or_default();
        let taken: Vec<String> = target_nets
            .iter()
            .flat_map(|t| t.pointer("/IPAM/Config").and_then(Value::as_array).cloned().unwrap_or_default())
            .map(|c| s(&c, "Subnet").to_string())
            .filter(|s| !s.is_empty())
            .collect();
        let conflict = ipam_cfg.iter().any(|c| taken.iter().any(|t| subnets_overlap(s(c, "Subnet"), t)));
        let mut note = None;
        let mut body = json!({
            "Name": it.name,
            "Driver": "bridge",
            "Labels": n.get("Labels").cloned().unwrap_or(json!({})),
            "Options": options,
            "Internal": n.get("Internal").cloned().unwrap_or(json!(false)),
            "Attachable": n.get("Attachable").cloned().unwrap_or(json!(false)),
            "EnableIPv6": n.get("EnableIPv6").cloned().unwrap_or(json!(false)),
        });
        if !ipam_cfg.is_empty() && !conflict {
            body["IPAM"] = json!({"Driver": "default", "Config": ipam_cfg});
        } else if conflict {
            note = Some("its subnet is taken on the target; the engine picks another".to_string());
        }
        let created = match self.dst.ok("POST", "/networks/create", Some(&body)) {
            Ok(v) => v,
            Err(e) if body["EnableIPv6"] == json!(true) => {
                body["EnableIPv6"] = json!(false);
                if let Some(cfg) = body.pointer_mut("/IPAM/Config").and_then(Value::as_array_mut) {
                    cfg.retain(|c| !s(c, "Subnet").contains(':'));
                }
                note = Some(format!("created without IPv6 ({e})"));
                self.dst.ok("POST", "/networks/create", Some(&body))?
            }
            Err(e) => return Err(e),
        };
        self.state.state.networks.insert(it.name.clone(), s(&created, "Id").to_string());
        self.save();
        Ok(note)
    }

    // ---- volumes ----

    fn volume_body(it: &Item) -> Value {
        let v = &it.data;
        json!({
            "Name": it.name,
            "Driver": "local",
            "DriverOpts": v.get("Options").filter(|o| o.is_object()).cloned().unwrap_or(json!({})),
            "Labels": v.get("Labels").filter(|o| o.is_object()).cloned().unwrap_or(json!({})),
        })
    }

    fn create_bind_volume(&mut self, it: &Item) -> Result<(Option<String>, Option<u64>), String> {
        self.dst.ok("POST", "/volumes/create", Some(&Self::volume_body(it)))?;
        self.state
            .state
            .volumes
            .insert(it.name.clone(), VolumeState { created: true, done: true, ..Default::default() });
        self.save();
        Ok((it.reason.clone(), None))
    }

    fn copy_volume(&mut self, it: &Item) -> Result<(Option<String>, Option<u64>), String> {
        let name = it.name.clone();
        // A source container may have been started since planning.
        let filters = json!({"volume": [name], "status": ["running", "paused", "restarting"]}).to_string();
        let users = self.src.get(&format!("/containers/json{}", query(&[("filters", &filters)])))?;
        if let Some(c) = users.as_array().and_then(|a| a.first()) {
            return Err(format!("in use by running source container {}; not copied", container_name(c)));
        }
        if self.src_helper_image.is_none() {
            self.src_helper_image = pick_helper_image(self.src)?;
        }
        let Some(src_img) = self.src_helper_image.clone() else {
            return Err("the source has no image to create a helper container from".into());
        };
        if self.dst_helper_image.is_none() {
            self.dst_helper_image = match pick_helper_image(self.dst)? {
                Some(i) => Some(i),
                None => {
                    self.out.human(&format!("pulling {TARGET_HELPER_IMAGE} on the target for helper containers"));
                    let (img, tag) = TARGET_HELPER_IMAGE.split_once(':').unwrap_or((TARGET_HELPER_IMAGE, "latest"));
                    let resp = self.dst.ok(
                        "POST",
                        &format!("/images/create{}", query(&[("fromImage", img), ("tag", tag)])),
                        None,
                    );
                    resp?;
                    pick_helper_image(self.dst)?
                }
            };
        }
        let Some(dst_img) = self.dst_helper_image.clone() else {
            return Err("the target has no image for helper containers and alpine could not be pulled".into());
        };

        // Target volume: create it (replacing only an earlier partial copy of ours or an empty,
        // unused volume, as planned).
        let exists = self.dst.call("GET", &format!("/volumes/{}", seg(&name)), None)?.0 == 200;
        let ours_partial = self.state.state.volumes.get(&name).is_some_and(|v| v.created && !v.done);
        if exists && !ours_partial {
            // Not ours: replace it only if it is (still) empty and unused.
            let usage = Inventory::load(self.dst)?.volume_usage.get(&name).copied();
            if !usage.is_some_and(|(size, refs)| size == Some(0) && refs == 0) {
                return Err("the target already has a non-empty or used volume with this name; not overwritten".into());
            }
        }
        if exists {
            self.dst.ok("DELETE", &format!("/volumes/{}", seg(&name)), None).map_err(|e| {
                format!("cannot replace the target volume (an earlier partial copy or an empty volume): {e}")
            })?;
        }
        self.state.state.volumes.insert(name.clone(), VolumeState { created: true, done: false, ..Default::default() });
        self.save();
        self.dst.ok("POST", "/volumes/create", Some(&Self::volume_body(it)))?;

        self.out.item(Kind::Volume, &name, "start", None, it.size);
        let src_helper = create_helper(self.src, &src_img, &name, true)?;
        let dst_helper = match create_helper(self.dst, &dst_img, &name, false) {
            Ok(id) => id,
            Err(e) => {
                let _ = remove_helper(self.src, &src_helper);
                return Err(e);
            }
        };
        let result = self.stream_volume(it, &src_helper, &dst_helper);
        let cleanup = [remove_helper(self.src, &src_helper), remove_helper(self.dst, &dst_helper)];
        for e in cleanup.into_iter().filter_map(Result::err) {
            self.out.warning(
                Some((Kind::Volume, &name)),
                &format!("could not remove a helper container ({e}); the next run removes it"),
            );
        }
        let (manifest, verdict) = result?;
        if verdict == Verdict::Different {
            return Err(format!(
                "verification failed: the copy differs from the source ({} entries / {} bytes expected); the target volume is kept but not marked done, a rerun copies it again",
                manifest.entries, manifest.bytes
            ));
        }
        self.state.state.volumes.insert(
            name.clone(),
            VolumeState {
                created: true,
                done: true,
                digest: Some(manifest.digest()),
                bytes: manifest.bytes,
                entries: manifest.entries,
            },
        );
        self.save();
        self.totals.bytes = self.totals.bytes.saturating_add(manifest.bytes);
        let mut msg = format!("{} entries, {} file bytes, verified", manifest.entries, manifest.bytes);
        if verdict == Verdict::SameButHardlinkOrder {
            msg.push_str(" (hard links stored in a different order)");
        }
        Ok((Some(msg), Some(manifest.bytes)))
    }

    fn stream_volume(
        &mut self,
        it: &Item,
        src_helper: &str,
        dst_helper: &str,
    ) -> Result<(tarscan::Manifest, Verdict), String> {
        let name = it.name.clone();
        let total = it.size;
        let archive = self.src.get_stream(&format!(
            "/containers/{}/archive{}",
            seg(src_helper),
            query(&[("path", HELPER_MOUNT)])
        ))?;
        let mut tee = TarTee::new(archive);
        let mut tick = Ticker::new();
        {
            let out = &mut *self.out;
            self.dst.send_stream(
                "PUT",
                &format!("/containers/{}/archive{}", seg(dst_helper), query(&[("path", HELPER_DIR)])),
                "application/x-tar",
                &mut tee,
                &mut |n| {
                    if tick.due() {
                        out.progress(Kind::Volume, &name, n, total, tick.rate(n));
                    }
                },
            )?;
        }
        let source = tee.finish().map_err(|e| format!("cannot read the source archive: {e}"))?;
        // Verify: archive the target volume and compare.
        let mut back = self.dst.get_stream(&format!(
            "/containers/{}/archive{}",
            seg(dst_helper),
            query(&[("path", HELPER_MOUNT)])
        ))?;
        let target = tarscan::scan(&mut back as &mut dyn Read, &mut |_| {})
            .map_err(|e| format!("cannot verify the copy: {e}"))?;
        Ok((source.clone(), source.compare(&target)))
    }

    // ---- containers ----

    fn create_containers(&mut self, items: &[&Item], source_inv: &Inventory) {
        let names: HashMap<String, String> =
            source_inv.containers.iter().map(|c| (s(c, "Id").to_string(), container_name(c))).collect();
        let selected: Vec<String> = items.iter().map(|i| i.name.clone()).collect();
        // Dependencies first (a few passes are enough for real setups; cycles fall through).
        let mut order: Vec<&Item> = Vec::new();
        let mut pending: Vec<&Item> = items.to_vec();
        for _ in 0..8 {
            let (ready, wait): (Vec<&Item>, Vec<&Item>) = pending.iter().partition(|i| {
                container::depends_on(&i.data, &names)
                    .iter()
                    .all(|d| !selected.contains(d) || order.iter().any(|o| &o.name == d))
            });
            order.extend(ready);
            pending = wait;
            if pending.is_empty() {
                break;
            }
        }
        order.extend(pending);
        for it in order {
            match self.create_container(it, &names) {
                Ok(msg) => self.item_done(it, msg, None),
                Err(e) => self.item_failed(it, e),
            }
        }
    }

    fn target_image_for(&self, inspect: &Value) -> Result<String, String> {
        let src_id = s(inspect, "Image");
        let wanted = s(inspect.get("Config").unwrap_or(&Value::Null), "Image");
        let by_tag = wanted.split('@').next().unwrap_or(wanted);
        let mapped = self.state.state.images.get(src_id).cloned();
        if !by_tag.is_empty() && !by_tag.starts_with("sha256:") {
            let (_, v, _) = self.dst.call("GET", &format!("/images/{}/json", seg(by_tag)), None)?;
            if let Some(id) = v.get("Id").and_then(Value::as_str)
                && mapped.as_deref().is_none_or(|m| m == id)
            {
                return Ok(by_tag.to_string());
            }
        }
        if let Some(m) = mapped {
            return Ok(m);
        }
        if self.dst.call("GET", &format!("/images/{}/json", seg(src_id)), None)?.0 == 200 {
            return Ok(src_id.to_string());
        }
        Err(format!("its image {wanted} is not on the target"))
    }

    fn create_container(&mut self, it: &Item, names: &HashMap<String, String>) -> Result<Option<String>, String> {
        for v in plan::volume_mounts(&it.data) {
            let ours_unfinished = self.state.state.volumes.get(&v).is_some_and(|s| s.created && !s.done);
            let present = self.dst.call("GET", &format!("/volumes/{}", seg(&v)), None)?.0 == 200;
            if ours_unfinished || !present {
                return Err(format!("volume {v} was not migrated; not created (Docker would make an empty one)"));
            }
        }
        let image = self.target_image_for(&it.data)?;
        let c = container::create_body(&it.data, &Ctx { image, names, shares: &self.shares })?;
        for w in &c.warnings {
            self.out.warning(Some((Kind::Container, &it.name)), w);
        }
        let v = self.dst.ok("POST", &format!("/containers/create{}", query(&[("name", &c.name)])), Some(&c.body))?;
        for w in v.get("Warnings").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
            self.out.warning(Some((Kind::Container, &it.name)), w);
        }
        self.state.state.containers.insert(c.name.clone(), s(&v, "Id").to_string());
        self.save();
        Ok(Some(if c.warnings.is_empty() {
            "created (not started)".into()
        } else {
            format!("created (not started), {} warning(s)", c.warnings.len())
        }))
    }
}

/// Puts back restart policies saved in [`container::RESTART_LABEL`] (after the source engine
/// is stopped). Returns how many containers were updated.
pub fn restore_restart_policies(dst: &Api, out: &mut Out) -> Result<u64, String> {
    let filters = json!({"label": [container::RESTART_LABEL]}).to_string();
    let list = dst.get(&format!("/containers/json{}", query(&[("all", "1"), ("filters", &filters)])))?;
    let mut n = 0;
    for c in list.as_array().into_iter().flatten() {
        let Some(policy) = plan::labels(c).get(container::RESTART_LABEL).and_then(|v| container::parse_restart(v))
        else {
            continue;
        };
        let name = container_name(c);
        dst.ok("POST", &format!("/containers/{}/update", seg(s(c, "Id"))), Some(&json!({"RestartPolicy": policy})))?;
        out.human(&format!("{name}: restart policy {}", s(&policy, "Name")));
        n += 1;
    }
    Ok(n)
}

fn parse_v4(cidr: &str) -> Option<(u32, u32)> {
    let (ip, len) = cidr.split_once('/')?;
    let len: u32 = len.parse().ok().filter(|l| *l <= 32)?;
    let mut v: u32 = 0;
    let mut parts = 0;
    for p in ip.split('.') {
        v = v.checked_shl(8)? | p.parse::<u8>().ok().map(u32::from)?;
        parts += 1;
    }
    if parts != 4 {
        return None;
    }
    let mask = if len == 0 { 0 } else { u32::MAX << (32 - len) };
    Some((v & mask, (v & mask) | !mask))
}

/// Whether two subnets overlap (IPv4 by range; anything else by equality).
pub fn subnets_overlap(a: &str, b: &str) -> bool {
    match (parse_v4(a), parse_v4(b)) {
        (Some((a0, a1)), Some((b0, b1))) => a0 <= b1 && b0 <= a1,
        _ => a == b,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subnet_overlap() {
        assert!(subnets_overlap("192.168.164.0/24", "192.168.164.128/25"));
        assert!(subnets_overlap("172.16.0.0/12", "172.17.0.0/16"));
        assert!(!subnets_overlap("192.168.164.0/24", "192.168.165.0/24"));
        assert!(subnets_overlap("fc00::/64", "fc00::/64"));
        assert!(!subnets_overlap("fc00::/64", "192.168.1.0/24"));
        assert!(!subnets_overlap("garbage", "1.2.3.4/40"));
    }
}
