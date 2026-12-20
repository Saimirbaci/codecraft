//! The Docker panel over an engine socket (no `docker` program): lists, engine info, live stats,
//! actions, logs, inspect and event-driven reloads, against a fake engine.
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use codecraft_engine::Session;
use codecraft_engine::docker::{self, api::ApiMode};
use serde_json::{Value, json};

/// The short id the panel shows (and sends back in commands).
const WEB: &str = "c1web0000000";

#[derive(Default)]
struct Fake {
    running: bool,
    cpu: u64,
    calls: Vec<String>,
    events: Vec<UnixStream>,
}

fn respond(s: &mut UnixStream, status: &str, headers: &str, body: &[u8]) {
    let _ = s.write_all(format!("HTTP/1.1 {status}\r\n{headers}\r\n").as_bytes());
    let _ = s.write_all(body);
}

fn json_body(s: &mut UnixStream, v: &Value) {
    let b = v.to_string();
    respond(s, "200 OK", &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()), b.as_bytes());
}

fn chunk(s: &mut UnixStream, data: &[u8]) {
    let _ = s.write_all(format!("{:x}\r\n", data.len()).as_bytes());
    let _ = s.write_all(data);
    let _ = s.write_all(b"\r\n");
}

fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![stream, 0, 0, 0];
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

/// Tell every events listener that a container changed.
fn emit(fake: &Arc<Mutex<Fake>>, action: &str) {
    let ev = json!({ "Type": "container", "Action": action, "Actor": { "ID": WEB, "Attributes": { "name": "web" } } });
    let line = format!("{ev}\n");
    for s in &mut fake.lock().unwrap().events {
        chunk(s, line.as_bytes());
    }
}

fn containers(running: bool) -> Value {
    json!([
        {"Id": format!("{WEB}ffffffff"), "Names": ["/web"], "Image": "nginx:1", "Command": "nginx", "Created": 1,
         "State": if running { "running" } else { "exited" }, "Status": if running { "Up 1 minute" } else { "Exited (0)" },
         "Ports": [{"IP": "0.0.0.0", "PrivatePort": 80, "PublicPort": 8080, "Type": "tcp"}], "Labels": {}},
        {"Id": "c2db00000000ffffffff", "Names": ["/db"], "Image": "postgres:16", "State": "exited", "Status": "Exited (0)",
         "Labels": {"com.docker.compose.project": "shop", "com.docker.compose.service": "db"}}
    ])
}

fn serve(mut s: UnixStream, fake: Arc<Mutex<Fake>>) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    if r.read_line(&mut line).is_err() {
        return;
    }
    let mut len = 0usize;
    loop {
        let mut h = String::new();
        r.read_line(&mut h).unwrap();
        if h.trim().is_empty() {
            break;
        }
        if let Some(v) = h.to_ascii_lowercase().strip_prefix("content-length:") {
            len = v.trim().parse().unwrap();
        }
    }
    let mut body = vec![0u8; len];
    r.read_exact(&mut body).unwrap();
    let mut parts = line.split(' ');
    let method = parts.next().unwrap_or_default().to_string();
    let target = parts.next().unwrap_or_default().to_string();
    fake.lock().unwrap().calls.push(format!("{method} {target}"));
    let running = fake.lock().unwrap().running;
    let web = format!("/containers/{WEB}/");
    match target.as_str() {
        "/version" => json_body(&mut s, &json!({"Version": "27.3.1", "ApiVersion": "1.47", "Arch": "arm64"})),
        "/info" => json_body(&mut s, &json!({"NCPU": 4, "MemTotal": 8_000_000_000u64})),
        "/containers/json?all=1" => json_body(&mut s, &containers(running)),
        "/images/json" => json_body(
            &mut s,
            &json!([{"Id": "sha256:aaaabbbbcccc1111", "RepoTags": ["nginx:1", "web:latest"], "Size": 71_000_000, "Created": 1}]),
        ),
        "/volumes" => json_body(&mut s, &json!({"Volumes": [{"Name": "data", "Driver": "local", "Mountpoint": "/v"}]})),
        "/networks" => json_body(&mut s, &json!([{"Id": "net1full0000000", "Name": "bridge", "Driver": "bridge", "Scope": "local"}])),
        "/events" => {
            respond(&mut s, "200 OK", "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n", b"");
            fake.lock().unwrap().events.push(s);
        }
        t if t.starts_with(&web) => {
            let rest = t.trim_start_matches(&web);
            match rest.split('?').next().unwrap_or_default() {
                "stats" => {
                    let cpu = {
                        let mut f = fake.lock().unwrap();
                        f.cpu += 500;
                        f.cpu
                    };
                    json_body(
                        &mut s,
                        &json!({
                            "cpu_stats": {"cpu_usage": {"total_usage": cpu}, "system_cpu_usage": cpu * 2, "online_cpus": 2},
                            "memory_stats": {"usage": 64 * 1024 * 1024, "limit": 256 * 1024 * 1024},
                            "pids_stats": {"current": 5}
                        }),
                    );
                }
                "stop" => {
                    fake.lock().unwrap().running = false;
                    respond(&mut s, "204 No Content", "", b"");
                    emit(&fake, "die");
                }
                "start" => {
                    fake.lock().unwrap().running = true;
                    respond(&mut s, "204 No Content", "", b"");
                    emit(&fake, "start");
                }
                "json" => json_body(&mut s, &json!({"Id": format!("{WEB}ffffffff"), "Name": "/web"})),
                "logs" => {
                    let mut out = frame(1, b"GET / 200\n");
                    out.extend(frame(2, b"warn: slow\n"));
                    respond(
                        &mut s,
                        "200 OK",
                        "Content-Type: application/vnd.docker.multiplexed-stream\r\nTransfer-Encoding: chunked\r\n",
                        b"",
                    );
                    chunk(&mut s, &out);
                    // Follow until the client hangs up.
                    let mut sink = [0u8; 16];
                    let _ = s.read(&mut sink);
                }
                _ => respond(&mut s, "404 Not Found", "Content-Length: 2\r\n", b"{}"),
            }
        }
        _ => {
            let b = br#"{"message":"not faked"}"#;
            respond(&mut s, "500 Internal Server Error", &format!("Content-Length: {}\r\n", b.len()), b);
        }
    }
}

