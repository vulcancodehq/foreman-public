use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use foreman_contract::config::ForemanConfig;
use foreman_contract::goal::GoalInput;
use foreman_git::RepoSlug;
use foreman_protocol::observability::{ParkDisposition, StartFailureStage};
use foreman_protocol::{
    LaneAccount, LaneExitOutcome, LaneResumeReason, LaneState, MAX_CAPABILITY_TTL_SECS, NoticeKind,
    WatchEvent, is_issue_branch,
};
use foreman_runtime::{PrivilegeStrategy, ProcessIdentity, SANDBOX_EXEC_BIN_PATH, SUDO_BIN_PATH};
use foreman_store::lanes::{FieldUpdate, RoutePersistUpdate};
use foreman_store::sidecar::OwedFollowUp;
use foreman_store::{
    DepartingProcess, LaneRecord, LaneTelemetry, LaneTransition, NoticeRecord, PullRecord,
    RepoRecord, can_transition_lane_state,
};
use tokio::sync::OwnedMutexGuard;
use tokio::time::Instant;
use tracing::{info, warn};
use uuid::Uuid;

use crate::config::{
    DaemonConfig, ResumeThreadPolicy, WakeHandlingMode, WorkspaceProvisioningMode,
};
use crate::core::wakes::WakeCause;
use crate::core::{ParkArmedAuthorization, lane_matches_capability, notice_event};
use crate::error::{ForemandError, ForemandResult};
use crate::harness::{
    LaneInvocationMode, LaneRoleChoices, LaneRouteTarget, NOT_LOGGED_IN_CAUSE,
    NativeInvocationRequest, NativeRouteRequest, had_no_login, infer_route_harness,
    resolve_lane_pair_config,
};
use crate::scheduler::ResolvedRoute;
use crate::tracker_ops::load_pull_for_write_detailed;
use crate::workspace_access::{
    CommandOutput, CommandRunner, LaneFiles, OsCommandRunner, PrepareFailure, PrepareStage,
    RestrictedResume, lane_tmp_prefix,
};

use super::admission::{
    AdmissionContext, AdmissionGuard, PlannedIssueLaunch, PreparedLaneExecution,
};
use super::launch::{LaneActivation, LaneSpawnRequest, SpawnFailure, SpawnedMeta, lane_env};
use super::mirror_auth::{AuthoritativeRepoPair, LoadedRepoPair};
use super::telemetry::EndedGenerations;
use super::{
    AutoParkedProcess, GenerationPhase, LaneLifecycle, LaneSelector, ParkArmedResult, ResumeResult,
    conflict, parse_attempt_uuid, parse_cap, persisted_identity, ws_err,
};

const CHECKPOINT_TIMEOUT: Duration = Duration::from_secs(10);
/// A filter in the lane's Git config can run during the inspection, so it must stay inside the fence.
const CHECKPOINT_FENCE_PROFILE: &str = "(version 1)(allow default)(deny network*)(deny file-write*)(allow file-write* (literal \"/dev/null\"))";
/// Prints nothing if the worktree has no uncommitted work. Prints a line for each unfinished Git
/// operation, for each index entry whose changes `git status` can miss (`assume-unchanged`,
/// `skip-worktree` or a submodule), and for each change that it reports.
const CHECKPOINT_SCRIPT: &str = r#"set -eu
git() {
  command git --no-optional-locks --git-dir=.git --work-tree=. \
    -c core.fsmonitor=false -c core.hooksPath=/dev/null -c core.fileMode=true \
    -c core.trustCtime=true -c core.checkStat=default "$@"
}
dir=$(git rev-parse --absolute-git-dir)
for marker in rebase-merge rebase-apply sequencer MERGE_HEAD CHERRY_PICK_HEAD REVERT_HEAD \
  BISECT_START BISECT_LOG; do
  if [ -e "$dir/$marker" ] || [ -L "$dir/$marker" ]; then printf '%s\n' "$marker"; fi
done
{ git ls-files -v -s -z || printf 'failed\0'; } | tr '\n\0' '?\n' | sed '/^H 1[02]0[0-7]* /d'
git status --porcelain --untracked-files=normal --ignore-submodules=none
"#;

pub struct ResumeLaneRequest {
    pub selector: LaneSelector,
    pub reason: LaneResumeReason,
    pub command: Option<PathBuf>,
    pub args: Option<Vec<String>>,
    pub env: BTreeMap<String, String>,
    pub dry_run: bool,
    pub goal: Option<GoalInput>,
    pub resume_note: Option<String>,
}

const MAX_RESUME_NOTE_BYTES: usize = 512;

fn single_line_note(note: &str) -> ForemandResult<Option<String>> {
    if note.len() > MAX_RESUME_NOTE_BYTES {
        return Err(ForemandError::InvalidParams(format!(
            "resume_note must be at most {MAX_RESUME_NOTE_BYTES} bytes"
        )));
    }
    let words: Vec<_> = note
        .split(|c: char| c.is_control() || c.is_whitespace())
        .filter(|word| !word.is_empty())
        .collect();
    Ok((!words.is_empty()).then(|| words.join(" ")))
}

#[derive(Clone, Copy)]
struct ParkedWake<'a> {
    repo: &'a str,
    owed: &'a OwedFollowUp,
    head_sha: &'a str,
    reason: LaneResumeReason,
}

#[derive(Clone, Copy)]
enum ResumeScope<'a> {
    Manual,
    Wake(ParkedWake<'a>),
}

impl ResumeScope<'_> {
    fn allows(self, state: LaneState) -> bool {
        state == LaneState::ParkedArmed
            || matches!(self, Self::Manual)
                && matches!(state, LaneState::Exited | LaneState::Resuming)
    }

    fn settled_by(self, attempt_id: &str) -> Option<OwedFollowUp> {
        match self {
            Self::Manual => None,
            Self::Wake(wake) => Some(settling(wake.owed, attempt_id)),
        }
    }

    fn wake_guard(
        self,
        repo: RepoRecord,
        reviewer_app_id: Option<u64>,
    ) -> Option<Box<OwnedWakeGuard>> {
        match self {
            Self::Manual => None,
            Self::Wake(wake) => Some(Box::new(OwnedWakeGuard {
                repo,
                pr: wake.owed.pr,
                head_sha: wake.head_sha.to_owned(),
                reason: wake.reason,
                reviewer_app_id,
            })),
        }
    }
}

fn settling(owed: &OwedFollowUp, attempt_id: &str) -> OwedFollowUp {
    let mut settled = owed.clone();
    settled.settled_lanes.insert(attempt_id.to_owned());
    settled
}

struct ResumeAdmission<'a> {
    guard: AdmissionGuard<'a>,
    attempt: OwnedMutexGuard<()>,
    lane: LaneRecord,
    plan: ResumePlan,
}

enum ResumeProgram<'a> {
    Explicit(PathBuf),
    Native {
        source: &'a ResumePairSource,
        clean_checkpoint: bool,
    },
}

struct ResumePairSource {
    repo: RepoRecord,
    pair: AuthoritativeRepoPair,
    tree_paths: Option<Vec<String>>,
}

impl ResumePairSource {
    fn matches(&self, repo: &RepoRecord, needs_tree: bool) -> bool {
        self.repo.default_sha == repo.default_sha
            && self.repo.checkout_path == repo.checkout_path
            && (!needs_tree || self.tree_paths.is_some())
    }
}

#[derive(Clone, Copy)]
struct ResumeTarget<'a> {
    slug: &'a RepoSlug,
    attempt_id: &'a str,
    /// The recorded process of the lane that this resume has already stopped.
    stopped: Option<ProcessIdentity>,
}

/// Keeps the attempt locked from the worktree inspection until the resume is planned.
struct InspectedCheckpoint {
    attempt: OwnedMutexGuard<()>,
    clean_lane: Option<Box<LaneRecord>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ResumeContextMode {
    ReusedThread,
    FreshCleanCheckpoint,
    FreshIncompatibleRoute,
}

impl ResumeContextMode {
    const fn select(compatible_route: bool, clean_checkpoint: bool) -> Self {
        match (compatible_route, clean_checkpoint) {
            (false, _) => Self::FreshIncompatibleRoute,
            (true, true) => Self::FreshCleanCheckpoint,
            (true, false) => Self::ReusedThread,
        }
    }

    fn thread(self, lane: &LaneRecord) -> (Option<String>, FieldUpdate<String>) {
        match (self, &lane.thread_id) {
            (Self::ReusedThread, thread_id) => (thread_id.clone(), FieldUpdate::Keep),
            (_, None) => (None, FieldUpdate::Keep),
            (_, Some(_)) => (None, FieldUpdate::Clear),
        }
    }

    const fn as_str(self) -> &'static str {
        match self {
            Self::ReusedThread => "reused_thread",
            Self::FreshCleanCheckpoint => "fresh_clean_checkpoint",
            Self::FreshIncompatibleRoute => "fresh_incompatible_route",
        }
    }
}

