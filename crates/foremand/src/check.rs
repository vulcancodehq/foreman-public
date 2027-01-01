//! Scheduled observation checks: folds the signed records on a repository's observations issue
//! and posts new ones.

use std::path::PathBuf;
use std::sync::{Arc, LazyLock};

use foreman_contract::ForemanConfig;
use foreman_contract::body::{
    check_dedup_marker, check_failure_key_marker, has_marker_line, has_observations_issue_marker,
};
use foreman_contract::check::{
    CheckError, CheckHistory, CheckPublicKey, CheckRecord, CheckSchedule, VerifiedCheck,
    fold_check_history, render_result_marker, verify_check_marker, verify_check_result,
};
use foreman_contract::schema::validate_check_target_issue;
use foreman_contract::vocab::{area_label, vocabulary};
use foreman_git::RepoSlug;
use foreman_github::GitHubError;
use foreman_protocol::{
    CheckDelivery, CheckDeliveryTarget, CheckDetail, CheckFilingOptions, CheckIssueDelivery,
    CheckListParams, CheckListResult, CheckPublishParams, CheckPublishResult,
    CheckRecordOutcomeParams, CheckRecordOutcomeResult, CheckShowParams, CheckShowResult,
    CheckState, CheckVerdict, RpcError,
};
use serde_json::Value;
use tokio::sync::OwnedMutexGuard;

use crate::core::{DaemonCore, WeakLockMap};
use crate::error::{ForemandError, ForemandResult};
use crate::github_gateway::{GitHubGateway, IssueLookup, IssueThread};
use crate::rpc_dispatch::call;
use crate::tracker_ops::{ManagedBug, load_repo, norm_repo, open_milestone, parse_repo_cfg};

static LEDGER_WRITES: LazyLock<WeakLockMap<(PathBuf, String)>> =
    LazyLock::new(|| WeakLockMap::new(128));

pub(crate) async fn dispatch_check_unary(
    core: &Arc<DaemonCore>,
    op: &str,
    params: Value,
) -> Option<Result<Value, RpcError>> {
    match op {
        "check.list" => call!(op, params, handle_check_list(core)),
        "check.show" => call!(op, params, handle_check_show(core)),
        "check.publish" => call!(op, params, handle_check_publish(core)),
        "check.record_outcome" => call!(op, params, handle_check_record_outcome(core)),
        _ => None,
    }
}

struct Ledger {
    repo: RepoSlug,
    config: ForemanConfig,
    issue: u64,
    key: CheckPublicKey,
}

impl Ledger {
    async fn open(core: &DaemonCore, repo: &str) -> ForemandResult<Self> {
        let invalid = |reason: &str| ForemandError::InvalidConfig {
            reason: reason.to_owned(),
        };
        let repo = norm_repo(repo)?;
        let config = parse_repo_cfg(&load_repo(core, &repo).await?)?
            .ok_or_else(|| invalid("missing .github/foreman.yml"))?;
        let issue = config
            .observations_issue
            .ok_or_else(|| invalid("observations_issue is not set in .github/foreman.yml"))?;
        let key = core
            .config
            .check_founder_public_key
            .as_deref()
            .ok_or_else(|| invalid("check_founder_public_key is not set in foremand.yml"))?
            .parse()
            .map_err(|error: CheckError| invalid(&error.to_string()))?;
        Ok(Self {
            repo: RepoSlug::parse(&repo)?,
            config,
            issue,
            key,
        })
    }

    async fn lock(&self, core: &DaemonCore) -> OwnedMutexGuard<()> {
        let key = (core.config.db_path.clone(), self.repo.as_str().to_owned());
        LEDGER_WRITES.get(key).lock_owned().await
    }

    fn verify(&self, marker: &str) -> ForemandResult<VerifiedCheck> {
        let verified = verify_check_marker(&self.key, &self.repo, self.issue, marker)
            .map_err(refused_record)?;
        validate_check_target_issue(&verified.payload, &self.config)
            .map_err(ForemandError::InvalidParams)?;
        Ok(verified)
    }

    async fn history(&self, github: &GitHubGateway<'_>) -> ForemandResult<CheckHistory> {
        let comments = github.issue_comments_strict(self.issue).await?;
        let app_id = github.foreman_app_id()?;
        Ok(fold_check_history(
            &self.repo, self.issue, &comments, &self.key, app_id,
        ))
    }

