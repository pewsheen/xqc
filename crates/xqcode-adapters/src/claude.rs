use crate::common::{
    MAX_INLINE_ADAPTER_IMAGE_BYTES, drain_stderr, emit_error_or_rate_limit, extract_duration_ms,
    extract_text_content, is_explicit_rate_limit_line, make_error_or_rate_limit_event,
    parse_plan_steps_from_tool_call, parse_retry_after_secs, parse_usage_json,
    prompt_with_attachment_refs, read_image_attachment_base64, read_line_lossy,
    spawn_adapter_process, unique_attachment_parent_dirs,
};
use crate::{AdapterRunRequest, AgentAdapter, AgentEvent};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::{HashMap, HashSet};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{AgentKind, AgentState};

#[derive(Debug, Clone)]
pub struct ClaudeAdapter {
    binary: String,
}

impl Default for ClaudeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl ClaudeAdapter {
    pub fn new() -> Self {
        Self {
            binary: "claude".to_string(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn build_args(req: &AdapterRunRequest) -> Vec<String> {
        let has_inline_images = !collect_inline_images(&req.attachments).is_empty();
        Self::build_args_with_images(req, has_inline_images)
    }

    fn build_args_with_images(req: &AdapterRunRequest, has_inline_images: bool) -> Vec<String> {
        let mut args = if has_inline_images {
            vec![
                "-p".to_string(),
                "--input-format".to_string(),
                "stream-json".to_string(),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
                "--permission-mode".to_string(),
                "acceptEdits".to_string(),
            ]
        } else {
            vec![
                "-p".to_string(),
                prompt_with_attachment_refs(&req.prompt, &req.attachments),
                "--output-format".to_string(),
                "stream-json".to_string(),
                "--verbose".to_string(),
                "--permission-mode".to_string(),
                "acceptEdits".to_string(),
            ]
        };
        if let Some(model) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }
        if let Some(resume) = req.resume_token.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--resume".to_string());
            args.push(resume.to_string());
        }
        for dir in unique_attachment_parent_dirs(&req.attachments, &req.workspace_path) {
            args.push("--add-dir".to_string());
            args.push(dir.to_string_lossy().into_owned());
        }
        args
    }
}

fn collect_inline_images(attachments: &[xqcode_proto::ChatAttachment]) -> Vec<(String, String)> {
    attachments
        .iter()
        .filter_map(|att| read_image_attachment_base64(att, MAX_INLINE_ADAPTER_IMAGE_BYTES))
        .collect()
}

fn build_claude_stream_user_message(
    prompt: &str,
    attachments: &[xqcode_proto::ChatAttachment],
    inline_images: &[(String, String)],
) -> anyhow::Result<String> {
    let mut content = Vec::with_capacity(inline_images.len() + 1);
    for (media_type, data_b64) in inline_images {
        content.push(json!({
            "type": "image",
            "source": {
                "type": "base64",
                "media_type": media_type,
                "data": data_b64,
            }
        }));
    }
    content.push(json!({
        "type": "text",
        "text": prompt_with_attachment_refs(prompt, attachments),
    }));
    let payload = json!({
        "type": "user",
        "message": {
            "role": "user",
            "content": content,
        }
    });
    let mut line = serde_json::to_string(&payload)?;
    line.push('\n');
    Ok(line)
}

#[async_trait]
impl AgentAdapter for ClaudeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Claude
    }

    fn binary_name(&self) -> &'static str {
        "claude"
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
        let inline_images = collect_inline_images(&req.attachments);
        let stdin_payload = if inline_images.is_empty() {
            None
        } else {
            Some(build_claude_stream_user_message(
                &req.prompt,
                &req.attachments,
                &inline_images,
            )?)
        };
        let args = Self::build_args_with_images(&req, stdin_payload.is_some());
        let mut child = spawn_adapter_process(&self.binary, &args, &req, stdin_payload.is_some())?;

        let _ = tx.send(AgentEvent::StateChanged(AgentState::Working {
            progress: None,
            message: Some("Running Claude Code turn".to_string()),
        }));

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("claude stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("claude stderr pipe unavailable"))?;

        let stderr_handle = tokio::spawn(drain_stderr(stderr));
        let stdin_handle = if let Some(payload) = stdin_payload {
            let mut stdin = child
                .stdin
                .take()
                .ok_or_else(|| anyhow::anyhow!("claude stdin pipe unavailable"))?;
            Some(tokio::spawn(async move {
                stdin
                    .write_all(payload.as_bytes())
                    .await
                    .map_err(|e| anyhow::anyhow!("failed writing prompt to claude stdin: {e}"))?;
                stdin
                    .flush()
                    .await
                    .map_err(|e| anyhow::anyhow!("failed flushing claude stdin: {e}"))?;
                drop(stdin);
                Ok::<(), anyhow::Error>(())
            }))
        } else {
            None
        };
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        let mut seen_tokens = HashSet::new();
        let mut stream_state = ClaudeStreamState::default();
        let mut saw_terminal = false;

        let mut receiver_closed = false;

        'read_loop: while let Some(line) = read_line_lossy(&mut reader, &mut buf).await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let events = parse_claude_ndjson_line_with_state(trimmed, Some(&mut stream_state));
            if events.is_empty() && is_explicit_rate_limit_line(trimmed) {
                saw_terminal = true;
                if tx
                    .send(AgentEvent::RateLimitHit {
                        message: trimmed.to_string(),
                        retry_after_secs: parse_retry_after_secs(trimmed),
                    })
                    .is_err()
                {
                    receiver_closed = true;
                    break 'read_loop;
                }
                continue;
            }
            for ev in events {
                match &ev {
                    AgentEvent::SessionToken(tok) => {
                        if !seen_tokens.insert(tok.clone()) {
                            continue;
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
            if let Some(handle) = stdin_handle {
                handle.abort();
            }
            let _ = child.kill().await;
            let _ = child.wait().await;
            return Ok(());
        }

        let stdin_result = match stdin_handle {
            Some(handle) => match handle.await {
                Ok(res) => res,
                Err(err) => Err(anyhow::anyhow!("claude stdin writer task panicked: {err}")),
            },
            None => Ok(()),
        };
        let status = child.wait().await?;
        let stderr_lines = stderr_handle.await.unwrap_or_default();

        if !saw_terminal {
            if status.success() {
                stdin_result?;
                let _ = tx.send(AgentEvent::Completed { summary: None });
            } else {
                let detail = if stderr_lines.is_empty() {
                    format!("claude exited with status {status}")
                } else {
                    stderr_lines.join(" | ")
                };
                emit_error_or_rate_limit(detail, None, &tx);
            }
        }

        Ok(())
    }
}

#[derive(Default)]
struct ClaudeStreamState {
    streamed_text_delta: bool,
    streamed_thinking_delta: bool,
    tool_use_names: HashMap<String, String>,
}

/// Pure NDJSON parser for `claude -p ... --output-format stream-json --verbose`.
pub fn parse_claude_ndjson_line(line: &str) -> Vec<AgentEvent> {
    parse_claude_ndjson_line_with_state(line, None)
}

fn parse_claude_ndjson_line_with_state(
    line: &str,
    mut state: Option<&mut ClaudeStreamState>,
) -> Vec<AgentEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
        if is_explicit_rate_limit_line(trimmed) {
            return vec![AgentEvent::RateLimitHit {
                message: trimmed.to_string(),
                retry_after_secs: parse_retry_after_secs(trimmed),
            }];
        }
        return Vec::new();
    };

    let mut events = Vec::new();
    let msg_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match msg_type {
        "system" => {
            if let Some(sid) = val
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(sid.to_string()));
            }
            if let Some(err_val) = val.get("error") {
                let msg = extract_claude_error_message(err_val, &val);
                events.push(make_error_or_rate_limit_event(msg, Some(err_val)));
            }
        }
        "assistant" => {
            if let Some(err_val) = val
                .get("error")
                .or_else(|| val.get("message").and_then(|m| m.get("error")))
            {
                let msg = extract_claude_error_message(err_val, &val);
                let ctx = if err_val.is_object() { err_val } else { &val };
                events.push(make_error_or_rate_limit_event(msg, Some(ctx)));
            }

            let skip_text = state.as_deref().is_some_and(|st| st.streamed_text_delta);
            let skip_thinking = state
                .as_deref()
                .is_some_and(|st| st.streamed_thinking_delta);
            let mut saw_text = false;
            let mut saw_thinking = false;

            let content_arr = val
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| val.get("content"))
                .and_then(|c| c.as_array());

            if let Some(blocks) = content_arr {
                for block in blocks {
                    let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match btype {
                        "text" => {
                            saw_text = true;
                            if skip_text {
                                continue;
                            }
                        }
                        "thinking" => {
                            saw_thinking = true;
                            if skip_thinking {
                                continue;
                            }
                        }
                        _ => {}
                    }
                    parse_claude_content_block(
                        block,
                        state.as_deref_mut().map(|st| &mut st.tool_use_names),
                        &mut events,
                    );
                }
            }

            if let Some(st) = state.as_deref_mut() {
                if saw_text {
                    st.streamed_text_delta = false;
                }
                if saw_thinking {
                    st.streamed_thinking_delta = false;
                }
            }
        }
        "user" => {
            if let Some(st) = state.as_deref_mut() {
                st.streamed_text_delta = false;
                st.streamed_thinking_delta = false;
            }
            let content_arr = val
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| val.get("content"))
                .and_then(|c| c.as_array());

            if let Some(blocks) = content_arr {
                for block in blocks {
                    parse_claude_content_block(
                        block,
                        state.as_deref_mut().map(|st| &mut st.tool_use_names),
                        &mut events,
                    );
                }
            }
        }
        "stream_event" => {
            if let Some(inner) = val.get("event") {
                parse_claude_stream_event(inner, state, &mut events);
            }
        }
        "result" => {
            if let Some(sid) = val
                .get("session_id")
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(sid.to_string()));
            }

            let cost_override = val
                .get("total_cost_usd")
                .or_else(|| val.get("cost_usd"))
                .and_then(|v| v.as_f64());

            let context_limit = extract_model_context_window(&val);

            if let Some(usage) = val.get("usage") {
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage,
                    cost_override,
                    context_limit,
                    true,
                )));
            } else if let Some(cost) = cost_override {
                events.push(AgentEvent::Usage(xqcode_proto::UsageTelemetry {
                    estimated_cost_usd: cost,
                    context_limit: context_limit.unwrap_or(0),
                    ..Default::default()
                }));
            }

            let is_error = val
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || val
                    .get("subtype")
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| s.starts_with("error"));

            if is_error {
                let err_msg = extract_claude_result_error(&val);
                let err_ctx = val.get("error").unwrap_or(&val);
                events.push(make_error_or_rate_limit_event(err_msg, Some(err_ctx)));
            } else {
                let summary = val
                    .get("result")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                events.push(AgentEvent::Completed { summary });
            }
        }
        "error" => {
            let err_obj = val.get("error").unwrap_or(&val);
            let msg = extract_claude_error_message(err_obj, &val);
            events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
        }
        _ => {
            if let Some(err_val) = val.get("error") {
                let msg = extract_claude_error_message(err_val, &val);
                events.push(make_error_or_rate_limit_event(msg, Some(err_val)));
            }
        }
    }

    events
}

