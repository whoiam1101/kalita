/*!
 * Per-block ANSI-16 stream layout and width-keyed height measurement: renders
 * human/non-human turns, Markdown replies, running/finished `bash` blocks,
 * context unload notices, problems, reverts, and stop markers without raw `ESC`.
 */
use crate::{
    markdown::{Theme, effective_prose_width, render_markdown},
    render::status::clip_spans,
    state::{
        BlockKind, CommandBlock, ExpandState, LayoutCache, NonHumanKind, StreamBlock, UiState,
        stream::format_unload_summary,
    },
};
use kalita_core::{
    Millis, Phase, RunStatus, Stop,
    sanitize::{sanitize_multi_line, sanitize_single_line},
};
use ratatui::{
    style::{Modifier, Style},
    text::{Line, Span},
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const SPINNER_FRAMES: [char; 10] = ['⠋', '⠙', '⠹', '⠸', '⠼', '⠴', '⠦', '⠧', '⠇', '⠏'];

/// Deterministic braille spinner glyph driven strictly by injected `now: Millis`.
#[must_use]
pub const fn spinner_char(now: Millis) -> char {
    let idx = ((now / 100) % 10) as usize;
    SPINNER_FRAMES[idx]
}

/// Measure a block's visual line height using its lazy width-keyed [`LayoutCache`].
pub fn measure_block_height(
    block: &mut StreamBlock,
    width: u16,
    max_prose: u16,
    viewport_rows: u16,
    selected: bool,
    theme: Theme,
    now: Millis,
) -> usize {
    let width = width.max(1);
    let prose_width = effective_prose_width(width, max_prose);
    let depends_on_viewport = matches!(
        &block.kind,
        BlockKind::Command(cmd) if cmd.expand == ExpandState::Auto && cmd.shows_body()
    );
    if let Some(cache) = block.cache
        && cache.width == width
        && cache.prose_width == prose_width
        && cache.selected == selected
        && cache.rev == block.rev
        && (!depends_on_viewport || cache.viewport_rows == viewport_rows)
    {
        return cache.line_count;
    }

    let lines = layout_block(block, width, max_prose, viewport_rows, selected, theme, now);
    let line_count = lines.len().max(1);
    block.cache = Some(LayoutCache {
        width,
        prose_width,
        viewport_rows,
        selected,
        rev: block.rev,
        line_count,
    });
    line_count
}

/// Lay out one [`StreamBlock`] into sanitized, styled `ratatui` lines.
#[must_use]
pub fn layout_block(
    block: &StreamBlock,
    width: u16,
    max_prose: u16,
    viewport_rows: u16,
    selected: bool,
    theme: Theme,
    now: Millis,
) -> Vec<Line<'static>> {
    let full_w = width.max(1);
    let inner_w = if selected && full_w > 2 {
        full_w - 2
    } else {
        full_w
    };
    let prose_w = effective_prose_width(full_w, max_prose).min(inner_w);

    let mut lines = match &block.kind {
        BlockKind::UserHuman { text } => layout_prefixed_prose(
            &sanitize_multi_line(text),
            "❯ ",
            "  ",
            theme.human(),
            theme.primary(),
            usize::from(prose_w),
        ),
        BlockKind::UserNonHuman {
            kind,
            text,
            expanded,
        } => layout_non_human(*kind, text, *expanded, usize::from(prose_w), theme),
        BlockKind::Assistant { text } => render_markdown(text, prose_w, inner_w, theme),
        BlockKind::Command(cmd) => {
            layout_command(cmd, usize::from(inner_w), viewport_rows, theme, now)
        }
        BlockKind::Unload {
            freed,
            paid,
            price,
            applied,
        } => {
            let text = format!(
                "↳ {}",
                format_unload_summary(*freed, *paid, *price, *applied)
            );
            vec![Line::from(clip_spans(
                vec![Span::styled(text, theme.accent())],
                usize::from(inner_w),
            ))]
        }
        BlockKind::Problem(msg) => layout_prefixed_prose(
            &sanitize_multi_line(msg),
            "! ",
            "  ",
            theme.warning().add_modifier(Modifier::BOLD),
            theme.warning(),
            usize::from(prose_w),
        ),
        BlockKind::Revert => vec![Line::from(clip_spans(
            vec![Span::styled(
                "↺ transcript edit reverted by provider",
                theme.warning(),
            )],
            usize::from(inner_w),
        ))],
        BlockKind::Stop { why, detail } => layout_stop(*why, detail, usize::from(prose_w), theme),
    };

    if lines.is_empty() {
        lines.push(Line::default());
    }

    if selected && full_w > 2 {
        lines = lines
            .into_iter()
            .map(|mut line| {
                let mut spans = Vec::with_capacity(line.spans.len() + 1);
                spans.push(Span::styled("▎ ", theme.human()));
                spans.append(&mut line.spans);
                Line::from(spans)
            })
            .collect();
    }

    lines
}

