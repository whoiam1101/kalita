/*!
 * End-to-end integration tests for zero-token episodic recording, secret
 * scrubbing/redaction (including `extra_secrets` in custom `node.id`),
 * git commits + file/produced anchors, `Stop::Limit`/denied/empty-`Stop::Fault`
 * handling, and locked-session `--resume` shim preservation.
 */
mod memory_support;

use kalita_host::{Journal, SessionLayout};
use kalita_memory::{AddNodeInput, EdgeKind, MemoryStore, NodeKind};
use memory_support::{
    MockResponse, MockServer, TestEnv, assert_clean_stderr, extract_tool_result,
    format_user_config, sse_anthropic_bash, sse_anthropic_text, stderr_str, stdout_str,
};
use std::{
    error::Error,
    fs,
    os::unix::fs::{MetadataExt, symlink},
    path::Path,
    process::Command,
};

fn git_cmd(repo: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let out = Command::new("git")
        .args(["-c", "commit.gpgsign=false"])
        .args(args)
        .current_dir(repo)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test User")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test User")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .env("GIT_TERMINAL_PROMPT", "0")
        .output()?;
    if !out.status.success() {
        return Err(format!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr)
        )
        .into());
    }
    Ok(())
}

#[test]
fn zero_token_episode_records_git_commit_and_file_anchors_and_redacts_key_env()
-> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    git_cmd(&env.project, &["init"])?;
    fs::write(env.project.join("README.md"), "init\n")?;
    git_cmd(&env.project, &["add", "README.md"])?;
    git_cmd(&env.project, &["commit", "-m", "initial commit"])?;

    let secret_val = "custom-host-token-987654321";
    let bash_script = format!(
        r#"set -e
printf 'SCRUB=%s\n' "${{KALITA_CUSTOM_KEY:-UNSET}}"
echo "pub fn feature() {{}}" > feature.rs
git add feature.rs
GIT_CONFIG_GLOBAL=/dev/null GIT_AUTHOR_NAME=Dev GIT_AUTHOR_EMAIL=d@e.com GIT_COMMITTER_NAME=Dev GIT_COMMITTER_EMAIL=d@e.com git -c commit.gpgsign=false commit -m "add feature"
kalita-mem add --kind decision --title "leak-check" --body "token={secret_val}"
kalita-mem search "leak-check"
"#
    );

    let srv = MockServer::start(vec![
        sse_anthropic_bash("toolu_git", &bash_script),
        sse_anthropic_text("committed feature", "end_turn"),
    ])?;
    let cfg = format!(
        r#"default_endpoint = "mock"
[endpoint.mock]
format = "anthropic"
base_url = "{}"
key_env = "KALITA_CUSTOM_KEY"
model = "claude-test"
window = 100000
"#,
        srv.base_url()
    );
    env.write_user_config(&cfg)?;

    let out = env.run_kalita(
        &["--session", "ep_s1", "implement feature"],
        &[("KALITA_CUSTOM_KEY", secret_val)],
    )?;
    assert_eq!(out.status.code(), Some(0), "stderr={}", stderr_str(&out));
    assert_eq!(stdout_str(&out), "committed feature\n");
    assert_clean_stderr(&stderr_str(&out));
    let reqs = srv.finish();
    assert_eq!(reqs.len(), 2);
    let tool_result = extract_tool_result(&reqs[1].body)?;
    assert!(tool_result.contains("SCRUB=UNSET"), "out: {tool_result}");
    assert!(!tool_result.contains(secret_val), "leaked: {tool_result}");
    assert!(tool_result.contains("[REDACTED]"), "out: {tool_result}");

    let shard_raw = fs::read_to_string(env.project.join(".kalita/memory/events/ep_s1.jsonl"))?;
    assert!(!shard_raw.contains(secret_val));
    assert!(shard_raw.contains("[REDACTED]"));

    let graph = MemoryStore::new(&env.project).load()?;
    assert!(
        graph
            .nodes()
            .values()
            .any(|n| n.kind == NodeKind::Episode && n.title.contains("implement feature"))
    );
    assert!(graph.nodes().values().any(|n| n.kind == NodeKind::Commit));
    assert!(
        graph
            .nodes()
            .values()
            .any(|n| n.kind == NodeKind::File && n.path.as_deref() == Some("feature.rs"))
    );
    assert!(graph.edges().iter().any(|e| e.kind == EdgeKind::ProducedIn));
    Ok(())
}

