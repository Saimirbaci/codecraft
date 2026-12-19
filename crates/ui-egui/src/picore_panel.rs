//! The PI Core tool window: start runs, review each gated action (proceed, edit, reject with
//! feedback, abort), control runs (pause, step, stop), edit the gate scope live, browse the
//! journal, annotate events and export the run. Every action is a `picore.*` command.

use egui::{Color32, RichText, ScrollArea};
use serde_json::{Value, json};

use codecraft_engine::Session;
use codecraft_engine::picore::{DaemonStatus, GatePreset, PiRun};
use codecraft_picore::client::PROVIDERS;
use codecraft_picore::scope::{ACTION_KINDS, kind_label};
use codecraft_picore::{EventClass, GateMode, Policy};

use crate::theme::Theme;
use crate::{UiState, run_command};

/// Largest payload shown or edited in full; longer ones are cut in the viewer.
const MAX_SHOWN: usize = 60_000;

/// View state of the PI Core window.
#[derive(Default)]
pub struct PiCoreUi {
    prompt: String,
    provider: Option<String>,
    model: Option<String>,
    gates: Option<GatePreset>,
    worktree: bool,
    plan: bool,
    show_new: bool,
    daemon_path: Option<String>,
    /// The edited payload for the parked action: (action id, text).
    edit: Option<(String, String)>,
    feedback: String,
    edit_error: Option<String>,
    new_rule: String,
    new_rule_block: bool,
    show_details: bool,
    selected_event: Option<String>,
    labels: String,
    note: String,
}

pub fn show(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState) {
    s.picore.ensure_loaded();
    let theme = st.theme.clone();
    header(ui, s, st, &theme);
    ui.separator();
    if st.picore.show_new || s.picore.runs.is_empty() {
        new_run(ui, s, st, &theme);
        ui.separator();
    }
    let Some(key) = s.picore.selected else { return };
    let Some(run) = s.picore.run(key) else { return };
    let run_summary = (run.status(), run.error.clone(), run.message.clone());
    run_toolbar(ui, s, st, &theme, key, &run_summary);
    pending_card(ui, s, st, &theme, key);
    egui::CollapsingHeader::new("Gates").id_salt(("picore-gates", key)).default_open(false).show(ui, |ui| {
        gates(ui, s, st, &theme);
    });
    timeline(ui, s, st, &theme, key);
}

fn header(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState, theme: &Theme) {
    ui.horizontal(|ui| {
        let (text, color) = match &s.picore.daemon_status {
            DaemonStatus::Stopped => ("Daemon: stopped".to_string(), theme.text_muted),
            DaemonStatus::Running { pid, port } => (format!("Daemon: running (pid {pid}, port {port})"), theme.success),
            DaemonStatus::Failed(e) => (format!("Daemon: {}", codecraft_picore::first_line(e)), theme.error),
        };
        ui.label(RichText::new(text).color(color).small());
        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
            if matches!(s.picore.daemon_status, DaemonStatus::Running { .. })
                && ui.small_button("Stop daemon").on_hover_text("Stops every run; journals are kept").clicked()
            {
                run_command(s, st, "picore.stopDaemon", &Value::Null);
            }
            if ui.small_button(if st.picore.show_new { "Hide new run" } else { "New run…" }).clicked() {
                st.picore.show_new = !st.picore.show_new;
            }
            let selected_title = s
                .picore
                .selected_run()
                .map(|r| format!("#{} {}", r.key, short(&r.title(), 40)))
                .unwrap_or_else(|| "No run".into());
            let mut pick = None;
            egui::ComboBox::from_id_salt("picore-run-pick").selected_text(selected_title).width(260.0).show_ui(
                ui,
                |ui| {
                    for r in &s.picore.runs {
                        let label = format!("#{} {} — {}", r.key, short(&r.title(), 40), r.status());
                        if ui.selectable_label(s.picore.selected == Some(r.key), label).clicked() {
                            pick = Some(r.key);
                        }
                    }
                },
            );
            if let Some(k) = pick {
                run_command(s, st, "picore.select", &json!({ "run": k }));
            }
        });
    });
}

