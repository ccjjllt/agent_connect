use crate::core::types::{AgentEvent, ModelInfo};
use chrono::{SecondsFormat, Utc};
use rand::RngCore;
use serde_json::Value;
use std::collections::HashMap;
use std::path::Path;

pub const PERMISSION_MODES: [&str; 4] = [
    "read_only",
    "workspace_write",
    "auto_approve",
    "full_access",
];

pub fn now_iso() -> String {
    Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub fn random_id(prefix: &str) -> String {
    let mut bytes = [0u8; 4];
    rand::thread_rng().fill_bytes(&mut bytes);
    format!(
        "{prefix}_{:02x}{:02x}{:02x}{:02x}",
        bytes[0], bytes[1], bytes[2], bytes[3]
    )
}

pub fn resolve_timeout_ms(val: Option<i64>, fallback: u64) -> u64 {
    match val {
        Some(v) if v >= 0 => v as u64,
        _ => fallback,
    }
}

pub fn truncate_text(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return text.to_string();
    }
    let total_chars = text.chars().count();
    if total_chars <= max_chars {
        return text.to_string();
    }
    let head_chars = (max_chars as f64 * 0.65).floor() as usize;
    let tail_chars = max_chars.saturating_sub(head_chars + 120);
    let omitted = total_chars.saturating_sub(head_chars + tail_chars);

    let head: String = text.chars().take(head_chars).collect();
    let tail: String = if tail_chars > 0 {
        text.chars().skip(total_chars - tail_chars).collect()
    } else {
        String::new()
    };

    format!("{head}\n\n... [truncated {omitted} chars of {total_chars} total] ...\n\n{tail}")
}

pub fn append_rolling_tail(current: &str, chunk: &str, max_bytes: usize) -> String {
    let mut combined = String::with_capacity(current.len() + chunk.len());
    combined.push_str(current);
    combined.push_str(chunk);
    if max_bytes == 0 || combined.len() <= max_bytes {
        return combined;
    }
    let mut start = combined.len() - max_bytes;
    while start < combined.len() && !combined.is_char_boundary(start) {
        start += 1;
    }
    combined[start..].to_string()
}

pub fn append_rolling_tail_in_place(buf: &mut String, chunk: &str, max_bytes: usize) {
    buf.push_str(chunk);
    if max_bytes > 0 && buf.len() > max_bytes {
        let mut start = buf.len() - max_bytes;
        while start < buf.len() && !buf.is_char_boundary(start) {
            start += 1;
        }
        buf.drain(..start);
    }
}

pub fn normalize_permission_mode(mode: Option<&str>, fallback: &str) -> String {
    let Some(raw) = mode else {
        return fallback.to_string();
    };
    let val = raw.trim().to_ascii_lowercase();
    if val.is_empty() {
        return fallback.to_string();
    }
    if PERMISSION_MODES.contains(&val.as_str()) {
        return val;
    }
    match val.as_str() {
        "readonly" | "read-only" | "plan" => "read_only".to_string(),
        "workspace-write" | "accept_edits" | "acceptedits" => "workspace_write".to_string(),
        "auto" | "auto-approve" => "auto_approve".to_string(),
        "bypass" | "danger-full-access" | "full-access" => "full_access".to_string(),
        _ => fallback.to_string(),
    }
}

pub fn compose_prompt_with_role(
    prompt: &str,
    role: Option<&str>,
    system_prompt: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if let Some(sp) = system_prompt {
        let trimmed = sp.trim();
        if !trimmed.is_empty() {
            parts.push(format!("<system_prompt>\n{trimmed}\n</system_prompt>"));
        }
    }
    if let Some(r) = role {
        let trimmed = r.trim();
        if !trimmed.is_empty() {
            parts.push(format!("<role>\n{trimmed}\n</role>"));
        }
    }
    if parts.is_empty() {
        prompt.to_string()
    } else {
        format!("{}\n\n{}", parts.join("\n\n"), prompt)
    }
}

pub fn filter_models(
    models: Vec<ModelInfo>,
    include_hidden: bool,
    query: Option<&str>,
    provider: Option<&str>,
) -> Vec<ModelInfo> {
    let provider_lc = provider.map(|p| p.trim().to_ascii_lowercase()).filter(|p| !p.is_empty());
    let query_lc = query.map(|q| q.trim().to_ascii_lowercase()).filter(|q| !q.is_empty());

    models
        .into_iter()
        .filter(|m| include_hidden || !m.hidden)
        .filter(|m| {
            provider_lc
                .as_ref()
                .is_none_or(|p| m.provider.to_ascii_lowercase() == *p)
        })
        .filter(|m| {
            query_lc.as_ref().is_none_or(|q| {
                let hay = format!(
                    "{} {} {} {}",
                    m.id, m.name, m.provider, m.description
                )
                .to_ascii_lowercase();
                hay.contains(q)
            })
        })
        .collect()
}

