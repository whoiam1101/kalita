/*!
 * Integration tests for `kalita_host::transcript` I/O and structural bounds:
 * atomic `renameat` writes with `0600` permissions, symlink replacement,
 * write-failure temp-file cleanup, `O_NOFOLLOW` + regular-file reads (missing,
 * symlink, directory, FIFO), byte size caps, and iterative array/object nesting
 * depth caps.
 */
use kalita_core::Json;
use kalita_host::{SessionLayout, TranscriptConfig, TranscriptError, TranscriptMirror};
use serde_json::json;
use std::{
    error::Error,
    fs, io,
    os::unix::fs::{PermissionsExt, symlink},
    path::Path,
    process::Command,
};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

fn mode_bits(path: &Path) -> io::Result<u32> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o7777)
}

fn has_leftover_tmp(work_dir: &Path) -> io::Result<bool> {
    Ok(fs::read_dir(work_dir)?.filter_map(Result::ok).any(|e| {
        e.file_name()
            .to_string_lossy()
            .starts_with(".transcript.tmp.")
    }))
}

#[test]
fn atomic_write_sets_0600_roundtrips_order_and_floats_and_leaves_no_tmp() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "t_roundtrip")?;
    let mirror = TranscriptMirror::new(layout.clone(), TranscriptConfig::default());

    let item0: Json = serde_json::from_str(
        r#"{"role":"user","z_key":1,"a_key":0.30000000000000004,"content":"hello"}"#,
    )?;
    let item1: Json =
        serde_json::from_str(r#"{"role":"assistant","m":1e-17,"b":"ok","content":"hi there"}"#)?;
    let items = vec![item0.clone(), item1.clone()];

    mirror.write(&items)?;
    assert_eq!(mode_bits(&layout.transcript_path())?, 0o600);
    assert!(!has_leftover_tmp(layout.work_dir())?);

    let read_back = mirror.read(&items, true)?;
    assert_eq!(read_back, items);
    assert_eq!(
        serde_json::to_string(&read_back[0])?,
        serde_json::to_string(&item0)?
    );
    assert_eq!(
        serde_json::to_string(&read_back[1])?,
        serde_json::to_string(&item1)?
    );
    Ok(())
}

#[test]
fn atomic_write_replaces_symlink_and_cleans_up_tmp_on_rename_failure() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "t_sym_write")?;
    let mirror = TranscriptMirror::new(layout.clone(), TranscriptConfig::default());

    let outside = dir.path().join("outside_secret.txt");
    fs::write(&outside, b"do-not-overwrite")?;
    symlink(&outside, layout.transcript_path())?;

    let items = vec![json!({"role": "user", "content": "safe"})];
    mirror.write(&items)?;

    // Target untouched; transcript.json is now a regular 0600 file.
    assert_eq!(fs::read(&outside)?, b"do-not-overwrite");
    let meta = fs::symlink_metadata(layout.transcript_path())?;
    assert!(meta.file_type().is_file());
    assert!(!meta.file_type().is_symlink());
    assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
    assert_eq!(mirror.read(&items, true)?, items);

    // Place a directory at transcript.json so renameat fails; verify no temp files leak.
    fs::remove_file(layout.transcript_path())?;
    fs::create_dir(layout.transcript_path())?;
    assert!(mirror.write(&items).is_err());
    assert!(!has_leftover_tmp(layout.work_dir())?);
    Ok(())
}

#[test]
fn read_rejects_missing_symlink_directory_fifo_invalid_json_and_non_array() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "t_reject_fs")?;
    let mirror = TranscriptMirror::new(layout.clone(), TranscriptConfig::default());

    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::Missing)
    ));

    let outside = dir.path().join("outside.json");
    fs::write(&outside, b"[]")?;
    symlink(&outside, layout.transcript_path())?;
    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::Symlink)
    ));
    fs::remove_file(layout.transcript_path())?;

    symlink(dir.path().join("dangling.json"), layout.transcript_path())?;
    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::Symlink)
    ));
    fs::remove_file(layout.transcript_path())?;

    fs::create_dir(layout.transcript_path())?;
    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::NotRegularFile)
    ));
    fs::remove_dir(layout.transcript_path())?;

    // FIFO occupying transcript.json must not block and must return NotRegularFile.
    assert!(
        Command::new("mkfifo")
            .arg(layout.transcript_path())
            .status()?
            .success()
    );
    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::NotRegularFile)
    ));
    fs::remove_file(layout.transcript_path())?;

    fs::write(layout.transcript_path(), b"[not valid json")?;
    assert!(matches!(
        mirror.read(&[], true),
        Err(TranscriptError::InvalidJson(_))
    ));

    for non_array in [b"{}".as_slice(), b"\"hello\"", b"42", b"true", b"null"] {
        fs::write(layout.transcript_path(), non_array)?;
        assert!(matches!(
            mirror.read(&[], true),
            Err(TranscriptError::NotArray)
        ));
    }
    Ok(())
}

