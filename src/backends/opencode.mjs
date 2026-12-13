import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createAcpLiveSession } from "../core/live-session.mjs";
import { execFileQuick } from "../utils/exec.mjs";
import { buildChildEnv, resolveBinary } from "../utils/paths.mjs";
import { appendRollingTail } from "../utils/text.mjs";
import {
  composePromptWithRole,
  createTempFile,
  filterModels,
  normalizePermissionMode,
  pushBoundedEvent,
} from "./base.mjs";

const CAPABILITIES = {
  modelSelection: true,
  reasoningEffort: true, // via provider/model#variant
  sessionResume: true,
  sessionFork: true,
  nativeReview: false,
  structuredOutput: false,
  worktreeIsolation: true,
  imageInput: true, // via -f
  agentProfiles: true, // build, plan, explore, general, etc.
  liveSession: true,
  midTurnSteer: true,
  turnInterrupt: true,
  userInputRelay: false,
};

const CACHE_TTL_MS = 60_000;
const versionCache = new Map();
let modelsCache = { ts: 0, binPath: null, models: [] };
let agentsCache = { ts: 0, binPath: null, agents: [] };
let debugConfigCache = { ts: 0, binPath: null, metaByModel: new Map() };

function readOpencodeModelsCacheFile() {
  const metaMap = new Map();
  try {
    const cacheFile = path.join(os.homedir(), ".cache", "opencode", "models.json");
    if (!fs.existsSync(cacheFile)) return metaMap;
    const raw = JSON.parse(fs.readFileSync(cacheFile, "utf8"));
    for (const [providerId, pval] of Object.entries(raw || {})) {
      const modelsObj = pval?.models;
      if (!modelsObj || typeof modelsObj !== "object") continue;
      for (const [modelId, mval] of Object.entries(modelsObj)) {
        if (!mval || typeof mval !== "object") continue;
        const fullId = `${providerId}/${modelId}`;
        metaMap.set(fullId, {
          name: mval.name || modelId,
          context_window: mval.limit?.context ?? null,
        });
      }
    }
  } catch {
    // ignore cache parse errors
  }
  return metaMap;
}

async function fetchOpencodeDebugConfigMeta(binPath, refresh = false) {
  const now = Date.now();
  if (
    !refresh &&
    debugConfigCache.binPath === binPath &&
    debugConfigCache.metaByModel.size > 0 &&
    now - debugConfigCache.ts < CACHE_TTL_MS
  ) {
    return debugConfigCache.metaByModel;
  }
  const metaByModel = new Map();
  const res = await execFileQuick(binPath, ["debug", "config"], {
    env: buildChildEnv(),
    timeoutMs: 12000,
  });
  if (!res.ok) return debugConfigCache.binPath === binPath ? debugConfigCache.metaByModel : metaByModel;
  try {
    const docs = JSON.parse(res.stdout);
    if (!Array.isArray(docs)) {
      return debugConfigCache.binPath === binPath ? debugConfigCache.metaByModel : metaByModel;
    }
    for (const doc of docs) {
      const providers = doc?.info?.providers;
      if (!providers || typeof providers !== "object") continue;
      for (const [providerId, pval] of Object.entries(providers)) {
        const modelsObj = pval?.models;
        if (!modelsObj || typeof modelsObj !== "object") continue;
        for (const [modelId, mval] of Object.entries(modelsObj)) {
          if (!mval || typeof mval !== "object") continue;
          const fullId = `${providerId}/${modelId}`;
          const prev = metaByModel.get(fullId) || {};
          const efforts = Array.isArray(mval.capabilities?.reasoning?.effort)
            ? mval.capabilities.reasoning.effort
            : prev.reasoning_efforts || [];
          metaByModel.set(fullId, {
            name: mval.name || prev.name || modelId,
            context_window: mval.limit?.context ?? prev.context_window ?? null,
            reasoning_efforts: efforts,
          });
        }
      }
    }
    debugConfigCache = { ts: now, binPath, metaByModel };
    return metaByModel;
  } catch {
    return debugConfigCache.binPath === binPath ? debugConfigCache.metaByModel : metaByModel;
  }
}

