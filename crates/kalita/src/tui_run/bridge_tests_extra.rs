/*!
 * Additional regression tests for `tui_run::bridge`: `manual` mode
 * `ApproveDecision::Deny` roundtrip, stale `UiAction::Interrupt` while idle
 * or right at turn completion never aborting the next user turn, in-flight
 * interrupt cancellation, and host-worker panic unwinding `ui_rx` and `wait()`.
 */
use super::*;
use kalita_core::{
    Call, Fault, Finish, Json, Reply, RunStatus, Usage, VERSION, Wire,
    ports::{Cancel, Exit, Live, Request},
};
use kalita_host::{ApprovalMode, ManualGate};
use kalita_provider::{
    AnthropicFormat, DEFAULT_SYSTEM_PROMPT, Decoder, Endpoint, Failure, Format, Http,
    bash_tool_schema,
};
use kalita_tui::{ApprovalOutcome, ApproveDecision};
use std::{
    fs::File,
    io,
    sync::{Barrier, atomic::AtomicUsize},
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn session_meta(root: &std::path::Path) -> (Session, SessionMetaDto) {
    let session = Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "fake-model".to_owned(),
        root: root.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    };
    let meta = SessionMetaDto {
        model: "fake-model".to_owned(),
        manual_mode: true,
        branch: None,
        turns_limit: 20,
        cost_limit: 5.0,
        window_limit: 200_000,
        timeout_s: 30,
    };
    (session, meta)
}

fn recv_until<F>(rx: &mpsc::Receiver<UiEvent>, mut pred: F) -> Vec<UiEvent>
where
    F: FnMut(&UiEvent) -> bool,
{
    let mut events = Vec::new();
    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline {
        if let Ok(ev) = rx.recv_timeout(Duration::from_millis(50)) {
            let done = pred(&ev);
            events.push(ev);
            if done {
                return events;
            }
        }
    }
    panic!("timed out waiting for UiEvent; collected: {events:?}");
}

struct DenyFlowModel {
    step: AtomicUsize,
}

impl Model for DenyFlowModel {
    fn ask(
        &self,
        _req: &Request,
        _cancel: &Cancel,
        _on_live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        if self.step.fetch_add(1, Ordering::AcqRel) == 0 {
            Ok(Reply {
                items: vec![serde_json::json!({
                    "role": "assistant",
                    "content": [{
                        "type": "tool_use",
                        "id": "c_deny",
                        "name": "bash",
                        "input": { "command": "rm -rf /" }
                    }]
                })],
                text: String::new(),
                calls: vec![Call {
                    id: "c_deny".to_owned(),
                    command: Ok("rm -rf /".to_owned()),
                    label: Some("rm -rf /".to_owned()),
                    timeout_s: Some(10),
                }],
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        } else {
            Ok(Reply {
                items: vec![serde_json::json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "acknowledged denial" }]
                })],
                text: "acknowledged denial".to_owned(),
                calls: Vec::new(),
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }
    }
}

struct PanicIfRunExec;
impl Executor for PanicIfRunExec {
    fn run(
        &self,
        _cmd: &str,
        _timeout: Duration,
        _out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        panic!("denied command must never reach inner executor");
    }
}

#[test]
fn bridge_manual_deny_prevents_execution_and_emits_denied_end()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "manual_deny")?;
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));

    let gate = Arc::new(ManualGate::new(
        PanicIfRunExec,
        ApprovalMode::Manual,
        Arc::clone(&approver) as Arc<dyn kalita_host::Approver>,
    ));
    let (session, meta) = session_meta(&root);

    let mut bridge = SessionBridge::start(BridgeParams {
        layout,
        session,
        format: Arc::new(AnthropicFormat),
        model: Arc::new(DenyFlowModel {
            step: AtomicUsize::new(0),
        }),
        executor: gate,
        host_cfg: HostConfig {
            auto_mode: false,
            ..HostConfig::default()
        },
        memory: None,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: root,
            meta,
            key_envs: Vec::new(),
            initial_prompt: Some("try dangerous".to_owned()),
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;

    let before = recv_until(&ui_rx, |ev| matches!(ev, UiEvent::ApprovalRequested(_)));
    let approval_id = match before.last().expect("ApprovalRequested") {
        UiEvent::ApprovalRequested(dto) => dto.approval_id,
        other => panic!("unexpected: {other:?}"),
    };
    act_tx.send(UiAction::Approve {
        approval_id,
        decision: ApproveDecision::Deny,
    })?;

    let rest = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { why: Stop::Done, .. }))
        )
    });

    assert!(rest.iter().any(|ev| matches!(
        ev,
        UiEvent::ApprovalResolved {
            approval_id: id,
            outcome: ApprovalOutcome::Denied,
        } if *id == approval_id
    )));
    assert!(rest.iter().any(|ev| matches!(
        ev,
        UiEvent::Core(Event::Saved(recs))
            if recs.iter().any(|r| matches!(r, Record::End { status: RunStatus::Denied, .. }))
    )));

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}

struct InstantReplyModel {
    count: AtomicUsize,
}

impl Model for InstantReplyModel {
    fn ask(
        &self,
        _req: &Request,
        _cancel: &Cancel,
        _on_live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        let n = self.count.fetch_add(1, Ordering::AcqRel) + 1;
        Ok(Reply {
            items: vec![serde_json::json!({
                "role": "assistant",
                "content": [{ "type": "text", "text": format!("ok-{n}") }]
            })],
            text: format!("ok-{n}"),
            calls: Vec::new(),
            finish: Finish::Complete,
            usage: Usage::default(),
        })
    }
}

