//! Command lines for running each agent CLI headless (flags verified against each CLI's `--help`
//! on the development machine: claude 2.1, codex-cli 0.162, grok 1.0.41, agy 1.4.7,
//! prime-agent 0.10.10, dsh 0.3.0-rc.4).
//!
//! MCP servers (CodeCraft's tools) reach each CLI the way it documents: Claude Code
//! `--mcp-config`, Codex `-c mcp_servers.…`, DeepSeek Harness a `--patch` overlay file inserting
//! `dsh-mcp-client` rows ([`prepare`] writes it). Grok's headless mode reads MCP servers only from
//! its config files (`~/.grok/config.toml`, `.grok/config.toml`; its `GROK_CONFIG` overlay may not
//! add servers), Antigravity (`agy`) only from `agy mcp add` and Prime Agent only from
//! `prime-agent mcp add` (neither has a per-run flag), so they get none: the user registers
//! CodeCraft once (`grok mcp add …` / `agy mcp add …` / `prime-agent mcp add …`, printed by
//! CodeCraft) and the job's environment ([`CliRequest::env`]) tells that server which IDE and job
//! it is for.
//!
//! Permissions: Prime Agent's print mode never asks (it has no approval flags), so every run is
//! unattended; DeepSeek Harness keeps its default `workspace-write` sandbox and stops asking with
//! `--approval-policy never`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use crate::backend::{Backend, enriched_path};

/// One headless run.
#[derive(Clone, Debug)]
pub struct CliRequest {
    pub backend: Backend,
    pub program: PathBuf,
    pub prompt: String,
    pub cwd: PathBuf,
    /// Skip every permission prompt (Auto and Review modes).
    pub bypass: bool,
    /// Continue an earlier session (follow-ups).
    pub resume: Option<String>,
    /// Follow up on the most recent session in `cwd` when no session id is known (Grok).
    pub continue_last: bool,
    /// Remove `ANTHROPIC_API_KEY` / `ANTHROPIC_AUTH_TOKEN` so Claude Code uses the subscription
    /// login rather than a (possibly empty) API key.
    pub scrub_api_keys: bool,
    /// MCP servers to give the agent (CodeCraft's tools). Claude Code and Codex take them on the
    /// command line; Grok and Antigravity only through ACP (Ask mode, Grok) or their own config.
    pub mcp_servers: Vec<crate::McpServer>,
    /// Extra environment for the agent process (the IDE's port and the job's tag, for an MCP
    /// server the user registered with the CLI itself).
    pub env: Vec<(String, String)>,
    /// Run the CLI through this program and arguments (a sandbox: `sandbox-exec -p … --`,
    /// `bwrap … --`); the CLI and its arguments follow them.
    pub wrapper: Option<(PathBuf, Vec<String>)>,
}

/// How a backend's headless (Auto/Review) runs get MCP servers.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpSupport {
    /// On the command line (Claude Code, Codex, DeepSeek Harness).
    Flags,
    /// Only from the user's own configuration (Grok, Antigravity, Prime Agent).
    UserConfig,
}

pub fn mcp_support(backend: Backend) -> McpSupport {
    match backend {
        Backend::Claude | Backend::Codex | Backend::DeepSeek => McpSupport::Flags,
        Backend::Grok | Backend::Antigravity | Backend::Prime => McpSupport::UserConfig,
    }
}

/// The DeepSeek Harness patch file for `req`'s MCP servers (`None`: no servers or another CLI).
/// [`prepare`] writes it.
fn dsh_patch_path(req: &CliRequest) -> Option<PathBuf> {
    (req.backend == Backend::DeepSeek && !req.mcp_servers.is_empty())
        .then(|| crate::mcp::dsh_patch_path(&req.mcp_servers))
}

/// Files a request's command line names, written before it is spawned (DeepSeek Harness's MCP
/// patch overlay).
pub fn prepare(req: &CliRequest) -> crate::Result<()> {
    if dsh_patch_path(req).is_some() {
        crate::mcp::write_dsh_patch(&req.mcp_servers).map_err(|e| {
            crate::AgentError::Protocol(format!("cannot write the DeepSeek Harness MCP configuration: {e}"))
        })?;
    }
    Ok(())
}

/// A prompt that no argument parser mistakes for a flag.
fn prompt_arg(p: &str) -> String {
    if p.starts_with('-') { format!(" {p}") } else { p.to_string() }
}

