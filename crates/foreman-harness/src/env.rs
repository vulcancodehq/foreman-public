use std::collections::{BTreeMap, HashMap};
use std::path::Path;

use foreman_host_config::hosts::host_descriptor;
use foreman_protocol::models::{
    ALLOWED_BASE_ENV, CLAUDE_SUBPROCESS_ENV_SCRUB_KEY, FORBIDDEN_PREFIXES, is_forbidden_env_key,
};
use secrecy::{ExposeSecret, SecretString};

use crate::HarnessDriver;

pub use foreman_protocol::models::CLAUDE_CODE_TMPDIR_ENV;

pub(crate) fn build(
    driver: &(impl HarnessDriver + ?Sized),
    ambient: &HashMap<String, String>,
    home: &Path,
    credentials: &HashMap<String, SecretString>,
) -> BTreeMap<String, SecretString> {
    let mut env: BTreeMap<_, _> = ALLOWED_BASE_ENV
        .iter()
        .filter_map(|&key| Some((key.to_owned(), ambient.get(key)?.clone().into())))
        .collect();
    let host = host_descriptor(driver.kind());
    for &key in host.credential_env {
        if is_forbidden_env_key(key, FORBIDDEN_PREFIXES) {
            continue;
        }
        if let Some(value) = credentials.get(key)
            && !value.expose_secret().trim().is_empty()
        {
            env.insert(key.to_owned(), value.clone());
        }
    }
    driver.scrub_headless_env(&mut env);
    for &(key, value) in host.headless_runtime_env {
        env.insert(key.to_owned(), value.into());
    }
    env.insert(
        "HOME".to_owned(),
        home.to_string_lossy().into_owned().into(),
    );
    env.insert(CLAUDE_SUBPROCESS_ENV_SCRUB_KEY.to_owned(), "1".into());
    if let Some(tmpdir) = env.get("TMPDIR") {
        env.insert(CLAUDE_CODE_TMPDIR_ENV.to_owned(), tmpdir.clone());
    }
    env
}

pub const PAIR_LAUNCHER_ENV: &str = "PAIR_LAUNCHER_FILE";
pub const FOREMAN_RESULT_ENV: &str = "FOREMAN_RESULT";

const SCRUBBED_LANE_ENV_PREFIXES: &[&str] = &[
    "FOREMAN_GITHUB_",
    "FOREMAN_BROKER_",
    "FOREMAN_RELAY_",
    "FOREMAN_REVIEWER_",
    "FOREMAN_QA_",
    "FOREMAN_DIAG_",
    "FOREMAN_WEBHOOK_",
    "GITHUB_",
    "GH_",
    "PAIR_APP_",
    "PAIR_QA_",
    "PAIR_REVIEWER_",
    "PAIR_BROKER_",
    "PAIR_LAUNCHER_",
    "ANTHROPIC_",
    "OPENAI_",
    "OPENROUTER_",
    "CODEX_",
    "CLAUDE_",
    "GEMINI_",
    "GOOGLE_",
    "AGY_",
    "LD_",
    "DYLD_",
];

const SCRUBBED_LANE_ENV_EXACT: &[&str] = &[
    "ENABLE_TOOL_SEARCH",
    "CLAUDECODE",
    FOREMAN_RESULT_ENV,
    "FOREMAN_ROUTE",
    "FOREMAN_LANE_CAP",
    "FOREMAN_PORT_BASE",
    "FOREMAN_PORT_COUNT",
    "TMPDIR",
    "HOME",
    "USER",
    "LOGNAME",
    "XDG_CONFIG_HOME",
    "XDG_STATE_HOME",
    "XDG_CACHE_HOME",
    "BASH_ENV",
    "ENV",
    "PROMPT_COMMAND",
    "ZDOTDIR",
    "FOREMAN_SEATBELT_ACTIVE",
];

#[derive(Debug, Clone, Copy)]
pub struct NativeLaneEnvPaths<'a> {
    pub launcher_file: &'a Path,
    pub result_file: &'a Path,
    pub tmpdir: &'a Path,
    /// Passwd-derived home for a direct spawn. Omit it when `sudo -H` supplies `HOME`.
    pub lane_home: Option<&'a Path>,
}

/// A caller's environment and the provider source keys to remove from it, ignoring case.
/// A plain map has no configured provider keys.
pub struct AmbientLaneEnv<'a> {
    pub vars: BTreeMap<String, String>,
    pub provider_credential_keys: &'a [&'a str],
}

impl From<BTreeMap<String, String>> for AmbientLaneEnv<'_> {
    fn from(vars: BTreeMap<String, String>) -> Self {
        Self {
            vars,
            provider_credential_keys: &[],
        }
    }
}

/// Scrubs caller credentials and identity before applying trusted route variables and paths.
pub fn build_implementer_env<'a>(
    ambient: impl Into<AmbientLaneEnv<'a>>,
    route_name: &str,
    route_env: BTreeMap<String, String>,
    paths: NativeLaneEnvPaths<'_>,
) -> BTreeMap<String, String> {
    let AmbientLaneEnv {
        vars: mut env,
        provider_credential_keys,
    } = ambient.into();
    env.retain(|key, _| {
        let upper = key.to_ascii_uppercase();
        !SCRUBBED_LANE_ENV_EXACT.contains(&upper.as_str())
            && !SCRUBBED_LANE_ENV_PREFIXES
                .iter()
                .any(|prefix| upper.starts_with(prefix))
            && !provider_credential_keys
                .iter()
                .any(|credential_key| key.eq_ignore_ascii_case(credential_key))
    });
    if let Some(home) = paths.lane_home {
        env.insert("HOME".to_owned(), home.display().to_string());
    }
    env.extend(route_env);
    env.insert("FOREMAN_ROUTE".to_owned(), route_name.to_owned());
    env.insert(
        PAIR_LAUNCHER_ENV.to_owned(),
        paths.launcher_file.display().to_string(),
    );
    env.insert(
        FOREMAN_RESULT_ENV.to_owned(),
        paths.result_file.display().to_string(),
    );
    let tmpdir = paths.tmpdir.display().to_string();
    env.insert("TMPDIR".to_owned(), tmpdir.clone());
    env.insert(CLAUDE_CODE_TMPDIR_ENV.to_owned(), tmpdir);
    env
}