struct OwnedWakeGuard {
    repo: RepoRecord,
    pr: u64,
    head_sha: String,
    reason: LaneResumeReason,
    reviewer_app_id: Option<u64>,
}

impl OwnedWakeGuard {
    fn check(&self, pull: &PullRecord, lane: &LaneRecord) -> ForemandResult<()> {
        if lane.state != LaneState::ParkedArmed || pull.number != self.pr {
            return Err(conflict(format!(
                "lane {} is no longer parked on PR #{}",
                lane.attempt_id, self.pr
            )));
        }
        if !pull.state.eq_ignore_ascii_case("open")
            || !pull.head_sha.eq_ignore_ascii_case(&self.head_sha)
        {
            return Err(conflict(format!(
                "PR #{} moved past wake head {}",
                self.pr, self.head_sha
            )));
        }
        if !crate::ingress::wake_still_applies(pull, &self.repo, self.reason, self.reviewer_app_id)
        {
            return Err(conflict(format!(
                "wake reason {} no longer applies to PR #{}",
                self.reason.as_str(),
                self.pr
            )));
        }
        let linked = lane.pr_number == Some(self.pr)
            || (lane.pr_number.is_none() && pull.closing_issues.contains(&lane.issue));
        if !linked {
            return Err(conflict(format!(
                "lane {} is no longer linked to PR #{}",
                lane.attempt_id, self.pr
            )));
        }
        Ok(())
    }

    fn still_valid(&self, pull: &PullRecord, lane: &LaneRecord) -> bool {
        self.check(pull, lane).is_ok()
    }
}

struct ResumePlan {
    launch: PlannedIssueLaunch,
    /// What happened to the recorded thread. `None` if the lane had none, or runs an explicit command.
    context_mode: Option<ResumeContextMode>,
    thread_id: Option<String>,
    route_update: Option<RoutePersistUpdate>,
    conflicting_files: Vec<String>,
    settled: Option<OwedFollowUp>,
    wake_guard: Option<Box<OwnedWakeGuard>>,
}

struct ResumeSession {
    reason: LaneResumeReason,
    conflicting_files: Vec<String>,
    resume_note: Option<String>,
    privilege: PrivilegeStrategy,
    clean_checkpoint: bool,
}

enum ManualParkEvidence {
    Armed,
    Merged { head_sha: String },
}

fn parked_result(lane: LaneRecord, pr_number: u64, capability_revoked: bool) -> ParkArmedResult {
    ParkArmedResult {
        attempt_id: lane.attempt_id,
        repo: lane.repo,
        issue: lane.issue,
        pr_number,
        state: lane.state,
        capability_revoked,
    }
}

impl LaneLifecycle {
    pub(super) async fn park_transition(
        &self,
        id: &str,
        pr_number: Option<u64>,
        now: i64,
        released_ports: impl IntoIterator<Item = u16>,
    ) -> LaneTransition {
        if let Some(lane) = self.active_lanes.lock().await.get(id) {
            LaneTransition::ParkedArmedWithDepartingProcess {
                pr_number,
                parked_at: now,
                released_ports: released_ports.into_iter().collect(),
                departing: lane.live.as_ref().and_then(|live| {
                    Some(DepartingProcess {
                        pid: live.identity.pid,
                        start_time_ns: live.identity.start_time_ns,
                        port_base: live.port_lease.as_ref()?.base_port(),
                        generation: live.bound.map(|bound| bound.generation),
                    })
                }),
            }
        } else {
            LaneTransition::ParkedArmed { pr_number }
        }
    }
    /// Wakes each parked lane of `pull` that `owed` has not settled, after rechecking its state and
    /// admission. A lane that admission declines is settled too. If another failure stops a lane,
    /// the settled lanes are recorded and the first such error is returned.
    pub(crate) async fn wake_parked_lanes_for_pr(
        self: &Arc<Self>,
        pull: &PullRecord,
        owed: &OwedFollowUp,
        reason: LaneResumeReason,
    ) -> ForemandResult<Vec<String>> {
        let slug = RepoSlug::parse(&pull.repo)?.canonical();
        let wake = ParkedWake {
            repo: slug.as_str(),
            owed,
            head_sha: &pull.head_sha,
            reason,
        };
        let active = self.core.store.list_active_lanes(Some(wake.repo)).await?;
        let candidates = self.collect_wake_candidates(pull, owed, active).await?;
        let mut woken = Vec::new();
        let mut settled = owed.clone();
        let mut failure = None;
        for attempt_id in candidates {
            match self.wake_parked_lane(&attempt_id, &wake).await {
                Ok(true) => woken.push(attempt_id.clone()),
                Ok(false) => {}
                Err(error) if may_succeed_later(&error) => {
                    failure.get_or_insert(error);
                    continue;
                }
                Err(error) => {
                    warn!(attempt_id, pr_number = pull.number, ?reason, %error, "automated wake declined for parked lane");
                }
            }
            settled.settled_lanes.insert(attempt_id);
        }
        let Some(error) = failure else {
            return Ok(woken);
        };
        let now = self.core.clock.now_unix();
        self.core
            .store
            .settle_lanes(wake.repo, settled, now)
            .await?;
        Err(error)
    }

    async fn collect_wake_candidates(
        &self,
        pull: &PullRecord,
        owed: &OwedFollowUp,
        active: Vec<LaneRecord>,
    ) -> ForemandResult<Vec<String>> {
        let mut candidates = Vec::new();
        let mut unbound = Vec::new();
        for lane in active {
            if lane.state != LaneState::ParkedArmed || owed.settled_lanes.contains(&lane.attempt_id)
            {
                continue;
            }
            match lane.pr_number {
                Some(number) if number == pull.number => candidates.push(lane.attempt_id),
                None if pull.closing_issues.contains(&lane.issue) => unbound.push(lane.attempt_id),
                _ => {}
            }
        }
        if !unbound.is_empty() {
            let corroborated = self
                .core
                .reviewer_provenance()
                .origin_attempt_ids(&pull.repo, pull.number, &pull.head_sha)
                .await?;
            candidates.extend(unbound.into_iter().filter(|id| corroborated.contains(id)));
        }
        Ok(candidates)
    }

    async fn wake_parked_lane(
        self: &Arc<Self>,
        attempt_id: &str,
        wake: &ParkedWake<'_>,
    ) -> ForemandResult<bool> {
        match self.core.config.wake_handling {
            WakeHandlingMode::AutoSpawn => {
                let request = ResumeLaneRequest {
                    selector: LaneSelector::AttemptId(attempt_id.to_owned()),
                    reason: wake.reason,
                    command: None,
                    args: None,
                    env: BTreeMap::new(),
                    dry_run: false,
                    goal: None,
                    resume_note: None,
                };
                Box::pin(self.dispatch_resume(request, ResumeScope::Wake(*wake))).await?;
                Ok(true)
            }
            WakeHandlingMode::QueueForResume => self.queue_parked_resume(attempt_id, wake).await,
        }
    }

    async fn queue_parked_resume(
        &self,
        attempt_id: &str,
        wake: &ParkedWake<'_>,
    ) -> ForemandResult<bool> {
        let ParkedWake {
            repo, owed, reason, ..
        } = *wake;
        let pr_number = owed.pr;
        let (admission, guard) = self.lock_resume_attempt(repo, attempt_id).await?;
        let Some(lane) = self.core.store.get_lane(attempt_id).await? else {
            return Ok(false);
        };
        if lane.state != LaneState::ParkedArmed || self.live_phase(attempt_id).await.is_some() {
            return Ok(false);
        }
        let repo_record = self.admit_queued_wake(&lane, wake).await?;
        let now = self.core.clock.now_unix();
        let issue = lane.issue;
        let reason_slug = reason.as_str();
        let notice = NoticeRecord {
            notice_id: format!("wake-{attempt_id}-{pr_number}-{reason_slug}"),
            repo: repo.to_owned(),
            kind: NoticeKind::ActionRequired,
            message: format!(
                "PR #{pr_number} (issue #{issue}, attempt {attempt_id}) queued for resume: {reason_slug}"
            ),
            issue: Some(issue),
            pr: Some(pr_number),
            acknowledged: false,
            created_at: now,
            updated_at: now,
        };
        let settled = settling(owed, attempt_id);
        let wake_guard = OwnedWakeGuard {
            repo: repo_record,
            pr: pr_number,
            head_sha: wake.head_sha.to_owned(),
            reason,
            reviewer_app_id: self.core.reviewer_app_id(),
        };
        let attempt_owned = attempt_id.to_owned();
        let store = &self.core.store;
        let committed = self
            .core
            .commit_optional_event(notice_event(&notice), |event, now| {
                store.upsert_notice_settling_lanes_if(
                    notice,
                    settled,
                    event,
                    (attempt_owned, now, move |pull, lane| {
                        wake_guard.still_valid(pull, lane)
                    }),
                )
            })
            .await?;
        drop(guard);
        drop(admission);
        if committed.is_none() {
            return Err(conflict(format!(
                "PR #{pr_number} changed before wake notice commitment"
            )));
        }
        Ok(true)
    }

