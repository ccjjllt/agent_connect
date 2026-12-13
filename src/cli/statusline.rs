use crate::utils::paths::{get_agent_connect_home, get_parent_pid, is_pid_alive};
use serde_json::Value;
use std::fs;
use std::io::{self, IsTerminal, Write};
use std::path::{Path, PathBuf};
use unicode_width::UnicodeWidthChar;

const RESET: &str = "\x1b[0m";
const BOLD: &str = "\x1b[1m";
const DIM: &str = "\x1b[2m";
const CYAN: &str = "\x1b[36m";
const GREEN: &str = "\x1b[32m";
const YELLOW: &str = "\x1b[33m";
const RED: &str = "\x1b[31m";
const MAGENTA: &str = "\x1b[35m";
const BLUE: &str = "\x1b[34m";
const GRAY: &str = "\x1b[90m";

fn find_session_live_file(home_dir: &Path) -> (Option<PathBuf>, bool) {
    let live_dir = home_dir.join("live");
    if let Ok(explicit_pid) = std::env::var("AGENT_CONNECT_OWNER_PID") {
        let trimmed = explicit_pid.trim();
        if !trimmed.is_empty() {
            let explicit = live_dir.join(format!("{trimmed}.json"));
            return (explicit.exists().then_some(explicit), false);
        }
    }

    if live_dir.exists() {
        let ppid = unsafe { libc::getppid() as i64 };
        let direct = live_dir.join(format!("{ppid}.json"));
        if direct.exists() {
            return (Some(direct), false);
        }
        let mut pid = ppid;
        for _ in 0..4 {
            let parent = get_parent_pid(pid);
            if parent <= 1 || parent == pid {
                break;
            }
            let cand = live_dir.join(format!("{parent}.json"));
            if cand.exists() {
                return (Some(cand), false);
            }
            pid = parent;
        }
        return (None, false);
    }

    let legacy = home_dir.join("live.json");
    (legacy.exists().then_some(legacy), true)
}

fn read_stdin_quick(max_wait_ms: i32) -> String {
    if io::stdin().is_terminal() {
        return String::new();
    }
    #[cfg(unix)]
    {
        use std::os::unix::io::AsRawFd;
        let stdin = io::stdin();
        let fd = stdin.as_raw_fd();

        // Save flags, read available non-blocking chunks up to deadline
        let old_flags = unsafe { libc::fcntl(fd, libc::F_GETFL) };
        if old_flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, old_flags | libc::O_NONBLOCK) };
        }

        let start = std::time::Instant::now();
        let mut buf = Vec::with_capacity(512);
        let mut tmp = [0u8; 4096];

        loop {
            let elapsed = start.elapsed().as_millis() as i32;
            let remaining = max_wait_ms - elapsed;
            if remaining <= 0 {
                break;
            }
            let mut pfd = libc::pollfd {
                fd,
                events: libc::POLLIN,
                revents: 0,
            };
            let rc = unsafe { libc::poll(&mut pfd, 1, remaining) };
            if rc <= 0 {
                break;
            }
            let n = unsafe { libc::read(fd, tmp.as_mut_ptr() as *mut libc::c_void, tmp.len()) };
            if n > 0 {
                buf.extend_from_slice(&tmp[..n as usize]);
                if let Ok(s) = std::str::from_utf8(&buf) {
                    let tr = s.trim();
                    if tr.ends_with('}') && serde_json::from_str::<Value>(tr).is_ok() {
                        break;
                    }
                }
            } else if n == 0 {
                break;
            } else {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::WouldBlock {
                    continue;
                }
                break;
            }
        }

        if old_flags >= 0 {
            unsafe { libc::fcntl(fd, libc::F_SETFL, old_flags) };
        }
        String::from_utf8_lossy(&buf).into_owned()
    }
    #[cfg(not(unix))]
    {
        let mut s = String::new();
        let _ = io::stdin().read_to_string(&mut s);
        s
    }
}

fn parse_ts_ms(v: Option<&Value>) -> Option<i64> {
    let val = v?;
    if let Some(n) = val.as_i64() {
        return Some(n);
    }
    if let Some(f) = val.as_f64() {
        if f.is_finite() {
            return Some(f as i64);
        }
    }
    if let Some(s) = val.as_str() {
        let t = s.trim();
        if t.is_empty() {
            return None;
        }
        if let Ok(n) = t.parse::<i64>() {
            return Some(n);
        }
        if let Ok(dt) = chrono::DateTime::parse_from_rfc3339(t) {
            return Some(dt.timestamp_millis());
        }
    }
    None
}

