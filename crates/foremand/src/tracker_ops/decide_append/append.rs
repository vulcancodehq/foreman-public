use foreman_contract::body::extract_rfc_paths;
use foreman_contract::goal_review_counts;
use foreman_protocol::observability::ClosureSourceKind;
use foreman_protocol::{
    AppendQuestionTarget, AuthorityAction, AuthorityBasis, AuthorityDecisionKind, DecisionAuthor,
    IssueRelationKind, IssueWriteAction, IssueWriteBodyStep, IssueWriteGateStep, IssueWriteOp,
    IssueWriteResult, IssueWriteSteps, QuestionOwner, TrackerAuthorityView,
};
use foreman_store::IssueRecord;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::plan_remove_label_op;
use crate::tracker_body::{
    AppendInput, PlannedBody, body_revision, is_question_id, plan_append_decision,
    plan_append_question, plan_migrate_question, remaining_questions,
};
use crate::tracker_ops::close::record_closure_review;
use crate::tracker_ops::{
    EDIT_GATES, check_rev_format, eval_authority, has_label, invalid, is_open,
    load_issue_for_write, new_iw_result, require_pos, review_scope_change, today_utc,
    validate_gate_removal,
    write_tx::{IssuePatch, IssueWriteTx, LabelWrite},
};

enum AppendKind {
    Decision {
        by: DecisionAuthor,
        summary: Option<String>,
    },
    Question {
        target: AppendQuestionTarget,
    },
}

impl AppendKind {
    fn plan(&self, body: &str, input: AppendInput<'_>) -> Result<PlannedBody, String> {
        match self {
            Self::Decision { by, summary } => {
                plan_append_decision(body, input, *by, summary.as_deref())
            }
            Self::Question { target } => {
                let owner = match target {
                    AppendQuestionTarget::Founder { .. } => QuestionOwner::Founder,
                    AppendQuestionTarget::Coordinator => QuestionOwner::Coordinator,
                    AppendQuestionTarget::Investigation => QuestionOwner::Investigation,
                };
                plan_append_question(
                    body,
                    input,
                    owner,
                    self.parking_action().map(AuthorityAction::as_str),
                )
            }
        }
    }

    fn parking_action(&self) -> Option<AuthorityAction> {
        match self {
            Self::Question {
                target:
                    AppendQuestionTarget::Founder {
                        basis: AuthorityBasis::Action { action },
                    },
            } => Some(*action),
            _ => None,
        }
    }
}

struct GateChange {
    add: Option<String>,
    remove: Option<String>,
    requires_decision_label: bool,
}

impl GateChange {
    fn plan(&self, rec: &IssueRecord, remaining: &[String]) -> Result<IssueWriteGateStep, String> {
        if let Some(label) = &self.add
            && !EDIT_GATES.contains(&label.as_str())
        {
            return Err(format!("label is not allowed: {label}"));
        }
        if let Some(label) = &self.remove {
            validate_gate_removal(label, remaining)?;
        }

        let has_gate = has_label(&rec.labels, "needs: decision");
        let adds_gate = self.add.as_deref() == Some("needs: decision");
        if self.requires_decision_label && !remaining.is_empty() && !has_gate && !adds_gate {
            return Err("open question requires --add-label 'needs: decision'".to_owned());
        }
        if self.remove.as_deref() == Some("needs: decision") {
            Ok(if has_gate || adds_gate {
                IssueWriteGateStep::Removed
            } else {
                IssueWriteGateStep::Absent
            })
        } else if self.add.is_some() {
            Ok(IssueWriteGateStep::Added)
        } else {
            Ok(IssueWriteGateStep::Kept)
        }
    }
}

