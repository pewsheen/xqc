use crate::daemon_bridge::BridgeNotification;
use crate::terminal::TerminalPaneState;
use crate::theme::TerminalPreferences;
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, TimeDelta, Utc};
use std::collections::{HashMap, HashSet};
use uuid::Uuid;
use xqcode_core::{
    HubSyncReport, SkillEntry, discover_skills, normalize_prompt, sync_workspace_hub,
};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, ArtifactRef, BlockedKind, ChatMessage, ChatRole,
    DaemonEvent, OscEvent, ProviderStatus, QuotaPolicy, RemoteHostConfig, RemoteTransport,
    SessionId, SessionInfo, SessionMode, SwarmId, SwarmPattern, SwarmRun, UsageTelemetry,
    WorkerSpec, WorkerState, new_id,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightTab {
    Artifacts,
    Swarm,
    Telemetry,
    Hub,
    Prefs,
}

impl RightTab {
    pub fn all() -> &'static [RightTab] {
        &[
            RightTab::Artifacts,
            RightTab::Swarm,
            RightTab::Telemetry,
            RightTab::Hub,
            RightTab::Prefs,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Artifacts => "Artifacts",
            Self::Swarm => "Swarm",
            Self::Telemetry => "Telemetry",
            Self::Hub => "Hub",
            Self::Prefs => "Prefs",
        }
    }
}

