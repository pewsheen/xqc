use crate::daemon_bridge::BridgeNotification;
use crate::terminal::TerminalPaneState;
use crate::theme::{
    self, AppPreferences, GeneralPreferences, ModelGroupBy, ModelPreferences, ProjectGroup,
    TerminalPreferences, ThreadGroup,
};
use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::{Path, PathBuf};
use uuid::Uuid;
use xqcode_core::{
    HubSyncReport, SkillEntry, discover_skills, format_attachment_size, is_raster_image_mime,
    sync_workspace_hub, validate_attachment_count,
};
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, ArtifactRef, AttachmentInput, AttachmentKind, BlockedKind,
    ChatAttachment, ChatMessage, ChatRole, DaemonEvent, GitDiffResult, GitStatusSnapshot,
    MAX_ATTACHMENT_BYTES, MAX_MESSAGE_ATTACHMENTS_BYTES, MemoryEntry, ModelPolicyConfig,
    OneForAllConfig, OscEvent, PairedDevice, PairingTicket, PendingInteraction, ProjectRecord,
    ProviderStatus, ProviderUsageLimitsConfig, ProviderUsageSnapshot, RemoteHostConfig,
    RemoteTransport, SessionId, SessionInfo, SessionMode, SessionRole, SwarmRun,
    VoiceCaptureStatus, new_id,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftAttachment {
    pub id: Uuid,
    pub name: String,
    pub path: PathBuf,
    pub mime_type: String,
    pub kind: AttachmentKind,
    pub size_bytes: u64,
    /// True only for desktop-created clipboard staging files under `~/.xqcode/staging`
    /// that should be deleted when removed/sent. NEVER delete user's original files!
    pub is_staged_temp: bool,
}

impl DraftAttachment {
    pub fn is_raster_image(&self) -> bool {
        self.kind == AttachmentKind::Image && is_raster_image_mime(&self.mime_type)
    }

    pub fn to_attachment_input(&self) -> AttachmentInput {
        AttachmentInput::LocalPath {
            path: self.path.to_string_lossy().into_owned(),
            name: Some(self.name.clone()),
            mime_type: Some(self.mime_type.clone()),
        }
    }
}

