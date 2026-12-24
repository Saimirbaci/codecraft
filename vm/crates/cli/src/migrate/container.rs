//! Turns a source container's `inspect` into a `POST /containers/create` body for the target.
//!
//! Kept: Config (env, cmd, entrypoint, labels incl. `com.docker.compose.*` so `docker compose`
//! adopts the container, healthcheck, user, workdir, exposed ports…), HostConfig (binds at the
//! same host paths, port bindings, capabilities, devices, privileged, tmpfs, log config, limits…)
//! and one endpoint per network (aliases, static IPs). Changed:
//! - the restart policy becomes `no`, the original is kept in the label
//!   [`RESTART_LABEL`]: dockerd starts `always`/`unless-stopped` containers by itself when the
//!   engine boots, and a migrated container must never run next to its original (ports, bots,
//!   queue consumers). `ccengine migrate --restore-restart-policies` puts them back;
//! - anonymous volumes are mounted by name (they were copied under the same name);
//! - `MaskedPaths`/`ReadonlyPaths` are dropped (the source daemon's defaults; the target applies
//!   its own), so are a source-specific runtime or cgroup parent (with a warning);
//! - legacy links and `container:<id>` references are rewritten to names.

use std::collections::{BTreeSet, HashMap};

use serde_json::{Map, Value, json};

use super::plan::{container_name, s};

pub const RESTART_LABEL: &str = "dev.codecraft.migrate.restart-policy";
pub const SOURCE_ID_LABEL: &str = "dev.codecraft.migrate.source-id";

pub struct Ctx<'a> {
    /// Image reference to create from on the target.
    pub image: String,
    /// Source container id → name (for `container:<id>`, links, volumes-from).
    pub names: &'a HashMap<String, String>,
    /// Host folders shared with the engine's VM (bind sources must be under one).
    pub shares: &'a [String],
}

pub struct Create {
    pub name: String,
    pub body: Value,
    pub warnings: Vec<String>,
}

fn obj(v: Option<&Value>) -> Map<String, Value> {
    v.and_then(Value::as_object).cloned().unwrap_or_default()
}

fn under_share(path: &str, shares: &[String]) -> bool {
    shares.iter().any(|sh| {
        let sh = sh.trim_end_matches('/');
        path == sh || path.strip_prefix(sh).is_some_and(|rest| rest.starts_with('/'))
    })
}

fn map_ref(r: &str, names: &HashMap<String, String>) -> String {
    let r = r.trim_start_matches('/');
    names
        .iter()
        .find(|(id, _)| id.as_str() == r || (r.len() >= 12 && id.starts_with(r)))
        .map_or_else(|| r.to_string(), |(_, n)| n.clone())
}

