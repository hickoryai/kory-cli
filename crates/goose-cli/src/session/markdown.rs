//! Terminal markdown renderer with raw-markdown copy annotations.
//!
//! Renders CommonMark + GFM (bold, italic, strikethrough, inline code, links,
//! headings, lists, task lists, blockquotes, fenced code blocks, horizontal
//! rules, and tables) as styled terminal text. When hosted by the TUI relay,
//! each transformed span is bracketed with private OSC markers carrying its
//! original raw markdown slice so selecting and copying from history puts raw
//! markdown on the clipboard.

use super::child_sessions::relay::{md_span_begin_osc, md_span_end_osc};
use super::output::Theme;
use super::source_links;
use bat::WrappingMode;
use comfy_table::{presets, Cell, CellAlignment, ContentArrangement, Table};
use pulldown_cmark::{Alignment, CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Render `content` as styled terminal text.
///
/// - `colored`: emit ANSI SGR styling (false when `NO_COLOR` is set).
/// - `emit_raw_marks`: bracket transformed spans with private relay OSC markers
///   so copying from the TUI transcript recovers raw markdown.
pub fn render_markdown(content: &str, theme: Theme, colored: bool, emit_raw_marks: bool) -> String {
    source_links::settle(&without_code_blocks(content));
    render(content, theme, colored, emit_raw_marks, false)
}

/// `content` without its code blocks, whose ids stay as written.
#[allow(clippy::string_slice)]
fn without_code_blocks(content: &str) -> String {
    let mut prose = String::with_capacity(content.len());
    let mut at = 0;
    for (event, range) in Parser::new_ext(content, options()).into_offset_iter() {
        if matches!(event, Event::Start(Tag::CodeBlock(_))) {
            prose.push_str(&content[at..range.start]);
            prose.push('\n');
            at = range.end;
        }
    }
    prose.push_str(&content[at..]);
    prose
}

fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TABLES | Options::ENABLE_TASKLISTS
}

fn render(
    content: &str,
    theme: Theme,
    colored: bool,
    emit_raw_marks: bool,
    in_cell: bool,
) -> String {
    if content.is_empty() || content.trim().is_empty() {
        return content.to_string();
    }

    let leading_newlines = content.bytes().take_while(|&b| b == b'\n').count();
    let leading_spaces = if !content.contains('\n') {
        let count = content.bytes().take_while(|&b| b == b' ').count();
        if count < 4 {
            count
        } else {
            0
        }
    } else {
        0
    };
    let trailing_spaces = if !content.ends_with('\n') {
        content
            .bytes()
            .rev()
            .take_while(|&b| b == b' ' || b == b'\t')
            .count()
    } else {
        0
    };

    let mut renderer = Renderer {
        src: content,
        theme,
        colored,
        emit_raw_marks,
        in_cell,
        out: String::with_capacity(content.len() + 64),
        style: StyleState::default(),
        raw_depth: 0,
        blockquote_depth: 0,
        list_stack: Vec::new(),
        at_line_start: true,
        has_output: false,
        need_blank_line: false,
        link_stack: Vec::new(),
        code_block: None,
        table: None,
        skip_next_task_marker: false,
    };

    for _ in 0..leading_newlines {
        renderer.out.push('\n');
    }
    if leading_spaces > 0 {
        for _ in 0..leading_spaces {
            renderer.out.push(' ');
        }
        renderer.at_line_start = false;
    }

    let mut iter = Parser::new_ext(content, options())
        .into_offset_iter()
        .peekable();
    while let Some((mut event, mut range)) = iter.next() {
        // The parser splits text at every possible delimiter, such as the `_` in an id.
        if let Event::Text(text) = &mut event {
            while let Some((Event::Text(more), more_range)) =
                iter.next_if(|(next, _)| matches!(next, Event::Text(_)))
            {
                *text = format!("{text}{more}").into();
                range.end = more_range.end;
            }
        }
        renderer.handle_event(event, range, &mut iter);
    }

    if trailing_spaces > 0 && !renderer.out.ends_with('\n') {
        if let Some(suffix) = content.get(content.len() - trailing_spaces..) {
            if !renderer.out.ends_with(suffix) {
                renderer.out.push_str(suffix);
            }
        }
    }

    if content.ends_with('\n') && !renderer.out.ends_with('\n') {
        renderer.out.push('\n');
    }

    renderer.out
}

