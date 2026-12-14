pub mod mobile_http;
pub mod pty_mux;
pub mod remote;
pub mod server;
pub mod session_mgr;

pub use mobile_http::MobileHttpServer;
pub use pty_mux::{PTY_RING_BUFFER_BYTES, PtyManager, PtySessionHandle};
pub use remote::{
    LocalAdvertHost, build_ssh_stdio_args, discover_tailscale_local_host, discover_tailscale_peers,
    parse_tailscale_self_json, parse_tailscale_status_json,
};
pub use server::{run_stdio_server, run_unix_server, serve_ndjson_connection};
pub use session_mgr::{DaemonConfig, DaemonState};

use std::path::PathBuf;

/// Returns the default Unix domain socket path (`~/.xqcode/xqcd.sock`),
/// overridable via the `XQCODE_SOCKET` environment variable.
pub fn default_socket_path() -> PathBuf {
    if let Ok(raw) = std::env::var("XQCODE_SOCKET") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return PathBuf::from(trimmed);
        }
    }
    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xqcode")
        .join("xqcd.sock")
}
