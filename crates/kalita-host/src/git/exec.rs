/*!
 * Hardened `git` subprocess execution and repo-local config neutralization:
 * scrubs secret and override environment variables, disables hooks, fsmonitor,
 * GPG/SSH signing, promisor lazy-fetch, and repo-defined `filter.*`/`diff.*`/
 * `merge.*`/`protocol.*`/`remote.*`/`credential.*`/`gpg.*` hooks, and enforces
 * process-group isolation with strict timeout and combined output caps.
 */
use super::{DEFAULT_GIT_MAX_OUTPUT_BYTES, DEFAULT_GIT_TIMEOUT, GitError, command_failed};
use crate::{
    env::scrub_key_env,
    runner::{
        create_cloexec_pipe,
        guard::{CapturedOutcome, ChildGuard, collect_child_output},
        set_nonblocking, spawn_wrapped,
    },
};
use process_wrap::std::{CommandWrap, ProcessSession};
use std::{
    collections::BTreeSet,
    path::Path,
    process::{Command, ExitStatus, Stdio},
    time::Duration,
};

pub(super) const MAX_STDERR_SNIPPET_BYTES: usize = 4096;

const SCRUBBED_GIT_ENV: &str = "\
    GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE GIT_COMMON_DIR \
    GIT_OBJECT_DIRECTORY GIT_ALTERNATE_OBJECT_DIRECTORIES \
    GIT_EXTERNAL_DIFF GIT_DIFF_OPTS GIT_CONFIG_PARAMETERS GIT_CONFIG_COUNT \
    GIT_CONFIG GIT_CONFIG_SYSTEM GIT_ATTR_SOURCE GIT_ATTR_SYSTEM \
    GIT_ATTR_GLOBAL GIT_SSH GIT_PROXY_COMMAND";

const HARDENED_GIT_ENV: &[(&str, &str)] = &[
    ("GIT_TERMINAL_PROMPT", "0"),
    ("GIT_CONFIG_NOSYSTEM", "1"),
    ("GIT_CONFIG_GLOBAL", "/dev/null"),
    ("GIT_ASKPASS", ""),
    ("SSH_ASKPASS", ""),
    ("GIT_SSH_COMMAND", "false"),
    ("GIT_PAGER", ""),
    ("GIT_NO_LAZY_FETCH", "1"),
    ("GIT_PROTOCOL_FROM_USER", "0"),
    ("GIT_OPTIONAL_LOCKS", "0"),
    ("GIT_ATTR_NOSYSTEM", "1"),
];

const STATIC_HARDENING_CONFIG: &str = "\
    core.hooksPath=/dev/null core.fsmonitor=false core.sshCommand=false \
    protocol.ext.allow=never protocol.allow=never gc.auto=0 maintenance.auto=false \
    core.attributesfile=/dev/null core.pager=cat core.editor=false \
    core.askPass= core.alternateRefsCommand= core.gitProxy= credential.helper= \
    diff.external= diff.textconv= \
    filter.lfs.process= filter.lfs.clean= filter.lfs.smudge= filter.lfs.required=false \
    log.showSignature=false gpg.program=false gpg.openpgp.program=false \
    gpg.x509.program=false gpg.ssh.program=false gpg.ssh.defaultKeyCommand=false";

#[derive(Debug)]
pub(super) struct GitOutput {
    pub(super) status: ExitStatus,
    pub(super) stdout: Vec<u8>,
    pub(super) stderr: Vec<u8>,
}

pub(super) struct GitExec<'a> {
    pub(super) root: &'a Path,
    pub(super) key_env: &'a [String],
    pub(super) timeout: Duration,
    pub(super) max_output_bytes: usize,
}

impl<'a> GitExec<'a> {
    pub(super) fn new(root: &'a Path, key_env: &'a [String]) -> Self {
        Self {
            root,
            key_env,
            timeout: DEFAULT_GIT_TIMEOUT,
            max_output_bytes: DEFAULT_GIT_MAX_OUTPUT_BYTES,
        }
    }