#[derive(Default, Clone, PartialEq, Eq)]
struct StyleState {
    bold: usize,
    italic: usize,
    strike: usize,
    underline: usize,
    dim: usize,
    fg_stack: Vec<u8>,
}

impl StyleState {
    fn is_plain(&self) -> bool {
        self.bold == 0
            && self.italic == 0
            && self.strike == 0
            && self.underline == 0
            && self.dim == 0
            && self.fg_stack.is_empty()
    }

    fn apply(&self, out: &mut String, colored: bool) {
        if !colored {
            return;
        }
        out.push_str("\x1b[0m");
        if self.is_plain() {
            return;
        }
        out.push_str("\x1b[");
        let mut first = true;
        let mut push_code = |code: u8| {
            if !first {
                out.push(';');
            }
            first = false;
            out.push_str(&code.to_string());
        };
        if self.bold > 0 {
            push_code(1);
        }
        if self.dim > 0 {
            push_code(2);
        }
        if self.italic > 0 {
            push_code(3);
        }
        if self.underline > 0 {
            push_code(4);
        }
        if self.strike > 0 {
            push_code(9);
        }
        if let Some(&fg) = self.fg_stack.last() {
            push_code(fg);
        }
        out.push('m');
    }
}

enum ListKind {
    Unordered,
    Ordered(u64),
}

struct ActiveLink {
    dest_url: String,
    label: String,
    owns_raw: bool,
    is_image: bool,
}

struct ActiveCodeBlock {
    lang: String,
    fenced: bool,
    open_fence: String,
    close_fence: String,
    text: String,
}

struct ActiveTable {
    alignments: Vec<Alignment>,
    raw_range: std::ops::Range<usize>,
    header: Vec<String>,
    rows: Vec<Vec<String>>,
    current_row: Vec<String>,
    in_head: bool,
}

struct Renderer<'a> {
    src: &'a str,
    theme: Theme,
    colored: bool,
    emit_raw_marks: bool,
    /// A table cell, whose lines the table breaks at spaces.
    in_cell: bool,
    out: String,
    style: StyleState,
    raw_depth: usize,
    blockquote_depth: usize,
    list_stack: Vec<ListKind>,
    at_line_start: bool,
    has_output: bool,
    need_blank_line: bool,
    link_stack: Vec<ActiveLink>,
    code_block: Option<ActiveCodeBlock>,
    table: Option<ActiveTable>,
    skip_next_task_marker: bool,
}

impl<'a> Renderer<'a> {
    fn begin_raw(&mut self, raw: &str) {
        if self.emit_raw_marks {
            self.out.push_str(&md_span_begin_osc(raw));
        }
    }

    fn end_raw(&mut self) {
        if self.emit_raw_marks {
            self.out.push_str(&md_span_end_osc());
        }
    }

    fn apply_style(&mut self) {
        self.style.apply(&mut self.out, self.colored);
    }

    fn start_block(&mut self) {
        if self.need_blank_line && self.has_output {
            if !self.at_line_start {
                self.out.push('\n');
                self.at_line_start = true;
            }
            if self.blockquote_depth > 0 {
                self.ensure_blockquote_prefix();
            }
            self.out.push('\n');
            self.at_line_start = true;
            self.need_blank_line = false;
        }
        self.ensure_blockquote_prefix();
    }

    fn ensure_blockquote_prefix(&mut self) {
        if self.blockquote_depth > 0 && self.at_line_start {
            let raw_prefix = "> ".repeat(self.blockquote_depth);
            let visual_prefix = "│ ".repeat(self.blockquote_depth);
            self.begin_raw(&raw_prefix);
            if self.colored {
                self.out.push_str("\x1b[2m");
            }
            self.out.push_str(&visual_prefix);
            self.apply_style();
            self.end_raw();
            self.at_line_start = false;
            self.has_output = true;
        }
    }

    fn push_newline(&mut self) {
        self.out.push('\n');
        self.at_line_start = true;
    }

