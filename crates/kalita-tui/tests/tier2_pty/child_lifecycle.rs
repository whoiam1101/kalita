/*!
 * Child-process lifecycle scenarios (4–7) for the Tier-2 PTY suite: normal
 * exit, double-`Ctrl+C`, supervised `Ctrl+Z` (`SIGTSTP`/`SIGCONT`), `SIGTERM`,
 * and synthetic panic restoration.
 */
use super::child::{default_meta, exit_code_from_tui, sample_session, user_rec};
use kalita_core::{Call, Finish, Json, Record, Reply, Usage, ports::Event as CoreEvent};
use kalita_tui::{PanicHookGuard, TtySession, TuiExit, TuiOptions, UiAction, UiEvent, run_tui};
use rustix::{
    fd::AsFd,
    io::Errno,
    process::{Pid, WaitOptions, setpgid, waitpid},
};
use std::{
    env,
    io::{self, Write},
    panic::{self, AssertUnwindSafe},
    process::{self, Command, Stdio},
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::Duration,
};

pub(super) fn run_normal_exit() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(false),
        replay: vec![Record::Open(sample_session())],
    });
    let act_thread = thread::spawn(move || {
        while let Ok(action) = act_rx.recv() {
            if matches!(action, UiAction::SubmitText { .. } | UiAction::Quit) {
                drop(ui_tx);
                break;
            }
        }
    });
    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    let _ = act_thread.join();
    match res {
        Ok(TuiExit::ChannelClosed) => 0,
        Ok(TuiExit::Quit) => 3,
        Ok(TuiExit::Terminated(sig)) => 128 + sig,
        Err(_) => 1,
    }
}

pub(super) fn run_double_ctrl_c() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(false),
        replay: vec![Record::Open(sample_session())],
    });
    let act_thread = thread::spawn(move || {
        let _keep = ui_tx;
        while let Ok(action) = act_rx.recv() {
            if action == UiAction::Quit {
                break;
            }
        }
    });
    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    let _ = act_thread.join();
    match res {
        Ok(TuiExit::Quit) => 0,
        Ok(TuiExit::ChannelClosed) => 3,
        Ok(TuiExit::Terminated(sig)) => 128 + sig,
        Err(_) => 1,
    }
}

/// Session leader spawned inside `ProcessSession`; launches `ctrl_z_worker` in
/// the same session (which calls `setpgid(0, 0)` so its process group is NOT
/// orphaned and real `SIGTSTP` genuinely stops it) and reports `WUNTRACED`
/// stops over the supervisor's `stderr` control pipe.
pub(super) fn run_ctrl_z_supervisor() -> i32 {
    let Ok(exe) = env::current_exe() else {
        return 1;
    };
    let Ok(slave_in) = io::stdin().as_fd().try_clone_to_owned() else {
        return 1;
    };
    let Ok(slave_out) = io::stdout().as_fd().try_clone_to_owned() else {
        return 1;
    };
    let Ok(slave_err) = io::stdout().as_fd().try_clone_to_owned() else {
        return 1;
    };

    let mut cmd = Command::new(exe);
    cmd.args([
        "--exact",
        "pty_child_entrypoint",
        "--ignored",
        "--nocapture",
        "--test-threads=1",
    ])
    .env("KALITA_TUI_PTY_SCENARIO", "ctrl_z_worker")
    .stdin(Stdio::from(slave_in))
    .stdout(Stdio::from(slave_out))
    .stderr(Stdio::from(slave_err));

    let Ok(worker) = cmd.spawn() else {
        return 1;
    };
    let Some(w_pid) = i32::try_from(worker.id()).ok().and_then(Pid::from_raw) else {
        return 1;
    };

    let mut ctrl = io::stderr();
    let wpid_line = format!("WPID {}\n", w_pid.as_raw_nonzero().get());
    let _ = ctrl.write_all(wpid_line.as_bytes());
    let _ = ctrl.flush();

    loop {
        match waitpid(Some(w_pid), WaitOptions::UNTRACED) {
            Ok(Some((_, status))) => {
                if status.stopped() {
                    let sig = status.stopping_signal().unwrap_or(0);
                    let stop_line = format!("STOPPED {sig}\n");
                    let _ = ctrl.write_all(stop_line.as_bytes());
                    let _ = ctrl.flush();
                } else if status.exited() {
                    return status.exit_status().unwrap_or(1);
                } else if status.signaled() {
                    return 128 + status.terminating_signal().unwrap_or(1);
                }
            }
            Ok(None) | Err(Errno::INTR) => {}
            Err(_) => return 1,
        }
    }
}

