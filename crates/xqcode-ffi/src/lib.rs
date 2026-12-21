use std::sync::Arc;
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, DaemonRequest, OneForAllConfig, OscEvent, OscStreamParser, QuotaPolicy,
    RpcEnvelope, SessionInfo, SessionMode,
};

uniffi::setup_scaffolding!();

/// Maximum accepted pairing URI length (mirrors `xqcode_core::pairing`).
const MAX_PAIRING_URI_LEN: usize = 2048;
/// Maximum decoded length of any single pairing URI field.
const MAX_PAIRING_FIELD_LEN: usize = 512;
/// HTTP path on the paired host that redeems a single-use pairing token.
pub const PAIR_REDEEM_PATH: &str = "/api/v1/pair/redeem";

/// Decoded `xqcode://pair?...` QR payload, ready for the mobile pairing flow.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobilePairingConfig {
    pub host_name: String,
    /// Base URL of the host's mobile/fleet HTTP API (e.g. `http://studio.tailnet.ts.net:7500`).
    pub endpoint: String,
    /// Single-use pairing token to POST to `redeem_url`.
    pub token: String,
    pub expires_at_unix: i64,
    /// Fully-qualified `POST` URL for redeeming the token (`{endpoint}/api/v1/pair/redeem`).
    pub redeem_url: String,
}

/// Mobile-optimized session summary for SwiftUI and Jetpack Compose Attention Inbox views.
#[derive(Debug, Clone, PartialEq, uniffi::Record)]
pub struct MobileSessionSummary {
    pub id: String,
    pub label: String,
    pub mode: String,
    pub agent: String,
    pub state_badge: String,
    pub inbox_priority: u8,
    pub workspace_path: String,
    pub host: String,
    pub context_fill_pct: f32,
    pub estimated_cost_usd: f64,
    pub blocked_message: Option<String>,
}

/// Mobile-friendly representation of an OSC 7501/7577/7 PTY stream event.
#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record)]
pub struct MobileOscUpdate {
    pub kind: String,
    pub badge: String,
    pub detail: String,
}

/// Errors exposed across the UniFFI boundary to iOS (Swift) and Android (Kotlin).
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum MobileFfiError {
    #[error("JSON error: {message}")]
    Json { message: String },
    #[error("invalid session id: {message}")]
    InvalidSessionId { message: String },
    #[error("unknown agent kind: {agent}")]
    InvalidAgent { agent: String },
    #[error("invalid input: {message}")]
    InvalidInput { message: String },
}

impl From<serde_json::Error> for MobileFfiError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json {
            message: err.to_string(),
        }
    }
}

/// Stateless FFI bridge for xQcode mobile clients (SwiftUI / Jetpack Compose).
#[derive(Debug, Default, uniffi::Object)]
pub struct XqcodeMobileBridge;

#[uniffi::export]
impl XqcodeMobileBridge {
    /// Construct a new mobile bridge instance.
    #[uniffi::constructor]
    pub fn new() -> Arc<Self> {
        Arc::new(Self)
    }

    /// Parse `Vec<SessionInfo>` JSON from `xqcd`, sort by Attention Inbox priority
    /// (`Blocked` -> `Error` -> `Working` -> `Done` -> `Idle`) then `updated_at` descending,
    /// and return mobile-ready summaries.
    pub fn sort_attention_inbox(
        &self,
        sessions_json: String,
    ) -> Result<Vec<MobileSessionSummary>, MobileFfiError> {
        let mut sessions: Vec<SessionInfo> = serde_json::from_str(&sessions_json)?;
        sessions.sort_by(|a, b| {
            a.state
                .inbox_priority()
                .cmp(&b.state.inbox_priority())
                .then_with(|| b.updated_at.cmp(&a.updated_at))
        });

        Ok(sessions
            .into_iter()
            .map(session_to_mobile_summary)
            .collect())
    }

