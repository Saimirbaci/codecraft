//! Docker: connections, containers, images, volumes, networks and Compose projects (M11 track D).
//!
//! When the selected connection is a local engine socket (OrbStack, Docker Desktop, Colima,
//! Podman, the CodeCraft engine), lists, container actions, inspect, logs, engine events and
//! live stats go over the Docker Engine API ([`api`], `codecraft-containers`): no `docker`
//! process per call, and the panel works without the CLI installed. Compose, remote
//! connections and everything else use the `docker` program: lists use
//! `--format '{{json .}}'` (one JSON object per line) and are parsed by the pure `parse_*`
//! functions; every call runs on a worker thread and reports through a channel drained by
//! [`pump`]. Container logs follow `docker logs -f` in a child process that is killed when the
//! log view closes or the session shuts down. [`DockerState::program`] is the test seam: tests
//! point it at a fake `docker` script.

pub mod api;
pub mod devcontainer;
pub mod run;

use std::collections::{HashMap, VecDeque};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use crossbeam_channel::{Receiver, Sender, unbounded};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

use codecraft_cargo::{RunEvent, RunHandle};
use codecraft_containers::bundle::{Bundle as EngineBundle, State as BundleState};
use codecraft_containers::engine::{Home as EngineHome, Status as EngineStatus};
use codecraft_containers::http::Closer;
use codecraft_containers::{Client, Endpoint, EngineInfo, Sample, Stats};
use codecraft_workspace::NotificationLevel;

use crate::Session;
use crate::services::ServicesSection;

/// Most items read from one list command.
const MAX_ITEMS: usize = 5_000;
/// Most bytes read from one command's stdout or stderr.
const MAX_OUTPUT: u64 = 16 * 1024 * 1024;
/// Lines kept per log view.
pub const MAX_LOG_LINES: usize = 20_000;
/// Log views open at once.
const MAX_LOG_VIEWS: usize = 20;
/// Lines kept in the operations output.
const MAX_OUTPUT_LINES: usize = 500;
/// Automatic refresh interval while the Docker section is visible.
pub const REFRESH_EVERY: Duration = Duration::from_secs(10);
/// Refresh interval while engine events report changes (a safety net only).
pub const REFRESH_WITH_EVENTS: Duration = Duration::from_secs(60);
/// Wait after an engine event before reloading (events come in bursts).
const EVENT_SETTLE: Duration = Duration::from_millis(300);
/// Live stats interval while the Docker section is visible.
pub const STATS_EVERY: Duration = Duration::from_secs(2);
/// Timeout of list and inspect calls.
const LIST_TIMEOUT: Duration = Duration::from_secs(60);
/// Timeout of start/stop/remove/prune/compose calls.
const OP_TIMEOUT: Duration = Duration::from_secs(10 * 60);
/// How long the output of a finished `docker` call may take to close.
const OUTPUT_GRACE: Duration = Duration::from_secs(2);
/// Timeout of `docker pull`.
const PULL_TIMEOUT: Duration = Duration::from_secs(60 * 60);
/// How often the CodeCraft engine's status is read while the Docker section is visible.
pub const ENGINE_STATUS_EVERY: Duration = Duration::from_secs(5);

// ---------------------------------------------------------------- model

/// A `docker context` (a connection to a daemon).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DockerContext {
    pub name: String,
    pub description: String,
    pub endpoint: String,
    pub current: bool,
    pub error: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Container {
    pub id: String,
    pub name: String,
    pub image: String,
    pub command: String,
    /// `running`, `exited`, `paused`, `created`, `restarting`, `dead`.
    pub state: String,
    /// Human status ("Up 3 days", "Exited (0) 2 hours ago").
    pub status: String,
    pub ports: String,
    pub created: String,
    pub labels: Vec<(String, String)>,
}

impl Container {
    pub fn label(&self, key: &str) -> Option<&str> {
        self.labels.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    pub fn compose_project(&self) -> Option<&str> {
        self.label("com.docker.compose.project").filter(|p| !p.is_empty())
    }

    pub fn compose_service(&self) -> Option<&str> {
        self.label("com.docker.compose.service").filter(|p| !p.is_empty())
    }

    pub fn is_running(&self) -> bool {
        self.state == "running" || self.state == "restarting"
    }

    pub fn is_paused(&self) -> bool {
        self.state == "paused"
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Image {
    pub id: String,
    pub repository: String,
    pub tag: String,
    pub size: String,
    pub created: String,
}

impl Image {
    /// `repo:tag`, `repo`, or the id for an untagged image.
    pub fn reference(&self) -> String {
        match (self.repository.as_str(), self.tag.as_str()) {
            ("" | "<none>", _) => self.id.clone(),
            (r, "" | "<none>") => r.to_string(),
            (r, t) => format!("{r}:{t}"),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Volume {
    pub name: String,
    pub driver: String,
    pub mountpoint: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Network {
    pub id: String,
    pub name: String,
    pub driver: String,
    pub scope: String,
}

/// Containers grouped by their `com.docker.compose.project` label.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ComposeProject {
    pub name: String,
    /// `com.docker.compose.project.working_dir`.
    pub working_dir: String,
    /// `com.docker.compose.project.config_files`.
    pub config_files: Vec<String>,
    /// Container ids, in list order.
    pub containers: Vec<String>,
    pub running: usize,
}

/// One refresh of the selected connection.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Snapshot {
    pub containers: Vec<Container>,
    pub images: Vec<Image>,
    pub volumes: Vec<Volume>,
    pub networks: Vec<Network>,
}

impl Snapshot {
    pub fn compose_projects(&self) -> Vec<ComposeProject> {
        compose_projects(&self.containers)
    }

    pub fn container(&self, id: &str) -> Option<&Container> {
        self.containers.iter().find(|c| c.id == id || c.name == id)
    }
}

/// What a prune removes.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum PruneKind {
    System,
    Containers,
    Images,
    Volumes,
    Networks,
}

impl PruneKind {
    pub const ALL: [PruneKind; 5] = [Self::System, Self::Containers, Self::Images, Self::Volumes, Self::Networks];

    pub fn parse(s: &str) -> Option<Self> {
        Some(match s {
            "system" => Self::System,
            "containers" => Self::Containers,
            "images" => Self::Images,
            "volumes" => Self::Volumes,
            "networks" => Self::Networks,
            _ => return None,
        })
    }

    pub fn key(self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Containers => "containers",
            Self::Images => "images",
            Self::Volumes => "volumes",
            Self::Networks => "networks",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::System => "System (stopped containers, unused networks, dangling images, build cache)",
            Self::Containers => "Stopped Containers",
            Self::Images => "Dangling Images",
            Self::Volumes => "Unused Volumes",
            Self::Networks => "Unused Networks",
        }
    }

    /// The `docker` arguments (`-f`: the confirmation happens in CodeCraft).
    pub fn args(self) -> Vec<String> {
        let a: &[&str] = match self {
            Self::System => &["system", "prune", "-f"],
            Self::Containers => &["container", "prune", "-f"],
            Self::Images => &["image", "prune", "-f"],
            Self::Volumes => &["volume", "prune", "-f"],
            Self::Networks => &["network", "prune", "-f"],
        };
        a.iter().map(|s| (*s).to_string()).collect()
    }
}

/// A destructive action waiting for confirmation (`docker.prune` without `confirm: true`).
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Confirm {
    pub prune: PruneKind,
    pub message: String,
}

/// A container's streamed log (`docker logs -f`).
#[derive(Debug)]
pub struct LogView {
    pub id: u64,
    pub container: String,
    pub title: String,
    pub lines: VecDeque<String>,
    pub running: bool,
    handle: Option<RunHandle>,
    /// The API log stream (instead of a `docker logs -f` process).
    closer: Option<Closer>,
    events: Option<Receiver<RunEvent>>,
}

impl LogView {
    fn stop(&mut self) {
        if let Some(h) = self.handle.take()
            && let Err(e) = h.kill()
        {
            log::warn!("docker logs: {e}");
        }
        if let Some(c) = self.closer.take() {
            c.close();
        }
        self.events = None;
        self.running = false;
    }
}

/// `docker inspect` output, pretty-printed.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Inspect {
    pub title: String,
    pub json: String,
}

/// Registries from the Docker CLI config (`~/.docker/config.json`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct RegistryStatus {
    /// Registries with stored credentials (`auths`) or a credential helper (`credHelpers`).
    pub registries: Vec<String>,
    /// The credential store (`credsStore`), e.g. `osxkeychain`, `desktop`.
    pub creds_store: Option<String>,
    pub config_path: String,
}

enum Msg {
    Contexts(Result<Vec<DockerContext>, String>),
    Snapshot {
        generation: u64,
        result: Result<Snapshot, String>,
    },
    DevContainers(Result<Vec<Container>, String>),
    Op {
        label: String,
        result: Result<String, String>,
        refresh: bool,
    },
    Inspect {
        title: String,
        result: Result<String, String>,
    },
    /// `connection`: [`DockerState::connection_gen`] when the work started.
    Info {
        connection: u64,
        result: Result<EngineInfo, String>,
    },
    Stats {
        connection: u64,
        samples: Vec<(String, Sample)>,
    },
    /// The CodeCraft engine's status after `action` (`None` = a status poll).
    /// `epoch`: [`LocalEngine`]'s start/stop count when the work began; a status poll from before
    /// a start or stop is stale and dropped.
    Local {
        action: Option<LocalAction>,
        epoch: u64,
        result: Result<EngineStatus, String>,
    },
}

/// What was asked of the CodeCraft engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum LocalAction {
    Start,
    Stop,
    /// Install or update the engine from the one bundled with the app.
    Install,
    /// Shut down and start again (to run updated engine files).
    Restart,
}

