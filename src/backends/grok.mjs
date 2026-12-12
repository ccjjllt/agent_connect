import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileQuick } from "../utils/exec.mjs";
import { buildChildEnv, resolveBinary } from "../utils/paths.mjs";
import {
  appendRollingTail,
  parseContextWindow,
  parseTomlSections,
} from "../utils/text.mjs";
import {
  createTempFile,
  filterModels,
  normalizePermissionMode,
  pushBoundedEvent,
} from "./base.mjs";

const CACHE_TTL_MS = 60_000;
const versionCache = new Map();
let cliModelsCache = { ts: 0, binPath: null, homeDir: null, info: null };

const CAPABILITIES = {
  modelSelection: true,
  reasoningEffort: true,
  sessionResume: true,
  sessionFork: true,
  nativeReview: false,
  structuredOutput: true,
  worktreeIsolation: true,
  imageInput: false,
  agentProfiles: true,
  contextWindow: true,
};

function getGrokHome() {
  return process.env.GROK_HOME
    ? path.resolve(process.env.GROK_HOME)
    : path.join(os.homedir(), ".grok");
}

function readGrokConfig(homeDir = getGrokHome()) {
  try {
    const p = path.join(homeDir, "config.toml");
    if (!fs.existsSync(p)) return { defaultModel: null, defaultReasoningEffort: null };
    const parsed = parseTomlSections(fs.readFileSync(p, "utf8"));
    return {
      defaultModel: parsed.models?.default || parsed._root?.model || null,
      defaultReasoningEffort:
        parsed.models?.default_reasoning_effort || parsed._root?.reasoning_effort || null,
    };
  } catch {
    return { defaultModel: null, defaultReasoningEffort: null };
  }
}

function stripTomlInlineComment(line) {
  let quote = null;
  let escaped = false;
  for (let i = 0; i < line.length; i += 1) {
    const ch = line[i];
    if (escaped) {
      escaped = false;
      continue;
    }
    if (ch === "\\" && quote === '"') {
      escaped = true;
      continue;
    }
    if (quote) {
      if (ch === quote) quote = null;
      continue;
    }
    if (ch === '"' || ch === "'") {
      quote = ch;
      continue;
    }
    if (ch === "#") {
      return line.slice(0, i).trim();
    }
  }
  return line.trim();
}

export function upsertModelContextWindowToml(tomlText, targetModel, tokens) {
  const lines = tomlText ? tomlText.split(/\r?\n/) : [];
  const headerMatches = new Set([
    `[model.${JSON.stringify(targetModel)}]`,
    `[model.${targetModel}]`,
    `[model.'${targetModel}']`,
  ]);

  let inTargetSection = false;
  let foundSection = false;
  let replacedKey = false;
  const out = [];

  for (let i = 0; i < lines.length; i += 1) {
    const line = lines[i];
    const cleanLine = stripTomlInlineComment(line);

    if (cleanLine.startsWith("[") && cleanLine.endsWith("]")) {
      if (inTargetSection && !replacedKey) {
        out.push(`context_window = ${tokens}`);
        replacedKey = true;
      }
      inTargetSection = headerMatches.has(cleanLine);
      if (inTargetSection) foundSection = true;
      out.push(line);
      continue;
    }

    if (inTargetSection && /^\s*context_window\s*=/.test(cleanLine)) {
      out.push(`context_window = ${tokens}`);
      replacedKey = true;
      continue;
    }

    out.push(line);
  }

  if (inTargetSection && !replacedKey) {
    out.push(`context_window = ${tokens}`);
  }

  if (!foundSection) {
    if (out.length > 0 && out[out.length - 1] !== "") {
      out.push("");
    }
    out.push(`[model.${JSON.stringify(targetModel)}]`);
    out.push(`context_window = ${tokens}`);
  }

  return out.join("\n").replace(/\n+$/, "") + "\n";
}

