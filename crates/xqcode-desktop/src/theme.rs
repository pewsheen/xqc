use std::path::PathBuf;

use serde::{Deserialize, Serialize};
use xqcode_proto::{AgentKind, AgentState, BlockedKind, SessionRole, WorkerState};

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

// Markdown inline code & rich text tokens
pub const CODE_INLINE_BG: u32 = 0x262830;
pub const CODE_INLINE_FG: u32 = 0x9ecbff;
pub const BLOCKQUOTE_BAR: u32 = 0x454854;

pub const BTN_PRIMARY_BG: u32 = 0xededf0; // Crisp light-on-dark primary send button
pub const BTN_PRIMARY_FG: u32 = 0x141416;

// Desaturated semantic accents
pub const ACCENT_BLUE: u32 = 0x4c8bf5;
pub const ACCENT_ASSISTANT: u32 = 0x818cf8;
pub const BG_ASSISTANT_TINT: u32 = 0x202242;
pub const BORDER_ASSISTANT: u32 = 0x3d4278;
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

// Party Mode: the one deliberately loud accent in the otherwise restrained palette.
pub const PARTY_MAGENTA: u32 = 0xff3fd2;
pub const PARTY_AMBER: u32 = 0xffb627;
pub const BG_PARTY_TINT: u32 = 0x2e1530;
pub const BORDER_PARTY: u32 = 0x8a2d7a;
/// Crisp vivid neon cycle used by the animated Party Mode shimmer bar and badges.
pub const PARTY_PALETTE: &[u32] = &[
    0xff3fd2, // neon magenta
    0xb46bff, // electric violet
    0x3fa9ff, // laser blue
    0x2fe6c8, // aqua mint
    0x9dff4a, // acid lime
    0xffb627, // amber
    0xff5f6d, // hot coral
];

/// Party color for a shimmer segment `offset` at animation frame `anim_frame`.
pub fn party_shimmer_color(anim_frame: u64, offset: usize) -> u32 {
    let idx = (anim_frame as usize).wrapping_add(offset) % PARTY_PALETTE.len();
    PARTY_PALETTE[idx]
}

// Push-to-talk recording indicator
pub const REC_RED: u32 = 0xff453a;
pub const BG_REC_TINT: u32 = 0x3a1616;

// Pairing QR code: pure black modules on a pure white quiet zone for reliable scanning.
pub const QR_DARK: u32 = 0x000000;
pub const QR_LIGHT: u32 = 0xffffff;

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

