use std::cell::RefCell;
use std::ops::Range;
use std::rc::Rc;

use gpui::{
    App, AvailableSpace, Bounds, ContentMask, Context, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, FocusHandle, GlobalElementId, Hsla, InspectorElementId, LayoutId,
    Pixels, Point, SharedString, Style, TextAlign, TextRun, UTF16Selection, UnderlineStyle, Window,
    WrappedLine, fill, point, px, relative, rgb, rgba, size,
};

use crate::app::XqcodeApp;
use crate::theme;

pub const COMPOSER_FONT_SIZE: f32 = 13.5;
pub const COMPOSER_LINE_HEIGHT: f32 = 20.0;
pub const COMPOSER_MIN_HEIGHT: f32 = 44.0;
pub const COMPOSER_MAX_HEIGHT: f32 = 160.0;

// ---------------------------------------------------------------------------
// UTF-16 <-> UTF-8 Conversion Helpers (exact for ASCII, CJK, and 4-byte emoji)
// ---------------------------------------------------------------------------

pub fn offset_from_utf16(text: &str, utf16_offset: usize) -> usize {
    let mut utf8_offset = 0;
    let mut utf16_count = 0;
    for ch in text.chars() {
        if utf16_count >= utf16_offset {
            break;
        }
        utf16_count += ch.len_utf16();
        utf8_offset += ch.len_utf8();
    }
    utf8_offset
}

pub fn offset_to_utf16(text: &str, utf8_offset: usize) -> usize {
    let mut clamped = utf8_offset.min(text.len());
    while clamped > 0 && !text.is_char_boundary(clamped) {
        clamped -= 1;
    }
    let mut utf16_count = 0;
    for ch in text[..clamped].chars() {
        utf16_count += ch.len_utf16();
    }
    utf16_count
}

pub fn range_from_utf16(text: &str, range: Range<usize>) -> Range<usize> {
    let start = offset_from_utf16(text, range.start);
    let end = offset_from_utf16(text, range.end);
    if start <= end { start..end } else { end..start }
}

pub fn range_to_utf16(text: &str, range: Range<usize>) -> Range<usize> {
    let start = offset_to_utf16(text, range.start);
    let end = offset_to_utf16(text, range.end);
    if start <= end { start..end } else { end..start }
}

// ---------------------------------------------------------------------------
// Shaped & Wrapped Multiline Layout Cache (shared for mouse, arrows, & IME)
// ---------------------------------------------------------------------------

#[derive(Debug)]
pub struct LogicalLineLayout {
    pub byte_start: usize,
    pub byte_len: usize,
    pub y_offset: Pixels,
    pub visual_rows: usize,
    pub wrapped: Option<WrappedLine>,
}

#[derive(Debug, Default)]
pub struct ComposerLayoutCache {
    pub bounds: Bounds<Pixels>,
    pub line_height: Pixels,
    pub scroll_y: f32,
    pub content_height: f32,
    pub text_len: usize,
    pub lines: Vec<LogicalLineLayout>,
}

impl ComposerLayoutCache {
    pub fn max_scroll_y(&self) -> f32 {
        (self.content_height - f32::from(self.bounds.size.height)).max(0.0)
    }

    /// Converts a window-space mouse coordinate into a valid UTF-8 byte offset in `composer_text`.
    pub fn offset_for_window_point(&self, window_point: Point<Pixels>) -> usize {
        let local = point(
            (window_point.x - self.bounds.origin.x).max(px(0.)),
            window_point.y - self.bounds.origin.y + px(self.scroll_y),
        );
        self.offset_for_local_point(local)
    }

    /// Converts a content-local coordinate (origin at top-left of unwrapped text) to a UTF-8 offset.
    pub fn offset_for_local_point(&self, local: Point<Pixels>) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        if local.y < px(0.) {
            return 0;
        }
        let lh = if self.line_height > px(0.) {
            self.line_height
        } else {
            px(COMPOSER_LINE_HEIGHT)
        };

