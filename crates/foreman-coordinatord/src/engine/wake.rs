use std::collections::BTreeSet;

use foreman_protocol::{LaneResumeReason, LaneState, ReconcileAction, RepoLaneRow};
use serde_json::{Value, json};

use super::lanes::{LaneStart, is_intentional_hand_back, latest_lane};
use super::{Admitted, Engine, Pass, Question, Start, log_declined};
use crate::error::{CoordError, CoordResult};
use crate::github::{Check, CheckOutcome, Pull, bounded};
use crate::inspect::{TerminalWake, WakeOutcome};
use crate::judge::{JudgeProfile, JudgeRole, WakeAction, parse_wake};
use crate::notify::{AlertReason, AlertStatus};
use crate::state::{Cap, Reservation, Work, WorkState};

const MAX_FAILED_CHECKS: usize = 5;
const MAX_CHECK_NAME_BYTES: usize = 128;
const MAX_CONCLUSION_BYTES: usize = 32;

struct Cause {
    issue: u64,
    pr: u64,
    reason: LaneResumeReason,
}

/// A lane that needs attention, with the live facts that its wake is bound to.
struct StoppedPull<'a> {
    /// Names the head, the issue revision and any failed runs, so other facts are other work.
    key: String,
    lane: &'a RepoLaneRow,
    pull: Pull,
    /// The failed checks of the head, if they are the reason. Extra required checks are among them
    /// only if no other check failed.
    failed: Option<Vec<Check>>,
}

fn cause_of(action: &ReconcileAction) -> Option<Cause> {
    let (issue, pr, reason) = match action {
        ReconcileAction::WakeConflict {
            pr_number, issue, ..
        } => (issue, pr_number, LaneResumeReason::Conflict),
        ReconcileAction::WakeCheckFailed {
            pr_number, issue, ..
        } => (issue, pr_number, LaneResumeReason::CheckFailed),
        ReconcileAction::WakeReviewChangesRequested { pr_number, issue } => {
            (issue, pr_number, LaneResumeReason::ReviewChangesRequested)
        }
        ReconcileAction::InspectStalledLane { .. }
        | ReconcileAction::VerifyMergedPr { .. }
        | ReconcileAction::ReviewNotice { .. } => return None,
    };
    Some(Cause {
        issue: (*issue)?,
        pr: *pr,
        reason,
    })
}

fn failed_check_context(check: &Check) -> Value {
    let output = check.output.as_ref();
    json!({
        "id": check.id,
        "name": bounded(&check.name, MAX_CHECK_NAME_BYTES),
        "app_id": check.app_id,
        "conclusion": check.conclusion.as_deref().map(|text| bounded(text, MAX_CONCLUSION_BYTES)),
        "title": output.and_then(|output| output.title.as_deref()),
        "summary": output.and_then(|output| output.summary.as_deref()),
    })
}

fn wake_context(issue: &Admitted, cause: &Cause, stopped: &StoppedPull<'_>) -> Value {
    let StoppedPull {
        lane, pull, failed, ..
    } = stopped;
    let mut context = json!({
        "reason": cause.reason.as_str(),
        "issue": {
            "number": cause.issue,
            "title": issue.live.issue.title,
            "body": issue.live.issue.body,
        },
        "pull_request": { "number": cause.pr, "head_sha": pull.head.sha },
        "lane": {
            "attempt": lane.attempt_num,
            "state": lane.state,
            "exit_cause": lane.exit_cause,
        },
    });
    if let Some(failed) = failed {
        context["failed_checks"] = failed
            .iter()
            .take(MAX_FAILED_CHECKS)
            .map(failed_check_context)
            .collect();
    }
    context
}

