use crate::client::{XqClient, default_socket_path};
use anyhow::{Context, Result, anyhow, bail};
use base64::Engine;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use std::future::Future;
use std::path::PathBuf;
use std::pin::Pin;
use std::time::Duration;
use tokio::io::{
    AsyncBufRead, AsyncBufReadExt, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader,
};
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, AttachmentInput, ChatMessage, ChatRole, DaemonRequest, KnowledgeMode,
    OneForAllConfig, ProviderUsageLimitsConfig, QuotaPolicy, SessionInfo, SessionMode,
    SwarmPattern,
};

pub const MCP_PROTOCOL_VERSION: &str = "2024-11-05";
pub const MCP_SERVER_NAME: &str = "xqc-mcp";
pub const DEFAULT_WAIT_TIMEOUT_SECS: u64 = 120;
pub const DEFAULT_WAIT_POLL_INTERVAL: Duration = Duration::from_millis(300);
const MAX_CONTENT_LENGTH_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone)]
pub enum DaemonTarget {
    Unix(PathBuf),
    Ssh(String),
}

impl DaemonTarget {
    pub fn from_options(socket: Option<PathBuf>, ssh: Option<String>) -> Result<Self> {
        if socket.is_some() && ssh.is_some() {
            bail!("cannot specify both --ssh and --socket");
        }
        if let Some(target) = ssh {
            Ok(Self::Ssh(target))
        } else {
            Ok(Self::Unix(socket.unwrap_or_else(default_socket_path)))
        }
    }
}

/// Abstract daemon RPC backend so the MCP server can run against live `xqcd`
/// or a deterministic in-memory test double.
pub trait DaemonBackend: Send {
    fn call<'a>(
        &'a mut self,
        req: DaemonRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>>;
}

/// Live `xqcd` backend with lazy connection and broken-pipe reconnection.
pub struct LiveDaemon {
    target: DaemonTarget,
    client: Option<XqClient>,
}

impl LiveDaemon {
    pub fn new(target: DaemonTarget) -> Self {
        Self {
            target,
            client: None,
        }
    }

    async fn connect(target: &DaemonTarget) -> Result<XqClient> {
        match target {
            DaemonTarget::Unix(path) => XqClient::connect_unix(path).await,
            DaemonTarget::Ssh(target) => XqClient::connect_ssh(target).await,
        }
    }

    async fn call_inner(&mut self, req: DaemonRequest) -> Result<Value> {
        if self.client.is_none() {
            self.client = Some(Self::connect(&self.target).await?);
        }

        let res = self
            .client
            .as_mut()
            .expect("client connected above")
            .call(req.clone())
            .await;

        match res {
            Ok(val) => Ok(val),
            Err(err) => {
                let msg = err.to_string();
                let is_write_broken = msg.contains("failed to write RPC request")
                    || msg.contains("failed to flush RPC request");
                if is_write_broken {
                    self.client = None;
                    let mut fresh = Self::connect(&self.target).await?;
                    let retry = fresh.call(req).await;
                    if retry.is_ok() {
                        self.client = Some(fresh);
                    }
                    retry
                } else {
                    if !msg.starts_with("daemon error (") {
                        self.client = None;
                    }
                    Err(err)
                }
            }
        }
    }
}

impl DaemonBackend for LiveDaemon {
    fn call<'a>(
        &'a mut self,
        req: DaemonRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.call_inner(req))
    }
}

impl DaemonBackend for XqClient {
    fn call<'a>(
        &'a mut self,
        req: DaemonRequest,
    ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
        Box::pin(self.call(req))
    }
}

#[derive(Debug, Deserialize)]
struct JsonRpcRequest {
    #[allow(dead_code)]
    jsonrpc: Option<String>,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

fn jsonrpc_ok(id: Value, result: Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn jsonrpc_error(id: Value, code: i32, message: impl Into<String>) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message.into(),
        }
    })
}

fn tool_ok(value: &Value) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [
            {
                "type": "text",
                "text": text,
            }
        ],
        "isError": false,
    })
}

fn tool_err(message: impl Into<String>) -> Value {
    json!({
        "content": [
            {
                "type": "text",
                "text": message.into(),
            }
        ],
        "isError": true,
    })
}

pub fn parse_agent_kind(raw: &str) -> std::result::Result<AgentKind, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Ok(AgentKind::Agy),
        "claude" | "anthropic" => Ok(AgentKind::Claude),
        "codex" | "openai" => Ok(AgentKind::Codex),
        "pi" => Ok(AgentKind::Pi),
        "opencode" | "open_code" | "open-code" => Ok(AgentKind::OpenCode),
        "shell" => Ok(AgentKind::Shell),
        "mock" => Ok(AgentKind::Mock),
        _ => Err(format!(
            "invalid agent '{raw}'; expected one of: agy (antigravity), claude (anthropic), codex (openai), pi, opencode, shell, mock"
        )),
    }
}

pub fn parse_session_mode(raw: &str) -> std::result::Result<SessionMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "gui" => Ok(SessionMode::Gui),
        "term" | "terminal" => Ok(SessionMode::Terminal),
        _ => Err(format!(
            "invalid session mode '{raw}'; expected one of: gui, terminal"
        )),
    }
}

pub fn parse_knowledge_mode(raw: &str) -> std::result::Result<KnowledgeMode, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "one_for_all" | "one-for-all" | "oneforall" => Ok(KnowledgeMode::OneForAll),
        "own" => Ok(KnowledgeMode::Own),
        _ => Err(format!(
            "invalid knowledge mode '{raw}'; expected one of: one_for_all, own"
        )),
    }
}

fn parse_swarm_pattern(raw: &str) -> std::result::Result<SwarmPattern, String> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "fanout" | "parallel" | "parallel_fan_out" => Ok(SwarmPattern::ParallelFanOut),
        "tournament" | "best_of_n" | "best-of-n" | "megacook" => {
            Ok(SwarmPattern::TournamentBestOfN { versions: 3 })
        }
        "rat" | "fuzz" | "adversarial_rat_fuzz" => {
            Ok(SwarmPattern::AdversarialRatFuzz { seeds: 5 })
        }
        "redteam" | "red_team" | "red-team" | "cross_model_red_team" => {
            Ok(SwarmPattern::CrossModelRedTeam)
        }
        _ => Err(format!(
            "invalid swarm pattern '{raw}'; expected one of: fanout, tournament, rat, redteam"
        )),
    }
}

fn required_non_empty_str(args: &Map<String, Value>, key: &str) -> Result<String> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required string parameter '{key}'"))?;
    if val.trim().is_empty() {
        bail!("parameter '{key}' must be a non-empty string");
    }
    Ok(val.to_string())
}

fn required_str(args: &Map<String, Value>, key: &str) -> Result<String> {
    let val = args
        .get(key)
        .and_then(Value::as_str)
        .ok_or_else(|| anyhow!("missing required string parameter '{key}'"))?;
    Ok(val.to_string())
}

fn optional_str(args: &Map<String, Value>, key: &str) -> Result<Option<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => Ok(Some(s.clone())),
        Some(_) => bail!("parameter '{key}' must be a string"),
    }
}

fn optional_bool(args: &Map<String, Value>, key: &str) -> Result<Option<bool>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Bool(b)) => Ok(Some(*b)),
        Some(_) => bail!("parameter '{key}' must be a boolean"),
    }
}

fn required_bool(args: &Map<String, Value>, key: &str) -> Result<bool> {
    match args.get(key) {
        Some(Value::Bool(b)) => Ok(*b),
        None | Some(Value::Null) => bail!("missing required boolean parameter '{key}'"),
        Some(_) => bail!("parameter '{key}' must be a boolean"),
    }
}

fn optional_non_neg_usize(args: &Map<String, Value>, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let u = n
                .as_u64()
                .ok_or_else(|| anyhow!("parameter '{key}' must be a non-negative integer"))?;
            let val = usize::try_from(u)
                .map_err(|_| anyhow!("parameter '{key}' is out of range for usize"))?;
            Ok(Some(val))
        }
        Some(_) => bail!("parameter '{key}' must be a non-negative integer"),
    }
}

fn optional_timeout_duration(args: &Map<String, Value>, key: &str) -> Result<Duration> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Duration::from_secs(DEFAULT_WAIT_TIMEOUT_SECS)),
        Some(Value::Number(n)) => {
            let secs = n
                .as_f64()
                .ok_or_else(|| anyhow!("parameter '{key}' must be a positive number"))?;
            if !secs.is_finite() || secs <= 0.0 {
                bail!("parameter '{key}' must be greater than 0");
            }
            Ok(Duration::from_secs_f64(secs))
        }
        Some(_) => bail!("parameter '{key}' must be a positive number"),
    }
}

fn resolve_optional_workspace(args: &Map<String, Value>) -> Result<String> {
    if let Some(ws) = optional_str(args, "workspace")? {
        if ws.trim().is_empty() {
            bail!("parameter 'workspace' must be a non-empty string");
        }
        return Ok(ws);
    }
    if let Some(ws) = optional_str(args, "workspace_path")? {
        if ws.trim().is_empty() {
            bail!("parameter 'workspace_path' must be a non-empty string");
        }
        return Ok(ws);
    }
    let cwd = std::env::current_dir().context("failed to determine current directory")?;
    Ok(cwd.to_string_lossy().into_owned())
}

fn optional_usize(args: &Map<String, Value>, key: &str) -> Result<Option<usize>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => {
            let u = n
                .as_u64()
                .ok_or_else(|| anyhow!("parameter '{key}' must be a non-negative integer"))?;
            let val = usize::try_from(u)
                .map_err(|_| anyhow!("parameter '{key}' is out of range for usize"))?;
            if val == 0 {
                bail!("parameter '{key}' must be at least 1");
            }
            Ok(Some(val))
        }
        Some(_) => bail!("parameter '{key}' must be a positive integer"),
    }
}

fn optional_positive_u64(args: &Map<String, Value>, key: &str) -> Result<Option<u64>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Number(n)) => match n.as_u64() {
            Some(0) => bail!("parameter '{key}' must be at least 1"),
            Some(v) => Ok(Some(v)),
            None => bail!("parameter '{key}' must be a positive integer"),
        },
        Some(_) => bail!("parameter '{key}' must be a positive integer"),
    }
}

fn required_uuid(args: &Map<String, Value>, key: &str) -> Result<Uuid> {
    let raw = required_non_empty_str(args, key)?;
    Uuid::parse_str(raw.trim()).map_err(|e| anyhow!("invalid UUID for parameter '{key}': {e}"))
}

fn optional_uuid(args: &Map<String, Value>, key: &str) -> Result<Option<Uuid>> {
    match optional_str(args, key)? {
        None => Ok(None),
        Some(raw) if raw.trim().is_empty() => Ok(None),
        Some(raw) => {
            Ok(Some(Uuid::parse_str(raw.trim()).map_err(|e| {
                anyhow!("invalid UUID for parameter '{key}': {e}")
            })?))
        }
    }
}

fn optional_string_vec(args: &Map<String, Value>, key: &str) -> Result<Vec<String>> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(Vec::new()),
        Some(Value::Array(items)) => {
            let mut out = Vec::with_capacity(items.len());
            for item in items {
                let s = item
                    .as_str()
                    .ok_or_else(|| anyhow!("parameter '{key}' must be an array of strings"))?;
                out.push(s.to_string());
            }
            Ok(out)
        }
        Some(_) => bail!("parameter '{key}' must be an array of strings"),
    }
}

pub fn attachment_inputs_from_paths(paths: &[PathBuf]) -> Result<Vec<AttachmentInput>> {
    let mut out = Vec::with_capacity(paths.len());
    for path in paths {
        let abs = if let Ok(canonical) = std::fs::canonicalize(path) {
            canonical
        } else if path.is_absolute() {
            path.clone()
        } else {
            std::env::current_dir()
                .context("failed to determine current directory")?
                .join(path)
        };
        out.push(AttachmentInput::LocalPath {
            path: abs.to_string_lossy().into_owned(),
            name: None,
            mime_type: None,
        });
    }
    Ok(out)
}

fn resolve_attachment_strings(raw_paths: &[String]) -> Result<Vec<AttachmentInput>> {
    let mut paths = Vec::with_capacity(raw_paths.len());
    for raw in raw_paths {
        if raw.trim().is_empty() {
            bail!("parameter 'attachments' entries must be non-empty path strings");
        }
        paths.push(PathBuf::from(raw));
    }
    attachment_inputs_from_paths(&paths)
}

fn required_agent_vec(args: &Map<String, Value>, key: &str) -> Result<Vec<AgentKind>> {
    let items = args
        .get(key)
        .and_then(Value::as_array)
        .ok_or_else(|| anyhow!("missing required array parameter '{key}'"))?;
    if items.is_empty() {
        bail!("parameter '{key}' must contain at least one agent");
    }
    let mut out = Vec::with_capacity(items.len());
    for item in items {
        let s = item
            .as_str()
            .ok_or_else(|| anyhow!("parameter '{key}' must contain agent name strings"))?;
        out.push(parse_agent_kind(s).map_err(|e| anyhow!(e))?);
    }
    Ok(out)
}

fn extract_one_for_all_config(data: &Value) -> Result<OneForAllConfig> {
    if let Ok(cfg) = serde_json::from_value::<OneForAllConfig>(data.clone()) {
        return Ok(cfg);
    }
    if let Some(inner) = data.get("config") {
        return serde_json::from_value::<OneForAllConfig>(inner.clone())
            .context("failed to decode OneForAllConfig from daemon response");
    }
    bail!("unexpected OneForAllConfig response shape: {data}");
}

fn extract_session_id_from_value(data: &Value) -> Result<Uuid> {
    if let Ok(session) = serde_json::from_value::<SessionInfo>(data.clone()) {
        return Ok(session.id);
    }
    if let Some(inner) = data.get("session")
        && let Ok(session) = serde_json::from_value::<SessionInfo>(inner.clone())
    {
        return Ok(session.id);
    }
    if let Some(id_str) = data
        .get("id")
        .or_else(|| data.get("session_id"))
        .or_else(|| data.get("session").and_then(|s| s.get("id")))
        .and_then(Value::as_str)
    {
        return Uuid::parse_str(id_str).context("failed to parse session id from daemon response");
    }
    bail!("could not extract session id from daemon response: {data}");
}

