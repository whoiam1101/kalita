/*!
 * Unit tests for `TuiApprover`: allow/deny roundtrips, cancel and shutdown
 * wakeups, fail-closed cancel/shutdown precedence over `AllowOnce`, pre-cancel,
 * post-shutdown, disconnected channel, stale `approval_id`, hidden chars, and
 * `MAX_APPROVAL_DISPLAY_BYTES` multi-byte UTF-8 truncation.
 */
use super::*;
use std::{sync::atomic::AtomicBool, thread};

#[test]
fn tui_approver_allow_and_deny_emit_guaranteed_resolved() {
    let (tx, rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(7));
    let approver = Arc::new(TuiApprover::new(tx, Arc::clone(&active_ticket)));

    let a1 = Arc::clone(&approver);
    let c1 = Arc::new(AtomicBool::new(false));
    let t1 = thread::spawn(move || {
        a1.approve(
            &ApprovalRequest::new("echo ok", Duration::from_secs(30)),
            &c1,
        )
    });
    let id1 = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ApprovalRequested")
    {
        UiEvent::ApprovalRequested(dto) => {
            assert_eq!(dto.ticket, 7);
            assert_eq!(dto.command, "echo ok");
            assert!(!dto.hidden_chars);
            assert!(!dto.truncated);
            dto.approval_id
        }
        other => panic!("unexpected event: {other:?}"),
    };
    // Mismatched / stale approval_id must be ignored.
    approver.resolve(id1 + 999, ApproveDecision::Deny);
    approver.resolve(id1, ApproveDecision::AllowOnce);
    assert_eq!(t1.join().expect("t1"), ApprovalDecision::Allow);
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("ApprovalResolved"),
        UiEvent::ApprovalResolved {
            approval_id: id1,
            outcome: ApprovalOutcome::AllowedOnce,
        }
    );

    let a2 = Arc::clone(&approver);
    let c2 = Arc::new(AtomicBool::new(false));
    let t2 = thread::spawn(move || {
        a2.approve(
            &ApprovalRequest::new("rm -rf /tmp/x", Duration::from_secs(10)),
            &c2,
        )
    });
    let id2 = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ApprovalRequested")
    {
        UiEvent::ApprovalRequested(dto) => dto.approval_id,
        other => panic!("unexpected event: {other:?}"),
    };
    approver.resolve(id2, ApproveDecision::Deny);
    assert!(matches!(t2.join().expect("t2"), ApprovalDecision::Deny(_)));
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("ApprovalResolved"),
        UiEvent::ApprovalResolved {
            approval_id: id2,
            outcome: ApprovalOutcome::Denied,
        }
    );
}

#[test]
fn tui_approver_cancel_and_shutdown_wake_and_emit_resolved() {
    let (tx, rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(9));
    let approver = Arc::new(TuiApprover::new(tx, Arc::clone(&active_ticket)));

    let a3 = Arc::clone(&approver);
    let cancel3 = Arc::new(AtomicBool::new(false));
    let c3 = Arc::clone(&cancel3);
    let t3 = thread::spawn(move || {
        a3.approve(
            &ApprovalRequest::new("sleep 5", Duration::from_secs(10)),
            &c3,
        )
    });
    let id3 = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ApprovalRequested")
    {
        UiEvent::ApprovalRequested(dto) => dto.approval_id,
        other => panic!("unexpected event: {other:?}"),
    };
    cancel3.store(true, Ordering::Release);
    assert_eq!(
        t3.join().expect("t3"),
        ApprovalDecision::Deny("interrupted".to_owned())
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("ApprovalResolved"),
        UiEvent::ApprovalResolved {
            approval_id: id3,
            outcome: ApprovalOutcome::Cancelled,
        }
    );

    let a4 = Arc::clone(&approver);
    let c4 = Arc::new(AtomicBool::new(false));
    let t4 = thread::spawn(move || {
        a4.approve(&ApprovalRequest::new("ls", Duration::from_secs(10)), &c4)
    });
    let id4 = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ApprovalRequested")
    {
        UiEvent::ApprovalRequested(dto) => dto.approval_id,
        other => panic!("unexpected event: {other:?}"),
    };
    approver.shutdown();
    assert_eq!(
        t4.join().expect("t4"),
        ApprovalDecision::Deny("session closed".to_owned())
    );
    assert_eq!(
        rx.recv_timeout(Duration::from_secs(2))
            .expect("ApprovalResolved"),
        UiEvent::ApprovalResolved {
            approval_id: id4,
            outcome: ApprovalOutcome::Exited,
        }
    );
}

