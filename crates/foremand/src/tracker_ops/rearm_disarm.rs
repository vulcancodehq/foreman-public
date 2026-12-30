mod disarm;
mod rearm;

use foreman_contract::config::MergeMethod;
use foreman_contract::pr_attention::required_verification_gates;
use foreman_github::{GitHubError, GraphQlErrorItem};
use foreman_protocol::events::LaneExitDetails;
use foreman_protocol::gates::{all_gates_passed, blocking_gates};
use foreman_protocol::{LaneExitOutcome, WatchEvent};
use foreman_runtime::BoxFuture;
use foreman_store::{
    EventRecord, LateConflictDisarmPhase, LateConflictDisarmRecord, PullRecord, format_rfc3339_utc,
};
use thiserror::Error;
use uuid::Uuid;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{Disarm, DisarmState, GitHubGateway, PullWrite};
use crate::snapshot_builder::{
    StoredReview, normalize_check_run_state, normalize_check_state, parse_snapshot_checks,
    summarize_reviews,
};

use super::{
    is_open,
    write_tx::{apply_live_pull, store_written_pull},
};

pub use disarm::handle_disarm;
pub use rearm::handle_rearm;
pub(crate) use rearm::{ArmingGates, ArmingMode};

const MAX_LANE_HISTORY_EVENTS: usize = 10_000;

async fn automatic_arming_refusal(
    core: &DaemonCore,
    pull: &PullRecord,
    disarm: &DisarmState,
) -> ForemandResult<Option<String>> {
    let reason = match disarm {
        DisarmState::NotDisarmed => return Ok(None),
        DisarmState::NewerHead if approved_at_head(pull) => return Ok(None),
        DisarmState::NewerHead => {
            "auto-merge was switched off and the newer head is not approved yet".to_owned()
        }
        DisarmState::Standing(disarm) if handed_back_after(core, pull, disarm).await? => {
            return Ok(None);
        }
        DisarmState::Standing(disarm) => {
            let actor = match disarm.actor.as_str() {
                "" => "a deleted account",
                login => login,
            };
            let at = format_rfc3339_utc(disarm.at);
            format!("{actor} switched auto-merge off at {at}")
        }
        DisarmState::Unknown => "cannot tell whether an earlier disarm still applies".to_owned(),
    };
    let PullRecord { repo, number, .. } = pull;
    Ok(Some(format!(
        "{reason}; arm it with `foreman rearm {repo} --pr {number}`"
    )))
}

/// The stored checks belong to the stored head, and a head change discards them.
pub(crate) fn approved_at_head(pull: &PullRecord) -> bool {
    let reviews = pull.reviews_json.trim();
    if !reviews.is_empty() && serde_json::from_str::<Vec<StoredReview>>(reviews).is_err() {
        return false;
    }
    let checks = parse_snapshot_checks(&pull.checks_json);
    let mut pair_reviews = checks
        .iter()
        .filter(|check| check.name.eq_ignore_ascii_case("Pair review"))
        .peekable();
    pair_reviews.peek().is_some()
        && pair_reviews.all(|check| check.state == "SUCCESS")
        && !summarize_reviews(reviews).has_active_changes_requested
}

