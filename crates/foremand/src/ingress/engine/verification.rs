use std::collections::{BTreeSet, HashSet};
use std::time::Duration;

use foreman_contract::config::parse_config;
use foreman_contract::gates::{GateState, GateStatus, VerificationGate, all_gates_passed};
use foreman_contract::pr_attention::{check_gate_state, required_verification_gates};
use foreman_protocol::events::ReviewLoopMetadata;
use foreman_protocol::{LaneResumeReason, MergeableLocal, WatchEvent};
use foreman_store::sidecar::{OwedFollowUp, PullFollowUp};
use foreman_store::tracker::PullEffects;
use foreman_store::{PullRecord, RepoRecord};
use tracing::warn;

use crate::core::CheckFence;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::snapshot_builder::{
    PAIR_REVIEW_CHECK, StoredReview, active_change_request, decode_pull_checks,
    latest_pair_reviews, normalize_check_state, pair_review_approved, parse_pull_checks,
    summarize_reviews, trusted_states,
};

use super::TrackerStateEngine;
use crate::ingress::{DeltaCheckRun, DeltaReview};

const REVIEWER_IDENTITY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Clone, Copy)]
pub(in crate::ingress) struct CheckUpdate<'a> {
    pub id: Option<u64>,
    pub action: Option<&'a str>,
    pub is_completed: bool,
    pub check_name: &'a str,
    pub normalized_state: &'a str,
    pub issuer: Option<&'a str>,
    pub app_id: Option<u64>,
    pub head_sha: &'a str,
}

pub(in crate::ingress) struct CheckSnapshot {
    /// Taken before `checks` was fetched.
    pub fence: CheckFence,
    pub checks: Vec<DeltaCheckRun>,
}

pub(in crate::ingress) struct PrHydrationUpdate<'a> {
    pub head_sha: &'a str,
    pub checks: Option<CheckSnapshot>,
    pub reviews: Option<Vec<DeltaReview>>,
}

enum CheckObservation<'a> {
    Single(CheckUpdate<'a>),
    Snapshot(CheckSnapshot),
}

impl CheckObservation<'_> {
    fn is_current(&self, fence: &CheckFence) -> bool {
        match self {
            Self::Single(_) => true,
            Self::Snapshot(snapshot) => snapshot.fence == *fence,
        }
    }
}

#[derive(Clone)]
enum ReviewObservation {
    Single {
        review: StoredReview,
        notify_changes: bool,
    },
    Snapshot(Vec<DeltaReview>),
}

struct VerificationUpdate<'a> {
    expected_head: Option<&'a str>,
    checks: Option<CheckObservation<'a>>,
    reviews: Option<ReviewObservation>,
}

pub(in crate::ingress) enum VerificationResult {
    Unknown,
    Closed,
    StaleHead,
    Applied {
        round: u32,
        /// The caller settles these with [`TrackerStateEngine::settle_all`].
        owed: Vec<OwedFollowUp>,
        checks_passed: bool,
        pair_review_succeeded: bool,
        pair_review_approved: bool,
        checks_changed: bool,
        reviews_changed: bool,
        /// The fetched checks were not applied, because the stored ones changed during the fetch.
        /// Reviews that would clear a change request are held back with them, so that a repeated
        /// fetch can decide the arm on current checks.
        stale_checks_dropped: bool,
    },
}

struct CheckTransitions {
    failure: Option<(String, bool)>,
    passed: bool,
    pair_review_succeeded: bool,
}

