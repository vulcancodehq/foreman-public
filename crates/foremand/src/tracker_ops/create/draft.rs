use std::collections::HashSet;

use foreman_protocol::{BlockerRef, FilingBasis, IncidentBinding, IssueLinkage, IssueWriteOp};

use crate::error::ForemandResult;
use crate::tracker_body::{is_incident_identity, validate_single_line, with_incident_marker};
use crate::tracker_ops::{invalid, require_pos};

const EXCLUDED_LABELS: [&str; 4] = [
    "spec: ready",
    "needs: approval",
    "foreman: hold",
    "foreman: paused",
];

#[derive(Default)]
pub(super) struct IssueDraft {
    pub title: String,
    pub issue_type: Option<String>,
    pub labels: Vec<String>,
    pub milestone: Option<String>,
    pub blocker: Option<BlockerRef>,
    pub prerequisite: Option<(u64, String)>,
    pub parent: Option<u64>,
    pub body: String,
    pub incident: Option<IncidentBinding>,
}

impl IssueDraft {
    pub(super) fn from_op(
        op: IssueWriteOp,
        vocab: &HashSet<String>,
        reasons: &mut Vec<String>,
    ) -> ForemandResult<Self> {
        let mut draft = match op {
            IssueWriteOp::Create {
                basis,
                title,
                issue_type,
                labels,
                milestone,
                linkage,
                parent,
                body,
                incident,
            } => {
                validate_managed(&issue_type, &labels, basis, incident.as_ref(), reasons);
                validate_labels(&labels, vocab, LabelPolicy::Managed, reasons);
                let mut draft = Self {
                    title,
                    issue_type: Some(issue_type),
                    labels,
                    milestone,
                    parent,
                    body,
                    incident,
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
        if draft.incident.is_some() {
            draft.body = with_incident_marker(&draft.body, draft.incident.as_ref());
        }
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

fn validate_managed(
    issue_type: &str,
    labels: &[String],
    basis: FilingBasis,
    incident: Option<&IncidentBinding>,
    reasons: &mut Vec<String>,
) {
    if !matches!(issue_type, "Task" | "Bug" | "Feature") {
        reasons.push("type must be Task, Bug or Feature".to_owned());
    }
    if labels.is_empty() {
        reasons.push("at least one label is required".to_owned());
    }
    if (basis == FilingBasis::Incident) != incident.is_some() {
        reasons.push(
            "incident basis requires --incident and --incident-key and vice versa".to_owned(),
        );
    }
    if let Some(inc) = incident
        && (!is_incident_identity(&inc.fingerprint)
            || !is_incident_identity(&inc.key)
            || issue_type != "Bug"
            || !labels.iter().any(|l| l == "priority: p0"))
    {
        reasons.push(
            "incident filing requires paired sha256 identities and a priority: p0 Bug".to_owned(),
        );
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