pub fn workspace_project_name(path: &str) -> String {
    let trimmed = path.trim();
    if trimmed.is_empty() {
        return "workspace".to_string();
    }
    if let Some(last) = trimmed.split(['/', '\\']).rfind(|part| !part.is_empty()) {
        return last.to_string();
    }
    if trimmed.starts_with('/') || trimmed.starts_with('\\') {
        "/".to_string()
    } else {
        "workspace".to_string()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceState {
    Idle,
    Listening,
    Transcribing,
}

impl VoiceState {
    pub fn label(self) -> &'static str {
        match self {
            Self::Idle => "MIC",
            Self::Listening => "LISTENING...",
            Self::Transcribing => "TRANSCRIBING...",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommandAction {
    pub id: &'static str,
    pub title: &'static str,
    pub subtitle: &'static str,
    pub shortcut: &'static str,
}

pub const SPELLCASTER_CHIPS: &[(&str, &str)] = &[
    ("SWARM", "swarm "),
    ("GIGA COOK", "giga cook "),
    ("EFFORT MAX", "effort max "),
    ("I OVERCOOKED", "I overcooked "),
    ("DELETE HALF", "delete half "),
];

pub fn launch_providers() -> &'static [AgentKind] {
    &[
        AgentKind::Agy,
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::OpenCode,
        AgentKind::Shell,
    ]
}

pub struct WorkspaceState {
    pub workspace_path: String,
    pub active_project: Option<String>,
    pub projects: Vec<String>,
    pub daemon_connected: bool,
    pub active_transport: RemoteTransport,
    pub remotes: Vec<RemoteHostConfig>,
    pub sessions: Vec<SessionInfo>,
    pub selected_session_id: Option<SessionId>,
    pub selected_provider: AgentKind,
    pub messages: HashMap<SessionId, Vec<ChatMessage>>,
    pub terminals: HashMap<SessionId, TerminalPaneState>,
    pub composer_drafts: HashMap<SessionId, String>,
    pub hydrated_terminals: HashSet<SessionId>,
    pub terminal_prefs: TerminalPreferences,
    pub swarms: Vec<SwarmRun>,
    pub artifacts: Vec<ArtifactRef>,
    pub selected_artifact_id: Option<Uuid>,
    pub artifact_preview_text: Option<String>,
    pub skills: Vec<SkillEntry>,
    pub last_sync_report: Option<HubSyncReport>,
    pub providers: Vec<ProviderStatus>,
    pub composer_text: String,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub right_tab: RightTab,
    pub voice_state: VoiceState,
    pub status_banner: Option<String>,
    pub demo_seeded: bool,
}

impl WorkspaceState {
    pub fn empty(workspace_path: impl Into<String>) -> Self {
        let workspace_path = workspace_path.into();
        let projects = if workspace_path.trim().is_empty() {
            Vec::new()
        } else {
            vec![workspace_path.clone()]
        };
        Self {
            workspace_path,
            active_project: None,
            projects,
            daemon_connected: false,
            active_transport: RemoteTransport::Local,
            remotes: default_remotes(),
            sessions: Vec::new(),
            selected_session_id: None,
            selected_provider: AgentKind::Agy,
            messages: HashMap::new(),
            terminals: HashMap::new(),
            composer_drafts: HashMap::new(),
            hydrated_terminals: HashSet::new(),
            terminal_prefs: TerminalPreferences::load_or_default(),
            swarms: Vec::new(),
            artifacts: Vec::new(),
            selected_artifact_id: None,
            artifact_preview_text: None,
            skills: Vec::new(),
            last_sync_report: None,
            providers: default_providers(),
            composer_text: String::new(),
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            right_tab: RightTab::Artifacts,
            voice_state: VoiceState::Idle,
            status_banner: None,
            demo_seeded: false,
        }
    }

    pub fn new_demo(workspace_path: impl Into<String>) -> Self {
        let workspace_path = workspace_path.into();
        let now = Utc::now();

        let s_blocked_id = new_id();
        let s_quota_id = new_id();
        let s_term_id = new_id();
        let s_done_id = new_id();

        let s_blocked = SessionInfo {
            id: s_blocked_id,
            label: "auth-fix (approval)".to_string(),
            workspace_path: workspace_path.clone(),
            host: "local".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Claude,
            model: Some("claude-sonnet-4".to_string()),
            state: AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: Some(
                    "Approve running `cargo test --workspace` with modified lockfile?".to_string(),
                ),
                resume_at: None,
            },
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: Some("xq/claude/auth-fix".to_string()),
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry {
                input_tokens: 48_200,
                output_tokens: 6_910,
                context_used: 92_000,
                context_limit: 200_000,
                estimated_cost_usd: 0.42,
                quota_remaining_pct: Some(74.0),
                rate_limit_resets_at: None,
            },
            cwd: Some(workspace_path.clone()),
            resume_command: Some("claude --resume ses_auth_fix".to_string()),
            created_at: now - TimeDelta::minutes(14),
            updated_at: now - TimeDelta::seconds(10),
        };

        let s_quota = SessionInfo {
            id: s_quota_id,
            label: "fuzz-rat-worker".to_string(),
            workspace_path: workspace_path.clone(),
            host: "local".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Agy,
            model: Some("gemini-2.5-pro".to_string()),
            state: AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: Some("429 resource_exhausted — auto-retry scheduled".to_string()),
                resume_at: Some(now + TimeDelta::seconds(48)),
            },
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: Some("xq/agy/rat-fuzz".to_string()),
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry {
                input_tokens: 112_500,
                output_tokens: 18_340,
                context_used: 164_000,
                context_limit: 200_000,
                estimated_cost_usd: 0.94,
                quota_remaining_pct: Some(8.0),
                rate_limit_resets_at: Some(now + TimeDelta::seconds(48)),
            },
            cwd: Some(workspace_path.clone()),
            resume_command: None,
            created_at: now - TimeDelta::minutes(22),
            updated_at: now - TimeDelta::seconds(20),
        };

        let s_term = SessionInfo {
            id: s_term_id,
            label: "rex-pty (codex)".to_string(),
            workspace_path: workspace_path.clone(),
            host: "local".to_string(),
            mode: SessionMode::Terminal,
            agent: AgentKind::Codex,
            model: Some("gpt-5-codex".to_string()),
            state: AgentState::Working {
                progress: Some(68),
                message: Some("Running property test ratchet".to_string()),
            },
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: Some("xq/codex/pty-shell".to_string()),
            quota_policy: QuotaPolicy::FailoverModel {
                fallback: AgentKind::Claude,
            },
            telemetry: UsageTelemetry {
                input_tokens: 31_000,
                output_tokens: 4_120,
                context_used: 44_000,
                context_limit: 128_000,
                estimated_cost_usd: 0.27,
                quota_remaining_pct: Some(88.0),
                rate_limit_resets_at: None,
            },
            cwd: Some(workspace_path.clone()),
            resume_command: Some("codex resume ses_rex_pty".to_string()),
            created_at: now - TimeDelta::minutes(8),
            updated_at: now - TimeDelta::seconds(30),
        };

        let secondary_project = if workspace_path.trim().is_empty() {
            "skills-hub".to_string()
        } else {
            let base = workspace_path.trim_end_matches(['/', '\\']);
            format!("{base}/skills-hub")
        };

        let s_done = SessionInfo {
            id: s_done_id,
            label: "skill-hub-sync".to_string(),
            workspace_path: secondary_project.clone(),
            host: "local".to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::OpenCode,
            model: None,
            state: AgentState::Done {
                summary: Some("Synced skills & verified invariants".to_string()),
            },
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::CheckpointAndPause,
            telemetry: UsageTelemetry {
                input_tokens: 14_200,
                output_tokens: 2_890,
                context_used: 22_000,
                context_limit: 128_000,
                estimated_cost_usd: 0.11,
                quota_remaining_pct: Some(95.0),
                rate_limit_resets_at: None,
            },
            cwd: Some(secondary_project.clone()),
            resume_command: None,
            created_at: now - TimeDelta::minutes(40),
            updated_at: now - TimeDelta::minutes(4),
        };

        let mut messages = HashMap::new();
        messages.insert(
            s_blocked_id,
            vec![
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::User,
                    content: "effort max — audit auth middleware and verify no regressions".to_string(),
                    tool_name: None,
                    metadata: None,
                    created_at: now - TimeDelta::minutes(5),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::Thought,
                    content: "Checking token refresh race under concurrent 401 responses and preparing workspace test run.".to_string(),
                    tool_name: None,
                    metadata: None,
                    created_at: now - TimeDelta::minutes(4),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::ToolCall,
                    content: "read_file crates/xqcode-core/src/quota.rs".to_string(),
                    tool_name: Some("read_file".to_string()),
                    metadata: None,
                    created_at: now - TimeDelta::minutes(3),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::ToolResult,
                    content: "Verified permanent 401/403 errors bypass quota backoff and surface immediately.".to_string(),
                    tool_name: Some("read_file".to_string()),
                    metadata: None,
                    created_at: now - TimeDelta::minutes(2),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::Assistant,
                    content: "Patched the token verification guard. Ready to execute full workspace verification suite.".to_string(),
                    tool_name: None,
                    metadata: None,
                    created_at: now - TimeDelta::seconds(30),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_blocked_id,
                    role: ChatRole::ApprovalRequest,
                    content: "Allow executing `cargo test --workspace`?".to_string(),
                    tool_name: Some("shell_exec".to_string()),
                    metadata: None,
                    created_at: now - TimeDelta::seconds(10),
                },
            ],
        );

        messages.insert(
            s_quota_id,
            vec![
                ChatMessage {
                    id: new_id(),
                    session_id: s_quota_id,
                    role: ChatRole::User,
                    content: "swarm — run adversarial proptests on OSC 7501 & quota backoff"
                        .to_string(),
                    tool_name: None,
                    metadata: None,
                    created_at: now - TimeDelta::minutes(10),
                },
                ChatMessage {
                    id: new_id(),
                    session_id: s_quota_id,
                    role: ChatRole::System,
                    content:
                        "Quota Engine paused on 429; preserving state and scheduling auto-retry."
                            .to_string(),
                    tool_name: None,
                    metadata: None,
                    created_at: now - TimeDelta::seconds(20),
                },
            ],
        );

        let mut term_state = TerminalPaneState::new(96, 26);
        term_state.feed_bytes(
            b"\x1b[36mxqcode-pty\x1b[0m [codex] $ cargo test -p xqcode-proto -p xqcode-core\r\n\
              \x1b[32m   Compiling\x1b[0m xqcode-proto v0.1.0\r\n\
              \x1b[32m   Compiling\x1b[0m xqcode-core v0.1.0\r\n\
              running 18 tests ... \x1b[32mok\x1b[0m\r\n\
              $ _\x1b]7501;state=working;progress=68;msg=Running property test ratchet\x07",
        );

        let mut terminals = HashMap::new();
        terminals.insert(s_term_id, term_state);

        let swarm_id = new_id();
        let swarm = SwarmRun {
            id: swarm_id,
            mission: "Parallelize xQcode Wave 3 desktop + daemon verification".to_string(),
            workspace_path: workspace_path.clone(),
            base_commit: "HEAD~1".to_string(),
            pattern: SwarmPattern::ParallelFanOut,
            workers: vec![
                WorkerSpec {
                    id: new_id(),
                    role: "GPUI Desktop".to_string(),
                    agent: AgentKind::Agy,
                    model: Some("gemini-2.5-pro".to_string()),
                    prompt: "Build 3-pane GPUI workspace".to_string(),
                    owned_paths: vec!["crates/xqcode-desktop/src".to_string()],
                    worktree_path: Some("/tmp/xq-wt-agy".to_string()),
                    branch: Some("xq/swarm/agy-desktop".to_string()),
                    state: WorkerState::Running,
                    session_id: Some(s_quota_id),
                    score: Some(96),
                },
                WorkerSpec {
                    id: new_id(),
                    role: "Runtime Harness".to_string(),
                    agent: AgentKind::Claude,
                    model: Some("claude-sonnet-4".to_string()),
                    prompt: "Verify ACP + PTY adapters".to_string(),
                    owned_paths: vec!["crates/xqcode-adapters/src".to_string()],
                    worktree_path: Some("/tmp/xq-wt-claude".to_string()),
                    branch: Some("xq/swarm/claude-adapters".to_string()),
                    state: WorkerState::Verified,
                    session_id: Some(s_blocked_id),
                    score: Some(94),
                },
                WorkerSpec {
                    id: new_id(),
                    role: "Adversarial Rat".to_string(),
                    agent: AgentKind::Codex,
                    model: Some("gpt-5-codex".to_string()),
                    prompt: "Property-test OSC & quota edge cases".to_string(),
                    owned_paths: vec!["crates/xqcode-core/src".to_string()],
                    worktree_path: Some("/tmp/xq-wt-codex".to_string()),
                    branch: Some("xq/swarm/codex-rat".to_string()),
                    state: WorkerState::Running,
                    session_id: Some(s_term_id),
                    score: None,
                },
            ],
            created_at: now - TimeDelta::minutes(12),
            updated_at: now - TimeDelta::seconds(5),
        };

        let art_md = ArtifactRef {
            id: new_id(),
            session_id: Some(s_blocked_id),
            title: "Empirical Verification Proof.md".to_string(),
            kind: ArtifactKind::Markdown,
            path: format!("{workspace_path}/README.md"),
            preview_url: Some("http://127.0.0.1:47710/artifacts/proof".to_string()),
            created_at: now - TimeDelta::minutes(3),
        };
        let art_html = ArtifactRef {
            id: new_id(),
            session_id: Some(s_term_id),
            title: "Live Telemetry Widget.html".to_string(),
            kind: ArtifactKind::HtmlSingleFile,
            path: format!("{workspace_path}/artifacts/telemetry.html"),
            preview_url: Some("http://127.0.0.1:47710/artifacts/telemetry".to_string()),
            created_at: now - TimeDelta::minutes(1),
        };

        let mut discovered_skills = discover_skills(&workspace_path);
        if discovered_skills.is_empty() {
            discovered_skills.push(SkillEntry {
                name: "rage-engineering".to_string(),
                description: "High-velocity AI orchestration & empirical verification".to_string(),
                path: format!("{workspace_path}/.agents/skills/rage-engineering/SKILL.md").into(),
                source: ".agents".to_string(),
            });
        }

        let mut projects = Vec::new();
        if !workspace_path.trim().is_empty() {
            projects.push(workspace_path.clone());
        }
        if !secondary_project.trim().is_empty() && !projects.iter().any(|p| p == &secondary_project)
        {
            projects.push(secondary_project);
        }

        let mut hydrated_terminals = HashSet::new();
        hydrated_terminals.insert(s_term_id);

        let mut state = Self {
            workspace_path,
            active_project: None,
            projects,
            daemon_connected: false,
            active_transport: RemoteTransport::Local,
            remotes: default_remotes(),
            sessions: vec![s_done, s_term, s_quota, s_blocked],
            selected_session_id: Some(s_blocked_id),
            selected_provider: AgentKind::Agy,
            messages,
            terminals,
            composer_drafts: HashMap::new(),
            hydrated_terminals,
            terminal_prefs: TerminalPreferences::load_or_default(),
            swarms: vec![swarm],
            artifacts: vec![art_md.clone(), art_html],
            selected_artifact_id: Some(art_md.id),
            artifact_preview_text: Some(
                "# Empirical Verification Proof\n\n- Attention Inbox sorts Blocked -> Error -> Working -> Done -> Idle\n- Dual-Mode GUI + VT100 PTY (`alacritty_terminal`) active\n- Quota Auto-Retry preserves session state across 429 rate limits".to_string(),
            ),
            skills: discovered_skills,
            last_sync_report: None,
            providers: default_providers(),
            composer_text: String::new(),
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            right_tab: RightTab::Artifacts,
            voice_state: VoiceState::Idle,
            status_banner: Some("Offline preview mode — waiting for xqcd socket".to_string()),
            demo_seeded: true,
        };
        state.sort_sessions();
        state
    }

    pub fn sort_sessions(&mut self) {
        self.sessions.sort_by(|a, b| {
            a.state
                .inbox_priority()
                .cmp(&b.state.inbox_priority())
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.label.cmp(&b.label))
        });
    }

    fn register_project(&mut self, path: &str) {
        let trimmed = path.trim();
        if !trimmed.is_empty() && !self.projects.iter().any(|p| p == trimmed) {
            self.projects.push(trimmed.to_string());
        }
    }

    fn save_current_composer_draft(&mut self) {
        if let Some(prev_id) = self.selected_session_id {
            let draft = std::mem::take(&mut self.composer_text);
            if draft.is_empty() {
                self.composer_drafts.remove(&prev_id);
            } else {
                self.composer_drafts.insert(prev_id, draft);
            }
        } else {
            self.composer_text.clear();
        }
    }

    fn ensure_terminal_for_session(&mut self, id: SessionId) {
        if let Some(session) = self.sessions.iter().find(|s| s.id == id)
            && session.mode == SessionMode::Terminal
        {
            self.terminals
                .entry(id)
                .or_insert_with(|| TerminalPaneState::new(96, 26));
        }
    }

    pub fn available_projects(&self) -> Vec<String> {
        let mut out = Vec::new();
        for p in &self.projects {
            let trimmed = p.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        for s in &self.sessions {
            let trimmed = s.workspace_path.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing: &String| existing == trimmed) {
                out.push(trimmed.to_string());
            }
        }
        out
    }

    pub fn active_workspace_for_new_session(&self) -> String {
        self.active_project
            .clone()
            .unwrap_or_else(|| self.workspace_path.clone())
    }

    pub fn set_active_project(&mut self, project: Option<String>) {
        self.save_current_composer_draft();
        self.active_project = project.clone();
        if let Some(p) = project {
            self.register_project(&p);
            self.workspace_path = p;
        }
        let next_id = self.visible_sessions().first().map(|s| s.id);
        self.selected_session_id = next_id;
        self.composer_text = next_id
            .and_then(|id| self.composer_drafts.get(&id).cloned())
            .unwrap_or_default();
        if let Some(id) = next_id {
            self.ensure_terminal_for_session(id);
        }
        self.status_banner = None;
    }

    pub fn visible_sessions(&self) -> Vec<&SessionInfo> {
        self.sessions
            .iter()
            .filter(|s| {
                let transport_ok = match self.active_transport {
                    RemoteTransport::Local => {
                        !s.host.starts_with("ssh://") && !s.host.starts_with("ts://")
                    }
                    RemoteTransport::Ssh => s.host.starts_with("ssh://") || s.host.contains("ssh"),
                    RemoteTransport::Tailscale => {
                        s.host.starts_with("ts://") || s.host.contains("tailscale")
                    }
                };
                if !transport_ok {
                    return false;
                }
                if let Some(ref proj) = self.active_project
                    && s.workspace_path != *proj
                {
                    return false;
                }
                true
            })
            .collect()
    }

    pub fn selected_session(&self) -> Option<&SessionInfo> {
        let visible = self.visible_sessions();
        if let Some(id) = self.selected_session_id
            && let Some(&session) = visible.iter().find(|s| s.id == id)
        {
            return Some(session);
        }
        visible.first().copied()
    }

    pub fn selected_session_mut(&mut self) -> Option<&mut SessionInfo> {
        let id = self.selected_session().map(|s| s.id)?;
        self.sessions.iter_mut().find(|s| s.id == id)
    }

    pub fn select_session(&mut self, id: SessionId) {
        if self.selected_session_id != Some(id) {
            self.save_current_composer_draft();
            self.composer_text = self.composer_drafts.get(&id).cloned().unwrap_or_default();
            self.status_banner = None;
        }
        self.selected_session_id = Some(id);
        self.ensure_terminal_for_session(id);
    }

    pub fn upsert_session(&mut self, session: SessionInfo) {
        self.register_project(&session.workspace_path);
        if session.mode == SessionMode::Terminal {
            self.terminals
                .entry(session.id)
                .or_insert_with(|| TerminalPaneState::new(96, 26));
        }
        if let Some(existing) = self.sessions.iter_mut().find(|s| s.id == session.id) {
            *existing = session;
        } else {
            self.sessions.push(session);
        }
        self.sort_sessions();
    }

    pub fn remove_session(&mut self, session_id: SessionId) {
        self.sessions.retain(|s| s.id != session_id);
        self.messages.remove(&session_id);
        self.terminals.remove(&session_id);
        self.composer_drafts.remove(&session_id);
        self.hydrated_terminals.remove(&session_id);
        if self.selected_session_id == Some(session_id) {
            let next_id = self.visible_sessions().first().map(|s| s.id);
            self.selected_session_id = next_id;
            self.composer_text = next_id
                .and_then(|id| self.composer_drafts.get(&id).cloned())
                .unwrap_or_default();
        }
    }

    pub fn add_message(&mut self, message: ChatMessage) {
        let list = self.messages.entry(message.session_id).or_default();
        if !list.iter().any(|m| m.id == message.id) {
            list.push(message);
        }
    }

    pub fn feed_terminal_bytes(&mut self, session_id: SessionId, bytes: &[u8]) {
        let osc_events = {
            let term = self
                .terminals
                .entry(session_id)
                .or_insert_with(|| TerminalPaneState::new(96, 26));
            term.feed_bytes(bytes)
        };
        if !osc_events.is_empty()
            && let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id)
        {
            let mut priority_changed = false;
            for ev in osc_events {
                match ev {
                    OscEvent::ProgramStatus(state) => {
                        session.state = state;
                        session.updated_at = Utc::now();
                        priority_changed = true;
                    }
                    OscEvent::CwdChanged(cwd) => {
                        session.cwd = Some(cwd);
                    }
                    OscEvent::ProgramResume(resume) => {
                        session.resume_command = Some(resume.command);
                    }
                    OscEvent::TitleChanged(title) => {
                        let trimmed = title.trim();
                        if !trimmed.is_empty() {
                            session.label = trimmed.to_string();
                        }
                    }
                }
            }
            if priority_changed {
                self.sort_sessions();
            }
        }
    }

    pub fn cycle_provider(&mut self) {
        let list = launch_providers();
        let idx = list
            .iter()
            .position(|&p| p == self.selected_provider)
            .unwrap_or(0);
        self.selected_provider = list[(idx + 1) % list.len()];
    }

    pub fn set_provider(&mut self, agent: AgentKind) {
        self.selected_provider = agent;
    }

    pub fn set_transport(&mut self, transport: RemoteTransport) {
        self.save_current_composer_draft();
        self.active_transport = transport;
        let next_id = self.visible_sessions().first().map(|s| s.id);
        self.selected_session_id = next_id;
        self.composer_text = next_id
            .and_then(|id| self.composer_drafts.get(&id).cloned())
            .unwrap_or_default();
        if let Some(id) = next_id {
            self.ensure_terminal_for_session(id);
        }
        self.status_banner = None;
    }

    pub fn create_local_preview_session(
        &mut self,
        mode: SessionMode,
        agent: AgentKind,
    ) -> SessionInfo {
        let id = new_id();
        let now = Utc::now();
        let workspace = self.active_workspace_for_new_session();
        self.register_project(&workspace);
        let mode_tag = match mode {
            SessionMode::Gui => "gui",
            SessionMode::Terminal => "term",
        };
        let host = match self.active_transport {
            RemoteTransport::Local => "local".to_string(),
            RemoteTransport::Ssh => "ssh://remote".to_string(),
            RemoteTransport::Tailscale => "ts://tailnet".to_string(),
        };
        let session = SessionInfo {
            id,
            label: format!("{}-{mode_tag}", agent.as_str()),
            workspace_path: workspace.clone(),
            host,
            mode,
            agent,
            model: None,
            state: AgentState::Idle,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry {
                context_limit: 200_000,
                ..UsageTelemetry::default()
            },
            cwd: Some(workspace),
            resume_command: None,
            created_at: now,
            updated_at: now,
        };

        if mode == SessionMode::Terminal {
            let mut term = TerminalPaneState::new(96, 26);
            let banner = format!(
                "\x1b[36mxqcode-pty\x1b[0m [{}] preview session ready\r\n$ ",
                agent.as_str()
            );
            term.feed_bytes(banner.as_bytes());
            self.terminals.insert(id, term);
            self.hydrated_terminals.insert(id);
        } else {
            self.messages.insert(id, Vec::new());
        }

        self.upsert_session(session.clone());
        self.select_session(id);
        self.composer_text.clear();
        session
    }

    pub fn append_spellcaster_chip(&mut self, chip_label: &str) {
        let insertion = SPELLCASTER_CHIPS
            .iter()
            .find(|(label, _)| *label == chip_label)
            .map(|(_, text)| *text)
            .unwrap_or(chip_label);
        if !self.composer_text.is_empty() && !self.composer_text.ends_with(' ') {
            self.composer_text.push(' ');
        }
        self.composer_text.push_str(insertion);
    }

    pub fn toggle_voice(&mut self) {
        self.voice_state = match self.voice_state {
            VoiceState::Idle => {
                self.status_banner =
                    Some("Voice PTT listening — tap again to transcribe".to_string());
                VoiceState::Listening
            }
            VoiceState::Listening => {
                if self.composer_text.trim().is_empty() {
                    let norm = normalize_prompt("Astrid, swarm it harder, effort max");
                    self.composer_text = norm.normalized;
                } else {
                    let norm = normalize_prompt(&self.composer_text);
                    self.composer_text = norm.normalized;
                }
                self.status_banner =
                    Some("Transcribed & normalized Rage Engineering prompt".to_string());
                VoiceState::Transcribing
            }
            VoiceState::Transcribing => {
                self.status_banner = None;
                VoiceState::Idle
            }
        };
    }

    pub fn select_right_tab(&mut self, tab: RightTab) {
        self.right_tab = tab;
    }

    pub fn open_command_palette(&mut self) {
        self.command_palette_open = true;
        self.command_palette_query.clear();
        self.command_palette_selected = 0;
    }

    pub fn close_command_palette(&mut self) {
        self.command_palette_open = false;
        self.command_palette_query.clear();
        self.command_palette_selected = 0;
    }

    pub fn toggle_command_palette(&mut self) {
        if self.command_palette_open {
            self.close_command_palette();
        } else {
            self.open_command_palette();
        }
    }

    pub fn all_commands() -> Vec<CommandAction> {
        vec![
            CommandAction {
                id: "new_gui",
                title: "New GUI Session",
                subtitle: "Launch structured ACP/JSON chat session with active provider",
                shortcut: "GUI",
            },
            CommandAction {
                id: "new_term",
                title: "New Terminal Session",
                subtitle: "Launch Rex-style VT100 PTY terminal session",
                shortcut: "TERM",
            },
            CommandAction {
                id: "start_swarm",
                title: "Start Mega-Swarm",
                subtitle: "Fan out parallel git-worktree workers across providers",
                shortcut: "SWARM",
            },
            CommandAction {
                id: "sync_hub",
                title: "Sync Skills Hub",
                subtitle: "Propagate .agents/skills/ to Claude, Codex, OpenCode, Pi",
                shortcut: "HUB",
            },
            CommandAction {
                id: "toggle_voice",
                title: "Toggle Voice Input",
                subtitle: "Push-to-talk dictation & Spellcaster slop-prompt normalization",
                shortcut: "MIC",
            },
            CommandAction {
                id: "tab_artifacts",
                title: "Switch Right Tab: Artifacts",
                subtitle: "Inspect markdown proofs, diffs, and live HTML preview URLs",
                shortcut: "1",
            },
            CommandAction {
                id: "tab_swarm",
                title: "Switch Right Tab: Swarm",
                subtitle: "Inspect parallel workers, worktree branches, and Overcooked rollback",
                shortcut: "2",
            },
            CommandAction {
                id: "tab_telemetry",
                title: "Switch Right Tab: Telemetry",
                subtitle: "Context window fill gauge, token burn, and provider matrix",
                shortcut: "3",
            },
            CommandAction {
                id: "tab_hub",
                title: "Switch Right Tab: Hub",
                subtitle: "Browse .agents/skills/ and sync across all AI harnesses",
                shortcut: "4",
            },
            CommandAction {
                id: "handoff_session",
                title: "Handoff Session (Fire & Recruit)",
                subtitle: "Transfer active mission packet to next coding agent harness",
                shortcut: "HANDOFF",
            },
            CommandAction {
                id: "cycle_provider",
                title: "Cycle Active Provider",
                subtitle: "Rotate between agy, claude, codex, pi, opencode, shell",
                shortcut: "TAB",
            },
            CommandAction {
                id: "tab_prefs",
                title: "Open Terminal Preferences & Themes",
                subtitle: "Customize terminal color scheme, font size, cursor style, and rendering",
                shortcut: "5",
            },
            CommandAction {
                id: "cycle_theme",
                title: "Cycle Terminal Theme",
                subtitle: "Switch to the next built-in terminal color palette",
                shortcut: "THEME",
            },
            CommandAction {
                id: "zoom_in",
                title: "Increase Terminal Font Size",
                subtitle: "Scale terminal font size up for readability",
                shortcut: "Cmd++",
            },
            CommandAction {
                id: "zoom_out",
                title: "Decrease Terminal Font Size",
                subtitle: "Scale terminal font size down to fit more rows",
                shortcut: "Cmd+-",
            },
        ]
    }

    pub fn filtered_commands(&self) -> Vec<CommandAction> {
        let query = self.command_palette_query.trim();
        let all = Self::all_commands();
        if query.is_empty() {
            return all;
        }
        all.into_iter()
            .filter(|cmd| fuzzy_matches(query, cmd.title) || fuzzy_matches(query, cmd.subtitle))
            .collect()
    }

    pub fn move_palette_selection(&mut self, delta: isize) {
        let count = self.filtered_commands().len();
        if count == 0 {
            self.command_palette_selected = 0;
            return;
        }
        let next = (self.command_palette_selected as isize + delta).rem_euclid(count as isize);
        self.command_palette_selected = next as usize;
    }

    pub fn select_artifact(&mut self, id: Uuid) {
        self.selected_artifact_id = Some(id);
        let Some(artifact) = self.artifacts.iter().find(|a| a.id == id) else {
            self.artifact_preview_text = None;
            return;
        };
        if matches!(
            artifact.kind,
            ArtifactKind::Markdown | ArtifactKind::Diff | ArtifactKind::ReplaySeed
        ) && let Ok(content) = std::fs::read_to_string(&artifact.path)
        {
            let truncated: String = content.chars().take(2400).collect();
            self.artifact_preview_text = Some(truncated);
            return;
        }
        self.artifact_preview_text = artifact
            .preview_url
            .clone()
            .map(|url| format!("Preview server URL: {url}"));
    }

    pub fn sync_hub_local_fallback(&mut self) {
        self.skills = discover_skills(&self.workspace_path);
        match sync_workspace_hub(&self.workspace_path) {
            Ok(report) => {
                self.status_banner = Some(format!(
                    "Hub synced {} skills ({} copied, {} skipped)",
                    report.skills_discovered, report.files_copied, report.files_skipped
                ));
                self.last_sync_report = Some(report);
            }
            Err(err) => {
                self.status_banner = Some(format!("Hub sync failed: {err}"));
            }
        }
    }

    pub fn next_handoff_target(current: AgentKind) -> AgentKind {
        let coding = AgentKind::all_coding_agents();
        if let Some(idx) = coding.iter().position(|&k| k == current) {
            coding[(idx + 1) % coding.len()]
        } else {
            AgentKind::Agy
        }
    }

    fn clear_demo_seed(&mut self) {
        if !self.demo_seeded {
            return;
        }
        self.sessions.clear();
        self.messages.clear();
        self.terminals.clear();
        self.swarms.clear();
        self.artifacts.clear();
        self.composer_drafts.clear();
        self.hydrated_terminals.clear();
        self.selected_session_id = None;
        self.selected_artifact_id = None;
        self.artifact_preview_text = None;
        self.composer_text.clear();
        self.projects.clear();
        let wp = self.workspace_path.clone();
        self.register_project(&wp);
        self.demo_seeded = false;
    }

    pub fn apply_bridge_notification(&mut self, note: BridgeNotification) {
        match note {
            BridgeNotification::ConnectionChanged(connected) => {
                self.daemon_connected = connected;
                self.status_banner = Some(if connected {
                    "Connected to xqcd daemon".to_string()
                } else {
                    "Daemon disconnected — preview/auto-reconnect active".to_string()
                });
            }
            BridgeNotification::SessionsLoaded(sessions) => {
                self.clear_demo_seed();
                self.sessions = sessions;
                let paths: Vec<String> = self
                    .sessions
                    .iter()
                    .map(|s| s.workspace_path.clone())
                    .collect();
                for path in paths {
                    self.register_project(&path);
                }
                for s in &self.sessions {
                    if s.mode == SessionMode::Terminal {
                        self.terminals
                            .entry(s.id)
                            .or_insert_with(|| TerminalPaneState::new(96, 26));
                    }
                }
                self.sort_sessions();
                let visible_ids: Vec<SessionId> =
                    self.visible_sessions().iter().map(|s| s.id).collect();
                if self
                    .selected_session_id
                    .is_none_or(|id| !visible_ids.contains(&id))
                {
                    let next_id = visible_ids.first().copied();
                    self.selected_session_id = next_id;
                    self.composer_text = next_id
                        .and_then(|id| self.composer_drafts.get(&id).cloned())
                        .unwrap_or_default();
                }
            }
            BridgeNotification::SessionLoaded(session) => {
                self.clear_demo_seed();
                let id = session.id;
                let mode = session.mode;
                let session_ws = session.workspace_path.clone();
                self.register_project(&session_ws);
                if self
                    .active_project
                    .as_deref()
                    .is_some_and(|active| active != session_ws)
                {
                    self.active_project = Some(session_ws.clone());
                    self.workspace_path = session_ws;
                }
                self.upsert_session(session);
                if mode == SessionMode::Gui {
                    self.messages.entry(id).or_default();
                }
                self.select_session(id);
            }
            BridgeNotification::MessagesLoaded {
                session_id,
                messages,
            } => {
                self.messages.insert(session_id, messages);
            }
            BridgeNotification::ScreenCaptured { session_id, bytes } => {
                self.hydrated_terminals.insert(session_id);
                if !bytes.is_empty() {
                    self.terminals
                        .insert(session_id, TerminalPaneState::new(96, 26));
                    self.feed_terminal_bytes(session_id, &bytes);
                }
            }
            BridgeNotification::SwarmsLoaded(swarms) => {
                self.swarms = swarms;
            }
            BridgeNotification::SwarmLoaded(swarm) => {
                upsert_swarm(&mut self.swarms, swarm);
            }
            BridgeNotification::SkillsLoaded(skills) => {
                self.skills = skills;
            }
            BridgeNotification::HubSynced(report) => {
                self.status_banner = Some(format!(
                    "Synced {} skills to {} providers",
                    report.skills_discovered,
                    report.synced_providers.len()
                ));
                self.last_sync_report = Some(report);
            }
            BridgeNotification::ArtifactsLoaded(artifacts) => {
                self.artifacts = artifacts;
                if self
                    .selected_artifact_id
                    .is_none_or(|id| !self.artifacts.iter().any(|a| a.id == id))
                    && let Some(first_id) = self.artifacts.first().map(|a| a.id)
                {
                    self.select_artifact(first_id);
                }
            }
            BridgeNotification::ProvidersLoaded(providers) => {
                if !providers.is_empty() {
                    self.providers = providers;
                }
            }
            BridgeNotification::RemotesLoaded(remotes) => {
                if !remotes.is_empty() {
                    self.remotes = remotes;
                }
            }
            BridgeNotification::DaemonStatusLoaded(info) => {
                if !info.providers.is_empty() {
                    self.providers = info.providers;
                }
                if !info.remotes.is_empty() {
                    self.remotes = info.remotes;
                }
            }
            BridgeNotification::HandoffAck { session_id, packet } => {
                if let Some(pkt) = packet {
                    self.add_message(ChatMessage {
                        id: new_id(),
                        session_id,
                        role: ChatRole::System,
                        content: pkt.render_markdown(),
                        tool_name: None,
                        metadata: None,
                        created_at: Utc::now(),
                    });
                }
                self.status_banner = Some("Handoff completed".to_string());
            }
            BridgeNotification::RollbackAck(swarm_id) => {
                self.status_banner = Some(format!("Overcooked rollback completed ({swarm_id})"));
            }
            BridgeNotification::ErrorMessage(msg) => {
                self.status_banner = Some(format!("Daemon error: {msg}"));
            }
            BridgeNotification::Event(ev) => self.apply_daemon_event(ev),
        }
    }

    pub fn apply_daemon_event(&mut self, event: DaemonEvent) {
        match event {
            DaemonEvent::SessionCreated { session } => {
                self.clear_demo_seed();
                let id = session.id;
                let mode = session.mode;
                self.upsert_session(session);
                if mode == SessionMode::Gui {
                    self.messages.entry(id).or_default();
                }
                if self.selected_session_id.is_none()
                    && self.visible_sessions().iter().any(|s| s.id == id)
                {
                    self.select_session(id);
                }
            }
            DaemonEvent::SessionUpdated { session } => {
                self.upsert_session(session);
            }
            DaemonEvent::SessionClosed {
                session_id,
                exit_code,
            } => {
                self.remove_session(session_id);
                self.status_banner = Some(format!(
                    "Session closed (exit {})",
                    exit_code
                        .map(|c| c.to_string())
                        .unwrap_or_else(|| "?".to_string())
                ));
            }
            DaemonEvent::ChatMessageAdded { message } => {
                self.add_message(message);
            }
            DaemonEvent::PtyOutput {
                session_id,
                data_b64,
            } => {
                self.hydrated_terminals.insert(session_id);
                if let Ok(bytes) = BASE64.decode(&data_b64) {
                    self.feed_terminal_bytes(session_id, &bytes);
                }
            }
            DaemonEvent::QuotaRetryScheduled {
                session_id,
                attempt,
                max_attempts,
                resume_at,
                reason,
            } => {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                    session.state = AgentState::Blocked {
                        kind: BlockedKind::QuotaLimit,
                        message: Some(format!("Retry {attempt}/{max_attempts}: {reason}")),
                        resume_at: Some(resume_at),
                    };
                    session.updated_at = Utc::now();
                    self.sort_sessions();
                }
            }
            DaemonEvent::HandoffCompleted { session_id, packet } => {
                self.add_message(ChatMessage {
                    id: new_id(),
                    session_id,
                    role: ChatRole::System,
                    content: packet.render_markdown(),
                    tool_name: None,
                    metadata: None,
                    created_at: Utc::now(),
                });
                self.status_banner = Some(format!(
                    "Handoff: {} -> {}",
                    packet.from_agent.as_str(),
                    packet.to_agent.as_str()
                ));
            }
            DaemonEvent::SwarmUpdated { swarm } => {
                upsert_swarm(&mut self.swarms, swarm);
            }
            DaemonEvent::ArtifactAdded { artifact } => {
                let id = artifact.id;
                if let Some(existing) = self.artifacts.iter_mut().find(|a| a.id == id) {
                    *existing = artifact;
                } else {
                    self.artifacts.insert(0, artifact);
                }
                if self.selected_artifact_id.is_none() {
                    self.select_artifact(id);
                }
            }
            DaemonEvent::TelemetryUpdated {
                session_id,
                telemetry,
            } => {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                    session.telemetry = telemetry;
                }
            }
        }
    }
}

