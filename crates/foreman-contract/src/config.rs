//! Typed `.github/foreman.yml` configuration model, YAML parsing, schema validation,
//! and config-level policy helpers (`expected_pair_config`, `profile_conflicts`).

use std::collections::{BTreeMap, HashSet};

use foreman_protocol::{ConfigExplainRow, HarnessKind};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value, json};
use thiserror::Error;

use crate::body::has_observations_issue_marker;
use crate::glob::matches_glob;
use crate::lint::validate_soft_doc_touches;
use crate::schema::{JsRegex, validate_config};
use crate::snapshot::Issue;
use crate::vocab::CONTRACT_VERSION;

/// Error returned when parsing or validating `.github/foreman.yml`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("{0}")]
pub struct ConfigError(pub String);

/// A health or release check entry: either a bare context name or `{ name, app }`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum CheckEntry {
    Name(String),
    Qualified { name: String, app: String },
}

impl CheckEntry {
    /// Returns the check context name regardless of whether an issuer app is pinned.
    pub fn name(&self) -> &str {
        match self {
            Self::Name(name) => name,
            Self::Qualified { name, .. } => name,
        }
    }

    /// Returns the pinned app slug when specified.
    pub fn app(&self) -> Option<&str> {
        match self {
            Self::Name(_) => None,
            Self::Qualified { app, .. } => Some(app),
        }
    }
}

/// Merge method allowed by `.github/foreman.yml`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum MergeMethod {
    Squash,
    Merge,
    Rebase,
}

impl MergeMethod {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Pair `auto_merge` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum PairAutoMerge {
    Off,
    Squash,
    Merge,
    Rebase,
}

impl PairAutoMerge {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Pair `post_as` setting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum PairPostAs {
    #[serde(rename = "self")]
    #[strum(serialize = "self")]
    SelfUser,
    Bot,
}

impl PairPostAs {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Goals that pull open closure remediation issues back into scope.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ClosureLoopback {
    #[default]
    Auto,
    EpicOnly,
    Off,
}

/// Setup mode for `pr_check` and `ci`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SetupMode {
    Auto,
    None,
}

/// CI profile kind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CiProfileKind {
    MainGated,
    PrGated,
}

/// Local PR check policy.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PrCheckPolicy {
    #[serde(default = "default_check_name")]
    pub name: String,
    #[serde(default = "default_setup_auto")]
    pub setup: SetupMode,
    pub commands: Vec<Vec<String>>,
    #[serde(default = "default_pr_check_budget_minutes")]
    pub budget_minutes: u64,
}

/// CI profile configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CiProfileConfig {
    pub profile: CiProfileKind,
    #[serde(default = "default_check_name")]
    pub check: String,
    #[serde(default)]
    pub commands: Option<Vec<Vec<String>>>,
    #[serde(default)]
    pub setup: Option<SetupMode>,
    #[serde(default)]
    pub doc_paths: Vec<String>,
    #[serde(default)]
    pub schedule: Option<String>,
    #[serde(default)]
    pub release: Option<Vec<String>>,
    #[serde(default = "default_true")]
    pub title_check: bool,
    #[serde(default)]
    pub body_check: bool,
}

/// Route selectors and harness names that a fallback provider cannot use as its ID.
pub const RESERVED_PROVIDER_IDS: &[&str] = &[
    "primary",
    "default",
    "claude",
    "codex",
    "agy",
    "open-weights",
];

const OPENROUTER_PROVIDER_ID: &str = "openrouter";
const OPEN_WEIGHTS_ROUTE: &str = "open-weights";

/// Implementer fallback route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementerFallback {
    pub name: String,
    pub provider: String,
    pub harness: HarnessKind,
    pub model: String,
    #[serde(default)]
    pub effort: Option<String>,
    #[serde(default)]
    pub min_credits_usd: Option<f64>,
    #[serde(default)]
    pub context_window_tokens: Option<u64>,
    #[serde(default)]
    pub auto_compact_window_tokens: Option<u64>,
    #[serde(default)]
    pub max_output_tokens: Option<u64>,
}

impl ImplementerFallback {
    pub(crate) fn provider_problem(&self) -> Option<&'static str> {
        let provider = self.provider.as_str();
        let is_slug = !provider.is_empty()
            && !provider.starts_with('-')
            && provider
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if !is_slug {
            Some("is not a valid slug")
        } else if RESERVED_PROVIDER_IDS.contains(&provider) {
            Some("is reserved")
        } else if provider != OPENROUTER_PROVIDER_ID && self.harness != HarnessKind::Claude {
            Some("requires harness claude")
        } else {
            None
        }
    }
}

