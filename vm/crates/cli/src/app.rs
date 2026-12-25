//! `ccengine` on macOS and Linux hosts (see `main.rs`).

use std::fs;
use std::io::{self, IsTerminal, Read, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command, ExitCode, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::ENGINE_VERSION;
use codecraft_engine_proto::config::EngineConfig;
use codecraft_engine_proto::control::{ControlRequest, DiskGuard, Status};
use codecraft_engine_proto::paths::EnginePaths;
use codecraft_engine_proto::splice;
use codecraft_engine_proto::wire::{self, FrameKind, Request, Response};

use crate::tools;

const USAGE: &str = "\
ccengine: the CodeCraft container engine (a Docker-compatible engine in a lightweight VM)

USAGE: ccengine <command> [options]

  start [--json] [--low-disk]
                          start the daemon and the VM; wait until Docker answers
                          (--low-disk: boot below the disk guard's stop level, containers
                          stay stopped, so images and volumes can be pruned)
  stop                    stop the VM (the daemon stays up and restarts it on demand)
  resume-disk             restart the containers the disk guard stopped for low disk space
  shutdown                stop the VM and the daemon
  status [--json]         daemon/VM state, boot time, published ports
  env                     print shell exports (DOCKER_HOST, PATH)
  logs [daemon|console|provision|vmm] [-f] [-n N]
                          show logs (console = guest agent + dockerd)
  shell [-- cmd args...]  shell (or a command) inside the VM
  info                    guest memory, load and disk usage
  docker-context          create/update the docker context `codecraft` (does not switch to it)
  install-cli [--register-plugins]
                          install docker, docker-compose, buildx into the engine's bin/
  doctor                  check the installation
  reset [--yes]           delete the VM disks (all images, containers, volumes)
  migrate --from <orbstack|context|socket> [--dry-run] [--json] [...]
                          copy images, volumes, networks, containers from another
                          Docker engine (`ccengine migrate --help`)
  config                  print the effective config and its path
  daemon                  run the daemon in the foreground
  version
";

pub fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let Some(paths) = EnginePaths::from_env() else {
        eprintln!("ccengine: no home directory (set HOME or CODECRAFT_ENGINE_HOME)");
        return ExitCode::from(2);
    };
    let cmd = args.first().map(String::as_str).unwrap_or("help");
    let rest = args.get(1..).unwrap_or_default();
    let flag = |f: &str| rest.iter().any(|a| a == f);
    let result = match cmd {
        "start" => cmd_start(&paths, flag("--json"), flag("--low-disk")),
        "resume-disk" => cmd_resume_disk(&paths),
        "stop" => control(&paths, &ControlRequest::Stop).map(|_| println!("stopped")),
        "shutdown" => cmd_shutdown(&paths),
        "status" => cmd_status(&paths, flag("--json")),
        "env" => {
            print_env(&paths);
            Ok(())
        }
        "logs" => cmd_logs(&paths, rest),
        "shell" | "exec" => return cmd_shell(&paths, rest),
        "migrate" => return crate::migrate::cmd(&paths, rest),
        "info" => cmd_info(&paths),
        "docker-context" => cmd_docker_context(&paths),
        "install-cli" => tools::install_cli(&paths, flag("--register-plugins")),
        "doctor" => cmd_doctor(&paths),
        "reset" => cmd_reset(&paths, flag("--yes")),
        "config" => cmd_config(&paths),
        "daemon" => {
            let err = Command::new(daemon_binary(&paths)).exec();
            Err(format!("cannot run the daemon: {err}"))
        }
        "version" | "--version" | "-V" => {
            println!("ccengine {ENGINE_VERSION}");
            Ok(())
        }
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(())
        }
        other => Err(format!("unknown command {other:?}\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("ccengine: {e}");
            ExitCode::FAILURE
        }
    }
}

fn sibling(name: &str, paths: &EnginePaths) -> PathBuf {
    let next_to_us = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join(name)));
    match next_to_us {
        Some(p) if p.exists() => p,
        _ => paths.bin_dir().join(name),
    }
}

