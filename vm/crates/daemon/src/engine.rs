//! VM lifecycle: provision, start, readiness, stop, adoption after a daemon restart, idle stop.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write};
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use codecraft_engine_proto::boot::{BootConfig, GUEST_TAG, share_tag};
use codecraft_engine_proto::config::EngineConfig;
use codecraft_engine_proto::control::{Status, VmState};
use codecraft_engine_proto::paths::EnginePaths;
use codecraft_engine_proto::splice::FramedIo;
use codecraft_engine_proto::wire::{self, AGENT_PORT, GUEST_DOCKER_SOCK, HOST_PORT, Request, Target};
use codecraft_engine_proto::{ENGINE_VERSION, http};
use codecraft_vmm::{Disk, Exec, FsShare, Network, Root, VmSpec, VsockPort};

use crate::disk::{self, Container, DiskGuardShared, StartError};
use crate::ports::Forwarder;
use crate::{log, provision, sys};

/// How long a start may take before it is reported as failed.
const START_TIMEOUT: Duration = Duration::from_secs(120);
/// How long a clean shutdown may take before the VM is killed.
const STOP_TIMEOUT: Duration = Duration::from_secs(30);

struct Inner {
    state: VmState,
    child: Option<Child>,
    vm_pid: Option<u32>,
    ready_at: Option<Instant>,
    last_boot_ms: Option<u64>,
    last_error: Option<String>,
    containers_running: usize,
    /// Incremented on every start; background watchers of an older VM exit when it changes.
    generation: u64,
}

/// The engine: one VM, its state and its port forwards.
pub struct Engine {
    pub paths: EnginePaths,
    pub config: EngineConfig,
    inner: Mutex<Inner>,
    changed: Condvar,
    active: AtomicUsize,
    last_activity: Mutex<Instant>,
    /// Keyed by (host ip, host port, protocol).
    pub forwards: Mutex<BTreeMap<(String, u16, String), Forwarder>>,
    /// Containers being stopped because a published port is taken on the host.
    pub clash_stops: Mutex<BTreeSet<String>>,
    /// Free host disk space and the containers stopped for it (`disk`).
    pub disk: DiskGuardShared,
}