/// The arguments for a request (without the program).
pub fn args(req: &CliRequest) -> Vec<String> {
    let prompt = prompt_arg(&req.prompt);
    let mut a: Vec<String> = Vec::new();
    let mut push = |s: &str| a.push(s.to_string());
    match req.backend {
        Backend::Claude => {
            push("-p");
            push(&prompt);
            push("--output-format");
            push("stream-json");
            push("--verbose");
            if req.bypass {
                push("--dangerously-skip-permissions");
            }
            if let Some(id) = &req.resume {
                push("--resume");
                push(id);
            }
            if !req.mcp_servers.is_empty() {
                push("--mcp-config");
                push(&crate::McpServer::claude_config(&req.mcp_servers));
            }
        }
        Backend::Codex => {
            // Config overrides go before the subcommand (they apply to every subcommand).
            for server in &req.mcp_servers {
                for o in server.codex_overrides() {
                    push(&o);
                }
            }
            push("exec");
            if req.resume.is_some() {
                push("resume");
            }
            push("--json");
            push("--skip-git-repo-check");
            if req.bypass {
                push("--dangerously-bypass-approvals-and-sandbox");
            }
            if let Some(id) = &req.resume {
                push(id);
            }
            push(&prompt);
        }
        Backend::Grok => {
            push("-p");
            push(&prompt);
            if req.bypass {
                push("--always-approve");
            }
            push("--cwd");
            push(&req.cwd.to_string_lossy());
            push("--output-format");
            push("streaming-messages-json");
            if let Some(id) = &req.resume {
                push("--resume");
                push(id);
            } else if req.continue_last {
                push("--continue");
            }
        }
        Backend::Antigravity => {
            push("-p");
            push(&prompt);
            push("--output-format");
            push("stream-json");
            if req.bypass {
                push("--dangerously-skip-permissions");
            }
            if let Some(id) = &req.resume {
                push("--conversation");
                push(id);
            }
        }
        Backend::Prime => {
            // Print mode has no approval prompts, so `bypass` needs no flag.
            push("-p");
            push("--mode");
            push("json");
            push("--cwd");
            push(&req.cwd.to_string_lossy());
            if let Some(id) = &req.resume {
                push("--resume");
                push(id);
            }
            push("--");
            push(&req.prompt);
        }
        Backend::DeepSeek => {
            // Launcher flags first; the first one it doesn't know starts the app's arguments.
            push("--profile");
            push("headless");
            if let Some(patch) = dsh_patch_path(req) {
                push("--patch");
                push(&patch.to_string_lossy());
            }
            push("--json");
            if req.bypass {
                push("--approval-policy");
                push("never");
            }
            if let Some(id) = &req.resume {
                push("--session-id");
                push(id);
            }
            push(&prompt);
        }
    }
    a
}

/// A ready-to-spawn command: program, args, working directory, `PATH` and environment. Call
/// [`prepare`] first: the command may name files it writes.
pub fn build_command(req: &CliRequest) -> Command {
    let mut cmd = match &req.wrapper {
        Some((wrapper, before)) => {
            let mut c = Command::new(wrapper);
            c.args(before).arg(&req.program);
            c
        }
        None => Command::new(&req.program),
    };
    cmd.args(args(req)).current_dir(&req.cwd);
    apply_env(&mut cmd, req.backend, req.scrub_api_keys);
    for (k, v) in &req.env {
        cmd.env(k, v);
    }
    cmd.stdin(Stdio::null());
    cmd
}

/// `PATH` enrichment and auth scrubbing shared by headless and ACP launches.
pub fn apply_env(cmd: &mut Command, backend: Backend, scrub_api_keys: bool) {
    cmd.env("PATH", enriched_path());
    if backend == Backend::Claude && scrub_api_keys {
        cmd.env_remove("ANTHROPIC_API_KEY").env_remove("ANTHROPIC_AUTH_TOKEN");
    }
}

/// A command for an ACP agent.
pub fn acp_command(backend: Backend, program: &Path, args: &[String], cwd: &Path, scrub_api_keys: bool) -> Command {
    let mut cmd = Command::new(program);
    cmd.args(args).current_dir(cwd);
    apply_env(&mut cmd, backend, scrub_api_keys);
    cmd
}

