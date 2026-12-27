//! PR-only mode (`disable_auto_merge`): nothing here merges a pull request or arms auto-merge, and
//! lanes start only while `foreman-relayd` confirms that it refuses both too.

use std::collections::BTreeSet;
use std::time::Duration;

use foreman_contract::config::parse_config;
use foreman_contract::health::VISUAL_QA_CONTEXTS;
use foreman_contract::pr_attention::PrAttention;
use foreman_ipc::peer::resolve_sidecar_expected_peer_uid;
use foreman_ipc::{UnixRpcPool, UnixRpcPoolConfig};
use foreman_protocol::relay::{RELAY_POLICY_OP, RELAY_POLICY_VERSION, RelayPolicy};
use foreman_protocol::{LaneState, MergeableLocal, NoticeKind, PrAttentionReason, SocketEndpoint};
use foreman_store::{ExitHandoffCommit, LaneRecord, NoticeRecord, PullRecord, RepoRecord};
use serde_json::Value;

use super::{DaemonCore, LoadedRepoState};
use crate::config::VisualQaScope;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::GitHubGateway;
use crate::ingress::{required_checks, verification_blocks_parking};
use crate::lifecycle::linked_pull;
use crate::tracker_body::branch_issue;
use crate::tracker_ops::approved_at_head;

const POLICY_TIMEOUT: Duration = Duration::from_secs(1);
/// Ends the stored exit cause of a lane that left nothing but the merge to the founder.
pub(crate) const FOUNDER_HAND_BACK: &str = "hand_back (founder_step), left to the founder";
const RELAY_NOTICE: &str = "pr-only-relay:";
const ARMED_NOTICE: &str = "pr-only-armed:";
const HANDOFF_NOTICE: &str = "pr-only-handoff:";
const UNMERGEABLE_NOTICE: &str = "visual-qa-unmergeable:";

fn handoff_id(pull: &PullRecord) -> String {
    let PullRecord {
        repo,
        number,
        head_sha,
        ..
    } = pull;
    format!(
        "{HANDOFF_NOTICE}{repo}#{number}:{}",
        head_sha.to_ascii_lowercase()
    )
}

fn build_handoff_notice(pull: &PullRecord, notes: Option<&str>, now: i64) -> NoticeRecord {
    let PullRecord {
        repo,
        number,
        head_sha,
        ..
    } = pull;
    let mut message = format!(
        "PR #{number} is approved at {head_sha} and unarmed. It waits for the founder to merge it."
    );
    if let Some(notes) = notes {
        message.push_str("\nNotes: ");
        message.push_str(notes);
    }
    NoticeRecord {
        notice_id: handoff_id(pull),
        repo: repo.clone(),
        kind: NoticeKind::Info,
        message,
        issue: None,
        pr: Some(*number),
        acknowledged: false,
        created_at: now,
        updated_at: now,
    }
}

fn is_open(pull: &PullRecord) -> bool {
    pull.state.eq_ignore_ascii_case("open")
}

/// Whether only the founder's merge is left: the pull request is no draft, its head is approved and
/// unarmed, and no conflict, failed required check or requested change needs a fix.
pub(crate) fn ready_for_founder(repo: &RepoRecord, pull: &PullRecord) -> bool {
    is_open(pull)
        && !pull.draft
        && !pull.auto_merge
        && pull.mergeable_local != MergeableLocal::Conflicting
        && approved_at_head(pull)
        && !verification_blocks_parking(pull, &required_checks(repo))
}

/// Whether a lane may be working on `pull`. A lane without a recorded pull request may be working on
/// any that names its issue.
fn may_own(issue: u64, recorded: Option<u64>, pull: &PullRecord) -> bool {
    match recorded {
        Some(number) => number == pull.number,
        None => linked_pull(pull, issue, None),
    }
}

/// The latest lane that may own `pull`. A lane that never had a process did no work on it.
fn latest_owner<'a>(lanes: &'a [LaneRecord], pull: &PullRecord) -> Option<&'a LaneRecord> {
    lanes
        .iter()
        .filter(|lane| !lane.retired_without_process())
        .filter(|lane| may_own(lane.issue, lane.pr_number, pull))
        .max_by_key(|lane| (lane.started_at, lane.attempt_num))
}

/// Whether `lane` ended by leaving `pull` to the founder. Retiring the lane later changes nothing.
fn left_to_founder(lane: &LaneRecord, pull: &PullRecord) -> bool {
    matches!(lane.state, LaneState::Exited | LaneState::Retired)
        && lane.pr_number == Some(pull.number)
        && lane
            .exit_cause
            .as_deref()
            .is_some_and(|cause| cause.ends_with(FOUNDER_HAND_BACK))
}

