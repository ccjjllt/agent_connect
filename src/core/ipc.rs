use crate::config::BridgeConfig;
use crate::core::runner::AgentRunner;
use crate::core::store::{
    is_wait_settled_status, AgentStore, StoreNotification, SummarizeOptions,
};
use crate::utils::paths::{get_parent_pid, is_pid_alive};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::{broadcast, Notify};
use tokio::time::Duration;

#[derive(Debug, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum IpcRequest {
    Ping,
    HasAgent {
        agent_id: String,
    },
    Wait {
        agent_id: String,
        #[serde(default)]
        timeout_ms: u64,
        #[serde(default)]
        stream_events: bool,
        #[serde(default)]
        compact: bool,
    },
    CancelAndClose {
        agent_id: String,
        #[serde(default)]
        reason: Option<String>,
    },
}

pub fn get_sock_dir(base_dir: &Path) -> PathBuf {
    base_dir.join("sock")
}

pub fn get_owner_socket_path(base_dir: &Path, owner_pid: i64) -> PathBuf {
    get_sock_dir(base_dir).join(format!("owner-{owner_pid}.sock"))
}

pub fn cleanup_stale_sockets(base_dir: &Path) {
    let sock_dir = get_sock_dir(base_dir);
    let Ok(entries) = fs::read_dir(&sock_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let fname = entry.file_name();
        let s = fname.to_string_lossy();
        if let Some(rest) = s.strip_prefix("owner-").and_then(|x| x.strip_suffix(".sock")) {
            if let Ok(pid) = rest.parse::<i64>() {
                if !is_pid_alive(pid) {
                    let _ = fs::remove_file(entry.path());
                }
            }
        }
    }
}

pub struct IpcServerGuard {
    socket_path: PathBuf,
    shutdown_notify: Arc<Notify>,
}

impl IpcServerGuard {
    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn shutdown(&self) {
        self.shutdown_notify.notify_waiters();
        let _ = fs::remove_file(&self.socket_path);
    }
}

impl Drop for IpcServerGuard {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.socket_path);
    }
}

pub fn start_ipc_server(
    store: AgentStore,
    runner: AgentRunner,
    config: Arc<BridgeConfig>,
) -> anyhow::Result<IpcServerGuard> {
    let sock_dir = get_sock_dir(store.base_dir());
    fs::create_dir_all(&sock_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&sock_dir, fs::Permissions::from_mode(0o700));
    }
    cleanup_stale_sockets(store.base_dir());

    let socket_path = get_owner_socket_path(store.base_dir(), store.owner_pid());
    if socket_path.exists() {
        let _ = fs::remove_file(&socket_path);
    }

    let listener = UnixListener::bind(&socket_path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&socket_path, fs::Permissions::from_mode(0o600));
    }

    let shutdown_notify = Arc::new(Notify::new());
    let shutdown_clone = Arc::clone(&shutdown_notify);

    tokio::spawn(async move {
        loop {
            tokio::select! {
                _ = shutdown_clone.notified() => break,
                res = listener.accept() => {
                    match res {
                        Ok((stream, _)) => {
                            let s = store.clone();
                            let r = runner.clone();
                            let c = Arc::clone(&config);
                            tokio::spawn(async move {
                                handle_ipc_connection(stream, s, r, c).await;
                            });
                        }
                        Err(_) => break,
                    }
                }
            }
        }
    });

    Ok(IpcServerGuard {
        socket_path,
        shutdown_notify,
    })
}

async fn write_json_line(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    val: &Value,
) -> std::io::Result<()> {
    let mut line = serde_json::to_string(val).unwrap_or_else(|_| "{}".to_string());
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await
}