    async fn anchor_refusal(&self, github: &GitHubGateway<'_>) -> Option<CheckDelivery> {
        match writable_thread(github, self.issue).await {
            Err(refusal) => Some(refusal),
            Ok(thread) if !has_observations_issue_marker(thread.body()) => Some(failed(format!(
                "issue #{} lacks the observations issue marker",
                self.issue
            ))),
            Ok(_) => None,
        }
    }

    /// Whether the issue is the control issue or the anchor, which never report a failure.
    fn is_permanent(&self, issue: u64) -> bool {
        issue == self.issue || self.config.control_issue == Some(issue)
    }

    fn result_url(&self, comment_id: u64) -> String {
        let (repo, issue) = (self.repo.as_str(), self.issue);
        format!("https://github.com/{repo}/issues/{issue}#issuecomment-{comment_id}")
    }
}

fn refused_record(error: CheckError) -> ForemandError {
    match error {
        CheckError::Signature | CheckError::WrongRepo | CheckError::WrongAnchor => {
            ForemandError::Forbidden(error.to_string())
        }
        error => ForemandError::InvalidParams(error.to_string()),
    }
}

fn failed(reason: impl Into<String>) -> CheckDelivery {
    CheckDelivery::Failed {
        reason: reason.into(),
        status: None,
    }
}

fn skipped(reason: &str) -> CheckDelivery {
    CheckDelivery::Skipped {
        reason: reason.to_owned(),
    }
}

fn http_status(error: &ForemandError) -> Option<u16> {
    match error {
        ForemandError::GitHub(error) => error.status_code(),
        _ => None,
    }
}

fn failed_read(error: &ForemandError) -> CheckDelivery {
    CheckDelivery::Failed {
        reason: format!("could not read GitHub before writing: {error}"),
        status: http_status(error),
    }
}

/// Whether the error proves that GitHub did not process the write.
fn nothing_written(error: &ForemandError) -> bool {
    match error {
        ForemandError::InvalidParams(_)
        | ForemandError::Broker(_)
        | ForemandError::BrokerUnavailable(_) => true,
        ForemandError::GitHub(error) => match error.root_cause() {
            GitHubError::RateLimited { .. }
            | GitHubError::SecondaryRateLimited { .. }
            | GitHubError::InvalidConfig(_)
            | GitHubError::InvalidUrl(_)
            | GitHubError::Jwt(_) => true,
            error => error
                .status_code()
                .is_some_and(|status| (400..500).contains(&status) && status != 408),
        },
        _ => false,
    }
}

async fn writable_thread(
    github: &GitHubGateway<'_>,
    issue: u64,
) -> Result<IssueThread, CheckDelivery> {
    let thread = github
        .issue_thread(issue)
        .await
        .map_err(|error| failed_read(&error))?;
    match thread.comment_refusal() {
        Some(reason) => Err(failed(format!("issue #{issue} {reason}"))),
        None => Ok(thread),
    }
}

async fn post(github: &GitHubGateway<'_>, issue: u64, body: &str) -> CheckDelivery {
    match github.post_comment(issue, body).await {
        Ok(Some(comment_id)) => CheckDelivery::Delivered { comment_id },
        Ok(None) => CheckDelivery::Uncertain {
            reason: "GitHub's reply has no comment id".to_owned(),
        },
        Err(error) if nothing_written(&error) => CheckDelivery::Failed {
            reason: error.to_string(),
            status: http_status(&error),
        },
        Err(error) => CheckDelivery::Uncertain {
            reason: error.to_string(),
        },
    }
}

pub async fn handle_check_list(
    core: &DaemonCore,
    p: CheckListParams,
) -> ForemandResult<CheckListResult> {
    let ledger = Ledger::open(core, &p.repo).await?;
    let github = GitHubGateway::for_repo(core, ledger.repo.as_str())?;
    let history = ledger.history(&github).await?;
    Ok(CheckListResult {
        repo: ledger.repo.to_string(),
        issue: ledger.issue,
        checks: history.checks.into_iter().map(|c| c.summary).collect(),
        anomalies: history.anomalies,
    })
}

pub async fn handle_check_show(
    core: &DaemonCore,
    p: CheckShowParams,
) -> ForemandResult<CheckShowResult> {
    let ledger = Ledger::open(core, &p.repo).await?;
    let github = GitHubGateway::for_repo(core, ledger.repo.as_str())?;
    let mut history = ledger.history(&github).await?;
    let check = history
        .check(&p.check_id)
        .cloned()
        .ok_or_else(|| ForemandError::NotFound {
            entity: "check",
            key: format!("{} in {}", p.check_id, ledger.repo),
        })?;
    history.anomalies.retain(|anomaly| {
        let named = anomaly.check_id.as_deref();
        named.is_none_or(|check_id| check_id == p.check_id)
    });
    Ok(CheckShowResult {
        repo: ledger.repo.to_string(),
        issue: ledger.issue,
        check,
        anomalies: history.anomalies,
    })
}

