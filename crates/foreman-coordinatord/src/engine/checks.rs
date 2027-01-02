//! Scheduled observation checks: polls the anchor, evaluates what is due and publishes results.
//! A failure here never stops the supervision of lanes.

mod intake;
mod probe;

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, TimeDelta, Utc};
use foreman_contract::check::{render_result_marker, verify_check_result_for_schedule};
use foreman_protocol::{
    CheckDelivery, CheckDeliveryTarget, CheckIssueDelivery, CheckRecordOutcomeParams, CheckVerdict,
};
use serde_json::{Value, json};

use self::probe::{Assessment, JudgeMode, OnPass, Probe, Sample, Spec};
use super::{DAY_SECS, Engine, Pass, Start};
use crate::config::{ChecksConfig, require_http};
use crate::error::{CoordError, CoordResult};
use crate::health::{ActiveJudge, CheckHealth};
use crate::judge::{JudgeError, JudgeProfile, JudgeRole, parse_observation};
use crate::notify::{Alert, AlertReason, AlertStatus};
use crate::scope::CheckAuthority;
use crate::state::{
    CheckLedger, Delivered, DeliveryState, Destination, DueCheck, DueDelivery, DueFiling,
    FilingEnd, FilingState, PendingNote, Reservation, Settlement, Suspension,
};

/// Most checks that one run evaluates, so that lanes do not wait for long.
const MAX_EVALUATIONS: u32 = 20;
/// GitHub stamps comments with whole seconds and may list a new one late.
const WATERMARK_OVERLAP_SECS: i64 = 60;

#[derive(Default)]
pub(super) struct CheckLoop {
    last_run_at: Option<i64>,
    /// Whether the stored records match a complete scan by this process.
    is_synced: bool,
}

impl CheckLoop {
    fn wait_secs(&self, interval: u64, now: i64) -> u64 {
        let elapsed = self.last_run_at.and_then(|at| now.checked_sub(at));
        let elapsed = elapsed.and_then(|secs| u64::try_from(secs).ok());
        elapsed.map_or(0, |elapsed| interval.saturating_sub(elapsed))
    }
}

/// Why the anchor cannot be used now.
struct Fault {
    reason: AlertReason,
    detail: String,
}

impl Fault {
    fn unavailable(detail: &str) -> Self {
        Self {
            reason: AlertReason::CheckAnchorUnavailable,
            detail: detail.to_owned(),
        }
    }

    fn unread(error: &CoordError) -> Self {
        Self {
            reason: AlertReason::CheckReadFailed,
            detail: error.to_string(),
        }
    }
}

/// What one run already knows, so that a broken endpoint or a slow judge holds it up only once.
#[derive(Default)]
struct Run {
    telemetry_failure: Option<String>,
    has_judged: bool,
}

enum Step {
    Wait(String, Option<Alert>),
    /// The telemetry failed the check. Only a second read on the next run makes that final.
    Reread,
    Settle(CheckVerdict, Option<Sample>),
}

fn time(unix: i64) -> DateTime<Utc> {
    DateTime::from_timestamp(unix, 0).unwrap_or_default()
}

fn is_full_scan_due(tick: &CheckLoop, ledger: &CheckLedger, anchor: u64, now: i64) -> bool {
    let Some(cursor) = &ledger.cursor else {
        return true;
    };
    let scanned = cursor.last_full_scan_at;
    !tick.is_synced
        || cursor.is_suspended
        || cursor.anchor != Some(anchor)
        || scanned.is_none_or(|at| !(0..DAY_SECS).contains(&(now - at)))
}

fn verdict_alert(check: &DueCheck, spec: &Spec, verdict: CheckVerdict) -> Option<Alert> {
    let status = match (verdict, &spec.probe) {
        (CheckVerdict::Passed, _) if spec.on_pass == OnPass::RecordOnly => return None,
        (CheckVerdict::Passed, Probe::Reminder) => AlertStatus::CheckReminder,
        (CheckVerdict::Passed, _) => AlertStatus::CheckPassed,
        (CheckVerdict::Failed, _) => AlertStatus::CheckNeedsFounder,
        (CheckVerdict::Expired, _) => AlertStatus::CheckExpired,
        (CheckVerdict::Inconclusive, _) => AlertStatus::CheckInconclusive,
    };
    let alert = Alert::check(status, &check.check_id, "verdict");
    Some(if verdict == CheckVerdict::Failed {
        alert.reason(AlertReason::CheckFailed)
    } else {
        alert
    })
}

