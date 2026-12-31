/*!
 * Full-area modal renderers for unfamiliar `.kalita/` [`TrustPromptState`] and
 * scrollable WYSIWYG `manual` approval review cards.
 */
use crate::{
    markdown::Theme,
    render::{blocks::wrap_plain, status::clip_spans},
    state::{ApprovalCard, TrustPromptState, UiState},
};
use kalita_core::sanitize::{HIDDEN_CHARS_WARNING, escape_visible, sanitize_single_line};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Widget,
};

/// Render the unfamiliar `.kalita/` trust confirmation modal and clamp scroll bounds.
pub fn render_trust_prompt(
    buf: &mut Buffer,
    area: Rect,
    prompt: &mut TrustPromptState,
    theme: Theme,
    notice: Option<&str>,
) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let width = usize::from(area.width);
    let mut header_lines: Vec<Line<'static>> = Vec::new();
    header_lines.push(Line::from(clip_spans(
        vec![Span::styled(
            "UNFAMILIAR .kalita/ DIRECTORY — CONFIRM BEFORE LOADING",
            theme.warning().add_modifier(Modifier::BOLD),
        )],
        width,
    )));
    header_lines.push(Line::from(clip_spans(
        vec![
            Span::styled("repo: ", theme.secondary()),
            Span::styled(sanitize_single_line(&prompt.repo_path), theme.primary()),
        ],
        width,
    )));

    if !prompt.config_summary.is_empty() {
        for line in prompt.config_summary.lines() {
            for wrapped in wrap_plain(&sanitize_single_line(line), width.saturating_sub(2).max(1)) {
                header_lines.push(Line::from(vec![
                    Span::styled("  ", theme.secondary()),
                    Span::styled(wrapped, theme.secondary()),
                ]));
            }
        }
    }
    header_lines.push(Line::from(Span::styled(
        "─".repeat(width),
        theme.secondary(),
    )));

    let footer = Line::from(clip_spans(
        vec![
            Span::styled("[o]", theme.human()),
            Span::styled(" trust once  ", theme.primary()),
            Span::styled("[p]", theme.warning().add_modifier(Modifier::BOLD)),
            Span::styled(" trust repo  ", theme.primary()),
            Span::styled("[a / Esc]", theme.error()),
            Span::styled(" abort", theme.primary()),
        ],
        width,
    ));

    let body_lines: Vec<Line<'static>> = if prompt.entries.is_empty() {
        vec![Line::from(Span::styled(
            "  (no entries discovered under .kalita/)",
            theme.secondary(),
        ))]
    } else {
        prompt
            .entries
            .iter()
            .flat_map(|entry| {
                let clean = sanitize_single_line(entry);
                wrap_plain(&clean, width.saturating_sub(4).max(1))
                    .into_iter()
                    .enumerate()
                    .map(move |(i, seg)| {
                        let prefix = if i == 0 { "  · " } else { "    " };
                        Line::from(vec![
                            Span::styled(prefix, theme.secondary()),
                            Span::styled(seg, theme.primary()),
                        ])
                    })
            })
            .collect()
    };

    let notice_line = notice.map(|msg| {
        Line::from(clip_spans(
            vec![Span::styled(sanitize_single_line(msg), theme.warning())],
            width,
        ))
    });
    let max_scroll = render_modal_frame(
        buf,
        area,
        &header_lines,
        &body_lines,
        prompt.scroll,
        notice_line,
        footer,
    );
    prompt.set_scroll_bounds(max_scroll);
}

/// Render the scrollable WYSIWYG `manual` approval review card and clamp scroll bounds.
pub fn render_approval_card(buf: &mut Buffer, area: Rect, state: &mut UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let Some(card) = state.approvals.current().cloned() else {
        return;
    };
    let theme = state.theme();
    let width = usize::from(area.width);
    let idx = state.approvals.selected_index() + 1;
    let total = state.approvals.len();
    let guard_active = state.approvals.guard_active(state.now);
    let notice_line = state.active_notice().map(|msg| {
        Line::from(clip_spans(
            vec![Span::styled(sanitize_single_line(msg), theme.warning())],
            width,
        ))
    });

    let header_lines = build_approval_header(&card, idx, total, width, theme);
    let body_lines = build_approval_body(&card, width, theme);

    let footer = if guard_active {
        Line::from(clip_spans(
            vec![
                Span::styled("queue changed (guard active) · ", theme.warning()),
                Span::styled("[Esc] collapse", theme.secondary()),
                Span::styled(" · [←/→] switch", theme.secondary()),
            ],
            width,
        ))
    } else {
        let mut spans = vec![
            Span::styled("[y]", theme.success().add_modifier(Modifier::BOLD)),
            Span::styled(" allow once  ", theme.primary()),
            Span::styled("[n]", theme.error().add_modifier(Modifier::BOLD)),
            Span::styled(" deny  ", theme.primary()),
            Span::styled("[Esc]", theme.secondary()),
            Span::styled(" collapse", theme.secondary()),
        ];
        if total > 1 {
            spans.push(Span::styled("  [←/→] switch", theme.secondary()));
        }
        Line::from(clip_spans(spans, width))
    };

    let max_scroll = render_modal_frame(
        buf,
        area,
        &header_lines,
        &body_lines,
        state.approvals.scroll(),
        notice_line,
        footer,
    );
    state.approvals.set_scroll_bounds(max_scroll);
}

