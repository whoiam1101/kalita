/*!
 * Integration tests for `kalita_host::anchor`: FD-pinned SHA-256 hashing of
 * project-relative regular files, boundary size checks, symlink refusal at leaf
 * and intermediate directories, FIFO/directory non-regular rejection, path
 * traversal and `.kalita/` rejection, and `hash_project_anchors` batching.
 */
use kalita_host::{
    AnchorError, AnchoredFile, DEFAULT_MAX_ANCHOR_BYTES, hash_project_anchors,
    resolve_and_hash_anchor,
};
use sha2::{Digest, Sha256};
use std::{collections::BTreeMap, error::Error, fs, os::unix::fs::symlink, process::Command};
use tempfile::tempdir;

type TestResult = Result<(), Box<dyn Error>>;

const SHA256_EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
const SHA256_HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

#[test]
fn hashes_nested_regular_and_empty_files_at_exact_size_boundary() -> TestResult {
    let dir = tempdir()?;
    fs::create_dir_all(dir.path().join("src/sub"))?;
    fs::write(dir.path().join("src/sub/hello.txt"), b"hello")?;
    fs::write(dir.path().join("empty.txt"), b"")?;

    let anchored = resolve_and_hash_anchor(dir.path(), "src/sub/hello.txt", 5)?;
    assert_eq!(
        anchored,
        AnchoredFile {
            path: "src/sub/hello.txt".to_owned(),
            sha256: SHA256_HELLO.to_owned(),
            bytes: 5,
        }
    );

    let empty = resolve_and_hash_anchor(dir.path(), "empty.txt", 0)?;
    assert_eq!(
        empty,
        AnchoredFile {
            path: "empty.txt".to_owned(),
            sha256: SHA256_EMPTY.to_owned(),
            bytes: 0,
        }
    );

    // Oversized file is rejected before hashing.
    let err =
        resolve_and_hash_anchor(dir.path(), "src/sub/hello.txt", 4).expect_err("expected TooLarge");
    assert!(matches!(err, AnchorError::TooLarge { max: 4, actual: 5 }));
    Ok(())
}

#[test]
fn rejects_invalid_paths_and_kalita_paths_lexically() -> TestResult {
    let dir = tempdir()?;
    fs::create_dir_all(dir.path().join(".kalita/memory"))?;
    fs::write(dir.path().join(".kalita/config.toml"), b"mode = \"auto\"\n")?;

    for bad in [
        "",
        " ",
        " a.txt",
        "a.txt ",
        "/etc/passwd",
        "a\\b.txt",
        "a\0b.txt",
        "a\nb.txt",
        "a\x1b[31mb.txt",
        "a//b.txt",
        "a/",
        ".",
        "..",
        "./a.txt",
        "../outside.txt",
        "a/../b.txt",
        "a/./b.txt",
    ] {
        let err = resolve_and_hash_anchor(dir.path(), bad, DEFAULT_MAX_ANCHOR_BYTES)
            .expect_err(&format!("expected InvalidPath for {bad:?}"));
        assert!(
            matches!(err, AnchorError::InvalidPath { .. }),
            "unexpected error for {bad:?}: {err:?}"
        );
    }

    for kalita_path in [
        ".kalita",
        ".kalita/config.toml",
        ".kalita/memory/snapshot.jsonl",
        ".KALITA/config.toml",
    ] {
        let err = resolve_and_hash_anchor(dir.path(), kalita_path, DEFAULT_MAX_ANCHOR_BYTES)
            .expect_err(&format!("expected ForbiddenKalitaPath for {kalita_path:?}"));
        assert!(
            matches!(err, AnchorError::ForbiddenKalitaPath { .. }),
            "unexpected error for {kalita_path:?}: {err:?}"
        );
    }
    Ok(())
}

