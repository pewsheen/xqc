use anyhow::Result;
use clap::Parser;
use std::path::PathBuf;
use xqcode_cli::mcp::{DaemonTarget, run_stdio};

#[derive(Debug, Parser)]
#[command(
    name = "xqc-mcp",
    version,
    about = "Model Context Protocol (MCP) JSON-RPC 2.0 stdio server for xQcode (xqcd)"
)]
struct McpCli {
    /// Path to the local xqcd Unix socket (overrides XQCODE_SOCKET / ~/.xqcode/xqcd.sock)
    #[arg(long, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Connect to a remote xqcd daemon over SSH (`ssh -T <TARGET> xqcd serve-stdio`)
    #[arg(long, value_name = "TARGET")]
    ssh: Option<String>,
}

#[tokio::main]
async fn main() -> Result<()> {
    let cli = McpCli::parse();
    let target = DaemonTarget::from_options(cli.socket, cli.ssh)?;
    run_stdio(target).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::CommandFactory;

    #[test]
    fn clap_definition_passes_debug_assert() {
        McpCli::command().debug_assert();
    }
}
