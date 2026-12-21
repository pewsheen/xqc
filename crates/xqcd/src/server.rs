use anyhow::Context;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{Semaphore, broadcast, mpsc};
use tokio::task::JoinHandle;
use xqcode_proto::{
    DaemonEvent, DaemonRequest, DaemonResponse, RpcEnvelope, RpcResponseEnvelope, SessionId,
    WireMessage,
};

use crate::session_mgr::DaemonState;

/// Maximum size in bytes accepted for a single NDJSON RPC line (2 MiB).
pub const MAX_RPC_LINE_BYTES: usize = 2 * 1024 * 1024;
/// Bounded per-connection outbound queue capacity so slow subscribers cannot OOM `xqcd`.
const OUTBOUND_CHANNEL_CAPACITY: usize = 256;
/// Maximum number of concurrent Unix socket client connections.
const MAX_CONCURRENT_CONNECTIONS: usize = 128;

/// Run the persistent Unix domain socket NDJSON RPC server until `state.shutdown()` is triggered.
pub async fn run_unix_server(state: Arc<DaemonState>, socket_path: PathBuf) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        let parent_existed = tokio::fs::try_exists(parent).await.unwrap_or(false);
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed creating socket parent dir {}", parent.display()))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let is_xqcode_dir = parent
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n == ".xqcode");
            if !parent_existed || is_xqcode_dir {
                tokio::fs::set_permissions(parent, std::fs::Permissions::from_mode(0o700))
                    .await
                    .with_context(|| {
                        format!(
                            "failed setting 0700 permissions on socket parent dir {}",
                            parent.display()
                        )
                    })?;
            }
        }
    }

    remove_stale_socket(&socket_path).await?;

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed binding Unix socket {}", socket_path.display()))?;

    #[cfg(unix)]
    let expected_uid: u32 = {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        tokio::fs::set_permissions(&socket_path, std::fs::Permissions::from_mode(0o600))
            .await
            .with_context(|| {
                format!(
                    "failed setting 0600 permissions on Unix socket {}",
                    socket_path.display()
                )
            })?;
        tokio::fs::metadata(&socket_path)
            .await
            .with_context(|| {
                format!(
                    "failed reading metadata for Unix socket {}",
                    socket_path.display()
                )
            })?
            .uid()
    };

    let conn_semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_CONNECTIONS));
    tracing::info!(socket = %socket_path.display(), "xqcd Unix socket server listening");

    loop {
        tokio::select! {
            _ = state.wait_shutdown() => {
                tracing::info!("xqcd Unix server shutting down");
                break;
            }
            accept_res = listener.accept() => {
                match accept_res {
                    Ok((stream, _addr)) => {
                        #[cfg(unix)]
                        match stream.peer_cred() {
                            Ok(cred) if cred.uid() == expected_uid => {}
                            Ok(cred) => {
                                tracing::warn!(
                                    peer_uid = cred.uid(),
                                    expected_uid,
                                    "rejecting Unix socket connection from mismatched UID"
                                );
                                continue;
                            }
                            Err(err) => {
                                tracing::warn!(
                                    "rejecting Unix socket connection: failed reading peer_cred: {err}"
                                );
                                continue;
                            }
                        }

                        let Ok(permit) = conn_semaphore.clone().try_acquire_owned() else {
                            tracing::warn!(
                                max_connections = MAX_CONCURRENT_CONNECTIONS,
                                "rejecting Unix socket connection: concurrent connection limit reached"
                            );
                            continue;
                        };

                        let conn_state = state.clone();
                        tokio::spawn(async move {
                            let _permit = permit;
                            let (reader, writer) = stream.into_split();
                            if let Err(err) = serve_ndjson_connection(conn_state, reader, writer).await {
                                tracing::debug!("Unix client connection ended: {err}");
                            }
                        });
                    }
                    Err(err) => {
                        tracing::warn!("Unix listener accept error: {err}");
                        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
                    }
                }
            }
        }
    }

    let _ = tokio::fs::remove_file(&socket_path).await;
    Ok(())
}

