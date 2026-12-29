//! The Agent Usage window (Tools › Agent Usage, Find Action): how much of each plan the coding
//! agents used over 24h / 7d / 30d / 90d. Subscriptions (the default for Claude Code, Codex, Grok,
//! Antigravity) are shown as tokens and plan limits, not money; only agents billed with an API key
//! count as spend, and OpenRouter's figures come from OpenRouter (each request's `usage.cost`, the
//! key's usage and the account's credits). Also: a per-day (per-hour) chart, tables by agent and
//! model, the Limits section (Codex windows, Claude's 5-hour block and week) and the first-run
//! question which agents' local histories may be read. Data comes from `usage.summary`, re-queried only
//! when the range or the engine's data generation changes; every action is a command.

use std::sync::Arc;

use egui::{Align, CornerRadius, Frame, Id, Layout, Margin, ProgressBar, RichText, ScrollArea, Sense, Stroke, Vec2};
use serde_json::{Value, json};

use codecraft_engine::Session;

use crate::theme::Theme;
use crate::{UiState, run_command};

const RANGES: [&str; 4] = ["24h", "7d", "30d", "90d"];

/// View state kept in egui memory: the range and the last summary with what it was for.
#[derive(Clone, Default)]
struct View {
    range: usize,
    /// (generation, range index) the summary is for.
    key: Option<(u64, usize)>,
    summary: Arc<Value>,
    sources: Arc<Value>,
    /// Show subscriptions' API-equivalent value next to their usage.
    api_value: bool,
}

pub(crate) fn show(ui: &mut egui::Ui, s: &mut Session, st: &mut UiState) {
    if !s.usage.open {
        return;
    }
    let id = Id::new("agent-usage-view");
    let mut view: View = ui.data_mut(|d| d.get_temp::<View>(id)).unwrap_or(View { range: 1, ..View::default() });
    let key = (s.usage.generation, view.range);
    if view.key != Some(key) {
        let range = RANGES.get(view.range).copied().unwrap_or("7d");
        if let Ok(v) = s.execute("usage.summary", &json!({ "range": range })) {
            view.sources = Arc::new(v.get("sources").cloned().unwrap_or(Value::Null));
            view.summary = Arc::new(v);
            view.key = Some(key);
        }
    }
    let theme = st.theme.clone();
    let mut cmds: Vec<(&'static str, Value)> = Vec::new();
    let mut open = true;
    let scanning = s.usage.scanning;
    egui::Window::new("Agent Usage")
        .id(Id::new("agent-usage-window"))
        .open(&mut open)
        .default_size([780.0, 640.0])
        .resizable(true)
        .collapsible(false)
        .show(ui.ctx(), |ui| {
            ScrollArea::vertical().auto_shrink([false, false]).show(ui, |ui| {
                consent(ui, &theme, &view.sources, &mut cmds);
                header(ui, &theme, &mut view, scanning, &mut cmds);
                let sm = view.summary.clone();
                if sm.get("totals").is_none_or(Value::is_null) {
                    ui.add_space(12.0);
                    let msg = if scanning {
                        "Reading the agents' local histories… (the first scan of a large history takes a few seconds)"
                    } else {
                        "No data yet. Allow at least one agent below to see its usage."
                    };
                    ui.label(RichText::new(msg).color(theme.text_muted));
                } else {
                    tiles(ui, &theme, &sm, view.api_value);
                    ui.add_space(8.0);
                    chart(ui, &theme, &sm);
                    ui.add_space(8.0);
                    limits(ui, &theme, &sm, view.api_value);
                    ui.add_space(8.0);
                    tables(ui, &theme, &sm, view.api_value, &mut cmds);
                }
                ui.add_space(8.0);
                openrouter(ui, &theme, &view.summary, &mut cmds);
                ui.add_space(8.0);
                sources(ui, &theme, &view.sources, &mut cmds);
                if let Some(note) = sm_str(&view.summary, "estimateNote") {
                    ui.label(RichText::new(note).small().color(theme.text_muted));
                }
            });
        });
    ui.data_mut(|d| d.insert_temp(id, view));
    if !open {
        s.usage.open = false;
    }
    for (cmd, p) in cmds {
        run_command(s, st, cmd, &p);
    }
}

fn sm_str<'a>(v: &'a Value, k: &str) -> Option<&'a str> {
    v.get(k).and_then(Value::as_str)
}

