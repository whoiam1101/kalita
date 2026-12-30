/*!
 * Uncoordinated random-timing `SIGKILL` stress test for `kalita_host::Host`:
 * drives an actively progressing multi-turn session (`Model` + real
 * `BashRunner`) across seeded random-delay kill -> recover -> continue cycles
 * until `Stop::Done`, verifying clean `SessionLock` release, zero corruption,
 * at-most-once command side effects, and intact SHA-256 journal chains.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Record, Reply, RunStatus, Session, Stop, Usage,
    VERSION, Wire,
    ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
};
use kalita_host::{
    BashRunner, Host, HostConfig, HostError, Journal, JournalError, RunnerConfig, SessionLayout,
    UnloadConfig, UnloadMode,
};
use rustix::process::{Pid, Signal, kill_process};
use serde_json::json;
use std::{
    collections::HashSet,
    env,
    error::Error,
    fs::{self, File},
    io,
    path::Path,
    process::{Child, Command, ExitStatus, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const WORKER_ENV: &str = "KALITA_KILL9_RAND_WORKER";
const ROOT_ENV: &str = "KALITA_KILL9_RAND_ROOT";
const SESSION_ENV: &str = "KALITA_KILL9_RAND_SESSION";
const SEED_ENV: &str = "KALITA_KILL9_RAND_SEED";

const STEP_GROUPS: &[&[&str]] = &[&["c0"], &["c1", "c2"], &["c3"], &["c4", "c5"]];
const SEEDS: &[u64] = &[
    0x1a2b_3c4d_5e6f_7788,
    0x9e37_79b9_7f4a_7c15,
    0xdead_beef_cafe_f00d,
    0x517c_c1b7_2722_0a95,
];

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn range_u64(&mut self, lo: u64, hi_inclusive: u64) -> u64 {
        lo + (self.next_u64() % (hi_inclusive - lo + 1))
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

    fn wait_until_or_kill(&mut self, delay: Duration) -> io::Result<Option<ExitStatus>> {
        let deadline = Instant::now() + delay;
        while Instant::now() < deadline {
            if let Some(child) = self.0.as_mut()
                && let Some(status) = child.try_wait()?
            {
                self.0 = None;
                return Ok(Some(status));
            }
            thread::sleep(Duration::from_millis(1));
        }
        self.sigkill_and_wait()?;
        Ok(None)
    }

    fn wait_finish(&mut self, timeout: Duration) -> TestResult {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if let Some(child) = self.0.as_mut()
                && let Some(status) = child.try_wait()?
            {
                self.0 = None;
                if !status.success() {
                    return Err(format!("worker exited with {status}").into());
                }
                return Ok(());
            }
            thread::sleep(Duration::from_millis(2));
        }
        self.sigkill_and_wait()?;
        Err("timed out waiting for final worker cycle".into())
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

struct ProgressModel {
    host_pid: u32,
    pacing_seed: u64,
}

impl Model for ProgressModel {
    fn ask(
        &self,
        request: &Request,
        _cancel: &Cancel,
        _live: &dyn Fn(Live),
    ) -> Result<Reply, Fault> {
        let pace_ms = (self.pacing_seed.wrapping_add(request.context.len() as u64) % 5) + 1;
        thread::sleep(Duration::from_millis(pace_ms));

        let seen: HashSet<&str> = request
            .context
            .iter()
            .filter_map(|v| v["call_id"].as_str())
            .collect();

        for group in STEP_GROUPS {
            let pending: Vec<Call> = group
                .iter()
                .filter(|id| !seen.contains(*id))
                .map(|id| Call {
                    id: (*id).to_owned(),
                    command: Ok(side_effect_cmd(id, self.host_pid)),
                    timeout_s: Some(10),
                    label: Some((*id).to_owned()),
                })
                .collect();
            if !pending.is_empty() {
                return Ok(Reply {
                    items: vec![json!({"role": "assistant", "step": group[0]})],
                    text: format!("run {}", group[0]),
                    calls: pending,
                    finish: Finish::Complete,
                    usage: Usage::default(),
                });
            }
        }

        Ok(Reply {
            items: vec![json!({"role": "assistant", "content": "all done"})],
            text: "all done".to_owned(),
            calls: vec![],
            finish: Finish::Complete,
            usage: Usage::default(),
        })
    }
}

struct NoopModel;
impl Model for NoopModel {
    fn ask(&self, _req: &Request, _cancel: &Cancel, _live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        Err(Fault::Fatal("noop model should not be called".to_owned()))
    }
}

struct NoopExecutor;
impl Executor for NoopExecutor {
    fn run(
        &self,
        _command: &str,
        _timeout: Duration,
        _out: File,
        _cancel: &Cancel,
    ) -> io::Result<Exit> {
        Err(io::Error::other("noop executor should not be called"))
    }
}

fn side_effect_cmd(id: &str, host_pid: u32) -> String {
    format!(
        "kill -0 {host_pid} 2>/dev/null || exit 0\n\
         printf '%s\\n' '{id}' >> side_effects.log\n\
         kill -0 {host_pid} 2>/dev/null && sleep 0.004\n\
         printf 'ok:%s\\n' '{id}'"
    )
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
            turns: 30,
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

fn assert_side_effects_at_most_once(root: &Path) -> TestResult {
    let log_path = root.join("side_effects.log");
    if !log_path.exists() {
        return Ok(());
    }
    let allowed: HashSet<&str> = STEP_GROUPS.iter().copied().flatten().copied().collect();
    let mut seen = HashSet::new();
    for line in fs::read_to_string(&log_path)?.lines() {
        if line.is_empty() {
            continue;
        }
        assert!(
            allowed.contains(line),
            "unexpected command id '{line}' in side_effects.log"
        );
        assert!(
            seen.insert(line.to_owned()),
            "side-effect command '{line}' executed more than once"
        );
    }
    Ok(())
}

/// Child-process entry point invoked by `kill9_random_timing_multi_turn_recovery`.
#[test]
fn kill9_random_worker_entry() -> TestResult {
    if env::var_os(WORKER_ENV).is_none() {
        return Ok(());
    }
    let root = env::var(ROOT_ENV)?;
    let session_id = env::var(SESSION_ENV)?;
    let pacing_seed: u64 = env::var(SEED_ENV)?.parse()?;

    let layout = SessionLayout::prepare(&root, &session_id)?;
    let model = Arc::new(ProgressModel {
        host_pid: std::process::id(),
        pacing_seed,
    });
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
        "drive".to_owned(),
        json!({"role": "user", "content": "drive"}),
        true,
        |_| {},
    )?;
    Ok(())
}

fn has_stop(records: &[Record], why: Stop) -> bool {
    records
        .iter()
        .any(|r| matches!(r, Record::Stop { why: w, .. } if *w == why))
}

fn recover_to_idle(layout: &SessionLayout, killed: bool) -> Result<Vec<Event>, HostError> {
    // If SIGKILL struck the worker mid-`Command::spawn` (`fork()` before `execve("bash")`),
    // the forked grandchild briefly retains the duplicated `O_CLOEXEC` descriptor for
    // `session.lock` until `execve` closes it. Retry briefly on `Locked` after SIGKILL.
    let deadline = Instant::now() + Duration::from_millis(500);
    loop {
        let mut events = Vec::new();
        match Host::open(
            layout.clone(),
            session_for(layout.project_root()),
            TestWire,
            Arc::new(NoopModel),
            Arc::new(NoopExecutor),
            host_config(),
            |e| events.push(e),
        ) {
            Ok(host) => {
                assert_eq!(host.state().phase, Phase::Idle);
                return Ok(events);
            }
            Err(HostError::Journal(JournalError::Locked))
                if killed && Instant::now() < deadline =>
            {
                thread::sleep(Duration::from_millis(5));
            }
            Err(err) => return Err(err),
        }
    }
}

fn run_seed_session(
    exe: &Path,
    seed_idx: usize,
    seed: u64,
) -> Result<(usize, usize), Box<dyn Error>> {
    let mut rng = XorShift64(seed);
    let dir = tempdir()?;
    let session_id = format!("kill9_rand_{seed_idx}");
    let layout = SessionLayout::prepare(dir.path(), &session_id)?;
    let mut kills = 0;
    let mut crash_recoveries = 0;
    let mut reached_done = false;

    for cycle in 0..16 {
        let child = Command::new(exe)
            .args(["--exact", "kill9_random_worker_entry", "--nocapture"])
            .env(WORKER_ENV, "1")
            .env(ROOT_ENV, dir.path())
            .env(SESSION_ENV, &session_id)
            .env(SEED_ENV, seed.to_string())
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()?;
        let mut guard = ChildGuard(Some(child));

        let killed = if cycle < 10 {
            let delay = Duration::from_millis(rng.range_u64(5, 40));
            if let Some(status) = guard.wait_until_or_kill(delay)? {
                assert!(
                    status.success(),
                    "seed {seed_idx} cycle {cycle}: worker failed with {status}"
                );
                false
            } else {
                kills += 1;
                true
            }
        } else {
            guard.wait_finish(Duration::from_secs(10))?;
            false
        };

        // Verify SessionLock release, zero journal corruption, and clean Idle recovery.
        let recovery_events = recover_to_idle(&layout, killed)?;

        if recovery_events.iter().any(|e| match e {
            Event::Saved(recs) => has_stop(recs, Stop::Crash),
            _ => false,
        }) {
            crash_recoveries += 1;
        }

        assert_side_effects_at_most_once(dir.path())?;

        let verified = Journal::open(&layout)?;
        assert!(!verified.truncated_tail);
        let has_done = has_stop(&verified.records, Stop::Done);
        if !killed {
            assert!(
                has_done,
                "seed {seed_idx} cycle {cycle}: worker exited normally without Stop::Done"
            );
        }
        if has_done {
            reached_done = true;
            break;
        }
    }

    assert!(reached_done, "seed {seed_idx}: never reached Stop::Done");
    assert_side_effects_at_most_once(dir.path())?;
    let final_journal = Journal::open(&layout)?;
    assert!(!final_journal.truncated_tail);
    assert!(has_stop(&final_journal.records, Stop::Done));
    Ok((kills, crash_recoveries))
}

#[test]
fn kill9_random_timing_multi_turn_recovery() -> TestResult {
    let exe = env::current_exe()?;
    let mut total_kills: usize = 0;
    let mut total_crash_recoveries: usize = 0;

    for (seed_idx, &seed) in SEEDS.iter().enumerate() {
        let (kills, crash_recoveries) = run_seed_session(&exe, seed_idx, seed)?;
        total_kills += kills;
        total_crash_recoveries += crash_recoveries;
    }

    assert!(total_kills > 0, "expected at least one SIGKILL");
    assert!(
        total_crash_recoveries > 0,
        "expected at least one Stop::Crash recovery"
    );
    Ok(())
}