fn daemon_binary(paths: &EnginePaths) -> PathBuf {
    sibling("codecraft-engined", paths)
}

/// One control request; the daemon must be running.
fn control(paths: &EnginePaths, req: &ControlRequest) -> Result<Option<serde_json::Value>, String> {
    let mut s = UnixStream::connect(paths.control_sock())
        .map_err(|e| format!("the engine daemon is not running ({e}); run `ccengine start`"))?;
    wire::write_json(&mut s, req).map_err(|e| e.to_string())?;
    let resp: Response = wire::read_json(&mut s).map_err(|e| format!("no answer from the daemon: {e}"))?;
    resp.into_result().map_err(|e| e.to_string())
}

fn daemon_running(paths: &EnginePaths) -> bool {
    control(paths, &ControlRequest::Status).is_ok()
}

/// Starts the daemon detached (own process group, logs to `logs/daemon.log`) unless running.
fn ensure_daemon(paths: &EnginePaths) -> Result<(), String> {
    if daemon_running(paths) {
        return Ok(());
    }
    fs::create_dir_all(paths.logs_dir()).map_err(|e| e.to_string())?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(paths.daemon_log())
        .map_err(|e| format!("cannot open {}: {e}", paths.daemon_log().display()))?;
    let bin = daemon_binary(paths);
    Command::new(&bin)
        .stdin(Stdio::null())
        .stdout(log.try_clone().map_err(|e| e.to_string())?)
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", bin.display()))?;
    let deadline = Instant::now() + Duration::from_secs(10);
    while Instant::now() < deadline {
        if daemon_running(paths) {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(20));
    }
    Err(format!("the daemon did not come up; see {}", paths.daemon_log().display()))
}

fn parse_status(v: Option<serde_json::Value>) -> Result<Status, String> {
    serde_json::from_value(v.unwrap_or_default()).map_err(|e| format!("bad status from the daemon: {e}"))
}

fn print_status(s: &Status) {
    println!("state:       {}", s.state.as_str());
    println!("docker host: {}", s.docker_host);
    if let Some(ms) = s.last_boot_ms {
        println!("last boot:   {ms} ms to Docker ready");
    }
    if let Some(up) = s.uptime_secs {
        println!("uptime:      {up} s");
    }
    println!(
        "vm:          {} vCPU, {} MiB{}",
        s.cpus,
        s.memory_mib,
        s.vm_pid.map(|p| format!(", pid {p}")).unwrap_or_default()
    );
    println!("containers:  {} running, {} client connection(s)", s.containers_running, s.active_connections);
    let idle =
        if s.idle_timeout_secs == 0 { "never".to_string() } else { format!("after {} s idle", s.idle_timeout_secs) };
    println!("idle stop:   {idle}");
    for p in &s.ports {
        println!("port:        {}:{} -> {} ({})", p.host_ip, p.host_port, p.container, p.protocol);
    }
    if let Some(free) = s.disk_free_bytes {
        let levels = if s.disk_stop_free_bytes > 0 {
            format!(", containers stop below {}", gib(s.disk_stop_free_bytes))
        } else {
            String::new()
        };
        println!("disk:        {} free, guard {}{levels}", gib(free), s.disk_guard.as_str());
    }
    if !s.disk_stopped_containers.is_empty() {
        println!("disk stops:  {} (restart: `ccengine resume-disk`)", s.disk_stopped_containers.join(", "));
    }
    if let Some(m) = &s.disk_guard_message {
        println!("disk guard:  {m}");
    }
    if let Some(e) = &s.last_error {
        println!("last error:  {e}");
    }
}

/// `4.2 GiB`.
fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / (1u64 << 30) as f64)
}

fn cmd_resume_disk(paths: &EnginePaths) -> Result<(), String> {
    let status = parse_status(control(paths, &ControlRequest::DiskResume)?)?;
    if status.disk_stopped_containers.is_empty() {
        println!("no containers are waiting for disk space");
    }
    print_status(&status);
    Ok(())
}

