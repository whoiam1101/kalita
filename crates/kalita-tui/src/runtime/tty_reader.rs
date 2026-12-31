/*!
 * Dedicated parkable 0-FPS `tty_reader` thread: waits via level-triggered
 * `rustix::event::poll` on `[stdin_fd, wake_rd]` (`timeout = None` while idle,
 * `25 ms` only while a standalone trailing `ESC` byte awaits disambiguation),
 * reads directly via `rustix::io::read` into `InputParser`, releases `stdin_fd`
 * synchronously on `Park(ack)` for `Ctrl+Z` / `SIGCONT`, emits `StdinClosed`
 * cleanly on EOF/`EIO`/`POLLHUP`, and joins cleanly on `Shutdown`.
 */
use super::{LoopMsg, input_parser::InputParser};
use ratatui::crossterm::event::Event as CrosstermEvent;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::{AsFd, BorrowedFd, OwnedFd},
    fs::{OFlags, fcntl_getfl, fcntl_setfl},
    io::{Errno, read as fd_read, write as fd_write},
};
use std::{
    io,
    sync::mpsc,
    thread::{self, JoinHandle},
};

const READ_BUF_BYTES: usize = 4096;
const ESC_TIMEOUT: Timespec = Timespec {
    tv_sec: 0,
    tv_nsec: 25_000_000,
};

pub(crate) enum ReaderCmd {
    Park(mpsc::Sender<()>),
    Unpark,
    Shutdown,
}

/// Handle controlling the dedicated parkable `tty_reader` background thread.
pub(crate) struct TtyReader {
    cmd_tx: mpsc::Sender<ReaderCmd>,
    wake_wr: OwnedFd,
    thread: Option<JoinHandle<()>>,
}

impl TtyReader {
    /// Spawn the production `tty_reader` polling `stdin` directly via `rustix`.
    pub(crate) fn spawn(loop_tx: mpsc::Sender<LoopMsg>) -> io::Result<Self> {
        let (wake_rd, wake_wr) = create_cloexec_pipe()?;
        set_nonblocking(&wake_rd)?;
        set_nonblocking(&wake_wr)?;
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("kalita-tty-reader".to_owned())
            .spawn(move || {
                let stdin = io::stdin();
                run_reader_loop(stdin.as_fd(), &wake_rd, &cmd_rx, &loop_tx);
            })?;

        Ok(Self {
            cmd_tx,
            wake_wr,
            thread: Some(thread),
        })
    }

    #[cfg(test)]
    pub(crate) fn spawn_with_fd(
        input_fd: OwnedFd,
        loop_tx: mpsc::Sender<LoopMsg>,
    ) -> io::Result<Self> {
        let (wake_rd, wake_wr) = create_cloexec_pipe()?;
        set_nonblocking(&wake_rd)?;
        set_nonblocking(&wake_wr)?;
        let (cmd_tx, cmd_rx) = mpsc::channel();

        let thread = thread::Builder::new()
            .name("kalita-tty-reader-test".to_owned())
            .spawn(move || {
                run_reader_loop(input_fd.as_fd(), &wake_rd, &cmd_rx, &loop_tx);
            })?;

        Ok(Self {
            cmd_tx,
            wake_wr,
            thread: Some(thread),
        })
    }

    /// Park the reader off `stdin` and block until it acknowledges release.
    pub(crate) fn park(&self) {
        let (ack_tx, ack_rx) = mpsc::channel();
        if self.cmd_tx.send(ReaderCmd::Park(ack_tx)).is_ok() {
            self.wake();
            let _ = ack_rx.recv();
        }
    }

    /// Resume polling `stdin` after `SIGCONT`.
    pub(crate) fn unpark(&self) {
        if self.cmd_tx.send(ReaderCmd::Unpark).is_ok() {
            self.wake();
        }
    }

    /// Shut down the reader thread and join it cleanly.
    pub(crate) fn shutdown(&mut self) {
        let _ = self.cmd_tx.send(ReaderCmd::Shutdown);
        self.wake();
        if let Some(handle) = self.thread.take() {
            let _ = handle.join();
        }
    }

    fn wake(&self) {
        while let Err(Errno::INTR) = fd_write(&self.wake_wr, &[1u8]) {}
    }
}

