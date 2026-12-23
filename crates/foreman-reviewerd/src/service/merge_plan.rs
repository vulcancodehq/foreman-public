use foreman_contract::evidence::failure_reasons;
use foreman_git::RepoSlug;
use foreman_github::RequestOptions;
use foreman_protocol::{RpcError, RpcResponse};
use serde::Deserialize;
use serde_json::Value;
use uuid::Uuid;

use super::lane_auth::{Caller, PullTarget};
use super::{ReviewerService, job_status::serialize_result};
use crate::comparison::{
    ComparisonOutcome, JobComparisonAnchor, PerformanceGateInput, PerformanceGateOutcome,
    PrComparisonSnapshot, combined_issues_block_digest, evaluate_performance_gate_with_decision,
};
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_STALE_PR, MergePlanParams,
    MergePlanResponse, parse_merge_plan_params,
};
use crate::store::{ReviewRoundRecord, ReviewVerdict, StoredPerformanceDecision};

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
        let (latest_round, panel) = match self
            .panel(&parsed.repo, parsed.pr)
            .summarize(&self.store, &parsed.head_sha)
            .await
        {
            Ok(r) => r,
            Err(e) => return RpcResponse::err(id, RpcError::new(ERR_INTERNAL, e.to_string())),
        };
        let review_verdict = latest_round.as_ref().map(|round| round.verdict);
        let mut reasons: Vec<_> = self
            .review_refusal(&parsed, &slug, latest_round.as_ref())
            .await
            .map(ToOwned::to_owned)
            .into_iter()
            .collect();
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

    async fn performance_for_merge(
        &self,
        parsed: &MergePlanParams,
    ) -> Result<PerformanceGateOutcome, RpcError> {
        let combined_digest = combined_issues_block_digest(&parsed.issues);
        let stored_decision = self
            .store
            .get_performance_decision(
                (&parsed.repo, parsed.pr),
                &parsed.head_sha,
                (&parsed.declaration_identity, &combined_digest),
            )
            .await
            .map_err(|error| RpcError::new(ERR_INTERNAL, error.to_string()))?;
        let head_check_runs = if self.config.performance_app_id.is_some() {
            self.fetch_head_performance_check_runs(&parsed.repo, &parsed.head_sha)
                .await?
        } else {
            Vec::new()
        };

        let (perf, matched_decision) =
            evaluate_performance_gate_with_decision(&PerformanceGateInput {
                repo: &parsed.repo,
                pr_number: parsed.pr,
                head_sha: &parsed.head_sha,
                base_ref_name: &parsed.base_ref_name,
                default_branch: &parsed.default_branch,
                declaration_identity: &parsed.declaration_identity,
                performance_app_id: self.config.performance_app_id,
                issues: &parsed.issues,
                head_check_runs: &head_check_runs,
                stored_decision: stored_decision.as_ref(),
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
                    verdict: dec.verdict,
                    issues_json: serde_json::to_string(&dec.issues).unwrap_or_default(),
                    decided_at,
                    recorded_at: self.clock.now_unix(),
                })
                .await;
        }

        Ok(perf)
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
        if round.base_ref_name != parsed.base_ref_name {
            return Some("review-base-ref-changed");
        }
        let mirror_exists = self.workspaces.mirror_path(slug).join("HEAD").is_file();
        let base_changed = !round.base_sha.eq_ignore_ascii_case(&parsed.base_sha);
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

        let anchor = JobComparisonAnchor {
            head_sha: round.head_sha.clone(),
            base_sha: round.base_sha.clone(),
            base_ref_name: round.base_ref_name.clone(),
            merge_base_sha: round.merge_base_sha.clone(),
        };
        let current = PrComparisonSnapshot {
            repo: parsed.repo.clone(),
            pr_number: parsed.pr,
            head_sha: parsed.head_sha.clone(),
            base_sha: parsed.base_sha.clone(),
            base_ref_name: parsed.base_ref_name.clone(),
        };
        match self.compare_commits(mirror, anchor, current).await {
            Ok(ComparisonOutcome::Valid { .. }) => None,
            Ok(ComparisonOutcome::Stale(_)) => Some("review-comparison-stale"),
            Err(_) => Some("review-comparison-unverified"),
        }
    }
}
