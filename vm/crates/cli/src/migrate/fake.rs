//! An in-memory Docker Engine API server on a unix socket, enough of it for `migrate` tests.
//! Every request is logged (method, path) so tests can prove what was (not) sent.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::{HashMap, HashSet};
use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use codecraft_engine_proto::http::ChunkedReader;
use serde_json::{Value, json};

#[derive(Default)]
pub struct Engine {
    pub id: String,
    pub arch: String,
    /// Summaries + `Architecture` + `Config.Volumes`.
    pub images: Vec<Value>,
    /// Inspect-shaped containers (also used as summaries).
    pub containers: Vec<Value>,
    pub volumes: Vec<Value>,
    /// Volume name → tar of its root as `v/…`.
    pub data: HashMap<String, Vec<u8>>,
    pub networks: Vec<Value>,
    pub log: Vec<(String, String)>,
    /// Volume names whose next archive upload fails half-way.
    pub fail_put_once: HashSet<String>,
    /// Flip a byte of every stored upload (simulates corruption).
    pub corrupt_put: bool,
    /// Size of generated image tars.
    pub image_tar_size: u64,
    pub seq: u64,
}

#[derive(Clone)]
pub struct Fake {
    pub engine: Arc<Mutex<Engine>>,
    pub sock: PathBuf,
    /// Body bytes received by uploads so far (for streaming checks).
    pub received: Arc<AtomicU64>,
}

impl Fake {
    pub fn start(dir: &std::path::Path, name: &str, engine: Engine) -> Fake {
        std::fs::create_dir_all(dir).unwrap();
        let sock = dir.join(format!("{name}.sock"));
        let _ = std::fs::remove_file(&sock);
        let listener = UnixListener::bind(&sock).unwrap();
        let fake = Fake { engine: Arc::new(Mutex::new(engine)), sock, received: Arc::new(AtomicU64::new(0)) };
        let f = fake.clone();
        thread::spawn(move || {
            for conn in listener.incoming() {
                let Ok(conn) = conn else { break };
                let f = f.clone();
                thread::spawn(move || {
                    let _ = f.serve(conn);
                });
            }
        });
        fake
    }

    pub fn methods(&self) -> Vec<(String, String)> {
        self.engine.lock().unwrap().log.clone()
    }

