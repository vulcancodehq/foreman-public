//! Authorizes lane callers by capability and by ownership of the pull request or job they name.

use std::collections::VecDeque;
use std::sync::{MutexGuard, PoisonError};

use foreman_github::GitHubError;
use foreman_ipc::lane_account_for_role;
use foreman_protocol::{
    CapClaims, CapabilityAudience, ExpectedBinding, LaneAccount, PeerRole, RpcError,
    is_issue_branch,
};
use secrecy::{ExposeSecret, SecretString};
use serde_json::Value;
use uuid::Uuid;

use super::ReviewerService;
use crate::rpc::{
    ERR_BROKER_ERROR, ERR_FORBIDDEN, ERR_GITHUB_ERROR, ERR_INTERNAL, ERR_INVALID_PARAMS,
    ERR_STALE_PR, ReviewerOp,
};
use crate::store::JobOrigin;

const MAX_VERIFIED_PULLS: usize = 512;

pub(super) enum Caller {
    Founder,
    Lane {
        account: LaneAccount,
        capability: SecretString,
    },
}

impl Caller {
    /// Takes `capability` out of the `params` of an `op` that accepts one, before strict parsing.
    pub(super) fn from_request(
        role: PeerRole,
        op: ReviewerOp,
        params: &mut Value,
    ) -> Result<Self, RpcError> {
        let capability = match params
            .as_object_mut()
            .filter(|_| op.accepts_capability())
            .and_then(|params| params.remove("capability"))
        {
            None => SecretString::default(),
            Some(Value::String(token)) => SecretString::from(token),
            Some(_) => {
                return Err(RpcError::new(
                    ERR_INVALID_PARAMS,
                    "`capability` must be a string",
                ));
            }
        };
        match (role, lane_account_for_role(Some(role))) {
            (PeerRole::Founder, _) => Ok(Self::Founder),
            (_, Some(account)) => Ok(Self::Lane {
                account,
                capability,
            }),
            _ => Err(RpcError::new(
                ERR_FORBIDDEN,
                "caller not authorized for foreman-reviewerd",
            )),
        }
    }
}

