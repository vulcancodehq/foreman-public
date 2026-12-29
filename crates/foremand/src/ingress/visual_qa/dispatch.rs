use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::future::Future;
use std::io;
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use foreman_ipc::{Clock, IpcError, UnixRpcPool};
use foreman_protocol::events::VisualScenarioVerdict;
use foreman_protocol::{
    ERR_CONCURRENCY_LIMIT, ERR_INVALID_PARAMS, ERR_RATE_LIMITED, ERR_SHUTTING_DOWN,
};
use foreman_store::{LaneRecord, PullRecord, Store, StoreError};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::sync::Semaphore;
use tokio::task::AbortHandle;
use tokio::time::timeout;
use tracing::{info, warn};
use uuid::Uuid;

use super::acceptance::DefectCache;
use super::evidence::{EvidenceCache, Screens};
use super::scenario::RejectionLog;
use super::{GateConclusion, PullRevision, attempt_key, qa_error, qa_gate_pool};
use crate::core::wakes::{RetryBackoff, Wake, WakeCause, WakeKey};
use crate::core::{Wakes, quota_reset};
use crate::error::{ForemandError, ForemandResult};
use crate::ingress::SyncContext;
use crate::ingress::diagnostic::{FaultKind, Sidecar, SidecarFault, handoff_mirror, hold_reason};
use crate::tracker_body::branch_issue;

const PREPARE_TIMEOUT: Duration = Duration::from_secs(10 * 60);
const ASSESSMENT_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const CANCEL_TIMEOUT: Duration = Duration::from_secs(5);
const RECENT_ASSESSMENTS: usize = 256;
const MAX_ATTEMPTS: u8 = 6;
const MAX_DEFAULT_LOOKUPS: u8 = 3;
const EXHAUSTED: &str =
    "every Visual QA attempt failed and no further attempt will start for this revision";
const REFUSED: &str =
    "foreman-qad refused the assessment and no further attempt will start for this revision";

#[derive(Clone, PartialEq, Eq, Hash)]
pub(in crate::ingress) enum Target {
    Pull(u64),
    DefaultBranch(String),
}

pub(in crate::ingress) type JobKey = (String, Target);

#[derive(Clone, PartialEq, Eq)]
struct Fingerprint {
    head: String,
    base: String,
    policy: String,
}

struct Job {
    fingerprint: Fingerprint,
    id: String,
    task: AbortHandle,
    sent: bool,
}

pub(super) struct Assessment<'a> {
    pub(super) revision: PullRevision<'a>,
    pub(super) policy: &'a str,
    pub(super) screens: Arc<Screens>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Availability {
    Ready,
    RetryDue,
    Active,
    Completed,
    Deferred(i64),
    Exhausted,
}

impl Availability {
    pub(super) fn can_start(self) -> bool {
        matches!(self, Self::Ready | Self::RetryDue)
    }
}

#[derive(Clone, Copy)]
enum Outcome {
    Completed,
    Superseded,
    Failed {
        attempts: u8,
        retry_at: i64,
        refusals: RetryBackoff,
    },
}

/// What a default-branch commit still owes before it is assessed.
#[derive(Clone, Copy)]
enum DefaultProgress {
    /// Only GitHub's answer that no pull request is behind the commit counts as a miss. `quota`
    /// marks a retry that waits for GitHub's quota to reset.
    Searching {
        misses: u8,
        retry: RetryBackoff,
        quota: bool,
    },
    /// The pull request is known, but a later read has not succeeded yet.
    Found {
        retry: RetryBackoff,
    },
    NoPull,
    Settled,
}

impl DefaultProgress {
    fn retry(self) -> Option<RetryBackoff> {
        match self {
            Self::Searching { retry, .. } | Self::Found { retry } => Some(retry),
            Self::NoPull | Self::Settled => None,
        }
    }

    /// Forgets the misses and any wait except the one for a quota reset.
    fn restarted(self) -> Option<Self> {
        match self {
            Self::Searching {
                retry, quota: true, ..
            } => Some(Self::Searching {
                misses: 0,
                retry,
                quota: true,
            }),
            _ => None,
        }
    }

    fn availability(self, now: i64) -> Availability {
        match self {
            Self::Settled => Availability::Completed,
            Self::NoPull => Availability::Exhausted,
            Self::Searching { retry, .. } | Self::Found { retry } if now < retry.at => {
                Availability::Deferred(retry.at)
            }
            Self::Searching { .. } | Self::Found { .. } => Availability::Ready,
        }
    }
}

/// How a pass over a default-branch commit ended.
pub(super) enum DefaultPass {
    NoPull,
    Settled,
    /// An assessment runs, or waits for this deadline.
    Assessing(Option<i64>),
}

#[derive(Default)]
struct State {
    active: HashMap<JobKey, Job>,
    outcomes: VecDeque<(JobKey, Fingerprint, Outcome)>,
    launched: VecDeque<String>,
    default_passes: VecDeque<(JobKey, DefaultProgress)>,
    ended: EndedAssessments,
    stopped: bool,
}

/// The repositories where an assessment ended, each with the holds that are not stored yet.
pub(super) type EndedAssessments = BTreeMap<String, BTreeSet<EndedHold>>;

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct EndedHold {
    pub(super) pr: u64,
    pub(super) head: String,
    pub(super) reason: &'static str,
}

pub(in crate::ingress) struct AssessmentJobs {
    state: Mutex<State>,
    slots: Arc<Semaphore>,
    clock: Arc<dyn Clock>,
    wakes: Arc<Wakes>,
    pub(super) evidence: EvidenceCache,
    pub(super) defects: DefectCache,
    pub(super) rejections: RejectionLog,
}

impl AssessmentJobs {
    pub(in crate::ingress) fn new(clock: Arc<dyn Clock>, wakes: Arc<Wakes>) -> Self {
        Self {
            state: Mutex::default(),
            slots: Arc::new(Semaphore::new(4)),
            clock,
            wakes,
            evidence: EvidenceCache::default(),
            defects: DefectCache::default(),
            rejections: RejectionLog::default(),
        }
    }