impl TrackerStateEngine<'_> {
    pub(in crate::ingress) async fn apply_check(
        &self,
        repo: &RepoRecord,
        pr_number: u64,
        check: CheckUpdate<'_>,
    ) -> ForemandResult<VerificationResult> {
        self.apply_verification(
            repo,
            pr_number,
            VerificationUpdate {
                expected_head: Some(check.head_sha),
                checks: Some(CheckObservation::Single(check)),
                reviews: None,
            },
        )
        .await
    }

    pub(in crate::ingress) async fn apply_review(
        &self,
        repo: &RepoRecord,
        pr_number: u64,
        review: StoredReview,
        notify_changes: bool,
    ) -> ForemandResult<VerificationResult> {
        self.apply_verification(
            repo,
            pr_number,
            VerificationUpdate {
                expected_head: None,
                checks: None,
                reviews: Some(ReviewObservation::Single {
                    review,
                    notify_changes,
                }),
            },
        )
        .await
    }

    pub(in crate::ingress) async fn apply_pr_checks_and_reviews(
        &self,
        repo: &RepoRecord,
        pr_number: u64,
        update: PrHydrationUpdate<'_>,
    ) -> ForemandResult<VerificationResult> {
        self.apply_verification(
            repo,
            pr_number,
            VerificationUpdate {
                expected_head: Some(update.head_sha),
                checks: update.checks.map(CheckObservation::Snapshot),
                reviews: update.reviews.map(ReviewObservation::Snapshot),
            },
        )
        .await
    }

    async fn apply_verification(
        &self,
        repo: &RepoRecord,
        pr_number: u64,
        update: VerificationUpdate<'_>,
    ) -> ForemandResult<VerificationResult> {
        let (name, core) = (&repo.repo, &self.ctx.core);
        let sent = update.reviews.as_ref();
        let attributed = self.attributed_loop_claim(name, pr_number, sent).await?;
        let lock = core.pr_lock(name, pr_number);
        let guard = lock.lock().await;
        let Some(mut pr) = core.store.get_pull(name, pr_number).await? else {
            return Ok(VerificationResult::Unknown);
        };
        if let Some(refused) = refused_update(&pr, update.expected_head) {
            return Ok(refused);
        }
        let now = core.clock.now_unix();
        let reviewer = core.reviewer_app_id();
        let fence = core.check_fence_of(name, pr_number, Some(&pr));
        let current = update
            .checks
            .as_ref()
            .map(|checks| checks.is_current(&fence));
        let stale_checks_dropped = current == Some(false);
        let checked = update
            .checks
            .filter(|_| !stale_checks_dropped)
            .map(|checks| ChecksUpdate::evaluate(&pr, repo, reviewer, checks))
            .transpose()?;
        let reviewed = update
            .reviews
            .map(|reviews| ReviewsUpdate::evaluate(&pr, reviews, now))
            .transpose()?
            .filter(|review| !(stale_checks_dropped && review.cleared_changes_requested))
            .map(|review| review.trusting_only(attributed.as_ref()));
        if checked.is_some() {
            core.record_checks_observed(name, pr_number);
        }
        let shows = |fact: fn(&ChecksUpdate) -> bool| checked.as_ref().is_some_and(fact);
        let checks_passed = shows(|check| check.transitions.passed);
        let pair_review_succeeded = shows(|check| check.transitions.pair_review_succeeded);
        let pair_review_approved = shows(|check| check.pair_review_approved);
        let (events, wake_reasons) =
            verification_events(&pr, checked.as_ref(), reviewed.as_ref(), now);
        let observed = (checked.as_ref(), reviewed.as_ref());
        let follow_ups = verification_follow_ups(&pr, repo, reviewer, observed, wake_reasons);
        let round = reviewed.as_ref().map_or(1, |review| review.round);
        let checks = checked
            .map(|check| check.json)
            .filter(|json| *json != pr.checks_json);
        let reviews = reviewed
            .map(|review| review.json)
            .filter(|json| *json != pr.reviews_json);
        let (checks_changed, reviews_changed) = (checks.is_some(), reviews.is_some());
        let mut owed = Vec::new();
        let mut binding = None;
        if checks.is_some() || reviews.is_some() || !follow_ups.is_empty() {
            pr.checks_json = checks.unwrap_or(pr.checks_json);
            pr.reviews_json = reviews.unwrap_or(pr.reviews_json);
            binding = Some(pr.clone());
            let effects = PullEffects {
                events,
                follow_ups,
                base_ref: None,
            };
            owed = core.commit_pull(pr, effects).await?;
        }
        drop(guard);
        if let Some(pull) = binding
            && let Err(error) = self.ctx.lifecycle.bind_linked_pull(&pull).await
        {
            warn!(repo = name, pr_number, %error, "could not bind linked PR to lane");
        }

        Ok(VerificationResult::Applied {
            round,
            owed,
            checks_passed,
            pair_review_succeeded,
            pair_review_approved,
            checks_changed,
            reviews_changed,
            stale_checks_dropped,
        })
    }
}

