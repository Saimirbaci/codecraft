//! The window: engine header, disk-guard banner, tabs (Containers, Images, Volumes, Networks,
//! Events, Migrate) and a status bar. Never blocks: every engine call goes through [`Backend`].
//!
//! Connection policy (cheap when idle, kind to the CodeCraft engine's idle stop):
//! - Any engine: lists load on connect, on engine events (debounced) and after actions; the
//!   events stream doubles as the health check. When it drops, the monitor retries with backoff
//!   (1 s → 15 s) and shows the engine as unreachable meanwhile.
//! - The CodeCraft engine: its status is read over the control socket every 5 s (this never boots
//!   the VM). The Docker socket is only used while the VM runs (a connection to it would boot a
//!   stopped VM), and the events stream is only held while containers run, so an open monitor
//!   does not keep an idle engine from stopping.
//! - Live stats stream only for running containers whose rows are on screen, not while the window
//!   is minimised; numbers are redrawn once a second.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use egui::{Align, Color32, Layout, RichText, Sense, Stroke, Ui, UiBuilder, Vec2, vec2};

use codecraft_containers::api::{ImageSummary, NetworkSummary, Prune, VolumeSummary};
use codecraft_containers::endpoint::{self, Endpoint};
use codecraft_containers::engine::{Home, Status};
use codecraft_containers::{ContainerSummary, DiskUsage, EngineInfo, Event};
use codecraft_ui_egui::theme::Theme;

use crate::Args;
use crate::backend::{Backend, EngineOp, Msg, Notify, Op, open_terminal, prune_noun};
use crate::logs::LogView;
use crate::migrate::{self, Migration, Phase};
use crate::model::{self, Ring, StatsBook, bytes, duration, percent, rate_text, short_id};

const ROW_H: f32 = 24.0;
const EVENTS_KEPT: usize = 2_000;
const MESSAGES_KEPT: usize = 200;
/// Events come in bursts (compose up): reload once they settle.
const EVENT_SETTLE: Duration = Duration::from_millis(300);
const RETRY_MIN: Duration = Duration::from_secs(1);
const RETRY_MAX: Duration = Duration::from_secs(15);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Tab {
    Containers,
    Images,
    Volumes,
    Networks,
    Events,
    Migrate,
}

impl Tab {
    pub const ALL: [Tab; 6] = [Tab::Containers, Tab::Images, Tab::Volumes, Tab::Networks, Tab::Events, Tab::Migrate];

    pub fn parse(s: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|t| t.name().eq_ignore_ascii_case(s))
    }

    pub fn name(self) -> &'static str {
        match self {
            Tab::Containers => "Containers",
            Tab::Images => "Images",
            Tab::Volumes => "Volumes",
            Tab::Networks => "Networks",
            Tab::Events => "Events",
            Tab::Migrate => "Migrate",
        }
    }
}

/// How the selected engine answers.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Conn {
    /// No engine selected (none found).
    None,
    Connecting,
    Up,
    /// The CodeCraft engine's VM is not running (the socket is left alone).
    EngineStopped,
    Down(String),
}

/// A destructive or disruptive action waiting for the user's yes.
#[derive(Clone, Debug)]
pub struct Confirm {
    pub title: String,
    pub body: Vec<String>,
    pub op: Op,
    pub button: String,
    /// The user must type this to enable the button (volumes: their name).
    pub typed_required: Option<String>,
    pub typed: String,
}

impl Confirm {
    pub fn ready(&self) -> bool {
        self.typed_required.as_ref().is_none_or(|t| self.typed.trim() == t)
    }
}

#[derive(Clone, Debug)]
pub struct EventRow {
    pub at: SystemTime,
    pub event: Event,
}

/// The endpoints to offer and the one to select: `--socket` (added when not discovered), else
/// `--endpoint`, else the CodeCraft engine, else the first.
pub fn choose_endpoint(
    mut found: Vec<Endpoint>,
    socket: Option<&Path>,
    name: Option<&str>,
    engine_sock: Option<&Path>,
) -> (Vec<Endpoint>, Option<usize>) {
    if let Some(sock) = engine_sock
        && !found.iter().any(|e| e.socket == sock)
        && std::fs::symlink_metadata(sock).is_ok()
    {
        found.push(Endpoint { name: "codecraft".into(), product: "CodeCraft Engine".into(), socket: sock.into(), context: false });
    }
    if let Some(sock) = socket {
        if let Some(i) = found.iter().position(|e| e.socket == sock) {
            return (found, Some(i));
        }
        found.insert(
            0,
            Endpoint { name: "custom".into(), product: endpoint::product_of(sock), socket: sock.into(), context: false },
        );
        return (found, Some(0));
    }
    if let Some(n) = name
        && let Some(i) = found.iter().position(|e| e.name == n)
    {
        return (found, Some(i));
    }
    let ours = engine_sock.and_then(|s| found.iter().position(|e| e.socket == s));
    let sel = ours.or(if found.is_empty() { None } else { Some(0) });
    (found, sel)
}

pub struct MonitorApp {
    pub backend: Backend,
    theme: Theme,
    pub endpoints: Vec<Endpoint>,
    pub selected: Option<usize>,
    pub conn: Conn,
    pub info: Option<EngineInfo>,
    pub containers: Vec<ContainerSummary>,
    pub images: Vec<ImageSummary>,
    pub volumes: Vec<VolumeSummary>,
    pub networks: Vec<NetworkSummary>,
    pub disk: Option<DiskUsage>,
    pub stats: StatsBook,
    /// The CodeCraft engine's last status (when it is installed).
    pub engine: Option<Status>,
    pub tab: Tab,
    pub filter: String,
    pub selected_container: Option<String>,
    pub log: Option<(u64, LogView)>,
    pub events: Ring<EventRow>,
    pub events_filter: String,
    pub confirm: Option<Confirm>,
    /// Labels of actions in flight.
    pub busy: Vec<String>,
    /// Outcomes of actions, newest last (error, text).
    pub messages: Ring<(bool, String)>,
    pub migration: Migration,
    refresh_due: Option<Instant>,
    disk_due: bool,
    retry_at: Option<Instant>,
    backoff: Duration,
    connected_once: bool,
    loaded: bool,
    visible_running: HashSet<String>,
    /// Endpoints: the CodeCraft engine's socket.
    engine_sock: Option<PathBuf>,
}

impl MonitorApp {
    pub fn new(ctx: &egui::Context, args: Args) -> Self {
        Self::build(Notify(Some(ctx.clone())), args, endpoint::discover(&endpoint::Env::current()), Some(ctx))
    }

    /// Construct with explicit discovery results (tests pass a fake engine and no context).
    pub fn build(notify: Notify, args: Args, found: Vec<Endpoint>, ctx: Option<&egui::Context>) -> Self {
        let theme = Theme::by_name(args.theme.as_deref().unwrap_or("Dark"));
        if let Some(ctx) = ctx {
            // The style is per theme: pin ours (not the system's) before styling it.
            ctx.set_theme(if theme.dark { egui::Theme::Dark } else { egui::Theme::Light });
            theme.apply(ctx);
        }
        let home = args.engine_home.clone().map(Home::new).or_else(Home::current);
        let engine_sock = home.as_ref().map(Home::docker_sock);
        let (endpoints, selected) =
            choose_endpoint(found, args.socket.as_deref(), args.endpoint.as_deref(), engine_sock.as_deref());
        let migrate_from = endpoints
            .iter()
            .find(|e| e.product == "OrbStack" && e.context)
            .or_else(|| endpoints.iter().find(|e| e.context && Some(&e.socket) != engine_sock.as_ref()))
            .map(|e| e.name.clone())
            .unwrap_or_else(|| "orbstack".into());
        let mut app = Self {
            backend: Backend::new(notify, home),
            theme,
            endpoints,
            selected,
            conn: Conn::None,
            info: None,
            containers: Vec::new(),
            images: Vec::new(),
            volumes: Vec::new(),
            networks: Vec::new(),
            disk: None,
            stats: StatsBook::default(),
            engine: None,
            tab: args.tab.as_deref().and_then(Tab::parse).unwrap_or(Tab::Containers),
            filter: String::new(),
            selected_container: None,
            log: None,
            events: Ring::new(EVENTS_KEPT),
            events_filter: String::new(),
            confirm: None,
            busy: Vec::new(),
            messages: Ring::new(MESSAGES_KEPT),
            migration: Migration::new(&migrate_from),
            refresh_due: None,
            disk_due: false,
            retry_at: None,
            backoff: RETRY_MIN,
            connected_once: false,
            loaded: false,
            visible_running: HashSet::new(),
            engine_sock,
        };
        if app.backend.home.as_ref().is_some_and(Home::installed) || app.on_engine() {
            app.backend.poll_engine();
        }
        app.select(app.selected);
        app
    }

    pub fn endpoint(&self) -> Option<&Endpoint> {
        self.selected.and_then(|i| self.endpoints.get(i))
    }

    /// The selected endpoint is the CodeCraft engine.
    pub fn on_engine(&self) -> bool {
        self.endpoint().is_some_and(|e| Some(&e.socket) == self.engine_sock.as_ref())
    }

