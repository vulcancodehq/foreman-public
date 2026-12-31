use std::collections::{HashMap, HashSet};

use foreman_contract::vocab::{ISSUE_TYPES, vocabulary};
use foreman_protocol::observability::{ClosureFollowupResolution, ClosureGapKind, LeakedStage};
use foreman_protocol::{
    BlockerRef, IssueRelationKind, IssueWriteAction, IssueWriteOp, IssueWriteResult,
};
use foreman_store::{IssueRecord, RepoRecord};

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::plan_remove_label_op;
use crate::tracker_body::{body_revision, remaining_questions};

use super::create::{closure_attribution, record_closure_followup};
use super::{
    EDIT_GATES, check_rev_format, has_label, invalid, is_open, load_issue_for_write, load_repo,
    new_iw_result, parse_repo_cfg, record_relation, require_pos, review_scope_change,
    validate_blocker, validate_gate_removal,
    write_tx::{IssuePatch, IssueWriteTx, LabelWrite},
};

struct EditRequest {
    issue: u64,
    body: Option<String>,
    expect_revision: Option<String>,
    issue_type: Option<String>,
    milestone: Option<String>,
    labels: LabelRequest,
    links: RelationRequest,
    attribution: (Option<ClosureGapKind>, Option<LeakedStage>),
}

impl EditRequest {
    fn parse(op: IssueWriteOp) -> ForemandResult<Self> {
        let IssueWriteOp::Edit {
            issue,
            body,
            expect_revision,
            add_label,
            remove_label,
            set_labels,
            issue_type,
            milestone,
            add_blocked_by,
            remove_blocked_by,
            add_sub_issue,
            parent,
            gap_kind,
            leaked_stage,
        } = op
        else {
            unreachable!()
        };
        require_pos(issue, "issue number")?;
        let revision = check_rev_format(expect_revision.as_deref())?;
        if body.is_none() && revision.is_some() {
            return Err(invalid("expect_revision requires a body update"));
        }
        for (number, name) in [(add_sub_issue, "add_sub_issue"), (parent, "parent")] {
            if let Some(number) = number {
                require_pos(number, name)?;
            }
        }
        if body.is_none()
            && add_label.is_none()
            && remove_label.is_none()
            && set_labels.is_empty()
            && issue_type.is_none()
            && milestone.is_none()
            && add_blocked_by.is_none()
            && remove_blocked_by.is_none()
            && add_sub_issue.is_none()
            && parent.is_none()
        {
            return Err(invalid("issue-write edit requires at least one edit field"));
        }
        Ok(Self {
            issue,
            body,
            expect_revision,
            issue_type,
            milestone,
            labels: LabelRequest {
                add: add_label,
                remove: remove_label,
                set: set_labels,
            },
            links: RelationRequest {
                add_blocked_by,
                remove_blocked_by,
                add_sub_issue,
                parent,
            },
            attribution: (gap_kind, leaked_stage),
        })
    }

    fn validate_fields(&self, reasons: &mut Vec<String>) {
        if let Some(t) = &self.issue_type
            && !ISSUE_TYPES.contains(&t.as_str())
        {
            reasons.push(format!("type is not available: {t}"));
        }
        if self
            .milestone
            .as_deref()
            .is_some_and(|m| m.trim().is_empty())
        {
            reasons.push("milestone must not be empty".to_owned());
        }
    }
}

struct LabelRequest {
    add: Option<String>,
    remove: Option<String>,
    set: Vec<String>,
}

#[derive(Default)]
struct LabelPlan {
    add: Vec<String>,
    remove: Vec<String>,
}

impl LabelRequest {
    fn plan(
        &self,
        repo: &RepoRecord,
        rec: &IssueRecord,
        res: &mut IssueWriteResult,
    ) -> ForemandResult<LabelPlan> {
        let mut plan = LabelPlan::default();
        if let Some(label) = &self.add {
            if EDIT_GATES.contains(&label.as_str()) {
                plan.add.push(label.clone());
            } else {
                res.reasons.push(format!("label is not allowed: {label}"));
            }
        }
        if let Some(label) = &self.remove {
            if let Err(reason) = validate_gate_removal(label, &res.remaining) {
                res.reasons.push(reason);
            } else if has_label(&rec.labels, label) {
                plan.remove.push(label.clone());
            }
        }
        if !self.set.is_empty() {
            let areas = parse_repo_cfg(repo)?.map_or_else(Vec::new, |c| c.areas);
            let vocab: HashSet<_> = vocabulary(&areas).into_iter().collect();
            plan.set_from_vocabulary(&self.set, &vocab, &rec.labels, &mut res.reasons);
        }
        Ok(plan)
    }
}

