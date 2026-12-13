use crate::utils::exec::{cleanup_paths, signal_process_group_or_pid};
use crate::utils::text::append_rolling_tail_in_place;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot, Notify};

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type NotificationCallback = Arc<dyn Fn(Value) + Send + Sync>;
pub type ServerRequestCallback = Arc<dyn Fn(Value) -> BoxFuture<'static, ()> + Send + Sync>;
pub type ExitCallback = Arc<dyn Fn(TransportExitInfo) + Send + Sync>;

#[derive(Debug, Clone)]
pub struct RpcError {
    pub code: i64,
    pub message: String,
    pub data: Option<Value>,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for RpcError {}

#[derive(Debug, Clone)]
pub struct TransportExitInfo {
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub error: Option<String>,
    pub reason: String,
    pub stderr: String,
}

struct TransportInner {
    pending: HashMap<u64, oneshot::Sender<Result<Value, RpcError>>>,
    stderr_tail: String,
    close_reason: Option<String>,
    exit_info: Option<TransportExitInfo>,
    notification_handler: Option<NotificationCallback>,
    server_request_handler: Option<ServerRequestCallback>,
    exit_handlers: Vec<ExitCallback>,
}

pub struct JsonRpcStdioTransport {
    pid: Option<i64>,
    omit_jsonrpc_field: bool,
    next_id: AtomicU64,
    closed: AtomicBool,
    closing: AtomicBool,
    stdin_tx: Mutex<Option<mpsc::UnboundedSender<String>>>,
    inner: Mutex<TransportInner>,
    exit_notify: Notify,
}

impl JsonRpcStdioTransport {
    pub fn spawn(
        bin: &Path,
        args: &[String],
        cwd: &Path,
        env: &HashMap<String, String>,
        omit_jsonrpc_field: bool,
        cleanup_paths_list: Vec<PathBuf>,
    ) -> anyhow::Result<Arc<Self>> {
        let mut cmd = Command::new(bin);
        cmd.args(args)
            .current_dir(cwd)
            .env_clear()
            .envs(env)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true);
        #[cfg(unix)]
        cmd.process_group(0);

        let mut child = cmd.spawn()?;
        let pid = child.id().map(|id| id as i64);
        let stdin = child.stdin.take();
        let stdout = child.stdout.take();
        let stderr = child.stderr.take();

        let (stdin_tx, mut stdin_rx) = mpsc::unbounded_channel::<String>();

        let transport = Arc::new(Self {
            pid,
            omit_jsonrpc_field,
            next_id: AtomicU64::new(1),
            closed: AtomicBool::new(false),
            closing: AtomicBool::new(false),
            stdin_tx: Mutex::new(Some(stdin_tx)),
            inner: Mutex::new(TransportInner {
                pending: HashMap::new(),
                stderr_tail: String::new(),
                close_reason: None,
                exit_info: None,
                notification_handler: None,
                server_request_handler: None,
                exit_handlers: Vec::new(),
            }),
            exit_notify: Notify::new(),
        });

        // Writer task
        if let Some(mut stdin_pipe) = stdin {
            tokio::spawn(async move {
                while let Some(line) = stdin_rx.recv().await {
                    if stdin_pipe.write_all(line.as_bytes()).await.is_err() {
                        break;
                    }
                    if stdin_pipe.flush().await.is_err() {
                        break;
                    }
                }
                let _ = stdin_pipe.shutdown().await;
            });
        }

        // Stdout line reader
        if let Some(stdout_pipe) = stdout {
            let t_stdout = Arc::clone(&transport);
            tokio::spawn(async move {
                let mut reader = BufReader::new(stdout_pipe).lines();
                while let Ok(Some(line)) = reader.next_line().await {
                    t_stdout.handle_line(&line);
                }
            });
        }