fn cleanup_temp_draft_attachments(attachments: Vec<DraftAttachment>) {
    for att in attachments {
        if att.is_staged_temp {
            let _ = std::fs::remove_file(&att.path);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectEntry {
    pub path: String,
    pub name: String,
    #[serde(default)]
    pub collapsed: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub goal: Option<String>,
    #[serde(default)]
    pub verification_status: xqcode_proto::VerificationStatus,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub verification_checks: Vec<xqcode_proto::VerificationCheck>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_verified_at: Option<chrono::DateTime<chrono::Utc>>,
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
            goal: None,
            verification_status: xqcode_proto::VerificationStatus::Unverified,
            verification_checks: Vec::new(),
            last_verified_at: None,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CenterView {
    NewAgent,
    Session,
    Settings,
}

pub const MIN_SPLIT_RATIO: f32 = 0.15;
pub const MAX_SPLIT_RATIO: f32 = 0.85;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SplitAxis {
    /// Side-by-side left | right (`flex_row`)
    Horizontal,
    /// Stacked top / bottom (`flex_col`)
    Vertical,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SplitResizeDrag {
    pub split_id: PaneId,
    pub axis: SplitAxis,
    pub container_origin: f32,
    pub container_extent: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PaneId(pub Uuid);

impl PaneId {
    pub fn new() -> Self {
        Self(Uuid::new_v4())
    }

    pub fn as_u64(self) -> u64 {
        let (hi, lo) = self.0.as_u64_pair();
        hi ^ lo
    }
}

impl Default for PaneId {
    fn default() -> Self {
        Self::new()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PaneView {
    Session(SessionId),
    NewAgent,
}

#[derive(Debug, Clone)]
pub struct NewAgentPaneState {
    pub mode: SessionMode,
    pub launch_as_orchestrator: bool,
    pub project: Option<String>,
    pub provider: AgentKind,
    pub model_id: String,
    pub effort: EffortLevel,
    pub composer_text: String,
    pub composer_attachments: Vec<DraftAttachment>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum SplitNode {
    Leaf {
        id: PaneId,
        session_id: Option<SessionId>,
        show_new_agent: bool,
    },
    Split {
        id: PaneId,
        axis: SplitAxis,
        ratio: f32,
        first: Box<SplitNode>,
        second: Box<SplitNode>,
    },
}

impl SplitNode {
    pub fn leaf(id: PaneId, session_id: Option<SessionId>) -> Self {
        Self::Leaf {
            id,
            session_id,
            show_new_agent: session_id.is_none(),
        }
    }

    pub fn leaf_count(&self) -> usize {
        match self {
            Self::Leaf { .. } => 1,
            Self::Split { first, second, .. } => first.leaf_count() + second.leaf_count(),
        }
    }

    pub fn leaf_ids(&self, out: &mut Vec<PaneId>) {
        match self {
            Self::Leaf { id, .. } => out.push(*id),
            Self::Split { first, second, .. } => {
                first.leaf_ids(out);
                second.leaf_ids(out);
            }
        }
    }

    pub fn leaves_with_sessions(&self, out: &mut Vec<(PaneId, Option<SessionId>, bool)>) {
        match self {
            Self::Leaf {
                id,
                session_id,
                show_new_agent,
            } => out.push((*id, *session_id, *show_new_agent)),
            Self::Split { first, second, .. } => {
                first.leaves_with_sessions(out);
                second.leaves_with_sessions(out);
            }
        }
    }

    pub fn find_leaf(&self, target: PaneId) -> Option<(Option<SessionId>, bool)> {
        match self {
            Self::Leaf {
                id,
                session_id,
                show_new_agent,
            } if *id == target => Some((*session_id, *show_new_agent)),
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => {
                first.find_leaf(target).or_else(|| second.find_leaf(target))
            }
        }
    }

    pub fn find_leaf_mut(&mut self, target: PaneId) -> Option<(&mut Option<SessionId>, &mut bool)> {
        match self {
            Self::Leaf {
                id,
                session_id,
                show_new_agent,
            } if *id == target => Some((session_id, show_new_agent)),
            Self::Leaf { .. } => None,
            Self::Split { first, second, .. } => first
                .find_leaf_mut(target)
                .or_else(|| second.find_leaf_mut(target)),
        }
    }

    pub fn split_leaf(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        new_leaf_id: PaneId,
        session_id: Option<SessionId>,
    ) -> bool {
        match self {
            Self::Leaf { id, .. } if *id == target => {
                let placeholder = Self::Leaf {
                    id: PaneId::new(),
                    session_id: None,
                    show_new_agent: true,
                };
                let old_leaf = std::mem::replace(self, placeholder);
                *self = Self::Split {
                    id: PaneId::new(),
                    axis,
                    ratio: 0.5,
                    first: Box::new(old_leaf),
                    second: Box::new(Self::leaf(new_leaf_id, session_id)),
                };
                true
            }
            Self::Leaf { .. } => false,
            Self::Split { first, second, .. } => {
                first.split_leaf(target, axis, new_leaf_id, session_id)
                    || second.split_leaf(target, axis, new_leaf_id, session_id)
            }
        }
    }

    pub fn remove_leaf(self, target: PaneId) -> (Option<Self>, bool) {
        match self {
            Self::Leaf { id, .. } if id == target => (None, true),
            leaf @ Self::Leaf { .. } => (Some(leaf), false),
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let (new_first, removed_first) = first.remove_leaf(target);
                if removed_first {
                    return match new_first {
                        None => (Some(*second), true),
                        Some(f) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first: Box::new(f),
                                second,
                            }),
                            true,
                        ),
                    };
                }
                let first_restored = new_first.expect("unchanged first branch must exist");
                let (new_second, removed_second) = second.remove_leaf(target);
                if removed_second {
                    return match new_second {
                        None => (Some(first_restored), true),
                        Some(s) => (
                            Some(Self::Split {
                                id,
                                axis,
                                ratio,
                                first: Box::new(first_restored),
                                second: Box::new(s),
                            }),
                            true,
                        ),
                    };
                }
                let second_restored = new_second.expect("unchanged second branch must exist");
                (
                    Some(Self::Split {
                        id,
                        axis,
                        ratio,
                        first: Box::new(first_restored),
                        second: Box::new(second_restored),
                    }),
                    false,
                )
            }
        }
    }

    pub fn pane_fraction(&self, target: PaneId, w: f32, h: f32) -> Option<(f32, f32)> {
        match self {
            Self::Leaf { id, .. } if *id == target => Some((w, h)),
            Self::Leaf { .. } => None,
            Self::Split {
                axis,
                ratio,
                first,
                second,
                ..
            } => {
                let r = ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                let (first_box, second_box) = match axis {
                    SplitAxis::Horizontal => ((w * r, h), (w * (1.0 - r), h)),
                    SplitAxis::Vertical => ((w, h * r), (w, h * (1.0 - r))),
                };
                first
                    .pane_fraction(target, first_box.0, first_box.1)
                    .or_else(|| second.pane_fraction(target, second_box.0, second_box.1))
            }
        }
    }

    pub fn split_ids(&self, out: &mut Vec<PaneId>) {
        if let Self::Split {
            id, first, second, ..
        } = self
        {
            out.push(*id);
            first.split_ids(out);
            second.split_ids(out);
        }
    }

    pub fn split_ratios(&self, out: &mut Vec<(PaneId, f32)>) {
        if let Self::Split {
            id,
            ratio,
            first,
            second,
            ..
        } = self
        {
            out.push((*id, *ratio));
            first.split_ratios(out);
            second.split_ratios(out);
        }
    }

    pub fn set_ratio(&mut self, split_id: PaneId, new_ratio: f32) -> bool {
        if !new_ratio.is_finite() {
            return false;
        }
        match self {
            Self::Leaf { .. } => false,
            Self::Split {
                id,
                ratio,
                first,
                second,
                ..
            } => {
                if *id == split_id {
                    *ratio = new_ratio.clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
                    true
                } else {
                    first.set_ratio(split_id, new_ratio) || second.set_ratio(split_id, new_ratio)
                }
            }
        }
    }

    pub fn equalize(&mut self) {
        if let Self::Split {
            ratio,
            first,
            second,
            ..
        } = self
        {
            *ratio = 0.5;
            first.equalize();
            second.equalize();
        }
    }

    pub fn contains_leaf(&self, target: PaneId) -> bool {
        self.find_leaf(target).is_some()
    }

    /// Finds the innermost enclosing `Split` ancestor of `target_leaf` matching `desired_axis`.
    pub fn find_enclosing_split(
        &self,
        target_leaf: PaneId,
        desired_axis: SplitAxis,
    ) -> Option<(PaneId, f32)> {
        match self {
            Self::Leaf { .. } => None,
            Self::Split {
                id,
                axis,
                ratio,
                first,
                second,
            } => {
                let deeper = if first.contains_leaf(target_leaf) {
                    first.find_enclosing_split(target_leaf, desired_axis)
                } else if second.contains_leaf(target_leaf) {
                    second.find_enclosing_split(target_leaf, desired_axis)
                } else {
                    return None;
                };
                if deeper.is_some() {
                    return deeper;
                }
                if *axis == desired_axis {
                    Some((*id, *ratio))
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SettingsTab {
    General,
    Models,
    Usage,
    Terminal,
    Remote,
}

impl SettingsTab {
    pub fn all() -> &'static [Self] {
        &[
            Self::General,
            Self::Models,
            Self::Usage,
            Self::Terminal,
            Self::Remote,
        ]
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::General => "General",
            Self::Models => "Models",
            Self::Usage => "Usage Limits",
            Self::Terminal => "Terminal",
            Self::Remote => "Remote & Pairing",
        }
    }
}

pub fn model_provider_group_label(provider: AgentKind) -> &'static str {
    match provider {
        AgentKind::Codex => "OpenAI",
        AgentKind::Claude => "Claude",
        AgentKind::Agy => "Antigravity",
        AgentKind::Pi => "Pi",
        AgentKind::OpenCode => "OpenCode",
        AgentKind::Shell => "Shell",
        AgentKind::Mock => "Mock",
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum EffortLevel {
    Low,
    Medium,
    High,
    XHigh,
    Max,
}

impl EffortLevel {
    pub fn all() -> &'static [Self] {
        &[Self::Low, Self::Medium, Self::High, Self::XHigh, Self::Max]
    }

    pub fn clamp_to(self, allowed: &[Self]) -> Option<Self> {
        if allowed.is_empty() {
            return None;
        }
        if allowed.contains(&self) {
            return Some(self);
        }
        allowed
            .iter()
            .copied()
            .filter(|lvl| *lvl <= self)
            .max()
            .or_else(|| allowed.iter().copied().min())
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

    pub fn from_slug(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "low" => Some(Self::Low),
            "medium" | "med" => Some(Self::Medium),
            "high" => Some(Self::High),
            "xhigh" | "extra_high" | "extra-high" => Some(Self::XHigh),
            "max" => Some(Self::Max),
            _ => None,
        }
    }
}

/// Splits a raw model identifier like `"gemini-4-neon::max"` or `"gemini-4-neon-high"` into
/// `(base_model_id, parsed_effort)`.
pub fn parse_model_and_effort(raw: &str) -> (&str, Option<EffortLevel>) {
    let trimmed = raw.trim();
    if let Some((base, suffix)) = trimmed.rsplit_once("::")
        && !base.is_empty()
        && let Some(effort) = EffortLevel::from_slug(suffix)
    {
        return (base, Some(effort));
    }
    const DASH_SUFFIXES: &[(&str, EffortLevel)] = &[
        ("-xhigh", EffortLevel::XHigh),
        ("-medium", EffortLevel::Medium),
        ("-high", EffortLevel::High),
        ("-low", EffortLevel::Low),
        ("-max", EffortLevel::Max),
    ];
    let lower = trimmed.to_ascii_lowercase();
    for &(suffix, effort) in DASH_SUFFIXES {
        if lower.ends_with(suffix) && trimmed.len() > suffix.len() {
            let base = &trimmed[..trimmed.len() - suffix.len()];
            return (base, Some(effort));
        }
    }
    (trimmed, None)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelOption {
    pub id: String,
    pub label: String,
    pub provider: AgentKind,
    pub supports_effort: bool,
    pub effort_levels: Vec<EffortLevel>,
}

impl ModelOption {
    pub fn available_efforts(&self) -> &[EffortLevel] {
        if !self.supports_effort {
            &[]
        } else if !self.effort_levels.is_empty() {
            &self.effort_levels
        } else if self.provider == AgentKind::Agy {
            // Never fabricate an unadvertised `Max` effort for Agy (for example if an older
            // `xqcd` daemon omitted `effort_levels` from `list_providers`).
            &[
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ]
        } else {
            EffortLevel::all()
        }
    }
}

fn format_agy_model_arg(model: &ModelOption, preferred_effort: EffortLevel) -> String {
    match preferred_effort.clamp_to(model.available_efforts()) {
        Some(
            effort @ (EffortLevel::Low
            | EffortLevel::Medium
            | EffortLevel::High
            | EffortLevel::XHigh),
        ) => format!("{}-{}", model.id, effort.slug()),
        Some(EffortLevel::Max) => format!("{}::max", model.id),
        None => model.id.clone(),
    }
}

fn parse_effort_levels(slugs: &[String]) -> Vec<EffortLevel> {
    let mut parsed: Vec<EffortLevel> = Vec::new();
    for slug in slugs {
        if let Some(level) = EffortLevel::from_slug(slug)
            && !parsed.contains(&level)
        {
            parsed.push(level);
        }
    }
    parsed.sort();
    parsed
}

pub fn default_model_catalog() -> Vec<ModelOption> {
    vec![
        ModelOption {
            id: "gemini-4-neon".into(),
            label: "Gemini 4 Neon".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ],
        },
        ModelOption {
            id: "gemini-4-carbon".into(),
            label: "Gemini 4 Carbon".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High],
        },
        ModelOption {
            id: "gemini-4-hydrogen".into(),
            label: "Gemini 4 Hydrogen".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ],
        },
        ModelOption {
            id: "gemini-helium".into(),
            label: "Gemini Helium".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ],
        },
        ModelOption {
            id: "gemini-pro-orchestrator-neon".into(),
            label: "Orchestrator (Neon)".into(),
            provider: AgentKind::Agy,
            supports_effort: false,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High],
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            provider: AgentKind::Agy,
            supports_effort: true,
            effort_levels: vec![EffortLevel::Low, EffortLevel::Medium, EffortLevel::High],
        },
        ModelOption {
            id: "claude-opus-5-5".into(),
            label: "Claude Opus 5.5".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "claude-sonnet-5-5".into(),
            label: "Claude Sonnet 5.5".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "claude-opus-4-6".into(),
            label: "Claude Opus 4.6".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "claude-sonnet-4-6".into(),
            label: "Claude Sonnet 4.6".into(),
            provider: AgentKind::Claude,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "gpt-6.3".into(),
            label: "GPT-6.3".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "gpt-5.4".into(),
            label: "GPT-5.4".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "gpt-5.3-codex".into(),
            label: "GPT-5.3-Codex".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "o3".into(),
            label: "o3".into(),
            provider: AgentKind::Codex,
            supports_effort: true,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "default".into(),
            label: "Pi Default".into(),
            provider: AgentKind::Pi,
            supports_effort: false,
            effort_levels: Vec::new(),
        },
        ModelOption {
            id: "default".into(),
            label: "OpenCode Default".into(),
            provider: AgentKind::OpenCode,
            supports_effort: false,
            effort_levels: Vec::new(),
        },
    ]
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelEffortSubmenu {
    pub row_key: String,
    pub provider: AgentKind,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuTarget {
    Thread(SessionId),
    HeaderActions(SessionId),
    MultiThreads(Vec<SessionId>),
    ThreadGroup(String),
    Project(String),
    MultiProjects(Vec<String>),
    ProjectGroup(String),
    Terminal(SessionId),
    Composer,
    ChatMessage(String),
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
    pub daemon_protocol_version: Option<u32>,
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
    pub expanded_tool_steps: HashSet<Uuid>,
    pub pending_interactions: HashMap<SessionId, PendingInteraction>,
    pub plan_expanded_overrides: HashMap<SessionId, bool>,
    pub interaction_text_drafts: HashMap<SessionId, String>,
    pub active_interaction_input: Option<SessionId>,
    pub terminals: HashMap<SessionId, TerminalPaneState>,
    pub composer_drafts: HashMap<SessionId, String>,
    pub composer_attachments: Vec<DraftAttachment>,
    pub composer_attachment_drafts: HashMap<SessionId, Vec<DraftAttachment>>,
    pub composer_attachment_error: Option<String>,
    pub composer_file_drag_over: bool,
    pub image_lightbox: Option<ChatAttachment>,
    pub hydrated_terminals: HashSet<SessionId>,
    pub terminal_prefs: TerminalPreferences,
    pub general_prefs: GeneralPreferences,
    pub model_prefs: ModelPreferences,
    pub one_for_all: OneForAllConfig,
    pub usage_limits: ProviderUsageLimitsConfig,
    pub usage_snapshots: Vec<ProviderUsageSnapshot>,
    pub usage_refreshing: bool,
    pub shared_memories: Vec<MemoryEntry>,
    pub center_view: CenterView,
    pub split_root: SplitNode,
    pub focused_pane_id: PaneId,
    pub new_agent_panes: HashMap<PaneId, NewAgentPaneState>,
    pub settings_tab: SettingsTab,
    pub models: Vec<ModelOption>,
    pub selected_model_id: String,
    pub selected_effort: EffortLevel,
    pub model_menu_open: bool,
    pub model_effort_submenu: Option<ModelEffortSubmenu>,
    pub project_menu_open: bool,
    pub usage_popover_open: bool,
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
    pub composer_selection: Range<usize>,
    pub composer_selection_reversed: bool,
    pub composer_marked_range: Option<Range<usize>>,
    pub composer_undo_stack: Vec<(String, Range<usize>, bool)>,
    pub composer_redo_stack: Vec<(String, Range<usize>, bool)>,
    pub composer_selecting: bool,
    pub composer_scroll_y: f32,
    pub composer_preferred_x: Option<f32>,
    pub sidebar_open: bool,
    pub right_panel_open: bool,
    pub command_palette_open: bool,
    pub command_palette_query: String,
    pub command_palette_selected: usize,
    pub right_tab: RightTab,
    pub status_banner: Option<String>,
    pub pairing_ticket: Option<PairingTicket>,
    pub paired_devices: Vec<PairedDevice>,
    pub voice_status: VoiceCaptureStatus,
    pub renaming_session_id: Option<SessionId>,
    pub renaming_group_id: Option<String>,
    pub rename_draft: String,
    pub thread_order: Vec<SessionId>,
    pub thread_groups: Vec<ThreadGroup>,
    pub project_groups: Vec<ProjectGroup>,
    pub multi_selected_sessions: HashSet<SessionId>,
    pub last_clicked_session_id: Option<SessionId>,
    pub multi_selected_projects: HashSet<String>,
    pub last_clicked_project_path: Option<String>,
    last_voice_transcript: Option<(String, DateTime<Utc>)>,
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
        state.model_prefs = prefs.models;
        state.thread_order = prefs
            .thread_order
            .iter()
            .filter_map(|raw| Uuid::parse_str(raw).ok())
            .collect();
        state.thread_groups = prefs.thread_groups;
        state.project_groups = prefs.project_groups;
        if state.is_model_hidden(state.selected_provider, &state.selected_model_id)
            && let Some((next_provider, next_id)) = state
                .visible_models()
                .first()
                .map(|m| (m.provider, m.id.clone()))
        {
            state.selected_provider = next_provider;
            state.selected_model_id = next_id;
        }
        state
    }

    pub fn new_with_projects(
        workspace_path: impl Into<String>,
        recent_projects: Vec<ProjectEntry>,
        persist_projects: bool,
    ) -> Self {
        let resolved_workspace =
            resolve_initial_workspace(&workspace_path.into(), &recent_projects);
        let mut projects = recent_projects;
        if is_usable_workspace_path(&resolved_workspace)
            && !projects
                .iter()
                .any(|p| normalize_project_path(&p.path) == resolved_workspace)
        {
            projects.insert(0, ProjectEntry::from_path(resolved_workspace.clone()));
        }

        // Skills are hydrated asynchronously via `xqcd`'s `ListSkills` RPC (`SkillsLoaded`)
        // so cold startup never blocks the macOS main UI thread on filesystem/TCC scans.
        let skills = Vec::new();
        let initial_new_agent_project = Some(resolved_workspace.clone());
        let initial_pane_id = PaneId::new();
        let mut new_agent_panes = HashMap::new();
        new_agent_panes.insert(
            initial_pane_id,
            NewAgentPaneState {
                mode: SessionMode::Gui,
                launch_as_orchestrator: false,
                project: initial_new_agent_project.clone(),
                provider: AgentKind::Agy,
                model_id: "gemini-4-neon".to_string(),
                effort: EffortLevel::High,
                composer_text: String::new(),
                composer_attachments: Vec::new(),
            },
        );

        Self {
            workspace_path: resolved_workspace,
            projects,
            daemon_connected: false,
            daemon_protocol_version: None,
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
            expanded_tool_steps: HashSet::new(),
            pending_interactions: HashMap::new(),
            plan_expanded_overrides: HashMap::new(),
            interaction_text_drafts: HashMap::new(),
            active_interaction_input: None,
            terminals: HashMap::new(),
            composer_drafts: HashMap::new(),
            composer_attachments: Vec::new(),
            composer_attachment_drafts: HashMap::new(),
            composer_attachment_error: None,
            composer_file_drag_over: false,
            image_lightbox: None,
            hydrated_terminals: HashSet::new(),
            terminal_prefs: TerminalPreferences::default(),
            general_prefs: GeneralPreferences::default(),
            model_prefs: ModelPreferences::default(),
            one_for_all: OneForAllConfig::default(),
            usage_limits: ProviderUsageLimitsConfig::default(),
            usage_snapshots: Vec::new(),
            usage_refreshing: false,
            shared_memories: Vec::new(),
            center_view: CenterView::NewAgent,
            split_root: SplitNode::Leaf {
                id: initial_pane_id,
                session_id: None,
                show_new_agent: true,
            },
            focused_pane_id: initial_pane_id,
            new_agent_panes,
            settings_tab: SettingsTab::General,
            models: default_model_catalog(),
            selected_model_id: "gemini-4-neon".to_string(),
            selected_effort: EffortLevel::High,
            model_menu_open: false,
            model_effort_submenu: None,
            project_menu_open: false,
            usage_popover_open: false,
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
            composer_selection: 0..0,
            composer_selection_reversed: false,
            composer_marked_range: None,
            composer_undo_stack: Vec::new(),
            composer_redo_stack: Vec::new(),
            composer_selecting: false,
            composer_scroll_y: 0.0,
            composer_preferred_x: None,
            sidebar_open: true,
            right_panel_open: true,
            command_palette_open: false,
            command_palette_query: String::new(),
            command_palette_selected: 0,
            right_tab: RightTab::Changes,
            status_banner: None,
            pairing_ticket: None,
            paired_devices: Vec::new(),
            voice_status: VoiceCaptureStatus::default(),
            renaming_session_id: None,
            renaming_group_id: None,
            rename_draft: String::new(),
            thread_order: Vec::new(),
            thread_groups: Vec::new(),
            project_groups: Vec::new(),
            multi_selected_sessions: HashSet::new(),
            last_clicked_session_id: None,
            multi_selected_projects: HashSet::new(),
            last_clicked_project_path: None,
            last_voice_transcript: None,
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
            self.skills.clear();
        }

        self.maybe_persist_projects();
    }

    pub fn remove_project(&mut self, path: &str) {
        let normalized = normalize_project_path(path);
        self.projects
            .retain(|p| normalize_project_path(&p.path) != normalized);
        self.multi_selected_projects
            .retain(|p| normalize_project_path(p) != normalized);
        if self
            .last_clicked_project_path
            .as_deref()
            .map(normalize_project_path)
            .as_deref()
            == Some(normalized.as_str())
        {
            self.last_clicked_project_path = None;
        }
        let mut groups_changed = false;
        for group in &mut self.project_groups {
            let before = group.project_paths.len();
            group
                .project_paths
                .retain(|p| normalize_project_path(p) != normalized);
            if group.project_paths.len() != before {
                groups_changed = true;
            }
        }
        let before_groups = self.project_groups.len();
        self.project_groups.retain(|g| !g.project_paths.is_empty());
        if self.project_groups.len() != before_groups {
            groups_changed = true;
        }
        if groups_changed {
            self.save_preferences();
        }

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
            self.skills.clear();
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
        let fallback_project = self.projects.first().map(|p| p.path.clone());
        for pane_state in self.new_agent_panes.values_mut() {
            if pane_state
                .project
                .as_deref()
                .map(normalize_project_path)
                .as_deref()
                == Some(normalized.as_str())
            {
                pane_state.project = fallback_project.clone();
            }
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

    pub fn merge_daemon_projects(&mut self, records: Vec<ProjectRecord>) {
        let mut changed = false;
        for rec in records {
            let normalized = normalize_project_path(&rec.path);
            if !is_usable_workspace_path(&normalized) {
                continue;
            }
            let name = if rec.name.trim().is_empty() {
                ProjectEntry::from_path(normalized.clone()).name
            } else {
                rec.name.trim().to_string()
            };
            if let Some(existing) = self
                .projects
                .iter_mut()
                .find(|p| normalize_project_path(&p.path) == normalized)
            {
                if existing.name != name {
                    existing.name = name;
                    changed = true;
                }
                if existing.goal != rec.goal {
                    existing.goal = rec.goal;
                    changed = true;
                }
                if existing.verification_status != rec.verification_status {
                    existing.verification_status = rec.verification_status;
                    changed = true;
                }
                if existing.verification_checks != rec.verification_checks {
                    existing.verification_checks = rec.verification_checks;
                    changed = true;
                }
                if existing.last_verified_at != rec.last_verified_at {
                    existing.last_verified_at = rec.last_verified_at;
                    changed = true;
                }
            } else {
                self.projects.push(ProjectEntry {
                    path: normalized,
                    name,
                    collapsed: false,
                    goal: rec.goal,
                    verification_status: rec.verification_status,
                    verification_checks: rec.verification_checks,
                    last_verified_at: rec.last_verified_at,
                });
                changed = true;
            }
        }
        if changed {
            self.maybe_persist_projects();
        }
    }

    pub fn assistant_session(&self) -> Option<&SessionInfo> {
        self.sessions
            .iter()
            .find(|s| s.role == SessionRole::Assistant)
    }

    pub fn sessions_for_project(&self, path: &str) -> Vec<&SessionInfo> {
        let normalized = normalize_project_path(path);
        self.sessions
            .iter()
            .filter(|s| s.role != SessionRole::Assistant)
            .filter(|s| normalize_project_path(&s.workspace_path) == normalized)
            .collect()
    }

    /// Root-level sessions under a project (including Orchestrator roots, Standard threads,
    /// and sibling Meeting rooms whose `parent_id` is `None`, plus any orphaned children whose
    /// parent is no longer in `self.sessions`). Excludes the app-wide `SessionRole::Assistant`
    /// (Shepherd), which renders in its dedicated pinned root slot at the top of the sidebar.
    pub fn root_sessions_for_project(&self, path: &str) -> Vec<&SessionInfo> {
        let normalized = normalize_project_path(path);
        let existing_ids: HashSet<SessionId> = self.sessions.iter().map(|s| s.id).collect();
        let mut roots: Vec<(usize, &SessionInfo)> = self
            .sessions
            .iter()
            .filter(|s| s.role != SessionRole::Assistant)
            .filter(|s| normalize_project_path(&s.workspace_path) == normalized)
            .filter(|s| s.parent_id.is_none_or(|pid| !existing_ids.contains(&pid)))
            .enumerate()
            .collect();
        if !self.thread_order.is_empty() {
            roots.sort_by_key(|(nat_idx, s)| {
                let rank = self
                    .thread_order
                    .iter()
                    .position(|id| *id == s.id)
                    .unwrap_or(usize::MAX);
                (rank, *nat_idx)
            });
        }
        roots.into_iter().map(|(_, s)| s).collect()
    }

    /// Moves `session_id` up (`delta < 0`) or down (`delta > 0`) among its sibling root threads.
    pub fn move_session_order(&mut self, session_id: SessionId, delta: isize) -> bool {
        if delta == 0 {
            return false;
        }
        let Some(sess) = self.session_by_id(session_id) else {
            return false;
        };
        if sess.role == SessionRole::Assistant {
            return false;
        }
        let ws = sess.workspace_path.clone();
        let mut ids: Vec<SessionId> = self
            .root_sessions_for_project(&ws)
            .into_iter()
            .map(|s| s.id)
            .collect();
        if !ids.contains(&session_id) {
            // Fallback for orphan/standalone threads.
            let known_paths: HashSet<String> = self
                .projects
                .iter()
                .map(|p| normalize_project_path(&p.path))
                .collect();
            ids = self
                .sessions
                .iter()
                .filter(|s| s.role != SessionRole::Assistant)
                .filter(|s| !known_paths.contains(&normalize_project_path(&s.workspace_path)))
                .map(|s| s.id)
                .collect();
            if !self.thread_order.is_empty() {
                ids.sort_by_key(|id| {
                    self.thread_order
                        .iter()
                        .position(|o| o == id)
                        .unwrap_or(usize::MAX)
                });
            }
        }
        if ids.len() <= 1 {
            return false;
        }
        let Some(idx) = ids.iter().position(|&id| id == session_id) else {
            return false;
        };
        let target_idx = (idx as isize + delta).clamp(0, (ids.len() - 1) as isize) as usize;
        if target_idx == idx {
            return false;
        }
        ids.remove(idx);
        ids.insert(target_idx, session_id);
        self.apply_group_thread_order(&ids);
        self.save_preferences();
        true
    }

    /// Reorders `dragged` directly before `target` in the sidebar thread order.
    pub fn reorder_session_before(&mut self, dragged: SessionId, target: SessionId) -> bool {
        if dragged == target {
            return false;
        }
        let Some(dragged_ws) = self
            .session_by_id(dragged)
            .filter(|s| s.role != SessionRole::Assistant)
            .map(|s| normalize_project_path(&s.workspace_path))
        else {
            return false;
        };
        let Some(target_ws) = self
            .session_by_id(target)
            .filter(|s| s.role != SessionRole::Assistant)
            .map(|s| normalize_project_path(&s.workspace_path))
        else {
            return false;
        };

        if dragged_ws == target_ws {
            let mut ids: Vec<SessionId> = self
                .root_sessions_for_project(&target_ws)
                .into_iter()
                .map(|s| s.id)
                .collect();
            let Some(from_idx) = ids.iter().position(|&id| id == dragged) else {
                return false;
            };
            ids.remove(from_idx);
            let Some(target_idx) = ids.iter().position(|&id| id == target) else {
                return false;
            };
            ids.insert(target_idx, dragged);
            self.apply_group_thread_order(&ids);
        } else {
            // Ensure both sessions exist in thread_order and place dragged directly before target.
            let mut ordered = self.thread_order.clone();
            for s in &self.sessions {
                if s.role != SessionRole::Assistant && !ordered.contains(&s.id) {
                    ordered.push(s.id);
                }
            }
            ordered.retain(|&id| id != dragged);
            if let Some(target_idx) = ordered.iter().position(|&id| id == target) {
                ordered.insert(target_idx, dragged);
            } else {
                ordered.push(dragged);
            }
            self.thread_order = ordered;
        }
        self.save_preferences();
        true
    }

    fn apply_group_thread_order(&mut self, group_ids: &[SessionId]) {
        let group_set: HashSet<SessionId> = group_ids.iter().copied().collect();
        self.thread_order.retain(|id| !group_set.contains(id));
        self.thread_order.extend_from_slice(group_ids);
    }

    /// Starts inline renaming for `sid`, pre-filling the draft with its current label.
    pub fn start_rename_session(&mut self, sid: SessionId) -> bool {
        let Some(label) = self.session_by_id(sid).map(|s| s.label.clone()) else {
            return false;
        };
        self.close_popovers();
        self.renaming_group_id = None;
        self.renaming_session_id = Some(sid);
        self.rename_draft = label;
        true
    }

    pub fn is_renaming(&self) -> bool {
        self.renaming_session_id.is_some() || self.renaming_group_id.is_some()
    }

    pub fn cancel_rename_session(&mut self) {
        self.renaming_session_id = None;
        self.renaming_group_id = None;
        self.rename_draft.clear();
    }

    pub fn start_rename_group(&mut self, group_id: String) -> bool {
        let name = self
            .thread_groups
            .iter()
            .find(|g| g.id == group_id)
            .map(|g| g.name.clone())
            .or_else(|| {
                self.project_groups
                    .iter()
                    .find(|g| g.id == group_id)
                    .map(|g| g.name.clone())
            });
        let Some(name) = name else {
            return false;
        };
        self.close_popovers();
        self.renaming_session_id = None;
        self.renaming_group_id = Some(group_id);
        self.rename_draft = name;
        true
    }

    pub fn commit_rename_group(&mut self) -> Option<(String, String)> {
        let gid = self.renaming_group_id.take()?;
        let new_name = std::mem::take(&mut self.rename_draft).trim().to_string();
        if new_name.is_empty() {
            return None;
        }
        if let Some(group) = self.thread_groups.iter_mut().find(|g| g.id == gid) {
            group.name = new_name.clone();
            self.save_preferences();
            return Some((gid, new_name));
        }
        if let Some(group) = self.project_groups.iter_mut().find(|g| g.id == gid) {
            group.name = new_name.clone();
            self.save_preferences();
            return Some((gid, new_name));
        }
        None
    }

    // -------------------------------------------------------------------------
    // Multi-Select & Custom Groups (Agents/Threads + Projects)
    // -------------------------------------------------------------------------

    pub fn has_multi_selection(&self) -> bool {
        !self.multi_selected_sessions.is_empty() || !self.multi_selected_projects.is_empty()
    }

    pub fn clear_multi_selection(&mut self) {
        self.multi_selected_sessions.clear();
        self.multi_selected_projects.clear();
    }

    pub fn grouped_session_ids(&self) -> HashSet<SessionId> {
        let mut out = HashSet::new();
        for g in &self.thread_groups {
            for raw in &g.session_ids {
                if let Ok(id) = Uuid::parse_str(raw)
                    && self.sessions.iter().any(|s| s.id == id)
                {
                    out.insert(id);
                }
            }
        }
        out
    }

    pub fn grouped_project_paths(&self) -> HashSet<String> {
        let mut out = HashSet::new();
        for g in &self.project_groups {
            for p in &g.project_paths {
                let norm = normalize_project_path(p);
                if self
                    .projects
                    .iter()
                    .any(|proj| normalize_project_path(&proj.path) == norm)
                {
                    out.insert(norm);
                }
            }
        }
        out
    }

    pub fn visible_sidebar_project_order(&self) -> Vec<String> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        for group in &self.project_groups {
            if group.collapsed {
                continue;
            }
            for p in &group.project_paths {
                let norm = normalize_project_path(p);
                if let Some(proj) = self
                    .projects
                    .iter()
                    .find(|pr| normalize_project_path(&pr.path) == norm)
                    && seen.insert(norm)
                {
                    out.push(proj.path.clone());
                }
            }
        }
        let grouped = self.grouped_project_paths();
        for proj in &self.projects {
            let norm = normalize_project_path(&proj.path);
            if !grouped.contains(&norm) && seen.insert(norm) {
                out.push(proj.path.clone());
            }
        }
        out
    }

    pub fn visible_sidebar_session_order(&self) -> Vec<SessionId> {
        let mut out = Vec::new();
        let mut seen = HashSet::new();
        let split_ids = self.split_grouped_session_ids();
        let grouped_ids = self.grouped_session_ids();

        for group in &self.thread_groups {
            if group.collapsed {
                continue;
            }
            for raw in &group.session_ids {
                if let Ok(sid) = Uuid::parse_str(raw)
                    && !split_ids.contains(&sid)
                    && self.session_by_id(sid).is_some()
                    && seen.insert(sid)
                {
                    out.push(sid);
                }
            }
        }

        for proj_path in self.visible_sidebar_project_order() {
            let is_collapsed = self
                .projects
                .iter()
                .find(|p| normalize_project_path(&p.path) == normalize_project_path(&proj_path))
                .is_some_and(|p| p.collapsed);
            if is_collapsed {
                continue;
            }
            for root_sess in self.root_sessions_for_project(&proj_path) {
                if split_ids.contains(&root_sess.id) || grouped_ids.contains(&root_sess.id) {
                    continue;
                }
                if seen.insert(root_sess.id) {
                    out.push(root_sess.id);
                }
                if !self.is_parent_collapsed(root_sess.id) {
                    for child in self.child_sessions_of(root_sess.id) {
                        if !split_ids.contains(&child.id)
                            && !grouped_ids.contains(&child.id)
                            && seen.insert(child.id)
                        {
                            out.push(child.id);
                        }
                    }
                }
            }
        }

        let known_paths: HashSet<String> = self
            .projects
            .iter()
            .map(|p| normalize_project_path(&p.path))
            .collect();
        for s in &self.sessions {
            if s.role != SessionRole::Assistant
                && !split_ids.contains(&s.id)
                && !grouped_ids.contains(&s.id)
                && !known_paths.contains(&normalize_project_path(&s.workspace_path))
                && seen.insert(s.id)
            {
                out.push(s.id);
            }
        }
        out
    }

    pub fn toggle_multi_select_session(&mut self, sid: SessionId) {
        if self
            .session_by_id(sid)
            .is_none_or(|s| s.role == SessionRole::Assistant)
        {
            return;
        }
        self.multi_selected_projects.clear();
        if !self.multi_selected_sessions.remove(&sid) {
            self.multi_selected_sessions.insert(sid);
        }
        self.last_clicked_session_id = Some(sid);
    }

    pub fn add_session_to_multi_select(&mut self, sid: SessionId) {
        if self
            .session_by_id(sid)
            .is_none_or(|s| s.role == SessionRole::Assistant)
        {
            return;
        }
        self.multi_selected_projects.clear();
        self.multi_selected_sessions.insert(sid);
        self.last_clicked_session_id = Some(sid);
    }

    pub fn range_select_session(&mut self, sid: SessionId) {
        if self
            .session_by_id(sid)
            .is_none_or(|s| s.role == SessionRole::Assistant)
        {
            return;
        }
        self.multi_selected_projects.clear();
        let order = self.visible_sidebar_session_order();
        let anchor = self
            .last_clicked_session_id
            .or(self.selected_session_id)
            .filter(|id| order.contains(id));
        if let (Some(a), Some(target_idx)) = (anchor, order.iter().position(|&id| id == sid))
            && let Some(anchor_idx) = order.iter().position(|&id| id == a)
        {
            let (start, end) = if anchor_idx <= target_idx {
                (anchor_idx, target_idx)
            } else {
                (target_idx, anchor_idx)
            };
            self.multi_selected_sessions.clear();
            for &id in &order[start..=end] {
                self.multi_selected_sessions.insert(id);
            }
        } else {
            self.multi_selected_sessions.insert(sid);
        }
        self.last_clicked_session_id = Some(sid);
    }

    pub fn multi_selected_sessions_ordered(&self) -> Vec<SessionId> {
        let mut ordered = Vec::new();
        let mut seen = HashSet::new();
        for sid in self.visible_sidebar_session_order() {
            if self.multi_selected_sessions.contains(&sid) && seen.insert(sid) {
                ordered.push(sid);
            }
        }
        for s in &self.sessions {
            if self.multi_selected_sessions.contains(&s.id) && seen.insert(s.id) {
                ordered.push(s.id);
            }
        }
        ordered
    }

    pub fn toggle_multi_select_project(&mut self, path: &str) {
        let norm = normalize_project_path(path);
        let Some(actual) = self
            .projects
            .iter()
            .find(|p| normalize_project_path(&p.path) == norm)
            .map(|p| p.path.clone())
        else {
            return;
        };
        self.multi_selected_sessions.clear();
        if !self.multi_selected_projects.remove(&actual) {
            self.multi_selected_projects.insert(actual.clone());
        }
        self.last_clicked_project_path = Some(actual);
    }

    pub fn add_project_to_multi_select(&mut self, path: &str) {
        let norm = normalize_project_path(path);
        let Some(actual) = self
            .projects
            .iter()
            .find(|p| normalize_project_path(&p.path) == norm)
            .map(|p| p.path.clone())
        else {
            return;
        };
        self.multi_selected_sessions.clear();
        self.multi_selected_projects.insert(actual.clone());
        self.last_clicked_project_path = Some(actual);
    }

    pub fn range_select_project(&mut self, path: &str) {
        let norm = normalize_project_path(path);
        let order = self.visible_sidebar_project_order();
        let Some(target_idx) = order.iter().position(|p| normalize_project_path(p) == norm) else {
            self.toggle_multi_select_project(path);
            return;
        };
        self.multi_selected_sessions.clear();
        let anchor_path = self
            .last_clicked_project_path
            .clone()
            .or_else(|| Some(self.workspace_path.clone()));
        if let Some(a) = anchor_path
            && let Some(anchor_idx) = order
                .iter()
                .position(|p| normalize_project_path(p) == normalize_project_path(&a))
        {
            let (start, end) = if anchor_idx <= target_idx {
                (anchor_idx, target_idx)
            } else {
                (target_idx, anchor_idx)
            };
            self.multi_selected_projects.clear();
            for p in &order[start..=end] {
                self.multi_selected_projects.insert(p.clone());
            }
        } else {
            self.multi_selected_projects
                .insert(order[target_idx].clone());
        }
        self.last_clicked_project_path = Some(order[target_idx].clone());
    }

    pub fn multi_selected_projects_ordered(&self) -> Vec<String> {
        let mut ordered = Vec::new();
        let mut seen = HashSet::new();
        for p in self.visible_sidebar_project_order() {
            if self.multi_selected_projects.contains(&p) && seen.insert(p.clone()) {
                ordered.push(p);
            }
        }
        for proj in &self.projects {
            if self.multi_selected_projects.contains(&proj.path) && seen.insert(proj.path.clone()) {
                ordered.push(proj.path.clone());
            }
        }
        ordered
    }

    pub fn create_thread_group(
        &mut self,
        name: Option<String>,
        sids: Vec<SessionId>,
    ) -> Option<ThreadGroup> {
        let mut clean_ids: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for sid in sids {
            if self
                .session_by_id(sid)
                .is_some_and(|s| s.role != SessionRole::Assistant)
                && seen.insert(sid)
            {
                clean_ids.push(sid.to_string());
            }
        }
        if clean_ids.is_empty() {
            return None;
        }
        let id_set: HashSet<String> = clean_ids.iter().cloned().collect();
        for existing in &mut self.thread_groups {
            existing.session_ids.retain(|id| !id_set.contains(id));
        }
        self.thread_groups.retain(|g| !g.session_ids.is_empty());

        let resolved_name = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Group {}", self.thread_groups.len() + 1));
        let group = ThreadGroup {
            id: new_id().to_string(),
            name: resolved_name,
            session_ids: clean_ids,
            collapsed: false,
        };
        self.thread_groups.push(group.clone());
        self.multi_selected_sessions.clear();
        self.save_preferences();
        Some(group)
    }

    pub fn toggle_thread_group_collapsed(&mut self, group_id: &str) {
        if let Some(group) = self.thread_groups.iter_mut().find(|g| g.id == group_id) {
            group.collapsed = !group.collapsed;
            self.save_preferences();
        }
    }

    pub fn ungroup_threads(&mut self, group_id: &str) -> bool {
        let before = self.thread_groups.len();
        self.thread_groups.retain(|g| g.id != group_id);
        if self.thread_groups.len() != before {
            if self.renaming_group_id.as_deref() == Some(group_id) {
                self.cancel_rename_session();
            }
            self.save_preferences();
            true
        } else {
            false
        }
    }

    pub fn thread_group_session_ids(&self, group_id: &str) -> Vec<SessionId> {
        let Some(group) = self.thread_groups.iter().find(|g| g.id == group_id) else {
            return Vec::new();
        };
        group
            .session_ids
            .iter()
            .filter_map(|raw| Uuid::parse_str(raw).ok())
            .filter(|sid| self.session_by_id(*sid).is_some())
            .collect()
    }

    pub fn thread_group_id_for_session(&self, sid: SessionId) -> Option<&str> {
        let needle = sid.to_string();
        self.thread_groups
            .iter()
            .find(|g| g.session_ids.iter().any(|id| id == &needle))
            .map(|g| g.id.as_str())
    }

    /// Removes the given sessions from whatever `ThreadGroup`s they belong to, pruning any
    /// groups that become empty. Returns the number of sessions removed from a group.
    pub fn remove_sessions_from_groups(&mut self, sids: &[SessionId]) -> usize {
        if sids.is_empty() {
            return 0;
        }
        let target_strs: HashSet<String> = sids.iter().map(Uuid::to_string).collect();
        let mut removed = 0usize;
        for group in &mut self.thread_groups {
            let before = group.session_ids.len();
            group.session_ids.retain(|id| !target_strs.contains(id));
            removed += before.saturating_sub(group.session_ids.len());
        }
        if removed > 0 {
            self.thread_groups.retain(|g| !g.session_ids.is_empty());
            if let Some(ref renaming) = self.renaming_group_id
                && !self.thread_groups.iter().any(|g| &g.id == renaming)
                && !self.project_groups.iter().any(|g| &g.id == renaming)
            {
                self.cancel_rename_session();
            }
            self.multi_selected_sessions.clear();
            self.save_preferences();
        }
        removed
    }

    /// Moves the given sessions into an existing `ThreadGroup` (removing them from any previous
    /// group and pruning empty old groups). Returns the number of sessions placed in the target.
    pub fn move_sessions_to_group(&mut self, sids: &[SessionId], target_group_id: &str) -> usize {
        if !self.thread_groups.iter().any(|g| g.id == target_group_id) {
            return 0;
        }
        let mut clean_ids: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for &sid in sids {
            if self
                .session_by_id(sid)
                .is_some_and(|s| s.role != SessionRole::Assistant)
                && seen.insert(sid)
            {
                clean_ids.push(sid.to_string());
            }
        }
        if clean_ids.is_empty() {
            return 0;
        }
        let id_set: HashSet<String> = clean_ids.iter().cloned().collect();
        for group in &mut self.thread_groups {
            if group.id != target_group_id {
                group.session_ids.retain(|id| !id_set.contains(id));
            }
        }
        if let Some(target) = self
            .thread_groups
            .iter_mut()
            .find(|g| g.id == target_group_id)
        {
            for id in &clean_ids {
                if !target.session_ids.contains(id) {
                    target.session_ids.push(id.clone());
                }
            }
            target.collapsed = false;
        }
        self.thread_groups.retain(|g| !g.session_ids.is_empty());
        self.multi_selected_sessions.clear();
        self.save_preferences();
        clean_ids.len()
    }

    pub fn create_project_group(
        &mut self,
        name: Option<String>,
        paths: Vec<String>,
    ) -> Option<ProjectGroup> {
        let mut clean_paths: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for p in paths {
            let norm = normalize_project_path(&p);
            if let Some(proj) = self
                .projects
                .iter()
                .find(|pr| normalize_project_path(&pr.path) == norm)
                && seen.insert(norm)
            {
                clean_paths.push(proj.path.clone());
            }
        }
        if clean_paths.is_empty() {
            return None;
        }
        let path_set: HashSet<String> = clean_paths
            .iter()
            .map(|p| normalize_project_path(p))
            .collect();
        for existing in &mut self.project_groups {
            existing
                .project_paths
                .retain(|p| !path_set.contains(&normalize_project_path(p)));
        }
        self.project_groups.retain(|g| !g.project_paths.is_empty());

        let resolved_name = name
            .map(|n| n.trim().to_string())
            .filter(|n| !n.is_empty())
            .unwrap_or_else(|| format!("Project Group {}", self.project_groups.len() + 1));
        let group = ProjectGroup {
            id: new_id().to_string(),
            name: resolved_name,
            project_paths: clean_paths,
            collapsed: false,
        };
        self.project_groups.push(group.clone());
        self.multi_selected_projects.clear();
        self.save_preferences();
        Some(group)
    }

    pub fn toggle_project_group_collapsed(&mut self, group_id: &str) {
        if let Some(group) = self.project_groups.iter_mut().find(|g| g.id == group_id) {
            group.collapsed = !group.collapsed;
            self.save_preferences();
        }
    }

    pub fn ungroup_projects(&mut self, group_id: &str) -> bool {
        let before = self.project_groups.len();
        self.project_groups.retain(|g| g.id != group_id);
        if self.project_groups.len() != before {
            if self.renaming_group_id.as_deref() == Some(group_id) {
                self.cancel_rename_session();
            }
            self.save_preferences();
            true
        } else {
            false
        }
    }

    pub fn project_group_paths(&self, group_id: &str) -> Vec<String> {
        let Some(group) = self.project_groups.iter().find(|g| g.id == group_id) else {
            return Vec::new();
        };
        group
            .project_paths
            .iter()
            .filter_map(|p| {
                let norm = normalize_project_path(p);
                self.projects
                    .iter()
                    .find(|pr| normalize_project_path(&pr.path) == norm)
                    .map(|pr| pr.path.clone())
            })
            .collect()
    }

    pub fn project_group_id_for_path(&self, path: &str) -> Option<&str> {
        let norm = normalize_project_path(path);
        self.project_groups
            .iter()
            .find(|g| {
                g.project_paths
                    .iter()
                    .any(|p| normalize_project_path(p) == norm)
            })
            .map(|g| g.id.as_str())
    }

    /// Removes the given projects from whatever `ProjectGroup`s they belong to, pruning empty groups.
    pub fn remove_projects_from_groups(&mut self, paths: &[String]) -> usize {
        if paths.is_empty() {
            return 0;
        }
        let target_norms: HashSet<String> =
            paths.iter().map(|p| normalize_project_path(p)).collect();
        let mut removed = 0usize;
        for group in &mut self.project_groups {
            let before = group.project_paths.len();
            group
                .project_paths
                .retain(|p| !target_norms.contains(&normalize_project_path(p)));
            removed += before.saturating_sub(group.project_paths.len());
        }
        if removed > 0 {
            self.project_groups.retain(|g| !g.project_paths.is_empty());
            if let Some(ref renaming) = self.renaming_group_id
                && !self.thread_groups.iter().any(|g| &g.id == renaming)
                && !self.project_groups.iter().any(|g| &g.id == renaming)
            {
                self.cancel_rename_session();
            }
            self.multi_selected_projects.clear();
            self.save_preferences();
        }
        removed
    }

    /// Moves the given projects into an existing `ProjectGroup`, removing them from any prior group.
    pub fn move_projects_to_group(&mut self, paths: &[String], target_group_id: &str) -> usize {
        if !self.project_groups.iter().any(|g| g.id == target_group_id) {
            return 0;
        }
        let mut clean_paths: Vec<String> = Vec::new();
        let mut seen = HashSet::new();
        for p in paths {
            let norm = normalize_project_path(p);
            if let Some(proj) = self
                .projects
                .iter()
                .find(|pr| normalize_project_path(&pr.path) == norm)
                && seen.insert(norm)
            {
                clean_paths.push(proj.path.clone());
            }
        }
        if clean_paths.is_empty() {
            return 0;
        }
        let norm_set: HashSet<String> = clean_paths
            .iter()
            .map(|p| normalize_project_path(p))
            .collect();
        for group in &mut self.project_groups {
            if group.id != target_group_id {
                group
                    .project_paths
                    .retain(|p| !norm_set.contains(&normalize_project_path(p)));
            }
        }
        if let Some(target) = self
            .project_groups
            .iter_mut()
            .find(|g| g.id == target_group_id)
        {
            for p in &clean_paths {
                let norm = normalize_project_path(p);
                if !target
                    .project_paths
                    .iter()
                    .any(|existing| normalize_project_path(existing) == norm)
                {
                    target.project_paths.push(p.clone());
                }
            }
            target.collapsed = false;
        }
        self.project_groups.retain(|g| !g.project_paths.is_empty());
        self.multi_selected_projects.clear();
        self.save_preferences();
        clean_paths.len()
    }

    /// Opens up to 4 selected sessions together in a balanced Split View layout.
    pub fn open_sessions_in_split_group(&mut self, sids: &[SessionId]) -> usize {
        let valid: Vec<SessionId> = sids
            .iter()
            .copied()
            .filter(|sid| self.session_by_id(*sid).is_some())
            .take(4)
            .collect();
        if valid.is_empty() {
            return 0;
        }
        if valid.len() == 1 {
            self.select_session(valid[0]);
            return 1;
        }
        let first_id = PaneId::new();
        self.split_root = SplitNode::Leaf {
            id: first_id,
            session_id: Some(valid[0]),
            show_new_agent: false,
        };
        self.focused_pane_id = first_id;
        self.selected_session_id = Some(valid[0]);
        self.center_view = CenterView::Session;

        for (idx, &sid) in valid.iter().skip(1).enumerate() {
            let axis = if valid.len() == 4 && idx >= 1 {
                SplitAxis::Vertical
            } else {
                SplitAxis::Horizontal
            };
            if valid.len() == 4 && idx == 2 {
                self.focused_pane_id = first_id;
            }
            self.split_focused_pane(axis, Some(sid));
        }
        self.equalize_splits();
        self.focus_pane(first_id);
        valid.len()
    }

    /// Commits the current inline rename draft optimistically, returning `(session_id, new_label)`.
    pub fn commit_rename_session(&mut self) -> Option<(SessionId, String)> {
        let sid = self.renaming_session_id.take()?;
        let new_label = std::mem::take(&mut self.rename_draft).trim().to_string();
        if new_label.is_empty() {
            return None;
        }
        if let Some(sess) = self.sessions.iter_mut().find(|s| s.id == sid) {
            sess.label = new_label.clone();
            Some((sid, new_label))
        } else {
            None
        }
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
        let canonical = canonical_project_root(path);
        let normalized = normalize_project_path(&canonical);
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
    // Recursive Split Panes (Rex / iTerm2 Style)
    // -------------------------------------------------------------------------

    pub fn pane_count(&self) -> usize {
        self.split_root.leaf_count()
    }

    pub fn leaf_pane_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.split_root.leaf_ids(&mut ids);
        ids
    }

    pub fn split_node_ids(&self) -> Vec<PaneId> {
        let mut ids = Vec::new();
        self.split_root.split_ids(&mut ids);
        ids
    }

    pub fn set_split_ratio(&mut self, split_id: PaneId, ratio: f32) -> bool {
        self.split_root.set_ratio(split_id, ratio)
    }

    pub fn equalize_splits(&mut self) {
        self.split_root.equalize();
    }

    /// Swaps the leaf contents (`session_id`, `show_new_agent`) of panes `a` and `b`
    /// while preserving split tree structure & ratios and keeping focus on the moved pane.
    pub fn swap_panes(&mut self, a: PaneId, b: PaneId) -> bool {
        if a == b {
            return false;
        }
        let Some(leaf_a) = self.split_root.find_leaf(a) else {
            return false;
        };
        let Some(leaf_b) = self.split_root.find_leaf(b) else {
            return false;
        };
        if let Some((sid, show_new)) = self.split_root.find_leaf_mut(a) {
            *sid = leaf_b.0;
            *show_new = leaf_b.1;
        }
        if let Some((sid, show_new)) = self.split_root.find_leaf_mut(b) {
            *sid = leaf_a.0;
            *show_new = leaf_a.1;
        }
        if self.focused_pane_id == a {
            self.focused_pane_id = b;
        } else if self.focused_pane_id == b {
            self.focused_pane_id = a;
        }
        let focused = self.focused_pane_id;
        self.focus_pane(focused);
        true
    }

    /// Moves/swaps the focused pane with the next (`forward == true`) or previous leaf pane.
    pub fn move_focused_pane(&mut self, forward: bool) -> bool {
        let leaves = self.leaf_pane_ids();
        if leaves.len() <= 1 {
            return false;
        }
        let Some(idx) = leaves.iter().position(|&id| id == self.focused_pane_id) else {
            return false;
        };
        let target_idx = if forward {
            (idx + 1) % leaves.len()
        } else {
            (idx + leaves.len() - 1) % leaves.len()
        };
        self.swap_panes(leaves[idx], leaves[target_idx])
    }

    /// Nudges the innermost split enclosing the focused pane on `axis` by `delta`.
    pub fn nudge_focused_split_ratio(&mut self, axis: SplitAxis, delta: f32) -> bool {
        if !delta.is_finite() {
            return false;
        }
        let Some((split_id, current_ratio)) = self
            .split_root
            .find_enclosing_split(self.focused_pane_id, axis)
        else {
            return false;
        };
        self.set_split_ratio(split_id, current_ratio + delta)
    }

    /// Ordered `(1-based pane_number, pane_id, effective_session_id)` for all panes in the split tree.
    pub fn split_pane_entries(&self) -> Vec<(usize, PaneId, Option<SessionId>)> {
        let mut leaves = Vec::new();
        self.split_root.leaves_with_sessions(&mut leaves);
        leaves
            .into_iter()
            .enumerate()
            .map(|(idx, (pane_id, sid, show_new))| {
                let effective = if show_new {
                    None
                } else {
                    sid.filter(|id| self.sessions.iter().any(|s| s.id == *id))
                };
                (idx + 1, pane_id, effective)
            })
            .collect()
    }

    /// Returns session IDs currently grouped in the sidebar `Split View` card (non-empty only when `pane_count() > 1`).
    pub fn split_grouped_session_ids(&self) -> HashSet<SessionId> {
        if self.pane_count() <= 1 {
            return HashSet::new();
        }
        self.split_pane_entries()
            .into_iter()
            .filter_map(|(_, _, sid)| sid)
            .collect()
    }

    fn ensure_valid_focus(&mut self) {
        if self.split_root.find_leaf(self.focused_pane_id).is_none()
            && let Some(first) = self.leaf_pane_ids().first().copied()
        {
            self.focused_pane_id = first;
        }
    }

    pub fn pane_view(&self, pane_id: PaneId) -> PaneView {
        if let Some((Some(sid), false)) = self.split_root.find_leaf(pane_id)
            && self.sessions.iter().any(|s| s.id == sid)
        {
            PaneView::Session(sid)
        } else {
            PaneView::NewAgent
        }
    }

    pub fn pane_session(&self, pane_id: PaneId) -> Option<&SessionInfo> {
        match self.pane_view(pane_id) {
            PaneView::Session(sid) => self.session_by_id(sid),
            PaneView::NewAgent => None,
        }
    }

    pub fn visible_terminal_panes(&self) -> Vec<(PaneId, SessionId)> {
        let mut leaves = Vec::new();
        self.split_root.leaves_with_sessions(&mut leaves);
        leaves
            .into_iter()
            .filter_map(|(pane_id, sid, show_new)| {
                if show_new {
                    return None;
                }
                let sid = sid?;
                let session = self.session_by_id(sid)?;
                if session.mode == SessionMode::Terminal {
                    Some((pane_id, sid))
                } else {
                    None
                }
            })
            .collect()
    }

    pub fn pane_width_height_fraction(&self, pane_id: PaneId) -> (f32, f32) {
        self.split_root
            .pane_fraction(pane_id, 1.0, 1.0)
            .unwrap_or((1.0, 1.0))
    }

    fn default_new_agent_pane_state(
        &self,
        project: Option<String>,
        mode: SessionMode,
    ) -> NewAgentPaneState {
        let provider = if self.selected_provider == AgentKind::Shell {
            AgentKind::Agy
        } else {
            self.selected_provider
        };
        NewAgentPaneState {
            mode,
            launch_as_orchestrator: false,
            project,
            provider,
            model_id: self.selected_model_id.clone(),
            effort: self.selected_effort,
            composer_text: String::new(),
            composer_attachments: Vec::new(),
        }
    }

    pub fn new_agent_pane(&self, pane_id: PaneId) -> Option<&NewAgentPaneState> {
        self.new_agent_panes.get(&pane_id)
    }

    pub fn ensure_new_agent_pane(&mut self, pane_id: PaneId) -> &mut NewAgentPaneState {
        if !self.new_agent_panes.contains_key(&pane_id) {
            let defaults =
                self.default_new_agent_pane_state(self.new_agent_project.clone(), SessionMode::Gui);
            self.new_agent_panes.insert(pane_id, defaults);
        }
        self.new_agent_panes
            .get_mut(&pane_id)
            .expect("new_agent_panes entry must exist")
    }

    fn sync_mirror_from_new_agent_pane(&mut self, pane_id: PaneId) {
        let Some(pane) = self.new_agent_panes.get(&pane_id).cloned() else {
            return;
        };
        self.new_session_mode = pane.mode;
        self.launch_as_orchestrator = pane.launch_as_orchestrator;
        self.new_agent_project = pane.project;
        self.selected_provider = pane.provider;
        self.selected_model_id = pane.model_id;
        self.selected_effort = pane.effort;
    }

    fn sync_focused_new_agent_pane_model(&mut self) {
        let focused = self.focused_pane_id;
        if self.selected_session_id.is_none()
            && matches!(self.pane_view(focused), PaneView::NewAgent)
        {
            let provider = self.selected_provider;
            let model_id = self.selected_model_id.clone();
            let effort = self.selected_effort;
            let pane = self.ensure_new_agent_pane(focused);
            pane.provider = provider;
            pane.model_id = model_id;
            pane.effort = effort;
        }
    }

    pub fn set_new_agent_mode(&mut self, mode: SessionMode) {
        self.ensure_valid_focus();
        self.new_session_mode = mode;
        if mode == SessionMode::Terminal {
            self.launch_as_orchestrator = false;
        }
        let focused = self.focused_pane_id;
        if matches!(self.pane_view(focused), PaneView::NewAgent) {
            let pane = self.ensure_new_agent_pane(focused);
            pane.mode = mode;
            if mode == SessionMode::Terminal {
                pane.launch_as_orchestrator = false;
            }
        }
    }

    pub fn set_new_agent_orchestrator(&mut self, enabled: bool) {
        self.ensure_valid_focus();
        self.new_session_mode = SessionMode::Gui;
        self.launch_as_orchestrator = enabled;
        let focused = self.focused_pane_id;
        if matches!(self.pane_view(focused), PaneView::NewAgent) {
            let pane = self.ensure_new_agent_pane(focused);
            pane.mode = SessionMode::Gui;
            pane.launch_as_orchestrator = enabled;
        }
    }

    fn remove_new_agent_pane_state(&mut self, pane_id: PaneId) {
        if let Some(removed) = self.new_agent_panes.remove(&pane_id) {
            cleanup_temp_draft_attachments(removed.composer_attachments);
        }
    }

    pub fn focus_pane(&mut self, pane_id: PaneId) {
        let Some((leaf_sid, show_new)) = self.split_root.find_leaf(pane_id) else {
            return;
        };
        let effective_sid = if show_new {
            None
        } else {
            leaf_sid.filter(|id| self.sessions.iter().any(|s| s.id == *id))
        };
        let pane_changed = self.focused_pane_id != pane_id;
        let session_changed = self.selected_session_id != effective_sid;
        if pane_changed || session_changed {
            self.save_current_composer_draft();
            self.focused_pane_id = pane_id;
            self.selected_session_id = effective_sid;
            self.restore_composer_draft(effective_sid);
            if session_changed {
                self.status_banner = None;
            }
        } else {
            self.focused_pane_id = pane_id;
            self.selected_session_id = effective_sid;
        }
        if self.center_view != CenterView::Settings {
            self.center_view = if effective_sid.is_some() {
                CenterView::Session
            } else {
                CenterView::NewAgent
            };
        }
        if let Some(sid) = effective_sid {
            self.ensure_terminal_for_session(sid);
            self.sync_model_selection_from_session(sid);
        } else {
            self.ensure_new_agent_pane(pane_id);
            self.sync_mirror_from_new_agent_pane(pane_id);
        }
    }

    pub fn cycle_focus_pane(&mut self, forward: bool) {
        let leaves = self.leaf_pane_ids();
        if leaves.len() <= 1 {
            return;
        }
        let idx = leaves
            .iter()
            .position(|&id| id == self.focused_pane_id)
            .unwrap_or(0);
        let next_idx = if forward {
            (idx + 1) % leaves.len()
        } else {
            (idx + leaves.len() - 1) % leaves.len()
        };
        self.focus_pane(leaves[next_idx]);
    }

    pub fn split_focused_pane(&mut self, axis: SplitAxis, session_id: Option<SessionId>) -> PaneId {
        self.ensure_valid_focus();
        let target = self.focused_pane_id;
        let new_id = PaneId::new();
        let valid_sid = session_id.filter(|id| self.sessions.iter().any(|s| s.id == *id));
        let split_ok = self.split_root.split_leaf(target, axis, new_id, valid_sid);
        debug_assert!(split_ok);
        if valid_sid.is_none() {
            let defaults =
                self.default_new_agent_pane_state(self.new_agent_project.clone(), SessionMode::Gui);
            self.new_agent_panes.insert(new_id, defaults);
        }
        if self.center_view == CenterView::Settings {
            self.center_view = if valid_sid.is_some() {
                CenterView::Session
            } else {
                CenterView::NewAgent
            };
        }
        self.close_popovers();
        self.focus_pane(new_id);
        new_id
    }

    pub fn split_pane(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        session_id: Option<SessionId>,
    ) -> PaneId {
        if self.split_root.find_leaf(target).is_some() {
            self.focus_pane(target);
        }
        self.split_focused_pane(axis, session_id)
    }

    pub fn open_session_in_split(&mut self, session_id: SessionId, axis: SplitAxis) -> PaneId {
        self.split_focused_pane(axis, Some(session_id))
    }

    pub fn close_pane(&mut self, pane_id: PaneId) -> bool {
        if self.pane_count() <= 1 {
            return false;
        }
        let leaves_before = self.leaf_pane_ids();
        let prev_idx = leaves_before.iter().position(|&id| id == pane_id);
        let placeholder = SplitNode::leaf(PaneId::new(), None);
        let old_root = std::mem::replace(&mut self.split_root, placeholder);
        let (maybe_root, removed) = old_root.remove_leaf(pane_id);
        if let Some(new_root) = maybe_root {
            self.split_root = new_root;
        }
        if !removed {
            return false;
        }
        if self.focused_pane_id == pane_id
            || self.split_root.find_leaf(self.focused_pane_id).is_none()
        {
            let leaves_after = self.leaf_pane_ids();
            if let Some(&next_id) = prev_idx
                .and_then(|i| leaves_after.get(i.min(leaves_after.len() - 1)))
                .or_else(|| leaves_after.first())
            {
                self.focus_pane(next_id);
            }
        }
        self.remove_new_agent_pane_state(pane_id);
        self.close_popovers();
        true
    }

    // -------------------------------------------------------------------------
    // Center View, Settings, Model Catalog & Context Menu
    // -------------------------------------------------------------------------

    pub fn open_new_agent(&mut self, project: Option<String>, mode: SessionMode) {
        self.save_current_composer_draft();
        self.ensure_valid_focus();
        let focused = self.focused_pane_id;
        if let Some((leaf_sid, show_new)) = self.split_root.find_leaf_mut(focused) {
            *leaf_sid = None;
            *show_new = true;
        }
        let normalized_project = project
            .map(|p| normalize_project_path(&p))
            .filter(|p| is_usable_workspace_path(p));
        let fresh = self.default_new_agent_pane_state(normalized_project.clone(), mode);
        if let Some(prev) = self.new_agent_panes.insert(focused, fresh) {
            cleanup_temp_draft_attachments(prev.composer_attachments);
        }
        self.selected_session_id = None;
        self.sync_mirror_from_new_agent_pane(focused);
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
            self.ensure_valid_focus();
            self.center_view = match self.pane_view(self.focused_pane_id) {
                PaneView::Session(sid) => {
                    self.selected_session_id = Some(sid);
                    CenterView::Session
                }
                PaneView::NewAgent => {
                    self.selected_session_id = None;
                    CenterView::NewAgent
                }
            };
        }
        self.close_popovers();
    }

    pub fn selected_model_option(&self) -> Option<&ModelOption> {
        self.models
            .iter()
            .find(|m| m.provider == self.selected_provider && m.id == self.selected_model_id)
            .or_else(|| {
                self.models
                    .iter()
                    .find(|m| m.provider == self.selected_provider)
            })
    }

    pub fn models_for_provider(&self, provider: AgentKind) -> Vec<&ModelOption> {
        self.models
            .iter()
            .filter(|m| m.provider == provider)
            .collect()
    }

    pub fn available_efforts_for(&self, provider: AgentKind, model_id: &str) -> &[EffortLevel] {
        self.models
            .iter()
            .find(|m| m.provider == provider && m.id == model_id)
            .map(ModelOption::available_efforts)
            .unwrap_or(&[])
    }

    pub fn available_efforts(&self) -> &[EffortLevel] {
        self.selected_model_option()
            .map(ModelOption::available_efforts)
            .unwrap_or(&[])
    }

    pub fn effective_selected_effort(&self) -> Option<EffortLevel> {
        self.selected_model_option()
            .and_then(|m| self.selected_effort.clamp_to(m.available_efforts()))
    }

    fn clamp_selected_effort(&mut self) {
        if let Some(clamped) = self.effective_selected_effort() {
            self.selected_effort = clamped;
        }
    }

    pub fn resolve_model_arg(&self) -> Option<String> {
        let model = self.selected_model_option()?;
        if self.is_model_hidden(model.provider, &model.id) {
            return None;
        }
        if model.id.is_empty() || model.id == "default" {
            return None;
        }
        if model.provider == AgentKind::Agy {
            return Some(format_agy_model_arg(model, self.selected_effort));
        }
        Some(model.id.clone())
    }

    /// Resolves an enabled model argument for `provider`, guaranteeing disabled models are never
    /// used — even implicitly via CLI defaults when a provider has disabled models.
    pub fn resolve_model_arg_for_provider(&self, provider: AgentKind) -> Option<String> {
        if matches!(provider, AgentKind::Shell | AgentKind::Mock) {
            return None;
        }
        if provider == self.selected_provider
            && !self.is_model_hidden(provider, &self.selected_model_id)
        {
            return self.resolve_model_arg();
        }
        if let Some(opt) = self.first_enabled_model_for_provider(provider) {
            if opt.id.is_empty() || opt.id == "default" {
                return None;
            }
            if opt.provider == AgentKind::Agy {
                return Some(format_agy_model_arg(opt, self.selected_effort));
            }
            return Some(opt.id.clone());
        }
        None
    }

    /// Syncs `selected_provider`, `selected_model_id`, and `selected_effort` from a GUI session.
    pub fn sync_model_selection_from_session(&mut self, sid: SessionId) {
        let Some((agent, model)) = self
            .session_by_id(sid)
            .filter(|s| s.mode == SessionMode::Gui)
            .map(|s| (s.agent, s.model.clone()))
        else {
            return;
        };
        if agent == AgentKind::Shell {
            return;
        }
        self.selected_provider = agent;
        if let Some(raw) = model.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
            let (base, parsed_effort) = parse_model_and_effort(raw);
            if !base.is_empty() {
                self.selected_model_id = base.to_string();
            }
            if let Some(eff) = parsed_effort {
                self.selected_effort = eff;
            }
            self.clamp_selected_effort();
        } else {
            self.sync_model_for_provider();
        }
    }

    /// Resolves `(friendly_model_label, optional_effort_label)` for the composer footer bar
    /// so users always see both the active model name AND effort level directly on the input bar.
    pub fn resolve_display_model_and_effort(
        &self,
        session: Option<&SessionInfo>,
    ) -> (String, Option<&'static str>) {
        if let Some(sess) = session {
            if let Some(raw) = sess
                .model
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                let (base_id, parsed_effort) = parse_model_and_effort(raw);
                let matched = self
                    .models
                    .iter()
                    .find(|m| m.provider == sess.agent && m.id == base_id)
                    .or_else(|| self.models.iter().find(|m| m.id == base_id))
                    .or_else(|| {
                        self.models
                            .iter()
                            .find(|m| m.provider == sess.agent && m.id == raw)
                    });
                let label = matched
                    .map(|m| m.label.clone())
                    .unwrap_or_else(|| base_id.to_string());
                let effort = if let Some(m) = matched {
                    if m.supports_effort {
                        parsed_effort
                            .or_else(|| self.selected_effort.clamp_to(m.available_efforts()))
                            .map(EffortLevel::label)
                    } else {
                        None
                    }
                } else {
                    let supports_effort = parsed_effort.is_some()
                        || matches!(
                            sess.agent,
                            AgentKind::Agy | AgentKind::Claude | AgentKind::Codex
                        );
                    supports_effort.then(|| parsed_effort.unwrap_or(self.selected_effort).label())
                };
                return (label, effort);
            }
            let matched = if self.selected_provider == sess.agent {
                self.selected_model_option()
            } else {
                self.models.iter().find(|m| m.provider == sess.agent)
            };
            if let Some(opt) = matched {
                return (
                    opt.label.clone(),
                    self.selected_effort
                        .clamp_to(opt.available_efforts())
                        .map(EffortLevel::label),
                );
            }
            let supports_effort = matches!(
                sess.agent,
                AgentKind::Agy | AgentKind::Claude | AgentKind::Codex
            );
            return (
                theme::provider_short(sess.agent).to_string(),
                supports_effort.then(|| self.selected_effort.label()),
            );
        }

        if let Some(opt) = self.selected_model_option() {
            (
                opt.label.clone(),
                self.selected_effort
                    .clamp_to(opt.available_efforts())
                    .map(EffortLevel::label),
            )
        } else {
            (
                theme::provider_short(self.selected_provider).to_string(),
                None,
            )
        }
    }

    pub fn format_composer_model_label(&self, session: Option<&SessionInfo>) -> String {
        let (label, effort) = self.resolve_display_model_and_effort(session);
        match effort {
            Some(eff) => format!("{label} · {eff}"),
            None => label,
        }
    }

    pub fn resolve_display_model_and_effort_for_new_agent_pane(
        &self,
        pane_id: PaneId,
    ) -> (String, Option<&'static str>) {
        let Some(pane) = self.new_agent_panes.get(&pane_id) else {
            return self.resolve_display_model_and_effort(None);
        };
        let opt = self
            .models
            .iter()
            .find(|m| m.provider == pane.provider && m.id == pane.model_id)
            .or_else(|| self.models.iter().find(|m| m.provider == pane.provider));
        if let Some(opt) = opt {
            (
                opt.label.clone(),
                pane.effort
                    .clamp_to(opt.available_efforts())
                    .map(EffortLevel::label),
            )
        } else {
            (theme::provider_short(pane.provider).to_string(), None)
        }
    }

    pub fn format_composer_model_label_for_new_agent_pane(&self, pane_id: PaneId) -> String {
        let (label, effort) = self.resolve_display_model_and_effort_for_new_agent_pane(pane_id);
        match effort {
            Some(eff) => format!("{label} · {eff}"),
            None => label,
        }
    }

    pub fn focused_session(&self) -> Option<&SessionInfo> {
        if self.center_view != CenterView::Session {
            return None;
        }
        self.pane_session(self.focused_pane_id)
            .or_else(|| self.selected_session())
    }

    pub fn model_key(provider: AgentKind, model_id: &str) -> String {
        ModelPolicyConfig::model_key(provider, model_id)
    }

    pub fn is_model_hidden(&self, provider: AgentKind, model_id: &str) -> bool {
        if matches!(provider, AgentKind::Shell | AgentKind::Mock) {
            return false;
        }
        let key = Self::model_key(provider, model_id);
        let exact = format!(
            "{}:{}",
            provider.as_str(),
            model_id.trim().to_ascii_lowercase()
        );
        self.model_prefs.hidden_models.iter().any(|k| {
            let kl = k.trim().to_ascii_lowercase();
            kl == key || kl == exact
        })
    }

    pub fn enabled_models_for_provider(&self, provider: AgentKind) -> Vec<&ModelOption> {
        self.models
            .iter()
            .filter(|m| m.provider == provider && !self.is_model_hidden(m.provider, &m.id))
            .collect()
    }

    pub fn first_enabled_model_for_provider(&self, provider: AgentKind) -> Option<&ModelOption> {
        self.recent_visible_models()
            .into_iter()
            .find(|m| m.provider == provider)
            .or_else(|| {
                self.enabled_models_for_provider(provider)
                    .into_iter()
                    .next()
            })
    }

    pub fn is_provider_completely_disabled(&self, provider: AgentKind) -> bool {
        if matches!(provider, AgentKind::Shell | AgentKind::Mock) {
            return false;
        }
        let has_catalog_models = self.models.iter().any(|m| m.provider == provider);
        has_catalog_models && self.enabled_models_for_provider(provider).is_empty()
    }

    pub fn model_policy_config(&self) -> ModelPolicyConfig {
        let mut catalog: std::collections::BTreeMap<AgentKind, Vec<String>> =
            std::collections::BTreeMap::new();
        for m in &self.models {
            if matches!(m.provider, AgentKind::Shell | AgentKind::Mock) {
                continue;
            }
            catalog.entry(m.provider).or_default().push(m.id.clone());
        }
        ModelPolicyConfig {
            disabled_models: self.model_prefs.hidden_models.clone(),
            recent_models: self.model_prefs.recent_models.clone(),
            catalog,
        }
        .sanitized()
    }

    pub fn toggle_model_hidden(&mut self, provider: AgentKind, model_id: &str) {
        let key = Self::model_key(provider, model_id);
        if let Some(pos) = self
            .model_prefs
            .hidden_models
            .iter()
            .position(|k| k.eq_ignore_ascii_case(&key))
        {
            self.model_prefs.hidden_models.remove(pos);
        } else {
            self.model_prefs.hidden_models.push(key);
            if self.selected_provider == provider
                && ModelPolicyConfig::base_model_id(&self.selected_model_id)
                    == ModelPolicyConfig::base_model_id(model_id)
            {
                self.sync_model_for_provider();
                self.sync_focused_new_agent_pane_model();
            }
        }
        self.save_preferences();
    }

    pub fn unhide_all_models(&mut self) {
        if !self.model_prefs.hidden_models.is_empty() {
            self.model_prefs.hidden_models.clear();
            self.save_preferences();
        }
    }

    pub fn set_model_group_by(&mut self, group_by: ModelGroupBy) {
        if self.model_prefs.group_by != group_by {
            self.model_prefs.group_by = group_by;
            self.save_preferences();
        }
    }

    pub fn visible_models(&self) -> Vec<&ModelOption> {
        self.models
            .iter()
            .filter(|m| !self.is_model_hidden(m.provider, &m.id))
            .collect()
    }

    pub fn recent_visible_models(&self) -> Vec<&ModelOption> {
        self.model_prefs
            .recent_models
            .iter()
            .filter_map(|key| {
                self.models.iter().find(|m| {
                    Self::model_key(m.provider, &m.id) == *key
                        && !self.is_model_hidden(m.provider, &m.id)
                })
            })
            .collect()
    }

    pub fn select_model(&mut self, provider: AgentKind, model_id: String) {
        self.apply_model_selection(provider, model_id, None);
    }

    pub fn select_model_with_effort(
        &mut self,
        provider: AgentKind,
        model_id: String,
        effort: EffortLevel,
    ) {
        self.apply_model_selection(provider, model_id, Some(effort));
    }

    fn apply_model_selection(
        &mut self,
        provider: AgentKind,
        model_id: String,
        preferred_effort: Option<EffortLevel>,
    ) {
        if self.is_model_hidden(provider, &model_id) {
            self.status_banner = Some(format!(
                "Model `{model_id}` on {} is disabled in Settings → Models.",
                provider.display_name()
            ));
            self.model_menu_open = false;
            self.model_effort_submenu = None;
            return;
        }
        self.selected_provider = provider;
        self.selected_model_id = model_id.clone();
        self.provider_user_selected = true;
        self.model_menu_open = false;
        self.model_effort_submenu = None;
        if let Some(effort) = preferred_effort {
            let allowed = self.available_efforts_for(provider, &model_id);
            if let Some(clamped) = effort.clamp_to(allowed) {
                self.selected_effort = clamped;
            }
        } else {
            self.clamp_selected_effort();
        }

        let key = Self::model_key(provider, &model_id);
        self.model_prefs.recent_models.retain(|k| k != &key);
        self.model_prefs.recent_models.insert(0, key);
        self.model_prefs.recent_models.truncate(12);
        self.sync_focused_new_agent_pane_model();
        self.save_preferences();
    }

    pub fn open_model_effort_submenu(
        &mut self,
        row_key: String,
        provider: AgentKind,
        model_id: String,
    ) {
        if self.available_efforts_for(provider, &model_id).is_empty() {
            self.model_effort_submenu = None;
            return;
        }
        self.model_effort_submenu = Some(ModelEffortSubmenu {
            row_key,
            provider,
            model_id,
        });
    }

    pub fn is_daemon_outdated(&self) -> bool {
        self.daemon_connected
            && self
                .daemon_protocol_version
                .is_some_and(|v| v < xqcode_proto::DAEMON_PROTOCOL_VERSION)
    }

    pub fn close_model_effort_submenu(&mut self) {
        self.model_effort_submenu = None;
    }

    pub fn set_effort(&mut self, effort: EffortLevel) {
        let allowed = self.available_efforts();
        if let Some(clamped) = effort.clamp_to(allowed) {
            self.selected_effort = clamped;
            self.sync_focused_new_agent_pane_model();
        }
    }

    pub fn set_new_agent_project(&mut self, project: Option<String>) {
        self.ensure_valid_focus();
        let normalized = project
            .map(|p| normalize_project_path(&p))
            .filter(|p| is_usable_workspace_path(p));
        self.new_agent_project = normalized.clone();
        let focused = self.focused_pane_id;
        if matches!(self.pane_view(focused), PaneView::NewAgent) {
            let pane = self.ensure_new_agent_pane(focused);
            pane.project = normalized;
        }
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

    pub fn resolved_new_agent_workspace_for_pane(&self, pane_id: PaneId) -> String {
        self.new_agent_panes
            .get(&pane_id)
            .map(|p| p.project.clone())
            .unwrap_or_else(|| self.new_agent_project.clone())
            .unwrap_or_else(default_home_workspace)
    }

    pub fn open_context_menu(&mut self, x: f32, y: f32, target: ContextMenuTarget) {
        self.model_menu_open = false;
        self.model_effort_submenu = None;
        self.project_menu_open = false;
        self.context_menu = Some(SidebarContextMenu { x, y, target });
    }

    pub fn close_popovers(&mut self) {
        self.model_menu_open = false;
        self.model_effort_submenu = None;
        self.project_menu_open = false;
        self.usage_popover_open = false;
        self.context_menu = None;
    }

    pub fn toggle_mega_mode(&mut self) -> bool {
        self.general_prefs.mega_mode = !self.general_prefs.mega_mode;
        self.save_preferences();
        self.general_prefs.mega_mode
    }

    pub fn save_preferences(&self) {
        if self.persist_projects {
            AppPreferences::new(
                self.terminal_prefs.clone(),
                self.general_prefs.clone(),
                self.model_prefs.clone(),
            )
            .with_thread_order(self.thread_order.iter().map(Uuid::to_string).collect())
            .with_thread_groups(self.thread_groups.clone())
            .with_project_groups(self.project_groups.clone())
            .save();
        }
    }

    fn sync_model_for_provider(&mut self) {
        if matches!(self.selected_provider, AgentKind::Shell | AgentKind::Mock) {
            return;
        }
        let already_matches = self.models.iter().any(|m| {
            m.provider == self.selected_provider
                && m.id == self.selected_model_id
                && !self.is_model_hidden(m.provider, &m.id)
        });
        if already_matches {
            self.clamp_selected_effort();
            return;
        }
        if let Some(first) = self.first_enabled_model_for_provider(self.selected_provider) {
            self.selected_model_id = first.id.clone();
            self.clamp_selected_effort();
            return;
        }
        // Current provider has ZERO enabled models: automatically switch to the first enabled
        // model across other providers so a disabled model is NEVER selected.
        if let Some((next_provider, next_id)) = self
            .visible_models()
            .first()
            .map(|m| (m.provider, m.id.clone()))
        {
            self.selected_provider = next_provider;
            self.selected_model_id = next_id;
            self.clamp_selected_effort();
        }
    }

    /// Replaces fallback model entries for any provider that returned live models from its CLI
    /// (for example `agy models`), while preserving curated defaults for CLIs that do not expose
    /// a machine-readable model list.
    pub fn merge_live_provider_models(&mut self, providers: &[ProviderStatus]) {
        for p in providers {
            if p.models.is_empty() {
                continue;
            }
            let prev_efforts: HashMap<String, Vec<EffortLevel>> = self
                .models
                .iter()
                .filter(|m| m.provider == p.agent && !m.effort_levels.is_empty())
                .map(|m| (m.id.clone(), m.effort_levels.clone()))
                .collect();
            let first_idx = self
                .models
                .iter()
                .position(|m| m.provider == p.agent)
                .unwrap_or(self.models.len());
            self.models.retain(|m| m.provider != p.agent);
            let live_opts: Vec<ModelOption> = p
                .models
                .iter()
                .map(|m| {
                    let mut effort_levels = parse_effort_levels(&m.effort_levels);
                    if effort_levels.is_empty()
                        && m.supports_effort
                        && let Some(prev) = prev_efforts.get(&m.id)
                    {
                        effort_levels = prev.clone();
                    }
                    let supports_effort = m.supports_effort || !effort_levels.is_empty();
                    ModelOption {
                        id: m.id.clone(),
                        label: m.label.clone(),
                        provider: p.agent,
                        supports_effort,
                        effort_levels,
                    }
                })
                .collect();
            let insert_at = first_idx.min(self.models.len());
            self.models.splice(insert_at..insert_at, live_opts);
        }
        self.sync_model_for_provider();
        self.clamp_selected_effort();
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

    pub fn toggle_tool_step(&mut self, id: Uuid) {
        if !self.expanded_tool_steps.remove(&id) {
            self.expanded_tool_steps.insert(id);
        }
    }

    pub fn is_tool_step_expanded(&self, id: Uuid) -> bool {
        self.expanded_tool_steps.contains(&id)
    }

    // -------------------------------------------------------------------------
    // Cursor, Selection, Undo/Redo & IME-aware Composer Editing
    // -------------------------------------------------------------------------

    fn clamp_to_char_boundary(text: &str, mut offset: usize) -> usize {
        if offset > text.len() {
            offset = text.len();
        }
        while offset > 0 && !text.is_char_boundary(offset) {
            offset -= 1;
        }
        offset
    }

    pub fn normalize_composer_selection(&mut self) {
        let start =
            Self::clamp_to_char_boundary(&self.composer_text, self.composer_selection.start);
        let end = Self::clamp_to_char_boundary(&self.composer_text, self.composer_selection.end);
        self.composer_selection = if start <= end { start..end } else { end..start };
        if self.composer_selection.is_empty() {
            self.composer_selection_reversed = false;
        }
        if let Some(ref marked) = self.composer_marked_range {
            let ms = Self::clamp_to_char_boundary(&self.composer_text, marked.start);
            let me = Self::clamp_to_char_boundary(&self.composer_text, marked.end);
            self.composer_marked_range = (ms < me).then_some(ms..me);
        }
        self.composer_cursor = self.composer_selection_head();
        self.composer_selected_all = !self.composer_text.is_empty()
            && self.composer_selection == (0..self.composer_text.len());
    }

    pub fn composer_selection_head(&self) -> usize {
        if self.composer_selection_reversed {
            self.composer_selection.start
        } else {
            self.composer_selection.end
        }
    }

    pub fn composer_selection_anchor(&self) -> usize {
        if self.composer_selection_reversed {
            self.composer_selection.end
        } else {
            self.composer_selection.start
        }
    }

    pub fn composer_has_selection(&self) -> bool {
        !self.composer_selection.is_empty()
    }

    pub fn composer_selected_text(&self) -> &str {
        let start =
            Self::clamp_to_char_boundary(&self.composer_text, self.composer_selection.start);
        let end = Self::clamp_to_char_boundary(&self.composer_text, self.composer_selection.end);
        if start < end {
            &self.composer_text[start..end]
        } else {
            ""
        }
    }

    fn push_composer_undo(&mut self) {
        const MAX_UNDO: usize = 100;
        let snap = (
            self.composer_text.clone(),
            self.composer_selection.clone(),
            self.composer_selection_reversed,
        );
        if self
            .composer_undo_stack
            .last()
            .is_some_and(|last| last.0 == snap.0)
        {
            return;
        }
        if self.composer_undo_stack.len() >= MAX_UNDO {
            self.composer_undo_stack.remove(0);
        }
        self.composer_undo_stack.push(snap);
        self.composer_redo_stack.clear();
    }

    pub fn composer_undo(&mut self) -> bool {
        self.composer_marked_range = None;
        self.composer_preferred_x = None;
        let Some((prev_text, prev_sel, prev_rev)) = self.composer_undo_stack.pop() else {
            return false;
        };
        self.composer_redo_stack.push((
            self.composer_text.clone(),
            self.composer_selection.clone(),
            self.composer_selection_reversed,
        ));
        self.composer_text = prev_text;
        self.composer_selection = prev_sel;
        self.composer_selection_reversed = prev_rev;
        self.normalize_composer_selection();
        true
    }

    pub fn composer_redo(&mut self) -> bool {
        self.composer_marked_range = None;
        self.composer_preferred_x = None;
        let Some((next_text, next_sel, next_rev)) = self.composer_redo_stack.pop() else {
            return false;
        };
        self.composer_undo_stack.push((
            self.composer_text.clone(),
            self.composer_selection.clone(),
            self.composer_selection_reversed,
        ));
        self.composer_text = next_text;
        self.composer_selection = next_sel;
        self.composer_selection_reversed = next_rev;
        self.normalize_composer_selection();
        true
    }

    pub fn composer_set_selection(&mut self, range: Range<usize>, reversed: bool) {
        self.composer_preferred_x = None;
        self.composer_selection = range;
        self.composer_selection_reversed = reversed;
        self.normalize_composer_selection();
    }

    pub fn composer_move_to(&mut self, offset: usize, select: bool) {
        self.composer_marked_range = None;
        let clamped = Self::clamp_to_char_boundary(&self.composer_text, offset);
        if select {
            let anchor = self.composer_selection_anchor();
            if clamped < anchor {
                self.composer_selection = clamped..anchor;
                self.composer_selection_reversed = true;
            } else {
                self.composer_selection = anchor..clamped;
                self.composer_selection_reversed = false;
            }
        } else {
            self.composer_selection = clamped..clamped;
            self.composer_selection_reversed = false;
        }
        self.normalize_composer_selection();
    }

    pub fn composer_replace_range(&mut self, range_utf8: Option<Range<usize>>, text: &str) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        let target = match range_utf8 {
            Some(r) => {
                let s = Self::clamp_to_char_boundary(&self.composer_text, r.start);
                let e = Self::clamp_to_char_boundary(&self.composer_text, r.end);
                if s <= e { s..e } else { e..s }
            }
            None => self
                .composer_marked_range
                .take()
                .unwrap_or_else(|| self.composer_selection.clone()),
        };
        self.composer_marked_range = None;
        self.composer_attachment_error = None;
        self.push_composer_undo();
        self.composer_text.replace_range(target.clone(), text);
        let new_pos = target.start + text.len();
        self.composer_selection = new_pos..new_pos;
        self.composer_selection_reversed = false;
        self.normalize_composer_selection();
    }

    pub fn composer_replace_and_mark(
        &mut self,
        range_utf8: Option<Range<usize>>,
        new_text: &str,
        new_selected_rel_utf8: Option<Range<usize>>,
    ) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        let had_marked = self.composer_marked_range.is_some();
        let target = match range_utf8 {
            Some(r) => {
                let s = Self::clamp_to_char_boundary(&self.composer_text, r.start);
                let e = Self::clamp_to_char_boundary(&self.composer_text, r.end);
                if s <= e { s..e } else { e..s }
            }
            None => self
                .composer_marked_range
                .take()
                .unwrap_or_else(|| self.composer_selection.clone()),
        };
        if !had_marked {
            self.push_composer_undo();
        }
        self.composer_text.replace_range(target.clone(), new_text);
        let start = target.start;
        let end = start + new_text.len();
        self.composer_marked_range = (!new_text.is_empty()).then_some(start..end);
        if let Some(rel) = new_selected_rel_utf8 {
            let s = (start + rel.start).min(end);
            let e = (start + rel.end).min(end);
            self.composer_selection = if s <= e { s..e } else { e..s };
        } else {
            self.composer_selection = end..end;
        }
        self.composer_selection_reversed = false;
        self.normalize_composer_selection();
    }

    pub fn composer_unmark(&mut self) {
        self.composer_marked_range = None;
        self.normalize_composer_selection();
    }

    pub fn composer_insert(&mut self, text: &str) {
        self.composer_replace_range(None, text);
    }

    pub fn composer_backspace(&mut self) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        self.composer_attachment_error = None;
        if !self.composer_selection.is_empty() {
            let sel = self.composer_selection.clone();
            self.push_composer_undo();
            self.composer_text.drain(sel.clone());
            self.composer_selection = sel.start..sel.start;
            self.composer_selection_reversed = false;
            self.normalize_composer_selection();
            return;
        }
        let cursor = self.composer_selection.start;
        if cursor == 0 {
            return;
        }
        let prev = prev_char_boundary(&self.composer_text, cursor);
        self.push_composer_undo();
        self.composer_text.drain(prev..cursor);
        self.composer_selection = prev..prev;
        self.normalize_composer_selection();
    }

    pub fn composer_delete_forward(&mut self) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        self.composer_attachment_error = None;
        if !self.composer_selection.is_empty() {
            let sel = self.composer_selection.clone();
            self.push_composer_undo();
            self.composer_text.drain(sel.clone());
            self.composer_selection = sel.start..sel.start;
            self.composer_selection_reversed = false;
            self.normalize_composer_selection();
            return;
        }
        let cursor = self.composer_selection.end;
        if cursor >= self.composer_text.len() {
            return;
        }
        let next = next_char_boundary(&self.composer_text, cursor);
        self.push_composer_undo();
        self.composer_text.drain(cursor..next);
        self.normalize_composer_selection();
    }

    pub fn composer_delete_word_back(&mut self) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        if !self.composer_selection.is_empty() {
            self.composer_backspace();
            return;
        }
        let cursor = self.composer_selection.start;
        if cursor == 0 {
            return;
        }
        let target = prev_word_boundary(&self.composer_text, cursor);
        self.push_composer_undo();
        self.composer_text.drain(target..cursor);
        self.composer_selection = target..target;
        self.normalize_composer_selection();
    }

    pub fn composer_delete_word_forward(&mut self) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        if !self.composer_selection.is_empty() {
            self.composer_delete_forward();
            return;
        }
        let cursor = self.composer_selection.end;
        if cursor >= self.composer_text.len() {
            return;
        }
        let target = next_word_boundary(&self.composer_text, cursor);
        self.push_composer_undo();
        self.composer_text.drain(cursor..target);
        self.normalize_composer_selection();
    }

    pub fn composer_delete_to_line_start(&mut self) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        if !self.composer_selection.is_empty() {
            self.composer_backspace();
            return;
        }
        let cursor = self.composer_selection.start;
        if cursor == 0 {
            return;
        }
        let line_start = line_start_offset(&self.composer_text, cursor);
        let target = if line_start == cursor {
            prev_char_boundary(&self.composer_text, cursor)
        } else {
            line_start
        };
        self.push_composer_undo();
        self.composer_text.drain(target..cursor);
        self.composer_selection = target..target;
        self.normalize_composer_selection();
    }

    pub fn composer_move_left_ext(&mut self, select: bool, by_word: bool) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        if !select && !self.composer_selection.is_empty() && !by_word {
            let s = self.composer_selection.start;
            self.composer_selection = s..s;
            self.composer_selection_reversed = false;
            self.normalize_composer_selection();
            return;
        }
        let head = self.composer_selection_head();
        let next = if by_word {
            prev_word_boundary(&self.composer_text, head)
        } else {
            prev_char_boundary(&self.composer_text, head)
        };
        self.composer_move_to(next, select);
    }

    pub fn composer_move_right_ext(&mut self, select: bool, by_word: bool) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        if !select && !self.composer_selection.is_empty() && !by_word {
            let e = self.composer_selection.end;
            self.composer_selection = e..e;
            self.composer_selection_reversed = false;
            self.normalize_composer_selection();
            return;
        }
        let head = self.composer_selection_head();
        let next = if by_word {
            next_word_boundary(&self.composer_text, head)
        } else {
            next_char_boundary(&self.composer_text, head)
        };
        self.composer_move_to(next, select);
    }

    pub fn composer_move_left(&mut self) {
        self.composer_move_left_ext(false, false);
    }

    pub fn composer_move_right(&mut self) {
        self.composer_move_right_ext(false, false);
    }

    pub fn composer_move_line_start(&mut self, select: bool) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        let head = self.composer_selection_head();
        let start = line_start_offset(&self.composer_text, head);
        self.composer_move_to(start, select);
    }

    pub fn composer_move_line_end(&mut self, select: bool) {
        self.normalize_composer_selection();
        self.composer_preferred_x = None;
        let head = self.composer_selection_head();
        let end = line_end_offset(&self.composer_text, head);
        self.composer_move_to(end, select);
    }

    pub fn composer_move_home(&mut self) {
        self.composer_preferred_x = None;
        self.composer_move_to(0, false);
    }

    pub fn composer_move_end(&mut self) {
        self.composer_preferred_x = None;
        let len = self.composer_text.len();
        self.composer_move_to(len, false);
    }

    pub fn composer_move_doc_start(&mut self, select: bool) {
        self.composer_preferred_x = None;
        self.composer_move_to(0, select);
    }

    pub fn composer_move_doc_end(&mut self, select: bool) {
        self.composer_preferred_x = None;
        let len = self.composer_text.len();
        self.composer_move_to(len, select);
    }

    pub fn composer_select_all(&mut self) {
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        let len = self.composer_text.len();
        self.composer_selection = 0..len;
        self.composer_selection_reversed = false;
        self.normalize_composer_selection();
    }

    pub fn composer_select_word_at(&mut self, offset: usize) {
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        let clamped = Self::clamp_to_char_boundary(&self.composer_text, offset);
        let range = word_range_at(&self.composer_text, clamped);
        self.composer_selection = range;
        self.composer_selection_reversed = false;
        self.normalize_composer_selection();
    }

    pub fn composer_select_line_at(&mut self, offset: usize) {
        self.composer_preferred_x = None;
        self.composer_marked_range = None;
        let clamped = Self::clamp_to_char_boundary(&self.composer_text, offset);
        let start = line_start_offset(&self.composer_text, clamped);
        let end = line_end_offset(&self.composer_text, clamped);
        self.composer_selection = start..end;
        self.composer_selection_reversed = false;
        self.normalize_composer_selection();
    }

    pub fn composer_cut_selected(&mut self) -> Option<String> {
        self.normalize_composer_selection();
        if self.composer_selection.is_empty() {
            return None;
        }
        let sel = self.composer_selection.clone();
        let cut = self.composer_text[sel.clone()].to_string();
        self.push_composer_undo();
        self.composer_text.drain(sel.clone());
        self.composer_selection = sel.start..sel.start;
        self.composer_selection_reversed = false;
        self.composer_marked_range = None;
        self.normalize_composer_selection();
        Some(cut)
    }

    pub fn composer_clear(&mut self) -> String {
        self.composer_cursor = 0;
        self.composer_selected_all = false;
        self.composer_selection = 0..0;
        self.composer_selection_reversed = false;
        self.composer_marked_range = None;
        self.composer_selecting = false;
        self.composer_scroll_y = 0.0;
        self.composer_preferred_x = None;
        self.composer_undo_stack.clear();
        self.composer_redo_stack.clear();
        std::mem::take(&mut self.composer_text)
    }

    pub fn add_composer_attachment(&mut self, att: DraftAttachment) -> Result<(), String> {
        if self.composer_attachments.iter().any(|a| a.path == att.path) {
            let msg = format!("'{}' is already attached.", att.name);
            self.composer_attachment_error = Some(msg.clone());
            return Err(msg);
        }
        if let Err(err) = validate_attachment_count(self.composer_attachments.len() + 1) {
            let msg = err.to_string();
            self.composer_attachment_error = Some(msg.clone());
            return Err(msg);
        }
        if att.size_bytes > MAX_ATTACHMENT_BYTES {
            let msg = format!(
                "'{}' ({}) exceeds max size of {}.",
                att.name,
                format_attachment_size(att.size_bytes),
                format_attachment_size(MAX_ATTACHMENT_BYTES)
            );
            self.composer_attachment_error = Some(msg.clone());
            return Err(msg);
        }
        let current_total = self
            .composer_attachments
            .iter()
            .try_fold(0u64, |acc, a| acc.checked_add(a.size_bytes))
            .unwrap_or(u64::MAX);
        let new_total = current_total.saturating_add(att.size_bytes);
        if new_total > MAX_MESSAGE_ATTACHMENTS_BYTES {
            let msg = format!(
                "Total attachment size ({}) exceeds limit of {} per message.",
                format_attachment_size(new_total),
                format_attachment_size(MAX_MESSAGE_ATTACHMENTS_BYTES)
            );
            self.composer_attachment_error = Some(msg.clone());
            return Err(msg);
        }
        self.composer_attachments.push(att);
        self.composer_attachment_error = None;
        Ok(())
    }

    pub fn remove_composer_attachment(&mut self, id: Uuid) -> Option<DraftAttachment> {
        let idx = self.composer_attachments.iter().position(|a| a.id == id)?;
        self.composer_attachment_error = None;
        Some(self.composer_attachments.remove(idx))
    }

    pub fn take_composer_attachments(&mut self) -> Vec<DraftAttachment> {
        self.composer_attachment_error = None;
        std::mem::take(&mut self.composer_attachments)
    }

    pub fn clear_composer_attachment_error(&mut self) {
        self.composer_attachment_error = None;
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
        let draft = self.composer_clear();
        let attachments = self.take_composer_attachments();
        if let Some(prev_id) = self.selected_session_id {
            if draft.is_empty() {
                self.composer_drafts.remove(&prev_id);
            } else {
                self.composer_drafts.insert(prev_id, draft);
            }
            if attachments.is_empty() {
                self.composer_attachment_drafts.remove(&prev_id);
            } else {
                self.composer_attachment_drafts.insert(prev_id, attachments);
            }
        } else if matches!(self.pane_view(self.focused_pane_id), PaneView::NewAgent) {
            let focused = self.focused_pane_id;
            let pane = self.ensure_new_agent_pane(focused);
            pane.composer_text = draft;
            let prev_attachments = std::mem::replace(&mut pane.composer_attachments, attachments);
            cleanup_temp_draft_attachments(prev_attachments);
        } else {
            cleanup_temp_draft_attachments(attachments);
        }
    }

    fn restore_composer_draft(&mut self, id: Option<SessionId>) {
        if let Some(sid) = id {
            self.composer_text = self.composer_drafts.get(&sid).cloned().unwrap_or_default();
            self.composer_attachments = self
                .composer_attachment_drafts
                .get(&sid)
                .cloned()
                .unwrap_or_default();
        } else if let Some(pane) = self.new_agent_panes.get(&self.focused_pane_id) {
            self.composer_text = pane.composer_text.clone();
            self.composer_attachments = pane.composer_attachments.clone();
        } else {
            self.composer_text.clear();
            self.composer_attachments.clear();
        }
        self.composer_attachment_error = None;
        let len = self.composer_text.len();
        self.composer_selection = len..len;
        self.composer_selection_reversed = false;
        self.composer_marked_range = None;
        self.composer_selecting = false;
        self.composer_scroll_y = 0.0;
        self.composer_preferred_x = None;
        self.composer_undo_stack.clear();
        self.composer_redo_stack.clear();
        self.normalize_composer_selection();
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
        self.ensure_valid_focus();
        let prev_pane_id = self.focused_pane_id;
        let prev_was_new_agent = self.selected_session_id.is_none()
            && matches!(self.pane_view(prev_pane_id), PaneView::NewAgent);
        if self.selected_session_id != Some(id) {
            self.save_current_composer_draft();
            self.restore_composer_draft(Some(id));
            self.status_banner = None;
        }
        if let Some((leaf_sid, show_new)) = self.split_root.find_leaf_mut(prev_pane_id) {
            *leaf_sid = Some(id);
            *show_new = false;
        }
        if prev_was_new_agent {
            self.remove_new_agent_pane_state(prev_pane_id);
        }
        self.selected_session_id = Some(id);
        self.center_view = CenterView::Session;
        self.close_popovers();
        self.ensure_terminal_for_session(id);
        self.sync_model_selection_from_session(id);
    }

    pub fn upsert_session(&mut self, session: SessionInfo) {
        if session.role != SessionRole::Assistant {
            self.ensure_project_registered(&session.workspace_path);
        }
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

    pub fn close_session(&mut self, session_id: SessionId) {
        self.remove_session(session_id);
    }

    pub fn remove_session(&mut self, session_id: SessionId) {
        self.sessions.retain(|s| s.id != session_id);
        self.messages.remove(&session_id);
        self.streaming_thought.remove(&session_id);
        self.streaming_reply.remove(&session_id);
        self.pending_interactions.remove(&session_id);
        self.plan_expanded_overrides.remove(&session_id);
        self.interaction_text_drafts.remove(&session_id);
        if self.active_interaction_input == Some(session_id) {
            self.active_interaction_input = None;
        }
        self.terminals.remove(&session_id);
        self.composer_drafts.remove(&session_id);
        if let Some(removed_atts) = self.composer_attachment_drafts.remove(&session_id) {
            cleanup_temp_draft_attachments(removed_atts);
        }
        if self.selected_session_id == Some(session_id) {
            let active_atts = self.take_composer_attachments();
            cleanup_temp_draft_attachments(active_atts);
        }
        self.hydrated_terminals.remove(&session_id);
        self.thread_order.retain(|&id| id != session_id);
        self.multi_selected_sessions.remove(&session_id);
        if self.last_clicked_session_id == Some(session_id) {
            self.last_clicked_session_id = None;
        }
        let sid_str = session_id.to_string();
        let mut groups_changed = false;
        for group in &mut self.thread_groups {
            let before = group.session_ids.len();
            group.session_ids.retain(|id| id != &sid_str);
            if group.session_ids.len() != before {
                groups_changed = true;
            }
        }
        let before_groups = self.thread_groups.len();
        self.thread_groups.retain(|g| !g.session_ids.is_empty());
        if self.thread_groups.len() != before_groups {
            groups_changed = true;
        }
        if groups_changed {
            self.save_preferences();
        }
        if self.renaming_session_id == Some(session_id) {
            self.cancel_rename_session();
        }

        // Reconcile any split panes displaying the closed session.
        let mut leaves = Vec::new();
        self.split_root.leaves_with_sessions(&mut leaves);
        let affected_panes: Vec<PaneId> = leaves
            .into_iter()
            .filter_map(|(pane_id, sid, _)| (sid == Some(session_id)).then_some(pane_id))
            .collect();

        for pane_id in affected_panes {
            if self.pane_count() > 1 {
                self.close_pane(pane_id);
            } else {
                let next_id = self.visible_sessions().first().map(|s| s.id);
                if let Some((leaf_sid, show_new)) = self.split_root.find_leaf_mut(pane_id) {
                    *leaf_sid = next_id;
                    *show_new = next_id.is_none();
                }
                self.selected_session_id = next_id;
                if next_id.is_none() {
                    self.ensure_new_agent_pane(pane_id);
                    if pane_id == self.focused_pane_id {
                        self.sync_mirror_from_new_agent_pane(pane_id);
                    }
                } else {
                    self.remove_new_agent_pane_state(pane_id);
                }
                self.restore_composer_draft(next_id);
                if self.center_view != CenterView::Settings {
                    self.center_view = if next_id.is_some() {
                        CenterView::Session
                    } else {
                        CenterView::NewAgent
                    };
                }
            }
        }

        self.ensure_valid_focus();
        if self.selected_session_id == Some(session_id) {
            let next_id = match self.pane_view(self.focused_pane_id) {
                PaneView::Session(sid) => Some(sid),
                PaneView::NewAgent => self.visible_sessions().first().map(|s| s.id),
            };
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
        self.feed_terminal_bytes_inner(session_id, bytes, true);
    }

    pub fn feed_live_terminal_bytes(&mut self, session_id: SessionId, bytes: &[u8]) {
        self.feed_terminal_bytes_inner(session_id, bytes, false);
    }

    fn feed_terminal_bytes_inner(
        &mut self,
        session_id: SessionId,
        bytes: &[u8],
        discard_pty_writes: bool,
    ) {
        let osc_events = {
            let term = self
                .terminals
                .entry(session_id)
                .or_insert_with(|| TerminalPaneState::new(96, 26));
            let events = term.feed_bytes(bytes);
            if discard_pty_writes {
                let _ = term.take_pty_writes();
            }
            events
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
        self.sync_focused_new_agent_pane_model();
    }

    pub fn set_provider(&mut self, agent: AgentKind) {
        self.selected_provider = agent;
        self.provider_user_selected = true;
        self.sync_model_for_provider();
        self.sync_focused_new_agent_pane_model();
    }

    pub fn set_transport(&mut self, transport: RemoteTransport) {
        self.save_current_composer_draft();
        self.active_transport = transport;
        let next_id = self.visible_sessions().first().map(|s| s.id);
        self.ensure_valid_focus();
        let focused = self.focused_pane_id;
        if let Some((leaf_sid, show_new)) = self.split_root.find_leaf_mut(focused) {
            *leaf_sid = next_id;
            *show_new = next_id.is_none();
        }
        if next_id.is_none() {
            self.ensure_new_agent_pane(focused);
            self.sync_mirror_from_new_agent_pane(focused);
        } else {
            self.remove_new_agent_pane_state(focused);
        }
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
        let current_usable = self
            .providers
            .iter()
            .any(|p| p.agent == self.selected_provider && p.installed)
            && !self.is_provider_completely_disabled(self.selected_provider);
        if self.provider_user_selected && current_usable {
            self.sync_model_for_provider();
            return;
        }
        let enabled_providers: Vec<ProviderStatus> = self
            .providers
            .iter()
            .filter(|p| !self.is_provider_completely_disabled(p.agent))
            .cloned()
            .collect();
        if let Some(best) = pick_preferred_installed_provider(&enabled_providers) {
            self.selected_provider = best;
            self.sync_model_for_provider();
        } else {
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
                id: "open_assistant",
                title: "Shepherd · App Assistant",
                subtitle: "Open the app-wide root assistant across all projects, threads, and memory",
                shortcut: "SHPD",
            },
            CommandAction {
                id: "toggle_one_for_all",
                title: "Toggle One-for-All Shared Knowledge",
                subtitle: "Enable or disable shared MCP servers, skills, and memory across agents",
                shortcut: "OFA",
            },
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
                id: "split_right",
                title: "Split Pane Right",
                subtitle: "Split the focused center pane side-by-side (mix Chat & Terminal)",
                shortcut: "Cmd+D",
            },
            CommandAction {
                id: "split_down",
                title: "Split Pane Down",
                subtitle: "Split the focused center pane vertically (mix Chat & Terminal)",
                shortcut: "Cmd+Shift+D",
            },
            CommandAction {
                id: "close_pane",
                title: "Close Focused Pane",
                subtitle: "Close the focused split pane while keeping other panes open",
                shortcut: "Cmd+Shift+W",
            },
            CommandAction {
                id: "focus_next_pane",
                title: "Focus Next Pane",
                subtitle: "Cycle focus to the next split pane in the center layout",
                shortcut: "Cmd+]",
            },
            CommandAction {
                id: "move_pane_forward",
                title: "Swap / Move Focused Pane Forward",
                subtitle: "Swap the focused split pane with the next pane in the layout",
                shortcut: "Cmd+Shift+]",
            },
            CommandAction {
                id: "move_pane_backward",
                title: "Swap / Move Focused Pane Backward",
                subtitle: "Swap the focused split pane with the previous pane in the layout",
                shortcut: "Cmd+Shift+[",
            },
            CommandAction {
                id: "equalize_splits",
                title: "Equalize Splits",
                subtitle: "Reset all split-pane dividers to equal 50/50 proportions",
                shortcut: "Cmd+Shift+=",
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
                if !connected {
                    self.daemon_protocol_version = None;
                }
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
                    .filter(|s| s.role != SessionRole::Assistant)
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
                // Clean any split panes pointing to sessions that no longer exist.
                let mut leaves = Vec::new();
                self.split_root.leaves_with_sessions(&mut leaves);
                for (pane_id, sid, show_new) in leaves {
                    if !show_new && sid.is_some_and(|id| !visible_ids.contains(&id)) {
                        if self.pane_count() > 1 {
                            self.close_pane(pane_id);
                        } else if let Some((leaf_sid, leaf_show_new)) =
                            self.split_root.find_leaf_mut(pane_id)
                        {
                            *leaf_sid = visible_ids.first().copied();
                            *leaf_show_new = leaf_sid.is_none();
                            if *leaf_show_new {
                                self.ensure_new_agent_pane(pane_id);
                            } else {
                                self.remove_new_agent_pane_state(pane_id);
                            }
                        }
                    }
                }
                self.ensure_valid_focus();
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
                self.merge_live_provider_models(&providers);
                self.providers = providers;
                self.auto_pick_installed_provider();
            }
            BridgeNotification::RemotesLoaded(remotes) => {
                self.remotes = remotes;
            }
            BridgeNotification::DaemonStatusLoaded(info) => {
                self.daemon_protocol_version = Some(info.protocol_version);
                if info.protocol_version < xqcode_proto::DAEMON_PROTOCOL_VERSION {
                    self.status_banner = Some(
                        "Connected to an outdated xqcd daemon (missing attachments & exact model effort levels). Use Quit Completely (App + Daemon) and relaunch xQcode."
                            .to_string(),
                    );
                }
                self.merge_live_provider_models(&info.providers);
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
                        attachments: Vec::new(),
                        metadata: None,
                        created_at: Utc::now(),
                    });
                }
                self.status_banner = Some("Handoff completed".to_string());
            }
            BridgeNotification::RollbackAck(swarm_id) => {
                self.status_banner = Some(format!("Swarm rollback completed ({swarm_id})"));
            }
            BridgeNotification::ProjectsLoaded(projects) => {
                self.merge_daemon_projects(projects);
            }
            BridgeNotification::OneForAllLoaded(config) => {
                self.one_for_all = config;
            }
            BridgeNotification::UsageLimitsLoaded { config, snapshots } => {
                self.usage_limits = config;
                self.merge_usage_snapshots(snapshots);
                self.usage_refreshing = false;
            }
            BridgeNotification::ModelPolicyLoaded(_) => {}
            BridgeNotification::MemoriesLoaded(memories) => {
                self.shared_memories = memories;
            }
            BridgeNotification::MemorySaved(entry) => {
                upsert_memory(&mut self.shared_memories, entry);
            }
            BridgeNotification::MemoryDeleted(id) => {
                self.shared_memories.retain(|m| m.id != id);
            }
            BridgeNotification::PairingTicketCreated(ticket) => {
                self.status_banner = Some(format!(
                    "Pairing QR ready for {} — expires {}",
                    ticket.host_name,
                    ticket.expires_at.format("%H:%M:%S UTC")
                ));
                self.pairing_ticket = Some(ticket);
            }
            BridgeNotification::PairedDevicesLoaded(devices) => {
                self.paired_devices = devices;
            }
            BridgeNotification::PairedDeviceRevoked(device_id) => {
                self.mark_paired_device_revoked(device_id);
            }
            BridgeNotification::VoiceStatusLoaded(status) => {
                self.apply_voice_status(status);
            }
            BridgeNotification::VoiceCaptureFailed(msg) => {
                self.voice_status.recording = false;
                self.status_banner = Some(voice_unavailable_banner(&msg));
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
                // Auto-open an Emergency Meeting room when spawned from the currently viewed orchestrator,
                // or select the first visible top-level session when nothing is selected.
                let auto_open_meeting = role == SessionRole::Meeting
                    && meeting_orch.is_some()
                    && self.selected_session_id == meeting_orch;
                let auto_select_first = self.selected_session_id.is_none()
                    && parent_id.is_none()
                    && self.visible_sessions().iter().any(|s| s.id == id);
                if auto_open_meeting || auto_select_first {
                    self.select_session(id);
                }
            }
            DaemonEvent::SessionUpdated { session } => {
                let updated_id = session.id;
                if !matches!(session.state, AgentState::Blocked { .. }) {
                    self.pending_interactions.remove(&updated_id);
                    self.interaction_text_drafts.remove(&updated_id);
                    if self.active_interaction_input == Some(updated_id) {
                        self.active_interaction_input = None;
                    }
                }
                if matches!(
                    session.state,
                    AgentState::Idle | AgentState::Done { .. } | AgentState::Error { .. }
                ) {
                    self.streaming_thought.remove(&session.id);
                    self.streaming_reply.remove(&session.id);
                }
                self.upsert_session(session);
                if self.selected_session_id == Some(updated_id) {
                    self.sync_model_selection_from_session(updated_id);
                }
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
                    self.feed_live_terminal_bytes(session_id, &bytes);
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
                    attachments: Vec::new(),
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
            DaemonEvent::ProjectsUpdated { projects } => {
                self.merge_daemon_projects(projects);
            }
            DaemonEvent::OneForAllUpdated { config } => {
                self.one_for_all = config;
            }
            DaemonEvent::UsageLimitsUpdated { config, snapshots } => {
                self.usage_limits = config;
                self.merge_usage_snapshots(snapshots);
                self.usage_refreshing = false;
            }
            DaemonEvent::ModelPolicyUpdated { .. } => {}
            DaemonEvent::InteractionRequested { interaction } => {
                let sid = interaction.session_id;
                self.pending_interactions.insert(sid, interaction);
            }
            DaemonEvent::InteractionResolved {
                session_id,
                request_id,
            } => {
                if self
                    .pending_interactions
                    .get(&session_id)
                    .is_some_and(|p| p.request_id == request_id)
                {
                    self.pending_interactions.remove(&session_id);
                    self.interaction_text_drafts.remove(&session_id);
                    if self.active_interaction_input == Some(session_id) {
                        self.active_interaction_input = None;
                    }
                }
            }
            DaemonEvent::PlanUpdated { session_id, steps } => {
                if let Some(session) = self.sessions.iter_mut().find(|s| s.id == session_id) {
                    session.plan = steps;
                    session.updated_at = Utc::now();
                }
            }
            DaemonEvent::MemoryUpdated { entry } => {
                upsert_memory(&mut self.shared_memories, entry);
            }
            DaemonEvent::MemoryDeleted { id } => {
                self.shared_memories.retain(|m| m.id != id);
            }
            DaemonEvent::PairedDevicesUpdated { devices } => {
                self.paired_devices = devices;
            }
            DaemonEvent::VoiceCaptureStateChanged { status } => {
                self.apply_voice_status(status);
            }
            DaemonEvent::VoiceTranscriptReady {
                raw_transcript,
                normalized_prompt,
                session_id,
            } => {
                self.apply_voice_transcript(&raw_transcript, &normalized_prompt, session_id);
            }
        }
    }

    pub fn merge_usage_snapshots(&mut self, incoming: Vec<ProviderUsageSnapshot>) {
        for snap in incoming {
            if let Some(existing) = self
                .usage_snapshots
                .iter_mut()
                .find(|s| s.agent == snap.agent)
            {
                *existing = snap;
            } else {
                self.usage_snapshots.push(snap);
            }
        }
    }

    pub fn usage_snapshot_for(&self, agent: AgentKind) -> Option<&ProviderUsageSnapshot> {
        self.usage_snapshots.iter().find(|s| s.agent == agent)
    }

    // -------------------------------------------------------------------------
    // Party Mode, Remote Pairing & Voice Push-to-Talk
    // -------------------------------------------------------------------------

    /// Whether the currently selected thread (in the Session view) has Party Mode enabled.
    pub fn party_mode_active(&self) -> bool {
        self.center_view == CenterView::Session
            && self.selected_session().is_some_and(|s| s.party_mode)
    }

    /// Optimistically flips a session's Party Mode locally; returns the new value.
    pub fn toggle_party_mode_local(&mut self, session_id: SessionId) -> Option<bool> {
        let sess = self.sessions.iter_mut().find(|s| s.id == session_id)?;
        sess.party_mode = !sess.party_mode;
        Some(sess.party_mode)
    }

    pub fn active_paired_device_count(&self) -> usize {
        self.paired_devices.iter().filter(|d| !d.revoked).count()
    }

    pub fn mark_paired_device_revoked(&mut self, device_id: Uuid) -> bool {
        match self
            .paired_devices
            .iter_mut()
            .find(|d| d.device_id == device_id)
        {
            Some(dev) => {
                dev.revoked = true;
                true
            }
            None => false,
        }
    }

    fn apply_voice_status(&mut self, status: VoiceCaptureStatus) {
        if !status.stt_available && (status.recording || self.voice_status.recording) {
            self.status_banner = Some(voice_unavailable_banner(
                "no speech-to-text provider detected",
            ));
        }
        self.voice_status = status;
    }

    /// Inserts a finished voice transcript into the matching composer (focused or background draft).
    /// An identical transcript delivered twice within a few seconds (RPC reply + broadcast event)
    /// is applied only once. Returns `true` when text was inserted.
    pub fn apply_voice_transcript(
        &mut self,
        raw_transcript: &str,
        normalized_prompt: &str,
        session_id: Option<SessionId>,
    ) -> bool {
        self.voice_status.recording = false;
        let text = if normalized_prompt.trim().is_empty() {
            raw_transcript.trim()
        } else {
            normalized_prompt.trim()
        };
        if text.is_empty() {
            self.status_banner =
                Some("Voice capture finished, but no speech was recognized.".to_string());
            return false;
        }
        let now = Utc::now();
        if let Some((prev, at)) = &self.last_voice_transcript
            && prev == text
            && (now - *at).num_seconds().abs() < 5
        {
            return false;
        }
        self.last_voice_transcript = Some((text.to_string(), now));

        let targets_focused = session_id.is_none()
            || session_id == self.selected_session_id
            || self.center_view != CenterView::Session;
        if targets_focused {
            self.composer_move_end();
            if !self.composer_text.is_empty() && !self.composer_text.ends_with(char::is_whitespace)
            {
                self.composer_insert(" ");
            }
            self.composer_insert(text);
        } else if let Some(sid) = session_id {
            let draft = self.composer_drafts.entry(sid).or_default();
            if !draft.is_empty() && !draft.ends_with(char::is_whitespace) {
                draft.push(' ');
            }
            draft.push_str(text);
        }
        self.status_banner = Some(format!(
            "Voice transcript ready: \"{}\"",
            truncate_for_banner(text, 72)
        ));
        true
    }
}

