import { execFileQuick } from "../utils/exec.mjs";
import { isGitRepo, resolveCwd } from "../utils/paths.mjs";
import { extractJsonObject, interpolateTemplate, truncateText } from "../utils/text.mjs";

/**
 * Run async tasks with bounded concurrency.
 */
async function mapWithConcurrency(items, limit, workerFn) {
  const concurrency = Math.max(1, Number(limit) || 1);
  const results = new Array(items.length);
  let nextIdx = 0;

  async function worker() {
    while (true) {
      const idx = nextIdx;
      nextIdx += 1;
      if (idx >= items.length) return;
      results[idx] = await workerFn(items[idx], idx);
    }
  }

  const workers = Array.from(
    { length: Math.min(concurrency, items.length) },
    () => worker()
  );
  await Promise.all(workers);
  return results;
}

function parseReviewVerdict(text) {
  const raw = String(text || "");
  const json = extractJsonObject(raw);
  if (json && typeof json.verdict === "string") {
    const v = json.verdict.toUpperCase();
    if (v.includes("APPROVED") && !v.includes("NOT")) return "APPROVED";
    if (v.includes("CHANGE") || v.includes("REJECT") || v.includes("FAIL")) {
      return "CHANGES_REQUESTED";
    }
  }
  const match = raw.match(/VERDICT\s*[:\-]\s*(APPROVED|CHANGES_REQUESTED|REJECTED)/i);
  if (match) {
    const v = match[1].toUpperCase();
    return v === "APPROVED" ? "APPROVED" : "CHANGES_REQUESTED";
  }
  if (/^\s*APPROVED\b/im.test(raw) && !/CHANGES_REQUESTED/i.test(raw)) {
    return "APPROVED";
  }
  return "CHANGES_REQUESTED";
}