/// Counts an open client connection; the VM is not idle while one exists.
pub struct ActiveGuard {
    engine: Arc<Engine>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.engine.active.fetch_sub(1, Ordering::SeqCst);
        self.engine.touch();
    }
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Engine {
    pub fn new(paths: EnginePaths, config: EngineConfig) -> Arc<Self> {
        let source = disk::host_source(&paths);
        Self::with_free_source(paths, config, source)
    }

    /// An engine whose disk guard reads free space from `source` (tests).
    pub fn with_free_source(paths: EnginePaths, config: EngineConfig, source: disk::FreeSource) -> Arc<Self> {
        let disk = DiskGuardShared::new(&paths, &config, source);
        Arc::new(Self {
            disk,
            paths,
            config,
            inner: Mutex::new(Inner {
                state: VmState::Stopped,
                child: None,
                vm_pid: None,
                ready_at: None,
                last_boot_ms: None,
                last_error: None,
                containers_running: 0,
                generation: 0,
            }),
            changed: Condvar::new(),
            active: AtomicUsize::new(0),
            last_activity: Mutex::new(Instant::now()),
            forwards: Mutex::new(BTreeMap::new()),
            clash_stops: Mutex::new(BTreeSet::new()),
        })
    }

    pub fn activity(self: &Arc<Self>) -> ActiveGuard {
        self.active.fetch_add(1, Ordering::SeqCst);
        self.touch();
        ActiveGuard { engine: Arc::clone(self) }
    }

    fn touch(&self) {
        *lock(&self.last_activity) = Instant::now();
    }

    pub fn state(&self) -> VmState {
        lock(&self.inner).state
    }

    pub fn generation(&self) -> u64 {
        lock(&self.inner).generation
    }

    /// Records a problem for `status.last_error` (cleared by the next VM start).
    pub fn set_last_error(&self, message: String) {
        lock(&self.inner).last_error = Some(message);
    }

    pub fn set_containers_running(&self, n: usize) {
        let mut inner = lock(&self.inner);
        if inner.containers_running != n {
            inner.containers_running = n;
            drop(inner);
            self.touch();
        }
    }

    pub fn status(&self) -> Status {
        let inner = lock(&self.inner);
        let ports = lock(&self.forwards).values().map(|f| f.info.clone()).collect();
        Status {
            engine_version: ENGINE_VERSION.to_string(),
            state: inner.state,
            daemon_pid: std::process::id(),
            vm_pid: inner.vm_pid,
            uptime_secs: inner.ready_at.map(|t| t.elapsed().as_secs()),
            last_boot_ms: inner.last_boot_ms,
            docker_host: self.paths.docker_host(),
            containers_running: inner.containers_running,
            active_connections: self.active.load(Ordering::SeqCst),
            ports,
            cpus: self.config.cpus,
            memory_mib: self.config.memory_mib,
            idle_timeout_secs: self.config.idle_timeout_secs,
            last_error: inner.last_error.clone(),
            disk_free_bytes: self.disk.free(),
            disk_guard: self.disk.level(),
            disk_stopped_containers: self.disk.stopped(),
            disk_warn_free_bytes: self.disk.levels().map_or(0, |l| l.warn),
            disk_stop_free_bytes: self.disk.levels().map_or(0, |l| l.stop),
            disk_resume_free_bytes: self.disk.levels().map_or(0, |l| l.resume),
            disk_guard_message: self.disk.message(),
        }
    }

    /// A raw connection to the guest agent.
    pub fn agent_raw(&self) -> io::Result<UnixStream> {
        let s = UnixStream::connect(self.paths.agent_sock())?;
        Ok(s)
    }

    /// A framed byte stream to `target` inside the guest.
    pub fn agent_connect(&self, target: Target) -> io::Result<UnixStream> {
        let mut s = self.agent_raw()?;
        s.set_read_timeout(Some(Duration::from_secs(15)))?;
        wire::call(&mut s, &Request::Connect { target })?;
        s.set_read_timeout(None)?;
        Ok(s)
    }

    /// One HTTP request to the Docker API in the guest.
    pub fn docker_request(&self, method: &str, path: &str) -> io::Result<http::Response> {
        self.docker_request_timeout(method, path, Duration::from_secs(30))
    }

    /// [`Self::docker_request`] with a custom read timeout (a container stop waits for its
    /// grace period).
    pub fn docker_request_timeout(&self, method: &str, path: &str, timeout: Duration) -> io::Result<http::Response> {
        let s = self.agent_connect(Target::Unix(GUEST_DOCKER_SOCK.into()))?;
        s.set_read_timeout(Some(timeout))?;
        http::request(FramedIo::new(s), method, path, None)
    }

    /// Runs a command in the guest (no terminal, output dropped) and returns its exit code.
    pub fn agent_exec(&self, argv: &[&str], timeout: Duration) -> io::Result<i32> {
        let mut s = self.agent_raw()?;
        s.set_read_timeout(Some(timeout))?;
        let argv = argv.iter().map(|a| a.to_string()).collect();
        wire::call(&mut s, &Request::Exec { argv, tty: false, rows: 0, cols: 0, env: Vec::new() })?;
        let _ = wire::write_frame(&mut s, wire::FrameKind::Eof, &[]);
        let mut payload = Vec::new();
        loop {
            match wire::read_frame(&mut s, &mut payload)? {
                Some(wire::FrameKind::Exit) => return Ok(wire::parse_exit(&payload).unwrap_or(-1)),
                Some(_) => {}
                None => return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "the command's stream ended")),
            }
        }
    }

    fn ping_agent(&self) -> io::Result<serde_json::Value> {
        let mut s = self.agent_raw()?;
        s.set_read_timeout(Some(Duration::from_secs(2)))?;
        Ok(wire::call(&mut s, &Request::Ping)?.unwrap_or_default())
    }

    /// Makes sure the VM is running, starting (and provisioning) it if needed. Blocks until it
    /// is ready or failed. Concurrent callers wait for the same start.
    pub fn ensure_running(self: &Arc<Self>) -> Result<(), String> {
        self.ensure_running_mode(false)
    }

    /// [`Self::ensure_running`] that boots even below the disk guard's stop level
    /// (maintenance: the guard keeps containers stopped).
    pub fn ensure_running_low_disk(self: &Arc<Self>) -> Result<(), String> {
        self.ensure_running_mode(true)
    }

    fn ensure_running_mode(self: &Arc<Self>, low_disk: bool) -> Result<(), String> {
        let mut inner = lock(&self.inner);
        loop {
            match inner.state {
                VmState::Running => return Ok(()),
                VmState::Starting | VmState::Provisioning | VmState::Stopping => {
                    inner = self.changed.wait(inner).unwrap_or_else(PoisonError::into_inner);
                }
                VmState::Stopped | VmState::Failed => {
                    inner.state = VmState::Starting;
                    inner.last_error = None;
                    drop(inner);
                    let result = self.start(low_disk);
                    let mut inner = lock(&self.inner);
                    match &result {
                        Ok(()) => inner.state = VmState::Running,
                        Err(e) => {
                            log!("start failed: {e}");
                            inner.state = VmState::Failed;
                            inner.last_error = Some(e.clone());
                            if let Some(mut child) = inner.child.take() {
                                let _ = child.kill();
                                let _ = child.wait();
                            }
                            inner.vm_pid = None;
                        }
                    }
                    let generation = inner.generation;
                    drop(inner);
                    self.changed.notify_all();
                    if result.is_ok() {
                        crate::ports::start_watcher(Arc::clone(self), generation);
                    }
                    return result;
                }
            }
        }
    }

    fn set_state(&self, state: VmState) {
        lock(&self.inner).state = state;
        self.changed.notify_all();
    }

    fn start(self: &Arc<Self>, low_disk: bool) -> Result<(), String> {
        let paths = &self.paths;
        // A full host disk corrupts what the VM writes: do not boot (or build the image) below
        // the disk guard's stop level.
        self.disk.start_gate(low_disk, provision::needs_provisioning(paths))?;
        for dir in [paths.vm_dir(), paths.run_dir(), paths.logs_dir(), paths.guest_dir()] {
            fs::create_dir_all(&dir).map_err(|e| format!("cannot create {}: {e}", dir.display()))?;
        }
        if !paths.guest_agent().exists() {
            return Err(format!("guest agent missing: {} (run vm/scripts/install.sh)", paths.guest_agent().display()));
        }
        // A host that cannot run the VM (no usable /dev/kvm, an Intel Mac) fails here with a
        // message, not later with a hypervisor error from inside codecraft-vmm.
        codecraft_engine_proto::host::check()?;
        if provision::needs_provisioning(paths) {
            self.set_state(VmState::Provisioning);
            log!("building the system image (first start)");
            provision::provision(paths, self.config.cpus, |spec, spec_path| launch_vmm(paths, spec, spec_path))?;
            self.set_state(VmState::Starting);
        }
        ensure_sparse_file(&paths.data_img(), self.config.data_disk_gib.saturating_mul(1 << 30))?;
        let boot = BootConfig::from_config(&self.config);
        let boot_json = serde_json::to_string_pretty(&boot).map_err(|e| e.to_string())?;
        fs::write(paths.boot_config(), boot_json).map_err(|e| format!("cannot write boot.json: {e}"))?;
        rotate(&paths.console_log());
        let _ = fs::remove_file(paths.agent_sock());

        let spec = runtime_spec(paths, &self.config);
        let started = Instant::now();
        let child = launch_vmm(paths, &spec, &paths.vm_spec()).map_err(|e| format!("cannot start the VM: {e}"))?;
        let pid = child.id();
        let _ = fs::write(paths.run_dir().join("vm.pid"), format!("{pid}\n"));
        {
            let mut inner = lock(&self.inner);
            inner.child = Some(child);
            inner.vm_pid = Some(pid);
            inner.generation = inner.generation.wrapping_add(1);
        }
        log!("VM process {pid} started");

        // Ready = the agent answers and dockerd answers /_ping.
        let mut agent_up = false;
        loop {
            if started.elapsed() > START_TIMEOUT {
                return Err(format!(
                    "the VM did not become ready in {} s; see {}",
                    START_TIMEOUT.as_secs(),
                    paths.console_log().display()
                ));
            }
            if let Some(code) = self.child_exit_code() {
                return Err(format!("the VM exited during start ({code}); {}", tail(&paths.console_log(), 12)));
            }
            if let Ok(v) = self.ping_agent() {
                if !agent_up {
                    agent_up = true;
                    log!("agent up after {} ms", started.elapsed().as_millis());
                }
                if v.get("docker_ready").and_then(|b| b.as_bool()) == Some(true)
                    && self.docker_request("GET", "/_ping").is_ok_and(|r| r.head.status == 200)
                {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(if agent_up { 25 } else { 10 }));
        }
        let ms = started.elapsed().as_millis() as u64;
        log!("docker ready {ms} ms after VM start");
        let mut inner = lock(&self.inner);
        inner.ready_at = Some(Instant::now());
        inner.last_boot_ms = Some(ms);
        drop(inner);
        self.touch();
        Ok(())
    }

    /// `Some(description)` if our VM child has exited.
    fn child_exit_code(&self) -> Option<String> {
        let mut inner = lock(&self.inner);
        let child = inner.child.as_mut()?;
        match child.try_wait() {
            Ok(Some(status)) => Some(status.to_string()),
            _ => None,
        }
    }

    /// Stops the VM (dockerd stops its containers first). No-op when stopped.
    pub fn stop(self: &Arc<Self>) -> Result<(), String> {
        let mut inner = lock(&self.inner);
        loop {
            match inner.state {
                VmState::Stopped | VmState::Failed => return Ok(()),
                VmState::Starting | VmState::Provisioning | VmState::Stopping => {
                    inner = self.changed.wait(inner).unwrap_or_else(PoisonError::into_inner);
                }
                VmState::Running => break,
            }
        }
        inner.state = VmState::Stopping;
        let child = inner.child.take();
        let pid = inner.vm_pid;
        drop(inner);
        self.changed.notify_all();
        crate::ports::clear(self);
        log!("stopping the VM");

        let asked = self.agent_raw().and_then(|mut s| {
            s.set_read_timeout(Some(Duration::from_secs(5)))?;
            wire::call(&mut s, &Request::Shutdown).map(drop)
        });
        if let Err(e) = &asked {
            log!("clean shutdown request failed: {e}");
        }
        let deadline = Instant::now() + STOP_TIMEOUT;
        let exited = match child {
            Some(mut c) => loop {
                if matches!(c.try_wait(), Ok(Some(_))) {
                    break true;
                }
                if Instant::now() > deadline {
                    let _ = c.kill();
                    let _ = c.wait();
                    break false;
                }
                thread::sleep(Duration::from_millis(50));
            },
            None => match pid {
                Some(pid) => loop {
                    if !sys::process_alive(pid) {
                        break true;
                    }
                    if Instant::now() > deadline {
                        let _ = sys::signal(pid, sys::SIGKILL);
                        break false;
                    }
                    thread::sleep(Duration::from_millis(50));
                },
                None => true,
            },
        };
        if !exited {
            log!("the VM did not power off in {} s; killed it", STOP_TIMEOUT.as_secs());
        }
        let _ = fs::remove_file(self.paths.run_dir().join("vm.pid"));
        let mut inner = lock(&self.inner);
        inner.state = VmState::Stopped;
        inner.vm_pid = None;
        inner.ready_at = None;
        inner.containers_running = 0;
        drop(inner);
        self.changed.notify_all();
        log!("VM stopped");
        Ok(())
    }

    /// Adopts a VM left running by a previous daemon (crash or upgrade), so its containers
    /// survive. Kills it if it does not answer.
    pub fn adopt_existing(self: &Arc<Self>) {
        let pid_file = self.paths.run_dir().join("vm.pid");
        let Some(pid) = fs::read_to_string(&pid_file).ok().and_then(|s| s.trim().parse::<u32>().ok()) else {
            return;
        };
        if !sys::process_alive(pid) {
            let _ = fs::remove_file(&pid_file);
            return;
        }
        if self.ping_agent().is_ok() && self.docker_request("GET", "/_ping").is_ok_and(|r| r.head.status == 200) {
            let generation = {
                let mut inner = lock(&self.inner);
                inner.state = VmState::Running;
                inner.vm_pid = Some(pid);
                inner.ready_at = Some(Instant::now());
                inner.generation = inner.generation.wrapping_add(1);
                inner.generation
            };
            log!("adopted the running VM (pid {pid})");
            crate::ports::start_watcher(Arc::clone(self), generation);
        } else {
            log!("killing unresponsive VM process {pid}");
            let _ = sys::signal(pid, sys::SIGKILL);
            let _ = fs::remove_file(&pid_file);
        }
    }

    /// Periodic check: notices a VM that died on its own, and stops an idle one.
    pub fn tick(self: &Arc<Self>) {
        let mut died = None;
        {
            let mut inner = lock(&self.inner);
            if inner.state == VmState::Running {
                let gone = match inner.child.as_mut() {
                    Some(c) => match c.try_wait() {
                        Ok(Some(status)) => Some(status.to_string()),
                        _ => None,
                    },
                    None => inner.vm_pid.filter(|p| !sys::process_alive(*p)).map(|_| "exited".to_string()),
                };
                if let Some(how) = gone {
                    inner.state = VmState::Failed;
                    inner.child = None;
                    inner.vm_pid = None;
                    inner.ready_at = None;
                    inner.containers_running = 0;
                    inner.last_error = Some(format!("the VM stopped unexpectedly ({how})"));
                    died = Some(how);
                }
            }
        }
        if let Some(how) = died {
            log!("the VM stopped unexpectedly ({how}); {}", tail(&self.paths.console_log(), 8));
            self.changed.notify_all();
            crate::ports::clear(self);
            return;
        }
        let timeout = self.config.idle_timeout_secs;
        if timeout == 0 || self.state() != VmState::Running {
            return;
        }
        let busy = self.active.load(Ordering::SeqCst) > 0 || lock(&self.inner).containers_running > 0;
        if busy {
            self.touch();
            return;
        }
        if lock(&self.last_activity).elapsed() >= Duration::from_secs(timeout) {
            log!("idle for {timeout} s with no containers running");
            let _ = self.stop();
        }
    }
}

