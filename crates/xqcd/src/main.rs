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
    /// Stop a running xqcd daemon cleanly (with PID fallback if the socket is unresponsive)
    Stop {
        /// Unix domain socket path (defaults to ~/.xqcode/xqcd.sock or $XQCODE_SOCKET)
        #[arg(long)]
        socket: Option<PathBuf>,
        /// Also clear persisted sessions before stopping
        #[arg(long, default_value_t = false)]
        clear_sessions: bool,
    },
}

fn pid_file_path(socket_path: &std::path::Path) -> PathBuf {
    let mut os = socket_path.as_os_str().to_os_string();
    os.push(".pid");
    PathBuf::from(os)
}

fn write_pid_file(socket_path: &std::path::Path) {
    let pid_path = pid_file_path(socket_path);
    if let Some(parent) = pid_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&pid_path, format!("{}\n", std::process::id()));
}

fn cleanup_runtime_files(socket_path: &std::path::Path) {
    let _ = std::fs::remove_file(socket_path);
    let _ = std::fs::remove_file(pid_file_path(socket_path));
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
            write_pid_file(&socket_path);
            let server_state = state.clone();
            let server_socket_path = socket_path.clone();
            let mut server_task =
                tokio::spawn(
                    async move { run_unix_server(server_state, server_socket_path).await },
                );
            let shutdown_notify = state.shutdown_notify();

            let mut explicit_shutdown = false;
            tokio::select! {
                res = &mut server_task => {
                    state.shutdown();
                    cleanup_runtime_files(&socket_path);
                    res.context("xqcd unix server task panicked")??;
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal, stopping xqcd");
                    explicit_shutdown = true;
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), server_task).await;
                    cleanup_runtime_files(&socket_path);
                }
                _ = shutdown_notify.notified() => {
                    tracing::info!("received RPC shutdown notification, stopping xqcd");
                    explicit_shutdown = true;
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), server_task).await;
                    cleanup_runtime_files(&socket_path);
                }
            }
            if explicit_shutdown {
                // Guarantee immediate process termination so any stuck spawn_blocking probe
                // (CLI discovery, git, PTY wait) can never leave xqcd lingering as a zombie.
                std::process::exit(0);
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

            let mut explicit_shutdown = false;
            tokio::select! {
                res = &mut stdio_task => {
                    state.shutdown();
                    res.context("xqcd stdio server task panicked")??;
                }
                _ = shutdown_signal() => {
                    tracing::info!("received shutdown signal, stopping xqcd serve-stdio");
                    explicit_shutdown = true;
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), stdio_task).await;
                }
                _ = shutdown_notify.notified() => {
                    tracing::info!("received RPC shutdown notification, stopping xqcd serve-stdio");
                    explicit_shutdown = true;
                    state.shutdown();
                    let _ = tokio::time::timeout(std::time::Duration::from_millis(1500), stdio_task).await;
                }
            }
            if explicit_shutdown {
                std::process::exit(0);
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

        Commands::Stop {
            socket,
            clear_sessions,
        } => {
            let socket_path = socket.unwrap_or_else(default_socket_path);
            let mut stopped = false;
            if let Ok(stream) = UnixStream::connect(&socket_path).await {
                let (reader, mut writer) = stream.into_split();
                let req = RpcEnvelope {
                    id: 1,
                    request: DaemonRequest::Shutdown { clear_sessions },
                };
                if let Ok(mut line) = serde_json::to_string(&req) {
                    line.push('\n');
                    let _ = writer.write_all(line.as_bytes()).await;
                    let _ = writer.flush().await;
                    let mut lines = BufReader::new(reader).lines();
                    let _ =
                        tokio::time::timeout(std::time::Duration::from_secs(2), lines.next_line())
                            .await;
                }
                for _ in 0..30 {
                    if !socket_path.exists() || UnixStream::connect(&socket_path).await.is_err() {
                        stopped = true;
                        break;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                }
            }

            #[cfg(unix)]
            if !stopped {
                let pid_path = pid_file_path(&socket_path);
                if let Ok(raw) = std::fs::read_to_string(&pid_path)
                    && let Ok(pid) = raw.trim().parse::<u32>()
                    && pid > 1
                {
                    let pid_str = pid.to_string();
                    let _ = std::process::Command::new("/bin/kill")
                        .args(["-TERM", &pid_str])
                        .status();
                    tokio::time::sleep(std::time::Duration::from_millis(300)).await;
                    if std::process::Command::new("/bin/kill")
                        .args(["-0", &pid_str])
                        .status()
                        .is_ok_and(|s| s.success())
                    {
                        let _ = std::process::Command::new("/bin/kill")
                            .args(["-KILL", &pid_str])
                            .status();
                    }
                    stopped = true;
                }
            }

            cleanup_runtime_files(&socket_path);
            println!(
                "{}",
                serde_json::json!({
                    "stopped": stopped,
                    "socket": socket_path,
                })
            );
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
