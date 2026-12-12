//! Menu probe: runs every item of the menu bar (the native model, which the in-window bar mirrors)
//! and of the editor's right-click menu through the shell headlessly, on a fixture Cargo project in
//! a Git repository, and records what each one visibly does. A survey, not a gate: `#[ignore]`d,
//! and it refuses to run unless the process is isolated from the real app's state:
//!
//! ```sh
//! P=$(mktemp -d); HOME=$P CODECRAFT_HOME=$P/cc CODECRAFT_CONFIG_DIR=$P/config \
//!   CARGO_HOME=~/.cargo RUSTUP_HOME=~/.rustup CODECRAFT_PROBE_OUT=$P/probe.json \
//!   cargo test -p codecraft-ui-egui --lib menu_probe -- --ignored --nocapture
//! ```
//!
//! Effects are captured instead of applied (no native file dialogs, browser tabs, clipboard or
//! quitting), so an item that only asks for a file reads as "opens a dialog".

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

use egui_kittest::Harness;
use egui_kittest::kittest::NodeT;
use serde_json::{Value, json};

use codecraft_engine::editor_menu::editor_groups;
use codecraft_engine::{CommandError, Effect, registry};
use codecraft_syntax::Language;

use crate::App;
use crate::native_menu::{Node, model};

thread_local! {
    static CAPTURE: RefCell<Option<Vec<Effect>>> = const { RefCell::new(None) };
}

/// Called by `App::apply_effects`: while the probe runs, effects are recorded, not applied.
pub(crate) fn capture(effects: &mut Vec<Effect>) -> bool {
    CAPTURE.with(|c| match c.borrow_mut().as_mut() {
        Some(sink) => {
            sink.append(effects);
            true
        }
        None => false,
    })
}

/// Never run: they leave the sandbox (relaunch the app, spawn Finder) or end the process.
const SKIP: &[&str] =
    &["app.quitRustRover", "app.quitAndKeepWindows", "file.exit", "file.invalidateCaches", "terminal.openClaude"];

fn skipped(id: &str) -> bool {
    SKIP.contains(&id) || id.starts_with("version.") || id.contains("restart") || id.contains("reveal")
}

struct Entry {
    menu: String,
    id: String,
    label: String,
}

fn walk(nodes: &[Node], path: &mut Vec<String>, out: &mut Vec<Entry>) {
    for n in nodes {
        match n {
            Node::Item(it) => {
                out.push(Entry { menu: path.join(" › "), id: it.id.to_string(), label: it.label.clone() })
            }
            Node::Submenu { title, children } => {
                path.push(title.clone());
                walk(children, path, out);
                path.pop();
            }
            Node::Role(_) | Node::Separator => {}
        }
    }
}

fn entries() -> Vec<Entry> {
    let mut out = Vec::new();
    walk(&model(), &mut Vec::new(), &mut out);
    let ctx = "Editor context menu";
    for (id, label) in [
        ("edit.cut", "Cut"),
        ("edit.copy", "Copy"),
        ("edit.paste.paste", "Paste"),
        ("edit.convertCase.camelCase", "Convert Case › camelCase"),
        ("agent.sendToChat", "Send to Chat"),
    ] {
        out.push(Entry { menu: ctx.into(), id: id.into(), label: label.into() });
    }
    for g in editor_groups(Language::Rust) {
        for id in g.ids {
            let label = registry().get(id).map(|c| c.label.to_string()).unwrap_or_else(|| id.to_string());
            out.push(Entry { menu: format!("{ctx} › {}", g.title), id: id.into(), label });
        }
    }
    out
}

// ---------------------------------------------------------------- fixture

fn git(dir: &Path, args: &[&str]) {
    let ok = Command::new("git").args(args).current_dir(dir).output().is_ok_and(|o| o.status.success());
    assert!(ok, "git {args:?}");
}

const MAIN: &str = "fn greet(name: &str) -> String {\n    format!(\"Hello, {name}!\")\n}\n\nfn main() {\n    let who = \"world\";\n    println!(\"{}\", greet(who));\n}\n\n#[cfg(test)]\nmod tests {\n    #[test]\n    fn greets() {\n        assert_eq!(super::greet(\"a\"), \"Hello, a!\");\n    }\n}\n";

/// A committed Cargo project with an uncommitted edit to `src/main.rs`.
fn fixture(base: &Path) -> PathBuf {
    let root = base.join("demo");
    std::fs::create_dir_all(root.join("src")).unwrap();
    std::fs::write(root.join("Cargo.toml"), "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n")
        .unwrap();
    std::fs::write(root.join("README.md"), "# demo\n").unwrap();
    std::fs::write(root.join("src/main.rs"), MAIN).unwrap();
    git(&root, &["init", "-q", "-b", "main"]);
    git(&root, &["-c", "user.name=Probe", "-c", "user.email=probe@example.com", "add", "-A"]);
    git(
        &root,
        &[
            "-c",
            "user.name=Probe",
            "-c",
            "user.email=probe@example.com",
            "-c",
            "commit.gpgsign=false",
            "commit",
            "-qm",
            "initial",
        ],
    );
    std::fs::write(root.join("src/main.rs"), MAIN.replace("Hello", "Hi")).unwrap();
    root
}

