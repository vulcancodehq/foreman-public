mod disarm;
mod rearm;

use foreman_contract::config::MergeMethod;
use foreman_contract::pr_attention::required_verification_gates;
use foreman_github::{GitHubError, GraphQlErrorItem};
use foreman_ipc::IpcError;
use foreman_protocol::events::LaneExitDetails;
use foreman_protocol::gates::{all_gates_passed, blocking_gates};
use foreman_protocol::relay::{RelayWorkflowLandMode, RelayWorkflowPrVerdict};
use foreman_protocol::{LaneExitOutcome, WatchEvent};
use foreman_runtime::BoxFuture;
use foreman_store::{
    EventRecord, LateConflictDisarmPhase, LateConflictDisarmRecord, PullRecord, format_rfc3339_utc,
};
use thiserror::Error;
use uuid::Uuid;

use crate::core::{DaemonCore, SidecarCallError};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{Disarm, DisarmState, GitHubGateway, PullWrite};
use crate::ingress::DeltaCheckRun;
use crate::snapshot_builder::{
    StoredReview, live_check_run, normalize_check_state, pair_review_approved, parse_pull_checks,
    summarize_reviews, trusted_states,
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
        DisarmState::NewerHead if approved_at_head(pull, core.reviewer_app_id()) => {
            return Ok(None);
        }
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
pub(crate) fn approved_at_head(pull: &PullRecord, reviewer_app_id: Option<u64>) -> bool {
    let reviews = pull.reviews_json.trim();
    if !reviews.is_empty() && serde_json::from_str::<Vec<StoredReview>>(reviews).is_err() {
        return false;
    }
    pair_review_approved(&parse_pull_checks(&pull.checks_json), reviewer_app_id)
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

/// Who lands a pull request at the head that `foreman-relayd` classified.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) enum LandingRoute {
    ControlPlane,
    /// The pull request makes Tier 1 workflow changes, which only the relay may land.
    Relay,
}

impl LandingRoute {
    pub(crate) fn require_method(self, method: MergeMethod) -> Result<Self, AutoMergeFailure> {
        if self == Self::Relay && method != MergeMethod::Squash {
            return Err(AutoMergeFailure::Refused(ForemandError::Plan(format!(
                "workflow changes land only by squash, but merge.method is {}",
                method.as_str()
            ))));
        }
        Ok(self)
    }
}

impl DaemonCore {
    /// Decides who may land `pull` at its head, or why automation may not. A failed or inconclusive
    /// classification is undecided, so that an owed arm is tried again.
    pub(crate) async fn landing_route(
        &self,
        pull: &PullRecord,
    ) -> Result<LandingRoute, AutoMergeFailure> {
        let number = pull.number;
        let unverified = |reason: String| {
            AutoMergeFailure::Undecided(ForemandError::Plan(format!(
                "cannot verify the workflow changes of PR #{number}: {reason}"
            )))
        };
        match self.classify_workflow_pr(pull).await {
            Ok(RelayWorkflowPrVerdict::NoWorkflowChanges {}) => Ok(LandingRoute::ControlPlane),
            Ok(RelayWorkflowPrVerdict::Tier1Eligible {}) => Ok(LandingRoute::Relay),
            Ok(RelayWorkflowPrVerdict::FounderHold { reason }) => {
                Err(AutoMergeFailure::Refused(ForemandError::Plan(format!(
                    "the workflow changes of PR #{number} need the founder: {reason}"
                ))))
            }
            Ok(RelayWorkflowPrVerdict::Unknown { reason }) => Err(unverified(reason)),
            Err(error) => Err(unverified(format!("foreman-relayd: {error}"))),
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
            let route = core.landing_route(pull).await;
            let route = match route.and_then(|route| route.require_method(method)) {
                Ok(route) => route,
                Err(failure) => return Ok(Err(failure)),
            };
            core.store
                .clear_late_conflict_disarm(&pull.repo, pull.number, core.clock.now_unix())
                .await?;
            let landing = Landing {
                core,
                github: &github,
                pull,
                read_at,
                method,
            };
            enable_or_merge(&landing, route, &required_checks, allowed)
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

struct Landing<'a> {
    core: &'a DaemonCore,
    github: &'a GitHubGateway<'a>,
    pull: &'a PullRecord,
    read_at: i64,
    method: MergeMethod,
}

struct LandingFailure {
    /// GitHub cannot arm the pull request because it can be merged right away.
    clean_status: bool,
    failure: AutoMergeFailure,
}

type LandingResult = Result<(AutoMergeOutcome, PullWrite), LandingFailure>;

impl Landing<'_> {
    /// Lands through the control-plane App. `id` comes from [`GitHubGateway::pull_id`].
    async fn by_control_plane(&self, id: &str, mode: RelayWorkflowLandMode) -> LandingResult {
        let (github, head) = (self.github, &self.pull.head_sha);
        let (outcome, landed) = match mode {
            RelayWorkflowLandMode::EnableAutoMerge => {
                let armed = github.enable_auto_merge(id, head, self.method).await;
                (AutoMergeOutcome::Armed, armed)
            }
            RelayWorkflowLandMode::MergeNow => {
                let merged = github.merge_pull(id, head, self.method).await;
                (AutoMergeOutcome::Merged, merged)
            }
        };
        let landed = landed.map(|written| (outcome, written));
        landed.map_err(|error| LandingFailure {
            clean_status: is_clean_status_error(&error),
            failure: AutoMergeFailure::of_mutation(error),
        })
    }

    /// Reads the time of the landing, which the relay does not return. A pull request that changed
    /// again keeps the earlier time, so that ingress still sees that change.
    async fn by_relay(&self, mode: RelayWorkflowLandMode) -> LandingResult {
        let landed = self.core.land_workflow_pr(self.pull, mode).await;
        let merged = landed.map_err(|error| LandingFailure {
            clean_status: is_relayed_clean_status(&error),
            failure: AutoMergeFailure::Undecided(ForemandError::Plan(format!(
                "foreman-relayd: {error}"
            ))),
        })?;
        let head_sha = self.pull.head_sha.clone();
        let live = self.github.live_pull(self.pull.number).await.ok();
        let live = live.filter(|live| {
            live.auto_merge != merged && live.head_sha.eq_ignore_ascii_case(&head_sha)
        });
        let written = PullWrite {
            updated_at: live.map_or(self.read_at, |live| live.updated_at),
            head_sha,
        };
        if merged {
            return Ok((AutoMergeOutcome::Merged, written));
        }
        Ok((AutoMergeOutcome::Armed, written))
    }
}

async fn enable_or_merge<'a>(
    landing: &Landing<'_>,
    route: LandingRoute,
    required_checks: &[String],
    allowed: impl Fn() -> BoxFuture<'a, Result<(), AutoMergeFailure>>,
) -> Result<(AutoMergeOutcome, PullWrite), AutoMergeFailure> {
    let Landing { github, pull, .. } = landing;
    let id = match route {
        LandingRoute::ControlPlane => {
            let id = github.pull_id(pull.number).await;
            Some(id.map_err(AutoMergeFailure::Undecided)?)
        }
        LandingRoute::Relay => None,
    };
    let land = async |mode| {
        allowed().await.map_err(|failure| LandingFailure {
            clean_status: false,
            failure,
        })?;
        match &id {
            Some(id) => landing.by_control_plane(id, mode).await,
            None => landing.by_relay(mode).await,
        }
    };
    match land(RelayWorkflowLandMode::EnableAutoMerge).await {
        Err(refused) if refused.clean_status => {
            require_passing_checks(github, &pull.head_sha, required_checks).await?;
            land(RelayWorkflowLandMode::MergeNow).await
        }
        landed => landed,
    }
    .map_err(|refused| refused.failure)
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
    let mut observed: Vec<_> = check_runs
        .into_iter()
        .filter_map(|run| live_check_run(&run))
        .collect();
    observed.extend(statuses.into_iter().map(|status| DeltaCheckRun {
        name: status.context,
        state: normalize_check_state(&status.state),
        issuer: None,
        id: None,
        app_id: None,
    }));
    let states = trusted_states(&observed, github.reviewer_app_id().ok());
    let gates = required_verification_gates(required_checks, head_sha, states);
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

/// The relay reports a GitHub refusal only by its message.
fn is_relayed_clean_status(error: &SidecarCallError) -> bool {
    match error {
        SidecarCallError::Call {
            error: IpcError::Remote { code, message, .. },
            ..
        } if code == "upstream_error" => message
            .strip_prefix("GitHub refused the request: ")
            .is_some_and(|message| has_clean_status_message(message.trim())),
        _ => false,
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
    use std::cell::Cell;
    use std::sync::Arc;

    use foreman_protocol::RpcError;
    use foreman_store::test_support::make_pull;
    use foreman_test_support::MockUnixRpcServer;
    use serde_json::json;
    use tempfile::TempDir;

    use crate::sidecar::SidecarEndpoints;
    use crate::test_support::{MockPull, MockTrackerClient, test_daemon_config};
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    use super::*;

    #[test]
    fn authority_lost_after_classification_or_the_checks_stops_a_relay_landing() {
        const CLEAN: &str = "GitHub refused the request: Pull request is in clean status";
        let tmp = TempDir::new().unwrap();
        let head = "b".repeat(40);
        let classified = json!({
            "verdict": { "verdict": "tier1_eligible" }, "head_oid": head,
            "default_branch": "main", "workflow_paths": [],
        });
        let relay = MockUnixRpcServer::start("relay.sock", move |op, _| match op {
            "relay.classify_workflow_pr" => Ok(classified.clone()),
            _ => Err(RpcError::new("upstream_error", CLEAN)),
        });
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let github = Arc::new(MockTrackerClient::new(1));
            github.seed_pull("acme/app", 7, MockPull::open("feat/42-x", &head, vec![42]));
            github.state().check_runs.push(json!({
                "name": "CI", "head_sha": head, "status": "completed", "conclusion": "success",
            }));
            let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
                .with_broker(Arc::new(InMemoryBrokerClient::new()))
                .with_sidecar_endpoints(SidecarEndpoints {
                    relay: relay.socket_path.clone(),
                    ..SidecarEndpoints::in_dir(tmp.path())
                })
                .with_tracker_write(github.clone())
                .start()
                .await
                .unwrap();
            for grants in [0, 1] {
                relay.captured.lock().unwrap().clear();
                let mut pull = make_pull("acme/app", 7, &head, &"a".repeat(40));
                let left = Cell::new(grants);
                let allowed = || -> BoxFuture<'_, _> {
                    let lost = ForemandError::Forbidden("lost".into());
                    let answer = match left.replace(left.get() - 1) {
                        1.. => Ok(()),
                        _ => Err(AutoMergeFailure::Refused(lost)),
                    };
                    Box::pin(async { answer })
                };
                let change = AutoMerge::Enable {
                    method: MergeMethod::Squash,
                    required_checks: vec!["CI".into()],
                };
                let core = daemon.core();
                let result = change_auto_merge_while(core, &mut pull, 1, change, allowed).await;
                let refused = result.unwrap().err().unwrap();
                assert!(matches!(
                    ForemandError::from(refused),
                    ForemandError::Forbidden(_)
                ));
                let mut calls = relay.captured.lock().unwrap().clone();
                calls.retain(|(op, _)| op == "relay.workflow_land");
                assert_eq!(calls.len(), usize::from(grants == 1));
            }
            assert_eq!(github.write_count(), 0);
            daemon.shutdown().await.unwrap();
        });
    }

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
