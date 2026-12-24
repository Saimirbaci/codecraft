//! `ccengine migrate` between two scratch engines. Opt-in: `CODECRAFT_ENGINE_E2E=1` and
//! `CODECRAFT_MIGRATE_E2E_HOMES=<source home>:<target home>`, two engine homes installed with
//! `vm/scripts/install.sh` (and `ccengine install-cli` in the source home for `docker` and
//! `docker-compose`). Both engines are started, and shut down at the end. Objects are named
//! `cce2e…`; earlier ones are removed from both engines first. Pulls alpine, postgres:16-alpine
//! and redis:7-alpine into the source.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct Engine {
    home: PathBuf,
}

struct Ctx {
    src: Engine,
    dst: Engine,
    docker: PathBuf,
    compose: PathBuf,
    docker_config: PathBuf,
}

fn ctx() -> Option<Ctx> {
    if std::env::var("CODECRAFT_ENGINE_E2E").ok().as_deref() != Some("1") {
        eprintln!("skipping: set CODECRAFT_ENGINE_E2E=1");
        return None;
    }
    let Ok(homes) = std::env::var("CODECRAFT_MIGRATE_E2E_HOMES") else {
        eprintln!("skipping: set CODECRAFT_MIGRATE_E2E_HOMES=<source home>:<target home>");
        return None;
    };
    let (s, d) = homes.split_once(':')?;
    let src = Engine { home: PathBuf::from(s) };
    let docker = src.home.join("bin/docker");
    let compose = src.home.join("bin/docker-compose");
    if !docker.exists() || !compose.exists() || !Path::new(d).join("bin/ccengine").exists() {
        eprintln!("skipping: engines or docker CLI not installed in {homes}");
        return None;
    }
    let docker_config = std::env::temp_dir().join("ccengine-migrate-e2e-docker-config");
    let _ = std::fs::create_dir_all(&docker_config);
    Some(Ctx { src, dst: Engine { home: PathBuf::from(d) }, docker, compose, docker_config })
}

impl Ctx {
    fn ccengine(&self, e: &Engine, args: &[&str]) -> Output {
        Command::new(e.home.join("bin/ccengine"))
            .args(args)
            .env("CODECRAFT_ENGINE_HOME", &e.home)
            .stdin(Stdio::null())
            .output()
            .unwrap()
    }

    fn run(&self, bin: &Path, e: &Engine, args: &[&str], dir: Option<&Path>) -> (bool, String) {
        let mut c = Command::new(bin);
        c.args(args)
            .env("DOCKER_HOST", format!("unix://{}", e.home.join("docker.sock").display()))
            .env("DOCKER_CONFIG", &self.docker_config)
            .stdin(Stdio::null());
        if let Some(d) = dir {
            c.current_dir(d);
        }
        let out = c.output().unwrap();
        let mut text = String::from_utf8_lossy(&out.stdout).to_string();
        text.push_str(&String::from_utf8_lossy(&out.stderr));
        (out.status.success(), text)
    }

    fn docker(&self, e: &Engine, args: &[&str]) -> String {
        let (ok, text) = self.run(&self.docker, e, args, None);
        assert!(ok, "docker {args:?}: {text}");
        text
    }

    fn try_docker(&self, e: &Engine, args: &[&str]) -> (bool, String) {
        self.run(&self.docker, e, args, None)
    }

    fn wipe(&self, e: &Engine) {
        let ids = self.try_docker(e, &["ps", "-aq", "--filter", "name=cce2e"]).1;
        for id in ids.split_whitespace() {
            let _ = self.try_docker(e, &["rm", "-f", "-v", id]);
        }
        let vols = self.try_docker(e, &["volume", "ls", "-q"]).1;
        for v in vols.split_whitespace().filter(|v| v.starts_with("cce2e")) {
            let _ = self.try_docker(e, &["volume", "rm", "-f", v]);
        }
        for n in ["cce2e-net", "cce2eproj_backend"] {
            let _ = self.try_docker(e, &["network", "rm", n]);
        }
        let _ = std::fs::remove_dir_all(e.home.join("migrate"));
    }

