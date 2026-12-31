use std::collections::HashSet;

use foreman_contract::body::{closure_remediation_carrier, closure_remediation_marker};
use foreman_protocol::observability::{ClosureGapKind, LeakedStage};
use foreman_protocol::{BlockerRef, FilingBasis, IssueLinkage, IssueWriteOp};

use crate::error::ForemandResult;
use crate::tracker_body::validate_single_line;
use crate::tracker_ops::{invalid, require_pos};

const EXCLUDED_LABELS: [&str; 4] = [
    "spec: ready",
    "needs: approval",
    "foreman: hold",
    "foreman: paused",
];

/// The closure review that a follow-up issue belongs to, and what let the gap through.
#[derive(Debug, Clone, Copy)]
pub(in crate::tracker_ops) struct ClosureAttribution {
    pub source_issue: u64,
    pub gap_kind: ClosureGapKind,
    pub leaked_stage: LeakedStage,
}

/// Pairs the attribution flags with the `source_issue`, which only `required_flag` supplies.
pub(in crate::tracker_ops) fn closure_attribution(
    flags: (Option<ClosureGapKind>, Option<LeakedStage>),
    source_issue: Option<u64>,
    required_flag: &str,
    reasons: &mut Vec<String>,
) -> Option<ClosureAttribution> {
    let (gap_kind, leaked_stage) = match flags {
        (None, None) => return None,
        (Some(gap_kind), Some(leaked_stage)) => (gap_kind, leaked_stage),
        _ => {
            reasons.push("--gap-kind and --leaked-stage must be supplied together".to_owned());
            return None;
        }
    };
    let Some(source_issue) = source_issue else {
        reasons.push(format!(
            "--gap-kind and --leaked-stage require {required_flag}"
        ));
        return None;
    };
    Some(ClosureAttribution {
        source_issue,
        gap_kind,
        leaked_stage,
    })
}

#[derive(Default)]
pub(super) struct IssueDraft {
    pub title: String,
    pub issue_type: Option<String>,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub blocker: Option<BlockerRef>,
    pub prerequisite: Option<(u64, String)>,
    pub parent: Option<u64>,
    pub remediation: Option<(u64, FilingBasis)>,
    pub body: String,
}

impl IssueDraft {
    pub(super) fn from_op(
        op: IssueWriteOp,
        vocab: &HashSet<String>,
        reasons: &mut Vec<String>,
    ) -> ForemandResult<Self> {
        let draft = match op {
            IssueWriteOp::Create {
                basis,
                title,
                issue_type,
                labels,
                milestone,
                linkage,
                parent,
                remediation_for,
                body,
                ..
            } => {
                let body = stamp_remediation(body, remediation_for, reasons)?;
                validate_managed(&issue_type, &labels, reasons);
                validate_labels(&labels, vocab, LabelPolicy::Managed, reasons);
                let mut draft = Self {
                    title,
                    issue_type: Some(issue_type),
                    labels,
                    milestone,
                    parent,
                    remediation: remediation_for.map(|carrier| (carrier, basis)),
                    body,
                    ..Self::default()
                };
                draft.set_linkage(linkage, basis)?;
                draft
            }
            IssueWriteOp::CreateEpic {
                basis,
                title,
                labels,
                milestone,
                body,
            } => {
                validate_epic(basis, &labels, vocab, reasons);
                Self {
                    title,
                    issue_type: Some("Epic".to_owned()),
                    labels,
                    milestone,
                    body,
                    ..Self::default()
                }
            }
            IssueWriteOp::CreateUnmanaged {
                title,
                issue_type,
                labels,
                milestone,
                blocked_by,
                parent,
                body,
                ..
            } => {
                if let Some(t) = &issue_type
                    && t.eq_ignore_ascii_case("epic")
                {
                    reasons.push(format!("type is not available: {t}"));
                }
                validate_labels(&labels, vocab, LabelPolicy::Unmanaged, reasons);
                Self {
                    title,
                    issue_type,
                    labels,
                    milestone,
                    blocker: blocked_by,
                    parent,
                    body,
                    ..Self::default()
                }
            }
            _ => unreachable!(),
        };
        draft.validate_fields(reasons)?;
        Ok(draft)
    }