impl TrackerStateEngine<'_> {
    /// The loop metadata of the review that is about to request changes, once the reviewer App is
    /// known to have written it. GitHub names a review's author only by login, so a `Pair review`
    /// check of the same head links that login to the App ID.
    async fn attributed_loop_claim(
        &self,
        repo: &str,
        pr_number: u64,
        reviews: Option<&ReviewObservation>,
    ) -> ForemandResult<Option<LoopClaim>> {
        let Some(reviews) = reviews else {
            return Ok(None);
        };
        let sent = match reviews {
            ReviewObservation::Single { review, .. } => std::slice::from_ref(review),
            ReviewObservation::Snapshot(reviews) => reviews,
        };
        let stated = |review: &StoredReview| ReviewLoopMetadata::parse(review.body.as_deref()?);
        if !sent.iter().any(|review| stated(review).is_some()) {
            return Ok(None);
        }
        let core = &self.ctx.core;
        let (Some(writer), Some(pr)) = (
            core.tracker_write(),
            core.store.get_pull(repo, pr_number).await?,
        ) else {
            return Ok(None);
        };
        let update = ReviewsUpdate::evaluate(&pr, reviews.clone(), core.clock.now_unix())?;
        let Some(claim) = update.loop_claim.filter(|_| update.requested_changes) else {
            return Ok(None);
        };
        let github = GitHubGateway::new(&**writer, repo);
        let Ok(app_id) = github.reviewer_app_id() else {
            return Ok(None);
        };
        let checks = github.all_commit_check_runs(&claim.head_sha);
        let Ok(Ok(runs)) = tokio::time::timeout(REVIEWER_IDENTITY_TIMEOUT, checks).await else {
            warn!(
                repo,
                pr_number, "could not attribute the review's loop metadata"
            );
            return Ok(None);
        };
        let by_reviewer = runs
            .into_iter()
            .filter(|run| run.name.as_deref() == Some("Pair review"))
            .filter(|run| {
                let checked = run.head_sha.as_deref();
                checked.is_some_and(|sha| sha.eq_ignore_ascii_case(&claim.head_sha))
            })
            .filter_map(|run| run.app.filter(|app| app.id == Some(app_id))?.slug)
            .any(|slug| claim.author.eq_ignore_ascii_case(&format!("{slug}[bot]")));
        Ok(by_reviewer.then_some(claim))
    }
}

fn refused_update(pr: &PullRecord, expected_head: Option<&str>) -> Option<VerificationResult> {
    if !pr.state.eq_ignore_ascii_case("open") {
        return Some(VerificationResult::Closed);
    }
    expected_head
        .is_some_and(|head| !pr.head_sha.eq_ignore_ascii_case(head))
        .then_some(VerificationResult::StaleHead)
}

fn verification_follow_ups(
    pr: &PullRecord,
    repo: &RepoRecord,
    reviewer_app_id: Option<u64>,
    observed: (Option<&ChecksUpdate>, Option<&ReviewsUpdate>),
    wake_reasons: Vec<LaneResumeReason>,
) -> Vec<PullFollowUp> {
    if wake_reasons.is_empty()
        && verification_triggers_auto_arm(pr, repo, reviewer_app_id, observed)
    {
        return vec![PullFollowUp::Arm {
            head_sha: pr.head_sha.clone(),
        }];
    }
    let wakes = wake_reasons.into_iter();
    wakes.map(PullFollowUp::WakeLanes).collect()
}

