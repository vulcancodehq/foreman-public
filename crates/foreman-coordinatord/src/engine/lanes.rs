use foreman_contract::body::valid_foreman_block;
use foreman_protocol::{HarnessKind, LaneState, RepoLaneRow};
use serde::Deserialize;

use super::{Admitted, Engine, Pass, Start, log_declined};
use crate::error::{CoordError, CoordResult};
use crate::gates::GateHit;
use crate::notify::{Alert, AlertReason, AlertStatus};
use crate::state::{LaneJob, LaneJobState, Reservation};

const LAUNCH_SETTLE_SECS: i64 = 600;
const MAX_ACTIVE_REVIEWS: usize = 1;

pub(super) const fn occupies_slot(state: LaneState) -> bool {
    state.is_live() || matches!(state, LaneState::ParkedArmed)
}

pub(super) fn latest_lane(lanes: &[RepoLaneRow], issue: u64) -> Option<&RepoLaneRow> {
    lanes
        .iter()
        .filter(|lane| lane.issue == issue)
        .max_by_key(|lane| lane.attempt_num)
}

pub(super) fn is_intentional_hand_back(exit_cause: Option<&str>) -> bool {
    let Some(text) = exit_cause.map(str::trim) else {
        return false;
    };
    let body = match text.split_once(": ") {
        Some((prefix, rest)) => {
            if !matches!(prefix.trim(), "exited(0)" | "unknown") {
                return false;
            }
            rest.trim_start()
        }
        None => text,
    };
    let outcome = body
        .split_once(|ch: char| ch.is_whitespace() || ch == '(' || ch == ',')
        .map_or(body, |(head, _)| head);
    matches!(outcome, "hand_back" | "ask_user" | "not_actionable")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum LaneStart {
    Started,
    /// The answer is missing, so the lane may run.
    Unknown,
    /// Another lane job is open.
    Busy,
    /// `foremand` certainly started nothing.
    Refused {
        permanent: bool,
    },
    Exhausted,
}

impl LaneStart {
    pub(super) const fn takes_slot(self) -> bool {
        matches!(self, Self::Started | Self::Unknown | Self::Busy)
    }
}

fn lane_of_job<'a>(job: &LaneJob, lanes: &'a [RepoLaneRow]) -> Option<&'a RepoLaneRow> {
    match &job.attempt_id {
        Some(id) => lanes.iter().find(|lane| &lane.attempt_id == id),
        None => {
            latest_lane(lanes, job.issue).filter(|lane| lane.attempt_num > job.baseline_attempt)
        }
    }
}

#[derive(Deserialize)]
struct Episode {
    issue: u64,
    case_id: String,
    active: bool,
    expires_at: i64,
}

impl Engine {
    pub(super) async fn settle_lane(&self, pass: &Pass) -> CoordResult<()> {
        let Some(job) = self.state.open_lane().await? else {
            return Ok(());
        };
        match (job.state, lane_of_job(&job, &pass.lanes)) {
            (LaneJobState::Reserved, Some(lane)) => {
                let attempt = lane.attempt_id.clone();
                self.state.lane_started(job.id, attempt, pass.now).await?;
            }
            (LaneJobState::Running, Some(lane)) if occupies_slot(lane.state) => {}
            (LaneJobState::Reserved, None)
                if pass.now.saturating_sub(job.created_at) < LAUNCH_SETTLE_SECS => {}
            _ => self.state.release_job(job.id, pass.now).await?,
        }
        Ok(())
    }

    /// Stops the lane once it ran too long. It needs only `foremand` and the stored start time.
    pub async fn enforce_lane_deadline(&self) -> CoordResult<()> {
        let Some(job) = self.state.open_lane().await? else {
            return Ok(());
        };
        let wall = i64::try_from(self.config.budgets.max_lane_wall_secs).unwrap_or(i64::MAX);
        if self.now().saturating_sub(job.created_at) <= wall {
            return Ok(());
        }
        let lanes = self.services.lanes().await?;
        let cause = ("lane-wall", AlertReason::LaneWallExceeded);
        self.end_lane(&job, &lanes, cause).await
    }

    pub(super) async fn enforce_review_allowance(&self, pass: &Pass) -> CoordResult<()> {
        let Some(job) = self.state.open_lane().await? else {
            return Ok(());
        };
        let Some(pull) = lane_of_job(&job, &pass.lanes).and_then(|lane| lane.pr_number) else {
            return Ok(());
        };
        let spent = self.services.review_jobs(Some(pull)).await?.len();
        if spent <= job.review_allowance as usize {
            return Ok(());
        }
        let cause = ("reviews", AlertReason::ReviewRoundsExhausted);
        self.end_lane(&job, &pass.lanes, cause).await
    }

    async fn end_lane(
        &self,
        job: &LaneJob,
        lanes: &[RepoLaneRow],
        (cause, reason): (&str, AlertReason),
    ) -> CoordResult<()> {
        let Some(lane) = lane_of_job(job, lanes).filter(|lane| occupies_slot(lane.state)) else {
            return Ok(());
        };
        let source = format!("lane:{}", lane.attempt_id);
        let alert = Alert::new(AlertStatus::BudgetExhausted, source, cause)
            .reason(reason)
            .issue(job.issue);
        self.state.raise(alert, self.now()).await?;
        self.services.stop(&lane.attempt_id).await
    }