async fn handle_ipc_connection(
    stream: UnixStream,
    store: AgentStore,
    runner: AgentRunner,
    config: Arc<BridgeConfig>,
) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    let Ok(Some(line)) = lines.next_line().await else {
        return;
    };
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return;
    }

    let req: IpcRequest = match serde_json::from_str(trimmed) {
        Ok(r) => r,
        Err(err) => {
            let _ = write_json_line(
                &mut writer,
                &json!({ "event": "error", "error": format!("Invalid IPC request: {err}") }),
            )
            .await;
            return;
        }
    };

    match req {
        IpcRequest::Ping => {
            let _ = write_json_line(
                &mut writer,
                &json!({
                    "ok": true,
                    "pid": store.host_pid(),
                    "owner_pid": store.owner_pid(),
                    "runtime": "rust",
                }),
            )
            .await;
        }
        IpcRequest::HasAgent { agent_id } => {
            let found = store.get(&agent_id).is_some();
            let _ = write_json_line(&mut writer, &json!({ "ok": true, "found": found })).await;
        }
        IpcRequest::CancelAndClose { agent_id, reason } => {
            let r = reason.unwrap_or_else(|| "Cancelled by wait signal".to_string());
            let cancelled = runner.cancel_agent(&agent_id, Some(&r));
            let closed = runner.close_pooled_sessions(&[agent_id.clone()], &r).await;
            let _ = write_json_line(
                &mut writer,
                &json!({
                    "ok": true,
                    "agent_id": agent_id,
                    "cancelled": cancelled.get("cancelled").and_then(|v| v.as_bool()).unwrap_or(false),
                    "closed": closed > 0,
                }),
            )
            .await;
        }
        IpcRequest::Wait {
            agent_id,
            timeout_ms,
            stream_events,
            compact,
        } => {
            let Some(initial) = store.get(&agent_id) else {
                let _ = write_json_line(
                    &mut writer,
                    &json!({ "event": "error", "error": format!("Agent not found: {agent_id}") }),
                )
                .await;
                return;
            };

            let is_ready_for_ipc = |rec: &crate::core::types::AgentRecord| {
                !store.is_restarting(&agent_id)
                    && is_wait_settled_status(&rec.status)
                    && (rec.status == "awaiting_input" || rec.queued_messages == 0)
            };

            if is_ready_for_ipc(&initial) {
                let summary = store.summarize(
                    &initial,
                    SummarizeOptions {
                        max_output_chars: config.max_response_chars,
                        include_events: false,
                        include_turns: false,
                        compact,
                    },
                );
                let _ = write_json_line(
                    &mut writer,
                    &json!({
                        "event": "settled",
                        "agent_id": agent_id,
                        "status": initial.status,
                        "result": summary,
                    }),
                )
                .await;
                return;
            }

            let mut rx = store.subscribe();
            let deadline = if timeout_ms > 0 {
                Some(tokio::time::Instant::now() + Duration::from_millis(timeout_ms))
            } else {
                None
            };

            loop {
                if let Some(cur) = store.get(&agent_id) {
                    if is_ready_for_ipc(&cur) {
                        let summary = store.summarize(
                            &cur,
                            SummarizeOptions {
                                max_output_chars: config.max_response_chars,
                                include_events: false,
                                include_turns: false,
                                compact,
                            },
                        );
                        let _ = write_json_line(
                            &mut writer,
                            &json!({
                                "event": "settled",
                                "agent_id": agent_id,
                                "status": cur.status,
                                "result": summary,
                            }),
                        )
                        .await;
                        return;
                    }
                }

                let recv_step = async {
                    loop {
                        match rx.recv().await {
                            Ok(StoreNotification::Activity {
                                agent_id: id,
                                backend,
                                event,
                            }) => {
                                if id == agent_id && stream_events {
                                    let _ = write_json_line(
                                        &mut writer,
                                        &json!({
                                            "event": "activity",
                                            "agent_id": agent_id,
                                            "backend": backend,
                                            "type": event.event_type,
                                            "summary": event.summary,
                                            "timestamp": event.timestamp,
                                        }),
                                    )
                                    .await;
                                }
                            }
                            Ok(StoreNotification::Settled { agent_id: id, .. })
                            | Ok(StoreNotification::StateChanged { agent_id: id }) => {
                                if id == agent_id {
                                    return false;
                                }
                            }
                            Err(broadcast::error::RecvError::Lagged(_)) => return false,
                            Err(broadcast::error::RecvError::Closed) => return true,
                        }
                    }
                };

                if let Some(dl) = deadline {
                    match tokio::time::timeout_at(dl, recv_step).await {
                        Ok(true) => return,
                        Ok(false) => continue,
                        Err(_) => {
                            let cur = store.get(&agent_id);
                            let summary = cur.as_ref().map(|c| {
                                store.summarize(
                                    c,
                                    SummarizeOptions {
                                        max_output_chars: config.max_response_chars,
                                        include_events: false,
                                        include_turns: false,
                                        compact: true,
                                    },
                                )
                            });
                            let _ = write_json_line(
                                &mut writer,
                                &json!({
                                    "event": "timeout",
                                    "agent_id": agent_id,
                                    "still_running": true,
                                    "result": summary,
                                }),
                            )
                            .await;
                            return;
                        }
                    }
                } else if recv_step.await {
                    return;
                }
            }
        }
    }
}

