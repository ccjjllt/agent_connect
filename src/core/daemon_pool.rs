use crate::backends::grok::prepare_grok_context_profile;
use crate::config::BridgeConfig;
use crate::core::store::{AgentControl, AgentPatch, AgentStore, BoxFuture};
use crate::core::transport::JsonRpcStdioTransport;
use crate::core::types::{AgentEvent, DaemonPoolStats, PendingInput};
use crate::utils::text::{
    append_rolling_tail_in_place, compose_prompt_with_role, is_image_file,
    normalize_permission_mode, now_iso, push_bounded_event,
};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::Duration;
use tokio::sync::{oneshot, OnceCell};

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DaemonKey {
    pub backend: String,
    pub bin: String,
    pub env_sig: String,
    pub grok_context_profile: Option<(String, u64)>,
}

#[derive(Debug, Clone)]
pub struct LiveTurnRequest {
    pub prompt: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<u64>,
    pub permission_mode: String,
    pub role: Option<String>,
    pub system_prompt: Option<String>,
    pub cwd: PathBuf,
    pub files: Vec<String>,
    pub output_schema: Option<Value>,
}

#[derive(Debug, Clone)]
pub struct LiveTurnResult {
    pub text: String,
    pub reasoning: String,
    pub session_id: Option<String>,
    pub usage: Option<Value>,
    pub stop_reason: String,
    pub status: String,
    pub error: Option<String>,
    pub events: Vec<AgentEvent>,
}

pub trait LiveTurnCallbacks: Send + Sync {
    fn on_session_id(&self, sid: &str);
    fn on_turn_started(&self, turn_id: &str);
    fn on_live_update(&self, text: &str, reasoning: &str, events: &[AgentEvent], sid: &str);
    fn on_awaiting_input(&self, pending: PendingInput, events: &[AgentEvent]);
    fn on_input_resolved(&self);
}

