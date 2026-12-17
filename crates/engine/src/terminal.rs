//! Terminal sessions (PTY + emulator) behind the Terminal tool window. OWNED BY the terminal track.
//!
//! Each tab is a [`codecraft_term::Terminal`]: a login shell (or a program such as `claude`) on a
//! PTY, started in the project root with the IDE server's environment, so `claude` run there
//! connects to CodeCraft. Output is parsed on background threads; [`pump`] takes a fresh
//! [`Screen`] snapshot for each tab whose output changed.
//!
//! Shell and Claude Code tabs are part of the project's saved session ([`snapshot`]/[`restore`]):
//! their names, working directories, own command histories and earlier output come back, each
//! with a fresh shell, when the project opens again, and a Claude Code session that ran in a tab
//! is resumed there ([`crate::terminal_shell`]). The
//! directory follows `cd` through OSC 7 reports and, for shells that don't send them, a
//! background look at the shell process every [`CWD_POLL`].

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crossbeam_channel::Receiver;
use serde::Serialize;
use serde_json::{Value, json};

use codecraft_term::{ExitInfo, Palette, Screen, SharedPalette, SharedWaker, TermConfig, TermEvent, Terminal};
use codecraft_workspace::{AgentSnapshot, ClaudeSnapshot, MAX_TERMINALS, TerminalKind, TerminalSnapshot, ToolWindowId};

use crate::terminal_agents::{self as agents, Agent, AgentSession};
use crate::terminal_remote::{self as remote_int, RemoteClaude};
use crate::terminal_shell as shell_int;
use crate::{CommandError, Effect, Session};

/// Open tabs are capped so a runaway script or agent cannot fork shells without bound.
pub const MAX_TABS: usize = 32;
/// How often the shells' working directories are read while tabs are open.
pub const CWD_POLL: Duration = Duration::from_secs(5);
/// How often the Claude Code sessions of the remote tabs are read back from their host.
pub const REMOTE_POLL: Duration = Duration::from_secs(10);

/// Inherited variables a CodeCraft terminal must not pass on: another terminal's or IDE's
/// identity (CodeCraft sets its own), and Claude Code's nesting marker (a CodeCraft terminal is
/// a fresh top-level terminal, not a child of the Claude Code session that may have started us).
const ENV_REMOVE: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_ENTRYPOINT",
    codecraft_mcp::ENV_PORT,
    codecraft_mcp::ENV_ENABLE,
    "FORCE_CODE_TERMINAL",
    "TERM_SESSION_ID",
    "ITERM_SESSION_ID",
    "ITERM_PROFILE",
    "TMUX",
    "TMUX_PANE",
    "VSCODE_INJECTION",
    "VSCODE_GIT_IPC_HANDLE",
];

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub enum TabStatus {
    Running,
    Exited(ExitInfo),
}

/// A finished lookup of the remote tabs' sessions (`None`: the host did not answer).
/// A remote lookup's answer: the Claude Code records, and the other agents' sessions (with
/// whether the process still runs).
type RemotePoll = Option<(Vec<(String, RemoteClaude)>, Vec<(String, AgentSession, bool)>)>;
/// A local lookup's answer: each tab's agent session (`None`: none found yet).
type AgentPoll = Vec<(String, Option<AgentSession>)>;

pub struct TerminalTab {
    /// Stable id (the `tab` param of `terminal.*` commands).
    pub id: u64,
    /// "Local", "Claude Code", the command, or a name given with `terminal.rename`.
    pub name: String,
    /// The name was given by the user (`terminal.rename`, `terminal.new {title}`): it is shown
    /// even when the program sets a title, so a renamed tab keeps its name.
    pub renamed: bool,
    /// The title the program set (OSC 0/2), shown instead of an automatic `name` while set.
    pub osc_title: Option<String>,
    /// The start directory, updated by OSC 7 reports.
    pub cwd: PathBuf,
    /// The command line it runs (`None` for the login shell).
    pub command: Option<String>,
    pub remote: bool,
    /// Stable across restarts: the tab's own command history and saved output are kept under it.
    pub key: String,
    /// The tab runs Claude Code itself (Open Claude Code in Terminal).
    pub claude: bool,
    /// The Claude Code session the tab was started with (`--session-id`/`--resume`), until the
    /// session hook reports the current one.
    pub claude_session: Option<String>,
    pub status: TabStatus,
    /// The latest snapshot of the visible grid (refreshed by `pump`).
    pub screen: Screen,
    /// Bumped whenever `screen` is replaced (a painted pane is redrawn only when it changes).
    pub screen_seq: u64,
    /// Set by the bell; cleared when the tab is shown.
    pub bell: bool,
    /// A remote tab whose SSH connection was lost: what the session snapshot keeps of it, taken
    /// at that moment (the host may say the agent stopped later: it died with the connection).
    pub(crate) lost: Option<TerminalSnapshot>,
    pub term: Terminal,
}

impl TerminalTab {
    pub fn title(&self) -> &str {
        if self.renamed {
            return &self.name;
        }
        self.osc_title.as_deref().map(str::trim).filter(|t| !t.is_empty()).unwrap_or(&self.name)
    }

    pub fn alive(&self) -> bool {
        self.status == TabStatus::Running
    }

    /// Re-read the screen from the emulator now (after scrolling or selecting).
    pub fn refresh(&mut self) {
        if let Some(screen) = self.term.try_screen() {
            self.screen = screen;
            self.screen_seq = self.screen_seq.wrapping_add(1);
        }
    }

    pub(crate) fn info(&self, active: bool) -> Value {
        let (code, signal) = match &self.status {
            TabStatus::Running => (None, None),
            TabStatus::Exited(i) => (i.code, i.signal.clone()),
        };
        json!({
            "tab": self.id,
            "title": self.title(),
            "renamed": self.renamed,
            "cwd": self.cwd,
            "command": self.command,
            "alive": self.alive(),
            "exitCode": code,
            "signal": signal,
            "active": active,
        })
    }
}

