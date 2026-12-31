/*!
 * Session bootstrap helpers for `run`: user/project configuration resolution,
 * provider format/endpoint wiring, fresh `.kalita/` establishment with trust
 * rollback, and bounded stdin prompt reading.
 */
use crate::{
    cli::{RunOptions, SessionArg},
    mem_cmd::enforce_trust,
    session_fs::{
        FreshKalitaOutcome, create_fresh_kalita_dir, remove_empty_kalita_dir,
        reserve_generated_session_dir, reserve_new_session_dir,
    },
    ui::{self, EXIT_ERROR},
};
use kalita_core::Price;
use kalita_host::{
    ApprovalMode, ConfigError, EndpointConfig, FormatKind, ResolvedConfig, TrustOutcome,
    TrustStore, load_project_config, load_user_config, resolve_config, user_config_path,
};
use kalita_provider::{AnthropicFormat, ChatFormat, Endpoint, Format, ResponsesFormat};
use std::{
    io::{self, Read},
    path::Path,
    sync::Arc,
};

/// Maximum stdin prompt size read in headless or interactive REPL mode (16 MiB).
pub(super) const MAX_STDIN_PROMPT_BYTES: usize = 16 * 1024 * 1024;

pub(super) struct EffectiveConfig {
    pub(super) resolved: ResolvedConfig,
    pub(super) mode: ApprovalMode,
}

pub(super) fn establish_fresh_kalita(
    project_root: &Path,
    trust_store: &TrustStore,
    can_prompt: bool,
    opts: &RunOptions,
    cfg: &mut EffectiveConfig,
) -> Result<(), u8> {
    match create_fresh_kalita_dir(project_root) {
        Ok(FreshKalitaOutcome::Created) => {
            if let Err(err) = trust_store.record(project_root) {
                remove_empty_kalita_dir(project_root);
                ui::write_error(&format!("failed to record repository trust: {err}"));
                return Err(EXIT_ERROR);
            }
            Ok(())
        }
        Ok(FreshKalitaOutcome::AlreadyExists) => {
            // Concurrent `.kalita/` creation race: re-run trust gate and reload project config.
            let (_, rechecked) = enforce_trust(project_root, can_prompt)?;
            if rechecked == TrustOutcome::Fresh {
                ui::write_error("project '.kalita/' directory changed concurrently during startup");
                return Err(EXIT_ERROR);
            }
            *cfg = load_and_resolve_config(project_root, opts, true).map_err(|msg| {
                ui::write_error(&msg);
                EXIT_ERROR
            })?;
            Ok(())
        }
        Err(msg) => {
            ui::write_error(&msg);
            Err(EXIT_ERROR)
        }
    }
}

pub(super) fn load_and_resolve_config(
    project_root: &Path,
    opts: &RunOptions,
    allow_project_config: bool,
) -> Result<EffectiveConfig, String> {
    let user_path = user_config_path().map_err(|err| err.to_string())?;
    let user_cfg = load_user_config(&user_path).map_err(|err| err.to_string())?;
    let project_cfg = if allow_project_config {
        match load_project_config(project_root) {
            Ok(cfg) => cfg,
            Err(ConfigError::NotFound { .. }) => None,
            Err(err) => return Err(err.to_string()),
        }
    } else {
        None
    };

    let resolved = resolve_config(&user_cfg, project_cfg.as_ref(), opts.endpoint.as_deref())
        .map_err(|err| err.to_string())?;
    let project_mode = project_cfg.as_ref().and_then(|p| p.mode);
    let mode = match opts.mode {
        Some(ApprovalMode::Manual) => ApprovalMode::Manual,
        Some(ApprovalMode::Auto) if project_mode != Some(ApprovalMode::Manual) => {
            ApprovalMode::Auto
        }
        Some(ApprovalMode::Auto) | None => resolved.mode(),
    };
    Ok(EffectiveConfig { resolved, mode })
}

pub(super) fn resolve_initial_prompt(
    positional: Option<String>,
    stdin_is_tty: bool,
) -> Result<Option<String>, String> {
    if let Some(prompt) = positional {
        if prompt.trim().is_empty() {
            return Err("prompt must not be empty".to_owned());
        }
        return Ok(Some(prompt));
    }
    if !stdin_is_tty {
        return read_bounded_stdin();
    }
    Ok(None)
}

fn read_bounded_stdin() -> Result<Option<String>, String> {
    let mut buf = Vec::new();
    let limit = (MAX_STDIN_PROMPT_BYTES as u64).saturating_add(1);
    io::stdin()
        .lock()
        .take(limit)
        .read_to_end(&mut buf)
        .map_err(|err| format!("failed to read prompt from stdin: {err}"))?;
    if buf.len() > MAX_STDIN_PROMPT_BYTES {
        return Err(format!(
            "stdin prompt exceeds maximum size of {MAX_STDIN_PROMPT_BYTES} bytes"
        ));
    }
    let text =
        String::from_utf8(buf).map_err(|err| format!("stdin prompt is not valid UTF-8: {err}"))?;
    Ok((!text.trim().is_empty()).then_some(text))
}

pub(super) fn reserve_session_id(project_root: &Path, arg: SessionArg) -> Result<String, String> {
    match arg {
        SessionArg::Resume(id) => Ok(id),
        SessionArg::New(id) => {
            reserve_new_session_dir(project_root, &id)?;
            Ok(id)
        }
        SessionArg::Auto => reserve_generated_session_dir(project_root),
    }
}

pub(super) fn build_format(kind: FormatKind) -> Arc<dyn Format> {
    match kind {
        FormatKind::Anthropic => Arc::new(AnthropicFormat),
        FormatKind::Responses => Arc::new(ResponsesFormat),
        FormatKind::Chat => Arc::new(ChatFormat),
    }
}

pub(super) fn build_endpoint(ep: &EndpointConfig, format: Arc<dyn Format>) -> Endpoint {
    Endpoint {
        format,
        base_url: ep.base_url.clone(),
        model: ep.model.clone(),
        key_env: ep.key_env.clone(),
        window: ep.window,
        headers: ep.headers.clone().into_iter().collect(),
        extra: serde_json::Value::Object(ep.extra.clone().into_iter().collect()),
        price: ep.price.map(Price::from),
        cache_ttl_s: ep.cache_ttl_s,
    }
}
