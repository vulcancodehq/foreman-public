//! Workflow publication grants: a launch intersects an issue's `touches` with the host's policy, and
//! every mint intersects the stored result again, so a lane never exceeds its launch. The relay also
//! classifies each pull request before automation lands it, and lands those with workflow changes.

use std::collections::BTreeSet;
use std::path::Path;
use std::time::Duration;

use foreman_protocol::events::{WorkflowRefusal, WorkflowRefusalReason as Refusal};
use foreman_protocol::relay::{
    RELAY_CLASSIFY_WORKFLOW_PR_OP, RELAY_WORKFLOW_LAND_OP, RelayClassifyWorkflowPrParams,
    RelayClassifyWorkflowPrResult, RelayWorkflowLandMode, RelayWorkflowLandParams,
    RelayWorkflowLandResult, RelayWorkflowPrVerdict, RelayWorkflowRepoPolicy,
};
use foreman_protocol::{
    MAX_WORKFLOW_GRANTS, SocketEndpoint, WatchEvent, WorkflowFileGrant, WorkflowTier,
    is_workflow_grant_path,
};
use foreman_store::{LaneRecord, PullRecord};
use serde_json::{Value, json};
use tracing::warn;
use uuid::Uuid;

use super::DaemonCore;
use super::pr_only::{POLICY_TIMEOUT, SidecarCallError};
use crate::error::ForemandResult;

/// The relay reads the whole pull request from GitHub before it answers.
const LANDING_TIMEOUT: Duration = Duration::from_secs(30);
const WORKFLOWS_DIR: &str = ".github/workflows/";

/// What was decided about the workflow files that a lane asked for. Empty for an ordinary lane.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WorkflowScope {
    pub(crate) granted: Vec<WorkflowFileGrant>,
    pub(crate) refused: Vec<WorkflowRefusal>,
    pub(crate) reason: Option<Refusal>,
}

impl WorkflowScope {
    fn refuse(&mut self, path: String, reason: Refusal) {
        self.refused.push(WorkflowRefusal { path, reason });
    }

    /// Settles `paths`, each with the highest tier it may get.
    fn settle(
        &mut self,
        paths: impl IntoIterator<Item = (String, WorkflowTier)>,
        host: &Result<HostWorkflows, Refusal>,
    ) {
        for (path, ceiling) in paths {
            let host = host.as_ref().map_err(|&reason| {
                self.reason = Some(reason);
                reason
            });
            match host.and_then(|host| host.tier(&path, ceiling)) {
                Ok(tier) => self.granted.push(WorkflowFileGrant { path, tier }),
                Err(reason) => self.refuse(path, reason),
            }
        }
    }
}

struct HostWorkflows {
    policy: RelayWorkflowRepoPolicy,
    pr_only: bool,
}

impl HostWorkflows {
    fn tier(&self, path: &str, ceiling: WorkflowTier) -> Result<WorkflowTier, Refusal> {
        let lists = |allowed: &[String]| allowed.iter().any(|entry| entry == path);
        if self
            .policy
            .deny
            .iter()
            .any(|entry| entry.eq_ignore_ascii_case(path))
        {
            Err(Refusal::PathDenied)
        } else if lists(&self.policy.allow_tier1) {
            Ok(WorkflowTier::Tier1SafeCi)
        } else if !lists(&self.policy.allow_tier2) {
            Err(Refusal::PathNotAllowed)
        } else if ceiling == WorkflowTier::Tier1SafeCi {
            Err(Refusal::TierRaised)
        } else if !self.pr_only {
            Err(Refusal::Tier2RequiresPrOnly)
        } else {
            Ok(WorkflowTier::Tier2PrOnly)
        }
    }
}

/// Splits the workflow paths among `touches` into grantable ones, sorted, and refused ones.
fn requested_paths(touches: Vec<String>) -> (BTreeSet<String>, WorkflowScope) {
    let (mut paths, invalid): (BTreeSet<_>, BTreeSet<_>) = touches
        .into_iter()
        .filter(|path| path.starts_with(WORKFLOWS_DIR))
        .partition(|path| {
            is_workflow_grant_path(path) && !path.contains(['#', '*', '?', '[', ']', '{', '}'])
        });
    let mut scope = WorkflowScope::default();
    for path in invalid {
        scope.refuse(path, Refusal::InvalidPath);
    }
    if paths.len() > MAX_WORKFLOW_GRANTS {
        for path in std::mem::take(&mut paths) {
            scope.refuse(path, Refusal::TooManyPaths);
        }
    }
    (paths, scope)
}

