---
name: agent-connect
description: >-
  Orchestrate codex-cli, opencode, and grok-cli as multi-agent subagents through the
  agent-connect MCP server with free model selection, context window sizing (e.g. 500k),
  session continuity, git worktree isolation, bounded parallel fanout, pipelines, review
  loops, debates, and code reviews.
---

# Agent Connect Multi-Agent Orchestration Guide

Use the `agent-connect` MCP tools whenever delegating tasks to external terminal coding agents (`codex`, `opencode`, `grok`), comparing models across providers, or running multi-agent engineering workflows.

## Live Status Display Below Antigravity Dialog Box

Agent Connect integrates with Antigravity CLI in **two complementary ways**:

1. **Automatic Live Status Line (`stack_with_default: true`)**:
   - Every `run_agent`, `spawn_agent`, `send_to_agent`, `fanout_agents`, `collaborate`, and `code_review` call writes throttled live telemetry to `~/.agent-connect/live.json`.
   - `bin/statusline.mjs` automatically renders running, queued, and recently finished calls (backend, model, reasoning effort, context window, elapsed time, worktree badge, and live tool/command event) directly beneath Antigravity's input box while preserving Antigravity's built-in status indicators.
2. **Native Antigravity Subagent Cards (`invoke_subagent`)**:
   - When the user wants an external coding agent rendered directly inside Antigravity's native **Active Tasks** bar and `/agents` inspector panel, launch the corresponding wrapper subagent via `invoke_subagent`:
     - `TypeName: "codex-agent"`
     - `TypeName: "opencode-agent"`
     - `TypeName: "grok-agent"`
   - Pass the exact `model`, `reasoning_effort`, `context_window`, `permission_mode`, `cwd`, and `worktree` parameters in the subagent's prompt. For maximum speed and minimum overhead, you can also call `spawn_agent` / `fanout_agents` / `collaborate` directly via MCP (still visible live in the stacked status line).

## Core Workflow

1. **Discover Backends & Models First**:
   - Call `list_backends` to verify which CLIs (`codex`, `opencode`, `grok`) are installed and authenticated.
   - Call `list_models` (with `query` or `provider` filters) to pick exact model IDs, supported `reasoning_effort` levels (e.g. `xhigh`, `max`), and `context_window` options (e.g. `500000` or `"500k"` for Codex & Grok 4.7).

2. **Single vs. Background Subagents (Safe Under MCP Timeouts)**:
   - Use `run_agent` for a single focused task. Heavy models (`xhigh` / `max`) that run past `wait_timeout_ms` (default `120000` ms) automatically return `still_running: true` instead of hitting a 3-minute MCP RPC timeout—collect them afterwards with `wait_agents` or `get_agent`.
   - Use `spawn_agent` to launch multiple agents in parallel, then call `wait_agents` (`mode: "all"` or `"any"`) and `get_agent` to gather outputs without polling.

3. **Isolate Parallel Writers with `worktree: true`**:
   - Whenever 2+ agents may modify code in parallel, set `worktree: true` (or use `permission_mode: "read_only"` for analyzers/reviewers).
   - Each worktree agent works on a temporary isolated git branch and automatically reports `git_summary` (`status_short`, `diff_stat`). Clean up finished worktrees via `manage_agents` (`action: "cleanup_worktree"`).

4. **Session Continuity & Model Switching**:
   - Reuse an agent's context across follow-up turns with `send_to_agent` (`agent_id`, `prompt`).
   - Set `fork: true` to branch an investigation without altering the original session, and pass `model`, `reasoning_effort`, or `context_window` to switch settings mid-thread.

5. **Rich Multi-Agent Patterns & Compact Coordination**:
   - **`fanout_agents`**: Run heterogeneous `tasks` in parallel or broadcast one `prompt` across multiple `targets` (respects `concurrency` in both sync and `wait: false` queued async modes, and returns `partial_timeout: true` + `pending_agent_ids` if any agent exceeds `wait_timeout_ms`).
   - **`collaborate` (`mode: "pipeline"`)**: Sequential handoffs (`{{prev}}`, `{{input}}`, `{{stages.<name>}}`), e.g. Architect -> Implementer -> Test Engineer.
   - **`collaborate` (`mode: "review_loop"`)**: Iterative Author + Reviewer cycles with automatic session reuse until `VERDICT: APPROVED`.
   - **`collaborate` (`mode: "debate"`)**: Parallel proposals -> peer cross-critique -> optional synthesizer consensus.
   - **`code_review`**: Multi-model read-only diff review (`uncommitted`, `base`, or `commit`).
   - **`manage_agents`**: `list` defaults to `compact: true` to save context tokens; also supports `cancel`, `cancel_all`, `cleanup_worktree`, `remove`, and `prune`.
