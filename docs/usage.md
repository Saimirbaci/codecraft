# Agent Usage

**Tools › Agent Usage** (or Find Action: "Agent Usage", or **Usage** in the Agents tool window)
shows how much the coding agents CodeCraft drives have used, and what is left of their plans:
tokens and messages over **24h / 7d / 30d / 90d**, a per-day chart (per hour for 24h), tables by
agent and by model, a **Limits** section and an **OpenRouter** section. The agents' data comes
from the history files each agent CLI already keeps on this machine; CodeCraft adds nothing to
them.

## Subscriptions, API keys and OpenRouter

Each agent has a **billing** (the Billing column of the agent table, `usage.settings {billing}`):

| Billing | Default for | Shown as |
|---|---|---|
| **Subscription** | Claude Code, Codex, Grok, Antigravity | tokens, messages and the plan's limits (Limits). No money: a flat plan isn't billed per token. **API value** (header) adds what the same usage would cost at API prices, as an estimate. |
| **API key** | DeepSeek Harness | the estimated cost from public prices (below); counts as **Paid per token** |
| **OpenRouter** | Prime Agent (its telemetry says it runs on an OpenRouter key) | "via OpenRouter": the cost comes from OpenRouter itself (next section) |

### OpenRouter

OpenRouter reports what it charged, so nothing billed through it is estimated:

- **Code Craft's own requests** (commit messages, inline completion, Modify Code with the
  OpenRouter provider): each reply's `usage.cost` is appended to `~/.codecraft/usage/openrouter.jsonl`
  (time, feature, model, tokens, cost; mode 0600; never prompts or replies; rotated at 8 MB). The
  section lists their cost by feature and by model for the range.
- **The key** (`GET https://openrouter.ai/api/v1/key`): its usage today, this week, this month and
  in total, and its limit and what is left of it. This covers every app using the key, agents like
  Prime Agent included.
- **The account** (`GET /api/v1/credits`): credits bought, used and left. Organization accounts
  need a management key there; the 403 is shown as "not available".

The key is the OpenRouter key from Settings › Version Control › Commit Message Generation, else
`OPENROUTER_API_KEY`. It is sent only to OpenRouter (as a bearer token, through curl's stdin so it
never shows in the process list), every 5 minutes while the window is open or on Refresh. Turn
it off with "Ask OpenRouter for this key's usage and credits" (`usage.settings
{openrouterAccount: false}`). Reading the agents' histories still makes no network call.

## Permission first

Nothing is read until you allow an agent. The first time the window opens it lists the agents
found on this machine and asks, per agent, **Allow** or **Don't Allow**. The answers are saved in
`~/.codecraft/usage/settings.json` (or `$CODECRAFT_HOME/usage/`), and can be changed under
*Agents and permissions*. Unticking an agent forgets everything read for it (aggregate, limits and
file offsets) and removes it from the cache at the next scan.

## What is read

| Agent | Files | Taken from each line |
|---|---|---|
| Claude Code | `$CLAUDE_CONFIG_DIR/projects/**/*.jsonl` (comma-separated dirs), else `~/.config/claude/projects` and `~/.claude/projects` | assistant messages: `message.usage` (input, output, cache read, 5-minute and 1-hour cache writes), `message.model`, `timestamp`, `message.id` + `requestId` |
| Codex | `$CODEX_HOME` or `~/.codex`: `sessions/**/rollout-*.jsonl`, `archived_sessions/**` | `turn_context.model`; `token_count` events: `last_token_usage` / `total_token_usage` and `rate_limits` |
| Grok | `~/.grok/sessions/*/*/updates.jsonl` | `turn_completed` updates: `usage.modelUsage` per model, including the cost Grok logs (`costUsdTicks`) |
| Antigravity | `~/.gemini/antigravity-cli/brain/*/.system_generated/logs/transcript.jsonl` (and `~/.gemini/antigravity/…`) | `PLANNER_RESPONSE` steps: model, input, cache read, output tokens |
| Prime Agent | `~/.prime/agent/telemetry.jsonl` | `agent session ended` events: session token totals (no model is logged) |
| DeepSeek Harness | — | logs no token usage locally: listed as "no local usage data" |

Only token counts, model names, timestamps, Codex's rate-limit numbers and (hashed) message ids
are taken; serde skips the rest of each line unread. Conversation text, prompts, tool output and
file contents are never kept. CodeCraft reads no credentials, keychain items or auth files of the
agents. The only network call is the optional OpenRouter one above, with CodeCraft's own key.

### Scanning

