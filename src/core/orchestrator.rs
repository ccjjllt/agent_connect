use crate::config::BridgeConfig;
use crate::core::runner::{AgentRunner, SpawnBatchDoneCb};
use crate::core::store::{AgentStore, SummarizeOptions};
use crate::core::types::AgentRunRequest;
use crate::utils::exec::exec_file_quick;
use crate::utils::paths::{is_git_repo, resolve_cwd};
use crate::utils::text::{resolve_timeout_ms, truncate_text};
use serde::Deserialize;
use serde_json::{json, Value};
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::sync::Notify;

#[derive(Debug, Clone, Default, Deserialize)]
pub struct FanoutRequest {
    #[serde(default)]
    pub tasks: Option<Vec<Value>>,
    #[serde(default)]
    pub prompt: Option<String>,
    #[serde(default)]
    pub targets: Option<Vec<Value>>,
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub permission_mode: Option<String>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub context_window: Option<Value>,
    #[serde(default)]
    pub worktree: Option<bool>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub wait: Option<bool>,
    #[serde(default)]
    pub compact: Option<bool>,
    #[serde(default)]
    pub fail_fast: Option<bool>,
    #[serde(default)]
    pub timeout_ms: Option<i64>,
    #[serde(default)]
    pub wait_timeout_ms: Option<i64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
pub struct CodeReviewRequest {
    #[serde(default)]
    pub cwd: Option<String>,
    #[serde(default)]
    pub scope: Option<String>,
    #[serde(default)]
    pub base_branch: Option<String>,
    #[serde(default)]
    pub commit_sha: Option<String>,
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default)]
    pub instructions: Option<String>,
    #[serde(default)]
    pub backend: Option<String>,
    #[serde(default)]
    pub model: Option<String>,
    #[serde(default)]
    pub reasoning_effort: Option<String>,
    #[serde(default)]
    pub context_window: Option<Value>,
    #[serde(default)]
    pub focus: Option<String>,
    #[serde(default)]
    pub role: Option<String>,
    #[serde(default)]
    pub output_schema: Option<Value>,
    #[serde(default)]
    pub native_review: Option<bool>,
    #[serde(default)]
    pub transport: Option<String>,
    #[serde(default)]
    pub include_diff_preview: Option<bool>,
    #[serde(default)]
    pub max_diff_chars: Option<i64>,
    #[serde(default)]
    pub reviewers: Option<Vec<Value>>,
    #[serde(default)]
    pub concurrency: Option<usize>,
    #[serde(default)]
    pub timeout_ms: Option<i64>,
    #[serde(default)]
    pub wait_timeout_ms: Option<i64>,
}

fn build_untracked_preview(cwd: &Path, untracked_files: &[String], max_total_chars: usize) -> String {
    if untracked_files.is_empty() {
        return String::new();
    }
    let mut parts = Vec::new();
    let mut used = 0usize;

    for rel in untracked_files.iter().take(12) {
        let full = cwd.join(rel);
        let Ok(meta) = std::fs::metadata(&full) else {
            continue;
        };
        if !meta.is_file() {
            parts.push(format!("--- {rel} ({} bytes, omitted) ---", meta.len()));
            continue;
        }
        let sample_len = (meta.len() as usize).min(8192);
        let mut buf = vec![0u8; sample_len];
        if sample_len > 0 {
            let Ok(mut f) = File::open(&full) else {
                continue;
            };
            let Ok(n) = f.read(&mut buf) else {
                continue;
            };
            buf.truncate(n);
        }
        if buf.contains(&0u8) {
            parts.push(format!("--- {rel} (binary, omitted) ---"));
            continue;
        }
        let remain = max_total_chars.saturating_sub(used);
        if remain <= 80 {
            break;
        }
        let decoded = String::from_utf8_lossy(&buf);
        let snippet = truncate_text(&decoded, remain.min(1500));
        used += snippet.chars().count();
        let header = if (meta.len() as usize) > sample_len {
            format!("--- {rel} ({} bytes, showing prefix) ---", meta.len())
        } else {
            format!("--- {rel} ---")
        };
        parts.push(format!("{header}\n{snippet}"));
    }

    parts.join("\n\n")
}

#[derive(Clone)]
pub struct Orchestrator {
    runner: AgentRunner,
    store: AgentStore,
    config: Arc<BridgeConfig>,
}

