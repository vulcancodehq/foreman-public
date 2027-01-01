//! Deterministic issue state derivation from a [`Snapshot`].
//! Never reads derived state back from labels.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};

use chrono::{DateTime, NaiveDate, NaiveTime, Utc};
pub use foreman_protocol::IssueDerivedState as DerivedState;
use serde::{Deserialize, Serialize};

use crate::body::{
    ForemanBlockRead, ForemanLane, compute_spec_hash, parse_holds, read_foreman_block,
    valid_foreman_block, verification_marker,
};
use crate::config::ForemanConfig;
use crate::glob::matches_glob;
use crate::lint::{ItemClass, LintReport, Severity, classify, lint_snapshot};
use crate::planner::symbols::{
    LocatedDeclaration, is_markdown, is_scannable, locate_declaration, locate_section,
    release_only_change,
};
use crate::snapshot::{
    BaseComparison, ComparisonStatus, Issue, IssueState as RawIssueState, Snapshot,
    open_blocker_names,
};

/// Design target declared in an issue's Foreman block (contract §6.2).
pub use crate::body::DesignRef as DesignTarget;

/// Derived state record for one open issue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DerivedIssueState {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub design: Option<DesignTarget>,
    pub number: u64,
    pub class: ItemClass,
    pub state: DerivedState,
    pub reasons: Vec<String>,
}

/// Continuation metadata when an open PR is awaiting retry after a usage limit or provider rejection.
#[derive(Debug, Clone, Default)]
pub struct UsageLimitContinuations {
    pub pr_by_issue: HashMap<u64, u64>,
    pub attempts: HashMap<u64, u64>,
    pub provider_rejected: HashSet<u64>,
}

/// Returns the valid lane spec from an issue's `## Foreman` block.
pub fn lane_spec(issue: &Issue) -> Option<ForemanLane> {
    valid_foreman_block(&issue.body)?.lane
}

/// Returns the `design.for` product issue number from `body` (even if another part of
/// the `## Foreman` block failed schema validation).
pub fn design_for(body: &str) -> Option<u64> {
    match read_foreman_block(body) {
        ForemanBlockRead::Valid { block, .. } => block.design.map(|d| d.product),
        ForemanBlockRead::Invalid { design, .. } => design,
        ForemanBlockRead::Absent { .. } => None,
    }
}

/// Computes freshness / staleness reasons for an issue with a valid lane spec.
pub fn stale_reasons(
    snapshot: &Snapshot,
    issue: &Issue,
    config: Option<&ForemanConfig>,
) -> Vec<String> {
    let Some(lane) = lane_spec(issue) else {
        return Vec::new();
    };
    let mut reasons = Vec::new();
    if lane
        .spec_hash
        .as_ref()
        .is_some_and(|expected| compute_spec_hash(&issue.body) != *expected)
    {
        reasons.push("stale: spec body changed since refinement".to_owned());
    }
    reasons.extend(stale_base_reasons(snapshot, &lane, config));
    reasons
}

/// Computes the Git-base staleness that a lane base refresh can clear.
pub fn stale_base_reasons(
    snapshot: &Snapshot,
    lane: &ForemanLane,
    config: Option<&ForemanConfig>,
) -> Vec<String> {
    let Some(comparison) = snapshot
        .base_comparisons
        .as_ref()
        .and_then(|map| map.get(&lane.base))
    else {
        return Vec::new();
    };
    let main_ref = snapshot
        .default_branch_sha
        .as_deref()
        .map(|s| &s[..s.len().min(7)])
        .unwrap_or(&snapshot.default_branch);
    let base_ref = &lane.base[..lane.base.len().min(7)];

    match comparison.status {
        ComparisonStatus::Unknown => return vec![format!("stale: base {base_ref} not found")],
        ComparisonStatus::Behind | ComparisonStatus::Diverged => {
            return vec![format!(
                "stale: base {base_ref} is not an ancestor of main {main_ref}"
            )];
        }
        ComparisonStatus::Identical => {
            if comparison.truncated {
                return vec![format!("stale: 300+ files changed in {main_ref}")];
            }
            return Vec::new();
        }
        ComparisonStatus::Ahead => {
            if comparison.truncated {
                return vec![format!("stale: 300+ files changed in {main_ref}")];
            }
        }
    }

    stale_file_reasons(lane, comparison, config, (base_ref, main_ref))
}