    pub(crate) fn launched(&self, id: &str) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.launched.iter().any(|known| known == id)
            || state.active.values().any(|job| job.id == id)
    }

    pub(super) fn availability(
        &self,
        repo: &str,
        rev: PullRevision<'_>,
        digest: &str,
    ) -> Availability {
        let key = (repo.to_owned(), Target::Pull(rev.pr));
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.availability(&key, &Fingerprint::new(rev, digest), self.clock.now_unix())
    }

    pub(super) fn take_ended(&self) -> EndedAssessments {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        std::mem::take(&mut state.ended)
    }

    pub(super) fn announce_later(&self, repo: String, holds: BTreeSet<EndedHold>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.ended.entry(repo).or_default().extend(holds);
    }

    /// The pull requests of `repo` that still owe an assessment after a failed one.
    pub(in crate::ingress) fn owed_pulls(&self, repo: &str) -> BTreeSet<u64> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let owed = state.outcomes.iter();
        owed.filter(|(_, _, outcome)| outcome.retry_at().is_some())
            .filter_map(|((known, target), _, _)| match target {
                Target::Pull(pr) if known == repo => Some(*pr),
                _ => None,
            })
            .collect()
    }

    /// When the failed assessment of this pull request is due again, even if that has passed.
    pub(super) fn owed_attempt(&self, repo: &str, pr: u64) -> Option<i64> {
        let key = (repo.to_owned(), Target::Pull(pr));
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state
            .outcomes
            .iter()
            .filter(|(known, _, _)| *known == key)
            .filter_map(|(_, _, outcome)| outcome.retry_at())
            .min()
    }

    /// Ends every assessment task, so that none can still send its request, and starts no more.
    pub(in crate::ingress) fn stop(&self) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.stopped = true;
        let active = std::mem::take(&mut state.active);
        drop(state);
        for job in active.into_values() {
            job.task.abort();
        }
    }

    /// Whether a pass over this default-branch commit may start now. A merge restarts a search that
    /// has not found the pull request, but not before a quota reset.
    pub(super) fn default_availability(&self, repo: &str, sha: &str, merged: bool) -> Availability {
        let key = default_key(repo, sha);
        let now = self.clock.now_unix();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.active.contains_key(&key) {
            return Availability::Active;
        }
        let mut progress = state.default_progress(&key);
        if merged
            && let Some(DefaultProgress::Searching { .. } | DefaultProgress::NoPull) = progress
        {
            state.default_passes.retain(|(known, _)| *known != key);
            progress = progress.and_then(DefaultProgress::restarted);
            if let Some(waiting) = progress {
                state.record_progress(key.clone(), waiting);
            }
        }
        let assessed = state.outcomes.iter().find(|(known, _, _)| *known == key);
        match progress.map_or(Availability::Ready, |progress| progress.availability(now)) {
            Availability::Ready => assessed.map_or(Availability::Ready, |(_, _, outcome)| {
                outcome.availability(now)
            }),
            held => held,
        }
    }

    pub(super) fn default_pull_found(&self, repo: &str, sha: &str) {
        let key = default_key(repo, sha);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let known = state.default_progress(&key);
        let retry = known.and_then(DefaultProgress::retry).unwrap_or_default();
        state.record_progress(key, DefaultProgress::Found { retry });
    }

    /// Records how a pass ended and returns when the next one is due, if one is still owed.
    pub(super) fn end_default_pass(
        &self,
        repo: &str,
        sha: &str,
        ended: ForemandResult<DefaultPass>,
    ) -> Option<i64> {
        let key = default_key(repo, sha);
        let now = self.clock.now_unix();
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let known = state.default_progress(&key);
        let misses = match known {
            Some(DefaultProgress::Searching { misses, .. }) => misses,
            _ => 0,
        };
        let progress = match ended {
            Ok(DefaultPass::Assessing(next)) => {
                state.default_passes.retain(|(known, _)| *known != key);
                return next;
            }
            Ok(DefaultPass::Settled) => DefaultProgress::Settled,
            Ok(DefaultPass::NoPull) if misses + 1 >= MAX_DEFAULT_LOOKUPS => DefaultProgress::NoPull,
            Ok(DefaultPass::NoPull) => {
                let misses = misses + 1;
                let retry = RetryBackoff::first_at(now.saturating_add(backoff_secs(misses)));
                DefaultProgress::Searching {
                    misses,
                    retry,
                    quota: false,
                }
            }
            Err(error) => {
                let mut retry = known.and_then(DefaultProgress::retry).unwrap_or_default();
                retry.defer(now);
                let reset = quota_reset(&error).filter(|reset| *reset > now);
                retry.at = reset.unwrap_or(retry.at);
                match known {
                    Some(DefaultProgress::Found { .. }) => DefaultProgress::Found { retry },
                    _ => DefaultProgress::Searching {
                        misses,
                        retry,
                        quota: reset.is_some(),
                    },
                }
            }
        };
        let next = progress.retry().map(|retry| retry.at);
        if next.is_none() {
            state.outcomes.retain(|(known, _, _)| *known != key);
        }
        state.record_progress(key, progress);
        next
    }

    /// Starts the assessment, or returns the deadline that still holds it back.
    pub(super) fn pull(
        self: &Arc<Self>,
        ctx: &SyncContext,
        pool: &UnixRpcPool,
        repo: &str,
        assessment: Assessment<'_>,
    ) -> Option<i64> {
        self.enqueue(
            ctx,
            pool,
            (repo.to_owned(), Target::Pull(assessment.revision.pr)),
            assessment,
        )
    }

    pub(super) fn default_branch(
        self: &Arc<Self>,
        ctx: &SyncContext,
        pool: &UnixRpcPool,
        repo: &str,
        assessment: Assessment<'_>,
    ) -> Option<i64> {
        self.enqueue(
            ctx,
            pool,
            default_key(repo, assessment.revision.head),
            assessment,
        )
    }

    fn enqueue(
        self: &Arc<Self>,
        ctx: &SyncContext,
        pool: &UnixRpcPool,
        key: JobKey,
        assessment: Assessment<'_>,
    ) -> Option<i64> {
        let repo = key.0.clone();
        let store = ctx.core.store.clone();
        let diagnostic = Arc::clone(&ctx.diagnostic);
        let lifecycle = Arc::clone(&ctx.lifecycle);
        let mut commits = vec![assessment.revision.head.to_owned()];
        for sha in std::iter::once(assessment.revision.base).chain(
            assessment
                .screens
                .rows
                .iter()
                .filter_map(|screen| screen.recipe_revision()),
        ) {
            if !sha.is_empty() && !commits.iter().any(|known| known == sha) {
                commits.push(sha.into());
            }
        }
        let pr = assessment.revision.pr;
        let target = key.1.clone();
        self.spawn(pool, key, assessment, async move {
            let record = store
                .get_repo(&repo)
                .await?
                .ok_or(ForemandError::NotFound {
                    entity: "repository",
                    key: repo.clone(),
                })?;
            let pool = diagnostic.pool().await?;
            let refs: Vec<_> = commits.iter().map(String::as_str).collect();
            handoff_mirror(&lifecycle, &record, &refs, pool).await?;
            Ok(match target {
                Target::Pull(_) => only_lane_of_pull(&store, &repo, pr).await,
                Target::DefaultBranch(_) => None,
            })
        })
    }

    fn spawn(
        self: &Arc<Self>,
        pool: &UnixRpcPool,
        key: JobKey,
        assessment: Assessment<'_>,
        prepare: impl Future<Output = ForemandResult<Option<LaneHint>>> + Send + 'static,
    ) -> Option<i64> {
        let fingerprint = Fingerprint::new(assessment.revision, assessment.policy);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped || state.active.contains_key(&key) {
            return None;
        }
        match state.availability(&key, &fingerprint, self.clock.now_unix()) {
            Availability::Ready | Availability::RetryDue => {}
            Availability::Deferred(at) => return Some(at),
            Availability::Active | Availability::Completed | Availability::Exhausted => {
                return None;
            }
        }
        let id = Uuid::new_v4().simple().to_string();
        let request = QueuedAssessment {
            key: key.clone(),
            id: id.clone(),
            fingerprint: fingerprint.clone(),
            screens: assessment.screens,
            pr: assessment.revision.pr,
        };
        let task = tokio::spawn(run_assessment(
            Arc::downgrade(self),
            self.slots.clone(),
            pool.clone(),
            request,
            prepare,
        ));
        state.active.insert(
            key,
            Job {
                fingerprint,
                id,
                task: task.abort_handle(),
                sent: false,
            },
        );
        None
    }

    fn mark_sent(&self, key: &JobKey, id: &str) -> bool {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(job) = state.active.get_mut(key).filter(|job| job.id == id) else {
            return false;
        };
        job.sent = true;
        remember(&mut state.launched, id.to_owned());
        true
    }

    fn finish(&self, request: QueuedAssessment, result: Result<Value, IpcError>) {
        let QueuedAssessment {
            key,
            id,
            fingerprint,
            ..
        } = request;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.stopped || state.active.get(&key).is_none_or(|job| job.id != id) {
            return;
        }
        state.active.remove(&key);
        let now = self.clock.now_unix();
        let previous = state.outcome(&key, &fingerprint);
        let head = &fingerprint.head;
        let (outcome, cause, held) = match result {
            Ok(answer) => (Outcome::Completed, None, unknown_answer(&answer)),
            Err(error) if uncharged(&error) => {
                info!(repo = %key.0, %head, %error, "Visual QA assessment not accepted");
                let refused = Outcome::refusal(previous, now, &error);
                let held = refused.hold_reason(&error);
                (refused, Some(WakeCause::AssessmentRefused), held)
            }
            Err(error) => {
                let failed = Outcome::failure(&key.0, head, &error, previous, now);
                let held = failed.hold_reason(&error);
                (failed, Some(WakeCause::AssessmentFailed), held)
            }
        };
        if let (repo, Target::Pull(pr)) = &key {
            let hold = held.map(|reason| EndedHold {
                pr: *pr,
                head: head.clone(),
                reason,
            });
            state.ended.entry(repo.clone()).or_default().extend(hold);
        }
        state.record_outcome(key.clone(), fingerprint, outcome);
        drop(state);
        if let (Some(at), Some(cause)) = (outcome.retry_at(), cause) {
            let key = match key {
                (repo, Target::Pull(pr)) => attempt_key(&repo, pr),
                (repo, Target::DefaultBranch(sha)) => WakeKey::DefaultQa { repo, sha },
            };
            self.wakes.raise(&key, Wake { at, cause });
        }
    }

    fn abort_pull(&self, repo: &str, pr: u64, keep: Option<PullRevision<'_>>) -> Option<String> {
        let key = (repo.to_owned(), Target::Pull(pr));
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.outcomes.retain_mut(|(known, fingerprint, outcome)| {
            if *known != key {
                return true;
            }
            let live = keep.is_some_and(|revision| fingerprint.matches_revision(revision));
            match outcome {
                Outcome::Failed { .. } => return live,
                Outcome::Completed if !live => *outcome = Outcome::Superseded,
                Outcome::Superseded if live => *outcome = Outcome::Completed,
                Outcome::Completed | Outcome::Superseded => {}
            }
            true
        });
        let job = state.active.get(&key)?;
        if keep.is_some_and(|revision| job.fingerprint.matches_revision(revision)) {
            return None;
        }
        let job = state.active.remove(&key)?;
        job.task.abort();
        job.sent.then_some(job.id)
    }
}

