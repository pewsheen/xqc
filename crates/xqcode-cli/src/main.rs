use anyhow::{Context, Result, bail};
use clap::{Args, Parser, Subcommand};
use serde::de::DeserializeOwned;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;
use uuid::Uuid;
use xqcode_cli::client::{XqClient, default_socket_path};
use xqcode_cli::doctor;
use xqcode_cli::mcp::{
    self, DEFAULT_WAIT_POLL_INTERVAL, DEFAULT_WAIT_TIMEOUT_SECS, DaemonTarget, WaitReplyOutcome,
    attachment_inputs_from_paths, fetch_message_count, parse_agent_kind, parse_knowledge_mode,
    parse_session_mode, wait_for_session_reply,
};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, ArtifactRef, ChatMessage, ChatRole, DaemonRequest,
    DaemonStatusInfo, GitDiffResult, GitStatusSnapshot, HandoffPacket, KnowledgeMode, MemoryEntry,
    OneForAllConfig, PairedDevice, PairingTicket, ProjectRecord, ProviderStatus,
    ProviderUsageLimitsConfig, ProviderUsageSnapshot, QuotaPolicy, RemoteHostConfig,
    RemoteTransport, SessionId, SessionInfo, SessionMode, SwarmId, SwarmPattern, SwarmRun,
    VoiceCaptureStatus,
};

#[derive(Debug, Parser)]
#[command(
    name = "xqc",
    version,
    about = "Scriptable CLI for the xQcode orchestrator daemon (xqcd)"
)]
struct Cli {
    /// Path to the local xqcd Unix socket (overrides XQCODE_SOCKET / ~/.xqcode/xqcd.sock)
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Connect to a remote xqcd daemon over SSH (`ssh -T <TARGET> xqcd serve-stdio`)
    #[arg(long, global = true, value_name = "TARGET")]
    ssh: Option<String>,

    /// Emit raw JSON responses from xqcd
    #[arg(long, global = true)]
    json: bool,

    #[command(subcommand)]
    command: Command,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Ping the daemon
    Ping,
    /// Show daemon status, artifact server URL, and providers
    Status,
    /// Run a structured end-to-end health diagnostic for xQcode
    Doctor(DoctorArgs),
    /// Manage the local xqcd daemon
    Daemon {
        #[command(subcommand)]
        action: DaemonCommand,
    },
    /// List coding agent provider installation statuses
    Providers,
    /// Create a new agent or shell session
    New(NewArgs),
    /// List sessions ordered by the Attention Inbox
    #[command(visible_alias = "ps", alias = "threads")]
    Ls,
    /// Send a prompt to an existing session
    Send(SendArgs),
    /// Capture and print a session's screen buffer
    Capture(CaptureArgs),
    /// Print GUI chat transcript for a session
    #[command(visible_alias = "logs")]
    Messages(MessagesArgs),
    /// Wait for a session to finish its current turn and print the latest reply
    Wait(WaitArgs),
    /// Approve or deny a pending permission/question request
    Approve(ApproveArgs),
    /// Hand off a session to another agent or model
    Handoff(HandoffArgs),
    /// Terminate a session
    Kill(SessionTargetArgs),
    /// Inspect git status and diffs for a workspace
    Git {
        #[command(subcommand)]
        action: GitCommand,
    },
    /// Manage multi-agent swarms
    Swarm {
        #[command(subcommand)]
        action: SwarmCommand,
    },
    /// Inspect and sync skill hubs
    Skills(SkillsArgs),
    /// Inspect and register artifacts
    Artifacts {
        #[command(subcommand)]
        action: ArtifactsCommand,
    },
    /// Manage remote host configurations
    Remote {
        #[command(subcommand)]
        action: RemoteCommand,
    },
    /// Manage registered workspace projects
    Project {
        #[command(subcommand)]
        action: ProjectCommand,
    },
    /// Get/open the Shepherd App Assistant and optionally send it a prompt
    Assistant(AssistantArgs),
    /// Broadcast a prompt to all active GUI agent threads
    Broadcast(BroadcastArgs),
    /// Manage One-for-All shared memory entries
    Memory {
        #[command(subcommand)]
        action: MemoryCommand,
    },
    /// Manage One-for-All shared MCP, skills, and memory configuration
    #[command(name = "one-for-all")]
    OneForAll {
        #[command(subcommand)]
        action: OneForAllCommand,
    },
    /// Manage per-session settings (knowledge mode, party mode, model, rename)
    Session {
        #[command(subcommand)]
        action: SessionCommand,
    },
    /// Local microphone capture and on-device speech-to-text
    Voice {
        #[command(subcommand)]
        action: VoiceCommand,
    },
    /// Spawn an emergency meeting room attached to an orchestrator thread
    Meeting(MeetingArgs),
    /// Inspect live provider usage and configure per-provider reserve limit guardrails
    Usage {
        #[command(subcommand)]
        action: UsageCommand,
    },
    /// Gracefully shut down the xqcd daemon
    Shutdown(ShutdownArgs),
    /// Run the Model Context Protocol (MCP) JSON-RPC 2.0 stdio server
    Mcp,
}

#[derive(Debug, Args)]
struct DoctorArgs {
    /// Workspace directory path to check readability (defaults to current working directory)
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum DaemonCommand {
    /// Start xqcd detached in the background and wait for ping
    Start(DaemonStartArgs),
    /// Gracefully stop the running xqcd daemon
    Stop(ShutdownArgs),
}

#[derive(Debug, Args)]
struct DaemonStartArgs {
    /// Path to the SQLite ledger database
    #[arg(long, value_name = "PATH")]
    db: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct NewArgs {
    /// Session mode: gui or term
    #[arg(long, default_value = "gui", value_parser = parse_session_mode, value_name = "MODE")]
    mode: SessionMode,

    /// Agent backend: agy, claude, codex, pi, opencode, shell, or mock
    #[arg(long, default_value = "agy", value_parser = parse_agent_kind, value_name = "AGENT")]
    agent: AgentKind,

    /// Human-readable session label
    #[arg(long, value_name = "NAME")]
    label: Option<String>,

    /// Workspace directory path (defaults to current working directory)
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Optional model identifier override
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Quota exhaustion policy: wait, pause, or failover:<agent>
    #[arg(long, default_value = "wait", value_parser = parse_quota_policy, value_name = "POLICY")]
    quota_policy: QuotaPolicy,

    /// Optional explicit command to execute (`-- <CMD>...`)
    #[arg(last = true, value_name = "CMD")]
    command: Vec<String>,
}

#[derive(Debug, Args)]
struct SendArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Prompt text to send (optional when --attach is provided)
    #[arg(required_unless_present = "attach", num_args = 0..)]
    prompt: Vec<String>,

    /// Local file or image path to attach (repeatable)
    #[arg(long = "attach", value_name = "PATH")]
    attach: Vec<PathBuf>,

    /// Wait for the agent to finish its reply and print it
    #[arg(long)]
    wait: bool,

    /// Maximum seconds to wait for a reply when --wait is set
    #[arg(long, default_value_t = DEFAULT_WAIT_TIMEOUT_SECS, value_name = "SECS")]
    timeout: u64,
}

#[derive(Debug, Args)]
struct CaptureArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Maximum number of bytes to return
    #[arg(long, value_name = "N")]
    max_bytes: Option<usize>,
}

#[derive(Debug, Args)]
struct MessagesArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Show only the last N messages
    #[arg(long, value_name = "N")]
    tail: Option<usize>,
}

#[derive(Debug, Args)]
struct WaitArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Maximum seconds to wait for the session to finish
    #[arg(long, default_value_t = DEFAULT_WAIT_TIMEOUT_SECS, value_name = "SECS")]
    timeout: u64,
}

#[derive(Debug, Args)]
struct SessionTargetArgs {
    /// Session UUID (or unique prefix)
    session_id: String,
}

#[derive(Debug, Subcommand)]
enum GitCommand {
    /// Show git branch and changed files for a workspace
    Status(GitStatusArgs),
    /// Show git diff for a workspace (optionally scoped to a single file path)
    Diff(GitDiffArgs),
}

#[derive(Debug, Args)]
struct GitStatusArgs {
    /// Workspace directory path (defaults to current working directory)
    workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct GitDiffArgs {
    /// Workspace directory path
    workspace: PathBuf,

    /// Optional relative file path within the workspace
    path: Option<String>,

    /// Show staged changes (`git diff --cached`)
    #[arg(long)]
    staged: bool,
}

#[derive(Debug, Args)]
struct ShutdownArgs {
    /// Clear all persisted sessions before shutting down
    #[arg(long)]
    clear: bool,
}

#[derive(Debug, Args)]
struct ApproveArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Deny the pending action instead of approving it
    #[arg(long)]
    deny: bool,

    /// Optional approval/denial note
    #[arg(long, value_name = "TEXT")]
    note: Option<String>,
}

#[derive(Debug, Args)]
struct HandoffArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Target agent for handoff
    #[arg(long, value_parser = parse_agent_kind, value_name = "AGENT")]
    to: AgentKind,

    /// Optional target model override
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Optional reason for handoff
    #[arg(long, value_name = "TEXT")]
    reason: Option<String>,
}

#[derive(Debug, Subcommand)]
enum SwarmCommand {
    /// Launch a multi-agent swarm
    Start(SwarmStartArgs),
    /// List active and historical swarms
    Ls,
    /// Roll back a swarm using its base commit checkpoint
    Overcooked(SwarmTargetArgs),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SwarmPatternKind {
    FanOut,
    Tournament,
    Rat,
    RedTeam,
}

#[derive(Debug, Args)]
struct SwarmStartArgs {
    /// Mission description for the swarm
    mission: String,

    /// Workspace directory path (defaults to current working directory)
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Swarm orchestration pattern: fanout, tournament, rat, or redteam
    #[arg(long, default_value = "fanout", value_parser = parse_swarm_pattern_kind, value_name = "PATTERN")]
    pattern: SwarmPatternKind,

    /// Number of tournament versions or rat fuzz seeds
    #[arg(long, value_name = "N")]
    versions: Option<usize>,

    /// Comma-separated list of participating agents (e.g. agy,claude,codex)
    #[arg(long, value_delimiter = ',', value_parser = parse_agent_kind, value_name = "AGENTS")]
    agents: Vec<AgentKind>,
}

#[derive(Debug, Args)]
struct SwarmTargetArgs {
    /// Swarm UUID (or unique prefix)
    swarm_id: String,
}

#[derive(Debug, Args)]
struct SkillsArgs {
    #[command(subcommand)]
    action: Option<SkillsCommand>,

    /// Workspace directory path (defaults to current working directory)
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Synchronize the shared skills hub for the workspace
    #[arg(long)]
    sync: bool,
}

#[derive(Debug, Subcommand)]
enum SkillsCommand {
    /// List discovered skills for a workspace
    Ls(WorkspaceOptArgs),
    /// Synchronize the shared skills hub for a workspace
    Sync(WorkspaceOptArgs),
}

#[derive(Debug, Args)]
struct WorkspaceOptArgs {
    /// Workspace directory path (defaults to current working directory)
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum ArtifactsCommand {
    /// List registered artifacts
    Ls,
    /// Register a new artifact with the daemon
    Add(ArtifactsAddArgs),
}

#[derive(Debug, Args)]
struct ArtifactsAddArgs {
    /// Artifact title
    title: String,

    /// Path to the artifact file or directory
    path: String,

    /// Artifact kind: markdown, html, webapp, diff, screenshot, or replay_seed
    #[arg(long, default_value = "markdown", value_parser = parse_artifact_kind, value_name = "KIND")]
    kind: ArtifactKind,

    /// Optional owning session UUID
    #[arg(long, value_name = "SESSION_ID")]
    session: Option<String>,
}

#[derive(Debug, Subcommand)]
enum RemoteCommand {
    /// List configured remote hosts
    Ls,
    /// Add a remote host configuration
    Add(RemoteAddArgs),
    /// Create a single-use pairing ticket (QR code + URI) for a companion device
    Pair(RemotePairArgs),
    /// List paired companion devices
    Devices,
    /// Revoke a paired companion device
    Revoke(RemoteRevokeArgs),
}

#[derive(Debug, Args)]
struct RemotePairArgs {
    /// Ticket lifetime in seconds (daemon default when omitted)
    #[arg(long, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    ttl: Option<u64>,

    /// Optional human-readable label for the ticket
    #[arg(long, value_name = "NAME")]
    label: Option<String>,
}

#[derive(Debug, Args)]
struct RemoteRevokeArgs {
    /// Paired device UUID (or unique prefix)
    device_id: String,
}

#[derive(Debug, Args)]
struct RemoteAddArgs {
    /// Friendly name for the remote host
    name: String,

    /// Transport type: ssh or tailscale
    #[arg(value_parser = parse_remote_transport)]
    transport: RemoteTransport,

    /// Target host (e.g. user@host or tailscale node)
    target: String,
}

#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// List registered workspace projects
    #[command(alias = "ls")]
    List,
    /// Register/open a workspace project directory
    Add(ProjectAddArgs),
    /// Remove a registered workspace project
    #[command(alias = "rm")]
    Remove(ProjectRemoveArgs),
    /// Pivot or update a project's direction and optionally redirect active workers
    #[command(alias = "pivot")]
    Steer(ProjectSteerArgs),
    /// Run an empirical verification check against a project workspace
    Verify(ProjectVerifyArgs),
}

#[derive(Debug, Args)]
struct ProjectAddArgs {
    /// Workspace directory path
    path: String,

    /// Optional display name for the project
    #[arg(long, value_name = "NAME")]
    name: Option<String>,

    /// Create the directory on disk if it does not exist
    #[arg(long)]
    create_dir: bool,

    /// Initialize a git repository if `.git` is missing
    #[arg(long)]
    git_init: bool,

    /// Optional initial mission/goal for the project
    #[arg(long, value_name = "GOAL")]
    goal: Option<String>,
}

#[derive(Debug, Args)]
struct ProjectRemoveArgs {
    /// Workspace directory path to remove
    path: String,
}

#[derive(Debug, Args)]
struct ProjectSteerArgs {
    /// Workspace directory path of the project
    path: String,

    /// New project direction or objective
    #[arg(required = true, num_args = 1..)]
    direction: Vec<String>,

    /// Cancel and roll back active swarms running in this project
    #[arg(long)]
    abort_swarms: bool,

    /// Do not broadcast the updated direction to active project threads
    #[arg(long)]
    no_redirect: bool,
}

#[derive(Debug, Args)]
struct ProjectVerifyArgs {
    /// Workspace directory path of the project
    path: String,

    /// Optional shell verification command (auto-detected if omitted)
    #[arg(long = "cmd", value_name = "CMD")]
    cmd: Option<String>,

