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
use xqcode_adapters::discovery::find_binary_in_path;
use xqcode_adapters::{AdapterRegistry, AdapterRunRequest, AgentEvent, build_handoff_packet};
use xqcode_core::{
    ArtifactServer, CustomizationHub, GovernorConfig, GovernorDecision, Ledger, QuotaConfig,
    RetryDecision, SwarmGovernor, WorktreeHandle, WorktreeManager, evaluate_failure, get_git_diff,
    inspect_git_status, is_usage_limit_error, normalize_prompt, parse_retry_after_seconds,
};
use xqcode_plugins::{OverlayPipeline, discover_antigravity_hooks, discover_plugins};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactRef, BlockedKind, ChatMessage, ChatRole, DaemonEvent,
    DaemonRequest, DaemonResponse, DaemonStatusInfo, OverlayContext, OverlayHookPoint,
    OverlayVerdict, RemoteHostConfig, SessionId, SessionInfo, SessionMode, SessionRole,
    SwarmPattern, SwarmRun, UsageTelemetry, WorkerSpec, WorkerState, new_id,
};

use crate::pty_mux::PtyManager;
use crate::remote;

/// Maximum decoded byte length accepted per `DaemonRequest::PtyInput` RPC (64 KiB).
pub const MAX_PTY_INPUT_BYTES: usize = 64 * 1024;
/// Maximum number of workers allowed in a single `DaemonRequest::StartSwarm` call.
pub const MAX_SWARM_WORKERS: usize = 32;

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
    attempt: u32,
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

pub struct DaemonState {
    config: DaemonConfig,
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
    resume_tokens: Arc<Mutex<HashMap<SessionId, String>>>,
    active_turns: Arc<Mutex<HashMap<SessionId, (uuid::Uuid, AbortHandle)>>>,
    closed_sessions: Arc<Mutex<HashSet<SessionId>>>,
    shutdown_flag: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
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

        // Reset any sessions left in `AgentState::Working` from a previous daemon crash/restart
        // so stale spinners never persist forever.
        if let Ok(sessions) = ledger.list_sessions() {
            let now = Utc::now();
            for mut session in sessions {
                if matches!(session.state, AgentState::Working { .. }) {
                    session.state = AgentState::Idle;
                    session.updated_at = now;
                    if let Err(err) = ledger.upsert_session(&session) {
                        tracing::warn!(
                            session_id = %session.id,
                            "failed resetting stale Working session on startup: {err}"
                        );
                    }
                }
            }
        }

        let adapters = Arc::new(AdapterRegistry::new());
        let overlays = Arc::new(load_overlay_pipeline(
            &config.workspace_path,
            config.trust_workspace_plugins,
        ));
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
        let governor = SwarmGovernor::new(config.governor_config.clone());
        let quota_config = config.quota_config.clone();

        let state = Arc::new(Self {
            config,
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
            resume_tokens: Arc::new(Mutex::new(HashMap::new())),
            active_turns: Arc::new(Mutex::new(HashMap::new())),
            closed_sessions,
            shutdown_flag: Arc::new(AtomicBool::new(false)),
            shutdown_notify: Arc::new(Notify::new()),
        });

        spawn_quota_retry_loop(&state);

