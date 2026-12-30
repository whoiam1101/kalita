/*!
 * Security hardening integration tests for `install.sh`: bad latest redirects,
 * missing checksum tools, download failures, SHA-256 mismatches and malformed
 * sums, symlink/non-directory/traversal bypasses, and malicious tarball entries
 * rejected before extraction.
 */
mod installer_support;

use installer_support::{
    MockEnv, RELEASE_BASE, RunOptions, VERSION, archive_name, assert_https_curl_flags,
    create_tarball, sha256_file,
};
use std::{
    env,
    error::Error,
    fs,
    os::unix::fs::{PermissionsExt, symlink},
    path::{Path, PathBuf},
    process::Command,
};
use tempfile::TempDir;

fn find_system_tool(name: &str) -> Result<PathBuf, Box<dyn Error>> {
    for dir in env::split_paths(&env::var_os("PATH").unwrap_or_default()) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Ok(candidate);
        }
    }
    Err(format!("required system tool not found on PATH: {name}").into())
}

fn write_custom_tarball_and_sums(
    env: &MockEnv,
    archive_path: &Path,
    archive_file: &str,
) -> Result<(), Box<dyn Error>> {
    let ver_dir = env.version_fixture_dir(VERSION)?;
    let digest = sha256_file(archive_path)?;
    fs::write(
        ver_dir.join("SHA256SUMS"),
        format!("{digest}  {archive_file}\n"),
    )?;
    Ok(())
}

#[test]
fn installer_rejects_bad_latest_redirects() -> Result<(), Box<dyn Error>> {
    let bad_redirects = [
        (
            "https://evil.example/whoiam1101/kalita/releases/tag/v0.5.0",
            "unexpected redirect URL",
        ),
        (
            "http://github.com/whoiam1101/kalita/releases/tag/v0.5.0",
            "unexpected redirect URL",
        ),
        (
            &format!("{RELEASE_BASE}/tag/v0.5.0?foo=bar"),
            "resolved invalid release tag",
        ),
        (
            &format!("{RELEASE_BASE}/tag/not-semver"),
            "resolved invalid release tag",
        ),
    ];

    for (url, expected_err) in bad_redirects {
        let env = MockEnv::new()?;
        let out = env.run_with_options(
            &[],
            &RunOptions {
                latest_url: url,
                ..RunOptions::default()
            },
        )?;
        assert!(!out.status.success(), "expected failure for redirect {url}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected_err), "url={url}, stderr={stderr}");
        let calls = env.curl_invocations()?;
        assert_eq!(calls.len(), 1);
        assert_https_curl_flags(&calls[0]);
        env.assert_tmpdir_empty()?;
    }
    Ok(())
}

#[test]
fn installer_fails_closed_when_checksum_tools_missing() -> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let stripped_bin = env.root_path().join("stripped_bin");
    fs::create_dir_all(&stripped_bin)?;
    symlink(env.mock_bin.join("curl"), stripped_bin.join("curl"))?;
    symlink(find_system_tool("tar")?, stripped_bin.join("tar"))?;
    symlink(find_system_tool("uname")?, stripped_bin.join("uname"))?;

    let out = env.run_with_options(
        &["--version", VERSION],
        &RunOptions {
            path_override: Some(stripped_bin.to_string_lossy().into_owned()),
            ..RunOptions::default()
        },
    )?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(
        stderr.contains("neither sha256sum nor shasum"),
        "stderr={stderr}"
    );
    env.assert_no_curl_invocations()?;
    env.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_fails_closed_on_download_failure_preserving_existing_binary()
-> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let archive = env.seed_valid_release(VERSION, b"new-binary")?;

    let install_dir = env.home.join(".local/bin");
    fs::create_dir_all(&install_dir)?;
    let dest = install_dir.join("kalita");
    fs::write(&dest, b"existing-binary")?;

    let out = env.run_with_options(
        &["--version", VERSION],
        &RunOptions {
            fail_file: Some(&archive),
            ..RunOptions::default()
        },
    )?;
    assert!(!out.status.success());
    let stderr = String::from_utf8_lossy(&out.stderr);
    assert!(stderr.contains("failed to download"), "stderr={stderr}");
    assert_eq!(fs::read(&dest)?, b"existing-binary");
    env.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_fails_closed_on_sha256_mismatch_and_malformed_sums() -> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let archive = env.seed_valid_release(VERSION, b"new-binary")?;
    let ver_dir = env.version_fixture_dir(VERSION)?;
    let valid_line = fs::read_to_string(ver_dir.join("SHA256SUMS"))?;

    let install_dir = env.home.join(".local/bin");
    fs::create_dir_all(&install_dir)?;
    let dest = install_dir.join("kalita");
    fs::write(&dest, b"existing-good-binary")?;

    let cases = [
        (
            format!("{}  {archive}\n", "0".repeat(64)),
            "SHA-256 checksum mismatch",
        ),
        (
            format!("{}  other-file.tar.gz\n", "a".repeat(64)),
            "must contain exactly one entry",
        ),
        (
            format!("short-hex  {archive}\n"),
            "malformed SHA256SUMS entry",
        ),
        (
            format!("{}  {archive}\n", "g".repeat(64)),
            "malformed SHA256SUMS digest",
        ),
        (
            format!("{valid_line}{valid_line}"),
            "must contain exactly one entry",
        ),
    ];

    for (sums, expected_err) in cases {
        fs::write(ver_dir.join("SHA256SUMS"), sums)?;
        let out = env.run_installer(&["--version", VERSION])?;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains(expected_err), "stderr={stderr}");
        assert_eq!(fs::read(&dest)?, b"existing-good-binary");
        env.assert_tmpdir_empty()?;
    }
    Ok(())
}