    fn verify_parked_wake_still_valid(
        &self,
        repo: &RepoRecord,
        pulls: &[PullRecord],
        lane: &LaneRecord,
        wake: &ParkedWake<'_>,
    ) -> ForemandResult<()> {
        let pr_number = wake.owed.pr;
        let pull = pulls
            .iter()
            .find(|pull| pull.number == pr_number)
            .ok_or_else(|| conflict(format!("PR #{pr_number} is no longer present for wake")))?;
        OwnedWakeGuard {
            repo: repo.clone(),
            pr: pr_number,
            head_sha: wake.head_sha.to_owned(),
            reason: wake.reason,
            reviewer_app_id: self.core.reviewer_app_id(),
        }
        .check(pull, lane)
    }

    async fn admit_queued_wake(
        &self,
        lane: &LaneRecord,
        wake: &ParkedWake<'_>,
    ) -> ForemandResult<RepoRecord> {
        let repo_name = wake.repo;
        self.core
            .governor
            .check_resume_admission(repo_name, &lane.attempt_id, lane.state)
            .await?;
        self.core
            .check_live_exclude_labels(repo_name, &[lane.issue], None)
            .await?;
        let (repo, state) = self.load_admission_state(repo_name).await?;
        self.verify_parked_wake_still_valid(&repo, &state.pulls, lane, wake)?;
        let context = AdmissionContext::new(&repo, state);
        context.check_default_exclude_labels(&self.core, None, &[lane.issue])?;
        Self::evaluate_resume_admission(&context, lane)?;
        Ok(repo)
    }

    pub async fn park_lane_armed(
        self: &Arc<Self>,
        selector: &LaneSelector,
        pr_number: u64,
    ) -> ForemandResult<ParkArmedResult> {
        crate::tracker_ops::require_pos(pr_number, "pr_number")?;
        let lane = self.resolve_lane(selector).await?;
        self.park_lane_armed_manually(&lane.attempt_id, pr_number, None)
            .await
    }

    pub(crate) async fn park_lane_armed_with_capability(
        self: &Arc<Self>,
        auth: ParkArmedAuthorization,
        pr_number: u64,
    ) -> ForemandResult<ParkArmedResult> {
        crate::tracker_ops::require_pos(pr_number, "pr_number")?;
        let attempt = auth.claims().attempt_id.to_string();
        self.park_lane_armed_manually(&attempt, pr_number, Some(&auth))
            .await
    }

    async fn park_lane_armed_manually(
        self: &Arc<Self>,
        attempt: &str,
        pr_number: u64,
        auth: Option<&ParkArmedAuthorization>,
    ) -> ForemandResult<ParkArmedResult> {
        self.core.refuse_pr_only("lane.park_armed")?;
        let lock = self.attempt_locks.get(attempt.to_owned());
        let guard = lock.lock_owned().await;
        let lane = self.require_lane(attempt).await?;
        let already_parked =
            lane.state == LaneState::ParkedArmed && lane.pr_number == Some(pr_number);
        if let Some(auth) = auth {
            let claims = auth.claims();
            if !lane_matches_capability(&lane, claims)
                || claims.exp_unix <= self.core.clock.now_unix()
                || lane.pr_number.is_some_and(|pr| pr != pr_number)
                || (!already_parked
                    && (matches!(auth, ParkArmedAuthorization::Parked(_))
                        || self.core.is_cap_revoked_locally(claims.cap_id)))
            {
                return Err(ForemandError::Forbidden(
                    "capability does not match the lane and PR for parking".into(),
                ));
            }
        }
        self.check_parking_phase(&lane).await?;
        if already_parked {
            return Ok(parked_result(lane, pr_number, true));
        }
        self.require_parkable(&lane)?;
        if let ManualParkEvidence::Merged { head_sha } =
            self.manual_park_evidence(&lane, pr_number).await?
        {
            return self
                .settle_merged_park(guard, lane, pr_number, head_sha)
                .await;
        }
        let (result, _) = self
            .park_lane_generation(guard, lane, pr_number, GenerationPhase::DepartingParked)
            .await?;
        Ok(result)
    }

    /// Settlement stops the lane that may be waiting for this answer, so a closed connection must
    /// not cancel it halfway.
    async fn settle_merged_park(
        self: &Arc<Self>,
        attempt: OwnedMutexGuard<()>,
        lane: LaneRecord,
        pr_number: u64,
        head_sha: String,
    ) -> ForemandResult<ParkArmedResult> {
        let lifecycle = Arc::clone(self);
        Self::run_start(self.start_permit()?, async move {
            let _attempt = attempt;
            let settled = lifecycle
                .settle_merged_pull(lane.clone(), pr_number, &head_sha)
                .await?;
            Ok(ParkArmedResult {
                state: settled.new_state,
                ..parked_result(lane, pr_number, settled.capability_revoked)
            })
        })
        .await
    }

    /// Reads the pull request from GitHub, because the stored row can miss a recent disarm. Only an
    /// entry to a manual park needs this: a later disarm leaves the lane parked.
    async fn manual_park_evidence(
        &self,
        lane: &LaneRecord,
        pr_number: u64,
    ) -> ForemandResult<ManualParkEvidence> {
        let (pull, live) = load_pull_for_write_detailed(&self.core, &lane.repo, pr_number, false)
            .await?
            .and_then(|(pull, live)| Some((pull, live?)))
            .ok_or_else(|| ForemandError::NotFound {
                entity: "pull_request",
                key: format!("{}#{pr_number}", lane.repo),
            })?;
        let refuse = |reason: &str| {
            Err(conflict(format!(
                "lane {} stays {}: PR #{pr_number} {reason}",
                lane.attempt_id, lane.state
            )))
        };
        if !live
            .base_repo
            .as_deref()
            .is_some_and(|repo| repo.eq_ignore_ascii_case(&lane.repo))
        {
            return refuse("does not target the lane's repository");
        }
        if !live.closing_issues.contains(&lane.issue) && !is_issue_branch(&live.branch, lane.issue)
        {
            return refuse("does not belong to the lane's issue");
        }
        match live.state.as_str() {
            "merged" => Ok(ManualParkEvidence::Merged {
                head_sha: live.head_sha,
            }),
            "open" if live.auto_merge && !live.head_sha.is_empty() => {
                match self.core.landing_route(&pull).await {
                    Ok(_) => Ok(ManualParkEvidence::Armed),
                    Err(failure) => {
                        let cause = ForemandError::from(failure).to_rpc_error().message;
                        refuse(&format!("may not land: {cause}"))
                    }
                }
            }
            "open" => refuse("has no auto-merge armed on its current head"),
            _ => refuse("is not open"),
        }
    }

    pub(crate) async fn park_lane_armed_auto(
        self: &Arc<Self>,
        expected: &LaneRecord,
        pr_number: u64,
        arm: impl AsyncFnOnce() -> ForemandResult<()>,
    ) -> ForemandResult<Option<AutoParkedProcess>> {
        self.core.refuse_pr_only("parking an armed lane")?;
        let lock = self.attempt_locks.get(expected.attempt_id.clone());
        let guard = lock.lock_owned().await;
        let lane = self.require_lane(&expected.attempt_id).await?;
        if lane.state == LaneState::ParkedArmed && lane.pr_number == Some(pr_number) {
            return Ok(None);
        }
        if lane.capability_id != expected.capability_id
            || lane.pr_number.is_some_and(|pr| pr != pr_number)
        {
            return Err(conflict(
                "lane generation or PR changed during merge-plan evaluation",
            ));
        }
        self.check_parking_phase(&lane).await?;
        self.require_parkable(&lane)?;
        arm().await?;
        let (_, departing) = self
            .park_lane_generation(
                guard,
                lane.clone(),
                pr_number,
                GenerationPhase::DepartingAutoParked,
            )
            .await?;
        if let Some(identity) = departing {
            return Ok(Some(AutoParkedProcess {
                identity,
                attached: true,
            }));
        }
        Ok(persisted_identity(&lane).map(|identity| {
            self.restore_signal_authority(&lane, identity);
            AutoParkedProcess {
                identity,
                attached: false,
            }
        }))
    }

    async fn check_parking_phase(&self, lane: &LaneRecord) -> ForemandResult<()> {
        if matches!(
            self.live_phase(&lane.attempt_id).await,
            Some(GenerationPhase::Interrupted { .. })
        ) {
            return Err(conflict(format!(
                "lane {} still has an interrupted process",
                lane.attempt_id
            )));
        }
        Ok(())
    }

    fn require_parkable(&self, lane: &LaneRecord) -> ForemandResult<()> {
        if !can_transition_lane_state(lane.state, LaneState::ParkedArmed) {
            return Err(ForemandError::InvalidLaneState {
                attempt_id: lane.attempt_id.clone(),
                from: lane.state,
                to: LaneState::ParkedArmed,
            });
        }
        Ok(())
    }

