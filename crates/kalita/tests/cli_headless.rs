/*!
 * End-to-end integration tests for the headless `kalita` CLI binary:
 * argument parsing, all three API formats, `bash` tool execution with secret
 * scrubbing and isolated `$HOME`/`$KALITA_WORK`, non-TTY fail-closed manual
 * approval and unfamiliar `.kalita/` gating, session resume/creation checks,
 * and deterministic exit codes (`0`, `1`, `2`, `3`, `4`, `130`).
 */
mod headless_support;

use headless_support::{
    MockResponse, MockServer, TestEnv, assert_clean_stderr, config_path_for, format_user_config,
    seed_crashed_session, sse_anthropic_bash, sse_anthropic_text, stderr_str, stdout_str,
};
use kalita_host::TrustStore;
use rustix::process::{Pid, Signal, kill_process};
use std::{
    error::Error,
    fs,
    net::{TcpListener, TcpStream},
    process::{Command, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

fn sse_responses_text(text: &str) -> MockResponse {
    let item = serde_json::json!({
        "type": "response.output_item.done",
        "output_index": 0,
        "item": {
            "id": "msg_1",
            "type": "message",
            "role": "assistant",
            "content": [{ "type": "output_text", "text": text }]
        }
    })
    .to_string();
    MockResponse::sse(&[
        ("", &item),
        (
            "",
            r#"{"type":"response.completed","response":{"status":"completed","usage":{"input_tokens":40,"output_tokens":12,"total_tokens":52}}}"#,
        ),
    ])
}

fn sse_chat_text(text: &str, finish_reason: &str) -> MockResponse {
    let chunk = serde_json::json!({
        "choices": [{
            "index": 0,
            "delta": { "role": "assistant", "content": text },
            "finish_reason": finish_reason
        }]
    })
    .to_string();
    MockResponse::sse(&[
        ("", &chunk),
        (
            "",
            r#"{"choices":[],"usage":{"prompt_tokens":30,"completion_tokens":8,"total_tokens":38}}"#,
        ),
        ("", "[DONE]"),
    ])
}

#[test]
fn help_version_and_invalid_flags() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;

    let help = env.run_kalita(&["--help"], None, &[])?;
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout_str(&help).contains("Usage: kalita"));
    assert_eq!(stderr_str(&help), "");

    let ver = env.run_kalita(&["--version"], None, &[])?;
    assert_eq!(ver.status.code(), Some(0));
    assert_eq!(
        stdout_str(&ver),
        format!("kalita {}\n", env!("CARGO_PKG_VERSION"))
    );

    let bad = env.run_kalita(&["--definitely-invalid"], None, &[])?;
    assert_eq!(bad.status.code(), Some(1));
    assert_eq!(stdout_str(&bad), "");
    assert!(stderr_str(&bad).contains("unknown option"));

    let conflict = env.run_kalita(&["--resume", "a", "--session", "b"], None, &[])?;
    assert_eq!(conflict.status.code(), Some(1));
    assert!(stderr_str(&conflict).contains("mutually exclusive"));
    Ok(())
}

#[test]
fn happy_path_anthropic_responses_and_chat_with_raw_piped_stdout() -> Result<(), Box<dyn Error>> {
    let raw_answer = "\x1b[31mhello\x1b[0m\nline two";

    let env_a = TestEnv::new()?;
    let srv_a = MockServer::start(vec![sse_anthropic_text(raw_answer, "end_turn")])?;
    env_a.write_user_config(&format_user_config("anthropic", srv_a.base_url(), ""))?;
    let out_a = env_a.run_kalita(&[], Some("prompt from stdin"), &[])?;
    assert_eq!(
        out_a.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&out_a)
    );
    assert_eq!(stdout_str(&out_a), format!("{raw_answer}\n"));
    assert_clean_stderr(&stderr_str(&out_a));
    assert!(stderr_str(&out_a).contains("[stop] done"));
    let reqs_a = srv_a.finish();
    assert_eq!(reqs_a.len(), 1);
    assert!(reqs_a[0].raw_headers.starts_with("POST /v1/messages "));

    let env_r = TestEnv::new()?;
    let srv_r = MockServer::start(vec![sse_responses_text("responses ok")])?;
    env_r.write_user_config(&format_user_config("responses", srv_r.base_url(), ""))?;
    let out_r = env_r.run_kalita(&["-p", "ping", "responses"], None, &[])?;
    assert_eq!(
        out_r.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&out_r)
    );
    assert_eq!(stdout_str(&out_r), "responses ok\n");
    assert_clean_stderr(&stderr_str(&out_r));
    let reqs_r = srv_r.finish();
    assert_eq!(reqs_r.len(), 1);
    assert!(reqs_r[0].raw_headers.starts_with("POST /v1/responses "));

    let env_c = TestEnv::new()?;
    let srv_c = MockServer::start(vec![sse_chat_text("chat ok", "stop")])?;
    env_c.write_user_config(&format_user_config("chat", srv_c.base_url(), ""))?;
    let out_c = env_c.run_kalita(&["--", "--not-a-flag"], None, &[])?;
    assert_eq!(
        out_c.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&out_c)
    );
    assert_eq!(stdout_str(&out_c), "chat ok\n");
    assert_clean_stderr(&stderr_str(&out_c));
    let reqs_c = srv_c.finish();
    assert_eq!(reqs_c.len(), 1);
    assert!(
        reqs_c[0]
            .raw_headers
            .starts_with("POST /v1/chat/completions ")
    );
    Ok(())
}