    /// Inspect raw PTY bytes for OSC 7501 (status), OSC 7577 (resume), and OSC 7 (cwd) events.
    pub fn parse_pty_osc(&self, raw_bytes: Vec<u8>) -> Vec<MobileOscUpdate> {
        let mut parser = OscStreamParser::new();
        parser
            .feed(&raw_bytes)
            .into_iter()
            .map(osc_event_to_mobile_update)
            .collect()
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::CreateSession`.
    pub fn build_create_session_rpc(
        &self,
        req_id: u64,
        label: String,
        workspace_path: String,
        is_terminal: bool,
        agent: String,
    ) -> Result<String, MobileFfiError> {
        if workspace_path.trim().is_empty() {
            return Err(MobileFfiError::InvalidInput {
                message: "workspace_path cannot be empty".to_string(),
            });
        }

        let parsed_agent = parse_agent_kind(&agent)?;
        let clean_label = (!label.trim().is_empty()).then_some(label);
        let mode = if is_terminal {
            SessionMode::Terminal
        } else {
            SessionMode::Gui
        };

        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::CreateSession {
                label: clean_label,
                workspace_path,
                mode,
                agent: parsed_agent,
                model: None,
                command: None,
                parent_id: None,
                die_with_parent: false,
                quota_policy: QuotaPolicy::default(),
                cols: None,
                rows: None,
            },
        };

        Ok(serde_json::to_string(&envelope)?)
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::SendPrompt`.
    pub fn build_send_prompt_rpc(
        &self,
        req_id: u64,
        session_id: String,
        prompt: String,
    ) -> Result<String, MobileFfiError> {
        let session_id = parse_session_id(&session_id)?;
        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::SendPrompt {
                session_id,
                prompt,
                attachments: Vec::new(),
            },
        };

        Ok(serde_json::to_string(&envelope)?)
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::ApproveAction`.
    pub fn build_approve_action_rpc(
        &self,
        req_id: u64,
        session_id: String,
        approved: bool,
    ) -> Result<String, MobileFfiError> {
        let session_id = parse_session_id(&session_id)?;
        let envelope = RpcEnvelope {
            id: req_id,
            request: DaemonRequest::ApproveAction {
                session_id,
                approved,
                note: None,
            },
        };

        Ok(serde_json::to_string(&envelope)?)
    }

    /// Strictly parse a scanned `xqcode://pair?host=..&endpoint=..&token=..&exp=..` URI.
    /// Rejects malformed, duplicate/unknown parameters, unsafe characters, non-HTTP endpoints,
    /// and already-expired tickets.
    pub fn parse_pairing_uri(&self, uri: String) -> Result<MobilePairingConfig, MobileFfiError> {
        parse_pairing_uri_at(&uri, unix_now())
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::RedeemPairingTicket`.
    pub fn build_redeem_pairing_rpc(
        &self,
        req_id: u64,
        token: String,
        device_name: String,
        platform: String,
    ) -> Result<String, MobileFfiError> {
        let token = token.trim().to_string();
        validate_pairing_token(&token)?;
        let device_name = non_empty_field("device_name", &device_name, 128)?;
        let platform = non_empty_field("platform", &platform, 64)?;
        envelope_json(
            req_id,
            DaemonRequest::RedeemPairingTicket {
                token,
                device_name,
                platform,
            },
        )
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::GetOrCreateAssistant`
    /// (the Shepherd app-wide assistant). Empty strings are treated as "use daemon defaults".
    pub fn build_assistant_rpc(
        &self,
        req_id: u64,
        workspace_path: Option<String>,
        agent: Option<String>,
    ) -> Result<String, MobileFfiError> {
        let workspace_path = workspace_path.filter(|p| !p.trim().is_empty());
        let agent = agent
            .filter(|a| !a.trim().is_empty())
            .map(|a| parse_agent_kind(&a))
            .transpose()?;
        envelope_json(
            req_id,
            DaemonRequest::GetOrCreateAssistant {
                workspace_path,
                agent,
                model: None,
            },
        )
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::SetSessionPartyMode`.
    pub fn build_set_party_mode_rpc(
        &self,
        req_id: u64,
        session_id: String,
        enabled: bool,
    ) -> Result<String, MobileFfiError> {
        let session_id = parse_session_id(&session_id)?;
        envelope_json(
            req_id,
            DaemonRequest::SetSessionPartyMode {
                session_id,
                enabled,
            },
        )
    }

    /// Build a serialized `RpcEnvelope` JSON string for `DaemonRequest::ListProjects`.
    pub fn build_list_projects_rpc(&self, req_id: u64) -> Result<String, MobileFfiError> {
        envelope_json(req_id, DaemonRequest::ListProjects)
    }

    /// Build a One-for-All RPC: `GetOneForAllConfig` when `config_json` is `None`/blank, otherwise
    /// `SetOneForAllConfig` with the given `OneForAllConfig` JSON.
    pub fn build_one_for_all_rpc(
        &self,
        req_id: u64,
        config_json: Option<String>,
    ) -> Result<String, MobileFfiError> {
        let request = match config_json.filter(|c| !c.trim().is_empty()) {
            None => DaemonRequest::GetOneForAllConfig,
            Some(raw) => DaemonRequest::SetOneForAllConfig {
                config: serde_json::from_str::<OneForAllConfig>(&raw)?,
            },
        };
        envelope_json(req_id, request)
    }

    /// Clean up raw on-device speech-to-text "slop" before sending it as a prompt: collapses
    /// whitespace and applies xQcode's Spellcaster dictation fixes (`astrid` -> `Astra'd`,
    /// `aggy` -> `agy`, `cloud code` -> `Claude Code`). The daemon re-runs full Spellcaster.
    pub fn normalize_voice_slop_prompt(&self, transcript: String) -> String {
        normalize_voice_slop(&transcript)
    }
}

fn envelope_json(req_id: u64, request: DaemonRequest) -> Result<String, MobileFfiError> {
    Ok(serde_json::to_string(&RpcEnvelope {
        id: req_id,
        request,
    })?)
}

fn invalid(message: impl Into<String>) -> MobileFfiError {
    MobileFfiError::InvalidInput {
        message: message.into(),
    }
}

fn non_empty_field(name: &str, raw: &str, max_len: usize) -> Result<String, MobileFfiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.len() > max_len || trimmed.chars().any(char::is_control) {
        return Err(invalid(format!(
            "{name} must be 1..={max_len} bytes without control characters"
        )));
    }
    Ok(trimmed.to_string())
}

fn unix_now() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| i64::try_from(d.as_secs()).unwrap_or(i64::MAX))
}

