use crate::common::{
    MAX_INLINE_ADAPTER_IMAGE_BYTES, drain_stderr, emit_error_or_rate_limit, extract_duration_ms,
    extract_text_content, is_explicit_rate_limit_line, make_error_or_rate_limit_event,
    parse_plan_steps_from_tool_call, parse_retry_after_secs, parse_usage_json,
    prompt_with_attachment_refs, read_image_attachment_base64, read_line_lossy,
    spawn_adapter_process,
};
use crate::{AdapterRunRequest, AgentAdapter, AgentEvent, InteractionBroker};
use async_trait::async_trait;
use serde_json::{Value, json};
use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{AgentKind, AgentState, BlockedKind, InteractionOption};

#[derive(Debug, Clone)]
pub struct PiAdapter {
    binary: String,
}

impl Default for PiAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl PiAdapter {
    pub fn new() -> Self {
        Self {
            binary: "pi".to_string(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }

    pub fn build_args(req: &AdapterRunRequest) -> Vec<String> {
        let mut args = vec!["--mode".to_string(), "rpc".to_string()];
        if let Some(model) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
            args.push("--model".to_string());
            args.push(model.to_string());
        }
        args
    }
}

#[async_trait]
impl AgentAdapter for PiAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Pi
    }

    fn binary_name(&self) -> &'static str {
        "pi"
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
        self.run_turn_interactive(req, tx, None).await
    }

    async fn run_turn_interactive(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
        interaction_broker: Option<Arc<InteractionBroker>>,
    ) -> anyhow::Result<()> {
        let args = Self::build_args(&req);
        let mut child = spawn_adapter_process(&self.binary, &args, &req, true)?;

        let _ = tx.send(AgentEvent::StateChanged(AgentState::Working {
            progress: None,
            message: Some("Running Pi RPC turn".to_string()),
        }));

        let mut stdin = child
            .stdin
            .take()
            .ok_or_else(|| anyhow::anyhow!("pi stdin pipe unavailable"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| anyhow::anyhow!("pi stdout pipe unavailable"))?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| anyhow::anyhow!("pi stderr pipe unavailable"))?;

        let stderr_handle = tokio::spawn(drain_stderr(stderr));

        let prompt_cmd = build_prompt_command(&req);
        let mut cmd_line = serde_json::to_string(&prompt_cmd)?;
        cmd_line.push('\n');
        stdin
            .write_all(cmd_line.as_bytes())
            .await
            .map_err(|e| anyhow::anyhow!("failed writing prompt to pi rpc stdin: {e}"))?;
        stdin
            .flush()
            .await
            .map_err(|e| anyhow::anyhow!("failed flushing pi rpc stdin: {e}"))?;

        let mut reader = BufReader::new(stdout);
        let mut buf = Vec::with_capacity(4096);
        let mut seen_tool_call_ids = HashSet::new();
        let mut saw_terminal = false;

        while let Some(line) = read_line_lossy(&mut reader, &mut buf).await? {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let raw_json = serde_json::from_str::<Value>(trimmed).ok();
            if let Some(ref val) = raw_json
                && val.get("type").and_then(|t| t.as_str()) == Some("extension_ui_request")
            {
                let req_id = val
                    .get("id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pi-ui")
                    .to_string();
                let method = val
                    .get("method")
                    .and_then(|v| v.as_str())
                    .unwrap_or("confirm");
                let prompt = val
                    .get("title")
                    .or_else(|| val.get("message"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Pi requested your input")
                    .to_string();
                let detail = val
                    .get("message")
                    .and_then(|v| v.as_str())
                    .filter(|m| *m != prompt)
                    .map(ToString::to_string);
                let (options, allow_free_text, kind) = match method {
                    "confirm" => (
                        vec![
                            InteractionOption {
                                id: "confirm".to_string(),
                                label: "Confirm".to_string(),
                                description: None,
                                kind: Some("allow_once".to_string()),
                            },
                            InteractionOption {
                                id: "cancel".to_string(),
                                label: "Cancel".to_string(),
                                description: None,
                                kind: Some("reject_once".to_string()),
                            },
                        ],
                        false,
                        BlockedKind::Permission,
                    ),
                    "select" => {
                        let opts = val
                            .get("options")
                            .and_then(|v| v.as_array())
                            .map(|arr| {
                                arr.iter()
                                    .filter_map(|o| {
                                        let label = o.as_str()?;
                                        Some(InteractionOption {
                                            id: label.to_string(),
                                            label: label.to_string(),
                                            description: None,
                                            kind: None,
                                        })
                                    })
                                    .collect::<Vec<_>>()
                            })
                            .unwrap_or_default();
                        (opts, false, BlockedKind::Question)
                    }
                    "input" | "editor" => (Vec::new(), true, BlockedKind::Question),
                    _ => continue,
                };
                let resp_payload = if let Some(ref broker) = interaction_broker {
                    let reply = broker
                        .request(
                            req_id.clone(),
                            prompt,
                            detail,
                            options,
                            allow_free_text,
                            kind,
                        )
                        .await;
                    build_pi_ui_response(&req_id, method, reply)
                } else {
                    json!({
                        "type": "extension_ui_response",
                        "id": req_id,
                        "cancelled": true,
                    })
                };
                let mut line = serde_json::to_string(&resp_payload)?;
                line.push('\n');
                let _ = stdin.write_all(line.as_bytes()).await;
                let _ = stdin.flush().await;
                continue;
            }
            let tool_call_id = raw_json.as_ref().and_then(|v| {
                v.get("toolCallId")
                    .and_then(|id| id.as_str())
                    .or_else(|| {
                        v.get("assistantMessageEvent")
                            .and_then(|e| e.get("toolCall"))
                            .and_then(|tc| tc.get("id"))
                            .and_then(|id| id.as_str())
                    })
                    .map(ToString::to_string)
            });
            let is_tool_start_or_end = raw_json.as_ref().is_some_and(|v| {
                matches!(
                    v.get("type").and_then(|t| t.as_str()),
                    Some("tool_execution_start" | "message_update")
                )
            });

            let events = parse_pi_rpc_line(trimmed);
            for ev in events {
                if matches!(ev, AgentEvent::ToolCall { .. })
                    && is_tool_start_or_end
                    && let Some(ref call_id) = tool_call_id
                    && !seen_tool_call_ids.insert(call_id.clone())
                {
                    continue;
                }

                if matches!(
                    ev,
                    AgentEvent::Completed { .. }
                        | AgentEvent::Failed(_)
                        | AgentEvent::RateLimitHit { .. }
                ) {
                    saw_terminal = true;
                }

                if tx.send(ev).is_err() {
                    saw_terminal = true;
                    break;
                }
            }

            if saw_terminal {
                break;
            }
        }

        // Signal EOF to persistent `pi --mode rpc` process, then wait briefly before killing.
        drop(stdin);

        let status = match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
            Ok(res) => res?,
            Err(_) => {
                let _ = child.kill().await;
                child.wait().await?
            }
        };

        let stderr_lines = stderr_handle.await.unwrap_or_default();

        if !saw_terminal {
            if status.success() {
                let _ = tx.send(AgentEvent::Completed { summary: None });
            } else {
                let detail = if stderr_lines.is_empty() {
                    format!("pi exited with status {status}")
                } else {
                    stderr_lines.join(" | ")
                };
                emit_error_or_rate_limit(detail, None, &tx);
            }
        }

        Ok(())
    }
}

