use crate::backends::BackendRegistry;
use crate::config::BridgeConfig;
use crate::core::orchestrator::{CodeReviewRequest, FanoutRequest, Orchestrator};
use crate::core::runner::AgentRunner;
use crate::core::store::{is_active_process_status, AgentStore, SummarizeOptions};
use crate::core::types::AgentRunRequest;
use crate::core::worktree::get_worktree_diff;
use crate::utils::text::{resolve_timeout_ms, truncate_text};
use serde_json::{json, Value};
use std::fs;
use std::path::Path;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use tokio::sync::Notify;

pub fn build_tool_definitions() -> Vec<Value> {
    let backend_enum = json!(["codex", "opencode", "grok"]);
    let perm_enum = json!(["read_only", "workspace_write", "auto_approve", "full_access"]);

    let common_props = json!({
        "backend": {
            "type": "string",
            "enum": backend_enum,
            "description": "Target terminal coding CLI backend: 'codex', 'opencode', or 'grok'."
        },
        "prompt": {
            "type": "string",
            "description": "Task instructions or prompt for the agent."
        },
        "model": {
            "type": "string",
            "description": "Exact model ID from list_models (e.g. 'gpt-6.2-sol', 'opencode/claude-opus-5-5', 'grok-4.7')."
        },
        "reasoning_effort": {
            "type": "string",
            "description": "Reasoning depth/effort when supported by the backend/model (e.g. 'low', 'medium', 'high', 'xhigh', 'max')."
        },
        "context_window": {
            "oneOf": [{ "type": "integer" }, { "type": "string" }],
            "description": "Optional context window size in tokens or shorthand (e.g. 500000 or '500k'). Supported by codex (-c model_context_window) and grok (isolated config overlay)."
        },
        "role": {
            "type": "string",
            "description": "Optional role persona for multi-agent coordination (e.g. 'Security Auditor', 'Test Engineer')."
        },
        "system_prompt": {
            "type": "string",
            "description": "Optional system prompt override or role instructions."
        },
        "agent_profile": {
            "type": "string",
            "description": "Backend-specific agent/profile name (e.g. opencode 'explore'/'plan'/'build', codex profile, grok agent)."
        },
        "permission_mode": {
            "type": "string",
            "enum": perm_enum,
            "description": "Normalized safety/approval policy. Default 'auto_approve' for full autonomous subagent execution. Use 'read_only' for audits/reviews."
        },
        "transport": {
            "type": "string",
            "enum": ["auto", "live", "cli"],
            "default": "auto",
            "description": "Session transport: 'auto' (default: shared multiplexed persistent live RPC daemon when supported, CLI fallback for incompatible flags), 'live', or 'cli'."
        },
        "cwd": {
            "type": "string",
            "description": "Working directory for the agent. Defaults to current workspace."
        },
        "worktree": {
            "type": "boolean",
            "description": "Run inside an isolated temporary git worktree so parallel agents do not collide."
        },
        "files": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Optional file/image paths to attach or reference."
        },
        "output_schema": {
            "type": "object",
            "description": "Optional JSON Schema object for structured output."
        },
        "allowed_tools": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Optional tool allowlist (primarily supported by grok)."
        },
        "disallowed_tools": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Optional tool denylist (primarily supported by grok)."
        },
        "max_turns": {
            "type": "integer",
            "description": "Optional max agentic turns (grok)."
        },
        "extra_args": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Optional backend-specific CLI flags."
        },
        "timeout_ms": {
            "type": "integer",
            "description": "Optional hard execution timeout in milliseconds. Default 0 (unlimited — agent runs freely until completion like Antigravity subagents). Only set > 0 when you explicitly want to force-stop a run."
        },
        "wait_timeout_ms": {
            "type": "integer",
            "description": "Max milliseconds to wait inside this single MCP tool call before returning still_running=true (default 120000 to stay safely under MCP RPC deadlines; does NOT stop or interrupt the running agent; set 0 to wait indefinitely)."
        },
        "name": {
            "type": "string",
            "description": "Human-readable name for this agent instance."
        },
        "tags": {
            "type": "array",
            "items": { "type": "string" },
            "description": "Optional tags for filtering/organizing agents."
        }
    });

    let mut run_props = common_props.as_object().cloned().unwrap();
    run_props.insert("include_events".into(), json!({ "type": "boolean", "default": false }));
    run_props.insert("include_turns".into(), json!({ "type": "boolean", "default": false }));
    run_props.insert("max_output_chars".into(), json!({ "type": "integer" }));

    vec![
        json!({
            "name": "list_backends",
            "description": "Inspect available terminal coding CLI backends (codex, opencode, grok), their versions, authentication state, default models, capabilities, and multiplexed daemon counts.",
            "inputSchema": {
                "type": "object",
                "properties": {}
            }
        }),
        json!({
            "name": "list_models",
            "description": "List and search available models across codex, opencode, and grok so you can freely pick any model or reasoning effort.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "backend": {
                        "type": "string",
                        "enum": ["all", "codex", "opencode", "grok"],
                        "default": "all",
                        "description": "Backend to query, or 'all'."
                    },
                    "query": {
                        "type": "string",
                        "description": "Case-insensitive substring filter against model id, name, provider, or description."
                    },
                    "provider": {
                        "type": "string",
                        "description": "Filter by provider prefix (e.g. 'openai', 'opencode', 'opencode-go', 'xai', 'amd')."
                    },
                    "include_hidden": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include hidden/internal models."
                    },
                    "refresh": {
                        "type": "boolean",
                        "default": false,
                        "description": "Bypass cache and re-query CLI binaries."
                    }
                }
            }
        }),
        json!({
            "name": "run_agent",
            "description": "Run a single turn on codex, opencode, or grok synchronously and return the final output, session_id (for follow-up turns), reasoning summary, and git worktree diff if isolated.",
            "inputSchema": {
                "type": "object",
                "properties": Value::Object(run_props),
                "required": ["backend", "prompt"]
            }
        }),
        json!({
            "name": "spawn_agent",
            "description": "Launch a subagent asynchronously in the background (like Antigravity subagents) and return its agent_id immediately. Pair with wait_agents / `agent-connect wait` and get_agent.",
            "inputSchema": {
                "type": "object",
                "properties": common_props,
                "required": ["backend", "prompt"]
            }
        }),
        json!({
            "name": "send_to_agent",
            "description": "Continue an existing agent's conversation (or fork it into a new branch/session), steer mid-turn, answer pending input, interrupt, or switch model/reasoning_effort.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": {
                        "type": "string",
                        "description": "Existing agent_id from run_agent or spawn_agent."
                    },
                    "backend": {
                        "type": "string",
                        "enum": backend_enum,
                        "description": "Required only when resuming a raw external session_id without agent_id."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional explicit session_id override or external CLI session id."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Follow-up prompt (or answer when agent status is 'awaiting_input') to send to the agent."
                    },
                    "delivery": {
                        "type": "string",
                        "enum": ["auto", "steer", "queue", "interrupt"],
                        "default": "auto",
                        "description": "How to deliver a message if the agent is currently running: 'auto' (native mid-turn steer when supported, else queue), 'steer' (inject into active turn), 'queue' (run immediately after current turn), or 'interrupt' (cancel active turn preserving session and run new prompt)."
                    },
                    "answers": {
                        "type": "object",
                        "description": "Optional structured answers map when replying to status='awaiting_input' (otherwise `prompt` is used automatically)."
                    },
                    "fork": {
                        "type": "boolean",
                        "default": false,
                        "description": "Fork the session into a new agent record instead of mutating the original."
                    },
                    "wait": {
                        "type": "boolean",
                        "default": true,
                        "description": "Wait for turn completion (true) or return immediately (false)."
                    },
                    "model": { "type": "string" },
                    "reasoning_effort": { "type": "string" },
                    "context_window": {
                        "oneOf": [{ "type": "integer" }, { "type": "string" }],
                        "description": "Optional context window override (e.g. 500000 or '500k')."
                    },
                    "agent_profile": { "type": "string" },
                    "permission_mode": { "type": "string", "enum": perm_enum },
                    "transport": common_props["transport"],
                    "cwd": { "type": "string" },
                    "worktree": { "type": "boolean" },
                    "name": { "type": "string" },
                    "role": common_props["role"],
                    "system_prompt": common_props["system_prompt"],
                    "files": { "type": "array", "items": { "type": "string" } },
                    "output_schema": { "type": "object" },
                    "allowed_tools": common_props["allowed_tools"],
                    "disallowed_tools": common_props["disallowed_tools"],
                    "max_turns": common_props["max_turns"],
                    "extra_args": common_props["extra_args"],
                    "timeout_ms": common_props["timeout_ms"],
                    "wait_timeout_ms": {
                        "type": "integer",
                        "default": 120000,
                        "description": common_props["wait_timeout_ms"]["description"]
                    },
                    "max_output_chars": { "type": "integer" },
                    "include_events": { "type": "boolean", "default": false },
                    "include_turns": { "type": "boolean", "default": false }
                },
                "required": ["prompt"]
            }
        }),
        json!({
            "name": "wait_agents",
            "description": "Wait for one ('any') or all ('all') background agents to finish without polling.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "List of agent_ids to wait on."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["all", "any"],
                        "default": "all"
                    },
                    "timeout_ms": {
                        "type": "integer",
                        "default": 120000,
                        "description": "Max milliseconds to wait in this single wait_agents call before returning pending_agent_ids (default 120000; does NOT stop or interrupt running agents; set 0 to wait indefinitely)."
                    },
                    "wait_timeout_ms": {
                        "type": "integer",
                        "description": "Optional alias for timeout_ms: max milliseconds to wait in this single wait_agents call before returning pending_agent_ids (does NOT stop or interrupt running agents; set 0 to wait indefinitely)."
                    },
                    "compact": {
                        "type": "boolean",
                        "default": false,
                        "description": "Return compact summaries without full output_text (use get_agent for full text)."
                    },
                    "include_events": { "type": "boolean", "default": false }
                },
                "required": ["agent_ids"]
            }
        }),
        json!({
            "name": "get_agent",
            "description": "Inspect an agent's current status, output_text, session_id, recent activity events, turn history, and git worktree diff.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent_id": { "type": "string" },
                    "include_events": { "type": "boolean", "default": true },
                    "include_turns": { "type": "boolean", "default": true },
                    "include_diff_patch": { "type": "boolean", "default": false },
                    "max_output_chars": { "type": "integer" }
                },
                "required": ["agent_id"]
            }
        }),
        json!({
            "name": "manage_agents",
            "description": "List stored/running agents, interrupt an active turn without destroying the live session, close a warm live session, cancel one or all active agents, clean up a git worktree, remove an entry, or prune finished entries.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "action": {
                        "type": "string",
                        "enum": ["list", "interrupt", "close_session", "cancel", "cancel_all", "cleanup_worktree", "remove", "prune"]
                    },
                    "agent_id": { "type": "string" },
                    "status": { "type": "string" },
                    "backend": { "type": "string", "enum": backend_enum },
                    "tag": { "type": "string" },
                    "limit": { "type": "integer", "default": 30 },
                    "compact": { "type": "boolean", "default": true },
                    "delete_branch": { "type": "boolean", "default": false },
                    "max_age_ms": {
                        "type": "integer",
                        "description": "Minimum age in ms when action='prune' (default 0 prunes all finished agents)."
                    },
                    "statuses": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Statuses to remove when action='prune'."
                    },
                    "reason": { "type": "string" }
                },
                "required": ["action"]
            }
        }),
        json!({
            "name": "fanout_agents",
            "description": "Run multiple subagents in parallel with bounded concurrency—either heterogeneous `tasks` or a single `prompt` broadcast to multiple backend/model `targets`.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "tasks": {
                        "type": "array",
                        "description": "List of independent agent task objects (each with backend, prompt, model, role, etc.).",
                        "items": { "type": "object" }
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Shared prompt when broadcasting to `targets`."
                    },
                    "targets": {
                        "type": "array",
                        "description": "List of { backend, model, reasoning_effort, role, ... } targets to receive `prompt`.",
                        "items": { "type": "object" }
                    },
                    "cwd": { "type": "string" },
                    "permission_mode": { "type": "string", "enum": perm_enum },
                    "transport": common_props["transport"],
                    "context_window": {
                        "oneOf": [{ "type": "integer" }, { "type": "string" }],
                        "description": "Optional default context_window for targets/tasks (e.g. 500000 or '500k')."
                    },
                    "worktree": { "type": "boolean" },
                    "concurrency": { "type": "integer", "default": 4 },
                    "wait": { "type": "boolean", "default": true },
                    "compact": { "type": "boolean", "default": false },
                    "fail_fast": { "type": "boolean", "default": false },
                    "timeout_ms": common_props["timeout_ms"],
                    "wait_timeout_ms": {
                        "type": "integer",
                        "default": 120000,
                        "description": common_props["wait_timeout_ms"]["description"]
                    }
                }
            }
        }),
        json!({
            "name": "code_review",
            "description": "Run a strict read-only single- or multi-model code review on uncommitted changes, a branch diff, or a commit.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "cwd": { "type": "string" },
                    "scope": {
                        "type": "string",
                        "enum": ["uncommitted", "base", "commit"],
                        "default": "uncommitted"
                    },
                    "base_branch": { "type": "string" },
                    "commit_sha": { "type": "string" },
                    "title": { "type": "string" },
                    "instructions": { "type": "string" },
                    "backend": { "type": "string", "enum": backend_enum, "default": "codex" },
                    "model": { "type": "string" },
                    "reasoning_effort": { "type": "string" },
                    "context_window": {
                        "oneOf": [{ "type": "integer" }, { "type": "string" }],
                        "description": "Optional context window size (e.g. 500000 or '500k')."
                    },
                    "focus": { "type": "string" },
                    "role": { "type": "string" },
                    "output_schema": { "type": "object" },
                    "native_review": { "type": "boolean", "default": true },
                    "transport": common_props["transport"],
                    "include_diff_preview": { "type": "boolean", "default": true },
                    "max_diff_chars": { "type": "integer", "default": 16000 },
                    "reviewers": {
                        "type": "array",
                        "description": "Optional panel of reviewers [{ backend, model, role, focus, reasoning_effort, context_window }] to run in parallel.",
                        "items": { "type": "object" }
                    },
                    "concurrency": { "type": "integer", "default": 4 },
                    "timeout_ms": common_props["timeout_ms"],
                    "wait_timeout_ms": {
                        "type": "integer",
                        "default": 120000,
                        "description": common_props["wait_timeout_ms"]["description"]
                    }
                }
            }
        }),
    ]
}

