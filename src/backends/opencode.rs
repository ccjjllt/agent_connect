use crate::backends::{BackendInvocation, CodingBackend, OutputParser, ParsedCliOutput};
use crate::config::BridgeConfig;
use crate::core::store::BoxFuture;
use crate::core::types::{
    AgentEvent, AgentProfileInfo, AgentRunRequest, BackendInfo, Capabilities, ModelInfo,
    ModelsListResult,
};
use crate::utils::exec::{cleanup_paths, create_temp_file, exec_file_quick};
use crate::utils::paths::{build_child_env, get_home_dir, resolve_binary};
use crate::utils::text::{
    append_rolling_tail_in_place, compose_prompt_with_role, filter_models,
    normalize_permission_mode, now_iso, push_bounded_event,
};
use serde_json::{json, Value};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const CACHE_TTL_MS: u64 = 300_000;

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[derive(Default)]
struct DebugMetaEntry {
    name: Option<String>,
    context_window: Option<u64>,
    reasoning_efforts: Vec<String>,
}

struct OpencodeCaches {
    versions: HashMap<PathBuf, String>,
    models_ts: u64,
    models_bin: Option<PathBuf>,
    models: Vec<ModelInfo>,
    agents_ts: u64,
    agents_bin: Option<PathBuf>,
    agents: Vec<AgentProfileInfo>,
    debug_ts: u64,
    debug_bin: Option<PathBuf>,
    debug_meta: HashMap<String, DebugMetaEntry>,
}

static OC_CACHES: OnceLock<Mutex<OpencodeCaches>> = OnceLock::new();

fn caches() -> &'static Mutex<OpencodeCaches> {
    OC_CACHES.get_or_init(|| {
        Mutex::new(OpencodeCaches {
            versions: HashMap::new(),
            models_ts: 0,
            models_bin: None,
            models: Vec::new(),
            agents_ts: 0,
            agents_bin: None,
            agents: Vec::new(),
            debug_ts: 0,
            debug_bin: None,
            debug_meta: HashMap::new(),
        })
    })
}

pub fn opencode_capabilities() -> Capabilities {
    Capabilities {
        model_selection: true,
        reasoning_effort: true,
        session_resume: true,
        session_fork: true,
        native_review: false,
        structured_output: false,
        worktree_isolation: true,
        image_input: true,
        agent_profiles: true,
        context_window: None,
        live_session: true,
        mid_turn_steer: true,
        turn_interrupt: true,
        user_input_relay: false,
    }
}

fn read_opencode_models_cache_file() -> HashMap<String, (Option<String>, Option<u64>)> {
    let mut map = HashMap::new();
    let cache_file = get_home_dir().join(".cache/opencode/models.json");
    let Ok(raw) = fs::read_to_string(cache_file) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    let Some(providers) = val.as_object() else {
        return map;
    };
    for (provider_id, pval) in providers {
        let Some(models_obj) = pval.get("models").and_then(|m| m.as_object()) else {
            continue;
        };
        for (model_id, mval) in models_obj {
            let full_id = format!("{provider_id}/{model_id}");
            let name = mval
                .get("name")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| Some(model_id.clone()));
            let ctx = mval
                .get("limit")
                .and_then(|l| l.get("context"))
                .and_then(|v| v.as_u64());
            map.insert(full_id, (name, ctx));
        }
    }
    map
}

