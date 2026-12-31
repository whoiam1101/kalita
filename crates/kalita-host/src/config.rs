/*!
 * Configuration trust boundary and merge resolution between operator user config
 * (`~/.config/kalita/config.toml`) and restricted repository config
 * (`<project>/.kalita/config.toml`), producing validated runtime configurations
 * for [`HostConfig`] and [`RunnerConfig`].
 */
mod load;
mod types;
mod validate;

pub use load::{
    MAX_CONFIG_BYTES, load_project_config, load_user_config, parse_project_config,
    parse_user_config, project_config_path, user_config_path, user_config_path_from,
};
pub use types::{
    ApprovalMode, ApprovalRules, ConfigError, EndpointConfig, EndpointLocality, FormatKind,
    LimitsConfig, PriceConfig, ProjectConfig, ProjectLimitsConfig, TuiConfig, UserConfig,
};
pub use validate::classify_endpoint_url;

use crate::{host::HostConfig, runner::RunnerConfig, unload::UnloadConfig};
use kalita_core::{Limits, Price};
use std::{collections::BTreeSet, time::Duration};
use validate::{validate_project_config, validate_user_config};

/// Validated, security-checked runtime configuration obtained by merging
/// [`UserConfig`], optional [`ProjectConfig`], and an optional CLI endpoint override.
#[derive(Clone, Debug)]
pub struct ResolvedConfig {
    endpoint_name: String,
    endpoint: EndpointConfig,
    locality: EndpointLocality,
    mode: ApprovalMode,
    approval: ApprovalRules,
    limits: Limits,
    default_timeout: Duration,
    max_timeout: Duration,
    tui: TuiConfig,
    all_key_envs: Vec<String>,
}

impl ResolvedConfig {
    #[must_use]
    pub fn endpoint_name(&self) -> &str {
        &self.endpoint_name
    }

    #[must_use]
    pub fn endpoint(&self) -> &EndpointConfig {
        &self.endpoint
    }

    #[must_use]
    pub fn locality(&self) -> EndpointLocality {
        self.locality
    }

    #[must_use]
    pub fn mode(&self) -> ApprovalMode {
        self.mode
    }

    #[must_use]
    pub fn approval(&self) -> &ApprovalRules {
        &self.approval
    }

    #[must_use]
    pub fn limits(&self) -> Limits {
        self.limits
    }

    #[must_use]
    pub fn default_timeout(&self) -> Duration {
        self.default_timeout
    }

    #[must_use]
    pub fn max_timeout(&self) -> Duration {
        self.max_timeout
    }

    #[must_use]
    pub fn tui(&self) -> TuiConfig {
        self.tui
    }

    /// All unique non-empty `key_env` names declared across every endpoint in the
    /// user's configuration (sorted), used to scrub secrets from all non-provider
    /// host child processes regardless of which endpoint is active.
    #[must_use]
    pub fn key_envs(&self) -> &[String] {
        &self.all_key_envs
    }

    /// Build a [`HostConfig`] reflecting resolved limits, approval mode, timeouts,
    /// and endpoint-specific unloading configuration.
    #[must_use]
    pub fn to_host_config(&self) -> HostConfig {
        HostConfig {
            limits: self.limits,
            auto_mode: self.mode == ApprovalMode::Auto,
            default_timeout: self.default_timeout,
            unload: UnloadConfig {
                mode: self.endpoint.unload,
                price: self.endpoint.price.map(Price::from),
                cache_ttl_s: self.endpoint.cache_ttl_s,
            },
            ..HostConfig::default()
        }
    }

    /// Build a [`RunnerConfig`] carrying resolved timeouts and every configured user
    /// `key_env` variable name so non-provider child processes never inherit API keys.
    #[must_use]
    pub fn to_runner_config(&self) -> RunnerConfig {
        RunnerConfig {
            default_timeout: self.default_timeout,
            max_timeout: self.max_timeout,
            key_env: self.all_key_envs.clone(),
            ..RunnerConfig::default()
        }
    }
}