fn publish_refusal(record: &CheckRecord, history: &CheckHistory) -> Option<CheckDelivery> {
    let check_id = record.check_id();
    let state = history.check(check_id).map(|check| check.summary.state);
    match (record, state) {
        (CheckRecord::Schedule(_), None) if history.unmatched_cancels.contains_key(check_id) => {
            Some(failed(format!("check {check_id} is already cancelled")))
        }
        (CheckRecord::Schedule(_), None) => None,
        (CheckRecord::Cancel { .. }, Some(CheckState::Scheduled)) => None,
        (_, Some(state)) => Some(failed(format!("check {check_id} is already {state}"))),
        (_, None) => Some(failed(format!("check {check_id} is not scheduled"))),
    }
}

fn published_body(marker: &str, record: &CheckRecord) -> String {
    let line = match record {
        CheckRecord::Schedule(check) => format!(
            "Foreman check `{}` scheduled from {} until {}.",
            check.check_id, check.not_before, check.deadline
        ),
        CheckRecord::Cancel { check_id } => format!("Foreman check `{check_id}` cancelled."),
    };
    format!("{marker}\n\n{line}")
}

pub async fn handle_check_publish(
    core: &DaemonCore,
    p: CheckPublishParams,
) -> ForemandResult<CheckPublishResult> {
    let ledger = Ledger::open(core, &p.repo).await?;
    let verified = ledger.verify(&p.signed_marker)?;
    let github = GitHubGateway::for_repo(core, ledger.repo.as_str())?;
    let _guard = ledger.lock(core).await;
    let refusal = match ledger.anchor_refusal(&github).await {
        Some(refusal) => Some(refusal),
        None => match ledger.history(&github).await {
            Ok(history) => publish_refusal(&verified.record, &history),
            Err(error) => Some(failed_read(&error)),
        },
    };
    let delivery = match refusal {
        Some(refusal) => refusal,
        None if p.dry_run => skipped("dry_run"),
        None => {
            let body = published_body(&p.signed_marker, &verified.record);
            post(&github, ledger.issue, &body).await
        }
    };
    Ok(CheckPublishResult {
        repo: ledger.repo.to_string(),
        issue: ledger.issue,
        check_id: verified.record.check_id().to_owned(),
        delivery,
        dry_run: p.dry_run,
    })
}

/// The issue that gets a summary, or why none does.
fn summary_target(
    schedule: &CheckSchedule,
    verdict: CheckVerdict,
    delivery: CheckDeliveryTarget,
) -> Result<u64, &'static str> {
    if delivery == CheckDeliveryTarget::AnchorOnly {
        return Err("anchor_only");
    }
    if schedule.spec["on_pass"] != "comment_issue" {
        return Err("on_pass_is_not_comment_issue");
    }
    if verdict != CheckVerdict::Passed {
        return Err("verdict_is_not_passed");
    }
    schedule.target_issue.ok_or("no_target_issue")
}

fn outcome_refusal(verified: &VerifiedCheck, history: &CheckHistory) -> Option<CheckDelivery> {
    let check_id = verified.record.check_id();
    match history.check(check_id) {
        None => Some(failed(format!("check {check_id} is not scheduled"))),
        Some(check) if check.schedule_digest != verified.digest => Some(failed(format!(
            "check {check_id} was scheduled with other terms"
        ))),
        Some(check) if check.summary.state != CheckState::Scheduled => Some(failed(format!(
            "check {check_id} is already {}",
            check.summary.state
        ))),
        Some(_) => None,
    }
}

/// The check whose accepted result is `result`, posted as `comment_id`.
fn accepted<'a>(
    history: &'a CheckHistory,
    comment_id: u64,
    result: &Value,
) -> ForemandResult<&'a CheckDetail> {
    let mut checks = history.checks.iter();
    checks
        .find(|check| {
            check.result_comment_id == Some(comment_id) && check.result.as_ref() == Some(result)
        })
        .ok_or_else(|| {
            ForemandError::Conflict(format!("comment {comment_id} is not this accepted result"))
        })
}