fn new_run(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState, theme: &Theme) {
    let defaults = s.picore.settings.clone();
    let d = &mut st.picore;
    ui.label(RichText::new("New PI Core run").strong());
    ui.add(
        egui::TextEdit::multiline(&mut d.prompt)
            .hint_text("What should the agent do? Every gated action waits for you here.")
            .desired_rows(3)
            .desired_width(f32::INFINITY),
    );
    let provider = d.provider.get_or_insert_with(|| defaults.provider.clone());
    let model = d.model.get_or_insert_with(|| defaults.model.clone().unwrap_or_default());
    let gates = d.gates.get_or_insert(defaults.gates);
    ui.horizontal_wrapped(|ui| {
        egui::ComboBox::from_label("Provider").selected_text(provider.as_str()).show_ui(ui, |ui| {
            for p in PROVIDERS {
                ui.selectable_value(provider, p.to_string(), p);
            }
        });
        ui.label("Model");
        ui.add(egui::TextEdit::singleline(model).desired_width(160.0).hint_text("e.g. claude-sonnet-5-5"));
        egui::ComboBox::from_label("Gates").selected_text(gates.label()).show_ui(ui, |ui| {
            for g in GatePreset::ALL {
                ui.selectable_value(gates, g, g.label());
            }
        });
        ui.checkbox(&mut d.worktree, "Worktree").on_hover_text("Run in a detached git worktree of the project");
        ui.checkbox(&mut d.plan, "Plan").on_hover_text("Grounded plan → verify → controller pipeline");
    });
    let workspace = s.project_root();
    ui.horizontal(|ui| {
        let can_start = !d.prompt.trim().is_empty() && workspace.is_some();
        if ui.add_enabled(can_start, egui::Button::new("Start run")).clicked() {
            let params = json!({
                "prompt": d.prompt, "provider": provider, "model": model, "gates": gates.id(),
                "worktree": d.worktree, "plan": d.plan,
            });
            match s.execute("picore.start", &params) {
                Ok(_) => {
                    d.prompt.clear();
                    d.show_new = false;
                    s.status = "PI Core run started".into();
                }
                Err(e) => s.status = e.to_string(),
            }
        }
        match &workspace {
            Some(w) => ui.label(RichText::new(format!("in {}", w.display())).small().color(theme.text_muted)),
            None => ui.label(RichText::new("Open a project first").small().color(theme.warning)),
        };
    });
    egui::CollapsingHeader::new("Settings").id_salt("picore-settings").show(ui, |ui| {
        let path =
            d.daemon_path.get_or_insert_with(|| defaults.daemon.map(|p| p.display().to_string()).unwrap_or_default());
        ui.horizontal(|ui| {
            ui.label("pi-daemon");
            ui.add(
                egui::TextEdit::singleline(path)
                    .desired_width(320.0)
                    .hint_text("search ~/.cargo/bin, PI_CORE_HOME, PATH"),
            );
        });
        if ui.button("Save as defaults").clicked() {
            let params = json!({
                "daemon": path, "provider": provider, "model": model, "gates": gates.id(),
            });
            match s.execute("picore.settings", &params) {
                Ok(_) => s.status = "PI Core settings saved".into(),
                Err(e) => s.status = e.to_string(),
            }
        }
        if let Err(e) = s.picore.daemon_program() {
            ui.label(RichText::new(e).small().color(theme.warning));
        }
    });
}

