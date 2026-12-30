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

use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::snapshot_builder::{
    StoredReview, active_change_request, normalize_check_state, summarize_reviews,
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
    pub head_sha: &'a str,
}

pub(in crate::ingress) struct PrHydrationUpdate<'a> {
    pub head_sha: &'a str,
    pub checks: Option<Vec<DeltaCheckRun>>,
    pub reviews: Option<Vec<DeltaReview>>,
}

enum CheckObservation<'a> {
    Single(CheckUpdate<'a>),
    Snapshot(Vec<DeltaCheckRun>),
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
        checks_changed: bool,
        reviews_changed: bool,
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
        let name = &repo.repo;
        let core = &self.ctx.core;
        let sent = update.reviews.as_ref();
        let attributed = self.attributed_loop_claim(name, pr_number, sent).await?;
        let lock = core.pr_lock(name, pr_number);
        let guard = lock.lock().await;
        let Some(mut pr) = core.store.get_pull(name, pr_number).await? else {
            return Ok(VerificationResult::Unknown);
        };
        if !pr.state.eq_ignore_ascii_case("open") {
            return Ok(VerificationResult::Closed);
        }
        if update
            .expected_head
            .is_some_and(|head| !pr.head_sha.eq_ignore_ascii_case(head))
        {
            return Ok(VerificationResult::StaleHead);
        }
        let now = core.clock.now_unix();
        let checked = update
            .checks
            .map(|checks| ChecksUpdate::evaluate(&pr, repo, checks))
            .transpose()?;
        let reviewed = update
            .reviews
            .map(|reviews| ReviewsUpdate::evaluate(&pr, reviews, now))
            .transpose()?
            .map(|review| review.trusting_only(attributed.as_ref()));
        let checks_passed = checked
            .as_ref()
            .is_some_and(|check| check.transitions.passed);
        let (events, wake_reasons) =
            verification_events(&pr, checked.as_ref(), reviewed.as_ref(), now);
        let mut follow_ups: Vec<_> = wake_reasons
            .into_iter()
            .map(PullFollowUp::WakeLanes)
            .collect();
        if follow_ups.is_empty()
            && verification_triggers_auto_arm(&pr, repo, checked.as_ref(), reviewed.as_ref())
        {
            follow_ups.push(PullFollowUp::Arm {
                head_sha: pr.head_sha.clone(),
            });
        }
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
            checks_changed,
            reviews_changed,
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
            .filter_map(|run| run.app.filter(|app| app.id == app_id)?.slug)
            .any(|slug| claim.author.eq_ignore_ascii_case(&format!("{slug}[bot]")));
        Ok(by_reviewer.then_some(claim))
    }
}

fn verification_triggers_auto_arm(
    pr: &PullRecord,
    repo: &RepoRecord,
    checks: Option<&ChecksUpdate>,
    reviews: Option<&ReviewsUpdate>,
) -> bool {
    if checks
        .is_some_and(|check| check.transitions.passed || check.transitions.pair_review_succeeded)
    {
        return true;
    }
    if !reviews.is_some_and(|review| review.cleared_changes_requested) {
        return false;
    }
    let checks = parse_stored_checks(checks.map_or(pr.checks_json.as_str(), |check| &check.json));
    checks.iter().any(passing_pair_review)
        && !has_failed_required_check(&checks, &required_checks(repo))
}

struct ChecksUpdate {
    json: String,
    transitions: CheckTransitions,
    gates: Vec<GateStatus>,
}

impl ChecksUpdate {
    fn evaluate(
        pr: &PullRecord,
        repo: &RepoRecord,
        observation: CheckObservation<'_>,
    ) -> ForemandResult<Self> {
        let previous = parse_stored_checks(&pr.checks_json);
        let (current, pair_review_succeeded) = match observation {
            CheckObservation::Single(check) => {
                let current = upsert_check(previous.clone(), check);
                let completed = check.is_completed
                    && check.check_name.eq_ignore_ascii_case("Pair review")
                    && check.normalized_state == "SUCCESS"
                    && current.iter().any(|entry| {
                        passing_pair_review(entry)
                            && entry.id == check.id
                            && entry.issuer.as_deref() == check.issuer
                    });
                (current, completed)
            }
            CheckObservation::Snapshot(checks) => {
                let current = normalize_checks(checks);
                let completed = current.iter().any(passing_pair_review)
                    && !previous.iter().any(passing_pair_review);
                (current, completed)
            }
        };
        let required = required_checks(repo);
        let had_failed: HashSet<_> = previous
            .iter()
            .filter(|check| check_gate_state(&check.state) == GateState::Failed)
            .map(|check| check.name.as_str())
            .collect();
        let mut failures = current.iter().filter(|check| {
            check_gate_state(&check.state) == GateState::Failed
                && !had_failed.contains(check.name.as_str())
        });
        let first = failures.next();
        let failure = first
            .into_iter()
            .chain(failures)
            .map(|check| (check.name.as_str(), check_required(&required, &check.name)))
            .find(|(_, required)| *required)
            .or_else(|| first.map(|check| (check.name.as_str(), false)))
            .map(|(name, required)| (name.to_owned(), required));
        let current_gates = required_gates(pr, &required, &current);
        let passed = !current_gates.is_empty()
            && all_gates_passed(&current_gates)
            && !all_gates_passed(&required_gates(pr, &required, &previous));
        Ok(Self {
            json: serde_json::to_string(&current)?,
            transitions: CheckTransitions {
                failure,
                passed,
                pair_review_succeeded,
            },
            gates: current_gates,
        })
    }
}

