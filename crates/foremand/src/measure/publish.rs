use super::inputs::require_finite_number;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use foreman_contract::sha256::canonical_json_digest;
use foreman_protocol::{
    MeasureConclusionKind, MeasureObligationDecision, MeasurePerformanceDecision,
    MeasurePublicationView, MeasureVerdictKind,
};
use foreman_store::MeasureDecisionRecord;
use serde_json::{Value, json};

fn conclusion_for_verdict(v: MeasureVerdictKind) -> MeasureConclusionKind {
    match v {
        MeasureVerdictKind::Failed => MeasureConclusionKind::Failure,
        MeasureVerdictKind::Blocked | MeasureVerdictKind::Inconclusive => {
            MeasureConclusionKind::ActionRequired
        }
        MeasureVerdictKind::Passed | MeasureVerdictKind::Staged | MeasureVerdictKind::None => {
            MeasureConclusionKind::Success
        }
    }
}

pub(super) fn performance_summary(
    decision: &MeasurePerformanceDecision,
    json_line: &str,
) -> String {
    let mut lines = vec![format!("Performance decision: {json_line}")];
    for issue in &decision.issues {
        for ob in &issue.obligations {
            let verdict_label = if ob.verdict == MeasureVerdictKind::Staged {
                "released with a measurement owed"
            } else {
                ob.verdict.as_str()
            };
            let grant = ob
                .staging_grant
                .as_ref()
                .map(|g| format!(" (grant {} revision {})", g.id, g.revision))
                .unwrap_or_default();
            let reasons = if ob.reasons.is_empty() {
                String::new()
            } else {
                format!(" ({})", ob.reasons.join(", "))
            };
            lines.push(format!(
                "#{} {}: {verdict_label}{grant}{reasons}",
                issue.number, ob.id
            ));
        }
    }
    lines.join("\n")
}

pub(super) async fn publish_performance_check_run(
    core: &DaemonCore,
    decision: &MeasurePerformanceDecision,
) -> ForemandResult<MeasurePublicationView> {
    let github = GitHubGateway::for_repo(core, &decision.repo)?;
    let conclusion = conclusion_for_verdict(decision.verdict);
    let decision_val = decision_json(decision)?;
    let encoded = decision_val.to_string();
    let decision_digest = canonical_json_digest(&decision_val);
    let external_id = format!(
        "foreman-performance:v1:{}:{}:{decision_digest}",
        decision.pr, decision.head
    );
    let title = if decision.verdict == MeasureVerdictKind::Staged {
        "released with a measurement owed".to_owned()
    } else {
        format!("Performance evidence: {}", decision.verdict.as_str())
    };
    let summary = performance_summary(decision, &encoded);

    let existing_runs = github.commit_check_runs(&decision.head).await?;
    let existing_id = existing_runs.iter().find_map(|run| {
        let name_ok = run.name.as_deref() == Some("Performance evidence");
        let ext_ok = run.external_id.as_deref() == Some(external_id.as_str());
        let status_ok = run.status.as_deref() == Some("completed");
        let conc_ok = run.conclusion.as_deref() == Some(conclusion.as_str());
        let id = run.id.filter(|&n| n > 0)?;
        (name_ok && ext_ok && status_ok && conc_ok).then_some(id)
    });

    let check_run_id = if let Some(id) = existing_id {
        id
    } else {
        let resp = github
            .create_check_run(json!({
                "name": "Performance evidence",
                "head_sha": decision.head,
                "external_id": external_id,
                "status": "completed",
                "conclusion": conclusion.as_str(),
                "completed_at": decision.decided_at,
                "output": {
                    "title": title,
                    "summary": summary,
                }
            }))
            .await?;

        let id = resp.id.filter(|&id| id > 0).ok_or_else(|| {
            ForemandError::Plan("GitHub check-run creation returned empty or invalid id".into())
        })?;
        let status_ok = resp.status.as_deref() == Some("completed");
        let conc_ok = resp.conclusion.as_deref() == Some(conclusion.as_str());
        let ext_ok = resp.external_id.as_deref() == Some(external_id.as_str());
        if !(status_ok && conc_ok && ext_ok) {
            return Err(ForemandError::Plan(
                "GitHub check-run creation returned unexpected status, conclusion, or external_id"
                    .into(),
            ));
        }
        id
    };

    core.store
        .upsert_measure_decision(MeasureDecisionRecord {
            repo: decision.repo.clone(),
            pr: decision.pr,
            head_sha: decision.head.clone(),
            declaration_identity: decision.declaration_identity.clone(),
            verdict: decision.verdict,
            decision_digest,
            decision_json: encoded,
            check_run_id: Some(check_run_id),
            external_id: Some(external_id.clone()),
            conclusion: Some(conclusion),
            decided_at: core.clock.now_unix(),
        })
        .await?;

    Ok(MeasurePublicationView {
        check_run_id,
        external_id,
        conclusion,
    })
}

pub(super) fn decision_json(decision: &MeasurePerformanceDecision) -> ForemandResult<Value> {
    for obligation in decision.issues.iter().flat_map(|issue| &issue.obligations) {
        check_decision_numbers(obligation)?;
    }
    Ok(serde_json::to_value(decision)?)
}

pub(super) fn check_decision_numbers(obligation: &MeasureObligationDecision) -> ForemandResult<()> {
    for (field, value) in [
        (
            "budget.ceiling",
            obligation.budget.as_ref().map(|b| b.ceiling),
        ),
        ("observed.low", obligation.observed.as_ref().map(|o| o.low)),
        (
            "observed.high",
            obligation.observed.as_ref().and_then(|o| o.high),
        ),
        ("improvement", obligation.improvement),
    ] {
        if let Some(value) = value {
            require_finite_number(value, field)?;
        }
    }
    Ok(())
}
