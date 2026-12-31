/*!
 * Integration tests for `BrokerServer` runtime directory hardening and
 * `sun_path <= 103` byte enforcement: valid `0700` `$XDG_RUNTIME_DIR`,
 * symlinked/wrong-mode/overlong `$XDG_RUNTIME_DIR` fallback, macOS-style
 * symlinked fallback parent directory (`/tmp -> /private/tmp`), overlong
 * fallback temp dir fallback to `/tmp`, `0700`/`0600` permissions, and RAII
 * cleanup on `Drop`.
 */
use kalita_host::{
    ActivePgidTracker, BrokerConfig, BrokerHandler, BrokerRequest, BrokerRpcError, BrokerServer,
    MAX_SUN_PATH_BYTES, RuntimeDirConfig,
};
use serde_json::json;
use std::{
    error::Error,
    fs,
    os::unix::fs::{FileTypeExt, PermissionsExt, symlink},
    path::{Path, PathBuf},
    sync::Arc,
};
use tempfile::tempdir_in;

type TestResult = Result<(), Box<dyn Error>>;

struct NoopHandler;

impl BrokerHandler for NoopHandler {
    fn is_write_method(&self, _method: &str) -> bool {
        false
    }

    fn handle(&self, _req: BrokerRequest) -> Result<serde_json::Value, BrokerRpcError> {
        Ok(json!({ "ok": true }))
    }
}

fn mode_bits(path: &Path) -> Result<u32, Box<dyn Error>> {
    Ok(fs::symlink_metadata(path)?.permissions().mode() & 0o777)
}

fn assert_socket_hardening(socket_path: &Path) -> TestResult {
    let encoded_len = socket_path.as_os_str().as_encoded_bytes().len();
    assert!(
        encoded_len <= MAX_SUN_PATH_BYTES,
        "socket path {} ({encoded_len} bytes) exceeds MAX_SUN_PATH_BYTES ({MAX_SUN_PATH_BYTES})",
        socket_path.display()
    );
    let sock_meta = fs::symlink_metadata(socket_path)?;
    assert!(sock_meta.file_type().is_socket());
    assert_eq!(sock_meta.permissions().mode() & 0o777, 0o600);

    let nonce_dir = socket_path.parent().ok_or("missing nonce parent dir")?;
    assert_eq!(mode_bits(nonce_dir)?, 0o700);
    let grand_dir = nonce_dir.parent().ok_or("missing outer parent dir")?;
    assert_eq!(mode_bits(grand_dir)?, 0o700);
    Ok(())
}

#[test]
fn valid_xdg_runtime_dir_creates_0700_dirs_and_0600_socket_and_cleans_up_on_drop() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let xdg = dir.path().join("xdg");
    let fallback = dir.path().join("fb");
    fs::create_dir(&xdg)?;
    fs::create_dir(&fallback)?;
    fs::set_permissions(&xdg, fs::Permissions::from_mode(0o700))?;

    // Trailing slash on a legitimate 0700 XDG dir is normalized and accepted.
    let xdg_with_slash = PathBuf::from(format!("{}/", xdg.display()));
    let server = BrokerServer::start(
        ActivePgidTracker::new(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: Some(xdg_with_slash),
                fallback_temp_dir: Some(fallback.clone()),
            },
            ..BrokerConfig::default()
        },
        Arc::new(NoopHandler),
    )?;

    let sock_path = server.socket_path().to_path_buf();
    let kalita_dir = xdg.join("kalita");
    assert!(
        sock_path.starts_with(&kalita_dir),
        "expected socket under {}, got {}",
        kalita_dir.display(),
        sock_path.display()
    );
    assert_eq!(
        sock_path.file_name().and_then(|n| n.to_str()),
        Some("broker.sock")
    );
    assert_socket_hardening(&sock_path)?;

    let nonce_dir = sock_path.parent().ok_or("missing nonce dir")?.to_path_buf();
    assert!(fs::read_dir(&fallback)?.next().is_none());

    drop(server);

    assert!(!sock_path.exists());
    assert!(!nonce_dir.exists());
    assert!(kalita_dir.is_dir());
    Ok(())
}

