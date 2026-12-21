use serde_json::Value;
use std::collections::HashSet;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, ChatMessage, ChatRole, HandoffPacket, SessionInfo,
};

const MAX_MISSION_CHARS: usize = 600;
const MAX_SNIPPET_CHARS: usize = 180;
const MAX_PROGRESS_ITEMS: usize = 6;
const MAX_CONSTRAINTS: usize = 6;
const MAX_TOUCHED_FILES: usize = 20;

/// Synthesizes a lossless cross-model [`HandoffPacket`] from a session and its chat history.
pub fn build_handoff_packet(
    session: &SessionInfo,
    messages: &[ChatMessage],
    to_agent: AgentKind,
    target_model: Option<String>,
    reason: Option<String>,
) -> HandoffPacket {
    let user_messages: Vec<&ChatMessage> = messages
        .iter()
        .filter(|m| m.role == ChatRole::User && !m.content.trim().is_empty())
        .collect();

    let mission = user_messages
        .first()
        .map(|m| collapse_and_truncate(&m.content, MAX_MISSION_CHARS))
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            if !session.label.trim().is_empty() {
                collapse_and_truncate(&session.label, MAX_MISSION_CHARS)
            } else {
                format!("Continue task in workspace `{}`", session.workspace_path)
            }
        });

    let constraints_and_walkbacks =
        collect_constraints(session, messages, &user_messages, reason.as_deref());
    let verified_progress = collect_verified_progress(messages);
    let touched_files = collect_touched_files(&session.workspace_path, messages);
    let current_failure_repro = extract_failure_repro(session, messages, reason.as_deref());
    let next_concrete_step = synthesize_next_step(
        session,
        messages,
        &user_messages,
        current_failure_repro.as_deref(),
        reason.as_deref(),
    );

    HandoffPacket {
        from_agent: session.agent,
        to_agent,
        target_model,
        mission,
        constraints_and_walkbacks,
        verified_progress,
        touched_files,
        current_failure_repro,
        next_concrete_step,
    }
}

fn collect_constraints(
    session: &SessionInfo,
    messages: &[ChatMessage],
    user_messages: &[&ChatMessage],
    reason: Option<&str>,
) -> Vec<String> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();

    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty()) {
        push_unique(&mut out, &mut seen, format!("Handoff reason: {r}"));
    }

    if let Some(branch) = session
        .worktree_branch
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        push_unique(&mut out, &mut seen, format!("Worktree branch: {branch}"));
    }

    if let AgentState::Blocked { kind, message, .. } = &session.state {
        let desc = message
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("awaiting resolution");
        push_unique(
            &mut out,
            &mut seen,
            format!(
                "Session state blocked ({kind:?}): {}",
                collapse_and_truncate(desc, MAX_SNIPPET_CHARS)
            ),
        );
    }

    // Follow-up user messages often encode walkbacks, pivots, and constraints.
    for msg in user_messages.iter().skip(1) {
        if out.len() >= MAX_CONSTRAINTS {
            break;
        }
        let snippet = collapse_and_truncate(&msg.content, MAX_SNIPPET_CHARS);
        if !snippet.is_empty() {
            push_unique(
                &mut out,
                &mut seen,
                format!("Follow-up directive: {snippet}"),
            );
        }
    }

    // Also inspect initial user message / system messages for explicit constraint lines.
    for msg in messages {
        if out.len() >= MAX_CONSTRAINTS {
            break;
        }
        if !matches!(msg.role, ChatRole::User | ChatRole::System) {
            continue;
        }
        for line in msg.content.lines() {
            if out.len() >= MAX_CONSTRAINTS {
                break;
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let lower = trimmed.to_ascii_lowercase();
            if lower.contains("do not")
                || lower.contains("don't")
                || lower.contains("must not")
                || lower.contains("never ")
                || lower.contains("constraint")
                || lower.contains("walkback")
                || lower.contains("only edit")
                || lower.contains("strict ownership")
            {
                push_unique(
                    &mut out,
                    &mut seen,
                    collapse_and_truncate(trimmed, MAX_SNIPPET_CHARS),
                );
            }
        }
    }

    out.truncate(MAX_CONSTRAINTS);
    out
}

