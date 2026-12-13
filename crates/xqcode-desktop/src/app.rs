use crate::daemon_bridge::DaemonBridge;
use crate::state::{RightTab, WorkspaceState, rollback_swarm_locally};
use crate::terminal::TerminalPaneState;
use crate::theme::CursorStyle;
use crate::views;
use chrono::Utc;
use gpui::{
    App, Context, FocusHandle, Focusable, IntoElement, KeyDownEvent, Render, Subscription, Task,
    Window,
};
use std::time::Duration;
use uuid::Uuid;
use xqcode_core::normalize_prompt;
use xqcode_proto::{
    AgentKind, AgentState, ChatMessage, ChatRole, HandoffPacket, RemoteTransport, SessionId,
    SessionMode, SwarmId, SwarmPattern, SwarmRun, WorkerSpec, WorkerState, new_id,
};

pub struct XqcodeApp {
    pub state: WorkspaceState,
    pub bridge: DaemonBridge,
    pub focus_handle: FocusHandle,
    pub last_opened_preview: Option<String>,
    poll_task: Option<Task<()>>,
    _quit_sub: Subscription,
}

impl Focusable for XqcodeApp {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for XqcodeApp {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        views::render_workspace(self, cx)
    }
}

impl XqcodeApp {
    pub fn new(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_path = default_workspace_path();
        let bridge = DaemonBridge::connect_default(workspace_path.clone());
        Self::new_with_bridge(bridge, workspace_path, true, window, cx)
    }

    pub fn new_headless_test(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let workspace_path = default_workspace_path();
        let bridge = DaemonBridge::disconnected_mock();
        Self::new_with_bridge(bridge, workspace_path, false, window, cx)
    }

