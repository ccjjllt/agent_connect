import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { cleanupPaths } from "../src/backends/base.mjs";
import { codexBackend } from "../src/backends/codex.mjs";
import { grokBackend, upsertModelContextWindowToml } from "../src/backends/grok.mjs";
import { opencodeBackend } from "../src/backends/opencode.mjs";
import { createRegistry } from "../src/backends/registry.mjs";
import { parseContextWindow, parseTomlSections } from "../src/utils/text.mjs";

function makeFakeBin(name) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-fakebin-"));
  const file = path.join(dir, name);
  fs.writeFileSync(file, "#!/usr/bin/env node\n", { mode: 0o755 });
  return { dir, file };
}

test("registry normalizes backend aliases and throws on unknown", () => {
  const reg = createRegistry();
  assert.equal(reg.normalizeId("codex-cli"), "codex");
  assert.equal(reg.normalizeId("grok-cli"), "grok");
  assert.equal(reg.normalizeId("oc"), "opencode");
  assert.equal(reg.getBackend("codex-cli").id, "codex");
  assert.throws(() => reg.getBackend("unknown-cli"), /Unknown backend/);
});

test("parseContextWindow and parseTomlSections handle shorthands and sections", () => {
  assert.equal(parseContextWindow(500000), 500000);
  assert.equal(parseContextWindow("500k"), 500000);
  assert.equal(parseContextWindow("256K"), 256000);
  assert.equal(parseContextWindow("1m"), 1000000);
  assert.equal(parseContextWindow("1.05m"), 1050000);
  assert.equal(parseContextWindow("500,000"), 500000);
  assert.equal(parseContextWindow(null), null);
  assert.throws(() => parseContextWindow("abc"), /Invalid context_window/);

  const parsed = parseTomlSections(`
[ui]
theme = "groknight"

[models]
default = "grok-4.7"
default_reasoning_effort = "xhigh"
`);
  assert.equal(parsed.models.default, "grok-4.7");
  assert.equal(parsed.models.default_reasoning_effort, "xhigh");

  const updated = upsertModelContextWindowToml(
    '[models]\ndefault = "grok-4.7"\n',
    "grok-4.7",
    500000
  );
  assert.match(updated, /\[model\."grok-4\.7"\]\ncontext_window = 500000/);

  const replaced = upsertModelContextWindowToml(
    '[model."grok-4.7"]\ncontext_window = 256000\ntemperature = 0.5\n',
    "grok-4.7",
    500000
  );
  assert.match(replaced, /context_window = 500000/);
  assert.equal((replaced.match(/\[model\."grok-4\.7"\]/g) || []).length, 1);

  const commented = upsertModelContextWindowToml(
    '[model."grok-4.7"] # pinned\ntemperature = 0.4\n[other]\nx = 1\n',
    "grok-4.7",
    500000
  );
  assert.match(commented, /\[model\."grok-4\.7"\] # pinned\ntemperature = 0\.4\ncontext_window = 500000\n\[other\]/);
  assert.equal((commented.match(/\[model\."grok-4\.7"\]/g) || []).length, 1);
});

test("codex buildInvocation handles new, resume, fork, and native review properly", async () => {
  const fake = makeFakeBin("codex");
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), "ac-cwd-"));
  const config = { backends: { codex: { binPath: fake.file } } };

  try {
    // 1. New turn (non-git dir)
    const invNew = await codexBackend.buildInvocation(
      {
        cwd,
        prompt: "Inspect repo",
        model: "gpt-6.2-sol",
        reasoning_effort: "high",
        context_window: "500k",
        role: "Auditor",
        permission_mode: "read_only",
        files: ["/tmp/img.png", "/tmp/notes.md"],
        output_schema: { type: "object", properties: { ok: { type: "boolean" } } },
      },
      { config, isGitRepo: false }
    );
    assert.equal(invNew.bin, fake.file);
    assert.ok(invNew.args.includes("exec"));
    assert.ok(invNew.args.includes("--json"));
    assert.ok(invNew.args.includes("-C"));
    assert.ok(invNew.args.includes("-s"));
    assert.ok(invNew.args.includes("read-only"));
    assert.ok(invNew.args.includes('approval_policy="never"'));
    assert.ok(invNew.args.includes("--skip-git-repo-check"));
    assert.ok(invNew.args.includes("-m"));
    assert.ok(invNew.args.includes("gpt-6.2-sol"));
    assert.ok(invNew.args.includes('model_reasoning_effort="high"'));
    assert.ok(invNew.args.includes("model_context_window=500000"));
    assert.ok(invNew.args.includes("-i"));
    assert.ok(invNew.args.includes("/tmp/img.png"));
    assert.ok(invNew.args.includes("--output-schema"));
    assert.equal(invNew.args[invNew.args.length - 1], "-");
    assert.match(invNew.stdinText, /<role>\nAuditor\n<\/role>/);
    assert.match(invNew.stdinText, /\/tmp\/notes\.md/);
    cleanupPaths(invNew.cleanupPaths);

    // 2. Resume turn: MUST NOT include -C or -s
    const invResume = await codexBackend.buildInvocation(
      {
        cwd,
        prompt: "Continue",
        session_id: "thread-123",
        permission_mode: "workspace_write",
        model: "gpt-6-sol",
        context_window: 500000,
      },
      { config, isGitRepo: true }
    );
    assert.equal(invResume.args[0], "exec");
    assert.equal(invResume.args[1], "resume");
    assert.equal(invResume.args.includes("-C"), false);
    assert.equal(invResume.args.includes("-s"), false);
    assert.equal(invResume.args.includes("--skip-git-repo-check"), false);
    assert.ok(invResume.args.includes('sandbox_mode="workspace-write"'));
    assert.ok(invResume.args.includes('approval_policy="never"'));
    assert.ok(invResume.args.includes("model_context_window=500000"));
    assert.deepEqual(invResume.args.slice(-2), ["thread-123", "-"]);
    cleanupPaths(invResume.cleanupPaths);

    // 3. Fork turn
    const invFork = await codexBackend.buildInvocation(
      {
        cwd,
        prompt: "Branch off",
        session_id: "thread-123",
        fork: true,
        permission_mode: "full_access",
      },
      { config, isGitRepo: true }
    );
    assert.equal(invFork.args[0], "exec");
    assert.equal(invFork.args[1], "fork");
    assert.ok(invFork.args.includes("--dangerously-bypass-approvals-and-sandbox"));
    assert.deepEqual(invFork.args.slice(-2), ["thread-123", "-"]);
    cleanupPaths(invFork.cleanupPaths);

    // 4. Native review: MUST NOT pass -m, -C, or --json
    const invReview = await codexBackend.buildInvocation(
      {
        cwd,
        mode: "review",
        nativeReview: true,
        reviewScope: "base",
        base_branch: "main",
        model: "gpt-6.2-sol",
        reasoning_effort: "xhigh",
        context_window: "500k",
        prompt: "Check security",
      },
      { config, isGitRepo: true }
    );
    assert.equal(invReview.args[0], "review");
    assert.equal(invReview.args.includes("-m"), false);
    assert.equal(invReview.args.includes("-C"), false);
    assert.equal(invReview.args.includes("--json"), false);
    assert.ok(invReview.args.includes('model="gpt-6.2-sol"'));
    assert.ok(invReview.args.includes("model_context_window=500000"));
    assert.ok(invReview.args.includes("--base"));
    assert.ok(invReview.args.includes("main"));
    assert.equal(invReview.args.includes("-"), false);
    assert.equal(invReview.stdinText, null);
    assert.equal(invReview.parserMode, "plain");
    cleanupPaths(invReview.cleanupPaths);

    // 5. Default permission_mode -> auto_approve (--approve-for-me)
    const invDefault = await codexBackend.buildInvocation(
      { cwd, prompt: "Implement feature", model: "gpt-6.2-sol" },
      { config, isGitRepo: true }
    );
    assert.ok(invDefault.args.includes("--approve-for-me"));
    cleanupPaths(invDefault.cleanupPaths);
  } finally {
    cleanupPaths([fake.dir, cwd]);
  }
});

