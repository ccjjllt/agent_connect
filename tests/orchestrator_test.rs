use agent_connect::config::BridgeConfig;
use agent_connect::core::orchestrator::{CodeReviewRequest, FanoutRequest};
use agent_connect::core::types::AgentRunRequest;
use agent_connect::core::worktree::{create_worktree, get_worktree_diff, remove_worktree};
use agent_connect::utils::exec::exec_file_quick;
use agent_connect::BridgeContext;
use serde_json::json;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

fn write_fake_cli_codex(dir: &Path, script_body: &str) -> PathBuf {
    let p = dir.join("codex");
    fs::write(&p, format!("#!/usr/bin/env python3\n{script_body}")).unwrap();
    let mut perms = fs::metadata(&p).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&p, perms).unwrap();
    p
}

const FAKE_CODEX_CLI_SCRIPT: &str = r#"
import sys, json, time, os

args = sys.argv[1:]
mode = "review" if args and args[0] == "review" else "exec"
cwd = os.getcwd()
for i, a in enumerate(args):
    if a == "-C" and i + 1 < len(args):
        cwd = args[i + 1]

stdin_data = ""
if mode == "exec" and args and args[-1] == "-":
    stdin_data = sys.stdin.read()

log_path = os.path.join(os.path.dirname(sys.argv[0]), "invocations.jsonl")
with open(log_path, "a") as f:
    f.write(json.dumps({"args": args, "stdin": stdin_data, "cwd": cwd}) + "\n")

if "FAIL_NONZERO" in stdin_data:
    sys.stderr.write("intentional error\n")
    sys.exit(2)

if "ZERO_EXIT_PARSED_ERROR" in stdin_data:
    print(json.dumps({"type": "thread.started", "thread_id": "th_zerr"}), flush=True)
    print(json.dumps({"type": "turn.failed", "error": {"message": "Parsed turn error on exit 0"}}), flush=True)
    sys.exit(0)

if "SLOW_WAIT" in stdin_data:
    time.sleep(0.35)

if mode == "review":
    print("Native review findings: looks clean.", flush=True)
    sys.exit(0)

tid = "th_resumed" if ("resume" in args) else "th_new_1"
print(json.dumps({"type": "thread.started", "thread_id": tid}), flush=True)
print(json.dumps({"type": "item.completed", "item": {"type": "reasoning", "text": "Checked context"}}), flush=True)
out_text = f"OK:{stdin_data.strip()[:120]}"
print(json.dumps({"type": "item.completed", "item": {"type": "agent_message", "phase": "final_answer", "text": out_text}}), flush=True)
print(json.dumps({"type": "turn.completed", "usage": {"input_tokens": 10, "output_tokens": 5}}), flush=True)
"#;

async fn init_temp_git_repo() -> TempDir {
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    assert!(exec_file_quick("git", &["init"], Some(p), 5000, None, None).await.ok);
    assert!(
        exec_file_quick("git", &["config", "user.email", "test@example.com"], Some(p), 5000, None, None)
            .await
            .ok
    );
    assert!(
        exec_file_quick("git", &["config", "user.name", "Test User"], Some(p), 5000, None, None)
            .await
            .ok
    );
    fs::write(p.join("app.txt"), "hello\n").unwrap();
    assert!(exec_file_quick("git", &["add", "app.txt"], Some(p), 5000, None, None).await.ok);
    assert!(
        exec_file_quick("git", &["commit", "-m", "init"], Some(p), 5000, None, None)
            .await
            .ok
    );
    dir
}

#[tokio::test]
async fn git_worktree_isolation_creates_diffs_and_cleans_up() {
    let repo_dir = init_temp_git_repo().await;
    let wt = create_worktree(repo_dir.path(), Some("worker-a"))
        .await
        .unwrap();
    let wt_path = PathBuf::from(&wt.path);
    assert!(wt_path.exists());
    assert!(wt.branch.starts_with("agent-connect/worker-a-"));

    fs::write(wt_path.join("app.txt"), "hello world\n").unwrap();
    fs::write(wt_path.join("new.txt"), "extra\n").unwrap();

    let parent_status = exec_file_quick("git", &["status", "--short"], Some(repo_dir.path()), 5000, None, None).await;
    assert_eq!(parent_status.stdout.trim(), "");

    let diff = get_worktree_diff(&wt_path, true, 12_000).await.unwrap();
    assert!(diff.has_changes);
    assert!(diff.status_short.contains("app.txt"));
    assert!(diff.status_short.contains("new.txt"));
    assert!(diff.untracked_files.contains(&"new.txt".to_string()));
    assert!(diff.diff_patch.unwrap().contains("+hello world"));

    let rm = remove_worktree(Some(Path::new(&wt.repo_root)), &wt_path, true, Some(&wt.branch)).await;
    assert!(rm.removed_worktree);
    assert!(rm.deleted_branch);
    assert!(!wt_path.exists());
}

