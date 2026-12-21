use base64::{Engine as _, engine::general_purpose::STANDARD};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixStream;
use tokio::task::JoinHandle;
use xqcd::{DaemonConfig, DaemonState, run_unix_server};
use xqcode_core::QuotaConfig;
use xqcode_proto::{
    AgentKind, AgentState, ArtifactKind, ArtifactRef, BlockedKind, ChatMessage, ChatRole,
    DaemonEvent, DaemonRequest, DaemonResponse, QuotaPolicy, RpcEnvelope, SessionId, SessionInfo,
    SessionMode, SwarmPattern, SwarmRun, WireMessage, WorkerState,
};

struct TestDaemon {
    _dir: TempDir,
    socket_path: PathBuf,
    workspace_path: PathBuf,
    state: Arc<DaemonState>,
    server_task: JoinHandle<anyhow::Result<()>>,
}

impl TestDaemon {
    async fn start() -> Self {
        let dir = TempDir::new().expect("create tempdir");
        let socket_path = dir.path().join("xqcd.sock");
        let db_path = dir.path().join("ledger.db");
        let workspace_path = dir.path().join("workspace");
        std::fs::create_dir_all(&workspace_path).expect("create workspace dir");

        let config = DaemonConfig {
            socket_path: socket_path.clone(),
            db_path,
            workspace_path: workspace_path.clone(),
            quota_config: QuotaConfig {
                max_attempts: 4,
                base_backoff_secs: 0.25,
                max_backoff_secs: 2.0,
                max_wait_secs: 10.0,
                jitter_ratio: 0.0,
            },
            ..DaemonConfig::default()
        };

        let state = DaemonState::start(config)
            .await
            .expect("start daemon state");
        let server_state = state.clone();
        let server_sock = socket_path.clone();
        let server_task =
            tokio::spawn(async move { run_unix_server(server_state, server_sock).await });

        // Wait until Unix socket accepts connections.
        for _ in 0..80 {
            if UnixStream::connect(&socket_path).await.is_ok() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(25)).await;
        }

        Self {
            _dir: dir,
            socket_path,
            workspace_path,
            state,
            server_task,
        }
    }

    async fn connect(&self) -> TestClient {
        let stream = UnixStream::connect(&self.socket_path)
            .await
            .expect("connect to xqcd unix socket");
        let (reader, writer) = stream.into_split();
        TestClient {
            lines: BufReader::new(reader).lines(),
            writer,
            next_id: 1,
            buffered_events: Vec::new(),
        }
    }

    async fn shutdown(self) {
        self.state.shutdown();
        let _ = tokio::time::timeout(Duration::from_secs(3), self.server_task).await;
    }
}

struct TestClient {
    lines: tokio::io::Lines<BufReader<tokio::net::unix::OwnedReadHalf>>,
    writer: tokio::net::unix::OwnedWriteHalf,
    next_id: u64,
    buffered_events: Vec<DaemonEvent>,
}

impl TestClient {
    async fn call(&mut self, request: DaemonRequest) -> DaemonResponse {
        let id = self.next_id;
        self.next_id += 1;
        let env = RpcEnvelope { id, request };
        let mut line = serde_json::to_string(&env).expect("serialize request");
        line.push('\n');
        self.writer
            .write_all(line.as_bytes())
            .await
            .expect("write rpc request");
        self.writer.flush().await.expect("flush rpc request");

        loop {
            let next = tokio::time::timeout(Duration::from_secs(10), self.lines.next_line())
                .await
                .expect("timed out waiting for rpc response")
                .expect("read rpc line")
                .expect("unexpected EOF waiting for rpc response");
            let wire: WireMessage = serde_json::from_str(&next).expect("parse wire message");
            match wire {
                WireMessage::Response(resp) if resp.id == id => return resp.result,
                WireMessage::Response(other) => {
                    panic!("unexpected response id {} (expected {id})", other.id);
                }
                WireMessage::Event(ev) => {
                    self.buffered_events.push(ev);
                }
            }
        }
    }

    async fn call_ok(&mut self, request: DaemonRequest) -> serde_json::Value {
        match self.call(request).await {
            DaemonResponse::Ok { data } => data,
            DaemonResponse::Error { code, message } => {
                panic!("RPC failed ({code}): {message}");
            }
        }
    }

