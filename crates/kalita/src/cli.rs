/*!
 * Pure, deterministic CLI argument parser for `kalita`, `kalita clean`, and
 * `kalita mem` dispatch without third-party argument-parsing dependencies.
 */
use crate::mem_cli::{MEM_HELP_TEXT, MemCommand, parse_mem_cmd};
use kalita_host::{ApprovalMode, CleanOptions, validate_session_id};
use std::{
    error::Error,
    ffi::{OsStr, OsString},
    fmt,
    path::PathBuf,
};

/// Which help page should be printed to `stdout`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HelpTopic {
    Main,
    Clean,
    Mem,
}

/// Session selection mode parsed from `--session` / `--resume`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum SessionArg {
    #[default]
    Auto,
    New(String),
    Resume(String),
}

/// Parsed options for the main `kalita` command.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct RunOptions {
    pub non_interactive: bool,
    pub no_memory: bool,
    pub endpoint: Option<String>,
    pub mode: Option<ApprovalMode>,
    pub session: SessionArg,
    pub cwd: Option<PathBuf>,
    pub prompt: Option<String>,
}

/// Parsed options for `kalita clean`.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CleanArgs {
    pub options: CleanOptions,
    pub cwd: Option<PathBuf>,
}

/// Top-level parsed CLI command.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Command {
    Run(RunOptions),
    Clean(CleanArgs),
    Mem(MemCommand),
    Help(HelpTopic),
    Version,
}

/// Argument parsing or validation error.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CliError(String);

impl CliError {
    pub(crate) fn new(msg: impl Into<String>) -> Self {
        Self(msg.into())
    }
}

impl fmt::Display for CliError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl Error for CliError {}