impl DaemonCore {
    /// Asks the relay whether automation may land `pull` at its head.
    pub(crate) async fn classify_workflow_pr(
        &self,
        pull: &PullRecord,
    ) -> Result<RelayWorkflowPrVerdict, SidecarCallError> {
        #[cfg(any(test, feature = "test-support"))]
        if self.no_workflow_changes {
            return Ok(RelayWorkflowPrVerdict::NoWorkflowChanges {});
        }
        let params = json!(RelayClassifyWorkflowPrParams {
            repo: pull.repo.clone(),
            pr_number: pull.number,
            expected_head_oid: pull.head_sha.clone(),
        });
        let request = (RELAY_CLASSIFY_WORKFLOW_PR_OP, params);
        let path = &self.sidecar_endpoints.relay;
        let answer: RelayClassifyWorkflowPrResult = self
            .sidecar_call(SocketEndpoint::Relay, path, request, LANDING_TIMEOUT)
            .await?;
        if !answer.head_oid.eq_ignore_ascii_case(&pull.head_sha) {
            return Ok(RelayWorkflowPrVerdict::Unknown {
                reason: "the relay classified another head commit".to_owned(),
            });
        }
        Ok(answer.verdict)
    }

    /// Has the relay arm or merge `pull` at its head, and returns whether that merged it.
    pub(crate) async fn land_workflow_pr(
        &self,
        pull: &PullRecord,
        mode: RelayWorkflowLandMode,
    ) -> Result<bool, SidecarCallError> {
        let params = json!(RelayWorkflowLandParams {
            repo: pull.repo.clone(),
            pr_number: pull.number,
            expected_head_oid: pull.head_sha.clone(),
            mode,
        });
        let request = (RELAY_WORKFLOW_LAND_OP, params);
        let path = &self.sidecar_endpoints.relay;
        let landed: RelayWorkflowLandResult = self
            .sidecar_call(SocketEndpoint::Relay, path, request, LANDING_TIMEOUT)
            .await?;
        let armed = mode == RelayWorkflowLandMode::EnableAutoMerge && landed.auto_merge_enabled;
        if landed.mode != mode
            || !landed.head_oid.eq_ignore_ascii_case(&pull.head_sha)
            || !(landed.merged || armed)
        {
            return Err(SidecarCallError::Unconfirmed(RELAY_WORKFLOW_LAND_OP));
        }
        Ok(landed.merged)
    }

    async fn accepts_claims(&self, sidecar: SocketEndpoint, path: &Path, op: &str) -> bool {
        self.sidecar_call::<Value>(sidecar, path, (op, Value::Null), POLICY_TIMEOUT)
            .await
            .inspect_err(|error| warn!(%error, "a sidecar did not confirm workflow claims"))
            .is_ok_and(|ping| ping["workflow_claims_supported"] == true)
    }

    /// The workflow policy for `repo`, once every configured sidecar accepts a capability with
    /// grants. An older sidecar would reject the whole capability.
    async fn host_workflows(&self, repo: &str) -> Result<HostWorkflows, Refusal> {
        use SocketEndpoint::{QaFounder, Relay, Reviewer};
        let sidecars = &self.sidecar_endpoints;
        let (policy, broker, relay, reviewer, qa) = tokio::join!(
            self.relay_policy(),
            tokio::time::timeout(POLICY_TIMEOUT, self.broker.ping()),
            self.accepts_claims(Relay, &sidecars.relay, "relay.ping"),
            self.accepts_claims(Reviewer, &sidecars.reviewer, "reviewer.ping"),
            async {
                self.config.visual_qa.is_disabled()
                    || self
                        .accepts_claims(QaFounder, &sidecars.qa_founder, "qa.ping")
                        .await
            },
        );
        let policy = policy.map_err(|error| {
            warn!(%error, "foreman-relayd did not confirm its workflow policy");
            Refusal::RelayPolicyUnavailable
        })?;
        let pr_only = self.config.disable_auto_merge && policy.pr_only;
        let (_, policy) = policy
            .workflows
            .into_iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(repo))
            .ok_or(Refusal::PublicationDisabled)?;
        let Ok(Ok(broker)) = broker else {
            return Err(Refusal::BrokerNotReady);
        };
        let mut app_repos = broker.workflow_app_repos().into_iter();
        if !broker.ping.workflow_claims_supported {
            Err(Refusal::BrokerNotReady)
        } else if !app_repos.any(|name| name.eq_ignore_ascii_case(repo)) {
            Err(Refusal::WorkflowAppMissing)
        } else if !relay {
            Err(Refusal::RelayNotReady)
        } else if !reviewer {
            Err(Refusal::ReviewerNotReady)
        } else if !qa {
            Err(Refusal::QaNotReady)
        } else {
            Ok(HostWorkflows { policy, pr_only })
        }
    }

    /// Decides the grants for each lane of a launch from its issue's `touches`. Contacts no
    /// sidecar unless one of them names a workflow file.
    pub(crate) async fn request_workflows(
        &self,
        repo: &str,
        touches: Vec<Vec<String>>,
    ) -> Vec<WorkflowScope> {
        let requests: Vec<_> = touches.into_iter().map(requested_paths).collect();
        let host = if requests.iter().any(|(paths, _)| !paths.is_empty()) {
            Box::pin(self.host_workflows(repo)).await
        } else {
            Err(Refusal::PublicationDisabled)
        };
        requests
            .into_iter()
            .map(|(paths, mut scope)| {
                let paths = paths.into_iter();
                scope.settle(paths.map(|path| (path, WorkflowTier::Tier2PrOnly)), &host);
                scope
            })
            .collect()
    }

    /// Narrows the grants stored on `lane` to what the host allows now, and records the decision
    /// before any capability carries it. `launch` holds the refusals of the lane's launch.
    pub(crate) async fn narrow_workflows(
        &self,
        lane: &LaneRecord,
        attempt_id: Uuid,
        launch: Option<WorkflowScope>,
    ) -> ForemandResult<Vec<WorkflowFileGrant>> {
        let mut requested = launch.unwrap_or_default();
        requested.granted.clear();
        if !lane.workflow_grants.is_empty() {
            let host = Box::pin(self.host_workflows(&lane.repo)).await;
            let stored = lane.workflow_grants.iter();
            requested.settle(stored.map(|grant| (grant.path.clone(), grant.tier)), &host);
        }
        if requested.granted.is_empty() && requested.refused.is_empty() {
            return Ok(Vec::new());
        }
        Box::pin(self.emit_event(WatchEvent::WorkflowScopeDecided {
            repo: lane.repo.clone(),
            issue: lane.issue,
            attempt_id,
            granted: requested.granted.clone(),
            refused: requested.refused,
            reason: requested.reason,
            ts_unix: self.clock.now_unix(),
        }))
        .await?;
        Ok(requested.granted)
    }
}

