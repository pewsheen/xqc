use crate::common::{
    drain_stderr, emit_error_or_rate_limit, extract_retry_after_from_json, extract_text_content,
    is_explicit_rate_limit_line, is_rate_limit_error_text, make_error_or_rate_limit_event,
    parse_retry_after_secs, parse_usage_json, read_line_lossy, spawn_adapter_process,
};
use crate::{AdapterRunRequest, AgentAdapter, AgentEvent};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashSet;
use tokio::io::BufReader;
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{AgentKind, AgentState};

#[derive(Debug, Clone)]
pub struct AgyAdapter {
    binary: String,
}

impl Default for AgyAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl AgyAdapter {
    pub fn new() -> Self {
        Self {
            binary: "agy".to_string(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn build_args(req: &AdapterRunRequest) -> Vec<String> {
        let mut args = vec!["-p".to_string(), req.prompt.clone()];
        if let Some(model) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }
        args
    }
}

#[async_trait]
impl AgentAdapter for AgyAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Agy
    }

    fn binary_name(&self) -> &'static str {
        "agy"
    }

    fn interactive_command(&self, _workspace: &str, model: Option<&str>) -> Vec<String> {
        let mut cmd = vec![self.binary_name().to_string()];
        if let Some(m) = model.filter(|s| !s.trim().is_empty()) {
            cmd.push("--model".to_string());
            cmd.push(m.to_string());
        }
        cmd
    }

    async fn run_turn(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
    ) -> anyhow::Result<()> {
        let args = Self::build_args(&req);
        let mut child = spawn_adapter_process(&self.binary, &args, &req, false)?;

        let _ = tx.send(AgentEvent::StateChanged(AgentState::Working {
            progress: None,
            message: Some("Running Antigravity (agy) turn".to_string()),
        }));

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("agy stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("agy stderr pipe unavailable"))?;

        let stderr_handle = tokio::spawn(drain_stderr(stderr));
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        let mut seen_tokens = HashSet::new();
        let mut saw_terminal = false;
        let mut saw_plain_text = false;

        let mut receiver_closed = false;

        'read_loop: while let Some(line) = read_line_lossy(&mut reader, &mut buf).await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                if saw_plain_text && tx.send(AgentEvent::TextDelta("\n".to_string())).is_err() {
                    receiver_closed = true;
                    break 'read_loop;
                }
                continue;
            }

            let is_json_line =
                trimmed.starts_with('{') && serde_json::from_str::<Value>(trimmed).is_ok();
            let events = parse_agy_output_line(&line);
            for mut ev in events {
                match &mut ev {
                    AgentEvent::SessionToken(tok) => {
                        if !seen_tokens.insert(tok.clone()) {
                            continue;
                        }
                    }
                    AgentEvent::TextDelta(text) if !is_json_line => {
                        saw_plain_text = true;
                        if !text.ends_with('\n') {
                            text.push('\n');
                        }
                    }
                    AgentEvent::Completed { .. }
                    | AgentEvent::Failed(_)
                    | AgentEvent::RateLimitHit { .. } => {
                        saw_terminal = true;
                    }
                    _ => {}
                }
                if tx.send(ev).is_err() {
                    receiver_closed = true;
                    break 'read_loop;
                }
            }
        }

        if receiver_closed {
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(());
        }

        let status = child.wait().await?;
        let stderr_lines = stderr_handle.await.unwrap_or_default();

        if !saw_terminal {
            if status.success() {
                let _ = tx.send(AgentEvent::Completed { summary: None });
            } else {
                let detail = if stderr_lines.is_empty() {
                    format!("agy exited with status {status}")
                } else {
                    stderr_lines.join(" | ")
                };
                emit_error_or_rate_limit(detail, None, &tx);
            }
        }

        Ok(())
    }
}

/// Pure output-line parser for `agy -p ...`, supporting JSON event lines, plain-text streaming,
/// and `RESOURCE_EXHAUSTED` / HTTP 429 detection.
pub fn parse_agy_output_line(line: &str) -> Vec<AgentEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        return parse_agy_json_event(&val);
    }

    if is_explicit_rate_limit_line(trimmed) {
        return vec![AgentEvent::RateLimitHit {
            message: trimmed.to_string(),
            retry_after_secs: parse_retry_after_secs(trimmed),
        }];
    }

    vec![AgentEvent::TextDelta(line.to_string())]
}