impl Engine {
    pub(super) async fn wake_stopped_lanes(&self, pass: &Pass) -> CoordResult<()> {
        if !self.allows(Start::Continuation) {
            return Ok(());
        }
        let actions = self.services.reconcile().await?;
        for entry in &actions {
            if let ReconcileAction::InspectStalledLane {
                attempt_id, issue, ..
            } = &entry.action
            {
                self.report_stalled(pass, *issue, attempt_id).await?;
            }
        }
        self.report_lost_lanes(pass).await?;
        if !self.has_free_slot(&pass.lanes).await? {
            return Ok(());
        }
        for cause in actions.iter().filter_map(|entry| cause_of(&entry.action)) {
            let Some(issue) = self.admitted(cause.issue, &pass.repo_config).await? else {
                continue;
            };
            if Box::pin(self.wake(pass, &issue, &cause)).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn report_stalled(&self, pass: &Pass, issue: u64, attempt: &str) -> CoordResult<()> {
        let Some(issue) = self.admitted(issue, &pass.repo_config).await? else {
            return Ok(());
        };
        let source = format!("lane:{attempt}");
        let alert = issue
            .alert(AlertStatus::NeedsDecision, source, "stalled")
            .reason(AlertReason::LaneStalled);
        self.state.raise(alert, self.now()).await?;
        Ok(())
    }

    async fn report_lost_lanes(&self, pass: &Pass) -> CoordResult<()> {
        let issues: BTreeSet<u64> = pass.lanes.iter().map(|lane| lane.issue).collect();
        for issue_num in issues {
            let Some(lane) = self.latest_owned_lane(&pass.lanes, issue_num).await? else {
                continue;
            };
            if lane.state != LaneState::Exited || lane.pr_number.is_some() {
                continue;
            }
            let Some(issue) = self.admitted(lane.issue, &pass.repo_config).await? else {
                continue;
            };
            let hand_back_revision = is_intentional_hand_back(lane.exit_cause.as_deref())
                .then_some(issue.live.revision.as_str());
            let source = format!("lane:{}", lane.attempt_id);
            let alert = issue
                .alert(AlertStatus::NeedsDecision, source, "no-pull-request")
                .reason(AlertReason::LaneNoPullRequest);
            self.state
                .record_lost_lane(
                    (lane.issue, &lane.attempt_id),
                    hand_back_revision,
                    alert,
                    self.now(),
                )
                .await?;
        }
        Ok(())
    }

    async fn stopped_pull<'a>(
        &self,
        lanes: &'a [RepoLaneRow],
        issue: &Admitted,
        cause: &Cause,
    ) -> CoordResult<Option<StoppedPull<'a>>> {
        let is_check_failure = cause.reason == LaneResumeReason::CheckFailed;
        let lane = if is_check_failure {
            self.latest_owned_lane(lanes, cause.issue)
                .await?
                .filter(|lane| lane.pr_number == Some(cause.pr))
        } else {
            latest_lane(lanes, cause.issue)
        };
        let Some(lane) = lane.filter(|lane| lane.state == LaneState::Exited) else {
            return Ok(None);
        };
        let pull = self.github.pull(cause.pr).await?;
        if !pull.is_open() || pull.is_armed() {
            return Ok(None);
        }
        let mut key = format!(
            "wake:{}:{}:{}:{}:{}",
            cause.issue,
            cause.pr,
            pull.head.sha,
            issue.live.revision,
            cause.reason.as_str()
        );
        let mut failed = None;
        if is_check_failure {
            let mut checks = self.failed_checks(&pull.head.sha).await?;
            if checks.is_empty() {
                return Ok(None);
            }
            if !checks.iter().all(|check| self.is_extra_required(check)) {
                checks.retain(|check| !self.is_extra_required(check));
            }
            let ids: Vec<_> = checks.iter().map(Check::identity).collect();
            key = format!("{key}:{}", ids.join(","));
            failed = Some(checks);
        }
        Ok(Some(StoppedPull {
            key,
            lane,
            pull,
            failed,
        }))
    }

    async fn settle_wake(
        &self,
        issue: &Admitted,
        stopped: &StoppedPull<'_>,
        outcome: WakeOutcome,
    ) -> CoordResult<()> {
        let (key, pull, now) = (&stopped.key, &stopped.pull, self.now());
        let ended = TerminalWake::new(outcome, &stopped.lane.attempt_id, now);
        let work = Work {
            key: key.clone(),
            issue: issue.number(),
            state: outcome.state(),
            payload: json!(ended).to_string(),
        };
        let alert = outcome.alert().map(|(status, reason)| {
            issue
                .alert(status, format!("wake:{}", pull.number), key)
                .reason(reason)
                .pull(pull.number, &pull.head.sha)
        });
        Ok(self.state.settle_work([work], alert, now).await?)
    }