/// Compact `(glyph, bg_hex, fg_hex)` for the sidebar thread agent-type icon badge.
/// Meeting rooms get a distinct amber meeting icon (`◎`); all other threads display
/// their provider glyph (`A` Agy, `C` Claude, `X` Codex, `π` Pi, `O` OpenCode, `>` Shell).
pub fn thread_agent_badge(agent: AgentKind, role: SessionRole) -> (&'static str, u32, u32) {
    if role == SessionRole::Assistant {
        return ("✦", 0x202242, 0x818cf8);
    }
    if role == SessionRole::Meeting {
        return ("◎", 0x332818, 0xf0a84b);
    }
    match agent {
        AgentKind::Agy => ("A", 0x1a2738, 0x62a8f5),
        AgentKind::Claude => ("C", 0x33221a, 0xe68a5c),
        AgentKind::Codex => ("X", 0x182e26, 0x52c99a),
        AgentKind::Pi => ("π", 0x281e38, 0xb38cf5),
        AgentKind::OpenCode => ("O", 0x331d28, 0xe678a8),
        AgentKind::Shell => (">", 0x25262b, 0xa8aab2),
        AgentKind::Mock => ("M", 0x25262b, 0x8b8d94),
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
    const PALETTE: &[u32] = &[0x3b6ea5, 0x3b8a6b, 0x8a643b, 0x6d5699, 0x99566b, 0x4a7d8a];
    let hash = name.bytes().fold(0usize, |acc, b| {
        acc.wrapping_mul(31).wrapping_add(b as usize)
    });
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
        bg: 0x111216,
        fg: 0xededf0,
        cursor: 0x58a6ff,
        selection_bg: 0x264166,
        ansi: [
            0x1c1e26, 0xff5c57, 0x5af78e, 0xf3f99d, 0x57c7ff, 0xff6ac1, 0x9aedfe, 0xd8dce6,
            0x5c6370, 0xff7b72, 0x69ff94, 0xfbbf24, 0x79c0ff, 0xd2a8ff, 0x56d4dd, 0xf8fafc,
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

pub const BUNDLED_NERD_FONT: &str = "MesloLGS NF";

const BUNDLED_MESLO_REGULAR: &[u8] = include_bytes!("../assets/fonts/MesloLGS-NF-Regular.ttf");
const BUNDLED_MESLO_BOLD: &[u8] = include_bytes!("../assets/fonts/MesloLGS-NF-Bold.ttf");
const BUNDLED_MESLO_ITALIC: &[u8] = include_bytes!("../assets/fonts/MesloLGS-NF-Italic.ttf");
const BUNDLED_MESLO_BOLD_ITALIC: &[u8] =
    include_bytes!("../assets/fonts/MesloLGS-NF-BoldItalic.ttf");

/// Registers the bundled `MesloLGS NF` Nerd Font family (Regular, Bold, Italic, Bold Italic)
/// directly into GPUI's text system so Powerlevel10k / Devicons / Powerline glyphs work
/// out of the box on fresh macOS and Linux machines without installing any system fonts.
pub fn register_bundled_fonts(cx: &gpui::App) {
    let already_loaded = cx
        .text_system()
        .all_font_names()
        .iter()
        .any(|name| name.eq_ignore_ascii_case(BUNDLED_NERD_FONT));
    if already_loaded {
        return;
    }
    let fonts = vec![
        std::borrow::Cow::Borrowed(BUNDLED_MESLO_REGULAR),
        std::borrow::Cow::Borrowed(BUNDLED_MESLO_BOLD),
        std::borrow::Cow::Borrowed(BUNDLED_MESLO_ITALIC),
        std::borrow::Cow::Borrowed(BUNDLED_MESLO_BOLD_ITALIC),
    ];
    if let Err(err) = cx.text_system().add_fonts(fonts) {
        tracing::warn!(error = %err, "failed to register bundled MesloLGS NF fonts");
    }
}

pub fn is_bundled_font(name: &str) -> bool {
    name.trim().eq_ignore_ascii_case(BUNDLED_NERD_FONT)
}

pub const FONT_PRESETS: &[&str] = &[
    "MesloLGS NF",
    "FiraCode Nerd Font Mono",
    "SauceCodePro Nerd Font",
    "JetBrainsMono Nerd Font",
    "Hack Nerd Font",
    "Menlo",
    "Monaco",
];

pub const NERD_FONT_FALLBACKS: &[&str] = &[
    "MesloLGS NF",
    "FiraCode Nerd Font Mono",
    "FiraCode Nerd Font",
    "SauceCodePro Nerd Font",
    "SauceCodePro NF",
    "JetBrainsMono Nerd Font Mono",
    "JetBrainsMono Nerd Font",
    "Hack Nerd Font Mono",
    "Hack Nerd Font",
    "CaskaydiaCove Nerd Font Mono",
    "CaskaydiaCove Nerd Font",
    "Iosevka Nerd Font Mono",
    "Symbols Nerd Font Mono",
    "Symbols Nerd Font",
    "Apple Symbols",
    "Menlo",
    "Monaco",
    "Apple Color Emoji",
];

pub fn is_nerd_font(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    lower.contains("nerd")
        || lower.ends_with(" nf")
        || lower.contains(" nf ")
        || lower.contains("powerline")
}

fn is_terminal_font_candidate(name: &str) -> bool {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return false;
    }
    let lower = trimmed.to_ascii_lowercase();
    if trimmed.starts_with('.') && lower != ".sf ns mono" {
        return false;
    }
    if is_nerd_font(trimmed) {
        return true;
    }
    const KEYWORDS: &[&str] = &[
        "mono",
        "menlo",
        "monaco",
        "monaspace",
        "jetbrains",
        "fira",
        "meslo",
        "saucecode",
        "source code",
        "hack",
        "iosevka",
        "cascadia",
        "caskaydia",
        "inconsolata",
        "courier",
        "consolas",
        "geist",
        "victor",
        "maple",
        "fantasque",
        "hermit",
        "andale",
        "code",
        "terminal",
    ];
    KEYWORDS.iter().any(|kw| lower.contains(kw))
}

fn terminal_font_rank(name: &str) -> (u8, String) {
    let lower = name.to_ascii_lowercase();
    let tier = if lower == "meslolgs nf" {
        0
    } else if lower.contains("firacode") && is_nerd_font(name) {
        1
    } else if lower.contains("jetbrains") && is_nerd_font(name) {
        2
    } else if lower.contains("saucecodepro") && is_nerd_font(name) {
        3
    } else if is_nerd_font(name) {
        4
    } else if lower.contains("monaspace") {
        5
    } else if lower == "sf mono" || lower == ".sf ns mono" || lower == "menlo" {
        6
    } else if lower == "monaco" || lower == "pt mono" {
        7
    } else {
        8
    };
    (tier, lower)
}

/// Filters `all_system_fonts` (from GPUI's `text_system().all_font_names()`) down to
/// real installed Nerd Fonts and monospace/coding fonts on this machine, ordered with
/// installed Nerd Fonts first so Powerlevel10k / Devicons work out of the box.
pub fn discover_terminal_fonts(all_system_fonts: &[String]) -> Vec<String> {
    let mut seen = std::collections::HashSet::new();
    let mut out = Vec::new();
    for font in all_system_fonts {
        let trimmed = font.trim();
        if !is_terminal_font_candidate(trimmed) {
            continue;
        }
        let key = trimmed.to_ascii_lowercase();
        if seen.insert(key) {
            out.push(trimmed.to_string());
        }
    }
    // Always include our bundled default Nerd Font (`MesloLGS NF`) prioritized first.
    if seen.insert(BUNDLED_NERD_FONT.to_ascii_lowercase()) {
        out.push(BUNDLED_NERD_FONT.to_string());
    }
    out.sort_by_key(|name| terminal_font_rank(name));
    out
}

/// Maps a requested (or persisted) font family name to a font that is genuinely
/// installed on this system, preventing GPUI's CoreText loader from failing and
/// silently falling back to `.AppleSystemUIFont` with zero Nerd Font fallbacks.
pub fn resolve_installed_font(
    requested: &str,
    installed_all: &[String],
    terminal_fonts: &[String],
) -> String {
    if installed_all.is_empty() {
        return requested.to_string();
    }
    let req_lower = requested.trim().to_ascii_lowercase();
    if let Some(exact) = installed_all
        .iter()
        .find(|f| f.to_ascii_lowercase() == req_lower)
    {
        return exact.clone();
    }

    // Common cross-platform alias resolution (e.g. "MesloLGS Nerd Font" -> "MesloLGS NF").
    let aliases: &[(&str, &[&str])] = &[
        (
            "meslolgs nerd font",
            &["meslolgs nf", "meslolgs nerd font mono"],
        ),
        (
            "firacode nerd font",
            &["firacode nerd font mono", "fira code nerd font"],
        ),
        (
            "jetbrainsmono nerd font",
            &["jetbrainsmono nerd font mono", "jetbrains mono"],
        ),
        ("hack nerd font", &["hack nerd font mono"]),
        ("sf mono", &[".sf ns mono", "menlo"]),
    ];
    for &(from, targets) in aliases {
        if req_lower == from {
            for &target in targets {
                if let Some(found) = installed_all
                    .iter()
                    .find(|f| f.to_ascii_lowercase() == target)
                {
                    return found.clone();
                }
            }
        }
    }

    // Otherwise prefer the highest-ranked installed terminal font (installed Nerd Font first).
    if let Some(best) = terminal_fonts.first() {
        return best.clone();
    }
    for &candidate in NERD_FONT_FALLBACKS {
        if let Some(found) = installed_all
            .iter()
            .find(|f| f.eq_ignore_ascii_case(candidate))
        {
            return found.clone();
        }
    }
    "Menlo".to_string()
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct GeneralPreferences {
    /// Mega Mode: swarm and spawn agents in parallel as aggressively as possible.
    pub mega_mode: bool,
}

impl Default for GeneralPreferences {
    fn default() -> Self {
        Self { mega_mode: true }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct TerminalPreferences {
    pub theme_id: String,
    pub font_family: String,
    pub font_size_px: f32,
    pub line_height: f32,
    pub cursor_style: CursorStyle,
    pub bold_as_bright: bool,
    #[serde(default = "default_true")]
    pub mouse_mode: bool,
    #[serde(default)]
    pub copy_on_select: bool,
}

impl Default for TerminalPreferences {
    fn default() -> Self {
        Self {
            theme_id: "tokyo-night".into(),
            font_family: "MesloLGS NF".into(),
            font_size_px: 13.0,
            line_height: 1.3,
            cursor_style: CursorStyle::Block,
            bold_as_bright: true,
            mouse_mode: true,
            copy_on_select: false,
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

    pub fn sanitized(mut self) -> Self {
        let defaults = Self::default();
        self.font_size_px = if self.font_size_px.is_finite() {
            self.font_size_px.clamp(10.0, 24.0)
        } else {
            defaults.font_size_px
        };
        self.line_height = if self.line_height.is_finite() {
            self.line_height.clamp(1.0, 2.0)
        } else {
            defaults.line_height
        };
        self
    }

    pub fn load_from_path(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    pub fn load_or_default() -> Self {
        Self::load_from_path(&Self::preferences_path())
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

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelGroupBy {
    #[default]
    Provider,
    None,
}

impl ModelGroupBy {
    pub fn label(self) -> &'static str {
        match self {
            ModelGroupBy::Provider => "Provider",
            ModelGroupBy::None => "None",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ModelPreferences {
    pub hidden_models: Vec<String>,
    pub recent_models: Vec<String>,
    pub group_by: ModelGroupBy,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ThreadGroup {
    pub id: String,
    pub name: String,
    pub session_ids: Vec<String>,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct ProjectGroup {
    pub id: String,
    pub name: String,
    pub project_paths: Vec<String>,
    pub collapsed: bool,
}

#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AppPreferences {
    #[serde(flatten)]
    pub terminal: TerminalPreferences,
    #[serde(flatten)]
    pub general: GeneralPreferences,
    #[serde(flatten)]
    pub models: ModelPreferences,
    #[serde(default)]
    pub thread_order: Vec<String>,
    #[serde(default)]
    pub thread_groups: Vec<ThreadGroup>,
    #[serde(default)]
    pub project_groups: Vec<ProjectGroup>,
}

impl AppPreferences {
    pub fn new(
        terminal: TerminalPreferences,
        general: GeneralPreferences,
        models: ModelPreferences,
    ) -> Self {
        Self {
            terminal: terminal.sanitized(),
            general,
            models,
            thread_order: Vec::new(),
            thread_groups: Vec::new(),
            project_groups: Vec::new(),
        }
    }

    pub fn with_thread_order(mut self, thread_order: Vec<String>) -> Self {
        self.thread_order = thread_order;
        self
    }

    pub fn with_thread_groups(mut self, thread_groups: Vec<ThreadGroup>) -> Self {
        self.thread_groups = thread_groups;
        self
    }

    pub fn with_project_groups(mut self, project_groups: Vec<ProjectGroup>) -> Self {
        self.project_groups = project_groups;
        self
    }

    pub fn preferences_path() -> PathBuf {
        TerminalPreferences::preferences_path()
    }

    pub fn sanitized(mut self) -> Self {
        self.terminal = self.terminal.sanitized();
        self
    }

    pub fn load_from_path(path: &std::path::Path) -> Self {
        std::fs::read_to_string(path)
            .ok()
            .and_then(|raw| serde_json::from_str::<Self>(&raw).ok())
            .map(Self::sanitized)
            .unwrap_or_default()
    }

    pub fn load_or_default() -> Self {
        Self::load_from_path(&Self::preferences_path())
    }

    pub fn save_to_path(&self, path: &std::path::Path) {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        if let Ok(json) = serde_json::to_string_pretty(self) {
            let _ = std::fs::write(path, json);
        }
    }

    pub fn save(&self) {
        self.save_to_path(&Self::preferences_path());
    }
}

pub fn terminal_font(prefs: &TerminalPreferences) -> gpui::Font {
    terminal_font_with_installed(prefs, &[])
}

/// Builds a `gpui::Font` guaranteed to resolve on macOS CoreText with real installed
/// Nerd Font + symbol fallbacks so Powerlevel10k / Devicons / Powerline glyphs never
/// render as `[?]` boxes even when the primary font is a plain monospace font.
pub fn terminal_font_with_installed(
    prefs: &TerminalPreferences,
    installed_all: &[String],
) -> gpui::Font {
    let terminal_fonts = if installed_all.is_empty() {
        Vec::new()
    } else {
        discover_terminal_fonts(installed_all)
    };
    let primary = resolve_installed_font(&prefs.font_family, installed_all, &terminal_fonts);
    preview_font_with_installed(&primary, installed_all)
}

pub fn preview_font_with_installed(family: &str, installed_all: &[String]) -> gpui::Font {
    let mut fallbacks: Vec<String> = Vec::new();
    let mut seen = std::collections::HashSet::new();
    seen.insert(family.to_ascii_lowercase());

    if !installed_all.is_empty() {
        // Prioritize every actually installed Nerd Font on this machine first!
        let mut installed_nerds: Vec<&String> =
            installed_all.iter().filter(|f| is_nerd_font(f)).collect();
        installed_nerds.sort_by_key(|name| terminal_font_rank(name));
        for nerd in installed_nerds {
            let key = nerd.to_ascii_lowercase();
            if seen.insert(key) {
                fallbacks.push(nerd.clone());
            }
        }
        // Then add installed known fallback/symbol/emoji families.
        for &candidate in NERD_FONT_FALLBACKS {
            if let Some(found) = installed_all
                .iter()
                .find(|f| f.eq_ignore_ascii_case(candidate))
            {
                let key = found.to_ascii_lowercase();
                if seen.insert(key) {
                    fallbacks.push(found.clone());
                }
            }
        }
    } else {
        for &candidate in NERD_FONT_FALLBACKS {
            let key = candidate.to_ascii_lowercase();
            if seen.insert(key) {
                fallbacks.push(candidate.to_string());
            }
        }
    }

    gpui::Font {
        family: family.to_string().into(),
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
        assert_eq!(font.family.as_str(), "MesloLGS NF");
        let fallbacks = font.fallbacks.expect("fallbacks should be populated");
        let list = fallbacks.fallback_list();
        assert!(!list.iter().any(|f| f == "MesloLGS NF"));
        assert!(list.iter().any(|f| f == "FiraCode Nerd Font Mono"));
        assert!(list.iter().any(|f| f == "SauceCodePro Nerd Font"));
        assert!(list.iter().any(|f| f == "Symbols Nerd Font Mono"));
        assert!(list.iter().any(|f| f == "Menlo"));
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
            mouse_mode: true,
            copy_on_select: true,
        };
        let encoded = serde_json::to_string(&prefs).expect("serialize prefs");
        assert!(encoded.contains("\"underline\""));
        let decoded: TerminalPreferences =
            serde_json::from_str(&encoded).expect("deserialize prefs");
        assert_eq!(decoded, prefs);
    }

    #[test]
    fn preferences_sanitize_non_finite_and_out_of_range_floats() {
        let defaults = TerminalPreferences::default();

        // Direct non-finite floats fall back to defaults.
        let non_finite = TerminalPreferences {
            font_size_px: f32::NAN,
            line_height: f32::INFINITY,
            ..defaults.clone()
        }
        .sanitized();
        assert_eq!(non_finite.font_size_px, defaults.font_size_px);
        assert_eq!(non_finite.line_height, defaults.line_height);

        let neg_inf = TerminalPreferences {
            font_size_px: f32::NEG_INFINITY,
            line_height: f32::NAN,
            ..defaults.clone()
        }
        .sanitized();
        assert_eq!(neg_inf.font_size_px, defaults.font_size_px);
        assert_eq!(neg_inf.line_height, defaults.line_height);

        // Out-of-range values loaded from disk are clamped to safe bounds.
        let dir =
            std::env::temp_dir().join(format!("xqcode-prefs-sanitize-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let low_path = dir.join("low.json");
        std::fs::write(&low_path, r#"{"font_size_px": -5.0, "line_height": 0.0}"#).unwrap();
        let loaded_low = TerminalPreferences::load_from_path(&low_path);
        assert_eq!(loaded_low.font_size_px, 10.0);
        assert_eq!(loaded_low.line_height, 1.0);

        let high_path = dir.join("high.json");
        std::fs::write(
            &high_path,
            r#"{"font_size_px": 999.0, "line_height": 12.5}"#,
        )
        .unwrap();
        let loaded_high = TerminalPreferences::load_from_path(&high_path);
        assert_eq!(loaded_high.font_size_px, 24.0);
        assert_eq!(loaded_high.line_height, 2.0);

        let inf_path = dir.join("inf.json");
        std::fs::write(&inf_path, r#"{"font_size_px": 1e39, "line_height": -1e39}"#).unwrap();
        let loaded_inf = TerminalPreferences::load_from_path(&inf_path);
        assert_eq!(loaded_inf.font_size_px, defaults.font_size_px);
        assert_eq!(loaded_inf.line_height, defaults.line_height);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn general_and_app_preferences_default_mega_mode_true_and_stay_backward_compatible() {
        assert!(GeneralPreferences::default().mega_mode);
        let default_app = AppPreferences::default();
        assert!(default_app.general.mega_mode);
        assert_eq!(default_app.terminal, TerminalPreferences::default());

        let dir =
            std::env::temp_dir().join(format!("xqcode-app-prefs-test-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);

        // Legacy preferences.json containing only TerminalPreferences fields defaults mega_mode to true.
        let legacy_path = dir.join("legacy.json");
        std::fs::write(
            &legacy_path,
            r#"{"theme_id": "dracula", "font_size_px": 15.0, "bold_as_bright": false}"#,
        )
        .unwrap();
        let from_legacy = AppPreferences::load_from_path(&legacy_path);
        assert_eq!(from_legacy.terminal.theme_id, "dracula");
        assert_eq!(from_legacy.terminal.font_size_px, 15.0);
        assert!(!from_legacy.terminal.bold_as_bright);
        assert!(from_legacy.general.mega_mode);
        assert_eq!(from_legacy.models, ModelPreferences::default());
        assert_eq!(from_legacy.models.group_by, ModelGroupBy::Provider);

        // Saving and reloading preserves mega_mode = false and model preferences,
        // and remains readable by TerminalPreferences.
        let custom = AppPreferences::new(
            TerminalPreferences {
                theme_id: "midnight".into(),
                font_size_px: 16.0,
                ..TerminalPreferences::default()
            },
            GeneralPreferences { mega_mode: false },
            ModelPreferences {
                hidden_models: vec!["codex:o3".into(), "agy:gemini-4-hydrogen".into()],
                recent_models: vec!["claude:claude-opus-5-5".into(), "codex:gpt-6.3".into()],
                group_by: ModelGroupBy::None,
            },
        );
        let roundtrip_path = dir.join("prefs.json");
        custom.save_to_path(&roundtrip_path);

        let reloaded = AppPreferences::load_from_path(&roundtrip_path);
        assert_eq!(reloaded, custom);
        assert!(!reloaded.general.mega_mode);
        assert_eq!(reloaded.models.group_by, ModelGroupBy::None);
        assert_eq!(
            reloaded.models.hidden_models,
            vec!["codex:o3".to_string(), "agy:gemini-4-hydrogen".to_string()]
        );
        assert_eq!(
            reloaded.models.recent_models,
            vec![
                "claude:claude-opus-5-5".to_string(),
                "codex:gpt-6.3".to_string()
            ]
        );
        assert_eq!(ModelGroupBy::Provider.label(), "Provider");
        assert_eq!(ModelGroupBy::None.label(), "None");

        let reloaded_terminal = TerminalPreferences::load_from_path(&roundtrip_path);
        assert_eq!(reloaded_terminal, custom.terminal);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn discovers_real_installed_nerd_fonts_and_resolves_missing_aliases() {
        let mac_fonts = vec![
            "Helvetica".to_string(),
            "Menlo".to_string(),
            "Monaco".to_string(),
            "Monaspace Neon".to_string(),
            "FiraCode Nerd Font Mono".to_string(),
            "SauceCodePro Nerd Font".to_string(),
            "MesloLGS NF".to_string(),
            "Apple Symbols".to_string(),
        ];

        let discovered = discover_terminal_fonts(&mac_fonts);
        assert_eq!(discovered[0], "MesloLGS NF");
        assert_eq!(discovered[1], "FiraCode Nerd Font Mono");
        assert_eq!(discovered[2], "SauceCodePro Nerd Font");
        assert!(discovered.contains(&"Monaspace Neon".to_string()));
        assert!(discovered.contains(&"Menlo".to_string()));
        assert!(!discovered.contains(&"Helvetica".to_string()));

        // Legacy/missing font names resolve to genuinely installed fonts on this machine.
        assert_eq!(
            resolve_installed_font("MesloLGS Nerd Font", &mac_fonts, &discovered),
            "MesloLGS NF"
        );
        assert_eq!(
            resolve_installed_font("FiraCode Nerd Font", &mac_fonts, &discovered),
            "FiraCode Nerd Font Mono"
        );
        assert_eq!(
            resolve_installed_font("JetBrainsMono Nerd Font", &mac_fonts, &discovered),
            "MesloLGS NF"
        );

        // Even when a plain monospace font is chosen, installed Nerd Fonts are injected as fallbacks.
        let prefs = TerminalPreferences {
            font_family: "Monaspace Neon".into(),
            ..TerminalPreferences::default()
        };
        let resolved = terminal_font_with_installed(&prefs, &mac_fonts);
        assert_eq!(resolved.family.as_ref(), "Monaspace Neon");
        let fb = resolved.fallbacks.expect("fallbacks must be populated");
        let list = fb.fallback_list();
        assert_eq!(list[0], "MesloLGS NF");
        assert!(list.iter().any(|f| f == "FiraCode Nerd Font Mono"));
        assert!(list.iter().any(|f| f == "SauceCodePro Nerd Font"));
        assert!(list.iter().any(|f| f == "Apple Symbols"));
        assert!(prefs.mouse_mode, "mouse mode must be enabled by default");
    }

    #[test]
    fn thread_agent_badge_maps_assistant_and_meeting_roles() {
        assert_eq!(
            thread_agent_badge(AgentKind::Agy, SessionRole::Assistant),
            ("✦", 0x202242, 0x818cf8)
        );
        assert_eq!(
            thread_agent_badge(AgentKind::Claude, SessionRole::Meeting),
            ("◎", 0x332818, 0xf0a84b)
        );
    }

    #[test]
    fn discover_terminal_fonts_always_prioritizes_bundled_meslo_nerd_font() {
        let empty = discover_terminal_fonts(&[]);
        assert_eq!(empty.first().map(String::as_str), Some(BUNDLED_NERD_FONT));

        let no_nerds = discover_terminal_fonts(&["Helvetica".into(), "Menlo".into()]);
        assert_eq!(
            no_nerds.first().map(String::as_str),
            Some(BUNDLED_NERD_FONT)
        );
        assert!(no_nerds.contains(&"Menlo".to_string()));
        assert!(is_bundled_font("MesloLGS NF"));
        assert!(is_bundled_font("meslolgs nf"));
        assert!(!is_bundled_font("Menlo"));
    }
}
