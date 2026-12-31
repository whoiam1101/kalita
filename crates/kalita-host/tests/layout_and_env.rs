/*!
 * Integration tests for `kalita_host::layout` and `kalita_host::env`:
 * per-session directories, `0700`/`0600` permissions, session-ID validation,
 * symlink and negative-path rejection, relative-root normalization, and
 * deterministic `key_env` scrubbing.
 */
use kalita_core::{
    Call, out_name,
    ports::{Cancel, Executor, Exit},
};
use kalita_host::{BashRunner, RunnerConfig, SessionLayout, scrub_key_env, validate_session_id};
use std::{
    fs,
    io::{self, Read, Seek, SeekFrom},
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
    sync::{Arc, atomic::AtomicBool},
    time::Duration,
};
use tempfile::tempdir;

fn mode_bits(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

#[test]
fn prepare_creates_per_session_layout_with_0700_and_no_singletons() -> io::Result<()> {
    let dir = tempdir()?;
    let root = dir.path();

    // Pre-create `.kalita` with overly permissive mode to prove `prepare` tightens it.
    let dot_kalita = root.join(".kalita");
    fs::create_dir(&dot_kalita)?;
    fs::set_permissions(&dot_kalita, fs::Permissions::from_mode(0o755))?;

    let s1 = SessionLayout::prepare(root, "sess_01-alpha")?;
    let s2 = SessionLayout::prepare(root, "sess_02-beta")?;

    assert_eq!(s1.session_id(), "sess_01-alpha");
    assert_eq!(s1.project_root(), root);
    assert_ne!(s1.home_dir(), s2.home_dir());
    assert_ne!(s1.work_dir(), s2.work_dir());

    // No hardcoded singleton `.kalita/home` or `.kalita/work`.
    assert!(!dot_kalita.join("home").exists());
    assert!(!dot_kalita.join("work").exists());

    for path in [
        dot_kalita.as_path(),
        &dot_kalita.join("sessions"),
        s1.session_dir(),
        s1.home_dir(),
        s1.work_dir(),
        s1.out_dir(),
        s2.session_dir(),
        s2.home_dir(),
        s2.work_dir(),
        s2.out_dir(),
    ] {
        assert_eq!(
            mode_bits(path)?,
            0o700,
            "expected 0700 on {}",
            path.display()
        );
    }
    Ok(())
}

#[test]
fn prepare_rejects_bad_root_invalid_id_and_regular_file_components() -> io::Result<()> {
    let dir = tempdir()?;

    // Missing project_root.
    assert!(SessionLayout::prepare(dir.path().join("does_not_exist"), "s1").is_err());

    // Regular file as project_root.
    let file_root = dir.path().join("not_a_dir");
    fs::write(&file_root, b"x")?;
    assert!(SessionLayout::prepare(&file_root, "s1").is_err());

    // Invalid session_id passed directly to prepare.
    assert!(SessionLayout::prepare(dir.path(), "../escape").is_err());

    // Regular file occupying any session directory component is rejected.
    let components: [&[&str]; 6] = [
        &[".kalita"],
        &[".kalita", "sessions"],
        &[".kalita", "sessions", "s1"],
        &[".kalita", "sessions", "s1", "home"],
        &[".kalita", "sessions", "s1", "work"],
        &[".kalita", "sessions", "s1", "work", "out"],
    ];
    for chain in components {
        let sub = tempdir()?;
        let mut parent = sub.path().to_path_buf();
        for part in &chain[..chain.len() - 1] {
            parent = parent.join(part);
            fs::create_dir(&parent)?;
        }
        let blocker = parent.join(chain[chain.len() - 1]);
        fs::write(&blocker, b"file")?;
        assert!(
            SessionLayout::prepare(sub.path(), "s1").is_err(),
            "expected regular file at {} to be rejected",
            blocker.display()
        );
    }
    Ok(())
}

#[test]
fn validate_session_id_rejects_unsafe_inputs() {
    let invalid = [
        "",
        ".",
        "..",
        ".hidden",
        "..hidden",
        "a/b",
        "a\\b",
        "a\0b",
        "a b",
        "a.b",
        "../escape",
        "sess:1",
    ];
    for id in invalid {
        assert!(
            validate_session_id(id).is_err(),
            "expected session id {id:?} to be rejected"
        );
    }

    let too_long = "a".repeat(129);
    assert!(validate_session_id(&too_long).is_err());

    for valid in [
        "s1",
        "session_01",
        "550e8400-e29b-41d4-a716-446655440000",
        "A-Z_0-9",
    ] {
        assert!(
            validate_session_id(valid).is_ok(),
            "expected session id {valid:?} to be accepted"
        );
    }
}

#[test]
fn prepare_refuses_symlinks_on_every_session_component() -> io::Result<()> {
    let components: [&[&str]; 6] = [
        &[".kalita"],
        &[".kalita", "sessions"],
        &[".kalita", "sessions", "s1"],
        &[".kalita", "sessions", "s1", "home"],
        &[".kalita", "sessions", "s1", "work"],
        &[".kalita", "sessions", "s1", "work", "out"],
    ];

    for chain in components {
        let dir = tempdir()?;
        let target = dir.path().join("outside");
        fs::create_dir(&target)?;

        let mut parent = dir.path().to_path_buf();
        for part in &chain[..chain.len() - 1] {
            parent = parent.join(part);
            fs::create_dir(&parent)?;
        }
        let link_path = parent.join(chain[chain.len() - 1]);
        symlink(&target, &link_path)?;

        let err = SessionLayout::prepare(dir.path(), "s1");
        assert!(
            err.is_err(),
            "expected symlink at {} to be rejected",
            link_path.display()
        );
    }
    Ok(())
}

#[test]
fn create_out_file_sets_0600_rejects_dups_traversal_and_symlinks() -> io::Result<()> {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "s1")?;

    let call = Call {
        id: "c1".to_owned(),
        command: Ok("echo hi".to_owned()),
        timeout_s: None,
        label: Some("cargo test".to_owned()),
    };
    let rel = out_name(7, &call);
    assert!(rel.starts_with("out/"));

    let _file = layout.create_out_file(&rel)?;
    let created = layout.work_dir().join(&rel);
    assert_eq!(mode_bits(&created)?, 0o600);

    // O_EXCL refuses recreating an existing output file.
    assert!(layout.create_out_file(&rel).is_err());

    // Bare filename works too.
    let _bare = layout.create_out_file("0008_bare.txt")?;
    assert_eq!(mode_bits(&layout.out_dir().join("0008_bare.txt"))?, 0o600);

    // Pre-existing symlink (existing target and dangling target) at `work/out/<name>` is refused.
    let outside_file = dir.path().join("outside.txt");
    fs::write(&outside_file, b"keep")?;
    symlink(&outside_file, layout.out_dir().join("0009_live_link.txt"))?;
    assert!(layout.create_out_file("out/0009_live_link.txt").is_err());
    assert_eq!(fs::read(&outside_file)?, b"keep");

    let missing_target = dir.path().join("dangling_target.txt");
    symlink(&missing_target, layout.out_dir().join("0010_dangling.txt"))?;
    assert!(layout.create_out_file("out/0010_dangling.txt").is_err());
    assert!(!missing_target.exists());

    // Invalid names rejected.
    for bad in [
        "",
        "out/",
        ".hidden",
        "out/.hidden",
        "../escape.txt",
        "out/../escape.txt",
        "sub/file.txt",
        "out/sub/file.txt",
        "bad\0name.txt",
        "bad name.txt",
    ] {
        assert!(
            layout.create_out_file(bad).is_err(),
            "expected out name {bad:?} to be rejected"
        );
    }

    // Replacing `work/out` with a symlink after prepare is refused.
    let outside = dir.path().join("outside");
    fs::create_dir(&outside)?;
    fs::remove_dir_all(layout.out_dir())?;
    symlink(&outside, layout.out_dir())?;
    assert!(layout.create_out_file("out/0011_sym.txt").is_err());
    Ok(())
}