async function fetchOpencodeModels(binPath, refresh = false) {
  const now = Date.now();
  if (
    !refresh &&
    modelsCache.binPath === binPath &&
    modelsCache.models.length > 0 &&
    now - modelsCache.ts < CACHE_TTL_MS
  ) {
    return modelsCache.models;
  }
  const [res, debugMeta] = await Promise.all([
    execFileQuick(binPath, ["models"], {
      env: buildChildEnv(),
      timeoutMs: 12000,
    }),
    fetchOpencodeDebugConfigMeta(binPath, refresh),
  ]);
  if (!res.ok) return modelsCache.binPath === binPath ? modelsCache.models : [];

  const fileMeta = readOpencodeModelsCacheFile();
  const lines = res.stdout
    .split(/\r?\n/)
    .map((l) => l.trim())
    .filter((l) => l && !l.startsWith("ERROR") && l.includes("/"));

  const models = lines.map((id) => {
    const slashIdx = id.indexOf("/");
    const provider = slashIdx !== -1 ? id.slice(0, slashIdx) : "unknown";
    const fallbackName = slashIdx !== -1 ? id.slice(slashIdx + 1) : id;
    const fMeta = fileMeta.get(id) || {};
    const dMeta = debugMeta.get(id) || {};
    return {
      id,
      name: dMeta.name || fMeta.name || fallbackName,
      provider,
      description: "",
      context_window: dMeta.context_window ?? fMeta.context_window ?? null,
      reasoning_efforts: dMeta.reasoning_efforts || [],
      default_reasoning_effort: null,
      hidden: false,
    };
  });

  modelsCache = { ts: now, binPath, models };
  return models;
}

async function fetchOpencodeAgents(binPath, refresh = false) {
  const now = Date.now();
  if (
    !refresh &&
    agentsCache.binPath === binPath &&
    agentsCache.agents.length > 0 &&
    now - agentsCache.ts < CACHE_TTL_MS
  ) {
    return agentsCache.agents;
  }
  const res = await execFileQuick(binPath, ["debug", "agents"], {
    env: buildChildEnv(),
    timeoutMs: 12000,
  });
  if (!res.ok) return agentsCache.binPath === binPath ? agentsCache.agents : [];
  try {
    const parsed = JSON.parse(res.stdout);
    if (!Array.isArray(parsed)) return agentsCache.binPath === binPath ? agentsCache.agents : [];
    const agents = parsed
      .filter((a) => !a.hidden)
      .map((a) => ({
        id: a.id,
        name: a.name || a.id,
        mode: a.mode || "primary",
        description: a.description || "",
      }));
    agentsCache = { ts: now, binPath, agents };
    return agents;
  } catch {
    return agentsCache.binPath === binPath ? agentsCache.agents : [];
  }
}