pub fn extract_session_info(data: &Value) -> Result<SessionInfo> {
    if let Ok(session) = serde_json::from_value::<SessionInfo>(data.clone()) {
        return Ok(session);
    }
    if let Some(inner) = data.get("session") {
        return serde_json::from_value::<SessionInfo>(inner.clone())
            .context("failed to decode SessionInfo from daemon response");
    }
    bail!("unexpected SessionInfo response shape: {data}");
}

pub fn extract_chat_messages(data: &Value) -> Result<Vec<ChatMessage>> {
    if data.is_array() {
        return serde_json::from_value(data.clone()).context("failed to decode chat messages list");
    }
    if let Some(inner) = data.get("messages") {
        return serde_json::from_value(inner.clone()).context("failed to decode 'messages' list");
    }
    bail!("unexpected chat messages response shape: {data}");
}

#[derive(Debug, Clone)]
pub struct WaitReplyOutcome {
    pub session: SessionInfo,
    pub messages: Vec<ChatMessage>,
    pub reply: Option<ChatMessage>,
}

impl WaitReplyOutcome {
    pub fn reply_text(&self) -> Option<&str> {
        self.reply.as_ref().map(|m| m.content.as_str())
    }

    pub fn to_json_value(&self) -> Value {
        json!({
            "session_id": self.session.id,
            "state": self.session.state.badge(),
            "session": self.session,
            "reply": self.reply,
            "reply_text": self.reply_text(),
            "messages_count": self.messages.len(),
        })
    }
}

/// Captures the current message count for a session prior to dispatching a prompt.
pub async fn fetch_message_count<B: DaemonBackend>(
    backend: &mut B,
    session_id: Uuid,
) -> Result<usize> {
    let msgs_val = backend
        .call(DaemonRequest::GetMessages { session_id })
        .await?;
    let messages = extract_chat_messages(&msgs_val)?;
    Ok(messages.len())
}

/// Polls `GetSession` and `GetMessages` until the session finishes its current turn
/// (or until a new assistant reply arrives after `since_count` and the session is no longer `Working`).
pub async fn wait_for_session_reply<B: DaemonBackend>(
    backend: &mut B,
    session_id: Uuid,
    since_count: Option<usize>,
    timeout: Duration,
    poll_interval: Duration,
) -> Result<WaitReplyOutcome> {
    let deadline = tokio::time::Instant::now() + timeout;
    let mut saw_working = false;

    loop {
        let session_val = backend
            .call(DaemonRequest::GetSession { session_id })
            .await?;
        let session = extract_session_info(&session_val)?;

        let msgs_val = backend
            .call(DaemonRequest::GetMessages { session_id })
            .await?;
        let messages = extract_chat_messages(&msgs_val)?;

        let is_working = matches!(session.state, AgentState::Working { .. });
        if is_working {
            saw_working = true;
        }

        if !is_working {
            match since_count {
                Some(prev_count) => {
                    let new_slice = messages.get(prev_count..).unwrap_or(&[]);
                    let new_assistant = new_slice
                        .iter()
                        .rev()
                        .find(|m| m.role == ChatRole::Assistant)
                        .cloned();

                    if new_assistant.is_some() {
                        return Ok(WaitReplyOutcome {
                            session,
                            messages,
                            reply: new_assistant,
                        });
                    }

                    let is_terminal_attention = matches!(
                        session.state,
                        AgentState::Error { .. } | AgentState::Blocked { .. }
                    );
                    if is_terminal_attention && (saw_working || messages.len() > prev_count) {
                        return Ok(WaitReplyOutcome {
                            session,
                            messages,
                            reply: None,
                        });
                    }

                    if saw_working {
                        return Ok(WaitReplyOutcome {
                            session,
                            messages,
                            reply: None,
                        });
                    }
                }
                None => {
                    let latest_assistant = messages
                        .iter()
                        .rev()
                        .find(|m| m.role == ChatRole::Assistant)
                        .cloned();
                    return Ok(WaitReplyOutcome {
                        session,
                        messages,
                        reply: latest_assistant,
                    });
                }
            }
        }

        let now = tokio::time::Instant::now();
        if now >= deadline {
            bail!(
                "timed out after {:.0}s waiting for reply from session {session_id} (last state: {})",
                timeout.as_secs_f64(),
                session.state.badge()
            );
        }

        let remaining = deadline.saturating_duration_since(now);
        tokio::time::sleep(poll_interval.min(remaining)).await;
    }
}

/// Complete MCP tool catalog (41 tools) for xQcode app control & One-for-All orchestration.
pub fn tool_definitions() -> Vec<Value> {
    let agent_enum = json!(["agy", "claude", "codex", "pi", "opencode", "shell", "mock"]);
    let knowledge_enum = json!(["one_for_all", "own"]);

    vec![
        json!({
            "name": "xqcode_status",
            "description": "Get xqcd daemon status, installed coding agent providers, active session/swarm counts, and uptime.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_list_projects",
            "description": "List all registered workspace projects in xQcode.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_create_project",
            "description": "Register and open a workspace project directory in xQcode (optionally creating the directory on disk, running git init, and setting an initial goal).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Absolute filesystem path to the project workspace directory."
                    },
                    "name": {
                        "type": "string",
                        "description": "Optional display name for the project."
                    },
                    "create_dir": {
                        "type": "boolean",
                        "description": "If true, create the directory on disk if it does not yet exist."
                    },
                    "git_init": {
                        "type": "boolean",
                        "description": "If true, initialize a git repository if `.git` is missing."
                    },
                    "goal": {
                        "type": "string",
                        "description": "Optional initial mission or direction for this project."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_remove_project",
            "description": "Remove a registered project from xQcode.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Filesystem path of the project to remove."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_steer_project",
            "description": "Pivot or update a project's direction in one step: updates its goal, invalidates stale verification proofs, optionally rolls back active swarms, and broadcasts the new direction to active project workers.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Filesystem path of the project to steer."
                    },
                    "direction": {
                        "type": "string",
                        "description": "New project objective or direction pivot."
                    },
                    "abort_active_swarms": {
                        "type": "boolean",
                        "description": "If true, cancel and roll back any active swarms running in this project."
                    },
                    "redirect_workers": {
                        "type": "boolean",
                        "description": "If true (default), notify all active GUI threads in this project of the new direction."
                    }
                },
                "required": ["path", "direction"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_verify_project",
            "description": "Empirically verify a project by executing a real test/check command (or auto-detected project test runner) in its workspace, recording exit code, duration, and output proof on the project.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "path": {
                        "type": "string",
                        "description": "Filesystem path of the project workspace to verify."
                    },
                    "command": {
                        "type": "string",
                        "description": "Optional shell command to run (auto-detects cargo test / npm test / pytest / go test / make test if omitted)."
                    },
                    "timeout_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Maximum seconds to allow the verification command to run (default: 120)."
                    }
                },
                "required": ["path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_list_threads",
            "description": "List all active chat and terminal threads/sessions across all projects.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_create_thread",
            "description": "Create a new GUI agent chat thread or interactive terminal thread in a project workspace.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "description": "Workspace directory path for the thread."
                    },
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Agent backend to run in this thread."
                    },
                    "mode": {
                        "type": "string",
                        "enum": ["gui", "terminal"],
                        "description": "Session mode: 'gui' (chat thread, default) or 'terminal' (PTY)."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional human-readable label for the thread."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier override."
                    },
                    "parent_id": {
                        "type": "string",
                        "description": "Optional parent thread UUID for orchestrated hierarchies."
                    }
                },
                "required": ["workspace_path", "agent"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_kill_thread",
            "description": "Close and terminate an active agent or terminal thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread/session to kill."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_send_message",
            "description": "Send a user prompt message to an existing agent thread, optionally waiting synchronously for the agent's reply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the target agent thread."
                    },
                    "prompt": {
                        "type": "string",
                        "description": "Prompt text to send to the agent."
                    },
                    "attachments": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of local file or image paths to attach to the message."
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "If true, wait for the agent to finish its reply and include the reply in the result."
                    },
                    "timeout_secs": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Maximum seconds to wait for a reply when 'wait' is true (default: 120)."
                    }
                },
                "required": ["session_id", "prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_send_terminal_input",
            "description": "Send raw keystrokes or a command string to a terminal (PTY) thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the target terminal thread."
                    },
                    "input": {
                        "type": "string",
                        "description": "Raw UTF-8 text or keystrokes (include '\\n' to execute a command)."
                    }
                },
                "required": ["session_id", "input"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_broadcast_agents",
            "description": "Broadcast a prompt message to all active GUI agent threads (optionally scoped to a workspace).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Prompt text to broadcast."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace path to limit the broadcast."
                    },
                    "exclude_session_id": {
                        "type": "string",
                        "description": "Optional session UUID to exclude from the broadcast."
                    }
                },
                "required": ["prompt"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_get_messages",
            "description": "Read the full conversation message history of an agent thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_capture_terminal",
            "description": "Capture the live terminal screen output buffer from a terminal thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the terminal thread."
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of trailing bytes to capture."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_assistant",
            "description": "Get or open the Shepherd App Assistant root orchestrator, optionally send it a prompt, and optionally wait synchronously for its reply.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "prompt": {
                        "type": "string",
                        "description": "Optional prompt to send immediately to the Shepherd assistant."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace directory for the assistant."
                    },
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Optional agent backend for the assistant."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model override for the assistant."
                    },
                    "wait": {
                        "type": "boolean",
                        "description": "If true, wait for the assistant to finish its reply and include the reply in the result."
                    },
                    "timeout_secs": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Maximum seconds to wait for a reply when 'wait' is true (default: 120)."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_start_swarm",
            "description": "Launch an orchestrated parent-child multi-agent swarm.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "mission": {
                        "type": "string",
                        "description": "High-level mission objective for the swarm."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Workspace directory path where the swarm operates."
                    },
                    "root_agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Agent backend for the root orchestrator."
                    },
                    "worker_agents": {
                        "type": "array",
                        "items": {
                            "type": "string",
                            "enum": agent_enum
                        },
                        "minItems": 1,
                        "description": "List of agent backends to spawn as child workers."
                    },
                    "root_model": {
                        "type": "string",
                        "description": "Optional model override for the root orchestrator."
                    },
                    "pattern": {
                        "type": "string",
                        "enum": ["fanout", "tournament", "rat", "redteam"],
                        "description": "Optional orchestration pattern (default: 'fanout')."
                    }
                },
                "required": ["mission", "workspace_path", "root_agent", "worker_agents"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_create_meeting",
            "description": "Spawn an emergency alignment meeting room attached to an orchestrator thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "orchestrator_id": {
                        "type": "string",
                        "description": "UUID of the orchestrator thread."
                    },
                    "topic": {
                        "type": "string",
                        "description": "Agenda or topic for the emergency meeting."
                    }
                },
                "required": ["orchestrator_id", "topic"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_handoff_thread",
            "description": "Hand off an active thread to a different coding agent or model with a lossless handoff packet.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread to hand off."
                    },
                    "target_agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Target coding agent backend."
                    },
                    "target_model": {
                        "type": "string",
                        "description": "Optional target model override."
                    },
                    "reason": {
                        "type": "string",
                        "description": "Optional reason for the handoff."
                    }
                },
                "required": ["session_id", "target_agent"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_set_knowledge_mode",
            "description": "Set a specific thread's knowledge mode between shared 'one_for_all' and isolated 'own'.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread."
                    },
                    "mode": {
                        "type": "string",
                        "enum": knowledge_enum,
                        "description": "Knowledge sharing mode: 'one_for_all' or 'own'."
                    }
                },
                "required": ["session_id", "mode"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_one_for_all_status",
            "description": "Inspect the current One-for-All shared MCP, skills, memory, and per-agent mode configuration.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_set_one_for_all",
            "description": "Update global One-for-All flags or set a per-agent knowledge mode override.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "enabled": {
                        "type": "boolean",
                        "description": "Enable or disable One-for-All mode globally."
                    },
                    "share_mcp": {
                        "type": "boolean",
                        "description": "Enable or disable shared MCP servers."
                    },
                    "share_skills": {
                        "type": "boolean",
                        "description": "Enable or disable shared skills."
                    },
                    "share_memory": {
                        "type": "boolean",
                        "description": "Enable or disable shared memory."
                    },
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Agent name to configure a per-agent override for (requires 'agent_mode')."
                    },
                    "agent_mode": {
                        "type": "string",
                        "enum": knowledge_enum,
                        "description": "Knowledge mode for 'agent': 'one_for_all' or 'own'."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_memory_put",
            "description": "Store or update a shared knowledge entry in One-for-All memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "key": {
                        "type": "string",
                        "description": "Short unique or topic key for the memory entry."
                    },
                    "content": {
                        "type": "string",
                        "description": "Knowledge content to store."
                    },
                    "tags": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional list of tags for filtering."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace path scoping this memory."
                    },
                    "source_session_id": {
                        "type": "string",
                        "description": "Optional originating session UUID."
                    },
                    "source_agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Optional originating agent backend."
                    }
                },
                "required": ["key", "content"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_memory_list",
            "description": "List shared knowledge entries in One-for-All memory (with optional workspace_path and limit filters).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace path filter."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of entries to return."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_memory_search",
            "description": "Search or list shared knowledge entries in One-for-All memory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "query": {
                        "type": "string",
                        "description": "Optional search query string."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace path filter."
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional maximum number of entries to return."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_memory_delete",
            "description": "Delete a shared knowledge entry from One-for-All memory by UUID.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "id": {
                        "type": "string",
                        "description": "UUID of the memory entry to delete."
                    }
                },
                "required": ["id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_wait_for_reply",
            "description": "Wait for an agent session to finish its current turn and return the latest assistant reply and session state.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the agent thread to wait on."
                    },
                    "timeout_secs": {
                        "type": "number",
                        "exclusiveMinimum": 0,
                        "description": "Maximum seconds to wait for a reply (default: 120)."
                    },
                    "since_count": {
                        "type": "integer",
                        "minimum": 0,
                        "description": "Optional baseline message count; if set, waits for a new assistant message beyond this count."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_approve_action",
            "description": "Approve or deny a pending permission/question request on a blocked agent session.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the blocked agent thread."
                    },
                    "approved": {
                        "type": "boolean",
                        "description": "True to approve the pending action, false to deny it."
                    },
                    "note": {
                        "type": "string",
                        "description": "Optional note or answer to attach to the approval/denial."
                    }
                },
                "required": ["session_id", "approved"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_git_status",
            "description": "Inspect git branch, ahead/behind counts, and changed files for a workspace directory.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Workspace directory path to inspect git status for."
                    }
                },
                "required": ["workspace"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_git_diff",
            "description": "Inspect git diff for a workspace directory, optionally scoped to a single file path.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Workspace directory path to inspect git diff for."
                    },
                    "path": {
                        "type": "string",
                        "description": "Optional relative file path within the workspace."
                    },
                    "staged": {
                        "type": "boolean",
                        "description": "If true, inspect staged changes (`git diff --cached`). Default: false."
                    }
                },
                "required": ["workspace"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_list_skills",
            "description": "List discovered skills across agent providers for a workspace (defaults to current working directory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Optional workspace directory path (defaults to current working directory)."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional alias for 'workspace'."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_sync_skills",
            "description": "Synchronize `.agents/skills` across all coding agent providers for a workspace (defaults to current working directory).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace": {
                        "type": "string",
                        "description": "Optional workspace directory path to sync skills for (defaults to current working directory)."
                    },
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional alias for 'workspace'."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_doctor",
            "description": "Run a structured xQcode health diagnostic returning daemon status, installed coding agent providers, projects/threads/memories counts, One-for-All status, binary health, and workspace readability.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "workspace_path": {
                        "type": "string",
                        "description": "Optional workspace directory path to check readability (defaults to current working directory)."
                    },
                    "workspace": {
                        "type": "string",
                        "description": "Optional alias for 'workspace_path'."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_shutdown",
            "description": "Gracefully shut down the xqcd daemon, optionally clearing persisted sessions.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "clear_sessions": {
                        "type": "boolean",
                        "description": "If true, clear all persisted sessions before shutting down (default: false)."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_set_party_mode",
            "description": "Enable or disable Party Mode for a specific thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread."
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "True to enable Party Mode, false to disable it."
                    }
                },
                "required": ["session_id", "enabled"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_create_pairing_ticket",
            "description": "Create a single-use pairing ticket (URI + UTF-8 QR code) so a mobile/remote companion device can pair with this xqcd host.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "ttl_secs": {
                        "type": "integer",
                        "minimum": 1,
                        "description": "Optional ticket lifetime in seconds (daemon default when omitted)."
                    },
                    "label": {
                        "type": "string",
                        "description": "Optional human-readable label for the pairing ticket."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_list_paired_devices",
            "description": "List companion devices paired with this xqcd host, including revocation status.",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_revoke_device",
            "description": "Revoke a paired companion device so it can no longer talk to xqcd.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "device_id": {
                        "type": "string",
                        "description": "UUID of the paired device to revoke."
                    }
                },
                "required": ["device_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_voice_status",
            "description": "Inspect the local microphone capture + speech-to-text pipeline status (recording, backend, STT provider availability).",
            "inputSchema": {
                "type": "object",
                "properties": {},
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_transcribe_voice",
            "description": "Transcribe a local audio file with the on-device STT pipeline, returning the raw and normalized transcript; optionally send it as a prompt to a thread.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "audio_path": {
                        "type": "string",
                        "description": "Path to the audio file on the xqcd host."
                    },
                    "session_id": {
                        "type": "string",
                        "description": "Optional UUID of the thread to associate (and send) the transcript to."
                    },
                    "auto_send": {
                        "type": "boolean",
                        "description": "If true, send the normalized transcript as a prompt to 'session_id' (default: false)."
                    }
                },
                "required": ["audio_path"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_set_session_model",
            "description": "Update a thread's model identifier and/or coding agent backend.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread."
                    },
                    "model": {
                        "type": "string",
                        "description": "Optional model identifier override."
                    },
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Optional coding agent backend override."
                    }
                },
                "required": ["session_id"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_rename_thread",
            "description": "Rename an existing thread with a new human-readable label.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "session_id": {
                        "type": "string",
                        "description": "UUID of the thread to rename."
                    },
                    "label": {
                        "type": "string",
                        "description": "New human-readable label for the thread."
                    }
                },
                "required": ["session_id", "label"],
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_usage_status",
            "description": "Inspect live provider usage windows (5h and weekly remaining %) and configured usage-limit reserve guardrails.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Optional provider/agent filter (e.g. 'agy', 'claude', 'codex', 'pi', 'opencode')."
                    },
                    "refresh": {
                        "type": "boolean",
                        "description": "If true, bypass cache and re-probe live provider usage telemetry (default: false)."
                    }
                },
                "additionalProperties": false
            }
        }),
        json!({
            "name": "xqcode_set_usage_limit",
            "description": "Configure per-provider usage limit guardrails (minimum remaining % for 5h and/or weekly windows). When remaining quota drops below the floor, xQcode stops dispatching turns for that provider.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "agent": {
                        "type": "string",
                        "enum": agent_enum,
                        "description": "Provider/agent to configure (e.g. 'agy', 'claude', 'codex', 'pi', 'opencode')."
                    },
                    "enabled": {
                        "type": "boolean",
                        "description": "Enable or disable the usage limit guard for this provider (default: true when setting a floor)."
                    },
                    "min_remaining_5h_pct": {
                        "type": ["integer", "null"],
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Minimum 5-hour remaining quota % (0..100). Pass null to clear the 5h floor."
                    },
                    "min_remaining_weekly_pct": {
                        "type": ["integer", "null"],
                        "minimum": 0,
                        "maximum": 100,
                        "description": "Minimum weekly remaining quota % (0..100). Pass null to clear the weekly floor."
                    }
                },
                "required": ["agent"],
                "additionalProperties": false
            }
        }),
    ]
}