struct NoopExec;
impl Executor for NoopExec {
    fn run(
        &self,
        _cmd: &str,
        _timeout: Duration,
        _out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        Ok(Exit::Code(0))
    }
}

#[test]
fn stale_interrupt_while_idle_or_at_turn_end_never_aborts_next_turn()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "stale_intr")?;
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));
    let (session, mut meta) = session_meta(&root);
    meta.manual_mode = false;

    let mut bridge = SessionBridge::start(BridgeParams {
        layout,
        session,
        format: Arc::new(AnthropicFormat),
        model: Arc::new(InstantReplyModel {
            count: AtomicUsize::new(0),
        }),
        executor: Arc::new(NoopExec),
        host_cfg: HostConfig::default(),
        memory: None,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: root,
            meta,
            key_envs: Vec::new(),
            initial_prompt: Some("turn 1".to_owned()),
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;

    // Wait for turn 1 to finish, then fire stale Interrupts while idle/finishing.
    let _t1 = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { why: Stop::Done, .. }))
        )
    });
    act_tx.send(UiAction::Interrupt)?;
    act_tx.send(UiAction::Interrupt)?;

    // Submit turn 2 — must complete with `Stop::Done` (`ok-2`), NEVER `Stop::Interrupted`!
    act_tx.send(UiAction::SubmitText {
        text: "turn 2".to_owned(),
    })?;
    let t2 = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { .. }))
        )
    });
    assert!(
        t2.iter().any(|ev| matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { why: Stop::Done, .. }))
        )),
        "turn 2 was unexpectedly interrupted: {t2:?}"
    );
    assert!(t2.iter().any(|ev| matches!(
        ev,
        UiEvent::Core(Event::Saved(recs))
            if recs.iter().any(|r| matches!(r, Record::Reply(r) if r.text == "ok-2"))
    )));

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}

struct WaitForCancelModel {
    entered: Arc<Barrier>,
}

impl Model for WaitForCancelModel {
    fn ask(
        &self,
        _req: &Request,
        cancel: &Cancel,
        _on_live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        self.entered.wait();
        let deadline = Instant::now() + Duration::from_secs(3);
        while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        if cancel.load(Ordering::Acquire) {
            Err(Fault::Fatal("cancelled".to_owned()))
        } else {
            Ok(Reply {
                items: vec![serde_json::json!({
                    "role": "assistant",
                    "content": [{ "type": "text", "text": "not cancelled" }]
                })],
                text: "not cancelled".to_owned(),
                calls: Vec::new(),
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }
    }
}

#[test]
fn bridge_interrupt_cancels_inflight_ask() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "interrupt_rt")?;
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));
    let (session, mut meta) = session_meta(&root);
    meta.manual_mode = false;

    let entered = Arc::new(Barrier::new(2));
    let mut bridge = SessionBridge::start(BridgeParams {
        layout,
        session,
        format: Arc::new(AnthropicFormat),
        model: Arc::new(WaitForCancelModel {
            entered: Arc::clone(&entered),
        }),
        executor: Arc::new(NoopExec),
        host_cfg: HostConfig::default(),
        memory: None,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: root,
            meta,
            key_envs: Vec::new(),
            initial_prompt: Some("hang".to_owned()),
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;

    entered.wait();
    act_tx.send(UiAction::Interrupt)?;

    let _events = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { why: Stop::Interrupted, .. }))
        )
    });

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}

struct PanickingFormat;

impl Wire for PanickingFormat {
    fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json {
        AnthropicFormat.result(call, status, text)
    }
    fn note(&self, text: &str) -> Json {
        AnthropicFormat.note(text)
    }
}

impl Format for PanickingFormat {
    fn name(&self) -> &'static str {
        AnthropicFormat.name()
    }
    fn user(&self, _text: &str) -> Json {
        panic!("synthetic host worker panic");
    }
    fn http(&self, endpoint: &Endpoint, key: Option<&str>, request: &Request<'_>) -> Http {
        AnthropicFormat.http(endpoint, key, request)
    }
    fn decoder(&self) -> Box<dyn Decoder> {
        AnthropicFormat.decoder()
    }
    fn failure(&self, status: u16, body: &str) -> Failure {
        AnthropicFormat.failure(status, body)
    }
    fn portable(&self, context: &[Json]) -> Vec<Json> {
        AnthropicFormat.portable(context)
    }
}

#[test]
fn host_worker_panic_closes_ui_channel_and_unblocks_wait_without_external_quit()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "host_panic")?;
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));
    let (session, mut meta) = session_meta(&root);
    meta.manual_mode = false;

    let mut bridge = SessionBridge::start(BridgeParams {
        layout,
        session,
        format: Arc::new(PanickingFormat),
        model: Arc::new(InstantReplyModel {
            count: AtomicUsize::new(0),
        }),
        executor: Arc::new(NoopExec),
        host_cfg: HostConfig::default(),
        memory: None,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: root,
            meta,
            key_envs: Vec::new(),
            initial_prompt: Some("trigger panic".to_owned()),
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;
    // Keep `act_tx` alive so no external `UiAction::Quit` or channel drop occurs.
    let _keep_act_tx = act_tx;

    let deadline = Instant::now() + Duration::from_secs(5);
    let mut disconnected = false;
    while Instant::now() < deadline {
        match ui_rx.recv_timeout(Duration::from_millis(50)) {
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                disconnected = true;
                break;
            }
            Ok(_) | Err(mpsc::RecvTimeoutError::Timeout) => {}
        }
    }
    assert!(
        disconnected,
        "ui_rx must disconnect promptly when host worker panics"
    );
    assert!(
        bridge.wait().is_err(),
        "bridge.wait() must return Err on host worker panic without external Quit"
    );
    Ok(())
}
