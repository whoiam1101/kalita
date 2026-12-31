/*!
 * End-to-end interactive PTY smoke tests for the real `kalita` binary:
 * interactive Alternate Screen happy path against a loopback fake provider,
 * unfamiliar `.kalita/` `TrustPrompt` abort (`exit 2`, untrusted state preserved),
 * and `TERM=dumb` forced headless fallback inside a real PTY.
 */
mod tui_pty_support;

use kalita_host::{TrustStatus, TrustStore};
use kalita_tui::{ALT_SCREEN_ENTER, DEC_2026_BEGIN, KITTY_POP, build_teardown_sequence};
use std::{error::Error, fs, time::Duration};
use tui_pty_support::{
    KalitaPty, MockServer, PtyTestEnv, assert_vt100_restored, find_subslice, sse_anthropic_text,
};

const TIMEOUT: Duration = Duration::from_secs(15);

#[test]
fn interactive_tui_happy_path_over_pty_with_loopback_provider() -> Result<(), Box<dyn Error>> {
    let env = PtyTestEnv::new()?;
    let srv = MockServer::start(vec![sse_anthropic_text(
        "Hello from fake TUI provider!",
        "end_turn",
    )])?;
    env.write_mock_config(srv.base_url())?;

    let mut pty = KalitaPty::spawn(&env, &[], "xterm-256color", 100, 30)?;

    pty.wait_until(
        |p| {
            p.screen().alternate_screen()
                && p.screen().bracketed_paste()
                && p.screen().contents().contains("AUTO · Idle")
        },
        TIMEOUT,
        "initial Alternate Screen and AUTO status bar",
    )?;
    assert!(!pty.is_cooked_termios()?);

    pty.write_all(b"hello from pty\r")?;
    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            text.contains("Hello from fake TUI provider!") && text.contains("AUTO · Idle")
        },
        TIMEOUT,
        "streamed assistant reply in vt100",
    )?;

    // Exit cleanly via double-Ctrl+C and verify full TTY restoration.
    pty.write_all(b"\x03")?;
    pty.wait_until(
        |p| p.screen().contents().contains("Press Ctrl+C again to exit"),
        TIMEOUT,
        "first Ctrl+C exit prompt",
    )?;
    pty.write_all(b"\x03")?;

    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    let raw = pty.raw_output();
    let teardown = build_teardown_sequence(false, true);
    assert!(find_subslice(raw, ALT_SCREEN_ENTER).is_some());
    assert!(find_subslice(raw, &teardown).is_some());
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].raw_headers.starts_with("POST /v1/messages "));
    assert!(reqs[0].body.contains("hello from pty"));
    Ok(())
}

#[test]
fn interactive_unfamiliar_kalita_trust_prompt_abort_exits_2_without_recording_trust()
-> Result<(), Box<dyn Error>> {
    let env = PtyTestEnv::new()?;
    let srv = MockServer::start(vec![])?;
    env.write_mock_config(srv.base_url())?;

    // Pre-create an untrusted project `.kalita/config.toml`.
    fs::create_dir_all(env.project.join(".kalita"))?;
    fs::write(
        env.project.join(".kalita").join("config.toml"),
        "mode = \"manual\"\n",
    )?;

    let mut pty = KalitaPty::spawn(&env, &[], "xterm-256color", 100, 30)?;

    pty.wait_until(
        |p| {
            let text = p.screen().contents();
            p.screen().alternate_screen()
                && text.contains("UNFAMILIAR .kalita/ DIRECTORY")
                && text.contains("config.toml")
        },
        TIMEOUT,
        "TrustPrompt overlay for unfamiliar .kalita/",
    )?;
    assert!(!pty.is_cooked_termios()?);

    // Abort trust confirmation -> exit 2, restore TTY, never record repo trust.
    pty.write_all(b"a")?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(2));

    let raw = pty.raw_output();
    let teardown = build_teardown_sequence(false, true);
    assert!(find_subslice(raw, ALT_SCREEN_ENTER).is_some());
    assert!(find_subslice(raw, &teardown).is_some());
    assert!(find_subslice(raw, KITTY_POP).is_none());
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);

    let trust_status = TrustStore::new(env.trust_store_path())?.check(&env.project)?;
    assert!(
        matches!(trust_status, TrustStatus::Untrusted(_)),
        "aborted repo must remain untrusted, got {trust_status:?}"
    );
    assert!(!env.project.join(".kalita/sessions").exists());
    assert!(srv.finish().is_empty());
    Ok(())
}

#[test]
fn term_dumb_inside_real_pty_falls_back_to_headless_mode() -> Result<(), Box<dyn Error>> {
    let env = PtyTestEnv::new()?;
    let srv = MockServer::start(vec![sse_anthropic_text(
        "dumb term headless reply",
        "end_turn",
    )])?;
    env.write_mock_config(srv.base_url())?;

    let mut pty = KalitaPty::spawn(&env, &["hello"], "dumb", 80, 24)?;
    let status = pty.wait_exit(TIMEOUT)?;
    assert_eq!(status.code(), Some(0));

    let raw = pty.raw_output();
    assert!(
        find_subslice(raw, ALT_SCREEN_ENTER).is_none(),
        "TERM=dumb must never enter Alternate Screen"
    );
    assert!(
        find_subslice(raw, DEC_2026_BEGIN).is_none(),
        "TERM=dumb must never emit DEC 2026 frames"
    );
    let output_text = String::from_utf8_lossy(raw);
    assert!(
        output_text.contains("dumb term headless reply"),
        "expected headless answer in output: {output_text:?}"
    );
    assert_vt100_restored(pty.screen());
    assert!(pty.is_cooked_termios()?);

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 1);
    assert!(reqs[0].raw_headers.starts_with("POST /v1/messages "));
    assert!(reqs[0].body.contains("hello"));
    Ok(())
}