fn f(v: &Value, k: &str) -> f64 {
    v.get(k).and_then(Value::as_f64).unwrap_or(0.0)
}

fn u(v: &Value, k: &str) -> u64 {
    v.get(k).and_then(Value::as_u64).unwrap_or(0)
}

/// `1.2K`, `3.45M`, `1.07B`.
fn tokens(n: u64) -> String {
    let x = n as f64;
    if x >= 1e9 {
        format!("{:.2}B", x / 1e9)
    } else if x >= 1e6 {
        format!("{:.2}M", x / 1e6)
    } else if x >= 1e3 {
        format!("{:.1}K", x / 1e3)
    } else {
        n.to_string()
    }
}

fn usd(x: f64) -> String {
    if x >= 100.0 { format!("${x:.0}") } else { format!("${x:.2}") }
}

/// `3h 12m`, `2d 4h`, `45s`.
fn duration(secs: i64) -> String {
    let s = secs.max(0);
    if s >= 86_400 {
        format!("{}d {}h", s / 86_400, s % 86_400 / 3600)
    } else if s >= 3600 {
        format!("{}h {}m", s / 3600, s % 3600 / 60)
    } else if s >= 60 {
        format!("{}m", s / 60)
    } else {
        format!("{s}s")
    }
}

fn now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// First run: ask, per detected agent, whether its local history may be read.
fn consent(ui: &mut egui::Ui, theme: &Theme, sources: &Value, cmds: &mut Vec<(&'static str, Value)>) {
    let pending: Vec<&Value> = sources
        .as_array()
        .map(|a| a.iter().filter(|x| x.get("allowed").is_none_or(Value::is_null) && x["detected"] == true).collect())
        .unwrap_or_default();
    if pending.is_empty() {
        return;
    }
    Frame::new()
        .fill(theme.header_bg)
        .stroke(Stroke::new(1.0, theme.border))
        .corner_radius(CornerRadius::same(6))
        .inner_margin(Margin::same(10))
        .show(ui, |ui| {
            ui.label(RichText::new("Show usage from your agents' local history?").strong());
            ui.label(
                RichText::new(
                    "Code Craft can read the history files these agents keep on this Mac (token counts, models and \
                     times only; never the conversations). Nothing is sent anywhere. You can change this below.",
                )
                .color(theme.text_muted),
            );
            ui.add_space(4.0);
            for x in pending {
                let agent = x["agent"].as_str().unwrap_or("").to_string();
                ui.horizontal(|ui| {
                    ui.label(x["label"].as_str().unwrap_or(&agent));
                    if x["localUsage"] == false {
                        ui.label(RichText::new("(logs no token usage locally)").color(theme.text_muted));
                    }
                    ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                        if ui.button("Don't Allow").clicked() {
                            cmds.push(("usage.settings", json!({ "allow": { agent.clone(): false } })));
                        }
                        if ui.button("Allow").clicked() {
                            cmds.push(("usage.settings", json!({ "allow": { agent.clone(): true } })));
                        }
                    });
                });
            }
        });
    ui.add_space(8.0);
}

fn header(ui: &mut egui::Ui, theme: &Theme, view: &mut View, scanning: bool, cmds: &mut Vec<(&'static str, Value)>) {
    ui.horizontal(|ui| {
        for (i, r) in RANGES.iter().enumerate() {
            if ui.selectable_label(view.range == i, *r).clicked() {
                view.range = i;
            }
        }
        ui.separator();
        ui.checkbox(&mut view.api_value, "API value").on_hover_text(
            "Also show what the subscriptions' usage would cost at API prices (an estimate: subscriptions are flat plans)",
        );
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            if ui.add_enabled(!scanning, egui::Button::new("Refresh")).clicked() {
                cmds.push(("usage.refresh", json!({})));
            }
            if scanning {
                ui.spinner();
            }
            let scanned = view.summary.get("scannedAt").and_then(Value::as_i64);
            let text = match scanned {
                Some(t) => format!("Last scanned {} ago", duration(now() - t)),
                None => "Not scanned yet".to_string(),
            };
            ui.label(RichText::new(text).color(theme.text_muted));
            if let Some(e) = sm_str(&view.summary, "lastError") {
                ui.label(RichText::new(e).color(theme.warning));
            }
        });
    });
    ui.add_space(6.0);
}

