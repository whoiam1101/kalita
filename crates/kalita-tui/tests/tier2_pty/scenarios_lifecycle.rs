/*!
 * Tier-2 PTY scenarios 4–7 for `kalita-tui`:
 * 4. TTY restoration on normal channel-close exit (non-Kitty and Kitty-enabled)
 *    and double-`Ctrl+C`;
 * 5. `Ctrl+Z` (`SIGTSTP`/`SIGCONT`) suspend and resume with `WUNTRACED` stop verification;
 * 6. `SIGTERM` teardown;
 * 7. Synthetic panic restoration (non-Kitty and Kitty-enabled, teardown before
 *    panic payload, zero duplicate Kitty pop, cooked termios, and redacted `stderr`).
 */
use super::{
    harness::{PtyChild, PtyConfig, StderrMode},
    pty_io::{assert_dec_2026_balanced, assert_vt100_restored, count_subslice, find_subslice},
};
use kalita_tui::{
    ALT_SCREEN_ENTER, ALT_SCREEN_LEAVE_SHOW_CURSOR, BRACKETED_PASTE_DISABLE, DEC_2026_END,
    KITTY_POP, MAX_PANIC_PAYLOAD_BYTES, build_teardown_sequence,
};
use rustix::process::{Pid, Signal};
use std::{error::Error, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(10);
const KITTY_PUSH_DISAMBIGUATE: &[u8] = b"\x1b[>1u";

/// Extract the value after `prefix` from the first complete `\n`-terminated line.
fn find_complete_prefixed_line<'a>(buf: &'a str, prefix: &str) -> Option<&'a str> {
    buf.split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .find_map(|line| line.strip_prefix(prefix))
}