/// The disk guard's Docker calls, against dockerd in the VM.
impl disk::Docker for Arc<Engine> {
    fn vm_running(&self) -> bool {
        self.state() == VmState::Running
    }

    fn running_containers(&self) -> Result<Vec<Container>, String> {
        let resp = self.docker_request("GET", "/containers/json").map_err(|e| e.to_string())?;
        if resp.head.status != 200 {
            return Err(format!("/containers/json returned {}", resp.head.status));
        }
        let list: serde_json::Value = serde_json::from_slice(&resp.body).map_err(|e| e.to_string())?;
        Ok(running_from_list(&list))
    }

    fn stop_container(&self, id: &str) -> Result<(), String> {
        if !disk::valid_ref(id) {
            return Err(format!("unexpected container id {id:?}"));
        }
        let grace = disk::STOP_GRACE_SECS;
        let path = format!("/containers/{id}/stop?t={grace}");
        // dockerd answers after the container exited: the grace period plus the kill.
        let resp = self
            .docker_request_timeout("POST", &path, Duration::from_secs(u64::from(grace) + 60))
            .map_err(|e| e.to_string())?;
        match resp.head.status {
            204 | 304 | 404 => Ok(()),
            other => Err(format!("stop returned {other}: {}", String::from_utf8_lossy(&resp.body).trim())),
        }
    }