pub(in crate::tracker_ops) async fn handle_issue_append(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    op: IssueWriteOp,
) -> ForemandResult<IssueWriteResult> {
    let (issue, text, expect_revision, add, remove, kind) = match op {
        IssueWriteOp::AppendDecision {
            issue,
            by,
            summary,
            body,
            expect_revision,
            add_label,
            remove_label,
        } => (
            issue,
            body,
            expect_revision,
            add_label,
            remove_label,
            AppendKind::Decision { by, summary },
        ),
        IssueWriteOp::AppendQuestion {
            issue,
            target,
            body,
            expect_revision,
            add_label,
            remove_label,
        } => (
            issue,
            body,
            expect_revision,
            add_label,
            remove_label,
            AppendKind::Question { target },
        ),
        _ => unreachable!(),
    };
    require_pos(issue, "issue number")?;
    let expect_rev = check_rev_format(expect_revision.as_deref())?;
    let (mut rec, _) = load_issue_for_write(core, repo, issue, dry_run).await?;
    let mut res = initial_result(&rec, dry_run);
    if !is_open(&rec.state) && (add.is_some() || remove.is_some()) {
        res.reasons.push("issue is closed".to_owned());
        return Ok(res);
    }

    let planned = match kind.plan(
        &rec.body,
        AppendInput {
            repo,
            issue,
            text: &text,
            today: &today_utc(core),
        },
    ) {
        Ok(plan) => plan,
        Err(reason) => {
            res.reasons.push(reason);
            return Ok(res);
        }
    };
    if !planned.present {
        check_revision(expect_rev, &res)?;
        if let Some(action) = kind.parking_action() {
            check_parking(core, action, &mut res).await?;
        }
    }
    if res.reasons.is_empty() {
        review_scope_change(core, &rec, &planned.body, &mut res).await?;
    }
    if res.reasons.is_empty() {
        let changes = GateChange {
            add,
            remove,
            requires_decision_label: matches!(kind, AppendKind::Question { .. }),
        };
        apply_guarded_body_gate(core, &mut rec, planned, changes, &mut res).await?;
    }
    if res.action == IssueWriteAction::Appended && !dry_run {
        record_goal_review(core, &rec, res.heading.as_deref()).await;
    }
    Ok(res)
}

async fn record_goal_review(core: &DaemonCore, rec: &IssueRecord, heading: Option<&str>) {
    let today = today_utc(core);
    let recorded = heading.and_then(|text| goal_review_counts(rec.number, &rec.body, text, &today));
    let Some((covered, counts)) = recorded else {
        return;
    };
    let has_rfc = !extract_rfc_paths(&rec.body).is_empty()
        || parent_epic_cites_rfc(core, rec)
            .await
            .unwrap_or_else(|error| {
                tracing::warn!(issue = rec.number, %error, "could not read the parent Epic");
                false
            });
    let source = (ClosureSourceKind::Goal, covered, has_rfc);
    record_closure_review(core, rec, source, counts).await;
}

async fn parent_epic_cites_rfc(core: &DaemonCore, rec: &IssueRecord) -> ForemandResult<bool> {
    let relations = core
        .store
        .list_issue_relations(&rec.repo, Some(IssueRelationKind::SubIssue))
        .await?;
    let Some(link) = relations
        .iter()
        .find(|rel| rel.child_or_blocker == rec.number)
    else {
        return Ok(false);
    };
    let parent = core
        .store
        .get_issue(&rec.repo, link.parent_or_blocked)
        .await?;
    Ok(parent.is_some_and(|parent| {
        let epic = parent.issue_type.as_deref();
        epic.is_some_and(|kind| kind.eq_ignore_ascii_case("epic"))
            && !extract_rfc_paths(&parent.body).is_empty()
    }))
}

async fn check_parking(
    core: &DaemonCore,
    action: AuthorityAction,
    res: &mut IssueWriteResult,
) -> ForemandResult<()> {
    let auth = eval_authority(core, &res.repo, action, res.issue, None).await?;
    if auth.decision == AuthorityDecisionKind::Allow {
        let id = auth.grant_id.as_deref().unwrap_or("grant");
        res.reasons.push(format!(
            "covered by {id} revision {}; use decide --action {} instead",
            auth.policy_revision,
            action.as_str(),
        ));
    }
    res.authority = Some(TrackerAuthorityView::Delegated { check: auth });
    Ok(())
}

pub(in crate::tracker_ops) async fn handle_issue_migrate(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    op: IssueWriteOp,
) -> ForemandResult<IssueWriteResult> {
    let IssueWriteOp::MigrateQuestion {
        issue,
        heading,
        question,
        owner,
        expect_revision,
        add_label,
        remove_label,
    } = op
    else {
        unreachable!()
    };
    require_pos(issue, "issue number")?;
    if !is_question_id(&question) {
        return Err(invalid("question must match Q<n>"));
    }
    let expect_rev = check_rev_format(expect_revision.as_deref())?;
    let (mut rec, _) = load_issue_for_write(core, repo, issue, dry_run).await?;
    let mut res = initial_result(&rec, dry_run);
    if !is_open(&rec.state) {
        res.reasons.push("issue is closed".to_owned());
        return Ok(res);
    }
    check_revision(expect_rev, &res)?;
    match plan_migrate_question(&rec.body, &heading, &question, owner) {
        Ok(plan) => {
            let changes = GateChange {
                add: add_label,
                remove: remove_label,
                requires_decision_label: false,
            };
            apply_guarded_body_gate(core, &mut rec, plan, changes, &mut res).await?;
        }
        Err(reason) => res.reasons.push(reason),
    }
    Ok(res)
}