fn voice_unavailable_banner(reason: &str) -> String {
    let clean_reason = reason.replace('`', "");
    format!(
        "Voice capture unavailable ({clean_reason}). Install a recorder (brew install sox or ffmpeg) and a speech-to-text CLI (whisper-cli), then press ⌘⇧V again."
    )
}

fn truncate_for_banner(text: &str, max_chars: usize) -> String {
    let mut out: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        out.push('…');
    }
    out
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

pub fn is_ephemeral_worktree_path(path: &str) -> bool {
    path.contains("/.xqcode/worktrees/") || path.contains("\\.xqcode\\worktrees\\")
}

/// Maps an ephemeral swarm worktree path (`<repo>/.xqcode/worktrees/<swarm>/<worker>`) back to
/// its parent repository root (`<repo>`), leaving normal project paths unchanged.
pub fn canonical_project_root(path: &str) -> String {
    let trimmed = path.trim();
    if let Some((prefix, _)) = trimmed.split_once("/.xqcode/worktrees/") {
        let clean = prefix.trim_end_matches('/');
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    if let Some((prefix, _)) = trimmed.split_once("\\.xqcode\\worktrees\\") {
        let clean = prefix.trim_end_matches('\\');
        if !clean.is_empty() {
            return clean.to_string();
        }
    }
    normalize_project_path(trimmed)
}

fn is_usable_workspace_path(path: &str) -> bool {
    let trimmed = path.trim();
    !trimmed.is_empty() && trimmed != "/" && !is_ephemeral_worktree_path(trimmed)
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

fn is_home_dir_path(path: &str) -> bool {
    dirs::home_dir().is_some_and(|h| {
        normalize_project_path(&h.to_string_lossy()) == normalize_project_path(path)
    })
}

fn resolve_initial_workspace(initial: &str, recent_projects: &[ProjectEntry]) -> String {
    let normalized = normalize_project_path(initial);
    if is_usable_workspace_path(&normalized) && !is_home_dir_path(&normalized) {
        return normalized;
    }
    // Pure string lookup (no synchronous filesystem stat on the main thread before window open):
    // prefer the user's most recent non-home project over `/` or `$HOME`.
    if let Some(first) = recent_projects
        .iter()
        .map(|p| normalize_project_path(&p.path))
        .find(|p| is_usable_workspace_path(p) && !is_home_dir_path(p))
    {
        return first;
    }
    if is_usable_workspace_path(&normalized) {
        return normalized;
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

#[derive(Clone, Copy, PartialEq, Eq)]
enum CharClass {
    Whitespace,
    Word,
    Cjk,
    Punct,
}

fn classify_char(ch: char) -> CharClass {
    if ch.is_whitespace() {
        CharClass::Whitespace
    } else if matches!(
        ch,
        '\u{3040}'..='\u{30FF}'
            | '\u{3400}'..='\u{4DBF}'
            | '\u{4E00}'..='\u{9FFF}'
            | '\u{AC00}'..='\u{D7AF}'
            | '\u{F900}'..='\u{FAFF}'
            | '\u{20000}'..='\u{2FA1F}'
    ) {
        CharClass::Cjk
    } else if ch.is_alphanumeric() || ch == '_' {
        CharClass::Word
    } else {
        CharClass::Punct
    }
}

fn prev_word_boundary(s: &str, mut pos: usize) -> usize {
    pos = pos.min(s.len());
    while pos > 0 && !s.is_char_boundary(pos) {
        pos -= 1;
    }
    // Skip any whitespace immediately left of cursor.
    while pos > 0 {
        let prev = prev_char_boundary(s, pos);
        let ch = s[prev..pos].chars().next().unwrap();
        if ch == '\n' || !ch.is_whitespace() {
            break;
        }
        pos = prev;
    }
    if pos == 0 {
        return 0;
    }
    let prev = prev_char_boundary(s, pos);
    let ch = s[prev..pos].chars().next().unwrap();
    if ch == '\n' {
        return prev;
    }
    let target_class = classify_char(ch);
    pos = prev;
    while pos > 0 {
        let p = prev_char_boundary(s, pos);
        let c = s[p..pos].chars().next().unwrap();
        if c == '\n' || classify_char(c) != target_class {
            break;
        }
        pos = p;
    }
    pos
}

fn next_word_boundary(s: &str, mut pos: usize) -> usize {
    pos = pos.min(s.len());
    while pos < s.len() && !s.is_char_boundary(pos) {
        pos += 1;
    }
    while pos < s.len() {
        let next = next_char_boundary(s, pos);
        let ch = s[pos..next].chars().next().unwrap();
        if ch == '\n' || !ch.is_whitespace() {
            break;
        }
        pos = next;
    }
    if pos >= s.len() {
        return s.len();
    }
    let next = next_char_boundary(s, pos);
    let ch = s[pos..next].chars().next().unwrap();
    if ch == '\n' {
        return next;
    }
    let target_class = classify_char(ch);
    pos = next;
    while pos < s.len() {
        let n = next_char_boundary(s, pos);
        let c = s[pos..n].chars().next().unwrap();
        if c == '\n' || classify_char(c) != target_class {
            break;
        }
        pos = n;
    }
    pos
}

fn word_range_at(s: &str, mut offset: usize) -> Range<usize> {
    if s.is_empty() {
        return 0..0;
    }
    offset = offset.min(s.len());
    while offset > 0 && !s.is_char_boundary(offset) {
        offset -= 1;
    }
    let pivot = if offset < s.len() {
        offset
    } else {
        prev_char_boundary(s, offset)
    };
    let pivot_next = next_char_boundary(s, pivot);
    let ch = s[pivot..pivot_next].chars().next().unwrap();
    if ch == '\n' {
        return pivot..pivot_next;
    }
    let cls = classify_char(ch);
    let mut start = pivot;
    while start > 0 {
        let p = prev_char_boundary(s, start);
        let c = s[p..start].chars().next().unwrap();
        if c == '\n' || classify_char(c) != cls {
            break;
        }
        start = p;
    }
    let mut end = pivot_next;
    while end < s.len() {
        let n = next_char_boundary(s, end);
        let c = s[end..n].chars().next().unwrap();
        if c == '\n' || classify_char(c) != cls {
            break;
        }
        end = n;
    }
    start..end
}

fn line_start_offset(s: &str, mut offset: usize) -> usize {
    offset = offset.min(s.len());
    while offset > 0 && !s.is_char_boundary(offset) {
        offset -= 1;
    }
    s[..offset].rfind('\n').map(|i| i + 1).unwrap_or(0)
}

fn line_end_offset(s: &str, mut offset: usize) -> usize {
    offset = offset.min(s.len());
    while offset > 0 && !s.is_char_boundary(offset) {
        offset -= 1;
    }
    s[offset..]
        .find('\n')
        .map(|rel| offset + rel)
        .unwrap_or(s.len())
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

fn upsert_memory(memories: &mut Vec<MemoryEntry>, entry: MemoryEntry) {
    if let Some(existing) = memories.iter_mut().find(|m| m.id == entry.id) {
        *existing = entry;
    } else {
        memories.insert(0, entry);
    }
}

/// Formats total turn/group elapsed milliseconds as a human-friendly `"42s"`, `"3m 12s"`, or `"1h 5m"`.
pub fn format_worked_duration(ms: u64) -> String {
    if ms < 1_000 {
        return "<1s".to_string();
    }
    let total_secs = (ms + 500) / 1_000;
    let hours = total_secs / 3_600;
    let mins = (total_secs % 3_600) / 60;
    let secs = total_secs % 60;
    if hours > 0 {
        if mins == 0 {
            format!("{hours}h")
        } else {
            format!("{hours}h {mins}m")
        }
    } else if mins > 0 {
        if secs == 0 {
            format!("{mins}m")
        } else {
            format!("{mins}m {secs}s")
        }
    } else {
        format!("{secs}s")
    }
}

/// Formats individual tool step latency (`"0.5s"`, `"<0.1s"`, `"12s"`, `"1m 4s"`).
pub fn format_step_duration(ms: u64) -> String {
    if ms < 50 {
        "<0.1s".to_string()
    } else if ms < 1_000 {
        format!("{:.1}s", ms as f64 / 1_000.0)
    } else {
        format_worked_duration(ms)
    }
}

/// Returns true when `s` is empty whitespace or an empty JSON object `{}`.
pub fn is_empty_json_object_text(s: &str) -> bool {
    let trimmed = s.trim();
    trimmed.is_empty() || trimmed == "{}"
}

/// Extracts a concise single-line target/command preview from a tool call's metadata or JSON args.
pub fn summarize_tool_call_args(
    name: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
) -> Option<String> {
    summarize_tool_call_args_in_workspace(name, content, metadata, None)
}

/// Like [`summarize_tool_call_args`], but shortens absolute paths inside `workspace_path` and
/// appends `:start-end` line ranges for file tools (e.g. `Cargo.toml:1-5`).
pub fn summarize_tool_call_args_in_workspace(
    name: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    workspace_path: Option<&str>,
) -> Option<String> {
    summarize_tool_call_args_with_limit(name, content, metadata, workspace_path, Some(110))
}

/// Returns the full unwrapped single-line summary for an expanded tool step with no ellipsis truncation.
pub fn full_tool_call_summary_in_workspace(
    name: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    workspace_path: Option<&str>,
) -> Option<String> {
    summarize_tool_call_args_with_limit(name, content, metadata, workspace_path, None)
}

fn summarize_tool_call_args_with_limit(
    name: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    workspace_path: Option<&str>,
    max_chars: Option<usize>,
) -> Option<String> {
    let maybe_trunc = |s: &str| match max_chars {
        Some(limit) => truncate_single_line(s, limit),
        None => s.to_string(),
    };
    let parsed_owned;
    let obj = if let Some(m) = metadata.and_then(|v| v.as_object()) {
        m
    } else {
        parsed_owned = serde_json::from_str::<serde_json::Value>(content).ok()?;
        parsed_owned.as_object()?
    };
    if obj.is_empty() {
        return None;
    }

    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "update_steps" | "update_plan" | "todowrite" | "todo_write" | "write_todos"
    ) && let Some(arr) = obj
        .get("steps")
        .or_else(|| obj.get("todos"))
        .or_else(|| obj.get("plan"))
        .and_then(|v| v.as_array())
    {
        let count = arr.len();
        return Some(if count == 1 {
            "1 step".to_string()
        } else {
            format!("{count} steps")
        });
    }

    for key in ["CommandLine", "command", "cmd"] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
            let compact = val.split_whitespace().collect::<Vec<_>>().join(" ");
            if !compact.is_empty() {
                return Some(maybe_trunc(&compact));
            }
        }
    }

    for key in [
        "TargetFile",
        "Path",
        "path",
        "file_path",
        "AbsolutePath",
        "SearchPath",
        "DirectoryPath",
    ] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
            let trimmed = val.trim();
            if !trimmed.is_empty() {
                let short = relativize_to_workspace(trimmed, workspace_path);
                let line_suffix = format_line_range_suffix(obj);
                let formatted = format!("{short}{line_suffix}");
                return Some(maybe_trunc(&formatted));
            }
        }
    }

    for key in [
        "Query",
        "query",
        "url",
        "pattern",
        "toolSummary",
        "Prompt",
        "prompt",
        "message",
        "topic",
    ] {
        if let Some(val) = obj.get(key).and_then(|v| v.as_str()) {
            let compact = val.split_whitespace().collect::<Vec<_>>().join(" ");
            if !compact.is_empty() {
                return Some(maybe_trunc(&compact));
            }
        }
    }

    // Fallback: summarize first scalar entry without rendering raw `{}`.
    for (k, v) in obj {
        let preview = match v {
            serde_json::Value::String(s) => s.split_whitespace().collect::<Vec<_>>().join(" "),
            serde_json::Value::Number(n) => n.to_string(),
            serde_json::Value::Bool(b) => b.to_string(),
            _ => continue,
        };
        if !preview.is_empty() {
            return Some(maybe_trunc(&format!("{k}: {preview}")));
        }
    }
    None
}

