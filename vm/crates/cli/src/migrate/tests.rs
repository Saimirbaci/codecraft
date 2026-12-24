//! `migrate` against two fake engines.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{self, Read};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU32, Ordering};

use serde_json::{Value, json};

use super::api::{Api, Side};
use super::fake::{Engine, Fake};
use super::plan::HostFacts;
use super::tarscan::tests::{E, TarBuilder};
use super::*;

static N: AtomicU32 = AtomicU32::new(0);

fn scratch() -> PathBuf {
    // Short path: unix socket paths are limited to ~104 bytes.
    let d = PathBuf::from(format!("/tmp/ccm-{}-{}", std::process::id(), N.fetch_add(1, Ordering::SeqCst)));
    let _ = std::fs::remove_dir_all(&d);
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn pg_tar() -> Vec<u8> {
    let big = vec![0xabu8; 300_000];
    let mut b = TarBuilder::default();
    b.add(E { mode: 0o700, uid: 999, gid: 999, ..E::dir("v/") })
        .add(E { mode: 0o600, uid: 999, gid: 999, ..E::file("v/PG_VERSION", b"16\n") })
        .add(E { uid: 999, gid: 999, ..E::file("v/base/16384/1259", &big) })
        .add(E::link("v/current", b'2', "PG_VERSION"));
    b.finish()
}

fn small_tar(content: &[u8]) -> Vec<u8> {
    let mut b = TarBuilder::default();
    b.add(E::dir("v/")).add(E::file("v/data.txt", content));
    b.finish()
}

fn source() -> Engine {
    let mut e = Engine { id: "SRC".into(), arch: "arm64".into(), image_tar_size: 200_000, ..Engine::default() };
    e.images = vec![
        json!({"Id": "sha256:alp", "RepoTags": ["alpine:latest"], "Size": 8_000_000, "Architecture": "arm64", "Config": {}}),
        json!({"Id": "sha256:pg", "RepoTags": ["postgres:16"], "Size": 400_000_000, "Architecture": "arm64",
               "Config": {"Volumes": {"/var/lib/postgresql/data": {}}}}),
        json!({"Id": "sha256:old", "RepoTags": ["legacy:1"], "Size": 50_000_000, "Architecture": "amd64", "Config": {}}),
    ];
    let proj = json!({"com.docker.compose.project": "proj", "com.docker.compose.volume": "pgdata"});
    e.volumes = vec![
        json!({"Name": "proj_pgdata", "Driver": "local", "Labels": proj, "Options": null}),
        json!({"Name": "orphan", "Driver": "local", "Labels": {}, "Options": null}),
        json!({"Name": "busy", "Driver": "local", "Labels": {}, "Options": null}),
    ];
    e.data.insert("proj_pgdata".into(), pg_tar());
    e.data.insert("orphan".into(), small_tar(b"orphan data"));
    e.data.insert("busy".into(), small_tar(b"busy data"));
    e.networks = vec![
        json!({"Id": "n-bridge", "Name": "bridge", "Driver": "bridge", "Labels": {}}),
        json!({"Id": "n-proj", "Name": "proj_default", "Driver": "bridge", "Labels": {"com.docker.compose.project": "proj"},
               "IPAM": {"Config": [{"Subnet": "192.168.183.0/24", "Gateway": "192.168.183.1"}]}, "Options": {}}),
    ];
    let c = |id: &str, name: &str, state: &str, image: &str, vol: Option<&str>, labels: Value, net: &str| {
        let mounts: Vec<Value> = vol
            .map(|v| vec![json!({"Type": "volume", "Name": v, "Destination": "/data", "RW": true})])
            .unwrap_or_default();
        json!({
            "Id": format!("{id:0<64}"), "Name": format!("/{name}"), "Names": [format!("/{name}")], "State": state,
            "Image": image, "ImageID": image, "Labels": labels.clone(), "Mounts": mounts,
            "Config": {"Image": "x", "Labels": labels, "Env": ["A=1"]},
            "HostConfig": {"NetworkMode": net, "RestartPolicy": {"Name": "always", "MaximumRetryCount": 0},
                           "Binds": vol.map(|v| vec![format!("{v}:/data")]).unwrap_or_default()},
            "NetworkSettings": {"Networks": {net: {"Aliases": [name], "IPAMConfig": null}}}
        })
    };
    let mut db = c(
        "aa",
        "proj-db-1",
        "exited",
        "sha256:pg",
        Some("proj_pgdata"),
        json!({"com.docker.compose.project": "proj"}),
        "proj_default",
    );
    db["Config"]["Image"] = json!("postgres:16");
    e.containers = vec![
        db,
        c("bb", "busy-1", "running", "sha256:alp", Some("busy"), json!({}), "bridge"),
        c("cc", "legacy-1", "created", "sha256:old", None, json!({}), "bridge"),
    ];
    e
}

fn target() -> Engine {
    Engine { id: "DST".into(), arch: "arm64".into(), ..Engine::default() }
}

fn facts() -> HostFacts {
    HostFacts { host_free: Some(500_000_000_000), guest_free: Some(60_000_000_000), arch: "arm64".into() }
}

struct Run {
    src: Fake,
    dst: Fake,
    home: PathBuf,
}

fn setup(src: Engine, dst: Engine) -> Run {
    let dir = scratch();
    let src = Fake::start(&dir, "s", src);
    let dst = Fake::start(&dir, "d", dst);
    Run { src, dst, home: dir.join("home") }
}

impl Run {
    fn go(&self, opts: &Options, facts: &HostFacts) -> (Outcome, Vec<Value>) {
        let mut out = Out::capture();
        let r =
            migrate(&self.src.sock, &self.dst.sock, &self.home, opts, facts, vec!["/Users".into()], &mut out).unwrap();
        (r, out.captured.unwrap())
    }
}

fn writes(f: &Fake) -> Vec<(String, String)> {
    f.methods().into_iter().filter(|(m, _)| m != "GET").collect()
}

fn opts() -> Options {
    Options { from: "x".into(), ..Options::default() }
}

fn event<'a>(events: &'a [Value], kind: &str, name: &str) -> Vec<&'a Value> {
    events.iter().filter(|e| e["event"] == "item" && e["kind"] == kind && e["name"] == name).collect()
}

