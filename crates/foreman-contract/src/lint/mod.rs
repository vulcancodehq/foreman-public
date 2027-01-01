//! Evaluates the rules of contract §9 against a [`Snapshot`].

pub mod filed_specs;
pub mod performance;
mod soft_doc_touches;
pub mod visual_qa;

use std::collections::{HashMap, HashSet};
use std::fmt;

pub use foreman_protocol::LintSeverity as Severity;
use foreman_protocol::models::PAIR_ROLE_KEYS;
use serde::{Deserialize, Serialize};
use strum::IntoStaticStr;

pub(crate) use self::soft_doc_touches::validate_soft_doc_touches;
use crate::body::{
    AbsentSection, DecisionProblemRule, DecisionRecord, ForemanBlockProblem, ForemanBlockRead,
    ForemanLane, OBSERVATIONS_ISSUE_MARKER, QuestionState, amendments, extract_rfc_paths,
    has_amendment_evidence, has_observations_issue_marker, parse_decisions, prose_dependencies,
    read_foreman_block, section, task_list_items,
};
use crate::config::{
    CheckEntry, ConfigError, ForemanConfig, expected_pair_config, parse_config, profile_conflicts,
};
use crate::health::{VISUAL_QA_CONTEXTS, health_policy};
use crate::schema::{JsRegex, validate_run_surface_reference};
use crate::snapshot::{Issue, IssueState, Snapshot, is_local_blocker};
use crate::vocab::{DERIVED_STATE_LABELS, ISSUE_TYPES, reserved_family, vocabulary};

/// Classification of an open issue under contract §3.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ItemClass {
    Epic,
    Container,
    Human,
    Agent,
}

impl ItemClass {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Classifies an open issue per contract §3.
pub fn classify(issue: &Issue) -> ItemClass {
    if issue.issue_type.as_deref() == Some("Epic") {
        return ItemClass::Epic;
    }
    if issue.sub_issues.iter().any(|s| s.state == IssueState::Open) {
        return ItemClass::Container;
    }
    if issue.has_label("needs: human") {
        return ItemClass::Human;
    }
    ItemClass::Agent
}

macro_rules! define_rules {
    ($($variant:ident => $name:literal, $sev:ident),* $(,)?) => {
        /// Canonical lint rule identifiers from contract §9.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
        #[serde(rename_all = "kebab-case")]
        pub enum RuleId {
            $($variant,)*
        }

        impl RuleId {
            /// Contract lint rules paired with their canonical severities.
            pub const ALL: &'static [(RuleId, Severity)] = &[
                $((Self::$variant, Severity::$sev),)*
            ];

            /// Returns the kebab-case rule identifier string.
            pub const fn as_str(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)*
                }
            }

            /// Returns the contract-mandated severity for this rule.
            pub const fn severity(self) -> Severity {
                match self {
                    $(Self::$variant => Severity::$sev,)*
                }
            }
        }

        impl fmt::Display for RuleId {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(self.as_str())
            }
        }
    };
}