#[derive(Clone)]
pub struct ToolDispatcher {
    pub registry: BackendRegistry,
    pub store: AgentStore,
    pub runner: AgentRunner,
    pub orchestrator: Orchestrator,
    pub config: Arc<BridgeConfig>,
}

impl ToolDispatcher {
    pub async fn dispatch(
        &self,
        name: &str,
        args: Value,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        match name {
            "list_backends" => {
                let backends = self.registry.list_backends(&self.config).await;
                let daemon_stats = self.runner.daemon_pool().stats();
                Ok(json!({
                    "backends": backends,
                    "running_agents": self.store.running_count(),
                    "queued_agents": self.store.queued_count(),
                    "awaiting_input_agents": self.store.awaiting_input_count(),
                    "stored_agents": self.store.total_count(),
                    "shared_daemons": daemon_stats,
                }))
            }

            "list_models" => {
                let backend = args
                    .get("backend")
                    .and_then(|v| v.as_str())
                    .unwrap_or("all");
                let query = args.get("query").and_then(|v| v.as_str());
                let provider = args.get("provider").and_then(|v| v.as_str());
                let include_hidden = args
                    .get("include_hidden")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let refresh = args
                    .get("refresh")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                self.registry
                    .list_models(&self.config, backend, include_hidden, query, provider, refresh)
                    .await
            }

            "run_agent" => {
                let req: AgentRunRequest =
                    serde_json::from_value(args).map_err(|e| format!("Invalid run_agent args: {e}"))?;
                self.runner.run_agent(req, aborted, abort_notify).await
            }

            "spawn_agent" => {
                let req: AgentRunRequest =
                    serde_json::from_value(args).map_err(|e| format!("Invalid spawn_agent args: {e}"))?;
                self.runner.spawn_agent(req).await
            }

            "send_to_agent" => {
                let req: AgentRunRequest = serde_json::from_value(args)
                    .map_err(|e| format!("Invalid send_to_agent args: {e}"))?;
                self.runner.send_to_agent(req, aborted, abort_notify).await
            }

            "wait_agents" => {
                let agent_ids: Vec<String> = args
                    .get("agent_ids")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(str::to_string))
                            .collect()
                    })
                    .unwrap_or_default();
                let mode = args.get("mode").and_then(|v| v.as_str()).unwrap_or("all");
                let wait_raw = args
                    .get("wait_timeout_ms")
                    .or_else(|| args.get("timeout_ms"))
                    .and_then(|v| v.as_i64());
                let wait_ms =
                    resolve_timeout_ms(wait_raw, self.config.default_wait_timeout_ms);
                let compact = args
                    .get("compact")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let include_events = args
                    .get("include_events")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let res = self
                    .store
                    .wait_for_many(
                        &agent_ids,
                        mode,
                        wait_ms,
                        aborted.as_deref(),
                        abort_notify.as_deref(),
                    )
                    .await?;

