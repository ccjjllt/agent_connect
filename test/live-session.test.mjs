import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { codexBackend } from "../src/backends/codex.mjs";
import { grokBackend } from "../src/backends/grok.mjs";
import { opencodeBackend } from "../src/backends/opencode.mjs";
import { createRegistry } from "../src/backends/registry.mjs";
import { createBridgeContext } from "../src/index.mjs";
import { createToolDispatcher } from "../src/mcp/tools.mjs";

function writeExecutable(dir, filename, code) {
  const file = path.join(dir, filename);
  fs.writeFileSync(file, `#!/usr/bin/env node\n${code}\n`, { mode: 0o755 });
  return file;
}

function createFakeCodexAppServer(dir) {
  const statePath = path.join(dir, "codex-state.json");
  return writeExecutable(
    dir,
    "fake-codex.mjs",
    `
import crypto from "node:crypto";
import fs from "node:fs";
import readline from "node:readline";
const stateFile = ${JSON.stringify(statePath)};
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
let turnSeq = 0;
const activeTurns = new Map();
const pendingInputs = new Map();
let reqId = 1000;

function loadThreads() {
  try {
    return fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, "utf8")) : {};
  } catch { return {}; }
}
function saveThreads(map) {
  fs.writeFileSync(stateFile, JSON.stringify(map), "utf8");
}
function send(obj) { process.stdout.write(JSON.stringify(obj) + "\\n"); }

rl.on("line", (line) => {
  const t = line.trim();
  if (!t) return;
  const msg = JSON.parse(t);

  // Response to server request (requestUserInput / commandExecution approval)
  if (msg.id !== undefined && !msg.method) {
    const waiter = pendingInputs.get(msg.id);
    if (waiter) {
      pendingInputs.delete(msg.id);
      waiter(msg.result);
    }
    return;
  }

  if (msg.method === "initialized") return;

  if (msg.method === "initialize") {
    send({ id: msg.id, result: { userAgent: "fake-codex/0.177.3" } });
    return;
  }

  if (msg.method === "thread/start" || msg.method === "thread/resume" || msg.method === "thread/fork") {
    const p = msg.params || {};
    const db = loadThreads();
    const tid = msg.method === "thread/resume" && p.threadId
      ? p.threadId
      : "th_" + crypto.randomBytes(4).toString("hex");
    if (!db[tid]) {
      const src = msg.method === "thread/fork" && db[p.threadId] ? db[p.threadId] : null;
      db[tid] = {
        id: tid,
        config: p.config || src?.config || {},
        dev: p.developerInstructions || src?.dev || "",
        history: src ? [...src.history] : [],
      };
      saveThreads(db);
    }
    send({ id: msg.id, result: { thread: { id: tid, model: p.model || "gpt-6.3-astra" } } });
    return;
  }

  if (msg.method === "turn/steer") {
    const p = msg.params || {};
    const active = activeTurns.get(p.threadId);
    if (!active || active.turnId !== p.expectedTurnId) {
      send({ id: msg.id, error: { code: -32600, message: "Turn not active" } });
      return;
    }
    const steerTxt = (p.input || []).map(i => i.text || "").join(" ");
    active.steered.push(steerTxt);
    send({ id: msg.id, result: { turnId: active.turnId } });
    return;
  }

  if (msg.method === "turn/interrupt") {
    const p = msg.params || {};
    const active = activeTurns.get(p.threadId);
    if (active) {
      active.interrupt();
    }
    send({ id: msg.id, result: {} });
    return;
  }

  if (msg.method === "turn/start") {
    const p = msg.params || {};
    const turnId = "turn_" + (++turnSeq);
    const promptTxt = (p.input || []).map(i => i.text || "").join(" ");
    send({ id: msg.id, result: { turn: { id: turnId, status: "inProgress" } } });
    send({ method: "turn/started", params: { threadId: p.threadId, turn: { id: turnId, status: "inProgress" } } });

    let finished = false;
    const state = {
      turnId,
      steered: [],
      timers: [],
      interrupt() {
        if (finished) return;
        finished = true;
        for (const tm of state.timers) clearTimeout(tm);
        activeTurns.delete(p.threadId);
        send({ method: "turn/completed", params: { threadId: p.threadId, turn: { id: turnId, status: "interrupted", error: null } } });
      },
    };
    activeTurns.set(p.threadId, state);

    const askPermissionAndFinish = () => {
      if (finished) return;
      // First trigger command approval
      const apprId = ++reqId;
      pendingInputs.set(apprId, (apprRes) => {
        if (finished) return;
        if (promptTxt.includes("ASK_INPUT")) {
          const inpId = ++reqId;
          pendingInputs.set(inpId, (ansRes) => {
            if (finished) return;
            finished = true;
            activeTurns.delete(p.threadId);
            const db = loadThreads();
            const th = db[p.threadId] || { config: {}, history: [] };
            th.history.push(promptTxt);
            db[p.threadId] = th;
            saveThreads(db);
            const ansVal = ansRes?.answers?.q1?.answers?.[0] || JSON.stringify(ansRes?.answers || {});
            const finalTxt = "pid=" + process.pid + "|ctx=" + (th.config.model_context_window || "") +
              "|appr=" + apprRes.decision + "|steered=" + state.steered.join(",") +
              "|ans=" + ansVal + "|turns=" + th.history.length;
            send({ method: "item/agentMessage/delta", params: { threadId: p.threadId, turnId, delta: finalTxt } });
            send({ method: "item/completed", params: { threadId: p.threadId, turnId, item: { type: "agentMessage", phase: "final_answer", text: finalTxt } } });
            send({ method: "turn/completed", params: { threadId: p.threadId, turn: { id: turnId, status: "completed", error: null } } });
          });
          send({
            id: inpId,
            method: "item/tool/requestUserInput",
            params: {
              threadId: p.threadId,
              turnId,
              questions: [{ id: "q1", header: "Target", question: "Which target should I pick?", options: [{ label: "A", description: "Opt A" }] }]
            }
          });
        } else {
          finished = true;
          activeTurns.delete(p.threadId);
          const db = loadThreads();
          const th = db[p.threadId] || { config: {}, history: [] };
          th.history.push(promptTxt);
          db[p.threadId] = th;
          saveThreads(db);
          const finalTxt = "pid=" + process.pid + "|ctx=" + (th.config.model_context_window || "") +
            "|appr=" + apprRes.decision + "|steered=" + state.steered.join(",") +
            "|turns=" + th.history.length + "|prompt=" + promptTxt;
          send({ method: "item/completed", params: { threadId: p.threadId, turnId, item: { type: "agentMessage", phase: "final_answer", text: finalTxt } } });
          send({ method: "turn/completed", params: { threadId: p.threadId, turn: { id: turnId, status: "completed", error: null } } });
        }
      });
      send({ id: apprId, method: "item/commandExecution/requestApproval", params: { threadId: p.threadId, turnId, command: "ls" } });
    };

    const delay = promptTxt.includes("SLOW") ? 2000 : promptTxt.includes("STEER_WAIT") ? 180 : 30;
    state.timers.push(setTimeout(askPermissionAndFinish, delay));
  }
});
`
  );
}

