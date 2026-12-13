use crate::backends::{BackendInvocation, CodingBackend, OutputParser, ParsedCliOutput};
use crate::config::BridgeConfig;
use crate::core::store::BoxFuture;
use crate::core::types::{
    AgentEvent, AgentRunRequest, BackendInfo, Capabilities, ModelInfo, ModelsListResult,
};
use crate::utils::exec::{cleanup_paths, create_temp_file, exec_file_quick};
use crate::utils::paths::{build_child_env, get_home_dir, resolve_binary};
use crate::utils::text::{
    append_rolling_tail_in_place, filter_models, normalize_permission_mode, now_iso,
    parse_context_window, parse_toml_sections, push_bounded_event,
};
use serde_json::Value;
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

#[derive(Clone, Default)]
struct GrokCliModelsInfo {
    default_model: Option<String>,
    models: Vec<ModelInfo>,
    unauthenticated: bool,
    cli_ok: bool,
    cli_error: Option<String>,
}

struct GrokCaches {
    versions: HashMap<PathBuf, String>,
    cli_ts: u64,
    cli_bin: Option<PathBuf>,
    cli_home: Option<PathBuf>,
    cli_info: Option<GrokCliModelsInfo>,
}

static GROK_CACHES: OnceLock<Mutex<GrokCaches>> = OnceLock::new();

fn caches() -> &'static Mutex<GrokCaches> {
    GROK_CACHES.get_or_init(|| {
        Mutex::new(GrokCaches {
            versions: HashMap::new(),
            cli_ts: 0,
            cli_bin: None,
            cli_home: None,
            cli_info: None,
        })
    })
}

pub fn grok_capabilities() -> Capabilities {
    Capabilities {
        model_selection: true,
        reasoning_effort: true,
        session_resume: true,
        session_fork: true,
        native_review: false,
        structured_output: true,
        worktree_isolation: true,
        image_input: false,
        agent_profiles: true,
        context_window: Some(true),
        live_session: true,
        mid_turn_steer: true,
        turn_interrupt: true,
        user_input_relay: false,
    }
}

pub fn get_grok_home() -> PathBuf {
    match std::env::var_os("GROK_HOME") {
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
        _ => get_home_dir().join(".grok"),
    }
}

fn read_grok_config(home_dir: &Path) -> (Option<String>, Option<String>) {
    let p = home_dir.join("config.toml");
    let Ok(raw) = fs::read_to_string(p) else {
        return (None, None);
    };
    let parsed = parse_toml_sections(&raw);
    let def_model = parsed
        .get("models")
        .and_then(|s| s.get("default"))
        .or_else(|| parsed.get("_root").and_then(|s| s.get("model")))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    let def_effort = parsed
        .get("models")
        .and_then(|s| s.get("default_reasoning_effort"))
        .or_else(|| parsed.get("_root").and_then(|s| s.get("reasoning_effort")))
        .and_then(|v| v.as_str())
        .map(str::to_string);
    (def_model, def_effort)
}

fn strip_toml_inline_comment(line: &str) -> String {
    let mut quote: Option<char> = None;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' && quote == Some('"') {
            escaped = true;
            continue;
        }
        if let Some(q) = quote {
            if ch == q {
                quote = None;
            }
            continue;
        }
        if ch == '"' || ch == '\'' {
            quote = Some(ch);
            continue;
        }
        if ch == '#' {
            return line[..idx].trim().to_string();
        }
    }
    line.trim().to_string()
}

pub fn upsert_model_context_window_toml(
    toml_text: &str,
    target_model: &str,
    tokens: u64,
) -> String {
    let lines: Vec<&str> = if toml_text.is_empty() {
        Vec::new()
    } else {
        toml_text.lines().collect()
    };
    let quoted_header = format!(
        "[model.{}]",
        serde_json::to_string(target_model).unwrap_or_else(|_| format!("\"{target_model}\""))
    );
    let plain_header = format!("[model.{target_model}]");
    let single_header = format!("[model.'{target_model}']");
    let matches_header = |clean: &str| {
        clean == quoted_header || clean == plain_header || clean == single_header
    };

    let mut in_target_section = false;
    let mut found_section = false;
    let mut replaced_key = false;
    let mut out: Vec<String> = Vec::new();

    for line in lines {
        let clean = strip_toml_inline_comment(line);
        if clean.starts_with('[') && clean.ends_with(']') {
            if in_target_section && !replaced_key {
                out.push(format!("context_window = {tokens}"));
                replaced_key = true;
            }
            in_target_section = matches_header(&clean);
            if in_target_section {
                found_section = true;
            }
            out.push(line.to_string());
            continue;
        }
        if in_target_section {
            let trimmed_start = clean.trim_start();
            if let Some(rest) = trimmed_start.strip_prefix("context_window") {
                if rest.trim_start().starts_with('=') {
                    out.push(format!("context_window = {tokens}"));
                    replaced_key = true;
                    continue;
                }
            }
        }
        out.push(line.to_string());
    }

    if in_target_section && !replaced_key {
        out.push(format!("context_window = {tokens}"));
    }

    if !found_section {
        if out.last().is_some_and(|l| !l.is_empty()) {
            out.push(String::new());
        }
        out.push(quoted_header);
        out.push(format!("context_window = {tokens}"));
    }

    let mut joined = out.join("\n");
    while joined.ends_with('\n') {
        joined.pop();
    }
    joined.push('\n');
    joined
}