fn build_approval_header(
    card: &ApprovalCard,
    idx: usize,
    total: usize,
    width: usize,
    theme: Theme,
) -> Vec<Line<'static>> {
    let title_spans = vec![
        Span::styled(
            format!("[APPROVAL {idx}/{total}]"),
            theme.warning().add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" bash (ticket #{})", card.ticket), theme.primary()),
    ];

    let mut lines = vec![Line::from(clip_spans(title_spans, width))];

    // Place warning badges on dedicated header line(s) so both stay visible even at 24-30 cols.
    if card.hidden_chars && card.truncated && width < 28 {
        lines.push(Line::from(clip_spans(
            vec![Span::styled(
                HIDDEN_CHARS_WARNING,
                theme.error().add_modifier(Modifier::BOLD),
            )],
            width,
        )));
        lines.push(Line::from(clip_spans(
            vec![Span::styled("[truncated]", theme.warning())],
            width,
        )));
    } else if card.hidden_chars || card.truncated {
        let mut badge_spans = Vec::new();
        if card.hidden_chars {
            badge_spans.push(Span::styled(
                HIDDEN_CHARS_WARNING,
                theme.error().add_modifier(Modifier::BOLD),
            ));
        }
        if card.truncated {
            if !badge_spans.is_empty() {
                badge_spans.push(Span::styled(" ", theme.primary()));
            }
            badge_spans.push(Span::styled("[truncated]", theme.warning()));
        }
        lines.push(Line::from(clip_spans(badge_spans, width)));
    }

    if !card.reason.is_empty() {
        lines.push(Line::from(clip_spans(
            vec![
                Span::styled("reason: ", theme.secondary()),
                Span::styled(sanitize_single_line(&card.reason), theme.secondary()),
            ],
            width,
        )));
    }
    lines.push(Line::from(Span::styled(
        "─".repeat(width),
        theme.secondary(),
    )));
    lines
}

fn build_approval_body(card: &ApprovalCard, width: usize, theme: Theme) -> Vec<Line<'static>> {
    // Re-escape defensively right before writing spans so no raw control can leak.
    let safe_cmd = escape_visible(&card.command).text;
    let body_w = width.saturating_sub(2).max(1);
    let mut lines = Vec::new();
    for raw_line in safe_cmd.split('\n') {
        for seg in wrap_plain(raw_line, body_w) {
            lines.push(Line::from(vec![
                Span::styled("│ ", theme.warning()),
                Span::styled(seg, theme.primary()),
            ]));
        }
    }
    if card.truncated {
        lines.push(Line::from(Span::styled(
            "│ ... [command preview truncated]",
            theme.warning(),
        )));
    }
    lines
}

fn render_modal_frame(
    buf: &mut Buffer,
    area: Rect,
    header: &[Line<'static>],
    body: &[Line<'static>],
    scroll: usize,
    notice: Option<Line<'static>>,
    footer: Line<'static>,
) -> usize {
    let total_h = usize::from(area.height);
    if total_h == 0 {
        return 0;
    }
    if total_h == 1 {
        let line = notice.unwrap_or(footer);
        line.render(area, buf);
        return 0;
    }

    let show_notice = notice.is_some() && total_h >= header.len().min(3) + 3;
    let bottom_rows = 1 + usize::from(show_notice);
    let max_header = total_h.saturating_sub(bottom_rows + 1);
    let header_rows = header.len().min(max_header);

    for (idx, line) in header.iter().take(header_rows).enumerate() {
        let row = Rect::new(area.x, area.y.saturating_add(idx as u16), area.width, 1);
        line.clone().render(row, buf);
    }

    let footer_y = area.y.saturating_add(area.height.saturating_sub(1));
    footer.render(Rect::new(area.x, footer_y, area.width, 1), buf);

    if show_notice && let Some(notice_line) = notice {
        let notice_y = footer_y.saturating_sub(1);
        notice_line.render(Rect::new(area.x, notice_y, area.width, 1), buf);
    }

    let body_rows = total_h.saturating_sub(header_rows + bottom_rows);
    if body_rows == 0 {
        return 0;
    }
    let max_scroll = body.len().saturating_sub(body_rows);
    let clamped_scroll = scroll.min(max_scroll);

    for (offset, line) in body.iter().skip(clamped_scroll).take(body_rows).enumerate() {
        let y = area.y.saturating_add((header_rows + offset) as u16);
        line.clone()
            .render(Rect::new(area.x, y, area.width, 1), buf);
    }
    max_scroll
}