async fn fetch_opencode_debug_config_meta(
    bin_path: &Path,
    refresh: bool,
) -> HashMap<String, DebugMetaEntry> {
    let now = now_ms();
    if !refresh {
        if let Ok(c) = caches().lock() {
            if c.debug_bin.as_deref() == Some(bin_path)
                && !c.debug_meta.is_empty()
                && now.saturating_sub(c.debug_ts) < CACHE_TTL_MS
            {
                return c
                    .debug_meta
                    .iter()
                    .map(|(k, v)| {
                        (
                            k.clone(),
                            DebugMetaEntry {
                                name: v.name.clone(),
                                context_window: v.context_window,
                                reasoning_efforts: v.reasoning_efforts.clone(),
                            },
                        )
                    })
                    .collect();
            }
        }
    }

    let env = build_child_env(None);
    let res = exec_file_quick(
        &bin_path.to_string_lossy(),
        &["debug", "config"],
        None,
        12_000,
        Some(&env),
        None,
    )
    .await;

    if !res.ok {
        return HashMap::new();
    }

    let Ok(Value::Array(docs)) = serde_json::from_str::<Value>(&res.stdout) else {
        return HashMap::new();
    };

    let mut meta_map: HashMap<String, DebugMetaEntry> = HashMap::new();
    for doc in docs {
        let Some(providers) = doc
            .get("info")
            .and_then(|i| i.get("providers"))
            .and_then(|p| p.as_object())
        else {
            continue;
        };
        for (provider_id, pval) in providers {
            let Some(models_obj) = pval.get("models").and_then(|m| m.as_object()) else {
                continue;
            };
            for (model_id, mval) in models_obj {
                let full_id = format!("{provider_id}/{model_id}");
                let entry = meta_map.entry(full_id).or_default();
                if let Some(n) = mval.get("name").and_then(|v| v.as_str()) {
                    entry.name = Some(n.to_string());
                } else if entry.name.is_none() {
                    entry.name = Some(model_id.clone());
                }
                if let Some(ctx) = mval
                    .get("limit")
                    .and_then(|l| l.get("context"))
                    .and_then(|v| v.as_u64())
                {
                    entry.context_window = Some(ctx);
                }
                if let Some(effs) = mval
                    .get("capabilities")
                    .and_then(|c| c.get("reasoning"))
                    .and_then(|r| r.get("effort"))
                    .and_then(|e| e.as_array())
                {
                    entry.reasoning_efforts = effs
                        .iter()
                        .filter_map(|v| v.as_str().map(str::to_string))
                        .collect();
                }
            }
        }
    }

    if let Ok(mut c) = caches().lock() {
        c.debug_ts = now;
        c.debug_bin = Some(bin_path.to_path_buf());
        c.debug_meta = meta_map
            .iter()
            .map(|(k, v)| {
                (
                    k.clone(),
                    DebugMetaEntry {
                        name: v.name.clone(),
                        context_window: v.context_window,
                        reasoning_efforts: v.reasoning_efforts.clone(),
                    },
                )
            })
            .collect();
    }

    meta_map
}

async fn fetch_opencode_models(bin_path: &Path, refresh: bool) -> Vec<ModelInfo> {
    let now = now_ms();
    if !refresh {
        if let Ok(c) = caches().lock() {
            if c.models_bin.as_deref() == Some(bin_path)
                && !c.models.is_empty()
                && now.saturating_sub(c.models_ts) < CACHE_TTL_MS
            {
                return c.models.clone();
            }
        }
    }

    let env = build_child_env(None);
    let bin_str = bin_path.to_string_lossy();
    let (res, debug_meta) = tokio::join!(
        exec_file_quick(
            &bin_str,
            &["models"],
            None,
            12_000,
            Some(&env),
            None
        ),
        fetch_opencode_debug_config_meta(bin_path, refresh),
    );
    if !res.ok {
        return caches()
            .lock()
            .ok()
            .filter(|c| c.models_bin.as_deref() == Some(bin_path))
            .map(|c| c.models.clone())
            .unwrap_or_default();
    }

    let file_meta = read_opencode_models_cache_file();
    let models: Vec<ModelInfo> = res
        .stdout
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with("ERROR") && l.contains('/'))
        .map(|id| {
            let (provider, fallback_name) = match id.split_once('/') {
                Some((p, rest)) => (p.to_string(), rest.to_string()),
                None => ("unknown".to_string(), id.to_string()),
            };
            let fmeta = file_meta.get(id);
            let dmeta = debug_meta.get(id);
            let name = dmeta
                .and_then(|d| d.name.clone())
                .or_else(|| fmeta.and_then(|f| f.0.clone()))
                .unwrap_or(fallback_name);
            let context_window = dmeta
                .and_then(|d| d.context_window)
                .or_else(|| fmeta.and_then(|f| f.1));
            let reasoning_efforts = dmeta
                .map(|d| d.reasoning_efforts.clone())
                .unwrap_or_default();

            ModelInfo {
                id: id.to_string(),
                name,
                provider,
                description: String::new(),
                context_window,
                max_context_window: None,
                context_windows: None,
                default_reasoning_effort: None,
                reasoning_efforts,
                hidden: false,
            }
        })
        .collect();

    if let Ok(mut c) = caches().lock() {
        c.models_ts = now;
        c.models_bin = Some(bin_path.to_path_buf());
        c.models = models.clone();
    }
    models
}