/// Run the exact same NDJSON RPC protocol over `stdin` / `stdout` (for SSH stdio tunneling).
pub async fn run_stdio_server(state: Arc<DaemonState>) -> anyhow::Result<()> {
    let stdin = tokio::io::stdin();
    let stdout = tokio::io::stdout();
    serve_ndjson_connection(state, stdin, stdout).await
}

/// Serve a single bidirectional NDJSON connection handling `RpcEnvelope` requests and
/// concurrent `DaemonEvent` streaming after `DaemonRequest::Subscribe`.
pub async fn serve_ndjson_connection<R, W>(
    state: Arc<DaemonState>,
    reader: R,
    mut writer: W,
) -> anyhow::Result<()>
where
    R: AsyncRead + Unpin,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<WireMessage>(OUTBOUND_CHANNEL_CAPACITY);

    let writer_handle: JoinHandle<anyhow::Result<()>> = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let mut line = serde_json::to_string(&msg)?;
            line.push('\n');
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;
        }
        Ok(())
    });

    let mut sub_task: Option<JoinHandle<()>> = None;
    let mut reader = BufReader::new(reader);
    let mut line_buf = Vec::with_capacity(4096);

    loop {
        let next_line = tokio::select! {
            _ = state.wait_shutdown() => break,
            res = read_bounded_line(&mut reader, &mut line_buf, MAX_RPC_LINE_BYTES) => res,
        };

        let line = match next_line {
            Ok(BoundedLine::Line(line)) => line,
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLong) => {
                let err_resp = WireMessage::Response(RpcResponseEnvelope {
                    id: 0,
                    result: DaemonResponse::Error {
                        code: -32600,
                        message: format!(
                            "RPC line exceeds maximum allowed size of {MAX_RPC_LINE_BYTES} bytes"
                        ),
                    },
                });
                let _ = out_tx.send(err_resp).await;
                break;
            }
            Err(err) => {
                tracing::debug!("client read error: {err}");
                break;
            }
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        let envelope: RpcEnvelope = match serde_json::from_str(trimmed) {
            Ok(env) => env,
            Err(err) => {
                let err_resp = WireMessage::Response(RpcResponseEnvelope {
                    id: 0,
                    result: DaemonResponse::Error {
                        code: -32700,
                        message: format!("invalid JSON RPC envelope: {err}"),
                    },
                });
                if out_tx.send(err_resp).await.is_err() {
                    break;
                }
                continue;
            }
        };

        if let DaemonRequest::Subscribe { session_id } = envelope.request {
            if let Some(prev) = sub_task.take() {
                prev.abort();
            }

            // Subscribe before sending the Subscribe response so no subsequent events are missed.
            let rx = state.subscribe();
            let resp = state.handle_request(envelope.request).await;
            let frame = WireMessage::Response(RpcResponseEnvelope {
                id: envelope.id,
                result: resp,
            });
            if out_tx.send(frame).await.is_err() {
                break;
            }

            let event_tx = out_tx.clone();
            let sub_state = state.clone();
            sub_task = Some(tokio::spawn(async move {
                forward_subscribed_events(sub_state, rx, session_id, event_tx).await;
            }));
        } else {
            let resp = state.handle_request(envelope.request).await;
            let frame = WireMessage::Response(RpcResponseEnvelope {
                id: envelope.id,
                result: resp,
            });
            if out_tx.send(frame).await.is_err() {
                break;
            }
        }
    }

    if let Some(task) = sub_task.take() {
        task.abort();
    }
    drop(out_tx);
    let _ = writer_handle.await;

    Ok(())
}

enum BoundedLine {
    Eof,
    Line(String),
    TooLong,
}

