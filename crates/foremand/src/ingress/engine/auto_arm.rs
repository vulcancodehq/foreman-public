use foreman_contract::body::{
    AbsentSection, ForemanBlockRead, list_items, outside_fences, read_foreman_block, section,
};
use foreman_contract::config::{ForemanConfig, MergeMethod, parse_config};
use foreman_contract::evidence::EvidenceRepeat;
use foreman_protocol::{LaneState, MergeableLocal, NoticeKind};
use foreman_runtime::BoxFuture;
use foreman_store::{IssueRecord, LaneRecord, NoticeRecord, PullRecord, RepoRecord};
use tracing::{debug, info};

use super::TrackerStateEngine;
use super::verification::verification_blocks_parking;
use crate::core::{DaemonCore, LoadedRepoState};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{DisarmState, GitHubGateway, LivePull};
use crate::ingress::visual_qa::{Acceptance, ArmingAuthority, arming_authority};
use crate::ingress::{MergePlanIssue, MergePlanRequest, is_zero_sha, sync_sha};
use crate::measure::{declaration_identity, spec_digest};
use crate::snapshot_builder::PAIR_REVIEW_CHECK;
use crate::tracker_body::branch_issue;
use crate::tracker_ops::{
    ArmingGates, ArmingMode, AutoMerge, AutoMergeFailure, apply_live_pull, approved_at_head,
    change_auto_merge_while, record_live_armed,
};

pub(super) enum ArmOutcome {
    /// The lane is parked, and that commit settled the arm owed for the pull request.
    Parked,
    NotNeeded,
    Refused(ForemandError),
}

struct ApprovalPlan {
    lane: LaneRecord,
    method: MergeMethod,
    required_checks: Vec<String>,
    pull: PullRecord,
    read_at: i64,
    request: MergePlanRequest,
    acceptance: Option<Acceptance>,
}