pub struct TerminalState {
    pub tabs: Vec<TerminalTab>,
    /// Index of the active tab.
    pub active: usize,
    /// Alt/Option sends Meta (ESC prefix) instead of composing characters.
    pub alt_is_meta: bool,
    /// The shell (RustRover's Settings › Terminal › Shell path); default `$SHELL`.
    pub shell: Option<String>,
    /// The program `terminal.openClaude` runs; default `claude` on the enriched `PATH`.
    pub claude_program: Option<PathBuf>,
    pub scrollback: usize,
    /// The UI should focus the terminal (a tab was just opened).
    pub focus_requested: bool,
    /// The UI should start editing this tab's name in place (`terminal.rename` without `title`).
    pub rename_requested: Option<u64>,
    next_id: u64,
    waker: SharedWaker,
    palette: SharedPalette,
    /// Tabs being terminated in the background.
    closing: Vec<Receiver<()>>,
    /// A working-directory lookup running in the background, and when the last one started.
    cwd_poll: Option<Receiver<Vec<(u32, PathBuf)>>>,
    cwd_polled: Option<Instant>,
    /// The Claude Code sessions of remote tabs as the host last reported them (by tab key), and
    /// the lookup running in the background (`None` inside: the host did not answer, the last
    /// report stays).
    remote_claude: std::collections::HashMap<String, RemoteClaude>,
    /// The other agents' sessions of remote tabs as the host last reported them (by tab key),
    /// with whether the process still ran.
    remote_agents: std::collections::HashMap<String, (AgentSession, bool)>,
    /// The other agents' sessions of local tabs (by tab key), and the lookup running in the
    /// background.
    local_agents: std::collections::HashMap<String, AgentSession>,
    agent_poll: Option<Receiver<AgentPoll>>,
    agent_polled: Option<Instant>,
    remote_poll: Option<Receiver<RemotePoll>>,
    remote_polled: Option<Instant>,
    /// How often that lookup runs.
    pub remote_poll_every: Duration,
    /// Where tab histories, saved output and Claude Code session records go (default:
    /// `terminals/` in the config directory, in sessions with background services only).
    pub data_dir: Option<PathBuf>,
    /// Extra environment for every tab (tests point `HOME` at a temporary directory).
    pub env: Vec<(String, String)>,
    /// Remote tabs reopened after a lost connection (by key): how many times in a row, and when
    /// last, so a tab that keeps failing is left alone.
    revived: std::collections::HashMap<String, (u32, Instant)>,
    /// The shell integration directory written this session.
    pub(crate) installed: Option<PathBuf>,
}

impl Default for TerminalState {
    fn default() -> Self {
        Self {
            tabs: Vec::new(),
            active: 0,
            alt_is_meta: false,
            shell: None,
            claude_program: None,
            scrollback: 10_000,
            focus_requested: false,
            rename_requested: None,
            next_id: 1,
            waker: SharedWaker::default(),
            palette: SharedPalette::default(),
            closing: Vec::new(),
            cwd_poll: None,
            cwd_polled: None,
            remote_claude: std::collections::HashMap::new(),
            remote_agents: std::collections::HashMap::new(),
            local_agents: std::collections::HashMap::new(),
            agent_poll: None,
            agent_polled: None,
            remote_poll: None,
            remote_polled: None,
            remote_poll_every: REMOTE_POLL,
            data_dir: None,
            env: Vec::new(),
            revived: std::collections::HashMap::new(),
            installed: None,
        }
    }
}

impl TerminalState {
    /// Called from background threads when a terminal's screen changed (the UI repaints).
    pub fn set_waker(&self, waker: codecraft_term::Waker) {
        *self.waker.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = Some(waker.clone());
        // Output may have arrived before the panel installed its first callback.
        waker();
    }

    /// The theme's colours, for programs that query them (OSC 4/10/11).
    pub fn set_palette(&self, palette: Palette) {
        *self.palette.write().unwrap_or_else(std::sync::PoisonError::into_inner) = palette;
    }

    pub fn active_tab(&self) -> Option<&TerminalTab> {
        self.tabs.get(self.active)
    }

    pub fn active_tab_mut(&mut self) -> Option<&mut TerminalTab> {
        self.tabs.get_mut(self.active)
    }

    pub fn index_of(&self, id: u64) -> Option<usize> {
        self.tabs.iter().position(|t| t.id == id)
    }

    /// Whether processes are still being terminated.
    pub fn closing(&self) -> bool {
        !self.closing.is_empty()
    }

    /// A path printed in a tab (`src/main.rs`, `~/x.rs`, `/abs/y.rs`) resolved against the tab's
    /// directory, then `root`; only existing files.
    pub fn resolve_path(&self, tab: usize, raw: &str, root: Option<&Path>) -> Option<PathBuf> {
        let expanded = match raw.strip_prefix("~/") {
            Some(rest) => PathBuf::from(std::env::var_os("HOME")?).join(rest),
            None => PathBuf::from(raw),
        };
        if expanded.is_absolute() {
            return expanded.is_file().then(|| crate::normalize_path(&expanded));
        }
        let cwd = self.tabs.get(tab).map(|t| t.cwd.clone());
        [cwd, root.map(Path::to_path_buf)]
            .into_iter()
            .flatten()
            .map(|base| base.join(&expanded))
            .find(|p| p.is_file())
            .map(|p| crate::normalize_path(&p))
    }

    fn close_index(&mut self, index: usize) -> bool {
        if index >= self.tabs.len() {
            return false;
        }
        let mut tab = self.tabs.remove(index);
        self.closing.push(tab.term.terminate());
        if self.active > index || self.active >= self.tabs.len() {
            self.active = self.active.saturating_sub(1);
        }
        true
    }
}

