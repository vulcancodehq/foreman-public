use std::sync::OnceLock;

use foreman_contract::body::{ForemanBlockRead, read_foreman_block};
use foreman_protocol::{IssueRelationKind, MergeableLocal};
use foreman_store::tracker::IssueVersionWrite;
use foreman_store::{IssueRecord, IssueRelation, LateConflictDisarmRecord, PullRecord};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{
    GitHubGateway, LiveIssue, LivePull, PullWrite, body_conflict, github_step, store_issue,
    store_issue_checked,
};

use super::{has_label, is_open, load_repo, rearm_disarm::record_live_armed};

const MAX_LIVE_READS: usize = 3;

async fn load_issue(core: &DaemonCore, repo: &str, num: u64) -> ForemandResult<IssueRecord> {
    let _ = load_repo(core, repo).await?;
    core.store
        .get_issue(repo, num)
        .await?
        .ok_or_else(|| ForemandError::NotFound {
            entity: "issue",
            key: format!("{repo}#{num}"),
        })
}

pub(crate) fn apply_live_pull(pull: &mut PullRecord, live: &LivePull) {
    pull.state = live.state.clone();
    pull.draft = live.draft;
    pull.auto_merge = live.auto_merge;
    if !live.branch.is_empty() {
        pull.branch = live.branch.clone();
    }
    if !live.head_sha.is_empty() {
        if !pull.head_sha.eq_ignore_ascii_case(&live.head_sha) {
            pull.checks_json = "[]".to_owned();
        }
        pull.head_sha.clone_from(&live.head_sha);
    }
    if let Some(base_sha) = &live.base_sha {
        pull.base_sha.clone_from(base_sha);
    }
    if live.mergeable == foreman_protocol::MergeableLocal::Conflicting {
        pull.mergeable_local = live.mergeable;
    }
    pull.closing_issues = live.closing_issues.clone();
    pull.closing_issues.sort_unstable();
    pull.closing_issues.dedup();
    pull.updated_at = pull.updated_at.max(live.updated_at);
}

/// Loads an issue for a change to it. What GitHub returned is also stored, so that the change is
/// never projected from an older version than the one it was judged on. Refuses if GitHub keeps
/// returning another version than foremand holds.
pub(crate) async fn load_issue_for_write(
    core: &DaemonCore,
    repo: &str,
    num: u64,
    dry_run: bool,
) -> ForemandResult<(IssueRecord, Option<LiveIssue>)> {
    let _ = load_repo(core, repo).await?;
    if dry_run {
        let rec = load_issue(core, repo, num).await?;
        return Ok((rec, None));
    }
    let github = GitHubGateway::for_repo(core, repo)?;
    let mut tied = None;
    for _ in 0..MAX_LIVE_READS {
        let live = github.live_issue(num).await?;
        let issue = live.clone().into_record(repo, num);
        let write = core
            .store
            .store_issue_with_relations(
                issue.clone(),
                live_relations(repo, num, &live),
                tied.clone(),
            )
            .await?;
        match write {
            IssueVersionWrite::Stored(_) => return Ok((issue, Some(live))),
            IssueVersionWrite::Outdated(_) => {}
            IssueVersionWrite::Undecided(snapshot) => tied = Some(snapshot),
        }
    }
    Err(ForemandError::Conflict(format!(
        "GitHub did not return the version of {repo}#{num} that foremand holds; try again"
    )))
}

/// The blockers and sub-issues GitHub returned with an issue. Skips blockers in other repositories,
/// which foremand cannot store.
fn live_relations(repo: &str, num: u64, live: &LiveIssue) -> Vec<IssueRelation> {
    let blockers = live
        .blocked_by
        .iter()
        .filter(|(blocker_repo, _)| blocker_repo.eq_ignore_ascii_case(repo))
        .map(|&(_, blocker)| (blocker, IssueRelationKind::BlockedBy));
    let children = live
        .sub_issues
        .iter()
        .map(|child| (child.number, IssueRelationKind::SubIssue));
    blockers
        .chain(children)
        .map(|(related, kind)| IssueRelation {
            parent_or_blocked: num,
            child_or_blocker: related,
            kind,
        })
        .collect()
}

