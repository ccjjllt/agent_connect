import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createTempFile } from "../src/backends/base.mjs";
import { createRegistry } from "../src/backends/registry.mjs";
import { createBridgeContext } from "../src/index.mjs";
import { createToolDispatcher } from "../src/mcp/tools.mjs";
import { execFileQuick } from "../src/utils/exec.mjs";

function createMockBackend(id, scriptPath, sessionStoreDir) {
  return {
    id,
    displayName: `Mock ${id}`,
    capabilities: {
      modelSelection: true,
      reasoningEffort: true,
      sessionResume: true,
      sessionFork: true,
      nativeReview: false,
      structuredOutput: true,
      worktreeIsolation: true,
      imageInput: false,
      agentProfiles: true,
    },
    async detect() {
      return {
        id,
        displayName: `Mock ${id}`,
        installed: true,
        binPath: process.execPath,
        version: "1.0.0-mock",
        authenticated: true,
        authNote: "Mock authenticated",
        defaultModel: `${id}-default`,
        modelCount: 2,
        totalModelCount: 2,
        capabilities: this.capabilities,
      };
    },
    async listModels() {
      return {
        backend: id,
        default_model: `${id}-default`,
        models: [
          { id: `${id}-default`, name: `${id} Default`, provider: id, reasoning_efforts: ["low", "high"] },
          { id: `${id}-pro`, name: `${id} Pro`, provider: id, reasoning_efforts: ["medium", "xhigh"] },
        ],
      };
    },
    async buildInvocation(req) {
      const payload = {
        backend: id,
        model: req.model || `${id}-default`,
        reasoning_effort: req.reasoning_effort || null,
        role: req.role || null,
        permission_mode: req.permission_mode || "workspace_write",
        session_id: req.session_id || null,
        fork: Boolean(req.fork),
        prompt: req.prompt,
        cwd: req.cwd,
        stateDir: sessionStoreDir,
      };
      const pf = createTempFile(`mock-${id}`, "req.json", JSON.stringify(payload));
      return {
        bin: process.execPath,
        args: [scriptPath, pf.filePath],
        stdinText: null,
        cwd: req.cwd,
        env: process.env,
        cleanupPaths: [pf.dir],
        outputFilePath: null,
        parserMode: "jsonl",
      };
    },
    createOutputParser() {
      let sessionId = null;
      const chunks = [];
      const events = [];
      return {
        feedLine(line) {
          if (!line.trim()) return;
          const ev = JSON.parse(line);
          if (ev.sessionId) sessionId = ev.sessionId;
          if (ev.type === "text") chunks.push(ev.data);
          if (ev.type === "event") events.push({ type: ev.kind, summary: ev.summary });
        },
        getLiveSessionId() {
          return sessionId;
        },
        getLiveEvents() {
          return events;
        },
        finalize({ exitCode, stderr }) {
          return {
            text: chunks.join(""),
            reasoning: "",
            sessionId,
            usage: { total_tokens: 10 },
            stopReason: exitCode === 0 ? "EndTurn" : "Error",
            error: exitCode !== 0 ? stderr : null,
            events,
          };
        },
      };
    },
  };
}

