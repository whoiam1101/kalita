/*!
 * Virtualized borderless conversation stream viewport renderer: lays out only
 * visible blocks per frame, preserves `(block_id, line_offset)` anchors across
 * resize reflows, records mouse click hit-test ranges, and builds compact
 * banners above the status bar.
 */
pub use super::blocks::measure_block_height;

use super::blocks::{layout_block, layout_live_tail};
use crate::{
    markdown::effective_prose_width,
    render::status::clip_spans,
    state::{BlockHit, BlockId, FocusMode, LayoutCache, ScrollAnchor, UiState},
};
use kalita_core::sanitize::sanitize_single_line;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    style::Modifier,
    text::{Line, Span},
    widgets::Widget,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

struct VisibleRow {
    block_id: Option<BlockId>,
    line_offset: usize,
    line: Line<'static>,
}

/// Render the virtualized conversation stream into `area`, updating hit ranges
/// and lazy block height caches only for visible blocks.
pub fn render_stream(buf: &mut Buffer, area: Rect, state: &mut UiState) {
    state.block_hits.clear();
    state.last_stream_rows = area.height;
    if area.width == 0 || area.height == 0 {
        return;
    }

    let rows = if state.scroll.stuck_to_bottom {
        collect_tail_rows(area, state)
    } else {
        collect_anchored_rows(area, state)
    };

    if let Some(first_block_row) = rows.iter().find(|r| r.block_id.is_some())
        && let Some(block_id) = first_block_row.block_id
    {
        state.scroll.last_top_anchor = Some(ScrollAnchor {
            block_id,
            line_offset: first_block_row.line_offset,
        });
    } else {
        state.scroll.last_top_anchor = None;
    }

    let mut active_hit: Option<BlockHit> = None;
    for (idx, row) in rows.into_iter().take(usize::from(area.height)).enumerate() {
        let y = area.y.saturating_add(idx as u16);
        let rect = Rect::new(area.x, y, area.width, 1);
        row.line.render(rect, buf);

        match (active_hit, row.block_id) {
            (Some(mut hit), Some(id)) if hit.block_id == id => {
                hit.bottom_row = y.saturating_add(1);
                active_hit = Some(hit);
            }
            (Some(hit), next_id) => {
                state.block_hits.push(hit);
                active_hit = next_id.map(|id| BlockHit {
                    block_id: id,
                    top_row: y,
                    bottom_row: y.saturating_add(1),
                });
            }
            (None, Some(id)) => {
                active_hit = Some(BlockHit {
                    block_id: id,
                    top_row: y,
                    bottom_row: y.saturating_add(1),
                });
            }
            (None, None) => {}
        }
    }
    if let Some(hit) = active_hit {
        state.block_hits.push(hit);
    }

    if !state.scroll.stuck_to_bottom && state.scroll.has_new_output {
        render_new_output_pill(buf, area, state);
    }
}