    /// Maximum seconds to allow verification to run (default: 120)
    #[arg(long, value_name = "SECS")]
    timeout: Option<u64>,
}

#[derive(Debug, Args)]
struct AssistantArgs {
    /// Optional prompt to send immediately to the Shepherd assistant
    prompt: Vec<String>,

    /// Optional workspace directory path
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Agent backend override (agy, claude, codex, pi, opencode, mock)
    #[arg(long, value_parser = parse_agent_kind, value_name = "AGENT")]
    agent: Option<AgentKind>,

    /// Optional model identifier override
    #[arg(long, value_name = "MODEL")]
    model: Option<String>,

    /// Wait for the assistant to finish its reply and print it
    #[arg(long)]
    wait: bool,

    /// Maximum seconds to wait for a reply when --wait is set
    #[arg(long, default_value_t = DEFAULT_WAIT_TIMEOUT_SECS, value_name = "SECS")]
    timeout: u64,
}

#[derive(Debug, Args)]
struct BroadcastArgs {
    /// Prompt text to broadcast to active GUI agents
    #[arg(required = true, num_args = 1..)]
    prompt: Vec<String>,

    /// Optional workspace directory path to limit broadcast scope
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
enum MemoryCommand {
    /// List or search One-for-All shared memory entries
    #[command(alias = "ls")]
    List(MemoryListArgs),
    /// Store or update a shared memory entry
    Set(MemorySetArgs),
    /// Delete a shared memory entry by UUID (or unique prefix)
    #[command(name = "rm", visible_alias = "del", alias = "delete")]
    Delete(MemoryDeleteArgs),
}

#[derive(Debug, Args)]
struct MemoryListArgs {
    /// Optional search query filter
    #[arg(long, value_name = "Q")]
    query: Option<String>,

    /// Optional workspace path filter
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,

    /// Maximum number of entries to return
    #[arg(long, value_name = "N")]
    limit: Option<usize>,
}

#[derive(Debug, Args)]
struct MemorySetArgs {
    /// Short key or topic identifier for the memory entry
    key: String,

    /// Knowledge content to store
    #[arg(required = true, num_args = 1..)]
    content: Vec<String>,

    /// Optional tags (repeatable or comma-separated; also accepts --tags)
    #[arg(
        long = "tag",
        alias = "tags",
        value_delimiter = ',',
        value_name = "TAG"
    )]
    tags: Vec<String>,

    /// Optional workspace path scoping this memory
    #[arg(long, value_name = "PATH")]
    workspace: Option<PathBuf>,
}

#[derive(Debug, Args)]
struct MemoryDeleteArgs {
    /// Memory entry UUID (or unique prefix)
    id: String,
}

#[derive(Debug, Subcommand)]
enum OneForAllCommand {
    /// Show current One-for-All configuration and per-agent overrides
    Status,
    /// Enable One-for-All shared MCP/skills/memory mode
    On,
    /// Disable One-for-All shared mode (every agent uses its own knowledge)
    Off,
    /// Set the knowledge mode override for a specific coding agent
    Agent(OneForAllAgentArgs),
}

#[derive(Debug, Args)]
struct OneForAllAgentArgs {
    /// Agent backend (agy, claude, codex, pi, opencode)
    #[arg(value_parser = parse_agent_kind)]
    agent: AgentKind,

    /// Knowledge mode: one-for-all or own
    #[arg(value_parser = parse_knowledge_mode)]
    mode: KnowledgeMode,
}

#[derive(Debug, Subcommand)]
enum SessionCommand {
    /// Set a session's knowledge mode (one-for-all or own)
    Knowledge(SessionKnowledgeArgs),
    /// Turn a session's party mode on or off
    Party(SessionPartyArgs),
    /// Set a session's model identifier (and optionally agent backend)
    Model(SessionModelArgs),
    /// Rename a session with a new human-readable label
    Rename(SessionRenameArgs),
}

#[derive(Debug, Args)]
struct SessionPartyArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Party mode state: on or off
    #[arg(action = clap::ArgAction::Set, value_parser = parse_on_off, value_name = "on|off")]
    enabled: bool,
}

#[derive(Debug, Args)]
struct SessionModelArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Model identifier override
    model: String,

    /// Optional agent backend override (agy, claude, codex, pi, opencode, shell, or mock)
    #[arg(long, value_parser = parse_agent_kind, value_name = "AGENT")]
    agent: Option<AgentKind>,
}

#[derive(Debug, Args)]
struct SessionRenameArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// New human-readable label for the session
    #[arg(required = true, num_args = 1..)]
    name: Vec<String>,
}

#[derive(Debug, Subcommand)]
enum UsageCommand {
    /// Inspect live provider usage windows and active reserve limits
    Status(UsageStatusArgs),
    /// Configure a per-provider minimum remaining % floor (stop when remaining drops below floor)
    Limit(UsageLimitArgs),
}

#[derive(Debug, Args)]
struct UsageStatusArgs {
    /// Optional provider/agent filter (agy/antigravity, claude, codex/openai, pi, opencode)
    #[arg(long, value_parser = parse_agent_kind, value_name = "AGENT")]
    agent: Option<AgentKind>,

    /// Force a fresh live provider probe (bypassing the 45s cache)
    #[arg(long)]
    refresh: bool,
}

#[derive(Debug, Args)]
struct UsageLimitArgs {
    /// Provider/agent to configure (agy/antigravity, claude, codex/openai, pi, opencode)
    #[arg(value_parser = parse_agent_kind, value_name = "AGENT")]
    agent: AgentKind,

    /// Minimum remaining 5-hour quota % (0..100); stop when remaining < PCT
    #[arg(long = "5h", value_name = "PCT")]
    five_hour: Option<u8>,

    /// Minimum remaining weekly quota % (0..100); stop when remaining < PCT
    #[arg(long, value_name = "PCT")]
    weekly: Option<u8>,

    /// Disable the usage limit guard for this provider
    #[arg(long)]
    off: bool,
}

#[derive(Debug, Subcommand)]
enum VoiceCommand {
    /// Show microphone capture and speech-to-text backend status
    Status,
    /// Transcribe an existing audio file
    Transcribe(VoiceTranscribeArgs),
    /// Record from the microphone for a fixed duration, then transcribe
    Record(VoiceRecordArgs),
}

#[derive(Debug, Args)]
struct VoiceTranscribeArgs {
    /// Path to the audio file (on the xqcd host)
    audio_path: String,

    /// Session UUID (or unique prefix) to associate the transcript with
    #[arg(long, value_name = "ID")]
    session: Option<String>,

    /// Send the normalized transcript as a prompt to --session
    #[arg(long, requires = "session")]
    send: bool,
}

#[derive(Debug, Args)]
struct VoiceRecordArgs {
    /// Recording duration in seconds (Ctrl-C stops early)
    #[arg(long, default_value_t = 5, value_name = "SECS", value_parser = clap::value_parser!(u64).range(1..))]
    duration: u64,

    /// Session UUID (or unique prefix) to associate the transcript with
    #[arg(long, value_name = "ID")]
    session: Option<String>,

    /// Send the normalized transcript as a prompt to --session
    #[arg(long, requires = "session")]
    send: bool,
}

#[derive(Debug, Args)]
struct SessionKnowledgeArgs {
    /// Session UUID (or unique prefix)
    session_id: String,

    /// Knowledge mode: one-for-all or own
    #[arg(value_parser = parse_knowledge_mode)]
    mode: KnowledgeMode,
}

#[derive(Debug, Args)]
struct MeetingArgs {
    /// Orchestrator session UUID (or unique prefix)
    orchestrator_id: String,

    /// Optional meeting topic
    topic: Vec<String>,
}

fn parse_quota_policy(raw: &str) -> std::result::Result<QuotaPolicy, String> {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    match lower.as_str() {
        "wait" | "wait_and_retry" | "wait-and-retry" => Ok(QuotaPolicy::WaitAndRetry),
        "pause" | "checkpoint_and_pause" | "checkpoint-and-pause" => {
            Ok(QuotaPolicy::CheckpointAndPause)
        }
        _ if lower.starts_with("failover:") => {
            let agent_str = &trimmed["failover:".len()..];
            let fallback = parse_agent_kind(agent_str)?;
            Ok(QuotaPolicy::FailoverModel { fallback })
        }
        _ => Err(format!(
            "invalid quota policy '{raw}'; expected wait, pause, or failover:<agent>"
        )),
    }
}

fn parse_on_off(raw: &str) -> std::result::Result<bool, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "on" | "true" | "yes" | "1" | "enable" | "enabled" => Ok(true),
        "off" | "false" | "no" | "0" | "disable" | "disabled" => Ok(false),
        _ => Err(format!("invalid state '{raw}'; expected on or off")),
    }
}

fn parse_swarm_pattern_kind(raw: &str) -> std::result::Result<SwarmPatternKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fanout" | "parallel" | "parallel_fan_out" => Ok(SwarmPatternKind::FanOut),
        "tournament" | "best_of_n" | "best-of-n" | "megacook" => Ok(SwarmPatternKind::Tournament),
        "rat" | "fuzz" | "adversarial_rat_fuzz" => Ok(SwarmPatternKind::Rat),
        "redteam" | "red_team" | "red-team" | "cross_model_red_team" => {
            Ok(SwarmPatternKind::RedTeam)
        }
        _ => Err(format!(
            "invalid swarm pattern '{raw}'; expected one of: fanout, tournament, rat, redteam"
        )),
    }
}

fn parse_artifact_kind(raw: &str) -> std::result::Result<ArtifactKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "markdown" | "md" => Ok(ArtifactKind::Markdown),
        "html" | "html_single_file" | "html-single-file" => Ok(ArtifactKind::HtmlSingleFile),
        "webapp" | "web_app_dir" | "web-app-dir" => Ok(ArtifactKind::WebAppDir),
        "diff" => Ok(ArtifactKind::Diff),
        "screenshot" | "png" => Ok(ArtifactKind::Screenshot),
        "replay_seed" | "replay-seed" | "seed" => Ok(ArtifactKind::ReplaySeed),
        _ => Err(format!(
            "invalid artifact kind '{raw}'; expected one of: markdown, html, webapp, diff, screenshot, replay_seed"
        )),
    }
}

fn parse_remote_transport(raw: &str) -> std::result::Result<RemoteTransport, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "ssh" => Ok(RemoteTransport::Ssh),
        "tailscale" | "ts" => Ok(RemoteTransport::Tailscale),
        "local" => Ok(RemoteTransport::Local),
        _ => Err(format!(
            "invalid remote transport '{raw}'; expected ssh or tailscale"
        )),
    }
}

fn resolve_socket_path(cli_socket: Option<&Path>) -> PathBuf {
    cli_socket
        .map(Path::to_path_buf)
        .unwrap_or_else(default_socket_path)
}

fn resolve_workspace_path(workspace: Option<PathBuf>) -> Result<String> {
    let path = match workspace {
        Some(p) => p,
        None => std::env::current_dir().context("failed to determine current directory")?,
    };
    Ok(path.to_string_lossy().into_owned())
}

fn resolve_xqcd_binary() -> PathBuf {
    if let Ok(exe) = std::env::current_exe()
        && let Some(dir) = exe.parent()
    {
        let sibling = dir.join(if cfg!(windows) { "xqcd.exe" } else { "xqcd" });
        if sibling.is_file() {
            return sibling;
        }
    }
    PathBuf::from("xqcd")
}

async fn connect_client(cli: &Cli) -> Result<XqClient> {
    if cli.ssh.is_some() && cli.socket.is_some() {
        bail!("cannot specify both --ssh and --socket");
    }
    if let Some(target) = &cli.ssh {
        XqClient::connect_ssh(target).await
    } else {
        let socket_path = resolve_socket_path(cli.socket.as_deref());
        XqClient::connect_unix(&socket_path).await
    }
}

fn extract_list<T: DeserializeOwned>(data: &serde_json::Value, key: &str) -> Result<Vec<T>> {
    if data.is_array() {
        return serde_json::from_value(data.clone())
            .with_context(|| format!("failed to decode {key} list"));
    }
    if let Some(inner) = data.get(key) {
        return serde_json::from_value(inner.clone())
            .with_context(|| format!("failed to decode '{key}' list"));
    }
    bail!("unexpected response shape for {key}: {data}");
}

fn extract_object<T: DeserializeOwned>(data: &serde_json::Value, key: &str) -> Option<T> {
    data.get(key)
        .and_then(|v| serde_json::from_value::<T>(v.clone()).ok())
        .or_else(|| serde_json::from_value::<T>(data.clone()).ok())
}

async fn resolve_session_id(client: &mut XqClient, raw: &str) -> Result<SessionId> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Ok(id);
    }

    let data = client.call(DaemonRequest::ListSessions).await?;
    let sessions: Vec<SessionInfo> = extract_list(&data, "sessions")?;
    let prefix = trimmed.to_ascii_lowercase();
    let matches: Vec<&SessionInfo> = sessions
        .iter()
        .filter(|s| s.id.to_string().to_ascii_lowercase().starts_with(&prefix))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id),
        0 => bail!("no session found matching '{raw}'"),
        n => bail!("ambiguous session prefix '{raw}' matched {n} sessions"),
    }
}

async fn resolve_swarm_id(client: &mut XqClient, raw: &str) -> Result<SwarmId> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Ok(id);
    }

    let data = client.call(DaemonRequest::ListSwarms).await?;
    let swarms: Vec<SwarmRun> = extract_list(&data, "swarms")?;
    let prefix = trimmed.to_ascii_lowercase();
    let matches: Vec<&SwarmRun> = swarms
        .iter()
        .filter(|s| s.id.to_string().to_ascii_lowercase().starts_with(&prefix))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id),
        0 => bail!("no swarm found matching '{raw}'"),
        n => bail!("ambiguous swarm prefix '{raw}' matched {n} swarms"),
    }
}

async fn resolve_memory_id(client: &mut XqClient, raw: &str) -> Result<Uuid> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Ok(id);
    }

    let data = client
        .call(DaemonRequest::ListMemories {
            query: None,
            workspace_path: None,
            limit: None,
        })
        .await?;
    let memories: Vec<MemoryEntry> = extract_list(&data, "memories")?;
    let prefix = trimmed.to_ascii_lowercase();
    let matches: Vec<&MemoryEntry> = memories
        .iter()
        .filter(|m| m.id.to_string().to_ascii_lowercase().starts_with(&prefix))
        .collect();
    match matches.len() {
        1 => Ok(matches[0].id),
        0 => bail!("no memory entry found matching '{raw}'"),
        n => bail!("ambiguous memory id prefix '{raw}' matched {n} entries"),
    }
}

fn extract_one_for_all_config(data: &serde_json::Value) -> Result<OneForAllConfig> {
    extract_object::<OneForAllConfig>(data, "config")
        .ok_or_else(|| anyhow::anyhow!("unexpected One-for-All config response: {data}"))
}

