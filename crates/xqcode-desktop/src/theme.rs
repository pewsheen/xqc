use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use xqcode_proto::{AgentKind, AgentState, BlockedKind, WorkerState};

// Restrained macOS-native neutral dark palette (modeled on Codex, Claude Code Desktop, and Herdr).
// Four-step neutral charcoal luminance hierarchy + 1px hairlines, zero neon glow.
pub const BG_CHROME: u32 = 0x141416; // Window outer frame & sidebar
pub const BG_CANVAS: u32 = 0x19191c; // Main inset work sheet & conversation canvas
pub const BG_SURFACE: u32 = 0x1f2024; // Hover states, code blocks, quiet accordions
pub const BG_ELEVATED: u32 = 0x25262b; // Active sidebar pill, floating composer, dialogs
pub const BG_TERMINAL: u32 = 0x121316; // Deep high-contrast terminal canvas
pub const BG_USER_MSG: u32 = 0x22262e; // Soft neutral-slate tint for user prompt bubbles

pub const BORDER_HAIRLINE: u32 = 0x27282e; // 1px structural divider (~8% white on canvas)
pub const BORDER_SUBTLE: u32 = 0x31333b; // Interactive control / composer ring
pub const BORDER_FOCUS: u32 = 0x4c8bf5; // Desaturated native macOS focus accent

pub const TEXT_PRIMARY: u32 = 0xededf0;
pub const TEXT_SECONDARY: u32 = 0x9b9ca3;
pub const TEXT_MUTED: u32 = 0x666870;

pub const BTN_PRIMARY_BG: u32 = 0xededf0; // Crisp light-on-dark primary send button
pub const BTN_PRIMARY_FG: u32 = 0x141416;

// Desaturated semantic accents
pub const ACCENT_BLUE: u32 = 0x4c8bf5;
pub const STATUS_BLOCKED: u32 = 0xe5a93c;
pub const STATUS_ERROR: u32 = 0xe5534b;
pub const STATUS_WORKING: u32 = 0x4c8bf5;
pub const STATUS_DONE: u32 = 0x3fb950;
pub const STATUS_IDLE: u32 = 0x5c5e66;
pub const STATUS_QUOTA: u32 = 0xc084fc;

// Unified git diff tokens (low-saturation line washes + crisp +/- text)
pub const DIFF_ADD_BG: u32 = 0x172b1f;
pub const DIFF_DEL_BG: u32 = 0x30191b;
pub const DIFF_HUNK_BG: u32 = 0x1a2230;
pub const DIFF_ADD_TEXT: u32 = 0x57d16b;
pub const DIFF_DEL_TEXT: u32 = 0xf47067;
pub const DIFF_HUNK_TEXT: u32 = 0x79b8ff;

// Subtle muted tint for approval banner background
pub const BG_BLOCKED_TINT: u32 = 0x262015;
pub const BORDER_BLOCKED: u32 = 0x594520;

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
        } => "Quota wait",
        AgentState::Blocked { .. } => "Needs you",
        AgentState::Error { .. } => "Error",
        AgentState::Working { .. } => "Running",
        AgentState::Done { .. } => "Done",
        AgentState::Idle => "Idle",
    }
}

pub fn provider_color(agent: AgentKind) -> u32 {
    match agent {
        AgentKind::Agy => 0x58a6ff,
        AgentKind::Claude => 0xd98a5f,
        AgentKind::Codex => 0x57b887,
        AgentKind::Pi => 0xa78bfa,
        AgentKind::OpenCode => 0xd47ca5,
        AgentKind::Shell => 0x8b909a,
        AgentKind::Mock => 0x666870,
    }
}

pub fn provider_short(agent: AgentKind) -> &'static str {
    match agent {
        AgentKind::Agy => "Agy",
        AgentKind::Claude => "Claude",
        AgentKind::Codex => "Codex",
        AgentKind::Pi => "Pi",
        AgentKind::OpenCode => "OpenCode",
        AgentKind::Shell => "Shell",
        AgentKind::Mock => "Mock",
    }
}

pub fn worker_state_color(state: WorkerState) -> u32 {
    match state {
        WorkerState::Queued => STATUS_IDLE,
        WorkerState::Running => STATUS_WORKING,
        WorkerState::Verified | WorkerState::Winner => STATUS_DONE,
        WorkerState::Failed => STATUS_ERROR,
        WorkerState::Canceled | WorkerState::Discarded => TEXT_MUTED,
    }
}

