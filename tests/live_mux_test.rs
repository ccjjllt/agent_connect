use agent_connect::config::BridgeConfig;
use agent_connect::core::types::AgentRunRequest;
use agent_connect::utils::paths::is_pid_alive;
use agent_connect::BridgeContext;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::time::Duration;

fn write_exec_script(dir: &Path, name: &str, body: &str) -> PathBuf {
    let p = dir.join(name);
    fs::write(&p, format!("#!/usr/bin/env python3\n{body}")).unwrap();
    let mut perms = fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms).unwrap();
    p
}

const FAKE_CODEX_MUX_SCRIPT: &str = r#"
import sys, json, time, os, threading

args = sys.argv[1:]
log_dir = os.path.dirname(sys.argv[0])

def log_pid():
    with open(os.path.join(log_dir, "codex_pids.log"), "a") as f:
        f.write(f"{os.getpid()}\n")

if "app-server" not in args:
    sys.stderr.write("Expected app-server\n")
    sys.exit(2)

log_pid()
write_lock = threading.Lock()
state_lock = threading.Lock()
threads = {}
active_turns = {}
rpc_seq = 100000
pending_server_replies = {}

def send(obj):
    with write_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def run_turn_worker(tid, turn_id, prompt_text):
    cancel_ev = threading.Event()
    steers = []
    with state_lock:
        active_turns[tid] = {"turn_id": turn_id, "cancel": cancel_ev, "steers": steers, "prompt": prompt_text}

    send({
        "jsonrpc": "2.0",
        "method": "turn/started",
        "params": {"threadId": tid, "turn": {"id": turn_id}}
    })

    if "ASK_USER" in prompt_text:
        global rpc_seq
        with state_lock:
            rpc_seq += 1
            req_id = rpc_seq
            ev = threading.Event()
            holder = {}
            pending_server_replies[req_id] = (ev, holder)
        send({
            "jsonrpc": "2.0",
            "id": req_id,
            "method": "item/tool/requestUserInput",
            "params": {
                "threadId": tid,
                "turnId": turn_id,
                "questions": [{"id": "choice", "question": "Pick A or B"}]
            }
        })
        ev.wait(timeout=10)
        ans = json.dumps(holder.get("res", {}))
        send({
            "jsonrpc": "2.0",
            "method": "item/completed",
            "params": {
                "threadId": tid,
                "turnId": turn_id,
                "item": {"type": "agentMessage", "phase": "final_answer", "text": f"ANSWERED:{ans}"}
            }
        })
        send({
            "jsonrpc": "2.0",
            "method": "turn/completed",
            "params": {"threadId": tid, "turn": {"id": turn_id, "status": "completed"}}
        })
        with state_lock:
            active_turns.pop(tid, None)
        return

    if "SLOW" in prompt_text or "STEERABLE" in prompt_text:
        steps = 12 if "SLOW" in prompt_text else 14
        for i in range(steps):
            if cancel_ev.is_set():
                send({
                    "jsonrpc": "2.0",
                    "method": "turn/completed",
                    "params": {"threadId": tid, "turn": {"id": turn_id, "status": "interrupted"}}
                })
                with state_lock:
                    active_turns.pop(tid, None)
                return
            if i == 1:
                send({
                    "jsonrpc": "2.0",
                    "method": "item/started",
                    "params": {"threadId": tid, "turnId": turn_id, "item": {"type": "commandExecution", "command": f"echo {tid}"}}
                })
            time.sleep(0.05)

    with state_lock:
        steer_txt = "|".join(steers)
        active_turns.pop(tid, None)

    out_txt = f"{tid}:{prompt_text.strip()}"
    if steer_txt:
        out_txt += f"|STEERED:{steer_txt}"

    send({
        "jsonrpc": "2.0",
        "method": "item/completed",
        "params": {
            "threadId": tid,
            "turnId": turn_id,
            "item": {"type": "agentMessage", "phase": "final_answer", "text": out_txt}
        }
    })
    send({
        "jsonrpc": "2.0",
        "method": "turn/completed",
        "params": {"threadId": tid, "turn": {"id": turn_id, "status": "completed"}}
    })