        for line in &self.lines {
            let line_bottom = line.y_offset + lh * (line.visual_rows as f32);
            if local.y < line_bottom {
                let rel_y = (local.y - line.y_offset).max(px(0.));
                let Some(wrapped) = &line.wrapped else {
                    return line.byte_start;
                };
                let rel_idx = match wrapped.closest_index_for_position(point(local.x, rel_y), lh) {
                    Ok(ix) | Err(ix) => ix,
                };
                return (line.byte_start + rel_idx.min(line.byte_len)).min(self.text_len);
            }
        }

        // Below the last line -> end of text.
        self.text_len
    }

    /// Returns the content-local `(x, y)` position of the caret at `utf8_offset`.
    pub fn local_position_for_offset(&self, utf8_offset: usize) -> Point<Pixels> {
        let lh = if self.line_height > px(0.) {
            self.line_height
        } else {
            px(COMPOSER_LINE_HEIGHT)
        };
        if self.lines.is_empty() {
            return point(px(0.), px(0.));
        }
        let target = utf8_offset.min(self.text_len);

        for line in &self.lines {
            let line_end = line.byte_start + line.byte_len;
            if target >= line.byte_start && target <= line_end {
                let rel = target - line.byte_start;
                if let Some(wrapped) = &line.wrapped
                    && let Some(pos) = wrapped.position_for_index(rel, lh)
                {
                    return point(pos.x, line.y_offset + pos.y);
                }
                return point(px(0.), line.y_offset);
            }
        }

        let last = self.lines.last().unwrap();
        let last_row_y = last.y_offset + lh * (last.visual_rows.saturating_sub(1) as f32);
        point(px(0.), last_row_y)
    }

    /// Returns window-space bounds for a UTF-8 range (used to position the macOS CJK IME candidate window).
    pub fn window_bounds_for_utf8_range(
        &self,
        range: Range<usize>,
        fallback_bounds: Bounds<Pixels>,
    ) -> Bounds<Pixels> {
        let lh = if self.line_height > px(0.) {
            self.line_height
        } else {
            px(COMPOSER_LINE_HEIGHT)
        };
        let origin_bounds = if self.bounds.size.width > px(0.) {
            self.bounds
        } else {
            fallback_bounds
        };

        let start_local = self.local_position_for_offset(range.start);
        let end_local = self.local_position_for_offset(range.end);
        let width = if (end_local.y - start_local.y).abs() < px(1.) {
            (end_local.x - start_local.x).max(px(2.))
        } else {
            (origin_bounds.size.width - start_local.x).max(px(2.))
        };
        let win_x = origin_bounds.origin.x + start_local.x;
        let win_y = origin_bounds.origin.y + start_local.y - px(self.scroll_y);
        Bounds::new(point(win_x, win_y), size(width, lh))
    }

    /// Computes visual-line Up (`delta = -1`) or Down (`delta = 1`) target UTF-8 offset.
    pub fn vertical_move_offset(
        &self,
        current_offset: usize,
        delta: i32,
        preferred_x: &mut Option<f32>,
    ) -> usize {
        if self.lines.is_empty() {
            return 0;
        }
        let lh = if self.line_height > px(0.) {
            self.line_height
        } else {
            px(COMPOSER_LINE_HEIGHT)
        };
        let cur = self.local_position_for_offset(current_offset);
        let target_x = *preferred_x.get_or_insert_with(|| f32::from(cur.x));
        let next_y = cur.y + lh * (delta as f32);
        if next_y < px(0.) {
            return 0;
        }
        let max_y = px(self.content_height);
        if next_y >= max_y {
            return self.text_len;
        }
        self.offset_for_local_point(point(px(target_x), next_y + lh * 0.5))
    }

    /// Computes window-space selection highlight rectangles across all wrapped visual lines.
    pub fn selection_rects(&self, selection: Range<usize>) -> Vec<Bounds<Pixels>> {
        if selection.is_empty() || self.lines.is_empty() {
            return Vec::new();
        }
        let lh = if self.line_height > px(0.) {
            self.line_height
        } else {
            px(COMPOSER_LINE_HEIGHT)
        };
        let mut rects = Vec::new();

        for line in &self.lines {
            let line_start = line.byte_start;
            let line_end = line.byte_start + line.byte_len;
            // Selection includes this line's trailing newline if `selection.end > line_end`.
            let includes_newline = selection.start <= line_end && selection.end > line_end;
            if selection.end < line_start || (selection.start > line_end && !includes_newline) {
                continue;
            }
            if selection.start == line_end && !includes_newline {
                continue;
            }

            let local_sel_start = selection
                .start
                .saturating_sub(line_start)
                .min(line.byte_len);
            let local_sel_end = selection.end.saturating_sub(line_start).min(line.byte_len);

            let Some(wrapped) = &line.wrapped else {
                if includes_newline {
                    rects.push(Bounds::new(
                        point(
                            self.bounds.origin.x,
                            self.bounds.origin.y + line.y_offset - px(self.scroll_y),
                        ),
                        size(px(6.), lh),
                    ));
                }
                continue;
            };

            // Enumerate byte ranges of each wrapped visual sub-row within this logical line.
            let mut sub_row_starts: Vec<usize> = Vec::with_capacity(line.visual_rows + 1);
            sub_row_starts.push(0);
            for boundary in wrapped.wrap_boundaries() {
                if let Some(run) = wrapped.runs().get(boundary.run_ix)
                    && let Some(glyph) = run.glyphs.get(boundary.glyph_ix)
                {
                    sub_row_starts.push(glyph.index);
                }
            }
            sub_row_starts.push(line.byte_len);

            let total_sub_rows = sub_row_starts.len().saturating_sub(1);
            for row_ix in 0..total_sub_rows {
                let row_start = sub_row_starts[row_ix];
                let row_end = sub_row_starts[row_ix + 1];
                let is_last_sub_row = row_ix + 1 == total_sub_rows;

                let seg_start = local_sel_start.max(row_start).min(row_end);
                let seg_end = local_sel_end.max(row_start).min(row_end);

                if seg_start == seg_end && !(is_last_sub_row && includes_newline) {
                    continue;
                }

                let row_y = line.y_offset + lh * (row_ix as f32);
                let row_origin_x = wrapped.unwrapped_layout.x_for_index(row_start);
                let x0 =
                    (wrapped.unwrapped_layout.x_for_index(seg_start) - row_origin_x).max(px(0.));
                let mut x1 = (wrapped.unwrapped_layout.x_for_index(seg_end) - row_origin_x).max(x0);
                if is_last_sub_row && includes_newline {
                    x1 += px(6.);
                }
                let width = (x1 - x0).max(px(2.));
                rects.push(Bounds::new(
                    point(
                        self.bounds.origin.x + x0,
                        self.bounds.origin.y + row_y - px(self.scroll_y),
                    ),
                    size(width, lh),
                ));
            }
        }

        rects
    }
}

