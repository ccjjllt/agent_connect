use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentWorktree {
    pub path: String,
    pub branch: String,
    #[serde(rename = "repoRoot")]
    pub repo_root: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentEvent {
    #[serde(rename = "type")]
    pub event_type: String,
    pub summary: String,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PendingInput {
    pub kind: String,
    pub questions: Value,
    pub summary: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct TurnRecord {
    pub turn: usize,
    pub prompt: String,
    pub response: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<String>,
    pub status: String,
    pub duration_ms: u64,
    pub timestamp: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq, Default)]
pub struct GitSummary {
    pub has_changes: bool,
    pub status_short: String,
    pub diff_stat: String,
    #[serde(default)]
    pub untracked_files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub diff_patch: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AgentRecord {
    pub agent_id: String,
    pub name: String,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    pub backend: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default = "default_perm")]
    pub permission_mode: String,
    pub cwd: String,
    #[serde(default)]
    pub worktree: Option<AgentWorktree>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default = "default_cli")]
    pub transport: String,
    #[serde(default)]
    pub live_session_open: bool,
    #[serde(default)]
    pub queued_messages: usize,
    #[serde(default)]
    pub pending_input: Option<PendingInput>,
    #[serde(default)]
    pub active_turn_id: Option<String>,
    #[serde(default)]
    pub host_pid: Option<i64>,
    #[serde(default)]
    pub child_pid: Option<i64>,
    pub status: String,
    pub created_at: String,
    #[serde(default)]
    pub started_at: Option<String>,
    #[serde(default)]
    pub finished_at: Option<String>,
    #[serde(default)]
    pub duration_ms: Option<u64>,
    #[serde(default)]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub output_text: String,
    #[serde(default)]
    pub artifact_path: Option<String>,
    #[serde(default)]
    pub reasoning_summary: String,
    #[serde(default)]
    pub usage: Option<Value>,
    #[serde(default)]
    pub error: Option<String>,
    #[serde(default)]
    pub stderr_tail: String,
    #[serde(default)]
    pub events: Vec<AgentEvent>,
    #[serde(default)]
    pub turns: Vec<TurnRecord>,
    #[serde(default)]
    pub git_summary: Option<GitSummary>,
}

fn default_perm() -> String {
    "auto_approve".to_string()
}

fn default_cli() -> String {
    "cli".to_string()
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ModelInfo {
    pub id: String,
    pub name: String,
    pub provider: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_context_window: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_windows: Option<Vec<u64>>,
    #[serde(default)]
    pub default_reasoning_effort: Option<String>,
    #[serde(default)]
    pub reasoning_efforts: Vec<String>,
    #[serde(default)]
    pub hidden: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct AgentProfileInfo {
    pub id: String,
    pub name: String,
    pub mode: String,
    #[serde(default)]
    pub description: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct Capabilities {
    pub model_selection: bool,
    pub reasoning_effort: bool,
    pub session_resume: bool,
    pub session_fork: bool,
    pub native_review: bool,
    pub structured_output: bool,
    pub worktree_isolation: bool,
    pub image_input: bool,
    pub agent_profiles: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub context_window: Option<bool>,
    pub live_session: bool,
    pub mid_turn_steer: bool,
    pub turn_interrupt: bool,
    pub user_input_relay: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct BackendInfo {
    pub id: String,
    pub display_name: String,
    pub installed: bool,
    pub bin_path: Option<String>,
    pub version: Option<String>,
    pub authenticated: bool,
    pub auth_note: String,
    pub default_model: Option<String>,
    pub default_reasoning_effort: Option<String>,
    pub model_count: usize,
    pub total_model_count: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentProfileInfo>>,
    pub capabilities: Capabilities,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModelsListResult {
    pub backend: String,
    pub default_model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub authenticated: Option<bool>,
    pub models: Vec<ModelInfo>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub agents: Option<Vec<AgentProfileInfo>>,
    pub source: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct DaemonPoolStats {
    pub total_daemons: usize,
    pub by_backend: HashMap<String, usize>,
    pub bound_sessions: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AgentRunRequest {
    #[serde(default)]
    pub agent_id: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub prompt: String,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub context_window: Option<Value>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub system_prompt: Option<String>,
    #[serde(default)]
    pub agent_profile: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub worktree: Option<bool>,
    #[serde(default)]
    pub files: Option<Vec<String>>,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub allowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub disallowed_tools: Option<Vec<String>>,
    #[serde(default)]
    pub max_turns: Option<u32>,
    #[serde(default)]
    pub extra_args: Option<Vec<String>>,
    #[serde(default)]
    pub add_dirs: Option<Vec<String>>,
    #[serde(default)]
    pub standalone: Option<bool>,
    #[serde(default)]
    pub include_thinking: Option<bool>,
    #[serde(default)]
    pub env: Option<HashMap<String, String>>,
    #[serde(default)]
    pub timeout_ms: Option<i64>,
    #[serde(default)]
    pub wait_timeout_ms: Option<i64>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub tags: Option<Vec<String>>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub named_session_id: Option<String>,
    #[serde(default)]
    pub fork: Option<bool>,
    #[serde(default)]
    pub wait: Option<bool>,
    #[serde(default)]
    pub delivery: Option<String>,
    #[serde(default)]
    pub answers: Option<Value>,
    #[serde(default)]
    pub include_events: Option<bool>,
    #[serde(default)]
    pub include_turns: Option<bool>,
    #[serde(default)]
    pub max_output_chars: Option<i64>,
    // Internal review routing fields
    #[serde(default)]
    pub mode: Option<String>,
    #[serde(default, rename = "nativeReview")]
    pub native_review: Option<bool>,
    #[serde(default, rename = "reviewScope")]
    pub review_scope: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
}
