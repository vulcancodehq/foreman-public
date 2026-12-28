use std::str::FromStr;

use foreman_protocol::{
    ApprovalAction, ApprovalKind, ApprovalPushState, ApprovalRequestView, ApprovalState,
    AuthorityCheckParams, AuthorityCheckResult, AuthorityDecisionKind, FounderApprovalIdParams,
    FounderApprovalListParams, FounderApprovalListResult, FounderApprovalRequestParams,
    FounderApprovalResult, Recorded, RecordedAuthorityAction, is_sha40,
};
use foreman_store::{ApprovalRecord, ApprovalUpdate, PullHeadSnapshot, format_rfc3339_utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use super::authority::{format_covered_reason, handle_authority_check};
use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

const APPROVAL_LIFETIME_SECS: i64 = 12 * 3_600;
const APPROVAL_RETRY_SECS: i64 = 30 * 60;
const APPROVAL_MAX_ATTEMPTS: u32 = 6;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "founder_approval.request" => call!(op, params, handle_founder_approval_request(core)),
        "founder_approval.list" => call!(opt op, params, handle_founder_approval_list(core)),
        _ => {
            let lifecycle_op = match op {
                "founder_approval.check" => ApprovalLifecycleOp::Check,
                "founder_approval.attempted" => ApprovalLifecycleOp::Attempted,
                "founder_approval.delivered" => ApprovalLifecycleOp::Delivered,
                "founder_approval.authorize" => ApprovalLifecycleOp::Authorize,
                "founder_approval.execute" => ApprovalLifecycleOp::Execute,
                _ => return None,
            };
            call!(op, params, handle_founder_approval_op(core, lifecycle_op))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredApprovalMeta {
    action: RecordedAuthorityAction,
    command: Vec<String>,
    expires_at: i64,
    #[serde(default)]
    closed_at: Option<i64>,
    #[serde(default)]
    push_delivered_at: Option<i64>,
    #[serde(default)]
    push_last_attempt_at: Option<i64>,
    #[serde(default)]
    push_attempts: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ApprovalLifecycleOp {
    Check,
    Attempted,
    Delivered,
    Authorize,
    Execute,
}

fn approval_view(
    rec: &ApprovalRecord,
    m: &StoredApprovalMeta,
    state: ApprovalState,
) -> Option<ApprovalRequestView> {
    Some(ApprovalRequestView {
        id: rec.approval_id.clone(),
        repo: rec.repo.clone(),
        kind: ApprovalKind::from_str(&rec.kind).ok()?,
        action: m.action,
        issue: rec.issue,
        pr: rec.pr,
        head: rec.commit_sha.clone(),
        command: m.command.clone(),
        state,
        created_at: format_rfc3339_utc(rec.created_at),
        expires_at: format_rfc3339_utc(m.expires_at),
        closed_at: m.closed_at.map(format_rfc3339_utc),
        push: ApprovalPushState {
            delivered_at: m.push_delivered_at.map(format_rfc3339_utc),
            last_attempt_at: m.push_last_attempt_at.map(format_rfc3339_utc),
            attempts: m.push_attempts,
        },
    })
}

fn retry_due(state: ApprovalState, m: &StoredApprovalMeta, now: i64) -> bool {
    state == ApprovalState::Pending
        && m.action.active().is_some()
        && m.push_delivered_at.is_none()
        && m.push_attempts < APPROVAL_MAX_ATTEMPTS
        && m.push_last_attempt_at
            .is_none_or(|last| now.saturating_sub(last) >= APPROVAL_RETRY_SECS)
}

fn effective_state(raw: ApprovalState, m: &mut StoredApprovalMeta, now: i64) -> ApprovalState {
    if matches!(raw, ApprovalState::Pending | ApprovalState::Authorized) && now >= m.expires_at {
        m.closed_at.get_or_insert(m.expires_at);
        ApprovalState::Expired
    } else {
        raw
    }
}

fn check_pr_pin(
    kind: &str,
    pr: Option<u64>,
    pinned_head: Option<&str>,
    pull: Option<&PullHeadSnapshot>,
) -> Option<&'static str> {
    let requires_pr = kind == ApprovalKind::PublishRequiredStatus.as_str();
    if pr.is_none() {
        return requires_pr.then_some("pr-required");
    }
    let Some(p) = pull else {
        return Some("pr-not-open");
    };
    if !p.state.eq_ignore_ascii_case("open") {
        return Some("pr-not-open");
    }
    let Some(pinned) = pinned_head else {
        return Some("head-changed");
    };
    if !p.head_sha.eq_ignore_ascii_case(pinned) {
        return Some("head-changed");
    }
    None
}

struct ApprovalReply {
    repo: String,
    dry_run: bool,
    authority: Option<AuthorityCheckResult>,
}

impl ApprovalReply {
    fn finish(
        self,
        outcome: Result<ApprovalAction, &str>,
        request: Option<ApprovalRequestView>,
        due: bool,
    ) -> FounderApprovalResult {
        let (action, reason) = match outcome {
            Ok(action) => (action, None),
            Err(reason) => (ApprovalAction::Refused, Some(reason.to_owned())),
        };
        let command = request.as_ref().map(|r| r.command.clone());
        let push_key = request.as_ref().map(|r| format!("approval:{}", r.id));
        FounderApprovalResult {
            repo: self.repo,
            dry_run: self.dry_run,
            action,
            reason,
            authority: self.authority,
            request,
            command,
            retry_due: due,
            push_key,
        }
    }
}

struct ApprovalSnapshot {
    raw_state: ApprovalState,
    state: ApprovalState,
    meta: StoredApprovalMeta,
}

impl ApprovalSnapshot {
    fn read(record: &ApprovalRecord, now: i64) -> ForemandResult<Self> {
        let raw_state = ApprovalState::from_str(&record.decision).map_err(|error| {
            ForemandError::InvalidParams(format!("corrupted approval state: {error}"))
        })?;
        let mut meta = serde_json::from_str(&record.decided_by)?;
        let state = effective_state(raw_state, &mut meta, now);
        Ok(Self {
            raw_state,
            state,
            meta,
        })
    }
}

fn validate_approval_request(params: &FounderApprovalRequestParams) -> ForemandResult<()> {
    if params.issue == Some(0) || params.pr == Some(0) {
        return Err(ForemandError::InvalidParams(
            "issue and pr numbers must be positive".to_owned(),
        ));
    }
    if !params.action.is_reserved() && params.issue.is_none() {
        return Err(ForemandError::InvalidParams(
            "grantable action requires --issue".to_owned(),
        ));
    }
    match params.kind {
        ApprovalKind::PublishRequiredStatus if params.pr.is_none() || params.command.is_some() => {
            return Err(ForemandError::InvalidParams(
                "publish-required-status requires --pr and uses a fixed command".to_owned(),
            ));
        }
        ApprovalKind::DecidedStep
            if params.issue.is_none()
                || !params.command.as_ref().is_some_and(|argv| {
                    !argv.is_empty()
                        && !argv[0].trim().is_empty()
                        && argv.iter().all(|arg| !arg.contains('\0'))
                }) =>
        {
            return Err(ForemandError::InvalidParams(
                "decided-step requires --issue and non-empty --command argv".to_owned(),
            ));
        }
        _ => {}
    }
    if params.head.as_deref().is_some_and(|head| !is_sha40(head)) {
        return Err(ForemandError::InvalidParams(
            "head must be a 40-char hex SHA".to_owned(),
        ));
    }
    Ok(())
}

async fn pin_request_head(
    core: &DaemonCore,
    repo: &str,
    params: &FounderApprovalRequestParams,
) -> ForemandResult<Result<Option<String>, &'static str>> {
    let Some(pr) = params.pr else {
        return Ok(Ok(params.head.clone()));
    };
    let Some(pull) = core
        .store
        .get_pull(repo, pr)
        .await?
        .filter(|pull| pull.state.eq_ignore_ascii_case("open"))
    else {
        return Ok(Err("pr-not-open"));
    };
    if let Some(head) = &params.head
        && !pull.head_sha.eq_ignore_ascii_case(head)
    {
        return Ok(Err("head-changed"));
    }
    Ok(Ok(Some(pull.head_sha)))
}

fn matching_approval(
    row: &ApprovalRecord,
    params: &FounderApprovalRequestParams,
    head: Option<&str>,
    now: i64,
) -> Option<ApprovalSnapshot> {
    let snapshot = ApprovalSnapshot::read(row, now).ok()?;
    let active = snapshot.state == ApprovalState::Pending
        || (params.kind == ApprovalKind::PublishRequiredStatus
            && snapshot.state == ApprovalState::Authorized);
    (active
        && snapshot.meta.action.active().is_some()
        && row.kind == params.kind.as_str()
        && row.pr == params.pr
        && row.issue == params.issue
        && row.commit_sha.as_deref() == head
        && (params.kind != ApprovalKind::DecidedStep
            || params.command.as_ref() == Some(&snapshot.meta.command)))
    .then_some(snapshot)
}

fn new_approval(
    repo: &str,
    params: FounderApprovalRequestParams,
    pinned_head: Option<String>,
    now: i64,
) -> ForemandResult<(ApprovalRecord, StoredApprovalMeta)> {
    let id = Uuid::new_v4().to_string();
    let command = match params.kind {
        ApprovalKind::PublishRequiredStatus => vec![
            "foreman".into(),
            "founder-approval".into(),
            repo.to_owned(),
            "--execute".into(),
            id.clone(),
        ],
        ApprovalKind::DecidedStep => params.command.unwrap_or_default(),
    };
    let meta = StoredApprovalMeta {
        action: Recorded::Active(params.action),
        command,
        expires_at: now.saturating_add(APPROVAL_LIFETIME_SECS),
        closed_at: None,
        push_delivered_at: None,
        push_last_attempt_at: None,
        push_attempts: 0,
    };
    let record = ApprovalRecord {
        approval_id: id,
        repo: repo.to_owned(),
        issue: params.issue,
        pr: params.pr,
        kind: params.kind.as_str().to_owned(),
        decision: ApprovalState::Pending.as_str().to_owned(),
        decided_by: serde_json::to_string(&meta)?,
        commit_sha: pinned_head,
        created_at: now,
    };
    Ok((record, meta))
}

pub async fn handle_founder_approval_request(
    core: &DaemonCore,
    params: FounderApprovalRequestParams,
) -> ForemandResult<FounderApprovalResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    validate_approval_request(&params)?;
    let check = handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.clone(),
            action: params.action,
            subject: params.issue,
            destination: None,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await?;
    let covered =
        (check.decision == AuthorityDecisionKind::Allow).then(|| format_covered_reason(&check));
    let reply = ApprovalReply {
        repo,
        dry_run: params.dry_run,
        authority: Some(check),
    };
    if let Some(reason) = covered {
        return Ok(reply.finish(Err(&reason), None, false));
    }
    let pinned_head = match pin_request_head(core, &reply.repo, &params).await? {
        Ok(head) => head,
        Err(reason) => return Ok(reply.finish(Err(reason), None, false)),
    };
    let now = core.clock.now_unix();
    for row in core
        .store
        .list_approvals(&reply.repo, params.issue, params.pr)
        .await?
    {
        if let Some(snapshot) = matching_approval(&row, &params, pinned_head.as_deref(), now) {
            let view = approval_view(&row, &snapshot.meta, snapshot.state);
            let due = retry_due(snapshot.state, &snapshot.meta, now);
            return Ok(reply.finish(Ok(ApprovalAction::Existing), view, due));
        }
    }
    let (record, meta) = new_approval(&reply.repo, params, pinned_head, now)?;
    if !reply.dry_run {
        core.store.insert_approval(record.clone()).await?;
    }
    let view = approval_view(&record, &meta, ApprovalState::Pending);
    let due = retry_due(ApprovalState::Pending, &meta, now);
    Ok(reply.finish(Ok(ApprovalAction::Requested), view, due))
}