fn run_toolbar(
    ui: &mut egui::Ui,
    s: &mut Session,
    st: &mut UiState,
    theme: &Theme,
    key: u64,
    (status, error, message): &(String, Option<String>, Option<String>),
) {
    let (live, paused, mode, started) = match s.picore.run(key) {
        Some(r) => (
            r.run_id.is_some() && !r.finished(),
            r.snapshot.as_ref().is_some_and(|x| x.paused),
            r.scope().map(|x| x.mode),
            r.run_id.is_some(),
        ),
        None => return,
    };
    ui.horizontal_wrapped(|ui| {
        let color = if error.is_some() {
            theme.error
        } else if status.starts_with("Waiting") {
            theme.warning
        } else {
            theme.text
        };
        ui.label(RichText::new(status).color(color).strong());
        ui.add_enabled_ui(live, |ui| {
            if paused {
                if ui.button("▶ Resume").clicked() {
                    run_command(s, st, "picore.resume", &Value::Null);
                }
            } else if ui.button("⏸ Pause").clicked() {
                run_command(s, st, "picore.pause", &Value::Null);
            }
            if ui.button("⏭ Step").on_hover_text("Release one parked action and stay paused").clicked() {
                run_command(s, st, "picore.step", &Value::Null);
            }
            if ui.button("⏹ Stop").clicked() {
                run_command(s, st, "picore.stop", &Value::Null);
            }
            if let Some(mode) = mode {
                let manual = mode == GateMode::Manual;
                let label = if manual { "Mode: Manual" } else { "Mode: Auto" };
                if ui
                    .button(label)
                    .on_hover_text("Manual: blocked actions wait for you. Auto: everything proceeds and is recorded")
                    .clicked()
                {
                    run_command(
                        s,
                        st,
                        "picore.setGateMode",
                        &json!({ "mode": if manual { "auto" } else { "manual" } }),
                    );
                }
            }
        });
        if ui.add_enabled(started, egui::Button::new("Export JSONL…")).clicked()
            && let Some(path) = rfd::FileDialog::new().set_file_name(format!("picore-run-{key}.jsonl")).save_file()
        {
            run_command(s, st, "picore.export", &json!({ "path": path }));
        }
        if !live && ui.button("Close").clicked() {
            run_command(s, st, "picore.close", &Value::Null);
        }
    });
    if let Some(e) = error {
        ui.label(RichText::new(e).color(theme.error).small());
    } else if let Some(m) = message {
        ui.label(RichText::new(m).color(theme.text_muted).small());
    }
}

fn pending_card(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState, theme: &Theme, key: u64) {
    let Some(action) = s.picore.run(key).and_then(|r| r.snapshot.as_ref()).and_then(|x| x.pending_action()).cloned()
    else {
        st.picore.edit = None;
        return;
    };
    let kind = action.action_kind().unwrap_or("action").to_string();
    let proposed = action.proposed().cloned().unwrap_or(Value::Null);
    let d = &mut st.picore;
    if d.edit.as_ref().is_none_or(|(id, _)| *id != action.id) {
        d.edit = Some((action.id.clone(), editable_text(&proposed)));
        d.feedback.clear();
        d.edit_error = None;
    }
    let mut decision: Option<Value> = None;
    egui::Frame::group(ui.style()).stroke(egui::Stroke::new(1.0, theme.warning)).show(ui, |ui| {
        ui.horizontal(|ui| {
            ui.label(RichText::new(format!("Waiting for review: {}", kind_label(&kind))).strong().color(theme.warning));
            if let Some(tool) = action.tool() {
                ui.label(RichText::new(tool).monospace());
            }
        });
        ui.label(RichText::new(edit_hint(&kind)).small().color(theme.text_muted));
        if let Some((_, text)) = d.edit.as_mut() {
            ScrollArea::vertical().id_salt("picore-edit").max_height(220.0).show(ui, |ui| {
                ui.add(egui::TextEdit::multiline(text).code_editor().desired_width(f32::INFINITY).desired_rows(6));
            });
        }
        ui.horizontal(|ui| {
            ui.label("Feedback");
            ui.add(
                egui::TextEdit::singleline(&mut d.feedback)
                    .desired_width(320.0)
                    .hint_text("sent to the model when you reject"),
            );
        });
        if let Some(e) = &d.edit_error {
            ui.label(RichText::new(e).color(theme.error).small());
        }
        ui.horizontal(|ui| {
            if ui.button(RichText::new("✓ Proceed").color(theme.success)).clicked() {
                decision = Some(json!({"decision": "proceed"}));
            }
            let edited = d.edit.as_ref().map(|(_, t)| t.clone()).unwrap_or_default();
            let modified = edited != editable_text(&proposed);
            if ui.add_enabled(modified, egui::Button::new("✎ Run edited")).clicked() {
                match parse_edit(&kind, &edited) {
                    Ok(payload) => decision = Some(json!({"decision": "modify", "payload": payload})),
                    Err(e) => d.edit_error = Some(e),
                }
            }
            if ui.button("✗ Reject").clicked() {
                decision = Some(json!({"decision": "reject", "feedback": d.feedback}));
            }
            if ui.button(RichText::new("Abort run").color(theme.error)).clicked() {
                decision = Some(json!({"decision": "abort"}));
            }
        });
    });
    if let Some(mut params) = decision {
        params["action"] = json!(action.id);
        params["run"] = json!(key);
        run_command(s, st, "picore.decide", &params);
    }
}

