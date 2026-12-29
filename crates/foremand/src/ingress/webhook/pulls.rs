use foreman_git::{ConflictCandidate, validate_commit_sha, validate_git_ref};
use foreman_store::{PullRecord, RepoRecord, format_rfc3339_utc};
use serde_json::{Value, json};
use tracing::info;

use crate::error::ForemandResult;
use crate::snapshot_builder::extract_closing_issues;

use super::super::DeltaPullMergeState;
use super::super::engine::{HeadObservation, PullTransition, PullUpdate, VisualQaInputs};
use super::super::visual_qa::{PullPass, VisualQaTrigger, reconcile_pull_visual_qa};
use super::wire::{FieldPatch, WhChanges, WhGitRef, WhPayload, WhPullRequest, parse_rfc3339_opt};
use super::{ObservedPull, SyncContext, WebhookOutcome, is_stale_default_sha, is_zero_sha, skip};

pub(super) struct PullEventLog {
    pr: Option<u64>,
    action: Option<String>,
    arrived_at: i64,
    event_updated_at: Option<String>,
}

impl PullEventLog {
    pub(super) fn new(payload: &WhPayload, arrived_at: i64) -> Self {
        let pull = payload.pull_request.0.as_ref();
        Self {
            pr: pull.and_then(|pull| pull.number.0),
            action: payload.action.0.clone(),
            arrived_at,
            event_updated_at: pull.and_then(|pull| pull.updated_at.0.clone()),
        }
    }

    pub(super) fn record(self, repo: &str, result: &ForemandResult<WebhookOutcome>) {
        let (outcome, reason, stored_at) = match result {
            Ok(done) => match done.detail["skipped"].as_str() {
                Some(reason) => ("skipped", Some(reason.to_owned()), done.stored_updated_at),
                None => ("applied", None, done.stored_updated_at),
            },
            Err(error) => ("failed", Some(error.to_string()), None),
        };
        info!(
            repo,
            pr = self.pr,
            action = self.action,
            arrived_at = format_rfc3339_utc(self.arrived_at),
            outcome,
            reason,
            event_updated_at = self.event_updated_at,
            stored_updated_at = stored_at.map(format_rfc3339_utc),
            "pull request event"
        );
    }
}

pub(super) async fn handle_pull_request(
    ctx: &SyncContext,
    repo_rec: &RepoRecord,
    ev: WhPayload,
) -> ForemandResult<WebhookOutcome> {
    let action = ev.action.0.as_deref().unwrap_or("");
    let Some(pull) = ev.pull_request.0.as_ref() else {
        return skip("missing_pull_request").map(Into::into);
    };
    let Some(pr_number) = pull.number.0.filter(|&number| number > 0) else {
        return skip("invalid_pr_number").map(Into::into);
    };
    let repo = repo_rec.repo.as_str();
    let patch = match PullPatch::new(pull, &ev, action) {
        Ok(patch) => patch,
        Err(reason) => return skip(reason).map(Into::into),
    };
    let merged = patch.merged;
    let mut stored_updated_at = None;
    let tracker = ctx.tracker();
    let transition = match tracker
        .apply_pull(repo, pr_number, |previous, head_observed_at| {
            stored_updated_at = previous.map(|pull| pull.updated_at);
            patch.apply(previous, head_observed_at)
        })
        .await?
    {
        Ok(transition) => transition,
        Err(reason) => {
            return Ok(WebhookOutcome {
                stored_updated_at,
                ..skip(reason)?.into()
            });
        }
    };
    let targets_default = transition.targets(&repo_rec.default_branch);
    let settled = if merged && action == "closed" {
        Some(ctx.lifecycle.verify_ingested_pulls(repo).await)
    } else {
        None
    };
    let conflict_checked = refresh_open_pull(ctx, repo_rec, pr_number, action, &transition).await?;
    let head_sha = transition.head_sha;
    let state = transition.state;

    let detail = if action == "closed" {
        if let Some(settled) = settled {
            let merge_sha = pull
                .merge_commit_sha
                .0
                .as_deref()
                .and_then(valid_nonzero_sha);
            follow_merge(ctx, repo, merge_sha, targets_default).await?;
            let verified = settled?.verified.len();
            json!({"pr_number": pr_number, "merged": true, "verified_lanes": verified})
        } else {
            let retired = ctx
                .lifecycle
                .retire_closed_pr_lanes(repo, pr_number, &head_sha)
                .await?;
            json!({"pr_number": pr_number, "merged": false, "retired_lanes": retired.len()})
        }
    } else {
        json!({"pr_number": pr_number, "action": action, "state": state, "conflict_checked": conflict_checked})
    };
    let merge_state = match transition.head_observation {
        HeadObservation::LateSynchronize(_) => None,
        _ => merge_state(pull, pr_number),
    };
    Ok(WebhookOutcome {
        detail,
        pull: Some(ObservedPull {
            number: pr_number,
            merge_state,
        }),
        stored_updated_at,
    })
}

