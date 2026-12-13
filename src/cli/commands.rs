use crate::cli::install_agy::check_agy_status;
use crate::core::types::AgentRunRequest;
use crate::utils::paths::resolve_binary;
use crate::utils::text::parse_context_window_str;
use crate::BridgeContext;
use serde_json::{json, Value};
use std::collections::HashMap;

#[derive(Debug, Default)]
pub struct ParsedCliArgs {
    pub flags: HashMap<String, String>,
    pub bool_flags: std::collections::HashSet<String>,
    pub positional: Vec<String>,
}

pub fn parse_cli_args(args: &[String]) -> ParsedCliArgs {
    let bool_names = [
        "json",
        "refresh",
        "include-hidden",
        "worktree",
        "uninstall",
        "force-statusline",
        "help",
        "h",
    ];
    let mut out = ParsedCliArgs::default();
    let mut i = 0;
    while i < args.len() {
        let arg = &args[i];
        if arg == "--" {
            out.positional.extend(args[i + 1..].iter().cloned());
            break;
        }
        if let Some(key) = arg.strip_prefix("--") {
            if let Some((k, v)) = key.split_once('=') {
                out.flags.insert(k.to_string(), v.to_string());
            } else if bool_names.contains(&key) {
                out.bool_flags.insert(key.to_string());
            } else if let Some(next) = args.get(i + 1) {
                if !next.starts_with("--") {
                    out.flags.insert(key.to_string(), next.clone());
                    i += 1;
                } else {
                    out.bool_flags.insert(key.to_string());
                }
            } else {
                out.bool_flags.insert(key.to_string());
            }
        } else if arg.starts_with('-') && arg.len() == 2 {
            let short = &arg[1..];
            if bool_names.contains(&short) {
                out.bool_flags.insert(short.to_string());
            } else if let Some(next) = args.get(i + 1) {
                out.flags.insert(short.to_string(), next.clone());
                i += 1;
            } else {
                out.bool_flags.insert(short.to_string());
            }
        } else {
            out.positional.push(arg.clone());
        }
        i += 1;
    }
    out
}

pub async fn cmd_doctor(parsed: &ParsedCliArgs) -> i32 {
    let ctx = BridgeContext::new(None, None, None, None);
    let backends = ctx.registry.list_backends(&ctx.config).await;
    let agy_bin = resolve_binary(&["agy"], None, None);
    let agy_status = check_agy_status();
    let cwd_display = std::env::current_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default();

    if parsed.bool_flags.contains("json") {
        let report = json!({
            "runtime": "rust",
            "version": env!("CARGO_PKG_VERSION"),
            "cwd": cwd_display,
            "backends": backends,
            "antigravity": {
                "agy_bin": agy_bin.map(|p| p.to_string_lossy().into_owned()),
                "mcp_registered": agy_status.mcp_registered,
                "mcp_config_path": agy_status.mcp_config_path,
                "skill_installed": agy_status.skill_installed,
                "skill_path": agy_status.skill_path,
                "status_line": agy_status.status_line,
                "custom_agents": agy_status.custom_agents,
            }
        });
        println!(
            "{}",
            serde_json::to_string_pretty(&report).unwrap_or_default()
        );
        return 0;
    }

    println!(
        "Agent Connect Doctor (Rust v{})",
        env!("CARGO_PKG_VERSION")
    );
    println!("{}", "=".repeat(50));
    for b in &backends {
        let status = if !b.installed {
            "MISSING"
        } else if b.authenticated {
            "READY"
        } else {
            "INSTALLED (NEEDS AUTH)"
        };
        println!("\n[{}] {status}", b.id);
        println!(
            "  bin:           {}",
            b.bin_path.as_deref().unwrap_or("(not found)")
        );
        println!(
            "  version:       {}",
            b.version.as_deref().unwrap_or("-")
        );
        println!(
            "  defaultModel:  {}",
            b.default_model.as_deref().unwrap_or("-")
        );
        println!(
            "  models:        {} visible ({} total)",
            b.model_count, b.total_model_count
        );
        println!("  auth:          {}", b.auth_note);
    }

    println!("\n[antigravity integration]");
    println!(
        "  agy binary:    {}",
        agy_bin
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|| "(not found)".to_string())
    );
    println!(
        "  MCP server:    {}",
        if agy_status.mcp_registered {
            "registered (agent-connect)"
        } else {
            "not registered (run: agent-connect install-agy)"
        }
    );
    println!(
        "  Skill:         {}",
        if agy_status.skill_installed {
            agy_status.skill_path.to_string_lossy().into_owned()
        } else {
            "not installed".to_string()
        }
    );
    println!(
        "  StatusLine:    {}",
        if agy_status
            .status_line
            .get("configured")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
        {
            let swd = agy_status
                .status_line
                .get("stack_with_default")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            format!("enabled (stack_with_default={swd})")
        } else {
            "not configured (run: agent-connect install-agy)".to_string()
        }
    );
    println!(
        "  Subagents:     {}",
        if agy_status.custom_agents.is_empty() {
            "not installed".to_string()
        } else {
            agy_status.custom_agents.join(", ")
        }
    );
    0
}