fn is_shell_metachar(c: char) -> bool {
    matches!(
        c,
        ';' | '|' | '`' | '$' | '<' | '>' | '(' | ')' | '{' | '}' | '\\' | '\'' | '"' | '!'
    )
}

fn is_forbidden_decoded(c: char) -> bool {
    c.is_control() || is_shell_metachar(c) || matches!(c, '&' | '*' | '?' | '#')
}

fn validate_pairing_token(token: &str) -> Result<(), MobileFfiError> {
    if token.is_empty()
        || token.len() > MAX_PAIRING_FIELD_LEN
        || !token
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
    {
        return Err(invalid(
            "pairing token is empty, too long, or has forbidden characters",
        ));
    }
    Ok(())
}

fn percent_decode(raw: &str) -> Result<String, MobileFfiError> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        match bytes[i] {
            b'%' => {
                let hex = bytes
                    .get(i + 1..i + 3)
                    .and_then(|h| std::str::from_utf8(h).ok())
                    .and_then(|h| u8::from_str_radix(h, 16).ok())
                    .ok_or_else(|| invalid("malformed percent-encoding in pairing URI"))?;
                out.push(hex);
                i += 3;
            }
            b'+' => {
                return Err(invalid("`+` is not allowed in pairing URI; use %20"));
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8(out).map_err(|_| invalid("pairing URI field is not valid UTF-8"))
}

fn parse_pairing_uri_at(uri: &str, now_unix: i64) -> Result<MobilePairingConfig, MobileFfiError> {
    if uri.is_empty() || uri.len() > MAX_PAIRING_URI_LEN {
        return Err(invalid("pairing URI is empty or exceeds maximum length"));
    }
    if uri
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || is_shell_metachar(c))
    {
        return Err(invalid(
            "pairing URI contains control, whitespace, or shell metacharacters",
        ));
    }
    let query = uri
        .strip_prefix("xqcode://pair?")
        .filter(|q| !q.is_empty())
        .ok_or_else(|| invalid("pairing URI must use the `xqcode://pair?...` scheme"))?;

    let (mut host, mut endpoint, mut token, mut exp) = (None, None, None, None);
    for pair in query.split('&') {
        let (raw_k, raw_v) = pair
            .split_once('=')
            .ok_or_else(|| invalid("malformed query parameter in pairing URI"))?;
        let key = percent_decode(raw_k)?;
        let value = percent_decode(raw_v)?;
        let slot = match key.as_str() {
            "host" => &mut host,
            "endpoint" => &mut endpoint,
            "token" => &mut token,
            "exp" => &mut exp,
            other => {
                return Err(invalid(format!(
                    "unexpected query parameter `{other}` in pairing URI"
                )));
            }
        };
        if slot.replace(value).is_some() {
            return Err(invalid(format!(
                "duplicate `{key}` parameter in pairing URI"
            )));
        }
    }

    let host_name = host.ok_or_else(|| invalid("missing `host` in pairing URI"))?;
    let endpoint = endpoint.ok_or_else(|| invalid("missing `endpoint` in pairing URI"))?;
    let token = token.ok_or_else(|| invalid("missing `token` in pairing URI"))?;
    let exp = exp.ok_or_else(|| invalid("missing `exp` in pairing URI"))?;

    if host_name.trim().is_empty()
        || host_name.len() > MAX_PAIRING_FIELD_LEN
        || host_name.chars().any(is_forbidden_decoded)
    {
        return Err(invalid(
            "pairing `host` is empty, too long, or has forbidden characters",
        ));
    }
    if endpoint.len() > MAX_PAIRING_FIELD_LEN
        || endpoint
            .chars()
            .any(|c| c.is_whitespace() || is_forbidden_decoded(c))
    {
        return Err(invalid(
            "pairing `endpoint` is too long or has forbidden characters",
        ));
    }
    let endpoint = endpoint.trim_end_matches('/').to_string();
    let authority = endpoint
        .strip_prefix("http://")
        .or_else(|| endpoint.strip_prefix("https://"))
        .unwrap_or_default();
    if authority.is_empty() || authority.contains('/') || authority.contains('@') {
        return Err(invalid(
            "pairing `endpoint` must be an http(s)://host[:port] base URL",
        ));
    }
    validate_pairing_token(&token)?;

    let expires_at_unix: i64 = exp
        .parse()
        .ok()
        .filter(|ts| *ts >= 0)
        .ok_or_else(|| invalid("invalid `exp` unix timestamp in pairing URI"))?;
    if expires_at_unix <= now_unix {
        return Err(invalid(
            "pairing ticket has expired; generate a new QR code",
        ));
    }

    Ok(MobilePairingConfig {
        redeem_url: format!("{endpoint}{PAIR_REDEEM_PATH}"),
        host_name,
        endpoint,
        token,
        expires_at_unix,
    })
}