    fn push_text(&mut self, text: &str) {
        if let Some(code_block) = self.code_block.as_mut() {
            code_block.text.push_str(text);
            return;
        }
        if let Some(link) = self.link_stack.last_mut() {
            link.label.push_str(text);
        }
        if self.at_line_start && self.blockquote_depth > 0 {
            self.ensure_blockquote_prefix();
        }
        self.push_pieces(text);
        if !text.is_empty() {
            self.has_output = true;
            self.at_line_start = text.ends_with('\n');
        }
    }

    /// Text with its Kory Source references drawn as titles.
    fn push_pieces(&mut self, text: &str) {
        for (raw, shown) in source_links::pieces(text) {
            // An ordinary link's label belongs to its own page, which may use the same work ids.
            let of_link = !self.link_stack.is_empty() && source_links::is_work_id(&raw);
            match shown.filter(|_| !of_link) {
                Some(shown) => self.push_reference(&shown, &raw),
                None => self.out.push_str(&raw),
            }
        }
    }

    fn push_reference(&mut self, shown: &source_links::Shown, raw: &str) {
        let owns_raw = self.raw_depth == 0;
        if owns_raw {
            self.begin_raw(raw);
        }
        let underline = usize::from(shown.is_link());
        self.style.underline += underline;
        self.style.fg_stack.push(36);
        self.apply_style();
        self.out.push_str(&if self.in_cell {
            shown.title_words()
        } else {
            shown.title()
        });
        self.style.underline -= underline;
        self.style.fg_stack.pop();
        self.apply_style();
        if let Some(address) = shown.address() {
            self.push_address(address);
        }
        if owns_raw {
            self.end_raw();
        }
        self.has_output = true;
        self.at_line_start = false;
    }

    fn push_address(&mut self, address: &str) {
        if self.colored {
            self.out.push_str("\x1b[2m");
        }
        self.out.push_str(&format!(" ({address})"));
        self.apply_style();
    }

