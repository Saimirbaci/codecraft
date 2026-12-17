//! The client against a fake engine on a Unix socket: framing, errors, streams closed from
//! another thread, exec over an upgraded connection. A live run against a real engine is opt-in
//! (`CODECRAFT_LIVE_DOCKER=1`).
#![cfg(unix)]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{BufRead, BufReader, Read, Write};
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::PathBuf;
use std::time::{Duration, Instant};

use codecraft_containers::api::{Client, CreateSpec};
use codecraft_containers::stream::Lines;

fn frame(stream: u8, data: &[u8]) -> Vec<u8> {
    let mut v = vec![stream, 0, 0, 0];
    v.extend_from_slice(&(data.len() as u32).to_be_bytes());
    v.extend_from_slice(data);
    v
}

fn chunked(parts: &[&[u8]]) -> Vec<u8> {
    let mut out = Vec::new();
    for p in parts {
        out.extend(format!("{:x}\r\n", p.len()).into_bytes());
        out.extend_from_slice(p);
        out.extend_from_slice(b"\r\n");
    }
    out.extend_from_slice(b"0\r\n\r\n");
    out
}

/// Read one request: (request line, body).
fn read_request(s: &mut UnixStream) -> (String, Vec<u8>) {
    let mut r = BufReader::new(s.try_clone().unwrap());
    let mut line = String::new();
    r.read_line(&mut line).unwrap();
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
    (line.trim().to_string(), body)
}

fn respond(s: &mut UnixStream, status: &str, headers: &str, body: &[u8]) {
    let _ = s.write_all(format!("HTTP/1.1 {status}\r\n{headers}\r\n").as_bytes());
    let _ = s.write_all(body);
}

