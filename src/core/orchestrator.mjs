import fs from "node:fs";
import path from "node:path";
import { execFileQuick, resolveTimeoutMs } from "../utils/exec.mjs";
import { isGitRepo, resolveCwd } from "../utils/paths.mjs";
import { truncateText } from "../utils/text.mjs";

function buildUntrackedPreview(cwd, untrackedFiles, maxTotalChars = 4000) {
  if (!Array.isArray(untrackedFiles) || untrackedFiles.length === 0) return "";
  const parts = [];
  let used = 0;
  for (const rel of untrackedFiles.slice(0, 12)) {
    const full = path.join(cwd, rel);
    let fd = null;
    try {
      const stat = fs.statSync(full);
      if (!stat.isFile()) {
        parts.push(`--- ${rel} (${stat.size} bytes, omitted) ---`);
        continue;
      }
      const sampleLen = Math.min(stat.size, 8192);
      const buf = Buffer.alloc(sampleLen);
      if (sampleLen > 0) {
        fd = fs.openSync(full, "r");
        fs.readSync(fd, buf, 0, sampleLen, 0);
      }
      if (buf.includes(0)) {
        parts.push(`--- ${rel} (binary, omitted) ---`);
        continue;
      }
      const remain = maxTotalChars - used;
      if (remain <= 80) break;
      const snippet = truncateText(buf.toString("utf8"), Math.min(remain, 1500));
      used += snippet.length;
      const header =
        stat.size > sampleLen
          ? `--- ${rel} (${stat.size} bytes, showing prefix) ---`
          : `--- ${rel} ---`;
      parts.push(`${header}\n${snippet}`);
    } catch {
      // ignore unreadable untracked file
    } finally {
      if (fd !== null) {
        try {
          fs.closeSync(fd);
        } catch {
          // ignore
        }
      }
    }
  }
  return parts.join("\n\n");
}

