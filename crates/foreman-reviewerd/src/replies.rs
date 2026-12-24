//! Answers earlier findings on the PR: in the finding's inline thread, or in a PR comment when it has
//! none.

use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::Duration;

use chrono::DateTime;
use foreman_github::{GitHubClient, GitHubError, RequestOptions};
use secrecy::SecretString;
use serde::Deserialize;
use serde_json::{Value, json};

use crate::context::clip_middle;
use crate::service::ReviewerService;
use crate::service::github_ops::{
    MAX_GITHUB_TEXT_BYTES, MAX_TITLE_BYTES, clip, finding_marker, was_refused,
};
use crate::store::{FindingResolution, JobWithPendingReplies, PendingReply, ReplyOutcome};

const PAGE: usize = 100;
const MAX_COMMENT_PAGES: usize = 20;

/// How often a search may start again because the comments changed under it.
const MAX_SEARCHES: usize = 5;

/// How far GitHub's clock may be behind this host's.
const CLOCK_SKEW_SECS: i64 = 3_600;

/// What a posted reply holds beside the reviewer's text and the finding's title.
const FRAME_BYTES: usize = 1_000;

#[derive(Deserialize)]
struct Comment {
    id: u64,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    in_reply_to_id: Option<u64>,
}

/// Posts the replies of one PR.
pub struct PullReplies<'a> {
    github: &'a GitHubClient,
    token: &'a SecretString,
    pull: String,
    issue: String,
    /// The comments of each review that a reply was looked up in.
    reviews: HashMap<String, Vec<Comment>>,
}

impl<'a> PullReplies<'a> {
    pub fn new(github: &'a GitHubClient, token: &'a SecretString, repo: &str, pr: u64) -> Self {
        Self {
            github,
            token,
            pull: format!("/repos/{repo}/pulls/{pr}"),
            issue: format!("/repos/{repo}/issues/{pr}"),
            reviews: HashMap::new(),
        }
    }

    /// Posts one reply about the finding that `review_url` posted with `title`. `reply` says whether
    /// an earlier attempt may already have done so.
    pub async fn post(
        &mut self,
        job_id: &str,
        reply: &PendingReply,
        resolution: &FindingResolution,
        (review_url, title): (Option<&str>, Option<&str>),
    ) -> ReplyOutcome {
        let marker = format!("<!-- pair-resolution:{} -->", reply.turn_id);
        if let Some(sent_at) = reply.sent_at {
            match self.is_posted(&marker, sent_at).await {
                Ok(true) => return ReplyOutcome::Posted,
                Ok(false) => {}
                Err(error) => return ReplyOutcome::Unclear(error),
            }
        }
        let text = clip_middle(
            &resolution.reply,
            MAX_GITHUB_TEXT_BYTES - FRAME_BYTES - MAX_TITLE_BYTES,
        );
        let cut = match text {
            Cow::Borrowed(_) => String::new(),
            Cow::Owned(_) => format!(
                "\n\nThis reply was cut. `resolutions` in `pair result --job {job_id} --json` has all of it."
            ),
        };
        let body = |about: &str| {
            let decision = resolution.disposition.as_str();
            json!({ "body": format!(
                "Reviewer resolution{about}: **{decision}**.\n\n{text}{cut}\n\n{marker}"
            ) })
        };

        match self.inline_comment(reply, review_url).await {
            Err(error) => return ReplyOutcome::NotPosted(error),
            Ok(None) => {}
            Ok(Some(comment)) => {
                let thread = format!("{}/comments/{comment}/replies", self.pull);
                match self.send(&thread, &body("")).await {
                    Err(GitHubError::NotFound { .. }) => {}
                    sent => return outcome(sent),
                }
            }
        }
        let title = clip(title.unwrap_or(&resolution.finding), MAX_TITLE_BYTES);
        let about = format!(" for “{}”", title.replace(['\n', '\r'], " "));
        outcome(
            self.send(&format!("{}/comments", self.issue), &body(&about))
                .await,
        )
    }

    async fn send(&self, path: &str, body: &Value) -> Result<(), GitHubError> {
        self.github
            .post::<_, Value>(self.token, path, body, RequestOptions::default())
            .await
            .map(|_| ())
    }

