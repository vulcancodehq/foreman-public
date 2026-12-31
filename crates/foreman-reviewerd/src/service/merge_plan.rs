use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use foreman_contract::evidence::{
    PrCommit, failure_reasons, red_commit, red_commit_reasons, screens_reasons,
};
use foreman_git::{DiffTreeOptions, MirrorManager, RepoSlug};
use foreman_github::{PaginatedGetRequest, RequestOptions};
use foreman_protocol::{RpcError, RpcResponse};
use foreman_store::StoreResult;
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::lane_auth::{Caller, PullTarget};
use super::panel_owner::{approved_comparisons, comparison};
use super::review_panel::TrackVerdicts;
use super::{ReviewerService, job_status::serialize_result};
use crate::comparison::{
    ComparisonOutcome, JobComparisonAnchor, PerformanceBlockReason, PerformanceGateInput,
    PerformanceGateOutcome, PrComparisonSnapshot, combined_issues_block_digest,
    evaluate_performance_gate_with_decision,
};
use crate::panel_authority::{
    AggregatePanelState, PanelHeadAnchor, PanelPolicySnapshot, TrackHeadStatus, evaluate_panel,
};
use crate::performance::declaration_identity;
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_ROLES_FILE, ERR_STALE_PR,
    MergePlanParams, MergePlanResponse, parse_merge_plan_params,
};
use crate::store::{
    JobState, PRIMARY_REVIEWER, PanelHeadRecord, ReviewRoundRecord, ReviewTrackKey, ReviewVerdict,
    StoredPerformanceDecision,
};
use crate::workspace::DEFAULT_GIT_DIFF_TIMEOUT;

/// GitHub lists at most this many commits of a pull request and does not report a cut.
const GITHUB_PR_COMMITS_CAP: usize = 250;
const MAX_COMMIT_PATH_BYTES: usize = 4 * 1024 * 1024;

/// Why the required reviewers do not let the requested comparison be merged, the policy that names
/// them once it is decided, and their verdicts on it.
#[derive(Default)]
struct PanelJudgement {
    refusal: Option<&'static str>,
    policy: Option<PanelPolicySnapshot>,
    verdicts: TrackVerdicts,
}

impl ReviewerService {
    pub(super) async fn handle_merge_plan(
        &self,
        id: Uuid,
        caller: &Caller,
        params: Value,
    ) -> RpcResponse {
        let (parsed, slug) = match parse_merge_plan_params(params) {
            Ok(v) => v,
            Err(err) => return RpcResponse::err(id, err),
        };
        let target = PullTarget {
            repo: &parsed.repo,
            pr: parsed.pr,
            head: Some(&parsed.head_sha),
        };
        if let Err(err) = self.authorize_pull(caller, target).await {
            return RpcResponse::err(id, err);
        }
        let perf = match self.performance_for_merge(&parsed).await {
            Ok(perf) => perf,
            Err(error) => return RpcResponse::err(id, error),
        };
        let judged = match self.judge_panel(&parsed, &slug).await {
            Ok(judged) => judged,
            Err(e) => return RpcResponse::err(id, RpcError::new(ERR_INTERNAL, e.to_string())),
        };
        let PanelJudgement {
            refusal,
            policy,
            verdicts,
        } = judged;
        let panel = self
            .panel(&parsed.repo, parsed.pr, policy.as_ref())
            .summarize(&verdicts);
        let review_verdict = verdicts.get(PRIMARY_REVIEWER).copied();
        let mut reasons: Vec<_> = refusal.map(ToOwned::to_owned).into_iter().collect();
        if let PerformanceGateOutcome::Blocked { reasons: ref pr } = perf {
            reasons.extend(pr.iter().map(|r| format!("performance:{}", r.as_str())));
        }
        let body = match self.fetch_merge_plan_body(&parsed).await {
            Ok(body) => body,
            Err(error) => return RpcResponse::err(id, error),
        };
        reasons.extend(failure_reasons(
            body.as_deref(),
            &parsed.head_sha,
            parsed.evidence_repeat.unwrap_or_default(),
        ));
        match red_commit(body.as_deref(), parsed.red_commit_required) {
            Ok(Some(red)) => {
                let history = self
                    .fetch_red_commit_history(&parsed, &slug, &red)
                    .await
                    .inspect_err(|error| {
                        tracing::warn!(repo = %parsed.repo, pr = parsed.pr, %error, "could not read the PR commit history");
                    })
                    .ok();
                reasons.extend(red_commit_reasons(&red, history.as_deref()));
            }
            Ok(None) => {}
            Err(reason) => reasons.push(reason),
        }
        reasons.extend(screens_reasons(
            body.as_deref(),
            &parsed.repo,
            &parsed.screens,
        ));

        serialize_result(
            id,
            MergePlanResponse {
                repo: parsed.repo,
                pr: parsed.pr,
                head_sha: parsed.head_sha,
                arm: reasons.is_empty(),
                reasons,
                review_verdict,
                performance: perf,
                panel,
            },
        )
    }