fn collect_verified_progress(messages: &[ChatMessage]) -> Vec<String> {
    let mut items = Vec::new();
    let mut seen = HashSet::new();

    // Walk chronologically, then keep the most recent entries.
    for msg in messages {
        match msg.role {
            ChatRole::ToolResult => {
                if is_tool_result_error(msg) {
                    continue;
                }
                let tool = msg
                    .tool_name
                    .as_deref()
                    .filter(|s| !s.is_empty())
                    .unwrap_or("tool");
                let summary = collapse_and_truncate(&msg.content, 120);
                let entry = if summary.is_empty() {
                    format!("{tool} completed")
                } else {
                    format!("{tool}: {summary}")
                };
                push_unique(&mut items, &mut seen, entry);
            }
            ChatRole::Assistant => {
                let summary = collapse_and_truncate(&msg.content, 140);
                if !summary.is_empty() && !looks_like_failure_text(&summary) {
                    push_unique(&mut items, &mut seen, format!("Assistant: {summary}"));
                }
            }
            _ => {}
        }
    }

    if items.len() > MAX_PROGRESS_ITEMS {
        items.drain(0..(items.len() - MAX_PROGRESS_ITEMS));
    }
    items
}

fn collect_touched_files(workspace_path: &str, messages: &[ChatMessage]) -> Vec<String> {
    let mut files = Vec::new();
    let mut seen = HashSet::new();

    for msg in messages {
        if files.len() >= MAX_TOUCHED_FILES {
            break;
        }
        // Preserve attached images/files (including on User messages) across handoffs.
        for att in &msg.attachments {
            if files.len() >= MAX_TOUCHED_FILES {
                break;
            }
            if let Some(path) = att
                .local_path
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                maybe_push_file_path(path, workspace_path, &mut files, &mut seen);
            } else if !att.name.trim().is_empty() {
                push_unique(&mut files, &mut seen, att.name.trim().to_string());
            }
        }
        if !matches!(
            msg.role,
            ChatRole::ToolCall | ChatRole::ToolResult | ChatRole::Assistant
        ) {
            continue;
        }

        if let Some(meta) = &msg.metadata {
            extract_paths_from_json(meta, workspace_path, &mut files, &mut seen);
        }
        let trimmed = msg.content.trim();
        if trimmed.starts_with('{')
            && let Ok(val) = serde_json::from_str::<Value>(trimmed)
        {
            extract_paths_from_json(&val, workspace_path, &mut files, &mut seen);
        }
        if matches!(msg.role, ChatRole::ToolCall | ChatRole::ToolResult) {
            extract_paths_from_text(&msg.content, workspace_path, &mut files, &mut seen);
        }
    }

    files.truncate(MAX_TOUCHED_FILES);
    files
}

fn extract_paths_from_json(
    val: &Value,
    workspace: &str,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    match val {
        Value::Object(map) => {
            for (k, v) in map {
                let key_lower = k.to_ascii_lowercase();
                if matches!(
                    key_lower.as_str(),
                    "path" | "file" | "file_path" | "filepath" | "targetfile" | "target_file"
                ) {
                    if let Some(s) = v.as_str() {
                        maybe_push_file_path(s, workspace, out, seen);
                    }
                } else if matches!(key_lower.as_str(), "files" | "paths" | "changes") {
                    extract_paths_from_json(v, workspace, out, seen);
                } else if key_lower == "command"
                    && let Some(cmd) = v.as_str()
                {
                    extract_paths_from_text(cmd, workspace, out, seen);
                } else {
                    extract_paths_from_json(v, workspace, out, seen);
                }
            }
        }
        Value::Array(arr) => {
            for item in arr {
                extract_paths_from_json(item, workspace, out, seen);
            }
        }
        Value::String(s) if looks_like_file_path(s.trim()) => {
            maybe_push_file_path(s, workspace, out, seen);
        }
        _ => {}
    }
}

fn extract_paths_from_text(
    text: &str,
    workspace: &str,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    for raw_tok in text.split_whitespace() {
        let tok = raw_tok.trim_matches(|c: char| {
            matches!(
                c,
                '"' | '\'' | '`' | ',' | ';' | '(' | ')' | '[' | ']' | '{' | '}' | ':'
            )
        });
        if looks_like_file_path(tok) {
            maybe_push_file_path(tok, workspace, out, seen);
        }
    }
}