impl LocalAction {
    pub fn label(self) -> &'static str {
        match self {
            Self::Start => "Starting the CodeCraft engine",
            Self::Stop => "Stopping the CodeCraft engine",
            Self::Install => "Installing the CodeCraft engine",
            Self::Restart => "Restarting the CodeCraft engine",
        }
    }
}

/// The CodeCraft container engine on this machine (`vm/`; `docs/engine-design.md` §5).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize)]
pub struct LocalEngine {
    /// Its home (`~/.codecraft/engine`, or `$CODECRAFT_ENGINE_HOME`); `None` without a home dir.
    #[serde(skip)]
    pub home: Option<EngineHome>,
    /// The last status read (`None` until read).
    pub status: Option<EngineStatus>,
    /// A start or stop in flight.
    pub action: Option<LocalAction>,
    /// Why the last start or stop failed.
    pub error: Option<String>,
    #[serde(skip)]
    polling: bool,
    #[serde(skip)]
    last_poll: Option<Instant>,
    /// Bumped by every start and stop.
    #[serde(skip)]
    epoch: u64,
    /// The engine shipped inside this app (`Contents/Resources/engine`), if any.
    #[serde(skip)]
    pub bundle: Option<EngineBundle>,
    /// How the installed engine compares with the bundled one (`None`: no bundle).
    pub bundle_state: Option<BundleState>,
    /// The engine files were updated while it ran: it uses them after a restart.
    pub restart_needed: bool,
}

impl LocalEngine {
    pub fn installed(&self) -> bool {
        self.home.as_ref().is_some_and(EngineHome::installed)
    }

    pub fn running(&self) -> bool {
        self.status.as_ref().is_some_and(EngineStatus::running)
    }

    /// The engine bundled with the app whose executable is `exe`.
    pub fn with_bundle_of(mut self, exe: Option<&Path>) -> Self {
        self.bundle = exe.and_then(EngineBundle::for_executable);
        self.refresh_bundle_state();
        self
    }

    pub fn refresh_bundle_state(&mut self) {
        self.bundle_state = match (&self.bundle, &self.home) {
            (Some(b), Some(h)) => Some(b.state(h)),
            _ => None,
        };
    }

    /// Install/Update Engine applies: a bundle that differs from what is installed.
    pub fn can_install(&self) -> bool {
        matches!(self.bundle_state, Some(BundleState::NotInstalled | BundleState::UpdateAvailable | BundleState::Unknown))
    }
}

#[derive(Debug)]
pub struct DockerState {
    /// The `docker` program (a name looked up on `PATH`, or a path). Tests point it at a fake.
    pub program: String,
    /// The Dev Containers CLI (`devcontainer`, a name or a path); used when it exists.
    pub devcontainer_program: String,
    /// The Docker CLI config directory (default: `$DOCKER_CONFIG`, else `~/.docker`).
    pub config_dir: Option<PathBuf>,
    /// Connections from `docker context ls`.
    pub contexts: Vec<DockerContext>,
    pub contexts_loaded: bool,
    /// The selected connection (a context name); `None` = the CLI's current context.
    pub connection: Option<String>,
    pub data: Snapshot,
    /// A refresh finished at least once.
    pub loaded: bool,
    pub loading: bool,
    /// Why the last refresh failed (daemon not running, `docker` missing…).
    pub error: Option<String>,
    /// Containers created for Dev Containers (`devcontainer.local_folder` label).
    pub dev_containers: Vec<Container>,
    pub logs: Vec<LogView>,
    /// The log view shown in the Services tool window.
    pub active_log: Option<u64>,
    pub inspect: Option<Inspect>,
    pub confirm: Option<Confirm>,
    /// Labels of operations in flight ("Stopping web").
    pub operations: Vec<String>,
    /// Output of finished operations, newest last.
    pub output: VecDeque<String>,
    pub registry: Option<RegistryStatus>,
    /// How to reach the engine's API (default: discover sockets).
    pub api: api::ApiMode,
    /// Engines found on this machine (sockets), the preferred first.
    pub endpoints: Vec<Endpoint>,
    /// The selected engine's version and resources (API connections only).
    pub engine: Option<EngineInfo>,
    /// Live CPU/memory of running containers by short id (API connections, while visible).
    pub stats: HashMap<String, Stats>,
    samples: HashMap<String, Sample>,
    stats_pending: bool,
    last_stats: Option<Instant>,
    /// The engine-events watcher and its change signal.
    watcher: Option<(Closer, Receiver<()>)>,
    /// Sample stats until then even while the Docker section is hidden.
    stats_wanted: Option<Instant>,
    /// An engine event arrived at this time and the lists are not reloaded yet.
    dirty: Option<Instant>,
    endpoints_loaded: bool,
    /// Bumped when the connection changes (drops answers about the previous engine).
    connection_gen: u64,
    /// The CodeCraft engine: start, stop, status.
    pub local: LocalEngine,
    /// The Code Craft Containers monitor (`codecraft-containers`); `None` = found next to the app.
    /// Tests point it at a fake.
    pub monitor_program: Option<PathBuf>,
    /// Connections added from discovered sockets that have no Docker context (the CodeCraft
    /// engine); reached with `docker --host`.
    added_contexts: Vec<String>,
    last_refresh: Option<Instant>,
    generation: u64,
    pending: usize,
    channel: Option<(Sender<Msg>, Receiver<Msg>)>,
    next_log: u64,
}

