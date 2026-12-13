pub mod backends;
pub mod cli;
pub mod config;
pub mod core;
pub mod mcp;
pub mod utils;

use crate::backends::BackendRegistry;
use crate::config::{load_config, BridgeConfig};
use crate::core::orchestrator::Orchestrator;
use crate::core::runner::AgentRunner;
use crate::core::store::AgentStore;
use std::path::PathBuf;
use std::sync::Arc;

#[derive(Clone)]
pub struct BridgeContext {
    pub config: Arc<BridgeConfig>,
    pub registry: BackendRegistry,
    pub store: AgentStore,
    pub runner: AgentRunner,
    pub orchestrator: Orchestrator,
}

impl BridgeContext {
    pub fn new(
        cwd: Option<&std::path::Path>,
        registry: Option<BackendRegistry>,
        store_path: Option<PathBuf>,
        config_override: Option<BridgeConfig>,
    ) -> Self {
        let cfg = Arc::new(config_override.unwrap_or_else(|| load_config(cwd)));
        let reg = registry.unwrap_or_default();
        let store = AgentStore::new(store_path, cfg.max_stored_agents, cfg.max_event_buffer);
        let runner = AgentRunner::new(reg.clone(), store.clone(), Arc::clone(&cfg));
        let orchestrator = Orchestrator::new(runner.clone(), store.clone(), Arc::clone(&cfg));
        Self {
            config: cfg,
            registry: reg,
            store,
            runner,
            orchestrator,
        }
    }
}
