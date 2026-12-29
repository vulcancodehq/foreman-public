use foreman_protocol::{
    AlertAction, AlertChannel, AlertCheckParams, AlertDeliveredParams, AlertListParams,
    AlertListResult, AlertRecordParams, AlertResult, AlertView, HealthFailureKind,
};
use std::collections::HashSet;

use foreman_store::{AdminAlertWriteOutcome, AlertLifecycle, AlertRecord, format_rfc3339_utc};
use serde::{Deserialize, Serialize};

use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;
use crate::tracker_body::body_revision;

const ALERT_RETENTION_SECS: i64 = 30 * 86_400;
const ADMIN_ALERT_PREFIX: &str = "admin:";

impl DaemonCore {
    /// Returns the issues whose current body has an active `refine:<issue>:<revision>` alert.
    /// A coordinator records one when it gives up on drafting that revision.
    pub(crate) async fn exhausted_drafts<'a>(
        &self,
        repo: &str,
        body_of: impl Fn(u64) -> Option<&'a str>,
    ) -> ForemandResult<HashSet<u64>> {
        let prefix = format!("{ADMIN_ALERT_PREFIX}{repo}:refine:");
        let now = self.clock.now_unix();
        let alerts = (self.store)
            .list_alerts_by_prefix(Some(repo), &prefix, false)
            .await?;
        Ok(alerts
            .iter()
            .filter(|alert| now.saturating_sub(alert.created_at) < ALERT_RETENTION_SECS)
            .filter_map(|alert| alert.fingerprint.strip_prefix(&prefix)?.split_once(':'))
            .filter_map(|(issue, revision)| Some((issue.parse().ok()?, revision)))
            .filter(|(issue, revision)| {
                body_of(*issue).is_some_and(|body| body_revision(body) == *revision)
            })
            .map(|(issue, _)| issue)
            .collect())
    }
}

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "alert.record" => call!(op, params, handle_alert_record(core)),
        "alert.check" => call!(op, params, handle_alert_check(core)),
        "alert.delivered" => call!(op, params, handle_alert_delivered(core)),
        "alert.list" => call!(opt op, params, handle_alert_list(core)),
        _ => None,
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredAdminAlert {
    key: String,
    channel: AlertChannel,
    message: String,
}

fn validate_alert_key(key: &str) -> ForemandResult<()> {
    if key.trim().is_empty()
        || key.len() > 200
        || key
            .chars()
            .any(|c| (c as u32) < 32 || (127..=159).contains(&(c as u32)))
    {
        return Err(ForemandError::InvalidParams(
            "alert key must be non-blank, <= 200 chars, with no control characters".to_owned(),
        ));
    }
    Ok(())
}

fn parse_stored_alert(rec: &AlertRecord) -> Option<AlertView> {
    let p: StoredAdminAlert = serde_json::from_str(&rec.checks_json).ok()?;
    Some(AlertView {
        repo: rec.repo.clone(),
        key: p.key,
        channel: p.channel,
        message: p.message,
        sent_at: format_rfc3339_utc(rec.created_at),
        resolved_at: rec.resolved_at.map(format_rfc3339_utc),
    })
}

fn duplicate_alert(
    repo: String,
    key: String,
    dry_run: bool,
    existing: &AlertRecord,
) -> AlertResult {
    AlertResult {
        repo,
        key,
        action: AlertAction::Duplicate,
        channel: parse_stored_alert(existing).map(|view| view.channel),
        dry_run,
        sent_at: Some(format_rfc3339_utc(existing.created_at)),
        reason: None,
    }
}

async fn write_admin_alert(
    core: &DaemonCore,
    repo: String,
    payload: StoredAdminAlert,
    action: AlertAction,
    dry_run: bool,
) -> ForemandResult<AlertResult> {
    let now = core.clock.now_unix();
    let rec = AlertRecord {
        fingerprint: format!("{ADMIN_ALERT_PREFIX}{repo}:{}", payload.key),
        repo: repo.clone(),
        lifecycle: AlertLifecycle::Health,
        kind: HealthFailureKind::Infrastructure,
        commit_sha: String::new(),
        checks_json: serde_json::to_string(&payload)?,
        truncated: false,
        resolved_at: None,
        created_at: now,
        updated_at: now,
    };
    let StoredAdminAlert { key, channel, .. } = payload;
    match core
        .store
        .record_admin_alert_atomic(rec, now, ALERT_RETENTION_SECS, dry_run)
        .await?
    {
        AdminAlertWriteOutcome::Duplicate(existing) => {
            Ok(duplicate_alert(repo, key, dry_run, &existing))
        }
        AdminAlertWriteOutcome::DryRun => Ok(AlertResult {
            repo,
            key,
            action,
            channel: Some(channel),
            dry_run: true,
            sent_at: None,
            reason: Some(format!("would record {action} alert")),
        }),
        AdminAlertWriteOutcome::Recorded(saved) => Ok(AlertResult {
            repo,
            key,
            action,
            channel: Some(channel),
            dry_run: false,
            sent_at: Some(format_rfc3339_utc(saved.created_at)),
            reason: None,
        }),
    }
}

pub async fn handle_alert_check(
    core: &DaemonCore,
    params: AlertCheckParams,
) -> ForemandResult<AlertResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    validate_alert_key(&params.key)?;
    let fp = format!("{ADMIN_ALERT_PREFIX}{repo}:{}", params.key);
    let now = core.clock.now_unix();
    if let Some(existing) = core.store.get_alert(&fp).await?
        && existing.resolved_at.is_none()
        && now.saturating_sub(existing.created_at) < ALERT_RETENTION_SECS
    {
        return Ok(duplicate_alert(repo, params.key, false, &existing));
    }
    Ok(AlertResult {
        repo,
        key: params.key,
        action: AlertAction::New,
        channel: None,
        dry_run: false,
        sent_at: None,
        reason: None,
    })
}

pub async fn handle_alert_record(
    core: &DaemonCore,
    params: AlertRecordParams,
) -> ForemandResult<AlertResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    validate_alert_key(&params.key)?;
    if params.message.trim().is_empty()
        || format!("[foreman] {}", params.message).chars().count() > 4096
    {
        return Err(ForemandError::InvalidParams(
            "alert message must be non-empty and <= 4096 prefixed chars".to_owned(),
        ));
    }
    write_admin_alert(
        core,
        repo,
        StoredAdminAlert {
            key: params.key,
            message: params.message,
            channel: params.channel.unwrap_or(AlertChannel::Local),
        },
        AlertAction::Recorded,
        params.dry_run,
    )
    .await
}

pub async fn handle_alert_delivered(
    core: &DaemonCore,
    params: AlertDeliveredParams,
) -> ForemandResult<AlertResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    validate_alert_key(&params.key)?;
    write_admin_alert(
        core,
        repo,
        StoredAdminAlert {
            key: params.key,
            message: String::new(),
            channel: params.channel,
        },
        AlertAction::Delivered,
        params.dry_run,
    )
    .await
}

pub async fn handle_alert_list(
    core: &DaemonCore,
    params: AlertListParams,
) -> ForemandResult<AlertListResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    let now = core.clock.now_unix();
    let rows = core
        .store
        .list_alerts_by_prefix(repo.as_deref(), ADMIN_ALERT_PREFIX, params.include_resolved)
        .await?;
    let alerts = rows
        .iter()
        .filter(|r| {
            params.include_resolved || now.saturating_sub(r.created_at) < ALERT_RETENTION_SECS
        })
        .filter_map(parse_stored_alert)
        .collect();
    Ok(AlertListResult { alerts })
}
