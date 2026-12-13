use rand::RngCore;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;

#[derive(Debug, Clone)]
pub struct QuickExecResult {
    pub ok: bool,
    pub code: Option<i32>,
    pub signal: Option<i32>,
    pub stdout: String,
    pub stderr: String,
    pub timed_out: bool,
    pub error: Option<String>,
}

pub fn signal_process_group_or_pid(pid: i32, sig: i32) {
    if pid <= 0 {
        return;
    }
    #[cfg(unix)]
    unsafe {
        if libc::kill(-pid, sig) != 0 {
            libc::kill(pid, sig);
        }
    }
}

pub async fn exec_file_quick(
    cmd: &str,
    args: &[&str],
    cwd: Option<&Path>,
    timeout_ms: u64,
    env: Option<&HashMap<String, String>>,
    input: Option<&str>,
) -> QuickExecResult {
    let mut command = Command::new(cmd);
    command.args(args);
    if let Some(dir) = cwd {
        command.current_dir(dir);
    }
    if let Some(env_map) = env {
        command.env_clear();
        command.envs(env_map);
    }
    command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    #[cfg(unix)]
    command.process_group(0);

    let mut child = match command.spawn() {
        Ok(c) => c,
        Err(err) => {
            return QuickExecResult {
                ok: false,
                code: None,
                signal: None,
                stdout: String::new(),
                stderr: String::new(),
                timed_out: false,
                error: Some(err.to_string()),
            };
        }
    };

    let child_pid = child.id().map(|id| id as i32);

    if let Some(mut stdin) = child.stdin.take() {
        if let Some(text) = input {
            let _ = stdin.write_all(text.as_bytes()).await;
        }
        let _ = stdin.shutdown().await;
    }

    let stdout_pipe = child.stdout.take();
    let stderr_pipe = child.stderr.take();

    let stdout_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stdout_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });
    let stderr_task = tokio::spawn(async move {
        let mut buf = Vec::new();
        if let Some(mut r) = stderr_pipe {
            let _ = r.read_to_end(&mut buf).await;
        }
        String::from_utf8_lossy(&buf).into_owned()
    });

    if timeout_ms > 0 {
        match tokio::time::timeout(Duration::from_millis(timeout_ms), child.wait()).await {
            Ok(Ok(status)) => {
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                finish_status(status, stdout, stderr)
            }
            Ok(Err(err)) => {
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                QuickExecResult {
                    ok: false,
                    code: None,
                    signal: None,
                    stdout,
                    stderr,
                    timed_out: false,
                    error: Some(err.to_string()),
                }
            }
            Err(_) => {
                if let Some(pid) = child_pid {
                    #[cfg(unix)]
                    signal_process_group_or_pid(pid, libc::SIGTERM);
                }
                let _ = tokio::time::timeout(Duration::from_millis(200), child.wait()).await;
                if let Some(pid) = child_pid {
                    tokio::spawn(async move {
                        tokio::time::sleep(Duration::from_millis(1300)).await;
                        #[cfg(unix)]
                        signal_process_group_or_pid(pid, libc::SIGKILL);
                    });
                } else {
                    let _ = child.start_kill();
                }
                stdout_task.abort();
                stderr_task.abort();
                QuickExecResult {
                    ok: false,
                    code: None,
                    signal: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    timed_out: true,
                    error: Some(format!("Command timed out after {timeout_ms}ms")),
                }
            }
        }
    } else {
        match child.wait().await {
            Ok(status) => {
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                finish_status(status, stdout, stderr)
            }
            Err(err) => {
                let stdout = stdout_task.await.unwrap_or_default();
                let stderr = stderr_task.await.unwrap_or_default();
                QuickExecResult {
                    ok: false,
                    code: None,
                    signal: None,
                    stdout,
                    stderr,
                    timed_out: false,
                    error: Some(err.to_string()),
                }
            }
        }
    }
}

fn finish_status(
    status: std::process::ExitStatus,
    stdout: String,
    stderr: String,
) -> QuickExecResult {
    #[cfg(unix)]
    let signal = {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    };
    #[cfg(not(unix))]
    let signal = None;

    let code = status.code();
    let ok = status.success();
    let error = if ok {
        None
    } else {
        let trimmed = stderr.trim();
        if !trimmed.is_empty() {
            Some(trimmed.to_string())
        } else if let Some(sig) = signal {
            Some(format!("Terminated by signal {sig}"))
        } else {
            Some(format!("Exited with code {}", code.unwrap_or(-1)))
        }
    };
    QuickExecResult {
        ok,
        code,
        signal,
        stdout,
        stderr,
        timed_out: false,
        error,
    }
}

fn temp_suffix() -> String {
    let mut b = [0u8; 6];
    rand::thread_rng().fill_bytes(&mut b);
    format!(
        "{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        b[0], b[1], b[2], b[3], b[4], b[5]
    )
}

pub fn create_empty_temp_dir(prefix: &str) -> anyhow::Result<PathBuf> {
    let dir = std::env::temp_dir().join(format!("agent-connect-{prefix}-{}", temp_suffix()));
    fs::create_dir_all(&dir)?;
    Ok(dir)
}

pub fn create_temp_file(
    prefix: &str,
    filename: &str,
    content: &str,
) -> anyhow::Result<(PathBuf, PathBuf)> {
    let dir = create_empty_temp_dir(prefix)?;
    let file_path = dir.join(filename);
    fs::write(&file_path, content)?;
    Ok((dir, file_path))
}

pub fn cleanup_paths(paths: &[PathBuf]) {
    for p in paths {
        if p.as_os_str().is_empty() {
            continue;
        }
        let Ok(meta) = fs::symlink_metadata(p) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            let _ = fs::remove_file(p);
            continue;
        }
        if meta.is_dir() {
            if let Ok(entries) = fs::read_dir(p) {
                for entry in entries.flatten() {
                    if let Ok(ft) = entry.file_type() {
                        if ft.is_symlink() {
                            let _ = fs::remove_file(entry.path());
                        }
                    }
                }
            }
            let _ = fs::remove_dir_all(p);
        } else {
            let _ = fs::remove_file(p);
        }
    }
}
