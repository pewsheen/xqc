use anyhow::{Context, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use parking_lot::Mutex;
use portable_pty::{Child, CommandBuilder, MasterPty, PtyPair, PtySize, native_pty_system};
use std::collections::{HashMap, HashSet, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Weak};
use std::time::{Duration, Instant};
use sysinfo::{Pid, ProcessRefreshKind, ProcessesToUpdate, System};
use tokio::sync::broadcast;
use uuid::Uuid;
use xqcode_adapters::discovery::{find_binary_in_path, resolve_enriched_path};
use xqcode_core::Ledger;
use xqcode_proto::{
    AgentKind, AgentState, BlockedKind, DaemonEvent, OscEvent, OscStreamParser, SessionId,
    SessionInfo,
};

/// Bounded per-session PTY scrollback buffer capacity (512 KB).
pub const PTY_RING_BUFFER_BYTES: usize = 512 * 1024;

pub struct PtySessionHandle {
    session_id: SessionId,
    osc7577_token: String,
    pid: Option<u32>,
    ring_buf: Arc<Mutex<VecDeque<u8>>>,
    master: Mutex<Option<Box<dyn MasterPty + Send>>>,
    writer: Mutex<Option<Box<dyn Write + Send>>>,
    child: Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>,
    exited: Arc<AtomicBool>,
    closed_emitted: Arc<AtomicBool>,
    input_line_buf: Mutex<String>,
    detected_agent: Arc<Mutex<Option<AgentKind>>>,
    ledger: Arc<Ledger>,
    events_tx: broadcast::Sender<DaemonEvent>,
}

impl PtySessionHandle {
    pub fn session_id(&self) -> SessionId {
        self.session_id
    }

    pub fn osc7577_token(&self) -> &str {
        &self.osc7577_token
    }

    pub fn pid(&self) -> Option<u32> {
        self.pid
    }

    pub fn is_exited(&self) -> bool {
        self.exited.load(Ordering::SeqCst)
    }

    pub fn write_input(&self, bytes: &[u8]) -> anyhow::Result<()> {
        if self.is_exited() {
            bail!("PTY session {} has already exited", self.session_id);
        }
        {
            let mut guard = self.writer.lock();
            let Some(writer) = guard.as_mut() else {
                bail!("PTY writer for session {} is closed", self.session_id);
            };
            writer
                .write_all(bytes)
                .with_context(|| format!("failed writing PTY input for {}", self.session_id))?;
            writer
                .flush()
                .with_context(|| format!("failed flushing PTY input for {}", self.session_id))?;
        }

        // Track submitted shell command lines so invoking `agy`, `claude`, `codex`, `pi`, or
        // `opencode` inside an interactive shell immediately updates the session agent, title,
        // and working status.
        let mut submitted_lines = Vec::new();
        {
            let mut line = self.input_line_buf.lock();
            for &b in bytes {
                match b {
                    b'\r' | b'\n' => {
                        let trimmed = line.trim().to_string();
                        if !trimmed.is_empty() {
                            submitted_lines.push(trimmed);
                        }
                        line.clear();
                    }
                    0x7f | 0x08 => {
                        line.pop();
                    }
                    0x03 | 0x15 => {
                        // Ctrl+C / Ctrl+U clears the pending input line.
                        line.clear();
                    }
                    0x20..=0x7e if line.len() < 512 => {
                        line.push(b as char);
                    }
                    _ => {}
                }
            }
        }

        for cmd_line in submitted_lines {
            if let Some(agent) = detect_agent_from_command(&cmd_line) {
                *self.detected_agent.lock() = Some(agent);
                sync_launched_agent(&self.ledger, &self.events_tx, self.session_id, agent);
            }
        }

        Ok(())
    }

    pub fn resize(&self, cols: u16, rows: u16) -> anyhow::Result<()> {
        if self.is_exited() {
            bail!("PTY session {} has already exited", self.session_id);
        }
        let guard = self.master.lock();
        let Some(master) = guard.as_ref() else {
            bail!("PTY master for session {} is closed", self.session_id);
        };
        master
            .resize(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .with_context(|| format!("failed resizing PTY for {}", self.session_id))
    }

    pub fn capture(&self, max_bytes: Option<usize>) -> Vec<u8> {
        let guard = self.ring_buf.lock();
        let total = guard.len();
        let keep = max_bytes.map(|m| m.min(total)).unwrap_or(total);
        let skip = total - keep;
        guard.iter().skip(skip).copied().collect()
    }

    pub fn kill(&self) -> anyhow::Result<()> {
        self.exited.store(true, Ordering::SeqCst);
        let already_emitted = self.closed_emitted.swap(true, Ordering::SeqCst);

        let mut exit_code = None;
        if let Some(mut child) = self.child.lock().take() {
            let _ = child.kill();
            if let Ok(status) = child.wait()
                && status.signal().is_none()
            {
                exit_code = i32::try_from(status.exit_code()).ok();
            }
        }

        *self.writer.lock() = None;
        *self.master.lock() = None;

        if !already_emitted {
            let _ = self.events_tx.send(DaemonEvent::SessionClosed {
                session_id: self.session_id,
                exit_code,
            });
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct PtyManager {
    ledger: Arc<Ledger>,
    events_tx: broadcast::Sender<DaemonEvent>,
    sessions: Arc<Mutex<HashMap<SessionId, Arc<PtySessionHandle>>>>,
    closed_sessions: Arc<Mutex<HashSet<SessionId>>>,
}

impl PtyManager {
    pub fn new(ledger: Arc<Ledger>, events_tx: broadcast::Sender<DaemonEvent>) -> Self {
        Self::with_closed_sessions(ledger, events_tx, Arc::new(Mutex::new(HashSet::new())))
    }

    pub fn with_closed_sessions(
        ledger: Arc<Ledger>,
        events_tx: broadcast::Sender<DaemonEvent>,
        closed_sessions: Arc<Mutex<HashSet<SessionId>>>,
    ) -> Self {
        Self {
            ledger,
            events_tx,
            sessions: Arc::new(Mutex::new(HashMap::new())),
            closed_sessions,
        }
    }

    pub fn spawn(
        &self,
        session_id: SessionId,
        workspace_path: &str,
        command: &[String],
        cols: u16,
        rows: u16,
    ) -> anyhow::Result<Arc<PtySessionHandle>> {
        if command.is_empty() {
            bail!("PTY command cannot be empty");
        }

        let trimmed_ws = workspace_path.trim();
        if trimmed_ws.is_empty() {
            bail!("PTY workspace path cannot be empty");
        }
        let ws_path = Path::new(trimmed_ws);
        if !ws_path.exists() {
            bail!("PTY workspace path does not exist: {}", ws_path.display());
        }
        if !ws_path.is_dir() {
            bail!(
                "PTY workspace path is not a directory: {}",
                ws_path.display()
            );
        }

        let pty_system = native_pty_system();
        let pair = pty_system
            .openpty(PtySize {
                rows: rows.max(1),
                cols: cols.max(1),
                pixel_width: 0,
                pixel_height: 0,
            })
            .context("failed to open native PTY")?;
        let PtyPair { slave, master } = pair;

        let mut cmd = if let Some(bin_path) = find_binary_in_path(&command[0]) {
            CommandBuilder::new(bin_path)
        } else {
            CommandBuilder::new(&command[0])
        };
        if command.len() > 1 {
            cmd.args(&command[1..]);
        }
        cmd.cwd(ws_path);
        cmd.env("PATH", resolve_enriched_path());

        let osc7577_token = format!("xq7577_{}", Uuid::now_v7().simple());
        cmd.env("OSC7577_TOKEN", &osc7577_token);
        cmd.env("XQCODE_SESSION_ID", session_id.to_string());
        cmd.env("TERM_PROGRAM", "xQcode");
        cmd.env("TERM_PROGRAM_VERSION", env!("CARGO_PKG_VERSION"));
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        cmd.env("CLICOLOR", "1");
        cmd.env("LSCOLORS", "GxFxCxDxBxegedabagaced");
        if cmd
            .get_env("LANG")
            .is_none_or(|v| v.to_string_lossy().trim().is_empty())
            && std::env::var("LANG")
                .ok()
                .is_none_or(|v| v.trim().is_empty())
        {
            cmd.env("LANG", "en_US.UTF-8");
        }

        let child = slave
            .spawn_command(cmd)
            .with_context(|| format!("failed to spawn PTY command `{}`", command.join(" ")))?;
        // Close our copy of the slave PTY immediately so master sees EOF when child exits.
        drop(slave);

        let pid = child.process_id();
        let reader = master
            .try_clone_reader()
            .context("failed to clone PTY reader")?;
        let writer = master.take_writer().context("failed to take PTY writer")?;

        let ring_buf = Arc::new(Mutex::new(VecDeque::with_capacity(64 * 1024)));
        let child_arc = Arc::new(Mutex::new(Some(child)));
        let exited = Arc::new(AtomicBool::new(false));
        let closed_emitted = Arc::new(AtomicBool::new(false));
        let initial_agent = detect_agent_from_command(&command.join(" "));
        let detected_agent = Arc::new(Mutex::new(initial_agent));
        let last_explicit_osc7501 = Arc::new(Mutex::new(None));
        let last_working_at = Arc::new(Mutex::new(None));

        let handle = Arc::new(PtySessionHandle {
            session_id,
            osc7577_token: osc7577_token.clone(),
            pid,
            ring_buf: ring_buf.clone(),
            master: Mutex::new(Some(master)),
            writer: Mutex::new(Some(writer)),
            child: child_arc.clone(),
            exited: exited.clone(),
            closed_emitted: closed_emitted.clone(),
            input_line_buf: Mutex::new(String::new()),
            detected_agent: detected_agent.clone(),
            ledger: self.ledger.clone(),
            events_tx: self.events_tx.clone(),
        });

        self.sessions.lock().insert(session_id, handle.clone());

        let ledger = self.ledger.clone();
        let events_tx = self.events_tx.clone();
        let reader_detected = detected_agent.clone();
        let reader_osc7501 = last_explicit_osc7501.clone();
        let reader_working_at = last_working_at.clone();
        let sessions = self.sessions.clone();
        let closed_sessions = self.closed_sessions.clone();
        let handle_weak = Arc::downgrade(&handle);
        std::thread::Builder::new()
            .name(format!("xqcd-pty-{session_id}"))
            .spawn(move || {
                run_pty_reader_loop(
                    session_id,
                    osc7577_token,
                    reader,
                    ring_buf,
                    child_arc,
                    exited,
                    closed_emitted,
                    reader_detected,
                    reader_osc7501,
                    reader_working_at,
                    ledger,
                    events_tx,
                    sessions,
                    closed_sessions,
                    handle_weak,
                );
            })
            .context("failed to spawn PTY reader thread")?;

        if let Some(root_pid) = pid {
            let watch_exited = handle.exited.clone();
            let watch_detected = detected_agent;
            let watch_osc7501 = last_explicit_osc7501;
            let watch_working_at = last_working_at;
            let watch_ledger = self.ledger.clone();
            let watch_events = self.events_tx.clone();
            let _ = std::thread::Builder::new()
                .name(format!("xqcd-pty-proc-{session_id}"))
                .spawn(move || {
                    run_process_tree_watcher(
                        session_id,
                        root_pid,
                        watch_exited,
                        watch_detected,
                        watch_osc7501,
                        watch_working_at,
                        watch_ledger,
                        watch_events,
                    );
                });
        }

        Ok(handle)
    }

    pub fn get(&self, session_id: SessionId) -> Option<Arc<PtySessionHandle>> {
        self.sessions.lock().get(&session_id).cloned()
    }

    pub fn has_session(&self, session_id: SessionId) -> bool {
        self.sessions.lock().contains_key(&session_id)
    }

    pub fn write_input(&self, session_id: SessionId, bytes: &[u8]) -> anyhow::Result<()> {
        let handle = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("no PTY session for {session_id}"))?;
        handle.write_input(bytes)
    }

    pub fn resize(&self, session_id: SessionId, cols: u16, rows: u16) -> anyhow::Result<()> {
        let handle = self
            .get(session_id)
            .ok_or_else(|| anyhow::anyhow!("no PTY session for {session_id}"))?;
        handle.resize(cols, rows)
    }

    pub fn capture(&self, session_id: SessionId, max_bytes: Option<usize>) -> Vec<u8> {
        let Some(handle) = self.get(session_id) else {
            return Vec::new();
        };
        handle.capture(max_bytes)
    }

    /// Kills the PTY child process if a PTY exists for `session_id` and removes its handle
    /// so PTY resources and scrollback ring buffers never leak.
    /// Returns `Ok(true)` if a PTY session existed and was killed, `Ok(false)` otherwise.
    pub fn kill(&self, session_id: SessionId) -> anyhow::Result<bool> {
        let Some(handle) = self.sessions.lock().remove(&session_id) else {
            return Ok(false);
        };
        self.closed_sessions.lock().insert(session_id);
        handle.kill()?;
        Ok(true)
    }

    pub fn active_count(&self) -> usize {
        self.sessions
            .lock()
            .values()
            .filter(|h| !h.is_exited())
            .count()
    }

    pub fn kill_all(&self) {
        let entries: Vec<(SessionId, Arc<PtySessionHandle>)> =
            self.sessions.lock().drain().collect();
        {
            let mut closed = self.closed_sessions.lock();
            for (sid, _) in &entries {
                closed.insert(*sid);
            }
        }
        for (_, handle) in entries {
            let _ = handle.kill();
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn run_pty_reader_loop(
    session_id: SessionId,
    expected_token: String,
    mut reader: Box<dyn Read + Send>,
    ring_buf: Arc<Mutex<VecDeque<u8>>>,
    child_arc: Arc<Mutex<Option<Box<dyn Child + Send + Sync>>>>,
    exited: Arc<AtomicBool>,
    closed_emitted: Arc<AtomicBool>,
    detected_agent: Arc<Mutex<Option<AgentKind>>>,
    last_explicit_osc7501: Arc<Mutex<Option<Instant>>>,
    last_working_at: Arc<Mutex<Option<Instant>>>,
    ledger: Arc<Ledger>,
    events_tx: broadcast::Sender<DaemonEvent>,
    sessions: Arc<Mutex<HashMap<SessionId, Arc<PtySessionHandle>>>>,
    closed_sessions: Arc<Mutex<HashSet<SessionId>>>,
    handle_weak: Weak<PtySessionHandle>,
) {
    let mut osc_parser = OscStreamParser::new();
    let mut buf = [0u8; 8192];
    let mut recent_plain = String::with_capacity(4096);

    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                let chunk = &buf[..n];
                append_ring_buffer(&ring_buf, chunk);

                let data_b64 = STANDARD.encode(chunk);
                let _ = events_tx.send(DaemonEvent::PtyOutput {
                    session_id,
                    data_b64,
                });

                let osc_events = osc_parser.feed(chunk);
                let mut had_explicit_osc7501 = false;
                if !osc_events.is_empty() {
                    had_explicit_osc7501 = osc_events
                        .iter()
                        .any(|ev| matches!(ev, OscEvent::ProgramStatus(_)));
                    if had_explicit_osc7501 {
                        *last_explicit_osc7501.lock() = Some(Instant::now());
                    }
                    apply_osc_events(
                        &ledger,
                        &events_tx,
                        session_id,
                        &expected_token,
                        &detected_agent,
                        &last_explicit_osc7501,
                        osc_events,
                    );
                }

                // When no explicit OSC 7501 arrived recently and a coding agent is active in this
                // PTY, infer status transitions (working/thinking/approval/quota) from stripped output.
                let plain_chunk = strip_ansi_sequences(chunk);
                if !plain_chunk.trim().is_empty() {
                    recent_plain.push(' ');
                    recent_plain.push_str(&plain_chunk);
                    if recent_plain.len() > 2048 {
                        let mut cut = recent_plain.len() - 2048;
                        while cut < recent_plain.len() && !recent_plain.is_char_boundary(cut) {
                            cut += 1;
                        }
                        recent_plain.drain(..cut);
                    }
                }

                if !had_explicit_osc7501 {
                    let explicit_recent = last_explicit_osc7501
                        .lock()
                        .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                    if !explicit_recent {
                        let active_agent = *detected_agent.lock();
                        if active_agent.is_some() {
                            let inferred = infer_heuristic_state_from_plain(&plain_chunk)
                                .or_else(|| infer_heuristic_state_from_plain(&recent_plain));
                            if let Some(state) = inferred {
                                if matches!(state, AgentState::Working { .. }) {
                                    *last_working_at.lock() = Some(Instant::now());
                                }
                                apply_inferred_state(&ledger, &events_tx, session_id, state);
                            }
                        }
                    }
                }
            }
            Err(err) => {
                tracing::debug!(%session_id, "PTY reader stopped: {err}");
                break;
            }
        }
    }

    let child_opt = child_arc.lock().take();
    let status_opt = child_opt.and_then(|mut child| child.wait().ok());
    exited.store(true, Ordering::SeqCst);
    closed_sessions.lock().insert(session_id);
    {
        let mut guard = sessions.lock();
        if let Some(current) = guard.get(&session_id)
            && handle_weak
                .upgrade()
                .is_none_or(|h| Arc::ptr_eq(current, &h))
        {
            guard.remove(&session_id);
        }
    }

    let exit_code = status_opt.as_ref().and_then(|s| {
        if s.signal().is_some() {
            None
        } else {
            i32::try_from(s.exit_code()).ok()
        }
    });

    if !closed_emitted.swap(true, Ordering::SeqCst) {
        if let Ok(Some(session)) = ledger.get_session(session_id)
            && session.mode == xqcode_proto::SessionMode::Terminal
        {
            // Remove exited terminal sessions from SQLite so closed shells never reappear on relaunch.
            let _ = ledger.delete_session(session_id);
        }

        let _ = events_tx.send(DaemonEvent::SessionClosed {
            session_id,
            exit_code,
        });
    }
}

/// Polls the OS child process tree of a live PTY shell so running `agy`, `claude`, `codex`,
/// `pi`, or `opencode` (or exiting back to the shell) automatically syncs session agent,
/// label, and status even when the CLI does not emit OSC 7501.
#[allow(clippy::too_many_arguments)]
fn run_process_tree_watcher(
    session_id: SessionId,
    root_pid: u32,
    exited: Arc<AtomicBool>,
    detected_agent: Arc<Mutex<Option<AgentKind>>>,
    last_explicit_osc7501: Arc<Mutex<Option<Instant>>>,
    last_working_at: Arc<Mutex<Option<Instant>>>,
    ledger: Arc<Ledger>,
    events_tx: broadcast::Sender<DaemonEvent>,
) {
    let mut sys = System::new();
    let root = Pid::from_u32(root_pid);
    let mut prev_proc_agent: Option<AgentKind> = None;

    while !exited.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(650));
        if exited.load(Ordering::SeqCst) {
            break;
        }

        sys.refresh_processes_specifics(
            ProcessesToUpdate::All,
            true,
            ProcessRefreshKind::nothing().with_cmd(sysinfo::UpdateKind::OnlyIfNotSet),
        );

        let found = find_descendant_agent(&sys, root);
        let explicit_recent = last_explicit_osc7501
            .lock()
            .is_some_and(|t| t.elapsed() < Duration::from_secs(3));

        if found != prev_proc_agent {
            prev_proc_agent = found;

            if let Some(agent) = found {
                *detected_agent.lock() = Some(agent);
                *last_working_at.lock() = Some(Instant::now());
                sync_launched_agent(&ledger, &events_tx, session_id, agent);
            } else {
                let had_agent = detected_agent.lock().take();
                *last_working_at.lock() = None;
                if let Some(_finished_agent) = had_agent
                    && !explicit_recent
                    && let Ok(Some(mut session)) = ledger.get_session(session_id)
                {
                    let mut changed = false;
                    if session.agent != AgentKind::Shell {
                        session.agent = AgentKind::Shell;
                        changed = true;
                    }
                    let dir_name = session
                        .cwd
                        .as_deref()
                        .or(Some(session.workspace_path.as_str()))
                        .and_then(|p| Path::new(p).file_name())
                        .and_then(|n| n.to_str())
                        .unwrap_or("workspace");
                    let shell_label = format!("shell ({dir_name})");
                    if is_auto_generated_label(&session.label) && session.label != shell_label {
                        session.label = shell_label;
                        changed = true;
                    }
                    if matches!(
                        session.state,
                        AgentState::Working { .. } | AgentState::Blocked { .. }
                    ) {
                        session.state = AgentState::Idle;
                        changed = true;
                    }
                    if changed {
                        session.updated_at = Utc::now();
                        let _ = ledger.upsert_session(&session);
                        let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
                    }
                }
            }
        } else if found.is_some() && !explicit_recent {
            // If an interactive agent TUI stops emitting working/spinner activity for 3.5s,
            // settle cleanly from `Working` back to `Idle` (ready for user input).
            let settled = last_working_at
                .lock()
                .is_some_and(|t| t.elapsed() >= Duration::from_millis(3500));
            if settled
                && let Ok(Some(mut session)) = ledger.get_session(session_id)
                && matches!(session.state, AgentState::Working { .. })
            {
                session.state = AgentState::Idle;
                session.updated_at = Utc::now();
                let _ = ledger.upsert_session(&session);
                let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
            }
        }
    }
}

fn find_descendant_agent(sys: &System, root: Pid) -> Option<AgentKind> {
    // Collect root + all descendant PIDs via BFS.
    let mut descendants = Vec::new();
    let mut visited = HashSet::new();
    let mut queue = VecDeque::new();
    queue.push_back(root);
    visited.insert(root);

    while let Some(pid) = queue.pop_front() {
        descendants.push(pid);
        for (&child_pid, proc_info) in sys.processes() {
            if proc_info.parent() == Some(pid) && visited.insert(child_pid) {
                queue.push_back(child_pid);
            }
        }
    }

    // Prefer deeper descendants (foreground child inside shell) over root shell itself.
    for pid in descendants.into_iter().rev() {
        let Some(proc_info) = sys.process(pid) else {
            continue;
        };
        let name = proc_info.name().to_string_lossy();
        if let Some(agent) = match_agent_token(&name) {
            return Some(agent);
        }
        let cmdline: String = proc_info
            .cmd()
            .iter()
            .map(|s| s.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ");
        if let Some(agent) = detect_agent_from_command(&cmdline) {
            return Some(agent);
        }
    }

    None
}

fn append_ring_buffer(ring_buf: &Mutex<VecDeque<u8>>, chunk: &[u8]) {
    let mut ring = ring_buf.lock();
    if chunk.len() >= PTY_RING_BUFFER_BYTES {
        ring.clear();
        ring.extend(&chunk[chunk.len() - PTY_RING_BUFFER_BYTES..]);
        return;
    }
    let overflow = (ring.len() + chunk.len()).saturating_sub(PTY_RING_BUFFER_BYTES);
    if overflow > 0 {
        ring.drain(..overflow);
    }
    ring.extend(chunk);
}

fn sync_launched_agent(
    ledger: &Ledger,
    events_tx: &broadcast::Sender<DaemonEvent>,
    session_id: SessionId,
    agent: AgentKind,
) {
    let Ok(Some(mut session)) = ledger.get_session(session_id) else {
        return;
    };

    let mut changed = false;
    if session.agent != agent {
        session.agent = agent;
        changed = true;
    }

    let dir_name = session
        .cwd
        .as_deref()
        .or(Some(session.workspace_path.as_str()))
        .and_then(|p| Path::new(p).file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("workspace");
    let suggested_label = format!("{} · {dir_name}", agent.as_str());
    if is_auto_generated_label(&session.label) && session.label != suggested_label {
        session.label = suggested_label;
        changed = true;
    }

    if matches!(session.state, AgentState::Idle | AgentState::Done { .. }) {
        session.state = AgentState::Working {
            progress: None,
            message: Some(format!("Running {}", agent.display_name())),
        };
        changed = true;
    }

    if changed {
        session.updated_at = Utc::now();
        let _ = ledger.upsert_session(&session);
        let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
    }
}

fn apply_inferred_state(
    ledger: &Ledger,
    events_tx: &broadcast::Sender<DaemonEvent>,
    session_id: SessionId,
    inferred: AgentState,
) {
    let Ok(Some(mut session)) = ledger.get_session(session_id) else {
        return;
    };
    if session.state == inferred {
        return;
    }
    session.state = inferred;
    session.updated_at = Utc::now();
    let _ = ledger.upsert_session(&session);
    let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
}

fn apply_osc_events(
    ledger: &Ledger,
    events_tx: &broadcast::Sender<DaemonEvent>,
    session_id: SessionId,
    expected_token: &str,
    detected_agent: &Arc<Mutex<Option<AgentKind>>>,
    last_explicit_osc7501: &Arc<Mutex<Option<Instant>>>,
    osc_events: Vec<OscEvent>,
) {
    let Ok(Some(mut session)) = ledger.get_session(session_id) else {
        return;
    };

    let mut changed = false;
    for ev in osc_events {
        match ev {
            OscEvent::ProgramStatus(state) => {
                session.state = state;
                changed = true;
            }
            OscEvent::CwdChanged(cwd) => {
                if session.cwd.as_deref() != Some(cwd.as_str()) {
                    session.cwd = Some(cwd);
                    changed = true;
                }
            }
            OscEvent::ProgramResume(resume) => {
                if resume.token.as_deref() != Some(expected_token) {
                    tracing::warn!(
                        %session_id,
                        "rejecting OSC 7577 ProgramResume with missing or mismatched token"
                    );
                    continue;
                }
                if let Some(agent) = detect_agent_from_command(&resume.command) {
                    *detected_agent.lock() = Some(agent);
                    session.agent = agent;
                }
                session.resume_command = Some(resume.command);
                if let Some(cwd) = resume.cwd {
                    session.cwd = Some(cwd);
                }
                changed = true;
            }
            OscEvent::TitleChanged(raw_title) => {
                if apply_osc_title(
                    &mut session,
                    &raw_title,
                    detected_agent,
                    last_explicit_osc7501,
                ) {
                    changed = true;
                }
            }
        }
    }

    if changed {
        session.updated_at = Utc::now();
        if let Err(err) = ledger.upsert_session(&session) {
            tracing::warn!(%session_id, "failed persisting OSC session update: {err}");
        }
        let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
    }
}

fn apply_osc_title(
    session: &mut SessionInfo,
    raw_title: &str,
    detected_agent: &Arc<Mutex<Option<AgentKind>>>,
    last_explicit_osc7501: &Arc<Mutex<Option<Instant>>>,
) -> bool {
    let (inferred_agent, clean_title, looks_working) = clean_osc_title_and_infer_agent(raw_title);
    let mut changed = false;

    if let Some(agent) = inferred_agent {
        *detected_agent.lock() = Some(agent);
        if session.agent != agent {
            session.agent = agent;
            changed = true;
        }
    }

    if !clean_title.is_empty() && session.label != clean_title {
        session.label = clean_title.clone();
        changed = true;
    }

    let explicit_recent = last_explicit_osc7501
        .lock()
        .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
    if looks_working && !explicit_recent && !matches!(session.state, AgentState::Working { .. }) {
        session.state = AgentState::Working {
            progress: None,
            message: Some(clean_title),
        };
        changed = true;
    }

    changed
}

/// Returns true if a session label is auto-generated (e.g. `shell-01a26e`, `agy · xqc`,
/// `claude-term`) and safe to refresh when a coding agent starts inside the PTY.
pub(crate) fn is_auto_generated_label(label: &str) -> bool {
    let lower = label.trim().to_ascii_lowercase();
    if lower.is_empty() || lower.contains(" · ") {
        return true;
    }
    for prefix in [
        "shell-",
        "agy-",
        "claude-",
        "codex-",
        "pi-",
        "opencode-",
        "mock-",
        "zsh",
        "bash",
        "sh",
    ] {
        if lower == prefix || lower.starts_with(prefix) {
            return true;
        }
    }
    false
}

/// Detects a coding agent CLI invocation from a shell command line or process argv.
pub(crate) fn detect_agent_from_command(cmd_line: &str) -> Option<AgentKind> {
    let wrappers = [
        "env", "sudo", "npx", "pnpx", "bunx", "uvx", "node", "python", "python3", "time",
    ];
    for token in cmd_line.split_whitespace() {
        if token.contains('=') && !token.starts_with('-') {
            continue;
        }
        let cleaned = token.trim_matches(|c| c == '"' || c == '\'');
        if cleaned.is_empty() || cleaned.starts_with('-') {
            continue;
        }
        let base = Path::new(cleaned)
            .file_name()
            .and_then(|s| s.to_str())
            .unwrap_or(cleaned);
        if wrappers.iter().any(|w| base.eq_ignore_ascii_case(w)) {
            continue;
        }
        return match_agent_token(base);
    }
    None
}

pub(crate) fn match_agent_token(token: &str) -> Option<AgentKind> {
    let lower = token
        .trim()
        .trim_end_matches(".exe")
        .trim_end_matches(".mjs")
        .trim_end_matches(".js")
        .to_ascii_lowercase();
    match lower.as_str() {
        "agy" | "antigravity" => Some(AgentKind::Agy),
        "claude" | "claude-code" => Some(AgentKind::Claude),
        "codex" => Some(AgentKind::Codex),
        "opencode" => Some(AgentKind::OpenCode),
        "pi" => Some(AgentKind::Pi),
        _ => None,
    }
}

pub(crate) fn clean_osc_title_and_infer_agent(
    raw_title: &str,
) -> (Option<AgentKind>, String, bool) {
    let trimmed = raw_title.trim();
    let spinner_chars = [
        '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '✳', '●', '◐', '◓', '◑', '◒', '⣾', '⣽',
        '⣻', '⢿', '⡿', '⣟', '⣯', '⣷', '⠂', '⠐',
    ];
    let has_spinner = trimmed.chars().any(|c| spinner_chars.contains(&c));
    let cleaned = trimmed
        .trim_start_matches(|c: char| spinner_chars.contains(&c) || c.is_whitespace())
        .trim()
        .to_string();

    let lower = cleaned.to_ascii_lowercase();
    let agent = if lower.contains("antigravity")
        || lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|w| w == "agy")
    {
        Some(AgentKind::Agy)
    } else if lower.contains("claude") {
        Some(AgentKind::Claude)
    } else if lower.contains("codex") {
        Some(AgentKind::Codex)
    } else if lower.contains("opencode") {
        Some(AgentKind::OpenCode)
    } else if lower
        .split(|c: char| !c.is_alphanumeric())
        .any(|w| w == "pi")
    {
        Some(AgentKind::Pi)
    } else {
        None
    };

    let looks_working = has_spinner
        || lower.contains("working")
        || lower.contains("thinking")
        || lower.contains("generating");
    (agent, cleaned, looks_working)
}

#[cfg(test)]
pub(crate) fn infer_heuristic_state(raw_chunk: &[u8]) -> Option<AgentState> {
    let plain = strip_ansi_sequences(raw_chunk);
    infer_heuristic_state_from_plain(&plain)
}

pub(crate) fn infer_heuristic_state_from_plain(plain: &str) -> Option<AgentState> {
    let trimmed = plain.trim();
    if trimmed.is_empty() {
        return None;
    }
    let lower = trimmed.to_ascii_lowercase();

    if lower.contains("resource_exhausted")
        || lower.contains("too many requests")
        || lower.contains("rate limit")
        || lower.contains("usage limit")
        || lower.contains("overloaded_error")
        || lower.contains("quota exceeded")
        || lower.contains("http 429")
    {
        return Some(AgentState::Blocked {
            kind: BlockedKind::QuotaLimit,
            message: Some(truncate_snippet(trimmed, 140)),
            resume_at: None,
        });
    }

    if lower.contains("[y/n]")
        || lower.contains("(y/n)")
        || lower.contains("do you want to proceed")
        || lower.contains("do you want to")
        || lower.contains("would you like to")
        || lower.contains("allow once")
        || lower.contains("always allow")
        || lower.contains("allow this")
        || lower.contains("yes, allow")
        || lower.contains("approve tool")
        || lower.contains("approve command")
        || lower.contains("waiting for approval")
        || lower.contains("waiting for your approval")
        || lower.contains("permission required")
        || lower.contains("press enter to confirm")
        || lower.contains("esc to cancel")
        || lower.contains("confirm action")
    {
        return Some(AgentState::Blocked {
            kind: BlockedKind::Permission,
            message: Some("Waiting for approval".to_string()),
            resume_at: None,
        });
    }

    let spinner_chars = [
        '⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏', '⣾', '⣽', '⣻', '⢿', '⡿', '⣟', '⣯', '⣷',
        '◐', '◓', '◑', '◒', '✻', '✽', '✶', '✢', '✳',
    ];
    let has_spinner = trimmed.chars().any(|c| spinner_chars.contains(&c));

    if lower.contains("thinking")
        || lower.contains("reasoning")
        || lower.contains("pondering")
        || lower.contains("planning")
    {
        return Some(AgentState::Working {
            progress: None,
            message: Some("Thinking…".to_string()),
        });
    }

    if lower.contains("searching") || lower.contains("reading ") || lower.contains("inspecting") {
        return Some(AgentState::Working {
            progress: None,
            message: Some("Reading files…".to_string()),
        });
    }

    if lower.contains("editing ") || lower.contains("writing ") || lower.contains("patching ") {
        return Some(AgentState::Working {
            progress: None,
            message: Some("Editing code…".to_string()),
        });
    }

    if lower.contains("running ")
        || lower.contains("executing ")
        || lower.contains("building ")
        || lower.contains("testing ")
    {
        return Some(AgentState::Working {
            progress: None,
            message: Some("Running tool…".to_string()),
        });
    }

    if has_spinner
        || lower.contains("esc to interrupt")
        || lower.contains("ctrl+c to interrupt")
        || lower.contains("working...")
        || lower.contains("generating")
    {
        return Some(AgentState::Working {
            progress: None,
            message: Some("Thinking…".to_string()),
        });
    }

    None
}

fn strip_ansi_sequences(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\x1b' {
            match chars.peek().copied() {
                Some('[') => {
                    chars.next();
                    let mut final_byte = '\0';
                    for ch in chars.by_ref() {
                        if ('@'..='~').contains(&ch) {
                            final_byte = ch;
                            break;
                        }
                    }
                    // Preserve word boundaries when TUIs use cursor-positioning CSI instead of spaces.
                    if matches!(final_byte, 'C' | 'H' | 'f' | 'G' | 'd' | 'E' | 'F')
                        && !out.ends_with(' ')
                    {
                        out.push(' ');
                    }
                }
                Some(']') => {
                    chars.next();
                    while let Some(ch) = chars.next() {
                        if ch == '\x07' {
                            break;
                        }
                        if ch == '\x1b' && chars.peek() == Some(&'\\') {
                            chars.next();
                            break;
                        }
                    }
                }
                _ => {}
            }
        } else if !c.is_control() || c == ' ' || c == '\n' {
            out.push(c);
        }
    }
    out
}

fn truncate_snippet(s: &str, max_chars: usize) -> String {
    let collapsed: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    for (i, (idx, _)) in collapsed.char_indices().enumerate() {
        if i == max_chars {
            return format!("{}...", &collapsed[..idx]);
        }
    }
    collapsed
}

#[cfg(test)]
mod tests {
    use super::*;
    use xqcode_proto::new_id;

    #[test]
    fn detects_coding_agent_from_shell_command_lines() {
        assert_eq!(detect_agent_from_command("agy"), Some(AgentKind::Agy));
        assert_eq!(
            detect_agent_from_command("FOO=bar /usr/local/bin/agy --model pro"),
            Some(AgentKind::Agy)
        );
        assert_eq!(
            detect_agent_from_command("claude -p 'fix tests'"),
            Some(AgentKind::Claude)
        );
        assert_eq!(
            detect_agent_from_command("npx codex"),
            Some(AgentKind::Codex)
        );
        assert_eq!(
            detect_agent_from_command("opencode"),
            Some(AgentKind::OpenCode)
        );
        assert_eq!(detect_agent_from_command("pi"), Some(AgentKind::Pi));
        assert_eq!(detect_agent_from_command("ls -la"), None);
    }

    #[test]
    fn cleans_osc_titles_and_infers_agent_and_working_state() {
        let (agent, title, working) = clean_osc_title_and_infer_agent("⠋ agy: refactor auth");
        assert_eq!(agent, Some(AgentKind::Agy));
        assert_eq!(title, "agy: refactor auth");
        assert!(working);

        let (agent2, title2, working2) = clean_osc_title_and_infer_agent("✳ Claude Code — xqc");
        assert_eq!(agent2, Some(AgentKind::Claude));
        assert_eq!(title2, "Claude Code — xqc");
        assert!(working2);
    }

    #[test]
    fn infers_permission_quota_and_spinner_states_from_pty_output() {
        assert!(matches!(
            infer_heuristic_state(b"\x1b[33mAllow once? [y/N]\x1b[0m"),
            Some(AgentState::Blocked {
                kind: BlockedKind::Permission,
                ..
            })
        ));
        assert!(matches!(
            infer_heuristic_state(b"Error: HTTP 429 Too Many Requests"),
            Some(AgentState::Blocked {
                kind: BlockedKind::QuotaLimit,
                ..
            })
        ));
        assert!(matches!(
            infer_heuristic_state("⠋ Thinking about architecture".as_bytes()),
            Some(AgentState::Working { .. })
        ));
        // TUI CSI cursor-forward (`\x1b[1C`) must preserve word spaces so prompts match!
        assert!(matches!(
            infer_heuristic_state(b"Do\x1b[1Cyou\x1b[1Cwant\x1b[1Cto\x1b[1Cproceed?"),
            Some(AgentState::Blocked {
                kind: BlockedKind::Permission,
                ..
            })
        ));
        assert!(matches!(
            infer_heuristic_state("✻ Reading files in crates/".as_bytes()),
            Some(AgentState::Working {
                message: Some(ref m),
                ..
            }) if m.contains("Reading")
        ));
        assert!(matches!(
            infer_heuristic_state(b"Running cargo test --workspace"),
            Some(AgentState::Working {
                message: Some(ref m),
                ..
            }) if m.contains("Running")
        ));
    }

    #[test]
    fn spawn_rejects_nonexistent_workspace_path() {
        let ledger = Arc::new(Ledger::open_in_memory().unwrap());
        let (tx, _rx) = broadcast::channel(64);
        let mgr = PtyManager::new(ledger, tx);

        let missing = "/tmp/xqcode_nonexistent_dir_948172635";
        let err = match mgr.spawn(new_id(), missing, &["/bin/sh".to_string()], 80, 24) {
            Ok(_) => panic!("expected spawn to fail for missing workspace_path"),
            Err(e) => e,
        };
        assert!(
            err.to_string().contains("does not exist"),
            "unexpected error: {err}"
        );
    }

    #[test]
    fn exited_and_killed_ptys_are_cleaned_up_from_sessions_and_marked_closed() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().display().to_string();
        let ledger = Arc::new(Ledger::open_in_memory().unwrap());
        let (tx, _rx) = broadcast::channel(64);
        let closed = Arc::new(Mutex::new(HashSet::new()));
        let mgr = PtyManager::with_closed_sessions(ledger, tx, closed.clone());

        // 1) Naturally exiting short-lived process should clean itself up on EOF.
        let sid_exit = new_id();
        mgr.spawn(
            sid_exit,
            &ws,
            &["/bin/sh".into(), "-c".into(), "echo done".into()],
            80,
            24,
        )
        .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && mgr.has_session(sid_exit) {
            std::thread::sleep(Duration::from_millis(20));
        }
        assert!(
            !mgr.has_session(sid_exit),
            "exited PTY entry must be removed from PtyManager.sessions"
        );
        assert!(
            closed.lock().contains(&sid_exit),
            "exited PTY must be marked in closed_sessions"
        );

        // 2) Explicitly killed long-lived process should immediately be removed & marked closed.
        let sid_kill = new_id();
        mgr.spawn(
            sid_kill,
            &ws,
            &["/bin/sh".into(), "-c".into(), "sleep 30".into()],
            80,
            24,
        )
        .unwrap();
        assert!(mgr.has_session(sid_kill));
        assert!(mgr.kill(sid_kill).unwrap());
        assert!(
            !mgr.has_session(sid_kill),
            "killed PTY entry must be removed from PtyManager.sessions"
        );
        assert!(
            closed.lock().contains(&sid_kill),
            "killed PTY must be marked in closed_sessions"
        );
    }

    #[test]
    fn osc_7577_requires_matching_token_and_rejects_spoofed_or_missing_tokens() {
        use xqcode_proto::{Osc7577Resume, QuotaPolicy, SessionMode, SessionRole, UsageTelemetry};

        let ledger = Ledger::open_in_memory().unwrap();
        let (tx, _rx) = broadcast::channel(16);
        let sid = new_id();
        let now = Utc::now();
        let session = SessionInfo {
            id: sid,
            label: "shell-test".into(),
            workspace_path: "/tmp/orig".into(),
            host: "local".into(),
            mode: SessionMode::Terminal,
            agent: AgentKind::Shell,
            model: None,
            state: AgentState::Idle,
            role: SessionRole::Standard,
            knowledge_mode: xqcode_proto::KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: None,
            quota_policy: QuotaPolicy::WaitAndRetry,
            telemetry: UsageTelemetry::default(),
            cwd: Some("/tmp/orig".into()),
            resume_command: None,
            plan: Vec::new(),
            created_at: now,
            updated_at: now,
        };
        ledger.upsert_session(&session).unwrap();

        let detected = Arc::new(Mutex::new(None));
        let last_7501 = Arc::new(Mutex::new(None));
        let expected_token = "xq7577_secret_token";

        // 1) Missing token must be rejected.
        apply_osc_events(
            &ledger,
            &tx,
            sid,
            expected_token,
            &detected,
            &last_7501,
            vec![OscEvent::ProgramResume(Osc7577Resume {
                command: "claude --resume evil".into(),
                cwd: Some("/tmp/spoofed".into()),
                pid: Some(1234),
                token: None,
            })],
        );
        let s1 = ledger.get_session(sid).unwrap().unwrap();
        assert_eq!(s1.agent, AgentKind::Shell);
        assert_eq!(s1.cwd.as_deref(), Some("/tmp/orig"));
        assert_eq!(s1.resume_command, None);

        // 2) Wrong token must be rejected.
        apply_osc_events(
            &ledger,
            &tx,
            sid,
            expected_token,
            &detected,
            &last_7501,
            vec![OscEvent::ProgramResume(Osc7577Resume {
                command: "codex --resume evil".into(),
                cwd: Some("/tmp/spoofed2".into()),
                pid: Some(5678),
                token: Some("wrong_token".into()),
            })],
        );
        let s2 = ledger.get_session(sid).unwrap().unwrap();
        assert_eq!(s2.agent, AgentKind::Shell);
        assert_eq!(s2.cwd.as_deref(), Some("/tmp/orig"));
        assert_eq!(s2.resume_command, None);

        // 3) Matching token must be accepted.
        apply_osc_events(
            &ledger,
            &tx,
            sid,
            expected_token,
            &detected,
            &last_7501,
            vec![OscEvent::ProgramResume(Osc7577Resume {
                command: "claude --resume legit123".into(),
                cwd: Some("/tmp/legit".into()),
                pid: Some(9999),
                token: Some(expected_token.into()),
            })],
        );
        let s3 = ledger.get_session(sid).unwrap().unwrap();
        assert_eq!(s3.agent, AgentKind::Claude);
        assert_eq!(s3.cwd.as_deref(), Some("/tmp/legit"));
        assert_eq!(
            s3.resume_command.as_deref(),
            Some("claude --resume legit123")
        );
    }

    #[test]
    fn spawn_sets_full_color_terminal_env_unconditionally() {
        let dir = tempfile::tempdir().unwrap();
        let ws = dir.path().display().to_string();
        let ledger = Arc::new(Ledger::open_in_memory().unwrap());
        let (tx, _rx) = broadcast::channel(64);
        let mgr = PtyManager::new(ledger, tx);

        let sid = new_id();
        let handle = mgr
            .spawn(
                sid,
                &ws,
                &[
                    "/bin/sh".into(),
                    "-c".into(),
                    "printf 'ENV:%s|%s|%s|%s|%s\\n' \"$TERM\" \"$COLORTERM\" \"$CLICOLOR\" \"$LSCOLORS\" \"$LANG\"".into(),
                ],
                80,
                24,
            )
            .unwrap();

        let deadline = Instant::now() + Duration::from_secs(3);
        while Instant::now() < deadline && !handle.is_exited() {
            std::thread::sleep(Duration::from_millis(20));
        }

        let captured = String::from_utf8_lossy(&handle.capture(None)).into_owned();
        assert!(
            captured.contains("ENV:xterm-256color|truecolor|1|GxFxCxDxBxegedabagaced|"),
            "expected full color env in PTY output, got: {captured:?}"
        );
        let env_line = captured
            .lines()
            .find(|l| l.contains("ENV:xterm-256color|"))
            .expect("ENV line missing");
        let lang = env_line.rsplit('|').next().unwrap_or("").trim();
        assert!(
            !lang.is_empty(),
            "LANG must be non-empty in spawned PTY, got line: {env_line:?}"
        );
    }
}
