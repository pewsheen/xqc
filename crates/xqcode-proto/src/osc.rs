use crate::session::{AgentState, BlockedKind};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Structured event parsed from a raw PTY byte stream.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum OscEvent {
    /// OSC 7501 — Program Status Protocol (idle, working, blocked, done, error).
    ProgramStatus(AgentState),
    /// OSC 7577 — Program Resume Protocol (signed resume command + metadata).
    ProgramResume(Osc7577Resume),
    /// OSC 7 — Shell working directory change.
    CwdChanged(String),
    /// OSC 0 / OSC 2 — Terminal window/tab title change (used by agy, claude, codex, zsh, etc.).
    TitleChanged(String),
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Osc7577Resume {
    pub command: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

const MAX_OSC_BUF: usize = 16 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ParserState {
    Normal,
    Esc,
    Osc,
    OscEsc,
}

/// Incremental, allocation-light streaming OSC parser supporting arbitrary chunk boundaries.
/// Handles both BEL (`\x07`) and ST (`\x1b\\`) terminators.
#[derive(Debug, Clone)]
pub struct OscStreamParser {
    state: ParserState,
    buf: Vec<u8>,
}

impl Default for OscStreamParser {
    fn default() -> Self {
        Self::new()
    }
}

impl OscStreamParser {
    pub fn new() -> Self {
        Self {
            state: ParserState::Normal,
            buf: Vec::with_capacity(256),
        }
    }

    /// Feed raw bytes from a PTY and return all complete OSC 7501/7577/7 events detected.
    pub fn feed(&mut self, input: &[u8]) -> Vec<OscEvent> {
        let mut events = Vec::new();
        for &b in input {
            match self.state {
                ParserState::Normal => {
                    if b == 0x1b {
                        self.state = ParserState::Esc;
                    }
                }
                ParserState::Esc => {
                    if b == b']' {
                        self.buf.clear();
                        self.state = ParserState::Osc;
                    } else if b == 0x1b {
                        self.state = ParserState::Esc;
                    } else {
                        self.state = ParserState::Normal;
                    }
                }
                ParserState::Osc => {
                    if b == 0x07 {
                        if let Some(ev) = parse_osc_payload(&self.buf) {
                            events.push(ev);
                        }
                        self.buf.clear();
                        self.state = ParserState::Normal;
                    } else if b == 0x1b {
                        self.state = ParserState::OscEsc;
                    } else if self.buf.len() < MAX_OSC_BUF {
                        self.buf.push(b);
                    } else {
                        // Oversized/unterminated OSC sequence; reset safely.
                        self.buf.clear();
                        self.state = ParserState::Normal;
                    }
                }
                ParserState::OscEsc => {
                    if b == b'\\' {
                        if let Some(ev) = parse_osc_payload(&self.buf) {
                            events.push(ev);
                        }
                        self.buf.clear();
                        self.state = ParserState::Normal;
                    } else if b == b']' {
                        // A new OSC sequence started before the previous one ended.
                        self.buf.clear();
                        self.state = ParserState::Osc;
                    } else {
                        self.buf.clear();
                        self.state = ParserState::Normal;
                    }
                }
            }
        }
        events
    }
}

/// Format an OSC 7501 status escape sequence (for hooks / tests / child shells).
pub fn encode_osc_7501(state: &AgentState) -> String {
    match state {
        AgentState::Idle => "\x1b]7501;state=idle\x07".to_string(),
        AgentState::Working { progress, message } => {
            let mut parts = vec!["state=working".to_string()];
            if let Some(p) = progress {
                parts.push(format!("progress={}", p.min(&100)));
            }
            if let Some(m) = message {
                parts.push(format!("msg={}", sanitize_value(m)));
            }
            format!("\x1b]7501;{}\x07", parts.join(";"))
        }
        AgentState::Blocked { kind, message, .. } => {
            let kind_str = match kind {
                BlockedKind::Permission => "permission",
                BlockedKind::Question => "question",
                BlockedKind::Auth => "auth",
                BlockedKind::QuotaLimit => "quota_limit",
                BlockedKind::Other(s) => s.as_str(),
            };
            let mut parts = vec!["state=blocked".to_string(), format!("kind={kind_str}")];
            if let Some(m) = message {
                parts.push(format!("msg={}", sanitize_value(m)));
            }
            format!("\x1b]7501;{}\x07", parts.join(";"))
        }
        AgentState::Done { summary } => {
            let mut parts = vec!["state=done".to_string()];
            if let Some(s) = summary {
                parts.push(format!("msg={}", sanitize_value(s)));
            }
            format!("\x1b]7501;{}\x07", parts.join(";"))
        }
        AgentState::Error { message } => {
            format!("\x1b]7501;state=error;msg={}\x07", sanitize_value(message))
        }
    }
}

fn sanitize_value(v: &str) -> String {
    v.replace(['\x07', '\x1b', ';', '\n', '\r'], " ")
}

fn parse_osc_payload(bytes: &[u8]) -> Option<OscEvent> {
    let text = std::str::from_utf8(bytes).ok()?;
    let (code, rest) = text.split_once(';')?;
    match code {
        "7501" => parse_osc_7501(rest).map(OscEvent::ProgramStatus),
        "7577" => parse_osc_7577(rest).map(OscEvent::ProgramResume),
        "7" => parse_osc_7(rest).map(OscEvent::CwdChanged),
        "0" | "2" => {
            let trimmed = rest.trim();
            if trimmed.is_empty() {
                None
            } else {
                Some(OscEvent::TitleChanged(trimmed.to_string()))
            }
        }
        _ => None,
    }
}

fn parse_kv_params(rest: &str) -> HashMap<String, String> {
    let mut map = HashMap::new();
    for segment in rest.split(';') {
        let seg = segment.trim();
        if seg.is_empty() {
            continue;
        }
        if let Some((k, v)) = seg.split_once('=') {
            map.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
        } else if !map.contains_key("state") {
            // Support bare shorthand e.g. `OSC 7501;working` or `OSC 7501;done`
            map.insert("state".to_string(), seg.to_ascii_lowercase());
        }
    }
    map
}

fn parse_osc_7501(rest: &str) -> Option<AgentState> {
    let trimmed = rest.trim();
    if trimmed.is_empty() || trimmed == "?" {
        return None;
    }

    // Also accept JSON payloads inside OSC 7501 if an adapter emits JSON.
    if trimmed.starts_with('{')
        && let Ok(val) = serde_json::from_str::<serde_json::Value>(trimmed)
    {
        let state = val.get("state")?.as_str()?.to_ascii_lowercase();
        let msg = val
            .get("msg")
            .or_else(|| val.get("message"))
            .and_then(|v| v.as_str())
            .map(ToString::to_string);
        let progress = val
            .get("progress")
            .and_then(|v| v.as_u64())
            .map(|p| p.min(100) as u8);
        let kind = val
            .get("kind")
            .and_then(|v| v.as_str())
            .map(|s| s.to_ascii_lowercase());
        return build_agent_state(&state, progress, kind.as_deref(), msg);
    }

    let kv = parse_kv_params(trimmed);
    let state = kv.get("state")?.to_ascii_lowercase();
    let progress = kv
        .get("progress")
        .and_then(|s| s.parse::<u8>().ok())
        .map(|p| p.min(100));
    let msg = kv
        .get("msg")
        .or_else(|| kv.get("message"))
        .cloned()
        .filter(|s| !s.is_empty());
    let kind = kv.get("kind").map(|s| s.to_ascii_lowercase());

    build_agent_state(&state, progress, kind.as_deref(), msg)
}

fn build_agent_state(
    state: &str,
    progress: Option<u8>,
    kind: Option<&str>,
    msg: Option<String>,
) -> Option<AgentState> {
    match state {
        "idle" | "ready" => Some(AgentState::Idle),
        "working" | "running" | "busy" => Some(AgentState::Working {
            progress,
            message: msg,
        }),
        "blocked" | "waiting" => {
            let blocked_kind = match kind.unwrap_or("permission") {
                "permission" => BlockedKind::Permission,
                "question" | "input" => BlockedKind::Question,
                "auth" | "login" => BlockedKind::Auth,
                "quota" | "quota_limit" | "rate_limit" => BlockedKind::QuotaLimit,
                other => BlockedKind::Other(other.to_string()),
            };
            Some(AgentState::Blocked {
                kind: blocked_kind,
                message: msg,
                resume_at: None,
            })
        }
        "done" | "complete" | "completed" => Some(AgentState::Done { summary: msg }),
        "error" | "failed" => Some(AgentState::Error {
            message: msg.unwrap_or_else(|| "unknown error".to_string()),
        }),
        _ => None,
    }
}

fn parse_osc_7577(rest: &str) -> Option<Osc7577Resume> {
    let trimmed = rest.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.starts_with('{')
        && let Ok(r) = serde_json::from_str::<Osc7577Resume>(trimmed)
        && !r.command.trim().is_empty()
    {
        return Some(r);
    }
    let kv = parse_kv_params(trimmed);
    let command = kv
        .get("cmd")
        .or_else(|| kv.get("command"))
        .cloned()
        .filter(|s| !s.trim().is_empty())?;
    let cwd = kv.get("cwd").cloned().filter(|s| !s.is_empty());
    let pid = kv.get("pid").and_then(|s| s.parse::<u32>().ok());
    let token = kv.get("token").cloned().filter(|s| !s.is_empty());
    Some(Osc7577Resume {
        command,
        cwd,
        pid,
        token,
    })
}

fn parse_osc_7(rest: &str) -> Option<String> {
    let trimmed = rest.trim();
    if let Some(after_scheme) = trimmed.strip_prefix("file://") {
        let idx = after_scheme.find('/')?;
        let path = &after_scheme[idx..];
        if !path.is_empty() {
            return Some(percent_decode(path));
        }
    }
    None
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    #[test]
    fn parses_osc_7501_all_states_and_terminators() {
        let mut parser = OscStreamParser::new();
        let stream = concat!(
            "normal terminal text",
            "\x1b]7501;state=working;progress=42;msg=compiling\x07",
            "more output",
            "\x1b]7501;state=blocked;kind=permission;msg=Allow cargo test?\x1b\\",
            "\x1b]7501;done\x07",
            "\x1b]7501;state=error;msg=build failed\x07",
            "\x1b]7501;state=idle\x1b\\",
        );
        let events = parser.feed(stream.as_bytes());
        assert_eq!(
            events,
            vec![
                OscEvent::ProgramStatus(AgentState::Working {
                    progress: Some(42),
                    message: Some("compiling".into()),
                }),
                OscEvent::ProgramStatus(AgentState::Blocked {
                    kind: BlockedKind::Permission,
                    message: Some("Allow cargo test?".into()),
                    resume_at: None,
                }),
                OscEvent::ProgramStatus(AgentState::Done { summary: None }),
                OscEvent::ProgramStatus(AgentState::Error {
                    message: "build failed".into(),
                }),
                OscEvent::ProgramStatus(AgentState::Idle),
            ]
        );
    }

    #[test]
    fn parses_osc_7577_and_osc_7() {
        let mut parser = OscStreamParser::new();
        let stream = concat!(
            "\x1b]7;file://macbook.local/Users/dev/my%20repo\x07",
            "\x1b]7577;cmd=claude --resume abc123;cwd=/Users/dev/my repo;pid=999;token=sig_xyz\x1b\\",
        );
        let events = parser.feed(stream.as_bytes());
        assert_eq!(
            events,
            vec![
                OscEvent::CwdChanged("/Users/dev/my repo".into()),
                OscEvent::ProgramResume(Osc7577Resume {
                    command: "claude --resume abc123".into(),
                    cwd: Some("/Users/dev/my repo".into()),
                    pid: Some(999),
                    token: Some("sig_xyz".into()),
                }),
            ]
        );
    }

    #[test]
    fn parses_osc_0_and_osc_2_window_titles() {
        let stream = concat!(
            "prefix output",
            "\x1b]0;✳ agy: refactor\x07",
            "middle text",
            "\x1b]2;Claude Code\x1b\\",
            "\x1b]0;   \x07",
            "suffix",
        );
        let expected = vec![
            OscEvent::TitleChanged("✳ agy: refactor".into()),
            OscEvent::TitleChanged("Claude Code".into()),
        ];

        let mut whole = OscStreamParser::new();
        assert_eq!(whole.feed(stream.as_bytes()), expected);

        let mut byte_by_byte = OscStreamParser::new();
        let mut chunked_events = Vec::new();
        for b in stream.as_bytes() {
            chunked_events.extend(byte_by_byte.feed(&[*b]));
        }
        assert_eq!(chunked_events, expected);
    }

    #[test]
    fn roundtrip_encode_osc_7501() {
        let states = vec![
            AgentState::Idle,
            AgentState::Working {
                progress: Some(75),
                message: Some("cooking".into()),
            },
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: Some("429 retry in 30s".into()),
                resume_at: None,
            },
            AgentState::Done {
                summary: Some("all green".into()),
            },
            AgentState::Error {
                message: "crash".into(),
            },
        ];
        for s in states {
            let encoded = encode_osc_7501(&s);
            let mut p = OscStreamParser::new();
            assert_eq!(p.feed(encoded.as_bytes()), vec![OscEvent::ProgramStatus(s)]);
        }
    }

    proptest! {
        #[test]
        fn chunk_boundary_invariance(
            data in prop::collection::vec(any::<u8>(), 0..512),
            chunk_size in 1usize..32usize,
        ) {
            let mut whole = OscStreamParser::new();
            let expected = whole.feed(&data);

            let mut chunked = OscStreamParser::new();
            let mut actual = Vec::new();
            for chunk in data.chunks(chunk_size) {
                actual.extend(chunked.feed(chunk));
            }
            prop_assert_eq!(expected, actual);
        }

        #[test]
        fn interleaved_valid_osc_survives_arbitrary_splitting(
            prefix in prop::collection::vec(any::<u8>(), 0..64),
            suffix in prop::collection::vec(any::<u8>(), 0..64),
            progress in 0u8..=100u8,
            split_idx in 0usize..128usize,
        ) {
            let mut stream = Vec::new();
            // Ensure prefix doesn't end with an unclosed ESC or OSC sequence
            stream.extend(prefix.into_iter().filter(|&b| b != 0x1b && b != 0x07));
            let osc = format!("\x1b]7501;state=working;progress={progress}\x07");
            stream.extend_from_slice(osc.as_bytes());
            stream.extend(suffix.into_iter().filter(|&b| b != 0x1b && b != 0x07));

            let cut = split_idx.min(stream.len());
            let mut p = OscStreamParser::new();
            let mut evs = p.feed(&stream[..cut]);
            evs.extend(p.feed(&stream[cut..]));
            prop_assert_eq!(
                evs,
                vec![OscEvent::ProgramStatus(AgentState::Working {
                    progress: Some(progress),
                    message: None,
                })]
            );
        }
    }
}
