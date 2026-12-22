mod visual;

use visual::evaluate_qa_role;

use foreman_contract::gates::{
    GATE_CODE_REVIEW, GATE_VISUAL_QA, GateState, GateStatus, VerificationGate, all_gates_passed,
    blocking_gates,
};
use serde::{Deserialize, Serialize};

use crate::gate::{
    AppIdentities, GateConclusion, PairReviewCheckSummary, QaReviewSummary, VisualAttestation,
};
use crate::publish::ReviewFindingEntry;

/// Lifecycle state of an individual review role (`code` or `qa`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleState {
    NotRequired,
    Missing,
    Pending,
    Stale,
    Approved,
    ChangesRequested,
}

/// Machine-readable reason why a required role is not yet approved on `head_sha`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, strum::IntoStaticStr)]
#[serde(rename_all = "snake_case")]
#[strum(serialize_all = "snake_case")]
pub enum LackReason {
    CodeReview,
    ReviewerApproval,
    CheckRunsUnreadable,
    VisualClassification,
    QaDelegation,
    QaPing,
    QaReview,
    QaReceipt,
}

/// One unmet requirement blocking a role decision.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RoleLack {
    pub reason: LackReason,
    pub head_sha: String,
}

/// Code review role input facts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeRoleJobState {
    Missing,
    Running {
        head_sha: String,
        round: u32,
    },
    Finished {
        head_sha: String,
        round: u32,
        approved: bool,
        verdict: Option<String>,
        reviewer_approved_on_github: bool,
    },
    GitHubCheck(PairReviewCheckSummary),
}

/// Summary of the latest `Visual QA` gate check run on GitHub.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GateCheckSnapshot {
    pub head_sha: String,
    pub conclusion: GateConclusion,
    pub reasons: Vec<String>,
    pub author_app_id: u64,
}

/// Input to [`evaluate_qa_status`].
#[derive(Debug, Clone)]
pub struct QaStatusInput {
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub base_sha: String,
    pub code_job: CodeRoleJobState,
    pub app_identities: Option<AppIdentities>,
    pub ping_error: bool,
    pub checks_readable: bool,
    pub visual_qa_required_check: bool,
    pub attestation: Option<VisualAttestation>,
    pub gate_check: Option<GateCheckSnapshot>,
    pub qa_reviews: Vec<QaReviewSummary>,
}

/// Projected status for the `code` role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CodeRoleStatus {
    pub required: bool,
    pub state: RoleState,
    pub verdict: Option<String>,
    pub round: Option<u32>,
    pub head_sha: Option<String>,
    pub lacks: Vec<RoleLack>,
}

/// Projected status for the `qa` role.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaRoleStatus {
    pub required: bool,
    pub state: RoleState,
    pub verdict: Option<String>,
    pub round: Option<usize>,
    pub head_sha: Option<String>,
    pub findings: Vec<ReviewFindingEntry>,
    pub gate: Option<GateCheckSnapshot>,
    pub lacks: Vec<RoleLack>,
}

/// Review role kind in [`QaStatusProjection`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RoleKind {
    Code,
    Qa,
}

/// Role entry in [`QaStatusProjection::outstanding`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OutstandingRole {
    pub role: RoleKind,
    pub lacks: Vec<RoleLack>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "unavailable_reason", rename_all = "snake_case")]
enum QaStatusUnavailable {
    QaAppUnconfigured { checks_readable: bool },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QaStatusProjection {
    pub version: u32,
    pub repo: String,
    pub pr: u64,
    pub head_sha: String,
    pub decided: bool,
    #[serde(flatten)]
    unavailable: Option<QaStatusUnavailable>,
    pub code: CodeRoleStatus,
    pub qa: QaRoleStatus,
    pub outstanding: Vec<OutstandingRole>,
}

impl QaStatusProjection {
    /// Projects unreadable checks when the repository has no usable Visual QA App installation.
    pub fn for_unconfigured_app(mut input: QaStatusInput) -> Self {
        input.checks_readable = false;
        let mut projection = evaluate_qa_status(&input);
        projection.unavailable = Some(QaStatusUnavailable::QaAppUnconfigured {
            checks_readable: false,
        });
        projection
    }