    async fn park_lane_generation(
        self: &Arc<Self>,
        attempt: OwnedMutexGuard<()>,
        lane: LaneRecord,
        pr_number: u64,
        phase: GenerationPhase,
    ) -> ForemandResult<(ParkArmedResult, Option<ProcessIdentity>)> {
        let cap_id = parse_cap(lane.capability_id.as_deref());
        let lifecycle = Arc::clone(self);
        let (_attempt, updated, departing) = Self::run_start(self.start_permit()?, async move {
            let (updated, departing) = lifecycle
                .commit_parked_generation(&lane, pr_number, phase)
                .await?;
            Ok((attempt, updated, departing))
        })
        .await?;
        let caps: HashSet<Uuid> = cap_id
            .into_iter()
            .chain(departing.and_then(|(_, cap)| cap))
            .collect();
        let capability_revoked = self.revoke_all(caps).await;
        Ok((
            parked_result(updated, pr_number, capability_revoked),
            departing.map(|(identity, _)| identity),
        ))
    }

    /// Commits the park and moves the live generation to departing. Cancelling this in between
    /// would settle the process's exit as a failed lane.
    async fn commit_parked_generation(
        &self,
        lane: &LaneRecord,
        pr_number: u64,
        phase: GenerationPhase,
    ) -> ForemandResult<(LaneRecord, Option<(ProcessIdentity, Option<Uuid>)>)> {
        let armed = matches!(phase, GenerationPhase::DepartingAutoParked);
        let disposition = if armed {
            ParkDisposition::AutoParked
        } else {
            ParkDisposition::ManualParked
        };
        let phase = if self.stop_process_without_port(&lane.attempt_id).await? {
            GenerationPhase::DepartingAutoParked
        } else {
            phase
        };
        let now = self.core.clock.now_unix();
        let attempt_uuid = parse_attempt_uuid(&lane.attempt_id)?;
        let event = parked_event(lane, attempt_uuid, pr_number, now);
        if let Some(cap) = parse_cap(lane.capability_id.as_deref()) {
            self.core.remember_parked_capability(cap);
        }
        let transition = self
            .park_transition(&lane.attempt_id, Some(pr_number), now, [])
            .await
            .with_telemetry(LaneTelemetry::Parked(disposition));
        let updated = if armed {
            let store = &self.core.store;
            let (updated, _) = self
                .core
                .commit_event(event, |event, now| {
                    store.park_lane_settling_arm(&lane.attempt_id, transition, event, now)
                })
                .await?;
            updated
        } else {
            self.commit_lane_transition(&lane.attempt_id, transition, Some(event), Vec::new())
                .await?
        };
        let departing = self
            .active_lanes
            .lock()
            .await
            .get_mut(&lane.attempt_id)
            .and_then(|st| {
                let mut live_gen = st.live.take()?;
                let departing = (live_gen.identity, live_gen.capability_id);
                live_gen.phase = phase;
                if lane.pr_number.is_none()
                    && let Some(bound) = &mut live_gen.bound
                {
                    bound.first_observed_pr_ms = bound.elapsed_ms(Instant::now());
                }
                st.departing.push(live_gen);
                Some(departing)
            });
        self.release_build_slots(&lane.attempt_id).await;
        Ok((updated, departing))
    }

    /// Stops a live process that holds no port lease, and returns whether there was one. The
    /// parking commit clears the lane's process and records a departing one only with its port.
    async fn stop_process_without_port(&self, attempt_id: &str) -> ForemandResult<bool> {
        let identity = self
            .active_lanes
            .lock()
            .await
            .get(attempt_id)
            .and_then(|lane| lane.live.as_ref())
            .filter(|live| live.port_lease.is_none())
            .map(|live| live.identity);
        let Some(identity) = identity else {
            return Ok(false);
        };
        self.stop_one(identity, self.stop_grace()).await?;
        Ok(true)
    }

    pub async fn resume_lane(
        self: &Arc<Self>,
        mut request: ResumeLaneRequest,
    ) -> ForemandResult<ResumeResult> {
        if let Some(note) = request.resume_note.take() {
            request.resume_note = single_line_note(&note)?;
        }
        Box::pin(self.dispatch_resume(request, ResumeScope::Manual)).await
    }

    async fn dispatch_resume(
        self: &Arc<Self>,
        request: ResumeLaneRequest,
        scope: ResumeScope<'_>,
    ) -> ForemandResult<ResumeResult> {
        let initial = self.resolve_lane(&request.selector).await?;
        let slug = RepoSlug::parse(&initial.repo)?.canonical();
        let attempt_id = parse_attempt_uuid(&initial.attempt_id)?;
        let admitted = self
            .admit_resume_attempt(
                ResumeTarget {
                    slug: &slug,
                    attempt_id: &initial.attempt_id,
                    stopped: None,
                },
                &request,
                scope,
            )
            .await?;
        if request.dry_run {
            let lane = admitted.lane;
            return Ok(ResumeResult {
                attempt_id: lane.attempt_id,
                repo: lane.repo,
                issue: lane.issue,
                reason: request.reason,
                dry_run: true,
                previous_state: lane.state,
                new_state: LaneState::Running,
                pid: None,
                port_base: None,
                capability_id: None,
            });
        }
        let (admitted, stopped) = self
            .recheck_after_stopping(&slug, &request, scope, admitted)
            .await?;
        self.start_admitted_resume(admitted, attempt_id, request, stopped)
            .await
    }

    async fn lock_resume_attempt(
        &self,
        repo: &str,
        attempt_id: &str,
    ) -> ForemandResult<(AdmissionGuard<'_>, OwnedMutexGuard<()>)> {
        self.prewarm_admission(repo).await?;
        let lock = self.attempt_locks.get(attempt_id.to_owned());
        loop {
            let admission = self.lock_admission(repo).await;
            if let Ok(attempt) = Arc::clone(&lock).try_lock_owned() {
                return Ok((admission, attempt));
            }
            drop(admission);
            drop(lock.lock().await);
        }
    }

    /// Locks admission and the attempt. An inspected attempt stays locked while this waits for
    /// admission, which cannot deadlock because an admission holder only tries to lock an attempt.
    async fn lock_inspected_attempt(
        &self,
        target: ResumeTarget<'_>,
        inspected: Option<InspectedCheckpoint>,
    ) -> ForemandResult<(
        AdmissionGuard<'_>,
        OwnedMutexGuard<()>,
        Option<Option<Box<LaneRecord>>>,
    )> {
        let slug = target.slug.as_str();
        let Some(done) = inspected else {
            let (guard, attempt) = self.lock_resume_attempt(slug, target.attempt_id).await?;
            return Ok((guard, attempt, None));
        };
        let guard = self.lock_admission(slug).await;
        Ok((guard, done.attempt, Some(done.clean_lane)))
    }