fn parse_claude_content_block(
    block: &Value,
    tool_use_names: Option<&mut HashMap<String, String>>,
    events: &mut Vec<AgentEvent>,
) {
    let block_type = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match block_type {
        "text" => {
            if let Some(text) = block.get("text").and_then(|v| v.as_str())
                && !text.is_empty()
            {
                events.push(AgentEvent::TextDelta(text.to_string()));
            }
        }
        "thinking" => {
            if let Some(thinking) = block
                .get("thinking")
                .or_else(|| block.get("text"))
                .and_then(|v| v.as_str())
                && !thinking.is_empty()
            {
                events.push(AgentEvent::ThoughtDelta(thinking.to_string()));
            }
        }
        "tool_use" => {
            let name = block
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            if let (Some(map), Some(id)) = (
                tool_use_names,
                block
                    .get("id")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty()),
            ) {
                map.insert(id.to_string(), name.clone());
            }
            let args = block
                .get("input")
                .or_else(|| block.get("args"))
                .or_else(|| block.get("arguments"))
                .cloned()
                .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
            if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                events.push(AgentEvent::PlanUpdated { steps });
            }
            events.push(AgentEvent::ToolCall { name, args });
        }
        "tool_result" => {
            let tool_use_id = block.get("tool_use_id").and_then(|v| v.as_str());
            let name = block
                .get("name")
                .or_else(|| block.get("tool_name"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .or_else(|| {
                    tool_use_id.and_then(|id| tool_use_names.and_then(|map| map.get(id).cloned()))
                })
                .or_else(|| tool_use_id.map(ToString::to_string))
                .unwrap_or_else(|| "tool".to_string());
            let output = block
                .get("content")
                .map(extract_text_content)
                .unwrap_or_default();
            let is_error = block
                .get("is_error")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            events.push(AgentEvent::ToolResult {
                name,
                output,
                is_error,
                duration_ms: extract_duration_ms(block),
            });
        }
        _ => {}
    }
}