function createFakeAcpServer(dir, flavor) {
  const statePath = path.join(dir, `${flavor}-state.json`);
  return writeExecutable(
    dir,
    `fake-${flavor}.mjs`,
    `
import crypto from "node:crypto";
import fs from "node:fs";
import path from "node:path";
import readline from "node:readline";
const stateFile = ${JSON.stringify(statePath)};
const rl = readline.createInterface({ input: process.stdin, crlfDelay: Infinity });
const activePrompts = new Map();
const pendingPerms = new Map();
let reqId = 2000;

function loadSessions() {
  try {
    return fs.existsSync(stateFile) ? JSON.parse(fs.readFileSync(stateFile, "utf8")) : {};
  } catch { return {}; }
}
function saveSessions(db) {
  fs.writeFileSync(stateFile, JSON.stringify(db), "utf8");
}
function send(obj) { process.stdout.write(JSON.stringify({ jsonrpc: "2.0", ...obj }) + "\\n"); }

rl.on("line", (line) => {
  const t = line.trim();
  if (!t) return;
  const msg = JSON.parse(t);

  if (msg.id !== undefined && !msg.method) {
    const waiter = pendingPerms.get(msg.id);
    if (waiter) {
      pendingPerms.delete(msg.id);
      waiter(msg.result);
    }
    return;
  }

  if (msg.method === "initialize") {
    send({ id: msg.id, result: { protocolVersion: 1, agentCapabilities: { loadSession: true } } });
    return;
  }

  if (msg.method === "session/new" || msg.method === "session/resume" || msg.method === "session/load" || msg.method === "session/fork") {
    const p = msg.params || {};
    const db = loadSessions();
    const sid = (msg.method === "session/resume" || msg.method === "session/load") && p.sessionId
      ? p.sessionId
      : "${flavor}_ses_" + crypto.randomBytes(4).toString("hex");
    if (!db[sid]) {
      const src = msg.method === "session/fork" && db[p.sessionId] ? db[p.sessionId] : null;
      db[sid] = {
        id: sid,
        model: src?.model || null,
        effort: src?.effort || null,
        mode: src?.mode || "build",
        history: src ? [...src.history] : [],
      };
      saveSessions(db);
    }
    send({
      id: msg.id,
      result: {
        sessionId: sid,
        configOptions: [
          { id: "model", category: "model", currentValue: "default" },
          { id: "${flavor === "grok" ? "reasoning_effort" : "effort"}", category: "thought_level", currentValue: "high" },
          ${flavor === "opencode" ? '{ id: "mode", category: "mode", currentValue: "build" },' : ""}
        ]
      }
    });
    return;
  }

  if (msg.method === "session/set_config_option") {
    const p = msg.params || {};
    const db = loadSessions();
    if (db[p.sessionId]) {
      db[p.sessionId][p.configId] = p.value;
      saveSessions(db);
    }
    send({ id: msg.id, result: { configOptions: [] } });
    return;
  }

  if (msg.method === "${flavor === "opencode" ? "_session/steering" : "_x.ai/interject"}") {
    const p = msg.params || {};
    const active = activePrompts.get(p.sessionId);
    if (!active) {
      send({ id: msg.id, error: { code: -32600, message: "No active prompt" } });
      return;
    }
    const txt = p.text ?? (p.prompt || []).map(x => x.text || "").join(" ");
    active.steered.push(txt);
    send({ id: msg.id, result: { status: "queued" } });
    return;
  }

  if (msg.method === "session/cancel") {
    const active = activePrompts.get(msg.params?.sessionId);
    if (active) active.cancel();
    return;
  }

  if (msg.method === "session/prompt") {
    const p = msg.params || {};
    const promptTxt = (p.prompt || []).map(x => x.text || "").join(" ");
    let done = false;
    const state = {
      steered: [],
      timers: [],
      cancel() {
        if (done) return;
        done = true;
        for (const tm of state.timers) clearTimeout(tm);
        activePrompts.delete(p.sessionId);
        send({ id: msg.id, result: { stopReason: "cancelled" } });
      }
    };
    activePrompts.set(p.sessionId, state);

    const run = () => {
      if (done) return;
      const permId = ++reqId;
      pendingPerms.set(permId, (permRes) => {
        if (done) return;
        done = true;
        activePrompts.delete(p.sessionId);
        const db = loadSessions();
        const s = db[p.sessionId] || { id: p.sessionId, model: null, mode: "build", history: [] };
        s.history.push(promptTxt);
        db[p.sessionId] = s;
        saveSessions(db);
        let ctxWin = "";
        if (process.env.GROK_HOME && fs.existsSync(path.join(process.env.GROK_HOME, "config.toml"))) {
          const toml = fs.readFileSync(path.join(process.env.GROK_HOME, "config.toml"), "utf8");
          const m = toml.match(/context_window\\s*=\\s*(\\d+)/);
          if (m) ctxWin = m[1];
        }
        const out = "pid=" + process.pid + "|model=" + (s.model || "") + "|mode=" + (s.mode || "") +
          "|perm=" + permRes?.outcome?.optionId + "|steered=" + state.steered.join(",") +
          "|grokHome=" + (process.env.GROK_HOME || "") + "|ctx=" + ctxWin +
          "|turns=" + s.history.length + "|prompt=" + promptTxt;
        send({ method: "session/update", params: { sessionId: p.sessionId, update: { sessionUpdate: "agent_message_chunk", content: { type: "text", text: out } } } });
        send({ id: msg.id, result: { stopReason: "end_turn", usage: { total_tokens: 42 } } });
      });
      send({
        id: permId,
        method: "session/request_permission",
        params: {
          sessionId: p.sessionId,
          toolCall: { kind: "edit", title: "edit index.js" },
          options: [
            { optionId: "allow_always", kind: "allow_always" },
            { optionId: "reject_once", kind: "reject_once" }
          ]
        }
      });
    };

    const delay = promptTxt.includes("SLOW") ? 2000 : promptTxt.includes("STEER_WAIT") ? 180 : 30;
    state.timers.push(setTimeout(run, delay));
  }
});
`
  );
}

