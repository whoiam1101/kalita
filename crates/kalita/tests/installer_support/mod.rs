/*!
 * Shared deterministic test harness for `install.sh` integration and security
 * hardening tests: strict mock `curl` validating HTTPS flags and exact pinned
 * release URLs, isolated `TMPDIR` leak checks, and tarball/SHA-256 fixtures.
 */
use std::{
    env,
    error::Error,
    fs,
    os::unix::fs::PermissionsExt,
    path::{Path, PathBuf},
    process::{Command, Output, Stdio},
};
use tempfile::TempDir;

pub const VERSION: &str = "v0.5.0";
pub const RELEASE_BASE: &str = "https://github.com/whoiam1101/kalita/releases";

pub fn installer_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../install.sh")
}

pub fn host_target() -> &'static str {
    match (env::consts::OS, env::consts::ARCH) {
        ("linux", "x86_64") => "x86_64-unknown-linux-gnu",
        ("linux", "aarch64") => "aarch64-unknown-linux-gnu",
        ("macos", "x86_64") => "x86_64-apple-darwin",
        ("macos", "aarch64") => "aarch64-apple-darwin",
        (os, arch) => panic!("unsupported test platform: {os} {arch}"),
    }
}

pub fn archive_name(version: &str) -> String {
    format!("kalita-{version}-{}.tar.gz", host_target())
}

pub fn sha256_file(path: &Path) -> Result<String, Box<dyn Error>> {
    let out = if let Ok(output) = Command::new("sha256sum").arg(path).output() {
        output
    } else {
        Command::new("shasum")
            .args(["-a", "256"])
            .arg(path)
            .output()?
    };
    assert!(
        out.status.success(),
        "checksum tool failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    let stdout = String::from_utf8(out.stdout)?;
    let digest = stdout
        .split_whitespace()
        .next()
        .ok_or("missing checksum output")?;
    Ok(digest.to_ascii_lowercase())
}

pub fn create_tarball(
    stage: &Path,
    archive: &Path,
    entries: &[&str],
) -> Result<(), Box<dyn Error>> {
    let out = Command::new("tar")
        .env("COPYFILE_DISABLE", "1")
        .arg("-C")
        .arg(stage)
        .arg("-czf")
        .arg(archive)
        .args(entries)
        .output()?;
    assert!(
        out.status.success(),
        "tar failed: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    Ok(())
}

#[derive(Default)]
pub struct RunOptions<'a> {
    pub home: Option<&'a Path>,
    pub cwd: Option<&'a Path>,
    pub path_override: Option<String>,
    pub latest_url: &'a str,
    pub env_version: Option<&'a str>,
    pub env_install_dir: Option<&'a str>,
    pub fail_file: Option<&'a str>,
}

pub struct MockEnv {
    root: TempDir,
    pub home: PathBuf,
    pub mock_bin: PathBuf,
    pub fixtures: PathBuf,
    pub tmpdir: PathBuf,
    pub curl_log: PathBuf,
}

impl MockEnv {
    pub fn new() -> Result<Self, Box<dyn Error>> {
        let root = TempDir::new()?;
        let home = root.path().join("home");
        let mock_bin = root.path().join("mock_bin");
        let fixtures = root.path().join("fixtures");
        let tmpdir = root.path().join("tmp");
        let curl_log = root.path().join("curl.log");
        fs::create_dir_all(&home)?;
        fs::create_dir_all(&mock_bin)?;
        fs::create_dir_all(&fixtures)?;
        fs::create_dir_all(&tmpdir)?;

        let mock_curl = mock_bin.join("curl");
        let script = r#"#!/bin/sh
set -eu
{
  for arg in "$@"; do
    printf '%s\t' "$arg"
  done
  printf '\n'
} >> "$MOCK_CURL_LOG"

out=""
write_out=""
url=""
while [ "$#" -gt 0 ]; do
  case "$1" in
    -o) out="$2"; shift 2 ;;
    -w) write_out="$2"; shift 2 ;;
    --proto|--proto-redir|--max-redirs|--connect-timeout|--max-time) shift 2 ;;
    --tlsv1.2|--fail|--silent|--show-error|--location) shift ;;
    -*)
      printf 'mock curl: unexpected flag %s\n' "$1" >&2
      exit 2
      ;;
    *)
      if [ -n "$url" ]; then
        printf 'mock curl: unexpected extra argument %s\n' "$1" >&2
        exit 2
      fi
      url="$1"
      shift
      ;;
  esac
done