// ---------------------------------------------------------------- one item

fn labels(h: &Harness<'_, App>) -> BTreeSet<String> {
    h.root()
        .children_recursive()
        .filter_map(|n| {
            let a = n.accesskit_node();
            let l = a.label().or_else(|| a.value()).unwrap_or_default();
            let l = l.trim().to_string();
            (!l.is_empty() && l.len() < 120).then_some(l)
        })
        .collect()
}

fn settle(h: &mut Harness<'_, App>, max: Duration) {
    let start = Instant::now();
    h.run_steps(3);
    while start.elapsed() < max {
        let busy = {
            let s = &h.state().session;
            s.vcs.busy() || s.jobs_running()
        };
        if !busy {
            break;
        }
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(20));
    }
    h.run_steps(3);
}

fn harness(root: &Path, home: &Path) -> Harness<'static, App> {
    let root = root.to_path_buf();
    let home = home.to_path_buf();
    let mut h = Harness::builder().with_size(egui::vec2(1400.0, 900.0)).build_eframe(move |_| {
        let mut app = App::ephemeral(None);
        app.session.lsp_enabled = lsp();
        app.session.isolate_home(&home);
        app.session.allow_network_lookups(false);
        // Like the setup the survey was asked for: toolbar hidden.
        app.session.ws.settings.show_toolbar = false;
        crate::run_command(&mut app.session, &mut app.ui, "file.open", &json!({ "path": root }));
        app
    });
    settle(&mut h, Duration::from_secs(10));
    let main = h.state().session.project_root().map(|r| r.join("src/main.rs"));
    if let Some(main) = main {
        let s = &mut h.state_mut().session;
        let _ = s.execute("file.open", &json!({ "path": main }));
        // Caret on `greet` in `main` (an identifier refactorings and navigation can use).
        let offset = MAIN.find("greet(who").unwrap_or(0) + 2;
        let _ = s.execute("editor.click", &json!({ "offset": offset }));
    }
    settle(&mut h, Duration::from_secs(5));
    if lsp() {
        // rust-analyzer up and the project indexed enough to answer.
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(90)
            && h.state().session.enabled("edit.findUsages.findUsages").is_err()
        {
            h.run_steps(1);
            std::thread::sleep(Duration::from_millis(50));
        }
        wait(&mut h, Duration::from_secs(4));
    }
    h
}

/// `CODECRAFT_PROBE_LSP=1`: run rust-analyzer (slow: it starts for every item).
fn lsp() -> bool {
    std::env::var_os("CODECRAFT_PROBE_LSP").is_some()
}

/// Keep frames coming for `d` (language-server replies arrive asynchronously).
fn wait(h: &mut Harness<'_, App>, d: Duration) {
    let start = Instant::now();
    while start.elapsed() < d {
        h.run_steps(1);
        std::thread::sleep(Duration::from_millis(30));
    }
}

/// Pixels that differ between `before` and `after`, ignoring those that already differ between the
/// two `before` shots.
fn changed_pixels(a: &image::RgbaImage, b: &image::RgbaImage, after: &image::RgbaImage) -> usize {
    let differ =
        |x: &image::Rgba<u8>, y: &image::Rgba<u8>| x.0.iter().zip(y.0.iter()).any(|(p, q)| p.abs_diff(*q) > 24);
    a.pixels().zip(b.pixels()).zip(after.pixels()).filter(|((x, y), z)| !differ(x, y) && differ(y, z)).count()
}

fn describe(e: &Effect) -> String {
    match e {
        Effect::CopyToClipboard(t) => format!("copies to clipboard ({} chars)", t.chars().count()),
        Effect::PickOpenPath | Effect::PickNewProjectPath => "opens a native folder/file dialog".into(),
        Effect::PickFile { title, .. } | Effect::PickFolder { title, .. } => format!("opens a native dialog “{title}”"),
        Effect::Quit => "quits".into(),
        Effect::FocusEditor => "focuses the editor".into(),
        Effect::OpenUrl(u) => format!("opens {u}"),
        Effect::OpenProjectWindow(p) => format!("opens a project window ({})", p.display()),
        Effect::SwitchProjectWindow(_) => "switches project window".into(),
        Effect::SetFullScreen(on) => format!("full screen {on}"),
    }
}

