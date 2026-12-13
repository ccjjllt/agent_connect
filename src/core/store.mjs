import { EventEmitter } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { randomId } from "../backends/base.mjs";
import { scheduleLongTimeout } from "../utils/exec.mjs";
import { getAgentConnectHome } from "../utils/paths.mjs";
import { truncateText } from "../utils/text.mjs";

const isWaitSettledStatus = (status) => status !== "running" && status !== "queued";
const isActiveProcessStatus = (status) =>
  status === "running" || status === "queued" || status === "awaiting_input";

export function createAgentStore({
  storePath = path.join(getAgentConnectHome(), "agents.json"),
  maxStoredAgents = 200,
  maxEventBuffer = 200,
} = {}) {
  const emitter = new EventEmitter();
  emitter.setMaxListeners(100);

  const agents = new Map();
  const deletedIds = new Set();
  const runtimeControls = new Map(); // agent_id -> { cancelFn, parser, child }
  const baseDir = path.dirname(storePath);
  const liveDir = path.join(baseDir, "live");
  const artifactsDir = path.join(baseDir, "artifacts");
  const ownerPid = Number(process.env.AGENT_CONNECT_OWNER_PID || process.ppid) || process.pid;
  const livePath = path.join(liveDir, `${ownerPid}.json`);
  let lastLiveWriteMs = 0;
  let lastPruneMs = 0;
  let liveWriteTimer = null;

  function isPidAlive(pid) {
    if (!pid || typeof pid !== "number" || pid <= 0) return false;
    try {
      process.kill(pid, 0);
      return true;
    } catch (err) {
      return err?.code === "EPERM";
    }
  }

  function buildLiveEntry(rec) {
    const lastEvent =
      Array.isArray(rec.events) && rec.events.length > 0
        ? rec.events[rec.events.length - 1]
        : null;
    return {
      agent_id: rec.agent_id,
      name: rec.name,
      role: rec.role,
      backend: rec.backend,
      model: rec.model,
      reasoning_effort: rec.reasoning_effort,
      context_window: rec.context_window ?? null,
      permission_mode: rec.permission_mode,
      cwd: rec.cwd,
      status: rec.status,
      transport: rec.transport || "cli",
      live_session_open: Boolean(rec.live_session_open),
      queued_messages: rec.queued_messages || 0,
      pending_input: rec.pending_input || null,
      owner_pid: ownerPid,
      host_pid: rec.host_pid ?? process.pid,
      child_pid: rec.child_pid ?? null,
      started_at: rec.started_at,
      created_at: rec.created_at,
      finished_at: rec.finished_at,
      duration_ms: rec.duration_ms,
      session_id: rec.session_id,
      turn_count: Array.isArray(rec.turns) ? rec.turns.length : 0,
      worktree_branch: rec.worktree?.branch || null,
      last_event: lastEvent,
      output_preview: rec.output_text ? truncateText(rec.output_text, 160) : "",
      error_preview: rec.error ? truncateText(rec.error, 160) : null,
    };
  }

  function pruneStaleLiveFiles(now = Date.now()) {
    if (lastPruneMs && now - lastPruneMs < 60_000) return;
    lastPruneMs = now;
    try {
      if (!fs.existsSync(liveDir)) return;
      for (const name of fs.readdirSync(liveDir)) {
        const match = name.match(/^(\d+)\.json$/);
        if (!match) continue;
        const pid = Number(match[1]);
        if (pid && pid !== ownerPid && !isPidAlive(pid)) {
          fs.rmSync(path.join(liveDir, name), { force: true });
        }
      }
    } catch {
      // ignore stale prune failures
    }
  }

  function writeLiveSnapshotNow() {
    try {
      fs.mkdirSync(liveDir, { recursive: true });
      const now = Date.now();
      const recentWindowMs = 600_000; // keep finished items for 10 minutes
      const active = [];
      const recentFinished = [];

      for (const rec of agents.values()) {
        // Strictly isolate per-bridge-process live snapshots so sessions never bleed into each other
        if (rec.host_pid !== process.pid) continue;
        if (isActiveProcessStatus(rec.status)) {
          active.push(rec);
        } else {
          const finishedTs = Date.parse(rec.finished_at || rec.created_at || 0);
          if (Number.isFinite(finishedTs) && now - finishedTs <= recentWindowMs) {
            recentFinished.push(rec);
          }
        }
      }

      active.sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)));
      recentFinished.sort((a, b) =>
        String(b.finished_at || b.created_at).localeCompare(String(a.finished_at || a.created_at))
      );

      const snapshotAgents = [...active, ...recentFinished.slice(0, 6)].map(buildLiveEntry);
      const payload = {
        version: 1,
        owner_pid: ownerPid,
        host_pid: process.pid,
        updated_at: new Date().toISOString(),
        agents: snapshotAgents,
      };
      const tmpPath = `${livePath}.${process.pid}.tmp`;
      fs.writeFileSync(tmpPath, JSON.stringify(payload), "utf8");
      fs.renameSync(tmpPath, livePath);
      lastLiveWriteMs = Date.now();
      pruneStaleLiveFiles(lastLiveWriteMs);
    } catch {
      // Best-effort live snapshot
    }
  }

  function persistLiveSnapshot({ immediate = false } = {}) {
    if (immediate) {
      if (liveWriteTimer) {
        clearTimeout(liveWriteTimer);
        liveWriteTimer = null;
      }
      writeLiveSnapshotNow();
      return;
    }
    const elapsed = Date.now() - lastLiveWriteMs;
    if (elapsed >= 250) {
      if (liveWriteTimer) {
        clearTimeout(liveWriteTimer);
        liveWriteTimer = null;
      }
      writeLiveSnapshotNow();
      return;
    }
    if (!liveWriteTimer) {
      liveWriteTimer = setTimeout(() => {
        liveWriteTimer = null;
        writeLiveSnapshotNow();
      }, 250 - elapsed);
      liveWriteTimer.unref();
    }
  }

  function loadFromDisk() {
    try {
      if (!fs.existsSync(storePath)) return;
      const raw = JSON.parse(fs.readFileSync(storePath, "utf8"));
      const list = Array.isArray(raw?.agents) ? raw.agents : [];
      for (const item of list) {
        if (!item || !item.agent_id) continue;
        if (isActiveProcessStatus(item.status) && !isPidAlive(item.host_pid)) {
          item.status = "interrupted";
          item.live_session_open = false;
          item.pending_input = null;
          item.error = item.error || "Previous bridge process exited while agent was active";
          item.finished_at = item.finished_at || new Date().toISOString();
        }
        agents.set(item.agent_id, item);
      }
    } catch {
      // Ignore corrupt store file and start clean
    }
  }

  function pickNewerRecord(memRec, diskRec) {
    if (memRec.host_pid === process.pid && isActiveProcessStatus(memRec.status)) {
      return memRec;
    }
    if (
      diskRec.host_pid !== process.pid &&
      isActiveProcessStatus(diskRec.status) &&
      isPidAlive(diskRec.host_pid)
    ) {
      return diskRec;
    }
    const memTurns = Array.isArray(memRec.turns) ? memRec.turns.length : 0;
    const diskTurns = Array.isArray(diskRec.turns) ? diskRec.turns.length : 0;
    if (diskTurns > memTurns) return diskRec;
    if (memTurns > diskTurns) return memRec;
    const memTs = String(memRec.finished_at || memRec.started_at || memRec.created_at || "");
    const diskTs = String(diskRec.finished_at || diskRec.started_at || diskRec.created_at || "");
    return diskTs > memTs ? diskRec : memRec;
  }

  function persistToDisk() {
    try {
      const dir = path.dirname(storePath);
      fs.mkdirSync(dir, { recursive: true });

      const merged = new Map();
      if (fs.existsSync(storePath)) {
        try {
          const raw = JSON.parse(fs.readFileSync(storePath, "utf8"));
          const diskList = Array.isArray(raw?.agents) ? raw.agents : [];
          for (const d of diskList) {
            if (!d || !d.agent_id || deletedIds.has(d.agent_id)) continue;
            merged.set(d.agent_id, d);
          }
        } catch {
          // ignore unreadable disk store during merge
        }
      }

      for (const [id, memRec] of agents.entries()) {
        if (deletedIds.has(id)) continue;
        const diskRec = merged.get(id);
        merged.set(id, diskRec ? pickNewerRecord(memRec, diskRec) : memRec);
      }

      // Prune oldest terminal entries if over limit
      if (merged.size > maxStoredAgents) {
        const sorted = Array.from(merged.values()).sort((a, b) =>
          String(a.created_at).localeCompare(String(b.created_at))
        );
        for (const item of sorted) {
          if (merged.size <= maxStoredAgents) break;
          if (!isActiveProcessStatus(item.status)) {
            merged.delete(item.agent_id);
            agents.delete(item.agent_id);
            fs.rmSync(path.join(artifactsDir, `${item.agent_id}.md`), { force: true });
          }
        }
      }

      const payload = {
        version: 1,
        updated_at: new Date().toISOString(),
        agents: Array.from(merged.values(), (a) => {
          const nextOutput =
            typeof a.output_text === "string" && a.output_text.length > 40000
              ? truncateText(a.output_text, 40000)
              : a.output_text;
          const nextReasoning =
            typeof a.reasoning_summary === "string" && a.reasoning_summary.length > 8000
              ? truncateText(a.reasoning_summary, 8000)
              : a.reasoning_summary;
          if (nextOutput === a.output_text && nextReasoning === a.reasoning_summary) {
            return a;
          }
          return {
            ...a,
            output_text: nextOutput,
            reasoning_summary: nextReasoning,
          };
        }),
      };
      const tmpPath = `${storePath}.${process.pid}.tmp`;
      fs.writeFileSync(tmpPath, JSON.stringify(payload), "utf8");
      fs.renameSync(tmpPath, storePath);
    } catch {
      // Best-effort persistence
    }
  }

  function saveArtifact(agentId, text) {
    if (!agentId || typeof text !== "string" || !text.trim()) return null;
    try {
      fs.mkdirSync(artifactsDir, { recursive: true });
      const filePath = path.join(artifactsDir, `${agentId}.md`);
      const tmpPath = `${filePath}.${process.pid}.tmp`;
      fs.writeFileSync(tmpPath, text, "utf8");
      fs.renameSync(tmpPath, filePath);
      return filePath;
    } catch {
      return null;
    }
  }

  loadFromDisk();
  try {
    fs.mkdirSync(liveDir, { recursive: true });
    fs.rmSync(path.join(baseDir, "live.json"), { force: true });
  } catch {
    // ignore legacy live.json cleanup failures
  }
  persistLiveSnapshot({ immediate: true });

  function createRecord(fields = {}) {
    const now = new Date().toISOString();
    const agentId = fields.agent_id || randomId("ag");
    const status = fields.status || "running";
    const record = {
      agent_id: agentId,
      name: fields.name || agentId,
      role: fields.role || null,
      tags: Array.isArray(fields.tags) ? fields.tags : [],
      backend: fields.backend,
      model: fields.model || null,
      reasoning_effort: fields.reasoning_effort || null,
      context_window: fields.context_window ?? null,
      agent_profile: fields.agent_profile || null,
      permission_mode: fields.permission_mode || "auto_approve",
      cwd: fields.cwd,
      worktree: fields.worktree || null,
      session_id: fields.session_id || null,
      transport: fields.transport || "cli",
      live_session_open: Boolean(fields.live_session_open),
      queued_messages: 0,
      pending_input: null,
      active_turn_id: null,
      host_pid: fields.host_pid ?? process.pid,
      child_pid: fields.child_pid ?? null,
      status,
      created_at: now,
      started_at: status === "queued" ? null : now,
      finished_at: null,
      duration_ms: null,
      exit_code: null,
      output_text: "",
      artifact_path: fields.artifact_path || null,
      reasoning_summary: "",
      usage: null,
      error: null,
      stderr_tail: "",
      events: [],
      turns: [],
      git_summary: null,
    };
    deletedIds.delete(agentId);
    agents.set(agentId, record);
    persistToDisk();
    persistLiveSnapshot({ immediate: true });
    emitter.emit("change", record);
    return record;
  }

  function get(agentId) {
    return agents.get(agentId) || null;
  }

  function update(agentId, patch) {
    const rec = agents.get(agentId);
    if (!rec) return null;
    Object.assign(rec, patch);
    if (Array.isArray(rec.events) && rec.events.length > maxEventBuffer) {
      rec.events = rec.events.slice(rec.events.length - maxEventBuffer);
    }
    if (patch.status && isWaitSettledStatus(patch.status)) {
      if (!isActiveProcessStatus(patch.status)) {
        runtimeControls.delete(agentId);
      }
      persistToDisk();
      persistLiveSnapshot({ immediate: true });
      emitter.emit(`done:${agentId}`, rec);
    } else if (
      patch.status ||
      patch.child_pid !== undefined ||
      patch.queued_messages !== undefined ||
      patch.pending_input !== undefined ||
      patch.live_session_open !== undefined
    ) {
      persistLiveSnapshot({ immediate: true });
    }
    emitter.emit("change", rec);
    return rec;
  }

  function notifyLiveUpdate({ immediate = false } = {}) {
    persistLiveSnapshot({ immediate });
  }

  function saveNow() {
    persistToDisk();
    persistLiveSnapshot({ immediate: true });
  }

  function setControl(agentId, control) {
    runtimeControls.set(agentId, control);
  }

  function getControl(agentId) {
    return runtimeControls.get(agentId) || null;
  }

  function list({ status, backend, tag, limit = 50 } = {}) {
    let items = Array.from(agents.values());
    if (status) {
      const s = String(status).toLowerCase();
      items = items.filter((a) => String(a.status).toLowerCase() === s);
    }
    if (backend) {
      const b = String(backend).toLowerCase();
      items = items.filter((a) => String(a.backend).toLowerCase() === b);
    }
    if (tag) {
      items = items.filter((a) => Array.isArray(a.tags) && a.tags.includes(tag));
    }
    items.sort((a, b) => String(b.created_at).localeCompare(String(a.created_at)));
    if (limit > 0) {
      items = items.slice(0, limit);
    }
    return items;
  }

  function remove(agentId) {
    const rec = agents.get(agentId);
    if (!rec) return false;
    deletedIds.add(agentId);
    runtimeControls.delete(agentId);
    agents.delete(agentId);
    fs.rmSync(path.join(artifactsDir, `${agentId}.md`), { force: true });
    persistToDisk();
    persistLiveSnapshot({ immediate: true });
    return true;
  }

  function prune({ maxAgeMs = 0, statuses = ["completed", "failed", "cancelled", "timed_out", "interrupted"] } = {}) {
    const now = Date.now();
    let removed = 0;
    for (const [id, rec] of agents.entries()) {
      if (isActiveProcessStatus(rec.status)) continue;
      if (statuses && !statuses.includes(rec.status)) continue;
      if (maxAgeMs > 0) {
        const ts = Date.parse(rec.finished_at || rec.created_at || 0);
        if (now - ts < maxAgeMs) continue;
      }
      deletedIds.add(id);
      agents.delete(id);
      fs.rmSync(path.join(artifactsDir, `${id}.md`), { force: true });
      removed += 1;
    }
    if (removed > 0) {
      persistToDisk();
      persistLiveSnapshot({ immediate: true });
    }
    return removed;
  }

  function waitForOne(agentId, timeoutMs = 0, signal = null) {
    const current = agents.get(agentId);
    if (!current) {
      return Promise.reject(new Error(`Unknown agent_id: ${agentId}`));
    }
    if (isWaitSettledStatus(current.status) || signal?.aborted) {
      return Promise.resolve(current);
    }

    return new Promise((resolve) => {
      let cancelTimer = () => {};
      let settled = false;
      const cleanup = () => {
        cancelTimer();
        emitter.removeListener(`done:${agentId}`, onDone);
        if (signal) {
          signal.removeEventListener("abort", onAbort);
        }
      };
      const finish = (rec) => {
        if (settled) return;
        settled = true;
        cleanup();
        resolve(rec);
      };
      const onDone = (rec) => finish(rec);
      const onAbort = () => finish(agents.get(agentId));

      emitter.once(`done:${agentId}`, onDone);
      if (signal) {
        signal.addEventListener("abort", onAbort, { once: true });
      }
      if (timeoutMs > 0) {
        cancelTimer = scheduleLongTimeout(() => finish(agents.get(agentId)), timeoutMs);
      }
    });
  }

  async function waitForMany(agentIds, { mode = "all", timeout_ms = 300000, signal = null } = {}) {
    if (!Array.isArray(agentIds) || agentIds.length === 0) {
      return { completed: [], pending: [], timed_out: false };
    }

    const uniqueIds = [...new Set(agentIds)];
    for (const id of uniqueIds) {
      if (!agents.has(id)) {
        throw new Error(`Unknown agent_id: ${id}`);
      }
    }

    const start = Date.now();
    const isFinished = (id) => {
      const a = agents.get(id);
      return !a || isWaitSettledStatus(a.status);
    };

    if (!signal?.aborted) {
      if (mode === "any") {
        const alreadyDone = uniqueIds.filter(isFinished);
        if (alreadyDone.length === 0) {
          await new Promise((resolve) => {
            let cancelTimer = () => {};
            let settled = false;
            const listeners = [];
            const finish = () => {
              if (settled) return;
              settled = true;
              cancelTimer();
              for (const [id, fn] of listeners) {
                emitter.removeListener(`done:${id}`, fn);
              }
              if (signal) {
                signal.removeEventListener("abort", finish);
              }
              resolve();
            };

            for (const id of uniqueIds) {
              if (isFinished(id)) {
                finish();
                return;
              }
              const fn = () => finish();
              listeners.push([id, fn]);
              emitter.once(`done:${id}`, fn);
            }
            if (signal) {
              signal.addEventListener("abort", finish, { once: true });
            }
            if (timeout_ms > 0) {
              cancelTimer = scheduleLongTimeout(finish, timeout_ms);
            }
          });
        }
      } else {
        await Promise.all(
          uniqueIds.map((id) => {
            if (isFinished(id)) return agents.get(id);
            const elapsed = Date.now() - start;
            const remaining = timeout_ms > 0 ? Math.max(1, timeout_ms - elapsed) : 0;
            return waitForOne(id, remaining, signal);
          })
        );
      }
    }

    const completed = [];
    const pending = [];
    for (const id of uniqueIds) {
      const rec = agents.get(id);
      if (!rec) continue;
      if (!isWaitSettledStatus(rec.status)) pending.push(rec);
      else completed.push(rec);
    }

    return {
      completed,
      pending,
      timed_out: !signal?.aborted && pending.length > 0 && (mode === "all" || completed.length === 0),
    };
  }

  function summarize(
    rec,
    { maxOutputChars = 40000, includeEvents = false, includeTurns = false, compact = false } = {}
  ) {
    if (!rec) return null;
    const isActive = isActiveProcessStatus(rec.status);
    const refTs = Date.parse(rec.started_at || rec.created_at || 0);
    const elapsedMs = isActive && Number.isFinite(refTs) ? Math.max(0, Date.now() - refTs) : rec.duration_ms;
    const lastEvent =
      Array.isArray(rec.events) && rec.events.length > 0
        ? rec.events[rec.events.length - 1]
        : null;

    if (compact) {
      return {
        agent_id: rec.agent_id,
        name: rec.name,
        role: rec.role,
        backend: rec.backend,
        model: rec.model,
        reasoning_effort: rec.reasoning_effort,
        context_window: rec.context_window ?? null,
        permission_mode: rec.permission_mode,
        transport: rec.transport || "cli",
        live_session_open: Boolean(rec.live_session_open),
        queued_messages: rec.queued_messages || 0,
        status: rec.status,
        pending_input: rec.pending_input || null,
        session_id: rec.session_id,
        duration_ms: rec.duration_ms,
        elapsed_ms: elapsedMs,
        turn_count: Array.isArray(rec.turns) ? rec.turns.length : 0,
        worktree: rec.worktree
          ? { path: rec.worktree.path, branch: rec.worktree.branch }
          : null,
        last_event: lastEvent,
        output_preview: rec.output_text ? truncateText(rec.output_text, 200) : "",
        error_preview: rec.error ? truncateText(rec.error, 200) : null,
      };
    }

    const out = {
      agent_id: rec.agent_id,
      name: rec.name,
      role: rec.role,
      tags: rec.tags,
      backend: rec.backend,
      model: rec.model,
      reasoning_effort: rec.reasoning_effort,
      context_window: rec.context_window ?? null,
      agent_profile: rec.agent_profile,
      permission_mode: rec.permission_mode,
      transport: rec.transport || "cli",
      live_session_open: Boolean(rec.live_session_open),
      queued_messages: rec.queued_messages || 0,
      pending_input: rec.pending_input || null,
      cwd: rec.cwd,
      worktree: rec.worktree,
      session_id: rec.session_id,
      status: rec.status,
      created_at: rec.created_at,
      started_at: rec.started_at,
      finished_at: rec.finished_at,
      duration_ms: rec.duration_ms,
      elapsed_ms: elapsedMs,
      exit_code: rec.exit_code,
      last_event: lastEvent,
      artifact_path: rec.artifact_path || null,
      output_text: truncateText(rec.output_text || "", maxOutputChars),
      reasoning_summary: rec.reasoning_summary
        ? truncateText(rec.reasoning_summary, 4000)
        : "",
      usage: rec.usage,
      error: rec.error,
      git_summary: rec.git_summary,
      turn_count: Array.isArray(rec.turns) ? rec.turns.length : 0,
    };
    if (includeEvents) {
      out.events = rec.events || [];
      out.stderr_tail = rec.stderr_tail || "";
    }
    if (includeTurns) {
      out.turns = rec.turns || [];
    }
    return out;
  }

  return {
    createRecord,
    get,
    update,
    notifyLiveUpdate,
    saveArtifact,
    saveNow,
    setControl,
    getControl,
    list,
    remove,
    prune,
    waitForOne,
    waitForMany,
    summarize,
    get runningCount() {
      let n = 0;
      for (const a of agents.values()) {
        if (a.host_pid === process.pid && a.status === "running") n += 1;
      }
      return n;
    },
    get queuedCount() {
      let n = 0;
      for (const a of agents.values()) {
        if (a.host_pid === process.pid && a.status === "queued") n += 1;
      }
      return n;
    },
    get awaitingInputCount() {
      let n = 0;
      for (const a of agents.values()) {
        if (a.host_pid === process.pid && a.status === "awaiting_input") n += 1;
      }
      return n;
    },
    get totalCount() {
      return agents.size;
    },
  };
}
