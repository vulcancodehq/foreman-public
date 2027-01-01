mod close;
mod create;
mod decide_append;
mod design;
mod edit;
mod hold;
mod intake;
mod pr;
mod rearm_disarm;
mod retire;
mod write_tx;

use std::sync::Arc;

use chrono::{DateTime, Utc};
use foreman_contract::config::{ForemanConfig, parse_config};
use foreman_git::RepoSlug;
use foreman_protocol::{
    AuthorityAction, AuthorityBasis, AuthorityCheckParams, AuthorityCheckResult,
    AuthorityDecisionKind, BlockerRef, IssueRelationKind, IssueWriteAction, IssueWriteOp,
    IssueWriteParams, IssueWriteResult, RpcError, TrackerAuthorityView, is_sha256_hex,
};
use foreman_store::{IssueRecord, IssueRelation, RepoRecord};
use serde_json::Value;

use crate::admin::handle_authority_check;
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::lifecycle::LaneLifecycle;
use crate::rpc_dispatch::call;
use crate::tracker_body::{added_amendments, amendment_notices, amendment_refusals};

use close::{handle_issue_close, handle_issue_reclassify};
use create::handle_issue_create;
pub(crate) use create::{ManagedBug, open_milestone};
use decide_append::{handle_issue_append, handle_issue_migrate};
use edit::handle_issue_edit;

pub use decide_append::handle_decide;
pub use design::handle_design;
pub(crate) use design::trusted_design_block;
pub use hold::handle_hold;
pub use intake::handle_issue_intake;
pub use pr::{handle_pr_close, handle_pr_ready};
pub(crate) use rearm_disarm::{
    ArmingGates, ArmingMode, AutoMerge, AutoMergeFailure, approved_at_head,
    change_auto_merge_while, record_live_armed,
};
pub use rearm_disarm::{handle_disarm, handle_rearm};
pub use retire::handle_retire;
pub(crate) use write_tx::{
    LabelWrite, apply_live_pull, foreman_block_json_for, load_issue_for_write, load_pull_for_write,
    load_pull_for_write_detailed, verify_live_body, verify_live_body_checked, write_label_checked,
};

const EDIT_GATES: [&str; 2] = ["needs: decision", "needs: human"];

fn validate_gate_removal(label: &str, remaining: &[String]) -> Result<(), String> {
    if label == "needs: human" {
        Err("use --reclassify-agent to remove needs: human".to_owned())
    } else if !EDIT_GATES.contains(&label) {
        Err(format!("label is not allowed: {label}"))
    } else if label == "needs: decision" && !remaining.is_empty() {
        Err(format!("remaining questions: {}", remaining.join(", ")))
    } else {
        Ok(())
    }
}

async fn review_scope_change(
    core: &DaemonCore,
    rec: &IssueRecord,
    body: &str,
    res: &mut IssueWriteResult,
) -> ForemandResult<()> {
    let found = added_amendments(&rec.body, body);
    if !found.is_empty() {
        let auth = eval_authority(
            core,
            &rec.repo,
            AuthorityAction::ScopeAmendment,
            Some(rec.number),
            None,
        )
        .await?;
        let refusals = amendment_refusals(&found, Some(&auth));
        if refusals.is_empty() {
            res.founder_notices = amendment_notices(&rec.repo, rec.number, &found);
        } else {
            res.reasons.extend(refusals);
        }
    }
    Ok(())
}

/// Dispatches founder-only `tracker.*` RPC ops, returning `None` for non-tracker ops.
pub(crate) async fn dispatch_tracker_unary(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "tracker.issue_write" => call!(op, params, handle_issue_write(core)),
        "tracker.decide" => call!(op, params, handle_decide(core)),
        "tracker.hold" => call!(op, params, handle_hold(core)),
        "tracker.design" => call!(op, params, handle_design(core)),
        "tracker.issue_intake" => call!(op, params, handle_issue_intake(core)),
        _ => dispatch_pull_and_lane(core, lifecycle, op, params).await,
    }
}

async fn dispatch_pull_and_lane(
    core: &Arc<DaemonCore>,
    lifecycle: Option<&Arc<LaneLifecycle>>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "tracker.pr_close" => call!(op, params, handle_pr_close(core)),
        "tracker.pr_ready" => call!(op, params, handle_pr_ready(core)),
        "tracker.rearm" => call!(op, params, handle_rearm(core)),
        "tracker.disarm" => call!(op, params, handle_disarm(core)),
        "tracker.retire" => call!(op, params, handle_retire(core, lifecycle)),
        _ => None,
    }
}

pub(crate) fn invalid(msg: impl Into<String>) -> ForemandError {
    ForemandError::InvalidParams(msg.into())
}

pub(crate) fn require_pos(n: u64, name: &str) -> ForemandResult<()> {
    (n > 0)
        .then_some(())
        .ok_or_else(|| invalid(format!("{name} must be positive")))
}

pub(crate) fn norm_repo(repo: &str) -> ForemandResult<String> {
    Ok(RepoSlug::parse(repo)?.canonical().as_str().to_owned())
}

pub(crate) fn today_utc(core: &DaemonCore) -> String {
    DateTime::<Utc>::from_timestamp(core.clock.now_unix(), 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH)
        .format("%Y-%m-%d")
        .to_string()
}

