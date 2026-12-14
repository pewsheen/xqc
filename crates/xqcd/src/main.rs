use anyhow::Context;
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tracing_subscriber::EnvFilter;
use xqcd::{DaemonConfig, DaemonState, default_socket_path, run_stdio_server, run_unix_server};
use xqcode_core::{Ledger, QuotaConfig};
use xqcode_proto::{DaemonRequest, DaemonResponse, RpcEnvelope, WireMessage};

#[derive(Parser, Debug)]
#[command(
    name = "xqcd",
    version,
    about = "xQcode persistent session, PTY, and swarm daemon"
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Subcommand, Debug)]
enum Commands {
    /// Run the persistent xqcd Unix domain socket server
    Serve {
        /// Unix domain socket path (defaults to ~/.xqcode/xqcd.sock or $XQCODE_SOCKET)
        #[arg(long)]
        socket: Option<PathBuf>,
        /// SQLite WAL ledger database path
        #[arg(long)]
        db: Option<PathBuf>,
        /// Default workspace path for skills, hooks, and sessions
        #[arg(long)]
        workspace: Option<PathBuf>,
        /// Initial exponential backoff seconds when provider rate-limit omits Retry-After
        #[arg(long, default_value_t = 15.0)]
        quota_base_secs: f64,
        /// Maximum automatic quota retry attempts per failure streak
        #[arg(long, default_value_t = 5)]
        quota_max_attempts: u32,
    },
    /// Run the xqcd NDJSON protocol over stdin/stdout (for SSH stdio tunneling)
    ServeStdio {
        /// SQLite WAL ledger database path
        #[arg(long)]
        db: Option<PathBuf>,
        /// Default workspace path for skills, hooks, and sessions
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
    /// Query status from a running xqcd daemon over Unix socket
    Status {
        /// Unix domain socket path (defaults to ~/.xqcode/xqcd.sock or $XQCODE_SOCKET)
        #[arg(long)]
        socket: Option<PathBuf>,
    },
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    // Always write logs to stderr so `serve-stdio` stdout remains pure NDJSON.
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .init();

    let cli = Cli::parse();

    match cli.command {
        Commands::Serve {
            socket,
            db,
            workspace,
            quota_base_secs,
            quota_max_attempts,
        } => {
            let socket_path = socket.unwrap_or_else(default_socket_path);
            let db_path = db.unwrap_or_else(Ledger::default_path);
            let workspace_path = workspace
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

            let quota_config = QuotaConfig {
                base_backoff_secs: quota_base_secs.max(0.0),
                max_attempts: quota_max_attempts,
                ..QuotaConfig::default()
            };

            let config = DaemonConfig {
                socket_path: socket_path.clone(),
                db_path,
                workspace_path,
                quota_config,
                ..DaemonConfig::default()
            };

            let state = DaemonState::start(config).await?;
            let server_state = state.clone();
            let server_socket_path = socket_path.clone();
            let mut server_task =
                tokio::spawn(
                    async move { run_unix_server(server_state, server_socket_path).await },
                );
            let shutdown_notify = state.shutdown_notify();

            tokio::select! {
                res = &mut server_task => {
                    state.shutdown();
                    let _ = tokio::fs::remove_file(&socket_path).await;
                    res.context("xqcd unix server task panicked")??;
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal, stopping xqcd");
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
                    let _ = tokio::fs::remove_file(&socket_path).await;
                }
                _ = shutdown_notify.notified() => {
                    tracing::info!("received RPC shutdown notification, stopping xqcd");
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), server_task).await;
                    let _ = tokio::fs::remove_file(&socket_path).await;
                }
            }
        }

        Commands::ServeStdio { db, workspace } => {
            let db_path = db.unwrap_or_else(Ledger::default_path);
            let workspace_path = workspace
                .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));

            let config = DaemonConfig {
                db_path,
                workspace_path,
                ..DaemonConfig::default()
            };

            let state = DaemonState::start(config).await?;
            let stdio_state = state.clone();
            let mut stdio_task = tokio::spawn(async move { run_stdio_server(stdio_state).await });
            let shutdown_notify = state.shutdown_notify();

            tokio::select! {
                res = &mut stdio_task => {
                    state.shutdown();
                    res.context("xqcd stdio server task panicked")??;
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal, stopping xqcd serve-stdio");
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stdio_task).await;
                }
                _ = shutdown_notify.notified() => {
                    tracing::info!("received RPC shutdown notification, stopping xqcd serve-stdio");
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_secs(2), stdio_task).await;
                }
            }
        }

        Commands::Status { socket } => {
            let socket_path = socket.unwrap_or_else(default_socket_path);
            let stream = UnixStream::connect(&socket_path).await.with_context(|| {
                format!("failed connecting to xqcd at {}", socket_path.display())
            })?;
            let (reader, mut writer) = stream.into_split();

            let req = RpcEnvelope {
                id: 1,
                request: DaemonRequest::DaemonStatus,
            };
            let mut line = serde_json::to_string(&req)?;
            line.push('\n');
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;

            let mut lines = BufReader::new(reader).lines();
            let Some(resp_line) = lines.next_line().await? else {
                anyhow::bail!("xqcd closed connection before sending status response");
            };
            let wire: WireMessage = serde_json::from_str(&resp_line)?;
            match wire {
                WireMessage::Response(env) => match env.result {
                    DaemonResponse::Ok { data } => {
                        println!("{}", serde_json::to_string_pretty(&data)?);
                    }
                    DaemonResponse::Error { code, message } => {
                        anyhow::bail!("daemon returned error ({code}): {message}");
                    }
                },
                WireMessage::Event(ev) => {
                    anyhow::bail!("unexpected event frame instead of status response: {ev:?}");
                }
            }
        }
    }

    Ok(())
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let terminate = async {
        if let Ok(mut sig) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            sig.recv().await;
        } else {
            std::future::pending::<()>().await;
        }
    };
    #[cfg(not(unix))]
    let terminate = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {}
        _ = terminate => {}
    }
}