    fn engine_running(&self) -> bool {
        self.engine.as_ref().is_some_and(Status::running)
    }

    /// Switch endpoints: drop everything about the previous one.
    pub fn select(&mut self, index: Option<usize>) {
        self.selected = index.filter(|&i| i < self.endpoints.len());
        self.containers.clear();
        self.images.clear();
        self.volumes.clear();
        self.networks.clear();
        self.disk = None;
        self.info = None;
        self.stats = StatsBook::default();
        self.selected_container = None;
        self.log = None;
        self.loaded = false;
        self.connected_once = false;
        self.retry_at = None;
        self.backoff = RETRY_MIN;
        let socket = self.endpoint().map(|e| e.socket.clone());
        self.backend.connect(socket.clone());
        self.conn = if socket.is_none() {
            Conn::None
        } else if self.on_engine() && !self.engine_running() {
            Conn::EngineStopped
        } else {
            self.backend.refresh();
            Conn::Connecting
        };
    }

    fn say(&mut self, error: bool, text: impl Into<String>) {
        self.messages.push((error, text.into()));
    }

    fn may_use_socket(&self) -> bool {
        self.endpoint().is_some() && (!self.on_engine() || self.engine_running())
    }

    /// Whether to hold the events stream now.
    fn want_events(&self) -> bool {
        if !self.may_use_socket() || !self.connected_once {
            return false;
        }
        !self.on_engine() || self.engine.as_ref().is_some_and(|s| s.containers_running > 0)
    }

    fn run(&mut self, op: Op) {
        self.busy.push(op.label());
        self.backend.run(op);
    }

    /// Handle messages, timers and stream policy (called every frame before drawing).
    pub fn tick(&mut self, ctx: Option<&egui::Context>) {
        let generation = self.backend.generation();
        for msg in self.backend.drain() {
            self.handle(msg, generation);
        }
        for (id, sample, at) in self.backend.take_samples() {
            self.stats.record(&id, sample, at);
        }
        if let Some((view, log)) = &mut self.log {
            let (lines, dropped) = self.backend.take_log(*view);
            log.lines.dropped = log.lines.dropped.saturating_add(dropped);
            for (stderr, l) in lines {
                log.push(l, stderr);
            }
        }
        let now = Instant::now();
        if self.refresh_due.is_some_and(|t| now >= t) {
            self.refresh_due = None;
            if self.may_use_socket() {
                self.backend.refresh();
                if self.disk_due && matches!(self.tab, Tab::Images | Tab::Volumes) {
                    self.disk_due = false;
                    self.backend.disk_usage();
                }
            }
        }
        if self.retry_at.is_some_and(|t| now >= t) {
            self.retry_at = None;
            if self.may_use_socket() {
                self.backend.refresh();
            }
        }
        // Streams.
        if self.want_events() {
            self.backend.watch_events();
        } else if self.backend.events_running() {
            self.backend.stop_events();
        }
        let minimized = ctx.is_some_and(|c| c.input(|i| i.viewport().minimized.unwrap_or(false)));
        let wanted = if minimized || self.tab != Tab::Containers || !self.may_use_socket() {
            HashSet::new()
        } else {
            std::mem::take(&mut self.visible_running)
        };
        self.backend.want_stats(&wanted, now);
        let ids: HashSet<String> = self.containers.iter().filter(|c| model::is_running(c)).map(|c| c.id.clone()).collect();
        self.stats.retain(&ids);
        if self.disk.is_none() && self.loaded && matches!(self.tab, Tab::Images | Tab::Volumes) && self.may_use_socket() {
            self.backend.disk_usage();
        }
        // Wake-ups.
        if let Some(ctx) = ctx {
            if self.backend.stats_streams() > 0 {
                ctx.request_repaint_after(Duration::from_secs(1));
            }
            for t in [self.refresh_due, self.retry_at].into_iter().flatten() {
                ctx.request_repaint_after(t.saturating_duration_since(now));
            }
            if !self.busy.is_empty() || self.backend.refreshing() || self.migration.busy() {
                // Spinners: a slow animation, not every frame.
                ctx.request_repaint_after(Duration::from_millis(100));
            }
        }
    }

    fn handle(&mut self, msg: Msg, generation: u64) {
        let current = |g: u64| g == generation;
        match msg {
            Msg::Info { generation: g, result } if current(g) => match result {
                Ok(info) => {
                    self.info = Some(info);
                    self.conn = Conn::Up;
                    self.connected_once = true;
                    self.backoff = RETRY_MIN;
                    self.retry_at = None;
                }
                Err(e) => self.down(e),
            },
            Msg::Containers { generation: g, result } if current(g) => match result {
                Ok(list) => {
                    self.containers = list;
                    self.loaded = true;
                    if let Some(sel) = &self.selected_container
                        && !self.containers.iter().any(|c| &c.id == sel)
                    {
                        self.selected_container = None;
                    }
                }
                Err(e) => self.say(true, format!("Containers: {e}")),
            },
            Msg::Images { generation: g, result } if current(g) => match result {
                Ok(l) => self.images = l,
                Err(e) => self.say(true, format!("Images: {e}")),
            },
            Msg::Volumes { generation: g, result } if current(g) => match result {
                Ok(l) => self.volumes = l,
                Err(e) => self.say(true, format!("Volumes: {e}")),
            },
            Msg::Networks { generation: g, result } if current(g) => match result {
                Ok(l) => self.networks = l,
                Err(e) => self.say(true, format!("Networks: {e}")),
            },
            Msg::Disk { generation: g, result } if current(g) => match result {
                Ok(d) => self.disk = Some(d),
                Err(e) => {
                    self.disk = Some(DiskUsage::default());
                    self.say(true, format!("Disk usage: {e}"));
                }
            },
            Msg::StatsEnded { generation: g, id } if current(g) => self.backend.stats_ended(&id),
            Msg::Event { generation: g, event, at } if current(g) => {
                if matches!(event.kind.as_str(), "container" | "image" | "volume" | "network")
                    && !matches!(event.action.as_str(), "exec_create" | "exec_start" | "exec_die" | "top")
                    && !event.action.starts_with("health_status")
                {
                    self.refresh_due.get_or_insert(Instant::now() + EVENT_SETTLE);
                    if matches!(event.kind.as_str(), "image" | "volume") || event.action == "destroy" {
                        self.disk_due = true;
                    }
                }
                self.events.push(EventRow { at, event });
            }
            Msg::EventsUp { generation: g } if current(g) => {
                self.conn = Conn::Up;
                self.backoff = RETRY_MIN;
            }
            Msg::EventsEnded { generation: g, error } if current(g) => {
                self.backend.events_ended();
                if self.may_use_socket() {
                    // The engine went away (or restarted): check again soon.
                    self.down(error.unwrap_or_else(|| "the engine closed the connection".into()));
                }
            }
            Msg::LogEnded { view, error } => {
                if let Some((v, log)) = &mut self.log
                    && *v == view
                {
                    log.live = false;
                    log.error = error;
                }
            }
            Msg::OpDone { label, result } => {
                if let Some(i) = self.busy.iter().position(|b| *b == label) {
                    self.busy.remove(i);
                }
                match result {
                    Ok(r) => self.say(false, format!("{label}: {r}")),
                    Err(e) => self.say(true, format!("{label} failed: {e}")),
                }
                if self.may_use_socket() {
                    self.backend.refresh();
                    self.disk_due = true;
                    self.refresh_due = Some(Instant::now());
                }
                self.backend.engine_status_now();
            }
            Msg::Engine(status) => self.engine_changed(status),
            Msg::Migrate(ev) => self.migration.apply(ev),
            Msg::MigrateExited { code, stderr } => {
                self.backend.migration_exited();
                let was = self.migration.phase;
                self.migration.exited(code, &stderr);
                if was == Phase::Migrating && self.may_use_socket() {
                    self.backend.refresh();
                }
            }
            _ => {}
        }
    }

    fn down(&mut self, error: String) {
        self.conn = Conn::Down(error);
        self.backend.stop_events();
        self.retry_at = Some(Instant::now() + self.backoff);
        self.backoff = (self.backoff * 2).min(RETRY_MAX);
    }

    fn engine_changed(&mut self, status: Status) {
        let before = self.engine.take();
        let was_running = before.as_ref().is_some_and(Status::running);
        let now_running = status.running();
        let containers_changed = before.as_ref().map(|b| b.containers_running) != Some(status.containers_running);
        self.engine = Some(status);
        if !self.on_engine() {
            return;
        }
        if was_running && !now_running {
            // The VM stopped: let go of its socket (a connection would boot it again).
            self.backend.disconnect();
            self.conn = Conn::EngineStopped;
            self.stats = StatsBook::default();
            self.log = None;
            for c in &mut self.containers {
                c.state = "exited".into();
            }
        } else if now_running && (!was_running || containers_changed) {
            if self.conn == Conn::EngineStopped {
                self.conn = Conn::Connecting;
            }
            self.backend.refresh();
        }
    }

    // ------------------------------------------------------------ drawing

