/*!
 * Interactive TUI manual command approver (`TuiApprover`) implementing
 * `kalita_host::Approver`: tracks the active command ticket, emits
 * `UiEvent::ApprovalRequested`, waits on a condvar in 20 ms slices with
 * fail-closed cancel/shutdown precedence over `AllowOnce`, and always emits
 * `UiEvent::ApprovalResolved` before returning.
 */
#[cfg(test)]
#[path = "approver_tests.rs"]
mod tests;

use kalita_core::ports::Cancel;
use kalita_host::{ApprovalDecision, ApprovalRequest, Approver};
use kalita_tui::{ApprovalOutcome, ApprovalPromptDto, ApproveDecision, UiEvent};
use std::{
    sync::{
        Arc, Condvar, Mutex,
        atomic::{AtomicU64, Ordering},
        mpsc,
    },
    time::Duration,
};

/// Maximum command display bytes forwarded into an approval card (128 KiB).
pub const MAX_APPROVAL_DISPLAY_BYTES: usize = 128 * 1024;

const WAIT_SLICE: Duration = Duration::from_millis(20);

#[derive(Debug)]
struct PendingApproval {
    id: u64,
    decision: Option<ApproveDecision>,
}

#[derive(Debug, Default)]
struct ApproverState {
    ui_tx: Option<mpsc::Sender<UiEvent>>,
    pending: Option<PendingApproval>,
    shutdown: bool,
}

/// Interactive `manual` approval bridge connecting `ManualGate` to `kalita-tui`.
pub struct TuiApprover {
    active_ticket: Arc<AtomicU64>,
    next_id: AtomicU64,
    state: Mutex<ApproverState>,
    cv: Condvar,
}

impl TuiApprover {
    #[must_use]
    pub fn new(ui_tx: mpsc::Sender<UiEvent>, active_ticket: Arc<AtomicU64>) -> Self {
        Self {
            active_ticket,
            next_id: AtomicU64::new(1),
            state: Mutex::new(ApproverState {
                ui_tx: Some(ui_tx),
                pending: None,
                shutdown: false,
            }),
            cv: Condvar::new(),
        }
    }

    /// Deliver an operator decision (`AllowOnce` or `Deny`) for `approval_id`.
    /// Ignored once shutdown has begun so fail-closed teardown cannot be overridden.
    pub fn resolve(&self, approval_id: u64, decision: ApproveDecision) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if guard.shutdown {
            return;
        }
        if let Some(pending) = &mut guard.pending
            && pending.id == approval_id
        {
            pending.decision = Some(decision);
            self.cv.notify_all();
        }
    }

    /// Signal TUI shutdown, immediately dropping the stored `UiEvent` sender
    /// handle and waking any blocked approval waiter.
    pub fn shutdown(&self) {
        let dropped_tx = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard.shutdown = true;
            let tx = guard.ui_tx.take();
            self.cv.notify_all();
            tx
        };
        drop(dropped_tx);
    }
}

impl Approver for TuiApprover {
    fn approve(&self, req: &ApprovalRequest, cancel: &Cancel) -> ApprovalDecision {
        if cancel.load(Ordering::Acquire) {
            return ApprovalDecision::Deny("interrupted".to_owned());
        }

        let approval_id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let ticket = self.active_ticket.load(Ordering::Acquire);
        let (command, truncated) = truncate_utf8(&req.display_command, MAX_APPROVAL_DISPLAY_BYTES);
        let reason = format!("bash command (timeout {}s)", req.timeout.as_secs());

        let ui_tx = {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.shutdown {
                return ApprovalDecision::Deny("session closed".to_owned());
            }
            let Some(tx) = guard.ui_tx.clone() else {
                return ApprovalDecision::Deny("session closed".to_owned());
            };
            guard.pending = Some(PendingApproval {
                id: approval_id,
                decision: None,
            });
            tx
        };

        let dto = ApprovalPromptDto {
            approval_id,
            ticket,
            command,
            hidden_chars: req.hidden_chars,
            reason,
            truncated,
        };
        if ui_tx.send(UiEvent::ApprovalRequested(dto)).is_err() {
            let mut guard = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if guard.pending.as_ref().is_some_and(|p| p.id == approval_id) {
                guard.pending = None;
            }
            return ApprovalDecision::Deny("session closed".to_owned());
        }

        let (outcome, result) = self.wait_for_resolution(approval_id, cancel);
        let _ = ui_tx.send(UiEvent::ApprovalResolved {
            approval_id,
            outcome,
        });
        result
    }
}

impl TuiApprover {
    fn wait_for_resolution(
        &self,
        approval_id: u64,
        cancel: &Cancel,
    ) -> (ApprovalOutcome, ApprovalDecision) {
        let mut guard = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        loop {
            // Fail-closed precedence: cancel and shutdown always override a concurrent AllowOnce.
            if cancel.load(Ordering::Acquire) {
                if guard.pending.as_ref().is_some_and(|p| p.id == approval_id) {
                    guard.pending = None;
                }
                return (
                    ApprovalOutcome::Cancelled,
                    ApprovalDecision::Deny("interrupted".to_owned()),
                );
            }
            if guard.shutdown {
                if guard.pending.as_ref().is_some_and(|p| p.id == approval_id) {
                    guard.pending = None;
                }
                return (
                    ApprovalOutcome::Exited,
                    ApprovalDecision::Deny("session closed".to_owned()),
                );
            }
            if let Some(pending) = &guard.pending
                && pending.id == approval_id
                && let Some(choice) = pending.decision
            {
                guard.pending = None;
                return match choice {
                    ApproveDecision::AllowOnce => {
                        (ApprovalOutcome::AllowedOnce, ApprovalDecision::Allow)
                    }
                    ApproveDecision::Deny => (
                        ApprovalOutcome::Denied,
                        ApprovalDecision::Deny("denied by operator".to_owned()),
                    ),
                };
            }
            let (next_guard, _) = self
                .cv
                .wait_timeout(guard, WAIT_SLICE)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            guard = next_guard;
        }
    }
}

fn truncate_utf8(input: &str, max_bytes: usize) -> (String, bool) {
    if input.len() <= max_bytes {
        return (input.to_owned(), false);
    }
    let mut end = max_bytes;
    while end > 0 && !input.is_char_boundary(end) {
        end -= 1;
    }
    (input[..end].to_owned(), true)
}
