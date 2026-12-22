use foreman_contract::body::{ForemanBlockRead, read_foreman_block};
use foreman_protocol::MergeableLocal;
use foreman_store::{IssueRecord, PullRecord};
use serde_json::{Map, Value, json};
use tokio::sync::OwnedMutexGuard;

use crate::core::DaemonCore;
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, LiveIssue, LivePull, PullWrite};
use crate::tracker_body::body_revision;

use super::{has_label, load_repo};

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

fn apply_live_issue(rec: &mut IssueRecord, live: &LiveIssue) {
    rec.state = live.state.clone();
    rec.title = live.title.clone();
    rec.foreman_block_json = foreman_block_json_for(&live.body);
    rec.body = live.body.clone();
    rec.labels = live.labels.clone();
    rec.issue_type = live.issue_type.clone();
    rec.milestone = live.milestone.clone();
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
    let live = github.live_issue(num).await?;
    let mut rec = core
        .store
        .get_issue(repo, num)
        .await?
        .unwrap_or_else(|| IssueRecord {
            repo: repo.to_owned(),
            number: num,
            state: live.state.clone(),
            title: live.title.clone(),
            body: live.body.clone(),
            labels: live.labels.clone(),
            milestone: live.milestone.clone(),
            issue_type: live.issue_type.clone(),
            foreman_block_json: foreman_block_json_for(&live.body),
            updated_at: core.clock.now_unix(),
        });
    apply_live_issue(&mut rec, &live);
    Ok((rec, Some(live)))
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
    Ok((guard, Some((pull, read_at))))
}

/// Stores a change GitHub confirmed to `pull`, whose head GitHub returned at `read_at`. The caller
/// holds the PR lock from before that read.
pub(super) async fn store_written_pull(
    core: &DaemonCore,
    pull: &mut PullRecord,
    read_at: i64,
    written: &PullWrite,
) -> ForemandResult<()> {
    pull.updated_at = pull.updated_at.max(written.updated_at);
    core.store.upsert_pull(pull.clone()).await?;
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

pub(crate) async fn verify_live_body(
    github: &GitHubGateway<'_>,
    issue: u64,
    expected_body: &str,
) -> ForemandResult<Result<(), String>> {
    Ok(read_verified_issue(github, issue, expected_body)
        .await?
        .map(|_| ()))
}

async fn read_verified_issue(
    github: &GitHubGateway<'_>,
    issue: u64,
    expected_body: &str,
) -> ForemandResult<Result<LiveIssue, String>> {
    let live = github.live_issue(issue).await?;
    if live.body == expected_body {
        Ok(Ok(live))
    } else {
        Ok(Err(format!(
            "concurrent-edit: live body revision {} differs from written revision {}",
            body_revision(&live.body),
            body_revision(expected_body)
        )))
    }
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
pub(super) enum LabelWrite<'a> {
    Add(&'a [String]),
    Remove(&'a str),
    RemoveGate(&'a str),
}

/// Persists each confirmed tracker write before starting the next one.
pub(super) struct IssueWriteTx<'a> {
    core: &'a DaemonCore,
    pub github: GitHubGateway<'a>,
}

impl<'a> IssueWriteTx<'a> {
    pub(super) fn new(core: &'a DaemonCore, repo: &'a str) -> ForemandResult<Self> {
        Ok(Self {
            core,
            github: GitHubGateway::for_repo(core, repo)?,
        })
    }

    pub(super) async fn patch_and_verify_body(
        &self,
        issue: &mut IssueRecord,
        patch: IssuePatch<'_>,
    ) -> ForemandResult<Result<(), String>> {
        if let Err(err) = self.github.patch_issue(issue.number, patch.payload()).await {
            return Ok(Err(err.to_string()));
        }
        if let Some(body) = patch.body {
            match read_verified_issue(&self.github, issue.number, body).await {
                Ok(Ok(live)) => apply_live_issue(issue, &live),
                Ok(Err(reason)) => return Ok(Err(reason)),
                Err(err) => return Ok(Err(err.to_string())),
            }
        }
        if let Some(issue_type) = patch.issue_type {
            issue.issue_type = Some(issue_type.to_owned());
        }
        if let Some((title, _)) = patch.milestone {
            issue.milestone = Some(title.to_owned());
        }
        self.persist(issue).await?;
        Ok(Ok(()))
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
        match write {
            LabelWrite::Add(labels) => {
                if let Err(err) = self.github.add_labels(issue.number, labels).await {
                    return Ok(Err(err.to_string()));
                }
                for label in labels {
                    if !has_label(&issue.labels, label) {
                        issue.labels.push(label.clone());
                    }
                }
            }
            LabelWrite::Remove(label) | LabelWrite::RemoveGate(label) => {
                if let Err(err) = self
                    .github
                    .remove_label(issue.number, label, &issue.labels)
                    .await
                {
                    return Ok(Err(err.to_string()));
                }
                if matches!(write, LabelWrite::RemoveGate(_)) {
                    match self.github.live_issue(issue.number).await {
                        Ok(live) if has_label(&live.labels, label) => {
                            return Ok(Err(format!(
                                "gate label {label:?} remained present after removal"
                            )));
                        }
                        Ok(live) => issue.labels = live.labels,
                        Err(err) => return Ok(Err(err.to_string())),
                    }
                } else {
                    issue.labels.retain(|l| !l.eq_ignore_ascii_case(label));
                }
            }
        }
        self.persist(issue).await?;
        Ok(Ok(()))
    }

    async fn persist(&self, issue: &mut IssueRecord) -> ForemandResult<()> {
        issue.updated_at = self.core.clock.now_unix();
        self.core.store.upsert_issue(issue.clone()).await?;
        Ok(())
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
                closing_issues_truncated: false,
            };
            apply_live_pull(&mut pull, &live);
            assert_eq!(pull.head_sha, expected_head);
            assert_eq!(pull.checks_json, expected_checks, "live head {live_head}");
        }
    }
}
