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

/// Empirical verification gate verdict for a registered project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum VerificationStatus {
    #[default]
    Unverified,
    Verifying,
    Proven,
    Failed,
}

impl VerificationStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unverified => "unverified",
            Self::Verifying => "verifying",
            Self::Proven => "proven",
            Self::Failed => "failed",
        }
    }

    pub fn badge_label(self) -> &'static str {
        match self {
            Self::Unverified => "UNVERIFIED",
            Self::Verifying => "VERIFYING",
            Self::Proven => "PROVEN",
            Self::Failed => "FAILED",
        }
    }
}

/// Record of one empirical verification command run against a project workspace.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VerificationCheck {
    pub command: String,
    pub passed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default)]
    pub duration_ms: u64,
    #[serde(default)]
    pub summary: String,
    pub checked_at: DateTime<Utc>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub path: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default)]
    pub verification_status: VerificationStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification_checks: Vec<VerificationCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<DateTime<Utc>>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub plan: Vec<PlanStep>,
    pub created_at: DateTime<Utc>,
    pub updated_at: DateTime<Utc>,
}

/// Execution status of a single step in an agent's live plan/checklist.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum PlanStepStatus {
    #[default]
    Pending,
    InProgress,
    Completed,
    Failed,
    Skipped,
}

impl PlanStepStatus {
    /// Normalizes status strings emitted across ACP, Claude Code, Codex, Antigravity, and Pi.
    pub fn parse_flex(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().replace('-', "_").as_str() {
            "in_progress" | "inprogress" | "active" | "running" | "working" => Self::InProgress,
            "completed" | "complete" | "done" | "finished" | "success" => Self::Completed,
            "failed" | "fail" | "error" | "errored" => Self::Failed,
            "skipped" | "skip" | "cancelled" | "canceled" => Self::Skipped,
            _ => Self::Pending,
        }
    }

    pub fn is_done(self) -> bool {
        matches!(self, Self::Completed | Self::Skipped)
    }
}

/// A single item in an agent's structured task plan (shown like Antigravity's live checklist).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PlanStep {
    pub title: String,
    #[serde(default)]
    pub status: PlanStepStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<String>,
}

/// A selectable option presented by an agent during a live permission approval or question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InteractionOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// User response delivered back to a paused agent over ACP / RPC stdin.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct InteractionReply {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub approved: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Active interactive permission request or multi-choice prompt awaiting user response.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingInteraction {
    pub request_id: String,
    pub session_id: SessionId,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<InteractionOption>,
    #[serde(default)]
    pub allow_free_text: bool,
    #[serde(default = "default_permission_blocked_kind")]
    pub kind: BlockedKind,
}

fn default_permission_blocked_kind() -> BlockedKind {
    BlockedKind::Permission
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

pub const MAX_ATTACHMENTS_PER_MESSAGE: usize = 8;
pub const MAX_ATTACHMENT_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_MESSAGE_ATTACHMENTS_BYTES: u64 = 50 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Image,
    File,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "source", rename_all = "snake_case")]
