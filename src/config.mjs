import fs from "node:fs";
import path from "node:path";
import { getAgentConnectHome } from "./utils/paths.mjs";

export const DEFAULT_CONFIG = {
  defaultTimeoutMs: 0,
  defaultWaitTimeoutMs: 120000,
  defaultTransport: "auto",
  liveSessionIdleMs: 900000,
  maxConcurrency: 4,
  maxStoredAgents: 200,
  maxEventBuffer: 200,
  maxResponseChars: 40000,
  defaultPermissionMode: "auto_approve",
  backends: {
    codex: {},
    opencode: {
      standalone: false,
    },
    grok: {},
  },
};

function readJsonIfExists(filePath) {
  try {
    if (!fs.existsSync(filePath)) return null;
    const raw = fs.readFileSync(filePath, "utf8");
    const parsed = JSON.parse(raw);
    return parsed && typeof parsed === "object" ? parsed : null;
  } catch {
    return null;
  }
}

function mergeConfig(base, override) {
  if (!override || typeof override !== "object") return base;
  const merged = {
    ...base,
    ...override,
    backends: {
      codex: { ...(base.backends?.codex || {}), ...(override.backends?.codex || {}) },
      opencode: { ...(base.backends?.opencode || {}), ...(override.backends?.opencode || {}) },
      grok: { ...(base.backends?.grok || {}), ...(override.backends?.grok || {}) },
    },
  };
  return merged;
}

export function loadConfig(cwd = process.cwd()) {
  let config = mergeConfig({}, DEFAULT_CONFIG);
  const globalPath = path.join(getAgentConnectHome(), "config.json");
  const globalCfg = readJsonIfExists(globalPath);
  if (globalCfg) {
    config = mergeConfig(config, globalCfg);
  }
  if (cwd) {
    const projectPath = path.join(cwd, ".agent-connect.json");
    const projectCfg = readJsonIfExists(projectPath);
    if (projectCfg) {
      config = mergeConfig(config, projectCfg);
    }
  }
  return config;
}
