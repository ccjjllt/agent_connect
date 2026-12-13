use agent_connect::backends::codex::CodexBackend;
use agent_connect::backends::grok::{
    create_grok_config_overlay, upsert_model_context_window_toml, GrokBackend,
};
use agent_connect::backends::opencode::OpencodeBackend;
use agent_connect::backends::{BackendRegistry, CodingBackend};
use agent_connect::config::BridgeConfig;
use agent_connect::core::types::AgentRunRequest;
use agent_connect::utils::exec::cleanup_paths;
use agent_connect::utils::text::{parse_context_window, parse_toml_sections};
use serde_json::json;
use std::collections::HashMap;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use tempfile::TempDir;

fn make_fake_bin(name: &str) -> (TempDir, PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join(name);
    fs::write(&file, "#!/bin/sh\nexit 0\n").unwrap();
    let mut perms = fs::metadata(&file).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&file, perms).unwrap();
    (dir, file)
}

#[test]
fn registry_normalizes_aliases_and_errors_on_unknown() {
    let reg = BackendRegistry::new_default();
    assert_eq!(reg.normalize_id("codex-cli"), Some("codex"));
    assert_eq!(reg.normalize_id("openai-codex"), Some("codex"));
    assert_eq!(reg.normalize_id("grok-cli"), Some("grok"));
    assert_eq!(reg.normalize_id("oc"), Some("opencode"));
    assert_eq!(reg.normalize_id("open-code"), Some("opencode"));
    assert_eq!(reg.get("codex-cli").unwrap().id(), "codex");

    let err = match reg.get("unknown-cli") {
        Ok(_) => panic!("Expected Unknown backend error"),
        Err(e) => e,
    };
    assert!(err.contains("Unknown backend"), "unexpected err: {err}");
}

#[test]
fn parse_context_window_and_toml_sections_work() {
    assert_eq!(parse_context_window(Some(&json!(500_000))).unwrap(), Some(500_000));
    assert_eq!(parse_context_window(Some(&json!("500k"))).unwrap(), Some(500_000));
    assert_eq!(parse_context_window(Some(&json!("256K"))).unwrap(), Some(256_000));
    assert_eq!(parse_context_window(Some(&json!("1m"))).unwrap(), Some(1_000_000));
    assert_eq!(parse_context_window(Some(&json!("1.05m"))).unwrap(), Some(1_050_000));
    assert_eq!(parse_context_window(Some(&json!("500,000"))).unwrap(), Some(500_000));
    assert_eq!(parse_context_window(None).unwrap(), None);
    let err = parse_context_window(Some(&json!("abc"))).unwrap_err();
    assert!(err.contains("Invalid context_window"), "unexpected err: {err}");

    let parsed = parse_toml_sections(
        r#"
[ui]
theme = "groknight"

[models]
default = "grok-4.7"
default_reasoning_effort = "xhigh"
"#,
    );
    assert_eq!(
        parsed["models"].get("default").and_then(|v| v.as_str()),
        Some("grok-4.7")
    );
    assert_eq!(
        parsed["models"]
            .get("default_reasoning_effort")
            .and_then(|v| v.as_str()),
        Some("xhigh")
    );

    let updated = upsert_model_context_window_toml(
        "[models]\ndefault = \"grok-4.7\"\n",
        "grok-4.7",
        500_000,
    );
    assert!(updated.contains("[model.\"grok-4.7\"]\ncontext_window = 500000"));

    let replaced = upsert_model_context_window_toml(
        "[model.\"grok-4.7\"]\ncontext_window = 256000\ntemperature = 0.5\n",
        "grok-4.7",
        500_000,
    );
    assert!(replaced.contains("context_window = 500000"));
    assert_eq!(replaced.matches("[model.\"grok-4.7\"]").count(), 1);

    let commented = upsert_model_context_window_toml(
        "[model.\"grok-4.7\"] # pinned\ntemperature = 0.4\n[other]\nx = 1\n",
        "grok-4.7",
        500_000,
    );
    assert!(commented.contains(
        "[model.\"grok-4.7\"] # pinned\ntemperature = 0.4\ncontext_window = 500000\n[other]"
    ));
    assert_eq!(commented.matches("[model.\"grok-4.7\"]").count(), 1);
}

