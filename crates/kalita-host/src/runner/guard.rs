/*!
 * RAII child-process guard enforcing full process-group teardown (`SIGTERM`,
 * 500 ms grace, then `SIGKILL`) and direct-child reaping on every exit, error,
 * or panic path of `BashRunner`.
 */
use process_wrap::std::ChildWrapper;
use rustix::{
    io::Errno,
    process::{
        Pid, Signal, WaitId, WaitIdOptions, kill_process_group, test_kill_process_group, waitid,
    },
};
use std::{
    io,
    process::ExitStatus,
    thread,
    time::{Duration, Instant},
};

const TEARDOWN_GRACE: Duration = Duration::from_millis(500);
const TEARDOWN_POLL: Duration = Duration::from_millis(5);
const KILL_SETTLE_MAX: Duration = Duration::from_millis(50);
const KILL_SETTLE_POLL: Duration = Duration::from_millis(2);

/// Check whether the direct `bash` child has exited while keeping it in a
/// waitable zombie state (`WNOWAIT`) so its PID/PGID cannot be recycled yet.
pub(super) fn child_has_exited(pid: Pid) -> io::Result<bool> {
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
pub(super) struct ChildGuard {
    child: Option<Box<dyn ChildWrapper>>,
    pub(super) pgid: Pid,
}

impl ChildGuard {
    pub(super) fn new(mut child: Box<dyn ChildWrapper>) -> io::Result<Self> {
        let raw_pid = i32::try_from(child.id()).ok().and_then(Pid::from_raw);
        let Some(pgid) = raw_pid else {
            let _ = child.kill();
            let _ = wait_retry_intr(child.as_mut());
            return Err(io::Error::other("spawned child has invalid process id"));
        };
        // Unwrap `ProcessSessionChild` to the direct `std::process::Child` wrapper so
        // `wait`/`try_wait` reaps only the direct `bash` child while `ChildGuard`
        // drives deterministic `SIGTERM` -> 500 ms -> `SIGKILL` group teardown.
        Ok(Self {
            child: Some(child.into_inner()),
            pgid,
        })
    }

    pub(super) fn teardown_and_reap(&mut self, already_exited: bool) -> io::Result<ExitStatus> {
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

        // If `bash` has already exited, reap it right away so `kill(-pgid, 0)`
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
    }
}