/// Visual QA UI path mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualUiPath {
    pub paths: Vec<String>,
    pub recipes: Vec<String>,
}

/// Visual QA shared path mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualSharedPath {
    pub paths: Vec<String>,
    pub affects: Vec<String>,
}

/// Visual QA exemption mapping.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualExemption {
    pub paths: Vec<String>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// Visual QA generated acceptance companion entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GeneratedAcceptance {
    pub path: String,
    pub recipes: Vec<String>,
}

/// Visual QA policy configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VisualQaPolicy {
    pub scenario_dir: String,
    pub ui_paths: Vec<VisualUiPath>,
    #[serde(default)]
    pub shared_paths: Vec<VisualSharedPath>,
    #[serde(default)]
    pub exemptions: Vec<VisualExemption>,
    #[serde(default)]
    pub incremental_rounds: Option<bool>,
    #[serde(default)]
    pub generated_acceptance: Option<Vec<GeneratedAcceptance>>,
}

/// Design configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DesignConfig {
    #[serde(default = "default_design_skill")]
    pub skill: String,
    #[serde(default)]
    pub sources: Vec<String>,
    #[serde(default)]
    pub seed_export: Option<String>,
}

/// Performance workload budget declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct WorkloadBudget {
    pub metric: String,
    pub unit: String,
    pub statistic: String,
    pub ceiling: f64,
    pub samples: u64,
    pub warmup: u64,
    pub load: String,
}

/// Performance workload declaration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceWorkload {
    pub id: String,
    #[serde(default)]
    pub adapter: Option<String>,
    pub boundary: String,
    #[serde(default)]
    pub capture: Option<Vec<String>>,
    pub measure: Vec<String>,
    pub input_classes: Vec<String>,
    pub budgets: BTreeMap<String, WorkloadBudget>,
    #[serde(default)]
    pub metric_source: Option<String>,
    #[serde(default)]
    pub invalid_run_policy: Option<String>,
    #[serde(default)]
    pub limits: Option<BTreeMap<String, u64>>,
}

/// Performance policy configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PerformanceConfig {
    pub workloads: Vec<PerformanceWorkload>,
}

/// Milestones configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MilestonesConfig {
    #[serde(default = "default_milestone_pattern")]
    pub pattern: String,
}

/// Implementer configuration.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ImplementerConfig {
    #[serde(default = "default_implementer_skill")]
    pub skill: String,
    #[serde(default)]
    pub fallbacks: Option<Vec<ImplementerFallback>>,
}

impl ImplementerConfig {
    /// Looks up a fallback by name, then by provider, taking the first declared match.
    /// `openrouter` prefers its provider over a fallback of that name, and `open-weights`
    /// selects the first declared fallback unless one has that name.
    pub fn fallback_for_route(&self, route: &str) -> Option<&ImplementerFallback> {
        let fallbacks = self.fallbacks.as_deref()?;
        let by_provider = || {
            fallbacks
                .iter()
                .find(|fallback| fallback.provider.eq_ignore_ascii_case(route))
        };
        if route.eq_ignore_ascii_case(OPENROUTER_PROVIDER_ID) {
            return by_provider().or_else(|| self.named_fallback(route));
        }
        self.named_fallback(route).or_else(|| {
            if route.eq_ignore_ascii_case(OPEN_WEIGHTS_ROUTE) {
                fallbacks.first()
            } else {
                by_provider()
            }
        })
    }

    pub fn named_fallback(&self, name: &str) -> Option<&ImplementerFallback> {
        self.fallbacks
            .as_deref()?
            .iter()
            .find(|fallback| fallback.name.eq_ignore_ascii_case(name))
    }
}

/// Lanes scheduling and supervision thresholds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanesConfig {
    #[serde(default)]
    pub commit_statuses: bool,
    #[serde(default = "default_max_parallel")]
    pub max_parallel: usize,
    #[serde(default)]
    pub max_running: Option<usize>,
    #[serde(default = "default_refine_ahead")]
    pub refine_ahead: usize,
    #[serde(default)]
    pub closure_loopback: ClosureLoopback,
    #[serde(default)]
    pub soft_doc_touches: Vec<String>,
    #[serde(default)]
    pub unsupported_commands: Vec<String>,
    #[serde(default)]
    pub production_effect_paths: Vec<String>,
    #[serde(default = "default_review_round_alert")]
    pub review_round_alert: u64,
    #[serde(default = "default_disarmed_alert_minutes")]
    pub disarmed_alert_minutes: u64,
    #[serde(default = "default_stalled_alert_minutes")]
    pub stalled_alert_minutes: u64,
    #[serde(default = "default_overdue_p90_multiple")]
    pub overdue_p90_multiple: u64,
    #[serde(default = "default_review_stalled_minutes")]
    pub review_stalled_minutes: u64,
}

