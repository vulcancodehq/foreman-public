use std::str::FromStr;

use foreman_protocol::admin::{FounderNoticeAckParams, FounderNoticeAckResult};
use foreman_protocol::rpc::{NoticeAckParams, NoticeAckResult};
use foreman_protocol::{
    AuthorityCheckParams, AuthorityCheckResult, AuthorityDecisionKind, FounderNoticeAction,
    FounderNoticeCause, FounderNoticeListParams, FounderNoticeListResult,
    FounderNoticeRecordParams, FounderNoticeRecordResult, FounderNoticeView, NoticeKind, Recorded,
    RetiredFounderNoticeCause, is_sha40,
};
use foreman_store::{NoticeRecord, format_rfc3339_utc};
use sha2::{Digest, Sha256};

use super::authority::{format_covered_reason, handle_authority_check};
use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

const FOUNDER_NOTICE_PREFIX: &str = "founder-notice:";

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "founder_notice.record" => call!(op, params, handle_founder_notice_record(core)),
        "founder_notice.ack" => call!(op, params, handle_founder_notice_ack(core)),
        "founder_notice.list" => call!(opt op, params, handle_founder_notice_list(core)),
        "notice.ack" => call!(op, params, handle_notice_ack(core)),
        _ => None,
    }
}

fn is_founder_notice_id(notice_id: &str) -> bool {
    notice_id.starts_with(FOUNDER_NOTICE_PREFIX)
}

fn notice_to_founder_view(
    rec: &NoticeRecord,
    head: Option<String>,
    subject: Option<String>,
) -> Option<FounderNoticeView> {
    let rest = rec.notice_id.strip_prefix(FOUNDER_NOTICE_PREFIX)?;
    let raw_cause = rest.split_once(':')?.0;
    let cause = FounderNoticeCause::from_str(raw_cause)
        .map(Recorded::Active)
        .or_else(|_| RetiredFounderNoticeCause::from_str(raw_cause).map(Recorded::Retired))
        .ok()?;
    Some(FounderNoticeView {
        notice_id: rec.notice_id.clone(),
        repo: rec.repo.clone(),
        cause,
        message: rec.message.clone(),
        issue: rec.issue,
        pr: rec.pr,
        head,
        subject,
        acknowledged: rec.acknowledged,
        created_at: format_rfc3339_utc(rec.created_at),
        updated_at: format_rfc3339_utc(rec.updated_at),
    })
}

fn validate_notice(params: &FounderNoticeRecordParams) -> ForemandResult<()> {
    if params.message.trim().is_empty() || params.message.len() > 4096 {
        return Err(ForemandError::InvalidParams(
            "founder-notice message must be 1..=4096 chars".to_owned(),
        ));
    }
    if params.issue == Some(0) || params.pr == Some(0) {
        return Err(ForemandError::InvalidParams(
            "issue and pr numbers must be positive".to_owned(),
        ));
    }
    if params.head.as_deref().is_some_and(|h| !is_sha40(h)) {
        return Err(ForemandError::InvalidParams(
            "head must be a 40-char hex SHA".to_owned(),
        ));
    }
    Ok(())
}

async fn notice_authority(
    core: &DaemonCore,
    repo: &str,
    params: &FounderNoticeRecordParams,
) -> ForemandResult<Option<AuthorityCheckResult>> {
    if params.cause != FounderNoticeCause::BlockedStep {
        if params.action.is_some() {
            return Err(ForemandError::InvalidParams(
                "--action is only valid for blocked-step".to_owned(),
            ));
        }
        return Ok(None);
    }
    let action = params.action.ok_or_else(|| {
        ForemandError::InvalidParams("blocked-step requires --action <class>".to_owned())
    })?;
    if !action.is_reserved() && params.issue.is_none() {
        return Err(ForemandError::InvalidParams(
            "grantable action requires --issue".to_owned(),
        ));
    }
    handle_authority_check(
        core,
        AuthorityCheckParams {
            repo: repo.to_owned(),
            action,
            subject: params.issue,
            destination: None,
            environment: None,
            workload: None,
            staging_reason: None,
        },
    )
    .await
    .map(Some)
}

fn founder_notice_id(
    repo: &str,
    cause: FounderNoticeCause,
    (issue, pr): (Option<u64>, Option<u64>),
    head: Option<&str>,
    subject: Option<&str>,
) -> String {
    let cause = cause.as_str();
    let identity = format!("{repo}|{cause}|{issue:?}|{pr:?}|{head:?}|{subject:?}");
    let digest = format!("{:x}", Sha256::digest(identity.as_bytes()));
    format!("{FOUNDER_NOTICE_PREFIX}{cause}:{}", &digest[..24])
}