async fn fetch_opencode_agents(bin_path: &Path, refresh: bool) -> Vec<AgentProfileInfo> {
    let now = now_ms();
    if !refresh {
        if let Ok(c) = caches().lock() {
            if c.agents_bin.as_deref() == Some(bin_path)
                && !c.agents.is_empty()
                && now.saturating_sub(c.agents_ts) < CACHE_TTL_MS
            {
                return c.agents.clone();
            }
        }
    }

    let env = build_child_env(None);
    let res = exec_file_quick(
        &bin_path.to_string_lossy(),
        &["debug", "agents"],
        None,
        12_000,
        Some(&env),
        None,
    )
    .await;
    if !res.ok {
        return caches()
            .lock()
            .ok()
            .filter(|c| c.agents_bin.as_deref() == Some(bin_path))
            .map(|c| c.agents.clone())
            .unwrap_or_default();
    }

    let Ok(Value::Array(arr)) = serde_json::from_str::<Value>(&res.stdout) else {
        return Vec::new();
    };

    let agents: Vec<AgentProfileInfo> = arr
        .into_iter()
        .filter(|a| !a.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false))
        .filter_map(|a| {
            let id = a.get("id").and_then(|v| v.as_str())?.to_string();
            let name = a
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or(&id)
                .to_string();
            let mode = a
                .get("mode")
                .and_then(|v| v.as_str())
                .unwrap_or("primary")
                .to_string();
            let description = a
                .get("description")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            Some(AgentProfileInfo {
                id,
                name,
                mode,
                description,
            })
        })
        .collect();

    if let Ok(mut c) = caches().lock() {
        c.agents_ts = now;
        c.agents_bin = Some(bin_path.to_path_buf());
        c.agents = agents.clone();
    }
    agents
}

pub struct OpencodeBackend;

