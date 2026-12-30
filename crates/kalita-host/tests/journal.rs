/*!
 * Integration tests for `kalita_host::journal`: atomic batch WAL writes,
 * `0600` permission tightening, single-process `flock` locking (in-process and
 * cross-process with `SIGKILL`), torn-line truncation, and symlink/FIFO/dir
 * rejection.
 */
use kalita_core::{Call, Finish, Json, Record, Reply, RunStatus, Session, Stop, Usage, VERSION};
use kalita_host::{Journal, JournalError, SessionLayout};
use serde_json::json;
use std::{
    error::Error,
    fs::{self, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::{Child, Command, Stdio},
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const GENESIS: &str = "0000000000000000000000000000000000000000000000000000000000000000";

fn mode_bits(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

struct ChildGuard(Option<Child>);

impl ChildGuard {
    fn kill_and_wait(&mut self) -> io::Result<()> {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait()?;
        }
        Ok(())
    }
}

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.0.take() {
            let _ = child.kill();
            let _ = child.wait();
        }
    }
}

fn sample_open() -> Record {
    Record::Open(Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "claude-test".to_owned(),
        root: "/tmp/proj".to_owned(),
        system: "sys".to_owned(),
        tool: json!({"z": 1, "a": 2}),
        parent: None,
    })
}

fn sample_user(text: &str, item: Json) -> Record {
    Record::User {
        text: text.to_owned(),
        item,
        human: true,
        at: 1_700_000_000_000,
    }
}

fn sample_reply(cost: f64) -> Record {
    Record::Reply(Reply {
        items: vec![json!({"role": "assistant", "z": 1, "a": 0.1_f64 + 0.2_f64})],
        text: "done".to_owned(),
        calls: vec![Call {
            id: "c1".to_owned(),
            command: Ok("echo hi".to_owned()),
            timeout_s: Some(30),
            label: Some("greet".to_owned()),
        }],
        finish: Finish::Complete,
        usage: Usage {
            context: 100,
            input: 80,
            cached: 40,
            cache_write: 10,
            output: 20,
            cost: Some(cost),
        },
    })
}

#[test]
fn append_reopen_roundtrips_batches_key_order_floats_and_tightens_0600() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "j_roundtrip")?;

    // Pre-create permissive 0644 files to verify `Journal::open` tightens both to 0600.
    fs::write(layout.lock_path(), b"")?;
    fs::write(layout.journal_path(), b"")?;
    fs::set_permissions(layout.lock_path(), fs::Permissions::from_mode(0o644))?;
    fs::set_permissions(layout.journal_path(), fs::Permissions::from_mode(0o644))?;

    let mut opened = Journal::open(&layout)?;
    assert_eq!(opened.records, []);
    assert!(!opened.truncated_tail);
    assert_eq!(opened.journal.line_count(), 0);
    assert_eq!(opened.journal.last_hash(), GENESIS);
    assert_eq!(mode_bits(&layout.lock_path())?, 0o600);
    assert_eq!(mode_bits(&layout.journal_path())?, 0o600);

    // Empty batch is a no-op.
    opened.journal.append(&[])?;
    assert_eq!(opened.journal.line_count(), 0);
    assert_eq!(fs::metadata(layout.journal_path())?.len(), 0);

    let tricky_cost = 0.000_123_456_789_012_345_f64;
    let tricky_item: Json = serde_json::from_str(
        r#"{"z_last":1,"a_first":2,"nested":{"d":0.30000000000000004,"b":1e-17}}"#,
    )?;
    let batch1 = vec![sample_open(), sample_user("hi", tricky_item.clone())];
    let batch2 = vec![
        Record::Ask {
            ticket: 1,
            meter: Some(json!({"tokens": 42})),
        },
        sample_reply(tricky_cost),
        Record::Begin {
            ticket: 2,
            out: "out/0001_greet.txt".to_owned(),
        },
        Record::End {
            status: RunStatus::Ok,
            item: json!({"ok": true}),
        },
        Record::Stop {
            why: Stop::Done,
            detail: String::new(),
        },
    ];

    opened.journal.append(&batch1)?;
    opened.journal.append(&batch2)?;
    assert_eq!(opened.journal.line_count(), 2);
    let hash_after_2 = opened.journal.last_hash().to_owned();
    assert_ne!(hash_after_2, GENESIS);
    drop(opened);

    let mut reopened = Journal::open(&layout)?;
    assert!(!reopened.truncated_tail);
    assert_eq!(reopened.journal.line_count(), 2);
    assert_eq!(reopened.journal.last_hash(), hash_after_2);

    let mut expected = batch1;
    expected.extend(batch2);
    assert_eq!(reopened.records, expected);

    if let Record::User { item, .. } = &reopened.records[1] {
        assert_eq!(
            serde_json::to_string(item)?,
            serde_json::to_string(&tricky_item)?
        );
    } else {
        return Err("expected Record::User at index 1".into());
    }

    if let Record::Reply(reply) = &reopened.records[3] {
        assert_eq!(
            reply.usage.cost.map(f64::to_bits),
            Some(tricky_cost.to_bits())
        );
    } else {
        return Err("expected Record::Reply at index 3".into());
    }

    reopened.journal.append(&[Record::Cancel])?;
    assert_eq!(reopened.journal.line_count(), 3);
    drop(reopened);

    let final_open = Journal::open(&layout)?;
    assert_eq!(final_open.records.len(), expected.len() + 1);
    assert_eq!(final_open.records.last(), Some(&Record::Cancel));
    Ok(())
}

