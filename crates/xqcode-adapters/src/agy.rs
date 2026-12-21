use crate::common::{
    drain_stderr, emit_error_or_rate_limit, extract_duration_ms, extract_retry_after_from_json,
    extract_text_content, is_explicit_rate_limit_line, is_rate_limit_error_text,
    make_error_or_rate_limit_event, parse_plan_steps_from_tool_call, parse_retry_after_secs,
    parse_usage_json, prompt_with_attachment_refs, read_line_lossy, spawn_adapter_process,
    unique_attachment_parent_dirs,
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
        let mut args = vec![
            "-p".to_string(),
            prompt_with_attachment_refs(&req.prompt, &req.attachments),
            "--output-format".to_string(),
            "stream-json".to_string(),
            "--mode".to_string(),
            "auto".to_string(),
            "--dangerously-skip-permissions".to_string(),
        ];
        push_model_args(&mut args, req.model.as_deref());
        if let Some(resume) = req.resume_token.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--conversation".to_string());
            args.push(resume.to_string());
        }
        for dir in unique_attachment_parent_dirs(&req.attachments, &req.workspace_path) {
            args.push("--add-dir".to_string());
            args.push(dir.to_string_lossy().into_owned());
        }
        args
    }
}

fn push_model_args(args: &mut Vec<String>, model: Option<&str>) {
    let Some(raw) = model.map(str::trim).filter(|s| !s.is_empty()) else {
        return;
    };
    if let Some((base, effort)) = raw.split_once("::") {
        let base = base.trim();
        let effort = effort.trim();
        if !base.is_empty() {
            args.push("--model".to_string());
            args.push(base.to_string());
        }
        if !effort.is_empty() {
            args.push("--effort".to_string());
            args.push(effort.to_string());
        }
    } else {
        args.push("--model".to_string());
        args.push(raw.to_string());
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
        push_model_args(&mut cmd, model);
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
        let mut stream_state = AgyStreamState::default();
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
            let events = parse_agy_output_line_with_state(&line, Some(&mut stream_state));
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

#[derive(Default)]
struct AgyStreamState {
    streamed_text_steps: HashSet<i64>,
    streamed_thought_steps: HashSet<i64>,
    emitted_tool_call_steps: HashSet<i64>,
    streamed_text_delta: bool,
    streamed_thought_delta: bool,
}

/// Pure output-line parser for `agy -p ... --output-format stream-json`, supporting real `agy`
/// NDJSON envelopes (`init`, `step_update`, `result`), flat/Anthropic-style JSON event lines,
/// plain-text streaming, and `RESOURCE_EXHAUSTED` / HTTP 429 detection.
pub fn parse_agy_output_line(line: &str) -> Vec<AgentEvent> {
    parse_agy_output_line_with_state(line, None)
}

fn parse_agy_output_line_with_state(
    line: &str,
    state: Option<&mut AgyStreamState>,
) -> Vec<AgentEvent> {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return Vec::new();
    }

    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(trimmed)
    {
        return parse_agy_json_event(&val, state);
    }

    if is_explicit_rate_limit_line(trimmed) {
        return vec![AgentEvent::RateLimitHit {
            message: trimmed.to_string(),
            retry_after_secs: parse_retry_after_secs(trimmed),
        }];
    }

    vec![AgentEvent::TextDelta(line.to_string())]
}

fn extract_agy_session_id(val: &Value) -> Option<String> {
    val.get("conversation_id")
        .or_else(|| val.get("conversationId"))
        .or_else(|| val.get("session_id"))
        .or_else(|| val.get("sessionId"))
        .and_then(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn extract_agy_cost_override(primary: &Value, fallback: &Value) -> Option<f64> {
    primary
        .get("total_cost_usd")
        .or_else(|| primary.get("cost_usd"))
        .or_else(|| primary.get("estimated_cost_usd"))
        .or_else(|| fallback.get("total_cost_usd"))
        .or_else(|| fallback.get("cost_usd"))
        .or_else(|| fallback.get("estimated_cost_usd"))
        .and_then(|v| v.as_f64())
}

fn parse_agy_json_event(val: &Value, mut state: Option<&mut AgyStreamState>) -> Vec<AgentEvent> {
    let mut events = Vec::new();
    let ev_type = val
        .get("type")
        .and_then(|v| v.as_str())
        .or_else(|| val.get("event").and_then(|v| v.as_str()))
        .or_else(|| val.get("kind").and_then(|v| v.as_str()))
        .unwrap_or("");

    match ev_type {
        "session" | "init" | "system" => {
            let inner = val.get("init").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(sid) = extract_agy_session_id(inner).or_else(|| extract_agy_session_id(val))
            {
                events.push(AgentEvent::SessionToken(sid));
            }
            if inner
                .get("error")
                .or_else(|| val.get("error"))
                .is_some_and(|v| !v.is_null())
            {
                let err_root = if inner.get("error").is_some_and(|v| !v.is_null()) {
                    inner
                } else {
                    val
                };
                events.push(parse_agy_error(err_root));
            }
        }
        "step_update" => {
            let step = val
                .get("step_update")
                .filter(|v| v.is_object())
                .unwrap_or(val);
            if let Some(sid) = extract_agy_session_id(step).or_else(|| extract_agy_session_id(val))
            {
                events.push(AgentEvent::SessionToken(sid));
            }

            let step_index = step
                .get("step_index")
                .or_else(|| step.get("stepIndex"))
                .and_then(|v| v.as_i64());
            let step_type = step
                .get("step_type")
                .or_else(|| step.get("stepType"))
                .or_else(|| step.get("type"))
                .and_then(|v| v.as_str())
                .unwrap_or("");
            let step_state = step
                .get("state")
                .or_else(|| step.get("status"))
                .and_then(|v| v.as_str())
                .unwrap_or("");

            let is_user_step = step_type.eq_ignore_ascii_case("user_input")
                || step_type.eq_ignore_ascii_case("user");
            let is_tool_step = step_type.eq_ignore_ascii_case("tool")
                || step_type.eq_ignore_ascii_case("tool_call")
                || step_type.eq_ignore_ascii_case("tool_use")
                || step_type.eq_ignore_ascii_case("tool_result")
                || step.get("tool_name").is_some()
                || step.get("toolName").is_some();
            let is_thinking_step = step_type.eq_ignore_ascii_case("thinking")
                || step_type.eq_ignore_ascii_case("thought")
                || step_type.eq_ignore_ascii_case("reasoning");

            if is_tool_step {
                let tool_info = step.get("tool_info").filter(|v| v.is_object());
                let name = step
                    .get("tool_name")
                    .or_else(|| step.get("toolName"))
                    .or_else(|| tool_info.and_then(|ti| ti.get("name")))
                    .or_else(|| step.get("name"))
                    .or_else(|| step.get("tool"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("tool")
                    .to_string();
                let args = tool_info
                    .and_then(|ti| {
                        ti.get("parameters")
                            .or_else(|| ti.get("args"))
                            .or_else(|| ti.get("input"))
                    })
                    .or_else(|| step.get("tool_args"))
                    .or_else(|| step.get("tool_input"))
                    .or_else(|| step.get("args"))
                    .or_else(|| step.get("arguments"))
                    .or_else(|| step.get("input"))
                    .cloned()
                    .unwrap_or_else(|| json!({}));
                let is_done = step_state.eq_ignore_ascii_case("DONE")
                    || step_state.eq_ignore_ascii_case("COMPLETED")
                    || step_state.eq_ignore_ascii_case("ERROR")
                    || step_state.eq_ignore_ascii_case("FAILED")
                    || step_state.eq_ignore_ascii_case("CANCELLED");
                let has_result = step
                    .get("tool_output")
                    .or_else(|| step.get("tool_result"))
                    .or_else(|| {
                        tool_info.and_then(|ti| {
                            ti.get("output")
                                .or_else(|| ti.get("result"))
                                .or_else(|| ti.get("error"))
                        })
                    })
                    .or_else(|| step.get("output"))
                    .or_else(|| step.get("result"))
                    .is_some();

                if step_type.eq_ignore_ascii_case("tool_result") || is_done || has_result {
                    // Emit ToolCall first if DONE arrived without a prior ACTIVE step_update for this step.
                    if let (Some(st), Some(idx)) = (state.as_deref_mut(), step_index)
                        && st.emitted_tool_call_steps.insert(idx)
                    {
                        if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                            events.push(AgentEvent::PlanUpdated { steps });
                        }
                        events.push(AgentEvent::ToolCall {
                            name: name.clone(),
                            args: args.clone(),
                        });
                    }
                    let err_val = step
                        .get("error")
                        .or_else(|| tool_info.and_then(|ti| ti.get("error")))
                        .filter(|v| !v.is_null());
                    let is_error = step
                        .get("is_error")
                        .or_else(|| step.get("isError"))
                        .or_else(|| {
                            tool_info
                                .and_then(|ti| ti.get("is_error").or_else(|| ti.get("isError")))
                        })
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false)
                        || step_state.eq_ignore_ascii_case("ERROR")
                        || step_state.eq_ignore_ascii_case("FAILED")
                        || err_val.is_some();
                    let output = if let Some(err) = err_val {
                        extract_text_content(err)
                    } else {
                        tool_info
                            .and_then(|ti| ti.get("output").or_else(|| ti.get("result")))
                            .or_else(|| step.get("tool_output"))
                            .or_else(|| step.get("tool_result"))
                            .or_else(|| step.get("output"))
                            .or_else(|| step.get("result"))
                            .or_else(|| step.get("content"))
                            .map(extract_text_content)
                            .unwrap_or_default()
                    };
                    if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                        events.push(AgentEvent::PlanUpdated { steps });
                    }
                    events.push(AgentEvent::ToolResult {
                        name,
                        output,
                        is_error,
                        duration_ms: extract_duration_ms(step),
                    });
                } else {
                    let should_emit = match (&mut state, step_index) {
                        (Some(st), Some(idx)) => st.emitted_tool_call_steps.insert(idx),
                        _ => true,
                    };
                    if should_emit {
                        if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                            events.push(AgentEvent::PlanUpdated { steps });
                        }
                        events.push(AgentEvent::ToolCall { name, args });
                    }
                }
            } else if !is_user_step {
                if step
                    .get("error")
                    .or_else(|| val.get("error"))
                    .is_some_and(|v| !v.is_null())
                {
                    let err_root = if step.get("error").is_some_and(|v| !v.is_null()) {
                        step
                    } else {
                        val
                    };
                    events.push(parse_agy_error(err_root));
                }

                // Thought / thinking deltas.
                let thought_delta = step
                    .get("thought_delta")
                    .or_else(|| step.get("thinking_delta"))
                    .or_else(|| step.get("reasoning_delta"))
                    .or_else(|| {
                        if is_thinking_step {
                            step.get("text_delta").or_else(|| step.get("delta"))
                        } else {
                            None
                        }
                    })
                    .map(extract_text_content)
                    .filter(|s| !s.is_empty());

                if let Some(thought) = thought_delta {
                    if let Some(st) = state.as_deref_mut() {
                        st.streamed_thought_delta = true;
                        if let Some(idx) = step_index {
                            st.streamed_thought_steps.insert(idx);
                        }
                    }
                    events.push(AgentEvent::ThoughtDelta(thought));
                } else {
                    let full_thought = step
                        .get("thinking")
                        .or_else(|| step.get("thought"))
                        .or_else(|| {
                            if is_thinking_step {
                                step.get("text").or_else(|| step.get("content"))
                            } else {
                                None
                            }
                        })
                        .map(extract_text_content)
                        .filter(|s| !s.is_empty());
                    if let Some(thought) = full_thought {
                        let already_streamed = match (&state, step_index) {
                            (Some(st), Some(idx)) => st.streamed_thought_steps.contains(&idx),
                            (Some(st), None) => st.streamed_thought_delta,
                            _ => false,
                        };
                        if !already_streamed {
                            events.push(AgentEvent::ThoughtDelta(thought));
                        }
                    }
                }

                // Assistant text deltas.
                if !is_thinking_step {
                    let text_delta = step
                        .get("text_delta")
                        .or_else(|| step.get("delta"))
                        .map(extract_text_content)
                        .filter(|s| !s.is_empty());
                    if let Some(text) = text_delta {
                        if let Some(st) = state.as_deref_mut() {
                            st.streamed_text_delta = true;
                            if let Some(idx) = step_index {
                                st.streamed_text_steps.insert(idx);
                            }
                        }
                        events.push(AgentEvent::TextDelta(text));
                    } else if step_type.is_empty()
                        || step_type.eq_ignore_ascii_case("agent_response")
                        || step_type.eq_ignore_ascii_case("assistant")
                        || step_type.eq_ignore_ascii_case("response")
                        || step_type.eq_ignore_ascii_case("text")
                        || step_type.eq_ignore_ascii_case("message")
                    {
                        let full_text = step
                            .get("text")
                            .or_else(|| step.get("response"))
                            .or_else(|| step.get("content"))
                            .map(extract_text_content)
                            .filter(|s| !s.is_empty());
                        if let Some(text) = full_text {
                            let already_streamed = match (&state, step_index) {
                                (Some(st), Some(idx)) => st.streamed_text_steps.contains(&idx),
                                (Some(st), None) => st.streamed_text_delta,
                                _ => false,
                            };
                            if !already_streamed {
                                events.push(AgentEvent::TextDelta(text));
                            }
                        }
                    }
                }
            }

            if let Some(usage) = step.get("usage").filter(|v| v.is_object()) {
                let cost = extract_agy_cost_override(step, val);
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, cost, None, false,
                )));
            }
        }
        "assistant" => {
            if let Some(sid) = extract_agy_session_id(val) {
                events.push(AgentEvent::SessionToken(sid));
            }
            if let Some(err_val) = val
                .get("error")
                .or_else(|| val.get("message").and_then(|m| m.get("error")))
                .filter(|v| !v.is_null())
            {
                let err_root = if err_val.is_object() { err_val } else { val };
                events.push(parse_agy_error(err_root));
            }

            let skip_text = state.as_deref().is_some_and(|st| st.streamed_text_delta);
            let skip_thought = state.as_deref().is_some_and(|st| st.streamed_thought_delta);
            let mut saw_text = false;
            let mut saw_thought = false;

            if let Some(blocks) = val
                .get("message")
                .and_then(|m| m.get("content"))
                .or_else(|| val.get("content"))
                .and_then(|c| c.as_array())
            {
                for block in blocks {
                    let btype = block.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match btype {
                        "text" => {
                            saw_text = true;
                            if !skip_text
                                && let Some(text) = block.get("text").and_then(|v| v.as_str())
                                && !text.is_empty()
                            {
                                events.push(AgentEvent::TextDelta(text.to_string()));
                            }
                        }
                        "thinking" | "thought" => {
                            saw_thought = true;
                            if !skip_thought
                                && let Some(t) = block
                                    .get("thinking")
                                    .or_else(|| block.get("thought"))
                                    .or_else(|| block.get("text"))
                                    .and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                events.push(AgentEvent::ThoughtDelta(t.to_string()));
                            }
                        }
                        "tool_use" | "tool_call" => {
                            let name = block
                                .get("name")
                                .or_else(|| block.get("tool_name"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let args = block
                                .get("input")
                                .or_else(|| block.get("args"))
                                .or_else(|| block.get("arguments"))
                                .cloned()
                                .unwrap_or_else(|| json!({}));
                            if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                                events.push(AgentEvent::PlanUpdated { steps });
                            }
                            events.push(AgentEvent::ToolCall { name, args });
                        }
                        "tool_result" => {
                            let name = block
                                .get("name")
                                .or_else(|| block.get("tool_name"))
                                .or_else(|| block.get("tool_use_id"))
                                .and_then(|v| v.as_str())
                                .unwrap_or("tool")
                                .to_string();
                            let output = block
                                .get("content")
                                .or_else(|| block.get("output"))
                                .map(extract_text_content)
                                .unwrap_or_default();
                            let is_error = block
                                .get("is_error")
                                .or_else(|| block.get("isError"))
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
            } else if let Some(text) = val
                .get("text")
                .or_else(|| val.get("content"))
                .or_else(|| val.get("message"))
                .map(extract_text_content)
                .filter(|s| !s.is_empty())
            {
                saw_text = true;
                if !skip_text {
                    events.push(AgentEvent::TextDelta(text));
                }
            }

            if let Some(st) = state.as_deref_mut() {
                if saw_text {
                    st.streamed_text_delta = false;
                }
                if saw_thought {
                    st.streamed_thought_delta = false;
                }
            }
        }
        "stream_event" | "content_block_delta" => {
            let inner = if ev_type == "stream_event" {
                val.get("event").unwrap_or(val)
            } else {
                val
            };
            let inner_type = inner.get("type").and_then(|v| v.as_str()).unwrap_or("");
            if inner_type == "content_block_delta" || ev_type == "content_block_delta" {
                if let Some(delta) = inner.get("delta") {
                    let dtype = delta.get("type").and_then(|v| v.as_str()).unwrap_or("");
                    match dtype {
                        "text_delta" => {
                            if let Some(t) = delta.get("text").and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                if let Some(st) = state.as_deref_mut() {
                                    st.streamed_text_delta = true;
                                }
                                events.push(AgentEvent::TextDelta(t.to_string()));
                            }
                        }
                        "thinking_delta" | "thought_delta" => {
                            if let Some(t) = delta
                                .get("thinking")
                                .or_else(|| delta.get("thought"))
                                .or_else(|| delta.get("text"))
                                .and_then(|v| v.as_str())
                                && !t.is_empty()
                            {
                                if let Some(st) = state.as_deref_mut() {
                                    st.streamed_thought_delta = true;
                                }
                                events.push(AgentEvent::ThoughtDelta(t.to_string()));
                            }
                        }
                        _ => {}
                    }
                }
            } else if inner_type == "error" {
                events.push(parse_agy_error(inner));
            }
        }
        "text" | "text_delta" | "assistant_delta" | "output_text" | "message" => {
            let is_delta = val.get("text_delta").is_some() || val.get("delta").is_some();
            let text = val
                .get("text_delta")
                .or_else(|| val.get("delta"))
                .or_else(|| val.get("text"))
                .or_else(|| val.get("content"))
                .or_else(|| val.get("message"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                if is_delta && let Some(st) = state {
                    st.streamed_text_delta = true;
                }
                events.push(AgentEvent::TextDelta(text));
            }
        }
        "thought" | "thinking" | "thought_delta" | "thinking_delta" | "reasoning" => {
            let is_delta = val.get("thought_delta").is_some()
                || val.get("thinking_delta").is_some()
                || val.get("delta").is_some();
            let text = val
                .get("thought_delta")
                .or_else(|| val.get("thinking_delta"))
                .or_else(|| val.get("delta"))
                .or_else(|| val.get("thinking"))
                .or_else(|| val.get("thought"))
                .or_else(|| val.get("text"))
                .or_else(|| val.get("content"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                if is_delta && let Some(st) = state {
                    st.streamed_thought_delta = true;
                }
                events.push(AgentEvent::ThoughtDelta(text));
            }
        }
        "tool_call" | "tool_use" => {
            let name = val
                .get("name")
                .or_else(|| val.get("tool_name"))
                .or_else(|| val.get("tool"))
                .or_else(|| val.get("toolName"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let args = val
                .get("args")
                .or_else(|| val.get("tool_args"))
                .or_else(|| val.get("tool_input"))
                .or_else(|| val.get("arguments"))
                .or_else(|| val.get("input"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            events.push(AgentEvent::ToolCall { name, args });
        }
        "tool_result" => {
            let name = val
                .get("name")
                .or_else(|| val.get("tool_name"))
                .or_else(|| val.get("tool"))
                .or_else(|| val.get("toolName"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let output = val
                .get("output")
                .or_else(|| val.get("tool_output"))
                .or_else(|| val.get("tool_result"))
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
                duration_ms: extract_duration_ms(val),
            });
        }
        "usage" | "telemetry" => {
            let usage_val = val.get("usage").unwrap_or(val);
            let cost = extract_agy_cost_override(val, usage_val);
            events.push(AgentEvent::Usage(parse_usage_json(
                usage_val, cost, None, false,
            )));
        }
        "result" | "done" | "completed" => {
            let res = val.get("result").filter(|v| v.is_object()).unwrap_or(val);
            if let Some(sid) = extract_agy_session_id(res).or_else(|| extract_agy_session_id(val)) {
                events.push(AgentEvent::SessionToken(sid));
            }
            let cost = extract_agy_cost_override(res, val);
            if let Some(usage) = res
                .get("usage")
                .or_else(|| val.get("usage"))
                .filter(|v| v.is_object())
            {
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, cost, None, false,
                )));
            } else if let Some(cost_usd) = cost {
                events.push(AgentEvent::Usage(xqcode_proto::UsageTelemetry {
                    estimated_cost_usd: cost_usd,
                    ..Default::default()
                }));
            }

            let is_error = res
                .get("is_error")
                .or_else(|| val.get("is_error"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false)
                || res
                    .get("status")
                    .or_else(|| val.get("status"))
                    .and_then(|v| v.as_str())
                    .is_some_and(|s| {
                        s.eq_ignore_ascii_case("error")
                            || s.eq_ignore_ascii_case("failed")
                            || s.eq_ignore_ascii_case("rate_limited")
                            || s.eq_ignore_ascii_case("resource_exhausted")
                    })
                || res
                    .get("error")
                    .or_else(|| val.get("error"))
                    .is_some_and(|v| !v.is_null());

            if is_error {
                let err_root = if res.get("error").is_some_and(|v| !v.is_null())
                    || res.get("status").is_some()
                    || res.get("is_error").is_some()
                {
                    res
                } else {
                    val
                };
                events.push(parse_agy_error(err_root));
            } else {
                let summary = res
                    .get("summary")
                    .or_else(|| res.get("response"))
                    .or_else(|| res.get("text"))
                    .or_else(|| val.get("summary"))
                    .or_else(|| val.get("result").filter(|v| v.is_string()))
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
            if let Some(sid) = extract_agy_session_id(val) {
                events.push(AgentEvent::SessionToken(sid));
            }
            if val.get("error").is_some_and(|v| !v.is_null())
                || val
                    .get("status")
                    .and_then(|s| s.as_str())
                    .is_some_and(|s| s.eq_ignore_ascii_case("RESOURCE_EXHAUSTED"))
                || val.get("code").and_then(|c| c.as_i64()) == Some(429)
            {
                events.push(parse_agy_error(val));
            } else if let Some(text) = val
                .get("text_delta")
                .or_else(|| val.get("delta"))
                .or_else(|| val.get("text"))
                .and_then(|v| v.as_str())
                && !text.is_empty()
            {
                events.push(AgentEvent::TextDelta(text.to_string()));
            } else if let Some(thought) = val
                .get("thought_delta")
                .or_else(|| val.get("thinking_delta"))
                .or_else(|| val.get("thinking"))
                .or_else(|| val.get("thought"))
                .and_then(|v| v.as_str())
                && !thought.is_empty()
            {
                events.push(AgentEvent::ThoughtDelta(thought.to_string()));
            } else if let Some(usage) = val.get("usage").filter(|v| v.is_object()) {
                let cost = extract_agy_cost_override(val, usage);
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, cost, None, false,
                )));
            }
        }
    }

    events
}

fn parse_agy_error(val: &Value) -> AgentEvent {
    let err_obj = val.get("error").filter(|v| !v.is_null()).unwrap_or(val);
    let message = if let Some(s) = err_obj.as_str() {
        s.to_string()
    } else {
        let base_msg = err_obj
            .get("message")
            .or_else(|| val.get("message"))
            .or_else(|| err_obj.get("response"))
            .or_else(|| val.get("response"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.trim().is_empty())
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
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            AgyAdapter::build_args(&req),
            vec![
                "-p",
                "explain architecture",
                "--output-format",
                "stream-json",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
            ]
        );

        let resumed_req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/repo".into(),
            prompt: "continue".into(),
            model: Some("gemini-2.5-pro".into()),
            resume_token: Some("conv-123".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            AgyAdapter::build_args(&resumed_req),
            vec![
                "-p",
                "continue",
                "--output-format",
                "stream-json",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
                "--model",
                "gemini-2.5-pro",
                "--conversation",
                "conv-123",
            ]
        );
    }

    #[test]
    fn parses_real_agy_stream_json_envelopes_and_deduplicates_step_text() {
        let mut state = AgyStreamState::default();

        let init = r#"{"event":"init","init":{"conversation_id":"conv_42","cwd":"/repo"}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(init, Some(&mut state)),
            vec![AgentEvent::SessionToken("conv_42".into())]
        );

        // User input step must not echo as assistant text.
        let user_step = r#"{"event":"step_update","step_update":{"step_index":0,"state":"DONE","step_type":"user_input","text":"hi"}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(user_step, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );

        // Thinking + tool steps.
        let thought_step = r#"{"event":"step_update","step_update":{"step_index":1,"state":"ACTIVE","step_type":"thinking","thought_delta":"Checking files..."}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(thought_step, Some(&mut state)),
            vec![AgentEvent::ThoughtDelta("Checking files...".into())]
        );

        let tool_start = r#"{"event":"step_update","step_update":{"step_index":2,"state":"ACTIVE","step_type":"tool","tool_name":"read_file","tool_args":{"path":"Cargo.toml"}}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(tool_start, Some(&mut state)),
            vec![AgentEvent::ToolCall {
                name: "read_file".into(),
                args: json!({"path": "Cargo.toml"}),
            }]
        );
        // Repeated ACTIVE update on same step_index does not duplicate ToolCall.
        assert_eq!(
            parse_agy_output_line_with_state(tool_start, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );

        let tool_done = r#"{"event":"step_update","step_update":{"step_index":2,"state":"DONE","step_type":"tool","tool_name":"read_file","tool_output":"[workspace]","is_error":false}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(tool_done, Some(&mut state)),
            vec![AgentEvent::ToolResult {
                name: "read_file".into(),
                output: "[workspace]".into(),
                is_error: false,
                duration_ms: None,
            }]
        );

        // Real Antigravity CLI `step_update` schema: nested `tool_info.parameters`, `tool_info.output`, and `duration_seconds`.
        let real_active = r#"{"event":"step_update","step_update":{"conversation_id":"d12","step_index":9,"state":"ACTIVE","step_type":"tool","tool_name":"run_command","tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hello"}}}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(real_active, Some(&mut state)),
            vec![
                AgentEvent::SessionToken("d12".into()),
                AgentEvent::ToolCall {
                    name: "run_command".into(),
                    args: json!({"CommandLine": "echo hello"}),
                }
            ]
        );
        let real_done = r#"{"event":"step_update","step_update":{"conversation_id":"d12","step_index":9,"state":"DONE","step_type":"tool","tool_name":"run_command","duration_seconds":0.534623,"tool_info":{"name":"run_command","parameters":{"CommandLine":"echo hello"},"output":"Command exited with code 0.\n\nCommand output:\nhello\r\n"}}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(real_done, Some(&mut state)),
            vec![
                AgentEvent::SessionToken("d12".into()),
                AgentEvent::ToolResult {
                    name: "run_command".into(),
                    output: "Command exited with code 0.\n\nCommand output:\nhello\r\n".into(),
                    is_error: false,
                    duration_ms: Some(535),
                }
            ]
        );

        // `update_steps` emits structured PlanUpdated.
        let plan_done = r#"{"event":"step_update","step_update":{"step_index":10,"state":"DONE","step_type":"tool","tool_name":"update_steps","tool_info":{"name":"update_steps","parameters":{"steps":[{"title":"Inspect","status":"done"},{"title":"Fix","status":"in_progress"}]},"output":"OK"}}}"#;
        let plan_evs = parse_agy_output_line_with_state(plan_done, Some(&mut state));
        assert!(plan_evs.iter().any(|e| matches!(
            e,
            AgentEvent::PlanUpdated { steps }
            if steps.len() == 2
                && steps[0].status == xqcode_proto::PlanStepStatus::Completed
                && steps[1].status == xqcode_proto::PlanStepStatus::InProgress
        )));

        // Streaming agent response deltas followed by DONE snapshot must not duplicate text.
        let d1 = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"Hello "}}"#;
        let d2 = r#"{"event":"step_update","step_update":{"step_index":3,"state":"ACTIVE","step_type":"agent_response","text_delta":"world"}}"#;
        let done_step = r#"{"event":"step_update","step_update":{"step_index":3,"state":"DONE","step_type":"agent_response","text":"Hello world"}}"#;
        assert_eq!(
            parse_agy_output_line_with_state(d1, Some(&mut state)),
            vec![AgentEvent::TextDelta("Hello ".into())]
        );
        assert_eq!(
            parse_agy_output_line_with_state(d2, Some(&mut state)),
            vec![AgentEvent::TextDelta("world".into())]
        );
        assert_eq!(
            parse_agy_output_line_with_state(done_step, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );

        // Final result envelope with conversation_id, usage, and response summary.
        let result = r#"{"event":"result","result":{"conversation_id":"conv_42","status":"SUCCESS","response":"Hello world","usage":{"input_tokens":1000,"output_tokens":50,"cache_read_tokens":400,"total_tokens":1450}}}"#;
        let res_events = parse_agy_output_line_with_state(result, Some(&mut state));
        assert_eq!(res_events.len(), 3);
        assert_eq!(res_events[0], AgentEvent::SessionToken("conv_42".into()));
        match &res_events[1] {
            AgentEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 1000);
                assert_eq!(u.output_tokens, 50);
                assert_eq!(u.context_used, 1450);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert_eq!(
            res_events[2],
            AgentEvent::Completed {
                summary: Some("Hello world".into())
            }
        );
    }

    #[test]
    fn build_args_and_interactive_command_split_model_and_effort() {
        let adapter = AgyAdapter::new();
        assert_eq!(
            adapter.interactive_command("/repo", Some("gemini-4-neon-high")),
            vec!["agy", "--model", "gemini-4-neon-high"]
        );
        assert_eq!(
            adapter.interactive_command("/repo", Some("gemini-4-neon::max")),
            vec!["agy", "--model", "gemini-4-neon", "--effort", "max"]
        );

        let direct_req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/repo".into(),
            prompt: "ship it".into(),
            model: Some("claude-opus-5-5-high".into()),
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            AgyAdapter::build_args(&direct_req),
            vec![
                "-p",
                "ship it",
                "--output-format",
                "stream-json",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
                "--model",
                "claude-opus-5-5-high",
            ]
        );

        let split_req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/repo".into(),
            prompt: "deep review".into(),
            model: Some("gemini-4-neon::max".into()),
            resume_token: Some("conv-99".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            AgyAdapter::build_args(&split_req),
            vec![
                "-p",
                "deep review",
                "--output-format",
                "stream-json",
                "--mode",
                "auto",
                "--dangerously-skip-permissions",
                "--model",
                "gemini-4-neon",
                "--effort",
                "max",
                "--conversation",
                "conv-99",
            ]
        );
    }
}