impl Default for DockerState {
    fn default() -> Self {
        Self {
            program: "docker".into(),
            devcontainer_program: "devcontainer".into(),
            config_dir: None,
            contexts: Vec::new(),
            contexts_loaded: false,
            connection: None,
            data: Snapshot::default(),
            loaded: false,
            loading: false,
            error: None,
            dev_containers: Vec::new(),
            logs: Vec::new(),
            active_log: None,
            inspect: None,
            confirm: None,
            operations: Vec::new(),
            output: VecDeque::new(),
            registry: None,
            api: api::ApiMode::Auto,
            endpoints: Vec::new(),
            engine: None,
            stats: HashMap::new(),
            samples: HashMap::new(),
            stats_pending: false,
            last_stats: None,
            watcher: None,
            stats_wanted: None,
            dirty: None,
            endpoints_loaded: false,
            connection_gen: 0,
            local: LocalEngine { home: EngineHome::current(), ..LocalEngine::default() }
                .with_bundle_of(std::env::current_exe().ok().as_deref()),
            monitor_program: None,
            added_contexts: Vec::new(),
            last_refresh: None,
            generation: 0,
            pending: 0,
            channel: None,
            next_log: 1,
        }
    }
}

impl DockerState {
    /// Whether background work is in flight.
    pub fn busy(&self) -> bool {
        self.pending > 0
            || self.logs.iter().any(|l| l.running)
            || self.dirty.is_some()
            || self.stats_wanted.is_some_and(|t| Instant::now() < t)
            || self.local.action.is_some()
    }

    /// The `docker` program, resolved on `PATH` and the usual tool directories.
    pub fn program_path(&self) -> PathBuf {
        resolve_program(&self.program)
    }

    /// The `devcontainer` CLI when it is installed.
    pub fn devcontainer_cli(&self) -> Option<PathBuf> {
        Some(resolve_program(&self.devcontainer_program)).filter(|p| p.is_file())
    }

    /// `--context <name>` for the selected connection (`--host unix://…` for an engine found
    /// by its socket only, such as the CodeCraft engine).
    pub fn base_args(&self) -> Vec<String> {
        match &self.connection {
            Some(c) => match self.endpoints.iter().find(|e| e.name == *c && !e.context) {
                Some(e) => vec!["--host".into(), format!("unix://{}", e.socket.display())],
                None => vec!["--context".into(), c.clone()],
            },
            None => Vec::new(),
        }
    }

    /// Whether the panel may use engine sockets (not with a fake `docker` program in tests).
    fn api_enabled(&self) -> bool {
        match self.api {
            api::ApiMode::Off => false,
            api::ApiMode::Auto => self.program == "docker",
            api::ApiMode::Socket(_) => true,
        }
    }

    /// The CodeCraft engine's Docker socket (as it reported it, else the default path).
    fn engine_socket(&self) -> Option<PathBuf> {
        self.local
            .status
            .as_ref()
            .and_then(EngineStatus::socket)
            .or_else(|| self.local.home.as_ref().map(EngineHome::docker_sock))
    }

    /// List the CodeCraft engine as a connection too when it has no Docker context.
    fn merge_engine_contexts(&mut self) {
        let added = std::mem::take(&mut self.added_contexts);
        self.contexts.retain(|c| !added.contains(&c.name));
        let ours = self.engine_socket();
        let extra: Vec<DockerContext> = api::contexts_from(&self.endpoints)
            .into_iter()
            .zip(&self.endpoints)
            .filter(|(c, e)| {
                !e.context && ours.as_ref() == Some(&e.socket) && !self.contexts.iter().any(|k| k.name == c.name)
            })
            .map(|(c, _)| DockerContext { current: false, ..c })
            .collect();
        self.added_contexts = extra.iter().map(|c| c.name.clone()).collect();
        self.contexts.extend(extra);
    }

    /// The selected connection's name for display.
    pub fn connection_label(&self) -> String {
        self.connection
            .clone()
            .or_else(|| self.contexts.iter().find(|c| c.current).map(|c| c.name.clone()))
            .unwrap_or_else(|| "Docker".into())
    }

    /// The API client of the selected connection; `None` = use the `docker` program. A
    /// specific `docker` program (tests with a fake CLI) keeps the CLI unless a socket is set.
    pub fn client(&mut self) -> Option<Client> {
        if self.api == api::ApiMode::Auto && self.program != "docker" {
            return None;
        }
        if !self.endpoints_loaded {
            self.endpoints = api::discover(&self.api);
            self.endpoints_loaded = true;
        }
        api::client_for(&self.api, &self.endpoints, self.connection.as_deref())
    }

    /// The selected engine's product ("OrbStack", "CodeCraft Engine", …) when known.
    pub fn product(&self) -> Option<&str> {
        let name = self.connection.as_deref();
        codecraft_containers::endpoint::select(&self.endpoints, name).map(|e| e.product.as_str())
    }

    fn stop_watcher(&mut self) {
        if let Some((c, _)) = self.watcher.take() {
            c.close();
        }
    }

    pub fn log(&self, id: u64) -> Option<&LogView> {
        self.logs.iter().find(|l| l.id == id)
    }

    fn sender(&mut self) -> Sender<Msg> {
        let (tx, _) = self.channel.get_or_insert_with(unbounded);
        tx.clone()
    }

    fn spawn(&mut self, job: impl FnOnce() -> Msg + Send + 'static) {
        let tx = self.sender();
        self.pending += 1;
        std::thread::spawn(move || {
            let _ = tx.send(job());
        });
    }

    fn push_output(&mut self, text: &str) {
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            self.output.push_back(line.to_string());
        }
        while self.output.len() > MAX_OUTPUT_LINES {
            self.output.pop_front();
        }
    }
}

/// A program name resolved on `PATH` (plus the usual tool directories); a path is kept.
/// The Code Craft Containers executable's file name.
pub const MONITOR_BIN: &str = "codecraft-containers";
/// The nested app that holds it in the macOS bundle (`Contents/Helpers/…`), so it has its own
/// name and icon in the Dock.
pub const MONITOR_APP: &str = "Code Craft Containers.app";

/// Where the monitor is, relative to the running app's executable `exe`: the macOS bundle's
/// `Contents/Helpers/Code Craft Containers.app/Contents/MacOS/`, then beside the executable
/// (cargo's target directory, the Linux `bin/`, Windows), then `../Resources/bin`, then the
/// stable install's `bin/` above a Linux/Windows `factory/` payload.
pub fn monitor_candidates(exe: &Path) -> Vec<PathBuf> {
    let name = format!("{MONITOR_BIN}{}", std::env::consts::EXE_SUFFIX);
    let Some(dir) = exe.parent() else { return Vec::new() };
    vec![
        dir.join("../Helpers").join(MONITOR_APP).join("Contents/MacOS").join(&name),
        dir.join(&name),
        dir.join("../Resources/bin").join(&name),
        dir.join("..").join(&name),
    ]
}

/// The monitor next to `exe`, if it is installed.
pub fn find_monitor(exe: &Path) -> Option<PathBuf> {
    monitor_candidates(exe).into_iter().find(|p| p.is_file())
}

pub fn resolve_program(program: &str) -> PathBuf {
    let p = PathBuf::from(program);
    if p.components().count() > 1 {
        return p;
    }
    codecraft_lsp::which(program)
        .or_else(|| {
            // The CodeCraft engine ships its own `docker` CLI (no OrbStack or Docker Desktop needed).
            let home = std::env::var_os("HOME")?;
            let bundled = PathBuf::from(home).join(".codecraft/engine/bin").join(program);
            bundled.is_file().then_some(bundled)
        })
        .unwrap_or(p)
}

// ---------------------------------------------------------------- the CodeCraft engine

/// Read the CodeCraft engine's status in the background (at most every
/// [`ENGINE_STATUS_EVERY`]; `force` reads now). Nothing happens when it is not installed.
pub fn poll_engine_now(s: &mut Session, force: bool) {
    let l = &s.docker.local;
    let Some(home) = l.home.clone().filter(EngineHome::installed) else { return };
    if l.polling || l.action.is_some() || (!force && l.last_poll.is_some_and(|t| t.elapsed() < ENGINE_STATUS_EVERY)) {
        return;
    }
    s.docker.local.polling = true;
    s.docker.local.last_poll = Some(Instant::now());
    let epoch = s.docker.local.epoch;
    s.docker.spawn(move || Msg::Local { action: None, epoch, result: home.status().map_err(|e| e.to_string()) });
}

