pub mod app;
pub mod composer_input;
pub mod daemon_bridge;
pub mod icons;
pub mod markdown;
pub mod state;
pub mod terminal;
pub mod theme;
pub mod tray;
pub mod views;

pub use app::XqcodeApp;
pub use daemon_bridge::{
    BridgeNotification, DaemonBridge, default_socket_path, resolve_xqcd_binary,
};
pub use state::{CommandAction, ProjectEntry, RightTab, WorkspaceState, launch_providers};
pub use terminal::{StyledTerminalLine, StyledTerminalSpan, TerminalPaneState};
