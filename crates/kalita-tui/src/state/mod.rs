/*!
 * Core UI state machine (`UiState`): owns `kalita_core::State`, stream blocks,
 * composer, focus modes, approval queue, `TrustPrompt`, scroll anchor, and
 * virtual time `now: Millis` with zero wall-clock dependencies.
 */
pub mod approval;
mod fold;
mod input;
mod scroll;
pub mod stream;

pub use approval::{ApprovalCard, ApprovalQueue, QUEUE_SWAP_GUARD_MS, TrustPromptState};
pub use stream::{
    BlockHit, BlockId, BlockKind, CommandBlock, CommandRing, ExpandState, LayoutCache,
    MAX_CMD_BYTES, MAX_CMD_LINES, NonHumanKind, ScrollAnchor, ScrollState, StreamBlock,
};

use crate::{
    composer::Composer,
    events::{SessionMetaDto, TuiOptions, UiAction},
    markdown::Theme,
};
use kalita_core::{
    Millis, Phase, State as CoreState,
    sanitize::{SanitizeMode, StreamSanitizer, sanitize_single_line},
};

/// Double-`Ctrl+C` confirmation window (milliseconds).
pub const DOUBLE_CTRL_C_MS: u64 = 2000;
/// Transient status notice visibility duration (milliseconds).
pub const STATUS_NOTICE_MS: u64 = 4000;

/// Active keyboard focus mode in `kalita-tui` (`v0.7.0`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum FocusMode {
    #[default]
    Composer,
    StreamBrowse,
    ApprovalReview,
    TrustPrompt,
}

/// Persistent recovery banner rendered after `Stop::Crash` (`kill -9`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CrashBanner {
    pub command: Option<String>,
    pub out: Option<String>,
    pub detail: String,
}

/// Transient factual status notice (e.g., `Ctrl+C`, `OSC 52`, `F2` mouse toggle).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StatusNotice {
    pub text: String,
    pub expires_at: Millis,
}

/// Side effects emitted by [`UiState`] handlers for the terminal loop to execute.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct UiEffects {
    pub actions: Vec<UiAction>,
    pub osc52: Option<String>,
    pub mouse_capture_changed: Option<bool>,
    pub force_clear: bool,
    pub quit: bool,
}

/// Complete deterministic UI state for `kalita-tui` (`v0.7.0`).
#[derive(Clone, Debug)]
pub struct UiState {
    pub(crate) options: TuiOptions,
    pub(crate) in_tmux: bool,
    pub(crate) is_apple_terminal: bool,
    pub(crate) core: CoreState,
    pub(crate) meta: Option<SessionMetaDto>,
    pub(crate) composer: Composer,
    pub(crate) focus: FocusMode,
    pub(crate) blocks: Vec<StreamBlock>,
    pub(crate) next_block_id: BlockId,
    pub(crate) live_text: String,
    pub(crate) live_sanitizer: StreamSanitizer,
    pub(crate) live_retried: bool,
    pub(crate) last_reply_text: Option<String>,
    pub(crate) inbox_previews: Vec<String>,
    pub(crate) last_unknown_command: Option<(String, Option<String>)>,
    pub(crate) crash_banner: Option<CrashBanner>,
    pub(crate) trust_prompt: Option<TrustPromptState>,
    pub(crate) approvals: ApprovalQueue,
    pub(crate) browse_selected: Option<BlockId>,
    pub(crate) scroll: ScrollState,
    pub(crate) block_hits: Vec<BlockHit>,
    pub(crate) viewport: (u16, u16),
    pub(crate) last_stream_rows: u16,
    pub(crate) now: Millis,
    pub(crate) last_ctrl_c: Option<Millis>,
    pub(crate) notice: Option<StatusNotice>,
}

impl UiState {
    #[must_use]
    pub fn new(options: TuiOptions) -> Self {
        Self::with_env(options, false, false)
    }

    #[must_use]
    pub fn with_env(options: TuiOptions, in_tmux: bool, is_apple_terminal: bool) -> Self {
        Self {
            options,
            in_tmux,
            is_apple_terminal,
            core: CoreState::default(),
            meta: None,
            composer: Composer::new(),
            focus: FocusMode::Composer,
            blocks: Vec::new(),
            next_block_id: 1,
            live_text: String::new(),
            live_sanitizer: StreamSanitizer::new(SanitizeMode::MultiLine),
            live_retried: false,
            last_reply_text: None,
            inbox_previews: Vec::new(),
            last_unknown_command: None,
            crash_banner: None,
            trust_prompt: None,
            approvals: ApprovalQueue::default(),
            browse_selected: None,
            scroll: ScrollState::default(),
            block_hits: Vec::new(),
            viewport: (80, 24),
            last_stream_rows: 20,
            now: 0,
            last_ctrl_c: None,
            notice: None,
        }
    }

