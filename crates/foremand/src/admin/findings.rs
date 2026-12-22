use foreman_protocol::{
    FindingAction, FindingAddParams, FindingAddResult, FindingListParams, FindingListResult,
    FindingView,
};
use foreman_store::{FindingRecord, NewFinding, format_rfc3339_utc};

use super::{DispatchResult, Value, normalize_repo_slug};
use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::rpc_dispatch::call;

pub(super) async fn dispatch(core: &DaemonCore, op: &str, params: Value) -> DispatchResult {
    match op {
        "finding.add" => call!(op, params, handle_finding_add(core)),
        "finding.list" => call!(opt op, params, handle_finding_list(core)),
        _ => None,
    }
}

fn finding_view(rec: FindingRecord) -> FindingView {
    FindingView {
        id: rec.id,
        repo: rec.repo,
        issue: rec.issue,
        category: rec.category,
        message: rec.message,
        created_at: rec.created_at,
    }
}

pub async fn handle_finding_add(
    core: &DaemonCore,
    params: FindingAddParams,
) -> ForemandResult<FindingAddResult> {
    let repo = normalize_repo_slug(&params.repo)?;
    if params.issue == Some(0) {
        return Err(ForemandError::InvalidParams(
            "issue number must be positive".to_owned(),
        ));
    }
    let message = params.message.trim().to_owned();
    let category = params
        .category
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("general")
        .to_owned();

    if message.is_empty() || message.chars().count() > 500 {
        return Ok(FindingAddResult {
            repo,
            action: FindingAction::Refused,
            reasons: vec!["message must contain 1..=500 characters after trimming".to_owned()],
            finding: None,
        });
    }
    let inserted = core
        .store
        .insert_finding_if_unique(NewFinding {
            repo: repo.clone(),
            issue: params.issue,
            category,
            message,
            created_at: format_rfc3339_utc(core.clock.now_unix()),
        })
        .await?;
    match inserted {
        Some(rec) => Ok(FindingAddResult {
            repo,
            action: FindingAction::Recorded,
            reasons: Vec::new(),
            finding: Some(finding_view(rec)),
        }),
        None => Ok(FindingAddResult {
            repo,
            action: FindingAction::Refused,
            reasons: vec!["duplicate issue and message".to_owned()],
            finding: None,
        }),
    }
}

pub async fn handle_finding_list(
    core: &DaemonCore,
    params: FindingListParams,
) -> ForemandResult<FindingListResult> {
    let repo = params
        .repo
        .as_deref()
        .map(normalize_repo_slug)
        .transpose()?;
    if params.issue == Some(0) {
        return Err(ForemandError::InvalidParams(
            "issue number must be positive".to_owned(),
        ));
    }
    let rows = core
        .store
        .list_findings(repo.as_deref(), params.issue, params.limit)
        .await?;
    Ok(FindingListResult {
        findings: rows.into_iter().map(finding_view).collect(),
    })
}