fn cmd_start(paths: &EnginePaths, json: bool, low_disk: bool) -> Result<(), String> {
    let t = Instant::now();
    ensure_daemon(paths)?;
    if !json && !paths.system_img().exists() {
        eprintln!("starting the engine; the first start builds the VM image (~15-60 s)...");
    }
    let req = if low_disk { ControlRequest::StartLowDisk } else { ControlRequest::Start };
    let status = parse_status(control(paths, &req)?)?;
    if json {
        println!("{}", serde_json::to_string(&status).map_err(|e| e.to_string())?);
    } else {
        print_status(&status);
        println!("ready in {} ms; use: export DOCKER_HOST={}", t.elapsed().as_millis(), status.docker_host);
    }
    Ok(())
}

/// Starts the daemon and the VM (like `ccengine start`) without printing.
pub(crate) fn start_engine(paths: &EnginePaths) -> Result<Status, String> {
    ensure_daemon(paths)?;
    parse_status(control(paths, &ControlRequest::Start)?)
}

/// Free bytes on the engine's data disk (`/var/lib/docker`), if the guest answers.
pub(crate) fn guest_disk_free(paths: &EnginePaths) -> Option<u64> {
    let mut s = tunnel(paths).ok()?;
    let info = wire::call(&mut s, &Request::Info).ok()??;
    let total = info.get("data_disk_total_kib")?.as_u64()?;
    let used = info.get("data_disk_used_kib")?.as_u64()?;
    // ext4 keeps ~5 % for root.
    (total - total / 20).saturating_sub(used).checked_mul(1024)
}

fn cmd_shutdown(paths: &EnginePaths) -> Result<(), String> {
    if !daemon_running(paths) {
        println!("not running");
        return Ok(());
    }
    let _ = control(paths, &ControlRequest::Shutdown);
    let deadline = Instant::now() + Duration::from_secs(40);
    while Instant::now() < deadline && UnixStream::connect(paths.control_sock()).is_ok() {
        thread::sleep(Duration::from_millis(100));
    }
    println!("engine shut down");
    Ok(())
}

fn cmd_status(paths: &EnginePaths, json: bool) -> Result<(), String> {
    if !daemon_running(paths) {
        if json {
            println!("{}", serde_json::json!({"state": "not_running", "docker_host": paths.docker_host()}));
        } else {
            println!("state:       daemon not running (`ccengine start`)");
        }
        return Ok(());
    }
    let status = parse_status(control(paths, &ControlRequest::Status)?)?;
    if json {
        println!("{}", serde_json::to_string(&status).map_err(|e| e.to_string())?);
    } else {
        print_status(&status);
    }
    Ok(())
}

fn print_env(paths: &EnginePaths) {
    println!("export DOCKER_HOST={}", paths.docker_host());
    println!("export PATH=\"{}:$PATH\"", paths.bin_dir().display());
    println!("# add these to your shell profile to use the CodeCraft engine by default");
}

fn cmd_logs(paths: &EnginePaths, rest: &[String]) -> Result<(), String> {
    let mut which = "console";
    let mut follow = false;
    let mut lines = 200usize;
    let mut it = rest.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "-f" | "--follow" => follow = true,
            "-n" => lines = it.next().and_then(|n| n.parse().ok()).unwrap_or(lines),
            "daemon" | "console" | "provision" | "vmm" => which = a,
            other => return Err(format!("unknown logs option {other:?}")),
        }
    }
    let path = match which {
        "daemon" => paths.daemon_log(),
        "provision" => paths.provision_log(),
        "vmm" => paths.logs_dir().join("vmm.log"),
        _ => paths.console_log(),
    };
    let text = fs::read_to_string(&path).map_err(|e| format!("{}: {e}", path.display()))?;
    let all: Vec<&str> = text.lines().collect();
    for l in all.get(all.len().saturating_sub(lines)..).unwrap_or_default() {
        println!("{l}");
    }
    if follow {
        let mut pos = text.len() as u64;
        let mut out = io::stdout();
        loop {
            thread::sleep(Duration::from_millis(300));
            let Ok(mut f) = fs::File::open(&path) else { continue };
            let len = f.metadata().map(|m| m.len()).unwrap_or(0);
            if len < pos {
                pos = 0; // rotated
            }
            if len > pos {
                use std::io::Seek;
                let _ = f.seek(io::SeekFrom::Start(pos));
                let mut buf = Vec::new();
                let _ = f.read_to_end(&mut buf);
                pos += buf.len() as u64;
                let _ = out.write_all(&buf);
                let _ = out.flush();
            }
        }
    }
    Ok(())
}

