pub mod acp_client;
pub mod agy;
pub mod claude;
pub mod codex;
mod common;
pub mod discovery;
pub mod handoff;
pub mod mock;
pub mod opencode;
pub mod pi;

pub use acp_client::{parse_acp_session_update, run_acp_turn, run_acp_turn_interactive};
pub use agy::{AgyAdapter, parse_agy_output_line};
pub use claude::{ClaudeAdapter, parse_claude_ndjson_line};
pub use codex::{CodexAdapter, parse_codex_ndjson_line};
pub use discovery::{
    discover_providers_fast, discover_providers_live, discover_providers_with_versions,
    find_binary_in_path,
};
pub use handoff::build_handoff_packet;
pub use mock::MockAdapter;
pub use opencode::OpenCodeAdapter;
pub use pi::{PiAdapter, parse_pi_rpc_line};

use async_trait::async_trait;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::mpsc::UnboundedSender;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, ChatAttachment, InteractionOption, InteractionReply,
    PendingInteraction, PlanStep, ProviderStatus, SessionId, UsageTelemetry,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdapterRunRequest {
    pub session_id: SessionId,
    pub workspace_path: String,
    pub prompt: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_token: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<ChatAttachment>,
    #[serde(default)]
    pub extra_env: Vec<(String, String)>,
}

/// Per-turn bidirectional bridge allowing adapters (ACP, Pi RPC, Mock) to pause a tool call,
/// surface structured choices to the user, and await the reply to send back over stdin.
#[derive(Debug, Clone)]
pub struct InteractionBroker {
    session_id: SessionId,
    events_tx: UnboundedSender<AgentEvent>,
    pending: Arc<std::sync::Mutex<HashMap<String, tokio::sync::oneshot::Sender<InteractionReply>>>>,
}