fn valid_nonzero_sha(raw: &str) -> Option<String> {
    validate_commit_sha(raw)
        .ok()
        .filter(|sha| !is_zero_sha(sha))
}

fn merge_state(pull: &WhPullRequest, number: u64) -> Option<DeltaPullMergeState> {
    Some(DeltaPullMergeState {
        number,
        head_sha: sha(pull.head.0.as_ref()).ok()??,
        base_sha: sha(pull.base.0.as_ref()).ok()??,
        status: pull.mergeable_state.0.clone()?,
    })
}

struct PullPatch<'a> {
    pull: &'a WhPullRequest,
    action: &'a str,
    state: String,
    merged: bool,
    head_sha: Option<String>,
    before_sha: Option<String>,
    base_sha: Option<String>,
    previous_base_ref: Option<String>,
    updated_at: i64,
}

impl<'a> PullPatch<'a> {
    fn new(
        pull: &'a WhPullRequest,
        event: &WhPayload,
        action: &'a str,
    ) -> Result<Self, &'static str> {
        let mut head_sha = sha(pull.head.0.as_ref()).map_err(|()| "invalid_head_sha")?;
        if head_sha.as_deref().is_some_and(is_zero_sha) {
            return Err("invalid_head_sha");
        }
        let before_sha = if action == "synchronize" {
            let after_sha = match &event.after {
                FieldPatch::Present(raw) => valid_nonzero_sha(raw),
                _ => None,
            };
            let after_matches = matches!(event.after, FieldPatch::Absent)
                || after_sha
                    .as_ref()
                    .is_some_and(|after| head_sha.as_ref().is_none_or(|head| head == after));
            head_sha = head_sha.or(after_sha);
            event
                .before
                .0
                .as_deref()
                .filter(|_| after_matches)
                .and_then(valid_nonzero_sha)
        } else {
            None
        };
        let base_sha = sha(pull.base.0.as_ref()).map_err(|()| "invalid_base_sha")?;
        if let Some(head_ref) = ref_name(pull.head.0.as_ref())
            && validate_git_ref(head_ref).is_err()
        {
            return Err("invalid_head_ref");
        }
        let merged = pull.merged.0.unwrap_or(false);
        let state = if merged {
            "merged".into()
        } else {
            pull.state
                .0
                .as_deref()
                .unwrap_or("open")
                .to_ascii_lowercase()
        };
        let previous_base_ref = if action == "edited" {
            event
                .changes
                .0
                .as_ref()
                .and_then(previous_ref)
                .or_else(|| pull.changes.0.as_ref().and_then(previous_ref))
                .map(ToOwned::to_owned)
        } else {
            None
        };
        Ok(Self {
            pull,
            action,
            state,
            merged,
            head_sha,
            before_sha,
            base_sha,
            previous_base_ref,
            updated_at: parse_rfc3339_opt(pull.updated_at.0.as_deref()).unwrap_or_default(),
        })
    }

    fn apply(
        self,
        previous: Option<&PullRecord>,
        head_observed_at: Option<i64>,
    ) -> Result<PullUpdate, &'static str> {
        if let Some(previous) = previous {
            if previous.state.eq_ignore_ascii_case("merged") && !self.merged {
                return Err("stale_event_for_merged_pr");
            }
            if self.updated_at < previous.updated_at {
                let recorded = previous.state.eq_ignore_ascii_case(&self.state);
                if recorded && self.action == "closed" {
                    return Ok(PullUpdate {
                        base_ref: ref_name(self.pull.base.0.as_ref()).map(ToOwned::to_owned),
                        ..unchanged(previous)
                    });
                }
                if recorded || !self.merged {
                    return self.apply_late_synchronize(previous, head_observed_at);
                }
            }
        }
        let allow_head_move = matches!(self.action, "opened" | "synchronize" | "reopened")
            || previous.is_none_or(|pr| pr.head_sha.is_empty());
        let head_observation = if allow_head_move && self.head_sha.is_some() {
            HeadObservation::Observed
        } else {
            HeadObservation::Metadata
        };
        let prior_head = previous.map(|pr| pr.head_sha.clone());
        let head_sha = if allow_head_move {
            self.head_sha.or(prior_head)
        } else {
            prior_head.or(self.head_sha)
        }
        .unwrap_or_default();
        let base_sha = self
            .base_sha
            .or_else(|| previous.map(|pr| pr.base_sha.clone()))
            .unwrap_or_default();
        let branch = ref_name(self.pull.head.0.as_ref())
            .map(ToOwned::to_owned)
            .or_else(|| previous.map(|pr| pr.branch.clone()))
            .unwrap_or_default();
        Ok(PullUpdate {
            head_sha,
            head_observation,
            base_sha,
            branch,
            state: self.state,
            base_ref: ref_name(self.pull.base.0.as_ref()).map(ToOwned::to_owned),
            previous_base_ref: self.previous_base_ref,
            draft: self
                .pull
                .draft
                .0
                .or_else(|| previous.map(|pr| pr.draft))
                .unwrap_or(false),
            auto_merge: auto_merge(self.action, &self.pull.auto_merge, previous),
            closing_issues: closing_issues(&self.pull.body, previous),
            merge_sha: self
                .pull
                .merge_commit_sha
                .0
                .as_deref()
                .filter(|_| self.merged)
                .and_then(valid_nonzero_sha),
            updated_at: self.updated_at,
        })
    }

    fn apply_late_synchronize(
        self,
        previous: &PullRecord,
        head_observed_at: Option<i64>,
    ) -> Result<PullUpdate, &'static str> {
        if self.action == "synchronize"
            && previous.state.eq_ignore_ascii_case("open")
            && self.updated_at >= head_observed_at.unwrap_or(previous.updated_at)
            && !previous.head_sha.is_empty()
            && self
                .before_sha
                .as_deref()
                .is_some_and(|before| before.eq_ignore_ascii_case(&previous.head_sha))
            && let Some(head_sha) = self
                .head_sha
                .filter(|next| !next.eq_ignore_ascii_case(&previous.head_sha))
        {
            return Ok(PullUpdate {
                head_sha,
                head_observation: HeadObservation::LateSynchronize(self.updated_at),
                ..unchanged(previous)
            });
        }
        Err("stale_out_of_order_pr_event")
    }
}

