---
name: agent-connect
description: >-
  Orchestrate codex-cli, opencode, and grok-cli as Antigravity-style multi-agent subagents
  through the agent-connect MCP server with free model selection, context window sizing
  (e.g. 500k), session continuity, git worktree isolation, parallel fanout, and code reviews.
---

# Agent Connect Multi-Agent Orchestration Guide

Use the `agent-connect` MCP tools whenever delegating tasks to external terminal agents (`codex`, `opencode`, `grok`), running multiple models in parallel, or collaborating naturally across agents like Antigravity's built-in subagents—without rigid presets or domain limits.

## Live Status Display Below Antigravity Dialog Box

Agent Connect integrates with Antigravity CLI in **two complementary ways**:

1. **Per-Session Stacked Live Status Line (`stack_with_default: true`)**:
   - Each bridge process writes its own session-scoped snapshot (`~/.agent-connect/live/<ownerPid>.json`), so parallel Antigravity sessions stay cleanly isolated.
   - `bin/statusline.mjs` automatically renders running, queued, and recently finished calls (backend, model, reasoning effort, context window, elapsed time, worktree badge, and live tool/command event) directly beneath your active session's prompt box.
2. **Native Antigravity Subagent Cards (`invoke_subagent`)**:
   - Launch `codex-agent`, `opencode-agent`, or `grok-agent` via `invoke_subagent` whenever you want native Active Tasks cards and `/agents` inspector entries alongside the status line.

## Natural Antigravity-Style Workflow

1. **Discover Backends & Models First**:
   - Call `list_backends` to check CLI readiness and `list_models` (with `query` / `provider`) to choose exact model IDs, `reasoning_effort` (`xhigh`, `max`), and `context_window` (`500k`).
2. **Full-Autonomy Subagents (`auto_approve`, Unlimited Execution, & `wait_timeout_ms`)**:
   - Default `permission_mode` is `auto_approve` (matching Antigravity subagents without blocking on TTY prompts). Use `permission_mode: "read_only"` for audits/reviews (enforces kernel read-only sandboxing on `codex` and `grok` without interactive plan-mode approval stalls).
   - **No execution timeout cap by default (`defaultTimeoutMs: 0`)**: Subagents run freely until natural completion without cutting off deep reasoning (`ultra`, `persistent`, `xhigh`, `max`). Do NOT pass `timeout_ms` unless you explicitly want to kill a run after a deadline.
   - Calls exceeding `wait_timeout_ms` (default `120000` ms) return `still_running: true` safely under MCP's 3-minute RPC limit without interrupting the background process; continue calling `wait_agents` whenever `still_running: true` / `pending_agent_ids` is non-empty (`wait_timed_out: true` only indicates the wait slice elapsed, never a failure) until completion.
   - Full untruncated outputs are saved to `artifact_path` (`~/.agent-connect/artifacts/<agent_id>.md`).
3. **Parallel Work, Cross-Checking & Follow-Ups**:
   - Use `run_agent` for a single focused delegation, `spawn_agent` + `wait_agents` for flexible parallel subagents, or `fanout_agents` to broadcast prompts or run batches across models with bounded concurrency.
   - Use `send_to_agent` to follow up, feed peer outputs/artifacts for cross-checking, switch models mid-thread, or set `fork: true` to branch an alternative path.
   - Set `worktree: true` whenever parallel agents write files, inspect changes with `get_agent` or `code_review`, and clean up via `manage_agents`.
