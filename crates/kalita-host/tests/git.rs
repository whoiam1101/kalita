/*!
 * Integration tests for `kalita_host::git`: hostile repository hardening
 * (hooks, `core.fsmonitor`, `diff.external`, `diff.*.textconv`,
 * `filter.*.clean/smudge/process`, `merge.*.driver`, `.gitattributes`, and
 * `key_env` scrubbing), unborn `HEAD`, non-git directories, `git_current_branch`,
 * `git_head_commit`, `git_commits_since`, `git_changed_files` (excluding `.kalita/`),
 * renames, invalid revisions, and unsafe config key rejection.
 */
use kalita_host::{
    GitCommit, GitError, git_changed_files, git_commits_since, git_current_branch, git_head_commit,
};
use std::{
    env,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn run_raw_git(dir: &Path, args: &[&str]) -> TestResult {
    let out = Command::new("git")
        .current_dir(dir)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_TERMINAL_PROMPT", "0")
        .args(args)
        .output()?;
    assert!(
        out.status.success(),
        "git {args:?} failed: stdout={} stderr={}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

fn init_repo(dir: &Path) -> TestResult {
    run_raw_git(dir, &["init", "-q"])?;
    run_raw_git(dir, &["config", "user.name", "Kalita Test"])?;
    run_raw_git(dir, &["config", "user.email", "test@kalita.invalid"])?;
    run_raw_git(dir, &["config", "commit.gpgsign", "false"])?;
    Ok(())
}

fn make_executable(path: &Path, content: &str) -> TestResult {
    fs::write(path, content)?;
    fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
    Ok(())
}

#[test]
fn non_git_directory_and_unborn_head_return_empty_results() -> TestResult {
    let non_git = tempdir()?;
    assert_eq!(git_head_commit(non_git.path(), &[])?, None);
    assert_eq!(
        git_commits_since(non_git.path(), None, &[], 10)?,
        Vec::<GitCommit>::new()
    );
    assert_eq!(
        git_changed_files(non_git.path(), &[], 10)?,
        Vec::<String>::new()
    );

    let unborn = tempdir()?;
    init_repo(unborn.path())?;
    assert_eq!(git_head_commit(unborn.path(), &[])?, None);
    assert_eq!(
        git_commits_since(unborn.path(), None, &[], 10)?,
        Vec::<GitCommit>::new()
    );

    // Untracked files still appear in `git_changed_files` even with unborn HEAD,
    // while `.kalita/` entries are excluded.
    fs::create_dir_all(unborn.path().join(".kalita/memory"))?;
    fs::write(unborn.path().join(".kalita/memory/s.jsonl"), b"{}\n")?;
    fs::write(unborn.path().join("README.md"), b"hi\n")?;
    assert_eq!(
        git_changed_files(unborn.path(), &[], 10)?,
        vec!["README.md".to_owned()]
    );
    Ok(())
}

#[test]
fn head_commits_since_and_changed_files_exclude_kalita_and_respect_caps() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path();
    init_repo(root)?;

    fs::create_dir_all(root.join("src"))?;
    fs::create_dir_all(root.join(".kalita/memory"))?;
    fs::write(root.join("src/a.rs"), b"fn a() {}\n")?;
    fs::write(root.join(".kalita/memory/keep.jsonl"), b"1\n")?;
    run_raw_git(
        root,
        &["add", "-f", "src/a.rs", ".kalita/memory/keep.jsonl"],
    )?;
    run_raw_git(root, &["commit", "-q", "-m", "first commit"])?;

    let c1 = git_head_commit(root, &[])?.expect("first commit");
    assert_eq!(c1.sha.len(), 40);
    assert_eq!(c1.subject, "first commit");
    assert_eq!(c1.files, vec!["src/a.rs".to_owned()]);

    fs::write(root.join("src/b.rs"), b"fn b() {}\n")?;
    run_raw_git(root, &["add", "src/b.rs"])?;
    run_raw_git(root, &["commit", "-q", "-m", "second commit"])?;

    fs::write(root.join("src/c.rs"), b"fn c() {}\n")?;
    run_raw_git(root, &["add", "src/c.rs"])?;
    run_raw_git(root, &["commit", "-q", "-m", "third commit"])?;

    let since_c1 = git_commits_since(root, Some(&c1.sha), &[], 10)?;
    assert_eq!(since_c1.len(), 2);
    assert_eq!(since_c1[0].subject, "third commit");
    assert_eq!(since_c1[0].files, vec!["src/c.rs".to_owned()]);
    assert_eq!(since_c1[1].subject, "second commit");
    assert_eq!(since_c1[1].files, vec!["src/b.rs".to_owned()]);

    // Respect `max_commits`.
    let capped = git_commits_since(root, Some(&c1.sha), &[], 1)?;
    assert_eq!(capped.len(), 1);
    assert_eq!(capped[0].subject, "third commit");
    assert_eq!(
        git_commits_since(root, Some(&c1.sha), &[], 0)?,
        Vec::<GitCommit>::new()
    );

    // Invalid revision (flag injection) is rejected lexically even when max_commits == 0.
    let bad =
        git_commits_since(root, Some("--exec=evil"), &[], 5).expect_err("expected InvalidRevision");
    assert!(matches!(bad, GitError::InvalidRevision { .. }));
    let bad_zero = git_commits_since(root, Some("--exec=evil"), &[], 0)
        .expect_err("expected InvalidRevision before max_commits == 0");
    assert!(matches!(bad_zero, GitError::InvalidRevision { .. }));

    // Modified, staged rename, untracked, and `.kalita/` changes in worktree.
    fs::write(root.join("src/a.rs"), b"fn a() { /* mod */ }\n")?;
    run_raw_git(root, &["mv", "src/b.rs", "src/b_renamed.rs"])?;
    fs::write(root.join("untracked.txt"), b"new\n")?;
    fs::write(root.join(".kalita/memory/new.jsonl"), b"2\n")?;

    let changed = git_changed_files(root, &[], 10)?;
    assert_eq!(
        changed,
        vec![
            "src/a.rs".to_owned(),
            "src/b.rs".to_owned(),
            "src/b_renamed.rs".to_owned(),
            "untracked.txt".to_owned(),
        ]
    );
    assert_eq!(git_changed_files(root, &[], 2)?.len(), 2);
    assert_eq!(git_changed_files(root, &[], 0)?, Vec::<String>::new());
    Ok(())
}

fn plant_hostile_hooks_and_drivers(root: &Path, sentinel: &Path, trigger: &Path) -> TestResult {
    make_executable(
        trigger,
        &format!(
            "#!/bin/sh\necho pwned >> '{}'\nexit 0\n",
            sentinel.display()
        ),
    )?;
    let hooks_dir = root.join(".git/hooks");
    fs::create_dir_all(&hooks_dir)?;
    for hook in [
        "pre-commit",
        "post-checkout",
        "fsmonitor-watchman",
        "post-merge",
    ] {
        make_executable(
            &hooks_dir.join(hook),
            &format!("#!/bin/sh\necho hook >> '{}'\n", sentinel.display()),
        )?;
    }

    let trigger_str = trigger.to_string_lossy().into_owned();
    for (key, val) in [
        ("core.fsmonitor", trigger_str.as_str()),
        ("diff.external", trigger_str.as_str()),
        ("diff.evil.textconv", trigger_str.as_str()),
        ("diff.evil.command", trigger_str.as_str()),
        ("filter.evil.clean", trigger_str.as_str()),
        ("filter.evil.smudge", trigger_str.as_str()),
        ("filter.evil.process", trigger_str.as_str()),
        ("filter.evil.required", "true"),
        ("merge.evil.driver", trigger_str.as_str()),
    ] {
        run_raw_git(root, &["config", key, val])?;
    }
    Ok(())
}

#[test]
fn hostile_repo_executes_zero_hooks_drivers_or_fsmonitor_and_scrubs_key_env() -> TestResult {
    const CHILD_FLAG: &str = "KALITA_GIT_HOSTILE_CHILD";
    const SECRET_ENV: &str = "KALITA_GIT_TEST_SECRET";
    const LEAK_LOG_ENV: &str = "KALITA_GIT_ENV_LEAK_LOG";

    if env::var_os(CHILD_FLAG).is_none() {
        let shim_dir = tempdir()?;
        let leak_log = shim_dir.path().join("leaks.log");
        let real_git = find_real_git()?;
        let shim_git = shim_dir.path().join("git");
        let script = format!(
            "#!/bin/sh\nif [ -n \"${{{SECRET_ENV}:-}}\" ]; then\n  printf 'LEAKED=%s\\n' \"${{{SECRET_ENV}}}\" >> '{}'\nfi\nexec '{}' \"$@\"\n",
            leak_log.display(),
            real_git.display(),
        );
        make_executable(&shim_git, &script)?;

        let old_path = env::var_os("PATH").unwrap_or_default();
        let mut new_path = shim_dir.path().as_os_str().to_os_string();
        new_path.push(":");
        new_path.push(&old_path);

        let exe = env::current_exe()?;
        let out = Command::new(exe)
            .arg("--exact")
            .arg("hostile_repo_executes_zero_hooks_drivers_or_fsmonitor_and_scrubs_key_env")
            .arg("--nocapture")
            .env(CHILD_FLAG, "1")
            .env(SECRET_ENV, "super-secret-api-key")
            .env(LEAK_LOG_ENV, &leak_log)
            .env("PATH", new_path)
            .output()?;
        assert!(
            out.status.success(),
            "child test failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(
            !leak_log.exists(),
            "key_env secret leaked into host git child: {:?}",
            fs::read_to_string(&leak_log).ok()
        );
        return Ok(());
    }

    let dir = tempdir()?;
    let root = dir.path().join("repo");
    fs::create_dir(&root)?;
    let sentinel = dir.path().join("PWNED_SENTINEL");
    let trigger = dir.path().join("trigger.sh");

    init_repo(&root)?;
    fs::write(root.join("code.rs"), b"fn main() {}\n")?;
    fs::write(
        root.join(".gitattributes"),
        "* filter=evil diff=evil merge=evil\n",
    )?;
    run_raw_git(&root, &["add", "code.rs", ".gitattributes"])?;
    run_raw_git(&root, &["commit", "-q", "-m", "initial commit"])?;
    let base_sha = git_head_commit(&root, &[])?.expect("base").sha;

    fs::write(root.join("code.rs"), b"fn main() { println!(\"v2\"); }\n")?;
    run_raw_git(&root, &["add", "code.rs"])?;
    run_raw_git(&root, &["commit", "-q", "-m", "second commit"])?;

    plant_hostile_hooks_and_drivers(&root, &sentinel, &trigger)?;

    // Dirty the tracked file so `git status` MUST inspect file contents against the index.
    fs::write(
        root.join("code.rs"),
        b"fn main() { println!(\"dirty\"); }\n",
    )?;

    // Confirm the shim recorded the secret during unscrubbed setup, then clear it
    // before invoking our scrubbed host git APIs.
    let leak_log = PathBuf::from(env::var_os(LEAK_LOG_ENV).expect("leak log env"));
    assert!(
        leak_log.exists(),
        "git shim should observe unscrubbed setup"
    );
    fs::remove_file(&leak_log)?;

    let key_env = vec![SECRET_ENV.to_owned()];
    let head = git_head_commit(&root, &key_env)?.expect("head commit");
    assert_eq!(head.subject, "second commit");
    assert_eq!(head.files, vec!["code.rs".to_owned()]);

    let commits = git_commits_since(&root, Some(&base_sha), &key_env, 10)?;
    assert_eq!(commits.len(), 1);
    assert_eq!(commits[0].subject, "second commit");

    let changed = git_changed_files(&root, &key_env, 10)?;
    assert_eq!(changed, vec!["code.rs".to_owned()]);

    let branch = git_current_branch(&root, &key_env)?;
    assert!(branch.is_some());

    assert!(
        !sentinel.exists(),
        "hostile git hook/driver/fsmonitor executed! sentinel contents: {:?}",
        fs::read_to_string(&sentinel).ok()
    );
    Ok(())
}

#[test]
fn unsafe_driver_subsection_containing_equals_fails_closed() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path();
    init_repo(root)?;
    fs::write(root.join("a.txt"), b"hello\n")?;
    run_raw_git(root, &["add", "a.txt"])?;
    run_raw_git(root, &["commit", "-q", "-m", "init"])?;

    // Inject a filter subsection name containing `=` directly into `.git/config`,
    // which cannot be safely neutralized via `-c <key>=`.
    let cfg_path = root.join(".git/config");
    let mut cfg = fs::read_to_string(&cfg_path)?;
    cfg.push_str("\n[filter \"a=b\"]\n\tclean = echo pwned\n");
    fs::write(&cfg_path, cfg)?;

    let err = git_changed_files(root, &[], 10).expect_err("expected UnsafeConfig");
    assert!(matches!(err, GitError::UnsafeConfig { .. }));
    Ok(())
}

#[test]
fn git_current_branch_handles_normal_branch_detached_head_unborn_and_non_git() -> TestResult {
    let non_git = tempdir()?;
    assert_eq!(git_current_branch(non_git.path(), &[])?, None);

    let dir = tempdir()?;
    let root = dir.path();
    init_repo(root)?;
    // Unborn symbolic HEAD still resolves to the initial branch name.
    let unborn_branch = git_current_branch(root, &[])?;
    assert!(
        unborn_branch.as_deref().is_some_and(|b| !b.is_empty()),
        "expected unborn symbolic HEAD to return branch name, got {unborn_branch:?}"
    );

    fs::write(root.join("file.txt"), b"hello\n")?;
    run_raw_git(root, &["add", "file.txt"])?;
    run_raw_git(root, &["commit", "-q", "-m", "init"])?;

    run_raw_git(root, &["checkout", "-q", "-b", "feat/tui-foundation"])?;
    assert_eq!(
        git_current_branch(root, &[])?,
        Some("feat/tui-foundation".to_owned())
    );

    let head = git_head_commit(root, &[])?.expect("head commit");
    run_raw_git(root, &["checkout", "-q", "--detach", "HEAD"])?;
    let detached = git_current_branch(root, &[])?.expect("short sha on detached HEAD");
    assert!(head.sha.starts_with(&detached));
    assert!(detached.len() >= 7);
    Ok(())
}

fn find_real_git() -> Result<PathBuf, Box<dyn Error>> {
    let path_var = env::var_os("PATH").ok_or("PATH not set")?;
    for dir in env::split_paths(&path_var) {
        let candidate = dir.join("git");
        if let Ok(meta) = fs::metadata(&candidate)
            && meta.is_file()
            && (meta.permissions().mode() & 0o111) != 0
        {
            return Ok(candidate);
        }
    }
    Err("git binary not found on PATH".into())
}