    fn start_container(&self, name: &str) -> Result<(), StartError> {
        if !disk::valid_ref(name) {
            return Err(StartError::NotFound);
        }
        // Same host-port check as a start through the API proxy.
        crate::ports::check_start(self, name).map_err(StartError::Other)?;
        let resp = self
            .docker_request("POST", &format!("/containers/{name}/start"))
            .map_err(|e| StartError::Other(e.to_string()))?;
        match resp.head.status {
            204 | 304 => Ok(()),
            404 => Err(StartError::NotFound),
            other => {
                let body: serde_json::Value = serde_json::from_slice(&resp.body).unwrap_or_default();
                let message = body.get("message").and_then(|m| m.as_str()).unwrap_or("").to_string();
                Err(StartError::Other(format!("start returned {other}: {message}")))
            }
        }
    }

    fn sync(&self) -> Result<(), String> {
        match self.agent_exec(&["sync"], Duration::from_secs(120)) {
            Ok(0) => Ok(()),
            Ok(code) => Err(format!("sync exited with {code}")),
            Err(e) => Err(e.to_string()),
        }
    }
}

/// Running containers from a `/containers/json` body.
pub fn running_from_list(list: &serde_json::Value) -> Vec<Container> {
    let mut out = Vec::new();
    for c in list.as_array().map(Vec::as_slice).unwrap_or_default() {
        if c.get("State").and_then(|s| s.as_str()) != Some("running") {
            continue;
        }
        let Some(id) = c.get("Id").and_then(|i| i.as_str()).filter(|i| disk::valid_ref(i)) else { continue };
        let name = c
            .get("Names")
            .and_then(|n| n.as_array())
            .and_then(|n| n.first())
            .and_then(|n| n.as_str())
            .map(|n| n.trim_start_matches('/'))
            .filter(|n| disk::valid_ref(n))
            .unwrap_or(id);
        out.push(Container { id: id.to_string(), name: name.to_string() });
    }
    out
}