case "$url" in
  https://github.com/whoiam1101/kalita/releases/latest)
    if [ "$write_out" = "%{url_effective}" ]; then
      printf '%s' "$MOCK_LATEST_URL"
    fi
    exit 0
    ;;
  https://github.com/whoiam1101/kalita/releases/download/*/*)
    rest="${url#https://github.com/whoiam1101/kalita/releases/download/}"
    ver="${rest%%/*}"
    file="${rest#*/}"
    case "$file" in
      */*)
        printf 'mock curl: unexpected nested path %s\n' "$url" >&2
        exit 1
        ;;
    esac
    if [ -n "${MOCK_FAIL_FILE:-}" ] && [ "$file" = "$MOCK_FAIL_FILE" ]; then
      printf 'mock curl: simulated download failure for %s\n' "$file" >&2
      exit 22
    fi
    src="${MOCK_FIXTURE_DIR}/${ver}/${file}"
    if [ ! -f "$src" ]; then
      printf 'mock curl: missing fixture %s/%s\n' "$ver" "$file" >&2
      exit 22
    fi
    cp -- "$src" "$out"
    exit 0
    ;;
  *)
    printf 'mock curl: unexpected url %s\n' "$url" >&2
    exit 1
    ;;
esac
"#;
        fs::write(&mock_curl, script)?;
        fs::set_permissions(&mock_curl, fs::Permissions::from_mode(0o755))?;

        Ok(Self {
            root,
            home,
            mock_bin,
            fixtures,
            tmpdir,
            curl_log,
        })
    }

    pub fn root_path(&self) -> &Path {
        self.root.path()
    }

    pub fn version_fixture_dir(&self, version: &str) -> Result<PathBuf, Box<dyn Error>> {
        let dir = self.fixtures.join(version);
        fs::create_dir_all(&dir)?;
        Ok(dir)
    }

    pub fn seed_valid_release(
        &self,
        version: &str,
        payload: &[u8],
    ) -> Result<String, Box<dyn Error>> {
        let stage = TempDir::new()?;
        let bin = stage.path().join("kalita");
        fs::write(&bin, payload)?;
        fs::set_permissions(&bin, fs::Permissions::from_mode(0o755))?;

        let archive = archive_name(version);
        let ver_dir = self.version_fixture_dir(version)?;
        let archive_path = ver_dir.join(&archive);
        create_tarball(stage.path(), &archive_path, &["kalita"])?;

        let digest = sha256_file(&archive_path)?;
        fs::write(ver_dir.join("SHA256SUMS"), format!("{digest}  {archive}\n"))?;
        Ok(archive)
    }

    pub fn run_with_options(
        &self,
        args: &[&str],
        opts: &RunOptions<'_>,
    ) -> Result<Output, Box<dyn Error>> {
        let path_env = opts.path_override.clone().unwrap_or_else(|| {
            format!(
                "{}:{}",
                self.mock_bin.display(),
                env::var("PATH").unwrap_or_default()
            )
        });
        let mut cmd = Command::new("/bin/sh");
        cmd.arg(installer_path())
            .args(args)
            .env("HOME", opts.home.unwrap_or(&self.home))
            .env("PATH", path_env)
            .env("TMPDIR", &self.tmpdir)
            .env("MOCK_CURL_LOG", &self.curl_log)
            .env("MOCK_FIXTURE_DIR", &self.fixtures)
            .env("MOCK_LATEST_URL", opts.latest_url)
            .env_remove("KALITA_VERSION")
            .env_remove("KALITA_INSTALL_DIR")
            .env_remove("MOCK_FAIL_FILE")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if let Some(cwd) = opts.cwd {
            cmd.current_dir(cwd);
        }
        if let Some(v) = opts.env_version {
            cmd.env("KALITA_VERSION", v);
        }
        if let Some(d) = opts.env_install_dir {
            cmd.env("KALITA_INSTALL_DIR", d);
        }
        if let Some(f) = opts.fail_file {
            cmd.env("MOCK_FAIL_FILE", f);
        }
        Ok(cmd.output()?)
    }

    pub fn run_installer(&self, args: &[&str]) -> Result<Output, Box<dyn Error>> {
        self.run_with_options(args, &RunOptions::default())
    }

    pub fn curl_invocations(&self) -> Result<Vec<Vec<String>>, Box<dyn Error>> {
        if !self.curl_log.exists() {
            return Ok(Vec::new());
        }
        let raw = fs::read_to_string(&self.curl_log)?;
        Ok(raw
            .lines()
            .filter(|line| !line.is_empty())
            .map(|line| {
                line.trim_end_matches('\t')
                    .split('\t')
                    .map(str::to_owned)
                    .collect()
            })
            .collect())
    }

    pub fn assert_no_curl_invocations(&self) -> Result<(), Box<dyn Error>> {
        let calls = self.curl_invocations()?;
        assert!(calls.is_empty(), "curl must not be invoked, got: {calls:?}");
        Ok(())
    }

    pub fn assert_tmpdir_empty(&self) -> Result<(), Box<dyn Error>> {
        let entries: Vec<_> = fs::read_dir(&self.tmpdir)?.collect::<Result<_, _>>()?;
        assert!(
            entries.is_empty(),
            "TMPDIR was not cleaned up: {:?}",
            entries.iter().map(fs::DirEntry::path).collect::<Vec<_>>()
        );
        Ok(())
    }
}

pub fn assert_https_curl_flags(args: &[String]) {
    let has_pair = |flag: &str, value: &str| {
        args.windows(2)
            .any(|window| window[0] == flag && window[1] == value)
    };
    assert!(
        has_pair("--proto", "=https"),
        "missing --proto =https: {args:?}"
    );
    assert!(
        has_pair("--proto-redir", "=https"),
        "missing --proto-redir =https: {args:?}"
    );
    assert!(
        has_pair("--max-redirs", "5"),
        "missing --max-redirs 5: {args:?}"
    );
    assert!(
        has_pair("--connect-timeout", "15"),
        "missing --connect-timeout 15: {args:?}"
    );
    assert!(
        has_pair("--max-time", "120"),
        "missing --max-time 120: {args:?}"
    );
    for flag in [
        "--tlsv1.2",
        "--fail",
        "--silent",
        "--show-error",
        "--location",
    ] {
        assert!(
            args.iter().any(|arg| arg == flag),
            "missing {flag}: {args:?}"
        );
    }
}
