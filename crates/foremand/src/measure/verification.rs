use super::github::{
    DraftIssue, file_draft_issue, merged_revision, parse_config_yaml, pull_scope_refusal,
};
use super::inputs::{effective_budget, find_workload};
use super::private_store;
use super::verification_body::{
    ConfirmationPolicy, VerificationRoot, parse_verification_roots, render_verification_body,
};
use crate::admin::handle_authority_check;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::tracker_ops::{
    load_issue_for_write, load_pull_for_write_detailed, load_repo, norm_repo, parse_repo_cfg,
    record_relation, require_pos,
};
use foreman_contract::body::{
    ForemanBlockRead, PerformanceObligation, read_foreman_block, verification_marker,
};
use foreman_contract::config::ForemanConfig;
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, AuthorityCheckParams, AuthorityDecisionKind,
    IssueRelationKind, MeasureOpenVerificationAction, MeasureOpenVerificationIssueRow,
    MeasureOpenVerificationParams, MeasureOpenVerificationResult,
};
use foreman_store::IssueRecord;
use std::collections::{BTreeSet, HashSet};
use std::sync::Arc;

use foreman_store::IssueRelation;

pub async fn handle_measure_open_verification(
    core: &Arc<DaemonCore>,
    p: MeasureOpenVerificationParams,
) -> ForemandResult<MeasureOpenVerificationResult> {
    let repo = norm_repo(&p.repo)?;
    require_pos(p.pr, "pr")?;
    let dry_run = p.dry_run || !p.publish;
    private_store::purge_live(core, dry_run)?;
    let refuse = |reasons| MeasureOpenVerificationResult {
        repo: repo.clone(),
        action: MeasureOpenVerificationAction::Refused,
        dry_run,
        pr: p.pr,
        issues: Vec::new(),
        reasons,
    };
    if let Some(reasons) = verification_authority(core, &repo, p.basis).await? {
        return Ok(refuse(reasons));
    }

    let record = load_repo(core, &repo).await?;
    let Some((pull, live)) = load_pull_for_write_detailed(core, &repo, p.pr, dry_run).await? else {
        return Ok(refuse(vec!["pr-not-merged".to_owned()]));
    };
    if let Some(reason) = pull_scope_refusal(live.as_ref(), &repo, &record.default_branch) {
        return Ok(refuse(vec![reason.to_owned()]));
    }
    let Some((merge, merged_at)) =
        merged_revision(&pull, live.as_ref()).filter(|_| pull.state.eq_ignore_ascii_case("merged"))
    else {
        return Ok(refuse(vec!["pr-not-merged".to_owned()]));
    };
    let config = if dry_run {
        parse_repo_cfg(&record)?
    } else {
        GitHubGateway::for_repo(core, &repo)?
            .file_at_ref(merge, ".github/foreman.yml")
            .await?
            .map(|yaml| parse_config_yaml(&yaml))
            .transpose()?
    };
    let Some(config) = config else {
        return Ok(refuse(vec!["budget-unavailable".to_owned()]));
    };

    let verification = VerificationSet {
        repo: &repo,
        pr: p.pr,
        merge,
        merged_at,
        dry_run,
    };
    let plans = match verification
        .plans(core, &config, &pull.closing_issues)
        .await?
    {
        Ok(plans) => plans,
        Err(reason) => return Ok(refuse(vec![reason.to_owned()])),
    };
    let issues = verification.execute(core, plans).await?;
    let action = if dry_run {
        MeasureOpenVerificationAction::Previewed
    } else if issues
        .iter()
        .any(|r| r.action == MeasureOpenVerificationAction::Partial)
    {
        MeasureOpenVerificationAction::Partial
    } else if issues
        .iter()
        .any(|r| r.action == MeasureOpenVerificationAction::Filed)
    {
        MeasureOpenVerificationAction::Filed
    } else {
        MeasureOpenVerificationAction::AlreadyFiled
    };
    Ok(MeasureOpenVerificationResult {
        repo,
        action,
        dry_run,
        pr: p.pr,
        issues,
        reasons: Vec::new(),
    })
}

async fn verification_authority(
    core: &DaemonCore,
    repo: &str,
    basis: Option<AuthorityBasis>,
) -> ForemandResult<Option<Vec<String>>> {
    let Some(AuthorityBasis::Action { action }) = basis else {
        return Ok(None);
    };
    if !matches!(
        action,
        AuthorityAction::IssueIntake | AuthorityAction::RecoveryFollowup
    ) {
        return Ok(Some(vec!["action-not-permitted".to_owned()]));
    }
    let auth = handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.to_owned(),
            action,
            subject: None,
            destination: None,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await?;
    if auth.decision == AuthorityDecisionKind::Allow {
        return Ok(None);
    }
    let mut reasons: Vec<_> = auth
        .reasons
        .iter()
        .map(|r| r.reason.as_str().to_owned())
        .collect();
    if reasons.is_empty() {
        reasons.push("authority-refused".to_owned());
    }
    Ok(Some(reasons))
}

