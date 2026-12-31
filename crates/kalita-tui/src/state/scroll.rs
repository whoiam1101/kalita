/*!
 * Smart auto-scroll, `(block_id, line_offset)` anchor stepping, and Stream
 * Browse block selection navigation helpers on [`UiState`].
 */
use super::{FocusMode, ScrollAnchor, UiState};
use crate::{
    markdown::Theme,
    render::{blocks::layout_live_tail, stream::measure_block_height},
};
use kalita_core::Millis;

#[derive(Clone, Copy)]
struct ScrollCtx {
    width: u16,
    max_prose: u16,
    rows: u16,
    live_tail_len: usize,
    selected: Option<u64>,
    theme: Theme,
    now: Millis,
}

impl UiState {
    fn scroll_ctx(&self) -> ScrollCtx {
        let width = self.viewport.0.max(1);
        ScrollCtx {
            width,
            max_prose: self.options.max_prose_width,
            rows: self.last_stream_rows.max(1),
            live_tail_len: layout_live_tail(self, width).len(),
            selected: self.browse_selected_for_layout(),
            theme: self.theme(),
            now: self.now,
        }
    }

    pub(crate) fn ensure_valid_selection(&mut self) {
        let valid = self
            .browse_selected
            .is_some_and(|id| self.blocks.iter().any(|b| b.id == id));
        if !valid {
            self.browse_selected = self.blocks.last().map(|b| b.id);
        }
    }

    pub(crate) fn select_next_block(&mut self) {
        if self.blocks.is_empty() {
            self.browse_selected = None;
            return;
        }
        let next_idx = match self
            .browse_selected
            .and_then(|id| self.blocks.iter().position(|b| b.id == id))
        {
            Some(idx) => (idx + 1).min(self.blocks.len() - 1),
            None => self.blocks.len() - 1,
        };
        let id = self.blocks[next_idx].id;
        self.browse_selected = Some(id);
        if next_idx + 1 == self.blocks.len() {
            self.jump_to_bottom();
        } else {
            self.anchor_to_block(id);
        }
    }

    pub(crate) fn select_prev_block(&mut self) {
        if self.blocks.is_empty() {
            self.browse_selected = None;
            return;
        }
        let prev_idx = match self
            .browse_selected
            .and_then(|id| self.blocks.iter().position(|b| b.id == id))
        {
            Some(idx) => idx.saturating_sub(1),
            None => self.blocks.len() - 1,
        };
        let id = self.blocks[prev_idx].id;
        self.browse_selected = Some(id);
        self.anchor_to_block(id);
    }

    fn anchor_to_block(&mut self, block_id: u64) {
        self.scroll.stuck_to_bottom = false;
        self.scroll.anchor = Some(ScrollAnchor {
            block_id,
            line_offset: 0,
        });
    }

    pub(crate) fn handle_stream_click(&mut self, row: u16) {
        let hit = self
            .block_hits
            .iter()
            .find(|h| row >= h.top_row && row < h.bottom_row)
            .copied();
        if let Some(hit) = hit
            && let Some(block) = self.blocks.iter_mut().find(|b| b.id == hit.block_id)
            && block.is_collapsible()
        {
            let _ = block.toggle_expand();
        }
    }

    pub(crate) fn page_step(&self) -> u16 {
        self.last_stream_rows.saturating_sub(2).max(1)
    }

    pub(crate) fn jump_to_top(&mut self) {
        if let Some(first) = self.blocks.first() {
            self.scroll.stuck_to_bottom = false;
            self.scroll.anchor = Some(ScrollAnchor {
                block_id: first.id,
                line_offset: 0,
            });
        }
    }

    pub(crate) fn jump_to_bottom(&mut self) {
        self.scroll.stuck_to_bottom = true;
        self.scroll.anchor = None;
        self.scroll.has_new_output = false;
        self.scroll.last_top_anchor = None;
    }

