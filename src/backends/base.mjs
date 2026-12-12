import crypto from "node:crypto";
import fs from "node:fs";
import os from "node:os";
import path from "node:path";

export const PERMISSION_MODES = [
  "read_only",
  "workspace_write",
  "auto_approve",
  "full_access",
];

export function normalizePermissionMode(mode, fallback = "auto_approve") {
  if (!mode) return fallback;
  const val = String(mode).trim().toLowerCase();
  if (PERMISSION_MODES.includes(val)) return val;
  // Friendly aliases
  if (val === "readonly" || val === "read-only" || val === "plan") return "read_only";
  if (val === "workspace-write" || val === "accept_edits" || val === "acceptedits") {
    return "workspace_write";
  }
  if (val === "auto" || val === "auto-approve") return "auto_approve";
  if (val === "bypass" || val === "danger-full-access" || val === "full-access") {
    return "full_access";
  }
  return fallback;
}

export function createTempFile(prefix, filename, content) {
  const dir = fs.mkdtempSync(path.join(os.tmpdir(), `agent-connect-${prefix}-`));
  const filePath = path.join(dir, filename);
  fs.writeFileSync(filePath, content, "utf8");
  return { dir, filePath };
}

export function createEmptyTempDir(prefix) {
  return fs.mkdtempSync(path.join(os.tmpdir(), `agent-connect-${prefix}-`));
}

export function cleanupPaths(paths = []) {
  for (const p of paths) {
    if (!p) continue;
    try {
      const stat = fs.lstatSync(p);
      if (stat.isSymbolicLink()) {
        fs.unlinkSync(p);
        continue;
      }
      if (stat.isDirectory()) {
        // Belt-and-suspenders: unlink any top-level symlinks first so symlink targets
        // (e.g. ~/.grok/* inside an overlay dir) are never touched.
        for (const entry of fs.readdirSync(p, { withFileTypes: true })) {
          if (entry.isSymbolicLink()) {
            fs.unlinkSync(path.join(p, entry.name));
          }
        }
      }
      fs.rmSync(p, { recursive: true, force: true });
    } catch {
      // ignore cleanup failures
    }
  }
}

export function composePromptWithRole(prompt, { role, system_prompt } = {}) {
  const parts = [];
  if (system_prompt && String(system_prompt).trim()) {
    parts.push(`<system_prompt>\n${String(system_prompt).trim()}\n</system_prompt>`);
  }
  if (role && String(role).trim()) {
    parts.push(`<role>\n${String(role).trim()}\n</role>`);
  }
  if (parts.length === 0) return String(prompt ?? "");
  return `${parts.join("\n\n")}\n\n${String(prompt ?? "")}`;
}

export function filterModels(models, { includeHidden = false, query, provider } = {}) {
  let list = Array.isArray(models) ? [...models] : [];
  if (!includeHidden) {
    list = list.filter((m) => !m.hidden);
  }
  if (provider) {
    const p = String(provider).trim().toLowerCase();
    list = list.filter((m) => (m.provider || "").toLowerCase() === p);
  }
  if (query) {
    const q = String(query).trim().toLowerCase();
    list = list.filter((m) => {
      const hay = `${m.id || ""} ${m.name || ""} ${m.provider || ""} ${m.description || ""}`.toLowerCase();
      return hay.includes(q);
    });
  }
  return list;
}

export function randomId(prefix = "id") {
  return `${prefix}_${crypto.randomBytes(4).toString("hex")}`;
}

export function isImageFile(filePath) {
  const ext = path.extname(String(filePath)).toLowerCase();
  return [".png", ".jpg", ".jpeg", ".webp", ".gif", ".bmp"].includes(ext);
}

export function pushBoundedEvent(events, entry, max = 300) {
  events.push(entry);
  if (events.length > max) {
    events.splice(0, events.length - max);
  }
}