fn parse_claude_stream_event(
    event: &Value,
    state: Option<&mut ClaudeStreamState>,
    events: &mut Vec<AgentEvent>,
) {
    let ev_type = event.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match ev_type {
        "message_start" => {
            if let Some(st) = state {
                st.streamed_text_delta = false;
                st.streamed_thinking_delta = false;
            }
        }
        "content_block_delta" => {
            if let Some(delta) = event.get("delta") {
                let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                match dtype {
                    "text_delta" => {
                        if let Some(t) = delta.get("text").and_then(|v| v.as_str())
                            && !t.is_empty()
                        {
                            if let Some(st) = state {
                                st.streamed_text_delta = true;
                            }
                            events.push(AgentEvent::TextDelta(t.to_string()));
                        }
                    }
                    "thinking_delta" => {
                        if let Some(t) = delta
                            .get("thinking")
                            .or_else(|| delta.get("text"))
                            .and_then(|v| v.as_str())
                            && !t.is_empty()
                        {
                            if let Some(st) = state {
                                st.streamed_thinking_delta = true;
                            }
                            events.push(AgentEvent::ThoughtDelta(t.to_string()));
                        }
                    }
                    _ => {}
                }
            }
        }
        "error" => {
            let err_obj = event.get("error").unwrap_or(event);
            let msg = extract_claude_error_message(err_obj, event);
            events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
        }
        _ => {}
    }
}