fn format_duration(ms: i64) -> String {
    if ms < 0 {
        return String::new();
    }
    if ms < 1000 {
        return format!("{ms}ms");
    }
    let secs = (ms as f64) / 1000.0;
    if secs < 10.0 {
        return format!("{secs:.1}s");
    }
    let total_sec = secs.round() as i64;
    if total_sec < 60 {
        return format!("{total_sec}s");
    }
    if total_sec < 3600 {
        let mins = total_sec / 60;
        let rem = total_sec % 60;
        return format!("{mins}m{rem:02}s");
    }
    let hours = total_sec / 3600;
    let mins = (total_sec % 3600) / 60;
    format!("{hours}h{mins:02}m")
}

fn format_context_short(tokens: u64) -> String {
    if tokens == 0 {
        return String::new();
    }
    if tokens >= 1_000_000 {
        let m = (tokens as f64) / 1_000_000.0;
        if (m - m.round()).abs() < 1e-9 {
            return format!("{}m", m.round() as u64);
        }
        return format!("{m:.1}m");
    }
    if tokens >= 1000 {
        return format!("{}k", (tokens as f64 / 1000.0).round() as u64);
    }
    tokens.to_string()
}

fn compact_text(text: &str, max_len: usize) -> String {
    let one_line: String = text.split_whitespace().collect::<Vec<_>>().join(" ");
    if one_line.is_empty() {
        return String::new();
    }
    if one_line.chars().count() <= max_len {
        return one_line;
    }
    let take_n = max_len.saturating_sub(1).max(1);
    let mut out: String = one_line.chars().take(take_n).collect();
    out.push('…');
    out
}

fn strip_ansi_visible_chars(s: &str) -> Vec<char> {
    let mut out = Vec::new();
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 27 && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some(rel) = s[i + 2..].find('m') {
                i += 2 + rel + 1;
                continue;
            }
        }
        if let Some(ch) = s[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    out
}

pub fn truncate_ansi(s: &str, max_visible_width: usize) -> String {
    let limit = max_visible_width.max(20);
    let mut visible = 0usize;
    let mut out = String::with_capacity(s.len());
    let mut i = 0usize;
    let mut saw_ansi = false;
    let bytes = s.as_bytes();

    while i < bytes.len() {
        if bytes[i] == 27 && i + 1 < bytes.len() && bytes[i + 1] == b'[' {
            if let Some(rel) = s[i + 2..].find('m') {
                let end = i + 2 + rel + 1;
                out.push_str(&s[i..end]);
                saw_ansi = true;
                i = end;
                continue;
            }
        }
        let Some(ch) = s[i..].chars().next() else {
            break;
        };
        let cw = UnicodeWidthChar::width(ch).unwrap_or(1).max(1);
        if visible + cw >= limit {
            let rest_chars = strip_ansi_visible_chars(&s[i..]);
            let rest_width: usize = rest_chars
                .iter()
                .map(|c| UnicodeWidthChar::width(*c).unwrap_or(1).max(1))
                .sum();
            if rest_width <= 1 && visible + rest_width <= limit {
                out.push_str(&s[i..]);
                break;
            }
            out.push('…');
            if saw_ansi {
                out.push_str(RESET);
            }
            return out;
        }
        out.push(ch);
        visible += cw;
        i += ch.len_utf8();
    }
    out
}

fn status_badge(status: &str) -> String {
    match status {
        "running" => format!("{CYAN}●{RESET}"),
        "awaiting_input" => format!("{YELLOW}?{RESET}"),
        "queued" => format!("{YELLOW}◌{RESET}"),
        "completed" => format!("{GREEN}✓{RESET}"),
        "failed" | "timed_out" => format!("{RED}✗{RESET}"),
        _ => format!("{GRAY}⊘{RESET}"),
    }
}

fn backend_color(backend: &str) -> &'static str {
    match backend {
        "codex" => GREEN,
        "opencode" => BLUE,
        "grok" => MAGENTA,
        _ => CYAN,
    }
}

fn format_model_tag(agent: &Value) -> String {
    let backend = agent.get("backend").and_then(|v| v.as_str()).unwrap_or("");
    let mut model = agent
        .get("model")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .unwrap_or("default")
        .to_string();
    if backend == "opencode" {
        if let Some((_, rest)) = model.split_once('/') {
            model = rest.to_string();
        }
    }
    let eff = agent
        .get("reasoning_effort")
        .and_then(|v| v.as_str())
        .filter(|e| !e.is_empty() && !model.contains(&format!("#{e}")))
        .map(|e| {
            if backend == "opencode" {
                format!("#{e}")
            } else {
                format!("·{e}")
            }
        })
        .unwrap_or_default();
    let ctx = agent
        .get("context_window")
        .and_then(|v| v.as_u64())
        .map(|t| {
            let s = format_context_short(t);
            if s.is_empty() {
                String::new()
            } else {
                format!("·{s}")
            }
        })
        .unwrap_or_default();
    format!("{model}{eff}{ctx}")
}

