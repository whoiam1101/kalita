/*!
 * Unit tests for `kalita-tui::runtime`: level-triggered `TtyReader` (wake,
 * park/double-park/unpark, shutdown-while-parked, `POLLIN | POLLHUP` EOF ->
 * `StdinClosed`, `> 1024`-byte burst/paste without stall), `InputParser`
 * (UTF-8 Cyrillic, C0, `Esc`, `Alt`, Bracketed Paste, CSI, Kitty CSI-u, SGR
 * mouse), no-op / critical event classification, and `process_msg` /
 * `handle_suspended_msg` state transitions.
 */
use super::*;
use crate::events::{ApprovalOutcome, ApprovalPromptDto, SessionMetaDto};
use input_parser::InputParser;
use kalita_core::ports::{Event as CoreEvent, Live};
use ratatui::crossterm::event::{
    KeyCode, KeyEvent, KeyEventKind, KeyEventState, KeyModifiers, MouseButton, MouseEvent,
    MouseEventKind,
};
use rustix::io::write as fd_write;
use std::{sync::mpsc, time::Duration};
use tty_reader::create_cloexec_pipe;

fn key_ev(code: KeyCode, modifiers: KeyModifiers) -> CrosstermEvent {
    CrosstermEvent::Key(KeyEvent {
        code,
        modifiers,
        kind: KeyEventKind::Press,
        state: KeyEventState::NONE,
    })
}

#[test]
fn tty_reader_wakes_parks_double_parks_unparks_and_handles_eof_cleanly() -> io::Result<()> {
    let (in_rd, in_wr) = create_cloexec_pipe()?;
    let (loop_tx, loop_rx) = mpsc::channel();
    let mut reader = TtyReader::spawn_with_fd(in_rd, loop_tx)?;

    // 1. Input while unparked arrives immediately.
    let _ = fd_write(&in_wr, b"a")?;
    let first = loop_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("received first byte");
    assert!(
        matches!(first, LoopMsg::Input(ev) if ev == key_ev(KeyCode::Char('a'), KeyModifiers::NONE))
    );

    // 2. Park (and idempotent second park) releases input_fd without consuming bytes.
    reader.park();
    reader.park();
    let _ = fd_write(&in_wr, b"b")?;
    assert!(
        loop_rx.recv_timeout(Duration::from_millis(60)).is_err(),
        "parked tty_reader must not read from input_fd"
    );

    // 3. Unpark resumes polling and delivers buffered byte.
    reader.unpark();
    let second = loop_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("received byte after unpark");
    assert!(
        matches!(second, LoopMsg::Input(ev) if ev == key_ev(KeyCode::Char('b'), KeyModifiers::NONE))
    );

    // 4. Closing write end with trailing byte triggers POLLIN | POLLHUP -> byte then StdinClosed.
    let _ = fd_write(&in_wr, b"z")?;
    drop(in_wr);
    let tail = loop_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("tail byte");
    assert!(
        matches!(tail, LoopMsg::Input(ev) if ev == key_ev(KeyCode::Char('z'), KeyModifiers::NONE))
    );
    let closed = loop_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("StdinClosed on EOF");
    assert!(matches!(closed, LoopMsg::StdinClosed));

    reader.shutdown();
    Ok(())
}

#[test]
fn tty_reader_handles_large_paste_burst_and_shutdown_while_parked() -> io::Result<()> {
    let (in_rd, in_wr) = create_cloexec_pipe()?;
    let (loop_tx, loop_rx) = mpsc::channel();
    let mut reader = TtyReader::spawn_with_fd(in_rd, loop_tx)?;

    // > 1024-byte bracketed paste burst must drain completely without spin or tail stall.
    let payload = "Привет-".repeat(400); // > 4 KiB multi-byte UTF-8
    let mut wire = Vec::with_capacity(payload.len() + 16);
    wire.extend_from_slice(b"\x1b[200~");
    wire.extend_from_slice(payload.as_bytes());
    wire.extend_from_slice(b"\x1b[201~");
    let writer_thread = std::thread::spawn(move || {
        let mut slice = wire.as_slice();
        while !slice.is_empty() {
            if let Ok(n) = fd_write(&in_wr, slice) {
                slice = &slice[n..];
            } else {
                break;
            }
        }
        in_wr
    });

    let msg = loop_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("complete paste event");
    assert!(matches!(msg, LoopMsg::Input(CrosstermEvent::Paste(ref s)) if s == &payload));

    let _in_wr = writer_thread.join().expect("writer thread");
    // Shutdown while parked must wake and join immediately.
    reader.park();
    reader.shutdown();
    Ok(())
}

