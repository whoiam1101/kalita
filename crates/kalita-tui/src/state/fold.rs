/*!
 * Inbound `UiEvent` folding and `kalita_core::State` record replay/application
 * on [`UiState`].
 */
use super::{
    BlockKind, CommandBlock, CommandRing, CrashBanner, ExpandState, FocusMode, ScrollState,
    StreamBlock, TrustPromptState, UiEffects, UiState, approval::QueueResolve,
    stream::classify_non_human,
};
use crate::events::{ApprovalOutcome, SessionMetaDto, UiEvent};
use kalita_core::{
    Call, Millis, Phase, Record, RunStatus, State as CoreState, Stop, Ticket,
    ports::{Event, Live},
    sanitize::{sanitize_multi_line, sanitize_single_line},
};

impl UiState {
    /// Process an inbound [`UiEvent`] at injected timestamp `now`.
    pub fn handle_event(&mut self, event: UiEvent, now: Millis) -> UiEffects {
        self.now = now;
        let mut effects = UiEffects::default();
        match event {
            UiEvent::SessionLoaded { meta, replay } => {
                self.reset_session(meta, &replay, now);
            }
            UiEvent::Core(core_event) => self.handle_core_event(core_event, now),
            UiEvent::CommandOutput {
                ticket,
                chunk,
                truncated_bytes,
            } => {
                // Only accept incremental output for a still-running matching command.
                if let Some(block) = self.find_running_command_block_mut(ticket) {
                    if let BlockKind::Command(cmd) = &mut block.kind {
                        cmd.ring.push(&chunk, truncated_bytes);
                    }
                    block.bump_rev();
                    self.mark_new_output();
                }
            }
            UiEvent::CommandFinished {
                ticket,
                exit_summary,
                elapsed_ms,
                total_lines,
            } => {
                if let Some(block) = self.find_command_block_for_finish_mut(ticket) {
                    if let BlockKind::Command(cmd) = &mut block.kind {
                        cmd.exit_summary = Some(sanitize_single_line(&exit_summary));
                        cmd.elapsed_ms = Some(elapsed_ms);
                        cmd.total_lines = Some(total_lines);
                    }
                    block.bump_rev();
                }
            }
            UiEvent::Meta(meta) => {
                self.meta = Some(meta);
            }
            UiEvent::TrustPrompt(dto) => {
                self.trust_prompt = Some(TrustPromptState::from_dto(&dto));
            }
            UiEvent::ApprovalRequested(dto) => {
                // Non-stealing invariant: NEVER alter `self.focus` on arrival.
                self.approvals.push(&dto, now);
            }
            UiEvent::ApprovalResolved {
                approval_id,
                outcome,
            } => {
                let viewing = self.focus == FocusMode::ApprovalReview;
                let res = self.approvals.resolve(approval_id, now);
                if viewing && res == QueueResolve::QueueEmpty {
                    self.focus = FocusMode::Composer;
                }
                if let Some(msg) = outcome_notice(outcome) {
                    self.set_notice(msg, now);
                }
            }
            UiEvent::ResumedFromSuspend => {
                effects.force_clear = true;
            }
        }
        effects
    }

    fn reset_session(&mut self, meta: SessionMetaDto, records: &[Record], now: Millis) {
        self.core = CoreState::default();
        self.meta = Some(meta);
        self.focus = FocusMode::Composer;
        self.blocks.clear();
        self.next_block_id = 1;
        self.live_text.clear();
        self.live_sanitizer.reset();
        self.live_retried = false;
        self.last_reply_text = None;
        self.inbox_previews.clear();
        self.last_unknown_command = None;
        self.crash_banner = None;
        self.trust_prompt = None;
        self.approvals.clear();
        self.browse_selected = None;
        self.scroll = ScrollState::default();
        self.block_hits.clear();
        self.last_ctrl_c = None;
        self.notice = None;

        let human_history: Vec<String> = records
            .iter()
            .filter_map(|rec| match rec {
                Record::User {
                    text, human: true, ..
                } => Some(text.clone()),
                _ => None,
            })
            .collect();
        self.composer.seed_history(human_history);
        self.composer.clear();

        for record in records {
            self.apply_record(record, now, true);
        }
        self.scroll = ScrollState::default();
    }

