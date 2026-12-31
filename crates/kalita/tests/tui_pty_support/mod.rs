/*!
 * Isolated canonicalized `PtyTestEnv` (with private `TMPDIR` for memory broker
 * socket isolation) and re-exports of the shared loopback `MockServer` and
 * `KalitaPty` harness for end-to-end `kalita` binary interactive PTY tests.
 */
mod mock;
mod pty;

pub use mock::{MockServer, sse_anthropic_text};
pub use pty::{KalitaPty, assert_vt100_restored, find_subslice};

use std::{error::Error, fs, path::PathBuf};
use tempfile::TempDir;

/// Canonicalized isolated temporary environment for spawning the `kalita` binary.
pub struct PtyTestEnv {
    _root: TempDir,
    pub project: PathBuf,
    pub home: PathBuf,
    pub xdg_config: PathBuf,
    pub xdg_state: PathBuf,
    pub tmpdir: PathBuf,
}

impl PtyTestEnv {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new()?;
        let base = fs::canonicalize(root.path())?;
        let project = base.join("project");
        let home = base.join("home");
        let xdg_config = base.join("xdg_config");
        let xdg_state = base.join("xdg_state");
        // Keep `tmpdir` short so Unix-socket paths stay well under macOS `sun_path` bounds.
        let tmpdir = base.join("t");
        fs::create_dir_all(&project)?;
        fs::create_dir_all(&home)?;
        fs::create_dir_all(xdg_config.join("kalita"))?;
        fs::create_dir_all(&xdg_state)?;
        fs::create_dir_all(&tmpdir)?;
        Ok(Self {
            _root: root,
            project,
            home,
            xdg_config,
            xdg_state,
            tmpdir,
        })
    }

    pub fn write_mock_config(&self, base_url: &str) -> Result<(), Box<dyn Error>> {
        let cfg = format!(
            r#"default_endpoint = "mock"

[endpoint.mock]
format = "anthropic"
base_url = "{base_url}"
model = "test-model"
window = 100000
"#
        );
        fs::write(self.xdg_config.join("kalita").join("config.toml"), cfg)?;
        Ok(())
    }

    pub fn trust_store_path(&self) -> PathBuf {
        self.xdg_state.join("kalita").join("trusted_repos.toml")
    }
}