fn tile(ui: &mut egui::Ui, theme: &Theme, title: &str, value: String, sub: Option<String>) {
    Frame::new().fill(theme.header_bg).corner_radius(CornerRadius::same(6)).inner_margin(Margin::same(10)).show(
        ui,
        |ui| {
            ui.set_min_width(160.0);
            ui.vertical(|ui| {
                ui.label(RichText::new(title).color(theme.text_muted));
                ui.label(RichText::new(value).size(22.0).strong().color(theme.text));
                if let Some(s) = sub {
                    ui.label(RichText::new(s).small().color(theme.text_muted));
                }
            });
        },
    );
}

fn tiles(ui: &mut egui::Ui, theme: &Theme, sm: &Value, api_value: bool) {
    let t = &sm["totals"];
    let or = &sm["openrouter"]["ledger"];
    ui.horizontal_wrapped(|ui| {
        tile(
            ui,
            theme,
            "Tokens",
            tokens(u(t, "tokens")),
            Some(format!(
                "in {} · out {} · cache {}",
                tokens(u(t, "input")),
                tokens(u(t, "output")),
                tokens(u(t, "cacheRead") + u(t, "cacheWrite"))
            )),
        );
        let sub_tokens = u(t, "subscriptionTokens");
        if sub_tokens > 0 {
            let value = api_value.then(|| format!("≈ {} at API prices", usd(f(t, "costUsd") - f(t, "spendUsd"))));
            tile(ui, theme, "On subscriptions", tokens(sub_tokens), value.or_else(|| Some("flat plans: see Limits".into())));
        }
        // Money actually spent: API-key agents (estimated) and OpenRouter (what it charged).
        let api = f(t, "spendUsd");
        let or_cost = f(or, "costUsd");
        if api > 0.0 || or_cost > 0.0 {
            let mut parts = Vec::new();
            if api > 0.0 {
                parts.push(format!("API keys ≈ {}", usd(api)));
            }
            if or_cost > 0.0 {
                parts.push(format!("OpenRouter {}", usd(or_cost)));
            }
            tile(ui, theme, "Paid per token", usd(api + or_cost), Some(parts.join(" · ")));
        }
        tile(ui, theme, "Messages", u(t, "messages").to_string(), None);
    });
}

