/*!
 * Unit tests for `tui_run::bridge`: `SessionLoaded`, live streaming + tailed
 * command output, mid-turn queued `SubmitText` into `State.inbox`, `Interrupt`,
 * `manual` approval roundtrip, and `Stop::Crash` recovery not auto-submitting
 * an initial prompt.
 */
use super::*;
use kalita_core::{
    Call, Fault, Finish, Reply, RunStatus, Usage, VERSION,
    ports::{Cancel, Exit, Live, Request},
};
use kalita_host::{ApprovalMode, Journal, ManualGate};
use kalita_provider::{AnthropicFormat, DEFAULT_SYSTEM_PROMPT, bash_tool_schema};
use kalita_tui::{ApprovalOutcome, ApproveDecision, TuiOptions, UiState};
use std::{
    fs::File,
    io::{self, Write},
    sync::{Barrier, atomic::AtomicUsize},
    time::{Duration, Instant},
};
use tempfile::TempDir;

fn test_session(root: &std::path::Path) -> Session {
    Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "fake-model".to_owned(),
        root: root.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    }
}

fn test_meta() -> SessionMetaDto {
    SessionMetaDto {
        model: "fake-model".to_owned(),
        manual_mode: false,
        branch: None,
        turns_limit: 20,
        cost_limit: 5.0,
        window_limit: 200_000,
        timeout_s: 30,
    }
}

fn reply_text(text: &str) -> Reply {
    Reply {
        items: vec![serde_json::json!({
            "role": "assistant",
            "content": [{ "type": "text", "text": text }]
        })],
        text: text.to_owned(),
        calls: Vec::new(),
        finish: Finish::Complete,
        usage: Usage::default(),
    }
}

fn reply_tool(id: &str, cmd: &str) -> Reply {
    Reply {
        items: vec![serde_json::json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": id,
                "name": "bash",
                "input": { "command": cmd }
            }]
        })],
        text: String::new(),
        calls: vec![Call {
            id: id.to_owned(),
            command: Ok(cmd.to_owned()),
            label: Some(cmd.to_owned()),
            timeout_s: Some(10),
        }],
        finish: Finish::Complete,
        usage: Usage::default(),
    }
}

struct ScriptedModel {
    step: AtomicUsize,
    mode: ScriptMode,
}

enum ScriptMode {
    StreamAndTool,
    BlockFirstAsk(Arc<Barrier>, Arc<Barrier>),
    CountCalls,
}

impl Model for ScriptedModel {
    fn ask(
        &self,
        _req: &Request,
        _cancel: &Cancel,
        on_live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        let idx = self.step.fetch_add(1, Ordering::AcqRel);
        match &self.mode {
            ScriptMode::StreamAndTool => {
                if idx == 0 {
                    on_live(Live::Text("running tool".to_owned()));
                    Ok(reply_tool("c1", "echo hello"))
                } else {
                    on_live(Live::Text("all done".to_owned()));
                    Ok(reply_text("all done"))
                }
            }
            ScriptMode::BlockFirstAsk(entered, release) => {
                if idx == 0 {
                    entered.wait();
                    release.wait();
                    Ok(reply_text("first reply"))
                } else {
                    Ok(reply_text("second reply"))
                }
            }
            ScriptMode::CountCalls => Ok(reply_text("unexpected")),
        }
    }
}

struct FakeExec {
    output: &'static str,
}

impl Executor for FakeExec {
    fn run(
        &self,
        _cmd: &str,
        _timeout: Duration,
        mut out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        out.write_all(self.output.as_bytes())?;
        out.flush()?;
        Ok(Exit::Code(0))
    }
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
    panic!("timed out waiting for expected UiEvent; collected: {events:?}");
}

fn spawn_simple_bridge(
    layout: SessionLayout,
    root: PathBuf,
    model: Arc<ScriptedModel>,
    initial_prompt: Option<String>,
) -> Result<
    (
        SessionBridge,
        mpsc::Receiver<UiEvent>,
        mpsc::Sender<UiAction>,
    ),
    String,
