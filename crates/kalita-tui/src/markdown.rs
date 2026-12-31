/*!
 * ANSI-16 semantic `Theme` (`Color::Reset` + `Modifier::DIM`, never `DarkGray`)
 * and lightweight `pulldown-cmark` Markdown renderer: soft-wraps prose to
 * `prose_width`, wraps fenced code blocks to `full_width` with unified diff
 * styling, renders raw HTML as sanitized literal plain text, sanitizes all
 * external text, and never emits `OSC 8`.
 */
mod theme;
mod wrap;
pub use theme::Theme;

use kalita_core::sanitize::{
    SanitizeMode, StreamSanitizer, sanitize_multi_line, sanitize_single_line,
};
use pulldown_cmark::{CodeBlockKind, Event, Options, Parser, Tag, TagEnd};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_width::UnicodeWidthStr;
use wrap::{
    StyledRun, WrapCtx, cap_prefix_width, diff_line_style, looks_like_unified_diff,
    wrap_prefixed_literal,
};

const MAX_RENDERED_NESTING: usize = 6;

/// Compute effective prose wrap width: soft-wraps at `max_prose_width` on wide
/// terminals (`full_width > 110`) and otherwise uses `full_width` (always `>= 1`).
#[must_use]
pub const fn effective_prose_width(full_width: u16, max_prose_width: u16) -> u16 {
    let width = if full_width > 110 && max_prose_width < full_width {
        max_prose_width
    } else {
        full_width
    };
    if width == 0 { 1 } else { width }
}

/// Render sanitized Markdown into styled `ratatui` lines.
///
/// Prose blocks soft-wrap to `prose_width` while fenced/indented code blocks
/// wrap to `full_width` with unified diff (`+`/`-`/`@@`) highlighting.
#[must_use]
pub fn render_markdown(
    input: &str,
    prose_width: u16,
    full_width: u16,
    theme: Theme,
) -> Vec<Line<'static>> {
    // Pre-sanitize raw input statefully so split/multi-line CSI/OSC/C1 sequences
    // never survive as literal prose text; per-event sanitization below still
    // strips controls decoded from HTML character references (e.g. `&#x1b;`).
    let pre_sanitized = sanitize_multi_line(input);
    let mut renderer = MarkdownRenderer::new(prose_width.max(1), full_width.max(1), theme);
    let opts = Options::ENABLE_STRIKETHROUGH | Options::ENABLE_TASKLISTS;
    for event in Parser::new_ext(&pre_sanitized, opts) {
        renderer.handle_event(event);
    }
    renderer.finish()
}

enum ListKind {
    Unordered,
    Ordered(u64),
}

struct CodeState {
    lang: String,
    body: String,
}

struct MarkdownRenderer {
    prose_width: usize,
    full_width: usize,
    theme: Theme,
    lines: Vec<Line<'static>>,
    runs: Vec<StyledRun>,
    style_stack: Vec<Style>,
    lists: Vec<ListKind>,
    pending_bullet: Option<String>,
    quote_depth: usize,
    code: Option<CodeState>,
    prose_sanitizer: StreamSanitizer,
    code_sanitizer: StreamSanitizer,
    link_url: Option<String>,
    link_label: String,
}

impl MarkdownRenderer {
    fn new(prose_width: u16, full_width: u16, theme: Theme) -> Self {
        Self {
            prose_width: usize::from(prose_width),
            full_width: usize::from(full_width),
            theme,
            lines: Vec::new(),
            runs: Vec::new(),
            style_stack: vec![theme.primary()],
            lists: Vec::new(),
            pending_bullet: None,
            quote_depth: 0,
            code: None,
            prose_sanitizer: StreamSanitizer::new(SanitizeMode::SingleLine),
            code_sanitizer: StreamSanitizer::new(SanitizeMode::MultiLine),
            link_url: None,
            link_label: String::new(),
        }
    }

    fn current_style(&self) -> Style {
        self.style_stack
            .last()
            .copied()
            .unwrap_or_else(|| self.theme.primary())
    }