    fn handle_event<'b, I>(
        &mut self,
        event: Event<'b>,
        range: std::ops::Range<usize>,
        iter: &mut std::iter::Peekable<I>,
    ) where
        I: Iterator<Item = (Event<'b>, std::ops::Range<usize>)>,
    {
        if self.table.is_some() {
            self.handle_table_event(event, range);
            return;
        }

        if let Event::Start(Tag::Link { dest_url, .. } | Tag::Image { dest_url, .. }) = &event {
            let raw = self.src.get(range.clone()).unwrap_or_default();
            if let Some(shown) = source_links::link(raw, dest_url) {
                let mut depth = 1;
                while depth > 0 {
                    match iter.next() {
                        Some((Event::Start(_), _)) => depth += 1,
                        Some((Event::End(_), _)) => depth -= 1,
                        Some(_) => {}
                        None => break,
                    }
                }
                self.ensure_blockquote_prefix();
                self.push_reference(&shown, raw);
                return;
            }
        }

        match event {
            Event::Start(tag) => self.handle_start(tag, range, iter),
            Event::End(tag) => self.handle_end(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => {
                if let Some(link) = self.link_stack.last_mut() {
                    link.label.push_str(&code);
                }
                if self.at_line_start && self.blockquote_depth > 0 {
                    self.ensure_blockquote_prefix();
                }
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    let raw = self.src.get(range).unwrap_or(&code);
                    self.begin_raw(raw);
                    self.raw_depth += 1;
                }
                self.style.fg_stack.push(36);
                self.apply_style();
                self.push_pieces(&code);
                self.style.fg_stack.pop();
                self.apply_style();
                if owns_raw {
                    self.raw_depth -= 1;
                    self.end_raw();
                }
                self.has_output = true;
                self.at_line_start = false;
            }
            Event::SoftBreak => {
                if self.code_block.is_some() {
                    self.push_text("\n");
                } else {
                    self.push_newline();
                    if self.blockquote_depth > 0 {
                        self.ensure_blockquote_prefix();
                    }
                }
            }
            Event::HardBreak => {
                self.push_newline();
                if self.blockquote_depth > 0 {
                    self.ensure_blockquote_prefix();
                }
            }
            Event::Rule => {
                self.start_block();
                let raw = self.src.get(range).map(str::trim).unwrap_or("---");
                self.begin_raw(raw);
                if self.colored {
                    self.out.push_str("\x1b[2m");
                }
                self.out.push_str("────────────────────");
                self.apply_style();
                self.end_raw();
                self.has_output = true;
                self.at_line_start = false;
                self.need_blank_line = true;
            }
            Event::Html(html) | Event::InlineHtml(html) => {
                self.push_text(&html);
            }
            Event::FootnoteReference(name) => {
                self.push_text(&format!("[^{name}]"));
            }
            Event::TaskListMarker(checked) => {
                if self.skip_next_task_marker {
                    self.skip_next_task_marker = false;
                    return;
                }
                let raw = if checked { "[x] " } else { "[ ] " };
                let visual = if checked { "☑ " } else { "☐ " };
                self.begin_raw(raw);
                if self.colored {
                    self.out
                        .push_str(if checked { "\x1b[32m" } else { "\x1b[2m" });
                }
                self.out.push_str(visual);
                self.apply_style();
                self.end_raw();
                self.has_output = true;
                self.at_line_start = false;
            }
            Event::InlineMath(math) | Event::DisplayMath(math) => {
                self.push_text(&math);
            }
        }
    }

    fn handle_start<'b, I>(
        &mut self,
        tag: Tag<'b>,
        range: std::ops::Range<usize>,
        iter: &mut std::iter::Peekable<I>,
    ) where
        I: Iterator<Item = (Event<'b>, std::ops::Range<usize>)>,
    {
        match tag {
            Tag::Paragraph => {
                if self.list_stack.is_empty() || self.need_blank_line {
                    self.start_block();
                } else {
                    self.ensure_blockquote_prefix();
                }
            }
            Tag::Heading { level, .. } => {
                self.start_block();
                let hashes = "#".repeat(heading_level_num(level));
                let raw_prefix = format!("{hashes} ");
                self.begin_raw(&raw_prefix);
                self.end_raw();
                self.style.bold += 1;
                match level {
                    HeadingLevel::H1 => {
                        self.style.underline += 1;
                        self.style.fg_stack.push(36);
                    }
                    HeadingLevel::H2 => {
                        self.style.fg_stack.push(36);
                    }
                    _ => {}
                }
                self.apply_style();
            }
            Tag::BlockQuote(_) => {
                if self.blockquote_depth == 0 {
                    self.start_block();
                }
                self.blockquote_depth += 1;
                self.style.dim += 1;
                self.style.italic += 1;
                self.apply_style();
            }
            Tag::CodeBlock(kind) => {
                self.start_block();
                let raw_slice = self.src.get(range.clone()).unwrap_or("");
                let (lang, fenced, open_fence, close_fence) = match kind {
                    CodeBlockKind::Fenced(info) => {
                        let lang = info.split_whitespace().next().unwrap_or("").to_string();
                        let open = raw_slice
                            .lines()
                            .next()
                            .unwrap_or("```")
                            .trim_end_matches('\r')
                            .to_string();
                        let last = raw_slice
                            .lines()
                            .rev()
                            .find(|l| !l.trim().is_empty())
                            .unwrap_or("```")
                            .trim_end_matches('\r');
                        let close = if last.trim_start().starts_with("```")
                            || last.trim_start().starts_with("~~~")
                        {
                            last.to_string()
                        } else {
                            "```".to_string()
                        };
                        (lang, true, open, close)
                    }
                    CodeBlockKind::Indented => (String::new(), false, String::new(), String::new()),
                };
                self.code_block = Some(ActiveCodeBlock {
                    lang,
                    fenced,
                    open_fence,
                    close_fence,
                    text: String::new(),
                });
            }
            Tag::List(first_number) => {
                if self.list_stack.is_empty() {
                    self.start_block();
                } else if !self.at_line_start {
                    self.push_newline();
                }
                let kind = match first_number {
                    Some(n) => ListKind::Ordered(n),
                    None => ListKind::Unordered,
                };
                self.list_stack.push(kind);
            }
            Tag::Item => {
                if !self.at_line_start {
                    self.push_newline();
                }
                self.ensure_blockquote_prefix();
                let depth = self.list_stack.len().saturating_sub(1);
                let indent = "  ".repeat(depth);

                let task_marker = if matches!(iter.peek(), Some((Event::TaskListMarker(_), _))) {
                    match iter.next() {
                        Some((Event::TaskListMarker(checked), _)) => Some(checked),
                        _ => None,
                    }
                } else {
                    self.src
                        .get(range.clone())
                        .and_then(parse_task_marker)
                        .inspect(|_| {
                            self.skip_next_task_marker = true;
                        })
                };

                if let Some(checked) = task_marker {
                    let bullet_char = self
                        .src
                        .get(range)
                        .and_then(|s| s.trim_start().chars().next())
                        .filter(|&c| matches!(c, '-' | '*' | '+'))
                        .unwrap_or('-');
                    let raw_prefix = format!(
                        "{indent}{bullet_char} [{}] ",
                        if checked { "x" } else { " " }
                    );
                    self.begin_raw(&raw_prefix);
                    self.out.push_str(&indent);
                    if self.colored {
                        self.out
                            .push_str(if checked { "\x1b[32m" } else { "\x1b[2m" });
                    }
                    self.out.push_str(if checked { "☑ " } else { "☐ " });
                    self.apply_style();
                    self.end_raw();
                } else {
                    match self.list_stack.last_mut() {
                        Some(ListKind::Unordered) => {
                            let bullet_char = self
                                .src
                                .get(range)
                                .and_then(|s| s.trim_start().chars().next())
                                .filter(|&c| matches!(c, '-' | '*' | '+'))
                                .unwrap_or('-');
                            let raw_prefix = format!("{indent}{bullet_char} ");
                            let visual = match depth % 3 {
                                0 => "• ",
                                1 => "◦ ",
                                _ => "▪ ",
                            };
                            self.begin_raw(&raw_prefix);
                            self.out.push_str(&indent);
                            if self.colored {
                                self.out.push_str("\x1b[36m");
                            }
                            self.out.push_str(visual);
                            self.apply_style();
                            self.end_raw();
                        }
                        Some(ListKind::Ordered(num)) => {
                            let n = *num;
                            *num += 1;
                            self.out.push_str(&indent);
                            if self.colored {
                                self.out.push_str("\x1b[36m");
                            }
                            self.out.push_str(&format!("{n}. "));
                            self.apply_style();
                        }
                        None => {}
                    }
                }
                self.has_output = true;
                self.at_line_start = false;
                self.need_blank_line = false;
            }
            Tag::Emphasis => {
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    if let Some(raw) = self.src.get(range) {
                        self.begin_raw(raw);
                    }
                }
                self.raw_depth += 1;
                self.style.italic += 1;
                self.apply_style();
            }
            Tag::Strong => {
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    if let Some(raw) = self.src.get(range) {
                        self.begin_raw(raw);
                    }
                }
                self.raw_depth += 1;
                self.style.bold += 1;
                self.apply_style();
            }
            Tag::Strikethrough => {
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    if let Some(raw) = self.src.get(range) {
                        self.begin_raw(raw);
                    }
                }
                self.raw_depth += 1;
                self.style.strike += 1;
                self.apply_style();
            }
            Tag::Link { dest_url, .. } => {
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    if let Some(raw) = self.src.get(range) {
                        self.begin_raw(raw);
                    }
                    self.raw_depth += 1;
                }
                self.link_stack.push(ActiveLink {
                    dest_url: dest_url.to_string(),
                    label: String::new(),
                    owns_raw,
                    is_image: false,
                });
                self.style.underline += 1;
                self.style.fg_stack.push(36);
                self.apply_style();
            }
            Tag::Image { dest_url, .. } => {
                let owns_raw = self.raw_depth == 0;
                if owns_raw {
                    if let Some(raw) = self.src.get(range) {
                        self.begin_raw(raw);
                    }
                    self.raw_depth += 1;
                }
                self.link_stack.push(ActiveLink {
                    dest_url: dest_url.to_string(),
                    label: String::new(),
                    owns_raw,
                    is_image: true,
                });
                self.style.underline += 1;
                self.style.fg_stack.push(36);
                self.apply_style();
            }
            Tag::Table(alignments) => {
                self.start_block();
                self.table = Some(ActiveTable {
                    alignments,
                    raw_range: range,
                    header: Vec::new(),
                    rows: Vec::new(),
                    current_row: Vec::new(),
                    in_head: false,
                });
            }
            _ => {}
        }
    }

    fn handle_end(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => {
                self.need_blank_line = self.list_stack.is_empty();
            }
            TagEnd::Heading(level) => {
                self.style.bold = self.style.bold.saturating_sub(1);
                match level {
                    HeadingLevel::H1 => {
                        self.style.underline = self.style.underline.saturating_sub(1);
                        self.style.fg_stack.pop();
                    }
                    HeadingLevel::H2 => {
                        self.style.fg_stack.pop();
                    }
                    _ => {}
                }
                self.apply_style();
                self.need_blank_line = true;
            }
            TagEnd::BlockQuote(_) => {
                self.blockquote_depth = self.blockquote_depth.saturating_sub(1);
                self.style.dim = self.style.dim.saturating_sub(1);
                self.style.italic = self.style.italic.saturating_sub(1);
                self.apply_style();
                if self.blockquote_depth == 0 {
                    self.need_blank_line = true;
                }
            }
            TagEnd::CodeBlock => {
                if let Some(block) = self.code_block.take() {
                    self.finish_code_block(block);
                }
                self.need_blank_line = true;
            }
            TagEnd::List(_) => {
                self.list_stack.pop();
                if self.list_stack.is_empty() {
                    self.need_blank_line = true;
                }
            }
            TagEnd::Item => {}
            TagEnd::Emphasis => {
                self.style.italic = self.style.italic.saturating_sub(1);
                self.apply_style();
                self.raw_depth = self.raw_depth.saturating_sub(1);
                if self.raw_depth == 0 {
                    self.end_raw();
                }
            }
            TagEnd::Strong => {
                self.style.bold = self.style.bold.saturating_sub(1);
                self.apply_style();
                self.raw_depth = self.raw_depth.saturating_sub(1);
                if self.raw_depth == 0 {
                    self.end_raw();
                }
            }
            TagEnd::Strikethrough => {
                self.style.strike = self.style.strike.saturating_sub(1);
                self.apply_style();
                self.raw_depth = self.raw_depth.saturating_sub(1);
                if self.raw_depth == 0 {
                    self.end_raw();
                }
            }
            TagEnd::Link | TagEnd::Image => {
                self.style.underline = self.style.underline.saturating_sub(1);
                self.style.fg_stack.pop();
                self.apply_style();
                if let Some(link) = self.link_stack.pop() {
                    if link.owns_raw {
                        self.raw_depth = self.raw_depth.saturating_sub(1);
                        self.end_raw();
                    }
                    let show_url =
                        !link.dest_url.is_empty() && (link.is_image || link.label != link.dest_url);
                    if show_url {
                        let wrap_empty = self.raw_depth == 0;
                        if wrap_empty {
                            self.begin_raw("");
                        }
                        if self.colored {
                            self.out.push_str("\x1b[2m");
                        }
                        if link.label.is_empty() {
                            self.out.push_str(&format!("({})", link.dest_url));
                        } else {
                            self.out.push_str(&format!(" ({})", link.dest_url));
                        }
                        self.apply_style();
                        if wrap_empty {
                            self.end_raw();
                        }
                    }
                }
            }
            _ => {}
        }
    }

    fn finish_code_block(&mut self, block: ActiveCodeBlock) {
        let highlighted = if self.colored && !block.lang.is_empty() {
            highlight_code(&block.text, &block.lang, self.theme)
                .unwrap_or_else(|| block.text.clone())
        } else {
            block.text.clone()
        };

        if block.fenced {
            self.begin_raw(&block.open_fence);
            if self.colored {
                self.out.push_str("\x1b[2m");
            }
            if block.lang.is_empty() {
                self.out.push_str("┌───");
            } else {
                self.out.push_str(&format!("┌─ {}", block.lang));
            }
            self.apply_style();
            self.end_raw();
            self.push_newline();
        }

        let trimmed = highlighted.strip_suffix('\n').unwrap_or(&highlighted);
        for line in trimmed.split('\n') {
            self.ensure_blockquote_prefix();
            if block.fenced {
                self.begin_raw("");
            } else {
                self.begin_raw("    ");
            }
            if self.colored {
                self.out.push_str("\x1b[2m");
            }
            self.out.push_str("│ ");
            self.apply_style();
            self.end_raw();
            self.out.push_str(line);
            if self.colored {
                self.apply_style();
            }
            self.push_newline();
        }

        if block.fenced {
            self.ensure_blockquote_prefix();
            self.begin_raw(&block.close_fence);
            if self.colored {
                self.out.push_str("\x1b[2m");
            }
            self.out.push_str("└───");
            self.apply_style();
            self.end_raw();
            self.at_line_start = false;
        }
        self.has_output = true;
    }

    fn handle_table_event<'b>(&mut self, event: Event<'b>, range: std::ops::Range<usize>) {
        match event {
            Event::Start(Tag::TableHead) => {
                if let Some(table) = self.table.as_mut() {
                    table.in_head = true;
                    table.current_row.clear();
                }
            }
            Event::End(TagEnd::TableHead) => {
                if let Some(table) = self.table.as_mut() {
                    table.header = std::mem::take(&mut table.current_row);
                    table.in_head = false;
                }
            }
            Event::Start(Tag::TableRow) => {
                if let Some(table) = self.table.as_mut() {
                    table.current_row.clear();
                }
            }
            Event::End(TagEnd::TableRow) => {
                if let Some(table) = self.table.as_mut() {
                    let row = std::mem::take(&mut table.current_row);
                    if !table.in_head {
                        table.rows.push(row);
                    }
                }
            }
            Event::Start(Tag::TableCell) => {
                if let Some(table) = self.table.as_mut() {
                    let raw_cell = self.src.get(range).unwrap_or("").trim();
                    let rendered = render(raw_cell, self.theme, self.colored, false, true);
                    table.current_row.push(rendered);
                }
            }
            Event::End(TagEnd::Table) => {
                if let Some(table) = self.table.take() {
                    self.finish_table(table);
                }
                self.need_blank_line = true;
            }
            _ => {}
        }
    }

    fn finish_table(&mut self, table_data: ActiveTable) {
        let mut table = Table::new();
        table.set_content_arrangement(ContentArrangement::Dynamic);
        table.load_style(presets::UTF8_FULL_CONDENSED);

        let alignments: Vec<CellAlignment> = table_data
            .alignments
            .iter()
            .map(|a| match a {
                Alignment::Center => CellAlignment::Center,
                Alignment::Right => CellAlignment::Right,
                Alignment::Left | Alignment::None => CellAlignment::Left,
            })
            .collect();

        if !table_data.header.is_empty() {
            let cells: Vec<Cell> = table_data
                .header
                .into_iter()
                .enumerate()
                .map(|(i, text)| {
                    let cell = Cell::new(text);
                    if let Some(&align) = alignments.get(i) {
                        cell.set_alignment(align)
                    } else {
                        cell
                    }
                })
                .collect();
            table.set_header(cells);
        }

        for row in table_data.rows {
            let cells: Vec<Cell> = row
                .into_iter()
                .enumerate()
                .map(|(i, text)| {
                    let cell = Cell::new(text);
                    if let Some(&align) = alignments.get(i) {
                        cell.set_alignment(align)
                    } else {
                        cell
                    }
                })
                .collect();
            table.add_row(cells);
        }

        let formatted = table.to_string();
        let raw_table = self
            .src
            .get(table_data.raw_range)
            .unwrap_or("")
            .trim_end_matches('\n');
        self.begin_raw(raw_table);
        self.out.push_str(&formatted);
        self.end_raw();
        self.has_output = true;
        self.at_line_start = false;
    }
}