                let pending_ids: Vec<String> =
                    res.pending.iter().map(|r| r.agent_id.clone()).collect();
                let awaiting_ids: Vec<String> = res
                    .completed
                    .iter()
                    .filter(|r| r.status == "awaiting_input")
                    .map(|r| r.agent_id.clone())
                    .collect();

                let completed: Vec<Value> = res
                    .completed
                    .iter()
                    .map(|r| {
                        self.store.summarize(
                            r,
                            SummarizeOptions {
                                max_output_chars: self.config.max_response_chars,
                                include_events,
                                include_turns: false,
                                compact,
                            },
                        )
                    })
                    .collect();
                let pending: Vec<Value> = res
                    .pending
                    .iter()
                    .map(|r| {
                        self.store.summarize(
                            r,
                            SummarizeOptions {
                                compact: true,
                                ..Default::default()
                            },
                        )
                    })
                    .collect();

                let mut out = json!({
                    "timed_out": res.timed_out,
                    "wait_timed_out": res.timed_out,
                    "still_running": !pending_ids.is_empty(),
                    "pending_agent_ids": pending_ids,
                    "awaiting_input_agent_ids": awaiting_ids,
                    "completed": completed,
                    "pending": pending,
                });

                if !awaiting_ids.is_empty() {
                    out.as_object_mut().unwrap().insert(
                        "hint".into(),
                        json!("Agent(s) paused with status='awaiting_input'. Relay pending_input question(s) to the parent/user and call send_to_agent with their answer to resume the active turn."),
                    );
                } else if res.timed_out && !pending_ids.is_empty() {
                    out.as_object_mut().unwrap().insert(
                        "hint".into(),
                        json!("Wait window elapsed while agent(s) are still actively running uninterrupted in the background (NOT an agent timeout or failure). Call wait_agents again with pending_agent_ids to continue waiting until completion."),
                    );
                }
                Ok(out)
            }

            "get_agent" => {
                let agent_id = args
                    .get("agent_id")
                    .and_then(|v| v.as_str())
                    .ok_or_else(|| "Missing agent_id".to_string())?;
                let rec = self
                    .store
                    .get(agent_id)
                    .ok_or_else(|| format!("Agent not found: {agent_id}"))?;
                let max_out = resolve_timeout_ms(
                    args.get("max_output_chars").and_then(|v| v.as_i64()),
                    self.config.max_response_chars as u64,
                ) as usize;
                let include_events = args
                    .get("include_events")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_turns = args
                    .get("include_turns")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(true);
                let include_diff_patch = args
                    .get("include_diff_patch")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);

                let mut summary = self.store.summarize(
                    &rec,
                    SummarizeOptions {
                        max_output_chars: max_out,
                        include_events,
                        include_turns,
                        compact: false,
                    },
                );

                let active = is_active_process_status(&rec.status);
                if !active {
                    if let Some(ref ap) = rec.artifact_path {
                        let p = Path::new(ap);
                        if p.exists()
                            && (max_out == 0 || max_out > rec.output_text.chars().count())
                        {
                            if let Ok(art_text) = fs::read_to_string(p) {
                                if art_text.chars().count() > rec.output_text.chars().count() {
                                    if let Some(obj) = summary.as_object_mut() {
                                        obj.insert(
                                            "output_text".into(),
                                            json!(truncate_text(&art_text, max_out)),
                                        );
                                    }
                                }
                            }
                        }
                    }
                }

                if include_diff_patch {
                    if let Some(ref wt) = rec.worktree {
                        if let Some(diff) =
                            get_worktree_diff(Path::new(&wt.path), true, 12_000).await
                        {
                            if let Some(obj) = summary.as_object_mut() {
                                obj.insert("git_diff".into(), json!(diff));
                            }
                        }
                    }
                }
                Ok(summary)
            }

            "manage_agents" => {
                let action = args
                    .get("action")
                    .and_then(|v| v.as_str())
                    .unwrap_or("");
                let agent_id_opt = args.get("agent_id").and_then(|v| v.as_str());
                let reason = args.get("reason").and_then(|v| v.as_str());

                match action {
                    "list" => {
                        let status = args.get("status").and_then(|v| v.as_str());
                        let backend = args.get("backend").and_then(|v| v.as_str());
                        let tag = args.get("tag").and_then(|v| v.as_str());
                        let limit = args
                            .get("limit")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(30) as usize;
                        let compact = args
                            .get("compact")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(true);
                        let items = self.store.list(status, backend, tag, limit);
                        let list_json: Vec<Value> = items
                            .iter()
                            .map(|r| {
                                self.store.summarize(
                                    r,
                                    SummarizeOptions {
                                        max_output_chars: 1500,
                                        include_events: false,
                                        include_turns: false,
                                        compact,
                                    },
                                )
                            })
                            .collect();
                        Ok(json!({
                            "total": items.len(),
                            "agents": list_json,
                        }))
                    }
                    "interrupt" => {
                        let aid = agent_id_opt.ok_or_else(|| {
                            "manage_agents action 'interrupt' requires agent_id".to_string()
                        })?;
                        self.runner.interrupt_agent(aid, reason).await
                    }
                    "close_session" => {
                        let aid = agent_id_opt.ok_or_else(|| {
                            "manage_agents action 'close_session' requires agent_id".to_string()
                        })?;
                        self.runner.close_session(aid, reason).await
                    }
                    "cancel" => {
                        let aid = agent_id_opt.ok_or_else(|| {
                            "manage_agents action 'cancel' requires agent_id".to_string()
                        })?;
                        if self.store.get(aid).is_none() {
                            return Err(format!("Agent not found: {aid}"));
                        }
                        Ok(self.runner.cancel_agent(aid, reason))
                    }
                    "cancel_all" => Ok(self.runner.cancel_all(reason)),
                    "cleanup_worktree" => {
                        let aid = agent_id_opt.ok_or_else(|| {
                            "manage_agents action 'cleanup_worktree' requires agent_id".to_string()
                        })?;
                        let del_br = args
                            .get("delete_branch")
                            .and_then(|v| v.as_bool())
                            .unwrap_or(false);
                        self.runner.cleanup_worktree_for_agent(aid, del_br).await
                    }
                    "remove" => {
                        let aid = agent_id_opt.ok_or_else(|| {
                            "manage_agents action 'remove' requires agent_id".to_string()
                        })?;
                        let rec = self
                            .store
                            .get(aid)
                            .ok_or_else(|| format!("Agent not found: {aid}"))?;
                        if is_active_process_status(&rec.status) {
                            return Err(format!(
                                "Cannot remove active agent {aid}; cancel or interrupt it first."
                            ));
                        }
                        let _ = self.runner.close_session(aid, Some("Removed agent")).await;
                        if rec.worktree.is_some() {
                            let del_br = args
                                .get("delete_branch")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            self.runner.cleanup_worktree_for_agent(aid, del_br).await?;
                        }
                        let ok = self.store.remove(aid);
                        Ok(json!({ "agent_id": aid, "removed": ok }))
                    }
                    "prune" => {
                        let max_age_ms = args
                            .get("max_age_ms")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let statuses: Option<Vec<String>> = args
                            .get("statuses")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|x| x.as_str().map(str::to_string))
                                    .collect()
                            })
                            .filter(|v: &Vec<String>| !v.is_empty());
                        let (removed, pruned_ids) =
                            self.store.prune(max_age_ms, statuses.as_deref());
                        if !pruned_ids.is_empty() {
                            let _ = self
                                .runner
                                .close_pooled_sessions(&pruned_ids, "Pruned agent")
                                .await;
                        }
                        Ok(json!({ "pruned_count": removed }))
                    }
                    other => Err(format!("Unknown manage_agents action: {other}")),
                }
            }

            "fanout_agents" => {
                let req: FanoutRequest = serde_json::from_value(args)
                    .map_err(|e| format!("Invalid fanout_agents args: {e}"))?;
                self.orchestrator
                    .fanout_agents(req, aborted, abort_notify)
                    .await
            }

            "code_review" => {
                let req: CodeReviewRequest = serde_json::from_value(args)
                    .map_err(|e| format!("Invalid code_review args: {e}"))?;
                self.orchestrator
                    .code_review(req, aborted, abort_notify)
                    .await
            }

            other => Err(format!("Unknown tool: {other}")),
        }
    }
}