    async fn is_posted(&self, marker: &str, sent_at: i64) -> Result<bool, String> {
        let since = DateTime::from_timestamp(sent_at.saturating_sub(CLOCK_SKEW_SECS), 0)
            .unwrap_or_default()
            .format("%Y-%m-%dT%H:%M:%SZ");
        for place in [&self.pull, &self.issue] {
            let path = format!("{place}/comments?since={since}");
            if self.has_comment(&path, marker).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    /// Searches a list until it finds the marker, or until two reads without it agree. GitHub numbers
    /// the pages anew for each request, so a comment that is deleted between two of them moves another
    /// one out of sight.
    async fn has_comment(&self, path: &str, marker: &str) -> Result<bool, String> {
        let mut last = None;
        for _ in 0..MAX_SEARCHES {
            let (mut ids, mut found) = (Vec::new(), false);
            let search = |comment: Comment| {
                ids.push(comment.id);
                found = comment.body.is_some_and(|body| body.contains(marker));
                found
            };
            self.read_comments(path, search).await?;
            if found {
                return Ok(true);
            }
            if ids.len() < PAGE || last.as_ref() == Some(&ids) {
                return Ok(false);
            }
            last = Some(ids);
        }
        Err("the PR's comments keep changing while they are read".to_owned())
    }

    /// Gives the comments of a list to `is_enough`, page by page, until it says so.
    async fn read_comments(
        &self,
        path: &str,
        mut is_enough: impl FnMut(Comment) -> bool,
    ) -> Result<(), String> {
        let separator = if path.contains('?') { '&' } else { '?' };
        for page in 1..=MAX_COMMENT_PAGES {
            let path = format!("{path}{separator}per_page={PAGE}&page={page}");
            let options = RequestOptions::default();
            let batch: Vec<Comment> = self
                .github
                .get(self.token, &path, options)
                .await
                .map_err(|e| e.to_string())?;
            let is_last = batch.len() < PAGE;
            if batch.into_iter().any(&mut is_enough) || is_last {
                return Ok(());
            }
        }
        Err(format!(
            "GitHub comment pagination exceeded {MAX_COMMENT_PAGES} pages"
        ))
    }

    /// The comment that opened the finding's thread. IDs are unique only within a review, so only that
    /// review's own comments are searched.
    async fn inline_comment(
        &mut self,
        reply: &PendingReply,
        review_url: Option<&str>,
    ) -> Result<Option<u64>, String> {
        let review = review_url
            .and_then(|url| url.split_once("#pullrequestreview-"))
            .map(|(_, id)| id)
            .filter(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()));
        let Some(review) = review else {
            return Ok(None);
        };
        if !self.reviews.contains_key(review) {
            let path = format!("{}/reviews/{review}/comments", self.pull);
            let mut comments = Vec::new();
            let keep = |comment| {
                comments.push(comment);
                false
            };
            self.read_comments(&path, keep).await?;
            self.reviews.insert(review.to_owned(), comments);
        }
        let marker = finding_marker(&reply.finding_id);
        let label = format!("**[{}] ", reply.finding_id);
        let opens = |body: &String| body.starts_with(&marker) || body.starts_with(&label);
        Ok(self.reviews[review]
            .iter()
            .find(|c| c.in_reply_to_id.is_none() && c.body.as_ref().is_some_and(opens))
            .map(|c| c.id))
    }
}

fn outcome(sent: Result<(), GitHubError>) -> ReplyOutcome {
    match sent {
        Ok(()) => ReplyOutcome::Posted,
        Err(error) if was_refused(&error) => ReplyOutcome::NotPosted(error.to_string()),
        Err(error) => ReplyOutcome::Unclear(error.to_string()),
    }
}

pub(super) const MAX_REPLY_ERROR_BYTES: usize = 200;
const SHUTDOWN_GRACE: Duration = Duration::from_secs(5);

/// Keeps every other attempt away from a pending reply.
struct ReplyClaim<'a> {
    service: &'a ReviewerService,
    turn_id: &'a str,
}

impl Drop for ReplyClaim<'_> {
    fn drop(&mut self) {
        self.service.posting().remove(self.turn_id);
    }
}

