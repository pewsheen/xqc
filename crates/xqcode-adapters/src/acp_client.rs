use crate::common::{
    MAX_INLINE_ADAPTER_IMAGE_BYTES, drain_stderr, emit_error_or_rate_limit, extract_duration_ms,
    extract_text_content, is_explicit_rate_limit_line, make_error_or_rate_limit_event,
    parse_plan_steps_array, parse_plan_steps_from_tool_call, parse_retry_after_secs,
    parse_usage_json, prompt_with_attachment_refs, read_image_attachment_base64, read_line_lossy,
    spawn_adapter_process,
};
use crate::{AdapterRunRequest, AgentEvent, InteractionBroker};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::process::ChildStdin;
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{AcpError, AcpRequest, AcpResponse, AgentState, BlockedKind, InteractionOption};

/// Reusable universal ACP (Agent Client Protocol) JSON-RPC 2.0 over stdio turn runner.
///
/// Executes `initialize` -> `session/new` -> `session/prompt`, translating streamed
/// `session/update` notifications into [`AgentEvent`]s.
pub async fn run_acp_turn(
    binary: &str,
    args: &[&str],
    req: AdapterRunRequest,
    tx: UnboundedSender<AgentEvent>,
) -> anyhow::Result<()> {
    run_acp_turn_interactive(binary, args, req, tx, None).await
}

