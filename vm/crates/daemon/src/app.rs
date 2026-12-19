//! `codecraft-engined`: the CodeCraft container engine daemon.
//!
//! Owns `~/.codecraft/engine/docker.sock` (Docker Engine API) and `engine.sock` (control),
//! starts the VM on the first Docker API connection, forwards published ports, serves egress and
//! DNS to the guest, and stops the VM after `idle_timeout_secs` with nothing running.
//!
//! Usually started by `ccengine start` (detached, logging to `logs/daemon.log`); run it in a
//! terminal with `codecraft-engined` to watch it. SIGTERM/SIGINT stop the VM cleanly and exit.

mod api;
mod engine;
mod hostsvc;
mod log;
mod ports;
mod provision;
mod server;
mod sys;

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::process::ExitCode;
use std::sync::Arc;
use std::thread;
use std::time::Duration;

use codecraft_engine_proto::ENGINE_VERSION;
use codecraft_engine_proto::config::EngineConfig;
use codecraft_engine_proto::paths::EnginePaths;

use crate::engine::Engine;

/// Stops the VM, removes the sockets and exits the process.
pub fn shutdown(engine: &Arc<Engine>) -> ! {
    let _ = engine.stop();
    let _ = fs::remove_file(engine.paths.docker_sock());
    let _ = fs::remove_file(engine.paths.control_sock());
    log!("daemon exiting");
    std::process::exit(0)
}

fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--version") {
        println!("codecraft-engined {ENGINE_VERSION}");
        return ExitCode::SUCCESS;
    }
    let Some(paths) = EnginePaths::from_env() else {
        eprintln!("codecraft-engined: no home directory (set HOME or CODECRAFT_ENGINE_HOME)");
        return ExitCode::from(2);
    };
    for dir in [paths.root().to_path_buf(), paths.run_dir(), paths.logs_dir(), paths.vm_dir(), paths.guest_dir()] {
        if let Err(e) = fs::create_dir_all(&dir) {
            eprintln!("codecraft-engined: cannot create {}: {e}", dir.display());
            return ExitCode::from(1);
        }
    }
    let _ = fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700));

    // One daemon per engine home.
    let lock = match fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.lock_file()) {
        Ok(f) => f,
        Err(e) => {
            eprintln!("codecraft-engined: cannot open lock file: {e}");
            return ExitCode::from(1);
        }
    };
    if lock.try_lock().is_err() {
        eprintln!("codecraft-engined: already running for {}", paths.root().display());
        return ExitCode::from(3);
    }
    let _ = fs::write(paths.run_dir().join("daemon.pid"), format!("{}\n", std::process::id()));

    let config = match EngineConfig::load(&paths.config_file()) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("codecraft-engined: {e}");
            return ExitCode::from(2);
        }
    };

    sys::block_termination_signals();
    let engine = Engine::new(paths.clone(), config);
    log!("codecraft-engined {ENGINE_VERSION} starting (pid {})", std::process::id());

    if let Err(e) = hostsvc::start(Arc::clone(&engine)) {
        log!("cannot serve {}: {e}", paths.host_sock().display());
        return ExitCode::from(1);
    }
    engine.adopt_existing();
    let control = match server::bind_private(&paths.control_sock()) {
        Ok(l) => l,
        Err(e) => {
            log!("cannot bind {}: {e}", paths.control_sock().display());
            return ExitCode::from(1);
        }
    };
    let docker = match server::bind_private(&paths.docker_sock()) {
        Ok(l) => l,
        Err(e) => {
            log!("cannot bind {}: {e}", paths.docker_sock().display());
            return ExitCode::from(1);
        }
    };
    if let Err(e) = server::start_control(Arc::clone(&engine), control) {
        log!("control server: {e}");
        return ExitCode::from(1);
    }
    if let Err(e) = server::start_docker(Arc::clone(&engine), docker) {
        log!("docker server: {e}");
        return ExitCode::from(1);
    }
    log!("listening on {} (DOCKER_HOST={})", paths.control_sock().display(), paths.docker_host());

    let e2 = Arc::clone(&engine);
    let _ = thread::Builder::new().name("monitor".into()).spawn(move || {
        loop {
            thread::sleep(Duration::from_secs(1));
            e2.tick();
        }
    });

    let sig = sys::wait_for_termination();
    log!("signal {sig}: shutting down");
    drop(lock);
    shutdown(&engine)
}
