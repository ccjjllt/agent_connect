import readline from "node:readline";
import { buildResourceList, buildResourceTemplates, createResourceReader } from "./resources.mjs";
import { buildToolDefinitions, createToolDispatcher } from "./tools.mjs";

const SUPPORTED_PROTOCOL_VERSIONS = [
  "2024-11-05",
  "2025-03-26",
  "2025-06-18",
  "2025-11-25",
];

const SERVER_INSTRUCTIONS = [
  "Agent Connect bridges Antigravity CLI to codex-cli, opencode, and grok-cli as persistent bidirectional live subagents.",
  "1) For the closest experience to native Antigravity subagents (async wakeup, persistent session binding, mid-turn steering, and question relay), launch `codex-agent`, `opencode-agent`, or `grok-agent` via `invoke_subagent` and communicate via `send_message`.",
  "2) Or call MCP tools directly: list_backends / list_models to pick any model or reasoning_effort freely; transport='auto' keeps live bidirectional RPC sessions warm (`turn/steer`, `_session/steering`, `_x.ai/interject`, `turn/interrupt`, `requestUserInput`).",
  "3) Execution has NO hard timeout cap by default (timeout_ms: 0) so deep models run freely to completion—do NOT set timeout_ms unless explicitly asked.",
  "4) Long calls return still_running: true (or wait_timed_out: true) after wait_timeout_ms (default 120s) only to stay under MCP RPC deadlines; keep calling wait_agents until completion. If status='awaiting_input', relay pending_input and reply via send_to_agent.",
  "5) Use send_to_agent with delivery='auto'|'steer'|'queue'|'interrupt' to converse with running or idle agents, and manage_agents ('interrupt', 'close_session', 'cancel') for lifecycle control.",
].join("\n");

export function createMcpServer({
  registry,
  store,
  runner,
  orchestrator,
  config,
  input = process.stdin,
  output = process.stdout,
}) {
  const tools = buildToolDefinitions();
  const dispatchTool = createToolDispatcher({
    registry,
    store,
    runner,
    orchestrator,
    config,
  });
  const resources = buildResourceList();
  const resourceTemplates = buildResourceTemplates();
  const readResource = createResourceReader({ registry, store, config });

  const inFlightRequests = new Map(); // id -> { cancelled }
  let closed = false;

  function writeMessage(msg) {
    if (closed) return;
    try {
      output.write(JSON.stringify(msg) + "\n");
    } catch (err) {
      process.stderr.write(`[agent-connect] Failed writing response: ${err.message}\n`);
    }
  }

  function sendResult(id, result) {
    writeMessage({ jsonrpc: "2.0", id, result });
  }

  function sendError(id, code, message, data) {
    const errObj = { code, message };
    if (data !== undefined) errObj.data = data;
    writeMessage({ jsonrpc: "2.0", id, error: errObj });
  }

  async function handleRequest(msg) {
    const { id, method, params } = msg;
    const isNotification = id === undefined || id === null;

    if (method === "notifications/initialized" || method === "initialized") {
      return;
    }

    if (method === "notifications/cancelled") {
      const targetId = params?.requestId;
      if (targetId !== undefined && inFlightRequests.has(targetId)) {
        const reqState = inFlightRequests.get(targetId);
        reqState.cancelled = true;
        try {
          reqState.controller.abort(params?.reason || "Cancelled by client");
        } catch {
          // ignore
        }
      }
      return;
    }

    if (isNotification) {
      return;
    }

    const reqState = { cancelled: false, controller: new AbortController() };
    inFlightRequests.set(id, reqState);

    try {
      if (method === "initialize") {
        const clientVersion = params?.protocolVersion;
        const protocolVersion = SUPPORTED_PROTOCOL_VERSIONS.includes(clientVersion)
          ? clientVersion
          : "2025-03-26";
        sendResult(id, {
          protocolVersion,
          capabilities: {
            tools: { listChanged: false },
            resources: { subscribe: false, listChanged: false },
          },
          serverInfo: {
            name: "agent-connect",
            version: "0.1.0",
          },
          instructions: SERVER_INSTRUCTIONS,
        });
        return;
      }

      if (method === "ping") {
        sendResult(id, {});
        return;
      }

      if (method === "tools/list") {
        sendResult(id, { tools });
        return;
      }

      if (method === "tools/call") {
        const toolName = params?.name;
        const toolArgs = params?.arguments || {};
        if (!toolName) {
          sendError(id, -32602, "Missing tool name");
          return;
        }
        const progressToken = params?._meta?.progressToken;
        let progressTick = 0;
        let progressTimer = null;
        if (progressToken !== undefined && progressToken !== null) {
          progressTimer = setInterval(() => {
            if (closed || reqState.cancelled) return;
            progressTick += 1;
            writeMessage({
              jsonrpc: "2.0",
              method: "notifications/progress",
              params: {
                progressToken,
                progress: progressTick,
                message: `Running ${toolName}...`,
              },
            });
          }, 15000);
          progressTimer.unref();
        }
        try {
          const result = await dispatchTool(toolName, toolArgs, {
            signal: reqState.controller.signal,
          });
          if (reqState.cancelled) return;
          sendResult(id, {
            content: [
              {
                type: "text",
                text: JSON.stringify(result),
              },
            ],
            isError: false,
          });
        } catch (err) {
          if (reqState.cancelled) return;
          sendResult(id, {
            content: [
              {
                type: "text",
                text: JSON.stringify({
                  error: err.message || String(err),
                  tool: toolName,
                }),
              },
            ],
            isError: true,
          });
        } finally {
          if (progressTimer) clearInterval(progressTimer);
        }
        return;
      }

      if (method === "resources/list") {
        sendResult(id, { resources });
        return;
      }

      if (method === "resources/templates/list") {
        sendResult(id, { resourceTemplates });
        return;
      }

      if (method === "resources/read") {
        const uri = params?.uri;
        if (!uri) {
          sendError(id, -32602, "Missing resource uri");
          return;
        }
        try {
          const result = await readResource(uri);
          sendResult(id, result);
        } catch (err) {
          sendError(id, -32002, err.message || "Failed to read resource");
        }
        return;
      }

      sendError(id, -32601, `Method not found: ${method}`);
    } finally {
      inFlightRequests.delete(id);
    }
  }

  function start() {
    const rl = readline.createInterface({
      input,
      crlfDelay: Infinity,
      terminal: false,
    });

    rl.on("line", (line) => {
      const trimmed = line.trim();
      if (!trimmed) return;
      let msg;
      try {
        msg = JSON.parse(trimmed);
      } catch (err) {
        sendError(null, -32700, `Parse error: ${err.message}`);
        return;
      }

      if (Array.isArray(msg)) {
        for (const item of msg) {
          handleRequest(item).catch((err) => {
            process.stderr.write(`[agent-connect] Unhandled error: ${err.stack || err.message}\n`);
          });
        }
      } else {
        handleRequest(msg).catch((err) => {
          process.stderr.write(`[agent-connect] Unhandled error: ${err.stack || err.message}\n`);
        });
      }
    });

    const onClose = () => {
      if (closed) return;
      closed = true;
      for (const reqState of inFlightRequests.values()) {
        reqState.cancelled = true;
        try {
          reqState.controller.abort("Server closing");
        } catch {
          // ignore
        }
      }
      runner.cleanupAllRunning();
      try {
        rl.close();
      } catch {
        // ignore
      }
    };

    input.on("end", onClose);
    input.on("close", onClose);

    return {
      stop: onClose,
    };
  }

  return { start };
}
