/*!
 * Word-wrapping and unified-diff styling helpers for `kalita_tui::markdown`.
 */
use super::Theme;
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

pub(super) struct StyledRun {
    pub(super) text: String,
    pub(super) style: Style,
}

pub(super) struct WrapCtx<'a> {
    max_width: usize,
    first_width: usize,
    cont_prefix: &'a str,
    cont_width: usize,
    prefix_style: Style,
    pending_space: Option<Style>,
    cur_spans: Vec<Span<'static>>,
    cur_width: usize,
    out: Vec<Line<'static>>,
}

impl<'a> WrapCtx<'a> {
    pub(super) fn new(
        max_width: usize,
        first_prefix: &str,
        cont_prefix: &'a str,
        prefix_style: Style,
    ) -> Self {
        let mut cur_spans = Vec::new();
        let cur_width = start_line(&mut cur_spans, first_prefix, prefix_style);
        Self {
            max_width,
            first_width: cur_width,
            cont_prefix,
            cont_width: cont_prefix.width(),
            prefix_style,
            pending_space: None,
            cur_spans,
            cur_width,
            out: Vec::new(),
        }
    }

    pub(super) fn wrap(&mut self, runs: &[StyledRun]) -> Vec<Line<'static>> {
        for run in runs {
            let mut word = String::new();
            for ch in run.text.chars() {
                if ch == ' ' {
                    if !word.is_empty() {
                        self.emit_word(&word, run.style);
                        word.clear();
                    }
                    if self.cur_width > self.first_width || !self.out.is_empty() {
                        self.pending_space = Some(run.style);
                    }
                } else {
                    word.push(ch);
                }
            }
            if !word.is_empty() {
                self.emit_word(&word, run.style);
            }
        }
        if !self.cur_spans.is_empty() || self.out.is_empty() {
            self.out
                .push(Line::from(std::mem::take(&mut self.cur_spans)));
        }
        std::mem::take(&mut self.out)
    }

    fn emit_word(&mut self, word: &str, style: Style) {
        let word_w = word.width();
        let space_w = usize::from(self.pending_space.is_some());
        let has_content = self.cur_width > self.cont_width
            || (!self.cur_spans.is_empty() && self.cont_width == 0);
        if has_content && self.cur_width.saturating_add(space_w + word_w) > self.max_width {
            self.out
                .push(Line::from(std::mem::take(&mut self.cur_spans)));
            self.cur_width = start_line(&mut self.cur_spans, self.cont_prefix, self.prefix_style);
            self.pending_space = None;
        } else if let Some(sp_style) = self.pending_space.take() {
            push_span(&mut self.cur_spans, " ", sp_style);
            self.cur_width = self.cur_width.saturating_add(1);
        }

        if word_w <= self.max_width.saturating_sub(self.cur_width).max(1) {
            push_span(&mut self.cur_spans, word, style);
            self.cur_width = self.cur_width.saturating_add(word_w);
            return;
        }
        for g in word.graphemes(true) {
            let gw = g.width();
            if self.cur_width > self.cont_width
                && self.cur_width.saturating_add(gw) > self.max_width
            {
                self.out
                    .push(Line::from(std::mem::take(&mut self.cur_spans)));
                self.cur_width =
                    start_line(&mut self.cur_spans, self.cont_prefix, self.prefix_style);
            }
            push_span(&mut self.cur_spans, g, style);
            self.cur_width = self.cur_width.saturating_add(gw);
        }
    }
}

pub(super) fn looks_like_unified_diff(body: &str) -> bool {
    let mut has_hunk = false;
    let mut has_change = false;
    for line in body.lines() {
        if line.starts_with("@@ ") && line.contains(" @@") {
            has_hunk = true;
        } else if (line.starts_with('+') && !line.starts_with("+++"))
            || (line.starts_with('-') && !line.starts_with("---"))
        {
            has_change = true;
        }
    }
    has_hunk && has_change
}

pub(super) fn diff_line_style(line: &str, theme: Theme) -> Style {
    if line.starts_with("+++") || line.starts_with("---") {
        theme.secondary().add_modifier(Modifier::BOLD)
    } else if line.starts_with("@@") {
        theme.diff_hunk()
    } else if line.starts_with('+') {
        theme.diff_add()
    } else if line.starts_with('-') {
        theme.diff_remove()
    } else {
        theme.code_block()
    }
}

fn start_line(spans: &mut Vec<Span<'static>>, prefix: &str, style: Style) -> usize {
    if !prefix.is_empty() {
        spans.push(Span::styled(prefix.to_owned(), style));
    }
    prefix.width()
}

fn push_span(spans: &mut Vec<Span<'static>>, text: &str, style: Style) {
    if let Some(last) = spans.last_mut()
        && last.style == style
    {
        last.content.to_mut().push_str(text);
        return;
    }
    spans.push(Span::styled(text.to_owned(), style));
}

/// Truncate a line prefix (quotes / list indentation) to at most `max_width`
/// display cells without splitting grapheme clusters.
pub(super) fn cap_prefix_width(prefix: &str, max_width: usize) -> String {
    if prefix.width() <= max_width {
        return prefix.to_owned();
    }
    let mut out = String::new();
    let mut w = 0usize;
    for g in prefix.graphemes(true) {
        let gw = g.width();
        if w.saturating_add(gw) > max_width {
            break;
        }
        out.push_str(g);
        w = w.saturating_add(gw);
    }
    out
}

/// Wrap a literal code/diff line or fence header by grapheme display width to
/// `max_width`, preserving `prefix` and `style` on every continuation line.
pub(super) fn wrap_prefixed_literal(
    text: &str,
    style: Style,
    prefix: &str,
    prefix_style: Style,
    max_width: usize,
) -> Vec<Line<'static>> {
    let max_width = max_width.max(1);
    let prefix_w = prefix.width();
    let use_prefix = !prefix.is_empty() && prefix_w < max_width;
    let effective_prefix = if use_prefix { prefix } else { "" };
    let body_budget = if use_prefix {
        max_width - prefix_w
    } else {
        max_width
    };

    if text.is_empty() {
        let mut spans = Vec::new();
        if use_prefix {
            spans.push(Span::styled(effective_prefix.to_owned(), prefix_style));
        }
        return vec![Line::from(spans)];
    }

    let mut out = Vec::new();
    let mut chunk = String::new();
    let mut chunk_w = 0usize;
    for g in text.graphemes(true) {
        let gw = g.width();
        if !chunk.is_empty() && chunk_w.saturating_add(gw) > body_budget {
            out.push(make_prefixed_line(
                effective_prefix,
                prefix_style,
                &chunk,
                style,
            ));
            chunk.clear();
            chunk_w = 0;
        }
        chunk.push_str(g);
        chunk_w = chunk_w.saturating_add(gw);
    }
    if !chunk.is_empty() {
        out.push(make_prefixed_line(
            effective_prefix,
            prefix_style,
            &chunk,
            style,
        ));
    }
    out
}

fn make_prefixed_line(
    prefix: &str,
    prefix_style: Style,
    body: &str,
    body_style: Style,
) -> Line<'static> {
    if prefix.is_empty() {
        Line::from(Span::styled(body.to_owned(), body_style))
    } else {
        Line::from(vec![
            Span::styled(prefix.to_owned(), prefix_style),
            Span::styled(body.to_owned(), body_style),
        ])
    }
}