export function createOrchestrator({ runner, store, config }) {
  async function fanoutAgents(req) {
    let taskList = [];
    if (Array.isArray(req.tasks) && req.tasks.length > 0) {
      taskList = req.tasks.map((t, idx) => ({
        name: t.name || `fanout-${idx + 1}`,
        cwd: t.cwd || req.cwd,
        permission_mode: t.permission_mode || req.permission_mode,
        context_window: t.context_window ?? req.context_window,
        timeout_ms: t.timeout_ms ?? req.timeout_ms,
        worktree: t.worktree ?? req.worktree,
        ...t,
      }));
    } else if (Array.isArray(req.targets) && req.targets.length > 0) {
      if (!req.prompt) {
        throw new Error("fanout_agents requires `prompt` when using `targets`.");
      }
      taskList = req.targets.map((tgt, idx) => ({
        name: tgt.name || `${tgt.backend}-${tgt.model || "default"}-${idx + 1}`,
        prompt: tgt.prompt || req.prompt,
        cwd: tgt.cwd || req.cwd,
        permission_mode: tgt.permission_mode || req.permission_mode,
        context_window: tgt.context_window ?? req.context_window,
        timeout_ms: tgt.timeout_ms ?? req.timeout_ms,
        worktree: tgt.worktree ?? req.worktree,
        ...tgt,
      }));
    } else {
      throw new Error("fanout_agents requires either `tasks` or `prompt` + `targets`.");
    }

    const concurrency = Math.max(1, Number(req.concurrency || config.maxConcurrency || 4));
    const failFast = Boolean(req.fail_fast);
    let aborted = false;
    let launchedIds = [];

    const handles = await runner.spawnBatch(taskList, {
      concurrency,
      onItemDone: async (finished) => {
        if (failFast && finished.status !== "completed" && !aborted) {
          aborted = true;
          for (const otherId of launchedIds) {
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
    launchedIds = handles.map((h) => h.agent_id);

    if (req.wait === false) {
      return {
        mode: "async",
        concurrency,
        launched_count: handles.length,
        agent_ids: launchedIds,
        agents: handles,
      };
    }

    const waitTimeoutMs =
      req.wait_timeout_ms !== undefined && req.wait_timeout_ms !== null
        ? Number(req.wait_timeout_ms)
        : config.defaultWaitTimeoutMs ?? 120000;

    const waitRes = await store.waitForMany(launchedIds, {
      mode: "all",
      timeout_ms: waitTimeoutMs,
    });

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
        hint: "Some agents are still running in background (avoided MCP call timeout). Call wait_agents with pending_agent_ids to collect them without losing completed results.",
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

  async function runPipeline(req) {
    const stages = req.stages;
    if (!Array.isArray(stages) || stages.length === 0) {
      throw new Error("pipeline mode requires a non-empty `stages` array.");
    }

    const stageOutputs = {};
    const stageResults = [];
    let prevOutput = req.input || "";
    const initialInput = req.input || "";

    for (let i = 0; i < stages.length; i += 1) {
      const stage = stages[i];
      const stageName = stage.name || `stage_${i + 1}`;
      const rawPrompt = stage.prompt || "";
      const hasPlaceholder = /\{\{\s*(prev|input|stages\.[a-zA-Z0-9_.-]+)\s*\}\}/.test(
        rawPrompt
      );
      let prompt = interpolateTemplate(rawPrompt, {
        prev: prevOutput,
        input: initialInput,
        stages: stageOutputs,
        round: i + 1,
      });
      if (!hasPlaceholder && prevOutput && stage.auto_handoff !== false) {
        prompt = `${prompt}\n\n<previous_stage_output>\n${prevOutput}\n</previous_stage_output>`;
      }

      const res = await runner.runAgent({
        ...stage,
        name: stageName,
        cwd: stage.cwd || req.cwd,
        context_window: stage.context_window ?? req.context_window,
        prompt,
        timeout_ms: stage.timeout_ms ?? req.timeout_ms,
        wait_timeout_ms: 0,
      });

      stageResults.push({
        stage: stageName,
        ...res,
      });

      if (res.status !== "completed" && !req.continue_on_error) {
        return {
          mode: "pipeline",
          status: "failed",
          failed_stage: stageName,
          stages: stageResults,
          final_output: res.output_text || "",
        };
      }

      prevOutput = res.output_text || "";
      stageOutputs[stageName] = prevOutput;
    }

    return {
      mode: "pipeline",
      status: "completed",
      stages: stageResults,
      final_output: prevOutput,
    };
  }

  async function runReviewLoop(req) {
    if (!req.author || !req.reviewer) {
      throw new Error("review_loop mode requires both `author` and `reviewer` specs.");
    }
    const task = req.task || req.prompt;
    if (!task) {
      throw new Error("review_loop mode requires `task` (or `prompt`).");
    }

    const maxRounds = Math.min(5, Math.max(1, Number(req.max_rounds) || 2));
    const criteria = req.criteria
      ? `\n\nReview criteria:\n${req.criteria}`
      : "";
    const rounds = [];
    let authorResult = null;
    let reviewerResult = null;
    let approved = false;

    for (let round = 1; round <= maxRounds; round += 1) {
      if (round === 1) {
        authorResult = await runner.runAgent({
          ...req.author,
          name: req.author.name || "author",
          role: req.author.role || "Implementation Author",
          cwd: req.author.cwd || req.cwd,
          context_window: req.author.context_window ?? req.context_window,
          prompt: task,
          timeout_ms: req.author.timeout_ms ?? req.timeout_ms,
          wait_timeout_ms: 0,
        });
      } else {
        const revisionPrompt =
          `Reviewer requested changes (Round ${round - 1}):\n\n` +
          `${reviewerResult.output_text}\n\n` +
          `Please address every concern above and update your solution/output.`;
        authorResult = await runner.sendToAgent({
          agent_id: authorResult.agent_id,
          prompt: revisionPrompt,
          model: req.author.model,
          reasoning_effort: req.author.reasoning_effort,
          context_window: req.author.context_window ?? req.context_window,
          timeout_ms: req.author.timeout_ms ?? req.timeout_ms,
          wait_timeout_ms: 0,
        });
      }

      if (authorResult.status !== "completed") {
        rounds.push({
          round,
          author: authorResult,
          reviewer: null,
          verdict: "AUTHOR_FAILED",
        });
        break;
      }

      const worktreeInfo = authorResult.worktree?.path
        ? `\nAuthor worked in isolated worktree: ${authorResult.worktree.path}\nGit status:\n${authorResult.git_summary?.status_short || "(clean)"}\nDiff stat:\n${authorResult.git_summary?.diff_stat || "(none)"}`
        : "";

      const reviewPrompt =
        round === 1
          ? `Review the following work for the task below.${criteria}\n\n` +
            `<task>\n${task}\n</task>${worktreeInfo}\n\n` +
            `<author_output>\n${authorResult.output_text}\n</author_output>\n\n` +
            `Begin your response with either "VERDICT: APPROVED" or "VERDICT: CHANGES_REQUESTED", followed by clear, actionable findings.`
          : `The author revised their work for Round ${round}.${criteria}${worktreeInfo}\n\n` +
            `<revised_output>\n${authorResult.output_text}\n</revised_output>\n\n` +
            `Begin your response with either "VERDICT: APPROVED" or "VERDICT: CHANGES_REQUESTED", followed by verification notes or remaining issues.`;

      if (!reviewerResult) {
        reviewerResult = await runner.runAgent({
          ...req.reviewer,
          name: req.reviewer.name || "reviewer",
          role: req.reviewer.role || "Strict Code Reviewer",
          permission_mode: req.reviewer.permission_mode || "read_only",
          cwd: authorResult.worktree?.path || req.reviewer.cwd || req.cwd,
          context_window: req.reviewer.context_window ?? req.context_window,
          prompt: reviewPrompt,
          timeout_ms: req.reviewer.timeout_ms ?? req.timeout_ms,
          wait_timeout_ms: 0,
        });
      } else {
        reviewerResult = await runner.sendToAgent({
          agent_id: reviewerResult.agent_id,
          prompt: reviewPrompt,
          model: req.reviewer.model,
          reasoning_effort: req.reviewer.reasoning_effort,
          context_window: req.reviewer.context_window ?? req.context_window,
          timeout_ms: req.reviewer.timeout_ms ?? req.timeout_ms,
          wait_timeout_ms: 0,
        });
      }

      const verdict =
        reviewerResult.status === "completed"
          ? parseReviewVerdict(reviewerResult.output_text)
          : "REVIEWER_FAILED";

      rounds.push({
        round,
        verdict,
        author: authorResult,
        reviewer: reviewerResult,
      });

      if (verdict === "APPROVED") {
        approved = true;
        break;
      }
      if (reviewerResult.status !== "completed") {
        break;
      }
    }

    return {
      mode: "review_loop",
      approved,
      rounds_completed: rounds.length,
      max_rounds: maxRounds,
      author_agent_id: authorResult?.agent_id || null,
      reviewer_agent_id: reviewerResult?.agent_id || null,
      final_output: authorResult?.output_text || "",
      final_review: reviewerResult?.output_text || "",
      rounds,
    };
  }

  async function runDebate(req) {
    const topic = req.topic || req.prompt;
    if (!topic) {
      throw new Error("debate mode requires `topic` (or `prompt`).");
    }
    const participants = req.participants;
    if (!Array.isArray(participants) || participants.length < 2) {
      throw new Error("debate mode requires at least 2 `participants`.");
    }

    const roundsCount = Math.min(4, Math.max(1, Number(req.rounds) || 2));
    const concurrency = req.concurrency || config.maxConcurrency || 4;
    const roundHistory = [];
    let latestResults = [];

    // Round 1: independent proposals
    const r1Prompt =
      `Topic / Question:\n${topic}\n\n` +
      `Provide your independent, well-reasoned analysis, concrete trade-offs, and recommendation.`;

    latestResults = await mapWithConcurrency(participants, concurrency, async (p, idx) => {
      return runner.runAgent({
        ...p,
        name: p.name || `debater-${idx + 1}`,
        role: p.role || `Panelist ${idx + 1}`,
        permission_mode: p.permission_mode || "read_only",
        cwd: p.cwd || req.cwd,
        context_window: p.context_window ?? req.context_window,
        prompt: r1Prompt,
        timeout_ms: p.timeout_ms ?? req.timeout_ms,
        wait_timeout_ms: 0,
      });
    });

    roundHistory.push({
      round: 1,
      responses: latestResults.map((r, i) => ({
        participant: participants[i].name || r.name,
        backend: r.backend,
        model: r.model,
        agent_id: r.agent_id,
        status: r.status,
        output_text: r.output_text,
      })),
    });

    // Subsequent cross-critique rounds
    for (let r = 2; r <= roundsCount; r += 1) {
      const prevSnapshots = latestResults.map((res, idx) => ({
        name: participants[idx].name || res.name,
        backend: res.backend,
        model: res.model,
        text: res.output_text || `(failed: ${res.error})`,
      }));

      latestResults = await mapWithConcurrency(participants, concurrency, async (p, idx) => {
        const prev = latestResults[idx];
        const peersBlock = prevSnapshots
          .filter((_, pIdx) => pIdx !== idx)
          .map(
            (peer) =>
              `### Peer: ${peer.name} (${peer.backend}/${peer.model || "default"})\n${peer.text}`
          )
          .join("\n\n");

        const critiquePrompt =
          `Round ${r} Cross-Critique:\nReview the other panelists' positions below. ` +
          `Identify strong points, flaws or blind spots, and refine your final recommendation.\n\n${peersBlock}`;

        if (prev.session_id) {
          return runner.sendToAgent({
            agent_id: prev.agent_id,
            prompt: critiquePrompt,
            timeout_ms: p.timeout_ms ?? req.timeout_ms,
            wait_timeout_ms: 0,
          });
        }
        return runner.runAgent({
          ...p,
          name: p.name || `debater-${idx + 1}`,
          permission_mode: p.permission_mode || "read_only",
          cwd: p.cwd || req.cwd,
          context_window: p.context_window ?? req.context_window,
          prompt: `Topic:\n${topic}\n\nYour previous position:\n${prev.output_text}\n\n${critiquePrompt}`,
          timeout_ms: p.timeout_ms ?? req.timeout_ms,
          wait_timeout_ms: 0,
        });
      });

      roundHistory.push({
        round: r,
        responses: latestResults.map((res, i) => ({
          participant: participants[i].name || res.name,
          backend: res.backend,
          model: res.model,
          agent_id: res.agent_id,
          status: res.status,
          output_text: res.output_text,
        })),
      });
    }

    let synthesis = null;
    if (req.synthesizer) {
      const allPositions = latestResults
        .map(
          (res, i) =>
            `### ${participants[i].name || res.name} (${res.backend}/${res.model || "default"})\n${res.output_text}`
        )
        .join("\n\n");

      synthesis = await runner.runAgent({
        ...req.synthesizer,
        name: req.synthesizer.name || "synthesizer",
        role: req.synthesizer.role || "Final Arbiter & Synthesizer",
        permission_mode: req.synthesizer.permission_mode || "read_only",
        cwd: req.synthesizer.cwd || req.cwd,
        context_window: req.synthesizer.context_window ?? req.context_window,
        prompt:
          `Synthesize the multi-agent debate on the topic below.\n\n` +
          `<topic>\n${topic}\n</topic>\n\n` +
          `<panelist_positions>\n${allPositions}\n</panelist_positions>\n\n` +
          `Summarize consensus points, key disagreements, risks, and give a clear decisive final recommendation.`,
        timeout_ms: req.synthesizer.timeout_ms ?? req.timeout_ms,
        wait_timeout_ms: 0,
      });
    }

    return {
      mode: "debate",
      topic,
      rounds_completed: roundHistory.length,
      rounds: roundHistory,
      synthesis,
      final_output: synthesis ? synthesis.output_text : "",
    };
  }

  async function collaborate(req) {
    const mode = String(req.mode || "").toLowerCase();
    if (mode === "pipeline") return runPipeline(req);
    if (mode === "review_loop") return runReviewLoop(req);
    if (mode === "debate") return runDebate(req);
    throw new Error(
      `Unsupported collaborate mode '${req.mode}'. Expected 'pipeline', 'review_loop', or 'debate'.`
    );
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
      statText = sRes.ok ? sRes.stdout.trim() : "";
      diffText = dRes.ok ? dRes.stdout.trim() : "";
    } else if (scope === "commit") {
      if (!req.commit_sha) {
        throw new Error("code_review with scope='commit' requires `commit_sha`.");
      }
      const [sRes, dRes] = await Promise.all([
        execFileQuick("git", ["show", "--stat", req.commit_sha], { cwd }),
        execFileQuick("git", ["show", req.commit_sha], { cwd }),
      ]);
      statText = sRes.ok ? sRes.stdout.trim() : "";
      diffText = dRes.ok ? dRes.stdout.trim() : "";
    } else {
      const [sRes, dRes, stagedRes] = await Promise.all([
        execFileQuick("git", ["diff", "--stat", "HEAD"], { cwd }),
        execFileQuick("git", ["diff", "HEAD"], { cwd }),
        execFileQuick("git", ["diff", "--cached"], { cwd }),
      ]);
      statText = sRes.ok ? sRes.stdout.trim() : "";
      diffText = dRes.ok ? dRes.stdout.trim() : stagedRes.stdout.trim();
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

    const diffPreview = diffText
      ? truncateText(diffText, req.max_diff_chars || 16000)
      : "(no tracked diff; inspect untracked or working tree files if any)";

    const baseInstructions = [
      `Review ${scope} changes in repository ${cwd}.`,
      req.instructions ? `Additional instructions:\n${req.instructions}` : "",
      `Git status:\n${statusText || "(clean)"}`,
      `Diff stat:\n${statText || "(none)"}`,
      req.include_diff_preview !== false ? `Diff preview:\n${diffPreview}` : "",
      "Report bugs, edge cases, security/concurrency risks, and maintainability concerns with file paths and line numbers when possible.",
    ]
      .filter(Boolean)
      .join("\n\n");

    const tasks = reviewers.map((rev, idx) => {
      const focusLine = rev.focus ? `Focus area: ${rev.focus}\n\n` : "";
      const useNativeCodex =
        rev.backend === "codex" &&
        req.native_review !== false &&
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
        prompt: useNativeCodex
          ? `${focusLine}${req.instructions || "Perform a thorough code review focusing on bugs, regressions, and security issues."}`
          : `${focusLine}${baseInstructions}`,
      };
    });

    const fanoutRes = await fanoutAgents({
      tasks,
      concurrency: req.concurrency || config.maxConcurrency || 4,
      wait: true,
      wait_timeout_ms: req.wait_timeout_ms,
    });

    return {
      scope,
      cwd,
      status_short: statusText,
      diff_stat: statText,
      partial_timeout: Boolean(fanoutRes.partial_timeout),
      pending_agent_ids: fanoutRes.pending_agent_ids || [],
      reviews: fanoutRes.results,
    };
  }

  return {
    fanoutAgents,
    collaborate,
    codeReview,
  };
}