fn format_agent_line(agent: &Value, now_ms: i64, term_width: usize) -> String {
    let status = agent
        .get("status")
        .and_then(|v| v.as_str())
        .unwrap_or("unknown");
    let backend = agent
        .get("backend")
        .and_then(|v| v.as_str())
        .unwrap_or("agent");
    let agent_id = agent
        .get("agent_id")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let glyph = status_badge(status);
    let b_color = backend_color(backend);
    let backend_tag = format!("{b_color}[{backend}]{RESET}");
    let model_tag = format!("{BOLD}{}{RESET}", format_model_tag(agent));

    let label = agent
        .get("role")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            agent
                .get("name")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty() && *s != agent_id)
        })
        .unwrap_or("");
    let label_part = if label.is_empty() {
        String::new()
    } else {
        format!(" {DIM}({}){RESET}", compact_text(label, 18))
    };

    let timing_ms = if matches!(status, "running" | "queued" | "awaiting_input") {
        parse_ts_ms(agent.get("started_at").filter(|v| !v.is_null()).or_else(|| agent.get("created_at")))
            .map(|ref_ts| (now_ms - ref_ts).max(0))
    } else {
        agent.get("duration_ms").and_then(|v| v.as_i64())
    };
    let timing_str = timing_ms.map(format_duration).unwrap_or_default();

    let mut badges = Vec::new();
    if !timing_str.is_empty() {
        badges.push(timing_str);
    }
    if agent
        .get("worktree_branch")
        .and_then(|v| v.as_str())
        .is_some_and(|s| !s.is_empty())
    {
        badges.push("wt".to_string());
    }
    if let Some(q) = agent.get("queued_messages").and_then(|v| v.as_u64()) {
        if q > 0 {
            badges.push(format!("Q{q}"));
        }
    }
    if let Some(tc) = agent.get("turn_count").and_then(|v| v.as_u64()) {
        if tc > 1 {
            badges.push(format!("T{tc}"));
        }
    }
    let meta_part = if badges.is_empty() {
        String::new()
    } else {
        format!(" {GRAY}{}{RESET}", badges.join("·"))
    };

    let activity = match status {
        "awaiting_input" => {
            let q_text = agent
                .get("pending_input")
                .and_then(|p| p.get("summary"))
                .and_then(|v| v.as_str())
                .unwrap_or("awaiting input");
            format!(" {YELLOW}? {}{RESET}", compact_text(q_text, 38))
        }
        "running" => {
            let last_summary = agent
                .get("last_event")
                .and_then(|le| {
                    le.as_str()
                        .or_else(|| le.get("summary").and_then(|v| v.as_str()))
                })
                .filter(|s| !s.is_empty());
            if let Some(ls) = last_summary {
                format!(" {DIM}→ {}{RESET}", compact_text(ls, 36))
            } else if let Some(prev) = agent
                .get("output_preview")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                format!(" {DIM}→ {}{RESET}", compact_text(prev, 36))
            } else {
                format!(" {DIM}→ working…{RESET}")
            }
        }
        "queued" => format!(" {YELLOW}queued{RESET}"),
        "failed" | "timed_out" => {
            let err_txt = agent
                .get("error_preview")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .unwrap_or(status);
            format!(" {RED}{}{RESET}", compact_text(err_txt, 40))
        }
        "completed" => {
            if let Some(prev) = agent
                .get("output_preview")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                format!(" {DIM}→ {}{RESET}", compact_text(prev, 38))
            } else {
                format!(" {GREEN}done{RESET}")
            }
        }
        other => format!(" {GRAY}{other}{RESET}"),
    };

    let id_part = format!(" {GRAY}{agent_id}{RESET}");
    let raw_line = format!("  {glyph} {backend_tag} {model_tag}{label_part}{meta_part}{activity}{id_part}");
    truncate_ansi(&raw_line, term_width)
}