fn poll_engine(s: &mut Session) {
    poll_engine_now(s, false);
}

/// Start the CodeCraft engine (`ccengine start`); when it is up the Docker panel switches to it.
pub fn start_engine(s: &mut Session) -> Result<(), String> {
    let home = s.docker.local.home.clone().filter(EngineHome::installed).ok_or_else(|| {
        "The CodeCraft engine is not installed (vm/scripts/install.sh installs it in ~/.codecraft/engine)".to_string()
    })?;
    if s.docker.local.action.is_some() {
        return Ok(());
    }
    s.docker.local.action = Some(LocalAction::Start);
    s.docker.local.error = None;
    s.docker.local.epoch = s.docker.local.epoch.wrapping_add(1);
    let epoch = s.docker.local.epoch;
    s.status = format!("{}…", LocalAction::Start.label());
    s.docker.spawn(move || Msg::Local {
        action: Some(LocalAction::Start),
        epoch,
        result: home.start().map_err(|e| e.to_string()),
    });
    Ok(())
}

/// Stop the CodeCraft engine's VM and daemon (its containers stop). When the panel shows it,
/// it goes back to the CLI's current connection first, so its own watcher does not keep the
/// engine busy.
pub fn stop_engine(s: &mut Session) -> Result<(), String> {
    let home = s.docker.local.home.clone().ok_or_else(|| "no home directory".to_string())?;
    if s.docker.local.action.is_some() {
        return Ok(());
    }
    if showing_engine(&s.docker) {
        select_connection(s, None);
    }
    s.docker.local.action = Some(LocalAction::Stop);
    s.docker.local.error = None;
    s.docker.local.epoch = s.docker.local.epoch.wrapping_add(1);
    let epoch = s.docker.local.epoch;
    s.status = format!("{}…", LocalAction::Stop.label());
    s.docker.spawn(move || Msg::Local {
        action: Some(LocalAction::Stop),
        epoch,
        result: home.shutdown().map_err(|e| e.to_string()),
    });
    Ok(())
}

/// Install or update the CodeCraft engine from the copy inside the app. Only the engine's own
/// files change (`codecraft_containers::bundle`); a running engine keeps running and uses them
/// after a restart ([`restart_engine`]).
pub fn install_engine(s: &mut Session) -> Result<(), String> {
    let l = &s.docker.local;
    let bundle = l.bundle.clone().ok_or_else(|| "This build of CodeCraft has no bundled engine".to_string())?;
    let home = l.home.clone().ok_or_else(|| "no home directory".to_string())?;
    if l.action.is_some() {
        return Ok(());
    }
    s.docker.local.action = Some(LocalAction::Install);
    s.docker.local.error = None;
    s.docker.local.epoch = s.docker.local.epoch.wrapping_add(1);
    let epoch = s.docker.local.epoch;
    s.status = format!("{}…", LocalAction::Install.label());
    s.docker.spawn(move || {
        let running = home.status().is_ok_and(|st| st.running());
        let result = bundle
            .install(&home, running)
            .map_err(|e| e.to_string())
            .and_then(|_| home.status().map_err(|e| e.to_string()));
        Msg::Local { action: Some(LocalAction::Install), epoch, result }
    });
    Ok(())
}

/// Shut the CodeCraft engine down (its containers stop cleanly) and start it again.
pub fn restart_engine(s: &mut Session) -> Result<(), String> {
    let home = s.docker.local.home.clone().filter(EngineHome::installed).ok_or_else(|| "The CodeCraft engine is not installed".to_string())?;
    if s.docker.local.action.is_some() {
        return Ok(());
    }
    if showing_engine(&s.docker) {
        select_connection(s, None);
    }
    s.docker.local.action = Some(LocalAction::Restart);
    s.docker.local.error = None;
    s.docker.local.epoch = s.docker.local.epoch.wrapping_add(1);
    let epoch = s.docker.local.epoch;
    s.status = format!("{}…", LocalAction::Restart.label());
    s.docker.spawn(move || Msg::Local {
        action: Some(LocalAction::Restart),
        epoch,
        result: home.shutdown().and_then(|_| home.start()).map_err(|e| e.to_string()),
    });
    Ok(())
}

/// The name of the connection that reaches the CodeCraft engine, when it is known.
pub fn engine_connection(d: &DockerState) -> Option<String> {
    let sock = d.engine_socket()?;
    d.endpoints.iter().find(|e| e.socket == sock).map(|e| e.name.clone())
}

/// Whether the selected connection is the CodeCraft engine.
pub fn showing_engine(d: &DockerState) -> bool {
    d.connection.is_some() && engine_connection(d) == d.connection
}

fn local_done(s: &mut Session, action: Option<LocalAction>, epoch: u64, result: Result<EngineStatus, String>) {
    let d = &mut s.docker;
    if action.is_none() {
        d.local.polling = false;
        if epoch != d.local.epoch || d.local.action.is_some() {
            // Read before a start or stop: the start/stop result is newer.
            return;
        }
    } else {
        d.local.action = None;
    }
    match result {
        Ok(status) => {
            let was_running = d.local.running();
            let socket = status.socket();
            let running = status.running();
            d.local.status = Some(status);
            if running != was_running || action.is_some() {
                // The engine's socket appeared or went away: find the engines again.
                d.endpoints = if d.api_enabled() { api::discover(&d.api) } else { Vec::new() };
                d.endpoints_loaded = true;
                if running
                    && let Some(sock) = socket
                    && !d.endpoints.iter().any(|e| e.socket == sock)
                {
                    d.endpoints.push(Endpoint {
                        name: "codecraft".into(),
                        product: "CodeCraft Engine".into(),
                        socket: sock,
                        context: false,
                    });
                }
                d.merge_engine_contexts();
            }
            match action {
                Some(LocalAction::Start | LocalAction::Restart) => {
                    if action == Some(LocalAction::Restart) {
                        s.docker.local.restart_needed = false;
                    }
                    s.status = "The CodeCraft engine is running".into();
                    if let Some(name) = engine_connection(&s.docker) {
                        select_connection(s, Some(name));
                    }
                }
                Some(LocalAction::Stop) => {
                    s.docker.local.restart_needed = false;
                    s.status = "The CodeCraft engine stopped".into();
                }
                Some(LocalAction::Install) => {
                    let l = &mut s.docker.local;
                    l.refresh_bundle_state();
                    l.restart_needed = l.running();
                    s.status = if l.restart_needed {
                        "The CodeCraft engine was updated; restart it to use the new version".into()
                    } else {
                        "The CodeCraft engine is installed".into()
                    };
                }
                None => {}
            }
        }
        Err(e) => match action {
            Some(a) => {
                d.local.error = Some(e.clone());
                d.push_output(&format!("{}: {e}", a.label()));
                s.notify(NotificationLevel::Error, a.label(), e);
            }
            None => log::debug!("codecraft engine status: {e}"),
        },
    }
}

// ---------------------------------------------------------------- parsing

/// The JSON objects of `--format '{{json .}}'` output (one per line; other lines are skipped).
pub fn parse_json_lines(text: &str) -> Vec<Map<String, Value>> {
    text.lines()
        .filter_map(|l| match serde_json::from_str::<Value>(l.trim()) {
            Ok(Value::Object(m)) => Some(m),
            _ => None,
        })
        .take(MAX_ITEMS)
        .collect()
}

/// A field as text (numbers and booleans too; missing or null = "").
fn field(m: &Map<String, Value>, key: &str) -> String {
    match m.get(key) {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Null) | None => String::new(),
        Some(v) => v.to_string(),
    }
}

