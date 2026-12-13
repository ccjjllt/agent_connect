import { spawn } from "node:child_process";
import path from "node:path";
import readline from "node:readline";
import {
  cleanupPaths as removeTempPaths,
  composePromptWithRole,
  isImageFile,
  normalizePermissionMode,
  pushBoundedEvent,
} from "../backends/base.mjs";
import { scheduleLongTimeout } from "../utils/exec.mjs";
import { appendRollingTail, parseContextWindow } from "../utils/text.mjs";

/**
 * Persistent bidirectional newline-delimited JSON-RPC stdio transport.
 * Supports Codex app-server (omitting the "jsonrpc" header) and standard ACP
 * JSON-RPC 2.0 (OpenCode / Grok) without leaking cleanupPaths until process exit.
 */
export class JsonRpcStdioTransport {
  constructor({ bin, args = [], cwd, env, omitJsonRpcField = false, cleanupPaths = [] }) {
    this.bin = bin;
    this.args = args;
    this.cwd = cwd;
    this.env = env;
    this.omitJsonRpcField = omitJsonRpcField;
    this.cleanupPaths = Array.isArray(cleanupPaths) ? [...cleanupPaths] : [];

    this.nextId = 1;
    this.pending = new Map();
    this.notificationHandlers = new Set();
    this.serverRequestHandler = null;
    this.exitHandlers = new Set();

    this.stderrTail = "";
    this.closed = false;
    this.closing = false;
    this.closeReason = null;
    this.killTimer = null;

    this.child = spawn(bin, args, {
      cwd,
      env,
      detached: process.platform !== "win32",
      stdio: ["pipe", "pipe", "pipe"],
    });

    this.rl = readline.createInterface({
      input: this.child.stdout,
      crlfDelay: Infinity,
    });

    this.rl.on("line", (line) => this._handleLine(line));
    this.child.stderr.on("data", (chunk) => {
      this.stderrTail = appendRollingTail(this.stderrTail, chunk.toString("utf8"), 65536);
    });
    this.child.stdin.on("error", () => {
      // Ignore EPIPE when child exits early
    });

    this.exitPromise = new Promise((resolve) => {
      let settled = false;
      const onExit = (code, signal, err) => {
        if (settled) return;
        settled = true;
        this.closed = true;
        if (this.killTimer) {
          clearTimeout(this.killTimer);
          this.killTimer = null;
        }
        try {
          this.rl.close();
        } catch {
          // ignore
        }
        removeTempPaths(this.cleanupPaths);

        const reason =
          this.closeReason ||
          (err ? `Process error: ${err.message}` : null) ||
          (signal ? `Process exited via signal ${signal}` : `Process exited with code ${code}`);

        for (const [id, entry] of this.pending.entries()) {
          this.pending.delete(id);
          entry.reject(new Error(reason));
        }

        const exitInfo = { code, signal, error: err || null, reason, stderr: this.stderrTail };
        for (const fn of this.exitHandlers) {
          try {
            fn(exitInfo);
          } catch {
            // ignore
          }
        }
        resolve(exitInfo);
      };

      this.child.on("error", (err) => onExit(null, null, err));
      this.child.on("close", (code, signal) => onExit(code, signal, null));
    });
  }

  get pid() {
    return this.child?.pid ?? null;
  }

  isOpen() {
    return !this.closed && !this.closing && this.child.exitCode === null && !this.child.killed;
  }

  onNotification(fn) {
    this.notificationHandlers.add(fn);
    return () => this.notificationHandlers.delete(fn);
  }

  setServerRequestHandler(fn) {
    this.serverRequestHandler = fn;
  }

  onExit(fn) {
    this.exitHandlers.add(fn);
    return () => this.exitHandlers.delete(fn);
  }

  _writeFrame(obj) {
    if (this.closed) {
      throw new Error("Cannot write to closed live session transport");
    }
    const payload = this.omitJsonRpcField ? obj : { jsonrpc: "2.0", ...obj };
    this.child.stdin.write(JSON.stringify(payload) + "\n");
  }

  sendRequest(method, params) {
    if (!this.isOpen()) {
      return Promise.reject(new Error(this.closeReason || "Live session is not open"));
    }
    const id = this.nextId;
    this.nextId += 1;
    return new Promise((resolve, reject) => {
      this.pending.set(id, { resolve, reject, method });
      try {
        const frame = params !== undefined ? { id, method, params } : { id, method };
        this._writeFrame(frame);
      } catch (err) {
        this.pending.delete(id);
        reject(err);
      }
    });
  }

  sendNotification(method, params) {
    if (!this.isOpen()) return;
    try {
      const frame = params !== undefined ? { method, params } : { method };
      this._writeFrame(frame);
    } catch {
      // ignore notification write failures during shutdown
    }
  }

