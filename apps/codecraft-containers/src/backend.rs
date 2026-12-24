//! All engine I/O, on worker threads. The UI calls the cheap, non-blocking methods here; results
//! come back as [`Msg`]s on a channel the UI drains every frame. Every message about an engine
//! carries the connection generation it was asked under, so answers from a previous endpoint are
//! dropped. Long-lived streams (events, stats, a log) are closed through their [`Watch`].

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};

use codecraft_containers::api::{ImageSummary, NetworkSummary, Prune, Sample, VolumeSummary};
use codecraft_containers::engine::{Home, Status};
use codecraft_containers::http::Closer;
use codecraft_containers::stream::Lines;
use codecraft_containers::{Client, ContainerSummary, DiskUsage, EngineInfo, Event};

/// Most stats streams open at once (one connection each).
pub const MAX_STATS_STREAMS: usize = 32;
/// A stats stream is kept this long after its row scrolled out of view (no churn while scrolling).
pub const STATS_LINGER: Duration = Duration::from_secs(3);
/// How often the CodeCraft engine's status is read (over its control socket; this never boots
/// the VM and does not count as a Docker connection for the idle stop).
pub const ENGINE_POLL: Duration = Duration::from_secs(5);
/// Samples a stats stream may queue without the UI taking them: past this the window is not
/// drawing (minimised, hidden) and the stream closes itself; it reopens when its row is drawn.
pub const STALE_SAMPLES: usize = 15;

/// Wakes the UI when a message arrives (`None` in tests that drive the backend directly).
#[derive(Clone, Default)]
pub struct Notify(pub Option<egui::Context>);

impl Notify {
    pub fn poke(&self) {
        if let Some(ctx) = &self.0 {
            ctx.request_repaint();
        }
    }

    pub fn poke_after(&self, d: Duration) {
        if let Some(ctx) = &self.0 {
            ctx.request_repaint_after(d);
        }
    }
}

/// A user action against the engine.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Op {
    /// `start`, `stop`, `restart`, `pause`, `unpause`, `kill`.
    Container { id: String, name: String, action: &'static str },
    RemoveContainer { id: String, name: String, force: bool, volumes: bool },
    RemoveImage { id: String, label: String, force: bool },
    RemoveVolume { name: String },
    RemoveNetwork { id: String, name: String },
    Prune(Prune),
    Engine(EngineOp),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EngineOp {
    Start,
    /// Stop the VM (the daemon stays; the next Docker connection boots it again).
    Stop,
    /// Stop the VM and the daemon.
    Shutdown,
    /// Restart the containers the disk guard stopped.
    DiskResume,
    /// Boot in maintenance mode below the disk guard's stop level.
    StartLowDisk,
}

impl Op {
    pub fn label(&self) -> String {
        match self {
            Op::Container { name, action, .. } => {
                let verb = match *action {
                    "start" => "Starting",
                    "stop" => "Stopping",
                    "restart" => "Restarting",
                    "pause" => "Pausing",
                    "unpause" => "Resuming",
                    "kill" => "Killing",
                    _ => "Updating",
                };
                format!("{verb} {name}")
            }
            Op::RemoveContainer { name, .. } => format!("Removing container {name}"),
            Op::RemoveImage { label, .. } => format!("Removing image {label}"),
            Op::RemoveVolume { name } => format!("Deleting volume {name}"),
            Op::RemoveNetwork { name, .. } => format!("Removing network {name}"),
            Op::Prune(p) => format!("Pruning {}", prune_noun(*p)),
            Op::Engine(EngineOp::Start) => "Starting the CodeCraft engine".into(),
            Op::Engine(EngineOp::Stop) => "Stopping the CodeCraft engine".into(),
            Op::Engine(EngineOp::Shutdown) => "Shutting the CodeCraft engine down".into(),
            Op::Engine(EngineOp::DiskResume) => "Resuming the containers the disk guard stopped".into(),
            Op::Engine(EngineOp::StartLowDisk) => "Starting the CodeCraft engine in maintenance mode".into(),
        }
    }
}

pub fn prune_noun(p: Prune) -> &'static str {
    match p {
        Prune::Containers => "stopped containers",
        Prune::Images => "dangling images",
        Prune::Volumes => "unused volumes",
        Prune::Networks => "unused networks",
        Prune::BuildCache => "the build cache",
    }
}