/// Lay out the active live streaming assistant reply (`Phase::Asking`).
#[must_use]
pub fn layout_live_tail(state: &UiState, width: u16) -> Vec<Line<'static>> {
    if !matches!(state.core.phase, Phase::Asking(_)) {
        return Vec::new();
    }
    let theme = state.theme();
    let full_w = width.max(1);
    let prose_w = effective_prose_width(full_w, state.options.max_prose_width);
    let spin = spinner_char(state.now);
    let mut lines = Vec::new();

    if state.live_retried {
        lines.push(Line::from(Span::styled("↻ retry", theme.warning())));
    }
    if state.live_text.is_empty() {
        lines.push(Line::from(vec![
            Span::styled(format!("{spin} "), theme.human()),
            Span::styled("thinking...", theme.secondary()),
        ]));
    } else {
        lines.extend(render_markdown(&state.live_text, prose_w, full_w, theme));
        lines.push(Line::from(Span::styled(format!("{spin}"), theme.human())));
    }
    lines
}

fn layout_non_human(
    kind: NonHumanKind,
    text: &str,
    expanded: bool,
    prose_w: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    let clean = sanitize_multi_line(text);
    let first_line = sanitize_single_line(clean.lines().next().unwrap_or_default());
    let (prefix, tag, tag_style, rest) = match kind {
        NonHumanKind::Memory => {
            let trimmed = first_line
                .trim_start()
                .strip_prefix("[memory]")
                .map_or(first_line.as_str(), str::trim_start);
            ("↳ ", "[memory]", theme.accent(), trimmed)
        }
        NonHumanKind::Harness => ("· ", "[harness]", theme.non_human(), first_line.as_str()),
    };

    let mut header_spans = vec![
        Span::styled(prefix, theme.non_human()),
        Span::styled(tag, tag_style),
    ];
    if !rest.is_empty() {
        header_spans.push(Span::styled(format!(" {rest}"), theme.non_human()));
    }
    let mut lines = vec![Line::from(clip_spans(header_spans, prose_w))];

    if expanded {
        for extra in clean.lines().skip(1) {
            for seg in wrap_plain(
                &sanitize_single_line(extra),
                prose_w.saturating_sub(2).max(1),
            ) {
                lines.push(Line::from(vec![
                    Span::styled("  ", theme.non_human()),
                    Span::styled(seg, theme.non_human()),
                ]));
            }
        }
    }
    lines
}