define_rules! {
    VisualAreaUncovered => "visual-area-uncovered", Warning,
    VisualCheckNoFullCapture => "visual-check-no-full-capture", Warning,
    VisualReferenceSizeMismatch => "visual-reference-size-mismatch", Warning,
    VisualReferenceNotPng => "visual-reference-not-png", Warning,
    VisualRecipeUnresolved => "visual-recipe-unresolved", Warning,
    VisualAffectsOrphan => "visual-affects-orphan", Warning,
    VisualExemptionReasonMissing => "visual-exemption-reason-missing", Warning,
    VisualEntryDuplicate => "visual-entry-duplicate", Warning,
    VisualCompanionInvalid => "visual-companion-invalid", Error,
    VisualEvidenceUnreadable => "visual-evidence-unreadable", Warning,
    PerformanceGraph => "performance-graph", Error,
    PerformanceWorkload => "performance-workload", Error,
    PerformanceEnvironment => "performance-environment", Error,
    PerformanceConfirmation => "performance-confirmation", Error,
    PerformanceStaged => "performance-staged", Error,
    PerformanceBugRegression => "performance-bug-regression", Error,
    ConfigMissing => "config-missing", Error,
    ConfigInvalid => "config-invalid", Error,
    DesignVisualQaMissing => "design-visual-qa-missing", Error,
    DesignIssueWithoutConfig => "design-issue-without-config", Error,
    DesignIssueUnblocking => "design-issue-unblocking", Error,
    PrCheckConflict => "pr-check-conflict", Error,
    CiProfileConflict => "ci-profile-conflict", Error,
    CheckPolicyConflict => "check-policy-conflict", Error,
    HealthCheckPrOnly => "health-check-pr-only", Warning,
    AutoMergeNotAllowed => "auto-merge-not-allowed", Error,
    MergeCheckNotRequired => "merge-check-not-required", Error,
    PairSettingConflict => "pair-setting-conflict", Error,
    PairRoleKeyIgnored => "pair-role-key-ignored", Warning,
    ImplementerFallbackDuplicate => "implementer-fallback-duplicate", Error,
    ControlIssueMissing => "control-issue-missing", Error,
    ControlIssueUnpinned => "control-issue-unpinned", Warning,
    ObservationsIssueMissing => "observations-issue-missing", Warning,
    IssueTypesMissing => "issue-types-missing", Error,
    MilestoneUnordered => "milestone-unordered", Warning,
    LabelUndefined => "label-undefined", Error,
    LabelUnknown => "label-unknown", Error,
    TypeMissing => "type-missing", Error,
    DependencyCycle => "dependency-cycle", Error,
    ParentNotEpic => "parent-not-epic", Warning,
    EpicEmpty => "epic-empty", Warning,
    EpicComplete => "epic-complete", Warning,
    EpicRfcMissing => "epic-rfc-missing", Warning,
    ParentCompleteUngated => "parent-complete-ungated", Error,
    ProseDependencyDrift => "prose-dependency-drift", Warning,
    MilestoneClosed => "milestone-closed", Error,
    AreaMissing => "area-missing", Error,
    PriorityMissing => "priority-missing", Error,
    LabelConflict => "label-conflict", Error,
    SpecStateMissing => "spec-state-missing", Error,
    SpecOnNonAgentItem => "spec-on-non-agent-item", Warning,
    LabelDerivedState => "label-derived-state", Warning,
    PausedNotParent => "paused-not-parent", Warning,
    SectionMissing => "section-missing", Error,
    DoneWhenEmpty => "done-when-empty", Warning,
    ForemanBlockInvalid => "foreman-block-invalid", Error,
    LaneSpecMissing => "lane-spec-missing", Error,
    RunSurfaceFreeText => "run-surface-free-text", Warning,
    DecisionIdDuplicate => "decision-id-duplicate", Error,
    DecisionLinkInvalid => "decision-link-invalid", Error,
    DecisionOwnerMismatch => "decision-owner-mismatch", Warning,
    DoneWhenAmendmentUnauthorized => "done-when-amendment-unauthorized", Warning,
    DecisionUnidentified => "decision-unidentified", Warning,
    DecisionUngated => "decision-ungated", Error,
    DecisionGateUnexplained => "decision-gate-unexplained", Warning,
    DecisionHeadingFormat => "decision-heading-format", Warning,
    PrUnlinked => "pr-unlinked", Warning,
    PrChangeFragmentMissing => "pr-change-fragment-missing", Warning,
    LaneProductionStep => "lane-production-step", Warning,
    SiblingLeavesUnlinked => "sibling-leaves-unlinked", Warning,
    SyntheticSeedUnordered => "synthetic-seed-unordered", Warning,
}

/// Single contract lint finding.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Finding {
    pub rule: RuleId,
    pub severity: Severity,
    pub subject: String,
    pub message: String,
}

/// Constructs a [`Finding`] with the canonical severity for `rule`.
pub fn finding(rule: RuleId, subject: impl Into<String>, message: impl Into<String>) -> Finding {
    Finding {
        rule,
        severity: rule.severity(),
        subject: subject.into(),
        message: message.into(),
    }
}

/// Source of the configuration used during linting.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, IntoStaticStr)]
#[serde(rename_all = "lowercase")]
#[strum(serialize_all = "lowercase")]
pub enum ConfigSource {
    Repository,
    Override,
    None,
}

impl ConfigSource {
    pub fn as_str(self) -> &'static str {
        self.into()
    }
}

/// Full result of linting a [`Snapshot`].
#[derive(Debug, Clone, PartialEq)]
pub struct LintReport {
    pub repo: String,
    pub config: Option<ForemanConfig>,
    pub config_source: ConfigSource,
    pub findings: Vec<Finding>,
}

impl LintReport {
    /// Returns true when at least one finding has [`Severity::Error`].
    pub fn has_errors(&self) -> bool {
        self.findings.iter().any(|f| f.severity == Severity::Error)
    }

    /// Returns the JSON payload matching `command-results.schema.json#/$defs/lint`.
    pub fn to_cli_json(&self) -> LintCliPayload {
        LintCliPayload {
            repo: self.repo.clone(),
            config_source: self.config_source,
            findings: self.findings.clone(),
        }
    }
}

/// CLI `--json` output shape for `foreman lint` (`command-results.schema.json#/$defs/lint`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LintCliPayload {
    pub repo: String,
    pub config_source: ConfigSource,
    pub findings: Vec<Finding>,
}

/// Extracts area names from `area:` labels defined on the repository when no config is valid.
pub fn repo_areas(snapshot: &Snapshot) -> Vec<String> {
    let re = static_regex!(r"(?i)^area:\s*");
    snapshot
        .labels
        .iter()
        .filter(|l| reserved_family(l) == Some("area"))
        .map(|l| re.replace(l, "").into_owned())
        .collect()
}

fn labels_in_family<'a>(issue: &'a Issue, family: &str) -> Vec<&'a str> {
    issue
        .labels
        .iter()
        .filter(|l| reserved_family(l) == Some(family))
        .map(String::as_str)
        .collect()
}

/// Runs all Contract v2 lint rules purely over `snapshot` (and optional override config text).
pub fn lint_snapshot(snapshot: &Snapshot, override_config: Option<&str>) -> LintReport {
    let parsed = override_config
        .or(snapshot.config.as_deref())
        .map(parse_config)
        .transpose();
    lint_snapshot_with_config(snapshot, override_config.is_some(), parsed)
}

