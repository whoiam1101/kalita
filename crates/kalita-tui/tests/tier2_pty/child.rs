/*!
 * Child-process scenario dispatcher, shared record fixtures, and stream/input
 * scenarios (1–3) invoked via self-re-exec by `tier2_pty.rs`.
 */
use super::child_lifecycle;
use kalita_core::{
    Call, Finish, Json, Record, Reply, Session, Usage, VERSION,
    ports::{Event as CoreEvent, Live},
};
use kalita_tui::{
    ApprovalPromptDto, SessionMetaDto, TrustPromptDto, TuiExit, TuiOptions, UiAction, UiEvent,
    run_tui,
};
use std::{
    env,
    io::{self, Write},
    process,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

/// Dispatch the requested `KALITA_TUI_PTY_SCENARIO` and terminate the child
/// process directly via `process::exit` so libtest emits no post-teardown noise.
pub fn dispatch_from_env() {
    let scenario = env::var("KALITA_TUI_PTY_SCENARIO").unwrap_or_default();
    let code = match scenario.as_str() {
        "resize_storm" => run_resize_storm(),
        "bracketed_paste" => run_bracketed_paste(),
        "bash_flood" => run_bash_flood(),
        "normal_exit" => child_lifecycle::run_normal_exit(),
        "double_ctrl_c" => child_lifecycle::run_double_ctrl_c(),
        "ctrl_z_supervisor" => child_lifecycle::run_ctrl_z_supervisor(),
        "ctrl_z_worker" => child_lifecycle::run_ctrl_z_worker(),
        "sigterm" => child_lifecycle::run_sigterm(),
        "synthetic_panic" => child_lifecycle::run_synthetic_panic(),
        other => {
            let _ = writeln!(io::stderr(), "unknown PTY scenario: {other}");
            2
        }
    };
    process::exit(code);
}

pub(super) fn default_meta(manual_mode: bool) -> SessionMetaDto {
    SessionMetaDto {
        model: "claude-test".to_owned(),
        manual_mode,
        branch: Some("main".to_owned()),
        turns_limit: 40,
        cost_limit: 5.0,
        window_limit: 200_000,
        timeout_s: 60,
    }
}

pub(super) fn sample_session() -> Session {
    Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "claude-test".to_owned(),
        root: "/tmp/kalita-pty-test".to_owned(),
        system: "test system".to_owned(),
        tool: Json::String("bash".to_owned()),
        parent: None,
    }
}

pub(super) fn user_rec(text: &str, at: u64) -> Record {
    Record::User {
        text: text.to_owned(),
        item: Json::String(text.to_owned()),
        human: true,
        at,
    }
}

fn bash_reply(text: &str, call_id: &str, cmd: &str, label: &str) -> Record {
    Record::Reply(Reply {
        items: vec![Json::String(text.to_owned())],
        text: text.to_owned(),
        calls: vec![Call {
            id: call_id.to_owned(),
            command: Ok(cmd.to_owned()),
            timeout_s: None,
            label: Some(label.to_owned()),
        }],
        finish: Finish::Complete,
        usage: Usage {
            input: 1_000,
            output: 100,
            cached: 800,
            cache_write: 0,
            context: 1_100,
            cost: Some(0.02),
        },
    })
}