pub async fn cmd_models(parsed: &ParsedCliArgs) -> i32 {
    let ctx = BridgeContext::new(None, None, None, None);
    let backend = parsed
        .positional
        .first()
        .or_else(|| parsed.flags.get("backend"))
        .map(String::as_str)
        .unwrap_or("all");
    let query = parsed
        .flags
        .get("query")
        .or_else(|| parsed.flags.get("q"))
        .map(String::as_str);
    let provider = parsed
        .flags
        .get("provider")
        .or_else(|| parsed.flags.get("p"))
        .map(String::as_str);
    let include_hidden = parsed.bool_flags.contains("include-hidden");
    let refresh = parsed.bool_flags.contains("refresh");

    let res = match ctx
        .registry
        .list_models(&ctx.config, backend, include_hidden, query, provider, refresh)
        .await
    {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };

    if parsed.bool_flags.contains("json") {
        println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        return 0;
    }

    let list: Vec<Value> = if let Some(arr) = res.get("backends").and_then(|v| v.as_array()) {
        arr.clone()
    } else {
        vec![res]
    };

    for entry in list {
        let bname = entry
            .get("backend")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_ascii_uppercase();
        let empty = Vec::new();
        let models = entry
            .get("models")
            .and_then(|v| v.as_array())
            .unwrap_or(&empty);
        println!("\n=== {bname} ({} models) ===", models.len());
        if let Some(dm) = entry.get("default_model").and_then(|v| v.as_str()) {
            println!("Default: {dm}");
        }
        for m in models {
            let id = m.get("id").and_then(|v| v.as_str()).unwrap_or("");
            let efforts = m
                .get("reasoning_efforts")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|x| x.as_str())
                        .collect::<Vec<_>>()
                        .join(",")
                })
                .filter(|s| !s.is_empty())
                .map(|s| format!(" [efforts: {s}]"))
                .unwrap_or_default();
            let ctx_win = if let Some(cws) = m.get("context_windows").and_then(|v| v.as_array()) {
                if cws.len() > 1 {
                    let parts: Vec<String> = cws
                        .iter()
                        .filter_map(|x| x.as_u64())
                        .map(|w| format!("{}k", (w as f64 / 1000.0).round() as u64))
                        .collect();
                    format!(" ({})", parts.join("/"))
                } else {
                    m.get("context_window")
                        .and_then(|v| v.as_u64())
                        .map(|w| format!(" ({}k)", (w as f64 / 1000.0).round() as u64))
                        .unwrap_or_default()
                }
            } else {
                m.get("context_window")
                    .and_then(|v| v.as_u64())
                    .map(|w| format!(" ({}k)", (w as f64 / 1000.0).round() as u64))
                    .unwrap_or_default()
            };
            println!("  - {id}{ctx_win}{efforts}");
        }
        if let Some(agents) = entry.get("agents").and_then(|v| v.as_array()) {
            if !agents.is_empty() {
                let list_str: Vec<String> = agents
                    .iter()
                    .filter_map(|a| {
                        let id = a.get("id").and_then(|v| v.as_str())?;
                        let mode = a.get("mode").and_then(|v| v.as_str()).unwrap_or("");
                        Some(format!("{id} ({mode})"))
                    })
                    .collect();
                println!("Agents: {}", list_str.join(", "));
            }
        }
    }
    0
}