#[test]
fn rejects_leaf_and_intermediate_symlinks_without_reading_targets() -> TestResult {
    let dir = tempdir()?;
    let project = dir.path().join("project");
    let outside = dir.path().join("outside");
    fs::create_dir_all(project.join("dir"))?;
    fs::create_dir_all(&outside)?;
    fs::write(outside.join("secret.txt"), b"secret")?;

    symlink(outside.join("secret.txt"), project.join("leaf_link.txt"))?;
    symlink(&outside, project.join("dir/linked_dir"))?;

    let leaf_err = resolve_and_hash_anchor(&project, "leaf_link.txt", DEFAULT_MAX_ANCHOR_BYTES)
        .expect_err("expected Symlink for leaf symlink");
    assert!(matches!(leaf_err, AnchorError::Symlink { .. }));

    let dir_err = resolve_and_hash_anchor(
        &project,
        "dir/linked_dir/secret.txt",
        DEFAULT_MAX_ANCHOR_BYTES,
    )
    .expect_err("expected Symlink for intermediate directory symlink");
    assert!(matches!(dir_err, AnchorError::Symlink { .. }));
    Ok(())
}

#[test]
fn rejects_fifo_directory_file_as_dir_and_missing_files_without_blocking() -> TestResult {
    let dir = tempdir()?;
    fs::create_dir_all(dir.path().join("subdir"))?;
    fs::write(dir.path().join("ok.txt"), b"hello")?;

    let fifo_path = dir.path().join("pipe.fifo");
    let status = Command::new("mkfifo").arg(&fifo_path).status()?;
    assert!(status.success());

    let fifo_err = resolve_and_hash_anchor(dir.path(), "pipe.fifo", DEFAULT_MAX_ANCHOR_BYTES)
        .expect_err("expected NotRegularFile for FIFO");
    assert!(matches!(fifo_err, AnchorError::NotRegularFile { .. }));

    let dir_err = resolve_and_hash_anchor(dir.path(), "subdir", DEFAULT_MAX_ANCHOR_BYTES)
        .expect_err("expected NotRegularFile for directory");
    assert!(matches!(dir_err, AnchorError::NotRegularFile { .. }));

    // Regular file used as an intermediate directory component returns `Io(ENOTDIR)`, not `Symlink`.
    let file_as_dir =
        resolve_and_hash_anchor(dir.path(), "ok.txt/child.txt", DEFAULT_MAX_ANCHOR_BYTES)
            .expect_err("expected Io error when intermediate component is a regular file");
    assert!(matches!(
        file_as_dir,
        AnchorError::Io { ref path, .. } if path == "ok.txt/child.txt"
    ));

    let missing_err = resolve_and_hash_anchor(dir.path(), "missing.rs", DEFAULT_MAX_ANCHOR_BYTES)
        .expect_err("expected NotFound");
    assert!(matches!(missing_err, AnchorError::NotFound { .. }));
    Ok(())
}

#[test]
fn hashes_multi_chunk_file_larger_than_stream_buffer() -> TestResult {
    let dir = tempdir()?;
    let payload: Vec<u8> = (0..20_000usize).map(|i| (i % 251) as u8).collect();
    fs::write(dir.path().join("large.bin"), &payload)?;

    let mut expected_hex = String::with_capacity(64);
    for byte in Sha256::digest(&payload) {
        use std::fmt::Write;
        let _ = write!(&mut expected_hex, "{byte:02x}");
    }

    let anchored = resolve_and_hash_anchor(dir.path(), "large.bin", DEFAULT_MAX_ANCHOR_BYTES)?;
    assert_eq!(anchored.bytes, 20_000);
    assert_eq!(anchored.sha256, expected_hex);
    Ok(())
}

#[test]
fn hash_project_anchors_maps_valid_and_invalid_entries_for_staleness() -> TestResult {
    let dir = tempdir()?;
    fs::write(dir.path().join("ok.txt"), b"hello")?;
    fs::create_dir_all(dir.path().join(".kalita"))?;
    fs::write(dir.path().join(".kalita/config.toml"), b"x")?;

    let map = hash_project_anchors(
        dir.path(),
        [
            "ok.txt".to_owned(),
            "deleted.txt".to_owned(),
            "../escape.txt".to_owned(),
            ".kalita/config.toml".to_owned(),
        ],
        DEFAULT_MAX_ANCHOR_BYTES,
    );

    let expected = BTreeMap::from([
        (".kalita/config.toml".to_owned(), None),
        ("../escape.txt".to_owned(), None),
        ("deleted.txt".to_owned(), None),
        ("ok.txt".to_owned(), Some(SHA256_HELLO.to_owned())),
    ]);
    assert_eq!(map, expected);
    Ok(())
}
