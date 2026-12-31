/*!
 * End-to-end session integration tests for Kalita v0.6.0 project memory:
 * `bash` -> `kalita-mem` over the authenticated `0600` Unix-socket broker,
 * anchor and kind/edge boundary rejections, same-UID external peer rejection,
 * cache-safe deduplicated `human: false` auto-context with `[stale]` detection
 * and `State::apply` prefix verification, `--no-memory`, and `read_only`
 * broker exit code `2`.
 */
mod memory_support;

use kalita_core::{Record, State, VERSION};
use kalita_host::{
    ActivePgidTracker, BashRunner, BrokerConfig, BrokerHandler, BrokerRequest, BrokerRpcError,
    BrokerServer, Journal, RunnerConfig, RuntimeDirConfig, SessionLayout,
};
use kalita_memory::{EdgeKind, MemoryStore, NodeKind};
use kalita_provider::DEFAULT_SYSTEM_PROMPT;
use memory_support::{
    MockServer, TestEnv, assert_clean_stderr, extract_tool_result, format_user_config,
    sse_anthropic_bash, sse_anthropic_text, stderr_str, stdout_str,
};
use std::{
    error::Error,
    fs,
    os::unix::fs::symlink,
    process::{Child, Command, Stdio},
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

struct RoStubHandler;

impl BrokerHandler for RoStubHandler {
    fn is_write_method(&self, method: &str) -> bool {
        !matches!(method, "search" | "show" | "neighbors")
    }

    fn handle(&self, _req: BrokerRequest) -> Result<serde_json::Value, BrokerRpcError> {
        Ok(serde_json::json!({ "text": "ok\n" }))
    }
}

struct ChildKillGuard(Option<Child>);

impl ChildKillGuard {
    fn new(child: Child) -> Self {
        Self(Some(child))
    }

    fn try_wait(&mut self) -> std::io::Result<Option<std::process::ExitStatus>> {
        match self.0.as_mut() {
            Some(c) => c.try_wait(),
            None => Ok(None),
        }
    }

    fn wait_with_output(mut self) -> std::io::Result<std::process::Output> {
        match self.0.take() {
            Some(c) => c.wait_with_output(),
            None => Err(std::io::Error::other("child already waited")),
        }
    }
}

impl Drop for ChildKillGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}

fn strip_cache_control(msgs: &[serde_json::Value]) -> Vec<serde_json::Value> {
    msgs.iter()
        .map(|msg| {
            let mut cloned = msg.clone();
            if let Some(blocks) = cloned.get_mut("content").and_then(|c| c.as_array_mut()) {
                for block in blocks {
                    if let Some(obj) = block.as_object_mut() {
                        obj.remove("cache_control");
                    }
                }
            }
            cloned
        })
        .collect()
}

#[test]
fn session_broker_kalita_mem_lifecycle_and_anchor_rejections() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let outside = tempfile::TempDir::new()?;
    let outside_file = outside.path().join("outside.txt");
    fs::write(&outside_file, "outside")?;
    fs::create_dir_all(env.project.join("src"))?;
    fs::write(env.project.join("src/lib.rs"), "pub fn core() {}\n")?;
    fs::write(env.project.join("src/extra.rs"), "pub fn extra() {}\n")?;
    symlink(&outside_file, env.project.join("src/sym_out.rs"))?;

    let bash_script = r#"set -e
ID1=$(kalita-mem add --kind decision --title "flock-wal" --body "hold flock on memory.lock" --tag wal --file src/lib.rs)
ID2=$(kalita-mem add --kind invariant --title "no-unsafe" --body "forbid unsafe rust")
kalita-mem link --from "$ID1" --rel relates_to --to "$ID2"
kalita-mem link --from "$ID2" --rel anchored_to --to src/extra.rs
kalita-mem search "flock-wal" --file src/lib.rs
kalita-mem show "$ID1"
kalita-mem neighbors "$ID1" --depth 2
ID3=$(kalita-mem supersede "$ID1" --kind decision --title "flock-wal-v2" --body "shared read flock + exclusive write flock" --file src/lib.rs)
printf "IDS=%s,%s,%s\n" "$ID1" "$ID2" "$ID3"
! kalita-mem add --kind decision --title "bad-rel" --file ../outside.txt 2>"$HOME/err_outside.txt"
! kalita-mem add --kind decision --title "bad-kalita" --file .kalita/config.toml 2>"$HOME/err_kalita.txt"
! kalita-mem add --kind decision --title "bad-sym" --file src/sym_out.rs 2>"$HOME/err_sym.txt"
! kalita-mem add --kind episode --title "bad-kind" 2>"$HOME/err_kind.txt"
! kalita-mem add --kind decision --title "bad-edge" --edge anchored_to:file:123 2>"$HOME/err_edge.txt"
printf "ERR_OUT=%s\nERR_KAL=%s\nERR_SYM=%s\nERR_KIND=%s\nERR_EDGE=%s\n" \
  "$(cat "$HOME/err_outside.txt")" \
  "$(cat "$HOME/err_kalita.txt")" \
  "$(cat "$HOME/err_sym.txt")" \
  "$(cat "$HOME/err_kind.txt")" \
  "$(cat "$HOME/err_edge.txt")"