struct WatchedPaths<'a> {
    whole_paths: HashSet<&'a str>,
    symbols: BTreeMap<&'a str, BTreeSet<&'a str>>,
}

fn watched_paths<'a>(lane: &'a ForemanLane, config: Option<&ForemanConfig>) -> WatchedPaths<'a> {
    let entries = lane
        .touches
        .iter()
        .chain(lane.reads.as_deref().unwrap_or(&[]).iter())
        .map(String::as_str)
        .filter(|entry| !config.is_some_and(|cfg| cfg.is_soft_doc_touch(entry)));
    let mut whole_paths: HashSet<&str> = HashSet::new();
    let mut symbols: BTreeMap<&str, BTreeSet<&str>> = BTreeMap::new();
    for entry in entries {
        if let Some((path, sym)) = entry.split_once('#') {
            symbols.entry(path).or_default().insert(sym);
        } else {
            whole_paths.insert(entry);
        }
    }
    WatchedPaths {
        whole_paths,
        symbols,
    }
}

fn stale_file_reasons(
    lane: &ForemanLane,
    comparison: &BaseComparison,
    config: Option<&ForemanConfig>,
    (base_ref, main_ref): (&str, &str),
) -> Vec<String> {
    let WatchedPaths {
        whole_paths,
        symbols,
    } = watched_paths(lane, config);
    let needed: HashSet<String> = config
        .map(|cfg| {
            let fp = crate::planner::LaneFootprint {
                touches: lane.touches.clone(),
                reads: Vec::new(),
                resources: lane.resources.clone().unwrap_or_default(),
            };
            crate::planner::needed_resources(&fp, cfg)
                .into_iter()
                .collect()
        })
        .unwrap_or_default();

    let mut reasons = Vec::new();
    let mut seen_reasons = HashSet::new();
    let mut push_reason = |r: String| {
        if seen_reasons.insert(r.clone()) {
            reasons.push(r);
        }
    };

    for file in &comparison.files {
        let texts = comparison.texts.as_ref().and_then(|t| t.get(file));
        let watches_pkg_version = file == "package.json"
            && symbols
                .get(file.as_str())
                .is_some_and(|syms| syms.contains("version"));
        if !watches_pkg_version
            && release_only_change(
                file,
                texts.and_then(|t| t.base.as_deref()),
                texts.and_then(|t| t.main.as_deref()),
            )
        {
            continue;
        }
        if whole_paths.contains(file.as_str()) {
            push_reason(format!("stale: {file} changed in {main_ref}"));
        } else if let Some(syms) = symbols.get(file.as_str()) {
            symbol_staleness(
                file,
                syms,
                (
                    texts.and_then(|t| t.base.as_deref()),
                    texts.and_then(|t| t.main.as_deref()),
                ),
                (base_ref, main_ref),
                &mut push_reason,
            );
        }
        if let Some(cfg) = config {
            for resource in &cfg.serial_resources {
                if needed.contains(resource.name.as_str())
                    && resource.paths.iter().any(|glob| matches_glob(file, glob))
                {
                    push_reason(format!(
                        "stale: {file} changed in {main_ref} (resource {})",
                        resource.name
                    ));
                }
            }
        }
    }

    reasons
}

fn symbol_staleness(
    file: &str,
    syms: &BTreeSet<&str>,
    (base_txt, main_txt): (Option<&str>, Option<&str>),
    (base_ref, main_ref): (&str, &str),
    mut push_reason: impl FnMut(String),
) {
    match (base_txt, main_txt) {
        (Some(b), Some(m)) if is_scannable(file) || is_markdown(file) => {
            for sym in syms {
                let (old, current) = if is_markdown(file) {
                    (locate_section(b, sym), locate_section(m, sym))
                } else {
                    (locate_declaration(b, sym), locate_declaration(m, sym))
                };
                match (old, current) {
                    (LocatedDeclaration::Found(o), LocatedDeclaration::Found(c)) => {
                        if o != c {
                            push_reason(format!("stale: {file}#{sym} changed in {main_ref}"));
                        }
                    }
                    (LocatedDeclaration::Absent, LocatedDeclaration::Absent) => {}
                    (old_loc, cur_loc) => {
                        let sha = match (old_loc, cur_loc) {
                            (LocatedDeclaration::Unlocatable, _) => base_ref,
                            (_, LocatedDeclaration::Unlocatable) => main_ref,
                            (LocatedDeclaration::Absent, _) => base_ref,
                            _ => main_ref,
                        };
                        push_reason(format!("stale: {file}#{sym} cannot be located in {sha}"));
                    }
                }
            }
        }
        _ => push_reason(format!("stale: {file} changed in {main_ref}")),
    }
}