fn layout_command(
    cmd: &CommandBlock,
    full_w: usize,
    viewport_rows: u16,
    theme: Theme,
    now: Millis,
) -> Vec<Line<'static>> {
    let mut lines = vec![command_header(cmd, full_w, theme, now)];
    if !cmd.shows_body() {
        return lines;
    }

    let snapshot = cmd.ring.snapshot_lines();
    let max_body_lines = match cmd.expand {
        ExpandState::Expanded => snapshot.len(),
        ExpandState::Collapsed => 0,
        ExpandState::Auto => match cmd.status {
            None => (usize::from(viewport_rows) / 3).clamp(1, 6),
            Some(RunStatus::Error | RunStatus::Denied) => {
                (usize::from(viewport_rows) / 2).clamp(1, 12)
            }
            _ => 0,
        },
    };

    if snapshot.is_empty() {
        return lines;
    }

    let skip = snapshot.len().saturating_sub(max_body_lines);
    if cmd.ring.truncated_bytes() > 0 || cmd.ring.evicted_lines() > 0 || skip > 0 {
        let marker = if cmd.ring.truncated_bytes() > 0 || cmd.ring.evicted_lines() > 0 {
            "│ ... [truncated]"
        } else {
            "│ ..."
        };
        lines.push(Line::from(clip_spans(
            vec![Span::styled(marker, theme.secondary())],
            full_w,
        )));
    }

    let body_w = full_w.saturating_sub(2).max(1);
    for raw_line in snapshot.into_iter().skip(skip) {
        lines.extend(wrap_styled_gutter_line(raw_line, body_w, theme.secondary()));
    }
    lines
}

fn command_header(cmd: &CommandBlock, full_w: usize, theme: Theme, now: Millis) -> Line<'static> {
    let label = sanitize_single_line(&cmd.label);
    let mut spans = Vec::new();
    match cmd.status {
        None => {
            let spin = spinner_char(now);
            let elapsed_ms = cmd.started_at.map_or(0, |start| now.saturating_sub(start));
            spans.push(Span::styled(format!("{spin} "), theme.human()));
            spans.push(Span::styled(label, theme.primary()));
            spans.push(Span::styled(
                format!(" · {}", format_elapsed(elapsed_ms)),
                theme.secondary(),
            ));
        }
        Some(RunStatus::Ok) => {
            spans.push(Span::styled("✓ ", theme.success()));
            spans.push(Span::styled(label, theme.secondary()));
            append_live_metrics(&mut spans, cmd, theme);
        }
        Some(RunStatus::Error) => {
            spans.push(Span::styled("✗ ", theme.error()));
            spans.push(Span::styled(label, theme.primary()));
            let tag = cmd
                .exit_summary
                .as_deref()
                .map(sanitize_single_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "error".to_owned());
            spans.push(Span::styled(format!(" · {tag}"), theme.error()));
            append_live_metrics(&mut spans, cmd, theme);
        }
        Some(RunStatus::Denied) => {
            spans.push(Span::styled("✗ ", theme.error()));
            spans.push(Span::styled(label, theme.primary()));
            let tag = cmd
                .exit_summary
                .as_deref()
                .map(sanitize_single_line)
                .filter(|s| !s.is_empty())
                .unwrap_or_else(|| "denied".to_owned());
            spans.push(Span::styled(format!(" · {tag}"), theme.error()));
        }
        Some(RunStatus::Interrupted) => {
            spans.push(Span::styled("⊘ ", theme.warning()));
            spans.push(Span::styled(label, theme.secondary()));
            spans.push(Span::styled(" · interrupted", theme.warning()));
        }
        Some(RunStatus::NotRun) => {
            spans.push(Span::styled("· ", theme.secondary()));
            spans.push(Span::styled(label, theme.secondary()));
            spans.push(Span::styled(" · not run", theme.secondary()));
        }
        Some(RunStatus::Unknown) => {
            spans.push(Span::styled(
                "? ",
                theme.error().add_modifier(Modifier::BOLD),
            ));
            spans.push(Span::styled(label, theme.warning()));
            let clean_out = sanitize_single_line(&cmd.out);
            let suffix = if clean_out.is_empty() {
                " · unknown (crash — not rerun)".to_owned()
            } else {
                format!(" · unknown (crash — not rerun · {clean_out})")
            };
            spans.push(Span::styled(suffix, theme.warning()));
        }
    }
    Line::from(clip_spans(spans, full_w))
}

fn append_live_metrics(spans: &mut Vec<Span<'static>>, cmd: &CommandBlock, theme: Theme) {
    if let Some(ms) = cmd.elapsed_ms {
        spans.push(Span::styled(
            format!(" · {}", format_elapsed(ms)),
            theme.secondary(),
        ));
    }
    let line_count = cmd.total_lines.or_else(|| {
        let seen = cmd.ring.total_lines_seen();
        (seen > 0).then_some(seen)
    });
    if let Some(lines) = line_count {
        spans.push(Span::styled(format!(" · {lines}L"), theme.secondary()));
    }
}