#[test]
fn tty_reader_flushes_standalone_esc_after_short_timeout() -> io::Result<()> {
    let (in_rd, in_wr) = create_cloexec_pipe()?;
    let (loop_tx, loop_rx) = mpsc::channel();
    let mut reader = TtyReader::spawn_with_fd(in_rd, loop_tx)?;

    let _ = fd_write(&in_wr, b"\x1b")?;
    let msg = loop_rx
        .recv_timeout(Duration::from_secs(1))
        .expect("standalone Esc after 25ms");
    assert!(matches!(msg, LoopMsg::Input(ev) if ev == key_ev(KeyCode::Esc, KeyModifiers::NONE)));

    reader.shutdown();
    drop(in_wr);
    Ok(())
}

#[test]
fn input_parser_decodes_utf8_csi_kitty_mouse_and_split_paste() {
    let mut parser = InputParser::default();
    let mut out = Vec::new();

    // Split Cyrillic + C0 + Alt+Enter + SS3 F2 + CSI arrows/PgUp/Delete.
    let cyr = "Ж".as_bytes();
    parser.feed(&cyr[..1], &mut out);
    assert_eq!(out, Vec::<CrosstermEvent>::new());
    parser.feed(&cyr[1..], &mut out);
    parser.feed(
        b"\r\n\x03\x1b\r\x1bOQ\x1b[12~\x1b[1;3D\x1b[5~\x1b[3~",
        &mut out,
    );
    assert_eq!(out[0], key_ev(KeyCode::Char('Ж'), KeyModifiers::NONE));
    assert_eq!(out[1], key_ev(KeyCode::Enter, KeyModifiers::NONE));
    assert_eq!(out[2], key_ev(KeyCode::Char('j'), KeyModifiers::CONTROL));
    assert_eq!(out[3], key_ev(KeyCode::Char('c'), KeyModifiers::CONTROL));
    assert_eq!(out[4], key_ev(KeyCode::Enter, KeyModifiers::ALT));
    assert_eq!(out[5], key_ev(KeyCode::F(2), KeyModifiers::NONE));
    assert_eq!(out[6], key_ev(KeyCode::F(2), KeyModifiers::NONE));
    assert_eq!(out[7], key_ev(KeyCode::Left, KeyModifiers::ALT));
    assert_eq!(out[8], key_ev(KeyCode::PageUp, KeyModifiers::NONE));
    assert_eq!(out[9], key_ev(KeyCode::Delete, KeyModifiers::NONE));

    // Kitty CSI-u: Shift+Enter (`13;2u`), Repeat, Release, SUPER.
    out.clear();
    parser.feed(b"\x1b[13;2u\x1b[97;1:2u\x1b[97;1:3u\x1b[99;9u", &mut out);
    assert_eq!(out[0], key_ev(KeyCode::Enter, KeyModifiers::SHIFT));
    assert!(matches!(
        out[1],
        CrosstermEvent::Key(KeyEvent {
            code: KeyCode::Char('a'),
            kind: KeyEventKind::Repeat,
            ..
        })
    ));
    assert!(matches!(
        out[2],
        CrosstermEvent::Key(KeyEvent {
            code: KeyCode::Char('a'),
            kind: KeyEventKind::Release,
            ..
        })
    ));
    assert_eq!(out[3], key_ev(KeyCode::Char('c'), KeyModifiers::SUPER));

    // SGR mouse: wheel up, wheel down, left down, left up, motion.
    out.clear();
    parser.feed(
        b"\x1b[<64;10;5M\x1b[<65;10;5M\x1b[<0;3;4M\x1b[<0;3;4m\x1b[<35;1;1M",
        &mut out,
    );
    assert_eq!(
        out[0],
        CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollUp,
            column: 9,
            row: 4,
            modifiers: KeyModifiers::NONE,
        })
    );
    assert_eq!(
        out[1],
        CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::ScrollDown,
            column: 9,
            row: 4,
            modifiers: KeyModifiers::NONE,
        })
    );
    assert!(matches!(
        out[2],
        CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Down(MouseButton::Left),
            column: 2,
            row: 3,
            ..
        })
    ));
    assert!(matches!(
        out[3],
        CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            ..
        })
    ));
    assert!(matches!(
        out[4],
        CrosstermEvent::Mouse(MouseEvent {
            kind: MouseEventKind::Moved,
            ..
        })
    ));

    // Bracketed paste with end marker split across two chunks.
    out.clear();
    parser.feed(b"\x1b[200~hello\x1b[20", &mut out);
    assert_eq!(out, Vec::<CrosstermEvent>::new());
    parser.feed(b"1~x", &mut out);
    assert_eq!(out[0], CrosstermEvent::Paste("hello".to_owned()));
    assert_eq!(out[1], key_ev(KeyCode::Char('x'), KeyModifiers::NONE));
}