    async fn admit_resume_attempt(
        &self,
        target: ResumeTarget<'_>,
        request: &ResumeLaneRequest,
        scope: ResumeScope<'_>,
    ) -> ForemandResult<ResumeAdmission<'_>> {
        let ResumeTarget {
            slug,
            attempt_id,
            stopped,
        } = target;
        let explicit = request
            .command
            .clone()
            .or_else(|| self.core.config.default_lane_program.clone());
        let mut prepared_pair: Option<Box<ResumePairSource>> = None;
        let mut inspected: Option<InspectedCheckpoint> = None;
        loop {
            let (guard, attempt, inspection) = self
                .lock_inspected_attempt(target, inspected.take())
                .await?;
            let (repo, state) = self.load_admission_state(slug.as_str()).await?;
            let lane = state
                .lanes
                .iter()
                .find(|row| row.attempt_id == attempt_id)
                .cloned()
                .ok_or_else(|| ForemandError::NotFound {
                    entity: "lane",
                    key: attempt_id.to_owned(),
                })?;
            let context = AdmissionContext::new(&repo, state);
            if let ResumeScope::Wake(wake) = scope {
                self.verify_parked_wake_still_valid(&repo, &context.state.pulls, &lane, &wake)?;
            }
            self.core
                .refuse_unmergeable_visual_qa(&repo.repo, repo.config_yaml.as_deref())?;
            self.check_resume_policies(&context, &lane, request.goal.as_ref(), scope)
                .await?;
            let needs_tree = !request.dry_run
                && explicit.is_none()
                && context.needs_resource_tree(&[lane.issue])?;
            let program = match (explicit.as_ref(), prepared_pair.as_deref()) {
                (Some(program), _) => ResumeProgram::Explicit(program.clone()),
                (None, Some(source)) if source.matches(&repo, needs_tree) => {
                    if inspection.is_none()
                        && self.may_inspect_checkpoint(&lane, request, stopped).await
                    {
                        drop(guard);
                        inspected =
                            Some(Box::pin(self.inspect_checkpoint(attempt, Box::new(lane))).await);
                        continue;
                    }
                    ResumeProgram::Native {
                        source,
                        clean_checkpoint: inspection.flatten().as_deref() == Some(&lane),
                    }
                }
                _ => {
                    if needs_tree {
                        Self::evaluate_resume_admission(&context, &lane)?;
                    }
                    drop(attempt);
                    drop(guard);
                    let source = self.prepare_resume_pair(slug, repo, needs_tree).await?;
                    prepared_pair = Some(Box::new(source));
                    continue;
                }
            };
            let mut plan = self.plan_resume(&context, &lane, request, program).await?;
            plan.settled = scope.settled_by(attempt_id);
            plan.wake_guard = scope.wake_guard(repo, self.core.reviewer_app_id());
            return Ok(ResumeAdmission {
                guard,
                attempt,
                lane,
                plan,
            });
        }
    }

    async fn check_resume_policies(
        &self,
        context: &AdmissionContext,
        lane: &LaneRecord,
        goal: Option<&GoalInput>,
        scope: ResumeScope<'_>,
    ) -> ForemandResult<()> {
        context.check_goal(goal, &[lane.issue])?;
        context.check_default_exclude_labels(&self.core, goal, &[lane.issue])?;
        self.core
            .check_live_exclude_labels(&lane.repo, &[lane.issue], goal)
            .await?;
        self.core.require_relay_policy().await?;
        self.core
            .refuse_armed_pull(&context.state.pulls, lane.issue, lane.pr_number)?;
        self.check_resume_lane(lane, scope).await?;
        self.core
            .governor
            .check_resume_admission(&lane.repo, &lane.attempt_id, lane.state)
            .await
    }

    async fn prepare_resume_pair(
        &self,
        slug: &RepoSlug,
        repo: RepoRecord,
        needs_tree: bool,
    ) -> ForemandResult<ResumePairSource> {
        let sha = repo.default_sha.as_deref();
        let tree_paths = if needs_tree {
            let mirror =
                if self.core.config.workspace_provisioning == WorkspaceProvisioningMode::GitCow {
                    let sha = sha.ok_or_else(|| {
                        ws_err(format!(
                            "repo {slug} has no default_sha for sequential resource allocation"
                        ))
                    })?;
                    Some(self.ensure_repo_mirror_and_commit(slug, &repo, sha).await?)
                } else {
                    None
                };
            Some(Self::read_resource_tree(&repo, sha, mirror.as_deref()).await?)
        } else {
            None
        };
        let pair = match self.load_trusted_repo_pair(slug, &repo, sha, false).await? {
            LoadedRepoPair::Authoritative(src) => src,
            LoadedRepoPair::DeferredUntilMirrorReady => AuthoritativeRepoPair::None,
        };
        Ok(ResumePairSource {
            repo,
            pair,
            tree_paths,
        })
    }

    /// Whether a clean worktree would start a new conversation. A process of an earlier generation
    /// can still write to the worktree, so `stopped` names the only recorded one that cannot.
    async fn may_inspect_checkpoint(
        &self,
        lane: &LaneRecord,
        request: &ResumeLaneRequest,
        stopped: Option<ProcessIdentity>,
    ) -> bool {
        !request.dry_run
            && may_start_fresh(self.core.config.resume_thread_policy, request.reason, lane)
            && persisted_identity(lane).is_none_or(|identity| Some(identity) == stopped)
            && self.departing_generation_count(&lane.attempt_id).await == 0
    }

    async fn inspect_checkpoint(
        &self,
        attempt: OwnedMutexGuard<()>,
        lane: Box<LaneRecord>,
    ) -> InspectedCheckpoint {
        let clean = self.is_clean_checkpoint(&lane).await;
        InspectedCheckpoint {
            attempt,
            clean_lane: clean.then_some(lane),
        }
    }

    async fn is_clean_checkpoint(&self, lane: &LaneRecord) -> bool {
        let cfg = &self.core.config;
        let Ok(privilege) = cfg.lane_identity.resolve_privilege(lane.account) else {
            return false;
        };
        let Some((program, args)) = lane.workspace_path.as_deref().and_then(|workspace| {
            checkpoint_command(&privilege, workspace, cfg.seatbelt_write_fence)
        }) else {
            return false;
        };
        let mut runner = OsCommandRunner::with_timeout(CHECKPOINT_TIMEOUT);
        if let PrivilegeStrategy::SudoOnce {
            signal_authority, ..
        } = privilege
        {
            runner = runner.with_signal_authority(signal_authority);
        }
        tokio::task::spawn_blocking(move || runner.run(program, &args))
            .await
            .is_ok_and(|output| output.is_ok_and(|output| reports_clean_checkpoint(&output)))
    }

    async fn recheck_after_stopping<'a>(
        &'a self,
        slug: &RepoSlug,
        request: &ResumeLaneRequest,
        scope: ResumeScope<'_>,
        admitted: ResumeAdmission<'a>,
    ) -> ForemandResult<(ResumeAdmission<'a>, Option<ProcessIdentity>)> {
        let Some(identity) = persisted_identity(&admitted.lane) else {
            return Ok((admitted, None));
        };
        let ResumeAdmission {
            guard,
            attempt,
            lane,
            ..
        } = admitted;
        drop(guard);
        if !self.kill_unattached_process(&lane, identity).await {
            return Err(conflict(format!(
                "lane {} still has process {} that could not be stopped",
                lane.attempt_id, identity.pid
            )));
        }
        drop(attempt);

        match self
            .admit_resume_attempt(
                ResumeTarget {
                    slug,
                    attempt_id: &lane.attempt_id,
                    stopped: Some(identity),
                },
                request,
                scope,
            )
            .await
        {
            Ok(fresh)
                if fresh.lane.state == lane.state
                    && persisted_identity(&fresh.lane) == Some(identity) =>
            {
                Ok((fresh, Some(identity)))
            }
            Ok(_) => Err(conflict(format!(
                "lane {} changed while stopping process {}",
                lane.attempt_id, identity.pid
            ))),
            Err(err) => {
                self.settle_refused_replacement(&lane, identity).await;
                Err(err)
            }
        }
    }

    async fn settle_refused_replacement(&self, stopped: &LaneRecord, identity: ProcessIdentity) {
        let lock = self.attempt_locks.get(stopped.attempt_id.clone());
        let _attempt = lock.lock().await;
        match self.core.store.get_lane(&stopped.attempt_id).await {
            Ok(Some(lane))
                if persisted_identity(&lane) == Some(identity)
                    && self.live_phase(&lane.attempt_id).await.is_none() =>
            {
                self.settle_stopped_resume(&lane).await;
            }
            Ok(_) => {}
            Err(err) => {
                warn!(attempt_id = %stopped.attempt_id, error = %err, "failed to reload stopped lane for resume rollback")
            }
        }
    }

    async fn settle_stopped_resume(&self, lane: &LaneRecord) {
        if lane.state != LaneState::Resuming {
            return;
        }
        let now = self.core.clock.now_unix();
        if let Err(err) = self
            .settle_interrupted_lane(
                lane,
                now,
                Some(LaneExitOutcome::Unknown),
                EndedGenerations::default(),
            )
            .await
        {
            warn!(attempt_id = %lane.attempt_id, error = %err, "failed to settle stopped resume");
            return;
        }
        self.release_build_slots(&lane.attempt_id).await;
        self.revoke_all(parse_cap(lane.capability_id.as_deref()))
            .await;
    }

    async fn start_admitted_resume(
        self: &Arc<Self>,
        admitted: ResumeAdmission<'_>,
        attempt_id: Uuid,
        request: ResumeLaneRequest,
        stopped: Option<ProcessIdentity>,
    ) -> ForemandResult<ResumeResult> {
        let ResumeAdmission {
            guard,
            attempt,
            lane,
            mut plan,
        } = admitted;
        let permit = match self.start_permit() {
            Ok(permit) => permit,
            Err(err) => {
                drop(guard);
                if stopped.is_some() {
                    self.settle_stopped_resume(&lane).await;
                }
                return Err(err);
            }
        };
        let mut in_flight = self.in_flight_attempts.lock().await;
        let exp = self
            .core
            .clock
            .now_unix()
            .saturating_add(MAX_CAPABILITY_TTL_SECS);
        let previous_cap = parse_cap(lane.capability_id.as_deref()).map(|cap_id| {
            self.core.unregister_capability(cap_id, Some(exp));
            cap_id.to_string()
        });
        if lane.state != LaneState::Resuming {
            let resumed = self
                .persist_resume_begin(
                    &lane.attempt_id,
                    plan.wake_guard.take(),
                    previous_cap.as_deref().map(|cap_id| (cap_id, exp)),
                )
                .await?;
            if !resumed {
                drop(in_flight);
                drop(guard);
                return Err(conflict(format!(
                    "wake PR changed before resuming lane {}",
                    lane.attempt_id
                )));
            }
        } else if let Some(cap_id) = previous_cap {
            self.core
                .store
                .record_capability_revocation(&cap_id, exp)
                .await?;
        }
        in_flight.insert(lane.attempt_id.clone());
        drop(in_flight);
        drop(guard);
        let lifecycle = Arc::clone(self);
        Self::run_start(permit, async move {
            let _attempt = attempt;
            if stopped.is_some() {
                lifecycle.clear_stopped_resume(&lane).await?;
            }
            lifecycle
                .finish_resume(lane, attempt_id, request, plan)
                .await
        })
        .await
    }

    async fn persist_resume_begin(
        &self,
        attempt_id: &str,
        wake_guard: Option<Box<OwnedWakeGuard>>,
        previous_cap: Option<(&str, i64)>,
    ) -> ForemandResult<bool> {
        let Some(wg) = wake_guard else {
            self.core
                .store
                .begin_lane_resume(attempt_id, previous_cap)
                .await?;
            return Ok(true);
        };
        let repo = wg.repo.repo.clone();
        let pr = wg.pr;
        let pred = move |pull: &PullRecord, lane: &LaneRecord| wg.still_valid(pull, lane);
        Ok(self
            .core
            .store
            .begin_lane_resume_if(attempt_id, previous_cap, Some((repo.as_str(), pr, pred)))
            .await?
            .is_some())
    }

    async fn clear_stopped_resume(&self, lane: &LaneRecord) -> ForemandResult<()> {
        if let Err(err) = self.core.store.clear_lane_process(&lane.attempt_id).await {
            self.in_flight_attempts
                .lock()
                .await
                .remove(&lane.attempt_id);
            self.settle_stopped_resume(lane).await;
            return Err(err.into());
        }
        Ok(())
    }

    async fn check_resume_lane(
        &self,
        lane: &LaneRecord,
        scope: ResumeScope<'_>,
    ) -> ForemandResult<()> {
        if !scope.allows(lane.state) {
            return Err(ForemandError::InvalidLaneState {
                attempt_id: lane.attempt_id.clone(),
                from: lane.state,
                to: LaneState::Resuming,
            });
        }
        if self.live_phase(&lane.attempt_id).await.is_some() {
            return Err(conflict(format!(
                "lane {} already has a live generation",
                lane.attempt_id
            )));
        }
        Ok(())
    }

    async fn plan_resume(
        &self,
        context: &AdmissionContext,
        lane: &LaneRecord,
        request: &ResumeLaneRequest,
        program: ResumeProgram<'_>,
    ) -> ForemandResult<ResumePlan> {
        let cfg = &self.core.config;
        let privilege = cfg.lane_identity.resolve_privilege(lane.account)?;
        let conflicting_files = if request.reason == LaneResumeReason::Conflict {
            context
                .state
                .pulls
                .iter()
                .find(|pr| Some(pr.number) == lane.pr_number)
                .and_then(|pr| pr.conflicting_files.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };

        match program {
            ResumeProgram::Explicit(program) => {
                let resolved_route = self
                    .core
                    .governor
                    .resolve_route(&lane.route, lane.account, Some(lane.account))
                    .await?;
                Self::evaluate_resume_admission(context, lane)?;
                let route_update = resume_route_update(lane, &resolved_route, FieldUpdate::Keep);
                let execution = PreparedLaneExecution::ExplicitCommand {
                    program,
                    args: request
                        .args
                        .clone()
                        .unwrap_or_else(|| cfg.default_lane_args.clone()),
                };
                Ok(ResumePlan {
                    launch: PlannedIssueLaunch {
                        role: context.lane_role(lane.issue),
                        resolved_route,
                        privilege,
                        execution,
                    },
                    context_mode: None,
                    thread_id: lane.thread_id.clone(),
                    route_update,
                    conflicting_files,
                    settled: None,
                    wake_guard: None,
                })
            }
            ResumeProgram::Native {
                source,
                clean_checkpoint,
            } => {
                self.plan_harness_resume(
                    context,
                    lane,
                    source,
                    ResumeSession {
                        reason: request.reason,
                        conflicting_files,
                        resume_note: request.resume_note.clone(),
                        privilege,
                        clean_checkpoint,
                    },
                )
                .await
            }
        }
    }

    async fn plan_harness_resume(
        &self,
        context: &AdmissionContext,
        lane: &LaneRecord,
        source: &ResumePairSource,
        session: ResumeSession,
    ) -> ForemandResult<ResumePlan> {
        let cfg = &self.core.config;
        let foreman_cfg = context.settings()?;
        let role = context.lane_role(lane.issue);
        let roles = LaneRoleChoices::for_resume(cfg, role, lane)?;
        let failover_order = &self.core.governor.config().route_failover_order;
        let layers = resolve_lane_pair_config(
            &cfg.pair_system_config_path,
            cfg.pair_user_config_path.as_deref(),
            source.pair.as_source(),
            foreman_cfg,
            roles.launcher_config(&cfg.roles_file_path, failover_order),
        )?;
        let role_sel = roles.resolve(role, &cfg.roles_file_path)?;
        let (resolved_route, target) = NativeRouteRequest {
            requested_route: &lane.route,
            requested_account: lane.account,
            required_account: Some(lane.account),
            role_sel: &role_sel,
            foreman_cfg,
            failover_order,
            providers: &roles.providers,
            exhausted_routes: &self.core.governor.active_exhausted_routes().await?,
            now_unix: self.core.clock.now_unix(),
        }
        .resolve()?;
        Self::evaluate_resume_admission(context, lane)?;
        let compatible_route = self
            .can_reuse_session(lane, foreman_cfg, &resolved_route, &target)
            .await?;
        let context_mode = ResumeContextMode::select(compatible_route, session.clean_checkpoint);
        let (thread_id, thread_update) = context_mode.thread(lane);
        let route_update = resume_route_update(lane, &resolved_route, thread_update);
        let mode = LaneInvocationMode::Resume {
            reason: session.reason,
            thread_id: thread_id.clone(),
            pr_number: lane.pr_number,
            conflicting_files: session.conflicting_files.clone(),
            resume_note: session.resume_note,
        };
        let allocations = context
            .allocate_lane_resources(&[lane.issue], source.tree_paths.as_deref())?
            .remove(&lane.issue)
            .unwrap_or_default();
        let inv = NativeInvocationRequest {
            daemon_cfg: cfg,
            foreman_cfg,
            providers: &roles.providers,
            layers: &layers,
            role,
            target,
            skill: lane
                .skill
                .as_deref()
                .unwrap_or_else(|| role.skill(foreman_cfg)),
            repo: &lane.repo,
            issue: lane.issue,
            mode: &mode,
            allocations: &allocations,
        }
        .build()?;
        Ok(ResumePlan {
            launch: PlannedIssueLaunch {
                role,
                resolved_route,
                privilege: session.privilege,
                execution: PreparedLaneExecution::NativeHarness(Box::new(inv)),
            },
            context_mode: lane.thread_id.is_some().then_some(context_mode),
            thread_id,
            route_update,
            conflicting_files: session.conflicting_files,
            settled: None,
            wake_guard: None,
        })
    }

    /// Whether a session ID recorded for `lane` is valid on `target`. A routed lane must have last
    /// run on the same provider, model and harness, so missing history counts as a mismatch.
    async fn can_reuse_session(
        &self,
        lane: &LaneRecord,
        foreman_cfg: &ForemanConfig,
        route: &ResolvedRoute,
        target: &LaneRouteTarget,
    ) -> ForemandResult<bool> {
        if !lane.route.trim().eq_ignore_ascii_case(&route.route) {
            return Ok(false);
        }
        if lane.account == LaneAccount::Primary {
            return Ok(infer_route_harness(&lane.route, foreman_cfg) == Some(target.harness()));
        }
        let store = &self.core.store;
        let last = store.last_lane_generation(&lane.attempt_id).await?;
        Ok(last.is_some_and(|last| {
            last.provider.as_deref() == target.provider()
                && last.model.as_deref() == Some(target.model())
                && last.harness == Some(target.harness())
        }))
    }

    async fn finish_resume(
        self: &Arc<Self>,
        lane: LaneRecord,
        attempt_id: Uuid,
        request: ResumeLaneRequest,
        plan: ResumePlan,
    ) -> ForemandResult<ResumeResult> {
        let reason = request.reason;
        let previous_state = lane.state;
        if let Some(mode) = plan.context_mode {
            info!(
                attempt_id = %lane.attempt_id,
                repo = %lane.repo,
                issue = lane.issue,
                reason = reason.as_str(),
                resume_context_mode = mode.as_str(),
                "resuming lane"
            );
        }
        let env = resume_env(&self.core.config, &lane, request, &plan);
        let mut minted_cap = None;
        let preparing = Instant::now();
        let attempt: Result<SpawnedMeta, (&str, SpawnFailure)> = async {
            let (workspace, files) = self
                .prepare_resume(&lane, attempt_id, &plan.launch)
                .await
                .map_err(|failure| {
                    let tag = match failure.stage {
                        PrepareStage::Workspace => "workspace_prepare_failed",
                        PrepareStage::LaneFiles => "resume_spawn_failed",
                    };
                    (tag, SpawnFailure::NotSpawned(failure.error))
                })?;
            let minted = match self.mint_lane_cap(&lane, attempt_id, None).await {
                Ok(minted) => minted,
                Err(err) => {
                    let tmpdir = files.and_then(|files| files.tmpdir);
                    self.reclaim_tmpdir(tmpdir, lane.account).await;
                    return Err(("capability_mint_failed", SpawnFailure::NotSpawned(err)));
                }
            };
            minted_cap = Some((minted.cap_id, minted.claims.exp_unix));
            self.prepare_and_spawn_lane(LaneSpawnRequest {
                lane: &lane,
                attempt_id,
                workspace: &workspace,
                planned: plan.launch,
                files,
                minted: &minted,
                env,
                activation: LaneActivation::Resume {
                    reason,
                    route_update: plan.route_update,
                    attempt_spent: !had_no_login(lane.exit_cause.as_deref()),
                    settled: plan.settled,
                },
                provision: preparing.elapsed(),
            })
            .await
            .map_err(|err| ("resume_spawn_failed", err))
        }
        .await;
        self.in_flight_attempts
            .lock()
            .await
            .remove(&lane.attempt_id);
        let (rec, pid, port_base, cap_id) = match attempt {
            Ok(active) => active,
            Err((tag, failure)) => {
                self.rollback_resume(&lane, minted_cap, tag, &failure).await;
                return Err(failure.into());
            }
        };
        Ok(ResumeResult {
            attempt_id: rec.attempt_id,
            repo: rec.repo,
            issue: rec.issue,
            reason,
            dry_run: false,
            previous_state,
            new_state: rec.state,
            pid: Some(pid),
            port_base: Some(port_base),
            capability_id: Some(cap_id),
        })
    }

    async fn rollback_resume(
        &self,
        lane: &LaneRecord,
        minted: Option<(Uuid, i64)>,
        tag: &str,
        failure: &SpawnFailure,
    ) {
        if self.live_phase(&lane.attempt_id).await.is_some() {
            return;
        }
        if let Some((cap, expiry)) = minted {
            self.revoke_cap(cap, Some(expiry)).await;
        }
        if lane.state == LaneState::ParkedArmed
            || (lane.state == LaneState::Resuming
                && lane.pr_number.is_some()
                && !self.core.config.disable_auto_merge)
        {
            self.restore_parked_after_resume(lane, failure.stage(tag))
                .await;
        } else {
            let cause = failure.cause(tag);
            let cause = if matches!(failure, SpawnFailure::NotSpawned(_))
                && had_no_login(lane.exit_cause.as_deref())
            {
                format!("{NOT_LOGGED_IN_CAUSE}: {cause}")
            } else {
                cause
            };
            let exited = LaneTransition::Exited {
                exit_cause: Some(cause),
                ended_at: self.core.clock.now_unix(),
                pr_number: None,
            };
            let exited = Self::after_failed_start(exited, failure.stage(tag));
            self.try_transition_lane(&lane.attempt_id, exited).await;
        }
        self.core.wake_watch(&lane.repo, WakeCause::LaneChanged);
    }

    async fn restore_parked_after_resume(&self, lane: &LaneRecord, stage: StartFailureStage) {
        let _revocation_wake = self.core.revocation_wake();
        let now = self.core.clock.now_unix();
        let id = &lane.attempt_id;
        let parked = self.park_transition(id, lane.pr_number, now, []).await;
        let parked = Self::after_failed_start(parked, stage);
        if let Err(err) = self.core.store.transition_lane_at(id, parked, now).await {
            warn!(attempt_id = %id, error = %err, "failed to restore parked lane after resume");
        }
    }

    async fn prepare_resume(
        &self,
        lane: &LaneRecord,
        attempt_id: Uuid,
        launch: &PlannedIssueLaunch,
    ) -> Result<(PathBuf, Option<LaneFiles>), PrepareFailure> {
        let path = self.resume_workspace_path(lane, attempt_id)?;
        if matches!(launch.privilege, PrivilegeStrategy::SudoOnce { .. }) {
            let files = self
                .prepare_restricted_resume(lane, attempt_id, &path, launch)
                .await?;
            return Ok((path, Some(files)));
        }
        let path = self
            .prepare_local_resume(path, launch.privilege.clone())
            .await?;
        Ok((path, None))
    }

    fn resume_workspace_path(
        &self,
        lane: &LaneRecord,
        attempt_id: Uuid,
    ) -> ForemandResult<PathBuf> {
        match lane.workspace_path.as_deref() {
            Some(path) => Ok(PathBuf::from(path)),
            None if self.core.config.workspace_provisioning
                == WorkspaceProvisioningMode::GitCow =>
            {
                Err(ws_err(format!(
                    "lane {} has no workspace_path",
                    lane.attempt_id
                )))
            }
            None => Ok(self.workspace_path_for(
                lane.account,
                &RepoSlug::parse(&lane.repo)?.canonical(),
                lane.issue,
                attempt_id,
            )),
        }
    }

    async fn prepare_restricted_resume(
        &self,
        lane: &LaneRecord,
        attempt_id: Uuid,
        workspace: &Path,
        launch: &PlannedIssueLaunch,
    ) -> Result<LaneFiles, PrepareFailure> {
        let resume = RestrictedResume {
            account: lane.account,
            workspace: workspace.to_path_buf(),
            mode: self.core.config.workspace_provisioning,
            files: self
                .lane_files_request(&lane.repo, &launch.execution, lane.account, attempt_id)
                .await
                .map_err(|error| PrepareFailure {
                    stage: PrepareStage::LaneFiles,
                    may_leave_files: false,
                    error,
                })?,
        };
        let (root, prep, privilege) = (
            self.reclaimer.workspaces_root().to_path_buf(),
            Arc::clone(&self.workspace_access),
            launch.privilege.clone(),
        );
        let prepared = {
            let lock = self
                .lane_tmpdir_locks
                .get((lane.account, lane_tmp_prefix(attempt_id)));
            let _guard = lock.lock().await;
            tokio::task::spawn_blocking(move || {
                prep.prepare_restricted_resume(&root, &privilege, &resume)
            })
            .await
        }
        .unwrap_or_else(|err| {
            let err = ForemandError::TaskJoin(err.to_string());
            Err(PrepareFailure::unknown_outcome(err))
        });
        if prepared
            .as_ref()
            .is_err_and(|failure| failure.may_leave_files)
        {
            self.sweep_orphaned_lane_tmpdirs(None, &lane.attempt_id, lane.account)
                .await;
        }
        prepared
    }

    async fn prepare_local_resume(
        &self,
        path: PathBuf,
        privilege: PrivilegeStrategy,
    ) -> ForemandResult<PathBuf> {
        let is_git_cow =
            self.core.config.workspace_provisioning == WorkspaceProvisioningMode::GitCow;
        let ws_root = self.reclaimer.workspaces_root().to_path_buf();
        let prep = Arc::clone(&self.workspace_access);
        tokio::task::spawn_blocking(move || {
            if !path.exists() {
                if is_git_cow {
                    return Err(ws_err(format!(
                        "workspace {} no longer exists",
                        path.display()
                    )));
                }
                fs::create_dir_all(&path).map_err(|source| ForemandError::IoPath {
                    path: path.clone(),
                    source,
                })?;
                let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o700));
            }
            prep.prepare_workspace_access(&path, &ws_root, &privilege)?;
            Ok(path)
        })
        .await
        .map_err(|e| ForemandError::TaskJoin(e.to_string()))?
    }
}

