//! Performance contract lint rules.

use std::collections::{HashMap, HashSet};

use crate::body::PerformanceObligation;
use crate::config::ForemanConfig;
use crate::lint::{Finding, RuleId, finding};

/// Staging grant reasons accepted for `pre_arm: staged` obligations.
pub const STAGING_REASONS: [&str; 2] = ["absent-on-target", "production-only-boundary"];

/// Evaluates repository-level `performance` configuration rules.
pub fn performance_config_findings(config: Option<&ForemanConfig>) -> Vec<Finding> {
    let mut out = Vec::new();
    let Some(perf) = config.and_then(|c| c.performance.as_ref()) else {
        return out;
    };
    let mut ids = HashSet::new();
    for workload in &perf.workloads {
        if !ids.insert(workload.id.as_str()) {
            out.push(finding(
                RuleId::PerformanceWorkload,
                "repo",
                format!("duplicate workload {}", workload.id),
            ));
        }
        for input in workload.budgets.keys() {
            if !workload.input_classes.iter().any(|c| c == input) {
                out.push(finding(
                    RuleId::PerformanceWorkload,
                    "repo",
                    format!("{}: budget for undeclared input class {input}", workload.id),
                ));
            }
        }
    }
    out
}

/// Evaluates issue-level `lane.performance` obligations.
pub fn performance_findings(
    obligations: &[PerformanceObligation],
    config: Option<&ForemanConfig>,
    issue_type: Option<&str>,
    subject: &str,
) -> Vec<Finding> {
    let mut out = Vec::new();
    let mut add = |rule: RuleId, message: String| {
        out.push(finding(rule, subject, message));
    };

    let mut by_id: HashMap<&str, &PerformanceObligation> = HashMap::new();
    for obligation in obligations {
        if by_id.contains_key(obligation.id.as_str()) {
            add(
                RuleId::PerformanceGraph,
                format!("duplicate obligation {}", obligation.id),
            );
        }
        by_id.insert(obligation.id.as_str(), obligation);
    }

    let production: &[String] = config
        .map(|c| c.verification.production_environments.as_slice())
        .unwrap_or(&[]);
    let is_bug = issue_type.is_some_and(|t| t.eq_ignore_ascii_case("bug"));
    if is_bug && !obligations.iter().any(|item| item.purpose == "regression") {
        add(
            RuleId::PerformanceBugRegression,
            "Bug needs a regression obligation".to_owned(),
        );
    }

    for item in obligations {
        check_support_chain(item, &by_id, &mut add);
        check_obligation(item, config, production, is_bug, &mut add);
    }
    out
}

fn check_support_chain<'a>(
    item: &'a PerformanceObligation,
    by_id: &HashMap<&str, &'a PerformanceObligation>,
    mut add: impl FnMut(RuleId, String),
) {
    let mut visited: HashSet<&str> = HashSet::new();
    let mut next: Option<&PerformanceObligation> = Some(item);
    while let Some(cur) = next
        && let Some(ref supports) = cur.supports
    {
        if !visited.insert(cur.id.as_str()) {
            add(
                RuleId::PerformanceGraph,
                format!("{} does not reach a root", item.id),
            );
            break;
        }
        match by_id.get(supports.as_str()) {
            Some(&target) => next = Some(target),
            None => {
                add(
                    RuleId::PerformanceGraph,
                    format!("{}: unknown support {supports}", item.id),
                );
                break;
            }
        }
    }
}

fn check_obligation(
    item: &PerformanceObligation,
    config: Option<&ForemanConfig>,
    production: &[String],
    is_bug: bool,
    mut add: impl FnMut(RuleId, String),
) {
    let workload = config
        .and_then(|c| c.performance.as_ref())
        .and_then(|p| p.workloads.iter().find(|w| w.id == item.workload));
    let threshold = item.budget.or_else(|| {
        workload
            .and_then(|w| w.budgets.get(&item.input_class))
            .map(|b| b.ceiling)
    });

    match workload {
        None => add(
            RuleId::PerformanceWorkload,
            format!("{}: undeclared workload {}", item.id, item.workload),
        ),
        Some(w) if !w.input_classes.iter().any(|c| c == &item.input_class) => add(
            RuleId::PerformanceWorkload,
            format!("{}: undeclared input class {}", item.id, item.input_class),
        ),
        Some(_) if threshold.is_none() => add(
            RuleId::PerformanceWorkload,
            format!("{}: no budget for {}", item.id, item.input_class),
        ),
        Some(_) => {}
    }

    check_environment(item, production, &mut add);

    if is_bug
        && item.supports.is_none()
        && item.purpose == "regression"
        && item.baseline.bound == "exact"
        && let Some(limit) = threshold
        && item.baseline.value <= limit
    {
        add(
            RuleId::PerformanceBugRegression,
            format!("{}: baseline already meets budget {limit}", item.id),
        );
    }
}

fn check_environment(
    item: &PerformanceObligation,
    production: &[String],
    mut add: impl FnMut(RuleId, String),
) {
    let grant_re = static_regex!(r"^[a-z0-9]+(?:-[a-z0-9]+)*$");
    let in_production = production.iter().any(|env| env == &item.environment);
    if item.environment != "isolated" && !in_production {
        add(
            RuleId::PerformanceEnvironment,
            format!("{}: undeclared environment {}", item.id, item.environment),
        );
    }

    if item.supports.is_none() && in_production {
        let confirm_ok = item.confirm.as_ref().is_some_and(|c| {
            c.activation.as_deref().is_some_and(|s| !s.is_empty())
                && c.source.as_deref().is_some_and(|s| !s.is_empty())
                && c.window_days.is_some_and(|d| d > 0)
                && c.owner.as_deref().is_some_and(|s| !s.is_empty())
                && c.on_fail.as_deref().is_some_and(|s| !s.is_empty())
        });
        if !confirm_ok {
            add(
                RuleId::PerformanceConfirmation,
                format!(
                    "{}: production root needs activation, source, window_days, owner and on_fail",
                    item.id
                ),
            );
        }
    }

    if item.pre_arm == "staged" {
        let reason_ok = item
            .staged
            .as_ref()
            .and_then(|s| s.reason.as_deref())
            .is_some_and(|r| STAGING_REASONS.contains(&r));
        let grant_ok = item
            .staged
            .as_ref()
            .and_then(|s| s.grant.as_deref())
            .is_some_and(|g| grant_re.is_match(g));
        if !reason_ok || !grant_ok {
            add(
                RuleId::PerformanceStaged,
                format!(
                    "{}: staging needs a valid reason and grant reference",
                    item.id
                ),
            );
        }
    } else if item.staged.is_some() {
        add(
            RuleId::PerformanceStaged,
            format!("{}: measured obligation cannot declare staged", item.id),
        );
    }
}