impl LabelPlan {
    fn set_from_vocabulary(
        &mut self,
        labels: &[String],
        vocab: &HashSet<String>,
        current: &[String],
        reasons: &mut Vec<String>,
    ) {
        let mut selected = HashMap::new();
        for label in labels {
            let family = label.split(':').next().unwrap_or("");
            if !vocab.contains(label)
                || !matches!(family, "spec" | "priority" | "area")
                || label == "spec: ready"
            {
                reasons.push(format!("label is not allowed: {label}"));
                continue;
            }
            if family != "area" {
                if let Some(previous) = selected.get(family)
                    && *previous != label
                {
                    reasons.push(format!(
                        "conflicting {family} labels: {previous} and {label}"
                    ));
                    continue;
                }
                selected.insert(family, label);
                let prefix = format!("{family}:");
                for old in current {
                    if old.starts_with(&prefix) && old != label && !self.remove.contains(old) {
                        self.remove.push(old.clone());
                    }
                }
            }
            if !self.add.contains(label) {
                self.add.push(label.clone());
            }
        }
    }

    fn writes(&self) -> Vec<LabelWrite<'_>> {
        (!self.add.is_empty())
            .then_some(LabelWrite::Add(&self.add))
            .into_iter()
            .chain(self.remove.iter().map(|label| {
                if EDIT_GATES.contains(&label.as_str()) {
                    LabelWrite::RemoveGate(label)
                } else {
                    LabelWrite::Remove(label)
                }
            }))
            .collect()
    }

    fn describe(&self, res: &mut IssueWriteResult, issue: u64) -> ForemandResult<()> {
        let repo = &res.repo;
        if !self.add.is_empty() {
            res.planned_ops.push(format!(
                "POST /repos/{repo}/issues/{issue}/labels {:?}",
                self.add
            ));
        }
        for label in &self.remove {
            res.planned_ops
                .push(plan_remove_label_op(repo, issue, label)?);
        }
        Ok(())
    }
}

struct RelationRequest {
    add_blocked_by: Option<BlockerRef>,
    remove_blocked_by: Option<BlockerRef>,
    add_sub_issue: Option<u64>,
    parent: Option<u64>,
}

enum RelationEdit {
    Blocker {
        repo: String,
        number: u64,
        remove: bool,
    },
    SubIssue {
        parent: u64,
        child: u64,
    },
}

impl RelationRequest {
    fn resolve(&self, repo: &str, issue: u64) -> ForemandResult<Vec<RelationEdit>> {
        let mut edits = Vec::new();
        for (blocker, remove) in [
            (&self.add_blocked_by, false),
            (&self.remove_blocked_by, true),
        ] {
            if let Some(blocker) = blocker {
                let (repo, number) = validate_blocker(blocker, repo)?;
                edits.push(RelationEdit::Blocker {
                    repo,
                    number,
                    remove,
                });
            }
        }
        if let Some(child) = self.add_sub_issue {
            edits.push(RelationEdit::SubIssue {
                parent: issue,
                child,
            });
        }
        if let Some(parent) = self.parent {
            edits.push(RelationEdit::SubIssue {
                parent,
                child: issue,
            });
        }
        Ok(edits)
    }
}

impl RelationEdit {
    fn describe(&self, subject: &str, issue: u64) -> String {
        match self {
            Self::Blocker {
                repo,
                number,
                remove,
            } => {
                let op = if *remove {
                    "removeBlockedBy"
                } else {
                    "addBlockedBy"
                };
                format!("GRAPHQL {op} {subject}#{issue} <- {repo}#{number}")
            }
            Self::SubIssue { parent, child } => {
                format!("GRAPHQL addSubIssue {subject}#{parent} -> {child}")
            }
        }
    }

    async fn apply(
        &self,
        core: &DaemonCore,
        tx: &IssueWriteTx<'_>,
        rec: &IssueRecord,
    ) -> ForemandResult<Result<(), String>> {
        let local = &rec.repo;
        match self {
            Self::Blocker {
                repo,
                number,
                remove,
            } => {
                if let Err(err) = tx
                    .github
                    .blocked_by(rec.number, repo, *number, *remove)
                    .await
                {
                    return Ok(Err(err.to_string()));
                }
                if repo == local {
                    if *remove {
                        core.store
                            .delete_issue_relation(
                                local,
                                rec.number,
                                *number,
                                IssueRelationKind::BlockedBy,
                            )
                            .await?;
                    } else {
                        record_relation(
                            core,
                            local,
                            rec.number,
                            *number,
                            IssueRelationKind::BlockedBy,
                        )
                        .await?;
                    }
                }
            }
            Self::SubIssue { parent, child } => {
                if let Err(err) = tx.github.add_sub_issue(*parent, *child).await {
                    return Ok(Err(err.to_string()));
                }
                record_relation(core, local, *parent, *child, IssueRelationKind::SubIssue).await?;
            }
        }
        Ok(Ok(()))
    }
}