/// Complete MCP resource catalog exposed by `xqc-mcp`.
pub fn resource_definitions() -> Vec<Value> {
    vec![
        json!({
            "uri": "xqcode://projects",
            "name": "Projects",
            "description": "All registered workspace projects in xQcode.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "xqcode://threads",
            "name": "Threads",
            "description": "All active chat and terminal threads across all projects.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "xqcode://memory",
            "name": "One-for-All Shared Memory",
            "description": "All shared knowledge entries in One-for-All memory.",
            "mimeType": "application/json"
        }),
        json!({
            "uri": "xqcode://one-for-all",
            "name": "One-for-All Config",
            "description": "Current One-for-All shared MCP, skills, and memory configuration.",
            "mimeType": "application/json"
        }),
    ]
}

pub struct McpServer<B: DaemonBackend> {
    backend: B,
    wait_poll_interval: Duration,
}

impl<B: DaemonBackend> McpServer<B> {
    pub fn new(backend: B) -> Self {
        Self {
            backend,
            wait_poll_interval: DEFAULT_WAIT_POLL_INTERVAL,
        }
    }

    pub fn with_wait_poll_interval(mut self, interval: Duration) -> Self {
        self.wait_poll_interval = interval;
        self
    }

    pub fn backend(&self) -> &B {
        &self.backend
    }

    /// Processes a single raw JSON-RPC 2.0 frame and returns an optional response object
    /// (`None` for notifications).
    pub async fn handle_raw(&mut self, raw: &str) -> Option<Value> {
        let req: JsonRpcRequest = match serde_json::from_str(raw) {
            Ok(req) => req,
            Err(err) => {
                return Some(jsonrpc_error(
                    Value::Null,
                    -32700,
                    format!("Parse error: {err}"),
                ));
            }
        };

        if req.method == "notifications/initialized" || req.id.is_none() {
            return None;
        }

        let id = req.id.unwrap_or(Value::Null);
        let response = match req.method.as_str() {
            "initialize" => jsonrpc_ok(
                id,
                json!({
                    "protocolVersion": MCP_PROTOCOL_VERSION,
                    "capabilities": {
                        "tools": {},
                        "resources": {}
                    },
                    "serverInfo": {
                        "name": MCP_SERVER_NAME,
                        "version": env!("CARGO_PKG_VERSION")
                    }
                }),
            ),
            "ping" => jsonrpc_ok(id, json!({})),
            "tools/list" => jsonrpc_ok(
                id,
                json!({
                    "tools": tool_definitions()
                }),
            ),
            "tools/call" => self.handle_tools_call(id, req.params).await,
            "resources/list" => jsonrpc_ok(
                id,
                json!({
                    "resources": resource_definitions()
                }),
            ),
            "resources/read" => self.handle_resources_read(id, req.params).await,
            other => jsonrpc_error(id, -32601, format!("Method not found: {other}")),
        };

        Some(response)
    }

    async fn handle_tools_call(&mut self, id: Value, params: Option<Value>) -> Value {
        let Some(params_obj) = params.as_ref().and_then(Value::as_object) else {
            return jsonrpc_error(id, -32602, "Invalid params: expected JSON object");
        };
        let Some(name) = params_obj.get("name").and_then(Value::as_str) else {
            return jsonrpc_error(id, -32602, "Invalid params: missing string field 'name'");
        };
        let args = match params_obj.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => {
                return jsonrpc_error(
                    id,
                    -32602,
                    "Invalid params: 'arguments' must be a JSON object",
                );
            }
        };

