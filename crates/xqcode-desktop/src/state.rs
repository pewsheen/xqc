use crate::daemon_bridge::BridgeNotification;
use crate::terminal::TerminalPaneState;
use crate::theme::{AppPreferences, GeneralPreferences, TerminalPreferences};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xqcode_core::{HubSyncReport, SkillEntry, discover_skills, sync_workspace_hub};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, ArtifactRef, BlockedKind, ChatMessage, ChatRole,
    DaemonEvent, GitDiffResult, GitStatusSnapshot, OscEvent, ProviderStatus, RemoteHostConfig,
    RemoteTransport, SessionId, SessionInfo, SessionMode, SessionRole, SwarmRun, new_id,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub collapsed: bool,
}

impl ProjectEntry {
    pub fn from_path(path: impl Into<String>) -> Self {
        let normalized = normalize_project_path(&path.into());
        let name = Path::new(&normalized)
            .file_name()
            .and_then(|s| s.to_str())
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| normalized.clone());
        Self {
            path: normalized,
            name,
            collapsed: false,
        }
    }
}

pub fn recent_projects_path() -> PathBuf {
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xqcode")
        .join("projects.json")
}

pub fn load_recent_projects() -> Vec<ProjectEntry> {
    load_recent_projects_from(&recent_projects_path())
}

pub fn save_recent_projects(projects: &[ProjectEntry]) -> std::io::Result<()> {
    save_recent_projects_to(&recent_projects_path(), projects)
}

pub fn load_recent_projects_from(path: &Path) -> Vec<ProjectEntry> {
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    let Ok(parsed) = serde_json::from_str::<Vec<ProjectEntry>>(&raw) else {
        return Vec::new();
    };
    let mut seen = HashSet::new();
    let mut cleaned = Vec::new();
    for mut entry in parsed {
        let normalized = normalize_project_path(&entry.path);
        if is_usable_workspace_path(&normalized) && seen.insert(normalized.clone()) {
            entry.path = normalized;
            if entry.name.trim().is_empty() {
                entry.name = ProjectEntry::from_path(entry.path.clone()).name;
            }
            cleaned.push(entry);
        }
    }
    cleaned
}

pub fn save_recent_projects_to(path: &Path, projects: &[ProjectEntry]) -> std::io::Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let json = serde_json::to_string_pretty(projects)
        .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))?;
    std::fs::write(path, json)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CenterView {
    NewAgent,
    Session,
    Settings,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Terminal,
}

impl SettingsTab {
    pub fn all() -> &'static [Self] {
        &[Self::General, Self::Terminal]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Terminal => "Terminal",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    pub fn all() -> &'static [Self] {
        &[
            Self::Low,
            Self::Medium,
            Self::High,
            Self::XHigh,
            Self::Max,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Low => "Low",
            Self::Medium => "Medium",
            Self::High => "High",
            Self::XHigh => "Extra High",
            Self::Max => "Max",
        }
    }

    pub fn slug(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Medium => "medium",
            Self::High => "high",
            Self::XHigh => "xhigh",
            Self::Max => "max",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub provider: AgentKind,
    pub supports_effort: bool,
}

