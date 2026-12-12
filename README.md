# Agent Connect (`agent-connect`)

Lightweight, zero-dependency MCP server + CLI + Antigravity skill bridging **Antigravity CLI (`agy`)** with **`codex-cli`**, **`opencode`**, and **`grok-cli`**, enabling subagent-style multi-agent orchestration with free model selection across backends.

## Features

- **Zero Runtime Dependencies**: Pure Node.js ESM (`>=20.0.0`), fast startup, stdio MCP transport.
- **3 Terminal Agent Backends**:
  - `codex` (`codex exec`, `codex exec resume/fork`, `codex review`, `-m`, `-c model_reasoning_effort=...`, `-c model_context_window=...`, `--output-schema`, `-i` images, sandboxing)
  - `opencode` (`opencode run --format json`, 110+ models via `provider/model#variant`, enriched context/effort metadata, `--agent build|plan|explore|general`, `--session/--fork`, `-f` files)
  - `grok` (`grok --prompt-file ... --output-format streaming-json`, `-m`, `--reasoning-effort`, `context_window` e.g. `500k` via isolated `GROK_HOME` overlay, `-r/--fork-session`, `--permission-mode`, `--tools/--disallowed-tools`, `--json-schema`)
- **Antigravity-Style Multi-Agent Subagents**:
  - Sync (`run_agent`), async background (`spawn_agent` + `wait_agents` + `get_agent`), session continuation/forking (`send_to_agent`), and lifecycle management (`manage_agents` with `compact` list & `cancel_all`).
  - **MCP Timeout Guard (`wait_timeout_ms`)**: Long-running `xhigh`/`max` calls gracefully return `still_running: true` (or `partial_timeout: true` in `fanout_agents`) after `wait_timeout_ms` (default 120s) without losing background progress or hitting 3-minute MCP RPC deadlines.
- **Live Antigravity UI Visibility (Subagent-Style)**:
  - **Stacked Live Status Line (`bin/statusline.mjs`)**: Automatically configures `~/.gemini/antigravity-cli/settings.json` (`stack_with_default: true`) to render active, queued, and recent `codex` / `opencode` / `grok` subagent calls (model, effort, `500k` context, elapsed time, live tool/command activity) directly beneath Antigravity's dialog box.
  - **Native Subagent Wrappers (`codex-agent`, `opencode-agent`, `grok-agent`)**: Installed into `~/.gemini/config/agents/` so Antigravity can also launch them via `invoke_subagent` with native Active Tasks bar & `/agents` inspector integration.
- **Git Worktree Isolation**: Pass `worktree: true` on parallel writing agents so each edits safely in a temporary git worktree with automatic `git_summary` diff reporting.
- **Rich Orchestration Tools**:
  - `fanout_agents`: Parallel task execution or multi-model prompt broadcasting.
  - `collaborate`: `pipeline` (stage handoffs), `review_loop` (author-reviewer iteration until approved), and `debate` (multi-round cross-critique + synthesis).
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
- `agent-connect statusline`: Render the live Antigravity statusLine output from `~/.agent-connect/live.json`.
- `agent-connect doctor [--json]`: Check `codex`, `opencode`, `grok`, auth status, and Antigravity integration.
- `agent-connect models [codex|opencode|grok|all] [--query <q>] [--provider <p>] [--include-hidden] [--refresh]`: List and filter available models.
- `agent-connect run <backend> --prompt "..." [--model ...] [--effort ...] [--context-window 500k] [--wait-timeout 120000] [--cwd ...] [--mode ...] [--worktree]`: Run a single turn directly from terminal.
- `agent-connect install-agy [--uninstall] [--force-statusline]`: Install or remove MCP server (`agy mcp add`), skill (`~/.gemini/config/skills/agent-connect/SKILL.md`), native subagent wrappers (`~/.gemini/config/agents/*.md`), and stacked `statusLine` (`~/.gemini/antigravity-cli/settings.json`).

## MCP Tools (11)

1. `list_backends` — Check installed CLIs, versions, auth, and capabilities.
2. `list_models` — Search models & reasoning effort options across all backends.
3. `run_agent` — Synchronous single turn with model/effort/role/permission selection.
4. `spawn_agent` — Background subagent launch returning `agent_id` immediately.
5. `send_to_agent` — Resume or fork an agent session (optionally switching model).
6. `wait_agents` — Wait for `all` or `any` background agents without polling.
7. `get_agent` — Inspect status, output, events, turn history, and git diff.
8. `manage_agents` — List, cancel, cleanup worktree, remove, or prune agents.
9. `fanout_agents` — Parallel heterogeneous tasks or broadcast prompt to multiple models.
10. `collaborate` — Multi-agent `pipeline`, `review_loop`, or `debate`.
11. `code_review` — Read-only single or multi-model diff review.

## MCP Resources (3)

- `bridge://status`
- `bridge://agents`
- `bridge://agents/{agent_id}`

## Configuration (Optional)

Create `~/.agent-connect/config.json` or `<repo>/.agent-connect.json` to override defaults:

```json
{
  "defaultTimeoutMs": 600000,
  "defaultWaitTimeoutMs": 120000,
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
