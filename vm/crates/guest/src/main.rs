//! `codecraft-guest`: the guest agent of the CodeCraft container engine.
//!
//! The VM boots `/sbin/codecraft-boot` (from the system image), which mounts the engine's guest
//! directory at `/opt/codecraft` and execs `codecraft-guest init`. The agent then:
//! 1. mounts tmpfs, the data disk (`/var/lib/docker`) and the host shares;
//! 2. brings up the uplink (a TUN device for outbound UDP), the nftables egress redirect and DNS;
//! 3. serves the host on vsock port 1024 (Docker API, port forwards, exec, shutdown);
//! 4. runs dockerd and restarts it if it dies.
//!
//! It is Linux-only; on other targets it builds to a stub so the workspace builds everywhere.

#[cfg(target_os = "linux")]
mod egress;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod memory;
#[cfg(target_os = "linux")]
mod server;
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
mod setup;
#[cfg(target_os = "linux")]
mod sys;

use std::process::ExitCode;

fn main() -> ExitCode {
    let mode = std::env::args().nth(1).unwrap_or_default();
    match mode.as_str() {
        "--version" => {
            println!("codecraft-guest {}", codecraft_engine_proto::ENGINE_VERSION);
            ExitCode::SUCCESS
        }
        "init" => init(),
        _ => {
            eprintln!("usage: codecraft-guest init | --version");
            ExitCode::from(2)
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn init() -> ExitCode {
    eprintln!("codecraft-guest only runs inside the engine's Linux VM");
    ExitCode::from(1)
}

#[cfg(target_os = "linux")]
fn init() -> ExitCode {
    use codecraft_engine_proto::boot::{BootConfig, GUEST_MOUNT};

    let boot_path = format!("{GUEST_MOUNT}/boot.json");
    let boot: BootConfig = match std::fs::read_to_string(&boot_path)
        .map_err(|e| e.to_string())
        .and_then(|t| serde_json::from_str(&t).map_err(|e| e.to_string()))
    {
        Ok(b) => b,
        Err(e) => {
            eprintln!("codecraft-guest: cannot read {boot_path}: {e}");
            return ExitCode::from(1);
        }
    };
    eprintln!("codecraft-guest {} starting", codecraft_engine_proto::ENGINE_VERSION);
    // Like Docker Desktop: hard limit at the kernel's maximum (`fs.nr_open`), a soft limit that
    // programs which close every descriptor up to it at start do not choke on.
    if let Err(e) = sys::set_open_files(65_536, 1_048_576) {
        eprintln!("codecraft-guest: cannot raise the open-file limit: {e}");
    }
    let agent = server::Agent::new();
    // Serve the host first so it can see progress and errors early.
    if let Err(e) = server::start(std::sync::Arc::clone(&agent)) {
        eprintln!("codecraft-guest: {e}");
        return ExitCode::from(1);
    }
    let t0 = std::time::Instant::now();
    setup::base(&boot);
    if let Err(e) = setup::data_disk() {
        eprintln!("codecraft-guest: data disk: {e}");
        return ExitCode::from(1);
    }
    if let Err(e) = setup::dockerd_config(&boot) {
        eprintln!("codecraft-guest: daemon.json: {e}");
    }
    eprintln!("codecraft-guest: disks ready in {} ms", t0.elapsed().as_millis());
    // dockerd starts now; shares and networking come up alongside it (dockerd needs neither to
    // start, and they are ready long before the first container or pull).
    let setup = std::thread::Builder::new().name("setup".into()).spawn(move || {
        let t = std::time::Instant::now();
        let shares = std::thread::spawn(move || setup::shares(&boot));
        let tun = egress::open_uplink();
        if let Err(e) = setup::network(tun.is_some()) {
            eprintln!("codecraft-guest: network: {e}");
        }
        if let Err(e) = egress::start() {
            eprintln!("codecraft-guest: egress: {e}");
        }
        if let Some(tun) = tun
            && let Err(e) = egress::start_udp(tun)
        {
            eprintln!("codecraft-guest: udp egress: {e}");
        }
        let _ = shares.join();
        eprintln!("codecraft-guest: shares and network ready in {} ms", t.elapsed().as_millis());
        server::flush_console();
        setup::housekeeping_forever();
    });
    if let Err(e) = setup {
        eprintln!("codecraft-guest: cannot spawn setup: {e}");
    }
    server::supervise_dockerd(&agent)
}
