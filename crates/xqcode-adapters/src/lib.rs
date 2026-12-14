pub mod acp_client;
pub mod agy;
pub mod claude;
pub mod codex;
mod common;
pub mod discovery;
pub mod handoff;
pub mod mock;
pub mod opencode;
pub mod pi;

pub use acp_client::{parse_acp_session_update, run_acp_turn};
pub use agy::{AgyAdapter, parse_agy_output_line};
pub use claude::{ClaudeAdapter, parse_claude_ndjson_line};
pub use codex::{CodexAdapter, parse_codex_ndjson_line};
pub use discovery::{
    discover_providers_fast, discover_providers_live, discover_providers_with_versions,
    find_binary_in_path,
};
pub use handoff::build_handoff_packet;
pub use mock::MockAdapter;
pub use opencode::OpenCodeAdapter;
pub use pi::{PiAdapter, parse_pi_rpc_line};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{AgentKind, AgentState, ProviderStatus, SessionId, UsageTelemetry};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRunRequest {
    pub session_id: SessionId,
    pub workspace_path: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    #[serde(default)]
    pub extra_env: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentEvent {
    TextDelta(String),
    ThoughtDelta(String),
    ToolCall {
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
    },
    Usage(UsageTelemetry),
    StateChanged(AgentState),
    RateLimitHit {
        message: String,
        retry_after_secs: Option<f64>,
    },
    SessionToken(String),
    Completed {
        summary: Option<String>,
    },
    Failed(String),
}

#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn kind(&self) -> AgentKind;
    fn binary_name(&self) -> &'static str;
    fn interactive_command(&self, workspace: &str, model: Option<&str>) -> Vec<String>;
    async fn run_turn(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
    ) -> anyhow::Result<()>;
}

/// Registry holding all 5 equal first-class coding harnesses (`Agy`, `Claude`, `Codex`, `Pi`,
/// `OpenCode`) plus `Mock`.
#[derive(Clone)]
pub struct AdapterRegistry {
    adapters: HashMap<AgentKind, Arc<dyn AgentAdapter>>,
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AdapterRegistry {
    pub fn new() -> Self {
        let mut adapters: HashMap<AgentKind, Arc<dyn AgentAdapter>> = HashMap::new();
        let all: [Arc<dyn AgentAdapter>; 6] = [
            Arc::new(AgyAdapter::new()),
            Arc::new(ClaudeAdapter::new()),
            Arc::new(CodexAdapter::new()),
            Arc::new(PiAdapter::new()),
            Arc::new(OpenCodeAdapter::new()),
            Arc::new(MockAdapter::new()),
        ];
        for adapter in all {
            adapters.insert(adapter.kind(), adapter);
        }
        Self { adapters }
    }

    pub fn get(&self, kind: AgentKind) -> Option<Arc<dyn AgentAdapter>> {
        self.adapters.get(&kind).cloned()
    }

    pub fn discover_providers(&self) -> Vec<ProviderStatus> {
        discovery::discover_providers_fast()
    }

    pub async fn discover_providers_with_versions(&self) -> Vec<ProviderStatus> {
        discovery::discover_providers_with_versions().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tokio::sync::mpsc::unbounded_channel;
    use xqcode_proto::new_id;

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[test]
    fn registry_contains_all_five_coding_harnesses_plus_mock() {
        let reg = AdapterRegistry::new();
        for kind in [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
            AgentKind::Mock,
        ] {
            let adapter = reg.get(kind).expect("adapter should be registered");
            assert_eq!(adapter.kind(), kind);
            assert_eq!(adapter.binary_name(), kind.as_str());
            let cmd = adapter.interactive_command("/tmp", None);
            assert_eq!(cmd.first().map(String::as_str), Some(kind.as_str()));
        }
        assert!(reg.get(AgentKind::Shell).is_none());

        let providers = reg.discover_providers();
        assert_eq!(providers.len(), 5);
    }

    #[cfg(unix)]
    fn write_exec_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_codex_agy_and_pi_adapters_stream_end_to_end_via_fake_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().display().to_string();

        // 1. Fake Claude
        let claude_bin = write_exec_script(
            dir.path(),
            "fake-claude",
            r#"#!/bin/sh
echo '{"type":"system","subtype":"init","session_id":"c_tok_1"}'
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"step 1"},{"type":"text","text":"hello from claude"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"c_tok_1","total_cost_usd":0.01,"usage":{"input_tokens":10,"output_tokens":5}}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        ClaudeAdapter::with_binary(&claude_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::SessionToken("c_tok_1".into())));
        assert!(evs.contains(&AgentEvent::ThoughtDelta("step 1".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("hello from claude".into())));
        assert!(evs.contains(&AgentEvent::Completed {
            summary: Some("done".into())
        }));

        // 2. Fake Codex
        let codex_bin = write_exec_script(
            dir.path(),
            "fake-codex",
            r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"th_1"}'
echo '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"codex ok"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":8}}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        CodexAdapter::with_binary(&codex_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::SessionToken("th_1".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("codex ok".into())));
        assert!(evs.contains(&AgentEvent::Completed { summary: None }));

        // 3. Fake Agy (plain text fallback + exit 0)
        let agy_bin = write_exec_script(
            dir.path(),
            "fake-agy",
            "#!/bin/sh\necho 'line one'\necho 'line two'\n",
        );
        let (tx, mut rx) = unbounded_channel();
        AgyAdapter::with_binary(&agy_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::TextDelta("line one\n".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("line two\n".into())));
        assert!(evs.contains(&AgentEvent::Completed { summary: None }));

        // 4. Fake Pi RPC (reads stdin prompt line, writes RPC events)
        let pi_bin = write_exec_script(
            dir.path(),
            "fake-pi",
            r#"#!/bin/sh
IFS= read -r _cmd
echo '{"type":"response","command":"prompt","success":true}'
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pi ok"}}'
echo '{"type":"agent_end","messages":[{"role":"assistant","content":[{"type":"text","text":"pi ok"}]}]}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        PiAdapter::with_binary(&pi_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws,
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::TextDelta("pi ok".into())));
        assert!(evs.contains(&AgentEvent::Completed {
            summary: Some("pi ok".into())
        }));
    }
}
