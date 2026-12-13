use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use parking_lot::Mutex;
use serde::de::DeserializeOwned;
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::sync::{Notify, mpsc};
use xqcode_core::{HubSyncReport, SkillEntry};
use xqcode_proto::{
    AgentKind, ArtifactRef, ChatMessage, DaemonEvent, DaemonRequest, DaemonResponse,
    DaemonStatusInfo, HandoffPacket, ProviderStatus, QuotaPolicy, RemoteHostConfig,
    RemoteTransport, RpcEnvelope, RpcResponseEnvelope, SessionId, SessionInfo, SessionMode,
    SwarmId, SwarmPattern, SwarmRun, WireMessage,
};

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
    HandoffAck {
        session_id: SessionId,
        packet: Option<HandoffPacket>,
    },
    RollbackAck(SwarmId),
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
    KillSession,
    HandoffSession(SessionId),
    StartSwarm,
    ListSwarms,
    OvercookedRollback(SwarmId),
    ListSkills,
    SyncHub,
    ListArtifacts,
    ListRemotes,
    AddRemote,
    Other,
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
            DaemonRequest::KillSession { .. } => Self::KillSession,
            DaemonRequest::HandoffSession { session_id, .. } => Self::HandoffSession(*session_id),
            DaemonRequest::StartSwarm { .. } => Self::StartSwarm,
            DaemonRequest::ListSwarms => Self::ListSwarms,
            DaemonRequest::OvercookedRollback { swarm_id } => Self::OvercookedRollback(*swarm_id),
            DaemonRequest::ListSkills { .. } => Self::ListSkills,
            DaemonRequest::SyncHub { .. } => Self::SyncHub,
            DaemonRequest::ListArtifacts => Self::ListArtifacts,
            DaemonRequest::ListRemotes => Self::ListRemotes,
            DaemonRequest::AddRemote { .. } => Self::AddRemote,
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

pub struct DaemonBridge {
    socket_path: PathBuf,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    cmd_tx: mpsc::UnboundedSender<DaemonRequest>,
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
        Self::connect_to(default_socket_path(), workspace_path)
    }

    pub fn connect_to(socket_path: PathBuf, workspace_path: String) -> Self {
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
    /// Useful for headless GPUI tests and offline UI preview.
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
        if let Some(log) = &self.mock_outbound {
            log.lock().push(req.clone());
        }
        let _ = self.cmd_tx.send(req);
    }

    pub fn next_request_id(&self) -> u64 {
        self.next_id.fetch_add(1, Ordering::Relaxed)
    }

    pub fn request_refresh_all(&self, workspace_path: &str) {
        self.list_sessions();
        self.list_swarms();
        self.list_artifacts();
        self.list_providers();
        self.list_remotes();
        self.list_skills(workspace_path.to_string());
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
        self.send_request(DaemonRequest::CreateSession {
            label,
            workspace_path,
            mode,
            agent,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::default(),
            cols,
            rows,
        });
    }

    pub fn send_prompt(&self, session_id: SessionId, prompt: String) {
        self.send_request(DaemonRequest::SendPrompt { session_id, prompt });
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
}

fn push_note(inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>, note: BridgeNotification) {
    inbound.lock().push_back(note);
}