fn shape_composer_lines(
    text: &str,
    marked_range: Option<Range<usize>>,
    wrap_width: Pixels,
    text_color: Hsla,
    marked_underline_color: Hsla,
    window: &mut Window,
) -> (Vec<LogicalLineLayout>, f32) {
    let font_size = px(COMPOSER_FONT_SIZE);
    let line_height = px(COMPOSER_LINE_HEIGHT);
    let base_font = window.text_style().font();
    let mut lines = Vec::new();
    let mut y = px(0.);
    let mut byte_start = 0usize;

    for raw_line in text.split('\n') {
        let byte_len = raw_line.len();
        let line_end = byte_start + byte_len;

        if byte_len == 0 {
            lines.push(LogicalLineLayout {
                byte_start,
                byte_len: 0,
                y_offset: y,
                visual_rows: 1,
                wrapped: None,
            });
            y += line_height;
        } else {
            let mut runs: Vec<TextRun> = Vec::new();
            let make_run = |len: usize, underlined: bool| TextRun {
                len,
                font: base_font.clone(),
                color: text_color,
                background_color: None,
                underline: underlined.then(|| UnderlineStyle {
                    color: Some(marked_underline_color),
                    thickness: px(1.5),
                    wavy: false,
                }),
                strikethrough: None,
            };

            if let Some(ref mr) = marked_range
                && mr.start < line_end
                && mr.end > byte_start
            {
                let m_start = mr.start.saturating_sub(byte_start).min(byte_len);
                let m_end = mr.end.saturating_sub(byte_start).min(byte_len);
                if m_start > 0 {
                    runs.push(make_run(m_start, false));
                }
                if m_end > m_start {
                    runs.push(make_run(m_end - m_start, true));
                }
                if m_end < byte_len {
                    runs.push(make_run(byte_len - m_end, false));
                }
            } else {
                runs.push(make_run(byte_len, false));
            }

            let wrapped = window
                .text_system()
                .shape_text(
                    SharedString::from(raw_line.to_string()),
                    font_size,
                    &runs,
                    Some(wrap_width),
                    None,
                )
                .ok()
                .and_then(|mut v| v.pop());

            let visual_rows = wrapped
                .as_ref()
                .map(|w| w.wrap_boundaries().len() + 1)
                .unwrap_or(1);

            lines.push(LogicalLineLayout {
                byte_start,
                byte_len,
                y_offset: y,
                visual_rows,
                wrapped,
            });
            y += line_height * (visual_rows as f32);
        }

        byte_start = line_end + 1; // +1 for '\n'
    }

    (lines, f32::from(y).max(f32::from(line_height)))
}