  sendResponse(id, result) {
    if (this.closed) return;
    try {
      this._writeFrame({ id, result });
    } catch {
      // ignore
    }
  }

  sendError(id, code, message, data) {
    if (this.closed) return;
    try {
      const error = { code, message };
      if (data !== undefined) error.data = data;
      this._writeFrame({ id, error });
    } catch {
      // ignore
    }
  }

  _handleLine(line) {
    const trimmed = line.trim();
    if (!trimmed) return;
    let msg;
    try {
      msg = JSON.parse(trimmed);
    } catch {
      return;
    }

    if (msg.id !== undefined && msg.id !== null && typeof msg.method === "string") {
      if (this.serverRequestHandler) {
        Promise.resolve()
          .then(() => this.serverRequestHandler(msg))
          .catch((err) => {
            this.sendError(msg.id, -32603, err?.message || "Server request handler error");
          });
      } else {
        this.sendError(msg.id, -32601, `Unhandled server request: ${msg.method}`);
      }
      return;
    }

    if (msg.id !== undefined && msg.id !== null && this.pending.has(msg.id)) {
      const entry = this.pending.get(msg.id);
      this.pending.delete(msg.id);
      if (msg.error) {
        const err = new Error(msg.error.message || JSON.stringify(msg.error));
        err.rpcError = msg.error;
        entry.reject(err);
      } else {
        entry.resolve(msg.result);
      }
      return;
    }

    if (typeof msg.method === "string") {
      for (const fn of this.notificationHandlers) {
        try {
          fn(msg);
        } catch {
          // ignore subscriber errors
        }
      }
    }
  }

  _signalTree(sig) {
    try {
      if (process.platform !== "win32" && this.child.pid) {
        process.kill(-this.child.pid, sig);
        return;
      }
    } catch {
      // fallback to direct child signal
    }
    try {
      this.child.kill(sig);
    } catch {
      // ignore
    }
  }

  async close(reason = "Session closed") {
    if (this.closed) return this.exitPromise;
    if (!this.closing) {
      this.closing = true;
      this.closeReason = reason;
      try {
        this.child.stdin.end();
      } catch {
        // ignore
      }
      this._signalTree("SIGTERM");
      this.killTimer = setTimeout(() => {
        this._signalTree("SIGKILL");
      }, 3000);
      this.killTimer.unref();
    }
    return this.exitPromise;
  }
}

function mapCodexPermissionPolicy(perm) {
  switch (perm) {
    case "read_only":
      return {
        sandbox: "read-only",
        sandboxPolicy: { type: "readOnly", networkAccess: false },
        approvalPolicy: "never",
        approvalsReviewer: "user",
      };
    case "workspace_write":
      return {
        sandbox: "workspace-write",
        sandboxPolicy: { type: "workspaceWrite" },
        approvalPolicy: "never",
      };
    case "full_access":
      return {
        sandbox: "danger-full-access",
        sandboxPolicy: { type: "dangerFullAccess" },
        approvalPolicy: "never",
      };
    case "auto_approve":
    default:
      return {
        sandbox: "workspace-write",
        sandboxPolicy: { type: "workspaceWrite" },
        approvalPolicy: "on-request",
        approvalsReviewer: "auto_review",
      };
  }
}

function buildInputQuestionSummary(questions) {
  if (!Array.isArray(questions) || questions.length === 0) {
    return "Requested user input";
  }
  return questions
    .map((q) => {
      const head = q.header ? `[${q.header}] ` : "";
      const opts =
        Array.isArray(q.options) && q.options.length > 0
          ? ` (${q.options.map((o) => o.label).filter(Boolean).join(" / ")})`
          : "";
      return `${head}${q.question || q.id || "Question"}${opts}`;
    })
    .join(" | ")
    .slice(0, 400);
}

/**
 * Persistent bidirectional Codex session backed by `codex app-server --stdio`.
 */