/// Whether a lane made this disarm and then handed the PR back. All lanes act as one GitHub App, so
/// only stored events show whose run the disarm fell in.
async fn handed_back_after(
    core: &DaemonCore,
    pull: &PullRecord,
    disarm: &Disarm,
) -> ForemandResult<bool> {
    if !disarm.by_opening_bot {
        return Ok(false);
    }
    let oldest = core.store.query_events_since(None, 0, 1).await?;
    if oldest
        .first()
        .is_none_or(|event| event.seq > 1 && event.created_at >= disarm.at)
    {
        return Ok(false);
    }
    let lanes = core.store.list_lanes_for_repo(&pull.repo).await?;
    for lane in lanes
        .iter()
        .filter(|lane| lane.pr_number == Some(pull.number) && lane.started_at <= disarm.at)
    {
        let Ok(attempt) = lane.attempt_id.parse() else {
            continue;
        };
        let newest_first = core
            .store
            .query_events_since_time(Some(&pull.repo), lane.started_at, MAX_LANE_HISTORY_EVENTS)
            .await?;
        if newest_first.len() < MAX_LANE_HISTORY_EVENTS
            && handed_back_from_run_at(disarm.at, &newest_first, attempt, pull.number)
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// Whether the attempt was running at `at` and every run it had in that second handed the PR back.
/// A run counts only if its start is still stored.
fn handed_back_from_run_at(at: i64, newest_first: &[EventRecord], attempt: Uuid, pr: u64) -> bool {
    let mut since = i64::MIN;
    let mut running = false;
    let mut handed_back = false;
    for record in newest_first.iter().rev() {
        let Ok(event) = serde_json::from_str(&record.payload_json) else {
            return false;
        };
        let (attempt_id, ended) = match event {
            WatchEvent::LaneStarted { attempt_id, .. }
            | WatchEvent::LaneResumed { attempt_id, .. } => (attempt_id, None),
            WatchEvent::LaneParkedArmed { attempt_id, .. } => (attempt_id, Some(false)),
            WatchEvent::LaneExited {
                attempt_id,
                exit,
                outcome,
                pr: exit_pr,
                details,
                ..
            } => {
                let returned = exit_pr == Some(pr) && is_hand_back(outcome, exit, &details);
                (attempt_id, Some(returned))
            }
            _ => continue,
        };
        if attempt_id != attempt {
            continue;
        }
        if since <= at && record.created_at >= at && (running || ended.is_some()) {
            if !running || ended != Some(true) {
                return false;
            }
            handed_back = true;
        }
        since = record.created_at;
        running = ended.is_none();
    }
    handed_back && !(running && since <= at)
}

/// A lane that hands back before foremand sees its disarm is stored as `exited_with_pr`, with its
/// report among the disagreements.
fn is_hand_back(outcome: Option<String>, exit: LaneExitOutcome, details: &LaneExitDetails) -> bool {
    if exit != (LaneExitOutcome::Exited { code: 0 }) {
        return false;
    }
    match outcome.as_deref() {
        Some("hand_back" | "ask_user") => true,
        Some("exited_with_pr") => details.disagreements.iter().flatten().any(|reason| {
            matches!(
                reason.as_str(),
                "lane reported outcome hand_back, resolved exited_with_pr"
                    | "lane reported outcome ask_user, resolved exited_with_pr"
            )
        }),
        _ => false,
    }
}

/// Returns GitHub's time for the read, or 0 for a dry run.
async fn refresh_pull(
    core: &DaemonCore,
    pull: &mut PullRecord,
    dry_run: bool,
) -> ForemandResult<Result<i64, ForemandError>> {
    if dry_run {
        return Ok(Ok(0));
    }
    let live = GitHubGateway::for_repo(core, &pull.repo)?
        .live_pull(pull.number)
        .await;
    let live = match live {
        Ok(live) => live,
        Err(error) => return Ok(Err(error)),
    };
    core.confirm_head(pull, &live.head_sha, live.updated_at);
    apply_live_pull(pull, &live);
    if is_open(&pull.state) && pull.auto_merge {
        record_live_armed(core, pull, live.updated_at, None).await?;
    }
    Ok(Ok(live.updated_at))
}

pub(crate) enum AutoMerge {
    Enable {
        method: MergeMethod,
        required_checks: Vec<String>,
    },
    Disable {
        /// The issue whose lane conflicts, when the disarm must not raise alerts.
        late_conflict: Option<u64>,
    },
}

impl AutoMerge {
    pub(crate) const DISABLE: Self = Self::Disable {
        late_conflict: None,
    };
}

pub(crate) enum AutoMergeOutcome {
    Armed,
    Merged,
    Disabled,
}

/// Why GitHub did not change auto-merge.
#[derive(Debug, Error)]
pub(crate) enum AutoMergeFailure {
    /// GitHub answered the change itself with a refusal, or it was no longer allowed.
    #[error(transparent)]
    Refused(ForemandError),
    /// GitHub decided nothing, for example because the pull request could not be looked up.
    #[error(transparent)]
    Undecided(ForemandError),
}

impl AutoMergeFailure {
    fn of_mutation(error: ForemandError) -> Self {
        let refused = graphql_errors(&error).iter().any(|error| {
            matches!(
                error.error_type.as_deref(),
                Some("UNPROCESSABLE" | "FORBIDDEN")
            )
        });
        if refused {
            Self::Refused(error)
        } else {
            Self::Undecided(error)
        }
    }

    /// Returns GitHub's refusal, or as the error whatever kept GitHub from deciding.
    pub(crate) fn into_refusal(self) -> ForemandResult<ForemandError> {
        match self {
            Self::Refused(refusal) => Ok(refusal),
            Self::Undecided(error) => Err(error),
        }
    }
}

impl From<AutoMergeFailure> for ForemandError {
    fn from(failure: AutoMergeFailure) -> Self {
        match failure {
            AutoMergeFailure::Refused(error) | AutoMergeFailure::Undecided(error) => error,
        }
    }
}

/// Changes auto-merge on GitHub and records it. GitHub returned the head of `pull` at `read_at`,
/// and the caller holds the PR lock from before that read.
pub(crate) async fn change_auto_merge(
    core: &DaemonCore,
    pull: &mut PullRecord,
    read_at: i64,
    change: AutoMerge,
) -> ForemandResult<Result<AutoMergeOutcome, AutoMergeFailure>> {
    change_auto_merge_while(core, pull, read_at, change, || Box::pin(async { Ok(()) })).await
}

/// Like [`change_auto_merge`], but awaits `allowed` right before each request that arms or merges.
pub(crate) async fn change_auto_merge_while<'a>(
    core: &DaemonCore,
    pull: &mut PullRecord,
    read_at: i64,
    change: AutoMerge,
    allowed: impl Fn() -> BoxFuture<'a, Result<(), AutoMergeFailure>>,
) -> ForemandResult<Result<AutoMergeOutcome, AutoMergeFailure>> {
    if matches!(change, AutoMerge::Enable { .. })
        && let Err(refusal) = core.refuse_pr_only("arming or merging a pull request")
    {
        return Ok(Err(AutoMergeFailure::Refused(refusal)));
    }
    let github = GitHubGateway::for_repo(core, &pull.repo)?;
    let result = match change {
        AutoMerge::Enable {
            method,
            required_checks,
        } => {
            core.store
                .clear_late_conflict_disarm(&pull.repo, pull.number, core.clock.now_unix())
                .await?;
            enable_or_merge(&github, pull, method, &required_checks, allowed)
                .await
                .map(|(outcome, written)| (outcome, written, None))
        }
        AutoMerge::Disable { late_conflict } => {
            disable(core, &github, pull, read_at, late_conflict)
                .await?
                .map(|(written, held)| (AutoMergeOutcome::Disabled, written, held))
        }
    };
    let (outcome, written, held) = match result {
        Ok(changed) => changed,
        Err(err) => return Ok(Err(err)),
    };
    pull.auto_merge = matches!(outcome, AutoMergeOutcome::Armed);
    store_written_pull(core, pull, read_at, &written, held).await?;
    Ok(Ok(outcome))
}

/// Stores that GitHub returned `pull` armed at `read_at`, which replaces an earlier late-conflict
/// hold with `pending`. Keeps the rest of a stored row, so that ingress still sees a new head. The
/// caller holds the PR lock from before that read.
pub(crate) async fn record_live_armed(
    core: &DaemonCore,
    pull: &PullRecord,
    read_at: i64,
    pending: Option<LateConflictDisarmRecord>,
) -> ForemandResult<()> {
    let stored = core.store.get_pull(&pull.repo, pull.number).await?;
    let armed = PullRecord {
        auto_merge: true,
        ..stored.unwrap_or_else(|| pull.clone())
    };
    core.store
        .upsert_pull_with_late_conflict(armed.clone(), pending)
        .await?;
    core.confirm_head(&armed, &pull.head_sha, read_at);
    Ok(())
}

/// Stores the pull as armed first, so that an earlier late-conflict hold cannot outlive the arming
/// this ends. Returns the new hold if GitHub disabled auto-merge at the head it was meant for.
async fn disable(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    pull: &PullRecord,
    read_at: i64,
    late_conflict: Option<u64>,
) -> ForemandResult<Result<(PullWrite, Option<LateConflictDisarmRecord>), AutoMergeFailure>> {
    let PullRecord { repo, number, .. } = pull;
    let now = core.clock.now_unix();
    let pending = late_conflict
        .filter(|_| !pull.head_sha.is_empty())
        .map(|blocker| LateConflictDisarmRecord {
            head_sha: pull.head_sha.clone(),
            blocker,
            recorded_at: now,
            phase: LateConflictDisarmPhase::Pending,
        });
    record_live_armed(core, pull, read_at, pending.clone()).await?;
    match github.disable_auto_merge(*number).await {
        Ok(written) => {
            let held = pending
                .filter(|disarm| disarm.head_sha.eq_ignore_ascii_case(&written.head_sha))
                .map(|disarm| LateConflictDisarmRecord {
                    phase: LateConflictDisarmPhase::Held,
                    ..disarm
                });
            Ok(Ok((written, held)))
        }
        Err(failure) => {
            if let Err(error) = core
                .store
                .clear_late_conflict_disarm(repo, *number, now)
                .await
            {
                tracing::warn!(%repo, pr = number, %error, "could not clear the pending late-conflict disarm");
            }
            Ok(Err(AutoMergeFailure::Undecided(failure)))
        }
    }
}

async fn enable_or_merge<'a>(
    github: &GitHubGateway<'_>,
    pull: &PullRecord,
    method: MergeMethod,
    required_checks: &[String],
    allowed: impl Fn() -> BoxFuture<'a, Result<(), AutoMergeFailure>>,
) -> Result<(AutoMergeOutcome, PullWrite), AutoMergeFailure> {
    let id = github
        .pull_id(pull.number)
        .await
        .map_err(AutoMergeFailure::Undecided)?;
    allowed().await?;
    match github.enable_auto_merge(&id, &pull.head_sha, method).await {
        Ok(written) => Ok((AutoMergeOutcome::Armed, written)),
        Err(error) if is_clean_status_error(&error) => {
            require_passing_checks(github, &pull.head_sha, required_checks).await?;
            allowed().await?;
            github
                .merge_pull(&id, &pull.head_sha, method)
                .await
                .map(|written| (AutoMergeOutcome::Merged, written))
                .map_err(AutoMergeFailure::of_mutation)
        }
        Err(error) => Err(AutoMergeFailure::of_mutation(error)),
    }
}