/// What the edit box holds: plain text for text proposals, pretty JSON otherwise.
fn editable_text(v: &Value) -> String {
    match v {
        Value::String(s) => s.clone(),
        other => serde_json::to_string_pretty(other).unwrap_or_default(),
    }
}

/// The replacement payload from the edit box.
fn parse_edit(kind: &str, text: &str) -> Result<Value, String> {
    match serde_json::from_str::<Value>(text) {
        Ok(v) => Ok(v),
        // Steering and compaction take replacement text.
        Err(_) if matches!(kind, "steering" | "compaction") => Ok(Value::String(text.to_string())),
        Err(e) => Err(format!("not valid JSON: {e}")),
    }
}

fn edit_hint(kind: &str) -> &'static str {
    match kind {
        "llm_call" => "The outbound request (messages, tools, model, system). Edit it to change what the model sees.",
        "tool_call" | "child_spawn" => "The tool input. Edit it to run the tool with different arguments.",
        "compaction" => "The proposed summary that replaces the dropped history.",
        "steering" => "The steering message about to be injected.",
        "submit" => "The submission. Reject with feedback to send the agent back to work.",
        _ => "The proposed payload.",
    }
}

fn gates(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState, theme: &Theme) {
    let Some(scope) = s.picore.selected_run().and_then(PiRun::scope).cloned() else {
        ui.label(RichText::new("The run has not reported its gates yet").color(theme.text_muted));
        return;
    };
    if scope.mode == GateMode::Auto {
        ui.label(
            RichText::new("Auto mode: every action proceeds and is recorded. Switch to Manual to block.")
                .small()
                .color(theme.text_muted),
        );
    }
    let mut set: Option<(&str, Value)> = None;
    egui::Grid::new("picore-kinds").num_columns(3).striped(true).show(ui, |ui| {
        for kind in ACTION_KINDS {
            let p = scope.kind_policy(kind);
            ui.label(kind_label(kind));
            if ui.selectable_label(p == Policy::Block, "Block").clicked() && p != Policy::Block {
                set = Some(("picore.setGatePolicy", json!({"kind": kind, "policy": "block"})));
            }
            if ui.selectable_label(p == Policy::Auto, "Auto").clicked() && p != Policy::Auto {
                set = Some(("picore.setGatePolicy", json!({"kind": kind, "policy": "auto"})));
            }
            ui.end_row();
        }
    });
    ui.label(RichText::new("Tool rules (exact name beats the longest prefix*; others use Tool call above)").small());
    for (pattern, policy) in scope.tool_rules() {
        ui.horizontal(|ui| {
            ui.label(RichText::new(&pattern).monospace());
            ui.label(policy_text(policy, theme));
            if ui.small_button("✕").on_hover_text("Remove rule").clicked() {
                set = Some(("picore.setToolRule", json!({"pattern": pattern, "policy": "remove"})));
            }
        });
    }
    let d = &mut st.picore;
    ui.horizontal(|ui| {
        ui.add(egui::TextEdit::singleline(&mut d.new_rule).desired_width(180.0).hint_text("bash, mcp__*, …"));
        ui.checkbox(&mut d.new_rule_block, "Block");
        if ui.add_enabled(!d.new_rule.trim().is_empty(), egui::Button::new("Add rule")).clicked() {
            let policy = if d.new_rule_block { "block" } else { "auto" };
            set = Some(("picore.setToolRule", json!({"pattern": d.new_rule.trim(), "policy": policy})));
            d.new_rule.clear();
        }
    });
    if let Some((id, params)) = set {
        run_command(s, st, id, &params);
    }
}