> {
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));
    let bridge = SessionBridge::start(BridgeParams {
        layout,
        session: test_session(&root),
        format: Arc::new(AnthropicFormat),
        model,
        executor: Arc::new(FakeExec { output: "" }),
        host_cfg: HostConfig::default(),
        memory: None,
        approver,
        active_ticket,
        config: BridgeConfig {
            project_root: root,
            meta: test_meta(),
            key_envs: Vec::new(),
            initial_prompt,
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;
    Ok((bridge, ui_rx, act_tx))
}

fn assert_manual_allow_events(events: Vec<UiEvent>, approval_id: u64) {
    let mut state = UiState::new(TuiOptions::default());
    let mut saw_resolved = false;
    let mut saw_live_text = Vec::new();
    let mut saw_cmd_out = String::new();
    let mut saw_cmd_finished = false;
    for ev in events {
        match &ev {
            UiEvent::Core(Event::Live(_, Live::Text(chunk))) => saw_live_text.push(chunk.clone()),
            UiEvent::ApprovalResolved {
                approval_id: id,
                outcome,
            } if *id == approval_id && *outcome == ApprovalOutcome::AllowedOnce => {
                saw_resolved = true;
            }
            UiEvent::CommandOutput { chunk, .. } => saw_cmd_out.push_str(chunk),
            UiEvent::CommandFinished {
                exit_summary,
                total_lines,
                ..
            } => {
                assert_eq!(exit_summary, "ok");
                assert_eq!(*total_lines, 2);
                saw_cmd_finished = true;
            }
            _ => {}
        }
        let _ = state.handle_event(ev, 100);
    }

    assert!(saw_resolved);
    assert!(saw_live_text.iter().any(|s| s.contains("running tool")));
    assert!(saw_live_text.iter().any(|s| s.contains("all done")));
    assert_eq!(saw_cmd_out, "hello from tool\nline 2\n");
    assert!(saw_cmd_finished);
    assert_eq!(state.core().turns, 2);
    let cmd_block_text = state
        .blocks()
        .iter()
        .find(|b| matches!(b.kind, kalita_tui::BlockKind::Command(_)))
        .expect("folded command block")
        .plain_text();
    assert!(
        cmd_block_text.contains("hello from tool"),
        "block: {cmd_block_text}"
    );
    assert!(cmd_block_text.contains("line 2"), "block: {cmd_block_text}");
}

#[test]
fn bridge_streams_live_text_and_tails_command_output_in_manual_mode()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "manual_rt")?;
    let (ui_tx, ui_rx) = mpsc::channel();
    let (act_tx, act_rx) = mpsc::channel();
    let active_ticket = Arc::new(AtomicU64::new(0));
    let approver = Arc::new(TuiApprover::new(ui_tx.clone(), Arc::clone(&active_ticket)));

    let model = Arc::new(ScriptedModel {
        step: AtomicUsize::new(0),
        mode: ScriptMode::StreamAndTool,
    });
    let gate = Arc::new(ManualGate::new(
        FakeExec {
            output: "hello from tool\nline 2\n",
        },
        ApprovalMode::Manual,
        Arc::clone(&approver) as Arc<dyn kalita_host::Approver>,
    ));

    let mut meta = test_meta();
    meta.manual_mode = true;

    let mut bridge = SessionBridge::start(BridgeParams {
        layout,
        session: test_session(&root),
        format: Arc::new(AnthropicFormat),
        model,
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
            initial_prompt: Some("run echo".to_owned()),
        },
        ui_tx,
        actions_tx: act_tx.clone(),
        actions_rx: act_rx,
    })?;

    // Wait for `ApprovalRequested`, approve it, then wait for `Stop::Done`.
    let before_approve = recv_until(&ui_rx, |ev| matches!(ev, UiEvent::ApprovalRequested(_)));
    assert!(matches!(before_approve[0], UiEvent::SessionLoaded { .. }));
    let approval_id = match before_approve.last().expect("approval event") {
        UiEvent::ApprovalRequested(dto) => {
            assert_eq!(dto.command, "echo hello");
            dto.approval_id
        }
        other => panic!("unexpected: {other:?}"),
    };

    act_tx.send(UiAction::Approve {
        approval_id,
        decision: ApproveDecision::AllowOnce,
    })?;

    let rest = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(r, Record::Stop { why: Stop::Done, .. }))
        )
    });

    assert_manual_allow_events(
        before_approve.into_iter().chain(rest).collect(),
        approval_id,
    );

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}