#[test]
fn scrub_key_env_strips_configured_vars_on_direct_command() -> io::Result<()> {
    let mut cmd = Command::new("bash");
    cmd.arg("-c")
        .arg(
            "printf '%s|%s|%s' \"${SECRET_A:-unset}\" \"${SECRET_B:-unset}\" \"${KEEP_ME:-unset}\"",
        )
        .env("SECRET_A", "top-secret-1")
        .env("SECRET_B", "top-secret-2")
        .env("KEEP_ME", "visible");
    scrub_key_env(&mut cmd, ["SECRET_A", "", "SECRET_B"]);
    let output = cmd.output()?;
    assert!(output.status.success());
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "unset|unset|visible"
    );
    Ok(())
}

#[test]
fn runner_scrubs_inherited_key_env_and_resolves_relative_project_root() -> io::Result<()> {
    let dir = tempdir()?;
    let exe = std::env::current_exe()?;
    let output = Command::new(exe)
        .arg("--exact")
        .arg("runner_env_and_relative_root_helper")
        .arg("--nocapture")
        .current_dir(dir.path())
        .env("KALITA_RUN_ENV_HELPER", "1")
        .env("KALITA_TEST_SECRET", "top-secret-value")
        .output()?;
    assert!(
        output.status.success(),
        "helper subprocess failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    Ok(())
}

#[test]
fn runner_env_and_relative_root_helper() -> io::Result<()> {
    if std::env::var_os("KALITA_RUN_ENV_HELPER").is_none() {
        return Ok(());
    }

    fs::create_dir_all("nested/project")?;
    let layout = SessionLayout::prepare("nested/project", "rel_sess")?;
    assert!(layout.project_root().is_absolute());
    assert!(layout.session_dir().is_absolute());
    assert!(layout.home_dir().is_absolute());
    assert!(layout.work_dir().is_absolute());
    assert!(layout.out_dir().is_absolute());

    let cancel: Cancel = Arc::new(AtomicBool::new(false));
    let probe = "orig_pwd=\"$PWD\"; cd / && test -d \"$HOME\" && test -d \"$KALITA_WORK\" && \
                 printf '%s\\n%s\\n%s\\n%s\\n' \"$HOME\" \"$KALITA_WORK\" \"$orig_pwd\" \"${KALITA_TEST_SECRET:-unset}\"";

    // Without scrubbing, the explicitly injected inherited variable is visible.
    let plain = BashRunner::new(layout.clone(), RunnerConfig::default());
    let mut out_plain = layout.create_out_file("out/0001_plain.txt")?;
    assert_eq!(
        plain.run(
            probe,
            Duration::from_secs(5),
            out_plain.try_clone()?,
            &cancel
        )?,
        Exit::Code(0)
    );
    out_plain.seek(SeekFrom::Start(0))?;
    let mut plain_text = String::new();
    out_plain.read_to_string(&mut plain_text)?;
    let plain_lines: Vec<&str> = plain_text.lines().collect();
    assert_eq!(plain_lines.len(), 4);
    assert_eq!(plain_lines[3], "top-secret-value");

    // With scrubbing, `KALITA_TEST_SECRET` is stripped while `$HOME` and `$KALITA_WORK` stay absolute.
    let scrubbed = BashRunner::new(
        layout.clone(),
        RunnerConfig {
            key_env: vec!["KALITA_TEST_SECRET".to_owned()],
            ..RunnerConfig::default()
        },
    );
    let mut out_scrubbed = layout.create_out_file("out/0002_scrubbed.txt")?;
    assert_eq!(
        scrubbed.run(
            probe,
            Duration::from_secs(5),
            out_scrubbed.try_clone()?,
            &cancel,
        )?,
        Exit::Code(0)
    );
    out_scrubbed.seek(SeekFrom::Start(0))?;
    let mut text = String::new();
    out_scrubbed.read_to_string(&mut text)?;
    let lines: Vec<&str> = text.lines().collect();
    assert_eq!(lines.len(), 4);
    assert_eq!(Path::new(lines[0]), layout.home_dir());
    assert_eq!(Path::new(lines[1]), layout.work_dir());
    assert_eq!(
        fs::canonicalize(lines[2])?,
        fs::canonicalize(layout.project_root())?
    );
    assert_eq!(lines[3], "unset");
    Ok(())
}

#[test]
fn open_out_read_allows_regular_file_and_rejects_traversal_symlinks_fifo_and_dirs() -> io::Result<()>
{
    use std::io::Write;

    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "out_read_test")?;

    // Normal regular file under `out/<single-component>`.
    let mut created = layout.create_out_file("out/0001-echo.txt")?;
    created.write_all(b"hello output\n")?;
    drop(created);

    let mut opened = layout.open_out_read("out/0001-echo.txt")?;
    let mut buf = String::new();
    opened.read_to_string(&mut buf)?;
    assert_eq!(buf, "hello output\n");

    // Reject missing `out/` prefix, traversal, leading `/`, extra `/`, dotfile, and NUL.
    for bad in [
        "0001-echo.txt",
        "out/",
        "out/.",
        "out/..",
        "out/../transcript.json",
        "out/sub/file.txt",
        "out/out/0001-echo.txt",
        "/out/0001-echo.txt",
        "out/.hidden",
        "out/bad\0name",
    ] {
        let err = layout
            .open_out_read(bad)
            .expect_err("invalid out_rel must be rejected");
        assert_eq!(
            err.kind(),
            io::ErrorKind::InvalidInput,
            "expected InvalidInput for {bad:?}, got {err:?}"
        );
    }

    // Refuse symlink inside `work/out/`.
    let outside = dir.path().join("secret.txt");
    fs::write(&outside, b"secret")?;
    symlink(&outside, layout.out_dir().join("link.txt"))?;
    let sym_err = layout
        .open_out_read("out/link.txt")
        .expect_err("symlink target must be refused");
    assert_eq!(sym_err.kind(), io::ErrorKind::InvalidInput);

    // Refuse directory inside `work/out/`.
    fs::create_dir(layout.out_dir().join("subdir"))?;
    let dir_err = layout
        .open_out_read("out/subdir")
        .expect_err("directory must be refused");
    assert_eq!(dir_err.kind(), io::ErrorKind::InvalidInput);

    // Refuse FIFO inside `work/out/` (created via portable `mkfifo`, never blocks).
    let fifo_path = layout.out_dir().join("pipe.fifo");
    let status = Command::new("mkfifo").arg(&fifo_path).status()?;
    assert!(status.success(), "mkfifo failed");
    let fifo_err = layout
        .open_out_read("out/pipe.fifo")
        .expect_err("FIFO must be refused");
    assert_eq!(fifo_err.kind(), io::ErrorKind::InvalidInput);

    // Missing file returns NotFound.
    let missing_err = layout
        .open_out_read("out/does-not-exist.txt")
        .expect_err("missing output file must fail");
    assert_eq!(missing_err.kind(), io::ErrorKind::NotFound);

    // Replacing intermediate `work/out` with a symlink is refused with InvalidInput.
    let sym_dir = tempdir()?;
    let sym_layout = SessionLayout::prepare(sym_dir.path(), "out_symlink_dir")?;
    let external_out = sym_dir.path().join("external_out");
    fs::create_dir(&external_out)?;
    fs::write(external_out.join("0001.txt"), b"leaked")?;
    fs::remove_dir(sym_layout.out_dir())?;
    symlink(&external_out, sym_layout.out_dir())?;
    let dir_sym_err = sym_layout
        .open_out_read("out/0001.txt")
        .expect_err("symlinked work/out directory must be refused");
    assert_eq!(dir_sym_err.kind(), io::ErrorKind::InvalidInput);
    Ok(())
}