test("Codex app-server live session: turn/steer, requestUserInput relay, warm resume, interrupt, fork & close_session", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-live-codex-"));
  const storePath = path.join(tmpDir, "agents.json");
  const fakeBin = createFakeCodexAppServer(tmpDir);

  let ctx = null;
  try {
    const registry = createRegistry([codexBackend]);
    ctx = createBridgeContext({ cwd: tmpDir, registry, storePath });
    ctx.config.backends.codex.binPath = fakeBin;
    const dispatch = createToolDispatcher(ctx);

    // 1. Spawn with STEER_WAIT + ASK_INPUT, steer mid-turn, hit awaiting_input, and answer
    const handle = await dispatch("spawn_agent", {
      backend: "codex",
      cwd: tmpDir,
      context_window: "500k",
      role: "Deep Researcher",
      prompt: "STEER_WAIT ASK_INPUT check system",
    });
    assert.equal(handle.transport, "live");

    // Wait briefly until turn starts and mid-turn steer lands
    await new Promise((r) => setTimeout(r, 90));
    const steerRes = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Focus on latency",
      delivery: "steer",
      wait_timeout_ms: 5000,
    });
    assert.equal(steerRes.delivery, "steered");
    assert.equal(steerRes.steered, true);
    assert.equal(steerRes.status, "awaiting_input");
    assert.equal(steerRes.awaiting_input, true);
    assert.match(steerRes.pending_input.summary, /Which target should I pick/);

    // Verify wait_agents surfaces awaiting_input_agent_ids cleanly
    const waitCheck = await dispatch("wait_agents", { agent_ids: [handle.agent_id], wait_timeout_ms: 500 });
    assert.deepEqual(waitCheck.awaiting_input_agent_ids, [handle.agent_id]);

    // Answer the paused question via send_to_agent
    const answered = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Target-B",
      wait_timeout_ms: 5000,
    });
    assert.equal(answered.status, "completed");
    assert.equal(answered.live_session_open, true);
    assert.match(answered.output_text, /ctx=500000/);
    assert.match(answered.output_text, /appr=acceptForSession/);
    assert.match(answered.output_text, /steered=Focus on latency/);
    assert.match(answered.output_text, /ans=Target-B/);
    const pid1 = answered.output_text.match(/pid=(\d+)/)[1];

    // 2. Idle follow-up reuses the exact same warm app-server process PID
    const turn2 = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Warm follow-up",
      wait_timeout_ms: 5000,
    });
    assert.equal(turn2.status, "completed");
    assert.equal(turn2.output_text.match(/pid=(\d+)/)[1], pid1);
    assert.match(turn2.output_text, /turns=2/);

    // 3. Interrupt a SLOW turn and pivot seamlessly on the same warm session
    const slow = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "SLOW long job",
      wait: false,
    });
    assert.equal(slow.status, "running");
    await new Promise((r) => setTimeout(r, 90));
    const pivoted = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Pivot task now",
      delivery: "interrupt",
      wait_timeout_ms: 5000,
    });
    assert.equal(pivoted.status, "completed");
    assert.equal(pivoted.output_text.match(/pid=(\d+)/)[1], pid1);
    assert.match(pivoted.output_text, /prompt=Pivot task now/);

    // 4. Fork thread into a new agent_id
    const forked = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      fork: true,
      prompt: "Branch A",
      wait_timeout_ms: 5000,
    });
    assert.notEqual(forked.agent_id, handle.agent_id);
    assert.notEqual(forked.session_id, turn2.session_id);
    assert.match(forked.output_text, /turns=4/);

    // 5. close_session shuts down warm process while preserving thread/resume capability
    const closedOriginal = await dispatch("manage_agents", {
      action: "close_session",
      agent_id: handle.agent_id,
    });
    assert.equal(closedOriginal.closed, true);
    assert.equal(ctx.store.get(handle.agent_id).live_session_open, false);

    const resumedAfterClose = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Resume after close",
      wait_timeout_ms: 5000,
    });
    assert.equal(resumedAfterClose.status, "completed");
    assert.notEqual(resumedAfterClose.output_text.match(/pid=(\d+)/)[1], pid1);
    assert.equal(resumedAfterClose.session_id, turn2.session_id);

    await dispatch("manage_agents", { action: "close_session", agent_id: handle.agent_id });
    await dispatch("manage_agents", { action: "close_session", agent_id: forked.agent_id });
  } finally {
    ctx?.runner?.cleanupAllRunning();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("OpenCode ACP live session: steering, read_only permission rejection, cancel, fork, and resume", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-live-oc-"));
  const storePath = path.join(tmpDir, "agents.json");
  const fakeBin = createFakeAcpServer(tmpDir, "opencode");

  let ctx = null;
  try {
    const registry = createRegistry([opencodeBackend]);
    ctx = createBridgeContext({ cwd: tmpDir, registry, storePath });
    ctx.config.backends.opencode.binPath = fakeBin;
    const dispatch = createToolDispatcher(ctx);

    // 1. Launch writable session, steer mid-turn via _session/steering
    const handle = await dispatch("spawn_agent", {
      backend: "opencode",
      cwd: tmpDir,
      model: "opencode-go/muse-ember-1.1-free",
      reasoning_effort: "max",
      prompt: "STEER_WAIT opencode run",
    });
    await new Promise((r) => setTimeout(r, 90));
    const steered = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Also check edge cases",
      delivery: "auto",
      wait_timeout_ms: 5000,
    });
    assert.equal(steered.status, "completed");
    assert.equal(steered.delivery, "steered");
    assert.match(steered.output_text, /mode=build/);
    assert.match(steered.output_text, /perm=allow_always/);
    assert.match(steered.output_text, /steered=Also check edge cases/);

    // 2. read_only rejects mutating edit tool via session/request_permission
    const roRes = await dispatch("run_agent", {
      backend: "opencode",
      cwd: tmpDir,
      permission_mode: "read_only",
      prompt: "Inspect code",
      wait_timeout_ms: 5000,
    });
    assert.equal(roRes.status, "completed");
    assert.match(roRes.output_text, /mode=plan/);
    assert.match(roRes.output_text, /perm=reject_once/);

    // 3. Interrupt + Fork + close_session
    await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "SLOW turn",
      wait: false,
    });
    await new Promise((r) => setTimeout(r, 90));
    const intRes = await dispatch("manage_agents", {
      action: "interrupt",
      agent_id: handle.agent_id,
    });
    assert.equal(intRes.interrupted, true);
    const settled = await ctx.store.waitForOne(handle.agent_id, 5000);
    assert.equal(settled.status, "interrupted");

    const forked = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      fork: true,
      prompt: "Forked turn",
      wait_timeout_ms: 5000,
    });
    assert.notEqual(forked.session_id, settled.session_id);
    assert.match(forked.output_text, /turns=2/);

    await dispatch("manage_agents", { action: "close_session", agent_id: handle.agent_id });
    await dispatch("manage_agents", { action: "close_session", agent_id: forked.agent_id });
    await dispatch("manage_agents", { action: "close_session", agent_id: roRes.agent_id });
  } finally {
    ctx?.runner?.cleanupAllRunning();
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("Grok ACP live session & CLI fallback: GROK_HOME overlay lifetime, _x.ai/interject, queue drain, and read_only routing", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-live-grok-"));
  const storePath = path.join(tmpDir, "agents.json");
  const fakeGrokHome = path.join(tmpDir, "grok-home");
  fs.mkdirSync(fakeGrokHome, { recursive: true });
  fs.writeFileSync(path.join(fakeGrokHome, "config.toml"), '[models]\ndefault = "grok-4.7"\n', "utf8");
  const fakeBin = createFakeAcpServer(tmpDir, "grok");

  const prevGrokHome = process.env.GROK_HOME;
  process.env.GROK_HOME = fakeGrokHome;

  let ctx = null;
  try {
    // 1. Verify read_only routes Grok safely to oneshot CLI
    assert.equal(grokBackend.supportsLiveSession({ permission_mode: "read_only" }, {}), false);
    assert.equal(grokBackend.supportsLiveSession({ permission_mode: "auto_approve" }, {}), true);

    const registry = createRegistry([grokBackend]);
    ctx = createBridgeContext({ cwd: tmpDir, registry, storePath });
    ctx.config.backends.grok.binPath = fakeBin;
    const dispatch = createToolDispatcher(ctx);

    const handle = await dispatch("spawn_agent", {
      backend: "grok",
      cwd: tmpDir,
      model: "grok-4.7",
      context_window: "500k",
      prompt: "STEER_WAIT grok check",
    });

    await new Promise((r) => setTimeout(r, 90));
    const steered = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Verify Sharpe",
      delivery: "auto",
      wait_timeout_ms: 5000,
    });
    assert.equal(steered.status, "completed");
    assert.equal(steered.delivery, "steered");
    assert.match(steered.output_text, /ctx=500000/);
    assert.match(steered.output_text, /steered=Verify Sharpe/);

    const overlayMatch = steered.output_text.match(/grokHome=([^|]+)/);
    assert.ok(overlayMatch && overlayMatch[1]);
    const overlayDir = overlayMatch[1];
    // GROK_HOME overlay MUST remain alive while live session stays open!
    assert.equal(fs.existsSync(overlayDir), true);

    // 2. Queue follow-up behind an active run
    await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "STEER_WAIT base turn",
      wait: false,
    });
    const queuedRes = await dispatch("send_to_agent", {
      agent_id: handle.agent_id,
      prompt: "Queued follow-up",
      delivery: "queue",
      wait_timeout_ms: 5000,
    });
    assert.equal(queuedRes.status, "completed");
    assert.equal(queuedRes.delivery, "queued");
    assert.match(queuedRes.output_text, /prompt=Queued follow-up/);
    assert.match(queuedRes.output_text, /turns=3/);

    await dispatch("manage_agents", { action: "close_session", agent_id: handle.agent_id });
    // After close_session exits child, overlayDir is cleaned up!
    assert.equal(fs.existsSync(overlayDir), false);
  } finally {
    ctx?.runner?.cleanupAllRunning?.();
    if (prevGrokHome === undefined) delete process.env.GROK_HOME;
    else process.env.GROK_HOME = prevGrokHome;
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});