impl LanesConfig {
    /// Returns the `unsupported_commands` patterns whose command `text` names (contract §2.2).
    pub fn unsupported_commands_in(&self, text: &str) -> Vec<&str> {
        self.unsupported_commands
            .iter()
            .map(String::as_str)
            .filter(|pattern| {
                let words: Vec<_> = pattern
                    .split_whitespace()
                    .map(|word| regex::escape(word).replace(r"\*", r"[^\s`]*"))
                    .collect();
                !words.is_empty()
                    && regex::Regex::new(&format!(
                        r"(?:^|[^\w./-]){}(?:$|[^\w./-]|\.(?:\s|$))",
                        words.join(r"\s+")
                    ))
                    .is_ok_and(|command| command.is_match(text))
            })
            .collect()
    }
}

/// Merge configuration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MergeConfig {
    #[serde(default = "default_merge_method")]
    pub method: MergeMethod,
    #[serde(default = "default_true")]
    pub auto: bool,
    pub required_checks: Vec<String>,
}

/// Health policy section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HealthConfig {
    #[serde(default)]
    pub required_checks: Option<Vec<CheckEntry>>,
}

/// Release policy section.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReleaseConfig {
    pub checks: Vec<CheckEntry>,
    #[serde(default)]
    pub required_checks: Option<Vec<CheckEntry>>,
}

/// Pair settings override section in `.github/foreman.yml`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct PairConfigSection {
    #[serde(default)]
    pub auto_merge: Option<PairAutoMerge>,
    #[serde(default)]
    pub post_as: Option<PairPostAs>,
    #[serde(default)]
    pub evidence_repeat: Option<String>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

/// Serial resource allocation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ResourceAllocate {
    Sequential,
    None,
}

/// Serial resource declaration.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SerialResource {
    pub name: String,
    pub paths: Vec<String>,
    #[serde(default = "default_resource_allocate")]
    pub allocate: ResourceAllocate,
}

/// Verification settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, Default)]
pub struct VerificationConfig {
    #[serde(default)]
    pub production_environments: Vec<String>,
}

/// Budget settings.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BudgetConfig {
    #[serde(default)]
    pub ci_minutes_stop: Option<u64>,
    #[serde(default = "default_github_defer_percent")]
    pub github_defer_percent: u64,
}

macro_rules! impl_json_default {
    ($($ty:ty),* $(,)?) => {
        $(impl Default for $ty {
            fn default() -> Self {
                serde_json::from_value(Value::Object(Map::new())).expect("valid default config")
            }
        })*
    };
}

impl_json_default!(
    MilestonesConfig,
    ImplementerConfig,
    LanesConfig,
    BudgetConfig
);

/// Parsed and validated `.github/foreman.yml` configuration (contract v2).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForemanConfig {
    pub contract: u64,
    pub areas: Vec<String>,
    #[serde(default)]
    pub milestones: MilestonesConfig,
    #[serde(default)]
    pub implementer: ImplementerConfig,
    #[serde(default)]
    pub lanes: LanesConfig,
    pub merge: MergeConfig,
    #[serde(default)]
    pub health: Option<HealthConfig>,
    #[serde(default)]
    pub release: Option<ReleaseConfig>,
    #[serde(default)]
    pub pair: Option<PairConfigSection>,
    #[serde(default)]
    pub serial_resources: Vec<SerialResource>,
    #[serde(default)]
    pub hotspots: Vec<String>,
    #[serde(default)]
    pub verification: VerificationConfig,
    #[serde(default)]
    pub budget: BudgetConfig,
    #[serde(default)]
    pub control_issue: Option<u64>,
    #[serde(default)]
    pub observations_issue: Option<u64>,
    #[serde(default)]
    pub visual_qa: Option<VisualQaPolicy>,
    #[serde(default)]
    pub design: Option<DesignConfig>,
    #[serde(default)]
    pub ci: Option<CiProfileConfig>,
    #[serde(default)]
    pub pr_check: Option<PrCheckPolicy>,
    #[serde(default)]
    pub performance: Option<PerformanceConfig>,
}