#[test]
fn session_lock_blocks_same_process_and_child_and_releases_on_drop_or_sigkill() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "j_lock")?;

    let opened = Journal::open(&layout)?;
    assert!(matches!(Journal::open(&layout), Err(JournalError::Locked)));

    let exe = std::env::current_exe()?;
    let status = Command::new(&exe)
        .args(["--exact", "journal_lock_child_helper", "--nocapture"])
        .env("KALITA_LOCK_HELPER_MODE", "expect_locked")
        .env("KALITA_LOCK_HELPER_ROOT", dir.path())
        .status()?;
    assert!(status.success(), "child failed to observe Locked");

    drop(opened);
    let reopened = Journal::open(&layout)?;
    drop(reopened);

    let mut child = Command::new(&exe)
        .args(["--exact", "journal_lock_child_helper", "--nocapture"])
        .env("KALITA_LOCK_HELPER_MODE", "hold_until_killed")
        .env("KALITA_LOCK_HELPER_ROOT", dir.path())
        .stdout(Stdio::piped())
        .spawn()?;
    let child_stdout = child
        .stdout
        .take()
        .ok_or_else(|| io::Error::other("missing child stdout pipe"))?;
    let mut guard = ChildGuard(Some(child));

    let mut reader = BufReader::new(child_stdout);
    let mut line = String::new();
    let mut locked_ready = false;
    while reader.read_line(&mut line)? > 0 {
        if line.trim() == "KALITA_LOCKED_READY" {
            locked_ready = true;
            break;
        }
        line.clear();
    }
    assert!(locked_ready, "child never signaled lock acquisition");
    assert!(matches!(Journal::open(&layout), Err(JournalError::Locked)));

    guard.kill_and_wait()?;

    let after_kill = Journal::open(&layout)?;
    assert_eq!(after_kill.journal.line_count(), 0);
    Ok(())
}

