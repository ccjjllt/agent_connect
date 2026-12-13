use crate::utils::exec::exec_file_quick;
use std::collections::{HashMap, HashSet};
use std::ffi::CString;
use std::fs;
use std::path::{Path, PathBuf};

pub fn get_home_dir() -> PathBuf {
    std::env::var_os("HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("/"))
}

pub fn get_agent_connect_home() -> PathBuf {
    match std::env::var_os("AGENT_CONNECT_HOME") {
        Some(v) if !v.is_empty() => {
            let p = PathBuf::from(v);
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .unwrap_or_else(|_| PathBuf::from("/"))
                    .join(p)
            }
        }
        _ => get_home_dir().join(".agent-connect"),
    }
}

pub fn get_well_known_bin_dirs() -> Vec<PathBuf> {
    let home = get_home_dir();
    vec![
        home.join(".local/bin"),
        home.join(".opencode/bin"),
        home.join(".grok/bin"),
        home.join(".npm-global/bin"),
        home.join(".bun/bin"),
        home.join(".cargo/bin"),
        PathBuf::from("/opt/homebrew/bin"),
        PathBuf::from("/usr/local/bin"),
        PathBuf::from("/usr/bin"),
        PathBuf::from("/bin"),
    ]
}

pub fn build_child_env(extra_env: Option<&HashMap<String, String>>) -> HashMap<String, String> {
    let mut merged: HashMap<String, String> = std::env::vars().collect();
    if let Some(extra) = extra_env {
        for (k, v) in extra {
            merged.insert(k.clone(), v.clone());
        }
    }
    let current_path = merged.get("PATH").cloned().unwrap_or_default();
    let mut seen: HashSet<PathBuf> = HashSet::new();
    let mut parts: Vec<PathBuf> = Vec::new();
    for entry in std::env::split_paths(&current_path) {
        if entry.as_os_str().is_empty() {
            continue;
        }
        if seen.insert(entry.clone()) {
            parts.push(entry);
        }
    }
    for dir in get_well_known_bin_dirs() {
        if !seen.contains(&dir) && dir.exists() {
            seen.insert(dir.clone());
            parts.push(dir);
        }
    }
    if let Ok(joined) = std::env::join_paths(&parts) {
        merged.insert("PATH".to_string(), joined.to_string_lossy().into_owned());
    }
    merged
}

pub fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        if let Ok(cstr) = CString::new(path.as_os_str().as_encoded_bytes()) {
            return unsafe { libc::access(cstr.as_ptr(), libc::X_OK) } == 0;
        }
        false
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn get_search_dirs() -> Vec<PathBuf> {
    let path_var = std::env::var_os("PATH").unwrap_or_default();
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    for dir in std::env::split_paths(&path_var) {
        if !dir.as_os_str().is_empty() && seen.insert(dir.clone()) {
            out.push(dir);
        }
    }
    for dir in get_well_known_bin_dirs() {
        if seen.insert(dir.clone()) {
            out.push(dir);
        }
    }
    out
}

fn find_in_dirs(bin_name: &str, dirs: &[PathBuf]) -> Option<PathBuf> {
    for dir in dirs {
        let full = dir.join(bin_name);
        if is_executable_file(&full) {
            return Some(full);
        }
    }
    None
}

pub fn resolve_binary(
    names: &[&str],
    env_var: Option<&str>,
    config_path: Option<&str>,
) -> Option<PathBuf> {
    let mut candidates = Vec::new();
    if let Some(ev) = env_var {
        if let Ok(val) = std::env::var(ev) {
            if !val.trim().is_empty() {
                candidates.push(val);
            }
        }
    }
    if let Some(cp) = config_path {
        if !cp.trim().is_empty() {
            candidates.push(cp.to_string());
        }
    }
    let search_dirs = get_search_dirs();
    for cand in candidates {
        let expanded = if let Some(rest) = cand.strip_prefix("~/") {
            get_home_dir().join(rest)
        } else {
            PathBuf::from(&cand)
        };
        if expanded.is_absolute() || cand.contains(std::path::MAIN_SEPARATOR) {
            if is_executable_file(&expanded) {
                return Some(expanded);
            }
        } else if let Some(found) = find_in_dirs(&cand, &search_dirs) {
            return Some(found);
        }
    }
    for name in names {
        if let Some(found) = find_in_dirs(name, &search_dirs) {
            return Some(found);
        }
    }
    None
}

