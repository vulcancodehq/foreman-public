use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use foreman_contract::snapshot::{IssueState, is_local_blocker};
use foreman_git::RepoSlug;
use foreman_protocol::{
    LaneAccount, LaunchQueueCancelParams, LaunchQueueCancelResult, LaunchQueueParams,
    LaunchQueueResult, WatchEvent,
};
use tokio::sync::{Mutex, watch};
use tracing::warn;

use crate::core::LoadedRepoState;
use crate::error::{ForemandError, ForemandResult};
use crate::tracker_body::branch_issue;

use super::{LaneLifecycle, LaunchRequest, conflict};

type QueueKey = (String, u64);

#[derive(Default)]
pub(crate) struct QueuedLaunchQueue {
    entries: Mutex<BTreeMap<QueueKey, Arc<QueueEntry>>>,
}

struct QueueEntry {
    review: QueueReview,
    phase: Mutex<Phase>,
}

enum Phase {
    Waiting,
    Publishing(WatchEvent),
}

pub(super) struct QueueReview {
    blocker: u64,
    running: BTreeSet<u64>,
    open_prs: BTreeSet<u64>,
}

impl QueueReview {
    pub(super) fn validate(&self, state: &LoadedRepoState) -> ForemandResult<()> {
        if let Some(issue) = state
            .lanes
            .iter()
            .filter(|lane| lane.state.is_live() && !self.covers(lane.issue))
            .map(|lane| lane.issue)
            .min()
        {
            return Err(conflict(format!("lane #{issue} started after review")));
        }
        if let Some(pr) = state.pulls.iter().find(|pr| {
            pr.state.eq_ignore_ascii_case("open")
                && !self.open_prs.contains(&pr.number)
                && if pr.closing_issues.is_empty() {
                    !branch_issue(&pr.branch).is_some_and(|issue| self.covers(issue))
                } else {
                    !pr.closing_issues.iter().all(|&issue| self.covers(issue))
                }
        }) {
            return Err(conflict(format!("PR #{} opened after review", pr.number)));
        }
        Ok(())
    }

    fn covers(&self, issue: u64) -> bool {
        issue == self.blocker || self.running.contains(&issue)
    }
}

impl QueuedLaunchQueue {
    pub(crate) async fn enqueue(
        &self,
        lifecycle: &LaneLifecycle,
        params: LaunchQueueParams,
    ) -> ForemandResult<LaunchQueueResult> {
        let key = queue_key(&params.repo, params.issue)?;
        if params.blocker == 0 || params.blocker == params.issue {
            return Err(ForemandError::InvalidParams(
                "blocker must be a different positive issue".into(),
            ));
        }
        let review = QueueReview {
            blocker: params.blocker,
            running: params.reviewed_running,
            open_prs: params.reviewed_open_prs,
        };
        let (record, state) = lifecycle.load_admission_state(&key.0).await?;
        let snapshot = state.build_snapshot(&record);
        let issue = snapshot
            .issues
            .iter()
            .find(|issue| issue.number == key.1)
            .ok_or_else(|| conflict(format!("issue #{} is not open", key.1)))?;
        if let Some(reason) =
            lifecycle
                .core
                .excluded_issue_reason(&key.0, issue.number, &issue.labels, None)
        {
            return Err(ForemandError::OutsideGoal(reason));
        }
        let mut open = issue
            .blocked_by
            .iter()
            .filter(|blocker| blocker.state == IssueState::Open);
        if issue.blockers_complete == Some(false)
            || !open.next().is_some_and(|blocker| {
                blocker.number == params.blocker && is_local_blocker(blocker, &key.0)
            })
            || open.next().is_some()
        {
            return Err(conflict(format!(
                "#{} is not the only open local blocker of #{}",
                params.blocker, key.1
            )));
        }
        review.validate(&state)?;
        let mut entries = self.entries.lock().await;
        let replaced = editable_entry(entries.get(&key))?;
        if !params.dry_run {
            entries.insert(
                key,
                Arc::new(QueueEntry {
                    review,
                    phase: Mutex::new(Phase::Waiting),
                }),
            );
        }
        Ok(LaunchQueueResult {
            queued: true,
            replaced,
            dry_run: params.dry_run,
            issue: params.issue,
        })
    }

    pub(crate) async fn cancel(
        &self,
        params: LaunchQueueCancelParams,
    ) -> ForemandResult<LaunchQueueCancelResult> {
        let key = queue_key(&params.repo, params.issue)?;
        let mut entries = self.entries.lock().await;
        let cancelled = editable_entry(entries.get(&key))?;
        if !params.dry_run {
            entries.remove(&key);
        }
        Ok(LaunchQueueCancelResult {
            cancelled,
            dry_run: params.dry_run,
            issue: params.issue,
        })
    }

    pub(crate) async fn check_once(
        &self,
        lifecycle: &Arc<LaneLifecycle>,
        stop: &watch::Receiver<bool>,
    ) {
        let keys: Vec<_> = self.entries.lock().await.keys().cloned().collect();
        for key in keys {
            if *stop.borrow() {
                break;
            }
            if let Err(error) = self.advance(lifecycle, &key).await {
                warn!(repo = key.0, issue = key.1, %error, "queued launch reconciliation failed");
            }
        }
    }