impl TrackerStateEngine<'_> {
    pub(super) async fn auto_arm_and_park_for_pr(
        &self,
        name: &str,
        pr: u64,
        expected_head: &str,
    ) -> ForemandResult<ArmOutcome> {
        let core = &self.ctx.core;
        if core.tracker_write().is_none() || core.config.disable_auto_merge {
            return Ok(ArmOutcome::NotNeeded);
        }
        let github = GitHubGateway::for_repo(core, name)?;
        let lock = core.pr_lock(name, pr);
        let guard = lock.lock().await;
        let Some(ApprovalPlan {
            lane,
            method,
            required_checks,
            mut pull,
            read_at,
            request,
            acceptance,
        }) = Box::pin(self.approval_plan(&github, name, pr, expected_head)).await?
        else {
            return Ok(ArmOutcome::NotNeeded);
        };
        let base_ref_name = request.base_ref_name.clone();
        let decision = self.ctx.merge_planner.evaluate(request).await?;
        if !decision.authorizes(name, pr, expected_head) {
            info!(repo = name, pr, reasons = ?decision.reasons, "merge plan did not authorize post-approval arming");
            return Ok(ArmOutcome::NotNeeded);
        }
        let mut armed = None;
        let parked = self
            .ctx
            .lifecycle
            .park_lane_armed_auto(&lane, pr, async || {
                let arming = Arming {
                    read_at,
                    base_ref_name: &base_ref_name,
                    method,
                    required_checks: &required_checks,
                    acceptance: acceptance.as_ref(),
                };
                let result = arm_or_confirm(core, &mut pull, arming).await?;
                armed = Some(result.is_ok());
                result
            })
            .await;
        drop(guard);
        let stop = match parked {
            Err(refusal) if armed == Some(false) => return Ok(ArmOutcome::Refused(refusal)),
            parked => parked?,
        };
        if let Some(process) = stop {
            self.ctx
                .lifecycle
                .stop_auto_parked_generation(&lane, process)
                .await;
        }
        Ok(match armed {
            Some(_) => ArmOutcome::Parked,
            None => ArmOutcome::NotNeeded,
        })
    }

    async fn approval_plan(
        &self,
        github: &GitHubGateway<'_>,
        name: &str,
        pr: u64,
        expected_head: &str,
    ) -> ForemandResult<Option<ApprovalPlan>> {
        let core = &self.ctx.core;
        let Some(repo) = core.store.get_repo(name).await? else {
            return Ok(None);
        };
        let Some(config_yaml) = repo.config_yaml.as_deref() else {
            return Ok(None);
        };
        let Some(cfg) = approval_config(config_yaml)? else {
            return Ok(None);
        };
        let state = core.load_repo_state(&repo, false).await?;
        let Some(mut pull) = approval_candidate(&state, pr, expected_head)
            .filter(|pull| !blocks_parking(core, pull, &cfg))
            .cloned()
        else {
            return Ok(None);
        };
        require_catalog_for_arming(&repo, &state)?;

        let Some((live, disarm)) = refresh_approval_pull(core, github, &mut pull).await? else {
            return Ok(None);
        };
        let gates = ArmingGates::new(&repo, &state, Some(&cfg));
        let plan = match gates
            .authorize(
                core,
                &pull,
                live.body.as_deref(),
                ArmingMode::AfterReview(&disarm),
            )
            .await?
        {
            Ok(plan) => plan,
            Err(gate) => {
                info!(
                    repo = name,
                    pr,
                    reason = gate.reason,
                    "post-approval arming skipped"
                );
                if gate.uncorroborated {
                    record_uncorroborated_notice(core, name, pr, gate.issue, &gate.reason).await?;
                }
                return Ok(None);
            }
        };
        let issues = plan
            .closing
            .iter()
            .filter_map(|&number| merge_plan_issue(number, gates.issue(number)))
            .collect();
        let request = MergePlanRequest {
            repo: repo.repo.clone(),
            pr: pull.number,
            head_sha: merge_plan_sha(&pull.head_sha, "merge plan head")?,
            base_sha: merge_plan_sha(&pull.base_sha, "merge plan base")?,
            base_ref_name: live
                .base_ref_name
                .or_else(|| self.base_ref(&repo.repo, pull.number))
                .unwrap_or_else(|| repo.default_branch.clone()),
            default_branch: repo.default_branch.clone(),
            declaration_identity: declaration_identity(config_yaml),
            issues,
            evidence_repeat: EvidenceRepeat::from_config(&cfg),
        };
        let acceptance = match arming_authority(self.ctx, github, &request, &cfg).await? {
            ArmingAuthority::NotNeeded => None,
            ArmingAuthority::Missing => return Ok(None),
            ArmingAuthority::Covers(acceptance) => Some(acceptance),
        };
        Ok(Some(ApprovalPlan {
            lane: plan.lane.clone(),
            method: plan.method,
            required_checks: plan.required_checks,
            pull,
            read_at: live.updated_at,
            request,
            acceptance,
        }))
    }
}

fn approval_config(config_yaml: &str) -> ForemandResult<Option<ForemanConfig>> {
    let cfg = parse_config(config_yaml).map_err(|error| ForemandError::Plan(error.to_string()))?;
    Ok(cfg.merge.auto.then_some(cfg))
}

fn require_catalog_for_arming(repo: &RepoRecord, state: &LoadedRepoState) -> ForemandResult<()> {
    if state
        .repo_catalog
        .as_ref()
        .is_some_and(|catalog| catalog.usable_for(&repo.default_branch))
    {
        return Ok(());
    }
    Err(ForemandError::Plan(format!(
        "repo-catalog-unavailable: repository catalog metadata for {} on {} is unavailable or incomplete",
        repo.repo, repo.default_branch
    )))
}

async fn record_uncorroborated_notice(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    issue: Option<u64>,
    reason: &str,
) -> ForemandResult<()> {
    let now = core.clock.now_unix();
    core.persist_notice_if_absent(NoticeRecord {
        notice_id: format!("uncorroborated-pr:{repo}#{pr}"),
        repo: repo.to_owned(),
        kind: NoticeKind::ActionRequired,
        message: format!(
            "Skipped auto-arming PR #{pr} because it is not corroborated by a local foreman-reviewerd job: {reason}"
        ),
        issue,
        pr: Some(pr),
        acknowledged: false,
        created_at: now,
        updated_at: now,
    })
    .await?;
    Ok(())
}