fn print_one_for_all_config(config: &OneForAllConfig) {
    println!(
        "One-for-All:  {}",
        if config.enabled { "ON" } else { "OFF" }
    );
    println!(
        "Share MCP:    {}",
        if config.share_mcp { "yes" } else { "no" }
    );
    println!(
        "Share Skills: {}",
        if config.share_skills { "yes" } else { "no" }
    );
    println!(
        "Share Memory: {}",
        if config.share_memory { "yes" } else { "no" }
    );
    if !config.agent_modes.is_empty() {
        println!();
        let rows: Vec<Vec<String>> = config
            .agent_modes
            .iter()
            .map(|(agent, mode)| vec![agent.clone(), mode.as_str().to_string()])
            .collect();
        print_table(&["AGENT", "KNOWLEDGE MODE"], &rows);
    }
}

fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut widths: Vec<usize> = headers.iter().map(|h| h.len()).collect();
    for row in rows {
        for (idx, cell) in row.iter().enumerate() {
            if idx < widths.len() {
                widths[idx] = widths[idx].max(cell.len());
            }
        }
    }

    let format_row = |cells: &[String]| -> String {
        cells
            .iter()
            .enumerate()
            .map(|(i, cell)| {
                let width = widths.get(i).copied().unwrap_or(0);
                if i + 1 == cells.len() {
                    cell.clone()
                } else {
                    format!("{cell:<width$}")
                }
            })
            .collect::<Vec<_>>()
            .join(" | ")
    };

    let header_cells: Vec<String> = headers.iter().map(|h| (*h).to_string()).collect();
    println!("{}", format_row(&header_cells));
    let sep: Vec<String> = widths.iter().map(|w| "-".repeat(*w)).collect();
    println!("{}", sep.join("-+-"));
    for row in rows {
        println!("{}", format_row(row));
    }
}

fn print_json(value: &serde_json::Value) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn mode_str(mode: SessionMode) -> &'static str {
    match mode {
        SessionMode::Gui => "gui",
        SessionMode::Terminal => "term",
    }
}

fn artifact_kind_str(kind: ArtifactKind) -> &'static str {
    match kind {
        ArtifactKind::Markdown => "markdown",
        ArtifactKind::HtmlSingleFile => "html",
        ArtifactKind::WebAppDir => "webapp",
        ArtifactKind::Diff => "diff",
        ArtifactKind::Screenshot => "screenshot",
        ArtifactKind::ReplaySeed => "replay_seed",
    }
}

fn transport_str(transport: RemoteTransport) -> &'static str {
    match transport {
        RemoteTransport::Local => "local",
        RemoteTransport::Ssh => "ssh",
        RemoteTransport::Tailscale => "tailscale",
    }
}

fn chat_role_str(role: ChatRole) -> &'static str {
    match role {
        ChatRole::User => "user",
        ChatRole::Assistant => "assistant",
        ChatRole::Thought => "thought",
        ChatRole::ToolCall => "tool_call",
        ChatRole::ToolResult => "tool_result",
        ChatRole::System => "system",
        ChatRole::ApprovalRequest => "approval_request",
    }
}

fn pattern_summary(pattern: &SwarmPattern) -> String {
    match pattern {
        SwarmPattern::ParallelFanOut => "fanout".to_string(),
        SwarmPattern::TournamentBestOfN { versions } => format!("tournament({versions})"),
        SwarmPattern::AdversarialRatFuzz { seeds } => format!("rat({seeds})"),
        SwarmPattern::CrossModelRedTeam => "redteam".to_string(),
    }
}

fn print_providers_table(providers: &[ProviderStatus]) {
    if providers.is_empty() {
        println!("No providers reported.");
        return;
    }
    let rows: Vec<Vec<String>> = providers
        .iter()
        .map(|p| {
            vec![
                p.agent.as_str().to_string(),
                p.agent.display_name().to_string(),
                p.binary_name.clone(),
                if p.installed { "yes" } else { "no" }.to_string(),
                p.version.clone().unwrap_or_else(|| "-".to_string()),
                p.binary_path.clone().unwrap_or_else(|| "-".to_string()),
            ]
        })
        .collect();
    print_table(
        &[
            "AGENT",
            "PROVIDER",
            "BINARY",
            "INSTALLED",
            "VERSION",
            "PATH",
        ],
        &rows,
    );
}

fn decode_capture_payload(data: &serde_json::Value) -> Result<String> {
    use base64::Engine;

    let decode_b64 = |b64: &str| -> Result<String> {
        let cleaned = b64.trim();
        let bytes = base64::engine::general_purpose::STANDARD
            .decode(cleaned)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE.decode(cleaned))
            .context("failed to decode base64 screen capture")?;
        Ok(String::from_utf8_lossy(&bytes).into_owned())
    };

    match data {
        serde_json::Value::String(s) => decode_b64(s),
        serde_json::Value::Object(map) => {
            for key in [
                "data_b64",
                "screen_b64",
                "capture_b64",
                "content_b64",
                "output_b64",
                "b64",
            ] {
                if let Some(val) = map.get(key).and_then(|v| v.as_str()) {
                    return decode_b64(val);
                }
            }
            for key in ["text", "screen", "capture", "content", "output"] {
                if let Some(val) = map.get(key).and_then(|v| v.as_str()) {
                    return Ok(val.to_string());
                }
            }
            Ok(serde_json::to_string_pretty(data)?)
        }
        _ => Ok(serde_json::to_string_pretty(data)?),
    }
}