        // Stderr reader
        let stderr_done = if let Some(mut stderr_pipe) = stderr {
            let t_stderr = Arc::clone(&transport);
            Some(tokio::spawn(async move {
                let mut buf = [0u8; 4096];
                loop {
                    match stderr_pipe.read(&mut buf).await {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            let s = String::from_utf8_lossy(&buf[..n]);
                            if let Ok(mut inner) = t_stderr.inner.lock() {
                                append_rolling_tail_in_place(&mut inner.stderr_tail, &s, 65_536);
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        // Process exit waiter
        let t_exit = Arc::clone(&transport);
        tokio::spawn(async move {
            let status_res = child.wait().await;
            if let Some(h) = stderr_done {
                let _ = tokio::time::timeout(Duration::from_millis(250), h).await;
            }
            cleanup_paths(&cleanup_paths_list);

            let (code, signal, err_str) = match status_res {
                Ok(status) => {
                    #[cfg(unix)]
                    let sig = {
                        use std::os::unix::process::ExitStatusExt;
                        status.signal()
                    };
                    #[cfg(not(unix))]
                    let sig = None;
                    (status.code(), sig, None)
                }
                Err(e) => (None, None, Some(e.to_string())),
            };

            let (pending_map, exit_handlers, exit_info) = {
                let mut inner = match t_exit.inner.lock() {
                    Ok(g) => g,
                    Err(e) => e.into_inner(),
                };
                let reason = inner.close_reason.clone().unwrap_or_else(|| {
                    if let Some(ref e) = err_str {
                        format!("Process error: {e}")
                    } else if let Some(sig) = signal {
                        format!("Process exited via signal {sig}")
                    } else {
                        format!("Process exited with code {}", code.unwrap_or(-1))
                    }
                });
                let info = TransportExitInfo {
                    code,
                    signal,
                    error: err_str,
                    reason,
                    stderr: inner.stderr_tail.clone(),
                };
                inner.exit_info = Some(info.clone());
                let pending_map = std::mem::take(&mut inner.pending);
                let handlers = inner.exit_handlers.clone();
                (pending_map, handlers, info)
            };

            t_exit.closed.store(true, Ordering::Release);
            if let Ok(mut tx) = t_exit.stdin_tx.lock() {
                tx.take();
            }

            for (_id, waiter) in pending_map {
                let _ = waiter.send(Err(RpcError {
                    code: -32000,
                    message: exit_info.reason.clone(),
                    data: None,
                }));
            }
            for fn_cb in exit_handlers {
                fn_cb(exit_info.clone());
            }
            t_exit.exit_notify.notify_waiters();
        });

        Ok(transport)
    }

    pub fn pid(&self) -> Option<i64> {
        self.pid
    }

    pub fn is_open(&self) -> bool {
        !self.closed.load(Ordering::Acquire) && !self.closing.load(Ordering::Acquire)
    }

    pub fn stderr_tail(&self) -> String {
        self.inner
            .lock()
            .map(|g| g.stderr_tail.clone())
            .unwrap_or_default()
    }

    pub fn set_notification_handler(&self, cb: NotificationCallback) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.notification_handler = Some(cb);
        }
    }

    pub fn set_server_request_handler(&self, cb: ServerRequestCallback) {
        if let Ok(mut inner) = self.inner.lock() {
            inner.server_request_handler = Some(cb);
        }
    }

    pub fn on_exit(&self, cb: ExitCallback) {
        let already = {
            let mut inner = match self.inner.lock() {
                Ok(g) => g,
                Err(_) => return,
            };
            if let Some(ref info) = inner.exit_info {
                Some(info.clone())
            } else {
                inner.exit_handlers.push(cb.clone());
                None
            }
        };
        if let Some(info) = already {
            cb(info);
        }
    }

    fn write_frame(&self, mut obj: Value) -> Result<(), RpcError> {
        if self.closed.load(Ordering::Acquire) {
            return Err(RpcError {
                code: -32000,
                message: "Cannot write to closed live session transport".to_string(),
                data: None,
            });
        }
        if !self.omit_jsonrpc_field {
            if let Some(map) = obj.as_object_mut() {
                map.entry("jsonrpc").or_insert_with(|| json!("2.0"));
            }
        }
        let mut line = serde_json::to_string(&obj).map_err(|e| RpcError {
            code: -32603,
            message: e.to_string(),
            data: None,
        })?;
        line.push('\n');

        let guard = self.stdin_tx.lock().map_err(|_| RpcError {
            code: -32000,
            message: "Transport stdin poisoned".to_string(),
            data: None,
        })?;
        let Some(tx) = guard.as_ref() else {
            return Err(RpcError {
                code: -32000,
                message: "Cannot write to closed live session transport".to_string(),
                data: None,
            });
        };
        tx.send(line).map_err(|_| RpcError {
            code: -32000,
            message: "Transport writer channel closed".to_string(),
            data: None,
        })
    }

    pub async fn send_request(
        &self,
        method: &str,
        params: Option<Value>,
    ) -> Result<Value, RpcError> {
        if !self.is_open() {
            let reason = self
                .inner
                .lock()
                .ok()
                .and_then(|g| g.close_reason.clone())
                .unwrap_or_else(|| "Live session is not open".to_string());
            return Err(RpcError {
                code: -32000,
                message: reason,
                data: None,
            });
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        {
            let mut inner = self.inner.lock().map_err(|_| RpcError {
                code: -32000,
                message: "Transport mutex poisoned".to_string(),
                data: None,
            })?;
            inner.pending.insert(id, tx);
        }

        let mut frame = serde_json::Map::new();
        frame.insert("id".to_string(), json!(id));
        frame.insert("method".to_string(), json!(method));
        if let Some(p) = params {
            frame.insert("params".to_string(), p);
        }

        if let Err(err) = self.write_frame(Value::Object(frame)) {
            if let Ok(mut inner) = self.inner.lock() {
                inner.pending.remove(&id);
            }
            return Err(err);
        }

        match rx.await {
            Ok(res) => res,
            Err(_) => Err(RpcError {
                code: -32000,
                message: "Transport closed while awaiting RPC response".to_string(),
                data: None,
            }),
        }
    }

    pub fn send_notification(&self, method: &str, params: Option<Value>) {
        if !self.is_open() {
            return;
        }
        let mut frame = serde_json::Map::new();
        frame.insert("method".to_string(), json!(method));
        if let Some(p) = params {
            frame.insert("params".to_string(), p);
        }
        let _ = self.write_frame(Value::Object(frame));
    }

    pub fn send_response(&self, id: Value, result: Value) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let _ = self.write_frame(json!({ "id": id, "result": result }));
    }

    pub fn send_error(&self, id: Value, code: i64, message: &str, data: Option<Value>) {
        if self.closed.load(Ordering::Acquire) {
            return;
        }
        let mut err_obj = serde_json::Map::new();
        err_obj.insert("code".to_string(), json!(code));
        err_obj.insert("message".to_string(), json!(message));
        if let Some(d) = data {
            err_obj.insert("data".to_string(), d);
        }
        let _ = self.write_frame(json!({ "id": id, "error": Value::Object(err_obj) }));
    }

    fn handle_line(&self, line: &str) {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            return;
        }
        let Ok(msg) = serde_json::from_str::<Value>(trimmed) else {
            return;
        };

        let id_val = msg.get("id").filter(|v| !v.is_null()).cloned();
        let method_opt = msg
            .get("method")
            .and_then(|v| v.as_str())
            .map(str::to_string);

        if let (Some(id), Some(method)) = (id_val.clone(), method_opt.clone()) {
            let handler = self
                .inner
                .lock()
                .ok()
                .and_then(|g| g.server_request_handler.clone());
            if let Some(cb) = handler {
                tokio::spawn(cb(msg));
            } else {
                self.send_error(
                    id,
                    -32601,
                    &format!("Unhandled server request: {method}"),
                    None,
                );
            }
            return;
        }

        if let Some(id_v) = id_val {
            if let Some(id_num) = id_v.as_u64() {
                let waiter = self
                    .inner
                    .lock()
                    .ok()
                    .and_then(|mut g| g.pending.remove(&id_num));
                if let Some(tx) = waiter {
                    if let Some(err_obj) = msg.get("error").filter(|v| !v.is_null()) {
                        let code = err_obj.get("code").and_then(|v| v.as_i64()).unwrap_or(-32000);
                        let message = err_obj
                            .get("message")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                            .unwrap_or_else(|| err_obj.to_string());
                        let data = err_obj.get("data").cloned();
                        let _ = tx.send(Err(RpcError {
                            code,
                            message,
                            data,
                        }));
                    } else {
                        let res = msg.get("result").cloned().unwrap_or(Value::Null);
                        let _ = tx.send(Ok(res));
                    }
                    return;
                }
            }
        }

        if method_opt.is_some() {
            let handler = self
                .inner
                .lock()
                .ok()
                .and_then(|g| g.notification_handler.clone());
            if let Some(cb) = handler {
                cb(msg);
            }
        }
    }

    pub async fn close(&self, reason: &str) -> TransportExitInfo {
        let notified = self.exit_notify.notified();
        {
            let inner = self.inner.lock().ok();
            if let Some(ref g) = inner {
                if let Some(ref info) = g.exit_info {
                    return info.clone();
                }
            }
        }

        if !self.closing.swap(true, Ordering::AcqRel) {
            if let Ok(mut inner) = self.inner.lock() {
                if inner.close_reason.is_none() {
                    inner.close_reason = Some(reason.to_string());
                }
            }
            if let Ok(mut tx) = self.stdin_tx.lock() {
                tx.take();
            }
            if let Some(pid) = self.pid {
                #[cfg(unix)]
                signal_process_group_or_pid(pid as i32, libc::SIGTERM);
                let pid_i32 = pid as i32;
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(3000)).await;
                    #[cfg(unix)]
                    signal_process_group_or_pid(pid_i32, libc::SIGKILL);
                });
            }
        }

        notified.await;
        self.inner
            .lock()
            .ok()
            .and_then(|g| g.exit_info.clone())
            .unwrap_or_else(|| TransportExitInfo {
                code: None,
                signal: None,
                error: None,
                reason: reason.to_string(),
                stderr: String::new(),
            })
    }

    pub fn kill_now(&self, reason: &str) {
        if !self.closing.swap(true, Ordering::AcqRel) {
            if let Ok(mut inner) = self.inner.lock() {
                if inner.close_reason.is_none() {
                    inner.close_reason = Some(reason.to_string());
                }
            }
            if let Ok(mut tx) = self.stdin_tx.lock() {
                tx.take();
            }
            if let Some(pid) = self.pid {
                #[cfg(unix)]
                signal_process_group_or_pid(pid as i32, libc::SIGTERM);
            }
        }
    }
}