fn flag(m: &Map<String, Value>, key: &str) -> bool {
    match m.get(key) {
        Some(Value::Bool(b)) => *b,
        Some(Value::String(s)) => s == "true",
        _ => false,
    }
}

/// `docker context ls --format '{{json .}}'`.
pub fn parse_contexts(text: &str) -> Vec<DockerContext> {
    parse_json_lines(text)
        .iter()
        .map(|m| DockerContext {
            name: field(m, "Name"),
            description: field(m, "Description"),
            endpoint: field(m, "DockerEndpoint"),
            current: flag(m, "Current"),
            error: field(m, "Error"),
        })
        .filter(|c| !c.name.is_empty())
        .collect()
}

/// `docker ps -a --format '{{json .}}'`.
pub fn parse_containers(text: &str) -> Vec<Container> {
    parse_json_lines(text)
        .iter()
        .map(|m| Container {
            id: field(m, "ID"),
            name: field(m, "Names").split(',').next().unwrap_or("").trim_start_matches('/').to_string(),
            image: field(m, "Image"),
            command: field(m, "Command").trim_matches('"').to_string(),
            state: field(m, "State").to_ascii_lowercase(),
            status: field(m, "Status"),
            ports: field(m, "Ports"),
            created: field(m, "CreatedAt"),
            labels: parse_labels(&field(m, "Labels")),
        })
        .filter(|c| !c.id.is_empty())
        .collect()
}

/// `docker images --format '{{json .}}'`.
pub fn parse_images(text: &str) -> Vec<Image> {
    parse_json_lines(text)
        .iter()
        .map(|m| Image {
            id: field(m, "ID"),
            repository: field(m, "Repository"),
            tag: field(m, "Tag"),
            size: field(m, "Size"),
            created: field(m, "CreatedSince"),
        })
        .filter(|i| !i.id.is_empty())
        .collect()
}

/// `docker volume ls --format '{{json .}}'`.
pub fn parse_volumes(text: &str) -> Vec<Volume> {
    parse_json_lines(text)
        .iter()
        .map(|m| Volume { name: field(m, "Name"), driver: field(m, "Driver"), mountpoint: field(m, "Mountpoint") })
        .filter(|v| !v.name.is_empty())
        .collect()
}

/// `docker network ls --format '{{json .}}'`.
pub fn parse_networks(text: &str) -> Vec<Network> {
    parse_json_lines(text)
        .iter()
        .map(|m| Network {
            id: field(m, "ID"),
            name: field(m, "Name"),
            driver: field(m, "Driver"),
            scope: field(m, "Scope"),
        })
        .filter(|n| !n.id.is_empty())
        .collect()
}

/// The `Labels` column: `k=v,k2=v2`. A value may itself contain commas (Compose's
/// `config_files`), so a piece that does not start with a label key continues the previous value.
pub fn parse_labels(s: &str) -> Vec<(String, String)> {
    let mut out: Vec<(String, String)> = Vec::new();
    for piece in s.split(',') {
        let key = piece.split_once('=').map(|(k, _)| k);
        let is_key = key.is_some_and(|k| {
            !k.is_empty() && k.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_'))
        });
        match (is_key, piece.split_once('='), out.last_mut()) {
            (true, Some((k, v)), _) => out.push((k.to_string(), v.to_string())),
            (_, _, Some((_, last))) => {
                last.push(',');
                last.push_str(piece);
            }
            _ => {}
        }
    }
    out
}

/// Containers grouped by Compose project, in order of first appearance.
pub fn compose_projects(containers: &[Container]) -> Vec<ComposeProject> {
    let mut out: Vec<ComposeProject> = Vec::new();
    for c in containers {
        let Some(name) = c.compose_project() else { continue };
        let i = match out.iter().position(|p| p.name == name) {
            Some(i) => i,
            None => {
                out.push(ComposeProject { name: name.to_string(), ..Default::default() });
                out.len() - 1
            }
        };
        let Some(p) = out.get_mut(i) else { continue };
        if p.working_dir.is_empty()
            && let Some(w) = c.label("com.docker.compose.project.working_dir")
        {
            p.working_dir = w.to_string();
        }
        if p.config_files.is_empty()
            && let Some(f) = c.label("com.docker.compose.project.config_files")
        {
            p.config_files = f.split(',').map(str::trim).filter(|f| !f.is_empty()).map(String::from).collect();
        }
        p.containers.push(c.id.clone());
        if c.is_running() {
            p.running += 1;
        }
    }
    out
}

/// The Docker CLI config: registries with credentials and the credential store.
pub fn parse_registry_config(text: &str) -> RegistryStatus {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    let mut registries: Vec<String> = Vec::new();
    for key in ["auths", "credHelpers"] {
        if let Some(m) = v.get(key).and_then(Value::as_object) {
            for k in m.keys() {
                if !registries.contains(k) {
                    registries.push(k.clone());
                }
            }
        }
    }
    let creds_store = v.get("credsStore").and_then(Value::as_str).filter(|s| !s.is_empty()).map(String::from);
    RegistryStatus { registries, creds_store, config_path: String::new() }
}

/// Pretty-printed JSON, or the text unchanged when it is not JSON.
pub fn pretty_json(text: &str) -> String {
    serde_json::from_str::<Value>(text)
        .ok()
        .and_then(|v| serde_json::to_string_pretty(&v).ok())
        .unwrap_or_else(|| text.to_string())
}

// ---------------------------------------------------------------- running the CLI

/// A finished CLI call.
#[derive(Clone, Debug, Default)]
pub(crate) struct CliOutput {
    pub ok: bool,
    pub stdout: String,
    pub stderr: String,
}

impl CliOutput {
    /// stdout on success, else the error text.
    fn into_result(self) -> Result<String, String> {
        if self.ok {
            Ok(self.stdout)
        } else {
            let e = self.stderr.trim();
            Err(if e.is_empty() { self.stdout.trim().to_string() } else { e.to_string() })
        }
    }
}

fn read_capped(r: Option<impl Read>) -> String {
    let mut buf = Vec::new();
    if let Some(r) = r {
        let _ = r.take(MAX_OUTPUT).read_to_end(&mut buf);
    }
    String::from_utf8_lossy(&buf).into_owned()
}

/// Read a pipe to the end (capped) on a thread; the text arrives on the channel.
fn reader<R: Read + Send + 'static>(r: Option<R>) -> Receiver<String> {
    let (tx, rx) = crossbeam_channel::bounded(1);
    std::thread::spawn(move || {
        let _ = tx.send(read_capped(r));
    });
    rx
}

/// Run `program args…` with stdin closed and wait (at most `timeout`) for its output. Called on
/// worker threads only.
pub(crate) fn run_cli(program: &Path, args: &[String], timeout: Duration) -> Result<CliOutput, String> {
    let mut child = Command::new(program)
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|e| format!("cannot run {}: {e}", program.display()))?;
    // Readers report through channels: a process that leaves a child holding its output open
    // (or one that inherited the pipe from a concurrent spawn) must not hang the call.
    let out = reader(child.stdout.take());
    let err = reader(child.stderr.take());
    let start = Instant::now();
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) => {}
            Err(e) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(e.to_string());
            }
        }
        if start.elapsed() > timeout {
            let _ = child.kill();
            let _ = child.wait();
            break None;
        }
        std::thread::sleep(Duration::from_millis(10));
    };
    let stdout = out.recv_timeout(OUTPUT_GRACE).unwrap_or_default();
    let stderr = err.recv_timeout(OUTPUT_GRACE).unwrap_or_default();
    match status {
        Some(st) => Ok(CliOutput { ok: st.success(), stdout, stderr }),
        None => Err(format!("{} timed out after {} s", program.display(), timeout.as_secs())),
    }
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_string()).collect()
}

fn with_base(base: &[String], args: &[&str]) -> Vec<String> {
    base.iter().cloned().chain(args.iter().map(|a| (*a).to_string())).collect()
}

