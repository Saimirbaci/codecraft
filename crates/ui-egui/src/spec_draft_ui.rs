//! The Spec View's drafting controls: "Draft Spec from Code…" (`spec.bootstrap`), the draft's
//! progress chip and "Check draft" (`spec.verifyDraft`), linking evidence (`spec.link`), confirming
//! inferred requirements (`spec.confirm`) and the collapsed "Spec-driven" settings
//! (`spec.setConfig`).
//!
//! Everything here is something the user presses inside the Spec View (or the Project view's
//! directory menu). Nothing starts, prompts or polls on its own: the only thing read in the
//! background of a frame is the project's config (and, once a draft was started, the engine's
//! list of drafts so the chip can follow the job). Every action is queued and then run as the
//! engine command of that name; the view only keeps what the user typed and the last results.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use egui::{Key, RichText, Sense};
use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_spec::{Feature, Requirement};

use crate::theme::Theme;

/// Where the state lives in the egui context (shared with the Project view's menu).
const STATE_ID: &str = "spec-draft-ui";
/// Seconds between two idle reads of the config.
const IDLE_REFRESH: f64 = 2.0;

/// `Draft Spec from Code…` form.
#[derive(Clone, Debug, Default)]
struct Form {
    /// Directory to read (empty: the project root).
    scope: String,
    /// Feature name (empty: the engine picks one from the directory).
    feature: String,
    /// Add requirements to an existing feature.
    extend: bool,
    error: Option<String>,
    focus: bool,
}

#[derive(Clone, Debug)]
struct Notice {
    text: String,
    error: bool,
}

#[derive(Clone, Debug)]
struct Cache {
    at: f64,
    fingerprint: String,
    config: Value,
    rows: Vec<Value>,
}

/// The state of the drafting controls.
#[derive(Clone, Debug, Default)]
pub(crate) struct Draft {
    form: Option<Form>,
    /// Latest `spec.verifyDraft` result per feature.
    verify: BTreeMap<String, Value>,
    /// The feature whose "Confirm All Inferred" is waiting for the user's yes.
    confirm_all: Option<String>,
    notice: Option<Notice>,
    /// A draft was started from this view: follow the engine's list of drafts.
    started: bool,
    dirty: bool,
    cache: Option<Cache>,
    /// Commands the user asked for this frame, run by [`Draft::run`].
    queue: Vec<(String, Value)>,
    /// A draft chip was clicked: show that job in the Agent tool window.
    pub(crate) open_job: Option<u64>,
}

/// Take the state out of the egui context.
pub(crate) fn load(ctx: &egui::Context) -> Draft {
    ctx.data(|d| d.get_temp::<Draft>(egui::Id::new(STATE_ID))).unwrap_or_default()
}

/// Put it back.
pub(crate) fn store(ctx: &egui::Context, draft: Draft) {
    ctx.data_mut(|d| d.insert_temp(egui::Id::new(STATE_ID), draft));
}

/// Open the form for `scope` (the Project view's directory menu). The Spec View must be shown by
/// the caller.
pub(crate) fn request_form(ctx: &egui::Context, scope: String) {
    let mut draft = load(ctx);
    draft.form = Some(Form { scope, focus: true, ..Form::default() });
    store(ctx, draft);
}

fn rel_or_abs(root: Option<&Path>, path: &str) -> PathBuf {
    let p = Path::new(path);
    match root {
        Some(root) if p.is_relative() => root.join(p),
        _ => p.to_path_buf(),
    }
}

fn status_of(row: &Value) -> &str {
    row["bootstrapJob"]["status"].as_str().unwrap_or("")
}

fn working_of(row: &Value) -> bool {
    row["bootstrapJob"]["working"].as_bool().unwrap_or(false)
}

impl Draft {
    // ------------------------------------------------------------ reading engine state

