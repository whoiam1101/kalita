/*!
 * Non-stealing `manual` approval queue with 400 ms queue-swap guard, defensive
 * WYSIWYG re-escaping, and unfamiliar `.kalita/` `TrustPrompt` state.
 */
use crate::{
    events::{ApprovalPromptDto, ApproveDecision, TrustChoice, TrustPromptDto, UiAction},
    keymap::normalize_modal_key,
};
use kalita_core::{
    Millis, Ticket,
    sanitize::{escape_visible, sanitize_multi_line, sanitize_single_line},
};
use ratatui::crossterm::event::{KeyCode, KeyEvent, KeyEventKind, KeyModifiers};

/// Disarm window for `y`/`n` after a queue swap or card switch (milliseconds).
pub const QUEUE_SWAP_GUARD_MS: u64 = 400;

/// Sanitized, WYSIWYG-escaped `manual` approval card stored in [`ApprovalQueue`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalCard {
    pub approval_id: u64,
    pub ticket: Ticket,
    pub command: String,
    pub hidden_chars: bool,
    pub reason: String,
    pub truncated: bool,
}

impl ApprovalCard {
    #[must_use]
    pub fn from_dto(dto: &ApprovalPromptDto) -> Self {
        // Defensively re-escape so even an unescaped caller cannot leak raw
        // ESC/C0/C1/DEL/BiDi/Tag characters into the terminal buffer.
        let escaped = escape_visible(&dto.command);
        Self {
            approval_id: dto.approval_id,
            ticket: dto.ticket,
            command: escaped.text,
            hidden_chars: dto.hidden_chars || escaped.hidden_chars,
            reason: sanitize_single_line(&dto.reason),
            truncated: dto.truncated,
        }
    }

    /// Compact single-line command summary for the non-stealing pending banner.
    #[must_use]
    pub fn banner_preview(&self) -> String {
        sanitize_single_line(&self.command)
    }
}

/// Outcome of resolving an approval from [`ApprovalQueue`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum QueueResolve {
    NotFound,
    QueueEmpty,
    SwappedToNext,
    RemovedOther,
}

/// Pending `manual` approval queue with 400 ms queue-swap protection.
#[derive(Clone, Debug, Default)]
pub struct ApprovalQueue {
    cards: Vec<ApprovalCard>,
    selected: usize,
    scroll: usize,
    last_max_scroll: Option<usize>,
    guard_until: Millis,
}

impl ApprovalQueue {
    #[must_use]
    pub const fn is_empty(&self) -> bool {
        self.cards.is_empty()
    }

    #[must_use]
    pub const fn len(&self) -> usize {
        self.cards.len()
    }

    #[must_use]
    pub const fn selected_index(&self) -> usize {
        self.selected
    }

    #[must_use]
    pub const fn scroll(&self) -> usize {
        self.scroll
    }

    #[must_use]
    pub fn current(&self) -> Option<&ApprovalCard> {
        self.cards.get(self.selected)
    }

    #[must_use]
    pub const fn guard_active(&self, now: Millis) -> bool {
        !self.cards.is_empty() && now < self.guard_until
    }

    pub fn clear(&mut self) {
        self.cards.clear();
        self.selected = 0;
        self.scroll = 0;
        self.last_max_scroll = None;
        self.guard_until = 0;
    }

    pub fn reset_scroll(&mut self) {
        self.scroll = 0;
        self.last_max_scroll = None;
    }

    pub(crate) fn set_scroll_bounds(&mut self, max_scroll: usize) {
        self.last_max_scroll = Some(max_scroll);
        self.scroll = self.scroll.min(max_scroll);
    }

    /// Enqueue a new approval card without stealing operator focus.
    /// If an existing selected card's payload changes, resets scroll and arms the 400 ms guard.
    pub fn push(&mut self, dto: &ApprovalPromptDto, now: Millis) {
        let card = ApprovalCard::from_dto(dto);
        if let Some(pos) = self
            .cards
            .iter()
            .position(|c| c.approval_id == card.approval_id)
        {
            let changed = self.cards[pos] != card;
            self.cards[pos] = card;
            if changed && pos == self.selected {
                self.scroll = 0;
                self.last_max_scroll = None;
                self.guard_until = now.saturating_add(QUEUE_SWAP_GUARD_MS);
            }
            return;
        }
        self.cards.push(card);
        if self.selected >= self.cards.len() {
            self.selected = 0;
        }
    }