fn verification_triggers_auto_arm(
    pr: &PullRecord,
    repo: &RepoRecord,
    reviewer_app_id: Option<u64>,
    (checks, reviews): (Option<&ChecksUpdate>, Option<&ReviewsUpdate>),
) -> bool {
    if checks
        .is_some_and(|check| check.transitions.passed || check.transitions.pair_review_succeeded)
    {
        return true;
    }
    if !reviews.is_some_and(|review| review.cleared_changes_requested) {
        return false;
    }
    let checks = parse_pull_checks(checks.map_or(pr.checks_json.as_str(), |check| &check.json));
    pair_review_approved(&checks, reviewer_app_id)
        && !has_failed_required_check(&checks, &required_checks(repo), reviewer_app_id)
}

struct ChecksUpdate {
    json: String,
    transitions: CheckTransitions,
    pair_review_approved: bool,
    gates: Vec<GateStatus>,
}

impl ChecksUpdate {
    fn evaluate(
        pr: &PullRecord,
        repo: &RepoRecord,
        reviewer: Option<u64>,
        observation: CheckObservation<'_>,
    ) -> ForemandResult<Self> {
        let previous = parse_pull_checks(&pr.checks_json);
        let (current, approved, pair_review_succeeded) = match observation {
            CheckObservation::Single(check) => {
                let current = upsert_check(previous.clone(), check);
                let approved = pair_review_approved(&current, reviewer);
                let completed = check.is_completed
                    && check.check_name == PAIR_REVIEW_CHECK
                    && check.normalized_state == "SUCCESS"
                    && approved
                    && latest_pair_reviews(&current, reviewer).iter().any(|entry| {
                        entry.id == check.id
                            && entry.app_id == check.app_id
                            && entry.issuer.as_deref() == check.issuer
                    });
                (current, approved, completed)
            }
            CheckObservation::Snapshot(snapshot) => {
                let current = normalize_checks(snapshot.checks);
                let approved = pair_review_approved(&current, reviewer);
                let completed = approved && !pair_review_approved(&previous, reviewer);
                (current, approved, completed)
            }
        };
        let required = required_checks(repo);
        let had_failed: HashSet<_> = failed_checks(&previous, reviewer).collect();
        let mut failures =
            failed_checks(&current, reviewer).filter(|name| !had_failed.contains(name));
        let first = failures.next();
        let failure = first
            .into_iter()
            .chain(failures)
            .map(|name| (name, check_required(&required, name)))
            .find(|(_, required)| *required)
            .or_else(|| first.map(|name| (name, false)))
            .map(|(name, required)| (name.to_owned(), required));
        let current_gates = required_gates(pr, &required, &current, reviewer);
        let passed = !current_gates.is_empty()
            && all_gates_passed(&current_gates)
            && !all_gates_passed(&required_gates(pr, &required, &previous, reviewer));
        Ok(Self {
            json: serde_json::to_string(&current)?,
            transitions: CheckTransitions {
                failure,
                passed,
                pair_review_succeeded,
            },
            pair_review_approved: approved,
            gates: current_gates,
        })
    }
}

fn failed_checks(
    checks: &[DeltaCheckRun],
    reviewer_app_id: Option<u64>,
) -> impl Iterator<Item = &str> {
    trusted_states(checks, reviewer_app_id)
        .filter(|(_, state)| check_gate_state(state) == GateState::Failed)
        .map(|(name, _)| name)
}

fn required_gates(
    pr: &PullRecord,
    required: &[String],
    checks: &[DeltaCheckRun],
    reviewer_app_id: Option<u64>,
) -> Vec<GateStatus> {
    let states = trusted_states(checks, reviewer_app_id);
    required_verification_gates(required, &pr.head_sha, states)
}

