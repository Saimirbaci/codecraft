//! Stable, native, background-only boot supervisor. No GUI dependencies.
#![forbid(unsafe_code)]
#![cfg_attr(windows, windows_subsystem = "windows")]
use codecraft_selfupdate::{FACTORY, Store, choose, default_base, now};
use std::ffi::OsString;
use std::io::{self, Read, Write};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[derive(Default)]
struct Options {
    factory: bool,
    version: Option<String>,
    status: bool,
    rollback: bool,
    wait: bool,
    wait_pid: Option<u32>,
    /// `--handed-on`: started by a launcher that already took Finder's open-documents event.
    handed_on: bool,
    args: Vec<OsString>,
}

impl Options {
    /// A plain start (no maintenance mode): one that may carry Finder's opened files.
    fn plain(&self) -> bool {
        !self.factory
            && self.version.is_none()
            && !self.status
            && !self.rollback
            && !self.wait
            && self.wait_pid.is_none()
    }
}

/// Marks a launcher started by [`hand_on`].
const HANDED_ON: &str = "--handed-on";
fn parse(args: impl Iterator<Item = OsString>) -> io::Result<Options> {
    let mut o = Options::default();
    let mut args = args;
    while let Some(arg) = args.next() {
        match arg.to_str() {
            Some("--wait-lock") => o.wait = true,
            Some("--wait-pid") => {
                o.wait_pid = Some(
                    args.next()
                        .and_then(|v| v.to_str().and_then(|s| s.parse::<u32>().ok()))
                        .filter(|p| i32::try_from(*p).is_ok_and(|p| p > 0) && *p != std::process::id())
                        .ok_or_else(|| io::Error::other("--wait-pid requires another positive PID"))?,
                );
            }
            Some("--factory") => o.factory = true,
            Some(HANDED_ON) => o.handed_on = true,
            Some("--status") => o.status = true,
            Some("--rollback") => o.rollback = true,
            Some("--version-id") => {
                o.version = Some(
                    args.next()
                        .and_then(|v| v.into_string().ok())
                        .filter(|v| codecraft_selfupdate::valid_id(v))
                        .ok_or_else(|| io::Error::other("--version-id requires a valid id"))?,
                );
            }
            _ => o.args.push(arg),
        }
    }
    Ok(o)
}
fn factory_path() -> io::Result<PathBuf> {
    if let Some(path) = std::env::var_os("CODECRAFT_FACTORY_DIR") {
        return Ok(path.into());
    }
    let exe = std::env::current_exe()?;
    let parent = exe.parent().ok_or_else(|| io::Error::other("launcher path unavailable"))?;
    if parent.file_name().is_some_and(|n| n == "MacOS") {
        Ok(parent.join("../Resources/factory"))
    } else {
        Ok(parent.join("factory"))
    }
}
fn main() {
    if let Err(e) = run() {
        let _ = writeln!(io::stderr().lock(), "Code Craft launcher: {e}");
        std::process::exit(1);
    }
}
fn run() -> io::Result<()> {
    let mut opts = parse(std::env::args_os().skip(1))?;
    let store = Store::new(default_base()?, factory_path()?);
    if opts.status {
        // Print through a library serialization helper, keeping the executable std-only.
        writeln!(io::stdout().lock(), "{}", store.status_json()?)?;
        return Ok(());
    }
    // A payload started without us (a pinned Dock tile) finds us through this.
    if let Ok(exe) = std::env::current_exe()
        && let Err(e) = store.record_launcher(&exe)
    {
        let _ = store.log(&format!("could not record the launcher path: {e}"));
    }
    // Finder "Open With", a default-app double-click, a Dock drop: Launch Services started us and
    // the files come as an event, not as arguments. Take them, then (below) either hand them to
    // the running app or start it from a fresh launcher: this process is now a registered app,
    // and one that stays to supervise would receive later events it never reads.
    let from_launch_services = opts.plain() && !opts.handed_on && codecraft_macos_open::launched_by_launch_services();
    if from_launch_services {
        let started = Instant::now();
        let documents = codecraft_macos_open::collect_launch_documents(codecraft_macos_open::LAUNCH_EVENT_WAIT);
        let _ = store.log(&format!(
            "started by Launch Services with {} opened file(s) ({} ms)",
            documents.len(),
            started.elapsed().as_millis()
        ));
        opts.args = codecraft_macos_open::with_documents(std::mem::take(&mut opts.args), documents);
    }
    if let Some(pid) = opts.wait_pid {
        let deadline = Instant::now() + Duration::from_secs(300);
        while process_alive(pid).inspect_err(|e| {
            let _ = store.log(&format!("handoff wait failed: {e}"));
        })? {
            if Instant::now() >= deadline {
                let _ = store.log("handoff cancelled: previous app has not exited");
                return Err(io::Error::other("previous app has not exited; restart cancelled"));
            }
            std::thread::sleep(Duration::from_millis(100));
        }
    }
    // `codecraft <path>` while Code Craft is running: hand the paths to that instance (which
    // opens them in a window) instead of failing on its launcher lock. Not for the maintenance
    // modes (`--factory`, `--version-id`, `--rollback`, `--wait-lock`, `--wait-pid`), which need a fresh start.
    if !opts.factory
        && opts.version.is_none()
        && !opts.rollback
        && !opts.wait
        && opts.wait_pid.is_none()
        && codecraft_handoff::try_forward(&store.base, &opts.args)
    {
        // From Finder the user expects the app in front. Launch Services made us the active app,
        // which may hand that on (the running app cannot take it by itself on macOS 14+).
        if from_launch_services
            && let Some(pid) = codecraft_handoff::running_pid(&store.base)
            && !codecraft_macos_open::activate_app(pid)
        {
            let _ = store.log("could not bring the running app to the front");
        }
        return Ok(());
    }
    if from_launch_services {
        match hand_on(&opts.args) {
            Ok(()) => return Ok(()),
            Err(e) => {
                let _ = store.log(&format!("could not hand the start to a fresh launcher; starting here: {e}"));
            }
        }
    }
    let lock_start = Instant::now();
    let _launcher = loop {
        match store.launcher_lock() {
            Ok(lock) => break lock,
            Err(e)
                if opts.wait
                    && lock_start.elapsed() < Duration::from_secs(30)
                    && e.kind() == io::ErrorKind::WouldBlock =>
            {
                std::thread::sleep(Duration::from_millis(50))
            }
            Err(e) => return Err(e),
        }
    };
    if opts.rollback {
        store.rollback()?;
    }
    let forced = if opts.factory { Some(FACTORY.to_string()) } else { opts.version };
    let mut selected = forced.unwrap_or_else(|| choose(&store.boot_state(), now()).id);
    // A launcher killed before recording failure leaves pending_health behind.
    let state = if opts.factory { codecraft_selfupdate::State::default() } else { store.state() };
    if !opts.factory
        && state.pending_health
        && let Some(b) = &state.boot
    {
        store.failed(&b.id, "previous supervisor interrupted before health")?;
    }
    let timeout = Duration::from_secs(
        std::env::var("CODECRAFT_BOOT_TIMEOUT").ok().and_then(|s| s.parse::<u64>().ok()).unwrap_or(45).clamp(1, 3600),
    );
    let mut tried = std::collections::BTreeSet::new();
    loop {
        if !tried.insert(selected.clone()) {
            return Err(io::Error::other("no working version; run launcher --factory"));
        }
        let automatic = if opts.factory {
            codecraft_selfupdate::Choice {
                id: FACTORY.into(),
                why: "forced factory (ignoring pointers and metadata)".into(),
            }
        } else {
            choose(&store.boot_state(), now())
        };
        store.log(&format!(
            "selected {selected}: {}",
            if automatic.id == selected { automatic.why.as_str() } else { "explicit selection" }
        ))?;
        // Probe exclusively before taking our shared lease. A payload whose supervisor died
        // may still be alive and holding its own lease; never launch a duplicate over it.
        let probe = store.running_lease(&selected)?;
        drop(probe);
        let _lease = store.app_lease(&selected)?;
        if selected != FACTORY
            && let Err(e) = store.snapshot_state(&selected)
        {
            store.failed(&selected, &format!("configuration snapshot failed: {e}"))?;
            selected = choose(&store.boot_state(), now()).id;
            continue;
        }
        std::fs::create_dir_all(store.base.join("health"))?;
        let health = store.base.join("health").join(format!("{selected}.ok"));
        match std::fs::remove_file(&health) {
            Ok(()) => (),
            Err(e) if e.kind() == io::ErrorKind::NotFound => (),
            Err(e) => return Err(e),
        }
        if !opts.factory {
            store.begin_boot(&selected, now())?;
        }
        // Every version runs from one bundle path, so the Dock keeps a single tile across
        // updates. Forced factory recovery runs in place, touching as little as possible.
        let executable = if opts.factory {
            store.executable(&selected)?
        } else {
            match store.materialize(&selected) {
                Ok(exe) => exe,
                Err(e) => {
                    store.log(&format!("running {selected} from the store; stable app not updated: {e}"))?;
                    store.executable(&selected)?
                }
            }
        };
        let reason = supervise(&store, &selected, &executable, &health, timeout, &opts.args, !opts.factory)?;
        if reason.is_none() {
            if !opts.factory {
                store.clean_exit(&selected)?;
            }
            return Ok(());
        }
        let reason = reason.unwrap_or_default();
        if !opts.factory {
            store.failed(&selected, &reason)?;
        }
        if selected == FACTORY {
            return Err(io::Error::other(format!("factory failed: {reason}; see launcher.log")));
        }
        selected = choose(&store.boot_state(), now()).id;
    }
}
fn supervise(
    store: &Store,
    id: &str,
    executable: &std::path::Path,
    health: &std::path::Path,
    timeout: Duration,
    args: &[OsString],
    record_health: bool,
) -> io::Result<Option<String>> {
    let launcher = std::env::current_exe()?;
    let child = match Command::new(executable)
        .args(args)
        .env("CODECRAFT_HOME", &store.base)
        .env("CODECRAFT_VERSION_ID", id)
        .env("CODECRAFT_HEALTH_FILE", health)
        .env("CODECRAFT_LAUNCHER", "1")
        .env("CODECRAFT_LAUNCHER_VERSION", env!("CARGO_PKG_VERSION"))
        .env("CODECRAFT_LAUNCHER_PATH", launcher)
        .env("CODECRAFT_FACTORY_DIR", &store.factory)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
    {
        Ok(child) => child,
        Err(e) => return Ok(Some(format!("could not start: {e}"))),
    };
    let mut child = OwnedChild(child);
    // Reader workers drain arbitrary byte streams into bounded rotated log records.
    let mut readers = Vec::new();
    for pipe in [
        child.0.stdout.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
        child.0.stderr.take().map(|p| Box::new(p) as Box<dyn Read + Send>),
    ]
    .into_iter()
    .flatten()
    {
        let store = store.clone();
        readers.push(std::thread::Builder::new().name("launcher-log".into()).spawn(move || drain(pipe, &store))?);
    }
    let start = Instant::now();
    let mut healthy = false;
    let result = loop {
        if let Some(status) = child.0.try_wait()? {
            break if healthy && status.success() {
                None
            } else {
                Some(format!("child exited {status}{}", if healthy { " after health" } else { " before health" }))
            };
        }
        if !healthy && health_ok(health) {
            if record_health {
                store.mark_good(id)?;
            }
            healthy = true;
        }
        if !healthy && start.elapsed() >= timeout {
            let _ = child.0.kill();
            let _ = child.0.wait();
            break Some("boot health timeout".into());
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    // Descendants may inherit pipes; dropping handles avoids blocking rollback on their output.
    drop(readers);
    Ok(result)
}
/// Start a fresh launcher with `args` (a plain start that skips the open-documents event) and
/// leave it running on its own.
fn hand_on(args: &[OsString]) -> io::Result<()> {
    Command::new(std::env::current_exe()?)
        .arg(HANDED_ON)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .map(drop)
}

fn drain(mut pipe: Box<dyn Read + Send>, store: &Store) {
    let mut buf = [0u8; 4096];
    loop {
        match pipe.read(&mut buf) {
            Ok(0) | Err(_) => return,
            Ok(n) => {
                if let Some(bytes) = buf.get(..n) {
                    let _ = store.log(&String::from_utf8_lossy(bytes));
                }
            }
        }
    }
}

fn health_ok(path: &std::path::Path) -> bool {
    if !std::fs::symlink_metadata(path).is_ok_and(|m| m.is_file() && m.len() <= 16) {
        return false;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    file.take(16).read_to_end(&mut bytes).is_ok() && bytes == b"healthy\n"
}

struct OwnedChild(std::process::Child);
impl Drop for OwnedChild {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

fn process_alive(pid: u32) -> io::Result<bool> {
    #[cfg(unix)]
    {
        let output = Command::new("/bin/kill").env("LC_ALL", "C").args(["-0", "--", &pid.to_string()]).output()?;
        if output.status.success() {
            return Ok(true);
        }
        let message = String::from_utf8_lossy(&output.stderr);
        if message.contains("No such process") {
            return Ok(false);
        }
        Err(io::Error::other(format!("cannot check previous process: {message}")))
    }
    #[cfg(windows)]
    {
        let output = Command::new("tasklist").args(["/FI", &format!("PID eq {pid}"), "/NH", "/FO", "CSV"]).output()?;
        if !output.status.success() {
            return Err(io::Error::other("could not inspect previous app"));
        }
        Ok(String::from_utf8_lossy(&output.stdout).contains(&format!("\"{pid}\"")))
    }
}
