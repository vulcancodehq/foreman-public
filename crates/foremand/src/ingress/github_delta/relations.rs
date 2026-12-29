use foreman_git::RepoSlug;
use foreman_protocol::IssueRelationKind;
use foreman_store::IssueRelation;
use tokio::task::JoinSet;
use tracing::warn;

use crate::error::{ForemandError, ForemandResult};
use crate::ingress::sync::stops_sync;

use super::{GitHubDeltaClient, HydratedRelations, WireNumber, build_query_path};

const RELATION_FETCH_CONCURRENCY: usize = 8;

type RelationPages = ForemandResult<(Vec<WireNumber>, bool)>;

impl GitHubDeltaClient {
    pub(super) async fn hydrate_relations(
        &self,
        slug: &RepoSlug,
        open_issues: &[u64],
    ) -> ForemandResult<HydratedRelations> {
        let root = format!("/repos/{}/{}/issues", slug.owner(), slug.name());
        let page_size = self.page_size.to_string();
        hydrate_relations(slug, open_issues, |issue, kind| {
            let client = self.clone();
            let slug = slug.clone();
            let page_size = page_size.clone();
            let suffix = match kind {
                IssueRelationKind::SubIssue => "sub_issues",
                IssueRelationKind::BlockedBy => "dependencies/blocked_by",
            };
            let base = format!("{root}/{issue}/{suffix}");
            async move {
                client
                    .fetch_paginated::<WireNumber>(&slug, |page| {
                        build_query_path(
                            &base,
                            &[("per_page", &page_size), ("page", &page.to_string())],
                        )
                    })
                    .await
            }
        })
        .await
    }
}

