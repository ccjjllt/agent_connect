# Agent Connect

A lightweight, zero-runtime-overhead **Rust** MCP bridge & multi-agent orchestrator connecting **Antigravity CLI (`agy`)** with **Codex CLI (`codex`)**, **OpenCode (`opencode`)**, and **Grok CLI (`grok`)** as shared multiplexed persistent live subagents.

## Key Features

- **Full Native Rust Architecture**: Single compiled binary (`agent-connect`) with Tokio async stdio MCP server, non-blocking Unix domain socket IPC, coalesced disk persistence, and a **~2–5 ms** cold-start terminal statusLine (`statusline` bypasses async runtime initialization).
- **Shared Multiplexed Backend Daemons**:
  - **Codex (`codex app-server --stdio`)**: Multiple `threadId` conversations multiplex over one warm `app-server`, supporting `turn/steer`, `turn/interrupt`, `thread/resume`, `thread/fork`, and `item/tool/requestUserInput` relay.
  - **OpenCode (`opencode acp`)**: Multiple `sessionId` conversations multiplex over one warm ACP process (`_session/steering`, `session/cancel`, `session/fork`, dynamic `model` / `effort` / `mode` switching, 88+ models).
  - **Grok (`grok agent stdio`)**: Multiple `sessionId` conversations multiplex over one warm ACP process (`_x.ai/interject`, `session/cancel`, shared per-profile `GROK_HOME` `500k` context overlays), with automatic `read-only` CLI sandbox isolation for reviews/audits.
- **Native Antigravity Subagent Integration (`invoke_subagent`)**:
  - `codex-agent`, `opencode-agent`, and `grok-agent` pair `spawn_agent` with `agent-connect wait <agent_id> --close-on-signal --stream-events` over `~/.agent-connect/sock/owner-<pid>.sock`.
  - Delivers **zero-polling reactive wakeup**, **instant mid-turn `send_message` steering**, live streamed activity logs in `/tasks`, native `Workspace: "branch" | "share"` pass-through, and automatic child session cancellation on `manage_subagents(kill)`.
- **Parallel Orchestration & Code Reviews**: `fanout_agents` (with bounded concurrency & optional `worktree: true` isolation) and `code_review` (multi-model panel or native `codex review`).

## Build & Install

```bash
# Build optimized release binary
cargo build --release

# Register MCP server, native subagent wrappers, skill, statusLine, and ~/.local/bin/agent-connect symlink
./target/release/agent-connect install-agy

# Verify environment & backend readiness
agent-connect doctor
```

Then restart `agy` (or reconnect the `agent-connect` MCP server) to activate the Rust binary.

## CLI Subcommands

- `agent-connect [serve]` — Start the MCP stdio server + Unix domain socket IPC server (`~/.agent-connect/sock/owner-<pid>.sock`).
- `agent-connect statusline` — Render per-session live status line for Antigravity (`stack_with_default: true`).
- `agent-connect wait <agent_id> [--timeout-ms 0] [--close-on-signal] [--stream-events]` — Event-driven wait over Unix domain socket (with disk fallback).
- `agent-connect doctor [--json]` — Inspect installed CLIs, auth, models, and `agy` configuration.
- `agent-connect models [backend]` — List/search models across `codex`, `opencode`, and `grok`.
- `agent-connect run <backend> -p "..."` — Run a one-shot turn from the terminal.
- `agent-connect install-agy [--uninstall]` — Install or cleanly uninstall `agy` integration.

## Running Tests

```bash
cargo test
```