    pub fn ui(&mut self, ui: &mut Ui) {
        let ctx = ui.ctx().clone();
        self.tick(Some(&ctx));
        egui::Panel::top("header").show(ui, |ui| self.header(ui));
        if self.engine.as_ref().is_some_and(Status::disk_alert) {
            egui::Panel::top("disk-guard").show(ui, |ui| self.disk_banner(ui));
        }
        egui::Panel::bottom("status").show(ui, |ui| self.status_bar(ui));
        if self.tab == Tab::Containers && self.selected_container.is_some() {
            egui::Panel::right("details").resizable(true).default_size(460.0).show(ui, |ui| self.details(ui));
        }
        egui::CentralPanel::default_margins().show(ui, |ui| {
            self.tabs(ui);
            ui.separator();
            match self.tab {
                Tab::Containers => self.containers_tab(ui),
                Tab::Images => self.images_tab(ui),
                Tab::Volumes => self.volumes_tab(ui),
                Tab::Networks => self.networks_tab(ui),
                Tab::Events => self.events_tab(ui),
                Tab::Migrate => self.migrate_tab(ui),
            }
        });
        self.confirm_dialog(&ctx);
    }

    fn dot(&self, ui: &mut Ui, color: Color32) {
        let (rect, _) = ui.allocate_exact_size(vec2(10.0, 10.0), Sense::hover());
        ui.painter().circle_filled(rect.center(), 4.0, color);
    }