// ---------------------------------------------------------------------------
// Custom GPUI Element for the Multiline CJK/IME/Selectable Chat Composer
// ---------------------------------------------------------------------------

pub struct ComposerTextElement {
    entity: Entity<XqcodeApp>,
    focus_handle: FocusHandle,
    layout_cache: Rc<RefCell<ComposerLayoutCache>>,
    text: String,
    placeholder: String,
    placeholder_color: Hsla,
    selection: Range<usize>,
    selection_reversed: bool,
    marked_range: Option<Range<usize>>,
    scroll_y: f32,
    auto_scroll_to_caret: bool,
    is_focused: bool,
    caret_visible: bool,
}

impl ComposerTextElement {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        entity: Entity<XqcodeApp>,
        focus_handle: FocusHandle,
        layout_cache: Rc<RefCell<ComposerLayoutCache>>,
        text: String,
        placeholder: String,
        placeholder_color: Hsla,
        selection: Range<usize>,
        selection_reversed: bool,
        marked_range: Option<Range<usize>>,
        scroll_y: f32,
        auto_scroll_to_caret: bool,
        is_focused: bool,
        caret_visible: bool,
    ) -> Self {
        Self {
            entity,
            focus_handle,
            layout_cache,
            text,
            placeholder,
            placeholder_color,
            selection,
            selection_reversed,
            marked_range,
            scroll_y,
            auto_scroll_to_caret,
            is_focused,
            caret_visible,
        }
    }
}

pub struct ComposerPrepaintState {
    placeholder_line: Option<WrappedLine>,
    caret_pos: Point<Pixels>,
    selection_rects: Vec<Bounds<Pixels>>,
    scroll_y: f32,
    content_height: f32,
}

impl Element for ComposerTextElement {
    type RequestLayoutState = ();
    type PrepaintState = ComposerPrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        _cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.min_size.width = px(0.).into();
        style.min_size.height = px(COMPOSER_MIN_HEIGHT).into();
        style.max_size.height = px(COMPOSER_MAX_HEIGHT).into();

        let text = self.text.clone();
        let placeholder = self.placeholder.clone();
        let marked_range = self.marked_range.clone();
        let text_color: Hsla = rgb(theme::TEXT_PRIMARY).into();
        let accent: Hsla = rgb(theme::ACCENT_BLUE).into();

