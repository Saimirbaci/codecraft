//! The daemon on macOS and Linux hosts (see `main.rs`).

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
use crate::{disk, hostsvc, log, server, sys};

/// Stops the VM, removes the sockets and exits the process.
pub fn shutdown(engine: &Arc<Engine>) -> ! {
    let _ = engine.stop();
    let _ = fs::remove_file(engine.paths.docker_sock());
    let _ = fs::remove_file(engine.paths.control_sock());
    log!("daemon exiting");
    std::process::exit(0)
}

/// Open-file limit the daemon (and the VM process it starts) asks for: every port-forward
/// connection, egress TCP connection and UDP flow holds a few descriptors in each.
const OPEN_FILES: u64 = 65_536;

pub fn main() -> ExitCode {
    if std::env::args().any(|a| a == "--version") {
        println!("codecraft-engined {ENGINE_VERSION}");
        return ExitCode::SUCCESS;
    }
    let Some(paths) = EnginePaths::from_env() else {
        crate::elog!("codecraft-engined: no home directory (set HOME or CODECRAFT_ENGINE_HOME)");
        return ExitCode::from(2);
    };
    for dir in [paths.root().to_path_buf(), paths.run_dir(), paths.logs_dir(), paths.vm_dir(), paths.guest_dir()] {
        if let Err(e) = fs::create_dir_all(&dir) {
            crate::elog!("codecraft-engined: cannot create {}: {e}", dir.display());
            return ExitCode::from(1);
        }
    }
    let _ = fs::set_permissions(paths.root(), fs::Permissions::from_mode(0o700));

    // One daemon per engine home.
    let lock = match fs::OpenOptions::new().create(true).truncate(false).write(true).open(paths.lock_file()) {
        Ok(f) => f,
        Err(e) => {
            crate::elog!("codecraft-engined: cannot open lock file: {e}");
            return ExitCode::from(1);
        }
    };
    if lock.try_lock().is_err() {
        crate::elog!("codecraft-engined: already running for {}", paths.root().display());
        return ExitCode::from(3);
    }
    let _ = fs::write(paths.run_dir().join("daemon.pid"), format!("{}\n", std::process::id()));

    let config = match EngineConfig::load(&paths.config_file()) {
        Ok(c) => c,
        Err(e) => {
            crate::elog!("codecraft-engined: {e}");
            return ExitCode::from(2);
        }
    };

    sys::block_termination_signals();
    let engine = Engine::new(paths.clone(), config);
    log!("codecraft-engined {ENGINE_VERSION} starting (pid {})", std::process::id());
    match sys::raise_open_files(OPEN_FILES) {
        Ok(n) if n < OPEN_FILES => log!("open-file limit is {n} (wanted {OPEN_FILES}); busy forwards may hit it"),
        Ok(_) => {}
        Err(e) => log!("cannot raise the open-file limit: {e}"),
    }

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

    if let Some(levels) = engine.disk.levels() {
        log!(
            "disk guard: warn below {}, stop containers below {}, resume at {}",
            disk::gib(levels.warn),
            disk::gib(levels.stop),
            disk::gib(levels.resume)
        );
        let e3 = Arc::clone(&engine);
        let _ = thread::Builder::new().name("disk-guard".into()).spawn(move || {
            let notifier = disk::DesktopNotifier::from_env();
            loop {
                e3.disk.tick(&e3, &notifier, std::time::Instant::now());
                thread::sleep(e3.disk.poll_interval());
            }
        });
    } else {
        log!("disk guard: off (disk_stop_free_gib is 0)");
    }

    let sig = sys::wait_for_termination();
    log!("signal {sig}: shutting down");
    drop(lock);
    shutdown(&engine)
}
