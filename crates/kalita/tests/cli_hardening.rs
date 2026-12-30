/*!
 * Additional security, boundary, and error-path integration tests for the
 * `kalita` CLI binary: `--mode manual` tightening against project `auto`,
 * ANSI/BiDi sanitization of provider error bodies, empty/oversized stdin,
 * `-e`/`--cwd` validation, project trust-boundary rejections, and clean
 * execution on a fresh project.
 */
mod headless_support;

use headless_support::{
    MockResponse, MockServer, TestEnv, assert_clean_stderr, config_path_for, format_user_config,
    seed_crashed_session, sse_anthropic_bash, sse_anthropic_text, stderr_str, stdout_str,
};
use kalita_host::TrustStore;
use std::{
    error::Error,
    fs,
    io::Write,
    process::{Command, Stdio},
};
use tempfile::TempDir;

#[test]
fn cli_mode_manual_tightens_project_auto_and_sanitizes_provider_errors()
-> Result<(), Box<dyn Error>> {
    // Trusted project explicitly declares `mode = "auto"`, CLI `--mode manual` must tighten
    // and fail closed in non-TTY with exit code 2 without hitting `ModeWeakened`.
    let env = TestEnv::new()?;
    fs::create_dir_all(env.project.join(".kalita"))?;
    fs::write(config_path_for(&env.project), "mode = \"auto\"\n")?;
    TrustStore::new(env.trust_store_path())?.record(&env.project)?;

    let srv = MockServer::start(vec![
        sse_anthropic_bash("toolu_tight", "touch must_not_run.txt"),
        sse_anthropic_text("denied under manual", "end_turn"),
    ])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url(), ""))?;

    let out = env.run_kalita(&["--mode", "manual", "try bash"], None, &[])?;
    assert_eq!(out.status.code(), Some(2), "stderr: {}", stderr_str(&out));
    assert!(!env.project.join("must_not_run.txt").exists());
    assert!(stderr_str(&out).contains("[end] denied"));
    assert_eq!(srv.finish().len(), 2);

    // Provider error containing raw ESC, OSC 52, and BiDi override is stripped on stderr.
    let env_err = TestEnv::new()?;
    let payload = serde_json::json!({
        "error": {
            "type": "invalid_request_error",
            "message": "bad \x1b[31mred\x1b[0m \x1b]52;c;AAAA\x07 \u{202e}spoof"
        }
    })
    .to_string();
    let srv_err = MockServer::start(vec![MockResponse::json_error(400, &payload)])?;
    env_err.write_user_config(&format_user_config("anthropic", srv_err.base_url(), ""))?;

    let out_err = env_err.run_kalita(&["trigger esc error"], None, &[])?;
    assert_eq!(out_err.status.code(), Some(1));
    assert_eq!(stdout_str(&out_err), "");
    let stderr = stderr_str(&out_err);
    assert_clean_stderr(&stderr);
    assert!(!stderr.contains('\x07'), "BEL leaked to stderr: {stderr:?}");
    assert!(
        !stderr.contains("52;c;AAAA"),
        "OSC 52 payload leaked to stderr: {stderr:?}"
    );
    assert!(stderr.contains("spoof"), "stderr: {stderr}");
    assert_eq!(srv_err.finish().len(), 1);
    Ok(())
}

#[test]
fn empty_whitespace_and_oversized_stdin_prompts_fail_cleanly() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv = MockServer::start(vec![sse_anthropic_text("saved ok", "end_turn")])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url(), ""))?;

    // Empty piped stdin on fresh repo -> exit 1 without creating `.kalita/`.
    let empty = env.run_kalita(&[], Some(""), &[])?;
    assert_eq!(empty.status.code(), Some(1));
    assert_eq!(stdout_str(&empty), "");
    assert!(!env.project.join(".kalita").exists());

    // Whitespace-only positional prompt -> exit 1 without creating `.kalita/`.
    let ws = env.run_kalita(&["   \t  "], None, &[])?;
    assert_eq!(ws.status.code(), Some(1));
    assert!(!env.project.join(".kalita").exists());

    // Oversized (>16 MiB) stdin -> exit 1 without creating `.kalita/`.
    let mut child = Command::new(env!("CARGO_BIN_EXE_kalita"))
        .current_dir(&env.project)
        .env("HOME", &env.home)
        .env("XDG_CONFIG_HOME", &env.xdg_config)
        .env("XDG_STATE_HOME", &env.xdg_state)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = child.stdin.take() {
        let chunk = vec![b'a'; 64 * 1024];
        for _ in 0..257 {
            if stdin.write_all(&chunk).is_err() {
                break;
            }
        }
        drop(stdin);
    }
    let big = child.wait_with_output()?;
    assert_eq!(big.status.code(), Some(1));
    assert!(stderr_str(&big).contains("exceeds maximum size"));
    assert!(!env.project.join(".kalita").exists());

    // Create a clean non-crashed session, then `--resume` with empty stdin -> exit 1.
    let ok = env.run_kalita(&["--session", "clean_s", "hello"], None, &[])?;
    assert_eq!(ok.status.code(), Some(0), "stderr: {}", stderr_str(&ok));
    let empty_resume = env.run_kalita(&["--resume", "clean_s"], Some(""), &[])?;
    assert_eq!(empty_resume.status.code(), Some(1));
    assert!(stderr_str(&empty_resume).contains("no prompt provided"));
    assert_eq!(srv.finish().len(), 1);
    Ok(())
}