#[test]
fn dry_run_only_reads_and_reports_the_plan() {
    let r = setup(source(), target());
    let (outcome, events) = r.go(&Options { dry_run: true, stop_source: true, ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok);
    assert!(writes(&r.src).is_empty(), "source got {:?}", writes(&r.src));
    assert!(writes(&r.dst).is_empty(), "target got {:?}", writes(&r.dst));
    let plan = &events[0];
    assert_eq!(plan["event"], "plan");
    assert_eq!(plan["ok"], true);
    let items = plan["items"].as_array().unwrap();
    let find = |k: &str, n: &str| items.iter().find(|i| i["kind"] == k && i["name"] == n).unwrap().clone();
    assert_eq!(find("image", "legacy:1")["action"], "skip");
    assert!(find("image", "legacy:1")["reason"].as_str().unwrap().contains("amd64"));
    assert_eq!(find("image", "postgres:16")["action"], "copy");
    assert_eq!(find("volume", "busy")["action"], "copy");
    assert_eq!(plan["to_stop"], json!(["busy-1"]));
    assert_eq!(find("network", "proj_default")["action"], "create");
    assert_eq!(find("container", "proj-db-1")["action"], "create");
    assert_eq!(find("container", "proj-db-1")["project"], "proj");
    assert_eq!(find("container", "legacy-1")["action"], "blocked");
    assert!(items.iter().all(|i| i["name"] != "bridge"), "builtin networks are not migrated");
    assert_eq!(events.last().unwrap()["event"], "done");
    // Nothing was stopped.
    assert_eq!(r.src.engine.lock().unwrap().containers[1]["State"], "running");
}

#[test]
fn a_volume_in_use_refuses_the_run_without_writing_anything() {
    let r = setup(source(), target());
    let (outcome, events) = r.go(&opts(), &facts());
    assert_eq!(outcome, Outcome::Failed);
    let plan = &events[0];
    assert_eq!(plan["ok"], false);
    let refusal = plan["refusal"].as_str().unwrap();
    assert!(refusal.contains("busy (used by busy-1)") && refusal.contains("--stop-source"), "{refusal}");
    assert!(writes(&r.src).is_empty(), "{:?}", writes(&r.src));
    assert!(writes(&r.dst).is_empty(), "{:?}", writes(&r.dst));
    // Narrowing to the project avoids the busy volume.
    let (outcome, _) = r.go(&Options { projects: vec!["proj".into()], ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok);
    let dst = r.dst.engine.lock().unwrap();
    assert!(dst.volumes.iter().any(|v| v["Name"] == "proj_pgdata"));
    assert!(!dst.volumes.iter().any(|v| v["Name"] == "busy" || v["Name"] == "orphan"));
}

#[test]
fn disk_preflight_refuses_when_less_than_5_gb_would_remain() {
    let r = setup(source(), target());
    let tight = HostFacts { host_free: Some(5 * 1024 * 1024 * 1024 + 100), ..facts() };
    let (outcome, events) = r.go(&Options { stop_source: true, ..opts() }, &tight);
    assert_eq!(outcome, Outcome::Failed);
    assert!(events[0]["refusal"].as_str().unwrap().contains("not enough disk space"), "{}", events[0]);
    assert!(writes(&r.src).is_empty() && writes(&r.dst).is_empty());
    let small_guest = HostFacts { guest_free: Some(1000), ..facts() };
    let (outcome, events) = r.go(&Options { stop_source: true, ..opts() }, &small_guest);
    assert_eq!(outcome, Outcome::Failed);
    assert!(events[0]["refusal"].as_str().unwrap().contains("data disk"));
}

#[test]
fn full_migration_copies_verifies_and_never_harms_the_source() {
    let r = setup(source(), target());
    let before = source();
    let (outcome, events) = r.go(&Options { stop_source: true, ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok, "{events:#?}");

    // Source: only helper containers were created/removed, busy-1 stopped, nothing else.
    for (m, p) in writes(&r.src) {
        let ok = (m == "POST" && p == "/containers/create")
            || (m == "DELETE" && p.starts_with("/containers/"))
            || (m == "POST" && p.ends_with("/stop"));
        assert!(ok, "unexpected source write {m} {p}");
    }
    let src = r.src.engine.lock().unwrap();
    assert_eq!(src.containers.len(), 3, "helpers removed, originals kept");
    assert_eq!(src.containers[1]["State"], "exited");
    assert_eq!(src.data, before.data, "source volumes untouched");
    assert_eq!(src.volumes, before.volumes);
    drop(src);
    // DELETEs on the source only ever hit helpers.
    let src_deletes: Vec<_> = writes(&r.src).into_iter().filter(|(m, _)| m == "DELETE").collect();
    assert_eq!(src_deletes.len(), 3, "{:?}", writes(&r.src));

    let dst = r.dst.engine.lock().unwrap();
    for v in ["proj_pgdata", "orphan", "busy"] {
        assert_eq!(dst.data.get(v), before.data.get(v), "volume {v} copied byte for byte");
    }
    let vol = dst.volumes.iter().find(|v| v["Name"] == "proj_pgdata").unwrap();
    assert_eq!(vol["Labels"]["com.docker.compose.project"], "proj");
    let db = dst.containers.iter().find(|c| c["Name"] == "/proj-db-1").unwrap();
    assert_eq!(db["State"], "created");
    assert_eq!(db["HostConfig"]["RestartPolicy"]["Name"], "no");
    assert_eq!(db["Config"]["Labels"][container::RESTART_LABEL], "always");
    assert_eq!(db["Config"]["Labels"]["com.docker.compose.project"], "proj");
    assert_eq!(db["Config"]["Image"], "postgres:16");
    assert!(dst.containers.iter().all(|c| c["Name"] != "/legacy-1"));
    assert_eq!(dst.containers.iter().filter(|c| plan::is_helper(c)).count(), 0, "target helpers removed");
    let net = dst.networks.iter().find(|n| n["Name"] == "proj_default").unwrap();
    assert_eq!(net["IPAM"]["Config"][0]["Subnet"], "192.168.183.0/24");
    assert!(dst.images.iter().any(|i| i["RepoTags"] == json!(["postgres:16"])));
    assert!(!dst.images.iter().any(|i| i["RepoTags"] == json!(["legacy:1"])));
    drop(dst);
    let done = events.iter().find(|e| e["event"] == "done").unwrap();
    assert_eq!(done["ok"], true);
    assert_eq!(done["stopped_source_containers"], json!(["busy-1"]));
    assert!(event(&events, "volume", "proj_pgdata").iter().any(|e| e["status"] == "done"));

    // A rerun skips everything and writes nothing but helper cleanup checks.
    let n_dst = writes(&r.dst).len();
    let (outcome, events) = r.go(&Options { stop_source: true, ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok);
    assert_eq!(writes(&r.dst).len(), n_dst, "rerun wrote to the target: {:?}", &writes(&r.dst)[n_dst..]);
    let plan = &events[0];
    assert!(
        plan["items"].as_array().unwrap().iter().all(|i| i["action"] == "skip" || i["action"] == "blocked"),
        "{plan}"
    );

    // Restoring restart policies.
    let mut out = Out::capture();
    let n = run::restore_restart_policies(&Api::new(&r.dst.sock, Side::Target), &mut out).unwrap();
    assert_eq!(n, 2, "proj-db-1 and busy-1 (legacy-1 was not migrated)");
    let dst = r.dst.engine.lock().unwrap();
    let db = dst.containers.iter().find(|c| c["Name"] == "/proj-db-1").unwrap();
    assert_eq!(db["HostConfig"]["RestartPolicy"]["Name"], "always");
    assert_eq!(db["State"], "created", "restoring the policy starts nothing");
}

#[test]
fn an_interrupted_volume_copy_is_redone_on_the_next_run() {
    let mut dst = target();
    dst.fail_put_once.insert("orphan".into());
    let r = setup(source(), dst);
    let o = Options { only: Some(Kind::Volume), volumes: vec!["orphan".into()], ..opts() };
    let (outcome, events) = r.go(&o, &facts());
    assert_eq!(outcome, Outcome::Failed);
    assert!(event(&events, "volume", "orphan").iter().any(|e| e["status"] == "failed"));
    let st = state::StateFile::load(&r.home, &r.src.sock.display().to_string()).unwrap();
    assert_eq!(st.state.volumes["orphan"], state::VolumeState { created: true, done: false, ..Default::default() });
    assert!(r.dst.engine.lock().unwrap().data.get("orphan") != source().data.get("orphan"), "partial copy");

    let (outcome, events) = r.go(&o, &facts());
    assert_eq!(outcome, Outcome::Ok, "{events:#?}");
    assert!(writes(&r.dst).contains(&("DELETE".into(), "/volumes/orphan".into())));
    assert_eq!(r.dst.engine.lock().unwrap().data.get("orphan"), source().data.get("orphan"));
    let st = state::StateFile::load(&r.home, &r.src.sock.display().to_string()).unwrap();
    assert!(st.state.volumes["orphan"].done);
}

#[test]
fn a_non_empty_target_volume_is_never_overwritten() {
    let mut dst = target();
    dst.volumes.push(json!({"Name": "orphan", "Driver": "local", "Labels": {}, "Options": null}));
    dst.data.insert("orphan".into(), small_tar(b"precious target data"));
    dst.volumes.push(json!({"Name": "busy", "Driver": "local", "Labels": {}, "Options": null}));
    let r = setup(source(), dst);
    let o = Options {
        only: Some(Kind::Volume),
        volumes: vec!["orphan".into(), "busy".into()],
        stop_source: true,
        ..opts()
    };
    let (outcome, events) = r.go(&o, &facts());
    assert_eq!(outcome, Outcome::Ok, "{events:#?}");
    let items = events[0]["items"].as_array().unwrap().clone();
    let orphan = items.iter().find(|i| i["name"] == "orphan").unwrap();
    assert_eq!(orphan["action"], "skip");
    // The empty, unused one is replaced.
    assert_eq!(items.iter().find(|i| i["name"] == "busy").unwrap()["action"], "copy");
    let d = r.dst.engine.lock().unwrap();
    assert_eq!(d.data.get("orphan"), Some(&small_tar(b"precious target data")));
    assert_eq!(d.data.get("busy"), source().data.get("busy"));
    drop(d);
    assert!(!writes(&r.dst).contains(&("DELETE".into(), "/volumes/orphan".into())));
}

#[test]
fn leftover_helpers_are_removed_and_nothing_else() {
    let mut src = source();
    src.containers.push(json!({"Id": format!("{:0<64}", "dd"), "Name": "/ccmigrate-source-1-0", "Names": ["/ccmigrate-source-1-0"],
        "State": "created", "Labels": {"dev.codecraft.migrate": "1"}, "Mounts": [{"Type": "volume", "Name": "orphan", "Destination": "/ccmigrate/v"}]}));
    let r = setup(src, target());
    let o = Options { only: Some(Kind::Volume), volumes: vec!["orphan".into()], ..opts() };
    // The leftover helper is not counted as a user of the volume (it is not running anyway).
    let (outcome, _) = r.go(&o, &facts());
    assert_eq!(outcome, Outcome::Ok);
    let s = r.src.engine.lock().unwrap();
    assert_eq!(s.containers.len(), 3);
    assert!(s.containers.iter().all(|c| !plan::is_helper(c)));
    drop(s);
    assert!(writes(&r.src).contains(&("DELETE".into(), format!("/containers/{:0<64}", "dd"))));
}

#[test]
fn a_corrupted_copy_fails_verification_and_is_not_marked_done() {
    let mut dst = target();
    dst.corrupt_put = true;
    let r = setup(source(), dst);
    let o = Options { only: Some(Kind::Volume), volumes: vec!["proj_pgdata".into()], ..opts() };
    let (outcome, events) = r.go(&o, &facts());
    assert_eq!(outcome, Outcome::Failed);
    let failed = event(&events, "volume", "proj_pgdata");
    assert!(
        failed.iter().any(|e| e["status"] == "failed" && e["message"].as_str().unwrap().contains("verification")),
        "{failed:?}"
    );
    let st = state::StateFile::load(&r.home, &r.src.sock.display().to_string()).unwrap();
    assert!(!st.state.volumes["proj_pgdata"].done);
}

#[test]
fn containers_whose_volumes_are_missing_are_not_created() {
    let r = setup(source(), target());
    let (outcome, events) =
        r.go(&Options { only: Some(Kind::Container), projects: vec!["proj".into()], ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok);
    let item = events[0]["items"].as_array().unwrap().iter().find(|i| i["name"] == "proj-db-1").unwrap().clone();
    assert_eq!(item["action"], "blocked");
    assert!(item["reason"].as_str().unwrap().contains("proj_pgdata"));
    assert!(r.dst.engine.lock().unwrap().containers.is_empty());
}

/// A reader that produces `total` bytes and checks that the server has received all but a
/// bounded window of them: the body is streamed, never collected in memory first.
struct Generator {
    produced: u64,
    total: u64,
    received: std::sync::Arc<std::sync::atomic::AtomicU64>,
    max_lag: u64,
}

impl Read for Generator {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
        loop {
            let lag = self.produced - self.received.load(Ordering::SeqCst);
            self.max_lag = self.max_lag.max(lag);
            if lag <= 4 * 1024 * 1024 || std::time::Instant::now() > deadline {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let n = (self.total - self.produced).min(buf.len() as u64) as usize;
        buf[..n].fill(7);
        self.produced += n as u64;
        Ok(n)
    }
}

#[test]
fn uploads_and_downloads_stream_with_bounded_buffers() {
    let r = setup(Engine { image_tar_size: 64 * 1024 * 1024, ..source() }, target());
    let api = Api::new(&r.dst.sock, Side::Target);
    let total = 64 * 1024 * 1024;
    let mut g = Generator { produced: 0, total, received: r.dst.received.clone(), max_lag: 0 };
    let mut last = 0;
    api.send_stream("POST", "/images/load", "application/x-tar", &mut g, &mut |n| last = n).unwrap();
    assert_eq!(last, total);
    assert_eq!(r.dst.received.load(Ordering::SeqCst), total);
    // The generator would have waited forever (10 s) had the client buffered; the lag stayed
    // within socket buffers plus one chunk.
    assert!(g.max_lag <= 4 * 1024 * 1024 + super::api::STREAM_BUF as u64, "lag {}", g.max_lag);
    // Download: a 64 MiB image tar arrives as a stream.
    let src = Api::new(&r.src.sock, Side::Source);
    let mut body = src.get_stream("/images/get?names=alpine%3Alatest").unwrap();
    let mut buf = vec![0u8; 1 << 16];
    let mut got = 0u64;
    loop {
        let n = body.read(&mut buf).unwrap();
        if n == 0 {
            break;
        }
        got += n as u64;
    }
    assert_eq!(got, 64 * 1024 * 1024);
    // An image migration moves the whole stream across.
    r.dst.received.store(0, Ordering::SeqCst);
    let (outcome, events) = r.go(&Options { only: Some(Kind::Image), ..opts() }, &facts());
    assert_eq!(outcome, Outcome::Ok, "{events:#?}");
    assert_eq!(r.dst.received.load(Ordering::SeqCst), 2 * 64 * 1024 * 1024, "alpine + postgres");
}

#[test]
fn errors_from_the_target_are_reported_not_panics() {
    let r = setup(source(), target());
    let api = Api::new(&r.dst.sock, Side::Target);
    let e = api.get("/containers/nope/json").unwrap_err();
    assert!(e.contains("404") && e.contains("no such container"), "{e}");
    let e = api
        .send_stream(
            "PUT",
            "/containers/nope/archive?path=%2F",
            "application/x-tar",
            &mut io::repeat(0).take(1 << 20),
            &mut |_| {},
        )
        .unwrap_err();
    assert!(e.contains("404") || e.contains("target PUT"), "{e}");
}

#[test]
fn same_engine_is_refused() {
    let r = setup(source(), Engine { id: "SRC".into(), ..target() });
    let mut out = Out::capture();
    let e = migrate(&r.src.sock, &r.dst.sock, &r.home, &opts(), &facts(), vec![], &mut out).unwrap_err();
    assert!(e.contains("same engine"));
}

#[test]
fn args_and_contexts() {
    let a = |v: &[&str]| parse_args(&v.iter().map(|s| s.to_string()).collect::<Vec<_>>());
    let o = a(&["--from", "orbstack", "--dry-run", "--only", "volumes", "--volume=db", "--project", "p", "--json"])
        .unwrap();
    assert_eq!(o.from, "orbstack");
    assert!(o.dry_run && o.json);
    assert_eq!(o.only, Some(Kind::Volume));
    assert_eq!(o.volumes, ["db"]);
    assert_eq!(o.projects, ["p"]);
    assert!(a(&["--dry-run"]).is_err());
    assert!(a(&["--from"]).is_err());
    assert!(a(&["--from", "x", "--only", "pods"]).is_err());
    assert!(a(&["--restore-restart-policies"]).is_ok());

    let dir = scratch();
    let meta = dir.join("contexts/meta/abc");
    std::fs::create_dir_all(&meta).unwrap();
    std::fs::write(
        meta.join("meta.json"),
        r#"{"Name":"orbstack","Endpoints":{"docker":{"Host":"unix:///Users/me/.orbstack/run/docker.sock"}}}"#,
    )
    .unwrap();
    let meta2 = dir.join("contexts/meta/def");
    std::fs::create_dir_all(&meta2).unwrap();
    std::fs::write(
        meta2.join("meta.json"),
        r#"{"Name":"remote","Endpoints":{"docker":{"Host":"tcp://1.2.3.4:2376"}}}"#,
    )
    .unwrap();
    assert_eq!(resolve_source("orbstack", Some(&dir)).unwrap(), PathBuf::from("/Users/me/.orbstack/run/docker.sock"));
    assert!(resolve_source("remote", Some(&dir)).unwrap_err().contains("only unix sockets"));
    assert!(resolve_source("nope", Some(&dir)).is_err());
    assert_eq!(resolve_source("unix:///x/d.sock", Some(&dir)).unwrap(), PathBuf::from("/x/d.sock"));
    assert_eq!(resolve_source("/x/d.sock", Some(&dir)).unwrap(), PathBuf::from("/x/d.sock"));
}