pub(crate) fn lint_snapshot_with_config(
    snapshot: &Snapshot,
    has_override: bool,
    parsed: Result<Option<ForemanConfig>, ConfigError>,
) -> LintReport {
    let mut findings = Vec::new();
    let config_source = if has_override {
        ConfigSource::Override
    } else if snapshot.config.is_some() {
        ConfigSource::Repository
    } else {
        ConfigSource::None
    };

    if snapshot.config.is_none() {
        findings.push(finding(
            RuleId::ConfigMissing,
            "repo",
            format!(
                ".github/foreman.yml is absent from {}",
                snapshot.default_branch
            ),
        ));
    }

    let config = match parsed {
        Ok(config) => config,
        Err(err) => {
            findings.push(finding(
                RuleId::ConfigInvalid,
                "repo",
                format!("{} config: {err}", config_source.as_str()),
            ));
            None
        }
    };

    findings.extend(repository_rules(snapshot, config.as_ref()));
    findings.extend(performance::performance_config_findings(config.as_ref()));

    if let Some(vqa) = config.as_ref().and_then(|c| c.visual_qa.as_ref()) {
        let evidence = if config_source == ConfigSource::Repository {
            snapshot.visual_evidence.as_ref()
        } else {
            None
        };
        findings.extend(visual_qa::visual_qa_findings(vqa, evidence));
    }

    let exempt = config
        .as_ref()
        .map(|c| c.exempt_issues(&snapshot.issues))
        .unwrap_or_default();
    let areas: Vec<String> = match config.as_ref() {
        Some(c) => c.areas.clone(),
        None => repo_areas(snapshot),
    };

    for issue in &snapshot.issues {
        if exempt.contains(&issue.number) {
            continue;
        }
        findings.extend(issue_rules(issue, config.as_ref(), &areas, snapshot));
    }

    findings.extend(dependency_cycles(&snapshot.issues, &snapshot.repo));

    let backlog: Vec<&Issue> = snapshot
        .issues
        .iter()
        .filter(|i| !exempt.contains(&i.number))
        .collect();
    findings.extend(filed_specs::filed_spec_findings(&backlog, &snapshot.repo));
    if let Some(policy) = config.as_ref().and_then(|c| c.visual_qa.as_ref()) {
        findings.extend(filed_specs::synthetic_seed_findings(
            &backlog,
            &snapshot.repo,
            policy,
        ));
    }

    let change_frag = static_regex!(r"^changes/[^/]+\.md$");
    for pr in &snapshot.pull_requests {
        if pr.closing_issues.is_empty() {
            findings.push(finding(
                RuleId::PrUnlinked,
                format!("PR #{}", pr.number),
                format!("closes no issue (branch {})", pr.head_ref_name),
            ));
        } else if !pr.files.iter().any(|f| change_frag.is_match(f)) {
            findings.push(finding(
                RuleId::PrChangeFragmentMissing,
                format!("PR #{}", pr.number),
                "closes an issue but adds no changes/*.md file",
            ));
        }
    }

    sort_findings(&mut findings);

    LintReport {
        repo: snapshot.repo.clone(),
        config,
        config_source,
        findings,
    }
}

fn repository_rules(snapshot: &Snapshot, config: Option<&ForemanConfig>) -> Vec<Finding> {
    let mut out = Vec::new();
    if let Some(cfg) = config {
        integration_rules(cfg, &mut out);
        check_policy_rules(cfg, &mut out);
        fallback_rules(cfg, &mut out);
        merge_settings_rules(snapshot, cfg, &mut out);
        control_issue_rules(snapshot, cfg, &mut out);
        observations_issue_rules(snapshot, cfg, &mut out);
    }
    catalog_rules(snapshot, config, &mut out);
    label_vocabulary_rules(snapshot, config, &mut out);
    out
}

fn integration_rules(cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    if cfg.design.is_some() && cfg.visual_qa.is_none() {
        out.push(finding(
            RuleId::DesignVisualQaMissing,
            "repo",
            "design requires visual_qa for its design directory",
        ));
    }

    if let Some(ref pr_check) = cfg.pr_check {
        let conflicts_with_review = pr_check.name == "Pair review";
        let conflicts_with_release = cfg
            .release
            .as_ref()
            .is_some_and(|r| r.checks.iter().any(|c| c.name() == pr_check.name));
        if conflicts_with_review || conflicts_with_release {
            out.push(finding(
                RuleId::PrCheckConflict,
                "repo",
                "PR check conflicts with review or release publication",
            ));
        }
    }

    let ci_conflicts = profile_conflicts(cfg);
    if !ci_conflicts.is_empty() {
        out.push(finding(
            RuleId::CiProfileConflict,
            "repo",
            ci_conflicts.join("; "),
        ));
    }
}

fn fallback_rules(cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    let mut seen_fallbacks = HashSet::new();
    let mut repeated_fallbacks = Vec::new();
    let mut repeated_set = HashSet::new();
    for route in cfg.implementer.fallbacks.as_deref().unwrap_or(&[]) {
        if !seen_fallbacks.insert(route.name.as_str()) && repeated_set.insert(route.name.as_str()) {
            repeated_fallbacks.push(route.name.as_str());
        }
        if let Some(problem) = route.provider_problem() {
            out.push(finding(
                RuleId::ConfigInvalid,
                "repo",
                format!(
                    "implementer fallback \"{}\" provider \"{}\" {problem}",
                    route.name, route.provider
                ),
            ));
        }
    }
    for name in repeated_fallbacks {
        out.push(finding(
            RuleId::ImplementerFallbackDuplicate,
            "repo",
            format!("implementer fallback name \"{name}\" is repeated"),
        ));
    }
}

