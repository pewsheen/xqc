use gpui::{AssetSource, SharedString};
use std::borrow::Cow;
use xqcode_proto::{AgentKind, SessionRole};

pub const ICON_SHELL: &str = "icons/shell.svg";
pub const ICON_CLAUDE: &str = "icons/claude.svg";
pub const ICON_ANTIGRAVITY: &str = "icons/antigravity.svg";
pub const ICON_CODEX: &str = "icons/codex.svg";
pub const ICON_PI: &str = "icons/pi.svg";
pub const ICON_OPENCODE: &str = "icons/opencode.svg";
pub const ICON_MEETING: &str = "icons/meeting.svg";
pub const ICON_ASSISTANT: &str = "icons/assistant.svg";
pub const ICON_SETTINGS: &str = "icons/settings.svg";
pub const ICON_USAGE: &str = "icons/usage.svg";
pub const ICON_SPLIT_RIGHT: &str = "icons/split_right.svg";
pub const ICON_SPLIT_DOWN: &str = "icons/split_down.svg";
pub const ICON_CLOSE_PANE: &str = "icons/close_pane.svg";
pub const ICON_MIC: &str = "icons/mic.svg";
pub const ICON_COMMAND: &str = "icons/command.svg";
pub const ICON_MORE: &str = "icons/more.svg";
pub const ICON_ATTACH: &str = "icons/attach.svg";

/// Returns `(svg_asset_path, brand_rgb_hex)` for any thread's agent, Shepherd assistant, or meeting role.
/// When no coding agent is active (`AgentKind::Shell`), shows the crisp Shell terminal icon.
pub fn thread_icon(agent: AgentKind, role: SessionRole) -> (&'static str, u32) {
    if role == SessionRole::Assistant {
        return (ICON_ASSISTANT, 0x818cf8);
    }
    if role == SessionRole::Meeting {
        return (ICON_MEETING, 0xf0a84b);
    }
    match agent {
        AgentKind::Shell => (ICON_SHELL, 0x9aa0aa),
        AgentKind::Claude => (ICON_CLAUDE, 0xe68a5c),
        AgentKind::Agy => (ICON_ANTIGRAVITY, 0x58a6ff),
        AgentKind::Codex => (ICON_CODEX, 0x52c99a),
        AgentKind::Pi => (ICON_PI, 0xb38cf5),
        AgentKind::OpenCode => (ICON_OPENCODE, 0xe678a8),
        AgentKind::Mock => (ICON_SHELL, 0x8b8d94),
    }
}

// Terminal window `>_` icon (shown when plain shell / no active coding agent)
const SVG_SHELL: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <rect x="1.5" y="2.5" width="13" height="11" rx="2.2" stroke="currentColor" stroke-width="1.35"/>
  <path d="M4.5 6.2L6.8 8.2L4.5 10.2" stroke="currentColor" stroke-width="1.4" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M8.5 10.2H11.5" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>
</svg>"#;

// Claude sunburst / starburst brand mark
const SVG_CLAUDE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M8 1.4V5.2M8 10.8V14.6M1.4 8H5.2M10.8 8H14.6M3.3 3.3L6 6M10 10L12.7 12.7M12.7 3.3L10 6M6 10L3.3 12.7" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>
  <circle cx="8" cy="8" r="1.6" fill="currentColor"/>
</svg>"#;

// Antigravity floating delta / orbital A-spark mark
const SVG_ANTIGRAVITY: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M8 2L13.2 13H10.7L9.5 10.2H6.5L5.3 13H2.8L8 2Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>
  <path d="M6.9 8.2H9.1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>
  <circle cx="8" cy="2" r="1.2" fill="currentColor"/>
</svg>"#;

// OpenAI Codex hexagonal blossom / knot mark
const SVG_CODEX: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M8 1.8L13.2 4.8V11.2L8 14.2L2.8 11.2V4.8L8 1.8Z" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>
  <path d="M8 5.2L10.4 6.6V9.4L8 10.8L5.6 9.4V6.6L8 5.2Z" stroke="currentColor" stroke-width="1.25" stroke-linejoin="round"/>
  <path d="M8 1.8V5.2M13.2 4.8L10.4 6.6M13.2 11.2L10.4 9.4M8 14.2V10.8M2.8 11.2L5.6 9.4M2.8 4.8L5.6 6.6" stroke="currentColor" stroke-width="1.15" stroke-linecap="round"/>
</svg>"#;

// Pi geometric symbol mark
const SVG_PI: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M2.6 4.5H13.4" stroke="currentColor" stroke-width="1.6" stroke-linecap="round"/>
  <path d="M5.6 4.5V11.2C5.6 12.1 5 12.8 4.2 13" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>
  <path d="M10.4 4.5V11.2C10.4 12.3 11.2 12.9 12.4 12.7" stroke="currentColor" stroke-width="1.55" stroke-linecap="round"/>
</svg>"#;

