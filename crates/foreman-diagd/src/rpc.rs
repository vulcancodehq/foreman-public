use std::collections::BTreeMap;
use std::path::PathBuf;

use chrono::DateTime;
use foreman_git::{RepoSlug, validate_commit_sha, validate_repo_path};
use foreman_ipc::CancelTarget;
use foreman_protocol::diag::{
    MAX_REPLAY_STEPS, MAX_REPLAY_TIMEOUT_SECS, PrCheckVerification, VisualState,
};
pub use foreman_protocol::{
    CancelParams, ERR_CONCURRENCY_LIMIT, ERR_FORBIDDEN, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_JOB_CONFLICT, ERR_NOT_FOUND, ERR_SHUTTING_DOWN, ERR_UNKNOWN_OP, EmptyParams,
};
use foreman_protocol::{RpcError, parse_strict_params as proto_parse_strict_params};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::browser::{
    BrowserStep, DEFAULT_FIXED_CLOCK_ISO, validate_app_origin_with_allowlist,
    validate_same_origin_target_with_allowlist,
};
use crate::recipe::{BrowserProfile, validate_command_argv, validate_safe_env_key};

pub const ERR_FORBIDDEN_OVERRIDE: &str = "forbidden_override";
pub const ERR_RECIPE_INVALID: &str = "recipe_invalid";
pub const ERR_WORKSPACE_ERROR: &str = "workspace_error";
pub const ERR_BROWSER_ERROR: &str = "browser_error";
pub const ERR_CANCELLED: &str = "cancelled";
pub(crate) const CONFIGURED_JOB_PREFIX: &str = "foremand-pr-check-";

pub const MAX_JOB_TIMEOUT_SECS: u64 = MAX_REPLAY_TIMEOUT_SECS;
pub const MAX_SCENARIOS_PER_REPLAY: usize = 32;
pub const MAX_STEPS_PER_SCENARIO: usize = MAX_REPLAY_STEPS;
pub const MAX_WAIT_STEP_MS: u64 = 600_000;

