use crate::common::{
    drain_stderr, emit_error_or_rate_limit, existing_raster_image_paths, extract_duration_ms,
    extract_text_content, is_explicit_rate_limit_line, make_error_or_rate_limit_event,
    parse_plan_steps_array, parse_plan_steps_from_tool_call, parse_retry_after_secs,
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
pub struct CodexAdapter {
    binary: String,
}

impl Default for CodexAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl CodexAdapter {
    pub fn new() -> Self {
        Self {
            binary: "codex".to_string(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn build_args(req: &AdapterRunRequest) -> Vec<String> {
        let resume = req
            .resume_token
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let mut args = vec!["exec".to_string()];
        if resume.is_some() {
            args.push("resume".to_string());
        }
        args.push("--json".to_string());
        args.push("--skip-git-repo-check".to_string());
        if let Some(model) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }
        for img_path in existing_raster_image_paths(&req.attachments) {
            args.push("-i".to_string());
            args.push(img_path.to_string_lossy().into_owned());
        }
        if resume.is_none() {
            let non_image_attachments: Vec<_> = req
                .attachments
                .iter()
                .filter(|att| !att.is_raster_image())
                .cloned()
                .collect();
            for dir in unique_attachment_parent_dirs(&non_image_attachments, &req.workspace_path) {
                args.push("--add-dir".to_string());
                args.push(dir.to_string_lossy().into_owned());
            }
        }
        args.push("--".to_string());
        if let Some(tok) = resume {
            args.push(tok.to_string());
        }
        args.push(prompt_with_attachment_refs(&req.prompt, &req.attachments));
        args
    }
}

#[async_trait]
impl AgentAdapter for CodexAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Codex
    }

    fn binary_name(&self) -> &'static str {
        "codex"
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
            message: Some("Running OpenAI Codex turn".to_string()),
        }));

        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("codex stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("codex stderr pipe unavailable"))?;

        let stderr_handle = tokio::spawn(drain_stderr(stderr));
        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        let mut seen_tokens = HashSet::new();
        let mut stream_state = CodexStreamState::default();
        let mut saw_terminal = false;

        let mut receiver_closed = false;

        'read_loop: while let Some(line) = read_line_lossy(&mut reader, &mut buf).await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let events = parse_codex_ndjson_line_with_state(trimmed, Some(&mut stream_state));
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
                    format!("codex exited with status {status}")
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
struct CodexStreamState {
    streamed_text_item_ids: HashSet<String>,
    streamed_thought_item_ids: HashSet<String>,
    active_text_item_id: Option<String>,
    active_thought_item_id: Option<String>,
    streamed_anonymous_text: bool,
    streamed_anonymous_thought: bool,
}

impl CodexStreamState {
    fn on_turn_started(&mut self) {
        self.active_text_item_id = None;
        self.active_thought_item_id = None;
        self.streamed_anonymous_text = false;
        self.streamed_anonymous_thought = false;
    }

    fn on_item_started(&mut self, item: &Value) {
        let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let item_id = item
            .get("id")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        match item_type {
            "agent_message" | "message" | "assistant_message" => {
                self.active_text_item_id = item_id;
            }
            "reasoning" | "thought" => {
                self.active_thought_item_id = item_id;
            }
            _ => {}
        }
    }

    fn mark_text_delta(&mut self, item_id: Option<String>) {
        if let Some(id) = item_id.or_else(|| self.active_text_item_id.clone()) {
            self.streamed_text_item_ids.insert(id);
        } else {
            self.streamed_anonymous_text = true;
        }
    }

    fn mark_thought_delta(&mut self, item_id: Option<String>) {
        if let Some(id) = item_id.or_else(|| self.active_thought_item_id.clone()) {
            self.streamed_thought_item_ids.insert(id);
        } else {
            self.streamed_anonymous_thought = true;
        }
    }

    fn should_skip_completed_text(&mut self, item_id: Option<&str>) -> bool {
        if item_id.is_some() && self.active_text_item_id.as_deref() == item_id {
            self.active_text_item_id = None;
        }
        if let Some(id) = item_id
            && self.streamed_text_item_ids.remove(id)
        {
            self.streamed_anonymous_text = false;
            return true;
        }
        if self.streamed_anonymous_text {
            self.streamed_anonymous_text = false;
            return true;
        }
        false
    }

    fn should_skip_completed_thought(&mut self, item_id: Option<&str>) -> bool {
        if item_id.is_some() && self.active_thought_item_id.as_deref() == item_id {
            self.active_thought_item_id = None;
        }
        if let Some(id) = item_id
            && self.streamed_thought_item_ids.remove(id)
        {
            self.streamed_anonymous_thought = false;
            return true;
        }
        if self.streamed_anonymous_thought {
            self.streamed_anonymous_thought = false;
            return true;
        }
        false
    }
}

fn extract_codex_item_id(val: &Value) -> Option<String> {
    val.get("item_id")
        .or_else(|| val.get("item").and_then(|i| i.get("id")))
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

/// Pure NDJSON parser for `codex exec --json`.
pub fn parse_codex_ndjson_line(line: &str) -> Vec<AgentEvent> {
    parse_codex_ndjson_line_with_state(line, None)
}

fn parse_codex_ndjson_line_with_state(
    line: &str,
    mut state: Option<&mut CodexStreamState>,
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
    let ev_type = val.get("type").and_then(|v| v.as_str()).unwrap_or("");

    match ev_type {
        "thread.started" => {
            if let Some(tid) = val
                .get("thread_id")
                .or_else(|| val.get("session_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(tid.to_string()));
            }
        }
        "session.created" => {
            if let Some(sid) = val
                .get("session_id")
                .or_else(|| val.get("thread_id"))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(sid.to_string()));
            }
        }
        "turn.started" => {
            if let Some(st) = state.as_deref_mut() {
                st.on_turn_started();
            }
            events.push(AgentEvent::StateChanged(AgentState::Working {
                progress: None,
                message: Some("Codex turn started".to_string()),
            }));
        }
        "turn.completed" => {
            if let Some(usage) = val.get("usage") {
                events.push(AgentEvent::Usage(parse_usage_json(
                    usage, None, None, false,
                )));
            }
            let summary = val
                .get("summary")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            events.push(AgentEvent::Completed { summary });
        }
        "turn.failed" | "response.failed" => {
            let err_obj = val.get("error").unwrap_or(&val);
            let msg = extract_codex_error_message(err_obj, &val);
            events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
        }
        "error" => {
            let err_obj = val.get("error").unwrap_or(&val);
            let msg = extract_codex_error_message(err_obj, &val);
            events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
        }
        "item.delta"
        | "item.message.delta"
        | "agent_message_delta"
        | "response.output_text.delta" => {
            let delta = val
                .get("delta")
                .map(extract_text_content)
                .filter(|s| !s.is_empty());
            if let Some(text) = delta {
                if let Some(st) = state.as_deref_mut() {
                    st.mark_text_delta(extract_codex_item_id(&val));
                }
                events.push(AgentEvent::TextDelta(text));
            }
        }
        "item.reasoning.delta"
        | "reasoning_delta"
        | "thought_delta"
        | "response.reasoning_summary_text.delta" => {
            let delta = val
                .get("delta")
                .map(extract_text_content)
                .filter(|s| !s.is_empty());
            if let Some(text) = delta {
                if let Some(st) = state.as_deref_mut() {
                    st.mark_thought_delta(extract_codex_item_id(&val));
                }
                events.push(AgentEvent::ThoughtDelta(text));
            }
        }
        "item.started" => {
            if let Some(item) = val.get("item") {
                if let Some(st) = state.as_deref_mut() {
                    st.on_item_started(item);
                }
                parse_codex_item_started(item, &mut events);
            }
        }
        "item.updated" => {
            if let Some(delta) = val
                .get("delta")
                .map(extract_text_content)
                .filter(|s| !s.is_empty())
            {
                let item_type = val
                    .get("item")
                    .and_then(|i| i.get("type"))
                    .and_then(|t| t.as_str())
                    .unwrap_or("");
                let item_id = extract_codex_item_id(&val);
                if matches!(item_type, "reasoning" | "thought") {
                    if let Some(st) = state.as_deref_mut() {
                        st.mark_thought_delta(item_id);
                    }
                    events.push(AgentEvent::ThoughtDelta(delta));
                } else {
                    if let Some(st) = state.as_deref_mut() {
                        st.mark_text_delta(item_id);
                    }
                    events.push(AgentEvent::TextDelta(delta));
                }
            }
        }
        "item.completed" => {
            if let Some(item) = val.get("item") {
                parse_codex_item_completed(item, state, &mut events);
            }
        }
        "usage" => {
            let usage_val = val.get("usage").unwrap_or(&val);
            events.push(AgentEvent::Usage(parse_usage_json(
                usage_val, None, None, false,
            )));
        }
        _ => {
            if let Some(err_obj) = val.get("error") {
                let msg = extract_codex_error_message(err_obj, &val);
                events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
            }
        }
    }

    events
}

fn parse_codex_item_started(item: &Value, events: &mut Vec<AgentEvent>) {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match item_type {
        "command_execution" => {
            let command = item
                .get("command")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            events.push(AgentEvent::ToolCall {
                name: "command_execution".to_string(),
                args: json!({ "command": command }),
            });
        }
        "mcp_tool_call" | "function_call" | "tool_call" => {
            let name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let args = item
                .get("arguments")
                .or_else(|| item.get("input"))
                .or_else(|| item.get("args"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                events.push(AgentEvent::PlanUpdated { steps });
            }
            events.push(AgentEvent::ToolCall { name, args });
        }
        "todo_list" => {
            if let Some(items) = item.get("items").and_then(|v| v.as_array()) {
                let steps = parse_plan_steps_array(items);
                if !steps.is_empty() {
                    events.push(AgentEvent::PlanUpdated { steps });
                }
            }
        }
        "file_change" => {
            let changes = item.get("changes").cloned().unwrap_or_else(|| json!([]));
            events.push(AgentEvent::ToolCall {
                name: "file_change".to_string(),
                args: json!({ "changes": changes }),
            });
        }
        "web_search" => {
            let query = item.get("query").cloned().unwrap_or(Value::Null);
            events.push(AgentEvent::ToolCall {
                name: "web_search".to_string(),
                args: json!({ "query": query }),
            });
        }
        _ => {}
    }
}

fn parse_codex_item_completed(
    item: &Value,
    state: Option<&mut CodexStreamState>,
    events: &mut Vec<AgentEvent>,
) {
    let item_type = item.get("type").and_then(|v| v.as_str()).unwrap_or("");
    let item_id = item
        .get("id")
        .and_then(|v| v.as_str())
        .filter(|s| !s.is_empty());
    match item_type {
        "agent_message" | "message" | "assistant_message" => {
            if state.is_some_and(|st| st.should_skip_completed_text(item_id)) {
                return;
            }
            let text = item
                .get("text")
                .or_else(|| item.get("content"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::TextDelta(text));
            }
        }
        "reasoning" | "thought" => {
            if state.is_some_and(|st| st.should_skip_completed_thought(item_id)) {
                return;
            }
            let text = item
                .get("text")
                .or_else(|| item.get("summary"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::ThoughtDelta(text));
            }
        }
        "command_execution" => {
            let mut output = item
                .get("aggregated_output")
                .or_else(|| item.get("output"))
                .map(extract_text_content)
                .unwrap_or_default();
            let exit_code = item.get("exit_code").and_then(|v| v.as_i64());
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let is_error = exit_code.is_some_and(|c| c != 0) || status == "failed";
            if let Some(code) = exit_code
                && code != 0
                && !output.contains("exit code")
            {
                output = if output.trim().is_empty() {
                    format!("Command exited with code {code}.")
                } else {
                    format!("Command exited with code {code}.\n\n{output}")
                };
            }
            events.push(AgentEvent::ToolResult {
                name: "command_execution".to_string(),
                output,
                is_error,
                duration_ms: extract_duration_ms(item),
            });
        }
        "mcp_tool_call" | "function_call" | "tool_call" => {
            let name = item
                .get("tool")
                .or_else(|| item.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let err_val = item.get("error").filter(|v| !v.is_null());
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let is_error = err_val.is_some() || status == "failed";
            let output = if let Some(e) = err_val {
                extract_text_content(e)
            } else {
                item.get("result")
                    .or_else(|| item.get("output"))
                    .map(extract_text_content)
                    .unwrap_or_default()
            };
            events.push(AgentEvent::ToolResult {
                name,
                output,
                is_error,
                duration_ms: extract_duration_ms(item),
            });
        }
        "todo_list" => {
            if let Some(items) = item.get("items").and_then(|v| v.as_array()) {
                let steps = parse_plan_steps_array(items);
                if !steps.is_empty() {
                    events.push(AgentEvent::PlanUpdated { steps });
                }
            }
        }
        "file_change" => {
            let status = item.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let output = item
                .get("changes")
                .and_then(|v| v.as_array())
                .map(|arr| {
                    arr.iter()
                        .filter_map(|c| {
                            let path = c.get("path").and_then(|p| p.as_str())?;
                            let kind = c.get("kind").and_then(|k| k.as_str()).unwrap_or("update");
                            Some(format!("{kind} {path}"))
                        })
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default();
            events.push(AgentEvent::ToolResult {
                name: "file_change".to_string(),
                output,
                is_error: status == "failed",
                duration_ms: extract_duration_ms(item),
            });
        }
        "web_search" => {
            let output = item
                .get("result")
                .or_else(|| item.get("query"))
                .map(extract_text_content)
                .unwrap_or_default();
            events.push(AgentEvent::ToolResult {
                name: "web_search".to_string(),
                output,
                is_error: false,
                duration_ms: extract_duration_ms(item),
            });
        }
        "error" => {
            let msg = extract_codex_error_message(item, item);
            events.push(make_error_or_rate_limit_event(msg, Some(item)));
        }
        _ => {}
    }
}

fn extract_codex_error_message(err_val: &Value, root: &Value) -> String {
    if let Some(s) = err_val.as_str() {
        return s.to_string();
    }
    if let Some(msg) = err_val.get("message").and_then(|v| v.as_str()) {
        if let Some(code) = err_val.get("code").and_then(|v| v.as_str()) {
            return format!("{code}: {msg}");
        }
        return msg.to_string();
    }
    if let Some(msg) = root.get("message").and_then(|v| v.as_str()) {
        return msg.to_string();
    }
    err_val.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_message_deltas_and_completed_items() {
        let delta = r#"{"type":"item.delta","delta":"Hello "}"#;
        assert_eq!(
            parse_codex_ndjson_line(delta),
            vec![AgentEvent::TextDelta("Hello ".into())]
        );

        let msg = r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Done checking code."}}"#;
        assert_eq!(
            parse_codex_ndjson_line(msg),
            vec![AgentEvent::TextDelta("Done checking code.".into())]
        );

        let reasoning = r#"{"type":"item.completed","item":{"id":"item_0","type":"reasoning","text":"Checking edge cases"}}"#;
        assert_eq!(
            parse_codex_ndjson_line(reasoning),
            vec![AgentEvent::ThoughtDelta("Checking edge cases".into())]
        );
    }

    #[test]
    fn parses_command_execution_and_tool_items() {
        let started = r#"{"type":"item.started","item":{"id":"cmd_1","type":"command_execution","command":"cargo test","status":"in_progress"}}"#;
        assert_eq!(
            parse_codex_ndjson_line(started),
            vec![AgentEvent::ToolCall {
                name: "command_execution".into(),
                args: json!({"command": "cargo test"}),
            }]
        );

        let completed = r#"{"type":"item.completed","item":{"id":"cmd_1","type":"command_execution","command":"cargo test","aggregated_output":"test result: ok","exit_code":0,"status":"completed"}}"#;
        assert_eq!(
            parse_codex_ndjson_line(completed),
            vec![AgentEvent::ToolResult {
                name: "command_execution".into(),
                output: "test result: ok".into(),
                is_error: false,
                duration_ms: None,
            }]
        );
    }

    #[test]
    fn parses_turn_completed_usage_and_rate_limit_errors() {
        let turn_done = r#"{"type":"turn.completed","usage":{"input_tokens":1200,"cached_input_tokens":400,"output_tokens":300}}"#;
        let events = parse_codex_ndjson_line(turn_done);
        assert_eq!(events.len(), 2);
        match &events[0] {
            AgentEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 1200);
                assert_eq!(u.output_tokens, 300);
                assert_eq!(u.context_used, 1500);
            }
            other => panic!("expected Usage, got {other:?}"),
        }
        assert_eq!(events[1], AgentEvent::Completed { summary: None });

        let rl = r#"{"type":"error","error":{"code":"rate_limit_exceeded","status":429,"message":"Rate limit reached. Retry-After: 7s"}}"#;
        assert_eq!(
            parse_codex_ndjson_line(rl),
            vec![AgentEvent::RateLimitHit {
                message: "rate_limit_exceeded: Rate limit reached. Retry-After: 7s".into(),
                retry_after_secs: Some(7.0),
            }]
        );
    }

    #[test]
    fn build_args_includes_exec_json_skip_git_check_model_and_resume() {
        let req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/tmp".into(),
            prompt: "refactor parser".into(),
            model: Some("o3".into()),
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            CodexAdapter::build_args(&req),
            vec![
                "exec",
                "--json",
                "--skip-git-repo-check",
                "--model",
                "o3",
                "--",
                "refactor parser",
            ]
        );

        let resume_req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/tmp".into(),
            prompt: "continue refactor".into(),
            model: Some("o3".into()),
            resume_token: Some("thread_abc".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            CodexAdapter::build_args(&resume_req),
            vec![
                "exec",
                "resume",
                "--json",
                "--skip-git-repo-check",
                "--model",
                "o3",
                "--",
                "thread_abc",
                "continue refactor",
            ]
        );

        let resume_no_model = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/tmp".into(),
            prompt: "next step".into(),
            model: None,
            resume_token: Some("thread_abc".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        assert_eq!(
            CodexAdapter::build_args(&resume_no_model),
            vec![
                "exec",
                "resume",
                "--json",
                "--skip-git-repo-check",
                "--",
                "thread_abc",
                "next step",
            ]
        );

        // Prompt or resume token starting with `-` must appear strictly after `--`.
        let flag_like_req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: "/tmp".into(),
            prompt: "--dangerously-bypass-approvals-and-sandbox".into(),
            model: None,
            resume_token: Some("-c".into()),
            attachments: vec![],
            extra_env: vec![],
        };
        let flag_args = CodexAdapter::build_args(&flag_like_req);
        let sep_idx = flag_args
            .iter()
            .position(|a| a == "--")
            .expect("missing --");
        assert_eq!(
            &flag_args[sep_idx + 1..],
            &["-c", "--dangerously-bypass-approvals-and-sandbox"]
        );
    }

    #[test]
    fn deduplicates_completed_agent_message_after_streamed_deltas() {
        let mut state = CodexStreamState::default();

        // Case 1: item.delta with item_id followed by item.completed with same id.
        let d1 = r#"{"type":"item.delta","item_id":"item_1","delta":"Hello "}"#;
        let d2 = r#"{"type":"item.delta","item_id":"item_1","delta":"world"}"#;
        let done1 = r#"{"type":"item.completed","item":{"id":"item_1","type":"agent_message","text":"Hello world"}}"#;
        assert_eq!(
            parse_codex_ndjson_line_with_state(d1, Some(&mut state)),
            vec![AgentEvent::TextDelta("Hello ".into())]
        );
        assert_eq!(
            parse_codex_ndjson_line_with_state(d2, Some(&mut state)),
            vec![AgentEvent::TextDelta("world".into())]
        );
        assert_eq!(
            parse_codex_ndjson_line_with_state(done1, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );

        // Case 2: Subsequent item.completed WITHOUT prior deltas still emits text.
        let done2 = r#"{"type":"item.completed","item":{"id":"item_2","type":"agent_message","text":"Second message."}}"#;
        assert_eq!(
            parse_codex_ndjson_line_with_state(done2, Some(&mut state)),
            vec![AgentEvent::TextDelta("Second message.".into())]
        );

        // Case 3: item.updated delta followed by item.completed suppresses duplicate.
        let upd = r#"{"type":"item.updated","item":{"id":"item_3","type":"agent_message"},"delta":"Updated chunk"}"#;
        let done3 = r#"{"type":"item.completed","item":{"id":"item_3","type":"agent_message","text":"Updated chunk"}}"#;
        assert_eq!(
            parse_codex_ndjson_line_with_state(upd, Some(&mut state)),
            vec![AgentEvent::TextDelta("Updated chunk".into())]
        );
        assert_eq!(
            parse_codex_ndjson_line_with_state(done3, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );

        // Case 4: Anonymous item.delta (no item_id) followed by item.completed suppresses duplicate.
        let anon_d = r#"{"type":"item.delta","delta":"Anon text"}"#;
        let done4 = r#"{"type":"item.completed","item":{"id":"item_4","type":"agent_message","text":"Anon text"}}"#;
        assert_eq!(
            parse_codex_ndjson_line_with_state(anon_d, Some(&mut state)),
            vec![AgentEvent::TextDelta("Anon text".into())]
        );
        assert_eq!(
            parse_codex_ndjson_line_with_state(done4, Some(&mut state)),
            Vec::<AgentEvent>::new()
        );
    }
}
