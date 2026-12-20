use std::ops::Range;

use gpui::{
    AnyElement, Context, Font, FontStyle, FontWeight, HighlightStyle, InteractiveText,
    SharedString, StrikethroughStyle, StyledText, UnderlineStyle, div, prelude::*, px, relative,
    rgb,
};

use crate::app::XqcodeApp;
use crate::theme;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableAlign {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineNode {
    Text(String),
    Strong(Vec<InlineNode>),
    Emphasis(Vec<InlineNode>),
    Strikethrough(Vec<InlineNode>),
    Code(String),
    Link { label: Vec<InlineNode>, url: String },
    Image { alt: String, url: String },
    HardBreak,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ListItem {
    pub checked: Option<bool>,
    pub marker: Option<String>,
    pub content: Vec<InlineNode>,
    pub blocks: Vec<MarkdownBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MarkdownBlock {
    Heading {
        level: u8,
        inlines: Vec<InlineNode>,
    },
    Paragraph(Vec<InlineNode>),
    CodeBlock {
        lang: String,
        code: String,
    },
    BlockQuote(Vec<MarkdownBlock>),
    List {
        ordered: bool,
        items: Vec<ListItem>,
    },
    Table {
        headers: Vec<Vec<InlineNode>>,
        alignments: Vec<TableAlign>,
        rows: Vec<Vec<Vec<InlineNode>>>,
    },
    ThematicBreak,
}

#[derive(Debug, Clone)]
pub struct FlattenedInlines {
    pub text: String,
    pub highlights: Vec<(Range<usize>, HighlightStyle)>,
    pub font_overrides: Vec<(Range<usize>, SharedString)>,
    pub links: Vec<(Range<usize>, String)>,
}

/// Parses CommonMark + GFM markdown (headings, paragraphs, bold/italic/strikethrough/code/links,
/// fenced code blocks, nested/task/ordered/unordered lists, blockquotes, tables, thematic breaks)
/// into structured blocks. Never panics on malformed or streaming partial markdown.
pub fn parse_markdown(input: &str) -> Vec<MarkdownBlock> {
    let normalized = input.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();
    parse_blocks(&lines, 0)
}

const MAX_NESTING_DEPTH: usize = 16;

fn parse_blocks(lines: &[&str], depth: usize) -> Vec<MarkdownBlock> {
    if depth >= MAX_NESTING_DEPTH {
        let joined = lines.join("\n");
        let trimmed = joined.trim();
        return if trimmed.is_empty() {
            Vec::new()
        } else {
            vec![MarkdownBlock::Paragraph(parse_inlines(trimmed))]
        };
    }

    let mut blocks = Vec::new();
    let mut i = 0;

    while i < lines.len() {
        let line = lines[i];
        if line.trim().is_empty() {
            i += 1;
            continue;
        }

        // 1. Fenced code block (``` or ~~~)
        if let Some((fence_char, fence_len, fence_indent, lang)) = parse_fence_open(line) {
            i += 1;
            let mut code_lines = Vec::new();
            while i < lines.len() {
                if is_fence_close(lines[i], fence_char, fence_len) {
                    i += 1;
                    break;
                }
                code_lines.push(strip_up_to_spaces(lines[i], fence_indent));
                i += 1;
            }
            blocks.push(MarkdownBlock::CodeBlock {
                lang,
                code: code_lines.join("\n"),
            });
            continue;
        }

        // 2. ATX Heading (# .. ######)
        if let Some((level, heading_text)) = parse_atx_heading(line) {
            blocks.push(MarkdownBlock::Heading {
                level,
                inlines: parse_inlines(heading_text),
            });
            i += 1;
            continue;
        }

        // 3. Thematic break (---, ***, ___) — check before unordered lists so `* * *` / `- - -` works.
        if is_thematic_break(line) {
            blocks.push(MarkdownBlock::ThematicBreak);
            i += 1;
            continue;
        }

        // 4. Blockquote (`> ...`)
        if is_blockquote_line(line) {
            let mut quote_lines = Vec::new();
            while i < lines.len() && is_blockquote_line(lines[i]) {
                quote_lines.push(strip_blockquote_prefix(lines[i]));
                i += 1;
            }
            let inner = parse_blocks(&quote_lines, depth + 1);
            blocks.push(MarkdownBlock::BlockQuote(inner));
            continue;
        }

        // 5. GFM Table (header row + delimiter row)
        if i + 1 < lines.len()
            && looks_like_table_row(line)
            && let Some(alignments) = parse_table_delimiter_row(lines[i + 1])
        {
            let header_cells = split_table_row(line);
            if !header_cells.is_empty() {
                let col_count = header_cells.len().max(alignments.len());
                let mut norm_align = alignments;
                norm_align.resize(col_count, TableAlign::Left);

                let mut headers: Vec<Vec<InlineNode>> = header_cells
                    .into_iter()
                    .map(|c| parse_inlines(c.trim()))
                    .collect();
                while headers.len() < col_count {
                    headers.push(Vec::new());
                }

                i += 2;
                let mut rows = Vec::new();
                while i < lines.len() {
                    let row_line = lines[i];
                    if row_line.trim().is_empty()
                        || parse_fence_open(row_line).is_some()
                        || parse_atx_heading(row_line).is_some()
                        || is_thematic_break(row_line)
                        || is_blockquote_line(row_line)
                        || !looks_like_table_row(row_line)
                    {
                        break;
                    }
                    let mut cells: Vec<Vec<InlineNode>> = split_table_row(row_line)
                        .into_iter()
                        .take(col_count)
                        .map(|c| parse_inlines(c.trim()))
                        .collect();
                    while cells.len() < col_count {
                        cells.push(Vec::new());
                    }
                    rows.push(cells);
                    i += 1;
                }

                blocks.push(MarkdownBlock::Table {
                    headers,
                    alignments: norm_align,
                    rows,
                });
                continue;
            }
        }

        // 6. Ordered or Unordered List
        if let Some(first_marker) = parse_list_marker(line) {
            let ordered = first_marker.ordered;
            let base_indent = first_marker.indent;
            let mut items = Vec::new();

            while i < lines.len() {
                // Skip blank lines between loose list items only if the next non-blank line
                // continues the same list.
                let mut lookahead = i;
                let mut saw_blank = false;
                while lookahead < lines.len() && lines[lookahead].trim().is_empty() {
                    saw_blank = true;
                    lookahead += 1;
                }
                if lookahead >= lines.len() {
                    i = lookahead;
                    break;
                }
                let Some(marker) = parse_list_marker(lines[lookahead]) else {
                    break;
                };
                if marker.ordered != ordered || marker.indent > base_indent + 1 {
                    break;
                }
                if saw_blank && marker.indent < base_indent {
                    break;
                }
                i = lookahead;

                let content_indent = marker.content_indent;
                let mut first_line_text = marker.rest;
                let mut checked = None;
                if !ordered {
                    if let Some(rest) = first_line_text.strip_prefix("[ ] ") {
                        checked = Some(false);
                        first_line_text = rest;
                    } else if let Some(rest) = first_line_text
                        .strip_prefix("[x] ")
                        .or_else(|| first_line_text.strip_prefix("[X] "))
                    {
                        checked = Some(true);
                        first_line_text = rest;
                    } else if first_line_text == "[ ]" {
                        checked = Some(false);
                        first_line_text = "";
                    } else if first_line_text == "[x]" || first_line_text == "[X]" {
                        checked = Some(true);
                        first_line_text = "";
                    }
                }

                let mut inline_lines = vec![first_line_text];
                let mut nested_lines: Vec<&str> = Vec::new();
                i += 1;

                while i < lines.len() {
                    let next = lines[i];
                    if next.trim().is_empty() {
                        // Look ahead to see if there is an indented sub-block belonging to this item
                        let mut k = i + 1;
                        while k < lines.len() && lines[k].trim().is_empty() {
                            k += 1;
                        }
                        if k < lines.len() && leading_indent(lines[k]) >= content_indent {
                            nested_lines.push("");
                            i += 1;
                            continue;
                        }
                        break;
                    }

                    let ind = leading_indent(next);
                    if ind >= content_indent {
                        let dedented = strip_up_to_spaces(next, content_indent);
                        if nested_lines.is_empty()
                            && !starts_block_inside_list(dedented)
                            && parse_list_marker(dedented).is_none()
                        {
                            inline_lines.push(dedented);
                        } else {
                            nested_lines.push(dedented);
                        }
                        i += 1;
                        continue;
                    }

                    // If indented deeper than base_indent (e.g. 2-space nested list under `1. item`),
                    // treat as nested block rather than terminating this item.
                    if ind >= base_indent + 2 && parse_list_marker(next).is_some() {
                        nested_lines.push(strip_up_to_spaces(next, ind.min(content_indent)));
                        i += 1;
                        continue;
                    }

                    // A new sibling/outer list item or other block terminates this item
                    if parse_list_marker(next).is_some()
                        || parse_fence_open(next).is_some()
                        || parse_atx_heading(next).is_some()
                        || is_thematic_break(next)
                        || is_blockquote_line(next)
                    {
                        break;
                    }

                    // If indented more than base_indent (e.g. 2-space nested list under `- item`),
                    // treat as nested block.
                    if ind > base_indent {
                        nested_lines.push(strip_up_to_spaces(next, ind.min(content_indent)));
                        i += 1;
                        continue;
                    }

                    // Lazy paragraph continuation if we haven't started nested blocks
                    if nested_lines.is_empty() {
                        inline_lines.push(next.trim_start());
                        i += 1;
                        continue;
                    }
                    break;
                }

                let joined_inline = join_paragraph_lines(&inline_lines);
                let content = parse_inlines(&joined_inline);
                let nested_blocks = if nested_lines.is_empty() {
                    Vec::new()
                } else {
                    parse_blocks(&nested_lines, depth + 1)
                };

                items.push(ListItem {
                    checked,
                    marker: if ordered {
                        Some(marker.display_marker)
                    } else {
                        None
                    },
                    content,
                    blocks: nested_blocks,
                });
            }

            blocks.push(MarkdownBlock::List { ordered, items });
            continue;
        }

        // 7. Paragraph (or Setext heading if immediately underlined by === or ---)
        let mut para_lines = Vec::new();
        let mut setext_level: Option<u8> = None;
        while i < lines.len() {
            let cur = lines[i];
            if cur.trim().is_empty() {
                break;
            }
            if !para_lines.is_empty() {
                if let Some(level) = parse_setext_underline(cur) {
                    setext_level = Some(level);
                    i += 1;
                    break;
                }
                if parse_fence_open(cur).is_some()
                    || parse_atx_heading(cur).is_some()
                    || is_thematic_break(cur)
                    || is_blockquote_line(cur)
                    || parse_list_marker(cur).is_some()
                    || (i + 1 < lines.len()
                        && looks_like_table_row(cur)
                        && parse_table_delimiter_row(lines[i + 1]).is_some())
                {
                    break;
                }
            }
            para_lines.push(cur);
            i += 1;
        }

        let joined = join_paragraph_lines(&para_lines);
        if let Some(level) = setext_level {
            blocks.push(MarkdownBlock::Heading {
                level,
                inlines: parse_inlines(joined.trim()),
            });
        } else if !joined.trim().is_empty() {
            blocks.push(MarkdownBlock::Paragraph(parse_inlines(&joined)));
        }
    }

    blocks
}

fn join_paragraph_lines(lines: &[&str]) -> String {
    let mut out = String::new();
    for (idx, line) in lines.iter().enumerate() {
        let trimmed = line.trim_start();
        if idx > 0 {
            out.push('\n');
        }
        // Clean trailing markdown hard-break markers (`\` or two trailing spaces)
        if idx + 1 < lines.len() {
            if let Some(stripped) = trimmed.strip_suffix('\\') {
                out.push_str(stripped);
            } else {
                out.push_str(trimmed.trim_end());
            }
        } else {
            out.push_str(trimmed.trim_end());
        }
    }
    out
}

fn leading_indent(line: &str) -> usize {
    let mut cols = 0;
    for ch in line.chars() {
        match ch {
            ' ' => cols += 1,
            '\t' => cols += 4,
            _ => break,
        }
    }
    cols
}

fn strip_up_to_spaces(line: &str, max_cols: usize) -> &str {
    let mut cols = 0;
    let mut byte_idx = 0;
    for (idx, ch) in line.char_indices() {
        if cols >= max_cols {
            break;
        }
        match ch {
            ' ' => {
                cols += 1;
                byte_idx = idx + 1;
            }
            '\t' => {
                cols += 4;
                byte_idx = idx + 1;
            }
            _ => break,
        }
    }
    &line[byte_idx..]
}

fn parse_fence_open(line: &str) -> Option<(char, usize, usize, String)> {
    let indent = leading_indent(line);
    if indent > 3 {
        return None;
    }
    let rest = line.trim_start_matches(' ');
    let fence_char = rest.chars().next()?;
    if fence_char != '`' && fence_char != '~' {
        return None;
    }
    let fence_len = rest.chars().take_while(|&c| c == fence_char).count();
    if fence_len < 3 {
        return None;
    }
    let info = rest[fence_len..].trim();
    // Backtick code fences cannot contain backticks in the info string (inline code).
    if fence_char == '`' && info.contains('`') {
        return None;
    }
    let lang = info
        .split_whitespace()
        .next()
        .unwrap_or_default()
        .to_string();
    Some((fence_char, fence_len, indent, lang))
}

fn is_fence_close(line: &str, fence_char: char, min_len: usize) -> bool {
    if leading_indent(line) > 3 {
        return false;
    }
    let rest = line.trim_start_matches(' ');
    let count = rest.chars().take_while(|&c| c == fence_char).count();
    count >= min_len && rest[count..].trim().is_empty()
}

fn parse_atx_heading(line: &str) -> Option<(u8, &str)> {
    if leading_indent(line) > 3 {
        return None;
    }
    let rest = line.trim_start_matches(' ');
    let hashes = rest.bytes().take_while(|&b| b == b'#').count();
    if hashes == 0 || hashes > 6 {
        return None;
    }
    let after = &rest[hashes..];
    if !after.is_empty() && !after.starts_with(' ') && !after.starts_with('\t') {
        return None;
    }
    let mut text = after.trim();
    // Strip optional closing `#` sequence preceded by whitespace
    let trimmed_end = text.trim_end_matches('#');
    if trimmed_end.len() < text.len()
        && (trimmed_end.is_empty() || trimmed_end.ends_with(' ') || trimmed_end.ends_with('\t'))
    {
        text = trimmed_end.trim_end();
    }
    Some((hashes as u8, text))
}

fn parse_setext_underline(line: &str) -> Option<u8> {
    if leading_indent(line) > 3 {
        return None;
    }
    let trimmed = line.trim();
    if trimmed.len() < 3 {
        return None;
    }
    if trimmed.bytes().all(|b| b == b'=') {
        Some(1)
    } else if trimmed.bytes().all(|b| b == b'-') {
        Some(2)
    } else {
        None
    }
}

fn is_thematic_break(line: &str) -> bool {
    if leading_indent(line) > 3 {
        return false;
    }
    let trimmed = line.trim();
    let Some(first) = trimmed.chars().next() else {
        return false;
    };
    if first != '-' && first != '*' && first != '_' {
        return false;
    }
    let mut count = 0usize;
    for ch in trimmed.chars() {
        if ch == first {
            count += 1;
        } else if ch != ' ' && ch != '\t' {
            return false;
        }
    }
    count >= 3
}

fn is_blockquote_line(line: &str) -> bool {
    leading_indent(line) <= 3 && line.trim_start_matches(' ').starts_with('>')
}

fn strip_blockquote_prefix(line: &str) -> &str {
    let trimmed = line.trim_start_matches(' ');
    let after = trimmed.strip_prefix('>').unwrap_or(trimmed);
    after.strip_prefix(' ').unwrap_or(after)
}

fn starts_block_inside_list(line: &str) -> bool {
    parse_fence_open(line).is_some()
        || parse_atx_heading(line).is_some()
        || is_thematic_break(line)
        || is_blockquote_line(line)
}

struct ParsedListMarker<'a> {
    ordered: bool,
    indent: usize,
    content_indent: usize,
    display_marker: String,
    rest: &'a str,
}

fn parse_list_marker(line: &str) -> Option<ParsedListMarker<'_>> {
    let indent = leading_indent(line);
    let trimmed = strip_up_to_spaces(line, indent);

    // Unordered: `- `, `* `, `+ `
    let mut chars = trimmed.chars();
    let first = chars.next()?;
    if matches!(first, '-' | '*' | '+') {
        let after_marker = &trimmed[first.len_utf8()..];
        if after_marker.is_empty() {
            return Some(ParsedListMarker {
                ordered: false,
                indent,
                content_indent: indent + 2,
                display_marker: "•".to_string(),
                rest: "",
            });
        }
        if after_marker.starts_with(' ') || after_marker.starts_with('\t') {
            let spaces = leading_indent(after_marker);
            let rest = strip_up_to_spaces(after_marker, spaces.min(4));
            return Some(ParsedListMarker {
                ordered: false,
                indent,
                content_indent: indent + 1 + spaces.clamp(1, 4),
                display_marker: "•".to_string(),
                rest,
            });
        }
        return None;
    }

    // Ordered: `1. ` or `1) ` (up to 9 digits per CommonMark)
    let digit_len = trimmed.bytes().take_while(|b| b.is_ascii_digit()).count();
    if digit_len == 0 || digit_len > 9 {
        return None;
    }
    let after_digits = &trimmed[digit_len..];
    let punct = after_digits.as_bytes().first().copied()?;
    if punct != b'.' && punct != b')' {
        return None;
    }
    let after_punct = &after_digits[1..];
    if after_punct.is_empty() {
        return Some(ParsedListMarker {
            ordered: true,
            indent,
            content_indent: indent + digit_len + 2,
            display_marker: format!("{}.", &trimmed[..digit_len]),
            rest: "",
        });
    }
    if after_punct.starts_with(' ') || after_punct.starts_with('\t') {
        let spaces = leading_indent(after_punct);
        let rest = strip_up_to_spaces(after_punct, spaces.min(4));
        return Some(ParsedListMarker {
            ordered: true,
            indent,
            content_indent: indent + digit_len + 1 + spaces.clamp(1, 4),
            display_marker: format!("{}.", &trimmed[..digit_len]),
            rest,
        });
    }

    None
}

fn looks_like_table_row(line: &str) -> bool {
    let trimmed = line.trim();
    if trimmed.is_empty() {
        return false;
    }
    // Must contain at least one unescaped `|` outside backticks
    let bytes = trimmed.as_bytes();
    let mut i = 0;
    let mut in_code = false;
    while i < bytes.len() {
        if bytes[i] == b'\\' && !in_code {
            i += 2;
            continue;
        }
        if bytes[i] == b'`' {
            in_code = !in_code;
            i += 1;
            continue;
        }
        if bytes[i] == b'|' && !in_code {
            return true;
        }
        i += 1;
    }
    false
}

fn split_table_row(line: &str) -> Vec<String> {
    let mut s = line.trim();
    if let Some(stripped) = s.strip_prefix('|') {
        s = stripped;
    }
    if s.ends_with('|') && !s.ends_with("\\|") {
        s = &s[..s.len() - 1];
    }

    let mut cells = Vec::new();
    let mut current = String::new();
    let mut chars = s.chars().peekable();
    let mut in_code = false;

    while let Some(ch) = chars.next() {
        if ch == '\\' && !in_code && chars.peek() == Some(&'|') {
            chars.next();
            current.push('|');
            continue;
        }
        if ch == '`' {
            in_code = !in_code;
            current.push(ch);
            continue;
        }
        if ch == '|' && !in_code {
            cells.push(std::mem::take(&mut current));
            continue;
        }
        current.push(ch);
    }
    cells.push(current);
    cells
}

fn parse_table_delimiter_row(line: &str) -> Option<Vec<TableAlign>> {
    if !looks_like_table_row(line) {
        return None;
    }
    let cells = split_table_row(line);
    if cells.is_empty() {
        return None;
    }
    let mut alignments = Vec::with_capacity(cells.len());
    for raw in cells {
        let cell = raw.trim();
        if cell.is_empty() {
            return None;
        }
        let left_colon = cell.starts_with(':');
        let right_colon = cell.ends_with(':');
        let without_left = cell.strip_prefix(':').unwrap_or(cell);
        let inner = without_left.strip_suffix(':').unwrap_or(without_left);
        if inner.is_empty() || !inner.bytes().all(|b| b == b'-') {
            return None;
        }
        let align = match (left_colon, right_colon) {
            (true, true) => TableAlign::Center,
            (false, true) => TableAlign::Right,
            _ => TableAlign::Left,
        };
        alignments.push(align);
    }
    Some(alignments)
}

// ---------------------------------------------------------------------------
// Inline Parser
// ---------------------------------------------------------------------------

pub fn parse_inlines(input: &str) -> Vec<InlineNode> {
    parse_inlines_depth(input, 0)
}

fn parse_inlines_depth(input: &str, depth: usize) -> Vec<InlineNode> {
    if input.is_empty() {
        return Vec::new();
    }
    if depth >= MAX_NESTING_DEPTH {
        return vec![InlineNode::Text(input.to_string())];
    }

    let mut nodes: Vec<InlineNode> = Vec::new();
    let mut text_buf = String::new();
    let bytes = input.as_bytes();
    let len = input.len();
    let mut i = 0;

    let flush_text = |buf: &mut String, out: &mut Vec<InlineNode>| {
        if !buf.is_empty() {
            out.push(InlineNode::Text(std::mem::take(buf)));
        }
    };

    while i < len {
        let b = bytes[i];

        // Newline inside paragraph -> HardBreak
        if b == b'\n' {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::HardBreak);
            i += 1;
            continue;
        }

        // Backslash escape for ASCII punctuation
        if b == b'\\' && i + 1 < len {
            let next_b = bytes[i + 1];
            if next_b.is_ascii_punctuation() {
                text_buf.push(next_b as char);
                i += 2;
                continue;
            }
        }

        // Inline code span (1+ backticks)
        if b == b'`' {
            let tick_count = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some((code_content, next_i)) = parse_code_span(input, i, tick_count) {
                flush_text(&mut text_buf, &mut nodes);
                nodes.push(InlineNode::Code(code_content));
                i = next_i;
                continue;
            }
            // Unclosed backtick run -> literal text
            text_buf.push_str(&input[i..i + tick_count]);
            i += tick_count;
            continue;
        }

        // Image: ![alt](url)
        if b == b'!'
            && i + 1 < len
            && bytes[i + 1] == b'['
            && let Some((alt, url, next_i)) = parse_link_or_image(input, i + 1)
        {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::Image {
                alt: alt.to_string(),
                url,
            });
            i = next_i;
            continue;
        }

        // Link: [label](url)
        if b == b'['
            && let Some((label, url, next_i)) = parse_link_or_image(input, i)
        {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::Link {
                label: parse_inlines_depth(label, depth + 1),
                url,
            });
            i = next_i;
            continue;
        }

        // Angle-bracket autolink: <https://...> or <mailto:...>
        if b == b'<'
            && let Some((url, next_i)) = parse_angle_autolink(input, i)
        {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::Link {
                label: vec![InlineNode::Text(url.clone())],
                url,
            });
            i = next_i;
            continue;
        }

        // Bare URL autolink: https://... or http://...
        if (input[i..].starts_with("https://") || input[i..].starts_with("http://"))
            && can_start_bare_url(input, i)
            && let Some((url, next_i)) = parse_bare_url(input, i)
        {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::Link {
                label: vec![InlineNode::Text(url.clone())],
                url,
            });
            i = next_i;
            continue;
        }

        // Strikethrough: ~~text~~
        if b == b'~'
            && i + 1 < len
            && bytes[i + 1] == b'~'
            && let Some((inner, next_i)) = parse_delimited(input, i, "~~", false)
        {
            flush_text(&mut text_buf, &mut nodes);
            nodes.push(InlineNode::Strikethrough(parse_inlines_depth(
                inner,
                depth + 1,
            )));
            i = next_i;
            continue;
        }

        // Bold + Italic: ***text*** or ___text___
        if (b == b'*' || b == b'_') && i + 2 < len && bytes[i + 1] == b && bytes[i + 2] == b {
            let delim = if b == b'*' { "***" } else { "___" };
            let word_guard = b == b'_';
            if let Some((inner, next_i)) = parse_delimited(input, i, delim, word_guard) {
                flush_text(&mut text_buf, &mut nodes);
                nodes.push(InlineNode::Strong(vec![InlineNode::Emphasis(
                    parse_inlines_depth(inner, depth + 1),
                )]));
                i = next_i;
                continue;
            }
        }

        // Bold: **text** or __text__
        if (b == b'*' || b == b'_') && i + 1 < len && bytes[i + 1] == b {
            let delim = if b == b'*' { "**" } else { "__" };
            let word_guard = b == b'_';
            if let Some((inner, next_i)) = parse_delimited(input, i, delim, word_guard) {
                flush_text(&mut text_buf, &mut nodes);
                nodes.push(InlineNode::Strong(parse_inlines_depth(inner, depth + 1)));
                i = next_i;
                continue;
            }
        }

        // Italic: *text* or _text_
        if b == b'*' || b == b'_' {
            let delim = if b == b'*' { "*" } else { "_" };
            let word_guard = b == b'_';
            if let Some((inner, next_i)) = parse_delimited(input, i, delim, word_guard) {
                flush_text(&mut text_buf, &mut nodes);
                nodes.push(InlineNode::Emphasis(parse_inlines_depth(inner, depth + 1)));
                i = next_i;
                continue;
            }
        }

        // Default: advance one full UTF-8 char
        let ch = input[i..].chars().next().unwrap();
        text_buf.push(ch);
        i += ch.len_utf8();
    }

    flush_text(&mut text_buf, &mut nodes);
    nodes
}