async fn read_bounded_line<R: AsyncBufRead + Unpin>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<BoundedLine> {
    buf.clear();
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            if buf.is_empty() {
                return Ok(BoundedLine::Eof);
            }
            break;
        }
        if let Some(pos) = avail.iter().position(|&b| b == b'\n') {
            let chunk = &avail[..pos];
            if buf.len().saturating_add(chunk.len()) > max_bytes {
                reader.consume(pos + 1);
                buf.clear();
                return Ok(BoundedLine::TooLong);
            }
            buf.extend_from_slice(chunk);
            reader.consume(pos + 1);
            break;
        } else {
            let avail_len = avail.len();
            if buf.len().saturating_add(avail_len) > max_bytes {
                reader.consume(avail_len);
                buf.clear();
                return Ok(BoundedLine::TooLong);
            }
            buf.extend_from_slice(avail);
            reader.consume(avail_len);
        }
    }
    while buf.last().is_some_and(|&b| b == b'\r' || b == b'\n') {
        buf.pop();
    }
    Ok(BoundedLine::Line(String::from_utf8_lossy(buf).into_owned()))
}

async fn forward_subscribed_events(
    state: Arc<DaemonState>,
    mut rx: broadcast::Receiver<DaemonEvent>,
    filter_session: Option<SessionId>,
    out_tx: mpsc::Sender<WireMessage>,
) {
    loop {
        let ev = tokio::select! {
            _ = state.wait_shutdown() => break,
            recv = rx.recv() => match recv {
                Ok(ev) => ev,
                Err(broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "subscriber lagged behind DaemonEvent broadcast");
                    continue;
                }
                Err(broadcast::error::RecvError::Closed) => break,
            }
        };

        if event_matches_filter(&ev, filter_session) {
            match out_tx.try_send(WireMessage::Event(ev)) {
                Ok(()) => {}
                Err(mpsc::error::TrySendError::Full(_)) => {
                    tracing::warn!(
                        "dropping DaemonEvent for slow subscriber (outbound queue full)"
                    );
                }
                Err(mpsc::error::TrySendError::Closed(_)) => break,
            }
        }
    }
}

fn event_matches_filter(event: &DaemonEvent, filter: Option<SessionId>) -> bool {
    let Some(target) = filter else {
        return true;
    };
    match event {
        DaemonEvent::SessionCreated { session } | DaemonEvent::SessionUpdated { session } => {
            session.id == target
        }
        DaemonEvent::SessionClosed { session_id, .. }
        | DaemonEvent::MessageDelta { session_id, .. }
        | DaemonEvent::PtyOutput { session_id, .. }
        | DaemonEvent::QuotaRetryScheduled { session_id, .. }
        | DaemonEvent::HandoffCompleted { session_id, .. }
        | DaemonEvent::TelemetryUpdated { session_id, .. }
        | DaemonEvent::InteractionResolved { session_id, .. }
        | DaemonEvent::PlanUpdated { session_id, .. } => *session_id == target,
        DaemonEvent::InteractionRequested { interaction } => interaction.session_id == target,
        DaemonEvent::ChatMessageAdded { message } => message.session_id == target,
        DaemonEvent::SwarmUpdated { swarm } => {
            swarm.workers.iter().any(|w| w.session_id == Some(target))
        }
        DaemonEvent::ArtifactAdded { artifact } => artifact.session_id == Some(target),
        DaemonEvent::MemoryUpdated { entry } => entry.source_session_id == Some(target),
        DaemonEvent::VoiceTranscriptReady { session_id, .. } => *session_id == Some(target),
        DaemonEvent::ProjectsUpdated { .. }
        | DaemonEvent::OneForAllUpdated { .. }
        | DaemonEvent::MemoryDeleted { .. }
        | DaemonEvent::PairedDevicesUpdated { .. }
        | DaemonEvent::VoiceCaptureStateChanged { .. }
        | DaemonEvent::UsageLimitsUpdated { .. }
        | DaemonEvent::ModelPolicyUpdated { .. } => false,
    }
}