fn required_gates(
    pr: &PullRecord,
    required: &[String],
    checks: &[DeltaCheckRun],
) -> Vec<GateStatus> {
    required_verification_gates(
        required,
        &pr.head_sha,
        checks
            .iter()
            .map(|check| (check.name.as_str(), check.state.as_str())),
    )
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
) -> ForemandResult<Vec<GateStatus>> {
    let checks = decode_stored_checks(&pr.checks_json)?;
    if !required.is_empty() {
        return Ok(required_gates(pr, required, &checks));
    }
    let failed: BTreeSet<_> = checks
        .iter()
        .filter(|check| check_gate_state(&check.state) == GateState::Failed)
        .map(|check| check.name.as_str())
        .collect();
    Ok(failed
        .into_iter()
        .map(|name| failed_gate(pr, name))
        .collect())
}

fn passing_pair_review(check: &DeltaCheckRun) -> bool {
    check.name.eq_ignore_ascii_case("Pair review") && check.state == "SUCCESS"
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

fn decode_stored_checks(raw: &str) -> serde_json::Result<Vec<DeltaCheckRun>> {
    serde_json::from_str(raw).map(normalize_checks)
}

fn parse_stored_checks(raw: &str) -> Vec<DeltaCheckRun> {
    if raw.trim().is_empty() {
        return Vec::new();
    }
    decode_stored_checks(raw).unwrap_or_else(|err| {
        warn!(error = %err, "failed to deserialize pulls.checks_json");
        Vec::new()
    })
}

fn normalize_checks(mut checks: Vec<DeltaCheckRun>) -> Vec<DeltaCheckRun> {
    for check in &mut checks {
        check.state = normalize_check_state(&check.state);
    }
    checks
}

fn stale_check_run(old: &DeltaCheckRun, update: CheckUpdate<'_>) -> bool {
    if update.id.zip(old.id).is_some_and(|(new, old)| new < old) {
        return true;
    }
    if update.is_completed || old.state == "PENDING" || update.action == Some("rerequested") {
        return false;
    }
    match (update.id, old.id) {
        (Some(id), Some(old_id)) => id == old_id,
        (_, None) => update.action == Some("created"),
        (None, Some(_)) => false,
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

fn has_failed_required_check(checks: &[DeltaCheckRun], required: &[String]) -> bool {
    checks.iter().any(|check| {
        check_required(required, &check.name) && check_gate_state(&check.state) == GateState::Failed
    })
}

/// Whether an open pull request still has the problem its parked lanes were to be woken for.
pub(crate) fn wake_still_applies(
    pull: &PullRecord,
    repo: &RepoRecord,
    reason: LaneResumeReason,
) -> bool {
    match reason {
        LaneResumeReason::Conflict => pull.mergeable_local == MergeableLocal::Conflicting,
        LaneResumeReason::CheckFailed => has_failed_required_check(
            &parse_stored_checks(&pull.checks_json),
            &required_checks(repo),
        ),
        LaneResumeReason::ReviewChangesRequested => {
            summarize_reviews(&pull.reviews_json).has_active_changes_requested
        }
        LaneResumeReason::Stalled | LaneResumeReason::Manual | LaneResumeReason::Retry => false,
    }
}

pub(crate) fn verification_blocks_parking(pull: &PullRecord, required: &[String]) -> bool {
    has_failed_required_check(&parse_stored_checks(&pull.checks_json), required)
        || summarize_reviews(&pull.reviews_json).has_active_changes_requested
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn completed_checks_without_ids_only_ignore_late_check_creation() {
        for (previous, action, id, state, stored_id) in [
            ("SUCCESS", Some("created"), Some(100), "SUCCESS", None),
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
                parse_stored_checks(&legacy),
                CheckUpdate {
                    id,
                    action,
                    is_completed: false,
                    check_name: "CI",
                    normalized_state: "PENDING",
                    issuer: Some(issuer),
                    head_sha: "head",
                },
            );
            assert_eq!(checks.len(), 1);
            assert_eq!((checks[0].state.as_str(), checks[0].id), (state, stored_id));
        }
    }
}
