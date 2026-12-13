import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const STATUSLINE_PATH = path.resolve(__dirname, "..", "bin", "statusline.mjs");

function stripAnsi(str) {
  return String(str).replace(/\x1b\[[0-9;]*m/g, "");
}

function runStatusline({ homeDir, stdinPayload, env = {} }) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [STATUSLINE_PATH], {
      env: { ...process.env, AGENT_CONNECT_HOME: homeDir, ...env },
      stdio: ["pipe", "pipe", "pipe"],
    });
    let stdout = "";
    let stderr = "";
    child.stdout.on("data", (d) => {
      stdout += d.toString("utf8");
    });
    child.stderr.on("data", (d) => {
      stderr += d.toString("utf8");
    });
    child.on("error", reject);
    child.on("close", (code) => {
      resolve({ code, stdout, stderr });
    });
    if (stdinPayload !== undefined) {
      child.stdin.write(
        typeof stdinPayload === "string" ? stdinPayload : JSON.stringify(stdinPayload)
      );
    }
    child.stdin.end();
  });
}

test("statusline outputs nothing when live.json is missing or corrupt", async () => {
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-sl-empty-"));
  try {
    const res1 = await runStatusline({ homeDir, stdinPayload: { terminal_width: 100 } });
    assert.equal(res1.code, 0);
    assert.equal(res1.stdout, "");

    fs.writeFileSync(path.join(homeDir, "live.json"), "{not-valid-json", "utf8");
    const res2 = await runStatusline({ homeDir, stdinPayload: { terminal_width: 100 } });
    assert.equal(res2.code, 0);
    assert.equal(res2.stdout, "");
  } finally {
    fs.rmSync(homeDir, { recursive: true, force: true });
  }
});

