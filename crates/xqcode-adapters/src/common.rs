use crate::{AdapterRunRequest, AgentEvent};
use base64::Engine as _;
use serde_json::Value;
use std::collections::HashSet;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::process::{Child, Command};
use xqcode_proto::{ChatAttachment, PlanStep, PlanStepStatus};

/// Maximum raw byte size of a raster image attachment inlined as base64 into an adapter request.
pub const MAX_INLINE_ADAPTER_IMAGE_BYTES: u64 = 10 * 1024 * 1024;

/// Reads a raster image attachment from disk and encodes it as standard base64 if it is a
/// regular file within `max_bytes`. Logs a warning and returns `None` when a raster image
/// attachment cannot be read or exceeds `max_bytes`.
pub fn read_image_attachment_base64(
    att: &ChatAttachment,
    max_bytes: u64,
) -> Option<(String, String)> {
    if !att.is_raster_image() {
        return None;
    }
    let Some(raw_path) = att
        .local_path
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    else {
        tracing::warn!(
            attachment_id = %att.id,
            name = %att.name,
            "raster image attachment has no local_path; skipping inline base64"
        );
        return None;
    };
    let path = Path::new(raw_path);
    let mut file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) => {
            tracing::warn!(
                attachment_id = %att.id,
                name = %att.name,
                path = %path.display(),
                error = %err,
                "failed to open raster image attachment; skipping inline base64"
            );
            return None;
        }
    };
    let meta = match file.metadata() {
        Ok(m) => m,
        Err(err) => {
            tracing::warn!(
                attachment_id = %att.id,
                name = %att.name,
                path = %path.display(),
                error = %err,
                "failed to stat raster image attachment; skipping inline base64"
            );
            return None;
        }
    };
    if !meta.is_file() {
        tracing::warn!(
            attachment_id = %att.id,
            name = %att.name,
            path = %path.display(),
            "raster image attachment path is not a regular file; skipping inline base64"
        );
        return None;
    }
    if meta.len() > max_bytes {
        tracing::warn!(
            attachment_id = %att.id,
            name = %att.name,
            path = %path.display(),
            size_bytes = meta.len(),
            max_bytes,
            "raster image attachment exceeds inline limit; skipping inline base64"
        );
        return None;
    }
    let mut bytes = Vec::with_capacity(meta.len() as usize);
    let mut limited = (&mut file).take(max_bytes.saturating_add(1));
    if let Err(err) = limited.read_to_end(&mut bytes) {
        tracing::warn!(
            attachment_id = %att.id,
            name = %att.name,
            path = %path.display(),
            error = %err,
            "failed to read raster image attachment; skipping inline base64"
        );
        return None;
    }
    if bytes.len() as u64 > max_bytes {
        tracing::warn!(
            attachment_id = %att.id,
            name = %att.name,
            path = %path.display(),
            size_bytes = bytes.len(),
            max_bytes,
            "raster image attachment grew past inline limit while reading; skipping inline base64"
        );
        return None;
    }
    let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
    Some((att.mime_type.clone(), b64))
}

/// Returns unique existing parent directories for attachments whose `local_path` lies outside
/// `workspace_path` (canonicalizing paths when possible, falling back cleanly otherwise).
pub fn unique_attachment_parent_dirs(
    attachments: &[ChatAttachment],
    workspace_path: &str,
) -> Vec<PathBuf> {
    let ws_trimmed = workspace_path.trim();
    let ws_canon = (!ws_trimmed.is_empty()).then(|| {
        let p = Path::new(ws_trimmed);
        std::fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf())
    });

    let mut seen = HashSet::new();
    let mut dirs = Vec::new();
    for att in attachments {
        let Some(raw_path) = att
            .local_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let Some(parent) = Path::new(raw_path)
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
        else {
            continue;
        };
        if !parent.is_dir() {
            continue;
        }
        let canon_parent = std::fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
        if let Some(ws) = ws_canon.as_ref()
            && canon_parent.starts_with(ws)
        {
            continue;
        }
        if seen.insert(canon_parent.clone()) {
            dirs.push(canon_parent);
        }
    }
    dirs
}