impl ForemanConfig {
    /// Returns the permanent issues that are not backlog work: `control_issue`, and
    /// `observations_issue` when it is in `issues` (the open issues) and carries
    /// [`crate::body::OBSERVATIONS_ISSUE_MARKER`].
    pub fn exempt_issues(&self, issues: &[Issue]) -> HashSet<u64> {
        let observations = self.observations_issue.filter(|number| {
            issues
                .iter()
                .any(|issue| issue.number == *number && has_observations_issue_marker(&issue.body))
        });
        self.control_issue.into_iter().chain(observations).collect()
    }

    /// Names the role of an issue returned by [`Self::exempt_issues`].
    pub(crate) fn exempt_role(&self, number: u64) -> &'static str {
        if self.control_issue == Some(number) {
            "control issue"
        } else {
            "observations issue"
        }
    }

    /// Explains why an issue returned by [`Self::exempt_issues`] is refused as work.
    pub fn exempt_refusal(&self, number: u64) -> String {
        format!("{} #{number} is not backlog work", self.exempt_role(number))
    }

    pub(crate) fn is_soft_doc_touch(&self, entry: &str) -> bool {
        if self.lanes.soft_doc_touches.is_empty() {
            return false;
        }
        let (path, anchor) = split_doc_touch(entry);
        is_markdown_path(path)
            && self.lanes.soft_doc_touches.iter().any(|selector| {
                let (glob, section) = split_doc_touch(selector);
                (section.is_none() || section == anchor) && matches_glob(path, glob)
            })
            && !self
                .hotspots
                .iter()
                .chain(self.serial_resources.iter().flat_map(|r| &r.paths))
                .any(|glob| matches_glob(path, glob))
    }
}

pub(crate) fn split_doc_touch(entry: &str) -> (&str, Option<&str>) {
    entry
        .split_once('#')
        .map_or((entry, None), |(path, anchor)| (path, Some(anchor)))
}

pub(crate) fn is_markdown_path(path: &str) -> bool {
    let filename = path.rsplit('/').next().unwrap_or_default();
    filename.rsplit_once('.').is_some_and(|(stem, ext)| {
        !stem.is_empty()
            && ["md", "mdx", "markdown"]
                .iter()
                .any(|expected| ext.eq_ignore_ascii_case(expected))
    })
}

/// Expected Pair settings implied by `merge` configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ExpectedPairConfig {
    pub auto_merge: PairAutoMerge,
    pub post_as: Option<PairPostAs>,
}

/// Produces canonical `--explain` rows for a parsed [`ForemanConfig`], raw YAML text, and source label.
///
/// Fields omitted in `raw_yaml` are attributed to `"default"` rather than `source`.
pub fn explain_config_rows(
    cfg: &ForemanConfig,
    raw_yaml: Option<&str>,
    source: &str,
) -> Vec<ConfigExplainRow> {
    let raw_obj = raw_yaml
        .and_then(|text| parse_yaml_to_json(text).ok())
        .and_then(|v| match v {
            Value::Object(map) => Some(map),
            _ => None,
        });
    let has_field = |section: &str, key: &str| -> bool {
        raw_obj
            .as_ref()
            .and_then(|m| m.get(section))
            .and_then(Value::as_object)
            .and_then(|s| s.get(key))
            .is_some_and(|v| !v.is_null())
    };
    let field_source = |section: &str, key: &str| -> String {
        if raw_obj.is_none() || has_field(section, key) {
            source.to_owned()
        } else {
            "default".to_owned()
        }
    };

    let row = |key: &str, value, source| ConfigExplainRow {
        key: key.to_owned(),
        value,
        source,
        error: None,
    };
    let explicit = |key, value| row(key, value, source.to_owned());
    let field = |section, key, value| {
        row(
            &format!("{section}.{key}"),
            value,
            field_source(section, key),
        )
    };
    let pair = expected_pair_config(cfg);
    let auto_merge = cfg.pair.as_ref().and_then(|p| p.auto_merge);
    let post_as = cfg.pair.as_ref().and_then(|p| p.post_as);
    let lanes = &cfg.lanes;
    let mut rows = vec![
        explicit("contract", json!(cfg.contract)),
        explicit("areas", json!(cfg.areas)),
        field("milestones", "pattern", json!(cfg.milestones.pattern)),
        field("implementer", "skill", json!(cfg.implementer.skill)),
        field("merge", "method", json!(cfg.merge.method)),
        field("merge", "auto", json!(cfg.merge.auto)),
        explicit("merge.required_checks", json!(cfg.merge.required_checks)),
        explain_pair_setting("pair.auto_merge", auto_merge, Some(pair.auto_merge), source),
        explain_pair_setting("pair.post_as", post_as, pair.post_as, source),
        field("lanes", "max_parallel", json!(lanes.max_parallel)),
        field("lanes", "max_running", json!(lanes.max_running)),
        field("lanes", "refine_ahead", json!(lanes.refine_ahead)),
        field("lanes", "closure_loopback", json!(lanes.closure_loopback)),
        field("lanes", "soft_doc_touches", json!(lanes.soft_doc_touches)),
        field(
            "lanes",
            "unsupported_commands",
            json!(lanes.unsupported_commands),
        ),
        field(
            "lanes",
            "production_effect_paths",
            json!(lanes.production_effect_paths),
        ),
        field(
            "lanes",
            "stalled_alert_minutes",
            json!(lanes.stalled_alert_minutes),
        ),
    ];
    let issue_row = |key, number: Option<u64>| number.map(|n| explicit(key, json!(n)));
    rows.extend(issue_row("control_issue", cfg.control_issue));
    rows.extend(issue_row("observations_issue", cfg.observations_issue));
    if let Some(ref design) = cfg.design {
        rows.push(field("design", "skill", json!(design.skill)));
    }
    if let Some(ref ci) = cfg.ci {
        rows.push(explicit("ci.profile", json!(ci.profile)));
    }
    rows
}

