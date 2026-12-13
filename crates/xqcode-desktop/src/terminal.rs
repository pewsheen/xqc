use alacritty_terminal::{
    Term,
    event::VoidListener,
    grid::{Dimensions, Scroll},
    index::{Column, Line},
    term::{Config, cell::Flags},
    vte::ansi::Processor,
};
use gpui::KeyDownEvent;
use xqcode_proto::{AgentState, Osc7577Resume, OscEvent, OscStreamParser};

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

pub struct TerminalPaneState {
    term: Term<VoidListener>,
    processor: Processor,
    cols: u16,
    rows: u16,
    osc_parser: OscStreamParser,
    osc_status: AgentState,
    osc_cwd: Option<String>,
    osc_resume: Option<Osc7577Resume>,
    raw_bytes_fed: usize,
}

impl TerminalPaneState {
    pub fn new(cols: u16, rows: u16) -> Self {
        let cols = cols.max(2);
        let rows = rows.max(1);
        let size = TerminalSize {
            cols: cols as usize,
            rows: rows as usize,
        };
        let term = Term::new(Config::default(), &size, VoidListener);
        Self {
            term,
            processor: Processor::new(),
            cols,
            rows,
            osc_parser: OscStreamParser::new(),
            osc_status: AgentState::Idle,
            osc_cwd: None,
            osc_resume: None,
            raw_bytes_fed: 0,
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

    pub fn raw_bytes_fed(&self) -> usize {
        self.raw_bytes_fed
    }

    pub fn cursor_position(&self) -> (usize, usize) {
        let point = self.term.grid().cursor.point;
        (point.line.0.max(0) as usize, point.column.0)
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
            }
        }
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

    pub fn encode_key_event(ev: &KeyDownEvent) -> Option<Vec<u8>> {
        let ks = &ev.keystroke;
        let mods = ks.modifiers;

        // Reserve platform/command shortcuts (e.g. Cmd+K, Cmd+Q) for the desktop shell.
        if mods.platform {
            return None;
        }

        let key_lower = ks.key.to_ascii_lowercase();

        // Special non-character keys first so simulated key_char ("\n", "\t") cannot override.
        match key_lower.as_str() {
            "enter" | "return" => return Some(vec![b'\r']),
            "backspace" => return Some(vec![0x7f]),
            "tab" => {
                return Some(if mods.shift {
                    b"\x1b[Z".to_vec()
                } else {
                    vec![b'\t']
                });
            }
            "escape" | "esc" => return Some(vec![0x1b]),
            "up" => return Some(b"\x1b[A".to_vec()),
            "down" => return Some(b"\x1b[B".to_vec()),
            "right" => return Some(b"\x1b[C".to_vec()),
            "left" => return Some(b"\x1b[D".to_vec()),
            "home" => return Some(b"\x1b[H".to_vec()),
            "end" => return Some(b"\x1b[F".to_vec()),
            "delete" => return Some(b"\x1b[3~".to_vec()),
            "pageup" => return Some(b"\x1b[5~".to_vec()),
            "pagedown" => return Some(b"\x1b[6~".to_vec()),
            "insert" => return Some(b"\x1b[2~".to_vec()),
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{Keystroke, Modifiers};
    use xqcode_proto::BlockedKind;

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
}
