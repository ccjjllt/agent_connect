import { spawn } from "node:child_process";
import fs from "node:fs";
import readline from "node:readline";
import { cleanupPaths, normalizePermissionMode, pushBoundedEvent } from "../backends/base.mjs";
import { resolveTimeoutMs, scheduleLongTimeout } from "../utils/exec.mjs";
import { resolveCwd } from "../utils/paths.mjs";
import { appendRollingTail, parseContextWindow, truncateText } from "../utils/text.mjs";
import { createLiveSessionPool } from "./live-session.mjs";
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
  const activeProcesses = new Map(); // agent_id -> control object
  const activeSessions = new Set(); // "<backend>:<session_id>" guard for concurrent resume
  const pendingQueues = new Map(); // agent_id -> [{ req, resolve, reject }]
  const livePool = createLiveSessionPool({
    idleMs: resolveTimeoutMs(config.liveSessionIdleMs, 900000),
  });

  function rejectPendingQueue(agentId, reason = "Cancelled") {
    const queue = pendingQueues.get(agentId);
    if (!queue || queue.length === 0) {
      pendingQueues.delete(agentId);
      return;
    }
    pendingQueues.delete(agentId);
    const rec = store.get(agentId);
    if (rec && rec.queued_messages) {
      store.update(agentId, { queued_messages: 0 });
    }
    for (const item of queue) {
      item.reject(new Error(reason));
    }
  }

  registerRunnerCleanup(() => {
    cleanupAllRunning();
  });

  function cleanupAllRunning() {
    for (const agentId of [...pendingQueues.keys()]) {
      rejectPendingQueue(agentId, "Bridge process shutting down");
    }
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
    livePool.closeAll("Bridge process shutting down");
  }

  function shouldUseLiveTransport(backend, req) {
    const mode = String(req.transport || config.defaultTransport || "auto")
      .trim()
      .toLowerCase();
    if (mode === "cli") return false;
    if (typeof backend.createLiveSession !== "function") return false;
    if (mode === "live") return true;
    return typeof backend.supportsLiveSession === "function"
      ? Boolean(backend.supportsLiveSession(req, { config }))
      : true;
  }

  async function finalizeTurnResult(
    record,
    req,
    startedMs,
    {
      status,
      text = "",
      reasoning = "",
      sessionId = null,
      usage = null,
      error = null,
      stderr = "",
      exitCode = null,
      events = null,
      liveSessionOpen = false,
      releaseSessionKey,
    }
  ) {
    const artifactPath = store.saveArtifact?.(record.agent_id, text || "") || null;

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
      response: truncateText(text || "", 8000),
      model: req.model || record.model,
      reasoning_effort: req.reasoning_effort || record.reasoning_effort,
      status,
      duration_ms: durationMs,
      timestamp: finishedAt,
    };
    const nextTurns = [...(record.turns || []), turnEntry];

    if (releaseSessionKey) releaseSessionKey();

    store.update(record.agent_id, {
      status,
      session_id: sessionId || record.session_id,
      live_session_open: Boolean(liveSessionOpen),
      pending_input: null,
      active_turn_id: null,
      finished_at: finishedAt,
      duration_ms: durationMs,
      exit_code: exitCode,
      child_pid: liveSessionOpen ? record.child_pid : null,
      output_text: text || "",
      artifact_path: artifactPath,
      reasoning_summary: reasoning || "",
      usage: usage || record.usage,
      error,
      stderr_tail: stderr,
      events: events || record.events,
      turns: nextTurns,
      git_summary: gitSummary,
    });

    return store.get(record.agent_id);
  }

  async function executeLiveTurn(
    record,
    backend,
    req,
    { isResume = false, releaseSessionKey, trackSessionKey }
  ) {
    const defaultTimeoutMs = resolveTimeoutMs(config.defaultTimeoutMs, 0);
    const timeoutMs = resolveTimeoutMs(req.timeout_ms, defaultTimeoutMs);
    const targetCwd = record.worktree?.path || record.cwd;
    const startedMs = Date.now();

    let cancelledBeforeStart = false;
    let cancelledReason = null;
    let interruptedReason = null;
    let timedOut = false;
    let cancelTimeoutTimer = () => {};

    let session = !req.fork ? livePool.get(record.agent_id) : null;
    if (session && session.cwd !== targetCwd) {
      await livePool.close(record.agent_id, "Working directory changed").catch(() => {});
      session = null;
    }

    if (!session) {
      const existingAny = livePool.get(record.agent_id);
      if (existingAny) {
        await livePool.close(record.agent_id, "Forking into fresh live session").catch(() => {});
      }
      session = backend.createLiveSession(
        {
          ...req,
          cwd: targetCwd,
          model: req.model || record.model,
          reasoning_effort: req.reasoning_effort || record.reasoning_effort,
          context_window: req.context_window ?? record.context_window,
          permission_mode: normalizePermissionMode(
            req.permission_mode || record.permission_mode,
            config.defaultPermissionMode || "auto_approve"
          ),
          session_id: isResume
            ? req.session_id || record.session_id
            : record.session_id || undefined,
          fork: Boolean(req.fork),
        },
        { config }
      );
      livePool.set(record.agent_id, session);
    } else {
      livePool.markBusy(record.agent_id);
    }

    const cancel = (reason = "Cancelled by caller") => {
      if (cancelledBeforeStart) return;
      cancelledBeforeStart = true;
      cancelledReason = reason;
      cancelTimeoutTimer();
      livePool.close(record.agent_id, reason).catch(() => {});
    };

    const interrupt = async (reason = "Interrupted by caller") => {
      interruptedReason = reason;
      cancelTimeoutTimer();
      return session.interrupt();
    };

    const ctrlObj = {
      child: session.child,
      cancel,
      interrupt,
      steer: (text) => session.steer(text),
      answerInput: (promptText, structuredAnswers) =>
        session.answerInput?.(promptText, structuredAnswers),
      closeSession: (reason) => livePool.close(record.agent_id, reason),
    };
    activeProcesses.set(record.agent_id, ctrlObj);
    store.setControl(record.agent_id, ctrlObj);
    store.update(record.agent_id, {
      host_pid: process.pid,
      child_pid: session.pid,
      transport: "live",
      live_session_open: true,
    });

    if (timeoutMs > 0) {
      cancelTimeoutTimer = scheduleLongTimeout(() => {
        timedOut = true;
        cancel(`Timed out after ${timeoutMs}ms`);
      }, timeoutMs);
    }

    try {
      await session.ensureReady();
      if (cancelledBeforeStart) {
        throw new Error(cancelledReason || "Cancelled by caller");
      }

      if (session.sessionId) {
        record.session_id = session.sessionId;
        trackSessionKey(session.sessionId);
      }

      const turnRes = await session.runTurn(req, {
        onSessionId(sid) {
          if (sid && sid !== record.session_id) {
            record.session_id = sid;
            trackSessionKey(sid);
            store.notifyLiveUpdate({ immediate: false });
          }
        },
        onTurnStarted(tid) {
          record.active_turn_id = tid;
        },
        onLiveUpdate({ text, reasoning, events }) {
          let changed = false;
          if (typeof text === "string" && text) {
            record.output_text = truncateText(text, config.maxResponseChars || 40000);
            changed = true;
          }
          if (typeof reasoning === "string" && reasoning) {
            record.reasoning_summary = truncateText(reasoning, 4000);
            changed = true;
          }
          if (Array.isArray(events)) {
            record.events = events.slice(-1 * (config.maxEventBuffer || 200));
            changed = true;
          }
          if (changed) {
            store.notifyLiveUpdate({ immediate: false });
          }
        },
        onAwaitingInput(pendingInput) {
          store.update(record.agent_id, {
            status: "awaiting_input",
            pending_input: pendingInput,
            events: record.events,
          });
        },
        onInputResolved() {
          store.update(record.agent_id, {
            status: "running",
            pending_input: null,
          });
        },
      });

      cancelTimeoutTimer();
      activeProcesses.delete(record.agent_id);

      let status = turnRes.status || "completed";
      let errorMsg = turnRes.error || null;
      if (timedOut) {
        status = "timed_out";
        errorMsg = `Agent timed out after ${timeoutMs}ms`;
      } else if (cancelledBeforeStart) {
        status = "cancelled";
        errorMsg = cancelledReason || "Cancelled by caller";
      } else if (interruptedReason && status !== "interrupted") {
        status = "interrupted";
        errorMsg = interruptedReason;
      }

      const keepWarm = !timedOut && !cancelledBeforeStart && session.isOpen();
      if (keepWarm) {
        livePool.markIdle(record.agent_id);
      } else {
        await livePool.close(record.agent_id, errorMsg || "Session closed").catch(() => {});
      }

      return await finalizeTurnResult(record, req, startedMs, {
        status,
        text: turnRes.text || "",
        reasoning: turnRes.reasoning || "",
        sessionId: turnRes.sessionId || session.sessionId || record.session_id,
        usage: turnRes.usage || null,
        error: errorMsg,
        stderr: session.stderrTail || "",
        exitCode: keepWarm ? null : session.child?.exitCode ?? null,
        events: turnRes.events || record.events,
        liveSessionOpen: keepWarm,
        releaseSessionKey,
      });
    } catch (err) {
      cancelTimeoutTimer();
      activeProcesses.delete(record.agent_id);

      const status = timedOut
        ? "timed_out"
        : cancelledBeforeStart
        ? "cancelled"
        : interruptedReason
        ? "interrupted"
        : "failed";
      const errorMsg = timedOut
        ? `Agent timed out after ${timeoutMs}ms`
        : cancelledBeforeStart
        ? cancelledReason || "Cancelled by caller"
        : interruptedReason || err.message;

      if (timedOut || cancelledBeforeStart || !session.isOpen()) {
        await livePool.close(record.agent_id, errorMsg).catch(() => {});
      } else {
        livePool.markIdle(record.agent_id);
      }
      const keepWarm = !timedOut && !cancelledBeforeStart && session.isOpen();

      return await finalizeTurnResult(record, req, startedMs, {
        status,
        text: record.output_text || "",
        reasoning: record.reasoning_summary || "",
        sessionId: session.sessionId || record.session_id,
        usage: record.usage,
        error: errorMsg,
        stderr: session.stderrTail || "",
        exitCode: session.child?.exitCode ?? null,
        events: record.events,
        liveSessionOpen: keepWarm,
        releaseSessionKey,
      });
    }
  }

  async function executeCliTurn(
    record,
    backend,
    req,
    { isResume = false, releaseSessionKey, trackSessionKey }
  ) {
    const defaultTimeoutMs = resolveTimeoutMs(config.defaultTimeoutMs, 0);
    const timeoutMs = resolveTimeoutMs(req.timeout_ms, defaultTimeoutMs);

    if (livePool.hasOpen(record.agent_id)) {
      await livePool.close(record.agent_id, "Switching to CLI transport").catch(() => {});
    }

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
        live_session_open: false,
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
        live_session_open: false,
        finished_at: new Date().toISOString(),
        duration_ms: Date.now() - Date.parse(record.started_at || record.created_at),
        error: preSpawnCancelReason || "Cancelled by caller",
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
          live_session_open: false,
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
      store.update(record.agent_id, {
        host_pid: process.pid,
        child_pid: child.pid,
        transport: "cli",
        live_session_open: false,
      });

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
          trackSessionKey(liveSession);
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

        const finalRec = await finalizeTurnResult(record, req, startedMs, {
          status,
          text: parsed.text || "",
          reasoning: parsed.reasoning || "",
          sessionId: parsed.sessionId || record.session_id,
          usage: parsed.usage || null,
          error: errorMsg,
          stderr: stderrTail,
          exitCode: code,
          events: parsed.events || record.events,
          liveSessionOpen: false,
          releaseSessionKey,
        });

        resolve(finalRec);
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

  function drainQueuedMessages(agentId, lastResult) {
    const queue = pendingQueues.get(agentId);
    if (!queue || queue.length === 0) return;

    if (lastResult?.status === "cancelled" || lastResult?.status === "timed_out") {
      rejectPendingQueue(agentId, lastResult.error || `Agent ${lastResult.status}`);
      return;
    }

    const nextItem = queue.shift();
    if (queue.length === 0) {
      pendingQueues.delete(agentId);
    }

    const current = store.get(agentId);
    if (!current) {
      nextItem.reject(new Error(`Agent not found: ${agentId}`));
      return;
    }

    const qReq = nextItem.req;
    const nextContextWindow =
      qReq.context_window !== undefined
        ? parseContextWindow(qReq.context_window)
        : current.context_window ?? null;
    const isFork = Boolean(qReq.fork);
    const sessionKey = current.session_id ? `${current.backend}:${current.session_id}` : null;
    if (sessionKey && !isFork) {
      activeSessions.add(sessionKey);
    }

    const updatedRec = store.update(agentId, {
      host_pid: process.pid,
      status: "running",
      started_at: new Date().toISOString(),
      finished_at: null,
      duration_ms: null,
      exit_code: null,
      output_text: "",
      artifact_path: null,
      reasoning_summary: "",
      pending_input: null,
      error: null,
      queued_messages: queue.length,
      model: qReq.model || current.model,
      reasoning_effort: qReq.reasoning_effort || current.reasoning_effort,
      context_window: nextContextWindow,
      agent_profile: qReq.agent_profile || current.agent_profile || null,
      permission_mode: normalizePermissionMode(
        qReq.permission_mode || current.permission_mode,
        config.defaultPermissionMode || "auto_approve"
      ),
    });

    const turnReq = {
      ...qReq,
      session_id: current.session_id,
      fork: isFork,
      cwd: current.cwd,
      context_window: nextContextWindow,
    };

    executeTurn(updatedRec, turnReq, {
      isResume: Boolean(current.session_id),
      ownedSessionKey: !isFork ? sessionKey : null,
    })
      .then((res) => nextItem.resolve(res))
      .catch((err) => nextItem.reject(err))
      .finally(() => {
        if (sessionKey && !isFork) activeSessions.delete(sessionKey);
      });
  }

  async function executeTurn(record, req, { isResume = false, ownedSessionKey = null } = {}) {
    const backend = registry.getBackend(record.backend);
    let trackedSessionKey = ownedSessionKey || null;

    const releaseSessionKey = () => {
      if (trackedSessionKey) {
        activeSessions.delete(trackedSessionKey);
        trackedSessionKey = null;
      }
    };

    const trackSessionKey = (sid) => {
      if (!trackedSessionKey && !req.fork && sid) {
        const key = `${record.backend}:${sid}`;
        if (!activeSessions.has(key)) {
          activeSessions.add(key);
          trackedSessionKey = key;
        }
      }
    };

    if (!trackedSessionKey && !isResume && record.session_id) {
      trackSessionKey(record.session_id);
    }

    const useLive = shouldUseLiveTransport(backend, req);
    let result;
    if (useLive) {
      result = await executeLiveTurn(record, backend, req, {
        isResume,
        releaseSessionKey,
        trackSessionKey,
      });
    } else {
      result = await executeCliTurn(record, backend, req, {
        isResume,
        releaseSessionKey,
        trackSessionKey,
      });
    }

    if (result?.status !== "awaiting_input") {
      queueMicrotask(() => drainQueuedMessages(record.agent_id, result));
    }
    return result;
  }

  async function prepareAgentRecord(req, { status = "running" } = {}) {
    const backendId = registry.normalizeId(req.backend);
    const backend = registry.getBackend(backendId);

    const resolvedCwd = resolveCwd(req.cwd);
    const contextWindow = parseContextWindow(req.context_window);
    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
    );
    const useLive = shouldUseLiveTransport(backend, { ...req, permission_mode: perm });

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
      transport: useLive ? "live" : "cli",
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
      transport: record.transport || "cli",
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
    if (rec?.status === "awaiting_input") {
      return {
        ...summary,
        awaiting_input: true,
        pending_input: rec.pending_input || null,
        hint: "Agent paused and requested input from the parent/user. Relay pending_input to the parent and call send_to_agent with the answer to resume the exact same turn.",
      };
    }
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

  function enqueueFollowUp(sourceRecord, req) {
    let resolveDone;
    let rejectDone;
    const donePromise = new Promise((resolve, reject) => {
      resolveDone = resolve;
      rejectDone = reject;
    });
    const item = { req, resolve: resolveDone, reject: rejectDone };
    const queue = pendingQueues.get(sourceRecord.agent_id) || [];
    queue.push(item);
    pendingQueues.set(sourceRecord.agent_id, queue);
    store.update(sourceRecord.agent_id, { queued_messages: queue.length });

    if (req.wait === false) {
      return {
        agent_id: sourceRecord.agent_id,
        name: sourceRecord.name,
        backend: sourceRecord.backend,
        model: sourceRecord.model,
        session_id: sourceRecord.session_id,
        status: sourceRecord.status,
        delivery: "queued",
        queued_position: queue.length,
        queued_messages: queue.length,
      };
    }

    const waitTimeoutMs = resolveTimeoutMs(
      req.wait_timeout_ms,
      resolveTimeoutMs(config.defaultWaitTimeoutMs, 120000)
    );

    return new Promise((resolve, reject) => {
      let settled = false;
      let cancelWaitTimer = () => {};
      let abortHandler = null;

      const cleanup = () => {
        cancelWaitTimer();
        if (req.signal && abortHandler) {
          req.signal.removeEventListener("abort", abortHandler);
        }
      };

      if (req.signal) {
        abortHandler = () => {
          if (settled) return;
          const q = pendingQueues.get(sourceRecord.agent_id);
          const idx = q ? q.indexOf(item) : -1;
          if (idx !== -1) {
            settled = true;
            cleanup();
            q.splice(idx, 1);
            if (q.length === 0) pendingQueues.delete(sourceRecord.agent_id);
            store.update(sourceRecord.agent_id, { queued_messages: q.length });
            reject(new Error("Request aborted while queued"));
          } else {
            cancelAgent(sourceRecord.agent_id, "Request aborted");
          }
        };
        if (req.signal.aborted) {
          abortHandler();
          return;
        }
        req.signal.addEventListener("abort", abortHandler, { once: true });
      }

      if (waitTimeoutMs > 0) {
        cancelWaitTimer = scheduleLongTimeout(() => {
          if (settled) return;
          settled = true;
          cleanup();
          const cur = store.get(sourceRecord.agent_id);
          resolve({
            ...formatWaitResult(cur, req, true),
            delivery: "queued",
          });
        }, waitTimeoutMs);
      }

      donePromise.then(
        (rec) => {
          if (settled) return;
          settled = true;
          cleanup();
          resolve({
            ...formatWaitResult(rec, req, false),
            delivery: "queued",
          });
        },
        (err) => {
          if (settled) return;
          settled = true;
          cleanup();
          reject(err);
        }
      );
    });
  }

  async function sendToAgent(req) {
    let sourceRecord = null;
    if (req.agent_id) {
      sourceRecord = store.get(req.agent_id);
      if (!sourceRecord) {
        throw new Error(`Agent not found: ${req.agent_id}`);
      }
    }

    // Case 1: Answer a paused live session awaiting user/parent input
    if (sourceRecord && sourceRecord.status === "awaiting_input") {
      const ctrl = activeProcesses.get(sourceRecord.agent_id) || store.getControl(sourceRecord.agent_id);
      if (!ctrl?.answerInput) {
        throw new Error(`Agent ${sourceRecord.agent_id} is awaiting input without an active control handler.`);
      }
      await ctrl.answerInput(req.prompt, req.answers || null);
      if (req.wait === false) {
        const cur = store.get(sourceRecord.agent_id);
        return {
          agent_id: sourceRecord.agent_id,
          name: sourceRecord.name,
          backend: sourceRecord.backend,
          session_id: cur?.session_id || sourceRecord.session_id,
          status: "running",
          answered: true,
        };
      }
      return waitWithAbort(sourceRecord.agent_id, req);
    }

    // Case 2: Deliver to an active (running / queued) agent via steer, queue, or interrupt
    if (sourceRecord && (sourceRecord.status === "running" || sourceRecord.status === "queued")) {
      const delivery = String(req.delivery || "auto").trim().toLowerCase();
      const ctrl = activeProcesses.get(sourceRecord.agent_id) || store.getControl(sourceRecord.agent_id);

      if (delivery === "interrupt") {
        await interruptAgent(sourceRecord.agent_id, "Interrupted for new message");
        await store.waitForOne(sourceRecord.agent_id, 10000);
        sourceRecord = store.get(sourceRecord.agent_id);
        // Fall through to Case 4 and start the new turn on the same warm session
      } else if ((delivery === "auto" || delivery === "steer") && sourceRecord.status === "running" && ctrl?.steer) {
        try {
          const steerRes = await ctrl.steer(req.prompt);
          const cur = store.get(sourceRecord.agent_id);
          if (cur) {
            const nextEvents = [...(cur.events || [])];
            pushBoundedEvent(nextEvents, {
              type: "steer",
              summary: truncateText(String(req.prompt ?? ""), 180),
              timestamp: new Date().toISOString(),
            });
            store.update(sourceRecord.agent_id, { events: nextEvents });
          }
          if (req.wait === false) {
            return {
              agent_id: sourceRecord.agent_id,
              name: sourceRecord.name,
              backend: sourceRecord.backend,
              session_id: cur?.session_id || sourceRecord.session_id,
              status: "running",
              delivery: "steered",
              steered: true,
              method: steerRes?.method || "steer",
            };
          }
          const waited = await waitWithAbort(sourceRecord.agent_id, req);
          return {
            ...waited,
            delivery: "steered",
            steered: true,
          };
        } catch (err) {
          const latest = store.get(sourceRecord.agent_id);
          if (latest && latest.status !== "running" && latest.status !== "queued") {
            sourceRecord = latest;
            // Turn finished just before steer landed; fall through to normal idle continuation
          } else {
            return enqueueFollowUp(latest || sourceRecord, req);
          }
        }
      } else {
        return enqueueFollowUp(sourceRecord, req);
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

    // Case 3: Preserve concurrency guard for raw external session_id (without agent_id)
    if (!isFork && activeSessions.has(sessionKey)) {
      throw new Error(
        `Session ${sessionKey} already has an active turn in progress. Wait for completion or use fork: true.`
      );
    }
    if (!isFork) {
      activeSessions.add(sessionKey);
    }

    // Case 4: Idle resume or fork
    let targetRecord;
    try {
      const nextPerm = normalizePermissionMode(
        req.permission_mode || sourceRecord?.permission_mode,
        config.defaultPermissionMode || "auto_approve"
      );
      const nextBackend = registry.getBackend(backendId);
      const nextUseLive = shouldUseLiveTransport(nextBackend, {
        ...req,
        permission_mode: nextPerm,
        fork: isFork,
      });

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
          permission_mode: nextPerm,
          transport: nextUseLive ? "live" : "cli",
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
          pending_input: null,
          error: null,
          transport: nextUseLive ? "live" : "cli",
          model: req.model || sourceRecord.model,
          reasoning_effort: req.reasoning_effort || sourceRecord.reasoning_effort,
          context_window: nextContextWindow,
          agent_profile: req.agent_profile || sourceRecord.agent_profile || null,
          permission_mode: nextPerm,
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
        transport: targetRecord.transport,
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
    rejectPendingQueue(agentId, reason);
    const ctrl = activeProcesses.get(agentId) || store.getControl(agentId);
    if (!ctrl || (rec.status !== "running" && rec.status !== "queued" && rec.status !== "awaiting_input")) {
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

  async function interruptAgent(agentId, reason = "Interrupted by caller") {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    rejectPendingQueue(agentId, reason);
    if (rec.status !== "running" && rec.status !== "queued" && rec.status !== "awaiting_input") {
      return {
        agent_id: agentId,
        interrupted: false,
        status: rec.status,
        note: "Agent is not currently active",
      };
    }
    const ctrl = activeProcesses.get(agentId) || store.getControl(agentId);
    if (ctrl?.interrupt) {
      await ctrl.interrupt(reason);
      return {
        agent_id: agentId,
        interrupted: true,
        status: "interrupting",
        transport: rec.transport || "live",
      };
    }
    const res = cancelAgent(agentId, reason);
    return {
      agent_id: agentId,
      interrupted: res.cancelled,
      status: res.status,
      transport: rec.transport || "cli",
    };
  }

  async function closeSession(agentId, reason = "Session closed by caller") {
    const rec = store.get(agentId);
    if (!rec) {
      throw new Error(`Agent not found: ${agentId}`);
    }
    if (rec.status === "running" || rec.status === "queued" || rec.status === "awaiting_input") {
      throw new Error(`Cannot close session while agent ${agentId} is ${rec.status}; interrupt or cancel it first.`);
    }
    const closed = await livePool.close(agentId, reason);
    store.update(agentId, { live_session_open: false });
    store.saveNow();
    return {
      agent_id: agentId,
      closed,
      session_id: rec.session_id,
    };
  }

  function cancelAll(reason = "Cancelled all active agents") {
    const targets = [
      ...store.list({ status: "running", limit: 0 }),
      ...store.list({ status: "queued", limit: 0 }),
      ...store.list({ status: "awaiting_input", limit: 0 }),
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
    if (rec.status === "running" || rec.status === "queued" || rec.status === "awaiting_input") {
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
    interruptAgent,
    closeSession,
    cancelAll,
    cleanupWorktreeForAgent,
    cleanupAllRunning,
  };
}
