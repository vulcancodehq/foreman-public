mod acceptance;
mod default_branch;
mod dispatch;
mod evidence;
mod scenario;
mod settlement;
mod steps;
mod tree;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use foreman_contract::config::{ForemanConfig, VisualQaPolicy, parse_config};
use foreman_contract::sha256::canonical_json_digest;
use foreman_github::GitHubError;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{IpcError, UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::{
    LaneState, MAX_ARTIFACT_FRAME_BYTES, SocketEndpoint, is_zero_sha, validate_commit_sha,
};
use foreman_runtime::BoxFuture;
use foreman_store::{PullRecord, RepoRecord, u64_to_sql};
use serde::Deserialize;
use serde_json::{Value, json};
use tracing::warn;

use crate::config::VisualQaScope;
use crate::core::DaemonCore;
use crate::core::wakes::{Wake, WakeCause, WakeKey, WakeRun};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{ChangedFile, CheckRun, GitHubGateway};
use crate::refine::{visual_acceptance_matcher, visual_recipes_for_paths};
use crate::snapshot_builder::{self, live_check_run};

pub(super) use self::acceptance::Acceptance;
pub(super) use self::default_branch::{
    DefaultHead, reconcile_default_visual_qa, wake_default_visual_qa,
};
use self::dispatch::{Assessment, Availability, EndedHold, Target, cancel_superseded};
pub(super) use self::dispatch::{AssessmentJobs, JobKey};
use self::evidence::{Evidence, EvidenceKey, pull_evidence};
use self::scenario::{Rejection, Report};
use self::settlement::Settlement;
pub(super) use self::settlement::settle_with_visual_qa;
use self::tree::file_text;
use super::diagnostic::{FaultKind, PingStatus, Sidecar, SidecarFault};
use super::engine::AllowedArm;
use super::sync::RefreshedPullFiles;
use super::watch::{HeldCheck, PullHold, StoredGate, hold_pulls};
use super::{MergePlanRequest, SyncContext};

pub(super) const CLASSIFICATION_CHECK: &str = "Visual QA classification";
pub(super) const GATE_CHECK: &str = "Visual QA";
const GATE_MARKER: &str = "<!-- pair-qa-gate:v1 -->";
const ATTESTATION_MARKER: &str = "<!-- foreman-visual-attest:v1 -->";

pub(super) enum VisualQaTrigger {
    PullUpdated(Option<RefreshedPullFiles>),
    Backfill,
    RetryAttempt,
}

pub(super) struct PullPass<'a> {
    pub pr: u64,
    pub head: &'a str,
    pub trigger: VisualQaTrigger,
}

enum Pass {
    Settled,
    Deferred(i64),
    Arm { head: String },
}

impl VisualQaTrigger {
    fn is_retry(&self) -> bool {
        matches!(self, Self::RetryAttempt)
    }
}

#[derive(Clone, Copy)]
struct PullRevision<'a> {
    pr: u64,
    head: &'a str,
    base: &'a str,
    base_ref: &'a str,
}

impl PullRevision<'_> {
    fn attestation_id(self) -> String {
        format!("foreman-visual-attest:v1:{}:{}", self.pr, self.head)
    }

    async fn is_current(self, github: &GitHubGateway<'_>) -> ForemandResult<bool> {
        Ok(github
            .pull_base_ref_at_revision(self.pr, self.head, self.base)
            .await?
            .as_deref()
            == Some(self.base_ref))
    }
}

pub(super) async fn reconcile_pull_visual_qa(
    ctx: &SyncContext,
    repo: &RepoRecord,
    pass: PullPass<'_>,
) {
    let (tracker, name, pr) = (ctx.tracker(), &repo.repo, pass.pr);
    let since = tracker.next_decided_arm(name, pr);
    if let Some(head) = run_pull_pass(ctx, repo, pass, None).await {
        let arm = AllowedArm { pr, head, since };
        tracker.arm_allowed_head(name, arm).await;
    }
}

/// Runs a pass, schedules what it still owes, and returns the head that it newly allows to be armed.
async fn run_pull_pass(
    ctx: &SyncContext,
    repo: &RepoRecord,
    pass: PullPass<'_>,
    settlement: Option<&Settlement<'_>>,
) -> Option<String> {
    if repo.config_yaml.is_none()
        || ctx.core.tracker_write().is_none()
        || ctx.core.config.visual_qa.is_disabled()
    {
        return None;
    }
    let repo = &repo.repo;
    let pr = pass.pr;
    let key = WakeKey::VisualQaPass {
        repo: repo.clone(),
        pr,
    };
    match Box::pin(reconcile(ctx, repo, pass, settlement)).await {
        Ok(pass) => {
            ctx.core.wakes.recovered(&key);
            match pass {
                Pass::Settled => {}
                Pass::Deferred(at) => keep_deadline(ctx, &attempt_key(repo, pr), at),
                Pass::Arm { head } => return Some(head),
            }
        }
        Err(error) => {
            warn!(%repo, pr, %error, "could not reconcile pull request Visual QA");
            let now = ctx.core.clock.now_unix();
            ctx.core.wakes.raise_after_failure(&key, now, &error);
        }
    }
    None
}

pub(super) async fn wake_pull_visual_qa(
    ctx: Arc<SyncContext>,
    repo: String,
    pr: u64,
    trigger: VisualQaTrigger,
) -> ForemandResult<WakeRun> {
    let mut run = WakeRun::default();
    if ctx.core.config.visual_qa.is_disabled() {
        return Ok(run);
    }
    let Some(pull) = ctx.core.store.get_pull(&repo, pr).await? else {
        return Ok(run);
    };
    let retry = trigger.is_retry();
    let since = ctx.tracker().next_decided_arm(&repo, pr);
    let pass = PullPass {
        pr,
        head: &pull.head_sha,
        trigger,
    };
    match Box::pin(reconcile(&ctx, &repo, pass, None)).await? {
        Pass::Settled => {}
        Pass::Deferred(at) if retry => run.next = Some(at),
        Pass::Deferred(at) => keep_deadline(&ctx, &attempt_key(&repo, pr), at),
        Pass::Arm { head } => {
            let arm: BoxFuture<'static, ()> = Box::pin(async move {
                let arm = AllowedArm { pr, head, since };
                ctx.tracker().arm_allowed_head(&repo, arm).await;
            });
            run.follow_up = Some(arm);
        }
    }
    Ok(run)
}

fn keep_deadline(ctx: &SyncContext, key: &WakeKey, at: i64) {
    let cause = WakeCause::DeadlineStands;
    ctx.core.wakes.raise(key, Wake { at, cause });
}

fn attempt_key(repo: &str, pr: u64) -> WakeKey {
    WakeKey::VisualQaAttempt {
        repo: repo.to_owned(),
        pr,
    }
}