/// Lists of one connection; a failing `ps` (daemon down) fails the whole refresh.
fn load_snapshot(program: &Path, base: &[String]) -> Result<Snapshot, String> {
    let list = |args: &[&str]| -> Result<String, String> {
        run_cli(program, &with_base(base, args), LIST_TIMEOUT)?.into_result()
    };
    let containers = parse_containers(&list(&["ps", "-a", "--format", "{{json .}}"])?);
    let images = list(&["images", "--format", "{{json .}}"]).map(|t| parse_images(&t)).unwrap_or_default();
    let volumes = list(&["volume", "ls", "--format", "{{json .}}"]).map(|t| parse_volumes(&t)).unwrap_or_default();
    let networks = list(&["network", "ls", "--format", "{{json .}}"]).map(|t| parse_networks(&t)).unwrap_or_default();
    Ok(Snapshot { containers, images, volumes, networks })
}

// ---------------------------------------------------------------- actions

/// Load the connections (`docker context ls`) in the background.
pub fn load_contexts(s: &mut Session) {
    let program = s.docker.program_path();
    s.docker.contexts_loaded = true;
    s.docker.endpoints_loaded = false;
    if s.docker.client().is_some() && !program.is_file() {
        // No CLI: the connections are the engines found on this machine.
        s.docker.contexts = api::contexts_from(&s.docker.endpoints);
        return;
    }
    s.docker.spawn(move || {
        let r = run_cli(&program, &strings(&["context", "ls", "--format", "{{json .}}"]), LIST_TIMEOUT)
            .and_then(CliOutput::into_result)
            .map(|t| parse_contexts(&t));
        Msg::Contexts(r)
    });
}

/// Reload containers, images, volumes and networks of the selected connection in the background.
pub fn refresh(s: &mut Session) {
    let d = &mut s.docker;
    d.generation = d.generation.wrapping_add(1);
    d.loading = true;
    d.last_refresh = Some(Instant::now());
    let (program, base, generation) = (d.program_path(), d.base_args(), d.generation);
    if let Some(client) = d.client() {
        if d.engine.is_none() {
            let (c, connection) = (client.clone(), d.connection_gen);
            d.spawn(move || Msg::Info { connection, result: c.info().map_err(|e| e.to_string()) });
        }
        d.spawn(move || Msg::Snapshot { generation, result: api::load_snapshot(&client) });
        return;
    }
    d.spawn(move || Msg::Snapshot { generation, result: load_snapshot(&program, &base) });
}

/// Called while the Docker section is visible: loads the connections once, then refreshes every
/// [`REFRESH_EVERY`].
pub fn auto_refresh(s: &mut Session) {
    if !s.docker.contexts_loaded {
        load_contexts(s);
    }
    poll_engine(s);
    let client = s.docker.client();
    if let Some(c) = &client
        && s.docker.watcher.is_none()
    {
        let (tx, rx) = crossbeam_channel::bounded(256);
        match api::watch_events(c, tx) {
            Ok(closer) => s.docker.watcher = Some((closer, rx)),
            Err(e) => log::debug!("docker events: {e}"),
        }
    }
    let every = if s.docker.watcher.is_some() { REFRESH_WITH_EVENTS } else { REFRESH_EVERY };
    let settled = s.docker.dirty.is_some_and(|t| t.elapsed() >= EVENT_SETTLE);
    let due = settled || s.docker.last_refresh.is_none_or(|t| t.elapsed() >= every);
    if due && !s.docker.loading {
        s.docker.dirty = None;
        refresh(s);
    }
    if let Some(c) = client {
        sample_stats(s, c);
    }
}

/// Keep sampling stats for the next 30 s even when the Docker section is hidden (`docker.stats`).
pub fn want_stats(s: &mut Session) {
    s.docker.stats_wanted = Some(Instant::now() + std::time::Duration::from_secs(30));
    if let Some(c) = s.docker.client() {
        sample_stats(s, c);
    }
}

/// Called from [`pump`]: keep sampling while an agent asked for stats recently.
fn pump_stats(s: &mut Session) {
    if s.docker.stats_wanted.is_some_and(|t| Instant::now() < t)
        && let Some(c) = s.docker.client()
    {
        sample_stats(s, c);
    }
}

/// Sample the running containers' CPU and memory every [`STATS_EVERY`] (one worker at a time).
fn sample_stats(s: &mut Session, client: Client) {
    let d = &mut s.docker;
    if d.stats_pending || d.last_stats.is_some_and(|t| t.elapsed() < STATS_EVERY) {
        return;
    }
    let ids: Vec<String> = d.data.containers.iter().filter(|c| c.is_running()).map(|c| c.id.clone()).collect();
    d.last_stats = Some(Instant::now());
    if ids.is_empty() {
        d.stats.clear();
        d.samples.clear();
        return;
    }
    d.stats_pending = true;
    let connection = d.connection_gen;
    d.spawn(move || Msg::Stats { connection, samples: api::sample_all(&client, &ids) });
}

/// Select a connection (`None` = the CLI's current context) and reload.
pub fn select_connection(s: &mut Session, name: Option<String>) {
    if s.docker.connection != name {
        s.docker.connection = name;
        s.docker.data = Snapshot::default();
        s.docker.loaded = false;
        s.docker.error = None;
        s.docker.engine = None;
        s.docker.connection_gen = s.docker.connection_gen.wrapping_add(1);
        s.docker.stats_pending = false;
        s.docker.stats.clear();
        s.docker.samples.clear();
        s.docker.stop_watcher();
    }
    refresh(s);
}

/// Run `docker <args>` (after the connection's `--context`) in the background; the output goes
/// to the operations log and the lists reload afterwards when `refresh`.
pub fn run_op(s: &mut Session, label: impl Into<String>, args: Vec<String>, refresh: bool) {
    let label = label.into();
    let timeout = if args.first().is_some_and(|a| a == "pull") { PULL_TIMEOUT } else { OP_TIMEOUT };
    let d = &mut s.docker;
    let client = d.client();
    let (program, mut full) = (d.program_path(), d.base_args());
    full.extend(args.iter().cloned());
    d.operations.push(label.clone());
    s.status = format!("{label}…");
    d.spawn(move || {
        let over_api = client.as_ref().and_then(|c| api::op(c, &args));
        let result = over_api.unwrap_or_else(|| run_cli(&program, &full, timeout).and_then(CliOutput::into_result));
        Msg::Op { label, result, refresh }
    });
}

/// `docker inspect` of a container, image, volume or network, shown as JSON.
pub fn inspect(s: &mut Session, kind: &str, id: &str) {
    let args: Vec<String> = match kind {
        "image" => strings(&["image", "inspect", id]),
        "volume" => strings(&["volume", "inspect", id]),
        "network" => strings(&["network", "inspect", id]),
        _ => strings(&["inspect", id]),
    };
    let d = &mut s.docker;
    let title = format!("Inspect {id}");
    if let Some(client) = d.client() {
        let (kind, id) = (kind.to_string(), id.to_string());
        d.spawn(move || Msg::Inspect { title, result: api::inspect(&client, &kind, &id) });
        return;
    }
    let (program, mut full) = (d.program_path(), d.base_args());
    full.extend(args);
    d.spawn(move || {
        let result = run_cli(&program, &full, LIST_TIMEOUT).and_then(CliOutput::into_result).map(|t| pretty_json(&t));
        Msg::Inspect { title, result }
    });
}