impl CodingBackend for OpencodeBackend {
    fn id(&self) -> &'static str {
        "opencode"
    }

    fn display_name(&self) -> &'static str {
        "OpenCode"
    }

    fn capabilities(&self) -> Capabilities {
        opencode_capabilities()
    }

    fn resolve_bin(&self, config: &BridgeConfig) -> Option<PathBuf> {
        resolve_binary(
            &["opencode"],
            Some("AGENT_CONNECT_OPENCODE_BIN"),
            config.backends.opencode.bin_path.as_deref(),
        )
    }

    fn detect<'a>(&'a self, config: &'a BridgeConfig) -> BoxFuture<'a, BackendInfo> {
        Box::pin(async move {
            let bin_path = self.resolve_bin(config);
            let mut version = bin_path
                .as_ref()
                .and_then(|bp| caches().lock().ok()?.versions.get(bp).cloned());
            let mut models = Vec::new();
            let mut agents = Vec::new();

            if let Some(ref bp) = bin_path {
                let ver_fut = async {
                    if let Some(ref v) = version {
                        return Some(v.clone());
                    }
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
                            if let Ok(mut c) = caches().lock() {
                                c.versions.insert(bp.clone(), v.clone());
                            }
                            return Some(v);
                        }
                    }
                    None
                };
                let (v, m, a) = tokio::join!(
                    ver_fut,
                    fetch_opencode_models(bp, false),
                    fetch_opencode_agents(bp, false)
                );
                version = v;
                models = m;
                agents = a;
            }

            let authenticated = !models.is_empty();
            let auth_note = if authenticated {
                format!("{} models available across configured providers", models.len())
            } else {
                "No OpenCode models available. Run 'opencode auth' to configure providers."
                    .to_string()
            };

            BackendInfo {
                id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: bin_path.is_some(),
                bin_path: bin_path.map(|p| p.to_string_lossy().into_owned()),
                version,
                authenticated,
                auth_note,
                default_model: config.backends.opencode.default_model.clone(),
                default_reasoning_effort: None,
                model_count: models.len(),
                total_model_count: models.len(),
                agents: Some(agents),
                capabilities: opencode_capabilities(),
            }
        })
    }

    fn list_models<'a>(
        &'a self,
        config: &'a BridgeConfig,
        include_hidden: bool,
        query: Option<&'a str>,
        provider: Option<&'a str>,
        refresh: bool,
    ) -> BoxFuture<'a, ModelsListResult> {
        Box::pin(async move {
            let Some(bp) = self.resolve_bin(config) else {
                return ModelsListResult {
                    backend: self.id().to_string(),
                    default_model: None,
                    authenticated: None,
                    models: Vec::new(),
                    agents: Some(Vec::new()),
                    source: "opencode models (binary not found)".to_string(),
                };
            };
            let (all_models, agents) =
                tokio::join!(fetch_opencode_models(&bp, refresh), fetch_opencode_agents(&bp, refresh));
            ModelsListResult {
                backend: self.id().to_string(),
                default_model: config.backends.opencode.default_model.clone(),
                authenticated: None,
                models: filter_models(all_models, include_hidden, query, provider),
                agents: Some(agents),
                source: "opencode models".to_string(),
            }
        })
    }

    fn supports_live_session(&self, req: &AgentRunRequest, config: &BridgeConfig) -> bool {
        if req.standalone.unwrap_or(false)
            || config.backends.opencode.standalone.unwrap_or(false)
        {
            return false;
        }
        if let Some(ref prof) = req.agent_profile {
            if !prof.is_empty() && prof != "build" && prof != "plan" {
                return false;
            }
        }
        if req.extra_args.as_ref().is_some_and(|v| !v.is_empty()) {
            return false;
        }
        if !config.backends.opencode.extra_args.is_empty() {
            return false;
        }
        true
    }

    fn build_invocation<'a>(
        &'a self,
        req: &'a AgentRunRequest,
        config: &'a BridgeConfig,
        _is_git_repo_override: Option<bool>,
    ) -> BoxFuture<'a, Result<BackendInvocation, String>> {
        Box::pin(async move {
            let bin = self
                .resolve_bin(config)
                .ok_or_else(|| "opencode binary not found in PATH or ~/.opencode/bin".to_string())?;
            let perm = normalize_permission_mode(
                req.permission_mode.as_deref(),
                &config.default_permission_mode,
            );
            let cwd = PathBuf::from(req.cwd.as_deref().unwrap_or("."));
            let mut cleanup = Vec::new();
            let mut args = vec!["run".to_string(), "--format".to_string(), "json".to_string()];

            if req.standalone.unwrap_or(false)
                || config.backends.opencode.standalone.unwrap_or(false)
            {
                args.push("--standalone".to_string());
            }

            if let Some(ref sid) = req.session_id {
                args.push("--session".to_string());
                args.push(sid.clone());
                if req.fork.unwrap_or(false) {
                    args.push("--fork".to_string());
                }
            }

            if let Some(base_model) = req
                .model
                .as_deref()
                .or(config.backends.opencode.default_model.as_deref())
            {
                let spec = match req.reasoning_effort.as_deref() {
                    Some(eff) if !eff.is_empty() && !base_model.contains('#') => {
                        format!("{base_model}#{eff}")
                    }
                    _ => base_model.to_string(),
                };
                args.push("--model".to_string());
                args.push(spec);
            }

            let mut agent_profile = req.agent_profile.clone();
            if perm == "read_only" {
                match agent_profile.as_deref() {
                    None | Some("build") | Some("general") => {
                        agent_profile = Some("plan".to_string());
                    }
                    _ => {}
                }
            } else if agent_profile.as_deref().is_none_or(|s| s.is_empty()) {
                agent_profile = Some("build".to_string());
            }
            if let Some(ref prof) = agent_profile {
                args.push("--agent".to_string());
                args.push(prof.clone());
            }

            args.push("--auto".to_string());

            if let Some(ref name) = req.name {
                args.push("--title".to_string());
                args.push(name.clone());
            }
            if req.include_thinking.unwrap_or(false) || req.reasoning_effort.is_some() {
                args.push("--thinking".to_string());
            }
            if let Some(ref files) = req.files {
                for f in files {
                    args.push("-f".to_string());
                    args.push(f.clone());
                }
            }
            args.extend(config.backends.opencode.extra_args.iter().cloned());
            if let Some(ref extra) = req.extra_args {
                args.extend(extra.iter().cloned());
            }

            let mut prompt_body = compose_prompt_with_role(
                &req.prompt,
                req.role.as_deref(),
                req.system_prompt.as_deref(),
            );
            if let Some(ref schema) = req.output_schema {
                let schema_str = match schema.as_str() {
                    Some(s) => s.to_string(),
                    None => serde_json::to_string_pretty(schema).unwrap_or_else(|_| schema.to_string()),
                };
                prompt_body.push_str(&format!(
                    "\n\nYou MUST respond with valid JSON matching this JSON Schema:\n{schema_str}"
                ));
            }

            if prompt_body.chars().count() > 60_000 {
                match create_temp_file("opencode-prompt", "prompt.md", &prompt_body) {
                    Ok((dir, fp)) => {
                        cleanup.push(dir);
                        args.push("-f".to_string());
                        args.push(fp.to_string_lossy().into_owned());
                        prompt_body =
                            "Follow the complete instructions in the attached prompt.md file."
                                .to_string();
                    }
                    Err(e) => {
                        cleanup_paths(&cleanup);
                        return Err(e.to_string());
                    }
                }
            } else if prompt_body.starts_with('-') {
                prompt_body = format!("\n{prompt_body}");
            }

            args.push(prompt_body);

            Ok(BackendInvocation {
                bin,
                args,
                stdin_text: None,
                cwd,
                env: build_child_env(req.env.as_ref()),
                cleanup_paths: cleanup,
                output_file_path: None,
                parser_mode: "jsonl".to_string(),
            })
        })
    }

    fn create_output_parser(&self, _parser_mode: &str) -> Box<dyn OutputParser + Send> {
        Box::new(OpencodeOutputParser {
            session_id: None,
            text_chunks: Vec::new(),
            seen_final_texts: HashSet::new(),
            reasoning_chunks: Vec::new(),
            events: Vec::new(),
            raw_non_json_lines: Vec::new(),
            errors: Vec::new(),
            last_push_kind: None,
            saw_json_event: false,
            has_unresolved_error: false,
            usage: None,
            total_cost: None,
            live_text_preview: String::new(),
            live_reasoning_preview: String::new(),
        })
    }
}