/// A connection to the guest agent through the daemon (keeps the VM busy while open).
fn tunnel(paths: &EnginePaths) -> Result<UnixStream, String> {
    ensure_daemon(paths)?;
    let mut s = UnixStream::connect(paths.control_sock()).map_err(|e| e.to_string())?;
    wire::write_json(&mut s, &ControlRequest::Tunnel).map_err(|e| e.to_string())?;
    let resp: Response = wire::read_json(&mut s).map_err(|e| e.to_string())?;
    resp.into_result().map_err(|e| e.to_string())?;
    Ok(s)
}

fn cmd_info(paths: &EnginePaths) -> Result<(), String> {
    let mut s = tunnel(paths)?;
    let info = wire::call(&mut s, &Request::Info).map_err(|e| e.to_string())?.unwrap_or_default();
    println!("{}", serde_json::to_string_pretty(&info).map_err(|e| e.to_string())?);
    Ok(())
}

fn stty(args: &[&str]) -> Option<String> {
    let out = Command::new("stty").args(args).stdin(Stdio::inherit()).output().ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn term_size() -> (u16, u16) {
    stty(&["size"])
        .and_then(|s| {
            let mut it = s.split_whitespace().filter_map(|n| n.parse::<u16>().ok());
            Some((it.next()?, it.next()?))
        })
        .unwrap_or((24, 80))
}

fn cmd_shell(paths: &EnginePaths, rest: &[String]) -> ExitCode {
    let argv: Vec<String> = match rest.iter().position(|a| a == "--") {
        Some(i) => rest.get(i + 1..).unwrap_or_default().to_vec(),
        None => rest.to_vec(),
    };
    let tty = io::stdin().is_terminal() && io::stdout().is_terminal();
    let (rows, cols) = if tty { term_size() } else { (0, 0) };
    let mut conn = match tunnel(paths) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("ccengine: {e}");
            return ExitCode::FAILURE;
        }
    };
    let req = Request::Exec { argv, tty, rows, cols, env: vec![] };
    if let Err(e) = wire::call(&mut conn, &req) {
        eprintln!("ccengine: {e}");
        return ExitCode::FAILURE;
    }
    let saved = if tty { stty(&["-g"]) } else { None };
    if tty {
        let _ = stty(&["raw", "-echo"]);
    }
    let done = Arc::new(AtomicBool::new(false));
    // stdin -> frames (+ resize polling for terminals).
    if let Ok(mut w) = conn.try_clone() {
        let _ = thread::Builder::new().name("stdin".into()).spawn(move || {
            let _ = splice::raw_to_framed(&mut io::stdin(), &mut w);
        });
    }
    if tty && let Ok(mut w) = conn.try_clone() {
        let done_r = Arc::clone(&done);
        let _ = thread::Builder::new().name("resize".into()).spawn(move || {
            let mut last = (rows, cols);
            while !done_r.load(Ordering::SeqCst) {
                thread::sleep(Duration::from_millis(500));
                let now = term_size();
                if now != last {
                    last = now;
                    if wire::write_resize(&mut w, now.0, now.1).is_err() {
                        break;
                    }
                }
            }
        });
    }
    let mut out = io::stdout();
    let mut payload = Vec::new();
    let code = loop {
        match wire::read_frame(&mut conn, &mut payload) {
            Ok(Some(FrameKind::Data)) => {
                let _ = out.write_all(&payload);
                let _ = out.flush();
            }
            Ok(Some(FrameKind::Exit)) => break wire::parse_exit(&payload).unwrap_or(1),
            Ok(Some(FrameKind::Eof)) | Ok(Some(FrameKind::Resize)) => {}
            Ok(None) | Err(_) => break 255,
        }
    };
    done.store(true, Ordering::SeqCst);
    if let Some(s) = saved {
        let _ = stty(&[&s]);
    }
    ExitCode::from(u8::try_from(code.clamp(0, 255)).unwrap_or(1))
}