#[tokio::test]
async fn codex_build_invocation_and_parser() {
    let (_bin_dir, bin_file) = make_fake_bin("codex");
    let cwd = tempfile::tempdir().unwrap();
    let mut config = BridgeConfig::default();
    config.backends.codex.bin_path = Some(bin_file.to_string_lossy().into_owned());

    // 1. New turn (non-git dir)
    let inv_new = CodexBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Inspect repo".into(),
                model: Some("gpt-6.2-sol".into()),
                reasoning_effort: Some("high".into()),
                context_window: Some(json!("500k")),
                role: Some("Auditor".into()),
                permission_mode: Some("read_only".into()),
                files: Some(vec!["/tmp/img.png".into(), "/tmp/notes.md".into()]),
                output_schema: Some(json!({
                    "type": "object",
                    "properties": { "ok": { "type": "boolean" } }
                })),
                ..Default::default()
            },
            &config,
            Some(false),
        )
        .await
        .unwrap();

    assert_eq!(inv_new.bin, bin_file);
    assert!(inv_new.args.contains(&"exec".to_string()));
    assert!(inv_new.args.contains(&"--json".to_string()));
    assert!(inv_new.args.contains(&"-C".to_string()));
    assert!(inv_new.args.contains(&"-s".to_string()));
    assert!(inv_new.args.contains(&"read-only".to_string()));
    assert!(inv_new.args.contains(&"approval_policy=\"never\"".to_string()));
    assert!(inv_new.args.contains(&"--skip-git-repo-check".to_string()));
    assert!(inv_new.args.contains(&"-m".to_string()));
    assert!(inv_new.args.contains(&"gpt-6.2-sol".to_string()));
    assert!(inv_new.args.contains(&"model_reasoning_effort=\"high\"".to_string()));
    assert!(inv_new.args.contains(&"model_context_window=500000".to_string()));
    assert!(inv_new.args.contains(&"-i".to_string()));
    assert!(inv_new.args.contains(&"/tmp/img.png".to_string()));
    assert!(inv_new.args.contains(&"--output-schema".to_string()));
    assert_eq!(inv_new.args.last().map(String::as_str), Some("-"));
    let stdin = inv_new.stdin_text.as_deref().unwrap();
    assert!(stdin.contains("<role>\nAuditor\n</role>"));
    assert!(stdin.contains("/tmp/notes.md"));
    cleanup_paths(&inv_new.cleanup_paths);

    // 2. Resume turn: must NOT include -C or -s
    let inv_resume = CodexBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Continue".into(),
                session_id: Some("thread-123".into()),
                permission_mode: Some("workspace_write".into()),
                model: Some("gpt-6-sol".into()),
                context_window: Some(json!(500_000)),
                ..Default::default()
            },
            &config,
            Some(true),
        )
        .await
        .unwrap();
    assert_eq!(&inv_resume.args[0..2], &["exec", "resume"]);
    assert!(!inv_resume.args.contains(&"-C".to_string()));
    assert!(!inv_resume.args.contains(&"-s".to_string()));
    assert!(!inv_resume.args.contains(&"--skip-git-repo-check".to_string()));
    assert!(inv_resume.args.contains(&"sandbox_mode=\"workspace-write\"".to_string()));
    assert!(inv_resume.args.contains(&"approval_policy=\"never\"".to_string()));
    assert!(inv_resume.args.contains(&"model_context_window=500000".to_string()));
    assert_eq!(
        &inv_resume.args[inv_resume.args.len() - 2..],
        &["thread-123", "-"]
    );
    cleanup_paths(&inv_resume.cleanup_paths);

    // 3. Fork turn
    let inv_fork = CodexBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Branch off".into(),
                session_id: Some("thread-123".into()),
                fork: Some(true),
                permission_mode: Some("full_access".into()),
                ..Default::default()
            },
            &config,
            Some(true),
        )
        .await
        .unwrap();
    assert_eq!(&inv_fork.args[0..2], &["exec", "fork"]);
    assert!(inv_fork
        .args
        .contains(&"--dangerously-bypass-approvals-and-sandbox".to_string()));
    assert_eq!(
        &inv_fork.args[inv_fork.args.len() - 2..],
        &["thread-123", "-"]
    );
    cleanup_paths(&inv_fork.cleanup_paths);

    // 4. Native review: must NOT pass -m, -C, or --json
    let inv_review = CodexBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                mode: Some("review".into()),
                native_review: Some(true),
                review_scope: Some("base".into()),
                base_branch: Some("main".into()),
                model: Some("gpt-6.2-sol".into()),
                reasoning_effort: Some("xhigh".into()),
                context_window: Some(json!("500k")),
                prompt: "Check security".into(),
                ..Default::default()
            },
            &config,
            Some(true),
        )
        .await
        .unwrap();
    assert_eq!(inv_review.args[0], "review");
    assert!(!inv_review.args.contains(&"-m".to_string()));
    assert!(!inv_review.args.contains(&"-C".to_string()));
    assert!(!inv_review.args.contains(&"--json".to_string()));
    assert!(inv_review.args.contains(&"model=\"gpt-6.2-sol\"".to_string()));
    assert!(inv_review.args.contains(&"model_context_window=500000".to_string()));
    assert!(inv_review.args.contains(&"--base".to_string()));
    assert!(inv_review.args.contains(&"main".to_string()));
    assert!(!inv_review.args.contains(&"-".to_string()));
    assert_eq!(inv_review.stdin_text, None);
    assert_eq!(inv_review.parser_mode, "plain");
    cleanup_paths(&inv_review.cleanup_paths);

    // 5. Default permission_mode -> auto_approve (--approve-for-me)
    let inv_default = CodexBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Implement feature".into(),
                model: Some("gpt-6.2-sol".into()),
                ..Default::default()
            },
            &config,
            Some(true),
        )
        .await
        .unwrap();
    assert!(inv_default.args.contains(&"--approve-for-me".to_string()));
    cleanup_paths(&inv_default.cleanup_paths);

    // 6. Codex parser checks
    let mut parser = CodexBackend.create_output_parser("jsonl");
    for line in [
        json!({ "type": "thread.started", "thread_id": "th_abc" }),
        json!({ "type": "item.completed", "item": { "type": "reasoning", "text": "Checked auth" } }),
        json!({ "type": "item.completed", "item": { "type": "command_execution", "command": "npm test" } }),
        json!({ "type": "item.completed", "item": { "type": "agent_message", "text": "Intermediate text" } }),
        json!({ "type": "turn.completed", "usage": { "input_tokens": 100, "output_tokens": 50 } }),
    ] {
        parser.feed_line(&line.to_string());
    }
    let res = parser.finalize("", "", Some(0), "Final answer from file\n");
    assert_eq!(res.session_id.as_deref(), Some("th_abc"));
    assert_eq!(res.text, "Final answer from file");
    assert_eq!(res.reasoning, "Checked auth");
    assert_eq!(res.usage, Some(json!({ "input_tokens": 100, "output_tokens": 50 })));
    assert_eq!(res.events.len(), 1);

    let mut phase_parser = CodexBackend.create_output_parser("jsonl");
    phase_parser.feed_line(&json!({ "type": "thread.started", "thread_id": "th_p" }).to_string());
    phase_parser.feed_line(&json!({ "type": "error", "message": "Transient stream reset" }).to_string());
    phase_parser.feed_line(
        &json!({
            "type": "item.completed",
            "item": { "type": "agent_message", "phase": "final_answer", "text": "Verified answer." }
        })
        .to_string(),
    );
    phase_parser.feed_line(
        &json!({
            "type": "item.completed",
            "item": { "type": "agent_message", "phase": "commentary", "text": "Trailing commentary" }
        })
        .to_string(),
    );
    phase_parser.feed_line(
        &json!({ "type": "turn.completed", "usage": { "total_tokens": 50 } }).to_string(),
    );
    let phase_res = phase_parser.finalize("", "", Some(0), "");
    assert_eq!(phase_res.text, "Verified answer.");
    assert_eq!(phase_res.error, None);
    assert_eq!(phase_res.stop_reason, "EndTurn");

    let mut failed_parser = CodexBackend.create_output_parser("jsonl");
    failed_parser.feed_line(
        &json!({ "type": "turn.failed", "error": { "message": "Fatal turn failure" } }).to_string(),
    );
    let failed_res = failed_parser.finalize("", "", Some(0), "");
    assert_eq!(failed_res.stop_reason, "Error");
    assert!(failed_res
        .error
        .as_deref()
        .unwrap()
        .contains("Fatal turn failure"));
}