/// Return concise help text for the requested topic.
#[must_use]
pub const fn help_text(topic: HelpTopic) -> &'static str {
    match topic {
        HelpTopic::Main => {
            "\
Usage: kalita [OPTIONS] [PROMPT...]
       kalita clean [OPTIONS]
       kalita mem <SUBCOMMAND> [OPTIONS]

Options:
  -p, --print, --non-interactive  Force headless non-interactive mode
  -e, --endpoint <NAME>           Select a user-defined endpoint
      --mode <auto|manual>        Set approval mode (auto or manual)
      --resume <SESSION_ID>       Resume an existing session
      --session <SESSION_ID>      Explicit ID for a new session
      --no-memory                 Disable project memory broker and auto-context
      --cwd <DIR>                 Override project root directory
  -h, --help                      Print help
  -V, --version                   Print version

Subcommands:
  clean                           Remove .kalita/ cache, sessions, or memory
  mem                             Inspect, query, edit, or compact project memory
"
        }
        HelpTopic::Clean => {
            "\
Usage: kalita clean [OPTIONS]

Options:
      --cache       Remove .kalita/cache/
      --sessions    Remove unlocked .kalita/sessions/*
      --memory      Remove unlocked .kalita/memory/
      --all         Remove cache, unlocked sessions, and unlocked memory
      --cwd <DIR>   Override project root directory
  -h, --help        Print help
"
        }
        HelpTopic::Mem => MEM_HELP_TEXT,
    }
}

/// Parse CLI arguments (excluding `argv[0]`) into a typed [`Command`].
pub fn parse_args<I, S>(args: I) -> Result<Command, CliError>
where
    I: IntoIterator<Item = S>,
    S: Into<OsString>,
{
    let items: Vec<OsString> = args.into_iter().map(Into::into).collect();
    if items.first().is_some_and(|first| first == "clean") {
        return parse_clean(&items[1..]);
    }
    if items.first().is_some_and(|first| first == "mem") {
        return parse_mem_cmd(&items[1..]);
    }
    parse_run(&items)
}

fn parse_clean(args: &[OsString]) -> Result<Command, CliError> {
    let mut parsed = CleanArgs::default();
    let mut idx = 0;

    while idx < args.len() {
        let raw = &args[idx];
        if let Some(value) = strip_os_prefix(raw, "--cwd=") {
            parsed.cwd = Some(parse_non_empty_dir(value, "--cwd")?);
            idx += 1;
            continue;
        }
        let Some(arg) = raw.to_str() else {
            return Err(CliError::new(
                "invalid non-UTF-8 argument in `kalita clean`",
            ));
        };
        match arg {
            "-h" | "--help" => return Ok(Command::Help(HelpTopic::Clean)),
            "--cache" => parsed.options.cache = true,
            "--sessions" => parsed.options.sessions = true,
            "--memory" => parsed.options.memory = true,
            "--all" => parsed.options.all = true,
            "--cwd" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| CliError::new("missing value for --cwd"))?;
                parsed.cwd = Some(parse_non_empty_dir(value, "--cwd")?);
            }
            _ => {
                if arg.starts_with('-') {
                    return Err(CliError::new(format!(
                        "unknown option '{arg}' for `kalita clean`"
                    )));
                }
                return Err(CliError::new(format!(
                    "unexpected argument '{arg}' for `kalita clean`"
                )));
            }
        }
        idx += 1;
    }

    if parsed.options.is_empty() {
        return Err(CliError::new(
            "kalita clean requires at least one of --cache, --sessions, --memory, or --all",
        ));
    }

    Ok(Command::Clean(parsed))
}

fn parse_run(args: &[OsString]) -> Result<Command, CliError> {
    let mut opts = RunOptions::default();
    let mut prompt_parts: Vec<String> = Vec::new();
    let mut idx = 0;
    let mut end_of_opts = false;

    while idx < args.len() {
        let raw = &args[idx];
        if end_of_opts {
            prompt_parts.push(require_utf8(raw, "prompt")?.to_owned());
            idx += 1;
            continue;
        }

        if let Some(value) = strip_os_prefix(raw, "--cwd=") {
            opts.cwd = Some(parse_non_empty_dir(value, "--cwd")?);
            idx += 1;
            continue;
        }

        let Some(arg) = raw.to_str() else {
            return Err(CliError::new("invalid non-UTF-8 argument"));
        };

        if arg == "--" {
            end_of_opts = true;
            idx += 1;
            continue;
        }

        if !arg.starts_with('-') || arg == "-" {
            prompt_parts.push(arg.to_owned());
            idx += 1;
            continue;
        }

        match arg {
            "-h" | "--help" => return Ok(Command::Help(HelpTopic::Main)),
            "-V" | "--version" => return Ok(Command::Version),
            "-p" | "--print" | "--non-interactive" => opts.non_interactive = true,
            "--no-memory" => opts.no_memory = true,
            "-e" | "--endpoint" => {
                idx += 1;
                let value = next_utf8_value(args, idx, arg)?;
                opts.endpoint = Some(parse_non_empty_str(value, arg)?);
            }
            "--mode" => {
                idx += 1;
                let value = next_utf8_value(args, idx, "--mode")?;
                opts.mode = Some(parse_mode(value)?);
            }
            "--resume" => {
                idx += 1;
                let value = next_utf8_value(args, idx, "--resume")?;
                set_resume(&mut opts.session, value)?;
            }
            "--session" => {
                idx += 1;
                let value = next_utf8_value(args, idx, "--session")?;
                set_session(&mut opts.session, value)?;
            }
            "--cwd" => {
                idx += 1;
                let value = args
                    .get(idx)
                    .ok_or_else(|| CliError::new("missing value for --cwd"))?;
                opts.cwd = Some(parse_non_empty_dir(value, "--cwd")?);
            }
            _ => parse_equals_flag(arg, &mut opts)?,
        }
        idx += 1;
    }

    if !prompt_parts.is_empty() {
        opts.prompt = Some(prompt_parts.join(" "));
    }
    Ok(Command::Run(opts))
}

fn parse_equals_flag(arg: &str, opts: &mut RunOptions) -> Result<(), CliError> {
    if let Some(value) = arg.strip_prefix("--endpoint=") {
        opts.endpoint = Some(parse_non_empty_str(value, "--endpoint")?);
    } else if let Some(value) = arg.strip_prefix("--mode=") {
        opts.mode = Some(parse_mode(value)?);
    } else if let Some(value) = arg.strip_prefix("--resume=") {
        set_resume(&mut opts.session, value)?;
    } else if let Some(value) = arg.strip_prefix("--session=") {
        set_session(&mut opts.session, value)?;
    } else {
        return Err(CliError::new(format!("unknown option '{arg}'")));
    }
    Ok(())
}

fn next_utf8_value<'a>(args: &'a [OsString], idx: usize, flag: &str) -> Result<&'a str, CliError> {
    let raw = args
        .get(idx)
        .ok_or_else(|| CliError::new(format!("missing value for {flag}")))?;
    require_utf8(raw, flag)
}

fn require_utf8<'a>(raw: &'a OsStr, context: &str) -> Result<&'a str, CliError> {
    raw.to_str()
        .ok_or_else(|| CliError::new(format!("invalid non-UTF-8 value for {context}")))
}

fn parse_non_empty_str(value: &str, flag: &str) -> Result<String, CliError> {
    if value.is_empty() {
        return Err(CliError::new(format!("value for {flag} must not be empty")));
    }
    Ok(value.to_owned())
}

fn parse_non_empty_dir(value: &OsStr, flag: &str) -> Result<PathBuf, CliError> {
    if value.is_empty() {
        return Err(CliError::new(format!("value for {flag} must not be empty")));
    }
    Ok(PathBuf::from(value))
}

fn parse_mode(value: &str) -> Result<ApprovalMode, CliError> {
    match value {
        "auto" => Ok(ApprovalMode::Auto),
        "manual" => Ok(ApprovalMode::Manual),
        other => Err(CliError::new(format!(
            "invalid mode '{other}': expected 'auto' or 'manual'"
        ))),
    }
}

fn set_resume(slot: &mut SessionArg, value: &str) -> Result<(), CliError> {
    validate_session_id(value)
        .map_err(|err| CliError::new(format!("invalid --resume session id: {err}")))?;
    match slot {
        SessionArg::Auto => {
            *slot = SessionArg::Resume(value.to_owned());
            Ok(())
        }
        SessionArg::New(_) => Err(CliError::new(
            "--resume and --session are mutually exclusive",
        )),
        SessionArg::Resume(_) => Err(CliError::new("--resume may only be specified once")),
    }
}

fn set_session(slot: &mut SessionArg, value: &str) -> Result<(), CliError> {
    validate_session_id(value)
        .map_err(|err| CliError::new(format!("invalid --session id: {err}")))?;
    match slot {
        SessionArg::Auto => {
            *slot = SessionArg::New(value.to_owned());
            Ok(())
        }
        SessionArg::Resume(_) => Err(CliError::new(
            "--session and --resume are mutually exclusive",
        )),
        SessionArg::New(_) => Err(CliError::new("--session may only be specified once")),
    }
}

pub(crate) fn strip_os_prefix<'a>(raw: &'a OsStr, prefix: &str) -> Option<&'a OsStr> {
    use std::os::unix::ffi::OsStrExt;
    let rest = raw.as_bytes().strip_prefix(prefix.as_bytes())?;
    Some(OsStr::from_bytes(rest))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_main_flags_and_prompt() -> Result<(), CliError> {
        let cmd = parse_args([
            "-p",
            "-e",
            "local",
            "--mode=manual",
            "--session",
            "run_01",
            "--no-memory",
            "--cwd=/tmp/proj",
            "hello",
            "world",
        ])?;
        assert_eq!(
            cmd,
            Command::Run(RunOptions {
                non_interactive: true,
                no_memory: true,
                endpoint: Some("local".to_owned()),
                mode: Some(ApprovalMode::Manual),
                session: SessionArg::New("run_01".to_owned()),
                cwd: Some(PathBuf::from("/tmp/proj")),
                prompt: Some("hello world".to_owned()),
            })
        );
        Ok(())
    }

    #[test]
    fn double_dash_stops_option_parsing() -> Result<(), CliError> {
        let cmd = parse_args(["--", "--help", "clean"])?;
        assert_eq!(
            cmd,
            Command::Run(RunOptions {
                prompt: Some("--help clean".to_owned()),
                ..RunOptions::default()
            })
        );
        Ok(())
    }

    #[test]
    fn rejects_mutually_exclusive_and_invalid_session_ids() {
        assert!(parse_args(["--resume", "a", "--session", "b"]).is_err());
        assert!(parse_args(["--session", "a", "--resume", "b"]).is_err());
        assert!(parse_args(["--resume", "a", "--resume", "b"]).is_err());
        assert!(parse_args(["--session", "a", "--session", "b"]).is_err());
        assert!(parse_args(["--session=../escape"]).is_err());
        assert!(parse_args(["--resume", "bad/id"]).is_err());
        assert!(parse_args(["--endpoint="]).is_err());
        assert!(parse_args(["--cwd="]).is_err());
        assert!(parse_args(["--mode", "yolo"]).is_err());
        assert!(parse_args(["--unknown"]).is_err());
        assert!(parse_args(["-e"]).is_err());
    }

    #[test]
    fn parses_clean_subcommand_and_handles_non_utf8_cwd_and_errors() -> Result<(), CliError> {
        use std::os::unix::ffi::OsStringExt;

        assert!(parse_args(["clean"]).is_err());
        assert!(parse_args(["clean", "--bogus"]).is_err());
        assert!(parse_args(["clean", "--cache", "extra"]).is_err());
        assert_eq!(
            parse_args(["clean", "--help"])?,
            Command::Help(HelpTopic::Clean)
        );
        let cmd = parse_args(["clean", "--cache", "--cwd", "/tmp/x"])?;
        assert_eq!(
            cmd,
            Command::Clean(CleanArgs {
                options: CleanOptions {
                    cache: true,
                    sessions: false,
                    memory: false,
                    all: false,
                },
                cwd: Some(PathBuf::from("/tmp/x")),
            })
        );

        let non_utf8_flag = OsString::from_vec(b"--cwd=/tmp/dir_\xff".to_vec());
        let non_utf8 = parse_args([
            OsString::from("clean"),
            OsString::from("--all"),
            non_utf8_flag,
        ])?;
        assert_eq!(
            non_utf8,
            Command::Clean(CleanArgs {
                options: CleanOptions {
                    cache: false,
                    sessions: false,
                    memory: false,
                    all: true,
                },
                cwd: Some(PathBuf::from(OsString::from_vec(b"/tmp/dir_\xff".to_vec()))),
            })
        );
        let mem_clean = parse_args(["clean", "--memory"])?;
        assert_eq!(
            mem_clean,
            Command::Clean(CleanArgs {
                options: CleanOptions {
                    cache: false,
                    sessions: false,
                    memory: true,
                    all: false,
                },
                cwd: None,
            })
        );
        assert_eq!(
            parse_args(["mem", "--help"])?,
            Command::Help(HelpTopic::Mem)
        );
        Ok(())
    }
}