impl Drop for TtyReader {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CmdStep {
    Continue,
    Parked,
    Shutdown,
}

fn run_reader_loop(
    input_fd: BorrowedFd<'_>,
    wake_rd: &OwnedFd,
    cmd_rx: &mpsc::Receiver<ReaderCmd>,
    loop_tx: &mpsc::Sender<LoopMsg>,
) {
    let mut parser = InputParser::default();
    let mut events: Vec<CrosstermEvent> = Vec::with_capacity(32);
    let mut read_buf = [0u8; READ_BUF_BYTES];
    let mut parked = false;

    loop {
        if parked {
            match cmd_rx.recv() {
                Ok(ReaderCmd::Unpark) => {
                    drain_wake_pipe(wake_rd);
                    parked = false;
                }
                Ok(ReaderCmd::Park(ack)) => {
                    let _ = ack.send(());
                }
                Ok(ReaderCmd::Shutdown) | Err(_) => break,
            }
            continue;
        }

        match process_pending_cmds(cmd_rx) {
            CmdStep::Continue => {}
            CmdStep::Parked => {
                parked = true;
                continue;
            }
            CmdStep::Shutdown => break,
        }

        let timeout = if parser.has_pending_esc() {
            Some(&ESC_TIMEOUT)
        } else {
            None
        };
        let mut fds = [
            PollFd::new(&input_fd, PollFlags::IN),
            PollFd::new(wake_rd, PollFlags::IN),
        ];
        match poll(&mut fds, timeout) {
            Ok(0) => {
                parser.flush_pending_esc(&mut events);
                if !emit_events(&mut events, loop_tx) {
                    break;
                }
                continue;
            }
            Err(Errno::INTR) => continue,
            Ok(_) => {}
            Err(_) => {
                flush_and_close(&mut parser, &mut events, loop_tx);
                break;
            }
        }

        let input_revents = fds[0].revents();
        let wake_revents = fds[1].revents();

        if wake_revents.intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR) {
            drain_wake_pipe(wake_rd);
            match process_pending_cmds(cmd_rx) {
                CmdStep::Continue => {}
                CmdStep::Parked => {
                    parked = true;
                    continue;
                }
                CmdStep::Shutdown => break,
            }
            if wake_revents.contains(PollFlags::HUP) {
                break;
            }
        }

        if input_revents.contains(PollFlags::NVAL) {
            let _ = loop_tx.send(LoopMsg::StdinClosed);
            break;
        }

        if input_revents.contains(PollFlags::IN) {
            if !handle_readable_input(
                input_fd,
                input_revents,
                &mut read_buf,
                &mut parser,
                &mut events,
                loop_tx,
            ) {
                break;
            }
            continue;
        }

        if input_revents.intersects(PollFlags::HUP | PollFlags::ERR) {
            flush_and_close(&mut parser, &mut events, loop_tx);
            break;
        }
    }
}

fn handle_readable_input(
    input_fd: BorrowedFd<'_>,
    revents: PollFlags,
    read_buf: &mut [u8],
    parser: &mut InputParser,
    events: &mut Vec<CrosstermEvent>,
    loop_tx: &mpsc::Sender<LoopMsg>,
) -> bool {
    match fd_read(input_fd, &mut *read_buf) {
        Ok(0) => {
            flush_and_close(parser, events, loop_tx);
            false
        }
        Ok(n) => {
            parser.feed(&read_buf[..n], events);
            emit_events(events, loop_tx)
        }
        Err(Errno::INTR | Errno::AGAIN) => {
            if revents.intersects(PollFlags::HUP | PollFlags::ERR) {
                flush_and_close(parser, events, loop_tx);
                false
            } else {
                true
            }
        }
        Err(_) => {
            flush_and_close(parser, events, loop_tx);
            false
        }
    }
}

fn flush_and_close(
    parser: &mut InputParser,
    events: &mut Vec<CrosstermEvent>,
    loop_tx: &mpsc::Sender<LoopMsg>,
) {
    parser.flush_pending_esc(events);
    let _ = emit_events(events, loop_tx);
    let _ = loop_tx.send(LoopMsg::StdinClosed);
}

fn emit_events(events: &mut Vec<CrosstermEvent>, loop_tx: &mpsc::Sender<LoopMsg>) -> bool {
    for ev in events.drain(..) {
        if loop_tx.send(LoopMsg::Input(ev)).is_err() {
            return false;
        }
    }
    true
}

fn process_pending_cmds(cmd_rx: &mpsc::Receiver<ReaderCmd>) -> CmdStep {
    loop {
        match cmd_rx.try_recv() {
            Ok(ReaderCmd::Park(ack)) => {
                let _ = ack.send(());
                return CmdStep::Parked;
            }
            Ok(ReaderCmd::Unpark) => {}
            Ok(ReaderCmd::Shutdown) | Err(mpsc::TryRecvError::Disconnected) => {
                return CmdStep::Shutdown;
            }
            Err(mpsc::TryRecvError::Empty) => return CmdStep::Continue,
        }
    }
}

fn drain_wake_pipe(fd: &OwnedFd) {
    let mut buf = [0u8; 64];
    loop {
        match fd_read(fd, &mut buf) {
            Ok(0) | Err(Errno::AGAIN) => break,
            Ok(_) | Err(Errno::INTR) => {}
            Err(_) => break,
        }
    }
}

pub(crate) fn create_cloexec_pipe() -> io::Result<(OwnedFd, OwnedFd)> {
    #[cfg(target_os = "linux")]
    {
        use rustix::pipe::{PipeFlags, pipe_with};
        pipe_with(PipeFlags::CLOEXEC).map_err(io::Error::from)
    }
    #[cfg(not(target_os = "linux"))]
    {
        use rustix::io::{FdFlags, fcntl_setfd};
        let (r, w) = rustix::pipe::pipe().map_err(io::Error::from)?;
        fcntl_setfd(&r, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        fcntl_setfd(&w, FdFlags::CLOEXEC).map_err(io::Error::from)?;
        Ok((r, w))
    }
}

fn set_nonblocking(fd: &OwnedFd) -> io::Result<()> {
    let flags = fcntl_getfl(fd.as_fd()).map_err(io::Error::from)?;
    fcntl_setfl(fd.as_fd(), flags | OFlags::NONBLOCK).map_err(io::Error::from)
}