/// Whether the hand-back of `pull` holds. Until its lane has ended, a `recorded` one holds, because
/// an exit records it just before it commits.
fn hand_back_holds(lanes: &[LaneRecord], pull: &PullRecord, recorded: bool) -> bool {
    latest_owner(lanes, pull).map_or(recorded, |lane| {
        left_to_founder(lane, pull) || recorded && lane.state.is_live()
    })
}

/// The open pull request that is armed on GitHub and may belong to a lane's work.
fn armed_pull(pulls: &[PullRecord], issue: u64, recorded: Option<u64>) -> Option<&PullRecord> {
    pulls
        .iter()
        .find(|pull| is_open(pull) && pull.auto_merge && may_own(issue, recorded, pull))
}

/// Drops the disarm findings of handed-back pull requests, which stay unarmed on purpose.
fn drop_disarmed(findings: &mut Vec<PrAttention>, handed_back: &BTreeSet<u64>) {
    findings.retain(|finding| {
        let disarmed = matches!(
            finding.reason(),
            PrAttentionReason::Disarmed | PrAttentionReason::CleanDisarmed
        );
        !(disarmed && handed_back.contains(&finding.pr))
    });
}

impl DaemonCore {
    /// Refuses `action` in PR-only mode.
    pub(crate) fn refuse_pr_only(&self, action: &str) -> ForemandResult<()> {
        if self.config.disable_auto_merge {
            return Err(ForemandError::PrOnly(format!(
                "{action} is refused because disable_auto_merge is set; the founder merges"
            )));
        }
        Ok(())
    }

    /// Asks the running relay for its policy, so a restarted or downgraded relay is noticed. Fails
    /// unless it confirms PR-only enforcement.
    pub(crate) async fn require_relay_policy(&self) -> ForemandResult<()> {
        if !self.config.disable_auto_merge {
            return Ok(());
        }
        self.confirm_relay_policy().await.map_err(|reason| {
            ForemandError::PrOnly(format!(
                "disable_auto_merge needs a foreman-relayd that enforces PR-only mode, but {reason}"
            ))
        })
    }

    async fn confirm_relay_policy(&self) -> Result<(), String> {
        let path = &self.sidecar_endpoints.relay;
        let uid = resolve_sidecar_expected_peer_uid(path, SocketEndpoint::Relay, None)
            .map_err(|error| format!("its account is unknown: {error}"))?;
        let relay = UnixRpcPool::new(
            path.clone(),
            UnixRpcPoolConfig {
                max_idle: 1,
                timeout: POLICY_TIMEOUT,
                expected_peer_uid: Some(uid),
                ..UnixRpcPoolConfig::default()
            },
        );
        let policy: RelayPolicy = relay
            .call_typed(RELAY_POLICY_OP, Value::Null)
            .await
            .map_err(|error| format!("{RELAY_POLICY_OP} failed: {error}"))?;
        if policy.policy_version != RELAY_POLICY_VERSION {
            return Err(format!(
                "it reports policy version {} instead of {RELAY_POLICY_VERSION}",
                policy.policy_version
            ));
        }
        if !policy.pr_only {
            return Err("it runs without --pr-only".to_owned());
        }
        Ok(())
    }

    /// Alerts the founder once in each repository while the relay does not confirm the policy.
    pub(crate) async fn watch_relay_policy(&self) -> ForemandResult<()> {
        if !self.config.disable_auto_merge {
            return Ok(());
        }
        let failure = self.require_relay_policy().await.err();
        for RepoRecord { repo, .. } in self.store.list_repos().await? {
            self.report_relay(&repo, failure.as_ref()).await?;
        }
        Ok(())
    }

    async fn report_relay(
        &self,
        repo: &str,
        failure: Option<&ForemandError>,
    ) -> ForemandResult<()> {
        let id = format!("{RELAY_NOTICE}{repo}");
        self.report_refusal(id, repo, failure).await
    }

    /// Keeps one alert `id` while launches and resumes are refused with `failure`.
    async fn report_refusal(
        &self,
        id: String,
        repo: &str,
        failure: Option<&ForemandError>,
    ) -> ForemandResult<()> {
        let known = self.store.get_notice(&id).await?.is_some();
        match failure {
            Some(reason) if !known => {
                let message = format!("Launches and resumes are halted. {reason}");
                let alert = (NoticeKind::ActionRequired, message);
                self.raise_pr_only(id, repo, None, alert).await
            }
            None if known => self.withdraw_notice(id).await,
            _ => Ok(()),
        }
    }