    /// Keeps the judged resume of exactly this attempt until the lane starts.
    async fn approve_resume(&self, issue: &Admitted, stopped: &StoppedPull<'_>) -> CoordResult<()> {
        let work = Work {
            key: stopped.key.clone(),
            issue: issue.number(),
            state: WorkState::Verified,
            payload: stopped.lane.attempt_id.clone(),
        };
        Ok(self.state.settle_work([work], None, self.now()).await?)
    }

    /// Whether the judge may send the lane to the failed checks. The handoff reports a failure of
    /// extra required checks alone.
    async fn may_fix(
        &self,
        issue: &Admitted,
        stopped: &StoppedPull<'_>,
        failed: &[Check],
    ) -> CoordResult<bool> {
        if failed.iter().all(|check| self.is_extra_required(check)) {
            self.settle_wake(issue, stopped, WakeOutcome::ExtraRequiredCheckFailed)
                .await?;
            return Ok(false);
        }
        if !self.episode_is_active(issue).await? {
            self.hold_inactive_episode(issue).await?;
            return Ok(false);
        }
        Ok(true)
    }

    /// Asks the judge and records its answer. Returns whether to resume the lane.
    async fn judged_resume(
        &self,
        pass: &Pass,
        issue: &Admitted,
        cause: &Cause,
        stopped: &StoppedPull<'_>,
    ) -> CoordResult<bool> {
        let context = wake_context(issue, cause, stopped);
        let outcome = match self.judge_wake(pass, issue, context).await {
            Ok(Some(WakeAction::Resume)) => {
                self.approve_resume(issue, stopped).await?;
                return Ok(true);
            }
            Ok(Some(WakeAction::Wait)) => WakeOutcome::Wait,
            Ok(Some(WakeAction::Escalate)) => WakeOutcome::Escalated,
            Ok(None) => return Ok(false),
            Err(CoordError::Judge(error)) if error.fault().is_some() => {
                log_declined(cause.issue, "wake", &error);
                WakeOutcome::JudgeFault
            }
            Err(error) => return Err(error),
        };
        self.settle_wake(issue, stopped, outcome).await?;
        Ok(false)
    }

    async fn wake(&self, pass: &Pass, issue: &Admitted, cause: &Cause) -> CoordResult<bool> {
        let Some(stopped) = self.stopped_pull(&pass.lanes, issue, cause).await? else {
            return Ok(false);
        };
        let is_judged = match self.state.work(&stopped.key).await? {
            Some(work) if matches!(work.state, WorkState::Done | WorkState::Failed) => {
                return Ok(false);
            }
            Some(work) if work.state == WorkState::Verified => {
                work.payload.is_empty() || work.payload == stopped.lane.attempt_id
            }
            _ => false,
        };
        if let Some(failed) = &stopped.failed
            && !self.may_fix(issue, &stopped, failed).await?
        {
            return Ok(false);
        }
        if !is_judged && !self.judged_resume(pass, issue, cause, &stopped).await? {
            return Ok(false);
        }
        let spent = self.services.review_jobs(Some(cause.pr)).await?.len();
        if spent >= self.config.budgets.max_review_rounds as usize {
            self.settle_wake(issue, &stopped, WakeOutcome::ReviewRoundsExhausted)
                .await?;
            return Ok(false);
        }
        if !self.is_current(pass, &stopped, cause).await? {
            return Ok(false);
        }
        let attempt = (stopped.lane.attempt_id.as_str(), stopped.lane.attempt_num);
        let started = self.resume(issue, attempt, (cause.reason, None)).await?;
        self.settle_start(issue, &stopped, started).await?;
        Ok(started.takes_slot())
    }