pub(super) async fn cancel_closed_visual_qa(ctx: &SyncContext, repo: &str, pr: u64) {
    if ctx.core.config.visual_qa.is_disabled() {
        return;
    }
    let _guard = ctx
        .visual_qa_locks
        .get((repo.to_owned(), Target::Pull(pr)))
        .lock_owned()
        .await;
    let result = async {
        if ctx
            .core
            .store
            .get_pull(repo, pr)
            .await?
            .is_some_and(|pull| !pull.state.eq_ignore_ascii_case("open"))
        {
            cancel_superseded(ctx, repo, pr, None).await?;
        }
        Ok::<(), ForemandError>(())
    }
    .await;
    if let Err(error) = result {
        warn!(repo, pr, %error, "could not cancel closed pull Visual QA");
    }
}

#[derive(Deserialize)]
struct QaPing {
    #[serde(rename = "status")]
    _status: Option<PingStatus>,
    app_identities: AppPins,
}

#[derive(Deserialize)]
struct AppPins {
    foreman_app_id: u64,
    qa_app_id: u64,
    reviewer_app_id: Option<u64>,
}

pub(super) async fn open_pull(
    ctx: &SyncContext,
    repo: &str,
    pr: u64,
    head: &str,
) -> ForemandResult<Option<PullRecord>> {
    let pull = ctx.core.store.get_pull(repo, pr).await?;
    Ok(pull.filter(|pull| {
        pull.state.eq_ignore_ascii_case("open") && pull.head_sha.eq_ignore_ascii_case(head)
    }))
}

async fn pull_is_locally_owned(
    ctx: &SyncContext,
    repo: &str,
    pull: &PullRecord,
) -> ForemandResult<bool> {
    let lanes = ctx.core.store.list_lanes_for_repo(repo).await?;
    if lanes
        .iter()
        .any(|lane| !lane.retired_without_process() && lane.pr_number == Some(pull.number))
    {
        return Ok(true);
    }
    let unbound_candidates: Vec<&str> = lanes
        .iter()
        .filter(|lane| {
            !lane.retired_without_process()
                && lane.pr_number.is_none()
                && (lane.state.is_live() || lane.state == LaneState::Exited)
                && crate::lifecycle::linked_pull(pull, lane.issue, None)
        })
        .map(|lane| lane.attempt_id.as_str())
        .collect();
    if unbound_candidates.is_empty() {
        return Ok(false);
    }
    let corroborated = ctx
        .core
        .reviewer_provenance()
        .origin_attempt_ids(repo, pull.number, &pull.head_sha)
        .await?;
    Ok(unbound_candidates
        .into_iter()
        .any(|attempt_id| corroborated.contains(attempt_id)))
}

async fn reconcile(
    ctx: &SyncContext,
    repo: &str,
    PullPass { pr, head, trigger }: PullPass<'_>,
    settlement: Option<&Settlement<'_>>,
) -> ForemandResult<Pass> {
    let Some(head) = validate_commit_sha(head).filter(|sha| !is_zero_sha(sha)) else {
        return Ok(Pass::Settled);
    };
    let _guard = ctx
        .visual_qa_locks
        .get((repo.to_owned(), Target::Pull(pr)))
        .lock_owned()
        .await;
    let store = &ctx.core.store;
    let Some(record) = store.get_repo(repo).await?.filter(|record| {
        record
            .config_yaml
            .as_deref()
            .and_then(|yaml| parse_config(yaml).ok())
            .is_some_and(|config| config.visual_qa.is_some())
    }) else {
        return Ok(Pass::Settled);
    };
    let Some(pull) = open_pull(ctx, repo, pr, &head).await? else {
        return Ok(Pass::Settled);
    };
    if ctx.core.config.visual_qa_scope == VisualQaScope::OwnedLanes
        && !pull_is_locally_owned(ctx, repo, &pull).await?
    {
        return Ok(Pass::Settled);
    }
    let github = GitHubGateway::for_repo(&ctx.core, repo)?;
    let Some(live) = github.pull_revision_at_head(pr, &head).await? else {
        return Ok(Pass::Settled);
    };
    let revision = PullRevision {
        pr,
        head: &head,
        base: &live.base_sha,
        base_ref: &live.base_ref,
    };
    let default_target = revision.base_ref == record.default_branch;
    let request = (trigger, default_target);
    let pass = reconcile_revision(ctx, &github, (&pull, revision), request, settlement).await;
    if let Err(error) = &pass
        && default_target
        && StoredGate::of(&pull) != StoredGate::Passed
        && let Some(fault) = SidecarFault::find(error)
    {
        let hold = PullHold {
            check: HeldCheck::VisualQa,
            pr,
            head: head.clone(),
            reason: fault.reason().to_owned(),
        };
        let announced = async {
            if same_head_repository(&github, pr).await? {
                hold_pulls(&ctx.core, repo, vec![hold], None).await?;
            }
            Ok::<(), ForemandError>(())
        };
        if let Err(error) = announced.await {
            warn!(repo, pr, %error, "could not announce held Visual QA");
        }
    }
    pass
}

