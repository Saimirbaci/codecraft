# PI Core in CodeCraft

PI Core is a human-controlled agent harness (`~/Dev/opsync/repos/automations/pi_core`, extracted
from Friday). Every action it takes can park at a **gate** until a human decides. CodeCraft is a
reviewer for it: **View › Tool Windows › PI Core**, or the `picore.*` commands.

## How it connects

- CodeCraft starts PI Core's daemon (`pi-daemon <data dir>`) on the first run and stops it with
  the session (SIGINT, so runs journal their end). Data dir: `$CODECRAFT_HOME/picore`
  (default `~/.codecraft/picore`); runs from earlier sessions stay there.
- The daemon listens on a random IPv4 loopback port with a per-launch bearer token from its
  owner-only connection descriptor; CodeCraft speaks control protocol v1 (`POST /v1/command`).
- `pi-daemon` is looked up as: the path in PI Core › Settings (`picore.settings {daemon}`),
  `$PI_CORE_HOME/target/{release,debug}`, `~/.cargo/bin`, `~/.local/bin`, Homebrew, `PATH`.
  Never `pi`: that name is also Mario Zechner's coding agent.
- Provider keys (`ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `OPENROUTER_API_KEY`, `OLLAMA_HOST`,
  `SPARK_GATEWAY_URL`) are read by the daemon from its environment, which it inherits from
  CodeCraft.

## Gates

| Kind | What waits | Modify replaces |
|---|---|---|
| `llm_call` | the outbound request | the whole request `{messages, tools, model, system?}` |
| `tool_call` | a tool call | the tool input |
| `child_spawn` | a child agent | the spawn input |
| `compaction` | dropping history for a summary | the summary text |
| `steering` | an injected steering message | the message text |
| `submit` | `submit_work` | the submission |

Decisions: **Proceed**, **Run edited** (modify), **Reject** (feedback goes to the model),
**Abort** (ends the run). Run controls: **Pause**, **Step** (release one action, stay paused),
**Resume**, **Stop**.

Gate scope (live, `picore.setGateMode` / `setGatePolicy` / `setToolRule`):
- **Manual** blocks the kinds and tools whose policy is Block; **Auto** records everything and
  never blocks.
- A policy per kind; for tool calls, rules by exact name or `prefix*` (`mcp__*` covers every MCP
  tool). An exact name beats the longest matching prefix, which beats the Tool call default.
- Start presets: *Review every action* (PI Core's local default), *Review tool calls*, *Record
  only*.

The journal (every proposal, decision, message, tool result) is browsable in the window; any
event can be annotated (labels + note) and the run exported as JSONL (`picore.export`), the
format PI Core uses for training data.

## Code

- `crates/picore` (L0): daemon launcher, protocol client, snapshot/event model, gate scope
  (`policy_for` mirrors PI Core's `PiLabGateConfig::policy_for`).
- `crates/engine/src/picore.rs` + `picore_cmds.rs`: a worker thread per run (commands + 300 ms
  snapshot polling), drained in `Session::pump`.
- `crates/ui-egui/src/picore_panel.rs`: the tool window.
- Tests: `PI_DAEMON=<path to pi-daemon> cargo test -p codecraft-picore -p codecraft-engine
  -p codecraft-ui-egui --test it picore` runs the live tests against the real daemon (mock
  provider); without it they skip.
