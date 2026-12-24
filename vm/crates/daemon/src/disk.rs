//! The disk guard: protects container data when the host disk runs low.
//!
//! The VM's data disk (`vm/data.img`, `/var/lib/docker` in the guest) is a sparse file on the
//! host. If the host filesystem fills up, guest writes to it fail with I/O errors, and ext4 or a
//! database inside a container (Postgres, MySQL) can be left corrupted. So a thread samples the
//! free space of the filesystem holding the engine home, every 5 s, every second when it is below
//! the warning level, and:
//!
//! - below `disk_warn_free_gib` (default 10): notifies the user once, again at most every 30 min;
//! - below `disk_stop_free_gib` (default 5): stops every running container cleanly (Docker's
//!   `stop` with a 30 s grace period, all at once), runs `sync` in the guest so their data is on
//!   `data.img`, remembers which containers it stopped (`run/disk-guard.json`) and notifies. The
//!   VM keeps running so the user can still list, inspect, delete and prune; the Docker API proxy
//!   refuses requests that grow the data disk ([`DiskGuardShared::refusal`]), a VM start is
//!   refused ([`DiskGuardShared::start_gate`]), and a container started behind the proxy's back
//!   (a restart policy, a VM boot in maintenance mode) is stopped again on the next sample;
//! - back above `disk_resume_free_gib` (default stop + 1, hysteresis): notifies that space is
//!   back. The stopped containers stay stopped unless `disk_restart_after_recovery` is set;
//!   `ccengine resume-disk` (control op `disk_resume`) restarts exactly the ones it stopped.
//!
//! The free-space source, the Docker calls and the notifier are injected, so the state machine
//! is tested without a VM or a full disk. For an end-to-end test, the daemon reads a fake free
//! byte count from the file named by [`FAKE_FREE_ENV`] (logged loudly; never set it otherwise).

use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::config::{DiskLevels, EngineConfig};
use codecraft_engine_proto::control::DiskGuard;
use codecraft_engine_proto::paths::EnginePaths;

use crate::api::RequestHead;
use crate::log;

/// Test-only: a file holding a fake free byte count the guard uses instead of `statvfs`.
pub const FAKE_FREE_ENV: &str = "CODECRAFT_ENGINE_TEST_FAKE_FREE_FILE";
/// Sampling period with enough space.
pub const POLL: Duration = Duration::from_secs(5);
/// Sampling period below the warning level.
pub const POLL_LOW: Duration = Duration::from_secs(1);
/// The low-space warning is repeated at most this often.
pub const REMIND_EVERY: Duration = Duration::from_secs(30 * 60);
/// Grace period of each container stop (then dockerd kills it).
pub const STOP_GRACE_SECS: u32 = 30;
/// Containers stopped at the same time.
const STOP_PARALLEL: usize = 16;
/// A notifier command (osascript, notify-send) is killed after this long.
const NOTIFY_TIMEOUT: Duration = Duration::from_secs(10);
const NOTIFY_TITLE: &str = "CodeCraft Engine";
const GIB: f64 = (1u64 << 30) as f64;

/// Where free space is read from.
pub type FreeSource = Arc<dyn Fn() -> io::Result<u64> + Send + Sync>;

/// Shows a message to the user (a desktop notification). Must not block for long.
pub trait Notifier: Send + Sync {
    fn notify(&self, title: &str, body: &str);
}

/// A running container.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Container {
    pub id: String,
    /// First name without the leading slash (the id when it has none).
    pub name: String,
}

/// Why a container could not be started again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StartError {
    /// It was removed meanwhile.
    NotFound,
    Other(String),
}

/// The Docker operations the guard needs (the engine's dockerd in production, a fake in tests).
pub trait Docker: Sync {
    fn vm_running(&self) -> bool;
    fn running_containers(&self) -> Result<Vec<Container>, String>;
    fn stop_container(&self, id: &str) -> Result<(), String>;
    fn start_container(&self, name: &str) -> Result<(), StartError>;
    /// Flushes the guest's page cache to its disks.
    fn sync(&self) -> Result<(), String>;
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// `4.2 GiB`.
pub fn gib(bytes: u64) -> String {
    format!("{:.1} GiB", bytes as f64 / GIB)
}

/// The guard level for `free` bytes, given the previous level (hysteresis: once critical, it
/// stays critical until free space reaches `resume`).
pub fn classify(prev: DiskGuard, free: u64, levels: DiskLevels) -> DiskGuard {
    if free < levels.stop || (prev == DiskGuard::Critical && free < levels.resume) {
        DiskGuard::Critical
    } else if free < levels.warn {
        DiskGuard::Low
    } else {
        DiskGuard::Ok
    }
}

#[derive(Debug, Default)]
struct State {
    level: DiskGuard,
    free: Option<u64>,
    /// Names of containers the guard stopped, in stop order, no duplicates.
    stopped: Vec<String>,
    last_low_notice: Option<Instant>,
    message: Option<String>,
    /// The last sampling error, logged once.
    source_error: Option<String>,
}

/// What [`DiskGuardShared::tick`] did (for tests and logs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tick {
    pub level: DiskGuard,
    /// Containers stopped in this tick.
    pub stopped: Vec<String>,
    /// Notifications sent in this tick (bodies).
    pub notices: Vec<String>,
}