/// Derives canonical states for all non-control open issues in `snapshot`.
pub fn derive_states(
    snapshot: &Snapshot,
    override_config: Option<&str>,
    running: &HashSet<u64>,
    today: &str,
    continues: Option<&UsageLimitContinuations>,
) -> Vec<DerivedIssueState> {
    let report = lint_snapshot(snapshot, override_config);
    derive_states_from_lint(snapshot, &report, running, today, continues)
}

pub(super) fn derive_states_from_lint(
    snapshot: &Snapshot,
    report: &LintReport,
    running: &HashSet<u64>,
    today: &str,
    continues: Option<&UsageLimitContinuations>,
) -> Vec<DerivedIssueState> {
    let mut errors: HashMap<u64, BTreeSet<String>> = HashMap::new();
    for f in &report.findings {
        if f.severity != Severity::Error {
            continue;
        }
        if let Some(rest) = f.subject.strip_prefix('#')
            && let Ok(num) = rest.parse::<u64>()
        {
            errors
                .entry(num)
                .or_default()
                .insert(f.rule.as_str().to_owned());
        }
    }

    let state = StateDerivation {
        snapshot,
        config: report.config.as_ref(),
        running,
        today,
        continues,
        errors,
    };
    let exempt = state
        .config
        .map(|c| c.exempt_issues(&snapshot.issues))
        .unwrap_or_default();
    let mut out: Vec<_> = snapshot
        .issues
        .iter()
        .filter(|issue| !exempt.contains(&issue.number))
        .map(|issue| state.derive_issue(issue))
        .collect();
    out.sort_by_key(|s| s.number);
    out
}

struct StateDerivation<'a> {
    snapshot: &'a Snapshot,
    config: Option<&'a ForemanConfig>,
    running: &'a HashSet<u64>,
    today: &'a str,
    continues: Option<&'a UsageLimitContinuations>,
    errors: HashMap<u64, BTreeSet<String>>,
}

impl StateDerivation<'_> {
    fn derive_issue(&self, issue: &Issue) -> DerivedIssueState {
        let number = issue.number;
        let class = classify(issue);
        let design = design_for(&issue.body).map(|product| DesignTarget { product });
        let make = |state: DerivedState, reasons: Vec<String>| DerivedIssueState {
            design,
            number,
            class,
            state,
            reasons,
        };

        if let Some(own_errors) = self.errors.get(&number)
            && !own_errors.is_empty()
        {
            return make(DerivedState::Invalid, own_errors.iter().cloned().collect());
        }

        if let Some((state, reasons)) = early_issue_state(issue, class, self.today) {
            return make(state, reasons);
        }

        let mut prs: Vec<u64> = self
            .snapshot
            .pull_requests
            .iter()
            .filter(|pr| pr.closing_issues.contains(&number))
            .map(|pr| pr.number)
            .collect();
        prs.sort_unstable();
        let continuation = match prs.as_slice() {
            [pr] if !self.running.contains(&number) => self
                .continues
                .filter(|c| c.pr_by_issue.get(&number) == Some(pr))
                .map(|c| (*pr, c)),
            _ => None,
        };

        if !prs.is_empty() && continuation.is_none() {
            let plural = if prs.len() == 1 { "" } else { "s" };
            let list = prs
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            return make(
                DerivedState::InReview,
                vec![format!("open PR{plural} {list}")],
            );
        }

        if self.running.contains(&number) {
            return make(DerivedState::InProgress, vec!["running lane".to_owned()]);
        }

        let blockers = open_blocker_names(&issue.blocked_by, &self.snapshot.repo);
        if !blockers.is_empty() {
            return make(
                DerivedState::Blocked,
                vec![format!("blocked by {}", blockers.join(", "))],
            );
        }

        if let Some(reason) = open_hold_reason(self.snapshot, issue) {
            return make(DerivedState::Held, vec![reason]);
        }

        if issue.has_label("spec: draft") {
            return make(DerivedState::Refinable, vec!["spec: draft".to_owned()]);
        }

        let stale = stale_reasons(self.snapshot, issue, self.config);
        if !stale.is_empty() {
            return make(DerivedState::Refinable, stale);
        }

        let ready_reason = if let Some((pr, c)) = continuation {
            let kind = if c.provider_rejected.contains(&number) {
                "provider rejection"
            } else {
                "usage limit"
            };
            let attempt = c.attempts.get(&number).copied().unwrap_or(0);
            format!("continues PR #{pr} ({kind} on attempt {attempt})")
        } else {
            "spec: ready".to_owned()
        };
        make(DerivedState::Ready, vec![ready_reason])
    }
}

