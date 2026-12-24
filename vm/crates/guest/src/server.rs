//! The agent's vsock server (host -> guest requests) and the dockerd supervisor.

use std::fs;
use std::io::{Read, Write};
use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, TcpStream, UdpSocket};
use std::os::fd::OwnedFd;
use std::os::unix::net::UnixStream;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::wire::{self, AGENT_PORT, FrameKind, GUEST_DOCKER_SOCK, Request, Response, Target};
use codecraft_engine_proto::{splice, udp};

use crate::sys;

/// Shared agent state.
pub struct Agent {
    started: Instant,
    shutting_down: AtomicBool,
    dockerd_pid: AtomicU32,
    dockerd_restarts: AtomicU32,
}

impl Agent {
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            started: Instant::now(),
            shutting_down: AtomicBool::new(false),
            dockerd_pid: AtomicU32::new(0),
            dockerd_restarts: AtomicU32::new(0),
        })
    }
}

fn spawn(name: &str, f: impl FnOnce() + Send + 'static) {
    if let Err(e) = thread::Builder::new().name(name.to_string()).spawn(f) {
        eprintln!("codecraft-guest: cannot spawn {name}: {e}");
    }
}

/// Serves [`AGENT_PORT`] forever on a background thread.
pub fn start(agent: Arc<Agent>) -> Result<(), String> {
    let listener = sys::vsock_listen(AGENT_PORT).map_err(|e| format!("cannot listen on vsock {AGENT_PORT}: {e}"))?;
    spawn("agent-server", move || accept_loop(listener, agent));
    Ok(())
}

fn accept_loop(listener: OwnedFd, agent: Arc<Agent>) {
    loop {
        match sys::vsock_accept(&listener) {
            Ok(conn) => {
                let agent = Arc::clone(&agent);
                spawn("agent-conn", move || handle(conn, &agent));
            }
            Err(e) => {
                eprintln!("codecraft-guest: vsock accept: {e}");
                thread::sleep(Duration::from_millis(100));
            }
        }
    }
}

fn handle(mut conn: UnixStream, agent: &Arc<Agent>) {
    let req: Request = match wire::read_json(&mut conn) {
        Ok(r) => r,
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(e.to_string()));
            return;
        }
    };
    match req {
        Request::Ping => {
            let docker_ready = UnixStream::connect(GUEST_DOCKER_SOCK).is_ok();
            let _ = wire::write_json(
                &mut conn,
                &Response::ok_with(serde_json::json!({
                    "version": codecraft_engine_proto::ENGINE_VERSION,
                    "protocol": wire::PROTOCOL_VERSION,
                    "uptime_ms": agent.started.elapsed().as_millis() as u64,
                    "docker_ready": docker_ready,
                })),
            );
        }
        Request::Connect { target } => connect(conn, target),
        Request::Exec { argv, tty, rows, cols, env } => exec(conn, argv, tty, rows, cols, env),
        Request::Info => {
            let _ = wire::write_json(&mut conn, &Response::ok_with(info(agent)));
        }
        Request::Shutdown => {
            let _ = wire::write_json(&mut conn, &Response::ok());
            drop(conn);
            shutdown(agent);
        }
        Request::Dns { .. } => {
            let _ = wire::write_json(&mut conn, &Response::err("dns is a host service"));
        }
    }
}

fn connect(mut conn: UnixStream, target: Target) {
    if let Target::Udp(addr) = &target {
        return connect_udp(conn, addr);
    }
    let result = match &target {
        Target::Unix(path) => UnixStream::connect(path).map(Upstream::Unix),
        Target::Tcp(addr) => match addr.parse::<SocketAddr>() {
            Ok(sa) => TcpStream::connect_timeout(&sa, Duration::from_secs(10)).map(|s| {
                let _ = s.set_nodelay(true);
                Upstream::Tcp(s)
            }),
            Err(_) => Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, format!("bad address {addr}"))),
        },
        Target::Udp(_) => return,
    };
    match result {
        Ok(up) => {
            if wire::write_json(&mut conn, &Response::ok()).is_err() {
                return;
            }
            let _ = match up {
                Upstream::Unix(s) => splice::splice(s, conn),
                Upstream::Tcp(s) => splice::splice(s, conn),
            };
        }
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("connect {target:?}: {e}")));
        }
    }
}

/// A published UDP port: datagrams from the host peer go out of a socket connected to `addr`
/// (dockerd's userland proxy on the guest's loopback), replies come back as frames.
fn connect_udp(mut conn: UnixStream, addr: &str) {
    let socket = addr.parse::<SocketAddr>().map_err(|_| format!("bad address {addr}")).and_then(|sa| {
        let local = if sa.is_ipv4() {
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
        } else {
            SocketAddr::from((Ipv6Addr::LOCALHOST, 0))
        };
        let s = UdpSocket::bind(local).map_err(|e| e.to_string())?;
        s.connect(sa).map_err(|e| e.to_string())?;
        Ok(s)
    });
    match socket {
        Ok(socket) => {
            if wire::write_json(&mut conn, &Response::ok()).is_ok() {
                let _ = udp::relay_connected(conn, socket);
            }
        }
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("udp {addr}: {e}")));
        }
    }
}

