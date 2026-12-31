/*!
 * Typed inbound (`UiEvent`), outbound (`UiAction`), startup (`TuiOptions`),
 * and flat display DTO contracts owned by `kalita-tui` for `v0.7.0`.
 */
use kalita_core::{Record, Ticket, ports::Event};

/// Startup terminal UI options sourced strictly from user config
/// (`~/.config/kalita/config.toml`) and standard environment variables.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TuiOptions {
    pub mouse_capture: bool,
    pub osc52: bool,
    pub subtle_tint: bool,
    pub max_prose_width: u16,
    pub no_color: bool,
}

impl Default for TuiOptions {
    fn default() -> Self {
        Self {
            mouse_capture: true,
            osc52: true,
            subtle_tint: false,
            max_prose_width: 100,
            no_color: false,
        }
    }
}

/// Session metadata displayed in the status bar (`v0.7.0` single-agent scope).
#[derive(Clone, Debug, PartialEq)]
pub struct SessionMetaDto {
    pub model: String,
    pub manual_mode: bool,
    /// Current git branch or short detached SHA; `None` outside git repos or
    /// before unfamiliar `.kalita/` trust confirmation.
    pub branch: Option<String>,
    pub turns_limit: u32,
    pub cost_limit: f64,
    pub window_limit: u64,
    pub timeout_s: u64,
}

/// Unfamiliar `.kalita/` confirmation prompt shown before loading repo state.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrustPromptDto {
    pub repo_path: String,
    /// Entries discovered via `O_NOFOLLOW` under `.kalita/` (including unexpected symlinks).
    pub entries: Vec<String>,
    pub config_summary: String,
}

/// Baseline `manual` approval request for a single `bash` command (`v0.7.0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ApprovalPromptDto {
    pub approval_id: u64,
    pub ticket: Ticket,
    /// Command text already rendered through `kalita_core::sanitize::escape_visible`.
    pub command: String,
    /// True when `escape_visible` detected hidden control, `BiDi`, or tag characters.
    pub hidden_chars: bool,
    pub reason: String,
    pub truncated: bool,
}

/// Resolution outcome clearing a pending `manual` approval card.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApprovalOutcome {
    AllowedOnce,
    Denied,
    TimedOut,
    Cancelled,
    Exited,
}

/// Operator decision for a `v0.7.0` `manual` approval request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ApproveDecision {
    AllowOnce,
    Deny,
}

/// Operator decision for an unfamiliar `.kalita/` trust prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TrustChoice {
    TrustOnce,
    TrustPersist,
    Abort,
}

/// Inbound event stream from the `kalita` orchestrator into `kalita-tui` (`v0.7.0`).
#[derive(Clone, Debug, PartialEq)]
pub enum UiEvent {
    /// Explicit initialization or `--resume` boundary: resets UI state and replays history.
    SessionLoaded {
        meta: SessionMetaDto,
        replay: Vec<Record>,
    },
    /// Core state-machine event forwarded from `kalita-core`.
    Core(Event),
    /// Incremental `bash` command output chunk for the active ticket.
    CommandOutput {
        ticket: Ticket,
        chunk: String,
        truncated_bytes: u64,
    },
    /// Live completion metadata for a finished `bash` command.
    CommandFinished {
        ticket: Ticket,
        exit_summary: String,
        elapsed_ms: u64,
        total_lines: usize,
    },
    /// Updated session metadata.
    Meta(SessionMetaDto),
    /// Unfamiliar `.kalita/` confirmation prompt.
    TrustPrompt(TrustPromptDto),
    /// Incoming `manual` approval request.
    ApprovalRequested(ApprovalPromptDto),
    /// Resolution clearing a pending `manual` approval card.
    ApprovalResolved {
        approval_id: u64,
        outcome: ApprovalOutcome,
    },
    /// Signal after `SIGCONT` to restore TTY modes and force a full redraw.
    ResumedFromSuspend,
}

/// Outbound operator actions sent from `kalita-tui` to the `kalita` orchestrator (`v0.7.0`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum UiAction {
    /// Submits a `human: true` message (queued into `State.inbox` when busy).
    SubmitText { text: String },
    /// Interrupts the current step or running command (`Esc`).
    Interrupt,
    /// Answers a pending `manual` approval request.
    Approve {
        approval_id: u64,
        decision: ApproveDecision,
    },
    /// Answers an unfamiliar `.kalita/` trust prompt.
    TrustDecision(TrustChoice),
    /// Requests synchronous process suspension (`Ctrl+Z`) after TTY teardown.
    Suspend,
    /// Requests graceful shutdown.
    Quit,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tui_options_defaults_match_spec() {
        let opts = TuiOptions::default();
        assert!(opts.mouse_capture);
        assert!(opts.osc52);
        assert!(!opts.subtle_tint);
        assert_eq!(opts.max_prose_width, 100);
        assert!(!opts.no_color);
    }
}