fn explain_pair_setting<T: Serialize>(
    key: &str,
    configured: Option<T>,
    derived: Option<T>,
    source: &str,
) -> ConfigExplainRow {
    let source = if configured.is_some() {
        source.to_owned()
    } else if derived.is_some() {
        format!("{source} (derived)")
    } else {
        "default".to_owned()
    };
    ConfigExplainRow {
        key: key.to_owned(),
        value: json!(configured.or(derived)),
        source,
        error: None,
    }
}

/// Derives the Pair configuration implied by `config.merge`.
pub fn expected_pair_config(config: &ForemanConfig) -> ExpectedPairConfig {
    let auto_merge = if config.merge.auto {
        match config.merge.method {
            MergeMethod::Squash => PairAutoMerge::Squash,
            MergeMethod::Merge => PairAutoMerge::Merge,
            MergeMethod::Rebase => PairAutoMerge::Rebase,
        }
    } else {
        PairAutoMerge::Off
    };
    let post_as = if config
        .merge
        .required_checks
        .iter()
        .any(|c| c == "Pair review")
    {
        Some(PairPostAs::Bot)
    } else {
        None
    };
    ExpectedPairConfig {
        auto_merge,
        post_as,
    }
}

/// Returns CI profile policy conflicts for the workflow checks in `config.ci`.
pub fn profile_conflicts(config: &ForemanConfig) -> Vec<&'static str> {
    let Some(ci) = config.ci.as_ref() else {
        return Vec::new();
    };
    let health: Option<Vec<&str>> = config
        .health
        .as_ref()
        .and_then(|h| h.required_checks.as_ref())
        .map(|checks| checks.iter().map(CheckEntry::name).collect());
    let mut conflicts = Vec::new();
    if ci.check == "Pair review" || ci.check == "Conventional PR title" {
        conflicts.push("reserved ci.check");
    }
    match ci.profile {
        CiProfileKind::MainGated => {
            if config.merge.required_checks.iter().any(|c| c == &ci.check) {
                conflicts.push("hosted main check required on PRs");
            }
            if !health
                .as_ref()
                .is_some_and(|checks| checks.contains(&ci.check.as_str()))
            {
                conflicts.push("explicit health.required_checks must include ci.check");
            }
            if ci.schedule.is_some() {
                conflicts.push("schedule requires pr-gated");
            }
        }
        CiProfileKind::PrGated => {
            let pr_check_required = config
                .pr_check
                .as_ref()
                .is_some_and(|pc| config.merge.required_checks.iter().any(|c| c == &pc.name));
            if !pr_check_required {
                conflicts.push("pr-gated requires pr_check in merge.required_checks");
            }
            if ci.release.is_some() || !ci.doc_paths.is_empty() {
                conflicts.push("pr-gated cannot declare release or doc_paths");
            }
            if ci.schedule.is_some()
                && let Some(health_checks) = health.as_ref()
                && !health_checks.contains(&ci.check.as_str())
            {
                conflicts.push("scheduled ci.check missing from health.required_checks");
            }
        }
    }
    conflicts
}

