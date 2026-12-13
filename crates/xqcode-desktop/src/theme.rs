use xqcode_proto::{AgentKind, AgentState, BlockedKind, WorkerState};

// Rage Engineering dark palette (RGB hex constants for gpui::rgb).
pub const BG_BASE: u32 = 0x0a0d12;
pub const BG_SURFACE: u32 = 0x111621;
pub const BG_ELEVATED: u32 = 0x192030;
pub const BG_HOVER: u32 = 0x222b3f;
pub const BG_SELECTED: u32 = 0x1a283d;

pub const BORDER: u32 = 0x283246;
pub const BORDER_ACTIVE: u32 = 0x38bdf8;

pub const TEXT_PRIMARY: u32 = 0xe6edf3;
pub const TEXT_MUTED: u32 = 0x8b949e;
pub const TEXT_SUBTLE: u32 = 0x64748b;

pub const ACCENT_CYAN: u32 = 0x38bdf8;
pub const ACCENT_PURPLE: u32 = 0xa855f7;

pub const STATUS_BLOCKED: u32 = 0xf59e0b;
pub const STATUS_ERROR: u32 = 0xef4444;
pub const STATUS_WORKING: u32 = 0x38bdf8;
pub const STATUS_DONE: u32 = 0x22c55e;
pub const STATUS_IDLE: u32 = 0x64748b;
pub const STATUS_QUOTA: u32 = 0xe879f9;

pub fn state_color(state: &AgentState) -> u32 {
    match state {
        AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            ..
        } => STATUS_QUOTA,
        AgentState::Blocked { .. } => STATUS_BLOCKED,
        AgentState::Error { .. } => STATUS_ERROR,
        AgentState::Working { .. } => STATUS_WORKING,
        AgentState::Done { .. } => STATUS_DONE,
        AgentState::Idle => STATUS_IDLE,
    }
}

pub fn state_label(state: &AgentState) -> &'static str {
    match state {
        AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            ..
        } => "QUOTA WAIT",
        AgentState::Blocked { .. } => "BLOCKED",
        AgentState::Error { .. } => "ERROR",
        AgentState::Working { .. } => "WORKING",
        AgentState::Done { .. } => "DONE",
        AgentState::Idle => "IDLE",
    }
}

pub fn provider_color(agent: AgentKind) -> u32 {
    match agent {
        AgentKind::Agy => ACCENT_CYAN,
        AgentKind::Claude => 0xf97316,
        AgentKind::Codex => 0x10b981,
        AgentKind::Pi => ACCENT_PURPLE,
        AgentKind::OpenCode => 0xec4899,
        AgentKind::Shell => 0x94a3b8,
        AgentKind::Mock => 0x64748b,
    }
}

pub fn worker_state_color(state: WorkerState) -> u32 {
    match state {
        WorkerState::Queued => STATUS_IDLE,
        WorkerState::Running => STATUS_WORKING,
        WorkerState::Verified | WorkerState::Winner => STATUS_DONE,
        WorkerState::Failed => STATUS_ERROR,
        WorkerState::Canceled | WorkerState::Discarded => TEXT_SUBTLE,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_every_agent_state_to_distinct_theme_colors() {
        assert_eq!(state_color(&AgentState::Idle), STATUS_IDLE);
        assert_eq!(
            state_color(&AgentState::Working {
                progress: Some(50),
                message: None
            }),
            STATUS_WORKING
        );
        assert_eq!(
            state_color(&AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: None,
                resume_at: None
            }),
            STATUS_BLOCKED
        );
        assert_eq!(
            state_color(&AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: None,
                resume_at: None
            }),
            STATUS_QUOTA
        );
        assert_eq!(
            state_color(&AgentState::Done { summary: None }),
            STATUS_DONE
        );
        assert_eq!(
            state_color(&AgentState::Error {
                message: "boom".into()
            }),
            STATUS_ERROR
        );
    }
}