#[cfg(test)]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod tests {
    use super::*;

    fn req(backend: Backend) -> CliRequest {
        CliRequest {
            backend,
            program: PathBuf::from(backend.binary()),
            prompt: "fix it".into(),
            cwd: PathBuf::from("/w"),
            bypass: true,
            resume: None,
            continue_last: false,
            scrub_api_keys: true,
            mcp_servers: Vec::new(),
            env: Vec::new(),
            wrapper: None,
        }
    }

    #[test]
    fn claude_args() {
        assert_eq!(
            args(&req(Backend::Claude)),
            ["-p", "fix it", "--output-format", "stream-json", "--verbose", "--dangerously-skip-permissions"]
        );
        let mut r = req(Backend::Claude);
        r.resume = Some("sess".into());
        r.bypass = false;
        assert_eq!(args(&r), ["-p", "fix it", "--output-format", "stream-json", "--verbose", "--resume", "sess"]);
    }

    #[test]
    fn codex_args() {
        assert_eq!(
            args(&req(Backend::Codex)),
            ["exec", "--json", "--skip-git-repo-check", "--dangerously-bypass-approvals-and-sandbox", "fix it"]
        );
        let mut r = req(Backend::Codex);
        r.resume = Some("th".into());
        assert_eq!(
            args(&r),
            [
                "exec",
                "resume",
                "--json",
                "--skip-git-repo-check",
                "--dangerously-bypass-approvals-and-sandbox",
                "th",
                "fix it"
            ]
        );
    }

    #[test]
    fn grok_and_antigravity_args() {
        assert_eq!(
            args(&req(Backend::Grok)),
            ["-p", "fix it", "--always-approve", "--cwd", "/w", "--output-format", "streaming-messages-json"]
        );
        let mut r = req(Backend::Grok);
        r.continue_last = true;
        assert_eq!(args(&r).last().map(String::as_str), Some("--continue"));
        assert_eq!(
            args(&req(Backend::Antigravity)),
            ["-p", "fix it", "--output-format", "stream-json", "--dangerously-skip-permissions"]
        );
        let mut r = req(Backend::Antigravity);
        r.resume = Some("c-1".into());
        r.bypass = false;
        assert_eq!(args(&r), ["-p", "fix it", "--output-format", "stream-json", "--conversation", "c-1"]);
    }

    #[test]
    fn prime_args() {
        assert_eq!(args(&req(Backend::Prime)), ["-p", "--mode", "json", "--cwd", "/w", "--", "fix it"]);
        let mut r = req(Backend::Prime);
        r.resume = Some("01a2-s".into());
        r.bypass = false;
        r.prompt = "-rf everything".into();
        r.mcp_servers = vec![bridge()];
        assert_eq!(
            args(&r),
            ["-p", "--mode", "json", "--cwd", "/w", "--resume", "01a2-s", "--", "-rf everything"],
            "no approval flag to drop, no MCP flag, and `--` keeps a dash prompt a message"
        );
        assert_eq!(mcp_support(Backend::Prime), McpSupport::UserConfig);
    }

    #[test]
    fn deepseek_args() {
        assert_eq!(
            args(&req(Backend::DeepSeek)),
            ["--profile", "headless", "--json", "--approval-policy", "never", "fix it"]
        );
        let mut r = req(Backend::DeepSeek);
        r.resume = Some("session-1".into());
        r.bypass = false;
        r.prompt = "--help".into();
        assert_eq!(args(&r), ["--profile", "headless", "--json", "--session-id", "session-1", " --help"]);
    }

    #[test]
    fn deepseek_gets_mcp_servers_through_a_patch_file() {
        assert_eq!(mcp_support(Backend::DeepSeek), McpSupport::Flags);
        let mut r = req(Backend::DeepSeek);
        r.mcp_servers = vec![bridge()];
        let a = args(&r);
        assert_eq!(&a[..3], ["--profile", "headless", "--patch"], "launcher flags before the app's");
        assert_eq!(&a[4..], ["--json", "--approval-policy", "never", "fix it"]);
        let path = PathBuf::from(&a[3]);
        prepare(&r).unwrap();
        let patch: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(patch[0]["insert"][0]["config"]["serverName"], "codecraft");
        assert_eq!(patch[0]["insert"][0]["config"]["env"]["CODECRAFT_JOB_KEY"], "k");
        // Other CLIs need nothing written.
        let mut other = req(Backend::Prime);
        other.mcp_servers = vec![bridge()];
        assert!(prepare(&other).is_ok());
    }

    #[test]
    fn a_wrapper_runs_the_cli_inside_it() {
        let mut r = req(Backend::Claude);
        r.wrapper =
            Some((PathBuf::from("/usr/bin/sandbox-exec"), vec!["-p".into(), "(version 1)".into(), "--".into()]));
        let cmd = build_command(&r);
        assert_eq!(cmd.get_program(), "/usr/bin/sandbox-exec");
        let a: Vec<String> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(&a[..4], ["-p", "(version 1)", "--", r.program.to_string_lossy().as_ref()]);
        assert_eq!(&a[4..], args(&r).as_slice(), "the CLI's own arguments follow unchanged");
        assert_eq!(cmd.get_current_dir(), Some(r.cwd.as_path()));
    }

    #[test]
    fn mcp_servers_reach_claude_and_codex() {
        let server = crate::McpServer {
            name: "codecraft".into(),
            command: PathBuf::from("/bin/codecraft"),
            args: vec!["--mcp-bridge".into(), "--port".into(), "9".into()],
            env: Vec::new(),
        };
        let mut r = req(Backend::Claude);
        r.mcp_servers = vec![server.clone()];
        let a = args(&r);
        let i = a.iter().position(|x| x == "--mcp-config").unwrap();
        let cfg: serde_json::Value = serde_json::from_str(&a[i + 1]).unwrap();
        assert_eq!(cfg["mcpServers"]["codecraft"]["command"], "/bin/codecraft");
        let mut r = req(Backend::Codex);
        r.mcp_servers = vec![server.clone()];
        let a = args(&r);
        assert_eq!(
            &a[..4],
            [
                "-c",
                "mcp_servers.codecraft.command=\"/bin/codecraft\"",
                "-c",
                "mcp_servers.codecraft.args=[\"--mcp-bridge\", \"--port\", \"9\"]"
            ]
        );
        assert_eq!(a[4], "exec");
        // Grok and Antigravity headless get none on the command line (they read their own config).
        for b in [Backend::Grok, Backend::Antigravity] {
            let mut r = req(b);
            r.mcp_servers = vec![server.clone()];
            assert_eq!(args(&r), args(&req(b)));
        }
    }

    fn bridge() -> crate::McpServer {
        crate::McpServer {
            name: "codecraft".into(),
            command: PathBuf::from("/bin/codecraft"),
            args: vec!["--mcp-bridge".into(), "--port".into(), "9".into(), "--job".into(), "4".into()],
            env: vec![("CODECRAFT_JOB_KEY".into(), "k".into())],
        }
    }

    #[test]
    fn grok_and_antigravity_take_servers_from_their_own_config() {
        assert_eq!(mcp_support(Backend::Grok), McpSupport::UserConfig);
        assert_eq!(mcp_support(Backend::Antigravity), McpSupport::UserConfig);
        let mut r = req(Backend::Antigravity);
        r.mcp_servers = vec![bridge()];
        assert_eq!(args(&r), args(&req(Backend::Antigravity)));
    }

    #[test]
    fn extra_environment_reaches_the_command() {
        let mut r = req(Backend::Grok);
        r.env = vec![("CODECRAFT_IDE_PORT".into(), "4100".into())];
        let cmd = build_command(&r);
        assert!(cmd.get_envs().any(|(k, v)| k == "CODECRAFT_IDE_PORT" && v.is_some_and(|v| v == "4100")));
    }

    #[test]
    fn flag_like_prompt_is_not_a_flag() {
        let mut r = req(Backend::Claude);
        r.prompt = "--help".into();
        assert_eq!(args(&r).get(1).map(String::as_str), Some(" --help"));
    }

    #[test]
    fn env_scrubbed_for_claude_only() {
        let cmd = build_command(&req(Backend::Claude));
        let removed: Vec<_> = cmd.get_envs().filter(|(_, v)| v.is_none()).map(|(k, _)| k.to_owned()).collect();
        assert!(removed.iter().any(|k| k == "ANTHROPIC_API_KEY"));
        assert!(removed.iter().any(|k| k == "ANTHROPIC_AUTH_TOKEN"));
        let mut keep = req(Backend::Claude);
        keep.scrub_api_keys = false;
        assert!(!build_command(&keep).get_envs().any(|(_, v)| v.is_none()));
        assert!(build_command(&req(Backend::Codex)).get_envs().any(|(k, _)| k == "PATH"));
    }
}