fn looks_like_file_path(tok: &str) -> bool {
    if tok.is_empty()
        || tok.len() > 200
        || tok.starts_with('-')
        || tok.starts_with("http://")
        || tok.starts_with("https://")
        || tok.starts_with("file://")
    {
        return false;
    }
    let has_slash = tok.contains('/') && !tok.ends_with('/') && !tok.starts_with("//");
    let has_known_ext = [
        ".rs", ".toml", ".ts", ".tsx", ".js", ".jsx", ".py", ".go", ".json", ".md", ".yaml",
        ".yml", ".sql", ".sh", ".html", ".css",
    ]
    .iter()
    .any(|ext| tok.ends_with(ext));

    (has_slash && (has_known_ext || tok.contains('.'))) || has_known_ext
}

fn maybe_push_file_path(
    raw: &str,
    workspace: &str,
    out: &mut Vec<String>,
    seen: &mut HashSet<String>,
) {
    if out.len() >= MAX_TOUCHED_FILES {
        return;
    }
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.starts_with("http") {
        return;
    }
    let ws = workspace.trim_end_matches('/');
    let normalized = if !ws.is_empty()
        && let Some(stripped) = trimmed.strip_prefix(ws)
    {
        stripped.trim_start_matches('/')
    } else {
        trimmed
    };
    if !normalized.is_empty() {
        push_unique(out, seen, normalized.to_string());
    }
}

fn extract_failure_repro(
    session: &SessionInfo,
    messages: &[ChatMessage],
    reason: Option<&str>,
) -> Option<String> {
    // Check latest failing tool or system error in messages.
    for (idx, msg) in messages.iter().enumerate().rev() {
        if msg.role == ChatRole::ToolResult && is_tool_result_error(msg) {
            let err_text = collapse_and_truncate(&msg.content, MAX_SNIPPET_CHARS);
            let tool = msg.tool_name.as_deref().unwrap_or("tool");
            // Look backwards for matching ToolCall command/args to build a true repro string.
            let call_ctx = messages[..idx]
                .iter()
                .rev()
                .find(|m| m.role == ChatRole::ToolCall)
                .map(|call| format_tool_call_brief(call, tool));
            return Some(match call_ctx {
                Some(ctx) => format!("{ctx} -> {err_text}"),
                None => format!("{tool}: {err_text}"),
            });
        }
        if msg.role == ChatRole::System && looks_like_failure_text(&msg.content) {
            return Some(collapse_and_truncate(&msg.content, MAX_SNIPPET_CHARS));
        }
    }

    match &session.state {
        AgentState::Error { message } if !message.trim().is_empty() => {
            return Some(collapse_and_truncate(message, MAX_SNIPPET_CHARS));
        }
        AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            message,
            ..
        } => {
            return Some(
                message
                    .as_deref()
                    .map(|m| collapse_and_truncate(m, MAX_SNIPPET_CHARS))
                    .unwrap_or_else(|| "Quota / rate limit reached (429)".to_string()),
            );
        }
        AgentState::Blocked {
            message: Some(message),
            ..
        } if !message.trim().is_empty() => {
            return Some(collapse_and_truncate(message, MAX_SNIPPET_CHARS));
        }
        _ => {}
    }

    if let Some(r) = reason.map(str::trim).filter(|s| !s.is_empty())
        && looks_like_failure_text(r)
    {
        return Some(collapse_and_truncate(r, MAX_SNIPPET_CHARS));
    }

    None
}

fn format_tool_call_brief(call: &ChatMessage, fallback_name: &str) -> String {
    let name = call.tool_name.as_deref().unwrap_or(fallback_name);
    if let Some(cmd) = call
        .metadata
        .as_ref()
        .and_then(|m| m.get("command").and_then(|v| v.as_str()))
    {
        return format!("{name} `{}`", collapse_and_truncate(cmd, 80));
    }
    if call.content.trim().starts_with('{')
        && let Ok(val) = serde_json::from_str::<Value>(&call.content)
        && let Some(cmd) = val.get("command").and_then(|v| v.as_str())
    {
        return format!("{name} `{}`", collapse_and_truncate(cmd, 80));
    }
    let snippet = collapse_and_truncate(&call.content, 80);
    if snippet.is_empty() {
        name.to_string()
    } else {
        format!("{name} ({snippet})")
    }
}