    /// The project's config and, once a draft was started, the list of drafts. Re-read when
    /// something it depends on changed, while a draft is working, and every few seconds.
    pub(crate) fn refresh(&mut self, s: &mut Session, now: f64) {
        let active = self.started || !s.spec.bootstraps.is_empty();
        let mut fingerprint = format!("{}", s.spec.features.len());
        // A change to the config file (from here, the CLI or an editor) is seen at once.
        if let Some(root) = s.project_root()
            && let Ok(meta) = std::fs::metadata(root.join("specs").join("config.toml"))
        {
            fingerprint.push_str(&format!("|cfg:{}:{:?}", meta.len(), meta.modified().ok()));
        }
        for (name, sj) in &s.spec.bootstraps {
            let status = s.agents.job(sj.job).map(|j| j.status.label()).unwrap_or("");
            fingerprint.push_str(&format!("|{name}:{status}"));
        }
        for f in &s.spec.features {
            let inferred = f.requirements.iter().filter(|r| r.inferred).count();
            fingerprint.push_str(&format!("|{}:{}:{inferred}", f.name, f.requirements.len()));
        }
        let stale = match &self.cache {
            None => true,
            Some(c) => {
                self.dirty
                    || c.fingerprint != fingerprint
                    || c.rows.iter().any(working_of)
                    || now < c.at
                    || now - c.at > IDLE_REFRESH
            }
        };
        if !stale {
            return;
        }
        self.dirty = false;
        let (config, rows) = if active {
            match s.execute("spec.list", &json!({})) {
                Ok(v) => (v["config"].clone(), v["bootstraps"].as_array().cloned().unwrap_or_default()),
                Err(_) => (Value::Null, Vec::new()),
            }
        } else {
            (s.execute("spec.config", &json!({})).unwrap_or(Value::Null), Vec::new())
        };
        self.cache = Some(Cache { at: now, fingerprint, config, rows });
    }

    fn rows(&self) -> &[Value] {
        self.cache.as_ref().map(|c| c.rows.as_slice()).unwrap_or(&[])
    }

    fn config_str(&self, key: &str, default: &'static str) -> String {
        let v = self.cache.as_ref().map(|c| &c.config[key]);
        match v {
            Some(Value::String(s)) => s.clone(),
            Some(Value::Number(n)) => n.to_string(),
            _ => default.to_string(),
        }
    }

    /// Whether any draft is working, so the view should look again soon.
    pub(crate) fn working(&self) -> bool {
        self.rows().iter().any(working_of)
    }

    // ------------------------------------------------------------ running the queue

    /// Run what was asked for this frame. Refusals are explained in the view.
    pub(crate) fn run(&mut self, s: &mut Session) {
        for (id, params) in std::mem::take(&mut self.queue) {
            self.dirty = true;
            match s.execute(&id, &params) {
                Ok(v) => self.done(&id, &params, &v),
                Err(e) => self.refused(&id, e.to_string()),
            }
        }
    }

    fn done(&mut self, id: &str, params: &Value, v: &Value) {
        let feature = params["feature"].as_str().unwrap_or("").to_string();
        match id {
            "spec.bootstrap" => {
                self.form = None;
                self.started = true;
                self.notice = None;
            }
            "spec.verifyDraft" => {
                self.verify.insert(feature, v.clone());
                self.notice = None;
            }
            "spec.link" => {
                let n = |k: &str| v[k].as_array().map_or(0, Vec::len);
                let skipped = n("skipped");
                let mut text = format!("Linked {} item(s), {} already linked", n("linked"), n("alreadyLinked"));
                if skipped > 0 {
                    text.push_str(&format!(", {skipped} skipped"));
                }
                self.notice = Some(Notice { text, error: false });
            }
            "spec.confirm" => {
                self.confirm_all = None;
                let n = v["confirmed"].as_array().map_or(0, Vec::len);
                self.notice = Some(Notice { text: format!("Confirmed {n} requirement(s)"), error: false });
            }
            _ => {}
        }
    }