/// List the Dev Containers (containers labelled `devcontainer.local_folder`) in the background.
pub fn load_dev_containers(s: &mut Session) {
    let d = &mut s.docker;
    if let Some(client) = d.client() {
        d.spawn(move || Msg::DevContainers(api::dev_containers(&client)));
        return;
    }
    let (program, base) = (d.program_path(), d.base_args());
    d.spawn(move || {
        let args =
            with_base(&base, &["ps", "-a", "--filter", "label=devcontainer.local_folder", "--format", "{{json .}}"]);
        Msg::DevContainers(
            run_cli(&program, &args, LIST_TIMEOUT).and_then(CliOutput::into_result).map(|t| parse_containers(&t)),
        )
    });
}

/// Follow a container's log (`docker logs -f --tail <tail>`) in a log view; returns its id.
pub fn open_logs(s: &mut Session, container: &str, tail: usize) -> Result<u64, String> {
    if let Some(existing) = s.docker.logs.iter().find(|l| l.container == container && l.running) {
        let id = existing.id;
        s.docker.active_log = Some(id);
        s.docker.inspect = None;
        return Ok(id);
    }
    // Drop the oldest finished view when there are too many.
    if s.docker.logs.len() >= MAX_LOG_VIEWS {
        match s.docker.logs.iter().position(|l| !l.running) {
            Some(i) => {
                s.docker.logs.remove(i);
            }
            None => return Err(format!("too many log views (at most {MAX_LOG_VIEWS})")),
        }
    }
    let (handle, closer, events) = if let Some(client) = s.docker.client() {
        // Opening the stream is quick (the engine answers at once); reading happens on a thread.
        let stream = client.logs(container, tail, true).map_err(|e| e.to_string())?;
        let (tx, rx) = unbounded();
        (None, Some(api::follow_logs(stream, tx)), rx)
    } else {
        let mut args = s.docker.base_args();
        args.extend(strings(&["logs", "-f", "--tail", &tail.to_string(), container]));
        let cwd = s.project_root().filter(|p| p.is_dir()).unwrap_or_else(std::env::temp_dir);
        let (handle, events) = codecraft_cargo::spawn_process(&s.docker.program_path(), &args, &cwd, &[], false)
            .map_err(|e| e.to_string())?;
        (Some(handle), None, events)
    };
    let id = s.docker.next_log;
    s.docker.next_log += 1;
    let title = s.docker.data.container(container).map(|c| c.name.clone()).unwrap_or_else(|| container.to_string());
    s.docker.logs.push(LogView {
        id,
        container: container.to_string(),
        title,
        lines: VecDeque::new(),
        running: true,
        handle,
        closer,
        events: Some(events),
    });
    s.docker.active_log = Some(id);
    s.docker.inspect = None;
    crate::services::show(s, ServicesSection::Docker);
    Ok(id)
}

/// Close a log view, stopping its `docker logs -f`.
pub fn close_logs(s: &mut Session, id: u64) -> bool {
    let Some(i) = s.docker.logs.iter().position(|l| l.id == id) else { return false };
    let mut view = s.docker.logs.remove(i);
    view.stop();
    if s.docker.active_log == Some(id) {
        s.docker.active_log = s.docker.logs.last().map(|l| l.id);
    }
    true
}

/// Docker CLI config directory: the override, `$DOCKER_CONFIG`, else `~/.docker`.
pub fn config_dir(s: &Session) -> Option<PathBuf> {
    s.docker
        .config_dir
        .clone()
        .or_else(|| std::env::var_os("DOCKER_CONFIG").map(PathBuf::from))
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".docker")))
}

/// Read the registry login status from the Docker CLI config.
pub fn registry_status(s: &mut Session) -> RegistryStatus {
    let path = config_dir(s).map(|d| d.join("config.json"));
    let text =
        path.as_deref().filter(|p| p.is_file()).and_then(|p| codecraft_fs::read_text_file(p).ok()).unwrap_or_default();
    let mut status = parse_registry_config(&text);
    status.config_path = path.map(|p| p.display().to_string()).unwrap_or_default();
    s.docker.registry = Some(status.clone());
    status
}

/// Kill every log follower (session shutdown).
pub(crate) fn shutdown(s: &mut Session) {
    for l in &mut s.docker.logs {
        l.stop();
    }
    s.docker.stop_watcher();
}

// ---------------------------------------------------------------- pump

/// Drain background work. Returns true if anything changed.
pub(crate) fn pump(s: &mut Session) -> bool {
    let msgs: Vec<Msg> = s.docker.channel.as_ref().map(|(_, rx)| rx.try_iter().collect()).unwrap_or_default();
    let mut changed = !msgs.is_empty();
    for m in msgs {
        s.docker.pending = s.docker.pending.saturating_sub(1);
        handle(s, m);
    }
    changed |= pump_logs(&mut s.docker);
    changed |= pump_events(&mut s.docker);
    pump_stats(s);
    changed
}

/// Note engine events (the lists reload once they settle); a dead watcher is restarted later.
fn pump_events(d: &mut DockerState) -> bool {
    let Some((_, rx)) = &d.watcher else { return false };
    let mut got = false;
    loop {
        match rx.try_recv() {
            Ok(()) => got = true,
            Err(crossbeam_channel::TryRecvError::Empty) => break,
            Err(crossbeam_channel::TryRecvError::Disconnected) => {
                d.watcher = None;
                break;
            }
        }
    }
    if got && d.dirty.is_none() {
        d.dirty = Some(Instant::now());
    }
    got
}

fn handle(s: &mut Session, m: Msg) {
    match m {
        Msg::Contexts(Ok(list)) => {
            s.docker.contexts = list;
            s.docker.added_contexts.clear();
            if !s.docker.endpoints_loaded && s.docker.api_enabled() {
                s.docker.endpoints = api::discover(&s.docker.api);
                s.docker.endpoints_loaded = true;
            }
            s.docker.merge_engine_contexts();
        }
        Msg::Contexts(Err(e)) => s.docker.push_output(&format!("docker context ls: {e}")),
        Msg::Snapshot { generation, result } => {
            if generation != s.docker.generation {
                return;
            }
            s.docker.loading = false;
            s.docker.loaded = true;
            match result {
                Ok(snap) => {
                    s.docker.data = snap;
                    s.docker.error = None;
                }
                Err(e) => s.docker.error = Some(e),
            }
        }
        Msg::DevContainers(Ok(list)) => s.docker.dev_containers = list,
        Msg::DevContainers(Err(e)) => s.docker.push_output(&format!("Dev Containers: {e}")),
        Msg::Op { label, result, refresh: then_refresh } => {
            if let Some(i) = s.docker.operations.iter().position(|o| *o == label) {
                s.docker.operations.remove(i);
            }
            match result {
                Ok(out) => {
                    s.docker.push_output(&format!("{label}: done"));
                    s.docker.push_output(&out);
                    s.status = format!("{label}: done");
                }
                Err(e) => {
                    s.docker.push_output(&format!("{label}: {e}"));
                    s.notify(NotificationLevel::Error, &label, e);
                }
            }
            if then_refresh {
                refresh(s);
            }
        }
        Msg::Local { action, epoch, result } => local_done(s, action, epoch, result),
        Msg::Info { connection, result } => {
            if connection == s.docker.connection_gen {
                match result {
                    Ok(info) => s.docker.engine = Some(info),
                    Err(e) => log::debug!("docker info: {e}"),
                }
            }
        }
        Msg::Stats { connection, samples } => {
            let d = &mut s.docker;
            if connection == d.connection_gen {
                d.stats_pending = false;
                api::update_stats(&mut d.samples, &mut d.stats, samples);
            }
        }
        Msg::Inspect { title, result } => match result {
            Ok(json) => {
                s.docker.inspect = Some(Inspect { title, json });
                s.docker.active_log = None;
            }
            Err(e) => s.notify(NotificationLevel::Error, &title, e),
        },
    }
}