async fn reconcile_revision(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    (pull, revision): (&PullRecord, PullRevision<'_>),
    (trigger, default_target): (VisualQaTrigger, bool),
    settlement: Option<&Settlement<'_>>,
) -> ForemandResult<Pass> {
    let (repo, pr, head) = (github.repo(), revision.pr, revision.head);
    cancel_superseded(ctx, repo, pr, default_target.then_some(revision)).await?;
    if trigger.is_retry() {
        match ctx.visual_qa_jobs.owed_attempt(repo, pr) {
            None => return Ok(Pass::Settled),
            Some(at) if ctx.core.clock.now_unix() < at => return Ok(Pass::Deferred(at)),
            Some(_) => {}
        }
    }
    if !pull.base_sha.eq_ignore_ascii_case(revision.base)
        && !refresh_cached_base(ctx, repo, revision, &pull.base_sha).await?
    {
        return Ok(Pass::Settled);
    }
    let default_config = async {
        if !default_target {
            return Ok(None);
        }
        let text = file_text(github, revision.base, ".github/foreman.yml").await?;
        Ok(text.and_then(|text| parse_config(&text).ok()))
    };
    let ((pool, pins), runs, default_config) = tokio::try_join!(
        qa_peer(ctx),
        github.all_commit_check_runs(head),
        default_config,
    )?;
    let (previous_pass, revocable_pass) =
        automatic_gate_passes(&runs, revision, pins.qa_app_id, default_target);
    reconcile_gate(
        ctx,
        github,
        revision,
        GateInputs {
            pool,
            pins,
            runs,
            previous_pass,
            revocable_pass,
            config: default_config,
            settlement,
        },
        trigger,
    )
    .await
}

impl SyncContext {
    /// Announces why pull requests wait after their last assessment, and the gates that waited for
    /// it. What cannot be stored yet is kept for the next call.
    pub(crate) async fn announce_ended_assessments(&self) {
        for (repo, ended) in self.visual_qa_jobs.take_ended() {
            let holds = ended
                .iter()
                .cloned()
                .map(|EndedHold { pr, head, reason }| PullHold {
                    check: HeldCheck::VisualQa,
                    pr,
                    head,
                    reason: reason.to_owned(),
                })
                .collect();
            let owed = self.visual_qa_jobs.owed_pulls(&repo);
            let stored = hold_pulls(&self.core, &repo, holds, Some(owed))
                .await
                .unwrap_or_else(|error| {
                    warn!(%repo, %error, "could not announce ended Visual QA assessments");
                    false
                });
            if !stored {
                self.visual_qa_jobs.announce_later(repo, ended);
            }
        }
    }
}

async fn refresh_cached_base(
    ctx: &SyncContext,
    repo: &str,
    PullRevision { pr, head, base, .. }: PullRevision<'_>,
    cached_base: &str,
) -> ForemandResult<bool> {
    let _guard = ctx.core.pr_lock(repo, pr).lock_owned().await;
    let pr = u64_to_sql(pr, "pulls.number")?;
    let repo = repo.to_owned();
    let head = head.to_owned();
    let base = base.to_owned();
    let cached_base = cached_base.to_owned();
    Ok(ctx
        .core
        .store
        .write_tx(move |tx| {
            let matched = tx.execute(
                "UPDATE pulls SET base_sha = ?4
                 WHERE repo = ?1 AND number = ?2 AND state = 'open' COLLATE NOCASE
                   AND head_sha = ?3 COLLATE NOCASE
                   AND base_sha COLLATE NOCASE IN (?4, ?5)",
                (repo, pr, head, base, cached_base),
            )?;
            Ok(matched > 0)
        })
        .await?)
}

struct GateInputs<'a> {
    pool: &'a UnixRpcPool,
    pins: AppPins,
    runs: Vec<CheckRun>,
    previous_pass: bool,
    revocable_pass: bool,
    config: Option<ForemanConfig>,
    settlement: Option<&'a Settlement<'a>>,
}

async fn reconcile_gate(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: GateInputs<'_>,
    trigger: VisualQaTrigger,
) -> ForemandResult<Pass> {
    let Some(policy) = inputs
        .config
        .as_ref()
        .and_then(|cfg| cfg.visual_qa.as_ref())
    else {
        revoke_gate(inputs.pool, github.repo(), revision, inputs.revocable_pass).await?;
        return Ok(Pass::Settled);
    };
    let digest = canonical_json_digest(&serde_json::to_value(policy)?);
    let attestation =
        current_attestation(&inputs.runs, inputs.pins.foreman_app_id, revision, &digest);
    if matches!(
        trigger,
        VisualQaTrigger::Backfill
            | VisualQaTrigger::RetryAttempt
            | VisualQaTrigger::PullUpdated(None)
    ) && inputs.previous_pass
        && attestation
            .as_ref()
            .is_some_and(|att| att["classification"] == "non-ui")
    {
        return Ok(Pass::Settled);
    }
    let retry = trigger.is_retry();
    let Some(files) = confirmed_files(ctx, github, revision, trigger).await? else {
        revoke_gate(inputs.pool, github.repo(), revision, inputs.revocable_pass).await?;
        return Ok(Pass::Settled);
    };
    let paths: Vec<_> = files.iter().flat_map(ChangedFile::paths).collect();
    let recipes = visual_recipes_for_paths(paths.iter().copied(), policy);
    let reasons = classification_reasons(&paths, policy, !recipes.is_empty());
    let classification = Classification {
        digest: &digest,
        previous: attestation.as_ref(),
        reasons,
        policy,
        files: &files,
    };
    if classification.reasons.is_empty() {
        reconcile_non_ui(github, revision, &inputs, classification).await?;
        return Ok(Pass::Settled);
    }
    if classification.reasons == ["acceptance_inputs_changed"] {
        return reconcile_acceptance(ctx, github, revision, &inputs, classification).await;
    }
    reconcile_owed(
        ctx,
        github,
        revision,
        &inputs,
        Owed {
            classification,
            recipes,
            retry,
        },
    )
    .await
}

fn current_attestation(
    runs: &[CheckRun],
    foreman_app_id: u64,
    revision: PullRevision<'_>,
    digest: &str,
) -> Option<Value> {
    latest_check(
        runs,
        (CLASSIFICATION_CHECK, &revision.attestation_id()),
        revision.head,
        foreman_app_id,
    )
    .filter(|run| run.status.as_deref() == Some("completed"))
    .and_then(|run| run.output.text.as_deref())
    .and_then(attestation_payload)
    .filter(|att| {
        att["head_sha"] == revision.head
            && att["base_sha"] == revision.base
            && att["policy_digest"] == digest
    })
}

struct Classification<'a> {
    digest: &'a str,
    previous: Option<&'a Value>,
    reasons: Vec<&'static str>,
    policy: &'a VisualQaPolicy,
    files: &'a [ChangedFile],
}

/// Checks the changed inputs once Pair review has approved them, and not before.
async fn review_acceptance(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: &GateInputs<'_>,
    classification: &Classification<'_>,
) -> ForemandResult<Option<acceptance::Outcome>> {
    if !pair_review_approved(&inputs.runs, revision.head, &inputs.pins) {
        return Ok(None);
    }
    let design = inputs.config.as_ref().and_then(|cfg| cfg.design.as_ref());
    let validation = acceptance::Validation {
        policy: classification.policy,
        seed_export: design.and_then(|design| design.seed_export.as_deref()),
        files: classification.files,
    };
    let core = (&*ctx.core, &ctx.visual_qa_jobs.defects);
    let known = (classification.digest, classification.previous);
    acceptance::evaluate(core, github, revision, validation, known)
        .await
        .map(Some)
}

async fn reconcile_acceptance(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: &GateInputs<'_>,
    classification: Classification<'_>,
) -> ForemandResult<Pass> {
    let published = publish_acceptance(ctx, github, revision, inputs, &classification).await?;
    let Some(payload) = published else {
        return Ok(Pass::Settled);
    };
    let changed = classification.previous != Some(&payload);
    let delegated = is_delegated(&payload);
    let (conclusion, reason) = if delegated {
        ("success", "delegated_acceptance_only")
    } else {
        ("action_required", "visual_classification_unknown")
    };
    if pair_review_approved(&inputs.runs, revision.head, &inputs.pins)
        && (changed || !gate_has_outcome(&inputs.runs, revision, &inputs.pins, conclusion, reason))
    {
        call_gate(inputs.pool, "qa.gate", github.repo(), revision).await?;
        if delegated {
            return Ok(Pass::Arm {
                head: revision.head.to_owned(),
            });
        }
    }
    Ok(Pass::Settled)
}