test("statusline renders running, queued, and recent agents while dropping stale dead-pid entries", async () => {
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-sl-live-"));
  try {
    const now = Date.now();
    const livePayload = {
      version: 1,
      updated_at: new Date(now).toISOString(),
      agents: [
        {
          agent_id: "ag_run1",
          name: "architect",
          role: "Architect",
          backend: "codex",
          model: "gpt-6.2-sol",
          reasoning_effort: "xhigh",
          context_window: 500000,
          status: "running",
          host_pid: process.pid,
          started_at: new Date(now - 14000).toISOString(),
          created_at: new Date(now - 14000).toISOString(),
          turn_count: 2,
          worktree_branch: "agent-connect/arch-123",
          last_event: { type: "item.started:command_execution", summary: "npm test" },
        },
        {
          agent_id: "ag_q1",
          name: "explorer",
          role: null,
          backend: "opencode",
          model: "opencode-go/muse-ember-1.1-free",
          reasoning_effort: "max",
          context_window: null,
          status: "queued",
          host_pid: process.pid,
          created_at: new Date(now - 2000).toISOString(),
          turn_count: 0,
        },
        {
          agent_id: "ag_stale",
          name: "dead-proc",
          backend: "grok",
          model: "grok-4.7",
          status: "running",
          host_pid: 999999,
          started_at: new Date(now - 60000).toISOString(),
          created_at: new Date(now - 60000).toISOString(),
        },
        {
          agent_id: "ag_done1",
          name: "reviewer",
          backend: "grok",
          model: "grok-4.7",
          reasoning_effort: "xhigh",
          context_window: 500000,
          status: "completed",
          host_pid: process.pid,
          finished_at: new Date(now - 5000).toISOString(),
          duration_ms: 4200,
          output_preview: "VERDICT: APPROVED",
        },
      ],
    };
    fs.writeFileSync(path.join(homeDir, "live.json"), JSON.stringify(livePayload), "utf8");

    const res = await runStatusline({ homeDir, stdinPayload: { terminal_width: 120 } });
    assert.equal(res.code, 0);
    const plain = stripAnsi(res.stdout);
    assert.match(plain, /Agent Connect.*1 running.*1 queued.*1 recent/);
    assert.match(plain, /\[codex\] gpt-6\.2-sol·xhigh·500k/);
    assert.match(plain, /npm test/);
    assert.match(plain, /\[opencode\] muse-ember-1\.1-free#max/);
    assert.match(plain, /\[grok\] grok-4\.7·xhigh·500k/);
    assert.equal(plain.includes("ag_stale"), false);

    // Narrow width truncation check
    const narrow = await runStatusline({ homeDir, stdinPayload: { terminal_width: 72 } });
    assert.equal(narrow.code, 0);
    for (const line of stripAnsi(narrow.stdout).trimEnd().split("\n")) {
      assert.equal(line.length <= 72, true, `Line exceeded width 72 (${line.length}): ${line}`);
    }
  } finally {
    fs.rmSync(homeDir, { recursive: true, force: true });
  }
});

test("statusline isolates live snapshots per AGENT_CONNECT_OWNER_PID even for identical cwd", async () => {
  const homeDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-sl-iso-"));
  const sharedCwd = "/tmp/shared-workspace";
  try {
    const liveDir = path.join(homeDir, "live");
    fs.mkdirSync(liveDir, { recursive: true });
    const now = Date.now();
    fs.writeFileSync(
      path.join(liveDir, "11111.json"),
      JSON.stringify({
        owner_pid: 11111,
        updated_at: now,
        counts: { running: 1, queued: 0, total: 1 },
        agents: [
          {
            agent_id: "ag_sess_a",
            backend: "codex",
            model: "gpt-6.2-sol",
            reasoning_effort: "xhigh",
            role: "session-a-worker",
            status: "running",
            host_pid: process.pid,
            cwd: sharedCwd,
            started_at: now - 4000,
            updated_at: now,
            last_event: "Running session A",
          },
        ],
      })
    );
    fs.writeFileSync(
      path.join(liveDir, "22222.json"),
      JSON.stringify({
        owner_pid: 22222,
        updated_at: now,
        counts: { running: 1, queued: 0, total: 1 },
        agents: [
          {
            agent_id: "ag_sess_b",
            backend: "opencode",
            model: "opencode-go/muse-ember-1.1-free",
            reasoning_effort: "max",
            role: "session-b-worker",
            status: "running",
            host_pid: process.pid,
            cwd: sharedCwd,
            started_at: now - 3000,
            updated_at: now,
            last_event: "Running session B",
          },
        ],
      })
    );

    const outA = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 120, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "11111" },
    });
    assert.equal(outA.code, 0);
    const plainA = stripAnsi(outA.stdout);
    assert.match(plainA, /session-a-worker/);
    assert.match(plainA, /→ Running session A/);
    assert.doesNotMatch(plainA, /session-b-worker/);

    const outB = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 120, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "22222" },
    });
    assert.equal(outB.code, 0);
    const plainB = stripAnsi(outB.stdout);
    assert.match(plainB, /session-b-worker/);
    assert.doesNotMatch(plainB, /session-a-worker/);

    const outUnknown = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 120, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "33333" },
    });
    assert.equal(outUnknown.code, 0);
    assert.equal(outUnknown.stdout, "");

    // Surrogate-pair truncation test (4-byte emoji code points must not split)
    fs.writeFileSync(
      path.join(liveDir, "44444.json"),
      JSON.stringify({
        owner_pid: 44444,
        updated_at: now,
        agents: [
          {
            agent_id: "ag_uni",
            backend: "codex",
            model: "gpt-6.3-astra",
            role: "unicode-role",
            status: "running",
            host_pid: process.pid,
            cwd: sharedCwd,
            started_at: now - 1000,
            last_event: { summary: "🚀".repeat(25) },
          },
        ],
      })
    );
    const outUni = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 48, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "44444" },
    });
    assert.equal(outUni.code, 0);
    const plainUni = stripAnsi(outUni.stdout).trimEnd();
    assert.equal(plainUni.includes("\uFFFD"), false);
    assert.equal(/\uD83D(?![\uDC00-\uDFFF])/.test(plainUni), false);

    // >= 1 hour duration formatting (e.g. 65m -> 1h05m)
    fs.writeFileSync(
      path.join(liveDir, "55555.json"),
      JSON.stringify({
        owner_pid: 55555,
        updated_at: now,
        agents: [
          {
            agent_id: "ag_long",
            backend: "codex",
            model: "gpt-6.3-astra",
            status: "running",
            host_pid: process.pid,
            cwd: sharedCwd,
            started_at: now - 3_900_000,
          },
        ],
      })
    );
    const outLong = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 120, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "55555" },
    });
    assert.equal(outLong.code, 0);
    assert.match(stripAnsi(outLong.stdout), /1h05m/);

    // awaiting_input (?) + queued_messages (Q2)
    fs.writeFileSync(
      path.join(liveDir, "66666.json"),
      JSON.stringify({
        owner_pid: 66666,
        updated_at: now,
        agents: [
          {
            agent_id: "ag_ask",
            backend: "codex",
            model: "gpt-6.3-astra",
            status: "awaiting_input",
            queued_messages: 2,
            pending_input: { summary: "Pick A or B" },
            host_pid: process.pid,
            cwd: sharedCwd,
            started_at: now - 5000,
          },
        ],
      })
    );
    const outAsk = await runStatusline({
      homeDir,
      stdinPayload: { terminal_width: 120, cwd: sharedCwd },
      env: { AGENT_CONNECT_OWNER_PID: "66666" },
    });
    assert.equal(outAsk.code, 0);
    const plainAsk = stripAnsi(outAsk.stdout);
    assert.match(plainAsk, /1 awaiting/);
    assert.match(plainAsk, /\? \[codex\].*Q2.*\? Pick A or B/);
  } finally {
    fs.rmSync(homeDir, { recursive: true, force: true });
  }
});