#[test]
fn unsafe_or_overlong_xdg_runtime_dirs_fall_back_to_private_0700_temp_dir() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let fallback = dir.path().join("fb");
    fs::create_dir(&fallback)?;

    // 1. Symlinked XDG_RUNTIME_DIR (bare, trailing `/`, and trailing `/.`).
    let real_xdg = dir.path().join("real_xdg");
    fs::create_dir(&real_xdg)?;
    fs::set_permissions(&real_xdg, fs::Permissions::from_mode(0o700))?;
    let symlink_xdg = dir.path().join("sym_xdg");
    symlink(&real_xdg, &symlink_xdg)?;
    let symlink_xdg_slash = PathBuf::from(format!("{}/", symlink_xdg.display()));
    let symlink_xdg_dot = PathBuf::from(format!("{}/.", symlink_xdg.display()));

    // 2. Relative XDG_RUNTIME_DIR.
    let relative_xdg = PathBuf::from("relative_xdg_dir");

    // 3. Wrong-mode (0755) XDG_RUNTIME_DIR.
    let wide_xdg = dir.path().join("wide_xdg");
    fs::create_dir(&wide_xdg)?;
    fs::set_permissions(&wide_xdg, fs::Permissions::from_mode(0o755))?;

    // 4. Overlong (> 80 bytes) 0700 XDG_RUNTIME_DIR.
    let long_xdg = dir
        .path()
        .join("aaaaaaaaaaaaaaaaaaaaaaaaaaaaaa")
        .join("bbbbbbbbbbbbbbbbbbbbbbbbbbbbbb")
        .join("cccccccccccccccccccccccccccccc");
    fs::create_dir_all(&long_xdg)?;
    fs::set_permissions(&long_xdg, fs::Permissions::from_mode(0o700))?;
    assert!(long_xdg.as_os_str().as_encoded_bytes().len() > 80);

    // 5. Valid 0700 XDG_RUNTIME_DIR whose `kalita` child has unsafe mode 0755.
    let bad_child_xdg = dir.path().join("bad_child_xdg");
    fs::create_dir(&bad_child_xdg)?;
    fs::set_permissions(&bad_child_xdg, fs::Permissions::from_mode(0o700))?;
    let bad_kalita = bad_child_xdg.join("kalita");
    fs::create_dir(&bad_kalita)?;
    fs::set_permissions(&bad_kalita, fs::Permissions::from_mode(0o755))?;

    // 6. Valid 0700 XDG_RUNTIME_DIR whose `kalita` child is a symlink.
    let sym_child_xdg = dir.path().join("sym_child_xdg");
    fs::create_dir(&sym_child_xdg)?;
    fs::set_permissions(&sym_child_xdg, fs::Permissions::from_mode(0o700))?;
    let sym_child_target = dir.path().join("sym_child_target");
    fs::create_dir(&sym_child_target)?;
    fs::set_permissions(&sym_child_target, fs::Permissions::from_mode(0o700))?;
    symlink(&sym_child_target, sym_child_xdg.join("kalita"))?;

    let bad_xdgs = [
        symlink_xdg,
        symlink_xdg_slash,
        symlink_xdg_dot,
        relative_xdg,
        wide_xdg,
        long_xdg.clone(),
        bad_child_xdg,
        sym_child_xdg,
    ];
    for bad_xdg in bad_xdgs {
        let server = BrokerServer::start(
            ActivePgidTracker::new(),
            BrokerConfig {
                runtime_dir: RuntimeDirConfig {
                    xdg_runtime_dir: Some(bad_xdg.clone()),
                    fallback_temp_dir: Some(fallback.clone()),
                },
                ..BrokerConfig::default()
            },
            Arc::new(NoopHandler),
        )?;

        let sock_path = server.socket_path().to_path_buf();
        assert!(
            !sock_path.starts_with(&bad_xdg),
            "unsafe xdg {} should have triggered fallback, got {}",
            bad_xdg.display(),
            sock_path.display()
        );
        assert!(
            sock_path.starts_with(&fallback),
            "expected fallback socket under {}, got {}",
            fallback.display(),
            sock_path.display()
        );
        assert_socket_hardening(&sock_path)?;

        let nonce_dir = sock_path.parent().ok_or("missing nonce dir")?.to_path_buf();
        let leaf_dir = nonce_dir
            .parent()
            .ok_or("missing kalita-* leaf dir")?
            .to_path_buf();
        let leaf_name = leaf_dir
            .file_name()
            .and_then(|n| n.to_str())
            .ok_or("invalid leaf dir name")?;
        assert!(
            leaf_name.starts_with("kalita-"),
            "expected kalita-* leaf dir, got {leaf_name}"
        );

        drop(server);

        assert!(!sock_path.exists());
        assert!(!nonce_dir.exists());
        assert!(!leaf_dir.exists());
    }

    assert!(!real_xdg.join("kalita").exists());
    assert!(!long_xdg.join("kalita").exists());
    assert!(fs::read_dir(&sym_child_target)?.next().is_none());
    assert!(fs::read_dir(&fallback)?.next().is_none());
    Ok(())
}

