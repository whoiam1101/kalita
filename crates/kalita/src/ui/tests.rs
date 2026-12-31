/*!
 * Unit tests for CLI `ui` helpers: `poll(2)`-cancellable bounded line reading
 * (invalid UTF-8, EOF without newline, multi-line preservation),
 * `prompt_trust`, `write_answer_to`, and `RunObserver` crash-context tracking.
 */
use super::*;
use std::{error::Error, fs::File, path::PathBuf};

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