thread_counter = 0
turn_counter = 0

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "id" in msg and "method" not in msg:
        rid = msg["id"]
        with state_lock:
            entry = pending_server_replies.pop(rid, None)
        if entry:
            ev, holder = entry
            holder["res"] = msg.get("result")
            ev.set()
        continue

    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}

    if method == "initialize":
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"serverInfo": {"name": "fake-codex"}}})
    elif method in ("thread/start", "thread/resume", "thread/fork"):
        with state_lock:
            thread_counter += 1
            if method == "thread/resume" and params.get("threadId"):
                tid = params["threadId"]
            else:
                tid = f"th_mux_{thread_counter}_{os.getpid()}"
            threads[tid] = True
        send({"jsonrpc": "2.0", "id": mid, "result": {"thread": {"id": tid}}})
    elif method == "turn/start":
        tid = params["threadId"]
        inputs = params.get("input") or []
        prompt_text = " ".join(i.get("text", "") for i in inputs if isinstance(i, dict))
        with state_lock:
            turn_counter += 1
            turn_id = f"turn_{turn_counter}"
        send({"jsonrpc": "2.0", "id": mid, "result": {"turn": {"id": turn_id}}})
        t = threading.Thread(target=run_turn_worker, args=(tid, turn_id, prompt_text), daemon=True)
        t.start()
    elif method == "turn/steer":
        tid = params["threadId"]
        inputs = params.get("input") or []
        stxt = " ".join(i.get("text", "") for i in inputs if isinstance(i, dict))
        with state_lock:
            if tid in active_turns:
                active_turns[tid]["steers"].append(stxt)
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "turn/interrupt":
        tid = params["threadId"]
        with state_lock:
            if tid in active_turns:
                active_turns[tid]["cancel"].set()
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;

const FAKE_ACP_MUX_SCRIPT: &str = r#"
import sys, json, time, os, threading

args = sys.argv[1:]
flavor = "opencode" if ("acp" in args) else "grok"
log_dir = os.path.dirname(sys.argv[0])

# CLI fallback path (for grok read_only CLI fallback test)
if flavor == "grok" and "--prompt-file" in args:
    pf = args[args.index("--prompt-file") + 1]
    ptext = open(pf).read().strip()
    print(json.dumps({"type": "text", "data": f"CLI_GROK:{ptext}", "sessionId": "g_cli_1"}), flush=True)
    print(json.dumps({"type": "end", "stopReason": "EndTurn", "sessionId": "g_cli_1"}), flush=True)
    sys.exit(0)

with open(os.path.join(log_dir, f"{flavor}_pids.log"), "a") as f:
    f.write(json.dumps({"pid": os.getpid(), "grok_home": os.environ.get("GROK_HOME", "")}) + "\n")

write_lock = threading.Lock()
state_lock = threading.Lock()
sessions = {}
active_prompts = {}
pending_perm_replies = {}
req_seq = 200000
sess_seq = 0

def send(obj):
    with write_lock:
        sys.stdout.write(json.dumps(obj) + "\n")
        sys.stdout.flush()

