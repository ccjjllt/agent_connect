import fs from "node:fs";
import { getWorktreeDiff } from "../core/worktree.mjs";
import { resolveTimeoutMs } from "../utils/exec.mjs";
import { truncateText } from "../utils/text.mjs";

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
    transport: {
      type: "string",
      enum: ["auto", "live", "cli"],
      default: "auto",
      description:
        "Session transport: 'auto' (default: persistent bidirectional live RPC when supported, CLI fallback for incompatible flags), 'live', or 'cli'.",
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
      description:
        "Optional hard execution timeout in milliseconds. Default 0 (unlimited — agent runs freely until completion like Antigravity subagents). Only set > 0 when you explicitly want to force-stop a run.",
    },
    wait_timeout_ms: {
      type: "integer",
      description:
        "Max milliseconds to wait inside this single MCP tool call before returning still_running=true (default 120000 to stay safely under MCP RPC deadlines; does NOT stop or interrupt the running agent; set 0 to wait indefinitely).",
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
            description: "Follow-up prompt (or answer when agent status is 'awaiting_input') to send to the agent.",
          },
          delivery: {
            type: "string",
            enum: ["auto", "steer", "queue", "interrupt"],
            default: "auto",
            description:
              "How to deliver a message if the agent is currently running: 'auto' (native mid-turn steer when supported, else queue), 'steer' (inject into active turn), 'queue' (run immediately after current turn), or 'interrupt' (cancel active turn preserving session and run new prompt).",
          },
          answers: {
            type: "object",
            description:
              "Optional structured answers map when replying to status='awaiting_input' (otherwise `prompt` is used automatically).",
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
          agent_profile: { type: "string" },
          permission_mode: { type: "string", enum: permEnum },
          transport: commonAgentProps.transport,
          cwd: { type: "string" },
          worktree: { type: "boolean" },
          name: { type: "string" },
          role: commonAgentProps.role,
          system_prompt: commonAgentProps.system_prompt,
          files: { type: "array", items: { type: "string" } },
          output_schema: { type: "object" },
          allowed_tools: commonAgentProps.allowed_tools,
          disallowed_tools: commonAgentProps.disallowed_tools,
          max_turns: commonAgentProps.max_turns,
          extra_args: commonAgentProps.extra_args,
          timeout_ms: commonAgentProps.timeout_ms,
          wait_timeout_ms: {
            ...commonAgentProps.wait_timeout_ms,
            default: 120000,
          },
          max_output_chars: { type: "integer" },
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
            description:
              "Max milliseconds to wait in this single wait_agents call before returning pending_agent_ids (default 120000; does NOT stop or interrupt running agents; set 0 to wait indefinitely).",
          },
          wait_timeout_ms: {
            type: "integer",
            description:
              "Optional alias for timeout_ms: max milliseconds to wait in this single wait_agents call before returning pending_agent_ids (does NOT stop or interrupt running agents; set 0 to wait indefinitely).",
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
        "List stored/running agents, interrupt an active turn without destroying the live session, close a warm live session, cancel one or all active agents, clean up a git worktree, remove an entry, or prune finished entries.",
      inputSchema: {
        type: "object",
        properties: {
          action: {
            type: "string",
            enum: [
              "list",
              "interrupt",
              "close_session",
              "cancel",
              "cancel_all",
              "cleanup_worktree",
              "remove",
              "prune",
            ],
          },
          agent_id: { type: "string" },
          status: { type: "string" },
          backend: { type: "string", enum: backendEnum },
          tag: { type: "string" },
          limit: { type: "integer", default: 30 },
          compact: { type: "boolean", default: true },
          delete_branch: { type: "boolean", default: false },
          max_age_ms: {
            type: "integer",
            description: "Minimum age in ms when action='prune' (default 0 prunes all finished agents).",
          },
          statuses: {
            type: "array",
            items: { type: "string" },
            description: "Statuses to remove when action='prune'.",
          },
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
          transport: commonAgentProps.transport,
          context_window: {
            oneOf: [{ type: "integer" }, { type: "string" }],
            description: "Optional default context_window for targets/tasks (e.g. 500000 or '500k').",
          },
          worktree: { type: "boolean" },
          concurrency: { type: "integer", default: 4 },
          wait: { type: "boolean", default: true },
          compact: { type: "boolean", default: false },
          fail_fast: { type: "boolean", default: false },
          timeout_ms: commonAgentProps.timeout_ms,
          wait_timeout_ms: {
            ...commonAgentProps.wait_timeout_ms,
            default: 120000,
          },
        },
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
          role: { type: "string" },
          output_schema: { type: "object" },
          native_review: { type: "boolean", default: true },
          transport: commonAgentProps.transport,
          include_diff_preview: { type: "boolean", default: true },
          max_diff_chars: { type: "integer", default: 16000 },
          reviewers: {
            type: "array",
            description: "Optional panel of reviewers [{ backend, model, role, focus, reasoning_effort, context_window }] to run in parallel.",
            items: { type: "object" },
          },
          concurrency: { type: "integer", default: 4 },
          timeout_ms: commonAgentProps.timeout_ms,
          wait_timeout_ms: {
            ...commonAgentProps.wait_timeout_ms,
            default: 120000,
          },
        },
      },
    },
  ];
}

