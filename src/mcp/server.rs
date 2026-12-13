use crate::backends::BackendRegistry;
use crate::config::BridgeConfig;
use crate::core::orchestrator::Orchestrator;
use crate::core::runner::AgentRunner;
use crate::core::store::AgentStore;
use crate::mcp::resources::{build_resource_list, build_resource_templates, read_resource};
use crate::mcp::tools::{build_tool_definitions, ToolDispatcher};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::sync::{mpsc, Notify};

const SUPPORTED_PROTOCOL_VERSIONS: [&str; 4] = [
    "2024-11-05",
    "2025-03-26",
    "2025-06-18",
    "2025-11-25",
];

pub fn server_instructions() -> &'static str {
    "Agent Connect (Rust) bridges Antigravity CLI to codex-cli, opencode, and grok-cli as shared multiplexed persistent live subagents.\n\
    1) For the closest experience to native Antigravity subagents (instant reactive wakeup, instant mid-turn steering via send_message, native workspace isolation, and question relay), launch `codex-agent`, `opencode-agent`, or `grok-agent` via `invoke_subagent`.\n\
    2) Or call MCP tools directly: list_backends / list_models to pick any model or reasoning_effort freely; transport='auto' multiplexes N sessions over shared warm RPC daemons (`turn/steer`, `_session/steering`, `_x.ai/interject`, `turn/interrupt`, `requestUserInput`).\n\
    3) Execution has NO hard timeout cap by default (timeout_ms: 0) so deep models run freely to completion—do NOT set timeout_ms unless explicitly asked.\n\
    4) Long calls return still_running: true (or wait_timed_out: true) after wait_timeout_ms (default 120s) only to stay under MCP RPC deadlines; keep calling wait_agents (or run `agent-connect wait <agent_id>`) until completion. If status='awaiting_input', relay pending_input and reply via send_to_agent.\n\
    5) Use send_to_agent with delivery='auto'|'steer'|'queue'|'interrupt' to converse with running or idle agents, and manage_agents ('interrupt', 'close_session', 'cancel') for lifecycle control."
}

#[derive(Clone)]
struct InFlightReq {
    cancelled: Arc<AtomicBool>,
    notify: Arc<Notify>,
}

fn req_id_key(id: &Value) -> String {
    match id {
        Value::String(s) => format!("s:{s}"),
        Value::Number(n) => format!("n:{n}"),
        other => format!("o:{other}"),
    }
}