        let layout_id = window.request_measured_layout(
            style,
            move |known_dimensions, available_space, window, _cx| {
                let width = known_dimensions
                    .width
                    .or(match available_space.width {
                        AvailableSpace::Definite(w) => Some(w),
                        _ => None,
                    })
                    .unwrap_or(px(320.))
                    .max(px(64.));

                let content_h = if text.is_empty() {
                    let (_, h) =
                        shape_composer_lines(&placeholder, None, width, text_color, accent, window);
                    h
                } else {
                    let (_, h) = shape_composer_lines(
                        &text,
                        marked_range.clone(),
                        width,
                        text_color,
                        accent,
                        window,
                    );
                    h
                };

                let clamped_h = content_h.clamp(COMPOSER_MIN_HEIGHT, COMPOSER_MAX_HEIGHT);
                size(width, px(clamped_h))
            },
        );
        (layout_id, ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        _cx: &mut App,
    ) -> Self::PrepaintState {
        let wrap_width = bounds.size.width.max(px(64.));
        let font_size = px(COMPOSER_FONT_SIZE);
        let line_height = px(COMPOSER_LINE_HEIGHT);
        let text_color: Hsla = rgb(theme::TEXT_PRIMARY).into();
        let accent: Hsla = rgb(theme::ACCENT_BLUE).into();

        let (lines, content_height, placeholder_line) = if self.text.is_empty() {
            let base_font = window.text_style().font();
            let run = TextRun {
                len: self.placeholder.len(),
                font: base_font,
                color: self.placeholder_color,
                background_color: None,
                underline: None,
                strikethrough: None,
            };
            let ph = window
                .text_system()
                .shape_text(
                    SharedString::from(self.placeholder.clone()),
                    font_size,
                    &[run],
                    Some(wrap_width),
                    None,
                )
                .ok()
                .and_then(|mut v| v.pop());
            (Vec::new(), COMPOSER_LINE_HEIGHT, ph)
        } else {
            let (ls, h) = shape_composer_lines(
                &self.text,
                self.marked_range.clone(),
                wrap_width,
                text_color,
                accent,
                window,
            );
            (ls, h, None)
        };

        let mut cache = self.layout_cache.borrow_mut();
        cache.bounds = bounds;
        cache.line_height = line_height;
        cache.content_height = content_height;
        cache.text_len = self.text.len();
        cache.lines = lines;

        let head = if self.selection_reversed {
            self.selection.start
        } else {
            self.selection.end
        };
        let caret_local = cache.local_position_for_offset(head);

        // Clamp scroll_y and keep caret in view when edited/navigated via keyboard.
        let viewport_h = f32::from(bounds.size.height).max(COMPOSER_LINE_HEIGHT);
        let max_scroll = (content_height - viewport_h).max(0.0);
        let mut scroll_y = self.scroll_y.clamp(0.0, max_scroll);
        if self.auto_scroll_to_caret {
            let caret_top = f32::from(caret_local.y);
            let caret_bottom = caret_top + COMPOSER_LINE_HEIGHT;
            if caret_top < scroll_y {
                scroll_y = caret_top;
            } else if caret_bottom > scroll_y + viewport_h {
                scroll_y = (caret_bottom - viewport_h).min(max_scroll);
            }
        }
        cache.scroll_y = scroll_y;

        let selection_rects = cache.selection_rects(self.selection.clone());
        drop(cache);

        ComposerPrepaintState {
            placeholder_line,
            caret_pos: point(
                bounds.origin.x + caret_local.x,
                bounds.origin.y + caret_local.y - px(scroll_y),
            ),
            selection_rects,
            scroll_y,
            content_height,
        }
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        // Register native macOS / platform IME input handler for this focused input!
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );

        let line_height = px(COMPOSER_LINE_HEIGHT);
        let scroll_y = prepaint.scroll_y;
        let is_focused = self.is_focused;
        let caret_visible = self.caret_visible;
        let has_selection = !self.selection.is_empty();
        let caret_pos = prepaint.caret_pos;
        let content_height = prepaint.content_height;

        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // 1. Selection highlight rects behind text.
            for rect in &prepaint.selection_rects {
                window.paint_quad(fill(*rect, rgba(0x4c8bf555)));
            }

