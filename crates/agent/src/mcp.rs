//! MCP servers handed to an agent (CodeCraft's own tools, through the IDE bridge), in each
//! backend's dialect: Claude Code's `--mcp-config` JSON, Codex `-c mcp_servers.…` overrides,
//! DeepSeek Harness `--patch` overlays (a cordis patch inserting `dsh-mcp-client` rows) and ACP's
//! `mcpServers` in `session/new` / `session/load`.

use std::path::PathBuf;

use serde_json::{Map, Value, json};

/// A stdio MCP server: the agent starts `command args…` and speaks MCP over its stdio.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct McpServer {
    /// The server's name as the agent shows it (`mcp__<name>__<tool>`).
    pub name: String,
    pub command: PathBuf,
    pub args: Vec<String>,
    pub env: Vec<(String, String)>,
}

/// A TOML basic string (a JSON string literal is one).
fn toml_string(s: &str) -> String {
    Value::String(s.to_string()).to_string()
}

/// A bare TOML key, or a quoted one.
fn toml_key(s: &str) -> String {
    if !s.is_empty() && s.chars().all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-') {
        s.to_string()
    } else {
        toml_string(s)
    }
}

impl McpServer {
    /// Claude Code's `--mcp-config` value for `servers`.
    pub fn claude_config(servers: &[McpServer]) -> String {
        let mut map = Map::new();
        for s in servers {
            let env: Map<String, Value> = s.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
            map.insert(s.name.clone(), json!({ "type": "stdio", "command": s.command, "args": s.args, "env": env }));
        }
        json!({ "mcpServers": map }).to_string()
    }

    /// Codex config overrides (`-c key=value` pairs) declaring this server.
    pub fn codex_overrides(&self) -> Vec<String> {
        let key = format!("mcp_servers.{}", toml_key(&self.name));
        let args = format!("[{}]", self.args.iter().map(|a| toml_string(a)).collect::<Vec<_>>().join(", "));
        let mut out = vec![
            "-c".to_string(),
            format!("{key}.command={}", toml_string(&self.command.to_string_lossy())),
            "-c".to_string(),
            format!("{key}.args={args}"),
        ];
        if !self.env.is_empty() {
            let env = self.env.iter().map(|(k, v)| format!("{}={}", toml_key(k), toml_string(v))).collect::<Vec<_>>();
            out.push("-c".to_string());
            out.push(format!("{key}.env={{{}}}", env.join(", ")));
        }
        out
    }

    /// A DeepSeek Harness patch overlay (`dsh --profile headless --patch <file>`) that inserts one
    /// `@deepseek-ai/dsh-mcp-client` row per server. YAML is a superset of JSON, so it is written
    /// as JSON: no quoting rules of its own and no `!!js` tags.
    pub fn dsh_patch(servers: &[McpServer]) -> String {
        let rows: Vec<Value> = servers
            .iter()
            .map(|s| {
                let name = dsh_server_name(&s.name);
                let env: Map<String, Value> = s.env.iter().map(|(k, v)| (k.clone(), json!(v))).collect();
                json!({
                    "id": format!("codecraft-mcp-{name}"),
                    "name": "@deepseek-ai/dsh-mcp-client",
                    "config": {
                        "serverName": name,
                        "transport": "stdio",
                        "command": s.command,
                        "args": s.args,
                        "env": env,
                    },
                })
            })
            .collect();
        json!([{ "insert": rows }]).to_string()
    }

    /// An ACP `McpServer` (stdio) object.
    pub fn acp_json(&self) -> Value {
        let env: Vec<Value> = self.env.iter().map(|(k, v)| json!({ "name": k, "value": v })).collect();
        json!({ "name": self.name, "command": self.command, "args": self.args, "env": env })
    }
}

/// A server name DeepSeek Harness accepts (`[A-Za-z0-9_-]{1,32}`).
fn dsh_server_name(name: &str) -> String {
    let clean: String = name
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '_' || c == '-' { c } else { '-' })
        .take(32)
        .collect();
    if clean.is_empty() { "codecraft".to_string() } else { clean }
}

/// Write [`McpServer::dsh_patch`] to a private file (mode 0600 in a 0700 directory under the
/// per-user runtime or temp directory) and return its path. The name follows the content, so a
/// job's follow-ups reuse the same file. The patch carries the job's key, and a patch file can run
/// code (`!!js`), so a directory another user could write to is refused.
pub fn write_dsh_patch(servers: &[McpServer]) -> std::io::Result<PathBuf> {
    let content = McpServer::dsh_patch(servers);
    let path = dsh_patch_path(servers);
    if let Some(dir) = path.parent() {
        private_dir(dir)?;
    }
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&path)?;
    std::io::Write::write_all(&mut file, content.as_bytes())?;
    Ok(path)
}