pub fn default_model_catalog() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "gemini-4-carbon".into(),
            label: "Gemini 4 Carbon".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "gemini-4-hydrogen".into(),
            label: "Gemini 4 Hydrogen".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "gemini-pro-orchestrator-neon".into(),
            label: "Orchestrator (Neon)".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-opus-4-6".into(),
            label: "Claude Opus 4.6".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
        },
        ModelOption {
            id: "claude-sonnet-4-6".into(),
            label: "Claude Sonnet 4.6".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
        },
        ModelOption {
            id: "gpt-6.3".into(),
            label: "GPT-6.3".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
        },
        ModelOption {
            id: "gpt-5.4".into(),
            label: "GPT-5.4".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
        },
        ModelOption {
            id: "gpt-5.3-codex".into(),
            label: "GPT-5.3-Codex".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
        },
        ModelOption {
            id: "o3".into(),
            label: "o3".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
        },
        ModelOption {
            id: "default".into(),
            label: "Pi Default".into(),
            provider: AgentKind::Pi,
            supports_effort: false,
        },
        ModelOption {
            id: "default".into(),
            label: "OpenCode Default".into(),
            provider: AgentKind::OpenCode,
            supports_effort: false,
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuTarget {
    Thread(SessionId),
    Project(String),
}

#[derive(Debug, Clone, PartialEq)]
pub struct SidebarContextMenu {
    pub x: f32,
    pub y: f32,
    pub target: ContextMenuTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RightTab {
    Changes, // Real git status + unified diff viewer
    Swarm,   // Real multi-agent git-worktree swarms
    Info,    // Real providers, workspace skills, session telemetry
}

impl RightTab {
    pub fn all() -> &'static [RightTab] {
        &[RightTab::Changes, RightTab::Swarm, RightTab::Info]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Changes => "Changes",
            Self::Swarm => "Swarm",
            Self::Info => "Info",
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
    pub projects: Vec<ProjectEntry>,
    pub daemon_connected: bool,
    pub active_transport: RemoteTransport,
    pub remotes: Vec<RemoteHostConfig>,
    pub sessions: Vec<SessionInfo>,
    pub selected_session_id: Option<SessionId>,
    pub selected_provider: AgentKind,
    pub new_session_mode: SessionMode,
    pub launch_as_orchestrator: bool,
    pub collapsed_parents: HashSet<SessionId>,
    pub messages: HashMap<SessionId, Vec<ChatMessage>>,
    pub streaming_thought: HashMap<SessionId, String>,
    pub streaming_reply: HashMap<SessionId, String>,
    pub expanded_tool_groups: HashSet<Uuid>,
    pub terminals: HashMap<SessionId, TerminalPaneState>,
    pub composer_drafts: HashMap<SessionId, String>,
    pub hydrated_terminals: HashSet<SessionId>,
    pub terminal_prefs: TerminalPreferences,
    pub general_prefs: GeneralPreferences,
    pub center_view: CenterView,
    pub settings_tab: SettingsTab,
    pub models: Vec<ModelOption>,
    pub selected_model_id: String,
    pub selected_effort: EffortLevel,
    pub model_menu_open: bool,
    pub project_menu_open: bool,
    pub new_agent_project: Option<String>,
    pub context_menu: Option<SidebarContextMenu>,
    pub swarms: Vec<SwarmRun>,
    pub artifacts: Vec<ArtifactRef>,
    pub selected_artifact_id: Option<Uuid>,
    pub artifact_preview_text: Option<String>,
    pub skills: Vec<SkillEntry>,
    pub last_sync_report: Option<HubSyncReport>,
    pub providers: Vec<ProviderStatus>,
    pub git_status: GitStatusSnapshot,
    pub selected_diff_file: Option<(String, bool)>,
    pub git_diff: Option<GitDiffResult>,
    pub diff_loading: bool,
    pub composer_text: String,
    pub composer_cursor: usize,
    pub composer_selected_all: bool,
    pub sidebar_open: bool,
    pub right_panel_open: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub right_tab: RightTab,
    pub status_banner: Option<String>,
    provider_user_selected: bool,
    persist_projects: bool,
}

impl WorkspaceState {
    pub fn new(workspace_path: impl Into<String>) -> Self {
        let recent = load_recent_projects();
        let mut state = Self::new_with_projects(workspace_path, recent, true);
        let prefs = AppPreferences::load_or_default();
        state.terminal_prefs = prefs.terminal;
        state.general_prefs = prefs.general;
        state
    }

    pub fn new_with_projects(
        workspace_path: impl Into<String>,
        recent_projects: Vec<ProjectEntry>,
        persist_projects: bool,
    ) -> Self {
        let resolved_workspace = resolve_initial_workspace(&workspace_path.into(), &recent_projects);
        let mut projects = recent_projects;
        if is_usable_workspace_path(&resolved_workspace)
            && !projects
                .iter()
                .any(|p| normalize_project_path(&p.path) == resolved_workspace)
        {
            projects.insert(0, ProjectEntry::from_path(resolved_workspace.clone()));
        }

        let skills = discover_skills(&resolved_workspace);
        let initial_new_agent_project = Some(resolved_workspace.clone());

        Self {
            workspace_path: resolved_workspace,
            projects,
            daemon_connected: false,
            active_transport: RemoteTransport::Local,
            remotes: Vec::new(),
            sessions: Vec::new(),
            selected_session_id: None,
            selected_provider: AgentKind::Agy,
            new_session_mode: SessionMode::Gui,
            launch_as_orchestrator: false,
            collapsed_parents: HashSet::new(),
            messages: HashMap::new(),
            streaming_thought: HashMap::new(),
            streaming_reply: HashMap::new(),
            expanded_tool_groups: HashSet::new(),
            terminals: HashMap::new(),
            composer_drafts: HashMap::new(),
            hydrated_terminals: HashSet::new(),
            terminal_prefs: TerminalPreferences::default(),
            general_prefs: GeneralPreferences::default(),
            center_view: CenterView::NewAgent,
            settings_tab: SettingsTab::General,
            models: default_model_catalog(),
            selected_model_id: "gemini-4-neon".to_string(),
            selected_effort: EffortLevel::High,
            model_menu_open: false,
            project_menu_open: false,
            new_agent_project: initial_new_agent_project,
            context_menu: None,
            swarms: Vec::new(),
            artifacts: Vec::new(),
            selected_artifact_id: None,
            artifact_preview_text: None,
            skills,
            last_sync_report: None,
            providers: Vec::new(),
            git_status: GitStatusSnapshot::default(),
            selected_diff_file: None,
            git_diff: None,
            diff_loading: false,
            composer_text: String::new(),
            composer_cursor: 0,
            composer_selected_all: false,
            sidebar_open: true,
            right_panel_open: true,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            right_tab: RightTab::Changes,
            status_banner: None,
            provider_user_selected: false,
            persist_projects,
        }
    }

    // -------------------------------------------------------------------------
    // Multi-project workspace management
    // -------------------------------------------------------------------------

    pub fn add_or_select_project(&mut self, path: String) {
        let normalized = normalize_project_path(&path);
        if !is_usable_workspace_path(&normalized) {
            return;
        }

        if let Some(existing) = self
            .projects
            .iter_mut()
            .find(|p| normalize_project_path(&p.path) == normalized)
        {
            existing.collapsed = false;
        } else {
            self.projects
                .insert(0, ProjectEntry::from_path(normalized.clone()));
        }

        if self.workspace_path != normalized {
            self.workspace_path = normalized;
            self.git_status = GitStatusSnapshot::default();
            self.selected_diff_file = None;
            self.git_diff = None;
            self.diff_loading = false;
            self.skills = discover_skills(&self.workspace_path);
        }

        self.maybe_persist_projects();
    }

    pub fn remove_project(&mut self, path: &str) {
        let normalized = normalize_project_path(path);
        self.projects
            .retain(|p| normalize_project_path(&p.path) != normalized);

        if normalize_project_path(&self.workspace_path) == normalized {
            self.workspace_path = self
                .projects
                .first()
                .map(|p| p.path.clone())
                .unwrap_or_else(default_home_workspace);
            self.git_status = GitStatusSnapshot::default();
            self.selected_diff_file = None;
            self.git_diff = None;
            self.diff_loading = false;
            self.skills = discover_skills(&self.workspace_path);
        }

        if self
            .new_agent_project
            .as_deref()
            .map(normalize_project_path)
            .as_deref()
            == Some(normalized.as_str())
        {
            self.new_agent_project = self.projects.first().map(|p| p.path.clone());
        }

        self.maybe_persist_projects();
    }

    pub fn toggle_project_collapsed(&mut self, path: &str) {
        let normalized = normalize_project_path(path);
        if let Some(project) = self
            .projects
            .iter_mut()
            .find(|p| normalize_project_path(&p.path) == normalized)
        {
            project.collapsed = !project.collapsed;
            self.maybe_persist_projects();
        }
    }

    pub fn sessions_for_project(&self, path: &str) -> Vec<&SessionInfo> {
        let normalized = normalize_project_path(path);
        self.sessions
            .iter()
            .filter(|s| normalize_project_path(&s.workspace_path) == normalized)
            .collect()
    }

    /// Root-level sessions under a project (including Orchestrator roots, Standard threads,
    /// and sibling Meeting rooms whose `parent_id` is `None`, plus any orphaned children whose
    /// parent is no longer in `self.sessions`).
    pub fn root_sessions_for_project(&self, path: &str) -> Vec<&SessionInfo> {
        let normalized = normalize_project_path(path);
        let existing_ids: HashSet<SessionId> = self.sessions.iter().map(|s| s.id).collect();
        self.sessions
            .iter()
            .filter(|s| normalize_project_path(&s.workspace_path) == normalized)
            .filter(|s| s.parent_id.is_none_or(|pid| !existing_ids.contains(&pid)))
            .collect()
    }

    /// Child worker sessions belonging directly to `parent_id`, ordered by creation time.
    pub fn child_sessions_of(&self, parent_id: SessionId) -> Vec<&SessionInfo> {
        let mut children: Vec<&SessionInfo> = self
            .sessions
            .iter()
            .filter(|s| s.parent_id == Some(parent_id))
            .collect();
        children.sort_by_key(|s| s.created_at);
        children
    }

    pub fn meetings_for_orchestrator(&self, orchestrator_id: SessionId) -> Vec<&SessionInfo> {
        self.sessions
            .iter()
            .filter(|s| s.meeting_orchestrator_id == Some(orchestrator_id))
            .collect()
    }

    pub fn session_by_id(&self, id: SessionId) -> Option<&SessionInfo> {
        self.sessions.iter().find(|s| s.id == id)
    }

    pub fn toggle_parent_collapsed(&mut self, parent_id: SessionId) {
        if !self.collapsed_parents.remove(&parent_id) {
            self.collapsed_parents.insert(parent_id);
        }
    }

    pub fn is_parent_collapsed(&self, parent_id: SessionId) -> bool {
        self.collapsed_parents.contains(&parent_id)
    }

    fn ensure_project_registered(&mut self, path: &str) {
        let normalized = normalize_project_path(path);
        if !is_usable_workspace_path(&normalized) {
            return;
        }
        if !self
            .projects
            .iter()
            .any(|p| normalize_project_path(&p.path) == normalized)
        {
            self.projects.push(ProjectEntry::from_path(normalized));
            self.maybe_persist_projects();
        }
    }

    fn maybe_persist_projects(&self) {
        if self.persist_projects {
            let _ = save_recent_projects(&self.projects);
        }
    }

    // -------------------------------------------------------------------------
    // Center View, Settings, Model Catalog & Context Menu
    // -------------------------------------------------------------------------

    pub fn open_new_agent(&mut self, project: Option<String>, mode: SessionMode) {
        self.save_current_composer_draft();
        self.selected_session_id = None;
        self.new_session_mode = mode;
        self.new_agent_project = project
            .map(|p| normalize_project_path(&p))
            .filter(|p| is_usable_workspace_path(p));
        if let Some(ref p) = self.new_agent_project {
            self.add_or_select_project(p.clone());
        }
        self.center_view = CenterView::NewAgent;
        self.status_banner = None;
        self.close_popovers();
    }

    pub fn open_settings(&mut self, tab: SettingsTab) {
        self.settings_tab = tab;
        self.center_view = CenterView::Settings;
        self.close_popovers();
    }

    pub fn close_settings(&mut self) {
        if self.center_view == CenterView::Settings {
            self.center_view = if self.selected_session_id.is_some() {
                CenterView::Session
            } else {
                CenterView::NewAgent
            };
        }
        self.close_popovers();
    }

    pub fn selected_model_option(&self) -> Option<&ModelOption> {
        self.models
            .iter()
            .find(|m| m.provider == self.selected_provider && m.id == self.selected_model_id)
            .or_else(|| self.models.iter().find(|m| m.provider == self.selected_provider))
    }

    pub fn models_for_provider(&self, provider: AgentKind) -> Vec<&ModelOption> {
        self.models
            .iter()
            .filter(|m| m.provider == provider)
            .collect()
    }

    pub fn resolve_model_arg(&self) -> Option<String> {
        let model = self.selected_model_option()?;
        if model.id.is_empty() || model.id == "default" {
            return None;
        }
        if model.provider == AgentKind::Agy && model.supports_effort {
            let slug = self.selected_effort.slug();
            return match self.selected_effort {
                EffortLevel::Low
                | EffortLevel::Medium
                | EffortLevel::High
                | EffortLevel::XHigh => Some(format!("{}-{slug}", model.id)),
                EffortLevel::Max => Some(format!("{}::{slug}", model.id)),
            };
        }
        Some(model.id.clone())
    }

    pub fn select_model(&mut self, provider: AgentKind, model_id: String) {
        self.selected_provider = provider;
        self.selected_model_id = model_id;
        self.provider_user_selected = true;
        self.model_menu_open = false;
    }

    pub fn set_effort(&mut self, effort: EffortLevel) {
        self.selected_effort = effort;
    }

    pub fn set_new_agent_project(&mut self, project: Option<String>) {
        self.new_agent_project = project
            .map(|p| normalize_project_path(&p))
            .filter(|p| is_usable_workspace_path(p));
        if let Some(ref p) = self.new_agent_project {
            self.add_or_select_project(p.clone());
        }
        self.project_menu_open = false;
    }

    pub fn resolved_new_agent_workspace(&self) -> String {
        self.new_agent_project
            .clone()
            .unwrap_or_else(default_home_workspace)
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32, target: ContextMenuTarget) {
        self.model_menu_open = false;
        self.project_menu_open = false;
        self.context_menu = Some(SidebarContextMenu { x, y, target });
    }

    pub fn close_popovers(&mut self) {
        self.model_menu_open = false;
        self.project_menu_open = false;
        self.context_menu = None;
    }

    pub fn toggle_mega_mode(&mut self) -> bool {
        self.general_prefs.mega_mode = !self.general_prefs.mega_mode;
        self.save_preferences();
        self.general_prefs.mega_mode
    }

    pub fn save_preferences(&self) {
        if self.persist_projects {
            AppPreferences::new(self.terminal_prefs.clone(), self.general_prefs.clone()).save();
        }
    }

    fn sync_model_for_provider(&mut self) {
        let already_matches = self
            .models
            .iter()
            .any(|m| m.provider == self.selected_provider && m.id == self.selected_model_id);
        if !already_matches
            && let Some(first) = self
                .models
                .iter()
                .find(|m| m.provider == self.selected_provider)
        {
            self.selected_model_id = first.id.clone();
        }
    }

    // -------------------------------------------------------------------------
    // Sidebar, Drawer, Diff & Collapsible Tool Groups
    // -------------------------------------------------------------------------

    pub fn toggle_sidebar(&mut self) {
        self.sidebar_open = !self.sidebar_open;
    }

    pub fn toggle_right_panel(&mut self) {
        self.right_panel_open = !self.right_panel_open;
    }

    pub fn select_right_tab(&mut self, tab: RightTab) {
        self.right_tab = tab;
    }

    pub fn select_diff_file(&mut self, path: String, staged: bool) {
        self.selected_diff_file = Some((path, staged));
        self.diff_loading = true;
    }

    pub fn clear_diff_selection(&mut self) {
        self.selected_diff_file = None;
        self.git_diff = None;
        self.diff_loading = false;
    }

    pub fn toggle_tool_group(&mut self, id: Uuid) {
        if !self.expanded_tool_groups.remove(&id) {
            self.expanded_tool_groups.insert(id);
        }
    }

    pub fn is_tool_group_expanded(&self, id: Uuid) -> bool {
        self.expanded_tool_groups.contains(&id)
    }

    // -------------------------------------------------------------------------
    // Cursor-aware Composer Editing
    // -------------------------------------------------------------------------

    fn clamp_composer_cursor(&mut self) {
        let len = self.composer_text.len();
        if self.composer_cursor > len {
            self.composer_cursor = len;
        }
        while self.composer_cursor > 0 && !self.composer_text.is_char_boundary(self.composer_cursor)
        {
            self.composer_cursor -= 1;
        }
    }

    pub fn composer_insert(&mut self, text: &str) {
        if self.composer_selected_all {
            self.composer_text.clear();
            self.composer_cursor = 0;
            self.composer_selected_all = false;
        }
        self.clamp_composer_cursor();
        self.composer_text.insert_str(self.composer_cursor, text);
        self.composer_cursor += text.len();
    }

    pub fn composer_backspace(&mut self) {
        if self.composer_selected_all {
            self.composer_text.clear();
            self.composer_cursor = 0;
            self.composer_selected_all = false;
            return;
        }
        self.clamp_composer_cursor();
        if self.composer_cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.composer_text, self.composer_cursor);
        self.composer_text.drain(prev..self.composer_cursor);
        self.composer_cursor = prev;
    }

    pub fn composer_delete_forward(&mut self) {
        if self.composer_selected_all {
            self.composer_text.clear();
            self.composer_cursor = 0;
            self.composer_selected_all = false;
            return;
        }
        self.clamp_composer_cursor();
        if self.composer_cursor >= self.composer_text.len() {
            return;
        }
        let next = next_char_boundary(&self.composer_text, self.composer_cursor);
        self.composer_text.drain(self.composer_cursor..next);
    }

    pub fn composer_delete_word_back(&mut self) {
        if self.composer_selected_all {
            self.composer_text.clear();
            self.composer_cursor = 0;
            self.composer_selected_all = false;
            return;
        }
        self.clamp_composer_cursor();
        if self.composer_cursor == 0 {
            return;
        }
        let mut pos = self.composer_cursor;
        // Skip whitespace immediately left of cursor.
        while pos > 0 {
            let prev = prev_char_boundary(&self.composer_text, pos);
            let ch = self.composer_text[prev..pos].chars().next().unwrap();
            if ch.is_whitespace() {
                pos = prev;
            } else {
                break;
            }
        }
        // Skip word characters left of cursor.
        while pos > 0 {
            let prev = prev_char_boundary(&self.composer_text, pos);
            let ch = self.composer_text[prev..pos].chars().next().unwrap();
            if !ch.is_whitespace() {
                pos = prev;
            } else {
                break;
            }
        }
        self.composer_text.drain(pos..self.composer_cursor);
        self.composer_cursor = pos;
    }

    pub fn composer_move_left(&mut self) {
        if self.composer_selected_all {
            self.composer_selected_all = false;
            self.composer_cursor = 0;
            return;
        }
        self.clamp_composer_cursor();
        self.composer_cursor = prev_char_boundary(&self.composer_text, self.composer_cursor);
    }

    pub fn composer_move_right(&mut self) {
        if self.composer_selected_all {
            self.composer_selected_all = false;
            self.composer_cursor = self.composer_text.len();
            return;
        }
        self.clamp_composer_cursor();
        self.composer_cursor = next_char_boundary(&self.composer_text, self.composer_cursor);
    }

    pub fn composer_move_home(&mut self) {
        self.composer_selected_all = false;
        self.composer_cursor = 0;
    }

    pub fn composer_move_end(&mut self) {
        self.composer_selected_all = false;
        self.composer_cursor = self.composer_text.len();
    }

    pub fn composer_select_all(&mut self) {
        if !self.composer_text.is_empty() {
            self.composer_selected_all = true;
            self.composer_cursor = self.composer_text.len();
        }
    }

    pub fn composer_clear(&mut self) -> String {
        self.composer_cursor = 0;
        self.composer_selected_all = false;
        std::mem::take(&mut self.composer_text)
    }

    // -------------------------------------------------------------------------
    // Sessions, Messages & Terminals
    // -------------------------------------------------------------------------

    pub fn sort_sessions(&mut self) {
        self.sessions.sort_by(|a, b| {
            a.state
                .inbox_priority()
                .cmp(&b.state.inbox_priority())
                .then_with(|| b.updated_at.cmp(&a.updated_at))
                .then_with(|| a.label.cmp(&b.label))
        });
    }

    fn save_current_composer_draft(&mut self) {
        if let Some(prev_id) = self.selected_session_id {
            let draft = self.composer_clear();
            if draft.is_empty() {
                self.composer_drafts.remove(&prev_id);
            } else {
                self.composer_drafts.insert(prev_id, draft);
            }
        } else {
            self.composer_clear();
        }
    }

    fn restore_composer_draft(&mut self, id: Option<SessionId>) {
        self.composer_text = id
            .and_then(|sid| self.composer_drafts.get(&sid).cloned())
            .unwrap_or_default();
        self.composer_cursor = self.composer_text.len();
        self.composer_selected_all = false;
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

    pub fn visible_sessions(&self) -> Vec<&SessionInfo> {
        self.sessions
            .iter()
            .filter(|s| match self.active_transport {
                RemoteTransport::Local => {
                    !s.host.starts_with("ssh://") && !s.host.starts_with("ts://")
                }
                RemoteTransport::Ssh => s.host.starts_with("ssh://") || s.host.contains("ssh"),
                RemoteTransport::Tailscale => {
                    s.host.starts_with("ts://") || s.host.contains("tailscale")
                }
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
            self.restore_composer_draft(Some(id));
            self.status_banner = None;
        }
        self.selected_session_id = Some(id);
        self.center_view = CenterView::Session;
        self.close_popovers();
        self.ensure_terminal_for_session(id);
    }

    pub fn upsert_session(&mut self, session: SessionInfo) {
        self.ensure_project_registered(&session.workspace_path);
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
        self.streaming_thought.remove(&session_id);
        self.streaming_reply.remove(&session_id);
        self.terminals.remove(&session_id);
        self.composer_drafts.remove(&session_id);
        self.hydrated_terminals.remove(&session_id);
        if self.selected_session_id == Some(session_id) {
            let next_id = self.visible_sessions().first().map(|s| s.id);
            self.selected_session_id = next_id;
            self.restore_composer_draft(next_id);
            if next_id.is_none() && self.center_view == CenterView::Session {
                self.center_view = CenterView::NewAgent;
            }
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
                        if !cwd.is_empty() && Path::new(&cwd).is_dir() {
                            session.cwd = Some(cwd);
                        }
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

    // -------------------------------------------------------------------------
    // Providers, Transport & Command Palette
    // -------------------------------------------------------------------------

    pub fn cycle_provider(&mut self) {
        let list = launch_providers();
        let idx = list
            .iter()
            .position(|&p| p == self.selected_provider)
            .unwrap_or(0);
        self.selected_provider = list[(idx + 1) % list.len()];
        self.provider_user_selected = true;
        self.sync_model_for_provider();
    }

    pub fn set_provider(&mut self, agent: AgentKind) {
        self.selected_provider = agent;
        self.provider_user_selected = true;
        self.sync_model_for_provider();
    }

    pub fn set_transport(&mut self, transport: RemoteTransport) {
        self.save_current_composer_draft();
        self.active_transport = transport;
        let next_id = self.visible_sessions().first().map(|s| s.id);
        self.selected_session_id = next_id;
        self.restore_composer_draft(next_id);
        if let Some(id) = next_id {
            self.ensure_terminal_for_session(id);
        } else if self.center_view == CenterView::Session {
            self.center_view = CenterView::NewAgent;
        }
        self.status_banner = None;
    }

    fn auto_pick_installed_provider(&mut self) {
        let current_installed = self
            .providers
            .iter()
            .any(|p| p.agent == self.selected_provider && p.installed);
        if self.provider_user_selected && current_installed {
            return;
        }
        if let Some(best) = pick_preferred_installed_provider(&self.providers) {
            self.selected_provider = best;
            self.sync_model_for_provider();
        }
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
                id: "new_chat",
                title: "New Chat Thread",
                subtitle: "Start a new structured chat session with the active provider",
                shortcut: "Cmd+N",
            },
            CommandAction {
                id: "new_term",
                title: "New Terminal",
                subtitle: "Open a live VT100 PTY terminal session in the active project",
                shortcut: "Cmd+T",
            },
            CommandAction {
                id: "open_project",
                title: "Open Project Folder...",
                subtitle: "Add or switch to a local project workspace folder",
                shortcut: "Cmd+O",
            },
            CommandAction {
                id: "toggle_sidebar",
                title: "Toggle Sidebar",
                subtitle: "Show or hide the project and session sidebar",
                shortcut: "Cmd+B",
            },
            CommandAction {
                id: "toggle_changes",
                title: "Toggle Changes Drawer",
                subtitle: "Show or hide the right drawer (Git Changes, Swarm, Info)",
                shortcut: "Cmd+J",
            },
            CommandAction {
                id: "refresh_git",
                title: "Refresh Git Changes",
                subtitle: "Reload working tree git status and unified diffs from xqcd",
                shortcut: "Cmd+R",
            },
            CommandAction {
                id: "sync_hub",
                title: "Sync Workspace Skills",
                subtitle: "Propagate .agents/skills/ across installed agent harnesses",
                shortcut: "HUB",
            },
            CommandAction {
                id: "start_swarm",
                title: "Start Multi-Agent Swarm",
                subtitle: "Launch parallel git-worktree agent workers for this project",
                shortcut: "SWARM",
            },
            CommandAction {
                id: "kill_session",
                title: "Kill Selected Session",
                subtitle: "Terminate the currently active chat or terminal session",
                shortcut: "KILL",
            },
            CommandAction {
                id: "open_settings",
                title: "Settings",
                subtitle: "Open General & Terminal settings (Mega Mode, themes, fonts)",
                shortcut: "⌘,",
            },
            CommandAction {
                id: "toggle_mega_mode",
                title: "Toggle Mega Mode",
                subtitle: "Enable or disable aggressive parallel agent swarming by default",
                shortcut: "MEGA",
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
        const MAX_ARTIFACT_PREVIEW_BYTES: u64 = 64 * 1024;

        self.selected_artifact_id = Some(id);
        let Some(artifact) = self.artifacts.iter().find(|a| a.id == id) else {
            self.artifact_preview_text = None;
            return;
        };
        if matches!(
            artifact.kind,
            ArtifactKind::Markdown | ArtifactKind::Diff | ArtifactKind::ReplaySeed
        ) && let Some(truncated) =
            read_bounded_preview_text(Path::new(&artifact.path), MAX_ARTIFACT_PREVIEW_BYTES, 2400)
        {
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

    // -------------------------------------------------------------------------
    // Bridge Notifications & Daemon Events
    // -------------------------------------------------------------------------

    pub fn apply_bridge_notification(&mut self, note: BridgeNotification) {
        match note {
            BridgeNotification::ConnectionChanged(connected) => {
                self.daemon_connected = connected;
                self.status_banner = if connected {
                    None
                } else {
                    Some("Connecting to xqcd daemon...".to_string())
                };
            }
            BridgeNotification::SessionsLoaded(sessions) => {
                self.sessions = sessions;
                let ws_paths: Vec<String> = self
                    .sessions
                    .iter()
                    .map(|s| s.workspace_path.clone())
                    .collect();
                for path in ws_paths {
                    self.ensure_project_registered(&path);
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
                    self.restore_composer_draft(next_id);
                    if next_id.is_none() && self.center_view == CenterView::Session {
                        self.center_view = CenterView::NewAgent;
                    }
                }
            }
            BridgeNotification::SessionLoaded(session) => {
                let id = session.id;
                let mode = session.mode;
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
                self.streaming_thought.remove(&session_id);
                self.streaming_reply.remove(&session_id);
                self.messages.insert(session_id, messages);
            }
            BridgeNotification::ScreenCaptured { session_id, bytes } => {
                self.hydrated_terminals.insert(session_id);
                if !bytes.is_empty() {
                    let (cols, rows) = self
                        .terminals
                        .get(&session_id)
                        .map(|t| (t.cols(), t.rows()))
                        .unwrap_or((96, 26));
                    self.terminals
                        .insert(session_id, TerminalPaneState::new(cols, rows));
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
                {
                    if let Some(first_id) = self.artifacts.first().map(|a| a.id) {
                        self.select_artifact(first_id);
                    } else {
                        self.selected_artifact_id = None;
                        self.artifact_preview_text = None;
                    }
                }
            }
            BridgeNotification::ProvidersLoaded(providers) => {
                self.providers = providers;
                self.auto_pick_installed_provider();
            }
            BridgeNotification::RemotesLoaded(remotes) => {
                self.remotes = remotes;
            }
            BridgeNotification::DaemonStatusLoaded(info) => {
                self.providers = info.providers;
                self.auto_pick_installed_provider();
                self.remotes = info.remotes;
            }
            BridgeNotification::GitStatusLoaded {
                workspace_path,
                status,
            } => {
                let active_ws = normalize_project_path(&self.workspace_path);
                let matches_active = workspace_path.is_empty()
                    || normalize_project_path(&workspace_path) == active_ws
                    || status
                        .repo_root
                        .as_deref()
                        .is_some_and(|root| normalize_project_path(root) == active_ws);
                if matches_active {
                    self.git_status = status;
                    if let Some((ref sel_path, sel_staged)) = self.selected_diff_file
                        && !self
                            .git_status
                            .files
                            .iter()
                            .any(|f| &f.path == sel_path && f.staged == sel_staged)
                    {
                        self.selected_diff_file = None;
                        self.git_diff = None;
                        self.diff_loading = false;
                    }
                }
            }
            BridgeNotification::GitDiffLoaded(diff) => {
                self.git_diff = Some(diff);
                self.diff_loading = false;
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
                self.status_banner = Some(format!("Swarm rollback completed ({swarm_id})"));
            }
            BridgeNotification::ErrorMessage(msg) => {
                self.diff_loading = false;
                self.status_banner = Some(format!("Daemon error: {msg}"));
            }
            BridgeNotification::Event(ev) => self.apply_daemon_event(ev),
        }
    }

    pub fn apply_daemon_event(&mut self, event: DaemonEvent) {
        match event {
            DaemonEvent::SessionCreated { session } => {
                let id = session.id;
                let mode = session.mode;
                let role = session.role;
                let parent_id = session.parent_id;
                let meeting_orch = session.meeting_orchestrator_id;
                self.upsert_session(session);
                if mode == SessionMode::Gui {
                    self.messages.entry(id).or_default();
                }
                // Auto-open an Emergency Meeting room when spawned from the currently viewed orchestrator.
                if role == SessionRole::Meeting
                    && meeting_orch.is_some()
                    && self.selected_session_id == meeting_orch
                {
                    self.select_session(id);
                } else if self.selected_session_id.is_none()
                    && parent_id.is_none()
                    && self.visible_sessions().iter().any(|s| s.id == id)
                {
                    self.select_session(id);
                }
            }
            DaemonEvent::SessionUpdated { session } => {
                if matches!(
                    session.state,
                    AgentState::Idle | AgentState::Done { .. } | AgentState::Error { .. }
                ) {
                    self.streaming_thought.remove(&session.id);
                    self.streaming_reply.remove(&session.id);
                }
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
                match message.role {
                    ChatRole::Thought => {
                        self.streaming_thought.remove(&message.session_id);
                    }
                    ChatRole::Assistant => {
                        self.streaming_reply.remove(&message.session_id);
                    }
                    _ => {}
                }
                self.add_message(message);
            }
            DaemonEvent::MessageDelta {
                session_id,
                role,
                delta,
            } => match role {
                ChatRole::Thought => {
                    self.streaming_thought
                        .entry(session_id)
                        .or_default()
                        .push_str(&delta);
                }
                ChatRole::Assistant => {
                    self.streaming_reply
                        .entry(session_id)
                        .or_default()
                        .push_str(&delta);
                }
                _ => {}
            },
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

fn normalize_project_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed == "/" {
        return "/".to_string();
    }
    trimmed.trim_end_matches('/').to_string()
}

fn is_usable_workspace_path(path: &str) -> bool {
    let trimmed = path.trim();
    !trimmed.is_empty() && trimmed != "/"
}

fn default_home_workspace() -> String {
    if let Some(home) = dirs::home_dir() {
        let s = normalize_project_path(&home.to_string_lossy());
        if is_usable_workspace_path(&s) {
            return s;
        }
    }
    if let Ok(cwd) = std::env::current_dir() {
        let s = normalize_project_path(&cwd.to_string_lossy());
        if is_usable_workspace_path(&s) {
            return s;
        }
    }
    ".".to_string()
}

fn resolve_initial_workspace(initial: &str, recent_projects: &[ProjectEntry]) -> String {
    let normalized = normalize_project_path(initial);
    if is_usable_workspace_path(&normalized) {
        return normalized;
    }
    if let Some(first) = recent_projects
        .iter()
        .map(|p| normalize_project_path(&p.path))
        .find(|p| is_usable_workspace_path(p))
    {
        return first;
    }
    default_home_workspace()
}

fn pick_preferred_installed_provider(providers: &[ProviderStatus]) -> Option<AgentKind> {
    const PREFERENCE: &[AgentKind] = &[
        AgentKind::Agy,
        AgentKind::Claude,
        AgentKind::Codex,
        AgentKind::Pi,
        AgentKind::OpenCode,
        AgentKind::Shell,
    ];
    for &agent in PREFERENCE {
        if providers.iter().any(|p| p.agent == agent && p.installed) {
            return Some(agent);
        }
    }
    providers.iter().find(|p| p.installed).map(|p| p.agent)
}

fn prev_char_boundary(s: &str, idx: usize) -> usize {
    if idx == 0 {
        return 0;
    }
    let mut i = idx.min(s.len()) - 1;
    while i > 0 && !s.is_char_boundary(i) {
        i -= 1;
    }
    i
}

fn next_char_boundary(s: &str, idx: usize) -> usize {
    if idx >= s.len() {
        return s.len();
    }
    let mut i = idx + 1;
    while i < s.len() && !s.is_char_boundary(i) {
        i += 1;
    }
    i
}

fn read_bounded_preview_text(path: &Path, max_bytes: u64, max_chars: usize) -> Option<String> {
    use std::io::Read;

    let file = std::fs::File::open(path).ok()?;
    if !file.metadata().ok()?.is_file() {
        return None;
    }
    let mut buf = Vec::new();
    file.take(max_bytes).read_to_end(&mut buf).ok()?;
    let content = String::from_utf8_lossy(&buf);
    Some(content.chars().take(max_chars).collect())
}

fn upsert_swarm(swarms: &mut Vec<SwarmRun>, swarm: SwarmRun) {
    if let Some(existing) = swarms.iter_mut().find(|s| s.id == swarm.id) {
        *existing = swarm;
    } else {
        swarms.insert(0, swarm);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use xqcode_proto::{GitFileChange, QuotaPolicy, UsageTelemetry};

    fn make_session(
        label: &str,
        workspace_path: &str,
        mode: SessionMode,
        state: AgentState,
    ) -> SessionInfo {
        let now = Utc::now();
        SessionInfo {
            id: new_id(),
            label: label.to_string(),
            workspace_path: workspace_path.to_string(),
            host: "local".to_string(),
            mode,
            agent: AgentKind::Claude,
            model: None,
            state,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            role: SessionRole::Standard,
            task_summary: None,
            meeting_orchestrator_id: None,
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(workspace_path.to_string()),
            resume_command: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[test]
    fn smart_default_workspace_never_uses_root() {
        let recent = vec![ProjectEntry::from_path("/Users/dev/project-a")];
        let state = WorkspaceState::new_with_projects("/", recent, false);
        assert_eq!(state.workspace_path, "/Users/dev/project-a");
        assert_eq!(state.projects.len(), 1);
        assert_eq!(state.right_tab, RightTab::Changes);
        assert!(state.sidebar_open);
        assert!(state.right_panel_open);
        assert!(state.sessions.is_empty());
        assert!(state.remotes.is_empty());

        let fallback = WorkspaceState::new_with_projects("", Vec::new(), false);
        assert_ne!(fallback.workspace_path, "/");
        assert!(!fallback.workspace_path.is_empty());
    }

    #[test]
    fn multi_project_management_and_persistence_work() {
        let dir = std::env::temp_dir().join(format!("xqcode-projects-test-{}", new_id()));
        let file = dir.join("projects.json");

        let mut state = WorkspaceState::new_with_projects("/tmp/alpha", Vec::new(), false);
        state.add_or_select_project("/tmp/beta/".into());
        assert_eq!(state.workspace_path, "/tmp/beta");
        assert_eq!(state.projects.len(), 2);
        assert_eq!(state.projects[0].name, "beta");

        state.toggle_project_collapsed("/tmp/beta");
        assert!(state.projects[0].collapsed);

        save_recent_projects_to(&file, &state.projects).unwrap();
        let reloaded = load_recent_projects_from(&file);
        assert_eq!(reloaded, state.projects);

        let s_alpha = make_session("a1", "/tmp/alpha", SessionMode::Gui, AgentState::Idle);
        let s_beta = make_session("b1", "/tmp/beta", SessionMode::Terminal, AgentState::Idle);
        state.upsert_session(s_alpha.clone());
        state.upsert_session(s_beta.clone());
        assert_eq!(state.sessions_for_project("/tmp/alpha").len(), 1);
        assert_eq!(state.sessions_for_project("/tmp/beta").len(), 1);

        state.remove_project("/tmp/beta");
        assert_eq!(state.workspace_path, "/tmp/alpha");
        assert_eq!(state.projects.len(), 1);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn attention_inbox_sorts_blocked_error_working_done_idle() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        state.upsert_session(make_session("idle", "/tmp/xqc", SessionMode::Gui, AgentState::Idle));
        state.upsert_session(make_session(
            "done",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Done { summary: None },
        ));
        state.upsert_session(make_session(
            "working",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Working {
                progress: Some(50),
                message: None,
            },
        ));
        state.upsert_session(make_session(
            "error",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Error {
                message: "boom".into(),
            },
        ));
        state.upsert_session(make_session(
            "blocked",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: None,
                resume_at: None,
            },
        ));

        let priorities: Vec<u8> = state
            .sessions
            .iter()
            .map(|s| s.state.inbox_priority())
            .collect();
        assert_eq!(priorities, vec![0, 1, 2, 3, 4]);
    }

    #[test]
    fn composer_cursor_editing_handles_utf8_words_and_select_all() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        state.composer_insert("hello world");
        assert_eq!(state.composer_text, "hello world");
        assert_eq!(state.composer_cursor, 11);

        state.composer_move_left();
        state.composer_move_left();
        state.composer_insert("🚀");
        assert_eq!(state.composer_text, "hello wor🚀ld");

        state.composer_backspace();
        assert_eq!(state.composer_text, "hello world");

        state.composer_move_home();
        state.composer_delete_forward();
        assert_eq!(state.composer_text, "ello world");

        state.composer_move_end();
        state.composer_delete_word_back();
        assert_eq!(state.composer_text, "ello ");

        state.composer_select_all();
        assert!(state.composer_selected_all);
        state.composer_insert("fresh");
        assert_eq!(state.composer_text, "fresh");
        assert!(!state.composer_selected_all);

        let taken = state.composer_clear();
        assert_eq!(taken, "fresh");
        assert!(state.composer_text.is_empty());
        assert_eq!(state.composer_cursor, 0);
    }

    #[test]
    fn streaming_deltas_git_diff_and_provider_auto_selection_work() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let sess = make_session(
            "chat",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Working {
                progress: None,
                message: None,
            },
        );
        let sid = sess.id;
        state.upsert_session(sess.clone());

        // Auto-pick prefers Claude over Shell when Agy is not installed.
        state.apply_bridge_notification(BridgeNotification::ProvidersLoaded(vec![
            ProviderStatus {
                agent: AgentKind::Shell,
                binary_name: "sh".into(),
                installed: true,
                binary_path: Some("/bin/sh".into()),
                version: None,
            },
            ProviderStatus {
                agent: AgentKind::Agy,
                binary_name: "agy".into(),
                installed: false,
                binary_path: None,
                version: None,
            },
            ProviderStatus {
                agent: AgentKind::Claude,
                binary_name: "claude".into(),
                installed: true,
                binary_path: Some("/usr/local/bin/claude".into()),
                version: Some("1.0".into()),
            },
        ]));
        assert_eq!(state.selected_provider, AgentKind::Claude);

        // ProvidersLoaded replaces unconditionally even when empty.
        state.apply_bridge_notification(BridgeNotification::ProvidersLoaded(Vec::new()));
        assert!(state.providers.is_empty());

        // MessageDelta accumulates thought and reply buffers, cleared on ChatMessageAdded.
        state.apply_daemon_event(DaemonEvent::MessageDelta {
            session_id: sid,
            role: ChatRole::Thought,
            delta: "step 1 ".into(),
        });
        state.apply_daemon_event(DaemonEvent::MessageDelta {
            session_id: sid,
            role: ChatRole::Thought,
            delta: "step 2".into(),
        });
        state.apply_daemon_event(DaemonEvent::MessageDelta {
            session_id: sid,
            role: ChatRole::Assistant,
            delta: "Answer".into(),
        });
        assert_eq!(state.streaming_thought.get(&sid).unwrap(), "step 1 step 2");
        assert_eq!(state.streaming_reply.get(&sid).unwrap(), "Answer");

        state.apply_daemon_event(DaemonEvent::ChatMessageAdded {
            message: ChatMessage {
                id: new_id(),
                session_id: sid,
                role: ChatRole::Thought,
                content: "step 1 step 2".into(),
                tool_name: None,
                metadata: None,
                created_at: Utc::now(),
            },
        });
        assert!(!state.streaming_thought.contains_key(&sid));
        assert!(state.streaming_reply.contains_key(&sid));

        // Transitioning session to Idle clears remaining streaming buffers.
        let mut finished = sess;
        finished.state = AgentState::Idle;
        state.apply_daemon_event(DaemonEvent::SessionUpdated { session: finished });
        assert!(!state.streaming_reply.contains_key(&sid));

        // Git status and diff loading.
        state.select_diff_file("src/main.rs".into(), false);
        assert!(state.diff_loading);
        state.apply_bridge_notification(BridgeNotification::GitStatusLoaded {
            workspace_path: "/tmp/xqc".into(),
            status: GitStatusSnapshot {
                is_git_repo: true,
                repo_root: Some("/tmp/xqc".into()),
                branch: Some("main".into()),
                ahead: 0,
                behind: 0,
                total_additions: 4,
                total_deletions: 1,
                files: vec![GitFileChange {
                    path: "src/main.rs".into(),
                    status: "M".into(),
                    staged: false,
                    additions: 4,
                    deletions: 1,
                }],
            },
        });
        assert!(state.git_status.is_git_repo);
        assert_eq!(state.git_status.files.len(), 1);

        state.apply_bridge_notification(BridgeNotification::GitDiffLoaded(GitDiffResult {
            file_path: Some("src/main.rs".into()),
            staged: false,
            diff: "+hello\n".into(),
            truncated: false,
        }));
        assert!(!state.diff_loading);
        assert_eq!(state.git_diff.as_ref().unwrap().diff, "+hello\n");

        // Collapsible tool groups toggle cleanly.
        let gid = new_id();
        assert!(!state.is_tool_group_expanded(gid));
        state.toggle_tool_group(gid);
        assert!(state.is_tool_group_expanded(gid));
        state.toggle_tool_group(gid);
        assert!(!state.is_tool_group_expanded(gid));

        // ArtifactsLoaded empty clears preview text properly.
        state.artifact_preview_text = Some("stale".into());
        state.apply_bridge_notification(BridgeNotification::ArtifactsLoaded(Vec::new()));
        assert!(state.selected_artifact_id.is_none());
        assert!(state.artifact_preview_text.is_none());
    }

    #[test]
    fn fuzzy_command_palette_filters_real_commands() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        state.open_command_palette();
        state.command_palette_query = "git".to_string();
        let matches = state.filtered_commands();
        assert!(matches.iter().any(|c| c.id == "refresh_git"));

        state.command_palette_query = "term".to_string();
        let matches = state.filtered_commands();
        assert!(matches.iter().any(|c| c.id == "new_term"));
    }

    #[test]
    fn switching_sessions_preserves_composer_drafts_and_isolates_messages() {
        let mut state = WorkspaceState::new_with_projects("/projects/xqc", Vec::new(), false);
        let s1 = make_session("s1", "/projects/xqc", SessionMode::Gui, AgentState::Idle);
        let s2 = make_session("s2", "/projects/xqc", SessionMode::Gui, AgentState::Idle);
        state.upsert_session(s1.clone());
        state.upsert_session(s2.clone());
        state.select_session(s1.id);

        state.add_message(ChatMessage {
            id: new_id(),
            session_id: s1.id,
            role: ChatRole::User,
            content: "msg only in s1".to_string(),
            tool_name: None,
            metadata: None,
            created_at: Utc::now(),
        });
        state.composer_insert("draft for session one");

        state.select_session(s2.id);
        assert_eq!(state.composer_text, "");
        assert_eq!(state.composer_cursor, 0);
        assert_eq!(state.messages.get(&s2.id).map(Vec::len), None);
        state.composer_insert("draft for session two");

        state.select_session(s1.id);
        assert_eq!(state.composer_text, "draft for session one");
        assert_eq!(state.composer_cursor, "draft for session one".len());
        assert_eq!(state.messages.get(&s1.id).map(Vec::len), Some(1));
        assert_eq!(state.messages.get(&s2.id).map(Vec::len), None);

        state.select_session(s2.id);
        assert_eq!(state.composer_text, "draft for session two");
        assert_eq!(state.composer_cursor, "draft for session two".len());
    }

    #[test]
    fn screen_captured_hydrates_terminal_and_updates_osc_title() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let live_session = make_session(
            "shell-term",
            "/tmp/live-repo",
            SessionMode::Terminal,
            AgentState::Idle,
        );
        let live_id = live_session.id;

        state.apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![live_session]));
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

    #[test]
    fn osc_cwd_changed_only_accepts_existing_directories() {
        let dir = std::env::temp_dir().join(format!("xqcode-osc-cwd-test-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let regular_file = dir.join("not_a_dir.txt");
        std::fs::write(&regular_file, "hi").unwrap();

        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let sess = make_session("term", "/tmp/xqc", SessionMode::Terminal, AgentState::Idle);
        let sid = sess.id;
        state.upsert_session(sess);

        // Non-existent path via OSC 7 must be ignored.
        let bogus_osc = b"\x1b]7;file://localhost/nonexistent/xqcode-bogus-dir-999\x07";
        state.feed_terminal_bytes(sid, bogus_osc);
        assert_eq!(
            state.sessions[0].cwd.as_deref(),
            Some("/tmp/xqc"),
            "non-existent OSC 7 cwd must be rejected"
        );

        // Regular file via OSC 7 must be ignored.
        let file_osc = format!("\x1b]7;file://localhost{}\x07", regular_file.display());
        state.feed_terminal_bytes(sid, file_osc.as_bytes());
        assert_eq!(
            state.sessions[0].cwd.as_deref(),
            Some("/tmp/xqc"),
            "regular file OSC 7 cwd must be rejected"
        );

        // Existing directory via OSC 7 is accepted.
        let dir_osc = format!("\x1b]7;file://localhost{}\x07", dir.display());
        state.feed_terminal_bytes(sid, dir_osc.as_bytes());
        assert_eq!(
            state.sessions[0].cwd.as_deref(),
            Some(dir.to_string_lossy().as_ref())
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn select_artifact_caps_preview_reads() {
        let dir = std::env::temp_dir().join(format!("xqcode-artifact-cap-test-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let large_md = dir.join("large.md");
        // Write 128 KiB (> 64 KiB cap).
        let payload = "A".repeat(128 * 1024);
        std::fs::write(&large_md, &payload).unwrap();

        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let art_id = new_id();
        state.artifacts.push(ArtifactRef {
            id: art_id,
            session_id: None,
            kind: ArtifactKind::Markdown,
            title: "Large Report".into(),
            path: large_md.to_string_lossy().into_owned(),
            preview_url: None,
            created_at: Utc::now(),
        });

        state.select_artifact(art_id);
        let preview = state
            .artifact_preview_text
            .as_deref()
            .expect("expected bounded preview");
        assert_eq!(preview.len(), 2400);
        assert!(preview.chars().all(|c| c == 'A'));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn general_prefs_default_mega_mode_is_true_and_toggles() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        assert!(state.general_prefs.mega_mode);
        assert!(!state.toggle_mega_mode());
        assert!(!state.general_prefs.mega_mode);
        assert!(state.toggle_mega_mode());
        assert!(state.general_prefs.mega_mode);
    }

    #[test]
    fn model_catalog_and_resolve_model_arg_handle_providers_and_effort() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        assert_eq!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.selected_model_id, "gemini-4-neon");
        assert_eq!(state.selected_effort, EffortLevel::High);
        assert_eq!(
            state.selected_model_option().map(|m| m.label.as_str()),
            Some("Gemini 4 Neon")
        );
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-high")
        );

        state.set_effort(EffortLevel::Low);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-low")
        );

        state.set_effort(EffortLevel::Medium);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-medium")
        );

        state.set_effort(EffortLevel::XHigh);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-xhigh")
        );

        state.set_effort(EffortLevel::Max);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon::max")
        );

        // Selecting a model updates provider, model id, and closes the menu.
        state.model_menu_open = true;
        state.select_model(AgentKind::Claude, "claude-opus-5-5".into());
        assert!(!state.model_menu_open);
        assert_eq!(state.selected_provider, AgentKind::Claude);
        assert_eq!(state.resolve_model_arg().as_deref(), Some("claude-opus-5-5"));

        state.select_model(AgentKind::Codex, "gpt-6.3".into());
        assert_eq!(state.resolve_model_arg().as_deref(), Some("gpt-6.3"));

        // Pi & OpenCode default models return None (no explicit --model default flag).
        state.select_model(AgentKind::Pi, "default".into());
        assert_eq!(state.resolve_model_arg(), None);
        state.select_model(AgentKind::OpenCode, "default".into());
        assert_eq!(state.resolve_model_arg(), None);

        // Shell has no model catalog entry.
        state.set_provider(AgentKind::Shell);
        assert_eq!(state.selected_model_option(), None);
        assert_eq!(state.resolve_model_arg(), None);

        assert_eq!(EffortLevel::all().len(), 5);
        assert_eq!(EffortLevel::XHigh.slug(), "xhigh");
        assert_eq!(EffortLevel::Max.label(), "Max");
    }

    #[test]
    fn center_view_transitions_between_new_agent_session_and_settings() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        assert_eq!(state.center_view, CenterView::NewAgent);
        assert_eq!(state.settings_tab, SettingsTab::General);
        assert_eq!(state.new_agent_project.as_deref(), Some("/tmp/xqc"));

        // Opening and closing settings without a session returns to NewAgent.
        state.open_settings(SettingsTab::Terminal);
        assert_eq!(state.center_view, CenterView::Settings);
        assert_eq!(state.settings_tab, SettingsTab::Terminal);
        state.close_settings();
        assert_eq!(state.center_view, CenterView::NewAgent);

        // Selecting a session switches to CenterView::Session.
        let s1 = make_session("s1", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let s1_id = s1.id;
        state.upsert_session(s1);
        state.select_session(s1_id);
        assert_eq!(state.center_view, CenterView::Session);
        assert_eq!(state.selected_session_id, Some(s1_id));

        // Closing settings with an active session returns to CenterView::Session.
        state.open_settings(SettingsTab::General);
        assert_eq!(state.center_view, CenterView::Settings);
        state.close_settings();
        assert_eq!(state.center_view, CenterView::Session);

        // Opening New Agent clears selected session and allows "No project" (None).
        state.open_new_agent(None, SessionMode::Terminal);
        assert_eq!(state.center_view, CenterView::NewAgent);
        assert_eq!(state.selected_session_id, None);
        assert_eq!(state.new_session_mode, SessionMode::Terminal);
        assert_eq!(state.new_agent_project, None);
        assert!(!state.resolved_new_agent_workspace().is_empty());

        // Removing the last selected session returns to NewAgent.
        state.select_session(s1_id);
        assert_eq!(state.center_view, CenterView::Session);
        state.remove_session(s1_id);
        assert_eq!(state.selected_session_id, None);
        assert_eq!(state.center_view, CenterView::NewAgent);
    }

    #[test]
    fn sidebar_context_menu_and_popovers_open_and_close_cleanly() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let sid = new_id();
        state.model_menu_open = true;
        state.project_menu_open = true;

        state.open_context_menu(120.5, 240.0, ContextMenuTarget::Thread(sid));
        assert!(!state.model_menu_open);
        assert!(!state.project_menu_open);
        assert_eq!(
            state.context_menu,
            Some(SidebarContextMenu {
                x: 120.5,
                y: 240.0,
                target: ContextMenuTarget::Thread(sid),
            })
        );

        state.open_context_menu(10.0, 20.0, ContextMenuTarget::Project("/tmp/xqc".into()));
        assert_eq!(
            state.context_menu,
            Some(SidebarContextMenu {
                x: 10.0,
                y: 20.0,
                target: ContextMenuTarget::Project("/tmp/xqc".into()),
            })
        );

        state.model_menu_open = true;
        state.project_menu_open = true;
        state.close_popovers();
        assert!(!state.model_menu_open);
        assert!(!state.project_menu_open);
        assert!(state.context_menu.is_none());
    }

    #[test]
    fn command_palette_includes_settings_and_mega_mode_commands() {
        let commands = WorkspaceState::all_commands();
        let settings = commands
            .iter()
            .find(|c| c.id == "open_settings")
            .expect("open_settings command present");
        assert_eq!(settings.title, "Settings");
        assert_eq!(settings.shortcut, "⌘,");

        let mega = commands
            .iter()
            .find(|c| c.id == "toggle_mega_mode")
            .expect("toggle_mega_mode command present");
        assert_eq!(mega.title, "Toggle Mega Mode");
        assert_eq!(mega.shortcut, "MEGA");
    }
}