            // 2. Placeholder OR shaped wrapped text lines.
            if self.text.is_empty() {
                if let Some(ph) = &prepaint.placeholder_line {
                    let _ = ph.paint(
                        point(bounds.origin.x + px(3.), bounds.origin.y),
                        line_height,
                        TextAlign::Left,
                        Some(bounds),
                        window,
                        cx,
                    );
                }
            } else {
                let cache = self.layout_cache.borrow();
                for line in &cache.lines {
                    if let Some(wrapped) = &line.wrapped {
                        let origin = point(
                            bounds.origin.x,
                            bounds.origin.y + line.y_offset - px(scroll_y),
                        );
                        let _ = wrapped.paint(
                            origin,
                            line_height,
                            TextAlign::Left,
                            Some(bounds),
                            window,
                            cx,
                        );
                    }
                }
            }

            // 3. Crisp blinking text caret when focused (hidden while dragging a non-empty range selection).
            if is_focused && caret_visible && !has_selection {
                let caret_x = caret_pos
                    .x
                    .min(bounds.origin.x + bounds.size.width - px(2.));
                let caret_bounds = Bounds::new(
                    point(caret_x, caret_pos.y + px(2.)),
                    size(px(1.5), line_height - px(4.)),
                );
                window.paint_quad(fill(caret_bounds, rgb(theme::ACCENT_BLUE)));
            }

            // 4. Subtle scrollbar indicator when multiline text overflows the 160px viewport.
            let viewport_h = f32::from(bounds.size.height);
            if content_height > viewport_h + 2.0 && viewport_h > 8.0 {
                let ratio = (viewport_h / content_height).clamp(0.15, 1.0);
                let thumb_h = (viewport_h * ratio).max(18.0);
                let max_scroll = (content_height - viewport_h).max(1.0);
                let thumb_y = (scroll_y / max_scroll) * (viewport_h - thumb_h);
                let thumb_bounds = Bounds::new(
                    point(
                        bounds.origin.x + bounds.size.width - px(3.5),
                        bounds.origin.y + px(thumb_y),
                    ),
                    size(px(3.), px(thumb_h)),
                );
                window.paint_quad(fill(thumb_bounds, rgba(0xffffff33)));
            }
        });
    }
}

// ---------------------------------------------------------------------------
// Lightweight InputHandler Bridge for Command Palette & Inline Thread Rename
// ---------------------------------------------------------------------------

/// Registers `ElementInputHandler` during paint when Command Palette or Inline Rename
/// is active (even if the main chat composer is not currently visible on screen),
/// enabling full CJK IME input in those fields too.
pub struct TextInputHandlerElement {
    entity: Entity<XqcodeApp>,
    focus_handle: FocusHandle,
}

impl TextInputHandlerElement {
    pub fn new(entity: Entity<XqcodeApp>, focus_handle: FocusHandle) -> Self {
        Self {
            entity,
            focus_handle,
        }
    }
}

impl Element for TextInputHandlerElement {
    type RequestLayoutState = ();
    type PrepaintState = ();

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = px(0.).into();
        style.size.height = px(0.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _window: &mut Window,
        _cx: &mut App,
    ) {
    }

    fn paint(
        &mut self,
        _id: Option<&GlobalElementId>,
        _inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _request_layout: &mut Self::RequestLayoutState,
        _prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        window.handle_input(
            &self.focus_handle,
            ElementInputHandler::new(bounds, self.entity.clone()),
            cx,
        );
    }
}

// ---------------------------------------------------------------------------
// Native GPUI EntityInputHandler Implementation on XqcodeApp (CJK / IME)
// ---------------------------------------------------------------------------