export function createCodexLiveSession({
  bin,
  cwd,
  env,
  model = null,
  reasoning_effort = null,
  context_window = null,
  permission_mode = "auto_approve",
  role = null,
  system_prompt = null,
  session_id = null,
  fork = false,
  cleanupPaths = [],
}) {
  const transport = new JsonRpcStdioTransport({
    bin,
    args: ["app-server", "--stdio"],
    cwd,
    env,
    omitJsonRpcField: true,
    cleanupPaths,
  });

  let readyPromise = null;
  let threadId = session_id || null;
  let currentPerm = normalizePermissionMode(permission_mode, "auto_approve");
  let currentModel = model || null;
  let currentEffort = reasoning_effort || null;
  const initialRoleKey = `${role || ""}\0${system_prompt || ""}`;
  let initialApplied = false;

  let activeTurn = null;
  let pendingInput = null;

  transport.setServerRequestHandler(async (msg) => {
    const method = msg.method;
    const params = msg.params || {};

    if (
      method === "item/commandExecution/requestApproval" ||
      method === "item/fileChange/requestApproval" ||
      method === "applyPatchApproval" ||
      method === "execCommandApproval"
    ) {
      const decision = currentPerm === "read_only" ? "decline" : "acceptForSession";
      transport.sendResponse(msg.id, { decision });
      return;
    }

    if (method === "item/permissions/requestApproval") {
      if (currentPerm === "read_only") {
        transport.sendResponse(msg.id, { permissions: {} });
      } else {
        transport.sendResponse(msg.id, {
          permissions: params.permissions || {},
          scope: "session",
        });
      }
      return;
    }

    if (method === "item/tool/requestUserInput") {
      const questions = Array.isArray(params.questions) ? params.questions : [];
      const summary = buildInputQuestionSummary(questions);
      pendingInput = {
        rpcId: msg.id,
        kind: "user_input",
        questions,
        summary,
      };
      if (activeTurn) {
        pushBoundedEvent(activeTurn.events, {
          type: "awaiting_input",
          summary: summary.slice(0, 200),
          timestamp: new Date().toISOString(),
        });
        activeTurn.callbacks.onAwaitingInput?.(pendingInput);
      }
      return;
    }

    transport.sendError(msg.id, -32601, `Unsupported server request: ${method}`);
  });

  transport.onNotification((msg) => {
    if (!activeTurn) return;
    const method = msg.method;
    const params = msg.params || {};
    const turn = activeTurn;

    if (method === "turn/started") {
      const tid = params.turn?.id || params.turnId || null;
      if (tid && !turn.turnId) {
        turn.turnId = tid;
        turn.callbacks.onTurnStarted?.(tid);
      }
      return;
    }

    if (method === "item/agentMessage/delta") {
      const delta = typeof params.delta === "string" ? params.delta : "";
      if (delta) {
        turn.streamedText += delta;
        turn.emitLive();
      }
      return;
    }

    if (method === "item/reasoning/textDelta" || method === "item/reasoning/summaryTextDelta") {
      const delta = typeof params.delta === "string" ? params.delta : "";
      if (delta) {
        turn.liveReasoning = appendRollingTail(turn.liveReasoning, delta, 4096);
        turn.emitLive();
      }
      return;
    }

    if (method === "item/started" || method === "item/completed") {
      const item = params.item;
      if (!item || typeof item !== "object") return;
      const itemType = item.type;
      if (itemType === "agentMessage" || itemType === "agent_message") {
        const txt = typeof item.text === "string" ? item.text : "";
        if (txt) {
          turn.lastAgentText = txt;
          if (method === "item/completed") {
            turn.agentMessages.push(txt);
            if (item.phase === "final_answer") {
              turn.finalAnswerMessages.push(txt);
            }
          }
          turn.emitLive();
        }
      } else if (itemType === "reasoning") {
        const rtxt =
          typeof item.text === "string"
            ? item.text
            : Array.isArray(item.summary)
            ? item.summary.join("\n")
            : "";
        if (rtxt && method === "item/completed") {
          turn.reasoningParts.push(rtxt);
          turn.liveReasoning = appendRollingTail(
            turn.liveReasoning,
            (turn.liveReasoning ? "\n\n" : "") + rtxt,
            4096
          );
          turn.emitLive();
        }
      } else {
        const summary =
          item.command ||
          item.name ||
          item.tool_name ||
          (Array.isArray(item.changes) ? `${item.changes.length} file changes` : "") ||
          itemType;
        pushBoundedEvent(turn.events, {
          type: `${method}:${itemType}`,
          summary: String(summary).slice(0, 200),
          timestamp: new Date().toISOString(),
        });
        turn.emitLive();
      }
      return;
    }

    if (method === "thread/tokenUsage/updated") {
      if (params.tokenUsage) {
        turn.usage = params.tokenUsage.total || params.tokenUsage.last || params.tokenUsage;
      }
      return;
    }

    if (method === "error") {
      const errMsg = params.message || params.error?.message || JSON.stringify(params);
      turn.errors.push(String(errMsg));
      pushBoundedEvent(turn.events, {
        type: "error",
        summary: String(errMsg).slice(0, 200),
        timestamp: new Date().toISOString(),
      });
      turn.emitLive();
      return;
    }

    if (method === "turn/completed") {
      if (params.turn && params.turn.id && turn.turnId && params.turn.id !== turn.turnId) {
        return;
      }
      turn.resolveCompleted(params.turn || {});
    }
  });

  transport.onExit((exitInfo) => {
    if (pendingInput) {
      pendingInput = null;
    }
    if (activeTurn) {
      activeTurn.rejectCompleted(new Error(exitInfo.reason || "Codex app-server exited"));
    }
  });

  async function ensureReady() {
    if (readyPromise) return readyPromise;
    readyPromise = (async () => {
      await transport.sendRequest("initialize", {
        clientInfo: { name: "agent-connect", version: "0.1.0" },
        capabilities: { experimentalApi: true },
      });
      transport.sendNotification("initialized");

      const permCfg = mapCodexPermissionPolicy(currentPerm);
      const contextTokens = parseContextWindow(context_window);
      const devInst = composePromptWithRole("", { role, system_prompt }).trim() || null;

      const baseParams = {
        cwd,
        ...(currentModel ? { model: currentModel } : {}),
        sandbox: permCfg.sandbox,
        approvalPolicy: permCfg.approvalPolicy,
        ...(permCfg.approvalsReviewer ? { approvalsReviewer: permCfg.approvalsReviewer } : {}),
        ...(contextTokens ? { config: { model_context_window: contextTokens } } : {}),
        ...(devInst ? { developerInstructions: devInst } : {}),
      };

      let res;
      if (session_id && fork) {
        res = await transport.sendRequest("thread/fork", { ...baseParams, threadId: session_id });
      } else if (session_id) {
        res = await transport.sendRequest("thread/resume", { ...baseParams, threadId: session_id });
      } else {
        res = await transport.sendRequest("thread/start", baseParams);
      }
      threadId = res?.thread?.id || res?.threadId || session_id;
      initialApplied = true;
      return threadId;
    })().catch((err) => {
      readyPromise = null;
      throw err;
    });
    return readyPromise;
  }

  async function runTurn(turnReq, callbacks = {}) {
    if (activeTurn) {
      throw new Error("Codex live session already has an active turn");
    }
    await ensureReady();

    if (turnReq.permission_mode) {
      currentPerm = normalizePermissionMode(turnReq.permission_mode, currentPerm);
    }
    if (turnReq.model) currentModel = turnReq.model;
    if (turnReq.reasoning_effort) currentEffort = turnReq.reasoning_effort;

    const permCfg = mapCodexPermissionPolicy(currentPerm);

    // Build prompt input array; prepend role/system_prompt if overridden after initial thread setup
    const turnRoleKey = `${turnReq.role || ""}\0${turnReq.system_prompt || ""}`;
    const shouldPrependRole =
      !initialApplied || (turnRoleKey !== "\0" && turnRoleKey !== initialRoleKey);
    let textBody = shouldPrependRole
      ? composePromptWithRole(turnReq.prompt, {
          role: turnReq.role,
          system_prompt: turnReq.system_prompt,
        })
      : String(turnReq.prompt ?? "");

    const input = [];
    const imageFiles = [];
    const nonImageFiles = [];
    if (Array.isArray(turnReq.files)) {
      for (const f of turnReq.files) {
        if (isImageFile(f)) imageFiles.push(f);
        else nonImageFiles.push(f);
      }
    }
    if (nonImageFiles.length > 0) {
      textBody += `\n\nAttached reference file paths:\n${nonImageFiles.map((f) => `- ${f}`).join("\n")}`;
    }
    input.push({ type: "text", text: textBody });
    for (const img of imageFiles) {
      input.push({ type: "localImage", path: img });
    }

    let outputSchema = turnReq.output_schema;
    if (typeof outputSchema === "string") {
      try {
        outputSchema = JSON.parse(outputSchema);
      } catch {
        // leave as-is if non-JSON
      }
    }

    let resolveCompleted;
    let rejectCompleted;
    const completedPromise = new Promise((resolve, reject) => {
      resolveCompleted = resolve;
      rejectCompleted = reject;
    });

    const turnState = {
      turnId: null,
      callbacks,
      streamedText: "",
      lastAgentText: "",
      agentMessages: [],
      finalAnswerMessages: [],
      reasoningParts: [],
      liveReasoning: "",
      events: [],
      errors: [],
      usage: null,
      resolveCompleted,
      rejectCompleted,
      emitLive() {
        const text =
          turnState.finalAnswerMessages[turnState.finalAnswerMessages.length - 1] ||
          turnState.lastAgentText ||
          turnState.streamedText;
        const reasoning = turnState.reasoningParts.join("\n\n").trim() || turnState.liveReasoning;
        callbacks.onLiveUpdate?.({
          text,
          reasoning,
          events: turnState.events,
          sessionId: threadId,
        });
      },
    };
    activeTurn = turnState;

    try {
      callbacks.onSessionId?.(threadId);
      const startParams = {
        threadId,
        input,
        cwd: turnReq.cwd || cwd,
        ...(currentModel ? { model: currentModel } : {}),
        ...(currentEffort ? { effort: currentEffort } : {}),
        approvalPolicy: permCfg.approvalPolicy,
        ...(permCfg.approvalsReviewer ? { approvalsReviewer: permCfg.approvalsReviewer } : {}),
        sandboxPolicy: permCfg.sandboxPolicy,
        ...(outputSchema ? { outputSchema } : {}),
      };
      const startRes = await transport.sendRequest("turn/start", startParams);
      const startTid = startRes?.turn?.id || startRes?.turnId || null;
      if (startTid && !turnState.turnId) {
        turnState.turnId = startTid;
        callbacks.onTurnStarted?.(startTid);
      }

      const completedTurn = await completedPromise;
      const turnStatus = completedTurn?.status || "completed";
      const turnErr =
        completedTurn?.error?.message ||
        (typeof completedTurn?.error === "string" ? completedTurn.error : null);
      if (turnErr) turnState.errors.push(turnErr);

      const finalText = (
        turnState.finalAnswerMessages[turnState.finalAnswerMessages.length - 1] ||
        turnState.agentMessages[turnState.agentMessages.length - 1] ||
        turnState.lastAgentText ||
        turnState.streamedText ||
        ""
      ).trim();

      const reasoning = (
        turnState.reasoningParts.join("\n\n").trim() || turnState.liveReasoning.trim()
      );

      let mappedStatus = "completed";
      let stopReason = "EndTurn";
      if (turnStatus === "interrupted") {
        mappedStatus = "interrupted";
        stopReason = "Interrupted";
      } else if (turnStatus === "failed") {
        mappedStatus = "failed";
        stopReason = "Error";
      }

      const fatalError =
        mappedStatus === "failed"
          ? turnState.errors.join("\n") || "Turn failed"
          : mappedStatus === "interrupted"
          ? "Turn interrupted"
          : null;

      return {
        text: finalText,
        reasoning,
        sessionId: threadId,
        usage: turnState.usage,
        stopReason,
        status: mappedStatus,
        error: fatalError,
        events: turnState.events,
      };
    } finally {
      activeTurn = null;
      pendingInput = null;
    }
  }

  async function steer(text) {
    if (!activeTurn || !activeTurn.turnId) {
      throw new Error("No active Codex turn to steer");
    }
    await transport.sendRequest("turn/steer", {
      threadId,
      expectedTurnId: activeTurn.turnId,
      input: [{ type: "text", text: String(text ?? "") }],
    });
    return { delivered: true, method: "turn/steer" };
  }

  async function answerInput(promptText, structuredAnswers = null) {
    if (!pendingInput) {
      throw new Error("Codex session is not currently awaiting user input");
    }
    const target = pendingInput;
    const answers = {};
    if (structuredAnswers && typeof structuredAnswers === "object" && Object.keys(structuredAnswers).length > 0) {
      for (const [k, v] of Object.entries(structuredAnswers)) {
        if (v && Array.isArray(v.answers)) {
          answers[k] = { answers: v.answers.map(String) };
        } else if (Array.isArray(v)) {
          answers[k] = { answers: v.map(String) };
        } else {
          answers[k] = { answers: [String(v ?? "")] };
        }
      }
    } else if (target.questions.length > 0) {
      for (const q of target.questions) {
        answers[q.id || "answer"] = { answers: [String(promptText ?? "")] };
      }
    } else {
      answers.default = { answers: [String(promptText ?? "")] };
    }

    pendingInput = null;
    transport.sendResponse(target.rpcId, { answers });
    activeTurn?.callbacks?.onInputResolved?.();
    return { answered: true };
  }

  async function interrupt() {
    if (pendingInput) {
      const target = pendingInput;
      pendingInput = null;
      transport.sendError(target.rpcId, -32000, "Interrupted by caller");
    }
    if (activeTurn && activeTurn.turnId && threadId) {
      await transport.sendRequest("turn/interrupt", {
        threadId,
        turnId: activeTurn.turnId,
      });
      return { interrupted: true };
    }
    return { interrupted: false };
  }

  return {
    backend: "codex",
    cwd,
    get sessionId() {
      return threadId;
    },
    get pid() {
      return transport.pid;
    },
    get child() {
      return transport.child;
    },
    get stderrTail() {
      return transport.stderrTail;
    },
    isOpen: () => transport.isOpen(),
    ensureReady,
    runTurn,
    steer,
    answerInput,
    interrupt,
    close: (reason) => transport.close(reason),
  };
}