fn engine(dir: &std::path::Path) -> (PathBuf, Arc<Mutex<Fake>>) {
    let path = dir.join("engine.sock");
    let listener = UnixListener::bind(&path).unwrap();
    let fake = Arc::new(Mutex::new(Fake { running: true, ..Fake::default() }));
    let f = fake.clone();
    std::thread::spawn(move || {
        for conn in listener.incoming().flatten() {
            let fake = f.clone();
            std::thread::spawn(move || serve(conn, fake));
        }
    });
    (path, fake)
}

/// Pump like the visible Docker section does.
fn pump_until(s: &mut Session, what: impl Fn(&Session) -> bool) {
    let start = Instant::now();
    while !what(s) {
        assert!(start.elapsed() < crate::patience(Duration::from_secs(15)), "timed out");
        docker::auto_refresh(s);
        s.pump();
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn web_state(s: &Session) -> String {
    s.docker.data.container("web").map(|c| c.state.clone()).unwrap_or_default()
}

#[test]
fn the_docker_panel_works_over_the_engine_socket_without_the_cli() {
    let dir = tempfile::tempdir().unwrap();
    let mut s = Session::new();
    s.lsp_enabled = false;
    s.isolate_home(dir.path());
    let (sock, fake) = engine(dir.path());
    s.docker.api = ApiMode::Socket(sock);
    assert!(!s.docker.program_path().is_file(), "no docker program in this session");

    s.execute("docker.refresh", &Value::Null).unwrap();
    pump_until(&mut s, |s| s.docker.loaded && s.docker.engine.is_some());
    assert_eq!(s.docker.error, None);
    let web = s.docker.data.container("web").unwrap().clone();
    assert_eq!((web.id.as_str(), web.state.as_str(), web.ports.as_str()), (WEB, "running", "0.0.0.0:8080->80/tcp"));
    assert_eq!(s.docker.data.compose_projects()[0].name, "shop");
    let refs: Vec<String> = s.docker.data.images.iter().map(|i| i.reference()).collect();
    assert_eq!(refs, ["nginx:1", "web:latest"], "one row per tag, like `docker images`");
    assert_eq!(s.docker.data.images[0].size, "71MB");
    assert_eq!(s.docker.data.volumes[0].name, "data");

    let engines = s.execute("docker.engines", &Value::Null).unwrap();
    assert_eq!(engines["engine"]["version"], "27.3.1");
    assert_eq!(engines["api"], true);

    // Live stats: the first call starts sampling, CPU needs two samples.
    let first = s.execute("docker.stats", &Value::Null).unwrap();
    assert_eq!(first["api"], true);
    pump_until(&mut s, |s| s.docker.stats.get(WEB).is_some_and(|st| st.cpu_percent > 0.0));
    let st = s.execute("docker.stats", &Value::Null).unwrap();
    assert_eq!(st["stats"][WEB]["cpuPercent"], 100.0, "500 of 1000 ns across 2 CPUs = one CPU");
    assert_eq!(st["stats"][WEB]["memPercent"], 25.0);
    assert_eq!(st["stats"][WEB]["pids"], 5);
    assert!(st["stats"].get("c2db00000000").is_none(), "stopped containers are not sampled");

    // An action goes over the API, and the engine's event reloads the list (not the 60 s poll).
    s.execute("docker.container.stop", &json!({ "id": WEB })).unwrap();
    pump_until(&mut s, |s| web_state(s) == "exited");
    assert!(fake.lock().unwrap().calls.iter().any(|c| c == &format!("POST /containers/{WEB}/stop")));

    // A change made elsewhere (another tool) shows up through events alone.
    let reloads = |f: &Arc<Mutex<Fake>>| f.lock().unwrap().calls.iter().filter(|c| c.contains("/containers/json")).count();
    let before = reloads(&fake);
    fake.lock().unwrap().running = true;
    emit(&fake, "start");
    pump_until(&mut s, |s| web_state(s) == "running");
    assert!(reloads(&fake) > before);

    // Logs stream from the socket: stdout and stderr lines.
    let log = s.execute("docker.container.logs", &json!({ "id": WEB })).unwrap()["log"].as_u64().unwrap();
    pump_until(&mut s, |s| s.docker.log(log).is_some_and(|l| l.lines.len() >= 2));
    let lines: Vec<String> = s.docker.log(log).unwrap().lines.iter().cloned().collect();
    assert_eq!(lines, ["GET / 200", "warn: slow"]);
    s.execute("docker.logs.close", &json!({ "log": log })).unwrap();
    assert!(s.docker.log(log).is_none());

    s.execute("docker.inspect", &json!({ "id": WEB })).unwrap();
    pump_until(&mut s, |s| s.docker.inspect.is_some());
    assert!(s.docker.inspect.as_ref().unwrap().json.contains("\"Name\": \"/web\""));

    s.shutdown();
}
