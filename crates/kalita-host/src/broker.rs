/*!
 * Authenticated per-session Unix-socket broker for `kalita-host`: portable
 * runtime directory with `sun_path <= 103` enforcement, peer UID + active
 * `bash` PGID verification, NDJSON framing, serialized write-quota policy,
 * and a blocking client for child helper CLIs.
 */
mod auth;
mod client;
mod protocol;
mod runtime_dir;
mod server;

pub use client::{BrokerClient, BrokerClientError};
pub use protocol::{
    BrokerRequest, BrokerResponse, BrokerRpcError, DEFAULT_BROKER_IO_TIMEOUT,
    MAX_BROKER_MESSAGE_BYTES,
};
pub use runtime_dir::{MAX_SUN_PATH_BYTES, RuntimeDirConfig};
pub use server::{
    BrokerConfig, BrokerError, BrokerServer, DEFAULT_MAX_WRITES_PER_CALL,
    DEFAULT_MAX_WRITES_PER_SESSION,
};

/// Server-side RPC handler executed by [`BrokerServer`] after peer
/// authentication, read-only enforcement, and write-quota checks succeed.
///
/// Keeps `kalita-host` independent of `kalita-memory`: callers in the `kalita`
/// binary implement this trait to wire project-memory operations into the
/// session broker.
pub trait BrokerHandler: Send + Sync + 'static {
    /// Server-side classification of mutating methods (never trust client flags).
    fn is_write_method(&self, method: &str) -> bool;

    /// Handle one authenticated, quota-checked RPC request.
    fn handle(&self, req: BrokerRequest) -> Result<serde_json::Value, BrokerRpcError>;
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::ActivePgidTracker;
    use server::TestDispatcher;
    use std::sync::Arc;

    struct WriteHandler;

    impl BrokerHandler for WriteHandler {
        fn is_write_method(&self, method: &str) -> bool {
            method == "write"
        }

        fn handle(&self, _req: BrokerRequest) -> Result<serde_json::Value, BrokerRpcError> {
            Ok(serde_json::json!({ "ok": true }))
        }
    }

    #[test]
    fn exact_pgid_reuse_gets_fresh_call_token_and_fresh_per_call_quota() {
        let tracker = ActivePgidTracker::new();
        let dispatcher = TestDispatcher::new(
            tracker.clone(),
            BrokerConfig {
                max_writes_per_call: 1,
                max_writes_per_session: 4,
                ..BrokerConfig::default()
            },
            Arc::new(WriteHandler),
        );
        let req = b"{\"method\":\"write\",\"params\":{}}\n";

        let _ = tracker.begin_spawn().commit(42_424);
        let tok1 = tracker.active_token(42_424);
        assert_eq!(tok1, Some(1));
        assert!(matches!(
            dispatcher.dispatch(1, req),
            BrokerResponse::Ok { .. }
        ));
        assert!(matches!(
            dispatcher.dispatch(1, req),
            BrokerResponse::Err(BrokerRpcError { ref code, .. }) if code == "quota_exceeded"
        ));

        tracker.remove(42_424);
        assert!(!tracker.has_token_now(1));

        // Reusing the exact same PGID yields a fresh monotonic call token and
        // fresh per-call write quota, pruning the exited token's entry.
        let _ = tracker.begin_spawn().commit(42_424);
        let tok2 = tracker.active_token(42_424);
        assert_eq!(tok2, Some(2));
        assert!(matches!(
            dispatcher.dispatch(2, req),
            BrokerResponse::Ok { .. }
        ));
        assert!(!dispatcher.has_call_entry(1));
        assert!(dispatcher.has_call_entry(2));
    }
}