impl Orchestrator {
    pub fn new(runner: AgentRunner, store: AgentStore, config: Arc<BridgeConfig>) -> Self {
        Self {
            runner,
            store,
            config,
        }
    }

    pub async fn fanout_agents(
        &self,
        req: FanoutRequest,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        let mut task_list: Vec<AgentRunRequest> = Vec::new();

        if let Some(ref tasks) = req.tasks {
            if !tasks.is_empty() {
                for (idx, tval) in tasks.iter().enumerate() {
                    let mut parsed: AgentRunRequest = serde_json::from_value(tval.clone())
                        .map_err(|e| format!("Invalid task #{idx}: {e}"))?;
                    if parsed.name.as_deref().is_none_or(|s| s.is_empty()) {
                        parsed.name = Some(format!("fanout-{}", idx + 1));
                    }
                    if parsed.cwd.is_none() {
                        parsed.cwd = req.cwd.clone();
                    }
                    if parsed.permission_mode.is_none() {
                        parsed.permission_mode = req.permission_mode.clone();
                    }
                    if parsed.context_window.is_none() {
                        parsed.context_window = req.context_window.clone();
                    }
                    if parsed.timeout_ms.is_none() {
                        parsed.timeout_ms = req.timeout_ms;
                    }
                    if parsed.transport.is_none() {
                        parsed.transport = req.transport.clone();
                    }
                    if parsed.worktree.is_none() {
                        parsed.worktree = req.worktree;
                    }
                    task_list.push(parsed);
                }
            }
        }

        if task_list.is_empty() {
            if let Some(ref targets) = req.targets {
                if !targets.is_empty() {
                    let shared_prompt = req.prompt.as_deref().ok_or_else(|| {
                        "fanout_agents requires `prompt` when using `targets`.".to_string()
                    })?;
                    for (idx, tval) in targets.iter().enumerate() {
                        let mut parsed: AgentRunRequest = serde_json::from_value(tval.clone())
                            .map_err(|e| format!("Invalid target #{idx}: {e}"))?;
                        if parsed.name.as_deref().is_none_or(|s| s.is_empty()) {
                            let b = parsed.backend.as_deref().unwrap_or("agent");
                            let m = parsed.model.as_deref().unwrap_or("default");
                            parsed.name = Some(format!("{b}-{m}-{}", idx + 1));
                        }
                        if parsed.prompt.is_empty() {
                            parsed.prompt = shared_prompt.to_string();
                        }
                        if parsed.cwd.is_none() {
                            parsed.cwd = req.cwd.clone();
                        }
                        if parsed.permission_mode.is_none() {
                            parsed.permission_mode = req.permission_mode.clone();
                        }
                        if parsed.context_window.is_none() {
                            parsed.context_window = req.context_window.clone();
                        }
                        if parsed.timeout_ms.is_none() {
                            parsed.timeout_ms = req.timeout_ms;
                        }
                        if parsed.transport.is_none() {
                            parsed.transport = req.transport.clone();
                        }
                        if parsed.worktree.is_none() {
                            parsed.worktree = req.worktree;
                        }
                        task_list.push(parsed);
                    }
                }
            }
        }

        if task_list.is_empty() {
            return Err("fanout_agents requires either `tasks` or `prompt` + `targets`.".to_string());
        }

        let concurrency = req
            .concurrency
            .unwrap_or(self.config.max_concurrency)
            .max(1);
        let fail_fast = req.fail_fast.unwrap_or(false);
        let aborted_ff = Arc::new(AtomicBool::new(false));

        let runner_ff = self.runner.clone();
        let store_ff = self.store.clone();
        let on_done: Option<SpawnBatchDoneCb> = if fail_fast {
            Some(Arc::new(move |finished, _idx, all_ids| {
                if finished.status != "completed" && !aborted_ff.swap(true, Ordering::AcqRel) {
                    for other_id in all_ids {
                        if other_id == finished.agent_id {
                            continue;
                        }
                        if let Some(other) = store_ff.get(&other_id) {
                            if other.status == "running" || other.status == "queued" {
                                let _ = runner_ff
                                    .cancel_agent(&other_id, Some("Cancelled due to fail_fast"));
                            }
                        }
                    }
                }
            }))
        } else {
            None
        };

        let handles = self
            .runner
            .spawn_batch(task_list, concurrency, on_done)
            .await?;
        let launched_ids: Vec<String> = handles
            .iter()
            .filter_map(|h| h.get("agent_id").and_then(|v| v.as_str()).map(str::to_string))
            .collect();

        if req.wait == Some(false) {
            return Ok(json!({
                "mode": "async",
                "concurrency": concurrency,
                "launched_count": handles.len(),
                "agent_ids": launched_ids,
                "agents": handles,
            }));
        }

        let wait_timeout_ms = resolve_timeout_ms(
            req.wait_timeout_ms,
            self.config.default_wait_timeout_ms,
        );

        let abort_watcher = if let (Some(ref ab), Some(ref nt)) = (&aborted, &abort_notify) {
            let ids_c = launched_ids.clone();
            let ab_c = Arc::clone(ab);
            let nt_c = Arc::clone(nt);
            let runner_c = self.runner.clone();
            let store_c = self.store.clone();
            let cancel_all_pending = move || {
                for id in &ids_c {
                    if let Some(cur) = store_c.get(id) {
                        if cur.status == "running" || cur.status == "queued" {
                            let _ = runner_c.cancel_agent(id, Some("Request aborted"));
                        }
                    }
                }
            };
            if ab.load(Ordering::Acquire) {
                cancel_all_pending();
                None
            } else {
                Some(tokio::spawn(async move {
                    nt_c.notified().await;
                    if ab_c.load(Ordering::Acquire) {
                        cancel_all_pending();
                    }
                }))
            }
        } else {
            None
        };

        let wait_res = self
            .store
            .wait_for_many(
                &launched_ids,
                "all",
                wait_timeout_ms,
                aborted.as_deref(),
                abort_notify.as_deref(),
            )
            .await?;

        if let Some(h) = abort_watcher {
            h.abort();
        }

        let compact = req.compact.unwrap_or(false);
        let results: Vec<Value> = launched_ids
            .iter()
            .filter_map(|id| self.store.get(id))
            .map(|r| {
                self.store.summarize(
                    &r,
                    SummarizeOptions {
                        max_output_chars: self.config.max_response_chars,
                        include_events: false,
                        include_turns: false,
                        compact,
                    },
                )
            })
            .collect();

        if !wait_res.pending.is_empty() {
            let pending_ids: Vec<String> = wait_res
                .pending
                .iter()
                .map(|p| p.agent_id.clone())
                .collect();
            return Ok(json!({
                "mode": "sync",
                "partial_timeout": true,
                "total": results.len(),
                "completed_count": wait_res.completed.len(),
                "pending_count": wait_res.pending.len(),
                "pending_agent_ids": pending_ids,
                "results": results,
                "hint": "Some agents are still actively running uninterrupted in the background (no execution timeout cap; returned early only to stay under the MCP RPC deadline). Call wait_agents with pending_agent_ids to continue waiting until completion.",
            }));
        }

        let succeeded = results
            .iter()
            .filter(|r| r.get("status").and_then(|v| v.as_str()) == Some("completed"))
            .count();
        let failed = results.len() - succeeded;

        Ok(json!({
            "mode": "sync",
            "total": results.len(),
            "succeeded": succeeded,
            "failed": failed,
            "results": results,
        }))
    }

