/*!
 * Integration tests for `kalita_host::config` path resolution, TOML schema
 * parsing, semantic validation, and FD-hardened file loading (symlinks,
 * FIFOs, directories, oversized files, and invalid UTF-8).
 */
use kalita_core::Price;
use kalita_host::{
    ApprovalMode, ConfigError, FormatKind, MAX_CONFIG_BYTES, UnloadMode, load_project_config,
    load_user_config, parse_project_config, parse_user_config, project_config_path,
    user_config_path_from,
};
use std::{
    ffi::OsStr,
    fs, io,
    os::unix::fs::symlink,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::tempdir;

fn mkfifo(path: &Path) -> io::Result<()> {
    let status = Command::new("mkfifo").arg(path).status()?;
    assert!(status.success(), "mkfifo failed for {}", path.display());
    Ok(())
}

#[test]
fn user_and_project_config_paths_follow_xdg_rules() {
    let xdg = user_config_path_from(Some(OsStr::new("/xdg/cfg")), Some(OsStr::new("/home/u")))
        .expect("xdg path");
    assert_eq!(xdg, PathBuf::from("/xdg/cfg/kalita/config.toml"));

    // Empty or relative XDG_CONFIG_HOME falls back to $HOME/.config.
    let empty_xdg = user_config_path_from(Some(OsStr::new("")), Some(OsStr::new("/home/u")))
        .expect("fallback on empty xdg");
    assert_eq!(
        empty_xdg,
        PathBuf::from("/home/u/.config/kalita/config.toml")
    );

    let rel_xdg = user_config_path_from(Some(OsStr::new("rel/cfg")), Some(OsStr::new("/home/u")))
        .expect("fallback on relative xdg");
    assert_eq!(rel_xdg, PathBuf::from("/home/u/.config/kalita/config.toml"));

    // Missing or relative HOME without valid XDG fails closed.
    assert!(matches!(
        user_config_path_from(None, None),
        Err(ConfigError::MissingHomeDir)
    ));
    assert!(matches!(
        user_config_path_from(Some(OsStr::new("rel")), Some(OsStr::new("also_rel"))),
        Err(ConfigError::MissingHomeDir)
    ));

    assert_eq!(
        project_config_path("/repo/demo"),
        PathBuf::from("/repo/demo/.kalita/config.toml")
    );
}

#[test]
fn parse_full_user_config_with_all_formats_headers_extra_price_and_unload() {
    let raw = r#"
mode = "manual"
default_endpoint = "claude"

[approval]
allow = ["cargo test*"]
ask = ["git push*"]
deny = ["rm -rf /"]

[limits]
turns = 40
cost = 12.5
window = 150000
default_timeout_s = 90
max_timeout_s = 300

[endpoint.claude]
format = "anthropic"
base_url = "https://api.anthropic.com"
key_env = "ANTHROPIC_API_KEY"
model = "claude-sonnet-4-6"
window = 200000
cache_ttl_s = 600
unload = "on"

[endpoint.claude.headers]
anthropic-beta = "prompt-caching-2024-07-31"
X-Custom-Tag = "kalita\t1"

[endpoint.claude.extra]
temperature = 0.2
max_tokens = 8192
stream_options = { include_usage = true }
stop_sequences = ["END"]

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
unload = "off"

[endpoint.ollama]
format = "chat"
base_url = "http://127.0.0.1:11434/v1"
key_env = ""
model = "qwen2.5-coder:32b"
window = 32768
unload = "count"
"#;

    let cfg = parse_user_config(raw).expect("valid user config");
    assert_eq!(cfg.mode, ApprovalMode::Manual);
    assert_eq!(cfg.default_endpoint.as_deref(), Some("claude"));
    assert_eq!(cfg.approval.allow, vec!["cargo test*"]);
    assert_eq!(cfg.approval.ask, vec!["git push*"]);
    assert_eq!(cfg.approval.deny, vec!["rm -rf /"]);
    assert_eq!(cfg.limits.turns, 40);
    assert!((cfg.limits.cost - 12.5).abs() < f64::EPSILON);
    assert_eq!(cfg.limits.window, Some(150_000));
    assert_eq!(cfg.limits.default_timeout_s, 90);
    assert_eq!(cfg.limits.max_timeout_s, 300);

    let claude = &cfg.endpoint["claude"];
    assert_eq!(claude.format, FormatKind::Anthropic);
    assert_eq!(claude.key_env.as_deref(), Some("ANTHROPIC_API_KEY"));
    assert_eq!(claude.cache_ttl_s, 600);
    assert_eq!(claude.unload, UnloadMode::Apply);
    assert_eq!(
        claude.headers.get("anthropic-beta").map(String::as_str),
        Some("prompt-caching-2024-07-31")
    );
    assert_eq!(claude.extra["max_tokens"], serde_json::json!(8192));
    assert_eq!(
        claude.extra["stream_options"],
        serde_json::json!({"include_usage": true})
    );
    let price = Price::from(claude.price.expect("price"));
    assert!((price.input - 3.0).abs() < f64::EPSILON);
    assert!((price.cached - 0.3).abs() < f64::EPSILON);
    assert!((price.cache_write - 3.75).abs() < f64::EPSILON);
    assert!((price.output - 15.0).abs() < f64::EPSILON);

    assert_eq!(cfg.endpoint["openai"].format, FormatKind::Responses);
    assert_eq!(cfg.endpoint["openai"].unload, UnloadMode::Off);

    // Explicit `key_env = ""` normalizes to `None` for unauthenticated local servers.
    let ollama = &cfg.endpoint["ollama"];
    assert_eq!(ollama.format, FormatKind::Chat);
    assert_eq!(ollama.key_env, None);
    assert_eq!(ollama.effective_key_env(), None);
    assert_eq!(ollama.unload, UnloadMode::Count);
}

#[test]
fn parse_user_config_rejects_unknown_fields_and_invalid_values() {
    let base_ep = r#"
[endpoint.ep]
format = "chat"
base_url = "https://api.example.com/v1"
model = "m"
window = 8192
"#;

    // Unknown top-level and nested keys fail closed.
    assert!(matches!(
        parse_user_config("unknown_key = true\n"),
        Err(ConfigError::Parse { .. })
    ));
    assert!(matches!(
        parse_user_config(&format!("{base_ep}forged = 1\n")),
        Err(ConfigError::Parse { .. })
    ));
    assert!(matches!(
        parse_user_config(&format!("{base_ep}unload = \"always\"\n")),
        Err(ConfigError::Parse { .. })
    ));

    // Invalid base URLs (scheme, userinfo, control chars, whitespace, fragment, missing host).
    for bad_url in [
        "ftp://localhost:8080",
        "file:///etc/passwd",
        "https://user:pass@api.example.com/v1",
        "https://token@api.example.com/v1",
        "https://@api.example.com/v1",
        "https://:pass@api.example.com/v1",
        "http://",
        "not-a-url",
        " https://api.example.com/v1",
        "https://api.example.com/v1 ",
        "https://api.example.com/v1\r\nX: 1",
        "https://api.example.com/v1#frag",
    ] {
        let doc = format!(
            "[endpoint.ep]\nformat = \"chat\"\nbase_url = {bad_url:?}\nmodel = \"m\"\nwindow = 1000\n"
        );
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected invalid base_url {bad_url:?} to fail"
        );
    }

    // Invalid key_env identifiers (including TOML-escaped NUL byte).
    for bad_env_toml in [
        "\"FOO=BAR\"",
        "\"FOO\\u0000BAR\"",
        "\"123BAD\"",
        "\"BAD NAME\"",
        "\" \"",
        "\"A-B\"",
    ] {
        let doc = format!("{base_ep}key_env = {bad_env_toml}\n");
        assert!(
            matches!(parse_user_config(&doc), Err(ConfigError::Invalid { .. })),
            "expected invalid key_env {bad_env_toml} to fail"
        );
    }

    // Invalid model / window / headers / price / limits / approval / unknown default_endpoint.
    let bad_docs = [
        "[endpoint.ep]\nformat = \"chat\"\nbase_url = \"http://localhost:8080\"\nmodel = \"   \"\nwindow = 1000\n",
        "[endpoint.ep]\nformat = \"chat\"\nbase_url = \"http://localhost:8080\"\nmodel = \"m\\n\"\nwindow = 1000\n",
        "[endpoint.ep]\nformat = \"chat\"\nbase_url = \"http://localhost:8080\"\nmodel = \"m\"\nwindow = 0\n",
        &format!("{base_ep}[endpoint.ep.headers]\n\"Bad:Name\" = \"ok\"\n"),
        &format!("{base_ep}[endpoint.ep.headers]\n\"X-Test\" = \"val\\r\\nInjected: 1\"\n"),
        &format!("{base_ep}[endpoint.ep.headers]\n\"X-Test\" = \"val\\u0000x\"\n"),
        &format!(
            "{base_ep}[endpoint.ep.price]\ninput = -1.0\ncached = 0.0\ncache_write = 0.0\noutput = 1.0\n"
        ),
        &format!(
            "{base_ep}[endpoint.ep.price]\ninput = nan\ncached = 0.0\ncache_write = 0.0\noutput = 1.0\n"
        ),
        &format!(
            "{base_ep}[endpoint.ep.price]\ninput = inf\ncached = 0.0\ncache_write = 0.0\noutput = 1.0\n"
        ),
        "[limits]\nturns = 0\n",
        "[limits]\ncost = 0.0\n",
        "[limits]\ncost = -5.0\n",
        "[limits]\ncost = nan\n",
        "[limits]\ncost = inf\n",
        "[limits]\nwindow = 0\n",
        "[limits]\ndefault_timeout_s = 0\n",
        "[limits]\nmax_timeout_s = 0\n",
        "[limits]\ndefault_timeout_s = 700\nmax_timeout_s = 600\n",
        "[approval]\nallow = [\"\"]\n",
        "[approval]\ndeny = [\"bad\\u0000rule\"]\n",
    ];
    for doc in bad_docs {
        assert!(
            matches!(parse_user_config(doc), Err(ConfigError::Invalid { .. })),
            "expected invalid user config to fail:\n{doc}"
        );
    }

    assert!(matches!(
        parse_user_config("default_endpoint = \"missing\"\n"),
        Err(ConfigError::UnknownEndpoint { ref name }) if name == "missing"
    ));
}

