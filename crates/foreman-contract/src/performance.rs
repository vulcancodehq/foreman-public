use chrono::DateTime;
use foreman_protocol::MeasureVerdictKind::{Blocked, Failed, Inconclusive, Passed, Staged};
use foreman_protocol::{
    MeasureDecisionBudget, MeasureGrantRevisionRef, MeasureObligationDecision,
    MeasureObservedStats, MeasureParameterSetRef, MeasureStage, MeasureVerdictKind,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::body::PerformanceObligation;
use crate::config::{PerformanceWorkload, WorkloadBudget};
use crate::sha256::{canonical_json_digest, sha256_hex};

pub struct JudgeInputs<'a> {
    pub obligation: &'a PerformanceObligation,
    pub workload: Option<&'a PerformanceWorkload>,
    pub budget: Option<&'a WorkloadBudget>,
    pub head: Option<&'a str>,
    pub declaration_identity: &'a str,
    pub spec_digest: &'a str,
    pub parameter_set: Option<&'a MeasureParameterSetRef>,
    pub workload_digest: Option<&'a str>,
    pub staging_grant: Option<MeasureGrantRevisionRef>,
}

pub struct JudgeTicket<'a> {
    pub id: &'a str,
    pub stage: MeasureStage,
    pub head: Option<&'a str>,
    pub workload: &'a str,
    pub input_class: &'a str,
    pub environment: &'a str,
    pub declaration_identity: &'a str,
    pub spec_digest: &'a str,
    pub parameter_set: &'a MeasureParameterSetRef,
    pub workload_digest: Option<&'a str>,
    pub budget: &'a WorkloadBudget,
    pub accepted_budget: Option<&'a WorkloadBudget>,
    pub samples: u64,
    pub window_days: u64,
    pub imported_observation: Option<JudgeObservation<'a>>,
}

pub struct JudgeObservation<'a> {
    pub workload: &'a str,
    pub input_class: &'a str,
    pub parameter_set_id: &'a str,
    pub parameter_set_version: u64,
    pub environment: &'a str,
    pub load: &'a str,
    pub attempts: &'a [ObservationAttempt],
    pub window: Option<&'a ObservationWindow>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationAttempt {
    pub n: u64,
    pub warmup: bool,
    pub outcome: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub elapsed_ms: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lower_bound_ms: Option<f64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ObservationWindow {
    pub from: String,
    pub to: String,
}

impl ObservationWindow {
    pub fn meets_minimum_days(&self, days: u64) -> bool {
        let (Ok(from), Ok(to)) = (
            DateTime::parse_from_rfc3339(&self.from),
            DateTime::parse_from_rfc3339(&self.to),
        ) else {
            return false;
        };
        to.timestamp().saturating_sub(from.timestamp()) >= (days as i64).saturating_mul(86_400)
    }
}

pub fn budgets_equal(a: &WorkloadBudget, b: &WorkloadBudget) -> bool {
    canonical_json_digest(&serde_json::to_value(a).unwrap_or(Value::Null))
        == canonical_json_digest(&serde_json::to_value(b).unwrap_or(Value::Null))
}

pub fn workload_digest(
    workload: &str,
    input_class: &str,
    declaration: &str,
    output: &str,
) -> String {
    let payload =
        format!("foreman-workload-v1\n{workload}\n{input_class}\n{declaration}\n{output}");
    sha256_hex(payload.replace("\r\n", "\n").as_bytes())
}

pub fn judge_performance(
    ticket: Option<JudgeTicket<'_>>,
    current: &JudgeInputs<'_>,
) -> MeasureObligationDecision {
    let confirming = ticket
        .as_ref()
        .is_some_and(|t| t.stage == MeasureStage::Confirm);
    let staged = !confirming && current.obligation.pre_arm == "staged";
    let ticket = ticket
        .as_ref()
        .filter(|t| !staged && (t.stage != MeasureStage::Candidate || t.head == current.head));
    let budget = if confirming {
        ticket.and_then(|t| t.accepted_budget)
    } else {
        ticket.map(|t| t.budget).or(current.budget)
    };
    let improvement = current.obligation.improvement.filter(|_| !confirming);
    let decision = MeasureObligationDecision {
        id: current.obligation.id.clone(),
        workload: current.obligation.workload.clone(),
        input_class: current.obligation.input_class.clone(),
        verdict: Blocked,
        reasons: Vec::new(),
        ticket: ticket.map(|t| t.id.to_owned()),
        workload_digest: ticket.and_then(|t| t.workload_digest.map(str::to_owned)),
        budget: budget.map(|b| MeasureDecisionBudget {
            statistic: b.statistic.clone(),
            ceiling: b.ceiling,
            unit: b.unit.clone(),
            samples: b.samples,
            warmup: b.warmup,
            load: b.load.clone(),
        }),
        parameter_set: ticket.map(|t| MeasureParameterSetRef {
            id: t.parameter_set.id.clone(),
            version: t.parameter_set.version,
            digest: None,
        }),
        staging_grant: current.staging_grant.clone(),
        observed: None,
        improvement: improvement.map(|imp| current.obligation.baseline.value / imp),
    };

    let Some(workload) = current.workload else {
        return finish(decision, Blocked, ["workload-unavailable"]);
    };
    let Some(budget) = budget.filter(|_| confirming || current.budget.is_some()) else {
        return finish(decision, Blocked, ["budget-unavailable"]);
    };
    if staged {
        return if current.staging_grant.is_some() {
            finish(decision, Staged, [])
        } else {
            finish(decision, Blocked, ["grant-revoked"])
        };
    }
    let Some(ticket) = ticket else {
        return finish(decision, Blocked, ["no-ticket"]);
    };
    judge_measurement(decision, ticket, current, workload, budget)
}