fn apply_approval_op(
    op: ApprovalLifecycleOp,
    record: &ApprovalRecord,
    pull: Option<&PullHeadSnapshot>,
    snapshot: &mut ApprovalSnapshot,
    now: i64,
) -> Result<ApprovalAction, &'static str> {
    use ApprovalLifecycleOp as Op;

    if op == Op::Check {
        return Ok(ApprovalAction::Checked);
    }
    if snapshot.state == ApprovalState::Expired {
        return Err("request-lapsed");
    }
    if snapshot.meta.action.active().is_none() {
        return Err("retired-action");
    }
    let (required_state, next_state, action, refusal) = match op {
        Op::Attempted | Op::Delivered => {
            if !retry_due(snapshot.state, &snapshot.meta, now) {
                return Err("push-not-due");
            }
            snapshot.meta.push_attempts = snapshot.meta.push_attempts.saturating_add(1);
            snapshot.meta.push_last_attempt_at = Some(now);
            if op == Op::Delivered {
                snapshot.meta.push_delivered_at = Some(now);
                return Ok(ApprovalAction::Delivered);
            }
            return Ok(ApprovalAction::Attempted);
        }
        Op::Authorize => (
            ApprovalState::Pending,
            ApprovalState::Authorized,
            ApprovalAction::Authorized,
            "request-already-used",
        ),
        Op::Execute => (
            ApprovalState::Authorized,
            ApprovalState::Executed,
            ApprovalAction::Executed,
            "request-not-authorized",
        ),
        Op::Check => unreachable!(),
    };
    if snapshot.state != required_state {
        return Err(refusal);
    }
    snapshot.meta.closed_at = Some(now);
    if let Some(reason) = check_pr_pin(&record.kind, record.pr, record.commit_sha.as_deref(), pull)
    {
        snapshot.state = ApprovalState::Expired;
        return Err(reason);
    }
    snapshot.state = next_state;
    Ok(action)
}

