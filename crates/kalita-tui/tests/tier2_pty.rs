/*!
 * Tier-2 deterministic interactive PTY (`rustix::pty` + `vt100`) test suite
 * for `kalita-tui` (`docs/tui.md` §10.2 Tier 2).
 */
mod tier2_pty {
    pub mod child;
    mod child_lifecycle;
    pub mod harness;
    pub mod pty_io;
    mod scenarios_lifecycle;
    mod scenarios_stream;
}

/// Ignored self-re-exec child entrypoint spawned by [`tier2_pty::harness::PtyChild`].
#[test]
#[ignore = "internal child entrypoint invoked by tier2_pty tests"]
fn pty_child_entrypoint() {
    tier2_pty::child::dispatch_from_env();
}