function formatAcpToolSummary(u) {
  const name = String(u.title || u.toolName || u.tool || u.kind || "tool").trim();
  const inputObj = u.rawInput && typeof u.rawInput === "object" ? u.rawInput : null;
  let detail = "";
  if (inputObj) {
    const raw =
      inputObj.filePath ??
      inputObj.path ??
      inputObj.file_path ??
      inputObj.target_file ??
      inputObj.command ??
      inputObj.pattern ??
      inputObj.query;
    if (typeof raw === "string" && raw.trim()) {
      const s = raw.trim();
      const hasPathKey = Boolean(
        inputObj.filePath || inputObj.path || inputObj.file_path || inputObj.target_file
      );
      detail = (hasPathKey && s.includes("/") && s.length > 50 ? path.basename(s) : s).slice(0, 120);
    }
  }
  return (detail && !name.includes(detail) ? `${name}: ${detail}` : name).slice(0, 180);
}

function isMutatingToolCall(toolCall = {}) {
  const kind = String(toolCall.kind || "").toLowerCase();
  if (["edit", "delete", "execute", "write", "shell"].includes(kind)) return true;
  if (kind === "read" || kind === "search" || kind === "fetch") return false;
  const title = String(toolCall.title || toolCall.toolName || "").toLowerCase();
  return /\b(write|edit|delete|remove|bash|shell|exec|terminal|replace|patch|create|mkdir|rm|mv)\b/.test(
    title
  );
}

