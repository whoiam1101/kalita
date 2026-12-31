/*!
 * Isolated `TestEnv` harness, JSON error and bash SSE fixtures, and crashed
 * session seeding for end-to-end headless `kalita` CLI integration tests;
 * shares the loopback HTTP/SSE `MockServer` from `tui_pty_support/mock.rs`.
 */
#[path = "../tui_pty_support/mock.rs"]
mod mock;

pub use mock::{MockResponse, MockServer, sse_anthropic_text};

use kalita_core::{Call, Finish, Record, Reply, Session, Usage, VERSION};
use kalita_host::{Journal, SessionLayout, TrustStore};
use kalita_provider::{AnthropicFormat, DEFAULT_SYSTEM_PROMPT, Format, bash_tool_schema};
use std::{
    error::Error,
    fs,
    io::Write,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

impl MockResponse {
    pub fn json_error(status: u16, body: &str) -> Self {
        Self {
            status,
            content_type: "application/json".to_owned(),
            body: body.to_owned(),
        }
    }
}

/// Isolated temporary filesystem environment for running the compiled `kalita` binary.
pub struct TestEnv {
    _root: TempDir,
    pub project: PathBuf,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_state: PathBuf,
}

impl TestEnv {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new()?;
        let base = fs::canonicalize(root.path())?;
        let project = base.join("project");
        let home = base.join("home");
        let xdg_config = base.join("xdg_config");
        let xdg_state = base.join("xdg_state");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&home)?;
        fs::create_dir_all(xdg_config.join("kalita"))?;
        fs::create_dir_all(&xdg_state)?;
        Ok(Self {
            _root: root,
            project,
            home,
            xdg_config,
            xdg_state,
        })
    }

    pub fn write_user_config(&self, toml: &str) -> Result<(), Box<dyn Error>> {
        fs::write(self.xdg_config.join("kalita").join("config.toml"), toml)?;
        Ok(())
    }

    pub fn trust_store_path(&self) -> PathBuf {
        self.xdg_state.join("kalita").join("trusted_repos.toml")
    }

    pub fn run_kalita(
        &self,
        args: &[&str],
        stdin_data: Option<&str>,
        extra_env: &[(&str, &str)],
    ) -> Result<Output, Box<dyn Error>> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kalita"));
        cmd.args(args)
            .current_dir(&self.project)
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        let mut child = cmd.spawn()?;
        if let Some(mut stdin) = child.stdin.take() {
            if let Some(data) = stdin_data {
                stdin.write_all(data.as_bytes())?;
            }
            drop(stdin);
        }
        Ok(child.wait_with_output()?)
    }
}

pub fn sse_anthropic_bash(id: &str, command: &str) -> MockResponse {
    let input_json = serde_json::json!({ "command": command }).to_string();
    let start = serde_json::json!({
        "type": "content_block_start",
        "index": 0,
        "content_block": { "type": "tool_use", "id": id, "name": "bash", "input": {} }
    })
    .to_string();
    let delta = serde_json::json!({
        "type": "content_block_delta",
        "index": 0,
        "delta": { "type": "input_json_delta", "partial_json": input_json }
    })
    .to_string();
    MockResponse::sse(&[
        (
            "message_start",
            r#"{"type":"message_start","message":{"usage":{"input_tokens":40,"output_tokens":1}}}"#,
        ),
        ("content_block_start", &start),
        ("content_block_delta", &delta),
        (
            "message_delta",
            r#"{"type":"message_delta","delta":{"stop_reason":"tool_use"},"usage":{"output_tokens":15}}"#,
        ),
        ("message_stop", r#"{"type":"message_stop"}"#),
    ])
}

pub fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

pub fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

pub fn format_user_config(format: &str, base_url: &str, extra: &str) -> String {
    format!(
        r#"default_endpoint = "mock"
{extra}
[endpoint.mock]
format = "{format}"
base_url = "{base_url}"
model = "test-model"
window = 100000
"#
    )
}

pub fn assert_clean_stderr(stderr: &str) {
    assert!(
        !stderr.contains('\x1b'),
        "raw ESC leaked to stderr: {stderr:?}"
    );
    assert!(
        !stderr.contains('\u{202e}'),
        "raw BiDi leaked to stderr: {stderr:?}"
    );
}

pub fn config_path_for(project: &Path) -> PathBuf {
    project.join(".kalita").join("config.toml")
}

pub fn seed_crashed_session(env: &TestEnv, session_id: &str) -> Result<(), Box<dyn Error>> {
    let layout = SessionLayout::prepare(&env.project, session_id)?;
    TrustStore::new(env.trust_store_path())?.record(&env.project)?;
    let mut journal = Journal::open(&layout)?.journal;
    let fmt = AnthropicFormat;
    let session = Session {
        version: VERSION,
        format: "anthropic".to_owned(),
        model: "test-model".to_owned(),
        root: env.project.to_string_lossy().into_owned(),
        system: DEFAULT_SYSTEM_PROMPT.to_owned(),
        tool: bash_tool_schema(),
        parent: None,
    };
    let call = Call {
        id: "toolu_crash".to_owned(),
        command: Ok("touch must_not_rerun.txt".to_owned()),
        timeout_s: None,
        label: Some("crash".to_owned()),
    };
    let reply = Reply {
        items: vec![serde_json::json!({
            "role": "assistant",
            "content": [{
                "type": "tool_use",
                "id": "toolu_crash",
                "name": "bash",
                "input": { "command": "touch must_not_rerun.txt" }
            }]
        })],
        text: String::new(),
        calls: vec![call],
        finish: Finish::Complete,
        usage: Usage::default(),
    };
    journal.append(&[
        Record::Open(session),
        Record::User {
            text: "start".to_owned(),
            item: fmt.user("start"),
            human: true,
            at: 1_000,
        },
        Record::Ask {
            ticket: 0,
            meter: None,
        },
        Record::Reply(reply),
        Record::Begin {
            ticket: 1,
            out: "out/0001_crash.txt".to_owned(),
        },
    ])?;
    Ok(())
}