#[test]
fn tui_approver_fails_closed_on_precancel_post_shutdown_disconnect_and_races() {
    let (tx, rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(3));
    let approver = TuiApprover::new(tx, active_ticket);

    // 1. Pre-cancelled returns immediately without emitting ApprovalRequested.
    let pre_cancel = Arc::new(AtomicBool::new(true));
    assert_eq!(
        approver.approve(
            &ApprovalRequest::new("echo a", Duration::from_secs(5)),
            &pre_cancel
        ),
        ApprovalDecision::Deny("interrupted".to_owned())
    );
    assert!(rx.try_recv().is_err());

    // 2. Race: AllowOnce queued AND cancel already flipped -> fail-closed Cancelled!
    {
        let mut guard = approver
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending = Some(PendingApproval {
            id: 77,
            decision: Some(ApproveDecision::AllowOnce),
        });
    }
    let cancel_race = Arc::new(AtomicBool::new(true));
    let (out_c, dec_c) = approver.wait_for_resolution(77, &cancel_race);
    assert_eq!(out_c, ApprovalOutcome::Cancelled);
    assert_eq!(dec_c, ApprovalDecision::Deny("interrupted".to_owned()));

    // 3. Race: AllowOnce queued AND shutdown set -> fail-closed Exited, and resolve() ignored!
    {
        let mut guard = approver
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        guard.pending = Some(PendingApproval {
            id: 78,
            decision: Some(ApproveDecision::AllowOnce),
        });
        guard.shutdown = true;
    }
    approver.resolve(78, ApproveDecision::AllowOnce);
    let no_cancel = Arc::new(AtomicBool::new(false));
    let (out_s, dec_s) = approver.wait_for_resolution(78, &no_cancel);
    assert_eq!(out_s, ApprovalOutcome::Exited);
    assert_eq!(dec_s, ApprovalDecision::Deny("session closed".to_owned()));

    // 4. Post-shutdown approve() returns immediately without blocking or emitting.
    assert_eq!(
        approver.approve(
            &ApprovalRequest::new("echo b", Duration::from_secs(5)),
            &no_cancel
        ),
        ApprovalDecision::Deny("session closed".to_owned())
    );
    assert!(rx.try_recv().is_err());

    // 5. Disconnected ui_rx fails closed immediately without blocking.
    let (dead_tx, dead_rx) = mpsc::channel();
    drop(dead_rx);
    let dead_approver = TuiApprover::new(dead_tx, Arc::new(AtomicU64::new(1)));
    assert_eq!(
        dead_approver.approve(
            &ApprovalRequest::new("echo c", Duration::from_secs(5)),
            &no_cancel
        ),
        ApprovalDecision::Deny("session closed".to_owned())
    );
}

#[test]
fn tui_approver_truncates_huge_multibyte_command_and_preserves_hidden_chars_flag() {
    let (tx, rx) = mpsc::channel();
    let approver = Arc::new(TuiApprover::new(tx, Arc::new(AtomicU64::new(5))));
    let huge = format!("echo \x1b[31m{}", "ж".repeat(MAX_APPROVAL_DISPLAY_BYTES));

    let a = Arc::clone(&approver);
    let c = Arc::new(AtomicBool::new(false));
    let handle =
        thread::spawn(move || a.approve(&ApprovalRequest::new(&huge, Duration::from_secs(5)), &c));

    let dto = match rx
        .recv_timeout(Duration::from_secs(2))
        .expect("ApprovalRequested")
    {
        UiEvent::ApprovalRequested(dto) => dto,
        other => panic!("unexpected: {other:?}"),
    };
    assert!(dto.truncated);
    assert!(dto.hidden_chars);
    assert!(dto.command.len() <= MAX_APPROVAL_DISPLAY_BYTES);
    assert!(!dto.command.contains('\x1b'));

    approver.resolve(dto.approval_id, ApproveDecision::Deny);
    assert!(matches!(
        handle.join().expect("join"),
        ApprovalDecision::Deny(_)
    ));
}
