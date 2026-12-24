//! The daemon's two client sockets:
//! - `docker.sock`: Docker Engine API. The first connection starts the VM; each connection is
//!   spliced to dockerd's socket in the guest (HTTP, streaming, hijacked attach/exec all pass
//!   through untouched, half-close included), with container starts checked for taken host
//!   ports first, and requests that grow the data disk refused while free host disk space is
//!   critical (`api`, `disk`).
//! - `engine.sock`: the control protocol (`codecraft_engine_proto::control`).

use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use codecraft_engine_proto::control::ControlRequest;
use codecraft_engine_proto::splice::copy_bidirectional;
use codecraft_engine_proto::wire::{self, GUEST_DOCKER_SOCK, Response, Target};

use crate::engine::Engine;
use crate::log;

/// Binds a unix socket readable only by the user, replacing a stale one.
pub fn bind_private(path: &Path) -> std::io::Result<UnixListener> {
    if UnixStream::connect(path).is_ok() {
        return Err(std::io::Error::new(std::io::ErrorKind::AddrInUse, format!("{} is in use", path.display())));
    }
    let _ = std::fs::remove_file(path);
    let l = UnixListener::bind(path)?;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))?;
    Ok(l)
}

pub fn start_docker(engine: Arc<Engine>, listener: UnixListener) -> std::io::Result<()> {
    thread::Builder::new().name("docker-api".into()).spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let engine = Arc::clone(&engine);
            let _ = thread::Builder::new().name("docker-conn".into()).spawn(move || docker_conn(engine, conn));
        }
    })?;
    Ok(())
}

/// A Docker-style error response, so `docker` prints a useful message.
fn http_error(status: u16, message: &str) -> Vec<u8> {
    let body = serde_json::json!({ "message": message }).to_string();
    format!(
        "HTTP/1.1 {status} Engine Unavailable\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )
    .into_bytes()
}

fn docker_conn(engine: Arc<Engine>, mut conn: UnixStream) {
    let _guard = engine.activity();
    if let Err(e) = engine.ensure_running() {
        let _ = conn.write_all(&http_error(503, &format!("CodeCraft engine: {e}")));
        return;
    }
    match engine.agent_connect(Target::Unix(GUEST_DOCKER_SOCK.into())) {
        Ok(upstream) => {
            let checker = Arc::clone(&engine);
            let _ = crate::api::proxy(conn, upstream, move |req: &crate::api::RequestHead| {
                if let Some(message) = checker.disk.refusal(req) {
                    return Some((507, message));
                }
                let id = req.start_target()?;
                crate::ports::check_start(&checker, id).err().map(|m| (500, m))
            });
        }
        Err(e) => {
            let _ = conn.write_all(&http_error(503, &format!("CodeCraft engine: cannot reach dockerd: {e}")));
        }
    }
}

pub fn start_control(engine: Arc<Engine>, listener: UnixListener) -> std::io::Result<()> {
    thread::Builder::new().name("control".into()).spawn(move || {
        for conn in listener.incoming() {
            let Ok(conn) = conn else { continue };
            let engine = Arc::clone(&engine);
            let _ = thread::Builder::new().name("control-conn".into()).spawn(move || control_conn(engine, conn));
        }
    })?;
    Ok(())
}

fn status_response(engine: &Engine) -> Response {
    match serde_json::to_value(engine.status()) {
        Ok(v) => Response::ok_with(v),
        Err(e) => Response::err(e.to_string()),
    }
}

/// `disk_resume`: restart the containers the disk guard stopped (booting the VM if needed).
fn disk_resume(engine: &Arc<Engine>) -> Response {
    if engine.disk.stopped().is_empty() {
        return status_response(engine);
    }
    let _guard = engine.activity();
    if let Err(e) = engine.ensure_running() {
        return Response::err(e);
    }
    match engine.disk.resume(engine) {
        Ok(started) => {
            log!("disk resume: restarted {}", started.join(", "));
            status_response(engine)
        }
        Err(e) => Response::err(e),
    }
}

fn control_conn(engine: Arc<Engine>, mut conn: UnixStream) {
    let _ = conn.set_read_timeout(Some(Duration::from_secs(10)));
    let req: ControlRequest = match wire::read_json(&mut conn) {
        Ok(r) => r,
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(e.to_string()));
            return;
        }
    };
    let _ = conn.set_read_timeout(None);
    let response = match req {
        ControlRequest::Status => status_response(&engine),
        ControlRequest::Start => match engine.ensure_running() {
            Ok(()) => status_response(&engine),
            Err(e) => Response::err(e),
        },
        ControlRequest::StartLowDisk => match engine.ensure_running_low_disk() {
            Ok(()) => status_response(&engine),
            Err(e) => Response::err(e),
        },
        ControlRequest::DiskResume => disk_resume(&engine),
        ControlRequest::Stop => match engine.stop() {
            Ok(()) => status_response(&engine),
            Err(e) => Response::err(e),
        },
        ControlRequest::Shutdown => {
            let _ = wire::write_json(&mut conn, &Response::ok());
            drop(conn);
            log!("shutdown requested");
            crate::shutdown(&engine);
        }
        ControlRequest::Tunnel => {
            let _guard = engine.activity();
            if let Err(e) = engine.ensure_running() {
                let _ = wire::write_json(&mut conn, &Response::err(e));
                return;
            }
            match engine.agent_raw() {
                Ok(agent) => {
                    if wire::write_json(&mut conn, &Response::ok()).is_ok() {
                        let _ = copy_bidirectional(conn, agent);
                    }
                }
                Err(e) => {
                    let _ = wire::write_json(&mut conn, &Response::err(format!("cannot reach the agent: {e}")));
                }
            }
            return;
        }
    };
    let _ = wire::write_json(&mut conn, &response);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_error_is_a_complete_response() {
        let raw = http_error(503, "VM \"failed\"");
        let r = codecraft_engine_proto::http::request(Duplex(std::io::Cursor::new(raw)), "GET", "/x", None).unwrap();
        assert_eq!(r.head.status, 503);
        let v: serde_json::Value = serde_json::from_slice(&r.body).unwrap();
        assert_eq!(v["message"], "VM \"failed\"");
    }

    struct Duplex(std::io::Cursor<Vec<u8>>);
    impl std::io::Read for Duplex {
        fn read(&mut self, b: &mut [u8]) -> std::io::Result<usize> {
            self.0.read(b)
        }
    }
    impl std::io::Write for Duplex {
        fn write(&mut self, b: &[u8]) -> std::io::Result<usize> {
            Ok(b.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn bind_private_replaces_stale_sockets_and_refuses_live_ones() {
        let dir = std::env::temp_dir().join(format!("cc-bind-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("s.sock");
        let l = bind_private(&p).unwrap();
        let mode = std::fs::metadata(&p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(bind_private(&p).is_err(), "live socket must not be replaced");
        drop(l);
        bind_private(&p).unwrap(); // stale file replaced
        let _ = std::fs::remove_dir_all(dir);
    }
}
