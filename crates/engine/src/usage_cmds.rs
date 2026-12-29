//! Usage commands: the coding agents' token use, estimated cost and rate-limit windows, read from
//! their local histories (`usage.rs`, `codecraft-usage`; `docs/usage.md`).

use serde_json::{Value, json};

use codecraft_usage::{Agent, Billing, Range};

use crate::commands::{CommandSpec, Context, spec};
use crate::params::opt_str;
use crate::{CommandError, Session};

pub(crate) fn specs() -> Vec<CommandSpec> {
    vec![
        spec(
            "usage.open",
            "Agent Usage",
            None,
            "{} — show the Usage window (cost, tokens and limits of Claude Code, Codex and the other agents); \
             starts a scan of the agents the user allowed → status as for usage.settings",
            Context::Global,
            always,
            |s, _| {
                s.usage.open = true;
                if s.usage.store_missing() {
                    s.usage.refresh();
                }
                Ok(settings_json(s))
            },
        ),
        spec(
            "usage.refresh",
            "Refresh Agent Usage",
            None,
            "{} — read what the allowed agents appended to their histories since the last scan (worker thread) \
             → {started, scanning}; poll usage.summary (its `generation` changes when done)",
            Context::Global,
            always,
            |s, _| {
                let key = crate::usage::openrouter_key(s);
                let asked = s.usage.refresh_account(key, true);
                let started = s.usage.refresh();
                if !started && asked {
                    return Ok(json!({ "started": false, "scanning": s.usage.scanning, "openrouter": true }));
                }
                if !started && s.usage.allowed().is_empty() {
                    return Err(CommandError::Disabled("no agent is allowed yet: answer usage.settings first".into()));
                }
                Ok(json!({ "started": started, "scanning": s.usage.scanning }))
            },
        ),
        spec(
            "usage.summary",
            "Agent Usage Summary",
            None,
            "{range: \"24h\"|\"7d\"|\"30d\"|\"90d\" (default 7d), agent?: claude|codex|grok|antigravity|prime|deepseek} → \
             {range, from, to, totals{tokens, input, output, cacheRead, cacheWrite, messages, costUsd, unpricedTokens, \
             cacheSavingsUsd}, agents[], models[], seriesUnit, series[{label, start, tokens, costUsd}], limits{codex[], \
             claude{block, week, note}}, scannedAt, estimateNote, scanning, generation, lastError, sources[], billing{agent: \
             subscription|api|openrouter}, openrouter{enabled, keyConfigured, checking, ledger{requests, tokens, costUsd, \
             byFeature[], byModel[]}, account{key{usage, usageDaily, usageWeekly, usageMonthly, limit, limitRemaining, \
             limitReset}, keyError, credits{totalCredits, totalUsage, remaining}, creditsError, checkedAt}}}. costUsd is \
             the API-equivalent value; spendUsd counts only agents billed with an API key; OpenRouter's figures are \
             OpenRouter's own (ledger: CodeCraft's requests; account: everything on the key)",
            Context::Global,
            always,
            |s, p| {
                let range = match opt_str(p, "range") {
                    Some(r) => Range::parse(r)
                        .ok_or_else(|| CommandError::BadParams(format!("unknown range {r:?} (24h, 7d, 30d or 90d)")))?,
                    None => Range::Week,
                };
                let agent = opt_agent(p)?;
                let mut v = s.usage.summary(range, agent);
                if !v.is_object() {
                    v = json!({ "range": range.id(), "totals": null });
                }
                if let Some(o) = v.as_object_mut() {
                    o.insert("scanning".into(), json!(s.usage.scanning));
                    o.insert("generation".into(), json!(s.usage.generation));
                    o.insert("lastError".into(), json!(s.usage.last_error));
                    o.insert("lastScan".into(), json!(s.usage.last_report));
                    o.insert("sources".into(), Value::Array(s.usage.sources()));
                    o.insert("billing".into(), json!(s.usage.billing()));
                    let key = crate::usage::openrouter_key(s).is_some();
                    o.insert("openrouter".into(), s.usage.openrouter_json(range, key));
                }
                Ok(v)
            },
        ),
        spec(
            "usage.settings",
            "Agent Usage: Allowed Agents",
            None,
            "{allow?: {<agent id>: bool}, billing?: {<agent id>: \"subscription\"|\"api\"|\"openrouter\"}, \
             openrouterAccount?: bool} — which agents' local histories CodeCraft may read (nothing is read until \
             allowed; false forgets what was read), how each agent is paid for (subscriptions show usage and limits, \
             not cost), and whether to ask OpenRouter for the key's usage and credits → {sources[{agent, label, \
             allowed: bool|null, detected, localUsage, files}], pending[agent ids detected and not answered yet], \
             billing, openrouterAccount, openrouterKey: bool}",
            Context::Global,
            always,
            |s, p| {
                if let Some(allow) = p.get("allow") {
                    let map = allow
                        .as_object()
                        .ok_or_else(|| CommandError::BadParams("allow must be an object {agent: bool}".into()))?;
                    let mut changes = Vec::new();
                    for (k, v) in map {
                        let a =
                            Agent::from_id(k).ok_or_else(|| CommandError::BadParams(format!("unknown agent {k:?}")))?;
                        let ok = v
                            .as_bool()
                            .ok_or_else(|| CommandError::BadParams(format!("{k}: expected true or false")))?;
                        changes.push((a, ok));
                    }
                    s.usage
                        .set_allowed(&changes)
                        .map_err(|e| CommandError::Failed(format!("cannot save usage settings: {e}")))?;
                    if changes.iter().any(|(_, ok)| *ok) || !s.usage.allowed().is_empty() {
                        s.usage.refresh();
                    }
                }
                if let Some(billing) = p.get("billing") {
                    let map = billing.as_object().ok_or_else(|| {
                        CommandError::BadParams("billing must be an object {agent: subscription|api|openrouter}".into())
                    })?;
                    let mut changes = Vec::new();
                    for (k, v) in map {
                        let a =
                            Agent::from_id(k).ok_or_else(|| CommandError::BadParams(format!("unknown agent {k:?}")))?;
                        let b = v.as_str().and_then(Billing::from_id).ok_or_else(|| {
                            CommandError::BadParams(format!("{k}: expected subscription, api or openrouter"))
                        })?;
                        changes.push((a, b));
                    }
                    s.usage
                        .set_billing(&changes)
                        .map_err(|e| CommandError::Failed(format!("cannot save usage settings: {e}")))?;
                }
                if let Some(v) = p.get("openrouterAccount") {
                    let on = v
                        .as_bool()
                        .ok_or_else(|| CommandError::BadParams("openrouterAccount must be true or false".into()))?;
                    s.usage
                        .set_openrouter_account(on)
                        .map_err(|e| CommandError::Failed(format!("cannot save usage settings: {e}")))?;
                }
                Ok(settings_json(s))
            },
        ),
    ]
}

fn always(_: &Session) -> Result<(), String> {
    Ok(())
}

fn opt_agent(p: &Value) -> Result<Option<Agent>, CommandError> {
    match opt_str(p, "agent") {
        Some(id) => {
            Agent::from_id(id).map(Some).ok_or_else(|| CommandError::BadParams(format!("unknown agent {id:?}")))
        }
        None => Ok(None),
    }
}

fn settings_json(s: &mut Session) -> Value {
    let pending: Vec<&str> = s.usage.pending().into_iter().map(Agent::id).collect();
    let key = crate::usage::openrouter_key(s).is_some();
    json!({
        "sources": s.usage.sources(),
        "pending": pending,
        "scanning": s.usage.scanning,
        "open": s.usage.open,
        "billing": s.usage.billing(),
        "openrouterAccount": s.usage.settings().openrouter_account,
        "openrouterKey": key,
    })
}