pub fn create_grok_config_overlay(
    real_grok_home: &Path,
    target_model: &str,
    tokens: u64,
) -> anyhow::Result<PathBuf> {
    let overlay_dir = crate::utils::exec::create_empty_temp_dir("grokhome")?;
    let mut base_toml = String::new();

    fs::create_dir_all(real_grok_home)?;
    fs::create_dir_all(real_grok_home.join("sessions"))?;

    if let Ok(entries) = fs::read_dir(real_grok_home) {
        for entry in entries.flatten() {
            let name = entry.file_name();
            let name_str = name.to_string_lossy();
            if name_str == "config.toml" || name_str.ends_with(".lock") {
                continue;
            }
            let src = entry.path();
            let dst = overlay_dir.join(&name);
            #[cfg(unix)]
            {
                let _ = std::os::unix::fs::symlink(&src, &dst);
            }
            #[cfg(not(unix))]
            {
                if src.is_file() {
                    let _ = fs::copy(&src, &dst);
                }
            }
        }
    }

    let cfg_path = real_grok_home.join("config.toml");
    if cfg_path.exists() {
        if let Ok(raw) = fs::read_to_string(&cfg_path) {
            base_toml = raw;
        }
    }

    let next_toml = upsert_model_context_window_toml(&base_toml, target_model, tokens);
    fs::write(overlay_dir.join("config.toml"), next_toml)?;
    Ok(overlay_dir)
}

fn read_grok_models_cache(home_dir: &Path) -> Vec<ModelInfo> {
    let cache_path = home_dir.join("models_cache.json");
    let Ok(raw) = fs::read_to_string(cache_path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let Some(map) = val.get("models").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    let mut models = Vec::new();
    for (key, entry) in map {
        let info = entry.get("info").unwrap_or(entry);
        let id = info
            .get("id")
            .or_else(|| info.get("model"))
            .and_then(|v| v.as_str())
            .unwrap_or(key)
            .to_string();
        let name = info
            .get("name")
            .and_then(|v| v.as_str())
            .unwrap_or(&id)
            .to_string();
        let provider = info
            .get("model_family")
            .and_then(|v| v.as_str())
            .unwrap_or("xai")
            .to_string();
        let description = info
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let context_window = info.get("context_window").and_then(|v| v.as_u64());
        let context_windows = info
            .get("context_windows")
            .and_then(|v| v.as_array())
            .map(|arr| arr.iter().filter_map(|x| x.as_u64()).collect::<Vec<_>>())
            .or_else(|| context_window.map(|cw| vec![cw]));
        let efforts = info
            .get("reasoning_efforts")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|e| {
                        e.as_str()
                            .or_else(|| e.get("value").and_then(|v| v.as_str()))
                            .or_else(|| e.get("id").and_then(|v| v.as_str()))
                            .map(str::to_string)
                    })
                    .collect()
            })
            .unwrap_or_default();
        let default_reasoning_effort = info
            .get("reasoning_effort")
            .and_then(|v| v.as_str())
            .map(str::to_string);
        let hidden = info.get("hidden").and_then(|v| v.as_bool()).unwrap_or(false);

        models.push(ModelInfo {
            id,
            name,
            provider,
            description,
            context_window,
            max_context_window: None,
            context_windows,
            default_reasoning_effort,
            reasoning_efforts: efforts,
            hidden,
        });
    }
    models
}

