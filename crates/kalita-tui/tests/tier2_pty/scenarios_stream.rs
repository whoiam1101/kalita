/*!
 * Tier-2 PTY scenarios 1–3 for `kalita-tui`:
 * 1. `SIGWINCH` resize storm (`140x40 -> 50x15 -> 20x5 -> 120x35`) during streaming;
 * 2. Real Bracketed Paste (`\x1b[200~...\x1b[201~`) and pastejacking defense;
 * 3. Multi-MiB `bash` output flood with split ESC/OSC 52 and responsive `Esc`.
 */
use super::{
    harness::{PtyChild, PtyConfig, StderrMode},
    pty_io::{assert_dec_2026_balanced, assert_vt100_restored, find_subslice},
};
use kalita_tui::{ALT_SCREEN_ENTER, DEC_2026_END, KITTY_POP, build_teardown_sequence};
use std::{error::Error, time::Duration};

const TIMEOUT: Duration = Duration::from_secs(10);

#[test]
fn scenario_1_sigwinch_resize_storm_during_streaming() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "resize_storm",
        cols: 140,
        rows: 40,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    // Wait for initial live assistant streaming at 140x40.
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().alternate_screen()
                && text.contains("LIVE_STREAM_ALPHA_")
                && text.contains("AUTO · Ask")
        },
        TIMEOUT,
        "140x40 live streaming",
    )?;

    // Resize 140x40 -> 50x15 during active Live::Text streaming; compact layout (< 20 rows)
    // omits decorative `─` separators.
    pty.resize(50, 15)?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().size() == (15, 50)
                && !text.contains('─')
                && text.contains("LIVE_STREAM_ALPHA_")
                && text.contains("AUTO · Ask")
        },
        TIMEOUT,
        "50x15 compact live streaming",
    )?;

    // Transition into active bash CommandOutput streaming and verify at 50x15.
    pty.write_all(b"next\r")?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            !text.contains('─') && text.contains("CMD_OUT_LINE_") && text.contains("AUTO · Run")
        },
        TIMEOUT,
        "50x15 command output streaming",
    )?;

    // Verify full tiny-pane message at 40x5 (height < 6) and narrowest 20x5 degradation
    // with a fresh DEC 2026 frame emitted strictly after resizing to 20x5.
    pty.resize(40, 5)?;
    pty.wait_until(
        |p| p.screen().contents().contains("window too small"),
        TIMEOUT,
        "40x5 tiny-pane window too small",
    )?;

    let before_20x5 = pty.raw_output().len();
    pty.resize(20, 5)?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            find_subslice(&p.raw_output()[before_20x5..], DEC_2026_END).is_some()
                && p.screen().size() == (5, 20)
                && text.contains("AUTO · Run · window")
        },
        TIMEOUT,
        "20x5 tiny-pane degradation frame",
    )?;

    // Final resize 20x5 -> 120x35: recovers cleanly with zero manual Ctrl+L and one status row.
    pty.resize(120, 35)?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().size() == (35, 120)
                && !text.contains("window too small")
                && text.contains("ASSISTANT_SUMMARY_OK")
                && text.contains("CMD_OUT_LINE_")
                && text.lines().filter(|l| l.contains("AUTO · Run")).count() == 1
                && text.contains("claude-test · main")
        },
        TIMEOUT,
        "120x35 recovered stream and single status bar row",
    )?;

    // Exit cleanly via double-Ctrl+C and verify balanced DEC 2026 across all frames.
    pty.write_all(b"\x03")?;
    pty.wait_until(
        |p| p.screen().contents().contains("Press Ctrl+C again to exit"),
        TIMEOUT,
        "first ctrl-c notice",
    )?;
    pty.write_all(b"\x03")?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));
    assert_dec_2026_balanced(pty.raw_output());
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_2_real_bracketed_paste_and_pastejacking_defense() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "bracketed_paste",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    // Wait for non-stealing approval banner while Composer retains focus and Bracketed Paste is on.
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().alternate_screen()
                && p.screen().bracketed_paste()
                && text.contains("[APPROVAL 1/1]")
                && text.contains("MANUAL [!1]")
        },
        TIMEOUT,
        "initial composer with Bracketed Paste enabled and approval banner",
    )?;

    // Send a 16-line Bracketed Paste payload into Composer -> folds to chip, no premature submit.
    let lines: Vec<String> = (1..=16).map(|i| format!("paste-line-{i:02}")).collect();
    let payload = lines.join("\n");
    let expected_escaped = lines.join("\\n");
    let mut paste_seq = Vec::new();
    paste_seq.extend_from_slice(b"\x1b[200~");
    paste_seq.extend_from_slice(payload.as_bytes());
    paste_seq.extend_from_slice(b"\x1b[201~");
    pty.write_all(&paste_seq)?;

    pty.wait_until(
        |p| p.screen().contents().contains("[pasted 16 lines]"),
        TIMEOUT,
        "composer paste chip",
    )?;
    assert!(
        !pty.stderr_str().contains("ACTION:SUBMIT:"),
        "bracketed paste must not prematurely submit: {}",
        pty.stderr_str()
    );

    // Press Enter -> full 16-line text arrives in UiAction::SubmitText.
    pty.write_all(b"\r")?;
    pty.wait_until(
        |p| {
            p.stderr_str()
                .contains(&format!("ACTION:SUBMIT:{expected_escaped}\n"))
        },
        TIMEOUT,
        "full 16-line SubmitText action",
    )?;

    // Open ApprovalReview with Ctrl+R, attempt pastejacking `y`, then confirm normal `n` works.
    pty.write_all(b"\x12")?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            text.contains("[y] allow once") && text.contains("rm -rf /tmp/demo")
        },
        TIMEOUT,
        "ApprovalReview opened via Ctrl+R",
    )?;
    // FIFO proof: bracketed paste `y` arrives strictly before plain `n`.
    pty.write_all(b"\x1b[200~y\x1b[201~n")?;
    pty.wait_until(
        |p| p.stderr_str().contains("ACTION:APPROVE:101:Deny\n"),
        TIMEOUT,
        "approval Deny after ignored bracketed paste",
    )?;
    assert!(
        !pty.stderr_str().contains("AllowOnce"),
        "pastejacking in ApprovalReview must never emit AllowOnce: {}",
        pty.stderr_str()
    );

    // Child emits TrustPrompt upon approval resolution; attempt pastejacking `o`,
    // then confirm normal `a` aborts cleanly.
    pty.wait_until(
        |p| {
            p.screen()
                .contents()
                .contains("UNFAMILIAR .kalita/ DIRECTORY")
        },
        TIMEOUT,
        "TrustPrompt modal rendered",
    )?;
    pty.write_all(b"\x1b[200~o\x1b[201~a")?;
    pty.wait_until(
        |p| p.stderr_str().contains("ACTION:TRUST:Abort\n"),
        TIMEOUT,
        "trust Abort after ignored bracketed paste",
    )?;
    assert!(
        !pty.stderr_str().contains("TrustOnce"),
        "pastejacking in TrustPrompt must never emit TrustOnce: {}",
        pty.stderr_str()
    );

    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}