impl ReviewerService {
    /// Posts the decisions that finished jobs still owe to their findings' threads, of one PR or of
    /// all. A failure stays visible in the job's result and changes nothing else. Dropping this future
    /// can leave a request behind that GitHub still answers, so only a daemon that stops does it.
    pub async fn post_pending_replies(&self, pull: Option<(&str, u64)>) {
        let mut stopping = self.shutting_down.subscribe();
        let stopped = async {
            let _ = stopping.wait_for(|stop| *stop).await;
            tokio::time::sleep(SHUTDOWN_GRACE).await;
        };
        tokio::select! {
            () = self.post_each_pending_reply(pull) => {}
            () = stopped => {}
        }
    }

    async fn post_each_pending_reply(&self, pull: Option<(&str, u64)>) {
        let jobs = match self.store.jobs_with_pending_replies(pull).await {
            Ok(jobs) => jobs,
            Err(error) => {
                tracing::error!(%error, "cannot read pending replies");
                return;
            }
        };
        for jobs in jobs.chunk_by(|a, b| (&a.repo, a.pr_number) == (&b.repo, b.pr_number)) {
            if *self.shutting_down.borrow() {
                return;
            }
            self.post_pull_replies(jobs).await;
        }
    }

    async fn post_pull_replies(&self, jobs: &[JobWithPendingReplies]) {
        let Some(first) = jobs.first() else { return };
        let (repo, pr) = (&first.repo, first.pr_number);
        let pending: Vec<_> = jobs
            .iter()
            .flat_map(|job| {
                job.payload
                    .pending_replies
                    .iter()
                    .map(move |reply| (job, reply))
            })
            .collect();
        let token = match self.broker.reviewer_token(repo).await {
            Ok(token) => token,
            Err(error) => {
                let message = error.to_string();
                for (job, reply) in pending {
                    self.end_reply(job, reply, ReplyOutcome::Unclear(message.clone()))
                        .await;
                }
                return;
            }
        };
        let mut replies = PullReplies::new(&self.github, &token.token, repo, pr);
        for (job, reply) in pending {
            if *self.shutting_down.borrow() {
                return;
            }
            self.post_reply(&mut replies, job, reply).await;
        }
    }

    async fn post_reply(
        &self,
        replies: &mut PullReplies<'_>,
        job: &JobWithPendingReplies,
        reply: &PendingReply,
    ) {
        let turn_id = reply.turn_id.as_str();
        if !self.posting().insert(turn_id.to_owned()) {
            return;
        }
        let _claim = ReplyClaim {
            service: self,
            turn_id,
        };
        let now = self.clock.now_unix();
        let reply = match self.store.begin_reply(&job.job_id, turn_id, now).await {
            Ok(Some(reply)) => reply,
            Ok(None) => return,
            Err(error) => {
                tracing::error!(job_id = %job.job_id, %error, "cannot record a reply");
                return;
            }
        };
        let mut resolutions = job.payload.resolutions.iter();
        let outcome = match resolutions.find(|r| r.finding == reply.finding) {
            Some(resolution) => {
                let review_url = job.review_urls.get(&reply.round).map(String::as_str);
                let title = job.titles.get(&reply.turn_id).map(String::as_str);
                replies
                    .post(&job.job_id, &reply, resolution, (review_url, title))
                    .await
            }
            None => ReplyOutcome::Unclear("the job has no decision on this finding".to_owned()),
        };
        self.end_reply(job, &reply, outcome).await;
    }

    async fn end_reply(
        &self,
        job: &JobWithPendingReplies,
        reply: &PendingReply,
        mut outcome: ReplyOutcome,
    ) {
        clip_reply_error(job, reply, &mut outcome);
        let ended = self.store.end_reply(&job.job_id, &reply.turn_id, outcome);
        if let Err(error) = ended.await {
            tracing::error!(job_id = %job.job_id, %error, "cannot record a reply");
        }
    }

    fn posting(&self) -> std::sync::MutexGuard<'_, HashSet<String>> {
        self.posting.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Posts in the background what an earlier run of the daemon still owes.
    pub async fn resume_pending_replies(self: &Arc<Self>) {
        let svc = Arc::clone(self);
        let mut tasks = self.job_tasks.lock().await;
        tasks.spawn(async move { svc.post_pending_replies(None).await });
    }
}

