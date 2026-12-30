/*!
 * Integration tests for `kalita_host::Host` control and lifecycle paths:
 * moved project roots (`Record::Open`), unexpected cache-miss `Event::Problem`,
 * and mid-turn `HostController::interrupt` cancelling active `Model::ask` and
 * `BashRunner::run` operations cleanly.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Record, Reply, RunStatus, Session, Stop, Usage,
    VERSION, Wire,
    ports::{Cancel, Event, Live, Model, Request},
};
use kalita_host::{
    BashRunner, Host, HostConfig, HostError, Journal, RunnerConfig, SessionLayout, UnloadConfig,
    UnloadMode,
};
use serde_json::json;
use std::{
    collections::VecDeque,
    error::Error,
    fs, io,
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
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

struct ScriptedModel(Mutex<VecDeque<AskHandler>>);

impl ScriptedModel {
    fn new(steps: Vec<AskHandler>) -> Self {
        Self(Mutex::new(steps.into()))
    }
}

impl Model for ScriptedModel {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        let step = self
            .0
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
        system: "sys".to_owned(),
        tool: json!({"name": "bash"}),
        parent: None,
    }
}

fn base_config() -> HostConfig {
    HostConfig {
        limits: Limits {
            turns: 20,
            cost: 100.0,
            window: 200_000,
        },
        unload: UnloadConfig {
            mode: UnloadMode::Off,
            ..UnloadConfig::default()
        },
        ..HostConfig::default()
    }
}

fn done_reply(text: &str, usage: Usage) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "content": text})],
        text: text.to_owned(),
        calls: vec![],
        finish: Finish::Complete,
        usage,
    }
}

fn copy_dir_all(src: &Path, dst: &Path) -> io::Result<()> {
    fs::create_dir_all(dst)?;
    for entry in fs::read_dir(src)? {
        let entry = entry?;
        let target = dst.join(entry.file_name());
        if entry.file_type()?.is_dir() {
            copy_dir_all(&entry.path(), &target)?;
        } else {
            fs::copy(entry.path(), target)?;
        }
    }
    Ok(())
}

fn user_item(text: &str) -> Json {
    json!({"role": "user", "content": text})
}

fn open_host(
    layout: &SessionLayout,
    session: Session,
    steps: Vec<AskHandler>,
    on_event: impl FnMut(Event),
) -> Result<Host<TestWire, ScriptedModel, BashRunner>, HostError> {
    let model = Arc::new(ScriptedModel::new(steps));
    let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));
    Host::open(
        layout.clone(),
        session,
        TestWire,
        model,
        exec,
        base_config(),
        on_event,
    )
}

#[test]
fn moved_project_root_persists_record_open_with_new_root() -> TestResult {
    let dir_a = tempdir()?;
    let layout_a = SessionLayout::prepare(dir_a.path(), "moved_sess")?;
    let mut host_a = open_host(
        &layout_a,
        base_session(layout_a.project_root()),
        vec![Box::new(|_, _, _| {
            Ok(done_reply("hello", Usage::default()))
        })],
        |_| {},
    )?;
    host_a.run_user("hi".to_owned(), user_item("hi"), true, |_| {})?;
    drop(host_a);

    let dir_b = tempdir()?;
    copy_dir_all(&dir_a.path().join(".kalita"), &dir_b.path().join(".kalita"))?;
    let layout_b = SessionLayout::prepare(dir_b.path(), "moved_sess")?;
    let mut reopen_events = Vec::new();
    let host_b = open_host(
        &layout_b,
        base_session(layout_b.project_root()),
        vec![],
        |e| reopen_events.push(e),
    )?;

    let expected_root = layout_b.project_root().to_string_lossy().into_owned();
    assert_eq!(
        host_b.state().session.as_ref().map(|s| s.root.as_str()),
        Some(expected_root.as_str())
    );
    let saved_open = reopen_events.iter().any(|e| match e {
        Event::Saved(records) => records
            .iter()
            .any(|r| matches!(r, Record::Open(s) if s.root == expected_root)),
        _ => false,
    });
    assert!(saved_open, "expected Record::Open for moved root");
    drop(host_b);

    let replayed = Journal::open(&layout_b)?;
    let open_roots: Vec<&str> = replayed
        .records
        .iter()
        .filter_map(|r| match r {
            Record::Open(s) => Some(s.root.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(open_roots.len(), 2);
    assert_eq!(open_roots[1], expected_root);
    Ok(())
}

#[test]
fn unexpected_cache_miss_emits_problem_with_missed_token_count() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "cache_miss")?;
    let mut events = Vec::new();
    let mut host = open_host(
        &layout,
        base_session(layout.project_root()),
        vec![
            Box::new(|_, _, _| {
                Ok(done_reply(
                    "turn 1",
                    Usage {
                        context: 500,
                        input: 500,
                        cached: 0,
                        cache_write: 500,
                        output: 20,
                        cost: Some(0.01),
                    },
                ))
            }),
            Box::new(|_, _, _| {
                Ok(done_reply(
                    "turn 2",
                    Usage {
                        context: 600,
                        input: 600,
                        cached: 100,
                        cache_write: 500,
                        output: 20,
                        cost: Some(0.02),
                    },
                ))
            }),
        ],
        |e| events.push(e),
    )?;

    host.run_user("one".into(), user_item("one"), true, |e| events.push(e))?;
    assert!(!events.iter().any(|e| matches!(e, Event::Problem(_))));

    host.run_user("two".into(), user_item("two"), true, |e| events.push(e))?;
    assert_eq!(host.state().missed, 400);
    assert!(
        events.iter().any(
            |e| matches!(e, Event::Problem(p) if p.contains("400") && p.contains("cache miss"))
        ),
        "expected cache miss Event::Problem, got {events:?}"
    );
    Ok(())
}

#[test]
fn interrupt_cancels_active_ask_cleanly() -> TestResult {
    let dir1 = tempdir()?;
    let layout1 = SessionLayout::prepare(dir1.path(), "int_ask")?;
    let (entered_tx, entered_rx) = mpsc::channel();
    let ask_saw_cancel = Arc::new(AtomicBool::new(false));
    let cancel_flag = Arc::clone(&ask_saw_cancel);

    let mut host1 = open_host(
        &layout1,
        base_session(layout1.project_root()),
        vec![Box::new(move |_, cancel, _| {
            let _ = entered_tx.send(());
            let deadline = Instant::now() + Duration::from_secs(5);
            while !cancel.load(Ordering::Acquire) && Instant::now() < deadline {
                thread::sleep(Duration::from_millis(5));
            }
            cancel_flag.store(cancel.load(Ordering::Acquire), Ordering::SeqCst);
            Err(Fault::Fatal("cancelled".to_owned()))
        })],
        |_| {},
    )?;
    let ctrl1 = host1.controller();
    let killer1 = thread::spawn(move || {
        if entered_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            let _ = ctrl1.interrupt();
        }
    });

    let mut events1 = Vec::new();
    host1.run_user(
        "wait".into(),
        json!({"role": "user", "content": "wait"}),
        true,
        |e| events1.push(e),
    )?;
    let _ = killer1.join();
    assert_eq!(host1.state().phase, Phase::Idle);
    assert!(ask_saw_cancel.load(Ordering::SeqCst));
    assert!(events1.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Interrupted,
                ..
            }
        )),
        _ => false,
    }));
    Ok(())
}

#[test]
fn interrupt_cancels_active_bash_run_cleanly() -> TestResult {
    let dir2 = tempdir()?;
    let layout2 = SessionLayout::prepare(dir2.path(), "int_run")?;
    let marker = layout2.work_dir().join("started_sleep");
    let cmd = format!("touch '{}' && sleep 30", marker.display());
    let mut host2 = open_host(
        &layout2,
        base_session(layout2.project_root()),
        vec![Box::new(move |_, _, _| {
            Ok(Reply {
                items: vec![json!({"role": "assistant", "content": "sleeping"})],
                text: "sleeping".to_owned(),
                calls: vec![Call {
                    id: "sleep".to_owned(),
                    command: Ok(cmd.clone()),
                    timeout_s: Some(10),
                    label: Some("sleep".to_owned()),
                }],
                finish: Finish::Complete,
                usage: Usage::default(),
            })
        })],
        |_| {},
    )?;
    let ctrl2 = host2.controller();
    let marker_watch = marker.clone();
    let killer2 = thread::spawn(move || {
        let deadline = Instant::now() + Duration::from_secs(5);
        while !marker_watch.exists() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(5));
        }
        let _ = ctrl2.interrupt();
    });

    let mut events2 = Vec::new();
    host2.run_user(
        "sleep".into(),
        json!({"role": "user", "content": "sleep"}),
        true,
        |e| events2.push(e),
    )?;
    let _ = killer2.join();
    assert_eq!(host2.state().phase, Phase::Idle);
    assert!(events2.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| matches!(
            r,
            Record::End {
                status: RunStatus::Interrupted,
                ..
            }
        )),
        _ => false,
    }));
    assert!(events2.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Interrupted,
                ..
            }
        )),
        _ => false,
    }));
    Ok(())
}

#[test]
fn reopen_rejects_mismatched_identity_and_records_model_change() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "reopen_meta")?;
    let initial = base_session(layout.project_root());
    let mut host = open_host(
        &layout,
        initial.clone(),
        vec![Box::new(|_, _, _| Ok(done_reply("ok", Usage::default())))],
        |_| {},
    )?;
    host.run_user("hi".into(), user_item("hi"), true, |_| {})?;
    drop(host);

    let bad_cases = [
        Session {
            version: VERSION + 1,
            ..initial.clone()
        },
        Session {
            format: "other".to_owned(),
            ..initial.clone()
        },
        Session {
            system: "different".to_owned(),
            ..initial.clone()
        },
        Session {
            tool: json!({"name": "other"}),
            ..initial.clone()
        },
    ];
    for bad in bad_cases {
        let err = open_host(&layout, bad, vec![], |_| {})
            .err()
            .ok_or("expected Illegal on mismatched session reopen")?;
        assert!(matches!(err, HostError::Illegal(_)), "got {err}");
    }

    let upgraded = Session {
        model: "fake-model-v2".to_owned(),
        ..initial
    };
    let mut events = Vec::new();
    let reopened = open_host(&layout, upgraded, vec![], |e| events.push(e))?;
    assert_eq!(
        reopened.state().session.as_ref().map(|s| s.model.as_str()),
        Some("fake-model-v2")
    );
    assert!(events.iter().any(|e| {
        match e {
            Event::Saved(recs) => recs
                .iter()
                .any(|r| matches!(r, Record::Open(s) if s.model == "fake-model-v2")),
            _ => false,
        }
    }));
    Ok(())
}

#[test]
fn host_edit_drive_and_controller_user_queuing_work_end_to_end() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "ctrl_queue")?;
    let (in_ask_tx, in_ask_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(Mutex::new(release_rx));

    let model = Arc::new(ScriptedModel::new(vec![
        Box::new(move |_, _, _| {
            let _ = in_ask_tx.send(());
            let _ = release_rx
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .recv_timeout(Duration::from_secs(5));
            Ok(done_reply("first reply", Usage::default()))
        }),
        Box::new(|req, _, _| {
            let joined = serde_json::to_string(req.context).unwrap_or_default();
            assert!(joined.contains("queued mid-turn"));
            Ok(done_reply("second reply", Usage::default()))
        }),
    ]));
    let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));
    let mut host = Host::open(
        layout.clone(),
        base_session(layout.project_root()),
        TestWire,
        model,
        exec,
        base_config(),
        |_| {},
    )?;

    let ctrl = host.controller();
    // Queue initial user message via HostController and drive via Host::drive.
    assert!(ctrl.user(
        "first".to_owned(),
        json!({"role": "user", "content": "first"}),
        true,
    ));
    let ctrl_mid = ctrl.clone();
    let queuer = thread::spawn(move || {
        if in_ask_rx.recv_timeout(Duration::from_secs(5)).is_ok() {
            let _ = ctrl_mid.user(
                "queued mid-turn".to_owned(),
                json!({"role": "user", "content": "queued mid-turn"}),
                true,
            );
            let _ = release_tx.send(());
        }
    });
    host.drive(|_| {})?;
    let _ = queuer.join();
    assert_eq!(host.state().phase, Phase::Idle);
    assert_eq!(host.state().replies, 2);

    // Direct Host::edit while idle persists Record::Edit; identical edit returns false.
    let mut edited = host.state().context.clone();
    edited.push(json!({"role": "assistant", "content": "manual summary"}));
    assert!(host.edit(edited.clone(), |_| {})?);
    assert!(!host.edit(edited, |_| {})?);
    assert!(host.state().edited);
    Ok(())
}