/// Build compact banner lines displayed between the stream and status bar.
#[must_use]
pub fn build_banners(state: &UiState, width: u16) -> Vec<Line<'static>> {
    let width = usize::from(width);
    if width == 0 {
        return Vec::new();
    }
    let theme = state.theme();
    let mut lines = Vec::new();

    if let Some(crash) = &state.crash_banner {
        let mut spans = vec![Span::styled(
            "[CRASH] ",
            theme.error().add_modifier(Modifier::BOLD),
        )];
        if let Some(cmd) = &crash.command {
            spans.push(Span::styled(
                format!("{}: unknown (crash — not rerun)", sanitize_single_line(cmd)),
                theme.warning(),
            ));
            if let Some(out) = &crash.out {
                let clean_out = sanitize_single_line(out);
                if !clean_out.is_empty() {
                    spans.push(Span::styled(format!(" · {clean_out}"), theme.secondary()));
                }
            }
            if !crash.detail.is_empty() {
                spans.push(Span::styled(
                    format!(" · {}", sanitize_single_line(&crash.detail)),
                    theme.secondary(),
                ));
            }
        } else {
            let msg = if crash.detail.is_empty() {
                "interrupted by crash — not rerun".to_owned()
            } else {
                sanitize_single_line(&crash.detail)
            };
            spans.push(Span::styled(msg, theme.warning()));
        }
        lines.push(Line::from(clip_spans(spans, width)));
    }

    if !state.approvals.is_empty()
        && state.effective_focus() != FocusMode::ApprovalReview
        && let Some(card) = state.approvals.current()
    {
        let idx = state.approvals.selected_index() + 1;
        let total = state.approvals.len();
        let preview = card.banner_preview();
        let tag = format!("[APPROVAL {idx}/{total}] ");
        let open = "bash \"";
        let suffix = "\" · Ctrl+R review";
        let fixed_w = tag.width() + open.width() + suffix.width();
        let spans = if fixed_w < width {
            let avail = width - fixed_w;
            let trimmed = truncate_display_width(&preview, avail);
            vec![
                Span::styled(tag, theme.warning().add_modifier(Modifier::BOLD)),
                Span::styled(format!("{open}{trimmed}"), theme.primary()),
                Span::styled(suffix, theme.warning()),
            ]
        } else {
            vec![
                Span::styled(tag, theme.warning().add_modifier(Modifier::BOLD)),
                Span::styled("Ctrl+R review", theme.warning()),
            ]
        };
        lines.push(Line::from(clip_spans(spans, width)));
    }

    let queued = state.queued_count();
    if queued > 0 {
        let mut spans = vec![Span::styled(format!("[queued: {queued}]"), theme.human())];
        if let Some(preview) = state.queued_preview() {
            let clean = sanitize_single_line(preview);
            if !clean.is_empty() {
                spans.push(Span::styled(format!(" {clean}"), theme.secondary()));
            }
        }
        lines.push(Line::from(clip_spans(spans, width)));
    }

    if let Some(notice) = state.active_notice() {
        lines.push(Line::from(clip_spans(
            vec![Span::styled(sanitize_single_line(notice), theme.warning())],
            width,
        )));
    } else if state.effective_focus() == FocusMode::StreamBrowse {
        lines.push(Line::from(clip_spans(
            vec![Span::styled(
                "BROWSE · j/k nav · e expand · y copy · Esc input",
                theme.secondary(),
            )],
            width,
        )));
    }

    lines
}

