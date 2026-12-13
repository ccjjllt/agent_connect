#!/usr/bin/env node
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { fileURLToPath } from "node:url";
import { createBridgeContext } from "../src/index.mjs";
import { execFileQuick } from "../src/utils/exec.mjs";
import { buildChildEnv, resolveBinary } from "../src/utils/paths.mjs";

const __filename = fileURLToPath(import.meta.url);
const __dirname = path.dirname(__filename);
const PROJECT_ROOT = path.resolve(__dirname, "..");
const BIN_PATH = path.resolve(__dirname, "agent-connect.mjs");
const STATUSLINE_PATH = path.resolve(__dirname, "statusline.mjs");
const CUSTOM_AGENTS = ["codex-agent", "opencode-agent", "grok-agent"];

const BOOLEAN_FLAGS = new Set([
  "json",
  "refresh",
  "include-hidden",
  "worktree",
  "uninstall",
  "force-statusline",
  "help",
  "h",
]);

function parseArgs(argv) {
  const flags = {};
  const positional = [];
  for (let i = 0; i < argv.length; i += 1) {
    const arg = argv[i];
    if (arg === "--") {
      positional.push(...argv.slice(i + 1));
      break;
    }
    if (arg.startsWith("--")) {
      const key = arg.slice(2);
      const eqIdx = key.indexOf("=");
      if (eqIdx !== -1) {
        flags[key.slice(0, eqIdx)] = key.slice(eqIdx + 1);
      } else if (BOOLEAN_FLAGS.has(key)) {
        flags[key] = true;
      } else {
        const next = argv[i + 1];
        if (next !== undefined && !next.startsWith("--")) {
          flags[key] = next;
          i += 1;
        } else {
          flags[key] = true;
        }
      }
    } else if (arg.startsWith("-") && arg.length === 2) {
      const short = arg.slice(1);
      if (BOOLEAN_FLAGS.has(short)) {
        flags[short] = true;
      } else {
        const next = argv[i + 1];
        if (next !== undefined) {
          flags[short] = next;
          i += 1;
        } else {
          flags[short] = true;
        }
      }
    } else {
      positional.push(arg);
    }
  }
  return { flags, positional };
}

function getAgyMcpConfigPath() {
  return path.join(os.homedir(), ".gemini", "config", "mcp_config.json");
}

function getAgySkillTargetPath() {
  return path.join(
    os.homedir(),
    ".gemini",
    "config",
    "skills",
    "agent-connect",
    "SKILL.md"
  );
}

function getAgyAgentsDir() {
  return path.join(os.homedir(), ".gemini", "config", "agents");
}

function getAgySettingsPath() {
  return path.join(os.homedir(), ".gemini", "antigravity-cli", "settings.json");
}

function readAgySettings() {
  try {
    const p = getAgySettingsPath();
    if (!fs.existsSync(p)) return null;
    return JSON.parse(fs.readFileSync(p, "utf8"));
  } catch {
    return null;
  }
}

function getStatusLineInfo() {
  const settings = readAgySettings();
  const sl = settings?.statusLine;
  const cmd = typeof sl?.command === "string" ? sl.command : "";
  const isAgentConnect = cmd.includes("agent-connect") || cmd.includes("statusline.mjs");
  return {
    configured: Boolean(sl && sl.enabled !== false && isAgentConnect),
    stack_with_default: Boolean(sl?.stack_with_default),
    command: cmd || null,
    settings_path: getAgySettingsPath(),
  };
}

function getInstalledCustomAgents() {
  const dir = getAgyAgentsDir();
  return CUSTOM_AGENTS.filter(
    (name) =>
      fs.existsSync(path.join(dir, `${name}.md`)) ||
      fs.existsSync(path.join(dir, name, "agent.md"))
  );
}

function isRegisteredInAgyConfig() {
  try {
    const p = getAgyMcpConfigPath();
    if (!fs.existsSync(p)) return false;
    const raw = JSON.parse(fs.readFileSync(p, "utf8"));
    return Boolean(raw?.mcpServers?.["agent-connect"]);
  } catch {
    return false;
  }
}

