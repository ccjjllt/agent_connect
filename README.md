# Agent Connect (`agent-connect`)

Lightweight, zero-dependency MCP server + CLI + Antigravity skill bridging **Antigravity CLI (`agy`)** with **`codex-cli`**, **`opencode`**, and **`grok-cli`**, enabling subagent-style multi-agent orchestration with free model selection across backends.

## Features

- **Zero Runtime Dependencies**: Pure Node.js ESM (`>=20.0.0`), fast startup, stdio MCP transport.
- **3 Deeply Adapted Terminal Agent Backends (Live Bidirectional RPC + CLI Fallback)**:
  - `codex` (`codex app-server --stdio` live persistent sessions with `turn/steer`, `turn/interrupt`, `item/tool/requestUserInput` relay, `thread/start|resume|fork`, `model_context_window`; plus `codex exec` / `codex review` fallback)
  - `opencode` (`opencode acp` live persistent sessions with `_session/steering`, `session/cancel`, `session/fork`, dynamic `session/set_config_option` for `model`/`effort`/`mode`, 88+ models; plus `opencode run --format json` fallback)
  - `grok` (`grok agent --no-leader stdio` live ACP sessions with `_x.ai/interject`, `session/cancel`, `GROK_HOME` `500k` overlay; plus `grok --sandbox read-only --prompt-file` fallback for strict `read_only` & tool-filtered runs)
- **Native Antigravity Subagent Experience (`invoke_subagent` + `send_message`)**:
  - **Persistent 1:1 Native Subagent Wrappers (`codex-agent`, `opencode-agent`, `grok-agent`, `inheritMcp: true`)**: Launch via `invoke_subagent` for background execution, automatic wakeup on completion, seamless `send_message` multi-turn routing, mid-turn steering, queued follow-ups, non-destructive interrupts, and `awaiting_input` question relay.
  - **Mid-Turn Delivery (`delivery: "auto" | "steer" | "queue" | "interrupt"`)**: Send messages to running agents via native mid-turn steering (`turn/steer` / `_session/steering` / `_x.ai/interject`), automatic queued follow-ups (`Q<n>`), or soft interrupts (`manage_agents` `action: "interrupt"` / `"close_session"`).
  - **Unlimited Execution + Non-Blocking MCP Wait Slice (`wait_timeout_ms`)**: Execution has **no hard timeout cap by default (`defaultTimeoutMs: 0`)**, letting deep models (`ultra`, `persistent`, `xhigh`, `max`) finish naturally like Antigravity subagents. Long calls gracefully return `still_running: true` (or `partial_timeout: true` in `fanout_agents` / `wait_timed_out: true` in `wait_agents`) after `wait_timeout_ms` (default 120s) without interrupting the running agent or hitting 3-minute MCP RPC deadlines.
- **Live Antigravity UI Visibility (Per-Session Isolated)**:
  - **Per-Session Stacked Status Line (`bin/statusline.mjs`)**: Each bridge process writes to `~/.agent-connect/live/<ownerPid>.json`, so concurrent Antigravity sessions only see their own `codex` / `opencode` / `grok` calls (`●` running, `?` awaiting input, `◌` queued, `Q<n>` queued count, `1h05m` long-run timer, `500k` context, live tool/command activity) directly beneath their dialog box.
- **Full-Autonomy + Artifact Handoffs**: Full untruncated outputs are saved to `artifact_path` (`~/.agent-connect/artifacts/<agent_id>.md`) for downstream inspection or peer handoff without truncation loss.
- **Git Worktree Isolation**: Pass `worktree: true` on parallel writing agents so each edits safely in a temporary git worktree with automatic `git_summary` diff reporting.
- **Parallel Fanout & Code Review**:
  - `fanout_agents`: Parallel task execution or multi-model prompt broadcasting with bounded concurrency.
  - `code_review`: Single or multi-model read-only review panel over uncommitted changes, branches, or commits.

## Quick Start

```bash
# 1. Inspect installed CLIs, auth status, and available models
node ./bin/agent-connect.mjs doctor
node ./bin/agent-connect.mjs models all --query gpt

# 2. Register MCP server, skill, native subagents & stacked statusLine in Antigravity CLI
node ./bin/agent-connect.mjs install-agy

# 3. Verify Antigravity sees the MCP server & custom subagents
agy mcp list
agy agents
```

## CLI Reference

- `agent-connect serve` (default): Start the MCP stdio server.
- `agent-connect statusline`: Render the live Antigravity statusLine output from per-session `~/.agent-connect/live/<ownerPid>.json`.
- `agent-connect doctor [--json]`: Check `codex`, `opencode`, `grok`, auth status, and Antigravity integration.
- `agent-connect models [codex|opencode|grok|all] [--query <q>] [--provider <p>] [--include-hidden] [--refresh]`: List and filter available models.
- `agent-connect run <backend> --prompt "..." [--model ...] [--effort ...] [--context-window 500k] [--timeout-ms 0] [--wait-timeout 120000] [--cwd ...] [--mode ...] [--worktree]`: Run a single turn directly from terminal.
- `agent-connect install-agy [--uninstall] [--force-statusline]`: Install or remove MCP server (`agy mcp add`), skill (`~/.gemini/config/skills/agent-connect/SKILL.md`), native subagent wrappers (`~/.gemini/config/agents/*.md`), and stacked `statusLine` (`~/.gemini/antigravity-cli/settings.json`).

## MCP Tools (10)

1. `list_backends` — Check installed CLIs, versions, auth, and capabilities.
2. `list_models` — Search models & reasoning effort options across all backends.
3. `run_agent` — Synchronous single turn with model/effort/role/permission selection.
4. `spawn_agent` — Background subagent launch returning `agent_id` immediately.
5. `send_to_agent` — Resume or fork an agent session (optionally switching model).
6. `wait_agents` — Wait for `all` or `any` background agents without polling.
7. `get_agent` — Inspect status, output, events, turn history, and git diff.
8. `manage_agents` — List, cancel, cleanup worktree, remove, or prune agents.
9. `fanout_agents` — Parallel heterogeneous tasks or broadcast prompt to multiple models.
10. `code_review` — Read-only single or multi-model diff review.

## MCP Resources (3)

- `bridge://status`
- `bridge://agents`
- `bridge://agents/{agent_id}`

## Configuration (Optional)

Create `~/.agent-connect/config.json` or `<repo>/.agent-connect.json` to override defaults:

```json
{
  "defaultTimeoutMs": 0,
  "defaultWaitTimeoutMs": 120000,
  "defaultTransport": "auto",
  "liveSessionIdleMs": 900000,
  "maxConcurrency": 4,
  "defaultPermissionMode": "auto_approve",
  "backends": {
    "codex": { "defaultModel": "gpt-6.2-sol" },
    "opencode": { "standalone": false },
    "grok": {}
  }
}
```

## Troubleshooting

- **Grok reports not authenticated**: Run `grok login` in your terminal to sign in; `codex` and `opencode` remain immediately usable in the meantime.
- **Permission modes**: Default is `"auto_approve"` (non-blocking subagent execution matching Antigravity subagents). Use `permission_mode: "read_only"` for audits/reviews or `"full_access"` for unsandboxed runs.
