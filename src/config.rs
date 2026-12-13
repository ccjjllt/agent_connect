use crate::utils::paths::get_agent_connect_home;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendConfig {
    #[serde(default)]
    pub bin_path: Option<String>,
    #[serde(default)]
    pub default_model: Option<String>,
    #[serde(default)]
    pub extra_args: Vec<String>,
    #[serde(default)]
    pub standalone: Option<bool>,
}

impl Default for BackendConfig {
    fn default() -> Self {
        Self {
            bin_path: None,
            default_model: None,
            extra_args: Vec::new(),
            standalone: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BackendsConfig {
    #[serde(default)]
    pub codex: BackendConfig,
    #[serde(default = "default_opencode_backend_config")]
    pub opencode: BackendConfig,
    #[serde(default)]
    pub grok: BackendConfig,
}

fn default_opencode_backend_config() -> BackendConfig {
    BackendConfig {
        bin_path: None,
        default_model: None,
        extra_args: Vec::new(),
        standalone: Some(false),
    }
}

impl Default for BackendsConfig {
    fn default() -> Self {
        Self {
            codex: BackendConfig::default(),
            opencode: default_opencode_backend_config(),
            grok: BackendConfig::default(),
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct BridgeConfig {
    pub default_timeout_ms: u64,
    pub default_wait_timeout_ms: u64,
    pub default_transport: String,
    pub live_session_idle_ms: u64,
    pub max_concurrency: usize,
    pub max_stored_agents: usize,
    pub max_event_buffer: usize,
    pub max_response_chars: usize,
    pub default_permission_mode: String,
    pub backends: BackendsConfig,
}

impl Default for BridgeConfig {
    fn default() -> Self {
        Self {
            default_timeout_ms: 0,
            default_wait_timeout_ms: 120_000,
            default_transport: "auto".to_string(),
            live_session_idle_ms: 900_000,
            max_concurrency: 4,
            max_stored_agents: 200,
            max_event_buffer: 200,
            max_response_chars: 40_000,
            default_permission_mode: "auto_approve".to_string(),
            backends: BackendsConfig::default(),
        }
    }
}

impl BridgeConfig {
    pub fn backend_config(&self, backend_id: &str) -> &BackendConfig {
        match backend_id {
            "codex" => &self.backends.codex,
            "opencode" => &self.backends.opencode,
            "grok" => &self.backends.grok,
            _ => &self.backends.codex,
        }
    }

    pub fn backend_config_mut(&mut self, backend_id: &str) -> Option<&mut BackendConfig> {
        match backend_id {
            "codex" => Some(&mut self.backends.codex),
            "opencode" => Some(&mut self.backends.opencode),
            "grok" => Some(&mut self.backends.grok),
            _ => None,
        }
    }

    fn apply_partial(&mut self, p: PartialBridgeConfig) {
        if let Some(v) = p.default_timeout_ms {
            self.default_timeout_ms = v;
        }
        if let Some(v) = p.default_wait_timeout_ms {
            self.default_wait_timeout_ms = v;
        }
        if let Some(v) = p.default_transport {
            self.default_transport = v;
        }
        if let Some(v) = p.live_session_idle_ms {
            self.live_session_idle_ms = v;
        }
        if let Some(v) = p.max_concurrency {
            self.max_concurrency = v;
        }
        if let Some(v) = p.max_stored_agents {
            self.max_stored_agents = v;
        }
        if let Some(v) = p.max_event_buffer {
            self.max_event_buffer = v;
        }
        if let Some(v) = p.max_response_chars {
            self.max_response_chars = v;
        }
        if let Some(v) = p.default_permission_mode {
            self.default_permission_mode = v;
        }
        if let Some(backends) = p.backends {
            if let Some(c) = backends.codex {
                merge_backend(&mut self.backends.codex, c);
            }
            if let Some(o) = backends.opencode {
                merge_backend(&mut self.backends.opencode, o);
            }
            if let Some(g) = backends.grok {
                merge_backend(&mut self.backends.grok, g);
            }
        }
    }
}

fn merge_backend(base: &mut BackendConfig, over: PartialBackendConfig) {
    if over.bin_path.is_some() {
        base.bin_path = over.bin_path;
    }
    if over.default_model.is_some() {
        base.default_model = over.default_model;
    }
    if let Some(args) = over.extra_args {
        base.extra_args = args;
    }
    if over.standalone.is_some() {
        base.standalone = over.standalone;
    }
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialBackendConfig {
    bin_path: Option<String>,
    default_model: Option<String>,
    extra_args: Option<Vec<String>>,
    standalone: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialBackendsConfig {
    codex: Option<PartialBackendConfig>,
    opencode: Option<PartialBackendConfig>,
    grok: Option<PartialBackendConfig>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PartialBridgeConfig {
    default_timeout_ms: Option<u64>,
    default_wait_timeout_ms: Option<u64>,
    default_transport: Option<String>,
    live_session_idle_ms: Option<u64>,
    max_concurrency: Option<usize>,
    max_stored_agents: Option<usize>,
    max_event_buffer: Option<usize>,
    max_response_chars: Option<usize>,
    default_permission_mode: Option<String>,
    backends: Option<PartialBackendsConfig>,
}

fn read_partial_if_exists(path: &Path) -> Option<PartialBridgeConfig> {
    let raw = fs::read_to_string(path).ok()?;
    serde_json::from_str::<PartialBridgeConfig>(&raw).ok()
}

pub fn load_config(cwd: Option<&Path>) -> BridgeConfig {
    let mut cfg = BridgeConfig::default();
    let global_path = get_agent_connect_home().join("config.json");
    if let Some(partial) = read_partial_if_exists(&global_path) {
        cfg.apply_partial(partial);
    }
    if let Some(dir) = cwd {
        let project_path = dir.join(".agent-connect.json");
        if let Some(partial) = read_partial_if_exists(&project_path) {
            cfg.apply_partial(partial);
        }
    }
    cfg
}