/// The disk guard's state, shared by its thread, the API proxy and the control socket.
pub struct DiskGuardShared {
    levels: Option<DiskLevels>,
    source: FreeSource,
    state: Mutex<State>,
    /// Serializes stopping and resuming.
    busy: Mutex<()>,
    state_file: PathBuf,
    restart_after_recovery: bool,
}

/// The persisted part of the state.
#[derive(serde::Serialize, serde::Deserialize, Default)]
struct Persisted {
    #[serde(default)]
    stopped: Vec<String>,
}

impl DiskGuardShared {
    pub fn new(paths: &EnginePaths, config: &EngineConfig, source: FreeSource) -> Self {
        let state_file = paths.run_dir().join("disk-guard.json");
        let stopped = fs::read(&state_file)
            .ok()
            .and_then(|b| serde_json::from_slice::<Persisted>(&b).ok())
            .map(|p| p.stopped.into_iter().filter(|n| valid_ref(n)).take(10_000).collect())
            .unwrap_or_default();
        Self {
            levels: config.disk_levels(),
            source,
            state: Mutex::new(State { stopped, ..State::default() }),
            busy: Mutex::new(()),
            state_file,
            restart_after_recovery: config.disk_restart_after_recovery,
        }
    }

    pub fn levels(&self) -> Option<DiskLevels> {
        self.levels
    }

    pub fn level(&self) -> DiskGuard {
        lock(&self.state).level
    }

    pub fn free(&self) -> Option<u64> {
        lock(&self.state).free
    }

    pub fn stopped(&self) -> Vec<String> {
        lock(&self.state).stopped.clone()
    }

    pub fn message(&self) -> Option<String> {
        lock(&self.state).message.clone()
    }

    /// How long to wait before the next sample.
    pub fn poll_interval(&self) -> Duration {
        let s = lock(&self.state);
        match (self.levels, s.free) {
            (Some(l), Some(free)) if free < l.warn || s.level != DiskGuard::Ok => POLL_LOW,
            _ => POLL,
        }
    }

    fn sample(&self) -> Option<u64> {
        match (self.source)() {
            Ok(free) => {
                lock(&self.state).source_error = None;
                Some(free)
            }
            Err(e) => {
                let e = e.to_string();
                let mut s = lock(&self.state);
                if s.source_error.as_deref() != Some(e.as_str()) {
                    log!("disk guard: cannot read free disk space: {e}");
                    s.source_error = Some(e);
                }
                None
            }
        }
    }

    fn persist(&self, stopped: &[String]) {
        let text = match serde_json::to_vec(&Persisted { stopped: stopped.to_vec() }) {
            Ok(t) => t,
            Err(e) => {
                log!("disk guard: cannot encode state: {e}");
                return;
            }
        };
        if let Err(e) = write_atomic(&self.state_file, &text) {
            log!("disk guard: cannot write {}: {e}", self.state_file.display());
        }
    }

    fn remember_stopped(&self, name: &str) {
        let list = {
            let mut s = lock(&self.state);
            if s.stopped.iter().any(|n| n == name) {
                return;
            }
            s.stopped.push(name.to_string());
            s.stopped.clone()
        };
        self.persist(&list);
    }

    /// The message of a refused request or start while critical.
    fn critical_message(&self, free: Option<u64>) -> String {
        let (stop, resume) = self.levels.map_or((0, 0), |l| (l.stop, l.resume));
        let free = free.map_or_else(|| "too little".to_string(), gib);
        format!(
            "CodeCraft engine: only {free} free on disk (needs {} to run containers, {} to resume); \
             containers were stopped to protect their data. Free disk space, then run `ccengine resume-disk` \
             or wait.",
            gib(stop),
            gib(resume)
        )
    }

    /// While critical: `Some(message)` for a Docker API request that would grow the data disk.
    pub fn refusal(&self, req: &RequestHead) -> Option<String> {
        let (level, free) = {
            let s = lock(&self.state);
            (s.level, s.free)
        };
        (level == DiskGuard::Critical && crate::api::grows_data(req)).then(|| self.critical_message(free))
    }