/// Validate and merge `user`, optional `project`, and optional `cli_endpoint` override.
///
/// Security invariants enforced fail-closed:
/// 1. Every user endpoint URL, `key_env`, header, window, price, and limit is validated.
/// 2. Project config cannot define endpoints, URLs, keys, headers, or approval rules.
/// 3. Endpoint selection precedence is `cli_endpoint` > `project.endpoint` > `user.default_endpoint`.
///    When `cli_endpoint` is absent, a `project.endpoint` resolving to a remote host is rejected
///    with [`ConfigError::RemoteEndpointSwitch`] unless `user.default_endpoint` is explicitly set
///    to a remote endpoint. Project config may always select a user-defined local endpoint.
/// 4. Project `mode` may tighten `auto` to `manual`, never weaken `manual` to `auto`.
/// 5. Project `limits` may only tighten caps; raising any limit above the user's effective
///    ceiling (including endpoint window) is rejected with [`ConfigError::LimitRaised`].
pub fn resolve_config(
    user: &UserConfig,
    project: Option<&ProjectConfig>,
    cli_endpoint: Option<&str>,
) -> Result<ResolvedConfig, ConfigError> {
    validate_user_config(user)?;
    if let Some(proj) = project {
        validate_project_config(proj)?;
    }

    let (endpoint_name, raw_endpoint, locality) = select_endpoint(user, project, cli_endpoint)?;

    let mut endpoint = raw_endpoint.clone();
    if endpoint.key_env.as_deref() == Some("") {
        endpoint.key_env = None;
    }

    let mode = resolve_mode(user.mode, project.and_then(|p| p.mode))?;
    let (limits, default_timeout, max_timeout) = resolve_limits(
        &user.limits,
        endpoint.window,
        project.and_then(|p| p.limits),
    )?;
    // Propagate the effective tightened window onto the resolved endpoint so callers
    // passing `resolved.endpoint()` to provider pre-flight checks enforce the same cap.
    endpoint.window = limits.window;

    let all_key_envs: Vec<String> = user
        .endpoint
        .values()
        .filter_map(EndpointConfig::effective_key_env)
        .map(str::to_owned)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();

    Ok(ResolvedConfig {
        endpoint_name,
        endpoint,
        locality,
        mode,
        approval: user.approval.clone(),
        limits,
        default_timeout,
        max_timeout,
        tui: user.tui,
        all_key_envs,
    })
}

fn select_endpoint<'a>(
    user: &'a UserConfig,
    project: Option<&ProjectConfig>,
    cli_endpoint: Option<&str>,
) -> Result<(String, &'a EndpointConfig, EndpointLocality), ConfigError> {
    if let Some(cli_name) = cli_endpoint {
        let ep = user
            .endpoint
            .get(cli_name)
            .ok_or_else(|| ConfigError::UnknownEndpoint {
                name: cli_name.to_owned(),
            })?;
        let locality = classify_endpoint_url(&ep.base_url)?;
        return Ok((cli_name.to_owned(), ep, locality));
    }

    if let Some(proj_name) = project.and_then(|p| p.endpoint.as_deref()) {
        let proj_ep = user
            .endpoint
            .get(proj_name)
            .ok_or_else(|| ConfigError::UnknownEndpoint {
                name: proj_name.to_owned(),
            })?;
        let proj_locality = classify_endpoint_url(&proj_ep.base_url)?;

        if proj_locality == EndpointLocality::Remote {
            match user.default_endpoint.as_deref() {
                Some(default_name) => {
                    let default_ep = user.endpoint.get(default_name).ok_or_else(|| {
                        ConfigError::UnknownEndpoint {
                            name: default_name.to_owned(),
                        }
                    })?;
                    let default_locality = classify_endpoint_url(&default_ep.base_url)?;
                    if default_locality != EndpointLocality::Remote {
                        return Err(ConfigError::RemoteEndpointSwitch {
                            from: Some(default_name.to_owned()),
                            to: proj_name.to_owned(),
                        });
                    }
                }
                None => {
                    return Err(ConfigError::RemoteEndpointSwitch {
                        from: None,
                        to: proj_name.to_owned(),
                    });
                }
            }
        }
        return Ok((proj_name.to_owned(), proj_ep, proj_locality));
    }

    if let Some(default_name) = user.default_endpoint.as_deref() {
        let default_ep =
            user.endpoint
                .get(default_name)
                .ok_or_else(|| ConfigError::UnknownEndpoint {
                    name: default_name.to_owned(),
                })?;
        let locality = classify_endpoint_url(&default_ep.base_url)?;
        return Ok((default_name.to_owned(), default_ep, locality));
    }

    Err(ConfigError::NoEndpointSelected)
}

