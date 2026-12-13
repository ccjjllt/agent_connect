---
name: agent-connect
description: >-
  Orchestrate codex-cli, opencode, and grok-cli through the high-performance Rust agent-connect MCP
  bridge with shared multiplexed backend daemons, zero-polling Unix socket reactive wakeup, instant
  mid-turn steering, question relay, 500k context sizing, git worktree isolation, parallel fanout,
  and code reviews.
---

# Agent Connect Multi-Agent Orchestration Guide

Use `agent-connect` whenever delegating tasks to external terminal agents (`codex`, `opencode`, `grok`), running multiple models in parallel, or collaborating interactively across agents like Antigravity's built-in subagents.

## Closest Native Subagent Experience (`invoke_subagent` + Reactive `wait`)

1. Launch `invoke_subagent` with:
   - `TypeName: "codex-agent"` (Codex `app-server --stdio`: multiplexed `threadId`, `turn/steer`, `turn/interrupt`, `requestUserInput` relay)
   - `TypeName: "opencode-agent"` (OpenCode `acp`: multiplexed `sessionId`, `_session/steering`, `session/cancel`, `session/fork`)
   - `TypeName: "grok-agent"` (Grok `agent stdio`: multiplexed `sessionId`, `_x.ai/interject`, `session/cancel`, safe `read_only` CLI sandbox)
2. Inside the wrapper, `spawn_agent` pairs with `agent-connect wait <agent_id> --close-on-signal --stream-events` over the local Unix domain socket (`~/.agent-connect/sock/owner-<pid>.sock`):
   - **Zero polling**, real-time streamed tool/thought lines in `/tasks`, and **automatic cancel/cleanup** if `manage_subagents(kill)` terminates the wrapper (`SIGTERM`/`SIGHUP`).
   - **Instant mid-turn `send_message`**: Antigravity wakes the idle-waiting wrapper immediately on `send_message`, so follow-ups steer (`turn/steer`, `_session/steering`, `_x.ai/interject`), queue, or interrupt without waiting for a 60s wait slice.
   - **Native `Workspace: "branch" | "share"` pass-through**: each wrapper passes its isolated workspace path directly as `cwd`.

## Shared Multiplexed Daemon Architecture & Stacked StatusLine

- **N Sessions over 1 Daemon per Backend/Profile**: Concurrent `codex`, `opencode`, and `grok` agents multiplex over shared warm daemons keyed by `(backend, bin, env, grokContextProfile)`, slashing multi-agent RAM (especially multi-hundred-MB child CLIs) and startup handshake overhead while closing idle daemons after `liveSessionIdleMs` (default `900000` ms).
- **Native Rust Stacked StatusLine (~2–5 ms cold start)**: `agent-connect statusline` reads per-owner snapshots (`~/.agent-connect/live/<ownerPid>.json`) and walks `/proc/<pid>/stat` with zero subprocess forks, rendering `●` running, `?` awaiting input, `◌` queued, `Q<n>` queued count, model/effort/`500k` context, elapsed duration, worktree badge, and live activity.

## Deep Per-CLI Protocol Adaptation & MCP Tools

1. **Discover Backends & Models First**:
   - Call `list_backends` to check CLI readiness, capabilities (`liveSession`, `midTurnSteer`, `turnInterrupt`, `userInputRelay`), and active `shared_daemons`; call `list_models` to pick exact model IDs, `reasoning_effort` (`xhigh`, `max`), and `context_window` (`500k`).
2. **Unlimited Execution (`timeout_ms: 0`) + Reactive Waiting**:
   - Default `permission_mode` is `auto_approve` and default `timeout_ms` is `0` (unlimited). Use `permission_mode: "read_only"` for audits/reviews.
   - Direct MCP callers can pair `spawn_agent` with `wait_agents` (returns `still_running: true` safely under `wait_timeout_ms: 120000` without interrupting the agent) or `agent-connect wait <agent_id>`.
   - Full untruncated outputs are persisted to `artifact_path` (`~/.agent-connect/artifacts/<agent_id>.md`).
3. **Mid-Turn Messaging, Question Relay & Lifecycle Control**:
   - `send_to_agent(delivery="auto"|"steer"|"queue"|"interrupt")`: steers active runs, queues follow-ups (`queued_messages` drains in order), interrupts without losing session history, or answers `status === "awaiting_input"` (`answers={...}` or `prompt=...`).
   - `manage_agents`: `list`, `interrupt`, `close_session`, `cancel`, `cancel_all`, `cleanup_worktree`, `remove`, `prune` (cleaning open sessions).
4. **Parallel Fanout & Reviews**:
   - Use `fanout_agents` (`worktree: true` when parallel agents edit the same repo) and `code_review` for read-only diff reviews.