    async fn fetch_merge_plan_body(
        &self,
        parsed: &MergePlanParams,
    ) -> Result<Option<String>, RpcError> {
        #[derive(Deserialize)]
        struct Head {
            sha: String,
        }
        #[derive(Deserialize)]
        struct PullEvidence {
            head: Head,
            body: Option<String>,
        }
        let token = self
            .broker
            .reviewer_token(&parsed.repo)
            .await
            .map_err(|error| RpcError::new(ERR_BROKER_ERROR, error.to_string()))?;
        let path = format!("/repos/{}/pulls/{}", parsed.repo, parsed.pr);
        let pull: PullEvidence = self
            .github
            .get(&token.token, &path, RequestOptions::default())
            .await
            .map_err(|error| RpcError::new(ERR_GITHUB_ERROR, error.to_string()))?;
        self.observe_pull_head(&parsed.repo, parsed.pr, &pull.head.sha);
        if !pull.head.sha.eq_ignore_ascii_case(&parsed.head_sha) {
            return Err(RpcError::new(
                ERR_STALE_PR,
                format!("PR #{} head changed before reading evidence", parsed.pr),
            ));
        }
        Ok(pull.body)
    }

    /// The PR's commits from base to head, with the paths of every non-merge commit up to `red`.
    async fn fetch_red_commit_history(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
        red: &str,
    ) -> Result<Vec<PrCommit>, String> {
        #[derive(Deserialize)]
        struct Commit {
            sha: String,
            parents: Vec<Parent>,
        }
        #[derive(Deserialize)]
        struct Parent {
            sha: String,
        }
        let token = self
            .broker
            .reviewer_token(&parsed.repo)
            .await
            .map_err(|error| error.to_string())?;
        let (commits, truncated) = self
            .github
            .get_paginated::<Commit>(
                &token.token,
                PaginatedGetRequest {
                    base_path: &format!("/repos/{}/pulls/{}/commits", parsed.repo, parsed.pr),
                    per_page: 100,
                    max_pages: GITHUB_PR_COMMITS_CAP.div_ceil(100),
                    options: RequestOptions::default(),
                },
            )
            .await
            .map_err(|error| error.to_string())?;
        if truncated || commits.len() >= GITHUB_PR_COMMITS_CAP {
            return Err("the commit list may be truncated".to_owned());
        }
        if commits.last().map(|commit| commit.sha.as_str()) != Some(parsed.head_sha.as_str()) {
            return Err("the commit list does not end at the PR head".to_owned());
        }
        let named = commits
            .iter()
            .position(|commit| commit.sha.starts_with(red));
        let mirror = match named {
            Some(_) => self
                .workspaces
                .ensure_commit_in_mirror(slug, parsed.pr, &parsed.head_sha, Some(&token.token))
                .await
                .map_err(|error| error.to_string())?,
            None => PathBuf::new(),
        };
        let mut history = Vec::with_capacity(commits.len());
        for (index, commit) in commits.into_iter().enumerate() {
            let paths = match commit.parents.as_slice() {
                [parent] if named.is_some_and(|named| index <= named) => {
                    Some(changed_paths(&mirror, &parent.sha, &commit.sha).await?)
                }
                _ => None,
            };
            history.push(PrCommit {
                parent_count: commit.parents.len(),
                sha: commit.sha,
                paths,
            });
        }
        Ok(history)
    }

    /// Identity of the default branch's `.github/foreman.yml` now, or `None` without a readable file.
    async fn trusted_declaration_identity(
        &self,
        parsed: &MergePlanParams,
    ) -> Result<Option<String>, RpcError> {
        let token = self
            .broker
            .reviewer_token(&parsed.repo)
            .await
            .map_err(|error| RpcError::new(ERR_BROKER_ERROR, error.to_string()))?;
        let yaml = self
            .fetch_default_branch_declaration(&token.token, &parsed.repo, &parsed.default_branch)
            .await
            .map_err(|error| RpcError::new(ERR_GITHUB_ERROR, error.to_string()))?;
        Ok(yaml.as_deref().map(declaration_identity))
    }

