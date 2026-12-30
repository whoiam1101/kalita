/*!
 * Core integration tests for `install.sh`: POSIX syntax verification, pinned
 * HTTPS-only `curl` flag enforcement, latest-tag resolution, CLI/env options,
 * in-place upgrades, `--` end-of-options handling, and pre-`curl` argument
 * validation.
 */
mod installer_support;

use installer_support::{
    MockEnv, RELEASE_BASE, RunOptions, VERSION, assert_https_curl_flags, installer_path,
};
use std::{error::Error, fs, os::unix::fs::PermissionsExt, path::Path, process::Command};

#[test]
fn installer_passes_posix_sh_syntax_check() -> Result<(), Box<dyn Error>> {
    let out = Command::new("/bin/sh")
        .arg("-n")
        .arg(installer_path())
        .output()?;
    assert!(
        out.status.success(),
        "sh -n failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[test]
fn installer_happy_path_pinned_version_verifies_https_mode_and_cleanup()
-> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let payload = b"#!/bin/sh\necho kalita-0.5.0\n";
    let archive = env.seed_valid_release(VERSION, payload)?;

    let out = env.run_installer(&["--version", VERSION])?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8_lossy(&out.stdout);
    let install_dir = env.home.join(".local/bin");
    let dest = install_dir.join("kalita");
    assert!(
        stdout.contains(&format!("Installed kalita {VERSION} to {}", dest.display())),
        "stdout: {stdout}"
    );
    assert!(
        stdout.contains("is not in PATH"),
        "expected PATH hint in stdout: {stdout}"
    );

    let calls = env.curl_invocations()?;
    assert_eq!(calls.len(), 2, "expected archive + SHA256SUMS curl calls");
    for call in &calls {
        assert_https_curl_flags(call);
    }
    assert!(calls[0].contains(&format!("{RELEASE_BASE}/download/{VERSION}/{archive}")));
    assert!(calls[1].contains(&format!("{RELEASE_BASE}/download/{VERSION}/SHA256SUMS")));

    let meta = fs::symlink_metadata(&dest)?;
    assert!(meta.file_type().is_file());
    assert_eq!(meta.permissions().mode() & 0o777, 0o755);
    assert_eq!(fs::read(&dest)?, payload);

    for entry in fs::read_dir(&install_dir)? {
        let name = entry?.file_name();
        assert!(
            !name.to_string_lossy().starts_with(".kalita.tmp."),
            "leftover staging file: {name:?}"
        );
    }
    env.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_resolves_latest_version_over_https() -> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let payload = b"latest-kalita-binary";
    let archive = env.seed_valid_release(VERSION, payload)?;
    let latest_url = format!("{RELEASE_BASE}/tag/{VERSION}");

    let out = env.run_with_options(
        &[],
        &RunOptions {
            latest_url: &latest_url,
            ..RunOptions::default()
        },
    )?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );

    let calls = env.curl_invocations()?;
    assert_eq!(calls.len(), 3, "expected latest + archive + SHA256SUMS");
    for call in &calls {
        assert_https_curl_flags(call);
    }
    assert!(calls[0].contains(&format!("{RELEASE_BASE}/latest")));
    assert!(calls[1].contains(&format!("{RELEASE_BASE}/download/{VERSION}/{archive}")));
    assert!(calls[2].contains(&format!("{RELEASE_BASE}/download/{VERSION}/SHA256SUMS")));
    assert_eq!(fs::read(env.home.join(".local/bin/kalita"))?, payload);
    env.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_supports_install_dir_flags_spaces_trailing_slashes_and_relative_paths()
-> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let payload = b"custom-dir-binary";
    env.seed_valid_release(VERSION, payload)?;

    // `--install-dir <DIR>` with spaces and trailing slashes.
    let spaced_dir = env.root_path().join("my custom dir/bin dir");
    let spaced_arg = format!("{}///", spaced_dir.display());
    let out1 = env.run_installer(&["--version", VERSION, "--install-dir", &spaced_arg])?;
    assert!(
        out1.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out1.stderr)
    );
    assert_eq!(fs::read(spaced_dir.join("kalita"))?, payload);
    env.assert_tmpdir_empty()?;

    // `--install-dir=<DIR>` with relative path and trailing slash.
    let work_cwd = env.root_path().join("work_cwd");
    fs::create_dir_all(&work_cwd)?;
    let out2 = env.run_with_options(
        &[
            &format!("--version={VERSION}"),
            "--install-dir=rel_bin/nested/",
        ],
        &RunOptions {
            cwd: Some(&work_cwd),
            ..RunOptions::default()
        },
    )?;
    assert!(
        out2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out2.stderr)
    );
    assert_eq!(fs::read(work_cwd.join("rel_bin/nested/kalita"))?, payload);
    env.assert_tmpdir_empty()?;
    Ok(())
}

#[test]
fn installer_supports_env_vars_in_place_upgrade_and_double_dash() -> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let target_dir = env.root_path().join("env_bin");
    fs::create_dir_all(&target_dir)?;
    let dest = target_dir.join("kalita");
    fs::write(&dest, b"old-kalita-0.4.0")?;

    let new_payload = b"new-kalita-0.5.0";
    env.seed_valid_release(VERSION, new_payload)?;
    let dir_str = target_dir.to_string_lossy().into_owned();

    // Env vars + `--` end-of-options with no trailing positional args upgrades in place.
    let out = env.run_with_options(
        &["--"],
        &RunOptions {
            env_version: Some(VERSION),
            env_install_dir: Some(&dir_str),
            ..RunOptions::default()
        },
    )?;
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert_eq!(fs::read(&dest)?, new_payload);
    env.assert_tmpdir_empty()?;

    // Positional args after `--` (including `--help`) fail closed before curl.
    let env2 = MockEnv::new()?;
    for bad in [&["--", "extra"][..], &["--", "--help"][..]] {
        let out_bad = env2.run_installer(bad)?;
        assert!(!out_bad.status.success());
        let stderr = String::from_utf8_lossy(&out_bad.stderr);
        assert!(
            stderr.contains("unexpected positional argument"),
            "{stderr}"
        );
    }
    env2.assert_no_curl_invocations()?;
    Ok(())
}

#[test]
fn installer_rejects_invalid_versions_unknown_flags_and_non_absolute_home_before_curl()
-> Result<(), Box<dyn Error>> {
    let env = MockEnv::new()?;
    let bad_cases: [(&[&str], &str); 6] = [
        (&["--version", "../v0.5.0"], "invalid version tag"),
        (&["--version", "v0.5.0;id"], "invalid version tag"),
        (&["--version", "v0.5"], "invalid version tag"),
        (&["--unknown-flag"], "unknown option"),
        (&["--version"], "missing value for --version"),
        (&["--install-dir="], "empty value for --install-dir"),
    ];

    for (args, expected_err) in bad_cases {
        let out = env.run_installer(args)?;
        assert!(!out.status.success(), "expected failure for {args:?}");
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(
            stderr.contains(expected_err),
            "args={args:?}, stderr={stderr}"
        );
    }

    // Non-absolute HOME fails closed when --install-dir is not specified.
    for bad_home in [Path::new("relative/home"), Path::new("")] {
        let out = env.run_with_options(
            &["--version", VERSION],
            &RunOptions {
                home: Some(bad_home),
                ..RunOptions::default()
            },
        )?;
        assert!(!out.status.success());
        let stderr = String::from_utf8_lossy(&out.stderr);
        assert!(stderr.contains("HOME must be set"), "stderr={stderr}");
    }

    env.assert_no_curl_invocations()?;
    env.assert_tmpdir_empty()?;
    Ok(())
}