    fn refused(&mut self, id: &str, message: String) {
        if id == "spec.bootstrap"
            && let Some(form) = self.form.as_mut()
        {
            form.error = Some(message);
            return;
        }
        // A rescan in flight is not a failure: say so quietly.
        let calm = message.contains("still being scanned");
        let text =
            if calm { "The project is still being scanned. Try again in a moment.".to_string() } else { message };
        self.notice = Some(Notice { text, error: !calm });
    }

    // ------------------------------------------------------------ top of the view

    /// The last result of a link / confirm / check, and the drafting form.
    pub(crate) fn top(&mut self, ui: &mut egui::Ui, s: &Session, theme: &Theme) {
        if let Some(n) = &self.notice {
            let mut dismissed = false;
            ui.horizontal_wrapped(|ui| {
                let color = if n.error { theme.error } else { theme.text_muted };
                ui.label(RichText::new(&n.text).small().color(color));
                dismissed = ui.add(egui::Button::new("✕").small().frame(false)).on_hover_text("Dismiss").clicked();
            });
            if dismissed {
                self.notice = None;
            }
        }
        let root = s.project_root();
        let mut start = None;
        let mut cancel = false;
        if let Some(form) = self.form.as_mut() {
            let first = form.focus;
            let frame = egui::Frame::group(ui.style()).show(ui, |ui| {
                let title = if form.extend { format!("Extend {} from code", form.feature) } else { "Draft Spec from Code".into() };
                ui.label(RichText::new(title).small().strong());
                ui.label(
                    RichText::new("A coding agent reads the code and drafts requirements marked [inferred]; you review them as a diff.")
                        .small()
                        .color(theme.text_muted),
                );
                let scope = ui.add(
                    egui::TextEdit::singleline(&mut form.scope).hint_text("Directory (empty: project root)").desired_width(f32::INFINITY),
                );
                if !form.extend {
                    let base = Path::new(form.scope.trim()).file_name().or_else(|| root.as_deref().and_then(Path::file_name));
                    let default = codecraft_spec::slug(&base.map(|n| n.to_string_lossy().into_owned()).unwrap_or_default());
                    ui.add(
                        egui::TextEdit::singleline(&mut form.feature)
                            .hint_text(format!("Feature name (default: {default})"))
                            .desired_width(f32::INFINITY),
                    );
                }
                if form.focus {
                    scope.request_focus();
                    form.focus = false;
                }
                if let Some(e) = &form.error {
                    ui.label(RichText::new(e).small().color(theme.error));
                }
                ui.horizontal(|ui| {
                    if ui.button("Start Drafting").clicked() {
                        let mut p = json!({ "extend": form.extend });
                        let dir = form.scope.trim();
                        if !dir.is_empty() && dir != "." {
                            p["path"] = json!(dir);
                        }
                        if !form.feature.trim().is_empty() {
                            p["feature"] = json!(form.feature.trim());
                        }
                        start = Some(p);
                    }
                    let escape = scope.has_focus() && ui.input(|i| i.key_pressed(Key::Escape));
                    if ui.button("Cancel").clicked() || escape {
                        cancel = true;
                    }
                });
            });
            if first {
                frame.response.scroll_to_me(Some(egui::Align::Center));
            }
        }
        if let Some(p) = start {
            self.queue.push(("spec.bootstrap".into(), p));
        }
        if cancel {
            self.form = None;
        }
    }

    /// Drafts whose feature does not exist (yet): preparing, working, or failed.
    pub(crate) fn pending_rows(&mut self, ui: &mut egui::Ui, s: &Session, theme: &Theme) {
        let rows: Vec<Value> = self
            .rows()
            .iter()
            .filter(|r| r["feature"].as_str().is_some_and(|n| s.spec.feature(n).is_none()))
            .cloned()
            .collect();
        for row in &rows {
            let name = row["feature"].as_str().unwrap_or("");
            ui.horizontal(|ui| {
                ui.label(RichText::new(name).strong());
                self.chip(ui, theme, row);
            });
            self.row_error(ui, theme, row);
        }
    }