fn initial_result(rec: &IssueRecord, dry_run: bool) -> IssueWriteResult {
    let revision = body_revision(&rec.body);
    let mut res = new_iw_result(&rec.repo, dry_run, Some(rec.number));
    res.revision_before = Some(revision.clone());
    res.revision_after = Some(revision);
    res.steps = Some(IssueWriteSteps {
        body: IssueWriteBodyStep::Present,
        gate: IssueWriteGateStep::Kept,
    });
    res
}

fn check_revision(expected: Option<&str>, res: &IssueWriteResult) -> ForemandResult<()> {
    if let Some(expected) = expected
        && let Some(current) = &res.revision_before
        && expected != current
    {
        return Err(ForemandError::Conflict(format!(
            "stale revision: expected {expected}, current {current}"
        )));
    }
    Ok(())
}

async fn apply_guarded_body_gate(
    core: &DaemonCore,
    rec: &mut IssueRecord,
    planned: PlannedBody,
    mut change: GateChange,
    res: &mut IssueWriteResult,
) -> ForemandResult<()> {
    res.heading = Some(planned.heading);
    res.remaining = remaining_questions(&planned.body);
    let gate = match change.plan(rec, &res.remaining) {
        Ok(gate) => gate,
        Err(reason) => {
            res.reasons.push(reason);
            return Ok(());
        }
    };

    let issue = rec.number;
    let repo = &rec.repo;
    res.revision_after = Some(body_revision(&planned.body));
    if !planned.present {
        res.planned_ops
            .push(format!("PATCH /repos/{repo}/issues/{issue}"));
    }
    if let Some(label) = &change.add {
        res.planned_ops.push(format!(
            "POST /repos/{repo}/issues/{issue}/labels [{label:?}]"
        ));
    }
    if gate == IssueWriteGateStep::Absent {
        change.remove = None;
    }
    if let Some(label) = &change.remove {
        res.planned_ops
            .push(plan_remove_label_op(repo, issue, label)?);
    }
    let action = if planned.present {
        IssueWriteAction::AlreadyRecorded
    } else {
        IssueWriteAction::Appended
    };
    let written = if planned.present {
        IssueWriteBodyStep::Present
    } else {
        IssueWriteBodyStep::Written
    };
    if res.dry_run {
        res.steps = Some(IssueWriteSteps {
            body: written,
            gate,
        });
        res.action = action;
        return Ok(());
    }

    let mut steps = IssueWriteSteps {
        body: if planned.present {
            IssueWriteBodyStep::Present
        } else {
            IssueWriteBodyStep::Failed
        },
        gate: if gate == IssueWriteGateStep::Absent
            || (change.add.is_none() && change.remove.is_none())
        {
            gate
        } else {
            IssueWriteGateStep::Failed
        },
    };
    let tx = IssueWriteTx::new(core, &res.repo)?;
    let result = write_body_and_gates(&tx, rec, &planned.body, &change, &mut steps).await?;
    res.steps = Some(steps);
    res.action = match result {
        Ok(()) => action,
        Err(reason) => {
            res.reasons.push(reason);
            IssueWriteAction::Failed
        }
    };
    Ok(())
}

async fn write_body_and_gates(
    tx: &IssueWriteTx<'_>,
    rec: &mut IssueRecord,
    planned: &str,
    change: &GateChange,
    steps: &mut IssueWriteSteps,
) -> ForemandResult<Result<(), String>> {
    if steps.body != IssueWriteBodyStep::Present {
        if let Err(reason) = tx
            .patch_and_verify_body(rec, IssuePatch::body(planned))
            .await?
        {
            return Ok(Err(reason));
        }
        steps.body = IssueWriteBodyStep::Written;
    }
    if let Some(label) = &change.add {
        if let Err(reason) = tx
            .sync_labels(rec, &[LabelWrite::Add(std::slice::from_ref(label))])
            .await?
        {
            return Ok(Err(reason));
        }
        steps.gate = IssueWriteGateStep::Added;
    }
    if let Some(label) = &change.remove {
        if let Err(reason) = tx
            .sync_labels(rec, &[LabelWrite::RemoveGate(label)])
            .await?
        {
            return Ok(Err(reason));
        }
        steps.gate = IssueWriteGateStep::Removed;
    }
    Ok(Ok(()))
}