#[derive(Debug)]
pub enum Msg {
    /// Ping, version and info of the engine (`Err`: it does not answer).
    Info { generation: u64, result: Result<EngineInfo, String> },
    Containers { generation: u64, result: Result<Vec<ContainerSummary>, String> },
    Images { generation: u64, result: Result<Vec<ImageSummary>, String> },
    Volumes { generation: u64, result: Result<Vec<VolumeSummary>, String> },
    Networks { generation: u64, result: Result<Vec<NetworkSummary>, String> },
    Disk { generation: u64, result: Result<DiskUsage, String> },
    /// A refresh finished (all lists above were sent).
    Refreshed { generation: u64 },
    /// A stats stream ended by itself (the container stopped, the engine went away).
    StatsEnded { generation: u64, id: String },
    /// An engine event (the stream is up when the first arrives or `EventsUp` says so).
    Event { generation: u64, event: Event, at: std::time::SystemTime },
    EventsUp { generation: u64 },
    EventsEnded { generation: u64, error: Option<String> },
    LogEnded { view: u64, error: Option<String> },
    OpDone { label: String, result: Result<String, String> },
    /// The CodeCraft engine's status changed (or an engine op answered).
    Engine(Status),
    Migrate(crate::migrate::Event),
    MigrateExited { code: Option<i32>, stderr: String },
}

/// Stops a stream thread: the flag is checked after connecting, the closer unblocks a read.
#[derive(Clone, Default)]
pub struct Watch {
    stop: Arc<AtomicBool>,
    closer: Arc<Mutex<Option<Closer>>>,
}

impl Watch {
    pub fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(c) = self.closer.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            c.close();
        }
    }

    /// Close the connection without marking the watch stopped (the end is still reported).
    fn close_stream(&self) {
        if let Some(c) = self.closer.lock().unwrap_or_else(PoisonError::into_inner).as_ref() {
            c.close();
        }
    }

    fn stopped(&self) -> bool {
        self.stop.load(Ordering::SeqCst)
    }

    /// Keep the stream's closer; false (and closed) when the watch was stopped meanwhile.
    fn attach(&self, closer: Closer) -> bool {
        let mut slot = self.closer.lock().unwrap_or_else(PoisonError::into_inner);
        if self.stopped() {
            closer.close();
            return false;
        }
        *slot = Some(closer);
        true
    }
}

/// Lines of the open log, bounded: a flood while the UI is not drawing cannot grow memory.
#[derive(Default)]
pub struct LogSink {
    lines: Mutex<std::collections::VecDeque<(bool, String)>>,
    dropped: std::sync::atomic::AtomicU64,
}

impl LogSink {
    fn push(&self, stderr: bool, line: String) {
        let mut q = self.lines.lock().unwrap_or_else(PoisonError::into_inner);
        if q.len() >= crate::logs::MAX_LINES {
            q.pop_front();
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
        q.push_back((stderr, line));
    }
}

/// Stats samples by container id, at most [`STALE_SAMPLES`] queued per stream.
type StatsSink = Arc<Mutex<HashMap<String, std::collections::VecDeque<(Sample, Instant)>>>>;

pub struct Backend {
    tx: Sender<Msg>,
    rx: Receiver<Msg>,
    pub notify: Notify,
    client: Option<Client>,
    generation: u64,
    refreshing: bool,
    refresh_again: bool,
    disk_pending: bool,
    events: Option<Watch>,
    stats: HashMap<String, (Watch, Instant)>,
    log: Option<(u64, Watch, Arc<LogSink>)>,
    next_log: u64,
    samples: StatsSink,
    poller: Option<Watch>,
    pub home: Option<Home>,
    migration: Option<crate::migrate::Runner>,
}

impl Backend {
    pub fn new(notify: Notify, home: Option<Home>) -> Self {
        let (tx, rx) = unbounded();
        Self {
            tx,
            rx,
            notify,
            client: None,
            generation: 0,
            refreshing: false,
            refresh_again: false,
            disk_pending: false,
            events: None,
            stats: HashMap::new(),
            log: None,
            next_log: 1,
            samples: StatsSink::default(),
            poller: None,
            home,
            migration: None,
        }
    }

    pub fn generation(&self) -> u64 {
        self.generation
    }

    pub fn client(&self) -> Option<&Client> {
        self.client.as_ref()
    }

