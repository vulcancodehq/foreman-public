use std::collections::VecDeque;
use std::sync::{MutexGuard, PoisonError};

use foreman_github::{GitHubError, RequestOptions};
use foreman_ipc::lane_account_for_role;
use foreman_protocol::{
    CapClaims, CapabilityAudience, ExpectedBinding, PeerRole, RpcError, is_issue_branch,
};
use foreman_qa::{QaError, QaResult};
use secrecy::{ExposeSecret, SecretString};
use serde::Deserialize;
use serde_json::Value;

use super::{QadService, map_qa, rpc_err};
use crate::config::validate_repo_slug;
use crate::rpc::{ERR_FORBIDDEN, ERR_INVALID_PARAMS};

const MAX_VERIFIED_PULLS: usize = 512;

pub(super) enum Caller {
    Founder,
    Lane(CapClaims),
}

#[derive(Clone, Copy)]
pub(super) struct PullTarget<'a> {
    repo: &'a str,
    pr: u64,
    named_head: &'a str,
}

impl<'a> PullTarget<'a> {
    pub(super) const fn new(repo: &'a str, pr: u64, named_head: &'a str) -> Self {
        Self {
            repo,
            pr,
            named_head,
        }
    }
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
                && known.head.eq_ignore_ascii_case(target.named_head)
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

fn not_owned() -> RpcError {
    rpc_err(
        ERR_FORBIDDEN,
        "the pull request does not belong to the issue of this lane",
    )
}

fn take_capability(params: &mut Value) -> Result<SecretString, RpcError> {
    match params
        .as_object_mut()
        .and_then(|params| params.remove("capability"))
    {
        None => Ok(SecretString::default()),
        Some(Value::String(token)) => Ok(SecretString::from(token)),
        Some(_) => Err(rpc_err(ERR_INVALID_PARAMS, "`capability` must be a string")),
    }
}

impl QadService {
    pub(super) async fn authenticate(
        &self,
        role: Option<PeerRole>,
        params: &mut Value,
    ) -> Result<Caller, RpcError> {
        let capability = take_capability(params)?;
        if role == Some(PeerRole::Founder) {
            return Ok(Caller::Founder);
        }
        let account = lane_account_for_role(role)
            .ok_or_else(|| rpc_err(ERR_FORBIDDEN, "caller not authorized for foreman-qad"))?;
        let repo = params
            .get("repo")
            .and_then(Value::as_str)
            .ok_or_else(|| rpc_err(ERR_INVALID_PARAMS, "`repo` must be a string"))?;
        let repo = validate_repo_slug(repo)
            .map_err(|error| rpc_err(ERR_INVALID_PARAMS, error.to_string()))?;
        let binding = ExpectedBinding::Repo {
            aud: CapabilityAudience::Relay,
            repo: &repo,
            account,
        };
        self.capabilities
            .verify(capability.expose_secret(), binding)
            .await
            .map(Caller::Lane)
    }

    pub(super) async fn authorize_pull(
        &self,
        caller: &Caller,
        target: PullTarget<'_>,
        token: &SecretString,
    ) -> Result<(), RpcError> {
        if let Caller::Lane(claims) = caller
            && self.verified_pulls().confirms(target, claims.issue)
        {
            return Ok(());
        }
        self.authorize_live_pull(caller, target, token).await
    }

    pub(super) async fn authorize_live_pull(
        &self,
        caller: &Caller,
        target: PullTarget<'_>,
        token: &SecretString,
    ) -> Result<(), RpcError> {
        #[derive(Deserialize)]
        struct Repo {
            full_name: String,
        }
        #[derive(Deserialize)]
        struct Head {
            sha: String,
            #[serde(rename = "ref")]
            branch: String,
            /// `null` once a fork is deleted.
            repo: Option<Repo>,
        }
        #[derive(Deserialize)]
        struct Base {
            repo: Repo,
        }
        #[derive(Deserialize)]
        struct Pull {
            head: Head,
            base: Base,
        }

        let Caller::Lane(claims) = caller else {
            return Ok(());
        };
        let observations_before = self.verified_pulls().observations;
        let PullTarget { repo, pr, .. } = target;
        let Pull { head, base }: Pull = self
            .github
            .get(
                token,
                &format!("/repos/{repo}/pulls/{pr}"),
                RequestOptions::default(),
            )
            .await
            .map_err(|error| match error.root_cause() {
                GitHubError::NotFound { .. } => not_owned(),
                _ => map_qa(error.into()),
            })?;
        let is_same_repository = head
            .repo
            .is_some_and(|repo| repo.full_name.eq_ignore_ascii_case(&base.repo.full_name));
        if !is_same_repository || !is_issue_branch(&head.branch, claims.issue) {
            self.observe_head(repo, pr, &head.sha);
            return Err(rpc_err(
                ERR_FORBIDDEN,
                format!(
                    "the pull request does not belong to the issue of this lane; its head must be a branch of this repository named <type>/<issue>-<slug>, for example feat/{}-short-name",
                    claims.issue
                ),
            ));
        }
        let is_current = head.sha.eq_ignore_ascii_case(target.named_head);
        let verified = VerifiedPull {
            repo: repo.to_owned(),
            pr,
            head: head.sha,
            issue: claims.issue,
        };
        self.verified_pulls().confirm(verified, observations_before);
        if is_current {
            Ok(())
        } else {
            Err(rpc_err(
                ERR_FORBIDDEN,
                format!("PR #{pr} no longer has the requested head"),
            ))
        }
    }

    fn verified_pulls(&self) -> MutexGuard<'_, VerifiedPulls> {
        self.verified_pulls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn observe_head(&self, repo: &str, pr: u64, head: &str) {
        self.verified_pulls().observe(repo, pr, head);
    }

    pub(super) fn observe_publication<T>(&self, target: PullTarget<'_>, result: &QaResult<T>) {
        let head = match result {
            Err(QaError::StaleHead { observed, .. }) => observed,
            _ => target.named_head,
        };
        self.observe_head(target.repo, target.pr, head);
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

    #[test]
    fn confirmed_owners_are_bounded_and_match_the_named_head() {
        let mut known = VerifiedPulls::default();
        for pr in 1..=MAX_VERIFIED_PULLS as u64 + 1 {
            for repo in ["acme/app", "ACME/app"] {
                known.confirm(pull(repo, pr, "ab"), known.observations);
            }
        }
        for (pr, head, issue, confirmed) in [
            (1, "ab", 7, false),
            (2, "AB", 7, true),
            (2, "cd", 7, false),
            (2, "ab", 8, false),
        ] {
            assert_eq!(
                known.confirms(PullTarget::new("Acme/App", pr, head), issue),
                confirmed,
                "{pr} {head} {issue}"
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
                    known.confirms(PullTarget::new("acme/app", 1, head), 7),
                    trusted == Some(head),
                    "{first} {second} {third}: {head}"
                );
            }
            assert!(known.confirms(PullTarget::new("acme/other", 1, "old"), 7));
            known.confirm(pull("acme/app", 1, "new"), known.observations);
            assert!(known.confirms(PullTarget::new("acme/app", 1, "new"), 7));
        }
    }
}
