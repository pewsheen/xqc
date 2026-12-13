use std::sync::Arc;
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, DaemonRequest, OscEvent, OscStreamParser, QuotaPolicy, RpcEnvelope,
    SessionInfo, SessionMode,
};

uniffi::setup_scaffolding!();

/// Mobile-optimized session summary for SwiftUI and Jetpack Compose Attention Inbox views.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileSessionSummary {
    pub id: String,
    pub label: String,
    pub mode: String,
    pub agent: String,
    pub state_badge: String,
    pub inbox_priority: u8,
    pub workspace_path: String,
    pub host: String,
    pub context_fill_pct: f32,
    pub estimated_cost_usd: f64,
    pub blocked_message: Option<String>,
}

/// Mobile-friendly representation of an OSC 7501/7577/7 PTY stream event.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileOscUpdate {
    pub kind: String,
    pub badge: String,
    pub detail: String,
}

/// Errors exposed across the UniFFI boundary to iOS (Swift) and Android (Kotlin).
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum MobileFfiError {
    #[error("JSON error: {message}")]
    Json { message: String },
    #[error("invalid session id: {message}")]
    InvalidSessionId { message: String },
    #[error("unknown agent kind: {agent}")]
    InvalidAgent { agent: String },
    #[error("invalid input: {message}")]
    InvalidInput { message: String },
}

impl From<serde_json::Error> for MobileFfiError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json {
            message: err.to_string(),
        }
    }
}

/// Stateless FFI bridge for xQcode mobile clients (SwiftUI / Jetpack Compose).
#[derive(Debug, Default, uniffi::Object)]
pub struct XqcodeMobileBridge;