async fn require_passing_checks(
    github: &GitHubGateway<'_>,
    head_sha: &str,
    required_checks: &[String],
) -> Result<(), AutoMergeFailure> {
    if required_checks.is_empty() {
        return Err(AutoMergeFailure::Refused(ForemandError::Plan(
            "no required checks are configured for a clean status merge".into(),
        )));
    }
    let check_runs = github
        .commit_check_runs(head_sha)
        .await
        .map_err(AutoMergeFailure::Undecided)?;
    let statuses = github
        .commit_statuses(head_sha)
        .await
        .map_err(AutoMergeFailure::Undecided)?;
    let mut observed: Vec<(String, String)> = check_runs
        .into_iter()
        .filter_map(|run| {
            let name = run.name.filter(|name| !name.trim().is_empty())?;
            Some((
                name,
                normalize_check_run_state(run.status.as_deref(), run.conclusion.as_deref()),
            ))
        })
        .collect();
    observed.extend(
        statuses
            .into_iter()
            .map(|status| (status.context, normalize_check_state(&status.state))),
    );
    let gates = required_verification_gates(
        required_checks,
        head_sha,
        observed
            .iter()
            .map(|(name, state)| (name.as_str(), state.as_str())),
    );
    if all_gates_passed(&gates) {
        return Ok(());
    }
    let blocking = blocking_gates(&gates)
        .into_iter()
        .map(|gate| format!("{} ({:?})", gate.gate.check_name, gate.state))
        .collect::<Vec<_>>()
        .join(", ");
    Err(AutoMergeFailure::Refused(ForemandError::Plan(format!(
        "required checks are not satisfied on {head_sha}: {blocking}"
    ))))
}