pub fn create_body(inspect: &Value, ctx: &Ctx) -> Result<Create, String> {
    let name = container_name(inspect);
    if name.is_empty() {
        return Err("container without a name".into());
    }
    let id = s(inspect, "Id");
    let short = id.chars().take(12).collect::<String>();
    let mut warnings = Vec::new();

    let mut config = obj(inspect.get("Config"));
    if config.get("Hostname").and_then(Value::as_str) == Some(short.as_str()) {
        config.remove("Hostname");
    }
    config.insert("Image".into(), json!(ctx.image));
    let mut hc = obj(inspect.get("HostConfig"));
    let policy = obj(hc.get("RestartPolicy").map(|v| v as &Value));
    let policy_name = policy.get("Name").and_then(Value::as_str).unwrap_or("no").to_string();
    let retries = policy.get("MaximumRetryCount").and_then(Value::as_u64).unwrap_or(0);
    let mut labels = obj(config.get("Labels"));
    if !policy_name.is_empty() && policy_name != "no" {
        let v = if retries > 0 { format!("{policy_name}:{retries}") } else { policy_name.clone() };
        labels.insert(RESTART_LABEL.into(), json!(v));
    }
    labels.insert(SOURCE_ID_LABEL.into(), json!(id));
    config.insert("Labels".into(), Value::Object(labels));
    hc.insert("RestartPolicy".into(), json!({"Name": "no", "MaximumRetryCount": 0}));
    hc.remove("MaskedPaths");
    hc.remove("ReadonlyPaths");
    if let Some(rt) = hc.get("Runtime").and_then(Value::as_str)
        && !rt.is_empty()
        && rt != "runc"
    {
        warnings.push(format!("runtime {rt:?} is not available here; using the default (runc)"));
        hc.remove("Runtime");
    }
    if let Some(cp) = hc.get("CgroupParent").and_then(Value::as_str)
        && !cp.is_empty()
    {
        warnings.push(format!("cgroup parent {cp:?} dropped"));
        hc.remove("CgroupParent");
    }

    // Links: inspect has "/db:/web/alias", create wants "db:alias".
    if let Some(links) = hc.get("Links").and_then(Value::as_array).cloned() {
        let fixed: Vec<Value> = links
            .iter()
            .filter_map(Value::as_str)
            .map(|l| {
                let (target, alias) = l.split_once(':').unwrap_or((l, l));
                let alias = alias.rsplit('/').next().unwrap_or(alias);
                json!(format!("{}:{alias}", map_ref(target, ctx.names)))
            })
            .collect();
        hc.insert("Links".into(), Value::Array(fixed));
    }
    if let Some(vf) = hc.get("VolumesFrom").and_then(Value::as_array).cloned() {
        let fixed: Vec<Value> = vf
            .iter()
            .filter_map(Value::as_str)
            .map(|v| {
                let (c, mode) = v.split_once(':').map_or((v, None), |(c, m)| (c, Some(m)));
                let n = map_ref(c, ctx.names);
                json!(mode.map_or(n.clone(), |m| format!("{n}:{m}")))
            })
            .collect();
        hc.insert("VolumesFrom".into(), Value::Array(fixed));
    }
    let mode = hc.get("NetworkMode").and_then(Value::as_str).unwrap_or_default().to_string();
    if let Some(other) = mode.strip_prefix("container:") {
        hc.insert("NetworkMode".into(), json!(format!("container:{}", map_ref(other, ctx.names))));
    }

    // Mounts: destinations already covered by Binds or Mounts.
    let mut binds: Vec<Value> = hc.get("Binds").and_then(Value::as_array).cloned().unwrap_or_default();
    let mut covered: BTreeSet<String> = BTreeSet::new();
    for b in binds.iter().filter_map(Value::as_str) {
        let mut parts = b.split(':');
        let src = parts.next().unwrap_or_default();
        if let Some(dest) = parts.next() {
            covered.insert(dest.to_string());
        }
        if src.starts_with('/') && !under_share(src, ctx.shares) {
            warnings.push(format!(
                "bind mount source {src} is not under a folder shared with the engine (in the VM it is the VM's own path)"
            ));
        }
    }
    if let Some(ms) = hc.get("Mounts").and_then(Value::as_array) {
        for m in ms {
            covered.insert(s(m, "Target").to_string());
            if s(m, "Type") == "bind" && !under_share(s(m, "Source"), ctx.shares) {
                warnings
                    .push(format!("bind mount source {} is not under a folder shared with the engine", s(m, "Source")));
            }
        }
    }
    // Anonymous volumes (from the image's VOLUME or `-v /path`): mount the copied volume by name.
    for m in inspect.get("Mounts").and_then(Value::as_array).into_iter().flatten() {
        if s(m, "Type") != "volume" || covered.contains(s(m, "Destination")) {
            continue;
        }
        let rw = m.get("RW").and_then(Value::as_bool).unwrap_or(true);
        binds.push(json!(format!("{}:{}{}", s(m, "Name"), s(m, "Destination"), if rw { "" } else { ":ro" })));
    }
    if !binds.is_empty() {
        hc.insert("Binds".into(), Value::Array(binds));
    }

    // Networks.
    let mut endpoints = Map::new();
    let own_mode = mode.starts_with("container:") || mode == "host" || mode == "none";
    if !own_mode {
        for (net, ep) in obj(inspect.pointer("/NetworkSettings/Networks")) {
            let mut e = Map::new();
            let aliases: Vec<Value> = ep
                .get("Aliases")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|a| a.as_str().is_some_and(|a| !(a.len() == 12 && id.starts_with(a))))
                .cloned()
                .collect();
            if !aliases.is_empty() {
                e.insert("Aliases".into(), Value::Array(aliases));
            }
            if let Some(ipam) = ep.get("IPAMConfig").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
                e.insert("IPAMConfig".into(), ipam.clone());
            }
            if let Some(opts) = ep.get("DriverOpts").filter(|v| v.as_object().is_some_and(|o| !o.is_empty())) {
                e.insert("DriverOpts".into(), opts.clone());
            }
            endpoints.insert(net, Value::Object(e));
        }
    }

    let mut body = Value::Object(config);
    body["HostConfig"] = Value::Object(hc);
    if !endpoints.is_empty() {
        body["NetworkingConfig"] = json!({"EndpointsConfig": endpoints});
    }
    Ok(Create { name, body, warnings })
}