/// Whether a wake failed on storage or execution, not because the lane may not resume now.
const fn may_succeed_later(error: &ForemandError) -> bool {
    matches!(
        error,
        ForemandError::Store(_)
            | ForemandError::GitHub(_)
            | ForemandError::Git(_)
            | ForemandError::Broker(_)
            | ForemandError::BrokerUnavailable(_)
            | ForemandError::Runtime(_)
            | ForemandError::Io(_)
            | ForemandError::IoPath { .. }
            | ForemandError::TaskJoin(_)
            | ForemandError::PrOnly(_)
    )
}

fn may_start_fresh(
    policy: ResumeThreadPolicy,
    reason: LaneResumeReason,
    lane: &LaneRecord,
) -> bool {
    policy == ResumeThreadPolicy::FreshOnCleanCheckpoint
        && matches!(
            reason,
            LaneResumeReason::Conflict
                | LaneResumeReason::CheckFailed
                | LaneResumeReason::ReviewChangesRequested
        )
        && lane.pr_number.is_some()
        && lane.thread_id.is_some()
}

/// Inspects the worktree as the lane's own user, because its Git config is lane-controlled.
/// Returns `None` if that is not possible.
fn checkpoint_command(
    privilege: &PrivilegeStrategy,
    workspace: &str,
    write_fence: bool,
) -> Option<(&'static str, Vec<String>)> {
    const ENV_BIN: &str = "/usr/bin/env";
    let (program, mut argv) = match privilege {
        PrivilegeStrategy::CurrentUser => (ENV_BIN, Vec::new()),
        PrivilegeStrategy::SudoOnce { target_user, .. } => {
            (SUDO_BIN_PATH, vec!["-n", "-u", target_user, "--", ENV_BIN])
        }
        PrivilegeStrategy::DropUidGid { .. } => return None,
    };
    argv.extend([
        "-C",
        workspace,
        "PATH=/Library/Developer/CommandLineTools/usr/bin:/usr/bin:/bin",
        "LC_ALL=C",
        "GIT_CONFIG_NOSYSTEM=1",
        "GIT_CONFIG_GLOBAL=/dev/null",
        "GIT_TERMINAL_PROMPT=0",
    ]);
    if write_fence {
        argv.extend([SANDBOX_EXEC_BIN_PATH, "-p", CHECKPOINT_FENCE_PROFILE]);
    }
    argv.extend(["/bin/sh", "-c", CHECKPOINT_SCRIPT]);
    Some((program, argv.into_iter().map(str::to_owned).collect()))
}

