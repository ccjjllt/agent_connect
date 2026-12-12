import { spawn } from "node:child_process";
import fs from "node:fs";
import readline from "node:readline";
import { cleanupPaths, normalizePermissionMode } from "../backends/base.mjs";
import { resolveCwd } from "../utils/paths.mjs";
import { appendRollingTail, truncateText } from "../utils/text.mjs";
import { createWorktree, getWorktreeDiff, removeWorktree } from "./worktree.mjs";

export function createRunner({ registry, store, config }) {
  const activeProcesses = new Map(); // agent_id -> { child, cancel }

  function registerProcessHandlers() {
    const cleanup = () => {
      cleanupAllRunning();
    };
    process.once("SIGINT", cleanup);
    process.once("SIGTERM", cleanup);
    process.once("beforeExit", cleanup);
  }
  registerProcessHandlers();

  function cleanupAllRunning() {
    for (const [agentId, ctrl] of activeProcesses.entries()) {
      try {
        ctrl.cancel("Bridge process shutting down");
      } catch {
        // ignore
      }
      activeProcesses.delete(agentId);
    }
  }

  async function executeTurn(record, req, { isResume = false } = {}) {
    const backend = registry.getBackend(record.backend);
    const timeoutMs =
      req.timeout_ms !== undefined && req.timeout_ms !== null
        ? Number(req.timeout_ms)
        : config.defaultTimeoutMs || 300000;

    let inv;
    try {
      inv = await backend.buildInvocation(
        {
          ...req,
          cwd: record.worktree?.path || record.cwd,
          model: req.model || record.model,
          reasoning_effort: req.reasoning_effort || record.reasoning_effort,
          agent_profile: req.agent_profile || record.agent_profile,
          permission_mode: normalizePermissionMode(
            req.permission_mode || record.permission_mode,
            config.defaultPermissionMode || "workspace_write"
          ),
          session_id: isResume ? req.session_id || record.session_id : undefined,
        },
        { config }
      );
    } catch (err) {
      const finishedAt = new Date().toISOString();
      store.update(record.agent_id, {
        status: "failed",
        finished_at: finishedAt,
        duration_ms: Date.now() - Date.parse(record.started_at),
        error: err.message,
      });
      return store.get(record.agent_id);
    }

    const parser = backend.createOutputParser({ parserMode: inv.parserMode });
    const startedMs = Date.now();

    return new Promise((resolve) => {
      let stdoutFull = "";
      let stderrTail = "";
      let settled = false;
      let cancelledReason = null;
      let timedOut = false;
      let timeoutTimer = null;
      let killTimer = null;

      let child;
      try {
        child = spawn(inv.bin, inv.args, {
          cwd: inv.cwd,
          env: inv.env,
          stdio: ["pipe", "pipe", "pipe"],
        });
      } catch (err) {
        cleanupPaths(inv.cleanupPaths);
        store.update(record.agent_id, {
          status: "failed",
          finished_at: new Date().toISOString(),
          duration_ms: Date.now() - startedMs,
          error: `Failed to spawn ${inv.bin}: ${err.message}`,
        });
        resolve(store.get(record.agent_id));
        return;
      }

      const cancel = (reason = "Cancelled by caller") => {
        if (settled) return;
        cancelledReason = reason;
        try {
          child.kill("SIGTERM");
        } catch {
          // ignore
        }
        killTimer = setTimeout(() => {
          try {
            child.kill("SIGKILL");
          } catch {
            // ignore
          }
        }, 4000);
        killTimer.unref();
      };

      activeProcesses.set(record.agent_id, { child, cancel });
      store.setControl(record.agent_id, { cancel, child });

      if (timeoutMs > 0) {
        timeoutTimer = setTimeout(() => {
          timedOut = true;
          cancel(`Timed out after ${timeoutMs}ms`);
        }, timeoutMs);
        timeoutTimer.unref();
      }

      const rl = readline.createInterface({
        input: child.stdout,
        crlfDelay: Infinity,
      });

      rl.on("line", (line) => {
        stdoutFull += line + "\n";
        if (stdoutFull.length > 512_000) {
          stdoutFull = stdoutFull.slice(stdoutFull.length - 512_000);
        }
        parser.feedLine(line);
        const liveSession = parser.getLiveSessionId?.();
        if (liveSession && liveSession !== record.session_id) {
          record.session_id = liveSession;
        }
        const liveEvents = parser.getLiveEvents?.();
        if (Array.isArray(liveEvents)) {
          record.events = liveEvents.slice(-1 * (config.maxEventBuffer || 200));
        }
      });

      child.stderr.on("data", (chunk) => {
        stderrTail = appendRollingTail(stderrTail, chunk.toString("utf8"), 65536);
        record.stderr_tail = stderrTail;
      });

      const finalizeProcess = async (code, spawnErr = null) => {
        if (settled) return;
        settled = true;
        if (timeoutTimer) clearTimeout(timeoutTimer);
        if (killTimer) clearTimeout(killTimer);
        activeProcesses.delete(record.agent_id);
        try {
          rl.close();
        } catch {
          // ignore
        }

        let outputFileText = "";
        if (inv.outputFilePath && fs.existsSync(inv.outputFilePath)) {
          try {
            outputFileText = fs.readFileSync(inv.outputFilePath, "utf8");
          } catch {
            // ignore
          }
        }
        cleanupPaths(inv.cleanupPaths);

        const parsed = parser.finalize({
          stdout: stdoutFull,
          stderr: stderrTail,
          exitCode: code,
          outputFileText,
        });

        let status = "completed";
        let errorMsg = parsed.error || null;
        if (timedOut) {
          status = "timed_out";
          errorMsg = `Agent timed out after ${timeoutMs}ms`;
        } else if (cancelledReason) {
          status = "cancelled";
          errorMsg = cancelledReason;
        } else if (spawnErr) {
          status = "failed";
          errorMsg = spawnErr.message;
        } else if (code !== 0) {
          status = "failed";
          errorMsg = errorMsg || stderrTail.trim() || `Process exited with code ${code}`;
        }

        let gitSummary = record.git_summary || null;
        if (record.worktree?.path) {
          try {
            gitSummary = await getWorktreeDiff(record.worktree.path, {
              includePatch: false,
            });
          } catch {
            // ignore
          }
        }

        const finishedAt = new Date().toISOString();
        const durationMs = Date.now() - startedMs;
        const turnEntry = {
          turn: (record.turns?.length || 0) + 1,
          prompt: truncateText(String(req.prompt ?? ""), 2000),
          response: truncateText(parsed.text || "", 8000),
          model: req.model || record.model,
          reasoning_effort: req.reasoning_effort || record.reasoning_effort,
          status,
          duration_ms: durationMs,
          timestamp: finishedAt,
        };
        const nextTurns = [...(record.turns || []), turnEntry];

        store.update(record.agent_id, {
          status,
          session_id: parsed.sessionId || record.session_id,
          finished_at: finishedAt,
          duration_ms: durationMs,
          exit_code: code,
          output_text: parsed.text || "",
          reasoning_summary: parsed.reasoning || "",
          usage: parsed.usage || record.usage,
          error: errorMsg,
          stderr_tail: stderrTail,
          events: parsed.events || record.events,
          turns: nextTurns,
          git_summary: gitSummary,
        });

        resolve(store.get(record.agent_id));
      };

      child.on("error", (err) => {
        finalizeProcess(null, err);
      });

      child.on("close", (code) => {
        finalizeProcess(code, null);
      });

      if (inv.stdinText !== null && inv.stdinText !== undefined) {
        child.stdin.write(inv.stdinText);
      }
      child.stdin.end();
    });
  }

  async function prepareAgentRecord(req) {
    const backendId = registry.normalizeId(req.backend);
    // Validate backend exists early
    registry.getBackend(backendId);

    const resolvedCwd = resolveCwd(req.cwd);
    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "workspace_write"
    );

    let worktree = null;
    if (req.worktree) {
      worktree = await createWorktree(resolvedCwd, req.name || req.role || backendId);
    }

    return store.createRecord({
      name: req.name,
      role: req.role,
      tags: req.tags,
      backend: backendId,
      model: req.model || config?.backends?.[backendId]?.defaultModel || null,
      reasoning_effort: req.reasoning_effort || null,
      agent_profile: req.agent_profile || null,
      permission_mode: perm,
      cwd: resolvedCwd,
      worktree,
      session_id: req.named_session_id || null,
      status: "running",
    });
  }

  async function runAgent(req) {
    const record = await prepareAgentRecord(req);
    const completed = await executeTurn(record, req, { isResume: false });
    return store.summarize(completed, {
      maxOutputChars: req.max_output_chars || config.maxResponseChars,
      includeEvents: Boolean(req.include_events),
      includeTurns: Boolean(req.include_turns),
    });
  }

  async function spawnAgent(req) {
    const record = await prepareAgentRecord(req);
    // Launch execution asynchronously without awaiting completion
    const executionPromise = executeTurn(record, req, { isResume: false });
    executionPromise.catch(() => {
      // Errors are persisted inside the store record
    });
    return {
      agent_id: record.agent_id,
      name: record.name,
      role: record.role,
      backend: record.backend,
      model: record.model,
      reasoning_effort: record.reasoning_effort,
      permission_mode: record.permission_mode,
      cwd: record.cwd,
      worktree: record.worktree,
      status: record.status,
      created_at: record.created_at,
    };
  }

  async function sendToAgent(req) {
    let sourceRecord = null;
    if (req.agent_id) {
      sourceRecord = store.get(req.agent_id);
      if (!sourceRecord) {
        throw new Error(`Agent not found: ${req.agent_id}`);
      }
      if (sourceRecord.status === "running") {
        throw new Error(`Agent ${req.agent_id} is currently running; wait or cancel before sending.`);
      }
    }

    const backendId = registry.normalizeId(req.backend || sourceRecord?.backend);
    if (!backendId) {
      throw new Error("Either agent_id or backend + session_id must be provided.");
    }
    const sessionId = req.session_id || sourceRecord?.session_id;
    if (!sessionId) {
      throw new Error(
        `No session_id recorded for agent ${req.agent_id || "(unknown)"} on backend ${backendId}. Cannot resume.`
      );
    }

    const cwd = req.cwd ? resolveCwd(req.cwd) : sourceRecord?.cwd || process.cwd();
    const isFork = Boolean(req.fork);
    let targetRecord;

    if (isFork || !sourceRecord) {
      let worktree = null;
      if (req.worktree) {
        worktree = await createWorktree(cwd, req.name || sourceRecord?.name || backendId);
      } else if (!isFork && sourceRecord?.worktree) {
        worktree = sourceRecord.worktree;
      }

      targetRecord = store.createRecord({
        name: req.name || (sourceRecord ? `${sourceRecord.name}-fork` : undefined),
        role: req.role || sourceRecord?.role,
        tags: req.tags || sourceRecord?.tags || [],
        backend: backendId,
        model: req.model || sourceRecord?.model || null,
        reasoning_effort: req.reasoning_effort || sourceRecord?.reasoning_effort || null,
        agent_profile: req.agent_profile || sourceRecord?.agent_profile || null,
        permission_mode: normalizePermissionMode(
          req.permission_mode || sourceRecord?.permission_mode,
          config.defaultPermissionMode || "workspace_write"
        ),
        cwd,
        worktree,
        session_id: isFork ? null : sessionId,
        status: "running",
      });
    } else {
      targetRecord = store.update(sourceRecord.agent_id, {
        status: "running",
        started_at: new Date().toISOString(),
        finished_at: null,
        error: null,
        model: req.model || sourceRecord.model,
        reasoning_effort: req.reasoning_effort || sourceRecord.reasoning_effort,
        permission_mode: normalizePermissionMode(
          req.permission_mode || sourceRecord.permission_mode,
          config.defaultPermissionMode || "workspace_write"
        ),
      });
    }

    const turnReq = {
      ...req,
      session_id: sessionId,
      fork: isFork,
      cwd,
    };

    if (req.wait === false) {
      const execPromise = executeTurn(targetRecord, turnReq, { isResume: true });
      execPromise.catch(() => {});
      return {
        agent_id: targetRecord.agent_id,
        name: targetRecord.name,
        backend: targetRecord.backend,
        model: targetRecord.model,
        session_id: sessionId,
        forked: isFork,
        status: "running",
      };
    }

    const completed = await executeTurn(targetRecord, turnReq, { isResume: true });
    return store.summarize(completed, {
      maxOutputChars: req.max_output_chars || config.maxResponseChars,
      includeEvents: Boolean(req.include_events),
      includeTurns: Boolean(req.include_turns),
    });
  }

  function cancelAgent(agentId, reason = "Cancelled by user") {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    const ctrl = activeProcesses.get(agentId) || store.getControl(agentId);
    if (!ctrl || rec.status !== "running") {
      return {
        agent_id: agentId,
        cancelled: false,
        status: rec.status,
        note: "Agent is not currently running",
      };
    }
    ctrl.cancel(reason);
    return {
      agent_id: agentId,
      cancelled: true,
      status: "cancelling",
    };
  }

  async function cleanupWorktreeForAgent(agentId, { deleteBranch = false } = {}) {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    if (!rec.worktree?.path) {
      return { agent_id: agentId, cleaned: false, note: "Agent does not have a worktree" };
    }
    const res = await removeWorktree(rec.worktree.repoRoot, rec.worktree.path, {
      deleteBranch,
      branch: rec.worktree.branch,
    });
    store.update(agentId, { worktree: null });
    store.saveNow();
    return { agent_id: agentId, cleaned: res.removedWorktree, ...res };
  }

  return {
    runAgent,
    spawnAgent,
    sendToAgent,
    cancelAgent,
    cleanupWorktreeForAgent,
    cleanupAllRunning,
  };
}