    async fn performance_for_merge(
        &self,
        parsed: &MergePlanParams,
    ) -> Result<PerformanceGateOutcome, RpcError> {
        let combined_digest = combined_issues_block_digest(&parsed.issues);
        let head_check_runs = if self.config.performance_app_id.is_some() {
            self.fetch_head_performance_check_runs(&parsed.repo, &parsed.head_sha)
                .await?
        } else {
            Vec::new()
        };
        let stored_decisions = self
            .store
            .performance_decisions(
                (&parsed.repo, parsed.pr),
                &parsed.head_sha,
                &combined_digest,
            )
            .await
            .map_err(|error| RpcError::new(ERR_INTERNAL, error.to_string()))?;
        let judged = !parsed.issues.is_empty()
            || head_check_runs
                .iter()
                .any(|run| run.app_id == self.config.performance_app_id)
            || !stored_decisions.is_empty();
        let declaration_identity = if judged {
            let expected = parsed.declaration_identity.as_ref();
            match self.trusted_declaration_identity(parsed).await? {
                Some(trusted) if expected.is_none_or(|identity| *identity == trusted) => trusted,
                _ => {
                    return Ok(PerformanceGateOutcome::Blocked {
                        reasons: vec![PerformanceBlockReason::DeclarationDiffers],
                    });
                }
            }
        } else {
            String::new()
        };
        let stored_decision = stored_decisions
            .iter()
            .find(|decision| decision.declaration_identity == declaration_identity)
            .or(stored_decisions.first());

        let (perf, matched_decision) =
            evaluate_performance_gate_with_decision(&PerformanceGateInput {
                repo: &parsed.repo,
                pr_number: parsed.pr,
                head_sha: &parsed.head_sha,
                base_ref_name: &parsed.base_ref_name,
                default_branch: &parsed.default_branch,
                declaration_identity: &declaration_identity,
                performance_app_id: self.config.performance_app_id,
                issues: &parsed.issues,
                head_check_runs: &head_check_runs,
                stored_decision,
            });

        if let Some(dec) = matched_decision {
            let decided_at = chrono::DateTime::parse_from_rfc3339(&dec.decided_at)
                .map(|dt| dt.timestamp())
                .unwrap_or_else(|_| self.clock.now_unix());
            let _ = self
                .store
                .upsert_performance_decision(StoredPerformanceDecision {
                    repo: parsed.repo.clone(),
                    pr_number: parsed.pr,
                    head_sha: parsed.head_sha.clone(),
                    declaration_identity: dec.declaration_identity,
                    block_digest: combined_digest,
                    verdict: dec.verdict.into(),
                    issues_json: serde_json::to_string(&dec.issues).unwrap_or_default(),
                    decided_at,
                    recorded_at: self.clock.now_unix(),
                })
                .await;
        }

        Ok(perf)
    }

    /// Judges the requested comparison by the policy in force and by the reviews of that comparison
    /// alone.
    async fn judge_panel(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
    ) -> StoreResult<PanelJudgement> {
        let token = self.broker.reviewer_token(&parsed.repo).await.ok();
        let token = token.as_ref().map(|token| &token.token);
        let requested = requested_comparison(parsed);
        let (anchor, policy) = match self.policy_of(slug, &requested, token).await {
            Ok(decided) => decided,
            Err(failure) => {
                let refusal = if failure.code == ERR_ROLES_FILE {
                    "review-policy-unavailable"
                } else {
                    "review-comparison-unverified"
                };
                return Ok(PanelJudgement {
                    refusal: Some(refusal),
                    ..PanelJudgement::default()
                });
            }
        };
        let panels = self
            .store
            .panel_heads_for_head(&parsed.repo, parsed.pr, &parsed.head_sha)
            .await?;
        let unrecorded = panels.is_empty();
        let record = panels.into_iter().find(|panel| panel.anchor == anchor);
        let (refusal, verdicts) = match record {
            Some(record) if record.policy.policy_rev != policy.policy_rev => {
                (Some("review-policy-changed"), TrackVerdicts::new())
            }
            Some(record) => {
                let statuses = self.store.summarize_panel_tracks(&record.anchor).await?;
                let refusal = self.record_refusal(parsed, slug, &record, &statuses).await;
                let verdicts = statuses
                    .into_iter()
                    .filter_map(|(id, status)| Some((id, status.verdict()?)))
                    .collect();
                (refusal, verdicts)
            }
            None if unrecorded && policy.tracks.len() == 1 && !policy.mode.workflow_checklist => {
                self.judge_unrecorded(parsed, slug, &anchor).await?
            }
            None => (Some("review-missing"), TrackVerdicts::new()),
        };
        Ok(PanelJudgement {
            refusal,
            policy: Some(policy),
            verdicts,
        })
    }

