/*!
 * Safe `signal-hook` listener for `SIGTERM`, `SIGHUP`, `SIGCONT`, and
 * `SIGWINCH`, plus safe `rustix` `SIGTSTP` raising for `Ctrl+Z` suspension.
 */
use super::LoopMsg;
use rustix::process::{Signal, getpid, kill_current_process_group, kill_process};
use signal_hook::{
    consts::signal::{SIGCONT, SIGHUP, SIGTERM, SIGWINCH},
    iterator::{Handle, Signals},
};
use std::{
    io,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicI32, Ordering},
        mpsc,
    },
    thread::{self, JoinHandle},
};

/// Terminal lifecycle signals routed into the main TUI event loop.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TermSignal {
    Terminate(i32),
    Resize,
    Cont,
}

/// Background `signal-hook` listener with explicit close + join teardown.
pub(crate) struct SignalListener {
    handle: Handle,
    thread: Option<JoinHandle<()>>,
}

impl SignalListener {
    pub(crate) fn spawn(
        loop_tx: mpsc::Sender<LoopMsg>,
        terminating: Arc<AtomicBool>,
        term_signal: Arc<AtomicI32>,
    ) -> io::Result<Self> {
        let mut signals = Signals::new([SIGTERM, SIGHUP, SIGCONT, SIGWINCH])?;
        let handle = signals.handle();
        let thread = thread::Builder::new()
            .name("kalita-tui-signals".to_owned())
            .spawn(move || {
                for sig in signals.forever() {
                    match sig {
                        SIGTERM | SIGHUP => {
                            term_signal.store(sig, Ordering::Relaxed);
                            terminating.store(true, Ordering::Release);
                            let _ = loop_tx.send(LoopMsg::Signal(TermSignal::Terminate(sig)));
                            break;
                        }
                        SIGWINCH if loop_tx.send(LoopMsg::Signal(TermSignal::Resize)).is_err() => {
                            break;
                        }
                        SIGCONT if loop_tx.send(LoopMsg::Signal(TermSignal::Cont)).is_err() => {
                            break;
                        }
                        _ => {}
                    }
                }
            })?;
        Ok(Self {
            handle,
            thread: Some(thread),
        })
    }

    pub(crate) fn shutdown(&mut self) {
        self.handle.close();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for SignalListener {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Suspend the current foreground process group via `SIGTSTP`, falling back to
/// signaling our own PID if process-group delivery fails.
pub(crate) fn raise_sigtstp() {
    if kill_current_process_group(Signal::TSTP).is_err() {
        let _ = kill_process(getpid(), Signal::TSTP);
    }
}
