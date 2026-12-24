//! "Migrate from OrbStack…": runs `ccengine migrate --from <context> --json` and folds its JSON
//! lines into a view model.
//!
//! The format (from the `ccengine migrate` implementation, `vm/`), one JSON object per stdout line,
//! human text on stderr:
//!
//! - `{"event":"plan","source","target","items":[{"kind","name","action":"copy|create|skip|blocked",
//!   "reason"?,"size_bytes"?,"project"?}],"estimated_bytes","host_free_bytes","ok","refusal"?}`: first.
//! - `{"event":"item","kind","name","status":"start|done|skipped|failed","message"?,"bytes"?}`
//! - `{"event":"progress","kind","name","bytes","total_bytes"|null,"rate_bytes_per_sec"}` (~1/s)
//! - `{"event":"warning"|"error","message","kind"?,"name"?}`
//! - `{"event":"done","ok","done","skipped","failed","bytes","secs","stopped_source_containers"}`
//!
//! Exit 0 = success (dry run: the plan is fine), 1 = refused or items failed, 2 = usage error.
//! Parsing is tolerant: unknown events, unknown fields and non-JSON lines are ignored, missing
//! fields take defaults, so the format can grow without breaking the monitor.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::Value;

use crate::model::Ring;

/// Longest stdout line read (a plan of thousands of items still fits).
const MAX_LINE: usize = 8 << 20;
/// Messages kept.
const MAX_MESSAGES: usize = 2_000;

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct PlanItem {
    pub kind: String,
    pub name: String,
    pub action: String,
    pub reason: String,
    pub size_bytes: Option<u64>,
    pub project: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Plan {
    pub source: String,
    pub target: String,
    pub items: Vec<PlanItem>,
    pub estimated_bytes: u64,
    pub host_free_bytes: Option<u64>,
    pub guest_free_bytes: Option<u64>,
    pub ok: bool,
    pub refusal: Option<String>,
    /// Running source containers `--stop-source` would stop (they block a volume copy).
    pub to_stop: Vec<String>,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Event {
    Plan(Plan),
    Item { kind: String, name: String, status: String, message: String, bytes: Option<u64> },
    Progress { kind: String, name: String, bytes: u64, total: Option<u64>, rate: u64 },
    Warning(String),
    Error(String),
    Done(Summary),
}

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Summary {
    pub ok: bool,
    pub done: u64,
    pub skipped: u64,
    pub failed: u64,
    pub bytes: u64,
    pub secs: f64,
    pub stopped_source_containers: Vec<String>,
    pub dry_run: bool,
    /// Restart policies put back (`--restore-restart-policies`).
    pub restored: Option<u64>,
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(Value::as_str).unwrap_or_default().to_string()
}

fn n(v: &Value, k: &str) -> Option<u64> {
    v.get(k).and_then(|x| x.as_u64().or_else(|| x.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)))
}

fn strings(v: &Value, k: &str) -> Vec<String> {
    v.get(k)
        .and_then(Value::as_array)
        .map(|a| a.iter().filter_map(Value::as_str).take(1000).map(str::to_string).collect())
        .unwrap_or_default()
}

fn with_target(v: &Value, msg: String) -> String {
    let (kind, name) = (s(v, "kind"), s(v, "name"));
    if name.is_empty() { msg } else { format!("{kind} {name}: {msg}") }
}

/// One stdout line; `None` for anything that is not a known event.
pub fn parse_line(line: &str) -> Option<Event> {
    let v: Value = serde_json::from_str(line.trim()).ok()?;
    let ev = v.get("event")?.as_str()?;
    Some(match ev {
        "plan" => Event::Plan(Plan {
            source: s(&v, "source"),
            target: s(&v, "target"),
            items: v
                .get("items")
                .and_then(Value::as_array)
                .map(|items| {
                    items
                        .iter()
                        .take(100_000)
                        .map(|i| PlanItem {
                            kind: s(i, "kind"),
                            name: s(i, "name"),
                            action: s(i, "action"),
                            reason: s(i, "reason"),
                            size_bytes: n(i, "size_bytes"),
                            project: s(i, "project"),
                        })
                        .collect()
                })
                .unwrap_or_default(),
            estimated_bytes: n(&v, "estimated_bytes").unwrap_or(0),
            host_free_bytes: n(&v, "host_free_bytes"),
            guest_free_bytes: n(&v, "guest_free_bytes"),
            to_stop: strings(&v, "to_stop"),
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            refusal: v.get("refusal").and_then(Value::as_str).map(str::to_string),
        }),
        "item" => Event::Item {
            kind: s(&v, "kind"),
            name: s(&v, "name"),
            status: s(&v, "status"),
            message: s(&v, "message"),
            bytes: n(&v, "bytes"),
        },
        "progress" => Event::Progress {
            kind: s(&v, "kind"),
            name: s(&v, "name"),
            bytes: n(&v, "bytes").unwrap_or(0),
            total: n(&v, "total_bytes"),
            rate: n(&v, "rate_bytes_per_sec").unwrap_or(0),
        },
        "warning" => Event::Warning(with_target(&v, s(&v, "message"))),
        "error" => Event::Error(with_target(&v, s(&v, "message"))),
        "done" => Event::Done(Summary {
            ok: v.get("ok").and_then(Value::as_bool).unwrap_or(false),
            done: n(&v, "done").unwrap_or(0),
            skipped: n(&v, "skipped").unwrap_or(0),
            failed: n(&v, "failed").unwrap_or(0),
            bytes: n(&v, "bytes").unwrap_or(0),
            secs: v.get("secs").and_then(Value::as_f64).filter(|f| f.is_finite()).unwrap_or(0.0),
            stopped_source_containers: strings(&v, "stopped_source_containers"),
            dry_run: v.get("dry_run").and_then(Value::as_bool).unwrap_or(false),
            restored: n(&v, "restored"),
        }),
        _ => return None,
    })
}

/// What a run is doing.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Phase {
    #[default]
    Idle,
    Planning,
    Planned,
    Migrating,
    Finished,
    /// The process could not run or exited without a result.
    Failed,
    /// Restoring restart policies.
    Restoring,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Current {
    pub kind: String,
    pub name: String,
    pub bytes: u64,
    pub total: Option<u64>,
    pub rate: u64,
}

impl Current {
    /// 0..=1 when the total is known.
    pub fn fraction(&self) -> Option<f32> {
        self.total.filter(|t| *t > 0).map(|t| (self.bytes as f64 / t as f64).clamp(0.0, 1.0) as f32)
    }
}

/// The migration panel's state.
#[derive(Debug)]
pub struct Migration {
    pub source: String,
    pub phase: Phase,
    pub plan: Option<Plan>,
    pub current: Option<Current>,
    /// Items finished (done, skipped or failed) in this run.
    pub finished: u64,
    pub failed: u64,
    pub summary: Option<Summary>,
    pub messages: Ring<(bool, String)>,
    /// The user ticked "I understand…".
    pub confirmed: bool,
    /// Pass `--stop-source` (stop, never remove, source containers blocking a volume copy).
    pub stop_source: bool,
    /// Only this Compose project (`--project`; empty = everything).
    pub project: String,
    /// The options the shown plan was made with: a real run needs a plan for the same options.
    pub planned_with: Option<(bool, String)>,
}

impl Migration {
    pub fn new(source: &str) -> Self {
        Self {
            source: source.to_string(),
            phase: Phase::Idle,
            plan: None,
            current: None,
            finished: 0,
            failed: 0,
            summary: None,
            messages: Ring::new(MAX_MESSAGES),
            confirmed: false,
            stop_source: false,
            project: String::new(),
            planned_with: None,
        }
    }

    pub fn busy(&self) -> bool {
        matches!(self.phase, Phase::Planning | Phase::Migrating | Phase::Restoring)
    }

    /// Items the real run will copy or create.
    pub fn work_items(&self) -> usize {
        self.plan.as_ref().map(|p| p.items.iter().filter(|i| i.action == "copy" || i.action == "create").count()).unwrap_or(0)
    }

    /// The options as they are now (what a plan or run is made with).
    pub fn options(&self) -> (bool, String) {
        (self.stop_source, self.project.trim().to_string())
    }

    /// The plan was made with other options than the current ones: check again first.
    pub fn plan_outdated(&self) -> bool {
        self.planned_with.as_ref().is_some_and(|p| *p != self.options())
    }

    /// A real run may start: a plan that is fine for the current options, confirmed, nothing running.
    pub fn can_migrate(&self) -> bool {
        !self.busy() && self.confirmed && !self.plan_outdated() && self.plan.as_ref().is_some_and(|p| p.ok)
    }

    /// Start over for a new check, keeping the source and the options.
    pub fn restart(&mut self) {
        let (source, stop, project) = (self.source.clone(), self.stop_source, self.project.clone());
        *self = Self::new(&source);
        self.stop_source = stop;
        self.project = project;
        self.planned_with = Some(self.options());
    }

    pub fn apply(&mut self, ev: Event) {
        match ev {
            Event::Plan(p) => {
                if let Some(r) = &p.refusal {
                    self.messages.push((true, format!("Refused: {r}")));
                }
                // A real run repeats the plan: keep showing it, the phase stays.
                self.plan = Some(p);
            }
            Event::Item { kind, name, status, message, bytes } => {
                let ok = status != "failed";
                if matches!(status.as_str(), "done" | "skipped" | "failed") {
                    self.finished = self.finished.saturating_add(1);
                    if self.current.as_ref().is_some_and(|c| c.kind == kind && c.name == name) {
                        self.current = None;
                    }
                }
                if !ok {
                    self.failed = self.failed.saturating_add(1);
                }
                if status == "start" {
                    self.current = Some(Current { kind: kind.clone(), name: name.clone(), bytes: 0, total: bytes, rate: 0 });
                }
                let mut line = format!("{kind} {name}: {status}");
                if !message.is_empty() {
                    line.push_str(&format!(" — {message}"));
                }
                self.messages.push((!ok, line));
            }
            Event::Progress { kind, name, bytes, total, rate } => {
                self.current = Some(Current { kind, name, bytes, total, rate });
            }
            Event::Warning(m) => self.messages.push((false, format!("Warning: {m}"))),
            Event::Error(m) => self.messages.push((true, format!("Error: {m}"))),
            Event::Done(sum) => {
                self.current = None;
                if let Some(n) = sum.restored {
                    self.messages.push((!sum.ok, format!("Restored the restart policies of {n} container(s)")));
                } else if !sum.dry_run && self.phase != Phase::Planning {
                    self.summary = Some(sum);
                }
            }
        }
    }

    /// The process exited (`code` None = killed or never started).
    pub fn exited(&mut self, code: Option<i32>, stderr_tail: &str) {
        let was = self.phase;
        let failed = code != Some(0);
        if failed && !stderr_tail.trim().is_empty() {
            self.messages.push((true, stderr_tail.trim().to_string()));
        }
        self.phase = match was {
            Phase::Planning if self.plan.is_some() => Phase::Planned,
            Phase::Planning => Phase::Failed,
            Phase::Migrating if self.summary.is_some() || !failed => Phase::Finished,
            Phase::Migrating => Phase::Failed,
            Phase::Restoring => {
                self.messages.push((failed, if failed { "Restoring restart policies failed".into() } else { "Restart policies restored".into() }));
                Phase::Finished
            }
            other => other,
        };
        self.confirmed = false;
    }
}

/// The `ccengine` arguments of a step (a dry run and the real run take the same options).
pub fn args(source: &str, step: Phase, stop_source: bool, project: &str) -> Vec<String> {
    if step == Phase::Restoring {
        return vec!["migrate".into(), "--restore-restart-policies".into(), "--json".into()];
    }
    let mut a: Vec<String> = vec!["migrate".into(), "--from".into(), source.into(), "--json".into()];
    if step == Phase::Planning {
        a.push("--dry-run".into());
    }
    if stop_source {
        a.push("--stop-source".into());
    }
    let project = project.trim();
    if !project.is_empty() {
        a.push("--project".into());
        a.push(project.into());
    }
    a
}

/// A running `ccengine migrate`; events and the exit arrive through `on_event`/`on_exit`.
///
/// The exit is detected by waiting on the process, not by the end of its output: a daemon it
/// launches may inherit the pipes and keep them open.
pub struct Runner {
    child: Arc<Mutex<Child>>,
}

fn lock(m: &Mutex<Child>) -> std::sync::MutexGuard<'_, Child> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl Runner {
    /// Start `program args…` with `CODECRAFT_ENGINE_HOME` set; a thread reads stdout into events.
    pub fn start(
        program: &Path,
        args: &[String],
        engine_home: &Path,
        mut on_event: impl FnMut(Event) + Send + 'static,
        on_exit: impl FnOnce(Option<i32>, String) + Send + 'static,
    ) -> Result<Self, String> {
        let mut child = Command::new(program)
            .args(args)
            .env(codecraft_containers::engine::HOME_ENV, engine_home)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| format!("{}: {e}", program.display()))?;
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();
        // The last 16 kB of stderr: why it failed.
        let tail = Arc::new(Mutex::new(Vec::<u8>::new()));
        let tail_w = Arc::clone(&tail);
        std::thread::spawn(move || {
            if let Some(mut e) = stderr {
                let mut buf = [0u8; 4096];
                while let Ok(n) = e.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    let mut t = tail_w.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                    t.extend_from_slice(buf.get(..n).unwrap_or_default());
                    if t.len() > 16 * 1024 {
                        let cut = t.len() - 16 * 1024;
                        t.drain(..cut);
                    }
                }
            }
        });
        let (eof_tx, eof_rx) = crossbeam_channel::bounded::<()>(1);
        std::thread::spawn(move || {
            if let Some(out) = stdout {
                let mut r = BufReader::new(out);
                let mut line = Vec::new();
                loop {
                    line.clear();
                    match (&mut r).take(MAX_LINE as u64).read_until(b'\n', &mut line) {
                        Ok(0) | Err(_) => break,
                        Ok(_) => {
                            if let Some(ev) = parse_line(&String::from_utf8_lossy(&line)) {
                                on_event(ev);
                            }
                            // An over-long line: skip the rest of it.
                            if line.len() >= MAX_LINE && !line.ends_with(b"\n") {
                                let mut skip = Vec::new();
                                let _ = r.read_until(b'\n', &mut skip);
                            }
                        }
                    }
                }
            }
            let _ = eof_tx.send(());
        });
        let child = Arc::new(Mutex::new(child));
        let waited = Arc::clone(&child);
        std::thread::spawn(move || {
            let code = loop {
                match lock(&waited).try_wait() {
                    Ok(Some(st)) => break st.code(),
                    Ok(None) => {}
                    Err(_) => break None,
                }
                std::thread::sleep(Duration::from_millis(100));
            };
            // Let the reader deliver the last lines (bounded: the pipes may stay open).
            let _ = eof_rx.recv_timeout(Duration::from_secs(2));
            std::thread::sleep(Duration::from_millis(50));
            let text = String::from_utf8_lossy(&tail.lock().unwrap_or_else(std::sync::PoisonError::into_inner)).into_owned();
            on_exit(code, text);
        });
        Ok(Self { child })
    }

    /// Stop the run (the migration resumes safely next time); the exit is still reported.
    pub fn kill(&self) {
        let _ = lock(&self.child).kill();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PLAN: &str = r#"{"event":"plan","source":"unix:///o.sock","target":"unix:///c.sock","items":[
        {"kind":"image","name":"postgres:16","action":"copy","size_bytes":400000000},
        {"kind":"volume","name":"pgdata","action":"copy","size_bytes":1e9,"project":"shop"},
        {"kind":"container","name":"shop-db-1","action":"create","project":"shop","future":1},
        {"kind":"network","name":"bridge","action":"skip","reason":"built in"}],
        "estimated_bytes":1400000000,"host_free_bytes":90000000000,"ok":true,"new_field":{"x":1}}"#;

    #[test]
    fn lines_parse_tolerantly() {
        let Some(Event::Plan(p)) = parse_line(&PLAN.replace('\n', " ")) else { panic!("plan") };
        assert!(p.ok && p.refusal.is_none());
        assert_eq!(p.items.len(), 4);
        assert_eq!(p.items[1].size_bytes, Some(1_000_000_000), "floats are accepted");
        assert_eq!(p.items[3].reason, "built in");
        assert_eq!(p.host_free_bytes, Some(90_000_000_000));
        assert_eq!(parse_line("starting the engine…"), None);
        assert_eq!(parse_line(r#"{"event":"something_new","x":1}"#), None);
        assert_eq!(parse_line(r#"{"no_event":1}"#), None);
        assert_eq!(parse_line(r#"[1,2]"#), None);
        assert_eq!(
            parse_line(r#"{"event":"progress","kind":"volume","name":"pgdata","bytes":10,"total_bytes":null}"#),
            Some(Event::Progress { kind: "volume".into(), name: "pgdata".into(), bytes: 10, total: None, rate: 0 })
        );
        assert_eq!(
            parse_line(r#"{"event":"warning","message":"slow","kind":"volume","name":"v"}"#),
            Some(Event::Warning("volume v: slow".into()))
        );
        assert_eq!(parse_line(r#"{"event":"error","message":"boom"}"#), Some(Event::Error("boom".into())));
        let Some(Event::Done(d)) = parse_line(
            r#"{"event":"done","ok":false,"done":3,"skipped":1,"failed":1,"bytes":5,"secs":2.5,"stopped_source_containers":["db"]}"#,
        ) else {
            panic!("done")
        };
        assert_eq!((d.ok, d.done, d.failed, d.secs, d.stopped_source_containers.len()), (false, 3, 1, 2.5, 1));
        let Some(Event::Plan(empty)) = parse_line(r#"{"event":"plan"}"#) else { panic!() };
        assert!(!empty.ok && empty.items.is_empty(), "a bare plan is not ok");
    }

    #[test]
    fn the_view_model_follows_a_run() {
        let mut m = Migration::new("orbstack");
        assert!(!m.can_migrate());
        m.phase = Phase::Planning;
        if let Some(ev) = parse_line(&PLAN.replace('\n', " ")) {
            m.apply(ev);
        }
        m.exited(Some(0), "");
        assert_eq!(m.phase, Phase::Planned);
        assert_eq!(m.work_items(), 3);
        assert!(!m.can_migrate(), "needs an explicit confirmation");
        m.confirmed = true;
        assert!(m.can_migrate());

        m.phase = Phase::Migrating;
        m.apply(Event::Item { kind: "volume".into(), name: "pgdata".into(), status: "start".into(), message: String::new(), bytes: Some(100) });
        m.apply(Event::Progress { kind: "volume".into(), name: "pgdata".into(), bytes: 50, total: Some(100), rate: 10 });
        assert_eq!(m.current.as_ref().and_then(Current::fraction), Some(0.5));
        m.apply(Event::Item { kind: "volume".into(), name: "pgdata".into(), status: "done".into(), message: String::new(), bytes: None });
        assert!(m.current.is_none());
        m.apply(Event::Item { kind: "image".into(), name: "x".into(), status: "failed".into(), message: "no space".into(), bytes: None });
        assert_eq!((m.finished, m.failed), (2, 1));
        assert!(m.messages.iter().any(|(err, l)| *err && l.contains("no space")));
        m.apply(Event::Done(Summary { ok: false, failed: 1, ..Summary::default() }));
        m.exited(Some(1), "1 item failed");
        assert_eq!(m.phase, Phase::Finished, "a run with a summary finished, even with failures");
        assert!(!m.confirmed, "every run needs a fresh confirmation");

        let mut refused = Migration::new("orbstack");
        refused.phase = Phase::Planning;
        refused.apply(
            parse_line(r#"{"event":"plan","ok":false,"refusal":"volume pgdata is in use","to_stop":["shop-db-1"],"guest_free_bytes":5}"#)
                .unwrap(),
        );
        assert_eq!(refused.plan.as_ref().map(|p| p.to_stop.clone()), Some(vec!["shop-db-1".to_string()]));
        refused.exited(Some(1), "");
        refused.confirmed = true;
        assert!(!refused.can_migrate(), "a refused plan never runs");

        // Changing an option after the check needs a new check.
        let mut m2 = Migration::new("orbstack");
        m2.restart();
        m2.plan = Some(Plan { ok: true, ..Plan::default() });
        m2.confirmed = true;
        assert!(m2.can_migrate());
        m2.stop_source = true;
        assert!(m2.plan_outdated() && !m2.can_migrate());
        m2.project = "shop".into();
        m2.restart();
        assert_eq!((m2.stop_source, m2.project.as_str(), m2.plan_outdated()), (true, "shop", false), "options survive a new check");
        let Some(Event::Done(d)) = parse_line(r#"{"event":"done","ok":true,"restored":4,"dry_run":true}"#) else { panic!() };
        assert_eq!((d.restored, d.dry_run), (Some(4), true));
        let mut planning = Migration::new("orbstack");
        planning.phase = Phase::Planning;
        planning.apply(parse_line(r#"{"event":"done","ok":true,"dry_run":true}"#).unwrap());
        assert!(planning.summary.is_none(), "a dry run's end is not a finished migration");

        let mut crashed = Migration::new("orbstack");
        crashed.phase = Phase::Planning;
        crashed.exited(None, "ccengine: unknown command migrate");
        assert_eq!(crashed.phase, Phase::Failed);
        assert!(crashed.messages.iter().any(|(_, l)| l.contains("unknown command")));
    }

    #[test]
    fn arguments() {
        assert_eq!(args("orbstack", Phase::Planning, false, ""), ["migrate", "--from", "orbstack", "--json", "--dry-run"]);
        assert_eq!(args("orbstack", Phase::Migrating, false, " "), ["migrate", "--from", "orbstack", "--json"]);
        assert_eq!(
            args("orbstack", Phase::Planning, true, "shop"),
            ["migrate", "--from", "orbstack", "--json", "--dry-run", "--stop-source", "--project", "shop"]
        );
        assert_eq!(args("orbstack", Phase::Migrating, true, "").last().map(String::as_str), Some("--stop-source"));
        assert_eq!(args("x", Phase::Restoring, true, "p"), ["migrate", "--restore-restart-policies", "--json"]);
    }

    #[cfg(unix)]
    #[test]
    fn a_fake_ccengine_streams_events() {
        let dir = tempfile::tempdir().unwrap();
        let prog = dir.path().join("ccengine");
        std::fs::write(
            &prog,
            format!(
                "#!/bin/sh\necho 'human text' >&2\necho '{}'\necho not-json\necho '{{\"event\":\"done\",\"ok\":true,\"done\":3}}'\nexit 0\n",
                PLAN.replace('\n', " ")
            ),
        )
        .unwrap();
        crate::test_support::make_executable(&prog);
        let (tx, rx) = crossbeam_channel::unbounded();
        let tx2 = tx.clone();
        let _r = Runner::start(
            &prog,
            &args("orbstack", Phase::Planning, false, ""),
            dir.path(),
            move |e| {
                let _ = tx.send(Ok(e));
            },
            move |code, tail| {
                let _ = tx2.send(Err((code, tail)));
            },
        )
        .unwrap();
        let mut events = Vec::new();
        let (code, tail) = loop {
            match rx.recv_timeout(Duration::from_secs(20)).unwrap() {
                Ok(e) => events.push(e),
                Err(t) => break t,
            }
        };
        assert!(matches!(events.first(), Some(Event::Plan(_))));
        assert!(matches!(events.last(), Some(Event::Done(s)) if s.ok && s.done == 3));
        assert_eq!(events.len(), 2, "non-JSON lines are skipped");
        assert!(tail.contains("human text"));
        assert_eq!(code, Some(0));

        // A run that keeps going is killed; the exit is still reported.
        let slow = dir.path().join("slow");
        std::fs::write(&slow, "#!/bin/sh\nexec sleep 30\n").unwrap();
        crate::test_support::make_executable(&slow);
        let (tx, rx) = crossbeam_channel::unbounded();
        let r = Runner::start(&slow, &[], dir.path(), |_| {}, move |code, _| {
            let _ = tx.send(code);
        })
        .unwrap();
        r.kill();
        assert_eq!(rx.recv_timeout(Duration::from_secs(10)).unwrap(), None, "killed: no exit code");
        assert!(Runner::start(&dir.path().join("missing"), &[], dir.path(), |_| {}, |_, _| {}).is_err());
    }
}
