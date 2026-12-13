---
name: agent-connect
description: >-
  Orchestrate codex-cli, opencode, and grok-cli as persistent bidirectional live Antigravity-style
  subagents through the agent-connect MCP server with free model selection, context window sizing
  (e.g. 500k), mid-turn steering, queued follow-ups, question relay, git worktree isolation, parallel
  fanout, and code reviews.
---

# Agent Connect Multi-Agent Orchestration Guide

Use `agent-connect` whenever delegating tasks to external terminal agents (`codex`, `opencode`, `grok`), running multiple models in parallel, or collaborating interactively across agents like Antigravity's built-in subagents.

## Closest Native Subagent Experience (`invoke_subagent` + `send_message`)

For tasks where you want **background execution, automatic wakeup on completion, and natural multi-turn `send_message` conversation**:

1. Launch `invoke_subagent` with:
   - `TypeName: "codex-agent"` (Codex `app-server --stdio`: `turn/steer`, `turn/interrupt`, `requestUserInput` relay)
   - `TypeName: "opencode-agent"` (OpenCode `acp`: `_session/steering`, `session/cancel`, `session/fork`)
   - `TypeName: "grok-agent"` (Grok `agent stdio`: `_x.ai/interject`, `session/cancel`, safe `read_only` CLI sandbox)
2. Each wrapper binds 1:1 to a warm persistent `agent_id` (`transport: "auto"`), waits in the background without blocking the parent `agy` session, relays any `awaiting_input` questions back to you, and automatically routes your future `send_message` follow-ups (`steer`, `queue`, `interrupt`, or idle continuation) to that bound session.

## Live Status Display Below Antigravity Dialog Box

- **Per-Session Stacked Live Status Line (`stack_with_default: true`)**: Each bridge process writes `~/.agent-connect/live/<ownerPid>.json` so concurrent Antigravity sessions stay isolated. `bin/statusline.mjs` renders `●` running, `?` awaiting input, `◌` queued, `Q<n>` queued follow-ups, model/effort/`500k` context, elapsed time (`1h05m` for long runs), worktree badge, and live activity.

## Deep Per-CLI Protocol Adaptation & MCP Tools

1. **Discover Backends & Models First**:
   - Call `list_backends` to check CLI readiness & live capabilities (`liveSession`, `midTurnSteer`, `turnInterrupt`, `userInputRelay`) and `list_models` to pick exact model IDs, `reasoning_effort` (`xhigh`, `max`), and `context_window` (`500k`).
2. **Unlimited Execution + Live Persistent Sessions (`transport: "auto"`)**:
   - Default `permission_mode` is `auto_approve` and default `timeout_ms` is **`0` (unlimited)** so deep reasoning (`ultra`, `persistent`, `xhigh`, `max`) runs freely to natural completion. Use `permission_mode: "read_only"` for audits/reviews.
   - Calls exceeding `wait_timeout_ms` (default `120000` ms) return `still_running: true` safely under MCP's 3-minute RPC limit without interrupting the background process; continue calling `wait_agents` until completion.
   - Warm live processes stay open across idle turns (`liveSessionIdleMs: 900000`) for instant multi-turn `send_to_agent` and automatically re-attach via `thread/resume` / `session/resume` after idle eviction.
   - Full untruncated outputs are saved to `artifact_path` (`~/.agent-connect/artifacts/<agent_id>.md`).
3. **Mid-Turn Messaging, Question Relay & Lifecycle Control**:
   - **`send_to_agent` (`delivery: "auto" | "steer" | "queue" | "interrupt"`)**:
     - `auto` / `steer`: injects mid-turn into an active run (`turn/steer` on Codex, `_session/steering` on OpenCode, `_x.ai/interject` on Grok), or queues automatically if mid-turn steering isn't active.
     - `queue`: queues behind the active turn (`queued_messages` increments) and auto-drains right when the turn finishes.
     - `interrupt`: interrupts the active turn without losing session history (`turn/interrupt` / `session/cancel`) and immediately starts the new prompt.
     - When `status === "awaiting_input"` (e.g. Codex `requestUserInput`), call `send_to_agent(agent_id, prompt=...)` (or `answers={...}`) to resume the paused turn.
   - **`manage_agents`**: supports `list`, `interrupt` (soft stop preserving session), `close_session` (close warm idle process), `cancel`, `cancel_all`, `cleanup_worktree`, `remove`, and `prune`.
4. **Parallel Fanout & Reviews**:
   - Use `spawn_agent` + `wait_agents` or `fanout_agents` (`worktree: true` when parallel agents edit files) and `code_review` for read-only diff reviews.
