use crate::daemon_bridge::{BridgeNotification, DaemonBridge};
use crate::state::{RightTab, WorkspaceState};
use crate::terminal::TerminalPaneState;
use crate::theme::CursorStyle;
use crate::views;
use gpui::{
    App, ClipboardItem, Context, FocusHandle, Focusable, IntoElement, KeyDownEvent,
    PathPromptOptions, Render, ScrollEvent, ScrollHandle, Subscription, Task, Window,
};
use std::path::Path;
use std::time::Duration;
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, DaemonEvent, SessionId, SessionMode, SwarmId, SwarmPattern,
};

pub struct XqcodeApp {
    pub state: WorkspaceState,
    pub bridge: DaemonBridge,
    pub focus_handle: FocusHandle,
    pub chat_scroll: ScrollHandle,
    pub diff_scroll: ScrollHandle,
    pub sidebar_scroll: ScrollHandle,
    pub last_terminal_size: (u16, u16),
    pending_initial_prompt: Option<String>,
    poll_task: Option<Task<()>>,
    _quit_sub: Subscription,
}

impl Focusable for XqcodeApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for XqcodeApp {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_terminal_viewport_size(window);
        views::render_workspace(self, cx)
    }
}

impl XqcodeApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_path = default_workspace_path();
        let state = WorkspaceState::new(workspace_path);
        let bridge = DaemonBridge::connect_default(state.workspace_path.clone());
        Self::new_with_state(bridge, state, true, window, cx)
    }

    pub fn new_headless_test(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_path = default_workspace_path();
        let state = WorkspaceState::new_with_projects(workspace_path, Vec::new(), false);
        let bridge = DaemonBridge::disconnected_mock();
        Self::new_with_state(bridge, state, false, window, cx)
    }

    pub fn new_with_bridge(
        bridge: DaemonBridge,
        workspace_path: String,
        start_polling: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let state = WorkspaceState::new_with_projects(workspace_path, Vec::new(), false);
        Self::new_with_state(bridge, state, start_polling, window, cx)
    }

    fn new_with_state(
        bridge: DaemonBridge,
        state: WorkspaceState,
        start_polling: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let quit_sub = cx.on_app_quit(|this, _cx| {
            this.poll_task = None;
            std::future::ready(())
        });

        let poll_task = if start_polling {
            Some(cx.spawn(async move |this, cx| {
                let mut tick: u32 = 0;
                loop {
                    cx.background_executor()
                        .timer(Duration::from_millis(50))
                        .await;
                    tick = tick.wrapping_add(1);
                    let res = this.update(cx, |app, cx| {
                        let had_notes = app.drain_bridge_notifications();
                        let has_quota_countdown = app.state.sessions.iter().any(|s| {
                            matches!(
                                s.state,
                                AgentState::Blocked {
                                    kind: xqcode_proto::BlockedKind::QuotaLimit,
                                    resume_at: Some(_),
                                    ..
                                }
                            )
                        });
                        // Periodic gentle git status refresh every ~5 seconds while connected.
                        if app.state.daemon_connected && tick.is_multiple_of(100) {
                            app.refresh_git_status_quiet();
                        }
                        if had_notes || (has_quota_countdown && tick.is_multiple_of(20)) {
                            cx.notify();
                        }
                    });
                    if res.is_err() {
                        break;
                    }
                }
            }))
        } else {
            None
        };

        Self {
            state,
            bridge,
            focus_handle,
            chat_scroll: ScrollHandle::new(),
            diff_scroll: ScrollHandle::new(),
            sidebar_scroll: ScrollHandle::new(),
            last_terminal_size: (100, 30),
            pending_initial_prompt: None,
            poll_task,
            _quit_sub: quit_sub,
        }
    }

    fn sync_terminal_viewport_size(&mut self, window: &Window) {
        let vp = window.viewport_size();
        let total_w: f32 = vp.width.into();
        let total_h: f32 = vp.height.into();
        let sidebar_w = if self.state.sidebar_open { 260.0 } else { 0.0 };
        let drawer_w = if self.state.right_panel_open { 368.0 } else { 0.0 };
        let usable_w = (total_w - sidebar_w - drawer_w - 44.0).max(320.0);
        let usable_h = (total_h - 44.0 - 36.0 - 32.0).max(200.0);

        let char_w = (self.state.terminal_prefs.font_size_px * 0.62).max(6.0);
        let row_h = (self.state.terminal_prefs.font_size_px * self.state.terminal_prefs.line_height)
            .max(12.0);
        let cols = ((usable_w / char_w).floor() as u16).clamp(40, 240);
        let rows = ((usable_h / row_h).floor() as u16).clamp(12, 80);

        if (cols, rows) == self.last_terminal_size {
            return;
        }
        self.last_terminal_size = (cols, rows);

        if let Some(session) = self.state.selected_session()
            && session.mode == SessionMode::Terminal
        {
            let sid = session.id;
            if let Some(term) = self.state.terminals.get_mut(&sid) {
                term.resize(cols, rows);
            }
            if self.state.daemon_connected {
                self.bridge.resize_pty(sid, cols, rows);
            }
        }
    }

    pub fn drain_bridge_notifications(&mut self) -> bool {
        let notes = self.bridge.drain_notifications();
        if notes.is_empty() {
            return false;
        }

        let mut should_scroll_chat = false;
        let mut should_refresh_git = false;
        let mut created_session_for_prompt: Option<SessionId> = None;
        let mut newly_selected_session: Option<(SessionId, SessionMode)> = None;

        for note in notes {
            match &note {
                BridgeNotification::ConnectionChanged(true) => {
                    self.bridge.request_refresh_all(&self.state.workspace_path);
                }
                BridgeNotification::SessionLoaded(sess) => {
                    if self.pending_initial_prompt.is_some() && sess.mode == SessionMode::Gui {
                        created_session_for_prompt = Some(sess.id);
                    }
                    newly_selected_session = Some((sess.id, sess.mode));
                }
                BridgeNotification::Event(DaemonEvent::SessionCreated { session }) => {
                    if self.pending_initial_prompt.is_some() && session.mode == SessionMode::Gui {
                        created_session_for_prompt = Some(session.id);
                    }
                }
                BridgeNotification::Event(DaemonEvent::ChatMessageAdded { .. })
                | BridgeNotification::Event(DaemonEvent::MessageDelta { .. }) => {
                    should_scroll_chat = true;
                }
                BridgeNotification::Event(DaemonEvent::SessionUpdated { session }) => {
                    if matches!(session.state, AgentState::Done { .. } | AgentState::Idle) {
                        should_refresh_git = true;
                    }
                }
                BridgeNotification::MessagesLoaded { .. } => {
                    should_scroll_chat = true;
                }
                BridgeNotification::GitStatusLoaded { status, .. } => {
                    // Auto-select first changed file diff if none selected yet.
                    if self.state.selected_diff_file.is_none()
                        && let Some(first) = status.files.first()
                    {
                        self.state
                            .select_diff_file(first.path.clone(), first.staged);
                        let sid = self.state.selected_session_id;
                        self.bridge.get_git_diff(
                            sid,
                            Some(self.state.workspace_path.clone()),
                            Some(first.path.clone()),
                            first.staged,
                        );
                    }
                }
                _ => {}
            }
            self.state.apply_bridge_notification(note);
        }

        if let Some(sid) = created_session_for_prompt
            && let Some(prompt) = self.pending_initial_prompt.take()
        {
            self.state.select_session(sid);
            self.bridge.send_prompt(sid, prompt);
        }

        if let Some((sid, mode)) = newly_selected_session
            && self.state.daemon_connected
        {
            match mode {
                SessionMode::Gui => self.bridge.get_messages(sid),
                SessionMode::Terminal => {
                    let (cols, rows) = self.last_terminal_size;
                    let term = self
                        .state
                        .terminals
                        .entry(sid)
                        .or_insert_with(|| TerminalPaneState::new(cols, rows));
                    term.resize(cols, rows);
                    self.bridge.resize_pty(sid, cols, rows);
                    if !self.state.hydrated_terminals.contains(&sid) {
                        self.bridge.capture_screen(sid, Some(131_072));
                    }
                }
            }
        }

        if should_refresh_git && self.state.daemon_connected {
            self.refresh_git_status_quiet();
        }

        if should_scroll_chat {
            self.chat_scroll.scroll_to_bottom();
        }

        true
    }

    pub fn select_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.state.select_session(id);
        if let Some(session) = self.state.selected_session().cloned() {
            // Sync active project folder with the session's workspace.
            if !session.workspace_path.is_empty()
                && session.workspace_path != "/"
                && session.workspace_path != self.state.workspace_path
            {
                self.state
                    .add_or_select_project(session.workspace_path.clone());
            }
            if self.state.daemon_connected {
                match session.mode {
                    SessionMode::Gui => self.bridge.get_messages(id),
                    SessionMode::Terminal => {
                        let (cols, rows) = self.last_terminal_size;
                        let term = self
                            .state
                            .terminals
                            .entry(id)
                            .or_insert_with(|| TerminalPaneState::new(cols, rows));
                        term.resize(cols, rows);
                        self.bridge.resize_pty(id, cols, rows);
                        if !self.state.hydrated_terminals.contains(&id) {
                            self.bridge.capture_screen(id, Some(131_072));
                        }
                    }
                }
                self.refresh_git_status_quiet();
            }
        }
        self.chat_scroll.scroll_to_bottom();
        cx.notify();
    }

    pub fn start_new_thread_view(&mut self, cx: &mut Context<Self>) {
        self.state.selected_session_id = None;
        self.state.new_session_mode = SessionMode::Gui;
        self.state.status_banner = None;
        cx.notify();
    }

    pub fn start_new_thread_in_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.add_or_select_project(path.clone());
        self.state.selected_session_id = None;
        self.state.new_session_mode = SessionMode::Gui;
        self.state.clear_diff_selection();
        if self.state.daemon_connected {
            self.bridge.get_git_status(None, Some(path.clone()));
            self.bridge.list_skills(path);
        }
        cx.notify();
    }

    pub fn select_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.add_or_select_project(path.clone());
        self.state.clear_diff_selection();
        // If the currently selected session belongs to another project, switch to top thread in this project (or empty composer).
        let current_matches = self
            .state
            .selected_session()
            .is_some_and(|s| s.workspace_path == path);
        if !current_matches {
            self.state.selected_session_id = self
                .state
                .sessions_for_project(&path)
                .first()
                .map(|s| s.id);
        }
        if self.state.daemon_connected {
            self.bridge
                .get_git_status(self.state.selected_session_id, Some(path.clone()));
            self.bridge.list_skills(path);
            if let Some(sid) = self.state.selected_session_id {
                self.bridge.get_messages(sid);
            }
        }
        cx.notify();
    }

    pub fn toggle_project_collapsed(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.toggle_project_collapsed(&path);
        cx.notify();
    }

    pub fn open_project_picker(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Open Project Folder".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                let path_str = first.to_string_lossy().into_owned();
                let _ = this.update(cx, |app, cx| {
                    app.select_project(path_str, cx);
                });
            }
        })
        .detach();
    }

    pub fn reveal_workspace_in_finder(&mut self, cx: &mut Context<Self>) {
        let path = self.active_workspace_dir();
        cx.reveal_path(Path::new(&path));
    }

    pub fn create_session(&mut self, mode: SessionMode, agent: AgentKind, cx: &mut Context<Self>) {
        let effective_agent = if mode == SessionMode::Gui && agent == AgentKind::Shell {
            self.preferred_gui_agent()
        } else {
            agent
        };
        let (cols, rows) = self.last_terminal_size;
        let workspace = self.active_workspace_dir();
        let label = match mode {
            SessionMode::Terminal => Some(if effective_agent == AgentKind::Shell {
                format!("shell ({})", project_basename(&workspace))
            } else {
                format!("{} terminal", effective_agent.as_str())
            }),
            SessionMode::Gui => None,
        };

        self.bridge.create_session(
            label,
            workspace,
            mode,
            effective_agent,
            Some(cols),
            Some(rows),
        );
        if !self.state.daemon_connected {
            self.state.status_banner =
                Some("Starting xqcd daemon — session queued...".to_string());
        }
        cx.notify();
    }

    pub fn create_shell_terminal(&mut self, cx: &mut Context<Self>) {
        self.create_session(SessionMode::Terminal, AgentKind::Shell, cx);
    }

    pub fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let prompt = self.state.composer_clear();
        let trimmed = prompt.trim().to_string();
        if trimmed.is_empty() {
            cx.notify();
            return;
        }

        if let Some(session) = self.state.selected_session().cloned() {
            if session.mode == SessionMode::Terminal {
                let mut bytes = trimmed.into_bytes();
                bytes.push(b'\r');
                self.bridge.send_pty_input(session.id, &bytes);
            } else {
                self.bridge.send_prompt(session.id, trimmed);
                if !self.state.daemon_connected {
                    self.state.status_banner =
                        Some("Connecting to xqcd daemon — prompt queued...".to_string());
                }
            }
        } else {
            // Codex/Claude flow: submitting from the New Thread view creates a real session and immediately sends the prompt.
            let agent = self.preferred_gui_agent();
            if !self.is_provider_installed(agent) && !self.state.providers.is_empty() {
                self.state.status_banner = Some(format!(
                    "{} CLI is not installed on PATH. Pick an installed provider or open a Terminal (⌘T).",
                    agent.display_name()
                ));
                self.state.composer_insert(&trimmed);
                cx.notify();
                return;
            }
            let title = summarize_thread_title(&trimmed);
            let workspace = self.active_workspace_dir();
            let (cols, rows) = self.last_terminal_size;
            self.pending_initial_prompt = Some(trimmed);
            self.bridge.create_session(
                Some(title),
                workspace,
                SessionMode::Gui,
                agent,
                Some(cols),
                Some(rows),
            );
            if !self.state.daemon_connected {
                self.state.status_banner =
                    Some("Starting xqcd daemon — creating thread...".to_string());
            }
        }

        self.chat_scroll.scroll_to_bottom();
        cx.notify();
    }

    pub fn approve_selected_session(&mut self, approved: bool, cx: &mut Context<Self>) {
        let Some(sid) = self.state.selected_session_id else {
            return;
        };
        self.bridge.approve_action(sid, approved, None);
        cx.notify();
    }

    pub fn handoff_selected_session(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        let installed: Vec<AgentKind> = self
            .state
            .providers
            .iter()
            .filter(|p| p.installed && p.agent != session.agent)
            .map(|p| p.agent)
            .collect();
        let Some(&target) = installed.first() else {
            self.state.status_banner =
                Some("No other installed coding provider available for handoff.".to_string());
            cx.notify();
            return;
        };
        self.bridge.handoff_session(
            session.id,
            target,
            None,
            Some("Switched provider from xQcode desktop".to_string()),
        );
        cx.notify();
    }

    pub fn kill_session(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        self.bridge.kill_session(sid);
        self.state.sessions.retain(|s| s.id != sid);
        self.state.terminals.remove(&sid);
        self.state.messages.remove(&sid);
        self.state.streaming_reply.remove(&sid);
        self.state.streaming_thought.remove(&sid);
        if self.state.selected_session_id == Some(sid) {
            self.state.selected_session_id = self
                .state
                .sessions_for_project(&self.state.workspace_path)
                .first()
                .map(|s| s.id);
        }
        cx.notify();
    }

    pub fn kill_selected_session(&mut self, cx: &mut Context<Self>) {
        if let Some(sid) = self.state.selected_session_id {
            self.kill_session(sid, cx);
        }
    }

    pub fn start_installed_swarm(&mut self, cx: &mut Context<Self>) {
        let installed: Vec<AgentKind> = self
            .state
            .providers
            .iter()
            .filter(|p| p.installed)
            .map(|p| p.agent)
            .collect();
        if installed.is_empty() {
            self.state.status_banner = Some(
                "No installed coding CLIs detected (install agy, claude, codex, pi, or opencode)."
                    .to_string(),
            );
            cx.notify();
            return;
        }
        let mission = if !self.state.composer_text.trim().is_empty() {
            self.state.composer_clear().trim().to_string()
        } else {
            format!(
                "Inspect {} and propose improvements",
                project_basename(&self.active_workspace_dir())
            )
        };
        let agents: Vec<AgentKind> = installed.into_iter().take(3).collect();
        self.bridge.start_swarm(
            mission,
            self.active_workspace_dir(),
            SwarmPattern::ParallelFanOut,
            agents,
        );
        self.state.right_panel_open = true;
        self.state.select_right_tab(RightTab::Swarm);
        cx.notify();
    }

    pub fn rollback_swarm(&mut self, swarm_id: SwarmId, cx: &mut Context<Self>) {
        self.bridge.overcooked_rollback(swarm_id);
        cx.notify();
    }

    pub fn sync_hub(&mut self, cx: &mut Context<Self>) {
        self.bridge.sync_hub(self.active_workspace_dir());
        cx.notify();
    }

    pub fn refresh_git_status(&mut self, cx: &mut Context<Self>) {
        self.refresh_git_status_quiet();
        cx.notify();
    }

    fn refresh_git_status_quiet(&mut self) {
        let ws = self.active_workspace_dir();
        let sid = self.state.selected_session_id;
        self.bridge.get_git_status(sid, Some(ws.clone()));
        if let Some((path, staged)) = self.state.selected_diff_file.clone() {
            self.bridge.get_git_diff(sid, Some(ws), Some(path), staged);
        }
    }

    pub fn select_diff_file(&mut self, path: String, staged: bool, cx: &mut Context<Self>) {
        self.state.select_diff_file(path.clone(), staged);
        let ws = self.active_workspace_dir();
        self.bridge
            .get_git_diff(self.state.selected_session_id, Some(ws), Some(path), staged);
        cx.notify();
    }

    pub fn select_all_diff(&mut self, cx: &mut Context<Self>) {
        self.state.selected_diff_file = None;
        self.state.diff_loading = true;
        let ws = self.active_workspace_dir();
        self.bridge
            .get_git_diff(self.state.selected_session_id, Some(ws), None, false);
        cx.notify();
    }

    pub fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_sidebar();
        cx.notify();
    }

    pub fn toggle_right_panel(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_right_panel();
        if self.state.right_panel_open && self.state.daemon_connected {
            self.refresh_git_status_quiet();
        }
        cx.notify();
    }

    pub fn open_changes_drawer(&mut self, cx: &mut Context<Self>) {
        if self.state.right_panel_open && self.state.right_tab == RightTab::Changes {
            self.state.right_panel_open = false;
        } else {
            self.state.right_panel_open = true;
            self.state.select_right_tab(RightTab::Changes);
            if self.state.daemon_connected {
                self.refresh_git_status_quiet();
            }
        }
        cx.notify();
    }

    pub fn select_right_tab(&mut self, tab: RightTab, cx: &mut Context<Self>) {
        self.state.select_right_tab(tab);
        if tab == RightTab::Changes && self.state.daemon_connected {
            self.refresh_git_status_quiet();
        }
        cx.notify();
    }

    pub fn toggle_tool_group(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.state.toggle_tool_group(id);
        cx.notify();
    }

    pub fn cycle_provider(&mut self, cx: &mut Context<Self>) {
        let providers = crate::state::launch_providers();
        let coding: Vec<AgentKind> = providers
            .iter()
            .copied()
            .filter(|&a| a != AgentKind::Shell)
            .collect();
        let installed: Vec<AgentKind> = coding
            .iter()
            .copied()
            .filter(|&a| self.is_provider_installed(a))
            .collect();
        let pool = if !installed.is_empty() {
            &installed
        } else {
            &coding
        };
        let next = pool
            .iter()
            .position(|&a| a == self.state.selected_provider)
            .map(|idx| pool[(idx + 1) % pool.len()])
            .unwrap_or(pool[0]);
        self.state.selected_provider = next;
        cx.notify();
    }

    pub fn select_provider(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        self.state.selected_provider = agent;
        cx.notify();
    }

    pub fn copy_text(&mut self, text: String, label: &str, cx: &mut Context<Self>) {
        cx.write_to_clipboard(ClipboardItem::new_string(text));
        self.state.status_banner = Some(format!("Copied {label} to clipboard."));
        cx.notify();
    }

    pub fn paste_into_terminal(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        if let Some(item) = cx.read_from_clipboard()
            && let Some(text) = item.text()
        {
            let bytes = self
                .state
                .terminals
                .get(&sid)
                .map(|t| t.encode_paste(&text))
                .unwrap_or_else(|| text.into_bytes());
            if let Some(t) = self.state.terminals.get_mut(&sid) {
                t.reset_scroll();
            }
            self.bridge.send_pty_input(sid, &bytes);
            cx.notify();
        }
    }

    pub fn on_terminal_scroll(
        &mut self,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        let delta_y: f32 = match event.delta {
            gpui::ScrollDelta::Lines(pt) => pt.y,
            gpui::ScrollDelta::Pixels(pt) => {
                let py: f32 = pt.y.into();
                py / 18.0
            }
        };
        let lines = delta_y.round() as i32;
        if lines != 0
            && let Some(term) = self.state.terminals.get_mut(&sid)
        {
            term.scroll_display(lines);
            cx.notify();
        }
    }

    fn persist_terminal_prefs(&self) {
        #[cfg(not(test))]
        {
            self.state.terminal_prefs.save();
        }
    }

    pub fn set_terminal_theme(&mut self, theme_id: &str, cx: &mut Context<Self>) {
        self.state.terminal_prefs.theme_id = theme_id.to_string();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn cycle_terminal_theme(&mut self, cx: &mut Context<Self>) {
        self.state.terminal_prefs.theme_id =
            self.state.terminal_prefs.next_theme_id().to_string();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn set_terminal_font(&mut self, font_family: &str, cx: &mut Context<Self>) {
        self.state.terminal_prefs.font_family = font_family.to_string();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn adjust_font_size(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.state.terminal_prefs.font_size_px =
            (self.state.terminal_prefs.font_size_px + delta).clamp(10.0, 24.0);
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn set_line_height(&mut self, line_height: f32, cx: &mut Context<Self>) {
        self.state.terminal_prefs.line_height = line_height.clamp(1.0, 2.0);
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn set_cursor_style(&mut self, style: CursorStyle, cx: &mut Context<Self>) {
        self.state.terminal_prefs.cursor_style = style;
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn toggle_bold_as_bright(&mut self, cx: &mut Context<Self>) {
        self.state.terminal_prefs.bold_as_bright = !self.state.terminal_prefs.bold_as_bright;
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn dismiss_banner(&mut self, cx: &mut Context<Self>) {
        self.state.status_banner = None;
        cx.notify();
    }

    pub fn toggle_command_palette(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_command_palette();
        cx.notify();
    }

    pub fn execute_command_id(&mut self, id: &str, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.command_palette_query.clear();
        match id {
            "new_chat" => self.start_new_thread_view(cx),
            "new_term" => self.create_shell_terminal(cx),
            "open_project" => self.open_project_picker(cx),
            "toggle_sidebar" => self.toggle_sidebar(cx),
            "toggle_changes" => self.open_changes_drawer(cx),
            "refresh_git" => self.refresh_git_status(cx),
            "sync_hub" => self.sync_hub(cx),
            "start_swarm" => self.start_installed_swarm(cx),
            "kill_session" => self.kill_selected_session(cx),
            "tab_prefs" => {
                self.state.right_panel_open = true;
                self.select_right_tab(RightTab::Info, cx);
            }
            "cycle_theme" => self.cycle_terminal_theme(cx),
            "zoom_in" => self.adjust_font_size(1.0, cx),
            "zoom_out" => self.adjust_font_size(-1.0, cx),
            _ => cx.notify(),
        }
    }

    pub fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_lower = event.keystroke.key.to_ascii_lowercase();
        let mods = event.keystroke.modifiers;

        // Global platform (Cmd on macOS) shortcuts.
        if mods.platform {
            match key_lower.as_str() {
                "k" => {
                    self.toggle_command_palette(cx);
                    return;
                }
                "n" => {
                    self.start_new_thread_view(cx);
                    return;
                }
                "t" => {
                    self.create_shell_terminal(cx);
                    return;
                }
                "o" => {
                    self.open_project_picker(cx);
                    return;
                }
                "b" => {
                    self.toggle_sidebar(cx);
                    return;
                }
                "\\" => {
                    self.toggle_right_panel(cx);
                    return;
                }
                "r" => {
                    self.refresh_git_status(cx);
                    return;
                }
                "=" | "+" => {
                    self.adjust_font_size(1.0, cx);
                    return;
                }
                "-" => {
                    self.adjust_font_size(-1.0, cx);
                    return;
                }
                _ => {}
            }
        }

        // Command palette modal input takes precedence.
        if self.state.command_palette_open {
            match key_lower.as_str() {
                "escape" | "esc" => {
                    self.state.command_palette_open = false;
                    cx.notify();
                }
                "up" => {
                    self.state.command_palette_selected =
                        self.state.command_palette_selected.saturating_sub(1);
                    cx.notify();
                }
                "down" => {
                    let count = self.state.filtered_commands().len();
                    if count > 0 {
                        self.state.command_palette_selected =
                            (self.state.command_palette_selected + 1).min(count - 1);
                    }
                    cx.notify();
                }
                "enter" | "return" => {
                    let cmds = self.state.filtered_commands();
                    if let Some(cmd) = cmds.get(self.state.command_palette_selected) {
                        let id = cmd.id;
                        self.execute_command_id(id, cx);
                    }
                }
                "backspace" => {
                    self.state.command_palette_query.pop();
                    self.state.command_palette_selected = 0;
                    cx.notify();
                }
                _ => {
                    if let Some(text) = extract_printable_input(event) {
                        self.state.command_palette_query.push_str(&text);
                        self.state.command_palette_selected = 0;
                        cx.notify();
                    }
                }
            }
            return;
        }

        // Active Terminal session routes keys directly to the real PTY.
        if let Some(session) = self.state.selected_session()
            && session.mode == SessionMode::Terminal
        {
            let sid = session.id;
            if mods.platform {
                match key_lower.as_str() {
                    "v" => {
                        self.paste_into_terminal(cx);
                        return;
                    }
                    "c" => {
                        if let Some(term) = self.state.terminals.get(&sid) {
                            let text = term.visible_lines().join("\n");
                            self.copy_text(text.trim_end().to_string(), "terminal output", cx);
                        }
                        return;
                    }
                    _ => return,
                }
            }
            if mods.shift && key_lower == "pageup" {
                if let Some(term) = self.state.terminals.get_mut(&sid) {
                    term.scroll_display(10);
                    cx.notify();
                }
                return;
            }
            if mods.shift && key_lower == "pagedown" {
                if let Some(term) = self.state.terminals.get_mut(&sid) {
                    term.scroll_display(-10);
                    cx.notify();
                }
                return;
            }
            let encoded = self
                .state
                .terminals
                .get(&sid)
                .and_then(|t| t.encode_key_event_for_term(event))
                .or_else(|| TerminalPaneState::encode_key_event(event));
            if let Some(bytes) = encoded {
                if let Some(term) = self.state.terminals.get_mut(&sid) {
                    term.reset_scroll();
                }
                self.bridge.send_pty_input(sid, &bytes);
                cx.notify();
            }
            return;
        }

        // Composer clipboard & cursor editing shortcuts (GUI session or New Thread view).
        if mods.platform {
            match key_lower.as_str() {
                "v" => {
                    if let Some(item) = cx.read_from_clipboard()
                        && let Some(text) = item.text()
                    {
                        self.state.composer_insert(&text);
                        cx.notify();
                    }
                    return;
                }
                "c" => {
                    if !self.state.composer_text.is_empty() {
                        cx.write_to_clipboard(ClipboardItem::new_string(
                            self.state.composer_text.clone(),
                        ));
                    }
                    return;
                }
                "x" => {
                    if !self.state.composer_text.is_empty() {
                        let text = self.state.composer_clear();
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.notify();
                    }
                    return;
                }
                "a" => {
                    self.state.composer_select_all();
                    cx.notify();
                    return;
                }
                "backspace" => {
                    self.state.composer_clear();
                    cx.notify();
                    return;
                }
                "left" => {
                    self.state.composer_move_home();
                    cx.notify();
                    return;
                }
                "right" => {
                    self.state.composer_move_end();
                    cx.notify();
                    return;
                }
                _ => return,
            }
        }

        match key_lower.as_str() {
            "escape" | "esc" => {
                self.state.status_banner = None;
                self.state.composer_selected_all = false;
                cx.notify();
            }
            "enter" | "return" => {
                if mods.shift {
                    self.state.composer_insert("\n");
                    cx.notify();
                } else {
                    self.submit_composer(cx);
                }
            }
            "backspace" => {
                if mods.alt {
                    self.state.composer_delete_word_back();
                } else {
                    self.state.composer_backspace();
                }
                cx.notify();
            }
            "delete" => {
                self.state.composer_delete_forward();
                cx.notify();
            }
            "left" => {
                self.state.composer_move_left();
                cx.notify();
            }
            "right" => {
                self.state.composer_move_right();
                cx.notify();
            }
            "home" => {
                self.state.composer_move_home();
                cx.notify();
            }
            "end" => {
                self.state.composer_move_end();
                cx.notify();
            }
            "space" => {
                self.state.composer_insert(" ");
                cx.notify();
            }
            _ => {
                if let Some(text) = extract_printable_input(event) {
                    self.state.composer_insert(&text);
                    cx.notify();
                }
            }
        }
    }

    pub fn active_workspace_dir(&self) -> String {
        if let Some(sess) = self.state.selected_session() {
            if let Some(cwd) = sess.cwd.as_deref()
                && !cwd.is_empty()
                && cwd != "/"
            {
                return cwd.to_string();
            }
            if !sess.workspace_path.is_empty() && sess.workspace_path != "/" {
                return sess.workspace_path.clone();
            }
        }
        self.state.workspace_path.clone()
    }

    pub fn is_provider_installed(&self, agent: AgentKind) -> bool {
        if agent == AgentKind::Shell {
            return true;
        }
        self.state
            .providers
            .iter()
            .find(|p| p.agent == agent)
            .is_some_and(|p| p.installed)
    }

    pub fn preferred_gui_agent(&self) -> AgentKind {
        if self.state.selected_provider != AgentKind::Shell {
            return self.state.selected_provider;
        }
        for candidate in [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
        ] {
            if self.is_provider_installed(candidate) {
                return candidate;
            }
        }
        AgentKind::Agy
    }
}

fn extract_printable_input(event: &KeyDownEvent) -> Option<String> {
    let mods = event.keystroke.modifiers;
    if mods.platform || mods.control || mods.alt {
        return None;
    }
    let key = event.keystroke.key.as_str();
    match key.to_ascii_lowercase().as_str() {
        "enter" | "return" | "backspace" | "tab" | "escape" | "esc" | "up" | "down" | "left"
        | "right" | "home" | "end" | "delete" | "pageup" | "pagedown" => return None,
        _ => {}
    }
    if let Some(kc) = &event.keystroke.key_char
        && !kc.is_empty()
        && !kc.chars().any(char::is_control)
    {
        return Some(kc.clone());
    }
    if key.chars().count() == 1 {
        let ch = key.chars().next().unwrap();
        if !ch.is_control() {
            if mods.shift {
                return Some(ch.to_uppercase().to_string());
            }
            return Some(ch.to_string());
        }
    }
    None
}

fn default_workspace_path() -> String {
    if let Ok(cwd) = std::env::current_dir() {
        let s = cwd.to_string_lossy().into_owned();
        if !s.is_empty() && s != "/" {
            return s;
        }
    }
    dirs::home_dir()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_else(|| ".".to_string())
}

pub(crate) fn project_basename(path: &str) -> String {
    Path::new(path)
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| path.to_string())
}

fn summarize_thread_title(prompt: &str) -> String {
    let first_line = prompt.lines().next().unwrap_or(prompt).trim();
    let mut out = String::new();
    for (idx, ch) in first_line.chars().enumerate() {
        if idx >= 48 {
            out.push('…');
            break;
        }
        out.push(ch);
    }
    if out.is_empty() {
        "New thread".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon_bridge::BridgeNotification;
    use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};
    use chrono::Utc;
    use gpui::{TestAppContext, VisualTestContext};
    use xqcode_proto::{
        ChatMessage, ChatRole, DaemonRequest, GitDiffResult, GitFileChange, GitStatusSnapshot,
        ProviderStatus, QuotaPolicy, SessionInfo, UsageTelemetry, new_id,
    };

    fn make_session(workspace: &str, mode: SessionMode, agent: AgentKind, label: &str) -> SessionInfo {
        let now = Utc::now();
        SessionInfo {
            id: new_id(),
            label: label.to_string(),
            workspace_path: workspace.to_string(),
            host: "local".to_string(),
            mode,
            agent,
            model: None,
            state: AgentState::Idle,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: Some("main".to_string()),
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(workspace.to_string()),
            resume_command: None,
            created_at: now,
            updated_at: now,
        }
    }

    #[gpui::test]
    fn starts_clean_without_fake_demo_data_and_renders_live_daemon_state(cx: &mut TestAppContext) {
        let (app, cx) = cx.add_window_view(XqcodeApp::new_headless_test);

        // Zero fake sessions on startup.
        app.read_with(cx, |app, _| {
            assert!(app.state.sessions.is_empty());
            assert!(app.state.swarms.is_empty());
            assert!(app.state.artifacts.is_empty());
            assert_eq!(app.state.right_tab, RightTab::Changes);
            assert!(app.state.sidebar_open);
            assert!(app.state.right_panel_open);
        });

        let ws = app.read_with(cx, |app, _| app.state.workspace_path.clone());
        let gui_sess = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Fix build");
        let term_sess = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "zsh");
        let gui_id = gui_sess.id;
        let term_id = term_sess.id;

        // Feed real daemon notifications: providers, sessions, streaming deltas, git diff, PTY output.
        app.update(cx, |app, cx| {
            app.bridge.push_local_notification(BridgeNotification::ConnectionChanged(true));
            app.bridge.push_local_notification(BridgeNotification::ProvidersLoaded(vec![
                ProviderStatus {
                    agent: AgentKind::Agy,
                    binary_name: "agy".to_string(),
                    installed: true,
                    binary_path: Some("/usr/local/bin/agy".to_string()),
                    version: Some("1.5.30".to_string()),
                },
                ProviderStatus {
                    agent: AgentKind::Codex,
                    binary_name: "codex".to_string(),
                    installed: true,
                    binary_path: Some("/usr/local/bin/codex".to_string()),
                    version: Some("0.166.0".to_string()),
                },
            ]));
            app.bridge.push_local_notification(BridgeNotification::SessionsLoaded(vec![
                gui_sess.clone(),
                term_sess.clone(),
            ]));
            app.bridge.push_local_notification(BridgeNotification::MessagesLoaded {
                session_id: gui_id,
                messages: vec![
                    ChatMessage {
                        id: new_id(),
                        session_id: gui_id,
                        role: ChatRole::User,
                        content: "Check cargo build".to_string(),
                        tool_name: None,
                        metadata: None,
                        created_at: Utc::now(),
                    },
                    ChatMessage {
                        id: new_id(),
                        session_id: gui_id,
                        role: ChatRole::ToolCall,
                        content: "cargo check".to_string(),
                        tool_name: Some("run_command".to_string()),
                        metadata: None,
                        created_at: Utc::now(),
                    },
                    ChatMessage {
                        id: new_id(),
                        session_id: gui_id,
                        role: ChatRole::Assistant,
                        content: "Build is green.\n```bash\ncargo test\n```".to_string(),
                        tool_name: None,
                        metadata: None,
                        created_at: Utc::now(),
                    },
                ],
            });
            app.bridge.push_local_notification(BridgeNotification::Event(
                DaemonEvent::MessageDelta {
                    session_id: gui_id,
                    role: ChatRole::Assistant,
                    delta: "Streaming token...".to_string(),
                },
            ));
            app.bridge.push_local_notification(BridgeNotification::GitStatusLoaded {
                workspace_path: ws.clone(),
                status: GitStatusSnapshot {
                    is_git_repo: true,
                    repo_root: Some(ws.clone()),
                    branch: Some("main".to_string()),
                    ahead: 0,
                    behind: 0,
                    total_additions: 4,
                    total_deletions: 1,
                    files: vec![GitFileChange {
                        path: "src/main.rs".to_string(),
                        status: "M".to_string(),
                        staged: false,
                        additions: 4,
                        deletions: 1,
                    }],
                },
            });
            app.bridge.push_local_notification(BridgeNotification::GitDiffLoaded(GitDiffResult {
                file_path: Some("src/main.rs".to_string()),
                staged: false,
                diff: "@@ -1,2 +1,3 @@\n-old\n+new\n context".to_string(),
                truncated: false,
            }));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        cx.refresh().unwrap();

        // Switch to terminal session and feed real ANSI color PTY output.
        app.update(cx, |app, cx| {
            app.select_session(term_id, cx);
            app.bridge.push_local_notification(BridgeNotification::Event(
                DaemonEvent::PtyOutput {
                    session_id: term_id,
                    data_b64: BASE64.encode(b"\x1b[32mPASS\x1b[0m all tests\r\n"),
                },
            ));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        cx.refresh().unwrap();

        app.read_with(cx, |app, _| {
            let term = app.state.terminals.get(&term_id).unwrap();
            let styled = term.visible_styled_lines();
            assert!(styled[0].spans.iter().any(|s| s.text.contains("PASS")));
        });
    }

    #[gpui::test]
    fn composer_typing_cursor_submit_and_palette_send_real_daemon_requests(
        cx: &mut TestAppContext,
    ) {
        let (app, cx) = cx.add_window_view(XqcodeApp::new_headless_test);

        // Start in New Thread view, type with cursor editing, and submit -> creates session + sends prompt on ack.
        app.update(cx, |app, cx| {
            app.state.composer_insert("hello world");
            app.state.composer_move_left();
            app.state.composer_insert("!");
            assert_eq!(app.state.composer_text, "hello worl!d");
            app.submit_composer(cx);
        });
        cx.refresh().unwrap();

        let requests = app.read_with(cx, |app, _| app.bridge.take_recorded_requests());
        assert!(
            requests
                .iter()
                .any(|r| matches!(r, DaemonRequest::CreateSession { mode: SessionMode::Gui, .. }))
        );

        // Simulate daemon returning SessionLoaded -> queued initial prompt should auto-dispatch!
        let ws = app.read_with(cx, |app, _| app.state.workspace_path.clone());
        let created = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "hello worl!d");
        let created_id = created.id;
        app.update(cx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::SessionLoaded(created));
            app.drain_bridge_notifications();
            cx.notify();
        });
        cx.refresh().unwrap();

        let after_ack = app.read_with(cx, |app, _| app.bridge.take_recorded_requests());
        assert!(after_ack.iter().any(|r| matches!(
            r,
            DaemonRequest::SendPrompt { session_id, prompt }
            if *session_id == created_id && prompt == "hello worl!d"
        )));

        // Command palette toggle + filter + execute.
        let vcx: &mut VisualTestContext = cx;
        vcx.simulate_keystrokes("cmd-k");
        app.read_with(vcx, |app, _| assert!(app.state.command_palette_open));
        vcx.simulate_keystrokes("t e r m");
        vcx.simulate_keystrokes("enter");
        app.read_with(vcx, |app, _| assert!(!app.state.command_palette_open));
    }
}
