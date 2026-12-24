use std::collections::HashMap;
use std::path::Path;

use foreman_protocol::observability::ReviewPhase;
use secrecy::SecretString;
use tokio::sync::watch;

use super::{Discussion, DiscussionWorkspace, ReviewerService, workspace_failed};
use crate::backend::{BackendError, Question, ReviewBackendOutput};
use crate::context::ReviewContext;
use crate::prompt::{Blocks, build_discuss_prompt};
use crate::rpc::{ERR_BROKER_ERROR, ERR_GITHUB_ERROR};
use crate::service::job_lifecycle::{JobFailure, JobRun, map_backend_failure, run_cancellable};
use crate::store::AdmittedDiscussJob;
use crate::workspace::{DEFAULT_GIT_DIFF_TIMEOUT, DEFAULT_MAX_DIFF_BYTES};

impl ReviewerService {
    pub(super) async fn ask_discussion(
        &self,
        discussion: &Discussion<'_>,
        ready: &DiscussionWorkspace,
        run: &JobRun,
    ) -> Result<ReviewBackendOutput, JobFailure> {
        let params = discussion.params;
        let AdmittedDiscussJob {
            round_record,
            finding,
            existing_turns,
            ..
        } = discussion.admitted;
        let mut cancel = run.cancel_rx.clone();
        let credential_env = self
            .broker
            .reviewer_credential()
            .await
            .map_err(|error| JobFailure::failed(ERR_BROKER_ERROR, error.to_string()))?
            .env;
        discussion.telemetry.protect_all(&credential_env);
        discussion.telemetry.enter(ReviewPhase::Backend).await;
        if let Some(session) = &round_record.session_id
            && let Some(out) = self
                .resume_discussion(
                    discussion,
                    &ready.workspace.path,
                    session,
                    (&credential_env, &cancel),
                )
                .await?
        {
            return Ok(out);
        }

        discussion.telemetry.enter(ReviewPhase::ContextFetch).await;
        let context = run_cancellable(
            &mut cancel,
            ReviewContext::fetch(&self.github, &ready.token, &params.repo, params.pr),
            |error| JobFailure::failed(ERR_GITHUB_ERROR, error.to_string()),
        )
        .await?;
        discussion.telemetry.enter(ReviewPhase::WorkspacePrep).await;
        let diff = run_cancellable(
            &mut cancel,
            self.workspaces.compute_diff_summary(
                &ready.workspace.mirror_path,
                (&ready.anchor.merge_base_sha, &ready.anchor.head_sha),
                DEFAULT_MAX_DIFF_BYTES,
                DEFAULT_GIT_DIFF_TIMEOUT,
            ),
            workspace_failed,
        )
        .await?;
        let tracked_files = self
            .review_tracked_files(discussion.track, &ready.workspace, &mut cancel)
            .await?;
        let prompt = build_discuss_prompt(
            params,
            round_record,
            finding,
            existing_turns,
            Some((&context, &diff)),
        )
        .with_tracked_files(tracked_files.as_ref());
        discussion.telemetry.enter(ReviewPhase::Backend).await;
        self.run_discussion(
            discussion,
            &ready.workspace.path,
            (prompt, None),
            (&credential_env, &cancel),
        )
        .await
        .map_err(|error| map_backend_failure(error, &cancel))
    }

    async fn resume_discussion(
        &self,
        discussion: &Discussion<'_>,
        workspace: &Path,
        session: &str,
        (credential_env, cancel): (
            &HashMap<String, SecretString>,
            &watch::Receiver<Option<String>>,
        ),
    ) -> Result<Option<ReviewBackendOutput>, JobFailure> {
        let params = discussion.params;
        let AdmittedDiscussJob {
            job_id,
            round_record,
            finding,
            existing_turns,
        } = discussion.admitted;
        let prompt = build_discuss_prompt(params, round_record, finding, existing_turns, None);
        let reason = match self
            .run_discussion(
                discussion,
                workspace,
                (prompt, Some(session.to_owned())),
                (credential_env, cancel),
            )
            .await
        {
            Ok(out) if out.session_id.as_deref() == Some(session) => return Ok(Some(out)),
            Ok(out) => format!("session {:?} answered instead", out.session_id),
            Err(BackendError::NonZeroExit {
                status: Some(status),
                ..
            }) => {
                format!("resuming exited with status {status}")
            }
            Err(error) => return Err(map_backend_failure(error, cancel)),
        };
        tracing::warn!(%job_id, %session, %reason, "asking a fresh discussion session");
        Ok(None)
    }

    async fn run_discussion(
        &self,
        discussion: &Discussion<'_>,
        workspace_dir: &Path,
        (prompt, session): (Blocks<'_>, Option<String>),
        (credentials, cancel): (
            &HashMap<String, SecretString>,
            &watch::Receiver<Option<String>>,
        ),
    ) -> Result<ReviewBackendOutput, BackendError> {
        let request = self.backend_request(
            (
                discussion.track,
                discussion.admitted.job_id.clone(),
                Question::Discussion,
            ),
            workspace_dir,
            (prompt, session),
            (
                credentials.clone(),
                discussion.telemetry.invocation("discussion"),
            ),
        );
        self.execute_backend(request, cancel).await
    }
}
