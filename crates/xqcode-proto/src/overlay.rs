use crate::session::SessionId;
use serde::{Deserialize, Serialize};

/// Explicit, versioned lifecycle interception points exposed to overlay plugins.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OverlayHookPoint {
    SessionBeforeCreate,
    SessionAfterCreate,
    PromptBeforeDispatch,
    ModelBeforeRoute,
    ToolBeforeExecute,
    ToolAfterExecute,
    SwarmBeforeSpawn,
    SwarmBeforeMerge,
    PtyOnOutput,
    OscOnStatus,
    SessionBeforeStop,
    ArtifactBeforeRender,
}

/// Structured verdict returned by an overlay plugin controlling whether and how core code proceeds.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
#[serde(tag = "verdict", rename_all = "snake_case")]
pub enum OverlayVerdict {
    /// Proceed untouched to the next overlay or core implementation.
    #[default]
    Continue,
    /// Rewrite the operation payload and continue down the pipeline.
    Modify { payload: serde_json::Value },
    /// Skip core execution entirely and return `result`.
    ShortCircuit { result: serde_json::Value },
    /// Hard-block the operation with a human/agent-readable reason.
    Deny { reason: String },
    /// Pause and surface an approval card in the Attention Inbox.
    AskUser { prompt: String },
    /// Re-enter the execution loop (e.g., on `SessionBeforeStop` until invariants pass).
    ForceContinue {
        reason: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        inject: Option<serde_json::Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct OverlayContext {
    pub hook_point: OverlayHookPoint,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    pub payload: serde_json::Value,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PluginRuntimeKind {
    Wasm,
    CommandHook,
    JsonRpcSidecar,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FailurePolicy {
    #[default]
    FailOpen,
    FailClosed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum UiContribution {
    SidebarPanel {
        id: String,
        title: String,
    },
    ArtifactViewer {
        id: String,
        mime_glob: String,
    },
    StatusGauge {
        id: String,
        label: String,
    },
    Command {
        id: String,
        title: String,
        shortcut: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PluginManifest {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub description: String,
    pub runtime: PluginRuntimeKind,
    pub entrypoint: String,
    #[serde(default)]
    pub hooks: Vec<OverlayHookPoint>,
    #[serde(default = "default_priority")]
    pub priority: i32,
    #[serde(default)]
    pub failure_policy: FailurePolicy,
    #[serde(default)]
    pub ui_contributions: Vec<UiContribution>,
    #[serde(default = "default_enabled")]
    pub enabled: bool,
}

fn default_priority() -> i32 {
    100
}

fn default_enabled() -> bool {
    true
}
