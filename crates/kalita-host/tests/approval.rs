/*!
 * Integration tests for `kalita_host::approval`: `ManualGate` in `Auto` and
 * `Manual` modes, `NonInteractiveApprover` fail-closed denial, WYSIWYG visible
 * escaping with `hidden_chars` detection, cancellation before and during
 * approval, and end-to-end `Host` + `ManualGate` denial handling.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Record, Reply, RunStatus, Session, Usage, VERSION,
    Wire,
    ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
};
use kalita_host::{
    ApprovalDecision, ApprovalMode, ApprovalRequest, Host, HostConfig, Journal, ManualGate,
    NonInteractiveApprover, SessionLayout, UnloadConfig, UnloadMode,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    error::Error,
    fs::{self, File},
    io::{self, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::{tempdir, tempfile};

type TestResult = Result<(), Box<dyn Error>>;
type AskHandler = Box<dyn Fn(&Request<'_>, &Cancel, &dyn Fn(Live)) -> Result<Reply, Fault> + Send>;

#[derive(Clone)]
struct CountingExecutor {
    calls: Arc<AtomicUsize>,
    commands: Arc<Mutex<Vec<String>>>,
    exit: Exit,
}

impl CountingExecutor {
    fn new(exit: Exit) -> Self {
        Self {
            calls: Arc::new(AtomicUsize::new(0)),
            commands: Arc::new(Mutex::new(Vec::new())),
            exit,
        }
    }

    fn count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }

    fn recorded_commands(&self) -> Vec<String> {
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
}

impl Executor for CountingExecutor {
    fn run(
        &self,
        command: &str,
        _timeout: Duration,
        mut out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.commands
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(command.to_owned());
        writeln!(out, "ran:{command}")?;
        Ok(self.exit.clone())
    }
}

struct TestWire;
impl Wire for TestWire {
    fn result(&self, call: &Call, status: RunStatus, text: &str) -> Json {
        json!({
            "role": "tool",
            "call_id": call.id,
            "status": format!("{status:?}"),
            "content": text,
        })
    }

    fn note(&self, text: &str) -> Json {
        json!({"role": "note", "content": text})
    }
}

struct ScriptedModel {
    steps: Mutex<VecDeque<AskHandler>>,
    observed_contexts: Mutex<Vec<Vec<Json>>>,
}

impl ScriptedModel {
    fn new(steps: Vec<AskHandler>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            observed_contexts: Mutex::new(Vec::new()),
        }
    }
}

impl Model for ScriptedModel {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        self.observed_contexts
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.context.to_vec());
        let step = self
            .steps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();
        match step {
            Some(handler) => handler(request, cancel, live),
            None => Err(Fault::Fatal("unexpected extra Model::ask call".to_owned())),
        }
    }
}

fn new_cancel(flag: bool) -> Cancel {
    Arc::new(AtomicBool::new(flag))
}

#[test]
fn auto_mode_delegates_directly_without_invoking_approver() -> TestResult {
    let inner = CountingExecutor::new(Exit::Code(0));
    let approver_calls = Arc::new(AtomicUsize::new(0));
    let approver_counter = Arc::clone(&approver_calls);
    let gate = ManualGate::new(
        inner.clone(),
        ApprovalMode::Auto,
        Arc::new(move |_req: &ApprovalRequest, _cancel: &Cancel| {
            approver_counter.fetch_add(1, Ordering::SeqCst);
            ApprovalDecision::Deny("should not be called".to_owned())
        }),
    );

    assert_eq!(gate.mode(), ApprovalMode::Auto);
    let exit = gate.run(
        "echo ok",
        Duration::from_secs(5),
        tempfile()?,
        &new_cancel(false),
    )?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(approver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inner.count(), 1);
    assert_eq!(inner.recorded_commands(), vec!["echo ok"]);
    Ok(())
}

#[test]
fn manual_mode_allow_and_deny_including_default_empty_reason() -> TestResult {
    let inner_allow = CountingExecutor::new(Exit::Code(0));
    let allow_gate = ManualGate::new(
        inner_allow.clone(),
        ApprovalMode::Manual,
        Arc::new(|_req: &ApprovalRequest, _cancel: &Cancel| ApprovalDecision::Allow),
    );
    assert_eq!(allow_gate.mode(), ApprovalMode::Manual);
    let exit = allow_gate.run(
        "ls -la",
        Duration::from_secs(3),
        tempfile()?,
        &new_cancel(false),
    )?;
    assert_eq!(exit, Exit::Code(0));
    assert_eq!(inner_allow.count(), 1);

    // Explicit reason preserved and trimmed; inner executor is never invoked.
    let inner_deny = CountingExecutor::new(Exit::Code(0));
    let deny_gate = ManualGate::new(
        inner_deny.clone(),
        ApprovalMode::Manual,
        Arc::new(|_req: &ApprovalRequest, _cancel: &Cancel| {
            ApprovalDecision::Deny("  too risky \n".to_owned())
        }),
    );
    let exit = deny_gate.run(
        "rm -rf /tmp/x",
        Duration::from_secs(3),
        tempfile()?,
        &new_cancel(false),
    )?;
    assert_eq!(exit, Exit::Denied("too risky".to_owned()));
    assert_eq!(inner_deny.count(), 0);

    // Empty or whitespace-only reason defaults cleanly to "denied by operator".
    for blank in ["", "   \t\n "] {
        let blank_owned = blank.to_owned();
        let inner_blank = CountingExecutor::new(Exit::Code(0));
        let blank_gate = ManualGate::new(
            inner_blank.clone(),
            ApprovalMode::Manual,
            Arc::new(move |_req: &ApprovalRequest, _cancel: &Cancel| {
                ApprovalDecision::Deny(blank_owned.clone())
            }),
        );
        let exit = blank_gate.run(
            "echo blocked",
            Duration::from_secs(3),
            tempfile()?,
            &new_cancel(false),
        )?;
        assert_eq!(exit, Exit::Denied("denied by operator".to_owned()));
        assert_eq!(inner_blank.count(), 0);
    }
    Ok(())
}

#[test]
fn non_interactive_approver_fails_closed_immediately() -> TestResult {
    let inner = CountingExecutor::new(Exit::Code(0));
    let manual_gate = ManualGate::non_interactive(inner.clone(), ApprovalMode::Manual);
    let exit = manual_gate.run(
        "echo hi",
        Duration::from_secs(10),
        tempfile()?,
        &new_cancel(false),
    )?;
    assert_eq!(
        exit,
        Exit::Denied("manual approval required in non-interactive mode".to_owned())
    );
    assert_eq!(inner.count(), 0);

    // Direct Approver impl returns the same fail-closed decision.
    let direct_req = ApprovalRequest::new("echo hi", Duration::from_secs(10));
    assert_eq!(
        kalita_host::Approver::approve(&NonInteractiveApprover, &direct_req, &new_cancel(false)),
        ApprovalDecision::Deny("manual approval required in non-interactive mode".to_owned())
    );

    // Auto mode with `non_interactive` still delegates without denying.
    let auto_gate = ManualGate::non_interactive(inner.clone(), ApprovalMode::Auto);
    let auto_exit = auto_gate.run(
        "echo ok",
        Duration::from_secs(10),
        tempfile()?,
        &new_cancel(false),
    )?;
    assert_eq!(auto_exit, Exit::Code(0));
    assert_eq!(inner.count(), 1);
    Ok(())
}

#[test]
fn manual_mode_computes_wysiwyg_escaping_and_hidden_chars_flag() -> TestResult {
    let seen: Arc<Mutex<Vec<ApprovalRequest>>> = Arc::new(Mutex::new(Vec::new()));
    let seen_cb = Arc::clone(&seen);
    let inner = CountingExecutor::new(Exit::Code(0));
    let gate = ManualGate::new(
        inner.clone(),
        ApprovalMode::Manual,
        Arc::new(move |req: &ApprovalRequest, _cancel: &Cancel| {
            seen_cb
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(req.clone());
            ApprovalDecision::Deny("inspected".to_owned())
        }),
    );

    let clean_cmd = "echo hello\necho world";
    let spoof_cmd = "echo safe\r\x1b[31mrm -rf /\t\u{202e}txt";
    let timeout = Duration::from_secs(42);

    let _ = gate.run(clean_cmd, timeout, tempfile()?, &new_cancel(false))?;
    let _ = gate.run(spoof_cmd, timeout, tempfile()?, &new_cancel(false))?;

    let requests = seen
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(requests.len(), 2);

    assert_eq!(requests[0].command, clean_cmd);
    assert_eq!(requests[0].display_command, clean_cmd);
    assert!(!requests[0].hidden_chars);
    assert_eq!(requests[0].timeout, timeout);

    assert_eq!(requests[1].command, spoof_cmd);
    assert!(requests[1].hidden_chars);
    assert_eq!(requests[1].timeout, timeout);
    assert!(requests[1].display_command.contains("\\r"));
    assert!(requests[1].display_command.contains("\\x1b"));
    assert!(requests[1].display_command.contains("\\t"));
    assert!(requests[1].display_command.contains("\\u{202e}"));
    assert!(!requests[1].display_command.contains('\x1b'));
    assert!(!requests[1].display_command.contains('\r'));
    assert!(!requests[1].display_command.contains('\t'));
    assert!(!requests[1].display_command.contains('\u{202e}'));
    assert_eq!(inner.count(), 0);
    Ok(())
}

#[test]
fn cancellation_before_and_during_approval_returns_cancelled_without_running() -> TestResult {
    // 1. Pre-cancelled skips both approver and inner executor.
    let inner_pre = CountingExecutor::new(Exit::Code(0));
    let approver_calls = Arc::new(AtomicUsize::new(0));
    let approver_counter = Arc::clone(&approver_calls);
    let gate_pre = ManualGate::new(
        inner_pre.clone(),
        ApprovalMode::Manual,
        Arc::new(move |_req: &ApprovalRequest, _cancel: &Cancel| {
            approver_counter.fetch_add(1, Ordering::SeqCst);
            ApprovalDecision::Allow
        }),
    );
    let exit_pre = gate_pre.run(
        "echo never",
        Duration::from_secs(5),
        tempfile()?,
        &new_cancel(true),
    )?;
    assert_eq!(exit_pre, Exit::Cancelled);
    assert_eq!(approver_calls.load(Ordering::SeqCst), 0);
    assert_eq!(inner_pre.count(), 0);

    // 2. Cancelled while operator is deciding returns Cancelled even if approver returns Allow.
    let inner_mid = CountingExecutor::new(Exit::Code(0));
    let gate_mid = ManualGate::new(
        inner_mid.clone(),
        ApprovalMode::Manual,
        Arc::new(|_req: &ApprovalRequest, cancel: &Cancel| {
            cancel.store(true, Ordering::Release);
            ApprovalDecision::Allow
        }),
    );
    let cancel_mid = new_cancel(false);
    let exit_mid = gate_mid.run(
        "echo never",
        Duration::from_secs(5),
        tempfile()?,
        &cancel_mid,
    )?;
    assert_eq!(exit_mid, Exit::Cancelled);
    assert_eq!(inner_mid.count(), 0);
    Ok(())
}

fn base_session(root: &Path) -> Session {
    Session {
        version: VERSION,
        format: "test".to_owned(),
        model: "fake-model".to_owned(),
        root: root.to_string_lossy().into_owned(),
        system: "sys".to_owned(),
        tool: json!({"name": "bash"}),
        parent: None,
    }
}

fn manual_host_config() -> HostConfig {
    HostConfig {
        limits: Limits {
            turns: 10,
            cost: 10.0,
            window: 100_000,
        },
        unload: UnloadConfig {
            mode: UnloadMode::Off,
            ..UnloadConfig::default()
        },
        auto_mode: false,
        ..HostConfig::default()
    }
}

fn single_call_model(command: &str) -> Arc<ScriptedModel> {
    let cmd = command.to_owned();
    Arc::new(ScriptedModel::new(vec![
        Box::new(move |_req, _cancel, _live| {
            Ok(Reply {
                items: vec![json!({"role": "assistant", "content": "calling bash"})],
                text: "calling bash".to_owned(),
                calls: vec![Call {
                    id: "c1".to_owned(),
                    command: Ok(cmd.clone()),
                    timeout_s: Some(5),
                    label: Some("c1".to_owned()),
                }],
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }),
        Box::new(|_req, _cancel, _live| {
            Ok(Reply {
                items: vec![json!({"role": "assistant", "content": "acknowledged denial"})],
                text: "acknowledged denial".to_owned(),
                calls: vec![],
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        }),
    ]))
}

#[test]
fn host_with_manual_gate_records_denied_skips_exec_and_does_not_read_transcript() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "manual_deny_e2e")?;
    let inner = CountingExecutor::new(Exit::Code(0));
    let gate = Arc::new(ManualGate::new(
        inner.clone(),
        ApprovalMode::Manual,
        Arc::new(|req: &ApprovalRequest, _cancel: &Cancel| {
            assert_eq!(req.command, "echo should_not_run");
            ApprovalDecision::Deny("operator said no".to_owned())
        }),
    ));
    let model = single_call_model("echo should_not_run");

    let mut events = Vec::new();
    let mut host = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        Arc::clone(&model),
        gate,
        manual_host_config(),
        |e| events.push(e),
    )?;

    // Corrupt `transcript.json` after opening so any attempt to read it on denial
    // would emit an `Event::Problem("transcript.json edit rejected: ...")`.
    fs::write(layout.transcript_path(), b"{invalid json")?;

    host.run_user(
        "run command".to_owned(),
        json!({"role": "user", "content": "run command"}),
        true,
        |e| events.push(e),
    )?;

    assert_eq!(host.state().phase, Phase::Idle);
    assert_eq!(inner.count(), 0);
    assert!(!host.state().edited);
    assert!(
        !events.iter().any(|e| matches!(e, Event::Problem(_))),
        "transcript.json must not be read on denial, got events: {events:?}"
    );

    let saw_denied_event = events.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| {
            matches!(
                r,
                Record::End {
                    status: RunStatus::Denied,
                    ..
                }
            )
        }),
        _ => false,
    });
    assert!(
        saw_denied_event,
        "expected Record::End with RunStatus::Denied"
    );

    let second_ctx = &model
        .observed_contexts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)[1];
    let second_ctx_json = serde_json::to_string(second_ctx)?;
    assert!(second_ctx_json.contains("[denied: operator said no]"));

    // Verify durable journal also persisted `Record::End { status: RunStatus::Denied, .. }`.
    drop(host);
    let reopened = Journal::open(&layout)?;
    assert!(reopened.records.iter().any(|r| {
        matches!(
            r,
            Record::End {
                status: RunStatus::Denied,
                ..
            }
        )
    }));
    Ok(())
}
