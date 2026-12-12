import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileQuick } from "./exec.mjs";

export function getHomeDir() {
  return os.homedir();
}

export function getAgentConnectHome() {
  return process.env.AGENT_CONNECT_HOME
    ? path.resolve(process.env.AGENT_CONNECT_HOME)
    : path.join(getHomeDir(), ".agent-connect");
}

export function getWellKnownBinDirs() {
  const home = getHomeDir();
  return [
    path.join(home, ".local", "bin"),
    path.join(home, ".opencode", "bin"),
    path.join(home, ".grok", "bin"),
    path.join(home, ".npm-global", "bin"),
    path.join(home, ".bun", "bin"),
    path.join(home, ".cargo", "bin"),
    "/opt/homebrew/bin",
    "/usr/local/bin",
    "/usr/bin",
    "/bin",
  ];
}

export function buildChildEnv(extraEnv = {}) {
  const merged = { ...process.env, ...extraEnv };
  const currentPath = merged.PATH || "";
  const seen = new Set(currentPath.split(path.delimiter).filter(Boolean));
  const parts = [...seen];
  for (const dir of getWellKnownBinDirs()) {
    if (!seen.has(dir) && fs.existsSync(dir)) {
      seen.add(dir);
      parts.push(dir);
    }
  }
  merged.PATH = parts.join(path.delimiter);
  return merged;
}

function isExecutableFile(filePath) {
  try {
    const stat = fs.statSync(filePath);
    if (!stat.isFile()) return false;
    fs.accessSync(filePath, fs.constants.X_OK);
    return true;
  } catch {
    return false;
  }
}

/**
 * Resolve a CLI binary path cleanly even when launched by an MCP host
 * with a stripped PATH.
 * Search order:
 *   1. Explicit env var (e.g. AGENT_CONNECT_CODEX_BIN)
 *   2. Config override
 *   3. Current process.env.PATH
 *   4. Well-known directories
 */
export function resolveBinary(names, { envVar, configPath } = {}) {
  const candidates = [];
  if (envVar && process.env[envVar]) {
    candidates.push(process.env[envVar]);
  }
  if (configPath) {
    candidates.push(configPath);
  }
  for (const cand of candidates) {
    const expanded = cand.startsWith("~/")
      ? path.join(getHomeDir(), cand.slice(2))
      : cand;
    if (path.isAbsolute(expanded) || expanded.includes(path.sep)) {
      if (isExecutableFile(expanded)) return expanded;
    } else {
      const found = findInDirs(expanded, getSearchDirs());
      if (found) return found;
    }
  }

  const nameList = Array.isArray(names) ? names : [names];
  const dirs = getSearchDirs();
  for (const name of nameList) {
    const found = findInDirs(name, dirs);
    if (found) return found;
  }
  return null;
}

function getSearchDirs() {
  const pathDirs = (process.env.PATH || "")
    .split(path.delimiter)
    .filter(Boolean);
  const seen = new Set();
  const out = [];
  for (const dir of [...pathDirs, ...getWellKnownBinDirs()]) {
    if (!seen.has(dir)) {
      seen.add(dir);
      out.push(dir);
    }
  }
  return out;
}

function findInDirs(binName, dirs) {
  for (const dir of dirs) {
    const full = path.join(dir, binName);
    if (isExecutableFile(full)) return full;
  }
  return null;
}

export function resolveCwd(cwd) {
  const target = cwd
    ? cwd.startsWith("~/")
      ? path.join(getHomeDir(), cwd.slice(2))
      : path.resolve(cwd)
    : process.cwd();
  if (!fs.existsSync(target)) {
    throw new Error(`Working directory does not exist: ${target}`);
  }
  const stat = fs.statSync(target);
  if (!stat.isDirectory()) {
    throw new Error(`Working path is not a directory: ${target}`);
  }
  return target;
}

export async function isGitRepo(dir) {
  const res = await execFileQuick(
    "git",
    ["rev-parse", "--is-inside-work-tree"],
    { cwd: dir, timeoutMs: 5000 }
  );
  return res.ok && res.stdout.trim() === "true";
}

export async function getGitRoot(dir) {
  const res = await execFileQuick("git", ["rev-parse", "--show-toplevel"], {
    cwd: dir,
    timeoutMs: 5000,
  });
  if (!res.ok) return null;
  return res.stdout.trim() || null;
}
