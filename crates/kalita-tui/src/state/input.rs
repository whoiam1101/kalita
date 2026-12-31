/*!
 * Keyboard, Bracketed Paste, mouse, resize, and `OSC 52` clipboard interaction
 * handlers on [`UiState`].
 */
use super::{DOUBLE_CTRL_C_MS, FocusMode, UiEffects, UiState};
use crate::{
    composer::ComposerOutcome,
    events::{ApproveDecision, UiAction},
    keymap::{normalize_chord, normalize_modal_key},
    osc52::build_osc52,
};
use kalita_core::{Millis, Phase};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyModifiers, MouseButton, MouseEvent, MouseEventKind,
};

impl UiState {
    #[must_use]
    pub const fn is_tiny_pane(&self) -> bool {
        self.viewport.0 < 24 || self.viewport.1 < 6
    }

    /// Handle one keyboard event at injected timestamp `now`.
    pub fn handle_key(&mut self, key: KeyEvent, now: Millis) -> UiEffects {
        self.now = now;
        if key.kind == KeyEventKind::Release {
            return UiEffects::default();
        }
        if key
            .modifiers
            .intersects(KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META)
        {
            self.last_ctrl_c = None;
            return UiEffects::default();
        }

        let chord = normalize_chord(key);
        let ctrl = chord.modifiers.contains(KeyModifiers::CONTROL);
        let alt = chord.modifiers.contains(KeyModifiers::ALT);
        let is_repeat = key.kind == KeyEventKind::Repeat;

        if ctrl && !alt && matches!(chord.code, KeyCode::Char('c' | 'C')) {
            if is_repeat {
                return UiEffects::default();
            }
            return self.handle_ctrl_c(now);
        }
        // Any non-Ctrl+C key disarms a pending double-Ctrl+C exit window.
        self.last_ctrl_c = None;

        let mut effects = UiEffects::default();
        if ctrl && !alt && matches!(chord.code, KeyCode::Char('z' | 'Z')) {
            if !is_repeat {
                effects.actions.push(UiAction::Suspend);
            }
            return effects;
        }
        if ctrl && !alt && matches!(chord.code, KeyCode::Char('l' | 'L')) {
            effects.force_clear = true;
            return effects;
        }
        if chord.code == KeyCode::F(2) && chord.modifiers.is_empty() {
            self.options.mouse_capture = !self.options.mouse_capture;
            effects.mouse_capture_changed = Some(self.options.mouse_capture);
            let label = if self.options.mouse_capture {
                "mouse capture: on"
            } else {
                "mouse capture: off"
            };
            self.set_notice(label, now);
            return effects;
        }

        if self.is_tiny_pane() {
            if chord.code == KeyCode::Esc
                && chord.modifiers.is_empty()
                && matches!(self.core.phase, Phase::Asking(_) | Phase::Running(..))
            {
                effects.actions.push(UiAction::Interrupt);
            }
            return effects;
        }

        match self.effective_focus() {
            FocusMode::TrustPrompt => self.handle_trust_key(key),
            FocusMode::ApprovalReview => self.handle_approval_key(key, now),
            FocusMode::StreamBrowse => self.handle_browse_key(key, now),
            FocusMode::Composer => self.handle_composer_key(key, chord, now),
        }
    }

    /// Handle a Bracketed Paste payload. Completely ignored on `TrustPrompt`
    /// and `ApprovalReview` screens (pastejacking defense).
    pub fn handle_paste(&mut self, raw: &str, now: Millis) -> UiEffects {
        self.now = now;
        if self.is_tiny_pane() {
            return UiEffects::default();
        }
        match self.effective_focus() {
            FocusMode::TrustPrompt | FocusMode::ApprovalReview | FocusMode::StreamBrowse => {
                UiEffects::default()
            }
            FocusMode::Composer => {
                let report = self.composer.paste(raw);
                if report.bytes > 0 {
                    self.last_ctrl_c = None;
                }
                if report.truncated {
                    self.set_notice("paste truncated to 1 MiB", now);
                }
                UiEffects::default()
            }
        }
    }

    /// Handle mouse wheel scrolling and block click expand/collapse when
    /// `options.mouse_capture` is enabled.
    pub fn handle_mouse(&mut self, event: MouseEvent, now: Millis) -> UiEffects {
        self.now = now;
        if !self.options.mouse_capture || self.is_tiny_pane() {
            return UiEffects::default();
        }
        match self.effective_focus() {
            FocusMode::TrustPrompt => {
                if let Some(prompt) = &mut self.trust_prompt {
                    match event.kind {
                        MouseEventKind::ScrollUp => prompt.scroll_up(3),
                        MouseEventKind::ScrollDown => prompt.scroll_down(3),
                        _ => {}
                    }
                }
            }
            FocusMode::ApprovalReview => match event.kind {
                MouseEventKind::ScrollUp => self.approvals.scroll_up(3),
                MouseEventKind::ScrollDown => self.approvals.scroll_down(3),
                _ => {}
            },
            FocusMode::Composer | FocusMode::StreamBrowse => match event.kind {
                MouseEventKind::ScrollUp => self.scroll_up(3),
                MouseEventKind::ScrollDown => self.scroll_down(3),
                MouseEventKind::Down(MouseButton::Left) => {
                    self.handle_stream_click(event.row);
                }
                _ => {}
            },
        }
        UiEffects::default()
    }