/// The runtime VM: system disk as root, data disk, guest dir + host shares over virtio-fs, vsock
/// bridges for the agent and the host services, no TSI.
pub fn runtime_spec(paths: &EnginePaths, config: &EngineConfig) -> VmSpec {
    let mut shares = vec![FsShare { tag: GUEST_TAG.into(), path: paths.guest_dir(), read_only: true }];
    for (i, s) in config.shares.iter().enumerate() {
        let host = PathBuf::from(&s.host_path);
        if host.is_dir() {
            shares.push(FsShare { tag: share_tag(i), path: host, read_only: s.read_only });
        }
    }
    VmSpec {
        cpus: config.cpus,
        memory_mib: config.memory_mib,
        root: Root::Disk { device: "/dev/vda".into(), fstype: "ext4".into() },
        disks: vec![
            Disk { id: "system".into(), path: paths.system_img(), read_only: false },
            Disk { id: "data".into(), path: paths.data_img(), read_only: false },
        ],
        shares,
        vsock_ports: vec![
            VsockPort { port: AGENT_PORT, path: paths.agent_sock(), listen: true },
            VsockPort { port: HOST_PORT, path: paths.host_sock(), listen: false },
        ],
        network: Network::VsockOnly,
        exec: Exec {
            path: "/sbin/codecraft-boot".into(),
            args: vec![],
            env: vec!["PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin:/sbin:/bin".into(), "HOME=/root".into()],
            workdir: None,
        },
        console_log: Some(paths.console_log()),
        free_page_reporting: true,
        log_level: config.vmm_log_level,
    }
}