impl Caller {
    /// Refuses a lane that names the lane of a job, because its capability already does.
    pub(super) fn check_hint(
        &self,
        issue: Option<u64>,
        attempt_id: Option<Uuid>,
    ) -> Result<(), RpcError> {
        if matches!(self, Self::Lane { .. }) && (issue.is_some() || attempt_id.is_some()) {
            return Err(RpcError::new(
                ERR_FORBIDDEN,
                "`corr_issue` and `corr_attempt_id` are founder-only",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy)]
pub(super) struct PullTarget<'a> {
    pub repo: &'a str,
    pub pr: u64,
    /// The head that the caller says the pull request has.
    pub head: Option<&'a str>,
}

struct JobScope {
    repo: String,
    pr: u64,
    origin_issue: Option<u64>,
}

struct VerifiedPull {
    repo: String,
    pr: u64,
    head: String,
    issue: u64,
}

impl VerifiedPull {
    fn is(&self, repo: &str, pr: u64) -> bool {
        self.pr == pr && self.repo.eq_ignore_ascii_case(repo)
    }
}

/// The current head of each pull request whose issue GitHub confirmed, oldest first.
#[derive(Default)]
pub(super) struct VerifiedPulls {
    pulls: VecDeque<VerifiedPull>,
    observations: u64,
}

impl VerifiedPulls {
    fn confirms(&self, target: PullTarget<'_>, issue: u64) -> bool {
        self.pulls.iter().any(|known| {
            known.issue == issue
                && known.is(target.repo, target.pr)
                && target
                    .head
                    .is_none_or(|head| known.head.eq_ignore_ascii_case(head))
        })
    }

    fn observe(&mut self, repo: &str, pr: u64, head: &str) {
        self.observations += 1;
        self.pulls
            .retain(|known| !known.is(repo, pr) || known.head.eq_ignore_ascii_case(head));
    }

    fn confirm(&mut self, pull: VerifiedPull, observations_before: u64) {
        let overlapped_another_read = self.observations != observations_before;
        self.observe(&pull.repo, pull.pr, &pull.head);
        if overlapped_another_read {
            return;
        }
        self.pulls.retain(|known| !known.is(&pull.repo, pull.pr));
        if self.pulls.len() == MAX_VERIFIED_PULLS {
            self.pulls.pop_front();
        }
        self.pulls.push_back(pull);
    }
}

fn not_owned(what: &str) -> RpcError {
    RpcError::new(
        ERR_FORBIDDEN,
        format!("the {what} does not belong to the issue of this lane"),
    )
}

fn foreign_pull(issue: u64) -> RpcError {
    RpcError::new(
        ERR_FORBIDDEN,
        format!(
            "the pull request does not belong to the issue of this lane; its head must be a branch of this repository named <type>/<issue>-<slug>, for example feat/{issue}-short-name"
        ),
    )
}

impl ReviewerService {
    /// Refuses a lane that does not own `target`. Returns the lane as the origin of a job that the
    /// call admits, or `None` for the founder.
    pub(super) async fn authorize_pull(
        &self,
        caller: &Caller,
        target: PullTarget<'_>,
    ) -> Result<Option<JobOrigin>, RpcError> {
        let Caller::Lane {
            account,
            capability,
        } = caller
        else {
            return Ok(None);
        };
        let binding = ExpectedBinding::Repo {
            aud: CapabilityAudience::Relay,
            repo: target.repo,
            account: *account,
        };
        let claims = self
            .capabilities
            .verify(capability.expose_secret(), binding)
            .await?;
        self.verify_pull_owner(&claims, target).await?;
        Ok(Some(JobOrigin::from(&claims)))
    }

    /// Refuses a lane whose issue does not own the job, before the caller reads, awaits or cancels
    /// it.
    pub(super) async fn authorize_job(
        &self,
        caller: &Caller,
        job_id: &str,
    ) -> Result<(), RpcError> {
        let Caller::Lane {
            account,
            capability,
        } = caller
        else {
            return Ok(());
        };
        let binding = ExpectedBinding::Peer {
            aud: CapabilityAudience::Relay,
            account: *account,
        };
        let claims = self
            .capabilities
            .verify(capability.expose_secret(), binding)
            .await?;
        let job = self.job_scope(job_id).await?;
        if !claims.repo.eq_ignore_ascii_case(&job.repo) {
            return Err(not_owned("job"));
        }
        match job.origin_issue {
            Some(issue) if issue == claims.issue => Ok(()),
            Some(_) => Err(not_owned("job")),
            None => {
                let target = PullTarget {
                    repo: &job.repo,
                    pr: job.pr,
                    head: None,
                };
                self.verify_pull_owner(&claims, target).await
            }
        }
    }

    async fn job_scope(&self, job_id: &str) -> Result<JobScope, RpcError> {
        let active = self
            .active_jobs
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(job_id)
            .map(|handle| JobScope {
                repo: handle.repo.clone(),
                pr: handle.pr,
                origin_issue: handle.origin.as_ref().map(|origin| origin.issue),
            });
        if let Some(scope) = active {
            return Ok(scope);
        }
        let job = self.load_job(job_id).await?;
        Ok(JobScope {
            repo: job.repo,
            pr: job.pr_number,
            origin_issue: job.origin.map(|origin| origin.issue),
        })
    }

    async fn verify_pull_owner(
        &self,
        claims: &CapClaims,
        target: PullTarget<'_>,
    ) -> Result<(), RpcError> {
        if self.is_known_owner(claims.issue, target).await? {
            return Ok(());
        }
        let observations_before = self.verified_pulls().observations;
        let token = self
            .broker
            .reviewer_token(target.repo)
            .await
            .map_err(|error| RpcError::new(ERR_BROKER_ERROR, error.to_string()))?;
        let pull = self
            .fetch_pull_head(&token.token, target.repo, target.pr)
            .await
            .map_err(|error| match error.root_cause() {
                GitHubError::NotFound { .. } => not_owned("pull request"),
                _ => RpcError::new(ERR_GITHUB_ERROR, error.to_string()),
            })?;
        if pull.is_cross_repository || !is_issue_branch(&pull.branch, claims.issue) {
            self.observe_pull_head(target.repo, target.pr, &pull.sha);
            return Err(foreign_pull(claims.issue));
        }
        let is_stale = target
            .head
            .is_some_and(|head| !head.eq_ignore_ascii_case(&pull.sha));
        let verified = VerifiedPull {
            repo: target.repo.to_owned(),
            pr: target.pr,
            head: pull.sha,
            issue: claims.issue,
        };
        self.verified_pulls().confirm(verified, observations_before);
        if is_stale {
            return Err(RpcError::new(
                ERR_STALE_PR,
                format!("PR #{} no longer has the requested head", target.pr),
            ));
        }
        Ok(())
    }

    fn verified_pulls(&self) -> MutexGuard<'_, VerifiedPulls> {
        self.verified_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    /// Every read of a pull request reports its head here, so that a displaced head is not trusted.
    pub(super) fn observe_pull_head(&self, repo: &str, pr: u64, head: &str) {
        self.verified_pulls().observe(repo, pr, head);
    }

    async fn is_known_owner(&self, issue: u64, target: PullTarget<'_>) -> Result<bool, RpcError> {
        let confirmed = self.verified_pulls().confirms(target, issue);
        if confirmed || target.head.is_some() {
            return Ok(confirmed);
        }
        self.store
            .has_job_from_issue((target.repo, target.pr), issue)
            .await
            .map_err(|error| RpcError::new(ERR_INTERNAL, error.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pull(repo: &str, pr: u64, head: &str) -> VerifiedPull {
        VerifiedPull {
            repo: repo.to_owned(),
            pr,
            head: head.to_owned(),
            issue: 7,
        }
    }

    fn target(pr: u64, head: Option<&str>) -> PullTarget<'_> {
        PullTarget {
            repo: "Acme/App",
            pr,
            head,
        }
    }

    #[test]
    fn confirmed_owners_are_bounded_and_match_the_named_head() {
        let mut known = VerifiedPulls::default();
        for pr in 1..=MAX_VERIFIED_PULLS as u64 + 1 {
            for repo in ["acme/app", "ACME/app"] {
                known.confirm(pull(repo, pr, "ab"), known.observations);
            }
        }
        for (pr, head, issue, confirmed) in [
            (1, None, 7, false),
            (2, None, 7, true),
            (2, Some("AB"), 7, true),
            (2, Some("cd"), 7, false),
            (2, Some("ab"), 8, false),
        ] {
            assert_eq!(
                known.confirms(target(pr, head), issue),
                confirmed,
                "{pr} {head:?} {issue}"
            );
        }
        assert_eq!(known.pulls.len(), MAX_VERIFIED_PULLS);
    }

    #[test]
    fn overlapping_lookups_never_bring_a_displaced_head_back() {
        for (first, second, third, trusted) in [
            ("new", "old", "old", None),
            ("old", "new", "new", None),
            ("new", "new", "old", None),
            ("new", "new", "new", Some("new")),
        ] {
            let mut known = VerifiedPulls::default();
            known.confirm(pull("acme/other", 1, "old"), 0);
            let before = known.observations;
            for head in [first, second, third] {
                known.confirm(pull("acme/app", 1, head), before);
            }
            for head in ["old", "new"] {
                assert_eq!(
                    known.confirms(target(1, Some(head)), 7),
                    trusted == Some(head),
                    "{first} {second} {third}: {head}"
                );
            }
            let other = PullTarget {
                repo: "acme/other",
                ..target(1, Some("old"))
            };
            assert!(known.confirms(other, 7));
            known.confirm(pull("acme/app", 1, "new"), known.observations);
            assert!(known.confirms(target(1, Some("new")), 7));
        }
    }
}