    fn set_linkage(&mut self, linkage: IssueLinkage, basis: FilingBasis) -> ForemandResult<()> {
        match linkage {
            IssueLinkage::None => {}
            IssueLinkage::BlockedBy { blocker } => self.blocker = Some(blocker),
            IssueLinkage::PrerequisiteOf { issue, reason } => {
                if issue == 0 || basis != FilingBasis::Blocking {
                    return Err(invalid(
                        "--prerequisite-of requires --basis blocking and a positive issue",
                    ));
                }
                validate_single_line(&reason, "--reason").map_err(invalid)?;
                self.prerequisite = Some((issue, reason));
            }
        }
        Ok(())
    }

    fn validate_fields(&self, reasons: &mut Vec<String>) -> ForemandResult<()> {
        if self.title.trim().is_empty() {
            reasons.push("title must not be empty".to_owned());
        }
        if self
            .milestone
            .as_deref()
            .is_some_and(|m| m.trim().is_empty())
        {
            reasons.push("milestone must not be empty".to_owned());
        }
        if self.body.trim().is_empty() {
            reasons.push("body must not be empty".to_owned());
        }
        if let Some(parent) = self.parent {
            require_pos(parent, "parent issue")?;
        }
        Ok(())
    }
}

fn stamp_remediation(
    mut body: String,
    carrier: Option<u64>,
    reasons: &mut Vec<String>,
) -> ForemandResult<String> {
    require_pos(carrier.unwrap_or(1), "remediation carrier")?;
    if body.trim().is_empty() {
        return Ok(body);
    }
    if let Some(carrier) = carrier.filter(|_| closure_remediation_carrier(&body) != carrier) {
        body = format!("{}\n\n{body}", closure_remediation_marker(carrier));
    }
    if closure_remediation_carrier(&body) != carrier {
        reasons.push("body marker does not match --remediation-for".to_owned());
    }
    Ok(body)
}

fn validate_epic(
    basis: FilingBasis,
    labels: &[String],
    vocab: &HashSet<String>,
    reasons: &mut Vec<String>,
) {
    if basis != FilingBasis::FounderRequest {
        reasons.push("Epic creation requires --basis founder-request".to_owned());
    }
    if labels.is_empty() {
        reasons.push("at least one label is required".to_owned());
    }
    validate_labels(labels, vocab, LabelPolicy::Epic, reasons);
}

fn validate_managed(issue_type: &str, labels: &[String], reasons: &mut Vec<String>) {
    if !matches!(issue_type, "Task" | "Bug" | "Feature") {
        reasons.push("type must be Task, Bug or Feature".to_owned());
    }
    if labels.is_empty() {
        reasons.push("at least one label is required".to_owned());
    }
}

#[derive(Clone, Copy)]
enum LabelPolicy {
    Managed,
    Epic,
    Unmanaged,
}

fn validate_labels(
    labels: &[String],
    vocab: &HashSet<String>,
    policy: LabelPolicy,
    reasons: &mut Vec<String>,
) {
    for label in labels {
        let in_vocabulary = vocab.contains(label) && !EXCLUDED_LABELS.contains(&label.as_str());
        let lower = label.to_ascii_lowercase();
        let reserved = lower.starts_with("spec:")
            || lower.starts_with("needs:")
            || lower.starts_with("foreman:");
        let allowed = match policy {
            LabelPolicy::Managed => in_vocabulary,
            LabelPolicy::Epic => in_vocabulary && !reserved,
            LabelPolicy::Unmanaged => !reserved,
        };
        if !allowed {
            reasons.push(format!("label is not allowed: {label}"));
        }
    }
}