#[test]
fn symlinked_fallback_parent_dir_succeeds_and_cleans_up() -> TestResult {
    // Simulates OS-level temp symlinks such as macOS `/tmp -> /private/tmp`:
    // `O_NOFOLLOW` must be scoped to the created `kalita-*` leaf and its
    // descendants, NOT the parent temp directory symlink.
    let dir = tempdir_in("/tmp")?;
    let real_tmp = dir.path().join("r");
    fs::create_dir(&real_tmp)?;
    let link_tmp = dir.path().join("l");
    symlink(&real_tmp, &link_tmp)?;

    let server = BrokerServer::start(
        ActivePgidTracker::new(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(link_tmp.clone()),
            },
            ..BrokerConfig::default()
        },
        Arc::new(NoopHandler),
    )?;

    let sock_path = server.socket_path().to_path_buf();
    assert!(
        sock_path.starts_with(&link_tmp),
        "expected socket under symlinked fallback {}, got {}",
        link_tmp.display(),
        sock_path.display()
    );
    assert_socket_hardening(&sock_path)?;

    let leaf_dir = sock_path
        .parent()
        .and_then(Path::parent)
        .ok_or("missing leaf dir")?
        .to_path_buf();
    assert!(fs::symlink_metadata(&leaf_dir)?.file_type().is_dir());

    drop(server);

    assert!(!sock_path.exists());
    assert!(!leaf_dir.exists());
    assert!(fs::read_dir(&real_tmp)?.next().is_none());
    Ok(())
}

#[test]
fn overlong_fallback_temp_dir_falls_back_to_tmp_within_sun_path_cap() -> TestResult {
    let dir = tempdir_in("/tmp")?;
    let long_fallback = dir
        .path()
        .join("var_folders_simulated_very_long_temp_path_0123456789abcdef");
    fs::create_dir_all(&long_fallback)?;

    let server = BrokerServer::start(
        ActivePgidTracker::new(),
        BrokerConfig {
            runtime_dir: RuntimeDirConfig {
                xdg_runtime_dir: None,
                fallback_temp_dir: Some(long_fallback),
            },
            ..BrokerConfig::default()
        },
        Arc::new(NoopHandler),
    )?;

    let sock_path = server.socket_path().to_path_buf();
    assert!(
        sock_path.starts_with(PathBuf::from("/tmp")),
        "expected /tmp fallback, got {}",
        sock_path.display()
    );
    assert_socket_hardening(&sock_path)?;

    let leaf_dir = sock_path
        .parent()
        .and_then(Path::parent)
        .ok_or("missing leaf dir")?
        .to_path_buf();
    server.shutdown();

    assert!(!sock_path.exists());
    assert!(!leaf_dir.exists());
    Ok(())
}