struct VerificationPlan {
    source: IssueRecord,
    roots: Vec<VerificationRoot>,
    body: String,
}

struct VerificationSet<'a> {
    repo: &'a str,
    pr: u64,
    merge: &'a str,
    merged_at: i64,
    dry_run: bool,
}

impl VerificationSet<'_> {
    async fn plans(
        &self,
        core: &DaemonCore,
        config: &ForemanConfig,
        closing_issues: &[u64],
    ) -> ForemandResult<Result<Vec<VerificationPlan>, &'static str>> {
        let mut plans = Vec::new();
        for number in closing_issues.iter().copied().collect::<BTreeSet<_>>() {
            let source = match load_issue_for_write(core, self.repo, number, self.dry_run).await {
                Ok((issue, _)) => issue,
                Err(ForemandError::NotFound { .. }) => return Ok(Err("specification-unavailable")),
                Err(err) => return Err(err),
            };
            let roots = match plan_roots(config, &source.body) {
                Ok(roots) => roots,
                Err(reason) => return Ok(Err(reason)),
            };
            if roots.is_empty() {
                continue;
            }
            let body = render_verification_body(
                source.number,
                self.pr,
                self.merge,
                self.merged_at,
                &roots,
            )?;
            if parse_verification_roots(&body).len() != roots.len() {
                return Ok(Err("specification-unavailable"));
            }
            plans.push(VerificationPlan {
                source,
                roots,
                body,
            });
        }
        Ok(Ok(plans))
    }

    async fn execute(
        &self,
        core: &DaemonCore,
        plans: Vec<VerificationPlan>,
    ) -> ForemandResult<Vec<MeasureOpenVerificationIssueRow>> {
        let local = core.store.list_issues(self.repo, None).await?;
        let github = if self.dry_run {
            None
        } else {
            Some(GitHubGateway::for_repo(core, self.repo)?)
        };
        let recent = match github.as_ref() {
            Some(client) => client.recent_issues().await?,
            None => Vec::new(),
        };
        let relations = core.store.list_issue_relations(self.repo, None).await?;
        let context = VerificationWrites {
            core,
            repo: self.repo,
            github,
            local,
            recent,
            relations,
        };
        let mut rows = Vec::new();
        for plan in plans {
            rows.push(context.run(self.pr, plan).await?);
        }
        Ok(rows)
    }
}

fn plan_roots(config: &ForemanConfig, body: &str) -> Result<Vec<VerificationRoot>, &'static str> {
    let obligations = match read_foreman_block(body) {
        ForemanBlockRead::Absent { .. } => return Ok(Vec::new()),
        ForemanBlockRead::Invalid { .. } => return Err("specification-unavailable"),
        ForemanBlockRead::Valid { block, .. } => {
            block.lane.and_then(|l| l.performance).unwrap_or_default()
        }
    };
    let mut seen = HashSet::new();
    if obligations.iter().any(|o| !seen.insert(o.id.as_str())) {
        return Err("specification-unavailable");
    }
    obligations
        .iter()
        .filter(|o| o.supports.is_none())
        .filter_map(|o| Some((o, o.confirm.as_ref()?)))
        .map(|(o, confirm)| plan_root(config, o, confirm))
        .collect()
}

fn plan_root(
    config: &ForemanConfig,
    o: &PerformanceObligation,
    confirm: &foreman_contract::body::PerformanceConfirm,
) -> Result<VerificationRoot, &'static str> {
    let budget = find_workload(config, o)
        .and_then(|w| effective_budget(w, o))
        .filter(|budget| budget.samples > 0)
        .ok_or("budget-unavailable")?;
    let (Some(activation), Some(source), Some(window_days), Some(owner), Some(on_fail)) = (
        confirm.activation.as_deref().filter(|s| !s.is_empty()),
        confirm.source.as_deref().filter(|s| !s.is_empty()),
        confirm.window_days.filter(|d| *d > 0),
        confirm.owner.as_deref().filter(|s| !s.is_empty()),
        confirm
            .on_fail
            .as_deref()
            .and_then(ConfirmationPolicy::parse),
    ) else {
        return Err("specification-unavailable");
    };
    Ok(VerificationRoot {
        id: o.id.clone(),
        workload: o.workload.clone(),
        input_class: o.input_class.clone(),
        environment: o.environment.clone(),
        budget,
        activation: activation.to_owned(),
        source: source.to_owned(),
        window_days,
        owner: owner.to_owned(),
        on_fail,
        gates: confirm.gates.clone().unwrap_or_default(),
    })
}

struct VerificationWrites<'a> {
    core: &'a DaemonCore,
    repo: &'a str,
    github: Option<GitHubGateway<'a>>,
    local: Vec<IssueRecord>,
    recent: Vec<(u64, String, String)>,
    relations: Vec<IssueRelation>,
}