/// What `terminal.new` starts.
#[derive(Clone, Debug, Default)]
pub(crate) struct NewTab {
    pub cwd: Option<PathBuf>,
    /// A program to run directly (with `args`), or a command line for the shell (`args: None`).
    pub command: Option<String>,
    pub args: Option<Vec<String>>,
    pub title: Option<String>,
    /// `title` is the user's name for the tab (kept when the program sets a title).
    pub renamed: bool,
    /// Open without selecting the tab, showing the tool window or taking focus (session restore).
    pub background: bool,
    /// Extra environment (e.g. an enriched `PATH`).
    pub env: Vec<(String, String)>,
    /// The tab's key (a restored tab's); default: a new one.
    pub key: Option<String>,
    /// `command` is Claude Code, started with this session.
    pub claude: Option<String>,
    /// Text shown above the program's output (a restored tab's earlier output).
    pub preface: Option<String>,
    /// A saved local Claude session must resume on its original machine.
    pub local_shell: bool,
}

fn default_cwd(s: &Session) -> PathBuf {
    s.project_root().or_else(|| std::env::var_os("HOME").map(PathBuf::from)).unwrap_or_else(|| PathBuf::from("/"))
}

/// The shell: the configured one; in sessions without background services (tests, the CLI),
/// plain `/bin/sh` instead of the user's login shell and its startup files.
fn shell(s: &Session) -> Option<String> {
    s.terminal.shell.clone().or_else(|| (!s.lsp_enabled).then(|| "/bin/sh".to_string()))
}

/// Open a Terminal tab running `program args…` directly (e.g. `ssh host`, `docker exec -it c sh`).
/// Returns the tab id. Used by the Docker and SSH tracks (M11).
pub fn open_command(
    s: &mut Session,
    title: &str,
    program: &str,
    args: &[String],
    cwd: Option<PathBuf>,
) -> Result<u64, CommandError> {
    open(
        s,
        NewTab {
            cwd,
            command: Some(program.to_string()),
            args: Some(args.to_vec()),
            title: Some(title.to_string()),
            ..NewTab::default()
        },
    )
}

/// Open a tab; returns its id. Shows the Terminal tool window and asks the UI to focus it.
pub(crate) fn open(s: &mut Session, new: NewTab) -> Result<u64, CommandError> {
    if s.terminal.tabs.len() >= MAX_TABS {
        return Err(CommandError::Failed(format!("too many terminal tabs (at most {MAX_TABS})")));
    }
    let cwd = new.cwd.clone().unwrap_or_else(|| default_cwd(s));
    let remote_shell = !new.local_shell && new.command.is_none() && s.remote.project.is_some();
    if !remote_shell && !cwd.is_dir() {
        return Err(CommandError::Failed(format!("not a directory: {}", cwd.display())));
    }
    let shell = shell(s);
    let key = new.key.clone().filter(|k| shell_int::valid_id(k)).unwrap_or_else(shell_int::new_key);
    let integration = if !remote_shell && (new.command.is_none() || new.claude.is_some()) { shell_int::install(s) } else { None };
    let mut extra_env = Vec::new();
    let mut shell_program = None;
    if let Some(integration) = &integration {
        if new.command.is_none() {
            let resolved = codecraft_term::default_shell(shell.as_deref());
            let launch = shell_int::shell_launch(s, integration, &resolved, &key);
            shell_program = launch.program;
            extra_env = launch.env;
        } else {
            extra_env = shell_int::common_env(s, integration, &key);
            // Claude Code is the tab's program: the hook records "the program" (no pid), and a
            // `claude` run inside it is not tracked.
            extra_env.push((shell_int::ENV_CLAUDE_PID.into(), "0".into()));
        }
    }
    let (mut program, mut args) = match (&new.command, &new.args) {
        (None, _) => match shell_program {
            Some((program, args)) => (Some(program), args),
            None => (None, Vec::new()),
        },
        (Some(program), Some(args)) => (Some(program.clone()), args.clone()),
        // A command line runs in the user's login shell, so their PATH and aliases apply.
        (Some(line), None) => {
            let sh = codecraft_term::default_shell(shell.as_deref());
            (Some(sh), vec!["-l".into(), "-i".into(), "-c".into(), line.clone()])
        }
    };
    // Keep command=None in the tab model so shell snapshots restore through this same path.
    if remote_shell {
        let project = s.remote.project.clone().ok_or_else(|| CommandError::Failed("remote project closed".into()))?;
        let server = crate::deployment::server(s, &project.server)?;
        let opts = s.remote.ssh_options(&project.server);
        args = codecraft_remote::command::ssh_interactive(&server, &opts).map_err(crate::remote::failed)?;
        args.insert(0, "-tt".into());
        let rel = s.project_root().and_then(|root| codecraft_remote::deploy::rel_path(&root, &cwd)).unwrap_or_default();
        let directory = if s.project_root().is_some_and(|root| cwd.starts_with(root)) {
            codecraft_remote::command::join(&project.remote, &rel)
        } else { cwd.to_string_lossy().into_owned() };
        // Sessions that keep terminal files get the per-tab history and Claude Code tracking on
        // the host too; the others (tests, the CLI) the plain login shell.
        let script = if shell_int::data_dir(s).is_some() {
            remote_int::launch_script(&key, &directory)
        } else {
            format!("cd {} || exit 1; exec \"${{SHELL:-/bin/sh}}\" -l", codecraft_remote::quote::quote_path(&directory))
        };
        args.push(codecraft_remote::quote::sh_c(&script));
        program = Some(opts.program);
        extra_env.clear();
    }
    let mut env = s.ide.env_for_child();
    env.extend(new.env.iter().cloned());
    env.extend(s.terminal.env.iter().cloned());
    if let Some(integration) = &integration {
        // The `claude` shim first on PATH (the integration's rc files put it first again after
        // the user's own startup files).
        let path = env
            .iter()
            .rev()
            .find(|(k, _)| k == "PATH")
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var("PATH").ok())
            .unwrap_or_default();
        let bin = integration.bin().to_string_lossy().into_owned();
        env.retain(|(k, _)| k != "PATH");
        env.push(("PATH".into(), if path.is_empty() { bin } else { format!("{bin}:{path}") }));
    }
    env.extend(extra_env.into_iter().filter(|(k, _)| k != "PATH"));
    let cfg = TermConfig {
        program,
        args,
        shell,
        cwd: if remote_shell { s.project_root() } else { Some(cwd.clone()) },
        env,
        env_remove: ENV_REMOVE.iter().map(|k| (*k).to_string()).collect(),
        cols: 80,
        rows: 24,
        scrollback: s.terminal.scrollback,
        preface: new.preface.clone(),
    };
    let term = Terminal::spawn(cfg, s.terminal.waker.clone(), s.terminal.palette.clone())
        .map_err(|e| CommandError::Failed(e.to_string()))?;
    let id = s.terminal.next_id;
    s.terminal.next_id += 1;
    let title = new.title.as_deref().map(str::trim).filter(|t| !t.is_empty());
    let renamed = new.renamed && title.is_some();
    let remote_title = s.remote.project.as_ref().filter(|_| remote_shell).map(|p| format!("SSH: {}", p.destination));
    let name = unique_name(s, title.or(remote_title.as_deref()), new.command.as_deref());
    let screen = term.screen();
    s.terminal.tabs.push(TerminalTab {
        id,
        name,
        renamed,
        osc_title: None,
        cwd,
        command: new.command.clone(),
        remote: remote_shell,
        key,
        claude: new.claude.is_some(),
        claude_session: new.claude.clone().filter(|c| !c.is_empty()),
        status: TabStatus::Running,
        screen,
        screen_seq: 0,
        bell: false,
        lost: None,
        term,
    });
    if !new.background {
        s.terminal.active = s.terminal.tabs.len() - 1;
        s.terminal.focus_requested = true;
        s.ws.layout.show(ToolWindowId::Terminal);
    }
    Ok(id)
}