    fn chip(&mut self, ui: &mut egui::Ui, theme: &Theme, row: &Value) {
        let status = status_of(row);
        let color = match status {
            "failed" | "interrupted" => theme.error,
            _ if working_of(row) => theme.accent,
            _ => theme.text_muted,
        };
        let chip = ui
            .add(egui::Button::new(RichText::new(format!("Draft · {status}")).small().color(color)).frame(false))
            .on_hover_text("Show the agent job in the Agent tool window");
        if chip.clicked()
            && let Some(job) = row["bootstrapJob"]["id"].as_u64().or_else(|| row["job"].as_u64())
        {
            self.open_job = Some(job);
        }
    }

    fn row_error(&self, ui: &mut egui::Ui, theme: &Theme, row: &Value) {
        if let Some(error) = row["error"].as_str() {
            ui.label(RichText::new(error).small().color(theme.error));
        }
    }

    // ------------------------------------------------------------ empty state

    /// The empty state; true when "New Spec…" was pressed.
    pub(crate) fn empty_state(&mut self, ui: &mut egui::Ui, theme: &Theme) -> bool {
        ui.add_space(4.0);
        ui.label(RichText::new("No specs yet.").strong());
        ui.label(
            RichText::new(
                "A spec is a folder specs/<feature>/ with requirements.md, design.md and tasks.md. \
                 Requirements have ids (REQ-1); code points at them with `// spec: REQ-1` or #[spec(\"REQ-1\")].",
            )
            .color(theme.text_muted)
            .small(),
        );
        if self.config_str("mode", "off") != "off" {
            ui.label(
                RichText::new(
                    "This project already has code: Draft Spec from Code lets an agent write the first requirements from what it does today, for you to review.",
                )
                .color(theme.text_muted)
                .small(),
            );
        }
        let mut new_spec = false;
        ui.horizontal_wrapped(|ui| {
            new_spec = ui.button("New Spec…").on_hover_text("Create specs/<name>/").clicked();
            if ui
                .button("Draft Spec from Code…")
                .on_hover_text("An agent reads the code and drafts the requirements; you review them")
                .clicked()
            {
                self.form = Some(Form { focus: true, ..Form::default() });
            }
        });
        new_spec
    }

    // ------------------------------------------------------------ feature

    /// Entries of a feature header's context menu.
    pub(crate) fn feature_menu(&mut self, ui: &mut egui::Ui, f: &Feature) {
        let inferred = f.requirements.iter().filter(|r| r.inferred).count();
        let evidenced = f.requirements.iter().any(|r| !r.evidence.is_empty());
        ui.separator();
        if ui
            .button("Extend from code…")
            .on_hover_text("An agent adds requirements for code no requirement covers")
            .clicked()
        {
            self.form = Some(Form { feature: f.name.clone(), extend: true, focus: true, ..Form::default() });
            ui.close();
        }
        if inferred > 0 && ui.button("Check Draft").clicked() {
            self.queue.push(("spec.verifyDraft".into(), json!({ "feature": f.name })));
            ui.close();
        }
        if evidenced
            && ui
                .button("Link All Evidence")
                .on_hover_text("Put // spec: REQ-n above the code each Evidence line names")
                .clicked()
        {
            self.queue.push(("spec.link".into(), json!({ "feature": f.name })));
            ui.close();
        }
        if inferred > 0 && ui.button("Confirm All Inferred…").clicked() {
            self.confirm_all = Some(f.name.clone());
            ui.close();
        }
    }

    /// Entries of a requirement's context menu.
    pub(crate) fn requirement_menu(&mut self, ui: &mut egui::Ui, f: &Feature, r: &Requirement) {
        if r.evidence.is_empty() && !r.inferred {
            return;
        }
        ui.separator();
        if !r.evidence.is_empty()
            && ui.button("Link Evidence").on_hover_text("Put // spec: above the code the Evidence lines name").clicked()
        {
            self.queue.push(("spec.link".into(), json!({ "feature": f.name, "id": r.id })));
            ui.close();
        }
        if r.inferred
            && ui.button("Confirm").on_hover_text("I have read it: it describes what the code should do").clicked()
        {
            self.queue.push(("spec.confirm".into(), json!({ "feature": f.name, "id": r.id })));
            ui.close();
        }
    }