impl Drop for AssessmentJobs {
    fn drop(&mut self) {
        for job in self
            .state
            .get_mut()
            .unwrap_or_else(|e| e.into_inner())
            .active
            .values()
        {
            job.task.abort();
        }
    }
}

/// Names a lane in the assessment history. It grants nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct LaneHint {
    issue: u64,
    attempt_id: Uuid,
}

/// Returns the lane of the pull request if nothing suggests that another one worked on it.
fn only_lane(lanes: &[LaneRecord], pull: &PullRecord) -> Option<LaneHint> {
    let mut bound = lanes
        .iter()
        .filter(|lane| lane.pr_number == Some(pull.number));
    let (lane, None) = (bound.next()?, bound.next()) else {
        return None;
    };
    let mut linked = pull
        .closing_issues
        .iter()
        .copied()
        .chain(branch_issue(&pull.branch));
    let succeeded = lanes.iter().any(|other| {
        other.issue == lane.issue && other.pr_number.is_none() && other.state.is_live()
    });
    if succeeded || linked.any(|issue| issue != lane.issue) {
        return None;
    }
    Some(LaneHint {
        issue: lane.issue,
        attempt_id: Uuid::try_parse(&lane.attempt_id).ok()?,
    })
}

async fn only_lane_of_pull(store: &Store, repo: &str, pr: u64) -> Option<LaneHint> {
    let found = async {
        let Some(pull) = store.get_pull(repo, pr).await? else {
            return Ok(None);
        };
        let lanes = store.list_lanes_for_repo(repo).await?;
        Ok::<_, StoreError>(only_lane(&lanes, &pull))
    };
    found.await.unwrap_or_else(|error| {
        warn!(%repo, pr, %error, "could not look up the lane of a Visual QA assessment");
        None
    })
}

struct QueuedAssessment {
    key: JobKey,
    id: String,
    fingerprint: Fingerprint,
    screens: Arc<Screens>,
    pr: u64,
}

impl QueuedAssessment {
    fn params(&self, lane: Option<LaneHint>) -> Value {
        let target = match self.key.1 {
            Target::Pull(_) => "pull",
            Target::DefaultBranch(_) => "default_branch",
        };
        let Fingerprint { head, base, policy } = &self.fingerprint;
        let screens: Vec<_> = self
            .screens
            .rows
            .iter()
            .map(|screen| screen.params(head))
            .collect();
        let mut params = json!({
            "repo": self.key.0, "pr": self.pr, "run_id": self.id, "target": target,
            "head_sha": head, "base_sha": base, "policy_digest": policy,
            "dep_manifest_hash": base, "recipe_revision": base, "screens": screens,
        });
        if let Some(LaneHint { issue, attempt_id }) = lane {
            params["corr_issue"] = json!(issue);
            params["corr_attempt_id"] = json!(attempt_id);
        }
        params
    }
}

/// Settles its job when dropped, so a task that panics never leaves the pull request active.
struct RunningAssessment {
    jobs: Weak<AssessmentJobs>,
    request: Option<QueuedAssessment>,
}

impl RunningAssessment {
    fn mark_sent(&self) -> Option<&QueuedAssessment> {
        let request = self.request.as_ref()?;
        self.jobs
            .upgrade()?
            .mark_sent(&request.key, &request.id)
            .then_some(request)
    }

    fn finish(&mut self, result: Result<Value, IpcError>) {
        if let Some(request) = self.request.take()
            && let Some(jobs) = self.jobs.upgrade()
        {
            jobs.finish(request, result);
        }
    }
}

impl Drop for RunningAssessment {
    fn drop(&mut self) {
        self.finish(Err(IpcError::Io(io::Error::other(
            "assessment task ended without a result",
        ))));
    }
}

async fn run_assessment(
    jobs: Weak<AssessmentJobs>,
    slots: Arc<Semaphore>,
    pool: UnixRpcPool,
    request: QueuedAssessment,
    prepare: impl Future<Output = ForemandResult<Option<LaneHint>>>,
) {
    let mut assessment = RunningAssessment {
        jobs,
        request: Some(request),
    };
    let Ok(_permit) = slots.acquire_owned().await else {
        return;
    };
    let prepared = timeout(PREPARE_TIMEOUT, prepare)
        .await
        .unwrap_or_else(|elapsed| Err(io::Error::from(elapsed).into()));
    let lane = match prepared {
        Ok(lane) => lane,
        Err(error) => {
            assessment.finish(Err(IpcError::Io(io::Error::other(error))));
            return;
        }
    };
    let Some(request) = assessment.mark_sent() else {
        return;
    };
    let send = |lane| pool.call_with_timeout("qa.assess", request.params(lane), ASSESSMENT_TIMEOUT);
    let mut response = send(lane).await;
    if lane.is_some() && matches!(&response, Err(error) if refuses_lane_hint(error)) {
        response = send(None).await;
    }
    if matches!(response, Err(IpcError::Timeout(_))) {
        let _ = cancel(&pool, &request.id, "assessment deadline expired").await;
    }
    assessment.finish(response);
}