/// Returns an optional expandable args body for a tool step, omitting redundant JSON when the
/// single-line header summary already tells the full story (e.g. `read_file Cargo.toml:1-5`).
pub fn tool_call_detail_body(
    name: &str,
    content: &str,
    metadata: Option<&serde_json::Value>,
    has_summary: bool,
) -> Option<String> {
    let lower = name.trim().to_ascii_lowercase();
    if matches!(
        lower.as_str(),
        "read_file"
            | "view_file"
            | "read"
            | "list_dir"
            | "find_by_name"
            | "update_steps"
            | "update_plan"
            | "todowrite"
            | "todo_write"
            | "write_todos"
    ) && has_summary
    {
        return None;
    }

    let parsed_owned;
    let obj = if let Some(m) = metadata.and_then(|v| v.as_object()) {
        Some(m)
    } else {
        parsed_owned = serde_json::from_str::<serde_json::Value>(content).ok();
        parsed_owned.as_ref().and_then(|v| v.as_object())
    };

    if let Some(map) = obj {
        if map.is_empty() {
            return None;
        }
        // For shell commands, show the raw command (no JSON wrapper) only when multi-line.
        // Single-line commands already expand in full in the step header when toggled open.
        for key in ["CommandLine", "command", "cmd"] {
            if let Some(cmd) = map.get(key).and_then(|v| v.as_str()) {
                let trimmed = cmd.trim();
                if trimmed.contains('\n') {
                    return Some(trimmed.to_string());
                }
                return None;
            }
        }
        // For file edits/writes, omit redundant JSON when the header already names the target path.
        if has_summary
            && matches!(
                lower.as_str(),
                "edit_file"
                    | "write_file"
                    | "edit"
                    | "write"
                    | "sed_file"
                    | "replace_file_content"
                    | "multi_replace_file_content"
                    | "write_to_file"
            )
        {
            return None;
        }
        if has_summary && map.len() <= 2 {
            return None;
        }
    }

    let trimmed = content.trim();
    if is_empty_json_object_text(trimmed) {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn relativize_to_workspace(raw_path: &str, workspace_path: Option<&str>) -> String {
    let Some(ws) = workspace_path
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(|s| s.trim_end_matches('/'))
    else {
        return raw_path.to_string();
    };
    if ws.is_empty() {
        return raw_path.to_string();
    }
    if raw_path == ws {
        return ".".to_string();
    }
    if let Some(rel) = raw_path.strip_prefix(ws).and_then(|r| r.strip_prefix('/'))
        && !rel.is_empty()
    {
        return rel.to_string();
    }
    raw_path.to_string()
}

fn format_line_range_suffix(obj: &serde_json::Map<String, serde_json::Value>) -> String {
    let start = obj
        .get("StartLine")
        .or_else(|| obj.get("start_line"))
        .and_then(|v| v.as_u64());
    let end = obj
        .get("EndLine")
        .or_else(|| obj.get("end_line"))
        .and_then(|v| v.as_u64());
    match (start, end) {
        (Some(s), Some(e)) if s == e => format!(":{s}"),
        (Some(s), Some(e)) => format!(":{s}-{e}"),
        (Some(s), None) => format!(":{s}+"),
        (None, Some(e)) => format!(":1-{e}"),
        (None, None) => String::new(),
    }
}

fn truncate_single_line(s: &str, max_chars: usize) -> String {
    if s.chars().count() <= max_chars {
        return s.to_string();
    }
    let mut end = s.len();
    for (i, (byte_idx, _)) in s.char_indices().enumerate() {
        if i == max_chars {
            end = byte_idx;
            break;
        }
    }
    format!("{}…", s[..end].trim_end())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xqcode_proto::{GitFileChange, KnowledgeMode, QuotaPolicy, UsageTelemetry};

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
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            worktree_branch: None,
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(workspace_path.to_string()),
            resume_command: None,
            plan: Vec::new(),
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
        state.upsert_session(make_session(
            "idle",
            "/tmp/xqc",
            SessionMode::Gui,
            AgentState::Idle,
        ));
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
                models: Vec::new(),
            },
            ProviderStatus {
                agent: AgentKind::Agy,
                binary_name: "agy".into(),
                installed: false,
                binary_path: None,
                version: None,
                models: Vec::new(),
            },
            ProviderStatus {
                agent: AgentKind::Claude,
                binary_name: "claude".into(),
                installed: true,
                binary_path: Some("/usr/local/bin/claude".into()),
                version: Some("1.0".into()),
                models: Vec::new(),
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
                attachments: Vec::new(),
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
            attachments: Vec::new(),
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
        // Gemini 4 Neon tops out at xhigh, so Max clamps to xhigh instead of emitting `::max`.
        assert_eq!(state.selected_effort, EffortLevel::XHigh);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-xhigh")
        );

        // Orchestrator has a fixed reasoning budget: no effort suffix and set_effort is a no-op.
        state.select_model(AgentKind::Agy, "gemini-pro-orchestrator-neon".into());
        assert!(state.available_efforts().is_empty());
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-pro-orchestrator-neon")
        );
        let prev_effort = state.selected_effort;
        state.set_effort(EffortLevel::Low);
        assert_eq!(state.selected_effort, prev_effort);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-pro-orchestrator-neon")
        );

        // A live Agy model that explicitly advertises `max` still resolves to `::max`.
        state.merge_live_provider_models(&[ProviderStatus {
            agent: AgentKind::Agy,
            binary_name: "agy".into(),
            installed: true,
            binary_path: Some("/usr/local/bin/agy".into()),
            version: None,
            models: vec![
                xqcode_proto::ProviderModelInfo {
                    id: "gemini-helium".into(),
                    label: "Gemini Helium".into(),
                    supports_effort: true,
                    effort_levels: vec![
                        "low".into(),
                        "medium".into(),
                        "high".into(),
                        "xhigh".into(),
                    ],
                },
                xqcode_proto::ProviderModelInfo {
                    id: "future-max-model".into(),
                    label: "Future Max Model".into(),
                    supports_effort: true,
                    effort_levels: vec!["low".into(), "high".into(), "max".into()],
                },
            ],
        }]);
        state.select_model(AgentKind::Agy, "gemini-helium".into());
        state.set_effort(EffortLevel::Max);
        assert_eq!(state.selected_effort, EffortLevel::XHigh);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-helium-xhigh")
        );
        state.select_model(AgentKind::Agy, "future-max-model".into());
        state.set_effort(EffortLevel::Max);
        assert_eq!(state.selected_effort, EffortLevel::Max);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("future-max-model::max")
        );
        // Switching back to gemini-helium clamps Max down to XHigh.
        state.select_model(AgentKind::Agy, "gemini-helium".into());
        assert_eq!(state.selected_effort, EffortLevel::XHigh);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-helium-xhigh")
        );

        // Selecting a model updates provider, model id, and closes the menu.
        state.model_menu_open = true;
        state.select_model(AgentKind::Claude, "claude-opus-5-5".into());
        assert!(!state.model_menu_open);
        assert_eq!(state.selected_provider, AgentKind::Claude);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("claude-opus-5-5")
        );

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
    fn effort_submenu_and_stale_daemon_protocol_invariants() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);

        // Default catalog includes Gemini Helium without Max.
        let helium_efforts = state.available_efforts_for(AgentKind::Agy, "gemini-helium");
        assert_eq!(
            helium_efforts,
            &[
                EffortLevel::Low,
                EffortLevel::Medium,
                EffortLevel::High,
                EffortLevel::XHigh,
            ]
        );

        // Stale Agy response omitting `effort_levels` preserves existing levels and never adds Max.
        state.merge_live_provider_models(&[ProviderStatus {
            agent: AgentKind::Agy,
            binary_name: "agy".into(),
            installed: true,
            binary_path: Some("/usr/local/bin/agy".into()),
            version: None,
            models: vec![
                xqcode_proto::ProviderModelInfo {
                    id: "gemini-helium".into(),
                    label: "Gemini Helium".into(),
                    supports_effort: true,
                    effort_levels: Vec::new(),
                },
                xqcode_proto::ProviderModelInfo {
                    id: "brand-new-agy-model".into(),
                    label: "Brand New Agy".into(),
                    supports_effort: true,
                    effort_levels: Vec::new(),
                },
            ],
        }]);
        assert!(!state
            .available_efforts_for(AgentKind::Agy, "gemini-helium")
            .contains(&EffortLevel::Max));
        assert!(!state
            .available_efforts_for(AgentKind::Agy, "brand-new-agy-model")
            .contains(&EffortLevel::Max));

        // Selecting model + effort atomically chooses BOTH target model and effort, and closes menu/submenu.
        state.model_menu_open = true;
        state.open_model_effort_submenu("recent-0".into(), AgentKind::Agy, "gemini-helium".into());
        assert!(state.model_effort_submenu.is_some());
        state.select_model_with_effort(AgentKind::Agy, "brand-new-agy-model".into(), EffortLevel::Low);
        assert!(!state.model_menu_open);
        assert!(state.model_effort_submenu.is_none());
        assert_eq!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.selected_model_id, "brand-new-agy-model");
        assert_eq!(state.selected_effort, EffortLevel::Low);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("brand-new-agy-model-low")
        );

        // Selecting Max on an Agy model without Max clamps cleanly to XHigh.
        state.select_model_with_effort(AgentKind::Agy, "gemini-helium".into(), EffortLevel::Max);
        assert_eq!(state.selected_model_id, "gemini-helium");
        assert_eq!(state.selected_effort, EffortLevel::XHigh);

        // Fixed-budget model never opens an effort submenu.
        state.merge_live_provider_models(&[ProviderStatus {
            agent: AgentKind::Agy,
            binary_name: "agy".into(),
            installed: true,
            binary_path: Some("/usr/local/bin/agy".into()),
            version: None,
            models: vec![xqcode_proto::ProviderModelInfo {
                id: "gemini-pro-orchestrator-neon".into(),
                label: "Orchestrator (Neon)".into(),
                supports_effort: false,
                effort_levels: Vec::new(),
            }],
        }]);
        state.open_model_effort_submenu(
            "group-0-0".into(),
            AgentKind::Agy,
            "gemini-pro-orchestrator-neon".into(),
        );
        assert!(state.model_effort_submenu.is_none());

        // Stale DaemonStatusLoaded (protocol_version = 0) raises an actionable warning banner.
        state.status_banner = None;
        state.apply_bridge_notification(BridgeNotification::DaemonStatusLoaded(
            xqcode_proto::DaemonStatusInfo {
                version: "0.1.0".into(),
                protocol_version: 0,
                pid: 123,
                socket_path: "/tmp/xqcd.sock".into(),
                artifact_server_url: None,
                active_sessions: 0,
                active_swarms: 0,
                uptime_secs: 1,
                providers: Vec::new(),
                remotes: Vec::new(),
            },
        ));
        assert!(
            state
                .status_banner
                .as_deref()
                .is_some_and(|b| b.contains("outdated xqcd daemon")),
            "expected stale daemon banner, got {:?}",
            state.status_banner
        );

        // Up-to-date DaemonStatusLoaded does not raise the warning banner.
        state.daemon_connected = true;
        state.status_banner = None;
        state.apply_bridge_notification(BridgeNotification::DaemonStatusLoaded(
            xqcode_proto::DaemonStatusInfo {
                version: "0.1.0".into(),
                protocol_version: 0,
                pid: 123,
                socket_path: "/tmp/xqcd.sock".into(),
                artifact_server_url: None,
                active_sessions: 0,
                active_swarms: 0,
                uptime_secs: 1,
                providers: Vec::new(),
                remotes: Vec::new(),
            },
        ));
        assert!(state.is_daemon_outdated());

        state.status_banner = None;
        state.apply_bridge_notification(BridgeNotification::DaemonStatusLoaded(
            xqcode_proto::DaemonStatusInfo {
                version: "0.1.0".into(),
                protocol_version: xqcode_proto::DAEMON_PROTOCOL_VERSION,
                pid: 123,
                socket_path: "/tmp/xqcd.sock".into(),
                artifact_server_url: None,
                active_sessions: 0,
                active_swarms: 0,
                uptime_secs: 1,
                providers: Vec::new(),
                remotes: Vec::new(),
            },
        ));
        assert!(!state.is_daemon_outdated());
        assert!(state.status_banner.is_none());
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

    #[test]
    fn model_visibility_mru_ordering_and_grouping_preferences_work() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        assert_eq!(
            SettingsTab::all(),
            &[
                SettingsTab::General,
                SettingsTab::Models,
                SettingsTab::Usage,
                SettingsTab::Terminal,
                SettingsTab::Remote
            ]
        );
        assert_eq!(SettingsTab::Models.label(), "Models");
        assert_eq!(SettingsTab::Usage.label(), "Usage Limits");
        assert_eq!(model_provider_group_label(AgentKind::Codex), "OpenAI");
        assert_eq!(model_provider_group_label(AgentKind::Claude), "Claude");
        assert_eq!(model_provider_group_label(AgentKind::Agy), "Antigravity");
        assert_eq!(model_provider_group_label(AgentKind::Pi), "Pi");
        assert_eq!(model_provider_group_label(AgentKind::OpenCode), "OpenCode");

        let total = state.models.len();
        assert_eq!(state.visible_models().len(), total);
        assert!(state.recent_visible_models().is_empty());
        assert_eq!(state.model_prefs.group_by, ModelGroupBy::Provider);

        // Selecting models records MRU order with most-recently-used first and deduplicates.
        state.select_model(AgentKind::Codex, "gpt-6.3".into());
        state.select_model(AgentKind::Claude, "claude-opus-5-5".into());
        state.select_model(AgentKind::Agy, "gemini-4-neon".into());
        state.select_model(AgentKind::Codex, "gpt-6.3".into());
        let recent_keys: Vec<String> = state
            .recent_visible_models()
            .iter()
            .map(|m| WorkspaceState::model_key(m.provider, &m.id))
            .collect();
        assert_eq!(
            recent_keys,
            vec![
                "codex:gpt-6.3".to_string(),
                "agy:gemini-4-neon".to_string(),
                "claude:claude-opus-5-5".to_string(),
            ]
        );

        // Hiding the currently selected model removes it from visible + recent lists
        // and auto-selects the first remaining visible model.
        state.toggle_model_hidden(AgentKind::Codex, "gpt-6.3");
        assert!(state.is_model_hidden(AgentKind::Codex, "gpt-6.3"));
        assert_eq!(state.visible_models().len(), total - 1);
        assert_eq!(
            state
                .recent_visible_models()
                .iter()
                .map(|m| WorkspaceState::model_key(m.provider, &m.id))
                .collect::<Vec<_>>(),
            vec![
                "agy:gemini-4-neon".to_string(),
                "claude:claude-opus-5-5".to_string(),
            ]
        );
        assert_ne!(
            WorkspaceState::model_key(state.selected_provider, &state.selected_model_id),
            "codex:gpt-6.3"
        );

        // Toggling hidden off restores visibility; unhide_all_models clears all hidden items.
        state.toggle_model_hidden(AgentKind::Claude, "claude-sonnet-4-6");
        assert_eq!(state.visible_models().len(), total - 2);
        state.unhide_all_models();
        assert_eq!(state.visible_models().len(), total);
        assert!(!state.is_model_hidden(AgentKind::Codex, "gpt-6.3"));

        // Grouping switches cleanly between Provider and None.
        state.set_model_group_by(ModelGroupBy::None);
        assert_eq!(state.model_prefs.group_by, ModelGroupBy::None);
        state.set_model_group_by(ModelGroupBy::Provider);
        assert_eq!(state.model_prefs.group_by, ModelGroupBy::Provider);

        // MRU list is capped at 12 unique entries.
        for i in 0..15 {
            let m = &state.models[i % state.models.len()];
            let (p, id) = (m.provider, m.id.clone());
            state.select_model(p, id);
        }
        assert!(state.model_prefs.recent_models.len() <= 12);
    }

    #[test]
    fn split_panes_mix_chat_terminal_new_agent_and_compute_exact_fractions() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let chat = make_session("chat-1", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let term = make_session(
            "term-1",
            "/tmp/xqc",
            SessionMode::Terminal,
            AgentState::Idle,
        );
        let chat_id = chat.id;
        let term_id = term.id;
        state.upsert_session(chat);
        state.upsert_session(term);

        // Start with 1 pane showing Chat.
        state.select_session(chat_id);
        let p_left = state.focused_pane_id;
        assert_eq!(state.pane_count(), 1);
        assert_eq!(state.pane_width_height_fraction(p_left), (1.0, 1.0));
        assert_eq!(state.pane_view(p_left), PaneView::Session(chat_id));

        // Split horizontally -> Chat left | Terminal right.
        let p_top_right = state.open_session_in_split(term_id, SplitAxis::Horizontal);
        assert_eq!(state.pane_count(), 2);
        assert_eq!(state.focused_pane_id, p_top_right);
        assert_eq!(state.selected_session_id, Some(term_id));
        assert_eq!(state.center_view, CenterView::Session);
        assert_eq!(state.pane_width_height_fraction(p_left), (0.5, 1.0));
        assert_eq!(state.pane_width_height_fraction(p_top_right), (0.5, 1.0));

        // Split right pane vertically -> Chat left | Terminal top-right / New Agent bottom-right.
        let p_bottom_right = state.split_focused_pane(SplitAxis::Vertical, None);
        assert_eq!(state.pane_count(), 3);
        assert_eq!(state.focused_pane_id, p_bottom_right);
        assert_eq!(state.selected_session_id, None);
        assert_eq!(state.center_view, CenterView::NewAgent);
        assert_eq!(state.pane_view(p_bottom_right), PaneView::NewAgent);

        let (wl, hl) = state.pane_width_height_fraction(p_left);
        let (wtr, htr) = state.pane_width_height_fraction(p_top_right);
        let (wbr, hbr) = state.pane_width_height_fraction(p_bottom_right);
        assert!((wl - 0.5).abs() < 1e-4 && (hl - 1.0).abs() < 1e-4);
        assert!((wtr - 0.5).abs() < 1e-4 && (htr - 0.5).abs() < 1e-4);
        assert!((wbr - 0.5).abs() < 1e-4 && (hbr - 0.5).abs() < 1e-4);
        assert!(((wl * hl) + (wtr * htr) + (wbr * hbr) - 1.0).abs() < 1e-4);

        // Cycle focus forward & backward syncs selected_session_id & center_view.
        state.cycle_focus_pane(true);
        assert_eq!(state.focused_pane_id, p_left);
        assert_eq!(state.selected_session_id, Some(chat_id));
        assert_eq!(state.center_view, CenterView::Session);

        state.cycle_focus_pane(true);
        assert_eq!(state.focused_pane_id, p_top_right);
        assert_eq!(state.selected_session_id, Some(term_id));

        state.cycle_focus_pane(false);
        assert_eq!(state.focused_pane_id, p_left);

        // Opening and closing Settings preserves the full 3-pane split tree intact.
        state.open_settings(SettingsTab::Terminal);
        assert_eq!(state.center_view, CenterView::Settings);
        assert_eq!(state.pane_count(), 3);
        state.close_settings();
        assert_eq!(state.center_view, CenterView::Session);
        assert_eq!(state.pane_count(), 3);
        assert_eq!(state.focused_pane_id, p_left);

        // Closing panes collapses the tree cleanly and refuses to close the last remaining pane.
        assert!(state.close_pane(p_bottom_right));
        assert_eq!(state.pane_count(), 2);
        assert!(state.close_pane(p_left));
        assert_eq!(state.pane_count(), 1);
        assert_eq!(state.focused_pane_id, p_top_right);
        assert_eq!(state.selected_session_id, Some(term_id));
        assert!(!state.close_pane(p_top_right));
        assert_eq!(state.pane_count(), 1);

        // Command palette exposes split pane commands.
        let ids: Vec<&str> = WorkspaceState::all_commands()
            .into_iter()
            .map(|c| c.id)
            .collect();
        for expected in [
            "split_right",
            "split_down",
            "close_pane",
            "focus_next_pane",
            "equalize_splits",
        ] {
            assert!(ids.contains(&expected), "missing command {expected}");
        }
    }

    #[test]
    fn closing_session_shown_in_split_pane_cleans_up_tree_without_dangling_ids() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let chat = make_session("chat-1", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let term = make_session(
            "term-1",
            "/tmp/xqc",
            SessionMode::Terminal,
            AgentState::Idle,
        );
        let chat_id = chat.id;
        let term_id = term.id;
        state.upsert_session(chat);
        state.upsert_session(term);

        state.select_session(chat_id);
        let p_left = state.focused_pane_id;
        let _p_right = state.open_session_in_split(term_id, SplitAxis::Horizontal);
        assert_eq!(state.pane_count(), 2);

        // Closing Terminal session collapses its split pane and focuses remaining Chat pane.
        state.close_session(term_id);
        assert_eq!(state.pane_count(), 1);
        assert_eq!(state.focused_pane_id, p_left);
        assert_eq!(state.selected_session_id, Some(chat_id));
        assert_eq!(state.pane_view(p_left), PaneView::Session(chat_id));

        // Open the same Chat session in 2 panes, then close it -> collapses to 1 clean NewAgent pane.
        let _p_dup = state.open_session_in_split(chat_id, SplitAxis::Vertical);
        assert_eq!(state.pane_count(), 2);
        state.close_session(chat_id);
        assert_eq!(state.pane_count(), 1);
        assert!(state.split_root.find_leaf(state.focused_pane_id).is_some());
        assert_eq!(state.pane_view(state.focused_pane_id), PaneView::NewAgent);
        assert_eq!(state.selected_session_id, None);
        assert_eq!(state.center_view, CenterView::NewAgent);
    }

    #[test]
    fn split_tree_bfs_model_check_proves_all_invariants() {
        use std::collections::{HashSet, VecDeque};

        #[derive(Clone, PartialEq, Eq, Hash)]
        enum CanonNode {
            Leaf {
                is_focused: bool,
                session_idx: Option<u8>,
                show_new_agent: bool,
            },
            Split {
                axis: SplitAxis,
                ratio_milli: u16,
                first: Box<CanonNode>,
                second: Box<CanonNode>,
            },
        }

        #[derive(Clone, PartialEq, Eq, Hash)]
        struct CanonState {
            active_mask: u8,
            center_view: CenterView,
            selected_idx: Option<u8>,
            tree: CanonNode,
        }

        #[derive(Clone)]
        struct StateSnap {
            sessions: Vec<SessionInfo>,
            selected_session_id: Option<SessionId>,
            center_view: CenterView,
            split_root: SplitNode,
            focused_pane_id: PaneId,
        }

        fn canonicalize_node(
            node: &SplitNode,
            focused: PaneId,
            session_ids: &[SessionId],
        ) -> CanonNode {
            match node {
                SplitNode::Leaf {
                    id,
                    session_id,
                    show_new_agent,
                } => CanonNode::Leaf {
                    is_focused: *id == focused,
                    session_idx: session_id.and_then(|sid| {
                        session_ids.iter().position(|&x| x == sid).map(|i| i as u8)
                    }),
                    show_new_agent: *show_new_agent,
                },
                SplitNode::Split {
                    axis,
                    ratio,
                    first,
                    second,
                    ..
                } => CanonNode::Split {
                    axis: *axis,
                    ratio_milli: (*ratio * 1000.0).round() as u16,
                    first: Box::new(canonicalize_node(first, focused, session_ids)),
                    second: Box::new(canonicalize_node(second, focused, session_ids)),
                },
            }
        }

        fn canonicalize(state: &WorkspaceState, all_sids: &[SessionId]) -> CanonState {
            let mut active_mask = 0u8;
            for (idx, sid) in all_sids.iter().enumerate() {
                if state.sessions.iter().any(|s| s.id == *sid) {
                    active_mask |= 1 << idx;
                }
            }
            let selected_idx = state
                .selected_session_id
                .and_then(|sid| all_sids.iter().position(|&x| x == sid).map(|i| i as u8));
            CanonState {
                active_mask,
                center_view: state.center_view,
                selected_idx,
                tree: canonicalize_node(&state.split_root, state.focused_pane_id, all_sids),
            }
        }

        fn capture(state: &WorkspaceState) -> StateSnap {
            StateSnap {
                sessions: state.sessions.clone(),
                selected_session_id: state.selected_session_id,
                center_view: state.center_view,
                split_root: state.split_root.clone(),
                focused_pane_id: state.focused_pane_id,
            }
        }

        fn restore(state: &mut WorkspaceState, snap: &StateSnap) {
            state.sessions = snap.sessions.clone();
            state.selected_session_id = snap.selected_session_id;
            state.center_view = snap.center_view;
            state.split_root = snap.split_root.clone();
            state.focused_pane_id = snap.focused_pane_id;
            state.composer_drafts.clear();
        }

        fn assert_invariants(state: &mut WorkspaceState) {
            let leaves = state.leaf_pane_ids();
            assert!(!leaves.is_empty(), "split tree must always have >= 1 leaf");
            assert_eq!(leaves.len(), state.pane_count());

            // Invariant 1: focused_pane_id always exists in leaf_pane_ids().
            assert!(
                leaves.contains(&state.focused_pane_id),
                "focused_pane_id {:?} missing from leaves {:?}",
                state.focused_pane_id,
                leaves
            );

            // Invariant 2: zero dangling SessionIds in any leaf pane (or selected_session_id).
            let active_ids: HashSet<SessionId> = state.sessions.iter().map(|s| s.id).collect();
            let mut leaf_entries = Vec::new();
            state.split_root.leaves_with_sessions(&mut leaf_entries);
            for (pane_id, sid, _show_new) in &leaf_entries {
                if let Some(id) = sid {
                    assert!(
                        active_ids.contains(id),
                        "dangling SessionId {id:?} in leaf pane {pane_id:?}"
                    );
                }
            }
            if let Some(sel) = state.selected_session_id {
                assert!(
                    active_ids.contains(&sel),
                    "dangling selected_session_id {sel:?}"
                );
            }

            // Invariant 3: exact area-fraction conservation == 1.0 within 1e-5, and ratios in [0.15, 0.85].
            let mut ratios = Vec::new();
            state.split_root.split_ratios(&mut ratios);
            for (split_id, ratio) in ratios {
                assert!(
                    (MIN_SPLIT_RATIO..=MAX_SPLIT_RATIO).contains(&ratio),
                    "split {split_id:?} ratio {ratio} out of [{MIN_SPLIT_RATIO}, {MAX_SPLIT_RATIO}]"
                );
            }
            let mut total_area = 0.0f32;
            for &leaf_id in &leaves {
                let (w, h) = state.pane_width_height_fraction(leaf_id);
                assert!(w > 0.0 && h > 0.0, "non-positive pane fraction ({w}, {h})");
                total_area += w * h;
            }
            assert!(
                (total_area - 1.0).abs() < 1e-5,
                "area-fraction sum {total_area} != 1.0 for {} leaves",
                leaves.len()
            );

            // Invariant 4: toggling Settings open and closed leaves split_root and focused_pane_id unchanged.
            let before_snap = capture(state);
            let saved_root = state.split_root.clone();
            let saved_focus = state.focused_pane_id;
            if state.center_view == CenterView::Settings {
                state.close_settings();
                assert_eq!(state.split_root, saved_root);
                assert_eq!(state.focused_pane_id, saved_focus);
                state.open_settings(SettingsTab::General);
                assert_eq!(state.split_root, saved_root);
                assert_eq!(state.focused_pane_id, saved_focus);
            } else {
                state.open_settings(SettingsTab::General);
                assert_eq!(state.split_root, saved_root);
                assert_eq!(state.focused_pane_id, saved_focus);
                state.close_settings();
                assert_eq!(state.split_root, saved_root);
                assert_eq!(state.focused_pane_id, saved_focus);
            }
            restore(state, &before_snap);
        }

        const MAX_PANES: usize = 4;
        const MAX_BFS_DEPTH: usize = 4;

        let mut ws = WorkspaceState::new_with_projects("/tmp/xqc-bfs", Vec::new(), false);
        let chat = make_session("chat-1", "/tmp/xqc-bfs", SessionMode::Gui, AgentState::Idle);
        let term = make_session(
            "term-1",
            "/tmp/xqc-bfs",
            SessionMode::Terminal,
            AgentState::Idle,
        );
        let chat_id = chat.id;
        let term_id = term.id;
        let all_sids = [chat_id, term_id];
        ws.upsert_session(chat);
        ws.upsert_session(term);
        ws.select_session(chat_id);

        // Sanity-check ratio clamping at extreme bounds.
        {
            let snap = capture(&ws);
            let _ = ws.split_focused_pane(SplitAxis::Horizontal, Some(term_id));
            let split_id = ws.split_node_ids()[0];
            assert!(ws.set_split_ratio(split_id, 0.01));
            assert_eq!(
                ws.pane_width_height_fraction(ws.leaf_pane_ids()[0]).0,
                MIN_SPLIT_RATIO
            );
            assert!(ws.set_split_ratio(split_id, 0.99));
            assert_eq!(
                ws.pane_width_height_fraction(ws.leaf_pane_ids()[0]).0,
                MAX_SPLIT_RATIO
            );
            assert!(!ws.set_split_ratio(split_id, f32::NAN));
            ws.equalize_splits();
            assert_eq!(ws.pane_width_height_fraction(ws.leaf_pane_ids()[0]).0, 0.5);
            restore(&mut ws, &snap);
        }

        assert_invariants(&mut ws);

        let initial_canon = canonicalize(&ws, &all_sids);
        let initial_snap = capture(&ws);
        let mut visited: HashSet<CanonState> = HashSet::new();
        visited.insert(initial_canon);

        let mut queue: VecDeque<(StateSnap, usize)> = VecDeque::new();
        queue.push_back((initial_snap, 0));

        let mut transitions_checked: usize = 0;
        let mut max_panes_reached: usize = 1;
        let mut saw_non_half_ratio = false;

        while let Some((snap, depth)) = queue.pop_front() {
            if depth >= MAX_BFS_DEPTH {
                continue;
            }

            let pane_count = snap.split_root.leaf_count();
            let active_sids: Vec<SessionId> = snap.sessions.iter().map(|s| s.id).collect();
            let mut split_ids = Vec::new();
            snap.split_root.split_ids(&mut split_ids);

            let mut try_next =
                |ws: &mut WorkspaceState, mutate: &mut dyn FnMut(&mut WorkspaceState)| {
                    restore(ws, &snap);
                    mutate(ws);
                    transitions_checked += 1;
                    assert_invariants(ws);
                    max_panes_reached = max_panes_reached.max(ws.pane_count());
                    let mut ratios = Vec::new();
                    ws.split_root.split_ratios(&mut ratios);
                    if ratios.iter().any(|(_, r)| (*r - 0.5).abs() > 1e-3) {
                        saw_non_half_ratio = true;
                    }
                    let canon = canonicalize(ws, &all_sids);
                    if visited.insert(canon) {
                        queue.push_back((capture(ws), depth + 1));
                    }
                };

            // SplitRight & SplitDown (both empty NewAgent and attaching an active session)
            if pane_count < MAX_PANES {
                try_next(&mut ws, &mut |s| {
                    s.split_focused_pane(SplitAxis::Horizontal, None);
                });
                try_next(&mut ws, &mut |s| {
                    s.split_focused_pane(SplitAxis::Vertical, None);
                });
                if let Some(&sid) = active_sids.last() {
                    try_next(&mut ws, &mut |s| {
                        s.split_focused_pane(SplitAxis::Horizontal, Some(sid));
                    });
                }
                if let Some(&sid) = active_sids.first() {
                    try_next(&mut ws, &mut |s| {
                        s.split_focused_pane(SplitAxis::Vertical, Some(sid));
                    });
                }
            }

            // FocusNext & FocusPrev
            try_next(&mut ws, &mut |s| s.cycle_focus_pane(true));
            try_next(&mut ws, &mut |s| s.cycle_focus_pane(false));

            // ClosePane
            try_next(&mut ws, &mut |s| {
                let target = s.focused_pane_id;
                s.close_pane(target);
            });

            // CloseSession for every active session
            for &sid in &active_sids {
                try_next(&mut ws, &mut |s| s.close_session(sid));
            }

            // SetSplitRatio(0.25 / 0.75) on each existing split node
            for &split_id in &split_ids {
                try_next(&mut ws, &mut |s| {
                    s.set_split_ratio(split_id, 0.25);
                });
                try_next(&mut ws, &mut |s| {
                    s.set_split_ratio(split_id, 0.75);
                });
            }

            // EqualizeSplits
            try_next(&mut ws, &mut |s| s.equalize_splits());

            // ToggleSettings
            try_next(&mut ws, &mut |s| {
                if s.center_view == CenterView::Settings {
                    s.close_settings();
                } else {
                    s.open_settings(SettingsTab::General);
                }
            });
        }

        assert!(
            visited.len() >= 250,
            "expected substantial reachable state space, only got {}",
            visited.len()
        );
        assert_eq!(max_panes_reached, MAX_PANES);
        assert!(saw_non_half_ratio);
        eprintln!(
            "split_tree_bfs_model_check_proves_all_invariants: verified {} unique canonical states across {} transitions (max_panes={}, max_depth={})",
            visited.len(),
            transitions_checked,
            max_panes_reached,
            MAX_BFS_DEPTH
        );
    }

    #[test]
    fn model_effort_parsing_display_sync_and_sidebar_grouping_work() {
        assert_eq!(
            parse_model_and_effort("gemini-4-neon::max"),
            ("gemini-4-neon", Some(EffortLevel::Max))
        );
        assert_eq!(
            parse_model_and_effort("gemini-4-neon-xhigh"),
            ("gemini-4-neon", Some(EffortLevel::XHigh))
        );
        assert_eq!(
            parse_model_and_effort("gemini-4-neon-high"),
            ("gemini-4-neon", Some(EffortLevel::High))
        );
        assert_eq!(
            parse_model_and_effort("claude-opus-5-5"),
            ("claude-opus-5-5", None)
        );

        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let mut s1 = make_session("alpha", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        s1.agent = AgentKind::Agy;
        s1.model = Some("gemini-4-neon::max".into());
        let s1_id = s1.id;

        let mut s2 = make_session("beta", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        s2.agent = AgentKind::Claude;
        s2.model = Some("claude-opus-5-5".into());
        let s2_id = s2.id;

        let mut s3 = make_session("gamma", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        s3.agent = AgentKind::Agy;
        s3.model = Some("gemini-pro-orchestrator-neon".into());
        let s3_id = s3.id;

        state.upsert_session(s1);
        state.upsert_session(s2);
        state.upsert_session(s3);

        // Selecting s1 (stale `::max` on Neon) clamps selected_effort to XHigh so future sends
        // never emit invalid `::max`, while the display label truthfully reflects stored `Max`.
        state.select_session(s1_id);
        assert_eq!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.selected_model_id, "gemini-4-neon");
        assert_eq!(state.selected_effort, EffortLevel::XHigh);
        assert_eq!(
            state.resolve_model_arg().as_deref(),
            Some("gemini-4-neon-xhigh")
        );
        assert_eq!(
            state.format_composer_model_label(state.session_by_id(s1_id)),
            "Gemini 4 Neon · Max"
        );

        // Selecting fixed-budget Orchestrator omits any effort suffix in the footer label.
        state.select_session(s3_id);
        assert_eq!(
            state.format_composer_model_label(state.session_by_id(s3_id)),
            "Orchestrator (Neon)"
        );

        // Switching to s2 syncs Claude Opus 5.5 and displays both label and clamped effort.
        state.select_session(s2_id);
        assert_eq!(state.selected_provider, AgentKind::Claude);
        assert_eq!(state.selected_model_id, "claude-opus-5-5");
        assert_eq!(
            state.format_composer_model_label(state.session_by_id(s2_id)),
            "Claude Opus 5.5 · Extra High"
        );

        // Single pane -> split_grouped_session_ids is empty.
        assert!(state.split_grouped_session_ids().is_empty());

        // Split right with s1 -> both s2 and s1 are grouped in split view, s3 remains outside.
        let p2 = state.split_focused_pane(SplitAxis::Horizontal, Some(s1_id));
        let grouped = state.split_grouped_session_ids();
        assert_eq!(grouped.len(), 2);
        assert!(grouped.contains(&s1_id));
        assert!(grouped.contains(&s2_id));
        assert!(!grouped.contains(&s3_id));

        // Closing split pane returns all threads seamlessly to project sections.
        assert!(state.close_pane(p2));
        assert!(state.split_grouped_session_ids().is_empty());
    }

    #[test]
    fn effort_clamp_satisfies_bounds_monotonicity_and_idempotence_for_all_subsets() {
        let all = EffortLevel::all();
        for mask in 0u8..(1u8 << all.len()) {
            let allowed: Vec<EffortLevel> = all
                .iter()
                .copied()
                .enumerate()
                .filter(|(i, _)| (mask & (1 << i)) != 0)
                .map(|(_, lvl)| lvl)
                .collect();

            let mut prev_out: Option<EffortLevel> = None;
            for &preferred in all {
                let result = preferred.clamp_to(&allowed);
                if allowed.is_empty() {
                    assert_eq!(result, None);
                    continue;
                }
                let chosen = result.expect("non-empty allowed set must produce a clamped level");
                assert!(
                    allowed.contains(&chosen),
                    "clamped {chosen:?} must belong to {allowed:?}"
                );
                if allowed.contains(&preferred) {
                    assert_eq!(chosen, preferred, "supported effort must stay exact");
                }
                // Idempotence: clamping a clamped value is a no-op.
                assert_eq!(chosen.clamp_to(&allowed), Some(chosen));
                // Monotonicity: raising preferred effort never lowers clamped output.
                if let Some(prev) = prev_out {
                    assert!(
                        chosen >= prev,
                        "monotonicity violated for {allowed:?}: {prev:?} -> {chosen:?}"
                    );
                }
                // If any allowed level is <= preferred, chosen is the maximum such level.
                if let Some(expected_max) =
                    allowed.iter().copied().filter(|l| *l <= preferred).max()
                {
                    assert_eq!(chosen, expected_max);
                } else {
                    assert_eq!(chosen, allowed[0]);
                }
                prev_out = Some(chosen);
            }
        }
    }

    #[test]
    fn inline_rename_thread_reordering_and_split_pane_swap_resize_work() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let s1 = make_session("first", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let s2 = make_session("second", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let s3 = make_session("third", "/tmp/xqc", SessionMode::Gui, AgentState::Idle);
        let (id1, id2, id3) = (s1.id, s2.id, s3.id);
        state.upsert_session(s1);
        state.upsert_session(s2);
        state.upsert_session(s3);

        // Inline rename: start -> edit -> commit
        assert!(state.start_rename_session(id1));
        assert_eq!(state.renaming_session_id, Some(id1));
        assert_eq!(state.rename_draft, "first");
        state.rename_draft = "  Auth Service  ".into();
        let committed = state.commit_rename_session();
        assert_eq!(committed, Some((id1, "Auth Service".to_string())));
        assert_eq!(state.renaming_session_id, None);
        assert_eq!(
            state.session_by_id(id1).map(|s| s.label.as_str()),
            Some("Auth Service")
        );

        // Blank rename cancels cleanly without blanking label.
        assert!(state.start_rename_session(id1));
        state.rename_draft = "   ".into();
        assert_eq!(state.commit_rename_session(), None);
        assert_eq!(
            state.session_by_id(id1).map(|s| s.label.as_str()),
            Some("Auth Service")
        );

        // Reorder threads via move_session_order & reorder_session_before.
        let initial: Vec<SessionId> = state
            .root_sessions_for_project("/tmp/xqc")
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(initial.len(), 3);
        let first_id = initial[0];
        let second_id = initial[1];
        let third_id = initial[2];

        assert!(state.move_session_order(third_id, -1));
        let after_up: Vec<SessionId> = state
            .root_sessions_for_project("/tmp/xqc")
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(after_up, vec![first_id, third_id, second_id]);

        assert!(state.reorder_session_before(second_id, first_id));
        let after_drag: Vec<SessionId> = state
            .root_sessions_for_project("/tmp/xqc")
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(after_drag, vec![second_id, first_id, third_id]);

        // Split pane swap, move_focused_pane, and nudge_focused_split_ratio preserve invariants.
        state.select_session(id1);
        let p1 = state.focused_pane_id;
        let p2 = state.split_focused_pane(SplitAxis::Horizontal, Some(id2));
        let p3 = state.split_focused_pane(SplitAxis::Vertical, Some(id3));
        assert_eq!(state.pane_count(), 3);
        assert_eq!(state.focused_pane_id, p3);
        assert_eq!(state.pane_session(p3).map(|s| s.id), Some(id3));

        // Swap p1 and p3: p3 moves to p1's slot and focus follows it to p1!
        assert!(state.swap_panes(p1, p3));
        assert_eq!(state.focused_pane_id, p1);
        assert_eq!(state.pane_session(p1).map(|s| s.id), Some(id3));
        assert_eq!(state.pane_session(p3).map(|s| s.id), Some(id1));

        // Move focused pane forward: moves from p1 -> p2, focus follows to p2!
        assert!(state.move_focused_pane(true));
        assert_eq!(state.focused_pane_id, p2);
        assert_eq!(state.pane_session(p2).map(|s| s.id), Some(id3));

        // Keyboard split resize nudges horizontal & vertical enclosing splits and clamps safely.
        assert!(state.nudge_focused_split_ratio(SplitAxis::Horizontal, 0.10));
        assert!(state.nudge_focused_split_ratio(SplitAxis::Vertical, -0.15));
        let mut ratios = Vec::new();
        state.split_root.split_ratios(&mut ratios);
        assert_eq!(ratios.len(), 2);
        for (_, r) in &ratios {
            assert!(*r >= MIN_SPLIT_RATIO && *r <= MAX_SPLIT_RATIO);
        }
        let area_sum: f32 = state
            .leaf_pane_ids()
            .into_iter()
            .map(|pid| {
                let (wf, hf) = state.pane_width_height_fraction(pid);
                wf * hf
            })
            .sum();
        assert!((area_sum - 1.0).abs() < 1e-4);
    }

    #[test]
    fn disabled_models_cannot_be_selected_and_completely_disabled_provider_falls_back() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        assert_eq!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.selected_model_id, "gemini-4-neon");

        // Disable gemini-4-neon -> effort-suffixed variants are also detected as disabled,
        // and active selection automatically moves away from gemini-4-neon.
        state.toggle_model_hidden(AgentKind::Agy, "gemini-4-neon");
        assert!(state.is_model_hidden(AgentKind::Agy, "gemini-4-neon"));
        assert!(state.is_model_hidden(AgentKind::Agy, "gemini-4-neon-high"));
        assert!(state.is_model_hidden(AgentKind::Agy, "gemini-4-neon::max"));
        assert_ne!(state.selected_model_id, "gemini-4-neon");

        // Explicit select_model on a disabled model is refused.
        let prev_model = state.selected_model_id.clone();
        state.select_model(AgentKind::Agy, "gemini-4-neon".to_string());
        assert_eq!(state.selected_model_id, prev_model);

        // Disable ALL models under Agy -> Agy is completely disabled, selection automatically
        // moves to an enabled provider (Claude), and resolve_model_arg_for_provider(Agy) is None.
        let agy_ids: Vec<String> = state
            .models_for_provider(AgentKind::Agy)
            .into_iter()
            .map(|m| m.id.clone())
            .collect();
        for id in agy_ids {
            if !state.is_model_hidden(AgentKind::Agy, &id) {
                state.toggle_model_hidden(AgentKind::Agy, &id);
            }
        }
        assert!(state.is_provider_completely_disabled(AgentKind::Agy));
        assert_ne!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.resolve_model_arg_for_provider(AgentKind::Agy), None);

        // ModelPolicyConfig mirrors disabled models & full catalog for xqcd enforcement.
        let policy = state.model_policy_config();
        assert!(policy.is_provider_completely_disabled(AgentKind::Agy));
        assert!(!policy.is_provider_completely_disabled(AgentKind::Claude));
    }

    #[test]
    fn multi_select_and_groups_for_threads_and_projects_roundtrip_cleanly() {
        let mut state = WorkspaceState::new_with_projects(
            "/tmp/proj-a",
            vec![
                ProjectEntry::from_path("/tmp/proj-a"),
                ProjectEntry::from_path("/tmp/proj-b"),
                ProjectEntry::from_path("/tmp/proj-c"),
            ],
            false,
        );
        let s1 = make_session("Alpha", "/tmp/proj-a", SessionMode::Gui, AgentState::Idle);
        let s2 = make_session("Beta", "/tmp/proj-a", SessionMode::Gui, AgentState::Idle);
        let s3 = make_session("Gamma", "/tmp/proj-a", SessionMode::Gui, AgentState::Idle);
        let (id1, id2, id3) = (s1.id, s2.id, s3.id);
        state.apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![s1, s2, s3]));

        // Thread multi-select: Cmd-toggle & Shift-range select (follows visual sidebar order).
        let vis = state.visible_sidebar_session_order();
        assert_eq!(vis.len(), 3);
        let (first, middle, last) = (vis[0], vis[1], vis[2]);
        state.toggle_multi_select_session(first);
        assert_eq!(state.multi_selected_sessions_ordered(), vec![first]);
        state.range_select_session(last);
        assert_eq!(
            state.multi_selected_sessions_ordered(),
            vec![first, middle, last]
        );
        state.toggle_multi_select_session(middle);
        assert_eq!(state.multi_selected_sessions_ordered(), vec![first, last]);

        // Create ThreadGroup, rename it, collapse/expand, open in Split View, then ungroup.
        let tg = state
            .create_thread_group(None, vec![id1, id3])
            .expect("thread group created");
        assert_eq!(tg.name, "Group 1");
        assert!(state.multi_selected_sessions.is_empty());
        assert!(state.grouped_session_ids().contains(&id1));
        assert!(state.grouped_session_ids().contains(&id3));

        assert!(state.start_rename_group(tg.id.clone()));
        state.rename_draft = "Core Agents".into();
        let renamed = state.commit_rename_group().unwrap();
        assert_eq!(renamed.1, "Core Agents");
        assert_eq!(state.thread_groups[0].name, "Core Agents");

        state.toggle_thread_group_collapsed(&tg.id);
        assert!(state.thread_groups[0].collapsed);
        state.toggle_thread_group_collapsed(&tg.id);
        assert!(!state.thread_groups[0].collapsed);

        let split_opened = state.open_sessions_in_split_group(&[id1, id2, id3]);
        assert_eq!(split_opened, 3);
        assert_eq!(state.pane_count(), 3);

        // Removing a grouped session prunes it from the group; removing the last drops the group.
        state.remove_session(id1);
        assert_eq!(state.thread_groups.len(), 1);
        assert_eq!(state.thread_groups[0].session_ids, vec![id3.to_string()]);
        state.remove_session(id3);
        assert!(state.thread_groups.is_empty());

        // Project multi-select: Cmd-toggle, Shift-range select, ProjectGroup create/rename/prune.
        state.toggle_multi_select_project("/tmp/proj-a");
        state.range_select_project("/tmp/proj-c");
        assert_eq!(
            state.multi_selected_projects_ordered(),
            vec![
                "/tmp/proj-a".to_string(),
                "/tmp/proj-b".to_string(),
                "/tmp/proj-c".to_string()
            ]
        );
        let pg = state
            .create_project_group(
                Some("Frontend Repos".into()),
                vec!["/tmp/proj-a".into(), "/tmp/proj-b".into()],
            )
            .expect("project group created");
        assert_eq!(pg.name, "Frontend Repos");
        assert!(state.multi_selected_projects.is_empty());
        assert_eq!(state.project_group_paths(&pg.id).len(), 2);

        // AppPreferences roundtrip preserves thread_groups & project_groups cleanly.
        let prefs_path = std::env::temp_dir().join(format!("xqcode-prefs-{}.json", new_id()));
        let saved = AppPreferences::new(
            state.terminal_prefs.clone(),
            state.general_prefs.clone(),
            state.model_prefs.clone(),
        )
        .with_thread_groups(vec![ThreadGroup {
            id: "tg-1".into(),
            name: "Swarm".into(),
            session_ids: vec![id2.to_string()],
            collapsed: false,
        }])
        .with_project_groups(state.project_groups.clone());
        saved.save_to_path(&prefs_path);
        let reloaded = AppPreferences::load_from_path(&prefs_path);
        let _ = std::fs::remove_file(&prefs_path);
        assert_eq!(reloaded.thread_groups.len(), 1);
        assert_eq!(reloaded.thread_groups[0].name, "Swarm");
        assert_eq!(reloaded.project_groups.len(), 1);
        assert_eq!(reloaded.project_groups[0].name, "Frontend Repos");

        assert!(state.ungroup_projects(&pg.id));
        assert!(state.project_groups.is_empty());
    }

    #[test]
    fn ephemeral_worktrees_never_pollute_projects_and_leave_move_group_actions_work() {
        let wt = "/Users/jason/Documents/projects/xqc/.xqcode/worktrees/01a2943b/core-1";
        assert!(is_ephemeral_worktree_path(wt));
        assert_eq!(
            canonical_project_root(wt),
            "/Users/jason/Documents/projects/xqc"
        );
        assert!(!is_usable_workspace_path(wt));

        let mut state = WorkspaceState::new_with_projects(
            "/Users/jason/Documents/projects/xqc",
            vec![
                ProjectEntry::from_path("/Users/jason/Documents/projects/xqc"),
                ProjectEntry::from_path("/tmp/proj-b"),
                ProjectEntry::from_path("/tmp/proj-c"),
            ],
            false,
        );

        // A worker session inside `.xqcode/worktrees/` must map to its parent repo, NEVER add a fake project!
        let worker = make_session("Core · agy", wt, SessionMode::Gui, AgentState::Idle);
        let worker_id = worker.id;
        let s2 = make_session(
            "Tests · claude",
            "/Users/jason/Documents/projects/xqc",
            SessionMode::Gui,
            AgentState::Idle,
        );
        let s2_id = s2.id;
        state.apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![worker, s2]));
        assert!(
            state
                .projects
                .iter()
                .all(|p| !is_ephemeral_worktree_path(&p.path)),
            "worktree path must never be registered as a project"
        );

        // Thread leave_group & move_to_group
        let tg1 = state
            .create_thread_group(Some("Alpha".into()), vec![worker_id])
            .unwrap();
        let tg2 = state
            .create_thread_group(Some("Beta".into()), vec![s2_id])
            .unwrap();
        assert_eq!(
            state.thread_group_id_for_session(worker_id),
            Some(tg1.id.as_str())
        );
        assert_eq!(state.move_sessions_to_group(&[worker_id], &tg2.id), 1);
        assert_eq!(
            state.thread_group_id_for_session(worker_id),
            Some(tg2.id.as_str())
        );
        // tg1 became empty and was automatically pruned!
        assert_eq!(state.thread_groups.len(), 1);
        assert_eq!(state.remove_sessions_from_groups(&[worker_id]), 1);
        assert_eq!(state.thread_group_id_for_session(worker_id), None);
        assert_eq!(state.thread_group_session_ids(&tg2.id), vec![s2_id]);

        // Project leave_group & move_to_group
        let pg1 = state
            .create_project_group(
                Some("Core".into()),
                vec!["/Users/jason/Documents/projects/xqc".into()],
            )
            .unwrap();
        let pg2 = state
            .create_project_group(Some("Apps".into()), vec!["/tmp/proj-b".into()])
            .unwrap();
        assert_eq!(
            state.move_projects_to_group(&["/Users/jason/Documents/projects/xqc".into()], &pg2.id),
            1
        );
        assert_eq!(
            state.project_group_id_for_path("/Users/jason/Documents/projects/xqc"),
            Some(pg2.id.as_str())
        );
        assert_eq!(state.project_groups.len(), 1);
        assert_eq!(
            state.remove_projects_from_groups(&["/tmp/proj-b".into()]),
            1
        );
        assert_eq!(state.project_group_id_for_path("/tmp/proj-b"), None);
        assert_eq!(
            state.project_group_paths(&pg2.id),
            vec!["/Users/jason/Documents/projects/xqc".to_string()]
        );
        let _ = pg1;

        // Finder/Dock launch (cwd == "/" or $HOME) prefers real recent projects over $HOME.
        let home = default_home_workspace();
        let resolved = resolve_initial_workspace(
            &home,
            &[
                ProjectEntry::from_path(&home),
                ProjectEntry::from_path("/tmp/my-app"),
            ],
        );
        assert_eq!(resolved, "/tmp/my-app");
    }

    #[test]
    fn draft_attachment_validation_dedup_and_error_lifecycle() {
        let mut state = WorkspaceState::new_with_projects("/projects/xqc", Vec::new(), false);
        let mk = |name: &str, path: &str, size_bytes: u64| DraftAttachment {
            id: new_id(),
            name: name.to_string(),
            path: PathBuf::from(path),
            mime_type: "image/png".to_string(),
            kind: AttachmentKind::Image,
            size_bytes,
            is_staged_temp: false,
        };

        // First attachment succeeds.
        assert!(
            state
                .add_composer_attachment(mk("a.png", "/tmp/a.png", 100))
                .is_ok()
        );
        assert!(state.composer_attachment_error.is_none());

        // Duplicate exact path is rejected with a visible error.
        let dup_err = state.add_composer_attachment(mk("a-dup.png", "/tmp/a.png", 100));
        assert!(dup_err.is_err());
        assert!(
            state
                .composer_attachment_error
                .as_deref()
                .unwrap()
                .contains("already attached")
        );

        // Editing text clears the attachment error.
        state.composer_insert("hi");
        assert!(state.composer_attachment_error.is_none());

        // Oversized single file rejected.
        assert!(
            state
                .add_composer_attachment(mk("huge.png", "/tmp/huge.png", MAX_ATTACHMENT_BYTES + 1))
                .is_err()
        );
        assert!(state.composer_attachment_error.is_some());

        // Total message size cap (50 MiB) enforced across valid <=20 MiB files.
        let mut total_state = WorkspaceState::new_with_projects("/projects/xqc", Vec::new(), false);
        let twenty_mb = 20 * 1024 * 1024;
        assert!(
            total_state
                .add_composer_attachment(mk("1.bin", "/tmp/1.bin", twenty_mb))
                .is_ok()
        );
        assert!(
            total_state
                .add_composer_attachment(mk("2.bin", "/tmp/2.bin", twenty_mb))
                .is_ok()
        );
        let over_total = total_state.add_composer_attachment(mk("3.bin", "/tmp/3.bin", twenty_mb));
        assert!(over_total.is_err());
        assert!(
            total_state
                .composer_attachment_error
                .as_deref()
                .unwrap()
                .contains("Total attachment size")
        );

        // Count cap (8 attachments max).
        let mut count_state = WorkspaceState::new_with_projects("/projects/xqc", Vec::new(), false);
        for i in 0..xqcode_proto::MAX_ATTACHMENTS_PER_MESSAGE {
            assert!(
                count_state
                    .add_composer_attachment(mk(
                        &format!("f{i}.txt"),
                        &format!("/tmp/f{i}.txt"),
                        10
                    ))
                    .is_ok()
            );
        }
        assert!(
            count_state
                .add_composer_attachment(mk("overflow.txt", "/tmp/overflow.txt", 10))
                .is_err()
        );
        assert!(
            count_state
                .composer_attachment_error
                .as_deref()
                .unwrap()
                .contains("Too many attachments")
        );
    }

    #[test]
    fn draft_attachments_survive_session_switch_and_remove_session_cleans_only_temp() {
        let dir = std::env::temp_dir().join(format!("xqcode-state-att-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let user_file = dir.join("user-doc.md");
        let temp_file = dir.join("clipboard-shot.png");
        std::fs::write(&user_file, b"# keep me").unwrap();
        std::fs::write(&temp_file, b"png").unwrap();

        let mut state = WorkspaceState::new_with_projects("/projects/xqc", Vec::new(), false);
        let s1 = make_session("s1", "/projects/xqc", SessionMode::Gui, AgentState::Idle);
        let s2 = make_session("s2", "/projects/xqc", SessionMode::Gui, AgentState::Idle);
        state.upsert_session(s1.clone());
        state.upsert_session(s2.clone());
        state.select_session(s1.id);

        state.composer_insert("draft 1");
        state
            .add_composer_attachment(DraftAttachment {
                id: new_id(),
                name: "user-doc.md".into(),
                path: user_file.clone(),
                mime_type: "text/markdown".into(),
                kind: AttachmentKind::File,
                size_bytes: 9,
                is_staged_temp: false,
            })
            .unwrap();
        state
            .add_composer_attachment(DraftAttachment {
                id: new_id(),
                name: "clipboard-shot.png".into(),
                path: temp_file.clone(),
                mime_type: "image/png".into(),
                kind: AttachmentKind::Image,
                size_bytes: 3,
                is_staged_temp: true,
            })
            .unwrap();

        // composer_clear clears text ONLY; attachments remain.
        let cleared = state.composer_clear();
        assert_eq!(cleared, "draft 1");
        assert_eq!(state.composer_attachments.len(), 2);
        state.composer_insert("draft 1 edited");

        // Switch to s2 -> s1's text and attachments are saved, s2 starts empty.
        state.select_session(s2.id);
        assert_eq!(state.composer_text, "");
        assert!(state.composer_attachments.is_empty());

        // Switch back to s1 -> both text and attachments restored.
        state.select_session(s1.id);
        assert_eq!(state.composer_text, "draft 1 edited");
        assert_eq!(state.composer_attachments.len(), 2);

        // Removing s1 cleans up ONLY is_staged_temp file, NEVER the user's original file.
        state.remove_session(s1.id);
        assert!(
            user_file.exists(),
            "user original file must never be deleted"
        );
        assert!(!temp_file.exists(), "staged temp file must be cleaned up");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn format_durations_and_summarize_tool_args() {
        assert_eq!(format_worked_duration(400), "<1s");
        assert_eq!(format_worked_duration(1_200), "1s");
        assert_eq!(format_worked_duration(42_300), "42s");
        assert_eq!(format_worked_duration(60_000), "1m");
        assert_eq!(format_worked_duration(192_000), "3m 12s");
        assert_eq!(format_worked_duration(3_600_000), "1h");
        assert_eq!(format_worked_duration(3_900_000), "1h 5m");

        assert_eq!(format_step_duration(20), "<0.1s");
        assert_eq!(format_step_duration(535), "0.5s");
        assert_eq!(format_step_duration(12_400), "12s");

        assert!(is_empty_json_object_text("{}"));
        assert!(is_empty_json_object_text("  \n "));
        assert!(!is_empty_json_object_text(r#"{"CommandLine":"echo hi"}"#));

        assert_eq!(summarize_tool_call_args("run_command", "{}", None), None);
        assert_eq!(
            summarize_tool_call_args("run_command", r#"{"CommandLine":"echo hello"}"#, None,),
            Some("echo hello".to_string())
        );
        assert_eq!(
            summarize_tool_call_args(
                "edit_file",
                "",
                Some(&serde_json::json!({"Path": "crates/xqcode-desktop/src/views.rs"})),
            ),
            Some("crates/xqcode-desktop/src/views.rs".to_string())
        );
        assert_eq!(
            summarize_tool_call_args(
                "update_steps",
                "",
                Some(&serde_json::json!({"steps": [{"title": "A"}, {"title": "B"}]})),
            ),
            Some("2 steps".to_string())
        );
        assert_eq!(
            summarize_tool_call_args_in_workspace(
                "read_file",
                "",
                Some(&serde_json::json!({
                    "Path": "/Users/jason/Documents/projects/xqc/Cargo.toml",
                    "StartLine": 1,
                    "EndLine": 5
                })),
                Some("/Users/jason/Documents/projects/xqc"),
            ),
            Some("Cargo.toml:1-5".to_string())
        );
        assert_eq!(
            summarize_tool_call_args_in_workspace(
                "read_file",
                "",
                Some(&serde_json::json!({
                    "Path": "/Users/jason/Documents/projects/xqc/crates/xqcode-desktop/src/views.rs",
                    "StartLine": 42,
                    "EndLine": 42
                })),
                Some("/Users/jason/Documents/projects/xqc/"),
            ),
            Some("crates/xqcode-desktop/src/views.rs:42".to_string())
        );
        assert_eq!(
            tool_call_detail_body(
                "read_file",
                "{\n  \"EndLine\": 5,\n  \"Path\": \"/repo/Cargo.toml\",\n  \"StartLine\": 1\n}",
                None,
                true,
            ),
            None
        );
        assert_eq!(
            tool_call_detail_body(
                "run_command",
                "{\n  \"CommandLine\": \"echo hello\"\n}",
                None,
                true,
            ),
            None
        );
        assert_eq!(
            tool_call_detail_body(
                "run_command",
                "",
                Some(&serde_json::json!({"CommandLine": "echo line1\necho line2"})),
                true,
            ),
            Some("echo line1\necho line2".to_string())
        );
    }

    #[test]
    fn daemon_events_update_plan_and_pending_interaction_state() {
        let mut state = WorkspaceState::new_with_projects("/tmp/ws", vec![], false);
        let sess = make_session(
            "Thread",
            "/tmp/ws",
            SessionMode::Gui,
            AgentState::Working {
                progress: None,
                message: None,
            },
        );
        let sid = sess.id;
        state.sessions.push(sess);

        state.apply_daemon_event(DaemonEvent::PlanUpdated {
            session_id: sid,
            steps: vec![
                xqcode_proto::PlanStep {
                    title: "Inspect".into(),
                    status: xqcode_proto::PlanStepStatus::Completed,
                    priority: Some("high".into()),
                },
                xqcode_proto::PlanStep {
                    title: "Build".into(),
                    status: xqcode_proto::PlanStepStatus::InProgress,
                    priority: None,
                },
            ],
        });
        assert_eq!(state.sessions[0].plan.len(), 2);

        state.apply_daemon_event(DaemonEvent::InteractionRequested {
            interaction: PendingInteraction {
                request_id: "req-1".into(),
                session_id: sid,
                prompt: "Run command?".into(),
                detail: Some("cargo test".into()),
                options: vec![xqcode_proto::InteractionOption {
                    id: "allow".into(),
                    label: "Allow".into(),
                    description: None,
                    kind: Some("allow_once".into()),
                }],
                allow_free_text: false,
                kind: BlockedKind::Permission,
            },
        });
        assert!(state.pending_interactions.contains_key(&sid));

        state.apply_daemon_event(DaemonEvent::InteractionResolved {
            session_id: sid,
            request_id: "req-1".into(),
        });
        assert!(!state.pending_interactions.contains_key(&sid));
    }

    #[test]
    fn split_new_agent_panes_keep_independent_mode_swarm_project_model_and_draft() {
        let mut state = WorkspaceState::new_with_projects("/tmp/proj-a", Vec::new(), false);
        let left_id = state.focused_pane_id;
        state.composer_insert("draft on left");

        // Split right: new pane starts in fresh Chat mode with empty draft, left keeps its draft.
        let right_id = state.split_focused_pane(SplitAxis::Vertical, None);
        assert_ne!(left_id, right_id);
        assert_eq!(state.focused_pane_id, right_id);
        assert_eq!(state.composer_text, "");
        assert_eq!(
            state.new_agent_pane(left_id).unwrap().composer_text,
            "draft on left"
        );
        assert_eq!(state.new_agent_pane(left_id).unwrap().mode, SessionMode::Gui);
        assert!(!state.new_agent_pane(left_id).unwrap().launch_as_orchestrator);
        assert_eq!(
            state.new_agent_pane(right_id).unwrap().mode,
            SessionMode::Gui
        );
        assert!(!state.new_agent_pane(right_id).unwrap().launch_as_orchestrator);

        // Switching right pane to Swarm + another project + another model must NOT touch left pane.
        state.set_new_agent_orchestrator(true);
        state.set_new_agent_project(Some("/tmp/proj-b".to_string()));
        state.select_model_with_effort(
            AgentKind::Claude,
            "claude-opus-5-5".to_string(),
            EffortLevel::Max,
        );
        state.composer_insert("swarm mission on right");

        let right = state.new_agent_pane(right_id).unwrap();
        assert_eq!(right.mode, SessionMode::Gui);
        assert!(right.launch_as_orchestrator);
        assert_eq!(right.project.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(right.provider, AgentKind::Claude);
        assert_eq!(right.model_id, "claude-opus-5-5");
        assert_eq!(right.effort, EffortLevel::Max);

        let left = state.new_agent_pane(left_id).unwrap();
        assert_eq!(left.mode, SessionMode::Gui);
        assert!(!left.launch_as_orchestrator);
        assert_eq!(left.project.as_deref(), Some("/tmp/proj-a"));
        assert_eq!(left.provider, AgentKind::Agy);
        assert_eq!(left.model_id, "gemini-4-neon");
        assert_eq!(left.effort, EffortLevel::High);
        assert_eq!(left.composer_text, "draft on left");

        // Focusing left pane saves right's draft and restores left's state and mirror fields.
        state.focus_pane(left_id);
        assert_eq!(state.composer_text, "draft on left");
        assert!(!state.launch_as_orchestrator);
        assert_eq!(state.new_session_mode, SessionMode::Gui);
        assert_eq!(state.new_agent_project.as_deref(), Some("/tmp/proj-a"));
        assert_eq!(state.selected_provider, AgentKind::Agy);
        assert_eq!(state.selected_model_id, "gemini-4-neon");
        assert_eq!(
            state.new_agent_pane(right_id).unwrap().composer_text,
            "swarm mission on right"
        );

        // Switching left pane to Terminal leaves right pane as Swarm.
        state.set_new_agent_mode(SessionMode::Terminal);
        assert_eq!(state.new_session_mode, SessionMode::Terminal);
        assert_eq!(
            state.new_agent_pane(left_id).unwrap().mode,
            SessionMode::Terminal
        );
        assert_eq!(
            state.new_agent_pane(right_id).unwrap().mode,
            SessionMode::Gui
        );
        assert!(state.new_agent_pane(right_id).unwrap().launch_as_orchestrator);

        // Focusing right pane restores Swarm mirror fields and right's draft.
        state.focus_pane(right_id);
        assert_eq!(state.new_session_mode, SessionMode::Gui);
        assert!(state.launch_as_orchestrator);
        assert_eq!(state.new_agent_project.as_deref(), Some("/tmp/proj-b"));
        assert_eq!(state.selected_provider, AgentKind::Claude);
        assert_eq!(state.selected_model_id, "claude-opus-5-5");
        assert_eq!(state.composer_text, "swarm mission on right");

        // Closing right pane cleans up its entry and focuses left (still Terminal).
        assert!(state.close_pane(right_id));
        assert!(state.new_agent_pane(right_id).is_none());
        assert_eq!(state.focused_pane_id, left_id);
        assert_eq!(state.new_session_mode, SessionMode::Terminal);
        assert!(!state.launch_as_orchestrator);
        assert_eq!(state.composer_text, "draft on left");
    }

    #[test]
    fn splitting_from_swarm_new_agent_pane_creates_fresh_chat_pane() {
        let mut state = WorkspaceState::new_with_projects("/tmp/xqc", Vec::new(), false);
        let first_id = state.focused_pane_id;
        state.set_new_agent_orchestrator(true);
        state.composer_insert("first swarm prompt");

        let second_id = state.split_focused_pane(SplitAxis::Vertical, None);
        assert!(state.new_agent_pane(first_id).unwrap().launch_as_orchestrator);
        assert_eq!(
            state.new_agent_pane(first_id).unwrap().composer_text,
            "first swarm prompt"
        );
        assert!(!state.new_agent_pane(second_id).unwrap().launch_as_orchestrator);
        assert_eq!(state.new_agent_pane(second_id).unwrap().composer_text, "");
        assert!(!state.launch_as_orchestrator);
        assert_eq!(state.composer_text, "");
    }
}
