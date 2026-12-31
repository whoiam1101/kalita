/*!
 * End-to-end integration tests for operator `kalita mem` CLI subcommands:
 * fail-closed repository trust gating on unfamiliar `.kalita/memory/`,
 * fresh-repo read-only safety, full add/search/show/neighbors/link/supersede/
 * staleness/compact lifecycle, `graph` tree/DOT/Mermaid/JSON exports with
 * ANSI/OSC 52/BiDi sanitization, and anchor path rejection.
 */
use std::{
    error::Error,
    fs,
    os::unix::fs::symlink,
    path::PathBuf,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

struct MemTestEnv {
    _root: TempDir,
    project: PathBuf,
    home: PathBuf,
    xdg_config: PathBuf,
    xdg_state: PathBuf,
}

impl MemTestEnv {
    fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new()?;
        let base = fs::canonicalize(root.path())?;
        let (project, home) = (base.join("project"), base.join("home"));
        let (xdg_config, xdg_state) = (base.join("xdg_config"), base.join("xdg_state"));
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

    fn run(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        self.run_with_env(args, &[])
    }

    fn run_with_env(
        &self,
        args: &[&str],
        extra_env: &[(&str, &str)],
    ) -> Result<Output, Box<dyn Error>> {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_kalita"));
        cmd.args(args)
            .current_dir(&self.project)
            .env_remove("KALITA_MEM_SOCK")
            .env_remove("XDG_RUNTIME_DIR")
            .env("HOME", &self.home)
            .env("XDG_CONFIG_HOME", &self.xdg_config)
            .env("XDG_STATE_HOME", &self.xdg_state)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        Ok(cmd.output()?)
    }

    fn run_ok(&self, args: &[&str]) -> Result<String, Box<dyn Error>> {
        let out = self.run(args)?;
        assert_eq!(
            out.status.code(),
            Some(0),
            "args={args:?} stderr={}",
            stderr_str(&out)
        );
        Ok(stdout_str(&out))
    }
}

fn stdout_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stdout).into_owned()
}

fn stderr_str(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn assert_sanitized(output: &str) {
    assert!(!output.contains('\x1b'), "raw ESC leaked: {output:?}");
    assert!(!output.contains('\x07'), "raw BEL leaked: {output:?}");
    assert!(!output.contains("52;c;QUFB"), "OSC 52 leaked: {output:?}");
    assert!(!output.contains('\u{202e}'), "BiDi leaked: {output:?}");
}

#[test]
fn unfamiliar_kalita_memory_fails_closed_in_headless_mode() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    fs::create_dir_all(env.project.join(".kalita/memory/events"))?;
    fs::write(
        env.project.join(".kalita/memory/events/foreign.jsonl"),
        "{\"schema\":1,\"op\":\"upsert_node\",\"node\":{\"id\":\"dec-1\",\"kind\":\"decision\",\"title\":\"foreign\"}}\n",
    )?;

    for args in [
        &["mem", "graph"][..],
        &["mem", "search", "foreign"][..],
        &["mem", "add", "--kind", "decision", "--title", "local"][..],
    ] {
        let out = env.run(args)?;
        assert_eq!(
            out.status.code(),
            Some(2),
            "args={args:?} stderr={}",
            stderr_str(&out)
        );
        assert_eq!(stdout_str(&out), "");
        assert!(stderr_str(&out).contains("unfamiliar .kalita/"));
    }
    assert!(
        !env.project
            .join(".kalita/memory/events/operator.jsonl")
            .exists()
    );
    Ok(())
}

#[test]
fn fresh_repo_readonly_mem_commands_do_not_create_dot_kalita() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;

    let help = env.run(&["mem", "--help"])?;
    assert_eq!(help.status.code(), Some(0));
    assert!(stdout_str(&help).contains("Usage: kalita mem"));

    let graph = env.run(&["mem", "graph"])?;
    assert_eq!(
        graph.status.code(),
        Some(0),
        "stderr={}",
        stderr_str(&graph)
    );
    assert!(stdout_str(&graph).contains("nodes: 0"));
    assert!(!env.project.join(".kalita").exists());

    let search = env.run(&["mem", "search", "anything"])?;
    assert_eq!(search.status.code(), Some(0));
    assert_eq!(stdout_str(&search), "");
    assert!(!env.project.join(".kalita").exists());

    let compact = env.run(&["mem", "compact"])?;
    assert_eq!(compact.status.code(), Some(0));
    assert!(stdout_str(&compact).contains("compacted 0 nodes"));
    assert!(!env.project.join(".kalita").exists());
    Ok(())
}

