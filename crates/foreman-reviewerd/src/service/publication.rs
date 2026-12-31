use std::collections::HashMap;

use foreman_protocol::events::ReviewLoopMetadata;
use secrecy::SecretString;
use serde_json::Value;
use tokio::sync::watch;

use super::github_ops::{place_findings, review_body, was_refused};
use super::job_lifecycle::{JobFailure, JobSuccess, check_not_cancelled, store_failed};
use super::review_panel::PanelResult;
use super::review_track::{ReviewMaterials, ReviewRun};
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

        Ok(JobSuccess {
            verdict: settled.verdict,
            summary,
            payload,
            review_url,
        })
    }

    /// Ends the review body, with the loop metadata on the last line.
    fn signature(&self, result: &PanelResult) -> String {
        let attribution = self.track.profile.attribution();
        let verdict = self.track.github_verdict(result.settled.verdict);
        let decision = result.payload.decision.as_ref();
        let marker = decision
            .filter(|_| verdict == ReviewVerdict::RequestChanges)
            .and_then(|decision| {
                ReviewLoopMetadata {
                    changed_lines: result.payload.changed_lines,
                    diff_growth: decision.diff_growth,
                    oscillation_warning: decision.oscillation_warning.clone(),
                }
                .marker()
            });
        match marker {
            Some(marker) => format!("{attribution}\n\n{marker}"),
            None => attribution,
        }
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
        let findings = &result.settled.findings;
        let commentable = if findings
            .iter()
            .any(|f| f.severity.requests_changes() && f.path.is_some() && f.line.is_some())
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
                findings: findings.clone(),
                review_url: None,
                session_id: result.session_id.clone(),
                created_at: svc.clock.now_unix(),
            })
            .await
            .map_err(store_failed)?;

        let placed = place_findings(findings, &commentable);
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
            &placed.unplaced,
            &placed.advisories,
            &format!(
                "{mode}{}\n\n{}",
                inputs.context.summary(),
                self.signature(result)
            ),
        );
        Ok(ReadyReview {
            token,
            body,
            comments: placed.comments,
        })
    }
}