/// Bars per day (per hour for 24h): cost, or tokens when nothing is priced.
fn chart(ui: &mut egui::Ui, theme: &Theme, sm: &Value) {
    let Some(series) = sm["series"].as_array() else { return };
    if series.is_empty() {
        return;
    }
    // Subscriptions are flat: the chart shows usage (tokens), not money.
    let by_cost = false;
    let value = |p: &Value| if by_cost { f(p, "spendUsd") } else { u(p, "tokens") as f64 };
    let max = series.iter().map(value).fold(0.0_f64, f64::max);
    let unit = if sm["seriesUnit"] == "hour" { "per hour" } else { "per day" };
    ui.label(RichText::new(format!("{} {unit}", if by_cost { "Estimated cost" } else { "Tokens" })).strong());
    let width = ui.available_width().max(200.0);
    let (rect, resp) = ui.allocate_exact_size(Vec2::new(width, 140.0), Sense::hover());
    let painter = ui.painter_at(rect);
    painter.line_segment([rect.left_bottom(), rect.right_bottom()], Stroke::new(1.0, theme.separator));
    let n = series.len() as f32;
    let slot = rect.width() / n;
    let gap = (slot * 0.2).min(4.0);
    let hover = resp.hover_pos();
    let mut hovered: Option<&Value> = None;
    for (i, p) in series.iter().enumerate() {
        let x0 = rect.left() + i as f32 * slot;
        let col = egui::Rect::from_min_max(egui::pos2(x0, rect.top()), egui::pos2(x0 + slot, rect.bottom()));
        let is_hover = hover.is_some_and(|h| col.contains(h));
        if is_hover {
            painter.rect_filled(col, CornerRadius::ZERO, theme.hover);
            hovered = Some(p);
        }
        let v = value(p);
        if v <= 0.0 || max <= 0.0 {
            continue;
        }
        let h = ((v / max) as f32 * (rect.height() - 4.0)).max(1.0);
        let bar = egui::Rect::from_min_max(
            egui::pos2(x0 + gap / 2.0, rect.bottom() - h),
            egui::pos2(x0 + slot - gap / 2.0, rect.bottom()),
        );
        painter.rect_filled(bar, CornerRadius::same(2), if is_hover { theme.link } else { theme.accent });
    }
    // First and last labels under the axis.
    ui.horizontal(|ui| {
        let first = series.first().and_then(|p| p["label"].as_str()).unwrap_or("");
        let last = series.last().and_then(|p| p["label"].as_str()).unwrap_or("");
        ui.label(RichText::new(first).small().color(theme.text_muted));
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
            ui.label(RichText::new(last).small().color(theme.text_muted));
            ui.label(
                RichText::new(format!("max {}", if by_cost { usd(max) } else { tokens(max as u64) }))
                    .small()
                    .color(theme.text_muted),
            );
        });
    });
    if let Some(p) = hovered {
        resp.on_hover_ui_at_pointer(|ui| {
            ui.label(p["label"].as_str().unwrap_or(""));
            let spend = f(p, "spendUsd");
            let paid = if spend > 0.0 { format!(" · API keys ≈ {}", usd(spend)) } else { String::new() };
            ui.label(format!("{} tokens{paid}", tokens(u(p, "tokens"))));
        });
    }
}

fn window_row(ui: &mut egui::Ui, theme: &Theme, name: &str, w: &Value) {
    let used = f(w, "usedPercent");
    let stale = w["stale"] == true;
    let minutes = u(w, "windowMinutes");
    let label = match minutes {
        300 => "5-hour window".to_string(),
        10_080 => "Weekly window".to_string(),
        0 => name.to_string(),
        m if m % 1440 == 0 => format!("{}-day window", m / 1440),
        m if m % 60 == 0 => format!("{}-hour window", m / 60),
        m => format!("{m}-minute window"),
    };
    ui.horizontal(|ui| {
        ui.add_sized([130.0, 18.0], egui::Label::new(label));
        let fill = if used >= 90.0 {
            theme.error
        } else if used >= 70.0 {
            theme.warning
        } else {
            theme.accent
        };
        ui.add(ProgressBar::new((used / 100.0).clamp(0.0, 1.0) as f32).desired_width(220.0).fill(fill));
        let resets = w.get("resetsInSecs").and_then(Value::as_i64);
        let text = if stale {
            "has reset since Codex last reported (numbers are from before the reset)".to_string()
        } else {
            format!(
                "{:.0}% used · {:.0}% left{}",
                used,
                f(w, "remainingPercent"),
                resets.map(|r| format!(" · resets in {}", duration(r))).unwrap_or_default()
            )
        };
        ui.label(RichText::new(text).color(if stale { theme.text_muted } else { theme.text }));
    });
}

