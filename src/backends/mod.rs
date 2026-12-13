pub mod codex;
pub mod grok;
pub mod opencode;

use crate::config::BridgeConfig;
use crate::core::store::BoxFuture;
use crate::core::types::{
    AgentEvent, AgentRunRequest, BackendInfo, Capabilities, ModelsListResult,
};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Debug, Clone)]
pub struct BackendInvocation {
    pub bin: PathBuf,
    pub args: Vec<String>,
    pub stdin_text: Option<String>,
    pub cwd: PathBuf,
    pub env: HashMap<String, String>,
    pub cleanup_paths: Vec<PathBuf>,
    pub output_file_path: Option<PathBuf>,
    pub parser_mode: String,
}

#[derive(Debug, Clone, Default)]
pub struct ParsedCliOutput {
    pub text: String,
    pub reasoning: String,
    pub session_id: Option<String>,
    pub usage: Option<Value>,
    pub stop_reason: String,
    pub error: Option<String>,
    pub events: Vec<AgentEvent>,
}

pub trait OutputParser: Send {
    fn feed_line(&mut self, line: &str);
    fn get_live_session_id(&self) -> Option<&str>;
    fn get_live_events(&self) -> &[AgentEvent];
    fn get_live_text(&self) -> String;
    fn get_live_reasoning(&self) -> String;
    fn finalize(
        &mut self,
        stdout: &str,
        stderr: &str,
        exit_code: Option<i32>,
        output_file_text: &str,
    ) -> ParsedCliOutput;
}

pub trait CodingBackend: Send + Sync {
    fn id(&self) -> &'static str;
    fn display_name(&self) -> &'static str;
    fn capabilities(&self) -> Capabilities;
    fn resolve_bin(&self, config: &BridgeConfig) -> Option<PathBuf>;

    fn detect<'a>(&'a self, config: &'a BridgeConfig) -> BoxFuture<'a, BackendInfo>;

    fn list_models<'a>(
        &'a self,
        config: &'a BridgeConfig,
        include_hidden: bool,
        query: Option<&'a str>,
        provider: Option<&'a str>,
        refresh: bool,
    ) -> BoxFuture<'a, ModelsListResult>;

    fn supports_live_session(&self, req: &AgentRunRequest, config: &BridgeConfig) -> bool;

    fn validate_live_session(&self, _req: &AgentRunRequest, _config: &BridgeConfig) -> Result<(), String> {
        Ok(())
    }

    fn build_invocation<'a>(
        &'a self,
        req: &'a AgentRunRequest,
        config: &'a BridgeConfig,
        is_git_repo_override: Option<bool>,
    ) -> BoxFuture<'a, Result<BackendInvocation, String>>;

    fn create_output_parser(&self, parser_mode: &str) -> Box<dyn OutputParser + Send>;
}

#[derive(Clone)]
pub struct BackendRegistry {
    backends: HashMap<&'static str, Arc<dyn CodingBackend>>,
    order: Vec<&'static str>,
}

impl Default for BackendRegistry {
    fn default() -> Self {
        Self::new_default()
    }
}

impl BackendRegistry {
    pub fn new_default() -> Self {
        Self::from_backends(vec![
            Arc::new(codex::CodexBackend),
            Arc::new(opencode::OpencodeBackend),
            Arc::new(grok::GrokBackend),
        ])
    }

    pub fn from_backends(list: Vec<Arc<dyn CodingBackend>>) -> Self {
        let mut backends = HashMap::new();
        let mut order = Vec::new();
        for b in list {
            let id = b.id();
            if !backends.contains_key(id) {
                order.push(id);
            }
            backends.insert(id, b);
        }
        Self { backends, order }
    }

    pub fn normalize_id(&self, name: &str) -> Option<&'static str> {
        let key = name.trim().to_ascii_lowercase();
        match key.as_str() {
            "codex" | "codex-cli" | "openai-codex" => Some("codex"),
            "opencode" | "open-code" | "oc" => Some("opencode"),
            "grok" | "grok-cli" => Some("grok"),
            _ => None,
        }
    }

    pub fn get(&self, name: &str) -> Result<Arc<dyn CodingBackend>, String> {
        let norm = self.normalize_id(name).ok_or_else(|| {
            format!("Unknown backend: '{name}'. Expected 'codex', 'opencode', or 'grok'.")
        })?;
        self.backends
            .get(norm)
            .cloned()
            .ok_or_else(|| format!("Backend '{norm}' is not registered"))
    }

    pub fn ids(&self) -> &[&'static str] {
        &self.order
    }

    pub async fn list_backends(&self, config: &BridgeConfig) -> Vec<BackendInfo> {
        let mut futs = Vec::new();
        for id in &self.order {
            if let Some(b) = self.backends.get(id) {
                let b_clone = Arc::clone(b);
                futs.push(async move { b_clone.detect(config).await });
            }
        }
        let mut results = Vec::with_capacity(futs.len());
        let mut handles = Vec::new();
        for f in futs {
            // Note: config lifetime is tied to &config, so poll sequentially or join_all via manual future?
            // Sequential only if awaited one-by-one; to run in parallel cleanly without async-trait lifetime issues,
            // run futures directly using futures or tokio::join on fixed 3 OR simple inline loop for 1-3 items.
            handles.push(f);
        }
        if handles.len() == 3 {
            let mut it = handles.into_iter();
            let (f0, f1, f2) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
            let (r0, r1, r2) = tokio::join!(f0, f1, f2);
            results.push(r0);
            results.push(r1);
            results.push(r2);
        } else {
            for f in handles {
                results.push(f.await);
            }
        }
        results
    }

    pub async fn list_models(
        &self,
        config: &BridgeConfig,
        backend: &str,
        include_hidden: bool,
        query: Option<&str>,
        provider: Option<&str>,
        refresh: bool,
    ) -> Result<Value, String> {
        if backend.is_empty() || backend.eq_ignore_ascii_case("all") {
            let mut entries = Vec::new();
            let mut futs = Vec::new();
            for id in &self.order {
                if let Some(b) = self.backends.get(id) {
                    let b_clone = Arc::clone(b);
                    futs.push(async move {
                        b_clone
                            .list_models(config, include_hidden, query, provider, refresh)
                            .await
                    });
                }
            }
            if futs.len() == 3 {
                let mut it = futs.into_iter();
                let (f0, f1, f2) = (it.next().unwrap(), it.next().unwrap(), it.next().unwrap());
                let (r0, r1, r2) = tokio::join!(f0, f1, f2);
                entries.push(r0);
                entries.push(r1);
                entries.push(r2);
            } else {
                for f in futs {
                    entries.push(f.await);
                }
            }
            return Ok(json!({ "backends": entries }));
        }

        let b = self.get(backend)?;
        let res = b
            .list_models(config, include_hidden, query, provider, refresh)
            .await;
        Ok(serde_json::to_value(res).unwrap_or(Value::Null))
    }
}