    pub(super) async fn has_free_slot(&self, lanes: &[RepoLaneRow]) -> CoordResult<bool> {
        let busy = lanes.iter().any(|lane| occupies_slot(lane.state));
        if busy || self.state.open_lane().await?.is_some() {
            return Ok(false);
        }
        Ok(self.services.active_review_jobs().await?.len() <= MAX_ACTIVE_REVIEWS)
    }

    pub(super) async fn launch_ready(&self, pass: &Pass) -> CoordResult<()> {
        if !self.allows(Start::New)
            || pass.snapshot.plan.batch.is_empty()
            || !self.has_free_slot(&pass.lanes).await?
        {
            return Ok(());
        }
        for &number in &pass.snapshot.plan.batch {
            let Some(issue) = self.admitted(number, &pass.repo_config).await? else {
                continue;
            };
            if self.may_launch(pass, &issue).await? && self.launch(pass, &issue).await? {
                return Ok(());
            }
        }
        Ok(())
    }

    pub(super) async fn latest_owned_lane<'a>(
        &self,
        lanes: &'a [RepoLaneRow],
        issue: u64,
    ) -> CoordResult<Option<&'a RepoLaneRow>> {
        let mut candidates: Vec<_> = lanes.iter().filter(|lane| lane.issue == issue).collect();
        candidates.sort_by_key(|lane| std::cmp::Reverse(lane.attempt_num));
        for lane in candidates {
            if self.state.started_lane(&lane.attempt_id).await? {
                return Ok(Some(lane));
            }
        }
        Ok(None)
    }

    async fn hand_back_holds(&self, pass: &Pass, issue: &Admitted) -> CoordResult<bool> {
        let Some(lane) = self.latest_owned_lane(&pass.lanes, issue.number()).await? else {
            return Ok(false);
        };
        if lane.state != LaneState::Exited
            || lane.pr_number.is_some()
            || !is_intentional_hand_back(lane.exit_cause.as_deref())
        {
            return Ok(false);
        }
        let held = self.state.lane_revision(&lane.attempt_id).await?;
        Ok(held.as_deref() == Some(issue.live.revision.as_str()))
    }

    async fn may_launch(&self, pass: &Pass, issue: &Admitted) -> CoordResult<bool> {
        if self.hand_back_holds(pass, issue).await? {
            return Ok(false);
        }
        let lane = valid_foreman_block(&issue.live.issue.body).and_then(|block| block.lane);
        let refusal = match lane {
            None => Some((AlertStatus::NeedsDecision, AlertReason::LaneBlockMissing)),
            Some(lane) => gate_status(pass.gate.check(lane.touches.iter().map(String::as_str)))
                .map(|status| (status, AlertReason::GatedTouches)),
        };
        if let Some(refusal) = refusal {
            self.hold(issue, "launch", refusal).await?;
            return Ok(false);
        }
        if !self.episode_is_active(issue).await? {
            self.hold_inactive_episode(issue).await?;
            return Ok(false);
        }
        let reviewer = self.reviewer_family().await?;
        match self
            .services
            .launch(issue.number(), &self.config.route, true)
            .await
        {
            Ok(Some(preview)) if implements_apart_from(reviewer, &preview.route) => Ok(true),
            Ok(Some(_)) => {
                let conflict = (AlertStatus::NeedsDecision, AlertReason::RouteConflict);
                self.hold(issue, "route", conflict).await?;
                Ok(false)
            }
            Ok(None) => Ok(false),
            Err(error) if error.is_refusal() => {
                log_declined(issue.number(), "launch preview", &error);
                Ok(false)
            }
            Err(error) => Err(error),
        }
    }

    pub(super) async fn hold(
        &self,
        issue: &Admitted,
        step: &str,
        (status, reason): (AlertStatus, AlertReason),
    ) -> CoordResult<()> {
        let source = format!("{step}:{}", issue.number());
        let alert = issue.alert(status, source, &issue.live.revision);
        self.state.raise(alert.reason(reason), self.now()).await?;
        Ok(())
    }

    pub(super) async fn hold_inactive_episode(&self, issue: &Admitted) -> CoordResult<()> {
        let inactive = (AlertStatus::NeedsDecision, AlertReason::EpisodeInactive);
        self.hold(issue, "episode", inactive).await
    }

    async fn launch(&self, pass: &Pass, issue: &Admitted) -> CoordResult<bool> {
        let number = issue.number();
        let budgets = self.config.budgets;
        let baseline = latest_lane(&pass.lanes, number).map_or(0, |lane| lane.attempt_num);
        let action = async {
            let limits = (baseline, budgets.max_review_rounds);
            let reserved = self
                .state
                .reserve_lane(
                    (number, issue.live.revision.as_str()),
                    limits,
                    budgets.max_lane_attempts_per_issue,
                    self.now(),
                )
                .await?;
            let job = match reserved {
                Reservation::Granted(job) => job,
                Reservation::Busy => return Ok(LaneStart::Busy),
                Reservation::Exhausted(cap) => {
                    self.report_exhausted(issue, cap).await?;
                    return Ok(LaneStart::Exhausted);
                }
            };
            let launched = self
                .services
                .launch(number, &self.config.route, false)
                .await;
            self.record_launch(
                (number, job),
                launched.map(|entry| entry.map(|e| e.attempt_id.to_string())),
            )
            .await
        };
        Ok(self.admit_action(Start::New, action).await?.takes_slot())
    }

    pub(super) async fn record_launch(
        &self,
        (issue, job): (u64, i64),
        launched: CoordResult<Option<String>>,
    ) -> CoordResult<LaneStart> {
        let permanent = match launched {
            Ok(Some(attempt)) => {
                self.state.lane_started(job, attempt, self.now()).await?;
                return Ok(LaneStart::Started);
            }
            Ok(None) => false,
            Err(error) if error.is_non_start() => {
                log_declined(issue, "lane start", &error);
                error.is_permanent_refusal()
            }
            Err(error) => {
                log_declined(issue, "lane start without a clear answer", &error);
                return Ok(LaneStart::Unknown);
            }
        };
        self.state.refund_lane(job, self.now()).await?;
        Ok(LaneStart::Refused { permanent })
    }

    pub(super) async fn episode_is_active(&self, issue: &Admitted) -> CoordResult<bool> {
        let Some(url) = &self.goal.admission_check else {
            return Ok(true);
        };
        let case = &issue.case;
        let mut url = url.clone();
        url.query_pairs_mut()
            .append_pair("issue", &issue.number().to_string())
            .append_pair("case_id", case.as_str());
        let confirmed = async {
            let response = self.http.get(url).send().await?.error_for_status()?;
            if response.status() != reqwest::StatusCode::OK {
                return Ok(false);
            }
            let episode: Episode = response.json().await?;
            Ok::<_, reqwest::Error>(
                episode.active
                    && episode.issue == issue.number()
                    && episode.case_id == case.as_str()
                    && episode.expires_at > self.now(),
            )
        };
        Ok(confirmed.await.unwrap_or_else(|error| {
            tracing::warn!(error = %error.without_url(), "the admission check failed");
            false
        }))
    }
}

