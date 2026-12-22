use foreman_store::QaClassification;

use super::{LackReason, QaRoleStatus, QaStatusInput, RoleLack, RoleState};
use crate::gate::{GateConclusion, VisualAttestation, filter_live_qa_reviews};
use crate::publish::parse_qa_review_body;
use crate::vision::QaVerdict;

impl QaRoleStatus {
    fn set_lack(&mut self, reason: LackReason, state: RoleState, sha: String) {
        self.state = state;
        self.head_sha = Some(sha.clone());
        self.lacks = vec![RoleLack {
            reason,
            head_sha: sha,
        }];
    }
}

pub(super) fn evaluate_qa_role(input: &QaStatusInput) -> QaRoleStatus {
    let valid_ids = input.app_identities.filter(|ids| ids.validate().is_ok());
    let current_att = input.attestation.as_ref().filter(|att| {
        valid_ids.is_some_and(|ids| {
            att.matches_head(
                ids.foreman_app_id,
                input.pr,
                &input.head_sha,
                &input.base_sha,
            )
        })
    });

    let trusted_gate = input
        .gate_check
        .as_ref()
        .filter(|g| valid_ids.is_some_and(|ids| g.author_app_id == ids.qa_app_id));

    let required = !input.checks_readable
        || match current_att {
            Some(att) => att.classification != QaClassification::NonUi,
            None => input.visual_qa_required_check || input.attestation.is_some(),
        };

    let mut status = QaRoleStatus {
        required,
        state: if required {
            RoleState::Missing
        } else {
            RoleState::NotRequired
        },
        verdict: None,
        round: None,
        head_sha: None,
        findings: Vec::new(),
        gate: trusted_gate.cloned(),
        lacks: Vec::new(),
    };

    if !required {
        return status;
    }
    if !input.checks_readable {
        status.set_lack(
            LackReason::CheckRunsUnreadable,
            RoleState::Missing,
            input.head_sha.clone(),
        );
        return status;
    }

    let Some(ids) = valid_ids else {
        status.set_lack(
            if input.ping_error {
                LackReason::QaPing
            } else {
                LackReason::QaDelegation
            },
            RoleState::Missing,
            input.head_sha.clone(),
        );
        return status;
    };

    if current_att.is_some_and(|att| apply_trusted_gate(&mut status, input, att)) {
        return status;
    }

    let Some(att) = current_att else {
        let (state, sha) = match &input.attestation {
            Some(stale) => (RoleState::Stale, stale.head_sha.clone()),
            None => (RoleState::Missing, input.head_sha.clone()),
        };
        status.set_lack(LackReason::VisualClassification, state, sha);
        return status;
    };

    if att.classification == QaClassification::Unknown || att.obligations.is_empty() {
        status.set_lack(
            LackReason::VisualClassification,
            RoleState::Missing,
            input.head_sha.clone(),
        );
        return status;
    }

    attach_live_review(status, input, att, ids.qa_app_id)
}

fn apply_trusted_gate(
    status: &mut QaRoleStatus,
    input: &QaStatusInput,
    att: &VisualAttestation,
) -> bool {
    if let Some(gate) = &status.gate {
        if !gate.head_sha.eq_ignore_ascii_case(&input.head_sha) {
            status.set_lack(
                LackReason::QaReview,
                RoleState::Stale,
                gate.head_sha.clone(),
            );
            return true;
        }
        let delegated_or_overridden = (att.classification == QaClassification::Unknown
            && att.delegated)
            || att.has_valid_policy_override();
        if delegated_or_overridden && gate.conclusion == GateConclusion::Success {
            status.head_sha = Some(input.head_sha.clone());
            status.verdict = Some("delegated".to_owned());
            status.state = RoleState::Approved;
            return true;
        }
    }

    false
}

fn attach_live_review(
    mut status: QaRoleStatus,
    input: &QaStatusInput,
    att: &VisualAttestation,
    qa_app_id: u64,
) -> QaRoleStatus {
    let live = filter_live_qa_reviews(&input.qa_reviews, qa_app_id, &input.head_sha);
    let review = match live.as_slice() {
        [] => return attach_unreviewed_status(status, input, qa_app_id),
        [review] => *review,
        _ => {
            status.set_lack(
                LackReason::QaReceipt,
                RoleState::Pending,
                input.head_sha.clone(),
            );
            return status;
        }
    };
    let parsed = parse_qa_review_body(
        &review.body,
        &input.repo,
        input.pr,
        &input.head_sha,
        &review.state,
    )
    .filter(|parsed| {
        att.obligations
            .iter()
            .all(|ob| parsed.rounds.iter().any(|round| round.review_id == *ob))
    });
    let Some(parsed) = parsed else {
        status.set_lack(
            LackReason::QaReceipt,
            RoleState::Pending,
            input.head_sha.clone(),
        );
        return status;
    };

    let failed = status.gate.as_ref().is_some_and(|gate| {
        gate.head_sha.eq_ignore_ascii_case(&input.head_sha)
            && matches!(
                gate.conclusion,
                GateConclusion::Failure | GateConclusion::ActionRequired
            )
    });
    status.head_sha = Some(input.head_sha.clone());
    status.verdict = Some(parsed.verdict.as_str().to_owned());
    status.round = Some(parsed.rounds.len());
    status.findings = parsed.findings;
    if parsed.verdict == QaVerdict::Passed && review.state == "APPROVED" && !failed {
        status.state = RoleState::Approved;
    } else {
        status.set_lack(
            LackReason::QaReview,
            RoleState::ChangesRequested,
            input.head_sha.clone(),
        );
    }
    status
}

fn attach_unreviewed_status(
    mut status: QaRoleStatus,
    input: &QaStatusInput,
    qa_app_id: u64,
) -> QaRoleStatus {
    let stale_review = input
        .qa_reviews
        .iter()
        .filter(|r| {
            r.author_app_id == qa_app_id
                && r.state != "DISMISSED"
                && r.state != "PENDING"
                && !r.body.starts_with("Superseded by ")
        })
        .max_by_key(|r| r.id);

    match stale_review {
        Some(r) if !r.commit_id.eq_ignore_ascii_case(&input.head_sha) => {
            status.set_lack(LackReason::QaReview, RoleState::Stale, r.commit_id.clone());
        }
        Some(_) => {
            status.set_lack(
                LackReason::QaReceipt,
                RoleState::Pending,
                input.head_sha.clone(),
            );
        }
        None => {
            status.set_lack(
                LackReason::QaReview,
                RoleState::Pending,
                input.head_sha.clone(),
            );
        }
    }

    status
}
