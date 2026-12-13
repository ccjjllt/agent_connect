import { spawn } from "node:child_process";

export const MAX_TIMEOUT_MS = 2_147_483_647;

/**
 * Resolve a non-negative numeric timeout/limit without treating 0 as falsy.
 */
export function resolveTimeoutMs(val, fallback) {
  if (val === undefined || val === null || val === "") return fallback;
  const n = Number(val);
  return Number.isFinite(n) && n >= 0 ? n : fallback;
}

/**
 * Schedule an unref'd timeout safely even when delayMs exceeds Node's 32-bit
 * signed integer timer limit (~24.85 days). Returns a cancellation function.
 */
export function scheduleLongTimeout(fn, delayMs) {
  if (!Number.isFinite(delayMs) || delayMs <= 0) {
    return () => {};
  }
  let timer = null;
  let cancelled = false;
  const deadline = Date.now() + delayMs;

  const arm = (remaining) => {
    if (cancelled) return;
    const chunk = Math.min(remaining, MAX_TIMEOUT_MS);
    timer = setTimeout(() => {
      timer = null;
      if (cancelled) return;
      const left = deadline - Date.now();
      if (left > 0) {
        arm(left);
      } else {
        fn();
      }
    }, chunk);
    timer.unref();
  };

  arm(delayMs);

  return () => {
    cancelled = true;
    if (timer) {
      clearTimeout(timer);
      timer = null;
    }
  };
}

/**
 * Run a short-lived command without throwing on non-zero exit codes.
 */
export function execFileQuick(
  cmd,
  args = [],
  { cwd, timeoutMs = 15000, env, input } = {}
) {
  return new Promise((resolve) => {
    let stdout = "";
    let stderr = "";
    let settled = false;
    let timer = null;
    let killTimer = null;

    let child;
    try {
      child = spawn(cmd, args, {
        cwd,
        env: env || process.env,
        stdio: ["pipe", "pipe", "pipe"],
      });
    } catch (err) {
      resolve({
        ok: false,
        code: null,
        stdout: "",
        stderr: "",
        error: err.message,
      });
      return;
    }

    const finish = (result) => {
      if (settled) return;
      settled = true;
      if (timer) clearTimeout(timer);
      if (killTimer) clearTimeout(killTimer);
      resolve(result);
    };

    if (timeoutMs > 0) {
      timer = setTimeout(() => {
        try {
          child.kill("SIGTERM");
        } catch {
          // ignore
        }
        killTimer = setTimeout(() => {
          try {
            child.kill("SIGKILL");
          } catch {
            // ignore
          }
        }, 1500);
        killTimer.unref();
        finish({
          ok: false,
          code: null,
          stdout,
          stderr,
          timedOut: true,
          error: `Command timed out after ${timeoutMs}ms`,
        });
      }, timeoutMs);
      timer.unref();
    }

    child.stdout.on("data", (chunk) => {
      stdout += chunk.toString("utf8");
    });

    child.stderr.on("data", (chunk) => {
      stderr += chunk.toString("utf8");
    });

    child.on("error", (err) => {
      finish({
        ok: false,
        code: null,
        stdout,
        stderr,
        error: err.message,
      });
    });

    child.on("close", (code, signal) => {
      finish({
        ok: code === 0,
        code,
        signal,
        stdout,
        stderr,
        error: code === 0 ? null : stderr.trim() || `Exited with code ${code}`,
      });
    });

    child.stdin.on("error", () => {
      // Ignore EPIPE if child closes stdin early
    });
    if (input !== undefined && input !== null) {
      child.stdin.write(input);
    }
    child.stdin.end();
  });
}