    fn header(&mut self, ui: &mut Ui) {
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Engine").color(self.theme.text_muted));
            let current = self.endpoint().map(|e| format!("{} ({})", e.product, e.name)).unwrap_or_else(|| "none found".into());
            let mut choice = self.selected;
            egui::ComboBox::from_id_salt("endpoint").selected_text(current).width(260.0).show_ui(ui, |ui| {
                for (i, e) in self.endpoints.iter().enumerate() {
                    ui.selectable_value(&mut choice, Some(i), format!("{} ({})", e.product, e.name))
                        .on_hover_text(e.socket.display().to_string());
                }
            });
            if choice != self.selected {
                self.select(choice);
            }
            if ui.button("Rescan").on_hover_text("Look for engine sockets again").clicked() {
                let sock = self.endpoint().map(|e| e.socket.clone());
                let (eps, _) =
                    choose_endpoint(endpoint::discover(&endpoint::Env::current()), None, None, self.engine_sock.as_deref());
                self.endpoints = eps;
                let idx = sock.and_then(|s| self.endpoints.iter().position(|e| e.socket == s));
                if idx != self.selected {
                    self.select(idx);
                }
            }
            ui.separator();
            let (color, text) = match &self.conn {
                Conn::None => (self.theme.text_muted, "No engine found".to_string()),
                Conn::Connecting => (self.theme.warning, "Connecting…".to_string()),
                Conn::Up => (self.theme.success, "Connected".to_string()),
                Conn::EngineStopped => (self.theme.text_muted, "Engine stopped".to_string()),
                Conn::Down(e) => (self.theme.error, format!("Unreachable: {e}")),
            };
            self.dot(ui, color);
            ui.label(RichText::new(text).color(color)).on_hover_text(self.endpoint().map(|e| e.socket.display().to_string()).unwrap_or_default());
            if let Some(i) = &self.info {
                ui.separator();
                let platform = if i.platform.is_empty() { "Docker".to_string() } else { i.platform.clone() };
                ui.label(format!("{platform} {} · {} CPUs · {} RAM", i.version, i.cpus, bytes(i.memory)))
                    .on_hover_text(format!("API {} · {} · {} · kernel {}", i.api_version, i.os, i.arch, i.kernel));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let busy = self.backend.refreshing();
                if ui.add_enabled(!busy && self.may_use_socket(), egui::Button::new("Refresh")).clicked() {
                    self.backend.refresh();
                    if matches!(self.tab, Tab::Images | Tab::Volumes) {
                        self.backend.disk_usage();
                    }
                }
                if busy {
                    ui.add(egui::Spinner::new());
                }
            });
        });
        if self.backend.home.is_some() && (self.on_engine() || self.backend.home.as_ref().is_some_and(Home::installed)) {
            ui.horizontal(|ui| self.engine_row(ui));
        }
        ui.add_space(2.0);
    }

    fn engine_row(&mut self, ui: &mut Ui) {
        let installed = self.backend.home.as_ref().is_some_and(Home::installed);
        ui.label(RichText::new("CodeCraft engine").strong());
        let Some(s) = self.engine.clone() else {
            ui.label(RichText::new(if installed { "reading status…" } else { "not installed" }).color(self.theme.text_muted));
            return;
        };
        let color = match s.state.as_str() {
            "running" => self.theme.success,
            "failed" => self.theme.error,
            "stopped" => self.theme.text_muted,
            _ => self.theme.warning,
        };
        self.dot(ui, color);
        ui.label(RichText::new(&s.state).color(color));
        let mut parts = Vec::new();
        if !s.engine_version.is_empty() {
            parts.push(format!("v{}", s.engine_version));
        }
        if let Some(u) = s.uptime_secs.filter(|_| s.running()) {
            parts.push(format!("up {}", duration(u)));
        }
        if s.cpus > 0 {
            parts.push(format!("{} CPUs", s.cpus));
        }
        if s.memory_mib > 0 {
            parts.push(format!("{} RAM", bytes(s.memory_mib.saturating_mul(1 << 20))));
        }
        if let Some(b) = s.last_boot_ms {
            parts.push(format!("boot {:.1} s", b as f64 / 1000.0));
        }
        if s.running() {
            parts.push(format!("{} running", s.containers_running));
        }
        if let Some(free) = s.disk_free_bytes {
            parts.push(format!("{} free", bytes(free)));
        }
        ui.label(RichText::new(parts.join(" · ")).color(self.theme.text_muted));
        if let Some(e) = &s.last_error {
            ui.label(RichText::new("⚠").color(self.theme.warning)).on_hover_text(e);
        }
        let acting = self.busy.iter().any(|b| b.contains("CodeCraft engine"));
        let stopped = matches!(s.state.as_str(), "stopped" | "failed");
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui
                .add_enabled(installed && !acting && s.daemon_pid.is_some(), egui::Button::new("Shut Down"))
                .on_hover_text("Stop the VM and the engine daemon; nothing starts it until the next Start")
                .clicked()
            {
                self.confirm = Some(Confirm {
                    title: "Shut down the CodeCraft engine?".into(),
                    body: vec![
                        format!("{} running container(s) will stop.", s.containers_running),
                        "Volumes and images are kept. Docker commands fail until the engine is started again.".into(),
                    ],
                    op: Op::Engine(EngineOp::Shutdown),
                    button: "Shut Down".into(),
                    typed_required: None,
                    typed: String::new(),
                });
            }
            if ui
                .add_enabled(installed && !acting && s.running(), egui::Button::new("Stop"))
                .on_hover_text("Stop the VM (the next Docker command boots it again)")
                .clicked()
            {
                if s.containers_running > 0 {
                    self.confirm = Some(Confirm {
                        title: "Stop the CodeCraft engine?".into(),
                        body: vec![format!("{} running container(s) will stop. Volumes are kept.", s.containers_running)],
                        op: Op::Engine(EngineOp::Stop),
                        button: "Stop".into(),
                        typed_required: None,
                        typed: String::new(),
                    });
                } else {
                    self.run(Op::Engine(EngineOp::Stop));
                }
            }
            if ui.add_enabled(installed && !acting && (stopped || s.state.is_empty()), egui::Button::new("Start")).clicked() {
                self.run(Op::Engine(EngineOp::Start));
            }
            if acting {
                ui.add(egui::Spinner::new());
            }
        });
    }

    fn disk_banner(&mut self, ui: &mut Ui) {
        let Some(s) = self.engine.clone() else { return };
        let critical = s.disk_guard == "critical" || !s.disk_stopped_containers.is_empty();
        let accent = if critical { self.theme.error } else { self.theme.warning };
        egui::Frame::new()
            .fill(accent.gamma_multiply(0.22))
            .stroke(Stroke::new(1.0, accent))
            .inner_margin(egui::Margin::symmetric(10, 6))
            .corner_radius(4.0)
            .show(ui, |ui| {
                ui.horizontal_wrapped(|ui| {
                    let head = if critical { "Disk space critical" } else { "Disk space low" };
                    ui.label(RichText::new(format!("⚠ {head}")).strong().color(accent));
                    if let Some(free) = s.disk_free_bytes {
                        let mut t = format!("{} free", bytes(free));
                        if s.disk_stop_free_bytes > 0 {
                            t.push_str(&format!(" (containers stop below {})", bytes(s.disk_stop_free_bytes)));
                        }
                        ui.label(t);
                    }
                    if let Some(m) = &s.disk_guard_message {
                        ui.label(m);
                    }
                });
                if !s.disk_stopped_containers.is_empty() {
                    ui.label(format!(
                        "Stopped to protect volume data: {}",
                        s.disk_stopped_containers.iter().take(20).cloned().collect::<Vec<_>>().join(", ")
                    ));
                }
                ui.horizontal(|ui| {
                    let acting = self.busy.iter().any(|b| b.contains("disk guard") || b.contains("maintenance"));
                    if !s.disk_stopped_containers.is_empty() {
                        let enough = s.disk_resume_free_bytes == 0 || s.disk_free_bytes.is_none_or(|f| f >= s.disk_resume_free_bytes);
                        let hint = if enough {
                            "Restart exactly the containers the disk guard stopped".to_string()
                        } else {
                            format!("Free up space first: resuming needs {} free", bytes(s.disk_resume_free_bytes))
                        };
                        if ui.add_enabled(!acting, egui::Button::new("Resume")).on_hover_text(hint).clicked() {
                            self.run(Op::Engine(EngineOp::DiskResume));
                        }
                    }
                    if critical && !s.running() && ui.add_enabled(!acting, egui::Button::new("Start in Maintenance Mode"))
                        .on_hover_text("Boot the engine without starting containers, so images and the build cache can be pruned")
                        .clicked()
                    {
                        self.run(Op::Engine(EngineOp::StartLowDisk));
                    }
                    if ui.button("Free Up Space…").on_hover_text("Show images (largest first) and prune options").clicked() {
                        self.tab = Tab::Images;
                    }
                });
            });
    }

    fn tabs(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            for t in Tab::ALL {
                let count = match t {
                    Tab::Containers => Some(self.containers.len()),
                    Tab::Images => Some(self.images.len()),
                    Tab::Volumes => Some(self.volumes.len()),
                    Tab::Networks => Some(self.networks.len()),
                    Tab::Events => Some(self.events.len()),
                    Tab::Migrate => None,
                };
                let text = match count {
                    Some(n) if self.loaded || t == Tab::Events => format!("{} {n}", t.name()),
                    _ => t.name().to_string(),
                };
                if ui.selectable_label(self.tab == t, text).clicked() {
                    self.tab = t;
                }
            }
        });
    }

    fn status_bar(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            if let Some(b) = self.busy.last() {
                ui.add(egui::Spinner::new().size(12.0));
                ui.label(format!("{b}…"));
            } else if let Some((err, m)) = self.messages.last() {
                let c = if *err { self.theme.error } else { self.theme.text_muted };
                ui.label(RichText::new(m).color(c));
            }
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let running = self.containers.iter().filter(|c| model::is_running(c)).count();
                let (cpu, mem) = self.stats.totals();
                if self.loaded {
                    ui.label(
                        RichText::new(format!(
                            "{running} running of {} · watched: {} CPU, {}",
                            self.containers.len(),
                            percent(cpu),
                            bytes(mem)
                        ))
                        .color(self.theme.text_muted),
                    );
                }
            });
        });
    }

    fn not_ready(&self, ui: &mut Ui) -> bool {
        let text = match &self.conn {
            Conn::None => "No container engine found. Install the CodeCraft engine, or start OrbStack or Docker Desktop.",
            Conn::EngineStopped => "The CodeCraft engine is stopped. Start it from the header to see its containers.",
            Conn::Down(_) if !self.loaded => "The engine does not answer; retrying…",
            Conn::Connecting if !self.loaded => "Loading…",
            _ => return false,
        };
        ui.add_space(20.0);
        ui.vertical_centered(|ui| ui.label(RichText::new(text).color(self.theme.text_muted)));
        true
    }

    fn search(ui: &mut Ui, text: &mut String, hint: &str) {
        ui.add(egui::TextEdit::singleline(text).hint_text(hint).desired_width(220.0));
        if !text.is_empty() && ui.small_button("✕").on_hover_text("Clear").clicked() {
            text.clear();
        }
    }

    /// One fixed-height row; `None` when it is scrolled out of view (nothing is laid out).
    fn row<R>(ui: &mut Ui, selected: bool, hover: Color32, sel: Color32, add: impl FnOnce(&mut Ui) -> R) -> Option<(R, egui::Response)> {
        let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), ROW_H), Sense::click());
        if !ui.is_rect_visible(rect) {
            return None;
        }
        if selected {
            ui.painter().rect_filled(rect, 2.0, sel);
        } else if ui.rect_contains_pointer(rect) {
            ui.painter().rect_filled(rect, 2.0, hover);
        }
        // A child that does not grow the list: a row never widens the rows below it.
        let inner = rect.shrink2(vec2(4.0, 0.0));
        let mut child = ui.new_child(UiBuilder::new().max_rect(inner).layout(Layout::left_to_right(Align::Center)));
        child.set_clip_rect(inner.intersect(ui.clip_rect()));
        // Clicks on the row's text select the row (text selection would swallow them).
        child.style_mut().interaction.selectable_labels = false;
        let r = add(&mut child);
        Some((r, resp))
    }

    fn cell(ui: &mut Ui, width: f32, add: impl FnOnce(&mut Ui)) {
        let w = width.min(ui.available_width()).max(0.0);
        ui.allocate_ui_with_layout(vec2(w, ROW_H), Layout::left_to_right(Align::Center), |ui| {
            ui.set_min_width(w);
            ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
            add(ui);
        });
    }

    fn sparkline(&self, ui: &mut Ui, points: &Ring<f32>, size: Vec2, floor: f32) {
        let (rect, _) = ui.allocate_exact_size(size, Sense::hover());
        if points.len() < 2 {
            return;
        }
        let max = points.iter().copied().fold(floor, f32::max).max(f32::EPSILON);
        let n = (points.cap().max(2) - 1) as f32;
        let offset = points.cap().saturating_sub(points.len()) as f32;
        let pts: Vec<egui::Pos2> = points
            .iter()
            .enumerate()
            .map(|(i, v)| {
                let x = rect.left() + (offset + i as f32) / n * rect.width();
                let y = rect.bottom() - (v.max(0.0) / max).min(1.0) * rect.height();
                egui::pos2(x, y)
            })
            .collect();
        ui.painter().add(egui::Shape::line(pts, Stroke::new(1.2, self.theme.accent)));
    }

    fn state_color(&self, state: &str) -> Color32 {
        match state {
            "running" => self.theme.success,
            "paused" | "restarting" | "created" => self.theme.warning,
            "dead" => self.theme.error,
            _ => self.theme.text_muted,
        }
    }

    fn containers_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::search(ui, &mut self.filter, "Filter by name, image or project");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(self.may_use_socket(), egui::Button::new("Prune Stopped…")).clicked() {
                    let stopped = self.containers.iter().filter(|c| !model::is_running(c)).count();
                    self.confirm = Some(Confirm {
                        title: "Remove all stopped containers?".into(),
                        body: vec![
                            format!("{stopped} stopped container(s) will be removed."),
                            "Their named volumes are kept.".into(),
                        ],
                        op: Op::Prune(Prune::Containers),
                        button: "Remove Stopped Containers".into(),
                        typed_required: None,
                        typed: String::new(),
                    });
                }
            });
        });
        if self.not_ready(ui) {
            return;
        }
        if self.containers.is_empty() {
            ui.label(RichText::new("No containers.").color(self.theme.text_muted));
            return;
        }
        let groups = model::group(&self.containers, &self.filter);
        let mut actions: Vec<Op> = Vec::new();
        let mut confirm: Option<Confirm> = None;
        let mut select: Option<String> = None;
        let mut collapse: Option<String> = None;
        egui::ScrollArea::vertical().id_salt("containers").auto_shrink([false, false]).show(ui, |ui| {
            for g in &groups {
                let key = g.project.clone().unwrap_or_default();
                let id = ui.make_persistent_id(("group", &key));
                let open = ui.ctx().data(|d| d.get_temp::<bool>(id)).unwrap_or(true);
                ui.horizontal(|ui| {
                    let arrow = if open { "⏷" } else { "⏵" };
                    if ui.add(egui::Button::new(RichText::new(format!("{arrow} {}", g.title())).strong()).frame(false)).clicked() {
                        collapse = Some(key.clone());
                    }
                    ui.label(RichText::new(format!("{} of {} running", g.running, g.members.len())).color(self.theme.text_muted));
                    if g.project.is_some() {
                        let names: Vec<(String, String, bool)> = g
                            .members
                            .iter()
                            .filter_map(|&i| self.containers.get(i))
                            .map(|c| (c.id.clone(), c.name.clone(), model::is_running(c)))
                            .collect();
                        if g.running < g.members.len() && ui.small_button("Start All").clicked() {
                            for (id, name, running) in &names {
                                if !running {
                                    actions.push(Op::Container { id: id.clone(), name: name.clone(), action: "start" });
                                }
                            }
                        }
                        if g.running > 0 && ui.small_button("Stop All").clicked() {
                            for (id, name, running) in &names {
                                if *running {
                                    actions.push(Op::Container { id: id.clone(), name: name.clone(), action: "stop" });
                                }
                            }
                        }
                    }
                });
                if !open {
                    continue;
                }
                for &i in &g.members {
                    let Some(c) = self.containers.get(i) else { continue };
                    let running = model::is_running(c);
                    let selected = self.selected_container.as_deref() == Some(c.id.as_str());
                    let live = self.stats.get(&c.id);
                    let shown = Self::row(ui, selected, self.theme.hover, self.theme.list_selection, |ui| {
                        Self::cell(ui, 12.0, |ui| self.dot(ui, self.state_color(&c.state)));
                        let name_w = (ui.available_width() - 790.0).max(120.0);
                        Self::cell(ui, name_w, |ui| {
                            let service = model::label(c, model::SERVICE_LABEL);
                            ui.label(RichText::new(service.unwrap_or(&c.name)).strong()).on_hover_text(&c.name);
                            ui.label(RichText::new(&c.image).color(self.theme.text_muted).small()).on_hover_text(&c.image);
                        });
                        Self::cell(ui, 120.0, |ui| {
                            ui.label(RichText::new(&c.status).color(self.state_color(&c.state)).small());
                        });
                        Self::cell(ui, 58.0, |ui| {
                            ui.label(live.filter(|_| running).map(|l| percent(l.stats.cpu_percent)).unwrap_or_default());
                        });
                        Self::cell(ui, 70.0, |ui| {
                            ui.label(live.filter(|_| running).map(|l| bytes(l.stats.mem_used)).unwrap_or_default())
                                .on_hover_text(live.map(|l| format!("{} of {} ({})", bytes(l.stats.mem_used), bytes(l.stats.mem_limit), percent(l.stats.mem_percent()))).unwrap_or_default());
                        });
                        Self::cell(ui, 66.0, |ui| {
                            if let Some(l) = live.filter(|_| running) {
                                self.sparkline(ui, &l.cpu, vec2(60.0, 16.0), 5.0);
                            }
                        })
                        ;
                        Self::cell(ui, 150.0, |ui| {
                            if let Some(l) = live.filter(|_| running) {
                                ui.label(RichText::new(format!("net {}", rate_text(l.net_rx_rate + l.net_tx_rate))).small())
                                    .on_hover_text(format!("received {} · sent {}", rate_text(l.net_rx_rate), rate_text(l.net_tx_rate)));
                                ui.label(RichText::new(format!("io {}", rate_text(l.blk_read_rate + l.blk_write_rate))).small())
                                    .on_hover_text(format!("read {} · written {}", rate_text(l.blk_read_rate), rate_text(l.blk_write_rate)));
                            }
                        });
                        Self::cell(ui, 90.0, |ui| {
                            for p in model::http_ports(c).into_iter().take(3) {
                                let r = ui.link(RichText::new(p.to_string()).small().color(self.theme.link)).on_hover_text(format!("Open {}", model::port_url(p)));
                                if r.clicked() {
                                    ui.ctx().open_url(egui::OpenUrl::new_tab(model::port_url(p)));
                                }
                            }
                        });
                        let mut act = None;
                        Self::cell(ui, 150.0, |ui| {
                            if running {
                                if ui.small_button("Stop").clicked() {
                                    act = Some("stop");
                                }
                                if ui.small_button("Restart").clicked() {
                                    act = Some("restart");
                                }
                            } else if ui.small_button("Start").clicked() {
                                act = Some("start");
                            }
                            ui.menu_button("More", |ui| {
                                if ui.button("Logs").clicked() {
                                    act = Some("logs");
                                    ui.close();
                                }
                                if c.state == "paused" {
                                    if ui.button("Resume").clicked() {
                                        act = Some("unpause");
                                        ui.close();
                                    }
                                } else if running && ui.button("Pause").clicked() {
                                    act = Some("pause");
                                    ui.close();
                                }
                                if running && ui.button("Kill").clicked() {
                                    act = Some("kill");
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button("Copy ID").clicked() {
                                    ui.ctx().copy_text(c.id.clone());
                                    ui.close();
                                }
                                ui.separator();
                                if ui.button(RichText::new("Remove…").color(self.theme.error)).clicked() {
                                    act = Some("remove");
                                    ui.close();
                                }
                            });
                        });
                        act
                    });
                    let Some((act, resp)) = shown else { continue };
                    if running {
                        self.visible_running.insert(c.id.clone());
                    }
                    if resp.clicked() {
                        select = Some(c.id.clone());
                    }
                    match act {
                        Some("logs") => select = Some(c.id.clone()),
                        Some("remove") => confirm = Some(remove_container_confirm(c)),
                        Some(a @ ("start" | "stop" | "restart" | "pause" | "unpause")) => {
                            actions.push(Op::Container { id: c.id.clone(), name: c.name.clone(), action: a })
                        }
                        Some("kill") => {
                            confirm = Some(Confirm {
                                title: format!("Kill {}?", c.name),
                                body: vec!["The container gets SIGKILL: no chance to flush data or shut down cleanly.".into()],
                                op: Op::Container { id: c.id.clone(), name: c.name.clone(), action: "kill" },
                                button: "Kill".into(),
                                typed_required: None,
                                typed: String::new(),
                            })
                        }
                        _ => {}
                    }
                }
                ui.add_space(4.0);
            }
        });
        if let Some(key) = collapse {
            let id = ui.make_persistent_id(("group", &key));
            ui.ctx().data_mut(|d| {
                let open = d.get_temp::<bool>(id).unwrap_or(true);
                d.insert_temp(id, !open);
            });
        }
        for a in actions {
            self.run(a);
        }
        if confirm.is_some() {
            self.confirm = confirm;
        }
        if let Some(id) = select {
            self.open_details(&id);
        }
    }

    /// Select a container and follow its log.
    pub fn open_details(&mut self, id: &str) {
        if self.selected_container.as_deref() == Some(id) && self.log.is_some() {
            return;
        }
        self.selected_container = Some(id.to_string());
        let name = self.containers.iter().find(|c| c.id == id).map(|c| c.name.clone()).unwrap_or_default();
        self.log = self.backend.open_log(id).map(|v| (v, LogView::new(id, &name)));
    }

    fn close_details(&mut self) {
        self.selected_container = None;
        self.backend.close_log();
        self.log = None;
    }

    fn docker_program(&self) -> String {
        if self.on_engine()
            && let Some(h) = &self.backend.home
        {
            let p = h.root.join("bin").join("docker");
            if p.is_file() {
                return p.display().to_string();
            }
        }
        "docker".into()
    }

    fn details(&mut self, ui: &mut Ui) {
        let Some(id) = self.selected_container.clone() else { return };
        let Some(c) = self.containers.iter().find(|c| c.id == id).cloned() else {
            self.close_details();
            return;
        };
        ui.horizontal(|ui| {
            self.dot(ui, self.state_color(&c.state));
            ui.heading(&c.name);
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.button("✕").on_hover_text("Close").clicked() {
                    self.close_details();
                }
            });
        });
        if self.selected_container.is_none() {
            return;
        }
        egui::Grid::new("facts").num_columns(2).spacing([12.0, 2.0]).show(ui, |ui| {
            let mut fact = |k: &str, v: String| {
                ui.label(RichText::new(k).color(self.theme.text_muted));
                ui.label(v);
                ui.end_row();
            };
            fact("Image", c.image.clone());
            fact("Status", c.status.clone());
            fact("ID", short_id(&c.id).to_string());
            if let Some(p) = model::label(&c, model::PROJECT_LABEL) {
                fact("Project", p.to_string());
            }
            if !c.ports.is_empty() {
                fact("Ports", c.ports.iter().map(|p| p.display()).collect::<Vec<_>>().join(", "));
            }
            if !c.volumes.is_empty() {
                fact("Volumes", c.volumes.join(", "));
            }
        });
        if let Some(l) = self.stats.get(&c.id).filter(|_| model::is_running(&c)) {
            ui.add_space(4.0);
            egui::Grid::new("live").num_columns(3).spacing([10.0, 2.0]).show(ui, |ui| {
                let rows = [
                    ("CPU", percent(l.stats.cpu_percent), &l.cpu, 5.0),
                    ("Memory", format!("{} / {}", bytes(l.stats.mem_used), bytes(l.stats.mem_limit)), &l.mem, 1.0),
                    ("Network", format!("↓ {} ↑ {}", rate_text(l.net_rx_rate), rate_text(l.net_tx_rate)), &l.net, 1024.0),
                    ("Block I/O", format!("r {} w {}", rate_text(l.blk_read_rate), rate_text(l.blk_write_rate)), &l.blk, 1024.0),
                ];
                for (k, v, hist, floor) in rows {
                    ui.label(RichText::new(k).color(self.theme.text_muted));
                    ui.label(v);
                    self.sparkline(ui, hist, vec2(140.0, 18.0), floor);
                    ui.end_row();
                }
            });
            ui.label(RichText::new(format!("{} processes", l.stats.pids)).color(self.theme.text_muted).small());
        }
        ui.horizontal(|ui| {
            let running = model::is_running(&c);
            if running {
                let socket = self.endpoint().map(|e| e.socket.clone()).unwrap_or_default();
                let cmd = model::exec_command(&self.docker_program(), &socket, &c.name);
                if ui.button("Open Shell in Terminal").on_hover_text(&cmd).clicked() {
                    let r = open_terminal(&cmd);
                    match r {
                        Ok(()) => self.say(false, format!("Opened a shell in {}", c.name)),
                        Err(e) => self.say(true, e),
                    }
                }
                if ui.button("Copy Shell Command").on_hover_text(&cmd).clicked() {
                    ui.ctx().copy_text(cmd);
                    self.say(false, "Copied the shell command");
                }
            }
        });
        ui.separator();
        self.log_view(ui);
    }

    fn log_view(&mut self, ui: &mut Ui) {
        let theme = self.theme.clone();
        let Some((_, log)) = &mut self.log else {
            ui.label(RichText::new("No log (no engine connection).").color(theme.text_muted));
            return;
        };
        ui.horizontal(|ui| {
            ui.label(RichText::new("Log").strong());
            ui.checkbox(&mut log.follow, "Follow");
            Self::search(ui, &mut log.search, "Search the log");
            if ui.small_button("Copy").clicked() {
                let t = log.text();
                ui.ctx().copy_text(t);
            }
            if ui.small_button("Clear").clicked() {
                log.lines.clear();
            }
        });
        let shown = log.visible().len();
        let mut info = format!("{shown} of {} lines", log.lines.len());
        if log.lines.dropped > 0 {
            info.push_str(&format!(" ({} older dropped)", log.lines.dropped));
        }
        if !log.live {
            info.push_str(match &log.error {
                Some(_) => " · stream ended with an error",
                None => " · ended",
            });
        }
        ui.label(RichText::new(info).color(theme.text_muted).small()).on_hover_text(log.error.clone().unwrap_or_default());
        let row_h = ui.text_style_height(&egui::TextStyle::Monospace);
        let follow = log.follow;
        let idx: Vec<usize> = log.visible().to_vec();
        egui::ScrollArea::both()
            .id_salt("log")
            .auto_shrink([false, false])
            .stick_to_bottom(follow)
            .show_rows(ui, row_h, idx.len(), |ui, range| {
                for i in range {
                    let Some(line) = idx.get(i).and_then(|&j| log.lines.get(j)) else { continue };
                    let color = if line.stderr { theme.console_stderr } else { theme.text_editor };
                    ui.add(egui::Label::new(RichText::new(&line.text).monospace().color(color)).extend());
                }
            });
    }

    fn images_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::search(ui, &mut self.filter, "Filter by tag");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                let enabled = self.may_use_socket();
                if ui.add_enabled(enabled, egui::Button::new("Prune Build Cache…")).clicked() {
                    self.confirm = Some(prune_confirm(Prune::BuildCache, self.disk.as_ref().map(|d| d.build_cache)));
                }
                if ui.add_enabled(enabled, egui::Button::new("Prune Dangling…")).clicked() {
                    self.confirm = Some(prune_confirm(Prune::Images, None));
                }
                if let Some(d) = &self.disk {
                    ui.label(RichText::new(format!("layers {} · build cache {}", bytes(d.layers_size), bytes(d.build_cache))).color(self.theme.text_muted));
                }
            });
        });
        if self.not_ready(ui) {
            return;
        }
        let users = model::image_users(&self.containers);
        let needle = self.filter.trim().to_lowercase();
        let mut rows: Vec<&ImageSummary> = self
            .images
            .iter()
            .filter(|im| needle.is_empty() || im.tags.iter().any(|t| t.to_lowercase().contains(&needle)) || im.id.contains(&needle))
            .collect();
        rows.sort_by_key(|im| std::cmp::Reverse(im.size));
        let mut confirm = None;
        egui::ScrollArea::vertical().id_salt("images").auto_shrink([false, false]).show(ui, |ui| {
            for im in rows {
                let label = im.tags.first().cloned().unwrap_or_else(|| format!("<none> {}", short_id(&im.id)));
                let used: &[String] = users.get(&im.id).map(Vec::as_slice).unwrap_or(&[]);
                Self::row(ui, false, self.theme.hover, self.theme.list_selection, |ui| {
                    let w = (ui.available_width() - 470.0).max(160.0);
                    Self::cell(ui, w, |ui| {
                        ui.label(RichText::new(&label).strong()).on_hover_text(im.tags.join("\n"));
                        if im.tags.len() > 1 {
                            ui.label(RichText::new(format!("+{}", im.tags.len() - 1)).color(self.theme.text_muted).small());
                        }
                    });
                    Self::cell(ui, 110.0, |ui| {
                        ui.label(RichText::new(short_id(&im.id)).monospace().color(self.theme.text_muted));
                    });
                    Self::cell(ui, 80.0, |ui| {
                        ui.label(bytes(im.size));
                    });
                    Self::cell(ui, 180.0, |ui| {
                        if used.is_empty() {
                            ui.label(RichText::new("unused").color(self.theme.text_muted));
                        } else {
                            ui.label(format!("used by {}", used.len())).on_hover_text(used.join("\n"));
                        }
                    });
                    Self::cell(ui, ui.available_width(), |ui| {
                        if ui.small_button("Remove…").clicked() {
                            confirm = Some(Confirm {
                                title: format!("Remove image {label}?"),
                                body: if used.is_empty() {
                                    vec!["Its layers are deleted unless another image shares them.".into()]
                                } else {
                                    vec![
                                        format!("Used by {} container(s): {}.", used.len(), used.join(", ")),
                                        "The engine refuses while containers use it; remove them first.".into(),
                                    ]
                                },
                                op: Op::RemoveImage { id: im.id.clone(), label: label.clone(), force: false },
                                button: "Remove Image".into(),
                                typed_required: None,
                                typed: String::new(),
                            });
                        }
                    });
                });
            }
        });
        if confirm.is_some() {
            self.confirm = confirm;
        }
    }

    fn volumes_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::search(ui, &mut self.filter, "Filter by name");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(self.may_use_socket(), egui::Button::new(RichText::new("Prune Unused Volumes…").color(self.theme.error))).clicked() {
                    let users = model::volume_users(&self.containers);
                    let unused: Vec<String> = self.volumes.iter().filter(|v| !users.contains_key(&v.name)).map(|v| v.name.clone()).collect();
                    let mut c = prune_confirm(Prune::Volumes, None);
                    c.body.insert(0, format!("{} volume(s) not used by any container: {}", unused.len(), unused.iter().take(30).cloned().collect::<Vec<_>>().join(", ")));
                    self.confirm = Some(c);
                }
                if self.disk.is_none() && self.loaded {
                    ui.add(egui::Spinner::new());
                    ui.label(RichText::new("measuring sizes…").color(self.theme.text_muted));
                }
            });
        });
        if self.not_ready(ui) {
            return;
        }
        let users = model::volume_users(&self.containers);
        let sizes: HashMap<&str, (Option<u64>, Option<u64>)> =
            self.disk.iter().flat_map(|d| d.volumes.iter()).map(|v| (v.name.as_str(), (v.size, v.ref_count))).collect();
        let needle = self.filter.trim().to_lowercase();
        let mut rows: Vec<&VolumeSummary> =
            self.volumes.iter().filter(|v| needle.is_empty() || v.name.to_lowercase().contains(&needle)).collect();
        rows.sort_by(|a, b| {
            let s = |v: &VolumeSummary| sizes.get(v.name.as_str()).and_then(|x| x.0).unwrap_or(0);
            s(b).cmp(&s(a)).then_with(|| a.name.cmp(&b.name))
        });
        let mut confirm = None;
        egui::ScrollArea::vertical().id_salt("volumes").auto_shrink([false, false]).show(ui, |ui| {
            for v in rows {
                let used: &[String] = users.get(&v.name).map(Vec::as_slice).unwrap_or(&[]);
                let (size, refs) = sizes.get(v.name.as_str()).copied().unwrap_or((None, None));
                let in_use = !used.is_empty() || refs.is_some_and(|r| r > 0);
                Self::row(ui, false, self.theme.hover, self.theme.list_selection, |ui| {
                    let w = (ui.available_width() - 420.0).max(160.0);
                    Self::cell(ui, w, |ui| {
                        ui.label(RichText::new(short_name(&v.name)).strong()).on_hover_text(format!("{}\n{}", v.name, v.mountpoint));
                    });
                    Self::cell(ui, 70.0, |ui| {
                        ui.label(RichText::new(&v.driver).color(self.theme.text_muted));
                    });
                    Self::cell(ui, 90.0, |ui| {
                        ui.label(size.map(bytes).unwrap_or_else(|| "–".into()));
                    });
                    Self::cell(ui, 170.0, |ui| {
                        if used.is_empty() {
                            ui.label(RichText::new(if in_use { "in use" } else { "unused" }).color(self.theme.text_muted));
                        } else {
                            ui.label(used.join(", ")).on_hover_text(used.join("\n"));
                        }
                    });
                    Self::cell(ui, ui.available_width(), |ui| {
                        let b = ui
                            .add_enabled(!in_use, egui::Button::new(RichText::new("Delete…").color(self.theme.error)).small())
                            .on_disabled_hover_text("In use: remove the containers that mount it first");
                        if b.clicked() {
                            confirm = Some(Confirm {
                                title: "Delete this volume and all its data?".into(),
                                body: vec![
                                    format!("Volume: {}", v.name),
                                    format!("Size: {}", size.map(bytes).unwrap_or_else(|| "unknown".into())),
                                    "This permanently deletes the data in it. It cannot be undone.".into(),
                                    "Type the volume's name to confirm.".into(),
                                ],
                                op: Op::RemoveVolume { name: v.name.clone() },
                                button: "Delete Volume".into(),
                                typed_required: Some(v.name.clone()),
                                typed: String::new(),
                            });
                        }
                    });
                });
            }
        });
        if confirm.is_some() {
            self.confirm = confirm;
        }
    }

    fn networks_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::search(ui, &mut self.filter, "Filter by name");
            ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                if ui.add_enabled(self.may_use_socket(), egui::Button::new("Prune Unused…")).clicked() {
                    self.confirm = Some(prune_confirm(Prune::Networks, None));
                }
            });
        });
        if self.not_ready(ui) {
            return;
        }
        let needle = self.filter.trim().to_lowercase();
        let mut confirm = None;
        let rows: Vec<&NetworkSummary> =
            self.networks.iter().filter(|n| needle.is_empty() || n.name.to_lowercase().contains(&needle)).collect();
        egui::ScrollArea::vertical().id_salt("networks").auto_shrink([false, false]).show(ui, |ui| {
            for n in rows {
                Self::row(ui, false, self.theme.hover, self.theme.list_selection, |ui| {
                    let w = (ui.available_width() - 380.0).max(160.0);
                    Self::cell(ui, w, |ui| {
                        ui.label(RichText::new(&n.name).strong());
                    });
                    Self::cell(ui, 90.0, |ui| {
                        ui.label(&n.driver);
                    });
                    Self::cell(ui, 70.0, |ui| {
                        ui.label(RichText::new(&n.scope).color(self.theme.text_muted));
                    });
                    Self::cell(ui, 120.0, |ui| {
                        ui.label(RichText::new(short_id(&n.id)).monospace().color(self.theme.text_muted));
                    });
                    Self::cell(ui, ui.available_width(), |ui| {
                        let builtin = matches!(n.name.as_str(), "bridge" | "host" | "none");
                        if ui.add_enabled(!builtin, egui::Button::new("Remove…").small()).on_disabled_hover_text("Built in").clicked() {
                            confirm = Some(Confirm {
                                title: format!("Remove network {}?", n.name),
                                body: vec!["Containers connected to it must be disconnected first.".into()],
                                op: Op::RemoveNetwork { id: n.id.clone(), name: n.name.clone() },
                                button: "Remove Network".into(),
                                typed_required: None,
                                typed: String::new(),
                            });
                        }
                    });
                });
            }
        });
        if confirm.is_some() {
            self.confirm = confirm;
        }
    }

    fn events_tab(&mut self, ui: &mut Ui) {
        ui.horizontal(|ui| {
            Self::search(ui, &mut self.events_filter, "Filter events");
            if ui.button("Clear").clicked() {
                self.events.clear();
            }
            let state = if self.backend.events_running() { "following" } else { "not connected" };
            ui.label(RichText::new(format!("{state} · newest first · last {EVENTS_KEPT} kept")).color(self.theme.text_muted));
        });
        let needle = self.events_filter.trim().to_lowercase();
        let rows: Vec<&EventRow> = self
            .events
            .iter()
            .rev()
            .filter(|r| {
                needle.is_empty()
                    || [&r.event.kind, &r.event.action, &r.event.name, &r.event.id].iter().any(|s| s.to_lowercase().contains(&needle))
            })
            .collect();
        if rows.is_empty() {
            ui.label(RichText::new("No events yet. Engine events (start, stop, pull, …) appear here as they happen.").color(self.theme.text_muted));
            return;
        }
        let now = SystemTime::now();
        egui::ScrollArea::vertical().id_salt("events").auto_shrink([false, false]).show_rows(ui, ROW_H, rows.len(), |ui, range| {
            for r in rows.get(range).unwrap_or_default() {
                ui.horizontal(|ui| {
                    let age = now.duration_since(r.at).map(|d| format!("{} ago", duration(d.as_secs()))).unwrap_or_else(|_| "now".into());
                    Self::cell(ui, 90.0, |ui| {
                        ui.label(RichText::new(age).color(self.theme.text_muted));
                    });
                    Self::cell(ui, 80.0, |ui| {
                        ui.label(&r.event.kind);
                    });
                    Self::cell(ui, 140.0, |ui| {
                        ui.label(RichText::new(&r.event.action).strong());
                    });
                    let name = if r.event.name.is_empty() { short_id(&r.event.id).to_string() } else { r.event.name.clone() };
                    ui.label(name).on_hover_text(&r.event.id);
                });
            }
        });
    }

    fn migrate_tab(&mut self, ui: &mut Ui) {
        let theme = self.theme.clone();
        let installed = self.backend.home.as_ref().is_some_and(Home::installed);
        ui.heading("Migrate from OrbStack or Docker Desktop");
        ui.label(
            "Copies images, volumes, networks and containers from another engine into the CodeCraft engine. \
             The source is only read (nothing in it is changed or removed). Migrated containers are created \
             but not started. Re-running is safe: finished items are skipped.",
        );
        if !installed {
            ui.label(RichText::new("The CodeCraft engine is not installed, so there is nowhere to migrate to.").color(theme.warning));
            return;
        }
        let sources: Vec<String> = self
            .endpoints
            .iter()
            .filter(|e| e.context && Some(&e.socket) != self.engine_sock.as_ref())
            .map(|e| e.name.clone())
            .collect();
        let busy = self.migration.busy();
        ui.horizontal(|ui| {
            ui.label("From");
            ui.add_enabled_ui(!busy, |ui| {
                egui::ComboBox::from_id_salt("migrate-from").selected_text(self.migration.source.clone()).show_ui(ui, |ui| {
                    for s in &sources {
                        ui.selectable_value(&mut self.migration.source, s.clone(), s);
                    }
                });
            });
            if ui.add_enabled(!busy, egui::Button::new("Check What Would Be Migrated")).on_hover_text("A dry run: reads the source, changes nothing").clicked() {
                self.migration.restart();
                self.migration.phase = Phase::Planning;
                let (stop, project) = self.migration.options();
                let src = self.migration.source.clone();
                if let Err(e) = self.backend.migrate(migrate::args(&src, Phase::Planning, stop, &project)) {
                    self.migration.messages.push((true, e));
                    self.migration.phase = Phase::Failed;
                }
            }
            if busy {
                ui.add(egui::Spinner::new());
                if ui.button("Cancel").on_hover_text("Stop now; running it again resumes").clicked() {
                    self.backend.cancel_migration();
                }
            }
        });
        ui.add_enabled_ui(!busy, |ui| {
            ui.horizontal(|ui| {
                ui.label("Only Compose project");
                ui.add(egui::TextEdit::singleline(&mut self.migration.project).hint_text("all").desired_width(160.0));
            });
            ui.checkbox(
                &mut self.migration.stop_source,
                "Stop source containers that use a volume being copied (they are stopped, never removed)",
            );
        });
        if let Some(plan) = self.migration.plan.clone() {
            ui.separator();
            ui.horizontal_wrapped(|ui| {
                ui.label(RichText::new(format!("{} items", plan.items.len())).strong());
                ui.label(format!("about {} to copy", bytes(plan.estimated_bytes)));
                if let Some(free) = plan.host_free_bytes {
                    ui.label(format!("· {} free on this Mac", bytes(free)));
                }
                if plan.ok {
                    ui.label(RichText::new("· ready").color(theme.success));
                }
            });
            if let Some(r) = &plan.refusal {
                ui.label(RichText::new(format!("Cannot migrate: {r}")).color(theme.error));
            }
            if !plan.to_stop.is_empty() {
                let names = plan.to_stop.iter().take(30).cloned().collect::<Vec<_>>().join(", ");
                let hint = if self.migration.stop_source {
                    format!("These running containers in {} will be stopped (not removed) for the copy: {names}", self.migration.source)
                } else {
                    format!(
                        "{} running container(s) in {} use volumes to copy: {names}. Tick \"Stop source containers…\" \
                         (or narrow to one project) and check again.",
                        plan.to_stop.len(),
                        self.migration.source
                    )
                };
                ui.label(RichText::new(hint).color(theme.warning));
            }
            if self.migration.plan_outdated() {
                ui.label(RichText::new("The options changed: check again before migrating.").color(theme.warning));
            }
            egui::ScrollArea::vertical().id_salt("plan").max_height(220.0).auto_shrink([false, true]).show(ui, |ui| {
                egui::Grid::new("plan-grid").striped(true).num_columns(5).spacing([14.0, 2.0]).show(ui, |ui| {
                    for h in ["Kind", "Name", "Action", "Size", "Note"] {
                        ui.label(RichText::new(h).color(theme.text_muted));
                    }
                    ui.end_row();
                    for it in plan.items.iter().take(2000) {
                        ui.label(&it.kind);
                        ui.label(&it.name);
                        let c = match it.action.as_str() {
                            "blocked" => theme.error,
                            "skip" => theme.text_muted,
                            _ => theme.text,
                        };
                        ui.label(RichText::new(&it.action).color(c));
                        ui.label(it.size_bytes.map(bytes).unwrap_or_default());
                        let note = if it.project.is_empty() { it.reason.clone() } else { format!("{} {}", it.project, it.reason).trim().to_string() };
                        ui.label(RichText::new(note).color(theme.text_muted));
                        ui.end_row();
                    }
                });
            });
            if matches!(self.migration.phase, Phase::Planned | Phase::Finished | Phase::Failed) && plan.ok {
                let label = format!(
                    "I want to copy {} item(s) ({}) into the CodeCraft engine",
                    self.migration.work_items(),
                    bytes(plan.estimated_bytes)
                );
                ui.checkbox(&mut self.migration.confirmed, label);
                if ui.add_enabled(self.migration.can_migrate(), egui::Button::new(RichText::new("Migrate Now").strong())).clicked() {
                    let src = self.migration.source.clone();
                    let (stop, project) = self.migration.options();
                    self.migration.phase = Phase::Migrating;
                    self.migration.summary = None;
                    self.migration.finished = 0;
                    self.migration.failed = 0;
                    if let Err(e) = self.backend.migrate(migrate::args(&src, Phase::Migrating, stop, &project)) {
                        self.migration.messages.push((true, e));
                        self.migration.phase = Phase::Failed;
                    }
                }
            }
        }
        if self.migration.phase == Phase::Migrating {
            ui.separator();
            ui.label(format!("{} of {} items finished", self.migration.finished, self.migration.work_items()));
            if let Some(cur) = &self.migration.current {
                let text = format!(
                    "{} {}: {}{} · {}",
                    cur.kind,
                    cur.name,
                    bytes(cur.bytes),
                    cur.total.map(|t| format!(" of {}", bytes(t))).unwrap_or_default(),
                    rate_text(cur.rate as f64)
                );
                match cur.fraction() {
                    Some(f) => ui.add(egui::ProgressBar::new(f).text(text)),
                    None => ui.label(text),
                };
            }
        }
        if let Some(sum) = self.migration.summary.clone() {
            ui.separator();
            let color = if sum.ok { theme.success } else { theme.error };
            ui.label(
                RichText::new(format!(
                    "{}: {} done, {} skipped, {} failed, {} copied in {}",
                    if sum.ok { "Migration finished" } else { "Migration finished with problems" },
                    sum.done,
                    sum.skipped,
                    sum.failed,
                    bytes(sum.bytes),
                    duration(sum.secs as u64)
                ))
                .color(color),
            );
            if !sum.stopped_source_containers.is_empty() {
                ui.label(format!("Stopped in the source: {}", sum.stopped_source_containers.join(", ")));
            }
            ui.horizontal(|ui| {
                ui.label("After you stop the old engine, give migrated containers their restart policies back:");
                if ui.add_enabled(!busy, egui::Button::new("Restore Restart Policies")).clicked() {
                    self.migration.phase = Phase::Restoring;
                    if let Err(e) = self.backend.migrate(migrate::args("", Phase::Restoring, false, "")) {
                        self.migration.messages.push((true, e));
                        self.migration.phase = Phase::Failed;
                    }
                }
            });
        }
        if !self.migration.messages.is_empty() {
            ui.separator();
            egui::ScrollArea::vertical().id_salt("migrate-log").stick_to_bottom(true).auto_shrink([false, false]).show(ui, |ui| {
                for (err, m) in self.migration.messages.iter() {
                    ui.label(RichText::new(m).color(if *err { theme.error } else { theme.text_muted }).monospace());
                }
            });
        }
    }

    fn confirm_dialog(&mut self, ctx: &egui::Context) {
        let Some(c) = &mut self.confirm else { return };
        let mut decided: Option<bool> = None;
        let error = self.theme.error;
        let modal = egui::Modal::new(egui::Id::new("confirm")).show(ctx, |ui| {
            ui.set_max_width(460.0);
            ui.heading(&c.title);
            ui.add_space(6.0);
            for line in &c.body {
                ui.label(line);
            }
            if let Op::RemoveContainer { force, volumes, .. } = &mut c.op {
                ui.add_space(4.0);
                ui.checkbox(force, "Stop it first if it is running");
                ui.checkbox(volumes, RichText::new("Also delete its anonymous volumes (their data is lost)").color(error));
            }
            if let Some(req) = &c.typed_required {
                ui.add_space(4.0);
                ui.add(egui::TextEdit::singleline(&mut c.typed).hint_text(req.as_str()).desired_width(f32::INFINITY));
            }
            ui.add_space(8.0);
            ui.horizontal(|ui| {
                let ready = c.ready();
                if ui.add_enabled(ready, egui::Button::new(RichText::new(&c.button).color(error).strong())).clicked() {
                    decided = Some(true);
                }
                if ui.button("Cancel").clicked() {
                    decided = Some(false);
                }
            });
        });
        if modal.should_close() && decided.is_none() {
            decided = Some(false);
        }
        match decided {
            Some(true) => {
                if let Some(c) = self.confirm.take() {
                    self.run(c.op);
                }
            }
            Some(false) => self.confirm = None,
            None => {}
        }
    }
}