async fn refresh_approval_pull(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    pull: &mut PullRecord,
) -> ForemandResult<Option<(LivePull, DisarmState)>> {
    let (live, disarm) = github.arming_pull(pull.number).await?;
    if live.state == "open" && live.auto_merge {
        let mut armed = pull.clone();
        apply_live_pull(&mut armed, &live);
        record_live_armed(core, &armed, live.updated_at, None).await?;
    }
    if !is_current_open_pull(&live, &pull.head_sha) || !live.closing_issues_complete {
        debug!(
            repo = pull.repo,
            pr = pull.number,
            "post-approval arming skipped for stale, closed, or incompletely read PR"
        );
        return Ok(None);
    }
    core.confirm_head(pull, &live.head_sha, live.updated_at);
    apply_live_pull(pull, &live);
    Ok(Some((live, disarm)))
}

fn blocks_parking(core: &DaemonCore, pull: &PullRecord, cfg: &ForemanConfig) -> bool {
    let required = &cfg.merge.required_checks;
    let reviewer = core.reviewer_app_id();
    let needs_review =
        required.is_empty() || required.iter().any(|check| check == PAIR_REVIEW_CHECK);
    (needs_review && !approved_at_head(pull, reviewer))
        || verification_blocks_parking(pull, required, reviewer)
}

fn approval_candidate<'a>(
    state: &'a LoadedRepoState,
    pr: u64,
    head: &str,
) -> Option<&'a PullRecord> {
    let pull = state.pulls.iter().find(|pull| {
        pull.number == pr && pull.state == "open" && pull.head_sha.eq_ignore_ascii_case(head)
    })?;
    let branch = pull
        .closing_issues
        .is_empty()
        .then(|| branch_issue(&pull.branch))
        .flatten();
    state
        .lanes
        .iter()
        .any(|lane| {
            matches!(lane.state, LaneState::Running | LaneState::Resuming)
                && lane.pr_number.is_none_or(|number| number == pr)
                && (lane.pr_number == Some(pr)
                    || pull.closing_issues.contains(&lane.issue)
                    || branch == Some(lane.issue))
        })
        .then_some(pull)
}

fn is_current_open_pull(live: &LivePull, head: &str) -> bool {
    live.state == "open" && live.head_sha.eq_ignore_ascii_case(head)
}

fn merge_plan_sha(sha: &str, field: &'static str) -> ForemandResult<String> {
    let sha = sync_sha(sha, field)?;
    if is_zero_sha(&sha) {
        return Err(ForemandError::Plan(format!("missing {field} SHA")));
    }
    Ok(sha)
}

fn merge_plan_issue(number: u64, issue: Option<&IssueRecord>) -> Option<MergePlanIssue> {
    let body = issue.map_or("", |issue| issue.body.as_str());
    let has_bullet = section(body, "Choices made").is_some_and(|choices| {
        list_items(&outside_fences(&choices.content))
            .iter()
            .any(|item| {
                item.trim_start()
                    .split_once(char::is_whitespace)
                    .is_some_and(|(_, text)| {
                        text.trim_start()
                            .starts_with("Evidence plan (performance):")
                    })
            })
    });
    let (block_digest, block_unreadable) = match read_foreman_block(body) {
        ForemanBlockRead::Valid { fence, block } => {
            let has_obligations = block
                .lane
                .and_then(|lane| lane.performance)
                .is_some_and(|obligations| !obligations.is_empty());
            if !has_bullet && !has_obligations {
                return None;
            }
            (has_obligations.then(|| spec_digest(&fence)), false)
        }
        ForemanBlockRead::Absent {
            section: AbsentSection::Missing,
        } if issue.is_some() => {
            if !has_bullet {
                return None;
            }
            (None, false)
        }
        ForemanBlockRead::Absent { .. } | ForemanBlockRead::Invalid { .. } => (None, true),
    };
    Some(MergePlanIssue {
        number,
        has_bullet,
        block_unreadable,
        block_digest,
    })
}

async fn still_covered(
    core: &DaemonCore,
    repo: &str,
    acceptance: Option<&Acceptance>,
) -> Result<(), AutoMergeFailure> {
    let Some(acceptance) = acceptance else {
        return Ok(());
    };
    match acceptance.delegation(core, repo).await {
        Ok(Ok(_)) => Ok(()),
        Ok(Err(reason)) => Err(AutoMergeFailure::Refused(ForemandError::Forbidden(reason))),
        Err(error) => Err(AutoMergeFailure::Undecided(error)),
    }
}

