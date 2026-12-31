/*!
 * End-to-end integration tests for `kalita clean` (`--cache`, `--sessions`,
 * `--memory`, `--all`, `--cwd`, `--help`), verifying symlink rejection, active
 * `Journal` and `memory.lock` protection with non-zero exit on skipped targets,
 * and preservation of `.kalita/config.toml` and `.kalita/.gitignore`.
 */
use kalita_host::{Journal, SessionLayout};
use rustix::{
    fd::AsFd,
    fs::{FlockOperation, flock},
};
use std::{
    error::Error,
    fs::{self, OpenOptions},
    os::unix::fs::symlink,
    path::Path,
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

fn run_clean(project: &Path, args: &[&str]) -> Result<Output, Box<dyn Error>> {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_kalita"));
    cmd.arg("clean")
        .args(args)
        .current_dir(project)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    Ok(cmd.output()?)
}

fn seed_project_state(project: &Path) -> Result<(SessionLayout, SessionLayout), Box<dyn Error>> {
    let s1 = SessionLayout::prepare(project, "sess_a")?;
    let s2 = SessionLayout::prepare(project, "sess_b")?;
    let kalita = project.join(".kalita");
    fs::write(kalita.join("config.toml"), "mode = \"manual\"\n")?;
    fs::create_dir_all(kalita.join("cache/nested"))?;
    fs::write(kalita.join("cache/nested/item.bin"), b"cached")?;
    fs::write(kalita.join("cache/memory.idx"), b"{}")?;
    fs::create_dir_all(kalita.join("memory/events"))?;
    fs::write(kalita.join("memory/events/e1.jsonl"), b"{\"id\":\"n1\"}\n")?;
    fs::write(s1.work_dir().join("note.txt"), b"a")?;
    fs::write(s2.work_dir().join("note.txt"), b"b")?;
    Ok((s1, s2))
}

#[test]
fn clean_requires_target_and_supports_help() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;

    let none = run_clean(dir.path(), &[])?;
    assert_eq!(none.status.code(), Some(1));
    assert_eq!(none.stdout, b"");
    let stderr = String::from_utf8_lossy(&none.stderr);
    assert!(stderr.contains("--cache"));

    let help = run_clean(dir.path(), &["--help"])?;
    assert_eq!(help.status.code(), Some(0));
    let stdout = String::from_utf8_lossy(&help.stdout);
    assert!(stdout.contains("Usage: kalita clean"));
    assert!(stdout.contains("--memory"));
    Ok(())
}

#[test]
fn clean_cache_sessions_and_all_preserve_config_and_gitignore() -> Result<(), Box<dyn Error>> {
    // --cache removes only cache/ (including cache/memory.idx) while preserving memory/.
    let dir_cache = TempDir::new()?;
    let (s1, _) = seed_project_state(dir_cache.path())?;
    assert!(dir_cache.path().join(".kalita/cache/memory.idx").exists());
    let out_cache = run_clean(dir_cache.path(), &["--cache"])?;
    assert_eq!(out_cache.status.code(), Some(0));
    assert!(!dir_cache.path().join(".kalita/cache").exists());
    assert!(!dir_cache.path().join(".kalita/cache/memory.idx").exists());
    assert!(s1.session_dir().exists());
    assert!(
        dir_cache
            .path()
            .join(".kalita/memory/events/e1.jsonl")
            .exists()
    );
    assert!(dir_cache.path().join(".kalita/config.toml").exists());
    assert!(dir_cache.path().join(".kalita/.gitignore").exists());

    // --memory removes only unlocked memory/ while preserving cache/ and sessions/.
    let dir_mem = TempDir::new()?;
    let (sm1, _) = seed_project_state(dir_mem.path())?;
    let out_mem = run_clean(dir_mem.path(), &["--memory"])?;
    assert_eq!(out_mem.status.code(), Some(0));
    let stderr_mem = String::from_utf8_lossy(&out_mem.stderr);
    assert!(
        stderr_mem.contains("removed .kalita/memory/"),
        "stderr: {stderr_mem}"
    );
    assert!(!dir_mem.path().join(".kalita/memory").exists());
    assert!(dir_mem.path().join(".kalita/cache/memory.idx").exists());
    assert!(sm1.session_dir().exists());
    assert!(dir_mem.path().join(".kalita/config.toml").exists());
    assert!(dir_mem.path().join(".kalita/.gitignore").exists());

    // --sessions removes only unlocked sessions.
    let dir_sess = TempDir::new()?;
    let _ = seed_project_state(dir_sess.path())?;
    let out_sess = run_clean(dir_sess.path(), &["--sessions"])?;
    assert_eq!(out_sess.status.code(), Some(0));
    assert!(dir_sess.path().join(".kalita/cache").exists());
    assert!(!dir_sess.path().join(".kalita/sessions").exists());
    assert!(dir_sess.path().join(".kalita/config.toml").exists());
    assert!(dir_sess.path().join(".kalita/.gitignore").exists());

    // --all with --cwd removes cache, sessions, and memory while preserving config.
    let dir_all = TempDir::new()?;
    let runner_cwd = TempDir::new()?;
    let _ = seed_project_state(dir_all.path())?;
    let target = dir_all.path().to_string_lossy().into_owned();
    let out_all = run_clean(runner_cwd.path(), &["--all", "--cwd", &target])?;
    assert_eq!(out_all.status.code(), Some(0));
    let stderr_all = String::from_utf8_lossy(&out_all.stderr);
    assert!(
        stderr_all.contains("removed .kalita/memory/"),
        "stderr: {stderr_all}"
    );
    assert!(!dir_all.path().join(".kalita/cache").exists());
    assert!(!dir_all.path().join(".kalita/sessions").exists());
    assert!(!dir_all.path().join(".kalita/memory").exists());
    assert_eq!(
        fs::read_to_string(dir_all.path().join(".kalita/config.toml"))?,
        "mode = \"manual\"\n"
    );
    assert!(dir_all.path().join(".kalita/.gitignore").exists());
    Ok(())
}

