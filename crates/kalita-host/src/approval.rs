/*!
 * Optional manual operator approval gate (`ManualGate`) wrapping any
 * `kalita_core::ports::Executor`, with WYSIWYG visible escaping for command
 * inspection, cancellation re-checking around operator prompts, and a
 * fail-closed `NonInteractiveApprover` for non-TTY execution.
 */
use crate::config::ApprovalMode;
use kalita_core::{
    ports::{Cancel, Executor, Exit},
    sanitize::escape_visible,
};
use std::{
    fs::File,
    io,
    sync::{Arc, atomic::Ordering},
    time::Duration,
};

const DEFAULT_DENY_REASON: &str = "denied by operator";
const NON_INTERACTIVE_DENY_REASON: &str = "manual approval required in non-interactive mode";

/// Operator-facing description of a shell command awaiting manual approval.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalRequest {
    /// Raw command string that would be executed if approved.
    pub command: String,
    /// WYSIWYG-escaped representation safe to display in an approval prompt.
    pub display_command: String,
    /// True when `command` contains control, `BiDi`, or invisible `Cf`/Tag characters.
    pub hidden_chars: bool,
    /// Timeout that will be enforced if the command is allowed to run.
    pub timeout: Duration,
}

impl ApprovalRequest {
    /// Build an approval request from a raw command string using
    /// [`kalita_core::sanitize::escape_visible`].
    #[must_use]
    pub fn new(command: &str, timeout: Duration) -> Self {
        let escaped = escape_visible(command);
        Self {
            command: command.to_owned(),
            display_command: escaped.text,
            hidden_chars: escaped.hidden_chars,
            timeout,
        }
    }
}

/// Decision returned by an [`Approver`] for one command execution request.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ApprovalDecision {
    Allow,
    Deny(String),
}

/// Operator approval callback invoked by [`ManualGate`] in [`ApprovalMode::Manual`].
pub trait Approver: Send + Sync {
    fn approve(&self, req: &ApprovalRequest, cancel: &Cancel) -> ApprovalDecision;
}

impl<F> Approver for F
where
    F: Fn(&ApprovalRequest, &Cancel) -> ApprovalDecision + Send + Sync,
{
    fn approve(&self, req: &ApprovalRequest, cancel: &Cancel) -> ApprovalDecision {
        self(req, cancel)
    }
}

/// Fail-closed [`Approver`] for non-interactive / non-TTY sessions.
///
/// Immediately denies every manual approval request without reading from stdin.
#[derive(Clone, Copy, Debug, Default)]
pub struct NonInteractiveApprover;

impl Approver for NonInteractiveApprover {
    fn approve(&self, _req: &ApprovalRequest, _cancel: &Cancel) -> ApprovalDecision {
        ApprovalDecision::Deny(NON_INTERACTIVE_DENY_REASON.to_owned())
    }
}

/// [`Executor`] decorator enforcing [`ApprovalMode::Manual`] when configured.
///
/// In [`ApprovalMode::Auto`], every call delegates straight to the inner executor.
/// In [`ApprovalMode::Manual`], commands are presented to the configured [`Approver`]
/// with WYSIWYG visible escaping before the inner executor is ever invoked.
pub struct ManualGate<E: Executor> {
    inner: E,
    mode: ApprovalMode,
    approver: Arc<dyn Approver>,
}

impl<E: Executor> ManualGate<E> {
    /// Wrap `inner` with an explicit approval mode and operator [`Approver`].
    #[must_use]
    pub fn new(inner: E, mode: ApprovalMode, approver: Arc<dyn Approver>) -> Self {
        Self {
            inner,
            mode,
            approver,
        }
    }

    /// Wrap `inner` using [`NonInteractiveApprover`] so manual mode fails closed.
    #[must_use]
    pub fn non_interactive(inner: E, mode: ApprovalMode) -> Self {
        Self::new(inner, mode, Arc::new(NonInteractiveApprover))
    }

    /// Return the configured [`ApprovalMode`].
    #[must_use]
    pub const fn mode(&self) -> ApprovalMode {
        self.mode
    }
}

impl<E: Executor> Executor for ManualGate<E> {
    fn run(
        &self,
        command: &str,
        timeout: Duration,
        out: File,
        cancel: &Cancel,
    ) -> io::Result<Exit> {
        match self.mode {
            ApprovalMode::Auto => self.inner.run(command, timeout, out, cancel),
            ApprovalMode::Manual => {
                if cancel.load(Ordering::Acquire) {
                    return Ok(Exit::Cancelled);
                }

                let req = ApprovalRequest::new(command, timeout);
                let decision = self.approver.approve(&req, cancel);

                if cancel.load(Ordering::Acquire) {
                    return Ok(Exit::Cancelled);
                }

                match decision {
                    ApprovalDecision::Allow => self.inner.run(command, timeout, out, cancel),
                    ApprovalDecision::Deny(reason) => {
                        let trimmed = reason.trim();
                        let detail = if trimmed.is_empty() {
                            DEFAULT_DENY_REASON.to_owned()
                        } else {
                            trimmed.to_owned()
                        };
                        Ok(Exit::Denied(detail))
                    }
                }
            }
        }
    }
}
