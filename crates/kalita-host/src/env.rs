/*!
 * Child process environment hygiene: strips configured provider `key_env`
 * secret variables from non-provider host child processes (`bash`, host `git`,
 * `$EDITOR`, MCP wrappers).
 */
use std::{ffi::OsStr, process::Command};

/// Remove every configured `key_env` variable name from `command`'s environment.
///
/// Empty entries are skipped. Non-listed variables are left untouched.
pub fn scrub_key_env<I, S>(command: &mut Command, key_envs: I)
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    for name in key_envs {
        let key = name.as_ref();
        if !key.is_empty() {
            command.env_remove(key);
        }
    }
}