impl EntityInputHandler for XqcodeApp {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        adjusted_range: &mut Option<Range<usize>>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<String> {
        let text = self.active_input_text()?;
        let utf8_range = range_from_utf16(text, range_utf16);
        *adjusted_range = Some(range_to_utf16(text, utf8_range.clone()));
        Some(text[utf8_range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        if self.state.command_palette_open {
            let end = offset_to_utf16(
                &self.state.command_palette_query,
                self.state.command_palette_query.len(),
            );
            return Some(UTF16Selection {
                range: end..end,
                reversed: false,
            });
        }
        if self.state.is_renaming() {
            let end = offset_to_utf16(&self.state.rename_draft, self.state.rename_draft.len());
            return Some(UTF16Selection {
                range: end..end,
                reversed: false,
            });
        }
        if let Some(sid) = self.state.active_interaction_input {
            let text = self
                .state
                .interaction_text_drafts
                .get(&sid)
                .map(String::as_str)
                .unwrap_or("");
            let end = offset_to_utf16(text, text.len());
            return Some(UTF16Selection {
                range: end..end,
                reversed: false,
            });
        }
        if !self.is_composer_input_active() {
            return None;
        }
        self.state.normalize_composer_selection();
        Some(UTF16Selection {
            range: range_to_utf16(
                &self.state.composer_text,
                self.state.composer_selection.clone(),
            ),
            reversed: self.state.composer_selection_reversed,
        })
    }

    fn marked_text_range(
        &self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Range<usize>> {
        if self.state.command_palette_open
            || self.state.is_renaming()
            || self.state.active_interaction_input.is_some()
        {
            return self
                .aux_marked_range
                .clone()
                .and_then(|r| self.active_input_text().map(|t| range_to_utf16(t, r)));
        }
        if !self.is_composer_input_active() {
            return None;
        }
        self.state
            .composer_marked_range
            .clone()
            .map(|r| range_to_utf16(&self.state.composer_text, r))
    }

    fn unmark_text(&mut self, _window: &mut Window, cx: &mut Context<Self>) {
        self.aux_marked_range = None;
        self.state.composer_unmark();
        cx.notify();
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.command_palette_open {
            let target = match range_utf16 {
                Some(r) => range_from_utf16(&self.state.command_palette_query, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = self.state.command_palette_query.len();
                    len..len
                }),
            };
            self.aux_marked_range = None;
            self.state
                .command_palette_query
                .replace_range(target, new_text);
            self.state.command_palette_selected = 0;
            cx.notify();
            return;
        }

        if self.state.is_renaming() {
            let target = match range_utf16 {
                Some(r) => range_from_utf16(&self.state.rename_draft, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = self.state.rename_draft.len();
                    len..len
                }),
            };
            self.aux_marked_range = None;
            let sanitized = new_text.replace(['\r', '\n'], " ");
            self.state.rename_draft.replace_range(target, &sanitized);
            cx.notify();
            return;
        }

        if let Some(sid) = self.state.active_interaction_input {
            let draft = self.state.interaction_text_drafts.entry(sid).or_default();
            let target = match range_utf16 {
                Some(r) => range_from_utf16(draft, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = draft.len();
                    len..len
                }),
            };
            self.aux_marked_range = None;
            let sanitized = new_text.replace(['\r', '\n'], " ");
            draft.replace_range(target, &sanitized);
            cx.notify();
            return;
        }

        if !self.is_composer_input_active() {
            return;
        }
        let range_utf8 = range_utf16.map(|r| range_from_utf16(&self.state.composer_text, r));
        self.composer_auto_scroll = true;
        self.touch_composer_caret();
        self.state.composer_replace_range(range_utf8, new_text);
        cx.notify();
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        new_text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.state.command_palette_open {
            let target = match range_utf16 {
                Some(r) => range_from_utf16(&self.state.command_palette_query, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = self.state.command_palette_query.len();
                    len..len
                }),
            };
            let start = target.start;
            self.state
                .command_palette_query
                .replace_range(target, new_text);
            self.aux_marked_range = (!new_text.is_empty()).then_some(start..start + new_text.len());
            self.state.command_palette_selected = 0;
            cx.notify();
            return;
        }