pub(super) const fn gate_status(hit: Option<GateHit>) -> Option<AlertStatus> {
    match hit {
        None => None,
        Some(GateHit::Visual) => Some(AlertStatus::UiQaRequired),
        Some(GateHit::Migration) => Some(AlertStatus::NeedsDecision),
    }
}

fn implements_apart_from(reviewer: HarnessKind, route: &str) -> bool {
    route
        .parse::<HarnessKind>()
        .is_ok_and(|harness| harness != reviewer)
}

impl From<reqwest::Error> for CoordError {
    fn from(error: reqwest::Error) -> Self {
        Self::answer("HTTP", error.without_url())
    }
}

#[cfg(test)]
mod tests {
    use super::is_intentional_hand_back;

    #[test]
    fn classifies_foremand_exit_causes_for_hand_back_hold() {
        for (cause, expected) in [
            (Some("exited(0): hand_back (spec_gap)"), true),
            (
                Some("exited(0): hand_back (founder_step), left to the founder"),
                true,
            ),
            (Some("exited(0): hand_back"), true),
            (Some("unknown: hand_back (spec_gap)"), true),
            (Some("exited(0): ask_user (spec_gap)"), true),
            (Some("exited(0): ask_user"), true),
            (Some("exited(0): not_actionable"), true),
            (Some("exited(0): not_actionable (other)"), true),
            (Some("hand_back (spec_gap)"), true),
            (Some("hand_back (founder_step), left to the founder"), true),
            (Some("hand_back"), true),
            (Some("ask_user (spec_gap)"), true),
            (Some("not_actionable"), true),
            (None, false),
            (Some(""), false),
            (Some("stopped"), false),
            (Some("exited(0)"), false),
            (Some("exited(1)"), false),
            (Some("signaled(9)"), false),
            (Some("exited(1): hand_back (spec_gap)"), false),
            (Some("signaled(15): hand_back (spec_gap)"), false),
            (Some("stopped: hand_back"), false),
            (Some("stopped: ask_user (spec_gap)"), false),
            (Some("exited(1): failed (spec_gap)"), false),
            (Some("exited(1): failed"), false),
            (Some("exited(0): failed (hand_back)"), false),
            (Some("exited(0): merged"), false),
            (Some("not_logged_in"), false),
            (Some("not_logged_in: exited(1)"), false),
            (Some("not_logged_in: hand_back (spec_gap)"), false),
            (Some("not_logged_in: hand_back"), false),
            (Some("exited(0): not_logged_in"), false),
            (Some("exited(1): not_logged_in"), false),
            (Some("hand_back_extra"), false),
        ] {
            assert_eq!(is_intentional_hand_back(cause), expected, "{cause:?}");
        }
    }
}