function writeFakeAgentScript(dir) {
  const scriptPath = path.join(dir, "fake-agent.mjs");
  const code = `
import fs from "node:fs";
import path from "node:path";
import crypto from "node:crypto";

const req = JSON.parse(fs.readFileSync(process.argv[2], "utf8"));
const stateDir = req.stateDir;
fs.mkdirSync(stateDir, { recursive: true });

let sessionId = req.session_id;
let history = [];
if (sessionId && fs.existsSync(path.join(stateDir, sessionId + ".json"))) {
  history = JSON.parse(fs.readFileSync(path.join(stateDir, sessionId + ".json"), "utf8"));
}
if (!sessionId || req.fork) {
  sessionId = "sess_" + req.backend + "_" + crypto.randomBytes(3).toString("hex");
}

if (req.prompt.includes("SLEEP_SLOW")) {
  setTimeout(() => {
    console.log(JSON.stringify({ type: "text", sessionId, data: "slow-done" }));
    process.exit(0);
  }, 400);
} else if (req.prompt.includes("FORCE_FAIL")) {
  console.error("Simulated failure");
  process.exit(2);
} else {
  let reply = "";
  if (req.prompt.includes("Review the following work") || req.prompt.includes("The author revised")) {
    if (history.length === 0 && req.prompt.includes("Review the following work")) {
      reply = "VERDICT: CHANGES_REQUESTED\\nPlease add input validation.";
    } else {
      reply = "VERDICT: APPROVED\\nAll issues resolved.";
    }
  } else if (req.prompt.includes("Please address every concern")) {
    reply = "Revised solution with input validation. (turn " + (history.length + 1) + ")";
  } else {
    reply = "[" + req.backend + "/" + req.model + (req.role ? " role=" + req.role : "") + "] turn=" + (history.length + 1) + " | " + req.prompt.slice(0, 200);
  }
  history.push({ prompt: req.prompt, reply });
  fs.writeFileSync(path.join(stateDir, sessionId + ".json"), JSON.stringify(history));
  console.log(JSON.stringify({ type: "event", kind: "tool_use", summary: "mock_step", sessionId }));
  console.log(JSON.stringify({ type: "text", sessionId, data: reply }));
}
`;
  fs.writeFileSync(scriptPath, code, "utf8");
  return scriptPath;
}