    /// Refuses a lane whose open pull request is armed on GitHub, which this mode cannot explain.
    pub(crate) fn refuse_armed_pull(
        &self,
        pulls: &[PullRecord],
        issue: u64,
        pr: Option<u64>,
    ) -> ForemandResult<()> {
        if !self.config.disable_auto_merge {
            return Ok(());
        }
        match armed_pull(pulls, issue, pr) {
            Some(pull) => Err(ForemandError::PrOnly(format!(
                "PR #{} of issue #{issue} has auto-merge armed on GitHub although disable_auto_merge is set; disarm it first",
                pull.number
            ))),
            None => Ok(()),
        }
    }

    pub(crate) async fn is_handed_back(&self, pull: &PullRecord) -> ForemandResult<bool> {
        Ok(self.store.get_notice(&handoff_id(pull)).await?.is_some())
    }

    /// Whether PR-only mode leaves only the merge of `pull` to do.
    pub(crate) async fn awaits_founder(&self, pull: &PullRecord) -> ForemandResult<bool> {
        if !self.config.disable_auto_merge {
            return Ok(false);
        }
        let record = self.store.get_repo(&pull.repo).await?;
        Ok(record.is_some_and(|record| ready_for_founder(&record, pull)))
    }

    /// Builds an atomic founder handoff commit checked inside the lane exit transaction against
    /// the live stored pull row. Returns `None` if PR-only mode is disabled or the repository row
    /// is missing.
    pub(crate) async fn build_exit_handoff(
        &self,
        repo: &str,
        pr: u64,
        expected_head: Option<String>,
        (notes, rejected_exit_cause): (Option<String>, Option<String>),
    ) -> ForemandResult<Option<ExitHandoffCommit>> {
        if !self.config.disable_auto_merge {
            return Ok(None);
        }
        let Some(record) = self.store.get_repo(repo).await? else {
            return Ok(None);
        };
        let now = self.clock.now_unix();
        Ok(Some(ExitHandoffCommit {
            pr,
            rejected_exit_cause,
            fallback_notice: None,
            build_notice: Box::new(move |pull| {
                if let Some(head) = expected_head.as_deref()
                    && !pull.head_sha.eq_ignore_ascii_case(head)
                {
                    return Ok(None);
                }
                if !ready_for_founder(&record, pull) {
                    return Ok(None);
                }
                let notice = build_handoff_notice(pull, notes.as_deref(), now);
                let event = super::notice_event(&notice);
                let row = super::build_new_event(&event)?;
                Ok(Some((notice, row, event)))
            }),
        }))
    }

    /// Withdraws the hand-back of each pull request that a lane may own, because the lane ended without
    /// leaving it to the founder. The watch lock keeps a reconciliation from passing in between.
    pub(crate) async fn withdraw_handoffs(
        &self,
        repo: &str,
        issue: u64,
        recorded: Option<u64>,
    ) -> ForemandResult<()> {
        if !self.config.disable_auto_merge {
            return Ok(());
        }
        let lock = self.watch_reconcile_lock(repo);
        let _guard = lock.lock().await;
        let pulls = self.store.list_pulls(repo, Some("open")).await?;
        for pull in pulls.iter().filter(|pull| may_own(issue, recorded, pull)) {
            self.withdraw_notice(handoff_id(pull)).await?;
        }
        Ok(())
    }

    async fn raise_handoff(&self, pull: &PullRecord, notes: Option<&str>) -> ForemandResult<()> {
        let now = self.clock.now_unix();
        Box::pin(self.persist_notice_if_absent(build_handoff_notice(pull, notes, now))).await?;
        Ok(())
    }

    /// Drops the disarm findings of the handed-back pull requests among `pulls`. Writes nothing.
    pub(crate) async fn silence_handed_back(
        &self,
        record: &RepoRecord,
        pulls: &[PullRecord],
        findings: &mut Vec<PrAttention>,
    ) -> ForemandResult<()> {
        if !self.config.disable_auto_merge || findings.is_empty() {
            return Ok(());
        }
        let mut handed_back = BTreeSet::new();
        for pull in pulls.iter().filter(|pull| ready_for_founder(record, pull)) {
            if self.is_handed_back(pull).await? {
                handed_back.insert(pull.number);
            }
        }
        drop_disarmed(findings, &handed_back);
        Ok(())
    }

