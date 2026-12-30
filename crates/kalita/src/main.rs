/*!
 * Entry point for the `kalita` CLI binary wiring argument parsing,
 * `kalita clean`, and headless or interactive session execution.
 */
mod clean_cmd;
mod cli;
mod run;
mod session_fs;
mod signal;
mod ui;

use std::{
    env,
    io::{self, Write},
    process::ExitCode,
};

fn main() -> ExitCode {
    let code = match cli::parse_args(env::args_os().skip(1)) {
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
        Ok(cli::Command::Run(opts)) => run::execute(opts),
        Err(err) => {
            ui::write_error(&err.to_string());
            ui::EXIT_ERROR
        }
    };
    ExitCode::from(code)
}
