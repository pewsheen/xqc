use std::{
    ops::Range,
    sync::{Arc, Mutex},
};

use alacritty_terminal::{
    Term,
    event::{Event as TermEvent, EventListener},
    grid::{Dimensions, Scroll},
    index::{Column, Line},
    term::{
        Config, TermMode,
        cell::{Cell, Flags},
    },
    vte::ansi::{Color, NamedColor, Processor},
};
use gpui::{
    FontStyle, FontWeight, HighlightStyle, KeyDownEvent, StrikethroughStyle, UnderlineStyle, px,
    rgb,
};
use xqcode_proto::{AgentState, Osc7577Resume, OscEvent, OscStreamParser};

use crate::theme::{
    CursorStyle, TerminalPreferences, TerminalTheme, find_terminal_theme, xterm_256_color,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledTerminalSpan {
    pub text: String,
    pub fg: u32,         // 0xRRGGBB
    pub bg: Option<u32>, // None = transparent / default terminal bg
    pub bold: bool,
    pub italic: bool,
    pub underline: bool,
    pub dim: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledTerminalLine {
    pub spans: Vec<StyledTerminalSpan>,
    pub is_cursor_row: bool,
    pub cursor_col: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TerminalSize {
    pub cols: usize,
    pub rows: usize,
}

impl Dimensions for TerminalSize {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

#[derive(Debug, Clone)]
pub struct StyledTerminalRow {
    pub text: String,
    pub highlights: Vec<(Range<usize>, HighlightStyle)>,
    pub has_cursor: bool,
    pub cursor_col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct TermCellPos {
    pub row: usize,
    pub col: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TermSelection {
    pub anchor: TermCellPos,
    pub focus: TermCellPos,
    pub dragging: bool,
}

impl TermSelection {
    pub fn ordered(self) -> (TermCellPos, TermCellPos) {
        if self.anchor <= self.focus {
            (self.anchor, self.focus)
        } else {
            (self.focus, self.anchor)
        }
    }

    pub fn contains(self, row: usize, col: usize) -> bool {
        let (start, end) = self.ordered();
        let pos = TermCellPos { row, col };
        pos >= start && pos <= end
    }
}

const MAX_PENDING_PTY_WRITES: usize = 64;

#[derive(Clone, Default)]
struct PtyWriteCollector {
    queue: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl PtyWriteCollector {
    fn push(&self, bytes: Vec<u8>) {
        if let Ok(mut q) = self.queue.lock() {
            if q.len() >= MAX_PENDING_PTY_WRITES {
                q.remove(0);
            }
            q.push(bytes);
        }
    }

    fn take_all(&self) -> Vec<Vec<u8>> {
        self.queue
            .lock()
            .map(|mut q| std::mem::take(&mut *q))
            .unwrap_or_default()
    }
}

impl EventListener for PtyWriteCollector {
    fn send_event(&self, event: TermEvent) {
        if let TermEvent::PtyWrite(text) = event {
            self.push(text.into_bytes());
        }
    }
}

#[derive(Debug, Default)]
enum ModifyOtherKeysState {
    #[default]
    Ground,
    Esc,
    Csi {
        private: Option<u8>,
        buf: [u8; 32],
        len: usize,
        overflow: bool,
    },
}

/// Tracks xterm `modifyOtherKeys` (`CSI > 4 ; {0|1|2} m`, `CSI > 4 m`, `CSI ? 4 m`)
/// because `alacritty_terminal`'s VTE parser ignores these sequences.
#[derive(Debug, Default)]
struct ModifyOtherKeysParser {
    state: ModifyOtherKeysState,
    mode: u8,
}

impl ModifyOtherKeysParser {
    fn feed(&mut self, bytes: &[u8], pty_writes: &PtyWriteCollector) {
        for &b in bytes {
            match self.state {
                ModifyOtherKeysState::Ground => {
                    if b == 0x1b {
                        self.state = ModifyOtherKeysState::Esc;
                    }
                }
                ModifyOtherKeysState::Esc => match b {
                    b'[' => {
                        self.state = ModifyOtherKeysState::Csi {
                            private: None,
                            buf: [0; 32],
                            len: 0,
                            overflow: false,
                        };
                    }
                    b'c' => {
                        // RIS (hard reset) resets modifyOtherKeys.
                        self.mode = 0;
                        self.state = ModifyOtherKeysState::Ground;
                    }
                    0x1b => {
                        self.state = ModifyOtherKeysState::Esc;
                    }
                    _ => {
                        self.state = ModifyOtherKeysState::Ground;
                    }
                },
                ModifyOtherKeysState::Csi {
                    ref mut private,
                    ref mut buf,
                    ref mut len,
                    ref mut overflow,
                } => match b {
                    0x1b => {
                        self.state = ModifyOtherKeysState::Esc;
                    }
                    0x18 | 0x1a => {
                        self.state = ModifyOtherKeysState::Ground;
                    }
                    b'>' | b'?' if private.is_none() && *len == 0 && !*overflow => {
                        *private = Some(b);
                    }
                    b'0'..=b'9' | b';' => {
                        if *len < buf.len() {
                            buf[*len] = b;
                            *len += 1;
                        } else {
                            *overflow = true;
                        }
                    }
                    0x40..=0x7e => {
                        if b == b'm' && !*overflow {
                            let priv_marker = *private;
                            let params = &buf[..*len];
                            match (priv_marker, params) {
                                (Some(b'>'), b"4") | (Some(b'>'), b"4;0") => {
                                    self.mode = 0;
                                }
                                (Some(b'>'), b"4;1") => {
                                    self.mode = 1;
                                }
                                (Some(b'>'), b"4;2") => {
                                    self.mode = 2;
                                }
                                (Some(b'?'), b"4") => {
                                    pty_writes.push(format!("\x1b[>4;{}m", self.mode).into_bytes());
                                }
                                _ => {}
                            }
                        }
                        self.state = ModifyOtherKeysState::Ground;
                    }
                    0x20..=0x3f => {
                        *overflow = true;
                    }
                    _ => {
                        self.state = ModifyOtherKeysState::Ground;
                    }
                },
            }
        }
    }
}

#[derive(Debug, Clone, Copy, Default)]
struct KeyEncodingMode {
    app_cursor: bool,
    kitty_disambiguate: bool,
    kitty_report_all: bool,
    modify_other_keys: u8,
}

fn kitty_modifier_param(mods: gpui::Modifiers) -> u8 {
    let mut mask = 0u8;
    if mods.shift {
        mask |= 1;
    }
    if mods.alt {
        mask |= 2;
    }
    if mods.control {
        mask |= 4;
    }
    if mods.platform {
        mask |= 8;
    }
    mask + 1
}

pub struct TerminalPaneState {
    term: Term<PtyWriteCollector>,
    processor: Processor,
    pty_writes: PtyWriteCollector,
    modify_other_keys: ModifyOtherKeysParser,
    cols: u16,
    rows: u16,
    osc_parser: OscStreamParser,
    osc_status: AgentState,
    osc_cwd: Option<String>,
    osc_resume: Option<Osc7577Resume>,
    osc_title: Option<String>,
    raw_bytes_fed: usize,
    selection: Option<TermSelection>,
}

impl TerminalPaneState {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let size = TerminalSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let pty_writes = PtyWriteCollector::default();
        let config = Config {
            kitty_keyboard: true,
            ..Config::default()
        };
        let term = Term::new(config, &size, pty_writes.clone());
        Self {
            term,
            processor: Processor::new(),
            pty_writes,
            modify_other_keys: ModifyOtherKeysParser::default(),
            cols,
            rows,
            osc_parser: OscStreamParser::new(),
            osc_status: AgentState::Idle,
            osc_cwd: None,
            osc_resume: None,
            osc_title: None,
            raw_bytes_fed: 0,
            selection: None,
        }
    }

    pub fn cols(&self) -> u16 {
        self.cols
    }

    pub fn rows(&self) -> u16 {
        self.rows
    }

    pub fn osc_status(&self) -> &AgentState {
        &self.osc_status
    }

    pub fn set_osc_status(&mut self, status: AgentState) {
        self.osc_status = status;
    }

    pub fn osc_cwd(&self) -> Option<&str> {
        self.osc_cwd.as_deref()
    }

    pub fn osc_resume(&self) -> Option<&Osc7577Resume> {
        self.osc_resume.as_ref()
    }

    pub fn osc_title(&self) -> Option<&str> {
        self.osc_title.as_deref()
    }

    pub fn raw_bytes_fed(&self) -> usize {
        self.raw_bytes_fed
    }

    pub fn cursor_position(&self) -> (usize, usize) {
        let point = self.term.grid().cursor.point;
        (point.line.0.max(0) as usize, point.column.0)
    }

    pub fn scrollback_offset(&self) -> usize {
        self.term.grid().display_offset()
    }

    pub fn reset_scroll(&mut self) {
        self.term.scroll_display(Scroll::Bottom);
    }

    pub fn is_app_cursor_mode(&self) -> bool {
        self.term.mode().contains(TermMode::APP_CURSOR)
    }

    pub fn is_kitty_keyboard_disambiguate(&self) -> bool {
        self.term.mode().contains(TermMode::DISAMBIGUATE_ESC_CODES)
    }

    pub fn is_kitty_keyboard_report_all(&self) -> bool {
        self.term.mode().contains(TermMode::REPORT_ALL_KEYS_AS_ESC)
    }

    pub fn modify_other_keys_mode(&self) -> u8 {
        self.modify_other_keys.mode
    }

    pub fn take_pty_writes(&self) -> Vec<Vec<u8>> {
        self.pty_writes.take_all()
    }

    pub fn is_bracketed_paste(&self) -> bool {
        self.term.mode().contains(TermMode::BRACKETED_PASTE)
    }

    pub fn is_mouse_reporting_active(&self) -> bool {
        self.term.mode().intersects(TermMode::MOUSE_MODE)
    }

    pub fn wants_mouse_motion(&self) -> bool {
        self.term
            .mode()
            .intersects(TermMode::MOUSE_DRAG | TermMode::MOUSE_MOTION)
    }

    /// Encodes a terminal mouse event using SGR 1006 (`\x1b[<b;col;rowM`/`m`) when SGR mode
    /// is enabled (or by default for modern TUIs), falling back to X10 encoding if needed.
    pub fn encode_mouse_event(
        &self,
        button: u8,
        col: usize,
        row: usize,
        pressed: bool,
        motion: bool,
    ) -> Vec<u8> {
        let col1 = col.saturating_add(1).min(usize::from(self.cols.max(1)));
        let row1 = row.saturating_add(1).min(usize::from(self.rows.max(1)));
        let cb = if motion { button | 32 } else { button };
        if self.term.mode().contains(TermMode::SGR_MOUSE) || col1 > 223 || row1 > 223 {
            let suffix = if pressed || motion { 'M' } else { 'm' };
            format!("\x1b[<{cb};{col1};{row1}{suffix}").into_bytes()
        } else {
            let b = if pressed || motion { cb } else { 3 };
            vec![
                0x1b,
                b'[',
                b'M',
                b.saturating_add(32),
                (col1 as u8).saturating_add(32),
                (row1 as u8).saturating_add(32),
            ]
        }
    }

    pub fn selection(&self) -> Option<TermSelection> {
        self.selection
    }

    pub fn has_selection(&self) -> bool {
        self.selection.is_some()
    }

    fn clamp_cell(&self, pos: TermCellPos) -> TermCellPos {
        let max_row = self.term.grid().screen_lines().saturating_sub(1);
        let max_col = self.term.grid().columns().saturating_sub(1);
        TermCellPos {
            row: pos.row.min(max_row),
            col: pos.col.min(max_col),
        }
    }

    pub fn start_selection(&mut self, pos: TermCellPos) {
        let clamped = self.clamp_cell(pos);
        self.selection = Some(TermSelection {
            anchor: clamped,
            focus: clamped,
            dragging: true,
        });
    }

    pub fn update_selection(&mut self, pos: TermCellPos) {
        let clamped = self.clamp_cell(pos);
        if let Some(sel) = &mut self.selection
            && sel.dragging
        {
            sel.focus = clamped;
        }
    }

    pub fn finish_selection(&mut self) {
        if let Some(sel) = &mut self.selection {
            sel.dragging = false;
            if sel.anchor == sel.focus {
                // Single click without drag clears the selection cleanly.
                self.selection = None;
            }
        }
    }

    pub fn clear_selection(&mut self) {
        self.selection = None;
    }

    pub fn select_line(&mut self, row: usize) {
        let max_row = self.term.grid().screen_lines().saturating_sub(1);
        let max_col = self.term.grid().columns().saturating_sub(1);
        let r = row.min(max_row);
        self.selection = Some(TermSelection {
            anchor: TermCellPos { row: r, col: 0 },
            focus: TermCellPos {
                row: r,
                col: max_col,
            },
            dragging: false,
        });
    }

    pub fn select_word_at(&mut self, pos: TermCellPos) {
        let clamped = self.clamp_cell(pos);
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let columns = grid.columns();
        let line = Line((clamped.row as i32) - display_offset);
        let grid_row = &grid[line];

        let is_word_char = |ch: char| {
            ch.is_alphanumeric()
                || matches!(ch, '_' | '-' | '.' | '/' | ':' | '~' | '@' | '+' | '=')
        };
        let target_ch = grid_row[Column(clamped.col)].c;
        if target_ch == ' ' {
            self.select_line(clamped.row);
            return;
        }

        let mut start = clamped.col;
        while start > 0 && is_word_char(grid_row[Column(start - 1)].c) {
            start -= 1;
        }
        let mut end = clamped.col;
        while end + 1 < columns && is_word_char(grid_row[Column(end + 1)].c) {
            end += 1;
        }

        self.selection = Some(TermSelection {
            anchor: TermCellPos {
                row: clamped.row,
                col: start,
            },
            focus: TermCellPos {
                row: clamped.row,
                col: end,
            },
            dragging: false,
        });
    }

    pub fn select_all(&mut self) {
        let lines = self.visible_lines();
        let last_non_empty = lines
            .iter()
            .rposition(|l| !l.trim().is_empty())
            .unwrap_or(0);
        let max_col = self.term.grid().columns().saturating_sub(1);
        self.selection = Some(TermSelection {
            anchor: TermCellPos { row: 0, col: 0 },
            focus: TermCellPos {
                row: last_non_empty,
                col: max_col,
            },
            dragging: false,
        });
    }

    /// Extracts the currently selected text across one or multiple visible terminal rows.
    pub fn selected_text(&self) -> Option<String> {
        let sel = self.selection?;
        let (start, end) = sel.ordered();
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let screen_lines = grid.screen_lines();
        let columns = grid.columns();

        let mut out_lines = Vec::new();
        for row_idx in start.row..=end.row.min(screen_lines.saturating_sub(1)) {
            let line = Line((row_idx as i32) - display_offset);
            let grid_row = &grid[line];
            let col_start = if row_idx == start.row { start.col } else { 0 };
            let col_end = if row_idx == end.row {
                end.col.min(columns.saturating_sub(1))
            } else {
                columns.saturating_sub(1)
            };

            let mut row_text = String::new();
            for col_idx in col_start..=col_end {
                let cell = &grid_row[Column(col_idx)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                row_text.push(cell.c);
                if let Some(extra) = cell.zerowidth() {
                    for &ch in extra {
                        row_text.push(ch);
                    }
                }
            }
            out_lines.push(row_text.trim_end_matches(' ').to_string());
        }

        let joined = out_lines.join("\n");
        if joined.is_empty() {
            None
        } else {
            Some(joined)
        }
    }

    pub fn encode_paste(&self, text: &str) -> Vec<u8> {
        if self.is_bracketed_paste() {
            let sanitized = text.replace("\x1b[201~", "");
            let mut out = Vec::with_capacity(sanitized.len() + 12);
            out.extend_from_slice(b"\x1b[200~");
            out.extend_from_slice(sanitized.as_bytes());
            out.extend_from_slice(b"\x1b[201~");
            out
        } else {
            text.as_bytes().to_vec()
        }
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        let cols = cols.max(2);
        let rows = rows.max(1);
        if self.cols == cols && self.rows == rows {
            return;
        }
        self.cols = cols;
        self.rows = rows;
        self.term.resize(TerminalSize {
            cols: cols as usize,
            rows: rows as usize,
        });
    }

    pub fn scroll_display(&mut self, delta_lines: i32) {
        self.term.scroll_display(Scroll::Delta(delta_lines));
    }

    pub fn feed_bytes(&mut self, bytes: &[u8]) -> Vec<OscEvent> {
        self.raw_bytes_fed = self.raw_bytes_fed.saturating_add(bytes.len());
        let events = self.osc_parser.feed(bytes);
        for ev in &events {
            match ev {
                OscEvent::ProgramStatus(state) => {
                    self.osc_status = state.clone();
                }
                OscEvent::CwdChanged(cwd) => {
                    self.osc_cwd = Some(cwd.clone());
                }
                OscEvent::ProgramResume(resume) => {
                    self.osc_resume = Some(resume.clone());
                }
                OscEvent::TitleChanged(title) => {
                    self.osc_title = Some(title.clone());
                }
            }
        }
        self.modify_other_keys.feed(bytes, &self.pty_writes);
        self.processor.advance(&mut self.term, bytes);
        events
    }

    pub fn visible_lines(&self) -> Vec<String> {
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let screen_lines = grid.screen_lines();
        let columns = grid.columns();
        let mut lines = Vec::with_capacity(screen_lines);

        for row_idx in 0..screen_lines {
            let line = Line((row_idx as i32) - display_offset);
            let grid_row = &grid[line];
            let mut row_text = String::with_capacity(columns);

            for col_idx in 0..columns {
                let cell = &grid_row[Column(col_idx)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                row_text.push(cell.c);
                if let Some(extra) = cell.zerowidth() {
                    for &ch in extra {
                        row_text.push(ch);
                    }
                }
            }

            lines.push(row_text.trim_end_matches(' ').to_string());
        }

        lines
    }

    pub fn visible_styled_rows(
        &self,
        theme: &TerminalTheme,
        prefs: &TerminalPreferences,
    ) -> Vec<StyledTerminalRow> {
        let grid = self.term.grid();
        let display_offset = grid.display_offset();
        let display_offset_i32 = display_offset as i32;
        let screen_lines = grid.screen_lines();
        let columns = grid.columns();
        let cursor_point = grid.cursor.point;
        let cursor_row = cursor_point.line.0.max(0) as usize;
        let cursor_col = cursor_point.column.0.min(columns.saturating_sub(1));
        let default_style = HighlightStyle::default();

        let mut rows = Vec::with_capacity(screen_lines);
        let mut row_cells: Vec<(usize, HighlightStyle)> = Vec::with_capacity(columns);

        for row_idx in 0..screen_lines {
            let line = Line((row_idx as i32) - display_offset_i32);
            let grid_row = &grid[line];
            let has_cursor = display_offset == 0 && row_idx == cursor_row;

            row_cells.clear();
            let mut last_kept: Option<usize> = None;

            for col_idx in 0..columns {
                let cell = &grid_row[Column(col_idx)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }
                let is_cursor = has_cursor && col_idx == cursor_col;
                let is_selected = self
                    .selection
                    .is_some_and(|sel| sel.contains(row_idx, col_idx));
                let mut style = cell_highlight_style(cell, theme, prefs, is_cursor);
                if is_selected {
                    style.background_color = Some(rgb(theme.selection_bg).into());
                }
                let is_default_empty_space = cell.c == ' '
                    && cell.zerowidth().is_none_or(<[char]>::is_empty)
                    && !is_cursor
                    && !is_selected
                    && style == default_style;
                let keep =
                    !is_default_empty_space || is_selected || (has_cursor && col_idx <= cursor_col);
                let idx = row_cells.len();
                if keep {
                    last_kept = Some(idx);
                }
                row_cells.push((col_idx, style));
            }

            let keep_count = last_kept.map_or(0, |idx| idx + 1);
            let mut text = String::with_capacity(keep_count.max(1));
            let mut highlights: Vec<(Range<usize>, HighlightStyle)> = Vec::new();

            for &(col_idx, style) in &row_cells[..keep_count] {
                let start = text.len();
                let cell = &grid_row[Column(col_idx)];
                text.push(cell.c);
                if let Some(extra) = cell.zerowidth() {
                    for &ch in extra {
                        text.push(ch);
                    }
                }
                let end = text.len();

                if style != default_style && start < end {
                    if let Some((last_range, last_style)) = highlights.last_mut()
                        && last_range.end == start
                        && *last_style == style
                    {
                        last_range.end = end;
                    } else {
                        highlights.push((start..end, style));
                    }
                }
            }

            if text.is_empty() {
                text.push(' ');
            }

            rows.push(StyledTerminalRow {
                text,
                highlights,
                has_cursor,
                cursor_col: if has_cursor { cursor_col } else { 0 },
            });
        }

        rows
    }

    pub fn visible_styled_lines(&self) -> Vec<StyledTerminalLine> {
        self.visible_styled_lines_for_theme(find_terminal_theme("midnight"), true)
    }

    pub fn visible_styled_lines_for_theme(
        &self,
        theme: &TerminalTheme,
        bold_as_bright: bool,
    ) -> Vec<StyledTerminalLine> {
        let grid = self.term.grid();
        let display_offset = grid.display_offset() as i32;
        let screen_lines = grid.screen_lines();
        let columns = grid.columns();
        let show_cursor = self.term.mode().contains(TermMode::SHOW_CURSOR);
        let cursor_point = grid.cursor.point;
        let cursor_screen_row = cursor_point.line.0 + display_offset;

        let mut lines = Vec::with_capacity(screen_lines);

        for row_idx in 0..screen_lines {
            let line = Line((row_idx as i32) - display_offset);
            let grid_row = &grid[line];
            let is_cursor_row =
                show_cursor && cursor_screen_row >= 0 && (cursor_screen_row as usize) == row_idx;
            let cursor_col = is_cursor_row.then_some(cursor_point.column.0);

            let mut spans: Vec<StyledTerminalSpan> = Vec::new();

            for col_idx in 0..columns {
                let cell = &grid_row[Column(col_idx)];
                if cell
                    .flags
                    .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
                {
                    continue;
                }

                let style = resolve_cell_style_for_theme(
                    cell.fg,
                    cell.bg,
                    cell.flags,
                    theme,
                    bold_as_bright,
                );
                let ch = if cell.flags.contains(Flags::HIDDEN) {
                    ' '
                } else {
                    cell.c
                };

                let merge_prev = spans.last().is_some_and(|prev| {
                    prev.fg == style.fg
                        && prev.bg == style.bg
                        && prev.bold == style.bold
                        && prev.italic == style.italic
                        && prev.underline == style.underline
                        && prev.dim == style.dim
                });

                if merge_prev {
                    let prev = spans.last_mut().expect("checked above");
                    prev.text.push(ch);
                    if !cell.flags.contains(Flags::HIDDEN)
                        && let Some(extra) = cell.zerowidth()
                    {
                        for &zw in extra {
                            prev.text.push(zw);
                        }
                    }
                } else {
                    let mut text = String::new();
                    text.push(ch);
                    if !cell.flags.contains(Flags::HIDDEN)
                        && let Some(extra) = cell.zerowidth()
                    {
                        for &zw in extra {
                            text.push(zw);
                        }
                    }
                    spans.push(StyledTerminalSpan {
                        text,
                        fg: style.fg,
                        bg: style.bg,
                        bold: style.bold,
                        italic: style.italic,
                        underline: style.underline,
                        dim: style.dim,
                    });
                }
            }

            // Trim trailing unstyled default-background whitespace for lean rendering.
            while let Some(last) = spans.last_mut() {
                if last.bg.is_none() && !last.underline {
                    let trimmed_len = last.text.trim_end_matches(' ').len();
                    last.text.truncate(trimmed_len);
                    if last.text.is_empty() {
                        spans.pop();
                        continue;
                    }
                }
                break;
            }

            lines.push(StyledTerminalLine {
                spans,
                is_cursor_row,
                cursor_col,
            });
        }

        lines
    }

    pub fn encode_key_event(ev: &KeyDownEvent) -> Option<Vec<u8>> {
        encode_key_event_impl(ev, KeyEncodingMode::default())
    }

    pub fn encode_key_event_for_term(&self, ev: &KeyDownEvent) -> Option<Vec<u8>> {
        encode_key_event_impl(
            ev,
            KeyEncodingMode {
                app_cursor: self.is_app_cursor_mode(),
                kitty_disambiguate: self.is_kitty_keyboard_disambiguate(),
                kitty_report_all: self.is_kitty_keyboard_report_all(),
                modify_other_keys: self.modify_other_keys_mode(),
            },
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CellStyle {
    fg: u32,
    bg: Option<u32>,
    bold: bool,
    italic: bool,
    underline: bool,
    dim: bool,
}

fn resolve_cell_style_for_theme(
    fg_color: Color,
    bg_color: Color,
    flags: Flags,
    theme: &TerminalTheme,
    bold_as_bright: bool,
) -> CellStyle {
    let inverse = flags.contains(Flags::INVERSE);
    let bold = flags.contains(Flags::BOLD);
    let italic = flags.contains(Flags::ITALIC);
    let underline = flags.intersects(Flags::ALL_UNDERLINES);

    let (resolved_fg, fg_named_dim) =
        resolve_cell_color(fg_color, theme, bold_as_bright, true, bold);
    let bg_is_default = matches!(bg_color, Color::Named(NamedColor::Background));
    let (resolved_bg, _) = resolve_cell_color(bg_color, theme, false, false, false);
    let dim = flags.contains(Flags::DIM) || fg_named_dim;

    let (fg, bg) = if inverse {
        (resolved_bg, Some(resolved_fg))
    } else {
        (
            resolved_fg,
            if bg_is_default {
                None
            } else {
                Some(resolved_bg)
            },
        )
    };

    CellStyle {
        fg,
        bg,
        bold,
        italic,
        underline,
        dim,
    }
}

fn encode_key_event_impl(ev: &KeyDownEvent, mode: KeyEncodingMode) -> Option<Vec<u8>> {
    let app_cursor = mode.app_cursor;
    let ks = &ev.keystroke;
    let mods = ks.modifiers;

    // Reserve platform/command shortcuts (e.g. Cmd+K, Cmd+Q) for the desktop shell.
    if mods.platform {
        return None;
    }

    let key_lower = ks.key.to_ascii_lowercase();

    // Let desktop shell handle Shift+PageUp / Shift+PageDown for local scrollback.
    if mods.shift && matches!(key_lower.as_str(), "pageup" | "pagedown") {
        return None;
    }

    // Special non-character keys first so simulated key_char ("\n", "\t") cannot override.
    match key_lower.as_str() {
        "enter" | "return" => {
            let mod_param = kitty_modifier_param(mods);
            if mode.kitty_disambiguate || mode.kitty_report_all {
                if mod_param > 1 {
                    return Some(format!("\x1b[13;{mod_param}u").into_bytes());
                }
                if mode.kitty_report_all {
                    return Some(b"\x1b[13u".to_vec());
                }
                return Some(vec![b'\r']);
            }
            if mode.modify_other_keys > 0 && mod_param > 1 {
                return Some(format!("\x1b[27;{mod_param};13~").into_bytes());
            }
            // In legacy mode, ESC+CR inserts a newline in zsh (`self-insert-unmeta`)
            // and is accepted as a newline by Claude Code, Codex, and Gemini CLI.
            if mods.shift || mods.alt {
                return Some(b"\x1b\r".to_vec());
            }
            return Some(vec![b'\r']);
        }
        "backspace" => return Some(vec![0x7f]),
        "tab" => {
            return Some(if mods.shift {
                b"\x1b[Z".to_vec()
            } else {
                vec![b'\t']
            });
        }
        "escape" | "esc" => return Some(vec![0x1b]),
        "up" => {
            return Some(if app_cursor {
                b"\x1bOA".to_vec()
            } else {
                b"\x1b[A".to_vec()
            });
        }
        "down" => {
            return Some(if app_cursor {
                b"\x1bOB".to_vec()
            } else {
                b"\x1b[B".to_vec()
            });
        }
        "right" => {
            return Some(if app_cursor {
                b"\x1bOC".to_vec()
            } else {
                b"\x1b[C".to_vec()
            });
        }
        "left" => {
            return Some(if app_cursor {
                b"\x1bOD".to_vec()
            } else {
                b"\x1b[D".to_vec()
            });
        }
        "home" => {
            return Some(if app_cursor {
                b"\x1bOH".to_vec()
            } else {
                b"\x1b[H".to_vec()
            });
        }
        "end" => {
            return Some(if app_cursor {
                b"\x1bOF".to_vec()
            } else {
                b"\x1b[F".to_vec()
            });
        }
        "delete" => return Some(b"\x1b[3~".to_vec()),
        "pageup" => return Some(b"\x1b[5~".to_vec()),
        "pagedown" => return Some(b"\x1b[6~".to_vec()),
        "insert" => return Some(b"\x1b[2~".to_vec()),
        "f1" => return Some(b"\x1bOP".to_vec()),
        "f2" => return Some(b"\x1bOQ".to_vec()),
        "f3" => return Some(b"\x1bOR".to_vec()),
        "f4" => return Some(b"\x1bOS".to_vec()),
        "f5" => return Some(b"\x1b[15~".to_vec()),
        "f6" => return Some(b"\x1b[17~".to_vec()),
        "f7" => return Some(b"\x1b[18~".to_vec()),
        "f8" => return Some(b"\x1b[19~".to_vec()),
        "f9" => return Some(b"\x1b[20~".to_vec()),
        "f10" => return Some(b"\x1b[21~".to_vec()),
        "f11" => return Some(b"\x1b[23~".to_vec()),
        "f12" => return Some(b"\x1b[24~".to_vec()),
        _ => {}
    }

    if mods.control {
        if key_lower == "space" {
            return Some(vec![0x00]);
        }
        if key_lower.len() == 1 {
            let b = key_lower.as_bytes()[0];
            if b.is_ascii_lowercase() {
                let ctrl_byte = b - b'a' + 1;
                return Some(if mods.alt {
                    vec![0x1b, ctrl_byte]
                } else {
                    vec![ctrl_byte]
                });
            }
            let mapped = match b {
                b'[' => Some(0x1b),
                b'\\' => Some(0x1c),
                b']' => Some(0x1d),
                b'^' => Some(0x1e),
                b'_' => Some(0x1f),
                b'@' => Some(0x00),
                _ => None,
            };
            if let Some(code) = mapped {
                return Some(vec![code]);
            }
        }
        return None;
    }

    if key_lower == "space" {
        return Some(if mods.alt {
            vec![0x1b, b' ']
        } else {
            vec![b' ']
        });
    }

    if let Some(ch) = ks.key_char.as_deref().filter(|s| !s.is_empty()) {
        let mut bytes = Vec::with_capacity(ch.len() + 1);
        if mods.alt {
            bytes.push(0x1b);
        }
        bytes.extend_from_slice(ch.as_bytes());
        return Some(bytes);
    }

    if ks.key.chars().count() == 1 {
        let mut ch_str = ks.key.clone();
        if mods.shift {
            ch_str = ch_str.to_uppercase();
        }
        let mut bytes = Vec::with_capacity(ch_str.len() + 1);
        if mods.alt {
            bytes.push(0x1b);
        }
        bytes.extend_from_slice(ch_str.as_bytes());
        return Some(bytes);
    }

    None
}

fn resolve_cell_color(
    color: Color,
    theme: &TerminalTheme,
    bold_as_bright: bool,
    is_fg: bool,
    is_bold: bool,
) -> (u32, bool) {
    let promote = is_fg && is_bold && bold_as_bright;
    match color {
        Color::Named(named) => match named {
            NamedColor::Black => (theme.ansi[if promote { 8 } else { 0 }], false),
            NamedColor::Red => (theme.ansi[if promote { 9 } else { 1 }], false),
            NamedColor::Green => (theme.ansi[if promote { 10 } else { 2 }], false),
            NamedColor::Yellow => (theme.ansi[if promote { 11 } else { 3 }], false),
            NamedColor::Blue => (theme.ansi[if promote { 12 } else { 4 }], false),
            NamedColor::Magenta => (theme.ansi[if promote { 13 } else { 5 }], false),
            NamedColor::Cyan => (theme.ansi[if promote { 14 } else { 6 }], false),
            NamedColor::White => (theme.ansi[if promote { 15 } else { 7 }], false),
            NamedColor::BrightBlack => (theme.ansi[8], false),
            NamedColor::BrightRed => (theme.ansi[9], false),
            NamedColor::BrightGreen => (theme.ansi[10], false),
            NamedColor::BrightYellow => (theme.ansi[11], false),
            NamedColor::BrightBlue => (theme.ansi[12], false),
            NamedColor::BrightMagenta => (theme.ansi[13], false),
            NamedColor::BrightCyan => (theme.ansi[14], false),
            NamedColor::BrightWhite => (theme.ansi[15], false),
            NamedColor::DimBlack => (theme.ansi[0], true),
            NamedColor::DimRed => (theme.ansi[1], true),
            NamedColor::DimGreen => (theme.ansi[2], true),
            NamedColor::DimYellow => (theme.ansi[3], true),
            NamedColor::DimBlue => (theme.ansi[4], true),
            NamedColor::DimMagenta => (theme.ansi[5], true),
            NamedColor::DimCyan => (theme.ansi[6], true),
            NamedColor::DimWhite => (theme.ansi[7], true),
            NamedColor::Foreground | NamedColor::BrightForeground => (theme.fg, false),
            NamedColor::DimForeground => (theme.fg, true),
            NamedColor::Background => (theme.bg, false),
            NamedColor::Cursor => (theme.cursor, false),
        },
        Color::Indexed(idx) => {
            let resolved_idx = if promote && idx < 8 { idx + 8 } else { idx };
            (xterm_256_color(resolved_idx, theme), false)
        }
        Color::Spec(rgb_val) => (
            (u32::from(rgb_val.r) << 16) | (u32::from(rgb_val.g) << 8) | u32::from(rgb_val.b),
            false,
        ),
    }
}

fn cell_highlight_style(
    cell: &Cell,
    theme: &TerminalTheme,
    prefs: &TerminalPreferences,
    is_cursor: bool,
) -> HighlightStyle {
    let flags = cell.flags;
    let is_bold = flags.contains(Flags::BOLD);
    let is_inverse = flags.contains(Flags::INVERSE);
    let is_hidden = flags.contains(Flags::HIDDEN);

    let (mut fg_rgb, fg_named_dim) =
        resolve_cell_color(cell.fg, theme, prefs.bold_as_bright, true, is_bold);
    let (mut bg_rgb, _) = resolve_cell_color(cell.bg, theme, false, false, false);

    let mut fg_is_default = matches!(cell.fg, Color::Named(NamedColor::Foreground));
    let mut bg_is_default = matches!(cell.bg, Color::Named(NamedColor::Background));

    if is_inverse {
        std::mem::swap(&mut fg_rgb, &mut bg_rgb);
        fg_is_default = false;
        bg_is_default = false;
    }

    if is_hidden {
        fg_rgb = bg_rgb;
        fg_is_default = false;
    }

    let mut style = HighlightStyle {
        color: (!fg_is_default).then(|| rgb(fg_rgb).into()),
        background_color: (!bg_is_default).then(|| rgb(bg_rgb).into()),
        font_weight: is_bold.then_some(FontWeight::BOLD),
        font_style: flags.contains(Flags::ITALIC).then_some(FontStyle::Italic),
        underline: flags
            .intersects(Flags::ALL_UNDERLINES)
            .then(|| UnderlineStyle {
                thickness: px(1.0),
                color: Some(rgb(fg_rgb).into()),
                wavy: flags.contains(Flags::UNDERCURL),
            }),
        strikethrough: flags
            .contains(Flags::STRIKEOUT)
            .then(|| StrikethroughStyle {
                thickness: px(1.0),
                color: Some(rgb(fg_rgb).into()),
            }),
        fade_out: (flags.contains(Flags::DIM) || fg_named_dim).then_some(0.45),
    };

    if is_cursor {
        match prefs.cursor_style {
            CursorStyle::Block => {
                style.background_color = Some(rgb(theme.cursor).into());
                style.color = Some(rgb(theme.bg).into());
            }
            CursorStyle::Underline => {
                style.underline = Some(UnderlineStyle {
                    thickness: px(2.0),
                    color: Some(rgb(theme.cursor).into()),
                    wavy: false,
                });
            }
            CursorStyle::Bar => {
                style.background_color = Some(rgb(theme.cursor).into());
                style.color = Some(rgb(theme.bg).into());
                style.fade_out = None;
            }
        }
    }

    style
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Hsla, Keystroke, Modifiers};
    use xqcode_proto::BlockedKind;

    use crate::theme::find_terminal_theme;

    fn make_key_event(key: &str, key_char: Option<&str>, modifiers: Modifiers) -> KeyDownEvent {
        KeyDownEvent {
            keystroke: Keystroke {
                modifiers,
                key: key.to_string(),
                key_char: key_char.map(ToString::to_string),
            },
            is_held: false,
            prefer_character_input: false,
        }
    }

    fn assert_valid_highlight_ranges(row: &StyledTerminalRow) {
        let mut prev_end = 0;
        for (range, _) in &row.highlights {
            assert!(range.start < range.end, "empty highlight range: {range:?}");
            assert!(
                range.start >= prev_end,
                "overlapping or unsorted highlight range: prev_end={prev_end}, range={range:?}"
            );
            assert!(
                range.end <= row.text.len(),
                "highlight range out of bounds: {range:?} for len {}",
                row.text.len()
            );
            assert!(
                row.text.is_char_boundary(range.start),
                "range.start {} is not a UTF-8 char boundary in {:?}",
                range.start,
                row.text
            );
            assert!(
                row.text.is_char_boundary(range.end),
                "range.end {} is not a UTF-8 char boundary in {:?}",
                range.end,
                row.text
            );
            prev_end = range.end;
        }
    }

    #[test]
    fn feeds_vt_bytes_ansi_and_osc_7501_into_live_grid() {
        let mut term = TerminalPaneState::new(80, 24);
        let events = term.feed_bytes(
            b"\x1b[32mxqcode\x1b[0m shell ready\r\nline two\x1b]7501;state=working;progress=80;msg=compiling\x07",
        );

        assert_eq!(events.len(), 1);
        assert_eq!(
            term.osc_status(),
            &AgentState::Working {
                progress: Some(80),
                message: Some("compiling".to_string()),
            }
        );

        let lines = term.visible_lines();
        assert_eq!(lines.len(), 24);
        assert_eq!(lines[0], "xqcode shell ready");
        assert_eq!(lines[1], "line two");

        term.feed_bytes(b"\x1b]7501;state=blocked;kind=permission;msg=Confirm?\x1b\\");
        assert_eq!(
            term.osc_status(),
            &AgentState::Blocked {
                kind: BlockedKind::Permission,
                message: Some("Confirm?".to_string()),
                resume_at: None,
            }
        );
    }

    #[test]
    fn parses_osc_0_and_osc_2_title_events() {
        let mut term = TerminalPaneState::new(80, 24);
        assert_eq!(term.osc_title(), None);

        let ev0 = term.feed_bytes(b"\x1b]0;claude: building desktop\x07");
        assert_eq!(
            ev0,
            vec![OscEvent::TitleChanged(
                "claude: building desktop".to_string()
            )]
        );
        assert_eq!(term.osc_title(), Some("claude: building desktop"));

        let ev2 = term.feed_bytes(b"\x1b]2;codex: tests green\x1b\\");
        assert_eq!(
            ev2,
            vec![OscEvent::TitleChanged("codex: tests green".to_string())]
        );
        assert_eq!(term.osc_title(), Some("codex: tests green"));
    }

    #[test]
    fn styled_rows_render_ansi_256_truecolor_bg_inverse_italic_underline_and_cursor() {
        let mut term = TerminalPaneState::new(80, 6);
        let theme = find_terminal_theme("tokyo-night");
        let prefs = TerminalPreferences::default();

        // Line 0: ANSI 16 bold+cyan, 256-color (208), 24-bit TrueColor (12, 200, 99)
        // Line 1: background blue (\x1b[44m), inverse (\x1b[7m), italic+underline (\x1b[3;4m)
        // Line 2: multi-byte UTF-8 (Nerd Font / CJK) + cursor at end
        let payload = concat!(
            "\x1b[1;36mCYAN\x1b[0m ",
            "\x1b[38;5;208mORANGE\x1b[0m ",
            "\x1b[38;2;12;200;99mTRUE\x1b[0m\r\n",
            "\x1b[44mBG  \x1b[0m",
            "\x1b[7mINV\x1b[0m",
            "\x1b[3;4mITUL\x1b[0m\r\n",
            "\x1b[32m\u{e0b0}日本語\x1b[0m ok",
        );
        term.feed_bytes(payload.as_bytes());

        let rows = term.visible_styled_rows(theme, &prefs);
        assert_eq!(rows.len(), 6);
        for row in &rows {
            assert!(!row.text.is_empty());
            assert_valid_highlight_ranges(row);
        }

        // Line 0 checks
        let row0 = &rows[0];
        let cyan_hl = row0
            .highlights
            .iter()
            .find(|(r, _)| &row0.text[r.clone()] == "CYAN")
            .expect("ANSI 16 bold+cyan highlight missing");
        let expected_bright_cyan: Hsla = rgb(theme.ansi[14]).into();
        assert_eq!(cyan_hl.1.color, Some(expected_bright_cyan));
        assert_eq!(cyan_hl.1.font_weight, Some(FontWeight::BOLD));

        let orange_hl = row0
            .highlights
            .iter()
            .find(|(r, _)| &row0.text[r.clone()] == "ORANGE")
            .expect("256-color highlight missing");
        let expected_orange: Hsla = rgb(0xff8700).into();
        assert_eq!(orange_hl.1.color, Some(expected_orange));

        let true_hl = row0
            .highlights
            .iter()
            .find(|(r, _)| &row0.text[r.clone()] == "TRUE")
            .expect("24-bit TrueColor highlight missing");
        let expected_true: Hsla = rgb(0x0cc863).into();
        assert_eq!(true_hl.1.color, Some(expected_true));

        // All three foreground colors are distinct
        assert_ne!(cyan_hl.1.color, orange_hl.1.color);
        assert_ne!(orange_hl.1.color, true_hl.1.color);
        assert_ne!(cyan_hl.1.color, true_hl.1.color);

        // Line 1 checks: background color, inverse video, italic+underline
        let row1 = &rows[1];
        let bg_hl = row1
            .highlights
            .iter()
            .find(|(r, _)| &row1.text[r.clone()] == "BG  ")
            .expect("background color highlight missing");
        let expected_blue: Hsla = rgb(theme.ansi[4]).into();
        assert_eq!(bg_hl.1.background_color, Some(expected_blue));

        let inv_hl = row1
            .highlights
            .iter()
            .find(|(r, _)| &row1.text[r.clone()] == "INV")
            .expect("inverse video highlight missing");
        let expected_inv_fg: Hsla = rgb(theme.bg).into();
        let expected_inv_bg: Hsla = rgb(theme.fg).into();
        assert_eq!(inv_hl.1.color, Some(expected_inv_fg));
        assert_eq!(inv_hl.1.background_color, Some(expected_inv_bg));

        let itul_hl = row1
            .highlights
            .iter()
            .find(|(r, _)| &row1.text[r.clone()] == "ITUL")
            .expect("italic+underline highlight missing");
        assert_eq!(itul_hl.1.font_style, Some(FontStyle::Italic));
        assert!(itul_hl.1.underline.is_some());

        // Line 2 checks: multi-byte UTF-8 and Block cursor
        let row2 = &rows[2];
        assert!(row2.has_cursor);
        let expected_cursor_bg: Hsla = rgb(theme.cursor).into();
        let expected_cursor_fg: Hsla = rgb(theme.bg).into();
        let cursor_hl = row2
            .highlights
            .last()
            .expect("cursor cell highlight missing");
        assert_eq!(cursor_hl.1.background_color, Some(expected_cursor_bg));
        assert_eq!(cursor_hl.1.color, Some(expected_cursor_fg));

        // Verify Underline and Bar cursor styles too
        let mut underline_prefs = prefs.clone();
        underline_prefs.cursor_style = CursorStyle::Underline;
        let underline_rows = term.visible_styled_rows(theme, &underline_prefs);
        let ul_cursor = underline_rows[2]
            .highlights
            .last()
            .expect("underline cursor missing");
        assert_eq!(
            ul_cursor.1.underline,
            Some(UnderlineStyle {
                thickness: px(2.0),
                color: Some(expected_cursor_bg),
                wavy: false,
            })
        );

        let mut bar_prefs = prefs;
        bar_prefs.cursor_style = CursorStyle::Bar;
        let bar_rows = term.visible_styled_rows(theme, &bar_prefs);
        let bar_cursor = bar_rows[2].highlights.last().expect("bar cursor missing");
        assert_eq!(bar_cursor.1.background_color, Some(expected_cursor_bg));
        assert_eq!(bar_cursor.1.color, Some(expected_cursor_fg));
        assert_eq!(bar_cursor.1.fade_out, None);

        // Empty lines preserve row height with a single space
        assert_eq!(rows[4].text, " ");
        assert!(rows[4].highlights.is_empty());
    }

    #[test]
    fn renders_styled_ansi_colors_truecolor_256_and_flags() {
        let mut term = TerminalPaneState::new(80, 10);
        // Green bold, reset + plain, 256-color fg (196 = bright red cube), truecolor fg+bg, inverse
        term.feed_bytes(
            b"\x1b[1;32mOK\x1b[0m \x1b[38;5;196m256\x1b[0m \x1b[38;2;18;52;86;48;2;1;2;3;3;4mTC\x1b[0m \x1b[7;2mINV\x1b[0m",
        );

        let midnight = find_terminal_theme("midnight");
        let styled = term.visible_styled_lines();
        assert_eq!(styled.len(), 10);
        assert!(styled[0].is_cursor_row);
        assert_eq!(styled[0].cursor_col, Some(13));

        let spans = &styled[0].spans;
        assert_eq!(spans[0].text, "OK");
        assert_eq!(spans[0].fg, midnight.ansi[10]);
        assert!(spans[0].bold);
        assert_eq!(spans[0].bg, None);

        assert_eq!(spans[1].text, " ");
        assert_eq!(spans[1].fg, midnight.fg);

        assert_eq!(spans[2].text, "256");
        assert_eq!(spans[2].fg, xterm_256_color(196, midnight));

        assert_eq!(spans[4].text, "TC");
        assert_eq!(spans[4].fg, 0x123456);
        assert_eq!(spans[4].bg, Some(0x010203));
        assert!(spans[4].italic);
        assert!(spans[4].underline);

        assert_eq!(spans[6].text, "INV");
        assert_eq!(spans[6].fg, midnight.bg);
        assert_eq!(spans[6].bg, Some(midnight.fg));
        assert!(spans[6].dim);

        // Verify bold_as_bright=false keeps non-bright ANSI green and theme switching works.
        let non_bright = term.visible_styled_lines_for_theme(midnight, false);
        assert_eq!(non_bright[0].spans[0].fg, midnight.ansi[2]);

        let tokyo = find_terminal_theme("tokyo-night");
        let tokyo_lines = term.visible_styled_lines_for_theme(tokyo, true);
        assert_eq!(tokyo_lines[0].spans[0].fg, tokyo.ansi[10]);
        assert_eq!(tokyo_lines[0].spans[1].fg, tokyo.fg);
    }

    #[test]
    fn supports_app_cursor_bracketed_paste_function_keys_and_scrollback() {
        let mut term = TerminalPaneState::new(40, 4);
        assert!(!term.is_app_cursor_mode());
        assert!(!term.is_bracketed_paste());
        assert_eq!(term.encode_paste("hi"), b"hi");

        // Enable DECCKM (app cursor) and bracketed paste.
        term.feed_bytes(b"\x1b[?1h\x1b[?2004h");
        assert!(term.is_app_cursor_mode());
        assert!(term.is_bracketed_paste());
        assert_eq!(term.encode_paste("hi"), b"\x1b[200~hi\x1b[201~");
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("up", None, Modifiers::none())),
            Some(b"\x1bOA".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("down", None, Modifiers::none())),
            Some(b"\x1bOB".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("f1", None, Modifiers::none())),
            Some(b"\x1bOP".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("f12", None, Modifiers::none())),
            Some(b"\x1b[24~".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("pageup", None, Modifiers::shift())),
            None
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("pagedown", None, Modifiers::shift())),
            None
        );

        // Push scrollback lines and test scrollback_offset + reset_scroll.
        for i in 0..12 {
            term.feed_bytes(format!("line {i}\r\n").as_bytes());
        }
        assert_eq!(term.scrollback_offset(), 0);
        term.scroll_display(3);
        assert_eq!(term.scrollback_offset(), 3);
        term.reset_scroll();
        assert_eq!(term.scrollback_offset(), 0);
    }

    #[test]
    fn encodes_control_navigation_and_printable_keys() {
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event(
                "enter",
                Some("\n"),
                Modifiers::none()
            )),
            Some(vec![b'\r'])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event(
                "backspace",
                None,
                Modifiers::none()
            )),
            Some(vec![0x7f])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("tab", None, Modifiers::none())),
            Some(vec![b'\t'])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("escape", None, Modifiers::none())),
            Some(vec![0x1b])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("up", None, Modifiers::none())),
            Some(b"\x1b[A".to_vec())
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("down", None, Modifiers::none())),
            Some(b"\x1b[B".to_vec())
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("right", None, Modifiers::none())),
            Some(b"\x1b[C".to_vec())
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("left", None, Modifiers::none())),
            Some(b"\x1b[D".to_vec())
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("c", None, Modifiers::control())),
            Some(vec![0x03])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("d", None, Modifiers::control())),
            Some(vec![0x04])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("l", None, Modifiers::control())),
            Some(vec![0x0c])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("a", Some("a"), Modifiers::none())),
            Some(vec![b'a'])
        );
        assert_eq!(
            TerminalPaneState::encode_key_event(&make_key_event("k", None, Modifiers::command())),
            None
        );
    }

    #[test]
    fn resizes_grid_cleanly() {
        let mut term = TerminalPaneState::new(80, 24);
        term.feed_bytes(b"hello");
        term.resize(40, 10);
        assert_eq!(term.cols(), 40);
        assert_eq!(term.rows(), 10);
        assert_eq!(term.visible_lines().len(), 10);
        assert_eq!(term.visible_lines()[0], "hello");
    }

    #[test]
    fn terminal_selection_single_multiline_word_line_and_sgr_mouse() {
        let mut term = TerminalPaneState::new(80, 10);
        term.feed_bytes(b"hello world_foo\r\nsecond line here\r\nthird row");

        // Forward single-line selection.
        term.start_selection(TermCellPos { row: 0, col: 0 });
        term.update_selection(TermCellPos { row: 0, col: 4 });
        term.finish_selection();
        assert_eq!(term.selected_text().as_deref(), Some("hello"));

        // Reverse multi-line drag selection.
        term.start_selection(TermCellPos { row: 1, col: 5 });
        term.update_selection(TermCellPos { row: 0, col: 6 });
        term.finish_selection();
        assert_eq!(term.selected_text().as_deref(), Some("world_foo\nsecond"));

        // Selection applies selection_bg highlight in visible_styled_rows.
        let theme = find_terminal_theme("tokyo-night");
        let prefs = TerminalPreferences::default();
        let rows = term.visible_styled_rows(theme, &prefs);
        let expected_bg: gpui::Hsla = rgb(theme.selection_bg).into();
        assert!(
            rows[0]
                .highlights
                .iter()
                .any(|(_, st)| st.background_color == Some(expected_bg)),
            "selected cells must be painted with theme.selection_bg"
        );

        // Double-click word selection.
        term.select_word_at(TermCellPos { row: 0, col: 8 });
        assert_eq!(term.selected_text().as_deref(), Some("world_foo"));

        // Triple-click line selection.
        term.select_line(1);
        assert_eq!(term.selected_text().as_deref(), Some("second line here"));

        // Select all visible content.
        term.select_all();
        assert_eq!(
            term.selected_text().as_deref(),
            Some("hello world_foo\nsecond line here\nthird row")
        );

        // Single click without drag clears selection.
        term.start_selection(TermCellPos { row: 0, col: 2 });
        term.finish_selection();
        assert!(!term.has_selection());

        // Mouse reporting mode detection + SGR 1006 encoding.
        assert!(!term.is_mouse_reporting_active());
        term.feed_bytes(b"\x1b[?1000h\x1b[?1006h");
        assert!(term.is_mouse_reporting_active());
        assert_eq!(
            term.encode_mouse_event(0, 4, 2, true, false),
            b"\x1b[<0;5;3M"
        );
        assert_eq!(
            term.encode_mouse_event(0, 4, 2, false, false),
            b"\x1b[<0;5;3m"
        );
        assert_eq!(
            term.encode_mouse_event(64, 10, 5, true, false),
            b"\x1b[<64;11;6M"
        );
    }

    #[test]
    fn encodes_shift_enter_across_legacy_modify_other_keys_and_kitty_protocols() {
        let mut term = TerminalPaneState::new(80, 24);
        let shift_alt = Modifiers {
            shift: true,
            alt: true,
            ..Modifiers::none()
        };
        let ctrl_shift = Modifiers {
            control: true,
            shift: true,
            ..Modifiers::none()
        };

        // 1. Legacy mode: Shift+Enter and Alt+Enter send ESC+CR; plain Enter sends CR.
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", Some("\n"), Modifiers::none())),
            Some(vec![b'\r'])
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event(
                "enter",
                Some("\r"),
                Modifiers::shift()
            )),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::alt())),
            Some(b"\x1b\r".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::control())),
            Some(vec![b'\r'])
        );

        // 2. Kitty query + DA1 reply work out of the box when kitty_keyboard is enabled.
        term.feed_bytes(b"\x1b[?u\x1b[c");
        assert_eq!(
            term.take_pty_writes(),
            vec![b"\x1b[?0u".to_vec(), b"\x1b[?6c".to_vec()]
        );

        // 3. Push Kitty disambiguate mode (CSI > 1 u).
        term.feed_bytes(b"\x1b[>1u\x1b[?u");
        assert!(term.is_kitty_keyboard_disambiguate());
        assert!(!term.is_kitty_keyboard_report_all());
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[?1u".to_vec()]);
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", Some("\n"), Modifiers::none())),
            Some(vec![b'\r'])
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event(
                "enter",
                Some("\n"),
                Modifiers::shift()
            )),
            Some(b"\x1b[13;2u".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::alt())),
            Some(b"\x1b[13;3u".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, shift_alt)),
            Some(b"\x1b[13;4u".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::control())),
            Some(b"\x1b[13;5u".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("return", None, ctrl_shift)),
            Some(b"\x1b[13;6u".to_vec())
        );

        // 4. Push Kitty report-all-keys mode (CSI > 8 u): plain Enter becomes CSI 13 u.
        term.feed_bytes(b"\x1b[>8u");
        assert!(term.is_kitty_keyboard_report_all());
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::none())),
            Some(b"\x1b[13u".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::shift())),
            Some(b"\x1b[13;2u".to_vec())
        );

        // 5. xterm modifyOtherKeys (split across chunks) works when Kitty mode is popped.
        term.feed_bytes(b"\x1b[>4;");
        term.feed_bytes(b"2m\x1b[?4m");
        assert_eq!(term.modify_other_keys_mode(), 2);
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[>4;2m".to_vec()]);
        // Kitty still takes precedence while active.
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::shift())),
            Some(b"\x1b[13;2u".to_vec())
        );
        // Pop both Kitty stack frames -> falls back to modifyOtherKeys.
        term.feed_bytes(b"\x1b[<2u");
        assert!(!term.is_kitty_keyboard_disambiguate());
        assert!(!term.is_kitty_keyboard_report_all());
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::shift())),
            Some(b"\x1b[27;2;13~".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::alt())),
            Some(b"\x1b[27;3;13~".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::control())),
            Some(b"\x1b[27;5;13~".to_vec())
        );
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::none())),
            Some(vec![b'\r'])
        );

        // 6. Disable modifyOtherKeys via CSI > 4 m -> falls back to legacy ESC+CR.
        term.feed_bytes(b"\x1b[>4m\x1b[?4m");
        assert_eq!(term.modify_other_keys_mode(), 0);
        assert_eq!(term.take_pty_writes(), vec![b"\x1b[>4;0m".to_vec()]);
        assert_eq!(
            term.encode_key_event_for_term(&make_key_event("enter", None, Modifiers::shift())),
            Some(b"\x1b\r".to_vec())
        );
    }

    #[test]
    fn pty_write_collector_is_bounded_and_modify_other_keys_resets_on_ris() {
        let mut term = TerminalPaneState::new(80, 24);
        term.feed_bytes(b"\x1b[>4;2m");
        assert_eq!(term.modify_other_keys_mode(), 2);
        term.feed_bytes(b"\x1bc");
        assert_eq!(term.modify_other_keys_mode(), 0);

        // Feed > MAX_PENDING_PTY_WRITES queries without draining.
        for _ in 0..100 {
            term.feed_bytes(b"\x1b[?u");
        }
        let replies = term.take_pty_writes();
        assert_eq!(replies.len(), MAX_PENDING_PTY_WRITES);
        assert!(term.take_pty_writes().is_empty());
    }
}