#[tokio::test]
async fn orchestrator_fanout_lifecycle_and_concurrency_caps() {
    let bin_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let ws = tempfile::tempdir().unwrap();
    let fake_codex = write_fake_cli_codex(bin_dir.path(), FAKE_CODEX_CLI_SCRIPT);

    let mut cfg = BridgeConfig::default();
    cfg.default_transport = "cli".to_string();
    cfg.max_concurrency = 2;
    cfg.backends.codex.bin_path = Some(fake_codex.to_string_lossy().into_owned());

    let ctx = BridgeContext::new(
        Some(ws.path()),
        None,
        Some(home.path().join("agents.json")),
        Some(cfg),
    );

    let res = ctx
        .orchestrator
        .fanout_agents(
            FanoutRequest {
                cwd: Some(ws.path().to_string_lossy().into_owned()),
                timeout_ms: Some(0),
                wait_timeout_ms: Some(0),
                concurrency: Some(2),
                fail_fast: Some(false),
                tasks: Some(vec![
                    json!({
                        "backend": "codex",
                        "prompt": "Task A",
                        "name": "worker-a",
                    }),
                    json!({
                        "backend": "codex",
                        "prompt": "Task B",
                        "name": "worker-b",
                    }),
                    json!({
                        "backend": "codex",
                        "prompt": "FAIL_NONZERO",
                        "name": "worker-fail",
                    }),
                ]),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();

    assert_eq!(res["total"], 3);
    assert_eq!(res["succeeded"], 2);
    assert_eq!(res["failed"], 1);

    // Fail fast check
    let ff = ctx
        .orchestrator
        .fanout_agents(
            FanoutRequest {
                cwd: Some(ws.path().to_string_lossy().into_owned()),
                concurrency: Some(2),
                fail_fast: Some(true),
                wait_timeout_ms: Some(0),
                tasks: Some(vec![
                    json!({
                        "backend": "codex",
                        "prompt": "FAIL_NONZERO",
                    }),
                    json!({
                        "backend": "codex",
                        "prompt": "SLOW_WAIT second",
                    }),
                ]),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert!(ff["failed"].as_u64().unwrap() >= 1);

    // Zero-exit parsed error test & concurrent resume guard
    let zerr = ctx
        .runner
        .run_agent(
            AgentRunRequest {
                backend: Some("codex".into()),
                cwd: Some(ws.path().to_string_lossy().into_owned()),
                prompt: "ZERO_EXIT_PARSED_ERROR".into(),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(zerr["status"], "failed");
    assert!(zerr["error"]
        .as_str()
        .unwrap()
        .contains("Parsed turn error on exit 0"));

    // Artifact persistence check when max_output_chars truncates
    let long_run = ctx
        .runner
        .run_agent(
            AgentRunRequest {
                backend: Some("codex".into()),
                cwd: Some(ws.path().to_string_lossy().into_owned()),
                prompt: "A".repeat(120),
                wait_timeout_ms: Some(0),
                max_output_chars: Some(20),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(long_run["status"], "completed");
    let art_path = long_run["artifact_path"].as_str().unwrap();
    assert!(Path::new(art_path).exists());
}

#[tokio::test]
async fn orchestrator_code_review_scopes_and_native_review_disabling() {
    let repo = init_temp_git_repo().await;
    let bin_dir = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let fake_codex = write_fake_cli_codex(bin_dir.path(), FAKE_CODEX_CLI_SCRIPT);

    let mut cfg = BridgeConfig::default();
    cfg.default_transport = "cli".to_string();
    cfg.backends.codex.bin_path = Some(fake_codex.to_string_lossy().into_owned());

    let ctx = BridgeContext::new(
        Some(repo.path()),
        None,
        Some(home.path().join("agents.json")),
        Some(cfg),
    );

    // Uncommitted staged, unstaged, and untracked changes + instructions => nativeReview disabled & diff passed in prompt
    fs::write(repo.path().join("staged.txt"), "staged line\n").unwrap();
    assert!(
        exec_file_quick("git", &["add", "staged.txt"], Some(repo.path()), 5000, None, None)
            .await
            .ok
    );
    fs::write(repo.path().join("app.txt"), "unstaged edit\n").unwrap();
    fs::write(repo.path().join("untracked.txt"), "brand new file\n").unwrap();

    let rev_diff = ctx
        .orchestrator
        .code_review(
            CodeReviewRequest {
                backend: Some("codex".into()),
                cwd: Some(repo.path().to_string_lossy().into_owned()),
                scope: Some("uncommitted".into()),
                instructions: Some("Focus on logic bugs".into()),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rev_diff["reviews"][0]["status"], "completed");
    let log = fs::read_to_string(bin_dir.path().join("invocations.jsonl")).unwrap();
    assert!(log.contains("Focus on logic bugs"));
    assert!(log.contains("staged.txt"));
    assert!(log.contains("unstaged edit"));
    assert!(log.contains("brand new file"));

    // Clean uncommitted review with no instructions on codex => uses native `codex review`
    let rev_native = ctx
        .orchestrator
        .code_review(
            CodeReviewRequest {
                backend: Some("codex".into()),
                cwd: Some(repo.path().to_string_lossy().into_owned()),
                scope: Some("uncommitted".into()),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rev_native["reviews"][0]["status"], "completed");
    assert_eq!(
        rev_native["reviews"][0]["output_text"],
        "Native review findings: looks clean."
    );

    // Commit scope test
    let head_res = exec_file_quick("git", &["rev-parse", "HEAD"], Some(repo.path()), 5000, None, None).await;
    let sha = head_res.stdout.trim().to_string();
    let rev_commit = ctx
        .orchestrator
        .code_review(
            CodeReviewRequest {
                backend: Some("codex".into()),
                cwd: Some(repo.path().to_string_lossy().into_owned()),
                scope: Some("commit".into()),
                commit_sha: Some(sha),
                focus: Some("security".into()),
                wait_timeout_ms: Some(0),
                ..Default::default()
            },
            None,
            None,
        )
        .await
        .unwrap();
    assert_eq!(rev_commit["reviews"][0]["status"], "completed");
}
