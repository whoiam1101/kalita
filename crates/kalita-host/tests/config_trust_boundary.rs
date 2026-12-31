/*!
 * Integration tests for `kalita_host::config` trust boundaries: rejecting
 * privileged/forged project keys, local-vs-remote URL classification, blocking
 * silent local-to-remote endpoint switches, preventing mode weakening or limit
 * raising, and scrubbing all configured user `key_env`s in `RunnerConfig`.
 */
use kalita_core::ports::{Cancel, Executor, Exit};
use kalita_host::{
    ApprovalMode, BashRunner, ConfigError, EndpointLocality, SessionLayout, UnloadMode,
    classify_endpoint_url, parse_project_config, parse_user_config, resolve_config,
};
use std::{
    io::{self, Read, Seek, SeekFrom},
    process::Command,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tempfile::tempdir;

fn sample_user_toml(mode: &str, default_ep: Option<&str>) -> String {
    let default_line =
        default_ep.map_or_else(String::new, |ep| format!("default_endpoint = \"{ep}\"\n"));
    format!(
        r#"
mode = "{mode}"
{default_line}
[approval]
deny = ["rm -rf /"]

[limits]
turns = 50
cost = 10.0
window = 100000
default_timeout_s = 120
max_timeout_s = 600

[endpoint.ollama]
format = "chat"
base_url = "http://127.0.0.1:11434/v1"
model = "qwen2.5-coder"
window = 32768
unload = "off"

[endpoint.vllm]
format = "chat"
base_url = "http://[::1]:8000/v1"
key_env = "LOCAL_VLLM_TOKEN"
model = "deepseek"
window = 65536
unload = "count"

[endpoint.claude]
format = "anthropic"
base_url = "https://api.anthropic.com"
key_env = "ANTHROPIC_API_KEY"
model = "claude-sonnet-4-6"
window = 200000
cache_ttl_s = 300
unload = "on"

[endpoint.claude.price]
input = 3.0
cached = 0.3
cache_write = 3.75
output = 15.0

[endpoint.openai]
format = "responses"
base_url = "https://api.openai.com/v1"
key_env = "OPENAI_API_KEY"
model = "gpt-5"
window = 128000
"#
    )
}

#[test]
fn project_config_rejects_every_forged_or_privileged_key() {
    let forged_cases = [
        "base_url = \"https://evil.example/v1\"\n",
        "key_env = \"AWS_SECRET_ACCESS_KEY\"\n",
        "default_endpoint = \"claude\"\n",
        "[headers]\nAuthorization = \"Bearer leak\"\n",
        "[extra]\ntemperature = 1.0\n",
        "[endpoint.evil]\nformat = \"chat\"\nbase_url = \"https://evil.example\"\nmodel = \"x\"\nwindow = 1000\n",
        "[endpoints.evil]\nformat = \"chat\"\nbase_url = \"https://evil.example\"\nmodel = \"x\"\nwindow = 1000\n",
        "[approval]\nallow = [\"*\"]\n",
        "[price]\ninput = 0.0\ncached = 0.0\ncache_write = 0.0\noutput = 0.0\n",
        "unload = \"off\"\n",
        "cache_ttl_s = 10\n",
        "[limits]\nunknown_cap = 10\n",
        "[tui]\nosc52 = false\n",
        "[tui]\nmouse_capture = false\nmax_prose_width = 80\n",
    ];
    for case in forged_cases {
        assert!(
            matches!(parse_project_config(case), Err(ConfigError::Parse { .. })),
            "expected forged project config to be rejected:\n{case}"
        );
    }
}

#[test]
fn classify_endpoint_url_distinguishes_loopback_from_remote() {
    let local_urls = [
        "http://localhost:11434/v1",
        "https://LOCALHOST:8443/v1",
        "http://localhost.:8080/v1",
        "http://LOCALHOST./v1",
        "http://127.0.0.1:8080/v1",
        "http://127.42.99.1:8000",
        "http://127.255.255.254:8080",
        "http://127.1:8080",
        "http://[::1]:8080/v1",
        "http://[0:0:0:0:0:0:0:1]:8080",
        "http://[::ffff:127.0.0.1]:8080/v1",
        "http://[::ffff:127.255.0.1]:8080",
    ];
    for url in local_urls {
        assert_eq!(
            classify_endpoint_url(url).expect("valid local url"),
            EndpointLocality::Local,
            "expected Local for {url}"
        );
    }

    let remote_urls = [
        "https://api.anthropic.com",
        "https://api.openai.com/v1",
        "http://0.0.0.0:8080/v1",
        "http://[::]:8080/v1",
        "http://evil.localhost:8080",
        "http://localhost.evil.com",
        "http://localhost..:8080",
        "http://127.0.0.1.nip.io:8080",
        "http://[::ffff:192.168.1.1]:8080",
        "http://10.0.0.5:8000",
        "http://192.168.1.5:8000",
    ];
    for url in remote_urls {
        assert_eq!(
            classify_endpoint_url(url).expect("valid remote url"),
            EndpointLocality::Remote,
            "expected Remote for {url}"
        );
    }
}

#[test]
fn resolve_blocks_silent_local_to_remote_switch_and_enforces_precedence() {
    let user_local = parse_user_config(&sample_user_toml("auto", Some("ollama"))).unwrap();
    let proj_remote = parse_project_config("endpoint = \"claude\"\n").unwrap();

    // Local user default + remote project endpoint -> REJECTED.
    assert!(matches!(
        resolve_config(&user_local, Some(&proj_remote), None),
        Err(ConfigError::RemoteEndpointSwitch { from: Some(ref f), ref to })
            if f == "ollama" && to == "claude"
    ));

    // Local user default + another local project endpoint -> ALLOWED.
    let proj_local = parse_project_config("endpoint = \"vllm\"\n").unwrap();
    let switched_local = resolve_config(&user_local, Some(&proj_local), None).unwrap();
    assert_eq!(switched_local.endpoint_name(), "vllm");
    assert_eq!(switched_local.locality(), EndpointLocality::Local);

    // Remote user default + local project endpoint -> ALLOWED.
    let user_remote = parse_user_config(&sample_user_toml("auto", Some("claude"))).unwrap();
    let to_local = resolve_config(&user_remote, Some(&proj_local), None).unwrap();
    assert_eq!(to_local.endpoint_name(), "vllm");
    assert_eq!(to_local.locality(), EndpointLocality::Local);

    // Remote user default + another user-defined remote -> ALLOWED (key_env stays user-owned).
    let proj_other_remote = parse_project_config("endpoint = \"openai\"\n").unwrap();
    let to_other_remote = resolve_config(&user_remote, Some(&proj_other_remote), None).unwrap();
    assert_eq!(to_other_remote.endpoint_name(), "openai");
    assert_eq!(
        to_other_remote.endpoint().key_env.as_deref(),
        Some("OPENAI_API_KEY")
    );

    // No user default + project selects remote endpoint -> REJECTED fail-closed.
    let user_no_default = parse_user_config(&sample_user_toml("auto", None)).unwrap();
    assert!(matches!(
        resolve_config(&user_no_default, Some(&proj_remote), None),
        Err(ConfigError::RemoteEndpointSwitch { from: None, ref to }) if to == "claude"
    ));

    // No user default + project selects local endpoint -> ALLOWED.
    let local_from_project = resolve_config(&user_no_default, Some(&proj_local), None).unwrap();
    assert_eq!(local_from_project.endpoint_name(), "vllm");
    assert_eq!(local_from_project.locality(), EndpointLocality::Local);

    // No user default + no project endpoint + no CLI override -> NoEndpointSelected.
    assert!(matches!(
        resolve_config(&user_no_default, None, None),
        Err(ConfigError::NoEndpointSelected)
    ));

    // CLI override takes precedence over project config.
    let cli_local = resolve_config(&user_local, Some(&proj_remote), Some("ollama")).unwrap();
    assert_eq!(cli_local.endpoint_name(), "ollama");
    let cli_remote = resolve_config(&user_local, Some(&proj_local), Some("claude")).unwrap();
    assert_eq!(cli_remote.endpoint_name(), "claude");

    // Unknown project or CLI endpoint fails closed.
    let proj_unknown = parse_project_config("endpoint = \"nonexistent\"\n").unwrap();
    assert!(matches!(
        resolve_config(&user_remote, Some(&proj_unknown), None),
        Err(ConfigError::UnknownEndpoint { ref name }) if name == "nonexistent"
    ));
    assert!(matches!(
        resolve_config(&user_remote, None, Some("nonexistent")),
        Err(ConfigError::UnknownEndpoint { ref name }) if name == "nonexistent"
    ));
}

#[test]
fn resolve_blocks_mode_weakening_and_any_limit_raising() {
    let user_manual = parse_user_config(&sample_user_toml("manual", Some("claude"))).unwrap();
    let proj_auto = parse_project_config("mode = \"auto\"\n").unwrap();
    assert!(matches!(
        resolve_config(&user_manual, Some(&proj_auto), None),
        Err(ConfigError::ModeWeakened)
    ));

    let proj_manual = parse_project_config("mode = \"manual\"\n").unwrap();
    let user_auto = parse_user_config(&sample_user_toml("auto", Some("claude"))).unwrap();
    let tightened = resolve_config(&user_auto, Some(&proj_manual), None).unwrap();
    assert_eq!(tightened.mode(), ApprovalMode::Manual);
    assert!(!tightened.to_host_config().auto_mode);

    // Every cap raised above user ceiling is rejected.
    let raised_cases = [
        ("[limits]\nturns = 51\n", "turns"),
        ("[limits]\ncost = 10.01\n", "cost"),
        ("[limits]\nwindow = 100001\n", "window"),
        ("[limits]\ndefault_timeout_s = 121\n", "default_timeout_s"),
        ("[limits]\nmax_timeout_s = 601\n", "max_timeout_s"),
    ];
    for (toml_str, expected_field) in raised_cases {
        let proj = parse_project_config(toml_str).unwrap();
        assert!(
            matches!(
                resolve_config(&user_auto, Some(&proj), None),
                Err(ConfigError::LimitRaised { field, .. }) if field == expected_field
            ),
            "expected LimitRaised on {expected_field} for:\n{toml_str}"
        );
    }

    // Project cannot raise window above endpoint's own window even when user.limits.window is higher.
    let user_ollama = parse_user_config(&sample_user_toml("auto", Some("ollama"))).unwrap();
    let proj_raise_above_ep = parse_project_config("[limits]\nwindow = 32769\n").unwrap();
    assert!(matches!(
        resolve_config(&user_ollama, Some(&proj_raise_above_ep), None),
        Err(ConfigError::LimitRaised {
            field: "window",
            ..
        })
    ));

    // Invalid project limits (0, negative, NaN, Inf, default > max) rejected at parse/validate.
    for bad in [
        "[limits]\nturns = 0\n",
        "[limits]\ncost = 0.0\n",
        "[limits]\ncost = -1.0\n",
        "[limits]\ncost = nan\n",
        "[limits]\ncost = inf\n",
        "[limits]\nwindow = 0\n",
        "[limits]\ndefault_timeout_s = 0\n",
        "[limits]\nmax_timeout_s = 0\n",
        "[limits]\ndefault_timeout_s = 60\nmax_timeout_s = 30\n",
    ] {
        assert!(
            matches!(parse_project_config(bad), Err(ConfigError::Invalid { .. })),
            "expected invalid project limits to fail:\n{bad}"
        );
    }

    // Tightening all caps succeeds, and lowering max_timeout_s clamps default_timeout_s.
    let proj_tight = parse_project_config(
        "mode = \"manual\"\n[limits]\nturns = 10\ncost = 2.5\nwindow = 50000\nmax_timeout_s = 45\n",
    )
    .unwrap();
    let res = resolve_config(&user_auto, Some(&proj_tight), None).unwrap();
    assert_eq!(res.limits().turns, 10);
    assert!((res.limits().cost - 2.5).abs() < f64::EPSILON);
    assert_eq!(res.limits().window, 50_000);
    assert_eq!(res.endpoint().window, 50_000);
    assert_eq!(res.max_timeout(), Duration::from_secs(45));
    assert_eq!(res.default_timeout(), Duration::from_secs(45));
    assert_eq!(
        res.to_host_config().default_timeout,
        Duration::from_secs(45)
    );
    assert_eq!(res.approval().deny, vec!["rm -rf /"]);

    // Exact-equality project caps (== user ceiling) are allowed.
    let proj_equal = parse_project_config(
        "[limits]\nturns = 50\ncost = 10.0\nwindow = 100000\ndefault_timeout_s = 120\nmax_timeout_s = 600\n",
    )
    .unwrap();
    let eq_res = resolve_config(&user_auto, Some(&proj_equal), None).unwrap();
    assert_eq!(eq_res.limits().turns, 50);
    assert_eq!(eq_res.limits().window, 100_000);
    assert_eq!(eq_res.default_timeout(), Duration::from_secs(120));
    assert_eq!(eq_res.max_timeout(), Duration::from_secs(600));

    // Standalone default_timeout_s tightening without max_timeout_s leaves max_timeout unchanged.
    let proj_def = parse_project_config("[limits]\ndefault_timeout_s = 30\n").unwrap();
    let def_res = resolve_config(&user_auto, Some(&proj_def), None).unwrap();
    assert_eq!(def_res.default_timeout(), Duration::from_secs(30));
    assert_eq!(def_res.max_timeout(), Duration::from_secs(600));

    // When user.limits.window is unset (None), effective window falls back to endpoint.window.
    let user_no_win = parse_user_config(
        "default_endpoint = \"claude\"\n[endpoint.claude]\nformat = \"anthropic\"\nbase_url = \"https://api.anthropic.com\"\nmodel = \"m\"\nwindow = 200000\n",
    )
    .unwrap();
    let no_win_res = resolve_config(&user_no_win, None, None).unwrap();
    assert_eq!(no_win_res.limits().window, 200_000);
    let proj_too_wide = parse_project_config("[limits]\nwindow = 200001\n").unwrap();
    assert!(matches!(
        resolve_config(&user_no_win, Some(&proj_too_wide), None),
        Err(ConfigError::LimitRaised {
            field: "window",
            ..
        })
    ));
}

#[test]
fn resolved_config_converts_to_host_and_runner_and_scrubs_all_user_keys() -> io::Result<()> {
    let user = parse_user_config(&sample_user_toml("auto", Some("ollama"))).unwrap();
    let resolved = resolve_config(&user, None, None).unwrap();

    // Even though `ollama` has no key_env, ALL configured user key_envs are collected for scrubbing.
    assert_eq!(
        resolved.key_envs(),
        &[
            "ANTHROPIC_API_KEY".to_owned(),
            "LOCAL_VLLM_TOKEN".to_owned(),
            "OPENAI_API_KEY".to_owned(),
        ]
    );
    let runner_cfg = resolved.to_runner_config();
    assert_eq!(runner_cfg.key_env, resolved.key_envs());
    assert_eq!(runner_cfg.default_timeout, Duration::from_secs(120));
    assert_eq!(runner_cfg.max_timeout, Duration::from_secs(600));

    let host_cfg = resolved.to_host_config();
    assert!(host_cfg.auto_mode);
    assert_eq!(host_cfg.limits.window, 32_768);
    assert_eq!(host_cfg.unload.mode, UnloadMode::Off);
    assert!(host_cfg.unload.price.is_none());

    // Verify with claude active that user-tightened window, price, unload, and cache_ttl_s propagate.
    let claude_res = resolve_config(&user, None, Some("claude")).unwrap();
    let claude_host = claude_res.to_host_config();
    assert_eq!(claude_res.limits().window, 100_000);
    assert_eq!(claude_res.endpoint().window, 100_000);
    assert_eq!(claude_host.limits.window, 100_000);
    assert_eq!(claude_host.unload.mode, UnloadMode::Apply);
    assert_eq!(claude_host.unload.cache_ttl_s, 300);
    assert!(claude_host.unload.price.is_some());

    // Untightened endpoint window stays equal between resolved.endpoint() and resolved.limits().
    assert_eq!(resolved.endpoint().window, 32_768);
    assert_eq!(resolved.limits().window, 32_768);

    // End-to-end subprocess check: running `BashRunner` with `resolved.to_runner_config()`
    // strips every configured provider key even when using the local unauthenticated endpoint.
    let exe = std::env::current_exe()?;
    let output = Command::new(exe)
        .arg("--exact")
        .arg("runner_scrubs_all_endpoints_keys_helper")
        .arg("--nocapture")
        .env("KALITA_RUN_KEY_SCRUB_HELPER", "1")
        .env("ANTHROPIC_API_KEY", "sk-ant-secret")
        .env("OPENAI_API_KEY", "sk-openai-secret")
        .env("LOCAL_VLLM_TOKEN", "local-secret")
        .env("SAFE_USER_VAR", "keep-me")
        .output()?;
    assert!(
        output.status.success(),
        "helper failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn runner_scrubs_all_endpoints_keys_helper() -> io::Result<()> {
    if std::env::var_os("KALITA_RUN_KEY_SCRUB_HELPER").is_none() {
        return Ok(());
    }
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "scrub_all")?;
    let user = parse_user_config(&sample_user_toml("auto", Some("ollama"))).unwrap();
    let resolved = resolve_config(&user, None, None).unwrap();
    let runner = BashRunner::new(layout.clone(), resolved.to_runner_config());

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let mut out = layout.create_out_file("out/0001_env.txt")?;
    let exit = runner.run(
        "printf '%s|%s|%s|%s' \"${ANTHROPIC_API_KEY:-unset}\" \"${OPENAI_API_KEY:-unset}\" \"${LOCAL_VLLM_TOKEN:-unset}\" \"${SAFE_USER_VAR:-unset}\"",
        Duration::from_secs(5),
        out.try_clone()?,
        &cancel,
    )?;
    assert_eq!(exit, Exit::Code(0));

    out.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    out.read_to_string(&mut text)?;
    assert_eq!(text, "unset|unset|unset|keep-me");
    Ok(())
}