/// The `codecraft-vmm` binary: next to this executable, else in the engine's `bin/`.
pub fn vmm_binary(paths: &EnginePaths) -> PathBuf {
    let sibling = std::env::current_exe().ok().and_then(|p| p.parent().map(|d| d.join("codecraft-vmm")));
    match sibling {
        Some(p) if p.exists() => p,
        _ => paths.bin_dir().join("codecraft-vmm"),
    }
}

/// Writes the spec and starts `codecraft-vmm` in its own process group.
/// Tuning switches of our libkrun build (`vm/scripts/patches/`; a stock libkrun ignores them).
/// `KRUN_FS_NO_FLUSH=1`: virtio-fs answers FUSE FLUSH with ENOSYS, so the guest stops sending
/// one per `close()` (the host side only emulated a `close` of a dup'ed fd): about a quarter
/// off small-file creates and reads on bind mounts, no cost when idle.
///
/// The same patch adds `KRUN_HALT_POLL_US` (an idle vCPU polls that long before its thread
/// parks, like KVM's halt polling). It is not set by default: 200 µs made reads faster but
/// quadrupled the idle VM's CPU (0.3 % -> 1.3 %). Set it in the daemon's environment to try it.
///
/// A variable already set in the daemon's environment wins (`is_set`), to measure or turn off.
pub const VMM_TUNING: [(&str, &str); 1] = [("KRUN_FS_NO_FLUSH", "1")];

