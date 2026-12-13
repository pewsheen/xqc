use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use tokio::io::{AsyncBufReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::process::{Child, Command};
use xqcode_proto::{DaemonRequest, DaemonResponse, RpcEnvelope, RpcResponseEnvelope, WireMessage};

/// Resolves the default `xqcd` Unix socket path (`$XQCODE_SOCKET` or `~/.xqcode/xqcd.sock`).
pub fn default_socket_path() -> PathBuf {
    if let Ok(path) = std::env::var("XQCODE_SOCKET")
        && !path.trim().is_empty()
    {
        return PathBuf::from(path);
    }

    dirs::home_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join(".xqcode")
        .join("xqcd.sock")
}

/// Validate an SSH destination (`user@host`, `host`, IPv4, or IPv6) to prevent
/// OpenSSH option injection (e.g. `-oProxyCommand=...` or `user@-evil`).
pub fn validate_ssh_target(target: &str) -> Result<(), String> {
    if target.is_empty() {
        return Err("SSH target cannot be empty".to_string());
    }
    if target.starts_with('-') {
        return Err("SSH target cannot start with '-'".to_string());
    }
    for ch in target.chars() {
        if ch.is_whitespace() || ch.is_control() {
            return Err("SSH target cannot contain whitespace or control characters".to_string());
        }
        if !(ch.is_ascii_alphanumeric()
            || matches!(ch, '.' | '_' | '@' | ':' | '[' | ']' | '-'))
        {
            return Err(format!("SSH target contains disallowed character `{ch}`"));
        }
    }
    if let Some((user, host)) = target.split_once('@') {
        if user.is_empty() {
            return Err("SSH target username before '@' cannot be empty".to_string());
        }
        if host.is_empty() {
            return Err("SSH target host after '@' cannot be empty".to_string());
        }
        if host.contains('@') {
            return Err("SSH target cannot contain multiple '@' characters".to_string());
        }
        if host.starts_with('-') {
            return Err("SSH target host after '@' cannot start with '-'".to_string());
        }
    }
    Ok(())
}

/// Build validated `ssh` arguments (`["-T", "--", target, "xqcd", "serve-stdio"]`).
fn build_ssh_args(target: &str) -> Result<Vec<String>> {
    validate_ssh_target(target).map_err(|msg| anyhow::anyhow!(msg))?;
    Ok(vec![
        "-T".to_string(),
        "--".to_string(),
        target.to_string(),
        "xqcd".to_string(),
        "serve-stdio".to_string(),
    ])
}

/// Asynchronous NDJSON RPC client for `xqcd` over a local Unix socket or SSH stdio tunnel.
pub struct XqClient {
    reader: BufReader<Box<dyn tokio::io::AsyncRead + Unpin + Send>>,
    writer: Box<dyn AsyncWrite + Unpin + Send>,
    next_id: u64,
    _child: Option<Child>,
}

impl XqClient {
    /// Connects to a local `xqcd` daemon over a Unix domain socket.
    pub async fn connect_unix(path: &Path) -> Result<Self> {
        let stream = UnixStream::connect(path)
            .await
            .with_context(|| format!("failed to connect to xqcd socket at {}", path.display()))?;
        let (read_half, write_half) = stream.into_split();
        Ok(Self {
            reader: BufReader::new(Box::new(read_half)),
            writer: Box::new(write_half),
            next_id: 1,
            _child: None,
        })
    }

    /// Connects to a remote `xqcd` daemon by spawning `ssh -T -- <target> xqcd serve-stdio`.
    pub async fn connect_ssh(target: &str) -> Result<Self> {
        let args = build_ssh_args(target)?;

        let mut child = Command::new("ssh")
            .args(&args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .kill_on_drop(true)
            .spawn()
            .with_context(|| format!("failed to spawn ssh tunnel to {target}"))?;

        let stdout = child
            .stdout
            .take()
            .context("ssh child stdout handle was unavailable")?;
        let stdin = child
            .stdin
            .take()
            .context("ssh child stdin handle was unavailable")?;

        Ok(Self {
            reader: BufReader::new(Box::new(stdout)),
            writer: Box::new(stdin),
            next_id: 1,
            _child: Some(child),
        })
    }

    /// Sends a single `DaemonRequest` and waits for the matching `RpcResponseEnvelope`,
    /// skipping any interleaved `WireMessage::Event` frames.
    pub async fn call(&mut self, req: DaemonRequest) -> Result<serde_json::Value> {
        let id = self.next_id;
        self.next_id += 1;

        let envelope = RpcEnvelope { id, request: req };
        let mut payload =
            serde_json::to_string(&envelope).context("failed to serialize RPC request")?;
        payload.push('\n');

        self.writer
            .write_all(payload.as_bytes())
            .await
            .context("failed to write RPC request to daemon")?;
        self.writer
            .flush()
            .await
            .context("failed to flush RPC request to daemon")?;

        let mut line = String::new();
        loop {
            line.clear();
            let bytes = self
                .reader
                .read_line(&mut line)
                .await
                .context("failed to read RPC response from daemon")?;
            if bytes == 0 {
                bail!("daemon closed connection before responding to request {id}");
            }

            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }

            let response = match serde_json::from_str::<WireMessage>(trimmed) {
                Ok(WireMessage::Event(_)) => continue,
                Ok(WireMessage::Response(resp)) => resp,
                Err(wire_err) => {
                    if let Ok(resp) = serde_json::from_str::<RpcResponseEnvelope>(trimmed) {
                        resp
                    } else {
                        return Err(wire_err).with_context(|| {
                            format!("failed to parse daemon wire message: {trimmed}")
                        });
                    }
                }
            };

            if response.id != id {
                continue;
            }

            return match response.result {
                DaemonResponse::Ok { data } => Ok(data),
                DaemonResponse::Error { code, message } => {
                    bail!("daemon error ({code}): {message}");
                }
            };
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::UnixListener;
    use uuid::Uuid;
    use xqcode_proto::DaemonEvent;

    #[tokio::test]
    async fn unix_client_skips_events_and_returns_matching_response() {
        let short = &Uuid::now_v7().to_string()[..8];
        let sock_path = PathBuf::from(format!("/tmp/xq_cli_{short}.sock"));
        let _ = std::fs::remove_file(&sock_path);

        let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read request");
            let env: RpcEnvelope = serde_json::from_str(line.trim()).expect("parse envelope");
            assert_eq!(env.request, DaemonRequest::Ping);

            let event = WireMessage::Event(DaemonEvent::SessionClosed {
                session_id: Uuid::now_v7(),
                exit_code: Some(0),
            });
            let mut event_line = serde_json::to_string(&event).unwrap();
            event_line.push('\n');
            write_half.write_all(event_line.as_bytes()).await.unwrap();

            let stale_resp = WireMessage::Response(RpcResponseEnvelope {
                id: 999,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({"stale": true}),
                },
            });
            let mut stale_line = serde_json::to_string(&stale_resp).unwrap();
            stale_line.push('\n');
            write_half.write_all(stale_line.as_bytes()).await.unwrap();

            let ok_resp = WireMessage::Response(RpcResponseEnvelope {
                id: env.id,
                result: DaemonResponse::Ok {
                    data: serde_json::json!({"pong": true}),
                },
            });
            let mut ok_line = serde_json::to_string(&ok_resp).unwrap();
            ok_line.push('\n');
            write_half.write_all(ok_line.as_bytes()).await.unwrap();
            write_half.flush().await.unwrap();
        });

        let mut client = XqClient::connect_unix(&sock_path)
            .await
            .expect("connect unix");
        let data = client.call(DaemonRequest::Ping).await.expect("ping ok");
        assert!(data.get("pong").is_some());

        server_task.await.unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[tokio::test]
    async fn unix_client_surfaces_daemon_error() {
        let short = &Uuid::now_v7().to_string()[..8];
        let sock_path = PathBuf::from(format!("/tmp/xq_cli_err_{short}.sock"));
        let _ = std::fs::remove_file(&sock_path);

        let listener = UnixListener::bind(&sock_path).expect("bind test unix socket");
        let server_task = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("accept client");
            let (read_half, mut write_half) = stream.into_split();
            let mut reader = BufReader::new(read_half);
            let mut line = String::new();
            reader.read_line(&mut line).await.expect("read request");
            let env: RpcEnvelope = serde_json::from_str(line.trim()).expect("parse envelope");

            let err_resp = WireMessage::Response(RpcResponseEnvelope {
                id: env.id,
                result: DaemonResponse::Error {
                    code: 404,
                    message: "session not found".to_string(),
                },
            });
            let mut err_line = serde_json::to_string(&err_resp).unwrap();
            err_line.push('\n');
            write_half.write_all(err_line.as_bytes()).await.unwrap();
            write_half.flush().await.unwrap();
        });

        let mut client = XqClient::connect_unix(&sock_path)
            .await
            .expect("connect unix");
        let err = client
            .call(DaemonRequest::Ping)
            .await
            .expect_err("expected daemon error");
        let msg = err.to_string();
        assert!(msg.contains("404"));
        assert!(msg.contains("session not found"));

        server_task.await.unwrap();
        let _ = std::fs::remove_file(&sock_path);
    }

    #[test]
    fn ssh_args_use_double_dash_separator_and_reject_option_injection() {
        assert_eq!(
            build_ssh_args("dev@gpu-box").unwrap(),
            vec!["-T", "--", "dev@gpu-box", "xqcd", "serve-stdio"]
        );
        assert!(validate_ssh_target("-oProxyCommand=id").is_err());
        assert!(validate_ssh_target("user@-evil").is_err());
        assert!(validate_ssh_target("host with space").is_err());
        assert!(validate_ssh_target("host;id").is_err());
        assert!(build_ssh_args("-oProxyCommand=id").is_err());
        assert!(build_ssh_args("user@-evil").is_err());
    }

    #[tokio::test]
    async fn connect_ssh_rejects_option_injection_before_spawning() {
        for bad in ["", "-oProxyCommand=id", "user@-evil", "host\nid"] {
            let err = XqClient::connect_ssh(bad)
                .await
                .err()
                .expect("expected connect_ssh to reject invalid target");
            assert!(
                !err.to_string().contains("failed to spawn ssh"),
                "target `{bad}` should fail validation before spawning ssh: {err}"
            );
        }
    }
}