fn parse_code_span(input: &str, start: usize, tick_count: usize) -> Option<(String, usize)> {
    let bytes = input.as_bytes();
    let content_start = start + tick_count;
    let mut i = content_start;
    while i < bytes.len() {
        if bytes[i] == b'`' {
            let run = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if run == tick_count {
                let raw = &input[content_start..i];
                // CommonMark: strip one leading and one trailing space if both present
                // and the content is not all spaces.
                let cleaned = if raw.len() >= 2
                    && raw.starts_with(' ')
                    && raw.ends_with(' ')
                    && raw.bytes().any(|c| c != b' ')
                {
                    &raw[1..raw.len() - 1]
                } else {
                    raw
                };
                return Some((cleaned.replace('\n', " "), i + tick_count));
            }
            i += run;
        } else {
            i += 1;
        }
    }
    None
}

fn parse_link_or_image(input: &str, open_bracket: usize) -> Option<(&str, String, usize)> {
    let bytes = input.as_bytes();
    if bytes.get(open_bracket) != Some(&b'[') {
        return None;
    }

    // Find matching `]` allowing nested `[...]` and inline code spans
    let mut i = open_bracket + 1;
    let mut bracket_depth = 1usize;
    let mut close_bracket = None;

    while i < bytes.len() {
        match bytes[i] {
            b'\\' if i + 1 < bytes.len() => i += 2,
            b'`' => {
                let ticks = bytes[i..].iter().take_while(|&&c| c == b'`').count();
                if let Some((_, next_i)) = parse_code_span(input, i, ticks) {
                    i = next_i;
                } else {
                    i += ticks;
                }
            }
            b'[' => {
                bracket_depth += 1;
                i += 1;
            }
            b']' => {
                bracket_depth -= 1;
                if bracket_depth == 0 {
                    close_bracket = Some(i);
                    break;
                }
                i += 1;
            }
            _ => i += 1,
        }
    }

    let close_bracket = close_bracket?;
    if bytes.get(close_bracket + 1) != Some(&b'(') {
        return None;
    }

    let label = &input[open_bracket + 1..close_bracket];
    let mut j = close_bracket + 2;
    while j < bytes.len() && bytes[j].is_ascii_whitespace() {
        j += 1;
    }
    if j >= bytes.len() {
        return None;
    }

    // Support `<url with spaces>` or balanced-paren bare URL with optional `"title"`
    let (url_raw, close_paren) = if bytes[j] == b'<' {
        let url_start = j + 1;
        let close_angle = input[url_start..].find('>')? + url_start;
        let mut k = close_angle + 1;
        while k < bytes.len() && bytes[k] != b')' {
            k += 1;
        }
        if k >= bytes.len() {
            return None;
        }
        (&input[url_start..close_angle], k)
    } else {
        let url_start = j;
        let mut paren_depth = 0usize;
        let mut url_end = None;
        let mut close_paren = None;
        while j < bytes.len() {
            match bytes[j] {
                b'\\' if j + 1 < bytes.len() => j += 2,
                b'(' => {
                    paren_depth += 1;
                    j += 1;
                }
                b')' => {
                    if paren_depth == 0 {
                        if url_end.is_none() {
                            url_end = Some(j);
                        }
                        close_paren = Some(j);
                        break;
                    }
                    paren_depth -= 1;
                    j += 1;
                }
                b if b.is_ascii_whitespace() && paren_depth == 0 => {
                    if url_end.is_none() {
                        url_end = Some(j);
                    }
                    j += 1;
                }
                _ => j += 1,
            }
        }
        let close_paren = close_paren?;
        let url_end = url_end.unwrap_or(close_paren);
        (&input[url_start..url_end], close_paren)
    };

    let url = url_raw.trim().to_string();
    if url.is_empty() {
        return None;
    }
    Some((label, url, close_paren + 1))
}