/// The tuning variables to set on `codecraft-vmm`.
pub fn vmm_env(is_set: impl Fn(&str) -> bool) -> Vec<(&'static str, &'static str)> {
    VMM_TUNING.iter().copied().filter(|(k, _)| !is_set(k)).collect()
}

pub fn launch_vmm(paths: &EnginePaths, spec: &VmSpec, spec_path: &Path) -> io::Result<Child> {
    spec.validate().map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e.to_string()))?;
    if let Some(dir) = spec_path.parent() {
        fs::create_dir_all(dir)?;
    }
    fs::write(spec_path, serde_json::to_vec_pretty(spec).map_err(io::Error::other)?)?;
    fs::create_dir_all(paths.logs_dir())?;
    let log_path = paths.logs_dir().join("vmm.log");
    let mut log = fs::OpenOptions::new().create(true).append(true).open(&log_path)?;
    let _ = writeln!(log, "{} launching VM", crate::log::now());
    let mut cmd = Command::new(vmm_binary(paths));
    for (key, value) in vmm_env(|k| std::env::var_os(k).is_some()) {
        cmd.env(key, value);
    }
    cmd.arg("--spec")
        .arg(spec_path)
        .arg("--lib-dir")
        .arg(paths.lib_dir())
        .stdin(Stdio::null())
        .stdout(log.try_clone()?)
        .stderr(log)
        .process_group(0)
        .spawn()
}

fn ensure_sparse_file(path: &Path, bytes: u64) -> Result<(), String> {
    match fs::metadata(path) {
        Ok(m) if m.len() >= bytes => Ok(()),
        // Growing a raw image is safe; the guest's ext4 can be resized later (resize2fs).
        Ok(_) | Err(_) => fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(path)
            .and_then(|f| f.set_len(bytes))
            .map_err(|e| format!("cannot create {}: {e}", path.display())),
    }
}

fn rotate(path: &Path) {
    if path.exists() {
        let _ = fs::rename(path, path.with_extension("log.1"));
    }
}