    /// Fail-closed check of whether an armed open PR falls within this host's PR-only protective
    /// scope. When `protect_labels` is empty (default), every armed PR in the repository is
    /// protected.
    async fn should_protect_armed_pull(
        &self,
        repo: &str,
        pull: &PullRecord,
        rows: &LoadedRepoState,
        protect_labels: &[String],
    ) -> bool {
        let issues = &rows.issues;
        let lanes = &rows.lanes;
        if protect_labels.is_empty() {
            return true;
        }
        if lanes
            .iter()
            .filter(|lane| !lane.retired_without_process())
            .any(|lane| may_own(lane.issue, lane.pr_number, pull))
        {
            return true;
        }
        let Ok(github) = GitHubGateway::for_repo(self, repo) else {
            return true;
        };
        let Ok(live) = github.live_pull(pull.number).await else {
            return true;
        };
        if !live.state.eq_ignore_ascii_case("open")
            || !live.head_sha.eq_ignore_ascii_case(&pull.head_sha)
            || !live.closing_issues_complete
            || pull.updated_at <= 0
            || live.updated_at < pull.updated_at
            || live.branch.is_empty()
            || pull.branch.is_empty()
            || live.branch != pull.branch
            || live.closing_issues.is_empty()
        {
            return true;
        }
        let mut linked: BTreeSet<u64> = live.closing_issues.into_iter().collect();
        linked.extend(pull.closing_issues.iter().copied());
        if let Some(branch_num) = branch_issue(&live.branch) {
            linked.insert(branch_num);
        }
        if let Some(branch_num) = branch_issue(&pull.branch) {
            linked.insert(branch_num);
        }
        if lanes.iter().any(|lane| {
            !lane.retired_without_process()
                && lane.pr_number.is_none()
                && linked.contains(&lane.issue)
        }) {
            return true;
        }
        let has_protected_label = |labels: &[String]| {
            protect_labels
                .iter()
                .any(|target| labels.iter().any(|lbl| lbl.eq_ignore_ascii_case(target)))
        };
        for number in linked {
            if issues
                .iter()
                .find(|issue| issue.number == number)
                .is_some_and(|issue| has_protected_label(&issue.labels))
            {
                return true;
            }
            let Ok(live_issue) = github.live_issue(number).await else {
                return true;
            };
            if !live_issue.labels_complete || has_protected_label(&live_issue.labels) {
                return true;
            }
        }
        false
    }

    /// Records each approved head that a lane left to the founder, alerts on each pull request that
    /// is armed anyway, and withdraws what no longer holds. Returns the handed-back pull requests.
    /// `known` must be read before `pulls` and `lanes`, so that a newer notice is never withdrawn.
    async fn reconcile_pr_only(
        &self,
        record: &RepoRecord,
        known: &[NoticeRecord],
        rows: &LoadedRepoState,
    ) -> ForemandResult<BTreeSet<u64>> {
        let pulls = &rows.pulls;
        let lanes = &rows.lanes;
        let repo = &record.repo;
        let protect_labels = self.config.pr_only_protect_labels_for(repo);
        let known: BTreeSet<_> = known
            .iter()
            .map(|notice| notice.notice_id.as_str())
            .collect();
        let mut standing = BTreeSet::new();
        let mut handed_back = BTreeSet::new();
        for pull in pulls.iter().filter(|pull| is_open(pull)) {
            let number = pull.number;
            if pull.auto_merge {
                if !self
                    .should_protect_armed_pull(repo, pull, rows, &protect_labels)
                    .await
                {
                    continue;
                }
                let id = format!("{ARMED_NOTICE}{repo}#{number}");
                if !known.contains(id.as_str()) {
                    let message = format!(
                        "PR #{number} has auto-merge armed on GitHub although disable_auto_merge is set. Its lanes are halted. Disarm it with `foreman disarm {repo} --pr {number}` or on GitHub."
                    );
                    let alert = (NoticeKind::ActionRequired, message);
                    self.raise_pr_only(id.clone(), repo, Some(number), alert)
                        .await?;
                }
                standing.insert(id);
            } else if ready_for_founder(record, pull) {
                let id = handoff_id(pull);
                let recorded = known.contains(id.as_str());
                if !hand_back_holds(lanes, pull, recorded) {
                    continue;
                }
                if !recorded {
                    self.raise_handoff(pull, None).await?;
                }
                standing.insert(id);
                handed_back.insert(number);
            }
        }
        for id in known {
            if (id.starts_with(ARMED_NOTICE) || id.starts_with(HANDOFF_NOTICE))
                && !standing.contains(id)
            {
                self.withdraw_notice(id.to_owned()).await?;
            }
        }
        Ok(handed_back)
    }