#[test]
fn scenario_4a_tty_restoration_on_normal_exit() -> Result<(), Box<dyn Error>> {
    // Part A: terminal without Kitty keyboard enhancement -> zero stray `\x1b[<u`.
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "normal_exit",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("AUTO · Idle"),
        TIMEOUT,
        "initial idle render",
    )?;
    assert!(!pty.is_cooked_termios()?);

    pty.write_all(b"close\r")?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    let raw = pty.raw_output();
    let enter_pos = find_subslice(raw, ALT_SCREEN_ENTER).ok_or("missing ALT_SCREEN_ENTER")?;
    let teardown = build_teardown_sequence(false, true);
    let teardown_pos = find_subslice(raw, &teardown).ok_or("missing exact teardown sequence")?;
    assert!(teardown_pos > enter_pos);
    assert!(find_subslice(raw, DEC_2026_END).is_some());
    assert!(find_subslice(raw, BRACKETED_PASTE_DISABLE).is_some());
    assert!(find_subslice(raw, ALT_SCREEN_LEAVE_SHOW_CURSOR).is_some());
    assert!(find_subslice(raw, KITTY_PUSH_DISAMBIGUATE).is_none());
    assert!(
        find_subslice(raw, KITTY_POP).is_none(),
        "unexpected Kitty pop when Kitty was not enabled"
    );
    assert_dec_2026_balanced(raw);
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);

    // Part B: terminal with Kitty keyboard enhancement -> pushes `\x1b[>1u` on enter
    // and emits exactly one `\x1b[<u` inside `build_teardown_sequence(true, true)`.
    let mut kitty_pty = PtyChild::spawn(&PtyConfig {
        scenario: "normal_exit",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: true,
    })?;
    kitty_pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("AUTO · Idle"),
        TIMEOUT,
        "kitty-enabled initial idle render",
    )?;
    kitty_pty.write_all(b"close\r")?;
    assert_eq!(kitty_pty.wait_exit(TIMEOUT)?.code(), Some(0));

    let kitty_raw = kitty_pty.raw_output();
    assert!(find_subslice(kitty_raw, KITTY_PUSH_DISAMBIGUATE).is_some());
    assert_eq!(count_subslice(kitty_raw, KITTY_POP), 1);
    assert!(find_subslice(kitty_raw, &build_teardown_sequence(true, true)).is_some());
    assert_dec_2026_balanced(kitty_raw);
    assert_vt100_restored(kitty_pty.screen());
    assert!(kitty_pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_4b_double_ctrl_c_exits_and_restores_tty() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "double_ctrl_c",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("AUTO · Idle"),
        TIMEOUT,
        "initial idle render",
    )?;

    pty.write_all(b"\x03")?;
    pty.wait_until(
        |p| p.screen().contents().contains("Press Ctrl+C again to exit"),
        TIMEOUT,
        "Press Ctrl+C again to exit notice",
    )?;

    pty.write_all(b"\x03")?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    let raw = pty.raw_output();
    let teardown = build_teardown_sequence(false, true);
    assert!(find_subslice(raw, ALT_SCREEN_ENTER).is_some());
    assert!(find_subslice(raw, &teardown).is_some());
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_dec_2026_balanced(raw);
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_5_ctrl_z_sigtstp_suspend_and_sigcont_resume() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "ctrl_z_supervisor",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    // Wait strictly for a complete `\n`-terminated `WPID <n>\n` control line.
    pty.wait_until(
        |p| find_complete_prefixed_line(&p.stderr_str(), "WPID ").is_some(),
        TIMEOUT,
        "complete supervisor WPID line",
    )?;
    let w_pid_raw: i32 = find_complete_prefixed_line(&pty.stderr_str(), "WPID ")
        .and_then(|s| s.trim().parse().ok())
        .ok_or("failed to parse worker PID")?;
    let worker_pid = Pid::from_raw(w_pid_raw).ok_or("invalid worker PID")?;
    pty.set_extra_pgid(worker_pid);

    pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("CTRL_Z_MARKER_OK"),
        TIMEOUT,
        "worker initial render in Alternate Screen",
    )?;
    assert!(!pty.is_cooked_termios()?);

    let before_suspend = pty.raw_output().len();
    pty.write_all(b"\x1a")?;

    // Wait strictly for a complete `\n`-terminated `STOPPED <sig>\n` line from `waitpid(WUNTRACED)`.
    pty.wait_until(
        |p| find_complete_prefixed_line(&p.stderr_str(), "STOPPED ").is_some(),
        TIMEOUT,
        "complete worker STOPPED line (WUNTRACED)",
    )?;
    let stop_sig: i32 = find_complete_prefixed_line(&pty.stderr_str(), "STOPPED ")
        .and_then(|s| s.trim().parse().ok())
        .ok_or("failed to parse stopping signal")?;
    assert_eq!(stop_sig, Signal::TSTP.as_raw());

    let teardown = build_teardown_sequence(false, true);
    pty.wait_until(
        |p| find_subslice(&p.raw_output()[before_suspend..], &teardown).is_some(),
        TIMEOUT,
        "teardown sequences emitted on suspend",
    )?;
    assert_vt100_restored(pty.screen());
    assert!(
        pty.is_cooked_termios()?,
        "termios must be cooked while stopped by SIGTSTP"
    );
    assert!(find_subslice(pty.raw_output(), KITTY_POP).is_none());

    // Resume worker via SIGCONT and verify Alternate Screen re-entry and clean redraw.
    let before_resume = pty.raw_output().len();
    PtyChild::send_signal_group(worker_pid, Signal::CONT)?;
    pty.wait_until(
        |p| {
            find_subslice(&p.raw_output()[before_resume..], ALT_SCREEN_ENTER).is_some()
                && p.screen().alternate_screen()
                && p.screen().contents().contains("CTRL_Z_MARKER_OK")
                && p.screen().contents().contains("AUTO · Ready")
        },
        TIMEOUT,
        "worker resumed into Alternate Screen after SIGCONT",
    )?;
    assert!(!pty.is_cooked_termios()?);

    // Exit cleanly via double-Ctrl+C and verify a second teardown fired after SIGCONT re-arm.
    pty.write_all(b"\x03")?;
    pty.wait_until(
        |p| p.screen().contents().contains("Press Ctrl+C again to exit"),
        TIMEOUT,
        "post-resume first ctrl-c",
    )?;
    pty.write_all(b"\x03")?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    assert!(
        find_subslice(&pty.raw_output()[before_resume..], &teardown).is_some(),
        "expected full teardown after SIGCONT re-arm on final exit"
    );
    assert_dec_2026_balanced(pty.raw_output());
    assert_vt100_restored(pty.screen());
    assert!(find_subslice(pty.raw_output(), KITTY_POP).is_none());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_6_sigterm_teardown_and_nonzero_exit() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "sigterm",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("SIGTERM_READY_OK"),
        TIMEOUT,
        "sigterm ready screen",
    )?;
    assert!(!pty.is_cooked_termios()?);

    pty.send_signal(Signal::TERM)?;
    let status = pty.wait_exit(TIMEOUT)?;
    let code = status.code().ok_or("expected clean non-zero exit code")?;
    assert_eq!(code, 128 + Signal::TERM.as_raw());

    let raw = pty.raw_output();
    let teardown = build_teardown_sequence(false, true);
    let teardown_pos = find_subslice(raw, &teardown).ok_or("missing teardown sequence")?;
    assert!(find_subslice(raw, DEC_2026_END).is_some());
    assert_eq!(count_subslice(raw, &teardown), 1);
    assert!(
        raw[teardown_pos + teardown.len()..].is_empty(),
        "expected zero bytes after teardown, got {} trailing bytes",
        raw.len() - (teardown_pos + teardown.len())
    );
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_dec_2026_balanced(raw);
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_6b_sigterm_during_active_streaming_emits_zero_post_teardown_bytes()
-> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "sigterm",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    pty.wait_until(
        |p| p.screen().alternate_screen() && p.screen().contents().contains("SIGTERM_READY_OK"),
        TIMEOUT,
        "sigterm streaming ready screen",
    )?;

    pty.write_all(b"stream\r")?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().alternate_screen()
                && text.contains("AUTO · Run ")
                && text.contains("STREAM_ACTIVE_")
        },
        TIMEOUT,
        "active streaming Phase::Running before SIGTERM",
    )?;
    assert!(!pty.is_cooked_termios()?);

    pty.send_signal(Signal::TERM)?;
    let status = pty.wait_exit(TIMEOUT)?;
    let code = status.code().ok_or("expected clean non-zero exit code")?;
    assert_eq!(code, 128 + Signal::TERM.as_raw());

    let raw = pty.raw_output();
    let teardown = build_teardown_sequence(false, true);
    let teardown_pos = find_subslice(raw, &teardown).ok_or("missing teardown sequence")?;
    let trailing = &raw[teardown_pos + teardown.len()..];
    assert_eq!(count_subslice(raw, &teardown), 1);
    assert!(
        trailing.is_empty(),
        "expected zero frame/escape bytes after teardown during active streaming, got {} bytes: {:?}",
        trailing.len(),
        String::from_utf8_lossy(trailing)
    );
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_dec_2026_balanced(raw);
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_7_synthetic_panic_restores_tty_before_redacted_payload() -> Result<(), Box<dyn Error>> {
    let secret = ["sk-", "ant-", "synth1234", "567890abcd"].concat();
    let teardown = build_teardown_sequence(false, true);

    // Part A: combined PTY stream (non-Kitty) proves teardown strictly BEFORE panic payload.
    let mut combined = PtyChild::spawn(&PtyConfig {
        scenario: "synthetic_panic",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Pty,
        kitty_supported: false,
    })?;
    assert_eq!(combined.wait_exit(TIMEOUT)?.code(), Some(101));

    let raw = combined.raw_output();
    let enter_pos = find_subslice(raw, ALT_SCREEN_ENTER).ok_or("missing ALT_SCREEN_ENTER")?;
    let teardown_pos = find_subslice(raw, &teardown).ok_or("missing teardown before panic")?;
    let panic_pos = find_subslice(raw, b"kalita panic").ok_or("missing panic output")?;
    assert!(enter_pos < teardown_pos);
    assert!(teardown_pos + teardown.len() <= panic_pos);
    assert_eq!(count_subslice(raw, &teardown), 1);
    assert!(find_subslice(raw, KITTY_POP).is_none());

    let after_teardown = &raw[teardown_pos + teardown.len()..];
    assert!(
        !after_teardown.contains(&0x1b),
        "raw ESC leaked in panic payload: {:?}",
        String::from_utf8_lossy(after_teardown)
    );
    assert!(find_subslice(after_teardown, b"[REDACTED]").is_some());
    assert!(find_subslice(raw, secret.as_bytes()).is_none());
    assert!(find_subslice(after_teardown, b"evil").is_none());
    assert_vt100_restored(combined.screen());
    assert!(combined.is_cooked_termios()?);

    // Part B: Kitty-enabled synthetic panic proves `\x1b[>1u` pushed on enter and
    // `\x1b[<u` popped EXACTLY ONCE across PanicHookGuard + unwinding TtySession::drop.
    let mut kitty_panic = PtyChild::spawn(&PtyConfig {
        scenario: "synthetic_panic",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Pty,
        kitty_supported: true,
    })?;
    assert_eq!(kitty_panic.wait_exit(TIMEOUT)?.code(), Some(101));
    let kitty_raw = kitty_panic.raw_output();
    let kitty_teardown = build_teardown_sequence(true, true);
    let kitty_td_pos =
        find_subslice(kitty_raw, &kitty_teardown).ok_or("missing kitty teardown before panic")?;
    let kitty_panic_pos =
        find_subslice(kitty_raw, b"kalita panic").ok_or("missing kitty panic output")?;
    assert!(find_subslice(kitty_raw, KITTY_PUSH_DISAMBIGUATE).is_some());
    assert!(kitty_td_pos + kitty_teardown.len() <= kitty_panic_pos);
    assert_eq!(count_subslice(kitty_raw, KITTY_POP), 1);
    assert_eq!(count_subslice(kitty_raw, &kitty_teardown), 1);
    assert_vt100_restored(kitty_panic.screen());
    assert!(kitty_panic.is_cooked_termios()?);

    // Part C: separate stderr pipe verifies sanitized/redacted panic goes cleanly to stderr.
    let mut split = PtyChild::spawn(&PtyConfig {
        scenario: "synthetic_panic",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;
    assert_eq!(split.wait_exit(TIMEOUT)?.code(), Some(101));

    let stderr_bytes = split.stderr_bytes();
    let stderr_text = split.stderr_str();
    assert!(stderr_text.contains("kalita panic"));
    assert!(stderr_text.contains("[REDACTED]"));
    assert!(!stderr_text.contains(&secret));
    assert!(!stderr_text.contains("evil"));
    assert!(!stderr_bytes.contains(&0x1b));
    assert!(stderr_bytes.len() <= MAX_PANIC_PAYLOAD_BYTES);
    assert!(find_subslice(split.raw_output(), &teardown).is_some());
    assert!(find_subslice(split.raw_output(), KITTY_POP).is_none());
    assert!(find_subslice(split.raw_output(), secret.as_bytes()).is_none());
    assert_vt100_restored(split.screen());
    assert!(split.is_cooked_termios()?);
    Ok(())
}