def run_prompt_worker(req_id, sid, text):
    cancel_ev = threading.Event()
    interjections = []
    with state_lock:
        active_prompts[sid] = {"cancel": cancel_ev, "steer": interjections}

    if "NEED_PERM" in text:
        global req_seq
        with state_lock:
            req_seq += 1
            perm_id = req_seq
            ev = threading.Event()
            holder = {}
            pending_perm_replies[perm_id] = (ev, holder)
        send({
            "jsonrpc": "2.0",
            "id": perm_id,
            "method": "session/request_permission",
            "params": {
                "sessionId": sid,
                "toolCall": {"title": "write_file", "rawInput": {"path": "x.txt"}},
                "options": [
                    {"optionId": "allow_once", "kind": "allow_once"},
                    {"optionId": "reject_once", "kind": "reject_once"}
                ]
            }
        })
        ev.wait(timeout=10)
        opt = (((holder.get("res") or {}).get("outcome") or {}).get("optionId")) or "none"
        send({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": {
                "sessionId": sid,
                "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": f"PERM:{opt}"}}
            }
        })
        with state_lock:
            active_prompts.pop(sid, None)
        send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})
        return

    if "SLOW" in text or "STEERABLE" in text:
        for i in range(12):
            if cancel_ev.is_set():
                with state_lock:
                    active_prompts.pop(sid, None)
                send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "cancelled"}})
                return
            if i == 1:
                send({
                    "jsonrpc": "2.0",
                    "method": "session/update",
                    "params": {
                        "sessionId": sid,
                        "update": {"sessionUpdate": "tool_call", "toolCallId": f"tc_{sid}", "title": "read_file", "rawInput": {"path": f"{sid}.rs"}}
                    }
                })
            time.sleep(0.05)

    with state_lock:
        s_txt = "|".join(interjections)
        cfg = dict(sessions.get(sid, {}))
        active_prompts.pop(sid, None)

    out = f"{flavor}:{sid}:{text.strip()}"
    if cfg.get("mode"):
        out += f"|mode={cfg['mode']}"
    if s_txt:
        out += f"|STEERED:{s_txt}"

    send({
        "jsonrpc": "2.0",
        "method": "session/update",
        "params": {
            "sessionId": sid,
            "update": {"sessionUpdate": "agent_message_chunk", "content": {"type": "text", "text": out}}
        }
    })
    send({"jsonrpc": "2.0", "id": req_id, "result": {"stopReason": "end_turn"}})

for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    msg = json.loads(raw)
    if "id" in msg and "method" not in msg:
        rid = msg["id"]
        with state_lock:
            entry = pending_perm_replies.pop(rid, None)
        if entry:
            ev, holder = entry
            holder["res"] = msg.get("result")
            ev.set()
        continue

    mid = msg.get("id")
    method = msg.get("method", "")
    params = msg.get("params") or {}

    if method == "initialize":
        send({"jsonrpc": "2.0", "id": mid, "result": {"protocolVersion": 1}})
    elif method in ("session/new", "session/resume", "session/load", "session/fork"):
        with state_lock:
            sess_seq += 1
            if method in ("session/resume", "session/load") and params.get("sessionId"):
                sid = params["sessionId"]
            else:
                sid = f"ses_{flavor}_{sess_seq}"
            sessions.setdefault(sid, {})
        send({"jsonrpc": "2.0", "id": mid, "result": {"sessionId": sid, "configOptions": [{"id": "model"}, {"id": "mode"}]}})
    elif method == "session/set_config_option":
        sid = params["sessionId"]
        with state_lock:
            sessions.setdefault(sid, {})[params["configId"]] = params["value"]
        send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "session/prompt":
        sid = params["sessionId"]
        prompt_parts = params.get("prompt") or []
        txt = " ".join(p.get("text", "") for p in prompt_parts if isinstance(p, dict))
        t = threading.Thread(target=run_prompt_worker, args=(mid, sid, txt), daemon=True)
        t.start()
    elif method in ("_session/steering", "_x.ai/interject"):
        sid = params["sessionId"]
        txt = params.get("text") or params.get("message") or ""
        with state_lock:
            if sid in active_prompts:
                active_prompts[sid]["steer"].append(txt)
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "session/cancel":
        sid = params["sessionId"]
        with state_lock:
            if sid in active_prompts:
                active_prompts[sid]["cancel"].set()
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif method == "session/close":
        sid = params["sessionId"]
        with state_lock:
            sessions.pop(sid, None)
        with open(os.path.join(log_dir, f"{flavor}_closed.log"), "a") as f:
            f.write(sid + "\n")
        if mid is not None:
            send({"jsonrpc": "2.0", "id": mid, "result": {"ok": True}})
    elif mid is not None:
        send({"jsonrpc": "2.0", "id": mid, "result": {}})