/// Interactive ACP runner that pauses on `session/request_permission`, emits structured options
/// via `broker`, and sends the user's selected `optionId` (or `cancelled`) back over ACP stdin.
pub async fn run_acp_turn_interactive(
    binary: &str,
    args: &[&str],
    req: AdapterRunRequest,
    tx: UnboundedSender<AgentEvent>,
    broker: Option<Arc<InteractionBroker>>,
) -> anyhow::Result<()> {
    let owned_args: Vec<String> = args.iter().map(|s| (*s).to_string()).collect();
    let mut child = spawn_adapter_process(binary, &owned_args, &req, true)?;

    let _ = tx.send(AgentEvent::StateChanged(AgentState::Working {
        progress: None,
        message: Some(format!("Starting ACP session via `{binary}`")),
    }));

    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| anyhow::anyhow!("{binary} stdin pipe unavailable"))?;
    let stdout = child
        .stdout
        .take()
        .ok_or_else(|| anyhow::anyhow!("{binary} stdout pipe unavailable"))?;
    let stderr = child
        .stderr
        .take()
        .ok_or_else(|| anyhow::anyhow!("{binary} stderr pipe unavailable"))?;

    let stderr_handle = tokio::spawn(drain_stderr(stderr));
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::with_capacity(4096);
    let mut tool_names: HashMap<String, String> = HashMap::new();
    let mut saw_terminal = false;

    // 1. initialize
    let init_req = AcpRequest::new(
        1,
        "initialize",
        Some(json!({
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            },
            "clientInfo": {
                "name": "xqcode",
                "version": env!("CARGO_PKG_VERSION")
            }
        })),
    );
    write_acp_request(&mut stdin, &init_req).await?;

    let init_resp = wait_for_acp_response(
        1,
        &mut reader,
        &mut stdin,
        &mut buf,
        &tx,
        broker.as_deref(),
        &mut tool_names,
        &mut saw_terminal,
    )
    .await?;

    let Some(init_resp) = init_resp else {
        drop(stdin);
        let status = child.wait().await?;
        let stderr_lines = stderr_handle.await.unwrap_or_default();
        return Err(anyhow::anyhow!(
            "{binary} closed stdout during ACP initialize ({status}): {}",
            stderr_lines.join(" | ")
        ));
    };

    if let Some(err) = init_resp.error {
        let ev = acp_error_to_event(&err);
        if matches!(ev, AgentEvent::RateLimitHit { .. }) {
            let _ = tx.send(ev);
            drop(stdin);
            let _ = shutdown_child(&mut child).await;
            return Ok(());
        }
        drop(stdin);
        let _ = shutdown_child(&mut child).await;
        return Err(anyhow::anyhow!(
            "ACP initialize failed ({}): {}",
            err.code,
            err.message
        ));
    }

    let supports_image_prompts = init_resp
        .result
        .as_ref()
        .and_then(|r| r.get("agentCapabilities"))
        .and_then(|c| c.get("promptCapabilities"))
        .and_then(|p| p.get("image"))
        .and_then(|v| v.as_bool())
        .unwrap_or(false);

    // 2. session/new
    let mut new_params = serde_json::Map::new();
    new_params.insert("cwd".to_string(), json!(req.workspace_path));
    new_params.insert("mcpServers".to_string(), json!([]));
    if let Some(model) = req.model.as_deref().filter(|s| !s.trim().is_empty()) {
        new_params.insert("model".to_string(), json!(model));
    }
    let session_new_req = AcpRequest::new(2, "session/new", Some(Value::Object(new_params)));
    write_acp_request(&mut stdin, &session_new_req).await?;

    let session_resp = wait_for_acp_response(
        2,
        &mut reader,
        &mut stdin,
        &mut buf,
        &tx,
        broker.as_deref(),
        &mut tool_names,
        &mut saw_terminal,
    )
    .await?;

    let Some(session_resp) = session_resp else {
        drop(stdin);
        let status = child.wait().await?;
        let stderr_lines = stderr_handle.await.unwrap_or_default();
        return Err(anyhow::anyhow!(
            "{binary} closed stdout during ACP session/new ({status}): {}",
            stderr_lines.join(" | ")
        ));
    };

    if let Some(err) = session_resp.error {
        let ev = acp_error_to_event(&err);
        if matches!(ev, AgentEvent::RateLimitHit { .. }) {
            let _ = tx.send(ev);
            drop(stdin);
            let _ = shutdown_child(&mut child).await;
            return Ok(());
        }
        drop(stdin);
        let _ = shutdown_child(&mut child).await;
        return Err(anyhow::anyhow!(
            "ACP session/new failed ({}): {}",
            err.code,
            err.message
        ));
    }

    let acp_session_id = session_resp
        .result
        .as_ref()
        .and_then(|r| {
            r.get("sessionId")
                .or_else(|| r.get("session_id"))
                .and_then(|v| v.as_str())
        })
        .filter(|s| !s.is_empty())
        .ok_or_else(|| anyhow::anyhow!("ACP session/new response missing sessionId"))?
        .to_string();

    let _ = tx.send(AgentEvent::SessionToken(acp_session_id.clone()));

    // 3. session/prompt
    let prompt_blocks = build_acp_prompt_blocks(&req, supports_image_prompts);
    let prompt_req = AcpRequest::new(
        3,
        "session/prompt",
        Some(json!({
            "sessionId": acp_session_id,
            "prompt": prompt_blocks,
        })),
    );
    write_acp_request(&mut stdin, &prompt_req).await?;

    let prompt_resp = wait_for_acp_response(
        3,
        &mut reader,
        &mut stdin,
        &mut buf,
        &tx,
        broker.as_deref(),
        &mut tool_names,
        &mut saw_terminal,
    )
    .await?;

    if let Some(resp) = prompt_resp {
        if let Some(err) = resp.error {
            let ev = acp_error_to_event(&err);
            let _ = tx.send(ev);
            saw_terminal = true;
        } else if let Some(res) = resp.result {
            if let Some(usage) = res.get("usage") {
                let _ = tx.send(AgentEvent::Usage(parse_usage_json(
                    usage, None, None, false,
                )));
            }
            let stop_reason = res
                .get("stopReason")
                .and_then(|v| v.as_str())
                .unwrap_or("end_turn");
            if stop_reason == "refusal" {
                let msg = res
                    .get("summary")
                    .or_else(|| res.get("reason"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("ACP agent refused prompt")
                    .to_string();
                let _ = tx.send(AgentEvent::Failed(msg));
            } else {
                let summary = res
                    .get("summary")
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string);
                let _ = tx.send(AgentEvent::Completed { summary });
            }
            saw_terminal = true;
        }
    }

    drop(stdin);
    let status = shutdown_child(&mut child).await?;
    let stderr_lines = stderr_handle.await.unwrap_or_default();

    if !saw_terminal {
        if status.success() {
            let _ = tx.send(AgentEvent::Completed { summary: None });
        } else {
            let detail = if stderr_lines.is_empty() {
                format!("{binary} ACP exited with status {status}")
            } else {
                stderr_lines.join(" | ")
            };
            emit_error_or_rate_limit(detail, None, &tx);
        }
    }

    Ok(())
}

