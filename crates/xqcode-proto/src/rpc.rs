use crate::pairing::{PairedDevice, VoiceCaptureStatus};
use crate::session::{
    AgentKind, ArtifactKind, ArtifactRef, AttachmentInput, ChatMessage, ChatRole, KnowledgeMode,
    MemoryEntry, ModelPolicyConfig, OneForAllConfig, PendingInteraction, PlanStep, ProjectRecord,
    ProviderStatus, ProviderUsageLimitsConfig, ProviderUsageSnapshot, QuotaPolicy,
    RemoteHostConfig, RemoteTransport, SessionId, SessionInfo, SessionMode, UsageTelemetry,
};
use crate::swarm::{HandoffPacket, SwarmId, SwarmPattern, SwarmRun};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

fn default_true_rpc() -> bool {
    true
}

/// Envelope sent from client (`xqc`, `xqcode-desktop`, mobile) to `xqcd` over NDJSON transport.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcEnvelope {
    pub id: u64,
    pub request: DaemonRequest,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "method", content = "params", rename_all = "snake_case")]
pub enum DaemonRequest {
    Ping,
    DaemonStatus,
    ListProviders,
    CreateSession {
        label: Option<String>,
        workspace_path: String,
        mode: SessionMode,
        agent: AgentKind,
        model: Option<String>,
        command: Option<Vec<String>>,
        parent_id: Option<SessionId>,
        #[serde(default)]
        die_with_parent: bool,
        #[serde(default)]
        quota_policy: QuotaPolicy,
        #[serde(default)]
        cols: Option<u16>,
        #[serde(default)]
        rows: Option<u16>,
    },
    ListSessions,
    GetSession {
        session_id: SessionId,
    },
    GetMessages {
        session_id: SessionId,
    },
    SendPrompt {
        session_id: SessionId,
        prompt: String,
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        attachments: Vec<AttachmentInput>,
    },
    PtyInput {
        session_id: SessionId,
        data_b64: String,
    },
    PtyResize {
        session_id: SessionId,
        cols: u16,
        rows: u16,
    },
    CaptureScreen {
        session_id: SessionId,
        #[serde(default)]
        max_bytes: Option<usize>,
    },
    ApproveAction {
        session_id: SessionId,
        approved: bool,
        note: Option<String>,
    },
    RespondInteraction {
        session_id: SessionId,
        request_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        approved: Option<bool>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        text: Option<String>,
    },
    KillSession {
        session_id: SessionId,
    },
    HandoffSession {
        session_id: SessionId,
        target_agent: AgentKind,
        target_model: Option<String>,
        reason: Option<String>,
    },
    StartSwarm {
        mission: String,
        workspace_path: String,
        pattern: SwarmPattern,
        agents: Vec<AgentKind>,
    },
    ListSwarms,
    OvercookedRollback {
        swarm_id: SwarmId,
    },
    ListSkills {
        workspace_path: String,
    },
    SyncHub {
        workspace_path: String,
    },
    ListArtifacts,
    RegisterArtifact {
        session_id: Option<SessionId>,
        title: String,
        kind: ArtifactKind,
        path: String,
    },
    ListRemotes,
    AddRemote {
        name: String,
        transport: RemoteTransport,
        target: String,
    },
    Subscribe {
        #[serde(default)]
        session_id: Option<SessionId>,
    },
    GetGitStatus {
        #[serde(default)]
        session_id: Option<SessionId>,
        #[serde(default)]
        workspace_path: Option<String>,
    },
    GetGitDiff {
        #[serde(default)]
        session_id: Option<SessionId>,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        file_path: Option<String>,
        #[serde(default)]
        staged: bool,
    },
    StartOrchestratedSwarm {
        mission: String,
        workspace_path: String,
        root_agent: AgentKind,
        #[serde(default)]
        root_model: Option<String>,
        worker_agents: Vec<AgentKind>,
        #[serde(default)]
        pattern: SwarmPattern,
    },
    CreateMeeting {
        orchestrator_id: SessionId,
        topic: String,
    },
    Shutdown {
        #[serde(default)]
        clear_sessions: bool,
    },
    ListProjects,
    AddProject {
        path: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        create_dir: bool,
        #[serde(default)]
        git_init: bool,
        #[serde(default)]
        goal: Option<String>,
    },
    RemoveProject {
        path: String,
    },
    SteerProject {
        path: String,
        direction: String,
        #[serde(default)]
        abort_active_swarms: bool,
        #[serde(default = "default_true_rpc")]
        redirect_workers: bool,
    },
    VerifyProject {
        path: String,
        #[serde(default)]
        command: Option<String>,
        #[serde(default)]
        timeout_secs: Option<u64>,
    },
    GetOrCreateAssistant {
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        agent: Option<AgentKind>,
        #[serde(default)]
        model: Option<String>,
    },
    BroadcastPrompt {
        prompt: String,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        exclude_session_id: Option<SessionId>,
    },
    SetSessionKnowledgeMode {
        session_id: SessionId,
        mode: KnowledgeMode,
    },
    SetSessionPartyMode {
        session_id: SessionId,
        enabled: bool,
    },
    SetSessionModel {
        session_id: SessionId,
        #[serde(default)]
        agent: Option<AgentKind>,
        #[serde(default)]
        model: Option<String>,
    },
    RenameSession {
        session_id: SessionId,
        label: String,
    },
    GetOneForAllConfig,
    SetOneForAllConfig {
        config: OneForAllConfig,
    },
    ListMemories {
        #[serde(default)]
        query: Option<String>,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        limit: Option<usize>,
    },
    PutMemory {
        key: String,
        content: String,
        #[serde(default)]
        tags: Vec<String>,
        #[serde(default)]
        workspace_path: Option<String>,
        #[serde(default)]
        source_session_id: Option<SessionId>,
        #[serde(default)]
        source_agent: Option<AgentKind>,
    },
    DeleteMemory {
        id: Uuid,
    },
    CreatePairingTicket {
        #[serde(default)]
        ttl_secs: Option<u64>,
        #[serde(default)]
        label: Option<String>,
    },
    RedeemPairingTicket {
        token: String,
        device_name: String,
        platform: String,
    },
    ListPairedDevices,
    RevokePairedDevice {
        device_id: Uuid,
    },
    VoiceStatus,
    StartVoiceCapture,
    StopVoiceCapture {
        #[serde(default)]
        session_id: Option<SessionId>,
        #[serde(default)]
        auto_send: bool,
    },
    TranscribeVoiceFile {
        audio_path: String,
        #[serde(default)]
        session_id: Option<SessionId>,
        #[serde(default)]
        auto_send: bool,
    },
    GetUsageLimits,
    SetUsageLimits {
        config: ProviderUsageLimitsConfig,
    },
    CheckProviderUsage {
        #[serde(default)]
        agent: Option<AgentKind>,
        #[serde(default)]
        refresh: bool,
    },
    GetModelPolicy,
    SetModelPolicy {
        config: ModelPolicyConfig,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RpcResponseEnvelope {
    pub id: u64,
    pub result: DaemonResponse,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
pub enum DaemonResponse {
    Ok { data: serde_json::Value },
    Error { code: i32, message: String },
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "frame", rename_all = "snake_case")]
#[allow(clippy::large_enum_variant)]
pub enum WireMessage {
    Response(RpcResponseEnvelope),
    Event(DaemonEvent),
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "event", rename_all = "snake_case")]
pub enum DaemonEvent {
    SessionCreated {
        session: SessionInfo,
    },
    SessionUpdated {
        session: SessionInfo,
    },
    SessionClosed {
        session_id: SessionId,
        exit_code: Option<i32>,
    },
    ChatMessageAdded {
        message: ChatMessage,
    },
    MessageDelta {
        session_id: SessionId,
        role: ChatRole,
        delta: String,
    },
    PtyOutput {
        session_id: SessionId,
        data_b64: String,
    },
    QuotaRetryScheduled {
        session_id: SessionId,
        attempt: u32,
        max_attempts: u32,
        resume_at: DateTime<Utc>,
        reason: String,
    },
    HandoffCompleted {
        session_id: SessionId,
        packet: HandoffPacket,
    },
    SwarmUpdated {
        swarm: SwarmRun,
    },
    ArtifactAdded {
        artifact: ArtifactRef,
    },
    TelemetryUpdated {
        session_id: SessionId,
        telemetry: UsageTelemetry,
    },
    ProjectsUpdated {
        projects: Vec<ProjectRecord>,
    },
    OneForAllUpdated {
        config: OneForAllConfig,
    },
    MemoryUpdated {
        entry: MemoryEntry,
    },
    MemoryDeleted {
        id: Uuid,
    },
    PairedDevicesUpdated {
        devices: Vec<PairedDevice>,
    },
    VoiceCaptureStateChanged {
        status: VoiceCaptureStatus,
    },
    VoiceTranscriptReady {
        raw_transcript: String,
        normalized_prompt: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        session_id: Option<SessionId>,
    },
    UsageLimitsUpdated {
        config: ProviderUsageLimitsConfig,
        snapshots: Vec<ProviderUsageSnapshot>,
    },
    ModelPolicyUpdated {
        config: ModelPolicyConfig,
    },
    InteractionRequested {
        interaction: PendingInteraction,
    },
    InteractionResolved {
        session_id: SessionId,
        request_id: String,
    },
    PlanUpdated {
        session_id: SessionId,
        steps: Vec<PlanStep>,
    },
}

/// Monotonically bumped when daemon RPC/event payloads gain semantics that older running
/// `xqcd` binaries would silently drop (for example `effort_levels` and message `attachments`).
pub const DAEMON_PROTOCOL_VERSION: u32 = 2;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonStatusInfo {
    pub version: String,
    #[serde(default)]
    pub protocol_version: u32,
    pub pid: u32,
    pub socket_path: String,
    pub artifact_server_url: Option<String>,
    pub active_sessions: usize,
    pub active_swarms: usize,
    pub uptime_secs: u64,
    pub providers: Vec<ProviderStatus>,
    pub remotes: Vec<RemoteHostConfig>,
}