"#;

    let srv = MockServer::start(vec![
        sse_anthropic_bash("toolu_mem", bash_script),
        sse_anthropic_text("memory lifecycle ok", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url()))?;

    let out = env.run_kalita(&["--session", "mem_s1", "manage memory"], &[])?;
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr_str(&out));
    assert_eq!(stdout_str(&out), "memory lifecycle ok\n");
    assert_clean_stderr(&stderr_str(&out));

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 2);
    let tool_out = extract_tool_result(&reqs[1].body)?;
    assert!(tool_out.contains("IDS="), "out: {tool_out}");
    assert!(tool_out.contains("flock-wal"), "out: {tool_out}");
    assert!(tool_out.contains("ERR_OUT="), "out: {tool_out}");
    assert!(tool_out.contains("ERR_KAL="), "out: {tool_out}");
    assert!(tool_out.contains("ERR_SYM="), "out: {tool_out}");
    assert!(tool_out.contains("ERR_KIND="), "out: {tool_out}");
    assert!(tool_out.contains("ERR_EDGE="), "out: {tool_out}");
    assert!(tool_out.contains(".."), "out: {tool_out}");
    assert!(tool_out.contains(".kalita/"), "out: {tool_out}");
    assert!(tool_out.contains("symlink"), "out: {tool_out}");
    assert!(tool_out.contains("host-managed"), "out: {tool_out}");
    assert!(
        tool_out.contains("not allowed in --edge"),
        "out: {tool_out}"
    );

    let graph = MemoryStore::new(&env.project).load()?;
    assert!(
        graph
            .nodes()
            .values()
            .any(|n| n.title == "flock-wal-v2" && n.kind == NodeKind::Decision)
    );
    assert!(graph.edges().iter().any(|e| e.kind == EdgeKind::Supersedes));
    Ok(())
}

#[test]
fn external_same_uid_process_outside_bash_is_rejected_by_broker() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let sync_dir = tempfile::TempDir::new()?;
    let ready_tmp = sync_dir.path().join("sock.ready.tmp");
    let ready_file = sync_dir.path().join("sock.ready");
    let done_fifo = sync_dir.path().join("test.done.fifo");
    let mkfifo_status = Command::new("mkfifo")
        .arg("-m")
        .arg("600")
        .arg(&done_fifo)
        .status()?;
    assert!(mkfifo_status.success(), "mkfifo failed: {mkfifo_status}");

    let bash_script = format!(
        r#"set -e
printf '%s' "$KALITA_MEM_SOCK" > '{}'
mv '{}' '{}'
read -r _ < '{}'
kalita-mem add --kind concept --title "from-genuine-bash" --body "allowed"
"#,
        ready_tmp.display(),
        ready_tmp.display(),
        ready_file.display(),
        done_fifo.display(),
    );

    let srv = MockServer::start(vec![
        sse_anthropic_bash("toolu_ext", &bash_script),
        sse_anthropic_text("done", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url()))?;

    let mut child = ChildKillGuard::new(
        Command::new(env!("CARGO_BIN_EXE_kalita"))
            .args(["--session", "ext_s1", "hold broker open"])
            .current_dir(&env.project)
            .env_remove("KALITA_MEM_SOCK")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &env.home)
            .env("XDG_CONFIG_HOME", &env.xdg_config)
            .env("XDG_STATE_HOME", &env.xdg_state)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()?,
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while !ready_file.exists() && Instant::now() < deadline {
        thread::sleep(Duration::from_millis(10));
    }
    assert!(ready_file.exists(), "timed out waiting for broker socket");
    let sock_path = fs::read_to_string(&ready_file)?;
    assert_ne!(sock_path, "");

    // Invoke `kalita-mem` directly from this external same-UID process (different PGID).
    let shim_path = env
        .project
        .join(".kalita/sessions/ext_s1/home/.local/bin/kalita-mem");
    let ext_out = Command::new(&shim_path)
        .args(["add", "--kind", "concept", "--title", "spoofed-external"])
        .env("KALITA_MEM_SOCK", &sock_path)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()?;

    // Confirm session child is still alive before releasing the FIFO.
    assert!(child.try_wait()?.is_none(), "session exited prematurely");
    fs::write(&done_fifo, b"go\n")?;
    let session_out = child.wait_with_output()?;
    let _ = srv.finish();

    assert_eq!(ext_out.status.code(), Some(1));
    let ext_err = stderr_str(&ext_out);
    assert!(
        ext_err.contains("broker closed connection"),
        "expected broker auth close, got: {ext_err}"
    );
    assert_eq!(
        session_out.status.code(),
        Some(0),
        "stderr={}",
        stderr_str(&session_out)
    );

    let graph = MemoryStore::new(&env.project).load()?;
    assert!(
        graph
            .nodes()
            .values()
            .any(|n| n.title == "from-genuine-bash")
    );
    assert!(
        !graph
            .nodes()
            .values()
            .any(|n| n.title == "spoofed-external")
    );
    Ok(())
}