#[derive(Debug, Clone)]
pub struct PrepareSessionParams {
    pub agent_id: String,
    pub backend: String,
    pub bin: PathBuf,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub extra_env_overrides: Option<HashMap<String, String>>,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub context_window: Option<u64>,
    pub permission_mode: String,
    pub role: Option<String>,
    pub system_prompt: Option<String>,
    pub session_id: Option<String>,
    pub fork: bool,
    pub grok_target_model: Option<String>,
    pub grok_real_home: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct PreparedSession {
    pub agent_id: String,
    pub backend: String,
    pub session_id: String,
    pub child_pid: Option<i64>,
}

fn compute_env_sig(overrides: Option<&HashMap<String, String>>) -> String {
    let Some(map) = overrides else {
        return String::new();
    };
    if map.is_empty() {
        return String::new();
    }
    let sorted: BTreeMap<&String, &String> = map.iter().collect();
    serde_json::to_string(&sorted).unwrap_or_default()
}

fn map_codex_permission_policy(perm: &str) -> (&'static str, Value, &'static str, Option<&'static str>) {
    match perm {
        "read_only" => (
            "read-only",
            json!({ "type": "readOnly", "networkAccess": false }),
            "never",
            Some("user"),
        ),
        "workspace_write" => (
            "workspace-write",
            json!({ "type": "workspaceWrite" }),
            "never",
            None,
        ),
        "full_access" => (
            "danger-full-access",
            json!({ "type": "dangerFullAccess" }),
            "never",
            None,
        ),
        _ => (
            "workspace-write",
            json!({ "type": "workspaceWrite" }),
            "on-request",
            Some("auto_review"),
        ),
    }
}

fn build_input_question_summary(questions: &Value) -> String {
    let Some(arr) = questions.as_array() else {
        return "Requested user input".to_string();
    };
    if arr.is_empty() {
        return "Requested user input".to_string();
    }
    let joined = arr
        .iter()
        .map(|q| {
            let head = q
                .get("header")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(|h| format!("[{h}] "))
                .unwrap_or_default();
            let opts = q
                .get("options")
                .and_then(|v| v.as_array())
                .map(|list| {
                    list.iter()
                        .filter_map(|o| o.get("label").and_then(|l| l.as_str()))
                        .collect::<Vec<_>>()
                        .join(" / ")
                })
                .filter(|s| !s.is_empty())
                .map(|s| format!(" ({s})"))
                .unwrap_or_default();
            let qtext = q
                .get("question")
                .or_else(|| q.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or("Question");
            format!("{head}{qtext}{opts}")
        })
        .collect::<Vec<_>>()
        .join(" | ");
    joined.chars().take(400).collect()
}

fn format_acp_tool_summary(u: &Value, fallback_name: Option<&str>) -> String {
    let name = u
        .get("title")
        .or_else(|| u.get("toolName"))
        .or_else(|| u.get("tool"))
        .or_else(|| u.get("kind"))
        .and_then(|v| v.as_str())
        .or(fallback_name)
        .unwrap_or("tool")
        .trim()
        .to_string();

    let mut detail = String::new();
    if let Some(input_obj) = u.get("rawInput").and_then(|v| v.as_object()) {
        let keys = [
            "filePath",
            "path",
            "file_path",
            "target_file",
            "command",
            "pattern",
            "query",
        ];
        let mut chosen: Option<(&str, &str)> = None;
        for k in keys {
            if let Some(val) = input_obj.get(k).and_then(|v| v.as_str()) {
                let t = val.trim();
                if !t.is_empty() {
                    chosen = Some((k, t));
                    break;
                }
            }
        }
        if let Some((k, raw)) = chosen {
            let is_path_key = matches!(k, "filePath" | "path" | "file_path" | "target_file");
            let formatted = if is_path_key && raw.contains('/') && raw.chars().count() > 50 {
                Path::new(raw)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(raw)
            } else {
                raw
            };
            detail = formatted.chars().take(120).collect();
        }
    }

    if detail.is_empty() {
        if let Some(loc_path) = u
            .get("locations")
            .and_then(|v| v.as_array())
            .and_then(|arr| arr.first())
            .and_then(|first| first.get("path"))
            .and_then(|v| v.as_str())
        {
            let trimmed = loc_path.trim();
            if !trimmed.is_empty() {
                let formatted = if trimmed.contains('/') && trimmed.chars().count() > 50 {
                    Path::new(trimmed)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(trimmed)
                } else {
                    trimmed
                };
                detail = formatted.chars().take(120).collect();
            }
        }
    }

    let full = if !detail.is_empty() && !name.contains(&detail) {
        format!("{name}: {detail}")
    } else {
        name
    };
    full.chars().take(180).collect()
}

fn is_mutating_tool_call(tool_call: &Value) -> bool {
    let kind = tool_call
        .get("kind")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(
        kind.as_str(),
        "edit" | "delete" | "execute" | "write" | "shell"
    ) {
        return true;
    }
    if matches!(kind.as_str(), "read" | "search" | "fetch") {
        return false;
    }
    let title = tool_call
        .get("title")
        .or_else(|| tool_call.get("toolName"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    const KEYWORDS: [&str; 14] = [
        "write", "edit", "delete", "remove", "bash", "shell", "exec", "terminal", "replace",
        "patch", "create", "mkdir", "rm", "mv",
    ];
    title
        .split(|c: char| !c.is_ascii_alphanumeric())
        .any(|tok| KEYWORDS.contains(&tok))
}

// =========================================================================
// Shared Codex Daemon (codex app-server --stdio, threadId-multiplexed)
// =========================================================================

struct CodexThreadConfig {
    permission_mode: String,
    model: Option<String>,
    effort: Option<String>,
    initial_role_key: String,
    initial_applied: bool,
}

struct CodexPendingInput {
    rpc_id: Value,
    questions: Value,
}

struct CodexTurnState {
    thread_id: String,
    turn_id: Option<String>,
    callbacks: Arc<dyn LiveTurnCallbacks>,
    streamed_text: String,
    last_agent_text: String,
    agent_messages: Vec<String>,
    final_answer_messages: Vec<String>,
    reasoning_parts: Vec<String>,
    live_reasoning: String,
    events: Vec<AgentEvent>,
    errors: Vec<String>,
    usage: Option<Value>,
    pending_input: Option<CodexPendingInput>,
    completed_tx: Option<oneshot::Sender<Result<Value, String>>>,
}

impl CodexTurnState {
    fn emit_live(&self) {
        let text = self
            .final_answer_messages
            .last()
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if !self.last_agent_text.is_empty() {
                    Some(self.last_agent_text.as_str())
                } else {
                    Some(self.streamed_text.as_str())
                }
            })
            .unwrap_or("");
        let reasoning_joined = self.reasoning_parts.join("\n\n");
        let reasoning = if !reasoning_joined.trim().is_empty() {
            reasoning_joined
        } else {
            self.live_reasoning.clone()
        };
        self.callbacks
            .on_live_update(text, &reasoning, &self.events, &self.thread_id);
    }

    fn finish_with(&mut self, res: Result<Value, String>) {
        if let Some(tx) = self.completed_tx.take() {
            let _ = tx.send(res);
        }
    }
}

pub struct SharedCodexDaemon {
    transport: Arc<JsonRpcStdioTransport>,
    init_cell: OnceCell<()>,
    thread_configs: Mutex<HashMap<String, CodexThreadConfig>>,
    active_turns: Mutex<HashMap<String, Arc<Mutex<CodexTurnState>>>>,
}

impl SharedCodexDaemon {
    fn spawn(
        bin: &Path,
        cwd: &Path,
        env: &HashMap<String, String>,
    ) -> anyhow::Result<Arc<Self>> {
        let args = vec!["app-server".to_string(), "--stdio".to_string()];
        let transport = JsonRpcStdioTransport::spawn(bin, &args, cwd, env, true, Vec::new())?;

        let daemon = Arc::new(Self {
            transport: Arc::clone(&transport),
            init_cell: OnceCell::new(),
            thread_configs: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
        });

        // Server requests router (dispatched per threadId)
        let d_req = Arc::downgrade(&daemon);
        transport.set_server_request_handler(Arc::new(move |msg: Value| {
            let d_weak = d_req.clone();
            Box::pin(async move {
                let Some(d) = d_weak.upgrade() else {
                    return;
                };
                d.handle_server_request(msg);
            })
        }));

        // Notification router (dispatched per threadId)
        let d_notif = Arc::downgrade(&daemon);
        transport.set_notification_handler(Arc::new(move |msg: Value| {
            let Some(d) = d_notif.upgrade() else {
                return;
            };
            d.handle_notification(msg);
        }));

        // Reject active turns on unexpected daemon exit
        let d_exit = Arc::downgrade(&daemon);
        transport.on_exit(Arc::new(move |exit_info| {
            let Some(d) = d_exit.upgrade() else {
                return;
            };
            let turns: Vec<Arc<Mutex<CodexTurnState>>> = {
                let Ok(mut g) = d.active_turns.lock() else {
                    return;
                };
                g.drain().map(|(_, v)| v).collect()
            };
            for t in turns {
                if let Ok(mut ts) = t.lock() {
                    ts.pending_input = None;
                    ts.finish_with(Err(exit_info.reason.clone()));
                }
            }
        }));

        Ok(daemon)
    }

    async fn ensure_initialized(&self) -> Result<(), String> {
        self.init_cell
            .get_or_try_init(|| async {
                self.transport
                    .send_request(
                        "initialize",
                        Some(json!({
                            "clientInfo": { "name": "agent-connect", "version": "0.2.0" },
                            "capabilities": { "experimentalApi": true }
                        })),
                    )
                    .await
                    .map_err(|e| e.message)?;
                self.transport.send_notification("initialized", None);
                Ok::<(), String>(())
            })
            .await?;
        Ok(())
    }

    fn resolve_thread_id_from_params(&self, params: &Value) -> Option<String> {
        if let Some(tid) = params
            .get("threadId")
            .or_else(|| params.get("conversationId"))
            .or_else(|| params.get("thread").and_then(|t| t.get("id")))
            .or_else(|| params.get("turn").and_then(|t| t.get("threadId")))
            .and_then(|v| v.as_str())
        {
            return Some(tid.to_string());
        }
        // Fallback if only one active turn exists and Codex omits threadId on an event
        let g = self.active_turns.lock().ok()?;
        if g.len() == 1 {
            return g.keys().next().cloned();
        }
        None
    }

    fn handle_server_request(&self, msg: Value) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);
        let tid_opt = self.resolve_thread_id_from_params(&params);
        let perm = tid_opt
            .as_deref()
            .and_then(|tid| {
                self.thread_configs
                    .lock()
                    .ok()
                    .and_then(|g| g.get(tid).map(|c| c.permission_mode.clone()))
            })
            .unwrap_or_else(|| "auto_approve".to_string());

        if matches!(
            method,
            "item/commandExecution/requestApproval"
                | "item/fileChange/requestApproval"
                | "applyPatchApproval"
                | "execCommandApproval"
        ) {
            let decision = if perm == "read_only" {
                "decline"
            } else {
                "acceptForSession"
            };
            self.transport.send_response(id, json!({ "decision": decision }));
            return;
        }

        if method == "item/permissions/requestApproval" {
            if perm == "read_only" {
                self.transport.send_response(id, json!({ "permissions": {} }));
            } else {
                let perms = params
                    .get("permissions")
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                self.transport
                    .send_response(id, json!({ "permissions": perms, "scope": "session" }));
            }
            return;
        }

        if method == "item/tool/requestUserInput" {
            let questions = params
                .get("questions")
                .cloned()
                .unwrap_or_else(|| json!([]));
            let summary = build_input_question_summary(&questions);
            let pending = PendingInput {
                kind: "user_input".to_string(),
                questions: questions.clone(),
                summary: summary.clone(),
            };
            if let Some(tid) = tid_opt {
                let turn_arc = self
                    .active_turns
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&tid).cloned());
                if let Some(t) = turn_arc {
                    let (cb, events_snapshot) = {
                        let Ok(mut ts) = t.lock() else {
                            self.transport.send_error(id, -32000, "Turn lock poisoned", None);
                            return;
                        };
                        push_bounded_event(
                            &mut ts.events,
                            AgentEvent {
                                event_type: "awaiting_input".to_string(),
                                summary: summary.chars().take(200).collect(),
                                timestamp: now_iso(),
                            },
                            300,
                        );
                        ts.pending_input = Some(CodexPendingInput {
                            rpc_id: id,
                            questions,
                        });
                        (Arc::clone(&ts.callbacks), ts.events.clone())
                    };
                    cb.on_awaiting_input(pending, &events_snapshot);
                    return;
                }
            }
            self.transport.send_error(
                id,
                -32000,
                "No active turn for item/tool/requestUserInput",
                None,
            );
            return;
        }

        self.transport.send_error(
            id,
            -32601,
            &format!("Unsupported server request: {method}"),
            None,
        );
    }

    fn handle_notification(&self, msg: Value) {
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let params = msg.get("params").unwrap_or(&Value::Null);
        let Some(tid) = self.resolve_thread_id_from_params(params) else {
            return;
        };
        let Some(turn_arc) = self
            .active_turns
            .lock()
            .ok()
            .and_then(|g| g.get(&tid).cloned())
        else {
            return;
        };

        let mut ts = match turn_arc.lock() {
            Ok(g) => g,
            Err(_) => return,
        };

        match method {
            "turn/started" => {
                let turn_id = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .or_else(|| params.get("turnId"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);
                if let Some(id_val) = turn_id {
                    if ts.turn_id.is_none() {
                        ts.turn_id = Some(id_val.clone());
                        ts.callbacks.on_turn_started(&id_val);
                    }
                }
            }
            "item/agentMessage/delta" => {
                if let Some(delta) = params.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        ts.streamed_text.push_str(delta);
                        ts.emit_live();
                    }
                }
            }
            "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
                if let Some(delta) = params.get("delta").and_then(|v| v.as_str()) {
                    if !delta.is_empty() {
                        append_rolling_tail_in_place(&mut ts.live_reasoning, delta, 4096);
                        ts.emit_live();
                    }
                }
            }
            "item/started" | "item/completed" => {
                let Some(item) = params.get("item").filter(|v| v.is_object()) else {
                    return;
                };
                let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
                if matches!(
                    item_type,
                    "userMessage" | "user_message" | "systemMessage" | "developerMessage"
                ) {
                    return;
                }
                if item_type == "agentMessage" || item_type == "agent_message" {
                    if let Some(txt) = item.get("text").and_then(|v| v.as_str()) {
                        if !txt.is_empty() {
                            ts.last_agent_text = txt.to_string();
                            if method == "item/completed" {
                                ts.agent_messages.push(txt.to_string());
                                if item.get("phase").and_then(|v| v.as_str()) == Some("final_answer")
                                {
                                    ts.final_answer_messages.push(txt.to_string());
                                }
                            }
                            ts.emit_live();
                        }
                    }
                } else if item_type == "reasoning" {
                    if method == "item/completed" {
                        let rtxt = item
                            .get("text")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .or_else(|| {
                                item.get("summary").and_then(|v| v.as_array()).map(|arr| {
                                    arr.iter()
                                        .filter_map(|x| x.as_str())
                                        .collect::<Vec<_>>()
                                        .join("\n")
                                })
                            })
                            .unwrap_or_default();
                        if !rtxt.is_empty() {
                            ts.reasoning_parts.push(rtxt.clone());
                            if !ts.live_reasoning.is_empty() {
                                append_rolling_tail_in_place(&mut ts.live_reasoning, "\n\n", 4096);
                            }
                            append_rolling_tail_in_place(&mut ts.live_reasoning, &rtxt, 4096);
                            ts.emit_live();
                        }
                    }
                } else {
                    let parsed_cmd = item
                        .get("parsedCmd")
                        .and_then(|v| v.as_array())
                        .map(|arr| {
                            arr.iter()
                                .filter_map(|v| v.as_str())
                                .collect::<Vec<_>>()
                                .join(" ")
                        })
                        .filter(|s| !s.is_empty());
                    let server_tool = match (
                        item.get("server").and_then(|v| v.as_str()),
                        item.get("tool").and_then(|v| v.as_str()),
                    ) {
                        (Some(s), Some(t)) if !s.is_empty() && !t.is_empty() => {
                            Some(format!("{s}/{t}"))
                        }
                        _ => None,
                    };
                    let file_changes = item
                        .get("changes")
                        .and_then(|v| v.as_array())
                        .map(|arr| format!("{} file changes", arr.len()));
                    let summary = item
                        .get("command")
                        .and_then(|v| v.as_str())
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .or(parsed_cmd)
                        .or(server_tool)
                        .or_else(|| {
                            item.get("query")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .or_else(|| {
                            item.get("name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .or_else(|| {
                            item.get("tool_name")
                                .and_then(|v| v.as_str())
                                .filter(|s| !s.is_empty())
                                .map(str::to_string)
                        })
                        .or(file_changes)
                        .unwrap_or_else(|| item_type.to_string());

                    push_bounded_event(
                        &mut ts.events,
                        AgentEvent {
                            event_type: format!("{method}:{item_type}"),
                            summary: summary.chars().take(200).collect(),
                            timestamp: now_iso(),
                        },
                        300,
                    );
                    ts.emit_live();
                }
            }
            "thread/tokenUsage/updated" => {
                if let Some(tu) = params.get("tokenUsage") {
                    ts.usage = tu
                        .get("total")
                        .or_else(|| tu.get("last"))
                        .cloned()
                        .or_else(|| Some(tu.clone()));
                }
            }
            "error" => {
                let err_msg = params
                    .get("message")
                    .or_else(|| params.get("error").and_then(|e| e.get("message")))
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| params.to_string());
                ts.errors.push(err_msg.clone());
                push_bounded_event(
                    &mut ts.events,
                    AgentEvent {
                        event_type: "error".to_string(),
                        summary: err_msg.chars().take(200).collect(),
                        timestamp: now_iso(),
                    },
                    300,
                );
                ts.emit_live();
            }
            "turn/completed" => {
                let msg_turn_id = params
                    .get("turn")
                    .and_then(|t| t.get("id"))
                    .and_then(|v| v.as_str());
                if let (Some(incoming), Some(expected)) = (msg_turn_id, ts.turn_id.as_deref()) {
                    if incoming != expected {
                        return;
                    }
                }
                let turn_val = params.get("turn").cloned().unwrap_or_else(|| json!({}));
                ts.finish_with(Ok(turn_val));
            }
            _ => {}
        }
    }

    async fn open_or_attach_thread(
        &self,
        existing_thread_id: Option<&str>,
        params: &PrepareSessionParams,
    ) -> Result<String, String> {
        self.ensure_initialized().await?;
        let perm = normalize_permission_mode(Some(&params.permission_mode), "auto_approve");
        let (sandbox, _sandbox_policy, approval_policy, approvals_reviewer) =
            map_codex_permission_policy(&perm);

        let dev_inst = compose_prompt_with_role(
            "",
            params.role.as_deref(),
            params.system_prompt.as_deref(),
        )
        .trim()
        .to_string();

        let mut base = serde_json::Map::new();
        base.insert(
            "cwd".into(),
            json!(params.cwd.to_string_lossy().into_owned()),
        );
        if let Some(ref m) = params.model {
            base.insert("model".into(), json!(m));
        }
        base.insert("sandbox".into(), json!(sandbox));
        base.insert("approvalPolicy".into(), json!(approval_policy));
        if let Some(ar) = approvals_reviewer {
            base.insert("approvalsReviewer".into(), json!(ar));
        }
        if let Some(tokens) = params.context_window {
            base.insert("config".into(), json!({ "model_context_window": tokens }));
        }
        if !dev_inst.is_empty() {
            base.insert("developerInstructions".into(), json!(dev_inst));
        }

        let attach_sid = existing_thread_id.or(params.session_id.as_deref());
        let (method, rpc_params) = if let Some(sid) = attach_sid {
            base.insert("threadId".into(), json!(sid));
            let m = if params.fork {
                "thread/fork"
            } else {
                "thread/resume"
            };
            (m, Value::Object(base))
        } else {
            ("thread/start", Value::Object(base))
        };

        let res = self
            .transport
            .send_request(method, Some(rpc_params))
            .await
            .map_err(|e| e.message)?;

        let tid = res
            .get("thread")
            .and_then(|t| t.get("id"))
            .or_else(|| res.get("threadId"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| attach_sid.map(str::to_string))
            .ok_or_else(|| "Codex app-server returned no threadId".to_string())?;

        let role_key = format!(
            "{}\0{}",
            params.role.as_deref().unwrap_or(""),
            params.system_prompt.as_deref().unwrap_or("")
        );
        if let Ok(mut g) = self.thread_configs.lock() {
            g.insert(
                tid.clone(),
                CodexThreadConfig {
                    permission_mode: perm,
                    model: params.model.clone(),
                    effort: params.reasoning_effort.clone(),
                    initial_role_key: role_key,
                    initial_applied: true,
                },
            );
        }

        Ok(tid)
    }

    async fn run_turn(
        &self,
        thread_id: &str,
        req: &LiveTurnRequest,
        callbacks: Arc<dyn LiveTurnCallbacks>,
    ) -> Result<LiveTurnResult, String> {
        {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            if g.contains_key(thread_id) {
                return Err(format!("Codex thread {thread_id} already has an active turn"));
            }
        }

        let (current_model, current_effort, current_perm, role_key, initial_applied) = {
            let mut g = self
                .thread_configs
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            let entry = g
                .entry(thread_id.to_string())
                .or_insert_with(|| CodexThreadConfig {
                    permission_mode: "auto_approve".to_string(),
                    model: None,
                    effort: None,
                    initial_role_key: "\0".to_string(),
                    initial_applied: false,
                });
            if !req.permission_mode.is_empty() {
                entry.permission_mode =
                    normalize_permission_mode(Some(&req.permission_mode), &entry.permission_mode);
            }
            if req.model.is_some() {
                entry.model = req.model.clone();
            }
            if req.reasoning_effort.is_some() {
                entry.effort = req.reasoning_effort.clone();
            }
            (
                entry.model.clone(),
                entry.effort.clone(),
                entry.permission_mode.clone(),
                entry.initial_role_key.clone(),
                entry.initial_applied,
            )
        };

        let (_, sandbox_policy, approval_policy, approvals_reviewer) =
            map_codex_permission_policy(&current_perm);

        let turn_role_key = format!(
            "{}\0{}",
            req.role.as_deref().unwrap_or(""),
            req.system_prompt.as_deref().unwrap_or("")
        );
        let should_prepend_role =
            !initial_applied || (turn_role_key != "\0" && turn_role_key != role_key);
        let mut text_body = if should_prepend_role {
            compose_prompt_with_role(
                &req.prompt,
                req.role.as_deref(),
                req.system_prompt.as_deref(),
            )
        } else {
            req.prompt.clone()
        };

        let mut image_files = Vec::new();
        let mut non_image_files = Vec::new();
        for f in &req.files {
            if is_image_file(f) {
                image_files.push(f.as_str());
            } else {
                non_image_files.push(f.as_str());
            }
        }
        if !non_image_files.is_empty() {
            text_body.push_str("\n\nAttached reference file paths:\n");
            for f in non_image_files {
                text_body.push_str(&format!("- {f}\n"));
            }
            if text_body.ends_with('\n') {
                text_body.pop();
            }
        }

        let mut input = vec![json!({ "type": "text", "text": text_body })];
        for img in image_files {
            input.push(json!({ "type": "localImage", "path": img }));
        }

        let output_schema = req.output_schema.as_ref().map(|v| {
            if let Some(s) = v.as_str() {
                serde_json::from_str::<Value>(s).unwrap_or_else(|_| v.clone())
            } else {
                v.clone()
            }
        });

        let (done_tx, done_rx) = oneshot::channel();
        let turn_arc = Arc::new(Mutex::new(CodexTurnState {
            thread_id: thread_id.to_string(),
            turn_id: None,
            callbacks: Arc::clone(&callbacks),
            streamed_text: String::new(),
            last_agent_text: String::new(),
            agent_messages: Vec::new(),
            final_answer_messages: Vec::new(),
            reasoning_parts: Vec::new(),
            live_reasoning: String::new(),
            events: Vec::new(),
            errors: Vec::new(),
            usage: None,
            pending_input: None,
            completed_tx: Some(done_tx),
        }));

        {
            let mut g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            g.insert(thread_id.to_string(), Arc::clone(&turn_arc));
        }

        let cleanup_guard = ActiveTurnCleanup {
            active_turns: &self.active_turns,
            key: thread_id.to_string(),
        };

        callbacks.on_session_id(thread_id);

        let mut start_params = serde_json::Map::new();
        start_params.insert("threadId".into(), json!(thread_id));
        start_params.insert("input".into(), json!(input));
        start_params.insert("cwd".into(), json!(req.cwd.to_string_lossy().into_owned()));
        if let Some(ref m) = current_model {
            start_params.insert("model".into(), json!(m));
        }
        if let Some(ref e) = current_effort {
            start_params.insert("effort".into(), json!(e));
        }
        start_params.insert("approvalPolicy".into(), json!(approval_policy));
        if let Some(ar) = approvals_reviewer {
            start_params.insert("approvalsReviewer".into(), json!(ar));
        }
        start_params.insert("sandboxPolicy".into(), sandbox_policy);
        if let Some(schema) = output_schema {
            start_params.insert("outputSchema".into(), schema);
        }

        let start_res = self
            .transport
            .send_request("turn/start", Some(Value::Object(start_params)))
            .await
            .map_err(|e| e.message)?;

        if let Some(start_tid) = start_res
            .get("turn")
            .and_then(|t| t.get("id"))
            .or_else(|| start_res.get("turnId"))
            .and_then(|v| v.as_str())
            .map(str::to_string)
        {
            let should_cb = {
                let mut ts = turn_arc.lock().map_err(|_| "Turn lock poisoned".to_string())?;
                if ts.turn_id.is_none() {
                    ts.turn_id = Some(start_tid.clone());
                    true
                } else {
                    false
                }
            };
            if should_cb {
                callbacks.on_turn_started(&start_tid);
            }
        }

        let completed_turn = match done_rx.await {
            Ok(Ok(val)) => val,
            Ok(Err(msg)) => return Err(msg),
            Err(_) => return Err("Codex turn channel dropped".to_string()),
        };

        drop(cleanup_guard);

        let turn_status = completed_turn
            .get("status")
            .and_then(|v| v.as_str())
            .unwrap_or("completed")
            .to_string();
        let turn_err = completed_turn
            .get("error")
            .and_then(|e| {
                e.get("message")
                    .and_then(|m| m.as_str())
                    .or_else(|| e.as_str())
            })
            .map(str::to_string);

        let mut ts = turn_arc.lock().map_err(|_| "Turn lock poisoned".to_string())?;
        ts.pending_input = None;
        if let Some(te) = turn_err {
            ts.errors.push(te);
        }

        let final_text = ts
            .final_answer_messages
            .last()
            .or_else(|| ts.agent_messages.last())
            .map(String::as_str)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                if !ts.last_agent_text.is_empty() {
                    Some(ts.last_agent_text.as_str())
                } else {
                    Some(ts.streamed_text.as_str())
                }
            })
            .unwrap_or("")
            .trim()
            .to_string();

        let reasoning = {
            let joined = ts.reasoning_parts.join("\n\n");
            let trimmed = joined.trim();
            if !trimmed.is_empty() {
                trimmed.to_string()
            } else {
                ts.live_reasoning.trim().to_string()
            }
        };

        let (mapped_status, stop_reason) = match turn_status.as_str() {
            "interrupted" => ("interrupted".to_string(), "Interrupted".to_string()),
            "failed" => ("failed".to_string(), "Error".to_string()),
            _ => ("completed".to_string(), "EndTurn".to_string()),
        };

        let fatal_error = if mapped_status == "failed" {
            if ts.errors.is_empty() {
                Some("Turn failed".to_string())
            } else {
                Some(ts.errors.join("\n"))
            }
        } else if mapped_status == "interrupted" {
            Some("Turn interrupted".to_string())
        } else {
            None
        };

        Ok(LiveTurnResult {
            text: final_text,
            reasoning,
            session_id: Some(thread_id.to_string()),
            usage: ts.usage.clone(),
            stop_reason,
            status: mapped_status,
            error: fatal_error,
            events: ts.events.clone(),
        })
    }

    async fn steer(&self, thread_id: &str, text: &str) -> Result<String, String> {
        let turn_id = {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            let Some(turn_arc) = g.get(thread_id) else {
                return Err("No active Codex turn to steer".to_string());
            };
            let ts = turn_arc.lock().map_err(|_| "Mutex poisoned".to_string())?;
            let Some(ref tid) = ts.turn_id else {
                return Err("Codex turn has not started yet".to_string());
            };
            tid.clone()
        };

        self.transport
            .send_request(
                "turn/steer",
                Some(json!({
                    "threadId": thread_id,
                    "expectedTurnId": turn_id,
                    "input": [{ "type": "text", "text": text }]
                })),
            )
            .await
            .map_err(|e| e.message)?;
        Ok("turn/steer".to_string())
    }

    async fn answer_input(
        &self,
        thread_id: &str,
        prompt_text: &str,
        structured_answers: Option<Value>,
    ) -> Result<(), String> {
        let turn_arc = {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            g.get(thread_id)
                .cloned()
                .ok_or_else(|| "Codex session is not currently awaiting user input".to_string())?
        };

        let (rpc_id, cb) = {
            let mut ts = turn_arc.lock().map_err(|_| "Turn lock poisoned".to_string())?;
            let target = ts
                .pending_input
                .take()
                .ok_or_else(|| "Codex session is not currently awaiting user input".to_string())?;

            let mut answers_map = serde_json::Map::new();
            if let Some(obj) = structured_answers.as_ref().and_then(|v| v.as_object()) {
                if !obj.is_empty() {
                    for (k, v) in obj {
                        let vals: Vec<String> = if let Some(inner_arr) =
                            v.get("answers").and_then(|x| x.as_array())
                        {
                            inner_arr
                                .iter()
                                .filter_map(|x| x.as_str().map(str::to_string).or_else(|| Some(x.to_string())))
                                .collect()
                        } else if let Some(arr) = v.as_array() {
                            arr.iter()
                                .filter_map(|x| x.as_str().map(str::to_string).or_else(|| Some(x.to_string())))
                                .collect()
                        } else if let Some(s) = v.as_str() {
                            vec![s.to_string()]
                        } else {
                            vec![v.to_string()]
                        };
                        answers_map.insert(k.clone(), json!({ "answers": vals }));
                    }
                }
            }
            if answers_map.is_empty() {
                if let Some(q_arr) = target.questions.as_array() {
                    if !q_arr.is_empty() {
                        for q in q_arr {
                            let qid = q
                                .get("id")
                                .and_then(|v| v.as_str())
                                .unwrap_or("answer")
                                .to_string();
                            answers_map.insert(qid, json!({ "answers": [prompt_text] }));
                        }
                    } else {
                        answers_map
                            .insert("default".to_string(), json!({ "answers": [prompt_text] }));
                    }
                } else {
                    answers_map.insert("default".to_string(), json!({ "answers": [prompt_text] }));
                }
            }

            let rpc_id = target.rpc_id;
            self.transport
                .send_response(rpc_id.clone(), json!({ "answers": Value::Object(answers_map) }));
            (rpc_id, Arc::clone(&ts.callbacks))
        };

        let _ = rpc_id;
        cb.on_input_resolved();
        Ok(())
    }

    async fn interrupt(&self, thread_id: &str) -> Result<bool, String> {
        let turn_id_opt = {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            if let Some(turn_arc) = g.get(thread_id) {
                let mut ts = turn_arc.lock().map_err(|_| "Turn lock poisoned".to_string())?;
                if let Some(pi) = ts.pending_input.take() {
                    self.transport
                        .send_error(pi.rpc_id, -32000, "Interrupted by caller", None);
                }
                ts.turn_id.clone()
            } else {
                None
            }
        };

        if let Some(turn_id) = turn_id_opt {
            self.transport
                .send_request(
                    "turn/interrupt",
                    Some(json!({
                        "threadId": thread_id,
                        "turnId": turn_id,
                    })),
                )
                .await
                .map_err(|e| e.message)?;
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

// =========================================================================
// Shared ACP Daemon (opencode acp & grok agent stdio, sessionId-multiplexed)
// =========================================================================

struct AcpSessionConfig {
    permission_mode: String,
    current_model: Option<String>,
    current_effort: Option<String>,
    current_mode: Option<String>,
    advertised_config_ids: HashSet<String>,
}

struct AcpToolTracked {
    index: usize,
    base_name: String,
}

struct AcpTurnState {
    session_id: String,
    callbacks: Arc<dyn LiveTurnCallbacks>,
    text_chunks: Vec<String>,
    thought_chunks: Vec<String>,
    events: Vec<AgentEvent>,
    tool_event_by_id: HashMap<String, AcpToolTracked>,
    needs_separator: bool,
    live_text: String,
    live_reasoning: String,
    usage: Option<Value>,
}

impl AcpTurnState {
    fn emit_live(&self) {
        self.callbacks.on_live_update(
            self.live_text.trim(),
            self.live_reasoning.trim(),
            &self.events,
            &self.session_id,
        );
    }
}

pub struct SharedAcpDaemon {
    flavor: String,
    transport: Arc<JsonRpcStdioTransport>,
    init_cell: OnceCell<()>,
    session_configs: Mutex<HashMap<String, AcpSessionConfig>>,
    active_turns: Mutex<HashMap<String, Arc<Mutex<AcpTurnState>>>>,
    interrupt_waiters: Mutex<HashMap<String, oneshot::Sender<String>>>,
}

impl SharedAcpDaemon {
    fn spawn(
        flavor: &str,
        bin: &Path,
        args: &[String],
        cwd: &Path,
        env: &HashMap<String, String>,
        cleanup_paths: Vec<PathBuf>,
    ) -> anyhow::Result<Arc<Self>> {
        let transport =
            JsonRpcStdioTransport::spawn(bin, args, cwd, env, false, cleanup_paths)?;

        let daemon = Arc::new(Self {
            flavor: flavor.to_string(),
            transport: Arc::clone(&transport),
            init_cell: OnceCell::new(),
            session_configs: Mutex::new(HashMap::new()),
            active_turns: Mutex::new(HashMap::new()),
            interrupt_waiters: Mutex::new(HashMap::new()),
        });

        let d_req = Arc::downgrade(&daemon);
        transport.set_server_request_handler(Arc::new(move |msg: Value| {
            let d_weak = d_req.clone();
            Box::pin(async move {
                let Some(d) = d_weak.upgrade() else {
                    return;
                };
                d.handle_server_request(msg);
            })
        }));

        let d_notif = Arc::downgrade(&daemon);
        transport.set_notification_handler(Arc::new(move |msg: Value| {
            let Some(d) = d_notif.upgrade() else {
                return;
            };
            d.handle_notification(msg);
        }));

        let d_exit = Arc::downgrade(&daemon);
        transport.on_exit(Arc::new(move |exit_info| {
            let Some(d) = d_exit.upgrade() else {
                return;
            };
            if let Ok(mut w) = d.interrupt_waiters.lock() {
                for (_, tx) in w.drain() {
                    let _ = tx.send(exit_info.reason.clone());
                }
            };
        }));

        Ok(daemon)
    }

    async fn ensure_initialized(&self) -> Result<(), String> {
        self.init_cell
            .get_or_try_init(|| async {
                self.transport
                    .send_request(
                        "initialize",
                        Some(json!({
                            "protocolVersion": 1,
                            "clientCapabilities": {},
                            "clientInfo": { "name": "agent-connect", "version": "0.2.0" }
                        })),
                    )
                    .await
                    .map_err(|e| e.message)?;
                Ok::<(), String>(())
            })
            .await?;
        Ok(())
    }

    fn resolve_session_id_from_params(&self, params: &Value) -> Option<String> {
        if let Some(sid) = params.get("sessionId").and_then(|v| v.as_str()) {
            return Some(sid.to_string());
        }
        let g = self.active_turns.lock().ok()?;
        if g.len() == 1 {
            return g.keys().next().cloned();
        }
        None
    }

    fn handle_server_request(&self, msg: Value) {
        let id = msg.get("id").cloned().unwrap_or(Value::Null);
        let method = msg
            .get("method")
            .and_then(|v| v.as_str())
            .unwrap_or("");
        let params = msg.get("params").cloned().unwrap_or(Value::Null);

        if method == "session/request_permission" {
            let sid = self.resolve_session_id_from_params(&params);
            let perm = sid
                .as_deref()
                .and_then(|s| {
                    self.session_configs
                        .lock()
                        .ok()
                        .and_then(|g| g.get(s).map(|c| c.permission_mode.clone()))
                })
                .unwrap_or_else(|| "auto_approve".to_string());

            let options = params
                .get("options")
                .and_then(|v| v.as_array())
                .cloned()
                .unwrap_or_default();
            if options.is_empty() {
                self.transport
                    .send_response(id, json!({ "outcome": { "outcome": "cancelled" } }));
                return;
            }
            let tool_call = params.get("toolCall").unwrap_or(&Value::Null);
            let deny_needed = perm == "read_only" && is_mutating_tool_call(tool_call);

            let chosen = if deny_needed {
                options
                    .iter()
                    .find(|o| {
                        let k = o
                            .get("kind")
                            .or_else(|| o.get("optionId"))
                            .and_then(|v| v.as_str())
                            .unwrap_or("")
                            .to_ascii_lowercase();
                        k.contains("reject") || k.contains("deny")
                    })
                    .unwrap_or_else(|| options.last().unwrap())
            } else {
                options
                    .iter()
                    .find(|o| {
                        o.get("kind").and_then(|v| v.as_str()) == Some("allow_always")
                            || o.get("optionId").and_then(|v| v.as_str()) == Some("allow_always")
                    })
                    .or_else(|| {
                        options.iter().find(|o| {
                            o.get("kind").and_then(|v| v.as_str()) == Some("allow_once")
                                || o.get("optionId").and_then(|v| v.as_str()) == Some("allow_once")
                        })
                    })
                    .or_else(|| {
                        options.iter().find(|o| {
                            o.get("kind")
                                .or_else(|| o.get("optionId"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("")
                                .to_ascii_lowercase()
                                .contains("allow")
                        })
                    })
                    .unwrap_or(&options[0])
            };

            let option_id = chosen
                .get("optionId")
                .and_then(|v| v.as_str())
                .unwrap_or("allow_once");
            self.transport.send_response(
                id,
                json!({ "outcome": { "outcome": "selected", "optionId": option_id } }),
            );
            return;
        }

        self.transport.send_error(
            id,
            -32601,
            &format!("Unsupported ACP server request: {method}"),
            None,
        );
    }

    fn handle_notification(&self, msg: Value) {
        if msg.get("method").and_then(|v| v.as_str()) != Some("session/update") {
            return;
        }
        let params = msg.get("params").unwrap_or(&Value::Null);
        let Some(sid) = self.resolve_session_id_from_params(params) else {
            return;
        };
        let Some(turn_arc) = self
            .active_turns
            .lock()
            .ok()
            .and_then(|g| g.get(&sid).cloned())
        else {
            return;
        };
        let u = params.get("update").unwrap_or(&Value::Null);
        let kind = u
            .get("sessionUpdate")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        let mut ts = match turn_arc.lock() {
            Ok(g) => g,
            Err(_) => return,
        };

        match kind {
            "agent_message_chunk" => {
                if let Some(txt) = u
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                {
                    if !txt.is_empty() {
                        if ts.needs_separator && !ts.text_chunks.is_empty() {
                            let prev_ends_ws = ts
                                .text_chunks
                                .last()
                                .and_then(|p| p.chars().last())
                                .is_some_and(char::is_whitespace);
                            let next_starts_ws = txt.chars().next().is_some_and(char::is_whitespace);
                            if !prev_ends_ws && !next_starts_ws {
                                ts.text_chunks.push("\n\n".to_string());
                                append_rolling_tail_in_place(&mut ts.live_text, "\n\n", 4096);
                            }
                        }
                        ts.needs_separator = false;
                        ts.text_chunks.push(txt.to_string());
                        append_rolling_tail_in_place(&mut ts.live_text, txt, 4096);
                        ts.emit_live();
                    }
                }
            }
            "agent_thought_chunk" => {
                if let Some(txt) = u
                    .get("content")
                    .and_then(|c| c.get("text"))
                    .and_then(|v| v.as_str())
                {
                    if !txt.is_empty() {
                        if !ts.text_chunks.is_empty() {
                            ts.needs_separator = true;
                        }
                        ts.thought_chunks.push(txt.to_string());
                        append_rolling_tail_in_place(&mut ts.live_reasoning, txt, 4096);
                        ts.emit_live();
                    }
                }
            }
            "tool_call" | "tool_call_update" => {
                if !ts.text_chunks.is_empty() {
                    ts.needs_separator = true;
                }
                let status = u
                    .get("status")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let tool_call_id = u
                    .get("toolCallId")
                    .or_else(|| u.get("id"))
                    .and_then(|v| v.as_str())
                    .map(str::to_string);

                let base_name = u
                    .get("title")
                    .or_else(|| u.get("toolName"))
                    .or_else(|| u.get("tool"))
                    .or_else(|| u.get("kind"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .map(str::to_string)
                    .or_else(|| {
                        tool_call_id
                            .as_deref()
                            .and_then(|id| ts.tool_event_by_id.get(id).map(|t| t.base_name.clone()))
                    })
                    .unwrap_or_else(|| "tool".to_string());

                let summary = format_acp_tool_summary(u, Some(&base_name));

                if kind == "tool_call" {
                    let entry = AgentEvent {
                        event_type: kind.to_string(),
                        summary,
                        timestamp: now_iso(),
                    };
                    let prev_len = ts.events.len();
                    push_bounded_event(&mut ts.events, entry, 300);
                    let idx = ts.events.len().saturating_sub(1);
                    if prev_len == 300 {
                        // Adjust cached indices after shifting oldest event
                        for tracked in ts.tool_event_by_id.values_mut() {
                            tracked.index = tracked.index.saturating_sub(1);
                        }
                    }
                    if let Some(tcid) = tool_call_id {
                        ts.tool_event_by_id
                            .insert(tcid, AcpToolTracked { index: idx, base_name });
                    }
                    ts.emit_live();
                } else if status == "failed" || status == "error" {
                    let s: String = format!("{summary} ({status})").chars().take(180).collect();
                    let shifted = ts.events.len() == 300;
                    push_bounded_event(
                        &mut ts.events,
                        AgentEvent {
                            event_type: kind.to_string(),
                            summary: s,
                            timestamp: now_iso(),
                        },
                        300,
                    );
                    if shifted {
                        for tracked in ts.tool_event_by_id.values_mut() {
                            tracked.index = tracked.index.saturating_sub(1);
                        }
                    }
                    ts.emit_live();
                } else if let Some(tcid) = tool_call_id {
                    let target_idx = ts.tool_event_by_id.get(&tcid).map(|t| t.index);
                    if let Some(idx) = target_idx {
                        if let Some(ev) = ts.events.get_mut(idx) {
                            if summary.chars().count() > ev.summary.chars().count() {
                                ev.summary = summary;
                                ev.timestamp = now_iso();
                                ts.emit_live();
                            }
                        }
                    }
                }
            }
            "usage_update" => {
                let mut map = ts
                    .usage
                    .as_ref()
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                if let Some(used) = u.get("used") {
                    map.insert("total_tokens".into(), used.clone());
                }
                if let Some(size) = u.get("size") {
                    map.insert("context_window".into(), size.clone());
                }
                if let Some(cost_amount) = u.get("cost").and_then(|c| c.get("amount")) {
                    map.insert("cost".into(), cost_amount.clone());
                }
                ts.usage = Some(Value::Object(map));
            }
            _ => {}
        }
    }

    fn normalize_model_and_effort(
        &self,
        raw_model: Option<&str>,
        raw_effort: Option<&str>,
    ) -> (Option<String>, Option<String>) {
        let mut next_model = raw_model.map(str::to_string);
        let mut next_effort = raw_effort.map(str::to_string);
        if self.flavor == "opencode" {
            if let Some(ref m) = next_model {
                if let Some(idx) = m.find('#') {
                    if next_effort.is_none() {
                        let e = &m[idx + 1..];
                        if !e.is_empty() {
                            next_effort = Some(e.to_string());
                        }
                    }
                    next_model = Some(m[..idx].to_string());
                }
            }
        }
        (next_model, next_effort)
    }

    async fn set_config_safe(&self, session_id: &str, config_id: &str, value: &str) -> bool {
        if value.is_empty() {
            return false;
        }
        self.transport
            .send_request(
                "session/set_config_option",
                Some(json!({
                    "sessionId": session_id,
                    "configId": config_id,
                    "value": value,
                })),
            )
            .await
            .is_ok()
    }

    async fn apply_config(
        &self,
        session_id: &str,
        model: Option<&str>,
        effort: Option<&str>,
        perm: Option<&str>,
    ) {
        let (next_model, next_effort) = self.normalize_model_and_effort(model, effort);
        let (cur_model, cur_effort, cur_mode, cur_perm, advertised) = {
            let Ok(g) = self.session_configs.lock() else {
                return;
            };
            if let Some(cfg) = g.get(session_id) {
                (
                    cfg.current_model.clone(),
                    cfg.current_effort.clone(),
                    cfg.current_mode.clone(),
                    cfg.permission_mode.clone(),
                    cfg.advertised_config_ids.clone(),
                )
            } else {
                (None, None, None, "auto_approve".to_string(), HashSet::new())
            }
        };

        let mut updated_model = cur_model.clone();
        if let Some(ref nm) = next_model {
            if cur_model.as_deref() != Some(nm.as_str()) {
                if self.set_config_safe(session_id, "model", nm).await {
                    updated_model = Some(nm.clone());
                }
            }
        }

        let effort_config_id = if self.flavor == "grok" {
            "reasoning_effort"
        } else {
            "effort"
        };
        let mut updated_effort = cur_effort.clone();
        if let Some(ref ne) = next_effort {
            if cur_effort.as_deref() != Some(ne.as_str()) {
                if self
                    .set_config_safe(session_id, effort_config_id, ne)
                    .await
                {
                    updated_effort = Some(ne.clone());
                }
            }
        }

        let next_perm = perm
            .map(|p| normalize_permission_mode(Some(p), &cur_perm))
            .unwrap_or(cur_perm);
        let mut updated_mode = cur_mode.clone();
        if self.flavor == "opencode" {
            let desired_mode = if next_perm == "read_only" {
                "plan"
            } else {
                "build"
            };
            if cur_mode.as_deref() != Some(desired_mode)
                && (advertised.is_empty() || advertised.contains("mode"))
            {
                if self.set_config_safe(session_id, "mode", desired_mode).await {
                    updated_mode = Some(desired_mode.to_string());
                }
            }
        }

        if let Ok(mut g) = self.session_configs.lock() {
            if let Some(cfg) = g.get_mut(session_id) {
                cfg.current_model = updated_model;
                cfg.current_effort = updated_effort;
                cfg.current_mode = updated_mode;
                cfg.permission_mode = next_perm;
            }
        }
    }

    async fn open_or_attach_session(
        &self,
        existing_session_id: Option<&str>,
        params: &PrepareSessionParams,
    ) -> Result<String, String> {
        self.ensure_initialized().await?;
        let cwd_str = params.cwd.to_string_lossy().into_owned();
        let attach_sid = existing_session_id.or(params.session_id.as_deref());

        let res = if let Some(sid) = attach_sid {
            if params.fork && self.flavor == "opencode" {
                self.transport
                    .send_request(
                        "session/fork",
                        Some(json!({ "sessionId": sid, "cwd": cwd_str, "mcpServers": [] })),
                    )
                    .await
                    .map_err(|e| e.message)?
            } else {
                match self
                    .transport
                    .send_request(
                        "session/resume",
                        Some(json!({ "sessionId": sid, "cwd": &cwd_str, "mcpServers": [] })),
                    )
                    .await
                {
                    Ok(v) => v,
                    Err(_) => self
                        .transport
                        .send_request(
                            "session/load",
                            Some(json!({ "sessionId": sid, "cwd": &cwd_str, "mcpServers": [] })),
                        )
                        .await
                        .map_err(|e| e.message)?,
                }
            }
        } else {
            self.transport
                .send_request(
                    "session/new",
                    Some(json!({ "cwd": cwd_str, "mcpServers": [] })),
                )
                .await
                .map_err(|e| e.message)?
        };

        let sid = res
            .get("sessionId")
            .and_then(|v| v.as_str())
            .map(str::to_string)
            .or_else(|| attach_sid.map(str::to_string))
            .ok_or_else(|| format!("{} ACP returned no sessionId", self.flavor))?;

        let mut cfg = AcpSessionConfig {
            permission_mode: normalize_permission_mode(
                Some(&params.permission_mode),
                "auto_approve",
            ),
            current_model: None,
            current_effort: None,
            current_mode: None,
            advertised_config_ids: HashSet::new(),
        };

        if let Some(opts) = res.get("configOptions").and_then(|v| v.as_array()) {
            for c in opts {
                if let Some(id) = c.get("id").and_then(|v| v.as_str()) {
                    cfg.advertised_config_ids.insert(id.to_string());
                    let cur_val = c
                        .get("currentValue")
                        .and_then(|v| v.as_str())
                        .map(str::to_string);
                    match id {
                        "model" => cfg.current_model = cur_val,
                        "effort" | "reasoning_effort" => cfg.current_effort = cur_val,
                        "mode" => cfg.current_mode = cur_val,
                        _ => {}
                    }
                }
            }
        }

        if let Ok(mut g) = self.session_configs.lock() {
            g.insert(sid.clone(), cfg);
        }

        self.apply_config(
            &sid,
            params.model.as_deref(),
            params.reasoning_effort.as_deref(),
            Some(&params.permission_mode),
        )
        .await;

        Ok(sid)
    }

    async fn run_turn(
        &self,
        session_id: &str,
        req: &LiveTurnRequest,
        callbacks: Arc<dyn LiveTurnCallbacks>,
    ) -> Result<LiveTurnResult, String> {
        {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            if g.contains_key(session_id) {
                return Err(format!(
                    "{} live session {session_id} already has an active turn",
                    self.flavor
                ));
            }
        }

        self.apply_config(
            session_id,
            req.model.as_deref(),
            req.reasoning_effort.as_deref(),
            Some(&req.permission_mode),
        )
        .await;

        let mut prompt_body = compose_prompt_with_role(
            &req.prompt,
            req.role.as_deref(),
            req.system_prompt.as_deref(),
        );
        if !req.files.is_empty() {
            prompt_body.push_str("\n\nReferenced files:\n");
            for f in &req.files {
                prompt_body.push_str(&format!("- {f}\n"));
            }
            if prompt_body.ends_with('\n') {
                prompt_body.pop();
            }
        }
        if let Some(ref schema) = req.output_schema {
            let schema_str = match schema.as_str() {
                Some(s) => s.to_string(),
                None => serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string()),
            };
            prompt_body.push_str(&format!(
                "\n\nYou MUST respond with valid JSON matching this JSON Schema:\n{schema_str}"
            ));
        }

        let turn_arc = Arc::new(Mutex::new(AcpTurnState {
            session_id: session_id.to_string(),
            callbacks: Arc::clone(&callbacks),
            text_chunks: Vec::new(),
            thought_chunks: Vec::new(),
            events: Vec::new(),
            tool_event_by_id: HashMap::new(),
            needs_separator: false,
            live_text: String::new(),
            live_reasoning: String::new(),
            usage: None,
        }));

        {
            let mut g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            g.insert(session_id.to_string(), Arc::clone(&turn_arc));
        }

        let cleanup_guard = ActiveTurnCleanup {
            active_turns: &self.active_turns,
            key: session_id.to_string(),
        };

        callbacks.on_session_id(session_id);

        let res = self
            .transport
            .send_request(
                "session/prompt",
                Some(json!({
                    "sessionId": session_id,
                    "prompt": [{ "type": "text", "text": prompt_body }],
                })),
            )
            .await
            .map_err(|e| e.message)?;

        drop(cleanup_guard);

        let stop_reason = res
            .get("stopReason")
            .and_then(|v| v.as_str())
            .unwrap_or("end_turn")
            .to_string();
        let res_usage = res
            .get("usage")
            .or_else(|| res.get("_meta").and_then(|m| m.get("usage")))
            .cloned();

        let ts = turn_arc.lock().map_err(|_| "Turn lock poisoned".to_string())?;
        let merged_usage = match (&ts.usage, res_usage) {
            (None, None) => None,
            (Some(a), None) => Some(a.clone()),
            (None, Some(b)) => Some(b),
            (Some(a), Some(b)) => {
                let mut m = a.as_object().cloned().unwrap_or_default();
                if let Some(bo) = b.as_object() {
                    for (k, v) in bo {
                        m.insert(k.clone(), v.clone());
                    }
                }
                Some(Value::Object(m))
            }
        };

        let is_interrupted = stop_reason.to_ascii_lowercase().contains("cancel");
        Ok(LiveTurnResult {
            text: ts.text_chunks.join("").trim().to_string(),
            reasoning: ts.thought_chunks.join("").trim().to_string(),
            session_id: Some(session_id.to_string()),
            usage: merged_usage,
            stop_reason,
            status: if is_interrupted {
                "interrupted".to_string()
            } else {
                "completed".to_string()
            },
            error: if is_interrupted {
                Some("Turn interrupted".to_string())
            } else {
                None
            },
            events: ts.events.clone(),
        })
    }

    async fn steer(&self, session_id: &str, text: &str) -> Result<String, String> {
        {
            let g = self
                .active_turns
                .lock()
                .map_err(|_| "Mutex poisoned".to_string())?;
            if !g.contains_key(session_id) {
                return Err(format!("No active {} turn to steer", self.flavor));
            }
        }
        if self.flavor == "opencode" {
            self.transport
                .send_request(
                    "_session/steering",
                    Some(json!({
                        "sessionId": session_id,
                        "prompt": [{ "type": "text", "text": text }]
                    })),
                )
                .await
                .map_err(|e| e.message)?;
            return Ok("_session/steering".to_string());
        }
        if self.flavor == "grok" {
            self.transport
                .send_request(
                    "_x.ai/interject",
                    Some(json!({
                        "sessionId": session_id,
                        "text": text,
                    })),
                )
                .await
                .map_err(|e| e.message)?;
            return Ok("_x.ai/interject".to_string());
        }
        Err(format!("Steering unsupported for ACP flavor: {}", self.flavor))
    }

    async fn interrupt(&self, session_id: &str) -> Result<bool, String> {
        let active = self
            .active_turns
            .lock()
            .map(|g| g.contains_key(session_id))
            .unwrap_or(false);
        if active {
            self.transport
                .send_notification("session/cancel", Some(json!({ "sessionId": session_id })));
            Ok(true)
        } else {
            Ok(false)
        }
    }
}

struct ActiveTurnCleanup<'a, T> {
    active_turns: &'a Mutex<HashMap<String, Arc<Mutex<T>>>>,
    key: String,
}

impl<'a, T> Drop for ActiveTurnCleanup<'a, T> {
    fn drop(&mut self) {
        if let Ok(mut g) = self.active_turns.lock() {
            g.remove(&self.key);
        }
    }
}

// =========================================================================
// Unified Shared Daemon Pool
// =========================================================================

enum DaemonBackend {
    Codex(Arc<SharedCodexDaemon>),
    Acp(Arc<SharedAcpDaemon>),
}

impl DaemonBackend {
    fn transport(&self) -> &Arc<JsonRpcStdioTransport> {
        match self {
            DaemonBackend::Codex(d) => &d.transport,
            DaemonBackend::Acp(d) => &d.transport,
        }
    }

    fn has_active_turns(&self) -> bool {
        match self {
            DaemonBackend::Codex(d) => d.active_turns.lock().map(|g| !g.is_empty()).unwrap_or(false),
            DaemonBackend::Acp(d) => d.active_turns.lock().map(|g| !g.is_empty()).unwrap_or(false),
        }
    }
}

struct ManagedDaemon {
    key: DaemonKey,
    inner: DaemonBackend,
    bound_agents: Mutex<HashSet<String>>,
    idle_gen: AtomicU64,
}

impl ManagedDaemon {
    fn is_open(&self) -> bool {
        self.inner.transport().is_open()
    }

    fn pid(&self) -> Option<i64> {
        self.inner.transport().pid()
    }

    fn stderr_tail(&self) -> String {
        self.inner.transport().stderr_tail()
    }

    fn cancel_idle(&self) {
        self.idle_gen.fetch_add(1, Ordering::AcqRel);
    }
}

#[derive(Clone)]
struct AgentBinding {
    daemon: Arc<ManagedDaemon>,
    session_id: String,
    cwd: PathBuf,
    context_window: Option<u64>,
}

struct PoolInner {
    daemons: HashMap<DaemonKey, Arc<ManagedDaemon>>,
    bindings: HashMap<String, AgentBinding>,
}

struct DaemonPoolState {
    inner: Mutex<PoolInner>,
    acquire_lock: tokio::sync::Mutex<()>,
    idle_ms: u64,
    store: RwLock<Option<AgentStore>>,
}

#[derive(Clone)]
pub struct DaemonPool {
    state: Arc<DaemonPoolState>,
}

impl DaemonPool {
    pub fn new(idle_ms: u64) -> Self {
        Self {
            state: Arc::new(DaemonPoolState {
                inner: Mutex::new(PoolInner {
                    daemons: HashMap::new(),
                    bindings: HashMap::new(),
                }),
                acquire_lock: tokio::sync::Mutex::new(()),
                idle_ms,
                store: RwLock::new(None),
            }),
        }
    }

    pub fn attach_store(&self, store: AgentStore) {
        if let Ok(mut g) = self.state.store.write() {
            *g = Some(store);
        }
    }

    fn sync_store_stats_and_evicted(&self, evicted_agent_ids: &[String]) {
        let store_opt = self.state.store.read().ok().and_then(|g| g.clone());
        let Some(store) = store_opt else {
            return;
        };
        let mut any_updated = false;
        for id in evicted_agent_ids {
            if let Some(rec) = store.get(id) {
                if rec.live_session_open || rec.child_pid.is_some() {
                    store.update(
                        id,
                        AgentPatch {
                            live_session_open: Some(false),
                            child_pid: Some(None),
                            ..Default::default()
                        },
                    );
                    any_updated = true;
                }
            }
        }
        store.set_daemon_stats(self.stats());
        if any_updated {
            store.save_now();
        }
    }

    pub fn stats(&self) -> DaemonPoolStats {
        let Ok(g) = self.state.inner.lock() else {
            return DaemonPoolStats::default();
        };
        let mut by_backend: HashMap<String, usize> = HashMap::new();
        let mut total_daemons = 0usize;
        for d in g.daemons.values() {
            if d.is_open() {
                total_daemons += 1;
                *by_backend
                    .entry(d.key.backend.clone())
                    .or_insert(0) += 1;
            }
        }
        DaemonPoolStats {
            total_daemons,
            by_backend,
            bound_sessions: g.bindings.len(),
        }
    }

    fn build_daemon_key(params: &PrepareSessionParams) -> DaemonKey {
        let env_sig = compute_env_sig(params.extra_env_overrides.as_ref());
        let grok_context_profile = if params.backend == "grok" {
            params.context_window.map(|tokens| {
                let target_model = params
                    .grok_target_model
                    .clone()
                    .or_else(|| params.model.clone())
                    .unwrap_or_else(|| "grok-4.7".to_string());
                (target_model, tokens)
            })
        } else {
            None
        };
        DaemonKey {
            backend: params.backend.clone(),
            bin: params.bin.to_string_lossy().into_owned(),
            env_sig,
            grok_context_profile,
        }
    }

    async fn get_or_spawn_daemon(
        &self,
        params: &PrepareSessionParams,
    ) -> Result<Arc<ManagedDaemon>, String> {
        let key = Self::build_daemon_key(params);

        // Fast path
        {
            let mut g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            if let Some(existing) = g.daemons.get(&key) {
                if existing.is_open() {
                    existing.cancel_idle();
                    return Ok(Arc::clone(existing));
                }
                g.daemons.remove(&key);
            }
        }

        // Serialized acquire prevents concurrent fanout thundering herd for identical DaemonKey
        let _acquire_guard = self.state.acquire_lock.lock().await;
        {
            let mut g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            if let Some(existing) = g.daemons.get(&key) {
                if existing.is_open() {
                    existing.cancel_idle();
                    return Ok(Arc::clone(existing));
                }
                g.daemons.remove(&key);
            }
        }

        let mut env = params.env.clone();
        let mut cleanup_paths = Vec::new();
        let inner = match params.backend.as_str() {
            "codex" => {
                let d = SharedCodexDaemon::spawn(&params.bin, &params.cwd, &env)
                    .map_err(|e| format!("Failed spawning codex daemon: {e}"))?;
                DaemonBackend::Codex(d)
            }
            "opencode" => {
                let args = vec!["acp".to_string()];
                let d = SharedAcpDaemon::spawn("opencode", &params.bin, &args, &params.cwd, &env, cleanup_paths)
                    .map_err(|e| format!("Failed spawning opencode acp daemon: {e}"))?;
                DaemonBackend::Acp(d)
            }
            "grok" => {
                if let Some((ref target_model, tokens)) = key.grok_context_profile {
                    let req_tmp = crate::core::types::AgentRunRequest {
                        model: Some(target_model.clone()),
                        env: params.extra_env_overrides.clone(),
                        ..Default::default()
                    };
                    let cfg_tmp = BridgeConfig::default();
                    let (_, _, overlay_dir) = prepare_grok_context_profile(&req_tmp, &cfg_tmp, tokens)?;
                    env.insert(
                        "GROK_HOME".to_string(),
                        overlay_dir.to_string_lossy().into_owned(),
                    );
                    cleanup_paths.push(overlay_dir);
                }
                let args = vec![
                    "agent".to_string(),
                    "--no-leader".to_string(),
                    "--always-approve".to_string(),
                    "stdio".to_string(),
                ];
                let d = SharedAcpDaemon::spawn("grok", &params.bin, &args, &params.cwd, &env, cleanup_paths)
                    .map_err(|e| format!("Failed spawning grok stdio daemon: {e}"))?;
                DaemonBackend::Acp(d)
            }
            other => return Err(format!("Unsupported live daemon backend: {other}")),
        };

        let managed = Arc::new(ManagedDaemon {
            key: key.clone(),
            inner,
            bound_agents: Mutex::new(HashSet::new()),
            idle_gen: AtomicU64::new(0),
        });

        let pool_weak = Arc::downgrade(&self.state);
        let d_weak = Arc::downgrade(&managed);
        let key_clone = key.clone();
        managed.inner.transport().on_exit(Arc::new(move |_| {
            let Some(pool_state) = pool_weak.upgrade() else {
                return;
            };
            let Some(d) = d_weak.upgrade() else {
                return;
            };
            let pool = DaemonPool { state: pool_state };
            let evicted: Vec<String> = {
                let Ok(mut g) = pool.state.inner.lock() else {
                    return;
                };
                if g.daemons
                    .get(&key_clone)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &d))
                {
                    g.daemons.remove(&key_clone);
                }
                let bound: Vec<String> = d
                    .bound_agents
                    .lock()
                    .map(|mut ba| ba.drain().collect())
                    .unwrap_or_default();
                for aid in &bound {
                    if g.bindings
                        .get(aid)
                        .is_some_and(|b| Arc::ptr_eq(&b.daemon, &d))
                    {
                        g.bindings.remove(aid);
                    }
                }
                bound
            };
            pool.sync_store_stats_and_evicted(&evicted);
        }));

        {
            let mut g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.daemons.insert(key, Arc::clone(&managed));
        }
        self.sync_store_stats_and_evicted(&[]);
        Ok(managed)
    }

    pub async fn prepare_session(
        &self,
        params: &PrepareSessionParams,
    ) -> Result<PreparedSession, String> {
        let existing_binding = {
            let g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.bindings.get(&params.agent_id).cloned()
        };

        let target_key = Self::build_daemon_key(params);

        let (daemon, attach_sid) = if !params.fork {
            if let Some(binding) = existing_binding {
                if binding.daemon.is_open() && binding.daemon.key == target_key {
                    binding.daemon.cancel_idle();
                    let same_cwd = binding.cwd == params.cwd;
                    let same_ctx = binding.context_window == params.context_window;
                    if same_cwd && same_ctx {
                        return Ok(PreparedSession {
                            agent_id: params.agent_id.clone(),
                            backend: params.backend.clone(),
                            session_id: binding.session_id,
                            child_pid: binding.daemon.pid(),
                        });
                    }
                    // On Codex or ACP, cwd/context_window changed -> re-attach session with updated config
                    (binding.daemon, Some(binding.session_id))
                } else {
                    // Key changed (e.g. Grok context profile upgrade) or old daemon died -> release old binding cleanly
                    let old_sid = binding.session_id.clone();
                    let _ = self
                        .close_agent_session(&params.agent_id, "Daemon key or config changed")
                        .await;
                    let d = self.get_or_spawn_daemon(params).await?;
                    (d, params.session_id.clone().or(Some(old_sid)))
                }
            } else {
                let d = self.get_or_spawn_daemon(params).await?;
                (d, params.session_id.clone())
            }
        } else {
            let d = self.get_or_spawn_daemon(params).await?;
            (d, params.session_id.clone())
        };

        daemon.cancel_idle();

        let session_id = match &daemon.inner {
            DaemonBackend::Codex(codex_d) => {
                codex_d
                    .open_or_attach_thread(attach_sid.as_deref(), params)
                    .await?
            }
            DaemonBackend::Acp(acp_d) => {
                acp_d
                    .open_or_attach_session(attach_sid.as_deref(), params)
                    .await?
            }
        };

        {
            let mut g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            if let Some(prev) = g.bindings.get(&params.agent_id) {
                if !Arc::ptr_eq(&prev.daemon, &daemon) {
                    if let Ok(mut ba) = prev.daemon.bound_agents.lock() {
                        ba.remove(&params.agent_id);
                    }
                }
            }
            if let Ok(mut ba) = daemon.bound_agents.lock() {
                ba.insert(params.agent_id.clone());
            }
            g.bindings.insert(
                params.agent_id.clone(),
                AgentBinding {
                    daemon: Arc::clone(&daemon),
                    session_id: session_id.clone(),
                    cwd: params.cwd.clone(),
                    context_window: params.context_window,
                },
            );
        }

        self.sync_store_stats_and_evicted(&[]);

        Ok(PreparedSession {
            agent_id: params.agent_id.clone(),
            backend: params.backend.clone(),
            session_id,
            child_pid: daemon.pid(),
        })
    }

    pub async fn run_turn(
        &self,
        agent_id: &str,
        req: &LiveTurnRequest,
        callbacks: Arc<dyn LiveTurnCallbacks>,
    ) -> Result<LiveTurnResult, String> {
        let binding = {
            let g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.bindings
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("No live daemon bound for agent {agent_id}"))?
        };
        binding.daemon.cancel_idle();

        let res = match &binding.daemon.inner {
            DaemonBackend::Codex(d) => d.run_turn(&binding.session_id, req, callbacks).await,
            DaemonBackend::Acp(d) => d.run_turn(&binding.session_id, req, callbacks).await,
        };

        if !binding.daemon.inner.has_active_turns() && binding.daemon.is_open() {
            self.arm_idle_timer(&binding.daemon);
        }

        res
    }

    fn arm_idle_timer(&self, daemon: &Arc<ManagedDaemon>) {
        if self.state.idle_ms == 0 {
            return;
        }
        let gen = daemon.idle_gen.fetch_add(1, Ordering::AcqRel) + 1;
        let pool_weak = Arc::downgrade(&self.state);
        let d_weak = Arc::downgrade(daemon);
        let idle_ms = self.state.idle_ms;

        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(idle_ms)).await;
            let Some(pool_state) = pool_weak.upgrade() else {
                return;
            };
            let Some(d) = d_weak.upgrade() else {
                return;
            };
            if d.idle_gen.load(Ordering::Acquire) != gen || d.inner.has_active_turns() {
                return;
            }
            let pool = DaemonPool { state: pool_state };
            let evicted: Vec<String> = {
                let Ok(mut g) = pool.state.inner.lock() else {
                    return;
                };
                if d.idle_gen.load(Ordering::Acquire) != gen || d.inner.has_active_turns() {
                    return;
                }
                if g.daemons
                    .get(&d.key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &d))
                {
                    g.daemons.remove(&d.key);
                }
                let bound: Vec<String> = d
                    .bound_agents
                    .lock()
                    .map(|mut ba| ba.drain().collect())
                    .unwrap_or_default();
                for aid in &bound {
                    if g.bindings
                        .get(aid)
                        .is_some_and(|b| Arc::ptr_eq(&b.daemon, &d))
                    {
                        g.bindings.remove(aid);
                    }
                }
                bound
            };
            d.inner
                .transport()
                .close(&format!("Idle live daemon closed after {idle_ms}ms"))
                .await;
            pool.sync_store_stats_and_evicted(&evicted);
        });
    }

    pub async fn steer(&self, agent_id: &str, text: &str) -> Result<String, String> {
        let binding = {
            let g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.bindings
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("No active live session for {agent_id}"))?
        };
        match &binding.daemon.inner {
            DaemonBackend::Codex(d) => d.steer(&binding.session_id, text).await,
            DaemonBackend::Acp(d) => d.steer(&binding.session_id, text).await,
        }
    }

    pub async fn answer_input(
        &self,
        agent_id: &str,
        prompt_text: &str,
        structured_answers: Option<Value>,
    ) -> Result<(), String> {
        let binding = {
            let g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.bindings
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("No active live session for {agent_id}"))?
        };
        match &binding.daemon.inner {
            DaemonBackend::Codex(d) => {
                d.answer_input(&binding.session_id, prompt_text, structured_answers)
                    .await
            }
            DaemonBackend::Acp(_) => Err("ACP session does not support userInputRelay".to_string()),
        }
    }

    pub async fn interrupt(&self, agent_id: &str) -> Result<bool, String> {
        let binding = {
            let g = self
                .state
                .inner
                .lock()
                .map_err(|_| "Pool lock poisoned".to_string())?;
            g.bindings
                .get(agent_id)
                .cloned()
                .ok_or_else(|| format!("No active live session for {agent_id}"))?
        };
        match &binding.daemon.inner {
            DaemonBackend::Codex(d) => d.interrupt(&binding.session_id).await,
            DaemonBackend::Acp(d) => d.interrupt(&binding.session_id).await,
        }
    }

    pub async fn close_agent_session(&self, agent_id: &str, reason: &str) -> bool {
        let (binding_opt, daemon_to_close, acp_close_target) = {
            let Ok(mut g) = self.state.inner.lock() else {
                return false;
            };
            let Some(binding) = g.bindings.remove(agent_id) else {
                return false;
            };
            let remaining = binding
                .daemon
                .bound_agents
                .lock()
                .map(|mut ba| {
                    ba.remove(agent_id);
                    ba.len()
                })
                .unwrap_or(0);
            let can_close_daemon = remaining == 0 && !binding.daemon.inner.has_active_turns();
            let d_close = if can_close_daemon {
                if g.daemons
                    .get(&binding.daemon.key)
                    .is_some_and(|cur| Arc::ptr_eq(cur, &binding.daemon))
                {
                    g.daemons.remove(&binding.daemon.key);
                }
                Some(Arc::clone(&binding.daemon))
            } else {
                None
            };
            let acp_close = if d_close.is_none() {
                if let DaemonBackend::Acp(ref acp) = binding.daemon.inner {
                    Some((Arc::clone(acp), binding.session_id.clone()))
                } else {
                    None
                }
            } else {
                None
            };
            (Some(binding), d_close, acp_close)
        };

        if binding_opt.is_none() {
            return false;
        }

        if let Some((acp_d, sid)) = acp_close_target {
            tokio::spawn(async move {
                let _ = acp_d
                    .transport
                    .send_request("session/close", Some(json!({ "sessionId": sid })))
                    .await;
            });
        }

        if let Some(d) = daemon_to_close {
            d.cancel_idle();
            d.inner.transport().close(reason).await;
        }
        self.sync_store_stats_and_evicted(&[]);
        true
    }

    pub async fn close_agent_sessions(&self, agent_ids: &[String], reason: &str) -> usize {
        let mut closed = 0;
        for id in agent_ids {
            if self.close_agent_session(id, reason).await {
                closed += 1;
            }
        }
        closed
    }

    pub fn has_open(&self, agent_id: &str) -> bool {
        self.state
            .inner
            .lock()
            .ok()
            .and_then(|g| g.bindings.get(agent_id).map(|b| b.daemon.is_open()))
            .unwrap_or(false)
    }

    pub fn stderr_tail_for(&self, agent_id: &str) -> String {
        self.state
            .inner
            .lock()
            .ok()
            .and_then(|g| g.bindings.get(agent_id).map(|b| b.daemon.stderr_tail()))
            .unwrap_or_default()
    }

    pub fn child_pid_for(&self, agent_id: &str) -> Option<i64> {
        self.state
            .inner
            .lock()
            .ok()
            .and_then(|g| g.bindings.get(agent_id).and_then(|b| b.daemon.pid()))
    }

    pub fn close_all_sync(&self, reason: &str) {
        let daemons: Vec<Arc<ManagedDaemon>> = {
            let Ok(mut g) = self.state.inner.lock() else {
                return;
            };
            g.bindings.clear();
            g.daemons.drain().map(|(_, d)| d).collect()
        };
        for d in daemons {
            d.cancel_idle();
            if let Ok(mut ba) = d.bound_agents.lock() {
                ba.clear();
            }
            d.inner.transport().kill_now(reason);
        }
        self.sync_store_stats_and_evicted(&[]);
    }

    pub async fn close_all(&self, reason: &str) {
        let daemons: Vec<Arc<ManagedDaemon>> = {
            let Ok(mut g) = self.state.inner.lock() else {
                return;
            };
            g.bindings.clear();
            g.daemons.drain().map(|(_, d)| d).collect()
        };
        for d in daemons {
            d.cancel_idle();
            if let Ok(mut ba) = d.bound_agents.lock() {
                ba.clear();
            }
            d.inner.transport().close(reason).await;
        }
        self.sync_store_stats_and_evicted(&[]);
    }
}