#[test]
fn safe_user_config_loading_rejects_symlinks_fifos_dirs_oversized_and_bad_utf8() -> io::Result<()> {
    let dir = tempdir()?;

    assert!(matches!(
        load_user_config(dir.path().join("missing/config.toml")),
        Err(ConfigError::NotFound { .. })
    ));

    let cfg_dir = dir.path().join("kalita");
    fs::create_dir(&cfg_dir)?;
    let real_user_cfg = cfg_dir.join("config.toml");
    fs::write(
        &real_user_cfg,
        "default_endpoint = \"local\"\n[endpoint.local]\nformat = \"chat\"\nbase_url = \"http://localhost:11434/v1\"\nmodel = \"llama\"\nwindow = 8192\n",
    )?;
    let loaded = load_user_config(&real_user_cfg).expect("load user config");
    assert_eq!(loaded.default_endpoint.as_deref(), Some("local"));

    let link_cfg = cfg_dir.join("link.toml");
    symlink(&real_user_cfg, &link_cfg)?;
    assert!(matches!(
        load_user_config(&link_cfg),
        Err(ConfigError::Symlink { .. })
    ));

    let link_dir = dir.path().join("link_kalita");
    symlink(&cfg_dir, &link_dir)?;
    assert!(matches!(
        load_user_config(link_dir.join("config.toml")),
        Err(ConfigError::Symlink { .. })
    ));

    let fifo_cfg = cfg_dir.join("fifo.toml");
    mkfifo(&fifo_cfg)?;
    assert!(matches!(
        load_user_config(&fifo_cfg),
        Err(ConfigError::NotRegularFile { .. })
    ));

    let dir_as_file = cfg_dir.join("dir_cfg.toml");
    fs::create_dir(&dir_as_file)?;
    assert!(matches!(
        load_user_config(&dir_as_file),
        Err(ConfigError::NotRegularFile { .. })
    ));

    let big_cfg = cfg_dir.join("big.toml");
    fs::write(&big_cfg, vec![b' '; MAX_CONFIG_BYTES + 1])?;
    assert!(matches!(
        load_user_config(&big_cfg),
        Err(ConfigError::TooLarge { max_bytes, .. }) if max_bytes == MAX_CONFIG_BYTES
    ));

    let bad_utf8 = cfg_dir.join("bad_utf8.toml");
    fs::write(&bad_utf8, [0xff, 0xfe, 0xfd])?;
    assert!(matches!(
        load_user_config(&bad_utf8),
        Err(ConfigError::Parse { path: Some(_), .. })
    ));
    Ok(())
}

