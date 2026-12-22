use std::collections::BTreeMap;
use std::io;
use std::path::{Path, PathBuf};

use foreman_protocol::models::PAIR_ROLE_KEYS;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::models::{find_model, is_valid_effort, validate_designer_model};

mod files;
pub use files::{
    read_config_with_leftover_keys, read_repo_config, read_system_config_readonly,
    read_user_config, user_config_path, write_user_config_atomic_0600,
};

pub const SYSTEM_CONFIG_PATH: &str = "/etc/pair/config.json";
pub const REPO_CONFIG_REL: &str = ".pair.json";
pub const MAX_PAIR_CONFIG_BYTES: usize = crate::MAX_CONFIG_BYTES;

pub const KNOWN_CONFIG_KEYS: &[&str] = &[
    "implementer_attribution",
    "post_as",
    "app_id",
    "private_key_path",
    "max_rounds",
    "qa_wait_seconds",
    "auto_merge",
    "review_mode",
    "split_min_lines",
    "evidence_repeat",
    "reviewer_runner",
    "reviewer_user",
    "broker_runner",
    "broker_user",
    "qa_runner",
    "qa_user",
];
pub const LEGACY_KEYS: &[&str] = &["harness", "model", "effort", "single_verify"];
pub const IGNORED_KEYS: &[&str] = &["triage", "split_threshold", "sweep_model", "sweep_effort"];

#[derive(Debug, Error)]
pub enum PairConfigError {
    #[error("{origin}: {reason}")]
    Invalid { origin: String, reason: String },
    #[error("cannot access Pair config {}: {source}", .path.display())]
    Io { path: PathBuf, source: io::Error },
    #[error("untrusted system config {}: {source}", .path.display())]
    UntrustedSystem {
        path: PathBuf,
        source: foreman_ipc::TrustedFileError,
    },
}

impl PairConfigError {
    fn invalid(origin: impl Into<String>, reason: impl Into<String>) -> Self {
        Self::Invalid {
            origin: origin.into(),
            reason: reason.into(),
        }
    }
}

#[derive(Clone, Copy)]
pub struct ConfigLayer<'a> {
    pub source: &'a str,
    pub values: &'a Map<String, Value>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct RepoConfig {
    pub path: PathBuf,
    pub values: Map<String, Value>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
pub struct LeftoverRoleKey {
    pub path: String,
    pub key: String,
}

impl LeftoverRoleKey {
    pub fn warning(&self) -> String {
        format!(
            "{}: {} is ignored. Use foreman roles set",
            self.path, self.key
        )
    }
}

#[derive(Default)]
pub struct PairConfigLayers<'a> {
    pub system: Option<ConfigLayer<'a>>,
    pub user: Option<ConfigLayer<'a>>,
    pub repo: Option<ConfigLayer<'a>>,
    pub foreman_yml: Option<ConfigLayer<'a>>,
    pub launcher: Option<ConfigLayer<'a>>,
    pub cli: Option<ConfigLayer<'a>>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ResolvedPairConfig {
    pub config: Map<String, Value>,
    pub sources: BTreeMap<String, String>,
    pub leftover_role_keys: Vec<LeftoverRoleKey>,
}

pub fn parse_config(source: &str, bytes: &[u8]) -> Result<Map<String, Value>, PairConfigError> {
    if bytes.len() > MAX_PAIR_CONFIG_BYTES {
        return Err(PairConfigError::invalid(
            source,
            "Pair config exceeds maximum size",
        ));
    }
    serde_json::from_slice(bytes).map_err(|err| PairConfigError::invalid(source, err.to_string()))
}

pub fn validate_config_key(key: &str) -> Result<(), String> {
    if LEGACY_KEYS.contains(&key) {
        return Err(format!(
            "legacy config key {key:?} has been retired. Use foreman roles set for role selection"
        ));
    }
    if !KNOWN_CONFIG_KEYS.contains(&key) && !PAIR_ROLE_KEYS.contains(&key) {
        return Err(format!("unknown config key {key:?}"));
    }
    Ok(())
}