/// A fake engine answering by request line; runs until the test ends.
fn engine(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("docker.sock");
    let listener = UnixListener::bind(&path).unwrap();
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            let Ok(mut s) = conn else { continue };
            std::thread::spawn(move || {
                let (line, body) = read_request(&mut s);
                let json = |s: &mut UnixStream, b: &str| {
                    respond(s, "200 OK", &format!("Content-Type: application/json\r\nContent-Length: {}\r\n", b.len()), b.as_bytes())
                };
                match line.split(' ').nth(1).unwrap_or_default() {
                    "/_ping" => respond(&mut s, "200 OK", "Content-Length: 2\r\n", b"OK"),
                    "/version" => json(&mut s, r#"{"Version":"27.1","ApiVersion":"1.46","Arch":"arm64","Platform":{"Name":"Fake Engine"}}"#),
                    // /info closes without a length: read to the end.
                    "/info" => {
                        respond(&mut s, "200 OK", "Content-Type: application/json\r\n", br#"{"NCPU":8,"MemTotal":1024,"ContainersRunning":1}"#);
                    }
                    "/containers/json?all=1" => {
                        let body = chunked(&[br#"[{"Id":"c1","Names":["/web"],"#, br#""State":"running"}]"#]);
                        respond(&mut s, "200 OK", "Transfer-Encoding: chunked\r\n", &body);
                    }
                    "/containers/nope/json" => {
                        let b = r#"{"message":"No such container: nope"}"#;
                        respond(&mut s, "404 Not Found", &format!("Content-Length: {}\r\n", b.len()), b.as_bytes());
                    }
                    "/containers/c1/logs?stdout=1&stderr=1&follow=1&tail=10" => {
                        let mut frames = frame(1, b"line one\nline ");
                        frames.extend(frame(2, b"two\n"));
                        respond(
                            &mut s,
                            "200 OK",
                            "Content-Type: application/vnd.docker.multiplexed-stream\r\nTransfer-Encoding: chunked\r\n",
                            &[format!("{:x}\r\n", frames.len()).into_bytes(), frames, b"\r\n".to_vec()].concat(),
                        );
                        // Keep following until the client hangs up.
                        let mut sink = [0u8; 16];
                        let _ = s.read(&mut sink);
                    }
                    "/containers/create?name=box" => {
                        let v: serde_json::Value = serde_json::from_slice(&body).unwrap();
                        assert_eq!(v["HostConfig"]["NetworkMode"], "none");
                        json(&mut s, r#"{"Id":"new1","Warnings":[]}"#);
                    }
                    "/containers/c1/exec" => json(&mut s, r#"{"Id":"e1"}"#),
                    "/exec/e1/start" => {
                        respond(&mut s, "101 UPGRADED", "Content-Type: application/vnd.docker.raw-stream\r\nConnection: Upgrade\r\nUpgrade: tcp\r\n", b"");
                        // Echo stdin back on stdout, then a line on stderr.
                        let mut input = Vec::new();
                        s.read_to_end(&mut input).unwrap();
                        let _ = s.write_all(&frame(1, &input));
                        let _ = s.write_all(&frame(2, b"warn\n"));
                    }
                    "/exec/e1/json" => json(&mut s, r#"{"ExitCode":3,"Running":false}"#),
                    "/images/create?fromImage=alpine&tag=3" => {
                        let body = chunked(&[b"{\"status\":\"Pulling\"}\n{\"status\":\"Downloaded newer image\"}\n"]);
                        respond(&mut s, "200 OK", "Content-Type: application/json\r\nTransfer-Encoding: chunked\r\n", &body);
                    }
                    "/images/create?fromImage=missing&tag=latest" => {
                        let body = chunked(&[b"{\"error\":\"pull access denied\"}\n"]);
                        respond(&mut s, "200 OK", "Transfer-Encoding: chunked\r\n", &body);
                    }
                    "/containers/c1/stats?stream=false&one-shot=true" => json(
                        &mut s,
                        r#"{"cpu_stats":{"cpu_usage":{"total_usage":5},"system_cpu_usage":10,"online_cpus":2},"memory_stats":{"usage":50,"limit":100}}"#,
                    ),
                    "/garbage" => {
                        let _ = s.write_all(b"SSH-2.0-OpenSSH_9\r\n\r\n");
                    }
                    _ => respond(&mut s, "500 Internal Server Error", "Content-Length: 4\r\n", b"oops"),
                }
            });
        }
    });
    path
}

#[test]
fn calls_lists_errors_and_streams() {
    let dir = tempfile::tempdir().unwrap();
    let c = Client::new(engine(&dir));
    c.ping().unwrap();
    let info = c.info().unwrap();
    assert_eq!((info.version.as_str(), info.platform.as_str(), info.cpus), ("27.1", "Fake Engine", 8));
    let list = c.containers(true).unwrap();
    assert_eq!((list[0].name.as_str(), list[0].state.as_str()), ("web", "running"), "chunked bodies are joined");

    let err = c.inspect("container", "nope").unwrap_err();
    assert!(err.is_not_found() && err.to_string().contains("No such container"), "{err}");
    assert!(c.remove_volume("x").unwrap_err().to_string().contains("oops"));
    assert!(c.inspect("container", "a/b").is_err(), "ids cannot reach other paths");

    let sample = c.sample("c1").unwrap();
    assert_eq!((sample.mem_used, sample.online_cpus), (50, 2));

    // Follow a log: frames from stdout and stderr, then close it from another thread.
    let mut st = c.logs("c1", 10, true).unwrap();
    let mut lines = Lines::default();
    let mut got = Vec::new();
    while got.len() < 2 {
        let f = st.demux.next_frame().unwrap().unwrap();
        got.extend(lines.push(&f.data));
    }
    assert_eq!(got, ["line one", "line two"]);
    let closer = st.closer;
    let t = Instant::now();
    let reader = std::thread::spawn(move || st.demux.next_frame());
    std::thread::sleep(Duration::from_millis(50));
    closer.close();
    let end = reader.join().unwrap();
    assert!(matches!(end, Ok(None) | Err(_)), "a closed stream ends: {end:?}");
    assert!(t.elapsed() < Duration::from_secs(5));

    assert_eq!(c.pull_wait("alpine:3").unwrap(), "Downloaded newer image");
    assert!(c.pull_wait("missing").unwrap_err().to_string().contains("pull access denied"));

    let spec = CreateSpec { name: Some("box".into()), image: "alpine".into(), network: Some("none".into()), ..Default::default() };
    assert_eq!(c.create(&spec).unwrap(), "new1");

    let out = c.exec("c1", &["cat".into()], &[], None, Some(b"from stdin"), 1024).unwrap();
    assert_eq!((out.stdout.as_str(), out.stderr.as_str(), out.exit_code), ("from stdin", "warn\n", 3));
    let small = c.exec("c1", &["cat".into()], &[], None, Some(b"0123456789"), 4).unwrap();
    assert_eq!((small.stdout.as_str(), small.truncated), ("0123", true));

    let garbage = Client::new(c.socket.clone());
    let mut req = codecraft_containers::http::Request::new("GET", "/garbage");
    req.timeout = Some(Duration::from_secs(2));
    assert!(codecraft_containers::http::call(&garbage.socket, &req).is_err());
}

#[test]
fn a_missing_socket_is_an_error() {
    let c = Client::new("/nonexistent/docker.sock");
    let e = c.ping().unwrap_err();
    assert!(e.to_string().contains("cannot connect"), "{e}");
}

/// Opt-in: `CODECRAFT_LIVE_DOCKER=1` runs a throwaway `alpine` container on the first engine found.
#[test]
fn live_engine_round_trip() {
    if std::env::var_os("CODECRAFT_LIVE_DOCKER").is_none() {
        return;
    }
    let env = codecraft_containers::Env::current();
    let Some(ep) = codecraft_containers::endpoint::discover(&env).into_iter().next() else { return };
    let c = Client::new(&ep.socket);
    c.ping().unwrap();
    if !c.image_exists("alpine:latest").unwrap() {
        c.pull_wait("alpine:latest").unwrap();
    }
    let spec = CreateSpec {
        image: "alpine:latest".into(),
        cmd: vec!["sleep".into(), "30".into()],
        labels: vec![("codecraft.test".into(), "1".into())],
        network: Some("none".into()),
        drop_capabilities: true,
        ..Default::default()
    };
    let id = c.create(&spec).unwrap();
    c.container_action(&id, "start").unwrap();
    let out = c.exec(&id, &["sh".into(), "-c".into(), "echo hi; echo oops >&2; exit 4".into()], &[], None, None, 1024).unwrap();
    assert_eq!((out.stdout.as_str(), out.stderr.as_str(), out.exit_code), ("hi\n", "oops\n", 4));
    let s1 = c.sample(&id).unwrap();
    assert!(s1.mem_limit > 0);
    c.remove_container(&id, true, true).unwrap();
}