fn build_acp_prompt_blocks(req: &AdapterRunRequest, supports_images: bool) -> Vec<Value> {
    let mut blocks = Vec::new();
    if supports_images {
        for att in &req.attachments {
            if let Some((mime_type, data)) =
                read_image_attachment_base64(att, MAX_INLINE_ADAPTER_IMAGE_BYTES)
            {
                blocks.push(json!({
                    "type": "image",
                    "data": data,
                    "mimeType": mime_type,
                }));
            }
        }
    }
    blocks.push(json!({
        "type": "text",
        "text": prompt_with_attachment_refs(&req.prompt, &req.attachments),
    }));
    blocks
}

async fn shutdown_child(
    child: &mut tokio::process::Child,
) -> anyhow::Result<std::process::ExitStatus> {
    match tokio::time::timeout(Duration::from_millis(250), child.wait()).await {
        Ok(res) => Ok(res?),
        Err(_) => {
            let _ = child.kill().await;
            Ok(child.wait().await?)
        }
    }
}

async fn write_acp_request(stdin: &mut ChildStdin, req: &AcpRequest) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(req)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

async fn write_acp_raw_response(stdin: &mut ChildStdin, payload: &Value) -> anyhow::Result<()> {
    let mut line = serde_json::to_string(payload)?;
    line.push('\n');
    stdin.write_all(line.as_bytes()).await?;
    stdin.flush().await?;
    Ok(())
}

#[allow(clippy::too_many_arguments)]
async fn wait_for_acp_response<R: tokio::io::AsyncBufRead + Unpin>(
    target_id: u64,
    reader: &mut R,
    stdin: &mut ChildStdin,
    buf: &mut Vec<u8>,
    tx: &UnboundedSender<AgentEvent>,
    broker: Option<&InteractionBroker>,
    tool_names: &mut HashMap<String, String>,
    saw_terminal: &mut bool,
) -> anyhow::Result<Option<AcpResponse>> {
    while let Some(line) = read_line_lossy(reader, buf).await? {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let Ok(msg) = serde_json::from_str::<AcpResponse>(trimmed) else {
            if is_explicit_rate_limit_line(trimmed) {
                *saw_terminal = true;
                let _ = tx.send(AgentEvent::RateLimitHit {
                    message: trimmed.to_string(),
                    retry_after_secs: parse_retry_after_secs(trimmed),
                });
            }
            continue;
        };

        // Direct response to one of our requests.
        if msg.id == Some(target_id) && msg.method.is_none() {
            return Ok(Some(msg));
        }

        // Server-to-client notification or request.
        if let Some(method) = msg.method.as_deref() {
            match method {
                "session/update" => {
                    if let Some(params) = msg.params.as_ref() {
                        for ev in parse_acp_session_update_with_names(params, tool_names) {
                            if matches!(
                                ev,
                                AgentEvent::Completed { .. }
                                    | AgentEvent::Failed(_)
                                    | AgentEvent::RateLimitHit { .. }
                            ) {
                                *saw_terminal = true;
                            }
                            let _ = tx.send(ev);
                        }
                    }
                }
                "session/request_permission" => {
                    let params = msg.params.as_ref();
                    let prompt = params
                        .and_then(|p| {
                            p.get("toolCall")
                                .and_then(|tc| tc.get("title"))
                                .or_else(|| p.get("message"))
                                .and_then(|v| v.as_str())
                        })
                        .map(ToString::to_string)
                        .unwrap_or_else(|| "ACP permission requested".to_string());
                    let detail = params.and_then(|p| {
                        let tc = p.get("toolCall")?;
                        if let Some(raw_in) = tc.get("rawInput").filter(|v| !v.is_null()) {
                            return Some(
                                serde_json::to_string_pretty(raw_in)
                                    .unwrap_or_else(|_| raw_in.to_string()),
                            );
                        }
                        tc.get("content")
                            .map(extract_text_content)
                            .filter(|s| !s.trim().is_empty())
                    });
                    let options = parse_acp_permission_options(params);

                    let outcome = if let (Some(broker), Some(srv_id)) = (broker, msg.id) {
                        let req_id = format!("acp-{srv_id}");
                        let reply = broker
                            .request(
                                req_id,
                                prompt,
                                detail,
                                options.clone(),
                                false,
                                BlockedKind::Permission,
                            )
                            .await;
                        resolve_acp_permission_outcome(reply, &options)
                    } else {
                        let _ = tx.send(AgentEvent::StateChanged(AgentState::Blocked {
                            kind: BlockedKind::Permission,
                            message: Some(prompt),
                            resume_at: None,
                        }));
                        json!({ "outcome": "cancelled" })
                    };
                    if let Some(srv_id) = msg.id {
                        let _ = write_acp_raw_response(
                            stdin,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": srv_id,
                                "result": {
                                    "outcome": outcome
                                }
                            }),
                        )
                        .await;
                    }
                }
                _ => {
                    if let Some(srv_id) = msg.id {
                        let _ = write_acp_raw_response(
                            stdin,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": srv_id,
                                "error": {
                                    "code": -32601,
                                    "message": format!("method `{method}` not supported")
                                }
                            }),
                        )
                        .await;
                    }
                }
            }
        }
    }

    Ok(None)
}