pub struct OpencodeOutputParser {
    session_id: Option<String>,
    text_chunks: Vec<String>,
    seen_final_texts: HashSet<String>,
    reasoning_chunks: Vec<String>,
    events: Vec<AgentEvent>,
    raw_non_json_lines: Vec<String>,
    errors: Vec<String>,
    last_push_kind: Option<&'static str>,
    saw_json_event: bool,
    has_unresolved_error: bool,
    usage: Option<Value>,
    total_cost: Option<f64>,
    live_text_preview: String,
    live_reasoning_preview: String,
}

impl OpencodeOutputParser {
    fn format_tool_summary(ev: &Value, part: Option<&Value>) -> String {
        let tool_name = part
            .and_then(|p| p.get("tool"))
            .or_else(|| ev.get("tool"))
            .or_else(|| part.and_then(|p| p.get("name")))
            .and_then(|v| v.as_str())
            .unwrap_or("tool")
            .trim();

        let mut detail = String::new();
        if let Some(input_obj) = part
            .and_then(|p| p.get("state"))
            .and_then(|s| s.get("input"))
            .and_then(|i| i.as_object())
        {
            for k in ["filePath", "path", "file_path", "command", "pattern", "query"] {
                if let Some(raw) = input_obj.get(k).and_then(|v| v.as_str()) {
                    let s = raw.trim();
                    if !s.is_empty() {
                        let is_path_key = matches!(k, "filePath" | "path" | "file_path");
                        let formatted = if is_path_key && s.contains('/') && s.chars().count() > 50 {
                            Path::new(s)
                                .file_name()
                                .and_then(|n| n.to_str())
                                .unwrap_or(s)
                        } else {
                            s
                        };
                        detail = formatted.chars().take(120).collect();
                        break;
                    }
                }
            }
        } else if let Some(t) = part
            .and_then(|p| p.get("state"))
            .and_then(|s| s.get("title"))
            .and_then(|v| v.as_str())
        {
            let trimmed = t.trim();
            if !trimmed.is_empty() && trimmed != tool_name {
                detail = trimmed.chars().take(120).collect();
            }
        }

        if detail.is_empty() {
            tool_name.chars().take(180).collect()
        } else {
            format!("{tool_name}: {detail}").chars().take(180).collect()
        }
    }

