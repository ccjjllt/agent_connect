use crate::backends::BackendRegistry;
use crate::config::BridgeConfig;
use crate::core::daemon_pool::DaemonPool;
use crate::core::store::{AgentStore, SummarizeOptions};
use crate::utils::paths::get_current_rss_kb;
use serde_json::{json, Value};

pub fn build_resource_list() -> Vec<Value> {
    vec![
        json!({
            "uri": "bridge://status",
            "name": "Bridge Status",
            "description": "Live status of Agent Connect backends, shared multiplexed daemons, configuration, and running subagents.",
            "mimeType": "application/json",
        }),
        json!({
            "uri": "bridge://agents",
            "name": "Agents Roster",
            "description": "List of recent and active multi-agent subagent instances.",
            "mimeType": "application/json",
        }),
    ]
}

pub fn build_resource_templates() -> Vec<Value> {
    vec![json!({
        "uriTemplate": "bridge://agents/{agent_id}",
        "name": "Agent Detail",
        "description": "Detailed record, turn history, and events for a specific agent_id.",
        "mimeType": "application/json",
    })]
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (
                (bytes[i + 1] as char).to_digit(16),
                (bytes[i + 2] as char).to_digit(16),
            ) {
                out.push(((h << 4) | l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub async fn read_resource(
    uri: &str,
    registry: &BackendRegistry,
    store: &AgentStore,
    daemon_pool: &DaemonPool,
    config: &BridgeConfig,
) -> Result<Value, String> {
    if uri == "bridge://status" {
        let backends = registry.list_backends(config).await;
        let daemon_stats = daemon_pool.stats();
        let rss_kb = get_current_rss_kb();
        let status_json = json!({
            "server": "agent-connect",
            "version": env!("CARGO_PKG_VERSION"),
            "runtime": "rust",
            "pid": store.host_pid(),
            "owner_pid": store.owner_pid(),
            "rss_kb": rss_kb,
            "running_agents": store.running_count(),
            "queued_agents": store.queued_count(),
            "awaiting_input_agents": store.awaiting_input_count(),
            "stored_agents": store.total_count(),
            "shared_daemons": daemon_stats,
            "default_permission_mode": config.default_permission_mode,
            "default_transport": config.default_transport,
            "live_session_idle_ms": config.live_session_idle_ms,
            "default_timeout_ms": config.default_timeout_ms,
            "default_wait_timeout_ms": config.default_wait_timeout_ms,
            "max_concurrency": config.max_concurrency,
            "backends": backends,
        });
        let text = serde_json::to_string_pretty(&status_json).unwrap_or_default();
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": text,
            }]
        }));
    }

    if uri == "bridge://agents" {
        let items: Vec<Value> = store
            .list(None, None, None, 50)
            .iter()
            .map(|r| {
                store.summarize(
                    r,
                    SummarizeOptions {
                        compact: true,
                        ..Default::default()
                    },
                )
            })
            .collect();
        let text = serde_json::to_string_pretty(&json!({ "agents": items })).unwrap_or_default();
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": text,
            }]
        }));
    }

    if let Some(rest) = uri.strip_prefix("bridge://agents/") {
        let agent_id = percent_decode(rest);
        let rec = store
            .get(&agent_id)
            .ok_or_else(|| format!("Resource not found: {uri}"))?;
        let detail = store.summarize(
            &rec,
            SummarizeOptions {
                max_output_chars: config.max_response_chars,
                include_events: true,
                include_turns: true,
                compact: false,
            },
        );
        let text = serde_json::to_string_pretty(&detail).unwrap_or_default();
        return Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": text,
            }]
        }));
    }

    Err(format!("Unknown resource URI: {uri}"))
}