fn unchanged(pull: &PullRecord) -> PullUpdate {
    PullUpdate {
        head_sha: pull.head_sha.clone(),
        head_observation: HeadObservation::Metadata,
        base_sha: pull.base_sha.clone(),
        branch: pull.branch.clone(),
        state: pull.state.clone(),
        base_ref: None,
        previous_base_ref: None,
        draft: pull.draft,
        auto_merge: pull.auto_merge,
        closing_issues: pull.closing_issues.clone(),
        merge_sha: None,
        updated_at: pull.updated_at,
    }
}

fn sha(reference: Option<&WhGitRef>) -> Result<Option<String>, ()> {
    reference
        .and_then(|r| r.sha.0.as_deref())
        .filter(|s| !s.is_empty())
        .map(|s| validate_commit_sha(s).map_err(|_| ()))
        .transpose()
}

fn ref_name(reference: Option<&WhGitRef>) -> Option<&str> {
    reference
        .and_then(|reference| reference.ref_name.0.as_deref())
        .filter(|name| !name.is_empty())
}

fn previous_ref(changes: &WhChanges) -> Option<&str> {
    changes
        .base
        .0
        .as_ref()?
        .base_ref
        .as_ref()?
        .get("from")?
        .as_str()
        .filter(|s| !s.is_empty())
}

fn auto_merge(action: &str, patch: &FieldPatch<Value>, previous: Option<&PullRecord>) -> bool {
    match action {
        "auto_merge_disabled" => false,
        "auto_merge_enabled" => true,
        _ => match patch {
            FieldPatch::Present(value) => value.as_bool() != Some(false),
            FieldPatch::Null => false,
            FieldPatch::Absent => previous.is_some_and(|pr| pr.auto_merge),
        },
    }
}

fn closing_issues(patch: &FieldPatch<String>, previous: Option<&PullRecord>) -> Vec<u64> {
    match patch {
        FieldPatch::Present(body) => extract_closing_issues(body),
        FieldPatch::Null => Vec::new(),
        FieldPatch::Absent => previous
            .map(|pr| pr.closing_issues.clone())
            .unwrap_or_default(),
    }
}

