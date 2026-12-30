/*!
 * Unit tests for interactive `ui` helpers: `poll(2)`-cancellable bounded line
 * reading (live cancel flip, invalid UTF-8, EOF without newline, multi-line
 * preservation), `TtyApprover`, `prompt_trust`, `write_answer_to`, and
 * `RunObserver` crash-context tracking.
 */
use super::*;
use std::{
    error::Error,
    fs::File,
    path::PathBuf,
    sync::{Arc, Barrier},
    thread,
    time::Duration,
};

fn pipe_with(bytes: &[u8]) -> Result<rustix::fd::OwnedFd, Box<dyn Error>> {
    let (r, w) = rustix::pipe::pipe()?;
    let mut writer = File::from(w);
    writer.write_all(bytes)?;
    drop(writer);
    Ok(r)
}

#[test]
fn read_line_bounded_handles_multiline_eof_no_newline_and_invalid_utf8()
-> Result<(), Box<dyn Error>> {
    // Consecutive multi-line reads on one pipe must preserve every byte past `\n`.
    let r_multi = pipe_with(b"first\nsecond\nthird_no_nl")?;
    assert!(matches!(
        read_line_bounded(r_multi.as_fd(), 64, None),
        LineRead::Line(ref s) if s == "first"
    ));
    assert!(matches!(
        read_line_bounded(r_multi.as_fd(), 64, None),
        LineRead::Line(ref s) if s == "second"
    ));
    assert!(matches!(
        read_line_bounded(r_multi.as_fd(), 64, None),
        LineRead::Line(ref s) if s == "third_no_nl"
    ));
    assert!(matches!(
        read_line_bounded(r_multi.as_fd(), 64, None),
        LineRead::Eof
    ));

    // Invalid UTF-8 fails cleanly.
    let r_bad = pipe_with(&[0xff, 0xfe, b'\n'])?;
    assert!(matches!(
        read_line_bounded(r_bad.as_fd(), 64, None),
        LineRead::InvalidUtf8
    ));
    Ok(())
}

#[test]
fn tty_approver_unblocks_live_poll_when_cancel_flips() -> Result<(), Box<dyn Error>> {
    let req = ApprovalRequest::new("echo wait", Duration::from_secs(10));
    let (r_idle, _w_idle) = rustix::pipe::pipe()?;
    let cancel = Arc::new(AtomicBool::new(false));
    let ready = Arc::new(Barrier::new(2));

    let cancel_bg = Arc::clone(&cancel);
    let ready_bg = Arc::clone(&ready);
    let flipper = thread::spawn(move || {
        ready_bg.wait();
        thread::sleep(Duration::from_millis(60));
        cancel_bg.store(true, Ordering::Release);
    });

    ready.wait();
    let decision = TtyApprover::approve_with_io(&req, &cancel, r_idle.as_fd(), &mut Vec::new());
    flipper
        .join()
        .map_err(|_| "cancel flipper thread panicked")?;
    assert_eq!(decision, ApprovalDecision::Deny("interrupted".to_owned()));
    Ok(())
}

#[test]
fn tty_approver_renders_hidden_chars_and_handles_all_decisions() -> Result<(), Box<dyn Error>> {
    let req = ApprovalRequest::new("echo \x1b[31mhi\u{202e}", Duration::from_secs(30));
    assert!(req.hidden_chars);
    let cancel = Arc::new(AtomicBool::new(false));

    let mut err_buf = Vec::new();
    let in_yes = pipe_with(b"yes\n")?;
    let allow = TtyApprover::approve_with_io(&req, &cancel, in_yes.as_fd(), &mut err_buf);
    assert_eq!(allow, ApprovalDecision::Allow);
    let prompt = String::from_utf8(err_buf)?;
    assert!(prompt.contains(HIDDEN_CHARS_WARNING));
    assert!(prompt.contains(&req.display_command));
    assert!(!prompt.contains('\x1b'));
    assert!(!prompt.contains('\u{202e}'));

    let in_y = pipe_with(b"Y\n")?;
    assert_eq!(
        TtyApprover::approve_with_io(&req, &cancel, in_y.as_fd(), &mut Vec::new()),
        ApprovalDecision::Allow
    );

    let in_eof = pipe_with(b"")?;
    assert!(matches!(
        TtyApprover::approve_with_io(&req, &cancel, in_eof.as_fd(), &mut Vec::new()),
        ApprovalDecision::Deny(_)
    ));
    let in_bad = pipe_with(b"maybe\n")?;
    assert!(matches!(
        TtyApprover::approve_with_io(&req, &cancel, in_bad.as_fd(), &mut Vec::new()),
        ApprovalDecision::Deny(_)
    ));
    let oversized = vec![b'y'; MAX_PROMPT_LINE_BYTES + 16];
    let in_big = pipe_with(&oversized)?;
    assert!(matches!(
        TtyApprover::approve_with_io(&req, &cancel, in_big.as_fd(), &mut Vec::new()),
        ApprovalDecision::Deny(msg) if msg.contains("maximum length")
    ));
    Ok(())
}