    /// Reconciles the notices of `rows` and drops the disarm findings of handed-back pull requests.
    pub(crate) async fn settle_pr_only(
        &self,
        record: &RepoRecord,
        known: &[NoticeRecord],
        rows: &LoadedRepoState,
        findings: Option<&mut Vec<PrAttention>>,
    ) -> ForemandResult<()> {
        if !self.config.disable_auto_merge {
            return Ok(());
        }
        let handed_back = Box::pin(self.reconcile_pr_only(record, known, rows)).await?;
        if let Some(findings) = findings {
            drop_disarmed(findings, &handed_back);
        }
        Ok(())
    }

    /// The notices to pass to [`Self::settle_pr_only`], read before the rows they describe.
    pub(crate) async fn pr_only_notices(&self, repo: &str) -> ForemandResult<Vec<NoticeRecord>> {
        if !self.config.disable_auto_merge {
            return Ok(Vec::new());
        }
        Ok(self.store.list_notices(Some(repo), true).await?)
    }

    async fn raise_pr_only(
        &self,
        notice_id: String,
        repo: &str,
        pr: Option<u64>,
        (kind, message): (NoticeKind, String),
    ) -> ForemandResult<()> {
        let now = self.clock.now_unix();
        self.persist_notice(NoticeRecord {
            notice_id,
            repo: repo.to_owned(),
            kind,
            message,
            issue: None,
            pr,
            acknowledged: false,
            created_at: now,
            updated_at: now,
        })
        .await
    }

    async fn withdraw_notice(&self, id: String) -> ForemandResult<()> {
        self.store
            .write_tx(move |tx| {
                tx.execute("DELETE FROM notices WHERE notice_id = ?1", (id,))?;
                Ok(())
            })
            .await?;
        Ok(())
    }

    /// The registered repositories whose merges would wait forever for a Visual QA check.
    pub(crate) async fn repos_requiring_visual_qa(&self) -> ForemandResult<Vec<String>> {
        let repos = self.store.list_repos().await?;
        Ok(repos
            .into_iter()
            .filter(|record| requires_visual_qa(record.config_yaml.as_deref()))
            .map(|record| record.repo)
            .collect())
    }

    /// Alerts the founder while `config_yaml`, which is already in force, halts the repository.
    pub(crate) async fn report_unmergeable_visual_qa(
        &self,
        repo: &str,
        config_yaml: Option<&str>,
    ) -> ForemandResult<()> {
        let failure = self.refuse_unmergeable_visual_qa(repo, config_yaml).err();
        let id = format!("{UNMERGEABLE_NOTICE}{repo}");
        self.report_refusal(id, repo, failure.as_ref()).await
    }

    /// Refuses a repository that arms auto-merge and requires a check nobody here publishes, or
    /// that requires Visual QA while `visual_qa_scope` is restricted to `owned_lanes`.
    pub(crate) fn refuse_unmergeable_visual_qa(
        &self,
        repo: &str,
        config_yaml: Option<&str>,
    ) -> ForemandResult<()> {
        if requires_visual_qa(config_yaml) {
            if self.config.visual_qa.is_disabled() && !self.config.disable_auto_merge {
                return Err(ForemandError::InvalidConfig {
                    reason: format!(
                        "disable_visual_qa is set, but {repo} requires a Visual QA check to merge, so auto-merge would wait forever. Set disable_auto_merge too, or stop requiring the check"
                    ),
                });
            }
            if self.config.visual_qa_scope == VisualQaScope::OwnedLanes {
                return Err(ForemandError::InvalidConfig {
                    reason: format!(
                        "visual_qa_scope `owned_lanes` is refused because {repo} requires a Visual QA check to merge; set visual_qa_scope to `repo` or make Visual QA advisory"
                    ),
                });
            }
        }
        Ok(())
    }
}

fn requires_visual_qa(config_yaml: Option<&str>) -> bool {
    config_yaml
        .and_then(|yaml| parse_config(yaml).ok())
        .is_some_and(|config| {
            let mut required = config.merge.required_checks.iter();
            required.any(|check| VISUAL_QA_CONTEXTS.contains(&check.as_str()))
        })
}

#[cfg(test)]
mod tests {
    use foreman_store::LaneRetirement;
    use foreman_store::test_support::{make_pull, starting_lane};

    use super::*;

