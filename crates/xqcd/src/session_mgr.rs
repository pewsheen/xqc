use anyhow::Context;
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use tokio::sync::{Notify, broadcast, mpsc};
use tokio::task::AbortHandle;
use xqcode_adapters::discovery::{evaluate_usage_limit, find_binary_in_path, probe_provider_usage};
use xqcode_adapters::{
    AdapterRegistry, AdapterRunRequest, AgentEvent, InteractionBroker, build_handoff_packet,
};
use xqcode_core::{
    ATTACHMENTS_PROMPT_MARKER, ArtifactServer, AudioRecorder, CustomizationHub, GovernorConfig,
    GovernorDecision, Ledger, NormalizedPrompt, PairingTicketStore, QuotaConfig, RetryDecision,
    SkillEntry, SwarmGovernor, SystemAudioRecorder, VoicePipeline, WorktreeHandle, WorktreeManager,
    default_attachments_dir, delete_session_attachments, evaluate_failure,
    format_attachment_prompt_block, get_git_diff, ingest_inline_base64, ingest_local_path,
    inspect_git_status, is_usage_limit_error, normalize_prompt, parse_retry_after_seconds,
    prune_orphan_attachments, remove_attachment_files_best_effort, validate_attachment_count,
    validate_total_attachment_bytes,
};
use xqcode_plugins::{OverlayPipeline, discover_antigravity_hooks, discover_plugins};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactRef, AttachmentInput, BlockedKind, ChatAttachment, ChatMessage,
    ChatRole, DaemonEvent, DaemonRequest, DaemonResponse, DaemonStatusInfo, GitDiffResult,
    GitStatusSnapshot, InteractionReply, KnowledgeMode, MemoryEntry, ModelPolicyConfig,
    OverlayContext, OverlayHookPoint, OverlayVerdict, PendingInteraction, ProjectRecord,
    ProviderUsageLimitsConfig, ProviderUsageSnapshot, ProviderUsageWindow, RemoteHostConfig,
    SessionId, SessionInfo, SessionMode, SessionRole, SwarmPattern, SwarmRun, UsageTelemetry,
    VerificationCheck, VerificationStatus, WorkerSpec, WorkerState, new_id,
};

use crate::mobile_http::MobileHttpServer;
use crate::pty_mux::PtyManager;
use crate::remote::{self, LocalAdvertHost};

/// Maximum decoded byte length accepted per `DaemonRequest::PtyInput` RPC (64 KiB).
pub const MAX_PTY_INPUT_BYTES: usize = 64 * 1024;
/// Maximum number of workers allowed in a single `DaemonRequest::StartSwarm` call.
pub const MAX_SWARM_WORKERS: usize = 32;
/// Maximum time allowed for skill discovery during prompt context injection.
const SKILLS_DISCOVERY_PROMPT_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum time allowed for explicit `ListSkills` / `SyncHub` RPC filesystem operations.
const HUB_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allowed for `GetGitStatus` / `GetGitDiff` RPCs.
const GIT_RPC_TIMEOUT: Duration = Duration::from_secs(10);
/// Maximum time allowed for PATH binary / provider / remote discovery probes.
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(3);
/// Maximum time allowed for startup overlay/plugin discovery.
const OVERLAY_LOAD_TIMEOUT: Duration = Duration::from_secs(5);
/// Canonical label for the singleton App Assistant session.
pub const SHEPHERD_ASSISTANT_LABEL: &str = "Shepherd · App Assistant";
/// Maximum number of characters allowed in a renamed session label.
const MAX_SESSION_LABEL_CHARS: usize = 120;
/// Marker heading of the Party Mode creative directive injected into GUI agent prompts.
pub const PARTY_MODE_MARKER: &str = "[PARTY MODE · WILD & CREATIVE DIRECTIVE]";
/// Audio file extensions accepted by `DaemonRequest::TranscribeVoiceFile`.
const VOICE_FILE_EXTENSIONS: &[&str] = &[
    "wav", "mp3", "m4a", "ogg", "oga", "opus", "flac", "webm", "aac", "caf",
];

/// Swappable microphone recorder + STT pipeline (real system backends in production, mocks in tests).
#[derive(Clone)]
struct VoiceBackends {
    recorder: Arc<dyn AudioRecorder>,
    pipeline: Arc<VoicePipeline>,
}

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub db_path: PathBuf,
    pub workspace_path: PathBuf,
    pub quota_config: QuotaConfig,
    pub governor_config: GovernorConfig,
    pub host_name: String,
    /// When `false` (default), workspace-local `.agents/hooks.json` and `.xqcode/plugins/`
    /// are not executed unless the workspace is explicitly trusted via `XQCODE_TRUST_WORKSPACE=1`
    /// or listed in `~/.xqcode/trusted_workspaces.json`.
    pub trust_workspace_plugins: bool,
}

impl Default for DaemonConfig {
    fn default() -> Self {
        Self {
            socket_path: crate::default_socket_path(),
            db_path: Ledger::default_path(),
            workspace_path: std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")),
            quota_config: QuotaConfig::default(),
            governor_config: GovernorConfig::default(),
            host_name: resolve_host_name(),
            trust_workspace_plugins: false,
        }
    }
}

#[derive(Debug, Clone)]
struct PendingRetryState {
    prompt: String,
    attachments: Vec<ChatAttachment>,
    attempt: u32,
}

struct AttachmentRollbackGuard {
    attachments: Vec<ChatAttachment>,
    active: bool,
}

impl AttachmentRollbackGuard {
    fn new(attachments: Vec<ChatAttachment>) -> Self {
        let active = !attachments.is_empty();
        Self {
            attachments,
            active,
        }
    }

    fn into_attachments(mut self) -> Vec<ChatAttachment> {
        self.active = false;
        std::mem::take(&mut self.attachments)
    }
}

impl Drop for AttachmentRollbackGuard {
    fn drop(&mut self) {
        if self.active {
            remove_attachment_files_best_effort(&self.attachments);
        }
    }
}

fn resolve_attachments_dir(config: &DaemonConfig) -> PathBuf {
    if config.db_path == Ledger::default_path() {
        default_attachments_dir()
    } else if config.db_path == Path::new(":memory:") {
        config
            .socket_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(xqcode_core::ATTACHMENTS_SUBDIR))
            .unwrap_or_else(|| {
                std::env::temp_dir().join(format!("xqcode-attachments-{}", new_id()))
            })
    } else {
        config
            .db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(|p| p.join(xqcode_core::ATTACHMENTS_SUBDIR))
            .unwrap_or_else(default_attachments_dir)
    }
}

fn append_attachments_block(base: String, attachments: &[ChatAttachment]) -> String {
    if attachments.is_empty() {
        return base;
    }
    let block = format_attachment_prompt_block(attachments);
    if block.is_empty() {
        base
    } else if base.is_empty() {
        block
    } else {
        format!("{base}\n\n{block}")
    }
}

struct AbortOnDrop(Option<AbortHandle>);

impl AbortOnDrop {
    fn new(handle: AbortHandle) -> Self {
        Self(Some(handle))
    }

    fn disarm(&mut self) {
        self.0 = None;
    }
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        if let Some(handle) = self.0.take() {
            handle.abort();
        }
    }
}

type PendingInteractionMap = HashMap<SessionId, (PendingInteraction, Arc<InteractionBroker>)>;

pub struct DaemonState {
    config: DaemonConfig,
    attachments_dir: PathBuf,
    started_at: Instant,
    ledger: Arc<Ledger>,
    adapters: Arc<AdapterRegistry>,
    overlays: Arc<OverlayPipeline>,
    pty: Arc<PtyManager>,
    artifact_server: Arc<ArtifactServer>,
    governor: SwarmGovernor,
    quota_config: QuotaConfig,
    events_tx: broadcast::Sender<DaemonEvent>,
    pending_retries: Arc<Mutex<HashMap<SessionId, PendingRetryState>>>,
    retry_attempts: Arc<Mutex<HashMap<SessionId, u32>>>,
    last_prompts: Arc<Mutex<HashMap<SessionId, String>>>,
    last_attachments: Arc<Mutex<HashMap<SessionId, Vec<ChatAttachment>>>>,
    #[cfg(test)]
    last_adapter_requests: Arc<Mutex<Vec<AdapterRunRequest>>>,
    resume_tokens: Arc<Mutex<HashMap<SessionId, String>>>,
    active_turns: Arc<Mutex<HashMap<SessionId, (uuid::Uuid, AbortHandle)>>>,
    pending_interactions: Arc<Mutex<PendingInteractionMap>>,
    closed_sessions: Arc<Mutex<HashSet<SessionId>>>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    pairing: PairingTicketStore,
    voice: parking_lot::RwLock<VoiceBackends>,
    mobile_http: MobileHttpServer,
    advert_host: tokio::sync::OnceCell<LocalAdvertHost>,
    /// When `false`, pairing tickets never probe Tailscale and always advertise loopback.
    tailscale_probe_enabled: AtomicBool,
    /// In-memory observed provider quota windows (populated by live rate-limit hits or tests).
    observed_provider_usage: Arc<Mutex<HashMap<AgentKind, Vec<ProviderUsageWindow>>>>,
}

impl Drop for DaemonState {
    fn drop(&mut self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        for (_, (_, handle)) in self.active_turns.lock().drain() {
            handle.abort();
        }
        self.pty.kill_all();
        self.artifact_server.shutdown();
        self.mobile_http.shutdown();
    }
}

impl DaemonState {
    pub async fn start(config: DaemonConfig) -> anyhow::Result<Arc<Self>> {
        let ledger = if config.db_path == Path::new(":memory:") {
            Arc::new(Ledger::open_in_memory().context("failed opening in-memory SQLite ledger")?)
        } else {
            Arc::new(Ledger::open(&config.db_path).with_context(|| {
                format!("failed opening ledger at {}", config.db_path.display())
            })?)
        };

        let attachments_dir = resolve_attachments_dir(&config);

        // Clean up any legacy closed sessions or orphaned dead terminal sessions from a prior
        // daemon run, and reset any GUI sessions left in `AgentState::Working` from a crash so
        // stale spinners never persist forever.
        let mut valid_session_ids = HashSet::new();
        let mut listed_sessions_ok = false;
        if let Ok(sessions) = ledger.list_sessions() {
            listed_sessions_ok = true;
            let now = Utc::now();
            for mut session in sessions {
                let is_legacy_closed = matches!(
                    &session.state,
                    AgentState::Done { summary: Some(s) } if s == "Session closed"
                );
                if is_legacy_closed || session.mode == SessionMode::Terminal {
                    if let Err(err) = ledger.delete_session(session.id) {
                        tracing::warn!(
                            session_id = %session.id,
                            "failed pruning closed/dead session on startup: {err}"
                        );
                    }
                    continue;
                }
                let mut needs_upsert = false;
                if session.role == SessionRole::Assistant {
                    if session.label != SHEPHERD_ASSISTANT_LABEL {
                        session.label = SHEPHERD_ASSISTANT_LABEL.to_string();
                        needs_upsert = true;
                    }
                    migrate_legacy_assistant_intro(&ledger, session.id);
                }
                if matches!(session.state, AgentState::Working { .. }) {
                    session.state = AgentState::Idle;
                    needs_upsert = true;
                }
                if needs_upsert {
                    session.updated_at = now;
                    if let Err(err) = ledger.upsert_session(&session) {
                        tracing::warn!(
                            session_id = %session.id,
                            "failed migrating/resetting session on startup: {err}"
                        );
                    }
                }
                valid_session_ids.insert(session.id);
            }
        }
        if listed_sessions_ok {
            let prune_dir = attachments_dir.clone();
            match tokio::task::spawn_blocking(move || {
                prune_orphan_attachments(&prune_dir, &valid_session_ids)
            })
            .await
            {
                Ok(Ok(pruned)) if pruned > 0 => {
                    tracing::info!(pruned, "pruned orphan attachment directories on startup");
                }
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    tracing::warn!(
                        dir = %attachments_dir.display(),
                        "failed pruning orphan attachments on startup: {err}"
                    );
                }
                Err(err) => {
                    tracing::warn!("orphan attachment pruning task failed: {err}");
                }
            }
        }

        let adapters = Arc::new(AdapterRegistry::new());
        let ws_for_overlays = config.workspace_path.clone();
        let trust_ws_plugins = config.trust_workspace_plugins;
        let overlays = Arc::new(
            match tokio::time::timeout(
                OVERLAY_LOAD_TIMEOUT,
                tokio::task::spawn_blocking(move || {
                    load_overlay_pipeline(&ws_for_overlays, trust_ws_plugins)
                }),
            )
            .await
            {
                Ok(Ok(pipeline)) => pipeline,
                Ok(Err(err)) => {
                    tracing::warn!("overlay discovery blocking task failed: {err}");
                    OverlayPipeline::new()
                }
                Err(_) => {
                    tracing::warn!(
                        workspace = %config.workspace_path.display(),
                        timeout_secs = OVERLAY_LOAD_TIMEOUT.as_secs(),
                        "overlay discovery timed out on startup; continuing with empty overlay pipeline"
                    );
                    OverlayPipeline::new()
                }
            },
        );
        let (events_tx, _) = broadcast::channel(4096);
        let closed_sessions = Arc::new(Mutex::new(HashSet::new()));
        let pty = Arc::new(PtyManager::with_closed_sessions(
            ledger.clone(),
            events_tx.clone(),
            closed_sessions.clone(),
        ));
        let artifact_server = Arc::new(
            ArtifactServer::start()
                .await
                .context("failed starting artifact preview server")?,
        );
        let (mobile_http, mobile_listener) = MobileHttpServer::bind_loopback()
            .await
            .context("failed starting mobile/fleet HTTP API server")?;
        let governor = SwarmGovernor::new(config.governor_config.clone());
        let quota_config = config.quota_config.clone();

        let state = Arc::new(Self {
            config,
            attachments_dir,
            started_at: Instant::now(),
            ledger,
            adapters,
            overlays,
            pty,
            artifact_server,
            governor,
            quota_config,
            events_tx,
            pending_retries: Arc::new(Mutex::new(HashMap::new())),
            retry_attempts: Arc::new(Mutex::new(HashMap::new())),
            last_prompts: Arc::new(Mutex::new(HashMap::new())),
            last_attachments: Arc::new(Mutex::new(HashMap::new())),
            #[cfg(test)]
            last_adapter_requests: Arc::new(Mutex::new(Vec::new())),
            resume_tokens: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            pending_interactions: Arc::new(Mutex::new(HashMap::new())),
            closed_sessions,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
            pairing: PairingTicketStore::new(),
            voice: parking_lot::RwLock::new(VoiceBackends {
                recorder: Arc::new(SystemAudioRecorder::new()),
                pipeline: Arc::new(VoicePipeline::with_default_whisper()),
            }),
            mobile_http,
            advert_host: tokio::sync::OnceCell::new(),
            tailscale_probe_enabled: AtomicBool::new(!cfg!(test)),
            observed_provider_usage: Arc::new(Mutex::new(HashMap::new())),
        });

        state
            .mobile_http
            .serve(mobile_listener, Arc::downgrade(&state));
        tracing::info!(
            url = %state.mobile_http.loopback_base_url(),
            "xqcd mobile/fleet HTTP API listening"
        );

        spawn_quota_retry_loop(&state);

        Ok(state)
    }

    pub async fn new(config: DaemonConfig) -> anyhow::Result<Arc<Self>> {
        Self::start(config).await
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
    }

    pub fn attachments_dir(&self) -> &Path {
        &self.attachments_dir
    }

    pub fn ledger(&self) -> &Arc<Ledger> {
        &self.ledger
    }

    pub fn pty(&self) -> &Arc<PtyManager> {
        &self.pty
    }

    pub fn artifact_server(&self) -> &Arc<ArtifactServer> {
        &self.artifact_server
    }

    pub fn overlays(&self) -> &Arc<OverlayPipeline> {
        &self.overlays
    }

    /// Loopback base URL of the authenticated mobile/fleet HTTP API (`http://127.0.0.1:<port>`).
    pub fn mobile_api_base_url(&self) -> String {
        self.mobile_http.loopback_base_url()
    }

    /// Enables/disables Tailscale self-discovery when advertising pairing endpoints.
    pub fn set_tailscale_probe_enabled(&self, enabled: bool) {
        self.tailscale_probe_enabled
            .store(enabled, Ordering::SeqCst);
    }

    /// Replace the microphone recorder and STT pipeline (used by tests and embedders).
    pub fn set_voice_backends(&self, recorder: Arc<dyn AudioRecorder>, pipeline: VoicePipeline) {
        *self.voice.write() = VoiceBackends {
            recorder,
            pipeline: Arc::new(pipeline),
        };
    }

    pub fn subscribe(&self) -> broadcast::Receiver<DaemonEvent> {
        self.events_tx.subscribe()
    }

    pub fn is_shutdown(&self) -> bool {
        self.shutdown_flag.load(Ordering::SeqCst)
    }

    pub fn shutdown_notify(&self) -> Arc<Notify> {
        self.shutdown_notify.clone()
    }

    pub async fn wait_shutdown(&self) {
        let notified = self.shutdown_notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        if self.is_shutdown() {
            return;
        }
        notified.await;
    }

    fn stop_runtime_resources(&self) {
        let brokers: Vec<Arc<InteractionBroker>> = self
            .pending_interactions
            .lock()
            .drain()
            .map(|(_, (_, b))| b)
            .collect();
        for b in brokers {
            b.cancel_all();
        }
        let handles: Vec<AbortHandle> = self
            .active_turns
            .lock()
            .drain()
            .map(|(_, (_, h))| h)
            .collect();
        for handle in handles {
            handle.abort();
        }
        self.pty.kill_all();
        self.artifact_server.shutdown();
        self.mobile_http.shutdown();
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        self.stop_runtime_resources();
    }

    pub async fn handle_request(self: &Arc<Self>, request: DaemonRequest) -> DaemonResponse {
        self.handle_request_with_origin(request, false).await
    }

    pub async fn handle_request_with_origin(
        self: &Arc<Self>,
        request: DaemonRequest,
        is_remote: bool,
    ) -> DaemonResponse {
        match self.dispatch_request(request, is_remote).await {
            Ok(data) => DaemonResponse::Ok { data },
            Err(err) => DaemonResponse::Error {
                code: err.code,
                message: err.message,
            },
        }
    }

    async fn dispatch_request(
        self: &Arc<Self>,
        request: DaemonRequest,
        is_remote: bool,
    ) -> Result<serde_json::Value, RpcError> {
        match request {
            DaemonRequest::Ping => Ok(serde_json::json!({ "pong": true })),

            DaemonRequest::DaemonStatus => {
                let sessions = self.ledger.list_sessions()?;
                let swarms = self.ledger.list_swarms()?;
                let closed = self.closed_sessions.lock().clone();
                let active_sessions = sessions.iter().filter(|s| !closed.contains(&s.id)).count();
                let active_swarms = swarms
                    .iter()
                    .filter(|sw| {
                        sw.workers
                            .iter()
                            .any(|w| matches!(w.state, WorkerState::Queued | WorkerState::Running))
                    })
                    .count();
                let adapters_for_probe = self.adapters.clone();
                let providers = match tokio::time::timeout(
                    DISCOVERY_TIMEOUT,
                    tokio::task::spawn_blocking(move || adapters_for_probe.discover_providers()),
                )
                .await
                {
                    Ok(Ok(list)) => list,
                    Ok(Err(err)) => {
                        tracing::warn!("provider discovery task failed: {err}");
                        Vec::new()
                    }
                    Err(_) => {
                        tracing::warn!("provider discovery timed out during DaemonStatus");
                        Vec::new()
                    }
                };
                let remotes = self.merged_remotes().await?;
                let info = DaemonStatusInfo {
                    version: env!("CARGO_PKG_VERSION").to_string(),
                    protocol_version: xqcode_proto::DAEMON_PROTOCOL_VERSION,
                    pid: std::process::id(),
                    socket_path: self.config.socket_path.display().to_string(),
                    artifact_server_url: Some(self.artifact_server.base_url().to_string()),
                    active_sessions,
                    active_swarms,
                    uptime_secs: self.started_at.elapsed().as_secs(),
                    providers,
                    remotes,
                };
                Ok(serde_json::to_value(info)?)
            }

            DaemonRequest::ListProviders => {
                let providers = xqcode_adapters::discover_providers_live().await;
                Ok(serde_json::to_value(providers)?)
            }

            DaemonRequest::CreateSession {
                label,
                workspace_path,
                mode,
                agent,
                model,
                command,
                parent_id,
                die_with_parent,
                quota_policy,
                cols,
                rows,
            } => {
                self.create_session(
                    label,
                    workspace_path,
                    mode,
                    agent,
                    model,
                    command,
                    parent_id,
                    die_with_parent,
                    quota_policy,
                    cols,
                    rows,
                )
                .await
            }

            DaemonRequest::ListSessions => {
                let closed = self.closed_sessions.lock().clone();
                let sessions: Vec<SessionInfo> = self
                    .ledger
                    .list_sessions()?
                    .into_iter()
                    .filter(|s| !closed.contains(&s.id))
                    .collect();
                Ok(serde_json::to_value(sessions)?)
            }

            DaemonRequest::GetSession { session_id } => {
                let session = self.ledger.get_session(session_id)?.ok_or_else(|| {
                    RpcError::not_found(format!("session {session_id} not found"))
                })?;
                Ok(serde_json::to_value(session)?)
            }

            DaemonRequest::GetMessages { session_id } => {
                if self.ledger.get_session(session_id)?.is_none() {
                    return Err(RpcError::not_found(format!(
                        "session {session_id} not found"
                    )));
                }
                let messages = self.ledger.list_messages(session_id)?;
                Ok(serde_json::to_value(messages)?)
            }

            DaemonRequest::SendPrompt {
                session_id,
                prompt,
                attachments,
            } => {
                self.send_prompt(session_id, prompt, attachments, is_remote)
                    .await
            }

            DaemonRequest::PtyInput {
                session_id,
                data_b64,
            } => {
                if self.ledger.get_session(session_id)?.is_none() {
                    return Err(RpcError::not_found(format!(
                        "session {session_id} not found"
                    )));
                }
                let trimmed_b64 = data_b64.trim();
                let max_encoded_len = ((MAX_PTY_INPUT_BYTES / 3) + 2) * 4;
                if trimmed_b64.len() > max_encoded_len {
                    return Err(RpcError::invalid(format!(
                        "PTY input payload exceeds maximum size of {MAX_PTY_INPUT_BYTES} bytes"
                    )));
                }
                let bytes = STANDARD
                    .decode(trimmed_b64)
                    .map_err(|err| RpcError::invalid(format!("invalid base64 data: {err}")))?;
                if bytes.len() > MAX_PTY_INPUT_BYTES {
                    return Err(RpcError::invalid(format!(
                        "PTY input payload exceeds maximum size of {MAX_PTY_INPUT_BYTES} bytes"
                    )));
                }
                self.pty
                    .write_input(session_id, &bytes)
                    .map_err(|err| RpcError::internal(err.to_string()))?;
                Ok(serde_json::json!({
                    "session_id": session_id,
                    "bytes_written": bytes.len(),
                }))
            }

            DaemonRequest::PtyResize {
                session_id,
                cols,
                rows,
            } => {
                if self.ledger.get_session(session_id)?.is_none() {
                    return Err(RpcError::not_found(format!(
                        "session {session_id} not found"
                    )));
                }
                self.pty
                    .resize(session_id, cols, rows)
                    .map_err(|err| RpcError::internal(err.to_string()))?;
                Ok(serde_json::json!({
                    "session_id": session_id,
                    "cols": cols,
                    "rows": rows,
                }))
            }

            DaemonRequest::CaptureScreen {
                session_id,
                max_bytes,
            } => {
                if self.ledger.get_session(session_id)?.is_none() {
                    return Err(RpcError::not_found(format!(
                        "session {session_id} not found"
                    )));
                }
                let bytes = self.pty.capture(session_id, max_bytes);
                let data_b64 = STANDARD.encode(&bytes);
                let text = String::from_utf8_lossy(&bytes).into_owned();
                Ok(serde_json::json!({
                    "session_id": session_id,
                    "data_b64": data_b64,
                    "text": text,
                    "bytes": bytes.len(),
                }))
            }

            DaemonRequest::ApproveAction {
                session_id,
                approved,
                note,
            } => self.approve_action(session_id, approved, note).await,

            DaemonRequest::RespondInteraction {
                session_id,
                request_id,
                option_id,
                approved,
                text,
            } => {
                self.respond_interaction(session_id, request_id, option_id, approved, text)
                    .await
            }

            DaemonRequest::KillSession { session_id } => self.kill_session(session_id).await,

            DaemonRequest::HandoffSession {
                session_id,
                target_agent,
                target_model,
                reason,
            } => {
                self.handoff_session(session_id, target_agent, target_model, reason)
                    .await
            }

            DaemonRequest::StartSwarm {
                mission,
                workspace_path,
                pattern,
                agents,
            } => {
                self.start_swarm(mission, workspace_path, pattern, agents)
                    .await
            }

            DaemonRequest::ListSwarms => {
                let swarms = self.ledger.list_swarms()?;
                Ok(serde_json::to_value(swarms)?)
            }

            DaemonRequest::OvercookedRollback { swarm_id } => {
                self.overcooked_rollback(swarm_id).await
            }

            DaemonRequest::ListSkills { workspace_path } => {
                let ws = self.resolve_workspace(&workspace_path);
                let skills = discover_skills_with_timeout(ws, HUB_RPC_TIMEOUT).await;
                Ok(serde_json::to_value(skills)?)
            }

            DaemonRequest::SyncHub { workspace_path } => {
                let ws = self.resolve_workspace(&workspace_path);
                let ws_for_log = ws.clone();
                let report = match tokio::time::timeout(
                    HUB_RPC_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        CustomizationHub::new().sync_workspace_hub(&ws)
                    }),
                )
                .await
                {
                    Ok(Ok(res)) => res?,
                    Ok(Err(err)) => {
                        return Err(RpcError::internal(format!(
                            "sync_workspace_hub blocking task failed: {err}"
                        )));
                    }
                    Err(_) => {
                        tracing::warn!(
                            workspace = %ws_for_log.display(),
                            timeout_secs = HUB_RPC_TIMEOUT.as_secs(),
                            "sync_workspace_hub timed out"
                        );
                        return Err(RpcError::internal(format!(
                            "sync_workspace_hub timed out after {}s",
                            HUB_RPC_TIMEOUT.as_secs()
                        )));
                    }
                };
                Ok(serde_json::to_value(report)?)
            }

            DaemonRequest::ListArtifacts => {
                let artifacts = self.ledger.list_artifacts()?;
                Ok(serde_json::to_value(artifacts)?)
            }

            DaemonRequest::RegisterArtifact {
                session_id,
                title,
                kind,
                path,
            } => {
                let meta = tokio::fs::metadata(&path).await.map_err(|err| {
                    RpcError::invalid(format!("artifact path `{path}` is not accessible: {err}"))
                })?;
                if !(meta.is_file() || meta.is_dir()) {
                    return Err(RpcError::invalid(format!(
                        "artifact path `{path}` must be a regular file or directory"
                    )));
                }

                let id = new_id();
                if self.has_enabled_plugins_for(OverlayHookPoint::ArtifactBeforeRender) {
                    let ctx = OverlayContext {
                        hook_point: OverlayHookPoint::ArtifactBeforeRender,
                        session_id,
                        workspace_path: None,
                        payload: serde_json::json!({
                            "id": id,
                            "title": title,
                            "kind": kind,
                            "path": path,
                        }),
                    };
                    let outcome = self.overlays.execute(ctx).await;
                    if let OverlayVerdict::Deny { reason } = outcome.verdict {
                        return Err(RpcError::forbidden(reason));
                    }
                }
                let preview_url =
                    self.artifact_server
                        .register(id, kind, &path, Some(title.clone()))?;
                let artifact = ArtifactRef {
                    id,
                    session_id,
                    title,
                    kind,
                    path,
                    preview_url: Some(preview_url),
                    created_at: Utc::now(),
                };
                self.ledger.upsert_artifact(&artifact)?;
                let _ = self.events_tx.send(DaemonEvent::ArtifactAdded {
                    artifact: artifact.clone(),
                });
                Ok(serde_json::to_value(artifact)?)
            }

            DaemonRequest::ListRemotes => {
                let remotes = self.merged_remotes().await?;
                Ok(serde_json::to_value(remotes)?)
            }

            DaemonRequest::AddRemote {
                name,
                transport,
                target,
            } => {
                let trimmed_name = name.trim();
                let trimmed_target = target.trim();
                if trimmed_name.is_empty() || trimmed_target.is_empty() {
                    return Err(RpcError::invalid(
                        "remote name and target cannot be empty".to_string(),
                    ));
                }
                if let Err(msg) = remote::validate_ssh_target(trimmed_target) {
                    return Err(RpcError::invalid(msg));
                }
                let remote = RemoteHostConfig {
                    name: trimmed_name.to_string(),
                    transport,
                    target: trimmed_target.to_string(),
                    online: true,
                };
                self.ledger.upsert_remote(&remote)?;
                Ok(serde_json::to_value(remote)?)
            }

            DaemonRequest::Subscribe { session_id } => Ok(serde_json::json!({
                "subscribed": true,
                "session_id": session_id,
            })),

            DaemonRequest::GetGitStatus {
                session_id,
                workspace_path,
            } => {
                let dir = self.resolve_git_target_dir(session_id, workspace_path.as_deref())?;
                let dir_for_log = dir.clone();
                let handle = tokio::runtime::Handle::current();
                let snapshot = match tokio::time::timeout(
                    GIT_RPC_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        handle.block_on(async move {
                            tokio::time::timeout(GIT_RPC_TIMEOUT, inspect_git_status(&dir))
                                .await
                                .unwrap_or_default()
                        })
                    }),
                )
                .await
                {
                    Ok(Ok(snap)) => snap,
                    Ok(Err(err)) => {
                        tracing::warn!(
                            dir = %dir_for_log.display(),
                            "GetGitStatus blocking task failed: {err}"
                        );
                        GitStatusSnapshot::default()
                    }
                    Err(_) => {
                        tracing::warn!(
                            dir = %dir_for_log.display(),
                            timeout_secs = GIT_RPC_TIMEOUT.as_secs(),
                            "GetGitStatus timed out"
                        );
                        GitStatusSnapshot::default()
                    }
                };
                Ok(serde_json::to_value(snapshot)?)
            }

            DaemonRequest::GetGitDiff {
                session_id,
                workspace_path,
                file_path,
                staged,
            } => {
                let dir = self.resolve_git_target_dir(session_id, workspace_path.as_deref())?;
                let dir_for_log = dir.clone();
                let fallback_file_path = file_path.clone();
                let handle = tokio::runtime::Handle::current();
                let diff = match tokio::time::timeout(
                    GIT_RPC_TIMEOUT,
                    tokio::task::spawn_blocking(move || {
                        handle.block_on(async move {
                            tokio::time::timeout(
                                GIT_RPC_TIMEOUT,
                                get_git_diff(&dir, file_path.as_deref(), staged),
                            )
                            .await
                            .unwrap_or_else(|_| GitDiffResult {
                                file_path,
                                staged,
                                diff: String::new(),
                                truncated: false,
                            })
                        })
                    }),
                )
                .await
                {
                    Ok(Ok(diff)) => diff,
                    Ok(Err(err)) => {
                        tracing::warn!(
                            dir = %dir_for_log.display(),
                            "GetGitDiff blocking task failed: {err}"
                        );
                        GitDiffResult {
                            file_path: fallback_file_path,
                            staged,
                            diff: String::new(),
                            truncated: false,
                        }
                    }
                    Err(_) => {
                        tracing::warn!(
                            dir = %dir_for_log.display(),
                            timeout_secs = GIT_RPC_TIMEOUT.as_secs(),
                            "GetGitDiff timed out"
                        );
                        GitDiffResult {
                            file_path: fallback_file_path,
                            staged,
                            diff: String::new(),
                            truncated: false,
                        }
                    }
                };
                Ok(serde_json::to_value(diff)?)
            }

            DaemonRequest::StartOrchestratedSwarm {
                mission,
                workspace_path,
                root_agent,
                root_model,
                worker_agents,
                pattern,
            } => {
                self.start_orchestrated_swarm(
                    mission,
                    workspace_path,
                    root_agent,
                    root_model,
                    worker_agents,
                    pattern,
                )
                .await
            }

            DaemonRequest::CreateMeeting {
                orchestrator_id,
                topic,
            } => self.create_meeting(orchestrator_id, topic).await,

            DaemonRequest::Shutdown { clear_sessions } => {
                // Cancel all pending interaction brokers, abort active turns, and kill all PTYs synchronously.
                let brokers: Vec<Arc<InteractionBroker>> = self
                    .pending_interactions
                    .lock()
                    .drain()
                    .map(|(_, (_, b))| b)
                    .collect();
                for broker in brokers {
                    broker.cancel_all();
                }
                let handles: Vec<AbortHandle> = self
                    .active_turns
                    .lock()
                    .drain()
                    .map(|(_, (_, h))| h)
                    .collect();
                for handle in handles {
                    handle.abort();
                }
                let pty = self.pty.clone();
                let _ = tokio::task::spawn_blocking(move || pty.kill_all()).await;
                self.artifact_server.shutdown();
                self.mobile_http.shutdown();

                if clear_sessions {
                    self.ledger.clear_all_sessions()?;
                    self.closed_sessions.lock().clear();
                    self.resume_tokens.lock().clear();
                    self.pending_retries.lock().clear();
                    self.retry_attempts.lock().clear();
                    self.last_prompts.lock().clear();
                    self.last_attachments.lock().clear();
                }

                // Defer notifying shutdown waiters slightly so the JSON-RPC Ok frame
                // flushes cleanly back to the caller before `xqcd` exits.
                let state = self.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(40)).await;
                    state.shutdown();
                });

                Ok(serde_json::json!({
                    "shutting_down": true,
                    "cleared_sessions": clear_sessions,
                }))
            }

            DaemonRequest::ListProjects => {
                let mut projects = self.ledger.list_projects()?;
                let mut pruned = false;
                projects.retain(|p| {
                    if is_ephemeral_worktree_path(&p.path) {
                        let _ = self.ledger.delete_project(&p.path);
                        pruned = true;
                        false
                    } else {
                        true
                    }
                });
                if pruned {
                    let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
                        projects: projects.clone(),
                    });
                }
                Ok(serde_json::to_value(projects)?)
            }

            DaemonRequest::AddProject {
                path,
                name,
                create_dir,
                git_init,
                goal,
            } => self.add_project(path, name, create_dir, git_init, goal),

            DaemonRequest::RemoveProject { path } => self.remove_project(path),

            DaemonRequest::SteerProject {
                path,
                direction,
                abort_active_swarms,
                redirect_workers,
            } => {
                self.steer_project(path, direction, abort_active_swarms, redirect_workers)
                    .await
            }

            DaemonRequest::VerifyProject {
                path,
                command,
                timeout_secs,
            } => self.verify_project(path, command, timeout_secs).await,

            DaemonRequest::GetOrCreateAssistant {
                workspace_path,
                agent,
                model,
            } => {
                self.get_or_create_assistant(workspace_path, agent, model)
                    .await
            }

            DaemonRequest::BroadcastPrompt {
                prompt,
                workspace_path,
                exclude_session_id,
            } => {
                self.broadcast_prompt(prompt, workspace_path, exclude_session_id)
                    .await
            }

            DaemonRequest::SetSessionKnowledgeMode { session_id, mode } => {
                self.set_session_knowledge_mode(session_id, mode)
            }

            DaemonRequest::GetOneForAllConfig => {
                let config = self.ledger.get_one_for_all_config()?;
                Ok(serde_json::to_value(config)?)
            }

            DaemonRequest::SetOneForAllConfig { config } => {
                self.ledger.set_one_for_all_config(&config)?;
                let _ = self.events_tx.send(DaemonEvent::OneForAllUpdated {
                    config: config.clone(),
                });
                Ok(serde_json::to_value(config)?)
            }

            DaemonRequest::ListMemories {
                query,
                workspace_path,
                limit,
            } => {
                let ws_norm = workspace_path
                    .as_deref()
                    .and_then(normalize_optional_workspace);
                let resolved_limit = limit.unwrap_or(100).clamp(1, 500);
                let entries = self.ledger.list_memories(
                    query.as_deref(),
                    ws_norm.as_deref(),
                    resolved_limit,
                )?;
                Ok(serde_json::to_value(entries)?)
            }

            DaemonRequest::PutMemory {
                key,
                content,
                tags,
                workspace_path,
                source_session_id,
                source_agent,
            } => self.put_memory(
                key,
                content,
                tags,
                workspace_path,
                source_session_id,
                source_agent,
            ),

            DaemonRequest::DeleteMemory { id } => self.delete_memory(id),
            DaemonRequest::SetSessionPartyMode {
                session_id,
                enabled,
            } => self.set_session_party_mode(session_id, enabled),

            DaemonRequest::SetSessionModel {
                session_id,
                agent,
                model,
            } => self.set_session_model(session_id, agent, model),

            DaemonRequest::RenameSession { session_id, label } => {
                self.rename_session(session_id, label)
            }

            DaemonRequest::CreatePairingTicket { ttl_secs, label } => {
                self.create_pairing_ticket(ttl_secs, label).await
            }

            DaemonRequest::RedeemPairingTicket {
                token,
                device_name,
                platform,
            } => self.redeem_pairing_ticket_rpc(&token, &device_name, &platform),

            DaemonRequest::ListPairedDevices => {
                let devices = self.ledger.list_paired_devices()?;
                Ok(serde_json::json!({ "devices": devices }))
            }

            DaemonRequest::RevokePairedDevice { device_id } => {
                let revoked = self.ledger.revoke_paired_device(device_id)?;
                if revoked {
                    self.emit_paired_devices_updated();
                }
                Ok(serde_json::json!({ "revoked": revoked }))
            }

            DaemonRequest::VoiceStatus => {
                let status = self.voice_status().await;
                Ok(serde_json::json!({ "status": status }))
            }

            DaemonRequest::StartVoiceCapture => self.start_voice_capture().await,

            DaemonRequest::StopVoiceCapture {
                session_id,
                auto_send,
            } => self.stop_voice_capture(session_id, auto_send).await,

            DaemonRequest::TranscribeVoiceFile {
                audio_path,
                session_id,
                auto_send,
            } => {
                self.transcribe_voice_file(audio_path, session_id, auto_send)
                    .await
            }

            DaemonRequest::GetUsageLimits => self.get_usage_limits().await,

            DaemonRequest::SetUsageLimits { config } => self.set_usage_limits(config).await,

            DaemonRequest::CheckProviderUsage { agent, refresh } => {
                self.check_provider_usage_rpc(agent, refresh).await
            }

            DaemonRequest::GetModelPolicy => self.get_model_policy(),

            DaemonRequest::SetModelPolicy { config } => self.set_model_policy(config),
        }
    }

    // --- Model Enable/Disable Policy (Settings -> Models) ---

    fn current_model_policy(&self) -> ModelPolicyConfig {
        if let Ok(Some(cfg)) = self.ledger.get_model_policy_config() {
            return cfg;
        }
        #[cfg(not(test))]
        {
            if let Some(from_prefs) = load_model_policy_from_desktop_prefs() {
                return from_prefs;
            }
        }
        ModelPolicyConfig::default()
    }

    fn get_model_policy(&self) -> Result<serde_json::Value, RpcError> {
        let config = self.current_model_policy();
        Ok(serde_json::json!({ "config": config }))
    }

    fn set_model_policy(&self, config: ModelPolicyConfig) -> Result<serde_json::Value, RpcError> {
        let sanitized = config.sanitized();
        self.ledger.set_model_policy_config(&sanitized)?;
        let _ = self.events_tx.send(DaemonEvent::ModelPolicyUpdated {
            config: sanitized.clone(),
        });
        Ok(serde_json::json!({ "config": sanitized }))
    }

    // --- Per-Provider Usage Limit Guardrails ---

    async fn collect_provider_usage_snapshot(
        &self,
        agent: AgentKind,
        config: &ProviderUsageLimitsConfig,
        refresh: bool,
    ) -> ProviderUsageSnapshot {
        let mut snap = if cfg!(test) {
            ProviderUsageSnapshot {
                agent,
                windows: Vec::new(),
                source: "provider-telemetry".to_string(),
                checked_at: Utc::now(),
                blocked_reason: None,
            }
        } else {
            tokio::time::timeout(
                Duration::from_secs(4),
                tokio::task::spawn_blocking(move || probe_provider_usage(agent, refresh)),
            )
            .await
            .ok()
            .and_then(|r| r.ok())
            .unwrap_or_else(|| ProviderUsageSnapshot {
                agent,
                windows: Vec::new(),
                source: "probe-timeout".to_string(),
                checked_at: Utc::now(),
                blocked_reason: None,
            })
        };

        let now = Utc::now();
        let observed = self
            .observed_provider_usage
            .lock()
            .get(&agent)
            .cloned()
            .unwrap_or_default();
        for obs in observed {
            if let Some(reset_at) = obs.reset_at
                && reset_at <= now
            {
                continue;
            }
            if let Some(existing) = snap.windows.iter_mut().find(|w| w.id == obs.id) {
                existing.remaining_pct = existing.remaining_pct.min(obs.remaining_pct);
                if obs.reset_at.is_some() {
                    existing.reset_at = obs.reset_at;
                }
            } else {
                snap.windows.push(obs);
                if snap.source == "provider-telemetry" {
                    snap.source = "observed-telemetry".to_string();
                }
            }
        }

        let limit = config.limit_for(agent);
        snap.blocked_reason = evaluate_usage_limit(agent, &limit, &snap.windows, None);
        snap
    }

    async fn collect_all_usage_snapshots(
        &self,
        config: &ProviderUsageLimitsConfig,
        refresh: bool,
    ) -> Vec<ProviderUsageSnapshot> {
        let mut out = Vec::new();
        for &agent in AgentKind::all_coding_agents() {
            out.push(
                self.collect_provider_usage_snapshot(agent, config, refresh)
                    .await,
            );
        }
        out
    }

    async fn get_usage_limits(&self) -> Result<serde_json::Value, RpcError> {
        let config = self.ledger.get_usage_limits_config()?;
        let snapshots = self.collect_all_usage_snapshots(&config, false).await;
        Ok(serde_json::json!({
            "config": config,
            "snapshots": snapshots,
        }))
    }

    async fn set_usage_limits(
        &self,
        config: ProviderUsageLimitsConfig,
    ) -> Result<serde_json::Value, RpcError> {
        let sanitized = config.sanitized();
        self.ledger.set_usage_limits_config(&sanitized)?;
        let snapshots = self.collect_all_usage_snapshots(&sanitized, false).await;
        let _ = self.events_tx.send(DaemonEvent::UsageLimitsUpdated {
            config: sanitized.clone(),
            snapshots: snapshots.clone(),
        });
        Ok(serde_json::json!({
            "config": sanitized,
            "snapshots": snapshots,
        }))
    }

    async fn check_provider_usage_rpc(
        &self,
        agent: Option<AgentKind>,
        refresh: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let config = self.ledger.get_usage_limits_config()?;
        let snapshots = match agent {
            Some(a) => vec![
                self.collect_provider_usage_snapshot(a, &config, refresh)
                    .await,
            ],
            None => self.collect_all_usage_snapshots(&config, refresh).await,
        };
        if refresh {
            let _ = self.events_tx.send(DaemonEvent::UsageLimitsUpdated {
                config: config.clone(),
                snapshots: snapshots.clone(),
            });
        }
        Ok(serde_json::json!({
            "config": config,
            "snapshots": snapshots,
        }))
    }

    /// Checks whether dispatching a turn for `agent` (optionally with `model_hint`) is blocked
    /// by the user's configured per-provider usage limit floor.
    async fn check_provider_usage_guard(
        &self,
        agent: AgentKind,
        model_hint: Option<&str>,
    ) -> Option<(String, Option<chrono::DateTime<Utc>>)> {
        let config = self.ledger.get_usage_limits_config().ok()?;
        let limit = config.limit_for(agent);
        if !limit.enabled {
            return None;
        }
        let snap = self
            .collect_provider_usage_snapshot(agent, &config, false)
            .await;
        let reason = evaluate_usage_limit(agent, &limit, &snap.windows, model_hint)?;
        let reset_at = snap.windows.iter().filter_map(|w| w.reset_at).min();
        Some((reason, reset_at))
    }

    // --- Party Mode ---

    fn set_session_party_mode(
        &self,
        session_id: SessionId,
        enabled: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;
        session.party_mode = enabled;
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });
        Ok(serde_json::json!({ "session": session }))
    }

    fn set_session_model(
        &self,
        session_id: SessionId,
        agent: Option<AgentKind>,
        model: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;

        let target_agent = agent.unwrap_or(session.agent);
        let raw_model = model
            .map(|m| m.trim().to_string())
            .filter(|m| !m.is_empty());
        let policy = self.current_model_policy();
        let normalized_model = if session.mode == SessionMode::Gui {
            policy
                .resolve_dispatch_model(target_agent, raw_model.as_deref())
                .map_err(RpcError::invalid)?
        } else {
            raw_model
        };

        let mut reset_resume = false;
        if let Some(new_agent) = agent
            && new_agent != session.agent
        {
            session.agent = new_agent;
            session.resume_command = None;
            reset_resume = true;
        }

        if normalized_model != session.model {
            session.model = normalized_model;
            reset_resume = true;
        }

        if reset_resume {
            self.resume_tokens.lock().remove(&session_id);
        }

        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });
        Ok(serde_json::json!({ "session": session }))
    }

    fn rename_session(
        &self,
        session_id: SessionId,
        label: String,
    ) -> Result<serde_json::Value, RpcError> {
        let trimmed = label.trim();
        if trimmed.is_empty() {
            return Err(RpcError::invalid(
                "session label cannot be empty".to_string(),
            ));
        }
        if trimmed.chars().any(char::is_control) {
            return Err(RpcError::invalid(
                "session label cannot contain control characters".to_string(),
            ));
        }
        let clean_label: String = trimmed
            .chars()
            .take(MAX_SESSION_LABEL_CHARS)
            .collect::<String>()
            .trim_end()
            .to_string();

        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;
        session.label = clean_label;
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });
        Ok(serde_json::json!({ "session": session }))
    }

    /// Re-reads user-mutable session metadata (`party_mode`, `knowledge_mode`, `label`,
    /// `agent`, `model`) from the ledger so mid-turn RPC updates are never overwritten
    /// when a running GUI turn persists state or telemetry changes.
    fn merge_latest_user_fields(&self, session: &mut SessionInfo) {
        if let Ok(Some(latest)) = self.ledger.get_session(session.id) {
            session.party_mode = latest.party_mode;
            session.knowledge_mode = latest.knowledge_mode;
            session.label = latest.label;
            session.agent = latest.agent;
            session.model = latest.model;
        }
    }

    // --- Pairing ---

    async fn advertised_host(&self) -> LocalAdvertHost {
        if !self.tailscale_probe_enabled.load(Ordering::SeqCst) {
            return remote::loopback_advert_host(&self.config.host_name);
        }
        self.advert_host
            .get_or_init(|| async {
                let fallback = self.config.host_name.clone();
                tokio::task::spawn_blocking(move || {
                    remote::discover_tailscale_local_host(&fallback)
                })
                .await
                .unwrap_or_else(|_| remote::loopback_advert_host(&self.config.host_name))
            })
            .await
            .clone()
    }

    async fn create_pairing_ticket(
        self: &Arc<Self>,
        ttl_secs: Option<u64>,
        label: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let advert = self.advertised_host().await;
        let endpoint = self
            .mobile_http
            .advertised_base_url(&advert, Arc::downgrade(self))
            .await;
        let ticket = self
            .pairing
            .create_ticket(&advert.host_name, &endpoint, ttl_secs)?;
        tracing::info!(
            ticket_id = %ticket.ticket_id,
            endpoint = %ticket.endpoint,
            expires_at = %ticket.expires_at,
            label = label.as_deref().unwrap_or(""),
            "created single-use pairing ticket"
        );
        Ok(serde_json::json!({ "ticket": ticket }))
    }

    fn redeem_pairing_ticket_rpc(
        &self,
        token: &str,
        device_name: &str,
        platform: &str,
    ) -> Result<serde_json::Value, RpcError> {
        let (device, bearer_token, token_hash) = self
            .pairing
            .redeem_ticket(token, device_name, platform, Utc::now())
            .map_err(|err| RpcError::unauthorized(format!("pairing redemption rejected: {err}")))?;
        self.ledger.upsert_paired_device(&device, &token_hash)?;
        tracing::info!(
            device_id = %device.device_id,
            platform = %device.platform,
            "paired new companion device"
        );
        self.emit_paired_devices_updated();
        Ok(serde_json::json!({ "device": device, "bearer_token": bearer_token }))
    }

    /// Redeems a pairing ticket for the HTTP API, returning `(http_status, message)` on failure.
    pub(crate) fn redeem_pairing_ticket(
        &self,
        token: &str,
        device_name: &str,
        platform: &str,
    ) -> Result<serde_json::Value, (u16, String)> {
        self.redeem_pairing_ticket_rpc(token, device_name, platform)
            .map_err(|err| (u16::try_from(err.code).unwrap_or(500), err.message))
    }

    fn emit_paired_devices_updated(&self) {
        match self.ledger.list_paired_devices() {
            Ok(devices) => {
                let _ = self
                    .events_tx
                    .send(DaemonEvent::PairedDevicesUpdated { devices });
            }
            Err(err) => tracing::warn!("failed listing paired devices for event: {err}"),
        }
    }

    // --- Voice ---

    fn voice_backends(&self) -> VoiceBackends {
        self.voice.read().clone()
    }

    async fn voice_status(&self) -> xqcode_proto::VoiceCaptureStatus {
        let backends = self.voice_backends();
        let provider = backends.pipeline.provider();
        let stt_available = provider.is_available().await;
        backends.recorder.status(provider.name(), stt_available)
    }

    async fn emit_voice_state(&self) -> xqcode_proto::VoiceCaptureStatus {
        let status = self.voice_status().await;
        let _ = self.events_tx.send(DaemonEvent::VoiceCaptureStateChanged {
            status: status.clone(),
        });
        status
    }

    async fn start_voice_capture(&self) -> Result<serde_json::Value, RpcError> {
        let backends = self.voice_backends();
        backends
            .recorder
            .start_recording()
            .await
            .map_err(voice_error)?;
        let status = self.emit_voice_state().await;
        Ok(serde_json::json!({ "status": status }))
    }

    async fn stop_voice_capture(
        self: &Arc<Self>,
        session_id: Option<SessionId>,
        auto_send: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let backends = self.voice_backends();
        // `stop_and_transcribe` always deletes the temporary WAV, even when STT fails.
        let result = backends
            .pipeline
            .stop_and_transcribe(&*backends.recorder)
            .await;
        let status = self.emit_voice_state().await;
        let norm = result.map_err(voice_error)?;
        let mut out = self
            .finish_voice_transcript(norm, session_id, auto_send)
            .await?;
        out["status"] = serde_json::to_value(status)?;
        Ok(out)
    }

    async fn transcribe_voice_file(
        self: &Arc<Self>,
        audio_path: String,
        session_id: Option<SessionId>,
        auto_send: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let path = PathBuf::from(audio_path.trim());
        let ext_ok = path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| VOICE_FILE_EXTENSIONS.contains(&e.to_ascii_lowercase().as_str()));
        if !ext_ok {
            return Err(RpcError::invalid(format!(
                "audio_path must be an audio file ({})",
                VOICE_FILE_EXTENSIONS.join(", ")
            )));
        }
        let meta = tokio::fs::metadata(&path).await.map_err(|err| {
            RpcError::invalid(format!(
                "audio_path `{}` is not accessible: {err}",
                path.display()
            ))
        })?;
        if !meta.is_file() {
            return Err(RpcError::invalid(format!(
                "audio_path `{}` must be a regular file",
                path.display()
            )));
        }

        let backends = self.voice_backends();
        let norm = backends
            .pipeline
            .transcribe_and_normalize(&path)
            .await
            .map_err(voice_error)?;
        let mut out = self
            .finish_voice_transcript(norm, session_id, auto_send)
            .await?;
        out["status"] = serde_json::to_value(self.voice_status().await)?;
        Ok(out)
    }

    /// Emits `VoiceTranscriptReady` and optionally auto-dispatches the transcript to a session.
    async fn finish_voice_transcript(
        self: &Arc<Self>,
        norm: xqcode_core::NormalizedPrompt,
        session_id: Option<SessionId>,
        auto_send: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let raw_transcript = norm.original.trim().to_string();
        let normalized_prompt = norm.normalized.trim().to_string();
        let _ = self.events_tx.send(DaemonEvent::VoiceTranscriptReady {
            raw_transcript: raw_transcript.clone(),
            normalized_prompt: normalized_prompt.clone(),
            session_id,
        });

        let mut dispatched = serde_json::Value::Null;
        if auto_send
            && let Some(sid) = session_id
            && !raw_transcript.is_empty()
        {
            // `send_prompt` runs Spellcaster itself, so pass the raw transcript to normalize once
            // and preserve directive extraction exactly as for typed prompts.
            dispatched = self
                .send_prompt(sid, raw_transcript.clone(), Vec::new(), false)
                .await?;
        }

        Ok(serde_json::json!({
            "raw_transcript": raw_transcript,
            "normalized_prompt": normalized_prompt,
            "directives": norm.directives,
            "session_id": session_id,
            "auto_sent": !dispatched.is_null(),
            "dispatched": dispatched,
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn create_session(
        self: &Arc<Self>,
        mut label: Option<String>,
        mut workspace_path: String,
        mut mode: SessionMode,
        mut agent: AgentKind,
        mut model: Option<String>,
        mut command: Option<Vec<String>>,
        parent_id: Option<SessionId>,
        die_with_parent: bool,
        quota_policy: xqcode_proto::QuotaPolicy,
        cols: Option<u16>,
        rows: Option<u16>,
    ) -> Result<serde_json::Value, RpcError> {
        if workspace_path.trim().is_empty() {
            workspace_path = self.config.workspace_path.display().to_string();
        }

        let before_ctx = OverlayContext {
            hook_point: OverlayHookPoint::SessionBeforeCreate,
            session_id: None,
            workspace_path: Some(workspace_path.clone()),
            payload: serde_json::json!({
                "label": label,
                "workspace_path": workspace_path,
                "mode": mode,
                "agent": agent,
                "model": model,
                "command": command,
                "parent_id": parent_id,
                "die_with_parent": die_with_parent,
                "quota_policy": quota_policy,
            }),
        };

        let outcome = self.overlays.execute(before_ctx).await;
        match outcome.verdict {
            OverlayVerdict::Deny { reason } => return Err(RpcError::forbidden(reason)),
            OverlayVerdict::AskUser { prompt } => {
                return Err(RpcError::forbidden(format!(
                    "approval required to create session: {prompt}"
                )));
            }
            OverlayVerdict::ShortCircuit { result } => return Ok(result),
            OverlayVerdict::Continue
            | OverlayVerdict::Modify { .. }
            | OverlayVerdict::ForceContinue { .. } => {
                if let Some(v) = outcome.effective_payload.get("label")
                    && let Ok(parsed) = serde_json::from_value::<Option<String>>(v.clone())
                {
                    label = parsed;
                }
                if let Some(v) = outcome
                    .effective_payload
                    .get("workspace_path")
                    .and_then(|s| s.as_str())
                    .filter(|s| !s.trim().is_empty())
                {
                    workspace_path = v.to_string();
                }
                if let Some(v) = outcome.effective_payload.get("mode")
                    && let Ok(parsed) = serde_json::from_value::<SessionMode>(v.clone())
                {
                    mode = parsed;
                }
                if let Some(v) = outcome.effective_payload.get("agent")
                    && let Ok(parsed) = serde_json::from_value::<AgentKind>(v.clone())
                {
                    agent = parsed;
                }
                if let Some(v) = outcome.effective_payload.get("model")
                    && let Ok(parsed) = serde_json::from_value::<Option<String>>(v.clone())
                {
                    model = parsed;
                }
                if let Some(v) = outcome.effective_payload.get("command")
                    && let Ok(parsed) = serde_json::from_value::<Option<Vec<String>>>(v.clone())
                {
                    command = parsed;
                }
            }
        }

        if agent != AgentKind::Shell && agent != AgentKind::Mock {
            let policy = self.current_model_policy();
            model = policy
                .resolve_dispatch_model(agent, model.as_deref())
                .map_err(RpcError::invalid)?;
        }

        let id = new_id();
        let now = Utc::now();
        let resolved_label = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{}-{}", agent.as_str(), &id.simple().to_string()[..6]));

        let knowledge_mode = self
            .ledger
            .get_one_for_all_config()
            .unwrap_or_default()
            .mode_for_agent(agent);

        let session = SessionInfo {
            id,
            label: resolved_label,
            workspace_path: workspace_path.clone(),
            host: self.config.host_name.clone(),
            mode,
            agent,
            model: model.clone(),
            state: AgentState::Idle,
            role: SessionRole::Standard,
            knowledge_mode,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id,
            children: Vec::new(),
            die_with_parent,
            worktree_branch: None,
            quota_policy,
            telemetry: UsageTelemetry::default(),
            cwd: Some(workspace_path.clone()),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        self.ledger.upsert_session(&session)?;

        if let Some(pid) = parent_id
            && let Some(mut parent) = self.ledger.get_session(pid)?
            && !parent.children.contains(&id)
        {
            parent.children.push(id);
            parent.updated_at = now;
            self.ledger.upsert_session(&parent)?;
            let _ = self
                .events_tx
                .send(DaemonEvent::SessionUpdated { session: parent });
        }

        if mode == SessionMode::Terminal {
            let resolved_cmd =
                self.resolve_terminal_command(agent, &workspace_path, model.as_deref(), command);
            let pty = self.pty.clone();
            let ws_for_pty = workspace_path.clone();
            let pty_cols = cols.unwrap_or(80);
            let pty_rows = rows.unwrap_or(24);
            let spawn_res = tokio::task::spawn_blocking(move || {
                pty.spawn(id, &ws_for_pty, &resolved_cmd, pty_cols, pty_rows)
            })
            .await;
            match spawn_res {
                Ok(Ok(_)) => {}
                Ok(Err(err)) => {
                    let _ = self.ledger.delete_session(id);
                    return Err(RpcError::internal(err.to_string()));
                }
                Err(join_err) => {
                    let _ = self.ledger.delete_session(id);
                    return Err(RpcError::internal(format!(
                        "PTY spawn blocking task failed: {join_err}"
                    )));
                }
            }
        }

        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: session.clone(),
        });

        if self.has_enabled_plugins_for(OverlayHookPoint::SessionAfterCreate) {
            let after_ctx = OverlayContext {
                hook_point: OverlayHookPoint::SessionAfterCreate,
                session_id: Some(id),
                workspace_path: Some(workspace_path),
                payload: serde_json::to_value(&session)?,
            };
            let _ = self.overlays.execute(after_ctx).await;
        }

        Ok(serde_json::to_value(session)?)
    }

    fn resolve_terminal_command(
        &self,
        agent: AgentKind,
        workspace_path: &str,
        model: Option<&str>,
        custom: Option<Vec<String>>,
    ) -> Vec<String> {
        if let Some(cmd) = custom.filter(|c| !c.is_empty()) {
            return cmd;
        }
        if agent == AgentKind::Shell {
            let shell = std::env::var("SHELL")
                .ok()
                .filter(|s| !s.trim().is_empty() && Path::new(s).is_file())
                .unwrap_or_else(|| "/bin/sh".to_string());
            return vec![shell, "-l".to_string()];
        }
        if let Some(adapter) = self.adapters.get(agent) {
            let cmd = adapter.interactive_command(workspace_path, model);
            if !cmd.is_empty() {
                return cmd;
            }
        }
        vec![agent.as_str().to_string()]
    }

    async fn send_prompt(
        self: &Arc<Self>,
        session_id: SessionId,
        prompt: String,
        attachment_inputs: Vec<AttachmentInput>,
        is_remote: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;

        if is_remote
            && attachment_inputs
                .iter()
                .any(|a| matches!(a, AttachmentInput::LocalPath { .. }))
        {
            return Err(RpcError::forbidden(
                "Local filesystem attachment paths are not permitted over remote HTTP RPC."
                    .to_string(),
            ));
        }

        if session.mode == SessionMode::Terminal {
            if !attachment_inputs.is_empty() {
                return Err(RpcError::invalid(
                    "File and image attachments are only supported in Chat mode.".to_string(),
                ));
            }
            let payload = format!("{prompt}\n");
            self.pty
                .write_input(session_id, payload.as_bytes())
                .map_err(|err| RpcError::internal(err.to_string()))?;
            return Ok(serde_json::json!({
                "session_id": session_id,
                "mode": "terminal",
                "written": true,
            }));
        }

        validate_attachment_count(attachment_inputs.len())
            .map_err(|err| RpcError::invalid(err.to_string()))?;

        let norm = if prompt.is_empty() && !attachment_inputs.is_empty() {
            NormalizedPrompt {
                original: String::new(),
                normalized: String::new(),
                directives: Vec::new(),
                target_model: None,
            }
        } else {
            normalize_prompt(&prompt)
        };

        let ingested_attachments = if attachment_inputs.is_empty() {
            Vec::new()
        } else {
            let attachments_dir = self.attachments_dir.clone();
            tokio::task::spawn_blocking(move || -> Result<Vec<ChatAttachment>, String> {
                let mut ingested = Vec::with_capacity(attachment_inputs.len());
                for input in attachment_inputs {
                    let res = match input {
                        AttachmentInput::LocalPath { path, name, .. } => {
                            if is_remote {
                                remove_attachment_files_best_effort(&ingested);
                                return Err(
                                    "Local filesystem attachment paths are not permitted over remote HTTP RPC."
                                        .to_string(),
                                );
                            }
                            ingest_local_path(
                                &attachments_dir,
                                session_id,
                                Path::new(&path),
                                name.as_deref(),
                            )
                        }
                        AttachmentInput::InlineBase64 { name, data_b64, .. } => {
                            ingest_inline_base64(&attachments_dir, session_id, &name, &data_b64)
                        }
                    };
                    match res {
                        Ok(att) => ingested.push(att),
                        Err(err) => {
                            remove_attachment_files_best_effort(&ingested);
                            return Err(err.to_string());
                        }
                    }
                }
                if let Err(err) = validate_total_attachment_bytes(&ingested) {
                    remove_attachment_files_best_effort(&ingested);
                    return Err(err.to_string());
                }
                Ok(ingested)
            })
            .await
            .map_err(|err| RpcError::internal(format!("attachment ingest task failed: {err}")))?
            .map_err(RpcError::invalid)?
        };
        let rollback = AttachmentRollbackGuard::new(ingested_attachments);

        if let Some((reason, reset_at)) = self
            .check_provider_usage_guard(session.agent, session.model.as_deref())
            .await
        {
            self.append_and_emit_message_with_attachments(
                session_id,
                ChatRole::User,
                norm.normalized.clone(),
                None,
                rollback.attachments.clone(),
                Some(serde_json::json!({
                    "original_prompt": norm.original,
                    "directives": norm.directives,
                    "target_model": norm.target_model,
                })),
            )?;
            let attachments = rollback.into_attachments();
            let retry_prompt = append_attachments_block(norm.normalized.clone(), &attachments);
            let _ = self.ledger.clear_retry(session_id);
            self.retry_attempts.lock().remove(&session_id);
            self.last_prompts
                .lock()
                .insert(session_id, retry_prompt.clone());
            if attachments.is_empty() {
                self.last_attachments.lock().remove(&session_id);
            } else {
                self.last_attachments
                    .lock()
                    .insert(session_id, attachments.clone());
            }
            self.pending_retries.lock().insert(
                session_id,
                PendingRetryState {
                    prompt: retry_prompt,
                    attachments,
                    attempt: 0,
                },
            );
            session.state = AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: Some(reason.clone()),
                resume_at: reset_at,
            };
            session.telemetry.rate_limit_resets_at = reset_at;
            session.updated_at = Utc::now();
            self.ledger.upsert_session(&session)?;
            self.append_and_emit_message(
                session_id,
                ChatRole::System,
                format!("Stopped by Usage Limit Guard: {reason}"),
                None,
                None,
            )?;
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });
            return Ok(serde_json::json!({
                "session_id": session_id,
                "blocked": true,
                "reason": reason,
                "session": session,
            }));
        }

        let ctx = OverlayContext {
            hook_point: OverlayHookPoint::PromptBeforeDispatch,
            session_id: Some(session_id),
            workspace_path: Some(session.workspace_path.clone()),
            payload: serde_json::json!({
                "prompt": norm.normalized,
                "original_prompt": norm.original,
                "directives": norm.directives,
                "target_model": norm.target_model,
                "agent": session.agent,
                "model": session.model,
                "attachments": &rollback.attachments,
            }),
        };

        let outcome = self.overlays.execute(ctx).await;
        let effective_prompt = match outcome.verdict {
            OverlayVerdict::Deny { reason } => return Err(RpcError::forbidden(reason)),
            OverlayVerdict::ShortCircuit { result } => return Ok(result),
            OverlayVerdict::AskUser { prompt: ask_msg } => {
                session.state = AgentState::Blocked {
                    kind: BlockedKind::Permission,
                    message: Some(ask_msg.clone()),
                    resume_at: None,
                };
                session.updated_at = Utc::now();
                self.ledger.upsert_session(&session)?;
                self.append_and_emit_message(
                    session_id,
                    ChatRole::ApprovalRequest,
                    ask_msg.clone(),
                    None,
                    None,
                )?;
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
                return Ok(serde_json::json!({
                    "session_id": session_id,
                    "blocked": true,
                    "prompt": ask_msg,
                }));
            }
            OverlayVerdict::Continue
            | OverlayVerdict::Modify { .. }
            | OverlayVerdict::ForceContinue { .. } => {
                if let Some(m) = outcome.effective_payload.get("model")
                    && let Ok(parsed) = serde_json::from_value::<Option<String>>(m.clone())
                {
                    session.model = parsed;
                }
                outcome
                    .effective_payload
                    .get("prompt")
                    .and_then(|v| v.as_str())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| norm.normalized.clone())
            }
        };

        // Natural emergency meeting trigger when speaking to an Orchestrator session.
        if session.role == SessionRole::Orchestrator && is_meeting_trigger(&effective_prompt) {
            self.append_and_emit_message_with_attachments(
                session_id,
                ChatRole::User,
                effective_prompt.clone(),
                None,
                rollback.attachments.clone(),
                Some(serde_json::json!({
                    "original_prompt": norm.original,
                    "directives": norm.directives,
                    "target_model": norm.target_model,
                })),
            )?;
            let attachments = rollback.into_attachments();
            let meeting = self.create_meeting_internal(session_id, effective_prompt.clone())?;
            self.append_and_emit_message(
                session_id,
                ChatRole::System,
                format!(
                    "Emergency meeting convened: \"{}\" (session {}). Live orchestrator & worker status has been posted to the meeting room.",
                    meeting.label, meeting.id
                ),
                None,
                Some(serde_json::json!({
                    "meeting_session_id": meeting.id,
                    "meeting_label": meeting.label,
                })),
            )?;
            session.updated_at = Utc::now();
            self.ledger.upsert_session(&session)?;
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });
            return Ok(serde_json::json!({
                "session_id": session_id,
                "accepted": true,
                "meeting_created": true,
                "meeting": meeting,
                "normalized_prompt": effective_prompt,
                "directives": norm.directives,
                "attachments": attachments,
            }));
        }

        if self.adapters.get(session.agent).is_none() {
            return Err(RpcError::invalid(format!(
                "no GUI adapter available for agent `{}`",
                session.agent.as_str()
            )));
        }

        // Always persist the user's clean prompt (and managed attachments) in ChatRole::User.
        self.append_and_emit_message_with_attachments(
            session_id,
            ChatRole::User,
            effective_prompt.clone(),
            None,
            rollback.attachments.clone(),
            Some(serde_json::json!({
                "original_prompt": norm.original,
                "directives": norm.directives,
                "target_model": norm.target_model,
            })),
        )?;
        let attachments = rollback.into_attachments();

        let mut dispatched_worker_ids: Vec<SessionId> = Vec::new();
        let ofa_block = self.build_one_for_all_context_block(&session).await;
        let base_adapter_prompt = match session.role {
            SessionRole::Assistant => {
                let shepherd_ctx = self.build_shepherd_context_block(&session)?;
                match ofa_block {
                    Some(ofa) => {
                        format!("{shepherd_ctx}\n\n{ofa}\n\n[USER DIRECTIVE]\n{effective_prompt}")
                    }
                    None => format!("{shepherd_ctx}\n\n[USER DIRECTIVE]\n{effective_prompt}"),
                }
            }
            SessionRole::Orchestrator => {
                let children = self.list_child_sessions(session_id)?;
                let roster = self.build_swarm_roster_block(
                    &session,
                    &children,
                    "[SWARM STATUS ROSTER]",
                    None,
                );
                match ofa_block {
                    Some(ofa) => {
                        format!("{roster}\n\n{ofa}\n\n[USER DIRECTIVE]\n{effective_prompt}")
                    }
                    None => format!("{roster}\n\n[USER DIRECTIVE]\n{effective_prompt}"),
                }
            }
            SessionRole::Meeting => {
                if let Some(root_id) = session.meeting_orchestrator_id {
                    let root = self.ledger.get_session(root_id)?;
                    let children = self.list_child_sessions(root_id)?;
                    let targeted = match_redirected_workers(&effective_prompt, &children);
                    let mut dispatched_labels = Vec::new();
                    for worker in targeted {
                        if let Some((wid, wlabel)) = self
                            .dispatch_worker_redirect(worker, &session.label, &effective_prompt)
                            .await?
                        {
                            dispatched_worker_ids.push(wid);
                            dispatched_labels.push(wlabel);
                        }
                    }

                    let dispatch_note = if !dispatched_labels.is_empty() {
                        let note = format!(
                            "Dispatched follow-up directive to worker(s): {}",
                            dispatched_labels.join(", ")
                        );
                        self.append_and_emit_message(
                            session_id,
                            ChatRole::System,
                            note.clone(),
                            None,
                            Some(serde_json::json!({
                                "dispatched_worker_ids": dispatched_worker_ids,
                                "dispatched_worker_labels": dispatched_labels,
                            })),
                        )?;
                        Some(note)
                    } else {
                        None
                    };

                    // Re-read children so the meeting coordinator sees the updated worker states.
                    let fresh_children = self.list_child_sessions(root_id)?;
                    let context = if let Some(ref orch) = root {
                        self.build_swarm_roster_block(
                            orch,
                            &fresh_children,
                            "[EMERGENCY MEETING CONTEXT]",
                            dispatch_note.as_deref(),
                        )
                    } else {
                        self.build_swarm_roster_block(
                            &session,
                            &fresh_children,
                            "[EMERGENCY MEETING CONTEXT]",
                            dispatch_note.as_deref(),
                        )
                    };
                    match ofa_block {
                        Some(ofa) => format!(
                            "{context}\n\n{ofa}\n\n[MEETING PARTICIPANT MESSAGE]\n{effective_prompt}"
                        ),
                        None => {
                            format!(
                                "{context}\n\n[MEETING PARTICIPANT MESSAGE]\n{effective_prompt}"
                            )
                        }
                    }
                } else {
                    match ofa_block {
                        Some(ofa) if effective_prompt.is_empty() => ofa,
                        Some(ofa) => format!("{ofa}\n\n{effective_prompt}"),
                        None => effective_prompt.clone(),
                    }
                }
            }
            SessionRole::Standard | SessionRole::Worker => match ofa_block {
                Some(ofa) if effective_prompt.is_empty() => ofa,
                Some(ofa) => format!("{ofa}\n\n{effective_prompt}"),
                None => effective_prompt.clone(),
            },
        };
        let adapter_prompt = append_attachments_block(base_adapter_prompt, &attachments);

        let _ = self.ledger.clear_retry(session_id);
        self.pending_retries.lock().remove(&session_id);
        self.retry_attempts.lock().remove(&session_id);
        self.last_prompts
            .lock()
            .insert(session_id, adapter_prompt.clone());
        if attachments.is_empty() {
            self.last_attachments.lock().remove(&session_id);
        } else {
            self.last_attachments
                .lock()
                .insert(session_id, attachments.clone());
        }

        session.state = AgentState::Working {
            progress: None,
            message: Some(format!("Running {} turn", session.agent.as_str())),
        };
        session.telemetry.rate_limit_resets_at = None;
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });

        self.spawn_gui_turn(session, adapter_prompt, attachments.clone(), 0, 0, true);

        Ok(serde_json::json!({
            "session_id": session_id,
            "accepted": true,
            "normalized_prompt": effective_prompt,
            "directives": norm.directives,
            "dispatched_worker_ids": dispatched_worker_ids,
            "attachments": attachments,
        }))
    }

    fn spawn_gui_turn(
        self: &Arc<Self>,
        session: SessionInfo,
        prompt: String,
        attachments: Vec<ChatAttachment>,
        failover_depth: u32,
        force_continue_depth: u32,
        abort_previous: bool,
    ) {
        let session_id = session.id;
        let turn_id = new_id();
        if abort_previous && let Some((_, prev)) = self.active_turns.lock().remove(&session_id) {
            prev.abort();
        }

        let state = self.clone();
        let join_handle = tokio::spawn(async move {
            state
                .run_gui_turn(
                    session,
                    prompt,
                    attachments,
                    failover_depth,
                    force_continue_depth,
                )
                .await;
            let mut guard = state.active_turns.lock();
            if guard.get(&session_id).is_some_and(|(id, _)| *id == turn_id) {
                guard.remove(&session_id);
            }
        });
        self.active_turns
            .lock()
            .insert(session_id, (turn_id, join_handle.abort_handle()));
    }

    async fn run_gui_turn(
        self: &Arc<Self>,
        mut session: SessionInfo,
        prompt: String,
        attachments: Vec<ChatAttachment>,
        failover_depth: u32,
        force_continue_depth: u32,
    ) {
        let session_id = session.id;
        // Enforce Settings -> Models disabled-model policy before invoking any adapter.
        if session.agent != AgentKind::Mock && session.agent != AgentKind::Shell {
            let policy = self.current_model_policy();
            match policy.resolve_dispatch_model(session.agent, session.model.as_deref()) {
                Ok(resolved_model) => {
                    if resolved_model != session.model {
                        self.merge_latest_user_fields(&mut session);
                        session.model = resolved_model;
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                    }
                }
                Err(disabled_reason) => {
                    if self
                        .try_auto_failover_provider(
                            &mut session,
                            &prompt,
                            &attachments,
                            &disabled_reason,
                            failover_depth,
                        )
                        .await
                    {
                        return;
                    }
                    self.merge_latest_user_fields(&mut session);
                    session.state = AgentState::Error {
                        message: disabled_reason.clone(),
                    };
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.append_and_emit_message(
                        session_id,
                        ChatRole::System,
                        disabled_reason,
                        None,
                        None,
                    );
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    self.sync_swarm_worker_state(session_id, WorkerState::Failed);
                    self.report_worker_status_to_parent(&session);
                    return;
                }
            }
        }
        let Some(adapter) = self.adapters.get(session.agent) else {
            let msg = format!(
                "no adapter registered for agent `{}`",
                session.agent.as_str()
            );
            self.merge_latest_user_fields(&mut session);
            session.state = AgentState::Error {
                message: msg.clone(),
            };
            session.updated_at = Utc::now();
            let _ = self.ledger.upsert_session(&session);
            let _ = self.append_and_emit_message(session_id, ChatRole::System, msg, None, None);
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });
            self.report_worker_status_to_parent(&session);
            return;
        };

        let turn_agent = session.agent;
        let turn_model = session.model.clone();
        let resume_token = self.resume_tokens.lock().get(&session_id).cloned();
        let adapter_prompt = if prompt.contains("[ONE-FOR-ALL SHARED KNOWLEDGE]") {
            prompt.clone()
        } else {
            self.wrap_with_one_for_all(&session, prompt.clone()).await
        };
        // Re-read the persisted flag so a Party Mode toggle applies to retries/failovers too.
        let party_mode = self
            .ledger
            .get_session(session_id)
            .ok()
            .flatten()
            .map_or(session.party_mode, |s| s.party_mode);
        session.party_mode = party_mode;
        let adapter_prompt =
            if !attachments.is_empty() && !adapter_prompt.contains(ATTACHMENTS_PROMPT_MARKER) {
                append_attachments_block(adapter_prompt, &attachments)
            } else {
                adapter_prompt
            };
        let adapter_prompt = apply_party_mode(party_mode, adapter_prompt);
        let req = AdapterRunRequest {
            session_id,
            workspace_path: session.workspace_path.clone(),
            prompt: adapter_prompt,
            model: session.model.clone(),
            resume_token,
            attachments: attachments.clone(),
            extra_env: Vec::new(),
        };
        #[cfg(test)]
        self.last_adapter_requests.lock().push(req.clone());

        let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
        let broker = Arc::new(InteractionBroker::new(session_id, tx.clone()));
        let broker_for_adapter = broker.clone();
        let adapter_handle = tokio::spawn(async move {
            adapter
                .run_turn_interactive(req, tx, Some(broker_for_adapter))
                .await
        });
        let mut adapter_guard = AbortOnDrop::new(adapter_handle.abort_handle());

        let turn_started = Instant::now();
        let mut tool_starts: HashMap<String, VecDeque<Instant>> = HashMap::new();
        let mut thought_buf = String::new();
        let mut text_buf = String::new();
        let mut saw_any_assistant_text = false;
        let mut saw_terminal = false;

        while let Some(ev) = rx.recv().await {
            if self.is_shutdown() || self.closed_sessions.lock().contains(&session_id) {
                return;
            }

            match ev {
                AgentEvent::ThoughtDelta(delta) => {
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    if !delta.is_empty() {
                        let _ = self.events_tx.send(DaemonEvent::MessageDelta {
                            session_id,
                            role: ChatRole::Thought,
                            delta: delta.clone(),
                        });
                        thought_buf.push_str(&delta);
                    }
                }
                AgentEvent::TextDelta(delta) => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    if !delta.is_empty() {
                        let _ = self.events_tx.send(DaemonEvent::MessageDelta {
                            session_id,
                            role: ChatRole::Assistant,
                            delta: delta.clone(),
                        });
                        text_buf.push_str(&delta);
                    }
                }
                AgentEvent::ToolCall { name, args } => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    tool_starts
                        .entry(name.clone())
                        .or_default()
                        .push_back(Instant::now());
                    let content = serde_json::to_string_pretty(&args).unwrap_or_default();
                    let _ = self.append_and_emit_message(
                        session_id,
                        ChatRole::ToolCall,
                        content,
                        Some(name),
                        Some(args),
                    );
                }
                AgentEvent::ToolResult {
                    name,
                    output,
                    is_error,
                    duration_ms,
                } => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    let measured_ms = tool_starts
                        .get_mut(&name)
                        .and_then(|q| q.pop_front())
                        .map(|started| started.elapsed().as_millis() as u64);
                    let resolved_ms = duration_ms.or(measured_ms);
                    let capped_output = Self::cap_tool_output(&output, 32 * 1024);
                    let mut meta = serde_json::Map::new();
                    meta.insert("is_error".to_string(), serde_json::json!(is_error));
                    if let Some(ms) = resolved_ms {
                        meta.insert("duration_ms".to_string(), serde_json::json!(ms));
                    }
                    let _ = self.append_and_emit_message(
                        session_id,
                        ChatRole::ToolResult,
                        capped_output,
                        Some(name),
                        Some(serde_json::Value::Object(meta)),
                    );
                }
                AgentEvent::PlanUpdated { steps } => {
                    if session.plan != steps {
                        self.merge_latest_user_fields(&mut session);
                        session.plan = steps.clone();
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self
                            .events_tx
                            .send(DaemonEvent::PlanUpdated { session_id, steps });
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                    }
                }
                AgentEvent::InteractionRequested { interaction } => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    self.pending_interactions
                        .lock()
                        .insert(session_id, (interaction.clone(), broker.clone()));
                    let meta = serde_json::json!({
                        "request_id": interaction.request_id,
                        "detail": interaction.detail,
                        "options": interaction.options,
                        "allow_free_text": interaction.allow_free_text,
                    });
                    let _ = self.append_and_emit_message(
                        session_id,
                        ChatRole::ApprovalRequest,
                        interaction.prompt.clone(),
                        None,
                        Some(meta),
                    );
                    self.merge_latest_user_fields(&mut session);
                    session.state = AgentState::Blocked {
                        kind: interaction.kind.clone(),
                        message: Some(interaction.prompt.clone()),
                        resume_at: None,
                    };
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    let _ = self
                        .events_tx
                        .send(DaemonEvent::InteractionRequested { interaction });
                }
                AgentEvent::SessionToken(tok) => {
                    let target_unchanged = self
                        .ledger
                        .get_session(session_id)
                        .ok()
                        .flatten()
                        .is_none_or(|latest| {
                            latest.agent == turn_agent && latest.model == turn_model
                        });
                    if target_unchanged {
                        self.resume_tokens.lock().insert(session_id, tok);
                    }
                }
                AgentEvent::Usage(usage) => {
                    self.merge_latest_user_fields(&mut session);
                    session.telemetry.input_tokens = session
                        .telemetry
                        .input_tokens
                        .saturating_add(usage.input_tokens);
                    session.telemetry.output_tokens = session
                        .telemetry
                        .output_tokens
                        .saturating_add(usage.output_tokens);
                    session.telemetry.context_used = usage.context_used;
                    if usage.context_limit > 0 {
                        session.telemetry.context_limit = usage.context_limit;
                    }
                    session.telemetry.estimated_cost_usd += usage.estimated_cost_usd;
                    if usage.quota_remaining_pct.is_some() {
                        session.telemetry.quota_remaining_pct = usage.quota_remaining_pct;
                    }
                    if usage.rate_limit_resets_at.is_some() {
                        session.telemetry.rate_limit_resets_at = usage.rate_limit_resets_at;
                    }
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.events_tx.send(DaemonEvent::TelemetryUpdated {
                        session_id,
                        telemetry: session.telemetry.clone(),
                    });
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                }
                AgentEvent::StateChanged(new_state) => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    if let AgentState::Blocked { ref message, .. } = new_state {
                        saw_terminal = true;
                        if let Some(m) = message.as_ref().filter(|s| !s.trim().is_empty()) {
                            let _ = self.append_and_emit_message(
                                session_id,
                                ChatRole::ApprovalRequest,
                                m.clone(),
                                None,
                                None,
                            );
                        }
                    }
                    self.merge_latest_user_fields(&mut session);
                    session.state = new_state;
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    if saw_terminal {
                        break;
                    }
                }
                AgentEvent::RateLimitHit {
                    message,
                    retry_after_secs,
                } => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    saw_terminal = true;
                    self.handle_rate_limit_or_failure(
                        &mut session,
                        &prompt,
                        &attachments,
                        &message,
                        retry_after_secs,
                        failover_depth,
                    )
                    .await;
                    break;
                }
                AgentEvent::Failed(err_msg) => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    saw_terminal = true;
                    if is_usage_limit_error(&err_msg) {
                        self.handle_rate_limit_or_failure(
                            &mut session,
                            &prompt,
                            &attachments,
                            &err_msg,
                            None,
                            failover_depth,
                        )
                        .await;
                    } else if self
                        .try_auto_failover_provider(
                            &mut session,
                            &prompt,
                            &attachments,
                            &err_msg,
                            failover_depth,
                        )
                        .await
                    {
                        return;
                    } else {
                        self.merge_latest_user_fields(&mut session);
                        session.state = AgentState::Error {
                            message: err_msg.clone(),
                        };
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::System,
                            format!("Turn failed: {err_msg}"),
                            None,
                            None,
                        );
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                        self.sync_swarm_worker_state(session_id, WorkerState::Failed);
                    }
                    break;
                }
                AgentEvent::Completed { summary } => {
                    let turn_duration_ms = turn_started.elapsed().as_millis() as u64;
                    let turn_meta = serde_json::json!({ "turn_duration_ms": turn_duration_ms });
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    let flushed_text = self.flush_text_buf_with_meta(
                        session_id,
                        &mut text_buf,
                        &mut saw_any_assistant_text,
                        Some(turn_meta.clone()),
                    );
                    if !saw_any_assistant_text
                        && let Some(ref sum) = summary
                        && !sum.trim().is_empty()
                    {
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::Assistant,
                            sum.clone(),
                            None,
                            Some(turn_meta.clone()),
                        );
                    } else if !flushed_text {
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::System,
                            String::new(),
                            None,
                            Some(serde_json::json!({
                                "kind": "turn_duration",
                                "turn_duration_ms": turn_duration_ms,
                            })),
                        );
                    }
                    saw_terminal = true;

                    if force_continue_depth < 5
                        && self.has_enabled_plugins_for(OverlayHookPoint::SessionBeforeStop)
                    {
                        let stop_ctx = OverlayContext {
                            hook_point: OverlayHookPoint::SessionBeforeStop,
                            session_id: Some(session_id),
                            workspace_path: Some(session.workspace_path.clone()),
                            payload: serde_json::json!({
                                "terminationReason": "NO_TOOL_CALL",
                                "error": "",
                                "summary": summary,
                            }),
                        };
                        let outcome = self.overlays.execute(stop_ctx).await;
                        if let OverlayVerdict::ForceContinue { reason, inject } = outcome.verdict {
                            let next_prompt = inject
                                .as_ref()
                                .and_then(|v| {
                                    v.as_str().map(ToString::to_string).or_else(|| {
                                        v.get("prompt")
                                            .and_then(|p| p.as_str())
                                            .map(ToString::to_string)
                                    })
                                })
                                .unwrap_or_else(|| {
                                    if reason.trim().is_empty() {
                                        prompt.clone()
                                    } else {
                                        format!("{prompt}\n\n[Continue]: {reason}")
                                    }
                                });
                            let _ = self.append_and_emit_message(
                                session_id,
                                ChatRole::System,
                                format!("Overlay requested continue: {reason}"),
                                None,
                                None,
                            );
                            self.merge_latest_user_fields(&mut session);
                            self.spawn_gui_turn(
                                session,
                                next_prompt,
                                attachments.clone(),
                                failover_depth,
                                force_continue_depth + 1,
                                false,
                            );
                            return;
                        }
                    }

                    let _ = self.ledger.clear_retry(session_id);
                    self.pending_retries.lock().remove(&session_id);
                    self.retry_attempts.lock().remove(&session_id);
                    self.merge_latest_user_fields(&mut session);
                    session.state = AgentState::Done { summary };
                    session.telemetry.rate_limit_resets_at = None;
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    self.sync_swarm_worker_state(session_id, WorkerState::Verified);
                    break;
                }
            }
        }

        self.flush_thought_buf(session_id, &mut thought_buf);
        self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
        self.clear_pending_interaction_for_broker(session_id, &broker);

        adapter_guard.disarm();
        let adapter_res = adapter_handle.await;
        if !saw_terminal {
            match adapter_res {
                Ok(Ok(())) => {
                    if matches!(session.state, AgentState::Working { .. }) {
                        let _ = self.ledger.clear_retry(session_id);
                        self.pending_retries.lock().remove(&session_id);
                        self.retry_attempts.lock().remove(&session_id);
                        self.merge_latest_user_fields(&mut session);
                        session.state = AgentState::Done { summary: None };
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                        self.sync_swarm_worker_state(session_id, WorkerState::Verified);
                    }
                }
                Ok(Err(err)) => {
                    let err_msg = err.to_string();
                    if is_usage_limit_error(&err_msg) {
                        self.handle_rate_limit_or_failure(
                            &mut session,
                            &prompt,
                            &attachments,
                            &err_msg,
                            None,
                            failover_depth,
                        )
                        .await;
                    } else if self
                        .try_auto_failover_provider(
                            &mut session,
                            &prompt,
                            &attachments,
                            &err_msg,
                            failover_depth,
                        )
                        .await
                    {
                        return;
                    } else {
                        self.merge_latest_user_fields(&mut session);
                        session.state = AgentState::Error {
                            message: err_msg.clone(),
                        };
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::System,
                            format!("Adapter error: {err_msg}"),
                            None,
                            None,
                        );
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                        self.sync_swarm_worker_state(session_id, WorkerState::Failed);
                    }
                }
                Err(join_err) => {
                    if !join_err.is_cancelled() {
                        let err_msg = format!("adapter task panicked: {join_err}");
                        self.merge_latest_user_fields(&mut session);
                        session.state = AgentState::Error {
                            message: err_msg.clone(),
                        };
                        session.updated_at = Utc::now();
                        let _ = self.ledger.upsert_session(&session);
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::System,
                            err_msg,
                            None,
                            None,
                        );
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                            session: session.clone(),
                        });
                        self.sync_swarm_worker_state(session_id, WorkerState::Failed);
                    }
                }
            }
        }

        if !self.is_shutdown() && !self.closed_sessions.lock().contains(&session_id) {
            self.report_worker_status_to_parent(&session);
        }
    }

    async fn handle_rate_limit_or_failure(
        self: &Arc<Self>,
        session: &mut SessionInfo,
        prompt: &str,
        attachments: &[ChatAttachment],
        message: &str,
        retry_after_secs: Option<f64>,
        failover_depth: u32,
    ) {
        let session_id = session.id;
        let now = Utc::now();

        let eval_err = match retry_after_secs {
            Some(secs) if parse_retry_after_seconds(message, now).is_none() => {
                format!("{message}; Retry-After: {secs}s")
            }
            _ => message.to_string(),
        };

        if is_usage_limit_error(&eval_err) {
            let reset_at = retry_after_secs
                .or_else(|| parse_retry_after_seconds(&eval_err, now))
                .map(|secs| now + chrono::Duration::milliseconds((secs.max(1.0) * 1000.0) as i64));
            let window = ProviderUsageWindow {
                id: format!("{}-rate-limit", session.agent.as_str()),
                group: "Account".to_string(),
                window: "5h".to_string(),
                remaining_pct: 0.0,
                reset_at,
            };
            self.observed_provider_usage
                .lock()
                .insert(session.agent, vec![window]);
        }

        let prev_attempts = self
            .retry_attempts
            .lock()
            .get(&session_id)
            .copied()
            .unwrap_or(0);
        let decision = evaluate_failure(
            &session.quota_policy,
            &eval_err,
            prev_attempts,
            now,
            &self.quota_config,
        );

        match decision {
            RetryDecision::RetryAfter {
                wait_secs,
                attempt,
                resume_at,
            } => {
                let reason = format!(
                    "Rate/usage limit hit (attempt {attempt}/{}): retry in {wait_secs:.2}s — {message}",
                    self.quota_config.max_attempts
                );
                self.retry_attempts.lock().insert(session_id, attempt);
                self.pending_retries.lock().insert(
                    session_id,
                    PendingRetryState {
                        prompt: prompt.to_string(),
                        attachments: attachments.to_vec(),
                        attempt,
                    },
                );
                if let Err(err) = self
                    .ledger
                    .schedule_retry(session_id, attempt, resume_at, &reason)
                {
                    tracing::warn!(%session_id, "failed scheduling quota retry in ledger: {err}");
                }
                self.merge_latest_user_fields(session);
                session.state = AgentState::Blocked {
                    kind: BlockedKind::QuotaLimit,
                    message: Some(message.to_string()),
                    resume_at: Some(resume_at),
                };
                session.telemetry.rate_limit_resets_at = Some(resume_at);
                session.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(session);
                let _ = self.append_and_emit_message(
                    session_id,
                    ChatRole::System,
                    reason.clone(),
                    None,
                    None,
                );
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
                let _ = self.events_tx.send(DaemonEvent::QuotaRetryScheduled {
                    session_id,
                    attempt,
                    max_attempts: self.quota_config.max_attempts,
                    resume_at,
                    reason,
                });
            }

            RetryDecision::Failover { target, reason } => {
                self.merge_latest_user_fields(session);
                if failover_depth >= 2 {
                    session.state = AgentState::Error {
                        message: format!("failover loop stopped: {message}"),
                    };
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(session);
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    return;
                }
                session.state = AgentState::Blocked {
                    kind: BlockedKind::QuotaLimit,
                    message: Some(message.to_string()),
                    resume_at: None,
                };
                let messages = self.ledger.list_messages(session_id).unwrap_or_default();
                let packet =
                    build_handoff_packet(session, &messages, target, None, Some(reason.clone()));
                let old_agent = session.agent;
                self.resume_tokens.lock().remove(&session_id);
                session.agent = target;
                session.model = None;
                session.label = rewrite_agent_suffix_in_label(&session.label, old_agent, target);
                session.state = AgentState::Working {
                    progress: None,
                    message: Some(format!("Failed over to {}", target.as_str())),
                };
                session.telemetry.rate_limit_resets_at = None;
                session.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(session);
                self.sync_swarm_worker_agent_and_state(
                    session_id,
                    target,
                    None,
                    WorkerState::Running,
                );
                let _ = self.append_and_emit_message(
                    session_id,
                    ChatRole::System,
                    packet.render_markdown(),
                    None,
                    None,
                );
                let _ = self.events_tx.send(DaemonEvent::HandoffCompleted {
                    session_id,
                    packet: packet.clone(),
                });
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });

                let next_prompt = format!("{prompt}\n\n{}", packet.render_markdown());
                self.spawn_gui_turn(
                    session.clone(),
                    next_prompt,
                    attachments.to_vec(),
                    failover_depth + 1,
                    0,
                    false,
                );
            }

            RetryDecision::Deferred { resume_at, reason } => {
                self.pending_retries.lock().insert(
                    session_id,
                    PendingRetryState {
                        prompt: prompt.to_string(),
                        attachments: attachments.to_vec(),
                        attempt: prev_attempts,
                    },
                );
                if let Err(err) =
                    self.ledger
                        .schedule_retry(session_id, prev_attempts, resume_at, &reason)
                {
                    tracing::warn!(%session_id, "failed scheduling deferred quota retry in ledger: {err}");
                }
                self.merge_latest_user_fields(session);
                session.state = AgentState::Blocked {
                    kind: BlockedKind::QuotaLimit,
                    message: Some(reason.clone()),
                    resume_at: Some(resume_at),
                };
                session.telemetry.rate_limit_resets_at = Some(resume_at);
                session.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(session);
                let _ =
                    self.append_and_emit_message(session_id, ChatRole::System, reason, None, None);
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
            }

            RetryDecision::Stop { reason } => {
                if self
                    .try_auto_failover_provider(
                        session,
                        prompt,
                        attachments,
                        message,
                        failover_depth,
                    )
                    .await
                {
                    return;
                }
                let _ = self.ledger.clear_retry(session_id);
                self.pending_retries.lock().remove(&session_id);
                self.retry_attempts.lock().remove(&session_id);
                self.merge_latest_user_fields(session);
                session.state = AgentState::Error {
                    message: format!("{message} ({reason})"),
                };
                session.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(session);
                let _ = self.append_and_emit_message(
                    session_id,
                    ChatRole::System,
                    format!("Stopped: {message} ({reason})"),
                    None,
                    None,
                );
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
                self.sync_swarm_worker_state(session_id, WorkerState::Failed);
            }
        }
    }

    async fn is_agent_healthy_for_dispatch(&self, agent: AgentKind, model: Option<&str>) -> bool {
        if agent == AgentKind::Mock {
            return self
                .check_provider_usage_guard(agent, model)
                .await
                .is_none();
        }
        if agent == AgentKind::Shell || self.adapters.get(agent).is_none() {
            return false;
        }
        let policy = self.current_model_policy();
        if policy.resolve_dispatch_model(agent, model).is_err() {
            return false;
        }
        if find_binary_in_path_async(agent.as_str()).await.is_none() {
            return false;
        }
        self.check_provider_usage_guard(agent, model)
            .await
            .is_none()
    }

    async fn find_healthy_fallback_agent(
        &self,
        failed: AgentKind,
        preferred: &[AgentKind],
    ) -> Option<AgentKind> {
        let defaults = [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
        ];
        let mut tried = HashSet::new();
        tried.insert(failed);
        for &candidate in preferred.iter().chain(defaults.iter()) {
            if !tried.insert(candidate) {
                continue;
            }
            if self.is_agent_healthy_for_dispatch(candidate, None).await {
                return Some(candidate);
            }
        }
        None
    }

    /// Automatically switches a failed/unavailable model or provider to another healthy
    /// installed provider (respecting usage-limit guardrails) and retries the turn.
    async fn try_auto_failover_provider(
        self: &Arc<Self>,
        session: &mut SessionInfo,
        prompt: &str,
        attachments: &[ChatAttachment],
        err_msg: &str,
        failover_depth: u32,
    ) -> bool {
        if failover_depth >= 3 || session.agent == AgentKind::Mock {
            return false;
        }
        let is_swarm_role = matches!(
            session.role,
            SessionRole::Worker | SessionRole::Orchestrator
        );
        if !is_swarm_role && !is_model_or_provider_unavailable_error(err_msg) {
            return false;
        }

        let old_agent = session.agent;
        let old_model = session.model.clone();
        let policy = self.current_model_policy();

        // 1) If a specific model failed or was disabled on an otherwise healthy provider,
        //    retry once with another enabled model on the same provider before switching providers.
        let same_provider_alt: Option<Option<String>> =
            if old_model.is_some() && !policy.is_provider_completely_disabled(old_agent) {
                if policy.has_disabled_models_for(old_agent) {
                    policy
                        .next_enabled_model_excluding(old_agent, old_model.as_deref())
                        .map(Some)
                } else {
                    Some(None)
                }
            } else {
                None
            };
        let is_disabled_err = err_msg.contains("disabled in Settings");
        if let Some(alt_model) = same_provider_alt
            && failover_depth == 0
            && (is_specific_model_error(err_msg) || is_disabled_err)
            && self
                .is_agent_healthy_for_dispatch(old_agent, alt_model.as_deref())
                .await
        {
            self.merge_latest_user_fields(session);
            self.resume_tokens.lock().remove(&session.id);
            session.model = alt_model.clone();
            let alt_display = alt_model.as_deref().unwrap_or("default model");
            session.state = AgentState::Working {
                progress: None,
                message: Some(format!(
                    "Model unavailable on {}; retrying with {alt_display}",
                    old_agent.display_name()
                )),
            };
            session.updated_at = Utc::now();
            let _ = self.ledger.upsert_session(session);
            self.sync_swarm_worker_agent_and_state(
                session.id,
                old_agent,
                alt_model.clone(),
                WorkerState::Running,
            );
            let _ = self.append_and_emit_message(
                session.id,
                ChatRole::System,
                format!(
                    "Model `{}` unavailable on {} ({}); automatically retrying with `{alt_display}`.",
                    old_model.as_deref().unwrap_or("default"),
                    old_agent.display_name(),
                    summarize_text(err_msg, 120)
                ),
                None,
                None,
            );
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });
            self.spawn_gui_turn(
                session.clone(),
                prompt.to_string(),
                attachments.to_vec(),
                failover_depth + 1,
                0,
                false,
            );
            return true;
        }

        // 2) Switch to the next healthy installed provider (never picking usage-limit-blocked
        //    or disabled-model agents).
        let preferred: Vec<AgentKind> = match &session.quota_policy {
            xqcode_proto::QuotaPolicy::FailoverModel { fallback } => vec![*fallback],
            _ => Vec::new(),
        };
        let Some(target) = self
            .find_healthy_fallback_agent(old_agent, &preferred)
            .await
        else {
            return false;
        };
        let target_model = policy.resolve_dispatch_model(target, None).ok().flatten();

        self.merge_latest_user_fields(session);
        self.resume_tokens.lock().remove(&session.id);
        let messages = self.ledger.list_messages(session.id).unwrap_or_default();
        let reason = format!(
            "{} unavailable: {}",
            old_agent.display_name(),
            summarize_text(err_msg, 120)
        );
        let packet = build_handoff_packet(
            session,
            &messages,
            target,
            target_model.clone(),
            Some(reason.clone()),
        );
        session.agent = target;
        session.model = target_model.clone();
        session.label = rewrite_agent_suffix_in_label(&session.label, old_agent, target);
        session.state = AgentState::Working {
            progress: None,
            message: Some(format!(
                "Auto-switched from {} to {}",
                old_agent.as_str(),
                target.as_str()
            )),
        };
        session.telemetry.rate_limit_resets_at = None;
        session.updated_at = Utc::now();
        let _ = self.ledger.upsert_session(session);
        self.sync_swarm_worker_agent_and_state(
            session.id,
            target,
            target_model,
            WorkerState::Running,
        );
        let _ = self.append_and_emit_message(
            session.id,
            ChatRole::System,
            format!(
                "Provider **{}** unavailable ({}); automatically switched to **{}**.",
                old_agent.display_name(),
                summarize_text(err_msg, 120),
                target.display_name()
            ),
            None,
            None,
        );
        let _ = self.events_tx.send(DaemonEvent::HandoffCompleted {
            session_id: session.id,
            packet,
        });
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });

        self.spawn_gui_turn(
            session.clone(),
            prompt.to_string(),
            attachments.to_vec(),
            failover_depth + 1,
            0,
            false,
        );
        true
    }

    async fn process_due_quota_retries(self: &Arc<Self>) {
        let due = match self.ledger.due_retries(Utc::now()) {
            Ok(items) => items,
            Err(err) => {
                tracing::warn!("failed querying due quota retries: {err}");
                return;
            }
        };

        for rec in due {
            let _ = self.ledger.clear_retry(rec.session_id);
            if self.closed_sessions.lock().contains(&rec.session_id) {
                self.pending_retries.lock().remove(&rec.session_id);
                continue;
            }

            let pending = self.pending_retries.lock().remove(&rec.session_id);
            let Ok(Some(mut session)) = self.ledger.get_session(rec.session_id) else {
                continue;
            };

            let latest_user_msg = if pending.is_none() {
                self.ledger
                    .list_messages(rec.session_id)
                    .ok()
                    .and_then(|msgs| msgs.into_iter().rev().find(|m| m.role == ChatRole::User))
            } else {
                None
            };

            let prompt = pending
                .as_ref()
                .map(|p| p.prompt.clone())
                .or_else(|| self.last_prompts.lock().get(&rec.session_id).cloned())
                .or_else(|| latest_user_msg.as_ref().map(|m| m.content.clone()));

            let Some(prompt) = prompt else {
                continue;
            };

            let attachments = pending
                .as_ref()
                .map(|p| p.attachments.clone())
                .or_else(|| self.last_attachments.lock().get(&rec.session_id).cloned())
                .or_else(|| latest_user_msg.map(|m| m.attachments))
                .unwrap_or_default();

            let attempt = pending.map(|p| p.attempt).unwrap_or(rec.attempt);
            self.retry_attempts.lock().insert(rec.session_id, attempt);
            session.state = AgentState::Working {
                progress: None,
                message: Some(format!("Auto-retrying (attempt {attempt})")),
            };
            session.telemetry.rate_limit_resets_at = None;
            session.updated_at = Utc::now();
            if self.ledger.upsert_session(&session).is_ok() {
                let _ = self.append_and_emit_message(
                    rec.session_id,
                    ChatRole::System,
                    format!("Auto-retrying prompt (attempt {attempt}): {}", rec.reason),
                    None,
                    None,
                );
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
                self.spawn_gui_turn(session, prompt, attachments, 0, 0, true);
            }
        }
    }

    fn clear_pending_interaction_for_broker(
        &self,
        session_id: SessionId,
        broker: &Arc<InteractionBroker>,
    ) {
        let removed_req_id = {
            let mut guard = self.pending_interactions.lock();
            if guard
                .get(&session_id)
                .is_some_and(|(_, b)| Arc::ptr_eq(b, broker))
            {
                guard.remove(&session_id).map(|(p, b)| {
                    b.cancel_all();
                    p.request_id
                })
            } else {
                None
            }
        };
        if let Some(request_id) = removed_req_id {
            let _ = self.events_tx.send(DaemonEvent::InteractionResolved {
                session_id,
                request_id,
            });
        }
    }

    async fn respond_interaction(
        self: &Arc<Self>,
        session_id: SessionId,
        request_id: String,
        option_id: Option<String>,
        approved: Option<bool>,
        text: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;

        let entry = {
            let mut guard = self.pending_interactions.lock();
            match guard.get(&session_id) {
                Some((pending, _)) if pending.request_id == request_id => guard.remove(&session_id),
                _ => None,
            }
        };

        let Some((pending, broker)) = entry else {
            return Err(RpcError::invalid(format!(
                "no pending interaction `{request_id}` for session {session_id}"
            )));
        };

        let chosen_label = option_id
            .as_deref()
            .and_then(|oid| {
                pending
                    .options
                    .iter()
                    .find(|o| o.id == oid)
                    .map(|o| o.label.clone())
            })
            .or_else(|| {
                text.as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
            })
            .or_else(|| {
                approved.map(|ok| {
                    if ok {
                        "Approved".to_string()
                    } else {
                        "Denied".to_string()
                    }
                })
            })
            .unwrap_or_else(|| "Cancelled".to_string());

        let delivered = broker.respond(
            &request_id,
            InteractionReply {
                option_id,
                approved,
                text,
            },
        );
        let _ = self.events_tx.send(DaemonEvent::InteractionResolved {
            session_id,
            request_id,
        });
        let _ = self.append_and_emit_message(
            session_id,
            ChatRole::System,
            format!("Selected: {chosen_label}"),
            None,
            None,
        );

        self.merge_latest_user_fields(&mut session);
        if matches!(session.state, AgentState::Blocked { .. }) {
            session.state = if delivered {
                AgentState::Working {
                    progress: None,
                    message: Some(format!("Resuming after `{chosen_label}`…")),
                }
            } else {
                AgentState::Idle
            };
        }
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });
        Ok(serde_json::to_value(session)?)
    }

    async fn approve_action(
        self: &Arc<Self>,
        session_id: SessionId,
        approved: bool,
        note: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let pending_req_id = self
            .pending_interactions
            .lock()
            .get(&session_id)
            .map(|(p, _)| p.request_id.clone());
        if let Some(req_id) = pending_req_id {
            return self
                .respond_interaction(session_id, req_id, None, Some(approved), note)
                .await;
        }
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;

        let was_quota_blocked = matches!(
            session.state,
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                ..
            }
        );

        let note_suffix = note
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|n| format!(": {n}"))
            .unwrap_or_default();

        let sys_text = if approved {
            format!("Action approved{note_suffix}")
        } else {
            format!("Action denied{note_suffix}")
        };
        self.append_and_emit_message(session_id, ChatRole::System, sys_text, None, None)?;

        if approved && was_quota_blocked {
            let _ = self.ledger.clear_retry(session_id);
            let pending = self.pending_retries.lock().remove(&session_id);
            if session.mode == SessionMode::Gui {
                let latest_user_msg = if pending.is_none() {
                    self.ledger
                        .list_messages(session_id)
                        .ok()
                        .and_then(|msgs| msgs.into_iter().rev().find(|m| m.role == ChatRole::User))
                } else {
                    None
                };
                let retry_prompt = pending
                    .as_ref()
                    .map(|p| p.prompt.clone())
                    .or_else(|| self.last_prompts.lock().get(&session_id).cloned())
                    .or_else(|| latest_user_msg.as_ref().map(|m| m.content.clone()));
                if let Some(retry_prompt) = retry_prompt {
                    let retry_attachments = pending
                        .as_ref()
                        .map(|p| p.attachments.clone())
                        .or_else(|| self.last_attachments.lock().get(&session_id).cloned())
                        .or_else(|| latest_user_msg.map(|m| m.attachments))
                        .unwrap_or_default();
                    session.state = AgentState::Working {
                        progress: None,
                        message: Some("Manually resumed from quota wait".to_string()),
                    };
                    session.telemetry.rate_limit_resets_at = None;
                    session.updated_at = Utc::now();
                    self.ledger.upsert_session(&session)?;
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                        session: session.clone(),
                    });
                    self.spawn_gui_turn(
                        session.clone(),
                        retry_prompt,
                        retry_attachments,
                        0,
                        0,
                        true,
                    );
                    return Ok(serde_json::to_value(session)?);
                }
            }
        }

        if !approved {
            let _ = self.ledger.clear_retry(session_id);
            self.pending_retries.lock().remove(&session_id);
        }

        if matches!(session.state, AgentState::Blocked { .. }) {
            session.state = AgentState::Idle;
        }
        session.telemetry.rate_limit_resets_at = None;
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });

        Ok(serde_json::to_value(session)?)
    }

    async fn kill_session(
        self: &Arc<Self>,
        session_id: SessionId,
    ) -> Result<serde_json::Value, RpcError> {
        if self.ledger.get_session(session_id)?.is_none() {
            return Err(RpcError::not_found(format!(
                "session {session_id} not found"
            )));
        }

        let all_sessions = self.ledger.list_sessions()?;
        let by_id: HashMap<SessionId, SessionInfo> =
            all_sessions.into_iter().map(|s| (s.id, s)).collect();

        let mut queue = VecDeque::new();
        let mut visited = HashSet::new();
        let mut killed = Vec::new();
        queue.push_back(session_id);

        while let Some(sid) = queue.pop_front() {
            if !visited.insert(sid) {
                continue;
            }
            let Some(session) = self.ledger.get_session(sid)? else {
                continue;
            };

            if let Some((pending, broker)) = self.pending_interactions.lock().remove(&sid) {
                broker.cancel_all();
                let _ = self.events_tx.send(DaemonEvent::InteractionResolved {
                    session_id: sid,
                    request_id: pending.request_id,
                });
            }
            if let Some((_, handle)) = self.active_turns.lock().remove(&sid) {
                handle.abort();
            }
            let _ = self.ledger.clear_retry(sid);
            self.pending_retries.lock().remove(&sid);
            self.retry_attempts.lock().remove(&sid);
            self.last_prompts.lock().remove(&sid);
            self.last_attachments.lock().remove(&sid);
            self.resume_tokens.lock().remove(&sid);
            self.closed_sessions.lock().insert(sid);

            let pty = self.pty.clone();
            let att_dir = self.attachments_dir.clone();
            let killed_pty = tokio::task::spawn_blocking(move || {
                let killed = pty.kill(sid);
                if let Err(err) = delete_session_attachments(&att_dir, sid) {
                    tracing::warn!(
                        session_id = %sid,
                        "failed deleting session attachments on kill: {err}"
                    );
                }
                killed
            })
            .await
            .map_err(|err| RpcError::internal(err.to_string()))?
            .map_err(|err| RpcError::internal(err.to_string()))?;

            // Clean up isolated swarm git worktree (if any) before removing the session so
            // closing an orchestrator/worker leaves zero orphaned worktrees.
            if session.worktree_branch.is_some()
                && let Ok(swarms) = self.ledger.list_swarms()
            {
                let wt_mgr = WorktreeManager::new();
                for swarm in swarms {
                    for worker in swarm.workers {
                        if worker.session_id == Some(sid)
                            && let (Some(wt_path), Some(branch)) =
                                (worker.worktree_path, worker.branch)
                        {
                            let repo = PathBuf::from(&swarm.workspace_path);
                            let handle = xqcode_core::WorktreeHandle {
                                path: PathBuf::from(wt_path),
                                branch,
                            };
                            let _ = wt_mgr.remove_worktree(&repo, &handle).await;
                        }
                    }
                }
            }

            // Permanently remove the closed session from SQLite so it never reappears on relaunch.
            self.ledger.delete_session(sid)?;

            // Prune `sid` from any surviving parent's `children` list.
            if let Some(parent_id) = session.parent_id
                && !visited.contains(&parent_id)
                && let Ok(Some(mut parent)) = self.ledger.get_session(parent_id)
                && parent.children.contains(&sid)
            {
                parent.children.retain(|c| *c != sid);
                parent.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(&parent);
                let _ = self
                    .events_tx
                    .send(DaemonEvent::SessionUpdated { session: parent });
            }

            if !killed_pty {
                let _ = self.events_tx.send(DaemonEvent::SessionClosed {
                    session_id: sid,
                    exit_code: None,
                });
            }

            killed.push(sid);

            // Cascade to children marked `die_with_parent`.
            for child_id in &session.children {
                if by_id
                    .get(child_id)
                    .is_some_and(|child| child.die_with_parent)
                {
                    queue.push_back(*child_id);
                }
            }
            for candidate in by_id.values() {
                if candidate.parent_id == Some(sid) && candidate.die_with_parent {
                    queue.push_back(candidate.id);
                }
            }
        }

        Ok(serde_json::json!({ "killed": killed }))
    }

    async fn handoff_session(
        self: &Arc<Self>,
        session_id: SessionId,
        target_agent: AgentKind,
        target_model: Option<String>,
        reason: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;
        let policy = self.current_model_policy();
        let resolved_target_model =
            if target_agent != AgentKind::Shell && target_agent != AgentKind::Mock {
                policy
                    .resolve_dispatch_model(target_agent, target_model.as_deref())
                    .map_err(RpcError::invalid)?
            } else {
                target_model.clone()
            };
        let messages = self.ledger.list_messages(session_id)?;

        let packet = build_handoff_packet(
            &session,
            &messages,
            target_agent,
            resolved_target_model.clone(),
            reason,
        );

        let prev_agent = session.agent;
        session.agent = target_agent;
        if resolved_target_model.is_some() || target_agent != prev_agent {
            session.model = resolved_target_model;
        }
        if matches!(
            session.state,
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                ..
            } | AgentState::Error { .. }
        ) {
            session.state = AgentState::Idle;
        }
        session.telemetry.rate_limit_resets_at = None;
        session.updated_at = Utc::now();

        let _ = self.ledger.clear_retry(session_id);
        self.pending_retries.lock().remove(&session_id);
        self.retry_attempts.lock().remove(&session_id);
        if target_agent != prev_agent {
            self.resume_tokens.lock().remove(&session_id);
        }

        self.ledger.upsert_session(&session)?;
        self.append_and_emit_message(
            session_id,
            ChatRole::System,
            packet.render_markdown(),
            None,
            None,
        )?;
        let _ = self.events_tx.send(DaemonEvent::HandoffCompleted {
            session_id,
            packet: packet.clone(),
        });
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });

        Ok(serde_json::to_value(packet)?)
    }

    async fn start_swarm(
        self: &Arc<Self>,
        mission: String,
        workspace_path: String,
        pattern: SwarmPattern,
        agents: Vec<AgentKind>,
    ) -> Result<serde_json::Value, RpcError> {
        let ws = self.resolve_workspace(&workspace_path);
        let ws_str = ws.display().to_string();

        let planned_workers = match &pattern {
            SwarmPattern::ParallelFanOut => {
                if agents.is_empty() {
                    3
                } else {
                    agents.len()
                }
            }
            SwarmPattern::TournamentBestOfN { versions } => (*versions).max(1),
            SwarmPattern::AdversarialRatFuzz { seeds } => (*seeds).max(1),
            SwarmPattern::CrossModelRedTeam => {
                let pool_len = if agents.is_empty() { 3 } else { agents.len() };
                pool_len.max(2)
            }
        };
        if planned_workers > MAX_SWARM_WORKERS {
            return Err(RpcError::invalid(format!(
                "swarm worker count {planned_workers} exceeds maximum allowed ({MAX_SWARM_WORKERS})"
            )));
        }

        let worker_templates = plan_swarm_workers(&mission, &pattern, &agents);
        let requested_workers = worker_templates.len().max(1);

        let policy = self.current_model_policy();
        let mut checked_agents = HashSet::new();
        for tpl in &worker_templates {
            if checked_agents.insert(tpl.1) {
                if tpl.1 != AgentKind::Mock {
                    policy
                        .resolve_dispatch_model(tpl.1, None)
                        .map_err(RpcError::invalid)?;
                }
                if let Some((reason, _)) = self.check_provider_usage_guard(tpl.1, None).await {
                    return Err(RpcError::invalid(reason));
                }
            }
        }

        if self.has_enabled_plugins_for(OverlayHookPoint::SwarmBeforeSpawn) {
            let ctx = OverlayContext {
                hook_point: OverlayHookPoint::SwarmBeforeSpawn,
                session_id: None,
                workspace_path: Some(ws_str.clone()),
                payload: serde_json::json!({
                    "mission": mission,
                    "pattern": pattern,
                    "requested_workers": requested_workers,
                    "agents": agents,
                }),
            };
            let outcome = self.overlays.execute(ctx).await;
            if let OverlayVerdict::Deny { reason } = outcome.verdict {
                return Err(RpcError::forbidden(reason));
            }
        }

        let has_online_remote = self.ledger.list_remotes()?.into_iter().any(|r| r.online);
        let current_burn: f64 = self
            .ledger
            .list_sessions()?
            .iter()
            .map(|s| s.telemetry.estimated_cost_usd)
            .sum();

        let max_running =
            match self
                .governor
                .evaluate(requested_workers, current_burn, has_online_remote)
            {
                GovernorDecision::PauseBudget { reason } => return Err(RpcError::quota(reason)),
                GovernorDecision::Proceed { max_parallel }
                | GovernorDecision::Throttle { max_parallel, .. } => max_parallel,
                GovernorDecision::OffloadRemote { .. } => requested_workers,
            };

        let swarm_id = new_id();
        let wt_mgr = WorktreeManager::new();
        let (base_commit, is_git_repo) = match wt_mgr.current_head(&ws).await {
            Ok(head) => (head, true),
            Err(_) => ("no-git".to_string(), false),
        };

        let now = Utc::now();
        let ofa_config = self.ledger.get_one_for_all_config().unwrap_or_default();
        let mut workers = Vec::with_capacity(worker_templates.len());
        let mut turns_to_spawn: Vec<(SessionInfo, String)> = Vec::new();
        for (idx, (role, agent, worker_prompt)) in worker_templates.into_iter().enumerate() {
            let mut worktree_path = None;
            let mut branch = None;
            if is_git_repo {
                let worker_name = format!("{role}-{idx}");
                match wt_mgr
                    .create_worker_worktree(&ws, swarm_id, &worker_name)
                    .await
                {
                    Ok(handle) => {
                        worktree_path = Some(handle.path.display().to_string());
                        branch = Some(handle.branch);
                    }
                    Err(err) => {
                        tracing::warn!(%swarm_id, role = %role, "skipping worktree creation: {err}");
                    }
                }
            }

            let worker_ws = worktree_path.clone().unwrap_or_else(|| ws_str.clone());
            let is_runnable = agent == AgentKind::Mock
                || (self.adapters.get(agent).is_some()
                    && find_binary_in_path_async(agent.as_str()).await.is_some());

            let (state, session_state, failure_reason) = if idx >= max_running {
                (WorkerState::Queued, AgentState::Idle, None)
            } else if is_runnable {
                (
                    WorkerState::Running,
                    AgentState::Working {
                        progress: None,
                        message: Some(format!("Running swarm worker {role}")),
                    },
                    None,
                )
            } else {
                let reason = format!(
                    "agent `{}` is not installed on PATH; skipping swarm worker spawn",
                    agent.as_str()
                );
                tracing::warn!(%swarm_id, role = %role, "{reason}");
                (
                    WorkerState::Failed,
                    AgentState::Error {
                        message: reason.clone(),
                    },
                    Some(reason),
                )
            };

            let worker_model = if agent == AgentKind::Mock {
                None
            } else {
                policy.resolve_dispatch_model(agent, None).ok().flatten()
            };
            let sess_id = new_id();
            let sess = SessionInfo {
                id: sess_id,
                label: format!("swarm: {} ({})", agent.as_str(), idx + 1),
                workspace_path: worker_ws.clone(),
                host: self.config.host_name.clone(),
                mode: SessionMode::Gui,
                agent,
                model: worker_model.clone(),
                state: session_state,
                role: SessionRole::Worker,
                knowledge_mode: ofa_config.mode_for_agent(agent),
                party_mode: false,
                task_summary: Some(summarize_text(&worker_prompt, 120)),
                meeting_orchestrator_id: None,
                parent_id: None,
                children: Vec::new(),
                die_with_parent: false,
                worktree_branch: branch.clone(),
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                telemetry: UsageTelemetry::default(),
                cwd: Some(worker_ws),
                resume_command: None,
                plan: Vec::new(),
                created_at: now,
                updated_at: now,
            };

            self.ledger.upsert_session(&sess)?;
            let _ = self.events_tx.send(DaemonEvent::SessionCreated {
                session: sess.clone(),
            });

            if let Some(reason) = failure_reason {
                let _ = self.append_and_emit_message(
                    sess_id,
                    ChatRole::System,
                    reason,
                    None,
                    Some(serde_json::json!({
                        "swarm_id": swarm_id,
                        "role": role,
                    })),
                );
            } else if state == WorkerState::Running {
                let _ = self.append_and_emit_message(
                    sess_id,
                    ChatRole::User,
                    worker_prompt.clone(),
                    None,
                    Some(serde_json::json!({
                        "swarm_id": swarm_id,
                        "role": role,
                    })),
                );
                self.last_prompts
                    .lock()
                    .insert(sess_id, worker_prompt.clone());
                self.last_attachments.lock().remove(&sess_id);
                turns_to_spawn.push((sess, worker_prompt.clone()));
            }

            workers.push(WorkerSpec {
                id: new_id(),
                role,
                agent,
                model: None,
                prompt: worker_prompt,
                owned_paths: Vec::new(),
                worktree_path,
                branch,
                state,
                session_id: Some(sess_id),
                score: None,
            });
        }

        let swarm = SwarmRun {
            id: swarm_id,
            mission,
            workspace_path: ws_str,
            base_commit,
            pattern,
            workers,
            created_at: now,
            updated_at: now,
        };

        self.ledger.upsert_swarm(&swarm)?;
        let _ = self.events_tx.send(DaemonEvent::SwarmUpdated {
            swarm: swarm.clone(),
        });

        for (sess, worker_prompt) in turns_to_spawn {
            self.spawn_gui_turn(sess, worker_prompt, Vec::new(), 0, 0, false);
        }

        Ok(serde_json::to_value(swarm)?)
    }

    async fn start_orchestrated_swarm(
        self: &Arc<Self>,
        mission: String,
        workspace_path: String,
        root_agent: AgentKind,
        root_model: Option<String>,
        worker_agents: Vec<AgentKind>,
        pattern: SwarmPattern,
    ) -> Result<serde_json::Value, RpcError> {
        let mission = mission.trim().to_string();
        if mission.is_empty() {
            return Err(RpcError::invalid(
                "orchestrated swarm mission cannot be empty".to_string(),
            ));
        }
        if worker_agents.is_empty() {
            return Err(RpcError::invalid(
                "worker_agents must contain at least one worker agent".to_string(),
            ));
        }
        if worker_agents.len() > MAX_SWARM_WORKERS {
            return Err(RpcError::invalid(format!(
                "worker_agents count {} exceeds maximum allowed ({MAX_SWARM_WORKERS})",
                worker_agents.len()
            )));
        }

        let worker_plans = plan_orchestrated_workers(&mission, &pattern, &worker_agents);
        if worker_plans.len() > MAX_SWARM_WORKERS {
            return Err(RpcError::invalid(format!(
                "planned swarm worker count {} exceeds maximum allowed ({MAX_SWARM_WORKERS})",
                worker_plans.len()
            )));
        }

        let is_mock_swarm =
            root_agent == AgentKind::Mock && worker_agents.iter().all(|a| *a == AgentKind::Mock);

        // Resolve healthy providers, automatically switching unavailable, disabled-model, or
        // usage-limit-blocked models/providers to another healthy enabled model/provider.
        let policy = self.current_model_policy();
        let mut resolved_root_agent = root_agent;
        let mut resolved_root_model = root_model.clone();
        let mut root_switch_note: Option<String> = None;

        if is_mock_swarm {
            if let Some((reason, _)) = self
                .check_provider_usage_guard(root_agent, root_model.as_deref())
                .await
            {
                return Err(RpcError::invalid(reason));
            }
        } else {
            // First check if the requested model is disabled on an otherwise enabled provider;
            // if so, switch cleanly to an enabled model on the same provider before failing over.
            match policy.resolve_dispatch_model(resolved_root_agent, resolved_root_model.as_deref())
            {
                Ok(clean_model) => {
                    resolved_root_model = clean_model;
                }
                Err(disabled_reason) => {
                    if !policy.is_provider_completely_disabled(resolved_root_agent)
                        && let Ok(alt_model) =
                            policy.resolve_dispatch_model(resolved_root_agent, None)
                    {
                        root_switch_note = Some(format!(
                            "{disabled_reason} Automatically switched orchestrator to enabled model `{}`.",
                            alt_model.as_deref().unwrap_or("default")
                        ));
                        resolved_root_model = alt_model;
                    }
                }
            }

            if !self
                .is_agent_healthy_for_dispatch(resolved_root_agent, resolved_root_model.as_deref())
                .await
            {
                let guard_reason = match policy
                    .resolve_dispatch_model(resolved_root_agent, resolved_root_model.as_deref())
                {
                    Err(reason) => reason,
                    Ok(_) => self
                        .check_provider_usage_guard(
                            resolved_root_agent,
                            resolved_root_model.as_deref(),
                        )
                        .await
                        .map(|(r, _)| r)
                        .unwrap_or_else(|| {
                            format!(
                                "provider `{}` CLI not installed",
                                resolved_root_agent.as_str()
                            )
                        }),
                };
                if let Some(fallback) = self
                    .find_healthy_fallback_agent(resolved_root_agent, &worker_agents)
                    .await
                {
                    let fallback_model =
                        policy.resolve_dispatch_model(fallback, None).ok().flatten();
                    root_switch_note = Some(format!(
                        "Preferred orchestrator **{}** unavailable ({guard_reason}); automatically switched to **{}**{}.",
                        resolved_root_agent.display_name(),
                        fallback.display_name(),
                        fallback_model
                            .as_deref()
                            .map(|m| format!(" (`{m}`)"))
                            .unwrap_or_default()
                    ));
                    resolved_root_agent = fallback;
                    resolved_root_model = fallback_model;
                } else {
                    return Err(RpcError::invalid(guard_reason));
                }
            }
        }

        let healthy_worker_pool: Vec<AgentKind> = if is_mock_swarm {
            worker_agents.clone()
        } else {
            let mut pool = Vec::new();
            let mut seen = HashSet::new();
            // Prioritize the orchestrator's own provider + requested worker agents + all other healthy providers.
            for &cand in std::iter::once(&resolved_root_agent)
                .chain(worker_agents.iter())
                .chain(
                    [
                        AgentKind::Agy,
                        AgentKind::Claude,
                        AgentKind::Codex,
                        AgentKind::Pi,
                        AgentKind::OpenCode,
                    ]
                    .iter(),
                )
            {
                if seen.insert(cand) && self.is_agent_healthy_for_dispatch(cand, None).await {
                    pool.push(cand);
                }
            }
            if pool.is_empty() {
                return Err(RpcError::invalid(
                    "No healthy/available coding agent providers found (all unavailable or blocked by usage limits)".to_string(),
                ));
            }
            pool
        };

        let target_worker_count = match pattern {
            SwarmPattern::TournamentBestOfN { versions } => versions.clamp(1, MAX_SWARM_WORKERS),
            SwarmPattern::AdversarialRatFuzz { seeds } => seeds.clamp(1, MAX_SWARM_WORKERS),
            SwarmPattern::CrossModelRedTeam => worker_agents.len().clamp(2, MAX_SWARM_WORKERS),
            SwarmPattern::ParallelFanOut => worker_agents.len().clamp(1, MAX_SWARM_WORKERS),
        };

        let ws = self.resolve_workspace(&workspace_path);
        let ws_str = ws.display().to_string();

        if self.has_enabled_plugins_for(OverlayHookPoint::SwarmBeforeSpawn) {
            let ctx = OverlayContext {
                hook_point: OverlayHookPoint::SwarmBeforeSpawn,
                session_id: None,
                workspace_path: Some(ws_str.clone()),
                payload: serde_json::json!({
                    "mission": mission,
                    "pattern": pattern,
                    "requested_workers": target_worker_count,
                    "root_agent": resolved_root_agent,
                    "worker_agents": healthy_worker_pool,
                }),
            };
            let outcome = self.overlays.execute(ctx).await;
            if let OverlayVerdict::Deny { reason } = outcome.verdict {
                return Err(RpcError::forbidden(reason));
            }
        }

        let has_online_remote = self.ledger.list_remotes()?.into_iter().any(|r| r.online);
        let current_burn: f64 = self
            .ledger
            .list_sessions()?
            .iter()
            .map(|s| s.telemetry.estimated_cost_usd)
            .sum();

        let max_running =
            match self
                .governor
                .evaluate(target_worker_count, current_burn, has_online_remote)
            {
                GovernorDecision::PauseBudget { reason } => return Err(RpcError::quota(reason)),
                GovernorDecision::Proceed { max_parallel }
                | GovernorDecision::Throttle { max_parallel, .. } => max_parallel,
                GovernorDecision::OffloadRemote { .. } => target_worker_count,
            };

        let swarm_id = new_id();
        let root_id = new_id();
        let now = Utc::now();
        let ofa_config = self.ledger.get_one_for_all_config().unwrap_or_default();

        // Synchronous deterministic path for Mock swarms (keeps unit tests instant & deterministic).
        if is_mock_swarm {
            let worker_plans = plan_orchestrated_workers(&mission, &pattern, &worker_agents);
            let root = SessionInfo {
                id: root_id,
                label: format!("Orchestrator · {}", summarize_text(&mission, 48)),
                workspace_path: ws_str.clone(),
                host: self.config.host_name.clone(),
                mode: SessionMode::Gui,
                agent: resolved_root_agent,
                model: resolved_root_model,
                state: AgentState::Idle,
                role: SessionRole::Orchestrator,
                knowledge_mode: ofa_config.mode_for_agent(resolved_root_agent),
                party_mode: false,
                task_summary: Some(mission.clone()),
                meeting_orchestrator_id: None,
                parent_id: None,
                children: Vec::new(),
                die_with_parent: false,
                worktree_branch: None,
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                telemetry: UsageTelemetry::default(),
                cwd: Some(ws_str.clone()),
                resume_command: None,
                plan: Vec::new(),
                created_at: now,
                updated_at: now,
            };
            self.ledger.upsert_session(&root)?;
            let _ = self.events_tx.send(DaemonEvent::SessionCreated {
                session: root.clone(),
            });

            let (updated_root, worker_sessions) = self
                .dispatch_orchestrated_workers(
                    swarm_id,
                    root,
                    &ws,
                    &mission,
                    &pattern,
                    worker_plans,
                    &healthy_worker_pool,
                    max_running,
                    None,
                )
                .await?;
            return Ok(serde_json::json!({
                "orchestrator": updated_root,
                "workers": worker_sessions,
            }));
        }

        // Live real-agent path: create Orchestrator immediately in Working state, stream its
        // planning turn (deciding models, decomposing concrete tasks, assigning file ownership),
        // then spawn child workers dynamically with automatic failover!
        let root_fallback = healthy_worker_pool
            .iter()
            .copied()
            .find(|a| *a != resolved_root_agent);
        let root = SessionInfo {
            id: root_id,
            label: format!("Orchestrator · {}", summarize_text(&mission, 48)),
            workspace_path: ws_str.clone(),
            host: self.config.host_name.clone(),
            mode: SessionMode::Gui,
            agent: resolved_root_agent,
            model: resolved_root_model.clone(),
            state: AgentState::Working {
                progress: Some(10),
                message: Some(format!(
                    "Orchestrator ({}) analyzing mission & assigning worker tasks…",
                    resolved_root_agent.display_name()
                )),
            },
            role: SessionRole::Orchestrator,
            knowledge_mode: ofa_config.mode_for_agent(resolved_root_agent),
            party_mode: false,
            task_summary: Some(mission.clone()),
            meeting_orchestrator_id: None,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: root_fallback
                .map(|fallback| xqcode_proto::QuotaPolicy::FailoverModel { fallback })
                .unwrap_or_default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(ws_str.clone()),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        self.ledger.upsert_session(&root)?;
        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: root.clone(),
        });
        let _ = self.append_and_emit_message(
            root_id,
            ChatRole::User,
            mission.clone(),
            None,
            Some(serde_json::json!({ "swarm_id": swarm_id })),
        );
        if let Some(note) = root_switch_note {
            let _ = self.append_and_emit_message(root_id, ChatRole::System, note, None, None);
        }

        let this = Arc::clone(self);
        let root_clone = root.clone();
        let ws_clone = ws.clone();
        let mission_clone = mission.clone();
        let pattern_clone = pattern.clone();
        let pool_clone = healthy_worker_pool.clone();
        tokio::spawn(async move {
            this.run_orchestrator_plan_and_dispatch(
                swarm_id,
                root_clone,
                ws_clone,
                mission_clone,
                pattern_clone,
                pool_clone,
                target_worker_count,
                max_running,
            )
            .await;
        });

        Ok(serde_json::json!({
            "orchestrator": root,
            "workers": Vec::<SessionInfo>::new(),
        }))
    }

    #[allow(clippy::too_many_arguments)]
    async fn run_orchestrator_plan_and_dispatch(
        self: &Arc<Self>,
        swarm_id: xqcode_proto::SwarmId,
        mut root: SessionInfo,
        ws: PathBuf,
        mission: String,
        pattern: SwarmPattern,
        healthy_pool: Vec<AgentKind>,
        target_worker_count: usize,
        max_running: usize,
    ) {
        let policy = self.current_model_policy();
        let workspace_overview = scan_workspace_overview(&ws, 60);
        let planning_prompt = build_orchestrator_planning_prompt(
            &mission,
            &ws.display().to_string(),
            &workspace_overview,
            &healthy_pool,
            target_worker_count,
            &pattern,
            &policy,
        );

        // Try planning on the chosen orchestrator agent; automatically fail over through the
        // healthy enabled pool if the preferred model/provider is unavailable or errors out.
        let mut plan_output: Option<String> = None;
        let mut plan_strategy: Option<String> = None;
        let mut candidates: Vec<(AgentKind, Option<String>)> = Vec::new();
        if let Ok(resolved_primary) =
            policy.resolve_dispatch_model(root.agent, root.model.as_deref())
        {
            candidates.push((root.agent, resolved_primary.clone()));
            if resolved_primary.is_some() {
                if policy.has_disabled_models_for(root.agent) {
                    if let Some(alt) =
                        policy.next_enabled_model_excluding(root.agent, resolved_primary.as_deref())
                    {
                        candidates.push((root.agent, Some(alt)));
                    }
                } else {
                    candidates.push((root.agent, None));
                }
            }
        }
        for &a in &healthy_pool {
            if a != root.agent
                && let Ok(m) = policy.resolve_dispatch_model(a, None)
            {
                candidates.push((a, m));
            }
        }

        for (attempt_idx, (agent, model)) in candidates.into_iter().enumerate() {
            if self.is_shutdown() || self.closed_sessions.lock().contains(&root.id) {
                return;
            }
            let Some(adapter) = self.adapters.get(agent) else {
                continue;
            };
            if attempt_idx > 0 {
                let note = format!(
                    "Orchestrator provider **{}** failed to produce a plan; automatically switching to **{}**…",
                    root.agent.display_name(),
                    agent.display_name()
                );
                root.agent = agent;
                root.model = model.clone();
                root.state = AgentState::Working {
                    progress: Some(15),
                    message: Some(format!(
                        "Orchestrator ({}) planning tasks…",
                        agent.display_name()
                    )),
                };
                root.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(&root);
                let _ = self.append_and_emit_message(root.id, ChatRole::System, note, None, None);
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: root.clone(),
                });
            }

            let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
            let req = AdapterRunRequest {
                session_id: root.id,
                workspace_path: ws.display().to_string(),
                prompt: planning_prompt.clone(),
                model: model.clone(),
                resume_token: None,
                attachments: Vec::new(),
                extra_env: Vec::new(),
            };
            let run_fut = tokio::spawn(async move { adapter.run_turn(req, tx).await });

            let mut collected = String::new();
            let mut failed_reason: Option<String> = None;
            let deadline = tokio::time::Instant::now() + Duration::from_secs(60);

            loop {
                match tokio::time::timeout_at(deadline, rx.recv()).await {
                    Ok(Some(AgentEvent::TextDelta(delta))) => {
                        collected.push_str(&delta);
                    }
                    Ok(Some(AgentEvent::Completed { summary })) => {
                        if collected.trim().is_empty()
                            && let Some(s) = summary
                        {
                            collected.push_str(&s);
                        }
                        break;
                    }
                    Ok(Some(AgentEvent::Failed(err))) => {
                        failed_reason = Some(err);
                        break;
                    }
                    Ok(Some(AgentEvent::RateLimitHit { message, .. })) => {
                        failed_reason = Some(message);
                        break;
                    }
                    Ok(Some(AgentEvent::SessionToken(tok))) => {
                        self.resume_tokens.lock().insert(root.id, tok);
                    }
                    Ok(Some(_)) => {}
                    Ok(None) => break,
                    Err(_) => {
                        run_fut.abort();
                        failed_reason = Some("orchestrator planning timed out after 60s".into());
                        break;
                    }
                }
            }
            let _ = run_fut.await;

            if failed_reason.is_none() && !collected.trim().is_empty() {
                plan_output = Some(collected);
                break;
            }
            if let Some(reason) = failed_reason {
                tracing::warn!(%swarm_id, agent = agent.as_str(), "orchestrator planning attempt failed: {reason}");
            }
        }

        let policy = self.current_model_policy();
        let worker_plans = match plan_output.as_deref().and_then(|raw| {
            parse_orchestrator_plan_json(raw, &healthy_pool, &mission, target_worker_count, &policy)
        }) {
            Some((summary, plans)) => {
                plan_strategy = summary;
                plans
            }
            None => {
                let fallback_agents: Vec<AgentKind> = (0..target_worker_count)
                    .map(|i| healthy_pool[i % healthy_pool.len()])
                    .collect();
                plan_orchestrated_workers(&mission, &pattern, &fallback_agents)
            }
        };

        if let Err(err) = self
            .dispatch_orchestrated_workers(
                swarm_id,
                root,
                &ws,
                &mission,
                &pattern,
                worker_plans,
                &healthy_pool,
                max_running,
                plan_strategy,
            )
            .await
        {
            tracing::error!(%swarm_id, "failed dispatching orchestrated workers: {}", err.message);
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn dispatch_orchestrated_workers(
        self: &Arc<Self>,
        swarm_id: xqcode_proto::SwarmId,
        mut root: SessionInfo,
        ws: &Path,
        mission: &str,
        pattern: &SwarmPattern,
        worker_plans: Vec<OrchestratedWorkerPlan>,
        healthy_pool: &[AgentKind],
        max_running: usize,
        plan_strategy: Option<String>,
    ) -> Result<(SessionInfo, Vec<SessionInfo>), RpcError> {
        let root_id = root.id;
        let ws_str = ws.display().to_string();
        let wt_mgr = WorktreeManager::new();
        let (base_commit, is_git_repo) = match wt_mgr.current_head(ws).await {
            Ok(head) => (head, true),
            Err(_) => ("no-git".to_string(), false),
        };

        let now = Utc::now();
        let ofa_config = self.ledger.get_one_for_all_config().unwrap_or_default();
        let mut worker_sessions: Vec<SessionInfo> = Vec::with_capacity(worker_plans.len());
        let mut worker_ids: Vec<SessionId> = Vec::with_capacity(worker_plans.len());
        let mut worker_specs: Vec<WorkerSpec> = Vec::with_capacity(worker_plans.len());
        let mut worker_messages: Vec<(SessionId, ChatRole, String, serde_json::Value)> = Vec::new();
        let mut turns_to_spawn: Vec<(SessionInfo, String)> = Vec::new();
        let mut delegation_lines: Vec<String> = Vec::with_capacity(worker_plans.len());

        let policy = self.current_model_policy();
        for (idx, mut plan) in worker_plans.into_iter().enumerate() {
            // Strictly enforce Settings -> Models policy and provider health before spawning any worker.
            if plan.agent != AgentKind::Mock {
                match policy.resolve_dispatch_model(plan.agent, plan.model.as_deref()) {
                    Ok(resolved_model) => {
                        plan.model = resolved_model;
                    }
                    Err(_) => {
                        if let Ok(enabled_model) = policy.resolve_dispatch_model(plan.agent, None) {
                            plan.model = enabled_model;
                        } else if let Some(fallback) = self
                            .find_healthy_fallback_agent(plan.agent, healthy_pool)
                            .await
                        {
                            let old = plan.agent;
                            plan.agent = fallback;
                            plan.label = rewrite_agent_suffix_in_label(&plan.label, old, fallback);
                            plan.model =
                                policy.resolve_dispatch_model(fallback, None).ok().flatten();
                        }
                    }
                }
                if !self
                    .is_agent_healthy_for_dispatch(plan.agent, plan.model.as_deref())
                    .await
                    && let Some(fallback) = self
                        .find_healthy_fallback_agent(plan.agent, healthy_pool)
                        .await
                {
                    let old = plan.agent;
                    plan.agent = fallback;
                    plan.label = rewrite_agent_suffix_in_label(&plan.label, old, fallback);
                    plan.model = policy.resolve_dispatch_model(fallback, None).ok().flatten();
                }
            }

            let mut worktree_path = None;
            let mut branch = None;
            if is_git_repo {
                let worker_slug = format!("{}-{}", plan.slug, idx + 1);
                match wt_mgr
                    .create_worker_worktree(ws, swarm_id, &worker_slug)
                    .await
                {
                    Ok(handle) => {
                        worktree_path = Some(handle.path.display().to_string());
                        branch = Some(handle.branch);
                    }
                    Err(err) => {
                        tracing::warn!(%swarm_id, role = %plan.slug, "skipping worktree creation: {err}");
                    }
                }
            }

            let worker_ws = worktree_path.clone().unwrap_or_else(|| ws_str.clone());
            let is_runnable = plan.agent == AgentKind::Mock
                || (self.adapters.get(plan.agent).is_some()
                    && find_binary_in_path_async(plan.agent.as_str())
                        .await
                        .is_some());

            let (worker_state, session_state, failure_reason) = if idx >= max_running {
                (WorkerState::Queued, AgentState::Idle, None)
            } else if is_runnable {
                (
                    WorkerState::Running,
                    AgentState::Working {
                        progress: None,
                        message: Some(format!("Working on {}", plan.task_summary)),
                    },
                    None,
                )
            } else {
                let reason = format!(
                    "agent `{}` is not installed on PATH; skipping worker spawn",
                    plan.agent.as_str()
                );
                tracing::warn!(%swarm_id, role = %plan.slug, "{reason}");
                (
                    WorkerState::Failed,
                    AgentState::Error {
                        message: reason.clone(),
                    },
                    Some(reason),
                )
            };

            let fallback_agent = healthy_pool
                .iter()
                .copied()
                .find(|a| *a != plan.agent && *a != AgentKind::Mock);
            let worker_quota_policy = fallback_agent
                .map(|fallback| xqcode_proto::QuotaPolicy::FailoverModel { fallback })
                .unwrap_or_default();

            let sess_id = new_id();
            let sess = SessionInfo {
                id: sess_id,
                label: plan.label.clone(),
                workspace_path: worker_ws.clone(),
                host: self.config.host_name.clone(),
                mode: SessionMode::Gui,
                agent: plan.agent,
                model: plan.model.clone(),
                state: session_state,
                role: SessionRole::Worker,
                knowledge_mode: ofa_config.mode_for_agent(plan.agent),
                party_mode: false,
                task_summary: Some(plan.task_summary.clone()),
                meeting_orchestrator_id: None,
                parent_id: Some(root_id),
                children: Vec::new(),
                die_with_parent: true,
                worktree_branch: branch.clone(),
                quota_policy: worker_quota_policy,
                telemetry: UsageTelemetry::default(),
                cwd: Some(worker_ws),
                resume_command: None,
                plan: Vec::new(),
                created_at: now,
                updated_at: now,
            };

            let branch_note = branch
                .as_deref()
                .map(|b| format!(" [branch: `{b}`]"))
                .unwrap_or_default();
            let model_note = plan
                .model
                .as_deref()
                .map(|m| format!(" / `{m}`"))
                .unwrap_or_default();
            let paths_note = if plan.owned_paths.is_empty() {
                String::new()
            } else {
                format!(" · owns: `{}`", plan.owned_paths.join("`, `"))
            };
            let status_note = match worker_state {
                WorkerState::Running => "running",
                WorkerState::Queued => "queued",
                WorkerState::Failed => "failed (CLI unavailable)",
                _ => "idle",
            };
            delegation_lines.push(format!(
                "- **{}** (`{}`{}){}{}: {} ({})",
                plan.label,
                plan.agent.as_str(),
                model_note,
                branch_note,
                paths_note,
                plan.task_summary,
                status_note
            ));

            if let Some(reason) = failure_reason {
                worker_messages.push((
                    sess_id,
                    ChatRole::System,
                    reason,
                    serde_json::json!({
                        "swarm_id": swarm_id,
                        "orchestrator_id": root_id,
                        "role": plan.slug,
                    }),
                ));
            } else if worker_state == WorkerState::Running {
                worker_messages.push((
                    sess_id,
                    ChatRole::User,
                    plan.prompt.clone(),
                    serde_json::json!({
                        "swarm_id": swarm_id,
                        "orchestrator_id": root_id,
                        "role": plan.slug,
                    }),
                ));
                self.last_prompts
                    .lock()
                    .insert(sess_id, plan.prompt.clone());
                self.last_attachments.lock().remove(&sess_id);
                turns_to_spawn.push((sess.clone(), plan.prompt.clone()));
            }

            worker_ids.push(sess_id);
            worker_sessions.push(sess);
            worker_specs.push(WorkerSpec {
                id: new_id(),
                role: plan.slug,
                agent: plan.agent,
                model: plan.model,
                prompt: plan.prompt,
                owned_paths: plan.owned_paths,
                worktree_path,
                branch,
                state: worker_state,
                session_id: Some(sess_id),
                score: None,
            });
        }

        // Update root with child IDs & active monitoring state while workers run.
        root.children = worker_ids;
        root.state = if turns_to_spawn.is_empty() {
            AgentState::Idle
        } else {
            AgentState::Working {
                progress: Some(25),
                message: Some(format!(
                    "Orchestrator monitoring {} active worker(s)…",
                    turns_to_spawn.len()
                )),
            }
        };
        root.updated_at = Utc::now();
        self.ledger.upsert_session(&root)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: root.clone(),
        });

        for worker_sess in &worker_sessions {
            self.ledger.upsert_session(worker_sess)?;
            let _ = self.events_tx.send(DaemonEvent::SessionCreated {
                session: worker_sess.clone(),
            });
        }

        let strategy_block = plan_strategy
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| format!("\n\n**Strategy:** {s}\n"))
            .unwrap_or_else(|| "\n".to_string());
        let delegation_summary = format!(
            "Orchestrated swarm started for mission: **{}**{}Delegated {} worker(s):\n{}",
            mission,
            strategy_block,
            worker_sessions.len(),
            delegation_lines.join("\n")
        );
        self.append_and_emit_message(
            root_id,
            ChatRole::System,
            delegation_summary,
            None,
            Some(serde_json::json!({
                "swarm_id": swarm_id,
                "worker_ids": root.children,
            })),
        )?;

        for (sid, role, content, meta) in worker_messages {
            let _ = self.append_and_emit_message(sid, role, content, None, Some(meta));
        }

        let swarm = SwarmRun {
            id: swarm_id,
            mission: mission.to_string(),
            workspace_path: ws_str,
            base_commit,
            pattern: pattern.clone(),
            workers: worker_specs,
            created_at: now,
            updated_at: Utc::now(),
        };
        self.ledger.upsert_swarm(&swarm)?;
        let _ = self.events_tx.send(DaemonEvent::SwarmUpdated {
            swarm: swarm.clone(),
        });

        for (sess, worker_prompt) in turns_to_spawn {
            self.spawn_gui_turn(sess, worker_prompt, Vec::new(), 0, 0, false);
        }

        Ok((root, worker_sessions))
    }

    async fn create_meeting(
        self: &Arc<Self>,
        orchestrator_id: SessionId,
        topic: String,
    ) -> Result<serde_json::Value, RpcError> {
        let meeting = self.create_meeting_internal(orchestrator_id, topic)?;
        Ok(serde_json::json!({ "session": meeting }))
    }

    fn create_meeting_internal(
        &self,
        orchestrator_id: SessionId,
        topic: String,
    ) -> Result<SessionInfo, RpcError> {
        let orchestrator = self.ledger.get_session(orchestrator_id)?.ok_or_else(|| {
            RpcError::not_found(format!("orchestrator {orchestrator_id} not found"))
        })?;

        let clean_topic = {
            let t = topic.trim();
            if t.is_empty() {
                "Emergency Swarm Sync".to_string()
            } else {
                t.to_string()
            }
        };

        let children = self.list_child_sessions(orchestrator_id)?;
        let meeting_id = new_id();
        let now = Utc::now();
        let knowledge_mode = self
            .ledger
            .get_one_for_all_config()
            .unwrap_or_default()
            .mode_for_agent(orchestrator.agent);
        let meeting = SessionInfo {
            id: meeting_id,
            label: format!("Meeting · {}", summarize_text(&clean_topic, 42)),
            workspace_path: orchestrator.workspace_path.clone(),
            host: orchestrator.host.clone(),
            mode: SessionMode::Gui,
            agent: orchestrator.agent,
            model: orchestrator.model.clone(),
            state: AgentState::Idle,
            role: SessionRole::Meeting,
            knowledge_mode,
            party_mode: false,
            task_summary: Some(clean_topic.clone()),
            meeting_orchestrator_id: Some(orchestrator_id),
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: orchestrator.quota_policy.clone(),
            telemetry: UsageTelemetry::default(),
            cwd: orchestrator.cwd.clone(),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        self.ledger.upsert_session(&meeting)?;
        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: meeting.clone(),
        });

        let header = format!(
            "## Emergency Meeting Brief · {}",
            summarize_text(&clean_topic, 80)
        );
        let brief = self.build_swarm_roster_block(&orchestrator, &children, &header, None);
        self.append_and_emit_message(
            meeting_id,
            ChatRole::Assistant,
            brief,
            None,
            Some(serde_json::json!({
                "meeting_brief": true,
                "orchestrator_id": orchestrator_id,
                "topic": clean_topic,
            })),
        )?;

        Ok(meeting)
    }

    fn list_child_sessions(&self, parent_id: SessionId) -> Result<Vec<SessionInfo>, RpcError> {
        let mut children: Vec<SessionInfo> = self
            .ledger
            .list_sessions()?
            .into_iter()
            .filter(|s| s.parent_id == Some(parent_id))
            .collect();
        children.sort_by_key(|s| (s.created_at, s.label.clone()));
        Ok(children)
    }

    fn last_session_output_snippet(
        &self,
        session_id: SessionId,
        max_chars: usize,
    ) -> Option<String> {
        let messages = self.ledger.list_messages(session_id).ok()?;
        let msg = messages
            .iter()
            .rev()
            .find(|m| {
                matches!(
                    m.role,
                    ChatRole::Assistant | ChatRole::ApprovalRequest | ChatRole::System
                ) && !m.content.trim().is_empty()
            })
            .or_else(|| messages.last())?;
        let snippet = summarize_text(&msg.content, max_chars);
        if snippet.is_empty() {
            None
        } else {
            Some(snippet)
        }
    }

    fn build_swarm_roster_block(
        &self,
        orchestrator: &SessionInfo,
        children: &[SessionInfo],
        heading: &str,
        dispatch_note: Option<&str>,
    ) -> String {
        let mut out = String::new();
        out.push_str(heading);
        out.push('\n');

        let orch_task = orchestrator
            .task_summary
            .as_deref()
            .unwrap_or("(no mission summary)");
        let (orch_state, orch_blocker) = format_state_brief(&orchestrator.state);
        let orch_last = self
            .last_session_output_snippet(orchestrator.id, 140)
            .unwrap_or_else(|| "no output yet".to_string());

        out.push_str(&format!(
            "Orchestrator: {} (agent: {}{})\n",
            orchestrator.label,
            orchestrator.agent.as_str(),
            orchestrator
                .model
                .as_deref()
                .map(|m| format!(", model: {m}"))
                .unwrap_or_default()
        ));
        out.push_str(&format!("  Mission: {orch_task}\n"));
        out.push_str(&format!("  State: {orch_state}"));
        if let Some(blocker) = orch_blocker {
            out.push_str(&format!(" | Blocker: {blocker}"));
        }
        out.push('\n');
        out.push_str(&format!("  Last Update: {orch_last}\n"));

        out.push_str(&format!("Workers ({}):\n", children.len()));
        if children.is_empty() {
            out.push_str("  (no child workers spawned)\n");
        } else {
            for worker in children {
                let task = worker
                    .task_summary
                    .as_deref()
                    .unwrap_or("general swarm task");
                let (state_str, blocker) = format_state_brief(&worker.state);
                let branch = worker
                    .worktree_branch
                    .as_deref()
                    .unwrap_or("workspace-default");
                let last_msg = self
                    .last_session_output_snippet(worker.id, 140)
                    .unwrap_or_else(|| "no output yet".to_string());
                out.push_str(&format!(
                    "- {} | agent: {} | owns: {} | state: {} | blockers: {} | branch: {} | last: {}\n",
                    worker.label,
                    worker.agent.as_str(),
                    task,
                    state_str,
                    blocker.unwrap_or_else(|| "none".to_string()),
                    branch,
                    last_msg,
                ));
            }
        }

        if let Some(note) = dispatch_note {
            out.push_str(&format!("Dispatched Redirects: {note}\n"));
        }

        out.trim_end().to_string()
    }

    async fn dispatch_worker_redirect(
        self: &Arc<Self>,
        mut worker: SessionInfo,
        meeting_label: &str,
        user_prompt: &str,
    ) -> Result<Option<(SessionId, String)>, RpcError> {
        let worker_id = worker.id;
        let worker_label = worker.label.clone();
        let directive = format!("[Emergency Meeting Directive · {meeting_label}]\n{user_prompt}");

        if worker.mode == SessionMode::Terminal {
            let payload = format!("{directive}\n");
            let _ = self.pty.write_input(worker_id, payload.as_bytes());
            return Ok(Some((worker_id, worker_label)));
        }

        let is_runnable = worker.agent == AgentKind::Mock
            || (self.adapters.get(worker.agent).is_some()
                && find_binary_in_path_async(worker.agent.as_str())
                    .await
                    .is_some());

        self.append_and_emit_message(
            worker_id,
            ChatRole::User,
            directive.clone(),
            None,
            Some(serde_json::json!({
                "redirected_from_meeting": meeting_label,
            })),
        )?;

        if is_runnable {
            let _ = self.ledger.clear_retry(worker_id);
            self.pending_retries.lock().remove(&worker_id);
            self.retry_attempts.lock().remove(&worker_id);
            self.last_prompts
                .lock()
                .insert(worker_id, directive.clone());
            self.last_attachments.lock().remove(&worker_id);

            worker.state = AgentState::Working {
                progress: None,
                message: Some(format!("Redirected from {meeting_label}")),
            };
            worker.telemetry.rate_limit_resets_at = None;
            worker.updated_at = Utc::now();
            self.ledger.upsert_session(&worker)?;
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: worker.clone(),
            });

            self.spawn_gui_turn(worker, directive, Vec::new(), 0, 0, true);
        } else {
            let _ = self.append_and_emit_message(
                worker_id,
                ChatRole::System,
                format!(
                    "Queued redirect from {meeting_label}, but agent `{}` is not installed on PATH.",
                    worker.agent.as_str()
                ),
                None,
                None,
            );
        }

        Ok(Some((worker_id, worker_label)))
    }

    fn report_worker_status_to_parent(&self, worker: &SessionInfo) {
        if worker.role != SessionRole::Worker {
            return;
        }
        let Some(parent_id) = worker.parent_id else {
            return;
        };
        let Ok(Some(mut parent)) = self.ledger.get_session(parent_id) else {
            return;
        };

        let (status_label, detail) = match &worker.state {
            AgentState::Done { summary } => {
                let snippet = summary
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| summarize_text(s, 200))
                    .or_else(|| self.last_session_output_snippet(worker.id, 200))
                    .unwrap_or_else(|| "Turn completed.".to_string());
                ("DONE", snippet)
            }
            AgentState::Blocked { kind, message, .. } => {
                let detail = message
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(|s| summarize_text(s, 200))
                    .unwrap_or_else(|| format!("Blocked ({kind:?})"));
                ("BLOCKED", detail)
            }
            AgentState::Error { message } => ("ERROR", summarize_text(message, 200)),
            _ => return,
        };

        let report = format!(
            "[Report · {} ({})] {}: {}",
            worker.label,
            worker.agent.as_str(),
            status_label,
            detail
        );

        let _ = self.append_and_emit_message(
            parent_id,
            ChatRole::System,
            report,
            None,
            Some(serde_json::json!({
                "report_from_session_id": worker.id,
                "report_from_label": worker.label,
                "report_from_agent": worker.agent,
                "report_status": status_label,
            })),
        );

        // Keep Orchestrator root progress & completion state synced with its child workers.
        if parent.role == SessionRole::Orchestrator
            && let Ok(children) = self.list_child_sessions(parent_id)
            && !children.is_empty()
        {
            let total = children.len();
            let mut done_count = 0usize;
            let mut error_count = 0usize;
            let mut blocked_count = 0usize;
            let mut active_count = 0usize;
            for child in &children {
                match &child.state {
                    AgentState::Done { .. } => done_count += 1,
                    AgentState::Error { .. } => error_count += 1,
                    AgentState::Blocked { .. } => blocked_count += 1,
                    AgentState::Working { .. } => active_count += 1,
                    AgentState::Idle => {}
                }
            }
            let finished = done_count + error_count;
            if active_count == 0 && blocked_count == 0 && finished == total {
                parent.state = AgentState::Done {
                    summary: Some(format!(
                        "Swarm complete: {done_count}/{total} worker(s) done{}",
                        if error_count > 0 {
                            format!(", {error_count} failed")
                        } else {
                            String::new()
                        }
                    )),
                };
            } else {
                let pct = (25 + (finished * 70 / total.max(1))).min(95) as u8;
                parent.state = AgentState::Working {
                    progress: Some(pct),
                    message: Some(format!(
                        "Orchestrator · {finished}/{total} worker(s) finished"
                    )),
                };
            }
        }

        parent.updated_at = Utc::now();
        if self.ledger.upsert_session(&parent).is_ok() {
            let _ = self
                .events_tx
                .send(DaemonEvent::SessionUpdated { session: parent });
        }
    }

    async fn overcooked_rollback(
        self: &Arc<Self>,
        swarm_id: xqcode_proto::SwarmId,
    ) -> Result<serde_json::Value, RpcError> {
        let mut swarm = self
            .ledger
            .get_swarm(swarm_id)?
            .ok_or_else(|| RpcError::not_found(format!("swarm {swarm_id} not found")))?;

        // Abort active worker turns and kill PTYs first so running child processes release
        // worktree directory handles before git removes the worktrees.
        for worker in &mut swarm.workers {
            worker.state = WorkerState::Canceled;
            if let Some(sid) = worker.session_id {
                self.closed_sessions.lock().insert(sid);
                let _ = self.ledger.clear_retry(sid);
                self.pending_retries.lock().remove(&sid);
                self.retry_attempts.lock().remove(&sid);
                if let Some((_, abort)) = self.active_turns.lock().remove(&sid) {
                    abort.abort();
                }
                let pty = self.pty.clone();
                let _ = tokio::task::spawn_blocking(move || pty.kill(sid)).await;
                if let Ok(Some(mut session)) = self.ledger.get_session(sid) {
                    session.state = AgentState::Done {
                        summary: Some("Swarm rolled back".to_string()),
                    };
                    session.updated_at = Utc::now();
                    let _ = self.ledger.upsert_session(&session);
                    let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });
                }
            }
        }
        tokio::task::yield_now().await;

        let handles: Vec<WorktreeHandle> = swarm
            .workers
            .iter()
            .filter_map(|w| match (&w.worktree_path, &w.branch) {
                (Some(path), Some(branch)) => Some(WorktreeHandle {
                    path: PathBuf::from(path),
                    branch: branch.clone(),
                }),
                _ => None,
            })
            .collect();

        if !handles.is_empty() {
            WorktreeManager::new()
                .rollback_swarm(&swarm.workspace_path, &handles)
                .await?;
        }

        swarm.updated_at = Utc::now();

        self.ledger.upsert_swarm(&swarm)?;
        let _ = self.events_tx.send(DaemonEvent::SwarmUpdated {
            swarm: swarm.clone(),
        });

        Ok(serde_json::to_value(swarm)?)
    }

    async fn merged_remotes(&self) -> Result<Vec<RemoteHostConfig>, RpcError> {
        let mut persisted = self.ledger.list_remotes()?;
        let tailscale_peers = match tokio::time::timeout(
            DISCOVERY_TIMEOUT,
            tokio::task::spawn_blocking(remote::discover_tailscale_peers),
        )
        .await
        {
            Ok(Ok(peers)) => peers,
            Ok(Err(err)) => {
                tracing::warn!("Tailscale peer discovery task failed: {err}");
                Vec::new()
            }
            Err(_) => {
                tracing::warn!("Tailscale peer discovery timed out");
                Vec::new()
            }
        };

        let existing_names: HashSet<String> = persisted.iter().map(|r| r.name.clone()).collect();
        for peer in tailscale_peers {
            if !existing_names.contains(&peer.name) {
                persisted.push(peer);
            }
        }
        Ok(persisted)
    }

    fn resolve_workspace(&self, workspace_path: &str) -> PathBuf {
        let trimmed = workspace_path.trim();
        if trimmed.is_empty() {
            self.config.workspace_path.clone()
        } else {
            PathBuf::from(trimmed)
        }
    }

    fn resolve_git_target_dir(
        &self,
        session_id: Option<SessionId>,
        workspace_path: Option<&str>,
    ) -> Result<PathBuf, RpcError> {
        if let Some(sid) = session_id
            && let Some(session) = self.ledger.get_session(sid)?
        {
            if let Some(cwd) = session
                .cwd
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                return Ok(PathBuf::from(cwd));
            }
            if !session.workspace_path.trim().is_empty() {
                return Ok(PathBuf::from(session.workspace_path.trim()));
            }
        }
        if let Some(ws) = workspace_path.map(str::trim).filter(|s| !s.is_empty()) {
            return Ok(PathBuf::from(ws));
        }
        Ok(self.config.workspace_path.clone())
    }

    fn sync_swarm_worker_agent_and_state(
        &self,
        session_id: SessionId,
        agent: AgentKind,
        model: Option<String>,
        new_state: WorkerState,
    ) {
        if self.closed_sessions.lock().contains(&session_id) {
            return;
        }
        let Ok(swarms) = self.ledger.list_swarms() else {
            return;
        };
        for mut swarm in swarms {
            let mut changed = false;
            for worker in &mut swarm.workers {
                if worker.session_id == Some(session_id) {
                    worker.agent = agent;
                    worker.model = model.clone();
                    worker.state = new_state;
                    changed = true;
                }
            }
            if changed {
                swarm.updated_at = Utc::now();
                if self.ledger.upsert_swarm(&swarm).is_ok() {
                    let _ = self.events_tx.send(DaemonEvent::SwarmUpdated { swarm });
                }
            }
        }
    }

    fn sync_swarm_worker_state(&self, session_id: SessionId, new_state: WorkerState) {
        if self.closed_sessions.lock().contains(&session_id) {
            return;
        }
        let Ok(swarms) = self.ledger.list_swarms() else {
            return;
        };
        for mut swarm in swarms {
            let mut changed = false;
            for worker in &mut swarm.workers {
                if worker.session_id == Some(session_id) && worker.state == WorkerState::Running {
                    worker.state = new_state;
                    changed = true;
                }
            }
            if changed {
                swarm.updated_at = Utc::now();
                if self.ledger.upsert_swarm(&swarm).is_ok() {
                    let _ = self.events_tx.send(DaemonEvent::SwarmUpdated { swarm });
                }
            }
        }
    }

    fn has_enabled_plugins_for(&self, hook: OverlayHookPoint) -> bool {
        self.overlays
            .plugins()
            .iter()
            .any(|p| p.manifest.enabled && p.manifest.hooks.contains(&hook))
    }

    fn append_and_emit_message(
        &self,
        session_id: SessionId,
        role: ChatRole,
        content: String,
        tool_name: Option<String>,
        metadata: Option<serde_json::Value>,
    ) -> Result<(), RpcError> {
        self.append_and_emit_message_with_attachments(
            session_id,
            role,
            content,
            tool_name,
            Vec::new(),
            metadata,
        )
    }

    fn append_and_emit_message_with_attachments(
        &self,
        session_id: SessionId,
        role: ChatRole,
        content: String,
        tool_name: Option<String>,
        attachments: Vec<ChatAttachment>,
        metadata: Option<serde_json::Value>,
    ) -> Result<(), RpcError> {
        let msg = ChatMessage {
            id: new_id(),
            session_id,
            role,
            content,
            tool_name,
            attachments,
            metadata,
            created_at: Utc::now(),
        };
        self.ledger.append_message(&msg)?;
        let _ = self
            .events_tx
            .send(DaemonEvent::ChatMessageAdded { message: msg });
        Ok(())
    }

    fn flush_thought_buf(&self, session_id: SessionId, thought_buf: &mut String) {
        if thought_buf.is_empty() {
            return;
        }
        let text = std::mem::take(thought_buf);
        let _ = self.append_and_emit_message(session_id, ChatRole::Thought, text, None, None);
    }

    fn cap_tool_output(output: &str, max_chars: usize) -> String {
        if output.chars().count() <= max_chars {
            return output.to_string();
        }
        let mut end = output.len();
        for (i, (byte_idx, _)) in output.char_indices().enumerate() {
            if i == max_chars {
                end = byte_idx;
                break;
            }
        }
        format!("{}\n… [output truncated]", &output[..end])
    }

    fn flush_text_buf(
        &self,
        session_id: SessionId,
        text_buf: &mut String,
        saw_any_assistant_text: &mut bool,
    ) {
        let _ = self.flush_text_buf_with_meta(session_id, text_buf, saw_any_assistant_text, None);
    }

    fn flush_text_buf_with_meta(
        &self,
        session_id: SessionId,
        text_buf: &mut String,
        saw_any_assistant_text: &mut bool,
        metadata: Option<serde_json::Value>,
    ) -> bool {
        if text_buf.is_empty() {
            return false;
        }
        let text = std::mem::take(text_buf);
        *saw_any_assistant_text = true;
        let _ = self.append_and_emit_message(session_id, ChatRole::Assistant, text, None, metadata);
        true
    }

    // --- Projects, App Assistant (Shepherd), Broadcast, and One-for-All Knowledge ---

    fn add_project(
        &self,
        path: String,
        name: Option<String>,
        create_dir: bool,
        git_init: bool,
        goal: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let normalized_raw = normalize_project_path(&path)?;
        let normalized = canonical_project_root(&normalized_raw);
        let dir_path = Path::new(&normalized);
        if create_dir && !dir_path.exists() {
            std::fs::create_dir_all(dir_path).map_err(|err| {
                RpcError::internal(format!(
                    "failed creating project directory '{}': {err}",
                    dir_path.display()
                ))
            })?;
        }
        if git_init && dir_path.is_dir() && !dir_path.join(".git").exists() {
            let _ = std::process::Command::new("git")
                .args(["init", "-q"])
                .current_dir(dir_path)
                .status();
        }
        let resolved_name = name
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| {
                dir_path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .map(ToString::to_string)
                    .filter(|s| !s.is_empty())
                    .unwrap_or_else(|| normalized.clone())
            });

        let now = Utc::now();
        let existing = self
            .ledger
            .list_projects()?
            .into_iter()
            .find(|p| p.path == normalized);

        let cleaned_goal = goal
            .map(|g| g.trim().to_string())
            .filter(|g| !g.is_empty());

        let record = ProjectRecord {
            path: normalized,
            name: resolved_name,
            created_at: existing.as_ref().map(|p| p.created_at).unwrap_or(now),
            updated_at: now,
            goal: cleaned_goal.or_else(|| existing.as_ref().and_then(|p| p.goal.clone())),
            verification_status: existing
                .as_ref()
                .map(|p| p.verification_status)
                .unwrap_or_default(),
            verification_checks: existing
                .as_ref()
                .map(|p| p.verification_checks.clone())
                .unwrap_or_default(),
            last_verified_at: existing.as_ref().and_then(|p| p.last_verified_at),
        };
        self.ledger.upsert_project(&record)?;
        let projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: projects.clone(),
        });
        Ok(serde_json::json!({
            "project": record,
            "projects": projects,
        }))
    }

    fn remove_project(&self, path: String) -> Result<serde_json::Value, RpcError> {
        let normalized = normalize_project_path(&path)?;
        let removed = self.ledger.delete_project(&normalized)?;
        let projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: projects.clone(),
        });
        Ok(serde_json::json!({
            "removed": removed,
            "projects": projects,
        }))
    }

    async fn steer_project(
        self: &Arc<Self>,
        path: String,
        direction: String,
        abort_active_swarms: bool,
        redirect_workers: bool,
    ) -> Result<serde_json::Value, RpcError> {
        let normalized_raw = normalize_project_path(&path)?;
        let normalized = canonical_project_root(&normalized_raw);
        let cleaned_direction = direction.trim().to_string();
        if cleaned_direction.is_empty() {
            return Err(RpcError::invalid(
                "steer direction cannot be empty".to_string(),
            ));
        }

        let now = Utc::now();
        let existing = self
            .ledger
            .list_projects()?
            .into_iter()
            .find(|p| p.path == normalized);

        let mut record = match existing {
            Some(mut proj) => {
                proj.goal = Some(cleaned_direction.clone());
                proj.updated_at = now;
                // A direction pivot invalidates prior empirical "Proven" status until re-verified.
                if proj.verification_status == VerificationStatus::Proven {
                    proj.verification_status = VerificationStatus::Unverified;
                }
                proj
            }
            None => {
                let name = Path::new(&normalized)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| normalized.clone());
                ProjectRecord {
                    path: normalized.clone(),
                    name,
                    created_at: now,
                    updated_at: now,
                    goal: Some(cleaned_direction.clone()),
                    verification_status: VerificationStatus::Unverified,
                    verification_checks: Vec::new(),
                    last_verified_at: None,
                }
            }
        };

        self.ledger.upsert_project(&record)?;
        let projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: projects.clone(),
        });

        let mut aborted_swarms: Vec<xqcode_proto::SwarmId> = Vec::new();
        if abort_active_swarms {
            let swarms = self.ledger.list_swarms()?;
            for sw in swarms {
                let sw_root = canonical_project_root(sw.workspace_path.trim_end_matches(['/', '\\']));
                let is_active = sw
                    .workers
                    .iter()
                    .any(|w| matches!(w.state, WorkerState::Queued | WorkerState::Running));
                if sw_root == normalized && is_active && self.overcooked_rollback(sw.id).await.is_ok()
                {
                    aborted_swarms.push(sw.id);
                }
            }
        }

        let mut redirected_sessions: Vec<SessionId> = Vec::new();
        if redirect_workers {
            let pivot_prompt = format!(
                "[DIRECTION PIVOT · PROJECT: {}]\nUpdated project objective:\n{}\n\n\
                 Re-align your current work to this direction and summarize the adjusted plan concisely.",
                record.name, cleaned_direction
            );
            if let Ok(broadcast_val) = self
                .broadcast_prompt(pivot_prompt, Some(normalized.clone()), None)
                .await
                && let Some(arr) = broadcast_val
                    .get("dispatched_session_ids")
                    .and_then(|v| v.as_array())
            {
                for item in arr {
                    if let Some(s) = item.as_str()
                        && let Ok(sid) = uuid::Uuid::parse_str(s)
                    {
                        redirected_sessions.push(sid);
                    }
                }
            }
        }

        record.updated_at = Utc::now();
        self.ledger.upsert_project(&record)?;
        let projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: projects.clone(),
        });

        Ok(serde_json::json!({
            "project": record,
            "aborted_swarms": aborted_swarms,
            "redirected_sessions": redirected_sessions,
            "projects": projects,
        }))
    }

    async fn verify_project(
        self: &Arc<Self>,
        path: String,
        command: Option<String>,
        timeout_secs: Option<u64>,
    ) -> Result<serde_json::Value, RpcError> {
        let normalized_raw = normalize_project_path(&path)?;
        let normalized = canonical_project_root(&normalized_raw);
        let workspace = PathBuf::from(&normalized);
        if !workspace.is_dir() {
            return Err(RpcError::invalid(format!(
                "project directory '{}' does not exist",
                workspace.display()
            )));
        }

        let cmd = command
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty())
            .or_else(|| detect_verification_command(&workspace))
            .ok_or_else(|| {
                RpcError::invalid(format!(
                    "no verification command supplied and none could be auto-detected in '{}'",
                    workspace.display()
                ))
            })?;

        let now = Utc::now();
        let existing = self
            .ledger
            .list_projects()?
            .into_iter()
            .find(|p| p.path == normalized);

        let mut record = match existing {
            Some(mut proj) => {
                proj.verification_status = VerificationStatus::Verifying;
                proj.updated_at = now;
                proj
            }
            None => {
                let name = workspace
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .unwrap_or_else(|| normalized.clone());
                ProjectRecord {
                    path: normalized.clone(),
                    name,
                    created_at: now,
                    updated_at: now,
                    goal: None,
                    verification_status: VerificationStatus::Verifying,
                    verification_checks: Vec::new(),
                    last_verified_at: None,
                }
            }
        };

        self.ledger.upsert_project(&record)?;
        let verifying_projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: verifying_projects,
        });

        let timeout = Duration::from_secs(timeout_secs.unwrap_or(120).clamp(1, 600));
        let started = std::time::Instant::now();
        let child = tokio::process::Command::new("sh")
            .arg("-c")
            .arg(&cmd)
            .current_dir(&workspace)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|err| {
                RpcError::internal(format!("failed spawning verification command '{cmd}': {err}"))
            })?;

        let (passed, exit_code, raw_summary) =
            match tokio::time::timeout(timeout, child.wait_with_output()).await {
                Ok(Ok(output)) => {
                    let code = output.status.code();
                    let ok = output.status.success();
                    let stdout = String::from_utf8_lossy(&output.stdout);
                    let stderr = String::from_utf8_lossy(&output.stderr);
                    let combined = match (stdout.trim().is_empty(), stderr.trim().is_empty()) {
                        (false, true) => stdout.trim().to_string(),
                        (true, false) => stderr.trim().to_string(),
                        (false, false) => format!("{}\n{}", stdout.trim(), stderr.trim()),
                        (true, true) => {
                            if ok {
                                "passed (no output)".to_string()
                            } else {
                                "failed (no output)".to_string()
                            }
                        }
                    };
                    (ok, code, combined)
                }
                Ok(Err(err)) => (false, None, format!("verification execution error: {err}")),
                Err(_) => (
                    false,
                    None,
                    format!("verification timed out after {}s", timeout.as_secs()),
                ),
            };

        let duration_ms = started.elapsed().as_millis() as u64;
        let summary = tail_summary(&raw_summary, 1600);
        let checked_at = Utc::now();
        let check = VerificationCheck {
            command: cmd,
            passed,
            exit_code,
            duration_ms,
            summary,
            checked_at,
        };

        record.verification_status = if passed {
            VerificationStatus::Proven
        } else {
            VerificationStatus::Failed
        };
        record.last_verified_at = Some(checked_at);
        record.updated_at = checked_at;
        record.verification_checks.push(check.clone());
        if record.verification_checks.len() > 10 {
            let excess = record.verification_checks.len() - 10;
            record.verification_checks.drain(0..excess);
        }

        self.ledger.upsert_project(&record)?;
        let projects = self.ledger.list_projects()?;
        let _ = self.events_tx.send(DaemonEvent::ProjectsUpdated {
            projects: projects.clone(),
        });

        Ok(serde_json::json!({
            "project": record,
            "check": check,
            "projects": projects,
        }))
    }

    async fn pick_default_assistant_agent(&self) -> AgentKind {
        let policy = self.current_model_policy();
        match tokio::time::timeout(
            DISCOVERY_TIMEOUT,
            tokio::task::spawn_blocking(move || {
                for &agent in AgentKind::all_coding_agents() {
                    if !policy.is_provider_completely_disabled(agent)
                        && find_binary_in_path(agent.as_str()).is_some()
                    {
                        return agent;
                    }
                }
                for &agent in AgentKind::all_coding_agents() {
                    if !policy.is_provider_completely_disabled(agent) {
                        return agent;
                    }
                }
                AgentKind::Agy
            }),
        )
        .await
        {
            Ok(Ok(agent)) => agent,
            Ok(Err(err)) => {
                tracing::warn!("default assistant agent discovery task failed: {err}");
                AgentKind::Agy
            }
            Err(_) => {
                tracing::warn!("default assistant agent discovery timed out; falling back to agy");
                AgentKind::Agy
            }
        }
    }

    async fn get_or_create_assistant(
        &self,
        workspace_path: Option<String>,
        agent: Option<AgentKind>,
        model: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
        let policy = self.current_model_policy();
        let closed = self.closed_sessions.lock().clone();
        if let Some(mut existing) = self
            .ledger
            .list_sessions()?
            .into_iter()
            .find(|s| s.role == SessionRole::Assistant && !closed.contains(&s.id))
        {
            let mut changed = false;

            if existing.label != SHEPHERD_ASSISTANT_LABEL {
                existing.label = SHEPHERD_ASSISTANT_LABEL.to_string();
                changed = true;
            }
            migrate_legacy_assistant_intro(&self.ledger, existing.id);

            if let Some(ws) = workspace_path
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                && (existing.workspace_path != ws || existing.cwd.as_deref() != Some(ws.as_str()))
            {
                existing.workspace_path = ws.clone();
                existing.cwd = Some(ws);
                self.resume_tokens.lock().remove(&existing.id);
                changed = true;
            }

            let is_switchable_state = matches!(
                existing.state,
                AgentState::Idle | AgentState::Done { .. } | AgentState::Error { .. }
            );
            let normalized_model = model
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty());

            if let Some(target_agent) = agent
                && is_switchable_state
            {
                let resolved_model = policy
                    .resolve_dispatch_model(target_agent, normalized_model.as_deref())
                    .map_err(RpcError::invalid)?;
                if target_agent != existing.agent {
                    existing.agent = target_agent;
                    existing.resume_command = None;
                    self.resume_tokens.lock().remove(&existing.id);
                    existing.model = resolved_model;
                    if matches!(existing.state, AgentState::Error { .. }) {
                        existing.state = AgentState::Idle;
                    }
                    changed = true;
                } else if normalized_model.is_some() && existing.model != resolved_model {
                    existing.model = resolved_model;
                    self.resume_tokens.lock().remove(&existing.id);
                    changed = true;
                }
            } else if let Some(target_model) = normalized_model
                && is_switchable_state
            {
                let resolved_model = policy
                    .resolve_dispatch_model(existing.agent, Some(&target_model))
                    .map_err(RpcError::invalid)?;
                if existing.model != resolved_model {
                    existing.model = resolved_model;
                    self.resume_tokens.lock().remove(&existing.id);
                    changed = true;
                }
            }

            // If Shepherd's persisted agent/model was later disabled in Settings -> Models,
            // auto-heal it to an enabled model/provider when idle.
            if is_switchable_state && existing.agent != AgentKind::Mock {
                match policy.resolve_dispatch_model(existing.agent, existing.model.as_deref()) {
                    Ok(resolved) => {
                        if resolved != existing.model {
                            existing.model = resolved;
                            self.resume_tokens.lock().remove(&existing.id);
                            changed = true;
                        }
                    }
                    Err(_) => {
                        if let Ok(enabled_same) =
                            policy.resolve_dispatch_model(existing.agent, None)
                        {
                            existing.model = enabled_same;
                            self.resume_tokens.lock().remove(&existing.id);
                            changed = true;
                        } else if let Some(fallback) =
                            self.find_healthy_fallback_agent(existing.agent, &[]).await
                        {
                            existing.agent = fallback;
                            existing.model =
                                policy.resolve_dispatch_model(fallback, None).ok().flatten();
                            existing.resume_command = None;
                            self.resume_tokens.lock().remove(&existing.id);
                            changed = true;
                        }
                    }
                }
            }

            if changed {
                existing.updated_at = Utc::now();
                self.ledger.upsert_session(&existing)?;
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: existing.clone(),
                });
            }

            return Ok(serde_json::json!({ "session": existing }));
        }

        let mut resolved_agent = match agent {
            Some(a) => a,
            None => self.pick_default_assistant_agent().await,
        };
        let resolved_model = if resolved_agent == AgentKind::Mock {
            model
        } else {
            match policy.resolve_dispatch_model(resolved_agent, model.as_deref()) {
                Ok(m) => m,
                Err(err) => {
                    if agent.is_some() {
                        return Err(RpcError::invalid(err));
                    }
                    if let Some(fallback) =
                        self.find_healthy_fallback_agent(resolved_agent, &[]).await
                    {
                        resolved_agent = fallback;
                        policy.resolve_dispatch_model(fallback, None).ok().flatten()
                    } else {
                        return Err(RpcError::invalid(err));
                    }
                }
            }
        };
        let resolved_ws = workspace_path
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| self.config.workspace_path.display().to_string());
        let now = Utc::now();
        let assistant = SessionInfo {
            id: new_id(),
            label: SHEPHERD_ASSISTANT_LABEL.to_string(),
            workspace_path: resolved_ws.clone(),
            host: self.config.host_name.clone(),
            mode: SessionMode::Gui,
            agent: resolved_agent,
            model: resolved_model,
            state: AgentState::Idle,
            role: SessionRole::Assistant,
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: Some(
                "App-wide orchestrator across all projects, threads, and One-for-All knowledge"
                    .into(),
            ),
            meeting_orchestrator_id: None,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: xqcode_proto::QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(resolved_ws),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };

        self.ledger.upsert_session(&assistant)?;
        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: assistant.clone(),
        });

        let welcome = concat!(
            "Hi, I'm **Shepherd** — your app-wide xQcode assistant across every project and agent thread.\n\n",
            "I can manage projects (`xqc project add/list/remove`), create or message threads (`xqc new`, `xqc send`, `xqc broadcast`), ",
            "launch swarms and meetings (`xqc swarm`), and read/write One-for-All shared memory (`xqc memory set/list`, `xqc one-for-all`). ",
            "Every action is available via `xqc` and `xqc-mcp`."
        );
        self.append_and_emit_message(
            assistant.id,
            ChatRole::Assistant,
            welcome.to_string(),
            None,
            Some(serde_json::json!({ "assistant_intro": true })),
        )?;

        Ok(serde_json::json!({ "session": assistant }))
    }

    async fn broadcast_prompt(
        self: &Arc<Self>,
        prompt: String,
        workspace_path: Option<String>,
        exclude_session_id: Option<SessionId>,
    ) -> Result<serde_json::Value, RpcError> {
        let trimmed = prompt.trim();
        if trimmed.is_empty() {
            return Err(RpcError::invalid(
                "broadcast prompt cannot be empty".to_string(),
            ));
        }

        let ws_filter = workspace_path
            .as_deref()
            .and_then(normalize_optional_workspace);
        let closed = self.closed_sessions.lock().clone();
        let candidates: Vec<SessionInfo> = self
            .ledger
            .list_sessions()?
            .into_iter()
            .filter(|s| {
                if closed.contains(&s.id)
                    || s.mode != SessionMode::Gui
                    || exclude_session_id == Some(s.id)
                    || s.role == SessionRole::Assistant
                    || self.adapters.get(s.agent).is_none()
                {
                    return false;
                }
                if let Some(ref target_ws) = ws_filter {
                    let sess_ws = normalize_optional_workspace(&s.workspace_path);
                    sess_ws.as_deref() == Some(target_ws.as_str())
                } else {
                    true
                }
            })
            .collect();

        let mut dispatched_ids = Vec::with_capacity(candidates.len());
        let mut blocked_ids = Vec::new();
        let user_msg = format!("[Broadcast] {trimmed}");

        for mut session in candidates {
            let sid = session.id;
            self.append_and_emit_message(
                sid,
                ChatRole::User,
                user_msg.clone(),
                None,
                Some(serde_json::json!({
                    "broadcast": true,
                    "workspace_filter": ws_filter,
                })),
            )?;
            let adapter_prompt = self.wrap_with_one_for_all(&session, user_msg.clone()).await;
            let _ = self.ledger.clear_retry(sid);
            self.retry_attempts.lock().remove(&sid);
            self.last_prompts.lock().insert(sid, adapter_prompt.clone());
            self.last_attachments.lock().remove(&sid);

            if let Some((reason, reset_at)) = self
                .check_provider_usage_guard(session.agent, session.model.as_deref())
                .await
            {
                self.pending_retries.lock().insert(
                    sid,
                    PendingRetryState {
                        prompt: adapter_prompt,
                        attachments: Vec::new(),
                        attempt: 0,
                    },
                );
                session.state = AgentState::Blocked {
                    kind: BlockedKind::QuotaLimit,
                    message: Some(reason.clone()),
                    resume_at: reset_at,
                };
                session.telemetry.rate_limit_resets_at = reset_at;
                session.updated_at = Utc::now();
                self.ledger.upsert_session(&session)?;
                self.append_and_emit_message(
                    sid,
                    ChatRole::System,
                    format!("Stopped by Usage Limit Guard: {reason}"),
                    None,
                    None,
                )?;
                let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                    session: session.clone(),
                });
                blocked_ids.push(sid);
                continue;
            }
            self.pending_retries.lock().remove(&sid);

            session.state = AgentState::Working {
                progress: None,
                message: Some(format!(
                    "Running broadcast turn ({})",
                    session.agent.as_str()
                )),
            };
            session.telemetry.rate_limit_resets_at = None;
            session.updated_at = Utc::now();
            self.ledger.upsert_session(&session)?;
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });

            self.spawn_gui_turn(session, adapter_prompt, Vec::new(), 0, 0, true);
            dispatched_ids.push(sid);
        }

        Ok(serde_json::json!({
            "dispatched_session_ids": dispatched_ids,
            "blocked_session_ids": blocked_ids,
            "count": dispatched_ids.len(),
        }))
    }

    fn set_session_knowledge_mode(
        &self,
        session_id: SessionId,
        mode: KnowledgeMode,
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;
        session.knowledge_mode = mode;
        session.updated_at = Utc::now();
        self.ledger.upsert_session(&session)?;
        let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
            session: session.clone(),
        });
        Ok(serde_json::json!({ "session": session }))
    }

    fn put_memory(
        &self,
        key: String,
        content: String,
        tags: Vec<String>,
        workspace_path: Option<String>,
        source_session_id: Option<SessionId>,
        source_agent: Option<AgentKind>,
    ) -> Result<serde_json::Value, RpcError> {
        let key = key.trim().to_string();
        let content = content.trim().to_string();
        if key.is_empty() {
            return Err(RpcError::invalid("memory key cannot be empty".to_string()));
        }
        if content.is_empty() {
            return Err(RpcError::invalid(
                "memory content cannot be empty".to_string(),
            ));
        }

        let ws_norm = workspace_path
            .as_deref()
            .and_then(normalize_optional_workspace);
        let clean_tags: Vec<String> = tags
            .into_iter()
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .collect();

        let now = Utc::now();
        let existing = self
            .ledger
            .list_memories(None, ws_norm.as_deref(), 500)?
            .into_iter()
            .find(|e| e.key == key && e.workspace_path == ws_norm);

        let entry = MemoryEntry {
            id: existing.as_ref().map(|e| e.id).unwrap_or_else(new_id),
            key,
            content,
            tags: clean_tags,
            workspace_path: ws_norm,
            source_session_id,
            source_agent,
            created_at: existing.as_ref().map(|e| e.created_at).unwrap_or(now),
            updated_at: now,
        };

        self.ledger.upsert_memory(&entry)?;
        let _ = self.events_tx.send(DaemonEvent::MemoryUpdated {
            entry: entry.clone(),
        });
        Ok(serde_json::to_value(entry)?)
    }

    fn delete_memory(&self, id: uuid::Uuid) -> Result<serde_json::Value, RpcError> {
        let deleted = self.ledger.delete_memory(id)?;
        if deleted {
            let _ = self.events_tx.send(DaemonEvent::MemoryDeleted { id });
        }
        Ok(serde_json::json!({
            "deleted": deleted,
            "id": id,
        }))
    }

    fn build_shepherd_context_block(&self, assistant: &SessionInfo) -> Result<String, RpcError> {
        let projects = self.ledger.list_projects()?;
        let closed = self.closed_sessions.lock().clone();
        let sessions: Vec<SessionInfo> = self
            .ledger
            .list_sessions()?
            .into_iter()
            .filter(|s| !closed.contains(&s.id))
            .collect();
        let ofa = self.ledger.get_one_for_all_config().unwrap_or_default();
        let memories = self
            .ledger
            .list_memories(None, None, 500)
            .unwrap_or_default();

        let mut out = String::new();
        out.push_str("[APP ASSISTANT · SHEPHERD CONTEXT]\n");
        out.push_str(&format!(
            "Assistant: {} (id: {}, agent: {})\n",
            assistant.label,
            assistant.id,
            assistant.agent.as_str()
        ));

        out.push_str(&format!("Projects ({}):\n", projects.len()));
        if projects.is_empty() {
            out.push_str("  (none registered)\n");
        } else {
            for p in &projects {
                out.push_str(&format!("- {} ({})\n", p.name, p.path));
            }
        }

        out.push_str(&format!("Active Threads ({}):\n", sessions.len()));
        if sessions.is_empty() {
            out.push_str("  (no active threads)\n");
        } else {
            for s in &sessions {
                let (state_str, blocker) = format_state_brief(&s.state);
                let blocker_suffix = blocker
                    .map(|b| format!(" | blocker: {b}"))
                    .unwrap_or_default();
                let parent_suffix = s
                    .parent_id
                    .map(|pid| format!(" | parent: {pid}"))
                    .unwrap_or_default();
                out.push_str(&format!(
                    "- {} | id: {} | role: {:?} | agent: {} | knowledge: {} | workspace: {} | state: {}{}{}\n",
                    s.label,
                    s.id,
                    s.role,
                    s.agent.as_str(),
                    s.knowledge_mode.as_str(),
                    s.workspace_path,
                    state_str,
                    blocker_suffix,
                    parent_suffix,
                ));
            }
        }

        let enabled_mcps: Vec<&str> = ofa
            .shared_mcp_servers
            .iter()
            .filter(|m| m.enabled)
            .map(|m| m.name.as_str())
            .collect();
        let max_mem_keys = 12;
        let mem_keys: Vec<&str> = memories
            .iter()
            .take(max_mem_keys)
            .map(|m| m.key.as_str())
            .collect();
        out.push_str(&format!(
            "One-for-All: {} (mcp={}, skills={}, memory={}, shared_mcps=[{}])\n",
            if ofa.enabled { "ON" } else { "OFF" },
            ofa.share_mcp,
            ofa.share_skills,
            ofa.share_memory,
            enabled_mcps.join(", ")
        ));
        if mem_keys.is_empty() {
            out.push_str("Shared Memory (0): (none)\n");
        } else {
            let more_suffix = if memories.len() > max_mem_keys {
                format!(" (+{} more)", memories.len() - max_mem_keys)
            } else {
                String::new()
            };
            out.push_str(&format!(
                "Shared Memory ({}): {}{}\n",
                memories.len(),
                mem_keys.join(", "),
                more_suffix
            ));
        }

        out.push_str(
            "Available xqc CLI commands (xqc and xqc-mcp are on PATH):\n\
             - xqc ls                                                # list active threads (IDs, titles, status, roles)\n\
             - xqc project add <path> [--name <name>] | xqc project list | xqc project remove <path>\n\
             - xqc new --agent <agy|claude|codex|pi|opencode> --workspace <dir> [--label <label>]\n\
             - xqc swarm start --workspace <dir> \"<goal>\" [--agents agy,claude,codex] [--pattern fanout|tournament|rat|redteam]\n\
             - xqc meeting <root_id> \"<topic>\"                       # open an emergency sync room for an orchestrator swarm\n\
             - xqc send <id> \"<msg>\" --wait | xqc wait <id>          # send a prompt and await completion\n\
             - xqc messages <id> [--tail N]                          # read a thread's chat transcript\n\
             - xqc broadcast \"<msg>\" [--workspace <dir>]             # message all active GUI threads in parallel\n\
             - xqc memory set <key> \"<content>\" [--tag <t>] | xqc memory list [--query <q>] | xqc memory search <q>\n\
             - xqc one-for-all status | xqc one-for-all on | xqc one-for-all off\n\
             Orchestration & Swarming Guidance:\n\
             - You control the live xQcode app directly via these `xqc` CLI commands and `xqc-mcp` tools.\n\
             - When a task has independent parallelizable subtasks (especially when Mega Mode, swarming, or multi-agent work is requested), spawn parallel child workers via `xqc swarm start --workspace <dir> \"<goal>\"` rather than doing everything sequentially yourself; then track progress with `xqc ps` / `xqc messages <id>` and coordinate via `xqc meeting <root_id> \"<topic>\"` or `xqc send <id> \"<msg>\" --wait`.",
        );

        Ok(out)
    }

    async fn build_one_for_all_context_block(&self, session: &SessionInfo) -> Option<String> {
        let ofa = self.ledger.get_one_for_all_config().unwrap_or_default();
        if !ofa.enabled || ofa.effective_mode(session) != KnowledgeMode::OneForAll {
            return None;
        }

        let mut sections: Vec<String> = Vec::new();

        if ofa.share_memory {
            let ws_filter = if session.role == SessionRole::Assistant {
                None
            } else {
                normalize_optional_workspace(&session.workspace_path)
            };
            let memories = self
                .ledger
                .list_memories(None, ws_filter.as_deref(), 8)
                .unwrap_or_default();
            if !memories.is_empty() {
                let mut lines = Vec::with_capacity(memories.len() + 1);
                lines.push("Shared Memory:".to_string());
                for mem in &memories {
                    let tags_suffix = if mem.tags.is_empty() {
                        String::new()
                    } else {
                        format!(" [{}]", mem.tags.join(", "))
                    };
                    lines.push(format!(
                        "- {}{}: {}",
                        mem.key,
                        tags_suffix,
                        summarize_text(&mem.content, 160)
                    ));
                }
                sections.push(lines.join("\n"));
            }
        }

        if ofa.share_mcp {
            let mcp_names: Vec<&str> = ofa
                .shared_mcp_servers
                .iter()
                .filter(|s| s.enabled && !s.name.trim().is_empty())
                .map(|s| s.name.as_str())
                .collect();
            if !mcp_names.is_empty() {
                sections.push(format!("Shared MCP: {}", mcp_names.join(", ")));
            }
        }

        if ofa.share_skills {
            let ws_path = PathBuf::from(&session.workspace_path);
            let skills =
                discover_skills_with_timeout(ws_path, SKILLS_DISCOVERY_PROMPT_TIMEOUT).await;
            if !skills.is_empty() {
                let max_names = 10;
                let names: Vec<&str> = skills
                    .iter()
                    .take(max_names)
                    .map(|s| s.name.as_str())
                    .collect();
                let more = if skills.len() > max_names {
                    format!(" (+{} more)", skills.len() - max_names)
                } else {
                    String::new()
                };
                sections.push(format!(
                    "Shared Skills ({}): {}{}",
                    skills.len(),
                    names.join(", "),
                    more
                ));
            }
        }

        if sections.is_empty() {
            return None;
        }

        Some(format!(
            "[ONE-FOR-ALL SHARED KNOWLEDGE]\n{}",
            sections.join("\n")
        ))
    }

    async fn wrap_with_one_for_all(&self, session: &SessionInfo, prompt: String) -> String {
        match self.build_one_for_all_context_block(session).await {
            Some(ofa) => format!("{ofa}\n\n{prompt}"),
            None => prompt,
        }
    }
}

async fn discover_skills_blocking_with_timeout<F>(
    workspace_label: &Path,
    timeout: Duration,
    discover_fn: F,
) -> Vec<SkillEntry>
where
    F: FnOnce() -> Vec<SkillEntry> + Send + 'static,
{
    match tokio::time::timeout(timeout, tokio::task::spawn_blocking(discover_fn)).await {
        Ok(Ok(skills)) => skills,
        Ok(Err(join_err)) => {
            tracing::warn!(
                workspace = %workspace_label.display(),
                "discover_skills blocking task failed: {join_err}"
            );
            Vec::new()
        }
        Err(_) => {
            tracing::warn!(
                workspace = %workspace_label.display(),
                timeout_ms = timeout.as_millis() as u64,
                "discover_skills timed out; continuing without skill list"
            );
            Vec::new()
        }
    }
}

async fn discover_skills_with_timeout(
    workspace_path: PathBuf,
    timeout: Duration,
) -> Vec<SkillEntry> {
    let ws_for_log = workspace_path.clone();
    discover_skills_blocking_with_timeout(&ws_for_log, timeout, move || {
        CustomizationHub::new().discover_skills(&workspace_path)
    })
    .await
}

async fn find_binary_in_path_async(binary_name: &'static str) -> Option<PathBuf> {
    match tokio::time::timeout(
        DISCOVERY_TIMEOUT,
        tokio::task::spawn_blocking(move || find_binary_in_path(binary_name)),
    )
    .await
    {
        Ok(Ok(found)) => found,
        Ok(Err(err)) => {
            tracing::warn!(
                binary = binary_name,
                "find_binary_in_path blocking task failed: {err}"
            );
            None
        }
        Err(_) => {
            tracing::warn!(binary = binary_name, "find_binary_in_path timed out");
            None
        }
    }
}

fn spawn_quota_retry_loop(state: &Arc<DaemonState>) {
    let weak: Weak<DaemonState> = Arc::downgrade(state);
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(250));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            ticker.tick().await;
            let Some(state) = weak.upgrade() else {
                break;
            };
            if state.is_shutdown() {
                break;
            }
            state.process_due_quota_retries().await;
        }
    });
}

fn trusted_workspaces_file_path() -> Option<PathBuf> {
    dirs::home_dir().map(|h| h.join(".xqcode").join("trusted_workspaces.json"))
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn is_workspace_in_trust_file(workspace_path: &Path, trust_file: &Path) -> bool {
    let Ok(raw) = std::fs::read_to_string(trust_file) else {
        return false;
    };
    let Ok(val) = serde_json::from_str::<serde_json::Value>(&raw) else {
        tracing::warn!(
            path = %trust_file.display(),
            "ignoring malformed trusted_workspaces.json"
        );
        return false;
    };
    let entries = val
        .as_array()
        .or_else(|| val.get("trusted").and_then(|v| v.as_array()))
        .or_else(|| val.get("workspaces").and_then(|v| v.as_array()));
    let Some(entries) = entries else {
        return false;
    };

    let target = canonicalize_or_self(workspace_path);
    entries
        .iter()
        .filter_map(|v| v.as_str())
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .any(|entry| canonicalize_or_self(Path::new(entry)) == target)
}

fn is_workspace_trusted(workspace_path: &Path, config_trust: bool) -> bool {
    if config_trust {
        return true;
    }
    if let Ok(val) = std::env::var("XQCODE_TRUST_WORKSPACE")
        && matches!(
            val.trim().to_ascii_lowercase().as_str(),
            "1" | "true" | "yes"
        )
    {
        return true;
    }
    if let Some(trust_file) = trusted_workspaces_file_path()
        && is_workspace_in_trust_file(workspace_path, &trust_file)
    {
        return true;
    }
    false
}

fn load_overlay_pipeline(workspace_path: &Path, trust_workspace_plugins: bool) -> OverlayPipeline {
    let mut pipeline = OverlayPipeline::new();

    // Global user plugins in ~/.xqcode/plugins/ are trusted user-level configuration.
    let global_plugins_dir = dirs::home_dir().map(|h| h.join(".xqcode").join("plugins"));
    if let Some(ref global_dir) = global_plugins_dir
        && global_dir.is_dir()
    {
        match discover_plugins(global_dir) {
            Ok(plugins) => pipeline.register_plugins(plugins),
            Err(err) => tracing::warn!(
                path = %global_dir.display(),
                "failed loading global ~/.xqcode/plugins: {err}"
            ),
        }
    }

    let agents_dir = workspace_path.join(".agents");
    let has_ws_hooks = agents_dir.join("hooks.json").is_file();
    let ws_plugins_dir = workspace_path.join(".xqcode").join("plugins");
    let same_as_global = global_plugins_dir
        .as_ref()
        .is_some_and(|g| canonicalize_or_self(g) == canonicalize_or_self(&ws_plugins_dir));
    let has_ws_plugins = !same_as_global && ws_plugins_dir.is_dir();

    if !has_ws_hooks && !has_ws_plugins {
        return pipeline;
    }

    if !is_workspace_trusted(workspace_path, trust_workspace_plugins) {
        tracing::warn!(
            workspace = %workspace_path.display(),
            "skipping untrusted workspace-local .agents/hooks.json / .xqcode/plugins; \
             trust via XQCODE_TRUST_WORKSPACE=1 or ~/.xqcode/trusted_workspaces.json"
        );
        return pipeline;
    }

    if has_ws_hooks {
        match discover_antigravity_hooks(&agents_dir) {
            Ok(plugins) => pipeline.register_plugins(plugins),
            Err(err) => tracing::warn!(
                path = %agents_dir.display(),
                "failed loading .agents/hooks.json: {err}"
            ),
        }
    }

    if has_ws_plugins {
        match discover_plugins(&ws_plugins_dir) {
            Ok(plugins) => pipeline.register_plugins(plugins),
            Err(err) => tracing::warn!(
                path = %ws_plugins_dir.display(),
                "failed loading .xqcode/plugins: {err}"
            ),
        }
    }

    pipeline
}

fn plan_swarm_workers(
    mission: &str,
    pattern: &SwarmPattern,
    agents: &[AgentKind],
) -> Vec<(String, AgentKind, String)> {
    let default_pool = [AgentKind::Agy, AgentKind::Claude, AgentKind::Codex];
    let pool: &[AgentKind] = if agents.is_empty() {
        &default_pool
    } else {
        agents
    };

    match pattern {
        SwarmPattern::ParallelFanOut => pool
            .iter()
            .enumerate()
            .map(|(i, &agent)| {
                let role = format!("worker-{}-{}", i + 1, agent.as_str());
                (role, agent, mission.to_string())
            })
            .collect(),

        SwarmPattern::TournamentBestOfN { versions } => {
            let n = (*versions).max(1);
            (0..n)
                .map(|i| {
                    let agent = pool[i % pool.len()];
                    let role = format!("v{}", i + 1);
                    let prompt = format!("[Tournament {role}/{n}] {mission}");
                    (role, agent, prompt)
                })
                .collect()
        }

        SwarmPattern::AdversarialRatFuzz { seeds } => {
            let n = (*seeds).max(1);
            (0..n)
                .map(|i| {
                    let agent = pool[i % pool.len()];
                    let role = format!("rat-{}", i + 1);
                    let prompt = format!("[Adversarial Rat {role}] {mission}");
                    (role, agent, prompt)
                })
                .collect()
        }

        SwarmPattern::CrossModelRedTeam => {
            let count = pool.len().max(2);
            (0..count)
                .map(|i| {
                    let agent = pool[i % pool.len()];
                    let role = if i == 0 {
                        format!("builder-{}", agent.as_str())
                    } else {
                        format!("redteam-{}-{}", i, agent.as_str())
                    };
                    let prompt = format!("[{role}] {mission}");
                    (role, agent, prompt)
                })
                .collect()
        }
    }
}

struct OrchestratedWorkerPlan {
    slug: String,
    label: String,
    task_summary: String,
    agent: AgentKind,
    model: Option<String>,
    owned_paths: Vec<String>,
    prompt: String,
}

fn rewrite_agent_suffix_in_label(label: &str, old: AgentKind, new: AgentKind) -> String {
    let old_suffix = format!(" · {}", old.as_str());
    if let Some(prefix) = label.strip_suffix(&old_suffix) {
        return format!("{prefix} · {}", new.as_str());
    }
    let old_paren = format!(" ({})", old.as_str());
    if let Some(prefix) = label.strip_suffix(&old_paren) {
        return format!("{prefix} ({})", new.as_str());
    }
    label.to_string()
}

fn is_specific_model_error(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("model not found")
        || lower.contains("unknown model")
        || lower.contains("invalid model")
        || lower.contains("unsupported model")
        || lower.contains("model_not_found")
        || (lower.contains("model")
            && (lower.contains("unavailable") || lower.contains("not available")))
}

fn is_model_or_provider_unavailable_error(msg: &str) -> bool {
    if is_specific_model_error(msg) {
        return true;
    }
    let lower = msg.to_ascii_lowercase();
    lower.contains("not installed")
        || lower.contains("not found on path")
        || lower.contains("no such file or directory")
        || lower.contains("failed spawning")
        || lower.contains("api key")
        || lower.contains("api_key")
        || lower.contains("unauthorized")
        || lower.contains("unauthenticated")
        || lower.contains("authentication")
        || lower.contains("not logged in")
        || lower.contains("login required")
        || lower.contains("forbidden")
        || lower.contains("401")
        || lower.contains("403")
        || lower.contains("503")
        || lower.contains("service unavailable")
        || lower.contains("exited with status")
}

fn scan_workspace_overview(ws: &Path, max_entries: usize) -> String {
    let mut entries = Vec::new();
    let Ok(rd) = std::fs::read_dir(ws) else {
        return "(unable to list workspace)".to_string();
    };
    let mut names: Vec<(String, bool)> = rd
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().to_string_lossy().into_owned();
            if name.starts_with('.') || name == "target" || name == "node_modules" {
                return None;
            }
            let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
            Some((name, is_dir))
        })
        .collect();
    names.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    for (name, is_dir) in names.into_iter().take(max_entries) {
        if is_dir {
            entries.push(format!("{name}/"));
            if let Ok(sub_rd) = std::fs::read_dir(ws.join(&name)) {
                let mut sub: Vec<String> = sub_rd
                    .flatten()
                    .filter_map(|e| {
                        let s = e.file_name().to_string_lossy().into_owned();
                        (!s.starts_with('.')).then_some(s)
                    })
                    .collect();
                sub.sort();
                for s in sub.into_iter().take(8) {
                    if entries.len() >= max_entries {
                        break;
                    }
                    entries.push(format!("  {name}/{s}"));
                }
            }
        } else {
            entries.push(name);
        }
        if entries.len() >= max_entries {
            break;
        }
    }
    if entries.is_empty() {
        "(empty workspace)".to_string()
    } else {
        entries.join("\n")
    }
}

fn build_orchestrator_planning_prompt(
    mission: &str,
    workspace_path: &str,
    workspace_overview: &str,
    healthy_pool: &[AgentKind],
    max_workers: usize,
    pattern: &SwarmPattern,
    policy: &ModelPolicyConfig,
) -> String {
    let providers_list = healthy_pool
        .iter()
        .map(|a| {
            let enabled = policy.enabled_models_for(*a);
            if enabled.is_empty() {
                format!("`{}` ({})", a.as_str(), a.display_name())
            } else {
                format!(
                    "`{}` ({}; allowed models: `{}`)",
                    a.as_str(),
                    a.display_name(),
                    enabled.join("`, `")
                )
            }
        })
        .collect::<Vec<_>>()
        .join("\n- ");
    let disabled_section = if policy.disabled_models.is_empty() {
        String::new()
    } else {
        format!(
            "\n## Disabled Models (STRICTLY FORBIDDEN — NEVER assign these)\n`{}`\n",
            policy.disabled_models.join("`, `")
        )
    };
    format!(
        "You are the **Swarm Orchestrator** for xQcode. Do NOT edit files directly during this planning step.\n\
Your job is to decompose the user's mission into 1 to {max_workers} concrete, non-overlapping worker tasks, choose the best available provider/agent and enabled model for each task, and write explicit, actionable instructions so every worker knows EXACTLY what to build, which files it owns, and how to verify its work.\n\n\
## Mission\n{mission}\n\n\
## Workspace (`{workspace_path}`)\n```\n{workspace_overview}\n```\n\n\
## Available Healthy Providers & Allowed Models\n- {providers_list}\n\
Pattern: `{pattern:?}`\n{disabled_section}\n\
## Required Output Format\n\
Respond ONLY with a single JSON object (no markdown prose outside the JSON block):\n\
```json\n\
{{\n\
  \"summary\": \"One-sentence orchestration strategy\",\n\
  \"tasks\": [\n\
    {{\n\
      \"slug\": \"short-kebab-id\",\n\
      \"title\": \"Concrete Task Title\",\n\
      \"agent\": \"{}\",\n\
      \"model\": null,\n\
      \"task_summary\": \"Concise 1-line summary of this worker's exact deliverable\",\n\
      \"owned_paths\": [\"path/to/file_or_dir\"],\n\
      \"instructions\": \"Step-by-step instructions telling this worker EXACTLY what to inspect, implement, avoid touching, and verify.\"\n\
    }}\n\
  ]\n\
}}\n\
```\n\
Rules:\n\
1. Every `agent` MUST be one of the available healthy providers listed above, and any `model` MUST be one of its allowed models (NEVER any disabled model).\n\
2. Every worker MUST have distinct, concrete, actionable `instructions` — never duplicate the raw mission across generic roles.\n\
3. Keep `owned_paths` disjoint across workers so parallel edits do not collide.\n\
4. Only spawn as many workers as there are genuinely independent subtasks (1..={max_workers}).",
        healthy_pool.first().map(|a| a.as_str()).unwrap_or("agy")
    )
}

fn parse_agent_token(raw: &str) -> Option<AgentKind> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Some(AgentKind::Agy),
        "claude" | "anthropic" => Some(AgentKind::Claude),
        "codex" | "openai" => Some(AgentKind::Codex),
        "pi" => Some(AgentKind::Pi),
        "opencode" | "open_code" | "open-code" => Some(AgentKind::OpenCode),
        _ => None,
    }
}

fn extract_json_object(raw: &str) -> Option<&str> {
    if let Some(fence_start) = raw.find("```json") {
        let after = &raw[fence_start + "```json".len()..];
        if let Some(fence_end) = after.find("```") {
            return Some(after[..fence_end].trim());
        }
    }
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then_some(raw[start..=end].trim())
}

fn sanitize_slug(raw: &str, fallback_idx: usize) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches('-').to_string();
    if trimmed.is_empty() {
        format!("task-{}", fallback_idx + 1)
    } else {
        trimmed.chars().take(24).collect()
    }
}

fn parse_orchestrator_plan_json(
    raw: &str,
    healthy_pool: &[AgentKind],
    mission: &str,
    max_workers: usize,
    policy: &ModelPolicyConfig,
) -> Option<(Option<String>, Vec<OrchestratedWorkerPlan>)> {
    let json_str = extract_json_object(raw)?;
    let val: serde_json::Value = serde_json::from_str(json_str).ok()?;
    let tasks = val.get("tasks")?.as_array()?;
    if tasks.is_empty() || healthy_pool.is_empty() {
        return None;
    }

    let summary = val
        .get("summary")
        .and_then(|v| v.as_str())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());

    let mut plans = Vec::new();
    for (idx, item) in tasks.iter().take(max_workers.max(1)).enumerate() {
        let title = item
            .get("title")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("Worker Task")
            .to_string();
        let slug = item
            .get("slug")
            .and_then(|v| v.as_str())
            .map(|s| sanitize_slug(s, idx))
            .unwrap_or_else(|| sanitize_slug(&title, idx));
        let requested_agent = item
            .get("agent")
            .and_then(|v| v.as_str())
            .and_then(parse_agent_token);
        let agent = match requested_agent {
            Some(a) if healthy_pool.contains(&a) => a,
            _ => healthy_pool[idx % healthy_pool.len()],
        };
        let raw_model = item
            .get("model")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string);
        let model = match policy.resolve_dispatch_model(agent, raw_model.as_deref()) {
            Ok(resolved) => resolved,
            Err(_) => policy.resolve_dispatch_model(agent, None).ok().flatten(),
        };
        let owned_paths: Vec<String> = item
            .get("owned_paths")
            .and_then(|v| v.as_array())
            .map(|arr| {
                arr.iter()
                    .filter_map(|p| p.as_str().map(str::trim).filter(|s| !s.is_empty()))
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        let task_summary = item
            .get("task_summary")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(&title)
            .to_string();
        let instructions = item
            .get("instructions")
            .and_then(|v| v.as_str())
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)?;

        let paths_section = if owned_paths.is_empty() {
            String::new()
        } else {
            format!("\nOwned Paths: {}", owned_paths.join(", "))
        };
        let prompt = format!(
            "[Worker Task: {title} | Assigned Agent: {}]{paths_section}\n\
Overall Mission: {mission}\n\n\
## Your Specific Assignment\n{instructions}\n\n\
Focus strictly on your assigned scope, verify your changes with tests/builds, and report a concise summary of files changed and test results when done.",
            agent.display_name()
        );
        plans.push(OrchestratedWorkerPlan {
            slug,
            label: format!("{title} · {}", agent.as_str()),
            task_summary,
            agent,
            model,
            owned_paths,
            prompt,
        });
    }

    if plans.is_empty() {
        None
    } else {
        Some((summary, plans))
    }
}

#[cfg(not(test))]
fn load_model_policy_from_desktop_prefs() -> Option<ModelPolicyConfig> {
    let path = dirs::home_dir()?.join(".xqcode").join("preferences.json");
    let raw = std::fs::read_to_string(path).ok()?;
    let val: serde_json::Value = serde_json::from_str(&raw).ok()?;
    let disabled_models: Vec<String> = val
        .get("hidden_models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    let recent_models: Vec<String> = val
        .get("recent_models")
        .and_then(|v| v.as_array())
        .map(|arr| {
            arr.iter()
                .filter_map(|item| item.as_str().map(ToString::to_string))
                .collect()
        })
        .unwrap_or_default();
    if disabled_models.is_empty() && recent_models.is_empty() {
        return None;
    }
    Some(
        ModelPolicyConfig {
            disabled_models,
            recent_models,
            catalog: std::collections::BTreeMap::new(),
        }
        .sanitized(),
    )
}

fn split_mission_subtasks(mission: &str, max_parts: usize) -> Vec<String> {
    let mut clauses: Vec<String> = Vec::new();
    for raw in mission.split(['\n', ';', '.']) {
        let trimmed = raw.trim().trim_start_matches(['-', '*', '•']).trim();
        let lower = trimmed.to_ascii_lowercase();
        let cleaned = if let Some(rest) = lower.strip_prefix("also ") {
            trimmed[trimmed.len() - rest.len()..].trim()
        } else {
            trimmed
        };
        if cleaned.len() >= 10 {
            clauses.push(cleaned.to_string());
        }
    }
    if clauses.len() <= 1 || max_parts <= 1 {
        return Vec::new();
    }
    clauses.truncate(max_parts);
    clauses
}

fn plan_orchestrated_workers(
    mission: &str,
    pattern: &SwarmPattern,
    agents: &[AgentKind],
) -> Vec<OrchestratedWorkerPlan> {
    let short_mission = summarize_text(mission, 72);
    match pattern {
        SwarmPattern::ParallelFanOut => {
            if agents.len() == 1 {
                let agent = agents[0];
                let task_summary = format!("Implement & verify: {short_mission}");
                return vec![OrchestratedWorkerPlan {
                    slug: "core".to_string(),
                    label: format!("Core · {}", agent.as_str()),
                    task_summary: task_summary.clone(),
                    agent,
                    model: None,
                    owned_paths: Vec::new(),
                    prompt: format!(
                        "[Worker Task: Core Implementation]\nOverall Mission: {mission}\n\n\
## Your Specific Assignment\n\
1. Inspect the relevant modules and root causes for this mission.\n\
2. Implement the complete fix/feature cleanly.\n\
3. Add unit/integration tests and verify the build passes with zero warnings."
                    ),
                }];
            }

            // If the mission contains multiple distinct requirements/clauses, assign each worker
            // its own concrete subtask instead of duplicating the same prompt across generic roles!
            let subtasks = split_mission_subtasks(mission, agents.len());
            if subtasks.len() >= 2 {
                return subtasks
                    .into_iter()
                    .enumerate()
                    .map(|(i, sub)| {
                        let agent = agents[i % agents.len()];
                        let short_sub = summarize_text(&sub, 42);
                        let slug = sanitize_slug(&short_sub, i);
                        let title = format!("Task {}", i + 1);
                        OrchestratedWorkerPlan {
                            slug,
                            label: format!("{short_sub} · {}", agent.as_str()),
                            task_summary: sub.clone(),
                            agent,
                            model: None,
                            owned_paths: Vec::new(),
                            prompt: format!(
                                "[Worker Task: {title} | Focus: {short_sub}]\n\
Overall Mission: {mission}\n\n\
## Your Specific Assignment\n\
Focus specifically on this part of the mission:\n- {sub}\n\n\
Inspect the codebase for this specific requirement, implement the complete solution cleanly without colliding with unrelated subtasks, and verify with targeted tests."
                            ),
                        }
                    })
                    .collect();
            }

            const TRACKS: &[(&str, &str, &str, &str)] = &[
                (
                    "core",
                    "Core",
                    "Core implementation & architecture",
                    "Design and implement the core functionality/fix for this mission. Focus on clean architecture, data types, and main code paths; leave standalone regression/edge-case test suites to the Tests worker.",
                ),
                (
                    "tests",
                    "Tests",
                    "Tests, edge cases & verification",
                    "Write thorough unit/integration tests and edge-case checks for this mission, run the test suite, and identify any failing invariants or regressions.",
                ),
                (
                    "integration",
                    "Integration",
                    "Integration, wiring & UI/CLI polish",
                    "Wire end-to-end integration points (UI/CLI/RPC/config), ensure smooth UX and error handling, and verify all components connect cleanly.",
                ),
                (
                    "hardening",
                    "Hardening",
                    "Performance, security & edge-case audit",
                    "Audit for security issues, race conditions, error paths, memory/layout bounds, and performance bottlenecks related to this mission.",
                ),
            ];
            agents
                .iter()
                .enumerate()
                .map(|(i, &agent)| {
                    let (slug, title, track_desc, concrete_steps) = if i < TRACKS.len() {
                        (
                            TRACKS[i].0.to_string(),
                            TRACKS[i].1.to_string(),
                            TRACKS[i].2.to_string(),
                            TRACKS[i].3.to_string(),
                        )
                    } else {
                        (
                            format!("worker-{}", i + 1),
                            format!("Worker {}", i + 1),
                            format!("Parallel workstream #{}", i + 1),
                            "Take ownership of an independent slice of this mission, implement it cleanly, and verify with tests.".to_string(),
                        )
                    };
                    let task_summary = format!("{track_desc}: {short_mission}");
                    OrchestratedWorkerPlan {
                        slug,
                        label: format!("{title} · {}", agent.as_str()),
                        task_summary: task_summary.clone(),
                        agent,
                        model: None,
                        owned_paths: Vec::new(),
                        prompt: format!(
                            "[Worker Role: {title} | Ownership: {track_desc}]\n\
Overall Mission: {mission}\n\n\
## Your Specific Assignment\n{concrete_steps}"
                        ),
                    }
                })
                .collect()
        }

        SwarmPattern::TournamentBestOfN { versions } => {
            let n = (*versions).max(1);
            (0..n)
                .map(|i| {
                    let agent = agents[i % agents.len()];
                    let slug = format!("v{}", i + 1);
                    let task_summary = format!("Tournament candidate {slug}/{n}: {short_mission}");
                    OrchestratedWorkerPlan {
                        slug: slug.clone(),
                        label: format!("Candidate {} · {}", slug.to_uppercase(), agent.as_str()),
                        task_summary,
                        agent,
                        model: None,
                        owned_paths: Vec::new(),
                        prompt: format!(
                            "[Tournament Candidate {slug}/{n}]\nMission: {mission}\n\nImplement your best independent end-to-end solution and prove it passes all tests."
                        ),
                    }
                })
                .collect()
        }

        SwarmPattern::AdversarialRatFuzz { seeds } => {
            let n = (*seeds).max(1);
            (0..n)
                .map(|i| {
                    let agent = agents[i % agents.len()];
                    let slug = format!("rat-{}", i + 1);
                    let task_summary =
                        format!("Adversarial fuzz/edge-case hunt ({slug}): {short_mission}");
                    OrchestratedWorkerPlan {
                        slug: slug.clone(),
                        label: format!("Rat {} · {}", i + 1, agent.as_str()),
                        task_summary,
                        agent,
                        model: None,
                        owned_paths: Vec::new(),
                        prompt: format!(
                            "[Adversarial Rat {slug}]\nMission: {mission}\n\nActively hunt counterexamples, edge cases, panics, and regressions; turn every bug into a permanent test."
                        ),
                    }
                })
                .collect()
        }

        SwarmPattern::CrossModelRedTeam => {
            let count = agents.len().max(2);
            (0..count)
                .map(|i| {
                    let agent = agents[i % agents.len()];
                    let (slug, title, track_desc, guidance) = if i == 0 {
                        (
                            format!("builder-{}", agent.as_str()),
                            "Builder".to_string(),
                            "Primary implementation builder".to_string(),
                            "Implement the primary solution cleanly and verify it compiles and passes tests.",
                        )
                    } else {
                        (
                            format!("redteam-{}-{}", i, agent.as_str()),
                            format!("RedTeam {i}"),
                            format!("Adversarial reviewer #{i} hunting flaws & regressions"),
                            "Critically review the codebase and mission for edge cases, security flaws, and broken assumptions; propose concrete fixes and regression tests.",
                        )
                    };
                    let task_summary = format!("{track_desc}: {short_mission}");
                    OrchestratedWorkerPlan {
                        slug,
                        label: format!("{title} · {}", agent.as_str()),
                        task_summary,
                        agent,
                        model: None,
                        owned_paths: Vec::new(),
                        prompt: format!(
                            "[{title}: {track_desc}]\nOverall Mission: {mission}\n\n## Your Specific Assignment\n{guidance}"
                        ),
                    }
                })
                .collect()
        }
    }
}

fn summarize_text(input: &str, max_chars: usize) -> String {
    let collapsed = input.split_whitespace().collect::<Vec<_>>().join(" ");
    if max_chars == 0 {
        return String::new();
    }
    for (count, (idx, _)) in collapsed.char_indices().enumerate() {
        if count == max_chars {
            return format!("{}...", collapsed[..idx].trim_end());
        }
    }
    collapsed
}

fn format_state_brief(state: &AgentState) -> (String, Option<String>) {
    match state {
        AgentState::Idle => ("idle".to_string(), None),
        AgentState::Working { progress, message } => {
            let desc = match (progress, message.as_deref()) {
                (Some(p), Some(m)) => format!("working ({p}%: {})", summarize_text(m, 64)),
                (Some(p), None) => format!("working ({p}%)"),
                (None, Some(m)) => format!("working ({})", summarize_text(m, 64)),
                (None, None) => "working".to_string(),
            };
            (desc, None)
        }
        AgentState::Blocked { kind, message, .. } => {
            let detail = message
                .as_deref()
                .map(|m| summarize_text(m, 96))
                .unwrap_or_else(|| format!("{kind:?}"));
            ("blocked".to_string(), Some(format!("{kind:?}: {detail}")))
        }
        AgentState::Done { summary } => {
            let desc = summary
                .as_deref()
                .map(|s| format!("done ({})", summarize_text(s, 72)))
                .unwrap_or_else(|| "done".to_string());
            (desc, None)
        }
        AgentState::Error { message } => ("error".to_string(), Some(summarize_text(message, 96))),
    }
}

fn is_meeting_trigger(prompt: &str) -> bool {
    let lower = prompt.to_ascii_lowercase();
    lower.contains("emergency meeting")
        || lower.contains("all hands")
        || lower.contains("all-hands")
        || lower.contains("standup")
        || lower.contains("stand-up")
        || contains_phrase_bounded(&lower, "meeting")
}

fn has_redirect_action_keyword(prompt_lower: &str) -> bool {
    const REDIRECT_ACTIONS: &[&str] = &[
        "adjust",
        "switch",
        "fix",
        "unblock",
        "stop",
        "focus",
        "reassign",
        "redirect",
        "pivot",
        "pause",
        "retry",
        "prioritize",
    ];
    prompt_lower
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|tok| !tok.is_empty())
        .any(|tok| REDIRECT_ACTIONS.iter().any(|kw| tok.starts_with(kw)))
}

fn contains_phrase_bounded(haystack: &str, needle: &str) -> bool {
    if needle.is_empty() {
        return false;
    }
    let bytes = haystack.as_bytes();
    let mut start = 0;
    while let Some(rel) = haystack[start..].find(needle) {
        let pos = start + rel;
        let end = pos + needle.len();
        let left_ok = pos == 0 || !bytes[pos - 1].is_ascii_alphanumeric();
        let right_ok = end == bytes.len() || !bytes[end].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        start = pos + 1;
        while start < haystack.len() && !haystack.is_char_boundary(start) {
            start += 1;
        }
    }
    false
}

fn match_redirected_workers(prompt: &str, children: &[SessionInfo]) -> Vec<SessionInfo> {
    if children.is_empty() {
        return Vec::new();
    }
    let prompt_lower = prompt.to_ascii_lowercase();
    if !has_redirect_action_keyword(&prompt_lower) {
        return Vec::new();
    }

    const STOPWORDS: &[&str] = &[
        "worker",
        "workers",
        "agent",
        "agents",
        "swarm",
        "session",
        "task",
        "track",
        "mock",
        "candidate",
    ];

    // Pass 1: match by specific worker label or role prefix.
    let mut matched: Vec<SessionInfo> = Vec::new();
    for worker in children {
        let label_lower = worker.label.to_ascii_lowercase();
        let role_prefix = label_lower.split('·').next().unwrap_or("").trim();
        let label_hit = contains_phrase_bounded(&prompt_lower, &label_lower)
            || (!role_prefix.is_empty() && contains_phrase_bounded(&prompt_lower, role_prefix))
            || role_prefix
                .split(|c: char| !c.is_ascii_alphanumeric() && c != '-')
                .filter(|tok| tok.len() >= 4 && !STOPWORDS.contains(tok))
                .any(|tok| contains_phrase_bounded(&prompt_lower, tok));
        if label_hit {
            matched.push(worker.clone());
        }
    }

    if !matched.is_empty() {
        return matched;
    }

    // Pass 2: fallback to matching by agent name (e.g. "tell claude to fix...").
    for worker in children {
        if contains_phrase_bounded(&prompt_lower, worker.agent.as_str()) {
            matched.push(worker.clone());
        }
    }
    matched
}

fn is_ephemeral_worktree_path(path: &str) -> bool {
    path.contains("/.xqcode/worktrees/") || path.contains("\\.xqcode\\worktrees\\")
}

fn canonical_project_root(path: &str) -> String {
    if let Some((prefix, _)) = path.split_once("/.xqcode/worktrees/") {
        let trimmed = prefix.trim_end_matches('/');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Some((prefix, _)) = path.split_once("\\.xqcode\\worktrees\\") {
        let trimmed = prefix.trim_end_matches('\\');
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    path.to_string()
}

fn detect_verification_command(workspace: &Path) -> Option<String> {
    if workspace.join("Cargo.toml").is_file() {
        return Some("cargo test".to_string());
    }
    if workspace.join("package.json").is_file() {
        return Some("npm test".to_string());
    }
    if workspace.join("pyproject.toml").is_file() || workspace.join("pytest.ini").is_file() {
        return Some("pytest".to_string());
    }
    if workspace.join("go.mod").is_file() {
        return Some("go test ./...".to_string());
    }
    if workspace.join("Makefile").is_file() {
        return Some("make test".to_string());
    }
    None
}

fn tail_summary(raw: &str, max_chars: usize) -> String {
    let trimmed = raw.trim();
    let count = trimmed.chars().count();
    if count <= max_chars {
        return trimmed.to_string();
    }
    let skip = count.saturating_sub(max_chars);
    let tail: String = trimmed.chars().skip(skip).collect();
    format!("…{tail}")
}

fn normalize_project_path(raw: &str) -> Result<String, RpcError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(RpcError::invalid(
            "project path cannot be empty".to_string(),
        ));
    }
    let normalized = trimmed.trim_end_matches(['/', '\\']);
    if normalized.is_empty() {
        return Err(RpcError::invalid(
            "project path cannot be root '/'".to_string(),
        ));
    }
    Ok(normalized.to_string())
}

fn normalize_optional_workspace(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let stripped = trimmed.trim_end_matches(['/', '\\']);
    if stripped.is_empty() {
        Some("/".to_string())
    } else {
        Some(stripped.to_string())
    }
}

fn resolve_host_name() -> String {
    if let Ok(name) = std::env::var("HOSTNAME") {
        let trimmed = name.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    if let Ok(raw) = std::fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_string();
        }
    }
    "local".to_string()
}

struct RpcError {
    code: i32,
    message: String,
}

impl RpcError {
    fn invalid(message: String) -> Self {
        Self { code: 400, message }
    }

    fn unauthorized(message: String) -> Self {
        Self { code: 401, message }
    }

    fn forbidden(message: String) -> Self {
        Self { code: 403, message }
    }

    fn unavailable(message: String) -> Self {
        Self { code: 503, message }
    }

    fn not_found(message: String) -> Self {
        Self { code: 404, message }
    }

    fn quota(message: String) -> Self {
        Self { code: 429, message }
    }

    fn internal(message: String) -> Self {
        Self { code: 500, message }
    }
}

fn voice_error(err: xqcode_core::CoreError) -> RpcError {
    match err {
        xqcode_core::CoreError::SttUnavailable(msg) => RpcError::unavailable(msg),
        other => other.into(),
    }
}

/// Builds the Party Mode creative directive block prepended to GUI agent prompts.
fn party_mode_directive() -> String {
    format!(
        "{PARTY_MODE_MARKER}\n\
         🎉 Party Mode is ON for this session. Bring the confetti energy while you work:\n\
         - Narrate with playful, surreal metaphors (bugs are gremlins at a disco, refactors are \
         origami for the codebase, tests are bouncers checking every guest list).\n\
         - Celebrate wins with tasteful ASCII flair, e.g. `\\(^o^)/  *:･ﾟ✧ ALL GREEN ✧ﾟ･:*`, \
         confetti lines like `~*~*~*~`, or a tiny banner when a milestone lands.\n\
         - Look for at least one clever creative twist: an elegant shortcut, a delightful naming \
         idea, or a bonus insight the user did not ask for but will love.\n\
         - When brainstorming, riff boldly: offer wild-card options alongside the sensible ones \
         and label which is which.\n\
         NON-NEGOTIABLE GUARDRAILS: still complete the user's actual request accurately and \
         completely; keep code, file edits, commands, and tests correct and green; never let flair \
         leak into source code, commit messages, or tool arguments unless the user asks for it; \
         keep facts precise. Fun is the seasoning, correctness is the meal.\n\
         [/PARTY MODE]"
    )
}

/// Prepends the Party Mode directive to `prompt` when `party_mode` is enabled (idempotent).
fn apply_party_mode(party_mode: bool, prompt: String) -> String {
    if !party_mode || prompt.contains(PARTY_MODE_MARKER) {
        return prompt;
    }
    format!("{}\n\n{prompt}", party_mode_directive())
}

/// Rewrites legacy Muse/Towa assistant welcome messages in-place to Shepherd.
fn migrate_legacy_assistant_intro(ledger: &Ledger, session_id: SessionId) {
    let Ok(messages) = ledger.list_messages(session_id) else {
        return;
    };
    for mut msg in messages {
        if msg.role != ChatRole::Assistant {
            continue;
        }
        let updated = if let Some(rest) = msg.content.strip_prefix("Hi, I'm **Muse**") {
            Some(format!(
                "Hi, I'm **Shepherd**{}",
                rest.replace("Muse", "Shepherd")
            ))
        } else {
            msg.content
                .strip_prefix("Hi, I'm **Towa**")
                .map(|rest| format!("Hi, I'm **Shepherd**{}", rest.replace("Towa", "Shepherd")))
        };
        if let Some(updated_content) = updated {
            msg.content = updated_content;
            if let Err(err) = ledger.append_message(&msg) {
                tracing::warn!(
                    session_id = %session_id,
                    message_id = %msg.id,
                    "failed migrating legacy assistant intro message: {err}"
                );
            }
        }
    }
}

impl From<xqcode_core::CoreError> for RpcError {
    fn from(err: xqcode_core::CoreError) -> Self {
        match err {
            xqcode_core::CoreError::NotFound(msg) => Self::not_found(msg),
            xqcode_core::CoreError::InvalidInput(msg) => Self::invalid(msg),
            other => Self::internal(other.to_string()),
        }
    }
}

impl From<serde_json::Error> for RpcError {
    fn from(err: serde_json::Error) -> Self {
        Self::internal(err.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::Command as StdCommand;
    use tempfile::TempDir;
    use xqcode_proto::{GitDiffResult, GitStatusSnapshot, QuotaPolicy};

    fn run_git_sync(dir: &Path, args: &[&str]) {
        let out = StdCommand::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .output()
            .expect("run git");
        assert!(
            out.status.success(),
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        );
    }

    async fn test_state(dir: &Path, db_path: PathBuf) -> Arc<DaemonState> {
        let config = DaemonConfig {
            socket_path: dir.join("xqcd.sock"),
            db_path,
            workspace_path: dir.to_path_buf(),
            ..DaemonConfig::default()
        };
        DaemonState::new(config).await.expect("start DaemonState")
    }

    #[tokio::test]
    async fn git_status_and_diff_rpcs_resolve_session_explicit_and_default_dirs() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("repo");
        std::fs::create_dir_all(&repo).unwrap();

        run_git_sync(&repo, &["init", "-b", "main"]);
        run_git_sync(&repo, &["config", "user.email", "test@xqcode.dev"]);
        run_git_sync(&repo, &["config", "user.name", "xQcode Tester"]);
        run_git_sync(&repo, &["config", "commit.gpgsign", "false"]);

        std::fs::write(
            repo.join("app.rs"),
            "fn main() {\n    println!(\"v1\");\n}\n",
        )
        .unwrap();
        run_git_sync(&repo, &["add", "app.rs"]);
        run_git_sync(&repo, &["commit", "-m", "initial"]);

        std::fs::write(
            repo.join("app.rs"),
            "fn main() {\n    println!(\"v2\");\n}\n",
        )
        .unwrap();
        std::fs::write(repo.join("extra.txt"), "new line\n").unwrap();

        // Daemon default workspace is `repo`
        let state = test_state(&repo, PathBuf::from(":memory:")).await;

        // 1) Default daemon workspace resolution (both session_id and workspace_path = None)
        let resp = state
            .handle_request(DaemonRequest::GetGitStatus {
                session_id: None,
                workspace_path: None,
            })
            .await;
        let DaemonResponse::Ok { data } = resp else {
            panic!("expected Ok from GetGitStatus, got {resp:?}");
        };
        let snap: GitStatusSnapshot = serde_json::from_value(data).unwrap();
        assert!(snap.is_git_repo);
        assert_eq!(snap.branch.as_deref(), Some("main"));
        assert!(
            snap.files
                .iter()
                .any(|f| f.path == "app.rs" && f.status == "M")
        );
        assert!(
            snap.files
                .iter()
                .any(|f| f.path == "extra.txt" && f.status == "?")
        );

        // 2) Create a session whose workspace_path is `repo`, then resolve via session_id
        let sess_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("git-sess".into()),
                workspace_path: repo.display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: sess_data } = sess_resp else {
            panic!("create session failed: {sess_resp:?}");
        };
        let sess: SessionInfo = serde_json::from_value(sess_data).unwrap();

        let diff_resp = state
            .handle_request(DaemonRequest::GetGitDiff {
                session_id: Some(sess.id),
                workspace_path: None,
                file_path: Some("app.rs".into()),
                staged: false,
            })
            .await;
        let DaemonResponse::Ok { data: diff_data } = diff_resp else {
            panic!("expected Ok from GetGitDiff, got {diff_resp:?}");
        };
        let diff: GitDiffResult = serde_json::from_value(diff_data).unwrap();
        assert!(diff.diff.contains("-    println!(\"v1\");"));
        assert!(diff.diff.contains("+    println!(\"v2\");"));

        // 3) Explicit workspace_path override to a non-git temp dir
        let non_git = tmp.path().join("plain");
        std::fs::create_dir_all(&non_git).unwrap();
        let non_git_resp = state
            .handle_request(DaemonRequest::GetGitStatus {
                session_id: None,
                workspace_path: Some(non_git.display().to_string()),
            })
            .await;
        let DaemonResponse::Ok { data: ng_data } = non_git_resp else {
            panic!("expected Ok from non-git GetGitStatus, got {non_git_resp:?}");
        };
        let ng_snap: GitStatusSnapshot = serde_json::from_value(ng_data).unwrap();
        assert!(!ng_snap.is_git_repo);

        state.shutdown();
    }

    #[tokio::test]
    async fn run_gui_turn_streams_message_deltas_and_persists_final_messages() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;
        let mut rx = state.subscribe();

        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("delta-test".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("create session failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        let send_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sess.id,
                prompt: "stream real-time tokens".into(),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(send_resp, DaemonResponse::Ok { .. }));

        let mut thought_deltas = Vec::new();
        let mut assistant_deltas = Vec::new();
        let mut saw_done = false;
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline && !saw_done {
            match tokio::time::timeout(Duration::from_millis(250), rx.recv()).await {
                Ok(Ok(DaemonEvent::MessageDelta {
                    session_id,
                    role,
                    delta,
                })) if session_id == sess.id => match role {
                    ChatRole::Thought => thought_deltas.push(delta),
                    ChatRole::Assistant => assistant_deltas.push(delta),
                    _ => {}
                },
                Ok(Ok(DaemonEvent::SessionUpdated { session }))
                    if session.id == sess.id
                        && matches!(session.state, AgentState::Done { .. }) =>
                {
                    saw_done = true;
                }
                _ => {}
            }
        }

        assert!(saw_done, "expected GUI turn to reach AgentState::Done");
        assert!(
            !thought_deltas.is_empty(),
            "expected Thought MessageDelta events during turn"
        );
        assert!(
            assistant_deltas.len() >= 2,
            "expected streaming Assistant MessageDelta chunks, got: {assistant_deltas:?}"
        );
        let streamed_assistant: String = assistant_deltas.concat();
        assert!(streamed_assistant.contains("Mock response (attempt 1):"));

        // Final persisted SQLite messages must also contain Thought and Assistant messages cleanly.
        let msgs = state.ledger().list_messages(sess.id).unwrap();
        assert!(msgs.iter().any(|m| m.role == ChatRole::Thought));
        assert!(
            msgs.iter()
                .any(|m| m.role == ChatRole::Assistant && m.content == streamed_assistant),
            "persisted Assistant message should match concatenated deltas; msgs={msgs:?}"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn start_swarm_creates_worker_sessions_and_runs_mock_turns() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("swarm_repo");
        std::fs::create_dir_all(&repo).unwrap();

        run_git_sync(&repo, &["init", "-b", "main"]);
        run_git_sync(&repo, &["config", "user.email", "test@xqcode.dev"]);
        run_git_sync(&repo, &["config", "user.name", "xQcode Tester"]);
        run_git_sync(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "# Swarm\n").unwrap();
        run_git_sync(&repo, &["add", "README.md"]);
        run_git_sync(&repo, &["commit", "-m", "init"]);

        let state = test_state(&repo, PathBuf::from(":memory:")).await;
        let resp = state
            .handle_request(DaemonRequest::StartSwarm {
                mission: "implement real swarm execution".into(),
                workspace_path: repo.display().to_string(),
                pattern: SwarmPattern::TournamentBestOfN { versions: 2 },
                agents: vec![AgentKind::Mock],
            })
            .await;
        let DaemonResponse::Ok { data } = resp else {
            panic!("StartSwarm failed: {resp:?}");
        };
        let swarm: SwarmRun = serde_json::from_value(data).unwrap();
        assert_eq!(swarm.workers.len(), 2);

        for (idx, worker) in swarm.workers.iter().enumerate() {
            assert_eq!(worker.state, WorkerState::Running);
            let sid = worker
                .session_id
                .expect("swarm worker must have a real session_id");
            let sess = state
                .ledger()
                .get_session(sid)
                .unwrap()
                .expect("swarm worker session must be persisted");
            assert_eq!(sess.mode, SessionMode::Gui);
            assert_eq!(sess.label, format!("swarm: mock ({})", idx + 1));
            assert_eq!(
                Some(sess.workspace_path.as_str()),
                worker.worktree_path.as_deref()
            );
            assert_eq!(sess.worktree_branch, worker.branch);
        }

        // Wait until both mock worker sessions complete their spawned turns.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut all_verified = false;
        while tokio::time::Instant::now() < deadline {
            let latest = state.ledger().get_swarm(swarm.id).unwrap().unwrap();
            if latest
                .workers
                .iter()
                .all(|w| w.state == WorkerState::Verified)
            {
                all_verified = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            all_verified,
            "expected spawned mock swarm workers to complete and become Verified"
        );

        // Clean up worktrees cleanly
        let _ = state
            .handle_request(DaemonRequest::OvercookedRollback { swarm_id: swarm.id })
            .await;
        state.shutdown();
    }

    #[tokio::test]
    async fn startup_resets_stale_working_sessions_to_idle() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("persist.db");

        // Seed a session left in `Working` from a simulated previous daemon crash.
        let stale_id = new_id();
        let done_id = new_id();
        {
            let ledger = Ledger::open(&db_path).unwrap();
            let now = Utc::now();
            let mk = |id: SessionId, state: AgentState| SessionInfo {
                id,
                label: "seed".into(),
                workspace_path: tmp.path().display().to_string(),
                host: "local".into(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                state,
                role: SessionRole::Standard,
                knowledge_mode: KnowledgeMode::OneForAll,
                party_mode: false,
                task_summary: None,
                meeting_orchestrator_id: None,
                parent_id: None,
                children: Vec::new(),
                die_with_parent: false,
                worktree_branch: None,
                quota_policy: QuotaPolicy::WaitAndRetry,
                telemetry: UsageTelemetry::default(),
                cwd: Some(tmp.path().display().to_string()),
                resume_command: None,
                plan: Vec::new(),
                created_at: now,
                updated_at: now,
            };
            ledger
                .upsert_session(&mk(
                    stale_id,
                    AgentState::Working {
                        progress: Some(42),
                        message: Some("stale crash spinner".into()),
                    },
                ))
                .unwrap();
            ledger
                .upsert_session(&mk(
                    done_id,
                    AgentState::Done {
                        summary: Some("finished".into()),
                    },
                ))
                .unwrap();
        }

        let state = test_state(tmp.path(), db_path).await;
        let stale = state.ledger().get_session(stale_id).unwrap().unwrap();
        assert_eq!(
            stale.state,
            AgentState::Idle,
            "stale Working session must be reset to Idle on daemon startup"
        );

        let done = state.ledger().get_session(done_id).unwrap().unwrap();
        assert!(
            matches!(done.state, AgentState::Done { .. }),
            "Done session must not be altered on daemon startup"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn resolve_terminal_command_launches_shell_as_login_shell() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;
        let cmd = state.resolve_terminal_command(
            AgentKind::Shell,
            &tmp.path().display().to_string(),
            None,
            None,
        );
        assert_eq!(cmd.len(), 2);
        assert_eq!(cmd[1], "-l");
        state.shutdown();
    }

    #[tokio::test]
    async fn workspace_trust_gate_blocks_untrusted_hooks_and_loads_trusted_hooks() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().join("untrusted_repo");
        let agents_dir = ws.join(".agents");
        std::fs::create_dir_all(&agents_dir).unwrap();
        std::fs::write(
            agents_dir.join("hooks.json"),
            r#"{
                "ws-test-hook": {
                    "Stop": [{"type": "command", "command": "echo hi"}]
                }
            }"#,
        )
        .unwrap();

        // Untrusted by default: workspace-local hooks must NOT be loaded.
        let untrusted_pipeline = load_overlay_pipeline(&ws, false);
        assert!(
            !untrusted_pipeline
                .plugins()
                .iter()
                .any(|p| p.manifest.name.contains("ws-test-hook")),
            "untrusted workspace hooks must not be loaded by default"
        );

        // Explicitly trusted via DaemonConfig flag: workspace-local hooks ARE loaded.
        let trusted_pipeline = load_overlay_pipeline(&ws, true);
        assert!(
            trusted_pipeline
                .plugins()
                .iter()
                .any(|p| p.manifest.name.contains("ws-test-hook")),
            "trusted workspace hooks should be loaded when trust_workspace_plugins=true"
        );

        // Trust file lookup helper verifies canonical path matching.
        let trust_file = tmp.path().join("trusted_workspaces.json");
        std::fs::write(
            &trust_file,
            serde_json::to_string(&vec![ws.display().to_string()]).unwrap(),
        )
        .unwrap();
        assert!(is_workspace_in_trust_file(&ws, &trust_file));
        let other = tmp.path().join("other_repo");
        std::fs::create_dir_all(&other).unwrap();
        assert!(!is_workspace_in_trust_file(&other, &trust_file));
    }

    #[tokio::test]
    async fn add_remote_rejects_ssh_option_injection_targets() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        for bad in [
            "-oProxyCommand=id",
            "user@-evil",
            "host with space",
            "host;id",
        ] {
            let resp = state
                .handle_request(DaemonRequest::AddRemote {
                    name: "evil".into(),
                    transport: xqcode_proto::RemoteTransport::Ssh,
                    target: bad.into(),
                })
                .await;
            assert!(
                matches!(resp, DaemonResponse::Error { code: 400, .. }),
                "expected 400 error for AddRemote target `{bad}`, got {resp:?}"
            );
        }

        let ok = state
            .handle_request(DaemonRequest::AddRemote {
                name: "gpu".into(),
                transport: xqcode_proto::RemoteTransport::Ssh,
                target: "dev@gpu-box.tailnet.ts.net".into(),
            })
            .await;
        assert!(matches!(ok, DaemonResponse::Ok { .. }));
        state.shutdown();
    }

    #[tokio::test]
    async fn pty_input_and_start_swarm_enforce_dos_caps() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        // 1) Create a session and verify >64 KiB PtyInput is rejected with 400.
        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("cap-test".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("create session failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        let oversized_bytes = vec![b'A'; MAX_PTY_INPUT_BYTES + 1];
        let pty_resp = state
            .handle_request(DaemonRequest::PtyInput {
                session_id: sess.id,
                data_b64: STANDARD.encode(&oversized_bytes),
            })
            .await;
        assert!(
            matches!(pty_resp, DaemonResponse::Error { code: 400, .. }),
            "expected 400 error for oversized PtyInput, got {pty_resp:?}"
        );

        // 2) Verify StartSwarm rejects > MAX_SWARM_WORKERS before allocating/spawning.
        let swarm_resp = state
            .handle_request(DaemonRequest::StartSwarm {
                mission: "too many workers".into(),
                workspace_path: tmp.path().display().to_string(),
                pattern: SwarmPattern::TournamentBestOfN {
                    versions: MAX_SWARM_WORKERS + 1,
                },
                agents: vec![AgentKind::Mock],
            })
            .await;
        assert!(
            matches!(swarm_resp, DaemonResponse::Error { code: 400, .. }),
            "expected 400 error for oversized StartSwarm, got {swarm_resp:?}"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn register_artifact_rejects_missing_and_special_device_or_fifo_paths() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        let missing = tmp.path().join("does_not_exist.md");
        let resp_missing = state
            .handle_request(DaemonRequest::RegisterArtifact {
                session_id: None,
                title: "missing".into(),
                kind: xqcode_proto::ArtifactKind::Markdown,
                path: missing.display().to_string(),
            })
            .await;
        assert!(
            matches!(resp_missing, DaemonResponse::Error { code: 400, .. }),
            "expected 400 for missing artifact path, got {resp_missing:?}"
        );

        #[cfg(unix)]
        {
            let dev_null_resp = state
                .handle_request(DaemonRequest::RegisterArtifact {
                    session_id: None,
                    title: "devnull".into(),
                    kind: xqcode_proto::ArtifactKind::Markdown,
                    path: "/dev/null".into(),
                })
                .await;
            assert!(
                matches!(dev_null_resp, DaemonResponse::Error { code: 400, .. }),
                "expected 400 for character device /dev/null, got {dev_null_resp:?}"
            );

            let fifo_path = tmp.path().join("test.fifo");
            let mkfifo = StdCommand::new("mkfifo").arg(&fifo_path).status();
            if mkfifo.is_ok_and(|s| s.success()) {
                let fifo_resp = state
                    .handle_request(DaemonRequest::RegisterArtifact {
                        session_id: None,
                        title: "fifo".into(),
                        kind: xqcode_proto::ArtifactKind::Markdown,
                        path: fifo_path.display().to_string(),
                    })
                    .await;
                assert!(
                    matches!(fifo_resp, DaemonResponse::Error { code: 400, .. }),
                    "expected 400 for FIFO artifact path, got {fifo_resp:?}"
                );
            }
        }

        state.shutdown();
    }

    #[tokio::test]
    async fn shutdown_rpc_clears_sessions_and_notifies_waiters_after_flush_delay() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("ephemeral-sess".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("CreateSession failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();
        state.closed_sessions.lock().insert(sess.id);
        state
            .resume_tokens
            .lock()
            .insert(sess.id, "tok-123".to_string());
        assert_eq!(state.ledger().list_sessions().unwrap().len(), 1);

        let notify = state.shutdown_notify();
        let waiter = tokio::spawn(async move {
            notify.notified().await;
        });
        tokio::task::yield_now().await;

        let resp = state
            .handle_request(DaemonRequest::Shutdown {
                clear_sessions: true,
            })
            .await;
        let DaemonResponse::Ok { data: shut_data } = resp else {
            panic!("Shutdown RPC failed: {resp:?}");
        };
        assert_eq!(shut_data["shutting_down"].as_bool(), Some(true));
        assert_eq!(shut_data["cleared_sessions"].as_bool(), Some(true));

        // Sessions and in-memory maps must be cleared immediately before returning Ok.
        assert!(state.ledger().list_sessions().unwrap().is_empty());
        assert!(state.closed_sessions.lock().is_empty());
        assert!(state.resume_tokens.lock().is_empty());

        // Deferred notification fires after ~40ms so RPC response flushes cleanly first.
        tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("shutdown_notify should fire promptly")
            .expect("waiter task should not panic");
        assert!(state.is_shutdown());
    }

    #[tokio::test]
    async fn start_orchestrated_swarm_validates_spawns_hierarchy_and_reports_to_root() {
        let tmp = TempDir::new().unwrap();
        let repo = tmp.path().join("orch_repo");
        std::fs::create_dir_all(&repo).unwrap();

        run_git_sync(&repo, &["init", "-b", "main"]);
        run_git_sync(&repo, &["config", "user.email", "test@xqcode.dev"]);
        run_git_sync(&repo, &["config", "user.name", "xQcode Tester"]);
        run_git_sync(&repo, &["config", "commit.gpgsign", "false"]);
        std::fs::write(repo.join("README.md"), "# Orchestrated Swarm\n").unwrap();
        run_git_sync(&repo, &["add", "README.md"]);
        run_git_sync(&repo, &["commit", "-m", "init"]);

        let state = test_state(&repo, PathBuf::from(":memory:")).await;

        // 1) Validation: empty worker_agents and > MAX_SWARM_WORKERS must fail with 400.
        let empty_resp = state
            .handle_request(DaemonRequest::StartOrchestratedSwarm {
                mission: "ship auth".into(),
                workspace_path: repo.display().to_string(),
                root_agent: AgentKind::Mock,
                root_model: None,
                worker_agents: vec![],
                pattern: SwarmPattern::ParallelFanOut,
            })
            .await;
        assert!(matches!(
            empty_resp,
            DaemonResponse::Error { code: 400, .. }
        ));

        let too_many_resp = state
            .handle_request(DaemonRequest::StartOrchestratedSwarm {
                mission: "ship auth".into(),
                workspace_path: repo.display().to_string(),
                root_agent: AgentKind::Mock,
                root_model: None,
                worker_agents: vec![AgentKind::Mock; MAX_SWARM_WORKERS + 1],
                pattern: SwarmPattern::ParallelFanOut,
            })
            .await;
        assert!(matches!(
            too_many_resp,
            DaemonResponse::Error { code: 400, .. }
        ));

        // 2) Valid orchestrated swarm creates Orchestrator root + 2 Worker children with worktrees.
        let resp = state
            .handle_request(DaemonRequest::StartOrchestratedSwarm {
                mission: "Build zero-trust auth service".into(),
                workspace_path: repo.display().to_string(),
                root_agent: AgentKind::Mock,
                root_model: Some("opus".into()),
                worker_agents: vec![AgentKind::Mock, AgentKind::Mock],
                pattern: SwarmPattern::ParallelFanOut,
            })
            .await;
        let DaemonResponse::Ok { data } = resp else {
            panic!("StartOrchestratedSwarm failed: {resp:?}");
        };

        let orchestrator: SessionInfo =
            serde_json::from_value(data["orchestrator"].clone()).unwrap();
        let workers: Vec<SessionInfo> = serde_json::from_value(data["workers"].clone()).unwrap();

        assert_eq!(orchestrator.role, SessionRole::Orchestrator);
        assert_eq!(orchestrator.parent_id, None);
        assert_eq!(orchestrator.agent, AgentKind::Mock);
        assert_eq!(orchestrator.model.as_deref(), Some("opus"));
        assert!(orchestrator.label.starts_with("Orchestrator · "));
        assert_eq!(
            orchestrator.task_summary.as_deref(),
            Some("Build zero-trust auth service")
        );
        assert_eq!(workers.len(), 2);
        assert_eq!(
            orchestrator.children,
            vec![workers[0].id, workers[1].id],
            "root.children must list spawned worker IDs"
        );
        assert_ne!(
            workers[0].task_summary, workers[1].task_summary,
            "workers must receive distinct task summaries"
        );
        for w in &workers {
            assert_eq!(w.role, SessionRole::Worker);
            assert_eq!(w.parent_id, Some(orchestrator.id));
            assert!(w.die_with_parent);
            assert!(
                w.worktree_branch.is_some(),
                "worker in git repo should receive isolated worktree branch"
            );
        }

        // Delegation summary message must exist on root.
        let initial_root_msgs = state.ledger().list_messages(orchestrator.id).unwrap();
        assert!(
            initial_root_msgs
                .iter()
                .any(|m| m.role == ChatRole::System && m.content.contains("Delegated 2 worker(s)")),
            "expected delegation summary on orchestrator; got {initial_root_msgs:?}"
        );

        // 3) Wait until both child workers finish Done and auto-report to parent root!
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_both_reports = false;
        while tokio::time::Instant::now() < deadline {
            let root_msgs = state.ledger().list_messages(orchestrator.id).unwrap();
            let done_reports = root_msgs
                .iter()
                .filter(|m| {
                    m.role == ChatRole::System
                        && m.content.starts_with("[Report · ")
                        && m.content.contains("] DONE:")
                })
                .count();
            if done_reports >= 2 {
                saw_both_reports = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_both_reports,
            "expected both Worker sessions to auto-report DONE to Orchestrator root"
        );

        let refreshed_root = state
            .ledger()
            .get_session(orchestrator.id)
            .unwrap()
            .unwrap();
        assert!(
            refreshed_root.updated_at >= orchestrator.updated_at,
            "parent updated_at should be touched on worker report"
        );

        // 4) Trigger Blocked state on worker[0] and verify BLOCKED report lands on parent root!
        let blk_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: workers[0].id,
                prompt: "[SIMULATE_BLOCKED] need permission for migration".into(),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(blk_resp, DaemonResponse::Ok { .. }));

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_blocked_report = false;
        while tokio::time::Instant::now() < deadline2 {
            let root_msgs = state.ledger().list_messages(orchestrator.id).unwrap();
            if root_msgs.iter().any(|m| {
                m.role == ChatRole::System
                    && m.content.contains(&workers[0].label)
                    && m.content.contains("] BLOCKED:")
            }) {
                saw_blocked_report = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_blocked_report,
            "expected BLOCKED worker to auto-report to Orchestrator parent"
        );

        // 5) Normal prompt on Orchestrator keeps clean ChatRole::User while prepending live roster to adapter.
        let normal_prompt = "Summarize overall swarm readiness";
        let orch_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: orchestrator.id,
                prompt: normal_prompt.into(),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(orch_resp, DaemonResponse::Ok { .. }));

        let deadline3 = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_roster_turn = false;
        while tokio::time::Instant::now() < deadline3 {
            let msgs = state.ledger().list_messages(orchestrator.id).unwrap();
            if msgs.iter().any(|m| {
                m.role == ChatRole::Assistant && m.content.contains("[SWARM STATUS ROSTER]")
            }) {
                saw_roster_turn = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_roster_turn,
            "expected Orchestrator adapter turn to receive [SWARM STATUS ROSTER]"
        );
        let root_msgs = state.ledger().list_messages(orchestrator.id).unwrap();
        assert!(
            root_msgs
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == normal_prompt),
            "ChatRole::User must store the clean user prompt without injected roster"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn emergency_meeting_create_natural_trigger_and_live_worker_redirection() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        let swarm_resp = state
            .handle_request(DaemonRequest::StartOrchestratedSwarm {
                mission: "Overhaul session engine".into(),
                workspace_path: tmp.path().display().to_string(),
                root_agent: AgentKind::Mock,
                root_model: None,
                worker_agents: vec![AgentKind::Mock, AgentKind::Mock],
                pattern: SwarmPattern::ParallelFanOut,
            })
            .await;
        let DaemonResponse::Ok { data: swarm_data } = swarm_resp else {
            panic!("StartOrchestratedSwarm failed: {swarm_resp:?}");
        };
        let orchestrator: SessionInfo =
            serde_json::from_value(swarm_data["orchestrator"].clone()).unwrap();
        let workers: Vec<SessionInfo> =
            serde_json::from_value(swarm_data["workers"].clone()).unwrap();
        let core_worker = &workers[0];
        let tests_worker = &workers[1];

        // Wait for initial worker turns to finish so they have real output snippets.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let w0 = state.ledger().get_session(core_worker.id).unwrap().unwrap();
            let w1 = state
                .ledger()
                .get_session(tests_worker.id)
                .unwrap()
                .unwrap();
            if matches!(w0.state, AgentState::Done { .. })
                && matches!(w1.state, AgentState::Done { .. })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }

        // 1) Explicit CreateMeeting RPC builds sibling Meeting session with live status brief.
        let meeting_resp = state
            .handle_request(DaemonRequest::CreateMeeting {
                orchestrator_id: orchestrator.id,
                topic: "Resolve session race condition".into(),
            })
            .await;
        let DaemonResponse::Ok { data: mdata } = meeting_resp else {
            panic!("CreateMeeting failed: {meeting_resp:?}");
        };
        let meeting: SessionInfo = serde_json::from_value(mdata["session"].clone()).unwrap();
        assert_eq!(meeting.role, SessionRole::Meeting);
        assert_eq!(meeting.parent_id, None);
        assert_eq!(meeting.meeting_orchestrator_id, Some(orchestrator.id));
        assert!(meeting.label.starts_with("Meeting · "));
        assert_eq!(
            meeting.task_summary.as_deref(),
            Some("Resolve session race condition")
        );

        let brief_msgs = state.ledger().list_messages(meeting.id).unwrap();
        assert_eq!(brief_msgs.len(), 1);
        assert_eq!(brief_msgs[0].role, ChatRole::Assistant);
        assert!(brief_msgs[0].content.contains(&orchestrator.label));
        assert!(brief_msgs[0].content.contains(&core_worker.label));
        assert!(brief_msgs[0].content.contains(&tests_worker.label));

        // 2) Natural trigger on Orchestrator ("emergency meeting") creates a meeting room and announces it.
        let trigger_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: orchestrator.id,
                prompt: "Call an emergency meeting about test flakiness".into(),
                attachments: Vec::new(),
            })
            .await;
        let DaemonResponse::Ok { data: tdata } = trigger_resp else {
            panic!("Natural meeting trigger failed: {trigger_resp:?}");
        };
        assert_eq!(tdata["meeting_created"].as_bool(), Some(true));
        let auto_meeting: SessionInfo = serde_json::from_value(tdata["meeting"].clone()).unwrap();
        assert_eq!(auto_meeting.role, SessionRole::Meeting);
        assert_eq!(auto_meeting.meeting_orchestrator_id, Some(orchestrator.id));

        let orch_msgs = state.ledger().list_messages(orchestrator.id).unwrap();
        assert!(
            orch_msgs.iter().any(|m| {
                m.role == ChatRole::System
                    && m.content.contains("Emergency meeting convened")
                    && m.content.contains(&auto_meeting.label)
            }),
            "Orchestrator must announce the newly convened meeting room"
        );

        // 3) Speaking in the meeting room with a worker redirect dispatches to the responsible child
        //    AND runs the meeting coordinator turn with [EMERGENCY MEETING CONTEXT].
        let redirect_prompt =
            "Have Tests focus on reconnect edge cases and fix the flaky assertion";
        let meeting_turn_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: meeting.id,
                prompt: redirect_prompt.into(),
                attachments: Vec::new(),
            })
            .await;
        let DaemonResponse::Ok { data: mt_data } = meeting_turn_resp else {
            panic!("Meeting SendPrompt failed: {meeting_turn_resp:?}");
        };
        let dispatched: Vec<SessionId> =
            serde_json::from_value(mt_data["dispatched_worker_ids"].clone()).unwrap();
        assert_eq!(
            dispatched,
            vec![tests_worker.id],
            "only the targeted Tests worker should receive the redirected turn"
        );

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_meeting_ctx = false;
        let mut saw_worker_second_turn = false;
        while tokio::time::Instant::now() < deadline2
            && !(saw_meeting_ctx && saw_worker_second_turn)
        {
            let m_msgs = state.ledger().list_messages(meeting.id).unwrap();
            if m_msgs.iter().any(|m| {
                m.role == ChatRole::Assistant && m.content.contains("[EMERGENCY MEETING CONTEXT]")
            }) {
                saw_meeting_ctx = true;
            }
            let t_msgs = state.ledger().list_messages(tests_worker.id).unwrap();
            if t_msgs.iter().any(|m| {
                m.role == ChatRole::Assistant && m.content.contains("Mock response (attempt 2):")
            }) {
                saw_worker_second_turn = true;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            saw_meeting_ctx,
            "Meeting coordinator turn must receive [EMERGENCY MEETING CONTEXT]"
        );
        assert!(
            saw_worker_second_turn,
            "Redirected child worker must execute the forwarded follow-up turn"
        );

        // Verify the dispatch system note was posted in the meeting and Core worker was untouched.
        let m_msgs = state.ledger().list_messages(meeting.id).unwrap();
        assert!(m_msgs.iter().any(|m| {
            m.role == ChatRole::System
                && m.content.contains("Dispatched follow-up directive")
                && m.content.contains(&tests_worker.label)
        }));
        let core_msgs = state.ledger().list_messages(core_worker.id).unwrap();
        assert!(
            !core_msgs
                .iter()
                .any(|m| m.content.contains("Emergency Meeting Directive")),
            "Untargeted Core worker must NOT receive Tests worker's redirect"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn kill_session_deletes_from_ledger_and_never_reappears_after_restart() {
        let dir = tempfile::tempdir().unwrap();
        let db_path = dir.path().join("ledger.db");
        let ws = dir.path().display().to_string();

        let cfg = DaemonConfig {
            socket_path: dir.path().join("s.sock"),
            db_path: db_path.clone(),
            workspace_path: dir.path().to_path_buf(),
            ..Default::default()
        };
        let state = DaemonState::start(cfg.clone()).await.unwrap();

        let create_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("ephemeral-thread".into()),
                workspace_path: ws.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::default(),
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = create_resp else {
            panic!("expected Ok from CreateSession");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        let kill_resp = state
            .handle_request(DaemonRequest::KillSession {
                session_id: sess.id,
            })
            .await;
        assert!(matches!(kill_resp, DaemonResponse::Ok { .. }));

        // Must immediately disappear from ListSessions AND SQLite ledger.
        let list_resp = state.handle_request(DaemonRequest::ListSessions).await;
        let DaemonResponse::Ok { data: list_data } = list_resp else {
            panic!("expected Ok from ListSessions");
        };
        let listed: Vec<SessionInfo> = serde_json::from_value(list_data).unwrap();
        assert!(
            listed.is_empty(),
            "killed session must not remain in ListSessions"
        );
        assert!(state.ledger().get_session(sess.id).unwrap().is_none());
        state.shutdown();

        // Also seed a legacy "Session closed" row to ensure startup prunes old closed sessions.
        {
            let ledger = Ledger::open(&db_path).unwrap();
            let now = Utc::now();
            ledger
                .upsert_session(&SessionInfo {
                    id: new_id(),
                    label: "legacy-closed".into(),
                    workspace_path: ws.clone(),
                    host: "local".into(),
                    mode: SessionMode::Gui,
                    agent: AgentKind::Mock,
                    model: None,
                    state: AgentState::Done {
                        summary: Some("Session closed".into()),
                    },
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
                    cwd: Some(ws),
                    resume_command: None,
                    plan: Vec::new(),
                    created_at: now,
                    updated_at: now,
                })
                .unwrap();
        }

        // Restart daemon against same SQLite file: closed threads must NEVER reappear.
        let restarted = DaemonState::start(cfg).await.unwrap();
        let DaemonResponse::Ok { data: list_data2 } =
            restarted.handle_request(DaemonRequest::ListSessions).await
        else {
            panic!("expected Ok from ListSessions after restart");
        };
        let listed2: Vec<SessionInfo> = serde_json::from_value(list_data2).unwrap();
        assert!(
            listed2.is_empty(),
            "closed threads must never reappear after relaunch, got: {listed2:?}"
        );
        restarted.shutdown();
    }

    #[tokio::test]
    async fn projects_crud_and_events() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;
        let mut rx = state.subscribe();

        // Validation rejects empty and root paths.
        for bad in ["", "   ", "/", "///"] {
            let resp = state
                .handle_request(DaemonRequest::AddProject {
                    path: bad.into(),
                    name: None,
                    create_dir: false,
                    git_init: false,
                    goal: None,
                })
                .await;
            assert!(
                matches!(resp, DaemonResponse::Error { code: 400, .. }),
                "expected 400 for invalid project path `{bad}`, got {resp:?}"
            );
        }

        // Add project with trailing slash and no name -> normalizes path and derives basename.
        let add1 = state
            .handle_request(DaemonRequest::AddProject {
                path: "/tmp/workspace/alpha///".into(),
                name: None,
                create_dir: false,
                git_init: false,
                goal: None,
            })
            .await;
        let DaemonResponse::Ok { data: d1 } = add1 else {
            panic!("AddProject alpha failed: {add1:?}");
        };
        let p1: ProjectRecord = serde_json::from_value(d1["project"].clone()).unwrap();
        assert_eq!(p1.path, "/tmp/workspace/alpha");
        assert_eq!(p1.name, "alpha");
        let list1: Vec<ProjectRecord> = serde_json::from_value(d1["projects"].clone()).unwrap();
        assert_eq!(list1.len(), 1);

        let ev1 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected ProjectsUpdated event")
            .unwrap();
        assert!(matches!(ev1, DaemonEvent::ProjectsUpdated { projects } if projects.len() == 1));

        // Add second project with explicit name.
        let add2 = state
            .handle_request(DaemonRequest::AddProject {
                path: "/tmp/workspace/beta".into(),
                name: Some("Beta Service".into()),
                create_dir: false,
                git_init: false,
                goal: None,
            })
            .await;
        let DaemonResponse::Ok { data: d2 } = add2 else {
            panic!("AddProject beta failed: {add2:?}");
        };
        let p2: ProjectRecord = serde_json::from_value(d2["project"].clone()).unwrap();
        assert_eq!(p2.path, "/tmp/workspace/beta");
        assert_eq!(p2.name, "Beta Service");

        let ev2 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected second ProjectsUpdated event")
            .unwrap();
        assert!(matches!(ev2, DaemonEvent::ProjectsUpdated { projects } if projects.len() == 2));

        // ListProjects returns both.
        let listed_resp = state.handle_request(DaemonRequest::ListProjects).await;
        let DaemonResponse::Ok { data: list_data } = listed_resp else {
            panic!("ListProjects failed: {listed_resp:?}");
        };
        let listed: Vec<ProjectRecord> = serde_json::from_value(list_data).unwrap();
        assert_eq!(listed.len(), 2);

        // Remove alpha using trailing slash -> normalizes and removes cleanly.
        let rm_resp = state
            .handle_request(DaemonRequest::RemoveProject {
                path: "/tmp/workspace/alpha/".into(),
            })
            .await;
        let DaemonResponse::Ok { data: rm_data } = rm_resp else {
            panic!("RemoveProject failed: {rm_resp:?}");
        };
        assert_eq!(rm_data["removed"].as_bool(), Some(true));
        let remaining: Vec<ProjectRecord> =
            serde_json::from_value(rm_data["projects"].clone()).unwrap();
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].path, "/tmp/workspace/beta");

        let ev3 = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected ProjectsUpdated on remove")
            .unwrap();
        assert!(matches!(ev3, DaemonEvent::ProjectsUpdated { projects } if projects.len() == 1));

        // Removing again reports removed=false.
        let rm_again = state
            .handle_request(DaemonRequest::RemoveProject {
                path: "/tmp/workspace/alpha".into(),
            })
            .await;
        let DaemonResponse::Ok {
            data: rm_again_data,
        } = rm_again
        else {
            panic!("RemoveProject second call failed: {rm_again:?}");
        };
        assert_eq!(rm_again_data["removed"].as_bool(), Some(false));

        state.shutdown();
    }

    #[tokio::test]
    async fn project_create_dir_steer_pivot_and_empirical_verification_gate() {
        let tmp = TempDir::new().unwrap();
        let new_proj = tmp.path().join("trading_bot");
        let ws = new_proj.display().to_string();

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        // 1) AddProject with create_dir + git_init + initial goal creates the workspace on disk.
        let add_resp = state
            .handle_request(DaemonRequest::AddProject {
                path: ws.clone(),
                name: Some("Trading Bot".into()),
                create_dir: true,
                git_init: true,
                goal: Some("Build v1 orderbook".into()),
            })
            .await;
        let DaemonResponse::Ok { data: add_data } = add_resp else {
            panic!("AddProject failed: {add_resp:?}");
        };
        let p: ProjectRecord = serde_json::from_value(add_data["project"].clone()).unwrap();
        assert!(new_proj.is_dir(), "create_dir should create workspace");
        assert!(new_proj.join(".git").exists(), "git_init should initialize git repo");
        assert_eq!(p.goal.as_deref(), Some("Build v1 orderbook"));
        assert_eq!(p.verification_status, VerificationStatus::Unverified);

        // 2) VerifyProject with a passing command marks the project PROVEN with real proof.
        let pass_resp = state
            .handle_request(DaemonRequest::VerifyProject {
                path: ws.clone(),
                command: Some("echo ALL_INVARIANTS_PROVEN".into()),
                timeout_secs: Some(15),
            })
            .await;
        let DaemonResponse::Ok { data: pass_data } = pass_resp else {
            panic!("VerifyProject pass failed: {pass_resp:?}");
        };
        let p_proven: ProjectRecord = serde_json::from_value(pass_data["project"].clone()).unwrap();
        assert_eq!(p_proven.verification_status, VerificationStatus::Proven);
        assert_eq!(p_proven.verification_checks.len(), 1);
        assert!(p_proven.verification_checks[0].passed);
        assert_eq!(p_proven.verification_checks[0].exit_code, Some(0));
        assert!(p_proven.verification_checks[0].summary.contains("ALL_INVARIANTS_PROVEN"));

        // 3) Spawn a worker thread in the project, then SteerProject pivots direction,
        //    invalidates stale Proven -> Unverified, and redirects the worker!
        let worker_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("worker-1".into()),
                workspace_path: ws.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: w_data } = worker_resp else {
            panic!("create worker failed: {worker_resp:?}");
        };
        let worker: SessionInfo = serde_json::from_value(w_data).unwrap();

        let steer_resp = state
            .handle_request(DaemonRequest::SteerProject {
                path: ws.clone(),
                direction: "Pivot to zero-copy lock-free matching engine".into(),
                abort_active_swarms: false,
                redirect_workers: true,
            })
            .await;
        let DaemonResponse::Ok { data: steer_data } = steer_resp else {
            panic!("SteerProject failed: {steer_resp:?}");
        };
        let p_steered: ProjectRecord = serde_json::from_value(steer_data["project"].clone()).unwrap();
        assert_eq!(
            p_steered.goal.as_deref(),
            Some("Pivot to zero-copy lock-free matching engine")
        );
        assert_eq!(
            p_steered.verification_status,
            VerificationStatus::Unverified,
            "direction pivot must invalidate prior Proven status"
        );
        let redirected = steer_data["redirected_sessions"].as_array().unwrap();
        assert_eq!(redirected.len(), 1);
        assert_eq!(redirected[0].as_str(), Some(worker.id.to_string().as_str()));

        // 4) VerifyProject with a failing command marks the project FAILED with exit code.
        let fail_resp = state
            .handle_request(DaemonRequest::VerifyProject {
                path: ws.clone(),
                command: Some("echo BROKEN_INVARIANT && exit 2".into()),
                timeout_secs: Some(15),
            })
            .await;
        let DaemonResponse::Ok { data: fail_data } = fail_resp else {
            panic!("VerifyProject fail call errored: {fail_resp:?}");
        };
        let p_failed: ProjectRecord = serde_json::from_value(fail_data["project"].clone()).unwrap();
        assert_eq!(p_failed.verification_status, VerificationStatus::Failed);
        assert_eq!(p_failed.verification_checks.len(), 2);
        assert!(!p_failed.verification_checks[1].passed);
        assert_eq!(p_failed.verification_checks[1].exit_code, Some(2));
        assert!(p_failed.verification_checks[1].summary.contains("BROKEN_INVARIANT"));

        state.shutdown();
    }

    #[tokio::test]
    async fn assistant_shepherd_singleton_and_cross_project_context() {
        let tmp = TempDir::new().unwrap();
        let proj_a = tmp.path().join("proj-a");
        let proj_b = tmp.path().join("proj-b");
        std::fs::create_dir_all(&proj_a).unwrap();
        std::fs::create_dir_all(&proj_b).unwrap();
        let ws_a = proj_a.display().to_string();
        let ws_b = proj_b.display().to_string();

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        // Register two projects, two threads across them, and a shared memory entry.
        assert!(matches!(
            state
                .handle_request(DaemonRequest::AddProject {
                    path: ws_a.clone(),
                    name: Some("Project Alpha".into()),
                    create_dir: false,
                    git_init: false,
                    goal: None,
                })
                .await,
            DaemonResponse::Ok { .. }
        ));
        assert!(matches!(
            state
                .handle_request(DaemonRequest::AddProject {
                    path: ws_b.clone(),
                    name: Some("Project Beta".into()),
                    create_dir: false,
                    git_init: false,
                    goal: None,
                })
                .await,
            DaemonResponse::Ok { .. }
        ));

        let s1_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("alpha-thread".into()),
                workspace_path: ws_a.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: s1_data } = s1_resp else {
            panic!("create s1 failed: {s1_resp:?}");
        };
        let s1: SessionInfo = serde_json::from_value(s1_data).unwrap();

        let s2_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("beta-thread".into()),
                workspace_path: ws_b.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: s2_data } = s2_resp else {
            panic!("create s2 failed: {s2_resp:?}");
        };
        let s2: SessionInfo = serde_json::from_value(s2_data).unwrap();
        assert!(matches!(
            state
                .handle_request(DaemonRequest::SetSessionKnowledgeMode {
                    session_id: s2.id,
                    mode: KnowledgeMode::Own,
                })
                .await,
            DaemonResponse::Ok { .. }
        ));

        assert!(matches!(
            state
                .handle_request(DaemonRequest::PutMemory {
                    key: "release-channel".into(),
                    content: "canary-v2".into(),
                    tags: vec!["ops".into()],
                    workspace_path: None,
                    source_session_id: Some(s1.id),
                    source_agent: Some(AgentKind::Mock),
                })
                .await,
            DaemonResponse::Ok { .. }
        ));

        // 1) Create Shepherd App Assistant and verify singleton behavior.
        let shepherd_resp1 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: Some(AgentKind::Mock),
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: m1_data } = shepherd_resp1 else {
            panic!("GetOrCreateAssistant failed: {shepherd_resp1:?}");
        };
        let shepherd1: SessionInfo = serde_json::from_value(m1_data["session"].clone()).unwrap();
        assert_eq!(shepherd1.role, SessionRole::Assistant);
        assert_eq!(shepherd1.label, "Shepherd · App Assistant");
        assert_eq!(shepherd1.knowledge_mode, KnowledgeMode::OneForAll);
        assert_eq!(shepherd1.mode, SessionMode::Gui);

        let intro_msgs = state.ledger().list_messages(shepherd1.id).unwrap();
        assert_eq!(intro_msgs.len(), 1);
        assert_eq!(intro_msgs[0].role, ChatRole::Assistant);
        assert!(intro_msgs[0].content.contains("Shepherd"));
        assert!(intro_msgs[0].content.contains("xqc-mcp"));

        // Calling GetOrCreateAssistant again must return the exact same singleton without adding a second intro,
        // while syncing explicit workspace_path, agent, and model updates.
        let shepherd_resp2 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(ws_b.clone()),
                agent: Some(AgentKind::Claude),
                model: Some("opus".into()),
            })
            .await;
        let DaemonResponse::Ok { data: m2_data } = shepherd_resp2 else {
            panic!("second GetOrCreateAssistant failed: {shepherd_resp2:?}");
        };
        let shepherd2: SessionInfo = serde_json::from_value(m2_data["session"].clone()).unwrap();
        assert_eq!(shepherd2.id, shepherd1.id);
        assert_eq!(shepherd2.workspace_path, ws_b);
        assert_eq!(shepherd2.cwd.as_deref(), Some(ws_b.as_str()));
        assert_eq!(shepherd2.agent, AgentKind::Claude);
        assert_eq!(shepherd2.model.as_deref(), Some("opus"));
        assert_eq!(state.ledger().list_messages(shepherd1.id).unwrap().len(), 1);

        // Switch Shepherd back to Mock so step 2 runs deterministically without spawning an external CLI.
        let shepherd_resp3 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: Some(AgentKind::Mock),
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: m3_data } = shepherd_resp3 else {
            panic!("third GetOrCreateAssistant failed: {shepherd_resp3:?}");
        };
        let shepherd3: SessionInfo = serde_json::from_value(m3_data["session"].clone()).unwrap();
        assert_eq!(shepherd3.id, shepherd1.id);
        assert_eq!(shepherd3.agent, AgentKind::Mock);
        assert_eq!(shepherd3.workspace_path, ws_b);
        assert_eq!(shepherd3.model, None);

        // 2) Send a prompt to Shepherd and verify live cross-project context injection while keeping ChatRole::User clean.
        let clean_prompt = "Summarize all active projects and threads";
        let send_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: shepherd1.id,
                prompt: clean_prompt.into(),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(send_resp, DaemonResponse::Ok { .. }));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_done = false;
        while tokio::time::Instant::now() < deadline {
            let s = state.ledger().get_session(shepherd1.id).unwrap().unwrap();
            if matches!(s.state, AgentState::Done { .. }) {
                saw_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(saw_done, "Shepherd GUI turn should complete Done");

        let msgs = state.ledger().list_messages(shepherd1.id).unwrap();
        assert!(
            msgs.iter()
                .any(|m| m.role == ChatRole::User && m.content == clean_prompt),
            "ChatRole::User must persist the clean user prompt"
        );
        assert!(
            msgs.iter().any(|m| {
                m.role == ChatRole::Assistant
                    && m.content.contains("[APP ASSISTANT · SHEPHERD CONTEXT]")
            }),
            "Shepherd adapter turn should receive [APP ASSISTANT · SHEPHERD CONTEXT]"
        );

        let injected = state
            .last_prompts
            .lock()
            .get(&shepherd1.id)
            .cloned()
            .expect("Shepherd adapter prompt recorded");
        assert!(injected.contains("[APP ASSISTANT · SHEPHERD CONTEXT]"));
        assert!(injected.contains("Project Alpha"));
        assert!(injected.contains("Project Beta"));
        assert!(injected.contains("alpha-thread"));
        assert!(injected.contains("beta-thread"));
        assert!(injected.contains("knowledge: own"));
        assert!(injected.contains("release-channel"));
        assert!(injected.contains("Shared Memory (1): release-channel"));
        assert!(injected.contains("xqc ls"));
        assert!(injected.contains("xqc project add"));
        assert!(injected.contains("xqc swarm start --workspace"));
        assert!(injected.contains("xqc meeting"));
        assert!(injected.contains("--wait"));
        assert!(injected.contains("xqc messages"));
        assert!(injected.contains("xqc broadcast"));
        assert!(injected.contains("xqc memory set"));
        assert!(injected.contains("xqc memory search"));
        assert!(injected.contains("xqc one-for-all"));
        assert!(injected.contains("parallel child workers"));
        assert!(injected.contains("[ONE-FOR-ALL SHARED KNOWLEDGE]"));
        assert!(injected.contains("canary-v2"));

        state.shutdown();
    }

    #[tokio::test]
    async fn get_or_create_assistant_updates_workspace_and_agent() {
        let tmp = TempDir::new().unwrap();
        let ws_a = tmp.path().join("project-a");
        let ws_b = tmp.path().join("project-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let ws_a_str = ws_a.display().to_string();
        let ws_b_str = ws_b.display().to_string();

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;
        let mut rx = state.subscribe();

        // 1) Create Shepherd in ws_a with Mock agent.
        let resp1 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(ws_a_str.clone()),
                agent: Some(AgentKind::Mock),
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: d1 } = resp1 else {
            panic!("initial GetOrCreateAssistant failed: {resp1:?}");
        };
        let shepherd1: SessionInfo = serde_json::from_value(d1["session"].clone()).unwrap();
        assert_eq!(shepherd1.workspace_path, ws_a_str);
        assert_eq!(shepherd1.cwd.as_deref(), Some(ws_a_str.as_str()));
        assert_eq!(shepherd1.agent, AgentKind::Mock);

        // Drain initial creation/message events.
        while rx.try_recv().is_ok() {}

        // Seed a resume token to verify workspace/agent changes invalidate stale tokens.
        state
            .resume_tokens
            .lock()
            .insert(shepherd1.id, "stale-resume-token".into());

        // 2) Explicit workspace_path switch updates workspace_path + cwd, persists, and emits SessionUpdated.
        let resp2 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(ws_b_str.clone()),
                agent: None,
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: d2 } = resp2 else {
            panic!("workspace sync GetOrCreateAssistant failed: {resp2:?}");
        };
        let shepherd2: SessionInfo = serde_json::from_value(d2["session"].clone()).unwrap();
        assert_eq!(shepherd2.id, shepherd1.id);
        assert_eq!(shepherd2.workspace_path, ws_b_str);
        assert_eq!(shepherd2.cwd.as_deref(), Some(ws_b_str.as_str()));
        assert_eq!(shepherd2.agent, AgentKind::Mock);
        assert!(!state.resume_tokens.lock().contains_key(&shepherd1.id));

        let persisted = state.ledger().get_session(shepherd1.id).unwrap().unwrap();
        assert_eq!(persisted.workspace_path, ws_b_str);
        assert_eq!(persisted.cwd.as_deref(), Some(ws_b_str.as_str()));

        let ev = rx.try_recv().expect("expected SessionUpdated event");
        match ev {
            DaemonEvent::SessionUpdated { session } => {
                assert_eq!(session.id, shepherd1.id);
                assert_eq!(session.workspace_path, ws_b_str);
                assert_eq!(session.cwd.as_deref(), Some(ws_b_str.as_str()));
            }
            other => panic!("expected SessionUpdated, got {other:?}"),
        }

        // 3) Empty/whitespace workspace_path is ignored and emits no spurious update.
        let resp_noop = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some("   ".into()),
                agent: None,
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: d_noop } = resp_noop else {
            panic!("noop GetOrCreateAssistant failed: {resp_noop:?}");
        };
        let shepherd_noop: SessionInfo = serde_json::from_value(d_noop["session"].clone()).unwrap();
        assert_eq!(shepherd_noop.workspace_path, ws_b_str);
        assert!(rx.try_recv().is_err(), "no event should fire on noop");

        // 4) Switch agent while Idle -> succeeds and emits SessionUpdated.
        state
            .resume_tokens
            .lock()
            .insert(shepherd1.id, "token-before-agent-switch".into());
        let resp3 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: Some(AgentKind::Codex),
                model: Some("gpt-5".into()),
            })
            .await;
        let DaemonResponse::Ok { data: d3 } = resp3 else {
            panic!("agent switch GetOrCreateAssistant failed: {resp3:?}");
        };
        let shepherd3: SessionInfo = serde_json::from_value(d3["session"].clone()).unwrap();
        assert_eq!(shepherd3.id, shepherd1.id);
        assert_eq!(shepherd3.agent, AgentKind::Codex);
        assert_eq!(shepherd3.model.as_deref(), Some("gpt-5"));
        assert!(!state.resume_tokens.lock().contains_key(&shepherd1.id));

        let ev2 = rx
            .try_recv()
            .expect("expected SessionUpdated after agent switch");
        match ev2 {
            DaemonEvent::SessionUpdated { session } => {
                assert_eq!(session.agent, AgentKind::Codex);
                assert_eq!(session.model.as_deref(), Some("gpt-5"));
            }
            other => panic!("expected SessionUpdated, got {other:?}"),
        }

        // 5) While Working, agent must NOT be switched mid-turn.
        let mut working = state.ledger().get_session(shepherd1.id).unwrap().unwrap();
        working.state = AgentState::Working {
            progress: None,
            message: Some("running".into()),
        };
        state.ledger().upsert_session(&working).unwrap();

        let resp4 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: Some(AgentKind::Claude),
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: d4 } = resp4 else {
            panic!("working GetOrCreateAssistant failed: {resp4:?}");
        };
        let shepherd4: SessionInfo = serde_json::from_value(d4["session"].clone()).unwrap();
        assert_eq!(
            shepherd4.agent,
            AgentKind::Codex,
            "agent should not switch while Shepherd is Working"
        );

        // 6) While Error, switching agent succeeds and clears Error to Idle.
        let mut errored = state.ledger().get_session(shepherd1.id).unwrap().unwrap();
        errored.state = AgentState::Error {
            message: "previous failure".into(),
        };
        state.ledger().upsert_session(&errored).unwrap();

        let resp5 = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(ws_a_str.clone()),
                agent: Some(AgentKind::Mock),
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data: d5 } = resp5 else {
            panic!("error recovery GetOrCreateAssistant failed: {resp5:?}");
        };
        let shepherd5: SessionInfo = serde_json::from_value(d5["session"].clone()).unwrap();
        assert_eq!(shepherd5.workspace_path, ws_a_str);
        assert_eq!(shepherd5.cwd.as_deref(), Some(ws_a_str.as_str()));
        assert_eq!(shepherd5.agent, AgentKind::Mock);
        assert_eq!(shepherd5.model, None);
        assert_eq!(shepherd5.state, AgentState::Idle);
        assert_eq!(
            state.ledger().list_messages(shepherd1.id).unwrap().len(),
            1,
            "singleton Shepherd must never duplicate its intro message"
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn legacy_assistant_label_migrates_to_shepherd_on_start_and_get_or_create() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("legacy_assistant.db");
        let ws = tmp.path().display().to_string();

        // Seed a persisted SessionRole::Assistant row with a legacy label ("Root · App Assistant").
        let ledger = Ledger::open(&db_path).unwrap();
        let now = Utc::now();
        let sid = new_id();
        let mut legacy_session = SessionInfo {
            id: sid,
            label: "Root · App Assistant".to_string(),
            workspace_path: ws.clone(),
            host: "test-host".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            state: AgentState::Idle,
            role: SessionRole::Assistant,
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(ws.clone()),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        ledger.upsert_session(&legacy_session).unwrap();
        let intro_msg_id = new_id();
        ledger
            .append_message(&ChatMessage {
                id: intro_msg_id,
                session_id: sid,
                role: ChatRole::Assistant,
                content: "Hi, I'm **Muse** — your app-wide xQcode assistant. Ask Muse anything."
                    .to_string(),
                tool_name: None,
                attachments: Vec::new(),
                metadata: Some(serde_json::json!({ "assistant_intro": true })),
                created_at: now,
            })
            .unwrap();
        drop(ledger);

        // 1) DaemonState::start automatically migrates any legacy assistant label & intro to Shepherd.
        let state = test_state(tmp.path(), db_path.clone()).await;
        let migrated = state.ledger().get_session(sid).unwrap().unwrap();
        assert_eq!(migrated.label, SHEPHERD_ASSISTANT_LABEL);
        let msgs_after_start = state.ledger().list_messages(sid).unwrap();
        assert_eq!(msgs_after_start.len(), 1);
        assert_eq!(
            msgs_after_start[0].content,
            "Hi, I'm **Shepherd** — your app-wide xQcode assistant. Ask Shepherd anything."
        );

        // 2) If a stale non-Shepherd label or legacy Towa intro is present at runtime,
        //    GetOrCreateAssistant also migrates and persists both.
        legacy_session.label = "Legacy · App Assistant".to_string();
        state.ledger().upsert_session(&legacy_session).unwrap();
        state
            .ledger()
            .append_message(&ChatMessage {
                id: intro_msg_id,
                session_id: sid,
                role: ChatRole::Assistant,
                content: "Hi, I'm **Towa** — your app-wide xQcode assistant. Ask Towa anything."
                    .to_string(),
                tool_name: None,
                attachments: Vec::new(),
                metadata: Some(serde_json::json!({ "assistant_intro": true })),
                created_at: now,
            })
            .unwrap();
        let resp = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: None,
                model: None,
            })
            .await;
        let DaemonResponse::Ok { data } = resp else {
            panic!("GetOrCreateAssistant failed: {resp:?}");
        };
        let returned: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(returned.id, sid);
        assert_eq!(returned.label, SHEPHERD_ASSISTANT_LABEL);
        assert_eq!(
            state.ledger().get_session(sid).unwrap().unwrap().label,
            SHEPHERD_ASSISTANT_LABEL
        );
        let msgs_after_rpc = state.ledger().list_messages(sid).unwrap();
        assert_eq!(
            msgs_after_rpc[0].content,
            "Hi, I'm **Shepherd** — your app-wide xQcode assistant. Ask Shepherd anything."
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn broadcast_prompt_dispatches_to_matching_gui_sessions() {
        let tmp = TempDir::new().unwrap();
        let ws_a = tmp.path().join("ws-a");
        let ws_b = tmp.path().join("ws-b");
        std::fs::create_dir_all(&ws_a).unwrap();
        std::fs::create_dir_all(&ws_b).unwrap();
        let ws_a_str = ws_a.display().to_string();
        let ws_b_str = ws_b.display().to_string();

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        // Empty broadcast prompt must be rejected.
        let empty = state
            .handle_request(DaemonRequest::BroadcastPrompt {
                prompt: "   ".into(),
                workspace_path: None,
                exclude_session_id: None,
            })
            .await;
        assert!(matches!(empty, DaemonResponse::Error { code: 400, .. }));

        // Create Shepherd (excluded from broadcast), two GUI sessions in ws_a, and one GUI session in ws_b.
        let shepherd_resp = state
            .handle_request(DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(ws_a_str.clone()),
                agent: Some(AgentKind::Mock),
                model: None,
            })
            .await;
        let DaemonResponse::Ok {
            data: shepherd_data,
        } = shepherd_resp
        else {
            panic!("GetOrCreateAssistant failed: {shepherd_resp:?}");
        };
        let shepherd: SessionInfo =
            serde_json::from_value(shepherd_data["session"].clone()).unwrap();

        let mk = |label: &str, ws: &str| DaemonRequest::CreateSession {
            label: Some(label.into()),
            workspace_path: ws.into(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: None,
            rows: None,
        };
        let s1: SessionInfo = match state.handle_request(mk("a-1", &ws_a_str)).await {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create a-1 failed: {other:?}"),
        };
        let s2: SessionInfo = match state.handle_request(mk("a-2", &ws_a_str)).await {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create a-2 failed: {other:?}"),
        };
        let s3: SessionInfo = match state.handle_request(mk("b-1", &ws_b_str)).await {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create b-1 failed: {other:?}"),
        };

        // 1) Filtered broadcast to ws_a (with trailing slash) excluding s2 -> only s1 receives it.
        let b1 = state
            .handle_request(DaemonRequest::BroadcastPrompt {
                prompt: "Run workspace A checks".into(),
                workspace_path: Some(format!("{ws_a_str}/")),
                exclude_session_id: Some(s2.id),
            })
            .await;
        let DaemonResponse::Ok { data: b1_data } = b1 else {
            panic!("filtered broadcast failed: {b1:?}");
        };
        let ids1: Vec<SessionId> =
            serde_json::from_value(b1_data["dispatched_session_ids"].clone()).unwrap();
        assert_eq!(b1_data["count"].as_u64(), Some(1));
        assert_eq!(ids1, vec![s1.id]);

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            if matches!(
                state.ledger().get_session(s1.id).unwrap().unwrap().state,
                AgentState::Done { .. }
            ) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        let s1_msgs = state.ledger().list_messages(s1.id).unwrap();
        assert!(
            s1_msgs
                .iter()
                .any(|m| m.role == ChatRole::User
                    && m.content == "[Broadcast] Run workspace A checks")
        );
        assert!(s1_msgs.iter().any(|m| m.role == ChatRole::Assistant));
        assert!(state.ledger().list_messages(s2.id).unwrap().is_empty());
        assert!(state.ledger().list_messages(s3.id).unwrap().is_empty());
        assert!(
            !state
                .ledger()
                .list_messages(shepherd.id)
                .unwrap()
                .iter()
                .any(|m| m.content.contains("[Broadcast]"))
        );

        // 2) Global broadcast -> dispatches to s1, s2, s3 in parallel (and still excludes Shepherd).
        let b2 = state
            .handle_request(DaemonRequest::BroadcastPrompt {
                prompt: "Sync all branches now".into(),
                workspace_path: None,
                exclude_session_id: None,
            })
            .await;
        let DaemonResponse::Ok { data: b2_data } = b2 else {
            panic!("global broadcast failed: {b2:?}");
        };
        let ids2: Vec<SessionId> =
            serde_json::from_value(b2_data["dispatched_session_ids"].clone()).unwrap();
        assert_eq!(b2_data["count"].as_u64(), Some(3));
        assert!(ids2.contains(&s1.id) && ids2.contains(&s2.id) && ids2.contains(&s3.id));
        assert!(!ids2.contains(&shepherd.id));

        let deadline2 = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut all_done = false;
        while tokio::time::Instant::now() < deadline2 {
            let d2 = matches!(
                state.ledger().get_session(s2.id).unwrap().unwrap().state,
                AgentState::Done { .. }
            );
            let d3 = matches!(
                state.ledger().get_session(s3.id).unwrap().unwrap().state,
                AgentState::Done { .. }
            );
            if d2 && d3 {
                all_done = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
        assert!(all_done, "broadcast targets should finish GUI turns");
        assert!(
            state
                .ledger()
                .list_messages(s2.id)
                .unwrap()
                .iter()
                .any(|m| m.role == ChatRole::User
                    && m.content == "[Broadcast] Sync all branches now")
        );
        assert!(
            state
                .ledger()
                .list_messages(s3.id)
                .unwrap()
                .iter()
                .any(|m| m.role == ChatRole::User
                    && m.content == "[Broadcast] Sync all branches now")
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn one_for_all_shared_memory_injects_only_for_one_for_all_sessions_and_isolates_own_sessions()
     {
        use xqcode_proto::OneForAllConfig;

        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().display().to_string();

        // Seed a workspace skill to verify share_skills injection as well.
        let skill_dir = tmp.path().join(".agents/skills/rat-shared-skill");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: rat-shared-skill\ndescription: Shared skill test\n---\n# Skill\n",
        )
        .unwrap();

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;
        let mut rx = state.subscribe();

        // 1) Put a shared memory entry and verify MemoryUpdated + ListMemories query/filter.
        let put_resp = state
            .handle_request(DaemonRequest::PutMemory {
                key: "api-convention".into(),
                content: "Always use snake_case JSON keys".into(),
                tags: vec!["backend".into()],
                workspace_path: Some(ws.clone()),
                source_session_id: None,
                source_agent: Some(AgentKind::Agy),
            })
            .await;
        let DaemonResponse::Ok { data: mem_data } = put_resp else {
            panic!("PutMemory failed: {put_resp:?}");
        };
        let mem: MemoryEntry = serde_json::from_value(mem_data).unwrap();
        assert_eq!(mem.key, "api-convention");

        let ev_mem = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("expected MemoryUpdated event")
            .unwrap();
        assert!(matches!(ev_mem, DaemonEvent::MemoryUpdated { entry } if entry.id == mem.id));

        let listed_mem_resp = state
            .handle_request(DaemonRequest::ListMemories {
                query: Some("snake_case".into()),
                workspace_path: Some(ws.clone()),
                limit: Some(10),
            })
            .await;
        let DaemonResponse::Ok { data: lm_data } = listed_mem_resp else {
            panic!("ListMemories failed: {listed_mem_resp:?}");
        };
        let listed_mems: Vec<MemoryEntry> = serde_json::from_value(lm_data).unwrap();
        assert_eq!(listed_mems.len(), 1);
        assert_eq!(listed_mems[0].id, mem.id);

        // 2) Configure per-agent default mode (`codex` -> Own) via SetOneForAllConfig.
        let mut cfg = OneForAllConfig::default();
        cfg.agent_modes
            .insert("codex".to_string(), KnowledgeMode::Own);
        let set_cfg = state
            .handle_request(DaemonRequest::SetOneForAllConfig {
                config: cfg.clone(),
            })
            .await;
        assert!(matches!(set_cfg, DaemonResponse::Ok { .. }));

        let get_cfg_resp = state
            .handle_request(DaemonRequest::GetOneForAllConfig)
            .await;
        let DaemonResponse::Ok { data: cfg_data } = get_cfg_resp else {
            panic!("GetOneForAllConfig failed: {get_cfg_resp:?}");
        };
        let loaded_cfg: OneForAllConfig = serde_json::from_value(cfg_data).unwrap();
        assert_eq!(
            loaded_cfg.mode_for_agent(AgentKind::Codex),
            KnowledgeMode::Own
        );
        assert_eq!(
            loaded_cfg.mode_for_agent(AgentKind::Mock),
            KnowledgeMode::OneForAll
        );

        // New Codex session inherits Own mode from OneForAllConfig.
        let codex_sess: SessionInfo = match state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("codex-own".into()),
                workspace_path: ws.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Codex,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await
        {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create codex session failed: {other:?}"),
        };
        assert_eq!(codex_sess.knowledge_mode, KnowledgeMode::Own);

        // 3) Create two Mock sessions: one OneForAll, one switched to Own via SetSessionKnowledgeMode.
        let mk_mock = |label: &str| DaemonRequest::CreateSession {
            label: Some(label.into()),
            workspace_path: ws.clone(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: None,
            rows: None,
        };
        let ofa_sess: SessionInfo = match state.handle_request(mk_mock("shared-mock")).await {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create shared-mock failed: {other:?}"),
        };
        let own_sess: SessionInfo = match state.handle_request(mk_mock("isolated-mock")).await {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("create isolated-mock failed: {other:?}"),
        };
        assert_eq!(ofa_sess.knowledge_mode, KnowledgeMode::OneForAll);

        let toggle_resp = state
            .handle_request(DaemonRequest::SetSessionKnowledgeMode {
                session_id: own_sess.id,
                mode: KnowledgeMode::Own,
            })
            .await;
        let DaemonResponse::Ok { data: toggle_data } = toggle_resp else {
            panic!("SetSessionKnowledgeMode failed: {toggle_resp:?}");
        };
        let updated_own: SessionInfo =
            serde_json::from_value(toggle_data["session"].clone()).unwrap();
        assert_eq!(updated_own.knowledge_mode, KnowledgeMode::Own);

        // 4) Send the exact same prompt to both sessions and compare injected adapter prompts.
        let clean_prompt = "Explain our API rules";
        assert!(matches!(
            state
                .handle_request(DaemonRequest::SendPrompt {
                    session_id: ofa_sess.id,
                    prompt: clean_prompt.into(),
                    attachments: Vec::new(),
                })
                .await,
            DaemonResponse::Ok { .. }
        ));
        assert!(matches!(
            state
                .handle_request(DaemonRequest::SendPrompt {
                    session_id: own_sess.id,
                    prompt: clean_prompt.into(),
                    attachments: Vec::new(),
                })
                .await,
            DaemonResponse::Ok { .. }
        ));

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while tokio::time::Instant::now() < deadline {
            let s_ofa = state.ledger().get_session(ofa_sess.id).unwrap().unwrap();
            let s_own = state.ledger().get_session(own_sess.id).unwrap().unwrap();
            if matches!(s_ofa.state, AgentState::Done { .. })
                && matches!(s_own.state, AgentState::Done { .. })
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }

        // One-for-All session: clean ChatRole::User, injected shared memory + MCP + skills in adapter prompt.
        let ofa_msgs = state.ledger().list_messages(ofa_sess.id).unwrap();
        assert!(
            ofa_msgs
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == clean_prompt),
            "ChatRole::User must never be mutated with injected context"
        );
        assert!(
            ofa_msgs.iter().any(|m| {
                m.role == ChatRole::Assistant
                    && m.content.contains("[ONE-FOR-ALL SHARED KNOWLEDGE]")
            }),
            "One-for-All session adapter turn must receive [ONE-FOR-ALL SHARED KNOWLEDGE]"
        );
        let ofa_prompt = state
            .last_prompts
            .lock()
            .get(&ofa_sess.id)
            .cloned()
            .expect("ofa prompt recorded");
        assert!(ofa_prompt.contains("[ONE-FOR-ALL SHARED KNOWLEDGE]"));
        assert!(ofa_prompt.contains("api-convention"));
        assert!(ofa_prompt.contains("Always use snake_case JSON keys"));
        assert!(ofa_prompt.contains("xqc-mcp"));
        assert!(ofa_prompt.contains("rat-shared-skill"));

        // Own session: 100% isolated — zero One-for-All shared memory/MCP/skills injection!
        let own_msgs = state.ledger().list_messages(own_sess.id).unwrap();
        assert!(
            own_msgs
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == clean_prompt)
        );
        assert!(
            !own_msgs.iter().any(|m| {
                m.role == ChatRole::Assistant
                    && m.content.contains("[ONE-FOR-ALL SHARED KNOWLEDGE]")
            }),
            "Own session must NOT receive [ONE-FOR-ALL SHARED KNOWLEDGE]"
        );
        let own_prompt = state
            .last_prompts
            .lock()
            .get(&own_sess.id)
            .cloned()
            .expect("own prompt recorded");
        assert_eq!(own_prompt, clean_prompt);

        // 5) Turning master One-for-All switch OFF isolates even OneForAll sessions.
        cfg.enabled = false;
        assert!(matches!(
            state
                .handle_request(DaemonRequest::SetOneForAllConfig { config: cfg })
                .await,
            DaemonResponse::Ok { .. }
        ));
        assert!(matches!(
            state
                .handle_request(DaemonRequest::SendPrompt {
                    session_id: ofa_sess.id,
                    prompt: "Master switch check".into(),
                    attachments: Vec::new(),
                })
                .await,
            DaemonResponse::Ok { .. }
        ));
        let after_off_prompt = state
            .last_prompts
            .lock()
            .get(&ofa_sess.id)
            .cloned()
            .unwrap();
        assert_eq!(after_off_prompt, "Master switch check");

        // 6) DeleteMemory removes entry and emits MemoryDeleted.
        let del_resp = state
            .handle_request(DaemonRequest::DeleteMemory { id: mem.id })
            .await;
        let DaemonResponse::Ok { data: del_data } = del_resp else {
            panic!("DeleteMemory failed: {del_resp:?}");
        };
        assert_eq!(del_data["deleted"].as_bool(), Some(true));
        let remaining_mems = state.ledger().list_memories(None, None, 100).unwrap();
        assert!(remaining_mems.is_empty());

        state.shutdown();
    }

    #[tokio::test]
    async fn one_for_all_context_and_send_prompt_do_not_stall_concurrent_ping_requests() {
        let tmp = TempDir::new().unwrap();
        let ws = tmp.path().display().to_string();

        // Seed several skills so discover_skills performs real filesystem reads.
        for i in 0..8 {
            let skill_dir = tmp
                .path()
                .join(format!(".agents/skills/nonblock-skill-{i}"));
            std::fs::create_dir_all(&skill_dir).unwrap();
            std::fs::write(
                skill_dir.join("SKILL.md"),
                format!("---\nname: nonblock-skill-{i}\ndescription: test\n---\n# Skill {i}\n"),
            )
            .unwrap();
        }

        let state = test_state(tmp.path(), PathBuf::from(":memory:")).await;

        // 1) Simulate a kernel-stalled filesystem call (like macOS TCC open$NOCANCEL) inside
        //    discover_skills_blocking_with_timeout on the current-thread Tokio runtime and prove:
        //    (a) concurrent Ping RPCs on the daemon complete immediately while it is blocked,
        //    (b) the helper times out gracefully and returns an empty Vec instead of deadlocking.
        let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
        let blocked_ws = tmp.path().to_path_buf();
        let slow_task = tokio::spawn(async move {
            discover_skills_blocking_with_timeout(
                &blocked_ws,
                Duration::from_millis(120),
                move || {
                    let _ = started_tx.send(());
                    std::thread::sleep(Duration::from_millis(450));
                    Vec::new()
                },
            )
            .await
        });

        started_rx
            .await
            .expect("blocking skill discovery task should start on blocking pool");

        let ping_start = Instant::now();
        for _ in 0..10 {
            let resp = state.handle_request(DaemonRequest::Ping).await;
            assert!(
                matches!(resp, DaemonResponse::Ok { ref data } if data["pong"] == true),
                "Ping must succeed while skill discovery is blocked: {resp:?}"
            );
        }
        assert!(
            ping_start.elapsed() < Duration::from_millis(100),
            "10 concurrent Ping RPCs must not be stalled by blocking skill discovery (took {:?})",
            ping_start.elapsed()
        );

        let timed_out_skills = slow_task.await.expect("slow skill task should not panic");
        assert!(
            timed_out_skills.is_empty(),
            "timed-out skill discovery must return empty Vec gracefully"
        );

        // 2) Run build_one_for_all_context_block and SendPrompt concurrently with Ping RPCs.
        let sess: SessionInfo = match state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("nonblock-check".into()),
                workspace_path: ws.clone(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await
        {
            DaemonResponse::Ok { data } => serde_json::from_value(data).unwrap(),
            other => panic!("CreateSession failed: {other:?}"),
        };

        let ctx_state = state.clone();
        let ctx_sess = sess.clone();
        let send_state = state.clone();
        let ping_state = state.clone();

        let (ofa_block, send_resp, pings_ok) = tokio::join!(
            async move { ctx_state.build_one_for_all_context_block(&ctx_sess).await },
            async move {
                send_state
                    .handle_request(DaemonRequest::SendPrompt {
                        session_id: sess.id,
                        prompt: "Verify non-blocking prompt dispatch".into(),
                        attachments: Vec::new(),
                    })
                    .await
            },
            async move {
                let mut ok_count = 0usize;
                for _ in 0..15 {
                    let resp = ping_state.handle_request(DaemonRequest::Ping).await;
                    if matches!(resp, DaemonResponse::Ok { ref data } if data["pong"] == true) {
                        ok_count += 1;
                    }
                    tokio::task::yield_now().await;
                }
                ok_count
            }
        );

        let ofa_text = ofa_block.expect("One-for-All context block should include seeded skills");
        assert!(ofa_text.contains("nonblock-skill-0"));
        assert!(matches!(send_resp, DaemonResponse::Ok { .. }));
        assert_eq!(pings_ok, 15, "all concurrent Ping requests must succeed");

        state.shutdown();
    }
}

#[cfg(test)]
mod phase3_tests {
    use super::*;
    use tempfile::TempDir;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use xqcode_core::{MockAudioRecorder, MockSttProvider};
    use xqcode_proto::{PairedDevice, PairingTicket, QuotaPolicy, VoiceCaptureStatus};

    async fn test_state(dir: &Path) -> Arc<DaemonState> {
        let config = DaemonConfig {
            socket_path: dir.join("xqcd.sock"),
            db_path: PathBuf::from(":memory:"),
            workspace_path: dir.to_path_buf(),
            ..DaemonConfig::default()
        };
        DaemonState::new(config).await.expect("start DaemonState")
    }

    async fn ok(state: &Arc<DaemonState>, req: DaemonRequest) -> serde_json::Value {
        match state.handle_request(req.clone()).await {
            DaemonResponse::Ok { data } => data,
            other => panic!("expected Ok for {req:?}, got {other:?}"),
        }
    }

    async fn err_code(state: &Arc<DaemonState>, req: DaemonRequest) -> i32 {
        match state.handle_request(req.clone()).await {
            DaemonResponse::Error { code, .. } => code,
            other => panic!("expected Error for {req:?}, got {other:?}"),
        }
    }

    async fn create_mock_session(state: &Arc<DaemonState>, dir: &Path, label: &str) -> SessionInfo {
        let data = ok(
            state,
            DaemonRequest::CreateSession {
                label: Some(label.into()),
                workspace_path: dir.display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            },
        )
        .await;
        serde_json::from_value(data).unwrap()
    }

    async fn wait_for_assistant_message(state: &Arc<DaemonState>, sid: SessionId) -> String {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
        loop {
            let msgs = state.ledger().list_messages(sid).unwrap();
            if let Some(m) = msgs.iter().find(|m| m.role == ChatRole::Assistant) {
                return m.content.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "timed out waiting for assistant message; msgs={msgs:?}"
            );
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
    }

    fn drain(rx: &mut broadcast::Receiver<DaemonEvent>) -> Vec<DaemonEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    async fn create_ticket(state: &Arc<DaemonState>) -> PairingTicket {
        let data = ok(
            state,
            DaemonRequest::CreatePairingTicket {
                ttl_secs: Some(120),
                label: Some("test phone".into()),
            },
        )
        .await;
        serde_json::from_value(data["ticket"].clone()).unwrap()
    }

    async fn http_call(
        base_url: &str,
        method: &str,
        path: &str,
        bearer: Option<&str>,
        body: &str,
    ) -> (u16, serde_json::Value) {
        let addr = base_url.trim_start_matches("http://");
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut req = format!(
            "{method} {path} HTTP/1.1\r\nHost: {addr}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len()
        );
        if let Some(tok) = bearer {
            req.push_str(&format!("Authorization: Bearer {tok}\r\n"));
        }
        req.push_str("\r\n");
        req.push_str(body);
        stream.write_all(req.as_bytes()).await.unwrap();
        let mut raw = Vec::new();
        tokio::time::timeout(Duration::from_secs(10), stream.read_to_end(&mut raw))
            .await
            .expect("HTTP response timed out")
            .unwrap();
        let text = String::from_utf8(raw).unwrap();
        let status: u16 = text
            .split(' ')
            .nth(1)
            .and_then(|s| s.parse().ok())
            .unwrap_or_else(|| panic!("bad status line: {text}"));
        let (_, body) = text.split_once("\r\n\r\n").expect("header/body split");
        (status, serde_json::from_str(body).unwrap())
    }

    // --- Party Mode ---

    #[test]
    fn apply_party_mode_injects_marker_guardrails_and_is_idempotent() {
        let prompt = "Add a retry to the uploader".to_string();
        assert_eq!(apply_party_mode(false, prompt.clone()), prompt);

        let partied = apply_party_mode(true, prompt.clone());
        assert!(partied.starts_with(PARTY_MODE_MARKER));
        assert!(
            partied.ends_with(&prompt),
            "user request must be preserved verbatim"
        );
        for needle in [
            "surreal metaphors",
            "ASCII",
            "creative twist",
            "brainstorming",
            "green",
        ] {
            assert!(partied.contains(needle), "directive missing `{needle}`");
        }
        assert_eq!(apply_party_mode(true, partied.clone()), partied);
    }

    #[tokio::test]
    async fn party_mode_toggle_persists_emits_and_reaches_agent_prompt() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let party = create_mock_session(&state, tmp.path(), "party").await;
        let plain = create_mock_session(&state, tmp.path(), "plain").await;
        assert!(!party.party_mode);

        let mut rx = state.subscribe();
        let data = ok(
            &state,
            DaemonRequest::SetSessionPartyMode {
                session_id: party.id,
                enabled: true,
            },
        )
        .await;
        let toggled: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert!(toggled.party_mode);
        assert!(
            state
                .ledger()
                .get_session(party.id)
                .unwrap()
                .unwrap()
                .party_mode
        );
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::SessionUpdated { session } if session.id == party.id && session.party_mode
        )));

        assert_eq!(
            err_code(
                &state,
                DaemonRequest::SetSessionPartyMode {
                    session_id: new_id(),
                    enabled: true,
                },
            )
            .await,
            404
        );

        // The Mock adapter echoes the head of the prompt it received.
        for (sid, prompt) in [
            (party.id, "ship the feature"),
            (plain.id, "ship the feature"),
        ] {
            ok(
                &state,
                DaemonRequest::SendPrompt {
                    session_id: sid,
                    prompt: prompt.into(),
                    attachments: Vec::new(),
                },
            )
            .await;
        }
        let party_reply = wait_for_assistant_message(&state, party.id).await;
        let plain_reply = wait_for_assistant_message(&state, plain.id).await;
        assert!(
            party_reply.contains(PARTY_MODE_MARKER),
            "party session prompt must carry the directive: {party_reply}"
        );
        assert!(!plain_reply.contains(PARTY_MODE_MARKER));

        // ChatRole::User stays clean.
        let party_msgs = state.ledger().list_messages(party.id).unwrap();
        assert!(
            party_msgs
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == "ship the feature")
        );

        // Party flag survives the turn and can be turned off again.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while matches!(
            state.ledger().get_session(party.id).unwrap().unwrap().state,
            AgentState::Working { .. } | AgentState::Idle
        ) && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(
            state
                .ledger()
                .get_session(party.id)
                .unwrap()
                .unwrap()
                .party_mode
        );
        let data = ok(
            &state,
            DaemonRequest::SetSessionPartyMode {
                session_id: party.id,
                enabled: false,
            },
        )
        .await;
        assert_eq!(data["session"]["party_mode"], serde_json::json!(false));

        state.shutdown();
    }

    // --- Pairing ---

    #[tokio::test]
    async fn pairing_ticket_create_redeem_replay_reject_and_revoke() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let mut rx = state.subscribe();

        let ticket = create_ticket(&state).await;
        assert!(ticket.single_use);
        assert_eq!(ticket.endpoint, state.mobile_api_base_url());
        assert!(ticket.endpoint.starts_with("http://127.0.0.1:"));
        assert!(!ticket.qr_ascii.is_empty() && !ticket.qr_matrix.is_empty());
        let parsed = xqcode_core::parse_pairing_uri(&ticket.pairing_uri).unwrap();
        assert_eq!(parsed.token, ticket.token);
        assert_eq!(parsed.endpoint, ticket.endpoint);

        let redeem = DaemonRequest::RedeemPairingTicket {
            token: ticket.token.clone(),
            device_name: "Test iPhone".into(),
            platform: "ios".into(),
        };
        let data = ok(&state, redeem.clone()).await;
        let device: PairedDevice = serde_json::from_value(data["device"].clone()).unwrap();
        let bearer = data["bearer_token"].as_str().unwrap().to_string();
        assert_eq!(device.device_name, "Test iPhone");
        assert_ne!(bearer, ticket.token);
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::PairedDevicesUpdated { devices } if devices.iter().any(|d| d.device_id == device.device_id)
        )));

        // Single-use: replay and unknown tokens are rejected as unauthorized.
        assert_eq!(err_code(&state, redeem).await, 401);
        assert_eq!(
            err_code(
                &state,
                DaemonRequest::RedeemPairingTicket {
                    token: "definitely-not-a-ticket".into(),
                    device_name: "x".into(),
                    platform: "ios".into(),
                },
            )
            .await,
            401
        );

        let listed = ok(&state, DaemonRequest::ListPairedDevices).await;
        let devices: Vec<PairedDevice> = serde_json::from_value(listed["devices"].clone()).unwrap();
        assert_eq!(devices.len(), 1);
        assert!(!devices[0].revoked);
        assert!(
            state
                .ledger()
                .authenticate_device_token(&bearer)
                .unwrap()
                .is_some()
        );

        let data = ok(
            &state,
            DaemonRequest::RevokePairedDevice {
                device_id: device.device_id,
            },
        )
        .await;
        assert_eq!(data["revoked"], serde_json::json!(true));
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::PairedDevicesUpdated { devices } if devices.iter().all(|d| d.revoked)
        )));
        assert!(
            state
                .ledger()
                .authenticate_device_token(&bearer)
                .unwrap()
                .is_none()
        );

        let data = ok(
            &state,
            DaemonRequest::RevokePairedDevice {
                device_id: new_id(),
            },
        )
        .await;
        assert_eq!(data["revoked"], serde_json::json!(false));

        state.shutdown();
    }

    #[tokio::test]
    async fn mobile_http_api_enforces_bearer_auth_and_revocation() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let base = state.mobile_api_base_url();
        let sess = create_mock_session(&state, tmp.path(), "http-visible").await;

        // Unauthenticated access is rejected.
        let (status, _) = http_call(&base, "GET", "/api/v1/sessions", None, "").await;
        assert_eq!(status, 401);
        let (status, _) = http_call(&base, "GET", "/api/v1/sessions", Some("bogus"), "").await;
        assert_eq!(status, 401);
        let (status, _) = http_call(&base, "POST", "/api/v1/rpc", None, r#""ping""#).await;
        assert_eq!(status, 401);

        // Redeem over HTTP.
        let ticket = create_ticket(&state).await;
        let redeem_body = serde_json::json!({
            "token": ticket.token,
            "device_name": "Pixel 9",
            "platform": "android",
        })
        .to_string();
        let (status, body) =
            http_call(&base, "POST", "/api/v1/pair/redeem", None, &redeem_body).await;
        assert_eq!(status, 200, "redeem failed: {body}");
        let bearer = body["bearer_token"].as_str().unwrap().to_string();
        assert_eq!(body["device"]["platform"], "android");

        let (status, _) = http_call(&base, "POST", "/api/v1/pair/redeem", None, &redeem_body).await;
        assert_eq!(status, 401, "replayed pairing token must be rejected");
        let (status, _) = http_call(&base, "POST", "/api/v1/pair/redeem", None, "{oops").await;
        assert_eq!(status, 400);

        // Authenticated reads + RPC.
        let (status, body) = http_call(&base, "GET", "/api/v1/sessions", Some(&bearer), "").await;
        assert_eq!(status, 200);
        let sessions: Vec<SessionInfo> = serde_json::from_value(body["sessions"].clone()).unwrap();
        assert!(sessions.iter().any(|s| s.id == sess.id));

        let ping = serde_json::to_string(&DaemonRequest::Ping).unwrap();
        let (status, body) = http_call(&base, "POST", "/api/v1/rpc", Some(&bearer), &ping).await;
        assert_eq!(status, 200);
        let resp: DaemonResponse = serde_json::from_value(body).unwrap();
        assert_eq!(
            resp,
            DaemonResponse::Ok {
                data: serde_json::json!({ "pong": true })
            }
        );

        let envelope = serde_json::to_string(&xqcode_proto::RpcEnvelope {
            id: 42,
            request: DaemonRequest::ListPairedDevices,
        })
        .unwrap();
        let (status, body) =
            http_call(&base, "POST", "/api/v1/rpc", Some(&bearer), &envelope).await;
        assert_eq!(status, 200);
        let env: xqcode_proto::RpcResponseEnvelope = serde_json::from_value(body).unwrap();
        assert_eq!(env.id, 42);
        assert!(matches!(env.result, DaemonResponse::Ok { .. }));

        let shutdown = serde_json::to_string(&DaemonRequest::Shutdown {
            clear_sessions: true,
        })
        .unwrap();
        let (status, body) =
            http_call(&base, "POST", "/api/v1/rpc", Some(&bearer), &shutdown).await;
        assert_eq!(status, 403);
        assert!(matches!(
            serde_json::from_value::<DaemonResponse>(body).unwrap(),
            DaemonResponse::Error { code: 403, .. }
        ));
        assert!(!state.is_shutdown());

        let (status, _) = http_call(&base, "POST", "/api/v1/rpc", Some(&bearer), "{bad").await;
        assert_eq!(status, 400);
        let (status, _) = http_call(&base, "DELETE", "/api/v1/sessions", Some(&bearer), "").await;
        assert_eq!(status, 405);
        let (status, _) = http_call(&base, "GET", "/nope", Some(&bearer), "").await;
        assert_eq!(status, 404);

        // Revocation immediately cuts off the device.
        let device_id: uuid::Uuid = state.ledger().list_paired_devices().unwrap()[0].device_id;
        ok(&state, DaemonRequest::RevokePairedDevice { device_id }).await;
        let (status, _) = http_call(&base, "GET", "/api/v1/sessions", Some(&bearer), "").await;
        assert_eq!(status, 401);
        let (status, _) = http_call(&base, "POST", "/api/v1/rpc", Some(&bearer), &ping).await;
        assert_eq!(status, 401);

        state.shutdown();
    }

    // --- Voice ---

    #[tokio::test]
    async fn voice_status_reports_real_backends_shape() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let data = ok(&state, DaemonRequest::VoiceStatus).await;
        let status: VoiceCaptureStatus = serde_json::from_value(data["status"].clone()).unwrap();
        assert!(!status.recording);
        assert_eq!(status.duration_ms, 0);
        assert!(!status.backend.is_empty());
        assert!(!status.stt_provider.is_empty());
        state.shutdown();
    }

    #[tokio::test]
    async fn voice_capture_start_stop_transcribes_normalizes_and_auto_sends() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        state.set_voice_backends(
            Arc::new(MockAudioRecorder::new()),
            VoicePipeline::new(Arc::new(MockSttProvider::new("astrid swarm it harder"))),
        );
        let sess = create_mock_session(&state, tmp.path(), "voice").await;
        let mut rx = state.subscribe();

        let data = ok(&state, DaemonRequest::VoiceStatus).await;
        let status: VoiceCaptureStatus = serde_json::from_value(data["status"].clone()).unwrap();
        assert_eq!(status.backend, "mock-audio");
        assert_eq!(status.stt_provider, "mock-stt");
        assert!(status.stt_available && !status.recording);

        assert_eq!(
            err_code(
                &state,
                DaemonRequest::StopVoiceCapture {
                    session_id: None,
                    auto_send: false,
                },
            )
            .await,
            400
        );

        let data = ok(&state, DaemonRequest::StartVoiceCapture).await;
        assert_eq!(data["status"]["recording"], serde_json::json!(true));
        assert_eq!(
            err_code(&state, DaemonRequest::StartVoiceCapture).await,
            400
        );
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::VoiceCaptureStateChanged { status } if status.recording
        )));

        let data = ok(
            &state,
            DaemonRequest::StopVoiceCapture {
                session_id: Some(sess.id),
                auto_send: true,
            },
        )
        .await;
        assert_eq!(data["raw_transcript"], "astrid swarm it harder");
        let normalized = data["normalized_prompt"].as_str().unwrap();
        assert!(normalized.contains("Astra'd"), "normalized: {normalized}");
        assert_eq!(data["status"]["recording"], serde_json::json!(false));
        assert_eq!(data["auto_sent"], serde_json::json!(true));

        let events = drain(&mut rx);
        assert!(events.iter().any(|ev| matches!(
            ev,
            DaemonEvent::VoiceCaptureStateChanged { status } if !status.recording
        )));
        assert!(events.iter().any(|ev| matches!(
            ev,
            DaemonEvent::VoiceTranscriptReady { raw_transcript, session_id, .. }
                if raw_transcript == "astrid swarm it harder" && *session_id == Some(sess.id)
        )));
        let reply = wait_for_assistant_message(&state, sess.id).await;
        assert!(reply.starts_with("Mock response"), "reply: {reply}");

        state.shutdown();
    }

    #[tokio::test]
    async fn transcribe_voice_file_validates_path_and_skips_send_without_session() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        state.set_voice_backends(
            Arc::new(MockAudioRecorder::new()),
            VoicePipeline::new(Arc::new(MockSttProvider::new("cloud code fix the build"))),
        );
        let mut rx = state.subscribe();

        let wav = tmp.path().join("memo.WAV");
        std::fs::write(&wav, b"RIFF....WAVE").unwrap();
        let data = ok(
            &state,
            DaemonRequest::TranscribeVoiceFile {
                audio_path: wav.display().to_string(),
                session_id: None,
                auto_send: true,
            },
        )
        .await;
        assert_eq!(data["normalized_prompt"], "Claude Code fix the build");
        assert_eq!(data["auto_sent"], serde_json::json!(false));
        assert!(wav.exists(), "caller-owned audio files must not be deleted");
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::VoiceTranscriptReady { normalized_prompt, session_id: None, .. }
                if normalized_prompt == "Claude Code fix the build"
        )));

        let txt = tmp.path().join("notes.txt");
        std::fs::write(&txt, b"hi").unwrap();
        for bad in [
            txt.display().to_string(),
            tmp.path().join("missing.wav").display().to_string(),
            tmp.path().display().to_string(),
        ] {
            assert_eq!(
                err_code(
                    &state,
                    DaemonRequest::TranscribeVoiceFile {
                        audio_path: bad,
                        session_id: None,
                        auto_send: false,
                    },
                )
                .await,
                400
            );
        }

        // Unavailable STT surfaces as 503.
        state.set_voice_backends(
            Arc::new(MockAudioRecorder::new()),
            VoicePipeline::new(Arc::new(MockSttProvider::unavailable())),
        );
        assert_eq!(
            err_code(
                &state,
                DaemonRequest::TranscribeVoiceFile {
                    audio_path: wav.display().to_string(),
                    session_id: None,
                    auto_send: false,
                },
            )
            .await,
            503
        );

        state.shutdown();
    }

    // --- SetSessionModel & RenameSession ---

    #[tokio::test]
    async fn set_session_model_updates_agent_model_clears_resume_token_persists_and_emits() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let sess = create_mock_session(&state, tmp.path(), "model-switch").await;
        assert_eq!(sess.agent, AgentKind::Mock);
        assert_eq!(sess.model, None);

        // Seed a stale resume token before switching agent + model.
        state
            .resume_tokens
            .lock()
            .insert(sess.id, "stale-mock-token".into());

        let mut rx = state.subscribe();
        let data = ok(
            &state,
            DaemonRequest::SetSessionModel {
                session_id: sess.id,
                agent: Some(AgentKind::Claude),
                model: Some("  claude-sonnet-4-5  ".into()),
            },
        )
        .await;
        let updated: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(updated.agent, AgentKind::Claude);
        assert_eq!(updated.model.as_deref(), Some("claude-sonnet-4-5"));
        assert!(!state.resume_tokens.lock().contains_key(&sess.id));

        let persisted = state.ledger().get_session(sess.id).unwrap().unwrap();
        assert_eq!(persisted.agent, AgentKind::Claude);
        assert_eq!(persisted.model.as_deref(), Some("claude-sonnet-4-5"));
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::SessionUpdated { session }
                if session.id == sess.id
                    && session.agent == AgentKind::Claude
                    && session.model.as_deref() == Some("claude-sonnet-4-5")
        )));

        // Re-selecting the same agent + model preserves an active resume token.
        state
            .resume_tokens
            .lock()
            .insert(sess.id, "claude-token-1".into());
        ok(
            &state,
            DaemonRequest::SetSessionModel {
                session_id: sess.id,
                agent: Some(AgentKind::Claude),
                model: Some("claude-sonnet-4-5".into()),
            },
        )
        .await;
        assert_eq!(
            state.resume_tokens.lock().get(&sess.id).map(String::as_str),
            Some("claude-token-1")
        );

        // Changing only the model clears the resume token and keeps the current agent.
        let data = ok(
            &state,
            DaemonRequest::SetSessionModel {
                session_id: sess.id,
                agent: None,
                model: Some("claude-opus-4-6".into()),
            },
        )
        .await;
        let updated: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(updated.agent, AgentKind::Claude);
        assert_eq!(updated.model.as_deref(), Some("claude-opus-4-6"));
        assert!(!state.resume_tokens.lock().contains_key(&sess.id));

        // Whitespace-only model resets model to None and clears the resume token.
        state
            .resume_tokens
            .lock()
            .insert(sess.id, "claude-token-2".into());
        let data = ok(
            &state,
            DaemonRequest::SetSessionModel {
                session_id: sess.id,
                agent: None,
                model: Some("   ".into()),
            },
        )
        .await;
        let updated: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(updated.model, None);
        assert!(!state.resume_tokens.lock().contains_key(&sess.id));

        // Unknown session returns 404.
        assert_eq!(
            err_code(
                &state,
                DaemonRequest::SetSessionModel {
                    session_id: new_id(),
                    agent: Some(AgentKind::Codex),
                    model: None,
                },
            )
            .await,
            404
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn rename_session_persists_emits_caps_and_rejects_invalid_labels() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let sess = create_mock_session(&state, tmp.path(), "original").await;

        let mut rx = state.subscribe();
        let data = ok(
            &state,
            DaemonRequest::RenameSession {
                session_id: sess.id,
                label: "  Fix Auth Flow  ".into(),
            },
        )
        .await;
        let renamed: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(renamed.label, "Fix Auth Flow");
        assert_eq!(
            state.ledger().get_session(sess.id).unwrap().unwrap().label,
            "Fix Auth Flow"
        );
        assert!(drain(&mut rx).iter().any(|ev| matches!(
            ev,
            DaemonEvent::SessionUpdated { session }
                if session.id == sess.id && session.label == "Fix Auth Flow"
        )));

        // Labels over 120 chars are capped at 120 chars.
        let long_label = "x".repeat(150);
        let data = ok(
            &state,
            DaemonRequest::RenameSession {
                session_id: sess.id,
                label: long_label,
            },
        )
        .await;
        let capped: SessionInfo = serde_json::from_value(data["session"].clone()).unwrap();
        assert_eq!(capped.label.chars().count(), 120);

        // Empty / whitespace-only labels are rejected with 400.
        for empty in ["", "   \t\n  "] {
            match state
                .handle_request(DaemonRequest::RenameSession {
                    session_id: sess.id,
                    label: empty.into(),
                })
                .await
            {
                DaemonResponse::Error { code, message } => {
                    assert_eq!(code, 400);
                    assert_eq!(message, "session label cannot be empty");
                }
                other => panic!("expected 400 error for empty label, got {other:?}"),
            }
        }

        // Labels containing control characters are rejected with 400.
        for bad in ["line1\nline2", "null\0byte", "ansi\x1b[31mred", "tab\there"] {
            assert_eq!(
                err_code(
                    &state,
                    DaemonRequest::RenameSession {
                        session_id: sess.id,
                        label: bad.into(),
                    },
                )
                .await,
                400,
                "control-char label `{bad:?}` should be rejected"
            );
        }

        // Unknown session returns 404.
        assert_eq!(
            err_code(
                &state,
                DaemonRequest::RenameSession {
                    session_id: new_id(),
                    label: "Valid Label".into(),
                },
            )
            .await,
            404
        );

        state.shutdown();
    }

    #[tokio::test]
    async fn mid_turn_user_mutations_survive_gui_turn_completion() {
        let tmp = TempDir::new().unwrap();
        let state = test_state(tmp.path()).await;
        let stale_snapshot = create_mock_session(&state, tmp.path(), "before-turn").await;
        let sid = stale_snapshot.id;

        // Simulate user toggling Party Mode, Knowledge Mode, renaming, and switching agent/model
        // after the turn was dispatched with `stale_snapshot`.
        ok(
            &state,
            DaemonRequest::RenameSession {
                session_id: sid,
                label: "Renamed Mid-Turn".into(),
            },
        )
        .await;
        ok(
            &state,
            DaemonRequest::SetSessionPartyMode {
                session_id: sid,
                enabled: true,
            },
        )
        .await;
        ok(
            &state,
            DaemonRequest::SetSessionKnowledgeMode {
                session_id: sid,
                mode: KnowledgeMode::Own,
            },
        )
        .await;
        ok(
            &state,
            DaemonRequest::SetSessionModel {
                session_id: sid,
                agent: Some(AgentKind::Claude),
                model: Some("claude-sonnet-4-5".into()),
            },
        )
        .await;

        // Complete a Mock turn starting from the pre-mutation snapshot.
        state
            .run_gui_turn(stale_snapshot, "finish up".into(), Vec::new(), 0, 0)
            .await;

        let after = state.ledger().get_session(sid).unwrap().unwrap();
        assert!(matches!(after.state, AgentState::Done { .. }));
        assert_eq!(after.label, "Renamed Mid-Turn");
        assert!(after.party_mode);
        assert_eq!(after.knowledge_mode, KnowledgeMode::Own);
        assert_eq!(after.agent, AgentKind::Claude);
        assert_eq!(after.model.as_deref(), Some("claude-sonnet-4-5"));
        assert!(!state.resume_tokens.lock().contains_key(&sid));

        state.shutdown();
    }

    #[tokio::test]
    async fn startup_migrates_legacy_muse_and_towa_assistant_intro_messages() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("legacy-assistant.db");
        let now = Utc::now();

        let muse_id = new_id();
        let towa_id = new_id();
        {
            let ledger = Ledger::open(&db_path).unwrap();
            for (id, label, intro) in [
                (
                    muse_id,
                    "Muse · App Assistant",
                    "Hi, I'm **Muse** — your app-wide xQcode assistant.",
                ),
                (
                    towa_id,
                    SHEPHERD_ASSISTANT_LABEL,
                    "Hi, I'm **Towa** — your app-wide xQcode assistant.",
                ),
            ] {
                let session = SessionInfo {
                    id,
                    label: label.to_string(),
                    workspace_path: tmp.path().display().to_string(),
                    host: "local".into(),
                    mode: SessionMode::Gui,
                    agent: AgentKind::Mock,
                    model: None,
                    state: AgentState::Idle,
                    role: SessionRole::Assistant,
                    knowledge_mode: KnowledgeMode::OneForAll,
                    party_mode: false,
                    task_summary: None,
                    meeting_orchestrator_id: None,
                    parent_id: None,
                    children: Vec::new(),
                    die_with_parent: false,
                    worktree_branch: None,
                    quota_policy: QuotaPolicy::WaitAndRetry,
                    telemetry: UsageTelemetry::default(),
                    cwd: Some(tmp.path().display().to_string()),
                    resume_command: None,
                    plan: Vec::new(),
                    created_at: now,
                    updated_at: now,
                };
                ledger.upsert_session(&session).unwrap();
                ledger
                    .append_message(&ChatMessage {
                        id: new_id(),
                        session_id: id,
                        role: ChatRole::Assistant,
                        content: intro.to_string(),
                        tool_name: None,
                        attachments: Vec::new(),
                        metadata: Some(serde_json::json!({ "assistant_intro": true })),
                        created_at: now,
                    })
                    .unwrap();
            }
        }

        let config = DaemonConfig {
            socket_path: tmp.path().join("xqcd.sock"),
            db_path: db_path.clone(),
            workspace_path: tmp.path().to_path_buf(),
            ..DaemonConfig::default()
        };
        let state = DaemonState::start(config).await.unwrap();

        for id in [muse_id, towa_id] {
            let sess = state.ledger().get_session(id).unwrap().unwrap();
            assert_eq!(sess.label, SHEPHERD_ASSISTANT_LABEL);
            let msgs = state.ledger().list_messages(id).unwrap();
            assert_eq!(msgs.len(), 1);
            assert_eq!(
                msgs[0].content,
                "Hi, I'm **Shepherd** — your app-wide xQcode assistant."
            );
        }

        state.shutdown();
    }

    #[tokio::test]
    async fn provider_usage_limit_guard_blocks_turns_below_floor_and_allows_above_or_disabled() {
        let tmp = tempfile::tempdir().unwrap();
        let config = DaemonConfig {
            socket_path: tmp.path().join("xqcd.sock"),
            db_path: tmp.path().join("ledger.db"),
            workspace_path: tmp.path().to_path_buf(),
            ..DaemonConfig::default()
        };
        let state = DaemonState::start(config).await.unwrap();

        // Inject observed 5h remaining = 45.0% for Mock agent.
        state.observed_provider_usage.lock().insert(
            AgentKind::Mock,
            vec![ProviderUsageWindow {
                id: "mock-5h".to_string(),
                group: "Mock".to_string(),
                window: "5h".to_string(),
                remaining_pct: 45.0,
                reset_at: Some(Utc::now() + chrono::Duration::hours(2)),
            }],
        );

        // Configure 50% 5h floor for Mock.
        let mut limits = ProviderUsageLimitsConfig::default();
        limits.providers.insert(
            AgentKind::Mock,
            xqcode_proto::ProviderUsageLimit {
                enabled: true,
                min_remaining_5h_pct: Some(50),
                min_remaining_weekly_pct: None,
            },
        );
        let set_resp = state
            .handle_request(DaemonRequest::SetUsageLimits {
                config: limits.clone(),
            })
            .await;
        assert!(matches!(set_resp, DaemonResponse::Ok { .. }));

        // Create Mock session and attempt SendPrompt -> MUST stop cleanly in Blocked(Quota).
        let create_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("Usage Guard Test".to_string()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: created } = create_resp else {
            panic!("CreateSession failed: {create_resp:?}");
        };
        let sid: SessionId = serde_json::from_value(created["id"].clone()).unwrap();

        let send_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sid,
                prompt: "Should be stopped by usage guard".to_string(),
                attachments: Vec::new(),
            })
            .await;
        let DaemonResponse::Ok { data: blocked_data } = send_resp else {
            panic!("SendPrompt failed unexpectedly: {send_resp:?}");
        };
        assert_eq!(blocked_data["blocked"].as_bool(), Some(true));
        let sess = state.ledger().get_session(sid).unwrap().unwrap();
        assert!(matches!(
            sess.state,
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                ..
            }
        ));
        // User's first prompt MUST be persisted and visible even when stopped by Usage Limit Guard.
        let blocked_msgs = state.ledger().list_messages(sid).unwrap();
        assert!(
            blocked_msgs
                .iter()
                .any(|m| m.role == ChatRole::User && m.content == "Should be stopped by usage guard"),
            "expected blocked user prompt to be persisted in ledger, got: {blocked_msgs:?}"
        );
        // Simulate daemon restart clearing in-memory pending_retries: "Retry now" must still resume!
        state.pending_retries.lock().clear();
        let retry_resp = state
            .handle_request(DaemonRequest::ApproveAction {
                session_id: sid,
                approved: true,
                note: None,
            })
            .await;
        let DaemonResponse::Ok { data: retry_data } = retry_resp else {
            panic!("ApproveAction retry failed: {retry_resp:?}");
        };
        let retried_sess: SessionInfo = serde_json::from_value(retry_data).unwrap();
        assert!(
            matches!(retried_sess.state, AgentState::Working { .. }),
            "expected ApproveAction on usage-guard-blocked session to retry immediately, got: {:?}",
            retried_sess.state
        );
        // Wait for Mock adapter retry turn to finish Done with an assistant reply.
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        let mut saw_assistant = false;
        while tokio::time::Instant::now() < deadline {
            let msgs = state.ledger().list_messages(sid).unwrap();
            if msgs.iter().any(|m| m.role == ChatRole::Assistant) {
                saw_assistant = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(saw_assistant, "expected assistant reply after retrying usage-guard-blocked prompt");

        // Lower floor to 40% (45% >= 40%) -> turn now runs normally!
        limits
            .providers
            .get_mut(&AgentKind::Mock)
            .unwrap()
            .min_remaining_5h_pct = Some(40);
        let _ = state
            .handle_request(DaemonRequest::SetUsageLimits { config: limits })
            .await;
        let allow_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sid,
                prompt: "Allowed above floor".to_string(),
                attachments: Vec::new(),
            })
            .await;
        let DaemonResponse::Ok { data: allow_data } = allow_resp else {
            panic!("SendPrompt above floor failed: {allow_resp:?}");
        };
        assert!(allow_data.get("blocked").is_none());

        state.shutdown();
    }

    #[test]
    fn orchestrator_plan_json_assigns_concrete_tasks_and_switches_unavailable_agents() {
        let raw = r#"
Here is the plan:
```json
{
  "summary": "Split markdown rendering and IME input into disjoint files",
  "tasks": [
    {
      "slug": "markdown-ui",
      "title": "Markdown Renderer",
      "agent": "agy",
      "model": "gemini-4-neon-high",
      "task_summary": "Render assistant & user messages in GFM Markdown",
      "owned_paths": ["crates/xqcode-desktop/src/markdown.rs"],
      "instructions": "Wire CommonMark + GFM tables, lists, and code blocks into chat message views."
    },
    {
      "slug": "cjk-ime",
      "title": "CJK IME Composer",
      "agent": "codex",
      "model": null,
      "task_summary": "Implement EntityInputHandler for macOS CJK IME",
      "owned_paths": ["crates/xqcode-desktop/src/composer_input.rs"],
      "instructions": "Implement UTF-16 range conversion, marked text underline, and selection rects."
    }
  ]
}
```
"#;
        // Suppose codex is NOT in the healthy pool (only agy and claude are healthy).
        let healthy = vec![AgentKind::Agy, AgentKind::Claude];
        let (summary, plans) = parse_orchestrator_plan_json(
            raw,
            &healthy,
            "Fix markdown and CJK IME",
            4,
            &ModelPolicyConfig::default(),
        )
        .expect("must parse orchestrator JSON plan");

        assert_eq!(
            summary.as_deref(),
            Some("Split markdown rendering and IME input into disjoint files")
        );
        assert_eq!(plans.len(), 2);
        assert_eq!(plans[0].agent, AgentKind::Agy);
        assert_eq!(plans[0].model.as_deref(), Some("gemini-4-neon-high"));
        assert_eq!(
            plans[0].owned_paths,
            vec!["crates/xqcode-desktop/src/markdown.rs"]
        );
        assert!(plans[0].prompt.contains("Your Specific Assignment"));
        assert!(plans[0].prompt.contains("Wire CommonMark + GFM"));

        // Task 2 requested unavailable `codex` -> automatically switched to healthy `claude`!
        assert_eq!(plans[1].agent, AgentKind::Claude);
        assert_eq!(
            plans[1].owned_paths,
            vec!["crates/xqcode-desktop/src/composer_input.rs"]
        );
        assert!(
            plans[1]
                .prompt
                .contains("Implement UTF-16 range conversion")
        );

        // Fallback mission clause splitter splits multi-part missions cleanly.
        let clauses = split_mission_subtasks(
            "Render markdown in chat mode. Also support CJK input method; fix context menu overflow.",
            4,
        );
        assert_eq!(clauses.len(), 3);
        assert!(clauses[0].contains("markdown"));
        assert!(clauses[1].contains("CJK"));
        assert!(clauses[2].contains("context menu"));

        // Unavailable model / provider error classifier catches real CLI failures.
        assert!(is_model_or_provider_unavailable_error(
            "Error: API key missing (401 Unauthorized)"
        ));
        assert!(is_specific_model_error("invalid model: gpt-999 not found"));
        assert!(is_model_or_provider_unavailable_error(
            "codex exited with status exit status: 1"
        ));

        // Failover label rewriting keeps sidebar worker label synced with the active provider.
        assert_eq!(
            rewrite_agent_suffix_in_label(
                "Summarize Security Scan Checks · codex",
                AgentKind::Codex,
                AgentKind::Agy
            ),
            "Summarize Security Scan Checks · agy"
        );
        assert_eq!(
            rewrite_agent_suffix_in_label("worker-1 (pi)", AgentKind::Pi, AgentKind::Claude),
            "worker-1 (claude)"
        );
    }

    #[tokio::test]
    async fn disabled_models_policy_enforced_across_sessions_handoffs_and_swarms() {
        let dir = tempfile::tempdir().unwrap();
        let state = test_state(dir.path()).await;

        // Disable agy:gemini-4-neon (partial disable on agy) AND disable ALL models on codex.
        let mut policy = ModelPolicyConfig {
            disabled_models: vec![
                "agy:gemini-4-neon".into(),
                "codex:gpt-6.3".into(),
                "codex:gpt-5.4".into(),
                "codex:gpt-5.3-codex".into(),
                "codex:o3".into(),
            ],
            recent_models: vec!["agy:gemini-4-helium".into()],
            catalog: std::collections::BTreeMap::new(),
        };

        let set_resp = state
            .handle_request(DaemonRequest::SetModelPolicy {
                config: policy.clone(),
            })
            .await;
        assert!(matches!(set_resp, DaemonResponse::Ok { .. }));

        // 1) CreateSession MUST reject disabled model (even with effort suffix `-high`!).
        let bad_model_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("blocked-agy".into()),
                workspace_path: dir.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Agy,
                model: Some("gemini-4-neon-high".into()),
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                cols: None,
                rows: None,
            })
            .await;
        assert!(
            matches!(bad_model_resp, DaemonResponse::Error { .. }),
            "disabled model with effort suffix must be rejected: {bad_model_resp:?}"
        );

        // 2) CreateSession MUST reject completely-disabled provider (codex) even with model: None!
        let bad_prov_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("blocked-codex".into()),
                workspace_path: dir.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Codex,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                cols: None,
                rows: None,
            })
            .await;
        assert!(
            matches!(bad_prov_resp, DaemonResponse::Error { .. }),
            "completely disabled provider must be rejected: {bad_prov_resp:?}"
        );

        // 3) CreateSession with model: None on partially-disabled Agy MUST pick an explicit
        //    enabled model (preferring recent enabled `gemini-4-helium`), NEVER None or disabled!
        let ok_agy_resp = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("ok-agy".into()),
                workspace_path: dir.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Agy,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: created } = ok_agy_resp else {
            panic!("CreateSession on enabled agy failed: {ok_agy_resp:?}");
        };
        let created_sess: SessionInfo = serde_json::from_value(created).unwrap();
        assert_eq!(created_sess.model.as_deref(), Some("gemini-4-helium"));

        // 4) SetSessionModel & HandoffSession MUST reject disabled models/providers.
        let bad_switch = state
            .handle_request(DaemonRequest::SetSessionModel {
                session_id: created_sess.id,
                agent: Some(AgentKind::Agy),
                model: Some("gemini-4-neon::max".into()),
            })
            .await;
        assert!(matches!(bad_switch, DaemonResponse::Error { .. }));

        let bad_handoff = state
            .handle_request(DaemonRequest::HandoffSession {
                session_id: created_sess.id,
                target_agent: AgentKind::Codex,
                target_model: None,
                reason: Some("test".into()),
            })
            .await;
        assert!(matches!(bad_handoff, DaemonResponse::Error { .. }));

        // 5) StartSwarm MUST reject completely-disabled provider (codex).
        let bad_swarm = state
            .handle_request(DaemonRequest::StartSwarm {
                mission: "Test disabled swarm".into(),
                workspace_path: dir.path().display().to_string(),
                pattern: SwarmPattern::ParallelFanOut,
                agents: vec![AgentKind::Codex],
            })
            .await;
        assert!(matches!(bad_swarm, DaemonResponse::Error { .. }));

        // 6) Orchestrator planning prompt & JSON parser MUST forbid disabled models and
        //    substitute an enabled model if the LLM tries to assign a disabled one!
        policy = policy.sanitized();
        let prompt = build_orchestrator_planning_prompt(
            "Build feature X",
            "/tmp/xqc",
            "src/",
            &[AgentKind::Agy, AgentKind::Claude],
            2,
            &SwarmPattern::ParallelFanOut,
            &policy,
        );
        assert!(prompt.contains("STRICTLY FORBIDDEN"));
        assert!(prompt.contains("agy:gemini-4-neon"));
        assert!(prompt.contains("gemini-4-helium"));

        let llm_json = r#"```json
{
  "summary": "Plan with a forbidden model",
  "tasks": [
    {
      "slug": "task-a",
      "title": "Task A",
      "agent": "agy",
      "model": "gemini-4-neon-high",
      "task_summary": "Do task A",
      "owned_paths": ["src/a.rs"],
      "instructions": "Edit src/a.rs"
    }
  ]
}
```"#;
        let (_, plans) = parse_orchestrator_plan_json(
            llm_json,
            &[AgentKind::Agy, AgentKind::Claude],
            "Build feature X",
            2,
            &policy,
        )
        .expect("plan must parse");
        assert_eq!(plans[0].agent, AgentKind::Agy);
        assert_eq!(
            plans[0].model.as_deref(),
            Some("gemini-4-helium"),
            "disabled model in orchestrator JSON MUST be replaced by enabled model"
        );

        // 7) Health check reports disabled model & completely disabled provider as unhealthy.
        assert!(
            !state
                .is_agent_healthy_for_dispatch(AgentKind::Agy, Some("gemini-4-neon-high"))
                .await
        );
        assert!(
            !state
                .is_agent_healthy_for_dispatch(AgentKind::Codex, None)
                .await
        );

        state.shutdown();
    }

    const TEST_PNG_BYTES: &[u8] = &[
        0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, b'I', b'H', b'D',
        b'R', 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x02, 0x00, 0x00, 0x00, 0x90,
        0x77, 0x53, 0xDE,
    ];

    async fn test_state_with_db(dir: &Path, db_path: PathBuf) -> Arc<DaemonState> {
        let config = DaemonConfig {
            socket_path: dir.join("xqcd.sock"),
            db_path,
            workspace_path: dir.to_path_buf(),
            ..DaemonConfig::default()
        };
        DaemonState::new(config).await.expect("start DaemonState")
    }

    async fn wait_for_session_done(state: &Arc<DaemonState>, sid: SessionId) {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
        while tokio::time::Instant::now() < deadline {
            if let Ok(Some(s)) = state.ledger().get_session(sid)
                && matches!(s.state, AgentState::Done { .. })
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        panic!("timed out waiting for session {sid} to reach Done");
    }

    #[tokio::test]
    async fn send_prompt_local_path_text_and_attachment_only_and_kill_cleanup() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("ledger.db");
        let state = test_state_with_db(tmp.path(), db_path).await;

        let src_png = tmp.path().join("screenshot.png");
        std::fs::write(&src_png, TEST_PNG_BYTES).unwrap();

        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("att-chat".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("CreateSession failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        // 1) LocalPath PNG + text prompt
        let resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sess.id,
                prompt: "Inspect this screenshot".into(),
                attachments: vec![AttachmentInput::LocalPath {
                    path: src_png.display().to_string(),
                    name: Some("ui-shot.png".into()),
                    mime_type: None,
                }],
            })
            .await;
        assert!(matches!(resp, DaemonResponse::Ok { .. }), "got {resp:?}");
        wait_for_session_done(&state, sess.id).await;

        let msgs = state.ledger().list_messages(sess.id).unwrap();
        let user_msg = msgs
            .iter()
            .find(|m| m.role == ChatRole::User)
            .expect("user message");
        assert_eq!(user_msg.content, "Inspect this screenshot");
        assert_eq!(user_msg.attachments.len(), 1);
        let att1 = &user_msg.attachments[0];
        assert_eq!(att1.name, "ui-shot.png");
        assert_eq!(att1.mime_type, "image/png");
        assert_eq!(att1.size_bytes, TEST_PNG_BYTES.len() as u64);
        assert!(att1.is_raster_image());
        let stored_path1 = PathBuf::from(att1.local_path.as_deref().unwrap());
        assert!(stored_path1.starts_with(state.attachments_dir()));
        assert_eq!(std::fs::read(&stored_path1).unwrap(), TEST_PNG_BYTES);

        {
            let reqs = state.last_adapter_requests.lock();
            let req = reqs.iter().find(|r| r.session_id == sess.id).unwrap();
            assert_eq!(req.attachments.len(), 1);
            assert_eq!(req.attachments[0].id, att1.id);
            assert!(req.prompt.contains(ATTACHMENTS_PROMPT_MARKER));
            assert!(req.prompt.contains("ui-shot.png"));
        }

        // 2) Attachment-only (empty prompt)
        state.last_adapter_requests.lock().clear();
        let resp2 = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sess.id,
                prompt: String::new(),
                attachments: vec![AttachmentInput::LocalPath {
                    path: src_png.display().to_string(),
                    name: None,
                    mime_type: None,
                }],
            })
            .await;
        assert!(matches!(resp2, DaemonResponse::Ok { .. }), "got {resp2:?}");
        wait_for_session_done(&state, sess.id).await;

        let msgs2 = state.ledger().list_messages(sess.id).unwrap();
        let user_msgs: Vec<_> = msgs2.iter().filter(|m| m.role == ChatRole::User).collect();
        assert_eq!(user_msgs.len(), 2);
        assert_eq!(user_msgs[1].content, "");
        assert_eq!(user_msgs[1].attachments.len(), 1);
        assert_eq!(user_msgs[1].attachments[0].name, "screenshot.png");
        {
            let reqs = state.last_adapter_requests.lock();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].attachments.len(), 1);
            assert!(reqs[0].prompt.contains(ATTACHMENTS_PROMPT_MARKER));
            assert!(reqs[0].prompt.contains("screenshot.png"));
            assert!(
                !reqs[0].prompt.contains("\n\n\n"),
                "attachment-only prompt must not leave blank separator gaps: {:?}",
                reqs[0].prompt
            );
        }

        // 3) Killing the session removes its attachment directory
        let session_att_dir = state.attachments_dir().join(sess.id.to_string());
        assert!(session_att_dir.exists());
        let kill_resp = state
            .handle_request(DaemonRequest::KillSession {
                session_id: sess.id,
            })
            .await;
        assert!(matches!(kill_resp, DaemonResponse::Ok { .. }));
        assert!(!session_att_dir.exists());

        state.shutdown();
    }

    #[tokio::test]
    async fn send_prompt_inline_base64_and_remote_rejects_local_path_and_terminal_rejects_attachments()
     {
        let tmp = TempDir::new().unwrap();
        let state = test_state_with_db(tmp.path(), tmp.path().join("ledger.db")).await;

        let src_png = tmp.path().join("secret.png");
        std::fs::write(&src_png, TEST_PNG_BYTES).unwrap();

        let gui_created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("inline-chat".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data: gui_data } = gui_created else {
            panic!("CreateSession failed: {gui_created:?}");
        };
        let gui_sess: SessionInfo = serde_json::from_value(gui_data).unwrap();

        // Remote origin rejects LocalPath with 403 without reading disk or copying anything.
        let remote_err = state
            .handle_request_with_origin(
                DaemonRequest::SendPrompt {
                    session_id: gui_sess.id,
                    prompt: "steal file".into(),
                    attachments: vec![AttachmentInput::LocalPath {
                        path: src_png.display().to_string(),
                        name: None,
                        mime_type: None,
                    }],
                },
                true,
            )
            .await;
        match remote_err {
            DaemonResponse::Error { code, message } => {
                assert_eq!(code, 403);
                assert!(message.contains("Local filesystem attachment paths"));
            }
            other => panic!("expected 403 error, got {other:?}"),
        }
        assert!(
            !state
                .attachments_dir()
                .join(gui_sess.id.to_string())
                .exists()
        );

        // InlineBase64 works end-to-end even with remote origin.
        let inline_resp = state
            .handle_request_with_origin(
                DaemonRequest::SendPrompt {
                    session_id: gui_sess.id,
                    prompt: "Analyze inline image".into(),
                    attachments: vec![AttachmentInput::InlineBase64 {
                        name: "paste.png".into(),
                        data_b64: STANDARD.encode(TEST_PNG_BYTES),
                        mime_type: Some("image/png".into()),
                    }],
                },
                true,
            )
            .await;
        assert!(
            matches!(inline_resp, DaemonResponse::Ok { .. }),
            "got {inline_resp:?}"
        );
        wait_for_session_done(&state, gui_sess.id).await;

        let msgs = state.ledger().list_messages(gui_sess.id).unwrap();
        let user_msg = msgs.iter().find(|m| m.role == ChatRole::User).unwrap();
        assert_eq!(user_msg.attachments.len(), 1);
        assert_eq!(user_msg.attachments[0].name, "paste.png");
        assert_eq!(user_msg.attachments[0].mime_type, "image/png");
        assert_eq!(
            state.last_adapter_requests.lock()[0].attachments[0].id,
            user_msg.attachments[0].id
        );

        // Terminal session rejects non-empty attachments with explicit error.
        let term_created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("term".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Terminal,
                agent: AgentKind::Shell,
                model: None,
                command: Some(vec!["/bin/cat".into()]),
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: Some(80),
                rows: Some(24),
            })
            .await;
        let DaemonResponse::Ok { data: term_data } = term_created else {
            panic!("CreateSession terminal failed: {term_created:?}");
        };
        let term_sess: SessionInfo = serde_json::from_value(term_data).unwrap();
        let term_err = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: term_sess.id,
                prompt: "echo hi".into(),
                attachments: vec![AttachmentInput::InlineBase64 {
                    name: "paste.png".into(),
                    data_b64: STANDARD.encode(TEST_PNG_BYTES),
                    mime_type: None,
                }],
            })
            .await;
        match term_err {
            DaemonResponse::Error { code, message } => {
                assert_eq!(code, 400);
                assert!(message.contains("only supported in Chat mode"));
            }
            other => panic!("expected terminal attachment rejection, got {other:?}"),
        }

        state.shutdown();
    }

    #[tokio::test]
    async fn send_prompt_rolls_back_first_attachment_when_second_fails() {
        let tmp = TempDir::new().unwrap();
        let state = test_state_with_db(tmp.path(), tmp.path().join("ledger.db")).await;

        let valid_png = tmp.path().join("valid.png");
        std::fs::write(&valid_png, TEST_PNG_BYTES).unwrap();
        let missing = tmp.path().join("does-not-exist.png");

        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("rollback-chat".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("CreateSession failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        let resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sess.id,
                prompt: "should rollback".into(),
                attachments: vec![
                    AttachmentInput::LocalPath {
                        path: valid_png.display().to_string(),
                        name: None,
                        mime_type: None,
                    },
                    AttachmentInput::LocalPath {
                        path: missing.display().to_string(),
                        name: None,
                        mime_type: None,
                    },
                ],
            })
            .await;
        assert!(matches!(resp, DaemonResponse::Error { code: 400, .. }));

        let session_att_dir = state.attachments_dir().join(sess.id.to_string());
        if session_att_dir.exists() {
            let remaining: Vec<_> = std::fs::read_dir(&session_att_dir)
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(
                remaining.is_empty(),
                "expected rollback to remove first copied file, found {remaining:?}"
            );
        }
        assert!(state.ledger().list_messages(sess.id).unwrap().is_empty());

        state.shutdown();
    }

    #[tokio::test]
    async fn quota_retry_preserves_attachments_in_memory_and_after_restart_fallback() {
        let tmp = TempDir::new().unwrap();
        let db_path = tmp.path().join("ledger.db");
        let state = test_state_with_db(tmp.path(), db_path.clone()).await;

        let created = state
            .handle_request(DaemonRequest::CreateSession {
                label: Some("retry-att".into()),
                workspace_path: tmp.path().display().to_string(),
                mode: SessionMode::Gui,
                agent: AgentKind::Mock,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::WaitAndRetry,
                cols: None,
                rows: None,
            })
            .await;
        let DaemonResponse::Ok { data } = created else {
            panic!("CreateSession failed: {created:?}");
        };
        let sess: SessionInfo = serde_json::from_value(data).unwrap();

        let send_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: sess.id,
                prompt: "[SIMULATE_429:0.2] retry with attachment".into(),
                attachments: vec![AttachmentInput::InlineBase64 {
                    name: "diagram.png".into(),
                    data_b64: STANDARD.encode(TEST_PNG_BYTES),
                    mime_type: None,
                }],
            })
            .await;
        assert!(matches!(send_resp, DaemonResponse::Ok { .. }));

        // Wait for quota retry attempt 2 to complete Done.
        wait_for_session_done(&state, sess.id).await;
        let att_id = state.ledger().list_messages(sess.id).unwrap()[0].attachments[0].id;
        {
            let reqs = state.last_adapter_requests.lock();
            assert_eq!(reqs.len(), 2, "expected initial attempt + retry attempt");
            assert_eq!(reqs[0].attachments.len(), 1);
            assert_eq!(reqs[1].attachments.len(), 1);
            assert_eq!(reqs[1].attachments[0].id, att_id);
            assert!(reqs[1].prompt.contains(ATTACHMENTS_PROMPT_MARKER));
        }

        // Simulate daemon restart fallback: clear in-memory caches and schedule a due retry in ledger.
        state.pending_retries.lock().clear();
        state.last_prompts.lock().clear();
        state.last_attachments.lock().clear();
        state.last_adapter_requests.lock().clear();
        state
            .ledger()
            .schedule_retry(
                sess.id,
                1,
                Utc::now() - chrono::Duration::seconds(1),
                "simulated restart retry",
            )
            .unwrap();
        state.process_due_quota_retries().await;
        wait_for_session_done(&state, sess.id).await;
        {
            let reqs = state.last_adapter_requests.lock();
            assert_eq!(reqs.len(), 1);
            assert_eq!(reqs[0].attachments.len(), 1);
            assert_eq!(reqs[0].attachments[0].id, att_id);
            assert!(reqs[0].prompt.contains(ATTACHMENTS_PROMPT_MARKER));
        }

        state.shutdown();

        // Startup orphan pruning removes unrelated session directories while keeping live ones.
        let orphan_id = new_id();
        let orphan_dir = tmp
            .path()
            .join(xqcode_core::ATTACHMENTS_SUBDIR)
            .join(orphan_id.to_string());
        std::fs::create_dir_all(&orphan_dir).unwrap();
        std::fs::write(orphan_dir.join("orphan.txt"), b"stale").unwrap();
        let live_dir = tmp
            .path()
            .join(xqcode_core::ATTACHMENTS_SUBDIR)
            .join(sess.id.to_string());
        assert!(live_dir.exists());

        let restarted = test_state_with_db(tmp.path(), db_path).await;
        assert!(!orphan_dir.exists(), "orphan dir should be pruned on start");
        assert!(live_dir.exists(), "live session dir must be preserved");
        restarted.shutdown();
    }

    #[tokio::test]
    async fn orchestrator_emergency_meeting_persists_attachments() {
        let tmp = TempDir::new().unwrap();
        let state = test_state_with_db(tmp.path(), tmp.path().join("ledger.db")).await;

        let swarm_resp = state
            .handle_request(DaemonRequest::StartOrchestratedSwarm {
                mission: "Check attachments in meeting trigger".into(),
                workspace_path: tmp.path().display().to_string(),
                root_agent: AgentKind::Mock,
                root_model: None,
                worker_agents: vec![AgentKind::Mock],
                pattern: SwarmPattern::ParallelFanOut,
            })
            .await;
        let DaemonResponse::Ok { data: swarm_data } = swarm_resp else {
            panic!("StartOrchestratedSwarm failed: {swarm_resp:?}");
        };
        let orchestrator: SessionInfo =
            serde_json::from_value(swarm_data["orchestrator"].clone()).unwrap();

        let resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: orchestrator.id,
                prompt: "Call an emergency meeting about this crash".into(),
                attachments: vec![AttachmentInput::InlineBase64 {
                    name: "crash.png".into(),
                    data_b64: STANDARD.encode(TEST_PNG_BYTES),
                    mime_type: None,
                }],
            })
            .await;
        let DaemonResponse::Ok { data } = resp else {
            panic!("expected Ok, got {resp:?}");
        };
        assert_eq!(data["meeting_created"].as_bool(), Some(true));

        let msgs = state.ledger().list_messages(orchestrator.id).unwrap();
        let user_msg = msgs
            .iter()
            .find(|m| m.role == ChatRole::User && m.content.contains("emergency meeting"))
            .unwrap();
        assert_eq!(user_msg.attachments.len(), 1);
        assert_eq!(user_msg.attachments[0].name, "crash.png");

        state.shutdown();
    }

    #[tokio::test]
    async fn respond_interaction_resumes_paused_turn_updates_plan_and_records_durations() {
        let tmp = tempfile::tempdir().unwrap();
        let state = DaemonState::start(crate::DaemonConfig {
            socket_path: tmp.path().join("xqcd.sock"),
            db_path: PathBuf::from(":memory:"),
            workspace_path: tmp.path().to_path_buf(),
            ..crate::DaemonConfig::default()
        })
        .await
        .unwrap();
        let mut rx = state.subscribe();

        let session = create_mock_session(&state, tmp.path(), "Interactive Options").await;
        let send_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: session.id,
                prompt: "Run [SIMULATE_OPTIONS] test".into(),
                attachments: vec![],
            })
            .await;
        assert!(
            matches!(send_resp, DaemonResponse::Ok { .. }),
            "{send_resp:?}"
        );

        let interaction = tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                match rx.recv().await.unwrap() {
                    DaemonEvent::InteractionRequested { interaction }
                        if interaction.session_id == session.id =>
                    {
                        break interaction;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("expected InteractionRequested event");

        assert_eq!(interaction.options.len(), 3);
        assert!(interaction.allow_free_text);

        let reply_resp = state
            .handle_request(DaemonRequest::RespondInteraction {
                session_id: session.id,
                request_id: interaction.request_id.clone(),
                option_id: Some("allow_once".into()),
                approved: Some(true),
                text: None,
            })
            .await;
        assert!(
            matches!(reply_resp, DaemonResponse::Ok { .. }),
            "{reply_resp:?}"
        );

        let mut saw_resolved = false;
        let mut saw_plan = false;
        let mut saw_done = false;
        tokio::time::timeout(Duration::from_secs(3), async {
            while !(saw_resolved && saw_plan && saw_done) {
                match rx.recv().await.unwrap() {
                    DaemonEvent::InteractionResolved {
                        session_id,
                        request_id,
                    } if session_id == session.id && request_id == interaction.request_id => {
                        saw_resolved = true;
                    }
                    DaemonEvent::PlanUpdated { session_id, steps }
                        if session_id == session.id && steps.len() == 2 =>
                    {
                        saw_plan = true;
                    }
                    DaemonEvent::SessionUpdated { session: updated }
                        if updated.id == session.id
                            && matches!(updated.state, AgentState::Done { .. }) =>
                    {
                        saw_done = true;
                    }
                    _ => {}
                }
            }
        })
        .await
        .expect("expected resolved + plan + done events");

        let persisted = state.ledger().get_session(session.id).unwrap().unwrap();
        assert_eq!(persisted.plan.len(), 2);
        assert!(persisted.plan[1].title.contains("allow_once"));

        let msgs = state.ledger().list_messages(session.id).unwrap();
        assert!(msgs.iter().any(|m| {
            m.role == ChatRole::Assistant
                && m.content.contains("allow_once")
                && m.metadata
                    .as_ref()
                    .and_then(|v| v.get("turn_duration_ms"))
                    .and_then(|v| v.as_u64())
                    .is_some()
        }));

        state.shutdown();
    }
}