    pub fn new_with_bridge(
        bridge: DaemonBridge,
        workspace_path: String,
        start_polling: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        let state = WorkspaceState::new_demo(workspace_path);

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
            last_opened_preview: None,
            poll_task,
            _quit_sub: quit_sub,
        }
    }

    pub fn drain_bridge_notifications(&mut self) -> bool {
        let notes = self.bridge.drain_notifications();
        if notes.is_empty() {
            return false;
        }
        let prev_selected = self.state.selected_session().map(|s| s.id);
        let mut sessions_loaded = false;
        for note in notes {
            if matches!(
                note,
                crate::daemon_bridge::BridgeNotification::SessionsLoaded(_)
            ) {
                sessions_loaded = true;
            }
            self.state.apply_bridge_notification(note);
        }
        let next_selected = self.state.selected_session().map(|s| s.id);
        if let Some(sid) = next_selected
            && (sessions_loaded || next_selected != prev_selected)
        {
            self.sync_session_if_connected(sid);
        }
        true
    }

    pub fn poll_bridge(&mut self, cx: &mut Context<Self>) {
        if self.drain_bridge_notifications() {
            cx.notify();
        }
    }

    fn sync_session_if_connected(&self, session_id: SessionId) {
        if !self.bridge.is_connected() {
            return;
        }
        if let Some(session) = self.state.sessions.iter().find(|s| s.id == session_id) {
            match session.mode {
                SessionMode::Gui => {
                    self.bridge.get_messages(session_id);
                }
                SessionMode::Terminal => {
                    if !self.state.hydrated_terminals.contains(&session_id) {
                        self.bridge.capture_screen(session_id, Some(128 * 1024));
                    }
                }
            }
        }
    }

    fn persist_terminal_prefs(&self) {
        #[cfg(not(test))]
        {
            #[allow(clippy::let_unit_value)]
            let _ = self.state.terminal_prefs.save();
        }
    }

    pub fn select_session(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        self.state.select_session(session_id);
        self.sync_session_if_connected(session_id);
        cx.notify();
    }

    pub fn select_project(&mut self, project: Option<String>, cx: &mut Context<Self>) {
        self.state.set_active_project(project);
        if let Some(session_id) = self.state.selected_session().map(|s| s.id) {
            self.sync_session_if_connected(session_id);
        }
        cx.notify();
    }

    pub fn set_terminal_theme(&mut self, theme_id: &str, cx: &mut Context<Self>) {
        self.state.terminal_prefs.theme_id = theme_id.to_string();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn cycle_terminal_theme(&mut self, cx: &mut Context<Self>) {
        #[allow(clippy::useless_conversion)]
        let next_id: String = self.state.terminal_prefs.next_theme_id().into();
        self.state.terminal_prefs.theme_id = next_id;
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

    pub fn send_starter_prompt(&mut self, prompt: &str, cx: &mut Context<Self>) {
        self.state.composer_text = prompt.to_string();
        self.submit_composer(cx);
    }

    pub fn launch_session(&mut self, mode: SessionMode, agent: AgentKind, cx: &mut Context<Self>) {
        let workspace = self.state.active_workspace_for_new_session();
        if self.bridge.is_connected() {
            let (cols, rows) = if mode == SessionMode::Terminal {
                (Some(96), Some(26))
            } else {
                (None, None)
            };
            self.bridge
                .create_session(None, workspace, mode, agent, cols, rows);
            self.state.status_banner = Some(format!(
                "Launching {} ({}) session via xqcd...",
                agent.as_str(),
                match mode {
                    SessionMode::Gui => "gui",
                    SessionMode::Terminal => "term",
                }
            ));
        } else {
            self.state.create_local_preview_session(mode, agent);
            self.state.status_banner = Some(format!(
                "Created local preview {} session ({})",
                agent.as_str(),
                match mode {
                    SessionMode::Gui => "GUI",
                    SessionMode::Terminal => "TERM",
                }
            ));
        }
        cx.notify();
    }

    pub fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let raw = self.state.composer_text.trim().to_string();
        if raw.is_empty() {
            return;
        }
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        let normalized = normalize_prompt(&raw);
        let prompt = normalized.normalized.clone();
        self.state.composer_text.clear();

        if self.bridge.is_connected() {
            self.bridge.send_prompt(session.id, prompt.clone());
        } else {
            let now = Utc::now();
            self.state.add_message(ChatMessage {
                id: new_id(),
                session_id: session.id,
                role: ChatRole::User,
                content: prompt.clone(),
                tool_name: None,
                metadata: None,
                created_at: now,
            });
            let dir_summary = if normalized.directives.is_empty() {
                "none".to_string()
            } else {
                normalized
                    .directives
                    .iter()
                    .map(|d| format!("{d:?}"))
                    .collect::<Vec<_>>()
                    .join(", ")
            };
            self.state.add_message(ChatMessage {
                id: new_id(),
                session_id: session.id,
                role: ChatRole::Assistant,
                content: format!(
                    "[preview] Received by {} · directives: {dir_summary}",
                    session.agent.display_name()
                ),
                tool_name: None,
                metadata: None,
                created_at: now,
            });
            if let Some(s) = self.state.selected_session_mut() {
                s.updated_at = now;
            }
            self.state.sort_sessions();
        }
        cx.notify();
    }

    pub fn approve_selected_session(&mut self, approved: bool, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        if self.bridge.is_connected() {
            self.bridge.approve_action(session.id, approved, None);
        } else {
            let now = Utc::now();
            if let Some(s) = self.state.selected_session_mut() {
                s.state = if approved {
                    AgentState::Working {
                        progress: Some(10),
                        message: Some("Approved — resuming execution".to_string()),
                    }
                } else {
                    AgentState::Idle
                };
                s.updated_at = now;
            }
            self.state.add_message(ChatMessage {
                id: new_id(),
                session_id: session.id,
                role: ChatRole::System,
                content: if approved {
                    "Action approved by operator.".to_string()
                } else {
                    "Action denied by operator.".to_string()
                },
                tool_name: None,
                metadata: None,
                created_at: now,
            });
            self.state.sort_sessions();
        }
        cx.notify();
    }

    pub fn handoff_selected_session(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        let target = WorkspaceState::next_handoff_target(session.agent);
        if self.bridge.is_connected() {
            self.bridge.handoff_session(
                session.id,
                target,
                None,
                Some("Fire & Recruit operator handoff".to_string()),
            );
            self.state.status_banner = Some(format!(
                "Requested Fire & Recruit handoff: {} -> {}",
                session.agent.as_str(),
                target.as_str()
            ));
        } else {
            let packet = HandoffPacket {
                from_agent: session.agent,
                to_agent: target,
                target_model: None,
                mission: session.label.clone(),
                constraints_and_walkbacks: vec!["Preserve verified invariants".to_string()],
                verified_progress: vec!["Session state transferred".to_string()],
                touched_files: vec![],
                current_failure_repro: None,
                next_concrete_step: "Continue mission in recruited harness".to_string(),
            };
            let md = packet.render_markdown();
            if let Some(s) = self.state.selected_session_mut() {
                s.agent = target;
                s.updated_at = Utc::now();
            }
            self.state.add_message(ChatMessage {
                id: new_id(),
                session_id: session.id,
                role: ChatRole::System,
                content: md,
                tool_name: None,
                metadata: None,
                created_at: Utc::now(),
            });
            self.state.status_banner = Some(format!(
                "Fire & Recruit: {} -> {}",
                session.agent.as_str(),
                target.as_str()
            ));
            self.state.sort_sessions();
        }
        cx.notify();
    }

    pub fn kill_selected_session(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        if self.bridge.is_connected() {
            self.bridge.kill_session(session.id);
        }
        self.state.remove_session(session.id);
        self.state.status_banner = Some(format!("Closed session {}", session.label));
        cx.notify();
    }

    pub fn start_default_swarm(&mut self, cx: &mut Context<Self>) {
        let mission = if self.state.composer_text.trim().is_empty() {
            "Parallel Rage Swarm execution".to_string()
        } else {
            self.state.composer_text.trim().to_string()
        };
        let agents = vec![AgentKind::Agy, AgentKind::Claude, AgentKind::Codex];
        if self.bridge.is_connected() {
            self.bridge.start_swarm(
                mission.clone(),
                self.state.workspace_path.clone(),
                SwarmPattern::ParallelFanOut,
                agents,
            );
        } else {
            let now = Utc::now();
            let swarm = SwarmRun {
                id: new_id(),
                mission,
                workspace_path: self.state.workspace_path.clone(),
                base_commit: "HEAD".to_string(),
                pattern: SwarmPattern::ParallelFanOut,
                workers: agents
                    .into_iter()
                    .enumerate()
                    .map(|(i, agent)| WorkerSpec {
                        id: new_id(),
                        role: format!("Worker {}", i + 1),
                        agent,
                        model: None,
                        prompt: "Execute owned track and prove invariants".to_string(),
                        owned_paths: vec![],
                        worktree_path: Some(format!("/tmp/xq-wt-{}", agent.as_str())),
                        branch: Some(format!("xq/swarm/{}-track", agent.as_str())),
                        state: WorkerState::Running,
                        session_id: None,
                        score: None,
                    })
                    .collect(),
                created_at: now,
                updated_at: now,
            };
            self.state.swarms.insert(0, swarm);
            self.state.status_banner = Some("Started local preview Mega-Swarm".to_string());
        }
        self.state.select_right_tab(RightTab::Swarm);
        cx.notify();
    }

    pub fn rollback_swarm(&mut self, swarm_id: SwarmId, cx: &mut Context<Self>) {
        if self.bridge.is_connected() {
            self.bridge.overcooked_rollback(swarm_id);
        } else if rollback_swarm_locally(&mut self.state.swarms, swarm_id) {
            self.state.status_banner =
                Some(format!("Overcooked rollback reset worktrees ({swarm_id})"));
        }
        cx.notify();
    }

    pub fn sync_hub(&mut self, cx: &mut Context<Self>) {
        if self.bridge.is_connected() {
            self.bridge.sync_hub(self.state.workspace_path.clone());
            self.bridge.list_skills(self.state.workspace_path.clone());
        } else {
            self.state.sync_hub_local_fallback();
        }
        self.state.select_right_tab(RightTab::Hub);
        cx.notify();
    }

    pub fn select_right_tab(&mut self, tab: RightTab, cx: &mut Context<Self>) {
        self.state.select_right_tab(tab);
        cx.notify();
    }

    pub fn set_transport(&mut self, transport: RemoteTransport, cx: &mut Context<Self>) {
        self.state.set_transport(transport);
        cx.notify();
    }

    pub fn set_provider(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        self.state.set_provider(agent);
        cx.notify();
    }

    pub fn apply_spellcaster_chip(&mut self, chip_label: &str, cx: &mut Context<Self>) {
        self.state.append_spellcaster_chip(chip_label);
        cx.notify();
    }

    pub fn toggle_voice(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_voice();
        cx.notify();
    }

    pub fn toggle_command_palette(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_command_palette();
        cx.notify();
    }

    pub fn select_artifact(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.state.select_artifact(id);
        cx.notify();
    }

    pub fn open_artifact_preview(&mut self, target: &str, cx: &mut Context<Self>) {
        self.last_opened_preview = Some(target.to_string());
        self.state.status_banner = Some(format!("Opened preview: {target}"));
        #[cfg(not(test))]
        {
            #[cfg(target_os = "macos")]
            let _ = std::process::Command::new("open").arg(target).spawn();
            #[cfg(target_os = "linux")]
            let _ = std::process::Command::new("xdg-open").arg(target).spawn();
        }
        cx.notify();
    }

    pub fn feed_terminal_bytes(
        &mut self,
        session_id: SessionId,
        bytes: &[u8],
        cx: &mut Context<Self>,
    ) {
        self.state.feed_terminal_bytes(session_id, bytes);
        cx.notify();
    }

    pub fn execute_command_id(&mut self, cmd_id: &str, cx: &mut Context<Self>) {
        self.state.close_command_palette();
        match cmd_id {
            "new_gui" => {
                let agent = self.state.selected_provider;
                self.launch_session(SessionMode::Gui, agent, cx);
            }
            "new_term" => {
                let agent = self.state.selected_provider;
                self.launch_session(SessionMode::Terminal, agent, cx);
            }
            "start_swarm" => self.start_default_swarm(cx),
            "sync_hub" => self.sync_hub(cx),
            "toggle_voice" => self.toggle_voice(cx),
            "tab_artifacts" => self.select_right_tab(RightTab::Artifacts, cx),
            "tab_swarm" => self.select_right_tab(RightTab::Swarm, cx),
            "tab_telemetry" => self.select_right_tab(RightTab::Telemetry, cx),
            "tab_hub" => self.select_right_tab(RightTab::Hub, cx),
            "tab_prefs" => self.select_right_tab(RightTab::Prefs, cx),
            "cycle_theme" => self.cycle_terminal_theme(cx),
            "zoom_in" => self.adjust_font_size(1.0, cx),
            "zoom_out" => self.adjust_font_size(-1.0, cx),
            "handoff_session" => self.handoff_selected_session(cx),
            "cycle_provider" => {
                self.state.cycle_provider();
                cx.notify();
            }
            _ => cx.notify(),
        }
    }

    pub fn on_key_down(&mut self, ev: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key_lower = ev.keystroke.key.to_ascii_lowercase();
        let mods = ev.keystroke.modifiers;

        // Global Cmd/Ctrl shortcuts.
        if (mods.platform || mods.control) && key_lower == "k" {
            self.toggle_command_palette(cx);
            return;
        }
        if (mods.platform || mods.control) && key_lower == "," {
            self.select_right_tab(RightTab::Prefs, cx);
            return;
        }
        if (mods.platform || mods.control) && (key_lower == "=" || key_lower == "+") {
            self.adjust_font_size(1.0, cx);
            return;
        }
        if (mods.platform || mods.control) && key_lower == "-" {
            self.adjust_font_size(-1.0, cx);
            return;
        }

        if self.state.command_palette_open {
            match key_lower.as_str() {
                "escape" | "esc" => {
                    self.state.close_command_palette();
                    cx.notify();
                }
                "up" => {
                    self.state.move_palette_selection(-1);
                    cx.notify();
                }
                "down" => {
                    self.state.move_palette_selection(1);
                    cx.notify();
                }
                "enter" | "return" => {
                    let matches = self.state.filtered_commands();
                    if let Some(cmd) = matches.get(
                        self.state
                            .command_palette_selected
                            .min(matches.len().saturating_sub(1)),
                    ) {
                        self.execute_command_id(cmd.id, cx);
                    } else {
                        self.state.close_command_palette();
                        cx.notify();
                    }
                }
                "backspace" => {
                    self.state.command_palette_query.pop();
                    self.state.command_palette_selected = 0;
                    cx.notify();
                }
                "space" => {
                    self.state.command_palette_query.push(' ');
                    self.state.command_palette_selected = 0;
                    cx.notify();
                }
                _ => {
                    if let Some(text) = extract_printable_input(ev) {
                        self.state.command_palette_query.push_str(&text);
                        self.state.command_palette_selected = 0;
                        cx.notify();
                    }
                }
            }
            return;
        }

        if let Some(session) = self.state.selected_session().cloned()
            && session.mode == SessionMode::Terminal
        {
            if let Some(bytes) = TerminalPaneState::encode_key_event(ev) {
                self.bridge.send_pty_input(session.id, &bytes);
            }
            return;
        }

        // GUI mode composer keyboard input
        match key_lower.as_str() {
            "enter" | "return" => {
                if mods.shift {
                    self.state.composer_text.push('\n');
                    cx.notify();
                } else {
                    self.submit_composer(cx);
                }
            }
            "backspace" => {
                self.state.composer_text.pop();
                cx.notify();
            }
            "space" => {
                self.state.composer_text.push(' ');
                cx.notify();
            }
            _ => {
                if let Some(text) = extract_printable_input(ev) {
                    self.state.composer_text.push_str(&text);
                    cx.notify();
                }
            }
        }
    }
}