fn check_policy_rules(cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    let policy = health_policy(cfg, None);
    if let Some(ref rel) = cfg.release {
        let prereqs: Vec<&str> = policy
            .checks
            .iter()
            .chain(
                rel.required_checks
                    .as_deref()
                    .unwrap_or(&policy.checks)
                    .iter(),
            )
            .map(CheckEntry::name)
            .collect();
        let mut overlap = Vec::new();
        let mut seen = HashSet::new();
        for entry in &rel.checks {
            let name = entry.name();
            if prereqs.contains(&name) && seen.insert(name) {
                overlap.push(name);
            }
        }
        if !overlap.is_empty() {
            out.push(finding(
                RuleId::CheckPolicyConflict,
                "repo",
                format!(
                    "publication checks overlap health or prerequisites: {}",
                    overlap.join(", ")
                ),
            ));
        }
    }

    let pr_only_names: Vec<&str> = if cfg.visual_qa.is_some() {
        let mut v = vec!["Pair review"];
        v.extend(VISUAL_QA_CONTEXTS);
        v
    } else {
        vec!["Pair review"]
    };
    let has_pr_only_health = cfg
        .health
        .as_ref()
        .and_then(|h| h.required_checks.as_ref())
        .into_iter()
        .flatten()
        .chain(
            cfg.release
                .as_ref()
                .and_then(|r| r.required_checks.as_ref())
                .into_iter()
                .flatten(),
        )
        .chain(
            cfg.release
                .as_ref()
                .into_iter()
                .flat_map(|r| r.checks.iter()),
        )
        .any(|entry| pr_only_names.contains(&entry.name()));
    if has_pr_only_health {
        out.push(finding(
            RuleId::HealthCheckPrOnly,
            "repo",
            if cfg.visual_qa.is_some() {
                "PR-only contexts cannot supply default-branch health or release evidence"
            } else {
                "Pair review cannot supply default-branch health or release evidence"
            },
        ));
    }
}

fn merge_settings_rules(snapshot: &Snapshot, cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    let expected_pair = expected_pair_config(cfg);
    if let Some(ref pair) = cfg.pair {
        for key in pair
            .extra
            .keys()
            .filter(|key| PAIR_ROLE_KEYS.contains(&key.as_str()))
        {
            out.push(finding(
                RuleId::PairRoleKeyIgnored,
                "repo",
                format!("pair.{key} is ignored. Use foreman roles set"),
            ));
        }
        if let Some(am) = pair.auto_merge
            && am != expected_pair.auto_merge
        {
            out.push(finding(
                RuleId::PairSettingConflict,
                "repo",
                format!(
                    "pair.auto_merge is {} but merge settings imply {}",
                    am.as_str(),
                    expected_pair.auto_merge.as_str()
                ),
            ));
        }
        if let Some(exp_post) = expected_pair.post_as
            && let Some(actual_post) = pair.post_as
            && actual_post != exp_post
        {
            out.push(finding(
                RuleId::PairSettingConflict,
                "repo",
                format!(
                    "pair.post_as is {} but merge.required_checks implies {}",
                    actual_post.as_str(),
                    exp_post.as_str()
                ),
            ));
        }
    }

    if !snapshot.settings.auto_merge_allowed {
        out.push(finding(
            RuleId::AutoMergeNotAllowed,
            "repo",
            "the repository does not allow auto-merge",
        ));
    }
    if !snapshot
        .settings
        .merge_methods_allowed
        .contains(&cfg.merge.method)
    {
        out.push(finding(
            RuleId::AutoMergeNotAllowed,
            "repo",
            format!("merge method {} is not allowed", cfg.merge.method.as_str()),
        ));
    }
    for check in &cfg.merge.required_checks {
        if !snapshot.required_checks.contains(check) {
            out.push(finding(
                RuleId::MergeCheckNotRequired,
                "repo",
                format!(
                    "\"{check}\" is not a required check on {}",
                    snapshot.default_branch
                ),
            ));
        }
    }
}

fn control_issue_rules(snapshot: &Snapshot, cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    match cfg.control_issue {
        None => out.push(finding(
            RuleId::ControlIssueMissing,
            "repo",
            "control_issue is not set",
        )),
        Some(control) => {
            if !snapshot.issues.iter().any(|i| i.number == control) {
                out.push(finding(
                    RuleId::ControlIssueMissing,
                    "repo",
                    format!("control issue #{control} is not an open issue"),
                ));
            } else if !snapshot.pinned_issues.contains(&control) {
                out.push(finding(
                    RuleId::ControlIssueUnpinned,
                    "repo",
                    format!("control issue #{control} is not pinned"),
                ));
            }
        }
    }
}

