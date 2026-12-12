import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { cleanupPaths } from "../src/backends/base.mjs";
import { codexBackend } from "../src/backends/codex.mjs";
import { grokBackend } from "../src/backends/grok.mjs";
import { opencodeBackend } from "../src/backends/opencode.mjs";
import { createRegistry } from "../src/backends/registry.mjs";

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
    assert.ok(invNew.args.includes("--skip-git-repo-check"));
    assert.ok(invNew.args.includes("-m"));
    assert.ok(invNew.args.includes("gpt-6.2-sol"));
    assert.ok(invNew.args.includes('model_reasoning_effort="high"'));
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
      },
      { config, isGitRepo: true }
    );
    assert.equal(invResume.args[0], "exec");
    assert.equal(invResume.args[1], "resume");
    assert.equal(invResume.args.includes("-C"), false);
    assert.equal(invResume.args.includes("-s"), false);
    assert.equal(invResume.args.includes("--skip-git-repo-check"), false);
    assert.ok(invResume.args.includes('sandbox_mode="workspace-write"'));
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
        prompt: "Check security",
      },
      { config, isGitRepo: true }
    );
    assert.equal(invReview.args[0], "review");
    assert.equal(invReview.args.includes("-m"), false);
    assert.equal(invReview.args.includes("-C"), false);
    assert.equal(invReview.args.includes("--json"), false);
    assert.ok(invReview.args.includes('model="gpt-6.2-sol"'));
    assert.ok(invReview.args.includes("--base"));
    assert.ok(invReview.args.includes("main"));
    assert.equal(invReview.parserMode, "plain");
    cleanupPaths(invReview.cleanupPaths);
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
    assert.ok(inv.args.includes("--permission-mode"));
    assert.ok(inv.args.includes("plan"));
    assert.ok(inv.args.includes("--disallowed-tools"));
    assert.ok(inv.args.includes("--json-schema"));
    assert.ok(inv.args.includes("--max-turns"));
    cleanupPaths(inv.cleanupPaths);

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
  } finally {
    cleanupPaths([fake.dir, cwd]);
  }
});