fn parse_angle_autolink(input: &str, start: usize) -> Option<(String, usize)> {
    let rest = &input[start + 1..];
    let close = rest.find('>')?;
    let candidate = &rest[..close];
    if candidate.contains(char::is_whitespace) || candidate.contains('<') {
        return None;
    }
    if candidate.starts_with("https://")
        || candidate.starts_with("http://")
        || candidate.starts_with("mailto:")
    {
        Some((candidate.to_string(), start + 1 + close + 1))
    } else {
        None
    }
}

fn can_start_bare_url(input: &str, start: usize) -> bool {
    if start == 0 {
        return true;
    }
    let Some(prev) = input[..start].chars().next_back() else {
        return true;
    };
    prev.is_whitespace() || matches!(prev, '(' | '[' | '{' | '<' | ':' | ',')
}

fn parse_bare_url(input: &str, start: usize) -> Option<(String, usize)> {
    let rest = &input[start..];
    let mut end = 0;
    for (idx, ch) in rest.char_indices() {
        if ch.is_whitespace() || matches!(ch, '<' | '>' | '"' | '\'') {
            break;
        }
        end = idx + ch.len_utf8();
    }
    if end == 0 {
        return None;
    }
    let mut candidate = &rest[..end];
    // Trim trailing sentence punctuation and unmatched closing parens/brackets
    while let Some(last) = candidate.chars().next_back() {
        let should_trim = match last {
            '.' | ',' | ';' | ':' | '!' | '?' => true,
            ')' => {
                candidate.chars().filter(|&c| c == ')').count()
                    > candidate.chars().filter(|&c| c == '(').count()
            }
            ']' => {
                candidate.chars().filter(|&c| c == ']').count()
                    > candidate.chars().filter(|&c| c == '[').count()
            }
            _ => false,
        };
        if should_trim {
            candidate = &candidate[..candidate.len() - last.len_utf8()];
        } else {
            break;
        }
    }
    if candidate.len() <= "http://".len() {
        return None;
    }
    Some((candidate.to_string(), start + candidate.len()))
}