fn synthesize_next_step(
    session: &SessionInfo,
    messages: &[ChatMessage],
    user_messages: &[&ChatMessage],
    repro: Option<&str>,
    reason: Option<&str>,
) -> String {
    // If the very last substantive message is a user prompt, prioritize fulfilling it.
    if let Some(last_msg) = messages.last()
        && last_msg.role == ChatRole::User
        && user_messages.len() > 1
    {
        let snippet = collapse_and_truncate(&last_msg.content, 160);
        return format!("Fulfill the latest user directive: {snippet}");
    }

    let is_quota_handoff = matches!(
        session.state,
        AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            ..
        }
    ) || reason.is_some_and(|r| {
        let lower = r.to_ascii_lowercase();
        lower.contains("429") || lower.contains("quota") || lower.contains("rate limit")
    });

    if is_quota_handoff {
        return "Resume the mission on the target agent/model from the current workspace state, verify recent changes, and complete remaining tasks.".to_string();
    }

    if let Some(err) = repro {
        return format!(
            "Investigate and fix the current failure ({}), verify checks pass, and finish the mission.",
            collapse_and_truncate(err, 120)
        );
    }

    match &session.state {
        AgentState::Blocked {
            kind: BlockedKind::Permission,
            message,
            ..
        } => {
            let msg = message
                .as_deref()
                .map(|m| collapse_and_truncate(m, 100))
                .unwrap_or_else(|| "pending permission".to_string());
            format!(
                "Resolve the blocked permission ({msg}), proceed safely within the workspace, and complete the mission."
            )
        }
        AgentState::Done { .. } => {
            "Review the workspace changes against the mission requirements and run final verification tests."
                .to_string()
        }
        _ => "Inspect touched files and verified progress in the workspace, then execute the next remaining step of the mission."
            .to_string(),
    }
}

fn is_tool_result_error(msg: &ChatMessage) -> bool {
    if let Some(is_err) = msg
        .metadata
        .as_ref()
        .and_then(|m| m.get("is_error"))
        .and_then(|v| v.as_bool())
    {
        return is_err;
    }
    looks_like_failure_text(&msg.content)
}

fn looks_like_failure_text(text: &str) -> bool {
    let lower = text.to_ascii_lowercase();
    lower.contains("error[")
        || lower.contains("error:")
        || lower.contains("failed")
        || lower.contains("panic")
        || lower.contains("429")
        || lower.contains("529")
        || lower.contains("rate limit")
        || lower.contains("resource_exhausted")
        || lower.contains("exit code")
}

fn collapse_and_truncate(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    truncate_chars(&collapsed, max_chars)
}

fn truncate_chars(s: &str, max_chars: usize) -> String {
    let trimmed = s.trim();
    for (count, (idx, _)) in trimmed.char_indices().enumerate() {
        if count == max_chars {
            let prefix = trimmed[..idx].trim_end();
            return format!("{prefix}...");
        }
    }
    trimmed.to_string()
}