pub async fn send_ipc_oneshot(sock_path: &Path, req: &IpcRequest) -> anyhow::Result<Value> {
    let stream = UnixStream::connect(sock_path).await?;
    let (reader, mut writer) = stream.into_split();
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    writer.write_all(line.as_bytes()).await?;
    writer.flush().await?;
    let _ = writer.shutdown().await;

    let mut lines = BufReader::new(reader).lines();
    let resp = lines
        .next_line()
        .await?
        .ok_or_else(|| anyhow::anyhow!("Empty IPC response"))?;
    Ok(serde_json::from_str(&resp)?)
}

async fn probe_socket_has_agent(sock_path: &Path, agent_id: &str) -> bool {
    if !sock_path.exists() {
        return false;
    }
    let req = IpcRequest::HasAgent {
        agent_id: agent_id.to_string(),
    };
    match tokio::time::timeout(
        Duration::from_millis(400),
        send_ipc_oneshot(sock_path, &req),
    )
    .await
    {
        Ok(Ok(val)) => val.get("found").and_then(|v| v.as_bool()).unwrap_or(false),
        _ => false,
    }
}

pub async fn discover_socket_for_agent(
    base_dir: &Path,
    agent_id: &str,
    explicit_owner_pid: Option<i64>,
) -> Option<PathBuf> {
    if let Some(pid) = explicit_owner_pid {
        let p = get_owner_socket_path(base_dir, pid);
        if probe_socket_has_agent(&p, agent_id).await {
            return Some(p);
        }
    }

    if let Ok(env_pid_str) = std::env::var("AGENT_CONNECT_OWNER_PID") {
        if let Ok(pid) = env_pid_str.parse::<i64>() {
            let p = get_owner_socket_path(base_dir, pid);
            if probe_socket_has_agent(&p, agent_id).await {
                return Some(p);
            }
        }
    }

    // Walk ancestor PIDs up to depth 8 (matches parent agy instance owning this subagent)
    let mut pid = std::process::id() as i64;
    for _ in 0..8 {
        let ppid = get_parent_pid(pid);
        if ppid <= 1 || ppid == pid {
            break;
        }
        let cand = get_owner_socket_path(base_dir, ppid);
        if probe_socket_has_agent(&cand, agent_id).await {
            return Some(cand);
        }
        pid = ppid;
    }

    // Fallback: scan live sockets in ~/.agent-connect/sock/
    let sock_dir = get_sock_dir(base_dir);
    if let Ok(entries) = fs::read_dir(&sock_dir) {
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().and_then(|s| s.to_str()) != Some("sock") {
                continue;
            }
            if probe_socket_has_agent(&path, agent_id).await {
                return Some(path);
            }
        }
    }

    None
}