    /// Returns the shared gate statuses for this head. Optional visual QA is a waived gate.
    pub fn verification_gates(&self) -> Vec<GateStatus> {
        vec![
            gate_status(
                "Pair review",
                self.code.state,
                &self.code.head_sha,
                &self.code.lacks,
            ),
            gate_status(
                "Visual QA",
                self.qa.state,
                &self.qa.head_sha,
                &self.qa.lacks,
            ),
        ]
    }
}

pub fn evaluate_qa_status(input: &QaStatusInput) -> QaStatusProjection {
    let qa = evaluate_qa_role(input);
    let code = evaluate_code_role(input, qa.required);
    let mut projection = QaStatusProjection {
        version: 1,
        repo: input.repo.clone(),
        pr: input.pr,
        head_sha: input.head_sha.clone(),
        decided: false,
        unavailable: None,
        code,
        qa,
        outstanding: Vec::new(),
    };
    let gates = projection.verification_gates();
    projection.decided = all_gates_passed(&gates);
    projection.outstanding = blocking_gates(&gates)
        .into_iter()
        .filter_map(|status| {
            let (role, lacks) = match status.gate.gate_id.as_str() {
                GATE_CODE_REVIEW => (RoleKind::Code, &projection.code.lacks),
                GATE_VISUAL_QA => (RoleKind::Qa, &projection.qa.lacks),
                _ => return None,
            };
            Some(OutstandingRole {
                role,
                lacks: lacks.clone(),
            })
        })
        .collect();

    projection
}

fn gate_status(
    check_name: &str,
    state: RoleState,
    head_sha: &Option<String>,
    lacks: &[RoleLack],
) -> GateStatus {
    let state = match state {
        RoleState::NotRequired => GateState::Waived,
        RoleState::Approved => GateState::Passed,
        RoleState::ChangesRequested => GateState::ChangesRequested,
        RoleState::Missing
            if lacks.iter().any(|lack| {
                matches!(
                    lack.reason,
                    LackReason::CheckRunsUnreadable | LackReason::QaDelegation | LackReason::QaPing
                )
            }) =>
        {
            GateState::Blocked
        }
        RoleState::Missing | RoleState::Pending | RoleState::Stale => GateState::Pending,
    };
    GateStatus {
        gate: VerificationGate::from_check_name(check_name),
        head_sha: head_sha.clone(),
        state,
        lacks: lacks
            .iter()
            .map(|lack| <&'static str>::from(lack.reason).to_owned())
            .collect(),
        artifacts_url: None,
    }
}

fn evaluate_code_role(input: &QaStatusInput, qa_required: bool) -> CodeRoleStatus {
    let (state, head_sha, round, verdict, lack) = match &input.code_job {
        CodeRoleJobState::Running { head_sha, round } => (
            if head_sha.eq_ignore_ascii_case(&input.head_sha) {
                RoleState::Pending
            } else {
                RoleState::Stale
            },
            Some(head_sha),
            Some(*round),
            None,
            Some(LackReason::CodeReview),
        ),
        CodeRoleJobState::Finished {
            head_sha,
            round,
            approved,
            verdict,
            reviewer_approved_on_github,
        } => {
            let (state, verdict, lack) = if !head_sha.eq_ignore_ascii_case(&input.head_sha) {
                (RoleState::Stale, None, Some(LackReason::CodeReview))
            } else if !approved {
                (
                    RoleState::ChangesRequested,
                    verdict.clone(),
                    Some(LackReason::CodeReview),
                )
            } else if qa_required && !reviewer_approved_on_github {
                (
                    RoleState::ChangesRequested,
                    verdict.clone(),
                    Some(LackReason::ReviewerApproval),
                )
            } else {
                (RoleState::Approved, verdict.clone(), None)
            };
            (state, Some(head_sha), Some(*round), verdict, lack)
        }
        CodeRoleJobState::GitHubCheck(check)
            if input.app_identities.is_some_and(|ids| {
                ids.validate().is_ok() && check.author_app_id == ids.reviewer_app_id
            }) =>
        {
            let (state, verdict) = code_check_verdict(check, &input.head_sha);
            (
                state,
                Some(&check.head_sha),
                None,
                verdict,
                (state != RoleState::Approved).then_some(LackReason::CodeReview),
            )
        }
        CodeRoleJobState::Missing | CodeRoleJobState::GitHubCheck(_) => (
            RoleState::Missing,
            None,
            None,
            None,
            Some(LackReason::CodeReview),
        ),
    };
    CodeRoleStatus {
        required: true,
        state,
        verdict,
        round,
        head_sha: head_sha.cloned(),
        lacks: lack
            .into_iter()
            .map(|reason| RoleLack {
                reason,
                head_sha: input.head_sha.clone(),
            })
            .collect(),
    }
}

fn code_check_verdict(check: &PairReviewCheckSummary, head: &str) -> (RoleState, Option<String>) {
    if !check.head_sha.eq_ignore_ascii_case(head) {
        (RoleState::Stale, None)
    } else if check.status != "completed" {
        (RoleState::Pending, None)
    } else if check.conclusion.as_deref() == Some("success") {
        (RoleState::Approved, Some("approved".to_owned()))
    } else {
        (RoleState::ChangesRequested, check.conclusion.clone())
    }
}