    fn extract_session_id(ev: &Value) -> Option<String> {
        ev.get("sessionID")
            .or_else(|| ev.get("sessionId"))
            .or_else(|| ev.get("session_id"))
            .or_else(|| ev.get("part").and_then(|p| p.get("sessionID")))
            .or_else(|| ev.get("part").and_then(|p| p.get("sessionId")))
            .or_else(|| ev.get("properties").and_then(|p| p.get("sessionID")))
            .or_else(|| ev.get("properties").and_then(|p| p.get("sessionId")))
            .and_then(|v| v.as_str())
            .map(str::to_string)
    }

    fn push_text(&mut self, txt: &str, is_snapshot: bool) {
        if txt.is_empty() {
            return;
        }
        if is_snapshot {
            if self.seen_final_texts.contains(txt) {
                return;
            }
            self.seen_final_texts.insert(txt.to_string());
        }
        if !self.text_chunks.is_empty() && (is_snapshot || self.last_push_kind == Some("snapshot")) {
            let prev_ends_ws = self
                .text_chunks
                .last()
                .and_then(|p| p.chars().last())
                .is_some_and(char::is_whitespace);
            let next_starts_ws = txt.chars().next().is_some_and(char::is_whitespace);
            if !prev_ends_ws && !next_starts_ws {
                self.text_chunks.push("\n\n".to_string());
                append_rolling_tail_in_place(&mut self.live_text_preview, "\n\n", 4096);
            }
        }
        self.last_push_kind = if is_snapshot { Some("snapshot") } else { Some("delta") };
        self.text_chunks.push(txt.to_string());
        append_rolling_tail_in_place(&mut self.live_text_preview, txt, 4096);
    }
}