    fn psql(&self, e: &Engine, sql: &str) -> String {
        for _ in 0..90 {
            if self.try_docker(e, &["exec", "cce2e-pg", "pg_isready", "-U", "postgres"]).0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
        self.docker(e, &["exec", "cce2e-pg", "psql", "-U", "postgres", "-tAc", sql]).trim().to_string()
    }
}

const CHECK: &str = "cd /v && stat -c '%n %u:%g %a %F %s' pgdir pgdir/f link hard big fifo . && readlink link \
    && md5sum big pgdir/f && [ $(stat -c %i pgdir/f) = $(stat -c %i hard) ] && echo hardlinked";

const COMPOSE: &str = "services:
  cache:
    image: redis:7-alpine
    command: [redis-server, --appendonly, 'yes']
    volumes: [cachedata:/data]
    networks: [backend]
volumes:
  cachedata: {}
networks:
  backend:
    ipam:
      config: [{subnet: 10.124.0.0/24}]
";

#[test]
fn migrate_between_two_engines() {
    let Some(c) = ctx() else { return };
    for e in [&c.src, &c.dst] {
        let out = c.ccengine(e, &["start", "--json"]);
        assert!(out.status.success(), "start {}: {}", e.home.display(), String::from_utf8_lossy(&out.stderr));
        c.wipe(e);
    }
    let (s, d) = (&c.src, &c.dst);
    for img in ["alpine:latest", "postgres:16-alpine", "redis:7-alpine"] {
        c.docker(s, &["pull", "-q", img]);
    }
    // A volume with Postgres-like ownership, a symlink, a hard link, a fifo, a 200 MB file.
    c.docker(s, &["volume", "create", "cce2e_tricky"]);
    c.docker(
        s,
        &[
            "run",
            "--rm",
            "-v",
            "cce2e_tricky:/v",
            "alpine",
            "sh",
            "-c",
            "set -e; mkdir /v/pgdir; echo secret > /v/pgdir/f; chown -R 999:999 /v/pgdir; chmod 700 /v/pgdir; \
           chmod 600 /v/pgdir/f; ln -s pgdir/f /v/link; ln /v/pgdir/f /v/hard; mkfifo /v/fifo; chmod 1777 /v; \
           dd if=/dev/urandom of=/v/big bs=1M count=200 2>/dev/null",
        ],
    );
    // Postgres with data, stopped.
    c.docker(
        s,
        &[
            "run",
            "-d",
            "--name",
            "cce2e-pg",
            "--restart",
            "unless-stopped",
            "-e",
            "POSTGRES_PASSWORD=pw",
            "-v",
            "cce2e_pgdata:/var/lib/postgresql/data",
            "postgres:16-alpine",
        ],
    );
    c.psql(s, "create table t(id int, v text); insert into t select g, md5(g::text) from generate_series(1, 20000) g");
    let want = c.psql(s, "select count(*), md5(string_agg(v, ',' order by id)) from t");
    c.docker(s, &["stop", "cce2e-pg"]);
    // A running compose project with a volume and a network with a fixed subnet.
    let proj = std::env::temp_dir().join("cce2e-proj");
    std::fs::create_dir_all(&proj).unwrap();
    std::fs::write(proj.join("compose.yaml"), COMPOSE).unwrap();
    let (ok, text) = c.run(&c.compose, s, &["-p", "cce2eproj", "up", "-d"], Some(&proj));
    assert!(ok, "{text}");
    std::thread::sleep(std::time::Duration::from_secs(1));
    c.docker(s, &["exec", "cce2eproj-cache-1", "redis-cli", "set", "greeting", "hello"]);
    c.docker(s, &["exec", "cce2eproj-cache-1", "redis-cli", "save"]);
    // A user network and a container with an anonymous volume.
    c.docker(s, &["network", "create", "cce2e-net"]);
    c.docker(s, &["create", "--name", "cce2e-anon", "--network", "cce2e-net", "-v", "/data", "alpine", "true"]);

    let from = s.home.join("docker.sock").display().to_string();
    // The running project's volume refuses the run; nothing is written to the target.
    let out = c.ccengine(d, &["migrate", "--from", &from, "--json"]);
    assert_eq!(out.status.code(), Some(1), "{}", String::from_utf8_lossy(&out.stderr));
    let plan: serde_json::Value =
        serde_json::from_str(String::from_utf8_lossy(&out.stdout).lines().next().unwrap()).unwrap();
    assert_eq!(plan["ok"], false);
    assert!(plan["refusal"].as_str().unwrap().contains("cce2eproj-cache-1"));
    assert!(!c.try_docker(d, &["volume", "inspect", "cce2e_tricky"]).0);

    // With --stop-source.
    let out = c.ccengine(d, &["migrate", "--from", &from, "--stop-source", "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{stdout}\n{}", String::from_utf8_lossy(&out.stderr));
    let done: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(done["ok"], true, "{done}");
    assert_eq!(done["stopped_source_containers"], serde_json::json!(["cce2eproj-cache-1"]));
    assert!(
        c.docker(s, &["ps", "-a", "--filter", "name=cce2eproj-cache-1", "--format", "{{.State}}"]).contains("exited")
    );

    // Same files, owners, modes, links on both sides.
    let check = |e: &Engine| c.docker(e, &["run", "--rm", "-v", "cce2e_tricky:/v", "alpine", "sh", "-c", CHECK]);
    let (a, b) = (check(s), check(d));
    assert_eq!(a, b);
    assert!(a.contains("pgdir 999:999 700 directory") && a.contains("hardlinked") && a.contains(". 0:0 1777"), "{a}");

    // Migrated containers exist, not started, restart policy parked in a label.
    let st = c.docker(d, &["inspect", "-f", "{{.State.Status}} {{.HostConfig.RestartPolicy.Name}} {{index .Config.Labels \"dev.codecraft.migrate.restart-policy\"}}", "cce2e-pg"]);
    assert_eq!(st.trim(), "created no unless-stopped");
    // The migrated Postgres starts on the target with the same data.
    c.docker(d, &["start", "cce2e-pg"]);
    assert_eq!(c.psql(d, "select count(*), md5(string_agg(v, ',' order by id)) from t"), want);
    c.docker(d, &["stop", "cce2e-pg"]);
    // docker compose adopts the migrated project (same container, data kept).
    let id = c.docker(d, &["inspect", "-f", "{{.Id}}", "cce2eproj-cache-1"]);
    let (ok, text) = c.run(&c.compose, d, &["-p", "cce2eproj", "up", "-d"], Some(&proj));
    assert!(ok, "{text}");
    assert_eq!(c.docker(d, &["inspect", "-f", "{{.Id}}", "cce2eproj-cache-1"]), id, "compose recreated the container");
    std::thread::sleep(std::time::Duration::from_secs(1));
    assert_eq!(c.docker(d, &["exec", "cce2eproj-cache-1", "redis-cli", "get", "greeting"]).trim(), "hello");
    let subnet =
        c.docker(d, &["network", "inspect", "-f", "{{range .IPAM.Config}}{{.Subnet}}{{end}}", "cce2eproj_backend"]);
    assert_eq!(subnet.trim(), "10.124.0.0/24");
    let _ = c.run(&c.compose, d, &["-p", "cce2eproj", "stop"], Some(&proj));

    // A rerun has nothing to do.
    let out = c.ccengine(d, &["migrate", "--from", &from, "--json"]);
    let stdout = String::from_utf8_lossy(&out.stdout).to_string();
    assert!(out.status.success(), "{stdout}");
    let done: serde_json::Value = serde_json::from_str(stdout.lines().last().unwrap()).unwrap();
    assert_eq!(done["done"], 0, "{done}");

    // Restart policies come back on request; nothing starts.
    let out = c.ccengine(d, &["migrate", "--restore-restart-policies"]);
    assert!(out.status.success());
    let st = c.docker(d, &["inspect", "-f", "{{.State.Status}} {{.HostConfig.RestartPolicy.Name}}", "cce2e-pg"]);
    assert_eq!(st.trim(), "exited unless-stopped");

    for e in [&c.src, &c.dst] {
        c.wipe(e);
        let _ = c.ccengine(e, &["shutdown"]);
    }
}