        let result = match self.dispatch_tool(name, &args).await {
            Ok(data) => tool_ok(&data),
            Err(err) => tool_err(format!("{err:#}")),
        };
        jsonrpc_ok(id, result)
    }

    async fn dispatch_tool(&mut self, name: &str, args: &Map<String, Value>) -> Result<Value> {
        match name {
            "xqcode_status" => self.backend.call(DaemonRequest::DaemonStatus).await,
            "xqcode_list_projects" => self.backend.call(DaemonRequest::ListProjects).await,
            "xqcode_create_project" => {
                let path = required_non_empty_str(args, "path")?;
                let name = optional_str(args, "name")?;
                let create_dir = optional_bool(args, "create_dir")?.unwrap_or(false);
                let git_init = optional_bool(args, "git_init")?.unwrap_or(false);
                let goal = optional_str(args, "goal")?;
                self.backend
                    .call(DaemonRequest::AddProject {
                        path,
                        name,
                        create_dir,
                        git_init,
                        goal,
                    })
                    .await
            }
            "xqcode_remove_project" => {
                let path = required_non_empty_str(args, "path")?;
                self.backend
                    .call(DaemonRequest::RemoveProject { path })
                    .await
            }
            "xqcode_steer_project" => {
                let path = required_non_empty_str(args, "path")?;
                let direction = required_non_empty_str(args, "direction")?;
                let abort_active_swarms =
                    optional_bool(args, "abort_active_swarms")?.unwrap_or(false);
                let redirect_workers = optional_bool(args, "redirect_workers")?.unwrap_or(true);
                self.backend
                    .call(DaemonRequest::SteerProject {
                        path,
                        direction,
                        abort_active_swarms,
                        redirect_workers,
                    })
                    .await
            }
            "xqcode_verify_project" => {
                let path = required_non_empty_str(args, "path")?;
                let command = optional_str(args, "command")?;
                let timeout_secs = optional_positive_u64(args, "timeout_secs")?;
                self.backend
                    .call(DaemonRequest::VerifyProject {
                        path,
                        command,
                        timeout_secs,
                    })
                    .await
            }
            "xqcode_list_threads" => self.backend.call(DaemonRequest::ListSessions).await,
            "xqcode_create_thread" => {
                let workspace_path = required_non_empty_str(args, "workspace_path")?;
                let agent_raw = required_non_empty_str(args, "agent")?;
                let agent = parse_agent_kind(&agent_raw).map_err(|e| anyhow!(e))?;
                let mode = match optional_str(args, "mode")? {
                    Some(m) => parse_session_mode(&m).map_err(|e| anyhow!(e))?,
                    None => SessionMode::Gui,
                };
                let label = optional_str(args, "label")?;
                let model = optional_str(args, "model")?;
                let parent_id = optional_uuid(args, "parent_id")?;
                self.backend
                    .call(DaemonRequest::CreateSession {
                        label,
                        workspace_path,
                        mode,
                        agent,
                        model,
                        command: None,
                        parent_id,
                        die_with_parent: false,
                        quota_policy: QuotaPolicy::default(),
                        cols: None,
                        rows: None,
                    })
                    .await
            }
            "xqcode_kill_thread" => {
                let session_id = required_uuid(args, "session_id")?;
                self.backend
                    .call(DaemonRequest::KillSession { session_id })
                    .await
            }
            "xqcode_send_message" => {
                let session_id = required_uuid(args, "session_id")?;
                let attachment_paths = optional_string_vec(args, "attachments")?;
                let attachments = resolve_attachment_strings(&attachment_paths)?;
                let prompt = if attachments.is_empty() {
                    required_non_empty_str(args, "prompt")?
                } else {
                    required_str(args, "prompt")?
                };
                let wait = optional_bool(args, "wait")?.unwrap_or(false);
                let timeout = optional_timeout_duration(args, "timeout_secs")?;

                if !wait {
                    return self
                        .backend
                        .call(DaemonRequest::SendPrompt {
                            session_id,
                            prompt,
                            attachments,
                        })
                        .await;
                }

                let prev_count = fetch_message_count(&mut self.backend, session_id).await?;
                let prompt_result = self
                    .backend
                    .call(DaemonRequest::SendPrompt {
                        session_id,
                        prompt,
                        attachments,
                    })
                    .await?;
                let outcome = wait_for_session_reply(
                    &mut self.backend,
                    session_id,
                    Some(prev_count),
                    timeout,
                    self.wait_poll_interval,
                )
                .await?;
                Ok(json!({
                    "session_id": session_id,
                    "prompt_result": prompt_result,
                    "state": outcome.session.state.badge(),
                    "session": outcome.session,
                    "reply": outcome.reply,
                    "reply_text": outcome.reply_text(),
                    "messages_count": outcome.messages.len(),
                }))
            }
            "xqcode_send_terminal_input" => {
                let session_id = required_uuid(args, "session_id")?;
                let input = required_str(args, "input")?;
                let data_b64 = base64::engine::general_purpose::STANDARD.encode(input.as_bytes());
                self.backend
                    .call(DaemonRequest::PtyInput {
                        session_id,
                        data_b64,
                    })
                    .await
            }
            "xqcode_broadcast_agents" => {
                let prompt = required_non_empty_str(args, "prompt")?;
                let workspace_path = optional_str(args, "workspace_path")?;
                let exclude_session_id = optional_uuid(args, "exclude_session_id")?;
                self.backend
                    .call(DaemonRequest::BroadcastPrompt {
                        prompt,
                        workspace_path,
                        exclude_session_id,
                    })
                    .await
            }
            "xqcode_get_messages" => {
                let session_id = required_uuid(args, "session_id")?;
                self.backend
                    .call(DaemonRequest::GetMessages { session_id })
                    .await
            }
            "xqcode_capture_terminal" => {
                let session_id = required_uuid(args, "session_id")?;
                let max_bytes = optional_usize(args, "max_bytes")?;
                self.backend
                    .call(DaemonRequest::CaptureScreen {
                        session_id,
                        max_bytes,
                    })
                    .await
            }
            "xqcode_assistant" => {
                let prompt = optional_str(args, "prompt")?;
                let workspace_path = optional_str(args, "workspace_path")?;
                let agent = match optional_str(args, "agent")? {
                    Some(a) => Some(parse_agent_kind(&a).map_err(|e| anyhow!(e))?),
                    None => None,
                };
                let model = optional_str(args, "model")?;
                let wait = optional_bool(args, "wait")?.unwrap_or(false);
                let timeout = optional_timeout_duration(args, "timeout_secs")?;

                let assistant = self
                    .backend
                    .call(DaemonRequest::GetOrCreateAssistant {
                        workspace_path,
                        agent,
                        model,
                    })
                    .await?;

                if let Some(prompt_text) = prompt.filter(|p| !p.trim().is_empty()) {
                    let session_id = extract_session_id_from_value(&assistant)?;
                    let prev_count = if wait {
                        Some(fetch_message_count(&mut self.backend, session_id).await?)
                    } else {
                        None
                    };
                    let prompt_result = self
                        .backend
                        .call(DaemonRequest::SendPrompt {
                            session_id,
                            prompt: prompt_text,
                            attachments: Vec::new(),
                        })
                        .await?;
                    if wait {
                        let outcome = wait_for_session_reply(
                            &mut self.backend,
                            session_id,
                            prev_count,
                            timeout,
                            self.wait_poll_interval,
                        )
                        .await?;
                        Ok(json!({
                            "assistant": assistant,
                            "prompt_result": prompt_result,
                            "state": outcome.session.state.badge(),
                            "session": outcome.session,
                            "reply": outcome.reply,
                            "reply_text": outcome.reply_text(),
                            "messages_count": outcome.messages.len(),
                        }))
                    } else {
                        Ok(json!({
                            "assistant": assistant,
                            "prompt_result": prompt_result,
                        }))
                    }
                } else if wait {
                    let session_id = extract_session_id_from_value(&assistant)?;
                    let outcome = wait_for_session_reply(
                        &mut self.backend,
                        session_id,
                        None,
                        timeout,
                        self.wait_poll_interval,
                    )
                    .await?;
                    Ok(json!({
                        "assistant": assistant,
                        "state": outcome.session.state.badge(),
                        "session": outcome.session,
                        "reply": outcome.reply,
                        "reply_text": outcome.reply_text(),
                        "messages_count": outcome.messages.len(),
                    }))
                } else {
                    Ok(assistant)
                }
            }
            "xqcode_start_swarm" => {
                let mission = required_non_empty_str(args, "mission")?;
                let workspace_path = required_non_empty_str(args, "workspace_path")?;
                let root_agent_raw = required_non_empty_str(args, "root_agent")?;
                let root_agent = parse_agent_kind(&root_agent_raw).map_err(|e| anyhow!(e))?;
                let worker_agents = required_agent_vec(args, "worker_agents")?;
                let root_model = optional_str(args, "root_model")?;
                let pattern = match optional_str(args, "pattern")? {
                    Some(p) => parse_swarm_pattern(&p).map_err(|e| anyhow!(e))?,
                    None => SwarmPattern::ParallelFanOut,
                };
                self.backend
                    .call(DaemonRequest::StartOrchestratedSwarm {
                        mission,
                        workspace_path,
                        root_agent,
                        root_model,
                        worker_agents,
                        pattern,
                    })
                    .await
            }
            "xqcode_create_meeting" => {
                let orchestrator_id = required_uuid(args, "orchestrator_id")?;
                let topic = required_non_empty_str(args, "topic")?;
                self.backend
                    .call(DaemonRequest::CreateMeeting {
                        orchestrator_id,
                        topic,
                    })
                    .await
            }
            "xqcode_handoff_thread" => {
                let session_id = required_uuid(args, "session_id")?;
                let target_raw = required_non_empty_str(args, "target_agent")?;
                let target_agent = parse_agent_kind(&target_raw).map_err(|e| anyhow!(e))?;
                let target_model = optional_str(args, "target_model")?;
                let reason = optional_str(args, "reason")?;
                self.backend
                    .call(DaemonRequest::HandoffSession {
                        session_id,
                        target_agent,
                        target_model,
                        reason,
                    })
                    .await
            }
            "xqcode_set_knowledge_mode" => {
                let session_id = required_uuid(args, "session_id")?;
                let mode_raw = required_non_empty_str(args, "mode")?;
                let mode = parse_knowledge_mode(&mode_raw).map_err(|e| anyhow!(e))?;
                self.backend
                    .call(DaemonRequest::SetSessionKnowledgeMode { session_id, mode })
                    .await
            }
            "xqcode_one_for_all_status" => {
                self.backend.call(DaemonRequest::GetOneForAllConfig).await
            }
            "xqcode_set_one_for_all" => {
                let enabled = optional_bool(args, "enabled")?;
                let share_mcp = optional_bool(args, "share_mcp")?;
                let share_skills = optional_bool(args, "share_skills")?;
                let share_memory = optional_bool(args, "share_memory")?;
                let agent_raw = optional_str(args, "agent")?;
                let agent_mode_raw = optional_str(args, "agent_mode")?;

                let agent_override = match (agent_raw, agent_mode_raw) {
                    (Some(a), Some(m)) => {
                        let agent = parse_agent_kind(&a).map_err(|e| anyhow!(e))?;
                        let mode = parse_knowledge_mode(&m).map_err(|e| anyhow!(e))?;
                        Some((agent, mode))
                    }
                    (Some(_), None) => {
                        bail!("parameter 'agent' requires 'agent_mode' ('one_for_all' or 'own')")
                    }
                    (None, Some(_)) => {
                        bail!("parameter 'agent_mode' requires 'agent'")
                    }
                    (None, None) => None,
                };

                let current = self.backend.call(DaemonRequest::GetOneForAllConfig).await?;
                let mut config = extract_one_for_all_config(&current)?;
                if let Some(v) = enabled {
                    config.enabled = v;
                }
                if let Some(v) = share_mcp {
                    config.share_mcp = v;
                }
                if let Some(v) = share_skills {
                    config.share_skills = v;
                }
                if let Some(v) = share_memory {
                    config.share_memory = v;
                }
                if let Some((agent, mode)) = agent_override {
                    config.agent_modes.insert(agent.as_str().to_string(), mode);
                }

                self.backend
                    .call(DaemonRequest::SetOneForAllConfig { config })
                    .await
            }
            "xqcode_memory_put" => {
                let key = required_non_empty_str(args, "key")?;
                let content = required_non_empty_str(args, "content")?;
                let tags = optional_string_vec(args, "tags")?;
                let workspace_path = optional_str(args, "workspace_path")?;
                let source_session_id = optional_uuid(args, "source_session_id")?;
                let source_agent = match optional_str(args, "source_agent")? {
                    Some(a) => Some(parse_agent_kind(&a).map_err(|e| anyhow!(e))?),
                    None => None,
                };
                self.backend
                    .call(DaemonRequest::PutMemory {
                        key,
                        content,
                        tags,
                        workspace_path,
                        source_session_id,
                        source_agent,
                    })
                    .await
            }
            "xqcode_memory_list" => {
                let workspace_path = optional_str(args, "workspace_path")?;
                let limit = optional_usize(args, "limit")?;
                self.backend
                    .call(DaemonRequest::ListMemories {
                        query: None,
                        workspace_path,
                        limit,
                    })
                    .await
            }
            "xqcode_memory_search" => {
                let query = optional_str(args, "query")?;
                let workspace_path = optional_str(args, "workspace_path")?;
                let limit = optional_usize(args, "limit")?;
                self.backend
                    .call(DaemonRequest::ListMemories {
                        query,
                        workspace_path,
                        limit,
                    })
                    .await
            }
            "xqcode_memory_delete" => {
                let id = required_uuid(args, "id")?;
                self.backend.call(DaemonRequest::DeleteMemory { id }).await
            }
            "xqcode_wait_for_reply" => {
                let session_id = required_uuid(args, "session_id")?;
                let timeout = optional_timeout_duration(args, "timeout_secs")?;
                let since_count = optional_non_neg_usize(args, "since_count")?;
                let outcome = wait_for_session_reply(
                    &mut self.backend,
                    session_id,
                    since_count,
                    timeout,
                    self.wait_poll_interval,
                )
                .await?;
                Ok(outcome.to_json_value())
            }
            "xqcode_approve_action" => {
                let session_id = required_uuid(args, "session_id")?;
                let approved = required_bool(args, "approved")?;
                let note = optional_str(args, "note")?;
                self.backend
                    .call(DaemonRequest::ApproveAction {
                        session_id,
                        approved,
                        note,
                    })
                    .await
            }
            "xqcode_git_status" => {
                let workspace = required_non_empty_str(args, "workspace")?;
                self.backend
                    .call(DaemonRequest::GetGitStatus {
                        session_id: None,
                        workspace_path: Some(workspace),
                    })
                    .await
            }
            "xqcode_git_diff" => {
                let workspace = required_non_empty_str(args, "workspace")?;
                let file_path = optional_str(args, "path")?;
                let staged = optional_bool(args, "staged")?.unwrap_or(false);
                self.backend
                    .call(DaemonRequest::GetGitDiff {
                        session_id: None,
                        workspace_path: Some(workspace),
                        file_path,
                        staged,
                    })
                    .await
            }
            "xqcode_list_skills" => {
                let workspace_path = resolve_optional_workspace(args)?;
                self.backend
                    .call(DaemonRequest::ListSkills { workspace_path })
                    .await
            }
            "xqcode_sync_skills" => {
                let workspace_path = resolve_optional_workspace(args)?;
                self.backend
                    .call(DaemonRequest::SyncHub { workspace_path })
                    .await
            }
            "xqcode_doctor" => {
                let workspace = PathBuf::from(resolve_optional_workspace(args)?);
                let report = crate::doctor::run_doctor_with_backend(
                    &mut self.backend,
                    None,
                    false,
                    workspace,
                )
                .await;
                serde_json::to_value(report).context("failed to serialize doctor report")
            }
            "xqcode_shutdown" => {
                let clear_sessions = optional_bool(args, "clear_sessions")?.unwrap_or(false);
                self.backend
                    .call(DaemonRequest::Shutdown { clear_sessions })
                    .await
            }
            "xqcode_set_party_mode" => {
                let session_id = required_uuid(args, "session_id")?;
                let enabled = required_bool(args, "enabled")?;
                self.backend
                    .call(DaemonRequest::SetSessionPartyMode {
                        session_id,
                        enabled,
                    })
                    .await
            }
            "xqcode_create_pairing_ticket" => {
                let ttl_secs = optional_positive_u64(args, "ttl_secs")?;
                let label = optional_str(args, "label")?.filter(|l| !l.trim().is_empty());
                self.backend
                    .call(DaemonRequest::CreatePairingTicket { ttl_secs, label })
                    .await
            }
            "xqcode_list_paired_devices" => {
                self.backend.call(DaemonRequest::ListPairedDevices).await
            }
            "xqcode_revoke_device" => {
                let device_id = required_uuid(args, "device_id")?;
                self.backend
                    .call(DaemonRequest::RevokePairedDevice { device_id })
                    .await
            }
            "xqcode_voice_status" => self.backend.call(DaemonRequest::VoiceStatus).await,
            "xqcode_transcribe_voice" => {
                let audio_path = required_non_empty_str(args, "audio_path")?;
                let session_id = optional_uuid(args, "session_id")?;
                let auto_send = optional_bool(args, "auto_send")?.unwrap_or(false);
                if auto_send && session_id.is_none() {
                    bail!("parameter 'auto_send' requires 'session_id'");
                }
                self.backend
                    .call(DaemonRequest::TranscribeVoiceFile {
                        audio_path,
                        session_id,
                        auto_send,
                    })
                    .await
            }
            "xqcode_set_session_model" => {
                let session_id = required_uuid(args, "session_id")?;
                let agent = match optional_str(args, "agent")? {
                    Some(a) => Some(parse_agent_kind(&a).map_err(|e| anyhow!(e))?),
                    None => None,
                };
                let model = optional_str(args, "model")?
                    .map(|m| m.trim().to_string())
                    .filter(|m| !m.is_empty());
                self.backend
                    .call(DaemonRequest::SetSessionModel {
                        session_id,
                        agent,
                        model,
                    })
                    .await
            }
            "xqcode_rename_thread" => {
                let session_id = required_uuid(args, "session_id")?;
                let label = required_non_empty_str(args, "label")?.trim().to_string();
                self.backend
                    .call(DaemonRequest::RenameSession { session_id, label })
                    .await
            }
            "xqcode_usage_status" => {
                let agent = match optional_str(args, "agent")? {
                    Some(a) => Some(parse_agent_kind(&a).map_err(|e| anyhow!(e))?),
                    None => None,
                };
                let refresh = optional_bool(args, "refresh")?.unwrap_or(false);
                self.backend
                    .call(DaemonRequest::CheckProviderUsage { agent, refresh })
                    .await
            }
            "xqcode_set_usage_limit" => {
                let agent_raw = required_non_empty_str(args, "agent")?;
                let agent = parse_agent_kind(&agent_raw).map_err(|e| anyhow!(e))?;
                let enabled_opt = optional_bool(args, "enabled")?;
                let parse_pct_field = |key: &str| -> Result<Option<Option<u8>>> {
                    match args.get(key) {
                        None => Ok(None),
                        Some(Value::Null) => Ok(Some(None)),
                        Some(v) => {
                            let n = v.as_u64().ok_or_else(|| {
                                anyhow!(
                                    "field '{key}' must be an integer between 0 and 100 or null"
                                )
                            })?;
                            if n > 100 {
                                bail!("field '{key}' must be between 0 and 100 (got {n})");
                            }
                            Ok(Some(Some(n as u8)))
                        }
                    }
                };
                let five_h_patch = parse_pct_field("min_remaining_5h_pct")?;
                let weekly_patch = parse_pct_field("min_remaining_weekly_pct")?;

                let current = self.backend.call(DaemonRequest::GetUsageLimits).await?;
                let mut config: ProviderUsageLimitsConfig = current
                    .get("config")
                    .and_then(|v| serde_json::from_value(v.clone()).ok())
                    .unwrap_or_default();
                let entry = config.providers.entry(agent).or_default();
                if let Some(v) = five_h_patch {
                    entry.min_remaining_5h_pct = v;
                }
                if let Some(v) = weekly_patch {
                    entry.min_remaining_weekly_pct = v;
                }
                if let Some(en) = enabled_opt {
                    entry.enabled = en;
                } else if entry.min_remaining_5h_pct.is_some()
                    || entry.min_remaining_weekly_pct.is_some()
                {
                    entry.enabled = true;
                }
                self.backend
                    .call(DaemonRequest::SetUsageLimits { config })
                    .await
            }
            other => bail!("Unknown tool: {other}"),
        }
    }

    async fn handle_resources_read(&mut self, id: Value, params: Option<Value>) -> Value {
        let Some(uri) = params
            .as_ref()
            .and_then(Value::as_object)
            .and_then(|o| o.get("uri"))
            .and_then(Value::as_str)
        else {
            return jsonrpc_error(id, -32602, "Invalid params: missing string field 'uri'");
        };

        let request = match uri {
            "xqcode://projects" => DaemonRequest::ListProjects,
            "xqcode://threads" => DaemonRequest::ListSessions,
            "xqcode://memory" => DaemonRequest::ListMemories {
                query: None,
                workspace_path: None,
                limit: None,
            },
            "xqcode://one-for-all" => DaemonRequest::GetOneForAllConfig,
            other => {
                return jsonrpc_error(id, -32002, format!("Resource not found: {other}"));
            }
        };

        match self.backend.call(request).await {
            Ok(data) => {
                let text = serde_json::to_string_pretty(&data).unwrap_or_else(|_| data.to_string());
                jsonrpc_ok(
                    id,
                    json!({
                        "contents": [
                            {
                                "uri": uri,
                                "mimeType": "application/json",
                                "text": text,
                            }
                        ]
                    }),
                )
            }
            Err(err) => jsonrpc_error(id, -32000, format!("Failed to read {uri}: {err:#}")),
        }
    }

    /// Runs the MCP JSON-RPC 2.0 server loop over an arbitrary async reader/writer pair.
    /// Accepts both raw NDJSON lines and `Content-Length` framed payloads; always writes
    /// line-delimited JSON-RPC responses matching modern MCP stdio transport.
    pub async fn serve_io<R, W>(&mut self, reader: R, mut writer: W) -> Result<()>
    where
        R: AsyncBufRead + Unpin,
        W: AsyncWrite + Unpin,
    {
        let mut reader = reader;
        while let Some(frame) = read_rpc_frame(&mut reader).await? {
            if let Some(resp) = self.handle_raw(&frame).await {
                let mut line =
                    serde_json::to_string(&resp).context("failed to serialize MCP response")?;
                line.push('\n');
                writer
                    .write_all(line.as_bytes())
                    .await
                    .context("failed to write MCP response")?;
                writer.flush().await.context("failed to flush MCP output")?;
            }
        }
        Ok(())
    }
}