#[test]
fn scenario_3_multimb_bash_flood_sanitization_and_responsive_esc() -> Result<(), Box<dyn Error>> {
    let mut pty = PtyChild::spawn(&PtyConfig {
        scenario: "bash_flood",
        cols: 100,
        rows: 30,
        stderr_mode: StderrMode::Piped,
        kitty_supported: false,
    })?;

    // Wait until >= 2 MiB of split-hostile CommandOutput has been pumped AND rendered live.
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.stderr_str().contains("FLOOD_SENT:")
                && p.screen().alternate_screen()
                && text.contains("FLOOD_VISIBLE_OK")
                && text.contains("[truncated]")
        },
        TIMEOUT,
        "2 MiB bash flood ingested and rendered live",
    )?;

    // Assert live Alternate Screen contents BEFORE exit/teardown switches back to main screen.
    assert!(pty.screen().alternate_screen());
    assert!(find_subslice(pty.raw_output(), b"FLOOD_VISIBLE_OK").is_some());
    let live_screen = pty.screen().contents();
    assert!(live_screen.contains("FLOOD_VISIBLE_OK"));
    assert!(!live_screen.contains("evil"));
    assert!(!live_screen.contains('\u{202e}'));
    assert!(!live_screen.contains('\x1b'));
    assert!(!live_screen.contains("31m"));

    // Send standalone Esc (0x1b) over PTY and assert prompt UiAction::Interrupt delivery.
    pty.write_all(b"\x1b")?;
    pty.wait_until(
        |p| p.stderr_str().contains("ACTION:INTERRUPT\n"),
        Duration::from_secs(3),
        "responsive Esc -> UiAction::Interrupt",
    )?;

    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    // Verify >= 2 MiB was pumped into CommandOutput.
    let sent_bytes: usize = pty
        .stderr_str()
        .split_inclusive('\n')
        .filter_map(|line| line.strip_suffix('\n'))
        .find_map(|line| line.strip_prefix("FLOOD_SENT:"))
        .and_then(|n| n.parse().ok())
        .unwrap_or(0);
    assert!(
        sent_bytes >= 2 * 1024 * 1024,
        "expected >= 2 MiB flooded, got {sent_bytes}"
    );

    // Zero raw OSC 52, erase screen, cursor jump, BiDi, or C1 CSI leaked to PTY output.
    let raw = pty.raw_output();
    assert!(find_subslice(raw, ALT_SCREEN_ENTER).is_some());
    assert!(
        find_subslice(raw, b"\x1b]52;").is_none(),
        "raw OSC 52 leaked into PTY output"
    );
    assert!(
        find_subslice(raw, b"\x1b[2J").is_none(),
        "raw CSI 2J erase leaked into PTY output"
    );
    assert!(
        find_subslice(raw, b"\x1b[999;999H").is_none(),
        "raw cursor jump leaked into PTY output"
    );
    assert!(
        find_subslice(raw, b"evil").is_none(),
        "OSC 52 payload leaked into PTY output"
    );
    assert!(
        find_subslice(raw, "\u{202e}".as_bytes()).is_none(),
        "BiDi override leaked into PTY output"
    );
    assert!(
        find_subslice(raw, "\u{009b}".as_bytes()).is_none(),
        "8-bit C1 CSI leaked into PTY output"
    );

    // Coalescing + bounded CommandRing keep emitted PTY bytes far below the 2 MiB flood.
    assert!(
        raw.len() < 1024 * 1024,
        "expected bounded PTY output (< 1 MiB for >= 2 MiB flood), got {} bytes",
        raw.len()
    );
    let expected_teardown = build_teardown_sequence(false, true);
    assert!(find_subslice(raw, &expected_teardown).is_some());
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_dec_2026_balanced(raw);
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);
    Ok(())
}
