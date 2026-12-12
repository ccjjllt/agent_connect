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
    let val = line.slice(eqIdx + 1).trim();
    if (!key) continue;
    // Strip inline comment outside quotes
    if (
      (val.startsWith('"') && val.includes('"', 1)) ||
      (val.startsWith("'") && val.includes("'", 1))
    ) {
      const q = val[0];
      const endQ = val.indexOf(q, 1);
      val = val.slice(1, endQ);
      result[key] = val;
      continue;
    }
    const hashIdx = val.indexOf("#");
    if (hashIdx !== -1) val = val.slice(0, hashIdx).trim();
    if (val === "true") result[key] = true;
    else if (val === "false") result[key] = false;
    else if (/^-?\d+(\.\d+)?$/.test(val)) result[key] = Number(val);
    else result[key] = val;
  }
  return result;
}