#[tokio::test]
async fn opencode_build_invocation_and_parser() {
    let (_bin_dir, bin_file) = make_fake_bin("opencode");
    let cwd = tempfile::tempdir().unwrap();
    let mut config = BridgeConfig::default();
    config.backends.opencode.bin_path = Some(bin_file.to_string_lossy().into_owned());

    let inv = OpencodeBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "- starts with dash".into(),
                model: Some("opencode/claude-opus-5-5".into()),
                reasoning_effort: Some("high".into()),
                permission_mode: Some("read_only".into()),
                session_id: Some("ses_1".into()),
                fork: Some(true),
                files: Some(vec!["/tmp/a.ts".into()]),
                name: Some("read-check".into()),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();

    assert_eq!(inv.bin, bin_file);
    assert!(inv.args.contains(&"run".to_string()));
    assert!(inv.args.contains(&"--format".to_string()));
    assert!(inv.args.contains(&"json".to_string()));
    assert!(inv.args.contains(&"--session".to_string()));
    assert!(inv.args.contains(&"ses_1".to_string()));
    assert!(inv.args.contains(&"--fork".to_string()));
    assert!(inv.args.contains(&"opencode/claude-opus-5-5#high".to_string()));
    assert!(inv.args.contains(&"--agent".to_string()));
    assert!(inv.args.contains(&"plan".to_string()));
    assert!(inv.args.contains(&"--auto".to_string()));
    assert!(inv.args.contains(&"--thinking".to_string()));
    assert!(inv.args.contains(&"-f".to_string()));
    assert!(inv.args.contains(&"/tmp/a.ts".to_string()));
    assert!(inv.args.last().unwrap().starts_with("\n-"));
    cleanup_paths(&inv.cleanup_paths);

    // Default -> build + --auto
    let inv_default = OpencodeBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Edit file".into(),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();
    let idx = inv_default
        .args
        .iter()
        .position(|a| a == "--agent")
        .unwrap();
    assert_eq!(inv_default.args[idx + 1], "build");
    assert!(inv_default.args.contains(&"--auto".to_string()));
    cleanup_paths(&inv_default.cleanup_paths);

    // read_only overrides writable profile "build" -> "plan"
    let inv_ro = OpencodeBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Inspect safely".into(),
                permission_mode: Some("read_only".into()),
                agent_profile: Some("build".into()),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();
    let idx_ro = inv_ro.args.iter().position(|a| a == "--agent").unwrap();
    assert_eq!(inv_ro.args[idx_ro + 1], "plan");
    cleanup_paths(&inv_ro.cleanup_paths);

    // Parser checks
    let mut parser = OpencodeBackend.create_output_parser("jsonl");
    for line in [
        json!({ "type": "reasoning", "sessionID": "ses_99", "delta": "Thinking..." }),
        json!({ "type": "text", "sessionID": "ses_99", "delta": "Hello " }),
        json!({ "type": "text", "sessionID": "ses_99", "delta": "World" }),
        json!({ "type": "tool_use", "part": { "tool": "read_file" } }),
        json!({ "type": "step_finish", "part": { "tokens": { "total": 42 }, "cost": 0.001 } }),
    ] {
        parser.feed_line(&line.to_string());
    }
    let parsed = parser.finalize("", "", Some(0), "");
    assert_eq!(parsed.session_id.as_deref(), Some("ses_99"));
    assert_eq!(parsed.text, "Hello World");
    assert_eq!(parsed.reasoning, "Thinking...");
    assert_eq!(
        parsed.usage.as_ref().and_then(|u| u.get("cost")).and_then(|v| v.as_f64()),
        Some(0.001)
    );
    assert_eq!(parsed.events.len(), 1);

    let mut multi_parser = OpencodeBackend.create_output_parser("jsonl");
    multi_parser.feed_line(
        &json!({ "type": "text", "sessionID": "ses_m", "part": { "text": "Inspecting Cargo.toml." } })
            .to_string(),
    );
    multi_parser.feed_line(
        &json!({ "type": "text", "sessionID": "ses_m", "part": { "text": "Project name is agent-connect." } })
            .to_string(),
    );
    let multi_parsed = multi_parser.finalize("", "", Some(0), "");
    assert_eq!(
        multi_parsed.text,
        "Inspecting Cargo.toml.\n\nProject name is agent-connect."
    );

    let mut rec_parser = OpencodeBackend.create_output_parser("jsonl");
    rec_parser.feed_line(
        &json!({ "type": "error", "sessionID": "ses_rec", "error": "server_error: Upstream request failed" })
            .to_string(),
    );
    rec_parser.feed_line(
        &json!({
            "type": "tool_use",
            "sessionID": "ses_rec",
            "part": { "type": "tool", "tool": "read", "state": { "input": { "filePath": "/repo/src/lib.rs" } } }
        })
        .to_string(),
    );
    rec_parser.feed_line(
        &json!({ "type": "step_finish", "part": { "cost": 0.002, "reason": "tool-calls", "tokens": { "total": 10 } } })
            .to_string(),
    );
    rec_parser.feed_line(
        &json!({ "type": "text", "sessionID": "ses_rec", "part": { "text": "Recovered cleanly." } })
            .to_string(),
    );
    rec_parser.feed_line(
        &json!({ "type": "step_finish", "part": { "cost": 0.003, "reason": "stop", "tokens": { "total": 25 } } })
            .to_string(),
    );
    let rec_parsed = rec_parser.finalize("", "", Some(0), "");
    assert_eq!(rec_parsed.error, None);
    assert_eq!(rec_parsed.stop_reason, "EndTurn");
    assert_eq!(rec_parsed.text, "Recovered cleanly.");
    assert!((rec_parsed.usage.unwrap()["cost"].as_f64().unwrap() - 0.005).abs() < 1e-9);
    assert_eq!(rec_parsed.events[1].summary, "read: /repo/src/lib.rs");

    let mut unrec_parser = OpencodeBackend.create_output_parser("jsonl");
    unrec_parser.feed_line(&json!({ "type": "error", "error": "Upstream unavailable" }).to_string());
    let unrec_parsed = unrec_parser.finalize("", "", Some(0), "");
    assert_eq!(unrec_parsed.stop_reason, "Error");
    assert_eq!(unrec_parsed.error.as_deref(), Some("Upstream unavailable"));
}

