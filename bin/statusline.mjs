#!/usr/bin/env node
import { execFileSync } from "node:child_process";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

const ANSI = {
  reset: "\x1b[0m",
  bold: "\x1b[1m",
  dim: "\x1b[2m",
  cyan: "\x1b[36m",
  green: "\x1b[32m",
  yellow: "\x1b[33m",
  red: "\x1b[31m",
  magenta: "\x1b[35m",
  blue: "\x1b[34m",
  gray: "\x1b[90m",
};

function getAgentConnectHome() {
  return process.env.AGENT_CONNECT_HOME
    ? path.resolve(process.env.AGENT_CONNECT_HOME)
    : path.join(os.homedir(), ".agent-connect");
}

function findSessionLiveFile(homeDir) {
  const liveDir = path.join(homeDir, "live");
  if (process.env.AGENT_CONNECT_OWNER_PID) {
    const explicit = path.join(liveDir, `${process.env.AGENT_CONNECT_OWNER_PID}.json`);
    return { path: fs.existsSync(explicit) ? explicit : null, isLegacy: false };
  }

  if (fs.existsSync(liveDir)) {
    const direct = path.join(liveDir, `${process.ppid}.json`);
    if (fs.existsSync(direct)) {
      return { path: direct, isLegacy: false };
    }
    if (process.platform !== "win32") {
      let pid = process.ppid;
      for (let depth = 0; depth < 4 && pid > 1; depth += 1) {
        try {
          const out = execFileSync("ps", ["-o", "ppid=", "-p", String(pid)], {
            encoding: "utf8",
            timeout: 200,
          }).trim();
          const parent = Number(out);
          if (!parent || parent <= 1 || parent === pid) break;
          const candidate = path.join(liveDir, `${parent}.json`);
          if (fs.existsSync(candidate)) {
            return { path: candidate, isLegacy: false };
          }
          pid = parent;
        } catch {
          break;
        }
      }
    }
    return { path: null, isLegacy: false };
  }

  const legacy = path.join(homeDir, "live.json");
  return { path: fs.existsSync(legacy) ? legacy : null, isLegacy: true };
}

function readStdinQuick(maxWaitMs = 80) {
  return new Promise((resolve) => {
    if (process.stdin.isTTY) {
      resolve("");
      return;
    }
    let buf = "";
    let done = false;
    const finish = () => {
      if (done) return;
      done = true;
      clearTimeout(timer);
      process.stdin.removeAllListeners("data");
      process.stdin.removeAllListeners("end");
      process.stdin.removeAllListeners("error");
      try {
        process.stdin.pause();
      } catch {
        // ignore
      }
      resolve(buf);
    };
    const timer = setTimeout(finish, maxWaitMs);
    timer.unref();
    process.stdin.setEncoding("utf8");
    process.stdin.on("data", (chunk) => {
      buf += chunk;
      const trimmed = buf.trim();
      if (trimmed.endsWith("}")) {
        try {
          JSON.parse(trimmed);
          finish();
        } catch {
          // wait for rest of payload
        }
      }
    });
    process.stdin.on("end", finish);
    process.stdin.on("error", finish);
    process.stdin.resume();
  });
}

function parseTs(v) {
  return typeof v === "number" ? v : Date.parse(v || 0);
}

function isPidAlive(pid) {
  if (!pid || typeof pid !== "number" || pid <= 0) return false;
  try {
    process.kill(pid, 0);
    return true;
  } catch (err) {
    return err?.code === "EPERM";
  }
}

function formatDuration(ms) {
  if (typeof ms !== "number" || !Number.isFinite(ms) || ms < 0) return "";
  if (ms < 1000) return `${Math.round(ms)}ms`;
  const secs = ms / 1000;
  if (secs < 10) return `${secs.toFixed(1)}s`;
  const totalSec = Math.round(secs);
  if (totalSec < 60) return `${totalSec}s`;
  if (totalSec < 3600) {
    const mins = Math.floor(totalSec / 60);
    const rem = totalSec % 60;
    return `${mins}m${String(rem).padStart(2, "0")}s`;
  }
  const hours = Math.floor(totalSec / 3600);
  const mins = Math.floor((totalSec % 3600) / 60);
  return `${hours}h${String(mins).padStart(2, "0")}m`;
}

function formatContextShort(tokens) {
  if (!tokens || typeof tokens !== "number") return "";
  if (tokens >= 1_000_000) {
    const m = tokens / 1_000_000;
    return Number.isInteger(m) ? `${m}m` : `${m.toFixed(1)}m`;
  }
  if (tokens >= 1000) {
    return `${Math.round(tokens / 1000)}k`;
  }
  return String(tokens);
}

function compactText(text, maxLen = 48) {
  if (!text) return "";
  const oneLine = String(text).replace(/\s+/g, " ").trim();
  if (!oneLine) return "";
  if (oneLine.length <= maxLen) return oneLine;
  return oneLine.slice(0, Math.max(1, maxLen - 1)) + "…";
}