fn choices(key: &str) -> Option<&'static [&'static str]> {
    Some(match key {
        "implementer_attribution" => &["on", "off"],
        "post_as" => &["self", "bot"],
        "auto_merge" => &["off", "squash", "merge", "rebase"],
        "review_mode" => &["single", "split", "auto"],
        "evidence_repeat" => &["every-head", "once-per-pr"],
        _ => return None,
    })
}

fn valid_user(raw: &str) -> bool {
    let bytes = raw.as_bytes();
    bytes.len() <= 64
        && matches!(bytes.first(), Some(b'a'..=b'z' | b'_'))
        && bytes
            .iter()
            .all(|b| matches!(b, b'a'..=b'z' | b'0'..=b'9' | b'_' | b'-'))
}

pub fn parse_config_value(key: &str, raw: &str) -> Result<Value, String> {
    validate_config_key(key)?;
    if PAIR_ROLE_KEYS.contains(&key) {
        let role = key.split('_').next().unwrap_or(key);
        return Err(format!(
            "pair config set refuses {key}. Use foreman roles set {role}"
        ));
    }
    if raw.is_empty() || raw.contains('\0') {
        return Err(format!(
            "value for {key:?} must be non-empty and free of NUL bytes"
        ));
    }
    if let Some(values) = choices(key) {
        return values
            .contains(&raw)
            .then(|| json!(raw))
            .ok_or_else(|| format!("{key} must be one of: {}", values.join(", ")));
    }
    match key {
        "max_rounds" => parse_number(key, raw, 1, 10),
        "qa_wait_seconds" => parse_number(key, raw, 60, 7200),
        "split_min_lines" => parse_number(key, raw, 1, 9_007_199_254_740_991),
        "app_id" if raw.parse::<u64>().is_ok_and(|id| id > 0) => Ok(json!(raw)),
        "private_key_path"
            if (raw.starts_with('/') || raw.starts_with("~/")) && !raw.contains("..") =>
        {
            Ok(json!(raw))
        }
        "reviewer_runner" | "broker_runner" | "qa_runner"
            if raw.starts_with('/') && !raw.contains("..") =>
        {
            Ok(json!(raw))
        }
        "reviewer_user" | "broker_user" | "qa_user" if valid_user(raw) => Ok(json!(raw)),
        _ => Err(format!("invalid value for {key}")),
    }
}

fn parse_number(key: &str, raw: &str, min: u64, max: u64) -> Result<Value, String> {
    raw.parse::<u64>()
        .ok()
        .filter(|n| (min..=max).contains(n))
        .map(Value::from)
        .ok_or_else(|| format!("{key} must be an integer from {min} to {max}"))
}