pub enum AttachmentInput {
    /// Local filesystem path accepted ONLY over trusted local Unix/stdio RPC.
    /// Remote HTTP RPC must reject this variant to prevent arbitrary file reads.
    LocalPath {
        path: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
    /// Base64-encoded bytes accepted on both local and remote RPC (bounded by RPC line cap).
    InlineBase64 {
        name: String,
        data_b64: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mime_type: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChatAttachment {
    pub id: Uuid,
    pub name: String,
    pub kind: AttachmentKind,
    pub mime_type: String,
    pub size_bytes: u64,
    pub sha256: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub preview_url: Option<String>,
}

impl ChatAttachment {
    /// Returns true only for raster image MIME types safe to display inline.
    /// Explicitly excludes active formats such as `image/svg+xml`.
    pub fn is_raster_image(&self) -> bool {
        matches!(
            self.mime_type.as_str(),
            "image/png" | "image/jpeg" | "image/gif" | "image/webp"
        )
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: Uuid,
    pub session_id: SessionId,
    pub role: ChatRole,
    pub content: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ChatAttachment>,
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
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub effort_levels: Vec<String>,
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

/// Policy governing which provider/model pairs are disabled in Settings -> Models.
/// Keys use `"<provider>:<model_id>"` (e.g. `"agy:gemini-4-hydrogen"`, `"codex:o3"`).
/// When a model is disabled, neither single sessions, handoffs, Shepherd, nor Swarms
/// (including Orchestrator planning and auto-failover) may use it.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct ModelPolicyConfig {
    /// Disabled `"<provider>:<model_id>"` keys (mirrors Desktop `ModelPreferences::hidden_models`).
    #[serde(default)]
    pub disabled_models: Vec<String>,
    /// Recently used `"<provider>:<model_id>"` keys in MRU order.
    #[serde(default)]
    pub recent_models: Vec<String>,
    /// Known model IDs per provider (populated by Desktop / live provider discovery).
    /// When absent for a provider, falls back to built-in default model IDs.
    #[serde(default)]
    pub catalog: std::collections::BTreeMap<AgentKind, Vec<String>>,
}

impl ModelPolicyConfig {
    /// Strips trailing effort suffixes (`::max`, `-high`, `-xhigh`, `-medium`, `-low`, `-max`)
    /// so disabling `"agy:gemini-4-neon"` also blocks `"gemini-4-neon-high"` and `"gemini-4-neon::max"`.
    pub fn base_model_id(raw: &str) -> String {
        let trimmed = raw.trim();
        let without_colon = trimmed
            .rsplit_once("::")
            .map(|(head, _)| head)
            .unwrap_or(trimmed);
        let lower = without_colon.to_ascii_lowercase();
        for suffix in ["-xhigh", "-medium", "-high", "-low", "-max"] {
            if let Some(base) = lower.strip_suffix(suffix)
                && !base.is_empty()
            {
                return base.to_string();
            }
        }
        lower
    }

    pub fn model_key(agent: AgentKind, model_id: &str) -> String {
        format!("{}:{}", agent.as_str(), Self::base_model_id(model_id))
    }

    pub fn sanitized(&self) -> Self {
        let mut disabled = Vec::new();
        let mut seen_disabled = std::collections::HashSet::new();
        for raw in &self.disabled_models {
            let Some((prov, model)) = raw.split_once(':') else {
                continue;
            };
            let prov_l = prov.trim().to_ascii_lowercase();
            let model_l = Self::base_model_id(model);
            if prov_l.is_empty() || model_l.is_empty() {
                continue;
            }
            let key = format!("{prov_l}:{model_l}");
            if seen_disabled.insert(key.clone()) {
                disabled.push(key);
            }
        }

        let mut recent = Vec::new();
        let mut seen_recent = std::collections::HashSet::new();
        for raw in &self.recent_models {
            let Some((prov, model)) = raw.split_once(':') else {
                continue;
            };
            let prov_l = prov.trim().to_ascii_lowercase();
            let model_l = Self::base_model_id(model);
            if prov_l.is_empty() || model_l.is_empty() {
                continue;
            }
            let key = format!("{prov_l}:{model_l}");
            if seen_recent.insert(key.clone()) {
                recent.push(key);
            }
        }

        let mut catalog = std::collections::BTreeMap::new();
        for (&agent, models) in &self.catalog {
            let mut deduped = Vec::new();
            let mut seen = std::collections::HashSet::new();
            for m in models {
                let trimmed = m.trim();
                if trimmed.is_empty() {
                    continue;
                }
                if seen.insert(trimmed.to_ascii_lowercase()) {
                    deduped.push(trimmed.to_string());
                }
            }
            if !deduped.is_empty() {
                catalog.insert(agent, deduped);
            }
        }

        Self {
            disabled_models: disabled,
            recent_models: recent,
            catalog,
        }
    }

    pub fn default_known_models_for(agent: AgentKind) -> &'static [&'static str] {
        match agent {
            AgentKind::Agy => &[
                "gemini-4-neon",
                "gemini-4-helium",
                "gemini-4-carbon",
                "gemini-4-hydrogen",
                "gemini-pro-orchestrator-neon",
                "claude-opus-5-5",
                "claude-sonnet-5-5",
            ],
            AgentKind::Claude => &[
                "claude-opus-5-5",
                "claude-sonnet-5-5",
                "claude-opus-4-6",
                "claude-sonnet-4-6",
            ],
            AgentKind::Codex => &["gpt-6.3", "gpt-5.4", "gpt-5.3-codex", "o3"],
            AgentKind::Pi => &["default"],
            AgentKind::OpenCode => &["default"],
            AgentKind::Shell | AgentKind::Mock => &[],
        }
    }

    pub fn is_model_disabled(&self, agent: AgentKind, model_id: &str) -> bool {
        if matches!(agent, AgentKind::Shell | AgentKind::Mock) {
            return false;
        }
        let raw_l = model_id.trim().to_ascii_lowercase();
        if raw_l.is_empty() {
            return false;
        }
        let exact_key = format!("{}:{}", agent.as_str(), raw_l);
        let base_key = Self::model_key(agent, model_id);
        self.disabled_models.iter().any(|k| {
            let kl = k.trim().to_ascii_lowercase();
            if kl == exact_key || kl == base_key {
                return true;
            }
            if let Some((p, m)) = kl.split_once(':') {
                p == agent.as_str() && Self::base_model_id(m) == Self::base_model_id(model_id)
            } else {
                false
            }
        })
    }

    pub fn has_disabled_models_for(&self, agent: AgentKind) -> bool {
        if matches!(agent, AgentKind::Shell | AgentKind::Mock) {
            return false;
        }
        let prefix = format!("{}:", agent.as_str());
        self.disabled_models
            .iter()
            .any(|k| k.trim().to_ascii_lowercase().starts_with(&prefix))
    }

    pub fn known_models_for(&self, agent: AgentKind) -> Vec<String> {
        if let Some(list) = self.catalog.get(&agent)
            && !list.is_empty()
        {
            return list.clone();
        }
        Self::default_known_models_for(agent)
            .iter()
            .map(|s| (*s).to_string())
            .collect()
    }

    /// Enabled models for `agent`, prioritizing recently used enabled models first.
    pub fn enabled_models_for(&self, agent: AgentKind) -> Vec<String> {
        let known = self.known_models_for(agent);
        let mut enabled: Vec<String> = known
            .into_iter()
            .filter(|m| !self.is_model_disabled(agent, m))
            .collect();
        if !self.recent_models.is_empty() && enabled.len() > 1 {
            let prefix = format!("{}:", agent.as_str());
            let recent_order: Vec<String> = self
                .recent_models
                .iter()
                .filter_map(|k| {
                    let kl = k.trim().to_ascii_lowercase();
                    kl.strip_prefix(&prefix).map(Self::base_model_id)
                })
                .collect();
            enabled.sort_by_key(|m| {
                let bm = Self::base_model_id(m);
                recent_order
                    .iter()
                    .position(|r| *r == bm)
                    .unwrap_or(usize::MAX)
            });
        }
        enabled
    }

    /// Returns true when the user disabled every known model for `agent`.
    pub fn is_provider_completely_disabled(&self, agent: AgentKind) -> bool {
        if matches!(agent, AgentKind::Shell | AgentKind::Mock) {
            return false;
        }
        self.has_disabled_models_for(agent) && self.enabled_models_for(agent).is_empty()
    }

    /// Validates `requested` against disabled models and, when `requested` is `None` or `"default"`
    /// on a provider with any disabled models, resolves an explicit enabled model so the underlying
    /// CLI can never silently fall back to a disabled built-in default model.
    pub fn resolve_dispatch_model(
        &self,
        agent: AgentKind,
        requested: Option<&str>,
    ) -> Result<Option<String>, String> {
        if matches!(agent, AgentKind::Shell | AgentKind::Mock) {
            return Ok(requested
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToString::to_string));
        }

        if self.is_provider_completely_disabled(agent) {
            return Err(format!(
                "All models for {} are disabled in Settings → Models.",
                agent.display_name()
            ));
        }

        let clean_req = requested.map(str::trim).filter(|s| !s.is_empty());
        if let Some(req) = clean_req {
            if self.is_model_disabled(agent, req) {
                return Err(format!(
                    "Model `{req}` on {} is disabled in Settings → Models.",
                    agent.display_name()
                ));
            }
            if !req.eq_ignore_ascii_case("default") {
                return Ok(Some(req.to_string()));
            }
        }

        if self.has_disabled_models_for(agent) {
            let enabled = self.enabled_models_for(agent);
            if enabled.is_empty() {
                return Err(format!(
                    "All models for {} are disabled in Settings → Models.",
                    agent.display_name()
                ));
            }
            let explicit = enabled
                .into_iter()
                .find(|m| !m.eq_ignore_ascii_case("default"));
            return Ok(explicit);
        }

        Ok(None)
    }

    /// Picks an enabled alternative model on `agent` that differs from `exclude_model`, if one exists.
    pub fn next_enabled_model_excluding(
        &self,
        agent: AgentKind,
        exclude_model: Option<&str>,
    ) -> Option<String> {
        let excluded_base = exclude_model.map(Self::base_model_id);
        self.enabled_models_for(agent).into_iter().find(|m| {
            !m.eq_ignore_ascii_case("default")
                && excluded_base.as_deref() != Some(Self::base_model_id(m).as_str())
        })
    }
}