fn cmd_docker_context(paths: &EnginePaths) -> Result<(), String> {
    let docker = which_docker(paths).ok_or("no docker CLI found (run `ccengine install-cli`)")?;
    let endpoint = format!("host={}", paths.docker_host());
    let exists = Command::new(&docker)
        .args(["context", "inspect", "codecraft"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    let action = if exists { "update" } else { "create" };
    let status = Command::new(&docker)
        .args(["context", action, "codecraft", "--description", "CodeCraft engine", "--docker", &endpoint])
        .status()
        .map_err(|e| format!("cannot run {}: {e}", docker.display()))?;
    if !status.success() {
        return Err(format!("docker context {action} failed"));
    }
    println!(
        "docker context `codecraft` -> {}. Use it with `docker --context codecraft …` or `docker context use codecraft`.",
        paths.docker_host()
    );
    Ok(())
}

fn which_docker(paths: &EnginePaths) -> Option<PathBuf> {
    let ours = paths.bin_dir().join("docker");
    if ours.exists() {
        return Some(ours);
    }
    std::env::var_os("PATH").and_then(|p| std::env::split_paths(&p).map(|d| d.join("docker")).find(|c| c.exists()))
}

fn cmd_doctor(paths: &EnginePaths) -> Result<(), String> {
    let mut ok = true;
    let mut check = |what: &str, good: bool, hint: &str| {
        println!(
            "[{}] {what}{}",
            if good { " ok " } else { "FAIL" },
            if good { String::new() } else { format!(" ({hint})") }
        );
        ok &= good;
    };
    let (krun, krunfw) = if cfg!(target_os = "macos") {
        ("libkrun.1.dylib", "libkrunfw.5.dylib")
    } else {
        ("libkrun.so.1", "libkrunfw.so.5")
    };
    check("libkrun", paths.lib_dir().join(krun).exists(), "run vm/scripts/build-libkrun.sh");
    check("libkrunfw (guest kernel)", paths.lib_dir().join(krunfw).exists(), "run vm/scripts/build-libkrun.sh");
    let kernel_config = fs::read_to_string(paths.lib_dir().join(KERNEL_CONFIG_FILE)).ok();
    // The CodeCraft kernel is the default (the app bundles it); the stock one cannot run gluetun or kind.
    println!("[{}] {}", if kernel_config.is_some() { "info" } else { "warn" }, kernel_note(kernel_config.as_deref()));
    let vmm = sibling("codecraft-vmm", paths);
    check("codecraft-vmm", vmm.exists(), "run vm/scripts/install.sh");
    check("codecraft-engined", daemon_binary(paths).exists(), "run vm/scripts/install.sh");
    check("guest agent", paths.guest_agent().exists(), "run vm/scripts/install.sh");
    let host = codecraft_engine_proto::host::check();
    check("host supports the VM", host.is_ok(), host.as_ref().err().map_or("", String::as_str));
    if vmm.exists() {
        match Command::new(&vmm).arg("--check").arg("--lib-dir").arg(paths.lib_dir()).output() {
            Ok(out) if out.status.success() => {
                let report: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap_or_default();
                let problems = report["problems"].as_array().cloned().unwrap_or_default();
                check(
                    &format!("hypervisor: {}", report["backend"].as_str().unwrap_or("?")),
                    problems.is_empty(),
                    &problems.iter().filter_map(|p| p.as_str()).collect::<Vec<_>>().join("; "),
                );
            }
            Ok(out) => check("hypervisor", false, String::from_utf8_lossy(&out.stderr).trim()),
            Err(e) => check("hypervisor", false, &e.to_string()),
        }
    }
    check("docker CLI", which_docker(paths).is_some(), "run `ccengine install-cli`");
    check("config.json", EngineConfig::load(&paths.config_file()).is_ok(), "fix or delete config.json");
    let running = daemon_running(paths);
    check("daemon running", running, "`ccengine start`");
    if running && let Ok(status) = control(paths, &ControlRequest::Status).and_then(parse_status) {
        let guard = status.disk_guard;
        let detail = status.disk_guard_message.clone().unwrap_or_else(|| guard.as_str().to_string());
        check(
            &format!("disk space{}", status.disk_free_bytes.map(|f| format!(": {} free", gib(f))).unwrap_or_default()),
            guard == DiskGuard::Ok && status.disk_stopped_containers.is_empty(),
            &detail,
        );
    }
    if ok { Ok(()) } else { Err("some checks failed".into()) }
}

/// Written next to libkrunfw by `vm/scripts/build-kernel.sh`: the guest kernel's `.config`.
const KERNEL_CONFIG_FILE: &str = "libkrunfw-kernel.config";

/// Which guest kernel is installed, from the `.config` that `build-kernel.sh` leaves in `lib/`
/// (absent: the stock libkrunfw kernel).
fn kernel_note(config: Option<&str>) -> String {
    let has = |opt: &str| config.is_some_and(|c| c.lines().any(|l| l.trim() == format!("{opt}=y")));
    match config {
        None => "guest kernel: stock libkrunfw (no iptables matches, policy routing or WireGuard: \
                 gluetun and kind need the CodeCraft kernel: Update Engine in CodeCraft, or vm/scripts/build-kernel.sh)"
            .to_string(),
        Some(_) => {
            let features: Vec<&str> = [
                ("CONFIG_NFT_COMPAT", "iptables matches"),
                ("CONFIG_IP_MULTIPLE_TABLES", "policy routing"),
                ("CONFIG_WIREGUARD", "WireGuard"),
                ("CONFIG_NFT_NUMGEN", "nftables numgen"),
            ]
            .iter()
            .filter(|(opt, _)| has(opt))
            .map(|(_, name)| *name)
            .collect();
            format!(
                "guest kernel: CodeCraft build ({})",
                if features.is_empty() { "no extras".into() } else { features.join(", ") }
            )
        }
    }
}

fn cmd_reset(paths: &EnginePaths, yes: bool) -> Result<(), String> {
    if !yes {
        return Err("this deletes all images, containers and volumes of the engine; rerun with --yes".into());
    }
    if daemon_running(paths) {
        control(paths, &ControlRequest::Stop)?;
    }
    for p in [paths.data_img(), paths.system_img(), paths.system_stamp()] {
        match fs::remove_file(&p) {
            Ok(()) => println!("removed {}", p.display()),
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("cannot remove {}: {e}", p.display())),
        }
    }
    println!("reset done; the next start rebuilds the VM");
    Ok(())
}

fn cmd_config(paths: &EnginePaths) -> Result<(), String> {
    let config = EngineConfig::load(&paths.config_file()).map_err(|e| e.to_string())?;
    println!("# {}", paths.config_file().display());
    println!("{}", serde_json::to_string_pretty(&config).map_err(|e| e.to_string())?);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kernel_note_names_the_kernel_and_its_extras() {
        assert!(kernel_note(None).starts_with("guest kernel: stock libkrunfw"));
        let custom =
            "CONFIG_NFT_COMPAT=y\nCONFIG_IP_MULTIPLE_TABLES=y\n# CONFIG_WIREGUARD is not set\nCONFIG_NFT_NUMGEN=y\n";
        assert_eq!(
            kernel_note(Some(custom)),
            "guest kernel: CodeCraft build (iptables matches, policy routing, nftables numgen)"
        );
        assert_eq!(kernel_note(Some("garbage")), "guest kernel: CodeCraft build (no extras)");
    }
}