#[uniffi::export]
impl XqcodeMobileBridge {
    /// Construct a new mobile bridge instance.
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }

    /// Parse `Vec<SessionInfo>` JSON from `xqcd`, sort by Attention Inbox priority
    /// (`Blocked` -> `Error` -> `Working` -> `Done` -> `Idle`) then `updated_at` descending,
    /// and return mobile-ready summaries.
    pub fn sort_attention_inbox(
        &self,
        sessions_json: String,
    ) -> Result<Vec<MobileSessionSummary>, MobileFfiError> {
        let mut sessions: Vec<SessionInfo> = serde_json::from_str(&sessions_json)?;
        sessions.sort_by(|a, b| {
            a.state
                .inbox_priority()
                .cmp(&b.state.inbox_priority())
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });

        Ok(sessions
            .into_iter()
            .map(session_to_mobile_summary)
            .collect())
    }

    /// Inspect raw PTY bytes for OSC 7501 (status), OSC 7577 (resume), and OSC 7 (cwd) events.
    pub fn parse_pty_osc(&self, raw_bytes: Vec<u8>) -> Vec<MobileOscUpdate> {
        let mut parser = OscStreamParser::new();
        parser
            .feed(&raw_bytes)
            .into_iter()
            .map(osc_event_to_mobile_update)
            .collect()
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::CreateSession`.
    pub fn build_create_session_rpc(
        &self,
        req_id: u64,
        label: String,
        workspace_path: String,
        is_terminal: bool,
        agent: String,
    ) -> Result<String, MobileFfiError> {
        if workspace_path.trim().is_empty() {
            return Err(MobileFfiError::InvalidInput {
                message: "workspace_path cannot be empty".to_string(),
            });
        }

        let parsed_agent = parse_agent_kind(&agent)?;
        let clean_label = (!label.trim().is_empty()).then_some(label);
        let mode = if is_terminal {
            SessionMode::Terminal
        } else {
            SessionMode::Gui
        };

        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::CreateSession {
                label: clean_label,
                workspace_path,
                mode,
                agent: parsed_agent,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::default(),
                cols: None,
                rows: None,
            },
        };

        Ok(serde_json::to_string(&envelope)?)
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::SendPrompt`.
    pub fn build_send_prompt_rpc(
        &self,
        req_id: u64,
        session_id: String,
        prompt: String,
    ) -> Result<String, MobileFfiError> {
        let session_id = parse_session_id(&session_id)?;
        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::SendPrompt { session_id, prompt },
        };

        Ok(serde_json::to_string(&envelope)?)
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::ApproveAction`.
    pub fn build_approve_action_rpc(
        &self,
        req_id: u64,
        session_id: String,
        approved: bool,
    ) -> Result<String, MobileFfiError> {
        let session_id = parse_session_id(&session_id)?;
        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::ApproveAction {
                session_id,
                approved,
                note: None,
            },
        };

        Ok(serde_json::to_string(&envelope)?)
    }
}

fn session_to_mobile_summary(session: SessionInfo) -> MobileSessionSummary {
    let mode = match session.mode {
        SessionMode::Gui => "gui",
        SessionMode::Terminal => "terminal",
    }
    .to_string();

    let blocked_message = match &session.state {
        AgentState::Blocked { message, .. } => message.clone(),
        _ => None,
    };

    MobileSessionSummary {
        id: session.id.to_string(),
        label: session.label,
        mode,
        agent: session.agent.as_str().to_string(),
        state_badge: session.state.badge().to_string(),
        inbox_priority: session.state.inbox_priority(),
        workspace_path: session.workspace_path,
        host: session.host,
        context_fill_pct: session.telemetry.context_fill_ratio() * 100.0,
        estimated_cost_usd: session.telemetry.estimated_cost_usd,
        blocked_message,
    }
}

fn osc_event_to_mobile_update(event: OscEvent) -> MobileOscUpdate {
    match event {
        OscEvent::ProgramStatus(state) => {
            let badge = state.badge().to_string();
            let detail = match state {
                AgentState::Idle => String::new(),
                AgentState::Working { progress, message } => match (message, progress) {
                    (Some(m), Some(p)) => format!("{m} ({p}%)"),
                    (Some(m), None) => m,
                    (None, Some(p)) => format!("{p}%"),
                    (None, None) => String::new(),
                },
                AgentState::Blocked { kind, message, .. } => {
                    message.unwrap_or_else(|| format!("{kind:?}").to_ascii_lowercase())
                }
                AgentState::Done { summary } => summary.unwrap_or_default(),
                AgentState::Error { message } => message,
            };

            MobileOscUpdate {
                kind: "status".to_string(),
                badge,
                detail,
            }
        }
        OscEvent::ProgramResume(resume) => MobileOscUpdate {
            kind: "resume".to_string(),
            badge: "resume".to_string(),
            detail: resume.command,
        },
        OscEvent::CwdChanged(cwd) => MobileOscUpdate {
            kind: "cwd".to_string(),
            badge: "cwd".to_string(),
            detail: cwd,
        },
        OscEvent::TitleChanged(title) => MobileOscUpdate {
            kind: "title".to_string(),
            badge: "title".to_string(),
            detail: title,
        },
    }
}

fn parse_session_id(raw: &str) -> Result<Uuid, MobileFfiError> {
    Uuid::parse_str(raw.trim()).map_err(|err| MobileFfiError::InvalidSessionId {
        message: err.to_string(),
    })
}

fn parse_agent_kind(raw: &str) -> Result<AgentKind, MobileFfiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Ok(AgentKind::Agy),
        "claude" | "claude_code" | "claude-code" => Ok(AgentKind::Claude),
        "codex" => Ok(AgentKind::Codex),
        "pi" => Ok(AgentKind::Pi),
        "opencode" | "open_code" | "open-code" => Ok(AgentKind::OpenCode),
        "shell" | "sh" | "bash" | "zsh" => Ok(AgentKind::Shell),
        "mock" => Ok(AgentKind::Mock),
        _ => Err(MobileFfiError::InvalidAgent {
            agent: raw.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use xqcode_proto::encode_osc_7501;

    fn sample_session_json(
        id: &str,
        label: &str,
        mode: &str,
        agent: &str,
        state: serde_json::Value,
        updated_at: &str,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "label": label,
            "workspace_path": "/workspace/xqc",
            "host": "macbook.local",
            "mode": mode,
            "agent": agent,
            "state": state,
            "telemetry": {
                "input_tokens": 1200,
                "output_tokens": 300,
                "context_used": 50000,
                "context_limit": 200000,
                "estimated_cost_usd": 0.42
            },
            "created_at": "2026-12-13T00:00:00Z",
            "updated_at": updated_at
        })
    }

    #[test]
    fn sorts_attention_inbox_by_priority_then_updated_at_desc() {
        let bridge = XqcodeMobileBridge::new();
        let sessions = json!([
            sample_session_json(
                "01950000-0000-7000-8000-000000000001",
                "idle-session",
                "terminal",
                "shell",
                json!({"state": "idle"}),
                "2026-12-13T05:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000002",
                "done-session",
                "gui",
                "codex",
                json!({"state": "done", "summary": "all tests passed"}),
                "2026-12-13T04:30:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000003",
                "working-older",
                "gui",
                "agy",
                json!({"state": "working", "progress": 30, "message": "indexing"}),
                "2026-12-13T04:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000004",
                "working-newer",
                "terminal",
                "pi",
                json!({"state": "working", "progress": 80, "message": "compiling"}),
                "2026-12-13T04:50:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000005",
                "error-session",
                "gui",
                "opencode",
                json!({"state": "error", "message": "daemon disconnected"}),
                "2026-12-13T03:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000006",
                "blocked-older",
                "gui",
                "claude",
                json!({"state": "blocked", "kind": "quota_limit", "message": "429 retry"}),
                "2026-12-13T02:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000007",
                "blocked-newer",
                "terminal",
                "claude",
                json!({"state": "blocked", "kind": "permission", "message": "Allow cargo test?"}),
                "2026-12-13T05:10:00Z"
            )
        ]);

        let sorted = bridge
            .sort_attention_inbox(sessions.to_string())
            .expect("valid sessions JSON should parse and sort");

        let labels: Vec<&str> = sorted.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "blocked-newer",
                "blocked-older",
                "error-session",
                "working-newer",
                "working-older",
                "done-session",
                "idle-session",
            ]
        );

        let top = &sorted[0];
        assert_eq!(top.id, "01950000-0000-7000-8000-000000000007");
        assert_eq!(top.mode, "terminal");
        assert_eq!(top.agent, "claude");
        assert_eq!(top.state_badge, "blocked");
        assert_eq!(top.inbox_priority, 0);
        assert_eq!(top.workspace_path, "/workspace/xqc");
        assert_eq!(top.host, "macbook.local");
        assert!((top.context_fill_pct - 25.0).abs() < f32::EPSILON);
        assert!((top.estimated_cost_usd - 0.42).abs() < f64::EPSILON);
        assert_eq!(top.blocked_message.as_deref(), Some("Allow cargo test?"));

        assert_eq!(sorted[1].state_badge, "quota_wait");
        assert_eq!(sorted[1].blocked_message.as_deref(), Some("429 retry"));
        assert_eq!(sorted[2].inbox_priority, 1);
        assert_eq!(sorted[2].blocked_message, None);
        assert_eq!(sorted[3].inbox_priority, 2);
        assert_eq!(sorted[5].inbox_priority, 3);
        assert_eq!(sorted[6].inbox_priority, 4);
    }

    #[test]
    fn sort_attention_inbox_rejects_invalid_json() {
        let bridge = XqcodeMobileBridge::new();
        let err = bridge
            .sort_attention_inbox("{not valid json".to_string())
            .unwrap_err();
        assert!(matches!(err, MobileFfiError::Json { .. }));
    }

    #[test]
    fn parses_pty_osc_7501_7577_and_7() {
        let bridge = XqcodeMobileBridge::new();
        let encoded_working = encode_osc_7501(&AgentState::Working {
            progress: Some(64),
            message: Some("compiling".to_string()),
        });
        let raw = format!(
            "hello{encoded_working}\x1b]7501;state=blocked;kind=permission;msg=Allow write?\x1b\\\x1b]7;file://mac.local/Users/dev/my%20repo\x07\x1b]7577;cmd=claude --resume r1;pid=42\x1b\\\x1b]7501;state=done;msg=ready\x07\x1b]7501;state=error;msg=failed\x07\x1b]7501;state=idle\x07"
        );

        let updates = bridge.parse_pty_osc(raw.into_bytes());
        assert_eq!(
            updates,
            vec![
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "working".to_string(),
                    detail: "compiling (64%)".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "blocked".to_string(),
                    detail: "Allow write?".to_string(),
                },
                MobileOscUpdate {
                    kind: "cwd".to_string(),
                    badge: "cwd".to_string(),
                    detail: "/Users/dev/my repo".to_string(),
                },
                MobileOscUpdate {
                    kind: "resume".to_string(),
                    badge: "resume".to_string(),
                    detail: "claude --resume r1".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "done".to_string(),
                    detail: "ready".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "error".to_string(),
                    detail: "failed".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "idle".to_string(),
                    detail: String::new(),
                },
            ]
        );
    }

    #[test]
    fn builds_valid_create_session_rpc_json() {
        let bridge = XqcodeMobileBridge::new();
        let rpc_json = bridge
            .build_create_session_rpc(
                7,
                "Fix mobile FFI".to_string(),
                "/Users/dev/xqc".to_string(),
                true,
                "claude".to_string(),
            )
            .expect("valid create session RPC");

        let envelope: RpcEnvelope = serde_json::from_str(&rpc_json).expect("valid RpcEnvelope");
        assert_eq!(envelope.id, 7);
        match envelope.request {
            DaemonRequest::CreateSession {
                label,
                workspace_path,
                mode,
                agent,
                ..
            } => {
                assert_eq!(label.as_deref(), Some("Fix mobile FFI"));
                assert_eq!(workspace_path, "/Users/dev/xqc");
                assert_eq!(mode, SessionMode::Terminal);
                assert_eq!(agent, AgentKind::Claude);
            }
            other => panic!("unexpected request variant: {other:?}"),
        }

        let gui_json = bridge
            .build_create_session_rpc(
                8,
                "   ".to_string(),
                "/Users/dev/xqc".to_string(),
                false,
                "agy".to_string(),
            )
            .expect("valid GUI create session RPC");
        let gui_env: RpcEnvelope = serde_json::from_str(&gui_json).unwrap();
        assert!(matches!(
            gui_env.request,
            DaemonRequest::CreateSession {
                label: None,
                mode: SessionMode::Gui,
                agent: AgentKind::Agy,
                ..
            }
        ));

        let bad_agent = bridge
            .build_create_session_rpc(
                9,
                "bad".to_string(),
                "/repo".to_string(),
                false,
                "unknown-agent".to_string(),
            )
            .unwrap_err();
        assert!(matches!(bad_agent, MobileFfiError::InvalidAgent { .. }));

        let bad_workspace = bridge
            .build_create_session_rpc(
                10,
                "bad".to_string(),
                "   ".to_string(),
                false,
                "claude".to_string(),
            )
            .unwrap_err();
        assert!(matches!(bad_workspace, MobileFfiError::InvalidInput { .. }));
    }

    #[test]
    fn builds_valid_send_prompt_and_approve_action_rpc_json() {
        let bridge = XqcodeMobileBridge::new();
        let sid = "01950000-0000-7000-8000-000000000099";

        let prompt_json = bridge
            .build_send_prompt_rpc(11, sid.to_string(), "Run full suite".to_string())
            .expect("valid send_prompt RPC");
        let prompt_env: RpcEnvelope = serde_json::from_str(&prompt_json).unwrap();
        assert_eq!(prompt_env.id, 11);
        assert_eq!(
            prompt_env.request,
            DaemonRequest::SendPrompt {
                session_id: Uuid::parse_str(sid).unwrap(),
                prompt: "Run full suite".to_string(),
            }
        );

        let approve_json = bridge
            .build_approve_action_rpc(12, sid.to_string(), true)
            .expect("valid approve_action RPC");
        let approve_env: RpcEnvelope = serde_json::from_str(&approve_json).unwrap();
        assert_eq!(approve_env.id, 12);
        assert_eq!(
            approve_env.request,
            DaemonRequest::ApproveAction {
                session_id: Uuid::parse_str(sid).unwrap(),
                approved: true,
                note: None,
            }
        );

        let bad_sid = bridge
            .build_send_prompt_rpc(13, "not-a-uuid".to_string(), "hi".to_string())
            .unwrap_err();
        assert!(matches!(bad_sid, MobileFfiError::InvalidSessionId { .. }));

        let bad_approve_sid = bridge
            .build_approve_action_rpc(14, "bad".to_string(), false)
            .unwrap_err();
        assert!(matches!(
            bad_approve_sid,
            MobileFfiError::InvalidSessionId { .. }
        ));
    }
}