/// Rename a tab; a blank `title` goes back to the automatic name (and the program's title).
pub(crate) fn rename(s: &mut Session, index: usize, title: &str) {
    let title: String = title.trim().chars().take(100).collect();
    let Some(tab) = s.terminal.tabs.get_mut(index) else { return };
    if !title.is_empty() {
        tab.name = title;
        tab.renamed = true;
        return;
    }
    tab.name.clear();
    tab.renamed = false;
    let command = tab.command.clone();
    let name = unique_name(s, None, command.as_deref());
    if let Some(tab) = s.terminal.tabs.get_mut(index) {
        tab.name = name;
    }
}

/// RustRover names shell tabs "Local", "Local (2)", …; commands are named after the program.
fn unique_name(s: &Session, title: Option<&str>, command: Option<&str>) -> String {
    let base = match (title, command) {
        (Some(t), _) => t.chars().take(100).collect(),
        (None, None) => "Local".to_string(),
        (None, Some(c)) => {
            let first = c.split_whitespace().next().unwrap_or(c);
            Path::new(first).file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| first.to_string())
        }
    };
    let taken = |n: &str| s.terminal.tabs.iter().any(|t| t.name == n);
    if !taken(&base) {
        return base;
    }
    (2..).map(|i| format!("{base} ({i})")).find(|n| !taken(n)).unwrap_or(base)
}

/// Close a tab (killing its processes in the background). Closing the last tab hides the tool
/// window, like RustRover.
pub(crate) fn close(s: &mut Session, index: usize) -> bool {
    if let Some((key, remote)) = s.terminal.tabs.get(index).map(|t| (t.key.clone(), t.remote)) {
        forget_files(s, &key);
        if remote {
            forget_remote(s, &key);
        }
        s.terminal.remote_claude.remove(&key);
    }
    let closed = s.terminal.close_index(index);
    if closed && s.terminal.tabs.is_empty() {
        s.ws.layout.hide(ToolWindowId::Terminal);
        s.effects.push(Effect::FocusEditor);
    }
    closed
}

/// Drain background events; true if anything changed.
pub(crate) fn pump(s: &mut Session) -> bool {
    let mut changed = false;
    let mut lost = false;
    let mut effects = Vec::new();
    let mapping = s.project_root().zip(s.remote.absolute_root.as_ref()).map(|(root, remote)| codecraft_lsp::path_mapper::RootMapper::new(&root.to_string_lossy(), remote));
    for tab in &mut s.terminal.tabs {
        tab.term.tick();
        for event in tab.term.poll_events() {
            changed = true;
            match event {
                TermEvent::Title(t) => tab.osc_title = Some(t.chars().take(200).collect()),
                TermEvent::ResetTitle => tab.osc_title = None,
                TermEvent::Bell => tab.bell = true,
                TermEvent::Clipboard(text) => effects.push(Effect::CopyToClipboard(text)),
                TermEvent::Cwd(dir) => {
                    let dir = if tab.remote { mapping.as_ref().and_then(|m| m.map_path(&dir.to_string_lossy(), codecraft_lsp::path_mapper::Direction::ToClient)).map(PathBuf::from).unwrap_or(dir) } else { dir };
                    if tab.remote || dir.is_dir() {
                        tab.cwd = dir;
                    }
                }
                TermEvent::Exited(info) => {
                    tab.status = TabStatus::Exited(info);
                    lost |= connection_lost(tab);
                }
            }
        }
        if tab.term.take_dirty() {
            tab.refresh();
            changed = true;
        }
    }
    s.effects.extend(effects);
    if lost {
        let frozen: Vec<(usize, TerminalSnapshot)> = s.terminal.tabs.iter().enumerate()
            .filter(|(_, t)| connection_lost(t) && t.lost.is_none())
            .map(|(i, t)| (i, live_snapshot(s, t)))
            .collect();
        for (i, snapshot) in frozen {
            if let Some(tab) = s.terminal.tabs.get_mut(i) {
                tab.lost = Some(snapshot);
            }
        }
        crate::remote::connection_lost(s, "SSH connection lost: a remote terminal's ssh ended with status 255");
    }
    poll_cwds(s);
    poll_remote(s);
    poll_agents(s);
    let before = s.terminal.closing.len();
    s.terminal.closing.retain(|rx| matches!(rx.try_recv(), Err(crossbeam_channel::TryRecvError::Empty)));
    changed | (before != s.terminal.closing.len())
}