    pub(crate) fn scroll_up(&mut self, delta: usize) {
        if self.blocks.is_empty() || delta == 0 {
            return;
        }
        let ctx = self.scroll_ctx();

        if self.scroll.stuck_to_bottom && self.stream_fits_viewport(ctx) {
            return;
        }

        let start_anchor = if self.scroll.stuck_to_bottom {
            self.compute_tail_top_anchor(ctx)
        } else {
            self.scroll.anchor.unwrap_or_else(|| ScrollAnchor {
                block_id: self.blocks[0].id,
                line_offset: 0,
            })
        };

        let mut idx = self
            .blocks
            .iter()
            .position(|b| b.id == start_anchor.block_id)
            .unwrap_or(0);
        let mut offset = start_anchor.line_offset;
        let mut remaining = delta;

        while remaining > 0 {
            if offset >= remaining {
                offset -= remaining;
                remaining = 0;
            } else {
                remaining -= offset;
                if idx == 0 {
                    offset = 0;
                    break;
                }
                idx -= 1;
                let h = self.measure_idx(idx, ctx);
                offset = h.saturating_sub(1);
                remaining = remaining.saturating_sub(1);
            }
        }

        self.scroll.stuck_to_bottom = false;
        self.scroll.anchor = Some(ScrollAnchor {
            block_id: self.blocks[idx].id,
            line_offset: offset,
        });
    }

    pub(crate) fn scroll_down(&mut self, delta: usize) {
        if self.scroll.stuck_to_bottom || self.blocks.is_empty() || delta == 0 {
            return;
        }
        let ctx = self.scroll_ctx();

        let anchor = self.scroll.anchor.unwrap_or_else(|| ScrollAnchor {
            block_id: self.blocks[0].id,
            line_offset: 0,
        });
        let mut idx = self
            .blocks
            .iter()
            .position(|b| b.id == anchor.block_id)
            .unwrap_or(0);
        let mut offset = anchor.line_offset;
        let mut remaining = delta;

        while remaining > 0 {
            let h = self.measure_idx(idx, ctx);
            let left_in_block = h.saturating_sub(offset + 1);
            if remaining <= left_in_block {
                offset += remaining;
                remaining = 0;
            } else {
                remaining -= left_in_block;
                if idx + 1 >= self.blocks.len() {
                    self.jump_to_bottom();
                    return;
                }
                idx += 1;
                offset = 0;
                remaining = remaining.saturating_sub(1);
            }
        }

        let mut visible_after = 0usize;
        for b_idx in idx..self.blocks.len() {
            let h = self.measure_idx(b_idx, ctx);
            visible_after += if b_idx == idx {
                h.saturating_sub(offset)
            } else {
                h
            };
            if visible_after.saturating_add(ctx.live_tail_len) > usize::from(ctx.rows) {
                break;
            }
        }
        if visible_after.saturating_add(ctx.live_tail_len) <= usize::from(ctx.rows) {
            self.jump_to_bottom();
        } else {
            self.scroll.anchor = Some(ScrollAnchor {
                block_id: self.blocks[idx].id,
                line_offset: offset,
            });
        }
    }

    fn measure_idx(&mut self, idx: usize, ctx: ScrollCtx) -> usize {
        let is_sel = ctx.selected == Some(self.blocks[idx].id);
        measure_block_height(
            &mut self.blocks[idx],
            ctx.width,
            ctx.max_prose,
            ctx.rows,
            is_sel,
            ctx.theme,
            ctx.now,
        )
    }

    fn stream_fits_viewport(&mut self, ctx: ScrollCtx) -> bool {
        let mut total = ctx.live_tail_len;
        if total > usize::from(ctx.rows) {
            return false;
        }
        for idx in (0..self.blocks.len()).rev() {
            total = total.saturating_add(self.measure_idx(idx, ctx));
            if total > usize::from(ctx.rows) {
                return false;
            }
        }
        true
    }

    fn compute_tail_top_anchor(&mut self, ctx: ScrollCtx) -> ScrollAnchor {
        let mut budget = usize::from(ctx.rows).saturating_sub(ctx.live_tail_len);
        if budget == 0 {
            let last_idx = self.blocks.len() - 1;
            let h = self.measure_idx(last_idx, ctx);
            return ScrollAnchor {
                block_id: self.blocks[last_idx].id,
                line_offset: h.saturating_sub(1),
            };
        }
        for idx in (0..self.blocks.len()).rev() {
            let h = self.measure_idx(idx, ctx);
            if h >= budget {
                return ScrollAnchor {
                    block_id: self.blocks[idx].id,
                    line_offset: h.saturating_sub(budget),
                };
            }
            budget -= h;
        }
        ScrollAnchor {
            block_id: self.blocks[0].id,
            line_offset: 0,
        }
    }

    pub(crate) fn browse_selected_for_layout(&self) -> Option<u64> {
        if self.effective_focus() == FocusMode::StreamBrowse {
            self.browse_selected
        } else {
            None
        }
    }
}
