import { getWorktreeDiff } from "../core/worktree.mjs";

export function buildToolDefinitions() {
  const backendEnum = ["codex", "opencode", "grok"];
  const permEnum = ["read_only", "workspace_write", "auto_approve", "full_access"];

  const commonAgentProps = {
    backend: {
      type: "string",
      enum: backendEnum,
      description: "Target terminal coding CLI backend: 'codex', 'opencode', or 'grok'.",
    },
    prompt: {
      type: "string",
      description: "Task instructions or prompt for the agent.",
    },
    model: {
      type: "string",
      description: "Exact model ID from list_models (e.g. 'gpt-6.2-sol', 'opencode/claude-opus-5-5', 'grok-4.7').",
    },
    reasoning_effort: {
      type: "string",
      description: "Reasoning depth/effort when supported by the backend/model (e.g. 'low', 'medium', 'high', 'xhigh', 'max').",
    },
    context_window: {
      oneOf: [{ type: "integer" }, { type: "string" }],
      description:
        "Optional context window size in tokens or shorthand (e.g. 500000 or '500k'). Supported by codex (-c model_context_window) and grok (isolated config overlay).",
    },
    role: {
      type: "string",
      description: "Optional role persona for multi-agent coordination (e.g. 'Security Auditor', 'Test Engineer').",
    },
    system_prompt: {
      type: "string",
      description: "Optional system prompt override or role instructions.",
    },
    agent_profile: {
      type: "string",
      description: "Backend-specific agent/profile name (e.g. opencode 'explore'/'plan'/'build', codex profile, grok agent).",
    },
    permission_mode: {
      type: "string",
      enum: permEnum,
      description: "Normalized safety/approval policy. Default 'auto_approve' for full autonomous subagent execution. Use 'read_only' for audits/reviews.",
    },
    cwd: {
      type: "string",
      description: "Working directory for the agent. Defaults to current workspace.",
    },
    worktree: {
      type: "boolean",
      description: "Run inside an isolated temporary git worktree so parallel agents do not collide.",
    },
    files: {
      type: "array",
      items: { type: "string" },
      description: "Optional file/image paths to attach or reference.",
    },
    output_schema: {
      type: "object",
      description: "Optional JSON Schema object for structured output.",
    },
    allowed_tools: {
      type: "array",
      items: { type: "string" },
      description: "Optional tool allowlist (primarily supported by grok).",
    },
    disallowed_tools: {
      type: "array",
      items: { type: "string" },
      description: "Optional tool denylist (primarily supported by grok).",
    },
    max_turns: {
      type: "integer",
      description: "Optional max agentic turns (grok).",
    },
    extra_args: {
      type: "array",
      items: { type: "string" },
      description: "Optional backend-specific CLI flags.",
    },
    timeout_ms: {
      type: "integer",
      description: "Execution timeout in milliseconds (default 600000).",
    },
    wait_timeout_ms: {
      type: "integer",
      description:
        "Max milliseconds to wait inside this MCP tool call before returning still_running=true (default 120000, prevents 3-minute MCP RPC timeouts; set 0 to wait indefinitely).",
    },
    name: {
      type: "string",
      description: "Human-readable name for this agent instance.",
    },
    tags: {
      type: "array",
      items: { type: "string" },
      description: "Optional tags for filtering/organizing agents.",
    },
  };

  return [
    {
      name: "list_backends",
      description:
        "Inspect available terminal coding CLI backends (codex, opencode, grok), their versions, authentication state, default models, and capabilities.",
      inputSchema: {
        type: "object",
        properties: {},
      },
    },
    {
      name: "list_models",
      description:
        "List and search available models across codex, opencode, and grok so you can freely pick any model or reasoning effort.",
      inputSchema: {
        type: "object",
        properties: {
          backend: {
            type: "string",
            enum: ["all", ...backendEnum],
            default: "all",
            description: "Backend to query, or 'all'.",
          },
          query: {
            type: "string",
            description: "Case-insensitive substring filter against model id, name, provider, or description.",
          },
          provider: {
            type: "string",
            description: "Filter by provider prefix (e.g. 'openai', 'opencode', 'opencode-go', 'xai', 'amd').",
          },
          include_hidden: {
            type: "boolean",
            default: false,
            description: "Include hidden/internal models.",
          },
          refresh: {
            type: "boolean",
            default: false,
            description: "Bypass cache and re-query CLI binaries.",
          },
        },
      },
    },
    {
      name: "run_agent",
      description:
        "Run a single turn on codex, opencode, or grok synchronously and return the final output, session_id (for follow-up turns), reasoning summary, and git worktree diff if isolated.",
      inputSchema: {
        type: "object",
        properties: {
          ...commonAgentProps,
          include_events: { type: "boolean", default: false },
          include_turns: { type: "boolean", default: false },
          max_output_chars: { type: "integer" },
        },
        required: ["backend", "prompt"],
      },
    },
    {
      name: "spawn_agent",
      description:
        "Launch a subagent asynchronously in the background (like Antigravity subagents) and return its agent_id immediately. Pair with wait_agents and get_agent.",
      inputSchema: {
        type: "object",
        properties: commonAgentProps,
        required: ["backend", "prompt"],
      },
    },
    {
      name: "send_to_agent",
      description:
        "Continue an existing agent's conversation (or fork it into a new branch/session), optionally switching model or reasoning_effort.",
      inputSchema: {
        type: "object",
        properties: {
          agent_id: {
            type: "string",
            description: "Existing agent_id from run_agent or spawn_agent.",
          },
          backend: {
            type: "string",
            enum: backendEnum,
            description: "Required only when resuming a raw external session_id without agent_id.",
          },
          session_id: {
            type: "string",
            description: "Optional explicit session_id override or external CLI session id.",
          },
          prompt: {
            type: "string",
            description: "Follow-up prompt to send to the agent.",
          },
          fork: {
            type: "boolean",
            default: false,
            description: "Fork the session into a new agent record instead of mutating the original.",
          },
          wait: {
            type: "boolean",
            default: true,
            description: "Wait for turn completion (true) or return immediately (false).",
          },
          model: { type: "string" },
          reasoning_effort: { type: "string" },
          context_window: {
            oneOf: [{ type: "integer" }, { type: "string" }],
            description: "Optional context window override (e.g. 500000 or '500k').",
          },
          permission_mode: { type: "string", enum: permEnum },
          cwd: { type: "string" },
          worktree: { type: "boolean" },
          name: { type: "string" },
          files: { type: "array", items: { type: "string" } },
          output_schema: { type: "object" },
          timeout_ms: { type: "integer" },
          wait_timeout_ms: { type: "integer", default: 120000 },
          include_events: { type: "boolean", default: false },
          include_turns: { type: "boolean", default: false },
        },
        required: ["prompt"],
      },
    },
    {
      name: "wait_agents",
      description:
        "Wait for one ('any') or all ('all') background agents to finish without polling.",
      inputSchema: {
        type: "object",
        properties: {
          agent_ids: {
            type: "array",
            items: { type: "string" },
            description: "List of agent_ids to wait on.",
          },
          mode: {
            type: "string",
            enum: ["all", "any"],
            default: "all",
          },
          timeout_ms: {
            type: "integer",
            default: 120000,
          },
          compact: {
            type: "boolean",
            default: false,
            description: "Return compact summaries without full output_text (use get_agent for full text).",
          },
          include_events: { type: "boolean", default: false },
        },
        required: ["agent_ids"],
      },
    },
    {
      name: "get_agent",
      description:
        "Inspect an agent's current status, output_text, session_id, recent activity events, turn history, and git worktree diff.",
      inputSchema: {
        type: "object",
        properties: {
          agent_id: { type: "string" },
          include_events: { type: "boolean", default: true },
          include_turns: { type: "boolean", default: true },
          include_diff_patch: { type: "boolean", default: false },
          max_output_chars: { type: "integer" },
        },
        required: ["agent_id"],
      },
    },
    {
      name: "manage_agents",
      description:
        "List stored/running agents, cancel one or all running/queued agents, clean up a git worktree, remove an entry, or prune finished entries.",
      inputSchema: {
        type: "object",
        properties: {
          action: {
            type: "string",
            enum: ["list", "cancel", "cancel_all", "cleanup_worktree", "remove", "prune"],
          },
          agent_id: { type: "string" },
          status: { type: "string" },
          backend: { type: "string", enum: backendEnum },
          tag: { type: "string" },
          limit: { type: "integer", default: 30 },
          compact: { type: "boolean", default: true },
          delete_branch: { type: "boolean", default: false },
          reason: { type: "string" },
        },
        required: ["action"],
      },
    },
    {
      name: "fanout_agents",
      description:
        "Run multiple subagents in parallel with bounded concurrency—either heterogeneous `tasks` or a single `prompt` broadcast to multiple backend/model `targets`.",
      inputSchema: {
        type: "object",
        properties: {
          tasks: {
            type: "array",
            description: "List of independent agent task objects (each with backend, prompt, model, role, etc.).",
            items: { type: "object" },
          },
          prompt: {
            type: "string",
            description: "Shared prompt when broadcasting to `targets`.",
          },
          targets: {
            type: "array",
            description: "List of { backend, model, reasoning_effort, role, ... } targets to receive `prompt`.",
            items: { type: "object" },
          },
          cwd: { type: "string" },
          permission_mode: { type: "string", enum: permEnum },
          context_window: {
            oneOf: [{ type: "integer" }, { type: "string" }],
            description: "Optional default context_window for targets/tasks (e.g. 500000 or '500k').",
          },
          worktree: { type: "boolean" },
          concurrency: { type: "integer", default: 4 },
          wait: { type: "boolean", default: true },
          compact: { type: "boolean", default: false },
          fail_fast: { type: "boolean", default: false },
          timeout_ms: { type: "integer" },
          wait_timeout_ms: { type: "integer", default: 120000 },
        },
      },
    },
    {
      name: "collaborate",
      description:
        "Orchestrate multi-agent collaboration across CLIs and models using 'pipeline' (sequential handoffs), 'review_loop' (iterative author-reviewer cycles with session resume), or 'debate' (parallel proposals -> cross-critique -> optional synthesis).",
      inputSchema: {
        type: "object",
        properties: {
          mode: {
            type: "string",
            enum: ["pipeline", "review_loop", "debate"],
          },
          cwd: { type: "string" },
          context_window: {
            oneOf: [{ type: "integer" }, { type: "string" }],
            description: "Optional default context_window for participating stages/agents.",
          },
          timeout_ms: { type: "integer" },
          // pipeline
          input: { type: "string", description: "Initial input ({{input}} / {{prev}}) for pipeline mode." },
          stages: {
            type: "array",
            description: "Ordered stages for pipeline mode.",
            items: { type: "object" },
          },
          continue_on_error: { type: "boolean", default: false },
          // review_loop
          task: { type: "string", description: "Task description for review_loop mode." },
          criteria: { type: "string", description: "Acceptance criteria for reviewer." },
          author: { type: "object", description: "Author agent spec { backend, model, worktree, ... }." },
          reviewer: { type: "object", description: "Reviewer agent spec { backend, model, ... }." },
          max_rounds: { type: "integer", default: 2 },
          // debate
          topic: { type: "string", description: "Topic or architecture question for debate mode." },
          participants: {
            type: "array",
            description: "Panelists [{ name, backend, model, reasoning_effort, role }].",
            items: { type: "object" },
          },
          rounds: { type: "integer", default: 2 },
          synthesizer: {
            type: "object",
            description: "Optional final synthesizer agent spec { backend, model, role }.",
          },
          concurrency: { type: "integer", default: 4 },
        },
        required: ["mode"],
      },
    },
    {
      name: "code_review",
      description:
        "Run a strict read-only single- or multi-model code review on uncommitted changes, a branch diff, or a commit.",
      inputSchema: {
        type: "object",
        properties: {
          cwd: { type: "string" },
          scope: {
            type: "string",
            enum: ["uncommitted", "base", "commit"],
            default: "uncommitted",
          },
          base_branch: { type: "string" },
          commit_sha: { type: "string" },
          title: { type: "string" },
          instructions: { type: "string" },
          backend: { type: "string", enum: backendEnum, default: "codex" },
          model: { type: "string" },
          reasoning_effort: { type: "string" },
          context_window: {
            oneOf: [{ type: "integer" }, { type: "string" }],
            description: "Optional context window size (e.g. 500000 or '500k').",
          },
          focus: { type: "string" },
          native_review: { type: "boolean", default: true },
          include_diff_preview: { type: "boolean", default: true },
          max_diff_chars: { type: "integer", default: 16000 },
          reviewers: {
            type: "array",
            description: "Optional panel of reviewers [{ backend, model, role, focus, reasoning_effort, context_window }] to run in parallel.",
            items: { type: "object" },
          },
          concurrency: { type: "integer", default: 4 },
          timeout_ms: { type: "integer" },
          wait_timeout_ms: { type: "integer", default: 120000 },
        },
      },
    },
  ];
}