impl DueDelivery {
    fn params(&self, repo: &str, destination: Destination) -> Option<CheckRecordOutcomeParams> {
        let delivery = match destination {
            Destination::Anchor => CheckDeliveryTarget::AnchorOnly,
            Destination::Target => CheckDeliveryTarget::TargetOnly {
                anchor_comment_id: self.anchor_comment_id?,
            },
        };
        Some(CheckRecordOutcomeParams {
            repo: repo.to_owned(),
            signed_schedule_marker: self.marker.clone(),
            result: self.result.clone(),
            delivery,
            filing: None,
            dry_run: false,
        })
    }

    /// Stores what happened to the comment. The founder hears of one that did not arrive, except of
    /// an uncertain result, which the next scan finds or repeats.
    fn ended(&self, delivery: CheckDelivery, destination: Destination, anchor: u64) -> Delivered {
        let (state, comment_id, error) = match delivery {
            CheckDelivery::Delivered { comment_id } => {
                (DeliveryState::Delivered, Some(comment_id), None)
            }
            CheckDelivery::Failed { reason, .. } => (DeliveryState::Failed, None, Some(reason)),
            CheckDelivery::Uncertain { reason } => (DeliveryState::Uncertain, None, Some(reason)),
            CheckDelivery::Skipped { reason } if destination == Destination::Target => {
                (DeliveryState::Skipped, None, Some(reason))
            }
            CheckDelivery::Skipped { reason } => (DeliveryState::Failed, None, Some(reason)),
        };
        let issue = match destination {
            Destination::Anchor => anchor,
            Destination::Target => self.target_issue.unwrap_or(anchor),
        };
        let alert = match (state, destination) {
            (DeliveryState::Uncertain, Destination::Target) => {
                Some(Alert::uncertain_summary(&self.check_id))
            }
            (DeliveryState::Failed, _) => {
                let occurrence = match destination {
                    Destination::Anchor => "result-refused",
                    Destination::Target => "summary-refused",
                };
                let status = AlertStatus::CheckNeedsFounder;
                let alert = Alert::check(status, &self.check_id, occurrence);
                Some(alert.reason(AlertReason::CheckDeliveryRefused))
            }
            _ => None,
        };
        Delivered {
            state,
            comment_id,
            error,
            alert: alert.map(|alert| alert.issue(issue)),
        }
    }
}

impl DueFiling {
    fn ended(&self, filing: CheckIssueDelivery, anchor: u64) -> FilingEnd {
        let is_lookup = self.state == FilingState::Uncertain;
        let (state, issue, error) = match filing {
            CheckIssueDelivery::Filed { issue } => (FilingState::Filed, Some(issue), None),
            CheckIssueDelivery::Linked { issue } => (FilingState::Linked, Some(issue), None),
            CheckIssueDelivery::Uncertain { reason } if is_lookup => {
                (FilingState::FilingUncertain, None, Some(reason))
            }
            CheckIssueDelivery::Uncertain { reason } => {
                (FilingState::Uncertain, None, Some(reason))
            }
            CheckIssueDelivery::Failed { reason } | CheckIssueDelivery::Skipped { reason } => {
                let state = match (is_lookup, self.is_last_attempt) {
                    (true, true) => FilingState::FilingUncertain,
                    (true, false) => FilingState::Uncertain,
                    (false, _) => FilingState::Failed,
                };
                (state, None, Some(reason))
            }
        };
        self.end(state, issue, error, anchor)
    }