async fn refresh_open_pull(
    ctx: &SyncContext,
    record: &RepoRecord,
    pr_number: u64,
    action: &str,
    transition: &PullTransition,
) -> ForemandResult<bool> {
    let head_sha = &transition.head_sha;
    let open = transition.state.eq_ignore_ascii_case("open");
    let head_event = open && matches!(action, "synchronize" | "reopened");
    let check_conflicts = transition.needs_conflict_check
        || head_event
        || (open && (transition.base_sha_changed || action == "opened"));
    let start_visual_qa = head_event
        || match transition.visual_qa_inputs {
            VisualQaInputs::Unchanged => false,
            VisualQaInputs::Unlinked => action == "edited",
            VisualQaInputs::Changed => true,
        };
    let conflicts = async {
        if check_conflicts && transition.targets(&record.default_branch) {
            check_pull_conflicts(ctx, &record.repo, pr_number, head_sha).await
        } else {
            Ok(false)
        }
    };
    let visual_qa = async {
        if start_visual_qa {
            refresh_visual_qa(ctx, record, pr_number, head_sha).await;
        }
    };
    tokio::join!(conflicts, visual_qa).0
}

async fn refresh_visual_qa(ctx: &SyncContext, record: &RepoRecord, pr_number: u64, head_sha: &str) {
    let Some(syncer) = &ctx.delta_syncer else {
        return;
    };
    let repo = &record.repo;
    let files = syncer
        .refresh_pull_files(&ctx.core, repo, pr_number, head_sha)
        .await;
    let files = ctx
        .or_recover_later(
            repo,
            format_args!("reading the files of PR #{pr_number}"),
            files,
        )
        .flatten();
    let pass = PullPass {
        pr: pr_number,
        head: head_sha,
        trigger: VisualQaTrigger::PullUpdated(files),
    };
    reconcile_pull_visual_qa(ctx, record, pass).await;
}

async fn check_pull_conflicts(
    ctx: &SyncContext,
    repo: &str,
    pr_number: u64,
    head_sha: &str,
) -> ForemandResult<bool> {
    if head_sha.is_empty() {
        return Ok(false);
    }
    let record = ctx.core.store.get_repo(repo).await?;
    let Some(base_sha) = record.and_then(|record| record.default_sha) else {
        return Ok(false);
    };
    let candidates = vec![ConflictCandidate::new(pr_number, head_sha.to_owned())];
    let checked = ctx
        .run_conflict_check_for_candidates(repo, &base_sha, candidates)
        .await?;
    Ok(!checked.is_empty())
}

async fn follow_merge(
    ctx: &SyncContext,
    repo: &str,
    merge_sha: Option<String>,
    targets_default: bool,
) -> ForemandResult<()> {
    let store = &ctx.core.store;
    if let Some(sha) = merge_sha.as_deref().filter(|_| targets_default) {
        observe_merge_commit(ctx, repo, sha).await?;
    }
    let check_base = store
        .get_repo(repo)
        .await?
        .and_then(|r| r.default_sha)
        .or(merge_sha);
    if let Some(base) = check_base
        .as_deref()
        .filter(|sha| targets_default && !is_zero_sha(sha))
    {
        let checked = ctx.run_conflict_check_for_repo(repo, base).await;
        ctx.or_recover_later(repo, "checking conflicts after a merge", checked);
    }
    Ok(())
}

async fn observe_merge_commit(
    ctx: &SyncContext,
    repo: &str,
    merge_sha: &str,
) -> ForemandResult<()> {
    let core = &ctx.core;
    if let Some(record) = core.store.get_repo(repo).await? {
        ctx.mirror_default_head(&record, merge_sha).await;
    }
    let default = core.store.get_repo(repo).await?.and_then(|r| r.default_sha);
    if let Some(current) = default.as_deref()
        && is_stale_default_sha(ctx, repo, merge_sha, current).await?
    {
        return Ok(());
    }
    let moved = core.update_repo_default_sha(repo, merge_sha).await;
    ctx.or_recover_later(repo, "moving the default branch to a merge", moved);
    let store = &core.store;
    let recorded = store.record_main_health_head_commit(repo, merge_sha).await;
    ctx.or_recover_later(repo, "recording the main head commit", recorded);
    Ok(())
}