    /// Before a VM start (and its provisioning): `Err` when free space is below the stop level,
    /// unless `low_disk` (a maintenance boot: containers stay stopped) and the VM image exists.
    pub fn start_gate(&self, low_disk: bool, needs_provisioning: bool) -> Result<(), String> {
        let Some(levels) = self.levels else { return Ok(()) };
        // Unknown free space does not block a start; the guard thread logs the problem.
        let Some(free) = self.sample() else { return Ok(()) };
        if free >= levels.stop {
            return Ok(());
        }
        if low_disk && !needs_provisioning {
            log!("disk guard: booting with only {} free (maintenance: containers stay stopped)", gib(free));
            return Ok(());
        }
        let what = if needs_provisioning { "build the VM image" } else { "start the VM" };
        let hint = if needs_provisioning {
            "Free disk space first."
        } else {
            "Free disk space first, or run `ccengine start --low-disk` to boot without containers and prune \
             images or volumes."
        };
        Err(format!(
            "CodeCraft engine: will not {what}: only {} free on disk, below the {} the engine keeps free to protect \
             container data. {hint}",
            gib(free),
            gib(levels.stop)
        ))
    }

    /// One sample and whatever it calls for. Never panics; Docker problems are logged.
    pub fn tick(&self, docker: &dyn Docker, notifier: &dyn Notifier, now: Instant) -> Tick {
        let mut out = Tick { level: DiskGuard::Ok, stopped: Vec::new(), notices: Vec::new() };
        let Some(levels) = self.levels else { return out };
        let Some(free) = self.sample() else {
            out.level = self.level();
            return out;
        };
        let (prev, level) = {
            let mut s = lock(&self.state);
            let prev = s.level;
            s.level = classify(prev, free, levels);
            s.free = Some(free);
            (prev, s.level)
        };
        out.level = level;
        let notify = |body: String, out: &mut Tick| {
            log!("disk guard: {body}");
            notifier.notify(NOTIFY_TITLE, &body);
            out.notices.push(body);
        };
        match level {
            DiskGuard::Critical => {
                if prev != DiskGuard::Critical {
                    log!("disk guard: only {} free (stop level {}): stopping containers", gib(free), gib(levels.stop));
                }
                let _busy = lock(&self.busy);
                let stopped = self.stop_all(docker);
                let message = format!(
                    "Containers are stopped to protect their data: only {} free on disk (needs {}). Free disk space, \
                     then run `ccengine resume-disk`.",
                    gib(free),
                    gib(levels.resume)
                );
                lock(&self.state).message = Some(message);
                if !stopped.is_empty() {
                    notify(
                        format!(
                            "Stopped {} container{} to protect their data: only {} free on disk. Free disk space, \
                             then run `ccengine resume-disk`.",
                            stopped.len(),
                            if stopped.len() == 1 { "" } else { "s" },
                            gib(free)
                        ),
                        &mut out,
                    );
                } else if prev != DiskGuard::Critical {
                    notify(
                        format!(
                            "Only {} free on disk: the engine will not run containers until {} are free.",
                            gib(free),
                            gib(levels.resume)
                        ),
                        &mut out,
                    );
                }
                out.stopped = stopped;
            }
            DiskGuard::Low | DiskGuard::Ok if prev == DiskGuard::Critical => {
                let waiting = self.stopped();
                let body = if waiting.is_empty() {
                    format!("Disk space recovered: {} free.", gib(free))
                } else if self.restart_after_recovery {
                    format!("Disk space recovered: {} free. Restarting {} container(s).", gib(free), waiting.len())
                } else {
                    format!(
                        "Disk space recovered: {} free. Run `ccengine resume-disk` to restart {} stopped container(s).",
                        gib(free),
                        waiting.len()
                    )
                };
                {
                    let mut s = lock(&self.state);
                    s.message = (!waiting.is_empty() && !self.restart_after_recovery).then(|| {
                        format!(
                            "{} container(s) stopped for low disk space; `ccengine resume-disk` restarts them.",
                            waiting.len()
                        )
                    });
                    // The recovery notice stands in for a low-space warning now.
                    s.last_low_notice = Some(now);
                }
                notify(body, &mut out);
                if self.restart_after_recovery
                    && !waiting.is_empty()
                    && let Err(e) = self.resume(docker)
                {
                    log!("disk guard: automatic restart after recovery: {e}");
                }
            }
            DiskGuard::Low => {
                let due = {
                    let mut s = lock(&self.state);
                    let due = s.last_low_notice.is_none_or(|t| now.saturating_duration_since(t) >= REMIND_EVERY);
                    if due {
                        s.last_low_notice = Some(now);
                    }
                    if s.stopped.is_empty() {
                        s.message = Some(format!(
                            "Only {} free on disk; containers will be stopped at {}.",
                            gib(free),
                            gib(levels.stop)
                        ));
                    }
                    due
                };
                if due {
                    notify(
                        format!(
                            "Only {} free on disk; containers will be stopped at {} to protect their data.",
                            gib(free),
                            gib(levels.stop)
                        ),
                        &mut out,
                    );
                }
            }
            DiskGuard::Ok => {
                let mut s = lock(&self.state);
                if s.stopped.is_empty() {
                    s.message = None;
                }
            }
        }
        out
    }