#[test]
fn journal_lock_child_helper() -> TestResult {
    let Ok(mode) = std::env::var("KALITA_LOCK_HELPER_MODE") else {
        return Ok(());
    };
    let root = std::env::var("KALITA_LOCK_HELPER_ROOT")?;
    let layout = SessionLayout::prepare(root, "j_lock")?;

    match mode.as_str() {
        "expect_locked" => {
            assert!(matches!(Journal::open(&layout), Err(JournalError::Locked)));
        }
        "hold_until_killed" => {
            let _opened = Journal::open(&layout)?;
            println!("KALITA_LOCKED_READY");
            io::stdout().flush()?;
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
        other => return Err(format!("unknown helper mode {other}").into()),
    }
    Ok(())
}

#[test]
fn torn_trailing_lines_are_truncated_and_chain_continues() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "j_torn")?;

    // Torn line 1 on otherwise empty journal.
    fs::write(layout.journal_path(), br#"{"prev":"0000"#)?;
    let mut opened = Journal::open(&layout)?;
    assert!(opened.truncated_tail);
    assert_eq!(opened.records, []);
    assert_eq!(fs::metadata(layout.journal_path())?.len(), 0);

    opened.journal.append(&[sample_open()])?;
    opened.journal.append(&[Record::Cancel])?;
    let good_len = fs::metadata(layout.journal_path())?.len();
    drop(opened);

    // Mid-JSON torn tail without '\n'.
    let mut raw = OpenOptions::new()
        .append(true)
        .open(layout.journal_path())?;
    raw.write_all(br#"{"prev":"dead","hash":"beef","records":[{"Cancel"#)?;
    drop(raw);

    let mut recovered = Journal::open(&layout)?;
    assert!(recovered.truncated_tail);
    assert_eq!(recovered.records, vec![sample_open(), Record::Cancel]);
    assert_eq!(fs::metadata(layout.journal_path())?.len(), good_len);

    recovered.journal.append(&[Record::Stop {
        why: Stop::Crash,
        detail: "recovered".to_owned(),
    }])?;
    drop(recovered);

    // NUL-byte torn tail without '\n'.
    let len_after_3 = fs::metadata(layout.journal_path())?.len();
    let mut raw2 = OpenOptions::new()
        .append(true)
        .open(layout.journal_path())?;
    raw2.write_all(b"\0\0\0\0\0")?;
    drop(raw2);

    let recovered2 = Journal::open(&layout)?;
    assert!(recovered2.truncated_tail);
    assert_eq!(recovered2.records.len(), 3);
    assert_eq!(fs::metadata(layout.journal_path())?.len(), len_after_3);
    drop(recovered2);

    let clean = Journal::open(&layout)?;
    assert!(!clean.truncated_tail);
    assert_eq!(clean.records.len(), 3);
    Ok(())
}

#[test]
fn symlinks_directories_and_fifos_at_lock_or_journal_are_rejected() -> TestResult {
    for (is_lock, dangling) in [(true, false), (true, true), (false, false), (false, true)] {
        let dir = tempdir()?;
        let layout = SessionLayout::prepare(dir.path(), "j_sym")?;
        let outside = dir.path().join("outside");
        if !dangling {
            fs::write(&outside, b"keep")?;
        }
        let target_path = if is_lock {
            layout.lock_path()
        } else {
            layout.journal_path()
        };
        symlink(&outside, &target_path)?;
        assert!(matches!(Journal::open(&layout), Err(JournalError::Io(_))));
        if dangling {
            assert!(!outside.exists());
        } else {
            assert_eq!(fs::read(&outside)?, b"keep");
        }
    }

    // Directories and FIFOs at either session.lock or journal.jsonl fail without blocking.
    for is_lock in [true, false] {
        let dir = tempdir()?;
        let layout = SessionLayout::prepare(dir.path(), "j_dir")?;
        let path = if is_lock {
            layout.lock_path()
        } else {
            layout.journal_path()
        };
        fs::create_dir(&path)?;
        assert!(matches!(Journal::open(&layout), Err(JournalError::Io(_))));

        let fifo_dir = tempdir()?;
        let fifo_layout = SessionLayout::prepare(fifo_dir.path(), "j_fifo")?;
        let fifo_path = if is_lock {
            fifo_layout.lock_path()
        } else {
            fifo_layout.journal_path()
        };
        assert!(Command::new("mkfifo").arg(&fifo_path).status()?.success());
        assert!(matches!(
            Journal::open(&fifo_layout),
            Err(JournalError::Io(_))
        ));
    }
    Ok(())
}