    /// Messages that arrived (never blocks).
    pub fn drain(&mut self) -> Vec<Msg> {
        let msgs: Vec<Msg> = self.rx.try_iter().take(10_000).collect();
        for m in &msgs {
            if let Msg::Refreshed { generation } = m
                && *generation == self.generation
            {
                self.refreshing = false;
                if std::mem::take(&mut self.refresh_again) {
                    self.refresh();
                }
            }
            if let Msg::Disk { generation, .. } = m
                && *generation == self.generation
            {
                self.disk_pending = false;
            }
        }
        msgs
    }

    fn spawn(&self, job: impl FnOnce(&Sender<Msg>) + Send + 'static) {
        let tx = self.tx.clone();
        let notify = self.notify.clone();
        let spawned = std::thread::Builder::new().name("containers-worker".into()).spawn(move || {
            job(&tx);
            notify.poke();
        });
        if let Err(e) = spawned {
            let _ = self.tx.send(Msg::OpDone { label: "Background work".into(), result: Err(e.to_string()) });
        }
    }

    /// Switch to another engine socket (`None`: none); closes every stream of the previous one.
    pub fn connect(&mut self, socket: Option<PathBuf>) {
        self.disconnect();
        self.generation = self.generation.wrapping_add(1);
        self.client = socket.map(Client::new);
        self.refreshing = false;
        self.refresh_again = false;
        self.disk_pending = false;
    }

    /// Close every Docker connection (engine stopped, window minimised, endpoint switch).
    pub fn disconnect(&mut self) {
        self.stop_events();
        self.want_stats(&HashSet::new(), Instant::now() + STATS_LINGER + STATS_LINGER);
        self.close_log();
    }

    /// Reload the lists (coalesced: one refresh at a time, one more queued).
    pub fn refresh(&mut self) {
        let Some(client) = self.client.clone() else { return };
        if self.refreshing {
            self.refresh_again = true;
            return;
        }
        self.refreshing = true;
        let generation = self.generation;
        self.spawn(move |tx| {
            let info = client.ping().and_then(|()| client.info()).map_err(|e| e.to_string());
            let up = info.is_ok();
            let _ = tx.send(Msg::Info { generation, result: info });
            if up {
                let _ = tx.send(Msg::Containers { generation, result: client.containers(true).map_err(|e| e.to_string()) });
                let _ = tx.send(Msg::Images { generation, result: client.images().map_err(|e| e.to_string()) });
                let _ = tx.send(Msg::Volumes { generation, result: client.volumes().map_err(|e| e.to_string()) });
                let _ = tx.send(Msg::Networks { generation, result: client.networks().map_err(|e| e.to_string()) });
            }
            let _ = tx.send(Msg::Refreshed { generation });
        });
    }

    pub fn refreshing(&self) -> bool {
        self.refreshing
    }

    /// `/system/df` (sizes of volumes and images; slow on big volumes, so only on demand).
    pub fn disk_usage(&mut self) {
        let Some(client) = self.client.clone() else { return };
        if self.disk_pending {
            return;
        }
        self.disk_pending = true;
        let generation = self.generation;
        self.spawn(move |tx| {
            let mut c = client;
            c.timeout = Duration::from_secs(300);
            let _ = tx.send(Msg::Disk { generation, result: c.disk_usage().map_err(|e| e.to_string()) });
        });
    }

    // ------------------------------------------------------------ events

    pub fn events_running(&self) -> bool {
        self.events.is_some()
    }

    /// Follow engine events (one connection) until stopped or the engine goes away.
    pub fn watch_events(&mut self) {
        if self.events.is_some() {
            return;
        }
        let Some(client) = self.client.clone() else { return };
        let watch = Watch::default();
        self.events = Some(watch.clone());
        let generation = self.generation;
        let notify = self.notify.clone();
        self.spawn(move |tx| {
            let error = match client.events() {
                Err(e) => Some(e.to_string()),
                Ok(mut stream) => {
                    if !watch.attach(stream.closer) {
                        return;
                    }
                    let _ = tx.send(Msg::EventsUp { generation });
                    notify.poke();
                    let mut lines = Lines::default();
                    loop {
                        match stream.demux.next_frame() {
                            Ok(Some(frame)) => {
                                for line in lines.push(&frame.data) {
                                    let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                                    let event = Event::parse(&v);
                                    let at = v
                                        .get("time")
                                        .and_then(serde_json::Value::as_u64)
                                        .map(|t| std::time::UNIX_EPOCH + Duration::from_secs(t))
                                        .unwrap_or_else(std::time::SystemTime::now);
                                    let _ = tx.send(Msg::Event { generation, event, at });
                                    notify.poke();
                                }
                            }
                            Ok(None) => break None,
                            Err(e) => break Some(e.to_string()),
                        }
                    }
                }
            };
            if !watch.stopped() {
                let _ = tx.send(Msg::EventsEnded { generation, error });
            }
        });
    }