impl State {
    fn record_outcome(&mut self, key: JobKey, fingerprint: Fingerprint, outcome: Outcome) {
        self.outcomes
            .retain(|(job, revision, _)| *job != key || *revision != fingerprint);
        self.outcomes.push_back((key, fingerprint, outcome));
        evict_settled(&mut self.outcomes, |(job, _, outcome)| match outcome {
            Outcome::Superseded => true,
            _ => matches!(job.1, Target::DefaultBranch(_)) && outcome.retry_at().is_none(),
        });
    }

    fn default_progress(&self, key: &JobKey) -> Option<DefaultProgress> {
        let known = self.default_passes.iter().find(|(known, _)| known == key);
        known.map(|(_, progress)| *progress)
    }

    fn record_progress(&mut self, key: JobKey, progress: DefaultProgress) {
        self.default_passes.retain(|(known, _)| *known != key);
        self.default_passes.push_back((key, progress));
        evict_settled(&mut self.default_passes, |(_, progress)| {
            progress.retry().is_none()
        });
    }

    fn outcome(&self, key: &JobKey, fingerprint: &Fingerprint) -> Option<Outcome> {
        self.outcomes
            .iter()
            .find(|(known, rev, _)| known == key && rev == fingerprint)
            .map(|(_, _, outcome)| *outcome)
    }

    fn availability(&self, key: &JobKey, fingerprint: &Fingerprint, now: i64) -> Availability {
        if self
            .active
            .get(key)
            .is_some_and(|job| job.fingerprint == *fingerprint)
        {
            return Availability::Active;
        }
        self.outcome(key, fingerprint)
            .map_or(Availability::Ready, |outcome| outcome.availability(now))
    }
}

impl Outcome {
    fn failure(repo: &str, head: &str, error: &IpcError, previous: Option<Self>, now: i64) -> Self {
        let attempts = previous.map_or(1, Self::next_attempt);
        let (recorded_attempts, retry_at, message) = match error {
            error if refuses_params(error) => (MAX_ATTEMPTS, now, "Visual QA assessment refused"),
            _ => (
                attempts,
                now.saturating_add(backoff_secs(attempts)),
                "Visual QA assessment failed",
            ),
        };
        warn!(%repo, %head, attempts, %error, "{message}");
        Self::Failed {
            attempts: recorded_attempts,
            retry_at,
            refusals: RetryBackoff::default(),
        }
    }

    /// Retries when GitHub's quota resets if the error says when, or on the refusal backoff.
    fn refusal(previous: Option<Self>, now: i64, error: &IpcError) -> Self {
        let (attempts, mut refusals) = match previous {
            Some(Self::Failed {
                attempts, refusals, ..
            }) => (attempts, refusals),
            _ => (0, RetryBackoff::default()),
        };
        let backoff = refusals.defer(now);
        let reset = match error {
            IpcError::Remote { retry_at, .. } => retry_at.filter(|reset| *reset > now),
            _ => None,
        };
        Self::Failed {
            attempts,
            retry_at: reset.unwrap_or(backoff),
            refusals,
        }
    }

    fn retry_at(self) -> Option<i64> {
        match self {
            Self::Failed {
                attempts, retry_at, ..
            } if attempts < MAX_ATTEMPTS => Some(retry_at),
            _ => None,
        }
    }

    /// Why the pull request waits after this error, if it waits for more than the next attempt.
    fn hold_reason(self, error: &IpcError) -> Option<&'static str> {
        if self.retry_at().is_none() {
            return Some(if refuses_params(error) {
                REFUSED
            } else {
                EXHAUSTED
            });
        }
        match error {
            IpcError::Io(error) => error
                .get_ref()
                .and_then(|error| error.downcast_ref())
                .and_then(SidecarFault::find)
                .map(SidecarFault::reason),
            error => SidecarFault::of_job(Sidecar::Qa, error).map(|fault| fault.reason()),
        }
    }

    fn next_attempt(self) -> u8 {
        match self {
            Self::Completed | Self::Superseded => 1,
            Self::Failed { attempts, .. } => attempts + 1,
        }
    }

    fn availability(self, now: i64) -> Availability {
        match self {
            Self::Completed | Self::Superseded => Availability::Completed,
            Self::Failed { .. } => match self.retry_at() {
                None => Availability::Exhausted,
                Some(at) if now < at => Availability::Deferred(at),
                Some(_) => Availability::RetryDue,
            },
        }
    }
}

impl Fingerprint {
    fn new(rev: PullRevision<'_>, policy: &str) -> Self {
        Self {
            head: rev.head.to_owned(),
            base: rev.base.to_owned(),
            policy: policy.to_owned(),
        }
    }

    fn matches_revision(&self, revision: PullRevision<'_>) -> bool {
        self.head == revision.head && self.base == revision.base
    }
}

fn default_key(repo: &str, sha: &str) -> JobKey {
    (repo.to_owned(), Target::DefaultBranch(sha.to_owned()))
}

fn backoff_secs(attempts: u8) -> i64 {
    (1_i64 << (attempts - 1)).min(30) * 60
}

fn refuses_params(error: &IpcError) -> bool {
    matches!(error, IpcError::Remote { code, .. } if code == ERR_INVALID_PARAMS)
}

/// A `foreman-qad` release that does not know the lane hint refuses the whole request while it
/// parses it. Only then is the request worth repeating without the hint: any other refusal can
/// come from an assessment that already ran.
fn refuses_lane_hint(error: &IpcError) -> bool {
    let IpcError::Remote { code, message, .. } = error else {
        return false;
    };
    let unknown = message.strip_prefix("invalid assess params: unknown field `");
    let field = unknown.and_then(|rest| rest.split('`').next());
    code == ERR_INVALID_PARAMS && matches!(field, Some("corr_issue" | "corr_attempt_id"))
}

#[derive(Deserialize)]
struct AssessmentAnswer {
    verdict: Option<VisualScenarioVerdict>,
    #[serde(rename = "gate_conclusion")]
    _gate_conclusion: Option<GateConclusion>,
    #[serde(default, rename = "screens")]
    _screens: Vec<ScreenAnswer>,
    #[serde(default)]
    already_assessed: bool,
}

#[derive(Deserialize)]
struct ScreenAnswer {
    #[serde(rename = "verdict")]
    _verdict: Option<VisualScenarioVerdict>,
}

/// The assessment still ran, so an answer that `foremand` does not know costs no attempt.
fn unknown_answer(answer: &Value) -> Option<&'static str> {
    let known = AssessmentAnswer::deserialize(answer)
        .is_ok_and(|answer| answer.verdict.is_some() || answer.already_assessed);
    (!known).then(|| hold_reason(Sidecar::Qa, FaultKind::UnknownAnswer))
}

fn uncharged(error: &IpcError) -> bool {
    match error {
        IpcError::Connect { .. } => true,
        IpcError::Remote { code, .. } => matches!(
            code.as_str(),
            ERR_CONCURRENCY_LIMIT | ERR_RATE_LIMITED | ERR_SHUTTING_DOWN | "cancelled"
        ),
        _ => false,
    }
}

fn remember<T>(history: &mut VecDeque<T>, item: T) {
    if history.len() == RECENT_ASSESSMENTS {
        history.pop_front();
    }
    history.push_back(item);
}