test("codex parser extracts thread_id, reasoning, activity, usage, and output file text", () => {
  const parser = codexBackend.createOutputParser({ parserMode: "jsonl" });
  const lines = [
    JSON.stringify({ type: "thread.started", thread_id: "th_abc" }),
    JSON.stringify({ type: "item.completed", item: { type: "reasoning", text: "Checked auth" } }),
    JSON.stringify({ type: "item.completed", item: { type: "command_execution", command: "npm test" } }),
    JSON.stringify({ type: "item.completed", item: { type: "agent_message", text: "Intermediate text" } }),
    JSON.stringify({ type: "turn.completed", usage: { input_tokens: 100, output_tokens: 50 } }),
  ];
  for (const l of lines) parser.feedLine(l);
  const res = parser.finalize({ exitCode: 0, outputFileText: "Final answer from file\n" });
  assert.equal(res.sessionId, "th_abc");
  assert.equal(res.text, "Final answer from file");
  assert.equal(res.reasoning, "Checked auth");
  assert.deepEqual(res.usage, { input_tokens: 100, output_tokens: 50 });
  assert.equal(res.events.length, 1);

  // Prefers phase="final_answer" over commentary, and clears transient error on turn.completed
  const phaseParser = codexBackend.createOutputParser({ parserMode: "jsonl" });
  phaseParser.feedLine(JSON.stringify({ type: "thread.started", thread_id: "th_p" }));
  phaseParser.feedLine(JSON.stringify({ type: "error", message: "Transient stream reset" }));
  phaseParser.feedLine(
    JSON.stringify({
      type: "item.completed",
      item: { type: "agent_message", phase: "final_answer", text: "Verified answer." },
    })
  );
  phaseParser.feedLine(
    JSON.stringify({
      type: "item.completed",
      item: { type: "agent_message", phase: "commentary", text: "Trailing commentary" },
    })
  );
  phaseParser.feedLine(JSON.stringify({ type: "turn.completed", usage: { total_tokens: 50 } }));
  const phaseRes = phaseParser.finalize({ exitCode: 0 });
  assert.equal(phaseRes.text, "Verified answer.");
  assert.equal(phaseRes.error, null);
  assert.equal(phaseRes.stopReason, "EndTurn");

  // turn.failed remains fatal even on exitCode === 0
  const failedParser = codexBackend.createOutputParser({ parserMode: "jsonl" });
  failedParser.feedLine(JSON.stringify({ type: "turn.failed", error: { message: "Fatal turn failure" } }));
  const failedRes = failedParser.finalize({ exitCode: 0 });
  assert.equal(failedRes.stopReason, "Error");
  assert.match(failedRes.error, /Fatal turn failure/);
});