export function createToolDispatcher({ registry, store, runner, orchestrator, config }) {
  return async function dispatchTool(name, args = {}, ctx = {}) {
    switch (name) {
      case "list_backends": {
        const backends = await registry.listBackends(config);
        return {
          backends,
          running_agents: store.runningCount,
          queued_agents: store.queuedCount,
          awaiting_input_agents: store.awaitingInputCount,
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
        return runner.runAgent({ ...args, signal: ctx?.signal });
      }

      case "spawn_agent": {
        return runner.spawnAgent(args);
      }

      case "send_to_agent": {
        return runner.sendToAgent({ ...args, signal: ctx?.signal });
      }

      case "wait_agents": {
        const waitMs = resolveTimeoutMs(
          args.wait_timeout_ms ?? args.timeout_ms,
          resolveTimeoutMs(config.defaultWaitTimeoutMs, 120000)
        );
        const res = await store.waitForMany(args.agent_ids || [], {
          mode: args.mode || "all",
          timeout_ms: waitMs,
          signal: ctx?.signal,
        });
        const compact = Boolean(args.compact);
        const pendingIds = res.pending.map((r) => r.agent_id);
        const awaitingIds = res.completed
          .filter((r) => r.status === "awaiting_input")
          .map((r) => r.agent_id);
        const out = {
          timed_out: res.timed_out,
          wait_timed_out: res.timed_out,
          still_running: pendingIds.length > 0,
          pending_agent_ids: pendingIds,
          awaiting_input_agent_ids: awaitingIds,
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
        if (awaitingIds.length > 0) {
          out.hint =
            "Agent(s) paused with status='awaiting_input'. Relay pending_input question(s) to the parent/user and call send_to_agent with their answer to resume the active turn.";
        } else if (res.timed_out && pendingIds.length > 0) {
          out.hint =
            "Wait window elapsed while agent(s) are still actively running uninterrupted in the background (NOT an agent timeout or failure). Call wait_agents again with pending_agent_ids to continue waiting until completion.";
        }
        return out;
      }

      case "get_agent": {
        const rec = store.get(args.agent_id);
        if (!rec) {
          throw new Error(`Agent not found: ${args.agent_id}`);
        }
        const maxOut = resolveTimeoutMs(args.max_output_chars, config.maxResponseChars);
        const summary = store.summarize(rec, {
          maxOutputChars: maxOut,
          includeEvents: args.include_events !== false,
          includeTurns: args.include_turns !== false,
        });
        const isActive =
          rec.status === "running" ||
          rec.status === "queued" ||
          rec.status === "awaiting_input";
        if (
          !isActive &&
          rec.artifact_path &&
          fs.existsSync(rec.artifact_path) &&
          (!maxOut || maxOut > (rec.output_text || "").length)
        ) {
          try {
            const artifactText = fs.readFileSync(rec.artifact_path, "utf8");
            if (artifactText.length > (rec.output_text || "").length) {
              summary.output_text = truncateText(artifactText, maxOut);
            }
          } catch {
            // ignore unreadable artifact
          }
        }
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
        if (action === "interrupt") {
          if (!args.agent_id) throw new Error("manage_agents action 'interrupt' requires agent_id");
          return runner.interruptAgent(args.agent_id, args.reason);
        }
        if (action === "close_session") {
          if (!args.agent_id) {
            throw new Error("manage_agents action 'close_session' requires agent_id");
          }
          return runner.closeSession(args.agent_id, args.reason);
        }
        if (action === "cancel") {
          if (!args.agent_id) throw new Error("manage_agents action 'cancel' requires agent_id");
          return runner.cancelAgent(args.agent_id, args.reason);
        }
        if (action === "cancel_all") {
          return runner.cancelAll(args.reason);
        }
        if (action === "cleanup_worktree") {
          if (!args.agent_id) {
            throw new Error("manage_agents action 'cleanup_worktree' requires agent_id");
          }
          return runner.cleanupWorktreeForAgent(args.agent_id, {
            deleteBranch: Boolean(args.delete_branch),
          });
        }
        if (action === "remove") {
          if (!args.agent_id) throw new Error("manage_agents action 'remove' requires agent_id");
          const rec = store.get(args.agent_id);
          if (!rec) throw new Error(`Agent not found: ${args.agent_id}`);
          if (
            rec.status === "running" ||
            rec.status === "queued" ||
            rec.status === "awaiting_input"
          ) {
            throw new Error(`Cannot remove active agent ${args.agent_id}; cancel or interrupt it first.`);
          }
          await runner.closeSession(args.agent_id, "Removed agent").catch(() => {});
          if (rec.worktree?.path) {
            await runner.cleanupWorktreeForAgent(args.agent_id, {
              deleteBranch: Boolean(args.delete_branch),
            });
          }
          const ok = store.remove(args.agent_id);
          return { agent_id: args.agent_id, removed: ok };
        }
        if (action === "prune") {
          const pruneOpts = {};
          if (args.max_age_ms !== undefined && args.max_age_ms !== null) {
            pruneOpts.maxAgeMs = Number(args.max_age_ms);
          }
          if (Array.isArray(args.statuses) && args.statuses.length > 0) {
            pruneOpts.statuses = args.statuses;
          }
          const removed = store.prune(pruneOpts);
          return { pruned_count: removed };
        }
        throw new Error(`Unknown manage_agents action: ${action}`);
      }

      case "fanout_agents": {
        return orchestrator.fanoutAgents({ ...args, signal: ctx?.signal });
      }

      case "code_review": {
        return orchestrator.codeReview({ ...args, signal: ctx?.signal });
      }

      default:
        throw new Error(`Unknown tool: ${name}`);
    }
  };
}
