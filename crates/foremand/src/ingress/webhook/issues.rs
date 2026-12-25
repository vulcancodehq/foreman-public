use std::sync::Arc;

use foreman_git::RepoSlug;
use foreman_protocol::{IssueRelationKind, LaneState};
use foreman_store::{IssueRecord, IssueRelation};
use serde_json::{Value, json};

use crate::error::ForemandResult;
use crate::github_gateway::{StoredIssue, store_issue_version};

use super::wire::{
    FieldPatch, Lenient, WhIssue, WhName, WhPayload, WhSubIssueRef, parse_rfc3339_opt,
};
use super::{SyncContext, skip};

fn merge_payload(
    repo: &str,
    number: u64,
    payload: &WhIssue,
    stored: Option<&IssueRecord>,
) -> IssueRecord {
    let names = |labels: &[Lenient<WhName>]| {
        labels
            .iter()
            .filter_map(|label| label.0.as_ref()?.name.0.clone())
            .collect()
    };
    IssueRecord {
        repo: repo.to_owned(),
        number,
        state: match &payload.state.0 {
            Some(state) => state.to_ascii_lowercase(),
            None => stored.map_or_else(|| "open".to_owned(), |issue| issue.state.clone()),
        },
        title: match &payload.title.0 {
            Some(title) => title.clone(),
            None => stored.map(|issue| issue.title.clone()).unwrap_or_default(),
        },
        body: match &payload.body {
            FieldPatch::Present(body) => body.clone(),
            FieldPatch::Null => String::new(),
            FieldPatch::Absent => stored.map(|issue| issue.body.clone()).unwrap_or_default(),
        },
        labels: match &payload.labels.0 {
            Some(labels) => names(labels),
            None => stored.map(|issue| issue.labels.clone()).unwrap_or_default(),
        },
        milestone: match &payload.milestone {
            FieldPatch::Present(milestone) => milestone.title.0.clone(),
            FieldPatch::Null => None,
            FieldPatch::Absent => stored.and_then(|issue| issue.milestone.clone()),
        },
        issue_type: match &payload.issue_type {
            FieldPatch::Present(issue_type) => issue_type.name.0.clone(),
            FieldPatch::Null => None,
            FieldPatch::Absent => stored.and_then(|issue| issue.issue_type.clone()),
        },
        foreman_block_json: None,
        updated_at: parse_rfc3339_opt(payload.updated_at.0.as_deref()).unwrap_or_default(),
    }
}

async fn store_payload(
    ctx: &SyncContext,
    repo: &str,
    payload: WhIssue,
    removed: bool,
) -> ForemandResult<Result<IssueRecord, &'static str>> {
    let Some(number) = payload.number.0.filter(|&n| n > 0) else {
        return Ok(Err("invalid_issue_number"));
    };
    let (repo_name, payload) = (repo.to_owned(), Arc::new(payload));
    let merge =
        move |stored: Option<&IssueRecord>| merge_payload(&repo_name, number, &payload, stored);
    if removed {
        let store = &ctx.core.store;
        let closed = store
            .overwrite_issue(repo, number, move |stored| {
                let last = merge(stored.as_ref());
                let newest = stored.filter(|stored| stored.updated_at > last.updated_at);
                IssueRecord {
                    state: "closed".to_owned(),
                    ..newest.unwrap_or(last)
                }
            })
            .await?;
        return Ok(Ok(closed));
    }
    Ok(
        match store_issue_version(&ctx.core, repo, number, merge).await? {
            StoredIssue::Current(issue) => Ok(issue),
            StoredIssue::Outdated(_) => Err("stale_out_of_order_issue_event"),
        },
    )
}