Scans run on a worker thread (`usage.refresh`; automatically every 60 seconds while the window is
open) and land in `Session::pump`. They are incremental: for each file the cache remembers its
length and the offset read up to, so a rescan reads only appended bytes; a half-written last line
waits for the next scan; a file that shrank is read again (de-duplication keeps counts right).
Lines over 8 MB are skipped without being buffered; a line is only JSON-parsed when it contains
the agent's marker (`"usage"`, `token_count`, …).

Claude Code writes a streamed reply once per content block with the same message id and request
id, and resumed sessions copy earlier lines into a new file: records are de-duplicated by
(message id, request id) across all files, keeping the copy with the most output tokens.
Codex events are de-duplicated per file by timestamp and cumulative total; a repeated cumulative
total is not new usage.

The aggregate (hourly buckets per agent × model, kept **92 days**) is cached in
`~/.codecraft/usage/cache.json`: versioned JSON holding hashes of file paths (not the paths),
written atomically. A cache that is corrupt, over 256 MB or of another version is dropped and
rebuilt by a full rescan.

Measured on a real history (2.6 GB: 369 Claude Code files, 27 Codex rollouts, Grok, Antigravity,
Prime Agent): a cold scan took about 10 s in a release build (40 s in a debug build), a rescan
with nothing new about 30 ms, and the cache was 3 MB.

## How cost is estimated (API keys, and the API value of subscriptions)

Estimates are **API-equivalent**: what the same tokens would cost on the provider's
pay-as-you-go API. They are spend only for agents billed with an API key.
Prices (USD per million tokens: input, output, short and long cache writes, cache reads) are in
one table, `crates/usage/src/price.rs`, with the pages they came from. A model matches a row by
its id, optionally with a date suffix (`claude-haiku-4-5-20251001`) or provider prefix.

- `cost = input × in + output × out + cache read × read + cache writes × write` (per MTok).
- Codex/OpenAI `input_tokens` include cached tokens; they are split so cached tokens are priced
  as cache reads.
- Claude Haiku 5.5 requests whose prompt is over 100,000 tokens are recorded as
  `claude-haiku-5-5 (>100k)` and priced at its long-prompt tier.
- **Cache savings** = cache-read tokens × (input price − cache-read price).
- Grok's cost is the one Grok logs.
- A model without a price (and no logged cost) is counted in tokens and shown as cost
  "unknown"; totals add "+ unknown".
- Not modelled: fast mode, batch, data residency (1.1×) and OpenAI long-context surcharges.

## Limits

- **Codex** writes its rate-limit windows (`primary`, `secondary`: used percent, window length,
  reset time; plan type, credits) into every `token_count` event. The newest snapshot is shown
  with used %, remaining % and time to reset. If the reset time has passed since Codex reported
  it, the window is marked as reset (the numbers are from before).
- **Claude Code** does not save the plan's remaining limit to disk (it comes from the API's
  response headers and an authenticated endpoint, which CodeCraft does not call). The screen
  shows the **current 5-hour block** computed from local history the way ccusage does (a block
  starts at the hour of the first message after a break, lasts five hours; a new one starts after
  it ends or after five idle hours) with its tokens, estimated cost, messages and time until it
  resets, plus the rolling **7-day total**. The exact remaining percentage is not available
  locally.
- Grok, Antigravity, Prime Agent and DeepSeek Harness log no limit information locally.

## Commands

| Id | Params | Result |
|---|---|---|
| `usage.open` | — | shows the window; first scan if nothing is loaded → `{sources, pending, scanning}` |
| `usage.refresh` | — | starts an incremental scan and asks OpenRouter again → `{started, scanning}` |
| `usage.summary` | `{range: "24h"\|"7d"\|"30d"\|"90d", agent?}` | totals (`tokens`, `costUsd` = API value, `spendUsd` = API-key spend, `subscriptionTokens`, `openrouterTokens`, …), `agents[]` (with `billing`), `models[]`, `series[]`, `limits{codex[], claude}`, `billing`, `openrouter{enabled, keyConfigured, ledger, account}`, `scannedAt`, `scanning`, `generation`, `sources[]` |
| `usage.settings` | `{allow?: {claude: true, …}, billing?: {claude: "subscription"\|"api"\|"openrouter"}, openrouterAccount?: bool}` | `{sources[…], pending[], billing, openrouterAccount, openrouterKey}` |

## Code

- `crates/usage` (L0, std + serde): `parse.rs` (per-agent line formats), `lines.rs`
  (incremental, capped line reader), `store.rs` (aggregate, de-duplication, cache), `scan.rs`
  (file discovery, per-file offsets), `summary.rs` (ranges, series, 5-hour blocks, Codex
  windows), `price.rs` (price table).
- `crates/engine/src/usage.rs` (state, worker, pump), `usage_cmds.rs` (commands);
  tests in `crates/engine/tests/it/usage.rs`.
- `crates/ui-egui/src/usage_ui.rs` (the window).