/// Posts the summary once GitHub shows a live anchor whose accepted result is `comment_id`.
/// Another host may have cancelled the check while this one was writing the result.
async fn post_summary(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    target: u64,
    comment_id: u64,
    p: &CheckRecordOutcomeParams,
) -> CheckDelivery {
    if let Some(refusal) = ledger.anchor_refusal(github).await {
        return refusal;
    }
    let history = match ledger.history(github).await {
        Ok(history) => history,
        Err(error) => return failed_read(&error),
    };
    let check_id = match accepted(&history, comment_id, &p.result) {
        Ok(check) => &check.summary.check_id,
        Err(error) => return failed(error.to_string()),
    };
    if p.dry_run {
        return skipped("dry_run");
    }
    let url = ledger.result_url(comment_id);
    let body = format!("Foreman check `{check_id}` passed: {url}");
    post(github, target, &body).await
}

/// Why the anchor result must not be written, or `None` when it may be.
async fn anchor_write_refusal(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    verified: &VerifiedCheck,
    p: &CheckRecordOutcomeParams,
) -> ForemandResult<Option<CheckDelivery>> {
    if let CheckDeliveryTarget::TargetOnly { anchor_comment_id } = p.delivery {
        let history = match ledger.history(github).await {
            Ok(history) => history,
            Err(error) => return Ok(Some(failed_read(&error))),
        };
        accepted(&history, anchor_comment_id, &p.result)?;
        return Ok(Some(skipped("already_delivered")));
    }
    if let Some(refusal) = ledger.anchor_refusal(github).await {
        return Ok(Some(refusal));
    }
    Ok(match ledger.history(github).await {
        Ok(history) => outcome_refusal(verified, &history),
        Err(error) => Some(failed_read(&error)),
    })
}

fn unfiled(reason: impl Into<String>) -> CheckIssueDelivery {
    CheckIssueDelivery::Failed {
        reason: reason.into(),
    }
}

/// The issue that was filed for the check, whether it is still open or not.
async fn find_filed(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    check_id: &str,
) -> ForemandResult<IssueLookup> {
    let marker = check_dedup_marker(check_id);
    let phrase = format!("foreman-check-dedup:{check_id}");
    let searches = [format!(
        "repo:{} is:issue in:body \"{phrase}\"",
        ledger.repo
    )];
    let matches = github.find_issue(&searches, |issue| {
        !ledger.is_permanent(issue.number) && has_marker_line(&issue.body, &marker)
    });
    matches.await
}

/// An open Bug that already reports the failure `key`.
async fn find_reported(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    key: &str,
    title_prefix: Option<&str>,
) -> ForemandResult<IssueLookup> {
    let marker = check_failure_key_marker(key);
    let title = title_prefix.map(|prefix| format!("{prefix}{key}"));
    let open = format!("repo:{} is:issue is:open", ledger.repo);
    let mut searches = vec![format!(
        "{open} in:body \"foreman-check-failure-key:{key}\""
    )];
    let phrase = title.as_ref().map(|title| title.replace('"', " "));
    searches.extend(phrase.map(|phrase| format!("{open} in:title \"{phrase}\"")));
    let matches = github.find_issue(&searches, |issue| {
        issue.is_open_bug()
            && !ledger.is_permanent(issue.number)
            && (title.as_ref() == Some(&issue.title) || has_marker_line(&issue.body, &marker))
    });
    matches.await
}

fn failure_text(ledger: &Ledger, schedule: &CheckSchedule, result: &Value) -> (String, String) {
    let (id, anchor, observed) = (&schedule.check_id, ledger.issue, &result["observed"]);
    let mut markers = check_dedup_marker(id);
    if let Some(key) = schedule.spec["failure_key"].as_str() {
        markers = format!("{markers}\n{}", check_failure_key_marker(key));
    }
    let body = format!(
        "{markers}\n\n## Goal\n\nFix the failure that the observation check `{id}` found.\n\n\
         ## Done when\n\n- [ ] The conditions of the check `{id}` hold again.\n\n\
         ## Out of scope\n\n- Changes to the signed check.\n\n\
         ## Choices made\n\n- Filed under the founder-signed `on_fail: file_issue` of the check, \
         whose schedule is on #{anchor}.\n- Observed: `{observed}`\n"
    );
    (format!("Observation check failed: {id}"), body)
}

