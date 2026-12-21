use crate::acp_client::run_acp_turn_interactive;
use crate::{AdapterRunRequest, AgentAdapter, AgentEvent, InteractionBroker};
use async_trait::async_trait;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::AgentKind;

#[derive(Debug, Clone)]
pub struct OpenCodeAdapter {
    binary: String,
}

impl Default for OpenCodeAdapter {
    fn default() -> Self {
        Self::new()
    }
}

impl OpenCodeAdapter {
    pub fn new() -> Self {
        Self {
            binary: "opencode".to_string(),
        }
    }

    pub fn with_binary(binary: impl Into<String>) -> Self {
        Self {
            binary: binary.into(),
        }
    }
}

#[async_trait]
impl AgentAdapter for OpenCodeAdapter {
    fn kind(&self) -> AgentKind {
        AgentKind::OpenCode
    }

    fn binary_name(&self) -> &'static str {
        "opencode"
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
        run_acp_turn_interactive(&self.binary, &["acp"], req, tx, None).await
    }

    async fn run_turn_interactive(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
        interaction_broker: Option<Arc<InteractionBroker>>,
    ) -> anyhow::Result<()> {
        run_acp_turn_interactive(&self.binary, &["acp"], req, tx, interaction_broker).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn opencode_interactive_command_matches_spec() {
        let adapter = OpenCodeAdapter::new();
        assert_eq!(adapter.kind(), AgentKind::OpenCode);
        assert_eq!(adapter.binary_name(), "opencode");
        assert_eq!(adapter.interactive_command("/repo", None), vec!["opencode"]);
        assert_eq!(
            adapter.interactive_command("/repo", Some("anthropic/claude-sonnet-4")),
            vec!["opencode", "--model", "anthropic/claude-sonnet-4"]
        );
    }
}