/**
 * Persistent bidirectional ACP session for `opencode acp` and `grok agent stdio`.
 */
export function createAcpLiveSession({
  flavor,
  bin,
  args = [],
  cwd,
  env,
  model = null,
  reasoning_effort = null,
  permission_mode = "auto_approve",
  session_id = null,
  fork = false,
  cleanupPaths = [],
}) {
  const transport = new JsonRpcStdioTransport({
    bin,
    args,
    cwd,
    env,
    omitJsonRpcField: false,
    cleanupPaths,
  });

  let readyPromise = null;
  let sessionId = session_id || null;
  let currentPerm = normalizePermissionMode(permission_mode, "auto_approve");
  let currentModel = null;
  let currentEffort = null;
  let currentMode = null;
  let advertisedConfigIds = new Set();

  let activeTurn = null;

  transport.setServerRequestHandler(async (msg) => {
    if (msg.method === "session/request_permission") {
      const options = Array.isArray(msg.params?.options) ? msg.params.options : [];
      if (options.length === 0) {
        transport.sendResponse(msg.id, { outcome: { outcome: "cancelled" } });
        return;
      }
      const denyNeeded =
        currentPerm === "read_only" && isMutatingToolCall(msg.params?.toolCall || {});
      let chosen;
      if (denyNeeded) {
        chosen =
          options.find((o) => /reject|deny/i.test(String(o.kind || o.optionId || ""))) ||
          options[options.length - 1];
      } else {
        chosen =
          options.find((o) => o.kind === "allow_always" || o.optionId === "allow_always") ||
          options.find((o) => o.kind === "allow_once" || o.optionId === "allow_once") ||
          options.find((o) => /allow/i.test(String(o.kind || o.optionId || ""))) ||
          options[0];
      }
      transport.sendResponse(msg.id, {
        outcome: { outcome: "selected", optionId: chosen.optionId },
      });
      return;
    }

    transport.sendError(msg.id, -32601, `Unsupported ACP server request: ${msg.method}`);
  });

  transport.onNotification((msg) => {
    if (!activeTurn || msg.method !== "session/update") return;
    const u = msg.params?.update || {};
    const turn = activeTurn;
    const kind = u.sessionUpdate;

    if (kind === "agent_message_chunk") {
      const txt = typeof u.content?.text === "string" ? u.content.text : "";
      if (txt) {
        if (turn.needsSeparator && turn.textChunks.length > 0) {
          const prev = turn.textChunks[turn.textChunks.length - 1];
          if (!/\s$/.test(prev) && !/^\s/.test(txt)) {
            turn.textChunks.push("\n\n");
            turn.liveText = appendRollingTail(turn.liveText, "\n\n", 4096);
          }
        }
        turn.needsSeparator = false;
        turn.textChunks.push(txt);
        turn.liveText = appendRollingTail(turn.liveText, txt, 4096);
        turn.emitLive();
      }
      return;
    }

    if (kind === "agent_thought_chunk") {
      const txt = typeof u.content?.text === "string" ? u.content.text : "";
      if (txt) {
        if (turn.textChunks.length > 0) turn.needsSeparator = true;
        turn.thoughtChunks.push(txt);
        turn.liveReasoning = appendRollingTail(turn.liveReasoning, txt, 4096);
        turn.emitLive();
      }
      return;
    }

    if (kind === "tool_call" || kind === "tool_call_update") {
      if (turn.textChunks.length > 0) turn.needsSeparator = true;
      const status = String(u.status || "").toLowerCase();
      if (kind === "tool_call" || status === "failed" || status === "error") {
        const summary = formatAcpToolSummary(u);
        pushBoundedEvent(turn.events, {
          type: kind,
          summary:
            status === "failed" || status === "error" ? `${summary} (${status})`.slice(0, 180) : summary,
          timestamp: new Date().toISOString(),
        });
        turn.emitLive();
      }
      return;
    }

    if (kind === "usage_update") {
      turn.usage = {
        ...(turn.usage || {}),
        ...(u.used !== undefined ? { total_tokens: u.used } : {}),
        ...(u.size !== undefined ? { context_window: u.size } : {}),
        ...(u.cost?.amount !== undefined ? { cost: u.cost.amount } : {}),
      };
    }
  });

  function normalizeModelAndEffort(rawModel, rawEffort) {
    let nextModel = rawModel || null;
    let nextEffort = rawEffort || null;
    if (flavor === "opencode" && nextModel && String(nextModel).includes("#")) {
      const hashIdx = String(nextModel).indexOf("#");
      if (!nextEffort) nextEffort = String(nextModel).slice(hashIdx + 1);
      nextModel = String(nextModel).slice(0, hashIdx);
    }
    return { nextModel, nextEffort };
  }

  async function setConfigSafe(configId, value) {
    if (!value) return;
    try {
      await transport.sendRequest("session/set_config_option", {
        sessionId,
        configId,
        value: String(value),
      });
    } catch {
      // Some models/ACP providers do not advertise every config option; keep going cleanly
    }
  }

  async function applyConfig({ model: m, reasoning_effort: e, permission_mode: p }) {
    const { nextModel, nextEffort } = normalizeModelAndEffort(m, e);
    if (nextModel && nextModel !== currentModel) {
      await setConfigSafe("model", nextModel);
      currentModel = nextModel;
    }
    const effortConfigId = flavor === "grok" ? "reasoning_effort" : "effort";
    if (nextEffort && nextEffort !== currentEffort) {
      await setConfigSafe(effortConfigId, nextEffort);
      currentEffort = nextEffort;
    }
    if (flavor === "opencode") {
      const nextPerm = p ? normalizePermissionMode(p, currentPerm) : currentPerm;
      currentPerm = nextPerm;
      const desiredMode = nextPerm === "read_only" ? "plan" : "build";
      if (desiredMode !== currentMode && (advertisedConfigIds.size === 0 || advertisedConfigIds.has("mode"))) {
        await setConfigSafe("mode", desiredMode);
        currentMode = desiredMode;
      }
    } else if (p) {
      currentPerm = normalizePermissionMode(p, currentPerm);
    }
  }

  async function ensureReady() {
    if (readyPromise) return readyPromise;
    readyPromise = (async () => {
      await transport.sendRequest("initialize", {
        protocolVersion: 1,
        clientCapabilities: {},
        clientInfo: { name: "agent-connect", version: "0.1.0" },
      });

      let res;
      if (session_id && fork && flavor === "opencode") {
        res = await transport.sendRequest("session/fork", {
          sessionId: session_id,
          cwd,
          mcpServers: [],
        });
      } else if (session_id) {
        try {
          res = await transport.sendRequest("session/resume", {
            sessionId: session_id,
            cwd,
            mcpServers: [],
          });
        } catch {
          res = await transport.sendRequest("session/load", {
            sessionId: session_id,
            cwd,
            mcpServers: [],
          });
        }
      } else {
        res = await transport.sendRequest("session/new", {
          cwd,
          mcpServers: [],
        });
      }

      sessionId = res?.sessionId || session_id;
      if (Array.isArray(res?.configOptions)) {
        advertisedConfigIds = new Set(res.configOptions.map((c) => c.id).filter(Boolean));
        for (const c of res.configOptions) {
          if (c.id === "model" && c.currentValue) currentModel = c.currentValue;
          if ((c.id === "effort" || c.id === "reasoning_effort") && c.currentValue) {
            currentEffort = c.currentValue;
          }
          if (c.id === "mode" && c.currentValue) currentMode = c.currentValue;
        }
      }

      await applyConfig({
        model,
        reasoning_effort,
        permission_mode: currentPerm,
      });
      return sessionId;
    })().catch((err) => {
      readyPromise = null;
      throw err;
    });
    return readyPromise;
  }

  async function runTurn(turnReq, callbacks = {}) {
    if (activeTurn) {
      throw new Error(`${flavor} live session already has an active turn`);
    }
    await ensureReady();
    await applyConfig({
      model: turnReq.model,
      reasoning_effort: turnReq.reasoning_effort,
      permission_mode: turnReq.permission_mode,
    });

    let promptBody = composePromptWithRole(turnReq.prompt, {
      role: turnReq.role,
      system_prompt: turnReq.system_prompt,
    });
    if (Array.isArray(turnReq.files) && turnReq.files.length > 0) {
      promptBody += `\n\nReferenced files:\n${turnReq.files.map((f) => `- ${f}`).join("\n")}`;
    }
    if (turnReq.output_schema) {
      const schemaStr =
        typeof turnReq.output_schema === "string"
          ? turnReq.output_schema
          : JSON.stringify(turnReq.output_schema, null, 2);
      promptBody += `\n\nYou MUST respond with valid JSON matching this JSON Schema:\n${schemaStr}`;
    }

    const turnState = {
      callbacks,
      textChunks: [],
      thoughtChunks: [],
      events: [],
      needsSeparator: false,
      liveText: "",
      liveReasoning: "",
      usage: null,
      emitLive() {
        callbacks.onLiveUpdate?.({
          text: turnState.liveText.trim(),
          reasoning: turnState.liveReasoning.trim(),
          events: turnState.events,
          sessionId,
        });
      },
    };
    activeTurn = turnState;

    try {
      callbacks.onSessionId?.(sessionId);
      const res = await transport.sendRequest("session/prompt", {
        sessionId,
        prompt: [{ type: "text", text: promptBody }],
      });

      const stopReason = res?.stopReason || "end_turn";
      const resUsage = res?.usage || res?._meta?.usage || null;
      const mergedUsage =
        resUsage || turnState.usage
          ? { ...(turnState.usage || {}), ...(resUsage || {}) }
          : null;
      const isInterrupted = /cancel/i.test(stopReason);

      return {
        text: turnState.textChunks.join("").trim(),
        reasoning: turnState.thoughtChunks.join("").trim(),
        sessionId,
        usage: mergedUsage,
        stopReason,
        status: isInterrupted ? "interrupted" : "completed",
        error: isInterrupted ? "Turn interrupted" : null,
        events: turnState.events,
      };
    } finally {
      activeTurn = null;
    }
  }

  async function steer(text) {
    if (!activeTurn || !sessionId) {
      throw new Error(`No active ${flavor} turn to steer`);
    }
    if (flavor === "opencode") {
      await transport.sendRequest("_session/steering", {
        sessionId,
        prompt: [{ type: "text", text: String(text ?? "") }],
      });
      return { delivered: true, method: "_session/steering" };
    }
    if (flavor === "grok") {
      await transport.sendRequest("_x.ai/interject", {
        sessionId,
        text: String(text ?? ""),
      });
      return { delivered: true, method: "_x.ai/interject" };
    }
    throw new Error(`Steering unsupported for ACP flavor: ${flavor}`);
  }

  async function interrupt() {
    if (activeTurn && sessionId) {
      transport.sendNotification("session/cancel", { sessionId });
      return { interrupted: true };
    }
    return { interrupted: false };
  }

  return {
    backend: flavor,
    cwd,
    get sessionId() {
      return sessionId;
    },
    get pid() {
      return transport.pid;
    },
    get child() {
      return transport.child;
    },
    get stderrTail() {
      return transport.stderrTail;
    },
    isOpen: () => transport.isOpen(),
    ensureReady,
    runTurn,
    steer,
    interrupt,
    close: (reason) => transport.close(reason),
  };
}