fn extract_printable_input(ev: &KeyDownEvent) -> Option<String> {
    let mods = ev.keystroke.modifiers;
    if mods.control || mods.platform || mods.alt {
        return None;
    }
    let key_lower = ev.keystroke.key.to_ascii_lowercase();
    if matches!(
        key_lower.as_str(),
        "enter"
            | "return"
            | "tab"
            | "escape"
            | "esc"
            | "backspace"
            | "delete"
            | "up"
            | "down"
            | "left"
            | "right"
            | "home"
            | "end"
            | "pageup"
            | "pagedown"
            | "insert"
            | "shift"
            | "control"
            | "alt"
            | "platform"
            | "function"
    ) {
        return None;
    }
    if let Some(ch) = ev.keystroke.key_char.as_deref().filter(|s| !s.is_empty()) {
        return Some(ch.to_string());
    }
    if ev.keystroke.key.chars().count() == 1 {
        let s = if mods.shift {
            ev.keystroke.key.to_uppercase()
        } else {
            ev.keystroke.key.clone()
        };
        return Some(s);
    }
    None
}

fn default_workspace_path() -> String {
    std::env::current_dir()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{TestAppContext, VisualContext};
    use xqcode_proto::DaemonRequest;

    #[gpui::test]
    fn renders_all_three_panes_switches_modes_tabs_palette_and_vt_bytes(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(XqcodeApp::new_headless_test);
        cx.focus(&view);
        cx.run_until_parked();

        // 1. Verify 3-pane initial demo state & Attention Inbox ordering
        view.read_with(cx, |app, _| {
            assert!(!app.state.sessions.is_empty());
            assert_eq!(app.state.right_tab, RightTab::Artifacts);
            assert!(!app.state.command_palette_open);
            assert_eq!(
                app.state.selected_session().map(|s| s.mode),
                Some(SessionMode::Gui)
            );
        });

        // 2. Switch between GUI <-> Terminal sessions and feed live VT bytes
        let term_id = view.read_with(cx, |app, _| {
            app.state
                .sessions
                .iter()
                .find(|s| s.mode == SessionMode::Terminal)
                .map(|s| s.id)
                .unwrap()
        });
        view.update(cx, |app, cx| {
            app.select_session(term_id, cx);
            app.feed_terminal_bytes(
                term_id,
                b"\r\n\x1b[32mPASS\x1b[0m gpui-test\x1b]7501;state=done;msg=all green\x07",
                cx,
            );
        });
        cx.run_until_parked();

        view.read_with(cx, |app, _| {
            assert_eq!(
                app.state.selected_session().map(|s| s.mode),
                Some(SessionMode::Terminal)
            );
            let term = app.state.terminals.get(&term_id).unwrap();
            let lines = term.visible_lines();
            assert!(lines.iter().any(|l| l.contains("PASS gpui-test")));
            assert_eq!(
                term.osc_status(),
                &AgentState::Done {
                    summary: Some("all green".to_string())
                }
            );
        });

        // 3. Send keyboard input in Terminal mode -> forwarded as DaemonRequest::PtyInput
        cx.simulate_keystrokes("l s enter");
        view.read_with(cx, |app, _| {
            let sent = app.bridge.take_recorded_requests();
            assert!(
                sent.iter()
                    .any(|r| matches!(r, DaemonRequest::PtyInput { session_id, .. } if *session_id == term_id))
            );
        });

        // 4. Toggle Right Auxiliary Pane across all 4 tabs
        for tab in [
            RightTab::Swarm,
            RightTab::Telemetry,
            RightTab::Hub,
            RightTab::Artifacts,
        ] {
            view.update(cx, |app, cx| app.select_right_tab(tab, cx));
            cx.run_until_parked();
            view.read_with(cx, |app, _| assert_eq!(app.state.right_tab, tab));
        }

        // 5. Toggle Command Palette with Ctrl+K, filter, and execute a command
        cx.simulate_keystrokes("ctrl-k");
        view.read_with(cx, |app, _| assert!(app.state.command_palette_open));

        cx.simulate_keystrokes("h u b");
        view.read_with(cx, |app, _| {
            assert_eq!(app.state.command_palette_query, "hub");
            let filtered = app.state.filtered_commands();
            assert!(!filtered.is_empty());
        });

        cx.simulate_keystrokes("enter");
        view.read_with(cx, |app, _| {
            assert!(!app.state.command_palette_open);
            assert_eq!(app.state.right_tab, RightTab::Hub);
        });
    }

    #[gpui::test]
    fn gui_composer_spellcaster_approval_handoff_and_preview_work(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(XqcodeApp::new_headless_test);
        cx.focus(&view);
        cx.run_until_parked();

        // Spellcaster chip + keyboard composer + Enter submit
        view.update(cx, |app, cx| {
            app.apply_spellcaster_chip("EFFORT MAX", cx);
        });
        cx.run_until_parked();
        cx.simulate_keystrokes("b o o t enter");

        view.read_with(cx, |app, _| {
            let sid = app.state.selected_session_id.unwrap();
            let msgs = app.state.messages.get(&sid).unwrap();
            assert!(msgs.iter().any(|m| m.content.contains("effort max")));
        });

        view.update(cx, |app, cx| {
            app.approve_selected_session(true, cx);
            app.handoff_selected_session(cx);
            app.open_artifact_preview("http://127.0.0.1:47710/artifacts/proof", cx);
        });
        cx.run_until_parked();

        view.read_with(cx, |app, _| {
            assert_eq!(
                app.last_opened_preview.as_deref(),
                Some("http://127.0.0.1:47710/artifacts/proof")
            );
        });
    }

    #[gpui::test]
    fn default_constructor_and_clean_quit_work(cx: &mut TestAppContext) {
        let (view, cx) = cx.add_window_view(XqcodeApp::new);
        cx.run_until_parked();
        view.read_with(cx, |app, _| {
            assert!(!app.state.sessions.is_empty());
        });
    }
}