fn layout_stop(why: Stop, detail: &str, prose_w: usize, theme: Theme) -> Vec<Line<'static>> {
    let (icon, label, style) = match why {
        Stop::Done => return Vec::new(),
        Stop::Truncated => ("! ", "truncated", theme.warning()),
        Stop::Refused => ("! ", "refused", theme.warning()),
        Stop::Interrupted => ("⊘ ", "interrupted", theme.warning()),
        Stop::Limit => ("! ", "limit", theme.warning()),
        Stop::Overflow => ("✗ ", "overflow", theme.error()),
        Stop::Fault => ("✗ ", "fault", theme.error()),
        Stop::Crash => ("✗ ", "crash", theme.error()),
    };
    let clean = sanitize_single_line(detail);
    let body = if clean.is_empty() {
        label.to_owned()
    } else {
        format!("{label}: {clean}")
    };
    layout_prefixed_prose(&body, icon, "  ", style, style, prose_w)
}

fn layout_prefixed_prose(
    text: &str,
    first_prefix: &str,
    cont_prefix: &str,
    prefix_style: Style,
    text_style: Style,
    max_width: usize,
) -> Vec<Line<'static>> {
    let max_width = max_width.max(1);
    let p_w = first_prefix.width();
    let use_prefix = p_w < max_width;
    let body_w = if use_prefix {
        max_width - p_w
    } else {
        max_width
    };

    let mut out = Vec::new();
    let mut first = true;
    for raw_line in text.split('\n') {
        for seg in wrap_plain(raw_line, body_w) {
            let mut spans = Vec::new();
            if use_prefix {
                let p = if first { first_prefix } else { cont_prefix };
                spans.push(Span::styled(p.to_owned(), prefix_style));
            }
            spans.push(Span::styled(seg, text_style));
            out.push(Line::from(spans));
            first = false;
        }
    }
    out
}

fn wrap_styled_gutter_line(
    line: Line<'static>,
    body_w: usize,
    gutter_style: Style,
) -> Vec<Line<'static>> {
    if line.spans.is_empty() {
        return vec![Line::from(Span::styled("│ ", gutter_style))];
    }
    let mut out = Vec::new();
    let mut cur_spans = vec![Span::styled("│ ", gutter_style)];
    let mut cur_w = 0usize;

    for span in line.spans {
        let style = span.style;
        for g in span.content.as_ref().graphemes(true) {
            let gw = g.width();
            if cur_w > 0 && cur_w.saturating_add(gw) > body_w {
                out.push(Line::from(cur_spans));
                cur_spans = vec![Span::styled("│ ", gutter_style)];
                cur_w = 0;
            }
            if cur_spans.len() > 1
                && let Some(last) = cur_spans.last_mut()
                && last.style == style
            {
                last.content.to_mut().push_str(g);
            } else {
                cur_spans.push(Span::styled(g.to_owned(), style));
            }
            cur_w = cur_w.saturating_add(gw);
        }
    }
    out.push(Line::from(cur_spans));
    out
}

pub(crate) fn wrap_plain(text: &str, max_width: usize) -> Vec<String> {
    if text.is_empty() {
        return vec![String::new()];
    }
    let limit = max_width.max(1);
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut cur_w = 0usize;
    for g in text.graphemes(true) {
        let gw = g.width();
        if !cur.is_empty() && cur_w.saturating_add(gw) > limit {
            out.push(cur);
            cur = String::new();
            cur_w = 0;
        }
        cur.push_str(g);
        cur_w = cur_w.saturating_add(gw);
    }
    out.push(cur);
    out
}

#[must_use]
pub fn format_elapsed(elapsed_ms: u64) -> String {
    if elapsed_ms < 60_000 {
        format!("{:.1}s", elapsed_ms as f64 / 1000.0)
    } else {
        let secs = elapsed_ms / 1000;
        format!("{}m{}s", secs / 60, secs % 60)
    }
}
