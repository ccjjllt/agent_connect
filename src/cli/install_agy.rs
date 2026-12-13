use crate::cli::commands::ParsedCliArgs;
use crate::utils::exec::exec_file_quick;
use crate::utils::paths::{build_child_env, get_home_dir, resolve_binary};
use serde_json::{json, Value};
use std::fs;
use std::path::{Path, PathBuf};

const CUSTOM_AGENTS: [&str; 3] = ["codex-agent", "opencode-agent", "grok-agent"];

const EMBEDDED_SKILL: &str = include_str!("../../antigravity/skills/agent-connect/SKILL.md");
const EMBEDDED_CODEX_AGENT: &str = include_str!("../../antigravity/agents/codex-agent.md");
const EMBEDDED_OPENCODE_AGENT: &str = include_str!("../../antigravity/agents/opencode-agent.md");
const EMBEDDED_GROK_AGENT: &str = include_str!("../../antigravity/agents/grok-agent.md");

fn get_agy_mcp_config_path() -> PathBuf {
    get_home_dir().join(".gemini/config/mcp_config.json")
}

fn get_agy_skill_target_path() -> PathBuf {
    get_home_dir().join(".gemini/config/skills/agent-connect/SKILL.md")
}

fn get_agy_agents_dir() -> PathBuf {
    get_home_dir().join(".gemini/config/agents")
}

fn get_agy_settings_path() -> PathBuf {
    get_home_dir().join(".gemini/antigravity-cli/settings.json")
}

fn get_local_bin_symlink_path() -> PathBuf {
    get_home_dir().join(".local/bin/agent-connect")
}

fn read_agy_settings() -> Option<Value> {
    let raw = fs::read_to_string(get_agy_settings_path()).ok()?;
    serde_json::from_str(&raw).ok()
}

