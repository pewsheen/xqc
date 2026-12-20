use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

pub type SessionId = Uuid;

pub fn new_id() -> Uuid {
    Uuid::now_v7()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SessionMode {
    Gui,
    Terminal,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AgentKind {
    Agy,
    Claude,
    Codex,
    Pi,
    #[serde(rename = "opencode", alias = "open_code")]
    OpenCode,
    Shell,
    Mock,
}

impl AgentKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            Self::Agy => "agy",
            Self::Claude => "claude",
            Self::Codex => "codex",
            Self::Pi => "pi",
            Self::OpenCode => "opencode",
            Self::Shell => "shell",
            Self::Mock => "mock",
        }
    }

    pub fn display_name(&self) -> &'static str {
        match self {
            Self::Agy => "Antigravity (agy)",
            Self::Claude => "Claude Code",
            Self::Codex => "OpenAI Codex",
            Self::Pi => "Pi",
            Self::OpenCode => "OpenCode",
            Self::Shell => "Shell",
            Self::Mock => "Mock Agent",
        }
    }

    pub fn all_coding_agents() -> &'static [AgentKind] {
        &[
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
        ]
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BlockedKind {
    Permission,
    Question,
    Auth,
    QuotaLimit,
    Other(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum AgentState {
    Idle,
    Working {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        progress: Option<u8>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
    },
    Blocked {
        kind: BlockedKind,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        message: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resume_at: Option<DateTime<Utc>>,
    },
    Done {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        summary: Option<String>,
    },
    Error {
        message: String,
    },
}

impl AgentState {
    /// Lower numbers sort first in the Attention Inbox (blocked & error demand attention first).
    pub fn inbox_priority(&self) -> u8 {
        match self {
            Self::Blocked { .. } => 0,
            Self::Error { .. } => 1,
            Self::Working { .. } => 2,
            Self::Done { .. } => 3,
            Self::Idle => 4,
        }
    }

    pub fn badge(&self) -> &'static str {
        match self {
            Self::Idle => "idle",
            Self::Working { .. } => "working",
            Self::Blocked {
                kind: BlockedKind::QuotaLimit,
                ..
            } => "quota_wait",
            Self::Blocked { .. } => "blocked",
            Self::Done { .. } => "done",
            Self::Error { .. } => "error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(tag = "policy", rename_all = "snake_case")]
pub enum QuotaPolicy {
    #[default]
    WaitAndRetry,
    FailoverModel {
        fallback: AgentKind,
    },
    CheckpointAndPause,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct UsageTelemetry {
    pub input_tokens: u64,
    pub output_tokens: u64,
    pub context_used: u64,
    pub context_limit: u64,
    pub estimated_cost_usd: f64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub quota_remaining_pct: Option<f32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_limit_resets_at: Option<DateTime<Utc>>,
}

impl UsageTelemetry {
    pub fn context_fill_ratio(&self) -> f32 {
        if self.context_limit == 0 {
            0.0
        } else {
            (self.context_used as f32 / self.context_limit as f32).clamp(0.0, 1.0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum SessionRole {
    #[default]
    Standard,
    /// App-wide root orchestrator (Shepherd) sitting above all projects.
    Assistant,
    Orchestrator,
    Worker,
    Meeting,
}

/// Controls whether an agent/session uses the shared One-for-All knowledge pool
/// (shared MCP servers, skills, and memory) or its own isolated knowledge/config.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum KnowledgeMode {
    #[default]
    OneForAll,
    Own,
}

impl KnowledgeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::OneForAll => "one_for_all",
            Self::Own => "own",
        }
    }

    pub fn display_name(self) -> &'static str {
        match self {
            Self::OneForAll => "One-for-All",
            Self::Own => "Own",
        }
    }
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub path: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedMcpServer {
    pub name: String,
    pub command: String,
    #[serde(default)]
    pub args: Vec<String>,
    #[serde(default = "default_true")]
    pub enabled: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct OneForAllConfig {
    /// Master switch for One-for-All shared MCP, skills, and memory mode (default ON).
    #[serde(default = "default_true")]
    pub enabled: bool,
    #[serde(default = "default_true")]
    pub share_mcp: bool,
    #[serde(default = "default_true")]
    pub share_skills: bool,
    #[serde(default = "default_true")]
    pub share_memory: bool,
    /// Per-agent selection (`"agy"`, `"claude"`, `"codex"`, `"pi"`, `"opencode"` -> `OneForAll` | `Own`).
    #[serde(default)]
    pub agent_modes: std::collections::BTreeMap<String, KnowledgeMode>,
    /// Shared MCP servers registered across One-for-All agents (includes built-in `xqc-mcp`).
    #[serde(default)]
    pub shared_mcp_servers: Vec<SharedMcpServer>,
}

impl Default for OneForAllConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            share_mcp: true,
            share_skills: true,
            share_memory: true,
            agent_modes: std::collections::BTreeMap::new(),
            shared_mcp_servers: vec![SharedMcpServer {
                name: "xqc-mcp".to_string(),
                command: "xqc".to_string(),
                args: vec!["mcp".to_string()],
                enabled: true,
            }],
        }
    }
}

impl OneForAllConfig {
    /// Returns the configured default `KnowledgeMode` for a given coding agent.
    pub fn mode_for_agent(&self, agent: AgentKind) -> KnowledgeMode {
        if !self.enabled {
            return KnowledgeMode::Own;
        }
        self.agent_modes
            .get(agent.as_str())
            .copied()
            .unwrap_or(KnowledgeMode::OneForAll)
    }

    /// Resolves the effective `KnowledgeMode` for a concrete session.
    pub fn effective_mode(&self, session: &SessionInfo) -> KnowledgeMode {
        if !self.enabled {
            return KnowledgeMode::Own;
        }
        session.knowledge_mode
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MemoryEntry {
    pub id: Uuid,
    pub key: String,
    pub content: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_session_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_agent: Option<AgentKind>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SessionInfo {
    pub id: SessionId,
    pub label: String,
    pub workspace_path: String,
    pub host: String,
    pub mode: SessionMode,
    pub agent: AgentKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    pub state: AgentState,
    #[serde(default)]
    pub role: SessionRole,
    #[serde(default)]
    pub knowledge_mode: KnowledgeMode,
    #[serde(default)]
    pub party_mode: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_summary: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub meeting_orchestrator_id: Option<SessionId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<SessionId>,
    #[serde(default)]
    pub children: Vec<SessionId>,
    #[serde(default)]
    pub die_with_parent: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_branch: Option<String>,
    #[serde(default)]
    pub quota_policy: QuotaPolicy,
    #[serde(default)]
    pub telemetry: UsageTelemetry,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_command: Option<String>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ChatRole {
    User,
    Assistant,
    Thought,
    ToolCall,
    ToolResult,
    System,
    ApprovalRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: Uuid,
    pub session_id: SessionId,
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub metadata: Option<serde_json::Value>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArtifactKind {
    Markdown,
    HtmlSingleFile,
    WebAppDir,
    Diff,
    Screenshot,
    ReplaySeed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactRef {
    pub id: Uuid,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<SessionId>,
    pub title: String,
    pub kind: ArtifactKind,
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
    pub created_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderModelInfo {
    pub id: String,
    pub label: String,
    #[serde(default)]
    pub supports_effort: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderStatus {
    pub agent: AgentKind,
    pub binary_name: String,
    pub installed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub models: Vec<ProviderModelInfo>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RemoteTransport {
    Local,
    Ssh,
    Tailscale,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RemoteHostConfig {
    pub name: String,
    pub transport: RemoteTransport,
    pub target: String,
    #[serde(default)]
    pub online: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitFileChange {
    pub path: String,
    pub status: String,
    pub staged: bool,
    pub additions: u32,
    pub deletions: u32,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct GitStatusSnapshot {
    pub is_git_repo: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub repo_root: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(default)]
    pub ahead: u32,
    #[serde(default)]
    pub behind: u32,
    #[serde(default)]
    pub total_additions: u32,
    #[serde(default)]
    pub total_deletions: u32,
    #[serde(default)]
    pub files: Vec<GitFileChange>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GitDiffResult {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    #[serde(default)]
    pub staged: bool,
    pub diff: String,
    #[serde(default)]
    pub truncated: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsageWindow {
    pub id: String,
    pub group: String,
    /// Window identifier such as `"5h"` or `"weekly"`.
    pub window: String,
    /// Remaining quota percentage in `0.0..=100.0`.
    pub remaining_pct: f32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderUsageLimit {
    #[serde(default)]
    pub enabled: bool,
    /// Minimum remaining percentage (`0..=100`) required for the 5-hour window.
    /// When remaining usage drops below this floor, xqcd stops dispatching turns.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_remaining_5h_pct: Option<u8>,
    /// Minimum remaining percentage (`0..=100`) required for the weekly window.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub min_remaining_weekly_pct: Option<u8>,
}

impl ProviderUsageLimit {
    pub fn sanitized(&self) -> Self {
        Self {
            enabled: self.enabled,
            min_remaining_5h_pct: self.min_remaining_5h_pct.map(|v| v.min(100)),
            min_remaining_weekly_pct: self.min_remaining_weekly_pct.map(|v| v.min(100)),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ProviderUsageLimitsConfig {
    #[serde(default)]
    pub providers: std::collections::BTreeMap<AgentKind, ProviderUsageLimit>,
}

impl ProviderUsageLimitsConfig {
    pub fn limit_for(&self, agent: AgentKind) -> ProviderUsageLimit {
        self.providers
            .get(&agent)
            .map(ProviderUsageLimit::sanitized)
            .unwrap_or_default()
    }

    pub fn sanitized(&self) -> Self {
        Self {
            providers: self
                .providers
                .iter()
                .map(|(k, v)| (*k, v.sanitized()))
                .collect(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ProviderUsageSnapshot {
    pub agent: AgentKind,
    #[serde(default)]
    pub windows: Vec<ProviderUsageWindow>,
    pub source: String,
    pub checked_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<String>,
}