pub fn project_avatar_color(name: &str) -> u32 {
    const PALETTE: &[u32] = &[
        0x3b6ea5, 0x3b8a6b, 0x8a643b, 0x6d5699, 0x99566b, 0x4a7d8a,
    ];
    let hash = name
        .bytes()
        .fold(0usize, |acc, b| acc.wrapping_mul(31).wrapping_add(b as usize));
    PALETTE[hash % PALETTE.len()]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CursorStyle {
    Block,
    Bar,
    Underline,
}

impl CursorStyle {
    pub fn label(self) -> &'static str {
        match self {
            CursorStyle::Block => "Block",
            CursorStyle::Bar => "Bar",
            CursorStyle::Underline => "Underline",
        }
    }

    pub fn all() -> &'static [CursorStyle] {
        &[CursorStyle::Block, CursorStyle::Bar, CursorStyle::Underline]
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalTheme {
    pub id: &'static str,
    pub name: &'static str,
    pub is_light: bool,
    pub bg: u32,
    pub fg: u32,
    pub cursor: u32,
    pub selection_bg: u32,
    pub ansi: [u32; 16],
}

const TERMINAL_THEMES: [TerminalTheme; 9] = [
    TerminalTheme {
        id: "midnight",
        name: "xQcode Midnight",
        is_light: false,
        bg: 0x070a0f,
        fg: 0xe6edf3,
        cursor: 0x38bdf8,
        selection_bg: 0x1e3a5f,
        ansi: [
            0x161b22, 0xf85149, 0x3fb950, 0xd29922, 0x58a6ff, 0xbc8cff, 0x39c5cf, 0xb1bac4,
            0x484f58, 0xff7b72, 0x56d364, 0xf59e0b, 0x38bdf8, 0xa855f7, 0x56d4dd, 0xf0f6fc,
        ],
    },
    TerminalTheme {
        id: "tokyo-night",
        name: "Tokyo Night",
        is_light: false,
        bg: 0x1a1b26,
        fg: 0xc0caf5,
        cursor: 0xc0caf5,
        selection_bg: 0x33467c,
        ansi: [
            0x15161e, 0xf7768e, 0x9ece6a, 0xe0af68, 0x7aa2f7, 0xbb9af7, 0x7dcfff, 0xa9b1d6,
            0x414868, 0xff899d, 0x9fe044, 0xfaba4a, 0x8db0ff, 0xc7a9ff, 0xa4daff, 0xc0caf5,
        ],
    },
    TerminalTheme {
        id: "catppuccin-mocha",
        name: "Catppuccin Mocha",
        is_light: false,
        bg: 0x1e1e2e,
        fg: 0xcdd6f4,
        cursor: 0xf5e0dc,
        selection_bg: 0x45475a,
        ansi: [
            0x45475a, 0xf38ba8, 0xa6e3a1, 0xf9e2af, 0x89b4fa, 0xf5c2e7, 0x94e2d5, 0xbac2de,
            0x585b70, 0xf37799, 0x89d88b, 0xebd391, 0x74a8fc, 0xf2aede, 0x6bd7ca, 0xa6adc8,
        ],
    },
    TerminalTheme {
        id: "dracula",
        name: "Dracula",
        is_light: false,
        bg: 0x282a36,
        fg: 0xf8f8f2,
        cursor: 0xf8f8f2,
        selection_bg: 0x44475a,
        ansi: [
            0x21222c, 0xff5555, 0x50fa7b, 0xf1fa8c, 0xbd93f9, 0xff79c6, 0x8be9fd, 0xf8f8f2,
            0x6272a4, 0xff6e6e, 0x69ff94, 0xffffa5, 0xd6acff, 0xff92df, 0xa4ffff, 0xffffff,
        ],
    },
    TerminalTheme {
        id: "gruvbox-dark",
        name: "Gruvbox Dark",
        is_light: false,
        bg: 0x282828,
        fg: 0xebdbb2,
        cursor: 0xebdbb2,
        selection_bg: 0x504945,
        ansi: [
            0x282828, 0xcc241d, 0x98971a, 0xd79921, 0x458588, 0xb16286, 0x689d6a, 0xa89984,
            0x928374, 0xfb4934, 0xb8bb26, 0xfabd2f, 0x83a598, 0xd3869b, 0x8ec07c, 0xebdbb2,
        ],
    },
    TerminalTheme {
        id: "nord",
        name: "Nord",
        is_light: false,
        bg: 0x2e3440,
        fg: 0xd8dee9,
        cursor: 0xd8dee9,
        selection_bg: 0x4c566a,
        ansi: [
            0x3b4252, 0xbf616a, 0xa3be8c, 0xebcb8b, 0x81a1c1, 0xb48ead, 0x88c0d0, 0xe5e9f0,
            0x4c566a, 0xd06f79, 0xb1d196, 0xf0d399, 0x88c0d0, 0xc895bf, 0x8fbcbb, 0xeceff4,
        ],
    },
    TerminalTheme {
        id: "solarized-dark",
        name: "Solarized Dark",
        is_light: false,
        bg: 0x002b36,
        fg: 0x839496,
        cursor: 0x93a1a1,
        selection_bg: 0x073642,
        ansi: [
            0x073642, 0xdc322f, 0x859900, 0xb58900, 0x268bd2, 0xd33682, 0x2aa198, 0xeee8d5,
            0x002b36, 0xcb4b16, 0x586e75, 0x657b83, 0x839496, 0x6c71c4, 0x93a1a1, 0xfdf6e3,
        ],
    },
    TerminalTheme {
        id: "rex-carbon",
        name: "Rex Carbon",
        is_light: false,
        bg: 0x111318,
        fg: 0xedf2f7,
        cursor: 0x38bdf8,
        selection_bg: 0x263244,
        ansi: [
            0x1c2028, 0xf43f5e, 0x10b981, 0xf59e0b, 0x3b82f6, 0xc084fc, 0x06b6d4, 0xcbd5e1,
            0x475569, 0xfb7185, 0x34d399, 0xfbbf24, 0x60a5fa, 0xd8b4fe, 0x22d3ee, 0xf8fafc,
        ],
    },
    TerminalTheme {
        id: "catppuccin-latte",
        name: "Catppuccin Latte",
        is_light: true,
        bg: 0xeff1f5,
        fg: 0x4c4f69,
        cursor: 0xdc8a78,
        selection_bg: 0xacb0be,
        ansi: [
            0x5c5f77, 0xd20f39, 0x40a02b, 0xdf8e1d, 0x1e66f5, 0xea76cb, 0x179299, 0xacb0be,
            0x6c6f85, 0xde293e, 0x49af3d, 0xeea02d, 0x456eff, 0xfe85d8, 0x2d9fa8, 0xbcc0cc,
        ],
    },
];

pub fn all_terminal_themes() -> &'static [TerminalTheme] {
    &TERMINAL_THEMES
}