fn failed_gate(pr: &PullRecord, check_name: &str) -> GateStatus {
    GateStatus {
        gate: VerificationGate::from_check_name(check_name),
        head_sha: Some(pr.head_sha.clone()),
        state: GateState::Failed,
        lacks: Vec::new(),
        artifacts_url: None,
    }
}

/// The required gates of the stored head. Without configured required checks, only failed checks
/// are returned, so an empty list never means that every check passed.
pub(crate) fn pull_verification_gates(
    pr: &PullRecord,
    required: &[String],
    reviewer_app_id: Option<u64>,
) -> ForemandResult<Vec<GateStatus>> {
    let checks = decode_pull_checks(&pr.checks_json)?;
    if !required.is_empty() {
        return Ok(required_gates(pr, required, &checks, reviewer_app_id));
    }
    let failed: BTreeSet<_> = failed_checks(&checks, reviewer_app_id).collect();
    Ok(failed
        .into_iter()
        .map(|name| failed_gate(pr, name))
        .collect())
}

struct ReviewsUpdate {
    json: String,
    round: u32,
    requested_changes: bool,
    cleared_changes_requested: bool,
    loop_claim: Option<LoopClaim>,
}

/// Loop metadata as its review states it, from an author not yet checked.
#[derive(PartialEq, Eq)]
struct LoopClaim {
    head_sha: String,
    author: String,
    metadata: ReviewLoopMetadata,
}

impl LoopClaim {
    /// `None` unless the active change request reviewed the PR's current head.
    fn of_active(pr: &PullRecord, reviews: &[StoredReview]) -> Option<Self> {
        let active = active_change_request(reviews)?;
        let reviewed = active.commit_id.as_deref().filter(|sha| !sha.is_empty())?;
        Some(Self {
            head_sha: reviewed
                .eq_ignore_ascii_case(&pr.head_sha)
                .then(|| pr.head_sha.clone())?,
            author: active.author.clone()?,
            metadata: ReviewLoopMetadata::parse(active.body.as_deref()?)?,
        })
    }
}

impl ReviewsUpdate {
    fn trusting_only(mut self, attributed: Option<&LoopClaim>) -> Self {
        self.loop_claim = self.loop_claim.filter(|claim| Some(claim) == attributed);
        self
    }

    fn evaluate(pr: &PullRecord, observation: ReviewObservation, now: i64) -> ForemandResult<Self> {
        let (reviews, notify_changes) = match observation {
            ReviewObservation::Single {
                review,
                notify_changes,
            } => (upsert_review(&pr.reviews_json, review, now), notify_changes),
            ReviewObservation::Snapshot(mut reviews) => {
                for review in &mut reviews {
                    review.state.make_ascii_lowercase();
                }
                (reviews, true)
            }
        };
        let json = serde_json::to_string(&reviews)?;
        let before = summarize_reviews(&pr.reviews_json);
        let after = summarize_reviews(&json);
        let cleared_changes_requested =
            before.has_active_changes_requested && !after.has_active_changes_requested;
        let requested_changes = notify_changes
            && after.has_active_changes_requested
            && (!before.has_active_changes_requested
                || after.changes_requested_rounds > before.changes_requested_rounds);
        let round = u32::try_from(after.changes_requested_rounds)
            .unwrap_or(u32::MAX)
            .max(1);
        Ok(Self {
            json,
            round,
            requested_changes,
            cleared_changes_requested,
            loop_claim: LoopClaim::of_active(pr, &reviews),
        })
    }
}