    /// Stops every running container (recording each before it is stopped), then syncs the
    /// guest. Returns the names stopped.
    fn stop_all(&self, docker: &dyn Docker) -> Vec<String> {
        if !docker.vm_running() {
            return Vec::new();
        }
        let running = match docker.running_containers() {
            Ok(r) => r,
            Err(e) => {
                log!("disk guard: cannot list containers: {e}");
                return Vec::new();
            }
        };
        if running.is_empty() {
            return Vec::new();
        }
        for c in &running {
            self.remember_stopped(&c.name);
        }
        let mut stopped = Vec::new();
        for batch in running.chunks(STOP_PARALLEL) {
            let results: Vec<(String, Result<(), String>)> = thread::scope(|scope| {
                let handles: Vec<_> =
                    batch.iter().map(|c| (c.name.clone(), scope.spawn(move || docker.stop_container(&c.id)))).collect();
                handles
                    .into_iter()
                    .map(|(name, h)| (name, h.join().unwrap_or_else(|_| Err("stop thread failed".to_string()))))
                    .collect()
            });
            for (name, result) in results {
                match result {
                    Ok(()) => {
                        log!("disk guard: stopped {name}");
                        stopped.push(name);
                    }
                    // Still recorded; the next sample tries again if it is still running.
                    Err(e) => log!("disk guard: cannot stop {name}: {e}"),
                }
            }
        }
        if let Err(e) = docker.sync() {
            log!("disk guard: sync in the guest failed: {e}");
        }
        stopped
    }

    /// Restarts exactly the containers the guard stopped. `Err` while free space is below the
    /// resume level, or naming the containers that did not start (they stay listed).
    pub fn resume(&self, docker: &dyn Docker) -> Result<Vec<String>, String> {
        let _busy = lock(&self.busy);
        if let Some(levels) = self.levels
            && let Some(free) = self.sample()
        {
            let mut s = lock(&self.state);
            s.free = Some(free);
            s.level = classify(s.level, free, levels);
            if s.level == DiskGuard::Critical {
                let free = s.free;
                drop(s);
                return Err(self.critical_message(free));
            }
        }
        let names = self.stopped();
        let mut started = Vec::new();
        let mut failed = Vec::new();
        let mut gone = BTreeSet::new();
        for name in &names {
            match docker.start_container(name) {
                Ok(()) => {
                    log!("disk guard: restarted {name}");
                    started.push(name.clone());
                }
                Err(StartError::NotFound) => {
                    gone.insert(name.clone());
                }
                Err(StartError::Other(e)) => failed.push(format!("{name}: {e}")),
            }
        }
        let left = {
            let mut s = lock(&self.state);
            s.stopped.retain(|n| !started.contains(n) && !gone.contains(n));
            if s.stopped.is_empty() && s.level != DiskGuard::Critical {
                s.message = None;
            }
            s.stopped.clone()
        };
        self.persist(&left);
        if failed.is_empty() {
            Ok(started)
        } else {
            Err(format!("restarted {} of {} container(s); {}", started.len(), names.len(), failed.join("; ")))
        }
    }
}

/// A container name or id that is safe in a Docker API path.
pub fn valid_ref(r: &str) -> bool {
    !r.is_empty() && r.len() <= 256 && r.bytes().all(|b| b.is_ascii_alphanumeric() || b"_.-".contains(&b))
}

/// Writes `bytes` to a temporary file next to `path`, syncs it and renames it over `path`, so
/// a full disk or a crash leaves the old file or the new one, never half of one.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension(format!("tmp.{}", std::process::id()));
    let result = (|| {
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()?;
        fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    result
}

/// The free space source of the daemon: `statvfs` on the directory holding `data.img`, or the
/// fake count in [`FAKE_FREE_ENV`]'s file (tests only).
pub fn host_source(paths: &EnginePaths) -> FreeSource {
    if let Some(file) = std::env::var_os(FAKE_FREE_ENV).filter(|v| !v.is_empty()) {
        let file = PathBuf::from(file);
        log!("disk guard: TEST MODE: free disk space is read from {} ({FAKE_FREE_ENV})", file.display());
        return file_source(file);
    }
    let (vm, root) = (paths.vm_dir(), paths.root().to_path_buf());
    Arc::new(move || crate::sys::free_bytes(if vm.is_dir() { &vm } else { &root }))
}

/// Free bytes as a decimal number in `file` (read on every sample, at most 64 bytes).
fn file_source(file: PathBuf) -> FreeSource {
    Arc::new(move || {
        let mut text = String::new();
        io::Read::read_to_string(&mut io::Read::take(fs::File::open(&file)?, 64), &mut text)?;
        text.trim().parse::<u64>().map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))
    })
}

/// Desktop notifications: `osascript` on macOS, `notify-send` on Linux when installed. Runs the
/// command on its own thread and kills it after [`NOTIFY_TIMEOUT`]; never blocks the caller.
pub struct DesktopNotifier {
    /// Marks notifications of a daemon in test mode ([`FAKE_FREE_ENV`]), so nobody mistakes
    /// them for the real engine's.
    pub test_mode: bool,
}