fn policy_text(p: Policy, theme: &Theme) -> RichText {
    match p {
        Policy::Block => RichText::new("block").color(theme.warning),
        Policy::Auto => RichText::new("auto").color(theme.success),
    }
}

fn class_color(c: EventClass, theme: &Theme) -> Color32 {
    match c {
        EventClass::Action => theme.warning,
        EventClass::Decision => theme.accent,
        EventClass::Message => theme.text,
        EventClass::Tool => theme.link,
        EventClass::Annotation => theme.success,
        EventClass::Terminal => theme.success,
        EventClass::Detail => theme.text_muted,
    }
}

fn timeline(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState, theme: &Theme, key: u64) {
    let Some(snap) = s.picore.run(key).and_then(|r| r.snapshot.as_ref()) else { return };
    let d = &mut st.picore;
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("Journal ({} rows)", snap.events.len())).strong());
        ui.checkbox(&mut d.show_details, "Show bookkeeping");
    });
    let selected = d.selected_event.clone();
    let mut clicked = None;
    let details_height = if selected.is_some() { 200.0 } else { 0.0 };
    let list_height = (ui.available_height() - details_height).max(80.0);
    ScrollArea::vertical()
        .id_salt(("picore-timeline", key))
        .max_height(list_height)
        .stick_to_bottom(true)
        .auto_shrink([false, false])
        .show(ui, |ui| {
            for e in &snap.events {
                let class = e.class();
                if class == EventClass::Detail && !d.show_details {
                    continue;
                }
                let text = RichText::new(short(&e.summary(), 200)).color(class_color(class, theme));
                if ui.selectable_label(selected.as_deref() == Some(e.id.as_str()), text).clicked() {
                    clicked = Some(e.id.clone());
                }
            }
        });
    if let Some(id) = clicked {
        d.selected_event = if selected.as_deref() == Some(id.as_str()) { None } else { Some(id) };
    }
    let Some(event) = d.selected_event.as_deref().and_then(|id| snap.event(id)).cloned() else { return };
    ui.separator();
    let mut annotate = false;
    ui.horizontal(|ui| {
        ui.label(RichText::new(format!("{} · {}", event.sub_kind(), event.at)).small().color(theme.text_muted));
        ui.add(egui::TextEdit::singleline(&mut d.labels).desired_width(140.0).hint_text("labels, comma-separated"));
        ui.add(egui::TextEdit::singleline(&mut d.note).desired_width(200.0).hint_text("note"));
        annotate = ui
            .add_enabled(!d.labels.trim().is_empty() || !d.note.trim().is_empty(), egui::Button::new("Annotate"))
            .clicked();
    });
    let mut text = serde_json::to_string_pretty(&event.payload).unwrap_or_default();
    if text.len() > MAX_SHOWN {
        let mut cut = MAX_SHOWN;
        while !text.is_char_boundary(cut) {
            cut = cut.saturating_sub(1);
        }
        text.truncate(cut);
        text.push_str("\n… (cut; export the run for the full payload)");
    }
    ScrollArea::vertical().id_salt("picore-event").max_height(170.0).show(ui, |ui| {
        ui.add(egui::TextEdit::multiline(&mut text.as_str()).code_editor().desired_width(f32::INFINITY));
    });
    if annotate {
        let labels: Vec<String> = d.labels.split(',').map(|l| l.trim().to_string()).filter(|l| !l.is_empty()).collect();
        let params = json!({"run": key, "event": event.id, "labels": labels, "note": d.note});
        d.labels.clear();
        d.note.clear();
        run_command(s, st, "picore.annotate", &params);
    }
}

fn short(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_string();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}