struct Arming<'a> {
    read_at: i64,
    base_ref_name: &'a str,
    method: MergeMethod,
    required_checks: &'a [String],
    acceptance: Option<&'a Acceptance>,
}

/// Returns a refusal by GitHub, or because authority was lost, as the inner error. It is final even
/// if the pull request cannot be read again afterwards.
async fn arm_or_confirm(
    core: &DaemonCore,
    pull: &mut PullRecord,
    Arming {
        read_at,
        base_ref_name,
        method,
        required_checks,
        acceptance,
    }: Arming<'_>,
) -> ForemandResult<Result<(), ForemandError>> {
    let failed = if pull.auto_merge {
        None
    } else {
        let repo = &pull.repo.clone();
        let covered = || -> BoxFuture<'_, _> { Box::pin(still_covered(core, repo, acceptance)) };
        let change = AutoMerge::Enable {
            method,
            required_checks: required_checks.to_vec(),
        };
        match change_auto_merge_while(core, pull, read_at, change, covered).await? {
            Ok(_) => return Ok(Ok(())),
            Err(failure) => Some(failure.into_refusal()),
        }
    };
    let not_armed = |error| match failed {
        Some(refusal) => refusal.map(Err),
        None => Err(error),
    };
    let github = GitHubGateway::for_repo(core, &pull.repo)?;
    let live = match github.live_pull(pull.number).await {
        Ok(live) => live,
        Err(error) => return not_armed(error),
    };
    if !is_current_open_pull(&live, &pull.head_sha)
        || !live.auto_merge
        || live.draft
        || live.mergeable == MergeableLocal::Conflicting
        || !live.closing_issues_complete
        || live.closing_issues.len() != pull.closing_issues.len()
        || !live
            .closing_issues
            .iter()
            .all(|issue| pull.closing_issues.contains(issue))
        || live
            .base_sha
            .as_ref()
            .is_some_and(|sha| !sha.eq_ignore_ascii_case(&pull.base_sha))
        || live
            .base_ref_name
            .as_deref()
            .is_some_and(|branch| branch != base_ref_name)
    {
        return not_armed(ForemandError::Plan(
            "auto-merge is no longer armed on the evaluated PR revision".into(),
        ));
    }
    if let Err(failure) = core.landing_route(pull).await {
        return failure.into_refusal().map(Err);
    }
    apply_live_pull(pull, &live);
    core.store.upsert_pull(pull.clone()).await?;
    core.confirm_head(pull, &live.head_sha, live.updated_at);
    Ok(Ok(()))
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use foreman_store::RepoRecord;
    use foreman_store::test_support::{make_issue, make_pull, make_repo, starting_lane};
    use foreman_test_support::AtomicClock;
    use serde_json::json;
    use tempfile::TempDir;

    use super::*;
    use crate::ingress::engine::{CheckSnapshot, PrHydrationUpdate, VerificationResult};
    use crate::test_support::{
        MockPull, MockTrackerClient, REVIEWER_APP_ID, TEST_BASE_UNIX, test_daemon_config,
    };
    use crate::{ForemandBuilder, InMemoryBrokerClient};

    #[tokio::test]
    async fn post_approval_plan_requires_a_current_approval_and_live_evidence() {
        let tmp = TempDir::new().unwrap();
        let writer = Arc::new(MockTrackerClient::new(1));
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(TEST_BASE_UNIX))
            .with_tracker_write(writer.clone())
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        let repo = "acme/app";
        let head = "b".repeat(40);
        let base = "a".repeat(40);
        core.store.upsert_repo(RepoRecord {
            config_yaml: Some("contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review]\npair:\n  evidence_repeat: once-per-pr\n".into()),
            ..make_repo(repo)
        }).await.unwrap();
        crate::test_support::seed_repo_catalog(
            core,
            repo,
            "main",
            Some(
                "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review]\npair:\n  evidence_repeat: once-per-pr\n",
            ),
        );
        core.store
            .upsert_issue(make_issue(repo, 42, "open"))
            .await
            .unwrap();
        core.store
            .insert_lane(LaneRecord {
                state: LaneState::Running,
                pr_number: Some(7),
                ..starting_lane("attempt-42", repo, 42, 1)
            })
            .await
            .unwrap();
        let pull = PullRecord {
            closing_issues: vec![42],
            ..make_pull(repo, 7, &head, &base)
        };
        let branch = pull.branch.clone();
        let engine = daemon.sync_context().unwrap().tracker();
        let github = GitHubGateway::for_repo(core, repo).unwrap();
        let failure = format!("## Checks\nEvidence result: fail {base} cargo test red");
        let passed = format!("{failure}\nEvidence result: pass {head} cargo test red");

        for (body, review, allowed) in [
            (&failure, "SUCCESS", false),
            (&passed, "PENDING", false),
            (&passed, "SUCCESS", true),
        ] {
            let checks = json!([
                { "id": 1, "name": "Pair review", "state": "FAILURE", "app_id": REVIEWER_APP_ID },
                { "id": 2, "name": "Pair review", "state": review, "app_id": REVIEWER_APP_ID },
            ]);
            let pull = PullRecord {
                checks_json: checks.to_string(),
                ..pull.clone()
            };
            core.store.upsert_pull(pull).await.unwrap();
            let mut live = MockPull::open(&branch, &head, vec![42]);
            live.node["body"] = json!(body);
            writer.seed_pull(repo, 7, live);
            if !allowed {
                writer.arm_pull(repo, 7);
            }
            let plan = engine.approval_plan(&github, repo, 7, &head).await.unwrap();
            assert_eq!(plan.is_some(), allowed, "{review}: {body}");
            if let Some(plan) = plan {
                let request = serde_json::to_value(plan.request).unwrap();
                assert_eq!(request["evidence_repeat"], "once-per-pr");
                assert!(request.get("pr_body").is_none());
            } else if review == "SUCCESS" {
                let stored = core.store.get_pull(repo, 7).await.unwrap().unwrap();
                assert!(stored.auto_merge, "an armed read must be stored");
            }
        }
        daemon.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn an_arm_waits_for_checks_that_did_not_change_while_they_were_fetched() {
        let tmp = TempDir::new().unwrap();
        let daemon = ForemandBuilder::new(test_daemon_config(tmp.path(), None))
            .with_broker(Arc::new(InMemoryBrokerClient::new()))
            .with_clock(AtomicClock::arc(TEST_BASE_UNIX))
            .with_tracker_write(Arc::new(MockTrackerClient::new(1)))
            .start()
            .await
            .unwrap();
        let core = daemon.core();
        let repo = RepoRecord {
            config_yaml: Some(
                "contract: 2\nareas: [core]\nmerge:\n  required_checks: [Pair review]\n".into(),
            ),
            ..make_repo("acme/app")
        };
        core.store.upsert_repo(repo.clone()).await.unwrap();
        let head = "b".repeat(40);
        let checks = json!([
            { "id": 1, "name": "Pair review", "state": "SUCCESS", "app_id": REVIEWER_APP_ID },
        ]);
        let review = |state| json!([{ "id": 1, "author": "ann", "state": state }]);
        let pull = PullRecord {
            checks_json: checks.to_string(),
            reviews_json: review("changes_requested").to_string(),
            ..make_pull(&repo.repo, 7, &head, &"a".repeat(40))
        };
        core.store.upsert_pull(pull).await.unwrap();
        let engine = daemon.sync_context().unwrap().tracker();

        for (changed, arms) in [(true, 0), (false, 1)] {
            let fence = core.check_fence(&repo.repo, 7).await.unwrap();
            if changed {
                core.record_checks_observed(&repo.repo, 7);
            }
            let update = PrHydrationUpdate {
                head_sha: &head,
                checks: Some(CheckSnapshot {
                    fence,
                    checks: serde_json::from_value(checks.clone()).unwrap(),
                }),
                reviews: Some(serde_json::from_value(review("approved")).unwrap()),
            };
            let applied = engine.apply_pr_checks_and_reviews(&repo, 7, update);
            let VerificationResult::Applied {
                owed,
                stale_checks_dropped,
                ..
            } = applied.await.unwrap()
            else {
                panic!("the update was not applied");
            };
            assert_eq!((stale_checks_dropped, owed.len()), (changed, arms));
        }
        daemon.shutdown().await.unwrap();
    }
}