export function createOrchestrator({ runner, store, config }) {
  async function fanoutAgents(req) {
    let taskList = [];
    if (Array.isArray(req.tasks) && req.tasks.length > 0) {
      taskList = req.tasks.map((t, idx) => ({
        ...t,
        name: t.name || `fanout-${idx + 1}`,
        cwd: t.cwd || req.cwd,
        permission_mode: t.permission_mode || req.permission_mode,
        context_window: t.context_window ?? req.context_window,
        timeout_ms: t.timeout_ms ?? req.timeout_ms,
        transport: t.transport ?? req.transport,
        worktree: t.worktree ?? req.worktree,
      }));
    } else if (Array.isArray(req.targets) && req.targets.length > 0) {
      if (!req.prompt) {
        throw new Error("fanout_agents requires `prompt` when using `targets`.");
      }
      taskList = req.targets.map((tgt, idx) => ({
        ...tgt,
        name: tgt.name || `${tgt.backend}-${tgt.model || "default"}-${idx + 1}`,
        prompt: tgt.prompt || req.prompt,
        cwd: tgt.cwd || req.cwd,
        permission_mode: tgt.permission_mode || req.permission_mode,
        context_window: tgt.context_window ?? req.context_window,
        timeout_ms: tgt.timeout_ms ?? req.timeout_ms,
        transport: tgt.transport ?? req.transport,
        worktree: tgt.worktree ?? req.worktree,
      }));
    } else {
      throw new Error("fanout_agents requires either `tasks` or `prompt` + `targets`.");
    }

    const concurrency = Math.max(1, Number(req.concurrency || config.maxConcurrency || 4));
    const failFast = Boolean(req.fail_fast);
    let aborted = false;

    const handles = await runner.spawnBatch(taskList, {
      concurrency,
      onItemDone: async (finished, _idx, allAgentIds = []) => {
        if (failFast && finished.status !== "completed" && !aborted) {
          aborted = true;
          for (const otherId of allAgentIds) {
            if (otherId === finished.agent_id) continue;
            const other = store.get(otherId);
            if (other && (other.status === "running" || other.status === "queued")) {
              try {
                runner.cancelAgent(otherId, "Cancelled due to fail_fast");
              } catch {
                // ignore
              }
            }
          }
        }
      },
    });
    const launchedIds = handles.map((h) => h.agent_id);

    if (req.wait === false) {
      return {
        mode: "async",
        concurrency,
        launched_count: handles.length,
        agent_ids: launchedIds,
        agents: handles,
      };
    }

    const defaultWaitMs = resolveTimeoutMs(config.defaultWaitTimeoutMs, 120000);
    const waitTimeoutMs = resolveTimeoutMs(req.wait_timeout_ms, defaultWaitMs);

    const cancelPendingBatch = () => {
      for (const id of launchedIds) {
        const cur = store.get(id);
        if (cur && (cur.status === "running" || cur.status === "queued")) {
          try {
            runner.cancelAgent(id, "Request aborted");
          } catch {
            // ignore
          }
        }
      }
    };

    let abortHandler = null;
    if (req.signal) {
      if (req.signal.aborted) {
        cancelPendingBatch();
      } else {
        abortHandler = () => cancelPendingBatch();
        req.signal.addEventListener("abort", abortHandler, { once: true });
      }
    }

    let waitRes;
    try {
      waitRes = await store.waitForMany(launchedIds, {
        mode: "all",
        timeout_ms: waitTimeoutMs,
        signal: req.signal,
      });
    } finally {
      if (req.signal && abortHandler) {
        req.signal.removeEventListener("abort", abortHandler);
      }
    }

    const compact = Boolean(req.compact);
    const results = launchedIds.map((id) =>
      store.summarize(store.get(id), {
        maxOutputChars: config.maxResponseChars,
        compact,
      })
    );

    if (waitRes.pending.length > 0) {
      return {
        mode: "sync",
        partial_timeout: true,
        total: results.length,
        completed_count: waitRes.completed.length,
        pending_count: waitRes.pending.length,
        pending_agent_ids: waitRes.pending.map((p) => p.agent_id),
        results,
        hint: "Some agents are still actively running uninterrupted in the background (no execution timeout cap; returned early only to stay under the MCP RPC deadline). Call wait_agents with pending_agent_ids to continue waiting until completion.",
      };
    }

    const succeeded = results.filter((r) => r.status === "completed").length;
    const failed = results.length - succeeded;

    return {
      mode: "sync",
      total: results.length,
      succeeded,
      failed,
      results,
    };
  }

  async function codeReview(req) {
    const cwd = resolveCwd(req.cwd);
    const scope = req.scope || "uncommitted";
    const gitOk = await isGitRepo(cwd);
    if (!gitOk) {
      throw new Error(`code_review requires a git repository: ${cwd}`);
    }

    let statusText = "";
    let statText = "";
    let diffText = "";
    let untrackedPreview = "";

    const statusRes = await execFileQuick("git", ["status", "--short"], { cwd });
    statusText = statusRes.ok ? statusRes.stdout.trim() : "";

    if (scope === "base") {
      if (!req.base_branch) {
        throw new Error("code_review with scope='base' requires `base_branch`.");
      }
      const [sRes, dRes] = await Promise.all([
        execFileQuick("git", ["diff", "--stat", `${req.base_branch}...HEAD`], { cwd }),
        execFileQuick("git", ["diff", `${req.base_branch}...HEAD`], { cwd }),
      ]);
      if (!dRes.ok) {
        throw new Error(
          `git diff failed for base_branch '${req.base_branch}': ${dRes.error || dRes.stderr || "unknown error"}`
        );
      }
      statText = sRes.ok ? sRes.stdout.trim() : "";
      diffText = dRes.stdout.trim();
    } else if (scope === "commit") {
      if (!req.commit_sha) {
        throw new Error("code_review with scope='commit' requires `commit_sha`.");
      }
      const [sRes, dRes] = await Promise.all([
        execFileQuick("git", ["show", "--stat", req.commit_sha], { cwd }),
        execFileQuick("git", ["show", req.commit_sha], { cwd }),
      ]);
      if (!dRes.ok) {
        throw new Error(
          `git show failed for commit_sha '${req.commit_sha}': ${dRes.error || dRes.stderr || "unknown error"}`
        );
      }
      statText = sRes.ok ? sRes.stdout.trim() : "";
      diffText = dRes.stdout.trim();
    } else {
      const headRes = await execFileQuick("git", ["rev-parse", "--verify", "HEAD"], { cwd });
      const untrackedRes = await execFileQuick(
        "git",
        ["ls-files", "--others", "--exclude-standard"],
        { cwd }
      );
      const untrackedFiles = untrackedRes.ok
        ? untrackedRes.stdout
            .split(/\r?\n/)
            .map((s) => s.trim())
            .filter(Boolean)
        : [];
      untrackedPreview = buildUntrackedPreview(cwd, untrackedFiles);

      if (headRes.ok) {
        const [sRes, dRes] = await Promise.all([
          execFileQuick("git", ["diff", "--stat", "HEAD"], { cwd }),
          execFileQuick("git", ["diff", "HEAD"], { cwd }),
        ]);
        statText = sRes.ok ? sRes.stdout.trim() : "";
        diffText = dRes.ok ? dRes.stdout.trim() : "";
      } else {
        const [stagedStat, unstagedStat, stagedDiff, unstagedDiff] = await Promise.all([
          execFileQuick("git", ["diff", "--cached", "--stat"], { cwd }),
          execFileQuick("git", ["diff", "--stat"], { cwd }),
          execFileQuick("git", ["diff", "--cached"], { cwd }),
          execFileQuick("git", ["diff"], { cwd }),
        ]);
        statText = [stagedStat.stdout.trim(), unstagedStat.stdout.trim()]
          .filter(Boolean)
          .join("\n");
        diffText = [stagedDiff.stdout.trim(), unstagedDiff.stdout.trim()]
          .filter(Boolean)
          .join("\n");
      }
    }

    const reviewers =
      Array.isArray(req.reviewers) && req.reviewers.length > 0
        ? req.reviewers
        : [
            {
              backend: req.backend || "codex",
              model: req.model,
              reasoning_effort: req.reasoning_effort,
              role: req.role || "Senior Code Reviewer",
              focus: req.focus,
            },
          ];

    const maxDiffChars = resolveTimeoutMs(req.max_diff_chars, 16000);
    const diffPreview = diffText
      ? truncateText(diffText, maxDiffChars)
      : "(no tracked diff)";

    const baseInstructions = [
      `Review ${scope} changes in repository ${cwd}.`,
      req.instructions ? `Additional instructions:\n${req.instructions}` : "",
      `Git status:\n${statusText || "(clean)"}`,
      `Diff stat:\n${statText || "(none)"}`,
      req.include_diff_preview !== false ? `Diff preview:\n${diffPreview}` : "",
      req.include_diff_preview !== false && untrackedPreview
        ? `Untracked files preview:\n${untrackedPreview}`
        : "",
      "Report bugs, edge cases, security/concurrency risks, and maintainability concerns with file paths and line numbers when possible.",
    ]
      .filter(Boolean)
      .join("\n\n");

    const tasks = reviewers.map((rev, idx) => {
      const focusLine = rev.focus ? `Focus area: ${rev.focus}\n\n` : "";
      const normBackend = String(rev.backend || "").trim().toLowerCase();
      const isCodex = normBackend === "codex" || normBackend === "codex-cli";
      const useNativeCodex =
        isCodex &&
        req.native_review !== false &&
        !req.instructions &&
        !rev.focus &&
        !req.output_schema &&
        !rev.output_schema;

      return {
        name: rev.name || `reviewer-${rev.backend}-${idx + 1}`,
        backend: rev.backend,
        model: rev.model,
        reasoning_effort: rev.reasoning_effort,
        context_window: rev.context_window ?? req.context_window,
        role: rev.role || "Code Reviewer",
        permission_mode: "read_only",
        cwd,
        mode: useNativeCodex ? "review" : "exec",
        nativeReview: useNativeCodex,
        reviewScope: scope,
        base_branch: req.base_branch,
        commit_sha: req.commit_sha,
        title: req.title,
        output_schema: rev.output_schema || req.output_schema,
        timeout_ms: rev.timeout_ms ?? req.timeout_ms,
        transport: rev.transport ?? req.transport,
        prompt: useNativeCodex ? "" : `${focusLine}${baseInstructions}`,
      };
    });

    const fanoutRes = await fanoutAgents({
      tasks,
      concurrency: req.concurrency || config.maxConcurrency || 4,
      wait: true,
      wait_timeout_ms: req.wait_timeout_ms,
      signal: req.signal,
    });

    return {
      scope,
      cwd,
      status_short: statusText,
      diff_stat: statText,
      partial_timeout: Boolean(fanoutRes.partial_timeout),
      pending_agent_ids: fanoutRes.pending_agent_ids || [],
      ...(fanoutRes.hint ? { hint: fanoutRes.hint } : {}),
      reviews: fanoutRes.results,
    };
  }

  return {
    fanoutAgents,
    codeReview,
  };
}