const FORBIDDEN_CALLER_KEYS: &str = "mirror_path mirror_root workspace_path workspaces_root checkout_path repo_path shim_path playwright_package_path playwright_browsers_path seed_path seed_cache_root node_binary env_file gh_token github_token api_key token credentials broker_socket broker_socket_path";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiagJobState {
    Running,
    Completed,
    TimedOut,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct ReplayScenarioSpec {
    pub scenario_id: String,
    pub viewport_key: String,
    pub viewport_width: u32,
    pub viewport_height: u32,
    pub device_scale_factor: f64,
    pub check_id: Option<String>,
    pub state: Option<VisualState>,
    pub steps: Vec<BrowserStep>,
}

impl Default for ReplayScenarioSpec {
    fn default() -> Self {
        Self {
            scenario_id: String::new(),
            viewport_key: "desktop".into(),
            viewport_width: 1280,
            viewport_height: 720,
            device_scale_factor: 1.0,
            check_id: None,
            state: None,
            steps: Vec::new(),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ReplayParams {
    pub job_id: Option<String>,
    pub repo: String,
    pub pr: Option<u64>,
    pub commit_sha: String,
    pub recipe_revision: Option<String>,
    pub recipe_path: Option<String>,
    pub app_origin: Option<String>,
    pub check_id: Option<String>,
    pub state: Option<VisualState>,
    pub scenario_id: Option<String>,
    pub viewport_key: Option<String>,
    pub viewport_width: Option<u32>,
    pub viewport_height: Option<u32>,
    pub device_scale_factor: Option<f64>,
    pub steps: Option<Vec<BrowserStep>>,
    #[serde(default)]
    pub scenarios: Vec<ReplayScenarioSpec>,
    pub browser_profile: Option<BrowserProfile>,
    pub fixed_clock_iso: Option<String>,
    pub timeout_secs: Option<u64>,
    pub work_kind: Option<String>,
    /// True when the caller invoked batch mode via `scenarios`, false for single-scenario calls.
    #[serde(skip)]
    pub is_batch: bool,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PrCheckParams {
    pub job_id: Option<String>,
    pub repo: String,
    pub pr: Option<u64>,
    pub commit_sha: String,
    pub recipe_revision: Option<String>,
    pub recipe_path: Option<String>,
    pub check_id: Option<String>,
    pub command: Option<Vec<String>>,
    #[serde(default)]
    pub env: BTreeMap<String, String>,
    pub timeout_secs: Option<u64>,
    pub(crate) configured: Option<ConfiguredPrCheck>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub(crate) struct ConfiguredPrCheck {
    pub(crate) config_commit: String,
    pub(crate) setup: PrCheckSetup,
    pub(crate) commands: Vec<Vec<String>>,
    pub(crate) budget_minutes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PrCheckSetup {
    Auto,
    None,
}

pub fn parse_cancel_params(params: Value) -> Result<(CancelTarget, Option<String>), RpcError> {
    let p: CancelParams = parse_strict_params(params, "cancel")?;
    if let Some(ref reason) = p.reason
        && (reason.len() > 4096 || reason.contains('\0'))
    {
        return Err(bad("invalid `reason`"));
    }
    match (p.job_id, p.repo, p.pr) {
        (Some(job_id), None, None) => {
            validate_id("job_id", &job_id)?;
            Ok((CancelTarget::JobId(job_id), p.reason))
        }
        (None, Some(repo), Some(pr)) => {
            let slug = RepoSlug::parse(&repo).map_err(|e| bad(format!("invalid repo: {e}")))?;
            if pr == 0 {
                return Err(bad("`pr` must be > 0"));
            }
            Ok((
                CancelTarget::RepoPr {
                    repo: slug.canonical().as_str().to_owned(),
                    pr_number: pr,
                },
                p.reason,
            ))
        }
        _ => Err(bad(
            "cancel requires either `job_id` or both `repo` and `pr`",
        )),
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PingResponse {
    pub status: String,
    pub user: String,
    pub version: String,
    pub pid: u32,
    pub uptime_secs: u64,
    pub warm_browser: bool,
    pub mirror_root: PathBuf,
    pub restart_supported: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ScenarioCaptureResult {
    pub scenario_id: String,
    pub viewport_key: String,
    pub exit_code: i32,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_png_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurements_json: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}

impl ScenarioCaptureResult {
    pub(crate) fn failed(
        sid: String,
        vkey: String,
        timed_out: bool,
        err: impl Into<String>,
    ) -> Self {
        Self {
            scenario_id: sid,
            viewport_key: vkey,
            exit_code: if timed_out { -1 } else { 1 },
            timed_out,
            error: Some(err.into()),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ReplayResponse {
    pub job_id: String,
    pub exit_code: i32,
    pub timed_out: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub screenshot_png_b64: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub measurements_json: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub scenarios: Vec<ScenarioCaptureResult>,
    pub stdout_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub artifacts_dir: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dep_manifest_hash: Option<String>,
    pub seed_reused: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PrCheckResponse {
    pub job_id: String,
    pub exit_code: i32,
    pub timed_out: bool,
    pub stdout_summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dep_manifest_hash: Option<String>,
    pub seed_reused: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verification: Option<PrCheckVerification>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CancelResponse {
    pub job_id: String,
    pub cancelled: bool,
    pub state: DiagJobState,
}

fn bad(msg: impl Into<String>) -> RpcError {
    RpcError::new(ERR_INVALID_PARAMS, msg)
}
fn deny(msg: impl Into<String>) -> RpcError {
    RpcError::new(ERR_FORBIDDEN_OVERRIDE, msg)
}

fn reject_forbidden_keys(params: &Value) -> Result<(), RpcError> {
    if let Some(obj) = params.as_object()
        && let Some(k) = obj
            .keys()
            .find(|k| FORBIDDEN_CALLER_KEYS.split(' ').any(|f| f == k.as_str()))
    {
        return Err(deny(format!("caller field `{k}` is forbidden")));
    }
    Ok(())
}

pub fn parse_strict_params<T: serde::de::DeserializeOwned>(
    params: Value,
    label: &str,
) -> Result<T, RpcError> {
    reject_forbidden_keys(&params)?;
    proto_parse_strict_params(params, label)
}

pub fn parse_ping_params(params: Value) -> Result<(), RpcError> {
    if params.is_null() {
        return Ok(());
    }
    let _: EmptyParams = parse_strict_params(params, "ping")?;
    Ok(())
}

struct JobParams<'a> {
    id: Option<&'a str>,
    repo: &'a mut String,
    sha: &'a mut String,
    rev: &'a mut Option<String>,
    recipe_path: Option<&'a str>,
    timeout_secs: Option<u64>,
}

fn normalize_common(params: JobParams<'_>) -> Result<RepoSlug, RpcError> {
    let JobParams {
        id: jid,
        repo,
        sha,
        rev,
        recipe_path,
        timeout_secs,
    } = params;
    if let Some(j) = jid {
        validate_id("job_id", j)?;
    }
    let slug = RepoSlug::parse(repo).map_err(|e| bad(format!("invalid repo: {e}")))?;
    *repo = slug.canonical().as_str().to_owned();
    *sha = validate_commit_sha(sha).map_err(|e| bad(format!("invalid sha: {e}")))?;
    let r = match rev.as_deref() {
        Some(v) => validate_commit_sha(v).map_err(|e| bad(format!("invalid recipe_rev: {e}")))?,
        None => sha.clone(),
    };
    *rev = Some(r);
    if let Some(rp) = recipe_path {
        validate_repo_path(rp).map_err(|e| bad(format!("invalid recipe_path: {e}")))?;
    }
    if let Some(secs) = timeout_secs
        && !(1..=MAX_JOB_TIMEOUT_SECS).contains(&secs)
    {
        return Err(bad(format!(
            "timeout_secs must be 1..={MAX_JOB_TIMEOUT_SECS}"
        )));
    }
    Ok(slug)
}

fn validate_step(
    app_origin: Option<&str>,
    recipe_path: Option<&str>,
    step: &BrowserStep,
    allowed_origins: &[String],
) -> Result<(), RpcError> {
    match step {
        BrowserStep::Navigate { url } => {
            if app_origin.is_none() && url.contains("://") {
                return Err(bad("recipe replay navigation requires a relative URL"));
            }
            validate_same_origin_target_with_allowlist(
                app_origin.unwrap_or("http://127.0.0.1"),
                url,
                allowed_origins,
            )
            .map_err(|e| bad(e.to_string()))?;
        }
        BrowserStep::Wait {
            timeout_ms: Some(ms),
            ..
        } if !(1..=MAX_WAIT_STEP_MS).contains(ms) => {
            return Err(bad(format!(
                "wait timeout_ms must be 1..={MAX_WAIT_STEP_MS}"
            )));
        }
        BrowserStep::Route {
            status,
            url_pattern,
            hold,
            abort,
            body,
            body_file,
            ..
        } => {
            if !(100..=599).contains(status) || url_pattern.trim().is_empty() || *hold && *abort {
                return Err(bad("invalid route rule"));
            }
            if let Some(path) = body_file
                && (recipe_path.is_none()
                    || body.is_some()
                    || !foreman_protocol::is_clean_relative_path(path))
            {
                return Err(bad(
                    "route body_file requires a pinned recipe and a relative file path",
                ));
            }
        }
        BrowserStep::Measurement {
            expression,
            selector,
            property,
            ..
        } => {
            let present =
                |value: &Option<String>| value.as_ref().is_some_and(|text| !text.trim().is_empty());
            let valid = match (selector, property) {
                (Some(_), Some(_)) => present(selector) && present(property),
                (None, None) => present(expression),
                _ => false,
            };
            if !valid {
                return Err(bad(
                    "measurement requires a selector and property or an expression",
                ));
            }
        }
        _ => {}
    }
    Ok(())
}

pub fn parse_replay_params(
    params: Value,
    allowed_origins: &[String],
) -> Result<(ReplayParams, RepoSlug), RpcError> {
    let mut p: ReplayParams = parse_strict_params(params, "replay")?;
    let slug = normalize_common(JobParams {
        id: p.job_id.as_deref(),
        repo: &mut p.repo,
        sha: &mut p.commit_sha,
        rev: &mut p.recipe_revision,
        recipe_path: p.recipe_path.as_deref(),
        timeout_secs: p.timeout_secs,
    })?;
    if let Some(ref wk) = p.work_kind
        && wk != "screen_head"
        && wk != "screen_base"
    {
        return Err(bad("`work_kind` must be `screen_head` or `screen_base`"));
    }
    if p.recipe_path.is_some() && p.browser_profile.is_some() {
        return Err(deny("cannot override pinned `browser_profile`"));
    }
    if let Some(ref prof) = p.browser_profile {
        prof.validate().map_err(|e| bad(e.to_string()))?;
    }
    p.app_origin = p
        .app_origin
        .as_deref()
        .map(|origin| validate_app_origin_with_allowlist(origin, allowed_origins))
        .transpose()
        .map_err(|e| bad(e.to_string()))?;
    if p.app_origin.is_none() && p.recipe_path.is_none() {
        return Err(bad("app_origin or recipe_path is required"));
    }

    normalize_replay_scenarios(&mut p, allowed_origins)?;
    let clock = p
        .fixed_clock_iso
        .get_or_insert_with(|| DEFAULT_FIXED_CLOCK_ISO.into());
    if clock.len() > 64 || DateTime::parse_from_rfc3339(clock).is_err() {
        return Err(bad("`fixed_clock_iso` must be a valid RFC 3339 timestamp"));
    }
    Ok((p, slug))
}

fn normalize_replay_scenarios(
    p: &mut ReplayParams,
    allowed_origins: &[String],
) -> Result<(), RpcError> {
    let has_single = p.scenario_id.is_some() || p.viewport_key.is_some() || p.steps.is_some();
    if p.scenarios.is_empty() && has_single {
        p.is_batch = false;
        let steps = match p.steps.take() {
            Some(s) if !s.is_empty() => s,
            _ => vec![
                BrowserStep::Navigate { url: "/".into() },
                BrowserStep::Screenshot {
                    full_page: true,
                    selector: None,
                },
            ],
        };
        p.scenarios.push(ReplayScenarioSpec {
            scenario_id: p
                .scenario_id
                .take()
                .ok_or_else(|| bad("`scenario_id` required"))?,
            viewport_key: p.viewport_key.take().unwrap_or_else(|| "desktop".into()),
            viewport_width: p.viewport_width.unwrap_or(1280),
            viewport_height: p.viewport_height.unwrap_or(720),
            device_scale_factor: p.device_scale_factor.unwrap_or(1.0),
            check_id: None,
            state: None,
            steps,
        });
    } else if !p.scenarios.is_empty() && has_single {
        return Err(bad(
            "provide `scenarios` OR single-scenario fields, not both",
        ));
    } else {
        p.is_batch = true;
    }
    if !(1..=MAX_SCENARIOS_PER_REPLAY).contains(&p.scenarios.len()) {
        return Err(bad("scenarios count out of bounds"));
    }
    for s in &mut p.scenarios {
        validate_id("scenario_id", &s.scenario_id)?;
        validate_id("viewport_key", &s.viewport_key)?;
        if s.check_id.is_none() {
            s.check_id.clone_from(&p.check_id);
        }
        if s.state.is_none() {
            s.state.clone_from(&p.state);
        }
        if let Some(id) = &s.check_id {
            validate_id("check_id", id)?;
        }
        if s.state.as_ref().is_some_and(|state| !state.is_valid()) {
            return Err(bad("invalid visual state"));
        }
        let ok = (1..=8192).contains(&s.viewport_width)
            && (1..=8192).contains(&s.viewport_height)
            && s.device_scale_factor.is_finite()
            && (0.01..=4.0).contains(&s.device_scale_factor)
            && (1..=MAX_STEPS_PER_SCENARIO).contains(&s.steps.len());
        if !ok {
            return Err(bad("invalid scenario viewport, dpr, or steps"));
        }
        for step in &s.steps {
            validate_step(
                p.app_origin.as_deref(),
                p.recipe_path.as_deref(),
                step,
                allowed_origins,
            )?;
        }
    }
    Ok(())
}

pub fn parse_pr_check_params(params: Value) -> Result<(PrCheckParams, RepoSlug), RpcError> {
    let mut p: PrCheckParams = parse_strict_params(params, "pr_check")?;
    if let Some(policy) = &mut p.configured {
        if p.command.is_some()
            || p.recipe_path.is_some()
            || p.recipe_revision.is_some()
            || p.check_id.is_some()
            || !p.env.is_empty()
            || p.timeout_secs.is_some()
        {
            return Err(deny("configured PR checks cannot use ad-hoc overrides"));
        }
        if !p.job_id.as_deref().is_some_and(is_configured_job_id) || p.pr.unwrap_or(0) == 0 {
            return Err(bad(
                "configured PR checks require an automatic job ID and PR",
            ));
        }
        policy.config_commit = foreman_protocol::validate_commit_sha(&policy.config_commit)
            .filter(|sha| !foreman_protocol::is_zero_sha(sha))
            .ok_or_else(|| bad("invalid configured PR check commit"))?;
        if !(1..=10).contains(&policy.commands.len()) || !(1..=60).contains(&policy.budget_minutes)
        {
            return Err(bad(
                "configured PR checks require 1–10 commands and a 1–60 minute budget",
            ));
        }
        for argv in &policy.commands {
            validate_command_argv("diag.pr_check", argv).map_err(|error| bad(error.to_string()))?;
        }
    } else if p.job_id.as_deref().is_some_and(is_configured_job_id) {
        return Err(bad("automatic job IDs require a configured PR check"));
    }
    let slug = normalize_common(JobParams {
        id: p.job_id.as_deref(),
        repo: &mut p.repo,
        sha: &mut p.commit_sha,
        rev: &mut p.recipe_revision,
        recipe_path: p.recipe_path.as_deref(),
        timeout_secs: p.timeout_secs,
    })?;
    if p.configured.is_some() {
        if foreman_protocol::is_zero_sha(&p.commit_sha) {
            return Err(bad("configured PR checks require a nonzero head SHA"));
        }
        return Ok((p, slug));
    }
    if p.recipe_path.is_some() {
        let cid = p
            .check_id
            .as_deref()
            .ok_or_else(|| bad("`recipe_path` requires `check_id`"))?;
        validate_id("check_id", cid)?;
        if p.command.is_some() {
            return Err(deny("cannot combine `recipe_path` with `command`"));
        }
        if !p.env.is_empty() {
            return Err(deny("cannot combine `recipe_path` with caller `env`"));
        }
    } else if p.check_id.is_some() {
        return Err(bad("`check_id` requires `recipe_path`"));
    } else if let Some(ref cmd) = p.command {
        validate_command_argv("diag.pr_check", cmd).map_err(|e| bad(e.to_string()))?;
    } else {
        return Err(bad("`command` or `recipe_path` + `check_id` required"));
    }
    for (k, v) in &p.env {
        validate_safe_env_key(k, "diag.pr_check.env").map_err(|e| deny(e.to_string()))?;
        if v.contains('\0') || v.len() > 4096 {
            return Err(bad(format!("invalid env value for `{k}`")));
        }
    }
    Ok((p, slug))
}

pub(crate) fn is_configured_job_id(id: &str) -> bool {
    id.starts_with(CONFIGURED_JOB_PREFIX)
}

pub fn validate_id(field: &'static str, value: &str) -> Result<(), RpcError> {
    foreman_protocol::validate_id(value)
        .then_some(())
        .ok_or_else(|| bad(format!("invalid `{field}`")))
}
