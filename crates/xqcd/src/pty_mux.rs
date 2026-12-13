use anyhow::{Context, bail};
use base64::{Engine as _, engine::general_purpose::STANDARD};
use chrono::Utc;
use parking_lot::Mutex;
use portable_pty::{Child, CommandBuilder, MasterPty, PtyPair, PtySize, native_pty_system};
use std::collections::{HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use tokio::sync::broadcast;
use uuid::Uuid;
use xqcode_core::Ledger;
use xqcode_proto::{AgentState, DaemonEvent, OscEvent, OscStreamParser, SessionId};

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
}

impl PtyManager {
    pub fn new(ledger: Arc<Ledger>, events_tx: broadcast::Sender<DaemonEvent>) -> Self {
        Self {
            ledger,
            events_tx,
            sessions: Arc::new(Mutex::new(HashMap::new())),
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

        let mut cmd = CommandBuilder::new(&command[0]);
        if command.len() > 1 {
            cmd.args(&command[1..]);
        }
        if !workspace_path.trim().is_empty() && Path::new(workspace_path).is_dir() {
            cmd.cwd(workspace_path);
        }

        let osc7577_token = format!("xq7577_{}", Uuid::now_v7().simple());
        cmd.env("OSC7577_TOKEN", &osc7577_token);
        cmd.env("XQCODE_SESSION_ID", session_id.to_string());
        if cmd.get_env("TERM").is_none() {
            cmd.env("TERM", "xterm-256color");
        }
        if cmd.get_env("COLORTERM").is_none() {
            cmd.env("COLORTERM", "truecolor");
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
            events_tx: self.events_tx.clone(),
        });

        self.sessions.lock().insert(session_id, handle.clone());

        let ledger = self.ledger.clone();
        let events_tx = self.events_tx.clone();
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
                    ledger,
                    events_tx,
                );
            })
            .context("failed to spawn PTY reader thread")?;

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

    /// Kills the PTY child process if a PTY exists for `session_id`.
    /// Returns `Ok(true)` if a PTY session existed and was killed, `Ok(false)` otherwise.
    pub fn kill(&self, session_id: SessionId) -> anyhow::Result<bool> {
        let Some(handle) = self.get(session_id) else {
            return Ok(false);
        };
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
        let handles: Vec<Arc<PtySessionHandle>> = self.sessions.lock().values().cloned().collect();
        for handle in handles {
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
    ledger: Arc<Ledger>,
    events_tx: broadcast::Sender<DaemonEvent>,
) {
    let mut osc_parser = OscStreamParser::new();
    let mut buf = [0u8; 8192];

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
                if !osc_events.is_empty() {
                    apply_osc_events(&ledger, &events_tx, session_id, &expected_token, osc_events);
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

    let exit_code = status_opt.as_ref().and_then(|s| {
        if s.signal().is_some() {
            None
        } else {
            i32::try_from(s.exit_code()).ok()
        }
    });

    if !closed_emitted.swap(true, Ordering::SeqCst) {
        if let Ok(Some(mut session)) = ledger.get_session(session_id)
            && matches!(session.state, AgentState::Idle | AgentState::Working { .. })
        {
            session.state = if exit_code == Some(0) {
                AgentState::Done {
                    summary: Some("Process exited with status 0".to_string()),
                }
            } else {
                let msg = status_opt
                    .as_ref()
                    .map(ToString::to_string)
                    .unwrap_or_else(|| "PTY process exited".to_string());
                AgentState::Error { message: msg }
            };
            session.updated_at = Utc::now();
            let _ = ledger.upsert_session(&session);
            let _ = events_tx.send(DaemonEvent::SessionUpdated { session });
        }

        let _ = events_tx.send(DaemonEvent::SessionClosed {
            session_id,
            exit_code,
        });
    }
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

fn apply_osc_events(
    ledger: &Ledger,
    events_tx: &broadcast::Sender<DaemonEvent>,
    session_id: SessionId,
    expected_token: &str,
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
                session.cwd = Some(cwd);
                changed = true;
            }
            OscEvent::ProgramResume(resume) => {
                if let Some(ref tok) = resume.token
                    && tok != expected_token
                {
                    tracing::debug!(
                        %session_id,
                        "OSC 7577 token differed from injected OSC7577_TOKEN"
                    );
                }
                session.resume_command = Some(resume.command);
                if let Some(cwd) = resume.cwd {
                    session.cwd = Some(cwd);
                }
                changed = true;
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