async function cmdDoctor(flags) {
  const ctx = createBridgeContext();
  const backends = await ctx.registry.listBackends(ctx.config);
  const agyBin = resolveBinary("agy");
  const mcpRegistered = isRegisteredInAgyConfig();
  const skillInstalled = fs.existsSync(getAgySkillTargetPath());
  const statusLine = getStatusLineInfo();
  const installedAgents = getInstalledCustomAgents();

  const report = {
    node: process.version,
    project_root: PROJECT_ROOT,
    backends,
    antigravity: {
      agy_bin: agyBin,
      mcp_registered: mcpRegistered,
      mcp_config_path: getAgyMcpConfigPath(),
      skill_installed: skillInstalled,
      skill_path: getAgySkillTargetPath(),
      status_line: statusLine,
      custom_agents: installedAgents,
    },
  };

  if (flags.json) {
    console.log(JSON.stringify(report, null, 2));
    return;
  }

  console.log(`Agent Connect Doctor (Node ${process.version})`);
  console.log("=".repeat(50));
  for (const b of backends) {
    const status = b.installed
      ? b.authenticated
        ? "READY"
        : "INSTALLED (NEEDS AUTH)"
      : "MISSING";
    console.log(`\n[${b.id}] ${status}`);
    console.log(`  bin:           ${b.binPath || "(not found)"}`);
    console.log(`  version:       ${b.version || "-"}`);
    console.log(`  defaultModel:  ${b.defaultModel || "-"}`);
    console.log(`  models:        ${b.modelCount} visible (${b.totalModelCount} total)`);
    console.log(`  auth:          ${b.authNote}`);
  }
  console.log("\n[antigravity integration]");
  console.log(`  agy binary:    ${agyBin || "(not found)"}`);
  console.log(`  MCP server:    ${mcpRegistered ? "registered (agent-connect)" : "not registered (run: agent-connect install-agy)"}`);
  console.log(`  Skill:         ${skillInstalled ? getAgySkillTargetPath() : "not installed"}`);
  console.log(
    `  StatusLine:    ${
      statusLine.configured
        ? `enabled (stack_with_default=${statusLine.stack_with_default})`
        : "not configured (run: agent-connect install-agy)"
    }`
  );
  console.log(
    `  Subagents:     ${
      installedAgents.length > 0 ? installedAgents.join(", ") : "not installed"
    }`
  );
}

async function cmdModels(positional, flags) {
  const ctx = createBridgeContext();
  const backend = positional[0] || flags.backend || "all";
  const res = await ctx.registry.listModels(ctx.config, {
    backend,
    query: flags.query || flags.q,
    provider: flags.provider || flags.p,
    includeHidden: Boolean(flags["include-hidden"]),
    refresh: Boolean(flags.refresh),
  });

  if (flags.json) {
    console.log(JSON.stringify(res, null, 2));
    return;
  }

  const list = res.backends ? res.backends : [res];
  for (const entry of list) {
    console.log(`\n=== ${entry.backend.toUpperCase()} (${entry.models.length} models) ===`);
    if (entry.default_model) {
      console.log(`Default: ${entry.default_model}`);
    }
    for (const m of entry.models) {
      const efforts =
        m.reasoning_efforts && m.reasoning_efforts.length > 0
          ? ` [efforts: ${m.reasoning_efforts.join(",")}]`
          : "";
      const ctxWinList =
        Array.isArray(m.context_windows) && m.context_windows.length > 1
          ? ` (${m.context_windows.map((w) => `${Math.round(w / 1000)}k`).join("/")})`
          : m.context_window
          ? ` (${Math.round(m.context_window / 1000)}k)`
          : "";
      console.log(`  - ${m.id}${ctxWinList}${efforts}`);
    }
    if (Array.isArray(entry.agents) && entry.agents.length > 0) {
      console.log(`Agents: ${entry.agents.map((a) => `${a.id} (${a.mode})`).join(", ")}`);
    }
  }
}