#[test]
fn installer_refuses_symlink_destination_non_dir_install_dir_and_dir_destination()
-> Result<(), Box<dyn Error>> {
    // 1. Symlink destination ~/.local/bin/kalita -> external_file.
    let env1 = MockEnv::new()?;
    env1.seed_valid_release(VERSION, b"replacement")?;
    let outside = TempDir::new()?;
    let external_file = outside.path().join("external.bin");
    fs::write(&external_file, b"untouched-external")?;
    fs::create_dir_all(env1.home.join(".local/bin"))?;
    let dest1 = env1.home.join(".local/bin/kalita");
    symlink(&external_file, &dest1)?;

    let out1 = env1.run_installer(&["--version", VERSION])?;
    assert!(!out1.status.success());
    assert!(String::from_utf8_lossy(&out1.stderr).contains("symlink destination"));
    assert!(fs::symlink_metadata(&dest1)?.file_type().is_symlink());
    assert_eq!(fs::read(&external_file)?, b"untouched-external");
    env1.assert_no_curl_invocations()?;

    // 2. Regular file at --install-dir.
    let env2 = MockEnv::new()?;
    let blocking_file = env2.root_path().join("not_a_dir");
    fs::write(&blocking_file, b"file-content")?;
    let out2 = env2.run_installer(&[
        "--version",
        VERSION,
        "--install-dir",
        &blocking_file.to_string_lossy(),
    ])?;
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("not a directory"));
    assert_eq!(fs::read(&blocking_file)?, b"file-content");
    env2.assert_no_curl_invocations()?;

    // 3. Directory at destination kalita/.
    let env3 = MockEnv::new()?;
    let dir_dest = env3.home.join(".local/bin/kalita");
    fs::create_dir_all(&dir_dest)?;
    let out3 = env3.run_installer(&["--version", VERSION])?;
    assert!(!out3.status.success());
    assert!(String::from_utf8_lossy(&out3.stderr).contains("directory destination"));
    assert!(dir_dest.is_dir());
    env3.assert_no_curl_invocations()?;
    Ok(())
}