fn extract_model_context_window(result_val: &Value) -> Option<u64> {
    let model_usage = result_val.get("modelUsage")?.as_object()?;
    model_usage
        .values()
        .filter_map(|v| v.get("contextWindow").and_then(|w| w.as_u64()))
        .max()
}

fn extract_claude_error_message(err_val: &Value, root: &Value) -> String {
    if let Some(s) = err_val.as_str()
        && !s.trim().is_empty()
    {
        if let Some(detail) = root
            .get("message")
            .and_then(|m| m.get("content"))
            .map(extract_text_content)
            .filter(|c| !c.trim().is_empty())
        {
            return format!("{s}: {detail}");
        }
        return s.to_string();
    }

    if let Some(msg) = err_val.get("message").and_then(|v| v.as_str()) {
        if let Some(etype) = err_val.get("type").and_then(|v| v.as_str()) {
            if let Some(status) = err_val.get("status").and_then(|v| v.as_i64()) {
                return format!("HTTP {status} ({etype}): {msg}");
            }
            return format!("{etype}: {msg}");
        }
        return msg.to_string();
    }

    if let Some(msg) = root.get("message").and_then(|v| v.as_str()) {
        return msg.to_string();
    }

    err_val.to_string()
}

fn extract_claude_result_error(val: &Value) -> String {
    if let Some(res) = val
        .get("result")
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        return res.to_string();
    }
    if let Some(errors) = val.get("errors").and_then(|v| v.as_array()) {
        let joined: Vec<String> = errors
            .iter()
            .filter_map(|e| e.as_str().map(ToString::to_string))
            .collect();
        if !joined.is_empty() {
            return joined.join("; ");
        }
    }
    if let Some(err) = val.get("error") {
        return extract_claude_error_message(err, val);
    }
    val.get("subtype")
        .and_then(|v| v.as_str())
        .unwrap_or("claude execution failed")
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_assistant_thinking_tool_use_and_text_blocks() {
        let line = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting Cargo.toml first."},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"Cargo.toml"}},{"type":"text","text":"I checked Cargo.toml."}]}}"#;
        let events = parse_claude_ndjson_line(line);
        assert_eq!(
            events,
            vec![
                AgentEvent::ThoughtDelta("Inspecting Cargo.toml first.".into()),
                AgentEvent::ToolCall {
                    name: "Read".into(),
                    args: serde_json::json!({"file_path": "Cargo.toml"}),
                },
                AgentEvent::TextDelta("I checked Cargo.toml.".into()),
            ]
        );
    }

    #[test]
    fn parses_user_tool_result_blocks() {
        let line = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":[{"type":"text","text":"[workspace]"}],"is_error":false}]}}"#;
        let events = parse_claude_ndjson_line(line);
        assert_eq!(
            events,
            vec![AgentEvent::ToolResult {
                name: "toolu_1".into(),
                output: "[workspace]".into(),
                is_error: false,
                duration_ms: None,
            }]
        );
    }

    #[test]
    fn parses_result_usage_cost_session_id_and_summary() {
        let line = r#"{"type":"result","subtype":"success","is_error":false,"result":"All tests pass.","session_id":"sess_abc123","total_cost_usd":0.0425,"usage":{"input_tokens":100,"cache_creation_input_tokens":200,"cache_read_input_tokens":300,"output_tokens":50},"modelUsage":{"claude-sonnet-4":{"contextWindow":200000}}}"#;
        let events = parse_claude_ndjson_line(line);
        assert_eq!(events.len(), 3);
        assert_eq!(events[0], AgentEvent::SessionToken("sess_abc123".into()));
        match &events[1] {
            AgentEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 600);
                assert_eq!(u.output_tokens, 50);
                assert_eq!(u.context_used, 650);
                assert_eq!(u.context_limit, 200_000);
                assert!((u.estimated_cost_usd - 0.0425).abs() < 1e-9);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert_eq!(
            events[2],
            AgentEvent::Completed {
                summary: Some("All tests pass.".into())
            }
        );
    }

    #[test]
    fn parses_429_and_529_rate_limit_overloaded_errors() {
        let line_429 = r#"{"type":"error","error":{"type":"rate_limit_error","status":429,"message":"Too many requests; Retry-After: 12"}}"#;
        let events_429 = parse_claude_ndjson_line(line_429);
        assert_eq!(
            events_429,
            vec![AgentEvent::RateLimitHit {
                message: "HTTP 429 (rate_limit_error): Too many requests; Retry-After: 12".into(),
                retry_after_secs: Some(12.0),
            }]
        );

        let line_529 = r#"{"type":"result","is_error":true,"subtype":"error_during_execution","result":"API error 529: Overloaded, please try again in 8 seconds"}"#;
        let events_529 = parse_claude_ndjson_line(line_529);
        assert_eq!(
            events_529,
            vec![AgentEvent::RateLimitHit {
                message: "API error 529: Overloaded, please try again in 8 seconds".into(),
                retry_after_secs: Some(8.0),
            }]
        );

        let line_assistant_rl = r#"{"type":"assistant","error":"rate_limit","message":{"role":"assistant","content":[{"type":"text","text":"HTTP 429 limit reached"}]}}"#;
        let events_rl = parse_claude_ndjson_line(line_assistant_rl);
        assert!(matches!(
            events_rl.first(),
            Some(AgentEvent::RateLimitHit { .. })
        ));
    }

    #[test]
    fn build_args_includes_model_and_resume_when_present() {
        let req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/tmp".into(),
            prompt: "fix bug".into(),
            model: Some("claude-opus-4".into()),
            resume_token: Some("sess_99".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            ClaudeAdapter::build_args(&req),
            vec![
                "-p",
                "fix bug",
                "--output-format",
                "stream-json",
                "--verbose",
                "--permission-mode",
                "acceptEdits",
                "--model",
                "claude-opus-4",
                "--resume",
                "sess_99",
            ]
        );
    }

    #[test]
    fn deduplicates_assistant_text_and_thinking_after_stream_event_deltas() {
        let mut state = ClaudeStreamState::default();

        let think_delta = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"thinking_delta","thinking":"Inspecting..."}}}"#;
        let text_d1 = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Hello "}}}"#;
        let text_d2 = r#"{"type":"stream_event","event":{"type":"content_block_delta","delta":{"type":"text_delta","text":"Claude"}}}"#;
        let assistant_full = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"Inspecting..."},{"type":"text","text":"Hello Claude"},{"type":"tool_use","id":"toolu_1","name":"Read","input":{"file_path":"Cargo.toml"}}]}}"#;

        assert_eq!(
            parse_claude_ndjson_line_with_state(think_delta, Some(&mut state)),
            vec![AgentEvent::ThoughtDelta("Inspecting...".into())]
        );
        assert_eq!(
            parse_claude_ndjson_line_with_state(text_d1, Some(&mut state)),
            vec![AgentEvent::TextDelta("Hello ".into())]
        );
        assert_eq!(
            parse_claude_ndjson_line_with_state(text_d2, Some(&mut state)),
            vec![AgentEvent::TextDelta("Claude".into())]
        );
        // Full assistant frame must skip already-streamed text & thinking, while still emitting tool_use.
        assert_eq!(
            parse_claude_ndjson_line_with_state(assistant_full, Some(&mut state)),
            vec![AgentEvent::ToolCall {
                name: "Read".into(),
                args: serde_json::json!({"file_path": "Cargo.toml"}),
            }]
        );

        // Next assistant frame without prior stream_event deltas still emits text normally.
        let user_tr = r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#;
        let _ = parse_claude_ndjson_line_with_state(user_tr, Some(&mut state));
        let assistant_next = r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Follow-up answer."}]}}"#;
        assert_eq!(
            parse_claude_ndjson_line_with_state(assistant_next, Some(&mut state)),
            vec![AgentEvent::TextDelta("Follow-up answer.".into())]
        );
    }
}