async function cmdRun(positional, flags) {
  const backend = positional[0] || flags.backend;
  const prompt = flags.prompt || flags.p || positional.slice(1).join(" ");
  if (!backend || !prompt) {
    console.error("Usage: agent-connect run <codex|opencode|grok> --prompt \"...\" [--model ...] [--effort ...] [--context-window 500k] [--timeout-ms 0] [--wait-timeout 120000] [--cwd ...] [--mode ...] [--worktree]");
    process.exit(1);
  }
  const ctx = createBridgeContext();
  const res = await ctx.runner.runAgent({
    backend,
    prompt,
    model: flags.model || flags.m,
    reasoning_effort: flags.effort || flags["reasoning-effort"],
    context_window: flags["context-window"] || flags.context_window,
    timeout_ms:
      flags.timeout !== undefined
        ? Number(flags.timeout)
        : flags["timeout-ms"] !== undefined
        ? Number(flags["timeout-ms"])
        : undefined,
    wait_timeout_ms:
      flags["wait-timeout"] !== undefined
        ? Number(flags["wait-timeout"])
        : 0,
    cwd: flags.cwd,
    permission_mode: flags.mode || flags["permission-mode"],
    role: flags.role,
    worktree: Boolean(flags.worktree),
  });
  if (flags.json) {
    console.log(JSON.stringify(res, null, 2));
    return;
  }
  console.log(`Status: ${res.status} | Backend: ${res.backend} | Model: ${res.model || "(default)"} | Session: ${res.session_id || "-"}`);
  if (res.error) console.error(`Error: ${res.error}`);
  if (res.output_text) {
    console.log("\n" + res.output_text);
  }
  if (res.status !== "completed") process.exitCode = 1;
}

async function cmdInstallAgy(flags) {
  const agyBin = resolveBinary("agy");
  const skillSrc = path.join(PROJECT_ROOT, "antigravity", "skills", "agent-connect", "SKILL.md");
  const skillDst = getAgySkillTargetPath();
  const agentsDir = getAgyAgentsDir();
  const settingsPath = getAgySettingsPath();

  if (flags.uninstall) {
    if (agyBin) {
      await execFileQuick(agyBin, ["mcp", "remove", "agent-connect"], {
        env: buildChildEnv(),
        timeoutMs: 10000,
      });
    } else {
      const cfgPath = getAgyMcpConfigPath();
      if (fs.existsSync(cfgPath)) {
        const cfg = JSON.parse(fs.readFileSync(cfgPath, "utf8"));
        if (cfg.mcpServers?.["agent-connect"]) {
          delete cfg.mcpServers["agent-connect"];
          fs.writeFileSync(cfgPath, JSON.stringify(cfg, null, 2) + "\n", "utf8");
        }
      }
    }
    const skillDir = path.dirname(skillDst);
    if (fs.existsSync(skillDir)) {
      fs.rmSync(skillDir, { recursive: true, force: true });
    }
    for (const name of CUSTOM_AGENTS) {
      fs.rmSync(path.join(agentsDir, `${name}.md`), { force: true });
      fs.rmSync(path.join(agentsDir, name), { recursive: true, force: true });
    }
    const settings = readAgySettings();
    if (settings?.statusLine) {
      const cmd = String(settings.statusLine.command || "");
      if (cmd.includes("agent-connect") || cmd.includes("statusline.mjs")) {
        delete settings.statusLine;
        fs.writeFileSync(settingsPath, JSON.stringify(settings, null, 2) + "\n", "utf8");
      }
    }
    console.log("Uninstalled agent-connect MCP server, skill, custom agents, and statusLine.");
    return;
  }

  // Register MCP server via `agy mcp add` using absolute Node & script paths
  if (agyBin) {
    const res = await execFileQuick(
      agyBin,
      ["mcp", "add", "agent-connect", process.execPath, BIN_PATH, "serve"],
      { env: buildChildEnv(), timeoutMs: 15000 }
    );
    if (!res.ok) {
      throw new Error(`agy mcp add failed: ${res.error || res.stderr || res.stdout}`);
    }
  } else {
    const cfgPath = getAgyMcpConfigPath();
    fs.mkdirSync(path.dirname(cfgPath), { recursive: true });
    let cfg = { mcpServers: {} };
    if (fs.existsSync(cfgPath)) {
      cfg = JSON.parse(fs.readFileSync(cfgPath, "utf8"));
      cfg.mcpServers = cfg.mcpServers || {};
    }
    cfg.mcpServers["agent-connect"] = {
      command: process.execPath,
      args: [BIN_PATH, "serve"],
    };
    fs.writeFileSync(cfgPath, JSON.stringify(cfg, null, 2) + "\n", "utf8");
  }

  // Install progressive-disclosure Antigravity skill
  fs.mkdirSync(path.dirname(skillDst), { recursive: true });
  fs.copyFileSync(skillSrc, skillDst);

  // Install native Antigravity subagent wrappers (codex-agent, opencode-agent, grok-agent)
  fs.mkdirSync(agentsDir, { recursive: true });
  const installedAgents = [];
  for (const name of CUSTOM_AGENTS) {
    const src = path.join(PROJECT_ROOT, "antigravity", "agents", `${name}.md`);
    const dst = path.join(agentsDir, `${name}.md`);
    if (fs.existsSync(src)) {
      fs.copyFileSync(src, dst);
      installedAgents.push(name);
    }
  }

  // Configure stacked Antigravity statusLine in ~/.gemini/antigravity-cli/settings.json
  const statusLineCmd = `${process.execPath} ${STATUSLINE_PATH}`;
  fs.mkdirSync(path.dirname(settingsPath), { recursive: true });
  const settings = readAgySettings() || {};
  const existingCmd = String(settings.statusLine?.command || "");
  const isOurs = existingCmd.includes("agent-connect") || existingCmd.includes("statusline.mjs");
  let statusLineState = "skipped (custom statusLine already configured; pass --force-statusline to overwrite)";

  if (!settings.statusLine || isOurs || flags["force-statusline"]) {
    settings.statusLine = {
      type: "command",
      command: statusLineCmd,
      padding: 0,
      enabled: true,
      stack_with_default: true,
    };
    fs.writeFileSync(settingsPath, JSON.stringify(settings, null, 2) + "\n", "utf8");
    statusLineState = `${statusLineCmd} (stack_with_default: true)`;
  }

  console.log("Installed agent-connect for Antigravity CLI:");
  console.log(`  MCP command: ${process.execPath} ${BIN_PATH} serve`);
  console.log(`  Skill path:  ${skillDst}`);
  console.log(`  Subagents:   ${installedAgents.join(", ")}`);
  console.log(`  StatusLine:  ${statusLineState}`);
}