/// Apply a finished working-directory lookup; start the next one every [`CWD_POLL`].
fn poll_cwds(s: &mut Session) {
    if let Some(rx) = &s.terminal.cwd_poll {
        match rx.try_recv() {
            Ok(found) => {
                apply_cwds(&mut s.terminal, &found);
                s.terminal.cwd_poll = None;
            }
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => s.terminal.cwd_poll = None,
        }
    }
    if s.terminal.cwd_polled.is_some_and(|t| t.elapsed() < CWD_POLL) {
        return;
    }
    let pids = shell_pids(&s.terminal);
    if pids.is_empty() {
        return;
    }
    s.terminal.cwd_polled = Some(Instant::now());
    let (tx, rx) = crossbeam_channel::bounded(1);
    let spawned = std::thread::Builder::new().name("term-cwd".into()).spawn(move || {
        let _ = tx.send(codecraft_term::process_cwds(&pids));
    });
    match spawned {
        Ok(_) => s.terminal.cwd_poll = Some(rx),
        Err(e) => log::debug!("cannot start the terminal cwd lookup: {e}"),
    }
}

/// The local tabs whose shell has an agent start record: `(key, record file)`.
fn agent_records(s: &Session) -> Vec<(String, PathBuf)> {
    s.terminal
        .tabs
        .iter()
        .filter(|t| t.command.is_none() && !t.remote && t.alive())
        .filter_map(|t| shell_int::agent_state_file(s, &t.key).filter(|p| p.is_file()).map(|p| (t.key.clone(), p)))
        .collect()
}

/// Where the agents keep their sessions: the tabs' `HOME` (and `CODEX_HOME`).
fn agent_homes(s: &Session) -> (Option<PathBuf>, Option<PathBuf>) {
    let var = |name: &str| {
        s.terminal
            .env
            .iter()
            .rev()
            .find(|(k, _)| k == name)
            .map(|(_, v)| v.clone())
            .or_else(|| std::env::var(name).ok())
            .filter(|v| v.starts_with('/'))
            .map(PathBuf::from)
    };
    (var("HOME"), var("CODEX_HOME"))
}

fn resolve_agents(records: &[(String, PathBuf)], home: Option<&Path>, codex_home: Option<&Path>) -> AgentPoll {
    records
        .iter()
        .map(|(key, path)| (key.clone(), home.and_then(|h| agents::resolve_local(path, h, codex_home))))
        .collect()
}

fn apply_agents(state: &mut TerminalState, found: AgentPoll) {
    for (key, session) in found {
        match session {
            Some(a) => {
                state.local_agents.insert(key, a);
            }
            None => {
                state.local_agents.remove(&key);
            }
        }
    }
    state.local_agents.retain(|k, _| state.tabs.iter().any(|t| t.key == *k));
}

/// Apply a finished lookup of the local tabs' agent sessions; start the next one every
/// [`REMOTE_POLL`] while a tab has run an agent (reading the agents' stores is file I/O).
fn poll_agents(s: &mut Session) {
    if let Some(rx) = &s.terminal.agent_poll {
        match rx.try_recv() {
            Ok(found) => {
                apply_agents(&mut s.terminal, found);
                s.terminal.agent_poll = None;
            }
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => s.terminal.agent_poll = None,
        }
    }
    if s.terminal.agent_polled.is_some_and(|t| t.elapsed() < s.terminal.remote_poll_every) {
        return;
    }
    let records = agent_records(s);
    if records.is_empty() {
        return;
    }
    s.terminal.agent_polled = Some(Instant::now());
    let (home, codex_home) = agent_homes(s);
    let (tx, rx) = crossbeam_channel::bounded(1);
    let spawned = std::thread::Builder::new().name("term-agents".into()).spawn(move || {
        let _ = tx.send(resolve_agents(&records, home.as_deref(), codex_home.as_deref()));
    });
    match spawned {
        Ok(_) => s.terminal.agent_poll = Some(rx),
        Err(e) => log::debug!("cannot start the terminal agent lookup: {e}"),
    }
}

/// Look up the local tabs' agent sessions now (blocking briefly; before a final save).
pub(crate) fn refresh_agents(s: &mut Session) {
    let records = agent_records(s);
    if records.is_empty() {
        return;
    }
    let (home, codex_home) = agent_homes(s);
    let found = resolve_agents(&records, home.as_deref(), codex_home.as_deref());
    apply_agents(&mut s.terminal, found);
}

/// The `ssh` that runs `script` on the remote project's host, when there is a connected one.
fn remote_ssh(s: &mut Session, script: &str) -> Option<(PathBuf, Vec<String>)> {
    let project = s.remote.project.clone()?;
    if project.connection != crate::remote::ConnectionState::Connected {
        return None;
    }
    let server = crate::deployment::server(s, &project.server).ok()?;
    let opts = s.remote.ssh_options(&project.server);
    let args = codecraft_remote::command::ssh_exec(&server, &opts, &codecraft_remote::quote::sh_c(script)).ok()?;
    Some((crate::remote::resolve_program(&opts.program), args))
}