    fn handle_core_event(&mut self, event: Event, now: Millis) {
        match event {
            Event::Saved(records) => {
                for record in &records {
                    self.apply_record(record, now, false);
                }
            }
            Event::Live(ticket, live) => {
                if self.core.phase != Phase::Asking(ticket) {
                    return;
                }
                match live {
                    Live::Text(chunk) => {
                        let clean = self.live_sanitizer.push(&chunk);
                        if !clean.is_empty() {
                            self.live_text.push_str(&clean);
                            self.mark_new_output();
                        }
                    }
                    Live::Reset => {
                        self.live_text.clear();
                        self.live_sanitizer.reset();
                        self.live_retried = true;
                    }
                }
            }
            Event::Unload { plan, applied } => {
                self.push_block(BlockKind::Unload {
                    freed: plan.freed,
                    paid: plan.paid,
                    price: plan.price,
                    applied,
                });
            }
            Event::Problem(msg) => {
                self.push_block(BlockKind::Problem(sanitize_multi_line(&msg)));
            }
        }
    }

    fn apply_record(&mut self, record: &Record, now: Millis, is_replay: bool) {
        let phase_before = self.core.phase.clone();
        let next_call = self.core.calls.front().cloned();

        if let Err(err) = self.core.apply(record) {
            self.push_block(BlockKind::Problem(format!(
                "journal state error: {}",
                sanitize_single_line(&err.0)
            )));
            return;
        }
        if self.core.inbox.is_empty() {
            self.inbox_previews.clear();
        }

        match record {
            Record::User { text, human, .. } => {
                if *human {
                    self.crash_banner = None;
                    self.last_unknown_command = None;
                    self.inbox_previews.push(sanitize_single_line(text));
                    self.push_block(BlockKind::UserHuman {
                        text: sanitize_multi_line(text),
                    });
                } else {
                    self.push_block(BlockKind::UserNonHuman {
                        kind: classify_non_human(text),
                        text: sanitize_multi_line(text),
                        expanded: false,
                    });
                }
            }
            Record::Ask { .. } => {
                self.last_unknown_command = None;
                self.live_text.clear();
                self.live_sanitizer.reset();
                self.live_retried = false;
            }
            Record::Reply(reply) => {
                self.live_text.clear();
                self.live_sanitizer.reset();
                self.live_retried = false;
                let clean = sanitize_multi_line(&reply.text);
                if !clean.is_empty() {
                    self.last_reply_text = Some(clean.clone());
                    self.push_block(BlockKind::Assistant { text: clean });
                }
            }
            Record::Begin { ticket, out } => {
                let (label, command) = call_label_and_command(next_call.as_ref(), out);
                let block = CommandBlock {
                    ticket: Some(*ticket),
                    out: sanitize_single_line(out),
                    label,
                    command,
                    started_at: if is_replay { None } else { Some(now) },
                    status: None,
                    exit_summary: None,
                    elapsed_ms: None,
                    total_lines: None,
                    ring: CommandRing::new(self.options.no_color),
                    expand: ExpandState::Auto,
                };
                self.push_block(BlockKind::Command(Box::new(block)));
            }
            Record::End { status, .. } => {
                self.apply_end_record(*status, &phase_before, next_call.as_ref(), now, is_replay);
            }
            Record::Revert { .. } => {
                self.live_text.clear();
                self.live_sanitizer.reset();
                self.live_retried = false;
                self.push_block(BlockKind::Revert);
            }
            Record::Stop { why, detail } => {
                self.live_text.clear();
                self.live_sanitizer.reset();
                self.live_retried = false;
                let clean_detail = sanitize_single_line(detail);
                if *why == Stop::Crash {
                    let unknown = self.last_unknown_command.take();
                    let (command, out) = match unknown {
                        Some((cmd, out)) => (Some(cmd), out),
                        None => (None, None),
                    };
                    self.crash_banner = Some(CrashBanner {
                        command,
                        out,
                        detail: clean_detail.clone(),
                    });
                }
                if *why != Stop::Done {
                    self.push_block(BlockKind::Stop {
                        why: *why,
                        detail: clean_detail,
                    });
                }
            }
            Record::Open(_) | Record::Edit { .. } | Record::Cancel => {}
        }
    }

