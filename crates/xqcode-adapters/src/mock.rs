use crate::{AdapterRunRequest, AgentAdapter, AgentEvent, InteractionBroker};
use async_trait::async_trait;
use serde_json::json;
use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, InteractionOption, PlanStep, PlanStepStatus, SessionId,
    UsageTelemetry,
};

/// Deterministic scriptable adapter for headless E2E and daemon tests.
#[derive(Debug, Default)]
pub struct MockAdapter {
    call_counts: Mutex<HashMap<SessionId, u32>>,
}

impl MockAdapter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn call_count(&self, session_id: SessionId) -> u32 {
        let guard = self.call_counts.lock().unwrap_or_else(|e| e.into_inner());
        guard.get(&session_id).copied().unwrap_or(0)
    }

    pub fn reset_session(&self, session_id: SessionId) {
        let mut guard = self.call_counts.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&session_id);
    }
}

#[async_trait]
impl AgentAdapter for MockAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::Mock
    }

    fn binary_name(&self) -> &'static str {
        "mock"
    }

    fn interactive_command(&self, _workspace: &str, _model: Option<&str>) -> Vec<String> {
        vec!["mock".to_string()]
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
        let attempt = {
            let mut guard = self.call_counts.lock().unwrap_or_else(|e| e.into_inner());
            let entry = guard.entry(req.session_id).or_insert(0);
            *entry += 1;
            *entry
        };

        if let Some(secs) = parse_simulate_429(&req.prompt)
            && attempt == 1
        {
            let secs_display = format_secs(secs);
            let _ = tx.send(AgentEvent::RateLimitHit {
                message: format!("HTTP 429 Too Many Requests; Retry-After: {secs_display}"),
                retry_after_secs: Some(secs),
            });
            return Ok(());
        }

        if req.prompt.contains("[SIMULATE_BLOCKED]") {
            let _ = tx.send(AgentEvent::StateChanged(AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: Some("Approve mock tool execution?".to_string()),
                resume_at: None,
            }));
            return Ok(());
        }

        if req.prompt.contains("[SIMULATE_OPTIONS]") {
            let options = vec![
                InteractionOption {
                    id: "allow_once".to_string(),
                    label: "Allow once".to_string(),
                    description: Some("Run the requested command once".to_string()),
                    kind: Some("allow_once".to_string()),
                },
                InteractionOption {
                    id: "allow_always".to_string(),
                    label: "Allow always".to_string(),
                    description: Some("Trust this command for the session".to_string()),
                    kind: Some("allow_always".to_string()),
                },
                InteractionOption {
                    id: "deny".to_string(),
                    label: "Deny".to_string(),
                    description: Some("Cancel the tool call".to_string()),
                    kind: Some("reject_once".to_string()),
                },
            ];
            let chosen = if let Some(broker) = interaction_broker {
                broker
                    .request(
                        format!("mock-opt-{}", req.session_id),
                        "Allow mock command `cargo test --workspace`?".to_string(),
                        Some("{\"CommandLine\": \"cargo test --workspace\"}".to_string()),
                        options,
                        true,
                        BlockedKind::Permission,
                    )
                    .await
                    .and_then(|r| r.option_id.or(r.text))
                    .unwrap_or_else(|| "cancelled".to_string())
            } else {
                let _ = tx.send(AgentEvent::StateChanged(AgentState::Blocked {
                    kind: BlockedKind::Permission,
                    message: Some("Allow mock command `cargo test --workspace`?".to_string()),
                    resume_at: None,
                }));
                return Ok(());
            };
            let _ = tx.send(AgentEvent::PlanUpdated {
                steps: vec![
                    PlanStep {
                        title: "Request permission".to_string(),
                        status: PlanStepStatus::Completed,
                        priority: None,
                    },
                    PlanStep {
                        title: format!("Apply choice: {chosen}"),
                        status: PlanStepStatus::Completed,
                        priority: None,
                    },
                ],
            });
            let _ = tx.send(AgentEvent::TextDelta(format!(
                "Received interactive response: `{chosen}`."
            )));
            let _ = tx.send(AgentEvent::Completed {
                summary: Some(format!("Interactive turn completed with `{chosen}`.")),
            });
            return Ok(());
        }

        if req.prompt.contains("[SIMULATE_PLAN]") {
            let _ = tx.send(AgentEvent::PlanUpdated {
                steps: vec![
                    PlanStep {
                        title: "Inspect workspace".to_string(),
                        status: PlanStepStatus::Completed,
                        priority: Some("high".to_string()),
                    },
                    PlanStep {
                        title: "Apply implementation".to_string(),
                        status: PlanStepStatus::InProgress,
                        priority: Some("high".to_string()),
                    },
                    PlanStep {
                        title: "Run verification suite".to_string(),
                        status: PlanStepStatus::Pending,
                        priority: None,
                    },
                ],
            });
        }

        let _ = tx.send(AgentEvent::ThoughtDelta(
            "Reviewing workspace context and planning mock execution.".to_string(),
        ));
        let _ = tx.send(AgentEvent::ToolCall {
            name: "read_file".to_string(),
            args: json!({
                "path": "README.md",
                "workspace": req.workspace_path,
            }),
        });
        let _ = tx.send(AgentEvent::ToolResult {
            name: "read_file".to_string(),
            output: "Mock file read ok".to_string(),
            is_error: false,
            duration_ms: Some(120),
        });
        let _ = tx.send(AgentEvent::TextDelta(format!(
            "Mock response (attempt {attempt}): "
        )));
        let _ = tx.send(AgentEvent::TextDelta(format!(
            "completed task for prompt `{}`.",
            summarize_prompt(&req.prompt)
        )));
        if !req.attachments.is_empty() {
            let summary = req
                .attachments
                .iter()
                .map(|att| format!("{} ({}, {} B)", att.name, att.mime_type, att.size_bytes))
                .collect::<Vec<_>>()
                .join(", ");
            let _ = tx.send(AgentEvent::TextDelta(format!(
                "\nReceived {} attachment(s): {summary}",
                req.attachments.len()
            )));
        }
        let _ = tx.send(AgentEvent::Usage(UsageTelemetry {
            input_tokens: 128,
            output_tokens: 42,
            context_used: 170,
            context_limit: 200_000,
            estimated_cost_usd: 0.0009,
            quota_remaining_pct: Some(99.0),
            rate_limit_resets_at: None,
        }));
        let _ = tx.send(AgentEvent::Completed {
            summary: Some(format!("Mock turn completed (attempt {attempt}).")),
        });

        Ok(())
    }
}