fn parse_delimited<'a>(
    input: &'a str,
    start: usize,
    delim: &str,
    word_guard: bool,
) -> Option<(&'a str, usize)> {
    let dlen = delim.len();
    let dbyte = delim.as_bytes()[0];
    if !input[start..].starts_with(delim) {
        return None;
    }

    // For `_` / `__` / `___`, don't open in the middle of an identifier (e.g. `foo_bar_baz`).
    if word_guard
        && start > 0
        && input[..start]
            .chars()
            .next_back()
            .is_some_and(char::is_alphanumeric)
    {
        return None;
    }

    let content_start = start + dlen;
    let first_after = input[content_start..].chars().next()?;
    // Opening delimiter cannot be followed immediately by whitespace or the same delimiter char.
    if first_after.is_whitespace() || first_after == dbyte as char {
        return None;
    }

    let bytes = input.as_bytes();
    let mut i = content_start;
    while i + dlen <= bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() {
            i += 2;
            continue;
        }
        // Skip inline code spans so `*` inside `` `a * b` `` doesn't close emphasis
        if bytes[i] == b'`' {
            let ticks = bytes[i..].iter().take_while(|&&c| c == b'`').count();
            if let Some((_, next_i)) = parse_code_span(input, i, ticks) {
                i = next_i;
                continue;
            }
            i += ticks;
            continue;
        }

        if input[i..].starts_with(delim) {
            let prev_char = input[content_start..i].chars().next_back();
            let next_char = input[i + dlen..].chars().next();
            let valid_prev = prev_char.is_some_and(|c| !c.is_whitespace());
            let valid_word = !word_guard || !next_char.is_some_and(char::is_alphanumeric);
            // For single `*` or `_`, avoid matching the start of a `**` / `__` pair unless
            // we are closing the outer delimiter right next to an inner one (e.g. `***`).
            let not_double_collision = if dlen == 1 {
                next_char != Some(dbyte as char)
            } else {
                true
            };
            if valid_prev && valid_word && not_double_collision {
                return Some((&input[content_start..i], i + dlen));
            }
        }

        let ch = input[i..].chars().next().unwrap();
        i += ch.len_utf8();
    }

    None
}