fn parse_acp_permission_options(params: Option<&Value>) -> Vec<InteractionOption> {
    let Some(arr) = params
        .and_then(|p| p.get("options"))
        .and_then(|v| v.as_array())
    else {
        return Vec::new();
    };
    arr.iter()
        .filter_map(|opt| {
            let id = opt
                .get("optionId")
                .or_else(|| opt.get("id"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())?
                .to_string();
            let label = opt
                .get("name")
                .or_else(|| opt.get("label"))
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(&id)
                .to_string();
            let description = opt
                .get("description")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            let kind = opt
                .get("kind")
                .and_then(|v| v.as_str())
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string);
            Some(InteractionOption {
                id,
                label,
                description,
                kind,
            })
        })
        .collect()
}

fn resolve_acp_permission_outcome(
    reply: Option<xqcode_proto::InteractionReply>,
    options: &[InteractionOption],
) -> Value {
    let Some(reply) = reply else {
        return json!({ "outcome": "cancelled" });
    };
    if let Some(opt_id) = reply.option_id.as_deref().filter(|s| !s.trim().is_empty()) {
        return json!({
            "outcome": "selected",
            "optionId": opt_id,
        });
    }
    match reply.approved {
        Some(true) => {
            if let Some(allow_opt) = options
                .iter()
                .find(|o| {
                    o.kind
                        .as_deref()
                        .is_some_and(|k| k.to_ascii_lowercase().starts_with("allow"))
                })
                .or_else(|| options.first())
            {
                json!({
                    "outcome": "selected",
                    "optionId": allow_opt.id,
                })
            } else {
                json!({ "outcome": "cancelled" })
            }
        }
        Some(false) | None => json!({ "outcome": "cancelled" }),
    }
}

fn acp_error_to_event(err: &AcpError) -> AgentEvent {
    let mut ctx = serde_json::Map::new();
    ctx.insert("code".to_string(), json!(err.code));
    ctx.insert("message".to_string(), json!(err.message));
    if let Some(data) = &err.data {
        ctx.insert("data".to_string(), data.clone());
        if let Some(obj) = data.as_object() {
            for (k, v) in obj {
                ctx.entry(k.clone()).or_insert_with(|| v.clone());
            }
        }
    }
    let ctx_val = Value::Object(ctx);
    let msg = format!("ACP error {}: {}", err.code, err.message);
    make_error_or_rate_limit_event(msg, Some(&ctx_val))
}

/// Pure ACP `session/update` notification params translator.
pub fn parse_acp_session_update(params: &Value) -> Vec<AgentEvent> {
    let mut names = HashMap::new();
    parse_acp_session_update_with_names(params, &mut names)
}