    /// Every end of a filing reaches the founder once.
    fn end(
        &self,
        state: FilingState,
        issue: Option<u64>,
        error: Option<String>,
        anchor: u64,
    ) -> FilingEnd {
        let needs_founder = |occurrence: &str, reason| {
            let status = AlertStatus::CheckNeedsFounder;
            Some(Alert::check(status, &self.check_id, occurrence).reason(reason))
        };
        let alert = match state {
            FilingState::Filed => {
                let status = AlertStatus::CheckFailedFiled;
                Some(Alert::check(status, &self.check_id, "filed"))
            }
            FilingState::Linked | FilingState::Skipped => {
                needs_founder("verdict", AlertReason::CheckFailed)
            }
            FilingState::Failed => needs_founder("filing-refused", AlertReason::CheckFilingRefused),
            FilingState::FilingUncertain => {
                needs_founder("filing-uncertain", AlertReason::CheckFilingUncertain)
            }
            FilingState::Pending | FilingState::Sending | FilingState::Uncertain => None,
        };
        FilingEnd {
            state,
            issue,
            error,
            alert: alert.map(|alert| alert.issue(issue.unwrap_or(anchor))),
        }
    }
}

impl Engine {
    /// At most `max_wait`, and less if the checks are due earlier.
    pub(super) async fn until_checks(&self, max_wait: Duration) -> Duration {
        let Some(config) = self.config.active_checks() else {
            return max_wait;
        };
        let tick = self.checks.lock().await;
        let wait = tick.wait_secs(config.ready_poll_interval_secs, self.now());
        max_wait.min(Duration::from_secs(wait.max(1)))
    }

    pub(super) async fn check_health(&self) -> CoordResult<CheckHealth> {
        if self.config.active_checks().is_none() {
            return Ok(CheckHealth::default());
        }
        Ok(self.state.check_health(self.now()).await?)
    }

    pub(super) async fn run_checks(&self, pass: &Pass) {
        let Some(config) = self.config.active_checks() else {
            return;
        };
        let mut tick = self.checks.lock().await;
        let now = self.now();
        if tick.wait_secs(config.ready_poll_interval_secs, now) > 0 {
            return;
        }
        tick.last_run_at = Some(now);
        match Box::pin(self.advance_checks(pass, config, &mut tick)).await {
            Ok(()) | Err(CoordError::Frozen | CoordError::Judge(JudgeError::Stopped)) => {}
            Err(error) => tracing::warn!(%error, "the scheduled checks failed"),
        }
    }

    async fn advance_checks(
        &self,
        pass: &Pass,
        config: &ChecksConfig,
        tick: &mut CheckLoop,
    ) -> CoordResult<()> {
        let authority = CheckAuthority::new(config, &self.config.repo, &pass.repo_config)?;
        let Some(authority) = authority else {
            let fault = Fault::unavailable("the repository sets no observations_issue");
            return self.suspend_checks(None, fault).await;
        };
        if let Err(fault) = self.poll_anchor(&authority, tick).await? {
            tick.is_synced = false;
            return self.suspend_checks(Some(authority.anchor), fault).await;
        }
        self.evaluate_checks(pass, config, &authority).await?;
        Box::pin(self.file_failures(config, &authority)).await?;
        Box::pin(self.deliver_checks(&authority, tick)).await
    }

    async fn suspend_checks(&self, anchor: Option<u64>, fault: Fault) -> CoordResult<()> {
        let now = self.now();
        tracing::warn!(?anchor, detail = %fault.detail, "the checks are suspended");
        let status = AlertStatus::CheckNeedsFounder;
        let mut alert = Alert::new(status, "checks:anchor", now.to_string()).reason(fault.reason);
        alert.issue = anchor;
        let suspension = Suspension {
            anchor,
            detail: fault.detail,
            alert,
        };
        let suspended = self
            .state
            .suspend_checks(&self.config.repo, suspension, now);
        Ok(suspended.await?)
    }

