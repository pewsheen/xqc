use anyhow::{Context, Result, bail};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWriteExt};
use tokio::process::Command;
use xqcode_proto::{FailurePolicy, OverlayContext, OverlayVerdict};

/// Maximum bytes read from a command/sidecar hook's stdout or stderr (1 MiB).
pub const MAX_HOOK_OUTPUT_BYTES: usize = 1024 * 1024;

/// Translate a hook failure into an `OverlayVerdict` according to `FailurePolicy`.
pub fn apply_failure_policy(
    policy: FailurePolicy,
    reason: impl std::fmt::Display,
) -> OverlayVerdict {
    match policy {
        FailurePolicy::FailOpen => OverlayVerdict::Continue,
        FailurePolicy::FailClosed => OverlayVerdict::Deny {
            reason: reason.to_string(),
        },
    }
}

/// Parse either a native xQcode `OverlayVerdict` JSON payload or an Antigravity
/// protojson hook output (`allow`, `deny`, `ask`, `force_ask`, `continue`, `stop`)
/// into a typed `OverlayVerdict`.
pub fn parse_hook_verdict(raw: &str) -> Result<OverlayVerdict> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("hook produced empty stdout");
    }

    let value: serde_json::Value =
        serde_json::from_str(trimmed).context("hook output is not valid JSON")?;
    parse_hook_verdict_value(value)
}

fn parse_hook_verdict_value(value: serde_json::Value) -> Result<OverlayVerdict> {
    let obj = value
        .as_object()
        .ok_or_else(|| anyhow::anyhow!("hook output must be a JSON object"))?;

    if obj.contains_key("verdict") {
        let verdict: OverlayVerdict =
            serde_json::from_value(value).context("invalid xQcode OverlayVerdict JSON")?;
        return Ok(verdict);
    }

    let decision = obj
        .get("decision")
        .and_then(|v| v.as_str())
        .ok_or_else(|| anyhow::anyhow!("hook JSON missing `verdict` or string `decision` field"))?;

    let reason = obj
        .get("reason")
        .or_else(|| obj.get("message"))
        .or_else(|| obj.get("prompt"))
        .and_then(|v| v.as_str())
        .map(ToString::to_string);

    let overwrite = obj.get("overwrite").filter(|v| !v.is_null()).cloned();
    let inject = obj
        .get("inject")
        .filter(|v| !v.is_null())
        .cloned()
        .or_else(|| overwrite.clone());

    match decision.trim().to_ascii_lowercase().as_str() {
        "allow" => match overwrite {
            Some(payload) => Ok(OverlayVerdict::Modify { payload }),
            None => Ok(OverlayVerdict::Continue),
        },
        "deny" | "block" => Ok(OverlayVerdict::Deny {
            reason: reason
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "denied by hook".to_string()),
        }),
        "ask" | "force_ask" => Ok(OverlayVerdict::AskUser {
            prompt: reason
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "approval requested by hook".to_string()),
        }),
        "continue" => Ok(OverlayVerdict::ForceContinue {
            reason: reason.unwrap_or_default(),
            inject,
        }),
        "stop" => Ok(OverlayVerdict::Continue),
        other => bail!("unknown Antigravity hook decision `{other}`"),
    }
}

/// Serialize an `OverlayContext` for hook stdin.
///
/// Preserves all canonical `OverlayContext` fields (`hook_point`, `session_id`,
/// `workspace_path`, `payload`), while also projecting non-colliding top-level
/// fields from `ctx.payload` (and `conversationId` / `workspacePath`) so native
/// Antigravity `hooks.json` scripts like `quota_retry.py` work seamlessly.
fn serialize_stdin_context(ctx: &OverlayContext) -> Result<Vec<u8>> {
    let mut root = match serde_json::to_value(ctx)? {
        serde_json::Value::Object(map) => map,
        other => return Ok(serde_json::to_vec(&other)?),
    };

    if let Some(payload_map) = ctx.payload.as_object() {
        for (k, v) in payload_map {
            root.entry(k.clone()).or_insert_with(|| v.clone());
        }
    }

    if let Some(session_id) = ctx.session_id {
        root.entry("conversationId".to_string())
            .or_insert_with(|| serde_json::Value::String(session_id.to_string()));
    }
    if let Some(workspace_path) = &ctx.workspace_path {
        root.entry("workspacePath".to_string())
            .or_insert_with(|| serde_json::Value::String(workspace_path.clone()));
    }

    Ok(serde_json::to_vec(&serde_json::Value::Object(root))?)
}

