/*!
 * Execution of the `kalita clean` subcommand with sanitized status reporting
 * and non-zero exit when cleanup fails or skips actively locked sessions or memory.
 */
use crate::{cli::CleanArgs, ui};
use kalita_core::sanitize::sanitize_single_line;
use kalita_host::clean_project;
use std::{env, path};

/// Run `kalita clean` and return a deterministic process exit code.
#[must_use]
pub fn execute(args: &CleanArgs) -> u8 {
    let raw_root = match &args.cwd {
        Some(dir) => dir.clone(),
        None => match env::current_dir() {
            Ok(dir) => dir,
            Err(err) => {
                ui::write_error(&format!("failed to determine current directory: {err}"));
                return ui::EXIT_ERROR;
            }
        },
    };
    let project_root = match path::absolute(&raw_root) {
        Ok(abs) => abs,
        Err(err) => {
            ui::write_error(&format!("failed to resolve project directory: {err}"));
            return ui::EXIT_ERROR;
        }
    };

    let report = match clean_project(&project_root, args.options) {
        Ok(report) => report,
        Err(err) => {
            ui::write_error(&err.to_string());
            return ui::EXIT_ERROR;
        }
    };

    let mut reported_any = false;
    let mut skipped_any = false;
    if report.removed_cache {
        ui::write_status("removed .kalita/cache/");
        reported_any = true;
    }
    if !report.removed_sessions.is_empty() {
        let names: Vec<String> = report
            .removed_sessions
            .iter()
            .map(|id| sanitize_single_line(id))
            .collect();
        ui::write_status(&format!(
            "removed {} session(s): {}",
            names.len(),
            names.join(", ")
        ));
        reported_any = true;
    }
    if report.removed_memory {
        ui::write_status("removed .kalita/memory/");
        reported_any = true;
    }
    if !report.skipped_active_sessions.is_empty() {
        let names: Vec<String> = report
            .skipped_active_sessions
            .iter()
            .map(|id| sanitize_single_line(id))
            .collect();
        ui::write_status(&format!(
            "skipped {} active session(s): {}",
            names.len(),
            names.join(", ")
        ));
        skipped_any = true;
    }
    if report.skipped_active_memory {
        ui::write_status("skipped active .kalita/memory/");
        skipped_any = true;
    }
    if skipped_any {
        return ui::EXIT_ERROR;
    }
    if !reported_any {
        ui::write_status("nothing to clean");
    }

    ui::EXIT_OK
}
