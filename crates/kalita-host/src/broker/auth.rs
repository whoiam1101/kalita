/*!
 * Portable Unix-socket peer authentication verifying both peer effective UID
 * (`peer_cred()`) and active `bash` process group membership
 * (`getpgid(peer_pid)` against [`ActivePgidTracker`]).
 */
use crate::runner::ActivePgidTracker;
use rustix::process::{Pid, geteuid, getpgid};
use tokio::net::UnixStream;

/// Verify that the connected Unix-socket peer belongs to the current effective
/// UID and to a currently active `bash` process group, returning the active
/// call's monotonic token on success.
///
/// Fails closed if credentials cannot be read, peer PID is absent or
/// non-positive, `getpgid` fails, or the peer's PGID is not active.
pub(crate) fn authenticate_peer(
    stream: &UnixStream,
    active_pgids: &ActivePgidTracker,
) -> Option<u64> {
    let cred = stream.peer_cred().ok()?;
    if cred.uid() != geteuid().as_raw() {
        return None;
    }
    let raw_pid = cred.pid()?;
    if raw_pid <= 0 {
        return None;
    }
    let pid = Pid::from_raw(raw_pid)?;
    let peer_pgid = getpgid(Some(pid)).ok()?.as_raw_nonzero().get();
    active_pgids.active_token(peer_pgid)
}
