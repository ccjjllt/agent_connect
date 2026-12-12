import { EventEmitter } from "node:events";
import fs from "node:fs";
import path from "node:path";
import { randomId } from "../backends/base.mjs";
import { getAgentConnectHome } from "../utils/paths.mjs";
import { truncateText } from "../utils/text.mjs";

export function createAgentStore({
  storePath = path.join(getAgentConnectHome(), "agents.json"),
  maxStoredAgents = 200,
  maxEventBuffer = 200,
} = {}) {
  const emitter = new EventEmitter();
  emitter.setMaxListeners(100);

  const agents = new Map();
  const runtimeControls = new Map(); // agent_id -> { cancelFn, parser, child }

  function loadFromDisk() {
    try {
      if (!fs.existsSync(storePath)) return;
      const raw = JSON.parse(fs.readFileSync(storePath, "utf8"));
      const list = Array.isArray(raw?.agents) ? raw.agents : [];
      for (const item of list) {
        if (!item || !item.agent_id) continue;
        if (item.status === "running") {
          item.status = "interrupted";
          item.error = item.error || "Previous bridge process exited while agent was running";
          item.finished_at = item.finished_at || new Date().toISOString();
        }
        agents.set(item.agent_id, item);
      }
    } catch {
      // Ignore corrupt store file and start clean
    }
  }

  function persistToDisk() {
    try {
      const dir = path.dirname(storePath);
      fs.mkdirSync(dir, { recursive: true });

      // Prune oldest non-running entries if over limit
      if (agents.size > maxStoredAgents) {
        const sorted = Array.from(agents.values()).sort((a, b) =>
          String(a.created_at).localeCompare(String(b.created_at))
        );
        for (const item of sorted) {
          if (agents.size <= maxStoredAgents) break;
          if (item.status !== "running") {
            agents.delete(item.agent_id);
          }
        }
      }

      const payload = {
        version: 1,
        updated_at: new Date().toISOString(),
        agents: Array.from(agents.values()),
      };
      const tmpPath = `${storePath}.${process.pid}.tmp`;
      fs.writeFileSync(tmpPath, JSON.stringify(payload, null, 2), "utf8");
      fs.renameSync(tmpPath, storePath);
    } catch {
      // Best-effort persistence
    }
  }

  loadFromDisk();

  function createRecord(fields = {}) {
    const now = new Date().toISOString();
    const agentId = fields.agent_id || randomId("ag");
    const record = {
      agent_id: agentId,
      name: fields.name || agentId,
      role: fields.role || null,
      tags: Array.isArray(fields.tags) ? fields.tags : [],
      backend: fields.backend,
      model: fields.model || null,
      reasoning_effort: fields.reasoning_effort || null,
      agent_profile: fields.agent_profile || null,
      permission_mode: fields.permission_mode || "workspace_write",
      cwd: fields.cwd,
      worktree: fields.worktree || null,
      session_id: fields.session_id || null,
      status: fields.status || "running",
      created_at: now,
      started_at: now,
      finished_at: null,
      duration_ms: null,
      exit_code: null,
      output_text: "",
      reasoning_summary: "",
      usage: null,
      error: null,
      stderr_tail: "",
      events: [],
      turns: [],
      git_summary: null,
    };
    agents.set(agentId, record);
    persistToDisk();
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
    if (patch.status && patch.status !== "running") {
      runtimeControls.delete(agentId);
      persistToDisk();
      emitter.emit(`done:${agentId}`, rec);
    }
    emitter.emit("change", rec);
    return rec;
  }

  function appendEvent(agentId, event) {
    const rec = agents.get(agentId);
    if (!rec) return;
    rec.events.push(event);
    if (rec.events.length > maxEventBuffer) {
      rec.events = rec.events.slice(rec.events.length - maxEventBuffer);
    }
  }

  function saveNow() {
    persistToDisk();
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
    runtimeControls.delete(agentId);
    agents.delete(agentId);
    persistToDisk();
    return true;
  }

  function prune({ maxAgeMs = 0, statuses = ["completed", "failed", "cancelled", "timed_out", "interrupted"] } = {}) {
    const now = Date.now();
    let removed = 0;
    for (const [id, rec] of agents.entries()) {
      if (rec.status === "running") continue;
      if (statuses && !statuses.includes(rec.status)) continue;
      if (maxAgeMs > 0) {
        const ts = Date.parse(rec.finished_at || rec.created_at || 0);
        if (now - ts < maxAgeMs) continue;
      }
      agents.delete(id);
      removed += 1;
    }
    if (removed > 0) persistToDisk();
    return removed;
  }

  function waitForOne(agentId, timeoutMs = 0) {
    const current = agents.get(agentId);
    if (!current) {
      return Promise.reject(new Error(`Unknown agent_id: ${agentId}`));
    }
    if (current.status !== "running") {
      return Promise.resolve(current);
    }

    return new Promise((resolve) => {
      let timer = null;
      const onDone = (rec) => {
        if (timer) clearTimeout(timer);
        resolve(rec);
      };
      emitter.once(`done:${agentId}`, onDone);

      if (timeoutMs > 0) {
        timer = setTimeout(() => {
          emitter.removeListener(`done:${agentId}`, onDone);
          resolve(agents.get(agentId));
        }, timeoutMs);
        timer.unref();
      }
    });
  }

  async function waitForMany(agentIds, { mode = "all", timeout_ms = 300000 } = {}) {
    if (!Array.isArray(agentIds) || agentIds.length === 0) {
      return { completed: [], pending: [], timed_out: false };
    }

    const start = Date.now();
    const isFinished = (id) => {
      const a = agents.get(id);
      return !a || a.status !== "running";
    };

    if (mode === "any") {
      const alreadyDone = agentIds.filter(isFinished);
      if (alreadyDone.length === 0) {
        await Promise.race([
          ...agentIds.map((id) => waitForOne(id, timeout_ms)),
        ]);
      }
    } else {
      await Promise.all(
        agentIds.map((id) => {
          const elapsed = Date.now() - start;
          const remaining = timeout_ms > 0 ? Math.max(1, timeout_ms - elapsed) : 0;
          return waitForOne(id, remaining);
        })
      );
    }

    const completed = [];
    const pending = [];
    for (const id of agentIds) {
      const rec = agents.get(id);
      if (!rec) continue;
      if (rec.status === "running") pending.push(rec);
      else completed.push(rec);
    }

    return {
      completed,
      pending,
      timed_out: pending.length > 0 && (mode === "all" || completed.length === 0),
    };
  }

  function summarize(rec, { maxOutputChars = 40000, includeEvents = false, includeTurns = false } = {}) {
    if (!rec) return null;
    const out = {
      agent_id: rec.agent_id,
      name: rec.name,
      role: rec.role,
      tags: rec.tags,
      backend: rec.backend,
      model: rec.model,
      reasoning_effort: rec.reasoning_effort,
      agent_profile: rec.agent_profile,
      permission_mode: rec.permission_mode,
      cwd: rec.cwd,
      worktree: rec.worktree,
      session_id: rec.session_id,
      status: rec.status,
      created_at: rec.created_at,
      started_at: rec.started_at,
      finished_at: rec.finished_at,
      duration_ms: rec.duration_ms,
      exit_code: rec.exit_code,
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
    appendEvent,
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
        if (a.status === "running") n += 1;
      }
      return n;
    },
    get totalCount() {
      return agents.size;
    },
  };
}