    #[test]
    fn a_lane_answers_only_for_its_own_pull() {
        let pull = |number| PullRecord {
            closing_issues: vec![42],
            auto_merge: true,
            ..make_pull("acme/app", number, "head", "base")
        };
        let both = [pull(52), pull(53)];
        for (recorded, owned) in [
            (Some(52), vec![52]),
            (Some(53), vec![53]),
            (Some(54), vec![]),
            (None, vec![]),
        ] {
            let lane = LaneRecord {
                state: LaneState::Exited,
                pr_number: recorded,
                exit_cause: Some(format!("exited(0): {FOUNDER_HAND_BACK}")),
                ..starting_lane("lane", "acme/app", 42, 1)
            };
            let lanes = [lane];
            let left: Vec<_> = both
                .iter()
                .filter(|pull| hand_back_holds(&lanes, pull, false))
                .map(|pull| pull.number)
                .collect();
            assert_eq!(left, owned, "{recorded:?}");
            let halted = armed_pull(&both, 42, recorded).is_some();
            assert_eq!(halted, recorded != Some(54), "{recorded:?}");
        }
    }
    #[test]
    fn a_recorded_hand_back_holds_until_its_latest_lane_ends_otherwise() {
        let pull = PullRecord {
            closing_issues: vec![42],
            ..make_pull("acme/app", 52, "head", "base")
        };
        let marker = format!("exited(0): {FOUNDER_HAND_BACK}");
        let lane = |attempt, state, pr_number, cause: &str| LaneRecord {
            state,
            pr_number,
            exit_cause: Some(cause.to_owned()),
            ..starting_lane("lane", "acme/app", 42, attempt)
        };
        let first = lane(1, LaneState::Exited, Some(52), &marker);
        let unspawned = LaneRecord {
            retirement: Some(LaneRetirement::WithoutProcess),
            ..lane(2, LaneState::Retired, None, "launch_failed")
        };
        for (later, raised, kept) in [
            (None, true, true),
            (Some(unspawned), true, true),
            (Some(lane(2, LaneState::Running, None, "")), false, true),
            (
                Some(lane(2, LaneState::Exited, Some(52), "exited(1)")),
                false,
                false,
            ),
            (
                Some(lane(2, LaneState::Exited, None, &marker)),
                false,
                false,
            ),
            (
                Some(lane(2, LaneState::Retired, Some(52), &marker)),
                true,
                true,
            ),
            (
                Some(lane(2, LaneState::Retired, Some(52), "stopped")),
                false,
                false,
            ),
            (
                Some(lane(2, LaneState::Exited, Some(53), "exited(1)")),
                true,
                true,
            ),
        ] {
            let case = format!("{later:?}");
            let lanes: Vec<_> = [first.clone()].into_iter().chain(later).collect();
            assert_eq!(hand_back_holds(&lanes, &pull, false), raised, "{case}");
            assert_eq!(hand_back_holds(&lanes, &pull, true), kept, "{case}");
        }
        assert!(hand_back_holds(&[], &pull, true));
        assert!(!hand_back_holds(&[], &pull, false));
    }

