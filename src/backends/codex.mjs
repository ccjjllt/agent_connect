import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { createCodexLiveSession } from "../core/live-session.mjs";
import { execFileQuick } from "../utils/exec.mjs";
import {
  buildChildEnv,
  isGitRepo,
  resolveBinary,
} from "../utils/paths.mjs";
import { parseContextWindow, parseTomlSections } from "../utils/text.mjs";
import {
  cleanupPaths as removeTempPaths,
  composePromptWithRole,
  createEmptyTempDir,
  createTempFile,
  filterModels,
  isImageFile,
  normalizePermissionMode,
  pushBoundedEvent,
} from "./base.mjs";

const versionCache = new Map();

const CAPABILITIES = {
  modelSelection: true,
  reasoningEffort: true,
  sessionResume: true,
  sessionFork: true,
  nativeReview: true,
  structuredOutput: true,
  worktreeIsolation: true,
  imageInput: true,
  agentProfiles: true,
  contextWindow: true,
  liveSession: true,
  midTurnSteer: true,
  turnInterrupt: true,
  userInputRelay: true,
};

function getCodexHome() {
  return process.env.CODEX_HOME
    ? path.resolve(process.env.CODEX_HOME)
    : path.join(os.homedir(), ".codex");
}

function readCodexConfig() {
  try {
    const p = path.join(getCodexHome(), "config.toml");
    if (!fs.existsSync(p)) return {};
    return parseTomlSections(fs.readFileSync(p, "utf8"))._root;
  } catch {
    return {};
  }
}

function checkCodexAuth() {
  if (process.env.OPENAI_API_KEY) {
    return { authenticated: true, authNote: "Authenticated via OPENAI_API_KEY" };
  }
  try {
    const authPath = path.join(getCodexHome(), "auth.json");
    if (fs.existsSync(authPath)) {
      const content = fs.readFileSync(authPath, "utf8").trim();
      if (content && content !== "{}") {
        return { authenticated: true, authNote: "Authenticated via ~/.codex/auth.json" };
      }
    }
  } catch {
    // ignore
  }
  return {
    authenticated: false,
    authNote: "No Codex auth found. Run 'codex login' or set OPENAI_API_KEY.",
  };
}

function readCodexModelsCache() {
  const cachePath = path.join(getCodexHome(), "models_cache.json");
  if (!fs.existsSync(cachePath)) return [];
  try {
    const raw = JSON.parse(fs.readFileSync(cachePath, "utf8"));
    const items = Array.isArray(raw.models) ? raw.models : [];
    return items.map((m) => ({
      id: m.slug || m.id,
      name: m.display_name || m.slug || m.id,
      provider: "openai",
      description: m.description || "",
      context_window: m.context_window ?? null,
      max_context_window: m.max_context_window ?? null,
      default_reasoning_effort: m.default_reasoning_level ?? null,
      reasoning_efforts: Array.isArray(m.supported_reasoning_levels)
        ? m.supported_reasoning_levels.map((r) => (typeof r === "string" ? r : r.effort)).filter(Boolean)
        : [],
      hidden: m.visibility === "hide",
    }));
  } catch {
    return [];
  }
}

function extractTextFromContent(content) {
  if (typeof content === "string") return content;
  if (!Array.isArray(content)) return "";
  return content
    .map((block) => {
      if (typeof block === "string") return block;
      if (block && typeof block.text === "string") return block.text;
      return "";
    })
    .filter(Boolean)
    .join("");
}

