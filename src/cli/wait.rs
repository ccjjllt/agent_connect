use crate::core::ipc::{discover_socket_for_agent, send_ipc_oneshot, IpcRequest};
use crate::core::store::is_wait_settled_status;
use crate::core::types::AgentRecord;
use crate::utils::paths::{get_agent_connect_home, is_pid_alive};
use serde::Deserialize;
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;

#[derive(Debug, Default)]
pub struct WaitCliArgs {
    pub agent_id: String,
    pub timeout_ms: u64,
    pub close_on_signal: bool,
    pub stream_events: bool,
    pub compact: bool,
    pub owner_pid: Option<i64>,
}

pub fn parse_wait_args(args: &[String]) -> Result<WaitCliArgs, String> {
    let mut parsed = WaitCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        let a = args[i].as_str();
        match a {
            "--close-on-signal" => parsed.close_on_signal = true,
            "--stream-events" => parsed.stream_events = true,
            "--compact" => parsed.compact = true,
            "--timeout-ms" | "--timeout" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| format!("Missing value for {a}"))?;
                parsed.timeout_ms = v
                    .parse()
                    .map_err(|_| format!("Invalid integer for {a}: {v}"))?;
            }
            "--owner-pid" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "Missing value for --owner-pid".to_string())?;
                parsed.owner_pid = Some(
                    v.parse()
                        .map_err(|_| format!("Invalid --owner-pid: {v}"))?,
                );
            }
            "--agent-id" => {
                i += 1;
                let v = args.get(i).ok_or_else(|| "Missing value for --agent-id".to_string())?;
                parsed.agent_id = v.clone();
            }
            other if !other.starts_with('-') => {
                if parsed.agent_id.is_empty() {
                    parsed.agent_id = other.to_string();
                }
            }
            unknown => return Err(format!("Unknown option for wait: {unknown}")),
        }
        i += 1;
    }
    if parsed.agent_id.is_empty() {
        return Err("Usage: agent-connect wait <agent_id> [--timeout-ms 0] [--close-on-signal] [--stream-events] [--compact] [--owner-pid <pid>]".to_string());
    }
    Ok(parsed)
}

#[derive(Deserialize)]
struct DiskPayload {
    #[serde(default)]
    agents: Vec<AgentRecord>,
}

fn read_agent_from_store_file(base_dir: &Path, agent_id: &str) -> Option<AgentRecord> {
    let raw = fs::read_to_string(base_dir.join("agents.json")).ok()?;
    let payload = serde_json::from_str::<DiskPayload>(&raw).ok()?;
    payload.agents.into_iter().find(|a| a.agent_id == agent_id)
}

async fn send_cancel_if_needed(sock_path: Option<&Path>, agent_id: &str) {
    if let Some(sp) = sock_path {
        let req = IpcRequest::CancelAndClose {
            agent_id: agent_id.to_string(),
            reason: Some("Cancelled by wait signal".to_string()),
        };
        let _ = tokio::time::timeout(Duration::from_millis(1200), send_ipc_oneshot(sp, &req)).await;
    }
}

async fn wait_for_term_signal() -> &'static str {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = signal(SignalKind::terminate()).ok();
        let mut sigint = signal(SignalKind::interrupt()).ok();
        let mut sighup = signal(SignalKind::hangup()).ok();
        tokio::select! {
            _ = async {
                if let Some(ref mut s) = sigterm { s.recv().await; } else { std::future::pending::<()>().await; }
            } => "SIGTERM",
            _ = async {
                if let Some(ref mut s) = sigint { s.recv().await; } else { std::future::pending::<()>().await; }
            } => "SIGINT",
            _ = async {
                if let Some(ref mut s) = sighup { s.recv().await; } else { std::future::pending::<()>().await; }
            } => "SIGHUP",
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
        "SIGINT"
    }
}