/// Appends a sanitized `[ATTACHMENTS]` reference block to `prompt` when `attachments` is
/// non-empty and `prompt` does not already contain `[ATTACHMENTS]`.
pub fn prompt_with_attachment_refs(prompt: &str, attachments: &[ChatAttachment]) -> String {
    if attachments.is_empty() || prompt.contains("[ATTACHMENTS]") {
        return prompt.to_string();
    }
    let lines: Vec<String> = attachments
        .iter()
        .map(|att| {
            let name = sanitize_attachment_field(&att.name);
            let mime = sanitize_attachment_field(&att.mime_type);
            let path = att
                .local_path
                .as_deref()
                .map(sanitize_attachment_field)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "(unavailable)".to_string());
            format!("- {name} ({mime}, {} bytes): {path}", att.size_bytes)
        })
        .collect();
    let refs_block = format!("[ATTACHMENTS]\n{}", lines.join("\n"));
    if prompt.trim().is_empty() {
        refs_block
    } else {
        format!("{}\n\n{refs_block}", prompt.trim_end())
    }
}

/// Returns existing regular-file `local_path`s for all raster image attachments.
pub fn existing_raster_image_paths(attachments: &[ChatAttachment]) -> Vec<PathBuf> {
    let mut out = Vec::new();
    for att in attachments {
        if !att.is_raster_image() {
            continue;
        }
        let Some(raw_path) = att
            .local_path
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            tracing::warn!(
                attachment_id = %att.id,
                name = %att.name,
                "raster image attachment has no local_path; skipping image path flag"
            );
            continue;
        };
        let path = PathBuf::from(raw_path);
        if path.is_file() {
            out.push(path);
        } else {
            tracing::warn!(
                attachment_id = %att.id,
                name = %att.name,
                path = %path.display(),
                "raster image attachment path is missing or not a regular file; skipping image path flag"
            );
        }
    }
    out
}

fn sanitize_attachment_field(raw: &str) -> String {
    raw.chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Checks whether text that is already known to represent an error/failure indicates a rate limit
/// or transient capacity/overloaded condition (HTTP 429, 529, RESOURCE_EXHAUSTED, etc.).
pub(crate) fn is_rate_limit_error_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    contains_isolated_token(&lower, "429")
        || contains_isolated_token(&lower, "529")
        || lower.contains("resource_exhausted")
        || lower.contains("resource exhausted")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("rate_limit")
        || lower.contains("ratelimit")
        || lower.contains("overloaded_error")
        || lower.contains("api is overloaded")
        || lower.contains("temporarily overloaded")
        || lower.contains("quota exceeded")
        || lower.contains("exceeded your current quota")
        || lower.contains("insufficient_quota")
        || lower.contains("retry-after")
        || lower.contains("retry_after")
}

/// Checks whether a raw stdout line (which might be normal prose) explicitly signals a rate limit.
pub(crate) fn is_explicit_rate_limit_line(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("resource_exhausted")
        || lower.contains("too many requests")
        || lower.contains("rate limit exceeded")
        || lower.contains("rate_limit_exceeded")
        || lower.contains("overloaded_error")
        || lower.contains("quota exceeded")
        || lower.contains("http 429")
        || lower.contains("http/1.1 429")
        || lower.contains("http/2 429")
        || lower.contains("status 429")
        || lower.contains("status: 429")
        || lower.contains("status=429")
        || lower.contains("code 429")
        || lower.contains("code: 429")
        || lower.contains("error 429")
        || lower.contains("http 529")
        || lower.contains("status 529")
        || lower.contains("529 overloaded")
        || lower.contains("retry-after:")
}

