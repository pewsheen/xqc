use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};
use uuid::Uuid;
use xqcode_core::{HubSyncReport, SkillEntry};
use xqcode_proto::{
    AgentKind, ArtifactRef, AttachmentInput, ChatMessage, DaemonEvent, DaemonRequest,
    DaemonResponse, DaemonStatusInfo, GitDiffResult, GitStatusSnapshot, HandoffPacket,
    KnowledgeMode, MemoryEntry, ModelPolicyConfig, OneForAllConfig, PairedDevice, PairingTicket,
    ProjectRecord, ProviderStatus, ProviderUsageLimitsConfig, ProviderUsageSnapshot, QuotaPolicy,
    RemoteHostConfig, RemoteTransport, RpcEnvelope, RpcResponseEnvelope, SessionId, SessionInfo,
    SessionMode, SwarmId, SwarmPattern, SwarmRun, VoiceCaptureStatus, WireMessage,
};

/// Prevents background `DaemonBridge` threads from auto-restarting `xqcd` while
/// the user is explicitly executing `Quit Completely (App + Daemon)`.
static QUITTING_DAEMON: AtomicBool = AtomicBool::new(false);
/// Prevents any `DaemonBridge` reconnect or daemon auto-start once desktop quit starts.
static QUITTING_APP: AtomicBool = AtomicBool::new(false);

pub fn mark_app_quitting() {
    QUITTING_APP.store(true, Ordering::Release);
}

pub fn is_app_quitting() -> bool {
    QUITTING_APP.load(Ordering::Acquire) || QUITTING_DAEMON.load(Ordering::Acquire)
}

pub fn pid_file_for_socket(socket_path: &Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".pid");
    PathBuf::from(os)
}

const MAX_QUEUED_OFFLINE_REQUESTS: usize = 64;
const AUTOSTART_COOLDOWN: Duration = Duration::from_secs(10);
const AUTOSTART_RETRY_DELAYS_MS: &[u64] = &[
    50, 100, 150, 200, 250, 250, 250, 250, 250, 250, 250, 250, 250, 250,
];

#[derive(Debug, Clone)]
pub enum BridgeNotification {
    ConnectionChanged(bool),
    Event(DaemonEvent),
    SessionsLoaded(Vec<SessionInfo>),
    SessionLoaded(SessionInfo),
    MessagesLoaded {
        session_id: SessionId,
        messages: Vec<ChatMessage>,
    },
    ScreenCaptured {
        session_id: SessionId,
        bytes: Vec<u8>,
    },
    SwarmsLoaded(Vec<SwarmRun>),
    SwarmLoaded(SwarmRun),
    SkillsLoaded(Vec<SkillEntry>),
    HubSynced(HubSyncReport),
    ArtifactsLoaded(Vec<ArtifactRef>),
    ProvidersLoaded(Vec<ProviderStatus>),
    RemotesLoaded(Vec<RemoteHostConfig>),
    DaemonStatusLoaded(DaemonStatusInfo),
    GitStatusLoaded {
        workspace_path: String,
        status: GitStatusSnapshot,
    },
    GitDiffLoaded(GitDiffResult),
    HandoffAck {
        session_id: SessionId,
        packet: Option<HandoffPacket>,
    },
    RollbackAck(SwarmId),
    ProjectsLoaded(Vec<ProjectRecord>),
    OneForAllLoaded(OneForAllConfig),
    UsageLimitsLoaded {
        config: ProviderUsageLimitsConfig,
        snapshots: Vec<ProviderUsageSnapshot>,
    },
    ModelPolicyLoaded(ModelPolicyConfig),
    MemoriesLoaded(Vec<MemoryEntry>),
    MemorySaved(MemoryEntry),
    MemoryDeleted(Uuid),
    PairingTicketCreated(PairingTicket),
    PairedDevicesLoaded(Vec<PairedDevice>),
    PairedDeviceRevoked(Uuid),
    VoiceStatusLoaded(VoiceCaptureStatus),
    /// Recorder / speech-to-text pipeline failed (missing `sox`/`ffmpeg`, no STT provider, ...).
    VoiceCaptureFailed(String),
    ErrorMessage(String),
}

#[derive(Debug, Clone)]
enum PendingRpcKind {
    Ping,
    DaemonStatus,
    ListProviders,
    CreateSession,
    ListSessions,
    GetSession,
    GetMessages(SessionId),
    CaptureScreen(SessionId),
    SendPrompt,
    ApproveAction,
    RespondInteraction,
    KillSession,
    HandoffSession(SessionId),
    StartSwarm,
    StartOrchestratedSwarm,
    CreateMeeting,
    ListSwarms,
    OvercookedRollback(SwarmId),
    ListSkills,
    SyncHub,
    ListArtifacts,
    ListRemotes,
    AddRemote,
    GetGitStatus(String),
    GetGitDiff,
    ListProjects,
    AddProject,
    RemoveProject,
    SteerProject,
    VerifyProject,
    GetOrCreateAssistant,
    BroadcastPrompt,
    SetSessionKnowledgeMode,
    GetOneForAllConfig,
    SetOneForAllConfig,
    GetUsageLimits,
    SetUsageLimits,
    CheckProviderUsage,
    GetModelPolicy,
    SetModelPolicy,
    ListMemories,
    PutMemory,
    DeleteMemory(Uuid),
    SetSessionPartyMode,
    SetSessionModel,
    RenameSession,
    CreatePairingTicket,
    ListPairedDevices,
    RevokePairedDevice(Uuid),
    VoiceStatus,
    StartVoiceCapture,
    StopVoiceCapture(Option<SessionId>),
    Shutdown,
    Other,
}

impl PendingRpcKind {
    fn is_voice(&self) -> bool {
        matches!(
            self,
            Self::VoiceStatus | Self::StartVoiceCapture | Self::StopVoiceCapture(_)
        )
    }
}

impl PendingRpcKind {
    fn from_request(req: &DaemonRequest) -> Self {
        match req {
            DaemonRequest::Ping => Self::Ping,
            DaemonRequest::DaemonStatus => Self::DaemonStatus,
            DaemonRequest::ListProviders => Self::ListProviders,
            DaemonRequest::CreateSession { .. } => Self::CreateSession,
            DaemonRequest::ListSessions => Self::ListSessions,
            DaemonRequest::GetSession { .. } => Self::GetSession,
            DaemonRequest::GetMessages { session_id } => Self::GetMessages(*session_id),
            DaemonRequest::CaptureScreen { session_id, .. } => Self::CaptureScreen(*session_id),
            DaemonRequest::SendPrompt { .. } => Self::SendPrompt,
            DaemonRequest::ApproveAction { .. } => Self::ApproveAction,
            DaemonRequest::RespondInteraction { .. } => Self::RespondInteraction,
            DaemonRequest::KillSession { .. } => Self::KillSession,
            DaemonRequest::HandoffSession { session_id, .. } => Self::HandoffSession(*session_id),
            DaemonRequest::StartSwarm { .. } => Self::StartSwarm,
            DaemonRequest::StartOrchestratedSwarm { .. } => Self::StartOrchestratedSwarm,
            DaemonRequest::CreateMeeting { .. } => Self::CreateMeeting,
            DaemonRequest::ListSwarms => Self::ListSwarms,
            DaemonRequest::OvercookedRollback { swarm_id } => Self::OvercookedRollback(*swarm_id),
            DaemonRequest::ListSkills { .. } => Self::ListSkills,
            DaemonRequest::SyncHub { .. } => Self::SyncHub,
            DaemonRequest::ListArtifacts => Self::ListArtifacts,
            DaemonRequest::ListRemotes => Self::ListRemotes,
            DaemonRequest::AddRemote { .. } => Self::AddRemote,
            DaemonRequest::GetGitStatus { workspace_path, .. } => {
                Self::GetGitStatus(workspace_path.clone().unwrap_or_default())
            }
            DaemonRequest::GetGitDiff { .. } => Self::GetGitDiff,
            DaemonRequest::ListProjects => Self::ListProjects,
            DaemonRequest::AddProject { .. } => Self::AddProject,
            DaemonRequest::RemoveProject { .. } => Self::RemoveProject,
            DaemonRequest::SteerProject { .. } => Self::SteerProject,
            DaemonRequest::VerifyProject { .. } => Self::VerifyProject,
            DaemonRequest::GetOrCreateAssistant { .. } => Self::GetOrCreateAssistant,
            DaemonRequest::BroadcastPrompt { .. } => Self::BroadcastPrompt,
            DaemonRequest::SetSessionKnowledgeMode { .. } => Self::SetSessionKnowledgeMode,
            DaemonRequest::GetOneForAllConfig => Self::GetOneForAllConfig,
            DaemonRequest::SetOneForAllConfig { .. } => Self::SetOneForAllConfig,
            DaemonRequest::GetUsageLimits => Self::GetUsageLimits,
            DaemonRequest::SetUsageLimits { .. } => Self::SetUsageLimits,
            DaemonRequest::CheckProviderUsage { .. } => Self::CheckProviderUsage,
            DaemonRequest::GetModelPolicy => Self::GetModelPolicy,
            DaemonRequest::SetModelPolicy { .. } => Self::SetModelPolicy,
            DaemonRequest::ListMemories { .. } => Self::ListMemories,
            DaemonRequest::PutMemory { .. } => Self::PutMemory,
            DaemonRequest::DeleteMemory { id } => Self::DeleteMemory(*id),
            DaemonRequest::SetSessionPartyMode { .. } => Self::SetSessionPartyMode,
            DaemonRequest::SetSessionModel { .. } => Self::SetSessionModel,
            DaemonRequest::RenameSession { .. } => Self::RenameSession,
            DaemonRequest::CreatePairingTicket { .. } => Self::CreatePairingTicket,
            DaemonRequest::ListPairedDevices => Self::ListPairedDevices,
            DaemonRequest::RevokePairedDevice { device_id } => Self::RevokePairedDevice(*device_id),
            DaemonRequest::VoiceStatus => Self::VoiceStatus,
            DaemonRequest::StartVoiceCapture => Self::StartVoiceCapture,
            DaemonRequest::StopVoiceCapture { session_id, .. } => {
                Self::StopVoiceCapture(*session_id)
            }
            DaemonRequest::Shutdown { .. } => Self::Shutdown,
            _ => Self::Other,
        }
    }
}

pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("XQCODE_SOCKET")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xqcode")
        .join("xqcd.sock")
}

/// Resolves the `xqcd` daemon binary path, preferring a sibling binary next to the
/// running executable (e.g. `target/debug/xqcd` or inside a macOS app bundle) before
/// falling back to `xqcd` on `PATH`.
pub fn resolve_xqcd_binary() -> PathBuf {
    if let Some(sibling) = std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.join("xqcd")))
        && sibling.is_file()
    {
        return sibling;
    }
    PathBuf::from("xqcd")
}

/// Synchronously sends `DaemonRequest::Shutdown { clear_sessions }` to a running local
/// `xqcd` daemon over its Unix domain socket and waits briefly for the daemon to exit.
/// Falls back to signaling the recorded `<socket>.pid` (`SIGTERM`, then `SIGKILL` if stuck)
/// so a wedged daemon can never survive `Quit Completely (App + Daemon)`.
/// Returns `true` if `xqcd` is stopped.
pub fn shutdown_daemon_sync(socket_path: &Path, clear_sessions: bool) -> bool {
    QUITTING_DAEMON.store(true, Ordering::Release);
    QUITTING_APP.store(true, Ordering::Release);
    #[cfg(unix)]
    {
        use std::io::{BufRead, Write};
        use std::os::unix::net::UnixStream as StdUnixStream;

        let pid_path = pid_file_for_socket(socket_path);
        let recorded_pid = std::fs::read_to_string(&pid_path)
            .ok()
            .and_then(|raw| raw.trim().parse::<u32>().ok())
            .filter(|&pid| pid > 1);

        let mut stopped = false;
        if let Ok(mut stream) = StdUnixStream::connect(socket_path) {
            let _ = stream.set_write_timeout(Some(Duration::from_millis(600)));
            let _ = stream.set_read_timeout(Some(Duration::from_millis(1000)));

            let env = RpcEnvelope {
                id: 1,
                request: DaemonRequest::Shutdown { clear_sessions },
            };
            if let Ok(mut payload) = serde_json::to_string(&env) {
                payload.push('\n');
                if stream.write_all(payload.as_bytes()).is_ok() {
                    let _ = stream.flush();
                    let mut reader = std::io::BufReader::new(stream);
                    let mut line = String::new();
                    let _ = reader.read_line(&mut line);
                }
            }

            // Wait briefly for `xqcd` to finish tearing down its socket and exit.
            let deadline = Instant::now() + Duration::from_millis(900);
            while Instant::now() < deadline {
                if !socket_path.exists() || StdUnixStream::connect(socket_path).is_err() {
                    stopped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
        }

        if !stopped && let Some(pid) = recorded_pid {
            let pid_str = pid.to_string();
            let _ = Command::new("/bin/kill")
                .args(["-TERM", &pid_str])
                .status();
            let deadline = Instant::now() + Duration::from_millis(450);
            while Instant::now() < deadline {
                let alive = Command::new("/bin/kill")
                    .args(["-0", &pid_str])
                    .status()
                    .is_ok_and(|s| s.success());
                if !alive {
                    stopped = true;
                    break;
                }
                std::thread::sleep(Duration::from_millis(35));
            }
            if !stopped {
                let _ = Command::new("/bin/kill")
                    .args(["-KILL", &pid_str])
                    .status();
                std::thread::sleep(Duration::from_millis(80));
                stopped = true;
            }
        }

        if stopped || !socket_path.exists() || StdUnixStream::connect(socket_path).is_err() {
            let _ = std::fs::remove_file(socket_path);
            let _ = std::fs::remove_file(&pid_path);
            return true;
        }
        false
    }
    #[cfg(not(unix))]
    {
        let _ = (socket_path, clear_sessions);
        false
    }
}

struct BridgeCommand {
    request: DaemonRequest,
    staged_cleanup_paths: Vec<PathBuf>,
}

impl BridgeCommand {
    fn simple(request: DaemonRequest) -> Self {
        Self {
            request,
            staged_cleanup_paths: Vec::new(),
        }
    }
}

pub struct DaemonBridge {
    socket_path: PathBuf,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    cmd_tx: mpsc::UnboundedSender<BridgeCommand>,
    inbound: Arc<Mutex<VecDeque<BridgeNotification>>>,
    next_id: Arc<AtomicU64>,
    mock_outbound: Option<Arc<Mutex<Vec<DaemonRequest>>>>,
    _worker: Option<std::thread::JoinHandle<()>>,
}

impl Drop for DaemonBridge {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }
}

impl DaemonBridge {
    pub fn connect_default(workspace_path: String) -> Self {
        Self::connect_to_with_autostart(default_socket_path(), workspace_path, true)
    }

    pub fn connect_to(socket_path: PathBuf, workspace_path: String) -> Self {
        Self::connect_to_with_autostart(socket_path, workspace_path, false)
    }

    pub fn connect_to_with_autostart(
        socket_path: PathBuf,
        workspace_path: String,
        auto_start: bool,
    ) -> Self {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let connected = Arc::new(AtomicBool::new(false));
        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_notify = Arc::new(Notify::new());
        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let next_id = Arc::new(AtomicU64::new(1));

        let thread_socket = socket_path.clone();
        let thread_connected = Arc::clone(&connected);
        let thread_shutdown = Arc::clone(&shutdown);
        let thread_notify = Arc::clone(&shutdown_notify);
        let thread_inbound = Arc::clone(&inbound);
        let thread_next_id = Arc::clone(&next_id);

        let worker = std::thread::Builder::new()
            .name("xqcode-daemon-bridge".to_string())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    push_note(
                        &thread_inbound,
                        BridgeNotification::ErrorMessage(
                            "failed to initialize Tokio runtime for daemon bridge".to_string(),
                        ),
                    );
                    return;
                };
                rt.block_on(run_bridge_loop(
                    thread_socket,
                    workspace_path,
                    auto_start,
                    cmd_rx,
                    thread_connected,
                    thread_shutdown,
                    thread_notify,
                    thread_inbound,
                    thread_next_id,
                ));
            })
            .ok();

        Self {
            socket_path,
            connected,
            shutdown,
            shutdown_notify,
            cmd_tx,
            inbound,
            next_id,
            mock_outbound: None,
            _worker: worker,
        }
    }

    /// Creates an in-memory offline bridge (never opens sockets or spawns OS threads).
    /// Useful for headless GPUI unit tests.
    pub fn disconnected_mock() -> Self {
        let (cmd_tx, _cmd_rx) = mpsc::unbounded_channel();
        Self {
            socket_path: default_socket_path(),
            connected: Arc::new(AtomicBool::new(false)),
            shutdown: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            cmd_tx,
            inbound: Arc::new(Mutex::new(VecDeque::new())),
            next_id: Arc::new(AtomicU64::new(1)),
            mock_outbound: Some(Arc::new(Mutex::new(Vec::new()))),
            _worker: None,
        }
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Acquire)
    }

    /// Immediately stops the background reconnect/RPC loop so desktop shutdown never stalls.
    pub fn shutdown_now(&self) {
        self.shutdown.store(true, Ordering::Release);
        self.shutdown_notify.notify_waiters();
    }

    pub fn socket_path(&self) -> &Path {
        &self.socket_path
    }

    pub fn drain_notifications(&self) -> Vec<BridgeNotification> {
        let mut guard = self.inbound.lock();
        guard.drain(..).collect()
    }

    pub fn push_local_notification(&self, note: BridgeNotification) {
        push_note(&self.inbound, note);
    }

    pub fn take_recorded_requests(&self) -> Vec<DaemonRequest> {
        match &self.mock_outbound {
            Some(log) => std::mem::take(&mut *log.lock()),
            None => Vec::new(),
        }
    }

    fn send_request(&self, req: DaemonRequest) {
        self.send_request_with_cleanup(req, Vec::new());
    }

    fn send_request_with_cleanup(&self, req: DaemonRequest, staged_cleanup_paths: Vec<PathBuf>) {
        if let Some(log) = &self.mock_outbound {
            log.lock().push(req.clone());
        }
        let _ = self.cmd_tx.send(BridgeCommand {
            request: req,
            staged_cleanup_paths,
        });
    }

    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn request_refresh_all(&self, workspace_path: &str) {
        self.list_projects();
        self.get_one_for_all_config();
        self.get_usage_limits();
        self.list_memories(None, None, Some(50));
        self.list_sessions();
        self.list_swarms();
        self.list_artifacts();
        self.list_providers();
        self.list_remotes();
        self.list_skills(workspace_path.to_string());
        self.get_git_status(None, Some(workspace_path.to_string()));
    }

    pub fn list_sessions(&self) {
        self.send_request(DaemonRequest::ListSessions);
    }

    pub fn get_messages(&self, session_id: SessionId) {
        self.send_request(DaemonRequest::GetMessages { session_id });
    }

    pub fn create_session(
        &self,
        label: Option<String>,
        workspace_path: String,
        mode: SessionMode,
        agent: AgentKind,
        cols: Option<u16>,
        rows: Option<u16>,
    ) {
        self.create_session_with_model(label, workspace_path, mode, agent, None, cols, rows);
    }

    #[allow(clippy::too_many_arguments)]
    pub fn create_session_with_model(
        &self,
        label: Option<String>,
        workspace_path: String,
        mode: SessionMode,
        agent: AgentKind,
        model: Option<String>,
        cols: Option<u16>,
        rows: Option<u16>,
    ) {
        self.send_request(DaemonRequest::CreateSession {
            label,
            workspace_path,
            mode,
            agent,
            model,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::default(),
            cols,
            rows,
        });
    }

    pub fn send_prompt(&self, session_id: SessionId, prompt: String) {
        self.send_prompt_with_attachments(session_id, prompt, Vec::new(), Vec::new());
    }

    pub fn send_prompt_with_attachments(
        &self,
        session_id: SessionId,
        prompt: String,
        attachments: Vec<AttachmentInput>,
        staged_cleanup_paths: Vec<PathBuf>,
    ) {
        self.send_request_with_cleanup(
            DaemonRequest::SendPrompt {
                session_id,
                prompt,
                attachments,
            },
            staged_cleanup_paths,
        );
    }

    pub fn send_pty_input(&self, session_id: SessionId, bytes: &[u8]) {
        if bytes.is_empty() {
            return;
        }
        self.send_request(DaemonRequest::PtyInput {
            session_id,
            data_b64: BASE64.encode(bytes),
        });
    }

    pub fn resize_pty(&self, session_id: SessionId, cols: u16, rows: u16) {
        self.send_request(DaemonRequest::PtyResize {
            session_id,
            cols,
            rows,
        });
    }

    pub fn capture_screen(&self, session_id: SessionId, max_bytes: Option<usize>) {
        self.send_request(DaemonRequest::CaptureScreen {
            session_id,
            max_bytes,
        });
    }

    pub fn approve_action(&self, session_id: SessionId, approved: bool, note: Option<String>) {
        self.send_request(DaemonRequest::ApproveAction {
            session_id,
            approved,
            note,
        });
    }

    pub fn respond_interaction(
        &self,
        session_id: SessionId,
        request_id: String,
        option_id: Option<String>,
        approved: Option<bool>,
        text: Option<String>,
    ) {
        self.send_request(DaemonRequest::RespondInteraction {
            session_id,
            request_id,
            option_id,
            approved,
            text,
        });
    }

    pub fn handoff_session(
        &self,
        session_id: SessionId,
        target_agent: AgentKind,
        target_model: Option<String>,
        reason: Option<String>,
    ) {
        self.send_request(DaemonRequest::HandoffSession {
            session_id,
            target_agent,
            target_model,
            reason,
        });
    }

    pub fn kill_session(&self, session_id: SessionId) {
        self.send_request(DaemonRequest::KillSession { session_id });
    }

    pub fn create_child_session(
        &self,
        parent_id: SessionId,
        label: Option<String>,
        workspace_path: String,
        agent: AgentKind,
        model: Option<String>,
    ) {
        self.send_request(DaemonRequest::CreateSession {
            label,
            workspace_path,
            mode: SessionMode::Gui,
            agent,
            model,
            command: None,
            parent_id: Some(parent_id),
            die_with_parent: true,
            quota_policy: QuotaPolicy::default(),
            cols: None,
            rows: None,
        });
    }

    pub fn start_orchestrated_swarm(
        &self,
        mission: String,
        workspace_path: String,
        root_agent: AgentKind,
        root_model: Option<String>,
        worker_agents: Vec<AgentKind>,
        pattern: SwarmPattern,
    ) {
        self.send_request(DaemonRequest::StartOrchestratedSwarm {
            mission,
            workspace_path,
            root_agent,
            root_model,
            worker_agents,
            pattern,
        });
    }

    pub fn create_meeting(&self, orchestrator_id: SessionId, topic: Option<String>) {
        self.send_request(DaemonRequest::CreateMeeting {
            orchestrator_id,
            topic: topic.unwrap_or_else(|| "Emergency Sync".to_string()),
        });
    }

    pub fn start_swarm(
        &self,
        mission: String,
        workspace_path: String,
        pattern: SwarmPattern,
        agents: Vec<AgentKind>,
    ) {
        self.send_request(DaemonRequest::StartSwarm {
            mission,
            workspace_path,
            pattern,
            agents,
        });
    }

    pub fn list_swarms(&self) {
        self.send_request(DaemonRequest::ListSwarms);
    }

    pub fn overcooked_rollback(&self, swarm_id: SwarmId) {
        self.send_request(DaemonRequest::OvercookedRollback { swarm_id });
    }

    pub fn list_skills(&self, workspace_path: String) {
        self.send_request(DaemonRequest::ListSkills { workspace_path });
    }

    pub fn sync_hub(&self, workspace_path: String) {
        self.send_request(DaemonRequest::SyncHub { workspace_path });
    }

    pub fn list_artifacts(&self) {
        self.send_request(DaemonRequest::ListArtifacts);
    }

    pub fn list_providers(&self) {
        self.send_request(DaemonRequest::ListProviders);
    }

    pub fn list_remotes(&self) {
        self.send_request(DaemonRequest::ListRemotes);
    }

    pub fn add_remote(&self, name: String, transport: RemoteTransport, target: String) {
        self.send_request(DaemonRequest::AddRemote {
            name,
            transport,
            target,
        });
    }

    pub fn get_git_status(&self, session_id: Option<SessionId>, workspace_path: Option<String>) {
        self.send_request(DaemonRequest::GetGitStatus {
            session_id,
            workspace_path,
        });
    }

    pub fn get_git_diff(
        &self,
        session_id: Option<SessionId>,
        workspace_path: Option<String>,
        file_path: Option<String>,
        staged: bool,
    ) {
        self.send_request(DaemonRequest::GetGitDiff {
            session_id,
            workspace_path,
            file_path,
            staged,
        });
    }

    pub fn list_projects(&self) {
        self.send_request(DaemonRequest::ListProjects);
    }

    pub fn add_project(&self, path: String, name: Option<String>) {
        self.send_request(DaemonRequest::AddProject {
            path,
            name,
            create_dir: false,
            git_init: false,
            goal: None,
        });
    }

    pub fn remove_project(&self, path: String) {
        self.send_request(DaemonRequest::RemoveProject { path });
    }

    pub fn steer_project(
        &self,
        path: String,
        direction: String,
        abort_active_swarms: bool,
        redirect_workers: bool,
    ) {
        self.send_request(DaemonRequest::SteerProject {
            path,
            direction,
            abort_active_swarms,
            redirect_workers,
        });
    }

    pub fn verify_project(
        &self,
        path: String,
        command: Option<String>,
        timeout_secs: Option<u64>,
    ) {
        self.send_request(DaemonRequest::VerifyProject {
            path,
            command,
            timeout_secs,
        });
    }

    pub fn get_or_create_assistant(
        &self,
        workspace_path: Option<String>,
        agent: Option<AgentKind>,
        model: Option<String>,
    ) {
        self.send_request(DaemonRequest::GetOrCreateAssistant {
            workspace_path,
            agent,
            model,
        });
    }

    pub fn broadcast_prompt(
        &self,
        prompt: String,
        workspace_path: Option<String>,
        exclude_session_id: Option<SessionId>,
    ) {
        self.send_request(DaemonRequest::BroadcastPrompt {
            prompt,
            workspace_path,
            exclude_session_id,
        });
    }

    pub fn set_session_knowledge_mode(&self, session_id: SessionId, mode: KnowledgeMode) {
        self.send_request(DaemonRequest::SetSessionKnowledgeMode { session_id, mode });
    }

    pub fn get_one_for_all_config(&self) {
        self.send_request(DaemonRequest::GetOneForAllConfig);
    }

    pub fn set_one_for_all_config(&self, config: OneForAllConfig) {
        self.send_request(DaemonRequest::SetOneForAllConfig { config });
    }

    pub fn get_usage_limits(&self) {
        self.send_request(DaemonRequest::GetUsageLimits);
    }

    pub fn set_usage_limits(&self, config: ProviderUsageLimitsConfig) {
        self.send_request(DaemonRequest::SetUsageLimits { config });
    }

    pub fn check_provider_usage(&self, agent: Option<AgentKind>, refresh: bool) {
        self.send_request(DaemonRequest::CheckProviderUsage { agent, refresh });
    }

    pub fn set_model_policy(&self, config: ModelPolicyConfig) {
        self.send_request(DaemonRequest::SetModelPolicy { config });
    }

    pub fn list_memories(
        &self,
        query: Option<String>,
        workspace_path: Option<String>,
        limit: Option<usize>,
    ) {
        self.send_request(DaemonRequest::ListMemories {
            query,
            workspace_path,
            limit,
        });
    }

    pub fn put_memory(
        &self,
        key: String,
        content: String,
        tags: Vec<String>,
        workspace_path: Option<String>,
        source_session_id: Option<SessionId>,
        source_agent: Option<AgentKind>,
    ) {
        self.send_request(DaemonRequest::PutMemory {
            key,
            content,
            tags,
            workspace_path,
            source_session_id,
            source_agent,
        });
    }

    pub fn delete_memory(&self, id: Uuid) {
        self.send_request(DaemonRequest::DeleteMemory { id });
    }

    pub fn set_session_party_mode(&self, session_id: SessionId, enabled: bool) {
        self.send_request(DaemonRequest::SetSessionPartyMode {
            session_id,
            enabled,
        });
    }

    pub fn set_session_model(
        &self,
        session_id: SessionId,
        agent: Option<AgentKind>,
        model: Option<String>,
    ) {
        self.send_request(DaemonRequest::SetSessionModel {
            session_id,
            agent,
            model,
        });
    }

    pub fn rename_session(&self, session_id: SessionId, label: String) {
        self.send_request(DaemonRequest::RenameSession { session_id, label });
    }

    pub fn create_pairing_ticket(&self, ttl_secs: Option<u64>, label: Option<String>) {
        self.send_request(DaemonRequest::CreatePairingTicket { ttl_secs, label });
    }

    pub fn list_paired_devices(&self) {
        self.send_request(DaemonRequest::ListPairedDevices);
    }

    pub fn revoke_paired_device(&self, device_id: Uuid) {
        self.send_request(DaemonRequest::RevokePairedDevice { device_id });
    }

    pub fn voice_status(&self) {
        self.send_request(DaemonRequest::VoiceStatus);
    }

    pub fn start_voice_capture(&self) {
        self.send_request(DaemonRequest::StartVoiceCapture);
    }

    pub fn stop_voice_capture(&self, session_id: Option<SessionId>, auto_send: bool) {
        self.send_request(DaemonRequest::StopVoiceCapture {
            session_id,
            auto_send,
        });
    }
}