#[test]
fn bridge_queues_mid_turn_submit_text_into_state_inbox() -> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "inbox_rt")?;

    let entered = Arc::new(Barrier::new(2));
    let release = Arc::new(Barrier::new(2));
    let model = Arc::new(ScriptedModel {
        step: AtomicUsize::new(0),
        mode: ScriptMode::BlockFirstAsk(Arc::clone(&entered), Arc::clone(&release)),
    });
    let (mut bridge, ui_rx, act_tx) =
        spawn_simple_bridge(layout, root, model, Some("first".to_owned()))?;

    // Wait until the first `ask()` is actively in flight.
    entered.wait();

    // Submit a second message while busy -> commits immediately into `State.inbox`.
    act_tx.send(UiAction::SubmitText {
        text: "follow-up".to_owned(),
    })?;

    // Confirm `Record::User { text: "follow-up", human: true }` is saved BEFORE releasing `ask()`.
    let _queued_events = recv_until(&ui_rx, |ev| {
        matches!(
            ev,
            UiEvent::Core(Event::Saved(recs))
                if recs.iter().any(|r| matches!(
                    r,
                    Record::User { text, human: true, .. } if text == "follow-up"
                ))
        )
    });

    // Release first `ask()` and confirm both turns complete (`second reply`).
    let _done_events = {
        release.wait();
        recv_until(&ui_rx, |ev| {
            matches!(
                ev,
                UiEvent::Core(Event::Saved(recs))
                    if recs.iter().any(|r| matches!(
                        r,
                        Record::Reply(reply) if reply.text == "second reply"
                    ))
            )
        })
    };

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}

#[test]
fn bridge_crash_recovery_does_not_auto_submit_initial_prompt()
-> Result<(), Box<dyn std::error::Error>> {
    let dir = TempDir::new()?;
    let root = std::fs::canonicalize(dir.path())?;
    let layout = SessionLayout::prepare(&root, "crash_rt")?;

    // Seed a crashed journal (open + user + reply with tool call + Begin without End).
    {
        let mut opened = Journal::open(&layout)?;
        opened.journal.append(&[
            Record::Open(test_session(&root)),
            Record::User {
                at: 1,
                text: "do work".to_owned(),
                item: AnthropicFormat.user("do work"),
                human: true,
            },
            Record::Ask {
                ticket: 0,
                meter: None,
            },
            Record::Reply(reply_tool("call1", "rm -rf build")),
            Record::Begin {
                ticket: 1,
                out: "out/0001.out".to_owned(),
            },
        ])?;
    }

    let model = Arc::new(ScriptedModel {
        step: AtomicUsize::new(0),
        mode: ScriptMode::CountCalls,
    });
    let model_check = Arc::clone(&model);
    let (mut bridge, ui_rx, act_tx) =
        spawn_simple_bridge(layout, root, model, Some("must NOT auto-submit".to_owned()))?;

    let first = ui_rx
        .recv_timeout(Duration::from_secs(2))
        .expect("SessionLoaded");
    let mut state = UiState::new(TuiOptions::default());
    match &first {
        UiEvent::SessionLoaded { replay, .. } => {
            assert!(replay.iter().any(|r| matches!(
                r,
                Record::End {
                    status: RunStatus::Unknown,
                    ..
                }
            )));
            assert!(replay.iter().any(|r| matches!(
                r,
                Record::Stop {
                    why: Stop::Crash,
                    ..
                }
            )));
        }
        other => panic!("expected SessionLoaded, got {other:?}"),
    }
    let _ = state.handle_event(first, 10);
    assert!(state.crash_banner().is_some());

    // Brief settle to verify initial_prompt was NOT submitted to the model.
    thread::sleep(Duration::from_millis(50));
    assert_eq!(model_check.step.load(Ordering::Acquire), 0);

    let _ = act_tx.send(UiAction::Quit);
    drop(act_tx);
    bridge.shutdown()?;
    Ok(())
}
