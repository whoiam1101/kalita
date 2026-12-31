/*!
 * Interactive TUI repository trust confirmation helpers: converts
 * symlink-safe `UnfamiliarKalita` inventories into `TrustPromptDto`, resolves
 * `TrustOnce` / `TrustPersist` / `Abort` via the TUI channels before loading
 * project state, and handles fresh `.kalita/` creation races.
 */
use crate::{
    cli::RunOptions,
    run::setup::{EffectiveConfig, load_and_resolve_config},
    session_fs::{FreshKalitaOutcome, create_fresh_kalita_dir, remove_empty_kalita_dir},
};
use kalita_host::{TrustOutcome, TrustStatus, TrustStore, UnfamiliarKalita};
use kalita_tui::{TrustChoice, TrustPromptDto, UiAction, UiEvent};
use std::{path::Path, sync::mpsc};

pub(crate) enum TrustFlowAbort {
    Refused,
    Error(String),
}

pub(crate) fn resolve_trust_in_tui(
    status: TrustStatus,
    trust_store: &TrustStore,
    ui_tx: &mpsc::Sender<UiEvent>,
    actions_rx: &mpsc::Receiver<UiAction>,
) -> Result<TrustOutcome, TrustFlowAbort> {
    let info = match status {
        TrustStatus::Fresh => return Ok(TrustOutcome::Fresh),
        TrustStatus::Trusted => return Ok(TrustOutcome::Trusted),
        TrustStatus::Untrusted(info) => info,
    };

    let dto = build_trust_prompt_dto(&info);
    if ui_tx.send(UiEvent::TrustPrompt(dto)).is_err() {
        return Err(TrustFlowAbort::Refused);
    }

    loop {
        match actions_rx.recv() {
            Ok(UiAction::TrustDecision(TrustChoice::TrustOnce)) => {
                return Ok(TrustOutcome::TrustedOnce);
            }
            Ok(UiAction::TrustDecision(TrustChoice::TrustPersist)) => {
                trust_store
                    .record(&info.project_root)
                    .map_err(|err| TrustFlowAbort::Error(err.to_string()))?;
                return Ok(TrustOutcome::TrustedAndPersisted);
            }
            Ok(UiAction::TrustDecision(TrustChoice::Abort) | UiAction::Quit) | Err(_) => {
                return Err(TrustFlowAbort::Refused);
            }
            Ok(_) => {}
        }
    }
}

pub(crate) fn establish_fresh_kalita_tui(
    project_root: &Path,
    trust_store: &TrustStore,
    opts: &RunOptions,
    cfg: &mut EffectiveConfig,
    ui_tx: &mpsc::Sender<UiEvent>,
    actions_rx: &mpsc::Receiver<UiAction>,
) -> Result<(), TrustFlowAbort> {
    match create_fresh_kalita_dir(project_root) {
        Ok(FreshKalitaOutcome::Created) => {
            if let Err(err) = trust_store.record(project_root) {
                remove_empty_kalita_dir(project_root);
                return Err(TrustFlowAbort::Error(format!(
                    "failed to record repository trust: {err}"
                )));
            }
            Ok(())
        }
        Ok(FreshKalitaOutcome::AlreadyExists) => {
            let recheck = trust_store
                .check(project_root)
                .map_err(|err| TrustFlowAbort::Error(err.to_string()))?;
            let rechecked = resolve_trust_in_tui(recheck, trust_store, ui_tx, actions_rx)?;
            if rechecked == TrustOutcome::Fresh {
                return Err(TrustFlowAbort::Error(
                    "project '.kalita/' directory changed concurrently during startup".to_owned(),
                ));
            }
            *cfg =
                load_and_resolve_config(project_root, opts, true).map_err(TrustFlowAbort::Error)?;
            Ok(())
        }
        Err(msg) => Err(TrustFlowAbort::Error(msg)),
    }
}

/// Convert a symlink-safe [`UnfamiliarKalita`] inspection into a [`TrustPromptDto`].
#[must_use]
pub fn build_trust_prompt_dto(info: &UnfamiliarKalita) -> TrustPromptDto {
    let mut entries = Vec::new();
    if info.has_config {
        entries.push("config.toml".to_owned());
    }
    if info.has_sessions {
        entries.push("sessions/".to_owned());
    }
    if info.has_memory {
        entries.push("memory/".to_owned());
    }
    if info.has_teams {
        entries.push("teams/".to_owned());
    }
    for other in &info.other_entries {
        entries.push(other.clone());
    }
    for sym in &info.symlinks {
        entries.push(format!("symlink: {sym}"));
    }
    if info.truncated_entries > 0 {
        entries.push(format!("... and {} more", info.truncated_entries));
    }

    let config_summary = if info.has_config {
        "Project .kalita/config.toml present (may only tighten limits or switch auto -> manual; endpoints, keys, and rules are ignored). Foreign sessions will not auto-resume.".to_owned()
    } else {
        "No .kalita/config.toml found. Foreign sessions will not auto-resume.".to_owned()
    };

    TrustPromptDto {
        repo_path: info.project_root.to_string_lossy().into_owned(),
        entries,
        config_summary,
    }
}