fn early_issue_state(
    issue: &Issue,
    class: ItemClass,
    today: &str,
) -> Option<(DerivedState, Vec<String>)> {
    if matches!(class, ItemClass::Epic | ItemClass::Container) {
        let mut open_children: Vec<u64> = issue
            .sub_issues
            .iter()
            .filter(|c| c.state == RawIssueState::Open)
            .map(|c| c.number)
            .collect();
        open_children.sort_unstable();
        let reasons = if class == ItemClass::Epic {
            vec!["Epic".to_owned()]
        } else {
            let list = open_children
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            vec![format!("open sub-issues: {list}")]
        };
        return Some((DerivedState::Container, reasons));
    }

    if class == ItemClass::Human {
        return Some((DerivedState::Human, vec!["needs: human".to_owned()]));
    }
    if verification_marker(&issue.body).is_some() {
        return Some((DerivedState::Held, vec!["verification issue".to_owned()]));
    }
    if issue.has_label("foreman: hold") {
        return Some((DerivedState::Held, vec!["foreman: hold".to_owned()]));
    }

    let mut gates = Vec::new();
    if issue.has_label("needs: decision") {
        gates.push("needs: decision".to_owned());
    }
    if let Some(date) = date_gate(issue, today) {
        gates.push(format!("not_before {date}"));
    }
    if !gates.is_empty() {
        return Some((DerivedState::Gated, gates));
    }
    None
}

fn date_gate(issue: &Issue, today: &str) -> Option<String> {
    valid_foreman_block(&issue.body)?
        .not_before
        .filter(|date| date.as_str() > today)
}

/// Returns the start of the next UTC date after `now` that opens an issue gated only by its
/// `not_before`, given the `states` derived from `snapshot`.
pub fn next_date_gate(
    snapshot: &Snapshot,
    states: &[DerivedIssueState],
    now: DateTime<Utc>,
) -> Option<DateTime<Utc>> {
    let today = now.format("%Y-%m-%d").to_string();
    let gated: HashSet<u64> = states
        .iter()
        .filter(|entry| entry.state == DerivedState::Gated)
        .map(|entry| entry.number)
        .collect();
    let date = snapshot
        .issues
        .iter()
        .filter(|issue| gated.contains(&issue.number) && !issue.has_label("needs: decision"))
        .filter_map(|issue| date_gate(issue, &today))
        .min()?;
    let date = NaiveDate::parse_from_str(&date, "%Y-%m-%d").ok()?;
    Some(date.and_time(NaiveTime::MIN).and_utc())
}

fn open_hold_reason(snapshot: &Snapshot, issue: &Issue) -> Option<String> {
    let mut holds: Vec<u64> = parse_holds(&issue.body)
        .into_iter()
        .filter(|h| snapshot.issues.iter().any(|i| i.number == h.until))
        .map(|h| h.until)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .collect();
    holds.sort_unstable();
    if !holds.is_empty() {
        let list = holds
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        return Some(format!("hold until {list}"));
    }
    None
}
