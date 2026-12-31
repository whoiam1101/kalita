/*!
 * Entry point for the `kalita` CLI binary wiring `kalita-mem` multicall
 * dispatch, argument parsing, `kalita clean`, `kalita mem`, and headless or
 * interactive session execution.
 */
mod clean_cmd;
mod cli;
mod mem_broker;
mod mem_cli;
mod mem_client;
mod mem_cmd;
mod mem_session;
mod run;
mod session_fs;
mod signal;
mod tui_run;
mod ui;

use std::{
    env,
    io::{self, Write},
    path::Path,
    process::ExitCode,
};

fn main() -> ExitCode {
    let mut args = env::args_os();
    let is_mem_client = args
        .next()
        .as_deref()
        .and_then(|arg0| Path::new(arg0).file_name())
        .is_some_and(|name| name == "kalita-mem");

    if is_mem_client {
        return ExitCode::from(mem_client::run(args));
    }

    let code = match cli::parse_args(args) {
        Ok(cli::Command::Help(topic)) => {
            let text = cli::help_text(topic);
            let mut stdout = io::stdout().lock();
            if stdout.write_all(text.as_bytes()).is_err() || stdout.flush().is_err() {
                ui::EXIT_ERROR
            } else {
                ui::EXIT_OK
            }
        }
        Ok(cli::Command::Version) => {
            let mut stdout = io::stdout().lock();
            let line = format!("kalita {}\n", env!("CARGO_PKG_VERSION"));
            if stdout.write_all(line.as_bytes()).is_err() || stdout.flush().is_err() {
                ui::EXIT_ERROR
            } else {
                ui::EXIT_OK
            }
        }
        Ok(cli::Command::Clean(args)) => clean_cmd::execute(&args),
        Ok(cli::Command::Mem(args)) => mem_cmd::execute(&args),
        Ok(cli::Command::Run(opts)) => run::execute(opts),
        Err(err) => {
            ui::write_error(&err.to_string());
            ui::EXIT_ERROR
        }
    };
    ExitCode::from(code)
}
