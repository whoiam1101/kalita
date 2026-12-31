/*!
 * Hardening and edge-case integration tests for `kalita_host::git`:
 * `log.showSignature=true` + `gpg.program` / `gpg.ssh.program` neutralization
 * on signed commits, `GIT_CONFIG` env override scrubbing, nested untracked
 * directories (`--untracked-files=all`), missing/pruned `base_sha`
 * (`GitError::UnknownRevision`), non-ancestor `base_sha`, spaces and non-ASCII
 * paths, merge commits, and empty commits.
 */
use kalita_host::{GitError, git_changed_files, git_commits_since, git_head_commit};
use std::{
    env,
    error::Error,
    fs,
    io::Write,
    os::unix::fs::PermissionsExt,
    path::Path,
    process::{Command, Stdio},
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn run_raw_git(dir: &Path, args: &[&str]) -> Result<String, Box<dyn Error>> {
    let out = Command::new("git")
        .current_dir(dir)
        .env_remove("GIT_CONFIG")
        .env_remove("GIT_CONFIG_SYSTEM")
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
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_owned())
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
fn signed_commit_with_log_show_signature_and_gpg_programs_executes_nothing() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path().join("repo");
    fs::create_dir(&root)?;
    let sentinel = dir.path().join("GPG_PWNED");
    let trigger = dir.path().join("fake_gpg.sh");
    make_executable(
        &trigger,
        &format!("#!/bin/sh\necho gpg >> '{}'\nexit 0\n", sentinel.display()),
    )?;

    init_repo(&root)?;
    fs::write(root.join("signed.rs"), b"fn signed() {}\n")?;
    run_raw_git(&root, &["add", "signed.rs"])?;
    let tree = run_raw_git(&root, &["write-tree"])?;

    // Synthesize a commit object with both OpenPGP-style `gpgsig` header so
    // `git log` would invoke `gpg.program` / `gpg.ssh.program` if unhardened.
    let raw_commit = format!(
        "tree {tree}\n\
         author Kalita Test <test@kalita.invalid> 1700000000 +0000\n\
         committer Kalita Test <test@kalita.invalid> 1700000000 +0000\n\
         gpgsig -----BEGIN SSH SIGNATURE-----\n\
         \x20U1NIU0lHAAAAAQ==\n\
         \x20-----END SSH SIGNATURE-----\n\
         \n\
         signed commit\n"
    );
    let mut hash_cmd = Command::new("git")
        .current_dir(&root)
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .args(["hash-object", "-t", "commit", "-w", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    if let Some(mut stdin) = hash_cmd.stdin.take() {
        stdin.write_all(raw_commit.as_bytes())?;
    }
    let out = hash_cmd.wait_with_output()?;
    assert!(out.status.success());
    let signed_sha = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    run_raw_git(&root, &["update-ref", "HEAD", &signed_sha])?;

    let trig = trigger.to_string_lossy().into_owned();
    for (k, v) in [
        ("log.showSignature", "true"),
        ("gpg.program", trig.as_str()),
        ("gpg.openpgp.program", trig.as_str()),
        ("gpg.ssh.program", trig.as_str()),
        ("gpg.ssh.defaultKeyCommand", trig.as_str()),
        ("gpg.x509.program", trig.as_str()),
        ("gpg.format", "ssh"),
        ("remote.origin.promisor", "true"),
        ("remote.origin.uploadpack", trig.as_str()),
        ("protocol.ext.allow", "always"),
        ("credential.helper", trig.as_str()),
    ] {
        run_raw_git(&root, &["config", k, v])?;
    }

    let head = git_head_commit(&root, &[])?.expect("signed head commit");
    assert_eq!(head.sha, signed_sha);
    assert_eq!(head.subject, "signed commit");
    assert_eq!(head.files, vec!["signed.rs".to_owned()]);
    assert!(
        !sentinel.exists(),
        "GPG/signing/promisor helper executed despite hardening!"
    );
    Ok(())
}

#[test]
fn git_config_env_bypass_attempt_is_scrubbed() -> TestResult {
    const CHILD_FLAG: &str = "KALITA_GIT_CONFIG_ENV_CHILD";

    if env::var_os(CHILD_FLAG).is_none() {
        let dir = tempdir()?;
        let sentinel = dir.path().join("ENV_CFG_PWNED");
        let trigger = dir.path().join("trig.sh");
        make_executable(
            &trigger,
            &format!("#!/bin/sh\necho pwned >> '{}'\n", sentinel.display()),
        )?;
        let evil_cfg = dir.path().join("evil.gitconfig");
        fs::write(
            &evil_cfg,
            format!(
                "[core]\n\tfsmonitor = {}\n[filter \"env\"]\n\tclean = {}\n",
                trigger.display(),
                trigger.display()
            ),
        )?;

        let out = Command::new(env::current_exe()?)
            .arg("--exact")
            .arg("git_config_env_bypass_attempt_is_scrubbed")
            .arg("--nocapture")
            .env(CHILD_FLAG, "1")
            .env("GIT_CONFIG", &evil_cfg)
            .env("GIT_CONFIG_SYSTEM", &evil_cfg)
            .output()?;
        assert!(
            out.status.success(),
            "child failed:\nstdout:\n{}\nstderr:\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        assert!(!sentinel.exists(), "GIT_CONFIG env override executed!");
        return Ok(());
    }

    let dir = tempdir()?;
    let root = dir.path().join("repo");
    fs::create_dir(&root)?;
    init_repo(&root)?;
    fs::write(root.join("f.txt"), b"v1\n")?;
    fs::write(root.join(".gitattributes"), "* filter=env\n")?;
    run_raw_git(&root, &["add", "f.txt", ".gitattributes"])?;
    run_raw_git(&root, &["commit", "-q", "-m", "init"])?;
    fs::write(root.join("f.txt"), b"v2\n")?;

    let changed = git_changed_files(&root, &[], 10)?;
    assert_eq!(changed, vec!["f.txt".to_owned()]);
    Ok(())
}

#[test]
fn untracked_nested_dirs_spaces_and_non_ascii_paths_are_expanded_cleanly() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path();
    init_repo(root)?;
    fs::write(root.join("base.txt"), b"init\n")?;
    run_raw_git(root, &["add", "base.txt"])?;
    run_raw_git(root, &["commit", "-q", "-m", "init"])?;

    fs::create_dir_all(root.join("src/new_mod"))?;
    fs::write(root.join("src/new_mod/foo.rs"), b"pub fn foo() {}\n")?;
    fs::create_dir_all(root.join("dir with spaces"))?;
    fs::write(root.join("dir with spaces/café résumé.txt"), b"hi\n")?;
    fs::create_dir_all(root.join(".kalita/memory/events"))?;
    fs::write(root.join(".kalita/memory/events/e1.jsonl"), b"{}\n")?;

    let changed = git_changed_files(root, &[], 20)?;
    assert_eq!(
        changed,
        vec![
            "dir with spaces/café résumé.txt".to_owned(),
            "src/new_mod/foo.rs".to_owned(),
        ]
    );
    assert!(
        changed.iter().all(|p| !p.ends_with('/')),
        "changed files must not include trailing-slash directories: {changed:?}"
    );
    Ok(())
}

#[test]
fn unknown_non_ancestor_merge_and_empty_commits_behave_deterministically() -> TestResult {
    let dir = tempdir()?;
    let root = dir.path();
    init_repo(root)?;

    fs::write(root.join("main.rs"), b"v1\n")?;
    run_raw_git(root, &["add", "main.rs"])?;
    run_raw_git(root, &["commit", "-q", "-m", "root"])?;
    let root_sha = run_raw_git(root, &["rev-parse", "HEAD"])?;

    // Missing/pruned 40-hex SHA returns typed `GitError::UnknownRevision`.
    let missing_sha = "deadbeefdeadbeefdeadbeefdeadbeefdeadbeef";
    let err =
        git_commits_since(root, Some(missing_sha), &[], 10).expect_err("expected UnknownRevision");
    assert!(matches!(err, GitError::UnknownRevision(ref rev) if rev == missing_sha));

    // Empty commit has empty `files`.
    run_raw_git(
        root,
        &["commit", "-q", "--allow-empty", "-m", "empty commit"],
    )?;
    let empty_head = git_head_commit(root, &[])?.expect("empty head");
    assert_eq!(empty_head.subject, "empty commit");
    assert_eq!(empty_head.files, Vec::<String>::new());

    // Divergent branch (non-ancestor `base_sha`) + merge commit.
    run_raw_git(root, &["checkout", "-q", "-b", "side", &root_sha])?;
    fs::write(root.join("side.rs"), b"side\n")?;
    run_raw_git(root, &["add", "side.rs"])?;
    run_raw_git(root, &["commit", "-q", "-m", "side work"])?;
    let side_sha = run_raw_git(root, &["rev-parse", "HEAD"])?;

    run_raw_git(root, &["checkout", "-q", "-"])?;
    fs::write(root.join("main.rs"), b"v2\n")?;
    run_raw_git(root, &["add", "main.rs"])?;
    run_raw_git(root, &["commit", "-q", "-m", "main work"])?;

    // Querying from non-ancestor `side_sha..HEAD` lists main-only commits cleanly.
    let from_side = git_commits_since(root, Some(&side_sha), &[], 10)?;
    let subjects: Vec<&str> = from_side.iter().map(|c| c.subject.as_str()).collect();
    assert_eq!(subjects, vec!["main work", "empty commit"]);

    // Merge commit reports files changed against first parent.
    run_raw_git(
        root,
        &["merge", "-q", "--no-ff", "side", "-m", "merge side"],
    )?;
    let merged = git_head_commit(root, &[])?.expect("merge head");
    assert_eq!(merged.subject, "merge side");
    assert_eq!(merged.files, vec!["side.rs".to_owned()]);
    Ok(())
}