fn probe(e: &Entry, root: &Path, home: &Path) -> Value {
    let base = json!({ "menu": e.menu, "id": e.id, "label": e.label });
    let mut out = base.as_object().cloned().unwrap_or_default();
    if !registry().contains(&e.id) {
        out.insert("verdict".into(), json!("not-implemented"));
        return Value::Object(out);
    }
    if skipped(&e.id) {
        out.insert("verdict".into(), json!("skipped"));
        return Value::Object(out);
    }
    let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        let mut h = harness(root, home);
        let before = labels(&h);
        // Two renders a moment apart: pixels that differ between them (the caret blinking) are noise.
        let shot0 = h.render().ok();
        std::thread::sleep(Duration::from_millis(600));
        h.run_steps(2);
        let shot1 = h.render().ok();
        let status_before = h.state().session.status.clone();
        let enabled = h.state().session.enabled(&e.id);
        if let Err(why) = enabled {
            return json!({ "verdict": "disabled", "detail": why });
        }
        let params = crate::platform_params(&e.id);
        let r = h.state_mut().session.execute(&e.id, &params);
        CAPTURE.with(|c| *c.borrow_mut() = Some(Vec::new()));
        let mut effects = std::mem::take(&mut h.state_mut().session.effects);
        settle(&mut h, Duration::from_secs(8));
        if lsp() {
            wait(&mut h, Duration::from_secs(3));
        }
        CAPTURE.with(|c| effects.extend(c.borrow_mut().take().unwrap_or_default()));
        let after = labels(&h);
        let status = h.state().session.status.clone();
        let added: Vec<&String> = after.difference(&before).take(8).collect();
        let removed = before.difference(&after).count();
        let pixels = match (shot0, shot1, h.render().ok()) {
            (Some(a), Some(b), Some(c)) if a.dimensions() == c.dimensions() => changed_pixels(&a, &b, &c),
            _ => 0,
        };
        let effects: Vec<String> = effects.iter().filter(|e| !matches!(e, Effect::FocusEditor)).map(describe).collect();
        let status = (status != status_before && !status.is_empty()).then_some(status);
        let verdict = match &r {
            Err(CommandError::Disabled(_)) => "disabled",
            Err(CommandError::BadParams(_)) => "needs-params",
            Err(_) => "error",
            Ok(_) if !effects.is_empty() || !added.is_empty() || removed > 0 => "works",
            Ok(_) if pixels > 50 => "works-paint-only",
            Ok(_) if status.is_some() => "status-only",
            Ok(_) => "no-visible-change",
        };
        json!({
            "verdict": verdict,
            "error": r.as_ref().err().map(ToString::to_string),
            "result": r.ok().filter(|v| !v.is_null()).map(|v| { let s = v.to_string(); s.chars().take(160).collect::<String>() }),
            "status": status,
            "effects": effects,
            "added": added,
            "removed": removed,
            "pixels": pixels,
        })
    }));
    CAPTURE.with(|c| *c.borrow_mut() = None);
    let v = result.unwrap_or_else(|p| {
        let msg = p.downcast_ref::<String>().cloned().or_else(|| p.downcast_ref::<&str>().map(|s| s.to_string()));
        // The real app opens these dialogs on the main thread; headless, `rfd` refuses.
        if msg.as_deref().is_some_and(|m| m.contains("RFD")) {
            json!({ "verdict": "works", "effects": ["opens a native file dialog (directly from the UI)"] })
        } else {
            json!({ "verdict": "panic", "error": msg })
        }
    });
    if let Value::Object(m) = v {
        out.extend(m);
    }
    Value::Object(out)
}

#[test]
#[ignore = "survey: run with isolated HOME/CODECRAFT_HOME/CODECRAFT_CONFIG_DIR (see module docs)"]
fn menu_probe() {
    let out = std::env::var_os("CODECRAFT_PROBE_OUT").map(PathBuf::from).expect("set CODECRAFT_PROBE_OUT");
    let home = PathBuf::from(std::env::var_os("HOME").expect("HOME"));
    for var in ["CODECRAFT_HOME", "CODECRAFT_CONFIG_DIR"] {
        let v = PathBuf::from(std::env::var_os(var).unwrap_or_else(|| panic!("set {var}")));
        assert!(v.starts_with(&home), "{var} must be inside the isolated HOME");
    }
    assert!(
        !home.join("Library/Application Support/CodeCraft/state.json").exists(),
        "HOME looks like a real home directory; run with an isolated HOME"
    );
    let base = out.parent().unwrap_or(Path::new(".")).join("probe-work");
    std::fs::create_dir_all(&base).unwrap();
    let only = std::env::var("CODECRAFT_PROBE_ONLY").ok();
    let all = entries();
    let mut results = Vec::new();
    for (i, e) in all.iter().enumerate() {
        // A comma-separated list of exact ids, or one substring.
        if only.as_ref().is_some_and(|o| {
            if o.contains(',') { !o.split(',').any(|x| x == e.id) } else { !e.id.contains(o.as_str()) }
        }) {
            continue;
        }
        // A fresh project per item: items must not see each other's leftovers.
        let dir = base.join(format!("p{i}"));
        let root = fixture(&dir);
        let item_home = dir.join("home");
        std::fs::create_dir_all(&item_home).unwrap();
        let started = Instant::now();
        let mut r = probe(e, &root, &item_home);
        if let Value::Object(m) = &mut r {
            m.insert("ms".into(), json!(started.elapsed().as_millis() as u64));
        }
        eprintln!("[{}/{}] {} {} → {}", i + 1, all.len(), e.menu, e.id, r["verdict"]);
        results.push(r);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::write(&out, serde_json::to_string_pretty(&results).unwrap()).unwrap();
    }
}