    /// The events stream ended (the UI calls this on `EventsEnded` before retrying).
    pub fn events_ended(&mut self) {
        self.events = None;
    }

    pub fn stop_events(&mut self) {
        if let Some(w) = self.events.take() {
            w.stop();
        }
    }

    // ------------------------------------------------------------ stats

    /// Ids with a stats stream open.
    pub fn stats_streams(&self) -> usize {
        self.stats.len()
    }

    /// A stream ended by itself: forget it, so it is opened again if still wanted.
    pub fn stats_ended(&mut self, id: &str) {
        self.stats.remove(id);
    }

    pub fn streaming(&self, id: &str) -> bool {
        self.stats.contains_key(id)
    }

    /// Stream stats for `ids` (the running containers on screen, at most
    /// [`MAX_STATS_STREAMS`]); streams of other containers close after [`STATS_LINGER`].
    pub fn want_stats(&mut self, ids: &HashSet<String>, now: Instant) {
        for id in ids {
            if let Some((_, seen)) = self.stats.get_mut(id) {
                *seen = now;
            }
        }
        self.stats.retain(|id, (w, seen)| {
            let keep = ids.contains(id) || now.saturating_duration_since(*seen) < STATS_LINGER;
            if !keep {
                w.stop();
            }
            keep
        });
        let Some(client) = self.client.clone() else { return };
        let mut new: Vec<&String> = ids.iter().filter(|id| !self.stats.contains_key(*id)).collect();
        new.sort();
        for id in new {
            if self.stats.len() >= MAX_STATS_STREAMS {
                break;
            }
            let watch = Watch::default();
            self.stats.insert(id.clone(), (watch.clone(), now));
            let (client, id, generation, tx) = (client.clone(), id.clone(), self.generation, self.tx.clone());
            let sink = Arc::clone(&self.samples);
            let _ = std::thread::Builder::new().name("containers-stats".into()).spawn(move || {
                let ended = |tx: &Sender<Msg>| {
                    if !watch.stopped() {
                        let _ = tx.send(Msg::StatsEnded { generation, id: id.clone() });
                    }
                };
                let Ok(mut stream) = client.stats_stream(&id) else {
                    ended(&tx);
                    return;
                };
                if !watch.attach(stream.closer) {
                    return;
                }
                let mut lines = Lines::default();
                'read: while let Ok(Some(frame)) = stream.demux.next_frame() {
                    for line in lines.push(&frame.data) {
                        let Ok(v) = serde_json::from_str::<serde_json::Value>(&line) else { continue };
                        // No repaint per sample: the UI redraws live numbers once a second.
                        let sample = Sample::parse(&v);
                        let mut all = sink.lock().unwrap_or_else(PoisonError::into_inner);
                        let q = all.entry(id.clone()).or_default();
                        if q.len() >= STALE_SAMPLES {
                            // Nobody is drawing: stop instead of queueing.
                            drop(all);
                            watch.close_stream();
                            break 'read;
                        }
                        q.push_back((sample, Instant::now()));
                    }
                    if watch.stopped() {
                        break;
                    }
                }
                ended(&tx);
            });
        }
    }

    /// Samples that arrived since the last call, oldest first per container.
    pub fn take_samples(&self) -> Vec<(String, Sample, Instant)> {
        let mut all = self.samples.lock().unwrap_or_else(PoisonError::into_inner);
        let mut out = Vec::new();
        for (id, q) in all.iter_mut() {
            out.extend(q.drain(..).map(|(s, at)| (id.clone(), s, at)));
        }
        all.retain(|id, _| self.stats.contains_key(id));
        out
    }

    // ------------------------------------------------------------ logs