pub fn quota_countdown_secs(resume_at: DateTime<Utc>, now: DateTime<Utc>) -> i64 {
    (resume_at - now).num_seconds().max(0)
}

pub fn fuzzy_matches(query: &str, text: &str) -> bool {
    let q_lower = query.trim().to_ascii_lowercase();
    if q_lower.is_empty() {
        return true;
    }
    let t_lower = text.to_ascii_lowercase();
    if t_lower.contains(&q_lower) {
        return true;
    }
    let mut t_chars = t_lower.chars();
    for qc in q_lower.chars().filter(|c| !c.is_whitespace()) {
        if !t_chars.any(|tc| tc == qc) {
            return false;
        }
    }
    true
}

fn upsert_swarm(swarms: &mut Vec<SwarmRun>, swarm: SwarmRun) {
    if let Some(existing) = swarms.iter_mut().find(|s| s.id == swarm.id) {
        *existing = swarm;
    } else {
        swarms.insert(0, swarm);
    }
}

fn default_providers() -> Vec<ProviderStatus> {
    AgentKind::all_coding_agents()
        .iter()
        .map(|&agent| ProviderStatus {
            agent,
            binary_name: agent.as_str().to_string(),
            installed: false,
            binary_path: None,
            version: None,
        })
        .collect()
}