/// Move log lines from the followers into their views (bounded work per call).
fn pump_logs(d: &mut DockerState) -> bool {
    let mut changed = false;
    for view in &mut d.logs {
        let Some(rx) = &view.events else { continue };
        let mut ended = false;
        for ev in rx.try_iter().take(10_000) {
            changed = true;
            match ev {
                RunEvent::Stdout(l) | RunEvent::Stderr(l) => view.lines.push_back(l),
                RunEvent::Error(e) => view.lines.push_back(format!("error: {e}")),
                RunEvent::Exited { code, .. } => {
                    view.lines.push_back(match code {
                        Some(c) => format!("[docker logs exited with code {c}]"),
                        None => "[docker logs stopped]".to_string(),
                    });
                    ended = true;
                }
                RunEvent::Started { .. } | RunEvent::Message(_) | RunEvent::Test(_) => {}
            }
        }
        while view.lines.len() > MAX_LOG_LINES {
            view.lines.pop_front();
        }
        if ended {
            view.running = false;
            view.handle = None;
            view.events = None;
        }
    }
    changed
}

#[cfg(test)]
mod tests {
    use super::*;

    const PS: &str = r#"{"Command":"\"app --port 80\"","CreatedAt":"2026-10-09 17:06:53 -0400 EDT","ID":"12cf16b8f0f6","Image":"web:latest","Labels":"com.docker.compose.project=shop,com.docker.compose.service=web,com.docker.compose.project.config_files=/p/compose.yaml,/p/compose.override.yaml,com.docker.compose.project.working_dir=/p","Names":"shop-web-1","Ports":"0.0.0.0:8080->80/tcp","State":"running","Status":"Up 3 days"}
{"Command":"\"postgres\"","ID":"a5f5452bda4c","Image":"postgres:16","Labels":"com.docker.compose.project=shop,com.docker.compose.service=db","Names":"shop-db-1","State":"exited","Status":"Exited (0) 2 hours ago"}
not json
{"ID":"ffff","Image":"alpine","Labels":"","Names":"/lonely,alias","State":"Paused","Status":"Up (Paused)","Size":12}
{"Names":"no-id"}"#;

    #[test]
    fn parses_containers_and_groups_compose_projects() {
        let cs = parse_containers(PS);
        assert_eq!(cs.len(), 3);
        let web = &cs[0];
        assert_eq!(
            (web.name.as_str(), web.command.as_str(), web.state.as_str()),
            ("shop-web-1", "app --port 80", "running")
        );
        assert_eq!(web.compose_service(), Some("web"));
        assert_eq!(
            web.label("com.docker.compose.project.config_files"),
            Some("/p/compose.yaml,/p/compose.override.yaml")
        );
        assert_eq!(cs[2].name, "lonely");
        assert!(cs[2].is_paused() && !cs[2].is_running());
        let projects = compose_projects(&cs);
        assert_eq!(projects.len(), 1);
        let p = &projects[0];
        assert_eq!(p.name, "shop");
        assert_eq!(p.containers, vec!["12cf16b8f0f6".to_string(), "a5f5452bda4c".to_string()]);
        assert_eq!(p.running, 1);
        assert_eq!(p.working_dir, "/p");
        assert_eq!(p.config_files, vec!["/p/compose.yaml".to_string(), "/p/compose.override.yaml".to_string()]);
    }

    #[test]
    fn parses_contexts_images_volumes_networks() {
        let ctx = parse_contexts(
            "{\"Current\":false,\"Description\":\"d\",\"DockerEndpoint\":\"unix:///a.sock\",\"Error\":\"\",\"Name\":\"default\"}\n{\"Current\":true,\"DockerEndpoint\":\"ssh://h\",\"Name\":\"remote\"}\n",
        );
        assert_eq!(ctx.len(), 2);
        assert!(ctx[1].current && !ctx[0].current);
        assert_eq!(ctx[0].endpoint, "unix:///a.sock");
        let images = parse_images(
            "{\"ID\":\"15541b430d4e\",\"Repository\":\"ghcr.io/x/web\",\"Tag\":\"0.1\",\"Size\":\"71MB\",\"CreatedSince\":\"1 day ago\"}\n{\"ID\":\"abc\",\"Repository\":\"<none>\",\"Tag\":\"<none>\"}",
        );
        assert_eq!(images[0].reference(), "ghcr.io/x/web:0.1");
        assert_eq!(images[1].reference(), "abc");
        let vols = parse_volumes("{\"Driver\":\"local\",\"Mountpoint\":\"/var/lib/x\",\"Name\":\"data\"}");
        assert_eq!(vols[0].name, "data");
        let nets = parse_networks("{\"Driver\":\"bridge\",\"ID\":\"9a54\",\"Name\":\"bridge\",\"Scope\":\"local\"}");
        assert_eq!((nets[0].id.as_str(), nets[0].driver.as_str()), ("9a54", "bridge"));
    }

    #[test]
    fn labels_keep_commas_inside_values() {
        assert_eq!(
            parse_labels("a=1,b=x,y,/z.yml,c.d-e_f=,=bad"),
            vec![("a".into(), "1".into()), ("b".into(), "x,y,/z.yml".into()), ("c.d-e_f".into(), ",=bad".into())]
        );
        assert!(parse_labels("").is_empty());
        assert!(parse_labels(",,,").is_empty());
    }

    #[test]
    fn registry_config_and_hostile_input() {
        let st = parse_registry_config(
            r#"{"auths":{"ghcr.io":{},"https://index.docker.io/v1/":{"auth":"x"}},"credHelpers":{"ghcr.io":"gh","ecr":"aws"},"credsStore":"desktop"}"#,
        );
        assert_eq!(st.registries, vec!["ghcr.io", "https://index.docker.io/v1/", "ecr"]);
        assert_eq!(st.creds_store.as_deref(), Some("desktop"));
        assert_eq!(parse_registry_config("garbage"), RegistryStatus::default());
        for junk in ["", "{", "[1,2]", "{\"ID\":1}", "\u{0}"] {
            let _ = parse_containers(junk);
            let _ = parse_contexts(junk);
            let _ = parse_images(junk);
        }
        assert_eq!(parse_containers("{\"ID\":7,\"Names\":null}")[0].id, "7");
        assert_eq!(pretty_json("[1]"), "[\n  1\n]");
        assert_eq!(pretty_json("nope"), "nope");
    }

    #[cfg(unix)]
    #[test]
    fn a_call_whose_child_keeps_the_output_open_does_not_hang() {
        let start = Instant::now();
        // Short: the background `sleep` may also hold pipes of other tests' processes.
        let args = vec!["-c".to_string(), "echo done; sleep 8 &".to_string()];
        let out = run_cli(Path::new("/bin/sh"), &args, Duration::from_secs(60)).unwrap();
        assert!(out.ok);
        // The output grace is 2 s; waiting for the background `sleep` would take 8.
        assert!(start.elapsed() < Duration::from_secs(7), "returned after {:?}", start.elapsed());
    }

    #[test]
    fn prune_kinds_round_trip() {
        for k in PruneKind::ALL {
            assert_eq!(PruneKind::parse(k.key()), Some(k));
            assert!(k.args().iter().any(|a| a == "-f"));
        }
        assert_eq!(PruneKind::parse("everything"), None);
    }

    #[test]
    fn an_engine_status_read_before_a_start_does_not_override_it() {
        let mut s = Session::new();
        s.docker.api = api::ApiMode::Off;
        let running = EngineStatus { state: "running".into(), ..EngineStatus::default() };
        // A poll began (epoch 0), then the engine was started (epoch 1) and came up.
        s.docker.local.epoch = 1;
        local_done(&mut s, Some(LocalAction::Start), 1, Ok(running));
        assert!(s.docker.local.running());
        local_done(&mut s, None, 0, Ok(EngineStatus::down()));
        assert!(s.docker.local.running(), "the stale poll was dropped");
        // A poll from after the start is taken.
        local_done(&mut s, None, 1, Ok(EngineStatus::down()));
        assert!(!s.docker.local.running());
    }
}