        if self.state.is_renaming() {
            let target = match range_utf16 {
                Some(r) => range_from_utf16(&self.state.rename_draft, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = self.state.rename_draft.len();
                    len..len
                }),
            };
            let start = target.start;
            let sanitized = new_text.replace(['\r', '\n'], " ");
            self.state.rename_draft.replace_range(target, &sanitized);
            self.aux_marked_range =
                (!sanitized.is_empty()).then_some(start..start + sanitized.len());
            cx.notify();
            return;
        }

        if let Some(sid) = self.state.active_interaction_input {
            let draft = self.state.interaction_text_drafts.entry(sid).or_default();
            let target = match range_utf16 {
                Some(r) => range_from_utf16(draft, r),
                None => self.aux_marked_range.take().unwrap_or_else(|| {
                    let len = draft.len();
                    len..len
                }),
            };
            let start = target.start;
            let sanitized = new_text.replace(['\r', '\n'], " ");
            draft.replace_range(target, &sanitized);
            self.aux_marked_range =
                (!sanitized.is_empty()).then_some(start..start + sanitized.len());
            cx.notify();
            return;
        }

        if !self.is_composer_input_active() {
            return;
        }
        let range_utf8 = range_utf16.map(|r| range_from_utf16(&self.state.composer_text, r));
        let rel_sel_utf8 = new_selected_range_utf16.map(|r| range_from_utf16(new_text, r));
        self.composer_auto_scroll = true;
        self.touch_composer_caret();
        self.state
            .composer_replace_and_mark(range_utf8, new_text, rel_sel_utf8);
        cx.notify();
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        if self.state.command_palette_open
            || self.state.is_renaming()
            || self.state.active_interaction_input.is_some()
        {
            return Some(Bounds::new(
                element_bounds.origin,
                size(px(2.), px(COMPOSER_LINE_HEIGHT)),
            ));
        }
        if !self.is_composer_input_active() {
            return None;
        }
        let range_utf8 = range_from_utf16(&self.state.composer_text, range_utf16);
        let cache = self.composer_layout.borrow();
        Some(cache.window_bounds_for_utf8_range(range_utf8, element_bounds))
    }

    fn selection_bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Vec<Bounds<Pixels>> {
        if !self.is_composer_input_active() {
            return Vec::new();
        }
        let range_utf8 = range_from_utf16(&self.state.composer_text, range_utf16);
        self.composer_layout.borrow().selection_rects(range_utf8)
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        if !self.is_composer_input_active() {
            return None;
        }
        let utf8_offset = self.composer_layout.borrow().offset_for_window_point(point);
        Some(offset_to_utf16(&self.state.composer_text, utf8_offset))
    }

    fn set_selected_text_range(
        &mut self,
        range_utf16: Range<usize>,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.is_composer_input_active() {
            return;
        }
        let utf8 = range_from_utf16(&self.state.composer_text, range_utf16);
        self.composer_auto_scroll = true;
        self.state.composer_set_selection(utf8, false);
        cx.notify();
    }

    fn text_length_utf16(
        &mut self,
        _window: &mut Window,
        _cx: &mut Context<Self>,
    ) -> Option<usize> {
        let text = self.active_input_text()?;
        Some(offset_to_utf16(text, text.len()))
    }

    fn accepts_text_input(&self, _window: &mut Window, _cx: &mut Context<Self>) -> bool {
        self.is_any_text_input_active()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn utf16_utf8_conversion_handles_ascii_cjk_and_emoji_surrogate_pairs() {
        // "hi你好🚀!" -> 'h'(1u8,1u16), 'i'(1,1), '你'(3,1), '好'(3,1), '🚀'(4,2), '!'(1,1)
        let s = "hi你好🚀!";
        assert_eq!(offset_to_utf16(s, 0), 0);
        assert_eq!(offset_to_utf16(s, 2), 2); // after "hi"
        assert_eq!(offset_to_utf16(s, 5), 3); // after "hi你"
        assert_eq!(offset_to_utf16(s, 8), 4); // after "hi你好"
        assert_eq!(offset_to_utf16(s, 12), 6); // after "hi你好🚀" (surrogate pair = 2 utf16)
        assert_eq!(offset_to_utf16(s, 13), 7); // after "!"

        assert_eq!(offset_from_utf16(s, 0), 0);
        assert_eq!(offset_from_utf16(s, 2), 2);
        assert_eq!(offset_from_utf16(s, 3), 5);
        assert_eq!(offset_from_utf16(s, 4), 8);
        assert_eq!(offset_from_utf16(s, 6), 12);
        assert_eq!(offset_from_utf16(s, 7), 13);
        assert_eq!(offset_from_utf16(s, 99), 13);

        assert_eq!(range_from_utf16(s, 2..6), 2..12);
        assert_eq!(range_to_utf16(s, 2..12), 2..6);
    }
}