    fn apply_end_record(
        &mut self,
        status: RunStatus,
        phase_before: &Phase,
        call: Option<&Call>,
        now: Millis,
        is_replay: bool,
    ) {
        if status == RunStatus::NotRun && *phase_before == Phase::Ready {
            let (label, command) = call_label_and_command(call, "skipped");
            let block = CommandBlock {
                ticket: None,
                out: String::new(),
                label,
                command,
                started_at: None,
                status: Some(RunStatus::NotRun),
                exit_summary: None,
                elapsed_ms: None,
                total_lines: None,
                ring: CommandRing::new(self.options.no_color),
                expand: ExpandState::Auto,
            };
            self.push_block(BlockKind::Command(Box::new(block)));
            return;
        }

        let target_ticket = match phase_before {
            Phase::Running(ticket, _) => Some(*ticket),
            _ => None,
        };
        let block_idx = target_ticket
            .and_then(|t| self.find_command_block_index(t))
            .or_else(|| {
                self.blocks
                    .iter()
                    .rposition(|b| matches!(&b.kind, BlockKind::Command(c) if c.status.is_none()))
            });

        if let Some(idx) = block_idx {
            let mut unknown_info = None;
            if let BlockKind::Command(cmd) = &mut self.blocks[idx].kind {
                cmd.ring.finish();
                cmd.status = Some(status);
                if !is_replay
                    && cmd.elapsed_ms.is_none()
                    && let Some(start) = cmd.started_at
                {
                    cmd.elapsed_ms = Some(now.saturating_sub(start));
                }
                if status == RunStatus::Unknown {
                    let out = (!cmd.out.is_empty()).then(|| cmd.out.clone());
                    unknown_info = Some((cmd.label.clone(), out));
                }
            }
            self.blocks[idx].bump_rev();
            if unknown_info.is_some() {
                self.last_unknown_command = unknown_info;
            }
        }
    }

    fn find_command_block_index(&self, ticket: Ticket) -> Option<usize> {
        self.blocks
            .iter()
            .rposition(|b| matches!(&b.kind, BlockKind::Command(c) if c.ticket == Some(ticket)))
    }

    fn find_running_command_block_mut(&mut self, ticket: Ticket) -> Option<&mut StreamBlock> {
        let idx = self.blocks.iter().rposition(|b| {
            matches!(
                &b.kind,
                BlockKind::Command(c) if c.ticket == Some(ticket) && c.status.is_none()
            )
        })?;
        self.blocks.get_mut(idx)
    }

    fn find_command_block_for_finish_mut(&mut self, ticket: Ticket) -> Option<&mut StreamBlock> {
        let idx = self.blocks.iter().rposition(|b| {
            matches!(
                &b.kind,
                BlockKind::Command(c)
                    if c.ticket == Some(ticket) && c.status != Some(RunStatus::NotRun)
            )
        })?;
        self.blocks.get_mut(idx)
    }
}

fn call_label_and_command(call: Option<&Call>, fallback: &str) -> (String, String) {
    let Some(call) = call else {
        let label = sanitize_single_line(fallback);
        return (label.clone(), label);
    };
    let raw_command = match &call.command {
        Ok(cmd) | Err(cmd) => cmd.as_str(),
    };
    let raw_label = call
        .label
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| raw_command.lines().find(|line| !line.trim().is_empty()))
        .unwrap_or(fallback);
    (
        sanitize_single_line(raw_label),
        sanitize_multi_line(raw_command),
    )
}

fn outcome_notice(outcome: ApprovalOutcome) -> Option<&'static str> {
    match outcome {
        ApprovalOutcome::TimedOut => Some("approval timed out"),
        ApprovalOutcome::Cancelled => Some("approval cancelled"),
        ApprovalOutcome::Exited => Some("approval closed"),
        ApprovalOutcome::AllowedOnce | ApprovalOutcome::Denied => None,
    }
}