    fn serve(&self, conn: UnixStream) -> std::io::Result<()> {
        let mut w = conn.try_clone()?;
        let mut r = BufReader::new(conn);
        let mut line = String::new();
        r.read_line(&mut line)?;
        let mut parts = line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let target = parts.next().unwrap_or_default().to_string();
        let mut headers = HashMap::new();
        loop {
            let mut l = String::new();
            r.read_line(&mut l)?;
            let l = l.trim_end();
            if l.is_empty() {
                break;
            }
            if let Some((k, v)) = l.split_once(':') {
                headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
            }
        }
        let (path, q) = match target.split_once('?') {
            Some((p, q)) => (p.to_string(), parse_query(q)),
            None => (target.clone(), HashMap::new()),
        };
        self.engine.lock().unwrap().log.push((method.clone(), path.clone()));
        let mut body: Box<dyn Read> = if headers.get("transfer-encoding").is_some_and(|v| v.contains("chunked")) {
            Box::new(ChunkedReader::new(r))
        } else {
            let n = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
            Box::new(r.take(n))
        };
        let segs: Vec<String> = path.trim_start_matches('/').split('/').map(pct_decode).collect();
        let segs: Vec<&str> = segs.iter().map(String::as_str).collect();
        // Streamed endpoints first.
        match (method.as_str(), segs.as_slice()) {
            ("GET", ["images", "get"]) => {
                let names: Vec<String> = q.get("names").cloned().unwrap_or_default();
                let size = self.engine.lock().unwrap().image_tar_size;
                let mut head = format!("FAKEIMG {}\n", serde_json::to_string(&names).unwrap()).into_bytes();
                w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\n\r\n")?;
                w.write_all(&head)?;
                let chunk = vec![0x5au8; 64 * 1024];
                let mut left = size.saturating_sub(head.len() as u64);
                while left > 0 {
                    let n = left.min(chunk.len() as u64) as usize;
                    w.write_all(&chunk[..n])?;
                    left -= n as u64;
                }
                head.clear();
                return Ok(());
            }
            ("POST", ["images", "load"]) => {
                let mut first = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                let mut total = 0u64;
                loop {
                    let n = body.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    if first.len() < 4096 {
                        first.extend_from_slice(&buf[..n.min(4096)]);
                    }
                    total += n as u64;
                    self.received.fetch_add(n as u64, Ordering::SeqCst);
                }
                let text = String::from_utf8_lossy(&first).to_string();
                let names: Vec<String> = text
                    .lines()
                    .next()
                    .and_then(|l| l.strip_prefix("FAKEIMG "))
                    .and_then(|j| serde_json::from_str(j).ok())
                    .unwrap_or_default();
                let mut e = self.engine.lock().unwrap();
                e.seq += 1;
                let id = format!("sha256:loaded{}", e.seq);
                let tags: Vec<String> = names.iter().filter(|n| !n.starts_with("sha256:")).cloned().collect();
                let arch = e.arch.clone();
                e.images.push(json!({"Id": id, "RepoTags": tags, "Size": total, "Architecture": arch, "Config": {}}));
                drop(e);
                let msg = if tags.is_empty() {
                    format!("{{\"stream\":\"Loaded image ID: {id}\\n\"}}\n")
                } else {
                    format!("{{\"stream\":\"Loaded image: {}\\n\"}}\n", tags[0])
                };
                return respond(&mut w, 200, msg.as_bytes());
            }
            ("GET", ["containers", id, "archive"]) => {
                let e = self.engine.lock().unwrap();
                let vol = helper_volume(&e, id);
                let Some(vol) = vol else { return respond(&mut w, 404, br#"{"message":"no such container"}"#) };
                let data = e.data.get(&vol).cloned().unwrap_or_else(empty_volume_tar);
                drop(e);
                w.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/x-tar\r\n\r\n")?;
                return w.write_all(&data);
            }
            ("PUT", ["containers", id, "archive"]) => {
                let vol = helper_volume(&self.engine.lock().unwrap(), id);
                let Some(vol) = vol else { return respond(&mut w, 404, br#"{"message":"no such container"}"#) };
                let fail = self.engine.lock().unwrap().fail_put_once.remove(&vol);
                let mut data = Vec::new();
                let mut buf = vec![0u8; 64 * 1024];
                loop {
                    let n = body.read(&mut buf)?;
                    if n == 0 {
                        break;
                    }
                    data.extend_from_slice(&buf[..n]);
                    self.received.fetch_add(n as u64, Ordering::SeqCst);
                    if fail && data.len() > 1024 {
                        // Keep a partial copy and drop the connection.
                        data.truncate(1024);
                        self.engine.lock().unwrap().data.insert(vol, data);
                        return Ok(());
                    }
                }
                let mut e = self.engine.lock().unwrap();
                if e.corrupt_put
                    && let Some(b) = data.get_mut(4000)
                {
                    *b ^= 1;
                }
                e.data.insert(vol, data);
                return respond(&mut w, 200, b"");
            }
            _ => {}
        }
        let mut raw = Vec::new();
        body.read_to_end(&mut raw)?;
        let req: Value = serde_json::from_slice(&raw).unwrap_or(Value::Null);
        let (status, resp) = self.handle(&method, &segs, &q, &req);
        respond(&mut w, status, resp.to_string().as_bytes())
    }

    fn handle(&self, method: &str, segs: &[&str], q: &HashMap<String, Vec<String>>, req: &Value) -> (u16, Value) {
        let mut e = self.engine.lock().unwrap();
        let first = |k: &str| q.get(k).and_then(|v| v.first()).cloned().unwrap_or_default();
        match (method, segs) {
            ("GET", ["info"]) => (200, json!({"ID": e.id, "Architecture": e.arch})),
            ("GET", ["images", "json"]) => (200, Value::Array(e.images.clone())),
            ("GET", ["images", r, "json"]) => match find_image(&e, r) {
                Some(i) => (200, i.clone()),
                None => (404, json!({"message": "no such image"})),
            },
            ("POST", ["images", "create"]) => {
                e.seq += 1;
                let id = format!("sha256:pulled{}", e.seq);
                let arch = e.arch.clone();
                e.images.push(json!({"Id": id, "RepoTags": [format!("{}:{}", first("fromImage"), first("tag"))], "Size": 8, "Architecture": arch, "Config": {}}));
                (200, json!({"status": "pulled"}))
            }
            ("GET", ["containers", "json"]) => {
                let filters: Value = serde_json::from_str(&first("filters")).unwrap_or(json!({}));
                let all = first("all") == "1";
                let list: Vec<Value> = e
                    .containers
                    .iter()
                    .filter(|c| all || c["State"] == "running" || filters.get("status").is_some())
                    .filter(|c| container_matches(c, &filters))
                    .cloned()
                    .collect();
                (200, Value::Array(list))
            }
            ("GET", ["containers", id, "json"]) => match find_container(&e, id) {
                Some(i) => (200, e.containers[i].clone()),
                None => (404, json!({"message": "no such container"})),
            },
            ("POST", ["containers", "create"]) => {
                let name = first("name");
                if e.containers.iter().any(|c| c["Name"] == format!("/{name}")) {
                    return (409, json!({"message": "Conflict. The container name is already in use"}));
                }
                let image = req["Image"].as_str().unwrap_or_default().to_string();
                let Some(img) = find_image(&e, &image).cloned() else {
                    return (404, json!({"message": format!("No such image: {image}")}));
                };
                e.seq += 1;
                let id = format!("{:064x}", e.seq + 0xc0ffee);
                let mut mounts = Vec::new();
                for m in req.pointer("/HostConfig/Mounts").and_then(Value::as_array).into_iter().flatten() {
                    if m["Type"] == "volume" {
                        mounts.push(json!({"Type": "volume", "Name": m["Source"], "Destination": m["Target"], "RW": !m["ReadOnly"].as_bool().unwrap_or(false)}));
                    }
                }
                for b in req
                    .pointer("/HostConfig/Binds")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_str)
                {
                    let mut p = b.split(':');
                    let (src, dst) = (p.next().unwrap_or_default(), p.next().unwrap_or_default());
                    if !src.starts_with('/') {
                        mounts.push(json!({"Type": "volume", "Name": src, "Destination": dst, "RW": true}));
                    } else {
                        mounts.push(json!({"Type": "bind", "Source": src, "Destination": dst, "RW": true}));
                    }
                }
                for m in &mounts {
                    if m["Type"] == "volume" && !e.volumes.iter().any(|v| v["Name"] == m["Name"]) {
                        let n = m["Name"].clone();
                        e.volumes.push(json!({"Name": n, "Driver": "local", "Labels": {}, "Options": null}));
                    }
                }
                let c = json!({
                    "Id": id, "Name": format!("/{name}"), "Names": [format!("/{name}")], "State": "created",
                    "Image": img["Id"], "ImageID": img["Id"], "Labels": req["Labels"].clone(),
                    "Config": req.clone(), "HostConfig": req["HostConfig"].clone(), "Mounts": mounts,
                    "NetworkSettings": {"Networks": req.pointer("/NetworkingConfig/EndpointsConfig").cloned().unwrap_or(json!({}))}
                });
                e.containers.push(c);
                (201, json!({"Id": id, "Warnings": []}))
            }
            ("POST", ["containers", id, "stop"]) => match find_container(&e, id) {
                Some(i) => {
                    e.containers[i]["State"] = json!("exited");
                    (204, Value::Null)
                }
                None => (404, json!({"message": "no such container"})),
            },
            ("POST", ["containers", id, "update"]) => match find_container(&e, id) {
                Some(i) => {
                    e.containers[i]["HostConfig"]["RestartPolicy"] = req["RestartPolicy"].clone();
                    (200, json!({"Warnings": []}))
                }
                None => (404, json!({"message": "no such container"})),
            },
            ("DELETE", ["containers", id]) => match find_container(&e, id) {
                Some(i) => {
                    e.containers.remove(i);
                    (204, Value::Null)
                }
                None => (404, json!({"message": "no such container"})),
            },
            ("GET", ["volumes"]) => (200, json!({"Volumes": e.volumes.clone()})),
            ("GET", ["volumes", name]) => match e.volumes.iter().find(|v| v["Name"] == *name) {
                Some(v) => (200, v.clone()),
                None => (404, json!({"message": "no such volume"})),
            },
            ("POST", ["volumes", "create"]) => {
                let name = req["Name"].as_str().unwrap_or_default().to_string();
                if !e.volumes.iter().any(|v| v["Name"] == name.as_str()) {
                    e.volumes.push(
                        json!({"Name": name, "Driver": "local", "Labels": req["Labels"], "Options": req["DriverOpts"]}),
                    );
                }
                (201, json!({"Name": name}))
            }
            ("DELETE", ["volumes", name]) => {
                if e.containers.iter().any(|c| mounts_volume(c, name)) {
                    return (409, json!({"message": "volume is in use"}));
                }
                e.volumes.retain(|v| v["Name"] != *name);
                e.data.remove(*name);
                (204, Value::Null)
            }
            ("GET", ["system", "df"]) => {
                let vols: Vec<Value> = e
                    .volumes
                    .iter()
                    .map(|v| {
                        let n = v["Name"].as_str().unwrap_or_default();
                        let size = e.data.get(n).map_or(0, |d| d.len() as i64);
                        let refs = e.containers.iter().filter(|c| mounts_volume(c, n)).count();
                        json!({"Name": n, "UsageData": {"Size": size, "RefCount": refs}})
                    })
                    .collect();
                (200, json!({"Volumes": vols}))
            }
            ("GET", ["networks"]) => (200, Value::Array(e.networks.clone())),
            ("GET", ["networks", id]) => match e.networks.iter().find(|n| n["Id"] == *id || n["Name"] == *id) {
                Some(n) => (200, n.clone()),
                None => (404, json!({"message": "no such network"})),
            },
            ("POST", ["networks", "create"]) => {
                e.seq += 1;
                let id = format!("net{}", e.seq);
                let mut n = req.clone();
                n["Id"] = json!(id);
                e.networks.push(n);
                (201, json!({"Id": id}))
            }
            _ => (404, json!({"message": format!("fake: no route for {method} /{}", segs.join("/"))})),
        }
    }
}

fn respond(w: &mut UnixStream, status: u16, body: &[u8]) -> std::io::Result<()> {
    write!(w, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
    w.write_all(body)
}

fn find_image<'a>(e: &'a Engine, r: &str) -> Option<&'a Value> {
    e.images.iter().find(|i| {
        i["Id"] == r
            || i["RepoTags"]
                .as_array()
                .is_some_and(|t| t.iter().any(|t| t == r || t.as_str() == Some(&format!("{r}:latest"))))
    })
}

fn find_container(e: &Engine, id: &str) -> Option<usize> {
    e.containers.iter().position(|c| c["Id"] == id || c["Name"] == format!("/{id}"))
}

fn mounts_volume(c: &Value, name: &str) -> bool {
    c["Mounts"].as_array().is_some_and(|m| m.iter().any(|m| m["Type"] == "volume" && m["Name"] == name))
}

fn helper_volume(e: &Engine, id: &str) -> Option<String> {
    let c = &e.containers[find_container(e, id)?];
    c["Mounts"]
        .as_array()?
        .iter()
        .find(|m| m["Destination"] == "/ccmigrate/v")
        .and_then(|m| m["Name"].as_str())
        .map(str::to_string)
}

fn container_matches(c: &Value, filters: &Value) -> bool {
    if let Some(labels) = filters.get("label").and_then(Value::as_array) {
        for l in labels.iter().filter_map(Value::as_str) {
            let (k, v) = l.split_once('=').map_or((l, None), |(k, v)| (k, Some(v)));
            match (c["Labels"].get(k), v) {
                (None, _) => return false,
                (Some(have), Some(v)) if have != v => return false,
                _ => {}
            }
        }
    }
    if let Some(vols) = filters.get("volume").and_then(Value::as_array)
        && !vols.iter().filter_map(Value::as_str).any(|v| mounts_volume(c, v))
    {
        return false;
    }
    if let Some(st) = filters.get("status").and_then(Value::as_array)
        && !st.iter().any(|s| *s == c["State"])
    {
        return false;
    }
    true
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::new();
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && i + 2 < b.len()
            && let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(if b[i] == b'+' { b' ' } else { b[i] });
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn parse_query(q: &str) -> HashMap<String, Vec<String>> {
    let mut m: HashMap<String, Vec<String>> = HashMap::new();
    for pair in q.split('&') {
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        m.entry(pct_decode(k)).or_default().push(pct_decode(v));
    }
    m
}

pub fn empty_volume_tar() -> Vec<u8> {
    let mut b = super::tarscan::tests::TarBuilder::default();
    b.add(super::tarscan::tests::E::dir("v/"));
    b.finish()
}