#[tokio::test]
async fn grok_build_invocation_parser_and_overlay() {
    let (_bin_dir, bin_file) = make_fake_bin("grok");
    let cwd = tempfile::tempdir().unwrap();
    let mut config = BridgeConfig::default();
    config.backends.grok.bin_path = Some(bin_file.to_string_lossy().into_owned());

    let inv = GrokBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Audit config".into(),
                model: Some("grok-4.7".into()),
                reasoning_effort: Some("xhigh".into()),
                permission_mode: Some("read_only".into()),
                session_id: Some("g_sess_1".into()),
                fork: Some(true),
                role: Some("Security Auditor".into()),
                max_turns: Some(4),
                output_schema: Some(json!({ "type": "object" })),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();

    assert_eq!(inv.bin, bin_file);
    let pf_idx = inv.args.iter().position(|a| a == "--prompt-file").unwrap();
    assert_eq!(fs::read_to_string(&inv.args[pf_idx + 1]).unwrap(), "Audit config");
    assert!(inv.args.contains(&"streaming-json".to_string()));
    assert!(inv.args.contains(&"-r".to_string()));
    assert!(inv.args.contains(&"g_sess_1".to_string()));
    assert!(inv.args.contains(&"--fork-session".to_string()));
    assert!(inv.args.contains(&"-m".to_string()));
    assert!(inv.args.contains(&"grok-4.7".to_string()));
    assert!(inv.args.contains(&"--reasoning-effort".to_string()));
    assert!(inv.args.contains(&"xhigh".to_string()));
    let sb_idx = inv.args.iter().position(|a| a == "--sandbox").unwrap();
    assert_eq!(inv.args[sb_idx + 1], "read-only");
    let pm_idx = inv
        .args
        .iter()
        .position(|a| a == "--permission-mode")
        .unwrap();
    assert_eq!(inv.args[pm_idx + 1], "auto");
    assert!(inv.args.contains(&"--always-approve".to_string()));
    assert!(inv.args.contains(&"--no-plan".to_string()));
    let ro_dis_idx = inv
        .args
        .iter()
        .position(|a| a == "--disallowed-tools")
        .unwrap();
    let ro_dis = &inv.args[ro_dis_idx + 1];
    assert!(ro_dis.contains("run_terminal_cmd"));
    assert!(ro_dis.contains("monitor"));
    assert!(ro_dis.contains("enter_plan_mode"));
    assert!(ro_dis.contains("exit_plan_mode"));
    assert!(inv.args.contains(&"--json-schema".to_string()));
    assert!(inv.args.contains(&"--max-turns".to_string()));
    cleanup_paths(&inv.cleanup_paths);

    // Default auto_approve
    let inv_default = GrokBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Implement helper".into(),
                model: Some("grok-4.7".into()),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();
    let dis_idx = inv_default
        .args
        .iter()
        .position(|a| a == "--disallowed-tools")
        .unwrap();
    let dis = &inv_default.args[dis_idx + 1];
    assert!(dis.contains("ask_user_question"));
    assert!(dis.contains("enter_plan_mode"));
    assert!(dis.contains("exit_plan_mode"));
    cleanup_paths(&inv_default.cleanup_paths);

    // Overlay isolation safety test
    let fake_grok_home = tempfile::tempdir().unwrap();
    fs::write(fake_grok_home.path().join("auth.json"), "{\"token\":\"secret\"}\n").unwrap();
    let orig_toml = "[models]\ndefault = \"grok-4.7\"\ndefault_reasoning_effort = \"xhigh\"\n";
    fs::write(fake_grok_home.path().join("config.toml"), orig_toml).unwrap();

    let mut req_env = HashMap::new();
    req_env.insert(
        "GROK_HOME".to_string(),
        fake_grok_home.path().to_string_lossy().into_owned(),
    );
    let inv_overlay = GrokBackend
        .build_invocation(
            &AgentRunRequest {
                cwd: Some(cwd.path().to_string_lossy().into_owned()),
                prompt: "Check overlay".into(),
                model: Some("grok-4.7".into()),
                reasoning_effort: Some("xhigh".into()),
                context_window: Some(json!("500k")),
                env: Some(req_env),
                ..Default::default()
            },
            &config,
            None,
        )
        .await
        .unwrap();

    let overlay_home = PathBuf::from(&inv_overlay.env["GROK_HOME"]);
    assert_ne!(overlay_home, fake_grok_home.path());
    assert!(fs::symlink_metadata(overlay_home.join("auth.json"))
        .unwrap()
        .file_type()
        .is_symlink());
    assert!(fake_grok_home.path().join("sessions").exists());
    assert!(fs::symlink_metadata(overlay_home.join("sessions"))
        .unwrap()
        .file_type()
        .is_symlink());
    let overlay_toml = fs::read_to_string(overlay_home.join("config.toml")).unwrap();
    assert!(overlay_toml.contains("[model.\"grok-4.7\"]\ncontext_window = 500000"));
    cleanup_paths(&inv_overlay.cleanup_paths);
    assert!(!overlay_home.exists());
    assert_eq!(
        fs::read_to_string(fake_grok_home.path().join("config.toml")).unwrap(),
        orig_toml
    );

    // Direct create_grok_config_overlay helper with custom default model
    let overlay_dir =
        create_grok_config_overlay(fake_grok_home.path(), "grok-custom-test", 500_000).unwrap();
    let custom_toml = fs::read_to_string(overlay_dir.join("config.toml")).unwrap();
    assert!(custom_toml.contains("[model.\"grok-custom-test\"]\ncontext_window = 500000"));
    cleanup_paths(&[overlay_dir]);

    // Parser checks (coalesced thoughts, subagent filtering, rich cost, stderr PermissionRequired)
    let mut thought_parser = GrokBackend.create_output_parser("streaming-json");
    thought_parser.feed_line(&json!({ "type": "thought", "data": "Step 1. " }).to_string());
    thought_parser.feed_line(&json!({ "type": "thought", "data": "Step 2." }).to_string());
    thought_parser.feed_line(&json!({ "type": "text", "data": "Done" }).to_string());
    let thought_res = thought_parser.finalize("", "", Some(0), "");
    assert_eq!(thought_res.reasoning, "Step 1. Step 2.");
    assert_eq!(
        thought_res
            .events
            .iter()
            .filter(|e| e.event_type == "thought")
            .count(),
        1
    );

    let mut rich = GrokBackend.create_output_parser("streaming-json");
    for line in [
        json!({ "type": "error", "message": "Transient error before retry" }),
        json!({ "type": "text", "data": "Check" }),
        json!({ "type": "text", "data": "ing" }),
        json!({
            "type": "tool_call",
            "toolCallId": "tc_1",
            "toolName": "read_file",
            "rawInput": { "target_file": "/repo/Cargo.toml" }
        }),
        json!({ "type": "tool_call_update", "toolCallId": "tc_1", "status": "completed" }),
        json!({
            "type": "tool_call",
            "toolCallId": "tc_sub_1",
            "toolName": "spawn_subagent",
            "rawInput": { "description": "inspect child" }
        }),
        json!({ "type": "text", "data": "subagent noisy tokens" }),
        json!({
            "type": "tool_call_update",
            "toolCallId": "tc_sub_1",
            "status": "completed",
            "rawOutput": { "type": "SubagentCompleted", "output": "done" }
        }),
        json!({ "type": "usage", "usage": { "input_tokens": 100 } }),
        json!({ "type": "text", "data": "Final verdict." }),
        json!({
            "type": "end",
            "stopReason": "end_turn",
            "sessionId": "g_rich",
            "total_cost_usd": 0.012,
            "num_turns": 2,
            "usage": { "input_tokens": 120, "output_tokens": 40 }
        }),
    ] {
        rich.feed_line(&line.to_string());
    }
    let rich_res = rich.finalize("", "", Some(0), "");
    assert_eq!(rich_res.text, "Checking\n\nFinal verdict.");
    assert_eq!(rich_res.error, None);
    let usage = rich_res.usage.unwrap();
    assert!((usage["cost"].as_f64().unwrap() - 0.012).abs() < 1e-9);
    assert_eq!(usage["num_turns"], 2);
    assert!(!rich_res.events.iter().any(|e| e.event_type == "usage"));
    assert!(rich_res
        .events
        .iter()
        .any(|e| e.event_type == "tool_call" && e.summary == "read_file: /repo/Cargo.toml"));

    let mut perm_parser = GrokBackend.create_output_parser("streaming-json");
    perm_parser.feed_line(&json!({ "type": "text", "data": "Starting..." }).to_string());
    perm_parser.feed_line(
        &json!({ "type": "end", "stopReason": "end_turn", "sessionId": "g_perm" }).to_string(),
    );
    let perm_res = perm_parser.finalize(
        "",
        "permission required: Measure was not run, as a headless run cannot ask for approval\n",
        Some(0),
        "",
    );
    assert_eq!(perm_res.stop_reason, "PermissionRequired");
    assert!(perm_res
        .error
        .as_deref()
        .unwrap()
        .to_ascii_lowercase()
        .contains("permission required"));
}