    pub async fn code_review(
        &self,
        req: CodeReviewRequest,
        aborted: Option<Arc<AtomicBool>>,
        abort_notify: Option<Arc<Notify>>,
    ) -> Result<Value, String> {
        let cwd = resolve_cwd(req.cwd.as_deref())?;
        let cwd_str = cwd.to_string_lossy().into_owned();
        let scope = req
            .scope
            .clone()
            .unwrap_or_else(|| "uncommitted".to_string());
        if !is_git_repo(&cwd).await {
            return Err(format!("code_review requires a git repository: {cwd_str}"));
        }

        let status_res =
            exec_file_quick("git", &["status", "--short"], Some(&cwd), 10_000, None, None).await;
        let status_text = if status_res.ok {
            status_res.stdout.trim().to_string()
        } else {
            String::new()
        };

        let mut stat_text = String::new();
        let mut diff_text = String::new();
        let mut untracked_preview = String::new();

        if scope == "base" {
            let base_branch = req.base_branch.as_deref().ok_or_else(|| {
                "code_review with scope='base' requires `base_branch`.".to_string()
            })?;
            let range = format!("{base_branch}...HEAD");
            let stat_args = ["diff", "--stat", range.as_str()];
            let diff_args = ["diff", range.as_str()];
            let (s_res, d_res) = tokio::join!(
                exec_file_quick("git", &stat_args, Some(&cwd), 15_000, None, None),
                exec_file_quick("git", &diff_args, Some(&cwd), 15_000, None, None),
            );
            if !d_res.ok {
                return Err(format!(
                    "git diff failed for base_branch '{base_branch}': {}",
                    d_res.error.unwrap_or(d_res.stderr)
                ));
            }
            if s_res.ok {
                stat_text = s_res.stdout.trim().to_string();
            }
            diff_text = d_res.stdout.trim().to_string();
        } else if scope == "commit" {
            let commit_sha = req.commit_sha.as_deref().ok_or_else(|| {
                "code_review with scope='commit' requires `commit_sha`.".to_string()
            })?;
            let stat_args = ["show", "--stat", commit_sha];
            let diff_args = ["show", commit_sha];
            let (s_res, d_res) = tokio::join!(
                exec_file_quick("git", &stat_args, Some(&cwd), 15_000, None, None),
                exec_file_quick("git", &diff_args, Some(&cwd), 15_000, None, None),
            );
            if !d_res.ok {
                return Err(format!(
                    "git show failed for commit_sha '{commit_sha}': {}",
                    d_res.error.unwrap_or(d_res.stderr)
                ));
            }
            if s_res.ok {
                stat_text = s_res.stdout.trim().to_string();
            }
            diff_text = d_res.stdout.trim().to_string();
        } else {
            let (head_res, untracked_res) = tokio::join!(
                exec_file_quick(
                    "git",
                    &["rev-parse", "--verify", "HEAD"],
                    Some(&cwd),
                    5000,
                    None,
                    None
                ),
                exec_file_quick(
                    "git",
                    &["ls-files", "--others", "--exclude-standard"],
                    Some(&cwd),
                    10_000,
                    None,
                    None
                ),
            );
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
            untracked_preview = build_untracked_preview(&cwd, &untracked_files, 4000);

            if head_res.ok {
                let (s_res, d_res) = tokio::join!(
                    exec_file_quick("git", &["diff", "--stat", "HEAD"], Some(&cwd), 15_000, None, None),
                    exec_file_quick("git", &["diff", "HEAD"], Some(&cwd), 15_000, None, None),
                );
                if s_res.ok {
                    stat_text = s_res.stdout.trim().to_string();
                }
                if d_res.ok {
                    diff_text = d_res.stdout.trim().to_string();
                }
            } else {
                let (staged_stat, unstaged_stat, staged_diff, unstaged_diff) = tokio::join!(
                    exec_file_quick("git", &["diff", "--cached", "--stat"], Some(&cwd), 15_000, None, None),
                    exec_file_quick("git", &["diff", "--stat"], Some(&cwd), 15_000, None, None),
                    exec_file_quick("git", &["diff", "--cached"], Some(&cwd), 15_000, None, None),
                    exec_file_quick("git", &["diff"], Some(&cwd), 15_000, None, None),
                );
                stat_text = [staged_stat.stdout.trim(), unstaged_stat.stdout.trim()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
                diff_text = [staged_diff.stdout.trim(), unstaged_diff.stdout.trim()]
                    .into_iter()
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
        }

        let reviewers: Vec<Value> = req
            .reviewers
            .clone()
            .filter(|r| !r.is_empty())
            .unwrap_or_else(|| {
                vec![json!({
                    "backend": req.backend.clone().unwrap_or_else(|| "codex".to_string()),
                    "model": req.model,
                    "reasoning_effort": req.reasoning_effort,
                    "role": req.role.clone().unwrap_or_else(|| "Senior Code Reviewer".to_string()),
                    "focus": req.focus,
                })]
            });

        let max_diff_chars = resolve_timeout_ms(req.max_diff_chars, 16_000) as usize;
        let diff_preview = if diff_text.is_empty() {
            "(no tracked diff)".to_string()
        } else {
            truncate_text(&diff_text, max_diff_chars)
        };

        let mut instr_parts = vec![format!("Review {scope} changes in repository {cwd_str}.")];
        if let Some(ref ins) = req.instructions {
            if !ins.trim().is_empty() {
                instr_parts.push(format!("Additional instructions:\n{ins}"));
            }
        }
        instr_parts.push(format!(
            "Git status:\n{}",
            if status_text.is_empty() {
                "(clean)"
            } else {
                &status_text
            }
        ));
        instr_parts.push(format!(
            "Diff stat:\n{}",
            if stat_text.is_empty() {
                "(none)"
            } else {
                &stat_text
            }
        ));
        if req.include_diff_preview != Some(false) {
            instr_parts.push(format!("Diff preview:\n{diff_preview}"));
            if !untracked_preview.is_empty() {
                instr_parts.push(format!("Untracked files preview:\n{untracked_preview}"));
            }
        }
        instr_parts.push("Report bugs, edge cases, security/concurrency risks, and maintainability concerns with file paths and line numbers when possible.".to_string());
        let base_instructions = instr_parts.join("\n\n");

        let mut tasks = Vec::with_capacity(reviewers.len());
        for (idx, rev) in reviewers.iter().enumerate() {
            let rev_backend = rev
                .get("backend")
                .and_then(|v| v.as_str())
                .unwrap_or("codex");
            let norm = rev_backend.trim().to_ascii_lowercase();
            let is_codex = norm == "codex" || norm == "codex-cli";
            let rev_focus = rev.get("focus").and_then(|v| v.as_str());
            let rev_schema = rev.get("output_schema").cloned();
            let use_native_codex = is_codex
                && req.native_review != Some(false)
                && req.instructions.as_deref().is_none_or(|s| s.is_empty())
                && rev_focus.is_none_or(|s| s.is_empty())
                && req.output_schema.is_none()
                && rev_schema.is_none();

            let focus_line = rev_focus
                .filter(|s| !s.is_empty())
                .map(|f| format!("Focus area: {f}\n\n"))
                .unwrap_or_default();

            let task_val = json!({
                "name": rev.get("name").and_then(|v| v.as_str()).map(str::to_string).unwrap_or_else(|| format!("reviewer-{rev_backend}-{}", idx + 1)),
                "backend": rev_backend,
                "model": rev.get("model").cloned().unwrap_or(Value::Null),
                "reasoning_effort": rev.get("reasoning_effort").cloned().unwrap_or(Value::Null),
                "context_window": rev.get("context_window").cloned().or_else(|| req.context_window.clone()),
                "role": rev.get("role").and_then(|v| v.as_str()).unwrap_or("Code Reviewer"),
                "permission_mode": "read_only",
                "cwd": cwd_str,
                "mode": if use_native_codex { "review" } else { "exec" },
                "nativeReview": use_native_codex,
                "reviewScope": scope,
                "base_branch": req.base_branch,
                "commit_sha": req.commit_sha,
                "title": req.title,
                "output_schema": rev_schema.or_else(|| req.output_schema.clone()),
                "timeout_ms": rev.get("timeout_ms").and_then(|v| v.as_i64()).or(req.timeout_ms),
                "transport": rev.get("transport").and_then(|v| v.as_str()).map(str::to_string).or_else(|| req.transport.clone()),
                "prompt": if use_native_codex { String::new() } else { format!("{focus_line}{base_instructions}") },
            });
            tasks.push(task_val);
        }

        let fanout_res = self
            .fanout_agents(
                FanoutRequest {
                    tasks: Some(tasks),
                    concurrency: Some(req.concurrency.unwrap_or(self.config.max_concurrency)),
                    wait: Some(true),
                    wait_timeout_ms: req.wait_timeout_ms,
                    ..Default::default()
                },
                aborted,
                abort_notify,
            )
            .await?;

        let mut out = json!({
            "scope": scope,
            "cwd": cwd_str,
            "status_short": status_text,
            "diff_stat": stat_text,
            "partial_timeout": fanout_res.get("partial_timeout").and_then(|v| v.as_bool()).unwrap_or(false),
            "pending_agent_ids": fanout_res.get("pending_agent_ids").cloned().unwrap_or_else(|| json!([])),
            "reviews": fanout_res.get("results").cloned().unwrap_or_else(|| json!([])),
        });
        if let Some(hint) = fanout_res.get("hint") {
            if let Some(obj) = out.as_object_mut() {
                obj.insert("hint".into(), hint.clone());
            }
        }
        Ok(out)
    }
}