impl DaemonCore {
    /// The notice that `foreman founder-notice --cause main-ci-advisory` records for these keys.
    pub(crate) fn main_ci_advisory_id(
        repo: &str,
        head: Option<&str>,
        fingerprint: Option<&str>,
    ) -> String {
        let cause = FounderNoticeCause::MainCiAdvisory;
        founder_notice_id(repo, cause, (None, None), head, fingerprint)
    }
}

pub async fn handle_founder_notice_record(
    core: &DaemonCore,
    params: FounderNoticeRecordParams,
) -> ForemandResult<FounderNoticeRecordResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    validate_notice(&params)?;
    let authority = notice_authority(core, &repo, &params).await?;
    if let Some(check) = &authority
        && check.decision == AuthorityDecisionKind::Allow
    {
        return Ok(FounderNoticeRecordResult {
            repo,
            dry_run: params.dry_run,
            action: FounderNoticeAction::Refused,
            reason: Some(format_covered_reason(check)),
            notice: None,
            authority,
        });
    }
    let notice_id = founder_notice_id(
        &repo,
        params.cause,
        (params.issue, params.pr),
        params.head.as_deref(),
        params.subject.as_deref(),
    );
    if let Some(existing) = core.store.get_notice(&notice_id).await?
        && !existing.acknowledged
    {
        return Ok(FounderNoticeRecordResult {
            repo,
            dry_run: params.dry_run,
            action: FounderNoticeAction::Duplicate,
            reason: None,
            notice: notice_to_founder_view(&existing, params.head, params.subject),
            authority,
        });
    }
    let now = core.clock.now_unix();
    let kind = match params.cause {
        FounderNoticeCause::MainCiAdvisory => NoticeKind::Health,
        FounderNoticeCause::PrCleanDisarmed | FounderNoticeCause::BlockedStep => {
            NoticeKind::ActionRequired
        }
    };
    let rec = NoticeRecord {
        notice_id,
        repo: repo.clone(),
        kind,
        message: params.message.clone(),
        issue: params.issue,
        pr: params.pr,
        acknowledged: false,
        created_at: now,
        updated_at: now,
    };
    if !params.dry_run {
        core.persist_notice(rec.clone()).await?;
    }
    Ok(FounderNoticeRecordResult {
        repo,
        dry_run: params.dry_run,
        action: FounderNoticeAction::Recorded,
        reason: None,
        notice: notice_to_founder_view(&rec, params.head, params.subject),
        authority,
    })
}

pub async fn handle_founder_notice_ack(
    core: &DaemonCore,
    params: FounderNoticeAckParams,
) -> ForemandResult<FounderNoticeAckResult> {
    if !params.notice_id.trim().is_empty() && !is_founder_notice_id(&params.notice_id) {
        return Ok(FounderNoticeAckResult {
            notice_id: params.notice_id,
            acknowledged: false,
            dry_run: params.dry_run,
        });
    }
    handle_notice_ack(core, params).await
}

async fn handle_notice_ack(
    core: &DaemonCore,
    params: NoticeAckParams,
) -> ForemandResult<NoticeAckResult> {
    let NoticeAckParams { notice_id, dry_run } = params;
    if notice_id.trim().is_empty() {
        return Err(ForemandError::InvalidParams(
            "notice_id must not be blank".to_owned(),
        ));
    }
    let acknowledged = if dry_run {
        core.store
            .get_notice(&notice_id)
            .await?
            .is_some_and(|notice| !notice.acknowledged)
    } else {
        core.store
            .acknowledge_notice(&notice_id, core.clock.now_unix())
            .await?
    };
    Ok(NoticeAckResult {
        notice_id,
        acknowledged,
        dry_run,
    })
}

pub async fn handle_founder_notice_list(
    core: &DaemonCore,
    params: FounderNoticeListParams,
) -> ForemandResult<FounderNoticeListResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let rows = core
        .store
        .list_notices(repo.as_deref(), params.include_acknowledged)
        .await?;
    Ok(FounderNoticeListResult {
        notices: rows
            .iter()
            .filter_map(|r| notice_to_founder_view(r, None, None))
            .collect(),
    })
}
