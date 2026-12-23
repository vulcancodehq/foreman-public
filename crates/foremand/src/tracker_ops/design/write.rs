use foreman_protocol::{
    DesignAction, DesignIssueView, DesignResult, DesignWouldCreate, IssueRelationKind,
    TrackerIssueState,
};
use foreman_store::IssueRecord;
use serde_json::json;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{
    CreatedIssue, GitHubGateway, NewIssue, store_created_issue, store_issue,
};
use crate::tracker_ops::write_tx::{LabelWrite, write_label};
use crate::tracker_ops::{foreman_block_json_for, record_relation};

use super::is_trusted_design;

pub(super) enum DesignWrite {
    Link(u64),
    Adopt {
        issue: IssueRecord,
        linked: bool,
        body: String,
    },
    Create {
        issue: DesignWouldCreate,
        body: String,
    },
}

impl DesignWrite {
    pub(super) async fn apply(
        self,
        core: &DaemonCore,
        res: &mut DesignResult,
    ) -> ForemandResult<()> {
        self.describe(res);
        if res.dry_run {
            res.action = self.action();
            res.body = match self {
                Self::Adopt { body, .. } | Self::Create { body, .. } => Some(body),
                Self::Link(_) => None,
            };
            return Ok(());
        }

        let action = self.action();
        let repo = res.repo.clone();
        let github = GitHubGateway::for_repo(core, &repo)?;
        let (target, linked) = match self {
            Self::Link(number) => (number, false),
            Self::Adopt {
                issue,
                linked,
                body,
            } => {
                let number = issue.number;
                adopt(core, &github, number, &body).await?;
                if let Some(view) = res.design_issues.iter_mut().find(|d| d.number == number) {
                    view.trusted = true;
                }
                (number, linked)
            }
            Self::Create { issue, body } => {
                let Some(number) = file(core, &github, issue, body, res).await? else {
                    return Ok(());
                };
                res.design_issues.push(DesignIssueView {
                    number,
                    state: TrackerIssueState::Open,
                    blocks_product: false,
                    trusted: true,
                });
                (number, false)
            }
        };
        if !linked {
            github.blocked_by(res.product, &repo, target, false).await?;
            record_relation(
                core,
                &repo,
                res.product,
                target,
                IssueRelationKind::BlockedBy,
            )
            .await?;
        }
        if let Some(view) = res.design_issues.iter_mut().find(|d| d.number == target) {
            view.blocks_product = true;
        }
        res.action = action;
        Ok(())
    }

    fn action(&self) -> DesignAction {
        match self {
            Self::Link(_) => DesignAction::RelationAdded,
            Self::Adopt { .. } => DesignAction::Adopted,
            Self::Create { .. } => DesignAction::Created,
        }
    }

    fn describe(&self, res: &mut DesignResult) {
        let repo = &res.repo;
        let target = match self {
            Self::Link(number) => number.to_string(),
            Self::Adopt { issue, linked, .. } => {
                let number = issue.number;
                res.planned_ops
                    .push(format!("PATCH /repos/{repo}/issues/{number} type=Task"));
                res.planned_ops.push(format!(
                    "POST /repos/{repo}/issues/{number}/labels [\"spec: ready\"]"
                ));
                if *linked {
                    return;
                }
                number.to_string()
            }
            Self::Create { .. } => {
                res.planned_ops
                    .push(format!("POST /repos/{repo}/issues title=Design:..."));
                "<design>".into()
            }
        };
        res.planned_ops.push(format!(
            "GRAPHQL addBlockedBy {repo}#{} <- {repo}#{target}",
            res.product
        ));
    }
}

async fn adopt(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    number: u64,
    body: &str,
) -> ForemandResult<()> {
    let patched = github
        .patch_issue(number, json!({ "body": body, "type": "Task" }))
        .await?;
    let mut adopted = store_issue(core, patched).await?;
    for label in displaced_specs(&adopted.labels) {
        adopted = write_label(core, github, &adopted, LabelWrite::Remove(&label)).await?;
    }
    let ready = ["spec: ready".to_owned()];
    adopted = write_label(core, github, &adopted, LabelWrite::Add(&ready)).await?;
    if adopted.body != body
        || !is_trusted_design(adopted.issue_type.as_deref(), &adopted.labels)
        || !displaced_specs(&adopted.labels).is_empty()
    {
        return Err(ForemandError::Conflict(format!(
            "design issue #{number} does not show its adoption on GitHub; run the command again"
        )));
    }
    Ok(())
}

fn displaced_specs(labels: &[String]) -> Vec<String> {
    labels
        .iter()
        .filter(|label| {
            label.to_ascii_lowercase().starts_with("spec:")
                && !label.eq_ignore_ascii_case("spec: ready")
        })
        .cloned()
        .collect()
}

async fn file(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: DesignWouldCreate,
    body: String,
    res: &mut DesignResult,
) -> ForemandResult<Option<u64>> {
    let milestone = if let Some(title) = &issue.milestone {
        let Some(number) = github.milestone_number(title).await? else {
            res.action = DesignAction::Refused;
            res.reasons
                .push(format!("milestone is not an open milestone: {title}"));
            return Ok(None);
        };
        Some(number)
    } else {
        None
    };
    let CreatedIssue {
        number, updated_at, ..
    } = github
        .create_issue(NewIssue {
            title: &issue.title,
            body: &body,
            labels: &issue.labels,
            issue_type: Some(&issue.issue_type),
            milestone,
        })
        .await?;
    store_created_issue(
        core,
        IssueRecord {
            repo: res.repo.clone(),
            number,
            state: "open".into(),
            title: issue.title,
            foreman_block_json: foreman_block_json_for(&body),
            body,
            labels: issue.labels,
            milestone: issue.milestone,
            issue_type: Some(issue.issue_type),
            updated_at,
        },
    )
    .await?;
    if let Some(parent) = issue.parent {
        github.add_sub_issue(parent, number).await?;
        record_relation(core, &res.repo, parent, number, IssueRelationKind::SubIssue).await?;
    }
    Ok(Some(number))
}
