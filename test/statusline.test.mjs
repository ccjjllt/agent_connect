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

function runStatusline({ homeDir, stdinPayload }) {
  return new Promise((resolve, reject) => {
    const child = spawn(process.execPath, [STATUSLINE_PATH], {
      env: { ...process.env, AGENT_CONNECT_HOME: homeDir },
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