fn push_unique(out: &mut Vec<String>, seen: &mut HashSet<String>, item: String) {
    if seen.insert(item.clone()) {
        out.push(item);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;
    use serde_json::json;
    use xqcode_proto::{
        KnowledgeMode, QuotaPolicy, SessionMode, SessionRole, UsageTelemetry, new_id,
    };

    fn sample_session(agent: AgentKind, state: AgentState) -> SessionInfo {
        let now = Utc::now();
        SessionInfo {
            id: new_id(),
            label: "Fix auth token refresh".into(),
            workspace_path: "/repo".into(),
            host: "local".into(),
            mode: SessionMode::Gui,
            agent,
            model: Some("claude-sonnet-4".into()),
            state,
            parent_id: None,
            children: vec![],
            die_with_parent: false,
            role: SessionRole::Standard,
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            worktree_branch: Some("feat/auth-fix".into()),
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some("/repo".into()),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        }
    }

    fn msg(
        session_id: xqcode_proto::SessionId,
        role: ChatRole,
        content: &str,
        tool_name: Option<&str>,
        metadata: Option<Value>,
    ) -> ChatMessage {
        ChatMessage {
            id: new_id(),
            session_id,
            role,
            content: content.into(),
            tool_name: tool_name.map(ToString::to_string),
            attachments: Vec::new(),
            metadata,
            created_at: Utc::now(),
        }
    }

    #[test]
    fn builds_lossless_handoff_packet_with_progress_files_repro_and_next_step() {
        let session = sample_session(
            AgentKind::Claude,
            AgentState::Error {
                message: "cargo test failed".into(),
            },
        );
        let sid = session.id;
        let messages = vec![
            msg(
                sid,
                ChatRole::User,
                "Fix token refresh bug and do not modify public RPC schemas.",
                None,
                None,
            ),
            msg(
                sid,
                ChatRole::ToolCall,
                r#"{"path":"/repo/src/auth.rs"}"#,
                Some("edit_file"),
                Some(json!({"path": "/repo/src/auth.rs"})),
            ),
            msg(
                sid,
                ChatRole::ToolResult,
                "Updated refresh logic in src/auth.rs",
                Some("edit_file"),
                Some(json!({"is_error": false})),
            ),
            msg(
                sid,
                ChatRole::ToolCall,
                r#"{"command":"cargo test -p auth"}"#,
                Some("bash"),
                Some(json!({"command": "cargo test -p auth"})),
            ),
            msg(
                sid,
                ChatRole::ToolResult,
                "error[E0308]: mismatched types in src/auth_test.rs",
                Some("bash"),
                Some(json!({"is_error": true})),
            ),
        ];

        let pkt = build_handoff_packet(
            &session,
            &messages,
            AgentKind::Codex,
            Some("o3".into()),
            Some("stalled on compile error".into()),
        );

        assert_eq!(pkt.from_agent, AgentKind::Claude);
        assert_eq!(pkt.to_agent, AgentKind::Codex);
        assert_eq!(pkt.target_model.as_deref(), Some("o3"));
        assert!(pkt.mission.contains("Fix token refresh bug"));
        assert!(
            pkt.constraints_and_walkbacks
                .iter()
                .any(|c| c.contains("stalled on compile error"))
        );
        assert!(
            pkt.constraints_and_walkbacks
                .iter()
                .any(|c| c.contains("feat/auth-fix"))
        );
        assert!(
            pkt.verified_progress
                .iter()
                .any(|p| p.contains("edit_file: Updated refresh logic"))
        );
        assert!(pkt.touched_files.contains(&"src/auth.rs".to_string()));
        assert!(pkt.touched_files.contains(&"src/auth_test.rs".to_string()));
        let repro = pkt.current_failure_repro.as_deref().unwrap();
        assert!(repro.contains("cargo test -p auth"));
        assert!(repro.contains("error[E0308]"));
        assert!(pkt.next_concrete_step.contains("Investigate and fix"));

        let md = pkt.render_markdown();
        assert!(md.contains("`claude` -> `codex` (`o3`)"));
    }

    #[test]
    fn handles_quota_limit_handoff_cleanly() {
        let session = sample_session(
            AgentKind::Agy,
            AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                message: Some("429 RESOURCE_EXHAUSTED".into()),
                resume_at: None,
            },
        );
        let sid = session.id;
        let messages = vec![msg(sid, ChatRole::User, "Implement OAuth flow", None, None)];
        let pkt = build_handoff_packet(
            &session,
            &messages,
            AgentKind::Claude,
            None,
            Some("Failover on 429 quota limit".into()),
        );
        assert_eq!(pkt.from_agent, AgentKind::Agy);
        assert_eq!(pkt.to_agent, AgentKind::Claude);
        assert_eq!(
            pkt.current_failure_repro.as_deref(),
            Some("429 RESOURCE_EXHAUSTED")
        );
        assert!(pkt.next_concrete_step.contains("Resume the mission"));
    }

    #[test]
    fn retains_user_message_attachments_in_handoff_touched_files() {
        let session = sample_session(AgentKind::Claude, AgentState::Idle);
        let sid = session.id;
        let mut user_msg = msg(
            sid,
            ChatRole::User,
            "Inspect the attached screenshot and spec",
            None,
            None,
        );
        user_msg.attachments = vec![
            xqcode_proto::ChatAttachment {
                id: new_id(),
                name: "screen.png".into(),
                kind: xqcode_proto::AttachmentKind::Image,
                mime_type: "image/png".into(),
                size_bytes: 128,
                sha256: "abc".into(),
                local_path: Some("/repo/uploads/screen.png".into()),
                preview_url: None,
            },
            xqcode_proto::ChatAttachment {
                id: new_id(),
                name: "inline.txt".into(),
                kind: xqcode_proto::AttachmentKind::File,
                mime_type: "text/plain".into(),
                size_bytes: 16,
                sha256: "def".into(),
                local_path: None,
                preview_url: None,
            },
        ];

        let pkt = build_handoff_packet(&session, &[user_msg], AgentKind::Codex, None, None);
        assert!(
            pkt.touched_files
                .contains(&"uploads/screen.png".to_string())
        );
        assert!(pkt.touched_files.contains(&"inline.txt".to_string()));
    }
}