fn run_resize_storm() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let stop = Arc::new(AtomicBool::new(false));
    let switch_to_cmd = Arc::new(AtomicBool::new(false));

    let stop_prod = Arc::clone(&stop);
    let sw_prod = Arc::clone(&switch_to_cmd);
    let prod_tx = ui_tx.clone();
    let producer = thread::spawn(move || {
        let _ = prod_tx.send(UiEvent::SessionLoaded {
            meta: default_meta(false),
            replay: vec![
                Record::Open(sample_session()),
                user_rec("resize storm test", 10),
                Record::Ask {
                    ticket: 0,
                    meter: None,
                },
            ],
        });

        let mut delta_idx = 0u64;
        while !stop_prod.load(Ordering::Acquire) && !sw_prod.load(Ordering::Acquire) {
            let chunk = format!("LIVE_STREAM_ALPHA_{delta_idx:03} ");
            if prod_tx
                .send(UiEvent::Core(CoreEvent::Live(0, Live::Text(chunk))))
                .is_err()
            {
                return;
            }
            delta_idx += 1;
            thread::sleep(Duration::from_millis(15));
        }
        if stop_prod.load(Ordering::Acquire) {
            return;
        }

        let _ = prod_tx.send(UiEvent::Core(CoreEvent::Saved(vec![
            bash_reply(
                "ASSISTANT_SUMMARY_OK",
                "c_resize",
                "cargo test",
                "cargo test",
            ),
            Record::Begin {
                ticket: 1,
                out: "out/resize.txt".to_owned(),
            },
        ])));

        let mut line = 0u64;
        while !stop_prod.load(Ordering::Acquire) {
            let chunk = format!("CMD_OUT_LINE_{line:04}\n");
            if prod_tx
                .send(UiEvent::CommandOutput {
                    ticket: 1,
                    chunk,
                    truncated_bytes: 0,
                })
                .is_err()
            {
                return;
            }
            line += 1;
            thread::sleep(Duration::from_millis(15));
        }
    });

    let stop_act = Arc::clone(&stop);
    let sw_act = Arc::clone(&switch_to_cmd);
    let act_thread = thread::spawn(move || {
        let _keep_tx = ui_tx;
        while let Ok(action) = act_rx.recv() {
            match action {
                UiAction::SubmitText { text } if text.trim() == "next" => {
                    sw_act.store(true, Ordering::Release);
                }
                UiAction::Quit => {
                    stop_act.store(true, Ordering::Release);
                    break;
                }
                _ => {}
            }
        }
        stop_act.store(true, Ordering::Release);
    });

    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    stop.store(true, Ordering::Release);
    let _ = producer.join();
    let _ = act_thread.join();
    exit_code_from_tui(&res)
}

fn run_bracketed_paste() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();

    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(true),
        replay: vec![Record::Open(sample_session())],
    });
    let _ = ui_tx.send(UiEvent::ApprovalRequested(ApprovalPromptDto {
        approval_id: 101,
        ticket: 7,
        command: "rm -rf /tmp/demo".to_owned(),
        hidden_chars: false,
        reason: "manual approval required".to_owned(),
        truncated: false,
    }));

    let act_thread = thread::spawn(move || {
        let mut stderr = io::stderr();
        while let Ok(action) = act_rx.recv() {
            match action {
                UiAction::SubmitText { text } => {
                    let escaped = text.replace('\n', "\\n");
                    let _ = writeln!(stderr, "ACTION:SUBMIT:{escaped}");
                    let _ = stderr.flush();
                }
                UiAction::Approve {
                    approval_id,
                    decision,
                } => {
                    let _ = writeln!(stderr, "ACTION:APPROVE:{approval_id}:{decision:?}");
                    let _ = stderr.flush();
                    let _ = ui_tx.send(UiEvent::TrustPrompt(TrustPromptDto {
                        repo_path: "/tmp/untrusted-repo".to_owned(),
                        entries: vec!["config.toml".to_owned()],
                        config_summary: "Unfamiliar project config".to_owned(),
                    }));
                }
                UiAction::TrustDecision(choice) => {
                    let _ = writeln!(stderr, "ACTION:TRUST:{choice:?}");
                    let _ = stderr.flush();
                    drop(ui_tx);
                    break;
                }
                UiAction::Quit => {
                    drop(ui_tx);
                    break;
                }
                _ => {}
            }
        }
    });

    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    let _ = act_thread.join();
    exit_code_from_tui(&res)
}

