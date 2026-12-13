use crate::backends::{BackendInvocation, CodingBackend, OutputParser, ParsedCliOutput};
use crate::config::BridgeConfig;
use crate::core::store::BoxFuture;
use crate::core::types::{
    AgentEvent, AgentRunRequest, BackendInfo, Capabilities, ModelInfo, ModelsListResult,
};
use crate::utils::exec::{
    cleanup_paths, create_empty_temp_dir, create_temp_file, exec_file_quick,
};
use crate::utils::paths::{build_child_env, get_home_dir, is_git_repo, resolve_binary};
use crate::utils::text::{
    compose_prompt_with_role, filter_models, is_image_file, normalize_permission_mode, now_iso,
    parse_context_window, parse_toml_sections, push_bounded_event,
};
use serde_json::Value;
use std::collections::HashMap;
use std::fs;
use std::path::PathBuf;
use std::sync::{Mutex, OnceLock};

static VERSION_CACHE: OnceLock<Mutex<HashMap<PathBuf, String>>> = OnceLock::new();

fn version_cache() -> &'static Mutex<HashMap<PathBuf, String>> {
    VERSION_CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

pub fn codex_capabilities() -> Capabilities {
    Capabilities {
        model_selection: true,
        reasoning_effort: true,
        session_resume: true,
        session_fork: true,
        native_review: true,
        structured_output: true,
        worktree_isolation: true,
        image_input: true,
        agent_profiles: true,
        context_window: Some(true),
        live_session: true,
        mid_turn_steer: true,
        turn_interrupt: true,
        user_input_relay: true,
    }
}

pub fn get_codex_home() -> PathBuf {
    match std::env::var_os("CODEX_HOME") {
        Some(v) if !v.is_empty() => {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("/"))
                    .join(p)
            }
        }
        _ => get_home_dir().join(".codex"),
    }
}

fn read_codex_config() -> HashMap<String, Value> {
    let p = get_codex_home().join("config.toml");
    let Ok(raw) = fs::read_to_string(p) else {
        return HashMap::new();
    };
    parse_toml_sections(&raw)
        .remove("_root")
        .unwrap_or_default()
}

fn check_codex_auth() -> (bool, String) {
    if std::env::var("OPENAI_API_KEY")
        .map(|s| !s.is_empty())
        .unwrap_or(false)
    {
        return (true, "Authenticated via OPENAI_API_KEY".to_string());
    }
    let auth_path = get_codex_home().join("auth.json");
    if let Ok(content) = fs::read_to_string(auth_path) {
        let t = content.trim();
        if !t.is_empty() && t != "{}" {
            return (true, "Authenticated via ~/.codex/auth.json".to_string());
        }
    }
    (
        false,
        "No Codex auth found. Run 'codex login' or set OPENAI_API_KEY.".to_string(),
    )
}

fn read_codex_models_cache() -> Vec<ModelInfo> {
    let cache_path = get_codex_home().join("models_cache.json");
    let Ok(raw) = fs::read_to_string(cache_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(items) = val.get("models").and_then(|v| v.as_array()) else {
        return Vec::new();
    };
    items
        .iter()
        .filter_map(|m| {
            let id = m
                .get("slug")
                .or_else(|| m.get("id"))
                .and_then(|v| v.as_str())?
                .to_string();
            let name = m
                .get("display_name")
                .or_else(|| m.get("slug"))
                .or_else(|| m.get("id"))
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            let description = m
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let context_window = m.get("context_window").and_then(|v| v.as_u64());
            let max_context_window = m.get("max_context_window").and_then(|v| v.as_u64());
            let default_reasoning_effort = m
                .get("default_reasoning_level")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let reasoning_efforts = m
                .get("supported_reasoning_levels")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|r| {
                            r.as_str()
                                .or_else(|| r.get("effort").and_then(|e| e.as_str()))
                                .map(str::to_string)
                        })
                        .collect()
                })
                .unwrap_or_default();
            let hidden = m.get("visibility").and_then(|v| v.as_str()) == Some("hide");
            Some(ModelInfo {
                id,
                name,
                provider: "openai".to_string(),
                description,
                context_window,
                max_context_window,
                context_windows: None,
                default_reasoning_effort,
                reasoning_efforts,
                hidden,
            })
        })
        .collect()
}