/// Converts a `serde_yaml_ng::Value` into a `serde_json::Value`.
pub fn yaml_to_json(value: serde_yaml_ng::Value) -> Result<Value, String> {
    match value {
        serde_yaml_ng::Value::Null => Ok(Value::Null),
        serde_yaml_ng::Value::Bool(b) => Ok(Value::Bool(b)),
        serde_yaml_ng::Value::Number(n) => {
            if let Some(i) = n.as_i64() {
                Ok(Value::Number(i.into()))
            } else if let Some(u) = n.as_u64() {
                Ok(Value::Number(u.into()))
            } else if let Some(f) = n.as_f64() {
                serde_json::Number::from_f64(f)
                    .map(Value::Number)
                    .ok_or_else(|| format!("non-finite YAML number: {f}"))
            } else {
                Err("unsupported YAML number".to_owned())
            }
        }
        serde_yaml_ng::Value::String(s) => Ok(Value::String(s)),
        serde_yaml_ng::Value::Sequence(seq) => {
            let mut out = Vec::with_capacity(seq.len());
            for item in seq {
                out.push(yaml_to_json(item)?);
            }
            Ok(Value::Array(out))
        }
        serde_yaml_ng::Value::Mapping(map) => {
            let mut out = Map::with_capacity(map.len());
            for (k, v) in map {
                let key = match k {
                    serde_yaml_ng::Value::String(s) => s,
                    serde_yaml_ng::Value::Number(n) => n.to_string(),
                    serde_yaml_ng::Value::Bool(b) => b.to_string(),
                    serde_yaml_ng::Value::Null => "null".to_owned(),
                    other => {
                        return Err(format!("non-scalar YAML mapping key: {other:?}"));
                    }
                };
                if out.contains_key(&key) {
                    return Err(format!("duplicate YAML mapping key: {key:?}"));
                }
                out.insert(key, yaml_to_json(v)?);
            }
            Ok(Value::Object(out))
        }
        serde_yaml_ng::Value::Tagged(tagged) => yaml_to_json(tagged.value),
    }
}

/// Parses an arbitrary YAML document into a [`serde_json::Value`].
pub fn parse_yaml_to_json(text: &str) -> Result<Value, ConfigError> {
    let raw: serde_yaml_ng::Value = serde_yaml_ng::from_str(text).map_err(|err| {
        let first_line = err.to_string();
        let summary = first_line.lines().next().unwrap_or("invalid YAML");
        ConfigError(format!("not valid YAML: {summary}"))
    })?;
    yaml_to_json(raw).map_err(|e| ConfigError(format!("not valid YAML: {e}")))
}

/// Parses and validates `.github/foreman.yml` text against contract v2.
pub fn parse_config(text: &str) -> Result<ForemanConfig, ConfigError> {
    let mut json = parse_yaml_to_json(text)?;
    let Some(obj) = json.as_object_mut() else {
        return Err(ConfigError("not a YAML mapping".to_owned()));
    };

    if let Some(contract) = obj.get("contract")
        && contract.as_u64() != Some(CONTRACT_VERSION)
    {
        return Err(ConfigError(format!(
            "contract {contract} is not supported; this foreman supports contract {CONTRACT_VERSION}"
        )));
    }

    for key in [
        "milestones",
        "implementer",
        "lanes",
        "verification",
        "budget",
    ] {
        if matches!(obj.get(key), None | Some(Value::Null)) {
            obj.insert(key.to_owned(), Value::Object(Map::new()));
        }
    }
    for key in ["serial_resources", "hotspots"] {
        if matches!(obj.get(key), None | Some(Value::Null)) {
            obj.insert(key.to_owned(), Value::Array(Vec::new()));
        }
    }

    validate_config(&json).map_err(ConfigError)?;
    let parsed: ForemanConfig =
        serde_json::from_value(json).map_err(|e| ConfigError(e.to_string()))?;
    JsRegex::compile(&parsed.milestones.pattern)
        .map_err(|e| ConfigError(format!("invalid milestones.pattern: {e}")))?;
    if let Some(number) = parsed.observations_issue
        && parsed.control_issue == Some(number)
    {
        return Err(ConfigError(format!(
            "observations_issue must differ from control_issue #{number}"
        )));
    }
    validate_soft_doc_touches(&parsed)?;
    validate_production_effect_paths(&parsed.lanes)?;
    Ok(parsed)
}