    async fn record_refusal(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
        record: &PanelHeadRecord,
        statuses: &BTreeMap<String, TrackHeadStatus>,
    ) -> Option<&'static str> {
        let decision = evaluate_panel(&record.policy.tracks, statuses);
        if let Some(refusal) = decision.merge_plan_refusal() {
            return Some(refusal);
        }
        if record.published_state != Some(AggregatePanelState::Approved) {
            return Some("review-check-unreconciled");
        }
        let Some(comparisons) = approved_comparisons(record, statuses) else {
            return Some("review-pending");
        };
        for (base_sha, base_ref_name) in comparisons {
            let approved = comparison(&record.anchor, base_sha, base_ref_name);
            let refusal = self.comparison_refusal(parsed, slug, approved).await;
            if refusal.is_some() {
                return refusal;
            }
        }
        None
    }

    /// Judges an ordinary head that was reviewed before panels were recorded by its only reviewer. A
    /// newer job that has not created its panel yet, or that failed before it could, refuses.
    async fn judge_unrecorded(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
        anchor: &PanelHeadAnchor,
    ) -> StoreResult<(Option<&'static str>, TrackVerdicts)> {
        let primary = ReviewTrackKey::primary(&parsed.repo, parsed.pr);
        let newest = self
            .store
            .latest_job_state_for_head(primary, &parsed.head_sha)
            .await?;
        let latest = self
            .store
            .latest_round_for_head(primary, &parsed.head_sha)
            .await?;
        let refusal = match newest {
            Some(state) if !state.is_terminal() => Some("review-pending"),
            Some(JobState::Completed) | None => {
                self.review_refusal(parsed, slug, latest.as_ref()).await
            }
            Some(_) => Some("review-failed-closed"),
        };
        let verdicts = latest
            .filter(|round| {
                let reviewed = &round.merge_base_sha;
                reviewed.eq_ignore_ascii_case(&anchor.merge_base_sha)
            })
            .map(|round| (PRIMARY_REVIEWER.to_owned(), round.verdict))
            .into_iter()
            .collect();
        Ok((refusal, verdicts))
    }

    async fn review_refusal(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
        round: Option<&ReviewRoundRecord>,
    ) -> Option<&'static str> {
        let Some(round) = round else {
            return Some("review-missing");
        };
        if !round.approves() {
            return Some(if round.verdict == ReviewVerdict::RequestChanges {
                "review-changes-requested"
            } else {
                "review-not-approved"
            });
        }
        let approved = JobComparisonAnchor {
            head_sha: round.head_sha.clone(),
            base_sha: round.base_sha.clone(),
            base_ref_name: round.base_ref_name.clone(),
            merge_base_sha: round.merge_base_sha.clone(),
        };
        self.comparison_refusal(parsed, slug, approved).await
    }

    async fn comparison_refusal(
        &self,
        parsed: &MergePlanParams,
        slug: &RepoSlug,
        approved: JobComparisonAnchor,
    ) -> Option<&'static str> {
        if approved.base_ref_name != parsed.base_ref_name {
            return Some("review-base-ref-changed");
        }
        let mirror_exists = self.workspaces.mirror_path(slug).join("HEAD").is_file();
        let base_changed = !approved.base_sha.eq_ignore_ascii_case(&parsed.base_sha);
        if !base_changed && !mirror_exists {
            return None;
        }
        let token = self.broker.reviewer_token(&parsed.repo).await.ok();
        let mirror = self
            .workspaces
            .ensure_commit_in_mirror(
                slug,
                parsed.pr,
                &parsed.base_sha,
                token.as_ref().map(|token| &token.token),
            )
            .await;
        let Ok(mirror) = mirror else {
            return Some("review-comparison-unverified");
        };

        let current = requested_comparison(parsed);
        match self.compare_commits(mirror, approved, current).await {
            Ok(ComparisonOutcome::Valid { .. }) => None,
            Ok(ComparisonOutcome::Stale(_)) => Some("review-comparison-stale"),
            Err(_) => Some("review-comparison-unverified"),
        }
    }
}

fn requested_comparison(parsed: &MergePlanParams) -> PrComparisonSnapshot {
    PrComparisonSnapshot {
        repo: parsed.repo.clone(),
        pr_number: parsed.pr,
        head_sha: parsed.head_sha.clone(),
        base_sha: parsed.base_sha.clone(),
        base_ref_name: parsed.base_ref_name.clone(),
    }
}

async fn changed_paths(mirror: &Path, parent: &str, sha: &str) -> Result<Vec<String>, String> {
    let (names, truncated) = MirrorManager::diff_tree(
        mirror,
        parent,
        sha,
        DiffTreeOptions {
            extra_args: &["-r", "-z", "--no-renames", "--name-only"],
            pathspecs: &[],
            max_stdout_bytes: MAX_COMMIT_PATH_BYTES,
            timeout: DEFAULT_GIT_DIFF_TIMEOUT,
        },
    )
    .await
    .map_err(|error| error.to_string())?;
    if truncated {
        return Err(format!("the changed paths of {sha} are truncated"));
    }
    Ok(String::from_utf8_lossy(&names)
        .split_terminator('\0')
        .map(str::to_owned)
        .collect())
}