#[test]
fn non_done_limit_and_denied_turns_record_episodes_while_empty_fault_skips()
-> Result<(), Box<dyn Error>> {
    // 1. `Stop::Limit` after producing a node via `kalita-mem` still records an Episode + ProducedIn.
    let env_lim = TestEnv::new()?;
    let srv_lim = MockServer::start(vec![sse_anthropic_bash(
        "toolu_lim",
        "kalita-mem add --kind concept --title \"before-limit\" --body \"recorded\"",
    )])?;
    let cfg_lim = format!(
        r#"default_endpoint = "mock"
[limits]
turns = 1
[endpoint.mock]
format = "anthropic"
base_url = "{}"
model = "test-model"
window = 100000
"#,
        srv_lim.base_url()
    );
    env_lim.write_user_config(&cfg_lim)?;
    let out_lim = env_lim.run_kalita(&["--session", "lim_s1", "hit turn limit"], &[])?;
    assert_eq!(
        out_lim.status.code(),
        Some(3),
        "stderr={}",
        stderr_str(&out_lim)
    );
    let _ = srv_lim.finish();
    let g_lim = MemoryStore::new(&env_lim.project).load()?;
    assert!(
        g_lim
            .nodes()
            .values()
            .any(|n| n.kind == NodeKind::Episode && n.body.contains("status: limit"))
    );
    assert!(g_lim.edges().iter().any(|e| e.kind == EdgeKind::ProducedIn));

    // 2. `Stop::Done` with a denied command (`--mode manual` headless) still records its episode.
    let env_den = TestEnv::new()?;
    let srv_den = MockServer::start(vec![
        sse_anthropic_bash("toolu_den", "echo nope"),
        sse_anthropic_text("denied", "end_turn"),
    ])?;
    env_den.write_user_config(&format_user_config("anthropic", srv_den.base_url()))?;
    let out_den = env_den.run_kalita(
        &["--mode", "manual", "--session", "den_s1", "try manual cmd"],
        &[],
    )?;
    assert_eq!(
        out_den.status.code(),
        Some(2),
        "stderr={}",
        stderr_str(&out_den)
    );
    let _ = srv_den.finish();
    let g_den = MemoryStore::new(&env_den.project).load()?;
    assert!(
        g_den
            .nodes()
            .values()
            .any(|n| n.kind == NodeKind::Episode && n.title.contains("try manual cmd"))
    );

    // 3. Turn 1 empty `Stop::Fault` (provider 400 with zero work) does NOT create `.kalita/memory/`.
    let env_flt = TestEnv::new()?;
    let srv_flt = MockServer::start(vec![MockResponse {
        status: 400,
        content_type: "application/json",
        body: r#"{"error":{"type":"invalid_request_error","message":"bad request"}}"#.to_owned(),
    }])?;
    env_flt.write_user_config(&format_user_config("anthropic", srv_flt.base_url()))?;
    let out_flt = env_flt.run_kalita(&["--session", "flt_s1", "trigger fault"], &[])?;
    assert_eq!(
        out_flt.status.code(),
        Some(1),
        "stderr={}",
        stderr_str(&out_flt)
    );
    let _ = srv_flt.finish();
    assert!(!env_flt.project.join(".kalita/memory").exists());
    Ok(())
}

