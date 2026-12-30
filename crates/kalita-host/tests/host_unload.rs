/*!
 * Integration tests for `Host` context unloading: `Stop::Overflow` fallback
 * unloading (keeping the last 3 outputs intact and avoiding infinite loops) and
 * idle `plan()` unloading across `Count` / `Apply` modes, model-edited item
 * protection, and deterministic `cache_ttl_s` cold-cache detection.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Price, Record, Reply, RunStatus, Session, Stop,
    Usage, VERSION, Wire,
    ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
};
use kalita_host::{Host, HostConfig, SessionLayout, UnloadConfig, UnloadMode};
use serde_json::json;
use std::{
    collections::VecDeque,
    error::Error,
    fs::File,
    io::{self, Write},
    path::{Path, PathBuf},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::Duration,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const OPUS_PRICE: Price = Price {
    input: 4.0,
    cached: 0.2,
    cache_write: 5.0,
    output: 20.0,
};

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

struct QueueModel {
    responses: Mutex<VecDeque<Result<Reply, Fault>>>,
    calls: AtomicUsize,
}

impl QueueModel {
    fn new(responses: Vec<Result<Reply, Fault>>) -> Self {
        Self {
            responses: Mutex::new(responses.into()),
            calls: AtomicUsize::new(0),
        }
    }

    fn call_count(&self) -> usize {
        self.calls.load(Ordering::SeqCst)
    }
}

impl Model for QueueModel {
    fn ask(&self, _req: &Request, _cancel: &Cancel, _live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        self.responses
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| Err(Fault::Fatal("unexpected extra ask".to_owned())))
    }
}

struct FixedOutputExecutor {
    payload_bytes: usize,
    transcript_path: PathBuf,
}

impl Executor for FixedOutputExecutor {
    fn run(
        &self,
        command: &str,
        _timeout: Duration,
        mut out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        let tag = format!("OUT[{command}]:");
        out.write_all(tag.as_bytes())?;
        let pad = self.payload_bytes.saturating_sub(tag.len());
        out.write_all(&vec![b'x'; pad])?;
        out.flush()?;

        if command == "edit_first_output" {
            let mut items: Vec<Json> =
                serde_json::from_slice(&std::fs::read(&self.transcript_path)?)
                    .map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e))?;
            if let Some(first_tool) = items.iter_mut().find(|v| v["role"] == "tool") {
                let existing = first_tool["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned();
                first_tool["content"] = Json::String(format!("MODEL_EDITED:{existing}"));
            }
            std::fs::write(&self.transcript_path, serde_json::to_vec_pretty(&items)?)?;
        }
        Ok(Exit::Code(0))
    }
}

fn session_for(root: &Path) -> Session {
    Session {
        version: VERSION,
        format: "test".to_owned(),
        model: "fake".to_owned(),
        root: root.to_string_lossy().into_owned(),
        system: "sys".to_owned(),
        tool: json!({"name": "bash"}),
        parent: None,
    }
}

fn off_config() -> HostConfig {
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

fn plan_config(mode: UnloadMode) -> HostConfig {
    HostConfig {
        max_inline_output_bytes: 32_768,
        unload: UnloadConfig {
            mode,
            price: Some(OPUS_PRICE),
            cache_ttl_s: 300,
        },
        ..HostConfig::default()
    }
}

fn call_reply(id: &str, cmd: &str) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "call": id})],
        text: String::new(),
        calls: vec![Call {
            id: id.to_owned(),
            command: Ok(cmd.to_owned()),
            timeout_s: None,
            label: Some(id.to_owned()),
        }],
        finish: Finish::Complete,
        usage: Usage::default(),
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

fn user_msg() -> Json {
    json!({"role": "user", "content": "go"})
}

fn unloaded_ids(context: &[Json]) -> Vec<String> {
    context
        .iter()
        .filter(|v| {
            v["content"]
                .as_str()
                .is_some_and(|s| s.contains("[unloaded: full output"))
        })
        .filter_map(|v| v["call_id"].as_str().map(str::to_owned))
        .collect()
}

fn intact_ids(context: &[Json]) -> Vec<String> {
    context
        .iter()
        .filter(|v| v["role"] == "tool")
        .filter(|v| {
            v["content"]
                .as_str()
                .is_some_and(|s| !s.contains("[unloaded: full output"))
        })
        .filter_map(|v| v["call_id"].as_str().map(str::to_owned))
        .collect()
}

fn has_saved<F: Fn(&Record) -> bool>(events: &[Event], pred: F) -> bool {
    events.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(&pred),
        _ => false,
    })
}

fn open_fixed(
    layout: &SessionLayout,
    model: Arc<QueueModel>,
    payload_bytes: usize,
    config: HostConfig,
    on_event: impl FnMut(Event),
) -> Result<Host<TestWire, QueueModel, FixedOutputExecutor>, Box<dyn Error>> {
    let exec = Arc::new(FixedOutputExecutor {
        payload_bytes,
        transcript_path: layout.transcript_path(),
    });
    Ok(Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        model,
        exec,
        config,
        on_event,
    )?)
}

fn call_seq(count: usize) -> Vec<Result<Reply, Fault>> {
    (0..count)
        .map(|i| Ok(call_reply(&format!("c{i}"), &format!("c{i}"))))
        .collect()
}

#[test]
fn overflow_fallback_unloads_older_outputs_keeps_last_three_and_resumes() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "overflow_ok")?;
    let mut steps = call_seq(5);
    steps.extend([Err(Fault::Overflow), Ok(done_reply("recovered"))]);
    let model = Arc::new(QueueModel::new(steps));

    let mut events = Vec::new();
    let mut host = open_fixed(&layout, Arc::clone(&model), 8_000, off_config(), |e| {
        events.push(e);
    })?;
    host.run_user("go".into(), user_msg(), true, |e| events.push(e))?;

    assert_eq!(host.state().phase, Phase::Idle);
    assert_eq!(model.call_count(), 7);
    assert_eq!(unloaded_ids(&host.state().context), vec!["c0", "c1"]);
    assert_eq!(intact_ids(&host.state().context), vec!["c2", "c3", "c4"]);
    assert!(has_saved(&events, |r| matches!(r, Record::Edit { .. })));
    assert!(has_saved(&events, |r| matches!(
        r,
        Record::User { human: false, .. }
    )));
    assert!(has_saved(&events, |r| matches!(
        r,
        Record::Stop {
            why: Stop::Done,
            ..
        }
    )));
    Ok(())
}

#[test]
fn overflow_with_three_or_fewer_outputs_or_repeated_overflow_stops_idle() -> TestResult {
    // Case A: <= 3 outputs -> nothing to unload, stays Idle without retrying.
    let dir_a = tempdir()?;
    let layout_a = SessionLayout::prepare(dir_a.path(), "overflow_few")?;
    let mut steps_a = call_seq(3);
    steps_a.push(Err(Fault::Overflow));
    let model_a = Arc::new(QueueModel::new(steps_a));
    let mut host_a = open_fixed(&layout_a, Arc::clone(&model_a), 8_000, off_config(), |_| {})?;
    host_a.run_user("go".into(), user_msg(), true, |_| {})?;
    assert_eq!(host_a.state().phase, Phase::Idle);
    assert_eq!(model_a.call_count(), 4);
    assert_eq!(unloaded_ids(&host_a.state().context), Vec::<String>::new());

    // Case B: 5 outputs, fallback unloads c0/c1, retry still overflows -> stops Idle after 1 retry.
    let dir_b = tempdir()?;
    let layout_b = SessionLayout::prepare(dir_b.path(), "overflow_twice")?;
    let mut steps_b = call_seq(5);
    steps_b.extend([Err(Fault::Overflow), Err(Fault::Overflow)]);
    let model_b = Arc::new(QueueModel::new(steps_b));
    let mut host_b = open_fixed(&layout_b, Arc::clone(&model_b), 8_000, off_config(), |_| {})?;
    host_b.run_user("go".into(), user_msg(), true, |_| {})?;
    assert_eq!(host_b.state().phase, Phase::Idle);
    assert_eq!(model_b.call_count(), 7);
    assert_eq!(unloaded_ids(&host_b.state().context), vec!["c0", "c1"]);
    Ok(())
}

#[test]
fn idle_plan_count_respects_cache_ttl_without_editing_context() -> TestResult {
    let dir_c = tempdir()?;
    let layout_c = SessionLayout::prepare(dir_c.path(), "plan_count")?;
    let clock_ms = Arc::new(AtomicU64::new(10_000));
    let clock_ref = Arc::clone(&clock_ms);

    let mut steps = call_seq(5);
    steps.push(Ok(done_reply("finished")));
    let mut events_c = Vec::new();
    let mut host_c = open_fixed(
        &layout_c,
        Arc::new(QueueModel::new(steps)),
        16_000,
        plan_config(UnloadMode::Count),
        |e| events_c.push(e),
    )?
    .with_clock(move || clock_ref.load(Ordering::SeqCst));

    host_c.run_user("go".into(), user_msg(), true, |e| events_c.push(e))?;
    assert!(!events_c.iter().any(|e| matches!(e, Event::Unload { .. })));

    clock_ms.store(10_000 + 301_000, Ordering::SeqCst);
    let mut cold_events = Vec::new();
    assert!(host_c.maybe_unload_idle(|e| cold_events.push(e))?.is_some());
    assert!(
        cold_events
            .iter()
            .any(|e| matches!(e, Event::Unload { applied: false, .. }))
    );
    assert!(!has_saved(&cold_events, |r| matches!(
        r,
        Record::Edit { .. }
    )));
    assert_eq!(unloaded_ids(&host_c.state().context), Vec::<String>::new());
    Ok(())
}

#[test]
fn idle_plan_apply_protects_last_three_and_model_edits() -> TestResult {
    let dir_a = tempdir()?;
    let layout_a = SessionLayout::prepare(dir_a.path(), "plan_apply")?;
    let clock_a = Arc::new(AtomicU64::new(50_000));
    let clock_a_ref = Arc::clone(&clock_a);

    let model_a = Arc::new(QueueModel::new(vec![
        Ok(call_reply("c0", "c0")),
        Ok(call_reply("c1", "edit_first_output")),
        Ok(call_reply("c2", "c2")),
        Ok(call_reply("c3", "c3")),
        Ok(call_reply("c4", "c4")),
        Ok(call_reply("c5", "c5")),
        Ok(done_reply("finished")),
    ]));
    let mut host_a = open_fixed(
        &layout_a,
        model_a,
        16_000,
        plan_config(UnloadMode::Apply),
        |_| {},
    )?
    .with_clock(move || clock_a_ref.load(Ordering::SeqCst));

    let mut turn_events = Vec::new();
    let clock_for_cb = Arc::clone(&clock_a);
    host_a.run_user("go".into(), user_msg(), true, |e| {
        if let Event::Saved(ref recs) = e
            && recs.iter().any(|r| {
                matches!(
                    r,
                    Record::Stop {
                        why: Stop::Done,
                        ..
                    }
                )
            })
        {
            clock_for_cb.store(50_000 + 301_000, Ordering::SeqCst);
        }
        turn_events.push(e);
    })?;

    assert!(
        turn_events
            .iter()
            .any(|e| matches!(e, Event::Unload { applied: true, .. }))
    );
    assert_eq!(unloaded_ids(&host_a.state().context), vec!["c1", "c2"]);
    assert_eq!(
        intact_ids(&host_a.state().context),
        vec!["c0", "c3", "c4", "c5"]
    );
    let c0_item = host_a
        .state()
        .context
        .iter()
        .find(|v| v["call_id"] == "c0")
        .ok_or("missing c0")?;
    assert!(
        c0_item["content"]
            .as_str()
            .is_some_and(|s| s.starts_with("MODEL_EDITED:"))
    );
    Ok(())
}

#[test]
fn cold_cache_auto_unloads_on_run_user_reopen_and_ignores_fault_timestamp() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "cold_reopen")?;
    let clock_ms = Arc::new(AtomicU64::new(10_000));
    let clock_ref = Arc::clone(&clock_ms);

    let mut steps1 = call_seq(5);
    steps1.extend([
        Ok(done_reply("turn 1 done")),
        Err(Fault::Fatal("transient fail".to_owned())),
        Ok(done_reply("turn 2 done")),
    ]);
    let mut host = open_fixed(
        &layout,
        Arc::new(QueueModel::new(steps1)),
        16_000,
        plan_config(UnloadMode::Count),
        |_| {},
    )?
    .with_clock(move || clock_ref.load(Ordering::SeqCst));

    // Turn 1 finishes warm -> no idle unload.
    let mut e1 = Vec::new();
    host.run_user("go".into(), user_msg(), true, |e| e1.push(e))?;
    assert!(!e1.iter().any(|e| matches!(e, Event::Unload { .. })));

    // Fault at t = 200_000 must NOT refresh `last_ask_at`.
    clock_ms.store(200_000, Ordering::SeqCst);
    let mut e_fault = Vec::new();
    host.run_user("retry".into(), user_msg(), true, |e| e_fault.push(e))?;
    assert!(!e_fault.iter().any(|e| matches!(e, Event::Unload { .. })));

    // At t = 310_000 (300s after t = 10_000), cache is cold and auto-unloads once on `run_user`.
    clock_ms.store(310_000, Ordering::SeqCst);
    let mut e2 = Vec::new();
    host.run_user("next".into(), user_msg(), true, |e| e2.push(e))?;
    assert_eq!(
        e2.iter()
            .filter(|e| matches!(e, Event::Unload { applied: false, .. }))
            .count(),
        1
    );
    drop(host);

    // Reopen with UnloadMode::Apply at t = 700_000: `last_ask_at` seeded from journal triggers
    // cold unload before Ask!
    let mut reopened = open_fixed(
        &layout,
        Arc::new(QueueModel::new(vec![Ok(done_reply("reopened done"))])),
        16_000,
        plan_config(UnloadMode::Apply),
        |_| {},
    )?
    .with_clock(|| 700_000);

    let mut e3 = Vec::new();
    reopened.run_user("after reopen".into(), user_msg(), true, |e| e3.push(e))?;
    assert!(
        e3.iter()
            .any(|e| matches!(e, Event::Unload { applied: true, .. }))
    );
    assert_eq!(unloaded_ids(&reopened.state().context), vec!["c0", "c1"]);
    assert_eq!(
        intact_ids(&reopened.state().context),
        vec!["c2", "c3", "c4"]
    );
    Ok(())
}
