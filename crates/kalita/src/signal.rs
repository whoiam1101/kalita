/*!
 * Safe `SIGINT` signal handler built on `tokio::signal` that forwards interrupts
 * to the currently attached [`HostController`] and exposes an interrupt flag
 * without `unsafe` code.
 */
use kalita_host::HostController;
use std::{
    io,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
};
use tokio::{
    runtime::{Builder, Runtime},
    signal::unix::{SignalKind, signal},
};

/// Active `SIGINT` listener guard that forwards interrupts to a scoped
/// [`HostController`] and tears down cleanly on drop.
pub struct SigintGuard {
    interrupted: Arc<AtomicBool>,
    controller: Arc<Mutex<Option<HostController>>>,
    runtime: Option<Runtime>,
}

/// RAII scope keeping a [`HostController`] attached only while a turn is active.
pub struct AttachGuard<'a> {
    guard: &'a SigintGuard,
}

impl Drop for AttachGuard<'_> {
    fn drop(&mut self) {
        self.guard.detach();
    }
}

/// Record one `SIGINT` delivery: store `flag` BEFORE acquiring `slot` so any
/// caller that calls `attach()` and then checks `is_interrupted()` observes a
/// strict happens-before edge (either `is_interrupted()` sees `true`, or this
/// function observes the attached controller and calls `ctrl.interrupt()`).
fn dispatch_signal(flag: &AtomicBool, slot: &Mutex<Option<HostController>>) -> bool {
    flag.store(true, Ordering::Release);
    let guard = slot
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    guard.as_ref().is_some_and(HostController::interrupt)
}

impl SigintGuard {
    /// Install the `SIGINT` signal listener on a lightweight single-worker runtime.
    pub fn install() -> io::Result<Self> {
        let runtime = Builder::new_multi_thread()
            .worker_threads(1)
            .thread_name("kalita-sigint")
            .enable_io()
            .build()?;

        let mut sigint = runtime.block_on(async { signal(SignalKind::interrupt()) })?;
        let interrupted = Arc::new(AtomicBool::new(false));
        let controller: Arc<Mutex<Option<HostController>>> = Arc::new(Mutex::new(None));

        let flag = Arc::clone(&interrupted);
        let slot = Arc::clone(&controller);
        runtime.spawn(async move {
            while sigint.recv().await.is_some() {
                let _ = dispatch_signal(&flag, &slot);
            }
        });

        Ok(Self {
            interrupted,
            controller,
            runtime: Some(runtime),
        })
    }

    /// Attach `ctrl` for the lifetime of the returned [`AttachGuard`].
    ///
    /// Callers must check [`Self::is_interrupted`] immediately after calling
    /// `attach` so any `SIGINT` delivered prior to locking `controller` is
    /// observed without dropping it or replaying stale interrupts into `ctrl`.
    #[must_use]
    pub fn attach(&self, ctrl: &HostController) -> AttachGuard<'_> {
        let mut slot = self
            .controller
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = Some(ctrl.clone());
        drop(slot);
        AttachGuard { guard: self }
    }

    /// Detach any active [`HostController`] so idle `SIGINT`s do not queue into `host.rx`.
    pub fn detach(&self) {
        let mut slot = self
            .controller
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *slot = None;
    }

    /// Return a shared handle to the interrupt flag for poll-based input loops.
    #[must_use]
    pub fn flag(&self) -> Arc<AtomicBool> {
        Arc::clone(&self.interrupted)
    }

    /// Return `true` if `SIGINT` has been observed since creation or last clear.
    #[must_use]
    pub fn is_interrupted(&self) -> bool {
        self.interrupted.load(Ordering::Acquire)
    }

    /// Clear the latched interrupt flag before starting or after finishing a turn.
    pub fn clear_interrupted(&self) {
        self.interrupted.store(false, Ordering::Release);
    }
}

impl Drop for SigintGuard {
    fn drop(&mut self) {
        self.detach();
        if let Some(rt) = self.runtime.take() {
            rt.shutdown_background();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use kalita_core::{
        Fault, Finish, Record, Reply, Session, Stop, Usage, VERSION,
        ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
    };
    use kalita_host::{Host, HostConfig, SessionLayout};
    use kalita_provider::{
        AnthropicFormat, DEFAULT_SYSTEM_PROMPT, Format, FormatWire, bash_tool_schema,
    };
    use std::{error::Error, fs::File, time::Duration};
    use tempfile::TempDir;

    struct OkModel;
    impl Model for OkModel {
        fn ask(&self, _: &Request, _: &Cancel, _: &dyn Fn(Live)) -> Result<Reply, Fault> {
            Ok(Reply {
                items: vec![serde_json::json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "ok" }]
                })],
                text: "ok".to_owned(),
                calls: Vec::new(),
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }
    }

    struct DummyExec;
    impl Executor for DummyExec {
        fn run(&self, _: &str, _: Duration, _: File, _: &Cancel) -> io::Result<Exit> {
            Ok(Exit::Code(0))
        }
    }

    #[test]
    fn attach_happens_before_and_post_turn_clear_prevent_stale_interrupts()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDir::new()?;
        let layout = SessionLayout::prepare(dir.path(), "sig_test")?;
        let session = Session {
            version: VERSION,
            format: "anthropic".to_owned(),
            model: "test".to_owned(),
            root: dir.path().to_string_lossy().into_owned(),
            system: DEFAULT_SYSTEM_PROMPT.to_owned(),
            tool: bash_tool_schema(),
            parent: None,
        };
        let mut host = Host::open(
            layout,
            session,
            FormatWire::new(Arc::new(AnthropicFormat)),
            Arc::new(OkModel),
            Arc::new(DummyExec),
            HostConfig::default(),
            |_| {},
        )?;
        let ctrl = host.controller();
        let guard = SigintGuard {
            interrupted: Arc::new(AtomicBool::new(false)),
            controller: Arc::new(Mutex::new(None)),
            runtime: None,
        };

        // 1. Signal delivered BEFORE `attach()` sets flag without delivering to controller;
        //    calling `attach()` then `is_interrupted()` observes it via the mutex happens-before.
        assert!(!dispatch_signal(&guard.interrupted, &guard.controller));
        {
            let _attached = guard.attach(&ctrl);
            assert!(guard.is_interrupted());
        }
        guard.clear_interrupted();
        assert!(!guard.is_interrupted());

        // 2. Signal delivered right before `detach()` queues `HostCommand::Interrupt`;
        //    draining with `host.drive()` + `clear_interrupted()` leaves the next turn clean.
        {
            let _attached = guard.attach(&ctrl);
            assert!(!guard.is_interrupted());
            assert!(dispatch_signal(&guard.interrupted, &guard.controller));
            assert!(guard.is_interrupted());
        }
        host.drive(|_| {})?;
        guard.clear_interrupted();
        assert!(!guard.is_interrupted());

        // Subsequent turn completes with `Stop::Done` (no stale interrupt in `host.rx`).
        let mut stops = Vec::new();
        host.run_user(
            "next".to_owned(),
            AnthropicFormat.user("next"),
            true,
            |ev| {
                if let Event::Saved(records) = ev {
                    for r in records {
                        if let Record::Stop { why, .. } = r {
                            stops.push(why);
                        }
                    }
                }
            },
        )?;
        assert_eq!(stops, vec![Stop::Done]);

        // 3. Detached: another signal sets flag for idle prompt exit, without forwarding to controller.
        assert!(!dispatch_signal(&guard.interrupted, &guard.controller));
        assert!(guard.is_interrupted());
        Ok(())
    }
}