    fn pop_style(&mut self) {
        if self.style_stack.len() > 1 {
            self.style_stack.pop();
        }
    }

    fn handle_event(&mut self, event: Event<'_>) {
        match event {
            Event::Start(tag) => self.start_tag(tag),
            Event::End(tag) => self.end_tag(tag),
            Event::Text(text) => self.push_text(&text),
            Event::Code(code) => {
                let clean = sanitize_single_line(&code);
                if self.link_url.is_some() {
                    self.link_label.push_str(&clean);
                }
                self.push_run(clean, self.theme.inline_code());
            }
            Event::Html(raw) | Event::InlineHtml(raw) => {
                let clean = sanitize_multi_line(&raw);
                if let Some(code) = &mut self.code {
                    code.body.push_str(&clean);
                } else {
                    self.push_run(sanitize_single_line(&clean), self.current_style());
                }
            }
            Event::SoftBreak => {
                if let Some(code) = &mut self.code {
                    code.body.push('\n');
                } else {
                    self.push_run(" ".to_owned(), self.current_style());
                }
            }
            Event::HardBreak => {
                if let Some(code) = &mut self.code {
                    code.body.push('\n');
                } else {
                    self.flush_prose(false);
                }
            }
            Event::Rule => {
                self.flush_prose(true);
                let width = self.prose_width.min(self.full_width);
                self.lines.push(Line::from(Span::styled(
                    "─".repeat(width),
                    self.theme.secondary(),
                )));
                self.lines.push(Line::default());
            }
            Event::TaskListMarker(checked) => {
                let marker = if checked { "[x] " } else { "[ ] " };
                self.push_run(marker.to_owned(), self.theme.secondary());
            }
            _ => {}
        }
    }

    fn start_tag(&mut self, tag: Tag<'_>) {
        match tag {
            Tag::Heading { .. } => {
                self.flush_prose(false);
                self.style_stack.push(self.theme.heading());
            }
            Tag::BlockQuote(_) => {
                self.flush_prose(false);
                self.quote_depth = self.quote_depth.saturating_add(1);
            }
            Tag::CodeBlock(kind) => {
                self.flush_prose(false);
                self.code_sanitizer.reset();
                let lang = match kind {
                    CodeBlockKind::Fenced(info) => sanitize_single_line(
                        info.split_ascii_whitespace().next().unwrap_or_default(),
                    ),
                    CodeBlockKind::Indented => String::new(),
                };
                self.code = Some(CodeState {
                    lang,
                    body: String::new(),
                });
            }
            Tag::List(first) => {
                self.flush_prose(false);
                self.lists
                    .push(first.map_or(ListKind::Unordered, ListKind::Ordered));
            }
            Tag::Item => {
                self.flush_prose(false);
                let indent =
                    "  ".repeat(self.lists.len().saturating_sub(1).min(MAX_RENDERED_NESTING));
                let marker = match self.lists.last_mut() {
                    Some(ListKind::Ordered(n)) => {
                        let cur = *n;
                        *n = n.saturating_add(1);
                        format!("{indent}{cur}. ")
                    }
                    _ => format!("{indent}• "),
                };
                self.pending_bullet = Some(marker);
            }
            Tag::Emphasis => self
                .style_stack
                .push(self.current_style().add_modifier(Modifier::ITALIC)),
            Tag::Strong => self
                .style_stack
                .push(self.current_style().add_modifier(Modifier::BOLD)),
            Tag::Strikethrough => self
                .style_stack
                .push(self.current_style().add_modifier(Modifier::CROSSED_OUT)),
            Tag::Link { dest_url, .. } => {
                // Never emit OSC 8; style link text and append plain URL on close.
                self.link_url = Some(sanitize_single_line(&dest_url));
                self.link_label.clear();
                self.style_stack.push(self.theme.link());
            }
            _ => {}
        }
    }