impl DesktopNotifier {
    pub fn from_env() -> Self {
        Self { test_mode: std::env::var_os(FAKE_FREE_ENV).is_some_and(|v| !v.is_empty()) }
    }
}

/// The notifier command for this host. The text travels as arguments, never as script source,
/// so it cannot inject AppleScript or shell.
pub fn notify_command(title: &str, body: &str) -> Option<Command> {
    if cfg!(target_os = "macos") {
        let mut c = Command::new("/usr/bin/osascript");
        c.args([
            "-e",
            "on run argv",
            "-e",
            "display notification (item 1 of argv) with title (item 2 of argv)",
            "-e",
            "end run",
            "--",
            body,
            title,
        ]);
        Some(c)
    } else {
        let path = std::env::var_os("PATH")?;
        let bin = std::env::split_paths(&path).map(|d| d.join("notify-send")).find(|p| p.is_file())?;
        let mut c = Command::new(bin);
        c.args(["--app-name", NOTIFY_TITLE, "--", title, body]);
        Some(c)
    }
}

impl Notifier for DesktopNotifier {
    fn notify(&self, title: &str, body: &str) {
        let title = if self.test_mode { format!("{title} (test, simulated disk space)") } else { title.to_string() };
        let Some(mut cmd) = notify_command(&title, body) else { return };
        cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null());
        let _ = thread::Builder::new().name("notify".into()).spawn(move || {
            let mut child = match cmd.spawn() {
                Ok(c) => c,
                Err(e) => {
                    log!("disk guard: cannot show a notification: {e}");
                    return;
                }
            };
            let deadline = Instant::now() + NOTIFY_TIMEOUT;
            loop {
                match child.try_wait() {
                    Ok(Some(_)) => return,
                    Ok(None) if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                    _ => {
                        let _ = child.kill();
                        let _ = child.wait();
                        return;
                    }
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};

    const G: u64 = 1 << 30;

    #[derive(Default)]
    struct FakeDocker {
        vm_down: bool,
        /// (id, name) of running containers.
        running: Mutex<Vec<(String, String)>>,
        /// All containers that exist.
        exist: Mutex<BTreeSet<String>>,
        calls: Mutex<Vec<String>>,
        fail_stop: BTreeSet<String>,
        fail_start: BTreeSet<String>,
    }

    impl FakeDocker {
        fn with(names: &[&str]) -> Self {
            let d = FakeDocker::default();
            for n in names {
                lock(&d.running).push((format!("id-{n}"), n.to_string()));
                lock(&d.exist).insert(n.to_string());
            }
            d
        }
        fn running_names(&self) -> Vec<String> {
            let mut v: Vec<String> = lock(&self.running).iter().map(|(_, n)| n.clone()).collect();
            v.sort();
            v
        }
        fn calls(&self) -> Vec<String> {
            lock(&self.calls).clone()
        }
    }

    impl Docker for FakeDocker {
        fn vm_running(&self) -> bool {
            !self.vm_down
        }
        fn running_containers(&self) -> Result<Vec<Container>, String> {
            Ok(lock(&self.running).iter().map(|(id, name)| Container { id: id.clone(), name: name.clone() }).collect())
        }
        fn stop_container(&self, id: &str) -> Result<(), String> {
            lock(&self.calls).push(format!("stop {id}"));
            if self.fail_stop.contains(id) {
                return Err("timeout".into());
            }
            lock(&self.running).retain(|(i, _)| i != id);
            Ok(())
        }
        fn start_container(&self, name: &str) -> Result<(), StartError> {
            lock(&self.calls).push(format!("start {name}"));
            if !lock(&self.exist).contains(name) {
                return Err(StartError::NotFound);
            }
            if self.fail_start.contains(name) {
                return Err(StartError::Other("port is already allocated".into()));
            }
            lock(&self.running).push((format!("id-{name}"), name.to_string()));
            Ok(())
        }
        fn sync(&self) -> Result<(), String> {
            lock(&self.calls).push("sync".into());
            Ok(())
        }
    }

    #[derive(Default)]
    struct Captured(Mutex<Vec<String>>);
    impl Notifier for Captured {
        fn notify(&self, title: &str, body: &str) {
            assert_eq!(title, NOTIFY_TITLE);
            lock(&self.0).push(body.to_string());
        }
    }

    struct Setup {
        guard: DiskGuardShared,
        free: Arc<AtomicU64>,
        dir: PathBuf,
    }

    impl Drop for Setup {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.dir);
        }
    }

    fn setup(name: &str, config: EngineConfig) -> Setup {
        let dir = std::env::temp_dir().join(format!("cc-disk-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let free = Arc::new(AtomicU64::new(100 * G));
        let f2 = Arc::clone(&free);
        let guard =
            DiskGuardShared::new(&EnginePaths::new(&dir), &config, Arc::new(move || Ok(f2.load(Ordering::SeqCst))));
        Setup { guard, free, dir }
    }

    fn head(raw: &str) -> RequestHead {
        crate::api::parse_head(raw.as_bytes()).unwrap()
    }

    #[test]
    fn classify_has_hysteresis() {
        let l = DiskLevels { warn: 10 * G, stop: 5 * G, resume: 6 * G };
        assert_eq!(classify(DiskGuard::Ok, 20 * G, l), DiskGuard::Ok);
        assert_eq!(classify(DiskGuard::Ok, 9 * G, l), DiskGuard::Low);
        assert_eq!(classify(DiskGuard::Low, 5 * G - 1, l), DiskGuard::Critical);
        assert_eq!(classify(DiskGuard::Ok, 5 * G, l), DiskGuard::Low, "exactly the stop level is not below it");
        assert_eq!(classify(DiskGuard::Critical, 5 * G + G / 2, l), DiskGuard::Critical, "between stop and resume");
        assert_eq!(classify(DiskGuard::Critical, 6 * G, l), DiskGuard::Low);
        assert_eq!(classify(DiskGuard::Critical, 50 * G, l), DiskGuard::Ok);
    }

    #[test]
    fn low_space_warns_once_then_every_30_minutes() {
        let s = setup("warn", EngineConfig::default());
        let (docker, notes) = (FakeDocker::with(&["web"]), Captured::default());
        let t0 = Instant::now();
        assert_eq!(s.guard.tick(&docker, &notes, t0).level, DiskGuard::Ok);
        assert_eq!(s.guard.poll_interval(), POLL);
        s.free.store(8 * G, Ordering::SeqCst);
        let t = s.guard.tick(&docker, &notes, t0);
        assert_eq!(t.level, DiskGuard::Low);
        assert_eq!(t.notices.len(), 1);
        assert!(t.notices[0].contains("Only 8.0 GiB free") && t.notices[0].contains("5.0 GiB"), "{:?}", t.notices);
        assert_eq!(s.guard.poll_interval(), POLL_LOW);
        // Still low, flapping across the warning level: no new notice within 30 min.
        for i in 1..100u64 {
            s.free.store(if i % 2 == 0 { 8 * G } else { 11 * G }, Ordering::SeqCst);
            assert!(s.guard.tick(&docker, &notes, t0 + Duration::from_secs(i * 10)).notices.is_empty());
        }
        s.free.store(7 * G, Ordering::SeqCst);
        assert_eq!(s.guard.tick(&docker, &notes, t0 + REMIND_EVERY).notices.len(), 1);
        assert_eq!(lock(&notes.0).len(), 2);
        assert!(docker.calls().is_empty(), "nothing stopped while only low");
        assert!(s.guard.message().is_some_and(|m| m.contains("7.0 GiB")));
    }

    #[test]
    fn critical_stops_everything_once_syncs_and_refuses_growth() {
        let s = setup("crit", EngineConfig::default());
        let (docker, notes) = (FakeDocker::with(&["db", "web"]), Captured::default());
        let now = Instant::now();
        s.free.store(4 * G, Ordering::SeqCst);
        let t = s.guard.tick(&docker, &notes, now);
        assert_eq!(t.level, DiskGuard::Critical);
        let mut stopped = t.stopped.clone();
        stopped.sort();
        assert_eq!(stopped, vec!["db", "web"]);
        assert!(docker.running_names().is_empty());
        assert_eq!(docker.calls().last().map(String::as_str), Some("sync"));
        assert_eq!(t.notices.len(), 1);
        assert!(
            t.notices[0].starts_with("Stopped 2 containers to protect their data: only 4.0 GiB"),
            "{:?}",
            t.notices
        );
        assert_eq!(s.guard.stopped().len(), 2);

        // Persisted for a daemon restart.
        let again = DiskGuardShared::new(&EnginePaths::new(&s.dir), &EngineConfig::default(), Arc::new(|| Ok(0)));
        let mut persisted = again.stopped();
        persisted.sort();
        assert_eq!(persisted, vec!["db", "web"]);

        // Requests that grow the disk are refused; reads, deletes and prunes pass.
        let refused = s.guard.refusal(&head("POST /v1.47/containers/db/start HTTP/1.1\r\n\r\n")).unwrap();
        assert!(refused.contains("only 4.0 GiB free on disk") && refused.contains("ccengine resume-disk"), "{refused}");
        for ok in [
            "GET /containers/json HTTP/1.1\r\n\r\n",
            "DELETE /images/abc HTTP/1.1\r\n\r\n",
            "POST /images/prune HTTP/1.1\r\n\r\n",
            "POST /containers/db/stop HTTP/1.1\r\n\r\n",
        ] {
            assert_eq!(s.guard.refusal(&head(ok)), None, "{ok}");
        }

        // A restart policy (or a raw attach start) brings one back: stopped again, recorded once.
        lock(&docker.running).push(("id-db".into(), "db".into()));
        let t = s.guard.tick(&docker, &notes, now + Duration::from_secs(1));
        assert_eq!(t.stopped, vec!["db"]);
        assert_eq!(t.notices.len(), 1);
        assert_eq!(s.guard.stopped().len(), 2);
        // Nothing running: quiet.
        let t = s.guard.tick(&docker, &notes, now + Duration::from_secs(2));
        assert!(t.notices.is_empty() && t.stopped.is_empty());
        // Between the stop and the resume level it stays critical.
        s.free.store(5 * G + G / 2, Ordering::SeqCst);
        assert_eq!(s.guard.tick(&docker, &notes, now + Duration::from_secs(3)).level, DiskGuard::Critical);
        assert!(s.guard.refusal(&head("POST /containers/create HTTP/1.1\r\n\r\n")).is_some());
        // Resume is refused until then.
        let e = s.guard.resume(&docker).unwrap_err();
        assert!(e.contains("only 5.5 GiB free"), "{e}");
        assert!(docker.running_names().is_empty());
    }

    #[test]
    fn recovery_notifies_and_resume_restarts_exactly_the_stopped_set() {
        let s = setup("resume", EngineConfig::default());
        let (docker, notes) = (FakeDocker::with(&["db", "web", "cache"]), Captured::default());
        let now = Instant::now();
        s.free.store(3 * G, Ordering::SeqCst);
        s.guard.tick(&docker, &notes, now);
        // The user starts nothing, removes "cache" to free space, and an unrelated container
        // "other" exists but was never stopped by the guard.
        lock(&docker.exist).remove("cache");
        lock(&docker.exist).insert("other".into());
        s.free.store(20 * G, Ordering::SeqCst);
        let t = s.guard.tick(&docker, &notes, now + Duration::from_secs(1));
        assert_eq!(t.level, DiskGuard::Ok);
        assert_eq!(t.notices.len(), 1);
        assert!(
            t.notices[0].starts_with("Disk space recovered: 20.0 GiB free. Run `ccengine resume-disk`"),
            "{:?}",
            t.notices
        );
        assert!(docker.running_names().is_empty(), "no automatic restart by default");
        assert!(s.guard.refusal(&head("POST /containers/db/start HTTP/1.1\r\n\r\n")).is_none());

        let mut started = s.guard.resume(&docker).unwrap();
        started.sort();
        assert_eq!(started, vec!["db", "web"]);
        assert_eq!(docker.running_names(), vec!["db", "web"]);
        assert!(!docker.calls().contains(&"start other".to_string()));
        assert!(s.guard.stopped().is_empty(), "a removed container is forgotten");
        assert_eq!(s.guard.message(), None);
        // Nothing left: a second resume is a no-op.
        assert_eq!(s.guard.resume(&docker).unwrap(), Vec::<String>::new());
    }

    #[test]
    fn failed_stops_and_starts_are_reported_not_fatal() {
        let s = setup("fail", EngineConfig::default());
        let mut docker = FakeDocker::with(&["db", "web"]);
        docker.fail_stop.insert("id-web".into());
        docker.fail_start.insert("db".into());
        let notes = Captured::default();
        s.free.store(G, Ordering::SeqCst);
        let t = s.guard.tick(&docker, &notes, Instant::now());
        assert_eq!(t.stopped, vec!["db"]);
        assert_eq!(s.guard.stopped().len(), 2, "a container that failed to stop is still recorded");
        docker.fail_stop.clear();
        s.free.store(50 * G, Ordering::SeqCst);
        s.guard.tick(&docker, &notes, Instant::now());
        let e = s.guard.resume(&docker).unwrap_err();
        assert!(e.contains("restarted 1 of 2") && e.contains("db: port is already allocated"), "{e}");
        assert_eq!(s.guard.stopped(), vec!["db"], "the failed one stays for the next resume");
    }

    #[test]
    fn restart_after_recovery_option() {
        let config = EngineConfig { disk_restart_after_recovery: true, ..EngineConfig::default() };
        let s = setup("auto", config);
        let (docker, notes) = (FakeDocker::with(&["db"]), Captured::default());
        s.free.store(G, Ordering::SeqCst);
        s.guard.tick(&docker, &notes, Instant::now());
        assert!(docker.running_names().is_empty());
        s.free.store(30 * G, Ordering::SeqCst);
        s.guard.tick(&docker, &notes, Instant::now());
        assert_eq!(docker.running_names(), vec!["db"]);
        assert!(s.guard.stopped().is_empty());
    }

    #[test]
    fn critical_with_the_vm_stopped_only_notifies() {
        let s = setup("vmdown", EngineConfig::default());
        let docker = FakeDocker { vm_down: true, ..FakeDocker::default() };
        let notes = Captured::default();
        s.free.store(G, Ordering::SeqCst);
        let t = s.guard.tick(&docker, &notes, Instant::now());
        assert_eq!(t.level, DiskGuard::Critical);
        assert!(t.notices[0].contains("will not run containers"), "{:?}", t.notices);
        assert!(docker.calls().is_empty());
        // Repeated samples while critical stay quiet.
        assert!(s.guard.tick(&docker, &notes, Instant::now()).notices.is_empty());
    }

    #[test]
    fn start_gate_refuses_below_stop_unless_maintenance() {
        let s = setup("gate", EngineConfig::default());
        assert_eq!(s.guard.start_gate(false, false), Ok(()));
        s.free.store(4 * G, Ordering::SeqCst);
        let e = s.guard.start_gate(false, false).unwrap_err();
        assert!(e.contains("will not start the VM: only 4.0 GiB free") && e.contains("--low-disk"), "{e}");
        assert_eq!(s.guard.start_gate(true, false), Ok(()));
        let e = s.guard.start_gate(true, true).unwrap_err();
        assert!(e.contains("will not build the VM image"), "{e}");
        // Between stop and warn: starts are fine.
        s.free.store(7 * G, Ordering::SeqCst);
        assert_eq!(s.guard.start_gate(false, true), Ok(()));
    }

    #[test]
    fn guard_off_and_unreadable_free_space_never_block() {
        let s = setup("off", EngineConfig { disk_stop_free_gib: 0, ..EngineConfig::default() });
        s.free.store(0, Ordering::SeqCst);
        let docker = FakeDocker::with(&["db"]);
        assert_eq!(s.guard.tick(&docker, &Captured::default(), Instant::now()).level, DiskGuard::Ok);
        assert_eq!(s.guard.start_gate(false, true), Ok(()));
        assert_eq!(s.guard.free(), None);

        let dir = std::env::temp_dir().join(format!("cc-disk-err-{}", std::process::id()));
        let g = DiskGuardShared::new(
            &EnginePaths::new(&dir),
            &EngineConfig::default(),
            Arc::new(|| Err(io::Error::other("boom"))),
        );
        let t = g.tick(&docker, &Captured::default(), Instant::now());
        assert_eq!(t.level, DiskGuard::Ok);
        assert!(t.stopped.is_empty());
        assert_eq!(g.start_gate(false, false), Ok(()));
        assert_eq!(docker.running_names(), vec!["db"]);
    }

    #[test]
    fn a_corrupt_state_file_is_ignored_and_bad_names_dropped() {
        let dir = std::env::temp_dir().join(format!("cc-disk-corrupt-{}", std::process::id()));
        let paths = EnginePaths::new(&dir);
        fs::create_dir_all(paths.run_dir()).unwrap();
        let file = paths.run_dir().join("disk-guard.json");
        fs::write(&file, b"{not json").unwrap();
        let g = DiskGuardShared::new(&paths, &EngineConfig::default(), Arc::new(|| Ok(0)));
        assert!(g.stopped().is_empty());
        fs::write(&file, br#"{"stopped": ["ok-1", "../../x", "", "a b"]}"#).unwrap();
        let g = DiskGuardShared::new(&paths, &EngineConfig::default(), Arc::new(|| Ok(0)));
        assert_eq!(g.stopped(), vec!["ok-1"]);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn atomic_writes_replace_whole_files() {
        let dir = std::env::temp_dir().join(format!("cc-disk-atomic-{}", std::process::id()));
        let p = dir.join("sub").join("state.json");
        write_atomic(&p, b"one").unwrap();
        write_atomic(&p, b"two").unwrap();
        assert_eq!(fs::read(&p).unwrap(), b"two");
        assert_eq!(fs::read_dir(p.parent().unwrap()).unwrap().count(), 1, "no temp file left");
        // A directory in the way: an error, not a panic, and no temp file left.
        let blocked = dir.join("blocked");
        fs::create_dir_all(blocked.join("x")).unwrap();
        assert!(write_atomic(&blocked, b"x").is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn notifier_text_is_passed_as_arguments() {
        let evil = "\" & do shell script \"touch /tmp/pwned\" & \"`$(id)`";
        let Some(cmd) = notify_command("CodeCraft Engine", evil) else { return };
        let args: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().to_string()).collect();
        assert!(args.iter().any(|a| a == evil), "the text is one argument, verbatim: {args:?}");
        assert!(
            args.iter()
                .filter(|a| a.contains("display notification") || a.starts_with("on run"))
                .all(|a| !a.contains(evil)),
            "the text is never part of a script"
        );
    }

    #[test]
    fn fake_free_space_file() {
        let dir = std::env::temp_dir().join(format!("cc-disk-fake-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        // Without the variable: the real filesystem.
        if std::env::var_os(FAKE_FREE_ENV).is_none() {
            assert!(host_source(&EnginePaths::new(&dir))().unwrap() > 0);
        }
        let file = dir.join("free");
        let source = file_source(file.clone());
        assert!(source().is_err(), "missing file");
        fs::write(&file, "4294967296\n").unwrap();
        assert_eq!(source().unwrap(), 4 << 30);
        fs::write(&file, "lots").unwrap();
        assert!(source().is_err());
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn gib_formatting() {
        assert_eq!(gib(5 * G), "5.0 GiB");
        assert_eq!(gib(G / 2 * 9), "4.5 GiB");
        assert_eq!(gib(0), "0.0 GiB");
    }
}
