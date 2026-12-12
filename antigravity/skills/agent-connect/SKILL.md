---
name: agent-connect
description: >-
  Orchestrate codex-cli, opencode, and grok-cli as multi-agent subagents through the
  agent-connect MCP server with free model selection, session continuity, git worktree
  isolation, parallel fanout, pipelines, review loops, debates, and code reviews.
---

# Agent Connect Multi-Agent Orchestration Guide

Use the `agent-connect` MCP tools whenever delegating tasks to external terminal coding agents (`codex`, `opencode`, `grok`), comparing models across providers, or running multi-agent engineering workflows.

## Core Workflow

1. **Discover Backends & Models First**:
   - Call `list_backends` to verify which CLIs (`codex`, `opencode`, `grok`) are installed and authenticated.
   - Call `list_models` (with `query` or `provider` filters) to pick exact model IDs and supported `reasoning_effort` levels instead of guessing.

2. **Single vs. Background Subagents (like `invoke_subagent`)**:
   - Use `run_agent` for a single focused task where you want the result immediately.
   - Use `spawn_agent` to launch multiple agents in parallel, then call `wait_agents` (`mode: "all"` or `"any"`) and `get_agent` to gather outputs without polling.

3. **Isolate Parallel Writers with `worktree: true`**:
   - Whenever 2+ agents may modify code in parallel, set `worktree: true` (or use `permission_mode: "read_only"` for analyzers/reviewers).
   - Each worktree agent works on a temporary isolated git branch and automatically reports `git_summary` (`status_short`, `diff_stat`). Clean up finished worktrees via `manage_agents` (`action: "cleanup_worktree"`).

4. **Session Continuity & Model Switching**:
   - Reuse an agent's context across follow-up turns with `send_to_agent` (`agent_id`, `prompt`).
   - Set `fork: true` to branch an investigation without altering the original session, and pass `model` or `reasoning_effort` to switch models mid-thread.

5. **Rich Multi-Agent Patterns**:
   - **`fanout_agents`**: Run heterogeneous `tasks` in parallel or broadcast one `prompt` across multiple `targets` (e.g., Codex vs OpenCode vs Grok).
   - **`collaborate` (`mode: "pipeline"`)**: Sequential handoffs (`{{prev}}`, `{{input}}`, `{{stages.<name>}}`), e.g. Architect -> Implementer -> Test Engineer.
   - **`collaborate` (`mode: "review_loop"`)**: Iterative Author + Reviewer cycles with automatic session reuse until `VERDICT: APPROVED`.
   - **`collaborate` (`mode: "debate"`)**: Parallel proposals -> peer cross-critique -> optional synthesizer consensus.
   - **`code_review`**: Multi-model read-only diff review (`uncommitted`, `base`, or `commit`).