    /// Update terminal viewport dimensions while preserving `(block_id, line_offset)`
    /// scroll anchor and lazily invalidating width-keyed block height caches.
    pub fn handle_resize(&mut self, width: u16, height: u16) -> UiEffects {
        self.viewport = (width, height);
        UiEffects::default()
    }

    fn handle_ctrl_c(&mut self, now: Millis) -> UiEffects {
        let mut effects = UiEffects::default();
        if let Some(prev) = self.last_ctrl_c
            && now.saturating_sub(prev) <= DOUBLE_CTRL_C_MS
        {
            self.last_ctrl_c = None;
            effects.actions.push(UiAction::Quit);
            effects.quit = true;
            return effects;
        }
        if self.effective_focus() == FocusMode::Composer && !self.composer.is_empty() {
            self.composer.clear();
        }
        self.last_ctrl_c = Some(now);
        self.set_notice("Press Ctrl+C again to exit", now);
        effects
    }

    fn handle_trust_key(&mut self, key: KeyEvent) -> UiEffects {
        let mut effects = UiEffects::default();
        if let Some(prompt) = &mut self.trust_prompt
            && let Some(choice) = prompt.handle_key(key)
        {
            self.trust_prompt = None;
            effects.actions.push(UiAction::TrustDecision(choice));
        }
        effects
    }

    fn handle_approval_key(&mut self, key: KeyEvent, now: Millis) -> UiEffects {
        let mut effects = UiEffects::default();
        let chord = normalize_chord(key);
        let is_repeat = key.kind == KeyEventKind::Repeat;
        if chord.modifiers.contains(KeyModifiers::CONTROL)
            && !chord.modifiers.contains(KeyModifiers::ALT)
            && !is_repeat
            && matches!(chord.code, KeyCode::Char('r' | 'R'))
        {
            self.focus = FocusMode::Composer;
            return effects;
        }

        let ev = normalize_modal_key(key);
        if ev.modifiers.intersects(
            KeyModifiers::CONTROL
                | KeyModifiers::ALT
                | KeyModifiers::SUPER
                | KeyModifiers::HYPER
                | KeyModifiers::META,
        ) {
            return effects;
        }

        match ev.code {
            KeyCode::Esc => {
                // Collapse card back to pending banner without denying.
                self.focus = FocusMode::Composer;
            }
            KeyCode::Left => self.approvals.cycle_prev(now),
            KeyCode::Right => self.approvals.cycle_next(now),
            KeyCode::Up | KeyCode::Char('k') => self.approvals.scroll_up(1),
            KeyCode::Down | KeyCode::Char('j') => self.approvals.scroll_down(1),
            KeyCode::PageUp | KeyCode::Char('u') => self.approvals.scroll_up(8),
            KeyCode::PageDown | KeyCode::Char('d') => self.approvals.scroll_down(8),
            KeyCode::Char('y' | 'Y') if !is_repeat => {
                self.try_decide_approval(ApproveDecision::AllowOnce, now, &mut effects);
            }
            KeyCode::Char('n' | 'N') if !is_repeat => {
                self.try_decide_approval(ApproveDecision::Deny, now, &mut effects);
            }
            _ => {}
        }
        effects
    }

    fn try_decide_approval(
        &mut self,
        decision: ApproveDecision,
        now: Millis,
        effects: &mut UiEffects,
    ) {
        if self.approvals.guard_active(now) {
            self.set_notice("approval queue changed — wait a moment", now);
            return;
        }
        if let Some(action) = self.approvals.decide_current(decision, now) {
            effects.actions.push(action);
            if self.approvals.is_empty() {
                self.focus = FocusMode::Composer;
            }
        }
    }