"#;

#[tokio::test]
async fn codex_shared_daemon_multiplexing_steer_interrupt_user_input_and_close() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let fake_codex = write_exec_script(dir.path(), "codex", FAKE_CODEX_MUX_SCRIPT);

    let mut cfg = BridgeConfig::default();
    cfg.default_transport = "auto".to_string();
    cfg.backends.codex.bin_path = Some(fake_codex.to_string_lossy().into_owned());

    let ctx = BridgeContext::new(
        Some(ws.path()),
        None,
        Some(home.path().join("agents.json")),
        Some(cfg),
    );

    // 1. Spawn 2 concurrent Codex agents -> must multiplex onto 1 daemon PID!
    let ws_str = ws.path().to_string_lossy().into_owned();
    let a1 = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("codex".into()),
            cwd: Some(ws_str.clone()),
            prompt: "SLOW first".into(),
            name: Some("c1".into()),
            ..Default::default()
        })
        .await
        .unwrap();
    let a2 = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("codex".into()),
            cwd: Some(ws_str.clone()),
            prompt: "SLOW second".into(),
            name: Some("c2".into()),
            ..Default::default()
        })
        .await
        .unwrap();

    let id1 = a1["agent_id"].as_str().unwrap().to_string();
    let id2 = a2["agent_id"].as_str().unwrap().to_string();

    let wait_res = ctx
        .store
        .wait_for_many(&[id1.clone(), id2.clone()], "all", 15_000, None, None)
        .await
        .unwrap();
    assert_eq!(wait_res.completed.len(), 2);
    let r1 = ctx.store.get(&id1).unwrap();
    let r2 = ctx.store.get(&id2).unwrap();
    assert_eq!(r1.transport, "live");
    assert_eq!(r2.transport, "live");
    assert_ne!(r1.session_id, r2.session_id);
    assert!(r1.output_text.contains("SLOW first"));
    assert!(r2.output_text.contains("SLOW second"));

    let pool_stats = ctx.runner.daemon_pool().stats();
    assert_eq!(pool_stats.total_daemons, 1);
    assert_eq!(pool_stats.bound_sessions, 2);

    let pid_lines: Vec<String> = fs::read_to_string(dir.path().join("codex_pids.log"))
        .unwrap()
        .lines()
        .map(str::to_string)
        .collect();
    assert_eq!(pid_lines.len(), 1, "Expected 1 shared Codex daemon spawn, got {:?}", pid_lines);
    let daemon_pid: i64 = pid_lines[0].parse().unwrap();

    // 2. Steer mid-turn & queue follow-up on agent 1
    let _ = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id1.clone()),
                prompt: "STEERABLE work".into(),
                wait: Some(false),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(90)).await;
    let steer_res = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id1.clone()),
                prompt: "focus on tests".into(),
                delivery: Some("steer".into()),
                wait: Some(false),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(steer_res["delivery"], "steered");

    let queue_res = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id1.clone()),
                prompt: "afterwards summarize".into(),
                delivery: Some("queue".into()),
                wait: Some(false),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(queue_res["delivery"], "queued");

    let settled_q = ctx
        .store
        .wait_for_one(&id1, 15_000, None, None)
        .await
        .unwrap();
    assert_eq!(settled_q.status, "completed");
    assert!(settled_q.output_text.contains("afterwards summarize"));
    assert!(settled_q.turns.iter().any(|t| t.response.contains("STEERED:focus on tests")));

    // 3. Interrupt + replace on agent 1
    let _ = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id1.clone()),
                prompt: "SLOW interruptible".into(),
                wait: Some(false),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(80)).await;
    let intr_rep = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id1.clone()),
                prompt: "replacement task".into(),
                delivery: Some("interrupt".into()),
                wait: Some(true),
                wait_timeout_ms: Some(15_000),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(intr_rep["status"], "completed");
    assert!(intr_rep["output_text"]
        .as_str()
        .unwrap()
        .contains("replacement task"));

    // 4. Interactive user input relay on agent 2
    let ask_res = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id2.clone()),
                prompt: "ASK_USER question".into(),
                wait_timeout_ms: Some(5_000),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(ask_res["status"], "awaiting_input");
    assert!(ask_res["pending_input"].is_object());

    let resumed_ans = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(id2.clone()),
                prompt: "Option B".into(),
                answers: Some(json!({ "choice": ["Option B"] })),
                wait_timeout_ms: Some(10_000),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(resumed_ans["status"], "completed");
    assert!(resumed_ans["output_text"]
        .as_str()
        .unwrap()
        .contains("Option B"));

    // 5. Closing agent 1 keeps shared daemon alive for agent 2; closing agent 2 exits daemon
    let c1 = ctx.runner.close_session(&id1, Some("done 1")).await.unwrap();
    assert_eq!(c1["closed"], true);
    assert!(ctx.runner.daemon_pool().has_open(&id2));
    assert!(is_pid_alive(daemon_pid));

    let c2 = ctx.runner.close_session(&id2, Some("done 2")).await.unwrap();
    assert_eq!(c2["closed"], true);
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!is_pid_alive(daemon_pid), "Codex shared daemon pid {daemon_pid} leaked!");
}