// ---------------------------------------------------------------------------
// Flattening Inline AST into GPUI StyledText / InteractiveText Runs
// ---------------------------------------------------------------------------

#[derive(Clone, Default)]
struct InlineStyleState {
    bold: bool,
    italic: bool,
    strikethrough: bool,
    code: bool,
    in_link: bool,
}

impl InlineStyleState {
    fn to_highlight(&self) -> Option<HighlightStyle> {
        if !self.bold && !self.italic && !self.strikethrough && !self.code && !self.in_link {
            return None;
        }
        let mut style = HighlightStyle::default();
        if self.bold {
            style.font_weight = Some(FontWeight::BOLD);
        }
        if self.italic {
            style.font_style = Some(FontStyle::Italic);
        }
        if self.strikethrough {
            style.strikethrough = Some(StrikethroughStyle {
                thickness: px(1.),
                color: Some(rgb(theme::TEXT_MUTED).into()),
            });
            style.color = Some(rgb(theme::TEXT_MUTED).into());
        }
        if self.code {
            style.color = Some(rgb(theme::CODE_INLINE_FG).into());
            style.background_color = Some(rgb(theme::CODE_INLINE_BG).into());
        }
        if self.in_link {
            style.color = Some(rgb(theme::ACCENT_BLUE).into());
            style.underline = Some(UnderlineStyle {
                thickness: px(1.),
                color: Some(rgb(theme::ACCENT_BLUE).into()),
                wavy: false,
            });
        }
        Some(style)
    }
}

pub fn flatten_inlines(
    nodes: &[InlineNode],
    mono_family: &SharedString,
    base_bold: bool,
) -> FlattenedInlines {
    let mut out = FlattenedInlines {
        text: String::new(),
        highlights: Vec::new(),
        font_overrides: Vec::new(),
        links: Vec::new(),
    };
    let state = InlineStyleState {
        bold: base_bold,
        ..Default::default()
    };
    flatten_nodes(nodes, &state, mono_family, &mut out);
    out
}

fn flatten_nodes(
    nodes: &[InlineNode],
    state: &InlineStyleState,
    mono_family: &SharedString,
    out: &mut FlattenedInlines,
) {
    for node in nodes {
        match node {
            InlineNode::Text(s) => {
                if s.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(s);
                let end = out.text.len();
                if let Some(hl) = state.to_highlight() {
                    out.highlights.push((start..end, hl));
                }
            }
            InlineNode::HardBreak => {
                out.text.push('\n');
            }
            InlineNode::Code(code) => {
                if code.is_empty() {
                    continue;
                }
                let start = out.text.len();
                out.text.push_str(code);
                let end = out.text.len();
                let mut code_state = state.clone();
                code_state.code = true;
                if let Some(hl) = code_state.to_highlight() {
                    out.highlights.push((start..end, hl));
                }
                out.font_overrides.push((start..end, mono_family.clone()));
            }
            InlineNode::Strong(children) => {
                let mut next = state.clone();
                next.bold = true;
                flatten_nodes(children, &next, mono_family, out);
            }
            InlineNode::Emphasis(children) => {
                let mut next = state.clone();
                next.italic = true;
                flatten_nodes(children, &next, mono_family, out);
            }
            InlineNode::Strikethrough(children) => {
                let mut next = state.clone();
                next.strikethrough = true;
                flatten_nodes(children, &next, mono_family, out);
            }
            InlineNode::Link { label, url } => {
                let link_start = out.text.len();
                let mut next = state.clone();
                next.in_link = true;
                if label.is_empty() {
                    out.text.push_str(url);
                    let link_end = out.text.len();
                    if let Some(hl) = next.to_highlight() {
                        out.highlights.push((link_start..link_end, hl));
                    }
                    out.links.push((link_start..link_end, url.clone()));
                } else {
                    flatten_nodes(label, &next, mono_family, out);
                    let link_end = out.text.len();
                    if link_end > link_start {
                        out.links.push((link_start..link_end, url.clone()));
                    }
                }
            }
            InlineNode::Image { alt, url } => {
                let display = if alt.trim().is_empty() {
                    url.as_str()
                } else {
                    alt.as_str()
                };
                let start = out.text.len();
                out.text.push_str(display);
                let end = out.text.len();
                if end > start {
                    let mut next = state.clone();
                    next.in_link = true;
                    if let Some(hl) = next.to_highlight() {
                        out.highlights.push((start..end, hl));
                    }
                    out.links.push((start..end, url.clone()));
                }
            }
        }
    }
}

pub fn is_safe_open_url(url: &str) -> bool {
    let lower = url.trim().to_ascii_lowercase();
    lower.starts_with("https://")
        || lower.starts_with("http://")
        || lower.starts_with("mailto:")
        || lower.starts_with("file://")
}

