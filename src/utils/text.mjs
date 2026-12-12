/**
 * Preserve both head and tail when truncating long outputs.
 */
export function truncateText(text, maxChars = 40000) {
  if (typeof text !== "string") return "";
  if (!maxChars || maxChars <= 0 || text.length <= maxChars) return text;
  const headChars = Math.floor(maxChars * 0.65);
  const tailChars = Math.max(0, maxChars - headChars - 120);
  const omitted = text.length - headChars - tailChars;
  return (
    text.slice(0, headChars) +
    `\n\n... [truncated ${omitted} chars of ${text.length} total] ...\n\n` +
    (tailChars > 0 ? text.slice(text.length - tailChars) : "")
  );
}

/**
 * Append chunk to a bounded rolling tail string.
 */
export function appendRollingTail(current, chunk, maxBytes = 65536) {
  const next = (current || "") + chunk;
  if (next.length <= maxBytes) return next;
  return next.slice(next.length - maxBytes);
}

/**
 * Interpolate {{prev}}, {{input}}, {{round}}, and {{stages.<name>}}.
 */
export function interpolateTemplate(template, vars = {}) {
  if (typeof template !== "string") return "";
  return template.replace(/\{\{\s*([a-zA-Z0-9_.-]+)\s*\}\}/g, (match, key) => {
    if (key === "prev") return vars.prev ?? "";
    if (key === "input") return vars.input ?? "";
    if (key === "round") return vars.round !== undefined ? String(vars.round) : "";
    if (key.startsWith("stages.")) {
      const stageName = key.slice("stages.".length);
      if (vars.stages && Object.prototype.hasOwnProperty.call(vars.stages, stageName)) {
        return vars.stages[stageName] ?? "";
      }
      return "";
    }
    if (Object.prototype.hasOwnProperty.call(vars, key)) {
      return vars[key] ?? "";
    }
    return match;
  });
}

/**
 * Extract the first valid JSON object/array from an agent's output.
 */
export function extractJsonObject(text) {
  if (typeof text !== "string") return null;
  const trimmed = text.trim();
  if (!trimmed) return null;

  try {
    return JSON.parse(trimmed);
  } catch {
    // continue
  }

  const fenceMatch = trimmed.match(/```(?:json)?\s*([\s\S]*?)```/i);
  if (fenceMatch) {
    try {
      return JSON.parse(fenceMatch[1].trim());
    } catch {
      // continue
    }
  }

  const firstBrace = trimmed.indexOf("{");
  const lastBrace = trimmed.lastIndexOf("}");
  if (firstBrace !== -1 && lastBrace > firstBrace) {
    try {
      return JSON.parse(trimmed.slice(firstBrace, lastBrace + 1));
    } catch {
      // continue
    }
  }

  const firstBracket = trimmed.indexOf("[");
  const lastBracket = trimmed.lastIndexOf("]");
  if (firstBracket !== -1 && lastBracket > firstBracket) {
    try {
      return JSON.parse(trimmed.slice(firstBracket, lastBracket + 1));
    } catch {
      // continue
    }
  }

  return null;
}

function parseTomlScalar(rawVal) {
  let val = rawVal.trim();
  if (
    (val.startsWith('"') && val.includes('"', 1)) ||
    (val.startsWith("'") && val.includes("'", 1))
  ) {
    const q = val[0];
    const endQ = val.indexOf(q, 1);
    return val.slice(1, endQ);
  }
  const hashIdx = val.indexOf("#");
  if (hashIdx !== -1) val = val.slice(0, hashIdx).trim();
  if (val === "true") return true;
  if (val === "false") return false;
  if (/^-?\d+(\.\d+)?$/.test(val)) return Number(val);
  return val;
}

/**
 * Parse top-level key = "value" / key = value entries from a simple TOML file
 * (stops before the first [section] header).
 */
export function parseSimpleTomlKeys(content) {
  const result = {};
  if (typeof content !== "string") return result;

  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;
    if (line.startsWith("[")) break;
    const eqIdx = line.indexOf("=");
    if (eqIdx === -1) continue;
    const key = line.slice(0, eqIdx).trim();
    const rawVal = line.slice(eqIdx + 1).trim();
    if (!key) continue;
    result[key] = parseTomlScalar(rawVal);
  }
  return result;
}

/**
 * Lightweight section-aware TOML reader returning { _root: {...}, [section]: {...} }.
 */
export function parseTomlSections(content) {
  const result = { _root: {} };
  if (typeof content !== "string") return result;

  let currentSection = "_root";
  for (const rawLine of content.split(/\r?\n/)) {
    const line = rawLine.trim();
    if (!line || line.startsWith("#")) continue;

    // Handle [section] headers (skip [[array_of_tables]])
    if (line.startsWith("[[") && line.endsWith("]]")) {
      currentSection = line.slice(2, -2).trim();
      if (!result[currentSection]) result[currentSection] = {};
      continue;
    }
    if (line.startsWith("[") && line.endsWith("]")) {
      currentSection = line.slice(1, -1).trim();
      if (!result[currentSection]) result[currentSection] = {};
      continue;
    }

    const eqIdx = line.indexOf("=");
    if (eqIdx === -1) continue;
    const key = line.slice(0, eqIdx).trim();
    const rawVal = line.slice(eqIdx + 1).trim();
    if (!key) continue;
    result[currentSection][key] = parseTomlScalar(rawVal);
  }
  return result;
}

/**
 * Parse context window token counts like 500000, "500k", "256K", "1m", "1.05m", "500,000".
 */
export function parseContextWindow(val) {
  if (val === undefined || val === null || val === "") return null;
  if (typeof val === "number") {
    if (!Number.isFinite(val) || val <= 0) {
      throw new Error(`Invalid context_window: ${val}`);
    }
    return Math.round(val);
  }
  const str = String(val).trim().toLowerCase().replace(/[,\s_]/g, "");
  if (!str) return null;
  const match = str.match(/^(\d+(?:\.\d+)?)(k|m)?$/);
  if (!match) {
    throw new Error(
      `Invalid context_window '${val}'. Expected an integer or shorthand like '500k' or '1m'.`
    );
  }
  const num = Number(match[1]);
  const unit = match[2];
  const mult = unit === "m" ? 1_000_000 : unit === "k" ? 1_000 : 1;
  const tokens = Math.round(num * mult);
  if (!Number.isFinite(tokens) || tokens <= 0) {
    throw new Error(`Invalid context_window: ${val}`);
  }
  return tokens;
}