/// The last `n` lines of a log file, for error messages.
pub fn tail(path: &Path, n: usize) -> String {
    let text = fs::read_to_string(path).unwrap_or_default();
    let lines: Vec<&str> = text.lines().collect();
    let start = lines.len().saturating_sub(n);
    format!("{} tail:\n{}", path.display(), lines.get(start..).unwrap_or_default().join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use codecraft_engine_proto::config::Share;

    #[test]
    fn runtime_spec_is_valid_and_shares_existing_dirs_only() {
        let paths = EnginePaths::new("/tmp/cc-engine-test");
        let tmp = std::env::temp_dir();
        let config = EngineConfig {
            shares: vec![Share::new(tmp.to_string_lossy().to_string()), Share::new("/definitely/not/here")],
            ..EngineConfig::default()
        };
        let spec = runtime_spec(&paths, &config);
        spec.validate().unwrap();
        assert_eq!(spec.network, Network::VsockOnly);
        assert_eq!(spec.shares.first().map(|s| s.tag.as_str()), Some(GUEST_TAG));
        assert!(spec.shares.first().is_some_and(|s| s.read_only));
        assert_eq!(spec.shares.len(), 2, "missing host dirs are skipped");
        assert_eq!(spec.disks.len(), 2);
        assert!(spec.vsock_ports.iter().any(|v| v.port == AGENT_PORT && v.listen));
        assert!(spec.vsock_ports.iter().any(|v| v.port == HOST_PORT && !v.listen));
    }

    #[test]
    fn sparse_files_are_created_and_grown_not_shrunk() {
        let p = std::env::temp_dir().join(format!("cc-sparse-{}", std::process::id()));
        ensure_sparse_file(&p, 1 << 20).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len(), 1 << 20);
        ensure_sparse_file(&p, 1 << 10).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len(), 1 << 20);
        ensure_sparse_file(&p, 1 << 21).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len(), 1 << 21);
        let _ = fs::remove_file(p);
    }

    #[test]
    fn stopped_engine_status_and_idle_tick() {
        let dir = std::env::temp_dir().join(format!("cc-engine-{}", std::process::id()));
        let engine =
            Engine::new(EnginePaths::new(&dir), EngineConfig { idle_timeout_secs: 1, ..EngineConfig::default() });
        let s = engine.status();
        assert_eq!(s.state, VmState::Stopped);
        assert_eq!(s.active_connections, 0);
        {
            let _g = engine.activity();
            assert_eq!(engine.status().active_connections, 1);
        }
        assert_eq!(engine.status().active_connections, 0);
        engine.tick(); // stopped: nothing to do
        engine.stop().unwrap(); // stopping a stopped engine is a no-op
        assert_eq!(engine.state(), VmState::Stopped);
    }

    #[test]
    fn vmm_tuning_defaults_yield_to_the_environment() {
        let all = vmm_env(|_| false);
        assert_eq!(all, VMM_TUNING.to_vec());
        assert_eq!(all, vec![("KRUN_FS_NO_FLUSH", "1")]);
        assert!(vmm_env(|k| k == "KRUN_FS_NO_FLUSH").is_empty(), "an explicit setting wins");
    }

    #[test]
    fn running_containers_from_a_list() {
        let list = serde_json::json!([
            {"Id": "abc", "Names": ["/db"], "State": "running"},
            {"Id": "def", "Names": [], "State": "running"},
            {"Id": "ghi", "Names": ["/old"], "State": "exited"},
            {"Id": "../x", "Names": ["/evil"], "State": "running"},
            {"Id": "jkl", "Names": ["/a b"], "State": "running"},
            42
        ]);
        let got: Vec<(String, String)> = running_from_list(&list).into_iter().map(|c| (c.id, c.name)).collect();
        let p = |a: &str, b: &str| (a.to_string(), b.to_string());
        assert_eq!(got, vec![p("abc", "db"), p("def", "def"), p("jkl", "jkl")]);
        assert!(running_from_list(&serde_json::json!({"x": 1})).is_empty());
    }

    #[test]
    fn a_start_below_the_disk_stop_level_is_refused_with_a_clear_error() {
        let dir = std::env::temp_dir().join(format!("cc-engine-lowdisk-{}", std::process::id()));
        fs::create_dir_all(EnginePaths::new(&dir).guest_dir()).unwrap();
        fs::write(EnginePaths::new(&dir).guest_agent(), b"").unwrap();
        let engine =
            Engine::with_free_source(EnginePaths::new(&dir), EngineConfig::default(), Arc::new(|| Ok(1 << 30)));
        let err = engine.ensure_running().unwrap_err();
        assert!(err.contains("will not build the VM image: only 1.0 GiB free on disk"), "{err}");
        let err = engine.ensure_running_low_disk().unwrap_err();
        assert!(err.contains("will not build the VM image"), "maintenance never provisions: {err}");
        let s = engine.status();
        assert_eq!(s.state, VmState::Failed);
        assert_eq!(s.disk_stop_free_bytes, 5 << 30);
        assert_eq!(s.disk_resume_free_bytes, 6 << 30);
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn start_without_guest_agent_fails_cleanly() {
        let dir = std::env::temp_dir().join(format!("cc-engine-noagent-{}", std::process::id()));
        let engine = Engine::new(EnginePaths::new(&dir), EngineConfig::default());
        let err = engine.ensure_running().unwrap_err();
        assert!(err.contains("guest agent missing"), "{err}");
        let s = engine.status();
        assert_eq!(s.state, VmState::Failed);
        assert!(s.last_error.is_some());
        let _ = fs::remove_dir_all(dir);
    }
}