impl OutputParser for OpencodeOutputParser {
    fn feed_line(&mut self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(ev) = serde_json::from_str::<Value>(trimmed) else {
            self.raw_non_json_lines.push(line.to_string());
            return;
        };
        self.saw_json_event = true;

        if self.session_id.is_none() {
            self.session_id = Self::extract_session_id(&ev);
        }

        let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let part = ev.get("part").filter(|v| v.is_object());

        if ev_type == "error" || ev.get("error").is_some_and(|v| !v.is_null()) {
            let msg = ev
                .get("error")
                .and_then(|e| {
                    e.as_str()
                        .map(str::to_string)
                        .or_else(|| e.get("message").and_then(|m| m.as_str()).map(str::to_string))
                })
                .or_else(|| ev.get("message").and_then(|m| m.as_str()).map(str::to_string))
                .unwrap_or_else(|| ev.to_string());
            self.errors.push(msg.clone());
            self.has_unresolved_error = true;
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: "error".to_string(),
                    summary: msg,
                    timestamp: now_iso(),
                },
                300,
            );
            return;
        }

        if ev_type == "text" {
            let mut emitted = String::new();
            if let Some(delta) = ev.get("delta").and_then(|v| v.as_str()) {
                emitted = delta.to_string();
                self.push_text(delta, false);
            } else if let Some(ptxt) = part.and_then(|p| p.get("text")).and_then(|v| v.as_str()) {
                emitted = ptxt.to_string();
                self.push_text(ptxt, true);
            } else if let Some(txt) = ev.get("text").and_then(|v| v.as_str()) {
                emitted = txt.to_string();
                self.push_text(txt, true);
            } else if let Some(data) = ev.get("data").and_then(|v| v.as_str()) {
                emitted = data.to_string();
                self.push_text(data, false);
            }
            if !emitted.trim().is_empty() {
                self.has_unresolved_error = false;
            }
            return;
        }

        if ev_type == "reasoning"
            || part.and_then(|p| p.get("type")).and_then(|v| v.as_str()) == Some("reasoning")
        {
            if let Some(r) = ev
                .get("delta")
                .or_else(|| part.and_then(|p| p.get("text")))
                .or_else(|| ev.get("text"))
                .or_else(|| ev.get("data"))
                .and_then(|v| v.as_str())
            {
                if !r.is_empty() {
                    self.reasoning_chunks.push(r.to_string());
                    append_rolling_tail_in_place(&mut self.live_reasoning_preview, r, 4096);
                }
            }
            return;
        }

        if ev_type == "tool_use"
            || part.and_then(|p| p.get("type")).and_then(|v| v.as_str()) == Some("tool")
        {
            let summary = Self::format_tool_summary(&ev, part);
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: "tool_use".to_string(),
                    summary,
                    timestamp: now_iso(),
                },
                300,
            );
            return;
        }

        if ev_type == "step_finish"
            || part.is_some_and(|p| p.get("tokens").is_some())
            || ev.get("usage").is_some()
        {
            if let Some(toks) = part.and_then(|p| p.get("tokens")) {
                self.usage = Some(toks.clone());
            } else if let Some(u) = ev.get("usage") {
                self.usage = Some(u.clone());
            }
            if let Some(cost) = part
                .and_then(|p| p.get("cost"))
                .or_else(|| ev.get("cost"))
                .and_then(|v| v.as_f64())
            {
                if cost.is_finite() {
                    self.total_cost = Some(self.total_cost.unwrap_or(0.0) + cost);
                }
            }
            let reason = part
                .and_then(|p| p.get("reason"))
                .or_else(|| ev.get("reason"))
                .and_then(|v| v.as_str());
            if reason == Some("stop") {
                self.has_unresolved_error = false;
            }
            return;
        }

        if part.and_then(|p| p.get("type")).and_then(|v| v.as_str()) == Some("text") {
            if let Some(t) = part.and_then(|p| p.get("text")).and_then(|v| v.as_str()) {
                self.push_text(t, true);
                if !t.trim().is_empty() {
                    self.has_unresolved_error = false;
                }
            }
        } else if let Some(c) = ev
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|v| v.as_str())
        {
            self.push_text(c, true);
            if !c.trim().is_empty() {
                self.has_unresolved_error = false;
            }
        } else if let Some(parts) = ev
            .get("message")
            .and_then(|m| m.get("parts"))
            .and_then(|v| v.as_array())
        {
            for p in parts {
                if p.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = p.get("text").and_then(|v| v.as_str()) {
                        self.push_text(t, true);
                        if !t.trim().is_empty() {
                            self.has_unresolved_error = false;
                        }
                    }
                }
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
        self.live_text_preview.trim().to_string()
    }

    fn get_live_reasoning(&self) -> String {
        self.live_reasoning_preview.trim().to_string()
    }

    fn finalize(
        &mut self,
        stdout: &str,
        stderr: &str,
        exit_code: Option<i32>,
        _output_file_text: &str,
    ) -> ParsedCliOutput {
        let mut text = self.text_chunks.join("").trim().to_string();
        if text.is_empty() && !self.raw_non_json_lines.is_empty() {
            text = self.raw_non_json_lines.join("\n").trim().to_string();
        }
        if text.is_empty()
            && !self.saw_json_event
            && self.errors.is_empty()
            && !stdout.trim().is_empty()
        {
            text = stdout.trim().to_string();
        }
        let non_zero = exit_code != Some(0);
        let fatal_error = if non_zero {
            if !self.errors.is_empty() {
                Some(self.errors.join("\n"))
            } else {
                let s = stderr.trim();
                if s.is_empty() { None } else { Some(s.to_string()) }
            }
        } else if !self.errors.is_empty() && (self.has_unresolved_error || text.is_empty()) {
            Some(self.errors.join("\n"))
        } else {
            None
        };

        let usage = match (&self.usage, self.total_cost) {
            (Some(u), Some(cost)) => {
                let mut map = u.as_object().cloned().unwrap_or_default();
                map.insert("cost".to_string(), json!(cost));
                Some(Value::Object(map))
            }
            (None, Some(cost)) => Some(json!({ "cost": cost })),
            (Some(u), None) => Some(u.clone()),
            (None, None) => None,
        };

        ParsedCliOutput {
            text,
            reasoning: self.reasoning_chunks.join("").trim().to_string(),
            session_id: self.session_id.clone(),
            usage,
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