async fn hydrate_relations<F>(
    slug: &RepoSlug,
    open_issues: &[u64],
    fetch_pages: impl Fn(u64, IssueRelationKind) -> F,
) -> ForemandResult<HydratedRelations>
where
    F: Future<Output = RelationPages> + Send + 'static,
{
    let mut requests = open_issues.iter().flat_map(|&issue| {
        [
            (issue, IssueRelationKind::SubIssue),
            (issue, IssueRelationKind::BlockedBy),
        ]
    });
    let mut fetch = JoinSet::new();
    let mut hydrated = HydratedRelations::complete(Vec::new());
    loop {
        for (issue, kind) in requests
            .by_ref()
            .take(RELATION_FETCH_CONCURRENCY - fetch.len())
        {
            let pages = fetch_pages(issue, kind);
            fetch.spawn(async move { (issue, kind, pages.await) });
        }
        let Some(joined) = fetch.join_next().await else {
            break;
        };
        let (issue, kind, result) = joined
            .map_err(|err| ForemandError::TaskJoin(format!("issue relation fetch: {err}")))?;
        let complete = match kind {
            IssueRelationKind::SubIssue => &mut hydrated.completeness.sub_issues_complete,
            IssueRelationKind::BlockedBy => &mut hydrated.completeness.blocked_by_complete,
        };
        match result {
            Ok((rows, truncated)) => {
                *complete &= !truncated;
                hydrated
                    .relations
                    .extend(rows.into_iter().map(|r| IssueRelation {
                        parent_or_blocked: issue,
                        child_or_blocker: r.number,
                        kind,
                    }));
            }
            Err(err) if stops_sync(&err) => {
                fetch.shutdown().await;
                return Err(err);
            }
            Err(err) => {
                *complete = false;
                warn!(repo = %slug.as_str(), issue, %kind, error = %err, "issue relation fetch failed");
            }
        }
    }
    hydrated.relations.sort_unstable_by_key(|r| {
        (
            r.parent_or_blocked,
            r.kind == IssueRelationKind::BlockedBy,
            r.child_or_blocker,
        )
    });
    Ok(hydrated)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::Duration;

    use foreman_github::{GitHubError, Priority, RateLimitBucket, RateLimitReason};
    use foreman_store::test_support::make_relation;
    use tokio::sync::{mpsc, oneshot};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;

    use super::*;
    use IssueRelationKind::{BlockedBy, SubIssue};

    type Request = (u64, IssueRelationKind);
    type Reply = oneshot::Sender<RelationPages>;

    fn gate_requests(
        issues: &'static [u64],
    ) -> (
        JoinHandle<ForemandResult<HydratedRelations>>,
        mpsc::UnboundedReceiver<(Request, Reply)>,
    ) {
        let (started, requests) = mpsc::unbounded_channel();
        let task = tokio::spawn(async move {
            let slug = RepoSlug::parse("acme/app").unwrap();
            hydrate_relations(&slug, issues, |issue, kind| {
                let started = started.clone();
                async move {
                    let (reply, result) = oneshot::channel();
                    started.send(((issue, kind), reply)).unwrap();
                    result.await.unwrap()
                }
            })
            .await
        });
        (task, requests)
    }

    async fn receive_requests(
        requests: &mut mpsc::UnboundedReceiver<(Request, Reply)>,
        count: usize,
    ) -> HashMap<Request, Reply> {
        let mut replies = HashMap::new();
        for _ in 0..count {
            let (request, reply) = timeout(Duration::from_secs(1), requests.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(replies.insert(request, reply).is_none());
        }
        replies
    }

    #[tokio::test(start_paused = true)]
    async fn relation_hydration_bounds_concurrency_and_orders_partial_results() {
        for (kind, partial) in [
            (
                SubIssue,
                Err(GitHubError::NotFound {
                    message: "missing".into(),
                }
                .into()),
            ),
            (BlockedBy, Ok((vec![WireNumber { number: 31 }], true))),
        ] {
            let (task, mut requests) = gate_requests(&[5, 3, 7, 9, 11]);
            let mut replies = receive_requests(&mut requests, RELATION_FETCH_CONCURRENCY).await;
            assert!(
                timeout(Duration::from_secs(1), requests.recv())
                    .await
                    .is_err()
            );

            replies
                .remove(&(5, SubIssue))
                .unwrap()
                .send(Ok((
                    vec![WireNumber { number: 52 }, WireNumber { number: 51 }],
                    false,
                )))
                .unwrap();
            replies.remove(&(3, kind)).unwrap().send(partial).unwrap();
            if let Some(reply) = replies.remove(&(3, BlockedBy)) {
                reply
                    .send(Ok((vec![WireNumber { number: 31 }], false)))
                    .unwrap();
            }
            for reply in replies.into_values() {
                reply.send(Ok((Vec::new(), false))).unwrap();
            }
            for reply in receive_requests(&mut requests, 2).await.into_values() {
                reply.send(Ok((Vec::new(), false))).unwrap();
            }

            let hydrated = task.await.unwrap().unwrap();
            assert_eq!(hydrated.completeness.sub_issues_complete, kind != SubIssue);
            assert_eq!(hydrated.completeness.blocked_by_complete, kind != BlockedBy);
            assert_eq!(
                hydrated.relations,
                [
                    make_relation(3, 31, BlockedBy),
                    make_relation(5, 51, SubIssue),
                    make_relation(5, 52, SubIssue),
                ]
            );
        }
    }

    #[tokio::test(start_paused = true)]
    async fn relation_hydration_cancels_outstanding_requests_when_no_request_can_succeed() {
        let retry_at = chrono::DateTime::from_timestamp(1_000, 0).unwrap();
        for error in [
            GitHubError::Unauthorized {
                message: "expired".into(),
            },
            GitHubError::RateLimited {
                bucket: RateLimitBucket::Core,
                priority: Priority::Background,
                retry_at,
                reason: RateLimitReason::PrimaryExhausted,
            },
            GitHubError::SecondaryRateLimited {
                bucket: RateLimitBucket::Core,
                retry_after: Duration::from_secs(60),
                retry_at,
            },
        ] {
            let error = ForemandError::from(error);
            let expected = error.to_string();
            let (task, mut requests) = gate_requests(&[1, 2, 3, 4, 5]);
            let mut replies = receive_requests(&mut requests, RELATION_FETCH_CONCURRENCY).await;
            let reply = replies.remove(&(2, BlockedBy)).unwrap();
            reply.send(Err(error)).unwrap();
            let ended = timeout(Duration::from_secs(1), task).await.unwrap();
            assert_eq!(ended.unwrap().unwrap_err().to_string(), expected);
            assert!(replies.values().all(Reply::is_closed));
            assert!(requests.recv().await.is_none());
        }
    }
}