fn parse_acp_session_update_with_names(
    params: &Value,
    tool_names: &mut HashMap<String, String>,
) -> Vec<AgentEvent> {
    let update = params.get("update").unwrap_or(params);
    let kind = update
        .get("sessionUpdate")
        .or_else(|| update.get("type"))
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let mut events = Vec::new();
    match kind {
        "agent_message_chunk" | "message_chunk" => {
            let text = update
                .get("content")
                .or_else(|| update.get("text"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::TextDelta(text));
            }
        }
        "agent_thought_chunk" | "thought_chunk" => {
            let text = update
                .get("content")
                .or_else(|| update.get("text"))
                .map(extract_text_content)
                .unwrap_or_default();
            if !text.is_empty() {
                events.push(AgentEvent::ThoughtDelta(text));
            }
        }
        "tool_call" => {
            let name = update
                .get("title")
                .or_else(|| update.get("name"))
                .or_else(|| update.get("kind"))
                .and_then(|v| v.as_str())
                .unwrap_or("tool")
                .to_string();
            if let Some(call_id) = update.get("toolCallId").and_then(|v| v.as_str()) {
                tool_names.insert(call_id.to_string(), name.clone());
            }
            let args = update
                .get("rawInput")
                .or_else(|| update.get("input"))
                .or_else(|| update.get("args"))
                .cloned()
                .unwrap_or_else(|| json!({}));
            if let Some(steps) = parse_plan_steps_from_tool_call(&name, &args) {
                events.push(AgentEvent::PlanUpdated { steps });
            }
            events.push(AgentEvent::ToolCall { name, args });
        }
        "tool_call_update" => {
            let status = update.get("status").and_then(|v| v.as_str()).unwrap_or("");
            let is_terminal_tool = matches!(status, "completed" | "failed" | "error");
            if is_terminal_tool {
                let call_id = update.get("toolCallId").and_then(|v| v.as_str());
                let name = update
                    .get("title")
                    .or_else(|| update.get("name"))
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string)
                    .or_else(|| call_id.and_then(|id| tool_names.get(id).cloned()))
                    .unwrap_or_else(|| "tool".to_string());
                let output = update
                    .get("rawOutput")
                    .or_else(|| update.get("content"))
                    .or_else(|| update.get("output"))
                    .map(extract_text_content)
                    .unwrap_or_default();
                let is_error = matches!(status, "failed" | "error");
                events.push(AgentEvent::ToolResult {
                    name,
                    output,
                    is_error,
                    duration_ms: extract_duration_ms(update),
                });
            }
        }
        "plan" => {
            if let Some(entries) = update.get("entries").and_then(|v| v.as_array()) {
                let steps = parse_plan_steps_array(entries);
                if !steps.is_empty() {
                    events.push(AgentEvent::PlanUpdated { steps });
                }
            }
        }
        "usage_update" | "usage" => {
            let usage_val = update.get("usage").unwrap_or(update);
            events.push(AgentEvent::Usage(parse_usage_json(
                usage_val, None, None, false,
            )));
        }
        "error" => {
            let msg = update
                .get("message")
                .and_then(|v| v.as_str())
                .unwrap_or("ACP update error")
                .to_string();
            events.push(make_error_or_rate_limit_event(msg, Some(update)));
        }
        _ => {}
    }

    events
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_acp_session_updates() {
        let msg = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_message_chunk",
                "content": { "type": "text", "text": "hello acp" }
            }
        });
        assert_eq!(
            parse_acp_session_update(&msg),
            vec![AgentEvent::TextDelta("hello acp".into())]
        );

        let thought = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "agent_thought_chunk",
                "content": { "type": "text", "text": "thinking..." }
            }
        });
        assert_eq!(
            parse_acp_session_update(&thought),
            vec![AgentEvent::ThoughtDelta("thinking...".into())]
        );

        let mut names = HashMap::new();
        let tc = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call",
                "toolCallId": "tc_1",
                "title": "read_file",
                "rawInput": { "path": "Cargo.toml" }
            }
        });
        assert_eq!(
            parse_acp_session_update_with_names(&tc, &mut names),
            vec![AgentEvent::ToolCall {
                name: "read_file".into(),
                args: json!({"path": "Cargo.toml"}),
            }]
        );

        let tr = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "tool_call_update",
                "toolCallId": "tc_1",
                "status": "completed",
                "rawOutput": "file contents"
            }
        });
        assert_eq!(
            parse_acp_session_update_with_names(&tr, &mut names),
            vec![AgentEvent::ToolResult {
                name: "read_file".into(),
                output: "file contents".into(),
                is_error: false,
                duration_ms: None,
            }]
        );

        let plan_msg = json!({
            "sessionId": "s1",
            "update": {
                "sessionUpdate": "plan",
                "entries": [
                    { "content": "Inspect adapters", "priority": "high", "status": "completed" },
                    { "content": "Wire ACP permissions", "priority": "medium", "status": "in_progress" },
                    { "content": "Run tests", "status": "pending" }
                ]
            }
        });
        assert_eq!(
            parse_acp_session_update(&plan_msg),
            vec![AgentEvent::PlanUpdated {
                steps: vec![
                    xqcode_proto::PlanStep {
                        title: "Inspect adapters".into(),
                        status: xqcode_proto::PlanStepStatus::Completed,
                        priority: Some("high".into()),
                    },
                    xqcode_proto::PlanStep {
                        title: "Wire ACP permissions".into(),
                        status: xqcode_proto::PlanStepStatus::InProgress,
                        priority: Some("medium".into()),
                    },
                    xqcode_proto::PlanStep {
                        title: "Run tests".into(),
                        status: xqcode_proto::PlanStepStatus::Pending,
                        priority: None,
                    },
                ]
            }]
        );
    }

    #[tokio::test]
    async fn run_acp_turn_interactive_pauses_and_writes_selected_option_to_stdin() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake-acp-perm");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
      ;;
    *'"method":"session/new"'*)
      echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"acp_perm_1"}}'
      ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","id":99,"method":"session/request_permission","params":{"sessionId":"acp_perm_1","toolCall":{"title":"Run cargo test","rawInput":{"CommandLine":"cargo test"}},"options":[{"optionId":"allow_once","name":"Allow once","kind":"allow_once"},{"optionId":"reject_once","name":"Deny","kind":"reject_once"}]}}'
      ;;
    *'"id":99'*'"optionId":"allow_once"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp_perm_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"permission granted"}}}}'
      echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
      exit 0
      ;;
  esac