// ---------------------------------------------------------------------------
// GPUI Markdown Element Renderer
// ---------------------------------------------------------------------------

pub fn render_markdown(
    content: &str,
    mono_font: Font,
    pane_key: u64,
    msg_idx: usize,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    let blocks = parse_markdown(content);
    let mono_family: SharedString = mono_font.family.clone();
    let mut id_counter = pane_key
        .wrapping_mul(1_000_003)
        .wrapping_add((msg_idx as u64).wrapping_mul(10_007));

    div()
        .w_full()
        .min_w(px(0.))
        .flex()
        .flex_col()
        .gap_2p5()
        .children(
            blocks
                .into_iter()
                .map(|block| render_block(block, &mono_font, &mono_family, 0, &mut id_counter, cx)),
        )
        .into_any_element()
}

fn next_id(counter: &mut u64) -> u64 {
    let id = *counter;
    *counter = counter.wrapping_add(1);
    id
}

fn render_inline_element(
    inlines: &[InlineNode],
    mono_family: &SharedString,
    base_bold: bool,
    id_counter: &mut u64,
) -> AnyElement {
    let flattened = flatten_inlines(inlines, mono_family, base_bold);
    if flattened.text.is_empty() {
        return div().into_any_element();
    }

    let mut styled = StyledText::new(flattened.text);
    if !flattened.highlights.is_empty() {
        styled = styled.with_highlights(flattened.highlights);
    }
    if !flattened.font_overrides.is_empty() {
        styled = styled.with_font_family_overrides(flattened.font_overrides);
    }

    if flattened.links.is_empty() {
        styled.into_any_element()
    } else {
        let elem_id = next_id(id_counter);
        let ranges: Vec<Range<usize>> = flattened.links.iter().map(|(r, _)| r.clone()).collect();
        let urls: Vec<String> = flattened.links.into_iter().map(|(_, u)| u).collect();
        InteractiveText::new(("md-link-text", elem_id), styled)
            .on_click(ranges, move |range_ix, _window, cx| {
                if let Some(url) = urls.get(range_ix)
                    && is_safe_open_url(url)
                {
                    cx.open_url(url);
                }
            })
            .into_any_element()
    }
}

