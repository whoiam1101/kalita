/*!
 * Integration tests for `Host::run_user_with_note`: verifies atomic persistence
 * of `Record::User { human: true }` followed by `Record::User { human: false }`
 * before `Record::Ask`, preservation of `VERSION = 1`, `same_start`,
 * `edited = false`, `Session.system`, cold-cache idle unload compatibility,
 * and clean journal reopen/replay.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Price, Record, Reply, RunStatus, Session, Usage,
    VERSION, Wire,
    ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
};
use kalita_host::{
    BashRunner, Host, HostConfig, HostError, Journal, RunnerConfig, SessionLayout, UnloadConfig,
    UnloadMode,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    error::Error,
    fs::File,
    io::{self, Write},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;
type AskHandler = Box<dyn Fn(&Request<'_>, &Cancel, &dyn Fn(Live)) -> Result<Reply, Fault> + Send>;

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

struct RecordingModel {
    steps: Mutex<VecDeque<AskHandler>>,
    seen_edited: Mutex<Vec<bool>>,
    seen_systems: Mutex<Vec<String>>,
    seen_contexts: Mutex<Vec<Vec<Json>>>,
}

impl RecordingModel {
    fn new(steps: Vec<AskHandler>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
            seen_edited: Mutex::new(Vec::new()),
            seen_systems: Mutex::new(Vec::new()),
            seen_contexts: Mutex::new(Vec::new()),
        }
    }
}

impl Model for RecordingModel {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        self.seen_edited
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.edited);
        self.seen_systems
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push(request.session.system.clone());
        self.seen_contexts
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

fn base_session(root: &Path) -> Session {
    Session {
        version: VERSION,
        format: "test".to_owned(),
        model: "fake-model".to_owned(),
        root: root.to_string_lossy().into_owned(),
        system: "immutable-system-prompt".to_owned(),
        tool: json!({"name": "bash"}),
        parent: None,
    }
}

fn done_reply(text: &str) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "content": text})],
        text: text.to_owned(),
        calls: vec![],
        finish: Finish::Complete,
        usage: Usage::default(),
    }
}

#[test]
fn run_user_with_note_records_atomic_human_and_note_preserving_prefix_and_version() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "auto_ctx")?;
    let model = Arc::new(RecordingModel::new(vec![
        Box::new(|_, _, _| Ok(done_reply("first reply"))),
        Box::new(|_, _, _| Ok(done_reply("second reply"))),
    ]));
    let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));
    let config = HostConfig {
        limits: Limits {
            turns: 10,
            cost: 10.0,
            window: 200_000,
        },
        unload: UnloadConfig {
            mode: UnloadMode::Off,
            ..UnloadConfig::default()
        },
        ..HostConfig::default()
    };

    let mut events = Vec::new();
    let mut host = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        Arc::clone(&model),
        Arc::clone(&exec),
        config.clone(),
        |e| events.push(e),
    )?;

    let user1 = json!({"role": "user", "content": "fix runner bug"});
    let note1 = json!({"role": "note", "content": "[memory] pitfall: sigterm-group-delay"});
    host.run_user_with_note(
        "fix runner bug".to_owned(),
        user1.clone(),
        "[memory] pitfall: sigterm-group-delay".to_owned(),
        note1.clone(),
        |e| events.push(e),
    )?;

    assert_eq!(host.state().phase, Phase::Idle);
    assert!(!host.state().edited);
    assert_eq!(VERSION, 1);

    // Inspect the exact first turn batch: User(human: true), User(human: false), Ask.
    let saved_batches: Vec<&[Record]> = events
        .iter()
        .filter_map(|e| match e {
            Event::Saved(recs) => Some(recs.as_slice()),
            _ => None,
        })
        .collect();
    let turn1_batch = saved_batches[1];
    assert_eq!(turn1_batch.len(), 3);
    assert!(matches!(
        &turn1_batch[0],
        Record::User { human: true, text, .. } if text == "fix runner bug"
    ));
    assert!(matches!(
        &turn1_batch[1],
        Record::User { human: false, text, .. } if text == "[memory] pitfall: sigterm-group-delay"
    ));
    assert!(matches!(&turn1_batch[2], Record::Ask { .. }));

    // Turn 2 appends cleanly on top of Turn 1 with `same_start` prefix preserved and `edited = false`.
    let user2 = json!({"role": "user", "content": "follow up"});
    let note2 = json!({"role": "note", "content": "[memory] invariant: no-orphan-processes"});
    host.run_user_with_note(
        "follow up".to_owned(),
        user2.clone(),
        "[memory] invariant: no-orphan-processes".to_owned(),
        note2.clone(),
        |e| events.push(e),
    )?;

    let edited_flags = model
        .seen_edited
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(edited_flags, vec![false, false]);

    let systems = model
        .seen_systems
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(
        systems,
        vec![
            "immutable-system-prompt".to_owned(),
            "immutable-system-prompt".to_owned()
        ]
    );

    let contexts = model
        .seen_contexts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    assert_eq!(contexts[0], vec![user1.clone(), note1.clone()]);
    assert!(
        contexts[1].starts_with(&contexts[0]),
        "turn 2 context must preserve turn 1 prefix (same_start)"
    );
    let expected_context = host.state().context.clone();
    assert!(!host.state().edited);

    // Reopening from journal.jsonl replays identically under VERSION = 1 with zero Record::Edit.
    drop(host);
    verify_reopen_without_edits(&layout, exec, config, &expected_context)
}

fn verify_reopen_without_edits(
    layout: &SessionLayout,
    exec: Arc<BashRunner>,
    config: HostConfig,
    expected_context: &[Json],
) -> TestResult {
    let opened = Journal::open(layout)?;
    assert!(
        !opened
            .records
            .iter()
            .any(|r| matches!(r, Record::Edit { .. }))
    );
    assert!(matches!(
        opened.records.first(),
        Some(Record::Open(s)) if s.version == VERSION
    ));
    drop(opened);

    let reopened = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        Arc::new(RecordingModel::new(vec![])),
        exec,
        config,
        |_| {},
    )?;
    assert_eq!(reopened.state().phase, Phase::Idle);
    assert!(!reopened.state().edited);
    assert_eq!(reopened.state().context, expected_context);
    assert_eq!(
        reopened.state().session.as_ref().map(|s| s.system.as_str()),
        Some("immutable-system-prompt")
    );
    Ok(())
}

fn single_call_reply(id: &str) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "content": format!("running {id}")})],
        text: format!("running {id}"),
        calls: vec![Call {
            id: id.to_owned(),
            command: Ok(format!("cmd_{id}")),
            timeout_s: Some(5),
            label: Some(id.to_owned()),
        }],
        finish: Finish::Complete,
        usage: Usage::default(),
    }
}

struct BigOutputExecutor;
impl Executor for BigOutputExecutor {
    fn run(
        &self,
        cmd: &str,
        _timeout: Duration,
        mut out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        let line = format!("OUT[{cmd}]:{}\n", "x".repeat(16_000));
        out.write_all(line.as_bytes())?;
        Ok(Exit::Code(0))
    }
}

#[test]
fn run_user_with_note_triggers_cold_cache_idle_unload_before_submitting() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "auto_ctx_cold_unload")?;
    let now = Arc::new(AtomicU64::new(10_000));
    let clock = Arc::clone(&now);

    let model = Arc::new(RecordingModel::new(vec![
        // Turn 1 produces 5 sequential 16 KB outputs (2 unloadable + 3 protected).
        Box::new(|_, _, _| Ok(single_call_reply("c0"))),
        Box::new(|_, _, _| Ok(single_call_reply("c1"))),
        Box::new(|_, _, _| Ok(single_call_reply("c2"))),
        Box::new(|_, _, _| Ok(single_call_reply("c3"))),
        Box::new(|_, _, _| Ok(single_call_reply("c4"))),
        Box::new(|_, _, _| Ok(done_reply("turn1 done"))),
        // Turn 2 arrives after cache TTL expires.
        Box::new(|_, _, _| Ok(done_reply("turn2 done"))),
    ]));

    let config = HostConfig {
        limits: Limits {
            turns: 20,
            cost: 100.0,
            window: 200_000,
        },
        unload: UnloadConfig {
            mode: UnloadMode::Apply,
            price: Some(Price {
                input: 4.0,
                cached: 0.2,
                cache_write: 5.0,
                output: 20.0,
            }),
            cache_ttl_s: 300,
        },
        ..HostConfig::default()
    };

    let mut host = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        Arc::clone(&model),
        Arc::new(BigOutputExecutor),
        config,
        |_| {},
    )?
    .with_clock(move || clock.load(Ordering::SeqCst));

    let mut turn1_events = Vec::new();
    host.run_user(
        "seed outputs".to_owned(),
        json!({"role": "user", "content": "seed outputs"}),
        true,
        |e| turn1_events.push(e),
    )?;
    assert!(
        !turn1_events
            .iter()
            .any(|e| matches!(e, Event::Unload { .. })),
        "warm turn 1 should not unload before cache TTL expires"
    );

    // Advance clock past `cache_ttl_s` (300s) so cache is cold before `run_user_with_note`.
    now.store(310_000, Ordering::SeqCst);

    let mut turn2_events = Vec::new();
    let user2 = json!({"role": "user", "content": "cold follow-up"});
    let note2 = json!({"role": "note", "content": "[memory] decision: d01"});
    host.run_user_with_note(
        "cold follow-up".to_owned(),
        user2,
        "[memory] decision: d01".to_owned(),
        note2,
        |e| turn2_events.push(e),
    )?;

    let unload_pos = turn2_events
        .iter()
        .position(|e| matches!(e, Event::Unload { applied: true, .. }))
        .expect("expected applied cold-cache Event::Unload before run_user_with_note");
    let turn2_ask_pos = turn2_events
        .iter()
        .position(|e| {
            matches!(
                e,
                Event::Saved(recs)
                    if recs.iter().any(|r| matches!(r, Record::User { human: true, text, .. } if text == "cold follow-up"))
                        && recs.iter().any(|r| matches!(r, Record::User { human: false, text, .. } if text == "[memory] decision: d01"))
                        && recs.iter().any(|r| matches!(r, Record::Ask { .. }))
            )
        })
        .expect("expected atomic User(true) + User(false) + Ask batch after cold unload");
    assert!(
        unload_pos < turn2_ask_pos,
        "cold-cache unload must precede the new human+note turn"
    );

    let contexts = model
        .seen_contexts
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .clone();
    let last_ctx_json = serde_json::to_string(contexts.last().expect("turn 2 context"))?;
    assert!(last_ctx_json.contains("[unloaded: full output in $KALITA_WORK/"));
    assert!(last_ctx_json.contains("[memory] decision: d01"));
    Ok(())
}

#[test]
fn run_user_with_note_rejects_poisoned_host() -> TestResult {
    struct PanickingModel;
    impl Model for PanickingModel {
        fn ask(&self, _: &Request, _: &Cancel, _: &dyn Fn(Live)) -> Result<Reply, Fault> {
            panic!("intentional worker panic");
        }
    }

    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "auto_ctx_poison")?;
    let mut host = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        Arc::new(PanickingModel),
        Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default())),
        HostConfig::default(),
        |_| {},
    )?;

    let err = host
        .run_user_with_note(
            "boom".to_owned(),
            json!({"role": "user", "content": "boom"}),
            "[memory] note".to_owned(),
            json!({"role": "note", "content": "[memory] note"}),
            |_| {},
        )
        .expect_err("expected WorkerPanicked");
    assert!(matches!(err, HostError::WorkerPanicked));

    let poisoned = host
        .run_user_with_note(
            "after".to_owned(),
            json!({"role": "user", "content": "after"}),
            "[memory] note".to_owned(),
            json!({"role": "note", "content": "[memory] note"}),
            |_| {},
        )
        .expect_err("expected Poisoned");
    assert!(matches!(poisoned, HostError::Poisoned));
    Ok(())
}