fn verification_events(
    pr: &PullRecord,
    checks: Option<&ChecksUpdate>,
    reviews: Option<&ReviewsUpdate>,
    now: i64,
) -> (Vec<WatchEvent>, Vec<LaneResumeReason>) {
    let mut events = Vec::new();
    let mut wake_reasons = Vec::new();
    if let Some(checks) = checks {
        if let Some((check_name, required)) = &checks.transitions.failure {
            let mut gates = checks.gates.clone();
            if !gates
                .iter()
                .any(|status| status.gate.check_name == *check_name)
            {
                gates.push(failed_gate(pr, check_name));
            }
            events.push(WatchEvent::CheckFailed {
                repo: pr.repo.clone(),
                pr_number: Some(pr.number),
                check_name: check_name.clone(),
                head_sha: pr.head_sha.clone(),
                gates,
                ts_unix: now,
            });
            if *required {
                wake_reasons.push(LaneResumeReason::CheckFailed);
            }
        }
        if checks.transitions.passed {
            events.push(WatchEvent::ChecksPassed {
                repo: pr.repo.clone(),
                pr_number: pr.number,
                head_sha: pr.head_sha.clone(),
                gates: checks.gates.clone(),
                ts_unix: now,
            });
        }
    }
    if let Some(review) = reviews.filter(|review| review.requested_changes) {
        let claim = review.loop_claim.as_ref();
        let metadata = claim.map(|claim| claim.metadata.clone());
        let metadata = metadata.unwrap_or_default();
        events.push(WatchEvent::ReviewChangesRequested {
            repo: pr.repo.clone(),
            pr_number: pr.number,
            round: review.round,
            changed_lines: metadata.changed_lines,
            diff_growth: metadata.diff_growth,
            oscillation_warning: metadata.oscillation_warning,
            ts_unix: now,
        });
        wake_reasons.push(LaneResumeReason::ReviewChangesRequested);
    }
    (events, wake_reasons)
}

fn normalize_checks(mut checks: Vec<DeltaCheckRun>) -> Vec<DeltaCheckRun> {
    for check in &mut checks {
        check.state = normalize_check_state(&check.state);
    }
    checks
}

fn stale_check_run(old: &DeltaCheckRun, update: CheckUpdate<'_>) -> bool {
    if update.id < old.id {
        return true;
    }
    if update.is_completed || old.state == "PENDING" || update.action == Some("rerequested") {
        return false;
    }
    match old.id {
        Some(_) => update.id == old.id,
        None => update.id.is_none() && update.action == Some("created"),
    }
}

fn upsert_check(mut current: Vec<DeltaCheckRun>, update: CheckUpdate<'_>) -> Vec<DeltaCheckRun> {
    let exact = update
        .id
        .and_then(|id| current.iter().position(|check| check.id == Some(id)));
    let matched = match exact {
        Some(index) => current.get_mut(index),
        None => current
            .iter_mut()
            .filter(|check| {
                check.name == update.check_name
                    && check.issuer.as_deref() == update.issuer
                    && check.app_id == update.app_id
                    && (update.issuer.is_some() || check.id.is_some() == update.id.is_some())
            })
            .max_by_key(|check| check.id),
    };
    if matched
        .as_deref()
        .is_some_and(|check| stale_check_run(check, update))
    {
        return current;
    }

    let state = if update.is_completed {
        update.normalized_state
    } else {
        "PENDING"
    };
    let entry = DeltaCheckRun {
        name: update.check_name.to_owned(),
        state: state.to_owned(),
        issuer: update.issuer.map(ToOwned::to_owned),
        id: update.id,
        app_id: update.app_id,
    };
    if let Some(old) = matched {
        *old = entry;
    } else {
        current.push(entry);
    }
    current
}

fn upsert_review(json: &str, mut review: StoredReview, now: i64) -> Vec<StoredReview> {
    let mut reviews: Vec<StoredReview> = serde_json::from_str(json).unwrap_or_default();
    let existing = match review.id {
        Some(id) => reviews.iter_mut().find(|old| old.id == Some(id)),
        None if review.state == "dismissed" => reviews.iter_mut().rev().find(|old| {
            old.author
                .as_deref()
                .zip(review.author.as_deref())
                .is_some_and(|(old, new)| old.eq_ignore_ascii_case(new))
                && old.state.eq_ignore_ascii_case("changes_requested")
        }),
        None => None,
    };
    if let Some(old) = existing {
        review.submitted_at = review.submitted_at.or(old.submitted_at).or(Some(now));
        *old = review;
    } else {
        review.submitted_at = review.submitted_at.or(Some(now));
        reviews.push(review);
    }
    reviews
}