#[test]
fn clean_all_skips_active_locked_memory_and_exits_nonzero() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let _ = seed_project_state(dir.path())?;

    let lock_path = dir.path().join(".kalita/memory/memory.lock");
    let lock_file = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    flock(lock_file.as_fd(), FlockOperation::LockExclusive)?;

    let out_mem_only = run_clean(dir.path(), &["--memory"])?;
    assert_eq!(out_mem_only.status.code(), Some(1));
    let stderr_mem_only = String::from_utf8_lossy(&out_mem_only.stderr);
    assert!(
        stderr_mem_only.contains("skipped active .kalita/memory/"),
        "stderr: {stderr_mem_only}"
    );
    assert!(dir.path().join(".kalita/cache/memory.idx").exists());
    assert!(dir.path().join(".kalita/memory/events/e1.jsonl").exists());

    let out = run_clean(dir.path(), &["--all"])?;
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("removed .kalita/cache/"),
        "stderr: {stderr}"
    );
    assert!(
        stderr.contains("skipped active .kalita/memory/"),
        "stderr: {stderr}"
    );
    assert!(!dir.path().join(".kalita/cache").exists());
    assert!(!dir.path().join(".kalita/sessions").exists());
    assert!(dir.path().join(".kalita/memory/events/e1.jsonl").exists());
    Ok(())
}

#[test]
fn clean_skips_active_locked_session_and_exits_nonzero() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let (active, idle) = seed_project_state(dir.path())?;

    // Hold `session.lock` via `Journal::open` on `sess_a`.
    let _guard = Journal::open(&active)?;

    let out = run_clean(dir.path(), &["--sessions"])?;
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("sess_b"), "stderr: {stderr}");
    assert!(stderr.contains("skipped"), "stderr: {stderr}");
    assert!(stderr.contains("sess_a"), "stderr: {stderr}");

    assert!(!idle.session_dir().exists());
    assert!(active.session_dir().exists());
    assert!(active.work_dir().join("note.txt").exists());
    Ok(())
}

#[test]
fn clean_refuses_symlink_dot_kalita_without_touching_target() -> Result<(), Box<dyn Error>> {
    let dir = TempDir::new()?;
    let outside = TempDir::new()?;
    fs::create_dir_all(outside.path().join("cache"))?;
    fs::write(outside.path().join("cache/precious.txt"), b"keep")?;

    symlink(outside.path(), dir.path().join(".kalita"))?;

    let out = run_clean(dir.path(), &["--all"])?;
    assert_eq!(out.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("symlink"), "stderr: {stderr}");
    assert!(outside.path().join("cache/precious.txt").exists());
    Ok(())
}