#[test]
fn critical_coalesceable_and_noop_classification_matches_spec() {
    assert!(is_noop_msg(&LoopMsg::Input(CrosstermEvent::FocusGained)));
    assert!(is_noop_msg(&LoopMsg::Input(CrosstermEvent::FocusLost)));
    assert!(is_noop_msg(&LoopMsg::Input(CrosstermEvent::Key(
        KeyEvent {
            code: KeyCode::Char('a'),
            modifiers: KeyModifiers::NONE,
            kind: KeyEventKind::Release,
            state: KeyEventState::NONE,
        }
    ))));
    assert!(is_noop_msg(&LoopMsg::Input(CrosstermEvent::Mouse(
        MouseEvent {
            kind: MouseEventKind::Moved,
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    ))));
    assert!(!is_critical_msg(&LoopMsg::Input(CrosstermEvent::Mouse(
        MouseEvent {
            kind: MouseEventKind::Up(MouseButton::Left),
            column: 0,
            row: 0,
            modifiers: KeyModifiers::NONE,
        }
    ))));

    assert!(!is_critical_msg(&LoopMsg::Ui(UiEvent::CommandOutput {
        ticket: 1,
        chunk: "line\n".to_owned(),
        truncated_bytes: 0,
    })));
    assert!(!is_critical_msg(&LoopMsg::Ui(UiEvent::Core(
        CoreEvent::Live(1, Live::Text("tok".to_owned()))
    ))));
    assert!(!is_critical_msg(&LoopMsg::Signal(TermSignal::Resize)));
    assert!(!is_critical_msg(&LoopMsg::Input(CrosstermEvent::Resize(
        100, 40
    ))));

    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::Core(
        CoreEvent::Live(1, Live::Reset)
    ))));
    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::Core(
        CoreEvent::Saved(Vec::new())
    ))));
    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::Core(
        CoreEvent::Problem("warn".to_owned())
    ))));
    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::ApprovalRequested(
        ApprovalPromptDto {
            approval_id: 1,
            ticket: 1,
            command: "ls".to_owned(),
            hidden_chars: false,
            reason: "manual".to_owned(),
            truncated: false,
        }
    ))));
    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::ApprovalResolved {
        approval_id: 1,
        outcome: ApprovalOutcome::AllowedOnce,
    })));
    assert!(is_critical_msg(&LoopMsg::Ui(UiEvent::SessionLoaded {
        meta: SessionMetaDto {
            model: "m".to_owned(),
            manual_mode: false,
            branch: None,
            turns_limit: 10,
            cost_limit: 1.0,
            window_limit: 1000,
            timeout_s: 30,
        },
        replay: Vec::new(),
    })));
    assert!(is_critical_msg(&LoopMsg::Input(key_ev(
        KeyCode::Char('x'),
        KeyModifiers::NONE
    ))));
    assert!(is_critical_msg(&LoopMsg::Signal(TermSignal::Terminate(15))));
    assert!(is_critical_msg(&LoopMsg::Signal(TermSignal::Cont)));
}

#[test]
fn process_msg_skips_noops_marks_coalesceable_and_handles_suspended_events() -> io::Result<()> {
    let (in_rd, _in_wr) = create_cloexec_pipe()?;
    let (loop_tx, loop_rx) = mpsc::channel();
    let mut reader = TtyReader::spawn_with_fd(in_rd, loop_tx)?;
    let (act_tx, _act_rx) = mpsc::channel();
    let mut tty = TtySession::with_fixed_viewport(80, 24)?;
    let mut state = UiState::new(TuiOptions::default());

    {
        let mut ctx = LoopCtx {
            tty: &mut tty,
            state: &mut state,
            tty_reader: &reader,
            loop_rx: &loop_rx,
            actions_tx: &act_tx,
            start: Instant::now(),
            last_render: Instant::now(),
            flags: LoopFlags {
                dirty: false,
                critical_pending: false,
                force_clear: false,
                suspended: false,
                ui_closed: false,
            },
        };

        // No-op mouse move must NOT mark dirty.
        assert_eq!(
            process_msg(
                LoopMsg::Input(CrosstermEvent::Mouse(MouseEvent {
                    kind: MouseEventKind::Moved,
                    column: 1,
                    row: 1,
                    modifiers: KeyModifiers::NONE,
                })),
                &mut ctx,
            ),
            StepOutcome::Continue
        );
        assert!(!ctx.flags.dirty);

        // Coalesceable resize sets dirty without critical_pending.
        assert_eq!(
            process_msg(LoopMsg::Input(CrosstermEvent::Resize(100, 30)), &mut ctx),
            StepOutcome::Continue
        );
        assert!(ctx.flags.dirty);
        assert!(!ctx.flags.critical_pending);

        // While suspended, background UiEvents fold cleanly and Terminate exits immediately.
        ctx.flags.suspended = true;
        assert_eq!(
            handle_suspended_msg(
                LoopMsg::Ui(UiEvent::Core(CoreEvent::Problem("bg notice".to_owned()))),
                &mut ctx,
            )?,
            None
        );
        assert_eq!(
            handle_suspended_msg(LoopMsg::Signal(TermSignal::Terminate(15)), &mut ctx)?,
            Some(TuiExit::Terminated(15))
        );
    }

    reader.shutdown();
    Ok(())
}