enum Upstream {
    Unix(UnixStream),
    Tcp(TcpStream),
}

fn default_env(cmd: &mut Command, tty: bool) {
    cmd.env_clear();
    cmd.env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin");
    cmd.env("HOME", "/root");
    cmd.env("TERM", if tty { "xterm-256color" } else { "dumb" });
    cmd.current_dir("/root");
}

fn exec(mut conn: UnixStream, argv: Vec<String>, tty: bool, rows: u16, cols: u16, env: Vec<String>) {
    let argv = if argv.is_empty() { vec!["/bin/sh".to_string(), "-l".to_string()] } else { argv };
    let Some((prog, args)) = argv.split_first() else { return };
    let mut cmd = Command::new(prog);
    cmd.args(args);
    default_env(&mut cmd, tty);
    for kv in &env {
        if let Some((k, v)) = kv.split_once('=') {
            cmd.env(k, v);
        }
    }
    if tty {
        exec_tty(conn, cmd, rows, cols);
        return;
    }
    cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped());
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("cannot run {prog}: {e}")));
            return;
        }
    };
    if wire::write_json(&mut conn, &Response::ok()).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    let Ok(writer) = conn.try_clone() else { return };
    let writer = Arc::new(Mutex::new(writer));
    let mut pumps = Vec::new();
    for out in [
        child.stdout.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
        child.stderr.take().map(|s| Box::new(s) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let w = Arc::clone(&writer);
        pumps.push(thread::spawn(move || pump_out(out, &w)));
    }
    if let Some(mut stdin) = child.stdin.take() {
        let mut reader = conn;
        spawn("exec-stdin", move || {
            let _ = splice::framed_to_raw(&mut reader, &mut stdin, |_, _| {});
            // Dropping stdin closes it: the child sees EOF.
        });
    }
    for p in pumps {
        let _ = p.join();
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
    let _ = wire::write_exit(&mut *w, code);
}

fn pump_out(mut out: Box<dyn Read + Send>, writer: &Mutex<UnixStream>) {
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match out.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                let Some(chunk) = buf.get(..n) else { return };
                let mut w = writer.lock().unwrap_or_else(PoisonError::into_inner);
                if wire::write_data(&mut *w, chunk).is_err() {
                    return;
                }
            }
        }
    }
}

fn exec_tty(mut conn: UnixStream, mut cmd: Command, rows: u16, cols: u16) {
    let (master, slave) = match sys::openpty(rows, cols) {
        Ok(p) => p,
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("openpty: {e}")));
            return;
        }
    };
    let stdio = |fd: &OwnedFd| fd.try_clone().map(Stdio::from);
    match (stdio(&slave), stdio(&slave), stdio(&slave)) {
        (Ok(i), Ok(o), Ok(e)) => {
            cmd.stdin(i).stdout(o).stderr(e);
        }
        _ => {
            let _ = wire::write_json(&mut conn, &Response::err("cannot set up the terminal"));
            return;
        }
    }
    sys::set_pre_exec(&mut cmd, sys::become_session_leader_with_ctty);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => {
            let _ = wire::write_json(&mut conn, &Response::err(format!("cannot run shell: {e}")));
            return;
        }
    };
    // The Command still holds the slave's stdio copies: drop them, or the master never sees
    // the hang-up when the shell exits.
    drop(cmd);
    drop(slave);
    if wire::write_json(&mut conn, &Response::ok()).is_err() {
        let _ = child.kill();
        let _ = child.wait();
        return;
    }
    let (Ok(master_r), Ok(master_w), Ok(conn_r)) = (master.try_clone(), master.try_clone(), conn.try_clone()) else {
        let _ = child.kill();
        let _ = child.wait();
        return;
    };
    let resize_fd = master;
    spawn("tty-in", move || {
        let mut input = conn_r;
        let mut term = fs::File::from(master_w);
        let _ = splice::framed_to_raw(&mut input, &mut term, |r, c| sys::set_winsize(&resize_fd, r, c));
    });
    // Output until the terminal hangs up (EIO once the child and its children exit).
    let mut term = fs::File::from(master_r);
    let mut buf = vec![0u8; 32 * 1024];
    loop {
        match term.read(&mut buf) {
            Ok(0) | Err(_) => break,
            Ok(n) => {
                let Some(chunk) = buf.get(..n) else { break };
                if wire::write_data(&mut conn, chunk).is_err() {
                    let _ = child.kill();
                    break;
                }
            }
        }
    }
    let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
    let _ = wire::write_frame(&mut conn, FrameKind::Eof, &[]);
    let _ = wire::write_exit(&mut conn, code);
}

