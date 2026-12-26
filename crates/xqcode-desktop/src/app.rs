use crate::composer_input::{COMPOSER_LINE_HEIGHT, ComposerLayoutCache};
use crate::daemon_bridge::{BridgeNotification, DaemonBridge};
use crate::state::{
    CenterView, ContextMenuTarget, DraftAttachment, EffortLevel, MAX_SPLIT_RATIO, MIN_SPLIT_RATIO,
    PaneId, RightTab, SettingsTab, SplitAxis, SplitResizeDrag, WorkspaceState,
};
use crate::terminal::{TermCellPos, TerminalPaneState};
use crate::theme::{self, CursorStyle, ModelGroupBy};
use crate::views;
use gpui::{
    App, Bounds, ClipboardEntry, ClipboardItem, Context, ExternalPaths, FocusHandle, Focusable,
    IntoElement, KeyDownEvent, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent,
    PathPromptOptions, Pixels, Point, Render, ScrollEvent, ScrollHandle, Subscription, Task,
    Window, px,
};
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::io::Read as _;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::{Duration, Instant};
use uuid::Uuid;
use xqcode_proto::{
    AgentKind, AgentState, AttachmentInput, ChatAttachment, DaemonEvent, KnowledgeMode,
    MAX_ATTACHMENT_BYTES, SessionId, SessionMode, SessionRole, SwarmId, SwarmPattern,
};

struct PendingInitialPrompt {
    prompt: String,
    attachments: Vec<DraftAttachment>,
}

#[derive(Debug, PartialEq, Eq)]
enum ClipboardPastePayload {
    Paths(Vec<PathBuf>),
    Image(gpui::Image),
    Text(String),
    Empty,
}

fn classify_clipboard_item(item: &ClipboardItem) -> ClipboardPastePayload {
    let mut paths = Vec::new();
    let mut first_image: Option<gpui::Image> = None;
    let mut text_buf = String::new();
    for entry in item.entries() {
        match entry {
            ClipboardEntry::ExternalPaths(ep) => {
                paths.extend(ep.paths().iter().cloned());
            }
            ClipboardEntry::Image(img) if first_image.is_none() => {
                first_image = Some(img.clone());
            }
            ClipboardEntry::String(s) => {
                text_buf.push_str(s.text());
            }
            _ => {}
        }
    }
    if !paths.is_empty() {
        return ClipboardPastePayload::Paths(paths);
    }
    if let Some(img) = first_image {
        return ClipboardPastePayload::Image(img);
    }
    if !text_buf.is_empty() {
        return ClipboardPastePayload::Text(text_buf);
    }
    if let Some(text) = item.text()
        && !text.is_empty()
    {
        return ClipboardPastePayload::Text(text);
    }
    ClipboardPastePayload::Empty
}

fn split_attachments_for_send(
    attachments: Vec<DraftAttachment>,
) -> (Vec<AttachmentInput>, Vec<PathBuf>) {
    let inputs = attachments
        .iter()
        .map(DraftAttachment::to_attachment_input)
        .collect();
    let cleanup_paths = attachments
        .into_iter()
        .filter(|a| a.is_staged_temp)
        .map(|a| a.path)
        .collect();
    (inputs, cleanup_paths)
}

pub struct XqcodeApp {
    pub state: WorkspaceState,
    pub bridge: DaemonBridge,
    pub focus_handle: FocusHandle,
    pub chat_scroll: ScrollHandle,
    pub pane_chat_scrolls: HashMap<PaneId, ScrollHandle>,
    pub diff_scroll: ScrollHandle,
    pub sidebar_scroll: ScrollHandle,
    pub last_terminal_size: (u16, u16),
    pub last_pane_terminal_sizes: HashMap<PaneId, (u16, u16)>,
    pub last_viewport_size: (f32, f32),
    pub installed_fonts: Vec<String>,
    pub installed_terminal_fonts: Vec<String>,
    pub measured_term_char_w: f32,
    pub terminal_grid_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub pane_terminal_bounds: Rc<RefCell<HashMap<PaneId, Bounds<Pixels>>>>,
    pub pane_split_bounds: Rc<RefCell<HashMap<PaneId, Bounds<Pixels>>>>,
    pub model_popover_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub model_submenu_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub usage_button_bounds: Rc<Cell<Option<Bounds<Pixels>>>>,
    pub model_row_bounds: Rc<RefCell<HashMap<String, Bounds<Pixels>>>>,
    pub composer_layout: Rc<RefCell<ComposerLayoutCache>>,
    pub composer_auto_scroll: bool,
    pub composer_last_activity: Instant,
    pub aux_marked_range: Option<Range<usize>>,
    pub resizing_split: Option<SplitResizeDrag>,
    pub dragging_sidebar_session: Option<SessionId>,
    pub drag_over_sidebar_session: Option<SessionId>,
    pub dragging_pane_id: Option<PaneId>,
    pub drag_over_pane_id: Option<PaneId>,
    pub dragging_chat_scrollbar: Option<PaneId>,
    pub anim_frame: u64,
    pending_initial_prompt: Option<PendingInitialPrompt>,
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
        mut state: WorkspaceState,
        start_polling: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        window.focus(&focus_handle, cx);

        theme::register_bundled_fonts(cx);
        let installed_fonts = cx.text_system().all_font_names();
        let installed_terminal_fonts = theme::discover_terminal_fonts(&installed_fonts);
        state.terminal_prefs.font_family = theme::resolve_installed_font(
            &state.terminal_prefs.font_family,
            &installed_fonts,
            &installed_terminal_fonts,
        );