export const codexBackend = {
  id: "codex",
  displayName: "Codex CLI",
  capabilities: CAPABILITIES,

  resolveBin(config) {
    return resolveBinary("codex", {
      envVar: "AGENT_CONNECT_CODEX_BIN",
      configPath: config?.backends?.codex?.binPath,
    });
  },

  async detect(config) {
    const binPath = this.resolveBin(config);
    const codexCfg = readCodexConfig();
    const auth = checkCodexAuth();
    let version = binPath ? versionCache.get(binPath) || null : null;
    if (binPath && !version) {
      const res = await execFileQuick(binPath, ["--version"], {
        env: buildChildEnv(),
        timeoutMs: 5000,
      });
      if (res.ok) {
        version = res.stdout.trim() || null;
        if (version) versionCache.set(binPath, version);
      }
    }
    const models = readCodexModelsCache();
    return {
      id: this.id,
      displayName: this.displayName,
      installed: Boolean(binPath),
      binPath,
      version,
      authenticated: auth.authenticated,
      authNote: auth.authNote,
      defaultModel: config?.backends?.codex?.defaultModel || codexCfg.model || null,
      defaultReasoningEffort: codexCfg.model_reasoning_effort || null,
      modelCount: models.filter((m) => !m.hidden).length,
      totalModelCount: models.length,
      capabilities: CAPABILITIES,
    };
  },

  async listModels(config, opts = {}) {
    const codexCfg = readCodexConfig();
    const allModels = readCodexModelsCache();
    const filtered = filterModels(allModels, opts);
    return {
      backend: this.id,
      default_model: config?.backends?.codex?.defaultModel || codexCfg.model || null,
      models: filtered,
      source: path.join(getCodexHome(), "models_cache.json"),
    };
  },

  supportsLiveSession(req = {}, ctx = {}) {
    const config = ctx.config || {};
    if (req.mode === "review" && req.nativeReview) return false;
    if (req.agent_profile) return false;
    if (Array.isArray(req.add_dirs) && req.add_dirs.length > 0) return false;
    if (Array.isArray(req.extra_args) && req.extra_args.length > 0) return false;
    if (Array.isArray(config?.backends?.codex?.extraArgs) && config.backends.codex.extraArgs.length > 0) {
      return false;
    }
    return true;
  },

  createLiveSession(req, ctx = {}) {
    const config = ctx.config || {};
    const bin = this.resolveBin(config);
    if (!bin) {
      throw new Error("codex binary not found in PATH or ~/.local/bin");
    }
    return createCodexLiveSession({
      bin,
      cwd: req.cwd,
      env: buildChildEnv(req.env),
      model: req.model || config?.backends?.codex?.defaultModel || null,
      reasoning_effort: req.reasoning_effort || null,
      context_window: req.context_window ?? null,
      permission_mode: normalizePermissionMode(
        req.permission_mode,
        config.defaultPermissionMode || "auto_approve"
      ),
      role: req.role || null,
      system_prompt: req.system_prompt || null,
      session_id: req.session_id || null,
      fork: Boolean(req.fork),
    });
  },

  async buildInvocation(req, ctx = {}) {
    const config = ctx.config || {};
    const bin = this.resolveBin(config);
    if (!bin) {
      throw new Error("codex binary not found in PATH or ~/.local/bin");
    }

    const cwd = req.cwd;
    const gitRepo = ctx.isGitRepo !== undefined ? ctx.isGitRepo : await isGitRepo(cwd);
    const perm = normalizePermissionMode(
      req.permission_mode,
      config.defaultPermissionMode || "auto_approve"
    );
    const model = req.model || config?.backends?.codex?.defaultModel;
    const effort = req.reasoning_effort;
    const contextTokens = parseContextWindow(req.context_window);
    const cleanupPaths = [];

    // Native review mode (`codex review`) when requested and no structured schema is needed
    if (req.mode === "review" && req.nativeReview && !req.output_schema) {
      const args = ["review"];
      if (model) args.push("-c", `model=${JSON.stringify(model)}`);
      if (effort) args.push("-c", `model_reasoning_effort=${JSON.stringify(effort)}`);
      if (contextTokens) args.push("-c", `model_context_window=${contextTokens}`);
      if (req.reviewScope === "base" && req.base_branch) {
        args.push("--base", req.base_branch);
      } else if (req.reviewScope === "commit" && req.commit_sha) {
        args.push("--commit", req.commit_sha);
      } else {
        args.push("--uncommitted");
      }
      if (req.title) args.push("--title", req.title);
      if (Array.isArray(req.extra_args)) args.push(...req.extra_args);
      return {
        bin,
        args,
        stdinText: null,
        cwd,
        env: buildChildEnv(req.env),
        cleanupPaths,
        outputFilePath: null,
        parserMode: "plain",
      };
    }

    try {
      const tmpDir = createEmptyTempDir("codex");
      cleanupPaths.push(tmpDir);
      const lastMsgFile = path.join(tmpDir, "last_message.txt");

      let schemaFile = null;
      if (req.output_schema) {
        const schemaStr =
          typeof req.output_schema === "string"
            ? req.output_schema
            : JSON.stringify(req.output_schema, null, 2);
        const created = createTempFile("codex-schema", "schema.json", schemaStr);
        cleanupPaths.push(created.dir);
        schemaFile = created.filePath;
      }

      const isResume = Boolean(req.session_id) && !req.fork;
      const isFork = Boolean(req.session_id) && Boolean(req.fork);
      const args = ["exec"];
      if (isResume) args.push("resume");
      else if (isFork) args.push("fork");

      args.push("--json", "-o", lastMsgFile);

      if (!isResume && !isFork) {
        args.push("--color", "never", "-C", cwd);
        if (req.agent_profile) {
          args.push("-p", req.agent_profile);
        }
        if (Array.isArray(req.add_dirs)) {
          for (const d of req.add_dirs) {
            args.push("--add-dir", d);
          }
        }
        if (perm === "read_only") args.push("-s", "read-only", "-c", 'approval_policy="never"');
        else if (perm === "workspace_write") {
          args.push("-s", "workspace-write", "-c", 'approval_policy="never"');
        } else if (perm === "auto_approve") args.push("--approve-for-me");
        else if (perm === "full_access") args.push("--dangerously-bypass-approvals-and-sandbox");
      } else {
        // `codex exec resume` / `fork` do NOT accept `-C` or `-s` flags.
        if (perm === "read_only") {
          args.push("-c", 'sandbox_mode="read-only"', "-c", 'approval_policy="never"');
        } else if (perm === "workspace_write") {
          args.push("-c", 'sandbox_mode="workspace-write"', "-c", 'approval_policy="never"');
        } else if (perm === "auto_approve") {
          args.push("-c", 'sandbox_mode="workspace-write"', "-c", 'approvals_reviewer="auto_review"');
        } else if (perm === "full_access") {
          args.push("--dangerously-bypass-approvals-and-sandbox");
        }
      }

      if (!gitRepo) {
        args.push("--skip-git-repo-check");
      }

      if (model) {
        args.push("-m", model);
      }
      if (effort) {
        args.push("-c", `model_reasoning_effort=${JSON.stringify(effort)}`);
      }
      if (contextTokens) {
        args.push("-c", `model_context_window=${contextTokens}`);
      }
      if (schemaFile) {
        args.push("--output-schema", schemaFile);
      }

      const nonImageFiles = [];
      if (Array.isArray(req.files)) {
        for (const f of req.files) {
          if (isImageFile(f)) args.push("-i", f);
          else nonImageFiles.push(f);
        }
      }

      if (Array.isArray(config?.backends?.codex?.extraArgs)) {
        args.push(...config.backends.codex.extraArgs);
      }
      if (Array.isArray(req.extra_args)) {
        args.push(...req.extra_args);
      }

      let promptBody = composePromptWithRole(req.prompt, {
        role: req.role,
        system_prompt: req.system_prompt,
      });
      if (nonImageFiles.length > 0) {
        promptBody += `\n\nAttached reference file paths:\n${nonImageFiles.map((f) => `- ${f}`).join("\n")}`;
      }

      if (isResume || isFork) {
        args.push(req.session_id, "-");
      } else {
        args.push("-");
      }

      return {
        bin,
        args,
        stdinText: promptBody,
        cwd,
        env: buildChildEnv(req.env),
        cleanupPaths,
        outputFilePath: lastMsgFile,
        parserMode: "jsonl",
      };
    } catch (err) {
      removeTempPaths(cleanupPaths);
      throw err;
    }
  },

  createOutputParser({ parserMode = "jsonl" } = {}) {
    let sessionId = null;
    let lastAgentText = "";
    const agentMessages = [];
    const finalAnswerMessages = [];
    const reasoningParts = [];
    const events = [];
    const rawNonJsonLines = [];
    const errors = [];
    let turnFailed = false;
    let hasUnresolvedError = false;
    let usage = null;
    let liveReasoningPreview = "";

    return {
      feedLine(line) {
        const trimmed = line.trim();
        if (!trimmed) return;

        if (parserMode === "plain") {
          rawNonJsonLines.push(line);
          return;
        }

        let ev;
        try {
          ev = JSON.parse(trimmed);
        } catch {
          rawNonJsonLines.push(line);
          return;
        }

        if (!sessionId) {
          sessionId = ev.thread_id || ev.session_id || ev.thread?.id || null;
        }

        if (ev.type === "turn.completed") {
          if (ev.usage) usage = ev.usage;
          if (!turnFailed) {
            hasUnresolvedError = false;
          }
        }

        if (ev.type === "turn.failed") {
          const msg = ev.message || ev.error?.message || ev.error || JSON.stringify(ev);
          turnFailed = true;
          hasUnresolvedError = true;
          errors.push(String(msg));
          pushBoundedEvent(events, {
            type: ev.type,
            summary: String(msg),
            timestamp: new Date().toISOString(),
          });
        } else if (ev.type === "error") {
          const msg = ev.message || ev.error?.message || ev.error || JSON.stringify(ev);
          hasUnresolvedError = true;
          errors.push(String(msg));
          pushBoundedEvent(events, {
            type: ev.type,
            summary: String(msg),
            timestamp: new Date().toISOString(),
          });
        }

        const item = ev.item;
        if (item && typeof item === "object") {
          const itemType = item.type;
          if (itemType === "agent_message") {
            const txt = item.text ?? extractTextFromContent(item.content);
            if (txt) {
              lastAgentText = txt;
              if (ev.type === "item.completed") {
                agentMessages.push(txt);
                if (item.phase === "final_answer") {
                  finalAnswerMessages.push(txt);
                }
              }
            }
          } else if (itemType === "reasoning") {
            const rtxt = item.text ?? extractTextFromContent(item.summary || item.content);
            if (rtxt && ev.type === "item.completed") {
              reasoningParts.push(rtxt);
              if (liveReasoningPreview.length < 4096) {
                liveReasoningPreview = (liveReasoningPreview ? `${liveReasoningPreview}\n\n${rtxt}` : rtxt).slice(0, 4096);
              }
            }
          } else if (
            ev.type === "item.completed" ||
            ev.type === "item.started"
          ) {
            const summary =
              item.command ||
              item.name ||
              item.tool_name ||
              (Array.isArray(item.changes) ? `${item.changes.length} file changes` : "") ||
              itemType;
            pushBoundedEvent(events, {
              type: `${ev.type}:${itemType}`,
              summary: String(summary).slice(0, 200),
              timestamp: new Date().toISOString(),
            });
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
        if (finalAnswerMessages.length > 0) {
          return finalAnswerMessages[finalAnswerMessages.length - 1];
        }
        if (lastAgentText) return lastAgentText;
        if (agentMessages.length > 0) return agentMessages[agentMessages.length - 1];
        if (rawNonJsonLines.length > 0) return rawNonJsonLines.slice(-40).join("\n").trim();
        return "";
      },

      getLiveReasoning() {
        return liveReasoningPreview;
      },

      finalize({ stdout = "", stderr = "", exitCode, outputFileText = "" } = {}) {
        const fileText = (outputFileText || "").trim();
        let finalText = "";
        if (fileText) {
          finalText = fileText;
        } else if (finalAnswerMessages.length > 0) {
          finalText = finalAnswerMessages[finalAnswerMessages.length - 1];
        } else if (agentMessages.length > 0) {
          finalText = agentMessages[agentMessages.length - 1];
        } else if (lastAgentText) {
          finalText = lastAgentText;
        } else if (rawNonJsonLines.length > 0) {
          finalText = rawNonJsonLines.join("\n").trim();
        } else if (parserMode === "plain" && stdout.trim()) {
          finalText = stdout.trim();
        }

        const fatalError =
          exitCode !== 0 || turnFailed
            ? errors.length > 0
              ? errors.join("\n")
              : stderr.trim() || null
            : errors.length > 0 && (hasUnresolvedError || !finalText)
            ? errors.join("\n")
            : null;

        return {
          text: finalText,
          reasoning: reasoningParts.join("\n\n").trim(),
          sessionId,
          usage,
          stopReason: exitCode === 0 && !fatalError ? "EndTurn" : "Error",
          error: fatalError,
          events,
        };
      },
    };
  },
};