pub async fn handle_founder_approval_op(
    core: &DaemonCore,
    op: ApprovalLifecycleOp,
    params: FounderApprovalIdParams,
) -> ForemandResult<FounderApprovalResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    let id = params.id.trim();
    if id.is_empty() {
        return Err(ForemandError::InvalidParams(
            "approval id must not be empty".to_owned(),
        ));
    }
    let now = core.clock.now_unix();
    let reply = ApprovalReply {
        repo: repo.clone(),
        dry_run: params.dry_run,
        authority: None,
    };
    core.store
        .mutate_approval_record(id, &repo, params.dry_run, move |record, pull| {
            let Some(record) = record else {
                return Ok((reply.finish(Err("request-not-found"), None, false), None));
            };
            let mut snapshot = ApprovalSnapshot::read(&record, now)?;
            let outcome = apply_approval_op(op, &record, pull.as_ref(), &mut snapshot, now);
            let update = if op != ApprovalLifecycleOp::Check
                && (outcome.is_ok() || snapshot.state != snapshot.raw_state)
            {
                Some(ApprovalUpdate {
                    decision: snapshot.state.as_str().to_owned(),
                    decided_by: serde_json::to_string(&snapshot.meta)?,
                    commit_sha: record.commit_sha.clone(),
                })
            } else {
                None
            };
            let view = approval_view(&record, &snapshot.meta, snapshot.state);
            let due = retry_due(snapshot.state, &snapshot.meta, now);
            Ok((reply.finish(outcome, view, due), update))
        })
        .await?
}

pub async fn handle_founder_approval_list(
    core: &DaemonCore,
    params: FounderApprovalListParams,
) -> ForemandResult<FounderApprovalListResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let now = core.clock.now_unix();
    let approvals = core
        .store
        .list_approvals_filtered(repo.as_deref(), params.issue, params.pr)
        .await?
        .into_iter()
        .filter_map(|row| {
            let snapshot = ApprovalSnapshot::read(&row, now).ok()?;
            approval_view(&row, &snapshot.meta, snapshot.state)
        })
        .collect();
    Ok(FounderApprovalListResult { approvals })
}