pub(crate) async fn load_pull_for_write_detailed(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    dry_run: bool,
) -> ForemandResult<Option<(PullRecord, Option<LivePull>)>> {
    let stored = core.store.get_pull(repo, pr).await?;
    if dry_run {
        return Ok(stored.map(|p| (p, None)));
    }
    let github = GitHubGateway::for_repo(core, repo)?;
    let live = match github.live_pull(pr).await {
        Ok(l) => l,
        Err(ForemandError::NotFound { .. }) => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut pull = stored.unwrap_or_else(|| PullRecord {
        repo: repo.to_owned(),
        number: pr,
        head_sha: live.head_sha.clone(),
        base_sha: String::new(),
        merge_base_sha: None,
        branch: live.branch.clone(),
        state: live.state.clone(),
        draft: live.draft,
        auto_merge: live.auto_merge,
        mergeable_local: MergeableLocal::Unknown,
        conflicting_files: None,
        checks_json: "[]".to_owned(),
        reviews_json: "[]".to_owned(),
        closing_issues: live.closing_issues.clone(),
        updated_at: live.updated_at,
    });
    apply_live_pull(&mut pull, &live);
    Ok(Some((pull, Some(live))))
}

/// Loads a PR for a change to it, with GitHub's time for the read, or 0 for a dry run. Hold the
/// returned PR lock until the change is stored.
pub(super) async fn lock_pull_for_write(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    dry_run: bool,
) -> ForemandResult<(OwnedMutexGuard<()>, Option<(PullRecord, i64)>)> {
    let guard = core.pr_lock(repo, pr).lock_owned().await;
    let stored = core.store.get_pull(repo, pr).await?;
    let Some((pull, live)) = load_pull_for_write_detailed(core, repo, pr, dry_run).await? else {
        return Ok((guard, None));
    };
    let read_at = live.as_ref().map_or(0, |live| live.updated_at);
    if let Some((stored, live)) = stored.zip(live) {
        core.confirm_head(&stored, &live.head_sha, read_at);
    }
    if !dry_run && is_open(&pull.state) && pull.auto_merge {
        record_live_armed(core, &pull, read_at, None).await?;
    }
    Ok((guard, Some((pull, read_at))))
}

/// Stores a change GitHub confirmed to `pull`, whose head GitHub returned at `read_at`. The caller
/// holds the PR lock from before that read. `held` is a late-conflict disarm this change made.
pub(super) async fn store_written_pull(
    core: &DaemonCore,
    pull: &mut PullRecord,
    read_at: i64,
    written: &PullWrite,
    held: Option<LateConflictDisarmRecord>,
) -> ForemandResult<()> {
    pull.updated_at = pull.updated_at.max(written.updated_at);
    core.store
        .upsert_pull_with_late_conflict(pull.clone(), held)
        .await?;
    core.record_head_observed(&pull.repo, pull.number, read_at);
    core.confirm_head(pull, &written.head_sha, written.updated_at);
    Ok(())
}

pub(crate) async fn load_pull_for_write(
    core: &DaemonCore,
    repo: &str,
    pr: u64,
    dry_run: bool,
) -> ForemandResult<Option<PullRecord>> {
    Ok(load_pull_for_write_detailed(core, repo, pr, dry_run)
        .await?
        .map(|(pull, _)| pull))
}

/// Stores a body change GitHub confirmed in `written`, or GitHub's current issue if that is newer,
/// and returns the issue foremand then holds together with whether `labels` on that exact stored
/// version were proven complete from GraphQL.
pub(crate) async fn verify_live_body_checked(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    written: IssueRecord,
    expected_body: &str,
) -> ForemandResult<Result<(IssueRecord, bool), String>> {
    let live_raw = match github.live_issue(written.number).await {
        Ok(live) => live,
        Err(error) => {
            store_issue(core, written).await?;
            return Err(error);
        }
    };
    let live_complete = live_raw.labels_complete;
    let live = live_raw.into_record(&written.repo, written.number);
    if live.updated_at <= 0 {
        store_issue(core, written).await?;
        return Err(ForemandError::Plan(
            "GitHub issue read reply has no valid update time, so the change is unconfirmed"
                .to_owned(),
        ));
    }
    let conflict = body_conflict(&live, expected_body);
    let (newest, newest_complete) = if live.updated_at < written.updated_at {
        (written, false)
    } else {
        (live, live_complete)
    };
    let (stored, stored_complete) = store_issue_checked(core, newest, newest_complete).await?;
    Ok(
        match conflict.or_else(|| body_conflict(&stored, expected_body)) {
            Some(conflict) => Err(conflict),
            None => Ok((stored, stored_complete)),
        },
    )
}

/// Stores a body change GitHub confirmed in `written`, or GitHub's current issue if that is newer,
/// and returns the issue foremand then holds. Refuses if either GitHub's current issue or the
/// stored one has another body.
pub(crate) async fn verify_live_body(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    written: IssueRecord,
    expected_body: &str,
) -> ForemandResult<Result<IssueRecord, String>> {
    Ok(
        verify_live_body_checked(core, github, written, expected_body)
            .await?
            .map(|(record, _)| record),
    )
}

pub(crate) fn foreman_block_json_for(body: &str) -> Option<String> {
    match read_foreman_block(body) {
        ForemanBlockRead::Valid { block, .. } => serde_json::to_string(&block).ok(),
        _ => None,
    }
}

#[derive(Default)]
pub(super) struct IssuePatch<'a> {
    pub body: Option<&'a str>,
    pub issue_type: Option<&'a str>,
    pub milestone: Option<(&'a str, u64)>,
}

impl<'a> IssuePatch<'a> {
    pub(super) fn body(body: &'a str) -> Self {
        Self {
            body: Some(body),
            ..Self::default()
        }
    }

    fn unmet_by(&self, issue: &IssueRecord) -> Option<String> {
        [
            ("type", self.issue_type, &issue.issue_type),
            (
                "milestone",
                self.milestone.map(|(title, _)| title),
                &issue.milestone,
            ),
        ]
        .into_iter()
        .find_map(|(field, wanted, actual)| {
            let wanted = wanted?;
            let set = actual
                .as_ref()
                .is_some_and(|actual| actual.eq_ignore_ascii_case(wanted));
            (!set).then(|| format!("{field} {wanted:?} is missing after it was set"))
        })
    }

    fn payload(&self) -> Value {
        let mut patch = Map::new();
        if let Some(body) = self.body {
            patch.insert("body".into(), json!(body));
        }
        if let Some(issue_type) = self.issue_type {
            patch.insert("type".into(), json!(issue_type));
        }
        if let Some((_, number)) = self.milestone {
            patch.insert("milestone".into(), json!(number));
        }
        Value::Object(patch)
    }
}

#[derive(Clone, Copy)]
pub(crate) enum LabelWrite<'a> {
    Add(&'a [String]),
    Remove(&'a str),
    /// Refused once the issue's body differs from the one that showed the gate can go.
    RemoveGate(&'a str),
}

impl LabelWrite<'_> {
    fn apply_to(self, labels: &mut Vec<String>) {
        match self {
            Self::Add(added) => {
                for label in added {
                    if !has_label(labels, label) {
                        labels.push(label.clone());
                    }
                }
            }
            Self::Remove(removed) | Self::RemoveGate(removed) => {
                labels.retain(|label| !label.eq_ignore_ascii_case(removed));
            }
        }
    }
}

/// Changes labels and returns the issue foremand then holds together with whether GitHub returned
/// a complete label list. A change it cannot read back is stored before the error is returned,
/// on top of foremand's copy, so `issue` must already be stored.
pub(crate) async fn write_label_checked(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &IssueRecord,
    write: LabelWrite<'_>,
) -> ForemandResult<(IssueRecord, bool)> {
    let number = issue.number;
    let before = core.store.issue_snapshot(&issue.repo, number).await?;
    match write {
        LabelWrite::Add(labels) => github.add_labels(number, labels).await?,
        LabelWrite::Remove(label) | LabelWrite::RemoveGate(label) => {
            github.remove_label(number, label, &issue.labels).await?;
        }
    }
    let refreshed = github.refresh_issue_checked(core, number).await;
    if refreshed.is_err()
        && let Some(mut changed) = before.issue.clone()
    {
        write.apply_to(&mut changed.labels);
        core.store.replace_issue(before, changed).await?;
    }
    refreshed
}

/// Changes labels and returns the issue foremand then holds. GitHub's reply carries no time, so
/// this reads the issue again. A change it cannot read back is stored before the error is returned,
/// on top of foremand's copy, so `issue` must already be stored.
pub(crate) async fn write_label(
    core: &DaemonCore,
    github: &GitHubGateway<'_>,
    issue: &IssueRecord,
    write: LabelWrite<'_>,
) -> ForemandResult<IssueRecord> {
    write_label_checked(core, github, issue, write)
        .await
        .map(|(record, _)| record)
}

/// Persists each confirmed write to one issue before starting the next one.
pub(super) struct IssueWriteTx<'a> {
    core: &'a DaemonCore,
    pub github: GitHubGateway<'a>,
    /// The body the command's checks passed on: the one it writes, or else the one it read.
    judged_body: OnceLock<String>,
}

impl<'a> IssueWriteTx<'a> {
    pub(super) fn new(core: &'a DaemonCore, repo: &'a str) -> ForemandResult<Self> {
        Ok(Self {
            core,
            github: GitHubGateway::for_repo(core, repo)?,
            judged_body: OnceLock::new(),
        })
    }

    pub(super) async fn patch_and_verify_body(
        &self,
        issue: &mut IssueRecord,
        patch: IssuePatch<'_>,
    ) -> ForemandResult<Result<(), String>> {
        self.judged_body
            .get_or_init(|| patch.body.unwrap_or(&issue.body).to_owned());
        let written = match self.github.patch_issue(issue.number, patch.payload()).await {
            Ok(written) => written,
            Err(err) => return Ok(Err(err.to_string())),
        };
        let stored = match patch.body {
            Some(body) => verify_live_body(self.core, &self.github, written, body).await,
            None => store_issue(self.core, written).await.map(Ok),
        };
        *issue = match github_step(stored)? {
            Ok(Ok(current)) => current,
            Ok(Err(conflict)) => return Ok(Err(conflict)),
            Err(err) => return Ok(Err(err.to_string())),
        };
        Ok(patch.unmet_by(issue).map_or(Ok(()), Err))
    }

    pub(super) async fn sync_labels(
        &self,
        issue: &mut IssueRecord,
        writes: &[LabelWrite<'_>],
    ) -> ForemandResult<Result<(), String>> {
        for &write in writes {
            if let Err(reason) = self.write_label(issue, write).await? {
                return Ok(Err(reason));
            }
        }
        Ok(Ok(()))
    }

    async fn write_label(
        &self,
        issue: &mut IssueRecord,
        write: LabelWrite<'_>,
    ) -> ForemandResult<Result<(), String>> {
        let judged_body = self.judged_body.get_or_init(|| issue.body.clone());
        if matches!(write, LabelWrite::RemoveGate(_))
            && let Some(conflict) = body_conflict(issue, judged_body)
        {
            return Ok(Err(conflict));
        }
        let refreshed = write_label(self.core, &self.github, issue, write).await;
        *issue = match github_step(refreshed)? {
            Ok(current) => current,
            Err(err) => return Ok(Err(err.to_string())),
        };
        let unmet = match write {
            LabelWrite::Add(labels) => labels
                .iter()
                .find(|label| !has_label(&issue.labels, label))
                .map(|label| format!("label {label:?} is missing after it was added")),
            LabelWrite::Remove(label) => has_label(&issue.labels, label)
                .then(|| format!("label {label:?} remained present after removal")),
            LabelWrite::RemoveGate(label) => has_label(&issue.labels, label)
                .then(|| format!("gate label {label:?} remained present after removal"))
                .or_else(|| body_conflict(issue, judged_body)),
        };
        Ok(unmet.map_or(Ok(()), Err))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use foreman_store::test_support::make_pull;

    #[test]
    fn live_pull_refresh_discards_checks_when_the_head_moves() {
        let head = "a".repeat(40);
        let same_head = head.to_ascii_uppercase();
        let new_head = "b".repeat(40);
        let base = "c".repeat(40);
        let checks = r#"[{"name":"Pair review","state":"SUCCESS"}]"#;
        for (live_head, expected_head, expected_checks) in [
            ("", head.as_str(), checks),
            (same_head.as_str(), same_head.as_str(), checks),
            (new_head.as_str(), new_head.as_str(), "[]"),
        ] {
            let mut pull = make_pull("acme/app", 1, &head, &base);
            pull.checks_json = checks.to_owned();
            let live = LivePull {
                state: "open".to_owned(),
                body: None,
                draft: false,
                branch: pull.branch.clone(),
                head_sha: live_head.to_owned(),
                base_sha: Some(base.clone()),
                base_ref_name: Some("main".to_owned()),
                mergeable: MergeableLocal::Unknown,
                base_repo: None,
                merge_commit: None,
                merged_at: None,
                updated_at: 0,
                auto_merge: false,
                closing_issues: Vec::new(),
                closing_issues_complete: true,
            };
            apply_live_pull(&mut pull, &live);
            assert_eq!(pull.head_sha, expected_head);
            assert_eq!(pull.checks_json, expected_checks, "live head {live_head}");
        }
    }
}
