use crate::core::types::{AgentWorktree, GitSummary};
use crate::utils::exec::exec_file_quick;
use crate::utils::paths::get_git_root;
use crate::utils::text::truncate_text;
use rand::RngCore;
use std::fs;
use std::path::Path;

fn sanitize_label(label: Option<&str>) -> String {
    let raw = label.unwrap_or("agent").to_ascii_lowercase();
    let mut out = String::new();
    let mut prev_dash = false;
    for ch in raw.chars() {
        if ch.is_ascii_alphanumeric() || ch == '_' || ch == '-' {
            out.push(ch);
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
        if out.len() >= 28 {
            break;
        }
    }
    let trimmed = out.trim_matches('-').to_string();
    if trimmed.is_empty() {
        "agent".to_string()
    } else {
        trimmed
    }
}

pub async fn create_worktree(repo_dir: &Path, label: Option<&str>) -> Result<AgentWorktree, String> {
    let repo_root = get_git_root(repo_dir)
        .await
        .ok_or_else(|| format!("Worktree isolation requires a git repository: {}", repo_dir.display()))?;

    let head_check = exec_file_quick("git", &["rev-parse", "--verify", "HEAD"], Some(&repo_root), 5000, None, None).await;
    if !head_check.ok {
        return Err(format!(
            "Cannot create worktree in '{}': repository has no commits (HEAD does not exist).",
            repo_root.display()
        ));
    }

    let mut bytes = [0u8; 3];
    rand::thread_rng().fill_bytes(&mut bytes);
    let short_id = format!("{:02x}{:02x}{:02x}", bytes[0], bytes[1], bytes[2]);
    let safe_label = sanitize_label(label);
    let repo_name = sanitize_label(repo_root.file_name().and_then(|s| s.to_str()));
    let branch = format!("agent-connect/{safe_label}-{short_id}");

    let base_dir = std::env::temp_dir().join("agent-connect-worktrees");
    fs::create_dir_all(&base_dir)
        .map_err(|e| format!("Failed to create worktree base dir: {e}"))?;
    let worktree_path = base_dir.join(format!("{repo_name}-{safe_label}-{short_id}"));
    let worktree_str = worktree_path.to_string_lossy().into_owned();

    let res = exec_file_quick(
        "git",
        &["worktree", "add", "-b", &branch, &worktree_str, "HEAD"],
        Some(&repo_root),
        20_000,
        None,
        None,
    )
    .await;
    if !res.ok {
        return Err(format!(
            "Failed to create git worktree: {}",
            res.error.or(Some(res.stderr)).unwrap_or_default()
        ));
    }

    Ok(AgentWorktree {
        path: worktree_str,
        branch,
        repo_root: repo_root.to_string_lossy().into_owned(),
    })
}

pub async fn get_worktree_diff(
    worktree_path: &Path,
    include_patch: bool,
    max_diff_chars: usize,
) -> Option<GitSummary> {
    if !worktree_path.exists() {
        return None;
    }

    let (status_res, stat_res, untracked_res) = tokio::join!(
        exec_file_quick("git", &["status", "--short"], Some(worktree_path), 10_000, None, None),
        exec_file_quick("git", &["diff", "--stat", "HEAD"], Some(worktree_path), 10_000, None, None),
        exec_file_quick(
            "git",
            &["ls-files", "--others", "--exclude-standard"],
            Some(worktree_path),
            10_000,
            None,
            None
        ),
    );

    let status_short = if status_res.ok {
        status_res.stdout.trim().to_string()
    } else {
        String::new()
    };
    let diff_stat = if stat_res.ok {
        stat_res.stdout.trim().to_string()
    } else {
        String::new()
    };
    let untracked_files: Vec<String> = if untracked_res.ok {
        untracked_res
            .stdout
            .lines()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .collect()
    } else {
        Vec::new()
    };

    let has_changes =
        !status_short.is_empty() || !diff_stat.is_empty() || !untracked_files.is_empty();

    let diff_patch = if include_patch {
        let patch_res =
            exec_file_quick("git", &["diff", "HEAD"], Some(worktree_path), 15_000, None, None).await;
        if patch_res.ok {
            Some(truncate_text(patch_res.stdout.trim(), max_diff_chars))
        } else {
            Some(String::new())
        }
    } else {
        None
    };

    Some(GitSummary {
        has_changes,
        status_short,
        diff_stat,
        untracked_files,
        diff_patch,
    })
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct WorktreeCleanupResult {
    #[serde(rename = "removedWorktree")]
    pub removed_worktree: bool,
    #[serde(rename = "deletedBranch")]
    pub deleted_branch: bool,
    pub errors: Vec<String>,
}

pub async fn remove_worktree(
    repo_root: Option<&Path>,
    worktree_path: &Path,
    delete_branch: bool,
    branch: Option<&str>,
) -> WorktreeCleanupResult {
    let mut results = WorktreeCleanupResult {
        removed_worktree: false,
        deleted_branch: false,
        errors: Vec::new(),
    };

    let wt_str = worktree_path.to_string_lossy().into_owned();
    let cwd_ref = repo_root.or_else(|| worktree_path.parent());
    let rm_res = exec_file_quick(
        "git",
        &["worktree", "remove", "--force", &wt_str],
        cwd_ref,
        15_000,
        None,
        None,
    )
    .await;

    if rm_res.ok {
        results.removed_worktree = true;
    } else {
        match fs::remove_dir_all(worktree_path) {
            Ok(_) => {
                if let Some(root) = repo_root {
                    let _ = exec_file_quick("git", &["worktree", "prune"], Some(root), 10_000, None, None).await;
                }
                results.removed_worktree = true;
            }
            Err(err) => {
                if !worktree_path.exists() {
                    if let Some(root) = repo_root {
                        let _ = exec_file_quick("git", &["worktree", "prune"], Some(root), 10_000, None, None).await;
                    }
                    results.removed_worktree = true;
                } else {
                    results.errors.push(rm_res.error.unwrap_or_else(|| err.to_string()));
                }
            }
        }
    }

    if delete_branch {
        if let (Some(br), Some(root)) = (branch, repo_root) {
            let br_res = exec_file_quick("git", &["branch", "-D", br], Some(root), 10_000, None, None).await;
            if br_res.ok {
                results.deleted_branch = true;
            } else {
                results
                    .errors
                    .push(br_res.error.unwrap_or(br_res.stderr));
            }
        }
    }

    results
}
