//! The client against a scripted loopback server.

use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::mpsc;

use codecraft_picore::{Client, Connection, Decision, GateScope, PiCoreError, StartOptions};
use serde_json::{Value, json};

/// Serve one request per scripted reply; send each received (authorization, body) back.
fn server(replies: Vec<(u16, String)>) -> (u16, mpsc::Receiver<(String, Value)>) {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        for (status, body) in replies {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut auth = String::new();
            let mut len = 0usize;
            loop {
                let mut line = String::new();
                reader.read_line(&mut line).unwrap();
                let l = line.trim_end();
                if l.is_empty() {
                    break;
                }
                let lower = l.to_ascii_lowercase();
                if let Some(v) = lower.strip_prefix("authorization: ") {
                    auth = l[l.len() - v.len()..].to_string();
                }
                if let Some(v) = lower.strip_prefix("content-length: ") {
                    len = v.parse().unwrap();
                }
            }
            let mut buf = vec![0; len];
            reader.read_exact(&mut buf).unwrap();
            tx.send((auth, serde_json::from_slice(&buf).unwrap())).unwrap();
            let mut stream = stream;
            write!(
                stream,
                "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
            .unwrap();
        }
    });
    (port, rx)
}

fn client(port: u16) -> Client {
    Client::new(Connection { port, token: "test-token".into() })
}

#[test]
fn start_run_sends_v1_envelope_with_bearer_token() {
    let (port, rx) = server(vec![(200, r#"{"run_id":"r1"}"#.into())]);
    let opts = StartOptions {
        prompt: "fix it".into(),
        workspace: "/w".into(),
        provider: "mock".into(),
        worktree: true,
        ..Default::default()
    };
    assert_eq!(client(port).start_run(&opts).unwrap(), "r1");
    let (auth, body) = rx.recv().unwrap();
    assert_eq!(auth, "Bearer test-token");
    assert_eq!(body["version"], 1);
    assert_eq!(body["command"], "start_run");
    assert_eq!(body["prompt"], "fix it");
    assert_eq!(body["worktree"], true);
    assert!(body.get("model").is_none(), "unset options are left out: {body}");
}

#[test]
fn decisions_carry_payload_or_feedback() {
    let ok = || (200, r#"{"ok":true}"#.to_string());
    let (port, rx) = server(vec![ok(), ok(), ok(), ok()]);
    let c = client(port);
    c.decide("r", "a", &Decision::Proceed).unwrap();
    c.decide("r", "a", &Decision::Modify(json!({"path":"src"}))).unwrap();
    c.decide("r", "a", &Decision::Reject(Some("use grep".into()))).unwrap();
    c.decide("r", "a", &Decision::Abort).unwrap();
    let bodies: Vec<Value> = (0..4).map(|_| rx.recv().unwrap().1).collect();
    assert_eq!(bodies[0]["decision"], "proceed");
    assert!(bodies[0].get("payload").is_none());
    assert_eq!(bodies[1]["decision"], "modify");
    assert_eq!(bodies[1]["payload"], json!({"path":"src"}));
    assert_eq!(bodies[2]["decision"], "reject");
    assert_eq!(bodies[2]["feedback"], "use grep");
    assert_eq!(bodies[3]["decision"], "abort");
    assert_eq!(bodies[3]["pending_action_id"], "a");
}

#[test]
fn scope_annotate_export_and_controls() {
    let (port, rx) = server(vec![
        (200, r#"{"ok":true}"#.into()),
        (200, r#"{"id":"ann1"}"#.into()),
        (200, r#"{"jsonl":"{}\n"}"#.into()),
        (200, r#"{"ok":true}"#.into()),
    ]);
    let c = client(port);
    c.set_gate_scope("r", &GateScope::review_tools()).unwrap();
    assert_eq!(c.annotate("r", "e1", &["good".into()], "nice").unwrap(), "ann1");
    assert_eq!(c.export("r").unwrap(), "{}\n");
    c.control("r", "pause").unwrap();
    assert!(matches!(c.control("r", "explode"), Err(PiCoreError::Protocol(_))));
    let b: Vec<Value> = (0..4).map(|_| rx.recv().unwrap().1).collect();
    assert_eq!(b[0]["scope"]["mode"], "manual");
    assert_eq!(b[1]["labels"], json!(["good"]));
    assert_eq!(b[2]["command"], "export_run");
    assert_eq!(b[3]["command"], "pause");
}

#[test]
fn daemon_errors_are_reported_not_panicked() {
    let (port, _rx) = server(vec![
        (400, r#"{"error":"stale action"}"#.into()),
        (401, String::new()),
        (500, "boom\nmore".into()),
        (200, "not json".into()),
    ]);
    let c = client(port);
    let e = c.decide("r", "a", &Decision::Proceed).unwrap_err();
    assert_eq!(e.to_string(), "PI Core: stale action");
    assert!(c.snapshot("r").unwrap_err().to_string().contains("refused the token"));
    assert!(c.snapshot("r").unwrap_err().to_string().contains("HTTP 500: boom"));
    assert!(matches!(c.snapshot("r"), Err(PiCoreError::Protocol(_))));
}

#[test]
fn a_dead_port_is_unreachable() {
    let port = {
        let l = TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    assert!(matches!(client(port).snapshot("r"), Err(PiCoreError::Unreachable(_))));
}

#[test]
fn connection_debug_hides_the_token() {
    let c = Connection { port: 1, token: "secret-value".into() };
    assert!(!format!("{c:?}").contains("secret-value"));
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path().join("connection-1.json");
    std::fs::write(&p, r#"{"port":4242,"token":"t"}"#).unwrap();
    assert_eq!(Connection::read(&p).unwrap().port, 4242);
    std::fs::write(&p, "garbage").unwrap();
    assert!(Connection::read(&p).is_err());
    let _ = std::io::stdout().flush();
}