#[test]
fn installer_refuses_symlink_dirs_parents_home_and_path_bypasses() -> Result<(), Box<dyn Error>> {
    // 1. ~/.local/bin -> external_dir.
    let env1 = MockEnv::new()?;
    let outside1 = TempDir::new()?;
    fs::create_dir_all(env1.home.join(".local"))?;
    symlink(outside1.path(), env1.home.join(".local/bin"))?;
    let out1 = env1.run_installer(&["--version", VERSION])?;
    assert!(!out1.status.success());
    assert!(String::from_utf8_lossy(&out1.stderr).contains("symlink"));
    assert!(!outside1.path().join("kalita").exists());
    env1.assert_no_curl_invocations()?;

    // 2. ~/.local -> external_dir.
    let env2 = MockEnv::new()?;
    let outside2 = TempDir::new()?;
    symlink(outside2.path(), env2.home.join(".local"))?;
    let out2 = env2.run_installer(&["--version", VERSION])?;
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("symlink"));
    assert!(!outside2.path().join("bin").exists());
    env2.assert_no_curl_invocations()?;

    // 3. Symlinked $HOME.
    let env3 = MockEnv::new()?;
    let real_home = TempDir::new()?;
    let sym_home = env3.root_path().join("sym_home");
    symlink(real_home.path(), &sym_home)?;
    let out3 = env3.run_with_options(
        &["--version", VERSION],
        &RunOptions {
            home: Some(&sym_home),
            ..RunOptions::default()
        },
    )?;
    assert!(!out3.status.success());
    assert!(String::from_utf8_lossy(&out3.stderr).contains("symlink"));
    assert!(!real_home.path().join(".local").exists());
    env3.assert_no_curl_invocations()?;

    // 4. --install-dir bypasses: sym/./., sym//bin, abs & rel sym/existing_sub/bin.
    let env4 = MockEnv::new()?;
    let outside4 = TempDir::new()?;
    fs::create_dir_all(outside4.path().join("existing_sub"))?;
    let sym_dir = env4.root_path().join("sym");
    symlink(outside4.path(), &sym_dir)?;

    let abs_bypasses = [
        (format!("{}/./.", sym_dir.display()), "'.' or '..'"),
        (format!("{}//bin", sym_dir.display()), "symlink"),
        (format!("{}/existing_sub/bin", sym_dir.display()), "symlink"),
    ];
    for (dir_arg, expected_err) in abs_bypasses {
        let out = env4.run_installer(&["--version", VERSION, "--install-dir", &dir_arg])?;
        assert!(!out.status.success(), "expected failure for {dir_arg}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "dir={dir_arg}, stderr={stderr}"
        );
    }

    let out_rel = env4.run_with_options(
        &[
            "--version",
            VERSION,
            "--install-dir",
            "sym/existing_sub/bin",
        ],
        &RunOptions {
            cwd: Some(env4.root_path()),
            ..RunOptions::default()
        },
    )?;
    assert!(!out_rel.status.success());
    assert!(String::from_utf8_lossy(&out_rel.stderr).contains("symlink"));
    assert!(!outside4.path().join("existing_sub/bin").exists());
    env4.assert_no_curl_invocations()?;
    env4.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_refuses_malicious_tarballs_before_extraction() -> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let install_dir = env.home.join(".local/bin");
    fs::create_dir_all(&install_dir)?;
    let dest = install_dir.join("kalita");
    fs::write(&dest, b"existing-binary")?;

    let ver_dir = env.version_fixture_dir(VERSION)?;
    let archive = archive_name(VERSION);
    let archive_path = ver_dir.join(&archive);

    // 1. Symlink `kalita` inside tarball.
    let stage1 = TempDir::new()?;
    let decoy = TempDir::new()?;
    let target = decoy.path().join("target.bin");
    fs::write(&target, b"decoy-data")?;
    symlink(&target, stage1.path().join("kalita"))?;
    create_tarball(stage1.path(), &archive_path, &["kalita"])?;
    write_custom_tarball_and_sums(&env, &archive_path, &archive)?;
    let out1 = env.run_installer(&["--version", VERSION])?;
    assert!(!out1.status.success());
    assert!(String::from_utf8_lossy(&out1.stderr).contains("regular file"));
    assert_eq!(fs::read(&dest)?, b"existing-binary");
    env.assert_tmpdir_empty()?;

    // 2. Extra file alongside `kalita`.
    let stage2 = TempDir::new()?;
    fs::write(stage2.path().join("kalita"), b"bin")?;
    fs::set_permissions(
        stage2.path().join("kalita"),
        fs::Permissions::from_mode(0o755),
    )?;
    fs::write(stage2.path().join("extra.txt"), b"extra")?;
    create_tarball(stage2.path(), &archive_path, &["kalita", "extra.txt"])?;
    write_custom_tarball_and_sums(&env, &archive_path, &archive)?;
    let out2 = env.run_installer(&["--version", VERSION])?;
    assert!(!out2.status.success());
    assert!(String::from_utf8_lossy(&out2.stderr).contains("strictly one entry"));
    assert_eq!(fs::read(&dest)?, b"existing-binary");
    env.assert_tmpdir_empty()?;

    // 3. Non-`kalita` symlink entry.
    let stage3 = TempDir::new()?;
    symlink(&target, stage3.path().join("evil_link"))?;
    create_tarball(stage3.path(), &archive_path, &["evil_link"])?;
    write_custom_tarball_and_sums(&env, &archive_path, &archive)?;
    let out3 = env.run_installer(&["--version", VERSION])?;
    assert!(!out3.status.success());
    assert!(String::from_utf8_lossy(&out3.stderr).contains("unexpected entry"));
    assert_eq!(fs::read(&dest)?, b"existing-binary");
    env.assert_tmpdir_empty()?;

    // 4. `../escape` path traversal entry.
    let stage4 = TempDir::new()?;
    let nested = stage4.path().join("sub");
    fs::create_dir_all(&nested)?;
    fs::write(stage4.path().join("escape"), b"escaped")?;
    let tar_out = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-P")
        .arg("-C")
        .arg(&nested)
        .arg("-czf")
        .arg(&archive_path)
        .arg("../escape")
        .output()?;
    assert!(tar_out.status.success());
    let listed = Command::new("tar")
        .arg("-tzf")
        .arg(&archive_path)
        .output()?;
    assert!(
        String::from_utf8_lossy(&listed.stdout).contains("../escape"),
        "expected ../escape entry in tar fixture"
    );
    write_custom_tarball_and_sums(&env, &archive_path, &archive)?;
    let out4 = env.run_installer(&["--version", VERSION])?;
    assert!(!out4.status.success());
    assert!(String::from_utf8_lossy(&out4.stderr).contains("unexpected entry"));
    assert_eq!(fs::read(&dest)?, b"existing-binary");
    env.assert_tmpdir_empty()?;
    Ok(())
}