/// Treats each check as required when no explicit required check list is available.
pub fn is_required_check(repo: &RepoRecord, name: &str) -> bool {
    check_required(&required_checks(repo), name)
}

pub(crate) fn decode_required_checks(repo: &RepoRecord) -> ForemandResult<Vec<String>> {
    let raw = repo.config_yaml.as_deref().unwrap_or_default();
    if raw.trim().is_empty() {
        return Ok(Vec::new());
    }
    let config = parse_config(raw).map_err(|err| ForemandError::Plan(err.to_string()))?;
    Ok(config.merge.required_checks)
}

pub(crate) fn required_checks(repo: &RepoRecord) -> Vec<String> {
    decode_required_checks(repo).unwrap_or_default()
}

fn check_required(required: &[String], name: &str) -> bool {
    required.is_empty() || required.iter().any(|check| check == name)
}

fn has_failed_required_check(
    checks: &[DeltaCheckRun],
    required: &[String],
    reviewer_app_id: Option<u64>,
) -> bool {
    failed_checks(checks, reviewer_app_id).any(|name| check_required(required, name))
}

/// Whether an open pull request still has the problem its parked lanes were to be woken for.
pub(crate) fn wake_still_applies(
    pull: &PullRecord,
    repo: &RepoRecord,
    reason: LaneResumeReason,
    reviewer_app_id: Option<u64>,
) -> bool {
    match reason {
        LaneResumeReason::Conflict => pull.mergeable_local == MergeableLocal::Conflicting,
        LaneResumeReason::CheckFailed => has_failed_required_check(
            &parse_pull_checks(&pull.checks_json),
            &required_checks(repo),
            reviewer_app_id,
        ),
        LaneResumeReason::ReviewChangesRequested => {
            summarize_reviews(&pull.reviews_json).has_active_changes_requested
        }
        LaneResumeReason::Stalled | LaneResumeReason::Manual | LaneResumeReason::Retry => false,
    }
}

pub(crate) fn verification_blocks_parking(
    pull: &PullRecord,
    required: &[String],
    reviewer_app_id: Option<u64>,
) -> bool {
    let checks = parse_pull_checks(&pull.checks_json);
    has_failed_required_check(&checks, required, reviewer_app_id)
        || summarize_reviews(&pull.reviews_json).has_active_changes_requested
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_checks_without_ids_only_ignore_unnumbered_check_creation() {
        for (previous, action, id, state, stored_id) in [
            ("SUCCESS", Some("created"), None, "SUCCESS", None),
            ("SUCCESS", Some("created"), Some(100), "PENDING", Some(100)),
            (
                "SUCCESS",
                Some("rerequested"),
                Some(100),
                "PENDING",
                Some(100),
            ),
            ("SUCCESS", None, None, "PENDING", None),
            ("FAILURE", None, None, "PENDING", None),
        ] {
            let issuer = if action.is_some() {
                "pair"
            } else {
                "status:bot"
            };
            let legacy = format!(r#"[{{"name":"CI","state":"{previous}","issuer":"{issuer}"}}]"#);
            let checks = upsert_check(
                parse_pull_checks(&legacy),
                CheckUpdate {
                    id,
                    action,
                    is_completed: false,
                    check_name: "CI",
                    normalized_state: "PENDING",
                    issuer: Some(issuer),
                    app_id: None,
                    head_sha: "head",
                },
            );
            assert_eq!(checks.len(), 1);
            assert_eq!((checks[0].state.as_str(), checks[0].id), (state, stored_id));
        }
    }
}
