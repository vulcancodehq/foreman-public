use std::collections::BTreeSet;

use foreman_protocol::{LaneResumeReason, LaneState, ReconcileAction, RepoLaneRow};
use serde_json::{Value, json};

use super::lanes::{LaneStart, is_intentional_hand_back, latest_lane};
use super::{Admitted, Engine, Pass, Question, Start, log_declined};
use crate::error::{CoordError, CoordResult};
use crate::github::Pull;
use crate::judge::{JudgeProfile, JudgeRole, WakeAction, parse_wake};
use crate::notify::{Alert, AlertStatus};
use crate::state::{Reservation, Work, WorkState};

struct Cause {
    issue: u64,
    pr: u64,
    reason: LaneResumeReason,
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

fn wake_context(issue: &Admitted, cause: &Cause, lane: &RepoLaneRow, pull: &Pull) -> Value {
    json!({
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
    })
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
                self.report_lane(*issue, attempt_id, "stalled").await?;
            }
        }
        self.report_lost_lanes(pass).await?;
        if !self.has_free_slot(pass).await? {
            return Ok(());
        }
        for cause in actions.iter().filter_map(|entry| cause_of(&entry.action)) {
            let Some(issue) = self.admitted(cause.issue).await? else {
                continue;
            };
            if Box::pin(self.wake(pass, &issue, &cause)).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    async fn report_lane(&self, issue: u64, attempt: &str, state: &str) -> CoordResult<()> {
        let Some(issue) = self.admitted(issue).await? else {
            return Ok(());
        };
        let source = format!("lane:{attempt}");
        let alert: Alert = issue.alert(AlertStatus::NeedsDecision, source, state);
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
            let Some(issue) = self.admitted(lane.issue).await? else {
                continue;
            };
            let hand_back_revision = is_intentional_hand_back(lane.exit_cause.as_deref())
                .then_some(issue.live.revision.as_str());
            let source = format!("lane:{}", lane.attempt_id);
            let alert = issue.alert(AlertStatus::NeedsDecision, source, "no-pull-request");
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

    async fn wake(&self, pass: &Pass, issue: &Admitted, cause: &Cause) -> CoordResult<bool> {
        let Some(lane) = latest_lane(&pass.lanes, cause.issue) else {
            return Ok(false);
        };
        let pull = self.github.pull(cause.pr).await?;
        if !pull.is_open() {
            return Ok(false);
        }
        let reason = cause.reason.as_str();
        let key = format!(
            "wake:{}:{}:{}:{}:{reason}",
            cause.issue, cause.pr, pull.head.sha, issue.live.revision
        );
        let settle = |state, status: Option<AlertStatus>| {
            let work = Work {
                key: key.clone(),
                issue: cause.issue,
                state,
                payload: String::new(),
            };
            let alert = status.map(|status| {
                issue
                    .alert(status, format!("wake:{}", cause.pr), &key)
                    .pull(cause.pr, &pull.head.sha)
            });
            self.state.settle_work(work, alert, self.now())
        };
        match self.state.work(&key).await?.map(|work| work.state) {
            Some(WorkState::Done | WorkState::Failed) => return Ok(false),
            Some(WorkState::Verified) => {}
            Some(WorkState::Active) | None => {
                let context = wake_context(issue, cause, lane, &pull);
                let action = match self.judge_wake(pass, issue, context).await {
                    Ok(Some(action)) => action,
                    Ok(None) => return Ok(false),
                    Err(CoordError::Judge(error)) if error.fault().is_some() => {
                        log_declined(cause.issue, "wake", &error);
                        settle(WorkState::Failed, Some(AlertStatus::NeedsDecision)).await?;
                        return Ok(false);
                    }
                    Err(error) => return Err(error),
                };
                match action {
                    WakeAction::Wait => settle(WorkState::Done, None).await?,
                    WakeAction::Escalate => {
                        settle(WorkState::Done, Some(AlertStatus::NeedsDecision)).await?;
                    }
                    WakeAction::Resume => settle(WorkState::Verified, None).await?,
                }
                if action != WakeAction::Resume {
                    return Ok(false);
                }
            }
        }
        let spent = self.services.review_jobs(Some(cause.pr)).await?.len();
        if spent >= self.config.budgets.max_review_rounds as usize {
            settle(WorkState::Failed, Some(AlertStatus::BudgetExhausted)).await?;
            return Ok(false);
        }
        let started = self
            .resume(issue, (&lane.attempt_id, lane.attempt_num), cause.reason)
            .await?;
        match started {
            LaneStart::Started | LaneStart::Exhausted => settle(WorkState::Done, None).await?,
            LaneStart::Refused { permanent: true } => {
                settle(WorkState::Failed, Some(AlertStatus::NeedsDecision)).await?;
            }
            LaneStart::Refused { permanent: false } | LaneStart::Unknown | LaneStart::Busy => {}
        }
        Ok(started.takes_slot())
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
            profile: JudgeProfile::Primary,
            context,
            work: None,
            headroom: 0,
        };
        let checkout = (commit, &pass.source);
        let answer = match self.ask(issue, question, checkout).await? {
            Ok(answer) => answer,
            Err(cap) => {
                self.report_exhausted(issue, cap).await?;
                return Ok(None);
            }
        };
        let decision = parse_wake(answer)?;
        tracing::info!(issue = issue.number(), ?decision, "judged a stopped lane");
        Ok(Some(decision.action))
    }

    async fn resume(
        &self,
        issue: &Admitted,
        (attempt, number): (&str, u32),
        reason: LaneResumeReason,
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
                    let resumed = self.services.resume(attempt, reason).await;
                    self.record_launch(
                        (issue.number(), job),
                        resumed.map(|()| Some(attempt.to_owned())),
                    )
                    .await
                }
                Reservation::Busy => Ok(LaneStart::Busy),
                Reservation::Exhausted(cap) => {
                    self.report_exhausted(issue, cap).await?;
                    Ok(LaneStart::Exhausted)
                }
            }
        };
        self.admit_action(Start::Continuation, action).await
    }
}