pub fn find_terminal_theme(id: &str) -> &'static TerminalTheme {
    let themes = all_terminal_themes();
    themes
        .iter()
        .find(|theme| theme.id == id)
        .unwrap_or(&themes[0])
}

pub const FONT_PRESETS: &[&str] = &[
    "JetBrainsMono Nerd Font",
    "MesloLGS Nerd Font",
    "FiraCode Nerd Font",
    "Hack Nerd Font",
    "SF Mono",
    "Menlo",
    "Noto Sans Mono",
];

pub const NERD_FONT_FALLBACKS: &[&str] = &[
    "JetBrainsMono Nerd Font",
    "MesloLGS Nerd Font",
    "FiraCode Nerd Font",
    "Hack Nerd Font",
    "Symbols Nerd Font Mono",
    "JetBrains Mono",
    "SF Mono",
    "Menlo",
    "Monaco",
    "DejaVu Sans Mono",
    "Noto Sans Mono",
    "monospace",
];

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalPreferences {
    pub theme_id: String,
    pub font_family: String,
    pub font_size_px: f32,
    pub line_height: f32,
    pub cursor_style: CursorStyle,
    pub bold_as_bright: bool,
}

impl Default for TerminalPreferences {
    fn default() -> Self {
        Self {
            theme_id: "tokyo-night".into(),
            font_family: "JetBrainsMono Nerd Font".into(),
            font_size_px: 13.0,
            line_height: 1.3,
            cursor_style: CursorStyle::Block,
            bold_as_bright: true,
        }
    }
}

impl TerminalPreferences {
    pub fn preferences_path() -> PathBuf {
        dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".xqcode")
            .join("preferences.json")
    }

    pub fn load_or_default() -> Self {
        let path = Self::preferences_path();
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .unwrap_or_default()
    }

    pub fn save(&self) {
        let path = Self::preferences_path();
        if let Some(parent) = path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn theme(&self) -> &'static TerminalTheme {
        find_terminal_theme(&self.theme_id)
    }

    pub fn next_theme_id(&self) -> &'static str {
        let themes = all_terminal_themes();
        let idx = themes
            .iter()
            .position(|theme| theme.id == self.theme_id)
            .unwrap_or(0);
        themes[(idx + 1) % themes.len()].id
    }
}

pub fn terminal_font(prefs: &TerminalPreferences) -> gpui::Font {
    let fallbacks: Vec<String> = NERD_FONT_FALLBACKS
        .iter()
        .filter(|&&family| family != prefs.font_family)
        .map(|&family| family.to_string())
        .collect();
    gpui::Font {
        family: prefs.font_family.clone().into(),
        features: gpui::FontFeatures::default(),
        fallbacks: Some(gpui::FontFallbacks::from_fonts(fallbacks)),
        weight: gpui::FontWeight::NORMAL,
        style: gpui::FontStyle::Normal,
    }
}