fn validate_production_effect_paths(lanes: &LanesConfig) -> Result<(), ConfigError> {
    for glob in &lanes.production_effect_paths {
        let is_relative = glob == glob.trim()
            && !glob.contains('#')
            && !glob.split('/').any(|part| matches!(part, "" | "." | ".."));
        if !is_relative || !is_valid_glob(glob) {
            return Err(ConfigError(format!(
                "lanes.production_effect_paths entry {glob:?} needs a valid repository-relative path or glob, without surrounding whitespace, `#`, or empty, `.` or `..` segments"
            )));
        }
    }
    Ok(())
}

/// The empty alternative matches the empty path only if [`matches_glob`] accepts every branch.
fn is_valid_glob(glob: &str) -> bool {
    globset::GlobBuilder::new(glob)
        .empty_alternates(true)
        .build()
        .is_ok()
        && matches_glob("", &format!("{{,{glob}}}"))
}

macro_rules! default_fns {
    ($($name:ident: $ty:ty = $val:expr;)*) => {
        $(fn $name() -> $ty { $val })*
    };
}

default_fns! {
    default_check_name: String = "check".to_owned();
    default_setup_auto: SetupMode = SetupMode::Auto;
    default_pr_check_budget_minutes: u64 = 30;
    default_true: bool = true;
    default_design_skill: String = "pair:design".to_owned();
    default_milestone_pattern: String = r"^(v\d+|M\d+)".to_owned();
    default_implementer_skill: String = "pair:implement".to_owned();
    default_max_parallel: usize = 2;
    default_refine_ahead: usize = 1;
    default_review_round_alert: u64 = 5;
    default_disarmed_alert_minutes: u64 = 30;
    default_stalled_alert_minutes: u64 = 240;
    default_overdue_p90_multiple: u64 = 3;
    default_review_stalled_minutes: u64 = 30;
    default_merge_method: MergeMethod = MergeMethod::Squash;
    default_resource_allocate: ResourceAllocate = ResourceAllocate::None;
    default_github_defer_percent: u64 = 20;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_section_defaults_and_pair_post_as_roundtrip() {
        assert_eq!(MilestonesConfig::default().pattern, r"^(v\d+|M\d+)");
        let imp = ImplementerConfig::default();
        assert_eq!(imp.skill, "pair:implement");
        assert!(imp.fallbacks.is_none());
        let lanes = LanesConfig::default();
        assert!(!lanes.commit_statuses);
        assert_eq!(lanes.max_parallel, 2);
        assert_eq!(lanes.refine_ahead, 1);
        assert_eq!(lanes.closure_loopback, ClosureLoopback::Auto);
        assert_eq!(lanes.review_round_alert, 5);
        assert_eq!(lanes.disarmed_alert_minutes, 30);
        assert_eq!(lanes.stalled_alert_minutes, 240);
        assert_eq!(lanes.overdue_p90_multiple, 3);
        assert_eq!(lanes.review_stalled_minutes, 30);
        let budget = BudgetConfig::default();
        assert!(budget.ci_minutes_stop.is_none());
        assert_eq!(budget.github_defer_percent, 20);

        let pair: PairConfigSection =
            serde_json::from_str(r#"{"post_as":"self"}"#).expect("deserialize self");
        assert_eq!(pair.post_as, Some(PairPostAs::SelfUser));
        assert_eq!(
            serde_json::to_value(&pair).expect("serialize")["post_as"],
            "self"
        );
    }

    #[test]
    fn unsupported_commands_match_whole_words_as_written() {
        let base = "contract: 2\nareas: [core]\nmerge: {required_checks: [CI]}\n";
        assert!(
            parse_config(base)
                .unwrap()
                .lanes
                .unsupported_commands
                .is_empty()
        );
        let with =
            |list: &str| parse_config(&format!("{base}lanes: {{unsupported_commands: {list}}}\n"));
        for invalid in ["docker", "['']", "[' ']", "[1]"] {
            assert!(with(invalid).is_err(), "{invalid}");
        }
        let lanes = with("['docker', 'xcodebuild test', 'pnpm e2e:*']")
            .unwrap()
            .lanes;
        for (text, expected) in [
            ("run `docker compose up`", &["docker"][..]),
            ("Run docker.", &["docker"]),
            ("edit docs/docker.md and docker-compose.yml", &[]),
            ("dockerize the app", &[]),
            ("`xcodebuild\n  test -scheme App`", &["xcodebuild test"]),
            ("`xcodebuild build`", &[]),
            ("`pnpm e2e:ios` then `docker ps`", &["docker", "pnpm e2e:*"]),
            ("`pnpm test`", &[]),
        ] {
            assert_eq!(lanes.unsupported_commands_in(text), expected, "{text}");
        }
    }

    #[test]
    fn production_effect_paths_accept_only_globs_that_can_match_a_touch() {
        let base = "contract: 2\nareas: [core]\nmerge: {required_checks: [CI]}\n";
        let too_many = "{a,b}".repeat(9);
        for (glob, valid) in [
            ("engine/internal/compute/**", true),
            ("db/{schema,{seed,views}}/*.sql", true),
            ("src/[a-c]?.rs", true),
            (".github/foreman.yml", true),
            ("", false),
            (" ", false),
            (" engine/**", false),
            ("./engine/**", false),
            ("/engine/**", false),
            ("engine/", false),
            ("a/../engine/**", false),
            ("engine/a.go#Run", false),
            ("src/[unclosed", false),
            ("src/{a,b", false),
            ("a}{b", false),
            (too_many.as_str(), false),
        ] {
            let list = serde_json::json!([glob]);
            let yaml = format!("{base}lanes: {{production_effect_paths: {list}}}\n");
            let parsed = parse_config(&yaml);
            assert_eq!(parsed.is_ok(), valid, "{glob:?}: {parsed:?}");
            if let Ok(config) = parsed {
                let rows = explain_config_rows(&config, Some(&yaml), "repo");
                let mut rows = rows.iter();
                let row = rows.find(|row| row.key == "lanes.production_effect_paths");
                let row = row.unwrap();
                assert_eq!((&row.value, row.source.as_str()), (&list, "repo"));
            }
        }
    }

    #[test]
    fn fallback_lookup_orders_names_aliases_and_providers() {
        let plain = &[("first", "opencode"), ("second", "openrouter")][..];
        let shadowed = &[
            ("openkodo", "opencode"),
            ("openrouter", "opencode"),
            ("last", "openrouter"),
            ("open-weights", "openkodo"),
        ][..];
        let no_openrouter = &[("a", "opencode"), ("openrouter", "openkodo")][..];
        for (declared, route, expected) in [
            (plain, "second", Some("second")),
            (plain, "SECOND", Some("second")),
            (plain, "openrouter", Some("second")),
            (plain, "open-weights", Some("first")),
            (plain, "opencode", Some("first")),
            (plain, "openkodo", None),
            (plain, "primary", None),
            (shadowed, "openkodo", Some("openkodo")),
            (shadowed, "opencode", Some("openkodo")),
            (shadowed, "openrouter", Some("last")),
            (shadowed, "open-weights", Some("open-weights")),
            (no_openrouter, "openrouter", Some("openrouter")),
            (&[], "open-weights", None),
        ] {
            let fallbacks: Vec<_> = declared
                .iter()
                .map(|(name, provider)| {
                    serde_json::json!({"name": name, "provider": provider, "harness": "claude", "model": "m"})
                })
                .collect();
            let config: ImplementerConfig =
                serde_json::from_value(serde_json::json!({ "fallbacks": fallbacks })).unwrap();
            assert_eq!(
                config.fallback_for_route(route).map(|fb| fb.name.as_str()),
                expected,
                "{route} in {declared:?}"
            );
        }
    }

    #[test]
    fn yaml_to_json_rejects_colliding_keys_and_explain_marks_omitted_defaults() {
        let dup_err = parse_yaml_to_json("true: 1\n\"true\": 2\n").unwrap_err();
        assert!(dup_err.to_string().contains("duplicate YAML mapping key"));

        let yaml = "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review]\nbudget:\n  github_defer_percent: 10\n";
        let cfg = parse_config(yaml).unwrap();
        assert_eq!(cfg.budget.github_defer_percent, 10);
        let rows = explain_config_rows(&cfg, Some(yaml), ".github/foreman.yml");
        assert_eq!(
            rows.iter()
                .find(|r| r.key == "lanes.max_parallel")
                .unwrap()
                .source,
            "default"
        );
        assert_eq!(
            rows.iter()
                .find(|r| r.key == "merge.method")
                .unwrap()
                .source,
            "default"
        );
        assert_eq!(
            rows.iter().find(|r| r.key == "areas").unwrap().source,
            ".github/foreman.yml"
        );
        assert!(rows.iter().all(|r| r.key != "budget.github_defer_percent"));
    }
}