pub(super) async fn handle_issues(
    ctx: &SyncContext,
    repo: &str,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let action = ev.action.0.as_deref();
    let removed = matches!(action, Some("deleted" | "transferred"));
    let closes = removed || action == Some("closed");
    let Some(payload) = ev.issue.0 else {
        return skip("missing_issue");
    };
    match store_payload(ctx, repo, payload, removed).await? {
        Ok(issue) => {
            if closes && issue.state.eq_ignore_ascii_case("closed") {
                settle_closed_issue(ctx, repo, issue.number).await;
            }
            Ok(json!({ "issue": issue.number, "state": issue.state }))
        }
        Err(reason) => skip(reason),
    }
}

async fn settle_closed_issue(ctx: &SyncContext, repo: &str, issue: u64) {
    let settled = async {
        let lanes = ctx.core.store.list_lanes_for_issue(repo, issue).await?;
        if lanes
            .iter()
            .any(|lane| !matches!(lane.state, LaneState::Merged | LaneState::Retired))
        {
            ctx.lifecycle.verify_ingested_pulls(repo).await?;
        }
        ForemandResult::Ok(())
    };
    ctx.or_recover_later(repo, "settling lanes of a closed issue", settled.await);
}

pub(super) async fn handle_issue_comment(
    ctx: &SyncContext,
    repo: &str,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let Some(payload) = ev.issue.0 else {
        return skip("missing_issue");
    };
    if payload.pull_request.as_ref().is_some_and(|v| !v.is_null()) {
        return skip("pull_request_comment");
    }
    match store_payload(ctx, repo, payload, false).await? {
        Ok(issue) => {
            Ok(json!({ "issue": issue.number, "state": issue.state, "source": "issue_comment" }))
        }
        Err(reason) => skip(reason),
    }
}

fn sub_issue_repo_matches(obj: &WhSubIssueRef, expected_repo: &str) -> bool {
    if let Some(full) = obj
        .repository
        .0
        .as_ref()
        .and_then(|r| r.full_name.0.as_deref())
        .and_then(|raw| RepoSlug::parse(raw).ok())
    {
        return full
            .canonical()
            .as_str()
            .eq_ignore_ascii_case(expected_repo);
    }
    if let Some(url) = obj.repository_url.0.as_deref()
        && let Some((_, tail)) = url.rsplit_once("/repos/")
    {
        let slug = tail.trim_end_matches('/');
        return RepoSlug::parse(slug).is_ok_and(|parsed| {
            parsed
                .canonical()
                .as_str()
                .eq_ignore_ascii_case(expected_repo)
        });
    }
    true
}

pub(super) async fn handle_sub_issues(
    ctx: &SyncContext,
    repo: &str,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let action = ev.action.0.as_deref().unwrap_or("");
    let (Some(parent_obj), Some(sub_obj)) = (ev.parent_issue.0, ev.sub_issue.0) else {
        return skip("missing_sub_issue_numbers");
    };
    if !sub_issue_repo_matches(&parent_obj, repo) || !sub_issue_repo_matches(&sub_obj, repo) {
        return skip("cross_repository_sub_issue");
    }
    let (Some(parent), Some(child)) = (
        parent_obj.number.0.filter(|&n| n > 0),
        sub_obj.number.0.filter(|&n| n > 0),
    ) else {
        return skip("missing_sub_issue_numbers");
    };
    match action {
        "sub_issue_added" | "parent_issue_added" => {
            ctx.core
                .store
                .upsert_issue_relation(
                    repo,
                    IssueRelation {
                        parent_or_blocked: parent,
                        child_or_blocker: child,
                        kind: IssueRelationKind::SubIssue,
                    },
                )
                .await?;
            Ok(json!({ "parent": parent, "child": child, "action": action }))
        }
        "sub_issue_removed" | "parent_issue_removed" => {
            let removed = ctx
                .core
                .delete_issue_relation(repo, parent, child, IssueRelationKind::SubIssue)
                .await?;
            Ok(json!({ "parent": parent, "child": child, "action": action, "removed": removed }))
        }
        _ => Ok(json!({ "skipped": "unhandled_sub_issues_action", "action": action })),
    }
}