    async fn send_raw_line_and_read_response(&mut self, raw: &str) -> DaemonResponse {
        let mut payload = raw.to_string();
        if !payload.ends_with('\n') {
            payload.push('\n');
        }
        self.writer
            .write_all(payload.as_bytes())
            .await
            .expect("write raw line");
        self.writer.flush().await.expect("flush raw line");

        loop {
            let next = tokio::time::timeout(Duration::from_secs(5), self.lines.next_line())
                .await
                .expect("timed out waiting for error response")
                .expect("read raw response line")
                .expect("unexpected EOF after raw line");
            let wire: WireMessage = serde_json::from_str(&next).expect("parse wire error response");
            match wire {
                WireMessage::Response(resp) => return resp.result,
                WireMessage::Event(ev) => self.buffered_events.push(ev),
            }
        }
    }

    async fn next_event(&mut self, timeout: Duration) -> Option<DaemonEvent> {
        if !self.buffered_events.is_empty() {
            return Some(self.buffered_events.remove(0));
        }
        match tokio::time::timeout(timeout, self.lines.next_line()).await {
            Ok(Ok(Some(line))) => {
                let wire: WireMessage = serde_json::from_str(&line).expect("parse wire event");
                match wire {
                    WireMessage::Event(ev) => Some(ev),
                    WireMessage::Response(resp) => {
                        panic!("unexpected stray response while awaiting event: {resp:?}");
                    }
                }
            }
            _ => None,
        }
    }
}

async fn http_get_url(url: &str) -> (u16, String) {
    let stripped = url
        .strip_prefix("http://")
        .expect("expected http:// preview url");
    let (host_port, path) = stripped
        .split_once('/')
        .map(|(h, p)| (h, format!("/{p}")))
        .unwrap_or((stripped, "/".to_string()));
    let mut stream = tokio::net::TcpStream::connect(host_port)
        .await
        .expect("connect to artifact server");
    let req = format!("GET {path} HTTP/1.1\r\nHost: {host_port}\r\nConnection: close\r\n\r\n");
    stream
        .write_all(req.as_bytes())
        .await
        .expect("write http request");
    let mut raw = Vec::new();
    stream
        .read_to_end(&mut raw)
        .await
        .expect("read http response");
    let text = String::from_utf8_lossy(&raw).into_owned();
    let (head, body) = text.split_once("\r\n\r\n").unwrap_or((&text, ""));
    let status_line = head.lines().next().unwrap_or("");
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    (code, body.to_string())
}

fn run_git(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .arg("-c")
        .arg("commit.gpgsign=false")
        .args(args)
        .current_dir(repo)
        .output()
        .expect("run git command");
    assert!(
        out.status.success(),
        "git {:?} failed: {}",
        args,
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stdout).into_owned()
}