fn observations_issue_rules(snapshot: &Snapshot, cfg: &ForemanConfig, out: &mut Vec<Finding>) {
    let Some(number) = cfg.observations_issue else {
        return;
    };
    let problem = match snapshot.issues.iter().find(|i| i.number == number) {
        None => "is not an open issue".to_owned(),
        Some(issue) if !has_observations_issue_marker(&issue.body) => {
            format!("lacks the marker line {OBSERVATIONS_ISSUE_MARKER}")
        }
        Some(_) => return,
    };
    out.push(finding(
        RuleId::ObservationsIssueMissing,
        "repo",
        format!("observations issue #{number} {problem}"),
    ));
}

fn catalog_rules(snapshot: &Snapshot, config: Option<&ForemanConfig>, out: &mut Vec<Finding>) {
    let missing_types: Vec<&str> = ISSUE_TYPES
        .iter()
        .copied()
        .filter(|t| !snapshot.issue_types.iter().any(|it| it == t))
        .collect();
    if !missing_types.is_empty() {
        out.push(finding(
            RuleId::IssueTypesMissing,
            "repo",
            format!("missing issue types: {}", missing_types.join(", ")),
        ));
    }

    let pattern_str = config
        .map(|c| c.milestones.pattern.as_str())
        .unwrap_or(r"^(v\d+|M\d+)");
    match JsRegex::compile(pattern_str) {
        Ok(pattern) => {
            for m in &snapshot.milestones {
                if m.state == IssueState::Open && !pattern.is_match(&m.title) {
                    out.push(finding(
                        RuleId::MilestoneUnordered,
                        "repo",
                        format!("milestone \"{}\" does not match {pattern_str}", m.title),
                    ));
                }
            }
        }
        Err(err) => {
            out.push(finding(
                RuleId::ConfigInvalid,
                "repo",
                format!("invalid milestones.pattern: {err}"),
            ));
        }
    }
}

fn label_vocabulary_rules(
    snapshot: &Snapshot,
    config: Option<&ForemanConfig>,
    out: &mut Vec<Finding>,
) {
    let defined: HashSet<String> = snapshot
        .labels
        .iter()
        .map(|l| l.to_ascii_lowercase())
        .collect();
    let areas: Vec<String> = match config {
        Some(c) => c.areas.clone(),
        None => repo_areas(snapshot),
    };
    let expected = vocabulary(&areas);
    for label in &expected {
        if !defined.contains(&label.to_ascii_lowercase()) {
            out.push(finding(
                RuleId::LabelUndefined,
                "repo",
                format!("label \"{label}\" is not defined"),
            ));
        }
    }
    let allowed: HashSet<String> = expected.iter().map(|l| l.to_ascii_lowercase()).collect();
    for label in &snapshot.labels {
        if reserved_family(label).is_some() && !allowed.contains(&label.to_ascii_lowercase()) {
            out.push(finding(
                RuleId::LabelUnknown,
                "repo",
                format!("label \"{label}\" is in a reserved family but outside the vocabulary"),
            ));
        }
    }
}

fn issue_rules(
    issue: &Issue,
    config: Option<&ForemanConfig>,
    areas: &[String],
    snapshot: &Snapshot,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let subject = format!("#{}", issue.number);
    let kind = classify(issue);

    if issue.issue_type.is_none() {
        out.push(finding(RuleId::TypeMissing, &subject, "no issue type"));
    }

    out.extend(hierarchy_rules(issue, &subject, &snapshot.repo));
    out.extend(milestone_rules(issue, &subject));
    out.extend(label_rules(issue, &subject, kind, areas));
    out.extend(body_section_rules(issue, &subject, kind));
    out.extend(foreman_block_rules(issue, &subject, kind, config, snapshot));
    out.extend(decision_rules(issue, &subject));

    out
}

fn hierarchy_rules(issue: &Issue, subject: &str, repo: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    if let Some(ref issue_type) = issue.issue_type
        && issue_type != "Epic"
        && !issue.sub_issues.is_empty()
    {
        out.push(finding(
            RuleId::ParentNotEpic,
            subject,
            format!("{issue_type} with {} sub-issue(s)", issue.sub_issues.len()),
        ));
    }
    if issue.issue_type.as_deref() == Some("Epic") && issue.sub_issues.is_empty() {
        out.push(finding(
            RuleId::EpicEmpty,
            subject,
            "open Epic with no sub-issues",
        ));
    }
    let all_closed = !issue.sub_issues.is_empty()
        && issue
            .sub_issues
            .iter()
            .all(|s| s.state == IssueState::Closed);
    if issue.issue_type.as_deref() == Some("Epic") && all_closed {
        out.push(finding(
            RuleId::EpicComplete,
            subject,
            format!("all {} sub-issues are closed", issue.sub_issues.len()),
        ));
    }
    if issue.issue_type.as_deref() == Some("Epic") && extract_rfc_paths(&issue.body).is_empty() {
        out.push(finding(
            RuleId::EpicRfcMissing,
            subject,
            "open Epic cites no canonical RFC under docs/rfcs/*.md",
        ));
    }
    if issue.issue_type.as_deref() != Some("Epic")
        && all_closed
        && !["needs: human", "needs: decision", "foreman: hold"]
            .iter()
            .any(|l| issue.has_label(l))
    {
        out.push(finding(
            RuleId::ParentCompleteUngated,
            subject,
            "all sub-issues are closed; close the parent or gate it with needs: human, needs: decision or foreman: hold",
        ));
    }

    let mut related = HashSet::new();
    related.insert(issue.number);
    if let Some(parent) = issue.parent {
        related.insert(parent);
    }
    for sub in &issue.sub_issues {
        related.insert(sub.number);
    }
    for blocker in &issue.blocked_by {
        if is_local_blocker(blocker, repo) {
            related.insert(blocker.number);
        }
    }
    let drift: Vec<u64> = prose_dependencies(&issue.body)
        .into_iter()
        .filter(|n| !related.contains(n))
        .collect();
    if !drift.is_empty() {
        let names = drift
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(finding(
            RuleId::ProseDependencyDrift,
            subject,
            format!("body names {names}, not native blocked-by"),
        ));
    }

    out
}