#[test]
fn read_enforces_exact_byte_size_and_iterative_array_and_object_depth_caps() -> TestResult {
    let dir = tempdir()?;
    let layout = SessionLayout::prepare(dir.path(), "t_caps")?;

    // Size cap: exact boundary passes, +1 byte fails.
    let payload = br#"[{"role":"assistant","content":"ok"}]"#;
    let exact_mirror = TranscriptMirror::new(
        layout.clone(),
        TranscriptConfig {
            max_bytes: payload.len(),
            max_depth: 16,
        },
    );
    fs::write(layout.transcript_path(), payload)?;
    assert_eq!(exact_mirror.read(&[], true)?.len(), 1);

    let mut over_payload = payload.to_vec();
    over_payload.push(b'\n');
    fs::write(layout.transcript_path(), &over_payload)?;
    assert!(matches!(
        exact_mirror.read(&[], true),
        Err(TranscriptError::TooLarge { max_bytes }) if max_bytes == payload.len()
    ));

    let depth_mirror = TranscriptMirror::new(
        layout.clone(),
        TranscriptConfig {
            max_bytes: 128 * 1024,
            max_depth: 5,
        },
    );

    // Array nesting: depth 5 passes, 6 and 10,000 fail without stack overflow.
    fs::write(
        layout.transcript_path(),
        format!("{}{}", "[".repeat(5), "]".repeat(5)),
    )?;
    assert!(depth_mirror.read(&[], true).is_ok());
    fs::write(
        layout.transcript_path(),
        format!("{}{}", "[".repeat(6), "]".repeat(6)),
    )?;
    assert!(matches!(
        depth_mirror.read(&[], true),
        Err(TranscriptError::TooDeep { max_depth: 5 })
    ));
    fs::write(
        layout.transcript_path(),
        format!("{}{}", "[".repeat(10_000), "]".repeat(10_000)),
    )?;
    assert!(matches!(
        depth_mirror.read(&[], true),
        Err(TranscriptError::TooDeep { max_depth: 5 })
    ));

    // Object nesting inside root array: depth 5 passes, 6 and 10,000 fail without stack overflow.
    let obj_depth_5 = format!("[{}0{}]", r#"{"a":"#.repeat(4), "}".repeat(4));
    fs::write(layout.transcript_path(), &obj_depth_5)?;
    assert!(depth_mirror.read(&[], true).is_ok());

    let obj_depth_6 = format!("[{}0{}]", r#"{"a":"#.repeat(5), "}".repeat(5));
    fs::write(layout.transcript_path(), &obj_depth_6)?;
    assert!(matches!(
        depth_mirror.read(&[], true),
        Err(TranscriptError::TooDeep { max_depth: 5 })
    ));

    let obj_depth_10k = format!("[{}0{}]", r#"{"a":"#.repeat(10_000), "}".repeat(10_000));
    fs::write(layout.transcript_path(), &obj_depth_10k)?;
    assert!(matches!(
        depth_mirror.read(&[], true),
        Err(TranscriptError::TooDeep { max_depth: 5 })
    ));

    // Brackets and escaped quotes/backslashes inside strings do NOT count toward nesting depth.
    let string_brackets = r#"["[[[[[[{{{{{{", "escaped \"[[[[[[", "trailing backslash \\", "ok"]"#;
    fs::write(layout.transcript_path(), string_brackets)?;
    assert_eq!(depth_mirror.read(&[], true)?.len(), 4);
    Ok(())
}
