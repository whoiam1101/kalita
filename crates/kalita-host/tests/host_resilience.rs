/*!
 * Integration tests for `Host` fault resilience and output formatting: worker
 * panics and fail-closed `HostError::Poisoned`, non-wedging recovery from
 * `create_out_file` and `Executor::run` I/O errors, non-fatal `transcript.json`
 * mirror failures after durable WAL appends, UTF-8-safe inline preview
 * truncation, and `Exit` variant formatting.
 */
use kalita_core::{
    Call, Fault, Finish, Json, Limits, Phase, Record, Reply, RunStatus, Session, Stop, Usage,
    VERSION, Wire,
    ports::{Cancel, Event, Executor, Exit, Live, Model, Request},
};
use kalita_host::{Host, HostConfig, HostError, SessionLayout, UnloadConfig, UnloadMode};
use serde_json::json;
use std::{
    collections::VecDeque,
    error::Error,
    fs::{self, File},
    io::{self, Write},
    os::unix::fs::PermissionsExt,
    path::Path,
    sync::{Arc, Mutex},
    time::Duration,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;
type ExecFn = Box<dyn Fn(&str, Duration, File, &Cancel) -> io::Result<Exit> + Send + Sync>;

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

struct QueueModel(Mutex<VecDeque<Result<Reply, Fault>>>);
impl QueueModel {
    fn new(items: Vec<Result<Reply, Fault>>) -> Self {
        Self(Mutex::new(items.into()))
    }
}
impl Model for QueueModel {
    fn ask(&self, _req: &Request, _cancel: &Cancel, _live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .pop_front()
            .unwrap_or_else(|| Err(Fault::Fatal("unexpected ask".to_owned())))
    }
}

struct PanicModel;
impl Model for PanicModel {
    fn ask(&self, _req: &Request, _cancel: &Cancel, _live: &dyn Fn(Live)) -> Result<Reply, Fault> {
        panic!("simulated model panic");
    }
}

struct FnExecutor(ExecFn);
impl Executor for FnExecutor {
    fn run(
        &self,
        command: &str,
        timeout: Duration,
        out: File,
        cancel: &Cancel,
    ) -> io::Result<Exit> {
        (self.0)(command, timeout, out, cancel)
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

fn config_with_inline(max_inline: usize) -> HostConfig {
    HostConfig {
        limits: Limits {
            turns: 20,
            cost: 100.0,
            window: 200_000,
        },
        max_inline_output_bytes: max_inline,
        unload: UnloadConfig {
            mode: UnloadMode::Off,
            ..UnloadConfig::default()
        },
        ..HostConfig::default()
    }
}

fn call_reply(id: &str, cmd: &str, timeout_s: Option<u32>) -> Reply {
    Reply {
        items: vec![json!({"role": "assistant", "call": id})],
        text: String::new(),
        calls: vec![Call {
            id: id.to_owned(),
            command: Ok(cmd.to_owned()),
            timeout_s,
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

#[test]
fn panicking_model_and_executor_return_worker_panicked_and_poison_host() -> TestResult {
    // 1. Panicking Model poisons Host.
    let dir1 = tempdir()?;
    let layout1 = SessionLayout::prepare(dir1.path(), "panic_model")?;
    let exec1 = Arc::new(FnExecutor(Box::new(|_, _, _, _| Ok(Exit::Code(0)))));
    let mut host1 = Host::open(
        layout1.clone(),
        session_for(layout1.project_root()),
        TestWire,
        Arc::new(PanicModel),
        exec1,
        config_with_inline(1024),
        |_| {},
    )?;
    let err1 = host1
        .run_user("go".into(), user_msg(), true, |_| {})
        .err()
        .ok_or("expected WorkerPanicked")?;
    assert!(matches!(err1, HostError::WorkerPanicked), "got {err1}");
    assert!(matches!(
        host1.run_user("again".into(), user_msg(), true, |_| {}),
        Err(HostError::Poisoned)
    ));
    assert!(matches!(
        host1.edit(vec![], |_| {}),
        Err(HostError::Poisoned)
    ));
    assert!(matches!(host1.drive(|_| {}), Err(HostError::Poisoned)));
    assert!(matches!(
        host1.maybe_unload_idle(|_| {}),
        Err(HostError::Poisoned)
    ));

    // 2. Panicking Executor poisons Host.
    let dir2 = tempdir()?;
    let layout2 = SessionLayout::prepare(dir2.path(), "panic_exec")?;
    let model2 = Arc::new(QueueModel::new(vec![Ok(call_reply("c1", "boom", None))]));
    let exec2 = Arc::new(FnExecutor(Box::new(|_, _, _, _| {
        panic!("simulated executor panic");
    })));
    let mut host2 = Host::open(
        layout2.clone(),
        session_for(layout2.project_root()),
        TestWire,
        model2,
        exec2,
        config_with_inline(1024),
        |_| {},
    )?;
    let err2 = host2
        .run_user("go".into(), user_msg(), true, |_| {})
        .err()
        .ok_or("expected WorkerPanicked")?;
    assert!(matches!(err2, HostError::WorkerPanicked), "got {err2}");
    assert!(matches!(
        host2.run_user("again".into(), user_msg(), true, |_| {}),
        Err(HostError::Poisoned)
    ));
    Ok(())
}

#[test]
fn create_out_file_and_executor_io_errors_close_begin_without_wedging() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "run_io_err")?;
    // Pre-create `out/0001_c1.txt` so `create_out_file` fails with EEXIST for ticket 1.
    fs::write(layout.out_dir().join("0001_c1.txt"), b"preexisting")?;

    let model = Arc::new(QueueModel::new(vec![
        Ok(call_reply("c1", "first", None)),
        Ok(call_reply("c2", "second", None)),
        Ok(done_reply("recovered cleanly")),
    ]));
    let exec = Arc::new(FnExecutor(Box::new(|_, _, _, _| {
        Err(io::Error::other("simulated exec io failure"))
    })));

    let mut events = Vec::new();
    let mut host = Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        model,
        exec,
        config_with_inline(1024),
        |e| events.push(e),
    )?;
    host.run_user("go".into(), user_msg(), true, |e| events.push(e))?;

    assert_eq!(host.state().phase, Phase::Idle);
    let problems: Vec<&str> = events
        .iter()
        .filter_map(|e| match e {
            Event::Problem(p) => Some(p.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        problems
            .iter()
            .any(|p| p.contains("failed to create output file")),
        "expected create_out_file problem, got {problems:?}"
    );
    assert!(
        problems
            .iter()
            .any(|p| p.contains("command execution failed")),
        "expected executor io problem, got {problems:?}"
    );
    let error_ends = events
        .iter()
        .flat_map(|e| match e {
            Event::Saved(recs) => recs.as_slice(),
            _ => &[],
        })
        .filter(|r| {
            matches!(
                r,
                Record::End {
                    status: RunStatus::Error,
                    ..
                }
            )
        })
        .count();
    assert_eq!(error_ends, 2);
    Ok(())
}

#[test]
fn inline_utf8_truncation_and_exit_variants_format_cleanly() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "exit_fmt")?;
    let transcript_path = layout.transcript_path();

    let model = Arc::new(QueueModel::new(vec![
        Ok(call_reply("utf8", "utf8", Some(0))),
        Ok(call_reply("code42", "code42", None)),
        Ok(call_reply("timeout", "timeout", None)),
        Ok(call_reply("limit", "limit", None)),
        Ok(call_reply("denied", "denied", None)),
        Ok(done_reply("all done")),
    ]));
    let default_timeout = Duration::from_secs(42);
    let tp_for_exec = transcript_path.clone();
    let exec = Arc::new(FnExecutor(Box::new(move |cmd, timeout, mut out, _| {
        match cmd {
            "utf8" => {
                // `timeout_s: Some(0)` must fall back to `default_timeout`.
                assert_eq!(timeout, default_timeout);
                // 3 ASCII bytes + 4-byte emoji + 3 ASCII bytes = 10 bytes; cap 5 splits the emoji.
                out.write_all("aaa\u{1F600}bbb".as_bytes())?;
                out.flush()?;
                Ok(Exit::Code(0))
            }
            "code42" => {
                out.write_all(b"err")?;
                Ok(Exit::Code(42))
            }
            "timeout" => Ok(Exit::Timeout),
            "limit" => Ok(Exit::OutputLimit),
            "denied" => {
                // Remove transcript.json to prove `Exit::Denied` skips `transcript.read`.
                let _ = fs::remove_file(&tp_for_exec);
                Ok(Exit::Denied("operator refused".to_owned()))
            }
            _ => Ok(Exit::Code(0)),
        }
    })));

    let mut cfg = config_with_inline(5);
    cfg.default_timeout = default_timeout;

    let mut events = Vec::new();
    let mut host = Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        model,
        exec,
        cfg,
        |e| events.push(e),
    )?;
    host.run_user("go".into(), user_msg(), true, |e| events.push(e))?;

    let tool_content = |id: &str| -> Result<String, Box<dyn Error>> {
        let item = host
            .state()
            .context
            .iter()
            .find(|v| v["call_id"] == id)
            .ok_or_else(|| format!("missing tool item {id}"))?;
        Ok(item["content"].as_str().unwrap_or_default().to_owned())
    };

    let utf8_text = tool_content("utf8")?;
    assert!(utf8_text.starts_with("aaa\n[output truncated to 5 bytes"));
    assert!(!utf8_text.contains('\u{FFFD}'));
    assert_eq!(
        fs::read_to_string(layout.out_dir().join("0001_utf8.txt"))?,
        "aaa\u{1F600}bbb"
    );

    assert!(tool_content("code42")?.contains("[exit code 42]"));
    assert!(tool_content("timeout")?.contains("[timed out]"));
    assert!(tool_content("limit")?.contains("[output limit exceeded"));
    assert!(tool_content("denied")?.contains("[denied: operator refused]"));
    // Because `Exit::Denied` skipped `transcript.read`, no transcript rejection Problem was emitted.
    assert!(!events.iter().any(|e| matches!(e, Event::Problem(_))));
    Ok(())
}

#[test]
fn transcript_mirror_write_failure_is_non_fatal_after_wal_append() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "mirror_fail")?;
    let model = Arc::new(QueueModel::new(vec![Ok(done_reply("finished ok"))]));
    let exec = Arc::new(FnExecutor(Box::new(|_, _, _, _| Ok(Exit::Code(0)))));

    let mut host = Host::open(
        layout.clone(),
        session_for(layout.project_root()),
        TestWire,
        model,
        exec,
        config_with_inline(1024),
        |_| {},
    )?;

    // Replace `work/transcript.json` with a non-empty directory so `renameat` fails with EISDIR
    // (works even under root), without blocking `journal.jsonl` writes in `sessions/<id>/`.
    fs::remove_file(layout.transcript_path())?;
    fs::create_dir(layout.transcript_path())?;
    fs::write(layout.transcript_path().join("blocker"), b"x")?;

    let mut events = Vec::new();
    let run_res = host.run_user("go".into(), user_msg(), true, |e| events.push(e));
    // Clean up blocker before asserting so tempdir cleans smoothly.
    let _ = fs::set_permissions(layout.work_dir(), fs::Permissions::from_mode(0o700));
    let _ = fs::remove_dir_all(layout.transcript_path());

    run_res?;
    assert_eq!(host.state().phase, Phase::Idle);
    assert!(
        events.iter().any(
            |e| matches!(e, Event::Problem(p) if p.contains("failed to mirror transcript.json"))
        ),
        "expected non-fatal mirror Event::Problem, got {events:?}"
    );
    assert!(events.iter().any(|e| match e {
        Event::Saved(recs) => recs.iter().any(|r| matches!(
            r,
            Record::Stop {
                why: Stop::Done,
                ..
            }
        )),
        _ => false,
    }));
    Ok(())
}
