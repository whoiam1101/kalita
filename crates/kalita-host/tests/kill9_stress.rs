/*!
 * Deterministic `kill -9` (`SIGKILL`) stress test for `kalita_host::Host`:
 * spawns real child processes driving `Host` with a fake `Model` and real
 * `BashRunner`, terminates them with `SIGKILL` across `Asking`, `Running`,
 * multi-call transitions, and optional torn trailing WAL writes, then verifies
 * lock release, zero command re-execution, `RunStatus::Unknown` reporting,
 * clean resumption to `Stop::Done`, and intact SHA-256 journal chains.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Record, Reply, RunStatus, Session, Stop, Usage,
    VERSION, Wire,
    ports::{Cancel, Event, Live, Model, Request},
};
use kalita_host::{
    BashRunner, Host, HostConfig, Journal, RunnerConfig, SessionLayout, UnloadConfig, UnloadMode,
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use std::{
    collections::VecDeque,
    env,
    error::Error,
    fs::{self, OpenOptions},
    io::{self, Write},
    path::Path,
    process::{Child, Command, Stdio},
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const WORKER_ENV: &str = "KALITA_KILL9_WORKER";
const ROOT_ENV: &str = "KALITA_KILL9_ROOT";
const SESSION_ENV: &str = "KALITA_KILL9_SESSION";
const SCENARIO_ENV: &str = "KALITA_KILL9_SCENARIO";
const READY_ENV: &str = "KALITA_KILL9_READY";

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

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn sigkill_and_wait(&mut self) -> io::Result<()> {
        if let Some(mut child) = self.0.take() {
            if let Some(pid) = Pid::from_raw(child.id().cast_signed()) {
                let _ = kill_process(pid, Signal::KILL);
            }
            let _ = child.wait()?;
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            if let Some(pid) = Pid::from_raw(child.id().cast_signed()) {
                let _ = kill_process(pid, Signal::KILL);
            }
            let _ = child.wait();
        }
    }
}

type AskFn = Box<dyn Fn(&Request<'_>, &Cancel, &dyn Fn(Live)) -> Result<Reply, Fault> + Send>;

struct WorkerModel {
    steps: Mutex<VecDeque<AskFn>>,
}

impl WorkerModel {
    fn new(steps: Vec<AskFn>) -> Self {
        Self {
            steps: Mutex::new(steps.into()),
        }
    }
}

impl Model for WorkerModel {
    fn ask(&self, request: &Request, cancel: &Cancel, live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        let step = self
            .steps
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front();
        match step {
            Some(f) => f(request, cancel, live),
            None => Err(Fault::Fatal("unexpected ask".to_owned())),
        }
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

fn host_config() -> HostConfig {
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

fn bash_call(id: &str, cmd: &str) -> Call {
    Call {
        id: id.to_owned(),
        command: Ok(cmd.to_owned()),
        timeout_s: Some(15),
        label: Some(id.to_owned()),
    }
}

/// Self-cleaning command: writes a side-effect marker, prints partial output,
/// signals readiness to the parent test, and waits until the host PID dies.
fn blocking_side_effect_cmd(tag: &str, ready_path: &Path, host_pid: u32) -> String {
    format!(
        "echo '{tag}' >> side_effect.log && echo 'partial:{tag}' && touch '{}' && while kill -0 {host_pid} 2>/dev/null; do sleep 0.02; done",
        ready_path.display()
    )
}

fn fast_side_effect_cmd(tag: &str) -> String {
    format!("echo '{tag}' >> side_effect.log && echo 'done:{tag}'")
}

fn calls_reply(text: &str, calls: Vec<Call>) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "content": text})],
        text: text.to_owned(),
        calls,
        finish: Finish::Complete,
        usage: Usage::default(),
    }
}

/// Child-process entry point invoked by `kill9_stress_recovery_and_no_rerun`.
#[test]
fn kill9_worker_entry() -> TestResult {
    if env::var_os(WORKER_ENV).is_none() {
        return Ok(());
    }
    let root = env::var(ROOT_ENV)?;
    let session_id = env::var(SESSION_ENV)?;
    let scenario = env::var(SCENARIO_ENV)?;
    let ready_path = Path::new(&env::var(READY_ENV)?).to_path_buf();
    let host_pid = std::process::id();

    let layout = SessionLayout::prepare(&root, &session_id)?;
    let steps: Vec<AskFn> = match scenario.as_str() {
        "asking_turn1" => {
            let ready = ready_path.clone();
            vec![Box::new(move |_, _, _| {
                let _ = fs::write(&ready, b"ready");
                loop {
                    thread::sleep(Duration::from_millis(50));
                }
            })]
        }
        "running_single" => {
            let cmd = blocking_side_effect_cmd("cmd1", &ready_path, host_pid);
            vec![Box::new(move |_, _, _| {
                Ok(calls_reply("run cmd1", vec![bash_call("c1", &cmd)]))
            })]
        }
        "running_first_of_two" => {
            let cmd1 = blocking_side_effect_cmd("cmd1", &ready_path, host_pid);
            let cmd2 = fast_side_effect_cmd("cmd2");
            vec![Box::new(move |_, _, _| {
                Ok(calls_reply(
                    "run two",
                    vec![bash_call("c1", &cmd1), bash_call("c2", &cmd2)],
                ))
            })]
        }
        "running_second_of_two" => {
            let cmd1 = fast_side_effect_cmd("cmd1");
            let cmd2 = blocking_side_effect_cmd("cmd2", &ready_path, host_pid);
            vec![Box::new(move |_, _, _| {
                Ok(calls_reply(
                    "run two",
                    vec![bash_call("c1", &cmd1), bash_call("c2", &cmd2)],
                ))
            })]
        }
        "asking_after_run" => {
            let cmd1 = fast_side_effect_cmd("cmd1");
            let ready = ready_path.clone();
            vec![
                Box::new(move |_, _, _| Ok(calls_reply("run cmd1", vec![bash_call("c1", &cmd1)]))),
                Box::new(move |_, _, _| {
                    let _ = fs::write(&ready, b"ready");
                    loop {
                        thread::sleep(Duration::from_millis(50));
                    }
                }),
            ]
        }
        other => return Err(format!("unknown scenario: {other}").into()),
    };

    let model = Arc::new(WorkerModel::new(steps));
    let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));
    let mut host = Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        model,
        exec,
        host_config(),
        |_| {},
    )?;
    host.run_user(
        "start".to_owned(),
        json!({"role": "user", "content": "start"}),
        true,
        |_| {},
    )?;
    Ok(())
}

struct SeedCase {
    scenario: &'static str,
    append_torn_tail: bool,
    jitter_ms: u64,
    expected_side_effects: &'static [&'static str],
    expected_unknown_call: Option<&'static str>,
    expected_not_run_call: Option<&'static str>,
}

const fn seed(
    scenario: &'static str,
    append_torn_tail: bool,
    jitter_ms: u64,
    expected_side_effects: &'static [&'static str],
    expected_unknown_call: Option<&'static str>,
    expected_not_run_call: Option<&'static str>,
) -> SeedCase {
    SeedCase {
        scenario,
        append_torn_tail,
        jitter_ms,
        expected_side_effects,
        expected_unknown_call,
        expected_not_run_call,
    }
}

const SEED_CASES: &[SeedCase] = &[
    seed("asking_turn1", false, 0, &[], None, None),
    seed("asking_turn1", true, 8, &[], None, None),
    seed("running_single", false, 0, &["cmd1"], Some("c1"), None),
    seed("running_single", true, 12, &["cmd1"], Some("c1"), None),
    seed(
        "running_first_of_two",
        false,
        0,
        &["cmd1"],
        Some("c1"),
        Some("c2"),
    ),
    seed(
        "running_first_of_two",
        true,
        10,
        &["cmd1"],
        Some("c1"),
        Some("c2"),
    ),
    seed(
        "running_second_of_two",
        false,
        0,
        &["cmd1", "cmd2"],
        Some("c2"),
        None,
    ),
    seed(
        "running_second_of_two",
        true,
        10,
        &["cmd1", "cmd2"],
        Some("c2"),
        None,
    ),
    seed("asking_after_run", false, 0, &["cmd1"], None, None),
    seed("asking_after_run", true, 15, &["cmd1"], None, None),
];

fn spawn_and_sigkill(exe: &Path, root: &Path, session_id: &str, case: &SeedCase) -> TestResult {
    let ready_path = root.join("ready.marker");
    let child = Command::new(exe)
        .args(["--exact", "kill9_worker_entry", "--nocapture"])
        .env(WORKER_ENV, "1")
        .env(ROOT_ENV, root)
        .env(SESSION_ENV, session_id)
        .env(SCENARIO_ENV, case.scenario)
        .env(READY_ENV, &ready_path)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()?;
    let mut guard = ChildGuard(Some(child));

    let deadline = Instant::now() + Duration::from_secs(10);
    while !ready_path.exists() {
        if let Some(child_ref) = guard.0.as_mut()
            && let Some(status) = child_ref.try_wait()?
        {
            return Err(format!(
                "({}): worker exited prematurely with {status} before ready marker",
                case.scenario
            )
            .into());
        }
        if Instant::now() >= deadline {
            return Err(format!("({}): timed out waiting for ready", case.scenario).into());
        }
        thread::sleep(Duration::from_millis(5));
    }
    if case.jitter_ms > 0 {
        thread::sleep(Duration::from_millis(case.jitter_ms));
    }
    guard.sigkill_and_wait()?;
    Ok(())
}

fn find_end_item<'a>(records: &[&'a Record], want: RunStatus) -> Option<&'a Json> {
    records.iter().find_map(|r| match r {
        Record::End { status, item } if *status == want => Some(item),
        _ => None,
    })
}

fn verify_recovered_and_resume(
    dir_path: &Path,
    layout: &SessionLayout,
    idx: usize,
    case: &SeedCase,
) -> TestResult {
    let resume_model = Arc::new(WorkerModel::new(vec![Box::new(|_, _, _| {
        Ok(calls_reply("resumed ok", vec![]))
    })]));
    let exec = Arc::new(BashRunner::new(layout.clone(), RunnerConfig::default()));

    let mut recovery_events = Vec::new();
    let mut host = Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        resume_model,
        exec,
        host_config(),
        |e| recovery_events.push(e),
    )?;
    assert_eq!(host.state().phase, Phase::Idle);

    let recovered_records: Vec<&Record> = recovery_events
        .iter()
        .flat_map(|e| match e {
            Event::Saved(recs) => recs.iter().collect(),
            _ => Vec::new(),
        })
        .collect();
    assert!(
        recovered_records.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Crash,
                ..
            }
        )),
        "iter {idx}: expected Stop::Crash on recovery"
    );

    let unknown_end = find_end_item(&recovered_records, RunStatus::Unknown);
    assert_eq!(
        unknown_end.and_then(|item| item["call_id"].as_str()),
        case.expected_unknown_call,
        "iter {idx} ({}): Unknown call_id mismatch",
        case.scenario
    );
    if let Some(item) = unknown_end {
        assert!(
            item["content"]
                .as_str()
                .is_some_and(|s| s.contains("partial output may be in out/")),
            "iter {idx}: Unknown item missing partial output path: {item}"
        );
    }
    let not_run_end = find_end_item(&recovered_records, RunStatus::NotRun);
    assert_eq!(
        not_run_end.and_then(|item| item["call_id"].as_str()),
        case.expected_not_run_call,
        "iter {idx} ({}): NotRun call_id mismatch",
        case.scenario
    );

    let mut resume_events = Vec::new();
    host.run_user(
        "continue".to_owned(),
        json!({"role": "user", "content": "continue"}),
        true,
        |e| resume_events.push(e),
    )?;
    assert_eq!(host.state().phase, Phase::Idle);
    assert!(resume_events.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Done,
                ..
            }
        )),
        _ => false,
    }));
    drop(host);

    let log_path = dir_path.join("side_effect.log");
    let observed: Vec<String> = if log_path.exists() {
        fs::read_to_string(&log_path)?
            .lines()
            .map(str::to_owned)
            .collect()
    } else {
        Vec::new()
    };
    let expected: Vec<String> = case
        .expected_side_effects
        .iter()
        .map(|s| (*s).to_owned())
        .collect();
    assert_eq!(observed, expected, "iter {idx} ({})", case.scenario);

    let verified = Journal::open(layout)?;
    assert!(!verified.truncated_tail);
    assert_ne!(verified.records, []);
    Ok(())
}

#[test]
fn kill9_stress_recovery_and_no_rerun() -> TestResult {
    let exe = env::current_exe()?;
    for (idx, case) in SEED_CASES.iter().enumerate() {
        let dir = tempdir()?;
        let session_id = format!("kill9_iter_{idx}");
        spawn_and_sigkill(&exe, dir.path(), &session_id, case)?;

        let layout = SessionLayout::prepare(dir.path(), &session_id)?;
        if case.append_torn_tail {
            let mut file = OpenOptions::new()
                .append(true)
                .open(layout.journal_path())?;
            file.write_all(br#"{"prev":"deadbeef","hash":"truncated"#)?;
            file.sync_data()?;
        }
        verify_recovered_and_resume(dir.path(), &layout, idx, case)?;
    }
    Ok(())
}