fn milestone_rules(issue: &Issue, subject: &str) -> Vec<Finding> {
    if let Some(ref m) = issue.milestone
        && m.state == IssueState::Closed
    {
        return vec![finding(
            RuleId::MilestoneClosed,
            subject,
            format!("in closed milestone \"{}\"", m.title),
        )];
    }
    Vec::new()
}

fn label_rules(issue: &Issue, subject: &str, kind: ItemClass, areas: &[String]) -> Vec<Finding> {
    let mut out = Vec::new();
    if labels_in_family(issue, "area").is_empty() {
        out.push(finding(
            RuleId::AreaMissing,
            subject,
            format!("no area label (one of: {})", areas.join(", ")),
        ));
    }
    let priorities = labels_in_family(issue, "priority");
    if matches!(kind, ItemClass::Agent | ItemClass::Human) && priorities.is_empty() {
        out.push(finding(
            RuleId::PriorityMissing,
            subject,
            "no priority label",
        ));
    }
    if priorities.len() > 1 {
        out.push(finding(
            RuleId::LabelConflict,
            subject,
            format!("several priorities: {}", priorities.join(", ")),
        ));
    }
    let specs = labels_in_family(issue, "spec");
    if specs.len() > 1 {
        out.push(finding(
            RuleId::LabelConflict,
            subject,
            format!("several spec states: {}", specs.join(", ")),
        ));
    }
    if kind == ItemClass::Agent && specs.is_empty() {
        out.push(finding(RuleId::SpecStateMissing, subject, "no spec: label"));
    }
    if kind != ItemClass::Agent && !specs.is_empty() {
        out.push(finding(
            RuleId::SpecOnNonAgentItem,
            subject,
            format!("{} item carries {}", kind.as_str(), specs.join(", ")),
        ));
    }
    if issue.has_label("foreman: paused") && issue.sub_issues.is_empty() {
        out.push(finding(
            RuleId::PausedNotParent,
            subject,
            "foreman: paused has no effect without sub-issues",
        ));
    }
    let derived: Vec<&str> = issue
        .labels
        .iter()
        .filter(|l| {
            let lower = l.to_ascii_lowercase();
            DERIVED_STATE_LABELS.contains(&lower.as_str())
        })
        .map(String::as_str)
        .collect();
    if !derived.is_empty() {
        out.push(finding(
            RuleId::LabelDerivedState,
            subject,
            format!("label(s) encode derived state: {}", derived.join(", ")),
        ));
    }
    out
}

fn body_section_rules(issue: &Issue, subject: &str, kind: ItemClass) -> Vec<Finding> {
    let required: &[&str] = match kind {
        ItemClass::Epic | ItemClass::Container => &["Goal"],
        ItemClass::Human => &["Goal", "Done when"],
        ItemClass::Agent => &["Goal", "Done when", "Out of scope", "Choices made"],
    };
    let mut out = Vec::new();
    for name in required {
        if section(&issue.body, name).is_none() {
            out.push(finding(
                RuleId::SectionMissing,
                subject,
                format!("{} item lacks \"## {name}\"", kind.as_str()),
            ));
        }
    }
    if let Some(done_when) = section(&issue.body, "Done when")
        && task_list_items(&done_when.content) == 0
    {
        out.push(finding(
            RuleId::DoneWhenEmpty,
            subject,
            "\"## Done when\" has no task-list items",
        ));
    }
    out
}