#[test]
fn safe_project_config_loading_rejects_symlinks_fifos_and_oversized() -> io::Result<()> {
    let dir = tempdir()?;

    let fresh_proj = dir.path().join("fresh_proj");
    fs::create_dir(&fresh_proj)?;
    assert!(
        load_project_config(&fresh_proj)
            .expect("fresh project")
            .is_none()
    );

    let real_dir = dir.path().join("real_kalita");
    fs::create_dir(&real_dir)?;
    let sym_dot_proj = dir.path().join("sym_dot_proj");
    fs::create_dir(&sym_dot_proj)?;
    symlink(&real_dir, sym_dot_proj.join(".kalita"))?;
    assert!(matches!(
        load_project_config(&sym_dot_proj),
        Err(ConfigError::Symlink { .. })
    ));

    let file_dot_proj = dir.path().join("file_dot_proj");
    fs::create_dir(&file_dot_proj)?;
    fs::write(file_dot_proj.join(".kalita"), b"not a dir")?;
    assert!(matches!(
        load_project_config(&file_dot_proj),
        Err(ConfigError::NotDirectory { .. })
    ));

    let proj = dir.path().join("proj");
    fs::create_dir_all(proj.join(".kalita"))?;
    assert!(
        load_project_config(&proj)
            .expect("no config.toml yet")
            .is_none()
    );

    let proj_cfg = proj.join(".kalita/config.toml");
    let target = dir.path().join("outside_proj_cfg.toml");
    fs::write(&target, "mode = \"manual\"\n")?;
    symlink(&target, &proj_cfg)?;
    assert!(matches!(
        load_project_config(&proj),
        Err(ConfigError::Symlink { .. })
    ));
    fs::remove_file(&proj_cfg)?;

    mkfifo(&proj_cfg)?;
    assert!(matches!(
        load_project_config(&proj),
        Err(ConfigError::NotRegularFile { .. })
    ));
    fs::remove_file(&proj_cfg)?;

    fs::write(&proj_cfg, vec![b'#'; MAX_CONFIG_BYTES + 1])?;
    assert!(matches!(
        load_project_config(&proj),
        Err(ConfigError::TooLarge { .. })
    ));

    fs::write(&proj_cfg, "mode = \"manual\"\n[limits]\nturns = 5\n")?;
    let loaded_proj = load_project_config(&proj)
        .expect("valid project config")
        .expect("present");
    assert_eq!(loaded_proj.mode, Some(ApprovalMode::Manual));
    assert_eq!(loaded_proj.limits.and_then(|l| l.turns), Some(5));

    let empty_proj = parse_project_config("").expect("empty project config");
    assert_eq!(empty_proj.endpoint, None);
    assert_eq!(empty_proj.mode, None);
    assert_eq!(empty_proj.limits, None);
    Ok(())
}