    async fn advance(&self, lifecycle: &Arc<LaneLifecycle>, key: &QueueKey) -> ForemandResult<()> {
        let (entry, waiting) = {
            let entries = self.entries.lock().await;
            let Some(entry) = entries.get(key) else {
                return Ok(());
            };
            let Ok(phase) = entry.phase.try_lock() else {
                return Ok(());
            };
            (Arc::clone(entry), matches!(*phase, Phase::Waiting))
        };
        let ready = if waiting {
            let Some(ready) = probe_blocker(lifecycle, key, entry.review.blocker).await? else {
                return Ok(());
            };
            Some(ready)
        } else {
            None
        };
        let mut phase = {
            let entries = self.entries.lock().await;
            if !entries
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, &entry))
            {
                return Ok(());
            }
            let Ok(phase) = entry.phase.try_lock() else {
                return Ok(());
            };
            phase
        };
        if let (Phase::Waiting, Some(ready)) = (&*phase, ready) {
            let result = match ready {
                ReadyToLaunch::Cleared => launch(lifecycle, key, &entry.review).await,
                ReadyToLaunch::Refused(error) => Err(error),
            };
            if let Err(ForemandError::ConcurrencyLimit { message, .. }) = &result
                && matches!(
                    message.as_str(),
                    "host pressure is warn: pausing new lane launches"
                        | "host pressure is critical: pausing new lane launches"
                )
            {
                return Ok(());
            }
            *phase = Phase::Publishing(queue_event(
                key,
                entry.review.blocker,
                result,
                lifecycle.core.clock.now_unix(),
            ));
        }
        if let Phase::Publishing(event) = &*phase {
            lifecycle.core.emit_event(event.clone()).await?;
            self.entries.lock().await.remove(key);
        }
        Ok(())
    }
}

fn editable_entry(entry: Option<&Arc<QueueEntry>>) -> ForemandResult<bool> {
    let Some(entry) = entry else { return Ok(false) };
    if entry
        .phase
        .try_lock()
        .is_ok_and(|phase| matches!(*phase, Phase::Waiting))
    {
        Ok(true)
    } else {
        Err(conflict("queued launch is in progress"))
    }
}

fn queue_key(repo: &str, issue: u64) -> ForemandResult<QueueKey> {
    if issue == 0 {
        return Err(ForemandError::InvalidParams(
            "issue must be positive".into(),
        ));
    }
    Ok((RepoSlug::parse(repo)?.canonical().to_string(), issue))
}

enum ReadyToLaunch {
    Cleared,
    Refused(ForemandError),
}

async fn probe_blocker(
    lifecycle: &LaneLifecycle,
    key: &QueueKey,
    blocker: u64,
) -> ForemandResult<Option<ReadyToLaunch>> {
    let (repo, state) = lifecycle.load_admission_state(&key.0).await?;
    let snapshot = state.build_snapshot(&repo);
    let Some(issue) = snapshot.issues.iter().find(|issue| issue.number == key.1) else {
        return Ok(Some(ReadyToLaunch::Refused(conflict(format!(
            "issue #{} is not open",
            key.1
        )))));
    };
    if let Some(reason) =
        lifecycle
            .core
            .excluded_issue_reason(&key.0, issue.number, &issue.labels, None)
    {
        return Ok(Some(ReadyToLaunch::Refused(ForemandError::OutsideGoal(
            reason,
        ))));
    }
    let relation = issue
        .blocked_by
        .iter()
        .find(|reason| reason.number == blocker && is_local_blocker(reason, &key.0));
    let Some(relation) = relation else {
        return Ok(Some(ReadyToLaunch::Refused(conflict(format!(
            "blocker #{blocker} relation is missing"
        )))));
    };
    if relation.state == IssueState::Open {
        return Ok(None);
    }
    match lifecycle
        .core
        .check_live_exclude_labels(&key.0, &[key.1], None)
        .await
    {
        Ok(()) => Ok(Some(ReadyToLaunch::Cleared)),
        Err(err @ ForemandError::OutsideGoal(_)) => Ok(Some(ReadyToLaunch::Refused(err))),
        Err(err) => Err(err),
    }
}

async fn launch(
    lifecycle: &Arc<LaneLifecycle>,
    key: &QueueKey,
    review: &QueueReview,
) -> ForemandResult<super::LaunchEntry> {
    let request = LaunchRequest {
        repo: key.0.clone(),
        issues: vec![key.1],
        account: LaneAccount::Primary,
        route: "default".to_owned(),
        dry_run: false,
        command: None,
        args: None,
        base_sha: None,
        env: BTreeMap::new(),
        goal: None,
    };
    lifecycle
        .launch_batch_with_review(request, Some(review))
        .await
        .and_then(|result| {
            result
                .launched
                .into_iter()
                .next()
                .ok_or_else(|| conflict("queued launch returned no lane"))
        })
}

fn queue_event(
    key: &QueueKey,
    blocker: u64,
    result: ForemandResult<super::LaunchEntry>,
    ts_unix: i64,
) -> WatchEvent {
    let (repo, issue) = (key.0.clone(), key.1);
    match result {
        Ok(lane) => WatchEvent::QueuedLaunchFired {
            repo,
            issue,
            blocker,
            pid: lane.pid,
            status: lane.state,
            ts_unix,
        },
        Err(error) => WatchEvent::QueuedLaunchHeld {
            repo,
            issue,
            blocker,
            reason: error.to_rpc_error().message,
            ts_unix,
        },
    }
}
