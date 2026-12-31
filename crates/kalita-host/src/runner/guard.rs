/*!
 * RAII child-process guard and active-PGID tracker enforcing full process-group
 * teardown (`SIGTERM`, 500 ms grace, then `SIGKILL`) and direct-child reaping
 * on every exit, error, or panic path of `BashRunner` and host `git` helpers.
 */
use process_wrap::std::ChildWrapper;
use rustix::{
    event::{PollFd, PollFlags, Timespec, poll},
    fd::OwnedFd,
    io::{Errno, read},
    process::{
        Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
    },
};
use std::{
    collections::BTreeMap,
    io,
    process::ExitStatus,
    sync::{Arc, Condvar, Mutex},
    thread,
    time::{Duration, Instant},
};

const TEARDOWN_GRACE: Duration = Duration::from_millis(500);
const TEARDOWN_POLL: Duration = Duration::from_millis(5);
const KILL_SETTLE_MAX: Duration = Duration::from_millis(50);
const KILL_SETTLE_POLL: Duration = Duration::from_millis(2);
const CAPTURE_POLL_SLICE: Duration = Duration::from_millis(10);
const CAPTURE_BUF_SIZE: usize = 8192;

#[derive(Debug, Default)]
struct TrackerState {
    active: BTreeMap<i32, u64>,
    next_token: u64,
    spawning: usize,
}

/// Shared, thread-safe registry of currently active `bash` process group IDs
/// (`PGID`s) used by host brokers to verify peer process membership.
#[derive(Clone, Debug, Default)]
pub struct ActivePgidTracker(Arc<(Mutex<TrackerState>, Condvar)>);

/// RAII guard bracketing child spawn so broker `contains()` checks wait for
/// the PGID registration rather than racing a fast child startup.
pub(crate) struct SpawnGuard {
    tracker: Option<ActivePgidTracker>,
}

impl SpawnGuard {
    /// Atomically register `pgid` under a fresh monotonic call token, clear
    /// the in-flight spawn count, and wake any waiting broker checks.
    pub(crate) fn commit(mut self, pgid: i32) -> Option<ActivePgidTracker> {
        let tracker = self.tracker.take()?;
        let (lock, cvar) = &*tracker.0;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut token = state.next_token.wrapping_add(1);
        if token == 0 {
            token = 1;
        }
        state.next_token = token;
        state.active.insert(pgid, token);
        state.spawning = state.spawning.saturating_sub(1);
        cvar.notify_all();
        drop(state);
        Some(tracker)
    }
}

impl Drop for SpawnGuard {
    fn drop(&mut self) {
        if let Some(tracker) = self.tracker.take() {
            let (lock, cvar) = &*tracker.0;
            let mut state = lock
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.spawning = state.spawning.saturating_sub(1);
            cvar.notify_all();
        }
    }
}

impl ActivePgidTracker {
    /// Create an empty tracker.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Mark a child spawn as in-flight before `fork`/`exec` so concurrent
    /// `contains()` queries wait until registration commits or spawn fails.
    pub(crate) fn begin_spawn(&self) -> SpawnGuard {
        let (lock, _) = &*self.0;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        state.spawning = state.spawning.saturating_add(1);
        SpawnGuard {
            tracker: Some(self.clone()),
        }
    }

    /// Return `true` when `pgid` is registered as an active `bash` process group.
    ///
    /// Waits for any in-flight child spawn to finish registering before
    /// returning `false`, preventing startup races with fast child clients.
    #[must_use]
    pub fn contains(&self, pgid: i32) -> bool {
        self.active_token(pgid).is_some()
    }

    /// Return the monotonic call token for `pgid` if currently active, waiting
    /// for any in-flight spawn to commit so fast children do not race startup.
    pub(crate) fn active_token(&self, pgid: i32) -> Option<u64> {
        let (lock, cvar) = &*self.0;
        let mut state = lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while state.spawning > 0 && !state.active.contains_key(&pgid) {
            state = cvar
                .wait(state)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
        }
        state.active.get(&pgid).copied()
    }

    /// Non-blocking check for whether `token` is still active; used to prune
    /// exited per-call quota entries without blocking on concurrent spawns.
    pub(crate) fn has_token_now(&self, token: u64) -> bool {
        let (lock, _) = &*self.0;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .values()
            .any(|&active| active == token)
    }

    /// Return `true` when no `bash` process group is currently active.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        let (lock, _) = &*self.0;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .is_empty()
    }

    pub(crate) fn remove(&self, pgid: i32) {
        let (lock, _) = &*self.0;
        lock.lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .active
            .remove(&pgid);
    }
}

impl PartialEq for ActivePgidTracker {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0)
    }
}

impl Eq for ActivePgidTracker {}

/// Check whether the direct child has exited while keeping it in a waitable
/// zombie state (`WNOWAIT`) so its PID/PGID cannot be recycled yet.
pub(crate) fn child_has_exited(pid: Pid) -> io::Result<bool> {
    let opts = WaitIdOptions::EXITED | WaitIdOptions::NOHANG | WaitIdOptions::NOWAIT;
    loop {
        match waitid(WaitId::Pid(pid), opts) {
            Ok(status) => return Ok(status.is_some()),
            Err(Errno::INTR) => {}
            Err(err) => return Err(err.into()),
        }
    }
}