    /// Reads the anchor and, if it changed or a full scan is due, its comments.
    async fn poll_anchor(
        &self,
        authority: &CheckAuthority<'_>,
        tick: &mut CheckLoop,
    ) -> CoordResult<Result<(), Fault>> {
        let (repo, anchor, now) = (&self.config.repo, authority.anchor, self.now());
        let ledger = self.state.check_ledger(repo, anchor).await?;
        let is_full = is_full_scan_due(tick, &ledger, anchor, now);
        let (thread, has_changed) = match self.github.thread(anchor).await {
            Ok(read) => read,
            Err(error) => return Ok(Err(Fault::unread(&error))),
        };
        if let Some(refusal) = authority.anchor_refusal(&thread) {
            return Ok(Err(Fault::unavailable(refusal)));
        }
        if !thread.fits_full_scan() {
            let error = CoordError::answer("GitHub", "too many issue comments");
            return Ok(Err(Fault::unread(&error)));
        }
        if !has_changed && !is_full {
            self.state.record_idle_poll(repo, now).await?;
            return Ok(Ok(()));
        }
        tick.is_synced = false;
        let cursor = ledger.cursor.as_ref().filter(|_| !is_full);
        let since = cursor
            .and_then(|cursor| cursor.watermark)
            .map(|at| at - TimeDelta::seconds(WATERMARK_OVERLAP_SECS));
        let read = async {
            let comments = self.github.issue_comments(anchor, since).await?;
            Ok((comments, self.services.control_plane_app_id().await?))
        };
        let (comments, app_id) = match read.await {
            Ok(read) => read,
            Err(error) => return Ok(Err(Fault::unread(&error))),
        };
        let scanned = (comments, since.is_none());
        let update = intake::reconcile(authority, &ledger, scanned, app_id)?;
        self.state
            .apply_check_scan(repo, anchor, update, now)
            .await?;
        tick.is_synced = true;
        Ok(Ok(()))
    }

    async fn evaluate_checks(
        &self,
        pass: &Pass,
        config: &ChecksConfig,
        authority: &CheckAuthority<'_>,
    ) -> CoordResult<()> {
        let (repo, now) = (&self.config.repo, self.now());
        let due = self
            .state
            .due_checks(repo, authority.anchor, now, MAX_EVALUATIONS);
        let mut run = Run::default();
        for check in due.await? {
            let key = (repo.as_str(), check.check_id.as_str());
            if let Err(refusal) = authority.admit(&check.marker) {
                let status = AlertStatus::CheckNeedsFounder;
                let alert = Alert::check(status, &check.check_id, "unverified")
                    .reason(AlertReason::CheckUnverified)
                    .issue(authority.anchor);
                let note = PendingNote {
                    reason: refusal,
                    alert: Some(alert),
                    awaits_reread: false,
                };
                self.state.keep_check_pending(key, note, now).await?;
                continue;
            }
            let spec: Spec = serde_json::from_value(check.spec.clone())
                .map_err(|error| CoordError::answer("the check store", error))?;
            let evaluated = self.evaluate((pass, config, authority), &check, &spec, &mut run);
            let note = match Box::pin(evaluated).await? {
                Step::Wait(reason, alert) => PendingNote {
                    reason,
                    alert,
                    awaits_reread: false,
                },
                Step::Reread => PendingNote {
                    reason: "a second read has to confirm the failure".to_owned(),
                    alert: None,
                    awaits_reread: true,
                },
                Step::Settle(verdict, sample) => {
                    let files_issue = verdict == CheckVerdict::Failed
                        && spec.may_file(config)
                        && (check.is_reread || !spec.needs_reread());
                    let settled = (verdict, files_issue);
                    self.settle_check(authority, (&check, &spec), settled, sample)
                        .await?;
                    continue;
                }
            };
            self.state.keep_check_pending(key, note, self.now()).await?;
        }
        Ok(())
    }