fn limits(ui: &mut egui::Ui, theme: &Theme, sm: &Value, api_value: bool) {
    let value = |v: &Value| if api_value { format!(" · ≈ {} API value", usd(f(v, "costUsd"))) } else { String::new() };
    let codex = sm["limits"]["codex"].as_array().filter(|a| !a.is_empty());
    let claude = sm["limits"]["claude"].as_object();
    if codex.is_none() && claude.is_none() {
        return;
    }
    ui.label(RichText::new("Limits").strong());
    if let Some(list) = codex {
        for l in list {
            let plan = l["planType"].as_str().map(|p| format!(" ({p} plan)")).unwrap_or_default();
            let id = l["limitId"].as_str().filter(|i| *i != "codex").map(|i| format!(" · {i}")).unwrap_or_default();
            let seen = l["observedAt"]
                .as_i64()
                .map(|t| format!(" · reported {} ago", duration(now() - t)))
                .unwrap_or_default();
            ui.label(format!("Codex{plan}{id}{seen}"));
            for (k, name) in [("primary", "Primary window"), ("secondary", "Secondary window")] {
                if l[k].is_object() {
                    window_row(ui, theme, name, &l[k]);
                }
            }
            if let Some(b) = l["creditsBalance"].as_str() {
                ui.label(RichText::new(format!("Credits balance: {b}")).color(theme.text_muted));
            }
        }
    }
    if let Some(c) = claude {
        ui.add_space(4.0);
        ui.label("Claude Code");
        match c.get("block").filter(|b| b.is_object()) {
            Some(b) => {
                let left = b["resetsInSecs"].as_i64().unwrap_or(0);
                let elapsed = (5 * 3600 - left).max(0);
                ui.horizontal(|ui| {
                    ui.add_sized([130.0, 18.0], egui::Label::new("Current 5-hour block"));
                    ui.add(ProgressBar::new(elapsed as f32 / (5.0 * 3600.0)).desired_width(220.0).fill(theme.accent));
                    ui.label(format!(
                        "{} tokens · {} messages · resets in {}{}",
                        tokens(u(b, "tokens")),
                        u(b, "messages"),
                        duration(left),
                        value(b)
                    ));
                });
            }
            None => {
                ui.label(
                    RichText::new("No active 5-hour block (no use in the last five hours).").color(theme.text_muted),
                );
            }
        }
        if let Some(w) = c.get("week") {
            ui.horizontal(|ui| {
                ui.add_sized([130.0, 18.0], egui::Label::new("Last 7 days"));
                ui.label(format!("{} tokens · {} messages{}", tokens(u(w, "tokens")), u(w, "messages"), value(w)));
            });
        }
        if let Some(note) = c.get("note").and_then(Value::as_str) {
            ui.label(RichText::new(note).small().color(theme.text_muted));
        }
    }
}

const BILLINGS: [(&str, &str); 3] = [("subscription", "Subscription"), ("api", "API key"), ("openrouter", "OpenRouter")];

fn billing_label(id: &str) -> &'static str {
    BILLINGS.iter().find(|(i, _)| *i == id).map_or("Subscription", |(_, l)| l)
}

/// What a row cost, by how its agent is paid for.
fn cost_text(row: &Value, billing: &str, api_value: bool) -> (String, Option<String>) {
    let unknown = u(row, "unpricedTokens") > 0;
    let est = || {
        let c = usd(f(row, "costUsd"));
        if unknown { format!("{c} + unknown") } else { c }
    };
    match billing {
        "api" => (format!("≈ {}", est()), Some("Estimated from public per-token prices".into())),
        "openrouter" => ("via OpenRouter".into(), Some("Billed by OpenRouter: see the OpenRouter section".into())),
        _ if api_value => (
            format!("plan (≈ {})", est()),
            Some("A flat subscription; the amount is what this usage would cost at API prices".into()),
        ),
        _ => ("plan".into(), Some("A flat subscription: see Limits for how much of it is used".into())),
    }
}