/// Apply a finished lookup of the remote tabs' Claude Code sessions; start the next one every
/// [`TerminalState::remote_poll_every`] while remote tabs are open and the host is connected.
fn poll_remote(s: &mut Session) {
    if let Some(rx) = &s.terminal.remote_poll {
        match rx.try_recv() {
            Ok(found) => {
                if let Some((claude, others)) = found {
                    s.terminal.remote_claude = claude.into_iter().collect();
                    s.terminal.remote_agents = others.into_iter().map(|(k, a, alive)| (k, (a, alive))).collect();
                }
                s.terminal.remote_poll = None;
            }
            Err(crossbeam_channel::TryRecvError::Empty) => return,
            Err(crossbeam_channel::TryRecvError::Disconnected) => s.terminal.remote_poll = None,
        }
    }
    if !s.terminal.tabs.iter().any(|t| t.remote && t.alive()) || shell_int::data_dir(s).is_none() {
        return;
    }
    if s.terminal.remote_polled.is_some_and(|t| t.elapsed() < s.terminal.remote_poll_every) {
        return;
    }
    let Some((program, args)) = remote_ssh(s, &remote_int::poll_script()) else { return };
    s.terminal.remote_polled = Some(Instant::now());
    let (tx, rx) = crossbeam_channel::bounded(1);
    let spawned = std::thread::Builder::new().name("term-remote".into()).spawn(move || {
        let _ = tx.send(
            remote_int::run_ssh(&program, &args).map(|out| (remote_int::parse_poll(&out), agents::parse_poll(&out))),
        );
    });
    match spawned {
        Ok(_) => s.terminal.remote_poll = Some(rx),
        Err(e) => log::debug!("cannot start the remote terminal lookup: {e}"),
    }
}

/// A closed remote tab's history and session record on its host (best effort, in the background).
fn forget_remote(s: &mut Session, key: &str) {
    let Some(script) = remote_int::forget_script(key) else { return };
    let Some((program, args)) = remote_ssh(s, &script) else { return };
    let _ = std::thread::Builder::new().name("term-remote-forget".into()).spawn(move || {
        let _ = remote_int::run_ssh(&program, &args);
    });
}

/// The processes of live shell tabs (the ones a session snapshot keeps).
fn shell_pids(state: &TerminalState) -> Vec<u32> {
    state.tabs.iter().filter(|t| t.command.is_none() && !t.remote && t.alive()).filter_map(|t| t.term.pid()).collect()
}

fn apply_cwds(state: &mut TerminalState, found: &[(u32, PathBuf)]) {
    for tab in &mut state.tabs {
        let Some(pid) = tab.term.pid() else { continue };
        if let Some((_, dir)) = found.iter().find(|(p, _)| *p == pid)
            && dir.is_dir()
        {
            tab.cwd = dir.clone();
        }
    }
}

/// Read the shells' working directories now (blocking briefly; before a final save).
pub(crate) fn refresh_cwds(s: &mut Session) {
    let found = codecraft_term::process_cwds(&shell_pids(&s.terminal));
    apply_cwds(&mut s.terminal, &found);
}

/// The live shell and Claude Code tabs for the session snapshot, and which of them is selected.
/// Tabs running another program (`ssh`, `docker exec`, a command) are not kept: they would run
/// again.
pub fn snapshot(s: &Session) -> (Vec<TerminalSnapshot>, Option<usize>) {
    let mut out = Vec::new();
    let mut active = None;
    for (i, tab) in s.terminal.tabs.iter().enumerate() {
        if !kept(tab) {
            continue;
        }
        if i == s.terminal.active {
            active = Some(out.len());
        }
        out.push(tab_snapshot(s, tab));
    }
    (out, active)
}

/// A session snapshot keeps shells and Claude Code tabs that run (or lost their connection), not
/// other programs.
fn kept(tab: &TerminalTab) -> bool {
    !((tab.command.is_some() && !tab.claude) || !(tab.alive() || connection_lost(tab)))
}

/// The ids of the tabs [`snapshot`] keeps, in its order.
pub(crate) fn snapshot_ids(s: &Session) -> Vec<u64> {
    s.terminal.tabs.iter().filter(|t| kept(t)).map(|t| t.id).collect()
}

/// What a session snapshot keeps of `tab` (for a tab lost with its connection, what it was then).
fn tab_snapshot(s: &Session, tab: &TerminalTab) -> TerminalSnapshot {
    tab.lost.clone().unwrap_or_else(|| live_snapshot(s, tab))
}

fn live_snapshot(s: &Session, tab: &TerminalTab) -> TerminalSnapshot {
    let claude = claude_session(s, tab);
    let agent = if claude.is_none() { agent_session(s, tab) } else { None };
    // A remote tab's session belongs to the directory Claude Code (or the agent) ran in on
    // the host.
    let cwd = match (tab.remote, s.terminal.remote_claude.get(&tab.key), &agent) {
        (true, Some(r), _) if claude.is_some() => r.state.cwd.as_ref().map(PathBuf::from).unwrap_or_else(|| tab.cwd.clone()),
        (true, _, Some(a)) => a.cwd.as_ref().map(PathBuf::from).unwrap_or_else(|| tab.cwd.clone()),
        _ => tab.cwd.clone(),
    };
    TerminalSnapshot {
        key: Some(tab.key.clone()),
        name: tab.renamed.then(|| tab.name.clone()),
        cwd,
        kind: if tab.claude { TerminalKind::ClaudeCode } else { TerminalKind::Shell },
        claude,
        agent: agent.map(|a| AgentSnapshot { agent: a.agent.name().into(), session: a.session }),
        remote: tab.remote,
    }
}