    #[must_use]
    pub const fn options(&self) -> TuiOptions {
        self.options
    }

    #[must_use]
    pub const fn theme(&self) -> Theme {
        Theme::new(self.options.no_color, self.options.subtle_tint)
    }

    #[must_use]
    pub const fn core(&self) -> &CoreState {
        &self.core
    }

    #[must_use]
    pub const fn meta(&self) -> Option<&SessionMetaDto> {
        self.meta.as_ref()
    }

    #[must_use]
    pub const fn composer(&self) -> &Composer {
        &self.composer
    }

    #[must_use]
    pub const fn effective_focus(&self) -> FocusMode {
        if self.trust_prompt.is_some() {
            FocusMode::TrustPrompt
        } else {
            self.focus
        }
    }

    #[must_use]
    pub fn blocks(&self) -> &[StreamBlock] {
        &self.blocks
    }

    #[must_use]
    pub const fn approvals(&self) -> &ApprovalQueue {
        &self.approvals
    }

    #[must_use]
    pub const fn trust_prompt(&self) -> Option<&TrustPromptState> {
        self.trust_prompt.as_ref()
    }

    #[must_use]
    pub const fn crash_banner(&self) -> Option<&CrashBanner> {
        self.crash_banner.as_ref()
    }

    #[must_use]
    pub const fn scroll(&self) -> ScrollState {
        self.scroll
    }

    #[must_use]
    pub const fn browse_selected(&self) -> Option<BlockId> {
        self.browse_selected
    }

    #[must_use]
    pub fn active_notice(&self) -> Option<&str> {
        self.notice
            .as_ref()
            .filter(|n| self.now < n.expires_at)
            .map(|n| n.text.as_str())
    }

    #[must_use]
    pub fn queued_count(&self) -> usize {
        if matches!(self.core.phase, Phase::Asking(_) | Phase::Running(..)) {
            self.core.inbox.len()
        } else {
            0
        }
    }

    #[must_use]
    pub fn queued_preview(&self) -> Option<&str> {
        if self.queued_count() > 0 {
            self.inbox_previews.last().map(String::as_str)
        } else {
            None
        }
    }

    /// True only when spinners, running elapsed timers, or an active 400 ms
    /// approval guard inside `ApprovalReview` require periodic redraws;
    /// strictly `false` in calm `Idle` (0 FPS).
    #[must_use]
    pub const fn needs_animation(&self) -> bool {
        matches!(self.core.phase, Phase::Asking(_) | Phase::Running(..))
            || (matches!(self.effective_focus(), FocusMode::ApprovalReview)
                && self.approvals.guard_active(self.now))
    }

    /// Advance virtual time and expire stale transient notices.
    pub fn tick(&mut self, now: Millis) -> UiEffects {
        self.now = now;
        if self.notice.as_ref().is_some_and(|n| now >= n.expires_at) {
            self.notice = None;
        }
        UiEffects::default()
    }

    pub(crate) fn set_notice(&mut self, text: impl Into<String>, now: Millis) {
        let clean = sanitize_single_line(&text.into());
        if !clean.is_empty() {
            self.notice = Some(StatusNotice {
                text: clean,
                expires_at: now.saturating_add(STATUS_NOTICE_MS),
            });
        }
    }

    pub(crate) fn push_block(&mut self, kind: BlockKind) -> BlockId {
        let id = self.next_block_id;
        self.next_block_id = self.next_block_id.saturating_add(1);
        self.blocks.push(StreamBlock::new(id, kind));
        self.mark_new_output();
        id
    }

    pub(crate) fn mark_new_output(&mut self) {
        if !self.scroll.stuck_to_bottom {
            self.scroll.has_new_output = true;
        }
    }

    pub(crate) fn active_running_started_at(&self) -> Option<Millis> {
        let Phase::Running(ticket, _) = self.core.phase else {
            return None;
        };
        self.blocks.iter().rev().find_map(|b| match &b.kind {
            BlockKind::Command(c) if c.ticket == Some(ticket) => c.started_at,
            _ => None,
        })
    }
}