    /// Remove a resolved card, unconditionally arming the 400 ms guard whenever
    /// the selected card shifts to a different card (prevents pre-`Ctrl+R` TOCTOU).
    pub fn resolve(&mut self, approval_id: u64, now: Millis) -> QueueResolve {
        let Some(pos) = self.cards.iter().position(|c| c.approval_id == approval_id) else {
            return QueueResolve::NotFound;
        };
        let old_selected = self.selected;
        self.cards.remove(pos);

        if self.cards.is_empty() {
            self.selected = 0;
            self.scroll = 0;
            self.last_max_scroll = None;
            self.guard_until = 0;
            return QueueResolve::QueueEmpty;
        }

        if pos == old_selected {
            self.selected = self.selected.min(self.cards.len() - 1);
            self.scroll = 0;
            self.last_max_scroll = None;
            self.guard_until = now.saturating_add(QUEUE_SWAP_GUARD_MS);
            QueueResolve::SwappedToNext
        } else {
            if pos < old_selected {
                self.selected -= 1;
            }
            QueueResolve::RemovedOther
        }
    }

    pub fn cycle_next(&mut self, now: Millis) {
        if self.cards.len() > 1 {
            self.selected = (self.selected + 1) % self.cards.len();
            self.scroll = 0;
            self.last_max_scroll = None;
            self.guard_until = now.saturating_add(QUEUE_SWAP_GUARD_MS);
        }
    }

    pub fn cycle_prev(&mut self, now: Millis) {
        if self.cards.len() > 1 {
            self.selected = if self.selected == 0 {
                self.cards.len() - 1
            } else {
                self.selected - 1
            };
            self.scroll = 0;
            self.last_max_scroll = None;
            self.guard_until = now.saturating_add(QUEUE_SWAP_GUARD_MS);
        }
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll.saturating_add(lines);
        self.scroll = self.last_max_scroll.map_or(next, |max| next.min(max));
    }

    /// Submit a decision on the currently viewed card unless the 400 ms guard is active.
    pub fn decide_current(&mut self, decision: ApproveDecision, now: Millis) -> Option<UiAction> {
        if self.guard_active(now) || self.cards.is_empty() {
            return None;
        }
        let card = self.cards.remove(self.selected);
        self.scroll = 0;
        self.last_max_scroll = None;
        if self.cards.is_empty() {
            self.selected = 0;
            self.guard_until = 0;
        } else {
            self.selected = self.selected.min(self.cards.len() - 1);
            self.guard_until = now.saturating_add(QUEUE_SWAP_GUARD_MS);
        }
        Some(UiAction::Approve {
            approval_id: card.approval_id,
            decision,
        })
    }
}

/// Sanitized state for the unfamiliar `.kalita/` trust confirmation modal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustPromptState {
    pub repo_path: String,
    pub entries: Vec<String>,
    pub config_summary: String,
    pub scroll: usize,
    last_max_scroll: Option<usize>,
}

impl TrustPromptState {
    #[must_use]
    pub fn from_dto(dto: &TrustPromptDto) -> Self {
        Self {
            repo_path: sanitize_single_line(&dto.repo_path),
            entries: dto
                .entries
                .iter()
                .map(|entry| sanitize_single_line(entry))
                .collect(),
            config_summary: sanitize_multi_line(&dto.config_summary),
            scroll: 0,
            last_max_scroll: None,
        }
    }

    pub(crate) fn set_scroll_bounds(&mut self, max_scroll: usize) {
        self.last_max_scroll = Some(max_scroll);
        self.scroll = self.scroll.min(max_scroll);
    }

    pub fn scroll_up(&mut self, lines: usize) {
        self.scroll = self.scroll.saturating_sub(lines);
    }

    pub fn scroll_down(&mut self, lines: usize) {
        let next = self.scroll.saturating_add(lines);
        self.scroll = match self.last_max_scroll {
            Some(max) => next.min(max),
            None => next.min(self.entries.len().saturating_sub(1)),
        };
    }

    /// Handle one modal key event (Cyrillic-normalized `o`/`p`/`a`/`Esc`).
    /// Ignores key repeats on irreversible trust choices.
    pub fn handle_key(&mut self, key: KeyEvent) -> Option<TrustChoice> {
        let ev = normalize_modal_key(key);
        if ev.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return None;
        }
        let is_repeat = key.kind == KeyEventKind::Repeat;
        match ev.code {
            KeyCode::Char('o' | 'O') if !is_repeat => Some(TrustChoice::TrustOnce),
            KeyCode::Char('p' | 'P') if !is_repeat => Some(TrustChoice::TrustPersist),
            KeyCode::Char('a' | 'A') | KeyCode::Esc if !is_repeat => Some(TrustChoice::Abort),
            KeyCode::Down | KeyCode::Char('j') => {
                self.scroll_down(1);
                None
            }
            KeyCode::Up | KeyCode::Char('k') => {
                self.scroll_up(1);
                None
            }
            KeyCode::PageDown | KeyCode::Char('d') => {
                self.scroll_down(8);
                None
            }
            KeyCode::PageUp | KeyCode::Char('u') => {
                self.scroll_up(8);
                None
            }
            _ => None,
        }
    }
}