/// `ssh` exits with 255 when the connection fails (the network dropped, the laptop slept, the
/// host rebooted); the remote shell's own exit (`exit`, Ctrl-D) gives its status instead. A
/// remote tab lost that way is kept for the next start, with the session the host last reported
/// running in it, so the agent resumes rather than vanishing at the next autosave.
fn connection_lost(tab: &TerminalTab) -> bool {
    tab.remote && matches!(&tab.status, TabStatus::Exited(info) if info.code == Some(255))
}

/// The Claude Code session running in `tab`: the one its hook reported (for a shell tab, only
/// while that claude process still runs in the tab), else the one a Claude Code tab started with.
fn claude_session(s: &Session, tab: &TerminalTab) -> Option<ClaudeSnapshot> {
    if tab.remote {
        // What the host last reported, while that `claude` ran (its transcript is on the host).
        let r = s.terminal.remote_claude.get(&tab.key).filter(|r| r.alive)?;
        return Some(ClaudeSnapshot { session: r.state.session.clone(), transcript: None });
    }
    let state = shell_int::claude_state_file(s, &tab.key).and_then(|p| shell_int::read_claude_state(&p));
    if tab.claude {
        return match state {
            Some(st) if st.pid.is_none() => Some(ClaudeSnapshot { session: st.session, transcript: st.transcript }),
            _ => tab.claude_session.clone().map(|session| ClaudeSnapshot { session, transcript: None }),
        };
    }
    let st = state?;
    let (shell, pid) = (tab.term.pid()?, st.pid?);
    codecraft_term::runs_under(shell, pid).then_some(ClaudeSnapshot { session: st.session, transcript: st.transcript })
}

/// The other agent's session running in a shell tab: for a remote tab what the host last
/// reported while that process ran; for a local one the last lookup, while the agent's process
/// still runs in the tab.
fn agent_session(s: &Session, tab: &TerminalTab) -> Option<AgentSession> {
    if tab.command.is_some() {
        return None;
    }
    if tab.remote {
        return s.terminal.remote_agents.get(&tab.key).filter(|(_, alive)| *alive).map(|(a, _)| a.clone());
    }
    let a = s.terminal.local_agents.get(&tab.key)?;
    let (shell, pid) = (tab.term.pid()?, a.pid?);
    codecraft_term::runs_under(shell, pid).then(|| a.clone())
}

/// A saved agent session that can be resumed: a known agent and a plain id.
fn resumable_agent(agent: Option<&AgentSnapshot>) -> Option<(Agent, String)> {
    let a = agent?;
    let kind = Agent::from_name(&a.agent)?;
    shell_int::valid_id(&a.session).then(|| (kind, a.session.clone()))
}

/// A saved session that can be resumed: a plain id whose transcript (when known) still exists.
fn resumable(claude: Option<&ClaudeSnapshot>) -> Option<String> {
    let c = claude?;
    (shell_int::valid_id(&c.session) && c.transcript.as_ref().is_none_or(|t| t.is_file())).then(|| c.session.clone())
}

/// Before the final save: keep each shell tab's output (the end of its scrollback) for the next
/// start, and drop the files of tabs that are gone. Tabs running Claude Code keep none: the
/// resumed session shows its conversation itself.
pub(crate) fn save_tab_files(s: &mut Session) {
    let (saved, _) = snapshot(s);
    for tab in &s.terminal.tabs {
        let Some(path) = shell_int::output_file(s, &tab.key) else { continue };
        let keep = !tab.claude
            && tab.command.is_none()
            && saved.iter().any(|t| t.key.as_deref() == Some(tab.key.as_str()) && t.claude.is_none() && t.agent.is_none());
        let text = if keep { shell_int::output_tail(&tab.term.text(true)) } else { String::new() };
        if text.is_empty() {
            let _ = std::fs::remove_file(&path);
            continue;
        }
        if let Some(dir) = path.parent()
            && let Err(e) = std::fs::create_dir_all(dir)
        {
            log::warn!("cannot create {}: {e}", dir.display());
            continue;
        }
        if let Err(e) = codecraft_fs::write_text_file_atomic(&path, &text) {
            log::warn!("cannot save the output of terminal tab {}: {e}", tab.name);
        }
    }
    let keys: Vec<String> = s.terminal.tabs.iter().map(|t| t.key.clone()).collect();
    shell_int::prune(s, &keys);
}

/// Start a shell (or Claude Code) for each saved tab, with its name, in its directory (the
/// project root when the directory is gone), with its own history and earlier output; a Claude
/// Code session that ran in it is resumed (`claude --resume <id>`). Nothing happens when
/// terminals are already open. Returns how many tabs were opened.
#[cfg(test)]
pub(crate) fn restore(s: &mut Session, saved: &[TerminalSnapshot], active: Option<usize>) -> usize {
    restore_ids(s, saved, active).iter().flatten().count()
}

/// [`restore`], with the new tab's id for each saved tab (`None`: not reopened).
pub(crate) fn restore_ids(s: &mut Session, saved: &[TerminalSnapshot], active: Option<usize>) -> Vec<Option<u64>> {
    let mut ids = Vec::new();
    if !s.terminal.tabs.is_empty() {
        return ids;
    }
    let mut opened = 0;
    let mut select = None;
    for (i, tab) in saved.iter().take(MAX_TERMINALS.min(MAX_TABS)).enumerate() {
        let result = reopen(s, tab);
        match result {
            Ok(id) => {
                if active == Some(i) {
                    select = Some(opened);
                }
                opened += 1;
                ids.push(Some(id));
            }
            Err(e) => {
                log::warn!("cannot restore a terminal tab: {e}");
                ids.push(None);
            }
        }
    }
    s.terminal.active = select.unwrap_or(0);
    ids
}