test("opencode buildInvocation & parser handle models, agents, sessions, and JSONL", async () => {
  const fake = makeFakeBin("opencode");
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), "ac-oc-"));
  const config = { backends: { opencode: { binPath: fake.file } } };

  try {
    const inv = await opencodeBackend.buildInvocation(
      {
        cwd,
        prompt: "- starts with dash",
        model: "opencode/claude-opus-5-5",
        reasoning_effort: "high",
        permission_mode: "read_only",
        session_id: "ses_1",
        fork: true,
        files: ["/tmp/a.ts"],
        name: "read-check",
      },
      { config }
    );
    assert.equal(inv.bin, fake.file);
    assert.ok(inv.args.includes("run"));
    assert.ok(inv.args.includes("--format"));
    assert.ok(inv.args.includes("json"));
    assert.ok(inv.args.includes("--session"));
    assert.ok(inv.args.includes("ses_1"));
    assert.ok(inv.args.includes("--fork"));
    assert.ok(inv.args.includes("opencode/claude-opus-5-5#high"));
    assert.ok(inv.args.includes("--agent"));
    assert.ok(inv.args.includes("plan"));
    assert.ok(inv.args.includes("--auto"));
    assert.ok(inv.args.includes("--thinking"));
    assert.ok(inv.args.includes("-f"));
    assert.ok(inv.args.includes("/tmp/a.ts"));
    assert.equal(inv.args[inv.args.length - 1].startsWith("\n-"), true);
    cleanupPaths(inv.cleanupPaths);

    // Default permission_mode -> auto_approve (--agent build --auto)
    const invDefault = await opencodeBackend.buildInvocation(
      { cwd, prompt: "Edit file" },
      { config }
    );
    assert.ok(invDefault.args.includes("--agent"));
    assert.equal(invDefault.args[invDefault.args.indexOf("--agent") + 1], "build");
    assert.ok(invDefault.args.includes("--auto"));
    cleanupPaths(invDefault.cleanupPaths);

    // read_only overrides explicit writable profiles ("build" / "general") to "plan"
    const invReadOnlyOverride = await opencodeBackend.buildInvocation(
      {
        cwd,
        prompt: "Inspect safely",
        permission_mode: "read_only",
        agent_profile: "build",
      },
      { config }
    );
    assert.ok(invReadOnlyOverride.args.includes("--agent"));
    assert.equal(invReadOnlyOverride.args[invReadOnlyOverride.args.indexOf("--agent") + 1], "plan");
    cleanupPaths(invReadOnlyOverride.cleanupPaths);

    const parser = opencodeBackend.createOutputParser();
    parser.feedLine(JSON.stringify({ type: "reasoning", sessionID: "ses_99", delta: "Thinking..." }));
    parser.feedLine(JSON.stringify({ type: "text", sessionID: "ses_99", delta: "Hello " }));
    parser.feedLine(JSON.stringify({ type: "text", sessionID: "ses_99", delta: "World" }));
    parser.feedLine(JSON.stringify({ type: "tool_use", part: { tool: "read_file" } }));
    parser.feedLine(JSON.stringify({ type: "step_finish", part: { tokens: { total: 42 }, cost: 0.001 } }));
    const parsed = parser.finalize({ exitCode: 0 });
    assert.equal(parsed.sessionId, "ses_99");
    assert.equal(parsed.text, "Hello World");
    assert.equal(parsed.reasoning, "Thinking...");
    assert.equal(parsed.usage.cost, 0.001);
    assert.equal(parsed.events.length, 1);

    const multiParser = opencodeBackend.createOutputParser();
    multiParser.feedLine(
      JSON.stringify({ type: "text", sessionID: "ses_m", part: { text: "Inspecting package.json." } })
    );
    multiParser.feedLine(
      JSON.stringify({ type: "text", sessionID: "ses_m", part: { text: "Project name is agent-connect." } })
    );
    const multiParsed = multiParser.finalize({ exitCode: 0 });
    assert.equal(multiParsed.text, "Inspecting package.json.\n\nProject name is agent-connect.");

    // OpenCode transient error recovers on subsequent text/step_finish + cumulative cost + richer tool summary
    const recoverParser = opencodeBackend.createOutputParser();
    recoverParser.feedLine(JSON.stringify({ type: "error", sessionID: "ses_rec", error: "server_error: Upstream request failed: Endpoint is unavailable." }));
    recoverParser.feedLine(
      JSON.stringify({
        type: "tool_use",
        sessionID: "ses_rec",
        part: { type: "tool", tool: "read", state: { input: { filePath: "/repo/src/index.mjs" } } },
      })
    );
    recoverParser.feedLine(JSON.stringify({ type: "step_finish", part: { cost: 0.002, reason: "tool-calls", tokens: { total: 10 } } }));
    recoverParser.feedLine(JSON.stringify({ type: "text", sessionID: "ses_rec", part: { text: "Recovered cleanly." } }));
    recoverParser.feedLine(JSON.stringify({ type: "step_finish", part: { cost: 0.003, reason: "stop", tokens: { total: 25 } } }));
    const recParsed = recoverParser.finalize({ exitCode: 0 });
    assert.equal(recParsed.error, null);
    assert.equal(recParsed.stopReason, "EndTurn");
    assert.equal(recParsed.text, "Recovered cleanly.");
    assert.equal(recParsed.usage.cost, 0.005);
    assert.equal(recParsed.events[1].summary, "read: /repo/src/index.mjs");

    // Unrecovered error with no output text on exit 0 still fails
    const unrecParser = opencodeBackend.createOutputParser();
    unrecParser.feedLine(JSON.stringify({ type: "error", error: "Upstream unavailable" }));
    const unrecParsed = unrecParser.finalize({ exitCode: 0 });
    assert.equal(unrecParsed.stopReason, "Error");
    assert.equal(unrecParsed.error, "Upstream unavailable");
  } finally {
    cleanupPaths([fake.dir, cwd]);
  }
});