    async fn settle_start(
        &self,
        issue: &Admitted,
        stopped: &StoppedPull<'_>,
        started: LaneStart,
    ) -> CoordResult<()> {
        let outcome = match started {
            LaneStart::Started => WakeOutcome::Resumed,
            LaneStart::Exhausted => {
                self.report_exhausted(issue, Cap::LaneAttempts).await?;
                WakeOutcome::LaneExhausted
            }
            LaneStart::Refused { permanent: true } => WakeOutcome::ResumeRefused,
            LaneStart::Refused { permanent: false } | LaneStart::Unknown | LaneStart::Busy => {
                return Ok(());
            }
        };
        self.settle_wake(issue, stopped, outcome).await
    }

    async fn failed_checks(&self, sha: &str) -> CoordResult<Vec<Check>> {
        let mut checks = self.github.checks(sha).await?;
        checks.extend(self.github.statuses(sha).await?);
        checks.retain(|check| check.outcome == CheckOutcome::Failed && !check.is_cancelled());
        checks.sort_by(|a, b| (a.id, &a.name).cmp(&(b.id, &b.name)));
        Ok(checks)
    }

    /// Whether live facts still name the work and the lane that were judged.
    async fn is_current(
        &self,
        pass: &Pass,
        judged: &StoppedPull<'_>,
        cause: &Cause,
    ) -> CoordResult<bool> {
        let Some(issue) = self.admitted(cause.issue, &pass.repo_config).await? else {
            return Ok(false);
        };
        let lanes = self.services.lanes().await?;
        let live = self.stopped_pull(&lanes, &issue, cause).await?;
        let Some(live) = live.filter(|live| {
            live.key == judged.key && live.lane.attempt_id == judged.lane.attempt_id
        }) else {
            return Ok(false);
        };
        match &live.failed {
            Some(failed) => self.may_fix(&issue, &live, failed).await,
            None => Ok(true),
        }
    }

    fn is_extra_required(&self, check: &Check) -> bool {
        self.config
            .extra_required_checks
            .iter()
            .any(|required| required.matches(check))
    }

    async fn judge_wake(
        &self,
        pass: &Pass,
        issue: &Admitted,
        context: Value,
    ) -> CoordResult<Option<WakeAction>> {
        let commit = pass
            .snapshot
            .repo
            .default_sha
            .as_deref()
            .unwrap_or_default();
        let question = Question {
            role: JudgeRole::Wake,
            start: Start::Continuation,
            profile: JudgeProfile::Primary,
            context,
            resume_session_id: None,
            work: None,
            headroom: 0,
        };
        let checkout = (commit, &pass.source);
        let answer = match self.ask(issue, question, checkout).await? {
            Ok(output) => output.value,
            Err(cap) => {
                self.report_exhausted(issue, cap).await?;
                return Ok(None);
            }
        };
        let decision = parse_wake(answer)?;
        tracing::info!(issue = issue.number(), ?decision, "judged a stopped lane");
        Ok(Some(decision.action))
    }

    /// Resumes an exited lane. The caller reports a refusal and an exhausted budget.
    pub(super) async fn resume(
        &self,
        issue: &Admitted,
        (attempt, number): (&str, u32),
        (reason, note): (LaneResumeReason, Option<&str>),
    ) -> CoordResult<LaneStart> {
        let budgets = self.config.budgets;
        let limits = (number.saturating_sub(1), budgets.max_review_rounds);
        let action = async {
            let reserved = self
                .state
                .reserve_lane(
                    (issue.number(), issue.live.revision.as_str()),
                    limits,
                    budgets.max_lane_attempts_per_issue,
                    self.now(),
                )
                .await?;
            match reserved {
                Reservation::Granted(job) => {
                    let resumed = self.services.resume(attempt, reason, note).await;
                    self.record_launch(
                        (issue.number(), job),
                        resumed.map(|()| Some(attempt.to_owned())),
                    )
                    .await
                }
                Reservation::Busy => Ok(LaneStart::Busy),
                Reservation::Exhausted(_) => Ok(LaneStart::Exhausted),
            }
        };
        self.admit_action(Start::Continuation, action).await
    }
}
