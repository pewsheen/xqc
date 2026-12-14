use crate::{AdapterRunRequest, AgentEvent};
use serde_json::Value;
use std::process::Stdio;
use tokio::io::{AsyncBufRead, AsyncBufReadExt};
use tokio::process::{Child, Command};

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

    cmd.spawn().map_err(|err| {
        anyhow::anyhow!(
            "failed to spawn `{binary}` (resolved: `{}`): {err}",
            resolved_binary.display()
        )
    })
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
}