#[test]
fn prompt_trust_covers_all_choices_and_sanitizes_unfamiliar_output() -> Result<(), Box<dyn Error>> {
    let info = UnfamiliarKalita {
        project_root: PathBuf::from("/tmp/repo_\x1b[31mred\x1b[0m_\u{202e}spoof"),
        has_config: true,
        other_entries: vec!["bad\x1b]52;c;AAAA\x07name".to_owned()],
        ..UnfamiliarKalita::default()
    };

    for (input, expected) in [
        ("o\n", TrustDecision::TrustOnce),
        ("once\n", TrustDecision::TrustOnce),
        ("p\n", TrustDecision::TrustPersist),
        ("persist\n", TrustDecision::TrustPersist),
        ("always\n", TrustDecision::TrustPersist),
        ("a\n", TrustDecision::Abort),
        ("unexpected\n", TrustDecision::Abort),
        ("", TrustDecision::Abort),
    ] {
        let mut err_buf = Vec::new();
        let in_fd = pipe_with(input.as_bytes())?;
        assert_eq!(
            prompt_trust_with_io(&info, in_fd.as_fd(), &mut err_buf, None),
            expected,
            "input: {input:?}"
        );
        let rendered = String::from_utf8(err_buf)?;
        assert!(!rendered.contains('\x1b'));
        assert!(!rendered.contains('\x07'));
        assert!(!rendered.contains('\u{202e}'));
        assert!(!rendered.contains("52;c;AAAA"));
        assert!(rendered.contains("repo_red_spoof"), "rendered: {rendered}");
        assert!(rendered.contains("badname"), "rendered: {rendered}");
    }

    let in_big = pipe_with(&vec![b'p'; MAX_PROMPT_LINE_BYTES + 8])?;
    assert_eq!(
        prompt_trust_with_io(&info, in_big.as_fd(), &mut Vec::new(), None),
        TrustDecision::Abort
    );

    // Invalid UTF-8 and cancellation both fail closed to `Abort`.
    let in_bad_utf8 = pipe_with(&[0xff, 0xfe, b'\n'])?;
    assert_eq!(
        prompt_trust_with_io(&info, in_bad_utf8.as_fd(), &mut Vec::new(), None),
        TrustDecision::Abort
    );
    let (r_idle, _w_idle) = rustix::pipe::pipe()?;
    let cancel_now = AtomicBool::new(true);
    assert_eq!(
        prompt_trust_with_io(&info, r_idle.as_fd(), &mut Vec::new(), Some(&cancel_now)),
        TrustDecision::Abort
    );
    Ok(())
}

#[test]
fn write_answer_sanitizes_tty_and_preserves_raw_piped_bytes() -> Result<(), Box<dyn Error>> {
    let raw = "\x1b[31mred\x1b[0m\t\u{202e}ok";

    let mut tty_out = Vec::new();
    write_answer_to(&mut tty_out, raw, true)?;
    assert_eq!(String::from_utf8(tty_out)?, "red    ok\n");

    let mut pipe_out = Vec::new();
    write_answer_to(&mut pipe_out, raw, false)?;
    assert_eq!(String::from_utf8(pipe_out)?, format!("{raw}\n"));
    Ok(())
}

#[test]
fn observer_distinguishes_asking_crash_from_running_command_crash() {
    let mut ask_crash = RunObserver::default();
    ask_crash.on_event(Event::Saved(vec![Record::Stop {
        why: Stop::Crash,
        detail: String::new(),
    }]));
    assert!(ask_crash.crash_recovered());
    assert!(!ask_crash.saw_unknown_command());

    let mut cmd_crash = RunObserver::default();
    cmd_crash.on_event(Event::Saved(vec![
        Record::End {
            status: RunStatus::Unknown,
            item: serde_json::json!({}),
        },
        Record::Stop {
            why: Stop::Crash,
            detail: String::new(),
        },
    ]));
    assert!(cmd_crash.crash_recovered());
    assert!(cmd_crash.saw_unknown_command());
}
