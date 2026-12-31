/*!
 * 1-row priority-truncated ANSI-16 status bar (`P0` -> `P4`, strictly
 * right-to-left drop) and `< 24x6` tiny-pane single-line degradation.
 */
use crate::{markdown::Theme, state::UiState};
use kalita_core::{Phase, sanitize::sanitize_single_line};
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::{Modifier, Style},
    text::{Line, Span},
    widgets::Widget,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Render the single-line `< 24x6` degraded status banner without panicking.
pub fn render_tiny_pane(buf: &mut Buffer, area: Rect, state: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = state.theme();
    let mode = mode_label(state);
    let phase = short_phase_label(state);
    let spans = vec![
        Span::styled(mode.0, mode.1),
        Span::styled(" · ", theme.secondary()),
        Span::styled(phase, theme.secondary()),
        Span::styled(" · window too small", theme.warning()),
    ];
    let clipped = clip_spans(spans, usize::from(area.width));
    let row = Rect::new(area.x, area.y, area.width, 1);
    Line::from(clipped).render(row, buf);
}

/// Render the 1-row priority-truncated status bar (`P0` -> `P4`).
pub fn render_status_bar(buf: &mut Buffer, area: Rect, state: &UiState) {
    if area.width == 0 || area.height == 0 {
        return;
    }
    let theme = state.theme();
    let width = usize::from(area.width);
    let sep = Span::styled(" · ", theme.secondary());
    let sep_w = 3usize;

    let mut out = build_p0(state, theme);
    let mut used = spans_width(&out);

    let p1 = build_p1(state, theme);
    let p1_w = spans_width(&p1);
    let mut p1_included = false;
    if !p1.is_empty() && used.saturating_add(sep_w + p1_w) <= width {
        out.push(sep.clone());
        out.extend(p1);
        used += sep_w + p1_w;
        p1_included = true;
    } else if state.core.missed > 0 {
        // Keep `[miss!]` visible on narrow (40-col) panes even when spend/turns drop.
        let miss = Span::styled(" [miss!]", theme.warning());
        let miss_w = miss.content.as_ref().width();
        if used.saturating_add(miss_w) <= width {
            out.push(miss);
            used += miss_w;
        }
    }

    if p1_included {
        let p2 = build_p2(state, theme);
        let p2_w = spans_width(&p2);
        let mut p2_included = false;
        if !p2.is_empty() && used.saturating_add(sep_w + p2_w) <= width {
            out.push(sep.clone());
            out.extend(p2);
            used += sep_w + p2_w;
            p2_included = true;
        }

        if p2_included {
            let p4 = build_p4(state, theme);
            let p4_w = spans_width(&p4);
            if !p4.is_empty() && used.saturating_add(sep_w + p4_w) <= width {
                out.push(sep);
                out.extend(p4);
            }
        }
    }

    let final_spans = clip_spans(out, width);
    Line::from(final_spans).render(area, buf);
}

fn mode_label(state: &UiState) -> (String, Style) {
    let theme = state.theme();
    let manual = state.meta.as_ref().is_some_and(|m| m.manual_mode);
    if manual {
        (
            "MANUAL".to_owned(),
            theme.warning().add_modifier(Modifier::BOLD),
        )
    } else {
        ("AUTO".to_owned(), theme.success())
    }
}

fn short_phase_label(state: &UiState) -> String {
    match state.core.phase {
        Phase::Idle => "Idle".to_owned(),
        Phase::Ready => "Ready".to_owned(),
        Phase::Asking(_) => "Ask".to_owned(),
        Phase::Running(..) => "Run".to_owned(),
    }
}

fn build_p0(state: &UiState, theme: Theme) -> Vec<Span<'static>> {
    let (mode_text, mode_style) = mode_label(state);
    let mut spans = vec![Span::styled(mode_text, mode_style)];
    let pending = state.approvals.len();
    if pending > 0 {
        spans.push(Span::styled(
            format!(" [!{pending}]"),
            theme.warning().add_modifier(Modifier::BOLD),
        ));
    }
    spans.push(Span::styled(" · ", theme.secondary()));

    let (phase_text, phase_style) = match state.core.phase {
        Phase::Idle => ("Idle".to_owned(), theme.secondary()),
        Phase::Ready => ("Ready".to_owned(), theme.secondary()),
        Phase::Asking(_) => ("Ask".to_owned(), theme.human()),
        Phase::Running(..) => {
            let elapsed_s = state
                .active_running_started_at()
                .map_or(0, |start| state.now.saturating_sub(start) / 1000);
            (format!("Run {elapsed_s}s"), theme.human())
        }
    };
    spans.push(Span::styled(phase_text, phase_style));
    spans
}