fn spawn_shell_command(command: &str, cwd: &Path) -> std::io::Result<tokio::process::Child> {
    #[cfg(windows)]
    let mut cmd = {
        let mut c = Command::new("cmd");
        c.arg("/C").arg(command);
        c
    };
    #[cfg(not(windows))]
    let mut cmd = {
        let mut c = Command::new("sh");
        c.arg("-c").arg(command);
        c
    };

    cmd.current_dir(cwd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
}

async fn read_bounded_stream<R: AsyncRead + Unpin>(
    stream: Option<R>,
    stream_name: &str,
    command: &str,
) -> std::result::Result<Vec<u8>, String> {
    let Some(reader) = stream else {
        return Ok(Vec::new());
    };
    let mut buf = Vec::new();
    let limit = (MAX_HOOK_OUTPUT_BYTES as u64) + 1;
    reader
        .take(limit)
        .read_to_end(&mut buf)
        .await
        .map_err(|err| format!("failed reading {stream_name} from `{command}`: {err}"))?;
    if buf.len() > MAX_HOOK_OUTPUT_BYTES {
        return Err(format!(
            "command hook `{command}` {stream_name} exceeded maximum allowed size ({MAX_HOOK_OUTPUT_BYTES} bytes)"
        ));
    }
    Ok(buf)
}

async fn run_child_with_stdin(
    command: &str,
    cwd: &Path,
    stdin_bytes: Vec<u8>,
    timeout_secs: u64,
) -> std::result::Result<std::process::Output, String> {
    let mut child = spawn_shell_command(command, cwd)
        .map_err(|err| format!("failed to spawn command hook `{command}`: {err}"))?;

    let stdin = child.stdin.take();
    let stdout = child.stdout.take();
    let stderr = child.stderr.take();

    let io_future = async move {
        let write_stdin = async move {
            if let Some(mut stdin) = stdin {
                if let Err(err) = stdin.write_all(&stdin_bytes).await
                    && err.kind() != std::io::ErrorKind::BrokenPipe
                {
                    return Err(format!("failed writing stdin to `{command}`: {err}"));
                }
                let _ = stdin.shutdown().await;
                drop(stdin);
            }
            Ok::<(), String>(())
        };

        let read_stdout = read_bounded_stream(stdout, "stdout", command);
        let read_stderr = read_bounded_stream(stderr, "stderr", command);

        let io_res = tokio::try_join!(write_stdin, read_stdout, read_stderr);
        let (_, stdout_bytes, stderr_bytes) = match io_res {
            Ok(vals) => vals,
            Err(msg) => {
                let _ = child.kill().await;
                let _ = child.wait().await;
                return Err(msg);
            }
        };

        let status = child
            .wait()
            .await
            .map_err(|err| format!("failed waiting on command hook `{command}`: {err}"))?;

        Ok(std::process::Output {
            status,
            stdout: stdout_bytes,
            stderr: stderr_bytes,
        })
    };

    match tokio::time::timeout(Duration::from_secs(timeout_secs), io_future).await {
        Ok(res) => res,
        Err(_) => Err(format!(
            "command hook `{command}` timed out after {timeout_secs}s"
        )),
    }
}

/// Execute an out-of-process shell/script command overlay (`sh -c` on Unix, `cmd /C` on Windows),
/// piping JSON context on stdin, reading stdout within `timeout_secs`, parsing native xQcode
/// or Antigravity protojson verdicts, and enforcing `FailurePolicy`.
pub async fn run_command_overlay(
    command: &str,
    cwd: &Path,
    ctx: &OverlayContext,
    timeout_secs: u64,
    policy: FailurePolicy,
) -> Result<OverlayVerdict> {
    if command.trim().is_empty() {
        let msg = "command hook has empty command string";
        tracing::warn!("{msg}");
        return Ok(apply_failure_policy(policy, msg));
    }

    let stdin_bytes = serialize_stdin_context(ctx)?;
    let output = match run_child_with_stdin(command, cwd, stdin_bytes, timeout_secs).await {
        Ok(out) => out,
        Err(msg) => {
            tracing::warn!(?policy, "{msg}");
            return Ok(apply_failure_policy(policy, msg));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stderr_trimmed = stderr.trim();
        let code_str = output
            .status
            .code()
            .map(|c| c.to_string())
            .unwrap_or_else(|| "signal".to_string());
        let msg = if stderr_trimmed.is_empty() {
            format!("command hook `{command}` exited with status {code_str}")
        } else {
            format!("command hook `{command}` exited with status {code_str}: {stderr_trimmed}")
        };
        tracing::warn!("{msg}");
        return Ok(apply_failure_policy(policy, msg));
    }

    let stdout_str = match std::str::from_utf8(&output.stdout) {
        Ok(s) => s,
        Err(err) => {
            let msg = format!("command hook `{command}` emitted non-UTF-8 stdout: {err}");
            tracing::warn!("{msg}");
            return Ok(apply_failure_policy(policy, msg));
        }
    };

    match parse_hook_verdict(stdout_str) {
        Ok(verdict) => Ok(verdict),
        Err(err) => {
            let msg = format!("command hook `{command}` invalid verdict output: {err}");
            tracing::warn!("{msg}");
            Ok(apply_failure_policy(policy, msg))
        }
    }
}

/// Execute an out-of-process JSON-RPC 2.0 sidecar overlay over stdio (`overlay/execute`).
pub async fn run_jsonrpc_overlay(
    command: &str,
    cwd: &Path,
    ctx: &OverlayContext,
    timeout_secs: u64,
    policy: FailurePolicy,
) -> Result<OverlayVerdict> {
    if command.trim().is_empty() {
        let msg = "JSON-RPC sidecar has empty command string";
        tracing::warn!("{msg}");
        return Ok(apply_failure_policy(policy, msg));
    }

    let req = serde_json::json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "overlay/execute",
        "params": ctx,
    });
    let mut stdin_bytes = serde_json::to_vec(&req)?;
    stdin_bytes.push(b'\n');

    let output = match run_child_with_stdin(command, cwd, stdin_bytes, timeout_secs).await {
        Ok(out) => out,
        Err(msg) => {
            tracing::warn!("{msg}");
            return Ok(apply_failure_policy(policy, msg));
        }
    };

    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let msg = format!(
            "JSON-RPC sidecar `{command}` exited with status {:?}: {}",
            output.status.code(),
            stderr.trim()
        );
        tracing::warn!("{msg}");
        return Ok(apply_failure_policy(policy, msg));
    }

    let stdout_str = match std::str::from_utf8(&output.stdout) {
        Ok(s) => s.trim(),
        Err(err) => {
            let msg = format!("JSON-RPC sidecar `{command}` emitted non-UTF-8 stdout: {err}");
            tracing::warn!("{msg}");
            return Ok(apply_failure_policy(policy, msg));
        }
    };

    let parsed: serde_json::Value = match serde_json::from_str(stdout_str) {
        Ok(v) => v,
        Err(err) => {
            let msg = format!("JSON-RPC sidecar `{command}` invalid JSON response: {err}");
            tracing::warn!("{msg}");
            return Ok(apply_failure_policy(policy, msg));
        }
    };

    if let Some(err_obj) = parsed.get("error").filter(|v| !v.is_null()) {
        let msg = format!("JSON-RPC sidecar `{command}` returned error: {err_obj}");
        tracing::warn!("{msg}");
        return Ok(apply_failure_policy(policy, msg));
    }

    let result_val = parsed.get("result").cloned().unwrap_or(parsed);
    match parse_hook_verdict_value(result_val) {
        Ok(verdict) => Ok(verdict),
        Err(err) => {
            let msg = format!("JSON-RPC sidecar `{command}` invalid verdict result: {err}");
            tracing::warn!("{msg}");
            Ok(apply_failure_policy(policy, msg))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;
    use xqcode_proto::OverlayHookPoint;

    fn sample_ctx() -> OverlayContext {
        OverlayContext {
            hook_point: OverlayHookPoint::ToolBeforeExecute,
            session_id: None,
            workspace_path: None,
            payload: serde_json::json!({"tool": "bash"}),
        }
    }

    #[tokio::test]
    async fn command_overlay_caps_oversized_stdout_and_stderr() {
        let dir = TempDir::new().unwrap();
        let ctx = sample_ctx();

        // Emit 2 MiB to stdout (> 1 MiB cap).
        let spam_stdout = r#"python3 -c 'import sys; sys.stdout.write("A" * (2 * 1024 * 1024))'"#;
        let denied =
            run_command_overlay(spam_stdout, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap();
        match denied {
            OverlayVerdict::Deny { reason } => {
                assert!(
                    reason.contains("exceeded maximum allowed size"),
                    "unexpected deny reason: {reason}"
                );
            }
            other => panic!("expected FailClosed Deny on oversized stdout, got {other:?}"),
        }

        let allowed_fail_open =
            run_command_overlay(spam_stdout, dir.path(), &ctx, 5, FailurePolicy::FailOpen)
                .await
                .unwrap();
        assert_eq!(allowed_fail_open, OverlayVerdict::Continue);

        // Emit 2 MiB to stderr (> 1 MiB cap).
        let spam_stderr = r#"python3 -c 'import sys; sys.stderr.write("E" * (2 * 1024 * 1024))'"#;
        let denied_stderr =
            run_command_overlay(spam_stderr, dir.path(), &ctx, 5, FailurePolicy::FailClosed)
                .await
                .unwrap();
        match denied_stderr {
            OverlayVerdict::Deny { reason } => {
                assert!(
                    reason.contains("exceeded maximum allowed size"),
                    "unexpected deny reason: {reason}"
                );
            }
            other => panic!("expected FailClosed Deny on oversized stderr, got {other:?}"),
        }
    }
}