function printHelp() {
  console.log(`agent-connect - Lightweight MCP bridge for codex, opencode, and grok

Usage:
  agent-connect [serve]                 Start MCP stdio server (default)
  agent-connect statusline              Render live Antigravity statusLine output
  agent-connect doctor [--json]         Check installed CLIs, auth, models, and agy setup
  agent-connect models [backend]        List/filter models (backend: all|codex|opencode|grok)
  agent-connect run <backend> -p "..."  Run a quick one-shot turn from terminal
  agent-connect install-agy             Register MCP, skill, native subagents & statusLine in agy
  agent-connect install-agy --uninstall Remove MCP, skill, native subagents & statusLine from agy
`);
}

async function main() {
  const argv = process.argv.slice(2);
  const sub = argv[0];

  if (!sub || sub === "serve") {
    const ctx = createBridgeContext();
    const serverHandle = ctx.startMcpServer();
    const shutdown = () => {
      try {
        serverHandle.stop();
      } catch {
        // ignore
      }
      process.exit(0);
    };
    process.once("SIGINT", shutdown);
    process.once("SIGTERM", shutdown);
    return;
  }

  if (sub === "statusline") {
    await import("./statusline.mjs");
    return;
  }

  const { flags, positional } = parseArgs(argv.slice(1));
  if (sub === "-h" || sub === "--help" || sub === "help") {
    printHelp();
    return;
  }
  if (sub === "doctor") {
    await cmdDoctor(flags);
    return;
  }
  if (sub === "models") {
    await cmdModels(positional, flags);
    return;
  }
  if (sub === "run") {
    await cmdRun(positional, flags);
    return;
  }
  if (sub === "install-agy") {
    await cmdInstallAgy(flags);
    return;
  }

  console.error(`Unknown subcommand: ${sub}`);
  printHelp();
  process.exit(1);
}

main().catch((err) => {
  process.stderr.write(`[agent-connect] Fatal: ${err.stack || err.message}\n`);
  process.exit(1);
});