/// Open a tab from its snapshot, resuming the Claude Code or agent session it ran.
fn reopen(s: &mut Session, tab: &TerminalSnapshot) -> Result<u64, CommandError> {
    let name = tab.name.as_deref().map(str::trim).filter(|n| !n.is_empty()).map(|n| n.chars().take(100).collect());
    let renamed = name.is_some();
    let cwd = Some(tab.cwd.clone()).filter(|d| d.is_absolute() && (d.is_dir() || s.remote.project.is_some()));
    let key = tab.key.clone().filter(|k| shell_int::valid_id(k));
    // A remote tab's session is resumed on its host, so only in a remote project.
    let resume = resumable(tab.claude.as_ref()).filter(|_| !tab.remote || s.remote.project.is_some());
    // Another agent's session: resumed in the shell, on the host for a remote tab.
    let agent = resumable_agent(tab.agent.as_ref())
        .filter(|_| resume.is_none() && tab.kind == TerminalKind::Shell)
        .filter(|_| !tab.remote || s.remote.project.is_some());
    let local_shell = (resume.is_some() || agent.is_some()) && !tab.remote;
    let base = NewTab { cwd, title: name, renamed, background: true, key, local_shell, ..NewTab::default() };
    match tab.kind {
        TerminalKind::ClaudeCode => {
            crate::terminal_cmds::claude_tab(s, resume.as_deref(), base).and_then(|new| open(s, new))
        }
        TerminalKind::Shell => {
            let preface = match (&resume, base.key.as_deref().and_then(|k| shell_int::output_file(s, k))) {
                (None, Some(path)) if agent.is_none() => {
                    std::fs::read_to_string(path).ok().and_then(|t| shell_int::output_preface(&t))
                }
                _ => None,
            };
            let opened = open(s, NewTab { preface, ..base });
            if let (Ok(id), Some(session)) = (&opened, &resume)
                && let Some(t) = s.terminal.tabs.iter().find(|t| t.id == *id)
            {
                // Typed into the shell (it reads it once ready), so the tab is back at its
                // prompt when Claude Code exits.
                t.term.send_text(&format!("claude --resume {session}\r"));
            }
            if let (Ok(id), Some((kind, session))) = (&opened, &agent)
                && let Some(t) = s.terminal.tabs.iter().find(|t| t.id == *id)
            {
                t.term.send_text(&format!("{}\r", kind.resume_command(session)));
            }
            opened
        }
    }
}

/// How often in a row a remote tab is reopened after a lost connection before it is left ended
/// (a tab that fails again within [`REVIVE_WINDOW`] counts as the same streak).
const MAX_REVIVES: u32 = 3;
const REVIVE_WINDOW: Duration = Duration::from_secs(120);

/// The SSH connection is back: reopen in place the remote tabs it took down, each resuming the
/// session the host last reported running in it. Returns how many were reopened.
pub(crate) fn revive_lost(s: &mut Session) -> usize {
    let mut revived = 0;
    let lost: Vec<usize> = (0..s.terminal.tabs.len()).filter(|&i| s.terminal.tabs.get(i).is_some_and(connection_lost)).collect();
    for index in lost.into_iter().rev() {
        let Some(tab) = s.terminal.tabs.get(index) else { continue };
        let key = tab.key.clone();
        let streak = match s.terminal.revived.get(&key) {
            Some((n, at)) if at.elapsed() < REVIVE_WINDOW => *n,
            _ => 0,
        };
        if streak >= MAX_REVIVES {
            continue;
        }
        let saved = tab_snapshot(s, tab);
        let was_active = s.terminal.active == index;
        let before = s.terminal.tabs.len();
        match reopen(s, &saved) {
            Ok(_) if s.terminal.tabs.len() == before + 1 => {
                // The new tab takes the old one's place.
                let mut old = s.terminal.tabs.remove(index);
                s.terminal.closing.push(old.term.terminate());
                if let Some(new) = s.terminal.tabs.pop() {
                    s.terminal.tabs.insert(index, new);
                }
                if was_active {
                    s.terminal.active = index;
                }
                s.terminal.revived.insert(key, (streak + 1, Instant::now()));
                revived += 1;
            }
            Ok(_) => {}
            Err(e) => log::warn!("cannot reopen a remote terminal tab: {e}"),
        }
    }
    revived
}

/// A tab the user closed: its history, saved output and session record go too.
fn forget_files(s: &Session, key: &str) {
    for path in [
        shell_int::history_file(s, key),
        shell_int::output_file(s, key),
        shell_int::claude_state_file(s, key),
        shell_int::agent_state_file(s, key),
    ]
        .into_iter()
        .flatten()
    {
        let _ = std::fs::remove_file(path);
    }
}

/// The project is closing: its terminals go with it (the session saved them first).
pub(crate) fn close_all(s: &mut Session) {
    while !s.terminal.tabs.is_empty() {
        s.terminal.close_index(0);
    }
    s.terminal.active = 0;
}

/// Stop background work (window closing): terminate every tab and wait (bounded) until their
/// processes are gone.
pub(crate) fn shutdown(s: &mut Session) {
    while !s.terminal.tabs.is_empty() {
        s.terminal.close_index(0);
    }
    let deadline = Instant::now() + Duration::from_secs(3);
    for rx in std::mem::take(&mut s.terminal.closing) {
        let left = deadline.saturating_duration_since(Instant::now());
        let _ = rx.recv_timeout(left);
    }
}

/// Wait (bounded) for background terminations; for tests.
pub fn wait_closed(s: &mut Session, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    for rx in std::mem::take(&mut s.terminal.closing) {
        let left = deadline.saturating_duration_since(Instant::now());
        if !matches!(rx.recv_timeout(left), Err(crossbeam_channel::RecvTimeoutError::Disconnected)) {
            return false;
        }
    }
    true
}