fn short_name(name: &str) -> String {
    // Anonymous volumes are 64 hex digits.
    if name.len() == 64 && name.bytes().all(|b| b.is_ascii_hexdigit()) { format!("{}… (anonymous)", name.get(..12).unwrap_or(name)) } else { name.to_string() }
}

fn remove_container_confirm(c: &ContainerSummary) -> Confirm {
    let running = model::is_running(c);
    let mut body = vec![format!("Container {} ({}) will be removed.", c.name, c.image)];
    if !c.volumes.is_empty() {
        body.push(format!("Named volumes are kept: {}.", c.volumes.join(", ")));
    }
    if running {
        body.push("It is running.".into());
    }
    Confirm {
        title: format!("Remove {}?", c.name),
        body,
        op: Op::RemoveContainer { id: c.id.clone(), name: c.name.clone(), force: running, volumes: false },
        button: "Remove Container".into(),
        typed_required: None,
        typed: String::new(),
    }
}

fn prune_confirm(what: Prune, size: Option<u64>) -> Confirm {
    let mut body = vec![format!("All {} will be removed.", prune_noun(what))];
    if let Some(s) = size {
        body.push(format!("About {} is freed.", bytes(s)));
    }
    let typed_required = match what {
        Prune::Volumes => {
            body.push("Their data is permanently deleted. Type \"delete\" to confirm.".into());
            Some("delete".to_string())
        }
        _ => None,
    };
    Confirm {
        title: format!("Prune {}?", prune_noun(what)),
        body,
        op: Op::Prune(what),
        button: "Prune".into(),
        typed_required,
        typed: String::new(),
    }
}