/// The Bug for the failure. Labels and milestone come from the target issue where it has usable ones.
async fn failure_bug(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    schedule: &CheckSchedule,
    (options, result): (&CheckFilingOptions, &Value),
) -> ForemandResult<ManagedBug> {
    let (inherited, milestone) = match schedule.target_issue {
        Some(target) => {
            let target = github.live_issue(target).await?;
            (target.labels, target.milestone)
        }
        None => (Vec::new(), None),
    };
    let areas = &ledger.config.areas;
    let vocab = vocabulary(areas);
    let usable = |family: &str| {
        let labels = inherited.iter();
        let usable = labels.filter(|label| label.starts_with(family) && vocab.contains(label));
        usable.cloned().collect::<Vec<_>>()
    };
    let mut labels = usable("area: ");
    if labels.is_empty() {
        labels.push(area_label(&options.area));
    }
    let priority = usable("priority: ").into_iter().next();
    labels.push(priority.unwrap_or_else(|| format!("priority: {}", options.priority)));
    labels.push("spec: draft".to_owned());

    let inherited = open_milestone(github, milestone.as_deref()).await?;
    let milestone = match milestone.zip(inherited.ok().flatten()) {
        Some(inherited) => Some(inherited),
        None => {
            let number = open_milestone(github, options.milestone.as_deref()).await?;
            let number = number.map_err(ForemandError::InvalidParams)?;
            options.milestone.clone().zip(number)
        }
    };
    ManagedBug::new(
        areas,
        failure_text(ledger, schedule, result),
        labels,
        milestone,
    )
}