impl InteractionBroker {
    pub fn new(session_id: SessionId, events_tx: UnboundedSender<AgentEvent>) -> Self {
        Self {
            session_id,
            events_tx,
            pending: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    pub async fn request(
        &self,
        request_id: String,
        prompt: String,
        detail: Option<String>,
        options: Vec<InteractionOption>,
        allow_free_text: bool,
        kind: BlockedKind,
    ) -> Option<InteractionReply> {
        let (reply_tx, reply_rx) = tokio::sync::oneshot::channel();
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(request_id.clone(), reply_tx);
        }
        let interaction = PendingInteraction {
            request_id: request_id.clone(),
            session_id: self.session_id,
            prompt,
            detail,
            options,
            allow_free_text,
            kind,
        };
        if self
            .events_tx
            .send(AgentEvent::InteractionRequested { interaction })
            .is_err()
        {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(&request_id);
            return None;
        }
        let reply = reply_rx.await.ok();
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.remove(&request_id);
        reply
    }

    pub fn respond(&self, request_id: &str, reply: InteractionReply) -> bool {
        let tx = {
            let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(request_id)
        };
        if let Some(tx) = tx {
            tx.send(reply).is_ok()
        } else {
            false
        }
    }

    pub fn cancel_all(&self) {
        let mut guard = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        guard.clear();
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum AgentEvent {
    TextDelta(String),
    ThoughtDelta(String),
    ToolCall {
        name: String,
        args: serde_json::Value,
    },
    ToolResult {
        name: String,
        output: String,
        is_error: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        duration_ms: Option<u64>,
    },
    PlanUpdated {
        steps: Vec<PlanStep>,
    },
    InteractionRequested {
        interaction: PendingInteraction,
    },
    Usage(UsageTelemetry),
    StateChanged(AgentState),
    RateLimitHit {
        message: String,
        retry_after_secs: Option<f64>,
    },
    SessionToken(String),
    Completed {
        summary: Option<String>,
    },
    Failed(String),
}

#[async_trait]
pub trait AgentAdapter: Send + Sync {
    fn kind(&self) -> AgentKind;
    fn binary_name(&self) -> &'static str;
    fn interactive_command(&self, workspace: &str, model: Option<&str>) -> Vec<String>;
    async fn run_turn(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
    ) -> anyhow::Result<()>;
    async fn run_turn_interactive(
        &self,
        req: AdapterRunRequest,
        tx: UnboundedSender<AgentEvent>,
        _interaction_broker: Option<Arc<InteractionBroker>>,
    ) -> anyhow::Result<()> {
        self.run_turn(req, tx).await
    }
}

/// Registry holding all 5 equal first-class coding harnesses (`Agy`, `Claude`, `Codex`, `Pi`,
/// `OpenCode`) plus `Mock`.
#[derive(Clone)]
pub struct AdapterRegistry {
    adapters: HashMap<AgentKind, Arc<dyn AgentAdapter>>,
}

impl Default for AdapterRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl AdapterRegistry {
    pub fn new() -> Self {
        let mut adapters: HashMap<AgentKind, Arc<dyn AgentAdapter>> = HashMap::new();
        let all: [Arc<dyn AgentAdapter>; 6] = [
            Arc::new(AgyAdapter::new()),
            Arc::new(ClaudeAdapter::new()),
            Arc::new(CodexAdapter::new()),
            Arc::new(PiAdapter::new()),
            Arc::new(OpenCodeAdapter::new()),
            Arc::new(MockAdapter::new()),
        ];
        for adapter in all {
            adapters.insert(adapter.kind(), adapter);
        }
        Self { adapters }
    }

    pub fn get(&self, kind: AgentKind) -> Option<Arc<dyn AgentAdapter>> {
        self.adapters.get(&kind).cloned()
    }

    pub fn discover_providers(&self) -> Vec<ProviderStatus> {
        discovery::discover_providers_fast()
    }

    pub async fn discover_providers_with_versions(&self) -> Vec<ProviderStatus> {
        discovery::discover_providers_with_versions().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    use tokio::sync::mpsc::unbounded_channel;
    use xqcode_proto::new_id;

    fn drain(rx: &mut tokio::sync::mpsc::UnboundedReceiver<AgentEvent>) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev);
        }
        out
    }

    #[test]
    fn registry_contains_all_five_coding_harnesses_plus_mock() {
        let reg = AdapterRegistry::new();
        for kind in [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
            AgentKind::Mock,
        ] {
            let adapter = reg.get(kind).expect("adapter should be registered");
            assert_eq!(adapter.kind(), kind);
            assert_eq!(adapter.binary_name(), kind.as_str());
            let cmd = adapter.interactive_command("/tmp", None);
            assert_eq!(cmd.first().map(String::as_str), Some(kind.as_str()));
        }
        assert!(reg.get(AgentKind::Shell).is_none());

        let providers = reg.discover_providers();
        assert_eq!(providers.len(), 5);
    }

    #[cfg(unix)]
    fn write_exec_script(dir: &std::path::Path, name: &str, body: &str) -> String {
        let p = dir.join(name);
        fs::write(&p, body).unwrap();
        fs::set_permissions(&p, fs::Permissions::from_mode(0o755)).unwrap();
        p.display().to_string()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_codex_agy_and_pi_adapters_stream_end_to_end_via_fake_binaries() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().display().to_string();

        // 1. Fake Claude
        let claude_bin = write_exec_script(
            dir.path(),
            "fake-claude",
            r#"#!/bin/sh
echo '{"type":"system","subtype":"init","session_id":"c_tok_1"}'
echo '{"type":"assistant","message":{"role":"assistant","content":[{"type":"thinking","thinking":"step 1"},{"type":"text","text":"hello from claude"}]}}'
echo '{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"c_tok_1","total_cost_usd":0.01,"usage":{"input_tokens":10,"output_tokens":5}}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        ClaudeAdapter::with_binary(&claude_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::SessionToken("c_tok_1".into())));
        assert!(evs.contains(&AgentEvent::ThoughtDelta("step 1".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("hello from claude".into())));
        assert!(evs.contains(&AgentEvent::Completed {
            summary: Some("done".into())
        }));

        // 2. Fake Codex
        let codex_bin = write_exec_script(
            dir.path(),
            "fake-codex",
            r#"#!/bin/sh
echo '{"type":"thread.started","thread_id":"th_1"}'
echo '{"type":"item.completed","item":{"id":"m1","type":"agent_message","text":"codex ok"}}'
echo '{"type":"turn.completed","usage":{"input_tokens":20,"output_tokens":8}}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        CodexAdapter::with_binary(&codex_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::SessionToken("th_1".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("codex ok".into())));
        assert!(evs.contains(&AgentEvent::Completed { summary: None }));

        // 3. Fake Agy (plain text fallback + exit 0)
        let agy_bin = write_exec_script(
            dir.path(),
            "fake-agy",
            "#!/bin/sh\necho 'line one'\necho 'line two'\n",
        );
        let (tx, mut rx) = unbounded_channel();
        AgyAdapter::with_binary(&agy_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.clone(),
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::TextDelta("line one\n".into())));
        assert!(evs.contains(&AgentEvent::TextDelta("line two\n".into())));
        assert!(evs.contains(&AgentEvent::Completed { summary: None }));

        // 4. Fake Pi RPC (reads stdin prompt line, writes RPC events)
        let pi_bin = write_exec_script(
            dir.path(),
            "fake-pi",
            r#"#!/bin/sh
IFS= read -r _cmd
echo '{"type":"response","command":"prompt","success":true}'
echo '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","delta":"pi ok"}}'
echo '{"type":"agent_end","messages":[{"role":"assistant","content":[{"type":"text","text":"pi ok"}]}]}'
"#,
        );
        let (tx, mut rx) = unbounded_channel();
        PiAdapter::with_binary(&pi_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws,
                    prompt: "hi".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::TextDelta("pi ok".into())));
        assert!(evs.contains(&AgentEvent::Completed {
            summary: Some("pi ok".into())
        }));
    }

    #[cfg(unix)]
    fn make_attachment(
        name: &str,
        kind: xqcode_proto::AttachmentKind,
        mime: &str,
        path: &std::path::Path,
        bytes: &[u8],
    ) -> ChatAttachment {
        fs::write(path, bytes).unwrap();
        ChatAttachment {
            id: new_id(),
            name: name.to_string(),
            kind,
            mime_type: mime.to_string(),
            size_bytes: bytes.len() as u64,
            sha256: "deadbeef".to_string(),
            local_path: Some(path.display().to_string()),
            preview_url: None,
        }
    }

    #[cfg(unix)]
    fn read_nul_args(path: &std::path::Path) -> Vec<String> {
        fs::read(path)
            .unwrap()
            .split(|&b| b == 0)
            .filter(|s| !s.is_empty())
            .map(|s| String::from_utf8(s.to_vec()).unwrap())
            .collect()
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn claude_adapter_streams_inline_images_and_keeps_text_only_on_flag_p() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ext_img_dir = tempfile::tempdir().unwrap();
        let ext_doc_dir = tempfile::tempdir().unwrap();

        let img_bytes = b"\x89PNG\r\n\x1a\nfake";
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(img_bytes);
        let img = make_attachment(
            "shot.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            &ext_img_dir.path().join("shot.png"),
            img_bytes,
        );
        let doc = make_attachment(
            "notes.pdf",
            xqcode_proto::AttachmentKind::File,
            "application/pdf",
            &ext_doc_dir.path().join("notes.pdf"),
            b"%PDF-1.4",
        );

        let args_log = dir.path().join("claude-args.txt");
        let stdin_log = dir.path().join("claude-stdin.txt");
        let claude_bin = write_exec_script(
            dir.path(),
            "fake-claude-att",
            &format!(
                r#"#!/bin/sh
: > "{args}"
for a in "$@"; do
  printf '%s\0' "$a" >> "{args}"
done
cat > "{stdin}"
echo '{{"type":"result","subtype":"success","is_error":false,"result":"ok"}}'
"#,
                args = args_log.display(),
                stdin = stdin_log.display(),
            ),
        );

        // Case 1: Image + PDF -> `--input-format stream-json`, `--add-dir`, stdin NDJSON.
        let (tx, mut rx) = unbounded_channel();
        ClaudeAdapter::with_binary(&claude_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "inspect these".into(),
                    model: Some("claude-sonnet-4".into()),
                    resume_token: Some("sess_1".into()),
                    attachments: vec![img.clone(), doc.clone()],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let evs = drain(&mut rx);
        assert!(evs.contains(&AgentEvent::Completed {
            summary: Some("ok".into())
        }));

        let argv = read_nul_args(&args_log);
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], "--input-format");
        assert_eq!(argv[2], "stream-json");
        assert!(argv.windows(2).any(|w| w == ["--model", "claude-sonnet-4"]));
        assert!(argv.windows(2).any(|w| w == ["--resume", "sess_1"]));
        let img_dir_canon = fs::canonicalize(ext_img_dir.path())
            .unwrap()
            .display()
            .to_string();
        let doc_dir_canon = fs::canonicalize(ext_doc_dir.path())
            .unwrap()
            .display()
            .to_string();
        assert!(argv.windows(2).any(|w| w == ["--add-dir", &img_dir_canon]));
        assert!(argv.windows(2).any(|w| w == ["--add-dir", &doc_dir_canon]));

        let stdin_raw = fs::read_to_string(&stdin_log).unwrap();
        assert_eq!(stdin_raw.lines().count(), 1);
        let payload: serde_json::Value = serde_json::from_str(stdin_raw.trim()).unwrap();
        assert_eq!(payload["type"], "user");
        assert_eq!(payload["message"]["role"], "user");
        let content = payload["message"]["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["source"]["type"], "base64");
        assert_eq!(content[0]["source"]["media_type"], "image/png");
        assert_eq!(content[0]["source"]["data"], expected_b64);
        assert_eq!(content[1]["type"], "text");
        let text = content[1]["text"].as_str().unwrap();
        assert!(text.contains("inspect these"));
        assert!(text.contains("[ATTACHMENTS]"));
        assert!(text.contains("shot.png"));
        assert!(text.contains("notes.pdf"));

        // Case 2: Text-only -> stays on `-p <prompt>` with empty stdin.
        let (tx, mut rx) = unbounded_channel();
        ClaudeAdapter::with_binary(&claude_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "plain text".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let argv = read_nul_args(&args_log);
        assert_eq!(argv[0], "-p");
        assert_eq!(argv[1], "plain text");
        assert!(!argv.iter().any(|a| a == "--input-format"));
        assert!(!argv.iter().any(|a| a == "--add-dir"));
        assert!(fs::read_to_string(&stdin_log).unwrap().is_empty());

        // Case 3: Non-image PDF only -> stays on `-p <prompt_with_refs>` with `--add-dir`.
        let (tx, mut rx) = unbounded_channel();
        ClaudeAdapter::with_binary(&claude_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "read pdf".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![doc],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let argv = read_nul_args(&args_log);
        assert_eq!(argv[0], "-p");
        assert!(argv[1].contains("read pdf"));
        assert!(argv[1].contains("[ATTACHMENTS]"));
        assert!(argv[1].contains("notes.pdf"));
        assert!(!argv.iter().any(|a| a == "--input-format"));
        assert!(argv.windows(2).any(|w| w == ["--add-dir", &doc_dir_canon]));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn codex_adapter_passes_repeatable_image_flags_and_exec_only_add_dir() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let img_dir = tempfile::tempdir().unwrap();
        let doc_dir = tempfile::tempdir().unwrap();

        let img1_path = img_dir.path().join("a.png");
        let img2_path = img_dir.path().join("b.webp");
        let doc_path = doc_dir.path().join("spec.pdf");
        let img1 = make_attachment(
            "a.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            &img1_path,
            b"png-bytes",
        );
        let img2 = make_attachment(
            "b.webp",
            xqcode_proto::AttachmentKind::Image,
            "image/webp",
            &img2_path,
            b"webp-bytes",
        );
        let doc = make_attachment(
            "spec.pdf",
            xqcode_proto::AttachmentKind::File,
            "application/pdf",
            &doc_path,
            b"%PDF-1.4",
        );

        let args_log = dir.path().join("codex-args.txt");
        let codex_bin = write_exec_script(
            dir.path(),
            "fake-codex-att",
            &format!(
                r#"#!/bin/sh
: > "{args}"
for a in "$@"; do
  printf '%s\0' "$a" >> "{args}"
done
echo '{{"type":"turn.completed","usage":{{"input_tokens":1,"output_tokens":1}}}}'
"#,
                args = args_log.display(),
            ),
        );

        // Case 1: `codex exec` with 2 images + 1 PDF.
        let (tx, mut rx) = unbounded_channel();
        CodexAdapter::with_binary(&codex_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "check".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img1.clone(), img2.clone(), doc.clone()],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);

        let argv_exec = read_nul_args(&args_log);
        let sep_idx = argv_exec.iter().position(|a| a == "--").unwrap();
        let before_sep = &argv_exec[..sep_idx];
        assert!(
            before_sep
                .windows(2)
                .any(|w| w == ["-i", &img1_path.display().to_string()])
        );
        assert!(
            before_sep
                .windows(2)
                .any(|w| w == ["-i", &img2_path.display().to_string()])
        );
        let doc_dir_canon = fs::canonicalize(doc_dir.path())
            .unwrap()
            .display()
            .to_string();
        let img_dir_canon = fs::canonicalize(img_dir.path())
            .unwrap()
            .display()
            .to_string();
        assert!(
            before_sep
                .windows(2)
                .any(|w| w == ["--add-dir", &doc_dir_canon])
        );
        assert!(
            !before_sep
                .windows(2)
                .any(|w| w == ["--add-dir", &img_dir_canon])
        );
        assert!(argv_exec[sep_idx + 1].contains("check"));
        assert!(argv_exec[sep_idx + 1].contains("[ATTACHMENTS]"));
        assert!(argv_exec[sep_idx + 1].contains("spec.pdf"));

        // Case 2: `codex exec resume` with 2 images + 1 PDF -> keeps `-i` before `--`, omits `--add-dir`.
        let (tx, mut rx) = unbounded_channel();
        CodexAdapter::with_binary(&codex_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "follow up".into(),
                    model: None,
                    resume_token: Some("th_42".into()),
                    attachments: vec![img1.clone(), img2, doc],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);

        let argv_resume = read_nul_args(&args_log);
        assert_eq!(&argv_resume[..2], &["exec", "resume"]);
        let sep_idx = argv_resume.iter().position(|a| a == "--").unwrap();
        let before_sep = &argv_resume[..sep_idx];
        assert!(
            before_sep
                .windows(2)
                .any(|w| w == ["-i", &img1_path.display().to_string()])
        );
        assert!(
            before_sep
                .windows(2)
                .any(|w| w == ["-i", &img2_path.display().to_string()])
        );
        assert!(!argv_resume.iter().any(|a| a == "--add-dir"));
        assert_eq!(argv_resume[sep_idx + 1], "th_42");
        assert!(argv_resume[sep_idx + 2].contains("follow up"));
        assert!(argv_resume[sep_idx + 2].contains("[ATTACHMENTS]"));

        // Case 3: `codex exec` with image-only attachment -> `-i`, no `--add-dir`.
        let (tx, mut rx) = unbounded_channel();
        CodexAdapter::with_binary(&codex_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "only image".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img1],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let argv_img_only = read_nul_args(&args_log);
        assert!(!argv_img_only.iter().any(|a| a == "--add-dir"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pi_adapter_sends_images_when_present_and_omits_when_empty() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let img_bytes = b"pi-img-bytes";
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(img_bytes);
        let img = make_attachment(
            "ui.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            &dir.path().join("ui.png"),
            img_bytes,
        );

        let stdin_log = dir.path().join("pi-stdin.json");
        let pi_bin = write_exec_script(
            dir.path(),
            "fake-pi-att",
            &format!(
                r#"#!/bin/sh
IFS= read -r cmd
printf '%s\n' "$cmd" > "{stdin}"
echo '{{"type":"agent_end","messages":[{{"role":"assistant","content":[{{"type":"text","text":"ok"}}]}}]}}'
"#,
                stdin = stdin_log.display(),
            ),
        );

        // With image
        let (tx, mut rx) = unbounded_channel();
        PiAdapter::with_binary(&pi_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: dir.path().display().to_string(),
                    prompt: "review ui".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let cmd: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&stdin_log).unwrap().trim()).unwrap();
        assert_eq!(cmd["type"], "prompt");
        assert!(cmd["message"].as_str().unwrap().contains("[ATTACHMENTS]"));
        assert_eq!(
            cmd["images"],
            serde_json::json!([{
                "type": "image",
                "data": expected_b64,
                "mimeType": "image/png",
            }])
        );

        // Without image -> `images` key omitted
        let (tx, mut rx) = unbounded_channel();
        PiAdapter::with_binary(&pi_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: dir.path().display().to_string(),
                    prompt: "no images".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let cmd: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&stdin_log).unwrap().trim()).unwrap();
        assert_eq!(cmd["message"], "no images");
        assert!(!cmd.as_object().unwrap().contains_key("images"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn opencode_acp_gates_image_blocks_on_agent_capabilities() {
        use base64::Engine as _;

        let dir = tempfile::tempdir().unwrap();
        let img_bytes = b"acp-img-bytes";
        let expected_b64 = base64::engine::general_purpose::STANDARD.encode(img_bytes);
        let img = make_attachment(
            "diagram.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            &dir.path().join("diagram.png"),
            img_bytes,
        );

        let make_fake_acp = |name: &str, init_result: &str, prompt_log: &std::path::Path| {
            write_exec_script(
                dir.path(),
                name,
                &format!(
                    r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      echo '{{"jsonrpc":"2.0","id":1,"result":{init_result}}}'
      ;;
    *'"method":"session/new"'*)
      echo '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"s_att"}}}}'
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' "$line" > "{log}"
      echo '{{"jsonrpc":"2.0","id":3,"result":{{"stopReason":"end_turn"}}}}'
      exit 0
      ;;
  esac
done
"#,
                    log = prompt_log.display(),
                ),
            )
        };

        // Case 1: promptCapabilities.image == true
        let log_yes = dir.path().join("acp-yes.json");
        let bin_yes = make_fake_acp(
            "fake-acp-yes",
            r#"{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":true}}}"#,
            &log_yes,
        );
        let (tx, mut rx) = unbounded_channel();
        OpenCodeAdapter::with_binary(&bin_yes)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: dir.path().display().to_string(),
                    prompt: "explain diagram".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img.clone()],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let req_yes: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&log_yes).unwrap().trim()).unwrap();
        let blocks = req_yes["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["data"], expected_b64);
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[1]["type"], "text");
        assert!(
            blocks[1]["text"]
                .as_str()
                .unwrap()
                .contains("[ATTACHMENTS]")
        );

        // Case 2: promptCapabilities.image absent / false
        let log_no = dir.path().join("acp-no.json");
        let bin_no = make_fake_acp(
            "fake-acp-no",
            r#"{"protocolVersion":1,"agentCapabilities":{"promptCapabilities":{"image":false}}}"#,
            &log_no,
        );
        let (tx, mut rx) = unbounded_channel();
        OpenCodeAdapter::with_binary(&bin_no)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: dir.path().display().to_string(),
                    prompt: "explain diagram".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);
        let req_no: serde_json::Value =
            serde_json::from_str(fs::read_to_string(&log_no).unwrap().trim()).unwrap();
        let blocks = req_no["params"]["prompt"].as_array().unwrap();
        assert_eq!(blocks.len(), 1);
        assert_eq!(blocks[0]["type"], "text");
        let text = blocks[0]["text"].as_str().unwrap();
        assert!(text.contains("[ATTACHMENTS]"));
        assert!(text.contains("diagram.png"));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn agy_adapter_passes_add_dir_and_attachment_refs_and_mock_reports_attachments() {
        let dir = tempfile::tempdir().unwrap();
        let ws = tempfile::tempdir().unwrap();
        let ext = tempfile::tempdir().unwrap();

        let img = make_attachment(
            "shot.png",
            xqcode_proto::AttachmentKind::Image,
            "image/png",
            &ext.path().join("shot.png"),
            b"12345678",
        );
        let pdf = make_attachment(
            "spec.pdf",
            xqcode_proto::AttachmentKind::File,
            "application/pdf",
            &ext.path().join("spec.pdf"),
            b"%PDF-1.4\n",
        );

        let args_log = dir.path().join("agy-args.txt");
        let agy_bin = write_exec_script(
            dir.path(),
            "fake-agy-att",
            &format!(
                r#"#!/bin/sh
: > "{args}"
for a in "$@"; do
  printf '%s\0' "$a" >> "{args}"
done
echo 'ok'
"#,
                args = args_log.display(),
            ),
        );

        let (tx, mut rx) = unbounded_channel();
        AgyAdapter::with_binary(&agy_bin)
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "check files".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img.clone(), pdf.clone()],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let _ = drain(&mut rx);

        let argv = read_nul_args(&args_log);
        let ext_canon = fs::canonicalize(ext.path()).unwrap().display().to_string();
        assert_eq!(argv.iter().filter(|a| a.as_str() == "--add-dir").count(), 1);
        assert!(argv.windows(2).any(|w| w == ["--add-dir", &ext_canon]));
        assert_eq!(argv[0], "-p");
        assert!(argv[1].contains("check files"));
        assert!(argv[1].contains("[ATTACHMENTS]"));
        assert!(argv[1].contains("shot.png"));
        assert!(argv[1].contains("spec.pdf"));

        // MockAdapter deterministic attachment summary
        let (tx, mut rx) = unbounded_channel();
        MockAdapter::new()
            .run_turn(
                AdapterRunRequest {
                    session_id: new_id(),
                    workspace_path: ws.path().display().to_string(),
                    prompt: "smoke".into(),
                    model: None,
                    resume_token: None,
                    attachments: vec![img, pdf],
                    extra_env: vec![],
                },
                tx,
            )
            .await
            .unwrap();
        let combined_text: String = drain(&mut rx)
            .into_iter()
            .filter_map(|e| match e {
                AgentEvent::TextDelta(t) => Some(t),
                _ => None,
            })
            .collect();
        assert!(
            combined_text.contains(
                "Received 2 attachment(s): shot.png (image/png, 8 B), spec.pdf (application/pdf, 9 B)"
            ),
            "unexpected mock output: {combined_text}"
        );
    }
}