impl eframe::App for MonitorApp {
    fn ui(&mut self, ui: &mut Ui, _frame: &mut eframe::Frame) {
        MonitorApp::ui(self, ui);
    }

    fn on_exit(&mut self) {
        self.backend.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ep(name: &str, sock: &str) -> Endpoint {
        Endpoint { name: name.into(), product: endpoint::product_of(Path::new(sock)), socket: sock.into(), context: true }
    }

    #[test]
    fn endpoint_choice() {
        let found = vec![ep("orbstack", "/u/.orbstack/run/docker.sock"), ep("codecraft", "/u/.codecraft/engine/docker.sock")];
        let ours = Path::new("/u/.codecraft/engine/docker.sock");
        let (_, sel) = choose_endpoint(found.clone(), None, None, Some(ours));
        assert_eq!(sel, Some(1), "the CodeCraft engine by default");
        let (_, sel) = choose_endpoint(found.clone(), None, Some("orbstack"), Some(ours));
        assert_eq!(sel, Some(0));
        let (_, sel) = choose_endpoint(found.clone(), Some(Path::new("/u/.orbstack/run/docker.sock")), None, Some(ours));
        assert_eq!(sel, Some(0), "--socket wins over everything");
        let (eps, sel) = choose_endpoint(found.clone(), Some(Path::new("/tmp/other.sock")), Some("orbstack"), None);
        assert_eq!((sel, eps[0].name.as_str(), eps.len()), (Some(0), "custom", 3));
        let (_, sel) = choose_endpoint(found.clone(), None, Some("missing"), None);
        assert_eq!(sel, Some(0), "unknown names fall back to the first");
        assert_eq!(choose_endpoint(Vec::new(), None, None, None).1, None);
        // An engine home elsewhere (CODECRAFT_ENGINE_HOME) is offered when its socket exists.
        let dir = tempfile::tempdir().unwrap();
        let sock = dir.path().join("docker.sock");
        std::fs::write(&sock, "").unwrap();
        let (eps, sel) = choose_endpoint(found, None, None, Some(&sock));
        assert_eq!((eps.len(), sel), (3, Some(2)));
    }

    #[test]
    fn confirmations() {
        let c = prune_confirm(Prune::Volumes, None);
        assert!(!c.ready(), "pruning volumes needs a typed confirmation");
        let mut c2 = c.clone();
        c2.typed = " delete ".into();
        assert!(c2.ready());
        assert!(prune_confirm(Prune::Images, Some(10)).ready());
        let mut web = ContainerSummary { id: "1".into(), name: "web".into(), state: "running".into(), ..Default::default() };
        web.volumes = vec!["data".into()];
        let r = remove_container_confirm(&web);
        assert!(matches!(r.op, Op::RemoveContainer { force: true, volumes: false, .. }), "volumes are never deleted by default");
        assert!(r.body.iter().any(|l| l.contains("data")));
        assert_eq!(short_name(&"a".repeat(64)), "aaaaaaaaaaaa… (anonymous)");
        assert_eq!(short_name("pgdata"), "pgdata");
        assert_eq!(Tab::parse("volumes"), Some(Tab::Volumes));
        assert_eq!(Tab::parse("nope"), None);
    }
}