/// Drops the oldest settled entries above the limit. An entry that still owes a retry is kept.
fn evict_settled<T>(entries: &mut VecDeque<T>, settled: impl Fn(&T) -> bool) {
    let known = entries.iter().filter(|entry| settled(entry)).count();
    let mut excess = known.saturating_sub(RECENT_ASSESSMENTS);
    entries.retain(|entry| {
        let evict = excess > 0 && settled(entry);
        excess -= usize::from(evict);
        !evict
    });
}

async fn cancel(pool: &UnixRpcPool, id: &str, reason: &str) -> ForemandResult<()> {
    pool.call_with_timeout(
        "qa.cancel",
        json!({"run_id": id, "reason": reason}),
        CANCEL_TIMEOUT,
    )
    .await
    .map_err(qa_error)?;
    Ok(())
}

pub(super) async fn cancel_superseded(
    ctx: &SyncContext,
    repo: &str,
    pr: u64,
    keep: Option<PullRevision<'_>>,
) -> ForemandResult<()> {
    if let Some(id) = ctx.visual_qa_jobs.abort_pull(repo, pr, keep) {
        let reason = if keep.is_some() {
            "pull revision changed"
        } else {
            "pull no longer eligible"
        };
        let pool = qa_gate_pool(ctx).await?;
        cancel(pool, &id, reason).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::future::{pending, ready};
    use std::path::PathBuf;

    use foreman_protocol::{
        FrameReader, LaneState, MAX_CONTROL_FRAME_BYTES, RpcError, RpcRequest, RpcResponse,
        write_json_frame,
    };
    use foreman_store::test_support::{make_pull, starting_lane};
    use foreman_test_support::AtomicClock;
    use tokio::io::AsyncReadExt;
    use tokio::net::UnixListener;

    use super::*;

    fn jobs_at(now: i64) -> (Arc<AtomicClock>, Arc<AssessmentJobs>) {
        let clock = AtomicClock::arc(now);
        let jobs = Arc::new(AssessmentJobs::new(clock.clone(), Arc::default()));
        (clock, jobs)
    }

    fn wakes(jobs: &AssessmentJobs) -> Vec<i64> {
        let schedule = jobs.wakes.schedule();
        schedule.waiting().map(|(_, at)| at).collect()
    }

    fn run_wake(jobs: &AssessmentJobs, now: i64) {
        let mut schedule = jobs.wakes.schedule();
        for (key, _) in schedule.start_due(now, 1, |_| false) {
            schedule.settle(&key);
        }
    }

    fn remote(code: &str) -> IpcError {
        IpcError::from_rpc_error(RpcError::new(code, "test"))
    }

    fn quota_resets_at(at: i64) -> IpcError {
        IpcError::from_rpc_error(RpcError::with_retry_at(ERR_RATE_LIMITED, "test", at))
    }

    fn assessment() -> Assessment<'static> {
        Assessment {
            revision: PullRevision {
                pr: 7,
                head: "head",
                base: "base",
                base_ref: "main",
            },
            policy: "policy",
            screens: Arc::default(),
        }
    }

    fn spawn_pull(jobs: &Arc<AssessmentJobs>, pool: &UnixRpcPool) {
        let assessment = assessment();
        jobs.spawn(
            pool,
            ("acme/app".into(), Target::Pull(assessment.revision.pr)),
            assessment,
            ready(Ok(None)),
        );
    }

    fn spawn_default(jobs: &Arc<AssessmentJobs>, pool: &UnixRpcPool, assessment: Assessment<'_>) {
        jobs.spawn(
            pool,
            default_key("acme/app", assessment.revision.head),
            assessment,
            ready(Ok(None)),
        );
    }

    fn pending_pull(jobs: &AssessmentJobs) -> QueuedAssessment {
        let Assessment {
            revision,
            policy,
            screens,
        } = assessment();
        let key = ("acme/app".to_owned(), Target::Pull(revision.pr));
        let id = {
            let state = jobs.state.lock().unwrap();
            let job = &state.active[&key];
            job.task.abort();
            job.id.clone()
        };
        QueuedAssessment {
            key,
            id,
            fingerprint: Fingerprint::new(revision, policy),
            screens,
            pr: revision.pr,
        }
    }

    fn finish_with_error(jobs: &AssessmentJobs, error: IpcError) {
        jobs.finish(pending_pull(jobs), Err(error));
    }

    #[tokio::test]
    async fn an_unknown_assessment_answer_holds_the_head_and_costs_no_attempt() {
        let unknown = hold_reason(Sidecar::Qa, FaultKind::UnknownAnswer);
        for (answer, held) in [
            (json!({"verdict": "passed"}), None),
            (json!({"verdict": "failed"}), None),
            (json!({"verdict": "blocked"}), None),
            (json!({"verdict": "inconclusive"}), None),
            (json!({"already_assessed": true}), None),
            (
                json!({"verdict": "passed", "gate_conclusion": "in_progress",
                "screens": [{"verdict": "passed"}]}),
                None,
            ),
            (json!({"verdict": "dreaming"}), Some(unknown)),
            (
                json!({"verdict": "passed", "gate_conclusion": "dreaming"}),
                Some(unknown),
            ),
            (
                json!({"verdict": "passed", "screens": [{"verdict": "dreaming"}]}),
                Some(unknown),
            ),
            (
                json!({"already_assessed": true, "verdict": "dreaming"}),
                Some(unknown),
            ),
            (json!({"already_assessed": false}), Some(unknown)),
            (json!({}), Some(unknown)),
            (Value::Null, Some(unknown)),
        ] {
            let (_, jobs) = jobs_at(1_000);
            let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
            let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
            spawn_pull(&jobs, &pool);
            jobs.finish(pending_pull(&jobs), Ok(answer.clone()));
            let ended = jobs.take_ended().remove("acme/app").unwrap();
            let reasons: Vec<_> = ended.iter().map(|hold| hold.reason).collect();
            assert_eq!(reasons, Vec::from_iter(held), "{answer}");
            assert!(jobs.owed_pulls("acme/app").is_empty());
            assert!(wakes(&jobs).is_empty());
        }
    }

    #[tokio::test]
    async fn an_unstored_hold_outlives_any_number_of_completions_and_coalesces() {
        let (_, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        spawn_pull(&jobs, &pool);
        finish_with_error(&jobs, remote(ERR_INVALID_PARAMS));
        let refused = EndedHold {
            pr: 7,
            head: "head".into(),
            reason: REFUSED,
        };
        for pr in 100..=100 + RECENT_ASSESSMENTS as u64 {
            let mut other = assessment();
            other.revision.pr = pr;
            let key = ("acme/app".to_owned(), Target::Pull(pr));
            jobs.spawn(&pool, key.clone(), other, ready(Ok(None)));
            let request = {
                let state = jobs.state.lock().unwrap();
                let job = &state.active[&key];
                QueuedAssessment {
                    key: key.clone(),
                    id: job.id.clone(),
                    fingerprint: job.fingerprint.clone(),
                    screens: Arc::default(),
                    pr,
                }
            };
            jobs.finish(request, Ok(json!({"verdict": "passed"})));
            if pr % 50 == 0 {
                let unstored = jobs.take_ended().remove("acme/app").unwrap();
                jobs.announce_later("acme/app".into(), unstored.clone());
                jobs.announce_later("acme/app".into(), unstored);
            }
        }
        let ended = jobs.take_ended();
        assert_eq!(ended["acme/app"], BTreeSet::from([refused]));
        assert!(jobs.take_ended().is_empty());
    }

    #[tokio::test]
    async fn diagnostic_mirror_failure_defers_assessment_before_sending() {
        let (clock, jobs) = jobs_at(1_000);
        let reserved = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let tmp = tempfile::tempdir().unwrap();
        let pool = UnixRpcPool::new(tmp.path().join("unused-qa.sock"), Default::default());
        spawn_pull(&jobs, &pool);
        let request = pending_pull(&jobs);
        let id = request.id.clone();
        drop(reserved);
        run_assessment(
            Arc::downgrade(&jobs),
            jobs.slots.clone(),
            pool,
            request,
            ready(Err(io::Error::other("diagnostic mirror unavailable").into())),
        )
        .await;
        let Assessment {
            revision, policy, ..
        } = assessment();
        assert!(!jobs.launched(&id));
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::Deferred(1_060)
        );
        assert_eq!(wakes(&jobs), [1_060]);
        clock.advance(60);
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::RetryDue
        );
    }

    #[tokio::test(start_paused = true)]
    async fn an_assessment_task_that_panics_or_stalls_schedules_the_next_attempt() {
        type Prepare =
            fn() -> foreman_runtime::BoxFuture<'static, ForemandResult<Option<LaneHint>>>;
        let cases: [(&str, Prepare); 2] = [
            ("panic", || Box::pin(async { panic!("mirror handoff") })),
            ("stall", || Box::pin(pending())),
        ];
        for (name, prepare) in cases {
            let (_, jobs) = jobs_at(1_000);
            let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
            let Assessment {
                revision, policy, ..
            } = assessment();
            let key = ("acme/app".into(), Target::Pull(revision.pr));
            jobs.spawn(&pool, key, assessment(), prepare());
            timeout(ASSESSMENT_TIMEOUT, jobs.wakes.moved())
                .await
                .unwrap_or_else(|_| panic!("{name}: no attempt was scheduled"));
            assert_eq!(
                jobs.availability("acme/app", revision, policy),
                Availability::Deferred(1_060),
                "{name}"
            );
            assert_eq!(wakes(&jobs), [1_060], "{name}");
        }
    }

    #[tokio::test]
    async fn stopped_jobs_dispatch_and_schedule_nothing_more() {
        let (_, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        let Assessment {
            revision, policy, ..
        } = assessment();
        spawn_pull(&jobs, &pool);
        let sent = pending_pull(&jobs);
        assert!(jobs.mark_sent(&sent.key, &sent.id));
        spawn_default(&jobs, &pool, assessment());
        jobs.stop();
        jobs.finish(sent, Err(IpcError::UnexpectedEof));
        spawn_pull(&jobs, &pool);
        spawn_default(&jobs, &pool, assessment());
        assert!(wakes(&jobs).is_empty());
        let default = jobs.default_availability("acme/app", revision.head, false);
        assert_eq!(default, Availability::Ready);
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::Ready
        );
    }

    #[tokio::test]
    async fn an_assessment_still_connecting_sends_nothing_after_stop() {
        let (_, jobs) = jobs_at(1_000);
        let tmp = tempfile::tempdir().unwrap();
        let socket = tmp.path().join("qa.sock");
        let listener = UnixListener::bind(&socket).unwrap();
        let pool = UnixRpcPool::new(socket, Default::default());
        spawn_pull(&jobs, &pool);
        tokio::task::yield_now().await;
        let sent = |jobs: &AssessmentJobs| {
            let state = jobs.state.lock().unwrap();
            state.active.values().any(|job| job.sent)
        };
        assert!(sent(&jobs), "the task must be past its last stop check");
        jobs.stop();
        let (mut peer, _) = listener.accept().await.unwrap();
        let mut request = [0; 1];
        assert_eq!(peer.read(&mut request).await.unwrap(), 0);
    }

    #[tokio::test]
    async fn a_live_completed_head_outlasts_history_that_superseded_heads_do_not() {
        let (_, jobs) = jobs_at(1_000);
        let Assessment {
            revision, policy, ..
        } = assessment();
        let key = ("acme/app".to_owned(), Target::Pull(revision.pr));
        let complete = |key: JobKey, revision: PullRevision<'_>| {
            let fingerprint = Fingerprint::new(revision, policy);
            let mut state = jobs.state.lock().unwrap();
            state.record_outcome(key, fingerprint, Outcome::Completed);
        };
        complete(key.clone(), revision);
        jobs.abort_pull("acme/app", revision.pr, Some(revision));
        for n in 0..=RECENT_ASSESSMENTS {
            complete(default_key("acme/app", &n.to_string()), revision);
        }
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::Completed
        );

        for n in 0..RECENT_ASSESSMENTS * 2 {
            let head = n.to_string();
            let next = PullRevision {
                head: &head,
                ..revision
            };
            jobs.abort_pull("acme/app", revision.pr, Some(next));
            complete(key.clone(), next);
        }
        let known = jobs.state.lock().unwrap().outcomes.len();
        assert_eq!(known, RECENT_ASSESSMENTS + 1);
    }

    fn fail_default(jobs: &Arc<AssessmentJobs>, head: &str, error: IpcError) {
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        let (mut request, mut dispatched) = (assessment(), assessment());
        request.revision.head = head;
        dispatched.revision.head = head;
        spawn_default(jobs, &pool, dispatched);
        assert_eq!(available(jobs, head), Availability::Active, "{head}");
        let key = default_key("acme/app", head);
        let id = jobs.state.lock().unwrap().active[&key].id.clone();
        let request = QueuedAssessment {
            key,
            id,
            fingerprint: Fingerprint::new(request.revision, request.policy),
            screens: request.screens,
            pr: request.revision.pr,
        };
        jobs.finish(request, Err(error));
    }

    fn available(jobs: &AssessmentJobs, head: &str) -> Availability {
        jobs.default_availability("acme/app", head, false)
    }

    #[tokio::test]
    async fn default_branch_commits_keep_their_own_deadlines_under_the_pull_charging_rule() {
        let unreachable = IpcError::Connect {
            path: PathBuf::from("unused-qa.sock"),
            source: io::ErrorKind::ConnectionRefused.into(),
        };
        let (clock, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let mut expected = Vec::new();
        for (head, error, delay) in [
            ("a", remote("qa_error"), 60),
            ("b", unreachable, 15),
            ("c", remote(ERR_SHUTTING_DOWN), 15),
            ("d", remote(ERR_CONCURRENCY_LIMIT), 15),
            ("e", remote("cancelled"), 15),
            ("f", quota_resets_at(1_500), 495),
        ] {
            assert_eq!(available(&jobs, head), Availability::Ready, "{head}");
            fail_default(&jobs, head, error);
            let due = clock.get() + delay;
            assert_eq!(
                available(&jobs, head),
                Availability::Deferred(due),
                "{head}"
            );
            expected.push((format!("default_qa:acme/app@{head}"), due));
            clock.advance(1);
        }
        let schedule = jobs.wakes.schedule();
        let waiting = schedule.waiting().map(|(key, at)| (key.to_string(), at));
        assert_eq!(waiting.collect::<Vec<_>>(), expected);
    }

    #[test]
    fn a_merge_clears_the_misses_of_a_search_but_not_its_quota_reset() {
        let (clock, jobs) = jobs_at(1_000);
        let end = |ended| jobs.end_default_pass("acme/app", "head", ended);
        let merged = || jobs.default_availability("acme/app", "head", true);
        assert_eq!(end(Ok(DefaultPass::NoPull)), Some(1_060));
        assert_eq!(end(Ok(DefaultPass::NoPull)), Some(1_120));
        let quota = ForemandError::ConcurrencyLimit {
            message: "quota".into(),
            retry_at: Some(1_600),
        };
        assert_eq!(end(Err(quota)), Some(1_600));
        for now in [1_010, 1_599] {
            clock.set(now);
            assert_eq!(merged(), Availability::Deferred(1_600));
            assert_eq!(available(&jobs, "head"), Availability::Deferred(1_600));
        }
        clock.set(1_600);
        assert_eq!(available(&jobs, "head"), Availability::Ready);
        assert_eq!(end(Ok(DefaultPass::NoPull)), Some(1_660));
        assert_eq!(merged(), Availability::Ready);
    }

    #[tokio::test]
    async fn settled_commits_never_push_out_one_that_still_owes_a_retry() {
        let (clock, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        fail_default(&jobs, "assessed", remote("qa_error"));
        clock.advance(60);
        fail_default(&jobs, "assessed", remote("qa_error"));
        let quota = ForemandError::ConcurrencyLimit {
            message: "quota".into(),
            retry_at: Some(2_000),
        };
        let end = |head: &str, ended| jobs.end_default_pass("acme/app", head, ended);
        assert_eq!(end("refused", Err(quota)), Some(2_000));
        assert_eq!(end("searched", Ok(DefaultPass::NoPull)), Some(1_120));

        for n in 0..RECENT_ASSESSMENTS * 2 {
            let head = n.to_string();
            assert_eq!(end(&head, Ok(DefaultPass::Settled)), None);
            let Assessment {
                revision, policy, ..
            } = assessment();
            jobs.state.lock().unwrap().record_outcome(
                default_key("acme/app", &format!("assessed-{n}")),
                Fingerprint::new(revision, policy),
                Outcome::Completed,
            );
        }
        for (head, due) in [("assessed", 1_180), ("refused", 2_000), ("searched", 1_120)] {
            assert_eq!(
                available(&jobs, head),
                Availability::Deferred(due),
                "{head}"
            );
        }
        {
            let state = jobs.state.lock().unwrap();
            assert_eq!(state.outcomes.len(), RECENT_ASSESSMENTS + 1);
            assert_eq!(state.default_passes.len(), RECENT_ASSESSMENTS + 2);
        }

        clock.advance(120);
        assert_eq!(available(&jobs, "assessed"), Availability::RetryDue);
        fail_default(&jobs, "assessed", remote("qa_error"));
        assert_eq!(
            available(&jobs, "assessed"),
            Availability::Deferred(1_180 + 240)
        );
        assert_eq!(end("searched", Ok(DefaultPass::NoPull)), Some(1_180 + 120));
        assert_eq!(end("searched", Ok(DefaultPass::NoPull)), None);
        assert_eq!(available(&jobs, "searched"), Availability::Exhausted);
    }

    #[tokio::test]
    async fn failures_defer_only_the_affected_fingerprint_and_stop_at_six_attempts() {
        let (clock, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        let Assessment {
            revision, policy, ..
        } = assessment();
        let unreachable = IpcError::Connect {
            path: PathBuf::from("unused-qa.sock"),
            source: io::ErrorKind::ConnectionRefused.into(),
        };
        for (error, delay) in [
            (remote(ERR_CONCURRENCY_LIMIT), Some(15)),
            (remote("cancelled"), Some(30)),
            (remote(ERR_SHUTTING_DOWN), Some(60)),
            (unreachable, Some(120)),
            (remote("qa_error"), Some(60)),
            (IpcError::UnexpectedEof, Some(120)),
            (remote(ERR_CONCURRENCY_LIMIT), Some(15)),
            (quota_resets_at(1_510), Some(90)),
            (IpcError::Timeout(ASSESSMENT_TIMEOUT), Some(240)),
            (remote("qa_error"), Some(480)),
            (remote("qa_error"), Some(960)),
            (remote("qa_error"), None),
        ] {
            let case = error.to_string();
            let due = delay.map(|delay| clock.get() + delay);
            spawn_pull(&jobs, &pool);
            assert!(jobs.availability("acme/app", revision, policy) == Availability::Active);
            finish_with_error(&jobs, error);
            assert_eq!(wakes(&jobs), Vec::from_iter(due), "{case}");
            assert_eq!(jobs.owed_attempt("acme/app", revision.pr), due, "{case}");
            let deferred = due.map_or(Availability::Exhausted, Availability::Deferred);
            clock.advance(delay.unwrap_or(1_800) - 1);
            spawn_pull(&jobs, &pool);
            assert_eq!(
                jobs.availability("acme/app", revision, policy),
                deferred,
                "{case}"
            );
            assert!(jobs.availability("acme/app", revision, "changed") == Availability::Ready);
            clock.advance(1);
            run_wake(&jobs, clock.get());
            let due_now = jobs.availability("acme/app", revision, policy);
            assert_eq!(due_now.can_start(), due.is_some(), "{case}");
        }
        {
            let mut state = jobs.state.lock().unwrap();
            for n in 0..=RECENT_ASSESSMENTS {
                state.record_outcome(
                    default_key("acme/app", &n.to_string()),
                    Fingerprint::new(revision, policy),
                    Outcome::Completed,
                );
            }
        }
        clock.advance(3_600);
        spawn_pull(&jobs, &pool);
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::Exhausted
        );
    }

    #[tokio::test]
    async fn invalid_params_refuses_retries_for_only_that_fingerprint() {
        let (clock, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        let Assessment {
            revision, policy, ..
        } = assessment();

        spawn_pull(&jobs, &pool);
        finish_with_error(&jobs, remote(ERR_INVALID_PARAMS));
        assert!(wakes(&jobs).is_empty());
        clock.advance(60);
        assert_eq!(
            jobs.availability("acme/app", revision, policy),
            Availability::Exhausted
        );
        for (revision, policy) in [
            (
                PullRevision {
                    head: "new",
                    ..revision
                },
                policy,
            ),
            (
                PullRevision {
                    base: "new",
                    ..revision
                },
                policy,
            ),
            (revision, "new-policy"),
        ] {
            assert_eq!(
                jobs.availability("acme/app", revision, policy),
                Availability::Ready
            );
        }
    }

    #[test]
    fn queued_default_resumes_without_a_duplicate_after_a_slot_is_released() {
        let (send, mut received) = tokio::sync::mpsc::unbounded_channel();
        let server =
            foreman_test_support::MockUnixRpcServer::start("qa-founder.sock", move |op, params| {
                assert_eq!(op, "qa.assess");
                let (release, blocker) = std::sync::mpsc::channel();
                send.send((params.clone(), release)).unwrap();
                let _ = blocker.recv();
                Ok(json!({ "verdict": "passed" }))
            });
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let jobs = jobs_at(1_000).1;
                let _reserved = jobs.slots.clone().acquire_many_owned(3).await.unwrap();
                let blocker = jobs.slots.clone().acquire_owned().await.unwrap();
                let pool = UnixRpcPool::new(server.socket_path.clone(), Default::default());
                let revision = assessment().revision;
                spawn_default(&jobs, &pool, assessment());
                spawn_pull(&jobs, &pool);
                assert!(jobs.availability("acme/app", revision, "policy") == Availability::Active);
                assert!(jobs.abort_pull("acme/app", revision.pr, None).is_none());
                assert!(jobs.availability("acme/app", revision, "policy") == Availability::Ready);

                drop(blocker);
                let (first, release_first) =
                    tokio::time::timeout(Duration::from_secs(3), received.recv())
                        .await
                        .expect("queued default assessment did not run")
                        .unwrap();
                assert_eq!(first["target"], "default_branch");
                assert_eq!(first["head_sha"], revision.head);
                spawn_default(&jobs, &pool, assessment());
                let next_revision = PullRevision {
                    head: "next",
                    ..revision
                };
                spawn_default(
                    &jobs,
                    &pool,
                    Assessment {
                        revision: next_revision,
                        ..assessment()
                    },
                );
                release_first.send(()).unwrap();
                let (next, release_next) =
                    tokio::time::timeout(Duration::from_secs(3), received.recv())
                        .await
                        .expect("second default assessment did not run")
                        .unwrap();
                assert_eq!(next["head_sha"], next_revision.head);
                release_next.send(()).unwrap();
            });
    }

    #[test]
    fn an_assessment_names_a_lane_only_if_no_other_one_can_own_the_pull() {
        const FIRST: Uuid = Uuid::from_u128(1);
        let lane = |id: u128, issue, pr_number, state| LaneRecord {
            pr_number,
            state,
            ..starting_lane(&Uuid::from_u128(id).to_string(), "acme/app", issue, 1)
        };
        let own = || lane(1, 12, Some(7), LaneState::ParkedArmed);
        let pull = |branch: &str, closing_issues: &[u64]| PullRecord {
            branch: branch.into(),
            closing_issues: closing_issues.into(),
            ..make_pull("acme/app", 7, "head", "base")
        };
        let hint = Some(LaneHint {
            issue: 12,
            attempt_id: FIRST,
        });
        for (name, lanes, pull, expected) in [
            ("only lane", vec![own()], pull("feat/12-a", &[12]), hint),
            ("unlinked pull", vec![own()], pull("topic", &[]), hint),
            (
                "earlier attempt without a pull",
                vec![lane(2, 12, None, LaneState::Exited), own()],
                pull("feat/12-a", &[12]),
                hint,
            ),
            (
                "lane of another issue",
                vec![own(), lane(2, 13, None, LaneState::Running)],
                pull("feat/12-a", &[12]),
                hint,
            ),
            ("no lane", vec![], pull("feat/12-a", &[12]), None),
            (
                "two lanes",
                vec![own(), lane(2, 12, Some(7), LaneState::Exited)],
                pull("feat/12-a", &[12]),
                None,
            ),
            (
                "live successor",
                vec![own(), lane(2, 12, None, LaneState::Running)],
                pull("feat/12-a", &[12]),
                None,
            ),
            (
                "two issues",
                vec![own()],
                pull("feat/12-a", &[12, 13]),
                None,
            ),
            ("other branch", vec![own()], pull("feat/13-b", &[]), None),
        ] {
            assert_eq!(only_lane(&lanes, &pull), expected, "{name}");
        }
    }

    #[tokio::test]
    async fn a_request_carries_the_lane_hint_only_when_there_is_one() {
        let (_, jobs) = jobs_at(1_000);
        let _slots = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
        let pool = UnixRpcPool::new(PathBuf::from("unused-qa.sock"), Default::default());
        spawn_pull(&jobs, &pool);
        let request = pending_pull(&jobs);
        let hint = LaneHint {
            issue: 12,
            attempt_id: Uuid::nil(),
        };
        let params = request.params(Some(hint));
        assert_eq!(params["corr_issue"], 12);
        assert_eq!(params["corr_attempt_id"], json!(Uuid::nil()));
        let params = request.params(None);
        let sent = params.as_object().unwrap();
        assert!(!sent.contains_key("corr_issue") && !sent.contains_key("corr_attempt_id"));
    }

    #[tokio::test]
    async fn only_a_daemon_that_does_not_know_the_lane_hint_is_asked_again_without_it() {
        const HINT: LaneHint = LaneHint {
            issue: 12,
            attempt_id: Uuid::nil(),
        };
        let unknown = |field: &str| {
            format!(
                "invalid assess params: unknown field `{field}`, expected one of `repo`, `corr_issue`"
            )
        };
        let params = |message: String| Some((ERR_INVALID_PARAMS, message));
        let duplicate = "invalid input (screens): duplicate (review_id, run_name) pair";
        let quoting = format!(
            "invalid input (screen.run_name): screen '{}' has",
            unknown("corr_issue")
        );
        for (hint, refusal, calls, settled) in [
            (None, None, 1, Availability::Completed),
            (Some(HINT), None, 1, Availability::Completed),
            (
                Some(HINT),
                params(unknown("corr_issue")),
                2,
                Availability::Completed,
            ),
            (
                Some(HINT),
                params(unknown("corr_attempt_id")),
                2,
                Availability::Completed,
            ),
            (
                Some(HINT),
                params(unknown("screens2")),
                1,
                Availability::Exhausted,
            ),
            (
                Some(HINT),
                params("`corr_issue` must be > 0".into()),
                1,
                Availability::Exhausted,
            ),
            (
                Some(HINT),
                params(duplicate.into()),
                1,
                Availability::Exhausted,
            ),
            (Some(HINT), params(quoting), 1, Availability::Exhausted),
            (
                None,
                params(unknown("corr_issue")),
                1,
                Availability::Exhausted,
            ),
            (
                Some(HINT),
                Some(("qa_error", unknown("corr_issue"))),
                1,
                Availability::Deferred(1_060),
            ),
        ] {
            let (_, jobs) = jobs_at(1_000);
            let tmp = tempfile::tempdir().unwrap();
            let socket = tmp.path().join("qa.sock");
            let listener = UnixListener::bind(&socket).unwrap();
            let pool = UnixRpcPool::new(socket, Default::default());
            let reserved = jobs.slots.clone().acquire_many_owned(4).await.unwrap();
            spawn_pull(&jobs, &pool);
            let request = pending_pull(&jobs);
            drop(reserved);
            let hints = std::sync::Mutex::new(Vec::new());
            let serve = async {
                let (stream, _) = listener.accept().await.unwrap();
                let (mut reader, mut writer) = stream.into_split();
                let mut frames = FrameReader::new();
                while let Some(request) = frames
                    .read_json_frame::<RpcRequest, _>(&mut reader, MAX_CONTROL_FRAME_BYTES)
                    .await
                    .unwrap()
                {
                    let first = {
                        let mut hints = hints.lock().unwrap();
                        hints.push(request.params.get("corr_issue").is_some());
                        hints.len() == 1
                    };
                    let response = match &refusal {
                        Some((code, message)) if first => {
                            RpcResponse::err(request.id, RpcError::new(*code, message.clone()))
                        }
                        _ => RpcResponse::ok(request.id, json!({"verdict": "passed"})),
                    };
                    write_json_frame(&mut writer, &response, MAX_CONTROL_FRAME_BYTES)
                        .await
                        .unwrap();
                }
                pending::<()>().await;
            };
            let run = run_assessment(
                Arc::downgrade(&jobs),
                jobs.slots.clone(),
                pool,
                request,
                ready(Ok(hint)),
            );
            tokio::select! {
                () = run => {}
                () = serve => {}
            }
            let expected: Vec<_> = [hint.is_some(), false].into_iter().take(calls).collect();
            assert_eq!(*hints.lock().unwrap(), expected, "{refusal:?}");
            let Assessment {
                revision, policy, ..
            } = assessment();
            let availability = jobs.availability("acme/app", revision, policy);
            assert_eq!(availability, settled, "{refusal:?}");
        }
    }
}