fn build_pi_ui_response(
    req_id: &str,
    method: &str,
    reply: Option<xqcode_proto::InteractionReply>,
) -> Value {
    let Some(reply) = reply else {
        return json!({
            "type": "extension_ui_response",
            "id": req_id,
            "cancelled": true,
        });
    };
    match method {
        "confirm" => {
            let confirmed = match reply.option_id.as_deref() {
                Some("confirm") => true,
                Some("cancel") => false,
                _ => reply.approved.unwrap_or(false),
            };
            json!({
                "type": "extension_ui_response",
                "id": req_id,
                "confirmed": confirmed,
            })
        }
        "select" => {
            if let Some(val) = reply.option_id.or(reply.text) {
                json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "value": val,
                })
            } else {
                json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "cancelled": true,
                })
            }
        }
        "input" | "editor" => {
            if let Some(val) = reply.text.or(reply.option_id) {
                json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "value": val,
                })
            } else {
                json!({
                    "type": "extension_ui_response",
                    "id": req_id,
                    "cancelled": true,
                })
            }
        }
        _ => json!({
            "type": "extension_ui_response",
            "id": req_id,
            "cancelled": true,
        }),
    }
}

/// Builds a Pi RPC `prompt` command payload, attaching base64 raster images when readable.
fn build_prompt_command(req: &AdapterRunRequest) -> Value {
    let mut cmd = json!({
        "id": format!("req-{}", req.session_id),
        "type": "prompt",
        "message": prompt_with_attachment_refs(&req.prompt, &req.attachments),
    });
    let images: Vec<Value> = req
        .attachments
        .iter()
        .filter_map(|att| {
            let (mime_type, data) =
                read_image_attachment_base64(att, MAX_INLINE_ADAPTER_IMAGE_BYTES)?;
            Some(json!({
                "type": "image",
                "data": data,
                "mimeType": mime_type,
            }))
        })
        .collect();
    if !images.is_empty()
        && let Some(obj) = cmd.as_object_mut()
    {
        obj.insert("images".to_string(), Value::Array(images));
    }
    cmd
}

