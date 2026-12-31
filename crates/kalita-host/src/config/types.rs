/*!
 * Configuration schema and typed error definitions for user config
 * (`~/.config/kalita/config.toml`) and restricted project config
 * (`<project>/.kalita/config.toml`), enforcing `deny_unknown_fields` across all
 * structs so forged or privileged keys fail closed at parse time.
 */
use crate::{
    runner::{DEFAULT_MAX_TIMEOUT, DEFAULT_TIMEOUT},
    unload::{DEFAULT_CACHE_TTL_SECS, UnloadMode},
};
use kalita_core::Price;
use serde::{Deserialize, Deserializer, de::Error as DeError};
use std::{collections::BTreeMap, error::Error, fmt, io, path::PathBuf};
use url::Url;

/// Execution approval mode (`auto` by default on isolated machines, optional `manual`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalMode {
    #[default]
    Auto,
    Manual,
}

impl fmt::Display for ApprovalMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Auto => f.write_str("auto"),
            Self::Manual => f.write_str("manual"),
        }
    }
}

/// Wire protocol family spoken by a configured model endpoint.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum FormatKind {
    Anthropic,
    Responses,
    Chat,
}

impl fmt::Display for FormatKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Anthropic => f.write_str("anthropic"),
            Self::Responses => f.write_str("responses"),
            Self::Chat => f.write_str("chat"),
        }
    }
}

/// Network locality classification derived from an endpoint's `base_url` host.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EndpointLocality {
    /// Loopback host (`localhost`, `localhost.`, `127.0.0.0/8`, `::1`, or `::ffff:127.0.0.0/8`).
    Local,
    /// Any non-loopback host.
    Remote,
}

/// Token pricing in dollars per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PriceConfig {
    pub input: f64,
    pub cached: f64,
    pub cache_write: f64,
    pub output: f64,
}

impl From<PriceConfig> for Price {
    fn from(value: PriceConfig) -> Self {
        Self {
            input: value.input,
            cached: value.cached,
            cache_write: value.cache_write,
            output: value.output,
        }
    }
}

/// User-owned endpoint definition under `[endpoint.<name>]` in user config.
#[derive(Clone, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointConfig {
    pub format: FormatKind,
    pub base_url: String,
    #[serde(default)]
    pub key_env: Option<String>,
    pub model: String,
    pub window: u64,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default, deserialize_with = "deserialize_extra")]
    pub extra: BTreeMap<String, serde_json::Value>,
    #[serde(default)]
    pub price: Option<PriceConfig>,
    #[serde(default = "default_cache_ttl_s")]
    pub cache_ttl_s: u64,
    #[serde(default, deserialize_with = "deserialize_unload_mode")]
    pub unload: UnloadMode,
}

impl EndpointConfig {
    /// Return the configured `key_env` variable name if set and non-empty.
    #[must_use]
    pub fn effective_key_env(&self) -> Option<&str> {
        self.key_env.as_deref().filter(|name| !name.is_empty())
    }
}

impl fmt::Debug for EndpointConfig {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Strip userinfo/query/fragment from base_url and log header names only so
        // secrets in headers or URLs never leak through Debug formatting.
        let safe_url = sanitize_url_for_debug(&self.base_url);
        let header_names: Vec<&str> = self.headers.keys().map(String::as_str).collect();
        f.debug_struct("EndpointConfig")
            .field("format", &self.format)
            .field("base_url", &safe_url)
            .field("key_env", &self.key_env)
            .field("model", &self.model)
            .field("window", &self.window)
            .field("header_names", &header_names)
            .field("extra", &self.extra)
            .field("price", &self.price)
            .field("cache_ttl_s", &self.cache_ttl_s)
            .field("unload", &self.unload)
            .finish()
    }
}

fn sanitize_url_for_debug(raw: &str) -> String {
    let Ok(mut parsed) = Url::parse(raw) else {
        return "<invalid-url>".to_owned();
    };
    let _ = parsed.set_username("");
    let _ = parsed.set_password(None);
    parsed.set_query(None);
    parsed.set_fragment(None);
    parsed.into()
}

/// User-owned command approval rules (`allow` / `ask` / `deny`).
#[derive(Clone, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ApprovalRules {
    #[serde(default)]
    pub allow: Vec<String>,
    #[serde(default)]
    pub ask: Vec<String>,
    #[serde(default)]
    pub deny: Vec<String>,
}

/// User-owned execution caps and timeouts.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LimitsConfig {
    #[serde(default = "default_turns")]
    pub turns: u32,
    #[serde(default = "default_cost")]
    pub cost: f64,
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default = "default_timeout_s")]
    pub default_timeout_s: u64,
    #[serde(default = "default_max_timeout_s")]
    pub max_timeout_s: u64,
}