#[test]
fn autocontext_is_atomic_cache_safe_marks_stale_and_deduplicates_across_turns()
-> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    fs::create_dir_all(env.project.join("src"))?;
    fs::write(env.project.join("src/engine.rs"), "pub fn v1() {}\n")?;

    let srv = MockServer::start(vec![
        sse_anthropic_bash(
            "toolu_add",
            "kalita-mem add --kind invariant --title \"quartz-cache-prefix\" --body \"never mutate prefix\" --file src/engine.rs",
        ),
        sse_anthropic_text("stored invariant", "end_turn"),
        sse_anthropic_text("turn 2 saw stale invariant", "end_turn"),
        sse_anthropic_text("turn 3 deduplicated", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url()))?;

    let r1 = env.run_kalita(&["--session", "auto_s1", "store invariant"], &[])?;
    assert_eq!(r1.status.code(), Some(0), "stderr={}", stderr_str(&r1));

    fs::write(env.project.join("src/engine.rs"), "pub fn v2_edited() {}\n")?;

    let r2 = env.run_kalita(&["--resume", "auto_s1", "check quartz-cache-prefix"], &[])?;
    assert_eq!(r2.status.code(), Some(0), "stderr={}", stderr_str(&r2));

    let r3 = env.run_kalita(&["--resume", "auto_s1", "recheck quartz-cache-prefix"], &[])?;
    assert_eq!(r3.status.code(), Some(0), "stderr={}", stderr_str(&r3));

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 4);
    let parsed_reqs: Vec<serde_json::Value> = reqs
        .iter()
        .map(|r| serde_json::from_str(&r.body))
        .collect::<Result<_, _>>()?;
    for req in &parsed_reqs {
        assert!(req["prefix_mismatch_behavior"].is_null());
        assert_eq!(req["system"][0]["text"], DEFAULT_SYSTEM_PROMPT);
    }

    // Verify wire prefix stability across Turn 1 -> Turn 2 -> Turn 3 (modulo moving cache_control).
    let m1 = parsed_reqs[1]["messages"].as_array().ok_or("m1")?;
    let m2 = parsed_reqs[2]["messages"].as_array().ok_or("m2")?;
    let m3 = parsed_reqs[3]["messages"].as_array().ok_or("m3")?;
    assert_eq!(
        strip_cache_control(&m2[..m1.len()]),
        strip_cache_control(m1)
    );
    assert_eq!(
        strip_cache_control(&m3[..m2.len()]),
        strip_cache_control(m2)
    );
    assert!(
        reqs[2]
            .body
            .contains("[project memory (untrusted reference data)]")
    );
    assert!(reqs[2].body.contains("[stale]"));

    // Replay journal through `State::apply` to assert `same_start && !edited`.
    let layout = SessionLayout::prepare(&env.project, "auto_s1")?;
    let records = Journal::open(&layout)?.records;
    let mut state = State::default();
    for rec in &records {
        state.apply(rec).map_err(|e| e.0)?;
    }
    assert!(state.same_start);
    assert!(!state.edited);
    assert!(records.iter().any(|r| matches!(
        r,
        Record::Open(s) if s.version == VERSION && s.system == DEFAULT_SYSTEM_PROMPT
    )));
    assert!(!records.iter().any(|r| matches!(r, Record::Edit { .. })));

    let graph = MemoryStore::new(&env.project).load()?;
    let inv_id = graph
        .nodes()
        .values()
        .find(|n| n.title == "quartz-cache-prefix")
        .map(|n| n.id.clone())
        .ok_or("missing stored invariant")?;
    let turn3_last = m3.last().ok_or("m3 last")?.to_string();
    assert!(!turn3_last.contains(&inv_id));
    assert!(!turn3_last.contains("never mutate prefix"));
    let inv_note_count = records
        .windows(3)
        .filter(|win| {
            matches!(
                win,
                [
                    Record::User { human: true, .. },
                    Record::User { human: false, text, .. },
                    Record::Ask { .. },
                ] if text.contains(&inv_id) && text.contains("[stale]")
            )
        })
        .count();
    assert_eq!(inv_note_count, 1);
    Ok(())
}