    pub(super) fn run(&self, overrides: &[String], args: &[&str]) -> Result<GitOutput, GitError> {
        if self.timeout.is_zero() {
            return Err(GitError::Timeout);
        }
        let (stdout_r, stdout_w) = create_cloexec_pipe()?;
        let (stderr_r, stderr_w) = create_cloexec_pipe()?;
        set_nonblocking(&stdout_r)?;
        set_nonblocking(&stderr_r)?;

        let mut cmd = Command::new("git");
        cmd.current_dir(self.root)
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_w))
            .stderr(Stdio::from(stderr_w));
        scrub_key_env(&mut cmd, self.key_env);
        for var in SCRUBBED_GIT_ENV.split_ascii_whitespace() {
            cmd.env_remove(var);
        }
        cmd.envs(HARDENED_GIT_ENV.iter().copied()).arg("--no-pager");
        for kv in STATIC_HARDENING_CONFIG.split_ascii_whitespace() {
            cmd.arg("-c").arg(kv);
        }
        cmd.args(overrides).args(args);

        let mut wrapped = CommandWrap::from(cmd);
        wrapped.wrap(ProcessSession);
        let child = spawn_wrapped(&mut wrapped)?;
        let mut guard = ChildGuard::new(child, None)?;
        drop(wrapped);

        match collect_child_output(
            &mut guard,
            stdout_r,
            stderr_r,
            self.timeout,
            self.max_output_bytes,
            MAX_STDERR_SNIPPET_BYTES,
        )? {
            CapturedOutcome::Exited {
                status,
                stdout,
                stderr,
            } => Ok(GitOutput {
                status,
                stdout,
                stderr,
            }),
            CapturedOutcome::Timeout => Err(GitError::Timeout),
            CapturedOutcome::OutputLimit => Err(GitError::OutputLimit {
                max_bytes: self.max_output_bytes,
            }),
        }
    }

    pub(super) fn run_ok(
        &self,
        command: &'static str,
        overrides: &[String],
        args: &[&str],
    ) -> Result<Vec<u8>, GitError> {
        let out = self.run(overrides, args)?;
        if out.status.success() {
            Ok(out.stdout)
        } else {
            Err(command_failed(command, &out))
        }
    }

    pub(super) fn is_inside_work_tree(&self) -> Result<bool, GitError> {
        let out = self.run(&[], &["rev-parse", "--is-inside-work-tree"])?;
        Ok(out.status.success() && out.stdout.trim_ascii() == b"true")
    }

    pub(super) fn has_commit(&self, overrides: &[String], rev: &str) -> Result<bool, GitError> {
        let target = format!("{rev}^{{commit}}");
        let out = self.run(overrides, &["rev-parse", "--verify", "--quiet", &target])?;
        Ok(out.status.success() && !out.stdout.trim_ascii().is_empty())
    }

    /// Query repo/worktree config (with system/global config disabled) for any
    /// `filter.*`, `diff.*`, `merge.*`, `protocol.*`, `remote.*`, `credential.*`,
    /// or `gpg.*` keys and return `-c <key>=<safe>` overrides neutralizing every
    /// discovered command, driver, promisor, protocol, or signing helper.
    pub(super) fn discover_driver_overrides(&self) -> Result<Vec<String>, GitError> {
        let args = [
            "config",
            "--includes",
            "--null",
            "--name-only",
            "--get-regexp",
            r"^(filter|diff|merge|protocol|remote|credential|gpg)\.",
        ];
        let out = self.run(&[], &args)?;
        // `git config --get-regexp` exits with code 1 when zero keys match.
        if out.status.code() == Some(1) && out.stdout.is_empty() {
            return Ok(Vec::new());
        }
        if !out.status.success() {
            return Err(command_failed("config", &out));
        }

        let mut overrides = Vec::new();
        let mut seen = BTreeSet::new();
        for raw in out.stdout.split(|&b| b == 0).filter(|r| !r.is_empty()) {
            let key = std::str::from_utf8(raw).map_err(|_| GitError::UnsafeConfig {
                key: String::from_utf8_lossy(raw).into_owned(),
            })?;
            if key.contains(['=', '\n', '\r', '\0']) {
                return Err(GitError::UnsafeConfig {
                    key: key.to_owned(),
                });
            }
            if !seen.insert(key.to_owned()) {
                continue;
            }
            let Some((section, rest)) = key.split_once('.') else {
                continue;
            };
            let var = rest.rsplit('.').next().unwrap_or(rest);
            let value = match (
                section.to_ascii_lowercase().as_str(),
                var.to_ascii_lowercase().as_str(),
            ) {
                ("filter", "clean" | "smudge" | "process")
                | ("diff", "external" | "command" | "textconv" | "driver")
                | ("merge", "driver")
                | ("remote", "uploadpack")
                | ("credential", "helper") => Some(""),
                ("filter", "required")
                | ("diff", "cachetextconv")
                | ("remote", "promisor")
                | ("gpg", "program" | "defaultkeycommand") => Some("false"),
                ("protocol", "allow") => Some("never"),
                _ => None,
            };
            if let Some(val) = value {
                overrides.extend(["-c".to_owned(), format!("{key}={val}")]);
            }
        }
        Ok(overrides)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runner::guard::ChildGuard;
    use rustix::{
        io::Errno,
        process::{Pid, test_kill_process},
    };
    use std::{error::Error, fs, os::unix::fs::PermissionsExt, thread, time::Instant};
    use tempfile::tempdir;

    #[test]
    fn output_limit_and_zero_timeout_are_enforced_by_git_exec() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let exec = GitExec {
            root: dir.path(),
            key_env: &[],
            timeout: Duration::from_secs(5),
            max_output_bytes: 4,
        };
        let err = exec
            .run(&[], &["--version"])
            .expect_err("expected OutputLimit");
        assert!(matches!(err, GitError::OutputLimit { max_bytes: 4 }));

        let timed = GitExec {
            root: dir.path(),
            key_env: &[],
            timeout: Duration::ZERO,
            max_output_bytes: DEFAULT_GIT_MAX_OUTPUT_BYTES,
        };
        let err = timed
            .run(&[], &["--version"])
            .expect_err("expected Timeout");
        assert!(matches!(err, GitError::Timeout));
        Ok(())
    }

    #[test]
    fn real_subprocess_timeout_tears_down_group() -> Result<(), Box<dyn Error>> {
        let dir = tempdir()?;
        let bg_pid_file = dir.path().join("bg.pid");
        let bg_pid_tmp = dir.path().join("bg.pid.tmp");
        let script = dir.path().join("sleep_group.sh");
        fs::write(
            &script,
            format!(
                "#!/bin/sh\nsleep 30 &\nprintf '%s\\n' \"$!\" > '{}' && mv '{}' '{}'\nsleep 30\n",
                bg_pid_tmp.display(),
                bg_pid_tmp.display(),
                bg_pid_file.display()
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o700))?;

        let (out_r, out_w) = create_cloexec_pipe()?;
        let (err_r, err_w) = create_cloexec_pipe()?;
        set_nonblocking(&out_r)?;
        set_nonblocking(&err_r)?;
        let mut cmd = Command::new(&script);
        cmd.stdin(Stdio::null())
            .stdout(Stdio::from(out_w))
            .stderr(Stdio::from(err_w));
        let mut wrapped = CommandWrap::from(cmd);
        wrapped.wrap(ProcessSession);
        let child = spawn_wrapped(&mut wrapped)?;
        let mut guard = ChildGuard::new(child, None)?;
        let leader_pid = guard.pgid;
        drop(wrapped);

        // Wait for the background descendant PID file before triggering timeout teardown.
        let wait_deadline = Instant::now() + Duration::from_secs(3);
        let bg_pid = loop {
            if let Ok(raw) = fs::read_to_string(&bg_pid_file)
                && let Some(line) = raw.strip_suffix('\n')
                && let Ok(parsed) = line.parse::<i32>()
                && let Some(pid) = Pid::from_raw(parsed)
            {
                break pid;
            }
            assert!(
                Instant::now() < wait_deadline,
                "timed out waiting for background descendant PID file"
            );
            thread::sleep(Duration::from_millis(5));
        };

        let outcome = collect_child_output(
            &mut guard,
            out_r,
            err_r,
            Duration::from_millis(120),
            DEFAULT_GIT_MAX_OUTPUT_BYTES,
            MAX_STDERR_SNIPPET_BYTES,
        )?;
        assert!(matches!(outcome, CapturedOutcome::Timeout));

        // Direct child must be reaped (ESRCH).
        assert_eq!(test_kill_process(leader_pid), Err(Errno::SRCH));

        // Background descendant must be terminated (ESRCH or reparented zombie).
        assert!(
            descendant_terminated(bg_pid),
            "background descendant {bg_pid:?} survived timeout teardown"
        );
        Ok(())
    }

    fn descendant_terminated(pid: Pid) -> bool {
        let settle_deadline = Instant::now() + Duration::from_millis(500);
        loop {
            match test_kill_process(pid) {
                Err(Errno::SRCH) => return true,
                Ok(()) => {
                    #[cfg(target_os = "linux")]
                    let zombie =
                        fs::read_to_string(format!("/proc/{}/status", pid.as_raw_nonzero()))
                            .is_ok_and(|s| {
                                s.lines()
                                    .any(|l| l.starts_with("State:") && l.contains("\tZ"))
                            });
                    #[cfg(not(target_os = "linux"))]
                    let zombie = Command::new("ps")
                        .args(["-o", "state=", "-p", &pid.as_raw_nonzero().to_string()])
                        .output()
                        .is_ok_and(|o| {
                            o.status.success()
                                && String::from_utf8_lossy(&o.stdout).trim().starts_with('Z')
                        });
                    if zombie {
                        return true;
                    }
                }
                Err(_) => return false,
            }
            if Instant::now() >= settle_deadline {
                return false;
            }
            thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn stderr_snippet_truncates_at_max_stderr_snippet_bytes() -> Result<(), Box<dyn Error>> {
        let (stdout_read, stdout_write) = create_cloexec_pipe()?;
        let (stderr_read, stderr_write) = create_cloexec_pipe()?;
        set_nonblocking(&stdout_read)?;
        set_nonblocking(&stderr_read)?;
        let mut noisy = Command::new("sh");
        noisy
            .args(["-c", "head -c 12000 /dev/zero | tr '\\0' 'e' >&2"])
            .stdin(Stdio::null())
            .stdout(Stdio::from(stdout_write))
            .stderr(Stdio::from(stderr_write));
        let mut wrapped = CommandWrap::from(noisy);
        wrapped.wrap(ProcessSession);
        let child = spawn_wrapped(&mut wrapped)?;
        let mut guard = ChildGuard::new(child, None)?;
        drop(wrapped);

        let CapturedOutcome::Exited { stderr, .. } = collect_child_output(
            &mut guard,
            stdout_read,
            stderr_read,
            Duration::from_secs(5),
            DEFAULT_GIT_MAX_OUTPUT_BYTES,
            MAX_STDERR_SNIPPET_BYTES,
        )?
        else {
            return Err("expected Exited outcome for stderr truncation test".into());
        };
        assert_eq!(stderr.len(), MAX_STDERR_SNIPPET_BYTES);
        Ok(())
    }
}