function truncateAnsi(str, maxVisibleWidth) {
  const limit = Math.max(20, maxVisibleWidth);
  let visible = 0;
  let out = "";
  let i = 0;
  let sawAnsi = false;

  while (i < str.length) {
    if (str.charCodeAt(i) === 27 && str[i + 1] === "[") {
      const mEnd = str.indexOf("m", i);
      if (mEnd !== -1) {
        out += str.slice(i, mEnd + 1);
        sawAnsi = true;
        i = mEnd + 1;
        continue;
      }
    }
    if (visible >= limit - 1) {
      // Check if remaining string has at most 1 visible code point
      const restVisible = str.slice(i).replace(/\x1b\[[0-9;]*m/g, "");
      if ([...restVisible].length <= 1) {
        out += str.slice(i);
        break;
      }
      out += "…";
      if (sawAnsi) out += ANSI.reset;
      return out;
    }
    const cp = str.codePointAt(i);
    const step = cp !== undefined && cp > 0xffff ? 2 : 1;
    out += str.slice(i, i + step);
    visible += 1;
    i += step;
  }
  return out;
}

function statusBadge(status) {
  switch (status) {
    case "running":
      return `${ANSI.cyan}●${ANSI.reset}`;
    case "awaiting_input":
      return `${ANSI.yellow}?${ANSI.reset}`;
    case "queued":
      return `${ANSI.yellow}◌${ANSI.reset}`;
    case "completed":
      return `${ANSI.green}✓${ANSI.reset}`;
    case "failed":
    case "timed_out":
      return `${ANSI.red}✗${ANSI.reset}`;
    default:
      return `${ANSI.gray}⊘${ANSI.reset}`;
  }
}

function backendColor(backend) {
  if (backend === "codex") return ANSI.green;
  if (backend === "opencode") return ANSI.blue;
  if (backend === "grok") return ANSI.magenta;
  return ANSI.cyan;
}

function formatModelTag(agent) {
  let model = agent.model || "default";
  if (agent.backend === "opencode" && model.includes("/")) {
    model = model.slice(model.indexOf("/") + 1);
  }
  const effort =
    agent.reasoning_effort && !model.includes(`#${agent.reasoning_effort}`)
      ? agent.backend === "opencode"
        ? `#${agent.reasoning_effort}`
        : `·${agent.reasoning_effort}`
      : "";
  const ctx = agent.context_window ? `·${formatContextShort(agent.context_window)}` : "";
  return `${model}${effort}${ctx}`;
}

function formatAgentLine(agent, nowMs, termWidth) {
  const glyph = statusBadge(agent.status);
  const bColor = backendColor(agent.backend);
  const backendTag = `${bColor}[${agent.backend}]${ANSI.reset}`;
  const modelTag = `${ANSI.bold}${formatModelTag(agent)}${ANSI.reset}`;

  const label =
    agent.role || (agent.name && agent.name !== agent.agent_id ? agent.name : "");
  const labelPart = label ? ` ${ANSI.dim}(${compactText(label, 18)})${ANSI.reset}` : "";

  let timingMs = agent.duration_ms;
  if (agent.status === "running" || agent.status === "queued" || agent.status === "awaiting_input") {
    const refTs = parseTs(agent.started_at || agent.created_at);
    if (Number.isFinite(refTs)) timingMs = Math.max(0, nowMs - refTs);
  }
  const timingStr = formatDuration(timingMs);
  const badges = [];
  if (timingStr) badges.push(timingStr);
  if (agent.worktree_branch) badges.push("wt");
  if (agent.queued_messages && agent.queued_messages > 0) badges.push(`Q${agent.queued_messages}`);
  if (agent.turn_count && agent.turn_count > 1) badges.push(`T${agent.turn_count}`);
  const metaPart = badges.length > 0 ? ` ${ANSI.gray}${badges.join("·")}${ANSI.reset}` : "";

  let activity = "";
  if (agent.status === "awaiting_input") {
    const qText = agent.pending_input?.summary || "awaiting input";
    activity = ` ${ANSI.yellow}? ${compactText(qText, 38)}${ANSI.reset}`;
  } else if (agent.status === "running") {
    const lastSummary =
      typeof agent.last_event === "string" ? agent.last_event : agent.last_event?.summary;
    if (lastSummary) {
      activity = ` ${ANSI.dim}→ ${compactText(lastSummary, 36)}${ANSI.reset}`;
    } else if (agent.output_preview) {
      activity = ` ${ANSI.dim}→ ${compactText(agent.output_preview, 36)}${ANSI.reset}`;
    } else {
      activity = ` ${ANSI.dim}→ working…${ANSI.reset}`;
    }
  } else if (agent.status === "queued") {
    activity = ` ${ANSI.yellow}queued${ANSI.reset}`;
  } else if (agent.status === "failed" || agent.status === "timed_out") {
    const errTxt = agent.error_preview || agent.status;
    activity = ` ${ANSI.red}${compactText(errTxt, 40)}${ANSI.reset}`;
  } else if (agent.status === "completed") {
    if (agent.output_preview) {
      activity = ` ${ANSI.dim}→ ${compactText(agent.output_preview, 38)}${ANSI.reset}`;
    } else {
      activity = ` ${ANSI.green}done${ANSI.reset}`;
    }
  } else {
    activity = ` ${ANSI.gray}${agent.status}${ANSI.reset}`;
  }

  const idPart = ` ${ANSI.gray}${agent.agent_id}${ANSI.reset}`;
  const rawLine = `  ${glyph} ${backendTag} ${modelTag}${labelPart}${metaPart}${activity}${idPart}`;
  return truncateAnsi(rawLine, termWidth);
}

async function main() {
  const rawStdin = await readStdinQuick(80);
  let termWidth = Number(process.env.COLUMNS || 100);
  let workspaceDir = null;
  if (rawStdin.trim()) {
    try {
      const payload = JSON.parse(rawStdin.trim());
      if (typeof payload?.terminal_width === "number" && payload.terminal_width > 0) {
        termWidth = payload.terminal_width;
      }
      workspaceDir = payload?.workspace?.current_dir || payload?.cwd || null;
    } catch {
      // ignore invalid stdin payload
    }
  }
  termWidth = Math.max(40, Math.min(240, Math.floor(termWidth)));

  const homeDir = getAgentConnectHome();
  const { path: liveFile, isLegacy } = findSessionLiveFile(homeDir);
  if (!liveFile) {
    return;
  }

  let data;
  try {
    data = JSON.parse(fs.readFileSync(liveFile, "utf8"));
  } catch {
    return;
  }

  let entries = Array.isArray(data?.agents) ? data.agents : [];
  if (isLegacy && workspaceDir && entries.length > 0) {
    const normWs = path.resolve(workspaceDir);
    entries = entries.filter((a) => {
      if (!a?.cwd) return false;
      const normCwd = path.resolve(a.cwd);
      return normCwd === normWs || normCwd.startsWith(normWs + path.sep);
    });
  }
  if (entries.length === 0) return;

  const nowMs = Date.now();
  const recentSec = Math.max(
    0,
    Number(process.env.AGENT_CONNECT_STATUSLINE_RECENT_SEC ?? 180)
  );
  const recentWindowMs = recentSec * 1000;

  const active = [];
  const recent = [];

  for (const agent of entries) {
    if (!agent || !agent.agent_id) continue;
    if (agent.status === "running" || agent.status === "queued" || agent.status === "awaiting_input") {
      if (isPidAlive(agent.host_pid)) {
        active.push(agent);
      }
    } else {
      const finTs = parseTs(agent.finished_at || agent.created_at);
      if (Number.isFinite(finTs) && nowMs - finTs <= recentWindowMs) {
        recent.push(agent);
      }
    }
  }

  const shownRecent = recent.slice(0, active.length > 0 ? 3 : 4);
  const displayList = [...active, ...shownRecent];
  if (displayList.length === 0) return;

  const runningCount = active.filter((a) => a.status === "running").length;
  const awaitingCount = active.filter((a) => a.status === "awaiting_input").length;
  const queuedCount = active.filter((a) => a.status === "queued").length;
  const doneCount = shownRecent.length;

  const summaryParts = [];
  if (runningCount > 0) summaryParts.push(`${ANSI.cyan}${runningCount} running${ANSI.reset}`);
  if (awaitingCount > 0) summaryParts.push(`${ANSI.yellow}${awaitingCount} awaiting${ANSI.reset}`);
  if (queuedCount > 0) summaryParts.push(`${ANSI.yellow}${queuedCount} queued${ANSI.reset}`);
  if (doneCount > 0) summaryParts.push(`${ANSI.green}${doneCount} recent${ANSI.reset}`);

  const header = truncateAnsi(
    `${ANSI.bold}${ANSI.cyan}⚡ Agent Connect${ANSI.reset} ${ANSI.gray}(${summaryParts.join(`${ANSI.gray} · `)}${ANSI.gray})${ANSI.reset}`,
    termWidth
  );

  const maxRows = 6;
  const visibleRows = displayList.slice(0, maxRows);
  const hiddenCount = displayList.length - visibleRows.length;

  const lines = [header, ...visibleRows.map((a) => formatAgentLine(a, nowMs, termWidth))];
  if (hiddenCount > 0) {
    lines.push(truncateAnsi(`  ${ANSI.gray}+${hiddenCount} more agent(s)${ANSI.reset}`, termWidth));
  }

  process.stdout.write(lines.join("\n") + "\n");
}

main().catch(() => {
  // Never fail non-zero so Antigravity statusLine circuit breaker never trips
});