fn extract_text_from_content(content: &Value) -> String {
    if let Some(s) = content.as_str() {
        return s.to_string();
    }
    let Some(arr) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for block in arr {
        if let Some(s) = block.as_str() {
            out.push_str(s);
        } else if let Some(s) = block.get("text").and_then(|v| v.as_str()) {
            out.push_str(s);
        }
    }
    out
}

pub struct CodexBackend;

impl CodingBackend for CodexBackend {
    fn id(&self) -> &'static str {
        "codex"
    }

    fn display_name(&self) -> &'static str {
        "Codex CLI"
    }

    fn capabilities(&self) -> Capabilities {
        codex_capabilities()
    }

    fn resolve_bin(&self, config: &BridgeConfig) -> Option<PathBuf> {
        resolve_binary(
            &["codex"],
            Some("AGENT_CONNECT_CODEX_BIN"),
            config.backends.codex.bin_path.as_deref(),
        )
    }

    fn detect<'a>(&'a self, config: &'a BridgeConfig) -> BoxFuture<'a, BackendInfo> {
        Box::pin(async move {
            let bin_path = self.resolve_bin(config);
            let codex_cfg = read_codex_config();
            let (authenticated, auth_note) = check_codex_auth();
            let mut version = bin_path
                .as_ref()
                .and_then(|bp| version_cache().lock().ok()?.get(bp).cloned());
            if let Some(ref bp) = bin_path {
                if version.is_none() {
                    let env = build_child_env(None);
                    let res = exec_file_quick(
                        &bp.to_string_lossy(),
                        &["--version"],
                        None,
                        5000,
                        Some(&env),
                        None,
                    )
                    .await;
                    if res.ok {
                        let v = res.stdout.trim().to_string();
                        if !v.is_empty() {
                            if let Ok(mut c) = version_cache().lock() {
                                c.insert(bp.clone(), v.clone());
                            }
                            version = Some(v);
                        }
                    }
                }
            }
            let models = read_codex_models_cache();
            let visible_count = models.iter().filter(|m| !m.hidden).count();
            let default_model = config
                .backends
                .codex
                .default_model
                .clone()
                .or_else(|| {
                    codex_cfg
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
            let default_reasoning_effort = codex_cfg
                .get("model_reasoning_effort")
                .and_then(|v| v.as_str())
                .map(str::to_string);

            BackendInfo {
                id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: bin_path.is_some(),
                bin_path: bin_path.map(|p| p.to_string_lossy().into_owned()),
                version,
                authenticated,
                auth_note,
                default_model,
                default_reasoning_effort,
                model_count: visible_count,
                total_model_count: models.len(),
                agents: None,
                capabilities: codex_capabilities(),
            }
        })
    }

    fn list_models<'a>(
        &'a self,
        config: &'a BridgeConfig,
        include_hidden: bool,
        query: Option<&'a str>,
        provider: Option<&'a str>,
        _refresh: bool,
    ) -> BoxFuture<'a, ModelsListResult> {
        Box::pin(async move {
            let codex_cfg = read_codex_config();
            let all_models = read_codex_models_cache();
            let filtered = filter_models(all_models, include_hidden, query, provider);
            let default_model = config
                .backends
                .codex
                .default_model
                .clone()
                .or_else(|| {
                    codex_cfg
                        .get("model")
                        .and_then(|v| v.as_str())
                        .map(str::to_string)
                });
            ModelsListResult {
                backend: self.id().to_string(),
                default_model,
                authenticated: None,
                models: filtered,
                agents: None,
                source: get_codex_home()
                    .join("models_cache.json")
                    .to_string_lossy()
                    .into_owned(),
            }
        })
    }

    fn supports_live_session(&self, req: &AgentRunRequest, config: &BridgeConfig) -> bool {
        if req.mode.as_deref() == Some("review") && req.native_review.unwrap_or(false) {
            return false;
        }
        if req
            .agent_profile
            .as_deref()
            .is_some_and(|s| !s.trim().is_empty())
        {
            return false;
        }
        if req.add_dirs.as_ref().is_some_and(|v| !v.is_empty()) {
            return false;
        }
        if req.extra_args.as_ref().is_some_and(|v| !v.is_empty()) {
            return false;
        }
        if !config.backends.codex.extra_args.is_empty() {
            return false;
        }
        true
    }

    fn build_invocation<'a>(
        &'a self,
        req: &'a AgentRunRequest,
        config: &'a BridgeConfig,
        is_git_repo_override: Option<bool>,
    ) -> BoxFuture<'a, Result<BackendInvocation, String>> {
        Box::pin(async move {
            let bin = self
                .resolve_bin(config)
                .ok_or_else(|| "codex binary not found in PATH or ~/.local/bin".to_string())?;
            let cwd_str = req.cwd.as_deref().unwrap_or(".");
            let cwd = PathBuf::from(cwd_str);
            let git_ok = match is_git_repo_override {
                Some(b) => b,
                None => is_git_repo(&cwd).await,
            };
            let perm = normalize_permission_mode(
                req.permission_mode.as_deref(),
                &config.default_permission_mode,
            );
            let model = req
                .model
                .as_deref()
                .or(config.backends.codex.default_model.as_deref());
            let effort = req.reasoning_effort.as_deref();
            let context_tokens = parse_context_window(req.context_window.as_ref())?;
            let mut cleanup = Vec::new();

            if req.mode.as_deref() == Some("review")
                && req.native_review.unwrap_or(false)
                && req.output_schema.is_none()
            {
                let mut args = vec!["review".to_string()];
                if let Some(m) = model {
                    args.push("-c".to_string());
                    args.push(format!("model={}", serde_json::to_string(m).unwrap()));
                }
                if let Some(e) = effort {
                    args.push("-c".to_string());
                    args.push(format!(
                        "model_reasoning_effort={}",
                        serde_json::to_string(e).unwrap()
                    ));
                }
                if let Some(toks) = context_tokens {
                    args.push("-c".to_string());
                    args.push(format!("model_context_window={toks}"));
                }
                match req.review_scope.as_deref() {
                    Some("base") if req.base_branch.is_some() => {
                        args.push("--base".to_string());
                        args.push(req.base_branch.clone().unwrap());
                    }
                    Some("commit") if req.commit_sha.is_some() => {
                        args.push("--commit".to_string());
                        args.push(req.commit_sha.clone().unwrap());
                    }
                    _ => args.push("--uncommitted".to_string()),
                }
                if let Some(ref title) = req.title {
                    args.push("--title".to_string());
                    args.push(title.clone());
                }
                if let Some(ref extra) = req.extra_args {
                    args.extend(extra.iter().cloned());
                }
                return Ok(BackendInvocation {
                    bin,
                    args,
                    stdin_text: None,
                    cwd,
                    env: build_child_env(req.env.as_ref()),
                    cleanup_paths: cleanup,
                    output_file_path: None,
                    parser_mode: "plain".to_string(),
                });
            }

            let tmp_dir = create_empty_temp_dir("codex").map_err(|e| e.to_string())?;
            cleanup.push(tmp_dir.clone());
            let last_msg_file = tmp_dir.join("last_message.txt");

            let schema_file = if let Some(ref schema) = req.output_schema {
                let schema_str = match schema.as_str() {
                    Some(s) => s.to_string(),
                    None => serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string()),
                };
                match create_temp_file("codex-schema", "schema.json", &schema_str) {
                    Ok((dir, fp)) => {
                        cleanup.push(dir);
                        Some(fp)
                    }
                    Err(err) => {
                        cleanup_paths(&cleanup);
                        return Err(err.to_string());
                    }
                }
            } else {
                None
            };

            let is_fork = req.fork.unwrap_or(false) && req.session_id.is_some();
            let is_resume = req.session_id.is_some() && !is_fork;
            let mut args = vec!["exec".to_string()];
            if is_resume {
                args.push("resume".to_string());
            } else if is_fork {
                args.push("fork".to_string());
            }
            args.push("--json".to_string());
            args.push("-o".to_string());
            args.push(last_msg_file.to_string_lossy().into_owned());

            if !is_resume && !is_fork {
                args.push("--color".to_string());
                args.push("never".to_string());
                args.push("-C".to_string());
                args.push(cwd_str.to_string());
                if let Some(ref prof) = req.agent_profile {
                    if !prof.is_empty() {
                        args.push("-p".to_string());
                        args.push(prof.clone());
                    }
                }
                if let Some(ref dirs) = req.add_dirs {
                    for d in dirs {
                        args.push("--add-dir".to_string());
                        args.push(d.clone());
                    }
                }
                match perm.as_str() {
                    "read_only" => {
                        args.extend([
                            "-s".into(),
                            "read-only".into(),
                            "-c".into(),
                            "approval_policy=\"never\"".into(),
                        ]);
                    }
                    "workspace_write" => {
                        args.extend([
                            "-s".into(),
                            "workspace-write".into(),
                            "-c".into(),
                            "approval_policy=\"never\"".into(),
                        ]);
                    }
                    "auto_approve" => {
                        args.push("--approve-for-me".into());
                    }
                    "full_access" => {
                        args.push("--dangerously-bypass-approvals-and-sandbox".into());
                    }
                    _ => {}
                }
            } else {
                match perm.as_str() {
                    "read_only" => {
                        args.extend([
                            "-c".into(),
                            "sandbox_mode=\"read-only\"".into(),
                            "-c".into(),
                            "approval_policy=\"never\"".into(),
                        ]);
                    }
                    "workspace_write" => {
                        args.extend([
                            "-c".into(),
                            "sandbox_mode=\"workspace-write\"".into(),
                            "-c".into(),
                            "approval_policy=\"never\"".into(),
                        ]);
                    }
                    "auto_approve" => {
                        args.extend([
                            "-c".into(),
                            "sandbox_mode=\"workspace-write\"".into(),
                            "-c".into(),
                            "approvals_reviewer=\"auto_review\"".into(),
                        ]);
                    }
                    "full_access" => {
                        args.push("--dangerously-bypass-approvals-and-sandbox".into());
                    }
                    _ => {}
                }
            }

            if !git_ok {
                args.push("--skip-git-repo-check".to_string());
            }
            if let Some(m) = model {
                args.push("-m".to_string());
                args.push(m.to_string());
            }
            if let Some(e) = effort {
                args.push("-c".to_string());
                args.push(format!(
                    "model_reasoning_effort={}",
                    serde_json::to_string(e).unwrap()
                ));
            }
            if let Some(toks) = context_tokens {
                args.push("-c".to_string());
                args.push(format!("model_context_window={toks}"));
            }
            if let Some(ref sf) = schema_file {
                args.push("--output-schema".to_string());
                args.push(sf.to_string_lossy().into_owned());
            }

            let mut non_image_files = Vec::new();
            if let Some(ref files) = req.files {
                for f in files {
                    if is_image_file(f) {
                        args.push("-i".to_string());
                        args.push(f.clone());
                    } else {
                        non_image_files.push(f.clone());
                    }
                }
            }

            args.extend(config.backends.codex.extra_args.iter().cloned());
            if let Some(ref extra) = req.extra_args {
                args.extend(extra.iter().cloned());
            }

            let mut prompt_body = compose_prompt_with_role(
                &req.prompt,
                req.role.as_deref(),
                req.system_prompt.as_deref(),
            );
            if !non_image_files.is_empty() {
                prompt_body.push_str("\n\nAttached reference file paths:\n");
                for f in non_image_files {
                    prompt_body.push_str(&format!("- {f}\n"));
                }
                if prompt_body.ends_with('\n') {
                    prompt_body.pop();
                }
            }

            if is_resume || is_fork {
                args.push(req.session_id.clone().unwrap());
                args.push("-".to_string());
            } else {
                args.push("-".to_string());
            }

            Ok(BackendInvocation {
                bin,
                args,
                stdin_text: Some(prompt_body),
                cwd,
                env: build_child_env(req.env.as_ref()),
                cleanup_paths: cleanup,
                output_file_path: Some(last_msg_file),
                parser_mode: "jsonl".to_string(),
            })
        })
    }

    fn create_output_parser(&self, parser_mode: &str) -> Box<dyn OutputParser + Send> {
        Box::new(CodexOutputParser {
            parser_mode: parser_mode.to_string(),
            session_id: None,
            last_agent_text: String::new(),
            agent_messages: Vec::new(),
            final_answer_messages: Vec::new(),
            reasoning_parts: Vec::new(),
            events: Vec::new(),
            raw_non_json_lines: Vec::new(),
            errors: Vec::new(),
            turn_failed: false,
            has_unresolved_error: false,
            usage: None,
            live_reasoning_preview: String::new(),
        })
    }
}