test("end-to-end subagent lifecycle, fanout, collaborate (pipeline/review_loop/debate), and code_review", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-orch-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  try {
    await execFileQuick("git", ["init"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.email", "test@example.com"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.name", "Test"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "index.js"), "export const x = 1;\n", "utf8");
    await execFileQuick("git", ["add", "index.js"], { cwd: repoDir });
    await execFileQuick("git", ["commit", "-m", "init"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "index.js"), "export const x = 2;\n", "utf8");

    const scriptPath = writeFakeAgentScript(tmpDir);
    const registry = createRegistry([
      createMockBackend("codex", scriptPath, sessionStateDir),
      createMockBackend("opencode", scriptPath, sessionStateDir),
      createMockBackend("grok", scriptPath, sessionStateDir),
    ]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });

    // 1. Sync run_agent + send_to_agent (resume & fork + model switch)
    const run1 = await ctx.runner.runAgent({
      backend: "codex",
      model: "codex-default",
      cwd: repoDir,
      prompt: "Analyze index.js",
    });
    assert.equal(run1.status, "completed");
    assert.ok(run1.session_id.startsWith("sess_codex_"));
    assert.match(run1.output_text, /turn=1/);

    const cont = await ctx.runner.sendToAgent({
      agent_id: run1.agent_id,
      model: "codex-pro",
      prompt: "Follow up question",
    });
    assert.equal(cont.agent_id, run1.agent_id);
    assert.equal(cont.session_id, run1.session_id);
    assert.match(cont.output_text, /codex\/codex-pro.*turn=2/);

    const forked = await ctx.runner.sendToAgent({
      agent_id: run1.agent_id,
      fork: true,
      prompt: "Explore alternative",
    });
    assert.notEqual(forked.agent_id, run1.agent_id);
    assert.notEqual(forked.session_id, run1.session_id);
    assert.match(forked.output_text, /turn=3/);

    // 2. Async spawn_agent + wait_agents (any & all) + manage_agents cancel
    const s1 = await ctx.runner.spawnAgent({
      backend: "opencode",
      cwd: repoDir,
      prompt: "Fast task",
    });
    const s2 = await ctx.runner.spawnAgent({
      backend: "grok",
      cwd: repoDir,
      prompt: "SLEEP_SLOW task",
    });
    const waitAny = await ctx.store.waitForMany([s1.agent_id, s2.agent_id], {
      mode: "any",
      timeout_ms: 5000,
    });
    assert.equal(waitAny.completed.length >= 1, true);
    const waitAll = await ctx.store.waitForMany([s1.agent_id, s2.agent_id], {
      mode: "all",
      timeout_ms: 5000,
    });
    assert.equal(waitAll.completed.length, 2);
    assert.equal(waitAll.pending.length, 0);

    const sCancel = await ctx.runner.spawnAgent({
      backend: "grok",
      cwd: repoDir,
      prompt: "SLEEP_SLOW cancel me",
    });
    const cancelRes = ctx.runner.cancelAgent(sCancel.agent_id, "test cancel");
    assert.equal(cancelRes.cancelled, true);
    const cancelledRec = await ctx.store.waitForOne(sCancel.agent_id, 5000);
    assert.equal(cancelledRec.status, "cancelled");

    // 3. Fanout broadcast across all 3 CLIs
    const fanout = await ctx.orchestrator.fanoutAgents({
      prompt: "Compare approaches",
      cwd: repoDir,
      concurrency: 2,
      targets: [
        { backend: "codex", model: "codex-pro" },
        { backend: "opencode", model: "opencode-pro" },
        { backend: "grok", model: "grok-pro" },
      ],
    });
    assert.equal(fanout.total, 3);
    assert.equal(fanout.succeeded, 3);

    // 4. Pipeline collaboration
    const pipeline = await ctx.orchestrator.collaborate({
      mode: "pipeline",
      cwd: repoDir,
      input: "Design auth module",
      stages: [
        { name: "plan", backend: "grok", prompt: "Plan: {{input}}" },
        { name: "impl", backend: "codex", prompt: "Implement based on: {{stages.plan}}" },
      ],
    });
    assert.equal(pipeline.status, "completed");
    assert.equal(pipeline.stages.length, 2);
    assert.match(pipeline.final_output, /Implement based on:/);

    // 5. Review loop collaboration (Round 1 CHANGES_REQUESTED -> Round 2 APPROVED)
    const reviewLoop = await ctx.orchestrator.collaborate({
      mode: "review_loop",
      cwd: repoDir,
      task: "Write validator",
      max_rounds: 3,
      author: { backend: "codex", model: "codex-pro" },
      reviewer: { backend: "opencode", model: "opencode-pro" },
    });
    assert.equal(reviewLoop.approved, true);
    assert.equal(reviewLoop.rounds_completed, 2);
    assert.match(reviewLoop.final_output, /Revised solution/);

    // 6. Debate collaboration (2 rounds + synthesizer)
    const debate = await ctx.orchestrator.collaborate({
      mode: "debate",
      cwd: repoDir,
      topic: "Monorepo vs Polyrepo",
      rounds: 2,
      participants: [
        { name: "codex-panelist", backend: "codex", model: "codex-pro" },
        { name: "grok-panelist", backend: "grok", model: "grok-pro" },
      ],
      synthesizer: { backend: "opencode", model: "opencode-pro" },
    });
    assert.equal(debate.rounds_completed, 2);
    assert.ok(debate.synthesis);
    assert.match(debate.final_output, /Monorepo vs Polyrepo/);

    // 7. Multi-reviewer code_review
    const cr = await ctx.orchestrator.codeReview({
      cwd: repoDir,
      scope: "uncommitted",
      native_review: false,
      reviewers: [
        { backend: "codex", focus: "correctness" },
        { backend: "opencode", focus: "style" },
      ],
    });
    assert.equal(cr.reviews.length, 2);
    assert.match(cr.diff_stat, /index\.js/);

    // 8. wait_timeout_ms early return (still_running) + later collection
    const earlyRun = await ctx.runner.runAgent({
      backend: "grok",
      cwd: repoDir,
      prompt: "SLEEP_SLOW early return test",
      wait_timeout_ms: 80,
    });
    assert.equal(earlyRun.status, "running");
    assert.equal(earlyRun.still_running, true);
    assert.ok(typeof earlyRun.elapsed_ms === "number");
    const collected = await ctx.store.waitForOne(earlyRun.agent_id, 5000);
    assert.equal(collected.status, "completed");
    assert.equal(collected.output_text, "slow-done");

    // 9. fanout_agents async queued concurrency (concurrency: 1) + cancel_all
    const queuedBatch = await ctx.orchestrator.fanoutAgents({
      wait: false,
      concurrency: 1,
      cwd: repoDir,
      tasks: [
        { backend: "grok", name: "q1", prompt: "SLEEP_SLOW first" },
        { backend: "codex", name: "q2", prompt: "SLEEP_SLOW second" },
        { backend: "opencode", name: "q3", prompt: "SLEEP_SLOW third" },
      ],
    });
    assert.equal(queuedBatch.mode, "async");
    assert.equal(queuedBatch.launched_count, 3);
    assert.equal(ctx.store.get(queuedBatch.agent_ids[1]).status, "queued");
    assert.equal(ctx.store.get(queuedBatch.agent_ids[2]).status, "queued");

    const dispatch = createToolDispatcher(ctx);
    const compactList = await dispatch("manage_agents", { action: "list", limit: 20 });
    assert.ok(compactList.agents.length > 0);
    assert.equal("output_preview" in compactList.agents[0], true);
    assert.equal("output_text" in compactList.agents[0], false);

    const cancelAllRes = await dispatch("manage_agents", {
      action: "cancel_all",
      reason: "stop queued batch",
    });
    assert.equal(cancelAllRes.cancelled_count >= 2, true);
    await ctx.store.waitForMany(queuedBatch.agent_ids, { mode: "all", timeout_ms: 5000 });

    // 10. fanout_agents partial_timeout keeps fast result and reports pending_agent_ids
    const partialRes = await ctx.orchestrator.fanoutAgents({
      wait: true,
      wait_timeout_ms: 120,
      concurrency: 2,
      cwd: repoDir,
      tasks: [
        { backend: "codex", name: "fast", prompt: "Fast task" },
        { backend: "grok", name: "slow", prompt: "SLEEP_SLOW slow task" },
      ],
    });
    assert.equal(partialRes.partial_timeout, true);
    assert.equal(partialRes.completed_count, 1);
    assert.equal(partialRes.pending_count, 1);
    assert.equal(partialRes.pending_agent_ids.length, 1);
    await ctx.store.waitForMany(partialRes.pending_agent_ids, { mode: "all", timeout_ms: 5000 });

    // 11. spawnBatch rolls back cleanly if a later task fails validation
    const countBefore = ctx.store.totalCount;
    await assert.rejects(
      () =>
        ctx.orchestrator.fanoutAgents({
          wait: false,
          cwd: repoDir,
          tasks: [
            { backend: "codex", name: "valid-1", worktree: true, prompt: "ok" },
            { backend: "nonexistent-cli", name: "bad-2", prompt: "fail" },
          ],
        }),
      /Unknown backend/
    );
    assert.equal(ctx.store.totalCount, countBefore);

    // 12. Pre-spawn cancellation during async buildInvocation cancels cleanly before spawn()
    let slowBuildSpawned = false;
    const slowBuildBackend = {
      ...createMockBackend("slowbuild", scriptPath, sessionStateDir),
      id: "slowbuild",
      async buildInvocation(req) {
        await new Promise((r) => setTimeout(r, 80));
        slowBuildSpawned = true;
        return {
          bin: process.execPath,
          args: ["-e", "process.exit(0)"],
          stdinText: null,
          cwd: req.cwd,
          env: process.env,
          cleanupPaths: [],
          outputFilePath: null,
          parserMode: "jsonl",
        };
      },
    };
    const reg2 = createRegistry([slowBuildBackend]);
    const ctx2 = createBridgeContext({
      cwd: repoDir,
      registry: reg2,
      storePath: path.join(tmpDir, "agents2.json"),
    });
    const slowSpawn = await ctx2.runner.spawnAgent({
      backend: "slowbuild",
      cwd: repoDir,
      prompt: "Cancel before spawn",
    });
    const preCancel = ctx2.runner.cancelAgent(slowSpawn.agent_id, "cancelled pre-spawn");
    assert.equal(preCancel.cancelled, true);
    const doneSlow = await ctx2.store.waitForOne(slowSpawn.agent_id, 5000);
    assert.equal(doneSlow.status, "cancelled");
    assert.equal(doneSlow.child_pid, null);
    assert.ok(fs.existsSync(path.join(tmpDir, "live.json")));
    // Even if buildInvocation finished after cancellation, it must never have spawned a child
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(slowBuildSpawned, true);
    assert.equal(ctx2.store.get(slowSpawn.agent_id).child_pid, null);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
