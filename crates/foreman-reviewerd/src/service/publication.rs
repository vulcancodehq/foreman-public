use std::collections::HashMap;

use secrecy::SecretString;
use serde_json::Value;
use tokio::sync::watch;

use super::github_ops::{place_findings, review_body, was_refused};
use super::job_lifecycle::{JobFailure, JobSuccess, check_not_cancelled, store_failed};
use super::review_panel::PanelResult;
use super::review_track::{PreparedReview, ReviewMaterials, ReviewRun};
use crate::rpc::{ERR_BROKER_ERROR, ERR_GITHUB_ERROR, ERR_INTERNAL};
use crate::store::{ReviewRoundRecord, ReviewVerdict, RoundPublication};

struct ReadyReview {
    token: SecretString,
    body: String,
    comments: Vec<Value>,
}

impl ReviewRun<'_> {
    pub(super) async fn publish(
        &self,
        inputs: &ReviewMaterials<'_>,
        result: PanelResult,
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<JobSuccess, JobFailure> {
        check_not_cancelled(cancel)?;
        let payload_json = serde_json::to_string(&result.payload)
            .map_err(|error| JobFailure::failed(ERR_INTERNAL, error.to_string()))?;
        let ready = self.stage(inputs, &result, cancel).await?;
        let (svc, params, job) = (self.svc, self.params, self.job);
        let track = self.track;
        let PanelResult {
            summary,
            settled,
            payload,
            ..
        } = result;
        let anchor = &inputs.prepared.anchor;
        let posted = svc
            .post_review(
                &ready.token,
                (&params.repo, params.pr),
                &anchor.head_sha,
                (
                    track.github_verdict(settled.verdict),
                    &ready.body,
                    &ready.comments,
                ),
            )
            .await;
        let review_url = match posted {
            Ok(url) => url,
            Err(error) => {
                if was_refused(&error) {
                    svc.store
                        .discard_round(&job.loop_id, job.round)
                        .await
                        .map_err(store_failed)?;
                }
                return Err(JobFailure::failed(ERR_GITHUB_ERROR, error.to_string()));
            }
        };
        let after_post = |failure: JobFailure| JobFailure {
            review_url: review_url.clone(),
            ..failure
        };
        svc.store
            .confirm_round(
                (&job.job_id, &job.loop_id, job.round),
                RoundPublication {
                    payload_json,
                    review_url: review_url.clone(),
                    resolutions: settled.resolutions,
                },
                svc.clock.now_unix(),
            )
            .await
            .map_err(store_failed)
            .map_err(after_post)?;

        let verdict = settled.verdict;
        let check_run_id = self
            .publish_verdict_check(&ready.token, inputs.prepared, verdict, &summary)
            .await
            .map_err(after_post)?;
        Ok(JobSuccess {
            verdict,
            summary,
            payload,
            review_url,
            check_run_id,
        })
    }

    async fn publish_verdict_check(
        &self,
        token: &SecretString,
        prepared: &PreparedReview,
        verdict: ReviewVerdict,
        summary: &str,
    ) -> Result<Option<u64>, JobFailure> {
        if !self.track.is_primary() {
            return Ok(None);
        }
        let repo = self.params.repo.as_str();
        let title = format!("Pair review round {}: {}", self.job.round, verdict.as_str());
        let output = (title.as_str(), summary);
        match prepared.check_run_id {
            Some(id) => self
                .svc
                .update_check(token, (repo, id), output, verdict.github_check_conclusion())
                .await
                .map(|()| Some(id)),
            None => {
                self.svc
                    .post_check(token, (repo, &prepared.anchor.head_sha), output, verdict)
                    .await
            }
        }
        .map_err(|error| JobFailure::failed(ERR_GITHUB_ERROR, error.to_string()))
    }

    async fn stage(
        &self,
        inputs: &ReviewMaterials<'_>,
        result: &PanelResult,
        cancel: &watch::Receiver<Option<String>>,
    ) -> Result<ReadyReview, JobFailure> {
        let ReviewRun {
            svc,
            params,
            job,
            slug,
            ..
        } = *self;
        let (setup, anchor) = (inputs.prepared, &inputs.prepared.anchor);
        let token = svc
            .broker
            .reviewer_token(&params.repo)
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .token;
        self.telemetry.protect(&token);
        let commentable = if result
            .settled
            .findings
            .iter()
            .any(|f| f.path.is_some() && f.line.is_some())
        {
            svc.fetch_commentable_lines(&token, &params.repo, anchor)
                .await
        } else {
            HashMap::new()
        };
        let current = svc
            .confirm_current_comparison(
                &token,
                (slug, params.pr),
                (&setup.workspace.mirror_path, anchor),
            )
            .await?;
        check_not_cancelled(cancel)?;
        svc.store
            .insert_round(ReviewRoundRecord {
                loop_id: job.loop_id.clone(),
                round: job.round,
                job_id: job.job_id.clone(),
                head_sha: anchor.head_sha.clone(),
                base_sha: current.base_sha,
                base_ref_name: anchor.base_ref_name.clone(),
                merge_base_sha: anchor.merge_base_sha.clone(),
                verdict: result.settled.verdict,
                findings: result.settled.findings.clone(),
                review_url: None,
                session_id: result.session_id.clone(),
                created_at: svc.clock.now_unix(),
            })
            .await
            .map_err(store_failed)?;

        let (comments, entries) = place_findings(&result.settled.findings, &commentable);
        let mode = result
            .payload
            .review_mode
            .as_ref()
            .map(|mode| format!("{mode}\n\n"))
            .unwrap_or_default();
        let body = review_body(
            &format!(
                "{} (round {}, verdict: {})",
                self.track.label(),
                job.round,
                result.settled.verdict.as_str()
            ),
            &result.summary,
            &entries,
            &format!(
                "{mode}{}\n\n{}",
                inputs.context.summary(),
                self.track.profile.attribution()
            ),
        );
        Ok(ReadyReview {
            token,
            body,
            comments,
        })
    }
}