export function createToolDispatcher({ registry, store, runner, orchestrator, config }) {
  return async function dispatchTool(name, args = {}) {
    switch (name) {
      case "list_backends": {
        const backends = await registry.listBackends(config);
        return {
          backends,
          running_agents: store.runningCount,
          queued_agents: store.queuedCount,
          stored_agents: store.totalCount,
        };
      }

      case "list_models": {
        return registry.listModels(config, {
          backend: args.backend || "all",
          query: args.query,
          provider: args.provider,
          includeHidden: Boolean(args.include_hidden),
          refresh: Boolean(args.refresh),
        });
      }

      case "run_agent": {
        return runner.runAgent(args);
      }

      case "spawn_agent": {
        return runner.spawnAgent(args);
      }

      case "send_to_agent": {
        return runner.sendToAgent(args);
      }

      case "wait_agents": {
        const res = await store.waitForMany(args.agent_ids || [], {
          mode: args.mode || "all",
          timeout_ms: args.timeout_ms ?? config.defaultWaitTimeoutMs ?? 120000,
        });
        const compact = Boolean(args.compact);
        return {
          timed_out: res.timed_out,
          completed: res.completed.map((r) =>
            store.summarize(r, {
              maxOutputChars: config.maxResponseChars,
              includeEvents: Boolean(args.include_events),
              compact,
            })
          ),
          pending: res.pending.map((r) =>
            store.summarize(r, { compact: true })
          ),
        };
      }

      case "get_agent": {
        const rec = store.get(args.agent_id);
        if (!rec) {
          throw new Error(`Agent not found: ${args.agent_id}`);
        }
        const summary = store.summarize(rec, {
          maxOutputChars: args.max_output_chars || config.maxResponseChars,
          includeEvents: args.include_events !== false,
          includeTurns: args.include_turns !== false,
        });
        if (args.include_diff_patch && rec.worktree?.path) {
          summary.git_diff = await getWorktreeDiff(rec.worktree.path, {
            includePatch: true,
          });
        }
        return summary;
      }

      case "manage_agents": {
        const action = String(args.action || "");
        if (action === "list") {
          const items = store.list({
            status: args.status,
            backend: args.backend,
            tag: args.tag,
            limit: args.limit ?? 30,
          });
          const compact = args.compact !== false;
          return {
            total: items.length,
            agents: items.map((r) =>
              store.summarize(r, {
                maxOutputChars: 1500,
                includeEvents: false,
                compact,
              })
            ),
          };
        }
        if (action === "cancel") {
          return runner.cancelAgent(args.agent_id, args.reason);
        }
        if (action === "cancel_all") {
          return runner.cancelAll(args.reason);
        }
        if (action === "cleanup_worktree") {
          return runner.cleanupWorktreeForAgent(args.agent_id, {
            deleteBranch: Boolean(args.delete_branch),
          });
        }
        if (action === "remove") {
          const rec = store.get(args.agent_id);
          if (!rec) throw new Error(`Agent not found: ${args.agent_id}`);
          if (rec.status === "running" || rec.status === "queued") {
            throw new Error(`Cannot remove active agent ${args.agent_id}; cancel it first.`);
          }
          if (rec.worktree?.path) {
            await runner.cleanupWorktreeForAgent(args.agent_id, {
              deleteBranch: Boolean(args.delete_branch),
            });
          }
          const ok = store.remove(args.agent_id);
          return { agent_id: args.agent_id, removed: ok };
        }
        if (action === "prune") {
          const removed = store.prune();
          return { pruned_count: removed };
        }
        throw new Error(`Unknown manage_agents action: ${action}`);
      }

      case "fanout_agents": {
        return orchestrator.fanoutAgents(args);
      }

      case "collaborate": {
        return orchestrator.collaborate(args);
      }

      case "code_review": {
        return orchestrator.codeReview(args);
      }

      default:
        throw new Error(`Unknown tool: ${name}`);
    }
  };
}