pub fn render_statusline() -> String {
    let raw_stdin = read_stdin_quick(80);
    let mut term_width: usize = std::env::var("COLUMNS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(100);
    let mut workspace_dir: Option<PathBuf> = None;

    let trimmed = raw_stdin.trim();
    if !trimmed.is_empty() {
        if let Ok(payload) = serde_json::from_str::<Value>(trimmed) {
            if let Some(tw) = payload.get("terminal_width").and_then(|v| v.as_u64()) {
                if tw > 0 {
                    term_width = tw as usize;
                }
            }
            if let Some(ws) = payload
                .get("workspace")
                .and_then(|w| w.get("current_dir"))
                .or_else(|| payload.get("cwd"))
                .and_then(|v| v.as_str())
            {
                workspace_dir = Some(PathBuf::from(ws));
            }
        }
    }
    term_width = term_width.clamp(40, 240);

    let home_dir = get_agent_connect_home();
    let (live_file_opt, is_legacy) = find_session_live_file(&home_dir);
    let Some(live_file) = live_file_opt else {
        return String::new();
    };
    let Ok(raw_json) = fs::read_to_string(&live_file) else {
        return String::new();
    };
    let Ok(data) = serde_json::from_str::<Value>(&raw_json) else {
        return String::new();
    };
    let mut entries = data
        .get("agents")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();

    if is_legacy {
        if let Some(ref ws) = workspace_dir {
            let norm_ws = fs::canonicalize(ws).unwrap_or_else(|_| ws.clone());
            entries.retain(|a| {
                let Some(cwd_s) = a.get("cwd").and_then(|v| v.as_str()) else {
                    return false;
                };
                let norm_cwd =
                    fs::canonicalize(cwd_s).unwrap_or_else(|_| PathBuf::from(cwd_s));
                norm_cwd == norm_ws || norm_cwd.starts_with(&norm_ws)
            });
        }
    }
    if entries.is_empty() {
        return String::new();
    }

    let now_ms = chrono::Utc::now().timestamp_millis();
    let recent_sec: i64 = std::env::var("AGENT_CONNECT_STATUSLINE_RECENT_SEC")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(180)
        .max(0);
    let recent_window_ms = recent_sec * 1000;

    let mut active = Vec::new();
    let mut recent = Vec::new();

    for agent in entries {
        let Some(aid) = agent.get("agent_id").and_then(|v| v.as_str()) else {
            continue;
        };
        if aid.is_empty() {
            continue;
        }
        let status = agent.get("status").and_then(|v| v.as_str()).unwrap_or("");
        if matches!(status, "running" | "queued" | "awaiting_input") {
            let host_pid = agent.get("host_pid").and_then(|v| v.as_i64()).unwrap_or(0);
            if is_pid_alive(host_pid) {
                active.push(agent);
            }
        } else if let Some(fin_ts) = parse_ts_ms(
            agent
                .get("finished_at")
                .filter(|v| !v.is_null())
                .or_else(|| agent.get("created_at")),
        ) {
            if now_ms - fin_ts <= recent_window_ms {
                recent.push(agent);
            }
        }
    }

    let max_recent = if active.is_empty() { 4 } else { 3 };
    let shown_recent: Vec<Value> = recent.into_iter().take(max_recent).collect();
    if active.is_empty() && shown_recent.is_empty() {
        return String::new();
    }

    let running_count = active
        .iter()
        .filter(|a| a.get("status").and_then(|v| v.as_str()) == Some("running"))
        .count();
    let awaiting_count = active
        .iter()
        .filter(|a| a.get("status").and_then(|v| v.as_str()) == Some("awaiting_input"))
        .count();
    let queued_count = active
        .iter()
        .filter(|a| a.get("status").and_then(|v| v.as_str()) == Some("queued"))
        .count();
    let done_count = shown_recent.len();

    let mut summary_parts = Vec::new();
    if running_count > 0 {
        summary_parts.push(format!("{CYAN}{running_count} running{RESET}"));
    }
    if awaiting_count > 0 {
        summary_parts.push(format!("{YELLOW}{awaiting_count} awaiting{RESET}"));
    }
    if queued_count > 0 {
        summary_parts.push(format!("{YELLOW}{queued_count} queued{RESET}"));
    }
    if done_count > 0 {
        summary_parts.push(format!("{GREEN}{done_count} recent{RESET}"));
    }

    let sep = format!("{GRAY} · ");
    let header_raw = format!(
        "{BOLD}{CYAN}⚡ Agent Connect{RESET} {GRAY}({}{GRAY}){RESET}",
        summary_parts.join(&sep)
    );
    let header = truncate_ansi(&header_raw, term_width);

    let mut display_list = Vec::with_capacity(active.len() + shown_recent.len());
    display_list.extend(active);
    display_list.extend(shown_recent);

    let max_rows = 6usize;
    let total_display = display_list.len();
    let visible_rows = display_list.into_iter().take(max_rows);

    let mut lines = Vec::with_capacity(max_rows + 2);
    lines.push(header);
    for a in visible_rows {
        lines.push(format_agent_line(&a, now_ms, term_width));
    }
    if total_display > max_rows {
        let hidden_count = total_display - max_rows;
        lines.push(truncate_ansi(
            &format!("  {GRAY}+{hidden_count} more agent(s){RESET}"),
            term_width,
        ));
    }

    format!("{}\n", lines.join("\n"))
}

pub fn run_sync() -> ! {
    let rendered = render_statusline();
    if !rendered.is_empty() {
        let mut out = io::stdout().lock();
        let _ = out.write_all(rendered.as_bytes());
        let _ = out.flush();
    }
    std::process::exit(0);
}
