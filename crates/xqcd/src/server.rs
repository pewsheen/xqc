use anyhow::Context;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use xqcode_proto::{
    DaemonEvent, DaemonRequest, DaemonResponse, RpcEnvelope, RpcResponseEnvelope, SessionId,
    WireMessage,
};

use crate::session_mgr::DaemonState;

/// Run the persistent Unix domain socket NDJSON RPC server until `state.shutdown()` is triggered.
pub async fn run_unix_server(state: Arc<DaemonState>, socket_path: PathBuf) -> anyhow::Result<()> {
    if let Some(parent) = socket_path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent)
            .await
            .with_context(|| format!("failed creating socket parent dir {}", parent.display()))?;
    }

    remove_stale_socket(&socket_path).await?;

    let listener = UnixListener::bind(&socket_path)
        .with_context(|| format!("failed binding Unix socket {}", socket_path.display()))?;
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
                        let conn_state = state.clone();
                        tokio::spawn(async move {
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
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<WireMessage>();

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
    let mut lines = BufReader::new(reader).lines();

    loop {
        let next_line = tokio::select! {
            _ = state.wait_shutdown() => break,
            res = lines.next_line() => res,
        };

        let line = match next_line {
            Ok(Some(line)) => line,
            Ok(None) => break,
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
                if out_tx.send(err_resp).is_err() {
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
            if out_tx.send(frame).is_err() {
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
            if out_tx.send(frame).is_err() {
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

async fn forward_subscribed_events(
    state: Arc<DaemonState>,
    mut rx: broadcast::Receiver<DaemonEvent>,
    filter_session: Option<SessionId>,
    out_tx: mpsc::UnboundedSender<WireMessage>,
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

        if event_matches_filter(&ev, filter_session) && out_tx.send(WireMessage::Event(ev)).is_err()
        {
            break;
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
        | DaemonEvent::TelemetryUpdated { session_id, .. } => *session_id == target,
        DaemonEvent::ChatMessageAdded { message } => message.session_id == target,
        DaemonEvent::SwarmUpdated { swarm } => {
            swarm.workers.iter().any(|w| w.session_id == Some(target))
        }
        DaemonEvent::ArtifactAdded { artifact } => artifact.session_id == Some(target),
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
}