/// Publishes the classification that authority allows and returns the one left on GitHub, or `None`
/// if the pull request moved on. A delegation that ends while it is written is withdrawn from there
/// before the gate is asked for anything.
async fn publish_acceptance(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: &GateInputs<'_>,
    classification: &Classification<'_>,
) -> ForemandResult<Option<Value>> {
    let outcome = review_acceptance(ctx, github, revision, inputs, classification).await?;
    if !revision.is_current(github).await? {
        return Ok(None);
    }
    let repo = github.repo();
    let (digest, previous) = (classification.digest, classification.previous);
    let verdict =
        async || acceptance_verdict(&ctx.core, repo, revision, digest, outcome.as_ref()).await;
    let (mut payload, mut withheld) = verdict().await?;
    let keeps_pass =
        is_delegated(&payload) && previous.is_some_and(is_delegated) && !inputs.previous_pass;
    if inputs.revocable_pass && !keeps_pass {
        revoke_gate(inputs.pool, repo, revision, true).await?;
        (payload, withheld) = verdict().await?;
    }
    publish_classification(github, revision, previous, &payload).await?;
    if is_delegated(&payload)
        && let (withdrawn, reason @ Some(_)) = verdict().await?
    {
        publish_classification(github, revision, Some(&payload), &withdrawn).await?;
        let standing_pass = inputs.revocable_pass && keeps_pass;
        revoke_gate(inputs.pool, repo, revision, standing_pass).await?;
        (payload, withheld) = (withdrawn, reason);
    }
    let log = &ctx.visual_qa_jobs.rejections;
    if let Some(reason) = withheld {
        log.warn_unclassified(repo, (revision.pr, revision.head), &reason);
    } else if is_delegated(&payload) {
        log.classified(repo, revision.pr);
    }
    Ok(Some(payload))
}

fn is_delegated(payload: &Value) -> bool {
    payload.get("delegation").is_some()
}

/// Classifies an acceptance-only change by the authority that holds now, and says in detail for the
/// log why a reviewed one is not delegated.
async fn acceptance_verdict(
    core: &DaemonCore,
    repo: &str,
    revision: PullRevision<'_>,
    digest: &str,
    outcome: Option<&acceptance::Outcome>,
) -> ForemandResult<(Value, Option<String>)> {
    const CHANGED: &str = "acceptance_inputs_changed";
    let classify = |reasons: &[&str]| classification_payload(revision, digest, "unknown", reasons);
    let delegation = match outcome {
        None => return Ok((classify(&[CHANGED]), None)),
        Some(acceptance::Outcome::Withheld(withheld)) => Err(withheld.clone()),
        Some(acceptance::Outcome::Delegated(acceptance)) => acceptance
            .delegation(core, repo)
            .await?
            .map_err(acceptance::Withheld::authority),
    };
    Ok(match delegation {
        Ok(delegation) => {
            let covered = "acceptance_only: reviewed inputs covered by delegated authority";
            let mut payload = classify(&[CHANGED, covered]);
            payload["delegation"] = delegation;
            (payload, None)
        }
        Err(withheld) => (
            classify(&[CHANGED, &format!("acceptance_only: {}", withheld.reason)]),
            Some(withheld.detail),
        ),
    })
}

/// Whether arming a pull request relies on a delegated acceptance, by what was true when it was
/// asked.
pub(super) enum ArmingAuthority {
    NotNeeded,
    Missing,
    Covers(Acceptance),
}

pub(super) async fn arming_authority(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    request: &MergePlanRequest,
    config: &ForemanConfig,
) -> ForemandResult<ArmingAuthority> {
    if request.base_ref_name != request.default_branch
        || config.visual_qa.is_none()
        || !config
            .merge
            .required_checks
            .iter()
            .any(|name| name == GATE_CHECK)
    {
        return Ok(ArmingAuthority::NotNeeded);
    }
    if ctx.core.config.visual_qa.is_disabled() {
        return Ok(ArmingAuthority::Missing);
    }
    let revision = PullRevision {
        pr: request.pr,
        head: &request.head_sha,
        base: &request.base_sha,
        base_ref: &request.base_ref_name,
    };
    let (config, comparison) = tokio::join!(
        github.file_at_ref(revision.base, ".github/foreman.yml"),
        github.compare(revision.base, revision.head),
    );
    let Some(policy) = config?
        .and_then(|text| parse_config(&text).ok())
        .and_then(|cfg| cfg.visual_qa)
    else {
        return Ok(ArmingAuthority::NotNeeded);
    };
    let comparison = comparison?;
    let (Some(files), Some(paths)) = (comparison.changed_files()?, comparison.complete_files())
    else {
        return Ok(ArmingAuthority::NotNeeded);
    };
    let paths: Vec<_> = paths.iter().map(String::as_str).collect();
    let recipes = visual_recipes_for_paths(paths.iter().copied(), &policy);
    if classification_reasons(&paths, &policy, !recipes.is_empty()) != ["acceptance_inputs_changed"]
    {
        return Ok(ArmingAuthority::NotNeeded);
    }
    let ((_, pins), runs) =
        tokio::try_join!(qa_peer(ctx), github.all_commit_check_runs(revision.head))?;
    let digest = canonical_json_digest(&serde_json::to_value(&policy)?);
    let delegated = current_attestation(&runs, pins.foreman_app_id, revision, &digest)
        .is_some_and(|att| att["classification"] == "unknown" && is_delegated(&att));
    if !(delegated
        && pair_review_approved(&runs, revision.head, &pins)
        && gate_has_outcome(
            &runs,
            revision,
            &pins,
            "success",
            "delegated_acceptance_only",
        ))
    {
        return Ok(ArmingAuthority::Missing);
    }
    let validation = acceptance::Validation {
        policy: &policy,
        seed_export: None,
        files: &files,
    };
    let found = acceptance::find_acceptance(&ctx.core, github, revision, &validation).await?;
    let covered = match found {
        Ok(acceptance) => acceptance
            .delegation(&ctx.core, github.repo())
            .await?
            .map(|_| acceptance),
        Err(withheld) => Err(withheld.detail),
    };
    Ok(match covered {
        Ok(acceptance) => ArmingAuthority::Covers(acceptance),
        Err(reason) => {
            warn!(repo = github.repo(), pr = revision.pr, %reason, "delegated Visual QA pass no longer allows arming");
            ArmingAuthority::Missing
        }
    })
}