/// Git skips what it cannot read with only a warning, so any diagnostic means "not clean".
fn reports_clean_checkpoint(output: &CommandOutput) -> bool {
    output.success && output.stdout.is_empty() && output.stderr.is_empty()
}

fn resume_route_update(
    lane: &LaneRecord,
    route: &ResolvedRoute,
    thread_id: FieldUpdate<String>,
) -> Option<RoutePersistUpdate> {
    let changed = route.failed_over || !route.route.eq_ignore_ascii_case(&lane.route);
    (changed || matches!(thread_id, FieldUpdate::Clear)).then(|| RoutePersistUpdate {
        route: route.route.clone(),
        thread_id,
    })
}

fn resume_env(
    cfg: &DaemonConfig,
    lane: &LaneRecord,
    request: ResumeLaneRequest,
    plan: &ResumePlan,
) -> BTreeMap<String, String> {
    let mut env = lane_env(cfg, request.env);
    env.insert(
        "FOREMAN_RESUME_REASON".into(),
        request.reason.as_str().to_owned(),
    );
    if let Some(tid) = &plan.thread_id {
        env.insert("FOREMAN_RESUME_THREAD_ID".into(), tid.clone());
    }
    if let Some(pr_number) = lane.pr_number {
        env.insert("FOREMAN_RESUME_PR".into(), pr_number.to_string());
        if !plan.conflicting_files.is_empty() {
            env.insert(
                "FOREMAN_CONFLICTING_FILES".into(),
                plan.conflicting_files.join("\n"),
            );
        }
    }
    env
}