#[cfg(test)]
mod tests {
    use foreman_protocol::WorkflowTier::{Tier1SafeCi as T1, Tier2PrOnly as T2};

    use super::*;

    fn workflow(name: &str) -> String {
        format!("{WORKFLOWS_DIR}{name}")
    }

    #[test]
    fn a_tier_never_exceeds_the_host_policy_or_the_stored_grant() {
        use Refusal::{PathDenied, PathNotAllowed, Tier2RequiresPrOnly, TierRaised};
        let all = |names: &[&str]| names.iter().map(|name| workflow(name)).collect();
        let policy = RelayWorkflowRepoPolicy {
            allow_tier1: all(&["one.yml", "both.yml", "denied.yml"]),
            allow_tier2: all(&["two.yml", "both.yml", "denied.yml"]),
            deny: all(&["DENIED.yml"]),
        };
        let mut host = HostWorkflows {
            policy,
            pr_only: false,
        };
        for (name, ceiling, pr_only, expected) in [
            ("one.yml", T2, false, Ok(T1)),
            ("both.yml", T2, true, Ok(T1)),
            ("two.yml", T2, true, Ok(T2)),
            ("two.yml", T2, false, Err(Tier2RequiresPrOnly)),
            ("two.yml", T1, true, Err(TierRaised)),
            ("denied.yml", T2, true, Err(PathDenied)),
            ("ONE.yml", T2, true, Err(PathNotAllowed)),
            ("other.yml", T2, true, Err(PathNotAllowed)),
        ] {
            host.pr_only = pr_only;
            let tier = host.tier(&workflow(name), ceiling);
            assert_eq!(tier, expected, "{name} {ceiling:?} {pr_only}");
        }
    }

    #[test]
    fn only_exact_unique_workflow_files_can_be_requested() {
        let names = "*.yml ../ci.yml ci.json ci.yml#job.yml ci.yml#jobs ci.yml#x.yaml nested/ci.yml {a,b}.yml";
        let invalid: Vec<_> = names.split(' ').map(workflow).collect();
        let valid = ["b.yml", "a.yaml", "b.yml"].map(workflow);
        let touches = valid.into_iter().chain(invalid.clone());
        let (paths, scope) = requested_paths(touches.collect());
        assert_eq!(paths, [workflow("a.yaml"), workflow("b.yml")].into());
        let refused = scope.refused.into_iter().map(|row| (row.path, row.reason));
        let expected = invalid.into_iter().map(|path| (path, Refusal::InvalidPath));
        assert!(refused.eq(expected));

        for count in [MAX_WORKFLOW_GRANTS, MAX_WORKFLOW_GRANTS + 1] {
            let touches = (0..count).map(|n| workflow(&format!("{n}.yml")));
            let (paths, scope) = requested_paths(touches.collect());
            assert_eq!(paths.is_empty(), count > MAX_WORKFLOW_GRANTS);
            assert_eq!(paths.len() + scope.refused.len(), count);
        }
    }
}