done
"#;
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let sid = xqcode_proto::new_id();
        let broker = Arc::new(InteractionBroker::new(sid, tx.clone()));
        let req = AdapterRunRequest {
            session_id: sid,
            workspace_path: dir.path().display().to_string(),
            prompt: "test".into(),
            model: None,
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };

        let broker_task = broker.clone();
        let runner = tokio::spawn(async move {
            run_acp_turn_interactive(
                script_path.to_str().unwrap(),
                &["acp"],
                req,
                tx,
                Some(broker_task),
            )
            .await
            .unwrap();
        });

        let mut saw_interaction = None;
        let mut saw_granted = false;
        while let Some(ev) = rx.recv().await {
            match ev {
                AgentEvent::InteractionRequested { interaction } => {
                    assert_eq!(interaction.prompt, "Run cargo test");
                    assert_eq!(interaction.options.len(), 2);
                    assert!(
                        interaction
                            .detail
                            .as_deref()
                            .is_some_and(|d| d.contains("cargo test"))
                    );
                    let req_id = interaction.request_id.clone();
                    saw_interaction = Some(req_id.clone());
                    assert!(broker.respond(
                        &req_id,
                        xqcode_proto::InteractionReply {
                            option_id: Some("allow_once".into()),
                            approved: Some(true),
                            text: None,
                        }
                    ));
                }
                AgentEvent::TextDelta(t) if t.contains("permission granted") => {
                    saw_granted = true;
                }
                AgentEvent::Completed { .. } => break,
                _ => {}
            }
        }

        runner.await.unwrap();
        assert!(saw_interaction.is_some());
        assert!(saw_granted);
    }

    #[tokio::test]
    async fn run_acp_turn_executes_handshake_and_streams_events() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let script_path = dir.path().join("fake-acp");
        let script = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      echo '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1}}'
      ;;
    *'"method":"session/new"'*)
      echo '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"acp_sess_1"}}'
      ;;
    *'"method":"session/prompt"'*)
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp_sess_1","update":{"sessionUpdate":"agent_thought_chunk","content":{"type":"text","text":"planning"}}}}'
      echo '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"acp_sess_1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"done"}}}}'
      echo '{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}'
      exit 0
      ;;
  esac
done
"#;
        std::fs::write(&script_path, script).unwrap();
        std::fs::set_permissions(&script_path, std::fs::Permissions::from_mode(0o755)).unwrap();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let req = AdapterRunRequest {
            session_id: xqcode_proto::new_id(),
            workspace_path: dir.path().display().to_string(),
            prompt: "hello".into(),
            model: None,
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        };

        run_acp_turn(script_path.to_str().unwrap(), &["acp"], req, tx)
            .await
            .unwrap();

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev);
        }

        assert!(events.contains(&AgentEvent::SessionToken("acp_sess_1".into())));
        assert!(events.contains(&AgentEvent::ThoughtDelta("planning".into())));
        assert!(events.contains(&AgentEvent::TextDelta("done".into())));
        assert!(events.contains(&AgentEvent::Completed { summary: None }));
    }
}