pub struct CodexOutputParser {
    parser_mode: String,
    session_id: Option<String>,
    last_agent_text: String,
    agent_messages: Vec<String>,
    final_answer_messages: Vec<String>,
    reasoning_parts: Vec<String>,
    events: Vec<AgentEvent>,
    raw_non_json_lines: Vec<String>,
    errors: Vec<String>,
    turn_failed: bool,
    has_unresolved_error: bool,
    usage: Option<Value>,
    live_reasoning_preview: String,
}

impl OutputParser for CodexOutputParser {
    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        if self.parser_mode == "plain" {
            self.raw_non_json_lines.push(line.to_string());
            return;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            self.raw_non_json_lines.push(line.to_string());
            return;
        };

        if self.session_id.is_none() {
            self.session_id = ev
                .get("thread_id")
                .or_else(|| ev.get("session_id"))
                .or_else(|| ev.get("thread").and_then(|t| t.get("id")))
                .and_then(|v| v.as_str())
                .map(str::to_string);
        }

        let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ev_type == "turn.completed" {
            if let Some(u) = ev.get("usage") {
                self.usage = Some(u.clone());
            }
            if !self.turn_failed {
                self.has_unresolved_error = false;
            }
        }

        if ev_type == "turn.failed" {
            let msg = ev
                .get("message")
                .or_else(|| ev.get("error").and_then(|e| e.get("message")))
                .or_else(|| ev.get("error"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| ev.to_string());
            self.turn_failed = true;
            self.has_unresolved_error = true;
            self.errors.push(msg.clone());
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: ev_type.to_string(),
                    summary: msg,
                    timestamp: now_iso(),
                },
                300,
            );
        } else if ev_type == "error" {
            let msg = ev
                .get("message")
                .or_else(|| ev.get("error").and_then(|e| e.get("message")))
                .or_else(|| ev.get("error"))
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| ev.to_string());
            self.has_unresolved_error = true;
            self.errors.push(msg.clone());
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: ev_type.to_string(),
                    summary: msg,
                    timestamp: now_iso(),
                },
                300,
            );
        }

        if let Some(item) = ev.get("item").filter(|v| v.is_object()) {
            let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if matches!(
                item_type,
                "userMessage"
                    | "user_message"
                    | "systemMessage"
                    | "system_message"
                    | "developerMessage"
                    | "developer_message"
            ) {
                return;
            }
            if item_type == "agent_message" {
                let txt = item
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        item.get("content")
                            .map(extract_text_from_content)
                            .unwrap_or_default()
                    });
                if !txt.is_empty() {
                    self.last_agent_text = txt.clone();
                    if ev_type == "item.completed" {
                        if item.get("phase").and_then(|v| v.as_str()) == Some("final_answer") {
                            self.final_answer_messages.push(txt.clone());
                        }
                        self.agent_messages.push(txt);
                    }
                }
            } else if item_type == "reasoning" {
                let rtxt = item
                    .get("text")
                    .and_then(|v| v.as_str())
                    .map(str::to_string)
                    .unwrap_or_else(|| {
                        item.get("summary")
                            .or_else(|| item.get("content"))
                            .map(extract_text_from_content)
                            .unwrap_or_default()
                    });
                if !rtxt.is_empty() && ev_type == "item.completed" {
                    self.reasoning_parts.push(rtxt.clone());
                    if self.live_reasoning_preview.chars().count() < 4096 {
                        if !self.live_reasoning_preview.is_empty() {
                            self.live_reasoning_preview.push_str("\n\n");
                        }
                        let rem = 4096usize.saturating_sub(self.live_reasoning_preview.chars().count());
                        self.live_reasoning_preview
                            .extend(rtxt.chars().take(rem));
                    }
                }
            } else if ev_type == "item.completed" || ev_type == "item.started" {
                let file_changes = item
                    .get("changes")
                    .and_then(|v| v.as_array())
                    .map(|arr| format!("{} file changes", arr.len()));
                let summary = item
                    .get("command")
                    .or_else(|| item.get("name"))
                    .or_else(|| item.get("tool_name"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
                    .or(file_changes)
                    .unwrap_or_else(|| item_type.to_string());
                push_bounded_event(
                    &mut self.events,
                    AgentEvent {
                        event_type: format!("{ev_type}:{item_type}"),
                        summary: summary.chars().take(200).collect(),
                        timestamp: now_iso(),
                    },
                    300,
                );
            }
        }
    }

    fn get_live_session_id(&self) -> Option<&str> {
        self.session_id.as_deref()
    }

    fn get_live_events(&self) -> &[AgentEvent] {
        &self.events
    }

    fn get_live_text(&self) -> String {
        if let Some(last) = self.final_answer_messages.last() {
            return last.clone();
        }
        if !self.last_agent_text.is_empty() {
            return self.last_agent_text.clone();
        }
        if let Some(last) = self.agent_messages.last() {
            return last.clone();
        }
        if !self.raw_non_json_lines.is_empty() {
            let start = self.raw_non_json_lines.len().saturating_sub(40);
            return self.raw_non_json_lines[start..].join("\n").trim().to_string();
        }
        String::new()
    }

    fn get_live_reasoning(&self) -> String {
        self.live_reasoning_preview.clone()
    }

    fn finalize(
        &mut self,
        stdout: &str,
        stderr: &str,
        exit_code: Option<i32>,
        output_file_text: &str,
    ) -> ParsedCliOutput {
        let file_text = output_file_text.trim();
        let final_text = if !file_text.is_empty() {
            file_text.to_string()
        } else if let Some(last) = self.final_answer_messages.last() {
            last.clone()
        } else if let Some(last) = self.agent_messages.last() {
            last.clone()
        } else if !self.last_agent_text.is_empty() {
            self.last_agent_text.clone()
        } else if !self.raw_non_json_lines.is_empty() {
            self.raw_non_json_lines.join("\n").trim().to_string()
        } else if self.parser_mode == "plain" && !stdout.trim().is_empty() {
            stdout.trim().to_string()
        } else {
            String::new()
        };

        let non_zero = exit_code != Some(0);
        let fatal_error = if non_zero || self.turn_failed {
            if !self.errors.is_empty() {
                Some(self.errors.join("\n"))
            } else {
                let s = stderr.trim();
                if s.is_empty() { None } else { Some(s.to_string()) }
            }
        } else if !self.errors.is_empty() && (self.has_unresolved_error || final_text.is_empty()) {
            Some(self.errors.join("\n"))
        } else {
            None
        };

        ParsedCliOutput {
            text: final_text,
            reasoning: self.reasoning_parts.join("\n\n").trim().to_string(),
            session_id: self.session_id.clone(),
            usage: self.usage.clone(),
            stop_reason: if exit_code == Some(0) && fatal_error.is_none() {
                "EndTurn".to_string()
            } else {
                "Error".to_string()
            },
            error: fatal_error,
            events: self.events.clone(),
        }
    }
}