fn foreman_block_rules(
    issue: &Issue,
    subject: &str,
    kind: ItemClass,
    config: Option<&ForemanConfig>,
    snapshot: &Snapshot,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut has_lane = false;

    match read_foreman_block(&issue.body) {
        ForemanBlockRead::Absent {
            section: AbsentSection::WithoutFence,
        } => {
            out.push(finding(
                RuleId::ForemanBlockInvalid,
                subject,
                "\"## Foreman\" has no yaml fence",
            ));
        }
        ForemanBlockRead::Absent {
            section: AbsentSection::Missing,
        } => {}
        ForemanBlockRead::Invalid { problem, .. } => {
            let msg = match problem {
                ForemanBlockProblem::Yaml { message } => format!("invalid YAML: {message}"),
                ForemanBlockProblem::Schema { message, .. } => message,
            };
            out.push(finding(RuleId::ForemanBlockInvalid, subject, msg));
        }
        ForemanBlockRead::Valid { block, .. } => {
            if let Some(design) = block.design {
                if config.and_then(|c| c.design.as_ref()).is_none() {
                    out.push(finding(
                        RuleId::DesignIssueWithoutConfig,
                        subject,
                        "design issue requires repository design configuration",
                    ));
                }
                if let Some(product) = snapshot
                    .issues
                    .iter()
                    .find(|item| item.number == design.product)
                {
                    let blocks_product = product
                        .blocked_by
                        .iter()
                        .any(|b| b.number == issue.number && is_local_blocker(b, &snapshot.repo));
                    if !blocks_product {
                        out.push(finding(
                            RuleId::DesignIssueUnblocking,
                            subject,
                            format!(
                                "product issue #{} does not list this design issue as a native blocker",
                                design.product
                            ),
                        ));
                    }
                }
            }
            if let Some(lane) = block.lane {
                has_lane = true;
                lane_rules(&lane, issue, config, subject, &mut out);
            }
        }
    }

    let block_invalid = out.iter().any(|f| f.rule == RuleId::ForemanBlockInvalid);
    if kind == ItemClass::Agent && issue.has_label("spec: ready") && !has_lane && !block_invalid {
        out.push(finding(
            RuleId::LaneSpecMissing,
            subject,
            "spec: ready without a lane spec",
        ));
    }

    out
}

fn lane_rules(
    lane: &ForemanLane,
    issue: &Issue,
    config: Option<&ForemanConfig>,
    subject: &str,
    out: &mut Vec<Finding>,
) {
    if let Some(ref perf) = lane.performance {
        out.extend(performance::performance_findings(
            perf,
            config,
            issue.issue_type.as_deref(),
            subject,
        ));
    }
    if let Some(ref rs) = lane.run_surface
        && rs != "none"
        && !validate_run_surface_reference(rs)
    {
        out.push(finding(
            RuleId::RunSurfaceFreeText,
            subject,
            "run_surface must name a recipe check as <recipe-dir>#<check-id> (for example skills/verify-notes#create-note) or be none; free text is deprecated",
        ));
    }
    let known: HashSet<&str> = config
        .map(|c| c.serial_resources.iter().map(|r| r.name.as_str()).collect())
        .unwrap_or_default();
    let unknown: Vec<&str> = lane
        .resources
        .as_deref()
        .unwrap_or(&[])
        .iter()
        .filter(|r| !known.contains(r.as_str()))
        .map(String::as_str)
        .collect();
    if !unknown.is_empty() {
        out.push(finding(
            RuleId::ForemanBlockInvalid,
            subject,
            format!("unknown resource(s): {}", unknown.join(", ")),
        ));
    }
}

fn decision_rules(issue: &Issue, subject: &str) -> Vec<Finding> {
    let mut out = Vec::new();
    for amendment in amendments(&issue.body) {
        if !has_amendment_evidence(&amendment) {
            let label = amendment
                .unit
                .heading
                .as_deref()
                .unwrap_or_else(|| amendment.unit.text.split('\n').next().unwrap_or(""));
            out.push(finding(
                RuleId::DoneWhenAmendmentUnauthorized,
                subject,
                format!("{label}: {}", amendment.item),
            ));
        }
    }

    let record = parse_decisions(&issue.body);
    let open = record
        .questions
        .iter()
        .any(|q| q.state == QuestionState::Open);

    add_decision_problems(&record, subject, &mut out);

    let gated = issue.has_label("needs: decision");
    if open && !gated {
        let details: Vec<String> = record
            .questions
            .iter()
            .filter(|q| q.state == QuestionState::Open)
            .map(|q| {
                let id_part =
                    q.id.as_deref()
                        .map(|id| format!(" {id}"))
                        .unwrap_or_default();
                let owner = q.owner.map(|o| o.as_str()).unwrap_or("founder");
                format!(
                    "{subject}{id_part} ({owner}): {}; missing {}",
                    q.heading, q.missing
                )
            })
            .collect();
        out.push(finding(
            RuleId::DecisionUngated,
            subject,
            format!("{}; without needs: decision", details.join("; ")),
        ));
    }
    if !open
        && gated
        && !record
            .questions
            .iter()
            .any(|q| q.state == QuestionState::Ambiguous)
    {
        out.push(finding(
            RuleId::DecisionGateUnexplained,
            subject,
            "needs: decision without an open question",
        ));
    }
    if !record.malformed.is_empty() {
        let joined = record
            .malformed
            .iter()
            .map(|h| format!("\"{h}\""))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(finding(RuleId::DecisionHeadingFormat, subject, joined));
    }

    out
}