impl Default for LimitsConfig {
    fn default() -> Self {
        Self {
            turns: default_turns(),
            cost: default_cost(),
            window: None,
            default_timeout_s: default_timeout_s(),
            max_timeout_s: default_max_timeout_s(),
        }
    }
}

/// User-owned terminal UI preferences under `[tui]` in user config.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TuiConfig {
    #[serde(default = "default_true")]
    pub mouse_capture: bool,
    #[serde(default = "default_true")]
    pub osc52: bool,
    #[serde(default)]
    pub subtle_tint: bool,
    #[serde(default = "default_max_prose_width")]
    pub max_prose_width: u16,
}

impl Default for TuiConfig {
    fn default() -> Self {
        Self {
            mouse_capture: default_true(),
            osc52: default_true(),
            subtle_tint: false,
            max_prose_width: default_max_prose_width(),
        }
    }
}

/// Operator configuration loaded from `$XDG_CONFIG_HOME/kalita/config.toml`
/// (or `$HOME/.config/kalita/config.toml`).
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct UserConfig {
    #[serde(default)]
    pub mode: ApprovalMode,
    #[serde(default)]
    pub default_endpoint: Option<String>,
    #[serde(default)]
    pub endpoint: BTreeMap<String, EndpointConfig>,
    #[serde(default)]
    pub approval: ApprovalRules,
    #[serde(default)]
    pub limits: LimitsConfig,
    #[serde(default)]
    pub tui: TuiConfig,
}

/// Optional limit tightening declared in `<project>/.kalita/config.toml`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectLimitsConfig {
    #[serde(default)]
    pub turns: Option<u32>,
    #[serde(default)]
    pub cost: Option<f64>,
    #[serde(default)]
    pub window: Option<u64>,
    #[serde(default)]
    pub default_timeout_s: Option<u64>,
    #[serde(default)]
    pub max_timeout_s: Option<u64>,
}

/// Restricted repository-local configuration loaded from `<project>/.kalita/config.toml`.
///
/// Project config may only select a user-defined endpoint by name, tighten `auto`
/// to `manual`, and lower execution limits. Endpoints, URLs, `key_env`, headers,
/// extra parameters, and approval rules are rejected at parse time.
#[derive(Clone, Debug, Default, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ProjectConfig {
    #[serde(default)]
    pub endpoint: Option<String>,
    #[serde(default)]
    pub mode: Option<ApprovalMode>,
    #[serde(default)]
    pub limits: Option<ProjectLimitsConfig>,
}

/// Typed errors produced while locating, reading, parsing, validating, or merging configs.
#[derive(Debug)]
pub enum ConfigError {
    /// Neither `XDG_CONFIG_HOME` nor `HOME` resolved to an absolute directory.
    MissingHomeDir,
    /// Config file (or its parent directory) was not found.
    NotFound { path: PathBuf },
    /// Refused to follow a symlink on a config directory or file.
    Symlink { path: PathBuf },
    /// Expected a directory component (e.g., `.kalita`) but found another file type.
    NotDirectory { path: PathBuf },
    /// Expected a regular file (rejecting FIFOs, devices, sockets, directories).
    NotRegularFile { path: PathBuf },
    /// Config file exceeded the bounded size cap.
    TooLarge { path: PathBuf, max_bytes: usize },
    /// TOML syntax, type, or unknown-field parse failure.
    Parse {
        path: Option<PathBuf>,
        message: String,
    },
    /// Semantic validation failure on a specific field.
    Invalid { field: String, reason: String },
    /// Referenced endpoint name does not exist in user config.
    UnknownEndpoint { name: String },
    /// Neither CLI override, project config, nor user `default_endpoint` selected an endpoint.
    NoEndpointSelected,
    /// Project config attempted to activate a remote endpoint without an explicit remote user default.
    RemoteEndpointSwitch { from: Option<String>, to: String },
    /// Project config attempted to weaken `manual` mode to `auto`.
    ModeWeakened,
    /// Project config attempted to raise a limit above the user's effective ceiling.
    LimitRaised {
        field: &'static str,
        user_ceiling: String,
        project_value: String,
    },
    /// Underlying filesystem or I/O error.
    Io(io::Error),
}

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingHomeDir => write!(
                f,
                "cannot resolve user config path: neither XDG_CONFIG_HOME nor HOME is an absolute path"
            ),
            Self::NotFound { path } => write!(f, "config file not found: {}", path.display()),
            Self::Symlink { path } => {
                write!(f, "refusing to follow symlink at {}", path.display())
            }
            Self::NotDirectory { path } => {
                write!(f, "expected directory at {}", path.display())
            }
            Self::NotRegularFile { path } => {
                write!(f, "config path is not a regular file: {}", path.display())
            }
            Self::TooLarge { path, max_bytes } => write!(
                f,
                "config file {} exceeds maximum size of {max_bytes} bytes",
                path.display()
            ),
            Self::Parse {
                path: Some(path),
                message,
            } => write!(f, "failed to parse {}: {message}", path.display()),
            Self::Parse {
                path: None,
                message,
            } => write!(f, "failed to parse config TOML: {message}"),
            Self::Invalid { field, reason } => {
                write!(f, "invalid config field '{field}': {reason}")
            }
            Self::UnknownEndpoint { name } => {
                write!(f, "endpoint '{name}' is not defined in user config")
            }
            Self::NoEndpointSelected => write!(
                f,
                "no endpoint selected (set default_endpoint in user config or pass an endpoint)"
            ),
            Self::RemoteEndpointSwitch {
                from: Some(from),
                to,
            } => write!(
                f,
                "project config cannot switch local default endpoint '{from}' to remote endpoint '{to}'"
            ),
            Self::RemoteEndpointSwitch { from: None, to } => write!(
                f,
                "project config cannot select remote endpoint '{to}' without a remote user default_endpoint or CLI override"
            ),
            Self::ModeWeakened => write!(
                f,
                "project config cannot weaken approval mode from manual to auto"
            ),
            Self::LimitRaised {
                field,
                user_ceiling,
                project_value,
            } => write!(
                f,
                "project config cannot raise limits.{field} to {project_value} above user ceiling {user_ceiling}"
            ),
            Self::Io(err) => write!(f, "config I/O error: {err}"),
        }
    }
}