fn seed_linked_nodes(env: &MemTestEnv) -> Result<(String, String), Box<dyn Error>> {
    fs::create_dir_all(env.project.join("src"))?;
    fs::write(env.project.join("src/lib.rs"), "pub fn v1() {}\n")?;
    fs::write(env.project.join("src/aux.rs"), "pub fn aux() {}\n")?;

    let id1 = env
        .run_ok(&[
            "mem",
            "add",
            "--kind=decision",
            "--title=wal-before-act",
            "--body=always write journal before spawning bash",
            "--tag=wal",
            "--file=src/lib.rs",
        ])?
        .trim()
        .to_owned();
    assert!(id1.starts_with("dec-"), "unexpected id1: {id1}");
    assert!(env.project.join(".kalita/.gitignore").is_file());

    let id2 = env
        .run_ok(&[
            "mem",
            "add",
            "--kind=pitfall",
            "--title=sigterm-delay",
            "--body=wait for group exit",
        ])?
        .trim()
        .to_owned();
    let from_flag = format!("--from={id2}");
    let to_flag = format!("--to={id1}");
    let _ = env.run_ok(&["mem", "link", &from_flag, "--rel=relates_to", &to_flag])?;
    let _ = env.run_ok(&[
        "mem",
        "link",
        &from_flag,
        "--rel=anchored_to",
        "--to=src/aux.rs",
    ])?;
    Ok((id1, id2))
}

#[test]
fn operator_mem_lifecycle_supersede_staleness_and_compact() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    let (id1, id2) = seed_linked_nodes(&env)?;

    let s1 = env.run_ok(&["mem", "search", "wal-before-act", "--file", "src/lib.rs"])?;
    assert!(s1.contains(&id1) && !s1.contains("[stale]"));
    assert!(
        env.run_ok(&["mem", "show", &id1])?
            .contains("title: wal-before-act")
    );
    assert!(
        env.run_ok(&["mem", "neighbors", &id1, "--depth", "2"])?
            .contains(&id2)
    );

    let sup = [
        "mem",
        "supersede",
        &id1,
        "--kind",
        "decision",
        "--title",
        "wal-before-act-v2",
        "--body",
        "fsync journal before any effect",
        "--file",
        "src/lib.rs",
    ];
    let id3 = env.run_ok(&sup)?.trim().to_owned();

    let cur = env.run_ok(&["mem", "search", "wal-before-act"])?;
    assert!(cur.lines().any(|l| l.starts_with(&format!("{id3} | "))));
    assert!(!cur.lines().any(|l| l.starts_with(&format!("{id1} | "))));
    let hist = env.run_ok(&["mem", "search", "wal-before-act", "--history"])?;
    assert!(
        hist.lines()
            .any(|l| l.starts_with(&format!("{id1} | ")) && l.contains("[superseded]"))
    );
    assert!(
        env.run_ok(&["mem", "show", &id3, "--history"])?
            .contains(&format!("supersedes: {id1}"))
    );

    // Modify anchored file -> `[stale]` appears automatically; persists across `compact`.
    fs::write(env.project.join("src/lib.rs"), "pub fn v2_changed() {}\n")?;
    assert!(
        env.run_ok(&["mem", "search", "wal-before-act-v2"])?
            .contains("[stale]")
    );

    let _ = env.run_ok(&["mem", "compact"])?;
    assert!(env.project.join(".kalita/memory/snapshot.jsonl").is_file());
    assert!(
        !env.project
            .join(".kalita/memory/events/operator.jsonl")
            .exists()
    );
    assert!(env.run_ok(&["mem", "show", &id3])?.contains("[stale]"));
    Ok(())
}