test("grok buildInvocation & parser handle prompt-file, permissions, resume, and streaming-json", async () => {
  const fake = makeFakeBin("grok");
  const cwd = fs.mkdtempSync(path.join(os.tmpdir(), "ac-grok-"));
  const config = { backends: { grok: { binPath: fake.file } } };

  try {
    const inv = await grokBackend.buildInvocation(
      {
        cwd,
        prompt: "Audit config",
        model: "grok-4.7",
        reasoning_effort: "xhigh",
        permission_mode: "read_only",
        session_id: "g_sess_1",
        fork: true,
        role: "Security Auditor",
        max_turns: 4,
        output_schema: { type: "object" },
      },
      { config }
    );
    assert.equal(inv.bin, fake.file);
    assert.ok(inv.args.includes("--prompt-file"));
    const pfIdx = inv.args.indexOf("--prompt-file");
    assert.equal(fs.readFileSync(inv.args[pfIdx + 1], "utf8"), "Audit config");
    assert.ok(inv.args.includes("streaming-json"));
    assert.ok(inv.args.includes("-r"));
    assert.ok(inv.args.includes("g_sess_1"));
    assert.ok(inv.args.includes("--fork-session"));
    assert.ok(inv.args.includes("-m"));
    assert.ok(inv.args.includes("grok-4.7"));
    assert.ok(inv.args.includes("--reasoning-effort"));
    assert.ok(inv.args.includes("xhigh"));
    assert.ok(inv.args.includes("--sandbox"));
    assert.equal(inv.args[inv.args.indexOf("--sandbox") + 1], "read-only");
    assert.ok(inv.args.includes("--permission-mode"));
    assert.equal(inv.args[inv.args.indexOf("--permission-mode") + 1], "auto");
    assert.ok(inv.args.includes("--always-approve"));
    assert.ok(inv.args.includes("--no-plan"));
    assert.ok(inv.args.includes("--disallowed-tools"));
    const roDisIdx = inv.args.indexOf("--disallowed-tools");
    assert.match(inv.args[roDisIdx + 1], /run_terminal_cmd/);
    assert.match(inv.args[roDisIdx + 1], /monitor/);
    assert.match(inv.args[roDisIdx + 1], /enter_plan_mode/);
    assert.match(inv.args[roDisIdx + 1], /exit_plan_mode/);
    assert.ok(inv.args.includes("--json-schema"));
    assert.ok(inv.args.includes("--max-turns"));
    cleanupPaths(inv.cleanupPaths);

    // Default permission_mode -> auto_approve + --no-plan + enter_plan_mode/ask_user_question disallowed
    const invDefault = await grokBackend.buildInvocation(
      { cwd, prompt: "Implement helper", model: "grok-4.7" },
      { config }
    );
    assert.ok(invDefault.args.includes("--permission-mode"));
    assert.equal(invDefault.args[invDefault.args.indexOf("--permission-mode") + 1], "auto");
    assert.ok(invDefault.args.includes("--always-approve"));
    assert.ok(invDefault.args.includes("--no-plan"));
    const disIdx = invDefault.args.indexOf("--disallowed-tools");
    assert.ok(disIdx !== -1);
    assert.match(invDefault.args[disIdx + 1], /ask_user_question/);
    assert.match(invDefault.args[disIdx + 1], /enter_plan_mode/);
    assert.match(invDefault.args[disIdx + 1], /exit_plan_mode/);
    cleanupPaths(invDefault.cleanupPaths);

    const parser = grokBackend.createOutputParser();
    parser.feedLine(JSON.stringify({ type: "thought", data: "Analyzing..." }));
    parser.feedLine(JSON.stringify({ type: "text", data: "All " }));
    parser.feedLine(JSON.stringify({ type: "text", data: "good." }));
    parser.feedLine(
      JSON.stringify({
        type: "end",
        stopReason: "EndTurn",
        sessionId: "g_sess_2",
        requestId: "req_1",
      })
    );
    const parsed = parser.finalize({ exitCode: 0 });
    assert.equal(parsed.text, "All good.");
    assert.equal(parsed.reasoning, "Analyzing...");
    assert.equal(parsed.sessionId, "g_sess_2");
    assert.equal(parsed.stopReason, "EndTurn");
    assert.equal(parsed.requestId, "req_1");

    const errParser = grokBackend.createOutputParser();
    errParser.feedLine(JSON.stringify({ type: "available_commands", tools: ["read_file"] }));
    errParser.feedLine(JSON.stringify({ type: "error", message: "API error 402" }));
    const errParsed = errParser.finalize({
      stdout: '{"type":"available_commands"}\n{"type":"error","message":"API error 402"}',
      exitCode: 1,
    });
    assert.equal(errParsed.text, "");
    assert.equal(errParsed.error, "API error 402");

    // 2. Grok context_window overlay safety test
    const fakeGrokHome = fs.mkdtempSync(path.join(os.tmpdir(), "ac-grokhome-src-"));
    fs.writeFileSync(path.join(fakeGrokHome, "auth.json"), '{"token":"secret"}\n', "utf8");
    fs.writeFileSync(
      path.join(fakeGrokHome, "config.toml"),
      '[models]\ndefault = "grok-4.7"\ndefault_reasoning_effort = "xhigh"\n',
      "utf8"
    );
    const invOverlay = await grokBackend.buildInvocation(
      {
        cwd,
        prompt: "Check overlay",
        model: "grok-4.7",
        reasoning_effort: "xhigh",
        context_window: "500k",
        env: { GROK_HOME: fakeGrokHome },
      },
      { config }
    );
    const overlayHome = invOverlay.env.GROK_HOME;
    assert.notEqual(overlayHome, fakeGrokHome);
    assert.equal(fs.lstatSync(path.join(overlayHome, "auth.json")).isSymbolicLink(), true);
    assert.equal(fs.existsSync(path.join(fakeGrokHome, "sessions")), true);
    assert.equal(fs.lstatSync(path.join(overlayHome, "sessions")).isSymbolicLink(), true);
    const overlayToml = fs.readFileSync(path.join(overlayHome, "config.toml"), "utf8");
    assert.match(overlayToml, /\[model\."grok-4\.7"\]\ncontext_window = 500000/);

    cleanupPaths(invOverlay.cleanupPaths);
    assert.equal(fs.existsSync(overlayHome), false);
    // Original files in real GROK_HOME must stay completely untouched!
    assert.equal(fs.existsSync(path.join(fakeGrokHome, "auth.json")), true);
    assert.equal(
      fs.readFileSync(path.join(fakeGrokHome, "config.toml"), "utf8"),
      '[models]\ndefault = "grok-4.7"\ndefault_reasoning_effort = "xhigh"\n'
    );

    // 3. Coalesced streaming thought events in grok output parser
    const thoughtParser = grokBackend.createOutputParser();
    thoughtParser.feedLine(JSON.stringify({ type: "thought", data: "Step 1. " }));
    thoughtParser.feedLine(JSON.stringify({ type: "thought", data: "Step 2." }));
    thoughtParser.feedLine(JSON.stringify({ type: "text", data: "Done" }));
    const thoughtParsed = thoughtParser.finalize({ exitCode: 0 });
    assert.equal(thoughtParsed.reasoning, "Step 1. Step 2.");
    assert.equal(thoughtParsed.events.filter((e) => e.type === "thought").length, 1);
    assert.match(thoughtParsed.events[0].summary, /Step 1\. Step 2\./);

    // 4. Custom env GROK_HOME config.toml default model is honored without req.model
    const customGrokHome = fs.mkdtempSync(path.join(os.tmpdir(), "ac-grokhome-custom-"));
    try {
      fs.writeFileSync(
        path.join(customGrokHome, "config.toml"),
        '[models]\ndefault = "grok-custom-test"\n',
        "utf8"
      );
      const invCustomOverlay = await grokBackend.buildInvocation(
        {
          cwd,
          prompt: "Resolve custom GROK_HOME model",
          context_window: "500k",
          env: { GROK_HOME: customGrokHome },
        },
        { config }
      );
      const customOverlayToml = fs.readFileSync(
        path.join(invCustomOverlay.env.GROK_HOME, "config.toml"),
        "utf8"
      );
      assert.match(customOverlayToml, /\[model\."grok-custom-test"\]\ncontext_window = 500000/);
      cleanupPaths(invCustomOverlay.cleanupPaths);
    } finally {
      cleanupPaths([customGrokHome]);
    }

    cleanupPaths([fakeGrokHome]);

    // 5. Grok streaming parser: tool_call detail, skip noisy updates/usage, separate text turns,
    // filter foreground subagent duplicate text, recover transient error, and catch stderr permission aborts
    const richParser = grokBackend.createOutputParser();
    richParser.feedLine(JSON.stringify({ type: "error", message: "Transient error before retry" }));
    richParser.feedLine(JSON.stringify({ type: "text", data: "Check" }));
    richParser.feedLine(JSON.stringify({ type: "text", data: "ing" }));
    richParser.feedLine(
      JSON.stringify({
        type: "tool_call",
        toolCallId: "tc_1",
        toolName: "read_file",
        rawInput: { target_file: "/repo/package.json" },
      })
    );
    richParser.feedLine(
      JSON.stringify({ type: "tool_call_update", toolCallId: "tc_1", status: "completed" })
    );
    richParser.feedLine(
      JSON.stringify({
        type: "tool_call",
        toolCallId: "tc_sub_1",
        toolName: "spawn_subagent",
        rawInput: { description: "inspect child" },
      })
    );
    richParser.feedLine(JSON.stringify({ type: "text", data: "subagent noisy tokens" }));
    richParser.feedLine(
      JSON.stringify({
        type: "tool_call_update",
        toolCallId: "tc_sub_1",
        status: "completed",
        rawOutput: { type: "SubagentCompleted", output: "done" },
      })
    );
    richParser.feedLine(JSON.stringify({ type: "usage", usage: { input_tokens: 100 } }));
    richParser.feedLine(JSON.stringify({ type: "text", data: "Final verdict." }));
    richParser.feedLine(
      JSON.stringify({
        type: "end",
        stopReason: "end_turn",
        sessionId: "g_rich",
        total_cost_usd: 0.012,
        num_turns: 2,
        usage: { input_tokens: 120, output_tokens: 40 },
      })
    );
    const richRes = richParser.finalize({ exitCode: 0 });
    assert.equal(richRes.text, "Checking\n\nFinal verdict.");
    assert.equal(richRes.error, null);
    assert.equal(richRes.usage.cost, 0.012);
    assert.equal(richRes.usage.num_turns, 2);
    assert.equal(richRes.events.some((e) => e.type === "usage"), false);
    assert.equal(richRes.events.some((e) => e.type === "tool_call_update"), false);
    assert.equal(
      richRes.events.some((e) => e.type === "tool_call" && e.summary === "read_file: /repo/package.json"),
      true
    );

    const permParser = grokBackend.createOutputParser();
    permParser.feedLine(JSON.stringify({ type: "text", data: "Starting..." }));
    permParser.feedLine(JSON.stringify({ type: "end", stopReason: "end_turn", sessionId: "g_perm" }));
    const permRes = permParser.finalize({
      exitCode: 0,
      stderr: "permission required: Measure was not run, as a headless run cannot ask for approval\n",
    });
    assert.equal(permRes.stopReason, "PermissionRequired");
    assert.match(permRes.error, /permission required/i);
  } finally {
    cleanupPaths([fake.dir, cwd]);
  }
});