    /// Follow a container's log; returns the view id. Lines are taken with [`Backend::take_log`].
    pub fn open_log(&mut self, id: &str) -> Option<u64> {
        self.close_log();
        let client = self.client.clone()?;
        let view = self.next_log;
        self.next_log += 1;
        let watch = Watch::default();
        let sink = Arc::new(LogSink::default());
        self.log = Some((view, watch.clone(), Arc::clone(&sink)));
        let id = id.to_string();
        let tx = self.tx.clone();
        let notify = self.notify.clone();
        let spawned = std::thread::Builder::new().name("containers-log".into()).spawn(move || {
            let error = match client.logs(&id, crate::logs::TAIL, true) {
                Err(e) => Some(e.to_string()),
                Ok(mut stream) => {
                    if !watch.attach(stream.closer) {
                        return;
                    }
                    let (mut out, mut err) = (Lines::default(), Lines::default());
                    let result = loop {
                        match stream.demux.next_frame() {
                            Ok(Some(f)) => {
                                let stderr = f.stream == 2;
                                let split = if stderr { &mut err } else { &mut out };
                                for l in split.push(&f.data) {
                                    sink.push(stderr, l);
                                }
                                // Repaints coalesce: a flood redraws ~20 times a second at most.
                                notify.poke_after(Duration::from_millis(50));
                            }
                            Ok(None) => break None,
                            Err(e) => break Some(e.to_string()),
                        }
                    };
                    if let Some(l) = out.finish() {
                        sink.push(false, l);
                    }
                    if let Some(l) = err.finish() {
                        sink.push(true, l);
                    }
                    if watch.stopped() { None } else { result }
                }
            };
            let _ = tx.send(Msg::LogEnded { view, error });
            notify.poke();
        });
        if spawned.is_err() {
            self.log = None;
            return None;
        }
        Some(view)
    }

    /// New lines of the open log `view` and how many were dropped before the UI took them.
    pub fn take_log(&self, view: u64) -> (Vec<(bool, String)>, u64) {
        match &self.log {
            Some((v, _, sink)) if *v == view => {
                let lines = sink.lines.lock().unwrap_or_else(PoisonError::into_inner).drain(..).collect();
                (lines, sink.dropped.swap(0, Ordering::Relaxed))
            }
            _ => (Vec::new(), 0),
        }
    }

    pub fn close_log(&mut self) {
        if let Some((_, w, _)) = self.log.take() {
            w.stop();
        }
    }

    // ------------------------------------------------------------ actions

    /// Run an action; its outcome arrives as [`Msg::OpDone`] (engine ops also send the status).
    pub fn run(&self, op: Op) {
        let label = op.label();
        let client = self.client.clone();
        let home = self.home.clone();
        self.spawn(move |tx| {
            let result = execute(&op, client.as_ref(), home.as_ref(), tx);
            let _ = tx.send(Msg::OpDone { label, result });
        });
    }

    // ------------------------------------------------------------ the CodeCraft engine

    /// Read the CodeCraft engine's status every [`ENGINE_POLL`] (and now); a message only when it
    /// changed.
    pub fn poll_engine(&mut self) {
        if self.poller.is_some() {
            return;
        }
        let Some(home) = self.home.clone() else { return };
        let watch = Watch::default();
        self.poller = Some(watch.clone());
        let (tx, notify) = (self.tx.clone(), self.notify.clone());
        let _ = std::thread::Builder::new().name("containers-engine".into()).spawn(move || {
            let mut last: Option<Status> = None;
            while !watch.stopped() {
                let status = home.status().unwrap_or_else(|e| Status { last_error: Some(e.to_string()), ..Status::down() });
                if last.as_ref() != Some(&status) {
                    last = Some(status.clone());
                    if tx.send(Msg::Engine(status)).is_err() {
                        break;
                    }
                    notify.poke();
                }
                // Sleep in short steps so a stop is quick.
                let until = Instant::now() + ENGINE_POLL;
                while Instant::now() < until && !watch.stopped() {
                    std::thread::sleep(Duration::from_millis(100));
                }
            }
        });
    }

    /// Read the engine's status once now (after an action).
    pub fn engine_status_now(&self) {
        let Some(home) = self.home.clone() else { return };
        self.spawn(move |tx| {
            if let Ok(s) = home.status() {
                let _ = tx.send(Msg::Engine(s));
            }
        });
    }

    // ------------------------------------------------------------ migration

    pub fn migrating(&self) -> bool {
        self.migration.is_some()
    }