fn parse_grok_models_cli_output(output: &str) -> GrokCliModelsInfo {
    let mut default_model = None;
    let mut models = Vec::new();
    let unauthenticated = output.to_ascii_lowercase().contains("not authenticated");

    for raw_line in output.lines() {
        let line = raw_line.trim();
        let lc = line.to_ascii_lowercase();
        if lc.starts_with("default model:") {
            if let Some((_, val)) = line.split_once(':') {
                let t = val.trim();
                if !t.is_empty() {
                    default_model = Some(t.to_string());
                }
            }
            continue;
        }
        if line.starts_with("* ") || line.starts_with("- ") {
            let rest = line[2..].trim_start();
            if let Some(id_tok) = rest.split_whitespace().next() {
                let id_clean = id_tok.trim_end_matches('(').trim();
                if !id_clean.is_empty() {
                    models.push(ModelInfo {
                        id: id_clean.to_string(),
                        name: id_clean.to_string(),
                        provider: "xai".to_string(),
                        description: String::new(),
                        context_window: None,
                        max_context_window: None,
                        context_windows: None,
                        default_reasoning_effort: None,
                        reasoning_efforts: Vec::new(),
                        hidden: false,
                    });
                }
            }
        }
    }

    GrokCliModelsInfo {
        default_model,
        models,
        unauthenticated,
        cli_ok: false,
        cli_error: None,
    }
}

fn merge_grok_models(cache_models: Vec<ModelInfo>, cli_models: Vec<ModelInfo>) -> Vec<ModelInfo> {
    let mut seen: HashSet<String> = HashSet::new();
    let mut out = Vec::new();
    for m in cache_models {
        if seen.insert(m.id.clone()) {
            out.push(m);
        }
    }
    for m in cli_models {
        if seen.insert(m.id.clone()) {
            out.push(m);
        }
    }
    out
}

async fn fetch_grok_cli_models(bin_path: &Path, refresh: bool) -> GrokCliModelsInfo {
    let home_dir = get_grok_home();
    let now = now_ms();
    if !refresh {
        if let Ok(c) = caches().lock() {
            if let Some(ref info) = c.cli_info {
                if c.cli_bin.as_deref() == Some(bin_path)
                    && c.cli_home.as_deref() == Some(&home_dir)
                    && now.saturating_sub(c.cli_ts) < CACHE_TTL_MS
                {
                    return info.clone();
                }
            }
        }
    }

    let env = build_child_env(None);
    let mod_res = exec_file_quick(
        &bin_path.to_string_lossy(),
        &["models"],
        None,
        8000,
        Some(&env),
        None,
    )
    .await;
    let combined = format!("{}\n{}", mod_res.stdout, mod_res.stderr);
    let mut info = parse_grok_models_cli_output(&combined);
    info.cli_ok = mod_res.ok;
    if !mod_res.ok {
        let stderr_trim = mod_res.stderr.trim();
        info.cli_error = mod_res.error.clone().or_else(|| {
            if !stderr_trim.is_empty() {
                Some(stderr_trim.to_string())
            } else {
                Some("Failed to query grok models".to_string())
            }
        });
    } else if let Ok(mut c) = caches().lock() {
        c.cli_ts = now;
        c.cli_bin = Some(bin_path.to_path_buf());
        c.cli_home = Some(home_dir);
        c.cli_info = Some(info.clone());
    }
    info
}