/// Pure NDJSON parser for `pi --mode rpc` stdout events.
pub fn parse_pi_rpc_line(line: &str) -> Vec<AgentEvent> {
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
        "response" => {
            let success = val.get("success").and_then(|v| v.as_bool()).unwrap_or(true);
            if !success {
                let msg = val
                    .get("error")
                    .and_then(|v| v.as_str())
                    .unwrap_or("pi rpc command failed")
                    .to_string();
                events.push(make_error_or_rate_limit_event(msg, Some(&val)));
            } else if let Some(sid) = val
                .get("data")
                .and_then(|d| d.get("sessionId").or_else(|| d.get("session_id")))
                .and_then(|v| v.as_str())
                .filter(|s| !s.is_empty())
            {
                events.push(AgentEvent::SessionToken(sid.to_string()));
            }
        }
        "agent_start" => {
            events.push(AgentEvent::StateChanged(AgentState::Working {
                progress: None,
                message: Some("Pi agent started".to_string()),
            }));
        }
        "message_update" => {
            if let Some(sub) = val.get("assistantMessageEvent") {
                parse_pi_assistant_message_event(sub, &mut events);
            } else if let Some(delta) = val.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                events.push(AgentEvent::TextDelta(delta.to_string()));
            }
        }
        "message_end" | "turn_end" => {
            if let Some(msg) = val.get("message") {
                if let Some(usage) = msg.get("usage") {
                    events.push(AgentEvent::Usage(parse_usage_json(usage, None, None, true)));
                }
                let stop_reason = msg.get("stopReason").and_then(|v| v.as_str()).unwrap_or("");
                if stop_reason == "error" {
                    let err_msg = msg
                        .get("errorMessage")
                        .or_else(|| msg.get("error"))
                        .and_then(|v| v.as_str())
                        .unwrap_or("pi turn failed")
                        .to_string();
                    events.push(make_error_or_rate_limit_event(err_msg, Some(msg)));
                }
            }
        }
        "tool_execution_start" => {
            let name = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let args = val
                .get("args")
                .or_else(|| val.get("arguments"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                events.push(AgentEvent::PlanUpdated { steps });
            }
            events.push(AgentEvent::ToolCall { name, args });
        }
        "tool_execution_end" => {
            let name = val
                .get("toolName")
                .or_else(|| val.get("name"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let output = val
                .get("result")
                .map(extract_text_content)
                .unwrap_or_default();
            let is_error = val
                .get("isError")
                .or_else(|| val.get("is_error"))
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
            events.push(AgentEvent::ToolResult {
                name,
                output,
                is_error,
                duration_ms: extract_duration_ms(&val),
            });
        }
        "auto_retry_start" => {
            let message = val
                .get("errorMessage")
                .and_then(|v| v.as_str())
                .unwrap_or("pi rate limit auto-retry triggered")
                .to_string();
            let retry_after_secs = val
                .get("delayMs")
                .and_then(|v| v.as_f64())
                .filter(|ms| ms.is_finite() && *ms >= 0.0)
                .map(|ms| ms / 1000.0)
                .or_else(|| parse_retry_after_secs(&message));
            events.push(AgentEvent::RateLimitHit {
                message,
                retry_after_secs,
            });
        }
        "agent_end" => {
            if let Some(err_val) = val.get("error").filter(|v| !v.is_null()) {
                let msg = extract_text_content(err_val);
                events.push(make_error_or_rate_limit_event(msg, Some(err_val)));
            } else {
                let summary = val
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .or_else(|| extract_last_assistant_summary(&val));
                events.push(AgentEvent::Completed { summary });
            }
        }
        "text_delta" => {
            if let Some(delta) = val.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                events.push(AgentEvent::TextDelta(delta.to_string()));
            }
        }
        "thinking_delta" => {
            if let Some(delta) = val.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                events.push(AgentEvent::ThoughtDelta(delta.to_string()));
            }
        }
        "error" => {
            let err_obj = val.get("error").unwrap_or(&val);
            let msg = val
                .get("message")
                .or_else(|| val.get("errorMessage"))
                .and_then(|v| v.as_str())
                .map(ToString::to_string)
                .unwrap_or_else(|| extract_text_content(err_obj));
            events.push(make_error_or_rate_limit_event(msg, Some(err_obj)));
        }
        _ => {}
    }

    events
}