#[test]
fn operator_mem_graph_tree_and_exports_are_sanitized() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    fs::create_dir_all(env.project.join("src"))?;
    fs::write(env.project.join("src/lib.rs"), "pub fn x() {}\n")?;

    let nasty_title = "pitfall-\x1b[31mred\x1b[0m-\x1b]52;c;QUFB\x07-\u{202e}spoof";
    let add = env.run(&[
        "mem",
        "add",
        "--kind",
        "pitfall",
        "--title",
        nasty_title,
        "--body",
        "avoid raw escape sequences",
        "--file",
        "src/lib.rs",
    ])?;
    assert_eq!(add.status.code(), Some(0), "stderr={}", stderr_str(&add));
    let id = stdout_str(&add).trim().to_owned();

    // Trigger `[stale]` to confirm staleness propagates into tree and JSON exports.
    fs::write(env.project.join("src/lib.rs"), "pub fn x_changed() {}\n")?;

    let overview = env.run(&["mem", "graph", "--no-color"])?;
    assert_eq!(overview.status.code(), Some(0));
    assert_sanitized(&stdout_str(&overview));
    assert!(stdout_str(&overview).contains("Project Memory Overview"));

    let tree = env.run(&["mem", "graph", "src/lib.rs", "--depth", "2"])?;
    assert_eq!(tree.status.code(), Some(0));
    assert_sanitized(&stdout_str(&tree));
    assert!(stdout_str(&tree).contains(&id));
    assert!(stdout_str(&tree).contains("[stale]"));

    let dot = env.run(&["mem", "graph", "--format", "dot"])?;
    assert_eq!(dot.status.code(), Some(0));
    assert_sanitized(&stdout_str(&dot));
    assert!(stdout_str(&dot).contains("digraph kalita_memory"));

    let mermaid = env.run(&["mem", "graph", "--format", "mermaid"])?;
    assert_eq!(mermaid.status.code(), Some(0));
    assert_sanitized(&stdout_str(&mermaid));
    assert!(stdout_str(&mermaid).starts_with("graph TD\n"));

    let json_out = env.run(&["mem", "graph", "--format", "json"])?;
    assert_eq!(json_out.status.code(), Some(0));
    let json_str = stdout_str(&json_out);
    assert_sanitized(&json_str);
    let parsed: serde_json::Value = serde_json::from_str(&json_str)?;
    assert_eq!(parsed["schema"], 1);
    assert!(
        parsed["nodes"]
            .as_array()
            .is_some_and(|arr| arr.iter().any(|n| n["id"] == id && n["stale"] == true))
    );
    Ok(())
}

#[test]
fn operator_mem_rejects_traversal_kalita_and_symlink_anchors() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    let outside = TempDir::new()?;
    let secret = outside.path().join("outside.txt");
    fs::write(&secret, "secret")?;
    fs::create_dir_all(env.project.join("src"))?;
    symlink(&secret, env.project.join("src/link.rs"))?;

    for bad_file in ["../outside.txt", ".kalita/config.toml", "src/link.rs"] {
        let out = env.run(&[
            "mem",
            "add",
            "--kind",
            "decision",
            "--title",
            "bad-anchor",
            "--file",
            bad_file,
        ])?;
        assert_eq!(
            out.status.code(),
            Some(1),
            "expected rejection for {bad_file}"
        );
        assert_eq!(stdout_str(&out), "");
    }
    // Failed anchor validation on a fresh repo must not create `.kalita/`.
    assert!(!env.project.join(".kalita").exists());

    let bad_filter = env.run(&["mem", "search", "x", "--file", "../escape"])?;
    assert_eq!(bad_filter.status.code(), Some(1));
    let bad_kalita = env.run(&["mem", "search", "x", "--file", ".kalita/config.toml"])?;
    assert_eq!(bad_kalita.status.code(), Some(1));
    Ok(())
}