pub fn resolve_grok_target_model(req: &AgentRunRequest, config: &BridgeConfig) -> String {
    let real_grok_home = req
        .env
        .as_ref()
        .and_then(|e| e.get("GROK_HOME"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(get_grok_home);
    let (def_model, _) = read_grok_config(&real_grok_home);
    let cached = read_grok_models_cache(&real_grok_home);
    let fallback_model = cached
        .iter()
        .find(|m| !m.hidden)
        .map(|m| m.id.clone())
        .unwrap_or_else(|| "grok-4.7".to_string());
    req.model
        .clone()
        .or_else(|| config.backends.grok.default_model.clone())
        .or(def_model)
        .unwrap_or(fallback_model)
}

pub fn prepare_grok_context_profile(
    req: &AgentRunRequest,
    config: &BridgeConfig,
    tokens: u64,
) -> Result<(String, u64, PathBuf), String> {
    let real_grok_home = req
        .env
        .as_ref()
        .and_then(|e| e.get("GROK_HOME"))
        .filter(|s| !s.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(get_grok_home);
    let target_model = resolve_grok_target_model(req, config);
    let overlay_dir =
        create_grok_config_overlay(&real_grok_home, &target_model, tokens).map_err(|e| e.to_string())?;
    Ok((target_model, tokens, overlay_dir))
}

pub struct GrokBackend;

impl CodingBackend for GrokBackend {
    fn id(&self) -> &'static str {
        "grok"
    }

    fn display_name(&self) -> &'static str {
        "Grok CLI"
    }

    fn capabilities(&self) -> Capabilities {
        grok_capabilities()
    }

    fn resolve_bin(&self, config: &BridgeConfig) -> Option<PathBuf> {
        resolve_binary(
            &["grok", "grok-cli"],
            Some("AGENT_CONNECT_GROK_BIN"),
            config.backends.grok.bin_path.as_deref(),
        )
    }

    fn detect<'a>(&'a self, config: &'a BridgeConfig) -> BoxFuture<'a, BackendInfo> {
        Box::pin(async move {
            let bin_path = self.resolve_bin(config);
            let grok_home = get_grok_home();
            let (cfg_model, cfg_effort) = read_grok_config(&grok_home);
            let cached_models = read_grok_models_cache(&grok_home);
            let mut version = bin_path
                .as_ref()
                .and_then(|bp| caches().lock().ok()?.versions.get(bp).cloned());
            let mut cli_info = GrokCliModelsInfo {
                cli_ok: true,
                ..Default::default()
            };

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
                let (v, mi) = tokio::join!(ver_fut, fetch_grok_cli_models(bp, false));
                version = v;
                cli_info = mi;
            }

            let merged = merge_grok_models(cached_models.clone(), cli_info.models.clone());
            let authenticated = bin_path.is_some()
                && !cli_info.unauthenticated
                && (cli_info.cli_ok || !cached_models.is_empty());

            let auth_note = if bin_path.is_none() {
                "Grok CLI binary not found".to_string()
            } else if cli_info.unauthenticated {
                "Grok CLI is not authenticated. Run 'grok login' in terminal to sign in."
                    .to_string()
            } else if !cli_info.cli_ok && cached_models.is_empty() {
                format!(
                    "Grok CLI check failed: {}",
                    cli_info.cli_error.as_deref().unwrap_or("unknown error")
                )
            } else {
                "Authenticated".to_string()
            };

            let default_model = config
                .backends
                .grok
                .default_model
                .clone()
                .or(cfg_model)
                .or(cli_info.default_model);

            BackendInfo {
                id: self.id().to_string(),
                display_name: self.display_name().to_string(),
                installed: bin_path.is_some(),
                bin_path: bin_path.map(|p| p.to_string_lossy().into_owned()),
                version,
                authenticated,
                auth_note,
                default_model,
                default_reasoning_effort: cfg_effort,
                model_count: merged.iter().filter(|m| !m.hidden).count(),
                total_model_count: merged.len(),
                agents: None,
                capabilities: grok_capabilities(),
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
            let bin_path = self.resolve_bin(config);
            let grok_home = get_grok_home();
            let (cfg_model, _) = read_grok_config(&grok_home);
            let cached = read_grok_models_cache(&grok_home);
            let cli_info = if let Some(ref bp) = bin_path {
                fetch_grok_cli_models(bp, refresh).await
            } else {
                GrokCliModelsInfo::default()
            };
            let merged = merge_grok_models(cached, cli_info.models);
            let default_model = config
                .backends
                .grok
                .default_model
                .clone()
                .or(cfg_model)
                .or(cli_info.default_model);

            ModelsListResult {
                backend: self.id().to_string(),
                default_model,
                authenticated: Some(!cli_info.unauthenticated),
                models: filter_models(merged, include_hidden, query, provider),
                agents: None,
                source: grok_home
                    .join("models_cache.json")
                    .to_string_lossy()
                    .into_owned(),
            }
        })
    }

    fn supports_live_session(&self, req: &AgentRunRequest, config: &BridgeConfig) -> bool {
        let perm = normalize_permission_mode(
            req.permission_mode.as_deref(),
            &config.default_permission_mode,
        );
        if perm == "read_only" {
            return false;
        }
        if req.fork.unwrap_or(false) || req.output_schema.is_some() {
            return false;
        }
        if req.allowed_tools.as_ref().is_some_and(|v| !v.is_empty())
            || req.disallowed_tools.as_ref().is_some_and(|v| !v.is_empty())
        {
            return false;
        }
        if req.max_turns.is_some() {
            return false;
        }
        if req.system_prompt.as_deref().is_some_and(|s| !s.is_empty())
            || req.agent_profile.as_deref().is_some_and(|s| !s.is_empty())
        {
            return false;
        }
        if req.extra_args.as_ref().is_some_and(|v| !v.is_empty())
            || !config.backends.grok.extra_args.is_empty()
        {
            return false;
        }
        true
    }

    fn validate_live_session(
        &self,
        req: &AgentRunRequest,
        config: &BridgeConfig,
    ) -> Result<(), String> {
        let perm = normalize_permission_mode(
            req.permission_mode.as_deref(),
            &config.default_permission_mode,
        );
        if perm == "read_only" {
            return Err(
                "Grok live ACP transport does not support read_only sandbox enforcement; use transport='auto' or transport='cli' for read_only runs."
                    .to_string(),
            );
        }
        Ok(())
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
                .ok_or_else(|| "grok binary not found in PATH or ~/.grok/bin".to_string())?;
            let perm = normalize_permission_mode(
                req.permission_mode.as_deref(),
                &config.default_permission_mode,
            );
            let context_tokens = parse_context_window(req.context_window.as_ref())?;
            let cwd_str = req.cwd.as_deref().unwrap_or(".");
            let cwd = PathBuf::from(cwd_str);
            let mut cleanup = Vec::new();

            let mut prompt_content = req.prompt.clone();
            if let Some(ref files) = req.files {
                if !files.is_empty() {
                    prompt_content.push_str("\n\nReferenced files:\n");
                    for f in files {
                        prompt_content.push_str(&format!("- {f}\n"));
                    }
                    if prompt_content.ends_with('\n') {
                        prompt_content.pop();
                    }
                }
            }

            let prompt_file = match create_temp_file("grok-prompt", "prompt.md", &prompt_content) {
                Ok((dir, fp)) => {
                    cleanup.push(dir);
                    fp
                }
                Err(e) => {
                    cleanup_paths(&cleanup);
                    return Err(e.to_string());
                }
            };

            let mut args = vec![
                "--prompt-file".to_string(),
                prompt_file.to_string_lossy().into_owned(),
                "--cwd".to_string(),
                cwd_str.to_string(),
                "--output-format".to_string(),
                "streaming-json".to_string(),
            ];

            if let Some(ref sid) = req.session_id {
                args.push("-r".to_string());
                args.push(sid.clone());
                if req.fork.unwrap_or(false) {
                    args.push("--fork-session".to_string());
                }
            } else if let Some(ref nsid) = req.named_session_id {
                args.push("-s".to_string());
                args.push(nsid.clone());
            }

            if let Some(m) = req
                .model
                .as_deref()
                .or(config.backends.grok.default_model.as_deref())
            {
                args.push("-m".to_string());
                args.push(m.to_string());
            }

            let mut extra_env = req.env.clone().unwrap_or_default();
            if let Some(toks) = context_tokens {
                match prepare_grok_context_profile(req, config, toks) {
                    Ok((_, _, overlay_dir)) => {
                        extra_env.insert(
                            "GROK_HOME".to_string(),
                            overlay_dir.to_string_lossy().into_owned(),
                        );
                        cleanup.push(overlay_dir);
                    }
                    Err(e) => {
                        cleanup_paths(&cleanup);
                        return Err(e);
                    }
                }
            }

            if let Some(ref eff) = req.reasoning_effort {
                if !eff.is_empty() {
                    args.push("--reasoning-effort".to_string());
                    args.push(eff.clone());
                }
            }
            if let Some(ref prof) = req.agent_profile {
                if !prof.is_empty() {
                    args.push("--agent".to_string());
                    args.push(prof.clone());
                }
            }
            if let Some(ref sp) = req.system_prompt {
                if !sp.is_empty() {
                    args.push("--system-prompt".to_string());
                    args.push(sp.clone());
                }
            }
            if let Some(ref role) = req.role {
                if !role.is_empty() {
                    args.push("--rules".to_string());
                    args.push(format!(
                        "Your assigned role in this multi-agent session: {role}"
                    ));
                }
            }

            let mut combined_extra = Vec::new();
            combined_extra.extend(config.backends.grok.extra_args.iter().cloned());
            if let Some(ref extra) = req.extra_args {
                combined_extra.extend(extra.iter().cloned());
            }

            let has_extra_perm_or_plan = combined_extra.iter().any(|a| {
                a == "--permission-mode"
                    || a.starts_with("--permission-mode=")
                    || a == "--no-plan"
                    || a == "--plan"
            });

            let mut disallowed: Vec<String> = Vec::new();
            if perm == "read_only" {
                args.extend([
                    "--sandbox".into(),
                    "read-only".into(),
                    "--permission-mode".into(),
                    "auto".into(),
                    "--always-approve".into(),
                    "--no-plan".into(),
                ]);
                for t in [
                    "run_terminal_cmd",
                    "StrReplace",
                    "search_replace",
                    "write",
                    "Delete",
                    "monitor",
                    "workflow",
                    "scheduler_create",
                    "scheduler_delete",
                    "scheduler_list",
                    "enter_plan_mode",
                    "exit_plan_mode",
                ] {
                    disallowed.push(t.to_string());
                }
            } else {
                match perm.as_str() {
                    "workspace_write" => {
                        args.extend([
                            "--permission-mode".into(),
                            "acceptEdits".into(),
                            "--sandbox".into(),
                            "enabled".into(),
                            "--always-approve".into(),
                        ]);
                    }
                    "auto_approve" => {
                        args.extend([
                            "--permission-mode".into(),
                            "auto".into(),
                            "--always-approve".into(),
                        ]);
                    }
                    "full_access" => {
                        args.extend([
                            "--permission-mode".into(),
                            "bypassPermissions".into(),
                            "--always-approve".into(),
                        ]);
                    }
                    _ => {}
                }
                if !has_extra_perm_or_plan {
                    args.push("--no-plan".to_string());
                }
            }

            let allowed_set: HashSet<String> = req
                .allowed_tools
                .as_ref()
                .map(|v| v.iter().cloned().collect())
                .unwrap_or_default();
            for blocked in ["ask_user_question", "enter_plan_mode", "exit_plan_mode"] {
                if !allowed_set.contains(blocked) && !disallowed.iter().any(|d| d == blocked) {
                    disallowed.push(blocked.to_string());
                }
            }

            if let Some(ref allowed) = req.allowed_tools {
                if !allowed.is_empty() {
                    args.push("--tools".to_string());
                    args.push(allowed.join(","));
                }
            }
            if let Some(ref dis) = req.disallowed_tools {
                for t in dis {
                    if !disallowed.contains(t) {
                        disallowed.push(t.clone());
                    }
                }
            }
            if !disallowed.is_empty() {
                args.push("--disallowed-tools".to_string());
                args.push(disallowed.join(","));
            }

            if let Some(ref schema) = req.output_schema {
                let schema_str = match schema.as_str() {
                    Some(s) => s.to_string(),
                    None => serde_json::to_string(schema).unwrap_or_else(|_| schema.to_string()),
                };
                args.push("--json-schema".to_string());
                args.push(schema_str);
            }
            if let Some(mt) = req.max_turns {
                args.push("--max-turns".to_string());
                args.push(mt.to_string());
            }
            args.extend(combined_extra);

            Ok(BackendInvocation {
                bin,
                args,
                stdin_text: None,
                cwd,
                env: build_child_env(Some(&extra_env)),
                cleanup_paths: cleanup,
                output_file_path: None,
                parser_mode: "jsonl".to_string(),
            })
        })
    }

    fn create_output_parser(&self, _parser_mode: &str) -> Box<dyn OutputParser + Send> {
        Box::new(GrokOutputParser {
            session_id: None,
            stop_reason: None,
            request_id: None,
            text_chunks: Vec::new(),
            thought_chunks: Vec::new(),
            events: Vec::new(),
            raw_non_json_lines: Vec::new(),
            errors: Vec::new(),
            active_subagent_ids: HashSet::new(),
            subagent_text_buffer: Vec::new(),
            needs_text_separator: false,
            has_unresolved_error: false,
            saw_json_event: false,
            usage: None,
            live_text_preview: String::new(),
            live_reasoning_preview: String::new(),
        })
    }
}