async fn reconcile_non_ui(
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: &GateInputs<'_>,
    classification: Classification<'_>,
) -> ForemandResult<()> {
    let repo = github.repo();
    if classification.previous.is_some_and(richer_attestation) {
        return revoke_gate(inputs.pool, repo, revision, inputs.revocable_pass).await;
    }
    if !classification.previous.is_some_and(|att| {
        att["classification"] == "non-ui" && att["reason"] == "no_ui_paths_touched"
    }) {
        let payload = classification_payload(
            revision,
            classification.digest,
            "non-ui",
            &classification.reasons,
        );
        publish_classification(github, revision, classification.previous, &payload).await?;
    }
    call_gate(inputs.pool, "qa.gate", repo, revision).await
}

struct Owed<'a> {
    classification: Classification<'a>,
    recipes: BTreeSet<String>,
    retry: bool,
}

async fn reconcile_owed(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    inputs: &GateInputs<'_>,
    owed: Owed<'_>,
) -> ForemandResult<Pass> {
    let repo = github.repo();
    let digest = owed.classification.digest;
    let review_approved = pair_review_approved(&inputs.runs, revision.head, &inputs.pins);
    let availability = ctx.visual_qa_jobs.availability(repo, revision, digest);
    let pass = || match availability {
        Availability::Deferred(at) => Pass::Deferred(at),
        _ => Pass::Settled,
    };
    let superseded = owed.retry && availability == Availability::Ready;
    let classified = owed.classification.previous.is_some_and(current_ui);
    let gate_waits = classified
        && !superseded
        && availability != Availability::Active
        && gate_waits_for_review(
            &inputs.runs,
            revision,
            &inputs.pins,
            availability == Availability::Completed,
        );
    let assesses = review_approved
        && availability.can_start()
        && (!gate_waits || availability == Availability::RetryDue);
    let evidence = if superseded || (classified && !assesses) {
        None
    } else {
        let evidence = owed_evidence(ctx, github, revision, &owed, inputs.settlement).await?;
        let Some(evidence) = evidence else {
            return Ok(Pass::Settled);
        };
        Some(evidence)
    };
    revoke_gate(inputs.pool, repo, revision, inputs.revocable_pass).await?;
    if gate_waits {
        call_gate(inputs.pool, "qa.gate", repo, revision).await?;
    }
    let Some(evidence) = evidence else {
        return Ok(pass());
    };
    let Classification {
        digest,
        previous,
        reasons,
        ..
    } = owed.classification;
    let ui = !evidence.screens.rows.is_empty();
    let mut payload = evidence_payload(revision, digest, &reasons, &evidence)?;
    if let Some(att) = previous.filter(|att| richer_attestation(att)) {
        if !ui || is_delegated(att) {
            return Ok(pass());
        }
        if att["obligations"] == payload["obligations"] {
            payload = att.clone();
        }
    }
    if !revision.is_current(github).await? {
        return Ok(Pass::Settled);
    }
    publish_classification(github, revision, previous, &payload).await?;
    if !ui || !review_approved {
        return Ok(pass());
    }
    let deferred = ctx.visual_qa_jobs.pull(
        ctx,
        inputs.pool,
        repo,
        Assessment {
            revision,
            policy: digest,
            screens: evidence.screens.clone(),
        },
    );
    Ok(deferred.map_or(Pass::Settled, Pass::Deferred))
}

fn evidence_payload(
    revision: PullRevision<'_>,
    digest: &str,
    reasons: &[&str],
    evidence: &Evidence,
) -> ForemandResult<Value> {
    let screens = &evidence.screens.rows;
    let classification = if screens.is_empty() { "unknown" } else { "ui" };
    let codes = evidence.rejection_codes();
    let reasons: Vec<_> = reasons.iter().copied().chain(codes).collect();
    let mut payload = classification_payload(revision, digest, classification, &reasons);
    let obligations: Vec<_> = screens
        .iter()
        .map(|screen| screen.obligation(revision.head))
        .collect();
    payload["obligations"] = serde_json::to_value(obligations)?;
    evidence.add_uncertified(&mut payload)?;
    Ok(payload)
}

/// Loads what an assessment needs, or returns `None` if the pull request moved on.
async fn owed_evidence(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    owed: &Owed<'_>,
    settlement: Option<&Settlement<'_>>,
) -> ForemandResult<Option<Arc<Evidence>>> {
    let repo = github.repo();
    let log = &ctx.visual_qa_jobs.rejections;
    let subject = (revision.pr, revision.head);
    let withheld = |code: &'static str| {
        log.warn_unclassified(repo, subject, code);
        Ok(Some(Arc::new(Evidence::rejected(Rejection::new(
            "", code, "",
        )))))
    };
    if owed.classification.reasons != ["ui_paths_touched"] {
        return withheld("mixed_acceptance_inputs");
    }
    if !same_head_repository(github, revision.pr).await? {
        return withheld(acceptance::UNVERIFIED_HEAD);
    }
    if let Some(settlement) = settlement {
        settlement.settle().await;
    }
    let Some(pull) = open_pull(ctx, repo, revision.pr, revision.head).await? else {
        return Ok(None);
    };
    let key = EvidenceKey {
        repo: repo.to_owned(),
        base: revision.base.to_owned(),
        policy_digest: owed.classification.digest.to_owned(),
        recipes: owed.recipes.clone(),
        issues: pull.closing_issues.into_iter().collect(),
    };
    let evidence = ctx
        .visual_qa_jobs
        .evidence
        .get_or_load(
            github,
            owed.classification.policy,
            key,
            (log, ctx.core.clock.now_unix()),
        )
        .await?;
    if evidence.rejections.is_empty() {
        log.classified(repo, revision.pr);
    } else {
        let codes: Vec<_> = evidence.rejection_codes().into_iter().collect();
        log.warn_unclassified(repo, subject, &codes.join(", "));
    }
    Ok(Some(evidence))
}

/// Names what would keep Visual QA from assessing a pull request that owes `recipes` for `issue`,
/// by the rules that classification applies to the evidence at `base`. It runs no recipe.
pub(crate) async fn preview_screens(
    core: &DaemonCore,
    (repo, issue): (&str, u64),
    base: &str,
    policy: &VisualQaPolicy,
    recipes: BTreeSet<String>,
) -> ForemandResult<Vec<String>> {
    let github = GitHubGateway::for_repo(core, repo)?;
    let key = EvidenceKey {
        repo: github.repo().to_owned(),
        base: base.to_owned(),
        policy_digest: String::new(),
        recipes,
        issues: BTreeSet::from([issue]),
    };
    let repo = github.repo();
    let evidence = pull_evidence(&github, policy, &key, Report { repo, log: None }).await?;
    let named = evidence.rejections.into_iter().map(|rejection| {
        let subject = if rejection.path.is_empty() {
            rejection.recipe
        } else {
            rejection.path
        };
        format!("{subject}: {}", rejection.code)
    });
    Ok(named.collect())
}