fn contains_isolated_token(haystack: &str, token: &str) -> bool {
    let bytes = haystack.as_bytes();
    for (idx, _) in haystack.match_indices(token) {
        let left_ok = idx == 0 || !bytes[idx - 1].is_ascii_alphanumeric();
        let right_idx = idx + token.len();
        let right_ok = right_idx == bytes.len() || !bytes[right_idx].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

/// Parses retry delay in seconds from error text or HTTP Retry-After snippets.
pub(crate) fn parse_retry_after_secs(text: &str) -> Option<f64> {
    let lower = text.to_ascii_lowercase();

    let ms_keys = ["retry_after_ms", "retry-after-ms", "delayms", "delay_ms"];
    for key in ms_keys {
        if let Some(secs) = extract_duration_after_key(&lower, key, true) {
            return Some(secs);
        }
    }

    let sec_keys = [
        "retry_after_secs",
        "retry-after-secs",
        "retry_after",
        "retry-after",
        "retrydelay",
        "retry_delay",
        "try again in ",
        "retry in ",
        "resets in ",
        "reset in ",
        "wait ",
    ];
    for key in sec_keys {
        if let Some(secs) = extract_duration_after_key(&lower, key, false) {
            return Some(secs);
        }
    }

    None
}

fn extract_duration_after_key(lower: &str, key: &str, default_millis: bool) -> Option<f64> {
    for (idx, _) in lower.match_indices(key) {
        let mut rest = &lower[idx + key.len()..];
        rest = rest.trim_start_matches(|c: char| {
            c.is_ascii_whitespace() || matches!(c, ':' | '=' | '"' | '\'')
        });

        let num_len = scan_number_prefix(rest);
        if num_len == 0 {
            continue;
        }
        let Ok(raw_val) = rest[..num_len].parse::<f64>() else {
            continue;
        };
        if !raw_val.is_finite() || raw_val < 0.0 {
            continue;
        }

        let after_num = rest[num_len..].trim_start();
        let unit_len = after_num
            .bytes()
            .take_while(|b| b.is_ascii_alphabetic())
            .count();
        let unit = &after_num[..unit_len];

        let multiplier = match unit {
            "ms" | "msec" | "msecs" | "millisecond" | "milliseconds" => 0.001,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3600.0,
            _ if default_millis => 0.001,
            _ => 1.0,
        };

        return Some(raw_val * multiplier);
    }
    None
}

fn scan_number_prefix(s: &str) -> usize {
    let mut len = 0;
    let mut seen_dot = false;
    let mut seen_digit = false;
    for (i, ch) in s.char_indices() {
        if ch.is_ascii_digit() {
            seen_digit = true;
            len = i + ch.len_utf8();
        } else if ch == '.' && !seen_dot && seen_digit {
            // Look ahead to ensure dot is followed by a digit (not sentence punctuation).
            let next = s[i + 1..].chars().next();
            if next.is_some_and(|c| c.is_ascii_digit()) {
                seen_dot = true;
                len = i + ch.len_utf8();
            } else {
                break;
            }
        } else {
            break;
        }
    }
    if seen_digit { len } else { 0 }
}

/// Extracts retry-after seconds from structured JSON fields if present, falling back to text scan.
pub(crate) fn extract_retry_after_from_json(val: &Value, fallback_text: &str) -> Option<f64> {
    for key in [
        "retry_after_secs",
        "retryAfterSecs",
        "retry_after",
        "retryAfter",
    ] {
        if let Some(num) = val.get(key).and_then(|v| v.as_f64())
            && num.is_finite()
            && num >= 0.0
        {
            return Some(num);
        }
    }
    for key in ["retry_after_ms", "retryAfterMs", "delayMs", "delay_ms"] {
        if let Some(ms) = val.get(key).and_then(|v| v.as_f64())
            && ms.is_finite()
            && ms >= 0.0
        {
            return Some(ms / 1000.0);
        }
    }
    if let Some(delay_str) = val
        .get("retryDelay")
        .or_else(|| val.get("retry_delay"))
        .and_then(|v| v.as_str())
    {
        let normalized = format!("retryDelay: {delay_str}");
        if let Some(secs) = parse_retry_after_secs(&normalized) {
            return Some(secs);
        }
    }
    parse_retry_after_secs(fallback_text)
}

/// Extracts human-readable text from a string, array of content blocks, or nested JSON value.
pub(crate) fn extract_text_content(val: &Value) -> String {
    match val {
        Value::String(s) => s.clone(),
        Value::Array(items) => items
            .iter()
            .filter_map(|item| {
                let s = extract_text_content(item);
                if s.is_empty() { None } else { Some(s) }
            })
            .collect::<Vec<_>>()
            .join("\n"),
        Value::Object(map) => {
            if let Some(s) = map.get("text").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(s) = map.get("thinking").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(c) = map.get("content") {
                let s = extract_text_content(c);
                if !s.is_empty() {
                    return s;
                }
            }
            if let Some(s) = map.get("output").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            if let Some(s) = map.get("message").and_then(|v| v.as_str()) {
                return s.to_string();
            }
            serde_json::to_string(val).unwrap_or_default()
        }
        Value::Null => String::new(),
        other => other.to_string(),
    }
}

pub(crate) fn parse_usage_json(
    usage: &Value,
    cost_override: Option<f64>,
    context_limit_override: Option<u64>,
    add_cache_tokens_to_input: bool,
) -> xqcode_proto::UsageTelemetry {
    let base_input = usage
        .get("input_tokens")
        .or_else(|| usage.get("inputTokens"))
        .or_else(|| usage.get("input"))
        .or_else(|| usage.get("prompt_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_read = usage
        .get("cache_read_input_tokens")
        .or_else(|| usage.get("cache_read_tokens"))
        .or_else(|| usage.get("cacheRead"))
        .or_else(|| usage.get("cached_input_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);
    let cache_write = usage
        .get("cache_creation_input_tokens")
        .or_else(|| usage.get("cacheWrite"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let input_tokens = if add_cache_tokens_to_input {
        base_input
            .saturating_add(cache_read)
            .saturating_add(cache_write)
    } else {
        base_input
    };

    let output_tokens = usage
        .get("output_tokens")
        .or_else(|| usage.get("outputTokens"))
        .or_else(|| usage.get("output"))
        .or_else(|| usage.get("completion_tokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or(0);

    let context_used = usage
        .get("context_used")
        .or_else(|| usage.get("total_tokens"))
        .or_else(|| usage.get("totalTokens"))
        .and_then(|v| v.as_u64())
        .unwrap_or_else(|| input_tokens.saturating_add(output_tokens));

    let context_limit = context_limit_override
        .or_else(|| {
            usage
                .get("context_limit")
                .or_else(|| usage.get("contextWindow"))
                .and_then(|v| v.as_u64())
        })
        .unwrap_or(0);

    let estimated_cost_usd = cost_override
        .or_else(|| {
            usage
                .get("estimated_cost_usd")
                .or_else(|| usage.get("total_cost_usd"))
                .or_else(|| usage.get("cost_usd"))
                .and_then(|v| v.as_f64())
        })
        .or_else(|| {
            usage
                .get("cost")
                .and_then(|c| c.get("total").or(Some(c)))
                .and_then(|v| v.as_f64())
        })
        .unwrap_or(0.0);

    xqcode_proto::UsageTelemetry {
        input_tokens,
        output_tokens,
        context_used,
        context_limit,
        estimated_cost_usd,
        quota_remaining_pct: usage
            .get("quota_remaining_pct")
            .and_then(|v| v.as_f64())
            .map(|v| v as f32),
        rate_limit_resets_at: None,
    }
}

/// Extracts millisecond duration from JSON duration fields (`duration_seconds`, `duration_ms`, etc.).
pub(crate) fn extract_duration_ms(val: &Value) -> Option<u64> {
    for key in ["duration_ms", "durationMs", "elapsed_ms", "elapsedMs"] {
        if let Some(ms) = val.get(key).and_then(|v| v.as_f64())
            && ms.is_finite()
            && ms >= 0.0
        {
            return Some(ms.round() as u64);
        }
    }
    for key in [
        "duration_seconds",
        "durationSeconds",
        "elapsed_seconds",
        "elapsedSeconds",
    ] {
        if let Some(secs) = val.get(key).and_then(|v| v.as_f64())
            && secs.is_finite()
            && secs >= 0.0
        {
            return Some((secs * 1000.0).round() as u64);
        }
    }
    None
}

/// Parses a JSON array of plan/todo entries (ACP `entries`, Claude `todos`, Codex `items`, Agy `steps`).
pub(crate) fn parse_plan_steps_array(arr: &[Value]) -> Vec<PlanStep> {
    let mut steps = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(obj) = item.as_object() else {
            if let Some(s) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
                steps.push(PlanStep {
                    title: s.to_string(),
                    status: PlanStepStatus::Pending,
                    priority: None,
                });
            }
            continue;
        };
        let title = obj
            .get("title")
            .or_else(|| obj.get("content"))
            .or_else(|| obj.get("step"))
            .or_else(|| obj.get("text"))
            .or_else(|| obj.get("label"))
            .or_else(|| obj.get("description"))
            .or_else(|| obj.get("activeForm"))
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let Some(title) = title else {
            continue;
        };
        let status = if let Some(s) = obj.get("status").and_then(|v| v.as_str()) {
            PlanStepStatus::parse_flex(s)
        } else if obj.get("completed").and_then(|v| v.as_bool()) == Some(true)
            || obj.get("done").and_then(|v| v.as_bool()) == Some(true)
        {
            PlanStepStatus::Completed
        } else {
            PlanStepStatus::Pending
        };
        let priority = obj
            .get("priority")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        steps.push(PlanStep {
            title,
            status,
            priority,
        });
    }
    steps
}

/// Extracts structured plan steps when an agent updates its checklist via a tool call
/// (`update_steps`, `update_plan`, `TodoWrite`, `todo_write`, `plan`).
pub(crate) fn parse_plan_steps_from_tool_call(name: &str, args: &Value) -> Option<Vec<PlanStep>> {
    let lower = name.trim().to_ascii_lowercase();
    let is_plan_tool = matches!(
        lower.as_str(),
        "update_steps"
            | "update_plan"
            | "todowrite"
            | "todo_write"
            | "write_todos"
            | "set_plan"
            | "plan"
            | "todo"
    ) || lower.ends_with(":update_steps")
        || lower.ends_with(":update_plan")
        || lower.ends_with(":todowrite");
    if !is_plan_tool {
        return None;
    }
    let arr = args
        .get("steps")
        .or_else(|| args.get("todos"))
        .or_else(|| args.get("plan"))
        .or_else(|| args.get("entries"))
        .or_else(|| args.get("items"))
        .and_then(|v| v.as_array())?;
    let steps = parse_plan_steps_array(arr);
    (!steps.is_empty()).then_some(steps)
}

pub(crate) fn spawn_adapter_process(
    binary: &str,
    args: &[String],
    req: &AdapterRunRequest,
    stdin_piped: bool,
) -> anyhow::Result<Child> {
    let resolved_binary = crate::discovery::find_binary_in_path(binary)
        .unwrap_or_else(|| std::path::PathBuf::from(binary));
    let mut cmd = Command::new(&resolved_binary);
    cmd.args(args);
    cmd.env("PATH", crate::discovery::resolve_enriched_path());
    if !req.workspace_path.is_empty() {
        cmd.current_dir(&req.workspace_path);
    }
    for (k, v) in &req.extra_env {
        cmd.env(k, v);
    }
    cmd.stdin(if stdin_piped {
        Stdio::piped()
    } else {
        Stdio::null()
    });
    cmd.stdout(Stdio::piped());
    cmd.stderr(Stdio::piped());
    cmd.kill_on_drop(true);

    // On Linux, concurrent `fork()` + `execve()` in multi-threaded processes can transiently
    // fail with `ETXTBSY` (errno 26, `ExecutableFileBusy`) when another thread briefly
    // inherited a writable FD to a newly written script/binary before its child called `execve()`.
    // Retrying with a tiny bounded backoff resolves this race cleanly.
    const ETXTBSY_RETRY_DELAYS_MS: &[u64] = &[5, 10, 20, 40, 80, 120];
    let mut attempt = 0;
    loop {
        match cmd.spawn() {
            Ok(child) => return Ok(child),
            Err(err) if is_text_file_busy(&err) && attempt < ETXTBSY_RETRY_DELAYS_MS.len() => {
                std::thread::sleep(std::time::Duration::from_millis(
                    ETXTBSY_RETRY_DELAYS_MS[attempt],
                ));
                attempt += 1;
            }
            Err(err) => {
                return Err(anyhow::anyhow!(
                    "failed to spawn `{binary}` (resolved: `{}`): {err}",
                    resolved_binary.display()
                ));
            }
        }
    }
}

fn is_text_file_busy(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::ExecutableFileBusy
        || (cfg!(unix) && err.raw_os_error() == Some(26))
}

/// Maximum bytes read for a single line from an adapter child process (4 MiB).
pub(crate) const MAX_ADAPTER_LINE_BYTES: usize = 4 * 1024 * 1024;

pub(crate) async fn read_line_lossy<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
) -> std::io::Result<Option<String>> {
    read_line_lossy_bounded(reader, buf, MAX_ADAPTER_LINE_BYTES).await
}

pub(crate) async fn read_line_lossy_bounded<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    buf.clear();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(None);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let line_part = &avail[..pos];
            if buf.len().saturating_add(line_part.len()) > max_bytes {
                reader.consume(pos + 1);
                buf.clear();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "adapter output line exceeded maximum allowed size of {max_bytes} bytes"
                    ),
                ));
            }
            buf.extend_from_slice(line_part);
            reader.consume(pos + 1);
            break;
        } else {
            let avail_len = avail.len();
            if buf.len().saturating_add(avail_len) > max_bytes {
                reader.consume(avail_len);
                buf.clear();
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    format!(
                        "adapter output line exceeded maximum allowed size of {max_bytes} bytes"
                    ),
                ));
            }
            buf.extend_from_slice(avail);
            reader.consume(avail_len);
        }
    }
    while buf.last().is_some_and(|&b| b == b'\n' || b == b'\r') {
        buf.pop();
    }
    Ok(Some(String::from_utf8_lossy(buf).into_owned()))
}