/// Parses a [`RESTART_LABEL`] value (`always`, `on-failure:3`).
pub fn parse_restart(v: &str) -> Option<Value> {
    let (name, retries) = v.split_once(':').map_or((v, 0), |(n, r)| (n, r.parse().unwrap_or(0)));
    matches!(name, "always" | "unless-stopped" | "on-failure")
        .then(|| json!({"Name": name, "MaximumRetryCount": retries}))
}

/// Ids of other source containers this one needs created first (`container:` network mode,
/// links, volumes-from), as names.
pub fn depends_on(inspect: &Value, names: &HashMap<String, String>) -> Vec<String> {
    let mut out = Vec::new();
    let hc = inspect.get("HostConfig").cloned().unwrap_or_default();
    if let Some(other) = s(&hc, "NetworkMode").strip_prefix("container:") {
        out.push(map_ref(other, names));
    }
    for l in hc.get("Links").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        out.push(map_ref(l.split(':').next().unwrap_or_default(), names));
    }
    for v in hc.get("VolumesFrom").and_then(Value::as_array).into_iter().flatten().filter_map(Value::as_str) {
        out.push(map_ref(v.split(':').next().unwrap_or_default(), names));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn kind_node() -> Value {
        json!({
            "Id": "d385db6e9018aaaabbbbccccddddeeeeffff00001111222233334444555566667",
            "Name": "/friday-cel-control-plane",
            "Config": {"Hostname": "friday-cel-control-plane", "Image": "kindest/node:v1.36.1@sha256:abc",
                       "Labels": {"io.x-k8s.kind.cluster": "friday-cel"}, "Env": ["A=1"]},
            "HostConfig": {
                "Binds": ["/lib/modules:/lib/modules:ro", "/dev/mapper:/dev/mapper"],
                "NetworkMode": "kind", "Privileged": true,
                "RestartPolicy": {"Name": "on-failure", "MaximumRetryCount": 1},
                "SecurityOpt": ["seccomp=unconfined"], "Tmpfs": {"/run": "", "/tmp": ""},
                "PortBindings": {"6443/tcp": [{"HostIp": "127.0.0.1", "HostPort": "57563"}]},
                "MaskedPaths": ["/proc/kcore"], "ReadonlyPaths": ["/proc/sys"], "Runtime": "runc"
            },
            "Mounts": [
                {"Type": "bind", "Source": "/lib/modules", "Destination": "/lib/modules", "RW": false},
                {"Type": "volume", "Name": "ec76797ed9af", "Destination": "/var", "RW": true}
            ],
            "NetworkSettings": {"Networks": {"kind": {"Aliases": null, "IPAMConfig": null, "IPAddress": "192.168.164.2",
                "NetworkID": "70fa", "DNSNames": ["friday-cel-control-plane", "d385db6e9018"]}}}
        })
    }

    #[test]
    fn kind_node_is_recreated_without_restarting_and_with_its_anonymous_volume() {
        let names = HashMap::new();
        let shares = vec!["/Users/me".to_string()];
        let c =
            create_body(&kind_node(), &Ctx { image: "sha256:26ad".into(), names: &names, shares: &shares }).unwrap();
        assert_eq!(c.name, "friday-cel-control-plane");
        let b = &c.body;
        assert_eq!(b["Image"], "sha256:26ad");
        assert_eq!(b["Hostname"], "friday-cel-control-plane");
        assert_eq!(b["HostConfig"]["RestartPolicy"]["Name"], "no");
        assert_eq!(b["Labels"][RESTART_LABEL], "on-failure:1");
        assert_eq!(b["Labels"]["io.x-k8s.kind.cluster"], "friday-cel");
        assert!(b["HostConfig"].get("MaskedPaths").is_none());
        assert_eq!(b["HostConfig"]["Privileged"], true);
        assert_eq!(b["HostConfig"]["PortBindings"]["6443/tcp"][0]["HostPort"], "57563");
        let binds: Vec<&str> =
            b["HostConfig"]["Binds"].as_array().unwrap().iter().map(|v| v.as_str().unwrap()).collect();
        assert_eq!(binds, ["/lib/modules:/lib/modules:ro", "/dev/mapper:/dev/mapper", "ec76797ed9af:/var"]);
        assert!(c.warnings.iter().any(|w| w.contains("/lib/modules")), "{:?}", c.warnings);
        assert!(b["NetworkingConfig"]["EndpointsConfig"]["kind"].as_object().unwrap().is_empty());
        assert_eq!(parse_restart("on-failure:1").unwrap()["MaximumRetryCount"], 1);
        assert!(parse_restart("no").is_none());
    }

    #[test]
    fn compose_service_keeps_labels_aliases_and_named_volumes() {
        let inspect = json!({
            "Id": "691c82cc1dbe0000000000000000000000000000000000000000000000000000",
            "Name": "/esp_employee-postgres-1",
            "Config": {"Hostname": "691c82cc1dbe", "Image": "postgres:16",
                       "Labels": {"com.docker.compose.project": "esp_employee", "com.docker.compose.service": "postgres"}},
            "HostConfig": {"Binds": ["esp_employee_esp_pgdata:/var/lib/postgresql/data:rw"],
                           "NetworkMode": "esp_employee_default", "RestartPolicy": {"Name": "unless-stopped"},
                           "Links": ["/redis:/esp_employee-postgres-1/cache"], "Runtime": "io.containerd.kata"},
            "Mounts": [{"Type": "volume", "Name": "esp_employee_esp_pgdata", "Destination": "/var/lib/postgresql/data", "RW": true}],
            "NetworkSettings": {"Networks": {"esp_employee_default": {
                "Aliases": ["esp_employee-postgres-1", "postgres", "691c82cc1dbe"], "IPAMConfig": {"IPv4Address": "10.5.0.9"}}}}
        });
        let names = HashMap::from([("aaaa1111".repeat(8), "redis".to_string())]);
        let c = create_body(&inspect, &Ctx { image: "postgres:16".into(), names: &names, shares: &[] }).unwrap();
        let b = &c.body;
        assert!(b.get("Hostname").is_none(), "the old short id is not kept as hostname");
        assert_eq!(b["Labels"]["com.docker.compose.project"], "esp_employee");
        assert_eq!(b["Labels"][RESTART_LABEL], "unless-stopped");
        assert_eq!(b["HostConfig"]["Binds"].as_array().unwrap().len(), 1, "named volume not mounted twice");
        assert_eq!(b["HostConfig"]["Links"][0], "redis:cache");
        assert!(b["HostConfig"].get("Runtime").is_none());
        assert!(c.warnings.iter().any(|w| w.contains("runtime")));
        let ep = &b["NetworkingConfig"]["EndpointsConfig"]["esp_employee_default"];
        assert_eq!(ep["Aliases"], json!(["esp_employee-postgres-1", "postgres"]));
        assert_eq!(ep["IPAMConfig"]["IPv4Address"], "10.5.0.9");
    }

    #[test]
    fn container_network_mode_maps_ids_to_names() {
        let vpn = "4ef7532c3e86".to_string() + &"0".repeat(52);
        let names = HashMap::from([(vpn.clone(), "proxy-uk".to_string())]);
        let inspect = json!({"Id": "1".repeat(64), "Name": "/app", "Config": {},
            "HostConfig": {"NetworkMode": format!("container:{vpn}")},
            "NetworkSettings": {"Networks": {}}});
        let c = create_body(&inspect, &Ctx { image: "x".into(), names: &names, shares: &[] }).unwrap();
        assert_eq!(c.body["HostConfig"]["NetworkMode"], "container:proxy-uk");
        assert!(c.body.get("NetworkingConfig").is_none());
        assert_eq!(depends_on(&inspect, &names), ["proxy-uk"]);
        assert!(create_body(&json!({}), &Ctx { image: "x".into(), names: &names, shares: &[] }).is_err());
    }
}