fn collect_tail_rows(area: Rect, state: &mut UiState) -> Vec<VisibleRow> {
    let width = area.width.max(1);
    let view_h = usize::from(area.height);
    let max_prose = state.options.max_prose_width;
    let prose_w = effective_prose_width(width, max_prose);
    let theme = state.theme();
    let now = state.now;
    let selected = state.browse_selected_for_layout();

    let mut chunks: Vec<(Option<BlockId>, Vec<Line<'static>>)> = Vec::new();
    let mut accumulated = 0usize;

    let live = layout_live_tail(state, width);
    if !live.is_empty() {
        accumulated += live.len();
        chunks.push((None, live));
    }

    for idx in (0..state.blocks.len()).rev() {
        if accumulated >= view_h {
            break;
        }
        let block = &mut state.blocks[idx];
        let is_sel = selected == Some(block.id);
        let lines = layout_block(block, width, max_prose, area.height, is_sel, theme, now);
        block.cache = Some(LayoutCache {
            width,
            prose_width: prose_w,
            viewport_rows: area.height,
            selected: is_sel,
            rev: block.rev,
            line_count: lines.len().max(1),
        });
        accumulated += lines.len();
        chunks.push((Some(block.id), lines));
    }

    chunks.reverse();
    let skip = accumulated.saturating_sub(view_h);
    let mut skipped = 0usize;
    let mut out = Vec::with_capacity(view_h);

    for (block_id, lines) in chunks {
        for (line_offset, line) in lines.into_iter().enumerate() {
            if skipped < skip {
                skipped += 1;
                continue;
            }
            if out.len() >= view_h {
                break;
            }
            out.push(VisibleRow {
                block_id,
                line_offset,
                line,
            });
        }
    }
    out
}

fn collect_anchored_rows(area: Rect, state: &mut UiState) -> Vec<VisibleRow> {
    if state.blocks.is_empty() {
        return layout_live_tail(state, area.width)
            .into_iter()
            .take(usize::from(area.height))
            .enumerate()
            .map(|(line_offset, line)| VisibleRow {
                block_id: None,
                line_offset,
                line,
            })
            .collect();
    }

    let width = area.width.max(1);
    let view_h = usize::from(area.height);
    let max_prose = state.options.max_prose_width;
    let prose_w = effective_prose_width(width, max_prose);
    let theme = state.theme();
    let now = state.now;
    let selected = state.browse_selected_for_layout();

    let anchor = state.scroll.anchor.unwrap_or(ScrollAnchor {
        block_id: state.blocks[0].id,
        line_offset: 0,
    });
    let start_idx = state
        .blocks
        .iter()
        .position(|b| b.id == anchor.block_id)
        .unwrap_or(0);

    let mut out = Vec::with_capacity(view_h);
    let mut clamped_first_offset = 0usize;

    for idx in start_idx..state.blocks.len() {
        if out.len() >= view_h {
            break;
        }
        let block = &mut state.blocks[idx];
        let is_sel = selected == Some(block.id);
        let lines = layout_block(block, width, max_prose, area.height, is_sel, theme, now);
        block.cache = Some(LayoutCache {
            width,
            prose_width: prose_w,
            viewport_rows: area.height,
            selected: is_sel,
            rev: block.rev,
            line_count: lines.len().max(1),
        });
        let start_offset = if idx == start_idx {
            let clamped = anchor.line_offset.min(lines.len().saturating_sub(1));
            clamped_first_offset = clamped;
            clamped
        } else {
            0
        };
        for (line_offset, line) in lines.into_iter().enumerate().skip(start_offset) {
            if out.len() >= view_h {
                break;
            }
            out.push(VisibleRow {
                block_id: Some(block.id),
                line_offset,
                line,
            });
        }
    }

    state.scroll.anchor = Some(ScrollAnchor {
        block_id: state.blocks[start_idx].id,
        line_offset: clamped_first_offset,
    });

    if out.len() < view_h {
        for (line_offset, line) in layout_live_tail(state, width).into_iter().enumerate() {
            if out.len() >= view_h {
                break;
            }
            out.push(VisibleRow {
                block_id: None,
                line_offset,
                line,
            });
        }
    }
    out
}

fn render_new_output_pill(buf: &mut Buffer, area: Rect, state: &UiState) {
    let label = " ↓ new output ";
    let label_w = label.width() as u16;
    if area.width < label_w || area.height == 0 {
        return;
    }
    let x = area.x.saturating_add(area.width - label_w);
    let y = area.y.saturating_add(area.height - 1);
    let pill_rect = Rect::new(x, y, label_w, 1);
    Line::from(Span::styled(
        label,
        state.theme().warning().add_modifier(Modifier::BOLD),
    ))
    .render(pill_rect, buf);
}

fn truncate_display_width(text: &str, max_width: usize) -> String {
    if text.width() <= max_width {
        return text.to_owned();
    }
    let ellipsis = if max_width >= 2 { "…" } else { "" };
    let budget = max_width.saturating_sub(ellipsis.width());
    let mut out = String::new();
    let mut used = 0usize;
    for g in text.graphemes(true) {
        let gw = g.width();
        if used.saturating_add(gw) > budget {
            break;
        }
        out.push_str(g);
        used += gw;
    }
    out.push_str(ellipsis);
    out
}