pub fn xterm_256_color(index: u8, theme: &TerminalTheme) -> u32 {
    match index {
        0..=15 => theme.ansi[index as usize],
        16..=231 => {
            const LEVELS: [u8; 6] = [0, 95, 135, 175, 215, 255];
            let offset = index - 16;
            let r = u32::from(LEVELS[(offset / 36) as usize]);
            let g = u32::from(LEVELS[((offset / 6) % 6) as usize]);
            let b = u32::from(LEVELS[(offset % 6) as usize]);
            (r << 16) | (g << 8) | b
        }
        232..=255 => {
            let gray = u32::from(8 + (index - 232) * 10);
            (gray << 16) | (gray << 8) | gray
        }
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

    #[test]
    fn resolves_all_nine_terminal_themes_and_fallback() {
        let themes = all_terminal_themes();
        assert_eq!(themes.len(), 9);

        let expected_ids = [
            "midnight",
            "tokyo-night",
            "catppuccin-mocha",
            "dracula",
            "gruvbox-dark",
            "nord",
            "solarized-dark",
            "rex-carbon",
            "catppuccin-latte",
        ];

        for expected_id in expected_ids {
            let found = find_terminal_theme(expected_id);
            assert_eq!(found.id, expected_id);
        }

        assert!(!find_terminal_theme("midnight").is_light);
        assert!(find_terminal_theme("catppuccin-latte").is_light);
        assert_eq!(find_terminal_theme("does-not-exist").id, "midnight");

        let mut prefs = TerminalPreferences::default();
        assert_eq!(prefs.theme().id, "tokyo-night");
        assert_eq!(prefs.next_theme_id(), "catppuccin-mocha");
        prefs.theme_id = "catppuccin-latte".into();
        assert_eq!(prefs.next_theme_id(), "midnight");
    }

    #[test]
    fn xterm_256_color_covers_ansi_cube_and_grayscale() {
        let theme = find_terminal_theme("tokyo-night");

        for i in 0..16u8 {
            assert_eq!(xterm_256_color(i, theme), theme.ansi[i as usize]);
        }

        // 6x6x6 RGB cube endpoints and sample colors
        assert_eq!(xterm_256_color(16, theme), 0x000000);
        assert_eq!(xterm_256_color(21, theme), 0x0000ff);
        assert_eq!(xterm_256_color(46, theme), 0x00ff00);
        assert_eq!(xterm_256_color(196, theme), 0xff0000);
        assert_eq!(xterm_256_color(208, theme), 0xff8700);
        assert_eq!(xterm_256_color(231, theme), 0xffffff);

        // Grayscale ramp (232..=255 -> 8, 18, ..., 238)
        assert_eq!(xterm_256_color(232, theme), 0x080808);
        assert_eq!(xterm_256_color(244, theme), 0x808080);
        assert_eq!(xterm_256_color(255, theme), 0xeeeeee);
    }

    #[test]
    fn terminal_font_includes_nerd_font_fallbacks_without_duplicating_primary() {
        let prefs = TerminalPreferences::default();
        let font = terminal_font(&prefs);
        assert_eq!(font.family.as_str(), "JetBrainsMono Nerd Font");
        let fallbacks = font.fallbacks.expect("fallbacks should be populated");
        let list = fallbacks.fallback_list();
        assert!(!list.iter().any(|f| f == "JetBrainsMono Nerd Font"));
        assert!(list.iter().any(|f| f == "Symbols Nerd Font Mono"));
        assert!(list.iter().any(|f| f == "MesloLGS Nerd Font"));
        assert!(list.iter().any(|f| f == "monospace"));
        assert_eq!(list.len(), NERD_FONT_FALLBACKS.len() - 1);
    }

    #[test]
    fn cursor_style_labels_and_serde_roundtrip() {
        assert_eq!(CursorStyle::all().len(), 3);
        assert_eq!(CursorStyle::Block.label(), "Block");
        assert_eq!(CursorStyle::Bar.label(), "Bar");
        assert_eq!(CursorStyle::Underline.label(), "Underline");

        let prefs = TerminalPreferences {
            theme_id: "dracula".into(),
            font_family: "FiraCode Nerd Font".into(),
            font_size_px: 14.0,
            line_height: 1.4,
            cursor_style: CursorStyle::Underline,
            bold_as_bright: false,
        };
        let encoded = serde_json::to_string(&prefs).expect("serialize prefs");
        assert!(encoded.contains("\"underline\""));
        let decoded: TerminalPreferences =
            serde_json::from_str(&encoded).expect("deserialize prefs");
        assert_eq!(decoded, prefs);
    }
}