// OpenCode bracket-cube mark
const SVG_OPENCODE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M5.5 4.2L2.2 8L5.5 11.8" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>
  <path d="M10.5 4.2L13.8 8L10.5 11.8" stroke="currentColor" stroke-width="1.5" stroke-linecap="round" stroke-linejoin="round"/>
  <circle cx="8" cy="8" r="1.6" fill="currentColor"/>
</svg>"#;

// Emergency Meeting broadcast / multi-agent sync mark
const SVG_MEETING: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <circle cx="8" cy="8" r="2.2" fill="currentColor"/>
  <circle cx="8" cy="8" r="5.5" stroke="currentColor" stroke-width="1.35" stroke-dasharray="2.4 2"/>
  <circle cx="8" cy="2.3" r="1.1" fill="currentColor"/>
  <circle cx="13" cy="10.8" r="1.1" fill="currentColor"/>
  <circle cx="3" cy="10.8" r="1.1" fill="currentColor"/>
</svg>"#;

// Shepherd app-wide root assistant 4-point celestial spark / conductor mark
const SVG_ASSISTANT: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M8 1.5L9.55 6.45L14.5 8L9.55 9.55L8 14.5L6.45 9.55L1.5 8L6.45 6.45L8 1.5Z" fill="currentColor" fill-opacity="0.18" stroke="currentColor" stroke-width="1.35" stroke-linejoin="round"/>
  <circle cx="8" cy="8" r="1.35" fill="currentColor"/>
  <circle cx="12.6" cy="3.4" r="0.95" fill="currentColor"/>
</svg>"#;

// Crisp macOS-style Settings gear icon
const SVG_SETTINGS: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <circle cx="8" cy="8" r="2.3" stroke="currentColor" stroke-width="1.35"/>
  <path d="M8 1.8V3.2M8 12.8V14.2M1.8 8H3.2M12.8 8H14.2M3.6 3.6L4.6 4.6M11.4 11.4L12.4 12.4M12.4 3.6L11.4 4.6M4.6 11.4L3.6 12.4" stroke="currentColor" stroke-width="1.45" stroke-linecap="round"/>
  <circle cx="8" cy="8" r="4.9" stroke="currentColor" stroke-width="1.2"/>
</svg>"#;

// Usage / quota gauge dial icon for sidebar footer
const SVG_USAGE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M2.63 12.3A6.2 6.2 0 1 1 13.37 12.3" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>
  <path d="M8 9.2L11.1 6.1" stroke="currentColor" stroke-width="1.4" stroke-linecap="round"/>
  <circle cx="8" cy="9.2" r="1.2" fill="currentColor"/>
</svg>"#;

// Split Right (side-by-side columns, Rex / iTerm2 style)
const SVG_SPLIT_RIGHT: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <rect x="1.75" y="2.5" width="12.5" height="11" rx="2" stroke="currentColor" stroke-width="1.3"/>
  <path d="M8 2.5V13.5" stroke="currentColor" stroke-width="1.3"/>
</svg>"#;

// Split Down (stacked rows, Rex / iTerm2 style)
const SVG_SPLIT_DOWN: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <rect x="1.75" y="2.5" width="12.5" height="11" rx="2" stroke="currentColor" stroke-width="1.3"/>
  <path d="M1.75 8H14.25" stroke="currentColor" stroke-width="1.3"/>
</svg>"#;

// Crisp close pane × mark
const SVG_CLOSE_PANE: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M4.5 4.5L11.5 11.5M11.5 4.5L4.5 11.5" stroke="currentColor" stroke-width="1.5" stroke-linecap="round"/>
</svg>"#;

// Push-to-talk microphone capsule on a stand
const SVG_MIC: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <rect x="5.6" y="1.6" width="4.8" height="8" rx="2.4" stroke="currentColor" stroke-width="1.35"/>
  <path d="M3.4 7.6C3.4 10.15 5.46 12.2 8 12.2C10.54 12.2 12.6 10.15 12.6 7.6" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>
  <path d="M8 12.2V14.4M5.9 14.4H10.1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round"/>
</svg>"#;

// macOS Command symbol (⌘) — clean icon-only glyph for Command Palette trigger
const SVG_COMMAND: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M5.75 5.75H3.75C2.78 5.75 2 4.97 2 4C2 3.03 2.78 2.25 3.75 2.25C4.72 2.25 5.75 3.03 5.75 4V12C5.75 12.97 4.72 13.75 3.75 13.75C2.78 13.75 2 12.97 2 12C2 11.03 2.78 10.25 3.75 10.25H12.25C13.22 10.25 14 11.03 14 12C14 12.97 13.22 13.75 12.25 13.75C11.28 13.75 10.25 12.97 10.25 12V4C10.25 3.03 11.28 2.25 12.25 2.25C13.22 2.25 14 3.03 14 4C14 4.97 13.22 5.75 12.25 5.75H5.75Z" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"#;