async fn same_head_repository(github: &GitHubGateway<'_>, pr: u64) -> ForemandResult<bool> {
    const QUERY: &str = "query VisualQaHeadRepository($owner: String!, $repo: String!, $pr: Int!) { repository(owner: $owner, name: $repo) { pullRequest(number: $pr) { headRepository { nameWithOwner } } } }";
    let data = github.repo_query(QUERY, json!({"pr": pr})).await?;
    let incomplete = || incomplete_answer("pull request head repository");
    let head = data
        .pointer("/repository/pullRequest/headRepository")
        .ok_or_else(incomplete)?;
    if head.is_null() {
        return Ok(false);
    }
    let name = head["nameWithOwner"].as_str().ok_or_else(incomplete)?;
    Ok(name.eq_ignore_ascii_case(github.repo()))
}

fn current_ui(payload: &Value) -> bool {
    payload["version"] == 1
        && payload["classification"] == "ui"
        && payload["obligations"]
            .as_array()
            .is_some_and(|items| !items.is_empty())
}

fn richer_attestation(payload: &Value) -> bool {
    payload["classification"] == "ui" || is_delegated(payload)
}

fn classification_payload(
    PullRevision { head, base, .. }: PullRevision<'_>,
    digest: &str,
    classification: &str,
    reasons: &[&str],
) -> Value {
    let non_ui = classification == "non-ui";
    json!({
        "version": 1, "classification": classification,
        "reason": non_ui.then_some("no_ui_paths_touched"),
        "head_sha": head, "base_sha": base, "policy_digest": digest,
        "obligations": [], "reasons": reasons,
    })
}

async fn publish_classification(
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    previous: Option<&Value>,
    payload: &Value,
) -> ForemandResult<()> {
    if previous == Some(payload) {
        return Ok(());
    }
    let (conclusion, summary) = match payload["classification"].as_str() {
        Some("non-ui") => ("success", "No UI paths touched".to_owned()),
        Some("ui") => ("success", "Visual QA assessment required".to_owned()),
        _ => (
            "neutral",
            payload["reasons"]
                .as_array()
                .into_iter()
                .flatten()
                .filter_map(Value::as_str)
                .collect::<Vec<_>>()
                .join(", "),
        ),
    };
    let text = format!("{ATTESTATION_MARKER}\n{payload}");
    github
        .create_check_run(json!({
            "name": CLASSIFICATION_CHECK, "head_sha": revision.head, "external_id": revision.attestation_id(),
            "status": "completed", "conclusion": conclusion,
            "output": {
                "title": CLASSIFICATION_CHECK,
                "summary": summary,
                "text": text,
            },
        }))
        .await?;
    Ok(())
}

fn gate_waits_for_review(
    runs: &[CheckRun],
    revision: PullRevision<'_>,
    pins: &AppPins,
    completed_assessment: bool,
) -> bool {
    let head = revision.head;
    let external_id = format!("pair-qa-gate:v1:{}:{head}", revision.pr);
    let waiting =
        latest_check(runs, (GATE_CHECK, &external_id), head, pins.qa_app_id).is_some_and(|run| {
            (completed_assessment && run.status.as_deref() == Some("in_progress"))
                || (run.conclusion.as_deref() != Some("success")
                    && gate_payload(run).is_some_and(|payload| {
                        payload["reasons"].as_array().is_some_and(|reasons| {
                            reasons.iter().any(|reason| {
                                matches!(
                                    reason.as_str(),
                                    Some("pair_review_not_approved" | "pair_review_in_progress")
                                )
                            })
                        })
                    }))
        });
    waiting && pair_review_approved(runs, head, pins)
}

fn pair_review_approved(runs: &[CheckRun], head: &str, pins: &AppPins) -> bool {
    let at_head: Vec<_> = runs
        .iter()
        .filter(|run| run.head_sha.as_deref() == Some(head))
        .filter_map(live_check_run)
        .collect();
    snapshot_builder::pair_review_approved(&at_head, pins.reviewer_app_id)
}

async fn confirmed_files(
    ctx: &SyncContext,
    github: &GitHubGateway<'_>,
    revision: PullRevision<'_>,
    trigger: VisualQaTrigger,
) -> ForemandResult<Option<Vec<ChangedFile>>> {
    let PullRevision { pr, head, base, .. } = revision;
    let listing = async {
        match (trigger, &ctx.delta_syncer) {
            (VisualQaTrigger::PullUpdated(Some(files)), _)
                if files.base_sha.eq_ignore_ascii_case(base) =>
            {
                Ok(Some(files))
            }
            (_, Some(syncer)) => {
                syncer
                    .refresh_pull_files(&ctx.core, github.repo(), pr, head)
                    .await
            }
            (_, None) => Ok(None),
        }
    };
    let (comparison, files) = tokio::join!(github.compare(base, head), listing);
    let Some(pinned) = comparison?.changed_files()? else {
        return Ok(None);
    };
    let Some(mut files) = files?.filter(|files| files.base_sha.eq_ignore_ascii_case(base)) else {
        return Ok(None);
    };
    files.files.sort_unstable();
    files.files.dedup();
    if !revision.is_current(github).await? {
        return Ok(None);
    }
    let confirmed = pinned
        .iter()
        .flat_map(ChangedFile::paths)
        .collect::<BTreeSet<_>>()
        .into_iter()
        .eq(files.files.iter().map(String::as_str));
    Ok(confirmed.then_some(pinned))
}

/// GitHub answered without the part that was asked for, which says nothing about what exists.
fn incomplete_answer(missing: &str) -> ForemandError {
    let detail = format!("incomplete answer from GitHub: {missing}");
    GitHubError::Json(serde::de::Error::custom(detail)).into()
}

fn latest_check<'a>(
    runs: &'a [CheckRun],
    (name, external_id): (&str, &str),
    head: &str,
    app_id: u64,
) -> Option<&'a CheckRun> {
    runs.iter()
        .filter(|run| {
            run.name.as_deref() == Some(name)
                && run.external_id.as_deref() == Some(external_id)
                && run.head_sha.as_deref() == Some(head)
                && run.app.as_ref().is_some_and(|app| app.id == Some(app_id))
        })
        .max_by_key(|run| run.id)
}

fn marked_payload(text: &str, marker: &str) -> Option<Value> {
    let mut lines = text.lines();
    lines.find(|line| *line == marker)?;
    serde_json::from_str(lines.next()?).ok()
}