fn graphql_errors(error: &ForemandError) -> &[GraphQlErrorItem] {
    let ForemandError::GitHub(error) = error else {
        return &[];
    };
    match error.root_cause() {
        GitHubError::GraphQl { errors } => errors,
        _ => &[],
    }
}

fn is_clean_status_error(error: &ForemandError) -> bool {
    let [error] = graphql_errors(error) else {
        return false;
    };
    error.error_type.as_deref() == Some("UNPROCESSABLE")
        && error
            .path
            .as_deref()
            .is_none_or(|path| path == ["enablePullRequestAutoMerge"])
        && has_clean_status_message(error.message.trim())
}

fn has_clean_status_message(message: &str) -> bool {
    const PREFIX: &str = "Pull request ";
    const CLEAN_STATUS: &str = "Pull request is in clean status";

    // GitHub can duplicate the leading "Pull request " in this error.
    let (prefix, rest) = message.split_at_checked(PREFIX.len()).unwrap_or_default();
    message.eq_ignore_ascii_case(CLEAN_STATUS)
        || (prefix.eq_ignore_ascii_case(PREFIX) && rest.eq_ignore_ascii_case(CLEAN_STATUS))
}

#[cfg(test)]
mod tests {
    use crate::test_support::MockTrackerClient;

    use super::*;

    #[tokio::test]
    async fn clean_status_merge_refuses_an_empty_required_check_list() {
        let writer = MockTrackerClient::new(1);
        let github = GitHubGateway::new(&writer, "acme/app");
        let failure = require_passing_checks(&github, &"a".repeat(40), &[])
            .await
            .unwrap_err();
        assert!(matches!(failure, AutoMergeFailure::Refused(_)));
    }
}