async fn handle_daemon_start(
    socket_override: Option<&Path>,
    db: Option<&Path>,
    json_out: bool,
) -> Result<()> {
    let socket_path = resolve_socket_path(socket_override);
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent).with_context(|| {
            format!(
                "failed to create socket parent directory {}",
                parent.display()
            )
        })?;
    }

    if let Ok(mut client) = XqClient::connect_unix(&socket_path).await
        && client.call(DaemonRequest::Ping).await.is_ok()
    {
        if json_out {
            print_json(&serde_json::json!({
                "status": "already_running",
                "socket_path": socket_path.display().to_string(),
            }))?;
        } else {
            println!("xqcd is already running at {}", socket_path.display());
        }
        return Ok(());
    }

    let xqcd_bin = resolve_xqcd_binary();
    let mut cmd = std::process::Command::new(&xqcd_bin);
    cmd.arg("serve")
        .arg("--socket")
        .arg(&socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    if let Some(db_path) = db {
        if let Some(parent) = db_path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create db parent directory {}", parent.display())
            })?;
        }
        cmd.arg("--db").arg(db_path);
    }

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn xqcd using '{}'", xqcd_bin.display()))?;
    let pid = child.id();

    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
        if let Ok(mut client) = XqClient::connect_unix(&socket_path).await
            && client.call(DaemonRequest::Ping).await.is_ok()
        {
            if json_out {
                print_json(&serde_json::json!({
                    "status": "started",
                    "pid": pid,
                    "socket_path": socket_path.display().to_string(),
                }))?;
            } else {
                println!(
                    "Started xqcd (pid {pid}) listening on {}",
                    socket_path.display()
                );
            }
            return Ok(());
        }

        if let Some(status) = child
            .try_wait()
            .context("failed to poll xqcd child process status")?
        {
            bail!("xqcd exited prematurely with status {status}");
        }

        if tokio::time::Instant::now() >= deadline {
            bail!(
                "timed out after 3s waiting for xqcd at {} to respond to ping",
                socket_path.display()
            );
        }

        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = Cli::parse();

    if let Command::Daemon {
        action: DaemonCommand::Start(args),
    } = &cli.command
    {
        if cli.ssh.is_some() {
            bail!("`xqc daemon start` only supports local Unix sockets (omit --ssh)");
        }
        return handle_daemon_start(cli.socket.as_deref(), args.db.as_deref(), cli.json).await;
    }

    if matches!(cli.command, Command::Mcp) {
        let target = DaemonTarget::from_options(cli.socket, cli.ssh)?;
        return mcp::run_stdio(target).await;
    }

    if let Command::Doctor(args) = cli.command {
        let target = DaemonTarget::from_options(cli.socket, cli.ssh)?;
        let workspace = match args.workspace {
            Some(p) => p,
            None => std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
        };
        let report = doctor::run_doctor(&target, workspace).await;
        if cli.json {
            print_json(&serde_json::to_value(&report)?)?;
        } else {
            print!("{}", report.render_human());
        }
        let _ = std::io::stdout().flush();
        if !report.healthy {
            std::process::exit(1);
        }
        return Ok(());
    }

    let mut client = connect_client(&cli).await?;

    match cli.command {
        Command::Daemon {
            action: DaemonCommand::Start(_),
        }
        | Command::Mcp
        | Command::Doctor(_) => unreachable!("handled above"),
        Command::Daemon {
            action: DaemonCommand::Stop(args),
        } => {
            let data = client
                .call(DaemonRequest::Shutdown {
                    clear_sessions: args.clear,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else if args.clear {
                println!("Shutting down xqcd daemon (clearing sessions).");
            } else {
                println!("Shutting down xqcd daemon.");
            }
        }
        Command::Ping => {
            let data = client.call(DaemonRequest::Ping).await?;
            if cli.json {
                print_json(&data)?;
            } else {
                println!("pong");
            }
        }
        Command::Status => {
            let data = client.call(DaemonRequest::DaemonStatus).await?;
            if cli.json {
                print_json(&data)?;
            } else if let Some(status) = extract_object::<DaemonStatusInfo>(&data, "status") {
                println!("xqcd v{} (pid {})", status.version, status.pid);
                println!("Socket:          {}", status.socket_path);
                println!(
                    "Artifact Server: {}",
                    status.artifact_server_url.as_deref().unwrap_or("(none)")
                );
                println!("Active Sessions: {}", status.active_sessions);
                println!("Active Swarms:   {}", status.active_swarms);
                println!("Uptime:          {}s", status.uptime_secs);
                if !status.providers.is_empty() {
                    println!();
                    print_providers_table(&status.providers);
                }
            } else {
                print_json(&data)?;
            }
        }
        Command::Providers => {
            let data = client.call(DaemonRequest::ListProviders).await?;
            if cli.json {
                print_json(&data)?;
            } else {
                let providers: Vec<ProviderStatus> = extract_list(&data, "providers")?;
                print_providers_table(&providers);
            }
        }
        Command::New(args) => {
            let workspace_path = resolve_workspace_path(args.workspace)?;
            let command = if args.command.is_empty() {
                None
            } else {
                Some(args.command)
            };
            let data = client
                .call(DaemonRequest::CreateSession {
                    label: args.label,
                    workspace_path,
                    mode: args.mode,
                    agent: args.agent,
                    model: args.model,
                    command,
                    parent_id: None,
                    die_with_parent: false,
                    quota_policy: args.quota_policy,
                    cols: None,
                    rows: None,
                })
                .await?;

            if cli.json {
                print_json(&data)?;
            } else if let Some(session) = extract_object::<SessionInfo>(&data, "session") {
                println!(
                    "Created session {} ({}, {}, {}) label={:?} workspace={}",
                    session.id,
                    session.state.badge(),
                    mode_str(session.mode),
                    session.agent.as_str(),
                    session.label,
                    session.workspace_path
                );
            } else {
                print_json(&data)?;
            }
        }
        Command::Ls => {
            let data = client.call(DaemonRequest::ListSessions).await?;
            if cli.json {
                print_json(&data)?;
            } else {
                let mut sessions: Vec<SessionInfo> = extract_list(&data, "sessions")?;
                sessions.sort_by(|a, b| {
                    a.state
                        .inbox_priority()
                        .cmp(&b.state.inbox_priority())
                        .then_with(|| b.updated_at.cmp(&a.updated_at))
                });
                if sessions.is_empty() {
                    println!("No active sessions.");
                } else {
                    let rows: Vec<Vec<String>> = sessions
                        .iter()
                        .map(|s| {
                            vec![
                                s.id.to_string(),
                                s.state.badge().to_string(),
                                mode_str(s.mode).to_string(),
                                s.agent.as_str().to_string(),
                                s.label.clone(),
                                format!("${:.4}", s.telemetry.estimated_cost_usd),
                                s.cwd.clone().unwrap_or_else(|| s.workspace_path.clone()),
                            ]
                        })
                        .collect();
                    print_table(
                        &["ID", "STATE", "MODE", "AGENT", "LABEL", "COST", "CWD"],
                        &rows,
                    );
                }
            }
        }
        Command::Send(args) => {
            if args.wait && args.timeout == 0 {
                bail!("--timeout must be at least 1 second");
            }
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let prompt = args.prompt.join(" ");
            let attachments = attachment_inputs_from_paths(&args.attach)?;
            let attachment_count = attachments.len();
            let prompt_is_empty = prompt.is_empty();
            let prev_count = if args.wait {
                Some(fetch_message_count(&mut client, session_id).await?)
            } else {
                None
            };
            let data = client
                .call(DaemonRequest::SendPrompt {
                    session_id,
                    prompt,
                    attachments,
                })
                .await?;
            if args.wait {
                let outcome = wait_for_session_reply(
                    &mut client,
                    session_id,
                    prev_count,
                    Duration::from_secs(args.timeout),
                    DEFAULT_WAIT_POLL_INTERVAL,
                )
                .await?;
                if cli.json {
                    print_json(&serde_json::json!({
                        "session_id": session_id,
                        "prompt_result": data,
                        "state": outcome.session.state.badge(),
                        "session": outcome.session,
                        "reply": outcome.reply,
                        "reply_text": outcome.reply_text(),
                        "messages_count": outcome.messages.len(),
                    }))?;
                } else {
                    print_wait_outcome(&outcome);
                }
            } else if cli.json {
                print_json(&data)?;
            } else if attachment_count == 0 {
                println!("Sent prompt to session {session_id}");
            } else if prompt_is_empty {
                println!("Sent {attachment_count} attachment(s) to session {session_id}");
            } else {
                println!(
                    "Sent prompt with {attachment_count} attachment(s) to session {session_id}"
                );
            }
        }
        Command::Capture(args) => {
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let data = client
                .call(DaemonRequest::CaptureScreen {
                    session_id,
                    max_bytes: args.max_bytes,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else {
                let text = decode_capture_payload(&data)?;
                if text.ends_with('\n') || text.is_empty() {
                    print!("{text}");
                } else {
                    println!("{text}");
                }
            }
        }
        Command::Messages(args) => {
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let data = client
                .call(DaemonRequest::GetMessages { session_id })
                .await?;
            let messages: Vec<ChatMessage> = extract_list(&data, "messages")?;
            let slice = match args.tail {
                Some(n) if n < messages.len() => &messages[messages.len() - n..],
                _ => &messages[..],
            };
            if cli.json {
                if args.tail.is_some() {
                    print_json(&serde_json::to_value(slice)?)?;
                } else {
                    print_json(&data)?;
                }
            } else if slice.is_empty() {
                println!("No chat messages for session {session_id}.");
            } else {
                for msg in slice {
                    println!("{}", format_chat_message(msg));
                }
            }
        }
        Command::Wait(args) => {
            if args.timeout == 0 {
                bail!("--timeout must be at least 1 second");
            }
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let outcome = wait_for_session_reply(
                &mut client,
                session_id,
                None,
                Duration::from_secs(args.timeout),
                DEFAULT_WAIT_POLL_INTERVAL,
            )
            .await?;
            if cli.json {
                print_json(&outcome.to_json_value())?;
            } else {
                print_wait_outcome(&outcome);
            }
        }
        Command::Approve(args) => {
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let approved = !args.deny;
            let data = client
                .call(DaemonRequest::ApproveAction {
                    session_id,
                    approved,
                    note: args.note,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else {
                let verb = if approved { "Approved" } else { "Denied" };
                println!("{verb} pending action for session {session_id}");
            }
        }
        Command::Handoff(args) => {
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let data = client
                .call(DaemonRequest::HandoffSession {
                    session_id,
                    target_agent: args.to,
                    target_model: args.model,
                    reason: args.reason,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else if let Some(packet) = extract_object::<HandoffPacket>(&data, "packet") {
                print!("{}", packet.render_markdown());
            } else {
                println!("Handed off session {session_id} to {}", args.to.as_str());
            }
        }
        Command::Kill(args) => {
            let session_id = resolve_session_id(&mut client, &args.session_id).await?;
            let data = client
                .call(DaemonRequest::KillSession { session_id })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else {
                println!("Killed session {session_id}");
            }
        }
        Command::Git { action } => match action {
            GitCommand::Status(args) => {
                let workspace_path = resolve_workspace_path(args.workspace)?;
                let data = client
                    .call(DaemonRequest::GetGitStatus {
                        session_id: None,
                        workspace_path: Some(workspace_path),
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(snapshot) = extract_object::<GitStatusSnapshot>(&data, "status")
                {
                    print_git_status(&snapshot);
                } else {
                    print_json(&data)?;
                }
            }
            GitCommand::Diff(args) => {
                let workspace_path = args.workspace.to_string_lossy().into_owned();
                let data = client
                    .call(DaemonRequest::GetGitDiff {
                        session_id: None,
                        workspace_path: Some(workspace_path),
                        file_path: args.path,
                        staged: args.staged,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(diff) = extract_object::<GitDiffResult>(&data, "diff") {
                    if diff.diff.is_empty() {
                        println!("No diff.");
                    } else if diff.diff.ends_with('\n') {
                        print!("{}", diff.diff);
                    } else {
                        println!("{}", diff.diff);
                    }
                    if diff.truncated {
                        eprintln!("(diff truncated)");
                    }
                } else {
                    print_json(&data)?;
                }
            }
        },
        Command::Swarm { action } => match action {
            SwarmCommand::Start(args) => {
                if let Some(0) = args.versions {
                    bail!("--versions must be at least 1");
                }
                let workspace_path = resolve_workspace_path(args.workspace)?;
                let pattern = match args.pattern {
                    SwarmPatternKind::FanOut => SwarmPattern::ParallelFanOut,
                    SwarmPatternKind::Tournament => SwarmPattern::TournamentBestOfN {
                        versions: args.versions.unwrap_or(3),
                    },
                    SwarmPatternKind::Rat => SwarmPattern::AdversarialRatFuzz {
                        seeds: args.versions.unwrap_or(5),
                    },
                    SwarmPatternKind::RedTeam => SwarmPattern::CrossModelRedTeam,
                };
                let agents = if args.agents.is_empty() {
                    vec![AgentKind::Agy, AgentKind::Claude, AgentKind::Codex]
                } else {
                    args.agents
                };
                let data = client
                    .call(DaemonRequest::StartSwarm {
                        mission: args.mission,
                        workspace_path,
                        pattern,
                        agents,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(swarm) = extract_object::<SwarmRun>(&data, "swarm") {
                    println!(
                        "Started swarm {} ({}) with {} worker(s)",
                        swarm.id,
                        pattern_summary(&swarm.pattern),
                        swarm.workers.len()
                    );
                } else {
                    print_json(&data)?;
                }
            }
            SwarmCommand::Ls => {
                let data = client.call(DaemonRequest::ListSwarms).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let swarms: Vec<SwarmRun> = extract_list(&data, "swarms")?;
                    if swarms.is_empty() {
                        println!("No swarms found.");
                    } else {
                        let rows: Vec<Vec<String>> = swarms
                            .iter()
                            .map(|s| {
                                vec![
                                    s.id.to_string(),
                                    pattern_summary(&s.pattern),
                                    s.workers.len().to_string(),
                                    s.base_commit.clone(),
                                    s.mission.clone(),
                                ]
                            })
                            .collect();
                        print_table(
                            &["ID", "PATTERN", "WORKERS", "BASE COMMIT", "MISSION"],
                            &rows,
                        );
                    }
                }
            }
            SwarmCommand::Overcooked(args) => {
                let swarm_id = resolve_swarm_id(&mut client, &args.swarm_id).await?;
                let data = client
                    .call(DaemonRequest::OvercookedRollback { swarm_id })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Rolled back swarm {swarm_id}");
                }
            }
        },
        Command::Skills(args) => match args.action {
            Some(SkillsCommand::Sync(sub)) => {
                let workspace_path = resolve_workspace_path(sub.workspace.or(args.workspace))?;
                let data = client
                    .call(DaemonRequest::SyncHub { workspace_path })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_skills_sync_output(&data)?;
                }
            }
            Some(SkillsCommand::Ls(sub)) => {
                let workspace_path = resolve_workspace_path(sub.workspace.or(args.workspace))?;
                let data = client
                    .call(DaemonRequest::ListSkills { workspace_path })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_skills_output(&data)?;
                }
            }
            None if args.sync => {
                let workspace_path = resolve_workspace_path(args.workspace)?;
                let data = client
                    .call(DaemonRequest::SyncHub { workspace_path })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_skills_sync_output(&data)?;
                }
            }
            None => {
                let workspace_path = resolve_workspace_path(args.workspace)?;
                let data = client
                    .call(DaemonRequest::ListSkills { workspace_path })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_skills_output(&data)?;
                }
            }
        },
        Command::Artifacts { action } => match action {
            ArtifactsCommand::Ls => {
                let data = client.call(DaemonRequest::ListArtifacts).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let artifacts: Vec<ArtifactRef> = extract_list(&data, "artifacts")?;
                    if artifacts.is_empty() {
                        println!("No artifacts registered.");
                    } else {
                        let rows: Vec<Vec<String>> = artifacts
                            .iter()
                            .map(|a| {
                                vec![
                                    a.id.to_string(),
                                    artifact_kind_str(a.kind).to_string(),
                                    a.title.clone(),
                                    a.path.clone(),
                                    a.preview_url.clone().unwrap_or_else(|| "-".to_string()),
                                ]
                            })
                            .collect();
                        print_table(&["ID", "KIND", "TITLE", "PATH", "PREVIEW URL"], &rows);
                    }
                }
            }
            ArtifactsCommand::Add(args) => {
                let session_id = match &args.session {
                    Some(raw) => Some(resolve_session_id(&mut client, raw).await?),
                    None => None,
                };
                let data = client
                    .call(DaemonRequest::RegisterArtifact {
                        session_id,
                        title: args.title,
                        kind: args.kind,
                        path: args.path,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(artifact) = extract_object::<ArtifactRef>(&data, "artifact") {
                    println!(
                        "Registered artifact {} ({}) {}",
                        artifact.id,
                        artifact_kind_str(artifact.kind),
                        artifact.title
                    );
                } else {
                    print_json(&data)?;
                }
            }
        },
        Command::Remote { action } => match action {
            RemoteCommand::Ls => {
                let data = client.call(DaemonRequest::ListRemotes).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let remotes: Vec<RemoteHostConfig> = extract_list(&data, "remotes")?;
                    if remotes.is_empty() {
                        println!("No remote hosts configured.");
                    } else {
                        let rows: Vec<Vec<String>> = remotes
                            .iter()
                            .map(|r| {
                                vec![
                                    r.name.clone(),
                                    transport_str(r.transport).to_string(),
                                    r.target.clone(),
                                    if r.online { "yes" } else { "no" }.to_string(),
                                ]
                            })
                            .collect();
                        print_table(&["NAME", "TRANSPORT", "TARGET", "ONLINE"], &rows);
                    }
                }
            }
            RemoteCommand::Add(args) => {
                let data = client
                    .call(DaemonRequest::AddRemote {
                        name: args.name,
                        transport: args.transport,
                        target: args.target,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(remote) = extract_object::<RemoteHostConfig>(&data, "remote") {
                    println!(
                        "Added remote {} ({} -> {})",
                        remote.name,
                        transport_str(remote.transport),
                        remote.target
                    );
                } else {
                    print_json(&data)?;
                }
            }
            RemoteCommand::Pair(args) => {
                let data = client
                    .call(DaemonRequest::CreatePairingTicket {
                        ttl_secs: args.ttl,
                        label: args.label,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(ticket) = extract_object::<PairingTicket>(&data, "ticket") {
                    print_pairing_ticket(&ticket);
                } else {
                    print_json(&data)?;
                }
            }
            RemoteCommand::Devices => {
                let data = client.call(DaemonRequest::ListPairedDevices).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let devices: Vec<PairedDevice> = extract_list(&data, "devices")?;
                    print_paired_devices(&devices);
                }
            }
            RemoteCommand::Revoke(args) => {
                let device_id = resolve_device_id(&mut client, &args.device_id).await?;
                let data = client
                    .call(DaemonRequest::RevokePairedDevice { device_id })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(device) = extract_object::<PairedDevice>(&data, "device") {
                    println!(
                        "Revoked device {} ({}, {})",
                        device.device_id, device.device_name, device.platform
                    );
                } else {
                    println!("Revoked device {device_id}");
                }
            }
        },
        Command::Voice { action } => match action {
            VoiceCommand::Status => {
                let data = client.call(DaemonRequest::VoiceStatus).await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(status) = extract_object::<VoiceCaptureStatus>(&data, "status") {
                    print_voice_status(&status);
                } else {
                    print_json(&data)?;
                }
            }
            VoiceCommand::Transcribe(args) => {
                let session_id = match &args.session {
                    Some(raw) => Some(resolve_session_id(&mut client, raw).await?),
                    None => None,
                };
                let data = client
                    .call(DaemonRequest::TranscribeVoiceFile {
                        audio_path: args.audio_path,
                        session_id,
                        auto_send: args.send,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    print_transcript(&data, session_id, args.send)?;
                }
            }
            VoiceCommand::Record(args) => {
                let session_id = match &args.session {
                    Some(raw) => Some(resolve_session_id(&mut client, raw).await?),
                    None => None,
                };
                let start = client.call(DaemonRequest::StartVoiceCapture).await?;
                if !cli.json {
                    eprintln!("Recording for {}s... (Ctrl-C to stop early)", args.duration);
                }
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_secs(args.duration)) => {}
                    _ = tokio::signal::ctrl_c() => {
                        if !cli.json {
                            eprintln!("Stopping early.");
                        }
                    }
                }
                let data = client
                    .call(DaemonRequest::StopVoiceCapture {
                        session_id,
                        auto_send: args.send,
                    })
                    .await?;
                if cli.json {
                    print_json(&serde_json::json!({
                        "capture": start,
                        "transcript": data,
                    }))?;
                } else {
                    print_transcript(&data, session_id, args.send)?;
                }
            }
        },
        Command::Project { action } => match action {
            ProjectCommand::List => {
                let data = client.call(DaemonRequest::ListProjects).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let projects: Vec<ProjectRecord> = extract_list(&data, "projects")?;
                    if projects.is_empty() {
                        println!("No registered projects.");
                    } else {
                        let rows: Vec<Vec<String>> = projects
                            .iter()
                            .map(|p| {
                                vec![
                                    p.name.clone(),
                                    p.verification_status.badge_label().to_string(),
                                    p.goal.clone().unwrap_or_else(|| "-".to_string()),
                                    p.path.clone(),
                                    p.updated_at.format("%Y-%m-%d %H:%M:%S").to_string(),
                                ]
                            })
                            .collect();
                        print_table(&["NAME", "VERIFY", "GOAL", "PATH", "UPDATED"], &rows);
                    }
                }
            }
            ProjectCommand::Add(args) => {
                let data = client
                    .call(DaemonRequest::AddProject {
                        path: args.path.clone(),
                        name: args.name,
                        create_dir: args.create_dir,
                        git_init: args.git_init,
                        goal: args.goal,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(project) = extract_object::<ProjectRecord>(&data, "project") {
                    println!("Added project {:?} ({})", project.name, project.path);
                } else {
                    println!("Added project {}", args.path);
                }
            }
            ProjectCommand::Remove(args) => {
                let data = client
                    .call(DaemonRequest::RemoveProject {
                        path: args.path.clone(),
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Removed project {}", args.path);
                }
            }
            ProjectCommand::Steer(args) => {
                let direction = args.direction.join(" ");
                let data = client
                    .call(DaemonRequest::SteerProject {
                        path: args.path.clone(),
                        direction: direction.clone(),
                        abort_active_swarms: args.abort_swarms,
                        redirect_workers: !args.no_redirect,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let redirected = data["redirected_sessions"]
                        .as_array()
                        .map(|a| a.len())
                        .unwrap_or(0);
                    let aborted = data["aborted_swarms"]
                        .as_array()
                        .map(|a| a.len())
                        .unwrap_or(0);
                    println!(
                        "Steered project {} -> {:?} (redirected {} worker(s), aborted {} swarm(s)).",
                        args.path, direction, redirected, aborted
                    );
                }
            }
            ProjectCommand::Verify(args) => {
                let data = client
                    .call(DaemonRequest::VerifyProject {
                        path: args.path.clone(),
                        command: args.cmd,
                        timeout_secs: args.timeout,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let passed = data["check"]["passed"].as_bool().unwrap_or(false);
                    let exit_code = data["check"]["exit_code"]
                        .as_i64()
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string());
                    let duration_ms = data["check"]["duration_ms"].as_u64().unwrap_or(0);
                    let cmd = data["check"]["command"].as_str().unwrap_or("");
                    let verdict = if passed { "PROVEN ✓" } else { "FAILED ✗" };
                    println!(
                        "[{verdict}] `{cmd}` (exit {exit_code}, {duration_ms}ms) in {}",
                        args.path
                    );
                    if let Some(summary) = data["check"]["summary"].as_str()
                        && !summary.trim().is_empty()
                    {
                        println!("{summary}");
                    }
                }
            }
        },
        Command::Assistant(args) => {
            if args.wait && args.timeout == 0 {
                bail!("--timeout must be at least 1 second");
            }
            let workspace_path = args.workspace.map(|p| p.to_string_lossy().into_owned());
            let assistant_data = client
                .call(DaemonRequest::GetOrCreateAssistant {
                    workspace_path,
                    agent: args.agent,
                    model: args.model,
                })
                .await?;
            let extract_assistant_id = || {
                extract_object::<SessionInfo>(&assistant_data, "session")
                    .map(|s| s.id)
                    .or_else(|| {
                        assistant_data
                            .get("id")
                            .or_else(|| assistant_data.get("session_id"))
                            .or_else(|| assistant_data.get("session").and_then(|s| s.get("id")))
                            .and_then(|v| v.as_str())
                            .and_then(|s| Uuid::parse_str(s).ok())
                    })
                    .ok_or_else(|| {
                        anyhow::anyhow!(
                            "could not determine assistant session id from response: {assistant_data}"
                        )
                    })
            };
            let prompt = args.prompt.join(" ");
            if prompt.trim().is_empty() {
                if args.wait {
                    let session_id = extract_assistant_id()?;
                    let outcome = wait_for_session_reply(
                        &mut client,
                        session_id,
                        None,
                        Duration::from_secs(args.timeout),
                        DEFAULT_WAIT_POLL_INTERVAL,
                    )
                    .await?;
                    if cli.json {
                        print_json(&serde_json::json!({
                            "assistant": assistant_data,
                            "state": outcome.session.state.badge(),
                            "session": outcome.session,
                            "reply": outcome.reply,
                            "reply_text": outcome.reply_text(),
                            "messages_count": outcome.messages.len(),
                        }))?;
                    } else {
                        print_wait_outcome(&outcome);
                    }
                } else if cli.json {
                    print_json(&assistant_data)?;
                } else if let Some(session) =
                    extract_object::<SessionInfo>(&assistant_data, "session")
                {
                    println!(
                        "Assistant {} ({}, {}) label={:?} workspace={}",
                        session.id,
                        session.state.badge(),
                        session.agent.as_str(),
                        session.label,
                        session.workspace_path
                    );
                } else {
                    print_json(&assistant_data)?;
                }
            } else {
                let session_id = extract_assistant_id()?;
                let prev_count = if args.wait {
                    Some(fetch_message_count(&mut client, session_id).await?)
                } else {
                    None
                };
                let send_data = client
                    .call(DaemonRequest::SendPrompt {
                        session_id,
                        prompt,
                        attachments: Vec::new(),
                    })
                    .await?;
                if args.wait {
                    let outcome = wait_for_session_reply(
                        &mut client,
                        session_id,
                        prev_count,
                        Duration::from_secs(args.timeout),
                        DEFAULT_WAIT_POLL_INTERVAL,
                    )
                    .await?;
                    if cli.json {
                        print_json(&serde_json::json!({
                            "assistant": assistant_data,
                            "prompt_result": send_data,
                            "state": outcome.session.state.badge(),
                            "session": outcome.session,
                            "reply": outcome.reply,
                            "reply_text": outcome.reply_text(),
                            "messages_count": outcome.messages.len(),
                        }))?;
                    } else {
                        print_wait_outcome(&outcome);
                    }
                } else if cli.json {
                    print_json(&serde_json::json!({
                        "assistant": assistant_data,
                        "prompt_result": send_data,
                    }))?;
                } else {
                    println!("Sent prompt to Shepherd assistant {session_id}");
                }
            }
        }
        Command::Broadcast(args) => {
            let prompt = args.prompt.join(" ");
            let workspace_path = args.workspace.map(|p| p.to_string_lossy().into_owned());
            let data = client
                .call(DaemonRequest::BroadcastPrompt {
                    prompt,
                    workspace_path,
                    exclude_session_id: None,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else if let Some(count) = data.get("sent_count").and_then(|v| v.as_u64()) {
                println!("Broadcast prompt to {count} active agent session(s)");
            } else if let Some(ids) = data.get("session_ids").and_then(|v| v.as_array()) {
                println!("Broadcast prompt to {} active agent session(s)", ids.len());
            } else {
                println!("Broadcast prompt sent.");
            }
        }
        Command::Memory { action } => match action {
            MemoryCommand::List(args) => {
                let workspace_path = args.workspace.map(|p| p.to_string_lossy().into_owned());
                let data = client
                    .call(DaemonRequest::ListMemories {
                        query: args.query,
                        workspace_path,
                        limit: args.limit,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let entries: Vec<MemoryEntry> = extract_list(&data, "memories")?;
                    if entries.is_empty() {
                        println!("No shared memories found.");
                    } else {
                        let rows: Vec<Vec<String>> = entries
                            .iter()
                            .map(|m| {
                                let preview = if m.content.chars().count() > 64 {
                                    let truncated: String = m.content.chars().take(61).collect();
                                    format!("{truncated}...")
                                } else {
                                    m.content.clone()
                                };
                                vec![
                                    m.id.to_string(),
                                    m.key.clone(),
                                    if m.tags.is_empty() {
                                        "-".to_string()
                                    } else {
                                        m.tags.join(",")
                                    },
                                    m.workspace_path.clone().unwrap_or_else(|| "*".to_string()),
                                    preview,
                                ]
                            })
                            .collect();
                        print_table(&["ID", "KEY", "TAGS", "WORKSPACE", "CONTENT"], &rows);
                    }
                }
            }
            MemoryCommand::Set(args) => {
                let content = args.content.join(" ");
                let tags = normalize_tags(args.tags);
                let workspace_path = args.workspace.map(|p| p.to_string_lossy().into_owned());
                let data = client
                    .call(DaemonRequest::PutMemory {
                        key: args.key.clone(),
                        content,
                        tags,
                        workspace_path,
                        source_session_id: None,
                        source_agent: None,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(entry) = extract_object::<MemoryEntry>(&data, "memory")
                    .or_else(|| extract_object::<MemoryEntry>(&data, "entry"))
                {
                    println!("Saved memory {} (key={:?})", entry.id, entry.key);
                } else {
                    println!("Saved memory {:?}", args.key);
                }
            }
            MemoryCommand::Delete(args) => {
                let id = resolve_memory_id(&mut client, &args.id).await?;
                let data = client.call(DaemonRequest::DeleteMemory { id }).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Deleted memory {id}");
                }
            }
        },
        Command::OneForAll { action } => match action {
            OneForAllCommand::Status => {
                let data = client.call(DaemonRequest::GetOneForAllConfig).await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let config = extract_one_for_all_config(&data)?;
                    print_one_for_all_config(&config);
                }
            }
            OneForAllCommand::On => {
                let current = client.call(DaemonRequest::GetOneForAllConfig).await?;
                let mut config = extract_one_for_all_config(&current)?;
                config.enabled = true;
                let data = client
                    .call(DaemonRequest::SetOneForAllConfig { config })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("One-for-All mode enabled.");
                }
            }
            OneForAllCommand::Off => {
                let current = client.call(DaemonRequest::GetOneForAllConfig).await?;
                let mut config = extract_one_for_all_config(&current)?;
                config.enabled = false;
                let data = client
                    .call(DaemonRequest::SetOneForAllConfig { config })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("One-for-All mode disabled.");
                }
            }
            OneForAllCommand::Agent(args) => {
                let current = client.call(DaemonRequest::GetOneForAllConfig).await?;
                let mut config = extract_one_for_all_config(&current)?;
                config
                    .agent_modes
                    .insert(args.agent.as_str().to_string(), args.mode);
                let data = client
                    .call(DaemonRequest::SetOneForAllConfig { config })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!(
                        "Set {} knowledge mode to {}",
                        args.agent.as_str(),
                        args.mode.as_str()
                    );
                }
            }
        },
        Command::Session { action } => match action {
            SessionCommand::Knowledge(args) => {
                let session_id = resolve_session_id(&mut client, &args.session_id).await?;
                let data = client
                    .call(DaemonRequest::SetSessionKnowledgeMode {
                        session_id,
                        mode: args.mode,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!(
                        "Set session {session_id} knowledge mode to {}",
                        args.mode.as_str()
                    );
                }
            }
            SessionCommand::Party(args) => {
                let session_id = resolve_session_id(&mut client, &args.session_id).await?;
                let data = client
                    .call(DaemonRequest::SetSessionPartyMode {
                        session_id,
                        enabled: args.enabled,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!(
                        "Party mode {} for session {session_id}",
                        if args.enabled { "ON" } else { "OFF" }
                    );
                }
            }
            SessionCommand::Model(args) => {
                let model = args.model.trim().to_string();
                if model.is_empty() {
                    bail!("model must not be empty");
                }
                let session_id = resolve_session_id(&mut client, &args.session_id).await?;
                let data = client
                    .call(DaemonRequest::SetSessionModel {
                        session_id,
                        agent: args.agent,
                        model: Some(model.clone()),
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else if let Some(agent) = args.agent {
                    println!(
                        "Set session {session_id} agent to {} and model to {model}",
                        agent.as_str()
                    );
                } else {
                    println!("Set session {session_id} model to {model}");
                }
            }
            SessionCommand::Rename(args) => {
                let label = args.name.join(" ").trim().to_string();
                if label.is_empty() {
                    bail!("session name must not be empty");
                }
                let session_id = resolve_session_id(&mut client, &args.session_id).await?;
                let data = client
                    .call(DaemonRequest::RenameSession {
                        session_id,
                        label: label.clone(),
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    println!("Renamed session {session_id} to {label:?}");
                }
            }
        },
        Command::Meeting(args) => {
            let orchestrator_id = resolve_session_id(&mut client, &args.orchestrator_id).await?;
            let topic = if args.topic.is_empty() {
                "Emergency alignment meeting".to_string()
            } else {
                args.topic.join(" ")
            };
            let data = client
                .call(DaemonRequest::CreateMeeting {
                    orchestrator_id,
                    topic: topic.clone(),
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else if let Some(session) = extract_object::<SessionInfo>(&data, "session")
                .or_else(|| extract_object::<SessionInfo>(&data, "meeting"))
            {
                println!(
                    "Created meeting {} for orchestrator {} (topic={:?})",
                    session.id, orchestrator_id, topic
                );
            } else {
                print_json(&data)?;
            }
        }
        Command::Usage { action } => match action {
            UsageCommand::Status(args) => {
                let data = client
                    .call(DaemonRequest::CheckProviderUsage {
                        agent: args.agent,
                        refresh: args.refresh,
                    })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let config: ProviderUsageLimitsConfig =
                        extract_object(&data, "config").unwrap_or_default();
                    let snapshots: Vec<ProviderUsageSnapshot> = extract_list(&data, "snapshots")?;
                    print_usage_snapshots(&config, &snapshots);
                }
            }
            UsageCommand::Limit(args) => {
                if !args.off && args.five_hour.is_none() && args.weekly.is_none() {
                    bail!("specify at least one of --5h <PCT>, --weekly <PCT>, or --off");
                }
                if let Some(p) = args.five_hour
                    && p > 100
                {
                    bail!("--5h must be between 0 and 100 (got {p})");
                }
                if let Some(p) = args.weekly
                    && p > 100
                {
                    bail!("--weekly must be between 0 and 100 (got {p})");
                }

                let current = client.call(DaemonRequest::GetUsageLimits).await?;
                let mut config: ProviderUsageLimitsConfig =
                    extract_object(&current, "config").unwrap_or_default();
                let entry = config.providers.entry(args.agent).or_default();
                if args.off {
                    entry.enabled = false;
                } else {
                    entry.enabled = true;
                    if let Some(p) = args.five_hour {
                        entry.min_remaining_5h_pct = Some(p);
                    }
                    if let Some(p) = args.weekly {
                        entry.min_remaining_weekly_pct = Some(p);
                    }
                }
                let data = client
                    .call(DaemonRequest::SetUsageLimits { config })
                    .await?;
                if cli.json {
                    print_json(&data)?;
                } else {
                    let updated_cfg: ProviderUsageLimitsConfig =
                        extract_object(&data, "config").unwrap_or_default();
                    let snapshots: Vec<ProviderUsageSnapshot> = extract_list(&data, "snapshots")?;
                    let filtered: Vec<ProviderUsageSnapshot> = snapshots
                        .into_iter()
                        .filter(|s| s.agent == args.agent)
                        .collect();
                    print_usage_snapshots(&updated_cfg, &filtered);
                }
            }
        },
        Command::Shutdown(args) => {
            let data = client
                .call(DaemonRequest::Shutdown {
                    clear_sessions: args.clear,
                })
                .await?;
            if cli.json {
                print_json(&data)?;
            } else if args.clear {
                println!("Shutting down xqcd daemon (clearing sessions).");
            } else {
                println!("Shutting down xqcd daemon.");
            }
        }
    }

    Ok(())
}

fn normalize_tags(raw: Vec<String>) -> Vec<String> {
    raw.into_iter()
        .flat_map(|item| {
            item.split(',')
                .map(|part| part.trim().to_string())
                .collect::<Vec<_>>()
        })
        .filter(|t| !t.is_empty())
        .collect()
}

fn format_chat_message(msg: &ChatMessage) -> String {
    let ts = msg.created_at.format("%H:%M:%S");
    let role = chat_role_str(msg.role);
    let mut out = if let Some(tool) = &msg.tool_name {
        format!("[{ts}] {role}({tool}): {}", msg.content)
    } else {
        format!("[{ts}] {role}: {}", msg.content)
    };
    for att in &msg.attachments {
        let loc = att
            .local_path
            .as_deref()
            .or(att.preview_url.as_deref())
            .unwrap_or("");
        if loc.is_empty() {
            out.push_str(&format!(
                "\n  [attachment] {} ({}, {} bytes)",
                att.name, att.mime_type, att.size_bytes
            ));
        } else {
            out.push_str(&format!(
                "\n  [attachment] {} ({}, {} bytes) {loc}",
                att.name, att.mime_type, att.size_bytes
            ));
        }
    }
    out
}

fn print_wait_outcome(outcome: &WaitReplyOutcome) {
    if let Some(reply) = &outcome.reply {
        println!("{}", reply.content);
        return;
    }
    match &outcome.session.state {
        AgentState::Error { message } => {
            println!("Session {} failed: {message}", outcome.session.id);
        }
        AgentState::Blocked { kind, message, .. } => {
            let detail = message.as_deref().unwrap_or("awaiting approval or input");
            println!(
                "Session {} blocked ({kind:?}): {detail}",
                outcome.session.id
            );
        }
        AgentState::Done {
            summary: Some(summary),
        } => {
            println!("{summary}");
        }
        other => {
            println!(
                "Session {} finished (state: {}, no assistant reply).",
                outcome.session.id,
                other.badge()
            );
        }
    }
}

fn print_git_status(snapshot: &GitStatusSnapshot) {
    if !snapshot.is_git_repo {
        println!("Not a git repository.");
        return;
    }
    let branch = snapshot.branch.as_deref().unwrap_or("(detached)");
    println!(
        "Branch: {} (ahead {}, behind {}, +{} -{})",
        branch, snapshot.ahead, snapshot.behind, snapshot.total_additions, snapshot.total_deletions
    );
    if let Some(root) = &snapshot.repo_root {
        println!("Root:   {root}");
    }
    if snapshot.files.is_empty() {
        println!("Working tree clean.");
        return;
    }
    let rows: Vec<Vec<String>> = snapshot
        .files
        .iter()
        .map(|f| {
            vec![
                f.status.clone(),
                if f.staged { "yes" } else { "no" }.to_string(),
                format!("+{} -{}", f.additions, f.deletions),
                f.path.clone(),
            ]
        })
        .collect();
    println!();
    print_table(&["STATUS", "STAGED", "CHANGES", "PATH"], &rows);
}

fn print_skills_output(data: &serde_json::Value) -> Result<()> {
    let items = if let Some(arr) = data.as_array() {
        arr
    } else if let Some(arr) = data.get("skills").and_then(|v| v.as_array()) {
        arr
    } else {
        return print_json(data);
    };

    if items.is_empty() {
        println!("No skills found.");
        return Ok(());
    }

    if items.iter().all(|item| item.is_string()) {
        for item in items {
            if let Some(s) = item.as_str() {
                println!("{s}");
            }
        }
        return Ok(());
    }

    let rows: Vec<Vec<String>> = items
        .iter()
        .map(|item| {
            let name = item
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("-")
                .to_string();
            let source = item
                .get("source")
                .or_else(|| item.get("scope"))
                .or_else(|| item.get("provider"))
                .and_then(|v| v.as_str())
                .unwrap_or("-")
                .to_string();
            let desc = item
                .get("description")
                .or_else(|| item.get("path"))
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            vec![name, source, desc]
        })
        .collect();
    print_table(&["NAME", "SOURCE", "DESCRIPTION"], &rows);
    Ok(())
}

fn print_skills_sync_output(data: &serde_json::Value) -> Result<()> {
    if let Some(msg) = data.get("message").and_then(|v| v.as_str()) {
        println!("{msg}");
        return Ok(());
    }
    if data.is_null() {
        println!("Skills hub synced.");
        return Ok(());
    }
    print_json(data)
}

async fn resolve_device_id(client: &mut XqClient, raw: &str) -> Result<Uuid> {
    let trimmed = raw.trim();
    if let Ok(id) = Uuid::parse_str(trimmed) {
        return Ok(id);
    }

    let data = client.call(DaemonRequest::ListPairedDevices).await?;
    let devices: Vec<PairedDevice> = extract_list(&data, "devices")?;
    let prefix = trimmed.to_ascii_lowercase();
    let matches: Vec<&PairedDevice> = devices
        .iter()
        .filter(|d| {
            d.device_id
                .to_string()
                .to_ascii_lowercase()
                .starts_with(&prefix)
        })
        .collect();
    match matches.len() {
        1 => Ok(matches[0].device_id),
        0 => bail!("no paired device found matching '{raw}'"),
        n => bail!("ambiguous device prefix '{raw}' matched {n} devices"),
    }
}

/// Human-friendly "in 4m 30s" / "expired" relative to now for a unix timestamp.
fn describe_expiry(expires_unix: i64, now_unix: i64) -> String {
    let remaining = expires_unix - now_unix;
    if remaining <= 0 {
        return "expired".to_string();
    }
    let (m, s) = (remaining / 60, remaining % 60);
    if m == 0 {
        format!("in {s}s")
    } else {
        format!("in {m}m {s}s")
    }
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn print_pairing_ticket(ticket: &PairingTicket) {
    if !ticket.qr_ascii.is_empty() {
        println!("{}", ticket.qr_ascii.trim_end_matches('\n'));
        println!();
    }
    println!("Scan the QR code above with the xQcode companion app, or open:");
    println!("  {}", ticket.pairing_uri);
    println!();
    println!("Host:       {}", ticket.host_name);
    println!("Endpoint:   {}", ticket.endpoint);
    println!(
        "Expires:    {} ({})",
        ticket.expires_at.format("%Y-%m-%d %H:%M:%S UTC"),
        describe_expiry(ticket.expires_at.timestamp(), now_unix())
    );
    let single_use = if ticket.single_use { "yes" } else { "no" };
    println!("Single-use: {single_use}");
    println!("Ticket ID:  {}", ticket.ticket_id);
}

fn paired_device_rows(devices: &[PairedDevice]) -> Vec<Vec<String>> {
    devices
        .iter()
        .map(|d| {
            vec![
                d.device_id.to_string(),
                d.device_name.clone(),
                d.platform.clone(),
                if d.revoked { "revoked" } else { "active" }.to_string(),
                d.paired_at.format("%Y-%m-%d %H:%M").to_string(),
                d.last_seen_at.format("%Y-%m-%d %H:%M").to_string(),
            ]
        })
        .collect()
}

fn print_paired_devices(devices: &[PairedDevice]) {
    if devices.is_empty() {
        println!("No paired devices. Run `xqc remote pair` to pair one.");
        return;
    }
    print_table(
        &["ID", "DEVICE", "PLATFORM", "STATUS", "PAIRED", "LAST SEEN"],
        &paired_device_rows(devices),
    );
}

fn print_usage_snapshots(config: &ProviderUsageLimitsConfig, snapshots: &[ProviderUsageSnapshot]) {
    if snapshots.is_empty() {
        println!("No provider usage snapshots available.");
        return;
    }
    let rows: Vec<Vec<String>> = snapshots
        .iter()
        .map(|s| {
            let limit = config.limit_for(s.agent);
            let guard = if limit.enabled {
                let f5 = limit
                    .min_remaining_5h_pct
                    .map(|p| format!("5h>={p}%"))
                    .unwrap_or_else(|| "5h:off".to_string());
                let fw = limit
                    .min_remaining_weekly_pct
                    .map(|p| format!("wk>={p}%"))
                    .unwrap_or_else(|| "wk:off".to_string());
                format!("ON ({f5}, {fw})")
            } else {
                "OFF".to_string()
            };
            let windows = if s.windows.is_empty() {
                s.source.clone()
            } else {
                s.windows
                    .iter()
                    .map(|w| format!("{} {}: {:.1}%", w.group, w.window, w.remaining_pct))
                    .collect::<Vec<_>>()
                    .join(" | ")
            };
            let status = if let Some(ref reason) = s.blocked_reason {
                format!("STOPPED: {reason}")
            } else if s.windows.is_empty() {
                "no live telemetry".to_string()
            } else {
                "OK".to_string()
            };
            vec![s.agent.display_name().to_string(), guard, windows, status]
        })
        .collect();
    print_table(&["PROVIDER", "GUARD", "REMAINING QUOTA", "STATUS"], &rows);
}

fn print_voice_status(status: &VoiceCaptureStatus) {
    if status.recording {
        let secs = status.duration_ms as f64 / 1000.0;
        println!("Recording:  yes ({secs:.1}s)");
    } else {
        println!("Recording:  no");
    }
    let or_none = |s: &str| (!s.is_empty()).then(|| s.to_string());
    let none = || "(none)".to_string();
    println!(
        "Backend:    {}",
        or_none(&status.backend).unwrap_or_else(none)
    );
    println!(
        "STT:        {} ({})",
        or_none(&status.stt_provider).unwrap_or_else(none),
        if status.stt_available {
            "available"
        } else {
            "unavailable"
        }
    );
}

/// Pulls `(raw_transcript, normalized_prompt)` out of a daemon transcription response,
/// accepting either a flat object or one nested under `transcript`.
fn extract_transcript(data: &serde_json::Value) -> Option<(String, String)> {
    let obj = match data.get("transcript") {
        Some(inner) if inner.is_object() => inner,
        _ => data,
    };
    let raw = obj
        .get("raw_transcript")
        .or_else(|| obj.get("raw"))
        .or_else(|| obj.get("text"))
        .or_else(|| data.get("transcript").filter(|v| v.is_string()))
        .and_then(|v| v.as_str())?
        .to_string();
    let normalized = obj
        .get("normalized_prompt")
        .or_else(|| obj.get("normalized"))
        .and_then(|v| v.as_str())
        .map_or_else(|| raw.clone(), str::to_string);
    Some((raw, normalized))
}

fn print_transcript(
    data: &serde_json::Value,
    session_id: Option<SessionId>,
    sent: bool,
) -> Result<()> {
    let Some((raw, normalized)) = extract_transcript(data) else {
        return print_json(data);
    };
    println!("Raw:        {raw}");
    println!("Normalized: {normalized}");
    if sent && let Some(sid) = session_id {
        println!("Sent to session {sid}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::Engine;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_passes_debug_assert() {
        Cli::command().debug_assert();
    }

    #[test]
    fn parse_agent_kind_supports_all_variants() {
        assert_eq!(parse_agent_kind("agy").unwrap(), AgentKind::Agy);
        assert_eq!(parse_agent_kind("Claude").unwrap(), AgentKind::Claude);
        assert_eq!(parse_agent_kind("codex").unwrap(), AgentKind::Codex);
        assert_eq!(parse_agent_kind("pi").unwrap(), AgentKind::Pi);
        assert_eq!(parse_agent_kind("opencode").unwrap(), AgentKind::OpenCode);
        assert_eq!(parse_agent_kind("open_code").unwrap(), AgentKind::OpenCode);
        assert_eq!(parse_agent_kind("shell").unwrap(), AgentKind::Shell);
        assert_eq!(parse_agent_kind("mock").unwrap(), AgentKind::Mock);
        assert!(parse_agent_kind("unknown").is_err());
    }

    #[test]
    fn parse_quota_policy_supports_all_variants() {
        assert_eq!(
            parse_quota_policy("wait").unwrap(),
            QuotaPolicy::WaitAndRetry
        );
        assert_eq!(
            parse_quota_policy("pause").unwrap(),
            QuotaPolicy::CheckpointAndPause
        );
        assert_eq!(
            parse_quota_policy("failover:claude").unwrap(),
            QuotaPolicy::FailoverModel {
                fallback: AgentKind::Claude
            }
        );
        assert_eq!(
            parse_quota_policy("failover:opencode").unwrap(),
            QuotaPolicy::FailoverModel {
                fallback: AgentKind::OpenCode
            }
        );
        assert!(parse_quota_policy("failover:bad").is_err());
        assert!(parse_quota_policy("failover:").is_err());
        assert!(parse_quota_policy("retry").is_err());
    }

    #[test]
    fn parse_other_cli_enums() {
        assert_eq!(parse_session_mode("gui").unwrap(), SessionMode::Gui);
        assert_eq!(parse_session_mode("term").unwrap(), SessionMode::Terminal);
        assert!(parse_session_mode("web").is_err());

        assert_eq!(
            parse_swarm_pattern_kind("fanout").unwrap(),
            SwarmPatternKind::FanOut
        );
        assert_eq!(
            parse_swarm_pattern_kind("tournament").unwrap(),
            SwarmPatternKind::Tournament
        );
        assert_eq!(
            parse_swarm_pattern_kind("rat").unwrap(),
            SwarmPatternKind::Rat
        );
        assert_eq!(
            parse_swarm_pattern_kind("redteam").unwrap(),
            SwarmPatternKind::RedTeam
        );
        assert!(parse_swarm_pattern_kind("solo").is_err());

        assert_eq!(
            parse_artifact_kind("markdown").unwrap(),
            ArtifactKind::Markdown
        );
        assert_eq!(
            parse_artifact_kind("html").unwrap(),
            ArtifactKind::HtmlSingleFile
        );
        assert_eq!(
            parse_artifact_kind("webapp").unwrap(),
            ArtifactKind::WebAppDir
        );
        assert_eq!(parse_artifact_kind("diff").unwrap(), ArtifactKind::Diff);
        assert_eq!(
            parse_artifact_kind("screenshot").unwrap(),
            ArtifactKind::Screenshot
        );
        assert_eq!(
            parse_artifact_kind("replay_seed").unwrap(),
            ArtifactKind::ReplaySeed
        );
        assert!(parse_artifact_kind("video").is_err());

        assert_eq!(parse_remote_transport("ssh").unwrap(), RemoteTransport::Ssh);
        assert_eq!(
            parse_remote_transport("tailscale").unwrap(),
            RemoteTransport::Tailscale
        );
        assert!(parse_remote_transport("http").is_err());
    }

    #[test]
    fn cli_parses_core_daemon_and_session_commands() {
        let cli = Cli::try_parse_from(["xqc", "--json", "ping"]).unwrap();
        assert!(cli.json);
        assert!(matches!(cli.command, Command::Ping));

        let cli = Cli::try_parse_from(["xqc", "--socket", "/tmp/xq.sock", "status"]).unwrap();
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/xq.sock")));
        assert!(matches!(cli.command, Command::Status));

        let cli = Cli::try_parse_from([
            "xqc",
            "daemon",
            "start",
            "--socket",
            "/tmp/d.sock",
            "--db",
            "/tmp/d.db",
        ])
        .unwrap();
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/d.sock")));
        match cli.command {
            Command::Daemon {
                action: DaemonCommand::Start(args),
            } => assert_eq!(args.db, Some(PathBuf::from("/tmp/d.db"))),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "--ssh", "alice@devbox", "providers"]).unwrap();
        assert_eq!(cli.ssh.as_deref(), Some("alice@devbox"));
        assert!(matches!(cli.command, Command::Providers));

        let cli = Cli::try_parse_from([
            "xqc",
            "new",
            "--mode",
            "term",
            "--agent",
            "claude",
            "--label",
            "worker1",
            "--workspace",
            "/tmp/repo",
            "--model",
            "claude-sonnet-4-5",
            "--quota-policy",
            "failover:codex",
            "--",
            "bash",
            "-lc",
            "echo hi",
        ])
        .unwrap();
        match cli.command {
            Command::New(args) => {
                assert_eq!(args.mode, SessionMode::Terminal);
                assert_eq!(args.agent, AgentKind::Claude);
                assert_eq!(args.label.as_deref(), Some("worker1"));
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/repo")));
                assert_eq!(args.model.as_deref(), Some("claude-sonnet-4-5"));
                assert_eq!(
                    args.quota_policy,
                    QuotaPolicy::FailoverModel {
                        fallback: AgentKind::Codex
                    }
                );
                assert_eq!(args.command, vec!["bash", "-lc", "echo hi"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "ls"]).unwrap();
        assert!(matches!(cli.command, Command::Ls));
    }

    #[test]
    fn cli_parses_session_interaction_commands() {
        let sid = Uuid::now_v7().to_string();

        let cli = Cli::try_parse_from(["xqc", "send", &sid, "fix", "all", "tests"]).unwrap();
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.prompt, vec!["fix", "all", "tests"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "capture", &sid, "--max-bytes", "8192"]).unwrap();
        match cli.command {
            Command::Capture(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.max_bytes, Some(8192));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "messages", &sid]).unwrap();
        match cli.command {
            Command::Messages(args) => assert_eq!(args.session_id, sid),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "approve", &sid, "--deny", "--note", "needs review"])
            .unwrap();
        match cli.command {
            Command::Approve(args) => {
                assert_eq!(args.session_id, sid);
                assert!(args.deny);
                assert_eq!(args.note.as_deref(), Some("needs review"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "handoff",
            &sid,
            "--to",
            "codex",
            "--model",
            "gpt-5",
            "--reason",
            "context full",
        ])
        .unwrap();
        match cli.command {
            Command::Handoff(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.to, AgentKind::Codex);
                assert_eq!(args.model.as_deref(), Some("gpt-5"));
                assert_eq!(args.reason.as_deref(), Some("context full"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "kill", &sid]).unwrap();
        match cli.command {
            Command::Kill(args) => assert_eq!(args.session_id, sid),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_swarm_skills_artifacts_and_remote_commands() {
        let id = Uuid::now_v7().to_string();

        let cli = Cli::try_parse_from([
            "xqc",
            "swarm",
            "start",
            "ship feature",
            "--workspace",
            "/tmp/ws",
            "--pattern",
            "tournament",
            "--versions",
            "4",
            "--agents",
            "agy,claude,codex",
        ])
        .unwrap();
        match cli.command {
            Command::Swarm {
                action: SwarmCommand::Start(args),
            } => {
                assert_eq!(args.mission, "ship feature");
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws")));
                assert_eq!(args.pattern, SwarmPatternKind::Tournament);
                assert_eq!(args.versions, Some(4));
                assert_eq!(
                    args.agents,
                    vec![AgentKind::Agy, AgentKind::Claude, AgentKind::Codex]
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "swarm", "ls"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Swarm {
                action: SwarmCommand::Ls
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "swarm", "overcooked", &id]).unwrap();
        match cli.command {
            Command::Swarm {
                action: SwarmCommand::Overcooked(args),
            } => assert_eq!(args.swarm_id, id),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "skills", "ls", "--workspace", "/tmp/ws"]).unwrap();
        match cli.command {
            Command::Skills(SkillsArgs {
                action: Some(SkillsCommand::Ls(args)),
                ..
            }) => assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws"))),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "skills", "sync", "--workspace", "/tmp/ws"]).unwrap();
        match cli.command {
            Command::Skills(SkillsArgs {
                action: Some(SkillsCommand::Sync(args)),
                ..
            }) => assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws"))),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "artifacts", "ls"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Artifacts {
                action: ArtifactsCommand::Ls
            }
        ));

        let cli = Cli::try_parse_from([
            "xqc",
            "artifacts",
            "add",
            "Report",
            "/tmp/report.md",
            "--kind",
            "markdown",
            "--session",
            &id,
        ])
        .unwrap();
        match cli.command {
            Command::Artifacts {
                action: ArtifactsCommand::Add(args),
            } => {
                assert_eq!(args.title, "Report");
                assert_eq!(args.path, "/tmp/report.md");
                assert_eq!(args.kind, ArtifactKind::Markdown);
                assert_eq!(args.session.as_deref(), Some(id.as_str()));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "remote", "ls"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Remote {
                action: RemoteCommand::Ls
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "remote", "add", "gpu1", "tailscale", "gpu1.ts.net"])
            .unwrap();
        match cli.command {
            Command::Remote {
                action: RemoteCommand::Add(args),
            } => {
                assert_eq!(args.name, "gpu1");
                assert_eq!(args.transport, RemoteTransport::Tailscale);
                assert_eq!(args.target, "gpu1.ts.net");
            }
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn decode_capture_payload_decodes_base64_variants() {
        let encoded = base64::engine::general_purpose::STANDARD.encode("hello terminal\n");
        let obj = serde_json::json!({ "data_b64": encoded });
        assert_eq!(decode_capture_payload(&obj).unwrap(), "hello terminal\n");

        let raw = serde_json::json!(encoded);
        assert_eq!(decode_capture_payload(&raw).unwrap(), "hello terminal\n");
    }

    #[test]
    fn cli_parses_project_assistant_broadcast_memory_one_for_all_meeting_and_mcp() {
        let id = Uuid::now_v7().to_string();

        let cli = Cli::try_parse_from(["xqc", "project", "list"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Project {
                action: ProjectCommand::List
            }
        ));

        let cli =
            Cli::try_parse_from(["xqc", "project", "add", "/tmp/demo", "--name", "Demo"]).unwrap();
        match cli.command {
            Command::Project {
                action: ProjectCommand::Add(args),
            } => {
                assert_eq!(args.path, "/tmp/demo");
                assert_eq!(args.name.as_deref(), Some("Demo"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "project", "remove", "/tmp/demo"]).unwrap();
        match cli.command {
            Command::Project {
                action: ProjectCommand::Remove(args),
            } => assert_eq!(args.path, "/tmp/demo"),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "assistant",
            "summarize",
            "threads",
            "--agent",
            "claude",
            "--model",
            "claude-opus-4",
        ])
        .unwrap();
        match cli.command {
            Command::Assistant(args) => {
                assert_eq!(args.prompt, vec!["summarize", "threads"]);
                assert_eq!(args.agent, Some(AgentKind::Claude));
                assert_eq!(args.model.as_deref(), Some("claude-opus-4"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "broadcast",
            "pause",
            "and",
            "sync",
            "--workspace",
            "/tmp/demo",
        ])
        .unwrap();
        match cli.command {
            Command::Broadcast(args) => {
                assert_eq!(args.prompt, vec!["pause", "and", "sync"]);
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/demo")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "memory",
            "list",
            "--query",
            "auth",
            "--workspace",
            "/tmp/demo",
            "--limit",
            "10",
        ])
        .unwrap();
        match cli.command {
            Command::Memory {
                action: MemoryCommand::List(args),
            } => {
                assert_eq!(args.query.as_deref(), Some("auth"));
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/demo")));
                assert_eq!(args.limit, Some(10));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "memory",
            "set",
            "build-cmd",
            "cargo",
            "test",
            "--tag",
            "rust",
            "--tag",
            "ci",
            "--workspace",
            "/tmp/demo",
        ])
        .unwrap();
        match cli.command {
            Command::Memory {
                action: MemoryCommand::Set(args),
            } => {
                assert_eq!(args.key, "build-cmd");
                assert_eq!(args.content, vec!["cargo", "test"]);
                assert_eq!(args.tags, vec!["rust", "ci"]);
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/demo")));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "memory", "delete", &id]).unwrap();
        match cli.command {
            Command::Memory {
                action: MemoryCommand::Delete(args),
            } => assert_eq!(args.id, id),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "one-for-all", "status"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::OneForAll {
                action: OneForAllCommand::Status
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "one-for-all", "on"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::OneForAll {
                action: OneForAllCommand::On
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "one-for-all", "off"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::OneForAll {
                action: OneForAllCommand::Off
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "one-for-all", "agent", "codex", "own"]).unwrap();
        match cli.command {
            Command::OneForAll {
                action: OneForAllCommand::Agent(args),
            } => {
                assert_eq!(args.agent, AgentKind::Codex);
                assert_eq!(args.mode, KnowledgeMode::Own);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "session", "knowledge", &id, "one-for-all"]).unwrap();
        match cli.command {
            Command::Session {
                action: SessionCommand::Knowledge(args),
            } => {
                assert_eq!(args.session_id, id);
                assert_eq!(args.mode, KnowledgeMode::OneForAll);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "meeting", &id, "API", "mismatch"]).unwrap();
        match cli.command {
            Command::Meeting(args) => {
                assert_eq!(args.orchestrator_id, id);
                assert_eq!(args.topic, vec!["API", "mismatch"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "mcp"]).unwrap();
        assert!(matches!(cli.command, Command::Mcp));
    }

    #[test]
    fn cli_parses_aliases_wait_messages_git_skills_flags_and_shutdown() {
        let sid = Uuid::now_v7().to_string();

        // ps and threads aliases for ls
        let cli = Cli::try_parse_from(["xqc", "ps"]).unwrap();
        assert!(matches!(cli.command, Command::Ls));

        let cli = Cli::try_parse_from(["xqc", "threads"]).unwrap();
        assert!(matches!(cli.command, Command::Ls));

        // send --wait and --timeout (both flag positions)
        let cli = Cli::try_parse_from([
            "xqc",
            "send",
            &sid,
            "hello",
            "agent",
            "--wait",
            "--timeout",
            "45",
        ])
        .unwrap();
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.prompt, vec!["hello", "agent"]);
                assert!(args.wait);
                assert_eq!(args.timeout, 45);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "send", "--wait", &sid, "ping"]).unwrap();
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.prompt, vec!["ping"]);
                assert!(args.wait);
                assert_eq!(args.timeout, DEFAULT_WAIT_TIMEOUT_SECS);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // assistant --wait and --timeout
        let cli = Cli::try_parse_from([
            "xqc",
            "assistant",
            "summarize",
            "--wait",
            "--timeout",
            "90",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Assistant(args) => {
                assert_eq!(args.prompt, vec!["summarize"]);
                assert!(args.wait);
                assert_eq!(args.timeout, 90);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // messages --tail --json and logs alias
        let cli = Cli::try_parse_from(["xqc", "messages", &sid, "--tail", "15", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.tail, Some(15));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "logs", &sid, "--tail", "5"]).unwrap();
        match cli.command {
            Command::Messages(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.tail, Some(5));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // wait with default and explicit timeout
        let cli = Cli::try_parse_from(["xqc", "wait", &sid]).unwrap();
        match cli.command {
            Command::Wait(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.timeout, DEFAULT_WAIT_TIMEOUT_SECS);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "wait", &sid, "--timeout", "30", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Wait(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.timeout, 30);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // approve default (approve=true)
        let cli = Cli::try_parse_from(["xqc", "approve", &sid, "--note", "lgtm"]).unwrap();
        match cli.command {
            Command::Approve(args) => {
                assert_eq!(args.session_id, sid);
                assert!(!args.deny);
                assert_eq!(args.note.as_deref(), Some("lgtm"));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // git status & git diff
        let cli = Cli::try_parse_from(["xqc", "git", "status", "/tmp/repo", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Git {
                action: GitCommand::Status(args),
            } => assert_eq!(args.workspace, Some(PathBuf::from("/tmp/repo"))),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["xqc", "git", "diff", "/tmp/repo", "src/main.rs", "--staged"])
                .unwrap();
        match cli.command {
            Command::Git {
                action: GitCommand::Diff(args),
            } => {
                assert_eq!(args.workspace, PathBuf::from("/tmp/repo"));
                assert_eq!(args.path.as_deref(), Some("src/main.rs"));
                assert!(args.staged);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "git", "diff", "/tmp/repo"]).unwrap();
        match cli.command {
            Command::Git {
                action: GitCommand::Diff(args),
            } => {
                assert_eq!(args.workspace, PathBuf::from("/tmp/repo"));
                assert_eq!(args.path, None);
                assert!(!args.staged);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // skills [--workspace] [--sync] [--json]
        let cli = Cli::try_parse_from(["xqc", "skills"]).unwrap();
        match cli.command {
            Command::Skills(args) => {
                assert!(args.action.is_none());
                assert!(args.workspace.is_none());
                assert!(!args.sync);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "skills",
            "--workspace",
            "/tmp/ws",
            "--sync",
            "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Skills(args) => {
                assert!(args.action.is_none());
                assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws")));
                assert!(args.sync);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // shutdown [--clear]
        let cli = Cli::try_parse_from(["xqc", "shutdown"]).unwrap();
        match cli.command {
            Command::Shutdown(args) => assert!(!args.clear),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "shutdown", "--clear"]).unwrap();
        match cli.command {
            Command::Shutdown(args) => assert!(args.clear),
            other => panic!("unexpected command: {other:?}"),
        }
    }

    #[test]
    fn cli_parses_doctor_memory_tags_and_del_aliases() {
        let id = Uuid::now_v7().to_string();

        // doctor with optional --workspace and --json
        let cli = Cli::try_parse_from(["xqc", "doctor"]).unwrap();
        assert!(!cli.json);
        match cli.command {
            Command::Doctor(args) => assert!(args.workspace.is_none()),
            other => panic!("unexpected command: {other:?}"),
        }

        let cli =
            Cli::try_parse_from(["xqc", "doctor", "--workspace", "/tmp/ws", "--json"]).unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Doctor(args) => assert_eq!(args.workspace, Some(PathBuf::from("/tmp/ws"))),
            other => panic!("unexpected command: {other:?}"),
        }

        // memory set with --tags comma-separated and mixed --tag / --tags
        let cli = Cli::try_parse_from([
            "xqc",
            "memory",
            "set",
            "deploy",
            "use",
            "release",
            "--tags",
            "ops, ci, ",
            "--tag",
            "rust",
        ])
        .unwrap();
        match cli.command {
            Command::Memory {
                action: MemoryCommand::Set(args),
            } => {
                assert_eq!(args.key, "deploy");
                assert_eq!(args.content, vec!["use", "release"]);
                assert_eq!(normalize_tags(args.tags), vec!["ops", "ci", "rust"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // memory rm, del, and delete aliases
        for verb in ["rm", "del", "delete"] {
            let cli = Cli::try_parse_from(["xqc", "memory", verb, &id]).unwrap();
            match cli.command {
                Command::Memory {
                    action: MemoryCommand::Delete(args),
                } => assert_eq!(args.id, id),
                other => panic!("unexpected command for '{verb}': {other:?}"),
            }
        }
    }

    #[test]
    fn cli_parses_session_party_on_off() {
        let id = Uuid::now_v7().to_string();
        for (raw, expected) in [("on", true), ("off", false), ("ON", true), ("Off", false)] {
            let cli = Cli::try_parse_from(["xqc", "session", "party", &id, raw]).unwrap();
            match cli.command {
                Command::Session {
                    action: SessionCommand::Party(args),
                } => {
                    assert_eq!(args.session_id, id);
                    assert_eq!(args.enabled, expected, "state '{raw}'");
                }
                other => panic!("unexpected command: {other:?}"),
            }
        }
        assert!(Cli::try_parse_from(["xqc", "session", "party", &id, "maybe"]).is_err());
        assert!(Cli::try_parse_from(["xqc", "session", "party", &id]).is_err());
        assert!(parse_on_off("true").unwrap());
        assert!(!parse_on_off("disable").unwrap());
    }

    #[test]
    fn cli_parses_session_model_and_rename() {
        let id = Uuid::now_v7().to_string();

        let cli = Cli::try_parse_from(["xqc", "session", "model", &id, "claude-opus-4"]).unwrap();
        assert!(!cli.json);
        match cli.command {
            Command::Session {
                action: SessionCommand::Model(args),
            } => {
                assert_eq!(args.session_id, id);
                assert_eq!(args.model, "claude-opus-4");
                assert_eq!(args.agent, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc", "session", "model", &id, "o3", "--agent", "codex", "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Session {
                action: SessionCommand::Model(args),
            } => {
                assert_eq!(args.session_id, id);
                assert_eq!(args.model, "o3");
                assert_eq!(args.agent, Some(AgentKind::Codex));
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Reject missing model or invalid agent
        assert!(Cli::try_parse_from(["xqc", "session", "model", &id]).is_err());
        assert!(
            Cli::try_parse_from(["xqc", "session", "model", &id, "o3", "--agent", "bogus"])
                .is_err()
        );

        let cli =
            Cli::try_parse_from(["xqc", "session", "rename", &id, "Fix", "auth", "bug"]).unwrap();
        assert!(!cli.json);
        match cli.command {
            Command::Session {
                action: SessionCommand::Rename(args),
            } => {
                assert_eq!(args.session_id, id);
                assert_eq!(args.name, vec!["Fix", "auth", "bug"]);
                assert_eq!(args.name.join(" "), "Fix auth bug");
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "session", "rename", &id, "Release Prep", "--json"])
            .unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Session {
                action: SessionCommand::Rename(args),
            } => {
                assert_eq!(args.session_id, id);
                assert_eq!(args.name, vec!["Release Prep"]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Reject missing name
        assert!(Cli::try_parse_from(["xqc", "session", "rename", &id]).is_err());
        assert!(Cli::try_parse_from(["xqc", "session", "rename"]).is_err());
    }

    #[test]
    fn cli_parses_remote_pair_devices_and_revoke() {
        let cli = Cli::try_parse_from(["xqc", "remote", "pair"]).unwrap();
        match cli.command {
            Command::Remote {
                action: RemoteCommand::Pair(args),
            } => {
                assert_eq!(args.ttl, None);
                assert_eq!(args.label, None);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc", "remote", "pair", "--ttl", "300", "--label", "iPhone", "--json",
        ])
        .unwrap();
        assert!(cli.json);
        match cli.command {
            Command::Remote {
                action: RemoteCommand::Pair(args),
            } => {
                assert_eq!(args.ttl, Some(300));
                assert_eq!(args.label.as_deref(), Some("iPhone"));
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["xqc", "remote", "pair", "--ttl", "0"]).is_err());
        assert!(Cli::try_parse_from(["xqc", "remote", "pair", "--ttl", "soon"]).is_err());

        let cli = Cli::try_parse_from(["xqc", "remote", "devices"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Remote {
                action: RemoteCommand::Devices
            }
        ));

        let did = Uuid::now_v7().to_string();
        let cli = Cli::try_parse_from(["xqc", "remote", "revoke", &did]).unwrap();
        match cli.command {
            Command::Remote {
                action: RemoteCommand::Revoke(args),
            } => assert_eq!(args.device_id, did),
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["xqc", "remote", "revoke"]).is_err());
    }

    #[test]
    fn cli_parses_voice_status_transcribe_and_record() {
        let sid = Uuid::now_v7().to_string();

        let cli = Cli::try_parse_from(["xqc", "voice", "status"]).unwrap();
        assert!(matches!(
            cli.command,
            Command::Voice {
                action: VoiceCommand::Status
            }
        ));

        let cli = Cli::try_parse_from(["xqc", "voice", "transcribe", "/tmp/a.wav"]).unwrap();
        match cli.command {
            Command::Voice {
                action: VoiceCommand::Transcribe(args),
            } => {
                assert_eq!(args.audio_path, "/tmp/a.wav");
                assert_eq!(args.session, None);
                assert!(!args.send);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "voice",
            "transcribe",
            "/tmp/a.wav",
            "--session",
            &sid,
            "--send",
        ])
        .unwrap();
        match cli.command {
            Command::Voice {
                action: VoiceCommand::Transcribe(args),
            } => {
                assert_eq!(args.session.as_deref(), Some(sid.as_str()));
                assert!(args.send);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        let send_without_session = ["xqc", "voice", "transcribe", "/tmp/a.wav", "--send"];
        assert!(Cli::try_parse_from(send_without_session).is_err());
        assert!(Cli::try_parse_from(["xqc", "voice", "transcribe"]).is_err());

        let cli = Cli::try_parse_from(["xqc", "voice", "record"]).unwrap();
        match cli.command {
            Command::Voice {
                action: VoiceCommand::Record(args),
            } => {
                assert_eq!(args.duration, 5);
                assert_eq!(args.session, None);
                assert!(!args.send);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc",
            "voice",
            "record",
            "--duration",
            "12",
            "--session",
            &sid,
            "--send",
        ])
        .unwrap();
        match cli.command {
            Command::Voice {
                action: VoiceCommand::Record(args),
            } => {
                assert_eq!(args.duration, 12);
                assert_eq!(args.session.as_deref(), Some(sid.as_str()));
                assert!(args.send);
            }
            other => panic!("unexpected command: {other:?}"),
        }
        assert!(Cli::try_parse_from(["xqc", "voice", "record", "--duration", "0"]).is_err());
        assert!(Cli::try_parse_from(["xqc", "voice", "record", "--send"]).is_err());
    }

    #[test]
    fn transcript_and_expiry_helpers() {
        let flat = serde_json::json!({
            "raw_transcript": "astrid swarm it",
            "normalized_prompt": "Astra'd swarm it",
        });
        assert_eq!(
            extract_transcript(&flat),
            Some((
                "astrid swarm it".to_string(),
                "Astra'd swarm it".to_string()
            ))
        );
        let nested = serde_json::json!({ "transcript": { "raw_transcript": "hi" } });
        assert_eq!(
            extract_transcript(&nested),
            Some(("hi".to_string(), "hi".to_string()))
        );
        let string_form = serde_json::json!({ "transcript": "yo" });
        assert_eq!(
            extract_transcript(&string_form),
            Some(("yo".to_string(), "yo".to_string()))
        );
        assert_eq!(extract_transcript(&serde_json::json!({ "ok": true })), None);

        assert_eq!(describe_expiry(100, 100), "expired");
        assert_eq!(describe_expiry(130, 100), "in 30s");
        assert_eq!(describe_expiry(370, 100), "in 4m 30s");
    }

    #[test]
    fn pairing_payloads_decode_from_daemon_shapes() {
        let ticket = serde_json::json!({
            "ticket_id": Uuid::now_v7(),
            "token": "tok",
            "pairing_uri": "xqcode://pair?token=tok",
            "host_name": "studio",
            "endpoint": "http://127.0.0.1:7500",
            "expires_at": "2030-01-01T00:00:00Z",
            "single_use": true,
            "qr_ascii": "██",
            "qr_matrix": [[true]],
        });
        let wrapped = serde_json::json!({ "ticket": ticket.clone() });
        for data in [&ticket, &wrapped] {
            let t = extract_object::<PairingTicket>(data, "ticket").unwrap();
            assert_eq!(t.host_name, "studio");
            assert_eq!(t.expires_at.timestamp(), 1_893_456_000);
        }

        let did = Uuid::now_v7();
        let devices = serde_json::json!({ "devices": [{
            "device_id": did,
            "device_name": "Pixel",
            "platform": "android",
            "paired_at": "2026-12-01T10:00:00Z",
            "last_seen_at": "2026-12-14T09:30:00Z",
            "revoked": true,
        }]});
        let list: Vec<PairedDevice> = extract_list(&devices, "devices").unwrap();
        assert_eq!(
            paired_device_rows(&list),
            vec![vec![
                did.to_string(),
                "Pixel".to_string(),
                "android".to_string(),
                "revoked".to_string(),
                "2026-12-01 10:00".to_string(),
                "2026-12-14 09:30".to_string(),
            ]]
        );

        let status = serde_json::json!({ "status": {
            "recording": false,
            "backend": "sox/rec",
            "stt_provider": "whisper-cli",
            "stt_available": true,
            "duration_ms": 0,
        }});
        let s = extract_object::<VoiceCaptureStatus>(&status, "status").unwrap();
        assert_eq!(s.backend, "sox/rec");
        assert!(s.stt_available);
    }

    #[test]
    fn cli_parses_usage_status_and_limit_commands() {
        let cli = Cli::try_parse_from([
            "xqc",
            "usage",
            "status",
            "--agent",
            "antigravity",
            "--refresh",
        ])
        .unwrap();
        match cli.command {
            Command::Usage {
                action: UsageCommand::Status(args),
            } => {
                assert_eq!(args.agent, Some(AgentKind::Agy));
                assert!(args.refresh);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from([
            "xqc", "usage", "limit", "openai", "--5h", "50", "--weekly", "25",
        ])
        .unwrap();
        match cli.command {
            Command::Usage {
                action: UsageCommand::Limit(args),
            } => {
                assert_eq!(args.agent, AgentKind::Codex);
                assert_eq!(args.five_hour, Some(50));
                assert_eq!(args.weekly, Some(25));
                assert!(!args.off);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli = Cli::try_parse_from(["xqc", "usage", "limit", "claude", "--off"]).unwrap();
        match cli.command {
            Command::Usage {
                action: UsageCommand::Limit(args),
            } => {
                assert_eq!(args.agent, AgentKind::Claude);
                assert!(args.off);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Regression test: extract_object must prefer nested `"config"` key over
        // deserializing an outer wrapper into a `#[serde(default)]` struct.
        let wrapped = serde_json::json!({
            "config": {
                "providers": {
                    "agy": {
                        "enabled": true,
                        "min_remaining_5h_pct": 50
                    }
                }
            },
            "snapshots": []
        });
        let extracted: ProviderUsageLimitsConfig = extract_object(&wrapped, "config").unwrap();
        let agy = extracted.limit_for(AgentKind::Agy);
        assert!(agy.enabled);
        assert_eq!(agy.min_remaining_5h_pct, Some(50));
    }

    #[test]
    fn cli_send_attach_parsing_and_conversion() {
        use xqcode_proto::AttachmentInput;

        let sid = Uuid::now_v7().to_string();

        // Backwards compatible prompt-only send
        let cli = Cli::try_parse_from(["xqc", "send", &sid, "hello", "world"]).unwrap();
        match cli.command {
            Command::Send(args) => {
                assert_eq!(args.session_id, sid);
                assert_eq!(args.prompt, vec!["hello", "world"]);
                assert!(args.attach.is_empty());
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Neither prompt nor --attach must fail
        assert!(Cli::try_parse_from(["xqc", "send", &sid]).is_err());
        assert!(Cli::try_parse_from(["xqc", "send", &sid, "--wait"]).is_err());

        // Attachment-only send with repeatable --attach
        let cli = Cli::try_parse_from([
            "xqc",
            "send",
            &sid,
            "--attach",
            "shot.png",
            "--attach",
            "/tmp/notes.md",
        ])
        .unwrap();
        match cli.command {
            Command::Send(args) => {
                assert!(args.prompt.is_empty());
                assert_eq!(
                    args.attach,
                    vec![PathBuf::from("shot.png"), PathBuf::from("/tmp/notes.md")]
                );
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Prompt after --attach and prompt before --attach
        let cli_after =
            Cli::try_parse_from(["xqc", "send", &sid, "--attach", "a.png", "describe", "this"])
                .unwrap();
        match cli_after.command {
            Command::Send(args) => {
                assert_eq!(args.prompt, vec!["describe", "this"]);
                assert_eq!(args.attach, vec![PathBuf::from("a.png")]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        let cli_before =
            Cli::try_parse_from(["xqc", "send", &sid, "describe", "this", "--attach", "a.png"])
                .unwrap();
        match cli_before.command {
            Command::Send(args) => {
                assert_eq!(args.prompt, vec!["describe", "this"]);
                assert_eq!(args.attach, vec![PathBuf::from("a.png")]);
            }
            other => panic!("unexpected command: {other:?}"),
        }

        // Path conversion to AttachmentInput::LocalPath (canonicalized + cwd-joined + abs)
        let temp_file = std::env::temp_dir().join(format!("xqc-cli-att-{}.png", Uuid::now_v7()));
        std::fs::write(&temp_file, b"png").unwrap();
        let expected_canon = std::fs::canonicalize(&temp_file)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let rel_missing = PathBuf::from(format!("missing-cli-att-{}.txt", Uuid::now_v7()));
        let expected_rel = std::env::current_dir()
            .unwrap()
            .join(&rel_missing)
            .to_string_lossy()
            .into_owned();
        let abs_missing = PathBuf::from("/tmp/nonexistent-xqc-att-check.bin");

        let inputs =
            attachment_inputs_from_paths(&[temp_file.clone(), rel_missing, abs_missing.clone()])
                .unwrap();
        let _ = std::fs::remove_file(&temp_file);

        assert_eq!(
            inputs,
            vec![
                AttachmentInput::LocalPath {
                    path: expected_canon,
                    name: None,
                    mime_type: None,
                },
                AttachmentInput::LocalPath {
                    path: expected_rel,
                    name: None,
                    mime_type: None,
                },
                AttachmentInput::LocalPath {
                    path: abs_missing.to_string_lossy().into_owned(),
                    name: None,
                    mime_type: None,
                },
            ]
        );
    }

    #[test]
    fn format_chat_message_renders_attachment_summaries() {
        let sid = Uuid::now_v7();
        let plain: ChatMessage = serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(),
            "session_id": sid,
            "role": "user",
            "content": "hello",
            "created_at": "2026-12-21T14:05:09Z"
        }))
        .unwrap();
        assert_eq!(format_chat_message(&plain), "[14:05:09] user: hello");

        let with_attachments: ChatMessage = serde_json::from_value(serde_json::json!({
            "id": Uuid::now_v7(),
            "session_id": sid,
            "role": "user",
            "content": "check these",
            "attachments": [
                {
                    "id": Uuid::now_v7(),
                    "name": "shot.png",
                    "kind": "image",
                    "mime_type": "image/png",
                    "size_bytes": 2048,
                    "sha256": "abc",
                    "local_path": "/var/xqcode/attachments/shot.png",
                    "preview_url": "http://127.0.0.1:7500/att/1"
                },
                {
                    "id": Uuid::now_v7(),
                    "name": "remote.pdf",
                    "kind": "file",
                    "mime_type": "application/pdf",
                    "size_bytes": 4096,
                    "sha256": "def",
                    "preview_url": "http://127.0.0.1:7500/att/2"
                },
                {
                    "id": Uuid::now_v7(),
                    "name": "inline.txt",
                    "kind": "file",
                    "mime_type": "text/plain",
                    "size_bytes": 12,
                    "sha256": "ghi"
                }
            ],
            "created_at": "2026-12-21T14:05:09Z"
        }))
        .unwrap();
        assert_eq!(
            format_chat_message(&with_attachments),
            [
                "[14:05:09] user: check these",
                "  [attachment] shot.png (image/png, 2048 bytes) /var/xqcode/attachments/shot.png",
                "  [attachment] remote.pdf (application/pdf, 4096 bytes) http://127.0.0.1:7500/att/2",
                "  [attachment] inline.txt (text/plain, 12 bytes)",
            ]
            .join("\n")
        );
    }
}