        Ok(state)
    }

    pub async fn new(config: DaemonConfig) -> anyhow::Result<Arc<Self>> {
        Self::start(config).await
    }

    pub fn config(&self) -> &DaemonConfig {
        &self.config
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
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
        self.stop_runtime_resources();
    }

    pub async fn handle_request(self: &Arc<Self>, request: DaemonRequest) -> DaemonResponse {
        match self.dispatch_request(request).await {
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
                let providers = self.adapters.discover_providers();
                let remotes = self.merged_remotes().await?;
                let info = DaemonStatusInfo {
                    version: env!("CARGO_PKG_VERSION").to_string(),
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
                let providers = self.adapters.discover_providers();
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
                let sessions = self.ledger.list_sessions()?;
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

            DaemonRequest::SendPrompt { session_id, prompt } => {
                self.send_prompt(session_id, prompt).await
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
                let skills = CustomizationHub::new().discover_skills(&ws);
                Ok(serde_json::to_value(skills)?)
            }

            DaemonRequest::SyncHub { workspace_path } => {
                let ws = self.resolve_workspace(&workspace_path);
                let report = CustomizationHub::new().sync_workspace_hub(&ws)?;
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
                let snapshot = inspect_git_status(&dir).await;
                Ok(serde_json::to_value(snapshot)?)
            }

            DaemonRequest::GetGitDiff {
                session_id,
                workspace_path,
                file_path,
                staged,
            } => {
                let dir = self.resolve_git_target_dir(session_id, workspace_path.as_deref())?;
                let diff = get_git_diff(&dir, file_path.as_deref(), staged).await;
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
                // Abort all active turns and kill all PTYs synchronously before responding.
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

                if clear_sessions {
                    self.ledger.clear_all_sessions()?;
                    self.closed_sessions.lock().clear();
                    self.resume_tokens.lock().clear();
                    self.pending_retries.lock().clear();
                    self.retry_attempts.lock().clear();
                    self.last_prompts.lock().clear();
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
        }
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

        let id = new_id();
        let now = Utc::now();
        let resolved_label = label
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| format!("{}-{}", agent.as_str(), &id.simple().to_string()[..6]));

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
            if let Err(err) = self.pty.spawn(
                id,
                &workspace_path,
                &resolved_cmd,
                cols.unwrap_or(80),
                rows.unwrap_or(24),
            ) {
                let _ = self.ledger.delete_session(id);
                return Err(RpcError::internal(err.to_string()));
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
    ) -> Result<serde_json::Value, RpcError> {
        let mut session = self
            .ledger
            .get_session(session_id)?
            .ok_or_else(|| RpcError::not_found(format!("session {session_id} not found")))?;

        if session.mode == SessionMode::Terminal {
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

        let norm = normalize_prompt(&prompt);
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
            self.append_and_emit_message(
                session_id,
                ChatRole::User,
                effective_prompt.clone(),
                None,
                Some(serde_json::json!({
                    "original_prompt": norm.original,
                    "directives": norm.directives,
                    "target_model": norm.target_model,
                })),
            )?;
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
            }));
        }

        if self.adapters.get(session.agent).is_none() {
            return Err(RpcError::invalid(format!(
                "no GUI adapter available for agent `{}`",
                session.agent.as_str()
            )));
        }

        // Always persist the user's clean prompt in ChatRole::User.
        self.append_and_emit_message(
            session_id,
            ChatRole::User,
            effective_prompt.clone(),
            None,
            Some(serde_json::json!({
                "original_prompt": norm.original,
                "directives": norm.directives,
                "target_model": norm.target_model,
            })),
        )?;

        let mut dispatched_worker_ids: Vec<SessionId> = Vec::new();
        let adapter_prompt = match session.role {
            SessionRole::Orchestrator => {
                let children = self.list_child_sessions(session_id)?;
                let roster =
                    self.build_swarm_roster_block(&session, &children, "[SWARM STATUS ROSTER]", None);
                format!("{roster}\n\n[USER DIRECTIVE]\n{effective_prompt}")
            }
            SessionRole::Meeting => {
                if let Some(root_id) = session.meeting_orchestrator_id {
                    let root = self.ledger.get_session(root_id)?;
                    let children = self.list_child_sessions(root_id)?;
                    let targeted = match_redirected_workers(&effective_prompt, &children);
                    let mut dispatched_labels = Vec::new();
                    for worker in targeted {
                        if let Some((wid, wlabel)) =
                            self.dispatch_worker_redirect(worker, &session.label, &effective_prompt)?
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
                    format!("{context}\n\n[MEETING PARTICIPANT MESSAGE]\n{effective_prompt}")
                } else {
                    effective_prompt.clone()
                }
            }
            SessionRole::Standard | SessionRole::Worker => effective_prompt.clone(),
        };

        let _ = self.ledger.clear_retry(session_id);
        self.pending_retries.lock().remove(&session_id);
        self.retry_attempts.lock().remove(&session_id);
        self.last_prompts
            .lock()
            .insert(session_id, adapter_prompt.clone());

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

        self.spawn_gui_turn(session, adapter_prompt, 0, 0, true);

        Ok(serde_json::json!({
            "session_id": session_id,
            "accepted": true,
            "normalized_prompt": effective_prompt,
            "directives": norm.directives,
            "dispatched_worker_ids": dispatched_worker_ids,
        }))
    }

    fn spawn_gui_turn(
        self: &Arc<Self>,
        session: SessionInfo,
        prompt: String,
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
                .run_gui_turn(session, prompt, failover_depth, force_continue_depth)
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
        failover_depth: u32,
        force_continue_depth: u32,
    ) {
        let session_id = session.id;
        let Some(adapter) = self.adapters.get(session.agent) else {
            let msg = format!(
                "no adapter registered for agent `{}`",
                session.agent.as_str()
            );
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

        let resume_token = self.resume_tokens.lock().get(&session_id).cloned();
        let req = AdapterRunRequest {
            session_id,
            workspace_path: session.workspace_path.clone(),
            prompt: prompt.clone(),
            model: session.model.clone(),
            resume_token,
            extra_env: Vec::new(),
        };

        let (tx, mut rx) = mpsc::unbounded_channel::<AgentEvent>();
        let adapter_handle = tokio::spawn(async move { adapter.run_turn(req, tx).await });
        let mut adapter_guard = AbortOnDrop::new(adapter_handle.abort_handle());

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
                } => {
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    let _ = self.append_and_emit_message(
                        session_id,
                        ChatRole::ToolResult,
                        output,
                        Some(name),
                        Some(serde_json::json!({ "is_error": is_error })),
                    );
                }
                AgentEvent::SessionToken(tok) => {
                    self.resume_tokens.lock().insert(session_id, tok);
                }
                AgentEvent::Usage(usage) => {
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
                            &err_msg,
                            None,
                            failover_depth,
                        )
                        .await;
                    } else {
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
                    self.flush_thought_buf(session_id, &mut thought_buf);
                    self.flush_text_buf(session_id, &mut text_buf, &mut saw_any_assistant_text);
                    if !saw_any_assistant_text
                        && let Some(ref sum) = summary
                        && !sum.trim().is_empty()
                    {
                        let _ = self.append_and_emit_message(
                            session_id,
                            ChatRole::Assistant,
                            sum.clone(),
                            None,
                            None,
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
                            self.spawn_gui_turn(
                                session,
                                next_prompt,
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

        adapter_guard.disarm();
        let adapter_res = adapter_handle.await;
        if !saw_terminal {
            match adapter_res {
                Ok(Ok(())) => {
                    if matches!(session.state, AgentState::Working { .. }) {
                        let _ = self.ledger.clear_retry(session_id);
                        self.pending_retries.lock().remove(&session_id);
                        self.retry_attempts.lock().remove(&session_id);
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
                            &err_msg,
                            None,
                            failover_depth,
                        )
                        .await;
                    } else {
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
                        attempt,
                    },
                );
                if let Err(err) = self
                    .ledger
                    .schedule_retry(session_id, attempt, resume_at, &reason)
                {
                    tracing::warn!(%session_id, "failed scheduling quota retry in ledger: {err}");
                }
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
                session.agent = target;
                session.model = None;
                session.state = AgentState::Working {
                    progress: None,
                    message: Some(format!("Failed over to {}", target.as_str())),
                };
                session.telemetry.rate_limit_resets_at = None;
                session.updated_at = Utc::now();
                let _ = self.ledger.upsert_session(session);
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
                self.spawn_gui_turn(session.clone(), next_prompt, failover_depth + 1, 0, false);
            }

            RetryDecision::Deferred { resume_at, reason } => {
                self.pending_retries.lock().insert(
                    session_id,
                    PendingRetryState {
                        prompt: prompt.to_string(),
                        attempt: prev_attempts,
                    },
                );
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
                let _ = self.ledger.clear_retry(session_id);
                self.pending_retries.lock().remove(&session_id);
                self.retry_attempts.lock().remove(&session_id);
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
            }
        }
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

            let prompt = pending
                .as_ref()
                .map(|p| p.prompt.clone())
                .or_else(|| self.last_prompts.lock().get(&rec.session_id).cloned())
                .or_else(|| {
                    self.ledger
                        .list_messages(rec.session_id)
                        .ok()
                        .and_then(|msgs| {
                            msgs.into_iter()
                                .rev()
                                .find(|m| m.role == ChatRole::User)
                                .map(|m| m.content)
                        })
                });

            let Some(prompt) = prompt else {
                continue;
            };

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
                self.spawn_gui_turn(session, prompt, 0, 0, true);
            }
        }
    }

    async fn approve_action(
        self: &Arc<Self>,
        session_id: SessionId,
        approved: bool,
        note: Option<String>,
    ) -> Result<serde_json::Value, RpcError> {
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
            if let Some(pending) = pending
                && session.mode == SessionMode::Gui
            {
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
                self.spawn_gui_turn(session.clone(), pending.prompt, 0, 0, true);
                return Ok(serde_json::to_value(session)?);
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
            let Some(mut session) = self.ledger.get_session(sid)? else {
                continue;
            };

            if let Some((_, handle)) = self.active_turns.lock().remove(&sid) {
                handle.abort();
            }
            let _ = self.ledger.clear_retry(sid);
            self.pending_retries.lock().remove(&sid);
            self.retry_attempts.lock().remove(&sid);
            self.closed_sessions.lock().insert(sid);

            session.state = AgentState::Done {
                summary: Some("Session closed".to_string()),
            };
            session.updated_at = Utc::now();
            self.ledger.upsert_session(&session)?;
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated {
                session: session.clone(),
            });

            let pty = self.pty.clone();
            let killed_pty = tokio::task::spawn_blocking(move || pty.kill(sid))
                .await
                .map_err(|err| RpcError::internal(err.to_string()))?
                .map_err(|err| RpcError::internal(err.to_string()))?;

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
        let messages = self.ledger.list_messages(session_id)?;

        let packet = build_handoff_packet(
            &session,
            &messages,
            target_agent,
            target_model.clone(),
            reason,
        );

        let prev_agent = session.agent;
        session.agent = target_agent;
        if target_model.is_some() || target_agent != prev_agent {
            session.model = target_model;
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
                    && find_binary_in_path(agent.as_str()).is_some());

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

            let sess_id = new_id();
            let sess = SessionInfo {
                id: sess_id,
                label: format!("swarm: {} ({})", agent.as_str(), idx + 1),
                workspace_path: worker_ws.clone(),
                host: self.config.host_name.clone(),
                mode: SessionMode::Gui,
                agent,
                model: None,
                state: session_state,
                role: SessionRole::Worker,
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
            self.spawn_gui_turn(sess, worker_prompt, 0, 0, false);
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

        let ws = self.resolve_workspace(&workspace_path);
        let ws_str = ws.display().to_string();
        let requested_workers = worker_plans.len().max(1);

        if self.has_enabled_plugins_for(OverlayHookPoint::SwarmBeforeSpawn) {
            let ctx = OverlayContext {
                hook_point: OverlayHookPoint::SwarmBeforeSpawn,
                session_id: None,
                workspace_path: Some(ws_str.clone()),
                payload: serde_json::json!({
                    "mission": mission,
                    "pattern": pattern,
                    "requested_workers": requested_workers,
                    "root_agent": root_agent,
                    "worker_agents": worker_agents,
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
        let root_id = new_id();
        let wt_mgr = WorktreeManager::new();
        let (base_commit, is_git_repo) = match wt_mgr.current_head(&ws).await {
            Ok(head) => (head, true),
            Err(_) => ("no-git".to_string(), false),
        };

        let now = Utc::now();
        let mut worker_sessions: Vec<SessionInfo> = Vec::with_capacity(worker_plans.len());
        let mut worker_ids: Vec<SessionId> = Vec::with_capacity(worker_plans.len());
        let mut worker_specs: Vec<WorkerSpec> = Vec::with_capacity(worker_plans.len());
        let mut worker_messages: Vec<(SessionId, ChatRole, String, serde_json::Value)> = Vec::new();
        let mut turns_to_spawn: Vec<(SessionInfo, String)> = Vec::new();
        let mut delegation_lines: Vec<String> = Vec::with_capacity(worker_plans.len());

        for (idx, plan) in worker_plans.into_iter().enumerate() {
            let mut worktree_path = None;
            let mut branch = None;
            if is_git_repo {
                let worker_slug = format!("{}-{}", plan.slug, idx + 1);
                match wt_mgr
                    .create_worker_worktree(&ws, swarm_id, &worker_slug)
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
                    && find_binary_in_path(plan.agent.as_str()).is_some());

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

            let sess_id = new_id();
            let sess = SessionInfo {
                id: sess_id,
                label: plan.label.clone(),
                workspace_path: worker_ws.clone(),
                host: self.config.host_name.clone(),
                mode: SessionMode::Gui,
                agent: plan.agent,
                model: None,
                state: session_state,
                role: SessionRole::Worker,
                task_summary: Some(plan.task_summary.clone()),
                meeting_orchestrator_id: None,
                parent_id: Some(root_id),
                children: Vec::new(),
                die_with_parent: true,
                worktree_branch: branch.clone(),
                quota_policy: xqcode_proto::QuotaPolicy::default(),
                telemetry: UsageTelemetry::default(),
                cwd: Some(worker_ws),
                resume_command: None,
                created_at: now,
                updated_at: now,
            };

            let branch_note = branch
                .as_deref()
                .map(|b| format!(" [branch: {b}]"))
                .unwrap_or_default();
            let status_note = match worker_state {
                WorkerState::Running => "running",
                WorkerState::Queued => "queued",
                WorkerState::Failed => "failed (CLI unavailable)",
                _ => "idle",
            };
            delegation_lines.push(format!(
                "- **{}** (`{}`){}: {} ({})",
                plan.label,
                plan.agent.as_str(),
                branch_note,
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
                self.last_prompts.lock().insert(sess_id, plan.prompt.clone());
                turns_to_spawn.push((sess.clone(), plan.prompt.clone()));
            }

            worker_ids.push(sess_id);
            worker_sessions.push(sess);
            worker_specs.push(WorkerSpec {
                id: new_id(),
                role: plan.slug,
                agent: plan.agent,
                model: None,
                prompt: plan.prompt,
                owned_paths: Vec::new(),
                worktree_path,
                branch,
                state: worker_state,
                session_id: Some(sess_id),
                score: None,
            });
        }

        let root = SessionInfo {
            id: root_id,
            label: format!("Orchestrator · {}", summarize_text(&mission, 48)),
            workspace_path: ws_str.clone(),
            host: self.config.host_name.clone(),
            mode: SessionMode::Gui,
            agent: root_agent,
            model: root_model,
            state: AgentState::Idle,
            role: SessionRole::Orchestrator,
            task_summary: Some(mission.clone()),
            meeting_orchestrator_id: None,
            parent_id: None,
            children: worker_ids,
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: xqcode_proto::QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(ws_str.clone()),
            resume_command: None,
            created_at: now,
            updated_at: now,
        };

        // Persist root and children before appending messages (SQLite FK constraint).
        self.ledger.upsert_session(&root)?;
        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: root.clone(),
        });

        for worker_sess in &worker_sessions {
            self.ledger.upsert_session(worker_sess)?;
            let _ = self.events_tx.send(DaemonEvent::SessionCreated {
                session: worker_sess.clone(),
            });
        }

        let delegation_summary = format!(
            "Orchestrated swarm started for mission: **{}**\nDelegated {} worker(s):\n{}",
            mission,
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
            mission,
            workspace_path: ws_str,
            base_commit,
            pattern,
            workers: worker_specs,
            created_at: now,
            updated_at: now,
        };
        self.ledger.upsert_swarm(&swarm)?;
        let _ = self.events_tx.send(DaemonEvent::SwarmUpdated {
            swarm: swarm.clone(),
        });

        for (sess, worker_prompt) in turns_to_spawn {
            self.spawn_gui_turn(sess, worker_prompt, 0, 0, false);
        }

        Ok(serde_json::json!({
            "orchestrator": root,
            "workers": worker_sessions,
        }))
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
        let orchestrator = self
            .ledger
            .get_session(orchestrator_id)?
            .ok_or_else(|| RpcError::not_found(format!("orchestrator {orchestrator_id} not found")))?;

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
            created_at: now,
            updated_at: now,
        };

        self.ledger.upsert_session(&meeting)?;
        let _ = self.events_tx.send(DaemonEvent::SessionCreated {
            session: meeting.clone(),
        });

        let header = format!("## Emergency Meeting Brief · {}", summarize_text(&clean_topic, 80));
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

    fn last_session_output_snippet(&self, session_id: SessionId, max_chars: usize) -> Option<String> {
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

    fn dispatch_worker_redirect(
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
                && find_binary_in_path(worker.agent.as_str()).is_some());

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
            self.last_prompts.lock().insert(worker_id, directive.clone());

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

            self.spawn_gui_turn(worker, directive, 0, 0, true);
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
        let tailscale_peers = tokio::task::spawn_blocking(remote::discover_tailscale_peers)
            .await
            .unwrap_or_default();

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
        let msg = ChatMessage {
            id: new_id(),
            session_id,
            role,
            content,
            tool_name,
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

    fn flush_text_buf(
        &self,
        session_id: SessionId,
        text_buf: &mut String,
        saw_any_assistant_text: &mut bool,
    ) {
        if text_buf.is_empty() {
            return;
        }
        let text = std::mem::take(text_buf);
        *saw_any_assistant_text = true;
        let _ = self.append_and_emit_message(session_id, ChatRole::Assistant, text, None, None);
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
    prompt: String,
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
                let task_summary = format!("Core implementation: {short_mission}");
                return vec![OrchestratedWorkerPlan {
                    slug: "core".to_string(),
                    label: format!("Core · {}", agent.as_str()),
                    task_summary: task_summary.clone(),
                    agent,
                    prompt: format!(
                        "[Worker Role: Core | Track: {task_summary}]\nMission: {mission}"
                    ),
                }];
            }
            const TRACKS: &[(&str, &str, &str)] = &[
                ("core", "Core", "Core implementation & architecture"),
                ("tests", "Tests", "Tests, edge cases & verification"),
                ("integration", "Integration", "Integration, wiring & polish"),
                ("hardening", "Hardening", "Performance & security hardening"),
            ];
            agents
                .iter()
                .enumerate()
                .map(|(i, &agent)| {
                    let (slug, title, track_desc) = if i < TRACKS.len() {
                        (
                            TRACKS[i].0.to_string(),
                            TRACKS[i].1.to_string(),
                            TRACKS[i].2.to_string(),
                        )
                    } else {
                        (
                            format!("worker-{}", i + 1),
                            format!("Worker {}", i + 1),
                            format!("Parallel workstream #{}", i + 1),
                        )
                    };
                    let task_summary = format!("{track_desc}: {short_mission}");
                    OrchestratedWorkerPlan {
                        slug,
                        label: format!("{title} · {}", agent.as_str()),
                        task_summary: task_summary.clone(),
                        agent,
                        prompt: format!(
                            "[Worker Role: {title} | Ownership: {track_desc}]\nMission: {mission}"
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
                        prompt: format!("[Tournament {slug}/{n}] {mission}"),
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
                    let task_summary = format!("Adversarial fuzz/edge-case hunt ({slug}): {short_mission}");
                    OrchestratedWorkerPlan {
                        slug: slug.clone(),
                        label: format!("Rat {} · {}", i + 1, agent.as_str()),
                        task_summary,
                        agent,
                        prompt: format!("[Adversarial Rat {slug}] {mission}"),
                    }
                })
                .collect()
        }

        SwarmPattern::CrossModelRedTeam => {
            let count = agents.len().max(2);
            (0..count)
                .map(|i| {
                    let agent = agents[i % agents.len()];
                    let (slug, title, track_desc) = if i == 0 {
                        (
                            format!("builder-{}", agent.as_str()),
                            "Builder".to_string(),
                            "Primary implementation builder".to_string(),
                        )
                    } else {
                        (
                            format!("redteam-{}-{}", i, agent.as_str()),
                            format!("RedTeam {i}"),
                            format!("Adversarial reviewer #{i} hunting flaws & regressions"),
                        )
                    };
                    let task_summary = format!("{track_desc}: {short_mission}");
                    OrchestratedWorkerPlan {
                        slug,
                        label: format!("{title} · {}", agent.as_str()),
                        task_summary,
                        agent,
                        prompt: format!("[{title}: {track_desc}]\nMission: {mission}"),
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
        AgentState::Error { message } => {
            ("error".to_string(), Some(summarize_text(message, 96)))
        }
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
        "worker", "workers", "agent", "agents", "swarm", "session", "task", "track", "mock",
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

    fn forbidden(message: String) -> Self {
        Self { code: 403, message }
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

        std::fs::write(repo.join("app.rs"), "fn main() {\n    println!(\"v1\");\n}\n").unwrap();
        run_git_sync(&repo, &["add", "app.rs"]);
        run_git_sync(&repo, &["commit", "-m", "initial"]);

        std::fs::write(repo.join("app.rs"), "fn main() {\n    println!(\"v2\");\n}\n").unwrap();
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
        assert!(snap.files.iter().any(|f| f.path == "app.rs" && f.status == "M"));
        assert!(snap.files.iter().any(|f| f.path == "extra.txt" && f.status == "?"));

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
                    if session.id == sess.id && matches!(session.state, AgentState::Done { .. }) =>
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

        for bad in ["-oProxyCommand=id", "user@-evil", "host with space", "host;id"] {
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
        assert!(matches!(empty_resp, DaemonResponse::Error { code: 400, .. }));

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

        let orchestrator: SessionInfo = serde_json::from_value(data["orchestrator"].clone()).unwrap();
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
            let w1 = state.ledger().get_session(tests_worker.id).unwrap().unwrap();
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
        let redirect_prompt = "Have Tests focus on reconnect edge cases and fix the flaky assertion";
        let meeting_turn_resp = state
            .handle_request(DaemonRequest::SendPrompt {
                session_id: meeting.id,
                prompt: redirect_prompt.into(),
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
}