/// Spellcaster dictation fixes (kept in sync with `xqcode_core::spellcaster::dictation_rules`).
const DICTATION_FIXES: &[(&str, &str)] = &[
    ("astrid", "Astra'd"),
    ("aggy", "agy"),
    ("cloud code", "Claude Code"),
];

fn normalize_voice_slop(transcript: &str) -> String {
    let mut text = transcript.split_whitespace().collect::<Vec<_>>().join(" ");
    for (needle, replacement) in DICTATION_FIXES {
        text = replace_word_ci(&text, needle, replacement);
    }
    text
}

fn is_word_char(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// Case-insensitive, word-boundary-aware replacement of an ASCII `needle_lower`.
fn replace_word_ci(input: &str, needle_lower: &str, replacement: &str) -> String {
    // ASCII lowercasing preserves byte offsets, so match positions map 1:1 onto `input`.
    let lower = input.to_ascii_lowercase();
    let mut out = String::with_capacity(input.len());
    let (mut last, mut search) = (0, 0);
    while let Some(rel) = lower[search..].find(needle_lower) {
        let start = search + rel;
        let end = start + needle_lower.len();
        let before_ok = input[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !is_word_char(c));
        let after_ok = input[end..].chars().next().is_none_or(|c| !is_word_char(c));
        if before_ok && after_ok {
            out.push_str(&input[last..start]);
            out.push_str(replacement);
            last = end;
            search = end;
        } else {
            // `needle_lower` is ASCII, so `start + 1` is always a char boundary.
            search = start + 1;
        }
    }
    out.push_str(&input[last..]);
    out
}

fn session_to_mobile_summary(session: SessionInfo) -> MobileSessionSummary {
    let mode = match session.mode {
        SessionMode::Gui => "gui",
        SessionMode::Terminal => "terminal",
    }
    .to_string();

    let blocked_message = match &session.state {
        AgentState::Blocked { message, .. } => message.clone(),
        _ => None,
    };

    MobileSessionSummary {
        id: session.id.to_string(),
        label: session.label,
        mode,
        agent: session.agent.as_str().to_string(),
        state_badge: session.state.badge().to_string(),
        inbox_priority: session.state.inbox_priority(),
        workspace_path: session.workspace_path,
        host: session.host,
        context_fill_pct: session.telemetry.context_fill_ratio() * 100.0,
        estimated_cost_usd: session.telemetry.estimated_cost_usd,
        blocked_message,
    }
}

fn osc_event_to_mobile_update(event: OscEvent) -> MobileOscUpdate {
    match event {
        OscEvent::ProgramStatus(state) => {
            let badge = state.badge().to_string();
            let detail = match state {
                AgentState::Idle => String::new(),
                AgentState::Working { progress, message } => match (message, progress) {
                    (Some(m), Some(p)) => format!("{m} ({p}%)"),
                    (Some(m), None) => m,
                    (None, Some(p)) => format!("{p}%"),
                    (None, None) => String::new(),
                },
                AgentState::Blocked { kind, message, .. } => {
                    message.unwrap_or_else(|| format!("{kind:?}").to_ascii_lowercase())
                }
                AgentState::Done { summary } => summary.unwrap_or_default(),
                AgentState::Error { message } => message,
            };

            MobileOscUpdate {
                kind: "status".to_string(),
                badge,
                detail,
            }
        }
        OscEvent::ProgramResume(resume) => MobileOscUpdate {
            kind: "resume".to_string(),
            badge: "resume".to_string(),
            detail: resume.command,
        },
        OscEvent::CwdChanged(cwd) => MobileOscUpdate {
            kind: "cwd".to_string(),
            badge: "cwd".to_string(),
            detail: cwd,
        },
        OscEvent::TitleChanged(title) => MobileOscUpdate {
            kind: "title".to_string(),
            badge: "title".to_string(),
            detail: title,
        },
    }
}

fn parse_session_id(raw: &str) -> Result<Uuid, MobileFfiError> {
    Uuid::parse_str(raw.trim()).map_err(|err| MobileFfiError::InvalidSessionId {
        message: err.to_string(),
    })
}

fn parse_agent_kind(raw: &str) -> Result<AgentKind, MobileFfiError> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "agy" | "antigravity" => Ok(AgentKind::Agy),
        "claude" | "claude_code" | "claude-code" => Ok(AgentKind::Claude),
        "codex" => Ok(AgentKind::Codex),
        "pi" => Ok(AgentKind::Pi),
        "opencode" | "open_code" | "open-code" => Ok(AgentKind::OpenCode),
        "shell" | "sh" | "bash" | "zsh" => Ok(AgentKind::Shell),
        "mock" => Ok(AgentKind::Mock),
        _ => Err(MobileFfiError::InvalidAgent {
            agent: raw.to_string(),
        }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use xqcode_proto::encode_osc_7501;

    fn sample_session_json(
        id: &str,
        label: &str,
        mode: &str,
        agent: &str,
        state: serde_json::Value,
        updated_at: &str,
    ) -> serde_json::Value {
        json!({
            "id": id,
            "label": label,
            "workspace_path": "/workspace/xqc",
            "host": "macbook.local",
            "mode": mode,
            "agent": agent,
            "state": state,
            "telemetry": {
                "input_tokens": 1200,
                "output_tokens": 300,
                "context_used": 50000,
                "context_limit": 200000,
                "estimated_cost_usd": 0.42
            },
            "created_at": "2026-12-13T00:00:00Z",
            "updated_at": updated_at
        })
    }

    #[test]
    fn sorts_attention_inbox_by_priority_then_updated_at_desc() {
        let bridge = XqcodeMobileBridge::new();
        let sessions = json!([
            sample_session_json(
                "01950000-0000-7000-8000-000000000001",
                "idle-session",
                "terminal",
                "shell",
                json!({"state": "idle"}),
                "2026-12-13T05:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000002",
                "done-session",
                "gui",
                "codex",
                json!({"state": "done", "summary": "all tests passed"}),
                "2026-12-13T04:30:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000003",
                "working-older",
                "gui",
                "agy",
                json!({"state": "working", "progress": 30, "message": "indexing"}),
                "2026-12-13T04:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000004",
                "working-newer",
                "terminal",
                "pi",
                json!({"state": "working", "progress": 80, "message": "compiling"}),
                "2026-12-13T04:50:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000005",
                "error-session",
                "gui",
                "opencode",
                json!({"state": "error", "message": "daemon disconnected"}),
                "2026-12-13T03:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000006",
                "blocked-older",
                "gui",
                "claude",
                json!({"state": "blocked", "kind": "quota_limit", "message": "429 retry"}),
                "2026-12-13T02:00:00Z"
            ),
            sample_session_json(
                "01950000-0000-7000-8000-000000000007",
                "blocked-newer",
                "terminal",
                "claude",
                json!({"state": "blocked", "kind": "permission", "message": "Allow cargo test?"}),
                "2026-12-13T05:10:00Z"
            )
        ]);

        let sorted = bridge
            .sort_attention_inbox(sessions.to_string())
            .expect("valid sessions JSON should parse and sort");

        let labels: Vec<&str> = sorted.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(
            labels,
            vec![
                "blocked-newer",
                "blocked-older",
                "error-session",
                "working-newer",
                "working-older",
                "done-session",
                "idle-session",
            ]
        );

        let top = &sorted[0];
        assert_eq!(top.id, "01950000-0000-7000-8000-000000000007");
        assert_eq!(top.mode, "terminal");
        assert_eq!(top.agent, "claude");
        assert_eq!(top.state_badge, "blocked");
        assert_eq!(top.inbox_priority, 0);
        assert_eq!(top.workspace_path, "/workspace/xqc");
        assert_eq!(top.host, "macbook.local");
        assert!((top.context_fill_pct - 25.0).abs() < f32::EPSILON);
        assert!((top.estimated_cost_usd - 0.42).abs() < f64::EPSILON);
        assert_eq!(top.blocked_message.as_deref(), Some("Allow cargo test?"));

        assert_eq!(sorted[1].state_badge, "quota_wait");
        assert_eq!(sorted[1].blocked_message.as_deref(), Some("429 retry"));
        assert_eq!(sorted[2].inbox_priority, 1);
        assert_eq!(sorted[2].blocked_message, None);
        assert_eq!(sorted[3].inbox_priority, 2);
        assert_eq!(sorted[5].inbox_priority, 3);
        assert_eq!(sorted[6].inbox_priority, 4);
    }

    #[test]
    fn sort_attention_inbox_rejects_invalid_json() {
        let bridge = XqcodeMobileBridge::new();
        let err = bridge
            .sort_attention_inbox("{not valid json".to_string())
            .unwrap_err();
        assert!(matches!(err, MobileFfiError::Json { .. }));
    }

    #[test]
    fn parses_pty_osc_7501_7577_and_7() {
        let bridge = XqcodeMobileBridge::new();
        let encoded_working = encode_osc_7501(&AgentState::Working {
            progress: Some(64),
            message: Some("compiling".to_string()),
        });
        let raw = format!(
            "hello{encoded_working}\x1b]7501;state=blocked;kind=permission;msg=Allow write?\x1b\\\x1b]7;file://mac.local/Users/dev/my%20repo\x07\x1b]7577;cmd=claude --resume r1;pid=42\x1b\\\x1b]7501;state=done;msg=ready\x07\x1b]7501;state=error;msg=failed\x07\x1b]7501;state=idle\x07"
        );

        let updates = bridge.parse_pty_osc(raw.into_bytes());
        assert_eq!(
            updates,
            vec![
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "working".to_string(),
                    detail: "compiling (64%)".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "blocked".to_string(),
                    detail: "Allow write?".to_string(),
                },
                MobileOscUpdate {
                    kind: "cwd".to_string(),
                    badge: "cwd".to_string(),
                    detail: "/Users/dev/my repo".to_string(),
                },
                MobileOscUpdate {
                    kind: "resume".to_string(),
                    badge: "resume".to_string(),
                    detail: "claude --resume r1".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "done".to_string(),
                    detail: "ready".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "error".to_string(),
                    detail: "failed".to_string(),
                },
                MobileOscUpdate {
                    kind: "status".to_string(),
                    badge: "idle".to_string(),
                    detail: String::new(),
                },
            ]
        );
    }

    #[test]
    fn builds_valid_create_session_rpc_json() {
        let bridge = XqcodeMobileBridge::new();
        let rpc_json = bridge
            .build_create_session_rpc(
                7,
                "Fix mobile FFI".to_string(),
                "/Users/dev/xqc".to_string(),
                true,
                "claude".to_string(),
            )
            .expect("valid create session RPC");

        let envelope: RpcEnvelope = serde_json::from_str(&rpc_json).expect("valid RpcEnvelope");
        assert_eq!(envelope.id, 7);
        match envelope.request {
            DaemonRequest::CreateSession {
                label,
                workspace_path,
                mode,
                agent,
                ..
            } => {
                assert_eq!(label.as_deref(), Some("Fix mobile FFI"));
                assert_eq!(workspace_path, "/Users/dev/xqc");
                assert_eq!(mode, SessionMode::Terminal);
                assert_eq!(agent, AgentKind::Claude);
            }
            other => panic!("unexpected request variant: {other:?}"),
        }

        let gui_json = bridge
            .build_create_session_rpc(
                8,
                "   ".to_string(),
                "/Users/dev/xqc".to_string(),
                false,
                "agy".to_string(),
            )
            .expect("valid GUI create session RPC");
        let gui_env: RpcEnvelope = serde_json::from_str(&gui_json).unwrap();
        assert!(matches!(
            gui_env.request,
            DaemonRequest::CreateSession {
                label: None,
                mode: SessionMode::Gui,
                agent: AgentKind::Agy,
                ..
            }
        ));

        let bad_agent = bridge
            .build_create_session_rpc(
                9,
                "bad".to_string(),
                "/repo".to_string(),
                false,
                "unknown-agent".to_string(),
            )
            .unwrap_err();
        assert!(matches!(bad_agent, MobileFfiError::InvalidAgent { .. }));

        let bad_workspace = bridge
            .build_create_session_rpc(
                10,
                "bad".to_string(),
                "   ".to_string(),
                false,
                "claude".to_string(),
            )
            .unwrap_err();
        assert!(matches!(bad_workspace, MobileFfiError::InvalidInput { .. }));
    }

    #[test]
    fn builds_valid_send_prompt_and_approve_action_rpc_json() {
        let bridge = XqcodeMobileBridge::new();
        let sid = "01950000-0000-7000-8000-000000000099";

        let prompt_json = bridge
            .build_send_prompt_rpc(11, sid.to_string(), "Run full suite".to_string())
            .expect("valid send_prompt RPC");
        let prompt_env: RpcEnvelope = serde_json::from_str(&prompt_json).unwrap();
        assert_eq!(prompt_env.id, 11);
        assert_eq!(
            prompt_env.request,
            DaemonRequest::SendPrompt {
                session_id: Uuid::parse_str(sid).unwrap(),
                prompt: "Run full suite".to_string(),
                attachments: Vec::new(),
            }
        );

        let approve_json = bridge
            .build_approve_action_rpc(12, sid.to_string(), true)
            .expect("valid approve_action RPC");
        let approve_env: RpcEnvelope = serde_json::from_str(&approve_json).unwrap();
        assert_eq!(approve_env.id, 12);
        assert_eq!(
            approve_env.request,
            DaemonRequest::ApproveAction {
                session_id: Uuid::parse_str(sid).unwrap(),
                approved: true,
                note: None,
            }
        );

        let bad_sid = bridge
            .build_send_prompt_rpc(13, "not-a-uuid".to_string(), "hi".to_string())
            .unwrap_err();
        assert!(matches!(bad_sid, MobileFfiError::InvalidSessionId { .. }));

        let bad_approve_sid = bridge
            .build_approve_action_rpc(14, "bad".to_string(), false)
            .unwrap_err();
        assert!(matches!(
            bad_approve_sid,
            MobileFfiError::InvalidSessionId { .. }
        ));
    }

    const FUTURE_EXP: i64 = 4_102_444_800; // 2100-01-01

    fn pairing_uri(host: &str, endpoint: &str, token: &str, exp: i64) -> String {
        format!("xqcode://pair?host={host}&endpoint={endpoint}&token={token}&exp={exp}")
    }

    #[test]
    fn parses_valid_pairing_uri_into_mobile_config() {
        let bridge = XqcodeMobileBridge::new();
        let uri = pairing_uri(
            "studio%20mac",
            "http%3A%2F%2Fstudio.tailnet.ts.net%3A7500%2F",
            "abc123_XYZ-09",
            FUTURE_EXP,
        );
        let cfg = bridge.parse_pairing_uri(uri).expect("valid pairing URI");
        assert_eq!(
            cfg,
            MobilePairingConfig {
                host_name: "studio mac".into(),
                endpoint: "http://studio.tailnet.ts.net:7500".into(),
                token: "abc123_XYZ-09".into(),
                expires_at_unix: FUTURE_EXP,
                redeem_url: "http://studio.tailnet.ts.net:7500/api/v1/pair/redeem".into(),
            }
        );
    }

    #[test]
    fn rejects_malformed_unsafe_and_expired_pairing_uris() {
        let ep = "http%3A%2F%2F127.0.0.1%3A7500";
        let cases = [
            String::new(),
            "https://evil.example/pair?token=x".to_string(),
            "xqcode://pair?".to_string(),
            pairing_uri("h", ep, "tok", FUTURE_EXP) + "&extra=1",
            pairing_uri("h", ep, "tok", FUTURE_EXP) + "&token=again",
            format!("xqcode://pair?host=h&endpoint={ep}&exp={FUTURE_EXP}"),
            pairing_uri("h", ep, "tok%3Bid", FUTURE_EXP),
            pairing_uri("h%26x", ep, "tok", FUTURE_EXP),
            pairing_uri("h", "ftp%3A%2F%2Fhost", "tok", FUTURE_EXP),
            pairing_uri("h", "http%3A%2F%2Fu%40host", "tok", FUTURE_EXP),
            pairing_uri("h", "http%3A%2F%2Fhost%2Fpath", "tok", FUTURE_EXP),
            pairing_uri("h", ep, "tok", 1_000),
            pairing_uri("h", ep, "tok", -5),
            pairing_uri("h", ep, "tok", FUTURE_EXP).replace("exp=", "exp=x"),
            pairing_uri("h;id", ep, "tok", FUTURE_EXP),
            pairing_uri("h", ep, "t%ZZ", FUTURE_EXP),
            pairing_uri("h+x", ep, "tok", FUTURE_EXP),
            pairing_uri("h", ep, "tok", FUTURE_EXP).replace("host=h", "host=h x"),
            format!(
                "xqcode://pair?host=h&endpoint={ep}&token={}&exp={FUTURE_EXP}",
                "a".repeat(600)
            ),
        ];
        for uri in cases {
            let err = parse_pairing_uri_at(&uri, 2_000_000_000).unwrap_err();
            assert!(
                matches!(err, MobileFfiError::InvalidInput { .. }),
                "expected InvalidInput for `{uri}`, got {err:?}"
            );
        }
        // Expiry is evaluated against the supplied clock.
        assert!(parse_pairing_uri_at(&pairing_uri("h", ep, "tok", 100), 99).is_ok());
        assert!(parse_pairing_uri_at(&pairing_uri("h", ep, "tok", 100), 100).is_err());
    }

    #[test]
    fn builds_phase3_rpc_envelopes() {
        let bridge = XqcodeMobileBridge::new();
        let sid = "01950000-0000-7000-8000-000000000042";

        let env: RpcEnvelope = serde_json::from_str(
            &bridge
                .build_redeem_pairing_rpc(1, " tok_1 ".into(), " Pixel 9 ".into(), "android".into())
                .unwrap(),
        )
        .unwrap();
        assert_eq!(env.id, 1);
        assert_eq!(
            env.request,
            DaemonRequest::RedeemPairingTicket {
                token: "tok_1".into(),
                device_name: "Pixel 9".into(),
                platform: "android".into(),
            }
        );
        assert!(
            bridge
                .build_redeem_pairing_rpc(2, "bad token".into(), "x".into(), "ios".into())
                .is_err()
        );
        assert!(
            bridge
                .build_redeem_pairing_rpc(2, "tok".into(), "  ".into(), "ios".into())
                .is_err()
        );

        let env: RpcEnvelope = serde_json::from_str(
            &bridge
                .build_assistant_rpc(3, Some("/repo".into()), Some("claude".into()))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            env.request,
            DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some("/repo".into()),
                agent: Some(AgentKind::Claude),
                model: None,
            }
        );
        let env: RpcEnvelope = serde_json::from_str(
            &bridge
                .build_assistant_rpc(4, Some(" ".into()), Some(String::new()))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            env.request,
            DaemonRequest::GetOrCreateAssistant {
                workspace_path: None,
                agent: None,
                model: None,
            }
        );
        assert!(matches!(
            bridge.build_assistant_rpc(5, None, Some("nope".into())),
            Err(MobileFfiError::InvalidAgent { .. })
        ));

        let env: RpcEnvelope = serde_json::from_str(
            &bridge
                .build_set_party_mode_rpc(6, sid.into(), true)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            env.request,
            DaemonRequest::SetSessionPartyMode {
                session_id: Uuid::parse_str(sid).unwrap(),
                enabled: true,
            }
        );
        assert!(matches!(
            bridge.build_set_party_mode_rpc(7, "x".into(), false),
            Err(MobileFfiError::InvalidSessionId { .. })
        ));

        let env: RpcEnvelope =
            serde_json::from_str(&bridge.build_list_projects_rpc(8).unwrap()).unwrap();
        assert_eq!(env.request, DaemonRequest::ListProjects);

        let env: RpcEnvelope =
            serde_json::from_str(&bridge.build_one_for_all_rpc(9, None).unwrap()).unwrap();
        assert_eq!(env.request, DaemonRequest::GetOneForAllConfig);
        let cfg = OneForAllConfig {
            share_memory: false,
            ..OneForAllConfig::default()
        };
        let env: RpcEnvelope = serde_json::from_str(
            &bridge
                .build_one_for_all_rpc(10, Some(serde_json::to_string(&cfg).unwrap()))
                .unwrap(),
        )
        .unwrap();
        assert_eq!(
            env.request,
            DaemonRequest::SetOneForAllConfig { config: cfg }
        );
        assert!(matches!(
            bridge.build_one_for_all_rpc(11, Some("{not json".into())),
            Err(MobileFfiError::Json { .. })
        ));
    }

    #[test]
    fn normalizes_voice_slop_with_word_boundaries() {
        let bridge = XqcodeMobileBridge::new();
        assert_eq!(
            bridge.normalize_voice_slop_prompt(
                "  ASTRID   swarm it harder\n with Cloud  Code ".into()
            ),
            "Astra'd swarm it harder with Claude Code"
        );
        assert_eq!(
            bridge.normalize_voice_slop_prompt("ask aggy, not shaggy or astrids".into()),
            "ask agy, not shaggy or astrids"
        );
        assert_eq!(bridge.normalize_voice_slop_prompt("   ".into()), "");
        assert_eq!(
            bridge.normalize_voice_slop_prompt("café astrid ☕".into()),
            "café Astra'd ☕"
        );
    }
}