fn defaults(user_path: &Path) -> Map<String, Value> {
    let key_path = user_path
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .join("github-app.pem");
    [
        ("implementer_attribution", json!("on")),
        ("post_as", json!("self")),
        ("app_id", Value::Null),
        ("private_key_path", json!(key_path.display().to_string())),
        ("max_rounds", json!(5)),
        ("qa_wait_seconds", json!(1800)),
        ("auto_merge", json!("off")),
        ("review_mode", json!("single")),
        ("split_min_lines", Value::Null),
        ("evidence_repeat", json!("every-head")),
        ("reviewer_runner", Value::Null),
        ("reviewer_user", Value::Null),
        ("broker_runner", json!("/usr/local/libexec/foreman/broker")),
        ("broker_user", json!("foreman-broker")),
        ("qa_runner", Value::Null),
        ("qa_user", Value::Null),
    ]
    .into_iter()
    .map(|(key, value)| (key.to_owned(), value))
    .collect()
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Layer {
    System,
    User,
    Repo,
    ForemanYml,
    Launcher,
    Cli,
}

impl Layer {
    fn includes_key(self, key: &str) -> Result<bool, String> {
        if self != Self::Cli && IGNORED_KEYS.contains(&key) {
            return Ok(false);
        }
        if self == Self::System {
            return PAIR_ROLE_KEYS
                .contains(&key)
                .then_some(true)
                .ok_or_else(|| format!("unknown shared Pair config key {key:?}"));
        }
        if (key == "$schema" && self != Self::Cli)
            || (key == "performance_app_id" && self == Self::Launcher)
        {
            return Ok(false);
        }
        validate_config_key(key).map(|()| true)
    }
}

/// Merges system, user, repository, Foreman YAML, launcher and CLI settings in increasing precedence.
pub fn resolve_pair_config(
    user_path: &Path,
    layers: PairConfigLayers<'_>,
) -> Result<ResolvedPairConfig, PairConfigError> {
    let config = defaults(user_path);
    let sources = config
        .keys()
        .map(|key| (key.clone(), "default".to_owned()))
        .collect();
    let mut resolved = ResolvedPairConfig {
        config,
        sources,
        leftover_role_keys: Vec::new(),
    };
    for (kind, layer) in [
        (Layer::System, layers.system),
        (Layer::User, layers.user),
        (Layer::Repo, layers.repo),
        (Layer::ForemanYml, layers.foreman_yml),
        (Layer::Launcher, layers.launcher),
        (Layer::Cli, layers.cli),
    ] {
        if let Some(layer) = layer {
            apply_layer(&mut resolved, layer, kind, layers.launcher.is_some())?;
        }
    }
    validate_role_pairs(&resolved.config)
        .map_err(|reason| PairConfigError::invalid("effective Pair config", reason))?;
    Ok(resolved)
}

fn apply_layer(
    resolved: &mut ResolvedPairConfig,
    layer: ConfigLayer<'_>,
    kind: Layer,
    launched: bool,
) -> Result<(), PairConfigError> {
    let invalid = |reason| PairConfigError::invalid(layer.source, reason);
    for (key, value) in layer.values {
        if !kind.includes_key(key).map_err(invalid)? {
            continue;
        }
        if kind != Layer::Launcher && PAIR_ROLE_KEYS.contains(&key.as_str()) {
            resolved.leftover_role_keys.push(LeftoverRoleKey {
                path: layer.source.to_owned(),
                key: key.clone(),
            });
            continue;
        }
        if matches!(
            key.as_str(),
            "auto_merge" | "post_as" | "implementer_attribution" | "evidence_repeat"
        ) && !choices(key)
            .is_some_and(|values| value.as_str().is_some_and(|s| values.contains(&s)))
        {
            return Err(invalid(format!("invalid value for {key}")));
        }
        if launched && key == "evidence_repeat" && kind != Layer::Launcher {
            continue;
        }
        resolved.config.insert(key.clone(), value.clone());
        resolved
            .sources
            .insert(key.clone(), layer.source.to_owned());
    }
    Ok(())
}

fn role_token<'a>(key: &str, value: Option<&'a Value>) -> Result<Option<&'a str>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s))
            if !s.is_empty() && !s.chars().any(|c| c.is_whitespace() || c.is_control()) =>
        {
            Ok(Some(s))
        }
        _ => Err(format!(
            "{key} must be a non-empty string without whitespace or control characters"
        )),
    }
}

fn validate_role_pairs(config: &Map<String, Value>) -> Result<(), String> {
    for [model_key, effort_key] in PAIR_ROLE_KEYS.as_chunks::<2>().0 {
        let model = role_token(model_key, config.get(*model_key))?
            .map(|id| {
                if *model_key == "designer_model" {
                    validate_designer_model(id).map_err(|err| err.to_string())
                } else {
                    find_model(id).ok_or_else(|| format!("unsupported {model_key}: {id:?}"))
                }
            })
            .transpose()?;
        if let Some(effort) = role_token(effort_key, config.get(*effort_key))? {
            if !is_valid_effort(effort) || model.is_some_and(|entry| !entry.supports_effort(effort))
            {
                return Err(format!(
                    "unsupported {effort_key} {effort:?} for {model_key}"
                ));
            }
            if model.is_none() && *model_key != "reviewer_model" {
                return Err(format!("{effort_key} requires an effective {model_key}"));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