fn judge_measurement(
    mut decision: MeasureObligationDecision,
    ticket: &JudgeTicket<'_>,
    current: &JudgeInputs<'_>,
    workload: &PerformanceWorkload,
    budget: &WorkloadBudget,
) -> MeasureObligationDecision {
    let Some(observation) = &ticket.imported_observation else {
        return finish(decision, Blocked, ["no-ticket"]);
    };
    let samples: Vec<_> = observation.attempts.iter().filter(|a| !a.warmup).collect();
    if !samples.is_empty() && samples.iter().all(|a| a.outcome == "skipped") {
        return finish(decision, Blocked, ["environment-unavailable"]);
    }
    let reasons = changed_conditions(ticket, observation, current, workload, budget);
    if !reasons.is_empty() {
        return finish(decision, Inconclusive, reasons);
    }
    let Some(mut stats) = sample_stats_ms(&samples, ticket.samples as usize, &budget.statistic)
    else {
        return finish(decision, Inconclusive, ["cohort-incomplete"]);
    };
    let invalid_run = workload.invalid_run_policy.as_deref();
    if invalid_run.is_some_and(|p| !matches!(p, "inconclusive" | "failed")) {
        decision
            .reasons
            .push("invalid-run-policy-unrecognised".to_owned());
    }
    let complete = samples.len() as u64 == ticket.samples;
    let improvement = (ticket.stage != MeasureStage::Confirm).then_some(current.obligation);
    let (verdict, reason) = sample_verdict(&stats, complete, budget, invalid_run, improvement);
    let divisor = unit_divisor(budget);
    stats.low /= divisor;
    stats.high = stats.high.map(|high| high / divisor);
    decision.observed = Some(stats);
    finish(decision, verdict, reason)
}

fn finish(
    mut decision: MeasureObligationDecision,
    verdict: MeasureVerdictKind,
    reasons: impl IntoIterator<Item = &'static str>,
) -> MeasureObligationDecision {
    decision.verdict = verdict;
    decision
        .reasons
        .extend(reasons.into_iter().map(str::to_owned));
    decision
}

fn changed_conditions(
    ticket: &JudgeTicket<'_>,
    observation: &JudgeObservation<'_>,
    current: &JudgeInputs<'_>,
    workload: &PerformanceWorkload,
    budget: &WorkloadBudget,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    let mut report = |changed, reason| {
        if changed {
            reasons.push(reason);
        }
    };
    let confirming = ticket.stage == MeasureStage::Confirm;
    report(
        observation.environment != ticket.environment
            || (!confirming && ticket.environment != current.obligation.environment),
        "environment-changed",
    );
    let params_match = |id: &str, version| {
        id == ticket.parameter_set.id && version == ticket.parameter_set.version
    };
    if confirming {
        report(
            observation.workload != ticket.workload
                || observation.input_class != ticket.input_class,
            "cohort-mismatch",
        );
        report(
            !params_match(
                observation.parameter_set_id,
                observation.parameter_set_version,
            ),
            "parameter-set-changed",
        );
        report(
            !observation
                .window
                .is_some_and(|w| w.meets_minimum_days(ticket.window_days)),
            "window-too-short",
        );
    } else {
        report(
            !current
                .parameter_set
                .is_some_and(|p| params_match(&p.id, p.version)),
            "parameter-set-changed",
        );
        report(
            ticket.declaration_identity != current.declaration_identity,
            "declaration-changed",
        );
        report(
            current
                .budget
                .is_some_and(|b| !budgets_equal(ticket.budget, b)),
            "budget-changed",
        );
        report(
            ticket.spec_digest != current.spec_digest,
            "specification-changed",
        );
        if workload.capture.is_some() && current.workload_digest.is_none() {
            report(true, "reviewer-digest-unavailable");
        } else {
            report(
                ticket.workload_digest != current.workload_digest,
                "workload-digest-mismatch",
            );
        }
    }
    report(
        !matches!(budget.unit.as_str(), "ms" | "s"),
        "unit-unsupported",
    );
    if observation.load == "unknown" {
        report(true, "load-unknown");
    } else {
        report(observation.load != budget.load, "load-mismatch");
    }
    reasons
}