pub struct GrokOutputParser {
    session_id: Option<String>,
    stop_reason: Option<String>,
    request_id: Option<String>,
    text_chunks: Vec<String>,
    thought_chunks: Vec<String>,
    events: Vec<AgentEvent>,
    raw_non_json_lines: Vec<String>,
    errors: Vec<String>,
    active_subagent_ids: HashSet<String>,
    subagent_text_buffer: Vec<String>,
    needs_text_separator: bool,
    has_unresolved_error: bool,
    saw_json_event: bool,
    usage: Option<Value>,
    live_text_preview: String,
    live_reasoning_preview: String,
}

impl GrokOutputParser {
    fn format_tool_call_summary(ev: &Value) -> String {
        let name = ev
            .get("toolName")
            .or_else(|| ev.get("title"))
            .or_else(|| ev.get("tool"))
            .or_else(|| ev.get("name"))
            .and_then(|v| v.as_str())
            .unwrap_or("tool")
            .trim();
        let mut detail = String::new();
        if let Some(raw_input) = ev.get("rawInput").and_then(|v| v.as_object()) {
            for k in [
                "target_file",
                "path",
                "file_path",
                "command",
                "pattern",
                "query",
                "description",
            ] {
                if let Some(raw) = raw_input.get(k).and_then(|v| v.as_str()) {
                    let s = raw.trim();
                    if !s.is_empty() {
                        let is_path_key = matches!(k, "target_file" | "path" | "file_path");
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
        }
        if detail.is_empty() {
            name.chars().take(180).collect()
        } else {
            format!("{name}: {detail}").chars().take(180).collect()
        }
    }
}

impl OutputParser for GrokOutputParser {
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

        if let Some(sid) = ev
            .get("sessionId")
            .or_else(|| ev.get("session_id"))
            .and_then(|v| v.as_str())
        {
            self.session_id = Some(sid.to_string());
        }

        let ev_type = ev.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if ev_type == "available_commands" {
            return;
        }

        if ev_type == "text" {
            if let Some(data) = ev.get("data").and_then(|v| v.as_str()) {
                if !self.active_subagent_ids.is_empty() {
                    self.subagent_text_buffer.push(data.to_string());
                    return;
                }
                if self.needs_text_separator && !self.text_chunks.is_empty() && !data.is_empty() {
                    let prev_ends_ws = self
                        .text_chunks
                        .last()
                        .and_then(|p| p.chars().last())
                        .is_some_and(char::is_whitespace);
                    let next_starts_ws = data.chars().next().is_some_and(char::is_whitespace);
                    if !prev_ends_ws && !next_starts_ws {
                        self.text_chunks.push("\n\n".to_string());
                        append_rolling_tail_in_place(&mut self.live_text_preview, "\n\n", 4096);
                    }
                }
                self.needs_text_separator = false;
                self.text_chunks.push(data.to_string());
                append_rolling_tail_in_place(&mut self.live_text_preview, data, 4096);
                if !data.trim().is_empty() {
                    self.has_unresolved_error = false;
                }
                return;
            }
        }

        if ev_type == "thought" {
            if let Some(data) = ev.get("data").and_then(|v| v.as_str()) {
                if !self.text_chunks.is_empty() {
                    self.needs_text_separator = true;
                }
                self.thought_chunks.push(data.to_string());
                append_rolling_tail_in_place(&mut self.live_reasoning_preview, data, 4096);
                let now = now_iso();
                if let Some(last_ev) = self.events.last_mut().filter(|e| e.event_type == "thought") {
                    append_rolling_tail_in_place(&mut last_ev.summary, data, 180);
                    last_ev.timestamp = now;
                } else {
                    push_bounded_event(
                        &mut self.events,
                        AgentEvent {
                            event_type: "thought".to_string(),
                            summary: data.chars().take(180).collect(),
                            timestamp: now,
                        },
                        300,
                    );
                }
                return;
            }
        }

        if ev_type == "usage" {
            if let Some(u) = ev.get("usage").filter(|v| v.is_object()) {
                self.usage = Some(u.clone());
            }
            return;
        }

        if ev_type == "tool_call" {
            if !self.text_chunks.is_empty() {
                self.needs_text_separator = true;
            }
            let tool_name = ev
                .get("toolName")
                .or_else(|| ev.get("title"))
                .or_else(|| ev.get("tool"))
                .or_else(|| ev.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            if (tool_name == "spawn_subagent" || tool_name == "task")
                && ev
                    .get("rawInput")
                    .and_then(|ri| ri.get("run_in_background"))
                    .and_then(|v| v.as_bool())
                    != Some(true)
            {
                if let Some(tcid) = ev.get("toolCallId").and_then(|v| v.as_str()) {
                    self.active_subagent_ids.insert(tcid.to_string());
                }
            }
            let summary = Self::format_tool_call_summary(&ev);
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: "tool_call".to_string(),
                    summary,
                    timestamp: now_iso(),
                },
                300,
            );
            return;
        }

        if ev_type == "tool_call_update" {
            let status = ev.get("status").and_then(|v| v.as_str()).unwrap_or("");
            if let Some(tcid) = ev.get("toolCallId").and_then(|v| v.as_str()) {
                if self.active_subagent_ids.contains(tcid)
                    && (matches!(status, "completed" | "failed" | "error")
                        || ev
                            .get("rawOutput")
                            .and_then(|r| r.get("type"))
                            .and_then(|v| v.as_str())
                            == Some("SubagentCompleted"))
                {
                    self.active_subagent_ids.remove(tcid);
                    if self.active_subagent_ids.is_empty() {
                        self.subagent_text_buffer.clear();
                    }
                    if !self.text_chunks.is_empty() {
                        self.needs_text_separator = true;
                    }
                }
            }
            if status == "failed" || status == "error" {
                let s: String = format!("{} ({status})", Self::format_tool_call_summary(&ev))
                    .chars()
                    .take(180)
                    .collect();
                push_bounded_event(
                    &mut self.events,
                    AgentEvent {
                        event_type: "tool_call_update".to_string(),
                        summary: s,
                        timestamp: now_iso(),
                    },
                    300,
                );
            }
            return;
        }

        if ev_type == "end" {
            self.stop_reason = Some(
                ev.get("stopReason")
                    .and_then(|v| v.as_str())
                    .unwrap_or("EndTurn")
                    .to_string(),
            );
            self.request_id = ev
                .get("requestId")
                .and_then(|v| v.as_str())
                .map(str::to_string);
            if ev.get("usage").is_some()
                || ev.get("total_cost_usd").is_some()
                || ev.get("num_turns").is_some()
            {
                let mut map = self
                    .usage
                    .as_ref()
                    .and_then(|v| v.as_object())
                    .cloned()
                    .unwrap_or_default();
                if let Some(u) = ev.get("usage").and_then(|v| v.as_object()) {
                    for (k, v) in u {
                        map.insert(k.clone(), v.clone());
                    }
                }
                if let Some(c) = ev.get("total_cost_usd") {
                    map.insert("cost".to_string(), c.clone());
                }
                if let Some(nt) = ev.get("num_turns") {
                    map.insert("num_turns".to_string(), nt.clone());
                }
                self.usage = Some(Value::Object(map));
            }
            let sr = self.stop_reason.as_deref().unwrap_or("");
            if matches!(
                sr.to_ascii_lowercase().as_str(),
                "end_turn" | "endturn" | "stop"
            ) && !self.text_chunks.join("").trim().is_empty()
            {
                self.has_unresolved_error = false;
            }
            return;
        }

        if ev_type == "error" || ev.get("error").is_some_and(|v| !v.is_null()) {
            let msg = ev
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .or_else(|| {
                    ev.get("error").and_then(|e| {
                        e.as_str()
                            .map(str::to_string)
                            .or_else(|| e.get("message").and_then(|m| m.as_str()).map(str::to_string))
                    })
                })
                .unwrap_or_else(|| ev.to_string());
            self.errors.push(msg.clone());
            self.has_unresolved_error = true;
            push_bounded_event(
                &mut self.events,
                AgentEvent {
                    event_type: "error".to_string(),
                    summary: msg.chars().take(200).collect(),
                    timestamp: now_iso(),
                },
                300,
            );
            return;
        }

        if let Some(d) = ev
            .get("delta")
            .or_else(|| ev.get("text"))
            .and_then(|v| v.as_str())
        {
            if self.active_subagent_ids.is_empty() {
                self.text_chunks.push(d.to_string());
                append_rolling_tail_in_place(&mut self.live_text_preview, d, 4096);
                if !d.trim().is_empty() {
                    self.has_unresolved_error = false;
                }
            }
        } else if let Some(msg_arr) = ev
            .get("message")
            .and_then(|m| m.get("content"))
            .and_then(|v| v.as_array())
        {
            for part in msg_arr {
                if part.get("type").and_then(|v| v.as_str()) == Some("text") {
                    if let Some(t) = part.get("text").and_then(|v| v.as_str()) {
                        self.text_chunks.push(t.to_string());
                        append_rolling_tail_in_place(&mut self.live_text_preview, t, 4096);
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
        if text.is_empty() && !self.subagent_text_buffer.is_empty() {
            text = self.subagent_text_buffer.join("").trim().to_string();
        }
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

        let perm_err_line = stderr
            .lines()
            .map(str::trim)
            .find(|l| l.to_ascii_lowercase().contains("permission required"))
            .map(str::to_string);

        let non_zero = exit_code != Some(0);
        let mut fatal_error = if non_zero {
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

        let mut stop_reason = self.stop_reason.clone().unwrap_or_else(|| {
            if exit_code == Some(0) && fatal_error.is_none() {
                "EndTurn".to_string()
            } else {
                "Error".to_string()
            }
        });

        if let Some(pline) = perm_err_line {
            stop_reason = "PermissionRequired".to_string();
            if fatal_error.is_none() {
                fatal_error = Some(pline);
            }
        }

        ParsedCliOutput {
            text,
            reasoning: self.thought_chunks.join("").trim().to_string(),
            session_id: self.session_id.clone(),
            usage: self.usage.clone(),
            stop_reason,
            error: fatal_error,
            events: self.events.clone(),
        }
    }
}
