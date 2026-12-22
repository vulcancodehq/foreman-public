use foreman_git::RepoSlug;
use foreman_protocol::IssueRelationKind;
use foreman_store::{IssueRecord, IssueRelation};
use serde_json::{Value, json};

use crate::error::ForemandResult;

use super::wire::{FieldPatch, WhIssue, WhPayload, WhSubIssueRef, parse_rfc3339_opt};
use super::{SyncContext, skip};

async fn upsert_issue_from_payload(
    ctx: &SyncContext,
    repo: &str,
    obj: WhIssue,
    force_closed: bool,
) -> ForemandResult<Option<(u64, String)>> {
    let Some(number) = obj.number.0.filter(|&n| n > 0) else {
        return Ok(None);
    };
    let existing = ctx.core.store.get_issue(repo, number).await?;
    let state = if force_closed {
        "closed".to_owned()
    } else {
        obj.state
            .0
            .map(|s| s.to_ascii_lowercase())
            .or_else(|| existing.as_ref().map(|e| e.state.clone()))
            .unwrap_or_else(|| "open".to_owned())
    };
    let title = obj
        .title
        .0
        .or_else(|| existing.as_ref().map(|e| e.title.clone()))
        .unwrap_or_default();
    let body = match obj.body {
        FieldPatch::Present(s) => s,
        FieldPatch::Null => String::new(),
        FieldPatch::Absent => existing
            .as_ref()
            .map(|e| e.body.clone())
            .unwrap_or_default(),
    };
    let labels = obj
        .labels
        .0
        .map(|arr| {
            arr.into_iter()
                .filter_map(|l| l.0.and_then(|x| x.name.0))
                .collect()
        })
        .or_else(|| existing.as_ref().map(|e| e.labels.clone()))
        .unwrap_or_default();
    let milestone = match obj.milestone {
        FieldPatch::Null => None,
        FieldPatch::Present(ms) => ms.title.0,
        FieldPatch::Absent => existing.as_ref().and_then(|e| e.milestone.clone()),
    };
    let issue_type = match obj.issue_type {
        FieldPatch::Null => None,
        FieldPatch::Present(t) => t.name.0,
        FieldPatch::Absent => existing.as_ref().and_then(|e| e.issue_type.clone()),
    };
    let rec = IssueRecord {
        repo: repo.to_owned(),
        number,
        state: state.clone(),
        title,
        body,
        labels,
        milestone,
        issue_type,
        foreman_block_json: None,
        updated_at: parse_rfc3339_opt(obj.updated_at.0.as_deref())
            .unwrap_or_else(|| ctx.core.clock.now_unix()),
    };
    ctx.core.store.upsert_issue(rec).await?;
    Ok(Some((number, state)))
}

pub(super) async fn handle_issues(
    ctx: &SyncContext,
    repo: &str,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let force_closed = matches!(ev.action.0.as_deref(), Some("deleted" | "transferred"));
    let Some(obj) = ev.issue.0 else {
        return skip("missing_issue");
    };
    let Some((number, state)) = upsert_issue_from_payload(ctx, repo, obj, force_closed).await?
    else {
        return skip("invalid_issue_number");
    };
    Ok(json!({ "issue": number, "state": state }))
}

pub(super) async fn handle_issue_comment(
    ctx: &SyncContext,
    repo: &str,
    ev: WhPayload,
) -> ForemandResult<Value> {
    let Some(obj) = ev.issue.0 else {
        return skip("missing_issue");
    };
    if obj.pull_request.as_ref().is_some_and(|v| !v.is_null()) {
        return skip("pull_request_comment");
    }
    let Some((number, state)) = upsert_issue_from_payload(ctx, repo, obj, false).await? else {
        return skip("invalid_issue_number");
    };
    Ok(json!({ "issue": number, "state": state, "source": "issue_comment" }))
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