fn parse_simulate_429(prompt: &str) -> Option<f64> {
    if let Some(idx) = prompt.find("[SIMULATE_429:") {
        let rest = &prompt[idx + "[SIMULATE_429:".len()..];
        if let Some(end) = rest.find(']') {
            let num_str = rest[..end].trim();
            if let Ok(secs) = num_str.parse::<f64>()
                && secs.is_finite()
                && secs >= 0.0
            {
                return Some(secs);
            }
            return Some(1.0);
        }
    }
    if prompt.contains("[SIMULATE_429]") {
        return Some(1.0);
    }
    None
}

fn format_secs(secs: f64) -> String {
    if secs.fract() == 0.0 && secs >= 0.0 && secs <= u64::MAX as f64 {
        format!("{}", secs as u64)
    } else {
        format!("{secs}")
    }
}

fn summarize_prompt(prompt: &str) -> String {
    let cleaned: String = prompt
        .replace("[SIMULATE_429]", "")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    for (count, (idx, _)) in cleaned.char_indices().enumerate() {
        if count == 80 {
            return format!("{}...", cleaned[..idx].trim_end());
        }
    }
    cleaned
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::sync::mpsc::unbounded_channel;
    use xqcode_proto::new_id;

    fn make_req(session_id: SessionId, prompt: &str) -> AdapterRunRequest {
        AdapterRunRequest {
            session_id,
            workspace_path: "/tmp/workspace".into(),
            prompt: prompt.into(),
            model: None,
            resume_token: None,
            attachments: vec![],
            extra_env: vec![],
        }
    }

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[tokio::test]
    async fn simulates_429_on_first_call_and_recovers_on_second_call() {
        let adapter = MockAdapter::new();
        let sid = new_id();

        // First call -> RateLimitHit
        let (tx1, mut rx1) = unbounded_channel();
        adapter
            .run_turn(make_req(sid, "[SIMULATE_429:0.25] fix bug"), tx1)
            .await
            .unwrap();
        let ev1 = drain(&mut rx1);
        assert_eq!(
            ev1,
            vec![AgentEvent::RateLimitHit {
                message: "HTTP 429 Too Many Requests; Retry-After: 0.25".into(),
                retry_after_secs: Some(0.25),
            }]
        );
        assert_eq!(adapter.call_count(sid), 1);

        // Second call for same session_id -> succeeds with streamed text + Usage + Completed
        let (tx2, mut rx2) = unbounded_channel();
        adapter
            .run_turn(make_req(sid, "[SIMULATE_429:0.25] fix bug"), tx2)
            .await
            .unwrap();
        let ev2 = drain(&mut rx2);
        assert!(ev2.iter().any(|e| matches!(e, AgentEvent::TextDelta(_))));
        assert!(ev2.iter().any(|e| matches!(e, AgentEvent::Usage(_))));
        assert!(
            ev2.iter()
                .any(|e| matches!(e, AgentEvent::Completed { .. }))
        );
        assert!(
            !ev2.iter()
                .any(|e| matches!(e, AgentEvent::RateLimitHit { .. }))
        );
        assert_eq!(adapter.call_count(sid), 2);
    }

    #[tokio::test]
    async fn simulates_429_default_secs_and_blocked_permission() {
        let adapter = MockAdapter::new();

        let sid_rl = new_id();
        let (tx1, mut rx1) = unbounded_channel();
        adapter
            .run_turn(make_req(sid_rl, "[SIMULATE_429] hello"), tx1)
            .await
            .unwrap();
        assert_eq!(
            drain(&mut rx1),
            vec![AgentEvent::RateLimitHit {
                message: "HTTP 429 Too Many Requests; Retry-After: 1".into(),
                retry_after_secs: Some(1.0),
            }]
        );

        let sid_blk = new_id();
        let (tx2, mut rx2) = unbounded_channel();
        adapter
            .run_turn(make_req(sid_blk, "please [SIMULATE_BLOCKED] now"), tx2)
            .await
            .unwrap();
        assert_eq!(
            drain(&mut rx2),
            vec![AgentEvent::StateChanged(AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: Some("Approve mock tool execution?".into()),
                resume_at: None,
            })]
        );
    }

    #[tokio::test]
    async fn normal_turn_streams_thought_tool_text_usage_and_completed() {
        let adapter = MockAdapter::new();
        let sid = new_id();
        let (tx, mut rx) = unbounded_channel();
        adapter
            .run_turn(make_req(sid, "implement feature"), tx)
            .await
            .unwrap();

        let events = drain(&mut rx);
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ThoughtDelta(_)))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolCall { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, AgentEvent::ToolResult { .. }))
        );
        assert!(events.iter().any(|e| matches!(e, AgentEvent::TextDelta(_))));
        assert!(events.iter().any(|e| matches!(e, AgentEvent::Usage(_))));
        assert!(matches!(events.last(), Some(AgentEvent::Completed { .. })));
    }
}