#[tokio::test]
async fn e2e_pty_persistence_osc_parsing_and_reconnect_capture() {
    let daemon = TestDaemon::start().await;
    let mut client1 = daemon.connect().await;

    let created = client1
        .call_ok(DaemonRequest::CreateSession {
            label: Some("pty-rat".into()),
            workspace_path: daemon.workspace_path.display().to_string(),
            mode: SessionMode::Terminal,
            agent: AgentKind::Shell,
            model: None,
            command: Some(vec!["/bin/sh".into()]),
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: Some(100),
            rows: Some(30),
        })
        .await;
    let session: SessionInfo = serde_json::from_value(created).expect("parse created session");

    // Emit marker + OSC 7 (cwd) + OSC 7577 (resume) + OSC 7501 (working -> done) inside the live PTY.
    let cmd = concat!(
        "printf 'XQ_PTY_MARKER_ALPHA\\n'; ",
        "printf '\\033]7;file://localhost/tmp/xq_osc_dir\\007'; ",
        "printf '\\033]7577;cmd=claude --resume rat42;cwd=/tmp/xq_osc_dir;pid=4242;token=%s\\007' \"$OSC7577_TOKEN\"; ",
        "printf '\\033]7501;state=working;progress=66;msg=rat_building\\007'; ",
        "printf '\\033]7501;state=done;msg=osc_verified\\007'\n"
    );
    client1
        .call_ok(DaemonRequest::PtyInput {
            session_id: session.id,
            data_b64: STANDARD.encode(cmd.as_bytes()),
        })
        .await;

    // Poll until OSC 7 / 7577 / 7501 state transitions are reflected in the ledger.
    let mut updated: Option<SessionInfo> = None;
    for _ in 0..40 {
        let val = client1
            .call_ok(DaemonRequest::GetSession {
                session_id: session.id,
            })
            .await;
        let s: SessionInfo = serde_json::from_value(val).expect("parse session");
        if s.cwd.as_deref() == Some("/tmp/xq_osc_dir")
            && s.resume_command.as_deref() == Some("claude --resume rat42")
            && matches!(
                s.state,
                AgentState::Done {
                    summary: Some(ref sum)
                } if sum == "osc_verified"
            )
        {
            updated = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let updated = updated.expect("expected OSC 7/7577/7501 metadata to propagate to SessionInfo");
    assert_eq!(updated.cwd.as_deref(), Some("/tmp/xq_osc_dir"));
    assert_eq!(
        updated.resume_command.as_deref(),
        Some("claude --resume rat42")
    );

    // Simulate desktop app quitting: drop client 1 completely!
    drop(client1);
    tokio::time::sleep(Duration::from_millis(100)).await;

    // Reconnect with a brand-new client and verify PTY survived + CaptureScreen restores output.
    let mut client2 = daemon.connect().await;
    let capture = client2
        .call_ok(DaemonRequest::CaptureScreen {
            session_id: session.id,
            max_bytes: Some(64 * 1024),
        })
        .await;
    let text = capture["text"].as_str().expect("capture text");
    assert!(
        text.contains("XQ_PTY_MARKER_ALPHA"),
        "expected persisted PTY ring buffer to retain marker across disconnect; got: {text}"
    );

    // Send another command on the reconnected client to prove the PTY process is still alive.
    client2
        .call_ok(DaemonRequest::PtyInput {
            session_id: session.id,
            data_b64: STANDARD.encode(b"printf 'XQ_PTY_MARKER_BETA\\n'\n"),
        })
        .await;

    let mut saw_beta = false;
    for _ in 0..40 {
        let cap2 = client2
            .call_ok(DaemonRequest::CaptureScreen {
                session_id: session.id,
                max_bytes: Some(64 * 1024),
            })
            .await;
        if cap2["text"]
            .as_str()
            .is_some_and(|t| t.contains("XQ_PTY_MARKER_BETA"))
        {
            saw_beta = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert!(
        saw_beta,
        "reconnected PTY should remain interactive and emit second marker"
    );

    client2
        .call_ok(DaemonRequest::KillSession {
            session_id: session.id,
        })
        .await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_quota_auto_retry_to_done_and_failover_handoff() {
    let daemon = TestDaemon::start().await;
    let mut client = daemon.connect().await;
    client
        .call_ok(DaemonRequest::Subscribe { session_id: None })
        .await;

    // 1) Auto-retry on [SIMULATE_429:0.4] -> QuotaRetryScheduled -> 250ms scheduler retries -> Done.
    let created = client
        .call_ok(DaemonRequest::CreateSession {
            label: Some("quota-retry-rat".into()),
            workspace_path: daemon.workspace_path.display().to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: None,
            rows: None,
        })
        .await;
    let retry_session: SessionInfo = serde_json::from_value(created).expect("parse session");

    client
        .call_ok(DaemonRequest::SendPrompt {
            session_id: retry_session.id,
            prompt: "[SIMULATE_429:0.4] prove auto retry recovery".into(),
            attachments: Vec::new(),
        })
        .await;

    let mut saw_quota_scheduled = false;
    let mut saw_done = false;
    let deadline = tokio::time::Instant::now() + Duration::from_secs(6);
    while tokio::time::Instant::now() < deadline && !(saw_quota_scheduled && saw_done) {
        if let Some(ev) = client.next_event(Duration::from_millis(250)).await {
            match ev {
                DaemonEvent::QuotaRetryScheduled { session_id, .. }
                    if session_id == retry_session.id =>
                {
                    saw_quota_scheduled = true;
                }
                DaemonEvent::SessionUpdated { session }
                    if session.id == retry_session.id
                        && matches!(session.state, AgentState::Done { .. }) =>
                {
                    saw_done = true;
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_quota_scheduled,
        "expected QuotaRetryScheduled event on simulated 429"
    );
    assert!(
        saw_done,
        "expected background scheduler to auto-retry session to AgentState::Done"
    );

    let msgs_val = client
        .call_ok(DaemonRequest::GetMessages {
            session_id: retry_session.id,
        })
        .await;
    let msgs: Vec<ChatMessage> = serde_json::from_value(msgs_val).expect("parse messages");
    assert!(
        msgs.iter()
            .any(|m| m.role == ChatRole::Assistant && m.content.contains("attempt 2")),
        "expected assistant message from retry attempt 2; got: {msgs:?}"
    );

    // 2) Automatic FailoverModel policy on 429 -> HandoffCompleted immediately -> Done.
    let failover_created = client
        .call_ok(DaemonRequest::CreateSession {
            label: Some("failover-rat".into()),
            workspace_path: daemon.workspace_path.display().to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::FailoverModel {
                fallback: AgentKind::Mock,
            },
            cols: None,
            rows: None,
        })
        .await;
    let failover_session: SessionInfo =
        serde_json::from_value(failover_created).expect("parse failover session");

    client
        .call_ok(DaemonRequest::SendPrompt {
            session_id: failover_session.id,
            prompt: "[SIMULATE_429:30] trigger automatic failover".into(),
            attachments: Vec::new(),
        })
        .await;

    let mut saw_failover_handoff = false;
    let mut saw_failover_done = false;
    let deadline2 = tokio::time::Instant::now() + Duration::from_secs(4);
    while tokio::time::Instant::now() < deadline2 && !(saw_failover_handoff && saw_failover_done) {
        if let Some(ev) = client.next_event(Duration::from_millis(200)).await {
            match ev {
                DaemonEvent::HandoffCompleted { session_id, .. }
                    if session_id == failover_session.id =>
                {
                    saw_failover_handoff = true;
                }
                DaemonEvent::SessionUpdated { session }
                    if session.id == failover_session.id
                        && matches!(session.state, AgentState::Done { .. }) =>
                {
                    saw_failover_done = true;
                }
                _ => {}
            }
        }
    }
    assert!(
        saw_failover_handoff,
        "expected automatic HandoffCompleted event under FailoverModel policy"
    );
    assert!(
        saw_failover_done,
        "expected failover session to complete Done without waiting 30s"
    );

    // 3) Explicit manual HandoffSession to another equal-priority provider (Codex).
    let handoff_resp = client
        .call_ok(DaemonRequest::HandoffSession {
            session_id: retry_session.id,
            target_agent: AgentKind::Codex,
            target_model: Some("o4-mini".into()),
            reason: Some("cross-model verification".into()),
        })
        .await;
    assert_eq!(handoff_resp["to_agent"].as_str(), Some("codex"));

    let after_handoff_val = client
        .call_ok(DaemonRequest::GetSession {
            session_id: retry_session.id,
        })
        .await;
    let after_handoff: SessionInfo =
        serde_json::from_value(after_handoff_val).expect("parse post-handoff session");
    assert_eq!(after_handoff.agent, AgentKind::Codex);
    assert_eq!(after_handoff.model.as_deref(), Some("o4-mini"));

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_git_worktree_tournament_swarm_and_overcooked_rollback_zero_orphans() {
    let daemon = TestDaemon::start().await;
    let repo = daemon.workspace_path.join("tournament_repo");
    std::fs::create_dir_all(&repo).expect("create repo dir");

    run_git(&repo, &["init", "-b", "main"]);
    run_git(&repo, &["config", "user.email", "rat@xqcode.test"]);
    run_git(&repo, &["config", "user.name", "Rat Tester"]);
    std::fs::write(repo.join("README.md"), "# Tournament Repo\n").expect("write readme");
    run_git(&repo, &["add", "README.md"]);
    run_git(&repo, &["commit", "-m", "initial commit"]);

    let initial_branches = run_git(&repo, &["branch", "--list"]);
    let initial_worktrees = run_git(&repo, &["worktree", "list", "--porcelain"]);

    let mut client = daemon.connect().await;
    let swarm_val = client
        .call_ok(DaemonRequest::StartSwarm {
            mission: "Megacook 3 versions in parallel".into(),
            workspace_path: repo.display().to_string(),
            pattern: SwarmPattern::TournamentBestOfN { versions: 3 },
            agents: vec![AgentKind::Agy, AgentKind::Claude, AgentKind::Codex],
        })
        .await;
    let swarm: SwarmRun = serde_json::from_value(swarm_val).expect("parse swarm run");
    assert_eq!(swarm.workers.len(), 3);

    let mut created_paths = Vec::new();
    let mut created_branches = Vec::new();
    for w in &swarm.workers {
        let wt_path = PathBuf::from(
            w.worktree_path
                .as_ref()
                .expect("worker should have worktree_path in git repo"),
        );
        let branch = w
            .branch
            .as_ref()
            .expect("worker should have branch in git repo")
            .clone();
        assert!(
            wt_path.is_dir(),
            "expected worktree dir to exist on disk: {}",
            wt_path.display()
        );
        created_paths.push(wt_path);
        created_branches.push(branch);
    }

    let during_wt = run_git(&repo, &["worktree", "list", "--porcelain"]);
    let wt_count = during_wt.matches("worktree ").count();
    assert_eq!(
        wt_count, 4,
        "expected main + 3 worker worktrees during tournament; got:\n{during_wt}"
    );

    // Now trigger OvercookedRollback and assert ZERO orphan worktrees or branches!
    let rolled_val = client
        .call_ok(DaemonRequest::OvercookedRollback { swarm_id: swarm.id })
        .await;
    let rolled: SwarmRun = serde_json::from_value(rolled_val).expect("parse rolled swarm");
    assert!(
        rolled
            .workers
            .iter()
            .all(|w| w.state == WorkerState::Canceled),
        "all rolled-back workers must be Canceled"
    );

    for wt in &created_paths {
        assert!(
            !wt.exists(),
            "orphan worktree directory survived rollback: {}",
            wt.display()
        );
    }

    let after_wt = run_git(&repo, &["worktree", "list", "--porcelain"]);
    assert_eq!(
        after_wt.matches("worktree ").count(),
        1,
        "expected zero orphan git worktrees after OvercookedRollback; got:\n{after_wt}"
    );
    assert_eq!(after_wt, initial_worktrees);

    let after_branches = run_git(&repo, &["branch", "--list"]);
    for br in &created_branches {
        assert!(
            !after_branches.contains(br),
            "orphan git branch `{br}` survived rollback; branches:\n{after_branches}"
        );
    }
    assert_eq!(after_branches, initial_branches);

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_artifact_server_traversal_guard_and_hub_sync() {
    let daemon = TestDaemon::start().await;
    let ws = &daemon.workspace_path;

    // Prepare markdown, single-file HTML, multi-file web app, and an outside secret file.
    let md_path = ws.join("proof.md");
    std::fs::write(&md_path, "# Empirical Proof\nAll rat invariants passed.\n").unwrap();

    let html_path = ws.join("widget.html");
    std::fs::write(&html_path, "<!doctype html><h1>xQcode Widget</h1>").unwrap();

    let webapp_dir = ws.join("webapp");
    std::fs::create_dir_all(webapp_dir.join("assets")).unwrap();
    std::fs::write(
        webapp_dir.join("index.html"),
        "<html><body>App Root</body></html>",
    )
    .unwrap();
    std::fs::write(webapp_dir.join("assets/main.js"), "window.XQ = 42;").unwrap();

    let secret_path = ws.join("secret.env");
    std::fs::write(&secret_path, "SUPER_SECRET_TOKEN=never_leak_me").unwrap();

    // Seed a skill in .agents/skills to test SyncHub across all provider directories.
    let skill_dir = ws.join(".agents/skills/rat-verifier");
    std::fs::create_dir_all(&skill_dir).unwrap();
    std::fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: rat-verifier\ndescription: Adversarial E2E verifier skill\n---\n# Rat Verifier\n",
    )
    .unwrap();

    let mut client = daemon.connect().await;

    // Register all 3 artifact types.
    let md_ref: ArtifactRef = serde_json::from_value(
        client
            .call_ok(DaemonRequest::RegisterArtifact {
                session_id: None,
                title: "Proof Report".into(),
                kind: ArtifactKind::Markdown,
                path: md_path.display().to_string(),
            })
            .await,
    )
    .unwrap();

    let html_ref: ArtifactRef = serde_json::from_value(
        client
            .call_ok(DaemonRequest::RegisterArtifact {
                session_id: None,
                title: "Widget".into(),
                kind: ArtifactKind::HtmlSingleFile,
                path: html_path.display().to_string(),
            })
            .await,
    )
    .unwrap();

    let webapp_ref: ArtifactRef = serde_json::from_value(
        client
            .call_ok(DaemonRequest::RegisterArtifact {
                session_id: None,
                title: "Web App".into(),
                kind: ArtifactKind::WebAppDir,
                path: webapp_dir.display().to_string(),
            })
            .await,
    )
    .unwrap();

    // Verify HTTP 200 on every registered artifact + subpath asset.
    let (code, body) = http_get_url(md_ref.preview_url.as_deref().unwrap()).await;
    assert_eq!(code, 200);
    assert!(body.contains("Proof Report") && body.contains("All rat invariants passed."));

    let (code, body) = http_get_url(html_ref.preview_url.as_deref().unwrap()).await;
    assert_eq!(code, 200);
    assert_eq!(body, "<!doctype html><h1>xQcode Widget</h1>");

    let webapp_url = webapp_ref.preview_url.as_deref().unwrap();
    let (code, body) = http_get_url(webapp_url).await;
    assert_eq!(code, 200);
    assert!(body.contains("App Root"));

    let (code, body) = http_get_url(&format!("{webapp_url}/assets/main.js")).await;
    assert_eq!(code, 200);
    assert_eq!(body, "window.XQ = 42;");

    // Verify traversal attacks return 403/404 and NEVER leak secret.env.
    for payload in [
        format!("{webapp_url}/../secret.env"),
        format!("{webapp_url}/%2e%2e/secret.env"),
        format!("{webapp_url}/assets/../../secret.env"),
    ] {
        let (code, body) = http_get_url(&payload).await;
        assert!(
            code == 403 || code == 404,
            "expected 403/404 for traversal {payload}, got {code}"
        );
        assert!(
            !body.contains("SUPER_SECRET_TOKEN"),
            "traversal {payload} leaked secret contents!"
        );
    }

    // Verify SyncHub mirrors .agents/skills -> .claude, .codex, .opencode, .pi.
    let sync_report = client
        .call_ok(DaemonRequest::SyncHub {
            workspace_path: ws.display().to_string(),
        })
        .await;
    assert!(
        sync_report["synced"].is_array()
            || sync_report["targets"].is_array()
            || sync_report.is_object(),
        "SyncHub should return a structured sync report: {sync_report}"
    );

    for target_dir in [
        ".claude/skills/rat-verifier/SKILL.md",
        ".codex/skills/rat-verifier/SKILL.md",
        ".opencode/skills/rat-verifier/SKILL.md",
        ".pi/skills/rat-verifier/SKILL.md",
    ] {
        let full = ws.join(target_dir);
        assert!(
            full.exists(),
            "expected SyncHub to mirror skill to {}",
            full.display()
        );
    }

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_die_with_parent_cascade_and_independent_child_survival() {
    let daemon = TestDaemon::start().await;
    let mut client = daemon.connect().await;
    let ws = daemon.workspace_path.display().to_string();

    let mk = |label: &str, parent_id: Option<SessionId>, die_with_parent: bool| {
        DaemonRequest::CreateSession {
            label: Some(label.into()),
            workspace_path: ws.clone(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id,
            die_with_parent,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: None,
            rows: None,
        }
    };

    let parent: SessionInfo =
        serde_json::from_value(client.call_ok(mk("parent", None, false)).await).unwrap();
    let child_die: SessionInfo =
        serde_json::from_value(client.call_ok(mk("child-die", Some(parent.id), true)).await)
            .unwrap();
    let grandchild_die: SessionInfo = serde_json::from_value(
        client
            .call_ok(mk("grandchild-die", Some(child_die.id), true))
            .await,
    )
    .unwrap();
    let child_survive: SessionInfo = serde_json::from_value(
        client
            .call_ok(mk("child-survive", Some(parent.id), false))
            .await,
    )
    .unwrap();

    let kill_resp = client
        .call_ok(DaemonRequest::KillSession {
            session_id: parent.id,
        })
        .await;
    let killed: Vec<SessionId> =
        serde_json::from_value(kill_resp["killed"].clone()).expect("parse killed list");

    assert!(killed.contains(&parent.id), "parent must be killed");
    assert!(
        killed.contains(&child_die.id),
        "die_with_parent child must cascade-die"
    );
    assert!(
        killed.contains(&grandchild_die.id),
        "die_with_parent grandchild must transitively cascade-die"
    );
    assert!(
        !killed.contains(&child_survive.id),
        "child with die_with_parent=false must NOT be killed"
    );

    let survivor: SessionInfo = serde_json::from_value(
        client
            .call_ok(DaemonRequest::GetSession {
                session_id: child_survive.id,
            })
            .await,
    )
    .unwrap();
    assert_eq!(
        survivor.state,
        AgentState::Idle,
        "independent child must remain Idle after parent kill"
    );

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_12_client_concurrent_rat_stress_with_malformed_json() {
    let daemon = TestDaemon::start().await;
    let socket_path = daemon.socket_path.clone();

    let mut handles = Vec::new();
    for worker_idx in 0..12usize {
        let sock = socket_path.clone();
        handles.push(tokio::spawn(async move {
            let stream = UnixStream::connect(&sock)
                .await
                .expect("concurrent rat client connect");
            let (reader, writer) = stream.into_split();
            let mut client = TestClient {
                lines: BufReader::new(reader).lines(),
                writer,
                next_id: (worker_idx as u64 + 1) * 100,
                buffered_events: Vec::new(),
            };

            // 1) Valid Ping
            let pong = client.call_ok(DaemonRequest::Ping).await;
            assert_eq!(pong["pong"].as_bool(), Some(true));

            // 2) Deliberately malformed JSON lines must return -32700 without dropping connection.
            for bad in ["{not valid json", "garbage_rat_frame", "{\"id\": \"bad\"}"] {
                let err_resp = client.send_raw_line_and_read_response(bad).await;
                match err_resp {
                    DaemonResponse::Error { code, .. } => assert_eq!(code, -32700),
                    DaemonResponse::Ok { data } => {
                        panic!("expected JSON-RPC parse error for `{bad}`, got Ok({data})")
                    }
                }
            }

            // 3) Connection must still cleanly serve valid RPCs afterward.
            let providers = client.call_ok(DaemonRequest::ListProviders).await;
            assert!(
                providers.as_array().is_some_and(|arr| arr.len() >= 5),
                "expected all 5 equal-priority providers in ListProviders"
            );

            let sessions = client.call_ok(DaemonRequest::ListSessions).await;
            assert!(sessions.is_array());

            let pong2 = client.call_ok(DaemonRequest::Ping).await;
            assert_eq!(pong2["pong"].as_bool(), Some(true));
        }));
    }

    for h in handles {
        h.await.expect("rat stress worker panicked");
    }

    // Verify daemon is still completely healthy after the 12-client rat assault.
    let mut verifier = daemon.connect().await;
    let status = verifier.call_ok(DaemonRequest::DaemonStatus).await;
    assert!(status["pid"].as_u64().is_some());
    assert!(status["artifact_server_url"].as_str().is_some());

    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_pty_shell_invoking_agy_and_osc_title_syncs_name_and_status() {
    let daemon = TestDaemon::start().await;
    let project_dir = daemon.workspace_path.join("my_project");
    std::fs::create_dir_all(&project_dir).expect("create my_project workspace dir");

    let mut client = daemon.connect().await;
    let created = client
        .call_ok(DaemonRequest::CreateSession {
            label: None,
            workspace_path: project_dir.display().to_string(),
            mode: SessionMode::Terminal,
            agent: AgentKind::Shell,
            model: None,
            command: Some(vec!["/bin/sh".into()]),
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: Some(100),
            rows: Some(30),
        })
        .await;
    let session: SessionInfo = serde_json::from_value(created).expect("parse created session");
    let initial_label = session.label.clone();
    assert!(
        initial_label.starts_with("shell-"),
        "expected default shell-... label, got: {initial_label}"
    );

    // 1) Typing `agy --help\n` inside the shell PTY should immediately sync agent, label, and Working state.
    client
        .call_ok(DaemonRequest::PtyInput {
            session_id: session.id,
            data_b64: STANDARD.encode(b"agy --help\n"),
        })
        .await;

    let mut after_agy: Option<SessionInfo> = None;
    for _ in 0..40 {
        let val = client
            .call_ok(DaemonRequest::GetSession {
                session_id: session.id,
            })
            .await;
        let s: SessionInfo = serde_json::from_value(val).expect("parse session");
        if s.agent == AgentKind::Agy
            && s.label.contains("agy")
            && s.label != initial_label
            && matches!(s.state, AgentState::Working { .. })
        {
            after_agy = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after_agy = after_agy.expect(
        "expected invoking `agy --help` in PTY to sync agent=Agy, label containing 'agy', and state=Working",
    );
    assert_eq!(after_agy.agent, AgentKind::Agy);
    assert!(
        after_agy.label.contains("agy"),
        "expected label to contain 'agy', got: {}",
        after_agy.label
    );
    assert_ne!(after_agy.label, initial_label);
    assert!(
        matches!(after_agy.state, AgentState::Working { .. }),
        "expected Working state after launching agy, got: {:?}",
        after_agy.state
    );

    // 2) Emitting an OSC 0 title with a spinner prefix should strip the spinner and update session.label.
    let title_cmd = "printf '\\033]0;⠋ agy: fixing auth\\007'\n";
    client
        .call_ok(DaemonRequest::PtyInput {
            session_id: session.id,
            data_b64: STANDARD.encode(title_cmd.as_bytes()),
        })
        .await;

    let mut after_title: Option<SessionInfo> = None;
    for _ in 0..40 {
        let val = client
            .call_ok(DaemonRequest::GetSession {
                session_id: session.id,
            })
            .await;
        let s: SessionInfo = serde_json::from_value(val).expect("parse session");
        if s.label == "agy: fixing auth" {
            after_title = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after_title =
        after_title.expect("expected OSC 0 title to update session.label to 'agy: fixing auth'");
    assert_eq!(after_title.label, "agy: fixing auth");

    // 3) Emitting a permission prompt in PTY output should transition state to Blocked(Permission).
    let perm_cmd = "printf 'Allow tool execution? [y/N]\\n'\n";
    client
        .call_ok(DaemonRequest::PtyInput {
            session_id: session.id,
            data_b64: STANDARD.encode(perm_cmd.as_bytes()),
        })
        .await;

    let mut after_perm: Option<SessionInfo> = None;
    for _ in 0..40 {
        let val = client
            .call_ok(DaemonRequest::GetSession {
                session_id: session.id,
            })
            .await;
        let s: SessionInfo = serde_json::from_value(val).expect("parse session");
        if matches!(
            s.state,
            AgentState::Blocked {
                kind: BlockedKind::Permission,
                ..
            }
        ) {
            after_perm = Some(s);
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let after_perm = after_perm.expect(
        "expected permission prompt output to transition session.state to Blocked(Permission)",
    );
    assert!(
        matches!(
            after_perm.state,
            AgentState::Blocked {
                kind: BlockedKind::Permission,
                ..
            }
        ),
        "expected Blocked(Permission), got: {:?}",
        after_perm.state
    );

    client
        .call_ok(DaemonRequest::KillSession {
            session_id: session.id,
        })
        .await;
    daemon.shutdown().await;
}

#[tokio::test]
async fn e2e_shutdown_rpc_flushes_ok_clears_sessions_and_exits_unix_server() {
    let daemon = TestDaemon::start().await;
    let mut client = daemon.connect().await;

    let created = client
        .call_ok(DaemonRequest::CreateSession {
            label: Some("shutdown-e2e".into()),
            workspace_path: daemon.workspace_path.display().to_string(),
            mode: SessionMode::Gui,
            agent: AgentKind::Mock,
            model: None,
            command: None,
            parent_id: None,
            die_with_parent: false,
            quota_policy: QuotaPolicy::WaitAndRetry,
            cols: None,
            rows: None,
        })
        .await;
    let _sess: SessionInfo = serde_json::from_value(created).unwrap();
    assert_eq!(daemon.state.ledger().list_sessions().unwrap().len(), 1);

    let shut_data = client
        .call_ok(DaemonRequest::Shutdown {
            clear_sessions: true,
        })
        .await;
    assert_eq!(shut_data["shutting_down"].as_bool(), Some(true));
    assert_eq!(shut_data["cleared_sessions"].as_bool(), Some(true));

    assert!(
        daemon.state.ledger().list_sessions().unwrap().is_empty(),
        "Shutdown with clear_sessions=true must clear all persisted sessions"
    );

    let server_res = tokio::time::timeout(Duration::from_secs(3), daemon.server_task)
        .await
        .expect("unix server task should exit promptly after Shutdown RPC")
        .expect("unix server task should not panic");
    server_res.expect("unix server should exit cleanly");
    assert!(
        !daemon.socket_path.exists(),
        "unix socket file must be removed upon graceful shutdown"
    );
}