fn resolve_project_root() -> Option<PathBuf> {
    let check = |p: &Path| {
        p.join("antigravity/skills/agent-connect/SKILL.md").exists()
            && p.join("antigravity/agents/codex-agent.md").exists()
    };
    if let Ok(exe) = std::env::current_exe() {
        let mut cur = exe.parent();
        while let Some(d) = cur {
            if check(d) {
                return Some(d.to_path_buf());
            }
            cur = d.parent();
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let mut cur = Some(cwd.as_path());
        while let Some(d) = cur {
            if check(d) {
                return Some(d.to_path_buf());
            }
            cur = d.parent();
        }
    }
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    if check(manifest) {
        return Some(manifest.to_path_buf());
    }
    None
}

pub struct AgyStatus {
    pub mcp_registered: bool,
    pub mcp_config_path: PathBuf,
    pub skill_installed: bool,
    pub skill_path: PathBuf,
    pub status_line: Value,
    pub custom_agents: Vec<String>,
}

pub fn check_agy_status() -> AgyStatus {
    let mcp_config_path = get_agy_mcp_config_path();
    let mcp_registered = fs::read_to_string(&mcp_config_path)
        .ok()
        .and_then(|s| serde_json::from_str::<Value>(&s).ok())
        .and_then(|v| v.get("mcpServers")?.get("agent-connect").cloned())
        .is_some();

    let skill_path = get_agy_skill_target_path();
    let skill_installed = skill_path.exists();

    let agents_dir = get_agy_agents_dir();
    let custom_agents = CUSTOM_AGENTS
        .iter()
        .filter(|name| {
            agents_dir.join(format!("{name}.md")).exists() || agents_dir.join(name).join("agent.md").exists()
        })
        .map(|s| (*s).to_string())
        .collect();

    let settings = read_agy_settings();
    let sl = settings.as_ref().and_then(|s| s.get("statusLine"));
    let cmd = sl
        .and_then(|x| x.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("");
    let is_ours = cmd.contains("agent-connect") || cmd.contains("statusline");
    let configured = sl.is_some_and(|x| {
        x.get("enabled").and_then(|v| v.as_bool()) != Some(false) && is_ours
    });
    let stack_with_default = sl
        .and_then(|x| x.get("stack_with_default"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    let status_line = json!({
        "configured": configured,
        "stack_with_default": stack_with_default,
        "command": if cmd.is_empty() { Value::Null } else { json!(cmd) },
        "settings_path": get_agy_settings_path(),
    });

    AgyStatus {
        mcp_registered,
        mcp_config_path,
        skill_installed,
        skill_path,
        status_line,
        custom_agents,
    }
}

pub async fn cmd_install_agy(parsed: &ParsedCliArgs) -> i32 {
    let exe_path = match std::env::current_exe() {
        Ok(p) => fs::canonicalize(&p).unwrap_or(p),
        Err(e) => {
            eprintln!("Failed to resolve current executable: {e}");
            return 1;
        }
    };
    let exe_str = exe_path.to_string_lossy().into_owned();
    let agy_bin = resolve_binary(&["agy"], None, None);
    let skill_dst = get_agy_skill_target_path();
    let agents_dir = get_agy_agents_dir();
    let settings_path = get_agy_settings_path();
    let symlink_path = get_local_bin_symlink_path();

    if parsed.bool_flags.contains("uninstall") {
        if let Some(ref agy) = agy_bin {
            let env = build_child_env(None);
            let _ = exec_file_quick(
                &agy.to_string_lossy(),
                &["mcp", "remove", "agent-connect"],
                None,
                10_000,
                Some(&env),
                None,
            )
            .await;
        } else {
            let cfg_path = get_agy_mcp_config_path();
            if let Ok(raw) = fs::read_to_string(&cfg_path) {
                if let Ok(mut cfg) = serde_json::from_str::<Value>(&raw) {
                    if let Some(servers) = cfg.get_mut("mcpServers").and_then(|v| v.as_object_mut())
                    {
                        if servers.remove("agent-connect").is_some() {
                            if let Ok(s) = serde_json::to_string_pretty(&cfg) {
                                let _ = fs::write(&cfg_path, format!("{s}\n"));
                            }
                        }
                    }
                }
            }
        }
        if let Some(skill_dir) = skill_dst.parent() {
            let _ = fs::remove_dir_all(skill_dir);
        }
        for name in CUSTOM_AGENTS {
            let _ = fs::remove_file(agents_dir.join(format!("{name}.md")));
            let _ = fs::remove_dir_all(agents_dir.join(name));
        }
        if let Some(mut settings) = read_agy_settings() {
            let cmd = settings
                .get("statusLine")
                .and_then(|s| s.get("command"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            if cmd.contains("agent-connect") || cmd.contains("statusline") {
                if let Some(obj) = settings.as_object_mut() {
                    obj.remove("statusLine");
                }
                if let Ok(s) = serde_json::to_string_pretty(&settings) {
                    let _ = fs::write(&settings_path, format!("{s}\n"));
                }
            }
        }
        if let Ok(meta) = fs::symlink_metadata(&symlink_path) {
            if meta.file_type().is_symlink() {
                let _ = fs::remove_file(&symlink_path);
            }
        }
        println!("Uninstalled agent-connect MCP server, skill, custom agents, statusLine, and CLI symlink.");
        return 0;
    }

    // Install ~/.local/bin/agent-connect symlink so `agent-connect wait` works on PATH
    if let Some(parent) = symlink_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    #[cfg(unix)]
    {
        if fs::symlink_metadata(&symlink_path).is_ok() {
            let _ = fs::remove_file(&symlink_path);
        }
        if let Err(e) = std::os::unix::fs::symlink(&exe_path, &symlink_path) {
            eprintln!("Warning: could not create symlink {}: {e}", symlink_path.display());
        }
    }

    // Register MCP server
    if let Some(ref agy) = agy_bin {
        let env = build_child_env(None);
        let res = exec_file_quick(
            &agy.to_string_lossy(),
            &["mcp", "add", "agent-connect", &exe_str, "serve"],
            None,
            15_000,
            Some(&env),
            None,
        )
        .await;
        if !res.ok {
            eprintln!(
                "agy mcp add failed: {}",
                res.error.unwrap_or_else(|| format!("{}\n{}", res.stderr, res.stdout))
            );
            return 1;
        }
    } else {
        let cfg_path = get_agy_mcp_config_path();
        if let Some(parent) = cfg_path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let mut cfg = fs::read_to_string(&cfg_path)
            .ok()
            .and_then(|s| serde_json::from_str::<Value>(&s).ok())
            .unwrap_or_else(|| json!({ "mcpServers": {} }));
        if cfg.get("mcpServers").is_none() {
            if let Some(obj) = cfg.as_object_mut() {
                obj.insert("mcpServers".into(), json!({}));
            }
        }
        if let Some(servers) = cfg.get_mut("mcpServers").and_then(|v| v.as_object_mut()) {
            servers.insert(
                "agent-connect".into(),
                json!({
                    "command": exe_str,
                    "args": ["serve"],
                }),
            );
        }
        if let Ok(s) = serde_json::to_string_pretty(&cfg) {
            let _ = fs::write(&cfg_path, format!("{s}\n"));
        }
    }

    let project_root = resolve_project_root();

    // Install SKILL.md (prefer live repo copy when available, else embedded)
    if let Some(parent) = skill_dst.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let skill_content = project_root
        .as_ref()
        .and_then(|root| {
            fs::read_to_string(root.join("antigravity/skills/agent-connect/SKILL.md")).ok()
        })
        .unwrap_or_else(|| EMBEDDED_SKILL.to_string());
    if let Err(e) = fs::write(&skill_dst, skill_content) {
        eprintln!("Failed writing {}: {e}", skill_dst.display());
        return 1;
    }

    // Install custom agents
    let _ = fs::create_dir_all(&agents_dir);
    let mut installed_agents = Vec::new();
    for (name, fallback) in [
        ("codex-agent", EMBEDDED_CODEX_AGENT),
        ("opencode-agent", EMBEDDED_OPENCODE_AGENT),
        ("grok-agent", EMBEDDED_GROK_AGENT),
    ] {
        let content = project_root
            .as_ref()
            .and_then(|root| {
                fs::read_to_string(root.join(format!("antigravity/agents/{name}.md"))).ok()
            })
            .unwrap_or_else(|| fallback.to_string());
        let dst = agents_dir.join(format!("{name}.md"));
        if fs::write(&dst, content).is_ok() {
            installed_agents.push(name);
        }
    }

    // Configure stacked Antigravity statusLine
    let status_line_cmd = format!("{exe_str} statusline");
    if let Some(parent) = settings_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let mut settings = read_agy_settings().unwrap_or_else(|| json!({}));
    let existing_cmd = settings
        .get("statusLine")
        .and_then(|s| s.get("command"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    let is_ours = existing_cmd.contains("agent-connect") || existing_cmd.contains("statusline");
    let mut status_line_state =
        "skipped (custom statusLine already configured; pass --force-statusline to overwrite)"
            .to_string();

    if settings.get("statusLine").is_none()
        || is_ours
        || parsed.bool_flags.contains("force-statusline")
    {
        if let Some(obj) = settings.as_object_mut() {
            obj.insert(
                "statusLine".into(),
                json!({
                    "type": "command",
                    "command": status_line_cmd,
                    "padding": 0,
                    "enabled": true,
                    "stack_with_default": true,
                }),
            );
        }
        if let Ok(s) = serde_json::to_string_pretty(&settings) {
            let _ = fs::write(&settings_path, format!("{s}\n"));
        }
        status_line_state = format!("{status_line_cmd} (stack_with_default: true)");
    }

    println!("Installed agent-connect (Rust) for Antigravity CLI:");
    println!("  Binary:      {exe_str}");
    println!("  CLI symlink: {}", symlink_path.display());
    println!("  MCP command: {exe_str} serve");
    println!("  Skill path:  {}", skill_dst.display());
    println!("  Subagents:   {}", installed_agents.join(", "));
    println!("  StatusLine:  {status_line_state}");
    0
}