pub(super) fn run_ctrl_z_worker() -> i32 {
    // Move into our own process group inside the supervisor's session so our
    // group is non-orphaned and POSIX kernel delivers `SIGTSTP` stop cleanly.
    if setpgid(None, None).is_err() {
        return 1;
    }
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(false),
        replay: vec![
            Record::Open(sample_session()),
            user_rec("CTRL_Z_MARKER_OK", 10),
        ],
    });
    let act_thread = thread::spawn(move || {
        let _keep = ui_tx;
        while let Ok(action) = act_rx.recv() {
            if action == UiAction::Quit {
                break;
            }
        }
    });
    let res = run_tui(TuiOptions::default(), ui_rx, act_tx);
    let _ = act_thread.join();
    exit_code_from_tui(&res)
}

pub(super) fn run_sigterm() -> i32 {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let _ = ui_tx.send(UiEvent::SessionLoaded {
        meta: default_meta(false),
        replay: vec![
            Record::Open(sample_session()),
            user_rec("SIGTERM_READY_OK", 10),
        ],
    });
    let streaming = Arc::new(AtomicBool::new(false));
    let stop = Arc::new(AtomicBool::new(false));

    let stream_prod = Arc::clone(&streaming);
    let stop_prod = Arc::clone(&stop);
    let prod_tx = ui_tx.clone();
    let producer = thread::spawn(move || {
        while !stream_prod.load(Ordering::Acquire) {
            if stop_prod.load(Ordering::Acquire) {
                return;
            }
            thread::sleep(Duration::from_millis(2));
        }
        let reply = Record::Reply(Reply {
            items: vec![Json::String("streaming".to_owned())],
            text: "streaming".to_owned(),
            calls: vec![Call {
                id: "c_sigterm".to_owned(),
                command: Ok("stream_loop".to_owned()),
                timeout_s: None,
                label: Some("stream_loop".to_owned()),
            }],
            finish: Finish::Complete,
            usage: Usage::default(),
        });
        if prod_tx
            .send(UiEvent::Core(CoreEvent::Saved(vec![
                Record::Ask {
                    ticket: 0,
                    meter: None,
                },
                reply,
                Record::Begin {
                    ticket: 1,
                    out: "out/sigterm.txt".to_owned(),
                },
            ])))
            .is_err()
        {
            return;
        }
        let mut idx = 0u64;
        while !stop_prod.load(Ordering::Acquire) {
            let chunk = format!("STREAM_ACTIVE_{idx:04}\n");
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
            idx += 1;
            thread::sleep(Duration::from_millis(2));
        }
    });

    let stream_act = Arc::clone(&streaming);
    let stop_act = Arc::clone(&stop);
    let act_thread = thread::spawn(move || {
        let _keep = ui_tx;
        while let Ok(action) = act_rx.recv() {
            if matches!(action, UiAction::SubmitText { ref text } if text.trim() == "stream") {
                stream_act.store(true, Ordering::Release);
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

pub(super) fn run_synthetic_panic() -> i32 {
    let secret = ["sk-", "ant-", "synth1234", "567890abcd"].concat();
    let payload = format!("synthetic boom {secret} \x1b]52;c;evil\x07 tail");
    let panicked = panic::catch_unwind(AssertUnwindSafe(move || {
        let _guard = PanicHookGuard::install();
        let Ok(mut tty) = TtySession::enter(true) else {
            process::exit(2);
        };
        let _ = tty.draw(false, |_| {});
        panic!("{payload}");
    }));
    if panicked.is_err() { 101 } else { 0 }
}