pub(super) fn parked_event(lane: &LaneRecord, id: Uuid, pr_number: u64, now: i64) -> WatchEvent {
    WatchEvent::LaneParkedArmed {
        repo: lane.repo.clone(),
        issue: lane.issue,
        attempt_id: id,
        pr_number,
        ts_unix: now,
    }
}

#[cfg(test)]
mod tests {
    use foreman_test_support::git;

    use super::*;

    #[test]
    fn a_resume_note_is_bounded_and_becomes_one_plain_line() {
        let longest = "x".repeat(512);
        for (note, line) in [
            (longest.as_str(), Some(longest.as_str())),
            (" a\r\nb\t\0c\u{1b}\u{85}d\u{2028}e ", Some("a b c d e")),
            (" \n\0", None),
            ("", None),
        ] {
            assert_eq!(single_line_note(note).unwrap().as_deref(), line, "{note:?}");
        }
        for note in ["x".repeat(513), " ".repeat(513), "é".repeat(257)] {
            let refused = single_line_note(&note);
            assert!(matches!(refused, Err(ForemandError::InvalidParams(_))));
        }
    }

    #[test]
    fn checkpoint_inspection_finds_every_kind_of_unfinished_work() {
        type Prepare = fn(&Path);
        const HEAD_COPY: fn(&Path, &str) = |ws, name| {
            git(ws, &["update-ref", name, "HEAD"]);
        };
        let cases: &[(&str, bool, Prepare)] = &[
            ("published", true, |_| {}),
            ("detached with ignored files", true, |ws| {
                git(ws, &["checkout", "--quiet", "--detach"]);
                fs::write(ws.join("build.log"), "output").unwrap();
            }),
            ("newline in a tracked name", true, |ws| {
                fs::write(ws.join("odd\nname"), "x").unwrap();
                git(ws, &["add", "."]);
                git(ws, &["commit", "--quiet", "-m", "odd"]);
            }),
            ("modified", false, |ws| {
                fs::write(ws.join("a.txt"), "new").unwrap()
            }),
            ("staged", false, |ws| {
                fs::write(ws.join("a.txt"), "new").unwrap();
                git(ws, &["add", "a.txt"]);
            }),
            ("mode change hidden by config", false, |ws| {
                git(ws, &["config", "core.fileMode", "false"]);
                fs::set_permissions(ws.join("a.txt"), fs::Permissions::from_mode(0o755)).unwrap();
            }),
            ("assume-unchanged", false, |ws| {
                git(ws, &["update-index", "--assume-unchanged", "a.txt"]);
                fs::write(ws.join("a.txt"), "new").unwrap();
            }),
            ("skip-worktree", false, |ws| {
                git(ws, &["update-index", "--skip-worktree", "a.txt"]);
                fs::write(ws.join("a.txt"), "new").unwrap();
            }),
            ("submodule", false, |ws| {
                let head = git(ws, &["rev-parse", "HEAD"]);
                let entry = format!("160000,{head},sub");
                git(ws, &["update-index", "--add", "--cacheinfo", &entry]);
                git(ws, &["commit", "--quiet", "-m", "submodule"]);
            }),
            ("bisect", false, |ws| {
                git(ws, &["bisect", "start"]);
            }),
            ("cherry-pick", false, |ws| HEAD_COPY(ws, "CHERRY_PICK_HEAD")),
            ("revert", false, |ws| HEAD_COPY(ws, "REVERT_HEAD")),
            ("sequencer", false, |ws| {
                fs::create_dir(ws.join(".git/sequencer")).unwrap();
            }),
            ("am or apply rebase", false, |ws| {
                fs::create_dir(ws.join(".git/rebase-apply")).unwrap();
            }),
            ("unchanged file with a warning", false, |ws| {
                git(
                    ws,
                    &["config", "filter.warn.clean", "cat; echo warning >&2"],
                );
                fs::write(ws.join(".git/info/attributes"), "a.txt filter=warn\n").unwrap();
                fs::write(ws.join("a.txt"), "old").unwrap();
                let file = fs::File::options()
                    .write(true)
                    .open(ws.join("a.txt"))
                    .unwrap();
                file.set_modified(std::time::UNIX_EPOCH).unwrap();
            }),
            ("corrupt index", false, |ws| {
                fs::write(ws.join(".git/index"), "broken").unwrap();
            }),
            ("no repository", false, |ws| {
                fs::remove_dir_all(ws.join(".git")).unwrap()
            }),
        ];
        for (name, clean, prepare) in cases {
            let tmp = tempfile::tempdir().unwrap();
            let ws = tmp.path();
            git(ws, &["init", "--quiet"]);
            fs::write(ws.join("a.txt"), "old").unwrap();
            fs::write(ws.join(".gitignore"), "*.log\n").unwrap();
            git(ws, &["add", "."]);
            git(ws, &["commit", "--quiet", "-m", "published"]);
            prepare(ws);
            let (program, args) =
                checkpoint_command(&PrivilegeStrategy::CurrentUser, ws.to_str().unwrap(), false)
                    .unwrap();
            let output = OsCommandRunner::default().run(program, &args).unwrap();
            assert_eq!(
                reports_clean_checkpoint(&output),
                *clean,
                "{name}: {output:?}"
            );
        }
    }

    #[test]
    fn checkpoint_is_clean_only_after_a_silent_success() {
        for (success, stdout, stderr, clean) in [
            (true, "", "", true),
            (
                true,
                "",
                "warning: could not open directory 'locked/'\n",
                false,
            ),
            (true, "?? new.txt\n", "", false),
            (false, "", "", false),
        ] {
            let output = CommandOutput {
                success,
                exit_code: Some(i32::from(!success)),
                stdout: stdout.into(),
                stderr: stderr.into(),
            };
            assert_eq!(reports_clean_checkpoint(&output), clean, "{output:?}");
        }
    }

    #[test]
    fn checkpoint_inspection_never_runs_lane_git_config_with_daemon_privileges() {
        let restricted = PrivilegeStrategy::SudoOnce {
            target_user: "foreman-lane".into(),
            wrapper_path: None,
            signal_authority: Default::default(),
        };
        let (program, args) = checkpoint_command(&restricted, "/ws/issue-1", true).unwrap();
        assert_eq!(program, SUDO_BIN_PATH);
        assert_eq!(
            args[..7],
            [
                "-n",
                "-u",
                "foreman-lane",
                "--",
                "/usr/bin/env",
                "-C",
                "/ws/issue-1"
            ]
        );
        let position = |name: &str| args.iter().position(|arg| arg == name).unwrap();
        assert!(position(SANDBOX_EXEC_BIN_PATH) < position("/bin/sh"));

        let dropped = PrivilegeStrategy::DropUidGid {
            uid: 501,
            gid: 20,
            supplementary_gids: Vec::new(),
        };
        assert!(checkpoint_command(&dropped, "/ws/issue-1", false).is_none());
    }
}