#[test]
fn bash_tool_scrubs_key_env_and_exports_isolated_home_and_work() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let cmd = "printf 'KEY=%s\\nHOME=%s\\nWORK=%s\\n' \"${KALITA_TEST_SECRET:-UNSET}\" \"$HOME\" \"$KALITA_WORK\"";
    let srv = MockServer::start(vec![
        sse_anthropic_bash("toolu_env", cmd),
        sse_anthropic_text("env verified", "end_turn"),
    ])?;

    let cfg = format!(
        r#"default_endpoint = "mock"
[endpoint.mock]
format = "anthropic"
base_url = "{}"
key_env = "KALITA_TEST_SECRET"
model = "claude-test"
window = 100000
"#,
        srv.base_url()
    );
    env.write_user_config(&cfg)?;

    let out = env.run_kalita(
        &["--session", "tool_run", "inspect env"],
        None,
        &[("KALITA_TEST_SECRET", "sk-secret-xyz-999")],
    )?;
    assert_eq!(out.status.code(), Some(0), "stderr: {}", stderr_str(&out));
    assert_eq!(stdout_str(&out), "env verified\n");
    assert_clean_stderr(&stderr_str(&out));

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 2);
    assert!(
        reqs[0]
            .raw_headers
            .to_ascii_lowercase()
            .contains("x-api-key: sk-secret-xyz-999")
    );
    assert!(reqs[1].body.contains("KEY=UNSET"));
    assert!(!reqs[1].body.contains("sk-secret-xyz-999"));
    let expected_home = env.project.join(".kalita/sessions/tool_run/home");
    let expected_work = env.project.join(".kalita/sessions/tool_run/work");
    assert!(
        reqs[1]
            .body
            .contains(&format!("HOME={}", expected_home.display()))
    );
    assert!(
        reqs[1]
            .body
            .contains(&format!("WORK={}", expected_work.display()))
    );
    Ok(())
}

#[test]
fn non_tty_manual_mode_fails_closed_via_cli_and_config() -> Result<(), Box<dyn Error>> {
    let env1 = TestEnv::new()?;
    let srv1 = MockServer::start(vec![
        sse_anthropic_bash("toolu_m1", "touch forbidden_cli.txt"),
        sse_anthropic_text("denied as expected", "end_turn"),
    ])?;
    env1.write_user_config(&format_user_config("anthropic", srv1.base_url(), ""))?;
    let out1 = env1.run_kalita(&["--mode", "manual", "run forbidden"], None, &[])?;
    assert_eq!(out1.status.code(), Some(2), "stderr: {}", stderr_str(&out1));
    assert!(!env1.project.join("forbidden_cli.txt").exists());
    assert!(stderr_str(&out1).contains("[end] denied"));
    let reqs1 = srv1.finish();
    assert_eq!(reqs1.len(), 2);
    assert!(
        reqs1[1]
            .body
            .contains("manual approval required in non-interactive mode")
    );

    let env2 = TestEnv::new()?;
    let srv2 = MockServer::start(vec![
        sse_anthropic_bash("toolu_m2", "touch forbidden_cfg.txt"),
        sse_anthropic_text("denied from config", "end_turn"),
    ])?;
    env2.write_user_config(&format_user_config(
        "anthropic",
        srv2.base_url(),
        "mode = \"manual\"\n",
    ))?;
    let out2 = env2.run_kalita(&["run forbidden"], None, &[])?;
    assert_eq!(out2.status.code(), Some(2), "stderr: {}", stderr_str(&out2));
    assert!(!env2.project.join("forbidden_cfg.txt").exists());
    let _ = srv2.finish();

    let env3 = TestEnv::new()?;
    fs::create_dir_all(env3.project.join(".kalita"))?;
    fs::write(config_path_for(&env3.project), "mode = \"manual\"\n")?;
    TrustStore::new(env3.trust_store_path())?.record(&env3.project)?;
    let srv3 = MockServer::start(vec![
        sse_anthropic_bash("toolu_m3", "touch forbidden_proj.txt"),
        sse_anthropic_text("project manual won", "end_turn"),
    ])?;
    env3.write_user_config(&format_user_config("anthropic", srv3.base_url(), ""))?;
    let out3 = env3.run_kalita(&["--mode=auto", "try auto"], None, &[])?;
    assert_eq!(out3.status.code(), Some(2), "stderr: {}", stderr_str(&out3));
    assert!(!env3.project.join("forbidden_proj.txt").exists());
    let _ = srv3.finish();
    Ok(())
}