/// Where [`write_dsh_patch`] puts the patch for `servers`.
pub fn dsh_patch_path(servers: &[McpServer]) -> PathBuf {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    McpServer::dsh_patch(servers).hash(&mut h);
    let base = std::env::var_os("XDG_RUNTIME_DIR").map(PathBuf::from).filter(|p| p.is_dir());
    base.unwrap_or_else(std::env::temp_dir).join("codecraft-dsh").join(format!("mcp-{:016x}.yml", h.finish()))
}

/// Create `dir` (0700), or accept it if it is a real directory nobody else can write to.
fn private_dir(dir: &std::path::Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    match builder.create(dir) {
        Ok(()) => return Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(e) => return Err(e),
    }
    let meta = std::fs::symlink_metadata(dir)?;
    let bad = |why: &str| std::io::Error::other(format!("{} {why}", dir.display()));
    if !meta.is_dir() {
        return Err(bad("is not a directory"));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if meta.permissions().mode() & 0o022 != 0 {
            return Err(bad("can be written by other users"));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn server() -> McpServer {
        McpServer {
            name: "codecraft".into(),
            command: PathBuf::from("/Applications/Code Craft.app/codecraft"),
            args: vec!["--mcp-bridge".into(), "--port".into(), "4100".into(), "quote\"d".into()],
            env: vec![("A".into(), "1".into())],
        }
    }

    #[test]
    fn claude_config_is_json_with_stdio_servers() {
        let v: Value = serde_json::from_str(&McpServer::claude_config(&[server()])).unwrap();
        assert_eq!(v["mcpServers"]["codecraft"]["type"], "stdio");
        assert_eq!(v["mcpServers"]["codecraft"]["command"], "/Applications/Code Craft.app/codecraft");
        assert_eq!(v["mcpServers"]["codecraft"]["args"][3], "quote\"d");
        assert_eq!(v["mcpServers"]["codecraft"]["env"]["A"], "1");
    }

    #[test]
    fn codex_overrides_are_toml() {
        let o = server().codex_overrides();
        assert_eq!(o[0], "-c");
        assert_eq!(o[1], "mcp_servers.codecraft.command=\"/Applications/Code Craft.app/codecraft\"");
        assert_eq!(o[3], r#"mcp_servers.codecraft.args=["--mcp-bridge", "--port", "4100", "quote\"d"]"#);
        assert_eq!(o[5], r#"mcp_servers.codecraft.env={A="1"}"#);
        let odd = McpServer { name: "a b".into(), ..McpServer::default() };
        assert!(odd.codex_overrides()[1].starts_with("mcp_servers.\"a b\".command="));
    }

    #[test]
    fn dsh_patch_inserts_one_mcp_client_row_per_server() {
        let odd = McpServer { name: "my server!".into(), command: PathBuf::from("/x"), ..McpServer::default() };
        let v: Value = serde_json::from_str(&McpServer::dsh_patch(&[server(), odd])).unwrap();
        let rows = v[0]["insert"].as_array().unwrap();
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0]["id"], "codecraft-mcp-codecraft");
        assert_eq!(rows[0]["name"], "@deepseek-ai/dsh-mcp-client");
        assert_eq!(rows[0]["config"]["serverName"], "codecraft");
        assert_eq!(rows[0]["config"]["transport"], "stdio");
        assert_eq!(rows[0]["config"]["command"], "/Applications/Code Craft.app/codecraft");
        assert_eq!(rows[0]["config"]["args"][3], "quote\"d");
        assert_eq!(rows[0]["config"]["env"]["A"], "1");
        assert_eq!(rows[1]["config"]["serverName"], "my-server-");
        assert_eq!(dsh_server_name(""), "codecraft");
        assert_eq!(dsh_server_name(&"x".repeat(50)).len(), 32);
    }

    #[test]
    fn dsh_patch_file_is_private_and_stable() {
        let a = write_dsh_patch(&[server()]).unwrap();
        let b = write_dsh_patch(&[server()]).unwrap();
        assert_eq!(a, b, "the same servers reuse one file");
        assert_eq!(std::fs::read_to_string(&a).unwrap(), McpServer::dsh_patch(&[server()]));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o600);
            let dir = a.parent().unwrap();
            assert_eq!(std::fs::metadata(dir).unwrap().permissions().mode() & 0o077, 0);
        }
    }

    #[test]
    fn a_shared_directory_is_refused() {
        let tmp = tempfile::tempdir().unwrap();
        let file = tmp.path().join("f");
        std::fs::write(&file, "").unwrap();
        assert!(private_dir(&file).is_err());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let open = tmp.path().join("open");
            std::fs::create_dir(&open).unwrap();
            std::fs::set_permissions(&open, std::fs::Permissions::from_mode(0o777)).unwrap();
            assert!(private_dir(&open).is_err());
        }
        assert!(private_dir(&tmp.path().join("new")).is_ok());
    }

    #[test]
    fn acp_shape() {
        let v = server().acp_json();
        assert_eq!(v["name"], "codecraft");
        assert_eq!(v["env"][0], json!({ "name": "A", "value": "1" }));
        assert_eq!(v["args"][0], "--mcp-bridge");
    }
}