    /// Under a feature: its draft chip and "Check draft", the confirm question, the check result.
    pub(crate) fn feature_extras(&mut self, ui: &mut egui::Ui, s: &Session, theme: &Theme, f: &Feature) {
        let row = self.rows().iter().find(|r| r["feature"].as_str() == Some(f.name.as_str())).cloned();
        if let Some(row) = &row {
            ui.horizontal(|ui| {
                ui.add_space(8.0);
                self.chip(ui, theme, row);
                if !working_of(row)
                    && status_of(row) != "failed"
                    && ui
                        .add(egui::Button::new(RichText::new("Check draft").small()))
                        .on_hover_text("Check the draft's evidence and EARS form (runs once; press again to re-check)")
                        .clicked()
                {
                    self.queue.push(("spec.verifyDraft".into(), json!({ "feature": f.name })));
                }
            });
            self.row_error(ui, theme, row);
        }
        if self.confirm_all.as_deref() == Some(f.name.as_str()) {
            let n = f.requirements.iter().filter(|r| r.inferred).count();
            let mut answer = None;
            egui::Frame::group(ui.style()).show(ui, |ui| {
                ui.label(RichText::new("Confirm all inferred").small().strong());
                ui.label(
                    RichText::new(format!(
                        "I have read these {n} requirements. Confirming removes [inferred] and records them as implemented."
                    ))
                    .small(),
                );
                ui.horizontal(|ui| {
                    if ui.button(format!("Confirm {n}")).clicked() {
                        answer = Some(true);
                    }
                    if ui.button("Cancel").clicked() {
                        answer = Some(false);
                    }
                });
            });
            match answer {
                Some(true) => self.queue.push(("spec.confirm".into(), json!({ "feature": f.name }))),
                Some(false) => self.confirm_all = None,
                None => {}
            }
        }
        if self.verify.contains_key(&f.name) {
            self.verify_result(ui, s, theme, &f.name);
        }
    }

