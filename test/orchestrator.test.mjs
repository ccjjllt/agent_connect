import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createTempFile } from "../src/backends/base.mjs";
import { createRegistry } from "../src/backends/registry.mjs";
import { DEFAULT_CONFIG } from "../src/config.mjs";
import { createAgentStore } from "../src/core/store.mjs";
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

test("end-to-end subagent lifecycle, fanout, and code_review", async () => {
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
    assert.ok(run1.artifact_path);
    assert.equal(fs.existsSync(run1.artifact_path), true);
    assert.match(fs.readFileSync(run1.artifact_path, "utf8"), /turn=1/);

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

    // 4. Multi-reviewer code_review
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
    const ownerPid = Number(process.env.AGENT_CONNECT_OWNER_PID || process.ppid) || process.pid;
    assert.ok(fs.existsSync(path.join(tmpDir, "live", `${ownerPid}.json`)));
    // Even if buildInvocation finished after cancellation, it must never have spawned a child
    await new Promise((r) => setTimeout(r, 100));
    assert.equal(slowBuildSpawned, true);
    assert.equal(ctx2.store.get(slowSpawn.agent_id).child_pid, null);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("runner guards concurrent same-session resume, zero-exit parsed errors, and multi-process store merge", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-guards-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  const scriptPath = writeFakeAgentScript(tmpDir);
  const zeroExitErrScript = path.join(tmpDir, "zero-exit-err.mjs");
  fs.writeFileSync(
    zeroExitErrScript,
    'console.log(JSON.stringify({ type: "error", message: "API error 402" }));\nprocess.exit(0);\n',
    "utf8"
  );

  try {
    const baseMock = createMockBackend("codex", scriptPath, sessionStateDir);
    const errMock = {
      ...createMockBackend("opencode", zeroExitErrScript, sessionStateDir),
      createOutputParser() {
        let errorMsg = null;
        return {
          feedLine(line) {
            if (!line.trim()) return;
            const ev = JSON.parse(line);
            if (ev.type === "error") errorMsg = ev.message;
          },
          getLiveSessionId() {
            return null;
          },
          getLiveEvents() {
            return [];
          },
          finalize() {
            return {
              text: "",
              reasoning: "",
              sessionId: null,
              usage: null,
              stopReason: "Error",
              error: errorMsg,
              events: [],
            };
          },
        };
      },
    };

    const registry = createRegistry([baseMock, errMock]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });

    // 1. Concurrent sendToAgent against same session_id rejects the second caller
    const initial = await ctx.runner.runAgent({
      backend: "codex",
      cwd: repoDir,
      prompt: "Init session",
    });
    assert.equal(initial.status, "completed");

    const [p1, p2] = await Promise.allSettled([
      ctx.runner.sendToAgent({
        agent_id: initial.agent_id,
        prompt: "SLEEP_SLOW concurrent 1",
        wait: true,
      }),
      ctx.runner.sendToAgent({
        backend: "codex",
        session_id: initial.session_id,
        cwd: repoDir,
        prompt: "SLEEP_SLOW concurrent 2",
        wait: true,
      }),
    ]);
    const fulfilled = [p1, p2].filter((r) => r.status === "fulfilled");
    const rejected = [p1, p2].filter((r) => r.status === "rejected");
    assert.equal(fulfilled.length, 1);
    assert.equal(rejected.length, 1);
    assert.match(rejected[0].reason.message, /already has an active turn/);

    // 2. Zero exit code with parsed.error marks record as failed
    const zeroErr = await ctx.runner.runAgent({
      backend: "opencode",
      cwd: repoDir,
      prompt: "Trigger zero-exit error",
    });
    assert.equal(zeroErr.status, "failed");
    assert.equal(zeroErr.error, "API error 402");

    // 3. Two separate stores targeting the same storePath merge records without clobbering
    const sharedStorePath = path.join(tmpDir, "shared-agents.json");
    const storeA = createAgentStore({ storePath: sharedStorePath });
    const storeB = createAgentStore({ storePath: sharedStorePath });
    const recA = storeA.createRecord({ backend: "codex", prompt: "Record A" });
    const recB = storeB.createRecord({ backend: "opencode", prompt: "Record B" });
    storeA.update(recA.agent_id, { status: "completed", output_text: "done A" });
    storeB.update(recB.agent_id, { status: "completed", output_text: "done B" });

    const persisted = JSON.parse(fs.readFileSync(sharedStorePath, "utf8"));
    const ids = persisted.agents.map((a) => a.agent_id);
    assert.ok(ids.includes(recA.agent_id));
    assert.ok(ids.includes(recB.agent_id));
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("code_review captures staged, unstaged, and untracked files and disables nativeReview when instructions or focus are given", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-crev-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  try {
    await execFileQuick("git", ["init"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.email", "test@example.com"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.name", "Test"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "tracked.js"), "export const a = 1;\n", "utf8");
    await execFileQuick("git", ["add", "tracked.js"], { cwd: repoDir });
    await execFileQuick("git", ["commit", "-m", "init"], { cwd: repoDir });

    // Create staged, unstaged, and untracked changes
    fs.writeFileSync(path.join(repoDir, "staged.js"), "export const stagedSecret = 'ok';\n", "utf8");
    await execFileQuick("git", ["add", "staged.js"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "tracked.js"), "export const a = 2;\n", "utf8");
    fs.writeFileSync(path.join(repoDir, "untracked.js"), "export const fresh = 3;\n", "utf8");

    const scriptPath = writeFakeAgentScript(tmpDir);
    const baseMock = createMockBackend("codex", scriptPath, sessionStateDir);
    const seenReqs = [];
    const spyingCodexMock = {
      ...baseMock,
      async buildInvocation(req, ctx) {
        seenReqs.push({
          mode: req.mode,
          nativeReview: Boolean(req.nativeReview),
          prompt: req.prompt,
        });
        return baseMock.buildInvocation(req, ctx);
      },
    };

    const registry = createRegistry([spyingCodexMock]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });

    const rev = await ctx.orchestrator.codeReview({
      cwd: repoDir,
      scope: "uncommitted",
      backend: "codex",
      instructions: "Check security",
    });

    assert.equal(rev.reviews.length, 1);
    assert.equal(rev.reviews[0].status, "completed");
    assert.equal(seenReqs.length, 1);
    assert.equal(seenReqs[0].mode, "exec");
    assert.equal(seenReqs[0].nativeReview, false);
    assert.match(seenReqs[0].prompt, /Check security/);
    assert.match(seenReqs[0].prompt, /stagedSecret/);
    assert.match(seenReqs[0].prompt, /export const a = 2;/);
    assert.match(seenReqs[0].prompt, /untracked\.js/);
    assert.match(seenReqs[0].prompt, /export const fresh = 3;/);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("store scopes active counts, handles AbortSignal + duplicate IDs in waitForMany, and runner updates host_pid + agent_profile on resume", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-store-resume-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  const scriptPath = writeFakeAgentScript(tmpDir);
  const foreignAlivePid = process.ppid > 1 ? process.ppid : process.pid + 100000;

  // Seed disk store with one foreign-host running agent and one historical completed agent
  fs.writeFileSync(
    storePath,
    JSON.stringify({
      version: 1,
      agents: [
        {
          agent_id: "ag_foreign_run",
          name: "foreign-run",
          backend: "codex",
          model: "codex-default",
          cwd: repoDir,
          status: "running",
          host_pid: foreignAlivePid,
          created_at: new Date().toISOString(),
          turns: [],
        },
        {
          agent_id: "ag_hist_done",
          name: "hist-done",
          backend: "opencode",
          model: "opencode-default",
          agent_profile: "build",
          session_id: "sess_opencode_hist",
          cwd: repoDir,
          status: "completed",
          host_pid: foreignAlivePid,
          created_at: new Date().toISOString(),
          finished_at: new Date().toISOString(),
          turns: [],
        },
      ],
    })
  );

  try {
    const baseOpencode = createMockBackend("opencode", scriptPath, sessionStateDir);
    const seenResumes = [];
    const spyingOpencode = {
      ...baseOpencode,
      async buildInvocation(req, ctx) {
        seenResumes.push({
          session_id: req.session_id,
          agent_profile: req.agent_profile,
        });
        return baseOpencode.buildInvocation(req, ctx);
      },
    };

    const registry = createRegistry([
      createMockBackend("codex", scriptPath, sessionStateDir),
      spyingOpencode,
    ]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });

    // 1. Foreign running record does not inflate own-process runningCount
    assert.equal(ctx.store.runningCount, 0);

    // 2. waitForMany(mode="any") deduplicates IDs and aborts cleanly via AbortSignal
    const slowSpawn = await ctx.runner.spawnAgent({
      backend: "codex",
      cwd: repoDir,
      prompt: "SLEEP_SLOW abort waitForMany",
    });
    assert.equal(ctx.store.runningCount, 1);

    const ac = new AbortController();
    setTimeout(() => ac.abort("stop wait"), 30);
    const abortWait = await ctx.store.waitForMany(
      [slowSpawn.agent_id, slowSpawn.agent_id],
      { mode: "any", timeout_ms: 10000, signal: ac.signal }
    );
    assert.equal(abortWait.timed_out, false);
    assert.equal(abortWait.completed.length, 0);
    assert.equal(abortWait.pending.length, 1);
    await ctx.store.waitForOne(slowSpawn.agent_id, 5000);
    assert.equal(ctx.store.runningCount, 0);

    // 3. Resuming historical foreign-PID agent updates host_pid to process.pid and applies agent_profile
    const resumed = await ctx.runner.sendToAgent({
      agent_id: "ag_hist_done",
      agent_profile: "plan",
      prompt: "Continue with plan profile",
    });
    assert.equal(resumed.status, "completed");
    assert.equal(ctx.store.get("ag_hist_done").host_pid, process.pid);
    assert.equal(resumed.agent_profile, "plan");
    assert.equal(seenResumes[0].agent_profile, "plan");

    // 4. Multi-process store merge must not let stale terminal turn-1 overwrite newer disk turn-2
    const mergeStorePath = path.join(tmpDir, "merge-turns.json");
    const store1 = createAgentStore({ storePath: mergeStorePath });
    const store2 = createAgentStore({ storePath: mergeStorePath });
    const r1 = store1.createRecord({ backend: "codex", prompt: "t1" });
    store1.update(r1.agent_id, {
      status: "completed",
      output_text: "turn 1 out",
      turns: [{ turn: 1, prompt: "t1", response: "r1", status: "completed", timestamp: "2026-01-01T00:00:01.000Z" }],
      finished_at: "2026-01-01T00:00:01.000Z",
    });
    // Simulate a second bridge process resuming and completing turn 2
    const diskSeed = JSON.parse(fs.readFileSync(mergeStorePath, "utf8"));
    const updatedDiskAgent = {
      ...diskSeed.agents[0],
      host_pid: process.pid + 50000,
      status: "completed",
      output_text: "turn 2 out",
      turns: [
        ...diskSeed.agents[0].turns,
        { turn: 2, prompt: "t2", response: "r2", status: "completed", timestamp: "2026-01-01T00:00:02.000Z" },
      ],
      finished_at: "2026-01-01T00:00:02.000Z",
    };
    fs.writeFileSync(mergeStorePath, JSON.stringify({ version: 1, agents: [updatedDiskAgent] }));
    store2.createRecord({ backend: "codex", prompt: "unrelated" }); // triggers store2 persist
    store1.saveNow(); // store1 still has stale turn-1 in memory with own host_pid!
    const afterMerge = JSON.parse(fs.readFileSync(mergeStorePath, "utf8"));
    const mergedRec = afterMerge.agents.find((a) => a.agent_id === r1.agent_id);
    assert.equal(mergedRec.turns.length, 2);
    assert.equal(mergedRec.output_text, "turn 2 out");
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("orchestrator fanout inheritance/fail_fast/abort, codeReview errors/large untracked, runner signals & get_agent artifact", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-edge-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  try {
    await execFileQuick("git", ["init"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.email", "test@example.com"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.name", "Test"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "main.txt"), "v1\n", "utf8");
    await execFileQuick("git", ["add", "main.txt"], { cwd: repoDir });
    await execFileQuick("git", ["commit", "-m", "init"], { cwd: repoDir });

    const scriptPath = writeFakeAgentScript(tmpDir);
    const sigScript = path.join(tmpDir, "sig-kill.mjs");
    fs.writeFileSync(sigScript, 'process.kill(process.pid, "SIGKILL");\n', "utf8");

    const baseCodex = createMockBackend("codex", scriptPath, sessionStateDir);
    const throwingFirstBackend = {
      ...createMockBackend("opencode", scriptPath, sessionStateDir),
      async buildInvocation(req, ctx) {
        if (req.prompt.includes("THROW_BUILD")) {
          throw new Error("Simulated buildInvocation crash");
        }
        return baseCodex.buildInvocation(req, ctx);
      },
    };
    const sigBackend = {
      ...createMockBackend("grok", scriptPath, sessionStateDir),
      async buildInvocation(req) {
        return {
          bin: process.execPath,
          args: [sigScript],
          stdinText: null,
          cwd: req.cwd,
          env: process.env,
          cleanupPaths: [],
          outputFilePath: null,
          parserMode: "jsonl",
        };
      },
    };

    const registry = createRegistry([baseCodex, throwingFirstBackend, sigBackend]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });
    const dispatch = createToolDispatcher(ctx);

    // 1. fanoutAgents preserves inherited cwd/name when task has explicit undefined/empty fields
    const inheritRes = await ctx.orchestrator.fanoutAgents({
      cwd: repoDir,
      permission_mode: "read_only",
      context_window: "500k",
      tasks: [{ backend: "codex", name: "", cwd: undefined, prompt: "Check inheritance" }],
    });
    assert.equal(inheritRes.succeeded, 1);
    assert.equal(inheritRes.results[0].name, "fanout-1");
    assert.equal(inheritRes.results[0].cwd, repoDir);
    assert.equal(inheritRes.results[0].permission_mode, "read_only");
    assert.equal(inheritRes.results[0].context_window, 500000);

    // 2. fail_fast cancels peer even when task #1 crashes inside buildInvocation before return
    const ffRes = await ctx.orchestrator.fanoutAgents({
      cwd: repoDir,
      fail_fast: true,
      concurrency: 2,
      tasks: [
        { backend: "opencode", name: "crash-1", prompt: "THROW_BUILD" },
        { backend: "codex", name: "slow-2", prompt: "SLEEP_SLOW peer" },
      ],
    });
    assert.equal(ffRes.results[0].status, "failed");
    assert.equal(ffRes.results[1].status, "cancelled");

    // 3. signal cancellation on sync fanoutAgents cancels spawned tasks
    const abortCtrl = new AbortController();
    setTimeout(() => abortCtrl.abort("caller aborted fanout"), 30);
    const sigFanout = await ctx.orchestrator.fanoutAgents({
      cwd: repoDir,
      signal: abortCtrl.signal,
      tasks: [{ backend: "codex", name: "abort-me", prompt: "SLEEP_SLOW keep running" }],
    });
    const abortedRec = await ctx.store.waitForOne(sigFanout.results[0].agent_id, 5000);
    assert.equal(abortedRec.status, "cancelled");

    // 4. Signal termination error message includes signal name when stderr is empty
    const sigRun = await ctx.runner.runAgent({
      backend: "grok",
      cwd: repoDir,
      prompt: "Killed by signal",
    });
    assert.equal(sigRun.status, "failed");
    assert.match(sigRun.error, /Process terminated by signal SIGKILL/);

    // 5. codeReview rejects invalid base_branch / commit_sha instead of silently succeeding
    await assert.rejects(
      () => ctx.orchestrator.codeReview({ cwd: repoDir, scope: "base", base_branch: "no-such-branch" }),
      /git diff failed/
    );
    await assert.rejects(
      () => ctx.orchestrator.codeReview({ cwd: repoDir, scope: "commit", commit_sha: "deadbeefdeadbeef" }),
      /git show failed/
    );

    // 6. codeReview previews large (>64KB) untracked text file prefix without omitting it
    fs.writeFileSync(path.join(repoDir, "big_untracked.py"), "# start of big file\n" + "x = 1\n".repeat(12000), "utf8");
    const bigSeenPrompts = [];
    const bigSpyRegistry = createRegistry([
      {
        ...baseCodex,
        async buildInvocation(req, c) {
          bigSeenPrompts.push(req.prompt);
          return baseCodex.buildInvocation(req, c);
        },
      },
    ]);
    const bigCtx = createBridgeContext({ cwd: repoDir, registry: bigSpyRegistry, storePath: path.join(tmpDir, "big.json") });
    await bigCtx.orchestrator.codeReview({ cwd: repoDir, scope: "uncommitted", native_review: false, backend: "codex" });
    assert.match(bigSeenPrompts[0], /big_untracked\.py.*showing prefix/);
    assert.match(bigSeenPrompts[0], /# start of big file/);

    // 7. get_agent reads untruncated artifact_path when disk output_text was truncated (or max_output_chars=0)
    const longRec = ctx.store.createRecord({ backend: "codex", cwd: repoDir, prompt: "big" });
    const fullText = "A".repeat(45000) + "_END_MARKER";
    const artPath = ctx.store.saveArtifact(longRec.agent_id, fullText);
    ctx.store.update(longRec.agent_id, {
      status: "completed",
      output_text: "A".repeat(40000),
      artifact_path: artPath,
      finished_at: new Date().toISOString(),
    });
    const fullGet = await dispatch("get_agent", { agent_id: longRec.agent_id, max_output_chars: 0 });
    assert.match(fullGet.output_text, /_END_MARKER$/);

    // 8. manage_agents rejects missing agent_id on cancel/remove/cleanup_worktree
    await assert.rejects(() => dispatch("manage_agents", { action: "cancel" }), /requires agent_id/);
    await assert.rejects(() => dispatch("manage_agents", { action: "remove" }), /requires agent_id/);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("unlimited default timeout, zero/overflow guards, wait_agents hints, resume reset, and bounded reasoning persistence", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-unlim-"));
  const repoDir = path.join(tmpDir, "repo");
  const sessionStateDir = path.join(tmpDir, "sessions");
  const storePath = path.join(tmpDir, "agents.json");
  fs.mkdirSync(repoDir, { recursive: true });

  const longOutScript = path.join(tmpDir, "long-out.mjs");
  fs.writeFileSync(
    longOutScript,
    `
const mode = process.argv[2];
if (mode === "long") {
  console.log(JSON.stringify({ type: "text", sessionId: "sess_long", data: "B".repeat(45000) + "_FULL_TAIL" }));
} else {
  console.log(JSON.stringify({ type: "text", sessionId: "sess_long", data: "ok" }));
}
`,
    "utf8"
  );

  try {
    // 1. Default config has unlimited execution timeout (0)
    assert.equal(DEFAULT_CONFIG.defaultTimeoutMs, 0);
    const defaultCtx = createBridgeContext({ cwd: repoDir, storePath: path.join(tmpDir, "def.json") });
    assert.equal(defaultCtx.config.defaultTimeoutMs, 0);

    const scriptPath = writeFakeAgentScript(tmpDir);
    const longBackend = {
      ...createMockBackend("opencode", longOutScript, sessionStateDir),
      async buildInvocation(req) {
        return {
          bin: process.execPath,
          args: [longOutScript, req.prompt.includes("LONG_OUT") ? "long" : "short"],
          stdinText: null,
          cwd: req.cwd,
          env: process.env,
          cleanupPaths: [],
          outputFilePath: null,
          parserMode: "jsonl",
        };
      },
    };
    const registry = createRegistry([
      createMockBackend("codex", scriptPath, sessionStateDir),
      longBackend,
      createMockBackend("grok", scriptPath, sessionStateDir),
    ]);
    const ctx = createBridgeContext({ cwd: repoDir, registry, storePath });
    const dispatch = createToolDispatcher(ctx);

    // 2. Explicit timeout_ms: 0 overrides a positive config.defaultTimeoutMs; explicit timeout_ms: 60 still times out
    const posCtx = createBridgeContext({ cwd: repoDir, registry, storePath: path.join(tmpDir, "pos.json") });
    posCtx.config.defaultTimeoutMs = 50;
    const overrideZero = await posCtx.runner.runAgent({
      backend: "codex",
      cwd: repoDir,
      prompt: "SLEEP_SLOW override zero",
      timeout_ms: 0,
      wait_timeout_ms: 5000,
    });
    assert.equal(overrideZero.status, "completed");
    assert.equal(overrideZero.output_text, "slow-done");

    const explicitCap = await ctx.runner.runAgent({
      backend: "codex",
      cwd: repoDir,
      prompt: "SLEEP_SLOW hard cap",
      timeout_ms: 60,
      wait_timeout_ms: 5000,
    });
    assert.equal(explicitCap.status, "timed_out");
    assert.match(explicitCap.error, /Agent timed out after 60ms/);

    // 3. Huge timeout_ms > 2^31-1 does not overflow to 1ms or kill agent
    let sawOverflowWarning = false;
    const onWarn = (w) => {
      if (w?.name === "TimeoutOverflowWarning") sawOverflowWarning = true;
    };
    process.on("warning", onWarn);
    try {
      const hugeRes = await ctx.runner.runAgent({
        backend: "codex",
        cwd: repoDir,
        prompt: "SLEEP_SLOW huge timeout",
        timeout_ms: 3_000_000_000,
        wait_timeout_ms: 5000,
      });
      assert.equal(hugeRes.status, "completed");
      assert.equal(hugeRes.output_text, "slow-done");
      assert.equal(sawOverflowWarning, false);
    } finally {
      process.off("warning", onWarn);
    }

    // 4. wait_agents with short wait slice returns clear non-interrupting status + hint and completes afterwards
    const bg = await ctx.runner.spawnAgent({
      backend: "grok",
      cwd: repoDir,
      prompt: "SLEEP_SLOW wait_agents check",
    });
    const waitSlice = await dispatch("wait_agents", {
      agent_ids: [bg.agent_id],
      wait_timeout_ms: 60,
    });
    assert.equal(waitSlice.timed_out, true);
    assert.equal(waitSlice.wait_timed_out, true);
    assert.equal(waitSlice.still_running, true);
    assert.deepEqual(waitSlice.pending_agent_ids, [bg.agent_id]);
    assert.match(waitSlice.hint, /NOT an agent timeout or failure/i);

    const waitDone = await dispatch("wait_agents", {
      agent_ids: [bg.agent_id],
      wait_timeout_ms: 5000,
    });
    assert.equal(waitDone.timed_out, false);
    assert.equal(waitDone.wait_timed_out, false);
    assert.equal(waitDone.still_running, false);
    assert.deepEqual(waitDone.pending_agent_ids, []);
    assert.equal(waitDone.completed[0].status, "completed");
    assert.equal(waitDone.completed[0].output_text, "slow-done");

    // 5. run_agent with max_output_chars: 0 returns full > 40k output without truncation
    const fullRun = await dispatch("run_agent", {
      backend: "opencode",
      cwd: repoDir,
      prompt: "LONG_OUT",
      max_output_chars: 0,
    });
    assert.equal(fullRun.status, "completed");
    assert.ok(fullRun.output_text.length > 45000);
    assert.match(fullRun.output_text, /_FULL_TAIL$/);

    // 6. sendToAgent resume resets stale Turn-1 fields while running and never leaks Turn-1 artifact on failed Turn 2
    const t1 = await ctx.runner.runAgent({
      backend: "codex",
      cwd: repoDir,
      prompt: "Turn 1 initial",
    });
    assert.equal(t1.status, "completed");
    assert.ok(t1.artifact_path);

    const t2Pending = await ctx.runner.sendToAgent({
      agent_id: t1.agent_id,
      prompt: "SLEEP_SLOW Turn 2 running",
      wait: false,
    });
    assert.equal(t2Pending.status, "running");
    const whileRunning = await dispatch("get_agent", { agent_id: t1.agent_id });
    assert.equal(whileRunning.output_text, "");
    assert.equal(whileRunning.artifact_path, null);
    assert.equal(whileRunning.duration_ms, null);
    assert.equal(whileRunning.exit_code, null);
    await ctx.store.waitForOne(t1.agent_id, 5000);

    const t3Fail = await ctx.runner.sendToAgent({
      agent_id: t1.agent_id,
      prompt: "FORCE_FAIL Turn 3",
    });
    assert.equal(t3Fail.status, "failed");
    assert.equal(t3Fail.artifact_path, null);
    const getFailed = await dispatch("get_agent", { agent_id: t1.agent_id, max_output_chars: 0 });
    assert.equal(getFailed.output_text, "");
    assert.equal(getFailed.artifact_path, null);

    // 7. persistToDisk bounds oversized reasoning_summary (> 8000 chars) on disk
    const bigReasonRec = ctx.store.createRecord({ backend: "codex", cwd: repoDir, prompt: "reason" });
    ctx.store.update(bigReasonRec.agent_id, {
      status: "completed",
      reasoning_summary: "R".repeat(12000),
      finished_at: new Date().toISOString(),
    });
    const persisted = JSON.parse(fs.readFileSync(storePath, "utf8"));
    const savedReasonRec = persisted.agents.find((a) => a.agent_id === bigReasonRec.agent_id);
    assert.ok(savedReasonRec.reasoning_summary.length <= 8000);
    assert.match(savedReasonRec.reasoning_summary, /truncated/);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