/**
 * Manage warm persistent live sessions per agent_id with unref'd idle eviction.
 */
export function createLiveSessionPool({ idleMs = 900000 } = {}) {
  const entries = new Map(); // agent_id -> { session, cancelIdleTimer }

  function clearIdleTimer(entry) {
    if (entry?.cancelIdleTimer) {
      entry.cancelIdleTimer();
      entry.cancelIdleTimer = null;
    }
  }

  function set(agentId, session) {
    const prev = entries.get(agentId);
    if (prev && prev.session !== session) {
      clearIdleTimer(prev);
      prev.session.close("Replaced by new live session").catch(() => {});
    }
    entries.set(agentId, { session, cancelIdleTimer: null });
  }

  function get(agentId) {
    const entry = entries.get(agentId);
    if (!entry) return null;
    if (!entry.session.isOpen()) {
      clearIdleTimer(entry);
      entries.delete(agentId);
      return null;
    }
    return entry.session;
  }

  function markBusy(agentId) {
    const entry = entries.get(agentId);
    if (entry) clearIdleTimer(entry);
  }

  function markIdle(agentId) {
    const entry = entries.get(agentId);
    if (!entry) return;
    clearIdleTimer(entry);
    if (!entry.session.isOpen()) {
      entries.delete(agentId);
      return;
    }
    if (idleMs > 0) {
      entry.cancelIdleTimer = scheduleLongTimeout(() => {
        close(agentId, `Idle live session closed after ${idleMs}ms`).catch(() => {});
      }, idleMs);
    }
  }

  async function close(agentId, reason = "Session closed") {
    const entry = entries.get(agentId);
    if (!entry) return false;
    clearIdleTimer(entry);
    entries.delete(agentId);
    await entry.session.close(reason);
    return true;
  }

  function closeAll(reason = "Bridge shutting down") {
    for (const [id, entry] of entries.entries()) {
      clearIdleTimer(entry);
      entries.delete(id);
      entry.session.close(reason).catch(() => {});
    }
  }

  return {
    set,
    get,
    markBusy,
    markIdle,
    close,
    closeAll,
    hasOpen: (agentId) => Boolean(get(agentId)),
  };
}