fn run_bash_flood() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let interrupted = Arc::new(AtomicBool::new(false));

    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(false),
        replay: vec![
            Record::Open(sample_session()),
            user_rec("run flood", 10),
            Record::Ask {
                ticket: 0,
                meter: None,
            },
            bash_reply("running flood", "c_flood", "yes | flood", "flood"),
            Record::Begin {
                ticket: 1,
                out: "out/flood.txt".to_owned(),
            },
        ],
    });

    let int_prod = Arc::clone(&interrupted);
    let prod_tx = ui_tx.clone();
    let producer = thread::spawn(move || pump_flood_chunks(&prod_tx, &int_prod));

    let int_act = Arc::clone(&interrupted);
    let act_thread = thread::spawn(move || {
        let mut stderr = io::stderr();
        while let Ok(action) = act_rx.recv() {
            if action == UiAction::Interrupt {
                int_act.store(true, Ordering::Release);
                let _ = writeln!(stderr, "ACTION:INTERRUPT");
                let _ = stderr.flush();
                drop(ui_tx);
                break;
            }
            if action == UiAction::Quit {
                int_act.store(true, Ordering::Release);
                drop(ui_tx);
                break;
            }
        }
    });

    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    interrupted.store(true, Ordering::Release);
    let _ = producer.join();
    let _ = act_thread.join();
    exit_code_from_tui(&res)
}

fn pump_flood_chunks(prod_tx: &mpsc::Sender<UiEvent>, interrupted: &AtomicBool) {
    // Split every hostile escape class right across consecutive `CommandOutput`
    // chunk boundaries: OSC 52 (`\x1b]52;c;` | `evil\x07`), CSI erase
    // (`\x1b[2` | `J`), cursor jump (`\x1b[999;` | `999H`), 8-bit C1 CSI
    // (`\u{009b}3` | `1m`), and BiDi override (`\u{202e}`).
    let pad = "x".repeat(3600);
    let chunks = [
        format!("{pad} \x1b]52;c;"),
        "evil\x07 \x1b[2".to_owned(),
        "J \x1b[999;".to_owned(),
        "999H \u{009b}3".to_owned(),
        "1m \u{202e}bidi FLOOD_VISIBLE_OK\n".to_owned(),
    ];

    let target_bytes = 2 * 1024 * 1024 + 65_536;
    let mut sent = 0usize;
    while sent < target_bytes && !interrupted.load(Ordering::Acquire) {
        for chunk in &chunks {
            if prod_tx
                .send(UiEvent::CommandOutput {
                    ticket: 1,
                    chunk: chunk.clone(),
                    truncated_bytes: 0,
                })
                .is_err()
            {
                return;
            }
            sent += chunk.len();
        }
    }

    let mut stderr = io::stderr();
    let line = format!("FLOOD_SENT:{sent}\n");
    let _ = stderr.write_all(line.as_bytes());
    let _ = stderr.flush();

    // Keep dripping split hostile chunks ending with `FLOOD_VISIBLE_OK` so the
    // live preview continues displaying post-2MiB sanitized lines until `Esc`.
    let tail_chunks = [
        "tail \x1b]52;c;",
        "evil\x07 \x1b[2",
        "J \x1b[999;",
        "999H \u{009b}3",
        "1m \u{202e}bidi FLOOD_VISIBLE_OK\n",
    ];
    while !interrupted.load(Ordering::Acquire) {
        for chunk in tail_chunks {
            if prod_tx
                .send(UiEvent::CommandOutput {
                    ticket: 1,
                    chunk: chunk.to_owned(),
                    truncated_bytes: 0,
                })
                .is_err()
            {
                return;
            }
        }
        thread::sleep(Duration::from_millis(10));
    }
}

pub(super) fn exit_code_from_tui(res: &io::Result<TuiExit>) -> i32 {
    match res {
        Ok(TuiExit::Quit | TuiExit::ChannelClosed) => 0,
        Ok(TuiExit::Terminated(sig)) => 128 + *sig,
        Err(_) => 1,
    }
}