/// Reads either a raw NDJSON line or an LSP/MCP `Content-Length` framed JSON-RPC message.
async fn read_rpc_frame<R: AsyncBufRead + Unpin>(reader: &mut R) -> Result<Option<String>> {
    let mut line = String::new();
    loop {
        line.clear();
        let n = reader
            .read_line(&mut line)
            .await
            .context("failed to read from MCP input")?;
        if n == 0 {
            return Ok(None);
        }

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }

        if let Some(first_header) = parse_header_line(trimmed) {
            let mut content_length: Option<usize> = None;
            if first_header.0.eq_ignore_ascii_case("content-length") {
                content_length = Some(
                    first_header
                        .1
                        .parse::<usize>()
                        .context("invalid Content-Length header")?,
                );
            }

            loop {
                line.clear();
                let header_bytes = reader
                    .read_line(&mut line)
                    .await
                    .context("failed to read MCP frame header")?;
                if header_bytes == 0 {
                    return Ok(None);
                }
                let htrim = line.trim();
                if htrim.is_empty() {
                    break;
                }
                if let Some((k, v)) = parse_header_line(htrim)
                    && k.eq_ignore_ascii_case("content-length")
                {
                    content_length = Some(
                        v.parse::<usize>()
                            .context("invalid Content-Length header")?,
                    );
                }
            }

            let len = content_length.ok_or_else(|| anyhow!("missing Content-Length header"))?;
            if len > MAX_CONTENT_LENGTH_BYTES {
                bail!("Content-Length {len} exceeds maximum allowed size");
            }
            let mut body = vec![0u8; len];
            reader
                .read_exact(&mut body)
                .await
                .context("failed to read Content-Length framed MCP body")?;
            let payload = String::from_utf8(body).context("MCP framed body was not valid UTF-8")?;
            return Ok(Some(payload));
        }

        return Ok(Some(trimmed.to_string()));
    }
}

fn parse_header_line(trimmed: &str) -> Option<(&str, &str)> {
    // Only treat lines as HTTP/LSP headers if they don't begin with JSON syntax.
    if trimmed.starts_with('{') || trimmed.starts_with('[') {
        return None;
    }
    let (key, val) = trimmed.split_once(':')?;
    if key.eq_ignore_ascii_case("content-length") || key.eq_ignore_ascii_case("content-type") {
        Some((key.trim(), val.trim()))
    } else {
        None
    }
}