#[tokio::test]
async fn opencode_and_grok_acp_multiplexing_permissions_overlay_and_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let fake_grok_home = tempfile::tempdir().unwrap();
    fs::write(fake_grok_home.path().join("auth.json"), "{\"token\":\"ok\"}\n").unwrap();
    fs::write(fake_grok_home.path().join("config.toml"), "[models]\ndefault = \"grok-4.7\"\n").unwrap();

    let fake_oc = write_exec_script(dir.path(), "opencode", FAKE_ACP_MUX_SCRIPT);
    let fake_grok = write_exec_script(dir.path(), "grok", FAKE_ACP_MUX_SCRIPT);

    let mut cfg = BridgeConfig::default();
    cfg.default_transport = "auto".to_string();
    cfg.backends.opencode.bin_path = Some(fake_oc.to_string_lossy().into_owned());
    cfg.backends.opencode.standalone = Some(false);
    cfg.backends.grok.bin_path = Some(fake_grok.to_string_lossy().into_owned());

    let ctx = BridgeContext::new(
        Some(ws.path()),
        None,
        Some(home.path().join("agents.json")),
        Some(cfg),
    );
    let ws_str = ws.path().to_string_lossy().into_owned();

    // 1. OpenCode: 2 concurrent sessions -> 1 ACP daemon + read_only denies mutating tool permission
    let oc_ro = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("opencode".into()),
            cwd: Some(ws_str.clone()),
            permission_mode: Some("read_only".into()),
            prompt: "NEED_PERM".into(),
            ..Default::default()
        })
        .await
        .unwrap();
    let oc_rw = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("opencode".into()),
            cwd: Some(ws_str.clone()),
            permission_mode: Some("auto_approve".into()),
            prompt: "SLOW rw".into(),
            ..Default::default()
        })
        .await
        .unwrap();

    let oc1 = oc_ro["agent_id"].as_str().unwrap().to_string();
    let oc2 = oc_rw["agent_id"].as_str().unwrap().to_string();
    let oc_wait = ctx
        .store
        .wait_for_many(&[oc1.clone(), oc2.clone()], "all", 15_000, None, None)
        .await
        .unwrap();
    assert_eq!(oc_wait.completed.len(), 2);
    assert_eq!(ctx.store.get(&oc1).unwrap().output_text, "PERM:reject_once");
    assert!(ctx.store.get(&oc2).unwrap().output_text.contains("mode=build"));

    let oc_logs: Vec<Value> = fs::read_to_string(dir.path().join("opencode_pids.log"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(oc_logs.len(), 1, "Expected 1 shared OpenCode ACP daemon");

    // Closing 1 of 2 sessions sends `session/close` instead of killing daemon
    let _ = ctx.runner.close_session(&oc1, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(60)).await;
    assert!(fs::read_to_string(dir.path().join("opencode_closed.log"))
        .unwrap()
        .contains("ses_opencode_"));
    let _ = ctx.runner.close_session(&oc2, None).await.unwrap();

    // 2. Grok: 2 concurrent ACP sessions with same context_window -> 1 daemon PID + _x.ai/interject + GROK_HOME overlay
    let mut grok_env = HashMap::new();
    grok_env.insert(
        "GROK_HOME".to_string(),
        fake_grok_home.path().to_string_lossy().into_owned(),
    );

    let g1 = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("grok".into()),
            cwd: Some(ws_str.clone()),
            model: Some("grok-4.7".into()),
            context_window: Some(json!("500k")),
            env: Some(grok_env.clone()),
            prompt: "STEERABLE grok1".into(),
            ..Default::default()
        })
        .await
        .unwrap()["agent_id"]
        .as_str()
        .unwrap()
        .to_string();

    let g2 = ctx
        .runner
        .spawn_agent(AgentRunRequest {
            backend: Some("grok".into()),
            cwd: Some(ws_str.clone()),
            model: Some("grok-4.7".into()),
            context_window: Some(json!("500k")),
            env: Some(grok_env.clone()),
            prompt: "SLOW grok2".into(),
            ..Default::default()
        })
        .await
        .unwrap()["agent_id"]
        .as_str()
        .unwrap()
        .to_string();

    tokio::time::sleep(Duration::from_millis(90)).await;
    let g_steer = ctx
        .runner
        .send_to_agent(
            AgentRunRequest {
                agent_id: Some(g1.clone()),
                prompt: "keep brief".into(),
                delivery: Some("steer".into()),
                wait: Some(false),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(g_steer["delivery"], "steered");

    let g_wait = ctx
        .store
        .wait_for_many(&[g1.clone(), g2.clone()], "all", 15_000, None, None)
        .await
        .unwrap();
    assert_eq!(g_wait.completed.len(), 2);
    assert!(ctx
        .store
        .get(&g1)
        .unwrap()
        .output_text
        .contains("STEERED:keep brief"));

    let grok_logs: Vec<Value> = fs::read_to_string(dir.path().join("grok_pids.log"))
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(grok_logs.len(), 1, "Expected 1 shared Grok ACP daemon");
    let grok_pid = grok_logs[0]["pid"].as_i64().unwrap();
    let overlay_used = PathBuf::from(grok_logs[0]["grok_home"].as_str().unwrap());
    assert_ne!(overlay_used, fake_grok_home.path());
    assert!(overlay_used.join("config.toml").exists());

    // Read-only Grok rejects explicit transport='live' and auto-routes transport='auto' to CLI
    let live_err = ctx
        .runner
        .run_agent(
            AgentRunRequest {
                backend: Some("grok".into()),
                cwd: Some(ws_str.clone()),
                permission_mode: Some("read_only".into()),
                transport: Some("live".into()),
                prompt: "blocked".into(),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(live_err["status"], "failed");
    assert!(live_err["error"].as_str().unwrap().contains("read_only"));

    let cli_fallback = ctx
        .runner
        .run_agent(
            AgentRunRequest {
                backend: Some("grok".into()),
                cwd: Some(ws_str.clone()),
                permission_mode: Some("read_only".into()),
                prompt: "check ro cli".into(),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(cli_fallback["transport"], "cli");
    assert_eq!(cli_fallback["output_text"], "CLI_GROK:check ro cli");

    let _ = ctx.runner.close_session(&g1, None).await.unwrap();
    let _ = ctx.runner.close_session(&g2, None).await.unwrap();
    tokio::time::sleep(Duration::from_millis(120)).await;
    assert!(!is_pid_alive(grok_pid), "Grok shared daemon leaked");
    assert!(!overlay_used.exists(), "Grok overlay dir should be cleaned up on daemon exit");
}