fn push_note(inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>, note: BridgeNotification) {
    inbound.lock().push_back(note);
}

fn buffer_offline_request<T>(queue: &mut VecDeque<T>, req: T) {
    if queue.len() >= MAX_QUEUED_OFFLINE_REQUESTS {
        queue.pop_front();
    }
    queue.push_back(req);
}

fn cleanup_staged_files(paths: &[PathBuf]) {
    for path in paths {
        let _ = std::fs::remove_file(path);
    }
}

fn spawn_xqcd_detached(socket_path: &Path) -> std::io::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }

    let bin = resolve_xqcd_binary();
    let mut cmd = Command::new(&bin);
    cmd.arg("serve")
        .arg("--socket")
        .arg(socket_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());

    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }

    cmd.spawn().map(|_| ())
}

async fn wait_and_buffer(
    duration: Duration,
    shutdown: &AtomicBool,
    shutdown_notify: &Notify,
    cmd_rx: &mut mpsc::UnboundedReceiver<BridgeCommand>,
    queued_requests: &mut VecDeque<BridgeCommand>,
) {
    let sleep = tokio::time::sleep(duration);
    tokio::pin!(sleep);
    loop {
        tokio::select! {
            _ = shutdown_notify.notified() => break,
            _ = &mut sleep => break,
            maybe_req = cmd_rx.recv() => {
                match maybe_req {
                    Some(req) => buffer_offline_request(queued_requests, req),
                    None => {
                        shutdown.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_bridge_loop(
    socket_path: PathBuf,
    workspace_path: String,
    auto_start: bool,
    mut cmd_rx: mpsc::UnboundedReceiver<BridgeCommand>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    inbound: Arc<Mutex<VecDeque<BridgeNotification>>>,
    next_id: Arc<AtomicU64>,
) {
    let mut queued_requests: VecDeque<BridgeCommand> = VecDeque::new();
    let mut last_autostart: Option<Instant> = None;

    while !shutdown.load(Ordering::Acquire) && !is_app_quitting() {
        let mut connect_res = UnixStream::connect(&socket_path).await;

        if connect_res.is_err()
            && auto_start
            && !is_app_quitting()
            && last_autostart.is_none_or(|t| t.elapsed() >= AUTOSTART_COOLDOWN)
        {
            last_autostart = Some(Instant::now());
            match spawn_xqcd_detached(&socket_path) {
                Ok(()) => {
                    tracing::info!(
                        socket = %socket_path.display(),
                        "auto-started detached xqcd daemon"
                    );
                    for &delay_ms in AUTOSTART_RETRY_DELAYS_MS {
                        if shutdown.load(Ordering::Acquire) || is_app_quitting() {
                            break;
                        }
                        wait_and_buffer(
                            Duration::from_millis(delay_ms),
                            &shutdown,
                            &shutdown_notify,
                            &mut cmd_rx,
                            &mut queued_requests,
                        )
                        .await;
                        if shutdown.load(Ordering::Acquire) || is_app_quitting() {
                            break;
                        }
                        connect_res = UnixStream::connect(&socket_path).await;
                        if connect_res.is_ok() {
                            break;
                        }
                    }
                }
                Err(err) => {
                    tracing::warn!(
                        socket = %socket_path.display(),
                        error = %err,
                        "failed to auto-start xqcd daemon"
                    );
                    push_note(
                        &inbound,
                        BridgeNotification::ErrorMessage(format!(
                            "Failed to auto-start xqcd daemon: {err}"
                        )),
                    );
                }
            }
        }

        match connect_res {
            Ok(stream) => {
                connected.store(true, Ordering::Release);
                push_note(&inbound, BridgeNotification::ConnectionChanged(true));

                let (read_half, mut write_half) = stream.into_split();
                let mut lines = BufReader::new(read_half).lines();
                let mut pending: HashMap<u64, PendingRpcKind> = HashMap::new();
                let mut pending_cleanup: HashMap<u64, Vec<PathBuf>> = HashMap::new();

                let initial_requests = vec![
                    DaemonRequest::Subscribe { session_id: None },
                    DaemonRequest::DaemonStatus,
                    DaemonRequest::ListProjects,
                    DaemonRequest::GetOneForAllConfig,
                    DaemonRequest::GetUsageLimits,
                    DaemonRequest::ListMemories {
                        query: None,
                        workspace_path: None,
                        limit: Some(50),
                    },
                    DaemonRequest::ListProviders,
                    DaemonRequest::ListRemotes,
                    DaemonRequest::ListSessions,
                    DaemonRequest::ListSwarms,
                    DaemonRequest::ListArtifacts,
                    DaemonRequest::ListSkills {
                        workspace_path: workspace_path.clone(),
                    },
                    DaemonRequest::GetGitStatus {
                        session_id: None,
                        workspace_path: Some(workspace_path.clone()),
                    },
                ];

                let mut write_failed = false;
                for req in initial_requests {
                    if send_rpc_frame(
                        &mut write_half,
                        &next_id,
                        &mut pending,
                        &mut pending_cleanup,
                        BridgeCommand::simple(req),
                    )
                    .await
                    .is_err()
                    {
                        write_failed = true;
                        break;
                    }
                }

                // Flush any requests buffered while connecting or waiting for auto-start.
                while !write_failed {
                    let Some(cmd) = queued_requests.pop_front() else {
                        break;
                    };
                    let retry_cmd = BridgeCommand {
                        request: cmd.request.clone(),
                        staged_cleanup_paths: cmd.staged_cleanup_paths.clone(),
                    };
                    if send_rpc_frame(
                        &mut write_half,
                        &next_id,
                        &mut pending,
                        &mut pending_cleanup,
                        cmd,
                    )
                    .await
                    .is_err()
                    {
                        queued_requests.push_front(retry_cmd);
                        write_failed = true;
                        break;
                    }
                }

                while !write_failed && !shutdown.load(Ordering::Acquire) {
                    tokio::select! {
                        _ = shutdown_notify.notified() => {
                            break;
                        }
                        line_res = lines.next_line() => {
                            match line_res {
                                Ok(Some(line)) => {
                                    let trimmed = line.trim();
                                    if !trimmed.is_empty() {
                                        handle_wire_line(
                                            trimmed,
                                            &mut pending,
                                            &mut pending_cleanup,
                                            &inbound,
                                        );
                                    }
                                }
                                Ok(None) | Err(_) => {
                                    break;
                                }
                            }
                        }
                        maybe_req = cmd_rx.recv() => {
                            match maybe_req {
                                Some(cmd) => {
                                    let retry_cmd = BridgeCommand {
                                        request: cmd.request.clone(),
                                        staged_cleanup_paths: cmd.staged_cleanup_paths.clone(),
                                    };
                                    if send_rpc_frame(
                                        &mut write_half,
                                        &next_id,
                                        &mut pending,
                                        &mut pending_cleanup,
                                        cmd,
                                    )
                                    .await
                                    .is_err()
                                    {
                                        buffer_offline_request(&mut queued_requests, retry_cmd);
                                        break;
                                    }
                                }
                                None => {
                                    shutdown.store(true, Ordering::Release);
                                    break;
                                }
                            }
                        }
                    }
                }

                if connected.swap(false, Ordering::AcqRel) {
                    push_note(&inbound, BridgeNotification::ConnectionChanged(false));
                }
            }
            Err(_) => {
                if connected.swap(false, Ordering::AcqRel) {
                    push_note(&inbound, BridgeNotification::ConnectionChanged(false));
                }
            }
        }

        if shutdown.load(Ordering::Acquire) {
            break;
        }

        // Wait before periodic reconnect, buffering up to MAX_QUEUED_OFFLINE_REQUESTS requests.
        wait_and_buffer(
            Duration::from_millis(1500),
            &shutdown,
            &shutdown_notify,
            &mut cmd_rx,
            &mut queued_requests,
        )
        .await;
    }
}

async fn send_rpc_frame(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    next_id: &AtomicU64,
    pending: &mut HashMap<u64, PendingRpcKind>,
    pending_cleanup: &mut HashMap<u64, Vec<PathBuf>>,
    cmd: BridgeCommand,
) -> std::io::Result<()> {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let kind = PendingRpcKind::from_request(&cmd.request);
    let envelope = RpcEnvelope {
        id,
        request: cmd.request,
    };
    let mut line = serde_json::to_string(&envelope)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    pending.insert(id, kind);
    if !cmd.staged_cleanup_paths.is_empty() {
        pending_cleanup.insert(id, cmd.staged_cleanup_paths);
    }
    if let Err(err) = writer.write_all(line.as_bytes()).await {
        pending.remove(&id);
        pending_cleanup.remove(&id);
        return Err(err);
    }
    writer.flush().await
}

fn handle_wire_line(
    line: &str,
    pending: &mut HashMap<u64, PendingRpcKind>,
    pending_cleanup: &mut HashMap<u64, Vec<PathBuf>>,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    if let Ok(msg) = serde_json::from_str::<WireMessage>(line) {
        match msg {
            WireMessage::Event(ev) => push_note(inbound, BridgeNotification::Event(ev)),
            WireMessage::Response(resp) => {
                handle_rpc_response_with_cleanup(resp, pending, pending_cleanup, inbound);
            }
        }
        return;
    }

    if let Ok(resp) = serde_json::from_str::<RpcResponseEnvelope>(line) {
        handle_rpc_response_with_cleanup(resp, pending, pending_cleanup, inbound);
        return;
    }

    if let Ok(ev) = serde_json::from_str::<DaemonEvent>(line) {
        push_note(inbound, BridgeNotification::Event(ev));
    }
}

#[cfg(test)]
fn handle_rpc_response(
    resp: RpcResponseEnvelope,
    pending: &mut HashMap<u64, PendingRpcKind>,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    let mut pending_cleanup = HashMap::new();
    handle_rpc_response_with_cleanup(resp, pending, &mut pending_cleanup, inbound);
}

fn handle_rpc_response_with_cleanup(
    resp: RpcResponseEnvelope,
    pending: &mut HashMap<u64, PendingRpcKind>,
    pending_cleanup: &mut HashMap<u64, Vec<PathBuf>>,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    let kind = pending.remove(&resp.id).unwrap_or(PendingRpcKind::Other);
    let cleanup = pending_cleanup.remove(&resp.id).unwrap_or_default();
    match resp.result {
        DaemonResponse::Error { message, .. } => {
            // Keep staged clipboard files on Error so the user can retry.
            let _ = cleanup;
            let note = if kind.is_voice() {
                BridgeNotification::VoiceCaptureFailed(message)
            } else {
                BridgeNotification::ErrorMessage(message)
            };
            push_note(inbound, note);
        }
        DaemonResponse::Ok { data } => {
            cleanup_staged_files(&cleanup);
            dispatch_ok_payload(kind, data, inbound);
        }
    }
}

fn decode_direct_or_field<T: DeserializeOwned>(data: &serde_json::Value, key: &str) -> Option<T> {
    if let Some(inner) = data.get(key)
        && let Ok(parsed) = serde_json::from_value::<T>(inner.clone())
    {
        return Some(parsed);
    }
    serde_json::from_value::<T>(data.clone()).ok()
}

fn dispatch_ok_payload(
    kind: PendingRpcKind,
    data: serde_json::Value,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    match kind {
        PendingRpcKind::ListSessions => {
            if let Some(sessions) = decode_direct_or_field::<Vec<SessionInfo>>(&data, "sessions") {
                push_note(inbound, BridgeNotification::SessionsLoaded(sessions));
            }
        }
        PendingRpcKind::CreateSession | PendingRpcKind::GetSession => {
            if let Some(session) = decode_direct_or_field::<SessionInfo>(&data, "session") {
                push_note(inbound, BridgeNotification::SessionLoaded(session));
            }
        }
        PendingRpcKind::GetMessages(session_id) => {
            if let Some(messages) = decode_direct_or_field::<Vec<ChatMessage>>(&data, "messages") {
                push_note(
                    inbound,
                    BridgeNotification::MessagesLoaded {
                        session_id,
                        messages,
                    },
                );
            }
        }
        PendingRpcKind::CaptureScreen(session_id) => {
            let bytes = data
                .get("data_b64")
                .and_then(|v| v.as_str())
                .and_then(|s| BASE64.decode(s).ok())
                .or_else(|| {
                    data.get("text")
                        .and_then(|v| v.as_str())
                        .map(|s| s.as_bytes().to_vec())
                })
                .unwrap_or_default();
            push_note(
                inbound,
                BridgeNotification::ScreenCaptured { session_id, bytes },
            );
        }
        PendingRpcKind::ListSwarms | PendingRpcKind::StartSwarm => {
            if matches!(kind, PendingRpcKind::StartSwarm) {
                if let Some(swarm) = decode_direct_or_field::<SwarmRun>(&data, "swarm") {
                    push_note(inbound, BridgeNotification::SwarmLoaded(swarm));
                }
            } else if let Some(swarms) = decode_direct_or_field::<Vec<SwarmRun>>(&data, "swarms") {
                push_note(inbound, BridgeNotification::SwarmsLoaded(swarms));
            }
        }
        PendingRpcKind::StartOrchestratedSwarm => {
            if let Some(workers) = decode_direct_or_field::<Vec<SessionInfo>>(&data, "workers") {
                for worker in workers {
                    push_note(
                        inbound,
                        BridgeNotification::Event(DaemonEvent::SessionCreated { session: worker }),
                    );
                }
            }
            if let Some(orch) = decode_direct_or_field::<SessionInfo>(&data, "orchestrator")
                .or_else(|| decode_direct_or_field::<SessionInfo>(&data, "session"))
            {
                push_note(inbound, BridgeNotification::SessionLoaded(orch));
            }
            if let Some(swarm) = decode_direct_or_field::<SwarmRun>(&data, "swarm") {
                push_note(inbound, BridgeNotification::SwarmLoaded(swarm));
            }
        }
        PendingRpcKind::CreateMeeting => {
            if let Some(meeting) = decode_direct_or_field::<SessionInfo>(&data, "meeting")
                .or_else(|| decode_direct_or_field::<SessionInfo>(&data, "session"))
            {
                push_note(inbound, BridgeNotification::SessionLoaded(meeting));
            }
        }
        PendingRpcKind::OvercookedRollback(swarm_id) => {
            if let Some(swarm) = decode_direct_or_field::<SwarmRun>(&data, "swarm") {
                push_note(inbound, BridgeNotification::SwarmLoaded(swarm));
            }
            push_note(inbound, BridgeNotification::RollbackAck(swarm_id));
        }
        PendingRpcKind::ListSkills => {
            if let Some(skills) = decode_direct_or_field::<Vec<SkillEntry>>(&data, "skills") {
                push_note(inbound, BridgeNotification::SkillsLoaded(skills));
            }
        }
        PendingRpcKind::SyncHub => {
            if let Some(report) = decode_direct_or_field::<HubSyncReport>(&data, "report") {
                push_note(inbound, BridgeNotification::HubSynced(report));
            }
        }
        PendingRpcKind::ListArtifacts => {
            if let Some(artifacts) = decode_direct_or_field::<Vec<ArtifactRef>>(&data, "artifacts")
            {
                push_note(inbound, BridgeNotification::ArtifactsLoaded(artifacts));
            }
        }
        PendingRpcKind::ListProviders => {
            if let Some(providers) =
                decode_direct_or_field::<Vec<ProviderStatus>>(&data, "providers")
            {
                push_note(inbound, BridgeNotification::ProvidersLoaded(providers));
            }
        }
        PendingRpcKind::ListRemotes => {
            if let Some(remotes) = decode_direct_or_field::<Vec<RemoteHostConfig>>(&data, "remotes")
            {
                push_note(inbound, BridgeNotification::RemotesLoaded(remotes));
            }
        }
        PendingRpcKind::AddRemote => {
            if let Some(remotes) = decode_direct_or_field::<Vec<RemoteHostConfig>>(&data, "remotes")
            {
                push_note(inbound, BridgeNotification::RemotesLoaded(remotes));
            } else if let Some(remote) = decode_direct_or_field::<RemoteHostConfig>(&data, "remote")
            {
                push_note(inbound, BridgeNotification::RemotesLoaded(vec![remote]));
            }
        }
        PendingRpcKind::DaemonStatus => {
            if let Some(status) = decode_direct_or_field::<DaemonStatusInfo>(&data, "status") {
                push_note(inbound, BridgeNotification::DaemonStatusLoaded(status));
            }
        }
        PendingRpcKind::GetGitStatus(requested_workspace) => {
            if let Some(status) = decode_direct_or_field::<GitStatusSnapshot>(&data, "status")
                .or_else(|| decode_direct_or_field::<GitStatusSnapshot>(&data, "git_status"))
            {
                let workspace_path = if !requested_workspace.is_empty() {
                    requested_workspace
                } else {
                    data.get("workspace_path")
                        .and_then(|v| v.as_str())
                        .map(ToString::to_string)
                        .or_else(|| status.repo_root.clone())
                        .unwrap_or_default()
                };
                push_note(
                    inbound,
                    BridgeNotification::GitStatusLoaded {
                        workspace_path,
                        status,
                    },
                );
            }
        }
        PendingRpcKind::GetGitDiff => {
            if let Some(diff) = decode_direct_or_field::<GitDiffResult>(&data, "git_diff")
                .or_else(|| decode_direct_or_field::<GitDiffResult>(&data, "diff"))
            {
                push_note(inbound, BridgeNotification::GitDiffLoaded(diff));
            }
        }
        PendingRpcKind::HandoffSession(session_id) => {
            if let Some(session) = data
                .get("session")
                .and_then(|v| serde_json::from_value::<SessionInfo>(v.clone()).ok())
            {
                push_note(inbound, BridgeNotification::SessionLoaded(session));
            }
            let packet = decode_direct_or_field::<HandoffPacket>(&data, "packet");
            push_note(
                inbound,
                BridgeNotification::HandoffAck { session_id, packet },
            );
        }
        PendingRpcKind::ListProjects
        | PendingRpcKind::AddProject
        | PendingRpcKind::RemoveProject
        | PendingRpcKind::SteerProject
        | PendingRpcKind::VerifyProject => {
            if let Some(projects) = decode_direct_or_field::<Vec<ProjectRecord>>(&data, "projects")
            {
                push_note(inbound, BridgeNotification::ProjectsLoaded(projects));
            }
        }
        PendingRpcKind::GetOrCreateAssistant => {
            if let Some(session) = decode_direct_or_field::<SessionInfo>(&data, "session")
                .or_else(|| decode_direct_or_field::<SessionInfo>(&data, "assistant"))
            {
                push_note(inbound, BridgeNotification::SessionLoaded(session));
            }
        }
        PendingRpcKind::SetSessionKnowledgeMode => {
            if let Some(session) = decode_direct_or_field::<SessionInfo>(&data, "session") {
                push_note(
                    inbound,
                    BridgeNotification::Event(DaemonEvent::SessionUpdated { session }),
                );
            }
        }
        PendingRpcKind::GetOneForAllConfig | PendingRpcKind::SetOneForAllConfig => {
            if let Some(config) = decode_direct_or_field::<OneForAllConfig>(&data, "config")
                .or_else(|| decode_direct_or_field::<OneForAllConfig>(&data, "one_for_all"))
            {
                push_note(inbound, BridgeNotification::OneForAllLoaded(config));
            }
        }
        PendingRpcKind::GetUsageLimits
        | PendingRpcKind::SetUsageLimits
        | PendingRpcKind::CheckProviderUsage => {
            let config = decode_direct_or_field::<ProviderUsageLimitsConfig>(&data, "config")
                .unwrap_or_default();
            let snapshots =
                decode_direct_or_field::<Vec<ProviderUsageSnapshot>>(&data, "snapshots")
                    .unwrap_or_default();
            push_note(
                inbound,
                BridgeNotification::UsageLimitsLoaded { config, snapshots },
            );
        }
        PendingRpcKind::GetModelPolicy | PendingRpcKind::SetModelPolicy => {
            if let Some(config) = decode_direct_or_field::<ModelPolicyConfig>(&data, "config") {
                push_note(inbound, BridgeNotification::ModelPolicyLoaded(config));
            }
        }
        PendingRpcKind::ListMemories => {
            if let Some(memories) = decode_direct_or_field::<Vec<MemoryEntry>>(&data, "memories")
                .or_else(|| decode_direct_or_field::<Vec<MemoryEntry>>(&data, "entries"))
            {
                push_note(inbound, BridgeNotification::MemoriesLoaded(memories));
            }
        }
        PendingRpcKind::PutMemory => {
            if let Some(entry) = decode_direct_or_field::<MemoryEntry>(&data, "entry")
                .or_else(|| decode_direct_or_field::<MemoryEntry>(&data, "memory"))
            {
                push_note(inbound, BridgeNotification::MemorySaved(entry));
            }
        }
        PendingRpcKind::DeleteMemory(id) => {
            let deleted_id = data
                .get("id")
                .and_then(|v| serde_json::from_value::<Uuid>(v.clone()).ok())
                .unwrap_or(id);
            push_note(inbound, BridgeNotification::MemoryDeleted(deleted_id));
        }
        PendingRpcKind::SetSessionPartyMode
        | PendingRpcKind::SetSessionModel
        | PendingRpcKind::RenameSession => {
            if let Some(session) = decode_direct_or_field::<SessionInfo>(&data, "session") {
                push_note(
                    inbound,
                    BridgeNotification::Event(DaemonEvent::SessionUpdated { session }),
                );
            }
        }
        PendingRpcKind::CreatePairingTicket => {
            if let Some(ticket) = decode_direct_or_field::<PairingTicket>(&data, "ticket") {
                push_note(inbound, BridgeNotification::PairingTicketCreated(ticket));
            }
        }
        PendingRpcKind::ListPairedDevices | PendingRpcKind::RevokePairedDevice(_) => {
            if let Some(devices) = decode_direct_or_field::<Vec<PairedDevice>>(&data, "devices") {
                push_note(inbound, BridgeNotification::PairedDevicesLoaded(devices));
            } else if let PendingRpcKind::RevokePairedDevice(device_id) = kind {
                push_note(inbound, BridgeNotification::PairedDeviceRevoked(device_id));
            }
        }
        PendingRpcKind::VoiceStatus | PendingRpcKind::StartVoiceCapture => {
            if let Some(status) = decode_direct_or_field::<VoiceCaptureStatus>(&data, "status") {
                push_note(inbound, BridgeNotification::VoiceStatusLoaded(status));
            }
        }
        PendingRpcKind::StopVoiceCapture(requested_session) => {
            if let Some(status) = data
                .get("status")
                .and_then(|v| serde_json::from_value::<VoiceCaptureStatus>(v.clone()).ok())
            {
                push_note(inbound, BridgeNotification::VoiceStatusLoaded(status));
            }
            let text_field = |key: &str| {
                data.get(key)
                    .and_then(|v| v.as_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            };
            let raw = text_field("raw_transcript").or_else(|| text_field("transcript"));
            let normalized = text_field("normalized_prompt").or_else(|| raw.clone());
            if let Some(normalized_prompt) = normalized {
                let session_id = data
                    .get("session_id")
                    .and_then(|v| serde_json::from_value::<SessionId>(v.clone()).ok())
                    .or(requested_session);
                push_note(
                    inbound,
                    BridgeNotification::Event(DaemonEvent::VoiceTranscriptReady {
                        raw_transcript: raw.unwrap_or_else(|| normalized_prompt.clone()),
                        normalized_prompt,
                        session_id,
                    }),
                );
            }
        }
        PendingRpcKind::Ping
        | PendingRpcKind::SendPrompt
        | PendingRpcKind::BroadcastPrompt
        | PendingRpcKind::ApproveAction
        | PendingRpcKind::RespondInteraction
        | PendingRpcKind::KillSession
        | PendingRpcKind::Shutdown
        | PendingRpcKind::Other => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tokio::net::UnixListener;
    use xqcode_proto::{
        AgentState, GitFileChange, QuotaPolicy, SessionRole, UsageTelemetry, new_id,
    };

    #[test]
    fn phase3_party_pairing_and_voice_responses_dispatch_notifications() {
        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let mut pending = HashMap::new();
        let sid = new_id();
        let did = new_id();
        let now = Utc::now();

        let ticket = PairingTicket {
            ticket_id: new_id(),
            token: "tok".into(),
            pairing_uri: "xqcode://pair?token=tok".into(),
            host_name: "studio".into(),
            endpoint: "http://127.0.0.1:7500".into(),
            expires_at: now,
            single_use: true,
            qr_ascii: String::new(),
            qr_matrix: vec![vec![true, false], vec![false, true]],
        };
        let device = PairedDevice {
            device_id: did,
            device_name: "Pixel".into(),
            platform: "android".into(),
            paired_at: now,
            last_seen_at: now,
            revoked: false,
        };

        let cases: Vec<(DaemonRequest, DaemonResponse)> = vec![
            (
                DaemonRequest::CreatePairingTicket {
                    ttl_secs: Some(300),
                    label: None,
                },
                DaemonResponse::Ok {
                    data: serde_json::json!({ "ticket": ticket }),
                },
            ),
            (
                DaemonRequest::ListPairedDevices,
                DaemonResponse::Ok {
                    data: serde_json::json!({ "devices": [device] }),
                },
            ),
            (
                DaemonRequest::RevokePairedDevice { device_id: did },
                DaemonResponse::Ok {
                    data: serde_json::json!({ "ok": true }),
                },
            ),
            (
                DaemonRequest::StartVoiceCapture,
                DaemonResponse::Error {
                    code: -32000,
                    message: "sox/rec recorder not found".into(),
                },
            ),
            (
                DaemonRequest::StopVoiceCapture {
                    session_id: Some(sid),
                    auto_send: false,
                },
                DaemonResponse::Ok {
                    data: serde_json::json!({
                        "raw_transcript": "astrid swarm it harder",
                        "normalized_prompt": "Astra'd swarm it harder",
                    }),
                },
            ),
        ];
        for (idx, (req, result)) in cases.into_iter().enumerate() {
            let id = idx as u64 + 1;
            pending.insert(id, PendingRpcKind::from_request(&req));
            handle_rpc_response(RpcResponseEnvelope { id, result }, &mut pending, &inbound);
        }

        let notes: Vec<BridgeNotification> = inbound.lock().drain(..).collect();
        assert_eq!(notes.len(), 5);
        assert!(
            matches!(&notes[0], BridgeNotification::PairingTicketCreated(t) if t.qr_matrix.len() == 2)
        );
        assert!(matches!(&notes[1], BridgeNotification::PairedDevicesLoaded(d) if d.len() == 1));
        assert!(matches!(notes[2], BridgeNotification::PairedDeviceRevoked(id) if id == did));
        assert!(
            matches!(&notes[3], BridgeNotification::VoiceCaptureFailed(m) if m.contains("sox"))
        );
        assert!(matches!(
            &notes[4],
            BridgeNotification::Event(DaemonEvent::VoiceTranscriptReady {
                normalized_prompt,
                session_id: Some(s),
                ..
            }) if normalized_prompt == "Astra'd swarm it harder" && *s == sid
        ));

        let bridge = DaemonBridge::disconnected_mock();
        bridge.set_session_party_mode(sid, true);
        assert!(matches!(
            bridge.take_recorded_requests().as_slice(),
            [DaemonRequest::SetSessionPartyMode { enabled: true, .. }]
        ));
    }

    #[test]
    fn resolve_xqcd_binary_returns_valid_name() {
        let bin = resolve_xqcd_binary();
        assert_eq!(bin.file_name().and_then(|s| s.to_str()), Some("xqcd"));
    }

    #[test]
    fn mock_bridge_records_requests_and_drains_notifications() {
        let bridge = DaemonBridge::disconnected_mock();
        assert!(!bridge.is_connected());

        let sid = new_id();
        bridge.send_pty_input(sid, b"ls -la\r");
        bridge.approve_action(sid, true, None);
        bridge.get_git_status(None, Some("/tmp/ws".into()));
        bridge.get_git_diff(None, Some("/tmp/ws".into()), Some("README.md".into()), true);

        let sent = bridge.take_recorded_requests();
        assert_eq!(sent.len(), 4);
        assert!(matches!(sent[0], DaemonRequest::PtyInput { .. }));
        assert!(matches!(
            sent[1],
            DaemonRequest::ApproveAction { approved: true, .. }
        ));
        assert!(matches!(
            sent[2],
            DaemonRequest::GetGitStatus {
                session_id: None,
                workspace_path: Some(_)
            }
        ));
        assert!(matches!(
            sent[3],
            DaemonRequest::GetGitDiff {
                staged: true,
                file_path: Some(_),
                ..
            }
        ));

        bridge.push_local_notification(BridgeNotification::ConnectionChanged(true));
        let drained = bridge.drain_notifications();
        assert_eq!(drained.len(), 1);
        assert!(matches!(
            drained[0],
            BridgeNotification::ConnectionChanged(true)
        ));
    }

    #[test]
    fn connects_to_unix_socket_and_parses_wire_messages_including_git() {
        let short = &new_id().to_string()[..8];
        let dir = PathBuf::from(format!("/tmp/xq-bt-{short}"));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("s.sock");

        let expected_session = SessionInfo {
            id: new_id(),
            label: "live-session".into(),
            workspace_path: "/tmp/ws".into(),
            host: "local".into(),
            mode: SessionMode::Gui,
            agent: AgentKind::Claude,
            model: None,
            state: AgentState::Idle,
            parent_id: None,
            children: vec![],
            die_with_parent: false,
            role: SessionRole::Standard,
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some("/tmp/ws".into()),
            resume_command: None,
            plan: Vec::new(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let session_clone = expected_session.clone();

        let expected_git_status = GitStatusSnapshot {
            is_git_repo: true,
            repo_root: Some("/tmp/ws".into()),
            branch: Some("main".into()),
            ahead: 1,
            behind: 0,
            total_additions: 12,
            total_deletions: 3,
            files: vec![GitFileChange {
                path: "src/lib.rs".into(),
                status: "M".into(),
                staged: false,
                additions: 12,
                deletions: 3,
            }],
        };
        let git_status_clone = expected_git_status.clone();

        let expected_diff = GitDiffResult {
            file_path: Some("src/lib.rs".into()),
            staged: false,
            diff: "@@ -1,2 +1,3 @@\n+pub fn ok() {}\n".into(),
            truncated: false,
        };
        let git_diff_clone = expected_diff.clone();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener_sock = sock_path.clone();

        let server = std::thread::spawn(move || {
            rt.block_on(async move {
                let listener = UnixListener::bind(&listener_sock).unwrap();
                let Ok(Ok((stream, _))) =
                    tokio::time::timeout(Duration::from_secs(4), listener.accept()).await
                else {
                    return;
                };
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();

                for _ in 0..14 {
                    let Some(line) = lines.next_line().await.unwrap() else {
                        break;
                    };
                    let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
                    let data = match env.request {
                        DaemonRequest::ListSessions => {
                            serde_json::json!({ "sessions": [session_clone] })
                        }
                        DaemonRequest::ListProjects => serde_json::json!({ "projects": [] }),
                        DaemonRequest::GetOneForAllConfig => {
                            serde_json::json!({ "config": OneForAllConfig::default() })
                        }
                        DaemonRequest::GetUsageLimits => serde_json::json!({
                            "config": ProviderUsageLimitsConfig::default(),
                            "snapshots": [],
                        }),
                        DaemonRequest::ListMemories { .. } => serde_json::json!({ "memories": [] }),
                        DaemonRequest::ListProviders => serde_json::json!([]),
                        DaemonRequest::ListRemotes => serde_json::json!([]),
                        DaemonRequest::ListSwarms => serde_json::json!([]),
                        DaemonRequest::ListArtifacts => serde_json::json!([]),
                        DaemonRequest::ListSkills { .. } => serde_json::json!([]),
                        DaemonRequest::GetGitStatus { .. } => {
                            serde_json::to_value(&git_status_clone).unwrap()
                        }
                        DaemonRequest::GetGitDiff { .. } => {
                            serde_json::to_value(&git_diff_clone).unwrap()
                        }
                        _ => serde_json::json!({"ok": true}),
                    };
                    let msg = WireMessage::Response(RpcResponseEnvelope {
                        id: env.id,
                        result: DaemonResponse::Ok { data },
                    });
                    let mut out = serde_json::to_string(&msg).unwrap();
                    out.push('\n');
                    w.write_all(out.as_bytes()).await.unwrap();
                }

                let ev = WireMessage::Event(DaemonEvent::PtyOutput {
                    session_id: session_clone.id,
                    data_b64: BASE64.encode(b"hello-pty"),
                });
                let mut ev_line = serde_json::to_string(&ev).unwrap();
                ev_line.push('\n');
                w.write_all(ev_line.as_bytes()).await.unwrap();
                w.flush().await.unwrap();
                tokio::time::sleep(Duration::from_millis(120)).await;
            });
        });

        let bridge = DaemonBridge::connect_to(sock_path.clone(), "/tmp/ws".into());
        // Queue a GetGitDiff immediately (even before socket connects) to verify buffering works.
        bridge.get_git_diff(
            None,
            Some("/tmp/ws".into()),
            Some("src/lib.rs".into()),
            false,
        );

        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_sessions = false;
        let mut saw_pty = false;
        let mut saw_git_status = false;
        let mut saw_git_diff = false;
        while std::time::Instant::now() < deadline
            && !(saw_sessions && saw_pty && saw_git_status && saw_git_diff)
        {
            for note in bridge.drain_notifications() {
                match note {
                    BridgeNotification::SessionsLoaded(list) => {
                        if list.iter().any(|s| s.id == expected_session.id) {
                            saw_sessions = true;
                        }
                    }
                    BridgeNotification::GitStatusLoaded {
                        workspace_path,
                        status,
                    } => {
                        if workspace_path == "/tmp/ws" && status == expected_git_status {
                            saw_git_status = true;
                        }
                    }
                    BridgeNotification::GitDiffLoaded(diff) => {
                        if diff == expected_diff {
                            saw_git_diff = true;
                        }
                    }
                    BridgeNotification::Event(DaemonEvent::PtyOutput { session_id, .. })
                        if session_id == expected_session.id =>
                    {
                        saw_pty = true;
                    }
                    _ => {}
                }
            }
            std::thread::sleep(Duration::from_millis(20));
        }

        drop(bridge);
        let _ = server.join();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(saw_sessions);
        assert!(saw_git_status);
        assert!(saw_git_diff);
        assert!(saw_pty);
    }

    #[test]
    fn capture_screen_records_request_and_decodes_base64_or_text() {
        let bridge = DaemonBridge::disconnected_mock();
        let sid = new_id();
        bridge.capture_screen(sid, Some(65_536));
        let sent = bridge.take_recorded_requests();
        assert_eq!(sent.len(), 1);
        assert!(matches!(
            sent[0],
            DaemonRequest::CaptureScreen {
                session_id,
                max_bytes: Some(65_536)
            } if session_id == sid
        ));

        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let mut pending = HashMap::new();
        pending.insert(1, PendingRpcKind::from_request(&sent[0]));
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 1,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({
                        "data_b64": BASE64.encode(b"\x1b[32mhello\x1b[0m"),
                    }),
                },
            },
            &mut pending,
            &inbound,
        );

        pending.insert(2, PendingRpcKind::CaptureScreen(sid));
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 2,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({
                        "text": "plain fallback screen",
                    }),
                },
            },
            &mut pending,
            &inbound,
        );

        let notes: Vec<_> = inbound.lock().drain(..).collect();
        assert_eq!(notes.len(), 2);
        assert!(matches!(
            &notes[0],
            BridgeNotification::ScreenCaptured { session_id, bytes }
                if *session_id == sid && bytes == b"\x1b[32mhello\x1b[0m"
        ));
        assert!(matches!(
            &notes[1],
            BridgeNotification::ScreenCaptured { session_id, bytes }
                if *session_id == sid && bytes == b"plain fallback screen"
        ));
    }

    #[test]
    fn offline_request_buffer_caps_at_limit() {
        let mut queue = VecDeque::new();
        for i in 0..(MAX_QUEUED_OFFLINE_REQUESTS + 10) {
            buffer_offline_request(
                &mut queue,
                DaemonRequest::ListSkills {
                    workspace_path: format!("/ws/{i}"),
                },
            );
        }
        assert_eq!(queue.len(), MAX_QUEUED_OFFLINE_REQUESTS);
        match queue.front() {
            Some(DaemonRequest::ListSkills { workspace_path }) => {
                assert_eq!(workspace_path, "/ws/10");
            }
            other => panic!("unexpected front item: {other:?}"),
        }
    }

    #[test]
    fn create_session_with_model_forwards_model_and_create_session_defaults_none() {
        let bridge = DaemonBridge::disconnected_mock();
        bridge.create_session(
            Some("s1".into()),
            "/tmp/ws".into(),
            SessionMode::Gui,
            AgentKind::Agy,
            Some(100),
            Some(30),
        );
        bridge.create_session_with_model(
            Some("s2".into()),
            "/tmp/ws".into(),
            SessionMode::Gui,
            AgentKind::Agy,
            Some("gemini-4-neon-high".into()),
            Some(120),
            Some(40),
        );

        let sent = bridge.take_recorded_requests();
        assert_eq!(sent.len(), 2);
        assert!(matches!(
            &sent[0],
            DaemonRequest::CreateSession {
                label: Some(lbl),
                agent: AgentKind::Agy,
                model: None,
                cols: Some(100),
                rows: Some(30),
                ..
            } if lbl == "s1"
        ));
        assert!(matches!(
            &sent[1],
            DaemonRequest::CreateSession {
                label: Some(lbl),
                agent: AgentKind::Agy,
                model: Some(m),
                cols: Some(120),
                rows: Some(40),
                ..
            } if lbl == "s2" && m == "gemini-4-neon-high"
        ));
    }

    #[test]
    fn assistant_projects_one_for_all_and_memory_rpcs_record_and_decode() {
        let bridge = DaemonBridge::disconnected_mock();
        let sid = new_id();
        let mem_id = new_id();

        bridge.list_projects();
        bridge.add_project("/tmp/p1".into(), Some("p1".into()));
        bridge.remove_project("/tmp/p1".into());
        bridge.get_or_create_assistant(Some("/tmp/p1".into()), Some(AgentKind::Agy), None);
        bridge.broadcast_prompt("status check".into(), Some("/tmp/p1".into()), Some(sid));
        bridge.set_session_knowledge_mode(sid, KnowledgeMode::Own);
        bridge.get_one_for_all_config();
        bridge.set_one_for_all_config(OneForAllConfig::default());
        bridge.list_memories(None, None, Some(25));
        bridge.put_memory(
            "k1".into(),
            "v1".into(),
            vec!["tag".into()],
            Some("/tmp/p1".into()),
            Some(sid),
            Some(AgentKind::Claude),
        );
        bridge.delete_memory(mem_id);

        let sent = bridge.take_recorded_requests();
        assert_eq!(sent.len(), 11);

        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let mut pending = HashMap::new();

        // Decode ProjectsLoaded
        pending.insert(1, PendingRpcKind::ListProjects);
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 1,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({
                        "projects": [ProjectRecord {
                            path: "/tmp/p1".into(),
                            name: "p1".into(),
                            created_at: Utc::now(),
                            updated_at: Utc::now(),
                            goal: None,
                            verification_status: xqcode_proto::VerificationStatus::Unverified,
                            verification_checks: Vec::new(),
                            last_verified_at: None,
                        }]
                    }),
                },
            },
            &mut pending,
            &inbound,
        );

        // Decode GetOneForAllConfig
        pending.insert(2, PendingRpcKind::GetOneForAllConfig);
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 2,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "config": OneForAllConfig::default() }),
                },
            },
            &mut pending,
            &inbound,
        );

        // Decode PutMemory + DeleteMemory
        let entry = MemoryEntry {
            id: mem_id,
            key: "k1".into(),
            content: "v1".into(),
            tags: vec!["tag".into()],
            workspace_path: Some("/tmp/p1".into()),
            source_session_id: Some(sid),
            source_agent: Some(AgentKind::Claude),
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        pending.insert(3, PendingRpcKind::PutMemory);
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 3,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "entry": entry }),
                },
            },
            &mut pending,
            &inbound,
        );

        pending.insert(4, PendingRpcKind::DeleteMemory(mem_id));
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 4,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "deleted": true }),
                },
            },
            &mut pending,
            &inbound,
        );

        let notes: Vec<_> = inbound.lock().drain(..).collect();
        assert_eq!(notes.len(), 4);
        assert!(matches!(&notes[0], BridgeNotification::ProjectsLoaded(p) if p.len() == 1));
        assert!(matches!(&notes[1], BridgeNotification::OneForAllLoaded(c) if c.enabled));
        assert!(matches!(&notes[2], BridgeNotification::MemorySaved(e) if e.id == mem_id));
        assert!(matches!(&notes[3], BridgeNotification::MemoryDeleted(id) if *id == mem_id));
    }

    #[test]
    fn set_session_model_and_rename_session_record_and_decode_updates() {
        let bridge = DaemonBridge::disconnected_mock();
        let sid = new_id();
        bridge.set_session_model(
            sid,
            Some(AgentKind::Agy),
            Some("gemini-4-neon::max".to_string()),
        );
        bridge.rename_session(sid, "Refactor Auth".to_string());

        let reqs = bridge.take_recorded_requests();
        assert_eq!(reqs.len(), 2);
        assert!(matches!(
            &reqs[0],
            DaemonRequest::SetSessionModel {
                session_id,
                agent: Some(AgentKind::Agy),
                model: Some(m),
            } if *session_id == sid && m == "gemini-4-neon::max"
        ));
        assert!(matches!(
            &reqs[1],
            DaemonRequest::RenameSession { session_id, label }
                if *session_id == sid && label == "Refactor Auth"
        ));

        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let mut pending = HashMap::new();
        let now = Utc::now();
        let updated_sess = SessionInfo {
            id: sid,
            label: "Refactor Auth".into(),
            workspace_path: "/tmp/xqc".into(),
            cwd: None,
            host: "local".into(),
            mode: SessionMode::Gui,
            agent: AgentKind::Agy,
            model: Some("gemini-4-neon::max".into()),
            state: AgentState::Idle,
            role: SessionRole::Standard,
            parent_id: None,
            children: Vec::new(),
            task_summary: None,
            meeting_orchestrator_id: None,
            die_with_parent: false,
            worktree_branch: None,
            resume_command: None,
            plan: Vec::new(),
            quota_policy: QuotaPolicy::default(),
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            telemetry: UsageTelemetry::default(),
            created_at: now,
            updated_at: now,
        };

        pending.insert(1, PendingRpcKind::SetSessionModel);
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 1,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "session": updated_sess }),
                },
            },
            &mut pending,
            &inbound,
        );
        pending.insert(2, PendingRpcKind::RenameSession);
        handle_rpc_response(
            RpcResponseEnvelope {
                id: 2,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "session": updated_sess }),
                },
            },
            &mut pending,
            &inbound,
        );

        let notes: Vec<_> = inbound.lock().drain(..).collect();
        assert_eq!(notes.len(), 2);
        assert!(matches!(
            &notes[0],
            BridgeNotification::Event(DaemonEvent::SessionUpdated { session })
                if session.id == sid && session.model.as_deref() == Some("gemini-4-neon::max")
        ));
        assert!(matches!(
            &notes[1],
            BridgeNotification::Event(DaemonEvent::SessionUpdated { session })
                if session.id == sid && session.label == "Refactor Auth"
        ));
    }

    #[test]
    fn send_prompt_with_attachments_cleans_staged_files_only_on_ok() {
        let dir = std::env::temp_dir().join(format!("xqcode-bridge-att-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let temp_ok = dir.join("staged-ok.png");
        let temp_err = dir.join("staged-err.png");
        std::fs::write(&temp_ok, b"ok").unwrap();
        std::fs::write(&temp_err, b"err").unwrap();

        let bridge = DaemonBridge::disconnected_mock();
        let sid = new_id();
        let att = AttachmentInput::LocalPath {
            path: temp_ok.to_string_lossy().into_owned(),
            name: Some("staged-ok.png".into()),
            mime_type: Some("image/png".into()),
        };
        bridge.send_prompt_with_attachments(
            sid,
            "".into(),
            vec![att.clone()],
            vec![temp_ok.clone()],
        );
        let reqs = bridge.take_recorded_requests();
        assert_eq!(reqs.len(), 1);
        assert!(matches!(
            &reqs[0],
            DaemonRequest::SendPrompt {
                session_id,
                prompt,
                attachments,
            } if *session_id == sid && prompt.is_empty() && attachments == std::slice::from_ref(&att)
        ));

        let inbound = Arc::new(Mutex::new(VecDeque::new()));
        let mut pending = HashMap::new();
        let mut pending_cleanup = HashMap::new();

        pending.insert(1, PendingRpcKind::SendPrompt);
        pending_cleanup.insert(1, vec![temp_err.clone()]);
        handle_rpc_response_with_cleanup(
            RpcResponseEnvelope {
                id: 1,
                result: DaemonResponse::Error {
                    code: -32000,
                    message: "daemon error".into(),
                },
            },
            &mut pending,
            &mut pending_cleanup,
            &inbound,
        );
        assert!(
            temp_err.exists(),
            "staged file must survive Error for retry"
        );

        pending.insert(2, PendingRpcKind::SendPrompt);
        pending_cleanup.insert(2, vec![temp_ok.clone()]);
        handle_rpc_response_with_cleanup(
            RpcResponseEnvelope {
                id: 2,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({ "ok": true }),
                },
            },
            &mut pending,
            &mut pending_cleanup,
            &inbound,
        );
        assert!(!temp_ok.exists(), "staged file must be deleted on Ok");

        let _ = std::fs::remove_dir_all(&dir);
    }
}
