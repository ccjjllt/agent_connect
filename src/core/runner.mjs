import { spawn } from "node:child_process";
import fs from "node:fs";
import readline from "node:readline";
import { cleanupPaths, normalizePermissionMode } from "../backends/base.mjs";
import { resolveTimeoutMs, scheduleLongTimeout } from "../utils/exec.mjs";
import { resolveCwd } from "../utils/paths.mjs";
import { appendRollingTail, parseContextWindow, truncateText } from "../utils/text.mjs";
import { createWorktree, getWorktreeDiff, removeWorktree } from "./worktree.mjs";

const runnerCleanupCallbacks = new Set();
let beforeExitRegistered = false;

function registerRunnerCleanup(fn) {
  runnerCleanupCallbacks.add(fn);
  if (!beforeExitRegistered) {
    beforeExitRegistered = true;
    process.once("beforeExit", () => {
      for (const cb of runnerCleanupCallbacks) {
        try {
          cb();
        } catch {
          // ignore
        }
      }
    });
  }
}

export function createRunner({ registry, store, config }) {
  const activeProcesses = new Map(); // agent_id -> { child, cancel }
  const activeSessions = new Set(); // "<backend>:<session_id>" guard for concurrent resume

  registerRunnerCleanup(() => {
    cleanupAllRunning();
  });

  function cleanupAllRunning() {
    for (const [agentId, ctrl] of activeProcesses.entries()) {
      try {
        ctrl.cancel("Bridge process shutting down");
      } catch {
        // ignore
      }
      activeProcesses.delete(agentId);
    }
    for (const rec of store.list({ status: "queued", limit: 0 })) {
      const ctrl = store.getControl(rec.agent_id);
      if (ctrl) {
        try {
          ctrl.cancel("Bridge process shutting down");
        } catch {
          // ignore
        }
      }
    }
  }

  async function executeTurn(record, req, { isResume = false, ownedSessionKey = null } = {}) {
    const backend = registry.getBackend(record.backend);
    const defaultTimeoutMs = resolveTimeoutMs(config.defaultTimeoutMs, 0);
    const timeoutMs = resolveTimeoutMs(req.timeout_ms, defaultTimeoutMs);
    let trackedSessionKey = ownedSessionKey || null;
    const releaseSessionKey = () => {
      if (trackedSessionKey) {
        activeSessions.delete(trackedSessionKey);
        trackedSessionKey = null;
      }
    };

    let cancelledBeforeSpawn = false;
    let preSpawnCancelReason = null;
    const preSpawnCancel = (reason = "Cancelled by caller") => {
      cancelledBeforeSpawn = true;
      preSpawnCancelReason = reason;
    };
    activeProcesses.set(record.agent_id, { child: null, cancel: preSpawnCancel });
    store.setControl(record.agent_id, { cancel: preSpawnCancel, child: null });

    let inv;
    try {
      inv = await backend.buildInvocation(
        {
          ...req,
          cwd: record.worktree?.path || record.cwd,
          model: req.model || record.model,
          reasoning_effort: req.reasoning_effort || record.reasoning_effort,
          context_window: req.context_window ?? record.context_window,
          agent_profile: req.agent_profile || record.agent_profile,
          permission_mode: normalizePermissionMode(
            req.permission_mode || record.permission_mode,
            config.defaultPermissionMode || "auto_approve"
          ),
          session_id: isResume ? req.session_id || record.session_id : undefined,
        },
        { config }
      );
    } catch (err) {
      activeProcesses.delete(record.agent_id);
      releaseSessionKey();
      const finishedAt = new Date().toISOString();
      store.update(record.agent_id, {
        status: cancelledBeforeSpawn ? "cancelled" : "failed",
        finished_at: finishedAt,
        duration_ms: Date.now() - Date.parse(record.started_at || record.created_at),
        error: cancelledBeforeSpawn ? preSpawnCancelReason || "Cancelled by caller" : err.message,
      });
      return store.get(record.agent_id);
    }

    if (cancelledBeforeSpawn) {
      cleanupPaths(inv.cleanupPaths);
      activeProcesses.delete(record.agent_id);
      releaseSessionKey();
      store.update(record.agent_id, {
        status: "cancelled",
        finished_at: new Date().toISOString(),
        duration_ms: Date.now() - Date.parse(record.started_at || record.created_at),
        error: preSpawnCancelReason || "Cancelled by caller",
      });
      return store.get(record.agent_id);
    }

    const parser = backend.createOutputParser({ parserMode: inv.parserMode });
    const startedMs = Date.now();
    if (!trackedSessionKey && !isResume && record.session_id) {
      const initialKey = `${record.backend}:${record.session_id}`;
      if (!activeSessions.has(initialKey)) {
        activeSessions.add(initialKey);
        trackedSessionKey = initialKey;
      }
    }

    return new Promise((resolve) => {
      let stdoutFull = "";
      let stderrTail = "";
      let settled = false;
      let cancelledReason = null;
      let timedOut = false;
      let cancelTimeoutTimer = () => {};
      let killTimer = null;

      let child;
      try {
        child = spawn(inv.bin, inv.args, {
          cwd: inv.cwd,
          env: inv.env,
          detached: process.platform !== "win32",
          stdio: ["pipe", "pipe", "pipe"],
        });
      } catch (err) {
        cleanupPaths(inv.cleanupPaths);
        activeProcesses.delete(record.agent_id);
        releaseSessionKey();
        store.update(record.agent_id, {
          status: "failed",
          finished_at: new Date().toISOString(),
          duration_ms: Date.now() - startedMs,
          error: `Failed to spawn ${inv.bin}: ${err.message}`,
        });
        resolve(store.get(record.agent_id));
        return;
      }

      const signalTree = (sig) => {
        try {
          if (process.platform !== "win32" && child.pid) {
            process.kill(-child.pid, sig);
            return;
          }
        } catch {
          // fallback to direct child signal
        }
        try {
          child.kill(sig);
        } catch {
          // ignore
        }
      };

      const cancel = (reason = "Cancelled by caller") => {
        if (settled || cancelledReason) return;
        cancelledReason = reason;
        signalTree("SIGTERM");
        killTimer = setTimeout(() => {
          signalTree("SIGKILL");
        }, 4000);
        killTimer.unref();
      };

      activeProcesses.set(record.agent_id, { child, cancel });
      store.setControl(record.agent_id, { cancel, child });
      store.update(record.agent_id, { host_pid: process.pid, child_pid: child.pid });

      if (timeoutMs > 0) {
        cancelTimeoutTimer = scheduleLongTimeout(() => {
          timedOut = true;
          cancel(`Timed out after ${timeoutMs}ms`);
        }, timeoutMs);
      }

      const rl = readline.createInterface({
        input: child.stdout,
        crlfDelay: Infinity,
      });

      let lastEventCount = 0;
      let lastEventTs = "";
      let lastLiveText = "";
      let lastLiveReasoning = "";

      rl.on("line", (line) => {
        stdoutFull += line + "\n";
        if (stdoutFull.length > 600_000) {
          stdoutFull = stdoutFull.slice(stdoutFull.length - 512_000);
        }
        parser.feedLine(line);
        let liveChanged = false;
        const liveSession = parser.getLiveSessionId?.();
        if (liveSession && liveSession !== record.session_id) {
          record.session_id = liveSession;
          if (!trackedSessionKey) {
            const newKey = `${record.backend}:${liveSession}`;
            if (!activeSessions.has(newKey)) {
              activeSessions.add(newKey);
              trackedSessionKey = newKey;
            }
          }
          liveChanged = true;
        }
        const liveEvents = parser.getLiveEvents?.();
        if (Array.isArray(liveEvents)) {
          const len = liveEvents.length;
          const tailTs = len > 0 ? String(liveEvents[len - 1]?.timestamp || "") : "";
          if (len !== lastEventCount || tailTs !== lastEventTs) {
            lastEventCount = len;
            lastEventTs = tailTs;
            record.events = liveEvents.slice(-1 * (config.maxEventBuffer || 200));
            liveChanged = true;
          }
        }
        const liveText = parser.getLiveText?.();
        if (typeof liveText === "string" && liveText && liveText !== lastLiveText) {
          lastLiveText = liveText;
          record.output_text = truncateText(liveText, config.maxResponseChars || 40000);
          liveChanged = true;
        }
        const liveReasoning = parser.getLiveReasoning?.();
        if (
          typeof liveReasoning === "string" &&
          liveReasoning &&
          liveReasoning !== lastLiveReasoning
        ) {
          lastLiveReasoning = liveReasoning;
          record.reasoning_summary = truncateText(liveReasoning, 4000);
          liveChanged = true;
        }
        if (liveChanged) {
          store.notifyLiveUpdate({ immediate: false });
        }
      });

      child.stderr.on("data", (chunk) => {
        stderrTail = appendRollingTail(stderrTail, chunk.toString("utf8"), 65536);
        record.stderr_tail = stderrTail;
        store.notifyLiveUpdate({ immediate: false });
      });

      const finalizeProcess = async (code, spawnErr = null, exitSignal = null) => {
        if (settled) return;
        settled = true;
        cancelTimeoutTimer();
        if (killTimer) clearTimeout(killTimer);
        activeProcesses.delete(record.agent_id);
        releaseSessionKey();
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
          errorMsg =
            errorMsg ||
            stderrTail.trim() ||
            (exitSignal
              ? `Process terminated by signal ${exitSignal}`
              : `Process exited with code ${code}`);
        } else if (parsed.error) {
          status = "failed";
        }

        const artifactPath = store.saveArtifact?.(record.agent_id, parsed.text || "") || null;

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
          child_pid: null,
          output_text: parsed.text || "",
          artifact_path: artifactPath,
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
        finalizeProcess(null, err, null);
      });

      child.on("close", (code, signal) => {
        finalizeProcess(code, null, signal);
      });

      child.stdin.on("error", () => {
        // Ignore EPIPE if child closes stdin early
      });
      if (inv.stdinText !== null && inv.stdinText !== undefined) {
        child.stdin.write(inv.stdinText);
      }
      child.stdin.end();
    });
  }

  async function prepareAgentRecord(req, { status = "running" } = {}) {
    const backendId = registry.normalizeId(req.backend);
    // Validate backend exists early
    registry.getBackend(backendId);

    const resolvedCwd = resolveCwd(req.cwd);
    const contextWindow = parseContextWindow(req.context_window);
    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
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
      context_window: contextWindow,
      agent_profile: req.agent_profile || null,
      permission_mode: perm,
      cwd: resolvedCwd,
      worktree,
      session_id: req.named_session_id || null,
      status,
    });
  }

  function makeHandle(record) {
    return {
      agent_id: record.agent_id,
      name: record.name,
      role: record.role,
      backend: record.backend,
      model: record.model,
      reasoning_effort: record.reasoning_effort,
      context_window: record.context_window ?? null,
      permission_mode: record.permission_mode,
      cwd: record.cwd,
      worktree: record.worktree,
      status: record.status,
      created_at: record.created_at,
    };
  }

  function formatWaitResult(rec, req, isTimeoutPending = false) {
    const maxOutputChars = resolveTimeoutMs(req.max_output_chars, config.maxResponseChars);
    const summary = store.summarize(rec, {
      maxOutputChars,
      includeEvents: Boolean(req.include_events),
      includeTurns: Boolean(req.include_turns),
    });
    if (isTimeoutPending) {
      return {
        ...summary,
        still_running: true,
        hint: "Agent is still actively running in the background with no execution timeout cap (returned early only to stay under the MCP RPC deadline). Call wait_agents with this agent_id to continue waiting until completion.",
      };
    }
    return summary;
  }

  async function waitWithAbort(agentId, req) {
    const waitTimeoutMs = resolveTimeoutMs(
      req.wait_timeout_ms,
      resolveTimeoutMs(config.defaultWaitTimeoutMs, 120000)
    );

    let abortHandler = null;
    if (req.signal) {
      if (req.signal.aborted) {
        cancelAgent(agentId, "Request aborted");
      } else {
        abortHandler = () => cancelAgent(agentId, "Request aborted");
        req.signal.addEventListener("abort", abortHandler, { once: true });
      }
    }

    try {
      const current = await store.waitForOne(agentId, waitTimeoutMs, req.signal);
      const stillActive = current.status === "running" || current.status === "queued";
      return formatWaitResult(current, req, stillActive);
    } finally {
      if (req.signal && abortHandler) {
        req.signal.removeEventListener("abort", abortHandler);
      }
    }
  }

  async function runAgent(req) {
    const record = await prepareAgentRecord(req, { status: "running" });
    const execPromise = executeTurn(record, req, { isResume: false });
    execPromise.catch(() => {
      // Errors are persisted inside the store record
    });

    return waitWithAbort(record.agent_id, req);
  }

  async function spawnAgent(req) {
    const record = await prepareAgentRecord(req, { status: "running" });
    const executionPromise = executeTurn(record, req, { isResume: false });
    executionPromise.catch(() => {
      // Errors are persisted inside the store record
    });
    return makeHandle(record);
  }

  /**
   * Prepare all task records immediately in "queued" state and drain them
   * asynchronously with bounded concurrency.
   */
  async function spawnBatch(tasks, { concurrency = 4, onItemDone } = {}) {
    const limit = Math.max(1, Number(concurrency) || 1);

    // Pre-validate every task before allocating any store records or git worktrees
    for (const task of tasks) {
      const backendId = registry.normalizeId(task.backend);
      registry.getBackend(backendId);
      resolveCwd(task.cwd);
      parseContextWindow(task.context_window);
    }

    const items = [];
    try {
      for (const task of tasks) {
        const record = await prepareAgentRecord(task, { status: "queued" });
        store.setControl(record.agent_id, {
          cancel: (reason = "Cancelled while queued") => {
            const cur = store.get(record.agent_id);
            if (!cur || cur.status !== "queued") return;
            store.update(record.agent_id, {
              status: "cancelled",
              finished_at: new Date().toISOString(),
              duration_ms: 0,
              error: reason,
            });
          },
          child: null,
        });
        items.push({ record, task });
      }
    } catch (err) {
      for (const item of items) {
        if (item.record.worktree?.path) {
          await removeWorktree(item.record.worktree.repoRoot, item.record.worktree.path, {
            deleteBranch: true,
            branch: item.record.worktree.branch,
          }).catch(() => {});
        }
        store.remove(item.record.agent_id);
      }
      throw err;
    }

    const allAgentIds = items.map((it) => it.record.agent_id);
    let nextIdx = 0;
    async function worker() {
      while (true) {
        const idx = nextIdx;
        nextIdx += 1;
        if (idx >= items.length) return;
        const { record, task } = items[idx];
        const latest = store.get(record.agent_id);
        if (!latest || latest.status !== "queued") {
          continue;
        }
        store.update(record.agent_id, {
          status: "running",
          started_at: new Date().toISOString(),
        });
        const finished = await executeTurn(latest, task, { isResume: false });
        if (onItemDone) {
          try {
            await onItemDone(finished, idx, allAgentIds);
          } catch {
            // ignore callback errors
          }
        }
      }
    }

    const workerCount = Math.min(limit, items.length);
    for (let i = 0; i < workerCount; i += 1) {
      worker().catch(() => {});
    }

    return items.map((it) => makeHandle(store.get(it.record.agent_id)));
  }

  async function sendToAgent(req) {
    let sourceRecord = null;
    if (req.agent_id) {
      sourceRecord = store.get(req.agent_id);
      if (!sourceRecord) {
        throw new Error(`Agent not found: ${req.agent_id}`);
      }
      if (sourceRecord.status === "running" || sourceRecord.status === "queued") {
        throw new Error(`Agent ${req.agent_id} is currently ${sourceRecord.status}; wait or cancel before sending.`);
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
    const nextContextWindow =
      req.context_window !== undefined
        ? parseContextWindow(req.context_window)
        : sourceRecord?.context_window ?? null;
    const isFork = Boolean(req.fork);
    const sessionKey = `${backendId}:${sessionId}`;
    if (!isFork && activeSessions.has(sessionKey)) {
      throw new Error(
        `Session ${sessionKey} already has an active turn in progress. Wait for completion or use fork: true.`
      );
    }
    if (!isFork) {
      activeSessions.add(sessionKey);
    }

    let targetRecord;
    try {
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
          context_window: nextContextWindow,
          agent_profile: req.agent_profile || sourceRecord?.agent_profile || null,
          permission_mode: normalizePermissionMode(
            req.permission_mode || sourceRecord?.permission_mode,
            config.defaultPermissionMode || "auto_approve"
          ),
          cwd,
          worktree,
          session_id: isFork ? null : sessionId,
          status: "running",
        });
      } else {
        targetRecord = store.update(sourceRecord.agent_id, {
          host_pid: process.pid,
          status: "running",
          started_at: new Date().toISOString(),
          finished_at: null,
          duration_ms: null,
          exit_code: null,
          output_text: "",
          artifact_path: null,
          reasoning_summary: "",
          error: null,
          model: req.model || sourceRecord.model,
          reasoning_effort: req.reasoning_effort || sourceRecord.reasoning_effort,
          context_window: nextContextWindow,
          agent_profile: req.agent_profile || sourceRecord.agent_profile || null,
          permission_mode: normalizePermissionMode(
            req.permission_mode || sourceRecord.permission_mode,
            config.defaultPermissionMode || "auto_approve"
          ),
        });
      }
    } catch (err) {
      if (!isFork) activeSessions.delete(sessionKey);
      throw err;
    }

    const turnReq = {
      ...req,
      session_id: sessionId,
      fork: isFork,
      cwd,
      context_window: nextContextWindow,
    };

    const execPromise = executeTurn(targetRecord, turnReq, {
      isResume: true,
      ownedSessionKey: isFork ? null : sessionKey,
    }).finally(() => {
      if (!isFork) activeSessions.delete(sessionKey);
    });
    execPromise.catch(() => {});

    if (req.wait === false) {
      return {
        agent_id: targetRecord.agent_id,
        name: targetRecord.name,
        backend: targetRecord.backend,
        model: targetRecord.model,
        context_window: nextContextWindow,
        session_id: sessionId,
        forked: isFork,
        status: "running",
      };
    }

    return waitWithAbort(targetRecord.agent_id, req);
  }

  function cancelAgent(agentId, reason = "Cancelled by user") {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    const ctrl = activeProcesses.get(agentId) || store.getControl(agentId);
    if (!ctrl || (rec.status !== "running" && rec.status !== "queued")) {
      return {
        agent_id: agentId,
        cancelled: false,
        status: rec.status,
        note: "Agent is not currently active",
      };
    }
    const wasQueued = rec.status === "queued";
    ctrl.cancel(reason);
    return {
      agent_id: agentId,
      cancelled: true,
      status: wasQueued ? "cancelled" : "cancelling",
    };
  }

  function cancelAll(reason = "Cancelled all active agents") {
    const targets = [
      ...store.list({ status: "running", limit: 0 }),
      ...store.list({ status: "queued", limit: 0 }),
    ].filter((r) => r.host_pid === process.pid);
    const cancelledIds = [];
    for (const rec of targets) {
      const res = cancelAgent(rec.agent_id, reason);
      if (res.cancelled) cancelledIds.push(rec.agent_id);
    }
    return {
      cancelled_count: cancelledIds.length,
      agent_ids: cancelledIds,
    };
  }

  async function cleanupWorktreeForAgent(agentId, { deleteBranch = false } = {}) {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    if (rec.status === "running" || rec.status === "queued") {
      throw new Error(`Cannot clean up worktree while agent ${agentId} is ${rec.status}.`);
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
    spawnBatch,
    sendToAgent,
    cancelAgent,
    cancelAll,
    cleanupWorktreeForAgent,
    cleanupAllRunning,
  };
}
