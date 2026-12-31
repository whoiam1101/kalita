/*!
 * Borderless multiline prompt composer renderer: soft-wraps grapheme clusters,
 * computes exact hardware cursor coordinates, and clamps height cleanly on
 * short panes (`height < 20`).
 */
use crate::state::{FocusMode, UiState};
use kalita_core::sanitize::sanitize_multi_line;
use ratatui::{
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::Widget,
};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

const PREFIX_WIDTH: u16 = 2;

/// Maximum composer height in rows for a terminal of height `total_height`.
#[must_use]
pub fn composer_max_height(total_height: u16) -> u16 {
    if total_height < 20 {
        let scaled = (usize::from(total_height) * 30) / 100;
        scaled.clamp(1, 8) as u16
    } else {
        8
    }
}

/// Required composer height in rows, clamped to `[1, composer_max_height]`.
#[must_use]
pub fn composer_height(state: &UiState, width: u16, total_height: u16) -> u16 {
    let max_h = composer_max_height(total_height);
    let content_w = usize::from(width.saturating_sub(PREFIX_WIDTH).max(1));
    let display = sanitize_multi_line(&state.composer.display_text());
    let wrapped = wrap_logical_lines(&display, content_w);
    let count = wrapped.len().max(1);
    (count.min(usize::from(max_h))) as u16
}

/// Render the borderless composer and return the cursor position `(x, y)` when focused.
pub fn render_composer(buf: &mut Buffer, area: Rect, state: &UiState) -> Option<(u16, u16)> {
    if area.width == 0 || area.height == 0 {
        return None;
    }
    let theme = state.theme();
    let bg = theme.composer_bg();
    if bg != ratatui::style::Style::new() {
        for row in area.y..area.y.saturating_add(area.height) {
            for col in area.x..area.x.saturating_add(area.width) {
                if let Some(cell) = buf.cell_mut((col, row)) {
                    cell.set_style(bg);
                }
            }
        }
    }

    let content_w = usize::from(area.width.saturating_sub(PREFIX_WIDTH).max(1));
    let display = sanitize_multi_line(&state.composer.display_text());
    let wrapped = wrap_logical_lines(&display, content_w);
    let (cur_logical_row, cur_logical_col) = state.composer.cursor_position();
    let (cur_vis_row, cur_vis_col) =
        map_cursor(&display, cur_logical_row, cur_logical_col, content_w);

    let view_h = usize::from(area.height);
    let scroll_top = if cur_vis_row >= view_h {
        cur_vis_row + 1 - view_h
    } else {
        0
    };

    let focused = state.effective_focus() == FocusMode::Composer;
    let prompt_style = if focused {
        theme.human()
    } else {
        theme.secondary()
    };

    for row_idx in 0..view_h {
        let vis_idx = scroll_top + row_idx;
        let y = area.y.saturating_add(row_idx as u16);
        let row_rect = Rect::new(area.x, y, area.width, 1);

        let prefix = if vis_idx == 0 && area.width >= PREFIX_WIDTH {
            "❯ "
        } else if area.width >= PREFIX_WIDTH {
            "  "
        } else {
            ""
        };

        let text = wrapped.get(vis_idx).map_or("", String::as_str);
        let spans = if vis_idx == 0 && display.is_empty() && !focused {
            vec![
                Span::styled(prefix, prompt_style),
                Span::styled("Ctrl+X: return to input", theme.secondary()),
            ]
        } else {
            vec![
                Span::styled(prefix, prompt_style),
                Span::styled(text.to_owned(), theme.primary()),
            ]
        };
        Line::from(spans).render(row_rect, buf);
    }

    if focused {
        let rel_row = cur_vis_row.saturating_sub(scroll_top);
        let cy = area
            .y
            .saturating_add((rel_row as u16).min(area.height.saturating_sub(1)));
        let prefix_offset = if area.width >= PREFIX_WIDTH {
            PREFIX_WIDTH
        } else {
            0
        };
        let cx = area
            .x
            .saturating_add(prefix_offset.saturating_add(cur_vis_col as u16))
            .min(area.x.saturating_add(area.width.saturating_sub(1)));
        Some((cx, cy))
    } else {
        None
    }
}

fn wrap_logical_lines(display: &str, max_width: usize) -> Vec<String> {
    let mut out = Vec::new();
    for raw_line in display.split('\n') {
        if raw_line.is_empty() {
            out.push(String::new());
            continue;
        }
        let mut cur = String::new();
        let mut cur_w = 0usize;
        for g in raw_line.graphemes(true) {
            let gw = g.width();
            if cur_w > 0 && cur_w.saturating_add(gw) > max_width {
                out.push(cur);
                cur = String::new();
                cur_w = 0;
            }
            cur.push_str(g);
            cur_w = cur_w.saturating_add(gw);
        }
        out.push(cur);
    }
    if out.is_empty() {
        out.push(String::new());
    }
    out
}

fn map_cursor(
    display: &str,
    target_row: usize,
    target_col: usize,
    max_width: usize,
) -> (usize, usize) {
    let max_width = max_width.max(1);
    let mut vis_row = 0usize;
    for (row_idx, raw_line) in display.split('\n').enumerate() {
        if row_idx < target_row {
            vis_row += wrapped_line_count(raw_line, max_width);
            continue;
        }
        let mut col_seen = 0usize;
        let mut cur_w = 0usize;
        for g in raw_line.graphemes(true) {
            let gw = g.width();
            if cur_w > 0 && cur_w.saturating_add(gw) > max_width {
                vis_row += 1;
                cur_w = 0;
            }
            if col_seen >= target_col {
                return (vis_row, cur_w.min(max_width.saturating_sub(1)));
            }
            cur_w = cur_w.saturating_add(gw);
            col_seen = col_seen.saturating_add(gw);
        }
        return (vis_row, cur_w.min(max_width.saturating_sub(1)));
    }
    (vis_row, 0)
}

fn wrapped_line_count(raw_line: &str, max_width: usize) -> usize {
    if raw_line.is_empty() {
        return 1;
    }
    let mut rows = 1usize;
    let mut cur_w = 0usize;
    for g in raw_line.graphemes(true) {
        let gw = g.width();
        if cur_w > 0 && cur_w.saturating_add(gw) > max_width {
            rows += 1;
            cur_w = 0;
        }
        cur_w = cur_w.saturating_add(gw);
    }
    rows
}