export const opencodeBackend = {
  id: "opencode",
  displayName: "OpenCode",
  capabilities: CAPABILITIES,

  resolveBin(config) {
    return resolveBinary("opencode", {
      envVar: "AGENT_CONNECT_OPENCODE_BIN",
      configPath: config?.backends?.opencode?.binPath,
    });
  },

  async detect(config) {
    const binPath = this.resolveBin(config);
    let version = binPath ? versionCache.get(binPath) || null : null;
    let models = [];
    let agents = [];
    if (binPath) {
      const [verRes, modelList, agentList] = await Promise.all([
        version
          ? Promise.resolve({ ok: true, stdout: version })
          : execFileQuick(binPath, ["--version"], { env: buildChildEnv(), timeoutMs: 5000 }),
        fetchOpencodeModels(binPath, false),
        fetchOpencodeAgents(binPath, false),
      ]);
      if (verRes.ok) {
        version = verRes.stdout.trim() || null;
        if (version) versionCache.set(binPath, version);
      }
      models = modelList;
      agents = agentList;
    }

    const authenticated = models.length > 0;
    return {
      id: this.id,
      displayName: this.displayName,
      installed: Boolean(binPath),
      binPath,
      version,
      authenticated,
      authNote: authenticated
        ? `${models.length} models available across configured providers`
        : "No OpenCode models available. Run 'opencode auth' to configure providers.",
      defaultModel: config?.backends?.opencode?.defaultModel || null,
      defaultReasoningEffort: null,
      modelCount: models.length,
      totalModelCount: models.length,
      agents,
      capabilities: CAPABILITIES,
    };
  },

  async listModels(config, opts = {}) {
    const binPath = this.resolveBin(config);
    if (!binPath) {
      return {
        backend: this.id,
        default_model: null,
        models: [],
        agents: [],
        source: "opencode models (binary not found)",
      };
    }
    const [allModels, agents] = await Promise.all([
      fetchOpencodeModels(binPath, Boolean(opts.refresh)),
      fetchOpencodeAgents(binPath, Boolean(opts.refresh)),
    ]);
    return {
      backend: this.id,
      default_model: config?.backends?.opencode?.defaultModel || null,
      models: filterModels(allModels, opts),
      agents,
      source: "opencode models",
    };
  },

  supportsLiveSession(req = {}, ctx = {}) {
    const config = ctx.config || {};
    if (req.standalone || config?.backends?.opencode?.standalone) return false;
    if (req.agent_profile && !["build", "plan"].includes(req.agent_profile)) return false;
    if (Array.isArray(req.extra_args) && req.extra_args.length > 0) return false;
    if (
      Array.isArray(config?.backends?.opencode?.extraArgs) &&
      config.backends.opencode.extraArgs.length > 0
    ) {
      return false;
    }
    return true;
  },

  createLiveSession(req, ctx = {}) {
    const config = ctx.config || {};
    const bin = this.resolveBin(config);
    if (!bin) {
      throw new Error("opencode binary not found in PATH or ~/.opencode/bin");
    }
    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
    );
    const derivedPerm = req.agent_profile === "plan" ? "read_only" : perm;
    return createAcpLiveSession({
      flavor: "opencode",
      bin,
      args: ["acp"],
      cwd: req.cwd,
      env: buildChildEnv(req.env),
      model: req.model || config?.backends?.opencode?.defaultModel || null,
      reasoning_effort: req.reasoning_effort || null,
      permission_mode: derivedPerm,
      session_id: req.session_id || null,
      fork: Boolean(req.fork),
    });
  },

  async buildInvocation(req, ctx = {}) {
    const config = ctx.config || {};
    const bin = this.resolveBin(config);
    if (!bin) {
      throw new Error("opencode binary not found in PATH or ~/.opencode/bin");
    }

    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
    );
    const cleanupPaths = [];
    const args = ["run", "--format", "json"];

    if (req.standalone || config?.backends?.opencode?.standalone) {
      args.push("--standalone");
    }

    if (req.session_id) {
      args.push("--session", req.session_id);
      if (req.fork) {
        args.push("--fork");
      }
    }

    const baseModel = req.model || config?.backends?.opencode?.defaultModel;
    if (baseModel) {
      const modelSpec =
        req.reasoning_effort && !String(baseModel).includes("#")
          ? `${baseModel}#${req.reasoning_effort}`
          : baseModel;
      args.push("--model", modelSpec);
    }

    let agentProfile = req.agent_profile;
    if (perm === "read_only") {
      if (!agentProfile || agentProfile === "build" || agentProfile === "general") {
        agentProfile = "plan";
      }
    } else if (!agentProfile) {
      agentProfile = "build";
    }
    if (agentProfile) {
      args.push("--agent", agentProfile);
    }

    // Prevent interactive permission prompts from stalling headless runs
    args.push("--auto");

    if (req.name) {
      args.push("--title", req.name);
    }

    if (req.include_thinking || req.reasoning_effort) {
      args.push("--thinking");
    }

    if (Array.isArray(req.files)) {
      for (const f of req.files) {
        args.push("-f", f);
      }
    }

    if (Array.isArray(config?.backends?.opencode?.extraArgs)) {
      args.push(...config.backends.opencode.extraArgs);
    }
    if (Array.isArray(req.extra_args)) {
      args.push(...req.extra_args);
    }

    let promptBody = composePromptWithRole(req.prompt, {
      role: req.role,
      system_prompt: req.system_prompt,
    });
    if (req.output_schema) {
      const schemaStr =
        typeof req.output_schema === "string"
          ? req.output_schema
          : JSON.stringify(req.output_schema, null, 2);
      promptBody += `\n\nYou MUST respond with valid JSON matching this JSON Schema:\n${schemaStr}`;
    }

    if (promptBody.length > 60000) {
      const created = createTempFile("opencode-prompt", "prompt.md", promptBody);
      cleanupPaths.push(created.dir);
      args.push("-f", created.filePath);
      promptBody = "Follow the complete instructions in the attached prompt.md file.";
    } else if (promptBody.startsWith("-")) {
      // Avoid leading hyphen colliding with CLI option parsing
      promptBody = `\n${promptBody}`;
    }

    args.push(promptBody);

    return {
      bin,
      args,
      stdinText: null,
      cwd: req.cwd,
      env: buildChildEnv(req.env),
      cleanupPaths,
      outputFilePath: null,
      parserMode: "jsonl",
    };
  },

  createOutputParser() {
    let sessionId = null;
    const textChunks = [];
    const seenFinalTexts = new Set();
    const reasoningChunks = [];
    const events = [];
    const rawNonJsonLines = [];
    const errors = [];
    let lastPushKind = null;
    let sawJsonEvent = false;
    let hasUnresolvedError = false;
    let usage = null;
    let totalCost = null;
    let liveTextPreview = "";
    let liveReasoningPreview = "";

    function formatToolSummary(ev, part) {
      const toolName = String(part?.tool || ev.tool || part?.name || "tool").trim();
      const inputObj =
        part?.state?.input && typeof part.state.input === "object" ? part.state.input : null;
      let detail = "";
      if (inputObj) {
        const raw =
          inputObj.filePath ??
          inputObj.path ??
          inputObj.file_path ??
          inputObj.command ??
          inputObj.pattern ??
          inputObj.query;
        if (typeof raw === "string" && raw.trim()) {
          const s = raw.trim();
          const hasPathKey = Boolean(inputObj.filePath || inputObj.path || inputObj.file_path);
          detail = (hasPathKey && s.includes("/") && s.length > 50 ? path.basename(s) : s).slice(
            0,
            120
          );
        }
      } else if (typeof part?.state?.title === "string" && part.state.title.trim()) {
        const t = part.state.title.trim();
        if (t !== toolName) detail = t.slice(0, 120);
      }
      return (detail ? `${toolName}: ${detail}` : toolName).slice(0, 180);
    }

    function extractSessionId(ev) {
      return (
        ev.sessionID ||
        ev.sessionId ||
        ev.session_id ||
        ev.part?.sessionID ||
        ev.part?.sessionId ||
        ev.properties?.sessionID ||
        ev.properties?.sessionId ||
        null
      );
    }

    function pushText(txt, isSnapshot = false) {
      if (!txt || typeof txt !== "string") return;
      if (isSnapshot) {
        if (seenFinalTexts.has(txt)) return;
        seenFinalTexts.add(txt);
      }
      if (textChunks.length > 0 && (isSnapshot || lastPushKind === "snapshot")) {
        const prev = textChunks[textChunks.length - 1];
        if (!/\s$/.test(prev) && !/^\s/.test(txt)) {
          textChunks.push("\n\n");
          liveTextPreview = appendRollingTail(liveTextPreview, "\n\n", 4096);
        }
      }
      lastPushKind = isSnapshot ? "snapshot" : "delta";
      textChunks.push(txt);
      liveTextPreview = appendRollingTail(liveTextPreview, txt, 4096);
    }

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

        if (!sessionId) {
          sessionId = extractSessionId(ev);
        }

        const type = ev.type || "";
        const part = ev.part && typeof ev.part === "object" ? ev.part : null;

        if (type === "error" || ev.error) {
          const msg =
            typeof ev.error === "string"
              ? ev.error
              : ev.error?.message || ev.message || JSON.stringify(ev);
          errors.push(String(msg));
          hasUnresolvedError = true;
          pushBoundedEvent(events, {
            type: "error",
            summary: String(msg),
            timestamp: new Date().toISOString(),
          });
          return;
        }

        if (type === "text") {
          let emitted = "";
          if (typeof ev.delta === "string") {
            emitted = ev.delta;
            pushText(ev.delta, false);
          } else if (typeof part?.text === "string") {
            emitted = part.text;
            pushText(part.text, true);
          } else if (typeof ev.text === "string") {
            emitted = ev.text;
            pushText(ev.text, true);
          } else if (typeof ev.data === "string") {
            emitted = ev.data;
            pushText(ev.data, false);
          }
          if (emitted.trim()) {
            hasUnresolvedError = false;
          }
          return;
        }

        if (type === "reasoning" || part?.type === "reasoning") {
          const r = ev.delta || part?.text || ev.text || ev.data;
          if (typeof r === "string" && r) {
            reasoningChunks.push(r);
            liveReasoningPreview = appendRollingTail(liveReasoningPreview, r, 4096);
          }
          return;
        }

        if (type === "tool_use" || part?.type === "tool") {
          pushBoundedEvent(events, {
            type: "tool_use",
            summary: formatToolSummary(ev, part),
            timestamp: new Date().toISOString(),
          });
          return;
        }

        if (type === "step_finish" || part?.tokens || ev.usage) {
          if (part?.tokens) usage = part.tokens;
          else if (ev.usage) usage = ev.usage;
          const stepCost = part?.cost ?? ev.cost;
          if (typeof stepCost === "number" && Number.isFinite(stepCost)) {
            totalCost = (totalCost ?? 0) + stepCost;
          }
          if (part?.reason === "stop" || ev.reason === "stop") {
            hasUnresolvedError = false;
          }
          return;
        }

        // Generic message container fallback
        if (part?.type === "text" && typeof part.text === "string") {
          pushText(part.text, true);
          if (part.text.trim()) hasUnresolvedError = false;
        } else if (typeof ev.message?.content === "string") {
          pushText(ev.message.content, true);
          if (ev.message.content.trim()) hasUnresolvedError = false;
        } else if (Array.isArray(ev.message?.parts)) {
          for (const p of ev.message.parts) {
            if (p?.type === "text" && typeof p.text === "string") {
              pushText(p.text, true);
              if (p.text.trim()) hasUnresolvedError = false;
            }
          }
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
        const fatalError =
          exitCode !== 0
            ? errors.length > 0
              ? errors.join("\n")
              : stderr.trim() || null
            : errors.length > 0 && (hasUnresolvedError || !text)
            ? errors.join("\n")
            : null;
        return {
          text,
          reasoning: reasoningChunks.join("").trim(),
          sessionId,
          usage: totalCost !== null ? { ...(usage || {}), cost: totalCost } : usage,
          stopReason: exitCode === 0 && !fatalError ? "EndTurn" : "Error",
          error: fatalError,
          events,
        };
      },
    };
  },
};