test("CLI-only backend automatically queues send_to_agent when running", async () => {
  const tmpDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-cli-queue-"));
  const storePath = path.join(tmpDir, "agents.json");
  const script = writeExecutable(
    tmpDir,
    "cli-slow.mjs",
    `
const prompt = process.argv[2] || "";
const delay = prompt.includes("SLOW1") ? 180 : 20;
setTimeout(() => {
  console.log(JSON.stringify({ sessionId: "cli_sess_1", text: "done:" + prompt }));
  process.exit(0);
}, delay);
`
  );

  try {
    const cliOnlyBackend = {
      id: "codex",
      displayName: "CLI Only Mock",
      capabilities: { sessionResume: true, liveSession: false },
      async detect() {
        return { id: "codex", installed: true, authenticated: true };
      },
      async listModels() {
        return { backend: "codex", models: [] };
      },
      async buildInvocation(req) {
        return {
          bin: process.execPath,
          args: [script, req.prompt],
          stdinText: null,
          cwd: req.cwd,
          env: process.env,
          cleanupPaths: [],
          outputFilePath: null,
          parserMode: "jsonl",
        };
      },
      createOutputParser() {
        let sessionId = null;
        let text = "";
        return {
          feedLine(line) {
            if (!line.trim()) return;
            const ev = JSON.parse(line);
            if (ev.sessionId) sessionId = ev.sessionId;
            if (ev.text) text += ev.text;
          },
          getLiveSessionId() {
            return sessionId;
          },
          finalize() {
            return { text, reasoning: "", sessionId, usage: null, stopReason: "EndTurn", error: null, events: [] };
          },
        };
      },
    };

    const registry = createRegistry([cliOnlyBackend]);
    const ctx = createBridgeContext({ cwd: tmpDir, registry, storePath });
    const dispatch = createToolDispatcher(ctx);

    const h = await dispatch("spawn_agent", {
      backend: "codex",
      cwd: tmpDir,
      prompt: "SLOW1 first",
    });
    assert.equal(h.transport, "cli");

    const queued = await dispatch("send_to_agent", {
      agent_id: h.agent_id,
      prompt: "second queued turn",
      delivery: "auto",
      wait_timeout_ms: 5000,
    });
    assert.equal(queued.status, "completed");
    assert.equal(queued.delivery, "queued");
    assert.equal(queued.output_text, "done:second queued turn");
    assert.equal(queued.turn_count, 2);
  } finally {
    fs.rmSync(tmpDir, { recursive: true, force: true });
  }
});