    fn verify_result(&mut self, ui: &mut egui::Ui, s: &Session, theme: &Theme, feature: &str) {
        let Some(v) = self.verify.get(feature).cloned() else { return };
        let root = s.project_root();
        let count = |k: &str| v[k].as_array().map_or(0, Vec::len);
        let coverage = format!(
            "{}/{}",
            v["coverage"]["covered"].as_u64().unwrap_or(0),
            v["coverage"]["total"].as_u64().unwrap_or(0)
        );
        let mut dismiss = false;
        let mut open: Option<PathBuf> = None;
        egui::Frame::group(ui.style()).show(ui, |ui| {
            ui.horizontal(|ui| {
                ui.label(RichText::new("Draft check").small().strong());
                ui.label(
                    RichText::new(format!(
                        "{} requirement(s), {} inferred · coverage {coverage}",
                        v["requirements"].as_u64().unwrap_or(0),
                        v["inferred"].as_u64().unwrap_or(0)
                    ))
                    .small()
                    .color(theme.text_muted),
                );
                dismiss = ui.add(egui::Button::new("✕").small().frame(false)).on_hover_text("Hide").clicked();
            });
            if v["unchecked"].as_u64().unwrap_or(0) > 0 {
                ui.label(
                    RichText::new("Some evidence files were not checked (too many).").small().color(theme.warning),
                );
            }
            let (without, bad, not_ears) = (count("withoutEvidence"), count("badEvidence"), count("notEars"));
            if without + bad + not_ears == 0 {
                ui.label(RichText::new("No problems found.").small().color(theme.success));
            }
            let ids = |ui: &mut egui::Ui, key: &str| {
                for id in v[key].as_array().into_iter().flatten().filter_map(Value::as_str) {
                    ui.label(RichText::new(id).monospace().small());
                }
            };
            if without > 0 {
                egui::CollapsingHeader::new(
                    RichText::new(format!("Without evidence ({without})")).small().color(theme.warning),
                )
                .id_salt(("spec-verify", feature, "without"))
                .show(ui, |ui| ids(ui, "withoutEvidence"));
            }
            if bad > 0 {
                egui::CollapsingHeader::new(
                    RichText::new(format!("Bad evidence ({bad})")).small().color(theme.warning),
                )
                .id_salt(("spec-verify", feature, "bad"))
                .show(ui, |ui| {
                    for e in v["badEvidence"].as_array().into_iter().flatten() {
                        let path = e["path"].as_str().unwrap_or("");
                        let mut text = format!("{}  {path}", e["id"].as_str().unwrap_or(""));
                        if let Some(sym) = e["symbol"].as_str() {
                            text.push_str(&format!(": {sym}"));
                        }
                        text.push_str(&format!("  ({})", e["reason"].as_str().unwrap_or("")));
                        let label = egui::Label::new(RichText::new(text).monospace().small().color(theme.link))
                            .truncate()
                            .sense(Sense::click());
                        if ui.add(label).on_hover_text("Open the file").clicked() {
                            open = Some(rel_or_abs(root.as_deref(), path));
                        }
                    }
                });
            }
            if not_ears > 0 {
                egui::CollapsingHeader::new(
                    RichText::new(format!("Not in EARS form ({not_ears})")).small().color(theme.warning),
                )
                .id_salt(("spec-verify", feature, "ears"))
                .show(ui, |ui| ids(ui, "notEars"));
            }
        });
        if let Some(path) = open {
            self.queue.push(("spec.openLink".into(), json!({ "path": path, "line": 1 })));
        }
        if dismiss {
            self.verify.remove(feature);
        }
    }

    // ------------------------------------------------------------ settings

    /// The collapsed "Spec-driven" section: `specs/config.toml` as combo boxes.
    pub(crate) fn settings(&mut self, ui: &mut egui::Ui, theme: &Theme) {
        let mode = self.config_str("mode", "off");
        egui::CollapsingHeader::new(RichText::new("Spec-driven").small().color(theme.text_muted))
            .id_salt("spec-settings")
            .default_open(false)
            .show(ui, |ui| {
                if mode == "off" {
                    ui.label(
                        RichText::new(
                            "Spec-driven workflow is off. The Spec View only tracks specs; set Mode to Assist to see drafting hints.",
                        )
                        .small()
                        .color(theme.text_muted),
                    );
                }
                let rounds: Vec<String> = (1..=10).map(|n| n.to_string()).collect();
                let rows: [(&str, &str, &str, Vec<&str>); 4] = [
                    ("Mode", "mode", "off", vec!["off", "assist", "driven"]),
                    ("Verification", "verification", "tests", vec!["tests", "strong", "formal"]),
                    ("Autonomy", "autonomy", "manual", vec!["manual", "guided", "autonomous"]),
                    ("Max rounds", "maxRounds", "3", rounds.iter().map(String::as_str).collect()),
                ];
                for (label, key, default, options) in rows {
                    let current = self.config_str(key, default);
                    ui.horizontal(|ui| {
                        ui.label(RichText::new(label).small());
                        egui::ComboBox::from_id_salt(("spec-config", key)).selected_text(current.clone()).show_ui(ui, |ui| {
                            for o in options {
                                if ui.selectable_label(current == o, o).clicked() && current != o {
                                    let value = if key == "maxRounds" { json!(o.parse::<u32>().unwrap_or(3)) } else { json!(o) };
                                    self.queue.push(("spec.setConfig".into(), json!({ key: value })));
                                }
                            }
                        });
                    });
                }
            });
    }
}