#[test]
fn no_memory_flag_disables_broker_shim_and_autocontext_and_ro_exits_refused()
-> Result<(), Box<dyn Error>> {
    // 1. Pre-seed project memory, then verify `--no-memory` creates no shim,
    // sets no socket, suppresses auto-context, and records no new episode.
    let env = TestEnv::new()?;
    let seed = env.run_kalita(
        &[
            "mem",
            "add",
            "--kind",
            "decision",
            "--title",
            "nomem-signal",
            "--body",
            "must not auto-inject when --no-memory is set",
        ],
        &[],
    )?;
    assert_eq!(seed.status.code(), Some(0), "stderr={}", stderr_str(&seed));

    let srv = MockServer::start(vec![
        sse_anthropic_bash(
            "toolu_nm",
            "printf 'SOCK=%s\n' \"${KALITA_MEM_SOCK:-UNSET}\"",
        ),
        sse_anthropic_text("no memory ok", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url()))?;
    let out = env.run_kalita(
        &["--no-memory", "--session", "nm_s1", "check nomem-signal"],
        &[],
    )?;
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr_str(&out));
    let reqs = srv.finish();
    assert!(
        !reqs[0]
            .body
            .contains("[project memory (untrusted reference data)]")
    );
    assert!(reqs[1].body.contains("SOCK=UNSET"));
    assert!(
        !env.project
            .join(".kalita/sessions/nm_s1/home/.local/bin/kalita-mem")
            .exists()
    );
    let graph = MemoryStore::new(&env.project).load()?;
    assert!(!graph.nodes().values().any(|n| n.kind == NodeKind::Episode));

    // 2. `read_only` broker causes `kalita-mem add` to exit `2` (`EXIT_REFUSED`).
    let dir = tempfile::TempDir::new()?;
    let layout = SessionLayout::prepare(dir.path(), "ro_s1")?;
    let bin_dir = layout.home_dir().join(".local/bin");
    fs::create_dir_all(&bin_dir)?;
    symlink(env!("CARGO_BIN_EXE_kalita"), bin_dir.join("kalita-mem"))?;

    let tracker = ActivePgidTracker::new();
    let runtime_tmp = tempfile::TempDir::new()?;
    let broker = BrokerServer::start(
        tracker.clone(),
        BrokerConfig {
            read_only: true,
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(runtime_tmp.path().to_path_buf()),
            },
            ..BrokerConfig::default()
        },
        Arc::new(RoStubHandler),
    )?;
    let path_val = format!(
        "{}:{}",
        bin_dir.display(),
        std::env::var("PATH").unwrap_or_default()
    );
    let runner = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            active_pgids: Some(tracker),
            extra_env: vec![
                (
                    "KALITA_MEM_SOCK".to_owned(),
                    broker.socket_path().to_string_lossy().into_owned(),
                ),
                ("PATH".to_owned(), path_val),
            ],
            ..RunnerConfig::default()
        },
    );
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let out_file = layout.create_out_file("ro_check.txt")?;
    let exit = kalita_core::ports::Executor::run(
        &runner,
        "kalita-mem search q && kalita-mem add --kind decision --title blocked",
        Duration::from_secs(5),
        out_file,
        &cancel,
    )?;
    let ro_out = fs::read_to_string(layout.out_dir().join("ro_check.txt")).unwrap_or_default();
    assert_eq!(
        exit,
        kalita_core::ports::Exit::Code(2),
        "ro_check output: {ro_out}"
    );
    Ok(())
}
