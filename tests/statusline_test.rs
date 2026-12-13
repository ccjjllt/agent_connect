use serde_json::{json, Value};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

fn strip_ansi(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' && chars.peek() == Some(&'[') {
            chars.next();
            for ch in chars.by_ref() {
                if ch == 'm' {
                    break;
                }
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn run_statusline_bin(home_dir: &Path, payload: &Value, extra_env: &[(&str, &str)]) -> (i32, String) {
    let bin = env!("CARGO_BIN_EXE_agent-connect");
    let mut cmd = Command::new(bin);
    cmd.arg("statusline")
        .env("AGENT_CONNECT_HOME", home_dir)
        .env_remove("AGENT_CONNECT_OWNER_PID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    for (k, v) in extra_env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap();
    if let Some(mut stdin) = child.stdin.take() {
        let _ = stdin.write_all(payload.to_string().as_bytes());
    }
    let output = child.wait_with_output().unwrap();
    (
        output.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&output.stdout).into_owned(),
    )
}

#[test]
fn statusline_outputs_nothing_when_missing_or_corrupt() {
    let home = tempfile::tempdir().unwrap();
    let (code1, out1) = run_statusline_bin(home.path(), &json!({ "terminal_width": 100 }), &[]);
    assert_eq!(code1, 0);
    assert_eq!(out1, "");

    fs::write(home.path().join("live.json"), "{not-valid-json").unwrap();
    let (code2, out2) = run_statusline_bin(home.path(), &json!({ "terminal_width": 100 }), &[]);
    assert_eq!(code2, 0);
    assert_eq!(out2, "");
}

#[test]
fn statusline_renders_active_recent_and_drops_dead_pid() {
    let home = tempfile::tempdir().unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let my_pid = std::process::id() as i64;
    let t_start = chrono::DateTime::from_timestamp_millis(now_ms - 14_000)
        .unwrap()
        .to_rfc3339();
    let t_q = chrono::DateTime::from_timestamp_millis(now_ms - 2_000)
        .unwrap()
        .to_rfc3339();
    let t_stale = chrono::DateTime::from_timestamp_millis(now_ms - 60_000)
        .unwrap()
        .to_rfc3339();
    let t_done = chrono::DateTime::from_timestamp_millis(now_ms - 5_000)
        .unwrap()
        .to_rfc3339();

    let payload = json!({
        "version": 1,
        "updated_at": chrono::Utc::now().to_rfc3339(),
        "agents": [
            {
                "agent_id": "ag_run1",
                "name": "architect",
                "role": "Architect",
                "backend": "codex",
                "model": "gpt-6.2-sol",
                "reasoning_effort": "xhigh",
                "context_window": 500000,
                "status": "running",
                "host_pid": my_pid,
                "started_at": t_start,
                "created_at": t_start,
                "turn_count": 2,
                "worktree_branch": "agent-connect/arch-123",
                "last_event": { "type": "item.started:command_execution", "summary": "cargo test" }
            },
            {
                "agent_id": "ag_q1",
                "name": "explorer",
                "role": Value::Null,
                "backend": "opencode",
                "model": "opencode-go/muse-ember-1.1-free",
                "reasoning_effort": "max",
                "context_window": Value::Null,
                "status": "queued",
                "host_pid": my_pid,
                "created_at": t_q,
                "turn_count": 0
            },
            {
                "agent_id": "ag_stale",
                "name": "dead-proc",
                "backend": "grok",
                "model": "grok-4.7",
                "status": "running",
                "host_pid": 999999,
                "started_at": t_stale,
                "created_at": t_stale
            },
            {
                "agent_id": "ag_done1",
                "name": "reviewer",
                "backend": "grok",
                "model": "grok-4.7",
                "reasoning_effort": "xhigh",
                "context_window": 500000,
                "status": "completed",
                "host_pid": my_pid,
                "finished_at": t_done,
                "duration_ms": 4200,
                "output_preview": "VERDICT: APPROVED"
            }
        ]
    });
    fs::write(home.path().join("live.json"), payload.to_string()).unwrap();

    let (code, stdout) = run_statusline_bin(home.path(), &json!({ "terminal_width": 120 }), &[]);
    assert_eq!(code, 0);
    let plain = strip_ansi(&stdout);
    assert!(plain.contains("Agent Connect"), "missing header: {plain}");
    assert!(plain.contains("1 running"), "missing 1 running: {plain}");
    assert!(plain.contains("1 queued"), "missing 1 queued: {plain}");
    assert!(plain.contains("1 recent"), "missing 1 recent: {plain}");
    assert!(plain.contains("[codex] gpt-6.2-sol·xhigh·500k"), "missing codex badge: {plain}");
    assert!(plain.contains("cargo test"), "missing activity: {plain}");
    assert!(plain.contains("[opencode] muse-ember-1.1-free#max"), "missing opencode badge: {plain}");
    assert!(plain.contains("[grok] grok-4.7·xhigh·500k"), "missing grok badge: {plain}");
    assert!(!plain.contains("ag_stale"), "dead-pid agent leaked: {plain}");

    // Narrow terminal truncation
    let (code_n, out_n) = run_statusline_bin(home.path(), &json!({ "terminal_width": 72 }), &[]);
    assert_eq!(code_n, 0);
    for line in strip_ansi(&out_n).trim_end().split('\n') {
        assert!(line.chars().count() <= 72, "Line exceeded 72: {line}");
    }
}

#[test]
fn statusline_isolates_owner_pid_unicode_long_duration_and_awaiting() {
    let home = tempfile::tempdir().unwrap();
    let live_dir = home.path().join("live");
    fs::create_dir_all(&live_dir).unwrap();
    let now_ms = chrono::Utc::now().timestamp_millis();
    let my_pid = std::process::id() as i64;
    let shared_cwd = home.path().join("shared-ws");
    fs::create_dir_all(&shared_cwd).unwrap();
    let shared_cwd_str = shared_cwd.to_string_lossy().into_owned();

    fs::write(
        live_dir.join("11111.json"),
        json!({
            "owner_pid": 11111,
            "updated_at": now_ms,
            "agents": [{
                "agent_id": "ag_sess_a",
                "backend": "codex",
                "model": "gpt-6.2-sol",
                "reasoning_effort": "xhigh",
                "role": "session-a-worker",
                "status": "running",
                "host_pid": my_pid,
                "cwd": shared_cwd_str,
                "started_at": now_ms - 4000,
                "last_event": "Running session A"
            }]
        })
        .to_string(),
    )
    .unwrap();

    fs::write(
        live_dir.join("22222.json"),
        json!({
            "owner_pid": 22222,
            "updated_at": now_ms,
            "agents": [{
                "agent_id": "ag_sess_b",
                "backend": "opencode",
                "model": "opencode-go/muse-ember-1.1-free",
                "reasoning_effort": "max",
                "role": "session-b-worker",
                "status": "running",
                "host_pid": my_pid,
                "cwd": shared_cwd_str,
                "started_at": now_ms - 3000,
                "last_event": "Running session B"
            }]
        })
        .to_string(),
    )
    .unwrap();

    let (ca, oa) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 120, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "11111")],
    );
    assert_eq!(ca, 0);
    let pa = strip_ansi(&oa);
    assert!(pa.contains("session-a-worker"));
    assert!(pa.contains("→ Running session A"));
    assert!(!pa.contains("session-b-worker"));

    let (cb, ob) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 120, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "22222")],
    );
    assert_eq!(cb, 0);
    let pb = strip_ansi(&ob);
    assert!(pb.contains("session-b-worker"));
    assert!(!pb.contains("session-a-worker"));

    let (cu, ou) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 120, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "33333")],
    );
    assert_eq!(cu, 0);
    assert_eq!(ou, "");

    // Emoji/unicode truncation safety
    fs::write(
        live_dir.join("44444.json"),
        json!({
            "owner_pid": 44444,
            "updated_at": now_ms,
            "agents": [{
                "agent_id": "ag_uni",
                "backend": "codex",
                "model": "gpt-6.3-astra",
                "role": "unicode-role",
                "status": "running",
                "host_pid": my_pid,
                "cwd": shared_cwd_str,
                "started_at": now_ms - 1000,
                "last_event": { "summary": "🚀".repeat(25) }
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (ce, oe) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 48, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "44444")],
    );
    assert_eq!(ce, 0);
    assert!(!strip_ansi(&oe).contains('\u{FFFD}'));

    // >= 1h duration formatting (65m -> 1h05m)
    fs::write(
        live_dir.join("55555.json"),
        json!({
            "owner_pid": 55555,
            "updated_at": now_ms,
            "agents": [{
                "agent_id": "ag_long",
                "backend": "codex",
                "model": "gpt-6.3-astra",
                "status": "running",
                "host_pid": my_pid,
                "cwd": shared_cwd_str,
                "started_at": now_ms - 3_900_000,
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (cl, ol) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 120, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "55555")],
    );
    assert_eq!(cl, 0);
    assert!(strip_ansi(&ol).contains("1h05m"), "missing 1h05m: {ol}");

    // awaiting_input (?) + queued_messages (Q2)
    fs::write(
        live_dir.join("66666.json"),
        json!({
            "owner_pid": 66666,
            "updated_at": now_ms,
            "agents": [{
                "agent_id": "ag_ask",
                "backend": "codex",
                "model": "gpt-6.3-astra",
                "status": "awaiting_input",
                "queued_messages": 2,
                "pending_input": { "summary": "Pick A or B" },
                "host_pid": my_pid,
                "cwd": shared_cwd_str,
                "started_at": now_ms - 5000,
            }]
        })
        .to_string(),
    )
    .unwrap();
    let (ca2, oa2) = run_statusline_bin(
        home.path(),
        &json!({ "terminal_width": 120, "cwd": shared_cwd_str }),
        &[("AGENT_CONNECT_OWNER_PID", "66666")],
    );
    assert_eq!(ca2, 0);
    let pa2 = strip_ansi(&oa2);
    assert!(pa2.contains("1 awaiting"), "missing 1 awaiting: {pa2}");
    assert!(pa2.contains("Q2"), "missing Q2 badge: {pa2}");
    assert!(pa2.contains("? Pick A or B"), "missing pending summary: {pa2}");
}