#[test]
fn unfamiliar_kalita_fails_closed_before_loading_config_or_sessions() -> Result<(), Box<dyn Error>>
{
    let env = TestEnv::new()?;
    fs::create_dir_all(env.project.join(".kalita"))?;
    fs::write(
        config_path_for(&env.project),
        "this is not valid toml =[[[\n",
    )?;
    let out = env.run_kalita(&["hello"], None, &[])?;
    assert_eq!(out.status.code(), Some(2), "stderr: {}", stderr_str(&out));
    assert_eq!(stdout_str(&out), "");
    assert!(stderr_str(&out).contains("unfamiliar .kalita/"));
    assert!(!env.project.join(".kalita/sessions").exists());
    Ok(())
}

#[test]
fn deterministic_exit_codes_fault_refused_limit_truncated_overflow_crash()
-> Result<(), Box<dyn Error>> {
    let env_fault = TestEnv::new()?;
    let srv_fault = MockServer::start(vec![MockResponse::json_error(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#,
    )])?;
    env_fault.write_user_config(&format_user_config("anthropic", srv_fault.base_url(), ""))?;
    let out_fault = env_fault.run_kalita(&["trigger fault"], None, &[])?;
    assert_eq!(out_fault.status.code(), Some(1));
    assert_eq!(stdout_str(&out_fault), "");
    let _ = srv_fault.finish();

    let env_ref = TestEnv::new()?;
    let srv_ref = MockServer::start(vec![sse_chat_text("", "content_filter")])?;
    env_ref.write_user_config(&format_user_config("chat", srv_ref.base_url(), ""))?;
    let out_ref = env_ref.run_kalita(&["trigger refusal"], None, &[])?;
    assert_eq!(out_ref.status.code(), Some(2));
    assert_eq!(stdout_str(&out_ref), "");
    let _ = srv_ref.finish();

    let env_lim = TestEnv::new()?;
    let srv_lim = MockServer::start(vec![sse_anthropic_bash("toolu_lim", "echo hi")])?;
    env_lim.write_user_config(&format_user_config(
        "anthropic",
        srv_lim.base_url(),
        "[limits]\nturns = 1\n",
    ))?;
    let out_lim = env_lim.run_kalita(&["trigger limit"], None, &[])?;
    assert_eq!(
        out_lim.status.code(),
        Some(3),
        "stderr: {}",
        stderr_str(&out_lim)
    );
    assert_eq!(stdout_str(&out_lim), "");
    let _ = srv_lim.finish();

    let env_trunc = TestEnv::new()?;
    let srv_trunc = MockServer::start(vec![sse_anthropic_text("cut off", "max_tokens")])?;
    env_trunc.write_user_config(&format_user_config("anthropic", srv_trunc.base_url(), ""))?;
    let out_trunc = env_trunc.run_kalita(&["trigger truncated"], None, &[])?;
    assert_eq!(out_trunc.status.code(), Some(3));
    assert_eq!(stdout_str(&out_trunc), "");
    let _ = srv_trunc.finish();

    let env_ovf = TestEnv::new()?;
    let srv_ovf = MockServer::start(vec![MockResponse::json_error(
        400,
        r#"{"error":{"type":"invalid_request_error","message":"prompt is too long: 300000 tokens > 200000 maximum"}}"#,
    )])?;
    env_ovf.write_user_config(&format_user_config("anthropic", srv_ovf.base_url(), ""))?;
    let out_ovf = env_ovf.run_kalita(&["trigger overflow"], None, &[])?;
    assert_eq!(
        out_ovf.status.code(),
        Some(3),
        "stderr: {}",
        stderr_str(&out_ovf)
    );
    assert_eq!(stdout_str(&out_ovf), "");
    let _ = srv_ovf.finish();

    // Stop::Crash -> 4 on `--resume` without prompt.
    let env_crash = TestEnv::new()?;
    let srv_crash = MockServer::start(vec![])?;
    env_crash.write_user_config(&format_user_config("anthropic", srv_crash.base_url(), ""))?;
    seed_crashed_session(&env_crash, "crashed_1")?;
    let out_crash = env_crash.run_kalita(&["--resume", "crashed_1"], Some(""), &[])?;
    assert_eq!(
        out_crash.status.code(),
        Some(4),
        "stderr: {}",
        stderr_str(&out_crash)
    );
    assert_eq!(stdout_str(&out_crash), "");
    assert!(stderr_str(&out_crash).contains("[stop] crash"));
    assert!(!env_crash.project.join("must_not_rerun.txt").exists());
    assert_eq!(srv_crash.finish().len(), 0);
    Ok(())
}