fn parse_pi_assistant_message_event(sub: &Value, events: &mut Vec<AgentEvent>) {
    let sub_type = sub.get("type").and_then(|v| v.as_str()).unwrap_or("");
    match sub_type {
        "text_delta" => {
            if let Some(delta) = sub.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                events.push(AgentEvent::TextDelta(delta.to_string()));
            }
        }
        "thinking_delta" => {
            if let Some(delta) = sub.get("delta").and_then(|v| v.as_str())
                && !delta.is_empty()
            {
                events.push(AgentEvent::ThoughtDelta(delta.to_string()));
            }
        }
        "toolcall_end" | "tool_call" | "tool_use" => {
            let tc = sub.get("toolCall").unwrap_or(sub);
            let name = tc
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            let args = tc
                .get("arguments")
                .or_else(|| tc.get("args"))
                .or_else(|| tc.get("input"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            events.push(AgentEvent::ToolCall { name, args });
        }
        "done" => {
            if let Some(usage) = sub.get("message").and_then(|m| m.get("usage")) {
                events.push(AgentEvent::Usage(parse_usage_json(usage, None, None, true)));
            }
        }
        "error" => {
            let msg = sub
                .get("error")
                .and_then(|e| e.get("errorMessage").or_else(|| e.get("message")))
                .or_else(|| sub.get("errorMessage"))
                .or_else(|| sub.get("reason"))
                .and_then(|v| v.as_str())
                .unwrap_or("pi assistant message error")
                .to_string();
            let err_ctx = sub.get("error").unwrap_or(sub);
            events.push(make_error_or_rate_limit_event(msg, Some(err_ctx)));
        }
        _ => {}
    }
}

fn extract_last_assistant_summary(agent_end: &Value) -> Option<String> {
    let msgs = agent_end.get("messages")?.as_array()?;
    for msg in msgs.iter().rev() {
        if msg.get("role").and_then(|r| r.as_str()) == Some("assistant") {
            let text = msg
                .get("content")
                .map(extract_text_content)
                .unwrap_or_default();
            let trimmed = text.trim();
            if !trimmed.is_empty() {
                return Some(trimmed.to_string());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_pi_rpc_streaming_deltas_and_tools() {
        let thinking = r#"{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","delta":"Checking tests..."}}"#;
        assert_eq!(
            parse_pi_rpc_line(thinking),
            vec![AgentEvent::ThoughtDelta("Checking tests...".into())]
        );

        let text = r#"{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"Fixed bug."}}"#;
        assert_eq!(
            parse_pi_rpc_line(text),
            vec![AgentEvent::TextDelta("Fixed bug.".into())]
        );

        let tool_start = r#"{"type":"tool_execution_start","toolCallId":"call_1","toolName":"bash","args":{"command":"ls -la"}}"#;
        assert_eq!(
            parse_pi_rpc_line(tool_start),
            vec![AgentEvent::ToolCall {
                name: "bash".into(),
                args: json!({"command": "ls -la"}),
            }]
        );

        let tool_end = r#"{"type":"tool_execution_end","toolCallId":"call_1","toolName":"bash","result":{"content":[{"type":"text","text":"Cargo.toml"}]},"isError":false}"#;
        assert_eq!(
            parse_pi_rpc_line(tool_end),
            vec![AgentEvent::ToolResult {
                name: "bash".into(),
                output: "Cargo.toml".into(),
                is_error: false,
                duration_ms: None,
            }]
        );
    }

    #[test]
    fn parses_pi_usage_rate_limit_and_agent_end() {
        let turn_end = r#"{"type":"turn_end","message":{"role":"assistant","usage":{"input":100,"output":40,"cacheRead":20,"cacheWrite":10,"totalTokens":170,"cost":{"total":0.005}}}}"#;
        let events = parse_pi_rpc_line(turn_end);
        assert_eq!(events.len(), 1);
        match &events[0] {
            AgentEvent::Usage(u) => {
                assert_eq!(u.input_tokens, 130);
                assert_eq!(u.output_tokens, 40);
                assert_eq!(u.context_used, 170);
                assert!((u.estimated_cost_usd - 0.005).abs() < 1e-9);
            }
            other => panic!("expected Usage, got {other:?}"),
        }

        let retry = r#"{"type":"auto_retry_start","attempt":1,"delayMs":4500,"errorMessage":"429 Too Many Requests"}"#;
        assert_eq!(
            parse_pi_rpc_line(retry),
            vec![AgentEvent::RateLimitHit {
                message: "429 Too Many Requests".into(),
                retry_after_secs: Some(4.5),
            }]
        );

        let end = r#"{"type":"agent_end","messages":[{"role":"assistant","content":[{"type":"text","text":"All done."}]}]}"#;
        assert_eq!(
            parse_pi_rpc_line(end),
            vec![AgentEvent::Completed {
                summary: Some("All done.".into()),
            }]
        );
    }

    #[tokio::test]
    async fn pi_rpc_interactive_extension_ui_request_replies_on_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake-pi");
        let script = r#"#!/bin/sh
IFS= read -r prompt_line
echo '{"type":"extension_ui_request","id":"ui-1","method":"select","title":"Choose target","options":["dev","prod"]}'
IFS= read -r ui_resp
case "$ui_resp" in
  *'"id":"ui-1"'*'"value":"prod"'*)
    echo '{"type":"text_delta","delta":"deployed to prod"}'
    echo '{"type":"agent_end","summary":"done"}'
    exit 0
    ;;
  *)
    echo '{"type":"error","message":"unexpected ui response"}'
    exit 1
    ;;
esac
"#;
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sid = xqcode_proto::new_id();
        let broker = Arc::new(InteractionBroker::new(sid, tx.clone()));
        let req = AdapterRunRequest {
            session_id: sid,
            workspace_path: dir.path().display().to_string(),
            prompt: "deploy".into(),
            model: None,
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };

        let adapter = PiAdapter::with_binary(script_path.to_str().unwrap());
        let broker_task = broker.clone();
        let runner = tokio::spawn(async move {
            adapter
                .run_turn_interactive(req, tx, Some(broker_task))
                .await
                .unwrap();
        });

        let mut saw_ui = false;
        let mut saw_deployed = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::InteractionRequested { interaction } => {
                    saw_ui = true;
                    assert_eq!(interaction.prompt, "Choose target");
                    assert_eq!(interaction.options.len(), 2);
                    assert!(broker.respond(
                        &interaction.request_id,
                        xqcode_proto::InteractionReply {
                            option_id: Some("prod".into()),
                            approved: None,
                            text: None,
                        }
                    ));
                }
                AgentEvent::TextDelta(t) if t.contains("deployed to prod") => {
                    saw_deployed = true;
                }
                AgentEvent::Completed { .. } => break,
                _ => {}
            }
        }

        runner.await.unwrap();
        assert!(saw_ui);
        assert!(saw_deployed);
    }
}