pub(crate) fn check_rev_format(rev: Option<&str>) -> ForemandResult<Option<&str>> {
    if let Some(r) = rev
        && !is_sha256_hex(r)
    {
        return Err(invalid(
            "expect_revision must be a 64-character lowercase SHA-256 hex digest",
        ));
    }
    Ok(rev)
}

fn validate_blocker(b: &BlockerRef, default_repo: &str) -> ForemandResult<(String, u64)> {
    require_pos(b.number, "blocker issue number")?;
    let repo = match b.repo.as_deref() {
        Some(r) => norm_repo(r)?,
        None => default_repo.to_owned(),
    };
    Ok((repo, b.number))
}

pub(crate) async fn load_repo(core: &DaemonCore, repo: &str) -> ForemandResult<RepoRecord> {
    core.store
        .get_repo(repo)
        .await?
        .ok_or_else(|| ForemandError::NotFound {
            entity: "repo",
            key: repo.to_owned(),
        })
}

pub(crate) fn parse_repo_cfg(rec: &RepoRecord) -> ForemandResult<Option<ForemanConfig>> {
    rec.config_yaml
        .as_deref()
        .map(|y| {
            parse_config(y).map_err(|e| ForemandError::InvalidConfig {
                reason: format!("invalid foreman config: {e}"),
            })
        })
        .transpose()
}

pub(crate) async fn eval_authority(
    core: &DaemonCore,
    repo: &str,
    action: AuthorityAction,
    subject: Option<u64>,
    destination: Option<String>,
) -> ForemandResult<AuthorityCheckResult> {
    handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.to_owned(),
            action,
            subject,
            destination,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await
}

async fn authorize_basis(
    core: &DaemonCore,
    repo: &str,
    basis: AuthorityBasis,
    required: Option<AuthorityAction>,
    subject: Option<u64>,
) -> ForemandResult<Result<TrackerAuthorityView, (Option<TrackerAuthorityView>, Vec<String>)>> {
    match basis {
        AuthorityBasis::Founder => Ok(Ok(TrackerAuthorityView::FounderInSession)),
        AuthorityBasis::Action { action } => {
            if let Some(req) = required
                && action != req
            {
                return Ok(Err((
                    None,
                    vec![format!(
                        "action requires grant {} or --founder, got {}",
                        req.as_str(),
                        action.as_str()
                    )],
                )));
            }
            let check = eval_authority(core, repo, action, subject, None).await?;
            let ok = check.decision == AuthorityDecisionKind::Allow;
            let reasons = check
                .reasons
                .iter()
                .map(|r| r.reason.as_str().to_owned())
                .collect();
            let view = TrackerAuthorityView::Delegated { check };
            Ok(if ok {
                Ok(view)
            } else {
                Err((Some(view), reasons))
            })
        }
    }
}

pub(crate) async fn record_relation(
    core: &DaemonCore,
    repo: &str,
    parent_or_blocked: u64,
    child_or_blocker: u64,
    kind: IssueRelationKind,
) -> ForemandResult<()> {
    core.store
        .upsert_issue_relation(
            repo,
            IssueRelation {
                parent_or_blocked,
                child_or_blocker,
                kind,
            },
        )
        .await?;
    Ok(())
}

fn is_open(s: &str) -> bool {
    s.eq_ignore_ascii_case("open")
}
fn is_closed(s: &str) -> bool {
    s.eq_ignore_ascii_case("closed")
}
fn is_merged(s: &str) -> bool {
    s.eq_ignore_ascii_case("merged")
}
fn has_label(labels: &[String], target: &str) -> bool {
    labels.iter().any(|l| l.eq_ignore_ascii_case(target))
}
fn new_iw_result(repo: &str, dry_run: bool, issue: Option<u64>) -> IssueWriteResult {
    IssueWriteResult {
        dry_run,
        repo: repo.to_owned(),
        action: IssueWriteAction::Refused,
        issue,
        reasons: Vec::new(),
        tracker: None,
        authority: None,
        url: None,
        heading: None,
        revision_before: None,
        revision_after: None,
        remaining: Vec::new(),
        steps: None,
        hold: None,
        founder_notices: Vec::new(),
        planned_ops: Vec::new(),
    }
}

pub async fn handle_issue_write(
    core: &DaemonCore,
    params: IssueWriteParams,
) -> ForemandResult<IssueWriteResult> {
    let repo = norm_repo(&params.repo)?;
    let dry_run = params.dry_run;
    match params.op {
        op @ (IssueWriteOp::Create { .. }
        | IssueWriteOp::CreateEpic { .. }
        | IssueWriteOp::CreateUnmanaged { .. }) => {
            handle_issue_create(core, &repo, dry_run, op).await
        }
        op @ IssueWriteOp::Edit { .. } => handle_issue_edit(core, &repo, dry_run, op).await,
        op @ (IssueWriteOp::AppendDecision { .. } | IssueWriteOp::AppendQuestion { .. }) => {
            handle_issue_append(core, &repo, dry_run, op).await
        }
        op @ IssueWriteOp::MigrateQuestion { .. } => {
            handle_issue_migrate(core, &repo, dry_run, op).await
        }
        IssueWriteOp::Close { issue, close_mode } => {
            handle_issue_close(core, &repo, dry_run, issue, close_mode).await
        }
        op @ IssueWriteOp::ReclassifyAgent { .. } => {
            handle_issue_reclassify(core, &repo, dry_run, op).await
        }
    }
}