/// Starts the live MCP JSON-RPC 2.0 server over stdin/stdout talking to `xqcd`.
pub async fn run_stdio(target: DaemonTarget) -> Result<()> {
    let backend = LiveDaemon::new(target);
    let mut server = McpServer::new(backend);
    let stdin = BufReader::new(tokio::io::stdin());
    let stdout = tokio::io::stdout();
    server.serve_io(stdin, stdout).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, HashSet};

    struct MockDaemon {
        recorded: Vec<DaemonRequest>,
        responses: Vec<Result<Value>>,
    }

    impl MockDaemon {
        fn with_responses(responses: Vec<Result<Value>>) -> Self {
            Self {
                recorded: Vec::new(),
                responses,
            }
        }

        fn empty() -> Self {
            Self::with_responses(Vec::new())
        }
    }

    impl DaemonBackend for MockDaemon {
        fn call<'a>(
            &'a mut self,
            req: DaemonRequest,
        ) -> Pin<Box<dyn Future<Output = Result<Value>> + Send + 'a>> {
            self.recorded.push(req);
            let next = if self.responses.is_empty() {
                Ok(json!({ "ok": true }))
            } else {
                self.responses.remove(0)
            };
            Box::pin(async move { next })
        }
    }

    #[tokio::test]
    async fn initialize_ping_and_notification_behavior() {
        let mut server = McpServer::new(MockDaemon::empty());

        let init = server
            .handle_raw(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{}}"#)
            .await
            .expect("initialize must reply");
        assert_eq!(init["jsonrpc"], "2.0");
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(init["result"]["serverInfo"]["name"], "xqc-mcp");
        assert_eq!(
            init["result"]["serverInfo"]["version"],
            env!("CARGO_PKG_VERSION")
        );
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert!(init["result"]["capabilities"]["resources"].is_object());

        let notif = server
            .handle_raw(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
            .await;
        assert!(notif.is_none(), "notifications/initialized must not reply");

        let ping = server
            .handle_raw(r#"{"jsonrpc":"2.0","id":"p1","method":"ping"}"#)
            .await
            .expect("ping must reply");
        assert_eq!(ping["id"], "p1");
        assert_eq!(ping["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_exposes_all_41_tools_with_valid_schemas() {
        let mut server = McpServer::new(MockDaemon::empty());
        let resp = server
            .handle_raw(r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#)
            .await
            .expect("tools/list must reply");

        let tools = resp["result"]["tools"]
            .as_array()
            .expect("tools must be an array");
        assert_eq!(tools.len(), 43, "expected exactly 43 MCP tools");

        let expected: HashSet<&str> = [
            "xqcode_status",
            "xqcode_doctor",
            "xqcode_list_projects",
            "xqcode_create_project",
            "xqcode_remove_project",
            "xqcode_steer_project",
            "xqcode_verify_project",
            "xqcode_list_threads",
            "xqcode_create_thread",
            "xqcode_kill_thread",
            "xqcode_send_message",
            "xqcode_send_terminal_input",
            "xqcode_broadcast_agents",
            "xqcode_get_messages",
            "xqcode_capture_terminal",
            "xqcode_assistant",
            "xqcode_start_swarm",
            "xqcode_create_meeting",
            "xqcode_handoff_thread",
            "xqcode_set_knowledge_mode",
            "xqcode_one_for_all_status",
            "xqcode_set_one_for_all",
            "xqcode_memory_put",
            "xqcode_memory_list",
            "xqcode_memory_search",
            "xqcode_memory_delete",
            "xqcode_wait_for_reply",
            "xqcode_approve_action",
            "xqcode_git_status",
            "xqcode_git_diff",
            "xqcode_list_skills",
            "xqcode_sync_skills",
            "xqcode_shutdown",
            "xqcode_set_party_mode",
            "xqcode_create_pairing_ticket",
            "xqcode_list_paired_devices",
            "xqcode_revoke_device",
            "xqcode_voice_status",
            "xqcode_transcribe_voice",
            "xqcode_set_session_model",
            "xqcode_rename_thread",
            "xqcode_usage_status",
            "xqcode_set_usage_limit",
        ]
        .into_iter()
        .collect();

        let mut actual = HashSet::new();
        for tool in tools {
            let name = tool["name"].as_str().expect("tool name string");
            assert!(
                !tool["description"]
                    .as_str()
                    .unwrap_or_default()
                    .trim()
                    .is_empty(),
                "tool {name} missing description"
            );
            assert_eq!(
                tool["inputSchema"]["type"], "object",
                "tool {name} inputSchema must be object"
            );
            assert!(
                tool["inputSchema"]["properties"].is_object(),
                "tool {name} inputSchema must declare properties"
            );
            if matches!(name, "xqcode_send_message" | "xqcode_assistant") {
                assert_eq!(
                    tool["inputSchema"]["properties"]["wait"]["type"], "boolean",
                    "tool {name} must expose boolean 'wait' property"
                );
                assert_eq!(
                    tool["inputSchema"]["properties"]["timeout_secs"]["type"], "number",
                    "tool {name} must expose numeric 'timeout_secs' property"
                );
            }
            if name == "xqcode_send_message" {
                assert_eq!(
                    tool["inputSchema"]["properties"]["attachments"]["type"], "array",
                    "xqcode_send_message must expose array 'attachments' property"
                );
                assert_eq!(
                    tool["inputSchema"]["properties"]["attachments"]["items"]["type"], "string",
                    "xqcode_send_message 'attachments' items must be strings"
                );
            }
            actual.insert(name);
        }

        assert_eq!(actual, expected);
    }

    #[tokio::test]
    async fn resources_list_and_read_work_and_reject_unknown_uri() {
        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "projects": [{ "path": "/tmp/demo", "name": "demo" }] })),
            Ok(json!({ "sessions": [] })),
            Ok(json!({ "memories": [] })),
            Ok(serde_json::to_value(OneForAllConfig::default()).unwrap()),
        ]));

        let list_resp = server
            .handle_raw(r#"{"jsonrpc":"2.0","id":3,"method":"resources/list"}"#)
            .await
            .unwrap();
        let uris: Vec<&str> = list_resp["result"]["resources"]
            .as_array()
            .unwrap()
            .iter()
            .map(|r| r["uri"].as_str().unwrap())
            .collect();
        assert_eq!(
            uris,
            vec![
                "xqcode://projects",
                "xqcode://threads",
                "xqcode://memory",
                "xqcode://one-for-all",
            ]
        );

        for uri in uris {
            let req = json!({
                "jsonrpc": "2.0",
                "id": 10,
                "method": "resources/read",
                "params": { "uri": uri }
            });
            let resp = server.handle_raw(&req.to_string()).await.unwrap();
            let contents = resp["result"]["contents"].as_array().unwrap();
            assert_eq!(contents.len(), 1);
            assert_eq!(contents[0]["uri"], uri);
            assert_eq!(contents[0]["mimeType"], "application/json");
            assert!(!contents[0]["text"].as_str().unwrap().is_empty());
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::ListProjects,
                DaemonRequest::ListSessions,
                DaemonRequest::ListMemories {
                    query: None,
                    workspace_path: None,
                    limit: None,
                },
                DaemonRequest::GetOneForAllConfig,
            ]
        );

        let missing = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":11,"method":"resources/read","params":{"uri":"xqcode://nope"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(missing["error"]["code"], -32002);
    }

    #[tokio::test]
    async fn unknown_method_and_parse_error_return_standard_jsonrpc_errors() {
        let mut server = McpServer::new(MockDaemon::empty());

        let unknown = server
            .handle_raw(r#"{"jsonrpc":"2.0","id":99,"method":"nonexistent/method"}"#)
            .await
            .unwrap();
        assert_eq!(unknown["id"], 99);
        assert_eq!(unknown["error"]["code"], -32601);

        let bad_json = server.handle_raw("{not valid json").await.unwrap();
        assert_eq!(bad_json["id"], Value::Null);
        assert_eq!(bad_json["error"]["code"], -32700);
    }

    #[tokio::test]
    async fn tools_call_validates_parameters_before_dispatching() {
        let mut server = McpServer::new(MockDaemon::empty());

        // Missing required path
        let missing_path = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"xqcode_create_project","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(missing_path["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Invalid UUID
        let bad_uuid = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"xqcode_kill_thread","arguments":{"session_id":"not-a-uuid"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(bad_uuid["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Invalid agent
        let bad_agent = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"xqcode_create_thread","arguments":{"workspace_path":"/tmp/p","agent":"gpt-999"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(bad_agent["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Mismatched agent / agent_mode for xqcode_set_one_for_all
        let partial_override = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"xqcode_set_one_for_all","arguments":{"agent":"claude"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(partial_override["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Unknown tool
        let unknown_tool = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"xqcode_does_not_exist","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(unknown_tool["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Missing required boolean 'approved' for xqcode_approve_action
        let sid = Uuid::now_v7();
        let missing_approved = server
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                    "params": {
                        "name": "xqcode_approve_action",
                        "arguments": { "session_id": sid.to_string() }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(missing_approved["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Missing required 'workspace' for xqcode_git_status & xqcode_git_diff
        for (req_id, tool_name) in [(7, "xqcode_git_status"), (8, "xqcode_git_diff")] {
            let resp = server
                .handle_raw(
                    &json!({
                        "jsonrpc": "2.0", "id": req_id, "method": "tools/call",
                        "params": { "name": tool_name, "arguments": {} }
                    })
                    .to_string(),
                )
                .await
                .unwrap();
            assert_eq!(resp["result"]["isError"], true);
            assert!(server.backend().recorded.is_empty());
        }

        // Invalid timeout_secs (<= 0) for xqcode_wait_for_reply
        let bad_timeout = server
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                    "params": {
                        "name": "xqcode_wait_for_reply",
                        "arguments": { "session_id": sid.to_string(), "timeout_secs": 0 }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(bad_timeout["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());

        // Invalid non-boolean clear_sessions for xqcode_shutdown
        let bad_shutdown = server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"xqcode_shutdown","arguments":{"clear_sessions":"yes"}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(bad_shutdown["result"]["isError"], true);
        assert!(server.backend().recorded.is_empty());
    }

    #[tokio::test]
    async fn tools_call_dispatches_exact_daemon_requests() {
        let sid = Uuid::now_v7();
        let mem_id = Uuid::now_v7();
        let assistant_id = Uuid::now_v7();

        let base_cfg = OneForAllConfig::default();
        let mut expected_cfg = base_cfg.clone();
        expected_cfg.share_memory = false;
        expected_cfg.agent_modes = BTreeMap::from([("codex".to_string(), KnowledgeMode::Own)]);

        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "ok": true })),                        // create_project
            Ok(json!({ "ok": true })),                        // send_terminal_input
            Ok(json!({ "session": { "id": assistant_id } })), // assistant get/create
            Ok(json!({ "queued": true })),                    // assistant send prompt
            Ok(serde_json::to_value(&base_cfg).unwrap()),     // set_one_for_all get
            Ok(serde_json::to_value(&expected_cfg).unwrap()), // set_one_for_all set
            Ok(json!({ "ok": true })),                        // set_knowledge_mode
            Ok(json!({ "ok": true })),                        // start_swarm
            Ok(json!({ "ok": true })),                        // memory_put
            Ok(json!({ "ok": true })),                        // memory_delete
            Ok(json!({ "ok": true })),                        // sync_skills
        ]));

        let calls = vec![
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "xqcode_create_project",
                    "arguments": { "path": "/tmp/repo", "name": "repo" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "xqcode_send_terminal_input",
                    "arguments": { "session_id": sid.to_string(), "input": "ls -la\n" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "xqcode_assistant",
                    "arguments": { "prompt": "status report", "agent": "claude" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "xqcode_set_one_for_all",
                    "arguments": { "share_memory": false, "agent": "codex", "agent_mode": "own" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "xqcode_set_knowledge_mode",
                    "arguments": { "session_id": sid.to_string(), "mode": "own" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "xqcode_start_swarm",
                    "arguments": {
                        "mission": "ship mcp",
                        "workspace_path": "/tmp/repo",
                        "root_agent": "agy",
                        "worker_agents": ["claude", "codex"]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "xqcode_memory_put",
                    "arguments": {
                        "key": "arch",
                        "content": "use stdio json-rpc",
                        "tags": ["mcp", "cli"]
                    }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 8, "method": "tools/call",
                "params": {
                    "name": "xqcode_memory_delete",
                    "arguments": { "id": mem_id.to_string() }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 9, "method": "tools/call",
                "params": {
                    "name": "xqcode_sync_skills",
                    "arguments": { "workspace_path": "/tmp/repo" }
                }
            }),
        ];

        for call in calls {
            let resp = server.handle_raw(&call.to_string()).await.unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "expected tool call {} to succeed, got: {resp}",
                call["params"]["name"]
            );
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::AddProject {
                    path: "/tmp/repo".to_string(),
                    name: Some("repo".to_string()),
                    create_dir: false,
                    git_init: false,
                    goal: None,
                },
                DaemonRequest::PtyInput {
                    session_id: sid,
                    data_b64: base64::engine::general_purpose::STANDARD.encode(b"ls -la\n"),
                },
                DaemonRequest::GetOrCreateAssistant {
                    workspace_path: None,
                    agent: Some(AgentKind::Claude),
                    model: None,
                },
                DaemonRequest::SendPrompt {
                    session_id: assistant_id,
                    prompt: "status report".to_string(),
                    attachments: Vec::new(),
                },
                DaemonRequest::GetOneForAllConfig,
                DaemonRequest::SetOneForAllConfig {
                    config: expected_cfg,
                },
                DaemonRequest::SetSessionKnowledgeMode {
                    session_id: sid,
                    mode: KnowledgeMode::Own,
                },
                DaemonRequest::StartOrchestratedSwarm {
                    mission: "ship mcp".to_string(),
                    workspace_path: "/tmp/repo".to_string(),
                    root_agent: AgentKind::Agy,
                    root_model: None,
                    worker_agents: vec![AgentKind::Claude, AgentKind::Codex],
                    pattern: SwarmPattern::ParallelFanOut,
                },
                DaemonRequest::PutMemory {
                    key: "arch".to_string(),
                    content: "use stdio json-rpc".to_string(),
                    tags: vec!["mcp".to_string(), "cli".to_string()],
                    workspace_path: None,
                    source_session_id: None,
                    source_agent: None,
                },
                DaemonRequest::DeleteMemory { id: mem_id },
                DaemonRequest::SyncHub {
                    workspace_path: "/tmp/repo".to_string(),
                },
            ]
        );
    }

    #[tokio::test]
    async fn serve_io_supports_both_ndjson_and_content_length_framing() {
        let mut server = McpServer::new(MockDaemon::empty());

        let framed_body = r#"{"jsonrpc":"2.0","id":2,"method":"ping"}"#;
        let input = format!(
            "{{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"initialize\",\"params\":{{}}}}\n\
             {{\"jsonrpc\":\"2.0\",\"method\":\"notifications/initialized\"}}\n\
             Content-Length: {}\r\n\r\n{}",
            framed_body.len(),
            framed_body
        );

        let reader = BufReader::new(input.as_bytes());
        let mut out = Vec::new();
        server.serve_io(reader, &mut out).await.unwrap();

        let text = String::from_utf8(out).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 2, "expected 2 line-delimited JSON responses");

        let r1: Value = serde_json::from_str(lines[0]).unwrap();
        assert_eq!(r1["id"], 1);
        assert_eq!(r1["result"]["protocolVersion"], "2024-11-05");

        let r2: Value = serde_json::from_str(lines[1]).unwrap();
        assert_eq!(r2["id"], 2);
        assert_eq!(r2["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_call_dispatches_all_remaining_tools() {
        let sid = Uuid::now_v7();
        let parent_id = Uuid::now_v7();
        let orch_id = Uuid::now_v7();

        let mut server = McpServer::new(MockDaemon::empty());

        let calls = vec![
            json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"xqcode_status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"xqcode_list_projects","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"xqcode_remove_project","arguments":{"path":"/tmp/old"}}}),
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"xqcode_list_threads","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"xqcode_create_thread","arguments":{"workspace_path":"/tmp/repo","agent":"pi","mode":"terminal","label":"term-1","model":"pi-1","parent_id":parent_id.to_string()}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"xqcode_kill_thread","arguments":{"session_id":sid.to_string()}}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"xqcode_send_message","arguments":{"session_id":sid.to_string(),"prompt":"run tests"}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"tools/call","params":{"name":"xqcode_broadcast_agents","arguments":{"prompt":"sync up","workspace_path":"/tmp/repo"}}}),
            json!({"jsonrpc":"2.0","id":9,"method":"tools/call","params":{"name":"xqcode_get_messages","arguments":{"session_id":sid.to_string()}}}),
            json!({"jsonrpc":"2.0","id":10,"method":"tools/call","params":{"name":"xqcode_capture_terminal","arguments":{"session_id":sid.to_string(),"max_bytes":4096}}}),
            json!({"jsonrpc":"2.0","id":11,"method":"tools/call","params":{"name":"xqcode_assistant","arguments":{"workspace_path":"/tmp/repo"}}}),
            json!({"jsonrpc":"2.0","id":12,"method":"tools/call","params":{"name":"xqcode_create_meeting","arguments":{"orchestrator_id":orch_id.to_string(),"topic":"blockers"}}}),
            json!({"jsonrpc":"2.0","id":13,"method":"tools/call","params":{"name":"xqcode_handoff_thread","arguments":{"session_id":sid.to_string(),"target_agent":"opencode","target_model":"o3","reason":"quota"}}}),
            json!({"jsonrpc":"2.0","id":14,"method":"tools/call","params":{"name":"xqcode_one_for_all_status","arguments":{}}}),
            json!({"jsonrpc":"2.0","id":15,"method":"tools/call","params":{"name":"xqcode_memory_search","arguments":{"query":"arch","workspace_path":"/tmp/repo","limit":5}}}),
        ];

        for call in calls {
            let resp = server.handle_raw(&call.to_string()).await.unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "expected tool call {} to succeed, got: {resp}",
                call["params"]["name"]
            );
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::DaemonStatus,
                DaemonRequest::ListProjects,
                DaemonRequest::RemoveProject {
                    path: "/tmp/old".to_string(),
                },
                DaemonRequest::ListSessions,
                DaemonRequest::CreateSession {
                    label: Some("term-1".to_string()),
                    workspace_path: "/tmp/repo".to_string(),
                    mode: SessionMode::Terminal,
                    agent: AgentKind::Pi,
                    model: Some("pi-1".to_string()),
                    command: None,
                    parent_id: Some(parent_id),
                    die_with_parent: false,
                    quota_policy: QuotaPolicy::default(),
                    cols: None,
                    rows: None,
                },
                DaemonRequest::KillSession { session_id: sid },
                DaemonRequest::SendPrompt {
                    session_id: sid,
                    prompt: "run tests".to_string(),
                    attachments: Vec::new(),
                },
                DaemonRequest::BroadcastPrompt {
                    prompt: "sync up".to_string(),
                    workspace_path: Some("/tmp/repo".to_string()),
                    exclude_session_id: None,
                },
                DaemonRequest::GetMessages { session_id: sid },
                DaemonRequest::CaptureScreen {
                    session_id: sid,
                    max_bytes: Some(4096),
                },
                DaemonRequest::GetOrCreateAssistant {
                    workspace_path: Some("/tmp/repo".to_string()),
                    agent: None,
                    model: None,
                },
                DaemonRequest::CreateMeeting {
                    orchestrator_id: orch_id,
                    topic: "blockers".to_string(),
                },
                DaemonRequest::HandoffSession {
                    session_id: sid,
                    target_agent: AgentKind::OpenCode,
                    target_model: Some("o3".to_string()),
                    reason: Some("quota".to_string()),
                },
                DaemonRequest::GetOneForAllConfig,
                DaemonRequest::ListMemories {
                    query: Some("arch".to_string()),
                    workspace_path: Some("/tmp/repo".to_string()),
                    limit: Some(5),
                },
            ]
        );
    }

    fn make_session(id: Uuid, state: AgentState) -> Value {
        json!({
            "id": id,
            "label": "test-session",
            "workspace_path": "/tmp/repo",
            "host": "local",
            "mode": "gui",
            "agent": "claude",
            "state": state,
            "created_at": "2026-01-01T00:00:00Z",
            "updated_at": "2026-01-01T00:00:01Z"
        })
    }

    fn make_msg(session_id: Uuid, role: ChatRole, content: &str) -> Value {
        json!({
            "id": Uuid::now_v7(),
            "session_id": session_id,
            "role": role,
            "content": content,
            "created_at": "2026-01-01T00:00:01Z"
        })
    }

    #[tokio::test]
    async fn tools_call_dispatches_approve_git_skills_and_shutdown() {
        let sid = Uuid::now_v7();
        let mut server = McpServer::new(MockDaemon::empty());

        let calls = vec![
            json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": {
                    "name": "xqcode_approve_action",
                    "arguments": { "session_id": sid.to_string(), "approved": false, "note": "hold on" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {
                    "name": "xqcode_git_status",
                    "arguments": { "workspace": "/tmp/repo" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                "params": {
                    "name": "xqcode_git_diff",
                    "arguments": { "workspace": "/tmp/repo", "path": "src/main.rs", "staged": true }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": {
                    "name": "xqcode_list_skills",
                    "arguments": { "workspace": "/tmp/repo" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": {
                    "name": "xqcode_sync_skills",
                    "arguments": { "workspace": "/tmp/repo" }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                "params": {
                    "name": "xqcode_shutdown",
                    "arguments": { "clear_sessions": true }
                }
            }),
            json!({
                "jsonrpc": "2.0", "id": 7, "method": "tools/call",
                "params": {
                    "name": "xqcode_shutdown",
                    "arguments": {}
                }
            }),
        ];

        for call in calls {
            let resp = server.handle_raw(&call.to_string()).await.unwrap();
            assert_eq!(
                resp["result"]["isError"], false,
                "expected tool call {} to succeed, got: {resp}",
                call["params"]["name"]
            );
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::ApproveAction {
                    session_id: sid,
                    approved: false,
                    note: Some("hold on".to_string()),
                },
                DaemonRequest::GetGitStatus {
                    session_id: None,
                    workspace_path: Some("/tmp/repo".to_string()),
                },
                DaemonRequest::GetGitDiff {
                    session_id: None,
                    workspace_path: Some("/tmp/repo".to_string()),
                    file_path: Some("src/main.rs".to_string()),
                    staged: true,
                },
                DaemonRequest::ListSkills {
                    workspace_path: "/tmp/repo".to_string(),
                },
                DaemonRequest::SyncHub {
                    workspace_path: "/tmp/repo".to_string(),
                },
                DaemonRequest::Shutdown {
                    clear_sessions: true,
                },
                DaemonRequest::Shutdown {
                    clear_sessions: false,
                },
            ]
        );
    }

    #[tokio::test]
    async fn wait_for_reply_send_message_wait_and_assistant_wait_poll_cleanly() {
        let sid = Uuid::now_v7();
        let assistant_id = Uuid::now_v7();

        let existing_user = make_msg(sid, ChatRole::User, "old prompt");
        let existing_assistant = make_msg(sid, ChatRole::Assistant, "old reply");
        let new_user = make_msg(sid, ChatRole::User, "new prompt");
        let new_assistant = make_msg(sid, ChatRole::Assistant, "all tests pass!");

        // 1) xqcode_send_message with wait=true (Working -> Idle with new reply)
        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!([existing_user.clone(), existing_assistant.clone()])), // baseline GetMessages
            Ok(json!({ "accepted": true })),                                // SendPrompt
            Ok(make_session(
                sid,
                AgentState::Working {
                    progress: None,
                    message: None,
                },
            )), // poll 1 GetSession
            Ok(json!([
                existing_user.clone(),
                existing_assistant.clone(),
                new_user.clone()
            ])), // poll 1 GetMessages
            Ok(make_session(sid, AgentState::Idle)),                        // poll 2 GetSession
            Ok(json!([
                existing_user,
                existing_assistant,
                new_user,
                new_assistant
            ])), // poll 2 GetMessages
        ]))
        .with_wait_poll_interval(Duration::from_millis(5));

        let resp = server
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {
                        "name": "xqcode_send_message",
                        "arguments": {
                            "session_id": sid.to_string(),
                            "prompt": "new prompt",
                            "wait": true,
                            "timeout_secs": 5
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(resp["result"]["isError"], false, "got: {resp}");
        let payload: Value =
            serde_json::from_str(resp["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload["reply_text"], "all tests pass!");
        assert_eq!(payload["state"], "idle");
        assert_eq!(payload["messages_count"], 4);

        // 2) xqcode_assistant with wait=true (fast reply already Idle on first poll)
        let a_user = make_msg(assistant_id, ChatRole::User, "hi shepherd");
        let a_reply = make_msg(assistant_id, ChatRole::Assistant, "hello from shepherd!");
        let mut server2 = McpServer::new(MockDaemon::with_responses(vec![
            Ok(make_session(assistant_id, AgentState::Idle)), // GetOrCreateAssistant
            Ok(json!([])),                                    // baseline GetMessages (0)
            Ok(json!({ "accepted": true })),                  // SendPrompt
            Ok(make_session(assistant_id, AgentState::Idle)), // poll 1 GetSession (already done!)
            Ok(json!([a_user, a_reply])),                     // poll 1 GetMessages
        ]))
        .with_wait_poll_interval(Duration::from_millis(5));

        let resp2 = server2
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": {
                        "name": "xqcode_assistant",
                        "arguments": {
                            "prompt": "hi shepherd",
                            "wait": true,
                            "timeout_secs": 5
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(resp2["result"]["isError"], false, "got: {resp2}");
        let payload2: Value =
            serde_json::from_str(resp2["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload2["reply_text"], "hello from shepherd!");
        assert_eq!(payload2["state"], "idle");

        // 3) xqcode_wait_for_reply with Error state returns immediately rather than timing out
        let mut server3 = McpServer::new(MockDaemon::with_responses(vec![
            Ok(make_session(
                sid,
                AgentState::Error {
                    message: "adapter crashed".to_string(),
                },
            )),
            Ok(json!([make_msg(sid, ChatRole::User, "boom")])),
        ]))
        .with_wait_poll_interval(Duration::from_millis(5));

        let resp3 = server3
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": {
                        "name": "xqcode_wait_for_reply",
                        "arguments": {
                            "session_id": sid.to_string(),
                            "since_count": 0,
                            "timeout_secs": 5
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(resp3["result"]["isError"], false, "got: {resp3}");
        let payload3: Value =
            serde_json::from_str(resp3["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(payload3["state"], "error");
        assert!(payload3["reply"].is_null());

        // 4) xqcode_wait_for_reply times out cleanly when session stays Working
        let working = make_session(
            sid,
            AgentState::Working {
                progress: None,
                message: None,
            },
        );
        let mut server4 = McpServer::new(MockDaemon::with_responses(vec![
            Ok(working.clone()),
            Ok(json!([])),
            Ok(working.clone()),
            Ok(json!([])),
            Ok(working.clone()),
            Ok(json!([])),
            Ok(working),
            Ok(json!([])),
        ]))
        .with_wait_poll_interval(Duration::from_millis(15));

        let resp4 = server4
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": {
                        "name": "xqcode_wait_for_reply",
                        "arguments": {
                            "session_id": sid.to_string(),
                            "timeout_secs": 0.03
                        }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(resp4["result"]["isError"], true);
        let err_text = resp4["result"]["content"][0]["text"].as_str().unwrap();
        assert!(
            err_text.contains("timed out"),
            "expected timeout error, got: {err_text}"
        );

        // 5) xqcode_list_skills and xqcode_sync_skills work with omitted workspace (defaults to cwd)
        let mut server5 = McpServer::new(MockDaemon::empty());
        let list_resp = server5
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"xqcode_list_skills","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(list_resp["result"]["isError"], false);

        let sync_resp = server5
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"xqcode_sync_skills","arguments":{}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(sync_resp["result"]["isError"], false);

        let cwd = std::env::current_dir()
            .unwrap()
            .to_string_lossy()
            .into_owned();
        assert_eq!(
            server5.backend().recorded,
            vec![
                DaemonRequest::ListSkills {
                    workspace_path: cwd.clone(),
                },
                DaemonRequest::SyncHub {
                    workspace_path: cwd,
                },
            ]
        );
    }

    #[tokio::test]
    async fn memory_list_and_doctor_tools_work_cleanly() {
        // 1) xqcode_memory_list forwards ListMemories with query=None
        let mut mem_server = McpServer::new(MockDaemon::with_responses(vec![Ok(json!([
            {
                "id": Uuid::now_v7(),
                "key": "build",
                "content": "cargo test --locked",
                "tags": ["rust"],
                "workspace_path": "/tmp/repo",
                "created_at": "2026-01-01T00:00:00Z",
                "updated_at": "2026-01-01T00:00:00Z"
            }
        ]))]));

        let mem_resp = mem_server
            .handle_raw(
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"xqcode_memory_list","arguments":{"workspace_path":"/tmp/repo","limit":10}}}"#,
            )
            .await
            .unwrap();
        assert_eq!(mem_resp["result"]["isError"], false, "got: {mem_resp}");
        assert_eq!(
            mem_server.backend().recorded,
            vec![DaemonRequest::ListMemories {
                query: None,
                workspace_path: Some("/tmp/repo".to_string()),
                limit: Some(10),
            }]
        );

        // 2) xqcode_doctor aggregates status, providers, projects/threads/memories counts, One-for-All, and binaries
        let cwd = std::env::current_dir().unwrap();
        let mut doc_server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "pong": true })),
            Ok(json!({
                "version": "0.1.0",
                "pid": 9001,
                "socket_path": "",
                "artifact_server_url": "http://127.0.0.1:4242",
                "active_sessions": 2,
                "active_swarms": 0,
                "uptime_secs": 77,
                "providers": [
                    {
                        "agent": "claude",
                        "installed": true,
                        "binary_name": "claude",
                        "binary_path": "/usr/local/bin/claude",
                        "version": "1.2.3",
                        "models": []
                    }
                ],
                "remotes": []
            })),
            Ok(serde_json::to_value(OneForAllConfig::default()).unwrap()),
            Ok(json!([{ "path": "/tmp/p1", "name": "p1" }])),
            Ok(json!([{ "id": Uuid::now_v7() }, { "id": Uuid::now_v7() }])),
            Ok(
                json!([{ "id": Uuid::now_v7() }, { "id": Uuid::now_v7() }, { "id": Uuid::now_v7() }]),
            ),
        ]));

        let doc_resp = doc_server
            .handle_raw(
                &json!({
                    "jsonrpc": "2.0",
                    "id": 2,
                    "method": "tools/call",
                    "params": {
                        "name": "xqcode_doctor",
                        "arguments": { "workspace_path": cwd.display().to_string() }
                    }
                })
                .to_string(),
            )
            .await
            .unwrap();
        assert_eq!(doc_resp["result"]["isError"], false, "got: {doc_resp}");
        let payload: Value =
            serde_json::from_str(doc_resp["result"]["content"][0]["text"].as_str().unwrap())
                .unwrap();
        assert_eq!(payload["healthy"], true);
        assert_eq!(payload["daemon"]["reachable"], true);
        assert_eq!(payload["daemon"]["pid"], 9001);
        assert_eq!(payload["daemon"]["uptime_secs"], 77);
        assert_eq!(payload["projects_count"], 1);
        assert_eq!(payload["threads_count"], 2);
        assert_eq!(payload["memories_count"], 3);
        assert_eq!(payload["one_for_all"]["enabled"], true);
        assert_eq!(payload["providers"].as_array().unwrap().len(), 5);
        assert!(payload["binaries"]["xqc"].is_object());
        assert!(payload["binaries"]["xqc_mcp"].is_object());
        assert_eq!(payload["workspace"]["readable"], true);

        assert_eq!(
            doc_server.backend().recorded,
            vec![
                DaemonRequest::Ping,
                DaemonRequest::DaemonStatus,
                DaemonRequest::GetOneForAllConfig,
                DaemonRequest::ListProjects,
                DaemonRequest::ListSessions,
                DaemonRequest::ListMemories {
                    query: None,
                    workspace_path: None,
                    limit: None,
                },
            ]
        );
    }

    fn tools_call(id: u64, name: &str, arguments: Value) -> String {
        json!({
            "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments }
        })
        .to_string()
    }

    #[test]
    fn phase3_tool_schemas_are_strict_and_exact() {
        let tools = tool_definitions();
        let find = |name: &str| -> Value {
            tools
                .iter()
                .find(|t| t["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("tool {name} missing"))
        };

        let cases: [(&str, &[&str], &[&str]); 6] = [
            (
                "xqcode_set_party_mode",
                &["session_id", "enabled"],
                &["session_id", "enabled"],
            ),
            ("xqcode_create_pairing_ticket", &["ttl_secs", "label"], &[]),
            ("xqcode_list_paired_devices", &[], &[]),
            ("xqcode_revoke_device", &["device_id"], &["device_id"]),
            ("xqcode_voice_status", &[], &[]),
            (
                "xqcode_transcribe_voice",
                &["audio_path", "session_id", "auto_send"],
                &["audio_path"],
            ),
        ];

        for (name, props, required) in cases {
            let schema = find(name)["inputSchema"].clone();
            assert_eq!(schema["type"], "object", "{name}");
            assert_eq!(
                schema["additionalProperties"], false,
                "{name} must be strict"
            );
            let actual_props: HashSet<&str> = schema["properties"]
                .as_object()
                .unwrap()
                .keys()
                .map(String::as_str)
                .collect();
            let expected_props: HashSet<&str> = props.iter().copied().collect();
            assert_eq!(actual_props, expected_props, "{name} properties");
            let actual_required: Vec<&str> = schema
                .get("required")
                .and_then(Value::as_array)
                .map(|a| a.iter().map(|v| v.as_str().unwrap()).collect())
                .unwrap_or_default();
            assert_eq!(actual_required, required.to_vec(), "{name} required");
        }

        let party = find("xqcode_set_party_mode");
        assert_eq!(
            party["inputSchema"]["properties"]["session_id"]["type"],
            "string"
        );
        assert_eq!(
            party["inputSchema"]["properties"]["enabled"]["type"],
            "boolean"
        );
        let ticket = find("xqcode_create_pairing_ticket");
        assert_eq!(
            ticket["inputSchema"]["properties"]["ttl_secs"]["type"],
            "integer"
        );
        assert_eq!(
            ticket["inputSchema"]["properties"]["ttl_secs"]["minimum"],
            1
        );
        assert_eq!(
            ticket["inputSchema"]["properties"]["label"]["type"],
            "string"
        );
        let voice = find("xqcode_transcribe_voice");
        assert_eq!(
            voice["inputSchema"]["properties"]["audio_path"]["type"],
            "string"
        );
        assert_eq!(
            voice["inputSchema"]["properties"]["auto_send"]["type"],
            "boolean"
        );
    }

    #[tokio::test]
    async fn phase3_tools_dispatch_exact_daemon_requests() {
        let sid = Uuid::now_v7();
        let did = Uuid::now_v7();
        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "ok": true })),
            Ok(json!({ "pairing_uri": "xqcode://pair?token=t" })),
            Ok(json!({ "ok": true })),
            Ok(json!({ "devices": [] })),
            Ok(json!({ "revoked": true })),
            Ok(json!({ "recording": false })),
            Ok(json!({ "raw_transcript": "hi", "normalized_prompt": "Hi" })),
            Ok(json!({ "raw_transcript": "go", "normalized_prompt": "Go" })),
        ]));

        let calls = vec![
            tools_call(
                1,
                "xqcode_set_party_mode",
                json!({ "session_id": sid.to_string(), "enabled": true }),
            ),
            tools_call(
                2,
                "xqcode_create_pairing_ticket",
                json!({ "ttl_secs": 300, "label": "iPhone" }),
            ),
            tools_call(3, "xqcode_create_pairing_ticket", json!({})),
            tools_call(4, "xqcode_list_paired_devices", json!({})),
            tools_call(
                5,
                "xqcode_revoke_device",
                json!({ "device_id": did.to_string() }),
            ),
            tools_call(6, "xqcode_voice_status", json!({})),
            tools_call(
                7,
                "xqcode_transcribe_voice",
                json!({ "audio_path": "/tmp/a.wav" }),
            ),
            tools_call(
                8,
                "xqcode_transcribe_voice",
                json!({
                    "audio_path": "/tmp/b.wav",
                    "session_id": sid.to_string(),
                    "auto_send": true
                }),
            ),
        ];

        for call in &calls {
            let resp = server.handle_raw(call).await.unwrap();
            assert_eq!(resp["result"]["isError"], false, "call {call} got: {resp}");
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::SetSessionPartyMode {
                    session_id: sid,
                    enabled: true,
                },
                DaemonRequest::CreatePairingTicket {
                    ttl_secs: Some(300),
                    label: Some("iPhone".to_string()),
                },
                DaemonRequest::CreatePairingTicket {
                    ttl_secs: None,
                    label: None,
                },
                DaemonRequest::ListPairedDevices,
                DaemonRequest::RevokePairedDevice { device_id: did },
                DaemonRequest::VoiceStatus,
                DaemonRequest::TranscribeVoiceFile {
                    audio_path: "/tmp/a.wav".to_string(),
                    session_id: None,
                    auto_send: false,
                },
                DaemonRequest::TranscribeVoiceFile {
                    audio_path: "/tmp/b.wav".to_string(),
                    session_id: Some(sid),
                    auto_send: true,
                },
            ]
        );
    }

    #[tokio::test]
    async fn phase3_tools_validate_parameters_before_dispatching() {
        let sid = Uuid::now_v7().to_string();
        let mut server = McpServer::new(MockDaemon::empty());

        let bad_calls = vec![
            tools_call(1, "xqcode_set_party_mode", json!({ "session_id": sid })),
            tools_call(
                2,
                "xqcode_set_party_mode",
                json!({ "session_id": sid, "enabled": "yes" }),
            ),
            tools_call(
                3,
                "xqcode_set_party_mode",
                json!({ "session_id": "nope", "enabled": true }),
            ),
            tools_call(4, "xqcode_create_pairing_ticket", json!({ "ttl_secs": 0 })),
            tools_call(5, "xqcode_create_pairing_ticket", json!({ "ttl_secs": -5 })),
            tools_call(6, "xqcode_create_pairing_ticket", json!({ "label": 42 })),
            tools_call(7, "xqcode_revoke_device", json!({})),
            tools_call(8, "xqcode_revoke_device", json!({ "device_id": "bad" })),
            tools_call(9, "xqcode_transcribe_voice", json!({})),
            tools_call(10, "xqcode_transcribe_voice", json!({ "audio_path": "  " })),
            tools_call(
                11,
                "xqcode_transcribe_voice",
                json!({ "audio_path": "/tmp/a.wav", "auto_send": true }),
            ),
            tools_call(
                12,
                "xqcode_transcribe_voice",
                json!({ "audio_path": "/tmp/a.wav", "session_id": "bad" }),
            ),
        ];

        for call in &bad_calls {
            let resp = server.handle_raw(call).await.unwrap();
            assert_eq!(resp["result"]["isError"], true, "call {call} got: {resp}");
        }
        assert!(server.backend().recorded.is_empty());
    }

    #[test]
    fn session_model_and_rename_tool_schemas_are_strict_and_exact() {
        let tools = tool_definitions();
        let find = |name: &str| -> Value {
            tools
                .iter()
                .find(|t| t["name"] == name)
                .cloned()
                .unwrap_or_else(|| panic!("tool {name} missing"))
        };

        let model_schema = find("xqcode_set_session_model")["inputSchema"].clone();
        assert_eq!(model_schema["type"], "object");
        assert_eq!(model_schema["additionalProperties"], false);
        let model_props: HashSet<&str> = model_schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(model_props, HashSet::from(["session_id", "model", "agent"]));
        assert_eq!(model_schema["required"], json!(["session_id"]));
        assert_eq!(model_schema["properties"]["session_id"]["type"], "string");
        assert_eq!(model_schema["properties"]["model"]["type"], "string");
        assert_eq!(model_schema["properties"]["agent"]["type"], "string");
        assert!(model_schema["properties"]["agent"]["enum"].is_array());

        let rename_schema = find("xqcode_rename_thread")["inputSchema"].clone();
        assert_eq!(rename_schema["type"], "object");
        assert_eq!(rename_schema["additionalProperties"], false);
        let rename_props: HashSet<&str> = rename_schema["properties"]
            .as_object()
            .unwrap()
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(rename_props, HashSet::from(["session_id", "label"]));
        assert_eq!(rename_schema["required"], json!(["session_id", "label"]));
        assert_eq!(rename_schema["properties"]["session_id"]["type"], "string");
        assert_eq!(rename_schema["properties"]["label"]["type"], "string");
    }

    #[tokio::test]
    async fn session_model_and_rename_tools_dispatch_and_validate() {
        let sid = Uuid::now_v7();
        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "ok": true })),
            Ok(json!({ "ok": true })),
            Ok(json!({ "ok": true })),
            Ok(json!({ "ok": true })),
            Ok(json!({ "ok": true })),
        ]));

        let good_calls = vec![
            tools_call(
                1,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "model": "claude-opus-4" }),
            ),
            tools_call(
                2,
                "xqcode_set_session_model",
                json!({
                    "session_id": sid.to_string(),
                    "agent": "codex",
                    "model": "  o3  "
                }),
            ),
            tools_call(
                3,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "agent": "claude" }),
            ),
            tools_call(
                4,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "model": "   " }),
            ),
            tools_call(
                5,
                "xqcode_rename_thread",
                json!({ "session_id": sid.to_string(), "label": "  Fix auth bug  " }),
            ),
        ];

        for call in &good_calls {
            let resp = server.handle_raw(call).await.unwrap();
            assert_eq!(resp["result"]["isError"], false, "call {call} got: {resp}");
        }

        assert_eq!(
            server.backend().recorded,
            vec![
                DaemonRequest::SetSessionModel {
                    session_id: sid,
                    agent: None,
                    model: Some("claude-opus-4".to_string()),
                },
                DaemonRequest::SetSessionModel {
                    session_id: sid,
                    agent: Some(AgentKind::Codex),
                    model: Some("o3".to_string()),
                },
                DaemonRequest::SetSessionModel {
                    session_id: sid,
                    agent: Some(AgentKind::Claude),
                    model: None,
                },
                DaemonRequest::SetSessionModel {
                    session_id: sid,
                    agent: None,
                    model: None,
                },
                DaemonRequest::RenameSession {
                    session_id: sid,
                    label: "Fix auth bug".to_string(),
                },
            ]
        );

        let mut err_server = McpServer::new(MockDaemon::empty());
        let bad_calls = vec![
            tools_call(10, "xqcode_set_session_model", json!({})),
            tools_call(
                11,
                "xqcode_set_session_model",
                json!({ "session_id": "not-a-uuid", "model": "o3" }),
            ),
            tools_call(
                12,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "agent": "gpt-999" }),
            ),
            tools_call(
                13,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "model": 123 }),
            ),
            tools_call(
                14,
                "xqcode_set_session_model",
                json!({ "session_id": sid.to_string(), "agent": 42 }),
            ),
            tools_call(15, "xqcode_rename_thread", json!({})),
            tools_call(
                16,
                "xqcode_rename_thread",
                json!({ "session_id": sid.to_string() }),
            ),
            tools_call(
                17,
                "xqcode_rename_thread",
                json!({ "session_id": "bad-uuid", "label": "Valid" }),
            ),
            tools_call(
                18,
                "xqcode_rename_thread",
                json!({ "session_id": sid.to_string(), "label": "   " }),
            ),
            tools_call(
                19,
                "xqcode_rename_thread",
                json!({ "session_id": sid.to_string(), "label": 42 }),
            ),
        ];

        for call in &bad_calls {
            let resp = err_server.handle_raw(call).await.unwrap();
            assert_eq!(resp["result"]["isError"], true, "call {call} got: {resp}");
        }
        assert!(err_server.backend().recorded.is_empty());
    }

    #[tokio::test]
    async fn usage_limit_mcp_tools_dispatch_and_validate() {
        let mut server = McpServer::new(MockDaemon::with_responses(vec![
            Ok(json!({ "snapshots": [] })),
            Ok(json!({ "config": ProviderUsageLimitsConfig::default(), "snapshots": [] })),
            Ok(json!({ "config": ProviderUsageLimitsConfig::default(), "snapshots": [] })),
        ]));

        let status_req = json!({
            "jsonrpc": "2.0",
            "id": 100,
            "method": "tools/call",
            "params": {
                "name": "xqcode_usage_status",
                "arguments": { "agent": "antigravity", "refresh": true }
            }
        })
        .to_string();
        let status_resp = server.handle_raw(&status_req).await.unwrap();
        assert_eq!(status_resp["result"]["isError"], false);

        let set_req = json!({
            "jsonrpc": "2.0",
            "id": 101,
            "method": "tools/call",
            "params": {
                "name": "xqcode_set_usage_limit",
                "arguments": {
                    "agent": "agy",
                    "enabled": true,
                    "min_remaining_5h_pct": 50,
                    "min_remaining_weekly_pct": 25
                }
            }
        })
        .to_string();
        let set_resp = server.handle_raw(&set_req).await.unwrap();
        assert_eq!(set_resp["result"]["isError"], false);

        let recorded = &server.backend().recorded;
        assert_eq!(recorded.len(), 3);
        assert!(matches!(
            recorded[0],
            DaemonRequest::CheckProviderUsage {
                agent: Some(AgentKind::Agy),
                refresh: true
            }
        ));
        assert!(matches!(recorded[1], DaemonRequest::GetUsageLimits));
        match &recorded[2] {
            DaemonRequest::SetUsageLimits { config } => {
                let lim = config.providers.get(&AgentKind::Agy).unwrap();
                assert!(lim.enabled);
                assert_eq!(lim.min_remaining_5h_pct, Some(50));
                assert_eq!(lim.min_remaining_weekly_pct, Some(25));
            }
            other => panic!("expected SetUsageLimits, got {other:?}"),
        }

        // Reject out-of-range percentage (>100) without touching daemon.
        let mut err_server = McpServer::new(MockDaemon::empty());
        let bad = json!({
            "jsonrpc": "2.0",
            "id": 102,
            "method": "tools/call",
            "params": {
                "name": "xqcode_set_usage_limit",
                "arguments": { "agent": "agy", "min_remaining_5h_pct": 120 }
            }
        })
        .to_string();
        let bad_resp = err_server.handle_raw(&bad).await.unwrap();
        assert_eq!(bad_resp["result"]["isError"], true);
        assert!(err_server.backend().recorded.is_empty());
    }

    #[tokio::test]
    async fn send_message_supports_optional_attachments() {
        let sid = Uuid::now_v7();
        let existing_path =
            std::env::temp_dir().join(format!("xqc-mcp-att-{}.txt", Uuid::now_v7()));
        std::fs::write(&existing_path, b"hello").unwrap();
        let expected_existing = std::fs::canonicalize(&existing_path)
            .unwrap()
            .to_string_lossy()
            .into_owned();
        let missing_rel = format!("missing-mcp-att-{}.png", Uuid::now_v7());
        let expected_missing_rel = std::env::current_dir()
            .unwrap()
            .join(&missing_rel)
            .to_string_lossy()
            .into_owned();

        let mut server = McpServer::new(MockDaemon::empty());
        let req = json!({
            "jsonrpc": "2.0",
            "id": 201,
            "method": "tools/call",
            "params": {
                "name": "xqcode_send_message",
                "arguments": {
                    "session_id": sid.to_string(),
                    "prompt": "",
                    "attachments": [existing_path.to_string_lossy(), missing_rel]
                }
            }
        })
        .to_string();
        let resp = server.handle_raw(&req).await.unwrap();
        let _ = std::fs::remove_file(&existing_path);

        assert_eq!(resp["result"]["isError"], false, "got: {resp}");
        assert_eq!(
            server.backend().recorded,
            vec![DaemonRequest::SendPrompt {
                session_id: sid,
                prompt: String::new(),
                attachments: vec![
                    AttachmentInput::LocalPath {
                        path: expected_existing,
                        name: None,
                        mime_type: None,
                    },
                    AttachmentInput::LocalPath {
                        path: expected_missing_rel,
                        name: None,
                        mime_type: None,
                    },
                ],
            }]
        );

        let mut err_server = McpServer::new(MockDaemon::empty());
        let bad_req = json!({
            "jsonrpc": "2.0",
            "id": 202,
            "method": "tools/call",
            "params": {
                "name": "xqcode_send_message",
                "arguments": {
                    "session_id": sid.to_string(),
                    "prompt": "inspect",
                    "attachments": ["   "]
                }
            }
        })
        .to_string();
        let bad_resp = err_server.handle_raw(&bad_req).await.unwrap();
        assert_eq!(bad_resp["result"]["isError"], true);
        assert!(err_server.backend().recorded.is_empty());

        let empty_prompt_req = json!({
            "jsonrpc": "2.0",
            "id": 203,
            "method": "tools/call",
            "params": {
                "name": "xqcode_send_message",
                "arguments": {
                    "session_id": sid.to_string(),
                    "prompt": ""
                }
            }
        })
        .to_string();
        let empty_prompt_resp = err_server.handle_raw(&empty_prompt_req).await.unwrap();
        assert_eq!(empty_prompt_resp["result"]["isError"], true);
        assert!(err_server.backend().recorded.is_empty());
    }
}