    fn handle_browse_key(&mut self, key: KeyEvent, now: Millis) -> UiEffects {
        let mut effects = UiEffects::default();
        let chord = normalize_chord(key);
        let ctrl = chord.modifiers.contains(KeyModifiers::CONTROL);
        let alt = chord.modifiers.contains(KeyModifiers::ALT);

        if ctrl && !alt {
            match chord.code {
                KeyCode::Char('x' | 'X') => {
                    self.focus = FocusMode::Composer;
                    return effects;
                }
                KeyCode::Char('r' | 'R') => {
                    self.open_approval_review(now);
                    return effects;
                }
                KeyCode::Char('y' | 'Y') => {
                    self.copy_selected_block(now, &mut effects);
                    return effects;
                }
                _ => return effects,
            }
        }

        let ev = normalize_modal_key(key);
        if ev.modifiers.intersects(
            KeyModifiers::ALT | KeyModifiers::SUPER | KeyModifiers::HYPER | KeyModifiers::META,
        ) {
            return effects;
        }

        let page = usize::from(self.page_step());
        match ev.code {
            KeyCode::Esc | KeyCode::Char('i' | 'I') => {
                self.focus = FocusMode::Composer;
            }
            KeyCode::Char('j') | KeyCode::Down => self.select_next_block(),
            KeyCode::Char('k') | KeyCode::Up => self.select_prev_block(),
            KeyCode::Char('u') | KeyCode::PageUp => self.scroll_up(page),
            KeyCode::Char('d') | KeyCode::PageDown => self.scroll_down(page),
            KeyCode::Char('g') | KeyCode::Home => {
                self.browse_selected = self.blocks.first().map(|b| b.id);
                self.jump_to_top();
            }
            KeyCode::Char('G') | KeyCode::End => {
                self.browse_selected = self.blocks.last().map(|b| b.id);
                self.jump_to_bottom();
            }
            KeyCode::Char('e' | 'E') | KeyCode::Enter => {
                if let Some(id) = self.browse_selected
                    && let Some(block) = self.blocks.iter_mut().find(|b| b.id == id)
                {
                    let _ = block.toggle_expand();
                }
            }
            KeyCode::Char('y' | 'Y') => {
                self.copy_selected_block(now, &mut effects);
            }
            _ => {}
        }
        effects
    }

    fn handle_composer_key(&mut self, raw: KeyEvent, chord: KeyEvent, now: Millis) -> UiEffects {
        let mut effects = UiEffects::default();
        let ctrl = chord.modifiers.contains(KeyModifiers::CONTROL);
        let alt = chord.modifiers.contains(KeyModifiers::ALT);

        if ctrl && !alt {
            match chord.code {
                KeyCode::Char('x' | 'X') => {
                    self.focus = FocusMode::StreamBrowse;
                    self.ensure_valid_selection();
                    return effects;
                }
                KeyCode::Char('r' | 'R') => {
                    self.open_approval_review(now);
                    return effects;
                }
                KeyCode::Char('y' | 'Y') => {
                    self.copy_last_reply(now, &mut effects);
                    return effects;
                }
                _ => {}
            }
        }

        if !ctrl && !alt {
            match chord.code {
                KeyCode::PageUp => {
                    self.scroll_up(usize::from(self.page_step()));
                    return effects;
                }
                KeyCode::PageDown => {
                    self.scroll_down(usize::from(self.page_step()));
                    return effects;
                }
                KeyCode::Esc => {
                    if matches!(self.core.phase, Phase::Asking(_) | Phase::Running(..)) {
                        effects.actions.push(UiAction::Interrupt);
                    }
                    return effects;
                }
                _ => {}
            }
        }

        if let ComposerOutcome::Submit(text) = self.composer.handle_key(raw) {
            self.crash_banner = None;
            effects.actions.push(UiAction::SubmitText { text });
        }
        effects
    }

    fn open_approval_review(&mut self, now: Millis) {
        if self.approvals.is_empty() {
            self.set_notice("no pending approvals", now);
        } else {
            self.approvals.reset_scroll();
            self.focus = FocusMode::ApprovalReview;
        }
    }

    fn copy_last_reply(&mut self, now: Millis, effects: &mut UiEffects) {
        let Some(text) = self.last_reply_text.clone() else {
            self.set_notice("no reply to copy", now);
            return;
        };
        self.emit_osc52(&text, now, effects);
    }

    fn copy_selected_block(&mut self, now: Millis, effects: &mut UiEffects) {
        let Some(id) = self.browse_selected else {
            self.set_notice("no block selected", now);
            return;
        };
        let Some(block) = self.blocks.iter().find(|b| b.id == id) else {
            self.set_notice("no block selected", now);
            return;
        };
        let text = block.plain_text();
        if text.is_empty() {
            self.set_notice("nothing to copy", now);
            return;
        }
        self.emit_osc52(&text, now, effects);
    }

    fn emit_osc52(&mut self, text: &str, now: Millis, effects: &mut UiEffects) {
        let res = build_osc52(
            text,
            self.options.osc52,
            self.in_tmux,
            self.is_apple_terminal,
        );
        effects.osc52 = res.sequence;
        if let Some(notice) = res.notice {
            self.set_notice(notice, now);
        } else {
            self.set_notice(format!("copied {} bytes", res.copied_bytes), now);
        }
    }
}