    fn end_tag(&mut self, tag: TagEnd) {
        match tag {
            TagEnd::Paragraph => self.flush_prose(self.lists.is_empty()),
            TagEnd::Heading(_) => {
                self.flush_prose(true);
                self.pop_style();
            }
            TagEnd::BlockQuote(_) => {
                self.flush_prose(true);
                self.quote_depth = self.quote_depth.saturating_sub(1);
            }
            TagEnd::CodeBlock => {
                if let Some(code) = self.code.take() {
                    self.render_code_block(&code);
                }
            }
            TagEnd::List(_) => {
                self.flush_prose(false);
                self.lists.pop();
                if self.lists.is_empty() {
                    self.push_blank_line();
                }
            }
            TagEnd::Item => self.flush_prose(false),
            TagEnd::Emphasis | TagEnd::Strong | TagEnd::Strikethrough => self.pop_style(),
            TagEnd::Link => {
                self.pop_style();
                if let Some(url) = self.link_url.take()
                    && !url.is_empty()
                    && url != self.link_label
                {
                    self.push_run(format!(" ({url})"), self.theme.secondary());
                }
                self.link_label.clear();
            }
            _ => {}
        }
    }

    fn push_text(&mut self, text: &str) {
        if let Some(code) = &mut self.code {
            code.body.push_str(&self.code_sanitizer.push(text));
            return;
        }
        let clean = self.prose_sanitizer.push(text);
        if self.link_url.is_some() {
            self.link_label.push_str(&clean);
        }
        self.push_run(clean, self.current_style());
    }

    fn push_run(&mut self, text: String, style: Style) {
        if text.is_empty() {
            return;
        }
        if let Some(last) = self.runs.last_mut()
            && last.style == style
        {
            last.text.push_str(&text);
            return;
        }
        self.runs.push(StyledRun { text, style });
    }

    fn flush_prose(&mut self, add_blank: bool) {
        self.prose_sanitizer.reset();
        if self.runs.is_empty() && self.pending_bullet.is_none() {
            return;
        }
        let runs = std::mem::take(&mut self.runs);
        let quote_prefix = "│ ".repeat(self.quote_depth.min(MAX_RENDERED_NESTING));
        let bullet = self.pending_bullet.take().unwrap_or_default();
        let max_prefix = self.prose_width / 2;
        let first_prefix = cap_prefix_width(&format!("{quote_prefix}{bullet}"), max_prefix);
        let cont_prefix = cap_prefix_width(
            &format!("{quote_prefix}{}", " ".repeat(bullet.width())),
            max_prefix,
        );
        let mut ctx = WrapCtx::new(
            self.prose_width,
            &first_prefix,
            &cont_prefix,
            self.theme.secondary(),
        );
        self.lines.extend(ctx.wrap(&runs));
        if add_blank {
            self.push_blank_line();
        }
    }

    fn render_code_block(&mut self, code: &CodeState) {
        let is_diff = code.lang.eq_ignore_ascii_case("diff")
            || code.lang.eq_ignore_ascii_case("patch")
            || looks_like_unified_diff(&code.body);
        if !code.lang.is_empty() {
            let header = format!("── {}", code.lang);
            self.lines.extend(wrap_prefixed_literal(
                &header,
                self.theme.secondary(),
                "",
                self.theme.secondary(),
                self.full_width,
            ));
        }
        let body = code.body.strip_suffix('\n').unwrap_or(&code.body);
        for raw_line in body.split('\n') {
            let style = if is_diff {
                diff_line_style(raw_line, self.theme)
            } else {
                self.theme.code_block()
            };
            self.lines.extend(wrap_prefixed_literal(
                raw_line,
                style,
                "│ ",
                self.theme.secondary(),
                self.full_width,
            ));
        }
        self.push_blank_line();
    }

    fn push_blank_line(&mut self) {
        if self.lines.last().is_some_and(|l| !l.spans.is_empty()) {
            self.lines.push(Line::default());
        }
    }

    fn finish(mut self) -> Vec<Line<'static>> {
        self.flush_prose(false);
        if let Some(code) = self.code.take() {
            self.render_code_block(&code);
        }
        while self.lines.last().is_some_and(|l| l.spans.is_empty()) {
            self.lines.pop();
        }
        self.lines
    }
}

#[cfg(test)]
mod tests;
#[cfg(test)]
mod tests_blocks;