fn add_decision_problems(record: &DecisionRecord, subject: &str, out: &mut Vec<Finding>) {
    for (prob_rule, rule_id) in [
        (
            DecisionProblemRule::DecisionIdDuplicate,
            RuleId::DecisionIdDuplicate,
        ),
        (
            DecisionProblemRule::DecisionLinkInvalid,
            RuleId::DecisionLinkInvalid,
        ),
        (
            DecisionProblemRule::DecisionOwnerMismatch,
            RuleId::DecisionOwnerMismatch,
        ),
        (
            DecisionProblemRule::DecisionUnidentified,
            RuleId::DecisionUnidentified,
        ),
    ] {
        let messages: Vec<&str> = record
            .problems
            .iter()
            .filter(|p| p.rule == prob_rule)
            .map(|p| p.message.as_str())
            .collect();
        if !messages.is_empty() {
            out.push(finding(rule_id, subject, messages.join("; ")));
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VisitState {
    Visiting,
    Done,
}

fn dependency_cycles(issues: &[Issue], repo: &str) -> Vec<Finding> {
    let mut search = DependencyCycles {
        open: issues.iter().map(|issue| (issue.number, issue)).collect(),
        repo,
        seen: HashSet::new(),
        state: HashMap::new(),
        stack: Vec::new(),
        findings: Vec::new(),
    };
    for issue in issues {
        if !search.state.contains_key(&issue.number) {
            search.visit(issue.number);
        }
    }
    search.findings
}

struct DependencyCycles<'a> {
    open: HashMap<u64, &'a Issue>,
    repo: &'a str,
    seen: HashSet<Vec<u64>>,
    state: HashMap<u64, VisitState>,
    stack: Vec<u64>,
    findings: Vec<Finding>,
}

impl DependencyCycles<'_> {
    fn visit(&mut self, number: u64) {
        self.state.insert(number, VisitState::Visiting);
        self.stack.push(number);
        if let Some(&issue) = self.open.get(&number) {
            for blocker in &issue.blocked_by {
                if blocker.state != IssueState::Open
                    || !is_local_blocker(blocker, self.repo)
                    || !self.open.contains_key(&blocker.number)
                {
                    continue;
                }
                match self.state.get(&blocker.number) {
                    Some(VisitState::Visiting) => self.record_cycle(blocker.number),
                    None => self.visit(blocker.number),
                    Some(VisitState::Done) => {}
                }
            }
        }
        self.stack.pop();
        self.state.insert(number, VisitState::Done);
    }

    fn record_cycle(&mut self, number: u64) {
        let Some(pos) = self.stack.iter().position(|&n| n == number) else {
            return;
        };
        let cycle = &self.stack[pos..];
        let mut key = cycle.to_vec();
        key.sort_unstable();
        let Some(&start) = key.first() else { return };
        if self.seen.insert(key) {
            let chain = cycle
                .iter()
                .chain(std::iter::once(&number))
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(" → ");
            self.findings.push(finding(
                RuleId::DependencyCycle,
                format!("#{start}"),
                format!("blocked-by cycle: {chain}"),
            ));
        }
    }
}

fn subject_key(subject: &str) -> (u8, u64) {
    if subject == "repo" {
        return (0, 0);
    }
    if let Some(rest) = subject.strip_prefix("PR #")
        && let Ok(n) = rest.parse::<u64>()
    {
        return (2, n);
    }
    if let Some(rest) = subject.strip_prefix('#')
        && let Ok(n) = rest.parse::<u64>()
    {
        return (1, n);
    }
    (3, 0)
}

fn sort_findings(findings: &mut [Finding]) {
    findings.sort_by(|a, b| {
        subject_key(&a.subject)
            .cmp(&subject_key(&b.subject))
            .then_with(|| a.rule.as_str().cmp(b.rule.as_str()))
    });
}

#[cfg(test)]
mod tests {
    use foreman_protocol::HarnessKind;

    use super::*;
    use crate::config::RESERVED_PROVIDER_IDS;
    use crate::snapshot::parse_fixture_yaml;

    #[test]
    fn parsed_fallback_providers_follow_the_schema_rules() {
        let snapshot = parse_fixture_yaml(include_str!(
            "../../../../contract/fixtures/valid-implementer-fallback-providers.yml"
        ))
        .unwrap()
        .snapshot;
        let config = parse_config(snapshot.config.as_deref().unwrap()).unwrap();
        let accepted = [
            ("opencode", HarnessKind::Claude),
            ("0-gateway", HarnessKind::Claude),
            ("openrouter", HarnessKind::Codex),
            ("openrouter", HarnessKind::Agy),
        ];
        let refused = ["", "-gateway", "OpenCode", "open_code"]
            .iter()
            .chain(RESERVED_PROVIDER_IDS)
            .map(|&provider| (provider, HarnessKind::Claude))
            .chain([
                ("opencode", HarnessKind::Codex),
                ("opencode", HarnessKind::Agy),
            ]);
        let cases = accepted.map(|case| (case, true)).into_iter();
        for ((provider, harness), valid) in cases.chain(refused.map(|case| (case, false))) {
            let text = format!(
                "contract: 2\nareas: [app]\nmerge:\n  required_checks: [check]\nimplementer:\n  fallbacks:\n    - {{ name: route, provider: {provider:?}, harness: {harness}, model: vendor/model }}\n"
            );
            assert_eq!(parse_config(&text).is_ok(), valid, "{provider} {harness}");

            let mut config = config.clone();
            let fallback = &mut config.implementer.fallbacks.as_mut().unwrap()[0];
            fallback.provider = provider.to_owned();
            fallback.harness = harness;
            let report = lint_snapshot_with_config(&snapshot, false, Ok(Some(config)));
            let rules: Vec<_> = report.findings.iter().map(|f| f.rule).collect();
            let expected: &[RuleId] = if valid { &[] } else { &[RuleId::ConfigInvalid] };
            assert_eq!(rules, expected, "{provider} {harness}");
        }
    }
}