    async fn evaluate(
        &self,
        (pass, config, authority): (&Pass, &ChecksConfig, &CheckAuthority<'_>),
        check: &DueCheck,
        spec: &Spec,
        run: &mut Run,
    ) -> CoordResult<Step> {
        if self.now() > check.deadline {
            return Ok(Step::Settle(CheckVerdict::Expired, None));
        }
        let sample = match &spec.probe {
            Probe::Reminder => Ok(None),
            Probe::Github { target } => {
                let branch = &pass.snapshot.repo.default_branch;
                let read = probe::read_github(&self.github, target, branch, time(self.now()));
                read.await.map(Some)
            }
            Probe::Telemetry { view } => self.read_telemetry(config, view, run).await.map(Some),
        };
        let sample = match sample {
            Ok(sample) => sample,
            Err(error) => return Ok(Step::Wait(error.to_string(), None)),
        };
        let (opens, now) = (time(check.not_before), self.now());
        if now > check.deadline {
            return Ok(Step::Settle(CheckVerdict::Expired, None));
        }
        let assessed = sample
            .as_ref()
            .map(|read| spec.assess(read, opens, time(now)));
        let verdict = match assessed {
            Some(Assessment::Wait(reason)) => return Ok(Step::Wait(reason, None)),
            Some(Assessment::Settled(verdict)) => verdict,
            None => CheckVerdict::Passed,
        };
        let rereads = spec.may_file(config) && spec.needs_reread();
        if rereads && verdict == CheckVerdict::Failed && !check.is_reread {
            return Ok(Step::Reread);
        }
        let is_judged = spec.judge_mode == JudgeMode::Always;
        if rereads && verdict == CheckVerdict::Passed && check.is_reread && is_judged {
            let reason = "the second read passed, so a judge sees the next one";
            return Ok(Step::Wait(reason.to_owned(), None));
        }
        // A judge cannot change any other verdict, so it is not asked for one.
        if !is_judged || verdict != CheckVerdict::Passed {
            return Ok(Step::Settle(verdict, sample));
        }
        let asked = self.ask_observer((pass, config, authority), check, sample, run);
        Box::pin(asked).await
    }

    async fn read_telemetry(
        &self,
        config: &ChecksConfig,
        view: &str,
        run: &mut Run,
    ) -> CoordResult<Sample> {
        if let Some(failure) = &run.telemetry_failure {
            return Err(CoordError::answer("the telemetry endpoint", failure));
        }
        let Some(url) = &config.telemetry_snapshot_url else {
            let missing = "checks.telemetry_snapshot_url is not set";
            return Err(CoordError::Config(missing.to_owned()));
        };
        let read = probe::read_telemetry(&self.http, require_http(url)?, view).await;
        read.inspect_err(|error| {
            if matches!(error, CoordError::Io(_)) {
                run.telemetry_failure = Some(error.to_string());
            }
        })
    }

    /// Lets a judge confirm or downgrade a pass.
    async fn ask_observer(
        &self,
        (pass, config, authority): (&Pass, &ChecksConfig, &CheckAuthority<'_>),
        check: &DueCheck,
        sample: Option<Sample>,
        run: &mut Run,
    ) -> CoordResult<Step> {
        let wait = |reason: &str| Ok(Step::Wait(reason.to_owned(), None));
        if !self.allows(Start::New) {
            return wait("the daemon starts no judge now");
        }
        let Some(commit) = &pass.snapshot.repo.default_sha else {
            return wait("the default-branch commit is not known");
        };
        if run.has_judged {
            return wait("another check was judged in this run");
        }
        let (issue, now) = (authority.anchor, self.now());
        let caps = (
            config.max_daily_check_wakes,
            self.config.budgets.max_daily_wakes,
        );
        let job = match self.state.reserve_check_judge(issue, caps, now).await? {
            Reservation::Granted(job) => job,
            Reservation::Busy => return wait("another judge job is open"),
            Reservation::Exhausted(_) => {
                let day = now.div_euclid(DAY_SECS).to_string();
                let status = AlertStatus::CheckNeedsFounder;
                let alert = Alert::new(status, "budget:daily-check-wakes", day)
                    .reason(AlertReason::DailyWakesExhausted)
                    .issue(issue);
                let reason = "no daily wake is left".to_owned();
                return Ok(Step::Wait(reason, Some(alert)));
            }
        };
        run.has_judged = true;
        let judge = ActiveJudge {
            role: JudgeRole::ObservationJudge,
            issue,
        };
        let context = json!({ "spec": check.spec, "observed": sample });
        let input = (JudgeProfile::Primary, context, None);
        let answer = self.run_judge((job, judge), input, (commit, &pass.source));
        let judged = match Box::pin(answer).await {
            Ok(output) => parse_observation(output.value),
            Err(CoordError::Judge(error)) => Err(error),
            Err(error) => return Err(error),
        };
        let verdict = match judged {
            Ok(decision) => {
                tracing::info!(check = check.check_id, ?decision, "judged a check");
                probe::after_judge(CheckVerdict::Passed, decision.verdict)
            }
            Err(error) if error.fault().is_some() => {
                tracing::warn!(check = check.check_id, %error, "the judge of a check failed");
                CheckVerdict::Inconclusive
            }
            Err(JudgeError::StillRunning(_)) => return wait("the judge may still run"),
            Err(error) => return Err(error.into()),
        };
        Ok(Step::Settle(verdict, sample))
    }

    async fn settle_check(
        &self,
        authority: &CheckAuthority<'_>,
        (check, spec): (&DueCheck, &Spec),
        (verdict, files_issue): (CheckVerdict, bool),
        sample: Option<Sample>,
    ) -> CoordResult<()> {
        let now = self.now();
        let observed = sample.as_ref().map(|sample| spec.observed(sample));
        let mut result = json!({
            "version": 1,
            "repo": self.config.repo,
            "issue": authority.anchor,
            "check_id": check.check_id,
            "schedule_digest": check.digest,
            "verdict": verdict,
            "evaluated_at": time(now).to_rfc3339_opts(SecondsFormat::Secs, true),
            "observed": observed.unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        });
        if let Some(sample) = &sample {
            result["sample"] = sample.provenance(&spec.probe);
        }
        let bound = (check.check_id.as_str(), check.digest.as_str());
        let schedule = json!({ "spec": check.spec });
        let (repo, anchor) = (authority.repo(), authority.anchor);
        verify_check_result_for_schedule(repo, anchor, bound, &schedule, &result)
            .and_then(|_| render_result_marker(&result))
            .map_err(|error| CoordError::answer("the check result", error))?;
        let issue = check.target_issue.unwrap_or(authority.anchor);
        let commit = sample.and_then(|sample| sample.deployed_sha);
        let alert = verdict_alert(check, spec, verdict).filter(|_| !files_issue);
        let settlement = Settlement {
            check_id: check.check_id.clone(),
            verdict,
            result,
            files_issue,
            alert: alert.map(|alert| alert.issue(issue).commit(commit)),
        };
        let settled = self.state.settle_check(&self.config.repo, settlement, now);
        Ok(settled.await?)
    }

    /// Files the Bugs that are due, and looks for those that an earlier request may have created.
    async fn file_failures(
        &self,
        config: &ChecksConfig,
        authority: &CheckAuthority<'_>,
    ) -> CoordResult<()> {
        let (repo, anchor) = (&self.config.repo, authority.anchor);
        for due in self.state.due_filings(repo, anchor, self.now()).await? {
            let filed = self.file_failure(config, &due, authority);
            Box::pin(self.admit_action(Start::Continuation, filed)).await?;
        }
        Ok(())
    }

    async fn file_failure(
        &self,
        config: &ChecksConfig,
        due: &DueFiling,
        authority: &CheckAuthority<'_>,
    ) -> CoordResult<()> {
        let anchor = authority.anchor;
        let key = (self.config.repo.as_str(), due.check_id.as_str());
        let finish = |from, end| self.state.finish_check_filing(key, from, end, self.now());
        if due.state == FilingState::Uncertain {
            let filing = self.request_filing(due, config).await;
            return Ok(finish(due.state, due.ended(filing, anchor)).await?);
        }
        if !config.allow_issue_filing {
            let reason = "checks.allow_issue_filing was turned off".to_owned();
            return Ok(finish(
                due.state,
                due.end(FilingState::Skipped, None, Some(reason), anchor),
            )
            .await?);
        }
        if let Err(reason) = authority.admit(&due.marker) {
            let refused = CheckIssueDelivery::Failed { reason };
            return Ok(finish(due.state, due.ended(refused, anchor)).await?);
        }
        if !self.state.begin_check_filing(key, self.now()).await? {
            return Ok(());
        }
        let filing = self.request_filing(due, config).await;
        Ok(finish(FilingState::Sending, due.ended(filing, anchor)).await?)
    }

    async fn request_filing(&self, due: &DueFiling, config: &ChecksConfig) -> CheckIssueDelivery {
        let is_lookup = due.state == FilingState::Uncertain;
        let (delivery, filing) = if is_lookup {
            (CheckDeliveryTarget::ReconcileFailure, None)
        } else {
            let options = config.filing_options(self.goal.case_title_prefix());
            (CheckDeliveryTarget::FileFailure, options)
        };
        let params = CheckRecordOutcomeParams {
            repo: self.config.repo.clone(),
            signed_schedule_marker: due.marker.clone(),
            result: due.result.clone(),
            delivery,
            filing,
            dry_run: false,
        };
        match self.services.check_record_outcome(params).await {
            Ok(outcome) => outcome.filing,
            Err(error) if is_lookup || error.is_non_start() => CheckIssueDelivery::Failed {
                reason: error.to_string(),
            },
            Err(error) => CheckIssueDelivery::Uncertain {
                reason: error.to_string(),
            },
        }
    }

    async fn deliver_checks(
        &self,
        authority: &CheckAuthority<'_>,
        tick: &mut CheckLoop,
    ) -> CoordResult<()> {
        let (repo, anchor) = (&self.config.repo, authority.anchor);
        for destination in [Destination::Anchor, Destination::Target] {
            let due = self
                .state
                .due_deliveries(repo, anchor, destination, self.now());
            for delivery in due.await? {
                let posted = self.deliver_check(&delivery, destination, anchor);
                let posted = Box::pin(self.admit_action(Start::Continuation, posted)).await?;
                if destination == Destination::Anchor && posted != DeliveryState::Delivered {
                    tick.is_synced = false;
                }
            }
        }
        Ok(())
    }

    /// Posts one comment at most once, and stores the attempt before and its end after it.
    async fn deliver_check(
        &self,
        due: &DueDelivery,
        destination: Destination,
        anchor: u64,
    ) -> CoordResult<DeliveryState> {
        let key = (self.config.repo.as_str(), due.check_id.as_str());
        let begun = self
            .state
            .begin_check_delivery(key, destination, self.now());
        if !begun.await? {
            return Ok(DeliveryState::Skipped);
        }
        let delivery = match self.summary_refusal(due, destination).await {
            Some(reason) => CheckDelivery::Failed {
                reason,
                status: None,
            },
            None => self.request_delivery(due, destination).await,
        };
        let ended = due.ended(delivery, destination, anchor);
        let state = ended.state;
        self.state
            .finish_check_delivery(key, destination, ended, self.now())
            .await?;
        Ok(state)
    }

    /// Why the signed target cannot take a summary, if it cannot.
    async fn summary_refusal(&self, due: &DueDelivery, destination: Destination) -> Option<String> {
        if destination == Destination::Anchor {
            return None;
        }
        let Some(target) = due.target_issue else {
            return Some("the check has no target issue".to_owned());
        };
        match self.github.thread(target).await {
            Ok((thread, _)) => thread.comment_refusal().map(str::to_owned),
            Err(error) => Some(error.to_string()),
        }
    }

    async fn request_delivery(&self, due: &DueDelivery, destination: Destination) -> CheckDelivery {
        let Some(params) = due.params(&self.config.repo, destination) else {
            return CheckDelivery::Failed {
                reason: "the result has no comment yet".to_owned(),
                status: None,
            };
        };
        match self.services.check_record_outcome(params).await {
            Ok(outcome) => match destination {
                Destination::Anchor => outcome.anchor,
                Destination::Target => outcome.target,
            },
            Err(error) if error.is_non_start() => CheckDelivery::Failed {
                reason: error.to_string(),
                status: None,
            },
            Err(error) => CheckDelivery::Uncertain {
                reason: error.to_string(),
            },
        }
    }
}