        let quit_sub = cx.on_app_quit(|this, _cx| {
            crate::daemon_bridge::mark_app_quitting();
            this.poll_task = None;
            this.bridge.shutdown_now();
            #[cfg(not(test))]
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(900));
                std::process::exit(0);
            });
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
                        let has_animated_session = app.state.voice_status.recording
                            || app.state.sessions.iter().any(|s| {
                                s.party_mode
                                    || matches!(
                                        s.state,
                                        AgentState::Working { .. } | AgentState::Blocked { .. }
                                    )
                            });
                        // Periodic gentle git status refresh every ~5 seconds while connected.
                        if app.state.daemon_connected && tick.is_multiple_of(100) {
                            app.refresh_git_status_quiet();
                        }
                        let anim_tick = has_animated_session && tick.is_multiple_of(3);
                        if anim_tick {
                            app.anim_frame = app.anim_frame.wrapping_add(1);
                        }
                        let caret_blink_tick = app.is_composer_input_active()
                            && app.state.composer_selection.is_empty()
                            && tick.is_multiple_of(5);
                        if had_notes
                            || anim_tick
                            || caret_blink_tick
                            || (has_quota_countdown && tick.is_multiple_of(20))
                        {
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

        let initial_pane_id = state.focused_pane_id;
        let mut pane_chat_scrolls = HashMap::new();
        pane_chat_scrolls.insert(initial_pane_id, ScrollHandle::new());

        Self {
            state,
            bridge,
            focus_handle,
            chat_scroll: ScrollHandle::new(),
            pane_chat_scrolls,
            diff_scroll: ScrollHandle::new(),
            sidebar_scroll: ScrollHandle::new(),
            last_terminal_size: (100, 30),
            last_pane_terminal_sizes: HashMap::new(),
            last_viewport_size: (1380.0, 880.0),
            installed_fonts,
            installed_terminal_fonts,
            measured_term_char_w: 8.0,
            terminal_grid_bounds: Rc::new(Cell::new(None)),
            pane_terminal_bounds: Rc::new(RefCell::new(HashMap::new())),
            pane_split_bounds: Rc::new(RefCell::new(HashMap::new())),
            model_popover_bounds: Rc::new(Cell::new(None)),
            model_submenu_bounds: Rc::new(Cell::new(None)),
            usage_button_bounds: Rc::new(Cell::new(None)),
            model_row_bounds: Rc::new(RefCell::new(HashMap::new())),
            composer_layout: Rc::new(RefCell::new(ComposerLayoutCache::default())),
            composer_auto_scroll: true,
            composer_last_activity: Instant::now(),
            aux_marked_range: None,
            resizing_split: None,
            dragging_sidebar_session: None,
            drag_over_sidebar_session: None,
            dragging_pane_id: None,
            drag_over_pane_id: None,
            dragging_chat_scrollbar: None,
            anim_frame: 0,
            pending_initial_prompt: None,
            poll_task,
            _quit_sub: quit_sub,
        }
    }

    pub fn resolved_terminal_font(&self) -> gpui::Font {
        theme::terminal_font_with_installed(&self.state.terminal_prefs, &self.installed_fonts)
    }

    pub fn preview_font(&self, family: &str) -> gpui::Font {
        theme::preview_font_with_installed(family, &self.installed_fonts)
    }

    pub fn chat_scroll_for_pane(&self, pane_id: PaneId) -> &ScrollHandle {
        self.pane_chat_scrolls
            .get(&pane_id)
            .unwrap_or(&self.chat_scroll)
    }

    fn scroll_focused_chat_to_bottom(&self) {
        if let Some(handle) = self.pane_chat_scrolls.get(&self.state.focused_pane_id) {
            handle.scroll_to_bottom();
        }
        self.chat_scroll.scroll_to_bottom();
    }

    fn compute_pane_terminal_size(
        &self,
        pane_id: PaneId,
        center_w: f32,
        center_h: f32,
        char_w: f32,
        row_h: f32,
    ) -> (u16, u16) {
        let (wf, hf) = self.state.pane_width_height_fraction(pane_id);
        let extra_pane_header_h = if self.state.pane_count() > 1 {
            30.0
        } else {
            0.0
        };
        let pane_w = (center_w * wf - 36.0).max(160.0);
        let pane_h = (center_h * hf - 32.0 - extra_pane_header_h - 24.0).max(110.0);
        let cols = ((pane_w / char_w).floor() as u16).clamp(24, 240);
        let rows = ((pane_h / row_h).floor() as u16).clamp(8, 80);
        (cols, rows)
    }

    fn sync_pane_resources(&mut self) {
        let leaves = self.state.leaf_pane_ids();
        for &pane_id in &leaves {
            self.pane_chat_scrolls.entry(pane_id).or_default();
        }
        self.pane_chat_scrolls.retain(|id, _| leaves.contains(id));
        self.state
            .new_agent_panes
            .retain(|id, _| leaves.contains(id));
        self.last_pane_terminal_sizes
            .retain(|id, _| leaves.contains(id));
        self.pane_terminal_bounds
            .borrow_mut()
            .retain(|id, _| leaves.contains(id));
        let split_ids = self.state.split_node_ids();
        self.pane_split_bounds
            .borrow_mut()
            .retain(|id, _| split_ids.contains(id));
        if let Some(drag) = self.resizing_split
            && !split_ids.contains(&drag.split_id)
        {
            self.resizing_split = None;
        }
        if let Some(pid) = self.dragging_pane_id
            && !leaves.contains(&pid)
        {
            self.dragging_pane_id = None;
            self.drag_over_pane_id = None;
        }
        if let Some(pid) = self.drag_over_pane_id
            && !leaves.contains(&pid)
        {
            self.drag_over_pane_id = None;
        }
    }

    pub fn resize_visible_terminals(&mut self) {
        let (total_w, total_h) = self.last_viewport_size;
        let sidebar_w = if self.state.sidebar_open { 262.0 } else { 0.0 };
        let drawer_w = if self.state.right_panel_open {
            368.0
        } else {
            0.0
        };
        let center_w = (total_w - sidebar_w - drawer_w - 16.0).max(320.0);
        let center_h = (total_h - 46.0 - 14.0).max(200.0);

        let font_size = self.state.terminal_prefs.font_size_px;
        let char_w = self.measured_term_char_w.max(6.0);
        let row_h = (font_size * self.state.terminal_prefs.line_height).max(12.0);
        let focused_pane_id = self.state.focused_pane_id;
        let focused_size =
            self.compute_pane_terminal_size(focused_pane_id, center_w, center_h, char_w, row_h);
        self.last_terminal_size = focused_size;

        // Resize every visible terminal pane according to its exact split-tree fraction,
        // processing the focused pane last so it takes priority if a session appears twice.
        let mut visible_terms = self.state.visible_terminal_panes();
        visible_terms.sort_by_key(|(pid, _)| *pid == focused_pane_id);

        for (pane_id, sid) in visible_terms {
            let (cols, rows) =
                self.compute_pane_terminal_size(pane_id, center_w, center_h, char_w, row_h);
            let cached_same = self.last_pane_terminal_sizes.get(&pane_id) == Some(&(cols, rows));
            let grid_same = self
                .state
                .terminals
                .get(&sid)
                .is_some_and(|t| t.cols() == cols && t.rows() == rows);
            if cached_same && grid_same {
                continue;
            }
            self.last_pane_terminal_sizes.insert(pane_id, (cols, rows));
            if let Some(term) = self.state.terminals.get_mut(&sid) {
                term.resize(cols, rows);
            }
            if self.state.daemon_connected {
                self.bridge.resize_pty(sid, cols, rows);
            }
        }
    }

    fn sync_terminal_viewport_size(&mut self, window: &Window) {
        self.sync_pane_resources();
        let vp = window.viewport_size();
        let total_w: f32 = vp.width.into();
        let total_h: f32 = vp.height.into();
        if total_w > 0.0 && total_h > 0.0 {
            self.last_viewport_size = (total_w, total_h);
        }

        let font = self.resolved_terminal_font();
        let font_size = self.state.terminal_prefs.font_size_px;
        let ts = window.text_system();
        let font_id = ts.resolve_font(&font);
        let measured = ts
            .advance(font_id, px(font_size), 'm')
            .ok()
            .map(|sz| f32::from(sz.width))
            .filter(|w| w.is_finite() && *w > 3.0)
            .unwrap_or(font_size * 0.60);
        self.measured_term_char_w = measured;

        self.resize_visible_terminals();
    }

    pub fn drain_bridge_notifications(&mut self) -> bool {
        let notes = self.bridge.drain_notifications();
        if notes.is_empty() {
            return false;
        }

        let mut should_scroll_chat = false;
        let mut should_refresh_git = false;
        let mut should_sync_model_policy = false;
        let mut created_session_for_prompt: Option<SessionId> = None;
        let mut newly_selected_session: Option<(SessionId, SessionMode)> = None;

        for note in notes {
            match &note {
                BridgeNotification::ConnectionChanged(true) => {
                    self.bridge.request_refresh_all(&self.state.workspace_path);
                    should_sync_model_policy = true;
                }
                BridgeNotification::ProvidersLoaded(_)
                | BridgeNotification::DaemonStatusLoaded(_) => {
                    should_sync_model_policy = true;
                }
                BridgeNotification::SessionLoaded(sess) => {
                    if self.pending_initial_prompt.is_some() && sess.mode == SessionMode::Gui {
                        created_session_for_prompt = Some(sess.id);
                    }
                    newly_selected_session = Some((sess.id, sess.mode));
                }
                BridgeNotification::Event(DaemonEvent::SessionCreated { session }) => {
                    if self.pending_initial_prompt.is_some()
                        && session.mode == SessionMode::Gui
                        && session.parent_id.is_none()
                    {
                        created_session_for_prompt = Some(session.id);
                    }
                    if session.role == SessionRole::Meeting
                        && session.meeting_orchestrator_id.is_some()
                        && self.state.selected_session_id == session.meeting_orchestrator_id
                    {
                        newly_selected_session = Some((session.id, session.mode));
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
            let pty_reply_session = match &note {
                BridgeNotification::Event(DaemonEvent::PtyOutput { session_id, .. }) => {
                    Some(*session_id)
                }
                _ => None,
            };
            self.state.apply_bridge_notification(note);
            if let Some(sid) = pty_reply_session
                && let Some(term) = self.state.terminals.get(&sid)
            {
                for reply in term.take_pty_writes() {
                    self.bridge.send_pty_input(sid, &reply);
                }
            }
        }

        if let Some(sid) = created_session_for_prompt
            && let Some(pending) = self.pending_initial_prompt.take()
        {
            self.state.select_session(sid);
            let (inputs, cleanup_paths) = split_attachments_for_send(pending.attachments);
            self.bridge
                .send_prompt_with_attachments(sid, pending.prompt, inputs, cleanup_paths);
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

        if should_sync_model_policy && self.state.daemon_connected {
            self.sync_model_policy_to_daemon();
        }

        if should_refresh_git && self.state.daemon_connected {
            self.refresh_git_status_quiet();
        }

        if should_scroll_chat {
            self.scroll_focused_chat_to_bottom();
        }

        true
    }

    fn sync_focused_session_with_daemon(&mut self) {
        if self.state.center_view == CenterView::Session
            && let Some(session) = self.state.selected_session().cloned()
        {
            let id = session.id;
            // Sync active project folder with the session's workspace (except app-wide Shepherd assistant).
            if session.role != SessionRole::Assistant
                && !session.workspace_path.is_empty()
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
    }

    pub fn select_session(&mut self, id: SessionId, cx: &mut Context<Self>) {
        self.state.select_session(id);
        self.sync_focused_session_with_daemon();
        self.scroll_focused_chat_to_bottom();
        cx.notify();
    }

    pub fn split_focused_pane(
        &mut self,
        axis: SplitAxis,
        session_id: Option<SessionId>,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let new_id = self.state.split_focused_pane(axis, session_id);
        self.pane_chat_scrolls.entry(new_id).or_default();
        self.last_pane_terminal_sizes.clear();
        self.sync_focused_session_with_daemon();
        cx.notify();
        new_id
    }

    pub fn split_pane(
        &mut self,
        target: PaneId,
        axis: SplitAxis,
        session_id: Option<SessionId>,
        cx: &mut Context<Self>,
    ) -> PaneId {
        let new_id = self.state.split_pane(target, axis, session_id);
        self.pane_chat_scrolls.entry(new_id).or_default();
        self.last_pane_terminal_sizes.clear();
        self.sync_focused_session_with_daemon();
        cx.notify();
        new_id
    }

    pub fn open_session_in_split(
        &mut self,
        session_id: SessionId,
        axis: SplitAxis,
        cx: &mut Context<Self>,
    ) -> PaneId {
        self.split_focused_pane(axis, Some(session_id), cx)
    }

    pub fn close_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) -> bool {
        let closed = self.state.close_pane(pane_id);
        if closed {
            self.sync_pane_resources();
            self.last_pane_terminal_sizes.clear();
            self.sync_focused_session_with_daemon();
            cx.notify();
        }
        closed
    }

    pub fn close_focused_pane(&mut self, cx: &mut Context<Self>) -> bool {
        self.close_pane(self.state.focused_pane_id, cx)
    }

    pub fn focus_pane(&mut self, pane_id: PaneId, cx: &mut Context<Self>) {
        if self.state.focused_pane_id == pane_id && self.state.center_view != CenterView::Settings {
            return;
        }
        self.state.focus_pane(pane_id);
        self.sync_focused_session_with_daemon();
        cx.notify();
    }

    pub fn cycle_focus_pane(&mut self, forward: bool, cx: &mut Context<Self>) {
        self.state.cycle_focus_pane(forward);
        self.sync_focused_session_with_daemon();
        cx.notify();
    }

    pub fn set_split_ratio(
        &mut self,
        split_id: PaneId,
        ratio: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.set_split_ratio(split_id, ratio) {
            self.last_pane_terminal_sizes.clear();
            self.resize_visible_terminals();
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn equalize_splits(&mut self, cx: &mut Context<Self>) {
        self.state.equalize_splits();
        self.resizing_split = None;
        self.last_pane_terminal_sizes.clear();
        self.resize_visible_terminals();
        cx.notify();
    }

    pub fn swap_panes(&mut self, a: PaneId, b: PaneId, cx: &mut Context<Self>) -> bool {
        if self.state.swap_panes(a, b) {
            self.last_pane_terminal_sizes.clear();
            self.resize_visible_terminals();
            self.sync_focused_session_with_daemon();
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn move_focused_pane(&mut self, forward: bool, cx: &mut Context<Self>) -> bool {
        if self.state.move_focused_pane(forward) {
            self.last_pane_terminal_sizes.clear();
            self.resize_visible_terminals();
            self.sync_focused_session_with_daemon();
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn nudge_focused_split_ratio(
        &mut self,
        axis: SplitAxis,
        delta: f32,
        cx: &mut Context<Self>,
    ) -> bool {
        if self.state.nudge_focused_split_ratio(axis, delta) {
            self.last_pane_terminal_sizes.clear();
            self.resize_visible_terminals();
            cx.notify();
            true
        } else {
            false
        }
    }

    pub fn start_rename_session(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        if self.state.start_rename_session(sid) {
            cx.notify();
        }
    }

    pub fn start_rename_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        if self.state.start_rename_group(group_id) {
            cx.notify();
        }
    }

    pub fn commit_rename_session(&mut self, cx: &mut Context<Self>) {
        if self.state.renaming_group_id.is_some() {
            if self.state.commit_rename_group().is_some() {
                self.persist_terminal_prefs();
            }
            cx.notify();
            return;
        }
        if let Some((sid, label)) = self.state.commit_rename_session() {
            self.bridge.rename_session(sid, label);
        }
        cx.notify();
    }

    pub fn cancel_rename_session(&mut self, cx: &mut Context<Self>) {
        self.state.cancel_rename_session();
        cx.notify();
    }

    // -------------------------------------------------------------------------
    // Sidebar Multi-Select & Batch Actions (Agents/Threads + Projects)
    // -------------------------------------------------------------------------

    pub fn clear_multi_selection(&mut self, cx: &mut Context<Self>) {
        if self.state.has_multi_selection() {
            self.state.clear_multi_selection();
            cx.notify();
        }
    }

    pub fn handle_sidebar_thread_click(
        &mut self,
        sid: SessionId,
        modifiers: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) {
        if self.state.renaming_session_id == Some(sid) {
            return;
        }
        if modifiers.platform {
            self.state.toggle_multi_select_session(sid);
            cx.notify();
            return;
        }
        if modifiers.shift {
            self.state.range_select_session(sid);
            cx.notify();
            return;
        }
        self.state.clear_multi_selection();
        self.state.last_clicked_session_id = Some(sid);
        self.select_session(sid, cx);
    }

    pub fn handle_sidebar_project_click(
        &mut self,
        path: String,
        modifiers: gpui::Modifiers,
        cx: &mut Context<Self>,
    ) {
        if modifiers.platform {
            self.state.toggle_multi_select_project(&path);
            cx.notify();
            return;
        }
        if modifiers.shift {
            self.state.range_select_project(&path);
            cx.notify();
            return;
        }
        self.state.clear_multi_selection();
        self.state.last_clicked_project_path = Some(path.clone());
        self.select_project(path, cx);
    }

    pub fn on_sidebar_thread_right_click(
        &mut self,
        sid: SessionId,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        if self.state.multi_selected_sessions.contains(&sid)
            && self.state.multi_selected_sessions.len() >= 2
        {
            let selected = self.state.multi_selected_sessions_ordered();
            self.open_context_menu(event, ContextMenuTarget::MultiThreads(selected), cx);
        } else {
            self.open_context_menu(event, ContextMenuTarget::Thread(sid), cx);
        }
    }

    pub fn on_sidebar_project_right_click(
        &mut self,
        path: String,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        if self.state.multi_selected_projects.contains(&path)
            && self.state.multi_selected_projects.len() >= 2
        {
            let selected = self.state.multi_selected_projects_ordered();
            self.open_context_menu(event, ContextMenuTarget::MultiProjects(selected), cx);
        } else {
            self.open_context_menu(event, ContextMenuTarget::Project(path), cx);
        }
    }

    pub fn add_thread_to_multi_select(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.state.add_session_to_multi_select(sid);
        cx.notify();
    }

    pub fn add_project_to_multi_select(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.state.add_project_to_multi_select(&path);
        cx.notify();
    }

    pub fn group_sessions(&mut self, sids: Vec<SessionId>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if let Some(group) = self.state.create_thread_group(None, sids) {
            self.persist_terminal_prefs();
            self.state.status_banner = Some(format!(
                "Grouped {} threads into \"{}\".",
                group.session_ids.len(),
                group.name
            ));
            cx.notify();
        }
    }

    pub fn group_selected_sessions(&mut self, cx: &mut Context<Self>) {
        let sids = self.state.multi_selected_sessions_ordered();
        self.group_sessions(sids, cx);
    }

    pub fn toggle_thread_group_collapsed(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.state.toggle_thread_group_collapsed(&group_id);
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn ungroup_thread_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if self.state.ungroup_threads(&group_id) {
            self.persist_terminal_prefs();
            cx.notify();
        }
    }

    pub fn leave_thread_group(&mut self, sids: Vec<SessionId>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let removed = self.state.remove_sessions_from_groups(&sids);
        if removed > 0 {
            self.persist_terminal_prefs();
            let noun = if removed == 1 { "thread" } else { "threads" };
            self.state.status_banner = Some(format!("Removed {removed} {noun} from group."));
            cx.notify();
        }
    }

    pub fn move_sessions_to_group(
        &mut self,
        sids: Vec<SessionId>,
        target_group_id: String,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let target_name = self
            .state
            .thread_groups
            .iter()
            .find(|g| g.id == target_group_id)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "group".to_string());
        let moved = self.state.move_sessions_to_group(&sids, &target_group_id);
        if moved > 0 {
            self.persist_terminal_prefs();
            let noun = if moved == 1 { "thread" } else { "threads" };
            self.state.status_banner = Some(format!("Moved {moved} {noun} to \"{target_name}\"."));
            cx.notify();
        }
    }

    pub fn open_sessions_in_split_group(&mut self, sids: Vec<SessionId>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let opened = self.state.open_sessions_in_split_group(&sids);
        if opened > 0 {
            self.state.clear_multi_selection();
            self.sync_pane_resources();
            self.last_pane_terminal_sizes.clear();
            self.sync_focused_session_with_daemon();
            self.state.status_banner = Some(format!("Opened {opened} threads in Split View."));
            cx.notify();
        }
    }

    pub fn remove_sessions_batch(&mut self, sids: Vec<SessionId>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let mut removed = 0usize;
        for sid in sids {
            if self
                .state
                .session_by_id(sid)
                .is_some_and(|s| s.role != SessionRole::Assistant)
            {
                self.bridge.kill_session(sid);
                self.state.remove_session(sid);
                removed += 1;
            }
        }
        self.state.multi_selected_sessions.clear();
        if removed > 0 {
            self.persist_terminal_prefs();
            self.state.status_banner = Some(format!("Closed {removed} threads."));
        }
        cx.notify();
    }

    pub fn set_sessions_party_mode_batch(
        &mut self,
        sids: Vec<SessionId>,
        enabled: bool,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let mut updated = 0usize;
        for sid in sids {
            if let Some(sess) = self
                .state
                .sessions
                .iter_mut()
                .find(|s| s.id == sid && s.mode == SessionMode::Gui)
            {
                sess.party_mode = enabled;
                self.bridge.set_session_party_mode(sid, enabled);
                updated += 1;
            }
        }
        if updated > 0 {
            self.state.status_banner = Some(format!(
                "Party Mode {} for {updated} threads.",
                if enabled { "ON" } else { "OFF" }
            ));
        }
        cx.notify();
    }

    pub fn set_sessions_knowledge_mode_batch(
        &mut self,
        sids: Vec<SessionId>,
        mode: KnowledgeMode,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let mut updated = 0usize;
        for sid in sids {
            if let Some(sess) = self
                .state
                .sessions
                .iter_mut()
                .find(|s| s.id == sid && s.mode == SessionMode::Gui)
            {
                sess.knowledge_mode = mode;
                self.bridge.set_session_knowledge_mode(sid, mode);
                updated += 1;
            }
        }
        if updated > 0 {
            let label = match mode {
                KnowledgeMode::OneForAll => "One-for-All",
                KnowledgeMode::Own => "Own",
            };
            self.state.status_banner = Some(format!(
                "Set knowledge mode to {label} for {updated} threads."
            ));
        }
        cx.notify();
    }

    pub fn close_thread_group_sessions(&mut self, group_id: String, cx: &mut Context<Self>) {
        let sids = self.state.thread_group_session_ids(&group_id);
        self.state.ungroup_threads(&group_id);
        self.remove_sessions_batch(sids, cx);
    }

    pub fn group_projects(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if let Some(group) = self.state.create_project_group(None, paths) {
            self.persist_terminal_prefs();
            self.state.status_banner = Some(format!(
                "Grouped {} projects into \"{}\".",
                group.project_paths.len(),
                group.name
            ));
            cx.notify();
        }
    }

    pub fn group_selected_projects(&mut self, cx: &mut Context<Self>) {
        let paths = self.state.multi_selected_projects_ordered();
        self.group_projects(paths, cx);
    }

    pub fn toggle_project_group_collapsed(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.state.toggle_project_group_collapsed(&group_id);
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn ungroup_project_group(&mut self, group_id: String, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if self.state.ungroup_projects(&group_id) {
            self.persist_terminal_prefs();
            cx.notify();
        }
    }

    pub fn leave_project_group(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let removed = self.state.remove_projects_from_groups(&paths);
        if removed > 0 {
            self.persist_terminal_prefs();
            let noun = if removed == 1 { "project" } else { "projects" };
            self.state.status_banner = Some(format!("Removed {removed} {noun} from group."));
            cx.notify();
        }
    }

    pub fn move_projects_to_group(
        &mut self,
        paths: Vec<String>,
        target_group_id: String,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let target_name = self
            .state
            .project_groups
            .iter()
            .find(|g| g.id == target_group_id)
            .map(|g| g.name.clone())
            .unwrap_or_else(|| "group".to_string());
        let moved = self.state.move_projects_to_group(&paths, &target_group_id);
        if moved > 0 {
            self.persist_terminal_prefs();
            let noun = if moved == 1 { "project" } else { "projects" };
            self.state.status_banner = Some(format!("Moved {moved} {noun} to \"{target_name}\"."));
            cx.notify();
        }
    }

    pub fn set_projects_collapsed_batch(
        &mut self,
        paths: Vec<String>,
        collapsed: bool,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let target_set: std::collections::HashSet<String> = paths.into_iter().collect();
        for proj in &mut self.state.projects {
            if target_set.contains(&proj.path) {
                proj.collapsed = collapsed;
            }
        }
        cx.notify();
    }

    pub fn close_threads_in_projects_batch(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        let mut sids = Vec::new();
        for p in &paths {
            for s in self.state.sessions_for_project(p) {
                sids.push(s.id);
            }
        }
        self.remove_sessions_batch(sids, cx);
    }

    pub fn remove_projects_batch(&mut self, paths: Vec<String>, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let count = paths.len();
        for p in paths {
            self.state.remove_project(&p);
            self.bridge.remove_project(p);
        }
        self.state.multi_selected_projects.clear();
        if count > 0 {
            self.persist_terminal_prefs();
            self.state.status_banner = Some(format!("Removed {count} projects from sidebar."));
        }
        cx.notify();
    }

    pub fn remove_project_group_projects(&mut self, group_id: String, cx: &mut Context<Self>) {
        let paths = self.state.project_group_paths(&group_id);
        self.state.ungroup_projects(&group_id);
        self.remove_projects_batch(paths, cx);
    }

    pub fn move_session_order(&mut self, sid: SessionId, delta: isize, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if self.state.move_session_order(sid, delta) {
            self.persist_terminal_prefs();
            cx.notify();
        }
    }

    pub fn reorder_session_before(
        &mut self,
        dragged: SessionId,
        target: SessionId,
        cx: &mut Context<Self>,
    ) {
        if self.state.reorder_session_before(dragged, target) {
            self.persist_terminal_prefs();
            cx.notify();
        }
    }

    pub fn on_sidebar_thread_mouse_down(
        &mut self,
        sid: SessionId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if event.modifiers.platform || event.modifiers.shift {
            self.dragging_sidebar_session = None;
            self.drag_over_sidebar_session = None;
            return;
        }
        if event.click_count >= 2 {
            self.dragging_sidebar_session = None;
            self.drag_over_sidebar_session = None;
            self.start_rename_session(sid, cx);
            return;
        }
        if self.state.renaming_session_id == Some(sid) {
            return;
        }
        self.dragging_sidebar_session = Some(sid);
        self.drag_over_sidebar_session = None;
    }

    pub fn on_sidebar_thread_mouse_move(
        &mut self,
        target_sid: SessionId,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(dragged) = self.dragging_sidebar_session else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        if dragged != target_sid && self.drag_over_sidebar_session != Some(target_sid) {
            self.drag_over_sidebar_session = Some(target_sid);
            cx.notify();
        }
    }

    pub fn on_pane_header_mouse_down(
        &mut self,
        pane_id: PaneId,
        _event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.focus_pane(pane_id, cx);
        if self.state.pane_count() > 1 {
            self.dragging_pane_id = Some(pane_id);
            self.drag_over_pane_id = None;
        }
    }

    pub fn on_pane_leaf_mouse_move(
        &mut self,
        pane_id: PaneId,
        event: &MouseMoveEvent,
        cx: &mut Context<Self>,
    ) {
        let Some(dragged) = self.dragging_pane_id else {
            return;
        };
        if event.pressed_button != Some(MouseButton::Left) {
            return;
        }
        let next_over = (dragged != pane_id).then_some(pane_id);
        if self.drag_over_pane_id != next_over {
            self.drag_over_pane_id = next_over;
            cx.notify();
        }
    }

    pub fn on_split_divider_mouse_down(
        &mut self,
        split_id: PaneId,
        axis: SplitAxis,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        if event.click_count >= 2 {
            self.resizing_split = None;
            self.set_split_ratio(split_id, 0.5, cx);
            return;
        }
        let bounds = self.pane_split_bounds.borrow().get(&split_id).copied();
        if let Some(bounds) = bounds {
            let (container_origin, container_extent) = match axis {
                SplitAxis::Horizontal => (f32::from(bounds.origin.x), f32::from(bounds.size.width)),
                SplitAxis::Vertical => (f32::from(bounds.origin.y), f32::from(bounds.size.height)),
            };
            if container_extent > 1.0 {
                self.resizing_split = Some(SplitResizeDrag {
                    split_id,
                    axis,
                    container_origin,
                    container_extent,
                });
                cx.notify();
            }
        }
    }

    pub fn on_workspace_mouse_move(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if let Some(pid) = self.dragging_chat_scrollbar {
            if event.pressed_button == Some(MouseButton::Left) {
                self.scroll_chat_pane_to_mouse_y(pid, f32::from(event.position.y));
                cx.notify();
                return;
            } else {
                self.dragging_chat_scrollbar = None;
            }
        }
        if self.state.composer_selecting {
            if event.pressed_button == Some(MouseButton::Left) {
                let offset = self
                    .composer_layout
                    .borrow()
                    .offset_for_window_point(event.position);
                self.composer_auto_scroll = true;
                self.state.composer_move_to(offset, true);
                cx.notify();
                return;
            } else {
                self.state.composer_selecting = false;
            }
        }
        if event.pressed_button != Some(MouseButton::Left) {
            let mut changed = false;
            if self.resizing_split.is_some() {
                self.finish_split_resize(cx);
            }
            if self.dragging_sidebar_session.take().is_some()
                || self.drag_over_sidebar_session.take().is_some()
            {
                changed = true;
            }
            if self.dragging_pane_id.take().is_some() || self.drag_over_pane_id.take().is_some() {
                changed = true;
            }
            if changed {
                cx.notify();
            }
            return;
        }
        let Some(drag) = self.resizing_split else {
            return;
        };
        if drag.container_extent <= 1.0 {
            return;
        }
        let mouse_pos = match drag.axis {
            SplitAxis::Horizontal => f32::from(event.position.x),
            SplitAxis::Vertical => f32::from(event.position.y),
        };
        let ratio = ((mouse_pos - drag.container_origin) / drag.container_extent)
            .clamp(MIN_SPLIT_RATIO, MAX_SPLIT_RATIO);
        if self.state.set_split_ratio(drag.split_id, ratio) {
            cx.notify();
        }
    }

    pub fn finish_split_resize(&mut self, cx: &mut Context<Self>) {
        if self.resizing_split.take().is_some() {
            self.last_pane_terminal_sizes.clear();
            self.resize_visible_terminals();
            cx.notify();
        }
    }

    pub fn on_workspace_mouse_up(&mut self, _event: &MouseUpEvent, cx: &mut Context<Self>) {
        self.state.composer_selecting = false;
        self.dragging_chat_scrollbar = None;
        self.finish_split_resize(cx);
        let dragged_sid = self.dragging_sidebar_session.take();
        let over_sid = self.drag_over_sidebar_session.take();
        if let (Some(src), Some(dst)) = (dragged_sid, over_sid) {
            if src != dst {
                self.reorder_session_before(src, dst, cx);
            } else {
                cx.notify();
            }
        } else if over_sid.is_some() {
            cx.notify();
        }

        let dragged_pane = self.dragging_pane_id.take();
        let over_pane = self.drag_over_pane_id.take();
        if let (Some(src), Some(dst)) = (dragged_pane, over_pane) {
            if src != dst {
                self.swap_panes(src, dst, cx);
            } else {
                cx.notify();
            }
        } else if over_pane.is_some() {
            cx.notify();
        }
    }

    pub fn start_new_thread_view(&mut self, cx: &mut Context<Self>) {
        let project = if self.state.workspace_path.is_empty() || self.state.workspace_path == "/" {
            None
        } else {
            Some(self.state.workspace_path.clone())
        };
        self.state.open_new_agent(project, SessionMode::Gui);
        self.state.status_banner = None;
        cx.notify();
    }

    pub fn open_new_agent(
        &mut self,
        project: Option<String>,
        mode: SessionMode,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        self.state.command_palette_open = false;
        self.state.clear_multi_selection();
        if let Some(path) = &project {
            self.state.add_or_select_project(path.clone());
            self.state.clear_diff_selection();
            if self.state.daemon_connected {
                self.bridge.get_git_status(None, Some(path.clone()));
                self.bridge.list_skills(path.clone());
            }
        }
        self.state.open_new_agent(project, mode);
        self.state.status_banner = None;
        cx.notify();
    }

    pub fn start_new_thread_in_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.open_new_agent(Some(path), SessionMode::Gui, cx);
    }

    pub fn set_new_agent_mode(&mut self, mode: SessionMode, cx: &mut Context<Self>) {
        self.state.set_new_agent_mode(mode);
        self.state.close_popovers();
        cx.notify();
    }

    pub fn set_new_agent_orchestrator(&mut self, enabled: bool, cx: &mut Context<Self>) {
        self.state.set_new_agent_orchestrator(enabled);
        self.state.close_popovers();
        cx.notify();
    }

    pub fn open_new_orchestrator_in_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.open_new_agent(Some(path), SessionMode::Gui, cx);
        self.state.set_new_agent_orchestrator(true);
        cx.notify();
    }

    pub fn toggle_parent_collapsed(&mut self, parent_id: SessionId, cx: &mut Context<Self>) {
        self.state.toggle_parent_collapsed(parent_id);
        cx.notify();
    }

    pub fn set_new_agent_project(&mut self, project: Option<String>, cx: &mut Context<Self>) {
        self.state.set_new_agent_project(project.clone());
        if let Some(path) = project {
            self.state.clear_diff_selection();
            if self.state.daemon_connected {
                self.bridge.get_git_status(None, Some(path.clone()));
                self.bridge.list_skills(path);
            }
        }
        cx.notify();
    }

    pub fn toggle_project_menu(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.project_menu_open;
        self.state.close_popovers();
        self.state.project_menu_open = next;
        cx.notify();
    }

    pub fn toggle_model_menu(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.model_menu_open;
        self.state.close_popovers();
        self.model_popover_bounds.set(None);
        self.model_submenu_bounds.set(None);
        self.model_row_bounds.borrow_mut().clear();
        self.state.model_menu_open = next;
        cx.notify();
    }

    pub fn toggle_usage_popover(&mut self, cx: &mut Context<Self>) {
        let next = !self.state.usage_popover_open;
        self.state.close_popovers();
        self.state.usage_popover_open = next;
        if next {
            self.state.usage_refreshing = true;
            self.bridge.check_provider_usage(None, true);
        }
        cx.notify();
    }

    pub fn open_model_effort_submenu(
        &mut self,
        row_key: String,
        provider: AgentKind,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        let changed = self.state.model_effort_submenu.as_ref().is_none_or(|sub| {
            sub.row_key != row_key || sub.provider != provider || sub.model_id != model_id
        });
        if changed {
            self.state
                .open_model_effort_submenu(row_key, provider, model_id);
            cx.notify();
        }
    }

    pub fn close_model_effort_submenu(&mut self, cx: &mut Context<Self>) {
        if self.state.model_effort_submenu.is_some() {
            self.model_submenu_bounds.set(None);
            self.state.close_model_effort_submenu();
            cx.notify();
        }
    }

    pub fn sync_model_policy_to_daemon(&self) {
        self.bridge
            .set_model_policy(self.state.model_policy_config());
    }

    fn sync_active_gui_session_model(&mut self) {
        let Some(sid) = self
            .state
            .focused_session()
            .filter(|s| s.mode == SessionMode::Gui)
            .map(|s| s.id)
        else {
            return;
        };
        let provider = self.state.selected_provider;
        if self.state.is_provider_completely_disabled(provider)
            || self
                .state
                .is_model_hidden(provider, &self.state.selected_model_id)
        {
            return;
        }
        let effective_model = self.state.resolve_model_arg();
        if let Some(sess) = self.state.sessions.iter_mut().find(|s| s.id == sid) {
            sess.agent = provider;
            sess.model = effective_model.clone();
        }
        self.bridge
            .set_session_model(sid, Some(provider), effective_model);
    }

    pub fn select_model(&mut self, provider: AgentKind, model_id: String, cx: &mut Context<Self>) {
        if self.state.is_model_hidden(provider, &model_id) {
            self.state.status_banner = Some(format!(
                "Model `{model_id}` on {} is disabled in Settings → Models.",
                provider.display_name()
            ));
            self.state.model_menu_open = false;
            self.state.model_effort_submenu = None;
            cx.notify();
            return;
        }
        self.state.select_model(provider, model_id);
        self.model_popover_bounds.set(None);
        self.model_submenu_bounds.set(None);
        self.model_row_bounds.borrow_mut().clear();
        self.sync_active_gui_session_model();
        self.sync_model_policy_to_daemon();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn select_model_with_effort(
        &mut self,
        provider: AgentKind,
        model_id: String,
        effort: EffortLevel,
        cx: &mut Context<Self>,
    ) {
        if self.state.is_model_hidden(provider, &model_id) {
            self.state.status_banner = Some(format!(
                "Model `{model_id}` on {} is disabled in Settings → Models.",
                provider.display_name()
            ));
            self.state.model_menu_open = false;
            self.state.model_effort_submenu = None;
            self.model_submenu_bounds.set(None);
            cx.notify();
            return;
        }
        self.state
            .select_model_with_effort(provider, model_id, effort);
        self.model_popover_bounds.set(None);
        self.model_submenu_bounds.set(None);
        self.model_row_bounds.borrow_mut().clear();
        self.sync_active_gui_session_model();
        self.sync_model_policy_to_daemon();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn toggle_model_hidden(
        &mut self,
        provider: AgentKind,
        model_id: String,
        cx: &mut Context<Self>,
    ) {
        self.state.toggle_model_hidden(provider, &model_id);
        self.sync_model_policy_to_daemon();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn unhide_all_models(&mut self, cx: &mut Context<Self>) {
        self.state.unhide_all_models();
        self.sync_model_policy_to_daemon();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn set_model_group_by(&mut self, group_by: ModelGroupBy, cx: &mut Context<Self>) {
        self.state.set_model_group_by(group_by);
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn set_effort(&mut self, effort: EffortLevel, cx: &mut Context<Self>) {
        if self.state.available_efforts().is_empty() {
            return;
        }
        self.state.set_effort(effort);
        self.sync_active_gui_session_model();
        cx.notify();
    }

    pub fn open_settings(&mut self, tab: SettingsTab, cx: &mut Context<Self>) {
        let entering_remote = tab == SettingsTab::Remote
            && !(self.state.center_view == CenterView::Settings
                && self.state.settings_tab == SettingsTab::Remote);
        let entering_usage = tab == SettingsTab::Usage
            && !(self.state.center_view == CenterView::Settings
                && self.state.settings_tab == SettingsTab::Usage);
        self.state.close_popovers();
        self.state.command_palette_open = false;
        self.state.open_settings(tab);
        if entering_remote {
            // Refresh live fleet remotes + paired companion devices whenever the tab is opened.
            self.bridge.list_remotes();
            self.bridge.list_paired_devices();
        }
        if entering_usage {
            self.state.usage_refreshing = true;
            self.bridge.check_provider_usage(None, true);
        }
        cx.notify();
    }

    pub fn close_settings(&mut self, cx: &mut Context<Self>) {
        self.state.close_settings();
        cx.notify();
    }

    pub fn toggle_mega_mode(&mut self, cx: &mut Context<Self>) {
        self.state.toggle_mega_mode();
        self.persist_terminal_prefs();
        cx.notify();
    }

    /// Stops polling and background daemon bridge loops immediately during app quit.
    pub fn shutdown_bridge_now(&mut self) {
        self.poll_task = None;
        self.bridge.shutdown_now();
    }

    pub fn open_assistant(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if let Some(id) = self.state.assistant_session().map(|s| s.id) {
            self.select_session(id, cx);
            return;
        }
        let ws = self.active_workspace_dir();
        let agent = self.preferred_gui_agent();
        if self.state.is_provider_completely_disabled(agent) {
            self.state.status_banner = Some(
                "Cannot open Shepherd: all models are disabled in Settings → Models.".to_string(),
            );
            cx.notify();
            return;
        }
        let model = self.state.resolve_model_arg_for_provider(agent);
        self.sync_model_policy_to_daemon();
        self.bridge
            .get_or_create_assistant(Some(ws), Some(agent), model);
        if !self.state.daemon_connected {
            self.state.status_banner =
                Some("Starting xqcd daemon — opening Shepherd assistant…".to_string());
        }
        cx.notify();
    }

    /// Triggers an empirical verification command run against a project workspace.
    pub fn verify_project(
        &mut self,
        path: String,
        command: Option<String>,
        cx: &mut Context<Self>,
    ) {
        if let Some(proj) = self.state.projects.iter_mut().find(|p| p.path == path) {
            proj.verification_status = xqcode_proto::VerificationStatus::Verifying;
        }
        self.state.status_banner = Some(format!(
            "Running empirical verification for {}…",
            std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&path)
        ));
        self.bridge.verify_project(path, command, Some(120));
        cx.notify();
    }

    /// Pivots a project's objective/direction in one step via `xqcd`.
    pub fn steer_project(
        &mut self,
        path: String,
        direction: String,
        abort_active_swarms: bool,
        cx: &mut Context<Self>,
    ) {
        let trimmed = direction.trim().to_string();
        if trimmed.is_empty() {
            return;
        }
        self.bridge
            .steer_project(path.clone(), trimmed.clone(), abort_active_swarms, true);
        self.state.status_banner = Some(format!(
            "Pivoting {} -> {}",
            std::path::Path::new(&path)
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or(&path),
            trimmed
        ));
        cx.notify();
    }

    /// Prefills Shepherd's composer so the user can type a new direction for a project in 1 click.
    pub fn prefill_shepherd_pivot(
        &mut self,
        project_name: String,
        project_path: String,
        cx: &mut Context<Self>,
    ) {
        self.open_assistant(cx);
        let prefill = format!("Pivot project \"{project_name}\" ({project_path}) to: ");
        let existing_len = self.state.composer_text.len();
        self.state
            .composer_replace_range(Some(0..existing_len), &prefill);
        cx.notify();
    }

    pub fn toggle_one_for_all_master(&mut self, cx: &mut Context<Self>) {
        self.state.one_for_all.enabled = !self.state.one_for_all.enabled;
        self.bridge
            .set_one_for_all_config(self.state.one_for_all.clone());
        cx.notify();
    }

    pub fn toggle_one_for_all_mcp(&mut self, cx: &mut Context<Self>) {
        self.state.one_for_all.share_mcp = !self.state.one_for_all.share_mcp;
        self.bridge
            .set_one_for_all_config(self.state.one_for_all.clone());
        cx.notify();
    }

    pub fn toggle_one_for_all_skills(&mut self, cx: &mut Context<Self>) {
        self.state.one_for_all.share_skills = !self.state.one_for_all.share_skills;
        self.bridge
            .set_one_for_all_config(self.state.one_for_all.clone());
        cx.notify();
    }

    pub fn toggle_one_for_all_memory(&mut self, cx: &mut Context<Self>) {
        self.state.one_for_all.share_memory = !self.state.one_for_all.share_memory;
        self.bridge
            .set_one_for_all_config(self.state.one_for_all.clone());
        cx.notify();
    }

    pub fn set_agent_knowledge_mode(
        &mut self,
        agent: AgentKind,
        mode: KnowledgeMode,
        cx: &mut Context<Self>,
    ) {
        self.state
            .one_for_all
            .agent_modes
            .insert(agent.as_str().to_string(), mode);
        self.bridge
            .set_one_for_all_config(self.state.one_for_all.clone());
        cx.notify();
    }

    pub fn refresh_usage_limits(&mut self, cx: &mut Context<Self>) {
        self.state.usage_refreshing = true;
        self.bridge.check_provider_usage(None, true);
        cx.notify();
    }

    pub fn toggle_provider_usage_limit(&mut self, agent: AgentKind, cx: &mut Context<Self>) {
        let entry = self.state.usage_limits.providers.entry(agent).or_default();
        entry.enabled = !entry.enabled;
        if entry.enabled
            && entry.min_remaining_5h_pct.is_none()
            && entry.min_remaining_weekly_pct.is_none()
        {
            entry.min_remaining_5h_pct = Some(50);
        }
        self.bridge
            .set_usage_limits(self.state.usage_limits.clone());
        cx.notify();
    }

    pub fn set_provider_usage_5h_floor(
        &mut self,
        agent: AgentKind,
        pct: Option<u8>,
        cx: &mut Context<Self>,
    ) {
        let clamped = pct.map(|p| p.min(100));
        let entry = self.state.usage_limits.providers.entry(agent).or_default();
        entry.min_remaining_5h_pct = clamped;
        if clamped.is_some() {
            entry.enabled = true;
        }
        self.bridge
            .set_usage_limits(self.state.usage_limits.clone());
        cx.notify();
    }

    pub fn set_provider_usage_weekly_floor(
        &mut self,
        agent: AgentKind,
        pct: Option<u8>,
        cx: &mut Context<Self>,
    ) {
        let clamped = pct.map(|p| p.min(100));
        let entry = self.state.usage_limits.providers.entry(agent).or_default();
        entry.min_remaining_weekly_pct = clamped;
        if clamped.is_some() {
            entry.enabled = true;
        }
        self.bridge
            .set_usage_limits(self.state.usage_limits.clone());
        cx.notify();
    }

    pub fn toggle_session_knowledge_mode(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(current) = self.state.session_by_id(sid).map(|s| s.knowledge_mode) else {
            return;
        };
        let next = match current {
            KnowledgeMode::OneForAll => KnowledgeMode::Own,
            KnowledgeMode::Own => KnowledgeMode::OneForAll,
        };
        if let Some(sess) = self.state.sessions.iter_mut().find(|s| s.id == sid) {
            sess.knowledge_mode = next;
        }
        self.bridge.set_session_knowledge_mode(sid, next);
        cx.notify();
    }

    /// Flips Party Mode for a thread: optimistic local toggle, then syncs `SetSessionPartyMode`.
    pub fn toggle_session_party_mode(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(current) = self.state.session_by_id(sid).map(|s| s.party_mode) else {
            return;
        };
        let enabled = !current;
        self.state.toggle_party_mode_local(sid);
        self.bridge.set_session_party_mode(sid, enabled);
        self.state.status_banner = Some(if enabled {
            "Party Mode ON — this thread is now wildly creative.".to_string()
        } else {
            "Party Mode off — back to business.".to_string()
        });
        cx.notify();
    }

    /// Requests a fresh single-use pairing ticket (QR + URI) from `xqcd` and shows Settings → Remote.
    pub fn generate_pairing_qr(&mut self, cx: &mut Context<Self>) {
        if !(self.state.center_view == CenterView::Settings
            && self.state.settings_tab == SettingsTab::Remote)
        {
            self.open_settings(SettingsTab::Remote, cx);
        }
        self.bridge
            .create_pairing_ticket(Some(300), Some("xQcode Desktop".to_string()));
        if !self.state.daemon_connected {
            self.state.status_banner =
                Some("Starting xqcd daemon — generating pairing QR…".to_string());
        }
        cx.notify();
    }

    pub fn copy_pairing_uri(&mut self, cx: &mut Context<Self>) {
        if let Some(uri) = self
            .state
            .pairing_ticket
            .as_ref()
            .map(|t| t.pairing_uri.clone())
        {
            self.copy_text(uri, "pairing URI", cx);
        }
    }

    pub fn refresh_paired_devices(&mut self, cx: &mut Context<Self>) {
        self.bridge.list_remotes();
        self.bridge.list_paired_devices();
        cx.notify();
    }

    pub fn revoke_paired_device(&mut self, device_id: Uuid, cx: &mut Context<Self>) {
        if self.state.mark_paired_device_revoked(device_id) {
            self.bridge.revoke_paired_device(device_id);
        }
        cx.notify();
    }

    /// Push-to-talk toggle (Mic button / ⌘⇧V): starts or stops on-device voice capture.
    /// The transcript arrives via `VoiceTranscriptReady` and is inserted into the composer.
    pub fn toggle_voice_capture(&mut self, cx: &mut Context<Self>) {
        if self.state.voice_status.recording {
            let target = if self.state.center_view == CenterView::Session {
                self.state
                    .selected_session()
                    .filter(|s| s.mode == SessionMode::Gui)
                    .map(|s| s.id)
            } else {
                None
            };
            self.state.voice_status.recording = false;
            self.bridge.stop_voice_capture(target, false);
            self.state.status_banner = Some("Transcribing voice prompt…".to_string());
        } else {
            self.state.voice_status.recording = true;
            self.state.voice_status.duration_ms = 0;
            self.bridge.start_voice_capture();
            self.state.status_banner = Some(if self.state.daemon_connected {
                "Listening… press ⌘⇧V or the mic again to stop.".to_string()
            } else {
                "Starting xqcd daemon — voice capture queued…".to_string()
            });
        }
        cx.notify();
    }

    pub fn delete_shared_memory(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.state.shared_memories.retain(|m| m.id != id);
        self.bridge.delete_memory(id);
        cx.notify();
    }

    pub fn copy_mcp_config_snippet(&mut self, cx: &mut Context<Self>) {
        let snippet = serde_json::json!({
            "mcpServers": {
                "xqc-mcp": {
                    "command": "xqc",
                    "args": ["mcp"]
                }
            }
        });
        let formatted = serde_json::to_string_pretty(&snippet).unwrap_or_else(|_| {
            r#"{"mcpServers":{"xqc-mcp":{"command":"xqc","args":["mcp"]}}}"#.to_string()
        });
        self.copy_text(formatted, "xqc-mcp config", cx);
    }

    pub fn open_context_menu(
        &mut self,
        event: &MouseDownEvent,
        target: ContextMenuTarget,
        cx: &mut Context<Self>,
    ) {
        let x: f32 = event.position.x.into();
        let y: f32 = event.position.y.into();
        self.state.open_context_menu(x, y, target);
        cx.notify();
    }

    pub fn close_popovers(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        cx.notify();
    }

    pub fn remove_project_from_sidebar(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.state.remove_project(&path);
        self.bridge.remove_project(path);
        cx.notify();
    }

    pub fn reveal_path_in_finder(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let target = Path::new(&path);
        if target.is_dir() {
            cx.reveal_path(target);
        } else {
            self.state.status_banner = Some(format!(
                "Cannot reveal path: directory does not exist ({path})."
            ));
            cx.notify();
        }
    }

    pub fn select_project(&mut self, path: String, cx: &mut Context<Self>) {
        self.state.add_or_select_project(path.clone());
        self.bridge.add_project(path.clone(), None);
        self.state.clear_diff_selection();
        // If the currently selected session belongs to another project, switch to top thread in this project (or empty composer).
        let current_matches = self
            .state
            .selected_session()
            .is_some_and(|s| s.workspace_path == path);
        if !current_matches {
            if let Some(sid) = self.state.sessions_for_project(&path).first().map(|s| s.id) {
                self.state.select_session(sid);
            } else {
                self.state
                    .open_new_agent(Some(path.clone()), self.state.new_session_mode);
            }
        } else if self.state.center_view == CenterView::Settings {
            self.state.close_settings();
        }
        self.state.set_new_agent_project(Some(path.clone()));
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
        let target = Path::new(&path);
        if target.is_dir() {
            cx.reveal_path(target);
        } else {
            self.state.status_banner = Some(format!(
                "Cannot reveal workspace: directory does not exist ({path})."
            ));
            cx.notify();
        }
    }

    pub fn create_session(&mut self, mode: SessionMode, agent: AgentKind, cx: &mut Context<Self>) {
        let workspace = if self.state.center_view == CenterView::NewAgent {
            self.state.resolved_new_agent_workspace()
        } else {
            self.active_workspace_dir()
        };
        self.create_session_in_workspace(workspace, mode, agent, cx);
    }

    pub fn create_session_in_workspace(
        &mut self,
        workspace: String,
        mode: SessionMode,
        agent: AgentKind,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        let effective_agent = if mode == SessionMode::Gui && agent == AgentKind::Shell {
            self.preferred_gui_agent()
        } else {
            agent
        };
        if effective_agent != AgentKind::Shell
            && self.state.is_provider_completely_disabled(effective_agent)
        {
            self.state.status_banner = Some(format!(
                "All models for {} are disabled in Settings → Models. Enable a model first.",
                effective_agent.display_name()
            ));
            cx.notify();
            return;
        }
        let (cols, rows) = self.last_terminal_size;
        let label = match mode {
            SessionMode::Terminal => Some(if effective_agent == AgentKind::Shell {
                format!("shell ({})", project_basename(&workspace))
            } else {
                format!(
                    "{} ({})",
                    effective_agent.as_str(),
                    project_basename(&workspace)
                )
            }),
            SessionMode::Gui => None,
        };
        let model = if effective_agent == AgentKind::Shell {
            None
        } else {
            self.state.resolve_model_arg_for_provider(effective_agent)
        };

        self.bridge.create_session_with_model(
            label,
            workspace,
            mode,
            effective_agent,
            model,
            Some(cols),
            Some(rows),
        );
        if !self.state.daemon_connected {
            self.state.status_banner = Some("Starting xqcd daemon — session queued...".to_string());
        }
        cx.notify();
    }

    pub fn create_shell_terminal(&mut self, cx: &mut Context<Self>) {
        self.create_session(SessionMode::Terminal, AgentKind::Shell, cx);
    }

    pub fn open_attachment_picker(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: true,
            prompt: Some("Attach Images or Files".into()),
        });
        cx.spawn(async move |this, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && !paths.is_empty()
            {
                let _ = this.update(cx, |app, cx| {
                    app.attach_local_paths(paths, cx);
                });
            }
        })
        .detach();
    }

    pub fn attach_local_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let mut first_error: Option<String> = None;
        for path in paths {
            let display_name = path
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| path.display().to_string());
            let meta = match std::fs::metadata(&path) {
                Ok(m) => m,
                Err(err) => {
                    first_error
                        .get_or_insert_with(|| format!("Cannot access '{display_name}': {err}"));
                    continue;
                }
            };
            if !meta.is_file() {
                first_error.get_or_insert_with(|| {
                    format!("'{display_name}' is not a regular file (folders cannot be attached).")
                });
                continue;
            }
            if meta.len() > MAX_ATTACHMENT_BYTES {
                first_error.get_or_insert_with(|| {
                    format!(
                        "'{display_name}' ({}) exceeds max size of {}.",
                        xqcode_core::format_attachment_size(meta.len()),
                        xqcode_core::format_attachment_size(MAX_ATTACHMENT_BYTES)
                    )
                });
                continue;
            }
            let mut file = match std::fs::File::open(&path) {
                Ok(f) => f,
                Err(err) => {
                    first_error
                        .get_or_insert_with(|| format!("Cannot open '{display_name}': {err}"));
                    continue;
                }
            };
            let mut header = Vec::with_capacity((meta.len().min(8192)) as usize);
            if let Err(err) = file.by_ref().take(8192).read_to_end(&mut header) {
                first_error
                    .get_or_insert_with(|| format!("Failed reading '{display_name}': {err}"));
                continue;
            }
            let name = xqcode_core::sanitize_attachment_name(&display_name);
            let (mime_type, kind, _ext) = xqcode_core::sniff_mime_and_kind(&header, &name);
            let att = DraftAttachment {
                id: Uuid::new_v4(),
                name,
                path,
                mime_type,
                kind,
                size_bytes: meta.len(),
                is_staged_temp: false,
            };
            if let Err(err) = self.state.add_composer_attachment(att) {
                first_error.get_or_insert(err);
            }
        }
        if first_error.is_some() {
            self.state.composer_attachment_error = first_error;
        }
        cx.notify();
    }

    pub fn attach_clipboard_image(&mut self, image: gpui::Image, cx: &mut Context<Self>) {
        let short_id = &Uuid::new_v4().to_string()[..8];
        let ext = image.format.extension();
        let name_hint = format!("clipboard-{short_id}.{ext}");
        let size_bytes = image.bytes.len() as u64;
        match xqcode_core::stage_bytes_for_upload(
            &xqcode_core::default_staging_dir(),
            &name_hint,
            &image.bytes,
        ) {
            Ok((staged_path, mime_type, kind, display_name)) => {
                let att = DraftAttachment {
                    id: Uuid::new_v4(),
                    name: display_name,
                    path: staged_path.clone(),
                    mime_type,
                    kind,
                    size_bytes,
                    is_staged_temp: true,
                };
                if self.state.add_composer_attachment(att).is_err() {
                    let _ = std::fs::remove_file(&staged_path);
                }
            }
            Err(err) => {
                self.state.composer_attachment_error = Some(err.to_string());
            }
        }
        cx.notify();
    }

    pub fn handle_external_file_drop(
        &mut self,
        pane_id: PaneId,
        paths: &ExternalPaths,
        cx: &mut Context<Self>,
    ) {
        self.focus_pane(pane_id, cx);
        self.state.composer_file_drag_over = false;
        self.attach_local_paths(paths.paths().to_vec(), cx);
    }

    pub fn remove_composer_attachment(&mut self, id: Uuid, cx: &mut Context<Self>) {
        if let Some(att) = self.state.remove_composer_attachment(id)
            && att.is_staged_temp
        {
            let _ = std::fs::remove_file(&att.path);
        }
        cx.notify();
    }

    pub fn dismiss_composer_attachment_error(&mut self, cx: &mut Context<Self>) {
        self.state.clear_composer_attachment_error();
        cx.notify();
    }

    pub fn open_image_lightbox(&mut self, att: ChatAttachment, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.state.image_lightbox = Some(att);
        cx.notify();
    }

    pub fn close_image_lightbox(&mut self, cx: &mut Context<Self>) {
        if self.state.image_lightbox.take().is_some() {
            cx.notify();
        }
    }

    pub fn handle_composer_paste(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(item) = cx.read_from_clipboard() else {
            return;
        };
        match classify_clipboard_item(&item) {
            ClipboardPastePayload::Paths(paths) => {
                self.attach_local_paths(paths, cx);
            }
            ClipboardPastePayload::Image(img) => {
                self.attach_clipboard_image(img, cx);
            }
            ClipboardPastePayload::Text(text) => {
                self.composer_auto_scroll = true;
                self.touch_composer_caret();
                self.state.composer_insert(&text);
                cx.notify();
            }
            ClipboardPastePayload::Empty => {}
        }
    }

    pub fn submit_composer(&mut self, cx: &mut Context<Self>) {
        let has_attachments = !self.state.composer_attachments.is_empty();
        let is_text_empty = self.state.composer_text.trim().is_empty();
        if is_text_empty && !has_attachments {
            cx.notify();
            return;
        }

        if has_attachments {
            if self.state.center_view == CenterView::Session
                && let Some(session) = self.state.selected_session()
                && session.mode == SessionMode::Terminal
            {
                self.state.composer_attachment_error = Some(
                    "File attachments are supported in Chat mode only. Remove attachments to send to a terminal."
                        .to_string(),
                );
                cx.notify();
                return;
            }
            if has_attachments && self.state.is_daemon_outdated() {
                self.state.composer_attachment_error = Some(
                    "Connected to an outdated xqcd daemon that drops attachments. Use Quit Completely (App + Daemon) and relaunch xQcode."
                        .to_string(),
                );
                cx.notify();
                return;
            }
            if self.state.center_view != CenterView::Session && self.state.launch_as_orchestrator {
                self.state.composer_attachment_error = Some(
                    "File attachments are supported in Chat mode only. Switch to Chat or remove attachments to start a Swarm."
                        .to_string(),
                );
                cx.notify();
                return;
            }
        }

        let prompt = self.state.composer_clear();
        let trimmed = prompt.trim().to_string();
        let attachments = self.state.take_composer_attachments();

        if self.state.center_view == CenterView::Session
            && let Some(session) = self.state.selected_session().cloned()
        {
            if session.mode == SessionMode::Terminal {
                let mut bytes = trimmed.into_bytes();
                bytes.push(b'\r');
                self.bridge.send_pty_input(session.id, &bytes);
            } else {
                let (inputs, cleanup_paths) = split_attachments_for_send(attachments);
                self.bridge.send_prompt_with_attachments(
                    session.id,
                    trimmed,
                    inputs,
                    cleanup_paths,
                );
                if !self.state.daemon_connected {
                    self.state.status_banner =
                        Some("Connecting to xqcd daemon — prompt queued...".to_string());
                }
            }
        } else if self.state.launch_as_orchestrator {
            self.start_orchestrated_swarm_with_mission(
                trimmed,
                self.state.resolved_new_agent_workspace(),
                cx,
            );
            return;
        } else {
            // Codex/Claude flow: submitting from the New Thread view creates a real session and immediately sends the prompt.
            let agent = self.preferred_gui_agent();
            if self.state.is_provider_completely_disabled(agent)
                || self.state.visible_models().is_empty()
            {
                self.state.status_banner = Some(
                    "All models are disabled in Settings → Models. Enable at least one model to start a chat."
                        .to_string(),
                );
                self.state.composer_insert(&trimmed);
                self.state.composer_attachments = attachments;
                cx.notify();
                return;
            }
            if !self.is_provider_installed(agent) && !self.state.providers.is_empty() {
                self.state.status_banner = Some(format!(
                    "{} CLI is not installed on PATH. Pick an installed provider or open a Terminal (⌘T).",
                    agent.display_name()
                ));
                self.state.composer_insert(&trimmed);
                self.state.composer_attachments = attachments;
                cx.notify();
                return;
            }
            let title = if !trimmed.is_empty() {
                summarize_thread_title(&trimmed)
            } else if let Some(first) = attachments.first() {
                summarize_thread_title(&format!("Attachment: {}", first.name))
            } else {
                "New thread".to_string()
            };
            let workspace = self.state.resolved_new_agent_workspace();
            let model = self.state.resolve_model_arg_for_provider(agent);
            let (cols, rows) = self.last_terminal_size;
            self.pending_initial_prompt = Some(PendingInitialPrompt {
                prompt: trimmed,
                attachments,
            });
            self.bridge.create_session_with_model(
                Some(title),
                workspace,
                SessionMode::Gui,
                agent,
                model,
                Some(cols),
                Some(rows),
            );
            if !self.state.daemon_connected {
                self.state.status_banner =
                    Some("Starting xqcd daemon — creating thread...".to_string());
            }
        }

        self.scroll_focused_chat_to_bottom();
        cx.notify();
    }

    pub fn approve_selected_session(&mut self, approved: bool, cx: &mut Context<Self>) {
        let Some(sid) = self.state.selected_session_id else {
            return;
        };
        if let Some(pending) = self.state.pending_interactions.get(&sid).cloned() {
            let opt_id = if approved {
                pending
                    .options
                    .iter()
                    .find(|o| {
                        o.kind
                            .as_deref()
                            .is_some_and(|k| k.to_ascii_lowercase().starts_with("allow"))
                    })
                    .or_else(|| pending.options.first())
                    .map(|o| o.id.clone())
            } else {
                pending
                    .options
                    .iter()
                    .find(|o| {
                        o.kind.as_deref().is_some_and(|k| {
                            let kl = k.to_ascii_lowercase();
                            kl.starts_with("reject") || kl.starts_with("deny") || kl == "cancel"
                        })
                    })
                    .map(|o| o.id.clone())
            };
            self.respond_interaction(sid, pending.request_id, opt_id, Some(approved), None, cx);
            return;
        }
        self.bridge.approve_action(sid, approved, None);
        cx.notify();
    }

    pub fn respond_interaction(
        &mut self,
        session_id: SessionId,
        request_id: String,
        option_id: Option<String>,
        approved: Option<bool>,
        text: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.state.pending_interactions.remove(&session_id);
        self.state.interaction_text_drafts.remove(&session_id);
        if self.state.active_interaction_input == Some(session_id) {
            self.state.active_interaction_input = None;
            self.aux_marked_range = None;
        }
        self.bridge
            .respond_interaction(session_id, request_id, option_id, approved, text);
        cx.notify();
    }

    pub fn toggle_plan_expanded(
        &mut self,
        session_id: SessionId,
        currently_expanded: bool,
        cx: &mut Context<Self>,
    ) {
        self.state
            .plan_expanded_overrides
            .insert(session_id, !currently_expanded);
        cx.notify();
    }

    pub fn focus_interaction_text_input(
        &mut self,
        session_id: SessionId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        self.state.active_interaction_input = Some(session_id);
        self.aux_marked_range = None;
        cx.notify();
    }

    pub fn submit_interaction_text(&mut self, session_id: SessionId, cx: &mut Context<Self>) {
        let Some(pending) = self.state.pending_interactions.get(&session_id).cloned() else {
            return;
        };
        let draft = self
            .state
            .interaction_text_drafts
            .get(&session_id)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());
        let Some(text) = draft else {
            return;
        };
        self.respond_interaction(
            session_id,
            pending.request_id,
            None,
            Some(true),
            Some(text),
            cx,
        );
    }

    pub fn handoff_selected_session(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session().cloned() else {
            return;
        };
        let installed: Vec<AgentKind> = self
            .state
            .providers
            .iter()
            .filter(|p| {
                p.installed
                    && p.agent != session.agent
                    && !self.state.is_provider_completely_disabled(p.agent)
            })
            .map(|p| p.agent)
            .collect();
        let Some(&target) = installed.first() else {
            self.state.status_banner = Some(
                "No other installed & enabled coding provider available for handoff.".to_string(),
            );
            cx.notify();
            return;
        };
        let target_model = self.state.resolve_model_arg_for_provider(target);
        self.bridge.handoff_session(
            session.id,
            target,
            target_model,
            Some("Switched provider from xQcode desktop".to_string()),
        );
        cx.notify();
    }

    pub fn kill_session(&mut self, sid: SessionId, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.bridge.kill_session(sid);
        self.state.remove_session(sid);
        cx.notify();
    }

    pub fn kill_selected_session(&mut self, cx: &mut Context<Self>) {
        if let Some(sid) = self.state.selected_session_id {
            self.kill_session(sid, cx);
        }
    }

    pub fn start_orchestrated_swarm_with_mission(
        &mut self,
        mission: String,
        workspace: String,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        self.sync_model_policy_to_daemon();
        let root_agent = self.preferred_gui_agent();
        if self.state.visible_models().is_empty()
            || self.state.is_provider_completely_disabled(root_agent)
        {
            self.state.status_banner = Some(
                "Cannot launch swarm: all models are disabled in Settings → Models.".to_string(),
            );
            cx.notify();
            return;
        }
        let root_model = self.state.resolve_model_arg_for_provider(root_agent);
        let installed: Vec<AgentKind> = self
            .state
            .providers
            .iter()
            .filter(|p| {
                p.installed
                    && p.agent != AgentKind::Shell
                    && !self.state.is_provider_completely_disabled(p.agent)
            })
            .map(|p| p.agent)
            .collect();

        let worker_agents: Vec<AgentKind> = if installed.is_empty() {
            vec![root_agent, root_agent]
        } else if self.state.general_prefs.mega_mode {
            // Mega Mode: fan out across all installed providers (minimum 2 parallel workers).
            let mut pool: Vec<AgentKind> = installed.into_iter().take(4).collect();
            if pool.len() == 1 {
                pool.push(pool[0]);
            }
            pool
        } else {
            let mut pool: Vec<AgentKind> = installed.into_iter().take(2).collect();
            if pool.len() == 1 {
                pool.push(pool[0]);
            }
            pool
        };

        self.bridge.start_orchestrated_swarm(
            mission,
            workspace,
            root_agent,
            root_model,
            worker_agents,
            SwarmPattern::ParallelFanOut,
        );
        self.state.set_new_agent_orchestrator(false);
        self.state.status_banner = Some("Launching orchestrated agent swarm…".to_string());
        cx.notify();
    }

    pub fn create_emergency_meeting(
        &mut self,
        orchestrator_id: SessionId,
        topic: Option<String>,
        cx: &mut Context<Self>,
    ) {
        self.state.close_popovers();
        self.bridge.create_meeting(orchestrator_id, topic);
        self.state.status_banner = Some("Opening emergency meeting with swarm…".to_string());
        cx.notify();
    }

    pub fn spawn_child_worker(&mut self, orchestrator_id: SessionId, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(parent) = self.state.session_by_id(orchestrator_id).cloned() else {
            return;
        };
        let child_index = self.state.child_sessions_of(orchestrator_id).len() + 1;
        let agent = self.preferred_gui_agent();
        if self.state.is_provider_completely_disabled(agent) {
            self.state.status_banner = Some(
                "Cannot spawn worker: all models are disabled in Settings → Models.".to_string(),
            );
            cx.notify();
            return;
        }
        let model = self.state.resolve_model_arg_for_provider(agent);
        let label = format!("worker-{child_index} ({})", agent.as_str());
        self.bridge.create_child_session(
            orchestrator_id,
            Some(label),
            parent.workspace_path,
            agent,
            model,
        );
        self.state.collapsed_parents.remove(&orchestrator_id);
        cx.notify();
    }

    pub fn start_installed_swarm(&mut self, cx: &mut Context<Self>) {
        let installed: Vec<AgentKind> = self
            .state
            .providers
            .iter()
            .filter(|p| p.installed && !self.state.is_provider_completely_disabled(p.agent))
            .map(|p| p.agent)
            .collect();
        if installed.is_empty() {
            self.state.status_banner = Some(
                "No installed & enabled coding CLIs available (check Settings → Models)."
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
        self.start_orchestrated_swarm_with_mission(mission, self.active_workspace_dir(), cx);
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

    pub fn toggle_tool_step(&mut self, id: Uuid, cx: &mut Context<Self>) {
        self.state.toggle_tool_step(id);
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

    fn terminal_point_to_cell_for_pane(
        &self,
        pane_id: PaneId,
        position: Point<Pixels>,
        cols: u16,
        rows: u16,
    ) -> TermCellPos {
        const GRID_PAD_X: f32 = 16.0;
        const GRID_PAD_Y: f32 = 10.0;
        let bounds = self
            .pane_terminal_bounds
            .borrow()
            .get(&pane_id)
            .copied()
            .or_else(|| self.terminal_grid_bounds.get());
        let (origin_x, origin_y) = bounds
            .map(|b| (f32::from(b.origin.x), f32::from(b.origin.y)))
            .unwrap_or_else(|| {
                let x = if self.state.sidebar_open { 262.0 } else { 8.0 };
                (x, 84.0)
            });
        let rel_x = (f32::from(position.x) - origin_x - GRID_PAD_X).max(0.0);
        let rel_y = (f32::from(position.y) - origin_y - GRID_PAD_Y).max(0.0);
        let char_w = self.measured_term_char_w.max(6.0);
        let row_h = (self.state.terminal_prefs.font_size_px
            * self.state.terminal_prefs.line_height)
            .max(12.0);
        let col = ((rel_x / char_w).floor() as usize).min(usize::from(cols.saturating_sub(1)));
        let row = ((rel_y / row_h).floor() as usize).min(usize::from(rows.saturating_sub(1)));
        TermCellPos { row, col }
    }

    pub fn copy_terminal_selection(&mut self, cx: &mut Context<Self>) -> bool {
        let Some(session) = self.state.selected_session() else {
            return false;
        };
        if session.mode != SessionMode::Terminal {
            return false;
        }
        let sid = session.id;
        if let Some(selected) = self
            .state
            .terminals
            .get(&sid)
            .and_then(|t| t.selected_text())
        {
            self.copy_text(selected, "selected terminal text", cx);
            return true;
        }
        false
    }

    pub fn copy_terminal_all_output(&mut self, cx: &mut Context<Self>) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        if let Some(term) = self.state.terminals.get(&sid) {
            let text = term.visible_lines().join("\n");
            self.copy_text(text.trim_end().to_string(), "terminal output", cx);
        }
    }

    pub fn select_all_terminal(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        if let Some(term) = self.state.terminals.get_mut(&sid) {
            term.select_all();
            if self.state.terminal_prefs.copy_on_select
                && let Some(selected) = term.selected_text()
            {
                cx.write_to_clipboard(ClipboardItem::new_string(selected));
                self.state.status_banner = Some("Copied all terminal text to clipboard.".into());
            }
            cx.notify();
        }
    }

    pub fn clear_terminal_selection(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let Some(session) = self.state.selected_session() else {
            return;
        };
        let sid = session.id;
        if let Some(term) = self.state.terminals.get_mut(&sid) {
            term.clear_selection();
            cx.notify();
        }
    }

    pub fn toggle_terminal_mouse_mode(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.state.terminal_prefs.mouse_mode = !self.state.terminal_prefs.mouse_mode;
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn toggle_terminal_copy_on_select(&mut self, cx: &mut Context<Self>) {
        self.state.terminal_prefs.copy_on_select = !self.state.terminal_prefs.copy_on_select;
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn on_terminal_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        let pane_id = self.state.focused_pane_id;
        self.on_pane_terminal_mouse_down(pane_id, sid, event, window, cx);
    }

    pub fn on_pane_terminal_mouse_down(
        &mut self,
        pane_id: PaneId,
        sid: SessionId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.state.focused_pane_id != pane_id {
            self.focus_pane(pane_id, cx);
        }
        let mouse_mode = self.state.terminal_prefs.mouse_mode;
        let copy_on_select = self.state.terminal_prefs.copy_on_select;
        let (cols, rows, reporting) = self
            .state
            .terminals
            .get(&sid)
            .map(|t| (t.cols(), t.rows(), t.is_mouse_reporting_active()))
            .unwrap_or((self.last_terminal_size.0, self.last_terminal_size.1, false));
        let cell = self.terminal_point_to_cell_for_pane(pane_id, event.position, cols, rows);

        match event.button {
            MouseButton::Right => {
                if mouse_mode && reporting && !event.modifiers.shift {
                    self.state.close_popovers();
                    if let Some(bytes) = self
                        .state
                        .terminals
                        .get(&sid)
                        .map(|t| t.encode_mouse_event(2, cell.col, cell.row, true, false))
                    {
                        self.bridge.send_pty_input(sid, &bytes);
                    }
                } else {
                    self.open_context_menu(event, ContextMenuTarget::Terminal(sid), cx);
                }
            }
            MouseButton::Left => {
                self.state.close_popovers();
                if mouse_mode && reporting && !event.modifiers.shift {
                    if let Some(term) = self.state.terminals.get_mut(&sid) {
                        term.clear_selection();
                        let bytes = term.encode_mouse_event(0, cell.col, cell.row, true, false);
                        self.bridge.send_pty_input(sid, &bytes);
                    }
                } else if let Some(term) = self.state.terminals.get_mut(&sid) {
                    if event.click_count >= 3 {
                        term.select_line(cell.row);
                    } else if event.click_count == 2 {
                        term.select_word_at(cell);
                    } else {
                        term.start_selection(cell);
                    }
                    if copy_on_select
                        && event.click_count >= 2
                        && let Some(selected) = term.selected_text()
                    {
                        cx.write_to_clipboard(ClipboardItem::new_string(selected));
                        self.state.status_banner =
                            Some("Copied selected terminal text to clipboard.".into());
                    }
                }
                cx.notify();
            }
            MouseButton::Middle => {
                self.state.close_popovers();
                if mouse_mode && reporting && !event.modifiers.shift {
                    if let Some(bytes) = self
                        .state
                        .terminals
                        .get(&sid)
                        .map(|t| t.encode_mouse_event(1, cell.col, cell.row, true, false))
                    {
                        self.bridge.send_pty_input(sid, &bytes);
                    }
                } else {
                    self.paste_into_terminal(cx);
                }
            }
            _ => {}
        }
    }

    pub fn on_terminal_mouse_move(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        let pane_id = self.state.focused_pane_id;
        self.on_pane_terminal_mouse_move(pane_id, sid, event, window, cx);
    }

    pub fn on_pane_terminal_mouse_move(
        &mut self,
        pane_id: PaneId,
        sid: SessionId,
        event: &MouseMoveEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.resizing_split.is_some() {
            return;
        }
        let mouse_mode = self.state.terminal_prefs.mouse_mode;
        let (cols, rows, dragging_sel, reporting, wants_motion) = self
            .state
            .terminals
            .get(&sid)
            .map(|t| {
                (
                    t.cols(),
                    t.rows(),
                    t.selection().is_some_and(|s| s.dragging),
                    t.is_mouse_reporting_active(),
                    t.wants_mouse_motion(),
                )
            })
            .unwrap_or((
                self.last_terminal_size.0,
                self.last_terminal_size.1,
                false,
                false,
                false,
            ));

        if dragging_sel && event.pressed_button == Some(MouseButton::Left) {
            let cell = self.terminal_point_to_cell_for_pane(pane_id, event.position, cols, rows);
            if let Some(term) = self.state.terminals.get_mut(&sid) {
                term.update_selection(cell);
                cx.notify();
            }
        } else if mouse_mode && reporting && wants_motion && !event.modifiers.shift {
            let cell = self.terminal_point_to_cell_for_pane(pane_id, event.position, cols, rows);
            let button = match event.pressed_button {
                Some(MouseButton::Left) => 0,
                Some(MouseButton::Middle) => 1,
                Some(MouseButton::Right) => 2,
                _ => 3,
            };
            if let Some(bytes) = self
                .state
                .terminals
                .get(&sid)
                .map(|t| t.encode_mouse_event(button, cell.col, cell.row, true, true))
            {
                self.bridge.send_pty_input(sid, &bytes);
            }
        }
    }

    pub fn on_terminal_mouse_up(
        &mut self,
        event: &MouseUpEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        let pane_id = self.state.focused_pane_id;
        self.on_pane_terminal_mouse_up(pane_id, sid, event, window, cx);
    }

    pub fn on_pane_terminal_mouse_up(
        &mut self,
        pane_id: PaneId,
        sid: SessionId,
        event: &MouseUpEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.resizing_split.is_some() {
            return;
        }
        let mouse_mode = self.state.terminal_prefs.mouse_mode;
        let copy_on_select = self.state.terminal_prefs.copy_on_select;
        let (cols, rows, dragging_sel, reporting) = self
            .state
            .terminals
            .get(&sid)
            .map(|t| {
                (
                    t.cols(),
                    t.rows(),
                    t.selection().is_some_and(|s| s.dragging),
                    t.is_mouse_reporting_active(),
                )
            })
            .unwrap_or((
                self.last_terminal_size.0,
                self.last_terminal_size.1,
                false,
                false,
            ));

        if dragging_sel {
            if let Some(term) = self.state.terminals.get_mut(&sid) {
                term.finish_selection();
                if copy_on_select && let Some(selected) = term.selected_text() {
                    cx.write_to_clipboard(ClipboardItem::new_string(selected));
                    self.state.status_banner =
                        Some("Copied selected terminal text to clipboard.".into());
                }
            }
            cx.notify();
        } else if mouse_mode && reporting && !event.modifiers.shift {
            let cell = self.terminal_point_to_cell_for_pane(pane_id, event.position, cols, rows);
            let button = match event.button {
                MouseButton::Left => 0,
                MouseButton::Middle => 1,
                MouseButton::Right => 2,
                _ => return,
            };
            if let Some(bytes) = self
                .state
                .terminals
                .get(&sid)
                .map(|t| t.encode_mouse_event(button, cell.col, cell.row, false, false))
            {
                self.bridge.send_pty_input(sid, &bytes);
            }
        }
    }

    pub fn on_terminal_scroll(
        &mut self,
        event: &ScrollEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let Some(session) = self.state.selected_session() else {
            return;
        };
        if session.mode != SessionMode::Terminal {
            return;
        }
        let sid = session.id;
        let pane_id = self.state.focused_pane_id;
        self.on_pane_terminal_scroll(pane_id, sid, event, window, cx);
    }

    pub fn on_pane_terminal_scroll(
        &mut self,
        pane_id: PaneId,
        sid: SessionId,
        event: &ScrollEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let delta_y: f32 = match event.delta {
            gpui::ScrollDelta::Lines(pt) => pt.y,
            gpui::ScrollDelta::Pixels(pt) => {
                let py: f32 = pt.y.into();
                py / 18.0
            }
        };
        let lines = delta_y.round() as i32;
        if lines == 0 {
            return;
        }
        let mouse_mode = self.state.terminal_prefs.mouse_mode;
        let (cols, rows, reporting) = self
            .state
            .terminals
            .get(&sid)
            .map(|t| (t.cols(), t.rows(), t.is_mouse_reporting_active()))
            .unwrap_or((self.last_terminal_size.0, self.last_terminal_size.1, false));
        if mouse_mode && reporting && !event.modifiers.shift {
            let cell = self.terminal_point_to_cell_for_pane(pane_id, event.position, cols, rows);
            let button = if lines > 0 { 64 } else { 65 };
            let steps = lines.unsigned_abs().clamp(1, 5);
            if let Some(term) = self.state.terminals.get(&sid) {
                for _ in 0..steps {
                    let bytes = term.encode_mouse_event(button, cell.col, cell.row, true, false);
                    self.bridge.send_pty_input(sid, &bytes);
                }
            }
        } else if let Some(term) = self.state.terminals.get_mut(&sid) {
            term.scroll_display(lines);
            cx.notify();
        }
    }

    fn persist_terminal_prefs(&self) {
        #[cfg(not(test))]
        {
            self.state.save_preferences();
        }
    }

    pub fn set_terminal_theme(&mut self, theme_id: &str, cx: &mut Context<Self>) {
        self.state.terminal_prefs.theme_id = theme_id.to_string();
        self.persist_terminal_prefs();
        cx.notify();
    }

    pub fn cycle_terminal_theme(&mut self, cx: &mut Context<Self>) {
        self.state.terminal_prefs.theme_id = self.state.terminal_prefs.next_theme_id().to_string();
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
        self.state.close_popovers();
        self.state.toggle_command_palette();
        cx.notify();
    }

    pub fn execute_command_id(&mut self, id: &str, cx: &mut Context<Self>) {
        self.state.command_palette_open = false;
        self.state.command_palette_query.clear();
        match id {
            "open_assistant" => self.open_assistant(cx),
            "toggle_one_for_all" => self.toggle_one_for_all_master(cx),
            "new_chat" => self.start_new_thread_view(cx),
            "new_term" => self.create_shell_terminal(cx),
            "split_right" => {
                self.split_focused_pane(SplitAxis::Horizontal, None, cx);
            }
            "split_down" => {
                self.split_focused_pane(SplitAxis::Vertical, None, cx);
            }
            "close_pane" => {
                self.close_focused_pane(cx);
            }
            "focus_next_pane" => self.cycle_focus_pane(true, cx),
            "move_pane_forward" => {
                self.move_focused_pane(true, cx);
            }
            "move_pane_backward" => {
                self.move_focused_pane(false, cx);
            }
            "equalize_splits" => self.equalize_splits(cx),
            "open_project" => self.open_project_picker(cx),
            "toggle_sidebar" => self.toggle_sidebar(cx),
            "toggle_changes" => self.open_changes_drawer(cx),
            "refresh_git" => self.refresh_git_status(cx),
            "sync_hub" => self.sync_hub(cx),
            "start_swarm" => self.start_installed_swarm(cx),
            "kill_session" => self.kill_selected_session(cx),
            "tab_prefs" => self.open_settings(SettingsTab::Terminal, cx),
            "open_settings" => self.open_settings(SettingsTab::General, cx),
            "toggle_mega_mode" => self.toggle_mega_mode(cx),
            "cycle_theme" => self.cycle_terminal_theme(cx),
            "zoom_in" => self.adjust_font_size(1.0, cx),
            "zoom_out" => self.adjust_font_size(-1.0, cx),
            _ => cx.notify(),
        }
    }

    pub fn touch_composer_caret(&mut self) {
        self.composer_last_activity = Instant::now();
    }

    /// Standard macOS 530ms caret blink cycle: solid ON for 530ms after any typing/navigation,
    /// then alternates cleanly ON/OFF every 530ms while idle.
    pub fn composer_caret_visible(&self) -> bool {
        if self.state.composer_marked_range.is_some() {
            return true;
        }
        let elapsed_ms = self.composer_last_activity.elapsed().as_millis();
        (elapsed_ms / 530).is_multiple_of(2)
    }

    pub fn is_composer_input_active(&self) -> bool {
        if self.state.command_palette_open
            || self.state.is_renaming()
            || self.state.active_interaction_input.is_some()
            || self.state.center_view == CenterView::Settings
        {
            return false;
        }
        if self.state.center_view == CenterView::NewAgent
            && self.state.new_session_mode == SessionMode::Terminal
        {
            return false;
        }
        if self.state.center_view == CenterView::Session
            && let Some(session) = self.state.selected_session()
            && session.mode == SessionMode::Terminal
        {
            return false;
        }
        true
    }

    pub fn is_any_text_input_active(&self) -> bool {
        self.state.command_palette_open
            || self.state.is_renaming()
            || self.state.active_interaction_input.is_some()
            || self.is_composer_input_active()
    }

    pub fn active_input_text(&self) -> Option<&str> {
        if self.state.command_palette_open {
            Some(&self.state.command_palette_query)
        } else if self.state.is_renaming() {
            Some(&self.state.rename_draft)
        } else if let Some(sid) = self.state.active_interaction_input {
            self.state
                .interaction_text_drafts
                .get(&sid)
                .map(String::as_str)
                .or(Some(""))
        } else if self.is_composer_input_active() {
            Some(&self.state.composer_text)
        } else {
            None
        }
    }

    pub fn on_composer_mouse_down(
        &mut self,
        pane_id: PaneId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.state.focused_pane_id != pane_id {
            self.focus_pane(pane_id, cx);
        }
        self.state.close_popovers();
        let offset = self
            .composer_layout
            .borrow()
            .offset_for_window_point(event.position);
        self.composer_auto_scroll = true;
        self.touch_composer_caret();
        match event.click_count {
            0 | 1 => {
                self.state.composer_move_to(offset, event.modifiers.shift);
                self.state.composer_selecting = true;
            }
            2 => {
                self.state.composer_select_word_at(offset);
                self.state.composer_selecting = false;
            }
            _ => {
                self.state.composer_select_line_at(offset);
                self.state.composer_selecting = false;
            }
        }
        cx.notify();
    }

    pub fn on_composer_right_click(
        &mut self,
        pane_id: PaneId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle, cx);
        if self.state.focused_pane_id != pane_id {
            self.focus_pane(pane_id, cx);
        }
        self.touch_composer_caret();
        self.state.open_context_menu(
            f32::from(event.position.x),
            f32::from(event.position.y),
            ContextMenuTarget::Composer,
        );
        cx.notify();
    }

    pub fn on_chat_message_right_click(
        &mut self,
        content: String,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        self.state.open_context_menu(
            f32::from(event.position.x),
            f32::from(event.position.y),
            ContextMenuTarget::ChatMessage(content),
        );
        cx.notify();
    }

    pub fn on_chat_scrollbar_mouse_down(
        &mut self,
        pane_id: PaneId,
        event: &MouseDownEvent,
        cx: &mut Context<Self>,
    ) {
        self.dragging_chat_scrollbar = Some(pane_id);
        self.scroll_chat_pane_to_mouse_y(pane_id, f32::from(event.position.y));
        cx.notify();
    }

    pub fn scroll_chat_pane_to_mouse_y(&self, pane_id: PaneId, mouse_y: f32) {
        let handle = self.chat_scroll_for_pane(pane_id);
        let bounds = handle.bounds();
        let max_y = f32::from(handle.max_offset().y).max(0.0);
        let track_h = (f32::from(bounds.size.height) - 8.0).max(1.0);
        if max_y <= 0.5 {
            return;
        }
        let track_top = f32::from(bounds.origin.y) + 4.0;
        let frac = ((mouse_y - track_top) / track_h).clamp(0.0, 1.0);
        let cur = handle.offset();
        handle.set_offset(gpui::point(cur.x, px(-(frac * max_y))));
    }

    pub fn composer_action_cut(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let cut = if self.state.composer_has_selection() {
            self.state.composer_cut_selected()
        } else if !self.state.composer_text.is_empty() {
            Some(self.state.composer_clear())
        } else {
            None
        };
        if let Some(text) = cut {
            self.composer_auto_scroll = true;
            self.touch_composer_caret();
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.notify();
        }
    }

    pub fn composer_action_copy(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        let to_copy = if self.state.composer_has_selection() {
            Some(self.state.composer_selected_text().to_string())
        } else if !self.state.composer_text.is_empty() {
            Some(self.state.composer_text.clone())
        } else {
            None
        };
        if let Some(text) = to_copy {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            cx.notify();
        }
    }

    pub fn composer_action_paste(&mut self, cx: &mut Context<Self>) {
        self.handle_composer_paste(cx);
    }

    pub fn composer_action_select_all(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.touch_composer_caret();
        self.state.composer_select_all();
        cx.notify();
    }

    pub fn composer_action_undo(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if self.state.composer_undo() {
            self.composer_auto_scroll = true;
            self.touch_composer_caret();
            cx.notify();
        }
    }

    pub fn composer_action_redo(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        if self.state.composer_redo() {
            self.composer_auto_scroll = true;
            self.touch_composer_caret();
            cx.notify();
        }
    }

    pub fn composer_action_clear(&mut self, cx: &mut Context<Self>) {
        self.state.close_popovers();
        self.composer_auto_scroll = true;
        self.composer_layout.borrow_mut().scroll_y = 0.0;
        self.touch_composer_caret();
        let _ = self.state.composer_clear();
        cx.notify();
    }

    pub fn on_composer_scroll_wheel(&mut self, event: &ScrollEvent, cx: &mut Context<Self>) {
        let delta_px: f32 = match event.delta {
            gpui::ScrollDelta::Lines(pt) => -pt.y * COMPOSER_LINE_HEIGHT,
            gpui::ScrollDelta::Pixels(pt) => -f32::from(pt.y),
        };
        if delta_px.abs() < 0.1 {
            return;
        }
        let max_scroll = self.composer_layout.borrow().max_scroll_y();
        if max_scroll <= 0.0 {
            return;
        }
        let current = self.composer_layout.borrow().scroll_y;
        let next = (current + delta_px).clamp(0.0, max_scroll);
        self.state.composer_scroll_y = next;
        self.composer_layout.borrow_mut().scroll_y = next;
        self.composer_auto_scroll = false;
        cx.notify();
    }

    pub fn on_key_down(
        &mut self,
        event: &KeyDownEvent,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let key_lower = event.keystroke.key.to_ascii_lowercase();
        let mods = event.keystroke.modifiers;
        self.touch_composer_caret();

        // Inline interactive reply input takes priority over composer & global shortcuts.
        if let Some(sid) = self.state.active_interaction_input {
            if mods.platform {
                match key_lower.as_str() {
                    "v" => {
                        if let Some(item) = cx.read_from_clipboard()
                            && let Some(text) = item.text()
                        {
                            let single_line = text.replace(['\r', '\n'], " ");
                            self.state
                                .interaction_text_drafts
                                .entry(sid)
                                .or_default()
                                .push_str(&single_line);
                            cx.notify();
                        }
                    }
                    "backspace" => {
                        if let Some(draft) = self.state.interaction_text_drafts.get_mut(&sid) {
                            draft.clear();
                        }
                        cx.notify();
                    }
                    _ => {}
                }
                cx.stop_propagation();
                return;
            }
            match key_lower.as_str() {
                "escape" | "esc" => {
                    self.aux_marked_range = None;
                    self.state.active_interaction_input = None;
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" | "return" => {
                    self.aux_marked_range = None;
                    self.submit_interaction_text(sid, cx);
                    cx.stop_propagation();
                }
                "backspace" => {
                    self.aux_marked_range = None;
                    if let Some(draft) = self.state.interaction_text_drafts.get_mut(&sid) {
                        draft.pop();
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }

        // Inline thread/group rename takes strict priority over composer, terminal, and shortcuts.
        if self.state.is_renaming() {
            if mods.platform {
                match key_lower.as_str() {
                    "v" => {
                        if let Some(item) = cx.read_from_clipboard()
                            && let Some(text) = item.text()
                        {
                            let single_line = text.replace(['\r', '\n'], " ");
                            self.state.rename_draft.push_str(&single_line);
                            cx.notify();
                        }
                    }
                    "backspace" => {
                        self.state.rename_draft.clear();
                        cx.notify();
                    }
                    _ => {}
                }
                cx.stop_propagation();
                return;
            }
            match key_lower.as_str() {
                "escape" | "esc" => {
                    self.aux_marked_range = None;
                    self.cancel_rename_session(cx);
                    cx.stop_propagation();
                }
                "enter" | "return" => {
                    self.aux_marked_range = None;
                    self.commit_rename_session(cx);
                    cx.stop_propagation();
                }
                "backspace" => {
                    self.aux_marked_range = None;
                    self.state.rename_draft.pop();
                    cx.notify();
                    cx.stop_propagation();
                }
                // Let printable keys & space flow through EntityInputHandler (supports CJK IME!).
                _ => {}
            }
            return;
        }

        // Image lightbox takes Escape priority over all other overlays and views.
        if self.state.image_lightbox.is_some() && matches!(key_lower.as_str(), "escape" | "esc") {
            self.close_image_lightbox(cx);
            cx.stop_propagation();
            return;
        }

        // Global platform (Cmd on macOS) shortcuts.
        if mods.platform {
            match key_lower.as_str() {
                "k" => {
                    self.toggle_command_palette(cx);
                    cx.stop_propagation();
                    return;
                }
                "n" => {
                    self.start_new_thread_view(cx);
                    cx.stop_propagation();
                    return;
                }
                "t" => {
                    self.create_shell_terminal(cx);
                    cx.stop_propagation();
                    return;
                }
                "d" if mods.shift => {
                    self.split_focused_pane(SplitAxis::Vertical, None, cx);
                    cx.stop_propagation();
                    return;
                }
                "v" if mods.shift => {
                    self.toggle_voice_capture(cx);
                    cx.stop_propagation();
                    return;
                }
                "d" => {
                    self.split_focused_pane(SplitAxis::Horizontal, None, cx);
                    cx.stop_propagation();
                    return;
                }
                "w" if mods.shift => {
                    self.close_focused_pane(cx);
                    cx.stop_propagation();
                    return;
                }
                "]" if mods.shift => {
                    self.move_focused_pane(true, cx);
                    cx.stop_propagation();
                    return;
                }
                "[" if mods.shift => {
                    self.move_focused_pane(false, cx);
                    cx.stop_propagation();
                    return;
                }
                "]" => {
                    self.cycle_focus_pane(true, cx);
                    cx.stop_propagation();
                    return;
                }
                "[" => {
                    self.cycle_focus_pane(false, cx);
                    cx.stop_propagation();
                    return;
                }
                "left" if mods.alt => {
                    self.nudge_focused_split_ratio(SplitAxis::Horizontal, -0.05, cx);
                    cx.stop_propagation();
                    return;
                }
                "right" if mods.alt => {
                    self.nudge_focused_split_ratio(SplitAxis::Horizontal, 0.05, cx);
                    cx.stop_propagation();
                    return;
                }
                "up" if mods.alt => {
                    self.nudge_focused_split_ratio(SplitAxis::Vertical, -0.05, cx);
                    cx.stop_propagation();
                    return;
                }
                "down" if mods.alt => {
                    self.nudge_focused_split_ratio(SplitAxis::Vertical, 0.05, cx);
                    cx.stop_propagation();
                    return;
                }
                "o" => {
                    self.open_project_picker(cx);
                    cx.stop_propagation();
                    return;
                }
                "b" => {
                    self.toggle_sidebar(cx);
                    cx.stop_propagation();
                    return;
                }
                "\\" => {
                    self.toggle_right_panel(cx);
                    cx.stop_propagation();
                    return;
                }
                "r" => {
                    self.refresh_git_status(cx);
                    cx.stop_propagation();
                    return;
                }
                "=" | "+" if mods.shift => {
                    self.equalize_splits(cx);
                    cx.stop_propagation();
                    return;
                }
                "=" | "+" => {
                    self.adjust_font_size(1.0, cx);
                    cx.stop_propagation();
                    return;
                }
                "," => {
                    self.open_settings(SettingsTab::General, cx);
                    cx.stop_propagation();
                    return;
                }
                "-" => {
                    self.adjust_font_size(-1.0, cx);
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        // Command palette modal input takes precedence.
        if self.state.command_palette_open {
            match key_lower.as_str() {
                "escape" | "esc" => {
                    self.aux_marked_range = None;
                    self.state.command_palette_open = false;
                    cx.notify();
                    cx.stop_propagation();
                }
                "up" => {
                    self.state.command_palette_selected =
                        self.state.command_palette_selected.saturating_sub(1);
                    cx.notify();
                    cx.stop_propagation();
                }
                "down" => {
                    let count = self.state.filtered_commands().len();
                    if count > 0 {
                        self.state.command_palette_selected =
                            (self.state.command_palette_selected + 1).min(count - 1);
                    }
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" | "return" => {
                    self.aux_marked_range = None;
                    let cmds = self.state.filtered_commands();
                    if let Some(cmd) = cmds.get(self.state.command_palette_selected) {
                        let id = cmd.id;
                        self.execute_command_id(id, cx);
                    }
                    cx.stop_propagation();
                }
                "backspace" => {
                    self.aux_marked_range = None;
                    self.state.command_palette_query.pop();
                    self.state.command_palette_selected = 0;
                    cx.notify();
                    cx.stop_propagation();
                }
                // Printable keys & space flow through EntityInputHandler (supports CJK IME!).
                _ => {}
            }
            return;
        }

        // Settings page: Escape dismisses popovers or closes Settings; never mutate composer or PTY in background.
        if self.state.center_view == CenterView::Settings {
            if matches!(key_lower.as_str(), "escape" | "esc") {
                if self.state.context_menu.is_some()
                    || self.state.model_menu_open
                    || self.state.project_menu_open
                    || self.state.usage_popover_open
                {
                    self.state.close_popovers();
                } else {
                    self.state.close_settings();
                }
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        // New Agent page in Terminal mode: Enter launches default Login Shell (zsh) immediately.
        if self.state.center_view == CenterView::NewAgent
            && self.state.new_session_mode == SessionMode::Terminal
        {
            match key_lower.as_str() {
                "escape" | "esc" => {
                    if self.state.context_menu.is_some()
                        || self.state.model_menu_open
                        || self.state.project_menu_open
                        || self.state.usage_popover_open
                    {
                        self.state.close_popovers();
                    } else {
                        self.state.status_banner = None;
                    }
                    cx.notify();
                }
                "enter" | "return" => {
                    let workspace = self.state.resolved_new_agent_workspace();
                    self.create_session_in_workspace(
                        workspace,
                        SessionMode::Terminal,
                        AgentKind::Shell,
                        cx,
                    );
                }
                _ => {}
            }
            cx.stop_propagation();
            return;
        }

        // Active Terminal session routes keys directly to the real PTY.
        if self.state.center_view == CenterView::Session
            && let Some(session) = self.state.selected_session()
            && session.mode == SessionMode::Terminal
        {
            let sid = session.id;
            if mods.platform {
                match key_lower.as_str() {
                    "v" => {
                        self.paste_into_terminal(cx);
                        cx.stop_propagation();
                        return;
                    }
                    "c" => {
                        if !self.copy_terminal_selection(cx) {
                            self.copy_terminal_all_output(cx);
                        }
                        cx.stop_propagation();
                        return;
                    }
                    "a" => {
                        self.select_all_terminal(cx);
                        cx.stop_propagation();
                        return;
                    }
                    _ => {
                        cx.stop_propagation();
                        return;
                    }
                }
            }
            if mods.shift && key_lower == "pageup" {
                if let Some(term) = self.state.terminals.get_mut(&sid) {
                    term.scroll_display(10);
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            if mods.shift && key_lower == "pagedown" {
                if let Some(term) = self.state.terminals.get_mut(&sid) {
                    term.scroll_display(-10);
                    cx.notify();
                }
                cx.stop_propagation();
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
                    term.clear_selection();
                    term.reset_scroll();
                }
                self.bridge.send_pty_input(sid, &bytes);
                cx.notify();
            }
            cx.stop_propagation();
            return;
        }

        // Composer clipboard, undo/redo, selection & cursor editing shortcuts (GUI session or New Thread view).
        if mods.platform {
            match key_lower.as_str() {
                "v" => {
                    self.handle_composer_paste(cx);
                    cx.stop_propagation();
                    return;
                }
                "c" => {
                    let to_copy = if self.state.composer_has_selection() {
                        Some(self.state.composer_selected_text().to_string())
                    } else if !self.state.composer_text.is_empty() {
                        Some(self.state.composer_text.clone())
                    } else {
                        None
                    };
                    if let Some(text) = to_copy {
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                    }
                    cx.stop_propagation();
                    return;
                }
                "x" => {
                    let cut = if self.state.composer_has_selection() {
                        self.state.composer_cut_selected()
                    } else if !self.state.composer_text.is_empty() {
                        Some(self.state.composer_clear())
                    } else {
                        None
                    };
                    if let Some(text) = cut {
                        self.composer_auto_scroll = true;
                        cx.write_to_clipboard(ClipboardItem::new_string(text));
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "a" => {
                    self.state.composer_select_all();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "z" if mods.shift => {
                    if self.state.composer_redo() {
                        self.composer_auto_scroll = true;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "z" => {
                    if self.state.composer_undo() {
                        self.composer_auto_scroll = true;
                        cx.notify();
                    }
                    cx.stop_propagation();
                    return;
                }
                "backspace" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_delete_to_line_start();
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "left" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_line_start(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "right" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_line_end(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "up" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_doc_start(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "down" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_doc_end(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => {
                    cx.stop_propagation();
                    return;
                }
            }
        }

        // Control shortcuts on macOS (Emacs-style Ctrl+A / Ctrl+E / Ctrl+K).
        if mods.control && !mods.alt {
            match key_lower.as_str() {
                "a" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_line_start(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                "e" => {
                    self.composer_auto_scroll = true;
                    self.state.composer_move_line_end(mods.shift);
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                _ => {}
            }
        }

        match key_lower.as_str() {
            "escape" | "esc" => {
                if self.state.context_menu.is_some()
                    || self.state.model_menu_open
                    || self.state.project_menu_open
                    || self.state.usage_popover_open
                {
                    self.state.close_popovers();
                } else if self.state.has_multi_selection() {
                    self.state.clear_multi_selection();
                } else if self.state.center_view == CenterView::Settings {
                    self.state.close_settings();
                } else {
                    self.state.status_banner = None;
                    self.state.composer_unmark();
                    let head = self.state.composer_selection_head();
                    self.state.composer_move_to(head, false);
                }
                cx.notify();
                cx.stop_propagation();
            }
            "enter" | "return" => {
                if self.state.composer_marked_range.is_some() {
                    // Never submit while an IME composition is active; just confirm/unmark.
                    self.state.composer_unmark();
                    cx.notify();
                } else if mods.shift {
                    self.composer_auto_scroll = true;
                    self.state.composer_insert("\n");
                    cx.notify();
                } else {
                    self.composer_auto_scroll = true;
                    self.composer_layout.borrow_mut().scroll_y = 0.0;
                    self.submit_composer(cx);
                }
                cx.stop_propagation();
            }
            "backspace" => {
                self.composer_auto_scroll = true;
                if mods.alt {
                    self.state.composer_delete_word_back();
                } else {
                    self.state.composer_backspace();
                }
                cx.notify();
                cx.stop_propagation();
            }
            "delete" => {
                self.composer_auto_scroll = true;
                if mods.alt {
                    self.state.composer_delete_word_forward();
                } else {
                    self.state.composer_delete_forward();
                }
                cx.notify();
                cx.stop_propagation();
            }
            "left" => {
                self.composer_auto_scroll = true;
                self.state.composer_move_left_ext(mods.shift, mods.alt);
                cx.notify();
                cx.stop_propagation();
            }
            "right" => {
                self.composer_auto_scroll = true;
                self.state.composer_move_right_ext(mods.shift, mods.alt);
                cx.notify();
                cx.stop_propagation();
            }
            "up" => {
                self.composer_auto_scroll = true;
                let head = self.state.composer_selection_head();
                let mut pref_x = self.state.composer_preferred_x;
                let next =
                    self.composer_layout
                        .borrow()
                        .vertical_move_offset(head, -1, &mut pref_x);
                self.state.composer_move_to(next, mods.shift);
                self.state.composer_preferred_x = pref_x;
                cx.notify();
                cx.stop_propagation();
            }
            "down" => {
                self.composer_auto_scroll = true;
                let head = self.state.composer_selection_head();
                let mut pref_x = self.state.composer_preferred_x;
                let next = self
                    .composer_layout
                    .borrow()
                    .vertical_move_offset(head, 1, &mut pref_x);
                self.state.composer_move_to(next, mods.shift);
                self.state.composer_preferred_x = pref_x;
                cx.notify();
                cx.stop_propagation();
            }
            "home" => {
                self.composer_auto_scroll = true;
                self.state.composer_move_line_start(mods.shift);
                cx.notify();
                cx.stop_propagation();
            }
            "end" => {
                self.composer_auto_scroll = true;
                self.state.composer_move_line_end(mods.shift);
                cx.notify();
                cx.stop_propagation();
            }
            // Do NOT intercept printable characters or space here: let GPUI / macOS
            // NSTextInputContext dispatch them to EntityInputHandler so CJK IME
            // composition, dead keys, accents, emoji picker, and Latin typing all work natively!
            _ => {}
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
        self.preferred_gui_agent_for(self.state.selected_provider)
    }

    pub fn preferred_gui_agent_for(&self, preferred: AgentKind) -> AgentKind {
        if preferred != AgentKind::Shell && !self.state.is_provider_completely_disabled(preferred) {
            return preferred;
        }
        for candidate in [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
        ] {
            if self.is_provider_installed(candidate)
                && !self.state.is_provider_completely_disabled(candidate)
            {
                return candidate;
            }
        }
        for candidate in [
            AgentKind::Agy,
            AgentKind::Claude,
            AgentKind::Codex,
            AgentKind::Pi,
            AgentKind::OpenCode,
        ] {
            if !self.state.is_provider_completely_disabled(candidate) {
                return candidate;
            }
        }
        AgentKind::Agy
    }

    /// JSON state snapshot used by live TLA+ end-to-end verification harnesses.
    pub fn tla_state_snapshot(&self) -> serde_json::Value {
        let leaf_ids = self.state.leaf_pane_ids();
        let focused = self.state.focused_pane_id;
        let focused_valid = leaf_ids.contains(&focused);
        let active_ids: std::collections::HashSet<SessionId> =
            self.state.sessions.iter().map(|s| s.id).collect();
        let mut pane_sessions = serde_json::Map::new();
        let mut dangling = Vec::new();
        let mut area_sum = 0.0_f64;
        for pane_id in &leaf_ids {
            let (wf, hf) = self.state.pane_width_height_fraction(*pane_id);
            area_sum += f64::from(wf) * f64::from(hf);
            if let Some(sess) = self.state.pane_session(*pane_id) {
                pane_sessions.insert(
                    pane_id.0.to_string(),
                    serde_json::Value::String(sess.id.to_string()),
                );
                if !active_ids.contains(&sess.id) {
                    dangling.push(sess.id.to_string());
                }
            } else {
                pane_sessions.insert(pane_id.0.to_string(), serde_json::Value::Null);
            }
        }
        let mut raw_ratios = Vec::new();
        self.state.split_root.split_ratios(&mut raw_ratios);
        let split_ratios: Vec<f32> = raw_ratios.into_iter().map(|(_, r)| r).collect();
        serde_json::json!({
            "connected": self.state.daemon_connected,
            "session_count": self.state.sessions.len(),
            "session_ids": self.state.sessions.iter().map(|s| s.id.to_string()).collect::<Vec<_>>(),
            "pane_count": leaf_ids.len(),
            "leaf_pane_ids": leaf_ids.iter().map(|p| p.0.to_string()).collect::<Vec<_>>(),
            "focused_pane_id": focused.0.to_string(),
            "focused_pane_valid": focused_valid,
            "pane_sessions": pane_sessions,
            "dangling_pane_sessions": dangling,
            "split_ratios": split_ratios,
            "area_fraction_sum": area_sum,
            "settings_open": self.state.center_view == CenterView::Settings,
            "settings_tab": format!("{:?}", self.state.settings_tab),
            "one_for_all_enabled": self.state.one_for_all.enabled,
            "shared_memories_count": self.state.shared_memories.len(),
            "assistant_label": self.state.assistant_session().map(|s| s.label.clone()),
            "pairing_qr_rendered": self.pairing_qr_rendered(),
            "paired_devices_count": self.state.active_paired_device_count(),
            "party_mode_active": self.state.party_mode_active(),
        })
    }

    /// True when Settings → Remote & Pairing is visible with a non-empty square QR matrix.
    pub fn pairing_qr_rendered(&self) -> bool {
        self.state.center_view == CenterView::Settings
            && self.state.settings_tab == SettingsTab::Remote
            && self.state.pairing_ticket.as_ref().is_some_and(|t| {
                !t.qr_matrix.is_empty()
                    && t.qr_matrix.iter().all(|row| row.len() == t.qr_matrix.len())
            })
    }

    /// Execute one opt-in verification driver line (only invoked when `XQCODE_TLA_CMD_FILE` is set).
    /// Returns `true` if the driver requested app exit.
    pub fn apply_tla_driver_command(&mut self, line: &str, cx: &mut Context<Self>) -> bool {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            return false;
        }
        let mut parts = trimmed.splitn(2, ' ');
        let cmd = parts.next().unwrap_or("");
        let arg = parts.next().map(str::trim).unwrap_or("");
        match cmd {
            "snapshot" => {}
            "banner" => {
                self.state.status_banner = if arg.is_empty() {
                    None
                } else {
                    Some(arg.to_string())
                };
                cx.notify();
            }
            "open_assistant" => self.open_assistant(cx),
            "select_session" => {
                if let Ok(uuid) = Uuid::parse_str(arg) {
                    self.select_session(uuid, cx);
                }
            }
            "split_right" => {
                let sid = Uuid::parse_str(arg).ok();
                self.split_focused_pane(SplitAxis::Horizontal, sid, cx);
            }
            "split_down" => {
                let sid = Uuid::parse_str(arg).ok();
                self.split_focused_pane(SplitAxis::Vertical, sid, cx);
            }
            "resize_first_split" => {
                if let Ok(ratio) = arg.parse::<f32>()
                    && let Some(split_id) = self.state.split_node_ids().first().copied()
                {
                    self.set_split_ratio(split_id, ratio, cx);
                }
            }
            "equalize_splits" => self.equalize_splits(cx),
            "close_focused_pane" => {
                self.close_focused_pane(cx);
            }
            "focus_next_pane" => self.cycle_focus_pane(true, cx),
            "open_settings" => {
                let tab = match arg.to_ascii_lowercase().as_str() {
                    "models" => SettingsTab::Models,
                    "usage" | "limits" => SettingsTab::Usage,
                    "terminal" => SettingsTab::Terminal,
                    "remote" | "pairing" => SettingsTab::Remote,
                    _ => SettingsTab::General,
                };
                self.open_settings(tab, cx);
            }
            "generate_pairing_qr" => self.generate_pairing_qr(cx),
            "toggle_party_mode" => {
                let sid = Uuid::parse_str(arg).ok().or(self.state.selected_session_id);
                if let Some(sid) = sid {
                    self.toggle_session_party_mode(sid, cx);
                }
            }
            "close_settings" => self.close_settings(cx),
            "hide_right_panel" => {
                self.state.right_panel_open = false;
                self.resize_visible_terminals();
                cx.notify();
            }
            "quit" => return true,
            _ => {}
        }
        false
    }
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

    fn make_session(
        workspace: &str,
        mode: SessionMode,
        agent: AgentKind,
        label: &str,
    ) -> SessionInfo {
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
            role: xqcode_proto::SessionRole::default(),
            knowledge_mode: KnowledgeMode::OneForAll,
            party_mode: false,
            task_summary: None,
            meeting_orchestrator_id: None,
            parent_id: None,
            children: Vec::new(),
            die_with_parent: false,
            worktree_branch: Some("main".to_string()),
            quota_policy: QuotaPolicy::default(),
            telemetry: UsageTelemetry::default(),
            cwd: Some(workspace.to_string()),
            resume_command: None,
            plan: Vec::new(),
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
            app.bridge
                .push_local_notification(BridgeNotification::ConnectionChanged(true));
            app.bridge
                .push_local_notification(BridgeNotification::ProvidersLoaded(vec![
                    ProviderStatus {
                        agent: AgentKind::Agy,
                        binary_name: "agy".to_string(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/agy".to_string()),
                        version: Some("1.5.30".to_string()),
                        models: Vec::new(),
                    },
                    ProviderStatus {
                        agent: AgentKind::Codex,
                        binary_name: "codex".to_string(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/codex".to_string()),
                        version: Some("0.166.0".to_string()),
                        models: Vec::new(),
                    },
                ]));
            app.bridge
                .push_local_notification(BridgeNotification::SessionsLoaded(vec![
                    gui_sess.clone(),
                    term_sess.clone(),
                ]));
            app.bridge
                .push_local_notification(BridgeNotification::MessagesLoaded {
                    session_id: gui_id,
                    messages: vec![
                        ChatMessage {
                            id: new_id(),
                            session_id: gui_id,
                            role: ChatRole::User,
                            content: "Check cargo build".to_string(),
                            tool_name: None,
                            attachments: Vec::new(),
                            metadata: None,
                            created_at: Utc::now(),
                        },
                        ChatMessage {
                            id: new_id(),
                            session_id: gui_id,
                            role: ChatRole::ToolCall,
                            content: "cargo check".to_string(),
                            tool_name: Some("run_command".to_string()),
                            attachments: Vec::new(),
                            metadata: None,
                            created_at: Utc::now(),
                        },
                        ChatMessage {
                            id: new_id(),
                            session_id: gui_id,
                            role: ChatRole::Assistant,
                            content: "Build is green.\n```bash\ncargo test\n```".to_string(),
                            tool_name: None,
                            attachments: Vec::new(),
                            metadata: None,
                            created_at: Utc::now(),
                        },
                    ],
                });
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::MessageDelta {
                    session_id: gui_id,
                    role: ChatRole::Assistant,
                    delta: "Streaming token...".to_string(),
                }));
            app.bridge
                .push_local_notification(BridgeNotification::GitStatusLoaded {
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
            app.bridge
                .push_local_notification(BridgeNotification::GitDiffLoaded(GitDiffResult {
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
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::PtyOutput {
                    session_id: term_id,
                    data_b64: BASE64.encode(b"\x1b[32mPASS\x1b[0m all tests\r\n"),
                }));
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
        assert!(requests.iter().any(|r| matches!(
            r,
            DaemonRequest::CreateSession {
                mode: SessionMode::Gui,
                ..
            }
        )));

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
            DaemonRequest::SendPrompt { session_id, prompt, .. }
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

    #[gpui::test]
    fn renders_new_agent_settings_live_preview_and_context_menus_cleanly(cx: &mut TestAppContext) {
        let (app, cx) = cx.add_window_view(XqcodeApp::new_headless_test);
        let ws = app.read_with(cx, |app, _| app.state.workspace_path.clone());
        let second_ws = format!("{ws}/subproject");

        // 1. Seed providers, a second project, and both GUI + Terminal sessions.
        let gui_sess = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Polish desktop UI");
        let term_sess = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "zsh (xqc)");
        let gui_id = gui_sess.id;
        let term_id = term_sess.id;

        app.update(cx, |app, cx| {
            app.state.add_or_select_project(second_ws.clone());
            app.state.add_or_select_project(ws.clone());
            app.bridge
                .push_local_notification(BridgeNotification::ConnectionChanged(true));
            app.bridge
                .push_local_notification(BridgeNotification::ProvidersLoaded(vec![
                    ProviderStatus {
                        agent: AgentKind::Agy,
                        binary_name: "agy".to_string(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/agy".to_string()),
                        version: Some("1.5.30".to_string()),
                        models: Vec::new(),
                    },
                    ProviderStatus {
                        agent: AgentKind::Claude,
                        binary_name: "claude".to_string(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/claude".to_string()),
                        version: Some("2.1.0".to_string()),
                        models: Vec::new(),
                    },
                ]));
            app.bridge
                .push_local_notification(BridgeNotification::SessionsLoaded(vec![
                    gui_sess.clone(),
                    term_sess.clone(),
                ]));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        cx.refresh().unwrap();

        // 2. NewAgent page in Chat mode + Project dropdown + Model/Effort popover.
        app.update(cx, |app, cx| {
            app.open_new_agent(Some(ws.clone()), SessionMode::Gui, cx);
            app.toggle_project_menu(cx);
            assert!(app.state.project_menu_open);
            assert!(!app.state.model_menu_open);
        });
        cx.refresh().unwrap();

        app.update(cx, |app, cx| {
            app.set_new_agent_project(Some(second_ws.clone()), cx);
            assert!(!app.state.project_menu_open);
            assert_eq!(
                app.state.new_agent_project.as_deref(),
                Some(second_ws.as_str())
            );

            app.toggle_model_menu(cx);
            assert!(app.state.model_menu_open);
        });
        cx.refresh().unwrap();

        app.update(cx, |app, cx| {
            app.select_model(AgentKind::Claude, "claude-opus-5-5".to_string(), cx);
            app.set_effort(EffortLevel::Max, cx);
            assert!(!app.state.model_menu_open);
            assert_eq!(app.state.selected_provider, AgentKind::Claude);
            assert_eq!(app.state.selected_model_id, "claude-opus-5-5");
            assert_eq!(app.state.selected_effort, EffortLevel::Max);
        });
        cx.refresh().unwrap();

        // 3. NewAgent page in Terminal mode: Enter launches default Login Shell (zsh) immediately
        //    in resolved_new_agent_workspace(), and typing does not mutate hidden composer_text.
        app.update(cx, |app, cx| {
            app.state.composer_clear();
            app.set_new_agent_mode(SessionMode::Terminal, cx);
            let _ = app.bridge.take_recorded_requests();
        });
        cx.refresh().unwrap();

        let vcx: &mut VisualTestContext = cx;
        vcx.simulate_keystrokes("a b c");
        app.read_with(vcx, |app, _| {
            assert!(
                app.state.composer_text.is_empty(),
                "typing on NewAgent Terminal mode must not mutate hidden composer_text"
            );
        });
        vcx.simulate_keystrokes("enter");
        vcx.refresh().unwrap();

        let term_requests = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(term_requests.iter().any(|r| matches!(
            r,
            DaemonRequest::CreateSession {
                workspace_path,
                mode: SessionMode::Terminal,
                agent: AgentKind::Shell,
                ..
            } if workspace_path == &second_ws
        )));

        // 4. Settings page: General (Mega Mode toggle + typing doesn't mutate composer)
        //    and Terminal (theme/font/size/line-height/cursor/bold-as-bright + live preview).
        app.update(vcx, |app, cx| {
            app.state.composer_clear();
            app.open_settings(SettingsTab::General, cx);
            assert_eq!(app.state.center_view, CenterView::Settings);
            assert_eq!(app.state.settings_tab, SettingsTab::General);
            assert!(app.state.general_prefs.mega_mode);
        });
        vcx.refresh().unwrap();

        // Typing while in Settings must not mutate composer_text in the background.
        vcx.simulate_keystrokes("x y z");
        app.read_with(vcx, |app, _| {
            assert!(
                app.state.composer_text.is_empty(),
                "typing in Settings must not mutate composer_text"
            );
        });

        app.update(vcx, |app, cx| {
            app.toggle_mega_mode(cx);
            assert!(!app.state.general_prefs.mega_mode);
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::Terminal, cx);
            assert_eq!(app.state.settings_tab, SettingsTab::Terminal);
            app.set_terminal_theme("dracula", cx);
            app.set_terminal_font("FiraCode Nerd Font", cx);
            app.adjust_font_size(2.0, cx);
            app.set_line_height(1.45, cx);
            app.set_cursor_style(CursorStyle::Bar, cx);
            app.toggle_bold_as_bright(cx);
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.set_cursor_style(CursorStyle::Underline, cx);
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.terminal_prefs.theme_id, "dracula");
            assert_eq!(app.state.terminal_prefs.font_family, "FiraCode Nerd Font");
            assert_eq!(
                app.state.terminal_prefs.cursor_style,
                CursorStyle::Underline
            );
            assert!(!app.state.terminal_prefs.bold_as_bright);
            assert!(app.last_viewport_size.0 > 0.0 && app.last_viewport_size.1 > 0.0);
        });

        // Escape closes Settings cleanly.
        vcx.simulate_keystrokes("escape");
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert_ne!(app.state.center_view, CenterView::Settings);
        });

        // 5. Right-click SidebarContextMenu rendering for both Thread and Project targets,
        //    including extreme coordinates near viewport edge (dynamic clamping without panic).
        app.update(vcx, |app, cx| {
            app.state
                .open_context_menu(9999.0, 9999.0, ContextMenuTarget::Thread(gui_id));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.state
                .open_context_menu(9999.0, 9999.0, ContextMenuTarget::Thread(term_id));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.state
                .open_context_menu(12.0, 9999.0, ContextMenuTarget::Project(ws.clone()));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.close_popovers(cx);
            assert!(app.state.context_menu.is_none());
        });
        vcx.refresh().unwrap();

        // 6. Verify click-outside dismissal on both project-dropdown-menu and model-effort-popover.
        app.update(vcx, |app, cx| {
            app.open_new_agent(Some(ws.clone()), SessionMode::Gui, cx);
            app.toggle_project_menu(cx);
            assert!(app.state.project_menu_open);
        });
        vcx.refresh().unwrap();
        vcx.simulate_click(
            gpui::point(gpui::px(10.0), gpui::px(10.0)),
            gpui::Modifiers::default(),
        );
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert!(
                !app.state.project_menu_open,
                "clicking outside project-dropdown-menu must close it"
            );
        });

        app.update(vcx, |app, cx| {
            app.toggle_model_menu(cx);
            assert!(app.state.model_menu_open);
        });
        vcx.refresh().unwrap();
        vcx.simulate_click(
            gpui::point(gpui::px(10.0), gpui::px(10.0)),
            gpui::Modifiers::default(),
        );
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert!(
                !app.state.model_menu_open,
                "clicking outside model-effort-popover must close it"
            );
        });
    }

    #[gpui::test]
    fn renders_hierarchical_orchestrator_children_agent_icons_and_meetings(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-swarm-tree".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            );
            app.state.providers = vec![
                xqcode_proto::ProviderStatus {
                    agent: AgentKind::Agy,
                    binary_name: "agy".into(),
                    installed: true,
                    binary_path: Some("/usr/local/bin/agy".into()),
                    version: Some("1.5.30".into()),
                    models: Vec::new(),
                },
                xqcode_proto::ProviderStatus {
                    agent: AgentKind::Claude,
                    binary_name: "claude".into(),
                    installed: true,
                    binary_path: Some("/usr/local/bin/claude".into()),
                    version: Some("1.0".into()),
                    models: Vec::new(),
                },
                xqcode_proto::ProviderStatus {
                    agent: AgentKind::Codex,
                    binary_name: "codex".into(),
                    installed: true,
                    binary_path: Some("/usr/local/bin/codex".into()),
                    version: Some("1.0".into()),
                    models: Vec::new(),
                },
            ];
            app
        });

        let mut orch = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "swarm-root");
        orch.role = SessionRole::Orchestrator;
        let orch_id = orch.id;

        let mut w1 = make_session(
            &ws,
            SessionMode::Gui,
            AgentKind::Claude,
            "worker-1 (claude)",
        );
        w1.role = SessionRole::Worker;
        w1.parent_id = Some(orch_id);
        let w1_id = w1.id;

        let mut w2 = make_session(&ws, SessionMode::Gui, AgentKind::Codex, "worker-2 (codex)");
        w2.role = SessionRole::Worker;
        w2.parent_id = Some(orch_id);

        let mut meeting = make_session(
            &ws,
            SessionMode::Gui,
            AgentKind::Agy,
            "Emergency Meeting: blockers",
        );
        meeting.role = SessionRole::Meeting;
        meeting.meeting_orchestrator_id = Some(orch_id);
        let meeting_id = meeting.id;

        app.update(vcx, |app, cx| {
            app.state
                .apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![
                    orch.clone(),
                    w1.clone(),
                    w2.clone(),
                ]));
            app.select_session(orch_id, cx);
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            let roots = app.state.root_sessions_for_project(&ws);
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].id, orch_id);
            let children = app.state.child_sessions_of(orch_id);
            assert_eq!(children.len(), 2);
            assert_eq!(
                crate::theme::thread_agent_badge(AgentKind::Claude, SessionRole::Worker).0,
                "C"
            );
            assert_eq!(
                crate::theme::thread_agent_badge(AgentKind::Codex, SessionRole::Worker).0,
                "X"
            );
            assert_eq!(
                crate::theme::thread_agent_badge(AgentKind::Agy, SessionRole::Meeting).0,
                "◎"
            );
        });

        // Collapse and expand parent orchestrator cleanly.
        app.update(vcx, |app, cx| {
            app.toggle_parent_collapsed(orch_id, cx);
            assert!(app.state.is_parent_collapsed(orch_id));
        });
        vcx.refresh().unwrap();
        app.update(vcx, |app, cx| {
            app.toggle_parent_collapsed(orch_id, cx);
            assert!(!app.state.is_parent_collapsed(orch_id));
        });
        vcx.refresh().unwrap();

        // Select child worker to verify breadcrumb rendering.
        app.update(vcx, |app, cx| {
            app.select_session(w1_id, cx);
        });
        vcx.refresh().unwrap();

        // Back to orchestrator -> trigger Emergency Meeting RPC & simulate daemon SessionCreated.
        app.update(vcx, |app, cx| {
            app.select_session(orch_id, cx);
            app.create_emergency_meeting(orch_id, Some("blocker triage".into()), cx);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::CreateMeeting {
                    orchestrator_id,
                    ..
                } if orchestrator_id == &orch_id
            )));
            app.state
                .apply_bridge_notification(BridgeNotification::Event(
                    DaemonEvent::SessionCreated {
                        session: meeting.clone(),
                    },
                ));
            // Sibling meeting sits at root level under the project and auto-focuses!
            assert_eq!(app.state.selected_session_id, Some(meeting_id));
            assert_eq!(app.state.root_sessions_for_project(&ws).len(), 2);
            cx.notify();
        });
        vcx.refresh().unwrap();

        // Launch orchestrated swarm from New Agent Swarm mode.
        app.update(vcx, |app, cx| {
            app.open_new_orchestrator_in_project(ws.clone(), cx);
            assert!(app.state.launch_as_orchestrator);
            app.state.composer_insert("ship v2 release");
            app.submit_composer(cx);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::StartOrchestratedSwarm {
                    mission,
                    worker_agents,
                    ..
                } if mission == "ship v2 release" && worker_agents.len() >= 2
            )));
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn assistant_live_projects_and_one_for_all_controls_work_and_render(cx: &mut TestAppContext) {
        let ws = "/tmp/xqcode-assistant-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        // 1. Default One-for-All config is enabled; clicking Shepherd requests GetOrCreateAssistant.
        app.update(vcx, |app, cx| {
            assert!(app.state.one_for_all.enabled);
            assert!(app.state.assistant_session().is_none());
            app.open_assistant(cx);
        });
        vcx.refresh().unwrap();

        let reqs = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::GetOrCreateAssistant {
                workspace_path: Some(p),
                ..
            } if p == &ws
        )));

        // 2. Daemon returns Shepherd assistant session -> renders in pinned root slot, NOT under projects.
        let mut assistant = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Shepherd");
        assistant.role = SessionRole::Assistant;
        let assistant_id = assistant.id;

        let regular = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "Refactor auth");
        let regular_id = regular.id;

        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::SessionLoaded(assistant.clone()));
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::SessionCreated {
                    session: regular.clone(),
                }));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.selected_session_id, Some(assistant_id));
            assert_eq!(
                app.state.assistant_session().map(|s| s.id),
                Some(assistant_id)
            );
            let roots = app.state.root_sessions_for_project(&ws);
            assert_eq!(roots.len(), 1);
            assert_eq!(roots[0].id, regular_id);
        });

        // Calling open_assistant when Shepherd already exists selects it without spawning a second RPC.
        app.update(vcx, |app, cx| {
            app.select_session(regular_id, cx);
            let _ = app.bridge.take_recorded_requests();
            app.open_assistant(cx);
            assert_eq!(app.state.selected_session_id, Some(assistant_id));
            let after = app.bridge.take_recorded_requests();
            assert!(
                !after
                    .iter()
                    .any(|r| matches!(r, DaemonRequest::GetOrCreateAssistant { .. }))
            );
        });
        vcx.refresh().unwrap();

        // 3. Live ProjectsUpdated from external xqc-mcp merges cleanly into sidebar projects.
        let mcp_proj = xqcode_proto::ProjectRecord {
            path: "/tmp/mcp-created-app".into(),
            name: "mcp-created-app".into(),
            created_at: Utc::now(),
            updated_at: Utc::now(),
            goal: None,
            verification_status: xqcode_proto::VerificationStatus::Unverified,
            verification_checks: Vec::new(),
            last_verified_at: None,
        };
        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::ProjectsUpdated {
                    projects: vec![mcp_proj],
                }));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            assert!(
                app.state
                    .projects
                    .iter()
                    .any(|p| p.path == "/tmp/mcp-created-app" && p.name == "mcp-created-app")
            );
        });

        // Adding/removing project from desktop UI syncs AddProject/RemoveProject RPCs.
        app.update(vcx, |app, cx| {
            let _ = app.bridge.take_recorded_requests();
            app.select_project("/tmp/desktop-added".into(), cx);
            app.remove_project_from_sidebar("/tmp/desktop-added".into(), cx);
        });
        let proj_reqs = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(proj_reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::AddProject { path, .. } if path == "/tmp/desktop-added"
        )));
        assert!(proj_reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::RemoveProject { path } if path == "/tmp/desktop-added"
        )));

        // 4. Per-thread KnowledgeMode toggle (OneForAll <-> Own) sends SetSessionKnowledgeMode.
        app.update(vcx, |app, cx| {
            app.select_session(regular_id, cx);
            let _ = app.bridge.take_recorded_requests();
            app.toggle_session_knowledge_mode(regular_id, cx);
            assert_eq!(
                app.state.session_by_id(regular_id).unwrap().knowledge_mode,
                KnowledgeMode::Own
            );
        });
        vcx.refresh().unwrap();
        let km_reqs = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(km_reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::SetSessionKnowledgeMode {
                session_id,
                mode: KnowledgeMode::Own
            } if *session_id == regular_id
        )));

        // 5. Settings -> General renders One-for-All card, per-agent toggles, shared memories, and xqc-mcp copy.
        let mem_id = new_id();
        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::MemoriesLoaded(vec![
                    xqcode_proto::MemoryEntry {
                        id: mem_id,
                        key: "build-rule".into(),
                        content: "Always run cargo test --locked".into(),
                        tags: vec!["rust".into()],
                        workspace_path: Some(ws.clone()),
                        source_session_id: Some(assistant_id),
                        source_agent: Some(AgentKind::Agy),
                        created_at: Utc::now(),
                        updated_at: Utc::now(),
                    },
                ]));
            assert!(app.drain_bridge_notifications());
            app.open_settings(SettingsTab::General, cx);
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            let _ = app.bridge.take_recorded_requests();
            app.set_agent_knowledge_mode(AgentKind::Claude, KnowledgeMode::Own, cx);
            assert_eq!(
                app.state.one_for_all.mode_for_agent(AgentKind::Claude),
                KnowledgeMode::Own
            );
            assert_eq!(
                app.state.one_for_all.mode_for_agent(AgentKind::Codex),
                KnowledgeMode::OneForAll
            );

            app.toggle_one_for_all_mcp(cx);
            assert!(!app.state.one_for_all.share_mcp);
            app.toggle_one_for_all_skills(cx);
            assert!(!app.state.one_for_all.share_skills);
            app.toggle_one_for_all_memory(cx);
            assert!(!app.state.one_for_all.share_memory);

            app.toggle_one_for_all_master(cx);
            assert!(!app.state.one_for_all.enabled);
            assert_eq!(
                app.state.one_for_all.mode_for_agent(AgentKind::Codex),
                KnowledgeMode::Own
            );

            app.delete_shared_memory(mem_id, cx);
            assert!(app.state.shared_memories.is_empty());

            app.copy_mcp_config_snippet(cx);
        });
        vcx.refresh().unwrap();

        let ofa_reqs = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(ofa_reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::SetOneForAllConfig { config } if !config.enabled
        )));
        assert!(ofa_reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::DeleteMemory { id } if *id == mem_id
        )));
    }

    #[gpui::test]
    fn settings_models_tab_hiding_mru_and_grouping_toggle_render_cleanly(cx: &mut TestAppContext) {
        let (app, vcx) = cx.add_window_view(XqcodeApp::new_headless_test);

        // 1. Open Settings -> Models and render default state.
        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::Models, cx);
            assert_eq!(app.state.center_view, CenterView::Settings);
            assert_eq!(app.state.settings_tab, SettingsTab::Models);
            assert_eq!(app.state.model_prefs.group_by, ModelGroupBy::Provider);
        });
        vcx.refresh().unwrap();

        // 2. Hide a model in Settings -> Models, verify count updates, and toggle grouping.
        let total_models = app.read_with(vcx, |app, _| app.state.models.len());
        app.update(vcx, |app, cx| {
            app.toggle_model_hidden(AgentKind::Codex, "o3".to_string(), cx);
            assert!(app.state.is_model_hidden(AgentKind::Codex, "o3"));
            assert_eq!(app.state.visible_models().len(), total_models - 1);
            app.set_model_group_by(ModelGroupBy::None, cx);
            assert_eq!(app.state.model_prefs.group_by, ModelGroupBy::None);
        });
        vcx.refresh().unwrap();

        // 3. Return to NewAgent, select models to test MRU promotion on top, and open popover
        //    in both None (flat) and Provider grouped modes.
        app.update(vcx, |app, cx| {
            app.close_settings(cx);
            app.select_model(AgentKind::Codex, "gpt-6.3".to_string(), cx);
            app.select_model(AgentKind::Claude, "claude-opus-5-5".to_string(), cx);
            app.toggle_model_menu(cx);
            assert!(app.state.model_menu_open);
            let recent_ids: Vec<String> = app
                .state
                .recent_visible_models()
                .iter()
                .map(|m| WorkspaceState::model_key(m.provider, &m.id))
                .collect();
            assert_eq!(
                recent_ids,
                vec![
                    "claude:claude-opus-5-5".to_string(),
                    "codex:gpt-6.3".to_string()
                ]
            );
        });
        vcx.refresh().unwrap();

        // Toggle back to Provider grouping while popover is open.
        app.update(vcx, |app, cx| {
            app.set_model_group_by(ModelGroupBy::Provider, cx);
            assert_eq!(app.state.model_prefs.group_by, ModelGroupBy::Provider);
            assert!(app.state.model_menu_open);
        });
        vcx.refresh().unwrap();

        // 4. Hide all models to exercise the popover empty state, then restore all.
        let all_pairs: Vec<(AgentKind, String)> = app.read_with(vcx, |app, _| {
            app.state
                .visible_models()
                .into_iter()
                .map(|m| (m.provider, m.id.clone()))
                .collect()
        });
        app.update(vcx, |app, cx| {
            for (provider, id) in all_pairs {
                app.toggle_model_hidden(provider, id, cx);
            }
            assert!(app.state.visible_models().is_empty());
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.unhide_all_models(cx);
            assert_eq!(app.state.visible_models().len(), total_models);
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn split_panes_render_mixed_chat_terminal_and_new_agent_with_shortcuts_and_pty_resize(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-split-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat1 = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "Claude Chat");
        let chat2 = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Agy Chat");
        let term1 = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "zsh-left");
        let term2 = make_session(&ws, SessionMode::Terminal, AgentKind::Codex, "codex-tui");
        let chat1_id = chat1.id;
        let chat2_id = chat2.id;
        let term1_id = term1.id;
        let term2_id = term2.id;

        app.update(vcx, |app, cx| {
            app.state.daemon_connected = true;
            app.state.upsert_session(chat1.clone());
            app.state.upsert_session(chat2.clone());
            app.state.upsert_session(term1.clone());
            app.state.upsert_session(term2.clone());
            app.state.add_message(ChatMessage {
                id: Uuid::new_v4(),
                session_id: chat1_id,
                role: ChatRole::User,
                content: "Split panes test prompt".into(),
                tool_name: None,
                attachments: Vec::new(),
                metadata: None,
                created_at: Utc::now(),
            });
            app.state.add_message(ChatMessage {
                id: Uuid::new_v4(),
                session_id: chat1_id,
                role: ChatRole::Assistant,
                content: "Here is code:\n```rust\nfn split() {}\n```".into(),
                tool_name: None,
                attachments: Vec::new(),
                metadata: None,
                created_at: Utc::now(),
            });
            app.state.feed_terminal_bytes(
                term1_id,
                b"\x1b[32m~/xqc\x1b[0m $ cargo test\r\ntest result: ok.\r\n",
            );
            app.state
                .feed_terminal_bytes(term2_id, b"\x1b[36mcodex>\x1b[0m ready\r\n");

            // 1. Open Chat in pane 1, split horizontally with Terminal 1 -> mixed Chat | Terminal.
            app.select_session(chat1_id, cx);
            let p_left = app.state.focused_pane_id;
            let p_right = app.open_session_in_split(term1_id, SplitAxis::Horizontal, cx);
            assert_eq!(app.state.pane_count(), 2);
            assert_eq!(app.state.focused_pane_id, p_right);
            assert_eq!(app.state.selected_session_id, Some(term1_id));
            assert_eq!(app.state.pane_width_height_fraction(p_left), (0.5, 1.0));
            assert_eq!(app.state.pane_width_height_fraction(p_right), (0.5, 1.0));
        });
        vcx.refresh().unwrap();

        // 2. Split right pane vertically into 3 mixed panes: Chat left | Terminal top-right / New Agent bottom-right.
        let (p_left, p_top_right, p_bottom_right) = app.update(vcx, |app, cx| {
            let leaves = app.state.leaf_pane_ids();
            let p_left = leaves[0];
            let p_top_right = leaves[1];
            let p_bottom_right = app.split_focused_pane(SplitAxis::Vertical, None, cx);
            assert_eq!(app.state.pane_count(), 3);
            assert_eq!(app.state.pane_width_height_fraction(p_left), (0.5, 1.0));
            assert_eq!(
                app.state.pane_width_height_fraction(p_top_right),
                (0.5, 0.5)
            );
            assert_eq!(
                app.state.pane_width_height_fraction(p_bottom_right),
                (0.5, 0.5)
            );
            (p_left, p_top_right, p_bottom_right)
        });
        vcx.refresh().unwrap();

        // 3. Test keyboard shortcuts: cmd-] / cmd-[ cycle focus; cmd-shift-w closes focused pane.
        vcx.simulate_keystrokes("cmd-]");
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.focused_pane_id, p_left);
            assert_eq!(app.state.selected_session_id, Some(chat1_id));
        });

        vcx.simulate_keystrokes("cmd-[");
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.focused_pane_id, p_bottom_right);
            assert_eq!(app.state.selected_session_id, None);
            assert_eq!(app.state.center_view, CenterView::NewAgent);
        });

        vcx.simulate_keystrokes("cmd-shift-w");
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.pane_count(), 2);
            assert!(app.state.split_root.find_leaf(p_bottom_right).is_none());
            assert!(
                app.state
                    .split_root
                    .find_leaf(app.state.focused_pane_id)
                    .is_some()
            );
        });
        vcx.refresh().unwrap();

        // 4. Test cmd-d (split right) and cmd-shift-d (split down) + rendering 2 Terminals + 2 Chats simultaneously.
        vcx.simulate_keystrokes("cmd-d");
        app.update(vcx, |app, cx| {
            assert_eq!(app.state.pane_count(), 3);
            app.select_session(term2_id, cx);
        });
        vcx.refresh().unwrap();

        vcx.simulate_keystrokes("cmd-shift-d");
        app.update(vcx, |app, cx| {
            assert_eq!(app.state.pane_count(), 4);
            app.select_session(chat2_id, cx);
        });
        vcx.refresh().unwrap();

        // Both visible terminal panes received proportional PTY resize dimensions.
        app.read_with(vcx, |app, _| {
            let t1 = app.state.terminals.get(&term1_id).unwrap();
            let t2 = app.state.terminals.get(&term2_id).unwrap();
            assert!(t1.cols() >= 24 && t1.rows() >= 8);
            assert!(t2.cols() >= 24 && t2.rows() >= 8);
        });

        // 5. Killing a session shown in a split pane cleans up the split tree cleanly.
        app.update(vcx, |app, cx| {
            app.kill_session(term1_id, cx);
            assert_eq!(app.state.pane_count(), 3);
            assert!(app.state.split_root.find_leaf(p_top_right).is_none());
            assert!(
                app.state
                    .split_root
                    .find_leaf(app.state.focused_pane_id)
                    .is_some()
            );
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn settings_all_three_tabs_render_cleanly_and_preserve_split_tree(cx: &mut TestAppContext) {
        let ws = "/tmp/xqcode-settings-audit".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "Chat");
        let term = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "Shell");
        let chat_id = chat.id;
        let term_id = term.id;

        app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.state.upsert_session(term);
            app.select_session(chat_id, cx);
            app.open_session_in_split(term_id, SplitAxis::Horizontal, cx);
            assert_eq!(app.state.pane_count(), 2);

            // Populate >12 shared memories and multiple providers to exercise Settings -> General scroll & truncation.
            for i in 0..15 {
                app.state.shared_memories.push(xqcode_proto::MemoryEntry {
                    id: Uuid::new_v4(),
                    key: format!("memory-key-with-a-very-long-descriptive-name-{i}"),
                    content: format!("Long shared memory content entry number {i} across agents."),
                    tags: vec!["audit".into()],
                    workspace_path: Some(ws.clone()),
                    source_session_id: Some(chat_id),
                    source_agent: Some(AgentKind::Claude),
                    created_at: Utc::now(),
                    updated_at: Utc::now(),
                });
            }
            app.state.providers = vec![
                ProviderStatus {
                    agent: AgentKind::Claude,
                    binary_name: "claude".into(),
                    installed: true,
                    binary_path: Some(
                        "/Users/jason/.local/share/mise/installs/node/22/bin/claude".into(),
                    ),
                    version: Some("1.0.0".into()),
                    models: Vec::new(),
                },
                ProviderStatus {
                    agent: AgentKind::Codex,
                    binary_name: "codex".into(),
                    installed: false,
                    binary_path: None,
                    version: None,
                    models: Vec::new(),
                },
            ];

            app.open_settings(SettingsTab::General, cx);
            assert_eq!(app.state.center_view, CenterView::Settings);
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::Models, cx);
            app.toggle_model_hidden(AgentKind::Claude, "claude-opus-5-5".into(), cx);
            app.set_model_group_by(ModelGroupBy::None, cx);
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::Terminal, cx);
            app.adjust_font_size(8.0, cx); // Test large font preview overflow clamping
            app.set_cursor_style(CursorStyle::Underline, cx);
            app.toggle_bold_as_bright(cx);
            app.toggle_terminal_mouse_mode(cx);
            app.toggle_terminal_copy_on_select(cx);
        });
        vcx.refresh().unwrap();

        // Closing Settings returns to the exact intact 2-pane split layout!
        app.update(vcx, |app, cx| {
            app.close_settings(cx);
            assert_eq!(app.state.center_view, CenterView::Session);
            assert_eq!(app.state.pane_count(), 2);
            assert_eq!(app.state.selected_session_id, Some(term_id));
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn split_ratio_resize_and_equalize_shortcut_render_cleanly_for_mixed_chat_terminal(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-split-resize-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat = make_session(
            &ws,
            SessionMode::Gui,
            AgentKind::Claude,
            "Very Long Chat Session Title For Narrow Split Pane Truncation Check",
        );
        let term = make_session(
            &ws,
            SessionMode::Terminal,
            AgentKind::Shell,
            "Live Shell Terminal",
        );
        let chat_id = chat.id;
        let term_id = term.id;

        let (p_left, p_right, root_split_id) = app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.state.upsert_session(term);
            app.state.add_message(ChatMessage {
                id: Uuid::new_v4(),
                session_id: chat_id,
                role: ChatRole::Assistant,
                content: "Mixed Chat + Terminal split pane resize test.".into(),
                tool_name: None,
                attachments: Vec::new(),
                metadata: None,
                created_at: Utc::now(),
            });
            app.state.feed_terminal_bytes(
                term_id,
                b"\x1b[32m~/xqc\x1b[0m $ echo resized-split-ok\r\nresized-split-ok\r\n",
            );

            app.select_session(chat_id, cx);
            let p_left = app.state.focused_pane_id;
            let p_right = app.open_session_in_split(term_id, SplitAxis::Horizontal, cx);
            let root_split_id = app.state.split_node_ids()[0];
            (p_left, p_right, root_split_id)
        });
        vcx.refresh().unwrap();

        // Resize the split ratio to 0.30 (Chat narrow 30% | Terminal wide 70%) and verify terminal cols expand.
        let wide_cols = app.update(vcx, |app, cx| {
            let cols_before = app.state.terminals.get(&term_id).unwrap().cols();
            assert!(app.set_split_ratio(root_split_id, 0.30, cx));
            let (wl, hl) = app.state.pane_width_height_fraction(p_left);
            let (wr, hr) = app.state.pane_width_height_fraction(p_right);
            assert!((wl - 0.30).abs() < 1e-4 && (hl - 1.0).abs() < 1e-4);
            assert!((wr - 0.70).abs() < 1e-4 && (hr - 1.0).abs() < 1e-4);
            let cols_after = app.state.terminals.get(&term_id).unwrap().cols();
            assert!(
                cols_after > cols_before,
                "expected wider terminal pane to increase cols ({cols_before} -> {cols_after})"
            );
            cols_after
        });
        vcx.refresh().unwrap();

        // Add a vertical nested split (3 panes total) and adjust its ratio to 0.75 too.
        let (nested_split_id, p_bottom_right) = app.update(vcx, |app, cx| {
            let p_bottom_right = app.split_focused_pane(SplitAxis::Vertical, None, cx);
            let split_ids = app.state.split_node_ids();
            assert_eq!(split_ids.len(), 2);
            let nested_split_id = split_ids[1];
            assert!(app.set_split_ratio(nested_split_id, 0.75, cx));
            let (w_tr, h_tr) = app.state.pane_width_height_fraction(p_right);
            let (w_br, h_br) = app.state.pane_width_height_fraction(p_bottom_right);
            assert!((w_tr - 0.70).abs() < 1e-4 && (h_tr - 0.75).abs() < 1e-4);
            assert!((w_br - 0.70).abs() < 1e-4 && (h_br - 0.25).abs() < 1e-4);
            (nested_split_id, p_bottom_right)
        });
        vcx.refresh().unwrap();

        // Verify cmd-shift-= shortcut equalizes ALL split ratios back to 0.50!
        vcx.simulate_keystrokes("cmd-shift-=");
        app.read_with(vcx, |app, _| {
            let (wl, hl) = app.state.pane_width_height_fraction(p_left);
            let (w_tr, h_tr) = app.state.pane_width_height_fraction(p_right);
            let (w_br, h_br) = app.state.pane_width_height_fraction(p_bottom_right);
            assert!((wl - 0.5).abs() < 1e-4 && (hl - 1.0).abs() < 1e-4);
            assert!((w_tr - 0.5).abs() < 1e-4 && (h_tr - 0.5).abs() < 1e-4);
            assert!((w_br - 0.5).abs() < 1e-4 && (h_br - 0.5).abs() < 1e-4);
            let eq_cols = app.state.terminals.get(&term_id).unwrap().cols();
            assert!(
                eq_cols < wide_cols,
                "expected equalized 50% terminal cols ({eq_cols}) < 70% wide cols ({wide_cols})"
            );
        });
        vcx.refresh().unwrap();

        // Verify Command Palette "equalize_splits" also works after non-50/50 resize.
        app.update(vcx, |app, cx| {
            assert!(app.set_split_ratio(nested_split_id, 0.20, cx));
            assert!((app.state.pane_width_height_fraction(p_right).1 - 0.20).abs() < 1e-4);
            app.execute_command_id("equalize_splits", cx);
            assert!((app.state.pane_width_height_fraction(p_right).1 - 0.50).abs() < 1e-4);
        });
        vcx.refresh().unwrap();

        // Verify canvas measured pane_split_bounds, live mouse drag updates ratio + clamps [0.15, 0.85],
        // mouse up finishes drag & resizes visible terminal PTYs, and double-click resets ratio to 0.50.
        app.update(vcx, |app, cx| {
            let bounds = app
                .pane_split_bounds
                .borrow()
                .get(&root_split_id)
                .copied()
                .expect("canvas paint callback must record split container bounds");
            let origin_x: f32 = bounds.origin.x.into();
            let width: f32 = bounds.size.width.into();
            assert!(
                width > 100.0,
                "expected measured split width > 100px, got {width}"
            );

            let down = MouseDownEvent {
                button: MouseButton::Left,
                position: gpui::point(px(origin_x + width * 0.5), bounds.origin.y),
                modifiers: gpui::Modifiers::default(),
                click_count: 1,
                first_mouse: false,
            };
            app.on_split_divider_mouse_down(root_split_id, SplitAxis::Horizontal, &down, cx);
            assert!(app.resizing_split.is_some());

            // Drag to 25% of container width.
            let drag_25 = MouseMoveEvent {
                position: gpui::point(px(origin_x + width * 0.25), bounds.origin.y),
                pressed_button: Some(MouseButton::Left),
                modifiers: gpui::Modifiers::default(),
            };
            app.on_workspace_mouse_move(&drag_25, cx);
            assert!((app.state.pane_width_height_fraction(p_left).0 - 0.25).abs() < 1e-3);

            // Drag past left edge -> clamps to MIN_SPLIT_RATIO (0.15).
            let drag_min = MouseMoveEvent {
                position: gpui::point(px(origin_x - 40.0), bounds.origin.y),
                pressed_button: Some(MouseButton::Left),
                modifiers: gpui::Modifiers::default(),
            };
            app.on_workspace_mouse_move(&drag_min, cx);
            assert!(
                (app.state.pane_width_height_fraction(p_left).0 - MIN_SPLIT_RATIO).abs() < 1e-4
            );

            // Drag back to 35% and release -> clears drag state and resizes visible terminals.
            let drag_35 = MouseMoveEvent {
                position: gpui::point(px(origin_x + width * 0.35), bounds.origin.y),
                pressed_button: Some(MouseButton::Left),
                modifiers: gpui::Modifiers::default(),
            };
            app.on_workspace_mouse_move(&drag_35, cx);
            let up = MouseUpEvent {
                button: MouseButton::Left,
                position: drag_35.position,
                modifiers: gpui::Modifiers::default(),
                click_count: 1,
            };
            app.on_workspace_mouse_up(&up, cx);
            assert!(app.resizing_split.is_none());
            assert!((app.state.pane_width_height_fraction(p_left).0 - 0.35).abs() < 1e-3);

            // Double-click on divider immediately resets that split's ratio to 0.50!
            let dbl = MouseDownEvent {
                button: MouseButton::Left,
                position: drag_35.position,
                modifiers: gpui::Modifiers::default(),
                click_count: 2,
                first_mouse: false,
            };
            app.on_split_divider_mouse_down(root_split_id, SplitAxis::Horizontal, &dbl, cx);
            assert!(app.resizing_split.is_none());
            assert!((app.state.pane_width_height_fraction(p_left).0 - 0.50).abs() < 1e-4);
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn party_mode_toggle_syncs_daemon_and_renders_pill_shimmer_badge_and_placeholder(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-party-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "Brainstorm");
        let other = make_session(&ws, SessionMode::Gui, AgentKind::Codex, "Other thread");
        let chat_id = chat.id;
        let other_id = other.id;

        app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.state.upsert_session(other);
            app.select_session(chat_id, cx);
            let _ = app.bridge.take_recorded_requests();
            assert!(!app.state.party_mode_active());
            assert_eq!(app.tla_state_snapshot()["party_mode_active"], false);

            // Header pill / context menu action: optimistic local toggle + daemon sync.
            app.toggle_session_party_mode(chat_id, cx);
            assert!(app.state.session_by_id(chat_id).unwrap().party_mode);
            assert!(app.state.party_mode_active());
            assert_eq!(app.tla_state_snapshot()["party_mode_active"], true);
            // Composer is empty, so the party placeholder + shimmer + sidebar badge render.
            assert!(app.state.composer_text.is_empty());
            app.anim_frame = 5;
        });
        vcx.refresh().unwrap();

        let reqs = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(reqs.iter().any(|r| matches!(
            r,
            DaemonRequest::SetSessionPartyMode { session_id, enabled: true } if *session_id == chat_id
        )));

        // Advance the shimmer animation and open the sidebar right-click menu (Disable Party Mode).
        app.update(vcx, |app, cx| {
            app.anim_frame = 6;
            app.state
                .open_context_menu(40.0, 120.0, ContextMenuTarget::Thread(chat_id));
            cx.notify();
        });
        vcx.refresh().unwrap();

        // Daemon confirmation for a different thread flows through SessionUpdated.
        app.update(vcx, |app, cx| {
            let mut confirmed = app.state.session_by_id(other_id).unwrap().clone();
            confirmed.party_mode = true;
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::SessionUpdated {
                    session: confirmed,
                }));
            assert!(app.drain_bridge_notifications());
            assert!(app.state.session_by_id(other_id).unwrap().party_mode);
            cx.notify();
        });
        vcx.refresh().unwrap();

        // TLA+ driver toggles the selected thread back off.
        app.update(vcx, |app, cx| {
            app.state.close_popovers();
            let _ = app.bridge.take_recorded_requests();
            assert!(!app.apply_tla_driver_command("toggle_party_mode", cx));
            assert!(!app.state.session_by_id(chat_id).unwrap().party_mode);
            assert_eq!(app.tla_state_snapshot()["party_mode_active"], false);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::SetSessionPartyMode { session_id, enabled: false } if *session_id == chat_id
            )));
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn settings_remote_tab_renders_qr_matrix_fleet_and_revokes_paired_devices(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-remote-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        // 1. TLA driver opens Settings -> Remote & Pairing, which refreshes remotes + devices.
        app.update(vcx, |app, cx| {
            let _ = app.bridge.take_recorded_requests();
            assert!(!app.apply_tla_driver_command("open_settings remote", cx));
            assert_eq!(app.state.center_view, CenterView::Settings);
            assert_eq!(app.state.settings_tab, SettingsTab::Remote);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(r, DaemonRequest::ListRemotes)));
            assert!(
                reqs.iter()
                    .any(|r| matches!(r, DaemonRequest::ListPairedDevices))
            );
            assert_eq!(app.tla_state_snapshot()["pairing_qr_rendered"], false);
        });
        vcx.refresh().unwrap();

        // 2. Generate pairing QR -> CreatePairingTicket; daemon replies with a real 21x21 matrix.
        let n = 21usize;
        let matrix: Vec<Vec<bool>> = (0..n)
            .map(|y| {
                (0..n)
                    .map(|x| (x * 7 + y * 3) % 5 < 2 || (x < 7 && y < 7))
                    .collect()
            })
            .collect();
        let now = Utc::now();
        let ticket = xqcode_proto::PairingTicket {
            ticket_id: new_id(),
            token: "tok_abc".into(),
            pairing_uri: "xqcode://pair?host=studio&token=tok_abc".into(),
            host_name: "studio".into(),
            endpoint: "http://100.64.0.2:7500".into(),
            expires_at: now + chrono::Duration::seconds(300),
            single_use: true,
            qr_ascii: String::new(),
            qr_matrix: matrix.clone(),
        };
        let phone = new_id();
        let tablet = new_id();
        let device = |id, name: &str, platform: &str| xqcode_proto::PairedDevice {
            device_id: id,
            device_name: name.into(),
            platform: platform.into(),
            paired_at: now,
            last_seen_at: now,
            revoked: false,
        };
        app.update(vcx, |app, cx| {
            assert!(!app.apply_tla_driver_command("generate_pairing_qr", cx));
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::CreatePairingTicket {
                    ttl_secs: Some(300),
                    ..
                }
            )));

            app.bridge
                .push_local_notification(BridgeNotification::PairingTicketCreated(ticket.clone()));
            app.bridge
                .push_local_notification(BridgeNotification::RemotesLoaded(vec![
                    xqcode_proto::RemoteHostConfig {
                        name: "studio-mini".into(),
                        transport: xqcode_proto::RemoteTransport::Tailscale,
                        target: "studio-mini.tail1234.ts.net".into(),
                        online: true,
                    },
                    xqcode_proto::RemoteHostConfig {
                        name: "build-box".into(),
                        transport: xqcode_proto::RemoteTransport::Ssh,
                        target: "jason@build-box".into(),
                        online: false,
                    },
                ]));
            app.bridge
                .push_local_notification(BridgeNotification::Event(
                    DaemonEvent::PairedDevicesUpdated {
                        devices: vec![
                            device(phone, "iPhone 16 Pro", "ios"),
                            device(tablet, "Pixel Tablet", "android"),
                        ],
                    },
                ));
            assert!(app.drain_bridge_notifications());
            assert_eq!(app.state.pairing_ticket.as_ref().unwrap().qr_matrix, matrix);
            assert_eq!(app.state.remotes.len(), 2);
            let snap = app.tla_state_snapshot();
            assert_eq!(snap["pairing_qr_rendered"], true);
            assert_eq!(snap["paired_devices_count"], 2);
            cx.notify();
        });
        vcx.refresh().unwrap();

        // 3. Copy Pairing URI writes the exact URI to the clipboard.
        app.update(vcx, |app, cx| {
            app.copy_pairing_uri(cx);
            let copied = cx.read_from_clipboard().and_then(|c| c.text());
            assert_eq!(
                copied.as_deref(),
                Some("xqcode://pair?host=studio&token=tok_abc")
            );
        });

        // 4. 1-click Revoke marks the device revoked, sends RevokePairedDevice, and re-renders.
        app.update(vcx, |app, cx| {
            let _ = app.bridge.take_recorded_requests();
            app.revoke_paired_device(phone, cx);
            assert!(
                app.state
                    .paired_devices
                    .iter()
                    .find(|d| d.device_id == phone)
                    .unwrap()
                    .revoked
            );
            assert_eq!(app.state.active_paired_device_count(), 1);
            assert_eq!(app.tla_state_snapshot()["paired_devices_count"], 1);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::RevokePairedDevice { device_id } if *device_id == phone
            )));
            // Revoking an unknown/already-gone device is a no-op without an RPC.
            app.revoke_paired_device(new_id(), cx);
            assert!(app.bridge.take_recorded_requests().is_empty());
        });
        vcx.refresh().unwrap();

        // 5. QR is only reported as rendered while the Remote tab is visible.
        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::General, cx);
            assert_eq!(app.tla_state_snapshot()["pairing_qr_rendered"], false);
            app.close_settings(cx);
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn voice_push_to_talk_shortcut_rec_pill_and_transcript_populate_composer(
        cx: &mut TestAppContext,
    ) {
        let ws = "/tmp/xqcode-voice-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "Voice chat");
        let background = make_session(&ws, SessionMode::Gui, AgentKind::Codex, "Background");
        let chat_id = chat.id;
        let background_id = background.id;
        app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.state.upsert_session(background);
            app.select_session(chat_id, cx);
            let _ = app.bridge.take_recorded_requests();
        });
        vcx.refresh().unwrap();

        // 1. cmd-shift-v starts capture -> StartVoiceCapture + pulsing REC pill.
        vcx.simulate_keystrokes("cmd-shift-v");
        app.update(vcx, |app, cx| {
            assert!(app.state.voice_status.recording);
            let reqs = app.bridge.take_recorded_requests();
            assert!(
                reqs.iter()
                    .any(|r| matches!(r, DaemonRequest::StartVoiceCapture))
            );
            app.bridge
                .push_local_notification(BridgeNotification::Event(
                    DaemonEvent::VoiceCaptureStateChanged {
                        status: xqcode_proto::VoiceCaptureStatus {
                            recording: true,
                            backend: "sox/rec".into(),
                            stt_provider: "whisper-cli".into(),
                            stt_available: true,
                            duration_ms: 900,
                        },
                    },
                ));
            assert!(app.drain_bridge_notifications());
            assert_eq!(app.state.voice_status.duration_ms, 900);
            app.anim_frame = 3;
            cx.notify();
        });
        vcx.refresh().unwrap();

        // 2. cmd-shift-v again stops capture targeting the focused GUI thread.
        app.update(vcx, |app, _| app.state.composer_insert("Please"));
        vcx.simulate_keystrokes("cmd-shift-v");
        app.update(vcx, |app, cx| {
            assert!(!app.state.voice_status.recording);
            let reqs = app.bridge.take_recorded_requests();
            assert!(reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::StopVoiceCapture { session_id: Some(s), auto_send: false } if *s == chat_id
            )));

            // 3. Transcript lands in the composer (deduplicated if delivered twice).
            for _ in 0..2 {
                app.bridge.push_local_notification(BridgeNotification::Event(
                    DaemonEvent::VoiceTranscriptReady {
                        raw_transcript: "refactor the auth module".into(),
                        normalized_prompt: "refactor the auth module".into(),
                        session_id: Some(chat_id),
                    },
                ));
            }
            assert!(app.drain_bridge_notifications());
            assert_eq!(app.state.composer_text, "Please refactor the auth module");
            assert_eq!(app.state.composer_cursor, app.state.composer_text.len());

            // 4. Transcript targeting a background thread goes into that thread's draft.
            app.bridge.push_local_notification(BridgeNotification::Event(
                DaemonEvent::VoiceTranscriptReady {
                    raw_transcript: "ship it".into(),
                    normalized_prompt: "Ship it.".into(),
                    session_id: Some(background_id),
                },
            ));
            assert!(app.drain_bridge_notifications());
            assert_eq!(
                app.state.composer_drafts.get(&background_id).map(String::as_str),
                Some("Ship it.")
            );
            assert_eq!(app.state.composer_text, "Please refactor the auth module");
            cx.notify();
        });
        vcx.refresh().unwrap();

        // 5. Recorder / STT unavailable -> helpful banner and recording reset.
        app.update(vcx, |app, cx| {
            app.toggle_voice_capture(cx);
            assert!(app.state.voice_status.recording);
            app.bridge
                .push_local_notification(BridgeNotification::VoiceCaptureFailed(
                    "sox/rec recorder not found".into(),
                ));
            assert!(app.drain_bridge_notifications());
            assert!(!app.state.voice_status.recording);
            let banner = app.state.status_banner.clone().unwrap_or_default();
            assert!(
                banner.contains("Voice capture unavailable"),
                "banner: {banner}"
            );
            assert!(banner.contains("sox"));
            cx.notify();
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn settings_usage_tab_renders_and_updates_provider_usage_floors(cx: &mut TestAppContext) {
        let ws = "/tmp/xqcode-usage-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        app.update(vcx, |app, cx| {
            app.open_settings(SettingsTab::Usage, cx);
            assert_eq!(app.state.center_view, CenterView::Settings);
            assert_eq!(app.state.settings_tab, SettingsTab::Usage);
            assert!(app.state.usage_refreshing);

            // Simulate live telemetry returning Antigravity 5h at 45.2% with 50% floor breached.
            let mut cfg = xqcode_proto::ProviderUsageLimitsConfig::default();
            cfg.providers.insert(
                AgentKind::Agy,
                xqcode_proto::ProviderUsageLimit {
                    enabled: true,
                    min_remaining_5h_pct: Some(50),
                    min_remaining_weekly_pct: Some(25),
                },
            );
            let snap = xqcode_proto::ProviderUsageSnapshot {
                agent: AgentKind::Agy,
                windows: vec![xqcode_proto::ProviderUsageWindow {
                    id: "gemini-5h".into(),
                    group: "Gemini Models".into(),
                    window: "5h".into(),
                    remaining_pct: 45.2,
                    reset_at: Some(Utc::now() + chrono::Duration::hours(2)),
                }],
                source: "agy usage --json".into(),
                checked_at: Utc::now(),
                blocked_reason: Some(
                    "Antigravity 5h quota remaining (45.2%) is below configured floor (50%)".into(),
                ),
            };
            app.bridge
                .push_local_notification(BridgeNotification::Event(
                    DaemonEvent::UsageLimitsUpdated {
                        config: cfg,
                        snapshots: vec![snap],
                    },
                ));
            assert!(app.drain_bridge_notifications());
            assert!(!app.state.usage_refreshing);
            assert_eq!(
                app.state
                    .usage_limits
                    .limit_for(AgentKind::Agy)
                    .min_remaining_5h_pct,
                Some(50)
            );
            assert!(
                app.state
                    .usage_snapshot_for(AgentKind::Agy)
                    .and_then(|s| s.blocked_reason.as_ref())
                    .is_some()
            );

            // Lower floor to 25% and toggle Claude guard on -> sends SetUsageLimits RPCs.
            app.set_provider_usage_5h_floor(AgentKind::Agy, Some(25), cx);
            app.toggle_provider_usage_limit(AgentKind::Claude, cx);
            assert_eq!(
                app.state
                    .usage_limits
                    .limit_for(AgentKind::Agy)
                    .min_remaining_5h_pct,
                Some(25)
            );
            assert!(app.state.usage_limits.limit_for(AgentKind::Claude).enabled);
            assert_eq!(
                app.state
                    .usage_limits
                    .limit_for(AgentKind::Claude)
                    .min_remaining_5h_pct,
                Some(50)
            );
            let sent = app.bridge.take_recorded_requests();
            assert!(sent.iter().any(|r| matches!(
                r,
                DaemonRequest::CheckProviderUsage {
                    agent: None,
                    refresh: true
                }
            )));
            assert!(
                sent.iter()
                    .any(|r| matches!(r, DaemonRequest::SetUsageLimits { .. }))
            );
            cx.notify();
        });
        vcx.refresh().unwrap();
    }

    #[gpui::test]
    fn renders_rich_markdown_in_chat_mode_and_streaming_reply(cx: &mut TestAppContext) {
        let (app, vcx) = cx.add_window_view(XqcodeApp::new_headless_test);
        let ws = app.read_with(vcx, |app, _| app.state.workspace_path.clone());
        let gui_sess = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Markdown chat");
        let gui_id = gui_sess.id;

        let rich_markdown = "\
# Release Summary

Here is **bold**, *italic*, ***both***, ~~deprecated~~, `inline_code()`, and a [clickable link](https://example.com/docs).

## Checklist
- [x] Parsed headings, lists, and blockquotes
- [ ] Verify streaming reply
  - Nested bullet with `snake_case_id`

1. First ordered step
2. Second ordered step

> Blockquote with **emphasis** and https://example.com

| File | Status | Alignment |
| :--- | :---: | ---: |
| `markdown.rs` | Ready | 100% |

---

```diff
@@ -1,2 +1,2 @@
-raw prose
+rendered markdown
```";

        let streaming_partial = "## Live Stream\n\n- Streaming **bold** and `code` with an unclosed fence:\n```rust\nlet x = 42;";

        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::ConnectionChanged(true));
            app.bridge
                .push_local_notification(BridgeNotification::SessionsLoaded(vec![
                    gui_sess.clone(),
                ]));
            app.bridge
                .push_local_notification(BridgeNotification::MessagesLoaded {
                    session_id: gui_id,
                    messages: vec![
                        ChatMessage {
                            id: new_id(),
                            session_id: gui_id,
                            role: ChatRole::User,
                            content: "Show markdown summary".to_string(),
                            tool_name: None,
                            attachments: Vec::new(),
                            metadata: None,
                            created_at: Utc::now(),
                        },
                        ChatMessage {
                            id: new_id(),
                            session_id: gui_id,
                            role: ChatRole::Assistant,
                            content: rich_markdown.to_string(),
                            tool_name: None,
                            attachments: Vec::new(),
                            metadata: None,
                            created_at: Utc::now(),
                        },
                    ],
                });
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::MessageDelta {
                    session_id: gui_id,
                    role: ChatRole::Assistant,
                    delta: streaming_partial.to_string(),
                }));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            let msgs = app.state.messages.get(&gui_id).expect("messages loaded");
            assert_eq!(msgs.len(), 2);
            let blocks = crate::markdown::parse_markdown(&msgs[1].content);
            assert!(blocks.iter().any(|b| matches!(b, crate::markdown::MarkdownBlock::Heading { level: 1, .. })));
            assert!(blocks.iter().any(|b| matches!(b, crate::markdown::MarkdownBlock::Table { .. })));
            assert!(blocks.iter().any(|b| matches!(b, crate::markdown::MarkdownBlock::BlockQuote(_))));
            assert!(blocks.iter().any(|b| matches!(b, crate::markdown::MarkdownBlock::CodeBlock { lang, .. } if lang == "diff")));
        });
    }

    #[gpui::test]
    fn composer_cjk_ime_wrapping_selection_undo_and_user_markdown_work(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;

        let ws = "/tmp/xqcode-cjk-ime-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });

        let chat = make_session(&ws, SessionMode::Gui, AgentKind::Claude, "CJK Chat");
        let chat_id = chat.id;
        app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.select_session(chat_id, cx);
            app.state.messages.insert(
                chat_id,
                vec![
                    ChatMessage {
                        id: new_id(),
                        session_id: chat_id,
                        role: ChatRole::User,
                        content: "請幫我修 **C++ / Rust** 的 `composer_input` 問題\n\n```rust\nfn main() {}\n```".into(),
                        tool_name: None,
                        attachments: Vec::new(),
                        metadata: None,
                        created_at: Utc::now(),
                    },
                    ChatMessage {
                        id: new_id(),
                        session_id: chat_id,
                        role: ChatRole::Assistant,
                        content: "## 修復摘要\n\n- 支援 **中文 / 日本語 / 한국어** 輸入法\n- 支援滑鼠與鍵盤選取文字\n\n| 項目 | 狀態 |\n| --- | --- |\n| CJK IME | OK |".into(),
                        tool_name: None,
                        attachments: Vec::new(),
                        metadata: None,
                        created_at: Utc::now(),
                    },
                ],
            );
            cx.notify();
        });
        vcx.refresh().unwrap();

        // 1. CJK IME preedit -> update -> commit through EntityInputHandler.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                assert!(app.accepts_text_input(window, cx));

                app.replace_and_mark_text_in_range(None, "nihao", Some(0..5), window, cx);
                assert_eq!(app.state.composer_text, "nihao");
                assert_eq!(app.marked_text_range(window, cx), Some(0..5));
                let el_bounds = app.composer_layout.borrow().bounds;
                let bounds = app.bounds_for_range(0..5, el_bounds, window, cx);
                assert!(bounds.is_some());
                assert!(f32::from(bounds.unwrap().size.height) > 0.0);

                // Update composition to CJK characters "你好" (6 UTF-8 bytes, 2 UTF-16 units)
                app.replace_and_mark_text_in_range(None, "你好", Some(2..2), window, cx);
                assert_eq!(app.state.composer_text, "你好");
                assert_eq!(app.marked_text_range(window, cx), Some(0..2));

                // Commit final CJK + emoji + Latin text
                app.replace_text_in_range(None, "你好世界🚀hello", window, cx);
                assert_eq!(app.state.composer_text, "你好世界🚀hello");
                assert_eq!(app.marked_text_range(window, cx), None);

                // UTF-16 length: 4 CJK (4) + 🚀 (2) + "hello" (5) = 11
                assert_eq!(app.text_length_utf16(window, cx), Some(11));
                let mut adj = None;
                assert_eq!(
                    app.text_for_range(0..6, &mut adj, window, cx).as_deref(),
                    Some("你好世界🚀")
                );
                assert_eq!(adj, Some(0..6));

                // Select only "世界🚀" (UTF-16 range 2..6), cut, undo, redo
                app.set_selected_text_range(2..6, window, cx);
                assert_eq!(app.state.composer_selected_text(), "世界🚀");
                let cut = app.state.composer_cut_selected();
                assert_eq!(cut.as_deref(), Some("世界🚀"));
                assert_eq!(app.state.composer_text, "你好hello");

                assert!(app.state.composer_undo());
                assert_eq!(app.state.composer_text, "你好世界🚀hello");
                assert!(app.state.composer_redo());
                assert_eq!(app.state.composer_text, "你好hello");
                cx.notify();
            });
        });
        vcx.refresh().unwrap();

        // 2. Cursor is right after "你好" (before "hello"): Cmd+Right -> end, then
        //    Shift+Left x5 selects ONLY "hello", Cmd+C copies ONLY selection, Backspace deletes it.
        vcx.simulate_keystrokes("cmd-right shift-left shift-left shift-left shift-left shift-left");
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.composer_selected_text(), "hello");
        });
        vcx.simulate_keystrokes("cmd-c");
        app.read_with(vcx, |_, cx| {
            assert_eq!(
                cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                Some("hello")
            );
        });
        vcx.simulate_keystrokes("backspace");
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.composer_text, "你好");
        });

        // 3. Long unbroken sentence + CJK paragraph wraps cleanly inside bounded viewport <= 160px.
        let long_cjk_and_url = format!(
            "{}\n{}",
            "這是一個非常非常長的中文句子用來測試當輸入非常長的時候排版完全不會爆掉而且可以自動換行並且捲動"
                .repeat(12),
            "https://example.com/".to_string() + &"a".repeat(260)
        );
        app.update(vcx, |app, cx| {
            app.state.composer_clear();
            app.state.composer_insert(&long_cjk_and_url);
            app.state.composer_select_all();
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            let layout = app.composer_layout.borrow();
            assert!(
                f32::from(layout.bounds.size.width) > 0.0
                    && f32::from(layout.bounds.size.width) <= 760.0,
                "composer width must stay bounded, got {:?}",
                layout.bounds.size.width
            );
            assert!(
                f32::from(layout.bounds.size.height)
                    <= crate::composer_input::COMPOSER_MAX_HEIGHT + 1.0,
                "composer height must clamp to max height, got {:?}",
                layout.bounds.size.height
            );
            assert!(
                layout.content_height > crate::composer_input::COMPOSER_MAX_HEIGHT,
                "long text should wrap onto multiple lines exceeding viewport height, got {}",
                layout.content_height
            );
            let rects = layout.selection_rects(app.state.composer_selection.clone());
            assert!(
                rects.len() >= 4,
                "wrapped select-all should produce multi-row selection rects, got {}",
                rects.len()
            );
        });

        // 4. Inline thread rename also accepts CJK via EntityInputHandler.
        vcx.update(|window, cx| {
            app.update(cx, |app, cx| {
                app.start_rename_session(chat_id, cx);
                app.state.rename_draft.clear();
                app.replace_and_mark_text_in_range(None, "測試", Some(2..2), window, cx);
                app.replace_text_in_range(None, "中文標題", window, cx);
                assert_eq!(app.state.rename_draft, "中文標題");
                app.cancel_rename_session(cx);
            });
        });

        // 5. Chat composer caret blinks cleanly on a 530ms cycle and stays solid right after activity.
        app.update(vcx, |app, cx| {
            app.touch_composer_caret();
            assert!(
                app.composer_caret_visible(),
                "caret must be visible right after typing"
            );
            app.composer_last_activity = Instant::now() - Duration::from_millis(600);
            assert!(
                !app.composer_caret_visible(),
                "caret must blink off after 530ms"
            );
            app.composer_last_activity = Instant::now() - Duration::from_millis(1100);
            assert!(
                app.composer_caret_visible(),
                "caret must blink back on after 1060ms"
            );

            // 6. Right-clicking chat composer opens Composer context menu; Copy/Clear/Paste work.
            app.state.composer_clear();
            app.state.composer_insert("hello right click");
            app.state
                .open_context_menu(200.0, 500.0, ContextMenuTarget::Composer);
            assert!(matches!(
                app.state.context_menu.as_ref().map(|m| &m.target),
                Some(ContextMenuTarget::Composer)
            ));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.composer_action_copy(cx);
            assert_eq!(
                cx.read_from_clipboard().and_then(|c| c.text()).as_deref(),
                Some("hello right click")
            );
            app.composer_action_clear(cx);
            assert!(app.state.composer_text.is_empty());
            app.composer_action_paste(cx);
            assert_eq!(app.state.composer_text, "hello right click");

            // 7. Chat message right-click menu & long conversation renders scrollbar cleanly.
            let msgs = app.state.messages.entry(chat_id).or_default();
            for i in 0..24 {
                msgs.push(ChatMessage {
                    id: new_id(),
                    session_id: chat_id,
                    role: ChatRole::Assistant,
                    content: format!("### Message #{i}\n\nParagraph content to verify chat scrollbar renders and scrolls smoothly."),
                    tool_name: None,
                    attachments: Vec::new(),
                    metadata: None,
                    created_at: Utc::now(),
                });
            }
            app.state.open_context_menu(
                300.0,
                300.0,
                ContextMenuTarget::ChatMessage("copied msg".into()),
            );
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, _cx| {
            let pid = app.state.focused_pane_id;
            let handle = app.chat_scroll_for_pane(pid);
            assert!(
                f32::from(handle.max_offset().y) > 1.0,
                "long chat history must have scrollable overflow"
            );
            let b = handle.bounds();
            app.scroll_chat_pane_to_mouse_y(pid, f32::from(b.origin.y + b.size.height));
            assert!(
                f32::from(handle.offset().y) < 0.0,
                "dragging chat scrollbar must scroll chat feed"
            );
        });
    }

    #[gpui::test]
    fn gpui_multi_select_threads_projects_and_disabled_model_policy_sync(cx: &mut TestAppContext) {
        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                "/tmp/proj-1".into(),
                false,
                window,
                cx,
            );
            app.state.daemon_connected = true;
            app.state.projects = vec![
                crate::state::ProjectEntry::from_path("/tmp/proj-1"),
                crate::state::ProjectEntry::from_path("/tmp/proj-2"),
                crate::state::ProjectEntry::from_path("/tmp/proj-3"),
            ];
            let s1 = make_session("/tmp/proj-1", SessionMode::Gui, AgentKind::Agy, "Worker 1");
            let s2 = make_session(
                "/tmp/proj-1",
                SessionMode::Gui,
                AgentKind::Claude,
                "Worker 2",
            );
            let s3 = make_session(
                "/tmp/proj-1",
                SessionMode::Gui,
                AgentKind::Codex,
                "Worker 3",
            );
            app.state
                .apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![s1, s2, s3]));
            app.state
                .apply_bridge_notification(BridgeNotification::ProvidersLoaded(vec![
                    xqcode_proto::ProviderStatus {
                        agent: AgentKind::Agy,
                        binary_name: "agy".into(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/agy".into()),
                        version: Some("1.0".into()),
                        models: Vec::new(),
                    },
                    xqcode_proto::ProviderStatus {
                        agent: AgentKind::Claude,
                        binary_name: "claude".into(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/claude".into()),
                        version: Some("1.0".into()),
                        models: Vec::new(),
                    },
                ]));
            app
        });

        let (id1, id2, id3) = app.read_with(vcx, |app, _| {
            (
                app.state.sessions[0].id,
                app.state.sessions[1].id,
                app.state.sessions[2].id,
            )
        });

        // 1) Multi-select threads via Cmd-click + Shift-click, render batch bar + MultiThreads menu,
        //    group them, open in split view, batch toggle party mode, and batch remove!
        app.update(vcx, |app, cx| {
            let cmd = gpui::Modifiers {
                platform: true,
                ..Default::default()
            };
            let shift = gpui::Modifiers {
                shift: true,
                ..Default::default()
            };
            app.handle_sidebar_thread_click(id1, cmd, cx);
            app.handle_sidebar_thread_click(id3, shift, cx);
            assert_eq!(app.state.multi_selected_sessions.len(), 3);
            app.state.open_context_menu(
                100.0,
                200.0,
                ContextMenuTarget::MultiThreads(app.state.multi_selected_sessions_ordered()),
            );
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.group_selected_sessions(cx);
            assert_eq!(app.state.thread_groups.len(), 1);
            assert!(app.state.multi_selected_sessions.is_empty());
            let gid = app.state.thread_groups[0].id.clone();
            app.state
                .open_context_menu(100.0, 200.0, ContextMenuTarget::ThreadGroup(gid));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.open_sessions_in_split_group(vec![id1, id2], cx);
            assert_eq!(app.state.pane_count(), 2);
            app.set_sessions_party_mode_batch(vec![id1, id2], true, cx);
            assert!(app.state.session_by_id(id1).unwrap().party_mode);
            assert!(app.state.session_by_id(id2).unwrap().party_mode);
            app.remove_sessions_batch(vec![id1, id2], cx);
            assert!(app.state.session_by_id(id1).is_none());
            assert!(app.state.session_by_id(id2).is_none());
            assert!(app.state.session_by_id(id3).is_some());
        });
        vcx.refresh().unwrap();

        // 2) Multi-select projects via Cmd-click + Shift-click, render batch bar + MultiProjects menu,
        //    group into ProjectGroup, collapse batch, and batch remove!
        app.update(vcx, |app, cx| {
            let cmd = gpui::Modifiers {
                platform: true,
                ..Default::default()
            };
            let shift = gpui::Modifiers {
                shift: true,
                ..Default::default()
            };
            app.handle_sidebar_project_click("/tmp/proj-1".into(), cmd, cx);
            app.handle_sidebar_project_click("/tmp/proj-2".into(), shift, cx);
            assert_eq!(app.state.multi_selected_projects.len(), 2);
            app.state.open_context_menu(
                100.0,
                260.0,
                ContextMenuTarget::MultiProjects(app.state.multi_selected_projects_ordered()),
            );
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.group_selected_projects(cx);
            assert_eq!(app.state.project_groups.len(), 1);
            assert!(app.state.multi_selected_projects.is_empty());
            let pgid = app.state.project_groups[0].id.clone();
            app.state
                .open_context_menu(100.0, 260.0, ContextMenuTarget::ProjectGroup(pgid));
            cx.notify();
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.remove_projects_batch(vec!["/tmp/proj-2".into(), "/tmp/proj-3".into()], cx);
            assert_eq!(app.state.projects.len(), 1);
            assert_eq!(app.state.projects[0].path, "/tmp/proj-1");
        });
        vcx.refresh().unwrap();

        // 3) Disabling all models of Agy syncs SetModelPolicy to daemon AND forces Swarm launch
        //    to ONLY use enabled providers (Claude) and NEVER Agy!
        let _ = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        app.update(vcx, |app, cx| {
            let agy_ids: Vec<String> = app
                .state
                .models_for_provider(AgentKind::Agy)
                .into_iter()
                .map(|m| m.id.clone())
                .collect();
            for id in agy_ids {
                app.toggle_model_hidden(AgentKind::Agy, id, cx);
            }
            app.start_orchestrated_swarm_with_mission(
                "Audit security".into(),
                "/tmp/proj-1".into(),
                cx,
            );
        });

        let sent = app.read_with(vcx, |app, _| app.bridge.take_recorded_requests());
        assert!(
            sent.iter()
                .any(|r| matches!(r, DaemonRequest::SetModelPolicy { config } if config.is_provider_completely_disabled(AgentKind::Agy))),
            "Desktop must sync SetModelPolicy to daemon"
        );
        let swarm_req = sent
            .iter()
            .find(|r| matches!(r, DaemonRequest::StartOrchestratedSwarm { .. }))
            .expect("swarm request should be dispatched using enabled Claude provider");
        if let DaemonRequest::StartOrchestratedSwarm {
            root_agent,
            worker_agents,
            ..
        } = swarm_req
        {
            assert_ne!(*root_agent, AgentKind::Agy);
            assert!(!worker_agents.contains(&AgentKind::Agy));
            assert_eq!(*root_agent, AgentKind::Claude);
        }
    }

    #[gpui::test]
    fn gpui_header_truncation_quota_banner_diff_scroll_and_leave_move_group_work(
        cx: &mut TestAppContext,
    ) {
        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                "/Users/jason/Documents/projects/xqc".into(),
                false,
                window,
                cx,
            );
            app.state.daemon_connected = true;
            app.state.projects = vec![
                crate::state::ProjectEntry::from_path("/Users/jason/Documents/projects/xqc"),
                crate::state::ProjectEntry::from_path("/tmp/proj-b"),
            ];
            let mut orch = make_session(
                "/Users/jason/Documents/projects/xqc",
                SessionMode::Gui,
                AgentKind::Agy,
                "Orchestrator · sidebar, project action should have leave group, move to group",
            );
            orch.role = SessionRole::Orchestrator;
            let orch_id = orch.id;
            let mut worker = make_session(
                "/Users/jason/Documents/projects/xqc/.xqcode/worktrees/01a2943b/core-1",
                SessionMode::Gui,
                AgentKind::Agy,
                "Core · agy",
            );
            worker.role = SessionRole::Worker;
            worker.parent_id = Some(orch_id);
            worker.state = AgentState::Blocked {
                kind: xqcode_proto::BlockedKind::QuotaLimit,
                message: Some("provider reset (2503.0s) exceeds max_wait_secs (300.0s)".into()),
                resume_at: None,
            };
            let worker_id = worker.id;
            app.state
                .apply_bridge_notification(BridgeNotification::SessionsLoaded(vec![orch, worker]));
            app.state.select_session(worker_id);
            app.state.git_status = xqcode_proto::GitStatusSnapshot {
                is_git_repo: true,
                repo_root: Some("/Users/jason/Documents/projects/xqc".into()),
                branch: Some("xqc/01a2943b1fb9/core-1".into()),
                ahead: 0,
                behind: 0,
                files: vec![xqcode_proto::GitFileChange {
                    path: "crates/xqcode-desktop/src/views.rs".into(),
                    status: "M".into(),
                    staged: false,
                    additions: 120,
                    deletions: 10,
                }],
                total_additions: 120,
                total_deletions: 10,
            };
            let big_diff: String = (0..180)
                .map(|i| format!("+    // diff line {i} verifying diff viewer scroll container\n"))
                .collect();
            app.state.git_diff = Some(xqcode_proto::GitDiffResult {
                file_path: Some("crates/xqcode-desktop/src/views.rs".into()),
                staged: false,
                diff: big_diff,
                truncated: false,
            });
            app.state.right_panel_open = true;
            app
        });
        vcx.refresh().unwrap();

        // Diff viewer with `.flex_shrink_0()` must actually have positive scrollable overflow!
        app.read_with(vcx, |app, _| {
            assert!(
                f32::from(app.diff_scroll.max_offset().y) > 1.0,
                "long diff in right panel must have scrollable overflow"
            );
            assert!(
                app.state
                    .projects
                    .iter()
                    .all(|p| !crate::state::is_ephemeral_worktree_path(&p.path))
            );
        });

        // Exercise leave_project_group and move_projects_to_group through app actions & context menu.
        app.update(vcx, |app, cx| {
            let g1 = app
                .state
                .create_project_group(
                    Some("Primary".into()),
                    vec!["/Users/jason/Documents/projects/xqc".into()],
                )
                .unwrap();
            let g2 = app
                .state
                .create_project_group(Some("Secondary".into()), vec!["/tmp/proj-b".into()])
                .unwrap();
            app.state.open_context_menu(
                80.0,
                180.0,
                ContextMenuTarget::Project("/Users/jason/Documents/projects/xqc".into()),
            );
            cx.notify();
            let _ = g1;
            app.move_projects_to_group(
                vec!["/Users/jason/Documents/projects/xqc".into()],
                g2.id.clone(),
                cx,
            );
            assert_eq!(app.state.project_groups.len(), 1);
            app.leave_project_group(vec!["/Users/jason/Documents/projects/xqc".into()], cx);
            assert_eq!(
                app.state
                    .project_group_id_for_path("/Users/jason/Documents/projects/xqc"),
                None
            );
        });
        vcx.refresh().unwrap();

        // Exercise HeaderActions overflow menu (···), Command Palette mutual exclusion, and all 5 Settings tabs.
        app.update(vcx, |app, cx| {
            let sid = app.state.sessions[0].id;
            app.select_session(sid, cx);
            app.state
                .open_context_menu(900.0, 44.0, ContextMenuTarget::HeaderActions(sid));
            assert!(matches!(
                app.state.context_menu.as_ref().map(|m| &m.target),
                Some(ContextMenuTarget::HeaderActions(_))
            ));
            cx.notify();
        });
        vcx.refresh().unwrap();

        // Opening Command Palette closes competing popovers cleanly (zero stacked overlays).
        app.update(vcx, |app, cx| {
            app.toggle_command_palette(cx);
            assert!(app.state.command_palette_open);
            assert!(app.state.context_menu.is_none());
            assert!(!app.state.model_menu_open);
        });
        vcx.refresh().unwrap();

        // Opening every Settings tab closes Command Palette and renders cleanly.
        for tab in SettingsTab::all().iter().copied() {
            app.update(vcx, |app, cx| {
                app.open_settings(tab, cx);
                assert!(!app.state.command_palette_open);
                assert_eq!(app.state.center_view, CenterView::Settings);
                assert_eq!(app.state.settings_tab, tab);
            });
            vcx.refresh().unwrap();
        }
    }

    #[gpui::test]
    fn status_banner_wraps_long_message_keeps_close_button_visible_and_dismisses(
        cx: &mut TestAppContext,
    ) {
        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                "/Users/jason/Documents/projects/xqc".into(),
                false,
                window,
                cx,
            );
            app.state.status_banner = Some(
                "Voice capture unavailable (No audio capture backend found (install sox or ffmpeg)). Install a recorder (brew install sox or ffmpeg) and a speech-to-text CLI (whisper-cli), then press ⌘⇧V again.".into(),
            );
            app
        });
        vcx.refresh().unwrap();

        let center = vcx.debug_bounds("center-pane").expect("center-pane bounds");
        let banner = vcx
            .debug_bounds("status-banner")
            .expect("status-banner bounds");
        let close_btn = vcx
            .debug_bounds("btn-dismiss-banner")
            .expect("btn-dismiss-banner bounds");

        assert!(
            f32::from(close_btn.size.width) >= 18.0 && f32::from(close_btn.size.height) >= 18.0,
            "close button must have a comfortable clickable hit area: {close_btn:?}"
        );
        assert!(
            close_btn.right() <= center.right(),
            "close button must stay inside center pane without clipping: close={close_btn:?}, center={center:?}"
        );
        assert!(
            f32::from(banner.size.height) > 36.0,
            "long banner text must wrap onto multiple lines instead of clipping horizontally: banner={banner:?}"
        );

        app.update(vcx, |app, cx| {
            app.dismiss_banner(cx);
            assert!(app.state.status_banner.is_none());
        });
        vcx.refresh().unwrap();
        assert!(vcx.debug_bounds("status-banner").is_none());
    }

    #[gpui::test]
    fn model_popover_renders_only_supported_effort_levels_per_agy_model(cx: &mut TestAppContext) {
        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                "/Users/jason/Documents/projects/xqc".into(),
                false,
                window,
                cx,
            );
            app.bridge
                .push_local_notification(BridgeNotification::ProvidersLoaded(vec![
                    ProviderStatus {
                        agent: AgentKind::Agy,
                        binary_name: "agy".to_string(),
                        installed: true,
                        binary_path: Some("/usr/local/bin/agy".to_string()),
                        version: Some("1.5.30".to_string()),
                        models: vec![
                            xqcode_proto::ProviderModelInfo {
                                id: "gemini-helium".into(),
                                label: "Gemini Helium".into(),
                                supports_effort: true,
                                effort_levels: vec![
                                    "low".into(),
                                    "medium".into(),
                                    "high".into(),
                                    "xhigh".into(),
                                ],
                            },
                            xqcode_proto::ProviderModelInfo {
                                id: "gemini-4-carbon".into(),
                                label: "Gemini Carbon".into(),
                                supports_effort: true,
                                effort_levels: vec!["low".into(), "medium".into(), "high".into()],
                            },
                            xqcode_proto::ProviderModelInfo {
                                id: "gemini-pro-orchestrator-neon".into(),
                                label: "Orchestrator (Neon)".into(),
                                supports_effort: false,
                                effort_levels: Vec::new(),
                            },
                            xqcode_proto::ProviderModelInfo {
                                id: "future-max-model".into(),
                                label: "Future Max Model".into(),
                                supports_effort: true,
                                effort_levels: vec![
                                    "low".into(),
                                    "medium".into(),
                                    "high".into(),
                                    "xhigh".into(),
                                    "max".into(),
                                ],
                            },
                        ],
                    },
                ]));
            assert!(app.drain_bridge_notifications());
            app.open_new_agent(
                Some("/Users/jason/Documents/projects/xqc".into()),
                SessionMode::Gui,
                cx,
            );
            app.state
                .select_model(AgentKind::Agy, "gemini-helium".into());
            app.state.model_menu_open = true;
            app
        });
        vcx.refresh().unwrap();

        // Bottom effort selector bar is removed in favor of per-model effort submenus.
        assert!(vcx.debug_bounds("effort-selector-bar").is_none());
        assert!(vcx.debug_bounds("model-effort-submenu").is_none());

        // Fixed-budget Orchestrator (group-0-1 after recent gemini-helium and group-0-0 carbon) has no submenu trigger.
        assert!(vcx.debug_bounds("model-effort-trigger-group-0-1").is_none());

        // Open Gemini Helium's submenu via its chevron (it is pinned at recent-0):
        // shows Low, Medium, High, XHigh only — NO Max button!
        let helium_trigger = vcx
            .debug_bounds("model-effort-trigger-recent-0")
            .expect("expected chevron trigger for gemini-helium");
        vcx.simulate_click(helium_trigger.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        assert!(vcx.debug_bounds("model-effort-submenu").is_some());
        for selector in [
            "effort-opt-low",
            "effort-opt-medium",
            "effort-opt-high",
            "effort-opt-xhigh",
        ] {
            assert!(
                vcx.debug_bounds(selector).is_some(),
                "expected {selector} for gemini-helium"
            );
        }
        assert!(vcx.debug_bounds("effort-opt-max").is_none());
        assert!(vcx.debug_bounds("effort-fixed-notice").is_none());

        // Attach a live GUI session so we prove choosing an effort in ANOTHER model's submenu
        // selects BOTH that model AND that effort and syncs `SetSessionModel` to the daemon.
        let mut session = make_session(
            "/Users/jason/Documents/projects/xqc",
            SessionMode::Gui,
            AgentKind::Agy,
            "effort-test",
        );
        session.model = Some("gemini-helium-high".into());
        let sid = session.id;
        app.update(vcx, |app, cx| {
            app.state.upsert_session(session);
            app.state.select_session(sid);
            app.state
                .select_model(AgentKind::Agy, "gemini-helium".into());
            app.state.model_menu_open = true;
            let _ = app.bridge.take_recorded_requests();
            cx.notify();
        });
        vcx.refresh().unwrap();

        // Open Gemini Carbon's submenu (group-0-0) while Gemini Helium is selected:
        // Low, Medium, High only — NO XHigh or Max!
        app.update(vcx, |app, cx| {
            app.open_model_effort_submenu(
                "group-0-0".into(),
                AgentKind::Agy,
                "gemini-4-carbon".into(),
                cx,
            );
        });
        vcx.refresh().unwrap();
        for selector in ["effort-opt-low", "effort-opt-medium", "effort-opt-high"] {
            assert!(vcx.debug_bounds(selector).is_some());
        }
        assert!(vcx.debug_bounds("effort-opt-xhigh").is_none());
        assert!(vcx.debug_bounds("effort-opt-max").is_none());

        // Physically click `Low` inside the flyout submenu (verifies on_mouse_down_out doesn't swallow it):
        // must select BOTH `gemini-4-carbon` AND `EffortLevel::Low`, emit SetSessionModel, and close popover.
        let low_bounds = vcx
            .debug_bounds("effort-opt-low")
            .expect("expected effort-opt-low bounds inside submenu");
        vcx.simulate_click(low_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert!(!app.state.model_menu_open);
            assert!(app.state.model_effort_submenu.is_none());
            assert_eq!(app.state.selected_provider, AgentKind::Agy);
            assert_eq!(app.state.selected_model_id, "gemini-4-carbon");
            assert_eq!(app.state.selected_effort, EffortLevel::Low);
            assert_eq!(
                app.state.resolve_model_arg().as_deref(),
                Some("gemini-4-carbon-low")
            );
            let reqs = app.bridge.take_recorded_requests();
            assert!(
                reqs.iter().any(|r| matches!(
                    r,
                    DaemonRequest::SetSessionModel {
                        session_id,
                        agent: Some(AgentKind::Agy),
                        model: Some(m),
                    } if *session_id == sid && m == "gemini-4-carbon-low"
                )),
                "expected SetSessionModel(gemini-4-carbon-low), got {reqs:?}"
            );
        });

        // Future model that explicitly advertises Max: shows Max in its submenu and selects `::max`.
        app.update(vcx, |app, cx| {
            app.state.model_menu_open = true;
            app.open_model_effort_submenu(
                "group-0-2".into(),
                AgentKind::Agy,
                "future-max-model".into(),
                cx,
            );
        });
        vcx.refresh().unwrap();
        let max_bounds = vcx
            .debug_bounds("effort-opt-max")
            .expect("expected effort-opt-max for future-max-model");
        vcx.simulate_click(max_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.selected_model_id, "future-max-model");
            assert_eq!(app.state.selected_effort, EffortLevel::Max);
            assert_eq!(
                app.state.resolve_model_arg().as_deref(),
                Some("future-max-model::max")
            );
        });

        // Switching from Max-capable model back to Gemini Helium clamps to XHigh and hides Max in submenu.
        app.update(vcx, |app, cx| {
            app.state
                .select_model(AgentKind::Agy, "gemini-helium".into());
            assert_eq!(app.state.selected_effort, EffortLevel::XHigh);
            assert_eq!(
                app.state.resolve_model_arg().as_deref(),
                Some("gemini-helium-xhigh")
            );
            app.state.model_menu_open = true;
            app.open_model_effort_submenu(
                "recent-0".into(),
                AgentKind::Agy,
                "gemini-helium".into(),
                cx,
            );
        });
        vcx.refresh().unwrap();
        assert!(vcx.debug_bounds("effort-opt-max").is_none());
        assert!(vcx.debug_bounds("effort-opt-xhigh").is_some());
    }

    #[gpui::test]
    fn chat_history_renders_image_and_file_attachments(cx: &mut TestAppContext) {
        let tmp = std::env::temp_dir().join(format!("xqcode-chat-att-ui-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        // Minimal valid 1x1 PNG.
        let png_bytes: &[u8] = &[
            0x89, 0x50, 0x4e, 0x47, 0x0d, 0x0a, 0x1a, 0x0a, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x48,
            0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
            0x00, 0x1f, 0x15, 0xc4, 0x89, 0x00, 0x00, 0x00, 0x0d, 0x49, 0x44, 0x41, 0x54, 0x78,
            0x9c, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0d, 0x0a, 0x2d, 0xb4, 0x00,
            0x00, 0x00, 0x00, 0x49, 0x45, 0x4e, 0x44, 0xae, 0x42, 0x60, 0x82,
        ];
        let png_path = tmp.join("pixel.png");
        std::fs::write(&png_path, png_bytes).unwrap();
        let md_path = tmp.join("notes.md");
        std::fs::write(&md_path, "# hello\n").unwrap();

        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_headless_test(window, cx);
            let mut sess = make_session(
                "/Users/jason/Documents/projects/xqc",
                SessionMode::Gui,
                AgentKind::Agy,
                "att-history",
            );
            sess.model = Some("gemini-helium-high".into());
            let sid = sess.id;
            app.state.upsert_session(sess);
            app.state.select_session(sid);
            // Attachment-only user message (empty content).
            app.state.add_message(ChatMessage {
                id: uuid::Uuid::new_v4(),
                session_id: sid,
                role: ChatRole::User,
                content: String::new(),
                tool_name: None,
                attachments: vec![
                    ChatAttachment {
                        id: uuid::Uuid::new_v4(),
                        name: "pixel.png".into(),
                        kind: xqcode_proto::AttachmentKind::Image,
                        mime_type: "image/png".into(),
                        size_bytes: png_bytes.len() as u64,
                        sha256: "deadbeef".into(),
                        local_path: Some(png_path.display().to_string()),
                        preview_url: None,
                    },
                    ChatAttachment {
                        id: uuid::Uuid::new_v4(),
                        name: "notes.md".into(),
                        kind: xqcode_proto::AttachmentKind::File,
                        mime_type: "text/markdown".into(),
                        size_bytes: 8,
                        sha256: "cafebabe".into(),
                        local_path: Some(md_path.display().to_string()),
                        preview_url: None,
                    },
                ],
                metadata: None,
                created_at: chrono::Utc::now(),
            });
            app
        });
        vcx.refresh().unwrap();

        let img_bounds = vcx
            .debug_bounds("msg-att-img-0")
            .expect("image attachment card must render in chat history");
        assert!(
            f32::from(img_bounds.size.width) > 10.0 && f32::from(img_bounds.size.height) > 10.0,
            "image attachment card collapsed: {img_bounds:?}"
        );
        let file_bounds = vcx
            .debug_bounds("msg-att-file-1")
            .expect("file attachment chip must render in chat history");
        assert!(
            f32::from(file_bounds.size.width) > 10.0 && f32::from(file_bounds.size.height) > 10.0,
            "file attachment chip collapsed: {file_bounds:?}"
        );

        // Clicking the rendered image attachment opens the lightbox modal.
        vcx.simulate_click(img_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert_eq!(
                app.state
                    .image_lightbox
                    .as_ref()
                    .map(|a| a.name.as_str()),
                Some("pixel.png")
            );
        });
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[gpui::test]
    fn outdated_daemon_blocks_attachment_send_and_preserves_draft(cx: &mut TestAppContext) {
        let tmp =
            std::env::temp_dir().join(format!("xqcode-outdated-att-guard-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let file_path = tmp.join("spec.md");
        std::fs::write(&file_path, "# spec\n").unwrap();

        let (app, vcx) = cx.add_window_view(|window, cx| {
            let mut app = XqcodeApp::new_headless_test(window, cx);
            let sess = make_session(
                "/Users/jason/Documents/projects/xqc",
                SessionMode::Gui,
                AgentKind::Agy,
                "outdated-guard",
            );
            let sid = sess.id;
            app.state.upsert_session(sess);
            app.state.select_session(sid);
            app.state.daemon_connected = true;
            app.state.apply_bridge_notification(BridgeNotification::DaemonStatusLoaded(
                xqcode_proto::DaemonStatusInfo {
                    version: "0.1.0".into(),
                    protocol_version: 0,
                    pid: 42,
                    socket_path: "/tmp/xqcd.sock".into(),
                    artifact_server_url: None,
                    active_sessions: 1,
                    active_swarms: 0,
                    uptime_secs: 10,
                    providers: Vec::new(),
                    remotes: Vec::new(),
                },
            ));
            app.state.composer_insert("see attached");
            app.state
                .add_composer_attachment(DraftAttachment {
                    id: uuid::Uuid::new_v4(),
                    path: file_path.clone(),
                    name: "spec.md".into(),
                    kind: xqcode_proto::AttachmentKind::File,
                    mime_type: "text/markdown".into(),
                    size_bytes: 7,
                    is_staged_temp: false,
                })
                .unwrap();
            let _ = app.bridge.take_recorded_requests();
            app
        });
        vcx.refresh().unwrap();

        app.update(vcx, |app, cx| {
            app.submit_composer(cx);
        });
        app.read_with(vcx, |app, _| {
            assert!(
                app.bridge.take_recorded_requests().is_empty(),
                "must not send attachments to outdated daemon"
            );
            assert_eq!(app.state.composer_text, "see attached");
            assert_eq!(app.state.composer_attachments.len(), 1);
            assert!(
                app.state
                    .composer_attachment_error
                    .as_deref()
                    .is_some_and(|e| e.contains("outdated xqcd daemon")),
                "expected outdated daemon error, got {:?}",
                app.state.composer_attachment_error
            );
        });

        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[test]
    fn classify_clipboard_item_prioritizes_external_paths_and_image_over_text() {
        let p1 = PathBuf::from("/tmp/alpha.png");
        let p2 = PathBuf::from("/tmp/beta.pdf");
        let img = gpui::Image {
            format: gpui::ImageFormat::Png,
            bytes: b"\x89PNG\r\n\x1a\nfake".to_vec(),
            id: 42,
        };

        // ExternalPaths + Image + String -> Paths wins (never pastes filename string).
        let with_paths = ClipboardItem::from(ClipboardEntry::ExternalPaths(ExternalPaths(
            [p1.clone(), p2.clone()].into_iter().collect(),
        )));
        assert_eq!(
            classify_clipboard_item(&with_paths),
            ClipboardPastePayload::Paths(vec![p1.clone(), p2.clone()])
        );

        // Ensure item.text() would have concatenated paths (proving why we check entries first).
        assert!(
            with_paths
                .text()
                .unwrap()
                .contains("/tmp/alpha.png/tmp/beta.pdf")
        );

        // Image wins over text when no ExternalPaths exist.
        let with_image = ClipboardItem::new_image(&img);
        assert_eq!(
            classify_clipboard_item(&with_image),
            ClipboardPastePayload::Image(img.clone())
        );

        // Plain string falls through to Text.
        let with_text = ClipboardItem::new_string("hello paste".to_string());
        assert_eq!(
            classify_clipboard_item(&with_text),
            ClipboardPastePayload::Text("hello paste".to_string())
        );
    }

    #[gpui::test]
    fn attachment_only_send_remove_safety_mode_guards_and_lightbox_escape(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("xqcode-app-att-{}", new_id()));
        std::fs::create_dir_all(&dir).unwrap();
        let user_file = dir.join("diagram.png");
        let user_file2 = dir.join("notes.md");
        std::fs::write(&user_file, b"\x89PNG\r\n\x1a\n0123456789").unwrap();
        std::fs::write(&user_file2, b"# hello\n").unwrap();

        let (app, vcx) = cx.add_window_view(XqcodeApp::new_headless_test);
        let ws = app.read_with(vcx, |app, _| app.state.workspace_path.clone());
        let chat = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Attach Chat");
        let term = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "Term");
        let chat_id = chat.id;
        let term_id = term.id;

        app.update(vcx, |app, cx| {
            app.state.upsert_session(chat);
            app.state.upsert_session(term);
            app.select_session(chat_id, cx);

            // Attach two files (plus a directory which should be rejected cleanly).
            app.attach_local_paths(vec![user_file.clone(), user_file2.clone(), dir.clone()], cx);
            assert_eq!(app.state.composer_attachments.len(), 2);
            assert!(app.state.composer_attachment_error.is_some());
            assert_eq!(app.state.composer_attachments[0].mime_type, "image/png");
            assert_eq!(app.state.composer_attachments[1].mime_type, "text/markdown");

            // Removing user's original file chip must NOT delete the original file on disk.
            let removed_id = app.state.composer_attachments[1].id;
            app.remove_composer_attachment(removed_id, cx);
            assert_eq!(app.state.composer_attachments.len(), 1);
            assert!(
                user_file2.exists(),
                "original user file must not be deleted"
            );

            // Attachment-only send in Chat mode works with empty prompt text.
            assert!(app.state.composer_text.is_empty());
            app.submit_composer(cx);
            assert!(app.state.composer_attachments.is_empty());
            let reqs = app.bridge.take_recorded_requests();
            assert_eq!(reqs.len(), 1);
            assert!(matches!(
                &reqs[0],
                DaemonRequest::SendPrompt {
                    session_id,
                    prompt,
                    attachments,
                } if *session_id == chat_id
                    && prompt.is_empty()
                    && attachments.len() == 1
            ));

            // Terminal mode rejects sending attachments without dropping them.
            app.select_session(term_id, cx);
            app.attach_local_paths(vec![user_file.clone()], cx);
            app.submit_composer(cx);
            assert_eq!(app.state.composer_attachments.len(), 1);
            assert!(app.state.composer_attachment_error.is_some());
            assert!(app.bridge.take_recorded_requests().is_empty());

            // Swarm (orchestrator) mode on NewAgent also preserves attachments and shows error.
            app.start_new_thread_view(cx);
            app.set_new_agent_orchestrator(true, cx);
            app.attach_local_paths(vec![user_file.clone()], cx);
            app.submit_composer(cx);
            assert_eq!(app.state.composer_attachments.len(), 1);
            assert!(app.state.composer_attachment_error.is_some());

            // NewAgent Chat mode attachment-only send titles session with Attachment: <name>.
            app.set_new_agent_orchestrator(false, cx);
            app.submit_composer(cx);
            let create_reqs = app.bridge.take_recorded_requests();
            assert!(create_reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::CreateSession {
                    label: Some(lbl),
                    mode: SessionMode::Gui,
                    ..
                } if lbl == "Attachment: diagram.png"
            )));
            let new_sess = make_session(
                &ws,
                SessionMode::Gui,
                AgentKind::Agy,
                "Attachment: diagram.png",
            );
            let new_id = new_sess.id;
            app.bridge
                .push_local_notification(BridgeNotification::SessionLoaded(new_sess));
            app.drain_bridge_notifications();
            let sent_reqs = app.bridge.take_recorded_requests();
            assert!(sent_reqs.iter().any(|r| matches!(
                r,
                DaemonRequest::SendPrompt {
                    session_id,
                    prompt,
                    attachments,
                } if *session_id == new_id && prompt.is_empty() && attachments.len() == 1
            )));

            // Image lightbox opens and Escape closes lightbox before popovers.
            app.state.model_menu_open = true;
            app.open_image_lightbox(
                ChatAttachment {
                    id: Uuid::new_v4(),
                    name: "diagram.png".into(),
                    kind: xqcode_proto::AttachmentKind::Image,
                    mime_type: "image/png".into(),
                    size_bytes: 18,
                    sha256: "abc".into(),
                    local_path: Some(user_file.to_string_lossy().into_owned()),
                    preview_url: None,
                },
                cx,
            );
            assert!(app.state.image_lightbox.is_some());
            assert!(!app.state.model_menu_open);
            app.state.model_menu_open = true;
            cx.notify();
        });
        vcx.refresh().unwrap();
        vcx.simulate_keystrokes("escape");
        app.read_with(vcx, |app, _| {
            assert!(app.state.image_lightbox.is_none());
            assert!(
                app.state.model_menu_open,
                "Escape must close lightbox before popovers"
            );
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn plan_card_interaction_options_and_rich_tool_accordion_render_and_act(
        cx: &mut TestAppContext,
    ) {
        let dir = std::env::temp_dir().join(format!("xqc-rich-ui-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let ws = dir.to_string_lossy().into_owned();
        let (app, vcx) = cx.add_window_view(XqcodeApp::new_headless_test);

        let mut sid = Uuid::nil();
        let mut step_msg_id = Uuid::nil();
        app.update(vcx, |app, cx| {
            let mut sess = make_session(&ws, SessionMode::Gui, AgentKind::Agy, "Rich UI Thread");
            sess.state = AgentState::Blocked {
                kind: xqcode_proto::BlockedKind::Permission,
                message: Some("Allow running cargo test?".into()),
                resume_at: None,
            };
            sess.plan = vec![
                xqcode_proto::PlanStep {
                    title: "Inspect adapters".into(),
                    status: xqcode_proto::PlanStepStatus::Completed,
                    priority: Some("high".into()),
                },
                xqcode_proto::PlanStep {
                    title: "Add live approvals".into(),
                    status: xqcode_proto::PlanStepStatus::InProgress,
                    priority: None,
                },
                xqcode_proto::PlanStep {
                    title: "Push changes".into(),
                    status: xqcode_proto::PlanStepStatus::Pending,
                    priority: None,
                },
            ];
            sid = sess.id;
            app.state.sessions.push(sess);
            app.state.select_session(sid);
            app.state.center_view = CenterView::Session;
            app.state.pending_interactions.insert(
                sid,
                xqcode_proto::PendingInteraction {
                    request_id: "acp-42".into(),
                    session_id: sid,
                    prompt: "Allow running `cargo test --workspace`?".into(),
                    detail: Some(r#"{"CommandLine":"cargo test --workspace"}"#.into()),
                    options: vec![
                        xqcode_proto::InteractionOption {
                            id: "allow_once".into(),
                            label: "Allow once".into(),
                            description: Some("Execute once".into()),
                            kind: Some("allow_once".into()),
                        },
                        xqcode_proto::InteractionOption {
                            id: "deny".into(),
                            label: "Deny".into(),
                            description: None,
                            kind: Some("reject_once".into()),
                        },
                    ],
                    allow_free_text: true,
                    kind: xqcode_proto::BlockedKind::Permission,
                },
            );
            let tc_id = Uuid::new_v4();
            step_msg_id = tc_id;
            let tool_group_id = tc_id;
            app.state.messages.insert(
                sid,
                vec![
                    xqcode_proto::ChatMessage {
                        id: tc_id,
                        session_id: sid,
                        role: xqcode_proto::ChatRole::ToolCall,
                        content: "{\n  \"CommandLine\": \"echo hello\"\n}".into(),
                        tool_name: Some("run_command".into()),
                        attachments: vec![],
                        metadata: Some(serde_json::json!({"CommandLine": "echo hello"})),
                        created_at: chrono::Utc::now(),
                    },
                    xqcode_proto::ChatMessage {
                        id: Uuid::new_v4(),
                        session_id: sid,
                        role: xqcode_proto::ChatRole::ToolResult,
                        content: "Command exited with code 0.\n\nCommand output:\nhello".into(),
                        tool_name: Some("run_command".into()),
                        attachments: vec![],
                        metadata: Some(serde_json::json!({"is_error": false, "duration_ms": 535})),
                        created_at: chrono::Utc::now(),
                    },
                    xqcode_proto::ChatMessage {
                        id: Uuid::new_v4(),
                        session_id: sid,
                        role: xqcode_proto::ChatRole::Assistant,
                        content: "Done.".into(),
                        tool_name: None,
                        attachments: vec![],
                        metadata: Some(serde_json::json!({"turn_duration_ms": 12_400})),
                        created_at: chrono::Utc::now(),
                    },
                ],
            );
            app.state.expanded_tool_groups.insert(tool_group_id);
            cx.notify();
        });
        vcx.refresh().unwrap();

        assert!(
            vcx.debug_bounds("plan-card").is_some(),
            "plan card must render"
        );
        assert!(
            vcx.debug_bounds("interaction-card").is_some(),
            "interaction card must render"
        );
        assert!(
            vcx.debug_bounds("tool-group-body-0").is_some(),
            "expanded tool group body must render"
        );
        let step_toggle = vcx
            .debug_bounds("tool-step-toggle-0-0")
            .expect("tool step toggle must render");
        vcx.simulate_click(step_toggle.center(), gpui::Modifiers::default());
        app.read_with(vcx, |app, _| {
            assert!(app.state.is_tool_step_expanded(step_msg_id));
        });

        let opt_bounds = vcx
            .debug_bounds("interaction-opt-allow_once")
            .expect("allow_once button must be laid out");
        vcx.simulate_click(opt_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();

        app.update(vcx, |app, _| {
            assert!(!app.state.pending_interactions.contains_key(&sid));
            let sent = app.bridge.take_recorded_requests();
            assert!(sent.iter().any(|r| matches!(
                r,
                DaemonRequest::RespondInteraction {
                    session_id,
                    request_id,
                    option_id: Some(opt),
                    ..
                } if *session_id == sid && request_id == "acp-42" && opt == "allow_once"
            )));
        });

        let toggle_bounds = vcx
            .debug_bounds("plan-card-toggle")
            .expect("plan card toggle must render");
        vcx.simulate_click(toggle_bounds.center(), gpui::Modifiers::default());
        app.read_with(vcx, |app, _| {
            assert_eq!(app.state.plan_expanded_overrides.get(&sid), Some(&false));
        });

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[gpui::test]
    fn sidebar_footer_usage_icon_toggles_usage_tab_and_shows_blocked_dot(cx: &mut TestAppContext) {
        let ws = "/tmp/xqcode-sidebar-usage-icon-test".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });
        vcx.refresh().unwrap();

        let sidebar_bounds = vcx
            .debug_bounds("left-sidebar")
            .expect("left sidebar must render");
        let usage_bounds = vcx
            .debug_bounds("btn-footer-usage")
            .expect("usage icon button must render in sidebar footer");
        assert!(
            usage_bounds.origin.x >= sidebar_bounds.origin.x
                && usage_bounds.right() <= sidebar_bounds.right(),
            "usage icon must sit horizontally inside left sidebar: usage={usage_bounds:?} sidebar={sidebar_bounds:?}"
        );
        assert!(
            usage_bounds.top() >= sidebar_bounds.bottom() - px(42.0)
                && usage_bounds.bottom() <= sidebar_bounds.bottom(),
            "usage icon must sit in the 42px bottom footer of left sidebar: usage={usage_bounds:?} sidebar={sidebar_bounds:?}"
        );
        assert!(
            vcx.debug_bounds("usage-footer-blocked-dot").is_none(),
            "blocked indicator dot must be hidden when no provider is blocked"
        );

        // Clicking opens the floating Usage popover (without navigating away) and refreshes quota.
        vcx.simulate_click(usage_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        assert!(
            vcx.debug_bounds("usage-popover").is_some(),
            "clicking footer usage icon must open floating usage popover"
        );
        app.update(vcx, |app, _| {
            assert!(app.state.usage_popover_open);
            assert_ne!(app.state.center_view, CenterView::Settings);
            assert!(app.state.usage_refreshing);
            let sent = app.bridge.take_recorded_requests();
            assert!(sent.iter().any(|r| matches!(
                r,
                DaemonRequest::CheckProviderUsage {
                    agent: None,
                    refresh: true
                }
            )));
        });

        // Clicking again toggles the floating Usage popover closed.
        let usage_bounds = vcx
            .debug_bounds("btn-footer-usage")
            .expect("usage icon button must remain visible");
        vcx.simulate_click(usage_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        assert!(
            vcx.debug_bounds("usage-popover").is_none(),
            "second click on footer usage icon must close floating usage popover"
        );
        app.read_with(vcx, |app, _| {
            assert!(!app.state.usage_popover_open);
            assert_ne!(app.state.center_view, CenterView::Settings);
        });

        // Re-opening and clicking "Open Full View →" navigates to Settings -> Usage and closes popover.
        vcx.simulate_click(usage_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        let full_view_bounds = vcx
            .debug_bounds("btn-usage-popover-full-view")
            .expect("Open Full View button must render inside usage popover");
        vcx.simulate_click(full_view_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        assert!(vcx.debug_bounds("usage-popover").is_none());
        app.read_with(vcx, |app, _| {
            assert!(!app.state.usage_popover_open);
            assert_eq!(app.state.center_view, CenterView::Settings);
            assert_eq!(app.state.settings_tab, SettingsTab::Usage);
        });
        // Close Settings to return to main view for the blocked-dot assertion below.
        app.update(vcx, |app, cx| app.close_settings(cx));
        vcx.refresh().unwrap();

        // A blocked provider snapshot lights up the subtle blocked dot.
        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::Event(
                    DaemonEvent::UsageLimitsUpdated {
                        config: xqcode_proto::ProviderUsageLimitsConfig::default(),
                        snapshots: vec![xqcode_proto::ProviderUsageSnapshot {
                            agent: AgentKind::Agy,
                            windows: Vec::new(),
                            source: "test".into(),
                            checked_at: Utc::now(),
                            blocked_reason: Some("5h quota below floor".into()),
                        }],
                    },
                ));
            assert!(app.drain_bridge_notifications());
            cx.notify();
        });
        vcx.refresh().unwrap();
        assert!(
            vcx.debug_bounds("usage-footer-blocked-dot").is_some(),
            "blocked indicator dot must appear when a provider is stopped by a usage limit"
        );

        // Footer MEGA button directly toggles Mega Mode ON -> OFF -> ON and remains visible.
        app.read_with(vcx, |app, _| {
            assert!(app.state.general_prefs.mega_mode);
        });
        let mega_bounds = vcx
            .debug_bounds("btn-footer-mega")
            .expect("MEGA button must render in sidebar footer");
        vcx.simulate_click(mega_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert!(!app.state.general_prefs.mega_mode);
        });
        let mega_bounds = vcx
            .debug_bounds("btn-footer-mega")
            .expect("MEGA button must stay visible when OFF so user can re-enable it");
        vcx.simulate_click(mega_bounds.center(), gpui::Modifiers::default());
        vcx.refresh().unwrap();
        app.read_with(vcx, |app, _| {
            assert!(app.state.general_prefs.mega_mode);
        });
    }

    fn make_solid_png(width: u32, height: u32) -> Vec<u8> {
        fn crc32(data: &[u8]) -> u32 {
            let mut crc = 0xffff_ffffu32;
            for &b in data {
                crc ^= b as u32;
                for _ in 0..8 {
                    if crc & 1 != 0 {
                        crc = (crc >> 1) ^ 0xedb8_8320;
                    } else {
                        crc >>= 1;
                    }
                }
            }
            !crc
        }
        fn adler32(data: &[u8]) -> u32 {
            let (mut a, mut b) = (1u32, 0u32);
            for &byte in data {
                a = (a + byte as u32) % 65521;
                b = (b + a) % 65521;
            }
            (b << 16) | a
        }
        fn chunk(out: &mut Vec<u8>, kind: &[u8; 4], data: &[u8]) {
            out.extend_from_slice(&(data.len() as u32).to_be_bytes());
            out.extend_from_slice(kind);
            out.extend_from_slice(data);
            let mut crc_buf = Vec::with_capacity(4 + data.len());
            crc_buf.extend_from_slice(kind);
            crc_buf.extend_from_slice(data);
            out.extend_from_slice(&crc32(&crc_buf).to_be_bytes());
        }
        let mut raw = Vec::with_capacity(((width * 3 + 1) * height) as usize);
        for _ in 0..height {
            raw.push(0); // filter None
            raw.resize(raw.len() + (width * 3) as usize, 0x33);
        }
        // Zlib wrapper with stored (uncompressed) deflate blocks.
        let mut zlib = vec![0x78, 0x01];
        let mut pos = 0;
        while pos < raw.len() {
            let end = (pos + 65535).min(raw.len());
            let block = &raw[pos..end];
            let is_final = if end == raw.len() { 1u8 } else { 0u8 };
            zlib.push(is_final);
            let len = block.len() as u16;
            zlib.extend_from_slice(&len.to_le_bytes());
            zlib.extend_from_slice(&(!len).to_le_bytes());
            zlib.extend_from_slice(block);
            pos = end;
        }
        zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

        let mut ihdr = Vec::with_capacity(13);
        ihdr.extend_from_slice(&width.to_be_bytes());
        ihdr.extend_from_slice(&height.to_be_bytes());
        ihdr.extend_from_slice(&[8, 2, 0, 0, 0]); // 8-bit RGB

        let mut png = vec![0x89, b'P', b'N', b'G', 0x0d, 0x0a, 0x1a, 0x0a];
        chunk(&mut png, b"IHDR", &ihdr);
        chunk(&mut png, b"IDAT", &zlib);
        chunk(&mut png, b"IEND", &[]);
        png
    }

    #[gpui::test]
    fn user_msg_image_attachment_never_overflows_card(cx: &mut TestAppContext) {
        let tmp = std::env::temp_dir().join(format!("xqcode-att-repro-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&tmp).unwrap();
        let cases = [
            (1600u32, 900u32),
            (1200, 300),
            (600, 1200),
            (2400, 600),
            (800, 800),
            (1, 1),
        ];
        for (w, h) in cases {
            let png_bytes = make_solid_png(w, h);
            let png_path = tmp.join(format!("img_{w}x{h}.png"));
            std::fs::write(&png_path, &png_bytes).unwrap();
            let (_app, vcx) = cx.add_window_view(|window, cx| {
                let mut app = XqcodeApp::new_headless_test(window, cx);
                let mut sess = make_session(
                    "/Users/jason/Documents/projects/xqc",
                    SessionMode::Gui,
                    AgentKind::Agy,
                    "att-repro",
                );
                sess.model = Some("gemini-helium-high".into());
                let sid = sess.id;
                app.state.upsert_session(sess);
                app.state.select_session(sid);
                app.state.add_message(ChatMessage {
                    id: uuid::Uuid::new_v4(),
                    session_id: sid,
                    role: ChatRole::User,
                    content: "why all split panels react to an action from a panel? I spilt, click swarm and all panel change to swarm?".into(),
                    tool_name: None,
                    attachments: vec![ChatAttachment {
                        id: uuid::Uuid::new_v4(),
                        name: "Screenshot 2026-12-21 at 22.28.24.png".into(),
                        kind: xqcode_proto::AttachmentKind::Image,
                        mime_type: "image/png".into(),
                        size_bytes: 219 * 1024,
                        sha256: "deadbeef".into(),
                        local_path: Some(png_path.display().to_string()),
                        preview_url: None,
                    }],
                    metadata: None,
                    created_at: chrono::Utc::now(),
                });
                app
            });
            vcx.run_until_parked();
            vcx.refresh().unwrap();
            let card = vcx
                .debug_bounds("msg-att-img-0")
                .expect("image attachment card must render");
            let strip = vcx
                .debug_bounds("msg-att-strip-0")
                .expect("attachment strip must render");
            let text = vcx
                .debug_bounds("user-msg-text-0")
                .expect("user message text must render");
            let bubble = vcx
                .debug_bounds("user-msg-bubble-0")
                .expect("user message bubble must render");

            let card_h = f32::from(card.size.height);
            let card_w = f32::from(card.size.width);
            let strip_h = f32::from(strip.size.height);
            let card_bottom = f32::from(card.origin.y + card.size.height);
            let text_top = f32::from(text.origin.y);
            let bubble_bottom = f32::from(bubble.origin.y + bubble.size.height);
            println!(
                "{w}x{h}: card={card_w:.1}x{card_h:.1} strip_h={strip_h:.1} card_bottom={card_bottom:.1} text_top={text_top:.1} bubble_bottom={bubble_bottom:.1}"
            );
            assert!(
                card_h <= strip_h + 0.5,
                "{w}x{h}: card height {card_h} overflowed strip height {strip_h}"
            );
            assert!(
                card_bottom <= text_top + 0.5,
                "{w}x{h}: card bottom {card_bottom} overlapped text top {text_top}"
            );
            assert!(
                card_bottom <= bubble_bottom + 0.5,
                "{w}x{h}: card bottom {card_bottom} overflowed bubble bottom {bubble_bottom}"
            );
            assert!(
                card_w <= 272.0 && card_h <= 236.0,
                "{w}x{h}: card {card_w}x{card_h} exceeded thumbnail bounds"
            );
            let _ = vcx;
        }
        let _ = std::fs::remove_dir_all(&tmp);
    }

    #[gpui::test]
    fn split_new_agent_panes_render_independently_when_switching_swarm_and_terminal(
        cx: &mut TestAppContext,
    ) {
        let ws_a = "/tmp/xqcode-split-new-agent-a".to_string();
        let ws_b = "/tmp/xqcode-split-new-agent-b".to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws_a.clone(),
                false,
                window,
                cx,
            )
        });

        let (left_id, right_id) = app.update(vcx, |app, cx| {
            let left_id = app.state.focused_pane_id;
            app.state.composer_insert("left chat prompt");
            let right_id = app.split_focused_pane(SplitAxis::Horizontal, None, cx);
            assert_eq!(app.state.pane_count(), 2);
            (left_id, right_id)
        });
        vcx.refresh().unwrap();

        // Right pane switches to Swarm + ws_b + Claude; left pane remains Chat + ws_a + Agy.
        app.update(vcx, |app, cx| {
            app.set_new_agent_orchestrator(true, cx);
            app.set_new_agent_project(Some(ws_b.clone()), cx);
            app.select_model_with_effort(
                AgentKind::Claude,
                "claude-opus-5-5".to_string(),
                EffortLevel::Max,
                cx,
            );
            app.state.composer_insert("right swarm mission");
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            let left = app.state.new_agent_pane(left_id).unwrap();
            let right = app.state.new_agent_pane(right_id).unwrap();
            assert_eq!(left.mode, SessionMode::Gui);
            assert!(!left.launch_as_orchestrator);
            assert_eq!(left.project.as_deref(), Some(ws_a.as_str()));
            assert_eq!(left.composer_text, "left chat prompt");
            assert_eq!(right.mode, SessionMode::Gui);
            assert!(right.launch_as_orchestrator);
            assert_eq!(right.project.as_deref(), Some(ws_b.as_str()));
            assert_eq!(right.provider, AgentKind::Claude);
        });

        // Focus left pane and switch it to Terminal; right pane stays Swarm.
        app.update(vcx, |app, cx| {
            app.focus_pane(left_id, cx);
            assert_eq!(app.state.composer_text, "left chat prompt");
            assert!(!app.state.launch_as_orchestrator);
            app.set_new_agent_mode(SessionMode::Terminal, cx);
        });
        vcx.refresh().unwrap();

        app.read_with(vcx, |app, _| {
            assert_eq!(
                app.state.new_agent_pane(left_id).unwrap().mode,
                SessionMode::Terminal
            );
            assert_eq!(
                app.state.new_agent_pane(right_id).unwrap().mode,
                SessionMode::Gui
            );
            assert!(app.state.new_agent_pane(right_id).unwrap().launch_as_orchestrator);
            assert_eq!(
                app.state.new_agent_pane(right_id).unwrap().composer_text,
                "right swarm mission"
            );
        });
    }

    #[gpui::test]
    fn terminal_shift_enter_and_kitty_protocol_replies_end_to_end(cx: &mut gpui::TestAppContext) {
        use base64::{Engine as _, engine::general_purpose::STANDARD as BASE64};

        let ws = std::env::temp_dir()
            .join(format!("xqc-term-shift-enter-{}", uuid::Uuid::new_v4()))
            .display()
            .to_string();
        let (app, vcx) = cx.add_window_view(|window, cx| {
            XqcodeApp::new_with_bridge(
                DaemonBridge::disconnected_mock(),
                ws.clone(),
                false,
                window,
                cx,
            )
        });
        let term = make_session(&ws, SessionMode::Terminal, AgentKind::Shell, "zsh");
        let term_id = term.id;

        app.update(vcx, |app, cx| {
            app.bridge
                .push_local_notification(BridgeNotification::ConnectionChanged(true));
            app.bridge
                .push_local_notification(BridgeNotification::SessionsLoaded(vec![term]));
            app.drain_bridge_notifications();
            app.state.select_session(term_id);
            let _ = app.bridge.take_recorded_requests();
            cx.notify();
        });
        vcx.refresh().unwrap();

        let take_pty_inputs = |app: &XqcodeApp| -> Vec<Vec<u8>> {
            app.bridge
                .take_recorded_requests()
                .into_iter()
                .filter_map(|req| match req {
                    DaemonRequest::PtyInput {
                        session_id,
                        data_b64,
                    } if session_id == term_id => BASE64.decode(&data_b64).ok(),
                    _ => None,
                })
                .collect()
        };

        // ScreenCaptured replay must NOT emit stale Kitty query replies.
        app.update(vcx, |app, _| {
            app.bridge
                .push_local_notification(BridgeNotification::ScreenCaptured {
                    session_id: term_id,
                    bytes: b"\x1b[?u\x1b[c".to_vec(),
                });
            app.drain_bridge_notifications();
            assert!(
                take_pty_inputs(app).is_empty(),
                "ScreenCaptured replay must not leak stale PTY replies"
            );
        });

        // Legacy mode: Shift+Enter sends ESC+CR.
        vcx.simulate_keystrokes("shift-enter");
        app.read_with(vcx, |app, _| {
            assert_eq!(take_pty_inputs(app), vec![b"\x1b\r".to_vec()]);
        });

        // Live PtyOutput negotiates Kitty keyboard protocol and replies with CSI ? 0 u.
        app.update(vcx, |app, _| {
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::PtyOutput {
                    session_id: term_id,
                    data_b64: BASE64.encode(b"\x1b[?u\x1b[>1u"),
                }));
            app.drain_bridge_notifications();
            assert_eq!(take_pty_inputs(app), vec![b"\x1b[?0u".to_vec()]);
        });

        // Kitty disambiguate mode: Shift+Enter sends CSI 13 ; 2 u, plain Enter sends CR.
        vcx.simulate_keystrokes("shift-enter");
        app.read_with(vcx, |app, _| {
            assert_eq!(take_pty_inputs(app), vec![b"\x1b[13;2u".to_vec()]);
        });
        vcx.simulate_keystrokes("enter");
        app.read_with(vcx, |app, _| {
            assert_eq!(take_pty_inputs(app), vec![b"\r".to_vec()]);
        });

        // Pop Kitty stack: falls back to legacy ESC+CR for Shift+Enter.
        app.update(vcx, |app, _| {
            app.bridge
                .push_local_notification(BridgeNotification::Event(DaemonEvent::PtyOutput {
                    session_id: term_id,
                    data_b64: BASE64.encode(b"\x1b[<1u"),
                }));
            app.drain_bridge_notifications();
            assert!(take_pty_inputs(app).is_empty());
        });
        vcx.simulate_keystrokes("shift-enter");
        app.read_with(vcx, |app, _| {
            assert_eq!(take_pty_inputs(app), vec![b"\x1b\r".to_vec()]);
        });
    }
}