function createGrokConfigOverlay(realGrokHome, targetModel, tokens) {
  const overlayDir = fs.mkdtempSync(path.join(os.tmpdir(), "agent-connect-grokhome-"));
  let baseToml = "";

  if (realGrokHome) {
    fs.mkdirSync(realGrokHome, { recursive: true });
    fs.mkdirSync(path.join(realGrokHome, "sessions"), { recursive: true });
    for (const entry of fs.readdirSync(realGrokHome)) {
      if (entry === "config.toml" || entry.endsWith(".lock")) continue;
      const src = path.join(realGrokHome, entry);
      const dst = path.join(overlayDir, entry);
      try {
        fs.symlinkSync(src, dst);
      } catch {
        // ignore non-symlinkable transient entries
      }
    }
    const cfgPath = path.join(realGrokHome, "config.toml");
    if (fs.existsSync(cfgPath)) {
      baseToml = fs.readFileSync(cfgPath, "utf8");
    }
  }

  const nextToml = upsertModelContextWindowToml(baseToml, targetModel, tokens);
  fs.writeFileSync(path.join(overlayDir, "config.toml"), nextToml, "utf8");
  return overlayDir;
}

function readGrokModelsCache(homeDir = getGrokHome()) {
  const cachePath = path.join(homeDir, "models_cache.json");
  if (!fs.existsSync(cachePath)) return { models: [], defaultModel: null };
  try {
    const raw = JSON.parse(fs.readFileSync(cachePath, "utf8"));
    const map = raw.models && typeof raw.models === "object" ? raw.models : {};
    const models = [];
    for (const [key, entry] of Object.entries(map)) {
      const info = entry?.info || entry || {};
      const id = info.id || info.model || key;
      const efforts = Array.isArray(info.reasoning_efforts)
        ? info.reasoning_efforts
            .map((e) => (typeof e === "string" ? e : e.value || e.id))
            .filter(Boolean)
        : [];
      models.push({
        id,
        name: info.name || id,
        provider: info.model_family || "xai",
        description: info.description || "",
        context_window: info.context_window ?? null,
        context_windows: Array.isArray(info.context_windows)
          ? info.context_windows
          : info.context_window
          ? [info.context_window]
          : [],
        reasoning_efforts: efforts,
        default_reasoning_effort: info.reasoning_effort ?? null,
        hidden: Boolean(info.hidden),
      });
    }
    return { models, defaultModel: null };
  } catch {
    return { models: [], defaultModel: null };
  }
}