fn resolve_mode(
    user_mode: ApprovalMode,
    project_mode: Option<ApprovalMode>,
) -> Result<ApprovalMode, ConfigError> {
    match (user_mode, project_mode) {
        (ApprovalMode::Manual, Some(ApprovalMode::Auto)) => Err(ConfigError::ModeWeakened),
        (_, Some(mode)) | (mode, None) => Ok(mode),
    }
}

fn resolve_limits(
    user: &LimitsConfig,
    endpoint_window: u64,
    project: Option<ProjectLimitsConfig>,
) -> Result<(Limits, Duration, Duration), ConfigError> {
    let user_turns = user.turns;
    let user_cost = user.cost;
    let user_window = user
        .window
        .map_or(endpoint_window, |w| w.min(endpoint_window));
    let user_default_timeout_s = user.default_timeout_s;
    let user_max_timeout_s = user.max_timeout_s;

    let mut turns = user_turns;
    let mut cost = user_cost;
    let mut window = user_window;
    let mut default_timeout_s = user_default_timeout_s;
    let mut max_timeout_s = user_max_timeout_s;

    if let Some(proj) = project {
        if let Some(pt) = proj.turns {
            if pt > user_turns {
                return Err(ConfigError::LimitRaised {
                    field: "turns",
                    user_ceiling: user_turns.to_string(),
                    project_value: pt.to_string(),
                });
            }
            turns = pt;
        }
        if let Some(pc) = proj.cost {
            if pc > user_cost {
                return Err(ConfigError::LimitRaised {
                    field: "cost",
                    user_ceiling: user_cost.to_string(),
                    project_value: pc.to_string(),
                });
            }
            cost = pc;
        }
        if let Some(pw) = proj.window {
            if pw > user_window {
                return Err(ConfigError::LimitRaised {
                    field: "window",
                    user_ceiling: user_window.to_string(),
                    project_value: pw.to_string(),
                });
            }
            window = pw;
        }
        if let Some(pm) = proj.max_timeout_s {
            if pm > user_max_timeout_s {
                return Err(ConfigError::LimitRaised {
                    field: "max_timeout_s",
                    user_ceiling: user_max_timeout_s.to_string(),
                    project_value: pm.to_string(),
                });
            }
            max_timeout_s = pm;
        }
        if let Some(pd) = proj.default_timeout_s {
            if pd > user_default_timeout_s {
                return Err(ConfigError::LimitRaised {
                    field: "default_timeout_s",
                    user_ceiling: user_default_timeout_s.to_string(),
                    project_value: pd.to_string(),
                });
            }
            // Invariant: `validate_user_config` (`user_default <= user_max`) and
            // `validate_project_config` (`proj_default <= proj_max` when both set)
            // guarantee `pd <= max_timeout_s`.
            default_timeout_s = pd;
        }
        // If project lowered `max_timeout_s` without setting `default_timeout_s`, clamp default.
        default_timeout_s = default_timeout_s.min(max_timeout_s);
    }

    Ok((
        Limits {
            turns,
            cost,
            window,
        },
        Duration::from_secs(default_timeout_s),
        Duration::from_secs(max_timeout_s),
    ))
}