fn group_is_gone(pgid: Pid) -> bool {
    matches!(
        test_kill_process_group(pgid),
        Err(Errno::SRCH | Errno::PERM)
    )
}

fn wait_retry_intr(child: &mut dyn ChildWrapper) -> io::Result<ExitStatus> {
    loop {
        match child.wait() {
            Ok(status) => return Ok(status),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

fn try_wait_retry_intr(child: &mut dyn ChildWrapper) -> io::Result<Option<ExitStatus>> {
    loop {
        match child.try_wait() {
            Ok(status) => return Ok(status),
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => return Err(err),
        }
    }
}

/// Ensures the spawned session process group is always torn down (`SIGTERM`,
/// 500 ms grace, then `SIGKILL`) and the direct child is always reaped, even on
/// early error returns or panics.
pub(crate) struct ChildGuard {
    child: Option<Box<dyn ChildWrapper>>,
    pub(crate) pgid: Pid,
    active_pgids: Option<ActivePgidTracker>,
}

impl ChildGuard {
    pub(crate) fn new(
        mut child: Box<dyn ChildWrapper>,
        spawn_guard: Option<SpawnGuard>,
    ) -> io::Result<Self> {
        let raw_pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
        let Some(pgid) = raw_pid else {
            drop(spawn_guard);
            let _ = child.kill();
            let _ = wait_retry_intr(child.as_mut());
            return Err(io::Error::other("spawned child has invalid process id"));
        };
        let active_pgids = spawn_guard.and_then(|g| g.commit(pgid.as_raw_nonzero().get()));
        // Unwrap `ProcessSessionChild` to the direct `std::process::Child` wrapper so
        // `wait`/`try_wait` reaps only the direct child while `ChildGuard` drives
        // deterministic `SIGTERM` -> 500 ms -> `SIGKILL` group teardown.
        Ok(Self {
            child: Some(child.into_inner()),
            pgid,
            active_pgids,
        })
    }

    fn unregister_pgid(&mut self) {
        if let Some(tracker) = self.active_pgids.take() {
            tracker.remove(self.pgid.as_raw_nonzero().get());
        }
    }

    pub(crate) fn teardown_and_reap(&mut self, already_exited: bool) -> io::Result<ExitStatus> {
        // Revoke broker PGID authorization before signaling or reaping so no
        // exiting descendant or kernel-recycled PID/PGID can pass `contains()`.
        self.unregister_pgid();
        let Some(mut child) = self.child.take() else {
            return Err(io::Error::other("child already reaped"));
        };

        let mut first_err: Option<io::Error> = None;
        let mut record_err = |err: io::Error| {
            if first_err.is_none() {
                first_err = Some(err);
            }
        };

        // Send SIGTERM to the entire process group while `pgid` is still pinned
        // by our un-reaped direct child.
        let _ = kill_process_group(self.pgid, Signal::TERM);

        // If the child has already exited, reap it right away so `kill(-pgid, 0)`
        // reflects only live descendants rather than the zombie leader itself.
        let mut status = if already_exited {
            match wait_retry_intr(child.as_mut()) {
                Ok(exited) => Some(exited),
                Err(err) => {
                    record_err(err);
                    None
                }
            }
        } else {
            None
        };

        let mut group_gone = false;
        let grace_deadline = Instant::now() + TEARDOWN_GRACE;
        loop {
            if status.is_none() {
                match try_wait_retry_intr(child.as_mut()) {
                    Ok(Some(exited)) => status = Some(exited),
                    Ok(None) => {}
                    Err(err) => record_err(err),
                }
            }
            if status.is_some() && group_is_gone(self.pgid) {
                group_gone = true;
                break;
            }
            let now = Instant::now();
            if now >= grace_deadline {
                break;
            }
            thread::sleep(
                grace_deadline
                    .saturating_duration_since(now)
                    .min(TEARDOWN_POLL),
            );
        }

        if status.is_none() || !group_gone {
            let _ = kill_process_group(self.pgid, Signal::KILL);
            if status.is_none() {
                match wait_retry_intr(child.as_mut()) {
                    Ok(exited) => status = Some(exited),
                    Err(err) => record_err(err),
                }
            }
            let settle_deadline = Instant::now() + KILL_SETTLE_MAX;
            while !group_is_gone(self.pgid) && Instant::now() < settle_deadline {
                thread::sleep(KILL_SETTLE_POLL);
            }
        }

        if let Some(err) = first_err {
            return Err(err);
        }
        status.ok_or_else(|| io::Error::other("failed to reap child process"))
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if self.child.is_some() {
            let _ = self.teardown_and_reap(false);
        }
        self.unregister_pgid();
    }
}

/// Outcome of capturing bounded `stdout` and `stderr` from a guarded child process.
pub(crate) enum CapturedOutcome {
    Exited {
        status: ExitStatus,
        stdout: Vec<u8>,
        stderr: Vec<u8>,
    },
    Timeout,
    OutputLimit,
}

struct StreamBuf {
    fd: Option<OwnedFd>,
    data: Vec<u8>,
    cap: Option<usize>,
}

impl StreamBuf {
    fn drain(&mut self, total: &mut usize, max_total: usize, buf: &mut [u8]) -> io::Result<bool> {
        let Some(fd) = self.fd.as_ref() else {
            return Ok(true);
        };
        loop {
            match read(fd, &mut *buf) {
                Ok(0) => {
                    self.fd = None;
                    return Ok(true);
                }
                Ok(n) => {
                    *total = total.saturating_add(n);
                    if *total > max_total {
                        return Ok(false);
                    }
                    let chunk = &buf[..n];
                    match self.cap {
                        Some(limit) => {
                            let room = limit.saturating_sub(self.data.len());
                            if room > 0 {
                                self.data.extend_from_slice(&chunk[..chunk.len().min(room)]);
                            }
                        }
                        None => self.data.extend_from_slice(chunk),
                    }
                }
                Err(Errno::INTR) => {}
                Err(Errno::AGAIN) => return Ok(true),
                Err(err) => return Err(err.into()),
            }
        }
    }
}

/// Poll and drain non-blocking `stdout` and `stderr` pipes for `guard` under
/// strict timeout and combined output caps, tearing down the process group on
/// every exit, timeout, or limit breach.
pub(crate) fn collect_child_output(
    guard: &mut ChildGuard,
    stdout_r: OwnedFd,
    stderr_r: OwnedFd,
    timeout: Duration,
    max_output_bytes: usize,
    stderr_snippet_cap: usize,
) -> io::Result<CapturedOutcome> {
    let deadline = Instant::now().checked_add(timeout);
    let mut out = StreamBuf {
        fd: Some(stdout_r),
        data: Vec::new(),
        cap: None,
    };
    let mut err = StreamBuf {
        fd: Some(stderr_r),
        data: Vec::new(),
        cap: Some(stderr_snippet_cap),
    };
    let mut total = 0usize;
    let mut buf = [0u8; CAPTURE_BUF_SIZE];

    loop {
        if child_has_exited(guard.pgid)? {
            let status = guard.teardown_and_reap(true)?;
            if !out.drain(&mut total, max_output_bytes, &mut buf)?
                || !err.drain(&mut total, max_output_bytes, &mut buf)?
            {
                return Ok(CapturedOutcome::OutputLimit);
            }
            return Ok(CapturedOutcome::Exited {
                status,
                stdout: out.data,
                stderr: err.data,
            });
        }

        let slice = match deadline {
            Some(dl) => {
                let now = Instant::now();
                if now >= dl {
                    out.fd = None;
                    err.fd = None;
                    guard.teardown_and_reap(false)?;
                    return Ok(CapturedOutcome::Timeout);
                }
                dl.saturating_duration_since(now).min(CAPTURE_POLL_SLICE)
            }
            None => CAPTURE_POLL_SLICE,
        };

        let (out_ready, err_ready) = poll_pair(out.fd.as_ref(), err.fd.as_ref(), slice)?;
        if (out_ready && !out.drain(&mut total, max_output_bytes, &mut buf)?)
            || (err_ready && !err.drain(&mut total, max_output_bytes, &mut buf)?)
        {
            out.fd = None;
            err.fd = None;
            guard.teardown_and_reap(false)?;
            return Ok(CapturedOutcome::OutputLimit);
        }
    }
}

fn poll_pair(
    stdout: Option<&OwnedFd>,
    stderr: Option<&OwnedFd>,
    timeout: Duration,
) -> io::Result<(bool, bool)> {
    let mut fds = Vec::with_capacity(2);
    let out_idx = stdout.map(|fd| {
        fds.push(PollFd::new(fd, PollFlags::IN));
        fds.len() - 1
    });
    let err_idx = stderr.map(|fd| {
        fds.push(PollFd::new(fd, PollFlags::IN));
        fds.len() - 1
    });
    if fds.is_empty() {
        thread::sleep(timeout);
        return Ok((false, false));
    }

    let ts = Timespec::try_from(timeout).unwrap_or(Timespec {
        tv_sec: 0,
        tv_nsec: 10_000_000,
    });
    match poll(&mut fds, Some(&ts)) {
        Ok(0) | Err(Errno::INTR) => Ok((false, false)),
        Ok(_) => {
            if fds.iter().any(|fd| fd.revents().contains(PollFlags::NVAL)) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "poll reported invalid pipe descriptor (POLLNVAL)",
                ));
            }
            let ready = |idx: Option<usize>| {
                idx.is_some_and(|i| {
                    fds[i]
                        .revents()
                        .intersects(PollFlags::IN | PollFlags::HUP | PollFlags::ERR)
                })
            };
            Ok((ready(out_idx), ready(err_idx)))
        }
        Err(err) => Err(err.into()),
    }
}