fn tables(ui: &mut egui::Ui, theme: &Theme, sm: &Value, api_value: bool, cmds: &mut Vec<(&'static str, Value)>) {
    let num = |ui: &mut egui::Ui, s: String| {
        ui.with_layout(Layout::right_to_left(Align::Center), |ui| ui.label(s));
    };
    let billing_of = |agent: &str| sm["billing"][agent].as_str().unwrap_or("subscription").to_string();
    if let Some(agents) = sm["agents"].as_array().filter(|a| !a.is_empty()) {
        ui.label(RichText::new("By agent").strong());
        egui::Grid::new("usage-by-agent").num_columns(7).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in ["Agent", "Billing", "Tokens", "Input", "Output", "Cache read", "Cost"] {
                ui.label(RichText::new(h).color(theme.text_muted));
            }
            ui.end_row();
            for a in agents {
                let agent = a["agent"].as_str().unwrap_or("").to_string();
                let billing = billing_of(&agent);
                ui.label(a["label"].as_str().unwrap_or(""));
                egui::ComboBox::from_id_salt(("usage-billing", agent.as_str()))
                    .selected_text(billing_label(&billing))
                    .width(110.0)
                    .show_ui(ui, |ui| {
                        for (id, label) in BILLINGS {
                            if ui.selectable_label(billing == id, label).clicked() && billing != id {
                                cmds.push(("usage.settings", json!({ "billing": { agent.clone(): id } })));
                            }
                        }
                    });
                num(ui, tokens(u(a, "tokens")));
                num(ui, tokens(u(a, "input")));
                num(ui, tokens(u(a, "output")));
                num(ui, tokens(u(a, "cacheRead")));
                let (text, hover) = cost_text(a, &billing, api_value);
                ui.with_layout(Layout::right_to_left(Align::Center), |ui| {
                    let r = ui.label(text);
                    if let Some(h) = hover {
                        r.on_hover_text(h);
                    }
                });
                ui.end_row();
            }
        });
        ui.add_space(8.0);
    }
    if let Some(models) = sm["models"].as_array().filter(|a| !a.is_empty()) {
        ui.label(RichText::new("By model").strong());
        egui::Grid::new("usage-by-model").num_columns(4).striped(true).spacing([14.0, 4.0]).show(ui, |ui| {
            for h in ["Model", "Agent", "Tokens", "Cost"] {
                ui.label(RichText::new(h).color(theme.text_muted));
            }
            ui.end_row();
            for m in models.iter().take(200) {
                let agent = m["agent"].as_str().unwrap_or("");
                ui.label(m["model"].as_str().unwrap_or(""));
                ui.label(RichText::new(agent).color(theme.text_muted));
                num(ui, tokens(u(m, "tokens")));
                let billing = billing_of(agent);
                let (text, _) = if m["priced"] == false && billing == "api" {
                    ("unknown".to_string(), None)
                } else {
                    cost_text(m, &billing, api_value)
                };
                num(ui, text);
                ui.end_row();
            }
        });
    }
}

