use crate::error::ForemandResult;
use crate::tracker_body::is_lowercase_slug;
use foreman_contract::body::{outside_fences, verification_marker};
use foreman_contract::config::WorkloadBudget;
use foreman_store::format_rfc3339_utc;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct VerificationRoot {
    pub(super) id: String,
    pub(super) workload: String,
    pub(super) input_class: String,
    pub(super) environment: String,
    pub(super) budget: WorkloadBudget,
    pub(super) activation: String,
    pub(super) source: String,
    pub(super) window_days: u64,
    pub(super) owner: String,
    pub(super) on_fail: ConfirmationPolicy,
    #[serde(default)]
    pub(super) gates: Vec<u64>,
}

pub(super) fn parse_verification_roots(body: &str) -> Vec<VerificationRoot> {
    let mut roots: Vec<VerificationRoot> = Vec::new();
    let mut seen_ids = HashSet::new();
    for line in outside_fences(body).lines() {
        let Some(rest) = line.strip_prefix("Root: ") else {
            continue;
        };
        let Ok(root) = serde_json::from_str::<VerificationRoot>(rest) else {
            return Vec::new();
        };
        if !is_lowercase_slug(&root.id)
            || !is_lowercase_slug(&root.workload)
            || !is_lowercase_slug(&root.input_class)
            || !matches!(root.budget.statistic.as_str(), "max" | "median" | "p95")
            || !root.budget.ceiling.is_finite()
            || root.budget.ceiling <= 0.0
            || root.budget.samples == 0
            || root.window_days == 0
            || root.owner.trim().is_empty()
            || root.activation.trim().is_empty()
            || root.source.trim().is_empty()
            || root.environment.trim().is_empty()
            || root.gates.contains(&0)
            || !seen_ids.insert(root.id.clone())
        {
            return Vec::new();
        }
        roots.push(root);
    }
    roots
}

pub(super) fn render_verification_body(
    source: u64,
    pr: u64,
    merge_commit: &str,
    merged_unix: i64,
    roots: &[VerificationRoot],
) -> ForemandResult<String> {
    let mut dated: Vec<(String, &VerificationRoot)> = roots
        .iter()
        .map(|r| {
            let due_unix =
                merged_unix.saturating_add((r.window_days as i64).saturating_mul(86_400));
            let due = format_rfc3339_utc(due_unix)
                .get(..10)
                .unwrap_or("1970-01-01")
                .to_owned();
            (due, r)
        })
        .collect();
    dated.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.id.cmp(&b.1.id)));

    let mut lines = vec![
        "## Goal".to_owned(),
        format!("Confirm the accepted performance budgets for #{source} after PR #{pr}."),
        String::new(),
        "## Done when".to_owned(),
    ];
    for r in roots {
        lines.push(format!("- [ ] Confirmation passes for {}.", r.id));
    }
    lines.push(String::new());
    lines.push("## Out of scope".to_owned());
    lines.push("Automatic activation, reverts, redeploys and scheduled checks.".to_owned());
    lines.push(String::new());
    lines.push("## Choices made".to_owned());
    lines.push(format!(
        "<!-- foreman-verification: issue={source} pr={pr} -->"
    ));
    lines.push(format!("Merge: {merge_commit}"));
    if let Some((first_due, first_root)) = dated.first() {
        lines.push(format!("Owner: {}", first_root.owner));
        lines.push(format!("Due: {first_due}"));
    }
    for (due, r) in &dated {
        let root_json = serde_json::to_string(r)?;
        lines.push(format!("Root: {root_json}"));
        lines.push(format!(
            "- {}: {}/{}; {} <= {} {}; samples {}, warmup {}, load {}; activation {}; source {}; window {} days; owner {}; due {}; on_fail {}.",
            r.id,
            r.workload,
            r.input_class,
            r.budget.statistic,
            r.budget.ceiling,
            r.budget.unit,
            r.budget.samples,
            r.budget.warmup,
            r.budget.load,
            r.activation,
            r.source,
            r.window_days,
            r.owner,
            due,
            r.on_fail.as_str(),
        ));
    }
    lines.push(String::new());
    Ok(lines.join("\n"))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub(super) enum ConfirmationPolicy {
    FixForward,
    Revert,
}

impl ConfirmationPolicy {
    pub(super) fn parse(text: &str) -> Option<Self> {
        match text {
            "fix-forward" => Some(Self::FixForward),
            "revert" => Some(Self::Revert),
            _ => None,
        }
    }

    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::FixForward => "fix-forward",
            Self::Revert => "revert",
        }
    }
}

pub(super) fn verification_root(
    body: &str,
    source: u64,
    pr: u64,
    id: &str,
) -> Option<VerificationRoot> {
    let marker = verification_marker(body)?;
    if marker.source != source || marker.pr != pr {
        return None;
    }
    parse_verification_roots(body)
        .into_iter()
        .find(|root| root.id == id)
}