pub fn expand_tilde(raw: &str) -> PathBuf {
    if let Some(rest) = raw.strip_prefix("~/") {
        get_home_dir().join(rest)
    } else if raw == "~" {
        get_home_dir()
    } else {
        PathBuf::from(raw)
    }
}

pub fn resolve_cwd(cwd: Option<&str>) -> Result<PathBuf, String> {
    let target = match cwd {
        Some(raw) if !raw.trim().is_empty() => {
            let p = expand_tilde(raw.trim());
            if p.is_absolute() {
                p
            } else {
                std::env::current_dir()
                    .map_err(|e| format!("Failed to resolve cwd: {e}"))?
                    .join(p)
            }
        }
        _ => std::env::current_dir().map_err(|e| format!("Failed to get cwd: {e}"))?,
    };
    let clean = fs::canonicalize(&target).unwrap_or(target.clone());
    if !clean.exists() {
        return Err(format!("Working directory does not exist: {}", target.display()));
    }
    if !clean.is_dir() {
        return Err(format!("Working path is not a directory: {}", target.display()));
    }
    Ok(clean)
}

pub async fn is_git_repo(dir: &Path) -> bool {
    let res = exec_file_quick("git", &["rev-parse", "--is-inside-work-tree"], Some(dir), 5000, None, None).await;
    res.ok && res.stdout.trim() == "true"
}

pub async fn get_git_root(dir: &Path) -> Option<PathBuf> {
    let res = exec_file_quick("git", &["rev-parse", "--show-toplevel"], Some(dir), 5000, None, None).await;
    if !res.ok {
        return None;
    }
    let trimmed = res.stdout.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(PathBuf::from(trimmed))
    }
}

pub fn is_pid_alive(pid: i64) -> bool {
    if pid <= 0 {
        return false;
    }
    #[cfg(unix)]
    {
        let rc = unsafe { libc::kill(pid as libc::pid_t, 0) };
        if rc == 0 {
            return true;
        }
        matches!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM))
    }
    #[cfg(not(unix))]
    {
        false
    }
}

pub fn get_parent_pid(pid: i64) -> i64 {
    if pid <= 1 {
        return 0;
    }
    #[cfg(target_os = "linux")]
    {
        if let Ok(stat) = fs::read_to_string(format!("/proc/{pid}/stat")) {
            if let Some(rparen) = stat.rfind(')') {
                let mut parts = stat[rparen + 1..].split_whitespace();
                let _state = parts.next();
                if let Some(ppid_str) = parts.next() {
                    if let Ok(parent) = ppid_str.parse::<i64>() {
                        if parent > 0 {
                            return parent;
                        }
                    }
                }
            }
        }
    }
    #[cfg(unix)]
    {
        if let Ok(out) = std::process::Command::new("ps")
            .args(["-o", "ppid=", "-p", &pid.to_string()])
            .output()
        {
            if let Ok(text) = String::from_utf8(out.stdout) {
                if let Ok(parent) = text.trim().parse::<i64>() {
                    if parent > 0 {
                        return parent;
                    }
                }
            }
        }
    }
    0
}

pub fn get_current_rss_kb() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        let status = fs::read_to_string("/proc/self/status").ok()?;
        for line in status.lines() {
            if let Some(rest) = line.strip_prefix("VmRSS:") {
                let kb = rest.split_whitespace().next()?.parse::<u64>().ok()?;
                return Some(kb);
            }
        }
    }
    None
}