#[test]
fn graph_exports_redact_extra_secret_in_custom_node_id() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let secret = "custom-id\"sec[77]val";
    env.write_user_config(
        r#"default_endpoint = "local"
[endpoint.local]
format = "anthropic"
base_url = "http://127.0.0.1:9/v1"
key_env = "KALITA_ID_SECRET"
model = "test"
window = 100000
"#,
    )?;

    let init = env.run_kalita(
        &[
            "mem",
            "add",
            "--kind",
            "decision",
            "--title",
            "seed-node",
            "--body",
            "ok",
        ],
        &[],
    )?;
    assert_eq!(init.status.code(), Some(0), "stderr={}", stderr_str(&init));

    let custom_id = format!("dec-{secret}-x");
    MemoryStore::new(&env.project).add_node(
        "foreign.jsonl",
        AddNodeInput {
            id: Some(custom_id),
            kind: NodeKind::Decision,
            title: format!("title-{secret}"),
            body: format!("body-{secret}"),
            tags: Vec::new(),
            path: None,
            commit_sha: None,
            anchors: Vec::new(),
            edges: Vec::new(),
            now_ms: 200,
        },
        &[],
    )?;

    let env_pair = [("KALITA_ID_SECRET", secret)];
    for fmt in ["json", "dot", "mermaid"] {
        let out = env.run_kalita(&["mem", "graph", "--format", fmt], &env_pair)?;
        assert_eq!(
            out.status.code(),
            Some(0),
            "fmt={fmt} stderr={}",
            stderr_str(&out)
        );
        let text = stdout_str(&out);
        assert!(!text.contains(secret), "raw secret leaked in {fmt}: {text}");
        assert!(
            !text.contains("custom-id"),
            "escaped secret fragment leaked in {fmt}: {text}"
        );
        if fmt == "json" {
            let parsed: serde_json::Value = serde_json::from_str(&text)?;
            assert!(
                parsed["nodes"]
                    .as_array()
                    .is_some_and(|arr| arr.iter().any(|n| n["id"] == "dec-[REDACTED]-x")),
                "expected redacted custom node.id in json: {text}"
            );
        } else if fmt == "dot" {
            assert!(
                text.contains("\"dec-[REDACTED]-x\""),
                "expected redacted custom node.id in dot: {text}"
            );
        } else {
            assert!(
                text.contains("title-#91;REDACTED#93;"),
                "expected redacted label in mermaid: {text}"
            );
        }
    }
    Ok(())
}

#[test]
fn resume_locked_session_does_not_overwrite_live_kalita_mem_shim() -> Result<(), Box<dyn Error>> {
    let env = TestEnv::new()?;
    let srv = MockServer::start(vec![sse_anthropic_text("turn 1 ok", "end_turn")])?;
    env.write_user_config(&format_user_config("anthropic", srv.base_url()))?;

    let r1 = env.run_kalita(&["--session", "lock_s1", "hello"], &[])?;
    assert_eq!(r1.status.code(), Some(0), "stderr={}", stderr_str(&r1));
    let _ = srv.finish();

    let layout = SessionLayout::prepare(&env.project, "lock_s1")?;
    let shim = layout.home_dir().join(".local/bin/kalita-mem");
    assert!(fs::symlink_metadata(&shim)?.file_type().is_symlink());

    // Replace with a sentinel symlink and hold `session.lock` exclusively via `Journal::open`.
    fs::remove_file(&shim)?;
    let sentinel_target = Path::new("/sentinel/live-kalita-mem");
    symlink(sentinel_target, &shim)?;
    let before = fs::symlink_metadata(&shim)?;
    let _held_lock = Journal::open(&layout)?;

    // Resuming the actively locked session must fail and leave the live shim untouched.
    let r2 = env.run_kalita(&["--resume", "lock_s1", "second turn"], &[])?;
    assert_ne!(r2.status.code(), Some(0));
    let err_text = stderr_str(&r2);
    assert!(
        err_text.contains("locked") || err_text.contains("already"),
        "expected session lock error, got: {err_text}"
    );

    let after = fs::symlink_metadata(&shim)?;
    assert_eq!((before.dev(), before.ino()), (after.dev(), after.ino()));
    assert_eq!(fs::read_link(&shim)?, sentinel_target);
    Ok(())
}