#[test]
fn fresh_repo_failed_mutations_and_trusted_empty_compact_create_nothing()
-> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    let big_body = "x".repeat(3000);

    for args in [
        &[
            "mem",
            "link",
            "--from",
            "dec-1",
            "--rel",
            "relates_to",
            "--to",
            "dec-2",
        ][..],
        &[
            "mem",
            "supersede",
            "dec-1",
            "--kind",
            "decision",
            "--title",
            "v2",
        ][..],
        &["mem", "add", "--kind", "episode", "--title", "nope"][..],
        &[
            "mem",
            "add",
            "--kind",
            "decision",
            "--title",
            "x",
            "--edge",
            "relates_to:dec-1",
        ][..],
        &[
            "mem",
            "add",
            "--kind",
            "decision",
            "--title",
            "x",
            "--edge",
            "anchored_to:file:1",
        ][..],
        &[
            "mem", "add", "--kind", "decision", "--title", "x", "--body", &big_body,
        ][..],
        &["mem", "bogus", "--help"][..],
    ] {
        let out = env.run(args)?;
        assert_eq!(out.status.code(), Some(1), "expected fail for {args:?}");
    }
    assert!(!env.project.join(".kalita").exists());

    // Trusted `.kalita/` without `.kalita/memory/`: `compact` is a clean no-op.
    fs::create_dir_all(env.project.join(".kalita"))?;
    kalita_host::TrustStore::new(env.xdg_state.join("kalita/trusted_repos.toml"))?
        .record(&env.project)?;
    let compact = env.run(&["mem", "compact"])?;
    assert_eq!(
        compact.status.code(),
        Some(0),
        "stderr={}",
        stderr_str(&compact)
    );
    assert!(!env.project.join(".kalita/memory").exists());
    Ok(())
}

#[test]
fn graph_exports_redact_special_char_extra_secrets_before_escaping() -> Result<(), Box<dyn Error>> {
    let env = MemTestEnv::new()?;
    let special_secret = "sec\"ret\\&[x];val";
    fs::write(
        env.xdg_config.join("kalita/config.toml"),
        r#"default_endpoint = "local"
[endpoint.local]
format = "anthropic"
base_url = "http://127.0.0.1:9/v1"
key_env = "KALITA_SPECIAL_SECRET"
model = "test"
window = 100000
"#,
    )?;

    // Seed node WITHOUT `KALITA_SPECIAL_SECRET` set (simulating a shard written earlier),
    // then render graph exports WITH `KALITA_SPECIAL_SECRET` set in host env.
    let _ = env.run_ok(&[
        "mem",
        "add",
        "--kind",
        "decision",
        "--title",
        &format!("cfg-{special_secret}-end"),
        "--body",
        &format!("body-{special_secret}"),
    ])?;

    let env_pair = [("KALITA_SPECIAL_SECRET", special_secret)];
    for fmt in ["dot", "mermaid", "json"] {
        let out = env.run_with_env(&["mem", "graph", "--format", fmt], &env_pair)?;
        assert_eq!(
            out.status.code(),
            Some(0),
            "fmt={fmt} stderr={}",
            stderr_str(&out)
        );
        let text = stdout_str(&out);
        assert!(!text.contains(special_secret), "raw leak in {fmt}: {text}");
        assert!(
            !text.contains("sec#quot;ret"),
            "escaped leak in {fmt}: {text}"
        );
        assert!(
            !text.contains("sec\\\"ret"),
            "escaped leak in {fmt}: {text}"
        );
        if fmt == "mermaid" {
            assert!(
                text.contains("cfg-#91;REDACTED#93;-end"),
                "expected pre-escaped REDACTED in mermaid: {text}"
            );
        } else {
            assert!(
                text.contains("cfg-[REDACTED]-end"),
                "missing REDACTED in {fmt}: {text}"
            );
        }
        if fmt == "json" {
            let parsed: serde_json::Value = serde_json::from_str(&text)?;
            assert_eq!(parsed["nodes"][0]["title"], "cfg-[REDACTED]-end");
            assert_eq!(parsed["nodes"][0]["body"], "body-[REDACTED]");
        }
    }
    Ok(())
}