/// Files the Bug of a failed check, unless an issue for the check or its failure exists.
async fn file_failure(
    core: &DaemonCore,
    (ledger, github): (&Ledger, &GitHubGateway<'_>),
    (verified, schedule): (&VerifiedCheck, &CheckSchedule),
    p: &CheckRecordOutcomeParams,
) -> ForemandResult<CheckIssueDelivery> {
    let options = p.filing.as_ref().ok_or_else(|| {
        ForemandError::InvalidParams("file_failure needs the filing options".to_owned())
    })?;
    match anchor_write_refusal(ledger, github, verified, p).await? {
        Some(CheckDelivery::Failed { reason, .. }) => return Ok(unfiled(reason)),
        Some(_) => return Ok(unfiled("the anchor takes no result")),
        None => {}
    }
    let truncated = || Ok(unfiled("too many issues match the search for duplicates"));
    match find_filed(ledger, github, &schedule.check_id).await? {
        IssueLookup::Found(issue) => return Ok(CheckIssueDelivery::Filed { issue }),
        IssueLookup::Truncated => return truncated(),
        IssueLookup::Absent => {}
    }
    if let Some(key) = schedule.spec["failure_key"].as_str() {
        let prefix = options.case_title_prefix.as_deref();
        match find_reported(ledger, github, key, prefix).await? {
            IssueLookup::Found(issue) => return Ok(CheckIssueDelivery::Linked { issue }),
            IssueLookup::Truncated => return truncated(),
            IssueLookup::Absent => {}
        }
    }
    let bug = failure_bug(ledger, github, schedule, (options, &p.result)).await?;
    if p.dry_run {
        return Ok(CheckIssueDelivery::Skipped {
            reason: "dry_run".to_owned(),
        });
    }
    Ok(match bug.post(core, github, ledger.repo.as_str()).await {
        Ok(issue) => CheckIssueDelivery::Filed { issue },
        Err(error) if nothing_written(&error) => unfiled(error.to_string()),
        Err(error) => CheckIssueDelivery::Uncertain {
            reason: error.to_string(),
        },
    })
}

async fn reconcile_failure(
    ledger: &Ledger,
    github: &GitHubGateway<'_>,
    check_id: &str,
) -> ForemandResult<CheckIssueDelivery> {
    let reason = match find_filed(ledger, github, check_id).await? {
        IssueLookup::Found(issue) => return Ok(CheckIssueDelivery::Filed { issue }),
        IssueLookup::Absent => "no issue carries the marker of the check",
        IssueLookup::Truncated => "too many issues match the search for the marker",
    };
    Ok(CheckIssueDelivery::Uncertain {
        reason: reason.to_owned(),
    })
}

/// Serves the delivery modes that concern a Bug, or returns `None` for the others.
async fn deliver_filing(
    core: &DaemonCore,
    at: (&Ledger, &GitHubGateway<'_>),
    (verified, schedule, verdict): (&VerifiedCheck, &CheckSchedule, CheckVerdict),
    p: &CheckRecordOutcomeParams,
) -> ForemandResult<Option<CheckIssueDelivery>> {
    let files = p.delivery == CheckDeliveryTarget::FileFailure;
    if !files && p.delivery != CheckDeliveryTarget::ReconcileFailure {
        return Ok(None);
    }
    if schedule.spec["on_fail"] != "file_issue" {
        let reason = "the signed schedule does not allow an issue";
        return Err(ForemandError::Forbidden(reason.to_owned()));
    }
    if verdict != CheckVerdict::Failed {
        let reason = "only a failed check files an issue";
        return Err(ForemandError::InvalidParams(reason.to_owned()));
    }
    let filing = if files {
        file_failure(core, at, (verified, schedule), p).await
    } else {
        reconcile_failure(at.0, at.1, &schedule.check_id).await
    };
    match filing {
        Err(error @ ForemandError::InvalidParams(_)) => Err(error),
        Err(error) => Ok(Some(unfiled(format!("could not read GitHub: {error}")))),
        Ok(filing) => Ok(Some(filing)),
    }
}

fn result_line(check_id: &str, verdict: CheckVerdict, result: &Value) -> String {
    let named = ["filed_issue", "linked_issue"].map(|key| result[key].as_u64());
    let issue = match named {
        [Some(issue), _] => format!(" Filed #{issue}."),
        [None, Some(issue)] => format!(" Already reported in #{issue}."),
        [None, None] => String::new(),
    };
    format!("Foreman check `{check_id}`: {verdict}.{issue}")
}

pub async fn handle_check_record_outcome(
    core: &DaemonCore,
    p: CheckRecordOutcomeParams,
) -> ForemandResult<CheckRecordOutcomeResult> {
    let ledger = Ledger::open(core, &p.repo).await?;
    let verified = ledger.verify(&p.signed_schedule_marker)?;
    let CheckRecord::Schedule(schedule) = &verified.record else {
        return Err(ForemandError::InvalidParams(
            "signed_schedule_marker must hold a schedule".to_owned(),
        ));
    };
    let bound = (schedule.check_id.as_str(), verified.digest.as_str());
    let verdict = verify_check_result(&ledger.repo, ledger.issue, bound, &p.result)
        .map_err(refused_record)?;
    let marker = render_result_marker(&p.result).map_err(refused_record)?;
    let github = GitHubGateway::for_repo(core, ledger.repo.as_str())?;
    let _guard = ledger.lock(core).await;

    let check = (&verified, schedule, verdict);
    let outcome = |anchor, target, filing| CheckRecordOutcomeResult {
        repo: ledger.repo.to_string(),
        issue: ledger.issue,
        check_id: schedule.check_id.clone(),
        anchor,
        target,
        filing,
        dry_run: p.dry_run,
    };
    if let Some(filing) = deliver_filing(core, (&ledger, &github), check, &p).await? {
        let skip = skipped("not_requested");
        return Ok(outcome(skip.clone(), skip, filing));
    }

    let anchor_refusal = anchor_write_refusal(&ledger, &github, &verified, &p).await?;
    let target = match summary_target(schedule, verdict, p.delivery) {
        Err(reason) => Err(skipped(reason)),
        Ok(issue) => writable_thread(&github, issue).await.map(|_| issue),
    };

    let anchor = match anchor_refusal {
        Some(refusal) => refusal,
        None if p.dry_run => skipped("dry_run"),
        None => {
            let line = result_line(&schedule.check_id, verdict, &p.result);
            post(&github, ledger.issue, &format!("{marker}\n\n{line}")).await
        }
    };
    let result_comment = match (&anchor, p.delivery) {
        (CheckDelivery::Delivered { comment_id }, _) => Some(*comment_id),
        (_, CheckDeliveryTarget::TargetOnly { anchor_comment_id }) => Some(anchor_comment_id),
        _ => None,
    };
    let target = match (target, &anchor) {
        (Err(skip @ CheckDelivery::Skipped { .. }), _) => skip,
        (_, CheckDelivery::Failed { .. }) if result_comment.is_some() => anchor.clone(),
        (_, CheckDelivery::Failed { .. } | CheckDelivery::Uncertain { .. }) => {
            skipped("anchor_not_delivered")
        }
        (Err(refusal), _) => refusal,
        (Ok(issue), _) => match result_comment {
            Some(id) => post_summary(&ledger, &github, issue, id, &p).await,
            None => skipped("dry_run"),
        },
    };
    Ok(outcome(anchor, target, CheckIssueDelivery::default()))
}

#[cfg(test)]
mod tests;