fn parse_task_marker(item_src: &str) -> Option<bool> {
    let rest = item_src.trim_start();
    let rest = rest
        .strip_prefix("- ")
        .or_else(|| rest.strip_prefix("* "))
        .or_else(|| rest.strip_prefix("+ "))?;
    let rest = rest.trim_start();
    if rest.starts_with("[x] ") || rest.starts_with("[X] ") {
        Some(true)
    } else if rest.starts_with("[ ] ") {
        Some(false)
    } else {
        None
    }
}

fn heading_level_num(level: HeadingLevel) -> usize {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

fn highlight_code(code: &str, lang: &str, theme: Theme) -> Option<String> {
    let mut printer = bat::PrettyPrinter::new();
    printer
        .input(bat::Input::from_bytes(code.as_bytes()))
        .theme(theme.as_str())
        .colored_output(true)
        .language(lang)
        .wrapping_mode(WrappingMode::NoWrapping(true));
    let mut rendered = String::new();
    printer.print_with_writer(Some(&mut rendered)).ok()?;
    Some(rendered)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn strip_ansi(s: &str) -> String {
        console::strip_ansi_codes(s).into_owned()
    }

    #[test]
    fn renders_inline_styles_without_markdown_delimiters() {
        let md = "Hello **bold**, *italic*, ~~strike~~, and `code`!\n";
        let rendered = render_markdown(md, Theme::Dark, true, false);
        assert!(rendered.contains("\x1b[1mbold"), "{rendered:?}");
        assert!(rendered.contains("\x1b[3mitalic"), "{rendered:?}");
        assert!(rendered.contains("\x1b[9mstrike"), "{rendered:?}");
        assert!(rendered.contains("\x1b[36mcode"), "{rendered:?}");
        assert_eq!(
            strip_ansi(&rendered),
            "Hello bold, italic, strike, and code!\n"
        );
    }

    #[test]
    fn renders_links_with_label_and_dim_url_and_no_duplicate_autolink() {
        let md = "See [Rust](https://rust-lang.org) and <https://example.com>.\n";
        let rendered = render_markdown(md, Theme::Dark, true, false);
        assert!(rendered.contains("\x1b[4;36mRust"), "{rendered:?}");
        assert_eq!(
            strip_ansi(&rendered),
            "See Rust (https://rust-lang.org) and https://example.com.\n"
        );
    }

    #[test]
    fn renders_headings_lists_tasklists_blockquotes_and_rules() {
        let md =
            "# Title\n\n## Subtitle\n\n- one\n- two\n\n- [x] done\n- [ ] todo\n\n> quoted\n\n---\n";
        let rendered = render_markdown(md, Theme::Dark, true, false);
        let plain = strip_ansi(&rendered);
        assert!(plain.contains("Title\n\nSubtitle\n\n"), "{plain:?}");
        assert!(plain.contains("• one\n• two\n"), "{plain:?}");
        assert!(plain.contains("☑ done\n☐ todo\n\n"), "{plain:?}");
        assert!(!plain.contains("• ☑"), "{plain:?}");
        assert!(plain.contains("│ quoted\n\n"), "{plain:?}");
        assert!(plain.contains("────────────────────\n"), "{plain:?}");
        assert!(!plain.contains("# "), "{plain:?}");
    }

    #[test]
    fn renders_fenced_code_blocks_and_tables() {
        let md = "```rust\nfn main() {}\n```\n\n| A | B |\n|---|---|\n| **1** | `2` |\n";
        let rendered = render_markdown(md, Theme::Dark, true, false);
        let plain = strip_ansi(&rendered);
        assert!(plain.contains("┌─ rust\n"), "{plain:?}");
        assert!(plain.contains("│ fn main() {}\n"), "{plain:?}");
        assert!(plain.contains("└───\n"), "{plain:?}");
        assert!(plain.contains("1") && plain.contains("2"), "{plain:?}");
        assert!(!plain.contains("**1**"), "{plain:?}");
    }

    #[test]
    fn preserves_spaces_across_streaming_inline_chunks() {
        let a = render_markdown("Hello ", Theme::Dark, true, false);
        let b = render_markdown("**world**!", Theme::Dark, true, false);
        assert_eq!(strip_ansi(&format!("{a}{b}")), "Hello world!");
    }

    #[test]
    fn no_color_mode_omits_sgr_escapes() {
        let rendered = render_markdown("Hello **bold** and *italic*\n", Theme::Dark, false, false);
        assert!(!rendered.contains('\x1b'), "{rendered:?}");
        assert_eq!(rendered, "Hello bold and italic\n");
    }
}
