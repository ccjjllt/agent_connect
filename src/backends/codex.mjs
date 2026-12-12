import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileQuick } from "../utils/exec.mjs";
import {
  buildChildEnv,
  isGitRepo,
  resolveBinary,
} from "../utils/paths.mjs";
import { parseContextWindow, parseSimpleTomlKeys } from "../utils/text.mjs";
import {
  composePromptWithRole,
  createEmptyTempDir,
  createTempFile,
  filterModels,
  isImageFile,
  normalizePermissionMode,
} from "./base.mjs";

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
    return parseSimpleTomlKeys(fs.readFileSync(p, "utf8"));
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
    let version = null;
    if (binPath) {
      const res = await execFileQuick(binPath, ["--version"], {
        env: buildChildEnv(),
        timeoutMs: 5000,
      });
      if (res.ok) {
        version = res.stdout.trim() || null;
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
      const hasScopeFlag =
        (req.reviewScope === "base" && Boolean(req.base_branch)) ||
        (req.reviewScope === "commit" && Boolean(req.commit_sha)) ||
        !req.reviewScope ||
        req.reviewScope === "uncommitted";
      if (req.reviewScope === "base" && req.base_branch) {
        args.push("--base", req.base_branch);
      } else if (req.reviewScope === "commit" && req.commit_sha) {
        args.push("--commit", req.commit_sha);
      } else {
        args.push("--uncommitted");
      }
      if (req.title) args.push("--title", req.title);
      if (Array.isArray(req.extra_args)) args.push(...req.extra_args);
      const composedPrompt = !hasScopeFlag
        ? composePromptWithRole(req.prompt, {
            role: req.role,
            system_prompt: req.system_prompt,
          }).trim()
        : "";
      if (composedPrompt) {
        args.push("-");
      }
      return {
        bin,
        args,
        stdinText: composedPrompt || null,
        cwd,
        env: buildChildEnv(req.env),
        cleanupPaths,
        outputFilePath: null,
        parserMode: "plain",
      };
    }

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
      if (perm === "read_only") args.push("-s", "read-only");
      else if (perm === "workspace_write") args.push("-s", "workspace-write");
      else if (perm === "auto_approve") args.push("--approve-for-me");
      else if (perm === "full_access") args.push("--dangerously-bypass-approvals-and-sandbox");
    } else {
      // `codex exec resume` / `fork` do NOT accept `-C` or `-s` flags.
      if (perm === "read_only") args.push("-c", 'sandbox_mode="read-only"');
      else if (perm === "workspace_write") args.push("-c", 'sandbox_mode="workspace-write"');
      else if (perm === "auto_approve") {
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
  },

  createOutputParser({ parserMode = "jsonl" } = {}) {
    let sessionId = null;
    let lastAgentText = "";
    const agentMessages = [];
    const reasoningParts = [];
    const events = [];
    const rawNonJsonLines = [];
    const errors = [];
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

        if (ev.type === "turn.completed" && ev.usage) {
          usage = ev.usage;
        }

        if (ev.type === "error" || ev.type === "turn.failed") {
          const msg = ev.message || ev.error?.message || ev.error || JSON.stringify(ev);
          errors.push(String(msg));
          events.push({ type: ev.type, summary: String(msg), timestamp: new Date().toISOString() });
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
            events.push({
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
        } else if (agentMessages.length > 0) {
          finalText = agentMessages[agentMessages.length - 1];
        } else if (lastAgentText) {
          finalText = lastAgentText;
        } else if (rawNonJsonLines.length > 0) {
          finalText = rawNonJsonLines.join("\n").trim();
        } else if (parserMode === "plain" && stdout.trim()) {
          finalText = stdout.trim();
        }

        return {
          text: finalText,
          reasoning: reasoningParts.join("\n\n").trim(),
          sessionId,
          usage,
          stopReason: exitCode === 0 ? "EndTurn" : "Error",
          error: errors.length > 0 ? errors.join("\n") : exitCode !== 0 ? stderr.trim() : null,
          events,
        };
      },
    };
  },
};