fn gate_payload(run: &CheckRun) -> Option<Value> {
    marked_payload(run.output.text.as_deref()?, GATE_MARKER)
}

fn gate_outcome(run: &CheckRun, conclusion: &str, reason: &str) -> bool {
    run.status.as_deref() == Some("completed")
        && run.conclusion.as_deref() == Some(conclusion)
        && gate_payload(run).is_some_and(|payload| payload["reasons"] == json!([reason]))
}

fn gate_has_outcome(
    runs: &[CheckRun],
    revision: PullRevision<'_>,
    pins: &AppPins,
    conclusion: &str,
    reason: &str,
) -> bool {
    let id = format!("pair-qa-gate:v1:{}:{}", revision.pr, revision.head);
    latest_check(runs, (GATE_CHECK, &id), revision.head, pins.qa_app_id)
        .is_some_and(|run| gate_outcome(run, conclusion, reason))
}

fn gate_run_pr(run: &CheckRun, head: &str, qa_app_id: u64) -> Option<u64> {
    if run.name.as_deref() != Some(GATE_CHECK)
        || !run.head_sha.as_deref()?.eq_ignore_ascii_case(head)
        || run.app.as_ref()?.id != Some(qa_app_id)
    {
        return None;
    }
    let (number, bound_head) = run
        .external_id
        .as_deref()?
        .strip_prefix("pair-qa-gate:v1:")?
        .split_once(':')?;
    number.parse().ok().filter(|pr: &u64| {
        *pr > 0 && pr.to_string() == number && bound_head.eq_ignore_ascii_case(head)
    })
}

fn automatic_gate_passes(
    runs: &[CheckRun],
    PullRevision { pr, head, .. }: PullRevision<'_>,
    qa_app_id: u64,
    default_target: bool,
) -> (bool, bool) {
    let mut latest = BTreeMap::new();
    for run in runs {
        if let Some(gate_pr) = gate_run_pr(run, head, qa_app_id)
            && (default_target || gate_pr == pr)
        {
            let current = latest.entry(gate_pr).or_insert(run);
            if run.id > current.id {
                *current = run;
            }
        }
    }
    let previous_pass = latest
        .get(&pr)
        .is_some_and(|run| gate_outcome(run, "success", "non_ui_classification"));
    (
        previous_pass,
        latest.into_values().any(|run| {
            gate_outcome(run, "success", "non_ui_classification")
                || gate_outcome(run, "success", "delegated_acceptance_only")
        }),
    )
}

async fn revoke_gate(
    pool: &UnixRpcPool,
    repo: &str,
    revision: PullRevision<'_>,
    previous_pass: bool,
) -> ForemandResult<()> {
    if previous_pass {
        call_gate(pool, "qa.revoke_non_ui_gate", repo, revision).await?;
    }
    Ok(())
}

fn classification_reasons(
    files: &[&str],
    policy: &VisualQaPolicy,
    touches_ui: bool,
) -> Vec<&'static str> {
    let mut reasons = Vec::new();
    if touches_ui {
        reasons.push("ui_paths_touched");
    }
    let is_acceptance_input = visual_acceptance_matcher(policy);
    if files.iter().any(|file| is_acceptance_input(file)) {
        reasons.push("acceptance_inputs_changed");
    }
    reasons
}

fn attestation_payload(text: &str) -> Option<Value> {
    marked_payload(text, ATTESTATION_MARKER)
}