/// OpenRouter's own figures: the key's usage and limit, the account's credits, and what
/// CodeCraft's own requests cost.
fn openrouter(ui: &mut egui::Ui, theme: &Theme, sm: &Value, cmds: &mut Vec<(&'static str, Value)>) {
    let or = &sm["openrouter"];
    if !or.is_object() {
        return;
    }
    let ledger = &or["ledger"];
    let account = &or["account"];
    let key_configured = or["keyConfigured"] == true;
    let uses_openrouter = sm["billing"].as_object().is_some_and(|b| b.values().any(|v| v == "openrouter"));
    if !key_configured && u(ledger, "requests") == 0 && !uses_openrouter {
        return;
    }
    egui::CollapsingHeader::new(RichText::new("OpenRouter").strong()).id_salt("usage-openrouter").default_open(true).show(
        ui,
        |ui| {
            let mut enabled = or["enabled"] == true;
            ui.horizontal(|ui| {
                if ui
                    .checkbox(&mut enabled, "Ask OpenRouter for this key's usage and credits")
                    .on_hover_text(
                        "Uses the OpenRouter key from Settings › Version Control › Commit Message Generation (or \
                         OPENROUTER_API_KEY) with OpenRouter's /key and /credits endpoints, every 5 minutes while this \
                         window is open",
                    )
                    .changed()
                {
                    cmds.push(("usage.settings", json!({ "openrouterAccount": enabled })));
                }
                if or["checking"] == true {
                    ui.spinner();
                }
            });
            if !key_configured {
                ui.label(
                    RichText::new(
                        "No OpenRouter key: add it in Settings › Version Control › Commit Message Generation, or set \
                         OPENROUTER_API_KEY.",
                    )
                    .color(theme.text_muted),
                );
            } else if enabled {
                let key = &account["key"];
                if key.is_object() {
                    let label = key["label"].as_str().map(|l| format!(" ({l})")).unwrap_or_default();
                    ui.label(format!(
                        "Key{label}: today {} · this week {} · this month {} · total {}",
                        usd(f(key, "usageDaily")),
                        usd(f(key, "usageWeekly")),
                        usd(f(key, "usageMonthly")),
                        usd(f(key, "usage"))
                    ));
                    if let (Some(limit), Some(left)) = (key["limit"].as_f64(), key["limitRemaining"].as_f64()) {
                        let used = if limit > 0.0 { ((limit - left) / limit).clamp(0.0, 1.0) } else { 0.0 };
                        let reset = key["limitReset"].as_str().map(|r| format!(" · resets {r}")).unwrap_or_default();
                        ui.horizontal(|ui| {
                            ui.add_sized([130.0, 18.0], egui::Label::new("Key limit"));
                            ui.add(ProgressBar::new(used as f32).desired_width(220.0).fill(theme.accent));
                            ui.label(format!("{} left of {}{reset}", usd(left), usd(limit)));
                        });
                    }
                } else if let Some(e) = account["keyError"].as_str() {
                    ui.label(RichText::new(format!("Key usage not available: {e}")).color(theme.warning));
                }
                let credits = &account["credits"];
                if credits.is_object() {
                    ui.label(format!(
                        "Account credits: {} left ({} used of {})",
                        usd(f(credits, "remaining")),
                        usd(f(credits, "totalUsage")),
                        usd(f(credits, "totalCredits"))
                    ));
                } else if let Some(e) = account["creditsError"].as_str() {
                    ui.label(RichText::new(format!("Account credits not available: {e}")).small().color(theme.text_muted));
                }
                if let Some(t) = account["checkedAt"].as_i64() {
                    ui.label(
                        RichText::new(format!("Checked {} ago", duration(now() - t))).small().color(theme.text_muted),
                    );
                }
            }
            ui.add_space(4.0);
            let n = u(ledger, "requests");
            if n == 0 {
                ui.label(
                    RichText::new("No OpenRouter requests from Code Craft in this range.").color(theme.text_muted),
                );
            } else {
                ui.label(format!(
                    "Code Craft's own requests in this range: {} for {n} requests ({} tokens)",
                    usd(f(ledger, "costUsd")),
                    tokens(u(ledger, "tokens"))
                ));
                egui::Grid::new("usage-openrouter-features").num_columns(3).striped(true).spacing([14.0, 2.0]).show(
                    ui,
                    |ui| {
                        for (list, kind) in [(&ledger["byFeature"], "feature"), (&ledger["byModel"], "model")] {
                            for g in list.as_array().into_iter().flatten().take(20) {
                                ui.label(RichText::new(kind).small().color(theme.text_muted));
                                ui.label(g["name"].as_str().unwrap_or(""));
                                ui.label(format!("{} · {} requests", usd(f(g, "costUsd")), u(g, "requests")));
                                ui.end_row();
                            }
                        }
                    },
                );
            }
            ui.label(
                RichText::new(
                    "Costs here are what OpenRouter charged (its usage.cost and key usage), not estimates. Agents \
                     billed through OpenRouter, like Prime Agent, are included in the key's usage.",
                )
                .small()
                .color(theme.text_muted),
            );
        },
    );
}

/// Every agent: whether it may be read, and what was found.
fn sources(ui: &mut egui::Ui, theme: &Theme, sources: &Value, cmds: &mut Vec<(&'static str, Value)>) {
    let Some(list) = sources.as_array() else { return };
    egui::CollapsingHeader::new(RichText::new("Agents and permissions").strong()).id_salt("usage-sources").show(
        ui,
        |ui| {
            for x in list {
                let agent = x["agent"].as_str().unwrap_or("").to_string();
                let label = x["label"].as_str().unwrap_or(&agent).to_string();
                let mut allowed = x["allowed"] == true;
                ui.horizontal(|ui| {
                    if ui.checkbox(&mut allowed, label).changed() {
                        cmds.push(("usage.settings", json!({ "allow": { agent.clone(): allowed } })));
                    }
                    let status = if x["localUsage"] == false {
                        "no local usage data".to_string()
                    } else if x["detected"] != true {
                        "not found on this Mac".to_string()
                    } else if x["allowed"].is_null() {
                        "not asked yet".to_string()
                    } else if allowed {
                        format!("{} history files", u(x, "files"))
                    } else {
                        "not read".to_string()
                    };
                    ui.label(RichText::new(status).color(theme.text_muted));
                });
            }
        },
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn formatting() {
        assert_eq!(tokens(999), "999");
        assert_eq!(tokens(1_500), "1.5K");
        assert_eq!(tokens(2_345_678), "2.35M");
        assert_eq!(tokens(7_000_000_000), "7.00B");
        assert_eq!(usd(2.456), "$2.46");
        assert_eq!(usd(1234.5), "$1234");
        assert_eq!(duration(-5), "0s");
        assert_eq!(duration(59), "59s");
        assert_eq!(duration(3 * 3600 + 12 * 60), "3h 12m");
        assert_eq!(duration(2 * 86_400 + 4 * 3600), "2d 4h");
    }

    #[test]
    fn cost_follows_billing() {
        let row = json!({"costUsd": 12.5, "unpricedTokens": 0});
        assert_eq!(cost_text(&row, "subscription", false).0, "plan");
        assert_eq!(cost_text(&row, "subscription", true).0, "plan (≈ $12.50)");
        assert_eq!(cost_text(&row, "api", false).0, "≈ $12.50");
        assert_eq!(cost_text(&row, "openrouter", true).0, "via OpenRouter");
        let partly = json!({"costUsd": 1.0, "unpricedTokens": 3});
        assert_eq!(cost_text(&partly, "api", false).0, "≈ $1.00 + unknown");
        assert_eq!(billing_label("api"), "API key");
        assert_eq!(billing_label("nonsense"), "Subscription");
    }

    #[test]
    fn renders_without_data_and_with_data() {
        let ctx = egui::Context::default();
        let mut s = Session::new();
        let dir = tempfile::tempdir().unwrap();
        s.isolate_home(dir.path());
        s.usage.open = true;
        let mut st = UiState::new();
        let sm = json!({
            "range": "7d", "scannedAt": 1, "estimateNote": "est",
            "totals": {"tokens": 10, "costUsd": 1.0, "unpricedTokens": 5, "spendUsd": 0.25, "subscriptionTokens": 8},
            "billing": {"claude": "subscription", "prime": "openrouter", "deepseek": "api"},
            "openrouter": {"enabled": true, "keyConfigured": true, "checking": false,
                "ledger": {"requests": 2, "tokens": 300, "costUsd": 0.01,
                    "byFeature": [{"name": "commit-message", "requests": 2, "tokens": 300, "costUsd": 0.01}],
                    "byModel": [{"name": "openai/gpt-4o-mini", "requests": 2, "tokens": 300, "costUsd": 0.01}]},
                "account": {"key": {"label": "main", "usage": 12.0, "usageDaily": 0.5, "usageWeekly": 2.0,
                    "usageMonthly": 9.0, "limit": 20.0, "limitRemaining": 8.0, "limitReset": "monthly"},
                    "creditsError": "Only management keys can perform this operation (403)", "checkedAt": 1}},
            "series": [{"label": "a", "costUsd": 1.0, "tokens": 10}, {"label": "b", "costUsd": 0.0, "tokens": 0}],
            "seriesUnit": "day",
            "agents": [{"agent": "claude", "label": "Claude Code", "tokens": 10, "costUsd": 1.0}],
            "models": [{"agent": "prime", "model": "unknown", "priced": false, "tokens": 5}],
            "limits": {"codex": [{"limitId": "codex", "planType": "pro", "observedAt": 1,
                "primary": {"usedPercent": 95.0, "remainingPercent": 5.0, "windowMinutes": 300, "resetsInSecs": 60, "stale": false},
                "secondary": {"usedPercent": 10.0, "windowMinutes": 10080, "stale": true}}],
                "claude": {"block": {"tokens": 5, "costUsd": 0.1, "messages": 1, "resetsInSecs": 100}, "week": {"tokens": 9}, "note": "n"}}
        });
        for _ in 0..2 {
            let mut out = ctx.run_ui(Default::default(), |ui| {
                show(ui, &mut s, &mut st);
                // Second frame: with a summary injected as if the engine had returned it.
                let id = Id::new("agent-usage-view");
                let v = View {
                    range: 1,
                    key: Some((s.usage.generation, 1)),
                    summary: Arc::new(sm.clone()),
                    sources: Arc::new(json!([{"agent": "claude", "label": "Claude Code", "allowed": null, "detected": true, "localUsage": true}])),
                    api_value: true,
                };
                ui.data_mut(|d| d.insert_temp(id, v));
            });
            out.textures_delta.clear();
        }
        assert!(s.usage.open);
    }
}
