/*!
 * Top-level borderless `ratatui` renderer for `kalita-tui`: orchestrates
 * `< 24x6` tiny-pane degradation, compact `< 20`-row layout, `TrustPrompt` and
 * `ApprovalReview` overlays, virtualized stream, status bar, and composer.
 */
pub mod blocks;
pub mod composer;
pub mod overlay;
pub mod status;
pub mod stream;

use crate::state::{FocusMode, UiState};
use ratatui::{
    Frame,
    buffer::Buffer,
    layout::Rect,
    text::{Line, Span},
    widgets::Widget,
};

/// Render the full terminal UI into `frame` and position the hardware cursor.
pub fn render(frame: &mut Frame<'_>, state: &mut UiState) {
    let area = frame.area();
    if let Some((cx, cy)) = render_into_buffer(frame.buffer_mut(), area, state) {
        frame.set_cursor_position((cx, cy));
    }
}

/// Render the UI directly into `buf` over `area`, returning the active cursor
/// coordinates `(x, y)` when the prompt composer has focus.
pub fn render_into_buffer(buf: &mut Buffer, area: Rect, state: &mut UiState) -> Option<(u16, u16)> {
    state.viewport = (area.width, area.height);
    if area.width == 0 || area.height == 0 {
        return None;
    }

    if area.width < 24 || area.height < 6 {
        status::render_tiny_pane(buf, area, state);
        return None;
    }

    if state.trust_prompt.is_some() {
        let theme = state.theme();
        let notice = state.active_notice().map(str::to_owned);
        if let Some(prompt) = &mut state.trust_prompt {
            overlay::render_trust_prompt(buf, area, prompt, theme, notice.as_deref());
        }
        return None;
    }

    if state.effective_focus() == FocusMode::ApprovalReview && !state.approvals.is_empty() {
        let status_y = area.y.saturating_add(area.height.saturating_sub(1));
        let card_rect = Rect::new(area.x, area.y, area.width, area.height.saturating_sub(1));
        let status_rect = Rect::new(area.x, status_y, area.width, 1);
        overlay::render_approval_card(buf, card_rect, state);
        status::render_status_bar(buf, status_rect, state);
        return None;
    }

    let compact = area.height < 20;
    let sep_h = u16::from(!compact);
    let status_h = 1u16;
    let composer_h = composer::composer_height(state, area.width, area.height);
    let chrome_h = composer_h.saturating_add(status_h).saturating_add(sep_h);
    let above = area.height.saturating_sub(chrome_h);

    let banners = stream::build_banners(state, area.width);
    let max_banner_h = above.saturating_sub(1);
    let banner_h = (banners.len() as u16).min(max_banner_h);
    let stream_h = above.saturating_sub(banner_h);

    let mut y = area.y;
    if stream_h > 0 {
        let stream_rect = Rect::new(area.x, y, area.width, stream_h);
        stream::render_stream(buf, stream_rect, state);
        y = y.saturating_add(stream_h);
    }

    if banner_h > 0 {
        for (idx, line) in banners.into_iter().take(usize::from(banner_h)).enumerate() {
            let row = Rect::new(area.x, y.saturating_add(idx as u16), area.width, 1);
            line.render(row, buf);
        }
        y = y.saturating_add(banner_h);
    }

    if !compact && y < area.y.saturating_add(area.height) {
        let sep_rect = Rect::new(area.x, y, area.width, 1);
        Line::from(Span::styled(
            "─".repeat(usize::from(area.width)),
            state.theme().secondary(),
        ))
        .render(sep_rect, buf);
        y = y.saturating_add(1);
    }

    if y < area.y.saturating_add(area.height) {
        let status_rect = Rect::new(area.x, y, area.width, 1);
        status::render_status_bar(buf, status_rect, state);
        y = y.saturating_add(1);
    }

    let rem_h = area.y.saturating_add(area.height).saturating_sub(y);
    if rem_h > 0 {
        let composer_rect = Rect::new(area.x, y, area.width, rem_h);
        composer::render_composer(buf, composer_rect, state)
    } else {
        None
    }
}