async fn qa_peer(ctx: &SyncContext) -> ForemandResult<(&UnixRpcPool, AppPins)> {
    let pool = qa_gate_pool(ctx).await?;
    let unknown = |cause: &str| SidecarFault::new(Sidecar::Qa, FaultKind::UnknownAnswer, cause);
    let ping: QaPing =
        pool.call_typed("qa.ping", json!({}))
            .await
            .map_err(|error| match qa_error(error) {
                ForemandError::Plan(refusal) => unknown(&refusal).into(),
                error => error,
            })?;
    let pins = ping.app_identities;
    if pins.foreman_app_id == 0 || pins.qa_app_id == 0 || pins.foreman_app_id == pins.qa_app_id {
        return Err(unknown("invalid Visual QA App identities").into());
    }
    Ok((pool, pins))
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum GateConclusion {
    Success,
    Failure,
    InProgress,
    ActionRequired,
}

#[derive(Deserialize)]
struct GateAnswer {
    #[serde(rename = "evaluation")]
    _evaluation: GateEvaluation,
}

#[derive(Deserialize)]
struct GateEvaluation {
    #[serde(rename = "conclusion")]
    _conclusion: GateConclusion,
}

/// Whether `foremand` knows the answer, which for a revocation names the check it changed, if any.
fn known_gate_answer(op: &str, answer: &Value) -> bool {
    if op == "qa.gate" {
        GateAnswer::deserialize(answer).is_ok()
    } else {
        let id = answer.get("gate_check_run_id");
        id.is_some_and(|id| id.is_null() || id.is_u64())
    }
}

async fn call_gate(
    pool: &UnixRpcPool,
    op: &str,
    repo: &str,
    PullRevision { pr, head, base, .. }: PullRevision<'_>,
) -> ForemandResult<()> {
    let answer = pool
        .call(
            op,
            json!({"repo": repo, "pr": pr, "head_sha": head, "base_sha": base}),
        )
        .await
        .map_err(qa_error)?;
    if known_gate_answer(op, &answer) {
        return Ok(());
    }
    let cause = format!("unexpected {op} answer");
    Err(SidecarFault::new(Sidecar::Qa, FaultKind::UnknownAnswer, cause).into())
}

/// Keeps the time a refused call may be retried at, such as when GitHub's quota resets.
fn qa_error(error: IpcError) -> ForemandError {
    let message = error.to_string();
    if let Some(fault) = SidecarFault::of_call(Sidecar::Qa, &error) {
        return fault.into();
    }
    match error {
        IpcError::Remote {
            retry_at: Some(at), ..
        } => ForemandError::ConcurrencyLimit {
            message,
            retry_at: Some(at),
        },
        _ => ForemandError::Plan(message),
    }
}

async fn qa_gate_pool(ctx: &SyncContext) -> ForemandResult<&UnixRpcPool> {
    ctx.qa_gate_pool
        .get_or_try_init(|| async {
            let path = &ctx.core.sidecar_endpoints().qa_founder;
            let uid = resolve_sidecar_expected_peer_uid(path, SocketEndpoint::QaFounder, None)
                .map_err(|error| SidecarFault::new(Sidecar::Qa, FaultKind::Unreachable, error))?;
            Ok(UnixRpcPool::new(
                path.clone(),
                UnixRpcPoolConfig {
                    max_idle: 2,
                    max_write_frame_bytes: MAX_ARTIFACT_FRAME_BYTES,
                    timeout: Duration::from_secs(15),
                    expected_peer_uid: Some(uid),
                    ..UnixRpcPoolConfig::default()
                },
            ))
        })
        .await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn gate_run(id: u64, external_id: &str, text: &str) -> CheckRun {
        serde_json::from_value(json!({
            "id": id, "name": GATE_CHECK, "head_sha": "a".repeat(40),
            "status": "completed", "conclusion": "success", "app": {"id": 3001},
            "external_id": external_id, "output": {"text": text},
        }))
        .unwrap()
    }

    #[test]
    fn payloads_are_read_only_from_the_line_after_a_whole_line_marker() {
        for (template, readable) in [
            ("MARKER\n{\"reasons\":[]}", true),
            ("MARKER\r\n{\"reasons\":[]}\r\n", true),
            ("Summary\r\nMARKER\r\n{\"reasons\":[]}\r\nend", true),
            ("Quoted MARKER\n{}\nMARKER\n{\"reasons\":[]}", true),
            ("Quoted MARKER\n{\"reasons\":[]}", false),
            (" MARKER\n{\"reasons\":[]}", false),
            ("MARKER {\"reasons\":[]}", false),
            ("MARKER\n\n{\"reasons\":[]}", false),
            ("MARKER\n{\"reasons\":", false),
            ("MARKER\n", false),
            ("MARKER", false),
            ("", false),
        ] {
            let expected = readable.then(|| json!({"reasons": []}));
            let gate = template.replace("MARKER", "<!-- pair-qa-gate:v1 -->");
            assert_eq!(gate_payload(&gate_run(1, "", &gate)), expected, "{gate:?}");
            let attestation = template.replace("MARKER", "<!-- foreman-visual-attest:v1 -->");
            assert_eq!(
                attestation_payload(&attestation),
                expected,
                "{attestation:?}"
            );
        }
    }

    #[test]
    fn a_review_at_the_head_counts_only_if_every_latest_run_passed() {
        let head = "a".repeat(40);
        let other = "b".repeat(40);
        let pins = AppPins {
            foreman_app_id: 1,
            qa_app_id: 2,
            reviewer_app_id: Some(3),
        };
        let app = json!({"id": 3, "slug": "pair"});
        let zero = json!({"id": 0, "slug": "pair"});
        let no_id = json!({"slug": "pair"});
        let named = json!({"name": "pair"});
        let unknown = Value::Null;
        for (runs, approved) in [
            (vec![(None, &head, "success", &app)], true),
            (
                vec![
                    (None, &head, "failure", &app),
                    (None, &head, "success", &app),
                ],
                false,
            ),
            (
                vec![
                    (Some(1), &head, "failure", &app),
                    (Some(2), &head, "success", &app),
                ],
                true,
            ),
            (
                vec![
                    (Some(1), &head, "success", &app),
                    (Some(2), &other, "failure", &app),
                ],
                true,
            ),
            (vec![(Some(1), &other, "success", &app)], false),
            (
                vec![
                    (Some(1), &head, "success", &app),
                    (Some(2), &head, "success", &zero),
                ],
                false,
            ),
            (
                vec![
                    (Some(1), &head, "success", &app),
                    (Some(2), &head, "success", &no_id),
                ],
                false,
            ),
            (
                vec![
                    (Some(1), &head, "success", &app),
                    (Some(2), &head, "failure", &named),
                ],
                false,
            ),
            (
                vec![
                    (Some(1), &head, "success", &app),
                    (Some(2), &head, "failure", &unknown),
                ],
                true,
            ),
        ] {
            let checks: Vec<CheckRun> = runs
                .iter()
                .map(|(id, sha, conclusion, app)| {
                    serde_json::from_value(json!({
                        "id": id, "name": "Pair review", "head_sha": sha,
                        "status": "completed", "conclusion": conclusion, "app": app,
                    }))
                    .unwrap()
                })
                .collect();
            assert_eq!(
                pair_review_approved(&checks, &head, &pins),
                approved,
                "{runs:?}"
            );
        }
    }

    #[test]
    fn automatic_passes_need_a_well_formed_id_bound_to_the_head() {
        let head = "a".repeat(40);
        let upper = "A".repeat(40);
        let other = "b".repeat(40);
        let pass = "<!-- pair-qa-gate:v1 -->\n{\"reasons\":[\"non_ui_classification\"]}";
        let unknown = "<!-- pair-qa-gate:v1 -->\n{\"reasons\":[\"visual_classification_unknown\"]}";
        let passes = |runs: &[CheckRun], default_target| {
            let revision = PullRevision {
                pr: 7,
                head: &head,
                base: &other,
                base_ref: "main",
            };
            automatic_gate_passes(runs, revision, 3001, default_target)
        };
        for (id, on_default, elsewhere) in [
            (
                format!("pair-qa-gate:v1:7:{head}"),
                (true, true),
                (true, true),
            ),
            (
                format!("pair-qa-gate:v1:7:{upper}"),
                (true, true),
                (true, true),
            ),
            (
                format!("pair-qa-gate:v1:8:{head}"),
                (false, true),
                (false, false),
            ),
        ] {
            let runs = [gate_run(1, &id, pass)];
            assert_eq!(passes(&runs, true), on_default, "{id}");
            assert_eq!(passes(&runs, false), elsewhere, "{id}");
        }
        for id in [
            format!("pair-qa-gate:v1:7:{other}"),
            format!("pair-qa-gate:v1:7:{head}:1"),
            format!("pair-qa-gate:v1:0:{head}"),
            format!("pair-qa-gate:v1:07:{head}"),
            format!("pair-qa-gate:v1:+7:{head}"),
            format!("pair-qa-gate:v1:-7:{head}"),
            format!("pair-qa-gate:v1: 7:{head}"),
            format!("pair-qa-gate:v1::{head}"),
            format!("pair-qa-gate:v1:18446744073709551616:{head}"),
            format!("pair-qa-gate:v2:7:{head}"),
            format!("x-pair-qa-gate:v1:7:{head}"),
            "pair-qa-gate:v1:7".to_owned(),
            String::new(),
        ] {
            let runs = [gate_run(1, &id, pass)];
            assert_eq!(passes(&runs, true), (false, false), "{id}");
            assert_eq!(passes(&runs, false), (false, false), "{id}");
        }
        let replaced = [
            gate_run(2, &format!("pair-qa-gate:v1:7:{upper}"), unknown),
            gate_run(1, &format!("pair-qa-gate:v1:7:{head}"), pass),
        ];
        assert_eq!(passes(&replaced, true), (false, false));
    }
}