// Horizontal ellipsis (···) for header overflow actions menu
const SVG_MORE: &[u8] =
    br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <circle cx="3.5" cy="8" r="1.25" fill="currentColor"/>
  <circle cx="8" cy="8" r="1.25" fill="currentColor"/>
  <circle cx="12.5" cy="8" r="1.25" fill="currentColor"/>
</svg>"#;

// Minimalist paperclip icon for attaching images and files in Chat mode
const SVG_ATTACH: &[u8] = br#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 16 16" fill="none">
  <path d="M12.35 7.4L7.25 12.5C5.9 13.85 3.7 13.85 2.35 12.5C1 11.15 1 8.95 2.35 7.6L8.2 1.75C9.1 0.85 10.55 0.85 11.45 1.75C12.35 2.65 12.35 4.1 11.45 5L5.6 10.85C5.15 11.3 4.42 11.3 3.97 10.85C3.52 10.4 3.52 9.67 3.97 9.22L9.1 4.1" stroke="currentColor" stroke-width="1.35" stroke-linecap="round" stroke-linejoin="round"/>
</svg>"#;

pub struct EmbeddedAssets;

impl AssetSource for EmbeddedAssets {
    fn load(&self, path: &str) -> gpui::Result<Option<Cow<'static, [u8]>>> {
        let bytes = match path {
            ICON_SHELL => Some(SVG_SHELL),
            ICON_CLAUDE => Some(SVG_CLAUDE),
            ICON_ANTIGRAVITY => Some(SVG_ANTIGRAVITY),
            ICON_CODEX => Some(SVG_CODEX),
            ICON_PI => Some(SVG_PI),
            ICON_OPENCODE => Some(SVG_OPENCODE),
            ICON_MEETING => Some(SVG_MEETING),
            ICON_ASSISTANT => Some(SVG_ASSISTANT),
            ICON_SETTINGS => Some(SVG_SETTINGS),
            ICON_USAGE => Some(SVG_USAGE),
            ICON_SPLIT_RIGHT => Some(SVG_SPLIT_RIGHT),
            ICON_SPLIT_DOWN => Some(SVG_SPLIT_DOWN),
            ICON_CLOSE_PANE => Some(SVG_CLOSE_PANE),
            ICON_MIC => Some(SVG_MIC),
            ICON_COMMAND => Some(SVG_COMMAND),
            ICON_MORE => Some(SVG_MORE),
            ICON_ATTACH => Some(SVG_ATTACH),
            _ => None,
        };
        Ok(bytes.map(Cow::Borrowed))
    }

    fn list(&self, path: &str) -> gpui::Result<Vec<SharedString>> {
        let all = [
            ICON_SHELL,
            ICON_CLAUDE,
            ICON_ANTIGRAVITY,
            ICON_CODEX,
            ICON_PI,
            ICON_OPENCODE,
            ICON_MEETING,
            ICON_ASSISTANT,
            ICON_SETTINGS,
            ICON_USAGE,
            ICON_SPLIT_RIGHT,
            ICON_SPLIT_DOWN,
            ICON_CLOSE_PANE,
            ICON_MIC,
            ICON_COMMAND,
            ICON_MORE,
            ICON_ATTACH,
        ];
        Ok(all
            .into_iter()
            .filter(|p| p.starts_with(path))
            .map(SharedString::from)
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn embedded_svg_assets_load_and_map_shell_and_agent_logos() {
        let assets = EmbeddedAssets;
        for path in [
            ICON_SHELL,
            ICON_CLAUDE,
            ICON_ANTIGRAVITY,
            ICON_CODEX,
            ICON_PI,
            ICON_OPENCODE,
            ICON_MEETING,
            ICON_ASSISTANT,
            ICON_SETTINGS,
            ICON_USAGE,
            ICON_SPLIT_RIGHT,
            ICON_SPLIT_DOWN,
            ICON_CLOSE_PANE,
            ICON_MIC,
            ICON_COMMAND,
            ICON_MORE,
            ICON_ATTACH,
        ] {
            let loaded = assets.load(path).unwrap().expect("asset must exist");
            let text = std::str::from_utf8(&loaded).unwrap();
            assert!(text.contains("<svg"), "expected valid svg for {path}");
        }
        assert_eq!(
            thread_icon(AgentKind::Agy, SessionRole::Assistant),
            (ICON_ASSISTANT, 0x818cf8)
        );
        assert_eq!(
            thread_icon(AgentKind::Shell, SessionRole::Standard).0,
            ICON_SHELL
        );
        assert_eq!(
            thread_icon(AgentKind::Claude, SessionRole::Standard).0,
            ICON_CLAUDE
        );
        assert_eq!(
            thread_icon(AgentKind::Agy, SessionRole::Standard).0,
            ICON_ANTIGRAVITY
        );
        assert_eq!(
            thread_icon(AgentKind::Codex, SessionRole::Standard).0,
            ICON_CODEX
        );
        assert_eq!(
            thread_icon(AgentKind::Agy, SessionRole::Meeting).0,
            ICON_MEETING
        );
    }
}