pub async fn cmd_run(parsed: &ParsedCliArgs) -> i32 {
    let backend = parsed
        .positional
        .first()
        .or_else(|| parsed.flags.get("backend"))
        .cloned();
    let prompt = parsed
        .flags
        .get("prompt")
        .or_else(|| parsed.flags.get("p"))
        .cloned()
        .unwrap_or_else(|| {
            if parsed.positional.len() > 1 {
                parsed.positional[1..].join(" ")
            } else {
                String::new()
            }
        });

    if backend.is_none() || prompt.is_empty() {
        eprintln!("Usage: agent-connect run <codex|opencode|grok> --prompt \"...\" [--model ...] [--effort ...] [--context-window 500k] [--timeout-ms 0] [--wait-timeout 120000] [--cwd ...] [--mode ...] [--worktree]");
        return 1;
    }

    let ctx_win_val = parsed
        .flags
        .get("context-window")
        .or_else(|| parsed.flags.get("context_window"))
        .and_then(|s| match parse_context_window_str(s) {
            Ok(Some(n)) => Some(json!(n)),
            _ => Some(json!(s)),
        });

    let timeout_ms = parsed
        .flags
        .get("timeout")
        .or_else(|| parsed.flags.get("timeout-ms"))
        .and_then(|s| s.parse::<i64>().ok());
    let wait_timeout_ms = parsed
        .flags
        .get("wait-timeout")
        .and_then(|s| s.parse::<i64>().ok())
        .or(Some(0));

    let req = AgentRunRequest {
        backend,
        prompt,
        model: parsed
            .flags
            .get("model")
            .or_else(|| parsed.flags.get("m"))
            .cloned(),
        reasoning_effort: parsed
            .flags
            .get("effort")
            .or_else(|| parsed.flags.get("reasoning-effort"))
            .cloned(),
        context_window: ctx_win_val,
        timeout_ms,
        wait_timeout_ms,
        cwd: parsed.flags.get("cwd").cloned(),
        permission_mode: parsed
            .flags
            .get("mode")
            .or_else(|| parsed.flags.get("permission-mode"))
            .cloned(),
        role: parsed.flags.get("role").cloned(),
        worktree: Some(parsed.bool_flags.contains("worktree")),
        transport: parsed.flags.get("transport").cloned(),
        ..Default::default()
    };

    let ctx = BridgeContext::new(None, None, None, None);
    let res = match ctx.runner.run_agent(req, None, None).await {
        Ok(v) => v,
        Err(e) => {
            eprintln!("Error: {e}");
            return 1;
        }
    };
    ctx.runner.cleanup_all_running();
    ctx.store.flush_now();

    if parsed.bool_flags.contains("json") {
        println!("{}", serde_json::to_string_pretty(&res).unwrap_or_default());
        return if res.get("status").and_then(|v| v.as_str()) == Some("completed") {
            0
        } else {
            1
        };
    }

    let status = res.get("status").and_then(|v| v.as_str()).unwrap_or("-");
    let b = res.get("backend").and_then(|v| v.as_str()).unwrap_or("-");
    let m = res
        .get("model")
        .and_then(|v| v.as_str())
        .unwrap_or("(default)");
    let sid = res
        .get("session_id")
        .and_then(|v| v.as_str())
        .unwrap_or("-");
    println!("Status: {status} | Backend: {b} | Model: {m} | Session: {sid}");
    if let Some(err) = res.get("error").and_then(|v| v.as_str()) {
        eprintln!("Error: {err}");
    }
    if let Some(txt) = res
        .get("output_text")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
    {
        println!("\n{txt}");
    }
    if status == "completed" { 0 } else { 1 }
}