pub async fn run_mcp_stdio<R, W>(
    registry: BackendRegistry,
    store: AgentStore,
    runner: AgentRunner,
    orchestrator: Orchestrator,
    config: Arc<BridgeConfig>,
    input: R,
    mut output: W,
) where
    R: AsyncRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let tools = Arc::new(build_tool_definitions());
    let resources = Arc::new(build_resource_list());
    let resource_templates = Arc::new(build_resource_templates());
    let dispatcher = ToolDispatcher {
        registry: registry.clone(),
        store: store.clone(),
        runner: runner.clone(),
        orchestrator,
        config: Arc::clone(&config),
    };

    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<String>();
    let closed = Arc::new(AtomicBool::new(false));
    let in_flight: Arc<Mutex<HashMap<String, InFlightReq>>> = Arc::new(Mutex::new(HashMap::new()));

    let closed_writer = Arc::clone(&closed);
    let writer_handle = tokio::spawn(async move {
        while let Some(line) = out_rx.recv().await {
            if closed_writer.load(Ordering::Acquire) {
                break;
            }
            if output.write_all(line.as_bytes()).await.is_err() {
                break;
            }
            if output.flush().await.is_err() {
                break;
            }
        }
        let _ = output.shutdown().await;
    });

    let send_json = |tx: &mpsc::UnboundedSender<String>, closed_f: &AtomicBool, val: &Value| {
        if closed_f.load(Ordering::Acquire) {
            return;
        }
        if let Ok(mut s) = serde_json::to_string(val) {
            s.push('\n');
            let _ = tx.send(s);
        }
    };

    let mut lines = BufReader::new(input).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let parsed: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(err) => {
                send_json(
                    &out_tx,
                    &closed,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("Parse error: {err}") }
                    }),
                );
                continue;
            }
        };

        let items = match parsed {
            Value::Array(arr) => arr,
            single => vec![single],
        };

        for msg in items {
            let id_opt = msg.get("id").filter(|v| !v.is_null()).cloned();
            let method = msg
                .get("method")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let params = msg.get("params").cloned().unwrap_or(Value::Null);

            if method == "notifications/initialized" || method == "initialized" {
                continue;
            }
            if method == "notifications/cancelled" {
                if let Some(target_id) = params.get("requestId").filter(|v| !v.is_null()) {
                    let key = req_id_key(target_id);
                    if let Some(req_st) = in_flight.lock().ok().and_then(|g| g.get(&key).cloned()) {
                        req_st.cancelled.store(true, Ordering::Release);
                        req_st.notify.notify_waiters();
                    }
                }
                continue;
            }
            let Some(id) = id_opt else {
                continue;
            };

            let key = req_id_key(&id);
            let req_st = InFlightReq {
                cancelled: Arc::new(AtomicBool::new(false)),
                notify: Arc::new(Notify::new()),
            };
            if let Ok(mut g) = in_flight.lock() {
                g.insert(key.clone(), req_st.clone());
            }

            let tx = out_tx.clone();
            let closed_c = Arc::clone(&closed);
            let in_flight_c = Arc::clone(&in_flight);
            let tools_c = Arc::clone(&tools);
            let res_c = Arc::clone(&resources);
            let res_tpl_c = Arc::clone(&resource_templates);
            let disp_c = dispatcher.clone();
            let reg_c = registry.clone();
            let store_c = store.clone();
            let pool_c = runner.daemon_pool().clone();
            let cfg_c = Arc::clone(&config);

            tokio::spawn(async move {
                let send_res = |result: Value| {
                    if closed_c.load(Ordering::Acquire) || req_st.cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    if let Ok(mut s) = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": result,
                    })) {
                        s.push('\n');
                        let _ = tx.send(s);
                    }
                };
                let send_err = |code: i64, msg_str: &str| {
                    if closed_c.load(Ordering::Acquire) || req_st.cancelled.load(Ordering::Acquire) {
                        return;
                    }
                    if let Ok(mut s) = serde_json::to_string(&json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": code, "message": msg_str },
                    })) {
                        s.push('\n');
                        let _ = tx.send(s);
                    }
                };

                match method.as_str() {
                    "initialize" => {
                        let client_ver = params
                            .get("protocolVersion")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        let protocol_ver = if SUPPORTED_PROTOCOL_VERSIONS.contains(&client_ver) {
                            client_ver
                        } else {
                            "2025-03-26"
                        };
                        send_res(json!({
                            "protocolVersion": protocol_ver,
                            "capabilities": {
                                "tools": { "listChanged": false },
                                "resources": { "subscribe": false, "listChanged": false },
                            },
                            "serverInfo": {
                                "name": "agent-connect",
                                "version": env!("CARGO_PKG_VERSION"),
                            },
                            "instructions": server_instructions(),
                        }));
                    }
                    "ping" => {
                        send_res(json!({}));
                    }
                    "tools/list" => {
                        send_res(json!({ "tools": *tools_c }));
                    }
                    "tools/call" => {
                        let tool_name = params
                            .get("name")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if tool_name.is_empty() {
                            send_err(-32602, "Missing tool name");
                        } else {
                            let tool_args = params
                                .get("arguments")
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            let progress_token = params
                                .get("_meta")
                                .and_then(|m| m.get("progressToken"))
                                .filter(|v| !v.is_null())
                                .cloned();

                            let prog_handle = progress_token.map(|ptok| {
                                let tx_p = tx.clone();
                                let cl_p = Arc::clone(&closed_c);
                                let can_p = Arc::clone(&req_st.cancelled);
                                let tname = tool_name.to_string();
                                tokio::spawn(async move {
                                    let mut tick = 0u64;
                                    loop {
                                        tokio::time::sleep(Duration::from_secs(15)).await;
                                        if cl_p.load(Ordering::Acquire) || can_p.load(Ordering::Acquire) {
                                            break;
                                        }
                                        tick += 1;
                                        if let Ok(mut s) = serde_json::to_string(&json!({
                                            "jsonrpc": "2.0",
                                            "method": "notifications/progress",
                                            "params": {
                                                "progressToken": ptok,
                                                "progress": tick,
                                                "message": format!("Running {tname}..."),
                                            }
                                        })) {
                                            s.push('\n');
                                            let _ = tx_p.send(s);
                                        }
                                    }
                                })
                            });

                            let res = disp_c
                                .dispatch(
                                    tool_name,
                                    tool_args,
                                    Some(Arc::clone(&req_st.cancelled)),
                                    Some(Arc::clone(&req_st.notify)),
                                )
                                .await;

                            if let Some(h) = prog_handle {
                                h.abort();
                            }

                            if !req_st.cancelled.load(Ordering::Acquire) {
                                match res {
                                    Ok(val) => send_res(json!({
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::to_string(&val).unwrap_or_default(),
                                        }],
                                        "isError": false,
                                    })),
                                    Err(err_msg) => send_res(json!({
                                        "content": [{
                                            "type": "text",
                                            "text": serde_json::to_string(&json!({
                                                "error": err_msg,
                                                "tool": tool_name,
                                            })).unwrap_or_default(),
                                        }],
                                        "isError": true,
                                    })),
                                }
                            }
                        }
                    }
                    "resources/list" => {
                        send_res(json!({ "resources": *res_c }));
                    }
                    "resources/templates/list" => {
                        send_res(json!({ "resourceTemplates": *res_tpl_c }));
                    }
                    "resources/read" => {
                        let uri = params
                            .get("uri")
                            .and_then(|v| v.as_str())
                            .unwrap_or("");
                        if uri.is_empty() {
                            send_err(-32602, "Missing resource uri");
                        } else {
                            match read_resource(uri, &reg_c, &store_c, &pool_c, &cfg_c).await {
                                Ok(r) => send_res(r),
                                Err(e) => send_err(-32002, &e),
                            }
                        }
                    }
                    other => {
                        send_err(-32601, &format!("Method not found: {other}"));
                    }
                }

                if let Ok(mut g) = in_flight_c.lock() {
                    g.remove(&key);
                }
            });
        }
    }

    closed.store(true, Ordering::Release);
    if let Ok(mut g) = in_flight.lock() {
        for (_k, st) in g.drain() {
            st.cancelled.store(true, Ordering::Release);
            st.notify.notify_waiters();
        }
    }
    runner.cleanup_all_running();
    store.flush_now();
    drop(out_tx);
    let _ = tokio::time::timeout(Duration::from_millis(500), writer_handle).await;
}