fn render_block(
    block: MarkdownBlock,
    mono_font: &Font,
    mono_family: &SharedString,
    list_depth: usize,
    id_counter: &mut u64,
    cx: &mut Context<XqcodeApp>,
) -> AnyElement {
    match block {
        MarkdownBlock::Heading { level, inlines } => {
            let (font_size, weight, color, pt, pb, bottom_border) = match level {
                1 => (
                    px(18.5),
                    FontWeight::BOLD,
                    theme::TEXT_PRIMARY,
                    px(6.),
                    px(5.),
                    true,
                ),
                2 => (
                    px(16.),
                    FontWeight::BOLD,
                    theme::TEXT_PRIMARY,
                    px(5.),
                    px(2.),
                    false,
                ),
                3 => (
                    px(14.5),
                    FontWeight::SEMIBOLD,
                    theme::TEXT_PRIMARY,
                    px(4.),
                    px(1.),
                    false,
                ),
                4 => (
                    px(13.5),
                    FontWeight::SEMIBOLD,
                    theme::TEXT_PRIMARY,
                    px(3.),
                    px(0.),
                    false,
                ),
                5 => (
                    px(13.),
                    FontWeight::SEMIBOLD,
                    theme::TEXT_SECONDARY,
                    px(2.),
                    px(0.),
                    false,
                ),
                _ => (
                    px(12.5),
                    FontWeight::SEMIBOLD,
                    theme::TEXT_MUTED,
                    px(2.),
                    px(0.),
                    false,
                ),
            };
            let content = render_inline_element(&inlines, mono_family, true, id_counter);
            let mut el = div()
                .w_full()
                .min_w(px(0.))
                .pt(pt)
                .pb(pb)
                .text_size(font_size)
                .line_height(relative(1.35))
                .font_weight(weight)
                .text_color(rgb(color));
            if bottom_border {
                el = el.border_b_1().border_color(rgb(theme::BORDER_HAIRLINE));
            }
            el.child(content).into_any_element()
        }

        MarkdownBlock::Paragraph(inlines) => {
            let content = render_inline_element(&inlines, mono_family, false, id_counter);
            div()
                .w_full()
                .min_w(px(0.))
                .text_size(px(13.5))
                .line_height(relative(1.55))
                .text_color(rgb(theme::TEXT_PRIMARY))
                .child(content)
                .into_any_element()
        }

        MarkdownBlock::CodeBlock { lang, code } => {
            let copy_id = next_id(id_counter);
            let code_for_copy = code.clone();
            let is_diff = lang.eq_ignore_ascii_case("diff") || lang.eq_ignore_ascii_case("patch");
            let header_label = if lang.is_empty() {
                "code".to_string()
            } else {
                lang
            };
            let code_lines: Vec<String> = if code.is_empty() {
                vec![" ".to_string()]
            } else {
                code.split('\n')
                    .map(|l| {
                        if l.is_empty() {
                            " ".to_string()
                        } else {
                            l.to_string()
                        }
                    })
                    .collect()
            };

            div()
                .w_full()
                .min_w(px(0.))
                .rounded(px(8.))
                .bg(rgb(theme::BG_CHROME))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(
                    div()
                        .h(px(28.))
                        .px_3()
                        .bg(rgb(theme::BG_SURFACE))
                        .border_b_1()
                        .border_color(rgb(theme::BORDER_HAIRLINE))
                        .flex()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .child(header_label),
                        )
                        .child(
                            div()
                                .id(("copy-code", copy_id))
                                .px_1p5()
                                .py_0p5()
                                .rounded(px(4.))
                                .text_size(px(11.))
                                .text_color(rgb(theme::TEXT_MUTED))
                                .hover(|s| {
                                    s.bg(rgb(theme::BG_ELEVATED))
                                        .text_color(rgb(theme::TEXT_PRIMARY))
                                })
                                .cursor_pointer()
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.copy_text(code_for_copy.clone(), "code block", cx);
                                }))
                                .child("Copy"),
                        ),
                )
                .child(
                    div()
                        .id(("code-scroll", copy_id))
                        .w_full()
                        .min_w(px(0.))
                        .overflow_x_scroll()
                        .px_3()
                        .py_2p5()
                        .font(mono_font.clone())
                        .text_size(px(12.))
                        .line_height(relative(1.5))
                        .text_color(rgb(theme::TEXT_PRIMARY))
                        .flex()
                        .flex_col()
                        .children(code_lines.into_iter().map(|line| {
                            if is_diff {
                                let (bg, fg) = if line.starts_with("@@") {
                                    (Some(theme::DIFF_HUNK_BG), theme::DIFF_HUNK_TEXT)
                                } else if line.starts_with('+') && !line.starts_with("+++") {
                                    (Some(theme::DIFF_ADD_BG), theme::DIFF_ADD_TEXT)
                                } else if line.starts_with('-') && !line.starts_with("---") {
                                    (Some(theme::DIFF_DEL_BG), theme::DIFF_DEL_TEXT)
                                } else {
                                    (None, theme::TEXT_PRIMARY)
                                };
                                let mut row = div().w_full().min_w(px(0.)).text_color(rgb(fg));
                                if let Some(bg_hex) = bg {
                                    row = row.bg(rgb(bg_hex)).rounded(px(2.)).px_1();
                                }
                                row.child(line)
                            } else {
                                div().w_full().min_w(px(0.)).child(line)
                            }
                        })),
                )
                .into_any_element()
        }

        MarkdownBlock::BlockQuote(inner_blocks) => div()
            .w_full()
            .min_w(px(0.))
            .pl_2()
            .py_1()
            .flex()
            .flex_row()
            .gap_2p5()
            .child(
                div()
                    .w(px(3.))
                    .flex_shrink_0()
                    .rounded_full()
                    .bg(rgb(theme::BLOCKQUOTE_BAR)),
            )
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.))
                    .flex()
                    .flex_col()
                    .gap_1p5()
                    .text_color(rgb(theme::TEXT_SECONDARY))
                    .children(inner_blocks.into_iter().map(|b| {
                        render_block(b, mono_font, mono_family, list_depth, id_counter, cx)
                    })),
            )
            .into_any_element(),

        MarkdownBlock::List { ordered, items } => {
            let bullet = match list_depth {
                0 => "•",
                1 => "◦",
                _ => "▪",
            };
            div()
                .w_full()
                .min_w(px(0.))
                .pl(if list_depth == 0 { px(4.) } else { px(8.) })
                .flex()
                .flex_col()
                .gap_1p5()
                .children(items.into_iter().enumerate().map(|(idx, item)| {
                    let marker_el = if let Some(checked) = item.checked {
                        div()
                            .w(px(15.))
                            .h(px(15.))
                            .mt(px(3.))
                            .flex_shrink_0()
                            .rounded(px(4.))
                            .border_1()
                            .border_color(if checked {
                                rgb(theme::STATUS_DONE)
                            } else {
                                rgb(theme::BORDER_SUBTLE)
                            })
                            .bg(if checked {
                                rgb(theme::DIFF_ADD_BG)
                            } else {
                                rgb(theme::BG_SURFACE)
                            })
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_size(px(10.))
                            .font_weight(FontWeight::BOLD)
                            .text_color(rgb(theme::STATUS_DONE))
                            .child(if checked { "✓" } else { "" })
                            .into_any_element()
                    } else {
                        let label = if ordered {
                            item.marker.unwrap_or_else(|| format!("{}.", idx + 1))
                        } else {
                            bullet.to_string()
                        };
                        div()
                            .min_w(if ordered { px(20.) } else { px(12.) })
                            .flex_shrink_0()
                            .text_size(px(13.5))
                            .line_height(relative(1.55))
                            .text_color(rgb(theme::TEXT_MUTED))
                            .child(label)
                            .into_any_element()
                    };

                    let item_text =
                        render_inline_element(&item.content, mono_family, false, id_counter);
                    let mut body = div().flex_1().min_w(px(0.)).flex().flex_col().gap_1p5();

                    if !item.content.is_empty() {
                        body = body.child(
                            div()
                                .w_full()
                                .min_w(px(0.))
                                .text_size(px(13.5))
                                .line_height(relative(1.55))
                                .text_color(rgb(theme::TEXT_PRIMARY))
                                .child(item_text),
                        );
                    }

                    for sub_block in item.blocks {
                        body = body.child(render_block(
                            sub_block,
                            mono_font,
                            mono_family,
                            list_depth + 1,
                            id_counter,
                            cx,
                        ));
                    }

                    div()
                        .w_full()
                        .min_w(px(0.))
                        .flex()
                        .flex_row()
                        .items_start()
                        .gap_2()
                        .child(marker_el)
                        .child(body)
                }))
                .into_any_element()
        }

        MarkdownBlock::Table {
            headers,
            alignments,
            rows,
        } => {
            let align_cell = |col_idx: usize| -> TableAlign {
                alignments.get(col_idx).copied().unwrap_or(TableAlign::Left)
            };

            let header_row = div()
                .w_full()
                .min_w(px(0.))
                .bg(rgb(theme::BG_SURFACE))
                .border_b_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .flex()
                .flex_row()
                .children(headers.into_iter().enumerate().map(|(c_idx, cell)| {
                    let content = render_inline_element(&cell, mono_family, true, id_counter);
                    let mut cell_div = div()
                        .flex_1()
                        .min_w(px(0.))
                        .px_3()
                        .py_2()
                        .flex()
                        .flex_row()
                        .text_size(px(12.5))
                        .line_height(relative(1.4))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(theme::TEXT_PRIMARY));
                    cell_div = match align_cell(c_idx) {
                        TableAlign::Left => cell_div.justify_start(),
                        TableAlign::Center => cell_div.justify_center(),
                        TableAlign::Right => cell_div.justify_end(),
                    };
                    if c_idx > 0 {
                        cell_div = cell_div
                            .border_l_1()
                            .border_color(rgb(theme::BORDER_HAIRLINE));
                    }
                    cell_div.child(content)
                }));

            let body_rows: Vec<AnyElement> = rows
                .into_iter()
                .enumerate()
                .map(|(r_idx, row)| {
                    let mut row_div = div()
                        .w_full()
                        .min_w(px(0.))
                        .bg(if r_idx % 2 == 1 {
                            rgb(theme::BG_CHROME)
                        } else {
                            rgb(theme::BG_CANVAS)
                        })
                        .flex()
                        .flex_row();
                    if r_idx > 0 {
                        row_div = row_div
                            .border_t_1()
                            .border_color(rgb(theme::BORDER_HAIRLINE));
                    }
                    row_div
                        .children(row.into_iter().enumerate().map(|(c_idx, cell)| {
                            let content =
                                render_inline_element(&cell, mono_family, false, id_counter);
                            let mut cell_div = div()
                                .flex_1()
                                .min_w(px(0.))
                                .px_3()
                                .py_1p5()
                                .flex()
                                .flex_row()
                                .text_size(px(12.5))
                                .line_height(relative(1.45))
                                .text_color(rgb(theme::TEXT_PRIMARY));
                            cell_div = match align_cell(c_idx) {
                                TableAlign::Left => cell_div.justify_start(),
                                TableAlign::Center => cell_div.justify_center(),
                                TableAlign::Right => cell_div.justify_end(),
                            };
                            if c_idx > 0 {
                                cell_div = cell_div
                                    .border_l_1()
                                    .border_color(rgb(theme::BORDER_HAIRLINE));
                            }
                            cell_div.child(content)
                        }))
                        .into_any_element()
                })
                .collect();

            div()
                .w_full()
                .min_w(px(0.))
                .rounded(px(8.))
                .border_1()
                .border_color(rgb(theme::BORDER_HAIRLINE))
                .overflow_hidden()
                .flex()
                .flex_col()
                .child(header_row)
                .children(body_rows)
                .into_any_element()
        }

        MarkdownBlock::ThematicBreak => div()
            .w_full()
            .h(px(1.))
            .my_1()
            .bg(rgb(theme::BORDER_HAIRLINE))
            .into_any_element(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mono() -> SharedString {
        SharedString::from("MesloLGS NF")
    }

    fn assert_valid_flattened(flat: &FlattenedInlines) {
        let mut last_hl_end = 0usize;
        for (range, _) in &flat.highlights {
            assert!(range.start <= range.end, "inverted highlight range");
            assert!(range.end <= flat.text.len(), "highlight out of bounds");
            assert!(
                flat.text.is_char_boundary(range.start),
                "highlight start not char boundary"
            );
            assert!(
                flat.text.is_char_boundary(range.end),
                "highlight end not char boundary"
            );
            assert!(
                range.start >= last_hl_end,
                "overlapping/unsorted highlights: prev_end={last_hl_end}, start={}",
                range.start
            );
            last_hl_end = range.end;
        }
        let mut last_font_end = 0usize;
        for (range, _) in &flat.font_overrides {
            assert!(range.start <= range.end);
            assert!(range.end <= flat.text.len());
            assert!(flat.text.is_char_boundary(range.start));
            assert!(flat.text.is_char_boundary(range.end));
            assert!(range.start >= last_font_end);
            last_font_end = range.end;
        }
        for (range, _) in &flat.links {
            assert!(range.start <= range.end);
            assert!(range.end <= flat.text.len());
            assert!(flat.text.is_char_boundary(range.start));
            assert!(flat.text.is_char_boundary(range.end));
        }
    }

    #[test]
    fn parses_headings_paragraphs_and_thematic_breaks() {
        let md =
            "# Title ##\n\n## Subtitle with `code`\n\nHello **world**!\n\n---\n\nSetext H2\n---";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 5);
        assert_eq!(
            blocks[0],
            MarkdownBlock::Heading {
                level: 1,
                inlines: vec![InlineNode::Text("Title".into())],
            }
        );
        assert_eq!(
            blocks[1],
            MarkdownBlock::Heading {
                level: 2,
                inlines: vec![
                    InlineNode::Text("Subtitle with ".into()),
                    InlineNode::Code("code".into()),
                ],
            }
        );
        assert_eq!(
            blocks[2],
            MarkdownBlock::Paragraph(vec![
                InlineNode::Text("Hello ".into()),
                InlineNode::Strong(vec![InlineNode::Text("world".into())]),
                InlineNode::Text("!".into()),
            ])
        );
        assert_eq!(blocks[3], MarkdownBlock::ThematicBreak);
        assert_eq!(
            blocks[4],
            MarkdownBlock::Heading {
                level: 2,
                inlines: vec![InlineNode::Text("Setext H2".into())],
            }
        );
    }

    #[test]
    fn parses_inline_styles_and_preserves_snake_case_identifiers() {
        let inlines = parse_inlines(
            "Use `render_markdown` with **bold**, *italic*, ***both***, ~~old~~, and render_assistant_markdown plus 2 * 3 * 4.",
        );
        let flat = flatten_inlines(&inlines, &mono(), false);
        assert_valid_flattened(&flat);
        assert_eq!(
            flat.text,
            "Use render_markdown with bold, italic, both, old, and render_assistant_markdown plus 2 * 3 * 4."
        );
        // Inline code gets monospace font override
        assert_eq!(flat.font_overrides.len(), 1);
        assert_eq!(
            &flat.text[flat.font_overrides[0].0.clone()],
            "render_markdown"
        );
        // Verify bold, italic, bold+italic, and strikethrough highlights exist
        assert!(flat.highlights.iter().any(|(r, h)| {
            &flat.text[r.clone()] == "bold" && h.font_weight == Some(FontWeight::BOLD)
        }));
        assert!(flat.highlights.iter().any(|(r, h)| {
            &flat.text[r.clone()] == "italic" && h.font_style == Some(FontStyle::Italic)
        }));
        assert!(flat.highlights.iter().any(|(r, h)| {
            &flat.text[r.clone()] == "both"
                && h.font_weight == Some(FontWeight::BOLD)
                && h.font_style == Some(FontStyle::Italic)
        }));
        assert!(
            flat.highlights
                .iter()
                .any(|(r, h)| { &flat.text[r.clone()] == "old" && h.strikethrough.is_some() })
        );
    }

    #[test]
    fn parses_links_autolinks_and_balanced_parens() {
        let inlines = parse_inlines(
            "See [**Rust**](https://en.wikipedia.org/wiki/Rust_(programming_language) \"wiki\") and https://example.com/docs.",
        );
        let flat = flatten_inlines(&inlines, &mono(), false);
        assert_valid_flattened(&flat);
        assert_eq!(flat.text, "See Rust and https://example.com/docs.");
        assert_eq!(flat.links.len(), 2);
        assert_eq!(
            flat.links[0].1,
            "https://en.wikipedia.org/wiki/Rust_(programming_language)"
        );
        assert_eq!(&flat.text[flat.links[0].0.clone()], "Rust");
        assert_eq!(flat.links[1].1, "https://example.com/docs");
        assert_eq!(
            &flat.text[flat.links[1].0.clone()],
            "https://example.com/docs"
        );

        assert!(is_safe_open_url("https://example.com"));
        assert!(is_safe_open_url("http://localhost:8080"));
        assert!(is_safe_open_url("mailto:hi@example.com"));
        assert!(!is_safe_open_url("javascript:alert(1)"));
    }

    #[test]
    fn parses_nested_ordered_unordered_and_task_lists() {
        let md = "\
- [x] Done task
- [ ] Pending **task**
  - Nested bullet
  - Second nested

1. Step one
  - Sub-item under ordered
2. Step two";

        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 2);

        match &blocks[0] {
            MarkdownBlock::List { ordered, items } => {
                assert!(!ordered);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].checked, Some(true));
                assert_eq!(items[1].checked, Some(false));
                assert_eq!(items[1].blocks.len(), 1);
                assert!(matches!(
                    &items[1].blocks[0],
                    MarkdownBlock::List { ordered: false, items } if items.len() == 2
                ));
            }
            other => panic!("expected unordered list, got {other:?}"),
        }

        match &blocks[1] {
            MarkdownBlock::List { ordered, items } => {
                assert!(*ordered);
                assert_eq!(items.len(), 2);
                assert_eq!(items[0].marker.as_deref(), Some("1."));
                assert_eq!(items[1].marker.as_deref(), Some("2."));
                assert_eq!(items[0].blocks.len(), 1);
            }
            other => panic!("expected ordered list, got {other:?}"),
        }
    }

    #[test]
    fn parses_gfm_tables_with_alignment_and_escaped_pipes() {
        let md = "\
| Feature | Support | Notes |
| :--- | :---: | ---: |
| **Markdown** | `a | b` | Yes \\| fast |
| Tables | ✓ | Aligned |";

        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 1);
        match &blocks[0] {
            MarkdownBlock::Table {
                headers,
                alignments,
                rows,
            } => {
                assert_eq!(headers.len(), 3);
                assert_eq!(
                    alignments,
                    &vec![TableAlign::Left, TableAlign::Center, TableAlign::Right]
                );
                assert_eq!(rows.len(), 2);
                assert_eq!(
                    rows[0][0],
                    vec![InlineNode::Strong(vec![InlineNode::Text(
                        "Markdown".into()
                    )])]
                );
                assert_eq!(rows[0][1], vec![InlineNode::Code("a | b".into())]);
                assert_eq!(rows[0][2], vec![InlineNode::Text("Yes | fast".into())]);
            }
            other => panic!("expected table, got {other:?}"),
        }
    }

    #[test]
    fn parses_blockquotes_and_fenced_code_blocks_including_streaming() {
        let md = "\
> ### Note
> Quoted **text**
> > Nested quote

````markdown
```rust
fn main() {}
```
````

```rust
let partial = \"still streaming";

        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 3);

        match &blocks[0] {
            MarkdownBlock::BlockQuote(inner) => {
                assert_eq!(inner.len(), 3);
                assert!(matches!(inner[0], MarkdownBlock::Heading { level: 3, .. }));
                assert!(matches!(inner[1], MarkdownBlock::Paragraph(_)));
                assert!(matches!(inner[2], MarkdownBlock::BlockQuote(_)));
            }
            other => panic!("expected blockquote, got {other:?}"),
        }

        assert_eq!(
            blocks[1],
            MarkdownBlock::CodeBlock {
                lang: "markdown".into(),
                code: "```rust\nfn main() {}\n```".into(),
            }
        );

        assert_eq!(
            blocks[2],
            MarkdownBlock::CodeBlock {
                lang: "rust".into(),
                code: "let partial = \"still streaming".into(),
            }
        );
    }

    #[test]
    fn handles_unicode_emoji_and_unclosed_streaming_markers_safely() {
        let md = "🚀 **你好 `世界`** — *unclosed streaming **bold and `code and [link](https://example.com";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 1);
        if let MarkdownBlock::Paragraph(inlines) = &blocks[0] {
            let flat = flatten_inlines(inlines, &mono(), false);
            assert_valid_flattened(&flat);
            assert!(flat.text.contains("🚀"));
            assert!(flat.text.contains("你好 世界"));
        } else {
            panic!("expected paragraph");
        }
    }
}