    /// Run `ccengine` with `args` (a migration step); events arrive as [`Msg::Migrate`].
    pub fn migrate(&mut self, args: Vec<String>) -> Result<(), String> {
        if self.migration.is_some() {
            return Err("a migration step is already running".into());
        }
        let home = self.home.clone().ok_or("no CodeCraft engine home")?;
        if !home.installed() {
            return Err(format!("the CodeCraft engine is not installed ({})", home.ccengine().display()));
        }
        let (tx, tx2, n1, n2) = (self.tx.clone(), self.tx.clone(), self.notify.clone(), self.notify.clone());
        let runner = crate::migrate::Runner::start(
            &home.ccengine(),
            &args,
            &home.root,
            move |e| {
                let _ = tx.send(Msg::Migrate(e));
                n1.poke();
            },
            move |code, stderr| {
                let _ = tx2.send(Msg::MigrateExited { code, stderr });
                n2.poke();
            },
        )?;
        self.migration = Some(runner);
        Ok(())
    }

    /// The step exited (the UI calls this on [`Msg::MigrateExited`]).
    pub fn migration_exited(&mut self) {
        self.migration = None;
    }

    pub fn cancel_migration(&self) {
        if let Some(r) = &self.migration {
            r.kill();
        }
    }

    /// Stop every thread's connection (on exit).
    pub fn shutdown(&mut self) {
        self.disconnect();
        if let Some(p) = self.poller.take() {
            p.stop();
        }
        self.cancel_migration();
    }
}

impl Drop for Backend {
    fn drop(&mut self) {
        self.shutdown();
    }
}

fn execute(op: &Op, client: Option<&Client>, home: Option<&Home>, tx: &Sender<Msg>) -> Result<String, String> {
    let need_client = || client.ok_or_else(|| "no engine connected".to_string());
    let need_home = || home.ok_or_else(|| "the CodeCraft engine has no home directory".to_string());
    let e = |e: codecraft_containers::Error| e.to_string();
    match op {
        Op::Container { id, action, .. } => need_client()?.container_action(id, action).map(|()| "done".into()).map_err(e),
        Op::RemoveContainer { id, force, volumes, .. } => {
            need_client()?.remove_container(id, *force, *volumes).map(|()| "removed".into()).map_err(e)
        }
        Op::RemoveImage { id, force, .. } => need_client()?.remove_image(id, *force).map(|()| "removed".into()).map_err(e),
        Op::RemoveVolume { name } => need_client()?.remove_volume(name).map(|()| "deleted".into()).map_err(e),
        Op::RemoveNetwork { id, .. } => need_client()?.remove_network(id).map(|()| "removed".into()).map_err(e),
        Op::Prune(p) => {
            need_client()?.prune(*p).map(|n| format!("reclaimed {}", crate::model::bytes(n))).map_err(e)
        }
        Op::Engine(op) => {
            let home = need_home()?;
            let status = match op {
                EngineOp::Start => home.start(),
                EngineOp::Stop => home.stop(),
                EngineOp::Shutdown => home.shutdown(),
                EngineOp::DiskResume => home.disk_resume(),
                EngineOp::StartLowDisk => home.start_low_disk(),
            }
            .map_err(e)?;
            let state = status.state.clone();
            let _ = tx.send(Msg::Engine(status));
            Ok(state)
        }
    }
}

/// Wait for a helper process on a thread (no zombie, no blocking).
#[cfg(unix)]
fn reap(mut child: std::process::Child) {
    std::thread::spawn(move || {
        let _ = child.wait();
    });
}

/// Open a terminal running `command` (macOS: Terminal; Linux: the default terminal emulator).
pub fn open_terminal(command: &str) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let escaped = command.replace('\\', "\\\\").replace('"', "\\\"");
        std::process::Command::new("osascript")
            .args(["-e", &format!("tell application \"Terminal\" to do script \"{escaped}\""), "-e", "tell application \"Terminal\" to activate"])
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .map(reap)
            .map_err(|e| format!("osascript: {e}"))
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        std::process::Command::new("x-terminal-emulator")
            .args(["-e", "sh", "-c", command])
            .stdin(std::process::Stdio::null())
            .spawn()
            .map(reap)
            .map_err(|e| format!("x-terminal-emulator: {e}"))
    }
    #[cfg(not(unix))]
    {
        let _ = command;
        Err("opening a terminal is not supported here; copy the command instead".into())
    }
}