#[test]
fn resume_and_session_id_lifecycle() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv = MockServer::start(vec![
        sse_anthropic_text("first answer", "end_turn"),
        sse_anthropic_text("second answer", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url(), ""))?;

    let missing = env.run_kalita(&["--resume", "nonexistent", "hi"], None, &[])?;
    assert_eq!(missing.status.code(), Some(1));
    assert!(!env.project.join(".kalita/sessions/nonexistent").exists());

    let run1 = env.run_kalita(&["--session", "s_keep", "remember alpha"], None, &[])?;
    assert_eq!(run1.status.code(), Some(0), "stderr: {}", stderr_str(&run1));
    assert_eq!(stdout_str(&run1), "first answer\n");

    let dup = env.run_kalita(&["--session", "s_keep", "duplicate"], None, &[])?;
    assert_eq!(dup.status.code(), Some(1));
    assert!(stderr_str(&dup).contains("already exists"));

    let run2 = env.run_kalita(&["--resume", "s_keep", "what was it?"], None, &[])?;
    assert_eq!(run2.status.code(), Some(0), "stderr: {}", stderr_str(&run2));
    assert_eq!(stdout_str(&run2), "second answer\n");

    let reqs = srv.finish();
    assert_eq!(reqs.len(), 2);
    assert!(reqs[1].body.contains("remember alpha"));
    assert!(reqs[1].body.contains("first answer"));
    assert!(reqs[1].body.contains("what was it?"));
    Ok(())
}

#[test]
fn sigint_interrupts_inflight_request_and_exits_130() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let addr = listener.local_addr()?;
    let base_url = format!("http://{addr}/v1");
    env.write_user_config(&format_user_config("anthropic", &base_url, ""))?;

    let (accepted_tx, accepted_rx) = mpsc::channel();
    let (done_tx, done_rx) = mpsc::channel();
    let srv_handle = thread::spawn(move || {
        if let Ok((stream, _)) = listener.accept() {
            let _ = accepted_tx.send(());
            let _ = done_rx.recv();
            drop(stream);
        }
    });

    let mut child = Command::new(env!("CARGO_BIN_EXE_kalita"))
        .args(["wait for interrupt"])
        .current_dir(&env.project)
        .env("HOME", &env.home)
        .env("XDG_CONFIG_HOME", &env.xdg_config)
        .env("XDG_STATE_HOME", &env.xdg_state)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;

    if let Err(err) = accepted_rx.recv_timeout(Duration::from_secs(5)) {
        let _ = child.kill();
        let _ = child.wait();
        let _ = TcpStream::connect(addr);
        let _ = done_tx.send(());
        let _ = srv_handle.join();
        return Err(Box::new(err));
    }

    let pid = Pid::from_raw(i32::try_from(child.id())?).ok_or("invalid child pid")?;
    kill_process(pid, Signal::INT)?;

    let out = child.wait_with_output()?;
    let _ = done_tx.send(());
    let _ = srv_handle.join();

    assert_eq!(out.status.code(), Some(130), "stderr: {}", stderr_str(&out));
    assert_eq!(stdout_str(&out), "");
    assert!(stderr_str(&out).contains("[stop] interrupted"));
    Ok(())
}