async fn remove_stale_socket(socket_path: &Path) -> anyhow::Result<()> {
    #[cfg_attr(not(unix), allow(unused_variables))]
    let Ok(meta) = tokio::fs::symlink_metadata(socket_path).await else {
        return Ok(());
    };

    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if !meta.file_type().is_socket() {
            anyhow::bail!(
                "refusing to remove non-socket path at {}",
                socket_path.display()
            );
        }
    }

    if tokio::net::UnixStream::connect(socket_path).await.is_ok() {
        anyhow::bail!(
            "another xqcd daemon is already listening on {}",
            socket_path.display()
        );
    }

    tokio::fs::remove_file(socket_path)
        .await
        .with_context(|| format!("failed removing stale socket {}", socket_path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use xqcode_proto::{ChatRole, new_id};

    #[test]
    fn event_filter_matches_message_delta_by_session() {
        let s1 = new_id();
        let s2 = new_id();
        let ev = DaemonEvent::MessageDelta {
            session_id: s1,
            role: ChatRole::Assistant,
            delta: "hello".to_string(),
        };
        assert!(event_matches_filter(&ev, None));
        assert!(event_matches_filter(&ev, Some(s1)));
        assert!(!event_matches_filter(&ev, Some(s2)));
    }

    #[tokio::test]
    async fn serve_ndjson_connection_rejects_oversized_rpc_line() {
        let tmp = tempfile::tempdir().unwrap();
        let state = DaemonState::start(crate::DaemonConfig {
            socket_path: tmp.path().join("xqcd.sock"),
            db_path: PathBuf::from(":memory:"),
            workspace_path: tmp.path().to_path_buf(),
            ..crate::DaemonConfig::default()
        })
        .await
        .unwrap();

        let (mut client, server_stream) = tokio::io::duplex(64 * 1024);
        let (server_reader, server_writer) = tokio::io::split(server_stream);
        let serve_state = state.clone();
        let server_task = tokio::spawn(async move {
            serve_ndjson_connection(serve_state, server_reader, server_writer).await
        });

        let oversized = vec![b'a'; MAX_RPC_LINE_BYTES + 128];
        let write_task = tokio::spawn(async move {
            let _ = client.write_all(&oversized).await;
            let _ = client.write_all(b"\n").await;
            let _ = client.flush().await;
            let mut resp = String::new();
            let mut r = BufReader::new(client);
            let _ = r.read_line(&mut resp).await;
            resp
        });

        let resp_line = write_task.await.unwrap();
        let wire: WireMessage = serde_json::from_str(resp_line.trim()).expect("JSON-RPC error");
        match wire {
            WireMessage::Response(env) => match env.result {
                DaemonResponse::Error { code, message } => {
                    assert_eq!(code, -32600);
                    assert!(message.contains("exceeds maximum allowed size"));
                }
                other => panic!("expected Error response, got {other:?}"),
            },
            other => panic!("expected Response frame, got {other:?}"),
        }

        let _ = server_task.await;
        state.shutdown();
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn run_unix_server_sets_0700_dir_and_0600_socket_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let tmp = tempfile::tempdir().unwrap();
        let sock_dir = tmp.path().join(".xqcode");
        let sock_path = sock_dir.join("xqcd.sock");
        let state = DaemonState::start(crate::DaemonConfig {
            socket_path: sock_path.clone(),
            db_path: PathBuf::from(":memory:"),
            workspace_path: tmp.path().to_path_buf(),
            ..crate::DaemonConfig::default()
        })
        .await
        .unwrap();

        let srv_state = state.clone();
        let srv_sock = sock_path.clone();
        let srv_task = tokio::spawn(async move { run_unix_server(srv_state, srv_sock).await });

        for _ in 0..40 {
            if sock_path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(sock_path.exists(), "expected Unix socket to be bound");

        let dir_mode = std::fs::metadata(&sock_dir).unwrap().permissions().mode() & 0o777;
        let sock_mode = std::fs::metadata(&sock_path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "socket parent dir must have 0700 mode");
        assert_eq!(sock_mode, 0o600, "Unix socket file must have 0600 mode");

        state.shutdown();
        let _ = tokio::time::timeout(std::time::Duration::from_secs(3), srv_task).await;
    }
}