pub(super) async fn handle_issue_edit(
    core: &DaemonCore,
    repo: &str,
    dry_run: bool,
    op: IssueWriteOp,
) -> ForemandResult<IssueWriteResult> {
    let request = EditRequest::parse(op)?;
    let issue = request.issue;
    let mut res = new_iw_result(repo, dry_run, Some(issue));
    let repo_rec = load_repo(core, repo).await?;
    let (mut rec, _) = load_issue_for_write(core, repo, issue, dry_run).await?;
    let revision = body_revision(&rec.body);
    res.revision_before = Some(revision.clone());
    res.revision_after = Some(revision.clone());
    if !is_open(&rec.state) {
        res.reasons.push("issue is closed".to_owned());
        return Ok(res);
    }
    if let Some(expected) = &request.expect_revision
        && expected != &revision
    {
        return Err(ForemandError::Conflict(format!(
            "stale revision: expected {expected}, current {revision}"
        )));
    }

    let body = request.body.as_deref();
    if let Some(body) = body {
        if body.trim().is_empty() {
            res.reasons.push("body must not be empty".to_owned());
            return Ok(res);
        }
        review_scope_change(core, &rec, body, &mut res).await?;
        if !res.reasons.is_empty() {
            return Ok(res);
        }
    }
    res.remaining = remaining_questions(body.unwrap_or(&rec.body));
    let labels = request.labels.plan(&repo_rec, &rec, &mut res)?;
    request.validate_fields(&mut res.reasons);
    let child = request.links.add_sub_issue;
    let attribution = closure_attribution(
        request.attribution,
        request.links.add_sub_issue.map(|_| issue),
        "--add-sub-issue",
        &mut res.reasons,
    );
    let links = request.links.resolve(repo, issue)?;
    if !res.reasons.is_empty() {
        return Ok(res);
    }
    let edit = IssueEdit {
        body,
        issue_type: request.issue_type.as_deref(),
        milestone: request.milestone.as_deref(),
        labels,
        links,
    };
    edit.apply(core, &mut rec, &mut res).await?;
    if res.action == IssueWriteAction::Edited {
        let reused = ClosureFollowupResolution::Reused;
        record_closure_followup(core, &res, attribution, (child, reused)).await;
    }
    Ok(res)
}

struct IssueEdit<'a> {
    body: Option<&'a str>,
    issue_type: Option<&'a str>,
    milestone: Option<&'a str>,
    labels: LabelPlan,
    links: Vec<RelationEdit>,
}

impl IssueEdit<'_> {
    async fn apply(
        self,
        core: &DaemonCore,
        rec: &mut IssueRecord,
        res: &mut IssueWriteResult,
    ) -> ForemandResult<()> {
        let repo = rec.repo.clone();
        let issue = rec.number;
        if let Some(body) = self.body {
            res.revision_after = Some(body_revision(body));
        }
        let tx = if res.dry_run {
            None
        } else {
            Some(IssueWriteTx::new(core, &repo)?)
        };
        let mut patch = IssuePatch {
            body: self.body,
            issue_type: self.issue_type,
            milestone: None,
        };
        if let (Some(tx), Some(milestone)) = (&tx, self.milestone) {
            let Some(number) = tx.github.milestone_number(milestone).await? else {
                res.reasons
                    .push(format!("milestone is not an open milestone: {milestone}"));
                return Ok(());
            };
            patch.milestone = Some((milestone, number));
        }
        let has_patch =
            self.body.is_some() || self.issue_type.is_some() || self.milestone.is_some();
        if has_patch {
            res.planned_ops
                .push(format!("PATCH /repos/{repo}/issues/{issue}"));
        }
        self.labels.describe(res, issue)?;
        res.planned_ops
            .extend(self.links.iter().map(|link| link.describe(&repo, issue)));
        if let Some(tx) = tx
            && let Err(reason) = self
                .write(core, &tx, rec, has_patch.then_some(patch))
                .await?
        {
            res.action = IssueWriteAction::Failed;
            res.reasons.push(reason);
            return Ok(());
        }
        res.action = IssueWriteAction::Edited;
        Ok(())
    }

    async fn write(
        &self,
        core: &DaemonCore,
        tx: &IssueWriteTx<'_>,
        rec: &mut IssueRecord,
        patch: Option<IssuePatch<'_>>,
    ) -> ForemandResult<Result<(), String>> {
        if let Some(patch) = patch
            && let Err(reason) = tx.patch_and_verify_body(rec, patch).await?
        {
            return Ok(Err(reason));
        }
        if let Err(reason) = tx.sync_labels(rec, &self.labels.writes()).await? {
            return Ok(Err(reason));
        }
        for link in &self.links {
            if let Err(reason) = link.apply(core, tx, rec).await? {
                return Ok(Err(reason));
            }
        }
        Ok(Ok(()))
    }
}