pub fn is_image_file(file_path: &str) -> bool {
    let ext = Path::new(file_path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| format!(".{}", e.to_ascii_lowercase()))
        .unwrap_or_default();
    matches!(
        ext.as_str(),
        ".png" | ".jpg" | ".jpeg" | ".webp" | ".gif" | ".bmp"
    )
}

pub fn push_bounded_event(events: &mut Vec<AgentEvent>, entry: AgentEvent, max: usize) {
    events.push(entry);
    if events.len() > max {
        let drop_n = events.len() - max;
        events.drain(0..drop_n);
    }
}

fn parse_toml_scalar(raw_val: &str) -> Value {
    let val = raw_val.trim();
    if let Some(first) = val.chars().next() {
        if first == '"' || first == '\'' {
            if let Some(end_idx) = val[1..].find(first) {
                return Value::String(val[1..1 + end_idx].to_string());
            }
        }
    }
    let clean = match val.find('#') {
        Some(idx) => val[..idx].trim(),
        None => val,
    };
    if clean == "true" {
        return Value::Bool(true);
    }
    if clean == "false" {
        return Value::Bool(false);
    }
    if let Ok(i) = clean.parse::<i64>() {
        return Value::from(i);
    }
    if let Ok(f) = clean.parse::<f64>() {
        if f.is_finite() {
            if let Some(n) = serde_json::Number::from_f64(f) {
                return Value::Number(n);
            }
        }
    }
    Value::String(clean.to_string())
}

pub fn parse_toml_sections(content: &str) -> HashMap<String, HashMap<String, Value>> {
    let mut result: HashMap<String, HashMap<String, Value>> = HashMap::new();
    result.insert("_root".to_string(), HashMap::new());
    let mut current_section = "_root".to_string();

    for raw_line in content.lines() {
        let line = raw_line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        if line.starts_with("[[") && line.ends_with("]]") {
            current_section = line[2..line.len() - 2].trim().to_string();
            result.entry(current_section.clone()).or_default();
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            current_section = line[1..line.len() - 1].trim().to_string();
            result.entry(current_section.clone()).or_default();
            continue;
        }
        if let Some(eq_idx) = line.find('=') {
            let key = line[..eq_idx].trim();
            let raw_val = line[eq_idx + 1..].trim();
            if !key.is_empty() {
                result
                    .entry(current_section.clone())
                    .or_default()
                    .insert(key.to_string(), parse_toml_scalar(raw_val));
            }
        }
    }
    result
}

pub fn parse_context_window(val: Option<&Value>) -> Result<Option<u64>, String> {
    let Some(v) = val else {
        return Ok(None);
    };
    if v.is_null() {
        return Ok(None);
    }
    if let Some(i) = v.as_i64() {
        if i <= 0 {
            return Err(format!("Invalid context_window: {i}"));
        }
        return Ok(Some(i as u64));
    }
    if let Some(u) = v.as_u64() {
        if u == 0 {
            return Err("Invalid context_window: 0".to_string());
        }
        return Ok(Some(u));
    }
    if let Some(f) = v.as_f64() {
        if !f.is_finite() || f <= 0.0 {
            return Err(format!("Invalid context_window: {f}"));
        }
        return Ok(Some(f.round() as u64));
    }
    if let Some(s) = v.as_str() {
        return parse_context_window_str(s);
    }
    Err(format!("Invalid context_window: {v}"))
}

pub fn parse_context_window_str(raw: &str) -> Result<Option<u64>, String> {
    let cleaned: String = raw
        .trim()
        .to_ascii_lowercase()
        .chars()
        .filter(|c| !matches!(c, ',' | '_' | ' ' | '\t' | '\n' | '\r'))
        .collect();
    if cleaned.is_empty() {
        return Ok(None);
    }
    let (num_str, mult) = if let Some(s) = cleaned.strip_suffix('k') {
        (s, 1_000.0)
    } else if let Some(s) = cleaned.strip_suffix('m') {
        (s, 1_000_000.0)
    } else {
        (cleaned.as_str(), 1.0)
    };

    if num_str.is_empty()
        || !num_str.chars().all(|c| c.is_ascii_digit() || c == '.')
        || num_str.matches('.').count() > 1
        || num_str.starts_with('.')
        || num_str.ends_with('.')
    {
        return Err(format!(
            "Invalid context_window '{raw}'. Expected an integer or shorthand like '500k' or '1m'."
        ));
    }
    let num: f64 = num_str.parse().map_err(|_| {
        format!("Invalid context_window '{raw}'. Expected an integer or shorthand like '500k' or '1m'.")
    })?;
    let tokens_f = (num * mult).round();
    if !tokens_f.is_finite() || tokens_f <= 0.0 || tokens_f > u64::MAX as f64 {
        return Err(format!("Invalid context_window: {raw}"));
    }
    Ok(Some(tokens_f as u64))
}