impl Error for ConfigError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            _ => None,
        }
    }
}

impl From<io::Error> for ConfigError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

const fn default_turns() -> u32 {
    50
}

const fn default_cost() -> f64 {
    10.0
}

const fn default_timeout_s() -> u64 {
    DEFAULT_TIMEOUT.as_secs()
}

const fn default_max_timeout_s() -> u64 {
    DEFAULT_MAX_TIMEOUT.as_secs()
}

const fn default_cache_ttl_s() -> u64 {
    DEFAULT_CACHE_TTL_SECS
}

const fn default_true() -> bool {
    true
}

const fn default_max_prose_width() -> u16 {
    100
}

fn deserialize_unload_mode<'de, D: Deserializer<'de>>(de: D) -> Result<UnloadMode, D::Error> {
    let raw = String::deserialize(de)?;
    match raw.as_str() {
        "off" => Ok(UnloadMode::Off),
        "count" => Ok(UnloadMode::Count),
        "on" => Ok(UnloadMode::Apply),
        other => Err(D::Error::custom(format!(
            "invalid unload mode '{other}': expected one of 'off', 'count', 'on'"
        ))),
    }
}

/// Deserialize `extra` via `toml::Value` so non-finite floats (`nan`/`inf`) and TOML
/// datetimes are rejected fail-closed instead of silently converting to `null` or
/// internal wrapper objects via `serde_json::Value`.
fn deserialize_extra<'de, D: Deserializer<'de>>(
    de: D,
) -> Result<BTreeMap<String, serde_json::Value>, D::Error> {
    let raw = BTreeMap::<String, toml::Value>::deserialize(de)?;
    let mut out = BTreeMap::new();
    for (key, value) in raw {
        let json = toml_value_to_json(value).map_err(D::Error::custom)?;
        out.insert(key, json);
    }
    Ok(out)
}

fn toml_value_to_json(value: toml::Value) -> Result<serde_json::Value, &'static str> {
    match value {
        toml::Value::String(s) => Ok(serde_json::Value::String(s)),
        toml::Value::Integer(i) => Ok(serde_json::Value::Number(i.into())),
        toml::Value::Float(f) => serde_json::Number::from_f64(f)
            .map(serde_json::Value::Number)
            .ok_or("extra must not contain non-finite floats (NaN or Infinity)"),
        toml::Value::Boolean(b) => Ok(serde_json::Value::Bool(b)),
        toml::Value::Datetime(_) => Err("extra must not contain TOML datetime values"),
        toml::Value::Array(arr) => {
            let mut items = Vec::with_capacity(arr.len());
            for elem in arr {
                items.push(toml_value_to_json(elem)?);
            }
            Ok(serde_json::Value::Array(items))
        }
        toml::Value::Table(tbl) => {
            let mut map = serde_json::Map::with_capacity(tbl.len());
            for (k, v) in tbl {
                map.insert(k, toml_value_to_json(v)?);
            }
            Ok(serde_json::Value::Object(map))
        }
    }
}
