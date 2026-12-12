import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import { execFileQuick } from "../utils/exec.mjs";
import { getGitRoot } from "../utils/paths.mjs";
import { truncateText } from "../utils/text.mjs";

function sanitizeLabel(label) {
  const cleaned = String(label || "agent")
    .toLowerCase()
    .replace(/[^a-z0-9_-]+/g, "-")
    .replace(/^-+|-+$/g, "")
    .slice(0, 28);
  return cleaned || "agent";
}

export async function createWorktree(repoDir, label = "agent") {
  const repoRoot = await getGitRoot(repoDir);
  if (!repoRoot) {
    throw new Error(`Worktree isolation requires a git repository: ${repoDir}`);
  }

  // Ensure HEAD exists (repo has at least one commit)
  const headCheck = await execFileQuick("git", ["rev-parse", "--verify", "HEAD"], {
    cwd: repoRoot,
    timeoutMs: 5000,
  });
  if (!headCheck.ok) {
    throw new Error(
      `Cannot create worktree in '${repoRoot}': repository has no commits (HEAD does not exist).`
    );
  }

  const shortId = crypto.randomBytes(3).toString("hex");
  const safeLabel = sanitizeLabel(label);
  const repoName = sanitizeLabel(path.basename(repoRoot));
  const branch = `agent-connect/${safeLabel}-${shortId}`;
  const baseDir = path.join(os.tmpdir(), "agent-connect-worktrees");
  fs.mkdirSync(baseDir, { recursive: true });
  const worktreePath = path.join(baseDir, `${repoName}-${safeLabel}-${shortId}`);

  const res = await execFileQuick(
    "git",
    ["worktree", "add", "-b", branch, worktreePath, "HEAD"],
    { cwd: repoRoot, timeoutMs: 20000 }
  );
  if (!res.ok) {
    throw new Error(`Failed to create git worktree: ${res.error || res.stderr}`);
  }

  return {
    path: worktreePath,
    branch,
    repoRoot,
  };
}

export async function getWorktreeDiff(
  worktreePath,
  { includePatch = false, maxDiffChars = 12000 } = {}
) {
  if (!worktreePath || !fs.existsSync(worktreePath)) {
    return null;
  }

  const [statusRes, statRes, untrackedRes] = await Promise.all([
    execFileQuick("git", ["status", "--short"], { cwd: worktreePath, timeoutMs: 10000 }),
    execFileQuick("git", ["diff", "--stat", "HEAD"], { cwd: worktreePath, timeoutMs: 10000 }),
    execFileQuick("git", ["ls-files", "--others", "--exclude-standard"], {
      cwd: worktreePath,
      timeoutMs: 10000,
    }),
  ]);

  const statusShort = statusRes.ok ? statusRes.stdout.trim() : "";
  const diffStat = statRes.ok ? statRes.stdout.trim() : "";
  const untrackedFiles = untrackedRes.ok
    ? untrackedRes.stdout
        .split(/\r?\n/)
        .map((s) => s.trim())
        .filter(Boolean)
    : [];

  const summary = {
    has_changes: Boolean(statusShort || diffStat || untrackedFiles.length > 0),
    status_short: statusShort,
    diff_stat: diffStat,
    untracked_files: untrackedFiles,
  };

  if (includePatch) {
    const patchRes = await execFileQuick("git", ["diff", "HEAD"], {
      cwd: worktreePath,
      timeoutMs: 15000,
    });
    summary.diff_patch = patchRes.ok ? truncateText(patchRes.stdout.trim(), maxDiffChars) : "";
  }

  return summary;
}

export async function removeWorktree(
  repoRoot,
  worktreePath,
  { deleteBranch = false, branch = null } = {}
) {
  const results = { removedWorktree: false, deletedBranch: false, errors: [] };
  if (worktreePath) {
    const rmRes = await execFileQuick(
      "git",
      ["worktree", "remove", "--force", worktreePath],
      { cwd: repoRoot || path.dirname(worktreePath), timeoutMs: 15000 }
    );
    if (rmRes.ok) {
      results.removedWorktree = true;
    } else {
      // Fallback cleanup if directory was already partially removed
      try {
        fs.rmSync(worktreePath, { recursive: true, force: true });
        if (repoRoot) {
          await execFileQuick("git", ["worktree", "prune"], {
            cwd: repoRoot,
            timeoutMs: 10000,
          });
        }
        results.removedWorktree = true;
      } catch (err) {
        results.errors.push(rmRes.error || err.message);
      }
    }
  }

  if (deleteBranch && branch && repoRoot) {
    const brRes = await execFileQuick("git", ["branch", "-D", branch], {
      cwd: repoRoot,
      timeoutMs: 10000,
    });
    if (brRes.ok) {
      results.deletedBranch = true;
    } else {
      results.errors.push(brRes.error || brRes.stderr);
    }
  }

  return results;
}