fn sample_stats_ms(
    samples: &[&ObservationAttempt],
    expected: usize,
    statistic: &str,
) -> Option<MeasureObservedStats> {
    if expected == 0 {
        return None;
    }
    let mut lows = Vec::with_capacity(expected);
    let mut highs = Vec::with_capacity(expected);
    let (mut ok, mut censored, mut invalid) = (0, 0, 0);
    for i in 0..expected {
        let (low, high) = match samples.get(i) {
            Some(att) if att.outcome == "ok" => {
                ok += 1;
                let elapsed = att.elapsed_ms.unwrap_or(0.0);
                (elapsed, elapsed)
            }
            Some(att) if att.outcome == "timeout" => {
                censored += 1;
                (att.lower_bound_ms.unwrap_or(0.0), f64::INFINITY)
            }
            _ => {
                invalid += 1;
                (0.0, f64::INFINITY)
            }
        };
        lows.push(low);
        highs.push(high);
    }
    let high = ranked_stat(&mut highs, statistic);
    Some(MeasureObservedStats {
        low: ranked_stat(&mut lows, statistic),
        high: high.is_finite().then_some(high),
        ok,
        censored,
        invalid,
    })
}

fn ranked_stat(values: &mut [f64], statistic: &str) -> f64 {
    values.sort_by(f64::total_cmp);
    let rank = match statistic {
        "max" => values.len(),
        "median" => ((values.len() as f64) * 0.5).ceil() as usize,
        _ => ((values.len() as f64) * 0.95).ceil() as usize,
    };
    values[rank.saturating_sub(1).min(values.len().saturating_sub(1))]
}

fn unit_divisor(budget: &WorkloadBudget) -> f64 {
    if budget.unit == "s" { 1000.0 } else { 1.0 }
}

fn sample_verdict(
    stats: &MeasureObservedStats,
    complete: bool,
    budget: &WorkloadBudget,
    invalid_run: Option<&str>,
    improvement: Option<&PerformanceObligation>,
) -> (MeasureVerdictKind, Option<&'static str>) {
    let divisor = unit_divisor(budget);
    let exceeds_ceiling = |value| decimal_product_exceeds(&[value], &[budget.ceiling, divisor]);
    let high = stats.high.unwrap_or(f64::INFINITY);
    let exact = improvement.is_some_and(|o| o.baseline.bound == "exact");
    let exceeds_improvement = |value| {
        improvement.is_some_and(|o| {
            o.improvement.is_some_and(|factor| {
                decimal_product_exceeds(&[value, factor], &[o.baseline.value, divisor])
            })
        })
    };
    match () {
        () if exceeds_ceiling(stats.low) => (Failed, Some("ceiling-exceeded")),
        () if exact && exceeds_improvement(stats.low) => (Failed, Some("improvement-unproven")),
        () if stats.invalid > 0 && invalid_run == Some("failed") => {
            (Failed, Some("invalid-attempts"))
        }
        () if stats.invalid > 0 => (Inconclusive, Some("invalid-attempts")),
        () if !complete => (Inconclusive, Some("cohort-incomplete")),
        () if exceeds_ceiling(high) => (Inconclusive, Some("statistic-undecided")),
        () if exceeds_improvement(stats.low) || exceeds_improvement(high) => {
            (Inconclusive, Some("improvement-unproven"))
        }
        () => (Passed, None),
    }
}

fn decimal_product_exceeds(left: &[f64], right: &[f64]) -> bool {
    if left.iter().any(|v| !v.is_finite()) {
        return true;
    }
    if right.iter().any(|v| !v.is_finite()) {
        return false;
    }
    let compare_scaled = || {
        let (ca, ea) = scaled_product(left)?;
        let (cb, eb) = scaled_product(right)?;
        let min_exp = ea.min(eb);
        let la = ca.checked_mul(10i128.checked_pow((ea - min_exp) as u32)?)?;
        let rb = cb.checked_mul(10i128.checked_pow((eb - min_exp) as u32)?)?;
        Some(la > rb)
    };
    compare_scaled().unwrap_or_else(|| left.iter().product::<f64>() > right.iter().product::<f64>())
}

