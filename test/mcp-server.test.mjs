import assert from "node:assert/strict";
import { spawn } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import readline from "node:readline";
import test from "node:test";
import { fileURLToPath } from "node:url";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const BIN_PATH = path.resolve(__dirname, "..", "bin", "agent-connect.mjs");

test("MCP stdio server handles initialize, ping, tools/list, resources, and tools/call cleanly", async () => {
  const tmpHome = fs.mkdtempSync(path.join(os.tmpdir(), "ac-mcp-home-"));

  const child = spawn(process.execPath, [BIN_PATH, "serve"], {
    env: { ...process.env, AGENT_CONNECT_HOME: tmpHome },
    stdio: ["pipe", "pipe", "pipe"],
  });

  const stderrLines = [];
  child.stderr.on("data", (d) => stderrLines.push(d.toString("utf8")));

  const rl = readline.createInterface({ input: child.stdout, crlfDelay: Infinity });
  const pending = new Map();

  rl.on("line", (line) => {
    // Every single stdout line MUST be valid JSON-RPC
    const msg = JSON.parse(line);
    if (msg.id !== undefined && pending.has(msg.id)) {
      const resolve = pending.get(msg.id);
      pending.delete(msg.id);
      resolve(msg);
    }
  });

  function sendRpc(id, method, params) {
    return new Promise((resolve, reject) => {
      const timer = setTimeout(() => {
        pending.delete(id);
        reject(new Error(`Timed out waiting for RPC ${method} (${id})`));
      }, 15000);
      pending.set(id, (msg) => {
        clearTimeout(timer);
        resolve(msg);
      });
      child.stdin.write(JSON.stringify({ jsonrpc: "2.0", id, method, params }) + "\n");
    });
  }

  try {
    // 1. Initialize
    const init = await sendRpc(1, "initialize", {
      protocolVersion: "2025-03-26",
      capabilities: {},
      clientInfo: { name: "test-client", version: "1.0.0" },
    });
    assert.equal(init.result.protocolVersion, "2025-03-26");
    assert.equal(init.result.serverInfo.name, "agent-connect");
    assert.ok(init.result.instructions.includes("Agent Connect"));

    // 2. Notification initialized (must not crash or emit error)
    child.stdin.write(
      JSON.stringify({ jsonrpc: "2.0", method: "notifications/initialized" }) + "\n"
    );

    // 3. Ping
    const ping = await sendRpc(2, "ping", {});
    assert.deepEqual(ping.result, {});

    // 4. tools/list
    const toolsList = await sendRpc(3, "tools/list", {});
    const toolNames = toolsList.result.tools.map((t) => t.name);
    assert.equal(toolNames.length, 10);
    for (const expected of [
      "list_backends",
      "list_models",
      "run_agent",
      "spawn_agent",
      "send_to_agent",
      "wait_agents",
      "get_agent",
      "manage_agents",
      "fanout_agents",
      "code_review",
    ]) {
      assert.ok(toolNames.includes(expected), `Missing tool ${expected}`);
    }
    const runTool = toolsList.result.tools.find((t) => t.name === "run_agent");
    assert.ok(runTool.inputSchema.properties.context_window);
    assert.ok(runTool.inputSchema.properties.wait_timeout_ms);
    const sendTool = toolsList.result.tools.find((t) => t.name === "send_to_agent");
    assert.ok(sendTool.inputSchema.properties.role);
    assert.ok(sendTool.inputSchema.properties.allowed_tools);
    assert.ok(sendTool.inputSchema.properties.delivery);
    assert.ok(sendTool.inputSchema.properties.answers);
    assert.ok(sendTool.inputSchema.properties.transport);
    const reviewTool = toolsList.result.tools.find((t) => t.name === "code_review");
    assert.ok(reviewTool.inputSchema.properties.role);
    assert.ok(reviewTool.inputSchema.properties.output_schema);
    const manageTool = toolsList.result.tools.find((t) => t.name === "manage_agents");
    assert.ok(manageTool.inputSchema.properties.max_age_ms);
    assert.ok(manageTool.inputSchema.properties.statuses);
    assert.ok(manageTool.inputSchema.properties.action.enum.includes("interrupt"));
    assert.ok(manageTool.inputSchema.properties.action.enum.includes("close_session"));
    const waitTool = toolsList.result.tools.find((t) => t.name === "wait_agents");
    assert.ok(waitTool.inputSchema.properties.wait_timeout_ms);

    // 5. resources/list, resources/templates/list & resources/read
    const resList = await sendRpc(4, "resources/list", {});
    assert.equal(resList.result.resources.length, 2);
    const tmplList = await sendRpc(14, "resources/templates/list", {});
    const tmplUris = tmplList.result.resourceTemplates.map((t) => t.uriTemplate);
    assert.deepEqual(tmplUris, ["bridge://agents/{agent_id}"]);

    const statusRes = await sendRpc(5, "resources/read", { uri: "bridge://status" });
    const statusJson = JSON.parse(statusRes.result.contents[0].text);
    assert.equal(statusJson.server, "agent-connect");
    assert.equal(statusJson.default_timeout_ms, 0);
    assert.equal(statusJson.default_wait_timeout_ms, 120000);
    assert.equal(statusJson.default_transport, "auto");
    assert.equal(statusJson.live_session_idle_ms, 900000);
    assert.equal(statusJson.backends.length, 3);

    // 6. tools/call list_backends & list_models (including _meta.progressToken)
    const backendsCall = await sendRpc(6, "tools/call", {
      name: "list_backends",
      arguments: {},
      _meta: { progressToken: "tok_1" },
    });
    assert.equal(backendsCall.result.isError, false);
    const backendsData = JSON.parse(backendsCall.result.content[0].text);
    assert.deepEqual(
      backendsData.backends.map((b) => b.id),
      ["codex", "opencode", "grok"]
    );

    const modelsCall = await sendRpc(7, "tools/call", {
      name: "list_models",
      arguments: { backend: "codex", query: "gpt" },
    });
    assert.equal(modelsCall.result.isError, false);

    // Close stdin and ensure clean exit
    child.stdin.end();
    const exitCode = await new Promise((resolve) => {
      child.on("close", resolve);
    });
    assert.equal(exitCode, 0, `Unexpected exit code ${exitCode}; stderr: ${stderrLines.join("")}`);
  } finally {
    try {
      rl.close();
    } catch {
      // ignore
    }
    try {
      child.kill("SIGKILL");
    } catch {
      // ignore
    }
    fs.rmSync(tmpHome, { recursive: true, force: true });
  }
});