#[allow(clippy::too_many_arguments)]
async fn run_bridge_loop(
    socket_path: PathBuf,
    workspace_path: String,
    mut cmd_rx: mpsc::UnboundedReceiver<DaemonRequest>,
    connected: Arc<AtomicBool>,
    shutdown: Arc<AtomicBool>,
    shutdown_notify: Arc<Notify>,
    inbound: Arc<Mutex<VecDeque<BridgeNotification>>>,
    next_id: Arc<AtomicU64>,
) {
    while !shutdown.load(Ordering::Acquire) {
        match UnixStream::connect(&socket_path).await {
            Ok(stream) => {
                connected.store(true, Ordering::Release);
                push_note(&inbound, BridgeNotification::ConnectionChanged(true));

                let (read_half, mut write_half) = stream.into_split();
                let mut lines = BufReader::new(read_half).lines();
                let mut pending: HashMap<u64, PendingRpcKind> = HashMap::new();

                let initial_requests = vec![
                    DaemonRequest::Subscribe { session_id: None },
                    DaemonRequest::DaemonStatus,
                    DaemonRequest::ListProviders,
                    DaemonRequest::ListRemotes,
                    DaemonRequest::ListSessions,
                    DaemonRequest::ListSwarms,
                    DaemonRequest::ListArtifacts,
                    DaemonRequest::ListSkills {
                        workspace_path: workspace_path.clone(),
                    },
                ];

                let mut write_failed = false;
                for req in initial_requests {
                    if send_rpc_frame(&mut write_half, &next_id, &mut pending, req)
                        .await
                        .is_err()
                    {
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
                                        handle_wire_line(trimmed, &mut pending, &inbound);
                                    }
                                }
                                Ok(None) | Err(_) => {
                                    break;
                                }
                            }
                        }
                        maybe_req = cmd_rx.recv() => {
                            match maybe_req {
                                Some(req) => {
                                    if send_rpc_frame(&mut write_half, &next_id, &mut pending, req).await.is_err() {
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

        // Drain any stale commands queued while offline, then wait briefly before reconnecting.
        let sleep = tokio::time::sleep(Duration::from_millis(1500));
        tokio::pin!(sleep);
        loop {
            tokio::select! {
                _ = shutdown_notify.notified() => break,
                _ = &mut sleep => break,
                maybe_req = cmd_rx.recv() => {
                    if maybe_req.is_none() {
                        shutdown.store(true, Ordering::Release);
                        break;
                    }
                }
            }
        }
    }
}

async fn send_rpc_frame(
    writer: &mut tokio::net::unix::OwnedWriteHalf,
    next_id: &AtomicU64,
    pending: &mut HashMap<u64, PendingRpcKind>,
    request: DaemonRequest,
) -> std::io::Result<()> {
    let id = next_id.fetch_add(1, Ordering::Relaxed);
    let kind = PendingRpcKind::from_request(&request);
    let envelope = RpcEnvelope { id, request };
    let mut line = serde_json::to_string(&envelope)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    line.push('\n');
    pending.insert(id, kind);
    if let Err(err) = writer.write_all(line.as_bytes()).await {
        pending.remove(&id);
        return Err(err);
    }
    writer.flush().await
}

fn handle_wire_line(
    line: &str,
    pending: &mut HashMap<u64, PendingRpcKind>,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    if let Ok(msg) = serde_json::from_str::<WireMessage>(line) {
        match msg {
            WireMessage::Event(ev) => push_note(inbound, BridgeNotification::Event(ev)),
            WireMessage::Response(resp) => handle_rpc_response(resp, pending, inbound),
        }
        return;
    }

    if let Ok(resp) = serde_json::from_str::<RpcResponseEnvelope>(line) {
        handle_rpc_response(resp, pending, inbound);
        return;
    }

    if let Ok(ev) = serde_json::from_str::<DaemonEvent>(line) {
        push_note(inbound, BridgeNotification::Event(ev));
    }
}

fn handle_rpc_response(
    resp: RpcResponseEnvelope,
    pending: &mut HashMap<u64, PendingRpcKind>,
    inbound: &Arc<Mutex<VecDeque<BridgeNotification>>>,
) {
    let kind = pending.remove(&resp.id).unwrap_or(PendingRpcKind::Other);
    match resp.result {
        DaemonResponse::Error { message, .. } => {
            push_note(inbound, BridgeNotification::ErrorMessage(message));
        }
        DaemonResponse::Ok { data } => {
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
        PendingRpcKind::Ping
        | PendingRpcKind::SendPrompt
        | PendingRpcKind::ApproveAction
        | PendingRpcKind::KillSession
        | PendingRpcKind::Other => {}
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use tokio::net::UnixListener;
    use xqcode_proto::{AgentState, QuotaPolicy, UsageTelemetry, new_id};

    #[test]
    fn mock_bridge_records_requests_and_drains_notifications() {
        let bridge = DaemonBridge::disconnected_mock();
        assert!(!bridge.is_connected());

        let sid = new_id();
        bridge.send_pty_input(sid, b"ls -la\r");
        bridge.approve_action(sid, true, None);
        let sent = bridge.take_recorded_requests();
        assert_eq!(sent.len(), 2);
        assert!(matches!(sent[0], DaemonRequest::PtyInput { .. }));
        assert!(matches!(
            sent[1],
            DaemonRequest::ApproveAction { approved: true, .. }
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
    fn connects_to_unix_socket_and_parses_wire_messages() {
        let dir = std::env::temp_dir().join(format!("xqcode-bridge-test-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sock_path = dir.join("xqcd.sock");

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
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some("/tmp/ws".into()),
            resume_command: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };
        let session_clone = expected_session.clone();

        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener_sock = sock_path.clone();

        let server = std::thread::spawn(move || {
            rt.block_on(async move {
                let listener = UnixListener::bind(&listener_sock).unwrap();
                let (stream, _) = listener.accept().await.unwrap();
                let (r, mut w) = stream.into_split();
                let mut lines = BufReader::new(r).lines();

                for _ in 0..8 {
                    let Some(line) = lines.next_line().await.unwrap() else {
                        break;
                    };
                    let env: RpcEnvelope = serde_json::from_str(&line).unwrap();
                    let data = match env.request {
                        DaemonRequest::ListSessions => {
                            serde_json::json!({ "sessions": [session_clone] })
                        }
                        DaemonRequest::ListProviders => serde_json::json!([]),
                        DaemonRequest::ListRemotes => serde_json::json!([]),
                        DaemonRequest::ListSwarms => serde_json::json!([]),
                        DaemonRequest::ListArtifacts => serde_json::json!([]),
                        DaemonRequest::ListSkills { .. } => serde_json::json!([]),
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
        let deadline = std::time::Instant::now() + Duration::from_secs(3);
        let mut saw_sessions = false;
        let mut saw_pty = false;
        while std::time::Instant::now() < deadline && !(saw_sessions && saw_pty) {
            for note in bridge.drain_notifications() {
                match note {
                    BridgeNotification::SessionsLoaded(list) => {
                        if list.iter().any(|s| s.id == expected_session.id) {
                            saw_sessions = true;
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
}