fn scaled_product(values: &[f64]) -> Option<(i128, i32)> {
    let mut coeff: i128 = 1;
    let mut exp: i32 = 0;
    for &v in values {
        let s = format!("{v}");
        let (mant, pow) = match s.split_once(['e', 'E']) {
            Some((m, p)) => (m, p.parse::<i32>().ok()?),
            None => (s.as_str(), 0),
        };
        let frac_len = mant.split_once('.').map_or(0, |(_, f)| f.len() as i32);
        let digits = mant.replace('.', "");
        coeff = coeff.checked_mul(digits.parse::<i128>().ok()?)?;
        exp = exp.checked_add(pow)?.checked_sub(frac_len)?;
    }
    Some((coeff, exp))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn workload_digest_normalizes_crlf_and_matches_contract_formula() {
        let expected = sha256_hex(b"foreman-workload-v1\nquery\nsmall\ndecl\nout");
        assert_eq!(workload_digest("query", "small", "decl", "out"), expected);
        assert_eq!(
            workload_digest("query", "small", "decl", "a\r\nb"),
            workload_digest("query", "small", "decl", "a\nb")
        );
    }

    #[test]
    fn candidate_verdicts_at_and_above_the_decimal_threshold() {
        let workload = serde_json::from_value(json!({
            "id": "request", "boundary": "endpoint", "measure": [], "input_classes": ["small"],
            "budgets": {},
        }))
        .unwrap();
        let obligation = serde_json::from_value(json!({
            "id": "latency", "workload": "request", "input_class": "small", "purpose": "regression",
            "baseline": {"value": 0.3, "bound": "exact", "environment": "test", "at": "2026-04-12", "source": "run"},
            "environment": "test", "pre_arm": "measured", "improvement": 3.0,
        })).unwrap();
        let budget = serde_json::from_value(json!({
            "metric": "elapsed", "unit": "s", "statistic": "p95", "ceiling": 0.1,
            "samples": 1, "warmup": 0, "load": "idle",
        }))
        .unwrap();
        let parameter_set = MeasureParameterSetRef {
            id: "defaults".to_owned(),
            version: 1,
            digest: None,
        };
        let current = JudgeInputs {
            obligation: &obligation,
            workload: Some(&workload),
            budget: Some(&budget),
            head: Some("head"),
            declaration_identity: "declaration",
            spec_digest: "spec",
            parameter_set: Some(&parameter_set),
            workload_digest: None,
            staging_grant: None,
        };
        for (outcome, ms, verdict, reason) in [
            (Some("ok"), Some(100.0), Passed, None),
            (Some("ok"), Some(100.001), Failed, Some("ceiling-exceeded")),
            (
                Some("timeout"),
                Some(100.0),
                Inconclusive,
                Some("statistic-undecided"),
            ),
            (
                Some("skipped"),
                None,
                Blocked,
                Some("environment-unavailable"),
            ),
            (Some("ok"), None, Passed, None),
            (None, None, Inconclusive, Some("invalid-attempts")),
        ] {
            let attempts: Vec<_> = outcome
                .into_iter()
                .map(|outcome| ObservationAttempt {
                    n: 1,
                    warmup: false,
                    outcome: outcome.to_owned(),
                    elapsed_ms: ms.filter(|_| outcome == "ok"),
                    lower_bound_ms: ms.filter(|_| outcome == "timeout"),
                })
                .collect();
            let decision = judge_performance(
                Some(JudgeTicket {
                    id: "ticket",
                    stage: MeasureStage::Candidate,
                    head: current.head,
                    workload: "request",
                    input_class: "small",
                    environment: "test",
                    declaration_identity: current.declaration_identity,
                    spec_digest: current.spec_digest,
                    parameter_set: &parameter_set,
                    workload_digest: None,
                    budget: &budget,
                    accepted_budget: None,
                    samples: 1,
                    window_days: 0,
                    imported_observation: Some(JudgeObservation {
                        workload: "request",
                        input_class: "small",
                        parameter_set_id: &parameter_set.id,
                        parameter_set_version: 1,
                        environment: "test",
                        load: "idle",
                        attempts: &attempts,
                        window: None,
                    }),
                }),
                &current,
            );
            assert_eq!(decision.verdict, verdict, "{outcome:?}, {ms:?}");
            assert!(decision.reasons.iter().map(String::as_str).eq(reason));
        }

        let staged = PerformanceObligation {
            pre_arm: "staged".to_owned(),
            ..obligation.clone()
        };
        let mut current = JudgeInputs {
            obligation: &staged,
            ..current
        };
        assert_eq!(judge_performance(None, &current).reasons, ["grant-revoked"]);
        current.staging_grant = Some(MeasureGrantRevisionRef {
            id: "grant".to_owned(),
            revision: 1,
        });
        assert_eq!(judge_performance(None, &current).verdict, Staged);
        current.budget = None;
        assert_eq!(
            judge_performance(None, &current).reasons,
            ["budget-unavailable"]
        );
        current.workload = None;
        assert_eq!(
            judge_performance(None, &current).reasons,
            ["workload-unavailable"]
        );
    }
}