    #[test]
    fn concurrent_watch_reconcile_preserves_exit_handoff_notes_and_bound_lane_rejects_stale_head() {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use foreman_protocol::observability::GenerationOutcome;
        use foreman_protocol::{HarnessKind, WatchEvent};
        use foreman_store::GenerationFilter;
        use foreman_store::test_support::{make_issue, make_repo};
        use foreman_test_support::{AtomicClock, FifoRendezvous, MockUnixRpcServer, rpc_ok};
        use serde_json::json;
        use tempfile::TempDir;

        use crate::broker::InMemoryBrokerClient;
        use crate::daemon::ForemandBuilder;
        use crate::sidecar::SidecarEndpoints;
        use crate::test_support::{InMemoryReviewerProvenance, test_daemon_config};

        const REPO: &str = "acme/app";
        const BASE: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
        const CFG: &str = "\
contract: 2
areas: [core]
control_issue: 1
merge:
  method: squash
  auto: true
  required_checks: [Pair review]
";
        let tmp = TempDir::new().unwrap();
        let relay_sock = tmp.path().join("relay.sock");
        let _relay = MockUnixRpcServer::start_at(relay_sock.clone(), |_op, _| {
            Ok(json!({ "status": "ok", "policy_version": 1, "pr_only": true }))
        });
        let mut gate1 = FifoRendezvous::open(tmp.path().join("gate-watch-race")).unwrap();
        let mut gate2 = FifoRendezvous::open(tmp.path().join("gate-bound-race")).unwrap();
        let marker = tmp.path().join("second-run");
        let harness = tmp.path().join("fake-codex");
        std::fs::write(
            &harness,
            format!(
                "#!/bin/sh\nif [ ! -e '{m}' ]; then\n  : > '{m}'\n  read -r _ < '{g1}'\n  printf '%s' '{{\"outcome\":\"hand_back\",\"cause\":\"founder_step\",\"notes\":\"Distinctive founder notes\"}}' > \"$FOREMAN_RESULT\"\nelse\n  read -r _ < '{g2}'\n  printf '%s' '{{\"outcome\":\"hand_back\",\"cause\":\"founder_step\",\"notes\":\"Notes for A\",\"findings\":[\"bound-resolved-a\"]}}' > \"$FOREMAN_RESULT\"\nfi\nexit 0\n",
                m = marker.display(),
                g1 = gate1.path().display(),
                g2 = gate2.path().display(),
            ),
        )
        .unwrap();
        std::fs::set_permissions(&harness, std::fs::Permissions::from_mode(0o755)).unwrap();
        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(async move {
            let clock = AtomicClock::arc(1_800_000_000);
            let provenance = Arc::new(InMemoryReviewerProvenance::new());
            let mut endpoints = SidecarEndpoints::with_broker(tmp.path().join("broker.sock"));
            endpoints.relay = relay_sock;
            let mut cfg = test_daemon_config(tmp.path(), None);
            std::fs::create_dir_all(cfg.roles_file_path.parent().unwrap()).unwrap();
            std::fs::write(
                &cfg.roles_file_path,
                r#"{"version":1,"revision":1,"updated_at":"2026-12-10T00:00:00Z","roles":{"implementer":{"model":"gpt-6.3-astra","effort":"high"},"designer":{"model":"fable","effort":"medium"}}}"#,
            )
            .unwrap();
            cfg.disable_auto_merge = true;
            cfg.visual_qa = crate::config::VisualQaMode::Disabled;
            cfg.default_lane_program = None;
            cfg.default_lane_args.clear();
            cfg.harness_commands.insert(HarnessKind::Codex, harness);
            let daemon = ForemandBuilder::new(cfg)
                .with_broker(Arc::new(InMemoryBrokerClient::with_clock(clock.clone())))
                .with_clock(clock.clone())
                .with_sidecar_endpoints(endpoints)
                .with_reviewer_provenance(provenance.clone())
                .start()
                .await
                .unwrap();
            let core = daemon.core();
            let sock = daemon.socket_path();
            let repo_rec = RepoRecord {
                default_sha: Some(BASE.into()),
                config_yaml: Some(CFG.into()),
                ..make_repo(REPO)
            };
            core.store.upsert_repo(repo_rec.clone()).await.unwrap();
            for num in [71_u64, 72] {
                core.store
                    .upsert_issue(foreman_store::IssueRecord {
                        issue_type: Some("Task".into()),
                        milestone: Some("v1".into()),
                        labels: vec![
                            "area: core".into(),
                            "priority: p1".into(),
                            "spec: ready".into(),
                        ],
                        body: format!(
                            "## Goal\nShip #{num}.\n\n## Done when\n- [ ] done\n\n## Out of scope\nNone.\n\n## Choices made\n- ok\n\n## Foreman\n```yaml\nlane:\n  base: \"{}\"\n  refreshed_at: 2026-12-10T00:00:00Z\n  touches: [src/p{num}.rs]\n  reads: []\n  resources: []\n  run_surface: none\n```\n",
                            &BASE[..7]
                        ),
                        ..make_issue(REPO, num, "open")
                    })
                    .await
                    .unwrap();
            }

            let launched1 = rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [71] })).await;
            let id1 = launched1["launched"][0]["attempt_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let head1 = "1".repeat(40);
            let pull1 = PullRecord {
                closing_issues: vec![71],
                checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
                updated_at: 1_800_000_010,
                ..make_pull(REPO, 101, &head1, BASE)
            };
            core.store.upsert_pull(pull1.clone()).await.unwrap();
            core.store
                .set_pr_files(foreman_store::PrFilesUpdate {
                    repo: REPO,
                    pr_number: 101,
                    head_sha: &head1,
                    files: vec!["src/p71.rs".into()],
                    updated_at: 1_800_000_010,
                })
                .await
                .unwrap();
            provenance.record(REPO, 101, &head1, &id1);

            let stale_known = core.pr_only_notices(REPO).await.unwrap();
            assert!(stale_known.is_empty());

            let mut events = core.subscribe_events();
            gate1.signal().unwrap();
            loop {
                if let WatchEvent::LaneExited { attempt_id, .. } = events.recv().await.unwrap().event
                    && attempt_id.to_string() == id1
                {
                    break;
                }
            }
            let expected_id = handoff_id(&pull1);
            assert!(
                core.store
                    .acknowledge_notice(&expected_id, 1_800_000_020)
                    .await
                    .unwrap()
            );
            let rows = core.load_repo_state(&repo_rec, false).await.unwrap();
            core.settle_pr_only(&repo_rec, &stale_known, &rows, None)
                .await
                .unwrap();

            let notice = core.store.get_notice(&expected_id).await.unwrap().unwrap();
            assert!(
                notice.message.contains("Distinctive founder notes"),
                "reconcile must preserve lane notes: {}",
                notice.message
            );
            assert!(notice.acknowledged, "reconcile must preserve acknowledgment");
            let stored_events = core.store.query_events_since(Some(REPO), 0, 100).await.unwrap();
            let handoff_events = stored_events
                .iter()
                .filter(|ev| {
                    ev.event_type == "notice_emitted" && ev.payload_json.contains(&expected_id)
                })
                .count();
            assert_eq!(handoff_events, 1, "must not emit duplicate handoff event");

            let launched2 = rpc_ok(sock, "launch", json!({ "repo": REPO, "issues": [72] })).await;
            let id2 = launched2["launched"][0]["attempt_id"]
                .as_str()
                .unwrap()
                .to_owned();
            let head_a = "2".repeat(39) + "a";
            let head_b = "2".repeat(39) + "b";
            core.store
                .upsert_pull(PullRecord {
                    closing_issues: vec![72],
                    checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
                    updated_at: 1_800_000_030,
                    ..make_pull(REPO, 102, &head_a, BASE)
                })
                .await
                .unwrap();
            let id2_for_bind = id2.clone();
            core.store
                .write_tx(move |tx| {
                    tx.execute(
                        "UPDATE lanes SET pr_number = 102 WHERE attempt_id = ?1",
                        (id2_for_bind,),
                    )?;
                    Ok(())
                })
                .await
                .unwrap();

            let mut events2 = core.subscribe_events();
            let publish_guard = core.event_publish_lock.lock().await;
            gate2.signal().unwrap();
            loop {
                let findings = core
                    .store
                    .list_findings(Some(REPO), Some(72), None)
                    .await
                    .unwrap();
                if findings.iter().any(|f| f.message == "bound-resolved-a") {
                    break;
                }
                tokio::task::yield_now().await;
            }
            core.store
                .upsert_pull(PullRecord {
                    closing_issues: vec![72],
                    checks_json: r#"[{"name":"Pair review","state":"SUCCESS"}]"#.into(),
                    updated_at: 1_800_000_031,
                    ..make_pull(REPO, 102, &head_b, BASE)
                })
                .await
                .unwrap();
            drop(publish_guard);

            loop {
                match events2.recv().await.unwrap().event {
                    WatchEvent::NoticeEmitted { notice_id, .. } => {
                        assert!(
                            !notice_id.starts_with("pr-only-handoff:acme/app#102:"),
                            "bound lane must not emit stale handoff notice for head B: {notice_id}"
                        );
                    }
                    WatchEvent::LaneExited { attempt_id, pr, .. }
                        if attempt_id.to_string() == id2 =>
                    {
                        assert_eq!(pr, Some(102));
                        break;
                    }
                    _ => {}
                }
            }
            let lane2 = core.store.get_lane(&id2).await.unwrap().unwrap();
            assert_eq!(lane2.pr_number, Some(102));
            assert!(
                !lane2
                    .exit_cause
                    .as_deref()
                    .unwrap_or_default()
                    .ends_with(FOUNDER_HAND_BACK),
                "stale bound handoff must drop founder marker: {:?}",
                lane2.exit_cause
            );
            let notices2 = core.store.list_notices(Some(REPO), true).await.unwrap();
            assert!(
                !notices2
                    .iter()
                    .any(|n| n.notice_id.starts_with("pr-only-handoff:acme/app#102:")),
                "must not create handoff notice for head B with notes from A: {notices2:?}"
            );
            assert!(
                notices2
                    .iter()
                    .any(|n| n.notice_id == format!("lane-result:{id2}")),
                "rejected bound handoff should record fallback lane-result notice: {notices2:?}"
            );
            let gens = core
                .store
                .list_lane_generations(
                    GenerationFilter {
                        attempt_id: Some(id2.clone()),
                        ..GenerationFilter::default()
                    },
                    i64::MAX,
                    None,
                    10,
                )
                .await
                .unwrap();
            assert_eq!(gens.len(), 1);
            assert_eq!(gens[0].outcome, Some(GenerationOutcome::HandBack));
            assert!(
                !gens[0]
                    .exit_cause
                    .as_deref()
                    .unwrap_or_default()
                    .ends_with(FOUNDER_HAND_BACK)
            );
            daemon.shutdown().await.unwrap();
        });
    }
}