impl VerificationWrites<'_> {
    async fn run(
        &self,
        pr: u64,
        plan: VerificationPlan,
    ) -> ForemandResult<MeasureOpenVerificationIssueRow> {
        let matches = |body: &str| {
            verification_marker(body).is_some_and(|m| m.source == plan.source.number && m.pr == pr)
        };
        let existing = self
            .recent
            .iter()
            .filter(|(_, _, body)| matches(body))
            .map(|(n, _, _)| *n)
            .chain(
                self.local
                    .iter()
                    .filter(|issue| matches(&issue.body))
                    .map(|issue| issue.number),
            )
            .min();
        let mut row = MeasureOpenVerificationIssueRow {
            source: plan.source.number,
            verification_issue: existing,
            action: MeasureOpenVerificationAction::Previewed,
            gates: Vec::new(),
            reasons: Vec::new(),
        };

        let parent = self
            .relations
            .iter()
            .find(|r| {
                r.kind == IssueRelationKind::SubIssue && r.child_or_blocker == plan.source.number
            })
            .map(|r| r.parent_or_blocked);
        if let Some(parent) = parent
            && self
                .state(parent)
                .await?
                .as_deref()
                .is_some_and(|s| s != "open")
        {
            row.reasons.push("parent-closed".to_owned());
        }

        if let Some(github) = &self.github {
            let verification = match existing {
                Some(number) => {
                    row.action = MeasureOpenVerificationAction::AlreadyFiled;
                    number
                }
                None => {
                    row.action = MeasureOpenVerificationAction::Filed;
                    self.create(github, pr, &plan).await?
                }
            };
            row.verification_issue = Some(verification);
            if let Some(parent) = parent
                && !self.linked(parent, verification, IssueRelationKind::SubIssue)
            {
                match github.add_sub_issue(parent, verification).await {
                    Ok(()) => {
                        record_relation(
                            self.core,
                            self.repo,
                            parent,
                            verification,
                            IssueRelationKind::SubIssue,
                        )
                        .await?
                    }
                    Err(err) => partial(&mut row, format!("parent-link-failed: {err}")),
                }
            }
        }
        self.link_gates(&plan, &mut row).await?;
        Ok(row)
    }

    fn linked(&self, parent: u64, child: u64, kind: IssueRelationKind) -> bool {
        self.relations
            .iter()
            .any(|r| r.kind == kind && r.parent_or_blocked == parent && r.child_or_blocker == child)
    }

    async fn state(&self, number: u64) -> ForemandResult<Option<String>> {
        if self.github.is_none() {
            return Ok(self
                .local
                .iter()
                .find(|issue| issue.number == number)
                .map(|issue| issue.state.to_ascii_lowercase()));
        }
        match load_issue_for_write(self.core, self.repo, number, false).await {
            Ok((issue, _)) => Ok(Some(issue.state.to_ascii_lowercase())),
            Err(ForemandError::NotFound { .. }) => Ok(None),
            Err(err) => Err(err),
        }
    }

    async fn create(
        &self,
        github: &GitHubGateway<'_>,
        pr: u64,
        plan: &VerificationPlan,
    ) -> ForemandResult<u64> {
        let title = format!("Verify performance for #{} (PR #{pr})", plan.source.number);
        file_draft_issue(
            self.core,
            github,
            &plan.source,
            DraftIssue {
                title: &title,
                body: &plan.body,
                kind: "Task",
            },
        )
        .await
    }

    async fn link_gates(
        &self,
        plan: &VerificationPlan,
        row: &mut MeasureOpenVerificationIssueRow,
    ) -> ForemandResult<()> {
        let gates: BTreeSet<_> = plan
            .roots
            .iter()
            .flat_map(|root| root.gates.iter().copied())
            .collect();
        for gate in gates {
            if self.state(gate).await?.as_deref() != Some("open") {
                row.reasons.push("gate-skipped".to_owned());
                continue;
            }
            if let (Some(github), Some(verification)) = (&self.github, row.verification_issue)
                && !self.linked(gate, verification, IssueRelationKind::BlockedBy)
            {
                match github
                    .blocked_by(gate, self.repo, verification, false)
                    .await
                {
                    Ok(()) => {
                        record_relation(
                            self.core,
                            self.repo,
                            gate,
                            verification,
                            IssueRelationKind::BlockedBy,
                        )
                        .await?
                    }
                    Err(err) => {
                        partial(row, format!("gate-link-failed(#{gate}): {err}"));
                        continue;
                    }
                }
            }
            row.gates.push(gate);
        }
        Ok(())
    }
}

fn partial(row: &mut MeasureOpenVerificationIssueRow, reason: String) {
    row.action = MeasureOpenVerificationAction::Partial;
    row.reasons.push(reason);
}