function parseGrokModelsCliOutput(output) {
  let defaultModel = null;
  const models = [];
  const lines = String(output || "").split(/\r?\n/);
  const unauthenticated = /not authenticated/i.test(output || "");

  for (const rawLine of lines) {
    const line = rawLine.trim();
    const defMatch = line.match(/^Default model:\s*(.+)$/i);
    if (defMatch) {
      defaultModel = defMatch[1].trim();
      continue;
    }
    const itemMatch = line.match(/^[\*\-]\s+([^\s(]+)(?:\s+\(default\))?/);
    if (itemMatch) {
      const id = itemMatch[1].trim();
      models.push({
        id,
        name: id,
        provider: "xai",
        description: "",
        context_window: null,
        reasoning_efforts: [],
        default_reasoning_effort: null,
        hidden: false,
      });
    }
  }
  return { defaultModel, models, unauthenticated };
}

function mergeGrokModels(cacheModels, cliModels) {
  const byId = new Map();
  for (const m of cacheModels) {
    byId.set(m.id, { ...m });
  }
  for (const m of cliModels) {
    if (!byId.has(m.id)) {
      byId.set(m.id, m);
    }
  }
  return Array.from(byId.values());
}

async function fetchGrokCliModels(binPath, refresh = false) {
  const homeDir = getGrokHome();
  const now = Date.now();
  if (
    !refresh &&
    cliModelsCache.info &&
    cliModelsCache.binPath === binPath &&
    cliModelsCache.homeDir === homeDir &&
    now - cliModelsCache.ts < CACHE_TTL_MS
  ) {
    return cliModelsCache.info;
  }
  const modRes = await execFileQuick(binPath, ["models"], {
    env: buildChildEnv(),
    timeoutMs: 8000,
  });
  const info = parseGrokModelsCliOutput(`${modRes.stdout || ""}\n${modRes.stderr || ""}`);
  if (modRes.ok || !info.unauthenticated) {
    cliModelsCache = { ts: now, binPath, homeDir, info };
  }
  return info;
}

export const grokBackend = {
  id: "grok",
  displayName: "Grok CLI",
  capabilities: CAPABILITIES,

  resolveBin(config) {
    return resolveBinary(["grok", "grok-cli"], {
      envVar: "AGENT_CONNECT_GROK_BIN",
      configPath: config?.backends?.grok?.binPath,
    });
  },

  async detect(config) {
    const binPath = this.resolveBin(config);
    const grokCfg = readGrokConfig();
    const cached = readGrokModelsCache();
    let version = binPath ? versionCache.get(binPath) || null : null;
    let cliInfo = { defaultModel: null, models: [], unauthenticated: false };

    if (binPath) {
      const [verRes, modInfo] = await Promise.all([
        version
          ? Promise.resolve({ ok: true, stdout: version })
          : execFileQuick(binPath, ["--version"], { env: buildChildEnv(), timeoutMs: 5000 }),
        fetchGrokCliModels(binPath, false),
      ]);
      if (verRes.ok) {
        version = verRes.stdout.trim() || null;
        if (version) versionCache.set(binPath, version);
      }
      cliInfo = modInfo;
    }

    const mergedModels = mergeGrokModels(cached.models, cliInfo.models);
    const authenticated = Boolean(binPath) && !cliInfo.unauthenticated;
    const authNote = !binPath
      ? "Grok CLI binary not found"
      : cliInfo.unauthenticated
      ? "Grok CLI is not authenticated. Run 'grok login' in terminal to sign in."
      : "Authenticated";

    return {
      id: this.id,
      displayName: this.displayName,
      installed: Boolean(binPath),
      binPath,
      version,
      authenticated,
      authNote,
      defaultModel:
        config?.backends?.grok?.defaultModel ||
        grokCfg.defaultModel ||
        cliInfo.defaultModel ||
        null,
      defaultReasoningEffort: grokCfg.defaultReasoningEffort || null,
      modelCount: mergedModels.filter((m) => !m.hidden).length,
      totalModelCount: mergedModels.length,
      capabilities: CAPABILITIES,
    };
  },

  async listModels(config, opts = {}) {
    const binPath = this.resolveBin(config);
    const grokCfg = readGrokConfig();
    const cached = readGrokModelsCache();
    let cliInfo = { defaultModel: null, models: [], unauthenticated: false };
    if (binPath) {
      cliInfo = await fetchGrokCliModels(binPath, Boolean(opts.refresh));
    }
    const merged = mergeGrokModels(cached.models, cliInfo.models);
    return {
      backend: this.id,
      default_model:
        config?.backends?.grok?.defaultModel ||
        grokCfg.defaultModel ||
        cliInfo.defaultModel ||
        null,
      authenticated: !cliInfo.unauthenticated,
      models: filterModels(merged, opts),
      source: path.join(getGrokHome(), "models_cache.json"),
    };
  },

  async buildInvocation(req, ctx = {}) {
    const config = ctx.config || {};
    const bin = this.resolveBin(config);
    if (!bin) {
      throw new Error("grok binary not found in PATH or ~/.grok/bin");
    }

    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
    );
    const cleanupPaths = [];

    let promptContent = String(req.prompt ?? "");
    if (Array.isArray(req.files) && req.files.length > 0) {
      promptContent += `\n\nReferenced files:\n${req.files.map((f) => `- ${f}`).join("\n")}`;
    }

    const promptFile = createTempFile("grok-prompt", "prompt.md", promptContent);
    cleanupPaths.push(promptFile.dir);

    const args = [
      "--prompt-file",
      promptFile.filePath,
      "--cwd",
      req.cwd,
      "--output-format",
      "streaming-json",
    ];

    if (req.session_id) {
      args.push("-r", req.session_id);
      if (req.fork) args.push("--fork-session");
    } else if (req.named_session_id) {
      args.push("-s", req.named_session_id);
    }

    const model = req.model || config?.backends?.grok?.defaultModel;
    if (model) {
      args.push("-m", model);
    }

    const extraEnv = { ...(req.env || {}) };
    const contextTokens = parseContextWindow(req.context_window);
    if (contextTokens) {
      const realGrokHome = extraEnv.GROK_HOME
        ? path.resolve(extraEnv.GROK_HOME)
        : getGrokHome();
      const grokCfg = readGrokConfig(realGrokHome);
      const cached = readGrokModelsCache(realGrokHome);
      const fallbackModel = cached.models.find((m) => !m.hidden)?.id || "grok-4.7";
      const targetModel =
        model || config?.backends?.grok?.defaultModel || grokCfg.defaultModel || fallbackModel;
      const overlayDir = createGrokConfigOverlay(realGrokHome, targetModel, contextTokens);
      cleanupPaths.push(overlayDir);
      extraEnv.GROK_HOME = overlayDir;
    }

    if (req.reasoning_effort) {
      args.push("--reasoning-effort", req.reasoning_effort);
    }

    if (req.agent_profile) {
      args.push("--agent", req.agent_profile);
    }

    if (req.system_prompt) {
      args.push("--system-prompt", req.system_prompt);
    }
    if (req.role) {
      args.push("--rules", `Your assigned role in this multi-agent session: ${req.role}`);
    }

    const disallowed = [];
    if (perm === "read_only") {
      args.push("--permission-mode", "plan");
      disallowed.push("run_terminal_cmd", "StrReplace", "search_replace", "write", "Delete");
    } else if (perm === "workspace_write") {
      args.push("--permission-mode", "acceptEdits", "--sandbox", "enabled", "--always-approve");
    } else if (perm === "auto_approve") {
      args.push("--permission-mode", "auto", "--always-approve");
    } else if (perm === "full_access") {
      args.push("--permission-mode", "bypassPermissions", "--always-approve");
    }

    const explicitlyAllowsQuestion =
      Array.isArray(req.allowed_tools) && req.allowed_tools.includes("ask_user_question");
    if (!explicitlyAllowsQuestion && !disallowed.includes("ask_user_question")) {
      disallowed.push("ask_user_question");
    }

    if (Array.isArray(req.allowed_tools) && req.allowed_tools.length > 0) {
      args.push("--tools", req.allowed_tools.join(","));
    }

    if (Array.isArray(req.disallowed_tools) && req.disallowed_tools.length > 0) {
      for (const t of req.disallowed_tools) {
        if (!disallowed.includes(t)) disallowed.push(t);
      }
    }

    if (disallowed.length > 0) {
      args.push("--disallowed-tools", disallowed.join(","));
    }

    if (req.output_schema) {
      const schemaStr =
        typeof req.output_schema === "string"
          ? req.output_schema
          : JSON.stringify(req.output_schema);
      args.push("--json-schema", schemaStr);
    }

    if (req.max_turns) {
      args.push("--max-turns", String(req.max_turns));
    }

    if (Array.isArray(config?.backends?.grok?.extraArgs)) {
      args.push(...config.backends.grok.extraArgs);
    }
    if (Array.isArray(req.extra_args)) {
      args.push(...req.extra_args);
    }

    return {
      bin,
      args,
      stdinText: null,
      cwd: req.cwd,
      env: buildChildEnv(extraEnv),
      cleanupPaths,
      outputFilePath: null,
      parserMode: "jsonl",
    };
  },

  createOutputParser() {
    let sessionId = null;
    let stopReason = null;
    let requestId = null;
    const textChunks = [];
    const thoughtChunks = [];
    const events = [];
    const rawNonJsonLines = [];
    const errors = [];
    let sawJsonEvent = false;
    let usage = null;
    let liveTextPreview = "";
    let liveReasoningPreview = "";

    return {
      feedLine(line) {
        const trimmed = line.trim();
        if (!trimmed) return;

        let ev;
        try {
          ev = JSON.parse(trimmed);
        } catch {
          rawNonJsonLines.push(line);
          return;
        }
        sawJsonEvent = true;

        if (ev.sessionId || ev.session_id) {
          sessionId = ev.sessionId || ev.session_id;
        }

        if (ev.type === "available_commands") {
          return;
        }

        if (ev.type === "text" && typeof ev.data === "string") {
          textChunks.push(ev.data);
          liveTextPreview = appendRollingTail(liveTextPreview, ev.data, 4096);
          return;
        }

        if (ev.type === "thought" && typeof ev.data === "string") {
          thoughtChunks.push(ev.data);
          liveReasoningPreview = appendRollingTail(liveReasoningPreview, ev.data, 4096);
          const nowIso = new Date().toISOString();
          const lastEv = events.length > 0 ? events[events.length - 1] : null;
          if (lastEv && lastEv.type === "thought") {
            lastEv.summary = appendRollingTail(lastEv.summary, ev.data, 180);
            lastEv.timestamp = nowIso;
          } else {
            pushBoundedEvent(events, {
              type: "thought",
              summary: ev.data.slice(0, 180),
              timestamp: nowIso,
            });
          }
          return;
        }

        if (ev.type === "end") {
          stopReason = ev.stopReason || "EndTurn";
          requestId = ev.requestId || null;
          if (ev.usage) usage = ev.usage;
          return;
        }

        if (ev.type === "error" || ev.error) {
          const msg = ev.message || ev.error?.message || ev.error || JSON.stringify(ev);
          errors.push(String(msg));
          pushBoundedEvent(events, {
            type: "error",
            summary: String(msg),
            timestamp: new Date().toISOString(),
          });
          return;
        }

        // Single JSON object fallback (`{ text, stopReason, sessionId, requestId }`)
        if (typeof ev.text === "string") {
          textChunks.push(ev.text);
          liveTextPreview = appendRollingTail(liveTextPreview, ev.text, 4096);
          if (ev.stopReason) stopReason = ev.stopReason;
          if (ev.requestId) requestId = ev.requestId;
          return;
        }

        if (ev.type) {
          pushBoundedEvent(events, {
            type: ev.type,
            summary: String(ev.tool || ev.name || ev.data || ev.type).slice(0, 180),
            timestamp: new Date().toISOString(),
          });
        }
      },

      getLiveSessionId() {
        return sessionId;
      },

      getLiveEvents() {
        return events;
      },

      getLiveText() {
        return liveTextPreview.trim();
      },

      getLiveReasoning() {
        return liveReasoningPreview.trim();
      },

      finalize({ stdout = "", stderr = "", exitCode } = {}) {
        let text = textChunks.join("").trim();
        if (!text && rawNonJsonLines.length > 0) {
          text = rawNonJsonLines.join("\n").trim();
        }
        if (!text && !sawJsonEvent && errors.length === 0 && stdout.trim()) {
          text = stdout.trim();
        }
        return {
          text,
          reasoning: thoughtChunks.join("").trim(),
          sessionId,
          usage,
          requestId,
          stopReason: stopReason || (exitCode === 0 ? "EndTurn" : "Error"),
          error: errors.length > 0 ? errors.join("\n") : exitCode !== 0 ? stderr.trim() : null,
          events,
        };
      },
    };
  },
};