fn default_remotes() -> Vec<RemoteHostConfig> {
    vec![
        RemoteHostConfig {
            name: "Local".to_string(),
            transport: RemoteTransport::Local,
            target: "localhost".to_string(),
            online: true,
        },
        RemoteHostConfig {
            name: "SSH".to_string(),
            transport: RemoteTransport::Ssh,
            target: "devbox-ssh".to_string(),
            online: false,
        },
        RemoteHostConfig {
            name: "Tailscale".to_string(),
            transport: RemoteTransport::Tailscale,
            target: "tailnet-node".to_string(),
            online: false,
        },
    ]
}

pub fn rollback_swarm_locally(swarms: &mut [SwarmRun], swarm_id: SwarmId) -> bool {
    let Some(swarm) = swarms.iter_mut().find(|s| s.id == swarm_id) else {
        return false;
    };
    for worker in &mut swarm.workers {
        worker.state = WorkerState::Canceled;
    }
    swarm.updated_at = Utc::now();
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attention_inbox_sorts_blocked_error_working_done_idle() {
        let state = WorkspaceState::new_demo("/tmp/xqc");
        let priorities: Vec<u8> = state
            .sessions
            .iter()
            .map(|s| s.state.inbox_priority())
            .collect();
        let mut sorted = priorities.clone();
        sorted.sort();
        assert_eq!(priorities, sorted);
        assert_eq!(priorities[0], 0); // Blocked first
    }

    #[test]
    fn switching_and_creating_gui_and_terminal_sessions_works() {
        let mut state = WorkspaceState::new_demo("/tmp/xqc");
        let term = state.create_local_preview_session(SessionMode::Terminal, AgentKind::Codex);
        assert_eq!(state.selected_session_id, Some(term.id));
        assert!(state.terminals.contains_key(&term.id));

        state.feed_terminal_bytes(
            term.id,
            b"echo ok\r\n\x1b]7501;state=done;msg=tests green\x07",
        );
        let lines = state.terminals.get(&term.id).unwrap().visible_lines();
        assert!(lines.iter().any(|l| l.contains("echo ok")));
        assert_eq!(
            state.selected_session().unwrap().state,
            AgentState::Done {
                summary: Some("tests green".to_string())
            }
        );
    }

    #[test]
    fn fuzzy_command_palette_filters_and_voice_toggles() {
        let mut state = WorkspaceState::new_demo("/tmp/xqc");
        state.open_command_palette();
        state.command_palette_query = "swarm".to_string();
        let matches = state.filtered_commands();
        assert!(matches.iter().any(|c| c.id == "start_swarm"));
        assert!(matches.iter().any(|c| c.id == "tab_swarm"));

        assert_eq!(state.voice_state, VoiceState::Idle);
        state.toggle_voice();
        assert_eq!(state.voice_state, VoiceState::Listening);
        state.toggle_voice();
        assert_eq!(state.voice_state, VoiceState::Transcribing);
        assert!(state.composer_text.contains("Astra'd"));
        state.toggle_voice();
        assert_eq!(state.voice_state, VoiceState::Idle);
    }

    #[test]
    fn project_switching_isolates_visible_and_selected_sessions() {
        assert_eq!(workspace_project_name("/Users/dev/xqc"), "xqc");
        assert_eq!(workspace_project_name("/Users/dev/xqc/"), "xqc");
        assert_eq!(workspace_project_name("/"), "/");
        assert_eq!(workspace_project_name(""), "workspace");

        let mut state = WorkspaceState::empty("/projects/alpha");
        let s_alpha = state.create_local_preview_session(SessionMode::Gui, AgentKind::Claude);

        state.set_active_project(Some("/projects/beta".to_string()));
        assert!(state.visible_sessions().is_empty());
        assert!(state.selected_session().is_none());
        assert!(state.selected_session_mut().is_none());
        assert_eq!(state.active_workspace_for_new_session(), "/projects/beta");

        let s_beta = state.create_local_preview_session(SessionMode::Gui, AgentKind::Agy);
        assert_eq!(s_beta.workspace_path, "/projects/beta");
        assert_eq!(state.visible_sessions().len(), 1);
        assert_eq!(state.selected_session().map(|s| s.id), Some(s_beta.id));

        state.set_active_project(Some("/projects/alpha".to_string()));
        assert_eq!(state.visible_sessions().len(), 1);
        assert_eq!(state.selected_session().map(|s| s.id), Some(s_alpha.id));

        // Empty project must never leak a session from alpha or beta.
        state.set_active_project(Some("/projects/empty".to_string()));
        assert!(state.visible_sessions().is_empty());
        assert!(state.selected_session().is_none());

        // Switching back to All Projects exposes both alpha and beta sessions.
        state.set_active_project(None);
        assert_eq!(state.visible_sessions().len(), 2);
        assert_eq!(
            state.available_projects(),
            vec![
                "/projects/alpha".to_string(),
                "/projects/beta".to_string(),
                "/projects/empty".to_string(),
            ]
        );

        // Switching to a transport with no sessions yields None instead of leaking Local.
        state.set_transport(RemoteTransport::Ssh);
        assert!(state.visible_sessions().is_empty());
        assert!(state.selected_session().is_none());
    }

    #[test]
    fn switching_sessions_preserves_composer_drafts_and_isolates_messages() {
        let mut state = WorkspaceState::empty("/projects/xqc");
        let s1 = state.create_local_preview_session(SessionMode::Gui, AgentKind::Claude);
        state.add_message(ChatMessage {
            id: new_id(),
            session_id: s1.id,
            role: ChatRole::User,
            content: "msg only in s1".to_string(),
            tool_name: None,
            metadata: None,
            created_at: Utc::now(),
        });
        state.composer_text = "draft for session one".to_string();

        let s2 = state.create_local_preview_session(SessionMode::Gui, AgentKind::Codex);
        assert_eq!(state.composer_text, "");
        assert_eq!(
            state.messages.get(&s2.id).map(Vec::len),
            Some(0),
            "new GUI session must start with 0 messages for a fresh New Chat view"
        );
        state.composer_text = "draft for session two".to_string();

        state.select_session(s1.id);
        assert_eq!(state.composer_text, "draft for session one");
        assert_eq!(state.messages.get(&s1.id).map(Vec::len), Some(1));
        assert_eq!(state.messages.get(&s2.id).map(Vec::len), Some(0));

        state.select_session(s2.id);
        assert_eq!(state.composer_text, "draft for session two");
        assert_eq!(state.messages.get(&s2.id).map(Vec::len), Some(0));
    }

    #[test]
    fn screen_captured_hydrates_terminal_and_clears_demo_seed_on_live_load() {
        let mut state = WorkspaceState::new_demo("/tmp/xqc");
        assert!(state.demo_seeded);
        assert!(!state.swarms.is_empty());

        let live_id = new_id();
        let live_session = SessionInfo {
            id: live_id,
            label: "shell-term".to_string(),
            workspace_path: "/tmp/live-repo".to_string(),
            host: "local".to_string(),
            mode: SessionMode::Terminal,
            agent: AgentKind::Shell,
            model: None,
            state: AgentState::Idle,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some("/tmp/live-repo".to_string()),
            resume_command: None,
            created_at: Utc::now(),
            updated_at: Utc::now(),
        };

        state.apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![live_session]));
        assert!(!state.demo_seeded);
        assert!(state.swarms.is_empty());
        assert!(state.artifacts.is_empty());
        assert_eq!(state.sessions.len(), 1);
        assert_eq!(state.selected_session_id, Some(live_id));
        assert!(!state.hydrated_terminals.contains(&live_id));

        state.apply_bridge_notification(BridgeNotification::ScreenCaptured {
            session_id: live_id,
            bytes: b"\x1b]2;codex: live-repo\x07hello captured pty\r\n".to_vec(),
        });
        assert!(state.hydrated_terminals.contains(&live_id));
        let lines = state.terminals.get(&live_id).unwrap().visible_lines();
        assert!(lines.iter().any(|l| l.contains("hello captured pty")));
        assert_eq!(state.selected_session().unwrap().label, "codex: live-repo");
    }
}