fn build_p1(state: &UiState, theme: Theme) -> Vec<Span<'static>> {
    let cost_text = match state.core.total.cost {
        Some(cost) if cost.is_finite() => {
            let limit = state.meta.as_ref().map_or(0.0, |m| m.cost_limit);
            if limit.is_finite() && limit > 0.0 {
                format!("${cost:.2}/${limit:.2}")
            } else {
                format!("${cost:.2}")
            }
        }
        _ => "$—".to_owned(),
    };

    let turns_limit = state.meta.as_ref().map_or(0, |m| m.turns_limit);
    let turns_text = if turns_limit > 0 {
        format!("{}/{}t", state.core.turns, turns_limit)
    } else {
        format!("{}t", state.core.turns)
    };

    let mut spans = vec![
        Span::styled(cost_text, theme.primary()),
        Span::styled(" · ", theme.secondary()),
        Span::styled(turns_text, theme.secondary()),
    ];
    if state.core.missed > 0 {
        spans.push(Span::styled(" [miss!]", theme.warning()));
    }
    spans
}

fn build_p2(state: &UiState, theme: Theme) -> Vec<Span<'static>> {
    let window_limit = state.meta.as_ref().map_or(0, |m| m.window_limit);
    let ctx_text = if window_limit > 0 {
        let pct = (u128::from(state.core.last.context) * 100) / u128::from(window_limit);
        format!("ctx {pct}%")
    } else {
        format!("ctx {}", format_compact_tokens(state.core.last.context))
    };

    let (cache_text, cache_style) = if state.core.last.input > 0 {
        let pct = ((u128::from(state.core.last.cached) * 100) / u128::from(state.core.last.input))
            .min(100);
        let style = if state.core.missed > 0 {
            theme.warning()
        } else if pct >= 80 {
            theme.success()
        } else {
            theme.secondary()
        };
        (format!("c:{pct}%"), style)
    } else {
        ("c:—".to_owned(), theme.secondary())
    };

    vec![
        Span::styled(ctx_text, theme.secondary()),
        Span::styled(" · ", theme.secondary()),
        Span::styled(cache_text, cache_style),
    ]
}

fn build_p4(state: &UiState, theme: Theme) -> Vec<Span<'static>> {
    let Some(meta) = &state.meta else {
        return Vec::new();
    };
    let model = sanitize_single_line(&meta.model);
    if model.is_empty() {
        return Vec::new();
    }
    let mut spans = vec![Span::styled(model, theme.secondary())];
    if let Some(branch) = &meta.branch {
        let clean_branch = sanitize_single_line(branch);
        if !clean_branch.is_empty() {
            spans.push(Span::styled(" · ", theme.secondary()));
            spans.push(Span::styled(clean_branch, theme.secondary()));
        }
    }
    spans
}

pub(crate) fn format_compact_tokens(tokens: u64) -> String {
    if tokens >= 1000 {
        format!("{:.1}k", tokens as f64 / 1000.0)
    } else {
        tokens.to_string()
    }
}

pub(crate) fn spans_width(spans: &[Span<'_>]) -> usize {
    spans.iter().map(|s| s.content.as_ref().width()).sum()
}

pub(crate) fn clip_spans(spans: Vec<Span<'static>>, max_width: usize) -> Vec<Span<'static>> {
    if max_width == 0 {
        return Vec::new();
    }
    let mut out = Vec::new();
    let mut used = 0usize;
    for span in spans {
        let text = span.content.as_ref();
        let w = text.width();
        if used.saturating_add(w) <= max_width {
            used += w;
            out.push(span);
            continue;
        }
        let rem = max_width.saturating_sub(used);
        if rem > 0 {
            let mut partial = String::new();
            let mut pw = 0usize;
            for g in text.graphemes(true) {
                let gw = g.width();
                if pw.saturating_add(gw) > rem {
                    break;
                }
                partial.push_str(g);
                pw += gw;
            }
            if !partial.is_empty() {
                out.push(Span::styled(partial, span.style));
            }
        }
        break;
    }
    out
}
