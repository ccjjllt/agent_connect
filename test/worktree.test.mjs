import assert from "node:assert/strict";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";
import test from "node:test";
import { createWorktree, getWorktreeDiff, removeWorktree } from "../src/core/worktree.mjs";
import { execFileQuick } from "../src/utils/exec.mjs";

test("git worktree isolation creates, diffs, and cleans up without dirtying parent repo", async () => {
  const repoDir = fs.mkdtempSync(path.join(os.tmpdir(), "ac-wt-repo-"));

  try {
    await execFileQuick("git", ["init"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.email", "test@example.com"], { cwd: repoDir });
    await execFileQuick("git", ["config", "user.name", "Test User"], { cwd: repoDir });
    fs.writeFileSync(path.join(repoDir, "app.txt"), "hello\n", "utf8");
    await execFileQuick("git", ["add", "app.txt"], { cwd: repoDir });
    const commitRes = await execFileQuick("git", ["commit", "-m", "init"], { cwd: repoDir });
    assert.equal(commitRes.ok, true);

    const wt = await createWorktree(repoDir, "worker-a");
    assert.equal(fs.existsSync(wt.path), true);
    assert.ok(wt.branch.startsWith("agent-connect/worker-a-"));

    // Modify existing file & create new file inside worktree
    fs.writeFileSync(path.join(wt.path, "app.txt"), "hello world\n", "utf8");
    fs.writeFileSync(path.join(wt.path, "new.txt"), "extra\n", "utf8");

    // Parent repo must remain completely clean
    const parentStatus = await execFileQuick("git", ["status", "--short"], { cwd: repoDir });
    assert.equal(parentStatus.stdout.trim(), "");

    const diff = await getWorktreeDiff(wt.path, { includePatch: true });
    assert.equal(diff.has_changes, true);
    assert.match(diff.status_short, /app\.txt/);
    assert.match(diff.status_short, /new\.txt/);
    assert.ok(diff.untracked_files.includes("new.txt"));
    assert.match(diff.diff_patch, /\+hello world/);

    const rm = await removeWorktree(wt.repoRoot, wt.path, {
      deleteBranch: true,
      branch: wt.branch,
    });
    assert.equal(rm.removedWorktree, true);
    assert.equal(rm.deletedBranch, true);
    assert.equal(fs.existsSync(wt.path), false);
  } finally {
    fs.rmSync(repoDir, { recursive: true, force: true });
  }
});
