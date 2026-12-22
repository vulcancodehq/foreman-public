//! Human-readable `lint`, `plan`, and `state` output.

use std::collections::BTreeMap;

use crate::lint::{LintReport, Severity};
use crate::planner::state::{DerivedIssueState, DerivedState};
use crate::planner::{Plan, PlanItem, ReadyItem, RunningItem, stop::RecoveryEligibility};
use crate::snapshot::Snapshot;

/// Formats a [`LintReport`] for human terminal output.
pub fn format_lint(snapshot: &Snapshot, report: &LintReport) -> String {
    let errors = report
        .findings
        .iter()
        .filter(|f| f.severity == Severity::Error)
        .count();
    let warnings = report.findings.len() - errors;
    let config_note = if report.config.is_some() {
        ""
    } else {
        " (issue rules ran without one)"
    };
    let mut out = vec![
        format!(
            "foreman lint {} @ {} ({})",
            snapshot.repo, snapshot.default_branch, snapshot.fetched_at
        ),
        format!("config: {}{config_note}", report.config_source.as_str()),
        format!(
            "{} open issues, {} open PRs",
            snapshot.issues.len(),
            snapshot.pull_requests.len()
        ),
        String::new(),
    ];

    let mut current_subject = "";
    for f in &report.findings {
        if f.subject != current_subject {
            current_subject = &f.subject;
            let issue_title = current_subject
                .strip_prefix('#')
                .and_then(|s| s.parse::<u64>().ok())
                .and_then(|num| snapshot.issues.iter().find(|i| i.number == num))
                .map(|i| i.title.as_str());
            match issue_title {
                Some(title) => out.push(format!("{current_subject}  {title}")),
                None => out.push(current_subject.to_owned()),
            }
        }
        let sev = match f.severity {
            Severity::Error => "error  ",
            Severity::Warning => "warning",
        };
        out.push(format!("  {sev}  {:<26} {}", f.rule.as_str(), f.message));
    }

    let mut by_rule: BTreeMap<&str, usize> = BTreeMap::new();
    for f in &report.findings {
        *by_rule.entry(f.rule.as_str()).or_insert(0) += 1;
    }
    let mut counts: Vec<(&str, usize)> = by_rule.into_iter().collect();
    counts.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(b.0)));

    out.push(String::new());
    out.push("by rule:".to_owned());
    for (rule, count) in counts {
        out.push(format!("  {count:>4}  {rule}"));
    }
    out.push(String::new());
    out.push(format!("{errors} error(s), {warnings} warning(s)"));
    out.join("\n")
}

/// Formats derived issue states for human terminal output.
pub fn format_state(snapshot: &Snapshot, today: &str, issues: &[DerivedIssueState]) -> String {
    let mut out = vec![format!("foreman state {} ({today})", snapshot.repo)];
    for &state in DerivedState::ALL {
        let group: Vec<&DerivedIssueState> = issues.iter().filter(|i| i.state == state).collect();
        if group.is_empty() {
            continue;
        }
        out.push(String::new());
        out.push(format!("{}:", state.as_str()));
        for issue in group {
            let title = snapshot
                .issues
                .iter()
                .find(|i| i.number == issue.number)
                .map(|i| i.title.as_str())
                .unwrap_or("");
            let design_note = issue
                .design
                .map(|d| format!(" (design for #{})", d.product))
                .unwrap_or_default();
            out.push(format!(
                "  #{}  {title}{design_note} — {}",
                issue.number,
                issue.reasons.join("; ")
            ));
        }
    }
    out.join("\n")
}