fn read_kv(path: &str, key: &str) -> Option<u64> {
    let text = fs::read_to_string(path).ok()?;
    text.lines().find_map(|l| l.strip_prefix(key)?.trim().trim_end_matches(" kB").trim().parse().ok())
}

fn data_disk_usage() -> Option<(u64, u64)> {
    let out = Command::new("df").args(["-k", crate::setup::DATA_MOUNT]).output().ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    let line = text.lines().nth(1)?;
    let mut cols = line.split_whitespace().skip(1);
    let total: u64 = cols.next()?.parse().ok()?;
    let used: u64 = cols.next()?.parse().ok()?;
    Some((total, used))
}

fn info(agent: &Agent) -> serde_json::Value {
    let load = fs::read_to_string("/proc/loadavg").unwrap_or_default();
    let disk = data_disk_usage();
    serde_json::json!({
        "uptime_ms": agent.started.elapsed().as_millis() as u64,
        "mem_total_kib": read_kv("/proc/meminfo", "MemTotal:"),
        "mem_available_kib": read_kv("/proc/meminfo", "MemAvailable:"),
        "loadavg": load.split_whitespace().take(3).collect::<Vec<_>>().join(" "),
        "data_disk_total_kib": disk.map(|d| d.0),
        "data_disk_used_kib": disk.map(|d| d.1),
        "dockerd_pid": agent.dockerd_pid.load(Ordering::Relaxed),
        "dockerd_restarts": agent.dockerd_restarts.load(Ordering::Relaxed),
        "udp_egress": crate::egress::udp_stats().map(|s| serde_json::json!({
            "flows": s.flows,
            "flows_opened": s.flows_opened,
            "flows_refused": s.flows_refused,
            "flows_evicted": s.flows_evicted,
            "datagrams_out": s.datagrams_out,
            "datagrams_in": s.datagrams_in,
            "dropped": s.dropped,
        })),
    })
}

/// Stops dockerd (SIGTERM, then SIGKILL after 20 s), syncs and exits, which powers the VM off.
pub fn shutdown(agent: &Agent) -> ! {
    agent.shutting_down.store(true, Ordering::SeqCst);
    let pid = agent.dockerd_pid.load(Ordering::SeqCst);
    if pid != 0 {
        let _ = sys::kill(pid, libc::SIGTERM);
        let deadline = Instant::now() + Duration::from_secs(20);
        while Instant::now() < deadline && agent.dockerd_pid.load(Ordering::SeqCst) != 0 {
            thread::sleep(Duration::from_millis(50));
        }
        if agent.dockerd_pid.load(Ordering::SeqCst) != 0 {
            let _ = sys::kill(pid, libc::SIGKILL);
            thread::sleep(Duration::from_millis(200));
        }
    }
    sys::sync();
    // Give freed data-disk blocks back to the host before powering off.
    let _ = Command::new("fstrim").arg(crate::setup::DATA_MOUNT).status();
    let _ = Command::new("umount").args(["-a", "-r", "-t", "ext4"]).status();
    sys::sync();
    eprintln!("codecraft-guest: powering off");
    std::process::exit(0)
}

/// Runs dockerd and restarts it if it dies (unless shutting down). Never returns.
pub fn supervise_dockerd(agent: &Agent) -> ! {
    let mut backoff = Duration::from_millis(500);
    loop {
        let started = Instant::now();
        let mut child: Child = match Command::new("dockerd")
            .args(["--host", &format!("unix://{GUEST_DOCKER_SOCK}")])
            .env("PATH", "/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin")
            .stdin(Stdio::null())
            .spawn()
        {
            Ok(c) => c,
            Err(e) => {
                eprintln!("codecraft-guest: cannot start dockerd: {e}");
                thread::sleep(Duration::from_secs(5));
                continue;
            }
        };
        agent.dockerd_pid.store(child.id(), Ordering::SeqCst);
        let status = child.wait();
        agent.dockerd_pid.store(0, Ordering::SeqCst);
        if agent.shutting_down.load(Ordering::SeqCst) {
            // shutdown() finishes the job.
            loop {
                thread::sleep(Duration::from_secs(60));
            }
        }
        eprintln!("codecraft-guest: dockerd exited ({status:?}); restarting");
        agent.dockerd_restarts.fetch_add(1, Ordering::Relaxed);
        if started.elapsed() > Duration::from_secs(60) {
            backoff = Duration::from_millis(500);
        }
        thread::sleep(backoff);
        backoff = (backoff * 2).min(Duration::from_secs(30));
    }
}

/// Keeps stdout/stderr buffered writes visible on the console.
pub fn flush_console() {
    let _ = std::io::stdout().flush();
}
