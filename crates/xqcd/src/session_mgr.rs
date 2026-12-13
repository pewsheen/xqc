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
    OverlayVerdict, RemoteHostConfig, SessionId, SessionInfo, SessionMode, SwarmPattern, SwarmRun,
    UsageTelemetry, WorkerSpec, WorkerState, new_id,
};

use crate::pty_mux::PtyManager;
use crate::remote;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub socket_path: PathBuf,
    pub db_path: PathBuf,
    pub workspace_path: PathBuf,
    pub quota_config: QuotaConfig,
    pub governor_config: GovernorConfig,
    pub host_name: String,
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
        let overlays = Arc::new(load_overlay_pipeline(&config.workspace_path));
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

    pub async fn wait_shutdown(&self) {
        if self.is_shutdown() {
            return;
        }
        self.shutdown_notify.notified().await;
    }

    pub fn shutdown(&self) {
        self.shutdown_flag.store(true, Ordering::SeqCst);
        self.shutdown_notify.notify_waiters();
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
                let bytes = STANDARD
                    .decode(data_b64.trim())
                    .map_err(|err| RpcError::invalid(format!("invalid base64 data: {err}")))?;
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
                if name.trim().is_empty() || target.trim().is_empty() {
                    return Err(RpcError::invalid(
                        "remote name and target cannot be empty".to_string(),
                    ));
                }
                let remote = RemoteHostConfig {
                    name: name.trim().to_string(),
                    transport,
                    target: target.trim().to_string(),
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

        if self.adapters.get(session.agent).is_none() {
            return Err(RpcError::invalid(format!(
                "no GUI adapter available for agent `{}`",
                session.agent.as_str()
            )));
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

        let _ = self.ledger.clear_retry(session_id);
        self.pending_retries.lock().remove(&session_id);
        self.retry_attempts.lock().remove(&session_id);
        self.last_prompts
            .lock()
            .insert(session_id, effective_prompt.clone());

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

        self.spawn_gui_turn(session, effective_prompt.clone(), 0, 0, true);

        Ok(serde_json::json!({
            "session_id": session_id,
            "accepted": true,
            "normalized_prompt": effective_prompt,
            "directives": norm.directives,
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
            let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });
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
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });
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
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });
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
                        let _ = self.events_tx.send(DaemonEvent::SessionUpdated { session });
                        self.sync_swarm_worker_state(session_id, WorkerState::Failed);
                    }
                }
            }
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

fn load_overlay_pipeline(workspace_path: &Path) -> OverlayPipeline {
    let mut pipeline = OverlayPipeline::new();
    let agents_dir = workspace_path.join(".agents");
    if agents_dir.join("hooks.json").is_file() {
        match discover_antigravity_hooks(&agents_dir) {
            Ok(plugins) => pipeline.register_plugins(plugins),
            Err(err) => tracing::warn!(
                path = %agents_dir.display(),
                "failed loading .agents/hooks.json: {err}"
            ),
        }
    }

    let ws_plugins_dir = workspace_path.join(".xqcode").join("plugins");
    if ws_plugins_dir.is_dir() {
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
}