pub async fn run_wait(args: &[String]) -> i32 {
    let parsed = match parse_wait_args(args) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{e}");
            return 1;
        }
    };

    let base_dir = get_agent_connect_home();
    let sock_opt = discover_socket_for_agent(&base_dir, &parsed.agent_id, parsed.owner_pid).await;

    if let Some(ref sock_path) = sock_opt {
        match UnixStream::connect(sock_path).await {
            Ok(stream) => {
                let (reader, mut writer) = stream.into_split();
                let req = IpcRequest::Wait {
                    agent_id: parsed.agent_id.clone(),
                    timeout_ms: parsed.timeout_ms,
                    stream_events: parsed.stream_events,
                    compact: parsed.compact,
                };
                if let Ok(mut line) = serde_json::to_string(&req) {
                    line.push('\n');
                    if writer.write_all(line.as_bytes()).await.is_ok() {
                        let _ = writer.flush().await;
                    }
                }

                let mut lines = BufReader::new(reader).lines();
                let sock_path_clone = sock_path.clone();
                let aid_clone = parsed.agent_id.clone();

                let read_loop = async {
                    let mut last_stream_line = String::new();
                    while let Ok(Some(line)) = lines.next_line().await {
                        let t = line.trim();
                        if t.is_empty() {
                            continue;
                        }
                        let Ok(val) = serde_json::from_str::<Value>(t) else {
                            continue;
                        };
                        let ev = val.get("event").and_then(|v| v.as_str()).unwrap_or("");
                        match ev {
                            "activity" => {
                                if parsed.stream_events {
                                    let b = val
                                        .get("backend")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("agent");
                                    let sum = val
                                        .get("summary")
                                        .and_then(|v| v.as_str())
                                        .unwrap_or("");
                                    if !sum.is_empty() {
                                        let formatted = format!("[{b}] → {sum}");
                                        if formatted != last_stream_line {
                                            eprintln!("{formatted}");
                                            last_stream_line = formatted;
                                        }
                                    }
                                }
                            }
                            "settled" | "timeout" => {
                                let payload = val.get("result").cloned().unwrap_or(val);
                                println!(
                                    "{}",
                                    serde_json::to_string_pretty(&payload).unwrap_or_default()
                                );
                                return 0;
                            }
                            "error" => {
                                let err = val
                                    .get("error")
                                    .and_then(|v| v.as_str())
                                    .unwrap_or("Unknown IPC error");
                                eprintln!("{err}");
                                return 1;
                            }
                            _ => {}
                        }
                    }
                    eprintln!("IPC socket closed unexpectedly while waiting for {}", parsed.agent_id);
                    1
                };

                if parsed.close_on_signal {
                    tokio::select! {
                        code = read_loop => return code,
                        sig = wait_for_term_signal() => {
                            send_cancel_if_needed(Some(&sock_path_clone), &aid_clone).await;
                            return if sig == "SIGINT" { 130 } else { 143 };
                        }
                    }
                } else {
                    tokio::select! {
                        code = read_loop => return code,
                        _ = wait_for_term_signal() => return 130,
                    }
                }
            }
            Err(_) => {
                // Fall through to disk watcher
            }
        }
    }

    // Fallback disk watcher when Unix socket is unreachable
    let start = Instant::now();
    loop {
        if let Some(rec) = read_agent_from_store_file(&base_dir, &parsed.agent_id) {
            if is_wait_settled_status(&rec.status)
                && (rec.status == "awaiting_input" || rec.queued_messages == 0)
            {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rec).unwrap_or_default()
                );
                return 0;
            }
            if let Some(hp) = rec.host_pid {
                if !is_pid_alive(hp) {
                    eprintln!("Host bridge process {hp} exited before agent settled.");
                    println!(
                        "{}",
                        serde_json::to_string_pretty(&rec).unwrap_or_default()
                    );
                    return 1;
                }
            }
        } else if start.elapsed() > Duration::from_secs(2) {
            eprintln!("Agent not found: {}", parsed.agent_id);
            return 1;
        }

        if parsed.timeout_ms > 0 && start.elapsed().as_millis() as u64 >= parsed.timeout_ms {
            if let Some(rec) = read_agent_from_store_file(&base_dir, &parsed.agent_id) {
                println!(
                    "{}",
                    serde_json::to_string_pretty(&rec).unwrap_or_default()
                );
            }
            return 0;
        }

        tokio::select! {
            _ = tokio::time::sleep(Duration::from_millis(150)) => {}
            sig = wait_for_term_signal() => {
                if parsed.close_on_signal {
                    send_cancel_if_needed(sock_opt.as_deref(), &parsed.agent_id).await;
                }
                return if sig == "SIGINT" { 130 } else { 143 };
            }
        }
    }
}
