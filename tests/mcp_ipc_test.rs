use agent_connect::config::BridgeConfig;
use agent_connect::core::ipc::{discover_socket_for_agent, send_ipc_oneshot, start_ipc_server, IpcRequest};
use agent_connect::core::store::{AgentControl, AgentPatch, AgentStore, CreateRecordInput};
use agent_connect::core::types::AgentEvent;
use agent_connect::BridgeContext;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::process::{ChildStdin, Command, Stdio};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

struct MockCancelControl {
    store: AgentStore,
    agent_id: String,
}

impl AgentControl for MockCancelControl {
    fn cancel(&self, reason: &str) {
        self.store.update(
            &self.agent_id,
            AgentPatch {
                status: Some("cancelled".into()),
                error: Some(Some(reason.to_string())),
                finished_at: Some(Some(agent_connect::utils::text::now_iso())),
                ..Default::default()
            },
        );
    }
}

#[test]
fn mcp_stdio_server_handles_initialize_ping_tools_resources_and_calls() {
    let home = tempfile::tempdir().unwrap();
    let bin = env!("CARGO_BIN_EXE_agent-connect");
    let mut child = Command::new(bin)
        .arg("serve")
        .env("AGENT_CONNECT_HOME", home.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    let mut stdin = child.stdin.take().unwrap();
    let stdout = child.stdout.take().unwrap();
    let (tx, rx) = mpsc::channel::<Value>();
    std::thread::spawn(move || {
        let reader = BufReader::new(stdout);
        for line in reader.lines().map_while(Result::ok) {
            if line.trim().is_empty() {
                continue;
            }
            if let Ok(val) = serde_json::from_str::<Value>(&line) {
                let _ = tx.send(val);
            }
        }
    });

    fn send_rpc(
        stdin: &mut ChildStdin,
        rx: &mpsc::Receiver<Value>,
        id: u64,
        method: &str,
        params: Value,
    ) -> Value {
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params,
        });
        writeln!(stdin, "{msg}").unwrap();
        stdin.flush().unwrap();
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let rem = deadline.saturating_duration_since(Instant::now());
            let resp = rx
                .recv_timeout(rem)
                .unwrap_or_else(|e| panic!("Timed out waiting for RPC {method} ({id}): {e}"));
            if resp.get("id") == Some(&json!(id)) {
                return resp;
            }
        }
    }

    // 1. Initialize
    let init = send_rpc(
        &mut stdin,
        &rx,
        1,
        "initialize",
        json!({
            "protocolVersion": "2025-03-26",
            "capabilities": {},
            "clientInfo": { "name": "test-client", "version": "1.0.0" }
        }),
    );
    assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
    assert_eq!(init["result"]["serverInfo"]["name"], "agent-connect");
    assert!(init["result"]["instructions"]
        .as_str()
        .unwrap()
        .contains("Agent Connect"));

    // 2. Notification
    writeln!(
        stdin,
        "{}",
        json!({ "jsonrpc": "2.0", "method": "notifications/initialized" })
    )
    .unwrap();
    stdin.flush().unwrap();

    // 3. Ping
    let ping = send_rpc(&mut stdin, &rx, 2, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));

    // 4. tools/list
    let tools_list = send_rpc(&mut stdin, &rx, 3, "tools/list", json!({}));
    let tools = tools_list["result"]["tools"].as_array().unwrap();
    assert_eq!(tools.len(), 10);
    for expected in [
        "list_backends",
        "list_models",
        "run_agent",
        "spawn_agent",
        "send_to_agent",
        "wait_agents",
        "get_agent",
        "manage_agents",
        "fanout_agents",
        "code_review",
    ] {
        assert!(
            tools.iter().any(|t| t["name"] == expected),
            "Missing tool {expected}"
        );
    }

    let manage_tool = tools.iter().find(|t| t["name"] == "manage_agents").unwrap();
    let actions = manage_tool["inputSchema"]["properties"]["action"]["enum"]
        .as_array()
        .unwrap();
    assert!(actions.contains(&json!("interrupt")));
    assert!(actions.contains(&json!("close_session")));

    // 5. resources/list & resources/read
    let res_list = send_rpc(&mut stdin, &rx, 4, "resources/list", json!({}));
    assert_eq!(res_list["result"]["resources"].as_array().unwrap().len(), 2);

    let tmpl_list = send_rpc(&mut stdin, &rx, 14, "resources/templates/list", json!({}));
    assert_eq!(
        tmpl_list["result"]["resourceTemplates"][0]["uriTemplate"],
        "bridge://agents/{agent_id}"
    );

    let status_res = send_rpc(
        &mut stdin,
        &rx,
        5,
        "resources/read",
        json!({ "uri": "bridge://status" }),
    );
    let status_json: Value =
        serde_json::from_str(status_res["result"]["contents"][0]["text"].as_str().unwrap())
            .unwrap();
    assert_eq!(status_json["server"], "agent-connect");
    assert_eq!(status_json["runtime"], "rust");
    assert_eq!(status_json["default_timeout_ms"], 0);
    assert_eq!(status_json["default_wait_timeout_ms"], 120_000);
    assert_eq!(status_json["default_transport"], "auto");
    assert_eq!(status_json["live_session_idle_ms"], 900_000);
    assert_eq!(status_json["backends"].as_array().unwrap().len(), 3);

    // 6. tools/call list_backends & list_models
    let backends_call = send_rpc(
        &mut stdin,
        &rx,
        6,
        "tools/call",
        json!({
            "name": "list_backends",
            "arguments": {},
            "_meta": { "progressToken": "tok_1" }
        }),
    );
    assert_eq!(backends_call["result"]["isError"], false);
    let backends_data: Value =
        serde_json::from_str(backends_call["result"]["content"][0]["text"].as_str().unwrap())
            .unwrap();
    let ids: Vec<&str> = backends_data["backends"]
        .as_array()
        .unwrap()
        .iter()
        .map(|b| b["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, vec!["codex", "opencode", "grok"]);

    let models_call = send_rpc(
        &mut stdin,
        &rx,
        7,
        "tools/call",
        json!({ "name": "list_models", "arguments": { "backend": "codex", "query": "gpt" } }),
    );
    assert_eq!(models_call["result"]["isError"], false);

    // Clean exit on EOF
    drop(stdin);
    let status = child.wait().unwrap();
    assert_eq!(status.code(), Some(0));
}

#[tokio::test]
async fn ipc_socket_wait_streams_events_handles_signal_and_persists_coalesced_store() {
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let cfg = BridgeConfig::default();
    let ctx = BridgeContext::new(
        Some(ws.path()),
        None,
        Some(home.path().join("agents.json")),
        Some(cfg),
    );
    let ipc_guard = start_ipc_server(ctx.store.clone(), ctx.runner.clone(), ctx.config.clone())
        .expect("Failed starting UDS IPC server");

    // 1. Ping + HasAgent
    let ping = send_ipc_oneshot(ipc_guard.socket_path(), &IpcRequest::Ping)
        .await
        .unwrap();
    assert_eq!(ping["ok"], true);
    assert_eq!(ping["runtime"], "rust");

    let rec = ctx.store.create_record(CreateRecordInput {
        name: Some("ipc-worker".into()),
        backend: "codex".into(),
        cwd: ws.path().to_string_lossy().into_owned(),
        permission_mode: "auto_approve".into(),
        transport: "live".into(),
        host_pid: Some(std::process::id() as i64),
        status: "running".into(),
        ..Default::default()
    });
    let aid = rec.agent_id.clone();

    let found_sock =
        discover_socket_for_agent(home.path(), &aid, Some(ctx.store.owner_pid()))
            .await
            .unwrap();
    assert_eq!(found_sock, ipc_guard.socket_path());

    // 2. Spawn `agent-connect wait <aid> --stream-events` against live UDS
    let bin = env!("CARGO_BIN_EXE_agent-connect");
    let wait_child = Command::new(bin)
        .args([
            "wait",
            &aid,
            "--stream-events",
            "--owner-pid",
            &ctx.store.owner_pid().to_string(),
        ])
        .env("AGENT_CONNECT_HOME", home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();

    tokio::time::sleep(Duration::from_millis(80)).await;
    ctx.store.emit_activity(
        &aid,
        "codex",
        AgentEvent {
            event_type: "item.started:command_execution".into(),
            summary: "cargo check".into(),
            timestamp: agent_connect::utils::text::now_iso(),
        },
    );
    ctx.store.emit_activity(
        &aid,
        "codex",
        AgentEvent {
            event_type: "item.completed:command_execution".into(),
            summary: "cargo check".into(),
            timestamp: agent_connect::utils::text::now_iso(),
        },
    );
    tokio::time::sleep(Duration::from_millis(40)).await;
    ctx.store.update(
        &aid,
        AgentPatch {
            status: Some("completed".into()),
            output_text: Some("All checks passed cleanly.".into()),
            finished_at: Some(Some(agent_connect::utils::text::now_iso())),
            duration_ms: Some(Some(120)),
            ..Default::default()
        },
    );

    let wait_out = tokio::task::spawn_blocking(move || wait_child.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(wait_out.status.code(), Some(0));
    let stderr_txt = String::from_utf8_lossy(&wait_out.stderr);
    assert_eq!(
        stderr_txt.matches("[codex] → cargo check").count(),
        1,
        "unexpected streamed activity count: {stderr_txt}"
    );
    let wait_json: Value = serde_json::from_slice(&wait_out.stdout).unwrap();
    assert_eq!(wait_json["agent_id"], aid);
    assert_eq!(wait_json["status"], "completed");
    assert_eq!(wait_json["output_text"], "All checks passed cleanly.");

    // 3. --close-on-signal on running agent receives SIGTERM and triggers CancelAndClose
    let rec2 = ctx.store.create_record(CreateRecordInput {
        name: Some("signal-worker".into()),
        backend: "codex".into(),
        cwd: ws.path().to_string_lossy().into_owned(),
        permission_mode: "auto_approve".into(),
        transport: "live".into(),
        host_pid: Some(std::process::id() as i64),
        status: "running".into(),
        ..Default::default()
    });
    let aid2 = rec2.agent_id.clone();
    ctx.store.set_control(
        &aid2,
        Arc::new(MockCancelControl {
            store: ctx.store.clone(),
            agent_id: aid2.clone(),
        }),
    );

    let wait_sig = Command::new(bin)
        .args([
            "wait",
            &aid2,
            "--close-on-signal",
            "--owner-pid",
            &ctx.store.owner_pid().to_string(),
        ])
        .env("AGENT_CONNECT_HOME", home.path())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let wait_sig_pid = wait_sig.id() as libc::pid_t;
    tokio::time::sleep(Duration::from_millis(80)).await;
    unsafe {
        libc::kill(wait_sig_pid, libc::SIGTERM);
    }
    let sig_out = tokio::task::spawn_blocking(move || wait_sig.wait_with_output().unwrap())
        .await
        .unwrap();
    assert_eq!(sig_out.status.code(), Some(143));

    tokio::time::sleep(Duration::from_millis(60)).await;
    let rec2_after = ctx.store.get(&aid2).unwrap();
    assert_eq!(rec2_after.status, "cancelled");

    // 4. Coalesced persistence + external store merge check
    ctx.store.save_now();
    assert!(home.path().join("agents.json").exists());

    let store_b = AgentStore::new(Some(home.path().join("agents.json")), 200, 200);
    let rec_b = store_b.create_record(CreateRecordInput {
        name: Some("external-worker".into()),
        backend: "grok".into(),
        cwd: ws.path().to_string_lossy().into_owned(),
        permission_mode: "auto_approve".into(),
        transport: "cli".into(),
        status: "completed".into(),
        ..Default::default()
    });
    store_b.save_now();

    ctx.store.load_from_disk();
    assert!(ctx.store.get(&rec_b.agent_id).is_some());

    // Live snapshot check
    ctx.store.notify_live_update(true);
    let live_path = home
        .path()
        .join("live")
        .join(format!("{}.json", ctx.store.owner_pid()));
    assert!(live_path.exists());
    let live_raw = fs::read_to_string(live_path).unwrap();
    assert!(live_raw.contains("ipc-worker"));

    ipc_guard.shutdown();
}