fn clip_reply_error(job: &JobWithPendingReplies, reply: &PendingReply, outcome: &mut ReplyOutcome) {
    if let ReplyOutcome::NotPosted(error) | ReplyOutcome::Unclear(error) = outcome {
        tracing::warn!(job_id = %job.job_id, finding = %reply.finding, %error, "reply not posted");
        let line = error.replace(char::is_control, " ");
        clip(&line, MAX_REPLY_ERROR_BYTES).clone_into(error);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::store::{
        AdmitOutcome, FindingDisposition, JobCompletionUpdate, JobPayload, JobState,
        ReviewAdmission, ReviewScope, ReviewTrackKey, ReviewerStore,
    };
    use wiremock::matchers::{method, path, query_param};
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    #[tokio::test]
    async fn reply_past_the_pagination_limit_stays_pending() {
        let server = MockServer::start().await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/pulls/7/comments"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!([])))
            .mount(&server)
            .await;
        Mock::given(method("GET"))
            .and(path("/repos/acme/app/issues/7/comments"))
            .and(query_param("per_page", "100"))
            .respond_with(|request: &Request| {
                let page: u64 = request
                    .url
                    .query_pairs()
                    .find(|(key, _)| key == "page")
                    .unwrap()
                    .1
                    .parse()
                    .unwrap();
                let count = if page <= 21 { 100 } else { 0 };
                let comments: Vec<_> = (0..count)
                    .map(|index| {
                        json!({
                            "id": (page - 1) * 100 + index + 1,
                            "body": (page == 21 && index == 0).then_some("<!-- pair-resolution:turn -->"),
                        })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(comments)
            })
            .expect(20)
            .mount(&server)
            .await;
        let github = GitHubClient::builder()
            .api_base_url(server.uri())
            .build()
            .unwrap();
        let temp = tempfile::tempdir().unwrap();
        let store = ReviewerStore::open(temp.path().join("reviewer.db")).unwrap();
        let sent_at = 1_700_000_000;
        let admitted = store
            .admit_review_job(ReviewAdmission {
                track: ReviewTrackKey::primary("acme/app", 7),
                scope: ReviewScope::Full,
                loop_id: None,
                head_sha: "head",
                base_sha: "base",
                base_ref_name: "main",
                max_rounds: 3,
                now: sent_at,
                origin: None,
                facts: Default::default(),
            })
            .await
            .unwrap();
        let AdmitOutcome::Admitted(job) = admitted else {
            panic!("expected admission, got {admitted:?}");
        };
        let resolution = FindingResolution {
            finding: "1.1".into(),
            disposition: FindingDisposition::Withdrawn,
            reply: "Withdrawn".into(),
        };
        let reply = PendingReply {
            turn_id: "turn".into(),
            round: 1,
            finding_id: "1.1".into(),
            finding: resolution.finding.clone(),
            sent_at: Some(sent_at),
            error: None,
        };
        let payload = JobPayload {
            resolutions: vec![resolution.clone()],
            pending_replies: vec![reply],
            ..JobPayload::default()
        };
        store
            .complete_job(JobCompletionUpdate {
                job_id: job.job_id,
                state: JobState::Completed,
                verdict: None,
                summary: None,
                review_url: None,
                check_run_id: None,
                error_code: None,
                error_message: None,
                payload_json: Some(serde_json::to_string(&payload).unwrap()),
                updated_at: sent_at,
                completed_at: Some(sent_at),
                timing: Default::default(),
            })
            .await
            .unwrap();
        let jobs = store.jobs_with_pending_replies(None).await.unwrap();
        let job = &jobs[0];
        let reply = store
            .begin_reply(&job.job_id, "turn", sent_at + 1)
            .await
            .unwrap()
            .unwrap();
        let mut outcome = PullReplies::new(&github, &SecretString::from("token"), "acme/app", 7)
            .post(&job.job_id, &reply, &resolution, (None, None))
            .await;
        clip_reply_error(job, &reply, &mut outcome);
        assert!(matches!(&outcome, ReplyOutcome::Unclear(_)), "{outcome:?}");
        store
            .end_reply(&job.job_id, &reply.turn_id, outcome)
            .await
            .unwrap();

        let pending = store.jobs_with_pending_replies(None).await.unwrap();
        let [saved] = pending[0].payload.pending_replies.as_slice() else {
            panic!("expected one pending reply");
        };
        assert_eq!(saved.sent_at, Some(sent_at));
        let error = saved.error.as_deref().unwrap();
        assert!(error.contains("pagination exceeded"));
        assert!(error.len() <= MAX_REPLY_ERROR_BYTES);
        store.shutdown().await.unwrap();
    }
}