pub struct LiveAgentControl {
    pool: DaemonPool,
    agent_id: String,
    cancelled_cb: Arc<dyn Fn(&str) + Send + Sync>,
    can_answer_input: bool,
}

impl LiveAgentControl {
    pub fn new(
        pool: DaemonPool,
        agent_id: String,
        can_answer_input: bool,
        cancelled_cb: Arc<dyn Fn(&str) + Send + Sync>,
    ) -> Arc<Self> {
        Arc::new(Self {
            pool,
            agent_id,
            cancelled_cb,
            can_answer_input,
        })
    }
}

impl AgentControl for LiveAgentControl {
    fn cancel(&self, reason: &str) {
        (self.cancelled_cb)(reason);
    }

    fn has_interrupt(&self) -> bool {
        true
    }

    fn interrupt(&self, _reason: String) -> BoxFuture<'static, Result<bool, String>> {
        let pool = self.pool.clone();
        let id = self.agent_id.clone();
        Box::pin(async move { pool.interrupt(&id).await })
    }

    fn has_steer(&self) -> bool {
        true
    }

    fn steer(&self, text: String) -> BoxFuture<'static, Result<String, String>> {
        let pool = self.pool.clone();
        let id = self.agent_id.clone();
        Box::pin(async move { pool.steer(&id, &text).await })
    }

    fn has_answer_input(&self) -> bool {
        self.can_answer_input
    }

    fn answer_input(
        &self,
        prompt: String,
        answers: Option<Value>,
    ) -> BoxFuture<'static, Result<(), String>> {
        let pool = self.pool.clone();
        let id = self.agent_id.clone();
        Box::pin(async move { pool.answer_input(&id, &prompt, answers).await })
    }
}

#[allow(dead_code)]
fn _assert_types_send_sync() {
    fn check<T: Send + Sync>() {}
    check::<DaemonPool>();
    check::<JsonRpcStdioTransport>();
}