pub(crate) async fn drain_stderr<R: tokio::io::AsyncRead + Unpin>(stderr: R) -> Vec<String> {
    let mut reader = tokio::io::BufReader::new(stderr);
    let mut buf = Vec::with_capacity(256);
    let mut lines = Vec::new();
    while let Ok(Some(line)) = read_line_lossy(&mut reader, &mut buf).await {
        let trimmed = line.trim();
        if !trimmed.is_empty() {
            if lines.len() >= 64 {
                lines.remove(0);
            }
            lines.push(trimmed.to_string());
        }
    }
    lines
}

pub(crate) fn emit_error_or_rate_limit(
    message: String,
    json_context: Option<&Value>,
    tx: &tokio::sync::mpsc::UnboundedSender<AgentEvent>,
) {
    let ev = make_error_or_rate_limit_event(message, json_context);
    let _ = tx.send(ev);
}

pub(crate) fn make_error_or_rate_limit_event(
    message: String,
    json_context: Option<&Value>,
) -> AgentEvent {
    let is_json_rate_limit = json_context.is_some_and(|v| {
        let status_code = v
            .get("status")
            .or_else(|| v.get("code"))
            .and_then(|c| c.as_i64());
        let err_type = v
            .get("type")
            .or_else(|| v.get("status"))
            .or_else(|| v.get("code"))
            .and_then(|c| c.as_str())
            .map(|s| s.to_ascii_lowercase());
        matches!(status_code, Some(429 | 529))
            || matches!(
                err_type.as_deref(),
                Some(
                    "rate_limit_error"
                        | "rate_limit"
                        | "rate_limit_exceeded"
                        | "overloaded_error"
                        | "resource_exhausted"
                )
            )
    });

    if is_json_rate_limit || is_rate_limit_error_text(&message) {
        let retry_after_secs = match json_context {
            Some(v) => extract_retry_after_from_json(v, &message),
            None => parse_retry_after_secs(&message),
        };
        AgentEvent::RateLimitHit {
            message,
            retry_after_secs,
        }
    } else {
        AgentEvent::Failed(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncReadExt;

    #[cfg(unix)]
    #[tokio::test]
    async fn spawn_adapter_process_resolves_binary_and_sets_enriched_path() {
        let dir = tempfile::tempdir().unwrap();
        let req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: dir.path().display().to_string(),
            prompt: String::new(),
            model: None,
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };
        let args = vec!["-c".to_string(), "printf %s \"$PATH\"".to_string()];
        let mut child = spawn_adapter_process("sh", &args, &req, false).unwrap();
        let mut out = String::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_string(&mut out)
            .await
            .unwrap();
        let status = child.wait().await.unwrap();
        assert!(status.success());

        let expected = crate::discovery::resolve_enriched_path();
        assert_eq!(out, expected.to_string_lossy());
    }

    #[tokio::test]
    async fn read_line_lossy_caps_oversized_lines_without_unbounded_growth() {
        let mut cursor =
            tokio::io::BufReader::new(std::io::Cursor::new(b"hello\r\nworld".to_vec()));
        let mut buf = Vec::new();
        assert_eq!(
            read_line_lossy_bounded(&mut cursor, &mut buf, 16)
                .await
                .unwrap()
                .as_deref(),
            Some("hello")
        );
        assert_eq!(
            read_line_lossy_bounded(&mut cursor, &mut buf, 16)
                .await
                .unwrap()
                .as_deref(),
            Some("world")
        );
        assert_eq!(
            read_line_lossy_bounded(&mut cursor, &mut buf, 16)
                .await
                .unwrap(),
            None
        );

        let oversized = vec![b'x'; MAX_ADAPTER_LINE_BYTES + 64];
        let mut big_reader = tokio::io::BufReader::new(std::io::Cursor::new(oversized));
        let err = read_line_lossy(&mut big_reader, &mut buf)
            .await
            .expect_err("expected oversized line to return InvalidData error");
        assert_eq!(err.kind(), std::io::ErrorKind::InvalidData);
        assert!(buf.len() <= MAX_ADAPTER_LINE_BYTES);
    }

    #[test]
    fn attachment_helpers_encode_dedup_dirs_and_sanitize_refs() {
        let ws = tempfile::tempdir().unwrap();
        let ext1 = tempfile::tempdir().unwrap();
        let ext2 = tempfile::tempdir().unwrap();

        let ws_img = ws.path().join("inside.png");
        let ext_img = ext1.path().join("screen.png");
        let ext_img_2 = ext1.path().join("second.jpg");
        let ext_pdf = ext2.path().join("doc.pdf");
        let ext_svg = ext2.path().join("vec.svg");

        std::fs::write(&ws_img, b"inside-png").unwrap();
        std::fs::write(&ext_img, b"\x89PNG\r\n\x1a\n").unwrap();
        std::fs::write(&ext_img_2, b"too-big-bytes").unwrap();
        std::fs::write(&ext_pdf, b"%PDF-1.4").unwrap();
        std::fs::write(&ext_svg, b"<svg></svg>").unwrap();

        let make_att = |name: &str,
                        kind: xqcode_proto::AttachmentKind,
                        mime: &str,
                        size: u64,
                        path: Option<&Path>| {
            ChatAttachment {
                id: xqcode_proto::new_id(),
                name: name.to_string(),
                kind,
                mime_type: mime.to_string(),
                size_bytes: size,
                sha256: "abc".to_string(),
                local_path: path.map(|p| p.display().to_string()),
                preview_url: None,
            }
        };

        let a_ws = make_att(
            "inside.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            10,
            Some(&ws_img),
        );
        let a_ext_img = make_att(
            "screen\n.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            8,
            Some(&ext_img),
        );
        let a_big = make_att(
            "second.jpg",
            xqcode_proto::AttachmentKind::Image,
            "image/jpeg",
            13,
            Some(&ext_img_2),
        );
        let a_pdf = make_att(
            "doc\r\n.pdf",
            xqcode_proto::AttachmentKind::File,
            "application/pdf",
            8,
            Some(&ext_pdf),
        );
        let a_svg = make_att(
            "vec.svg",
            xqcode_proto::AttachmentKind::Image,
            "image/svg+xml",
            11,
            Some(&ext_svg),
        );
        let a_missing = make_att(
            "gone.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            4,
            Some(ext1.path().join("nope.png").as_path()),
        );

        let encoded = read_image_attachment_base64(&a_ext_img, 100).unwrap();
        assert_eq!(encoded.0, "image/png");
        assert_eq!(
            encoded.1,
            base64::engine::general_purpose::STANDARD.encode(b"\x89PNG\r\n\x1a\n")
        );
        assert!(read_image_attachment_base64(&a_big, 5).is_none());
        assert!(read_image_attachment_base64(&a_pdf, 100).is_none());
        assert!(read_image_attachment_base64(&a_svg, 100).is_none());
        assert!(read_image_attachment_base64(&a_missing, 100).is_none());

        let raster_paths = existing_raster_image_paths(&[
            a_ws.clone(),
            a_ext_img.clone(),
            a_pdf.clone(),
            a_svg.clone(),
            a_missing.clone(),
        ]);
        assert_eq!(raster_paths, vec![ws_img, ext_img]);

        let dirs = unique_attachment_parent_dirs(
            &[a_ws, a_ext_img.clone(), a_big, a_pdf.clone(), a_svg],
            &ws.path().display().to_string(),
        );
        let expected_ext1 = std::fs::canonicalize(ext1.path()).unwrap();
        let expected_ext2 = std::fs::canonicalize(ext2.path()).unwrap();
        assert_eq!(dirs, vec![expected_ext1, expected_ext2]);

        let rendered = prompt_with_attachment_refs("check these", &[a_ext_img.clone(), a_pdf]);
        assert!(rendered.starts_with("check these\n\n[ATTACHMENTS]\n"));
        assert!(rendered.contains("- screen.png (image/png, 8 bytes):"));
        assert!(rendered.contains("- doc.pdf (application/pdf, 8 bytes):"));
        assert!(!rendered.contains("screen\n.png"));
        assert!(!rendered.contains("doc\r\n.pdf"));

        // Idempotent when `[ATTACHMENTS]` is already present.
        assert_eq!(
            prompt_with_attachment_refs(&rendered, &[a_ext_img]),
            rendered
        );
        assert_eq!(prompt_with_attachment_refs("plain", &[]), "plain");
    }

    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn spawn_adapter_process_handles_concurrent_script_writes_without_etxtbsy() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let dir_path = dir.path().to_path_buf();
        let mut tasks = Vec::new();

        for idx in 0..16usize {
            let dir_path = dir_path.clone();
            tasks.push(tokio::spawn(async move {
                let script = dir_path.join(format!("fake-worker-{idx}.sh"));
                std::fs::write(&script, format!("#!/bin/sh\necho ok-{idx}\n")).unwrap();
                std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();

                let req = AdapterRunRequest {
                    session_id: xqcode_proto::new_id(),
                    workspace_path: dir_path.display().to_string(),
                    prompt: String::new(),
                    model: None,
                    resume_token: None,
                    attachments: Vec::new(),
                    extra_env: Vec::new(),
                };
                let child = spawn_adapter_process(&script.display().to_string(), &[], &req, false)
                    .expect("spawn_adapter_process must survive concurrent ETXTBSY races");
                let out = child.wait_with_output().await.unwrap();
                assert!(out.status.success());
                assert_eq!(String::from_utf8_lossy(&out.stdout).trim(), format!("ok-{idx}"));
            }));
        }

        for t in tasks {
            t.await.unwrap();
        }
    }
}