fn parse_agy_json_event(val: &Value) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let ev_type = val
        .get("type")
        .or_else(|| val.get("event"))
        .or_else(|| val.get("kind"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match ev_type {
        "session" | "init" | "system" => {
            if let Some(sid) = val
                .get("session_id")
                .or_else(|| val.get("sessionId"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(sid.to_string()));
            }
        }
        "text" | "text_delta" | "assistant_delta" | "output_text" | "message" => {
            let text = val
                .get("delta")
                .or_else(|| val.get("text"))
                .or_else(|| val.get("content"))
                .or_else(|| val.get("message"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::TextDelta(text));
            }
        }
        "thought" | "thinking" | "thought_delta" | "reasoning" => {
            let text = val
                .get("delta")
                .or_else(|| val.get("thinking"))
                .or_else(|| val.get("text"))
                .or_else(|| val.get("content"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::ThoughtDelta(text));
            }
        }
        "tool_call" | "tool_use" => {
            let name = val
                .get("name")
                .or_else(|| val.get("tool"))
                .or_else(|| val.get("toolName"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let args = val
                .get("args")
                .or_else(|| val.get("arguments"))
                .or_else(|| val.get("input"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            events.push(AgentEvent::ToolCall { name, args });
        }
        "tool_result" => {
            let name = val
                .get("name")
                .or_else(|| val.get("tool"))
                .or_else(|| val.get("toolName"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let output = val
                .get("output")
                .or_else(|| val.get("result"))
                .or_else(|| val.get("content"))
                .map(extract_text_content)
                .unwrap_or_default();
            let is_error = val
                .get("is_error")
                .or_else(|| val.get("isError"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            events.push(AgentEvent::ToolResult {
                name,
                output,
                is_error,
            });
        }
        "usage" | "telemetry" => {
            let usage_val = val.get("usage").unwrap_or(val);
            events.push(AgentEvent::Usage(parse_usage_json(
                usage_val, None, None, false,
            )));
        }
        "result" | "done" | "completed" => {
            if let Some(usage) = val.get("usage") {
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, None, None, false,
                )));
            }
            if val
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || val.get("error").is_some()
            {
                events.push(parse_agy_error(val));
            } else {
                let summary = val
                    .get("summary")
                    .or_else(|| val.get("result"))
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                events.push(AgentEvent::Completed { summary });
            }
        }
        "error" => {
            events.push(parse_agy_error(val));
        }
        _ => {
            if val.get("error").is_some()
                || val
                    .get("status")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("RESOURCE_EXHAUSTED"))
                || val.get("code").and_then(|c| c.as_i64()) == Some(429)
            {
                events.push(parse_agy_error(val));
            } else if let Some(text) = val
                .get("delta")
                .or_else(|| val.get("text"))
                .and_then(|v| v.as_str())
                && !text.is_empty()
            {
                events.push(AgentEvent::TextDelta(text.to_string()));
            } else if let Some(thought) = val
                .get("thinking")
                .or_else(|| val.get("thought"))
                .and_then(|v| v.as_str())
                && !thought.is_empty()
            {
                events.push(AgentEvent::ThoughtDelta(thought.to_string()));
            } else if let Some(usage) = val.get("usage") {
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, None, None, false,
                )));
            }
        }
    }

    events
}

fn parse_agy_error(val: &Value) -> AgentEvent {
    let err_obj = val.get("error").unwrap_or(val);
    let message = if let Some(s) = err_obj.as_str() {
        s.to_string()
    } else {
        let base_msg = err_obj
            .get("message")
            .or_else(|| val.get("message"))
            .and_then(|v| v.as_str())
            .unwrap_or("agy execution failed");
        let status = err_obj
            .get("status")
            .and_then(|v| v.as_str())
            .or_else(|| val.get("status").and_then(|v| v.as_str()));
        let code = err_obj
            .get("code")
            .and_then(|v| v.as_i64())
            .or_else(|| val.get("code").and_then(|v| v.as_i64()));
        match (code, status) {
            (Some(c), Some(s)) => format!("{c} {s}: {base_msg}"),
            (Some(c), None) => format!("HTTP {c}: {base_msg}"),
            (None, Some(s)) => format!("{s}: {base_msg}"),
            (None, None) => base_msg.to_string(),
        }
    };

    // Inspect Google RPC RetryInfo details if present.
    let detail_retry = err_obj
        .get("details")
        .and_then(|d| d.as_array())
        .and_then(|arr| {
            arr.iter()
                .find_map(|item| extract_retry_after_from_json(item, ""))
        });

    let mut ev = make_error_or_rate_limit_event(message.clone(), Some(err_obj));
    if let AgentEvent::RateLimitHit {
        retry_after_secs, ..
    } = &mut ev
    {
        if retry_after_secs.is_none() {
            *retry_after_secs = detail_retry.or_else(|| parse_retry_after_secs(&message));
        }
    } else if detail_retry.is_some() || is_rate_limit_error_text(&message) {
        return AgentEvent::RateLimitHit {
            message,
            retry_after_secs: detail_retry,
        };
    }
    ev
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_json_events_and_plain_text_lines() {
        assert_eq!(
            parse_agy_output_line("Scanning workspace files..."),
            vec![AgentEvent::TextDelta("Scanning workspace files...".into())]
        );

        let thought = r#"{"type":"thought","delta":"Checking tests"}"#;
        assert_eq!(
            parse_agy_output_line(thought),
            vec![AgentEvent::ThoughtDelta("Checking tests".into())]
        );

        let tool_call = r#"{"type":"tool_call","name":"edit_file","args":{"path":"src/lib.rs"}}"#;
        assert_eq!(
            parse_agy_output_line(tool_call),
            vec![AgentEvent::ToolCall {
                name: "edit_file".into(),
                args: json!({"path": "src/lib.rs"}),
            }]
        );

        let done = r#"{"type":"completed","summary":"Updated lib.rs"}"#;
        assert_eq!(
            parse_agy_output_line(done),
            vec![AgentEvent::Completed {
                summary: Some("Updated lib.rs".into()),
            }]
        );
    }

    #[test]
    fn detects_resource_exhausted_and_429_in_json_and_plain_text() {
        let json_rl = r#"{"error":{"code":429,"message":"Quota exceeded for model","status":"RESOURCE_EXHAUSTED","details":[{"@type":"type.googleapis.com/google.rpc.RetryInfo","retryDelay":"18s"}]}}"#;
        assert_eq!(
            parse_agy_output_line(json_rl),
            vec![AgentEvent::RateLimitHit {
                message: "429 RESOURCE_EXHAUSTED: Quota exceeded for model".into(),
                retry_after_secs: Some(18.0),
            }]
        );

        let plain_rl = "Error: RESOURCE_EXHAUSTED (HTTP 429 Too Many Requests). Retry-After: 25";
        assert_eq!(
            parse_agy_output_line(plain_rl),
            vec![AgentEvent::RateLimitHit {
                message: plain_rl.into(),
                retry_after_secs: Some(25.0),
            }]
        );

        // Normal prose mentioning a port or number must not falsely trigger 429.
        let normal = "Server listening on port 4290";
        assert_eq!(
            parse_agy_output_line(normal),
            vec![AgentEvent::TextDelta(normal.into())]
        );
    }

    #[test]
    fn interactive_and_headless_commands_match_agy_cli() {
        let adapter = AgyAdapter::new();
        assert_eq!(adapter.interactive_command("/repo", None), vec!["agy"]);
        assert_eq!(
            adapter.interactive_command("/repo", Some("gemini-2.5-pro")),
            vec!["agy", "--model", "gemini-2.5-pro"]
        );

        let req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/repo".into(),
            prompt: "explain architecture".into(),
            model: None,
            resume_token: None,
            extra_env: vec![],
        };
        assert_eq!(
            AgyAdapter::build_args(&req),
            vec!["-p", "explain architecture"]
        );
    }
}