/// Formats a [`Plan`] for human terminal output.
pub fn format_plan(plan: &Plan) -> String {
    let occupied = plan.running.iter().filter(|r| r.issue.is_some()).count();
    let free = plan.max_parallel.saturating_sub(occupied);
    let slot_word = if free == 1 { "slot" } else { "slots" };
    let paused_suffix = if plan.paused { " (paused)" } else { "" };
    let mut out = vec![format!(
        "foreman plan {} ({}) — {free} free {slot_word}{paused_suffix}",
        plan.repo, plan.today
    )];

    if plan.recovery.stopped {
        out.push(format_recovery(&plan.recovery));
    }

    add_section(
        &mut out,
        "running:",
        plan.running.iter().map(format_running),
    );
    add_item_section(&mut out, "paused goals:", &plan.goal_pauses);
    add_section(
        &mut out,
        "batch:",
        plan.batch.iter().map(|num| format!("  #{num}")),
    );
    add_section(
        &mut out,
        "ready:",
        plan.ready.iter().enumerate().map(format_ready),
    );
    add_item_section(&mut out, "refinable:", &plan.refinable);

    add_section(
        &mut out,
        "refine ahead:",
        plan.refine_ahead_candidates.iter().map(|item| {
            let blockers = item
                .blockers
                .iter()
                .map(|n| format!("#{n}"))
                .collect::<Vec<_>>()
                .join(", ");
            format!("  #{}  {} (after {blockers})", item.number, item.title)
        }),
    );

    if !plan.refinement.candidates.is_empty() {
        out.push(String::new());
        let candidates = plan
            .refinement
            .candidates
            .iter()
            .map(|n| format!("#{n}"))
            .collect::<Vec<_>>()
            .join(", ");
        out.push(format!(
            "refinement: {} for {candidates}",
            plan.refinement.count
        ));
    }

    add_section(
        &mut out,
        "paused refinable:",
        plan.paused_refinable.iter().map(|item| {
            format!(
                "  #{}  {} — {}",
                item.number,
                item.title,
                item.reasons.join("; ")
            )
        }),
    );
    add_item_section(&mut out, "human:", &plan.human);

    out.join("\n")
}

fn add_section(out: &mut Vec<String>, heading: &str, mut lines: impl Iterator<Item = String>) {
    if let Some(first) = lines.next() {
        out.push(String::new());
        out.push(heading.to_owned());
        out.push(first);
        out.extend(lines);
    }
}

fn add_item_section(out: &mut Vec<String>, heading: &str, items: &[PlanItem]) {
    add_section(
        out,
        heading,
        items
            .iter()
            .map(|item| format!("  #{}  {}", item.number, item.title)),
    );
}

fn format_running(item: &RunningItem) -> String {
    let issue_part = item.issue.map(|n| format!("#{n}")).unwrap_or_default();
    let pr_part = match (item.issue, item.pr) {
        (_, None) => String::new(),
        (None, Some(pr)) => format!("PR #{pr}"),
        (Some(_), Some(pr)) => format!(" — PR #{pr}"),
    };
    let design_part = item
        .design
        .map(|d| format!(" (design for #{})", d.product))
        .unwrap_or_default();
    format!("  {issue_part}{pr_part}{design_part}")
}

fn format_ready((idx, item): (usize, &ReadyItem)) -> String {
    let design_part = item
        .design
        .map(|d| format!(" (design for #{})", d.product))
        .unwrap_or_default();
    let status_part = if item.admitted {
        " — admitted".to_owned()
    } else {
        format!(" — {}", item.reasons.join("; "))
    };
    format!(
        "  {}. #{}  {}{design_part}{status_part}",
        idx + 1,
        item.number,
        item.title
    )
}

fn format_recovery(recovery: &RecoveryEligibility) -> String {
    let stops = display_inclusion_list(
        recovery
            .stops
            .iter()
            .map(|issue| format!("#{}", issue.number)),
    );
    let incidents = display_inclusion_list(recovery.incidents.iter().map(|incident| {
        let short = &incident.commit[..incident.commit.len().min(7)];
        format!("{} {short}", incident.kind.as_str())
    }));
    let eligible = display_inclusion_list(
        recovery
            .eligible
            .iter()
            .map(|item| format!("#{}", item.issue)),
    );
    let details: String = recovery
        .incidents
        .iter()
        .map(|inc| {
            let short = &inc.commit[..inc.commit.len().min(7)];
            let issue_part = match inc.issue {
                Some(n) => format!("#{n}"),
                None => "unfiled".to_owned(),
            };
            let awaiting_part = match &inc.awaiting {
                Some(a) => {
                    let a_short = &a.commit[..a.commit.len().min(7)];
                    format!(" {} {a_short}", a.status.as_str())
                }
                None => String::new(),
            };
            format!("; incident {short} {issue_part}{awaiting_part}")
        })
        .collect();
    let unassoc = if recovery.associated {
        ""
    } else {
        "; unassociated"
    };
    format!("recovery: stops {stops}; incidents {incidents}; eligible {eligible}{details}{unassoc}")
}

fn display_inclusion_list(items: impl Iterator<Item = String>) -> String {
    let items = items.collect::<Vec<_>>();
    if items.is_empty() {
        "none".to_owned()
    } else {
        items.join(", ")
    }
}