#[test]
fn endpoint_selection_cwd_and_config_trust_boundary_rejections() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv_primary = MockServer::start(vec![])?;
    let srv_alt = MockServer::start(vec![sse_anthropic_text("alt endpoint", "end_turn")])?;

    let user_cfg = format!(
        r#"default_endpoint = "local"
[limits]
turns = 10

[endpoint.local]
format = "anthropic"
base_url = "{}"
model = "m-local"
window = 100000

[endpoint.alt]
format = "anthropic"
base_url = "{}"
model = "m-alt"
window = 100000

[endpoint.remote]
format = "anthropic"
base_url = "https://api.example.invalid/v1"
model = "m-remote"
window = 100000
"#,
        srv_primary.base_url(),
        srv_alt.base_url()
    );
    env.write_user_config(&user_cfg)?;

    // `-e alt` and `--cwd <valid_dir>` route to the selected endpoint and project directory.
    let other_proj = TempDir::new()?;
    let other_str = other_proj.path().to_string_lossy().into_owned();
    let ok = env.run_kalita(&["-e", "alt", "--cwd", &other_str, "hi alt"], None, &[])?;
    assert_eq!(ok.status.code(), Some(0), "stderr: {}", stderr_str(&ok));
    assert_eq!(stdout_str(&ok), "alt endpoint\n");
    assert!(other_proj.path().join(".kalita/sessions").is_dir());
    let alt_reqs = srv_alt.finish();
    assert_eq!(alt_reqs.len(), 1);
    assert!(alt_reqs[0].raw_headers.starts_with("POST /v1/messages "));
    assert!(alt_reqs[0].body.contains("\"m-alt\""));
    assert_eq!(srv_primary.finish().len(), 0);

    // Unknown `--endpoint` -> exit 1.
    let unknown_ep = env.run_kalita(&["--endpoint", "missing", "hi"], None, &[])?;
    assert_eq!(unknown_ep.status.code(), Some(1));
    assert!(stderr_str(&unknown_ep).contains("not defined"));

    // Nonexistent `--cwd` and regular file `--cwd` -> exit 1.
    let missing_cwd = env.project.join("does_not_exist");
    let bad_cwd = env.run_kalita(&["--cwd", &missing_cwd.to_string_lossy(), "hi"], None, &[])?;
    assert_eq!(bad_cwd.status.code(), Some(1));
    let reg_file = env.project.join("plain.txt");
    fs::write(&reg_file, b"x")?;
    let file_cwd = env.run_kalita(&["--cwd", &reg_file.to_string_lossy(), "hi"], None, &[])?;
    assert_eq!(file_cwd.status.code(), Some(1));
    assert!(stderr_str(&file_cwd).contains("not a directory"));

    // Trusted project attempting local-to-remote endpoint switch -> exit 1.
    fs::create_dir_all(env.project.join(".kalita"))?;
    TrustStore::new(env.trust_store_path())?.record(&env.project)?;
    fs::write(config_path_for(&env.project), "endpoint = \"remote\"\n")?;
    let remote_err = env.run_kalita(&["hi"], None, &[])?;
    assert_eq!(remote_err.status.code(), Some(1));
    assert!(stderr_str(&remote_err).contains("remote endpoint"));

    // Trusted project attempting to raise turns cap -> exit 1.
    fs::write(config_path_for(&env.project), "[limits]\nturns = 999\n")?;
    let cap_err = env.run_kalita(&["hi"], None, &[])?;
    assert_eq!(cap_err.status.code(), Some(1));
    assert!(stderr_str(&cap_err).contains("raise limits.turns"));

    // `kalita clean --all` on a fresh project without `.kalita/` -> exit 0.
    let clean_dir = TempDir::new()?;
    let clean_str = clean_dir.path().to_string_lossy().into_owned();
    let clean_ok = env.run_kalita(&["clean", "--all", "--cwd", &clean_str], None, &[])?;
    assert_eq!(clean_ok.status.code(), Some(0));
    assert!(stderr_str(&clean_ok).contains("nothing to clean"));
    Ok(())
}

#[test]
fn resume_crashed_session_with_prompt_reports_crash_then_allows_followup()
-> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv = MockServer::start(vec![sse_anthropic_text("after recovery", "end_turn")])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url(), ""))?;
    seed_crashed_session(&env, "crashed_prompt")?;

    // First `--resume` with a prompt must still report crash (exit 4) without sending the prompt.
    let first = env.run_kalita(&["--resume", "crashed_prompt", "continue"], None, &[])?;
    assert_eq!(
        first.status.code(),
        Some(4),
        "stderr: {}",
        stderr_str(&first)
    );
    assert_eq!(stdout_str(&first), "");
    assert!(!env.project.join("must_not_rerun.txt").exists());

    // Explicit follow-up `--resume` now succeeds cleanly against the recovered Idle journal.
    let second = env.run_kalita(&["--resume", "crashed_prompt", "continue"], None, &[])?;
    assert_eq!(
        second.status.code(),
        Some(0),
        "stderr: {}",
        stderr_str(&second)
    );
    assert_eq!(stdout_str(&second), "after recovery\n");
    assert_eq!(srv.finish().len(), 1);
    Ok(())
}

#[test]
fn failed_fresh_trust_record_rolls_back_empty_kalita_dir() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv = MockServer::start(vec![])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url(), ""))?;

    // Point `XDG_STATE_HOME` to a regular file so `trust_store.record` fails even under UID 0.
    let state_blocker = env.xdg_state.join("not_a_dir");
    fs::write(&state_blocker, b"blocker")?;
    let state_str = state_blocker.to_string_lossy().into_owned();

    let out = env.run_kalita(&["hello"], None, &[("XDG_STATE_HOME", &state_str)])?;
    assert_eq!(out.status.code(), Some(1), "stderr: {}", stderr_str(&out));
    assert!(
        stderr_str(&out).contains("failed to record repository trust"),
        "stderr: {}",
        stderr_str(&out)
    );
    assert!(!env.project.join(".kalita").exists());
    assert_eq!(srv.finish().len(), 0);
    Ok(())
}
