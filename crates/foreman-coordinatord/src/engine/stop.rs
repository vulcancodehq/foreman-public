use std::collections::BTreeSet;
use std::sync::Arc;

use foreman_ipc::{Clock, ensure_private_dir_tree};
use serde::Serialize;

use super::lanes::occupies_slot;
use super::{Engine, Mode};
use crate::config::CoordinatorConfig;
use crate::error::{CoordError, CoordResult};
use crate::health::write_atomic;
use crate::judge::JudgeRunner;
use crate::notify::{Alert, AlertStatus, Notifier};
use crate::scope::GoalPolicy;
use crate::state::CoordinatorState;

/// What an emergency stop did. The operator reconciles every entry of `failures` before a reset.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct StopReport {
    pub stopped_at: i64,
    pub judge_killed: bool,
    pub lanes_stopped: BTreeSet<String>,
    pub queued_launches_cancelled: BTreeSet<u64>,
    pub reviews_cancelled: BTreeSet<String>,
    pub capabilities_revoked: BTreeSet<String>,
    pub armed_pull_requests: BTreeSet<u64>,
    pub failures: Vec<String>,
}

impl StopReport {
    fn check<T>(&mut self, step: &str, result: CoordResult<T>) -> Option<T> {
        result
            .inspect_err(|error| self.failures.push(format!("{step}: {error}")))
            .ok()
    }
}

const ROUNDS: usize = 2;

fn write_interlock(config: &CoordinatorConfig, report: &StopReport) -> CoordResult<()> {
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|error| CoordError::answer("emergency stop", error))?;
    write_atomic(&config.interlock(), &bytes)
}

/// Performs an emergency stop without a running daemon, whose lanes and judges can outlive it. The
/// interlock comes first. A part of the host that is missing or broken fails only its own steps.
pub async fn stop_offline(
    config: CoordinatorConfig,
    judge: Arc<dyn JudgeRunner>,
    clock: Arc<dyn Clock>,
) -> CoordResult<StopReport> {
    let mut report = StopReport {
        stopped_at: clock.now_unix(),
        ..StopReport::default()
    };
    let prepared = ensure_private_dir_tree(&config.state_dir).map_err(CoordError::from);
    report.check("state directory", prepared);
    let written = write_interlock(&config, &report);
    report.check("interlock", written);

    let sent = config.sent_statuses();
    let opened = CoordinatorState::open(&config.database(), sent.clone()).map_err(CoordError::from);
    let (state, scratch) = match report.check("state", opened) {
        Some(state) => (state, None),
        None => {
            let dir = tempfile::TempDir::new()?;
            let state = CoordinatorState::open(&dir.path().join("state.db"), sent)?;
            (state, Some(dir))
        }
    };
    let notifier = Notifier::from_config(&config).map_err(|error| error.to_string());
    let parts = (config.clone(), GoalPolicy::closed()?, state);
    let engine = Engine::assemble(parts, judge, clock, notifier)?;
    Box::pin(engine.stop_everything(&mut report)).await;
    report.judge_killed &= scratch.is_none();
    let closed = engine.state().shutdown().await.map_err(CoordError::from);
    report.check("state", closed);
    let written = write_interlock(&config, &report);
    report.check("interlock", written);
    Ok(report)
}

impl Engine {
    /// Stops everything that this host runs and blocks the next start. Each step runs even if an
    /// earlier one failed. Open pull requests stay as they are.
    pub async fn emergency_stop(&self) -> StopReport {
        self.mode.send_replace(Mode::Stopped);
        let mut report = StopReport {
            stopped_at: self.now(),
            ..StopReport::default()
        };
        let written = write_interlock(&self.config, &report);
        report.check("interlock", written);
        self.stop_everything(&mut report).await;
        let written = write_interlock(&self.config, &report);
        report.check("interlock", written);
        report
    }

    async fn stop_everything(&self, report: &mut StopReport) {
        self.mode.send_replace(Mode::Stopped);
        let active = self.judge.stop().await.map_err(CoordError::from);
        let active = report.check("judge", active);
        let leftover = self.kill_leftover_judges().await;
        let leftover = report.check("leftover judge", leftover);
        report.judge_killed = active.is_some() && leftover.is_some();
        self.stop_lanes(report).await;
        {
            let _in_flight = self.admission.lock().await;
            for _ in 0..ROUNDS {
                self.cancel_queue(report).await;
                self.stop_lanes(report).await;
                self.cancel_reviews(report).await;
            }
        }
        self.verify_stopped(report).await;
        self.inspect_arms(report).await;
        let occurrence = report.stopped_at.to_string();
        let alert = Alert::new(AlertStatus::EmergencyStop, "emergency-stop", occurrence);
        let raised = self.state.raise(alert, self.now()).await;
        report.check("alert", raised.map_err(CoordError::from));
        let delivered = self.deliver_alerts().await;
        report.check("alert", delivered);
        let health = self.report_health().await;
        report.check("health", health);
    }

    async fn stop_lanes(&self, report: &mut StopReport) {
        let status = self.services.status().await;
        let Some(status) = report.check("status", status) else {
            return;
        };
        for lane in status.lanes {
            if occupies_slot(lane.state) && !report.lanes_stopped.contains(&lane.attempt_id) {
                let stopped = self.services.stop(&lane.attempt_id).await;
                let step = format!("stop lane {}", lane.attempt_id);
                if report.check(&step, stopped).is_some() {
                    report.lanes_stopped.insert(lane.attempt_id);
                }
            }
            if let Some(capability) = lane.capability_id {
                let revoked = self.services.confirm_revoked(&capability).await;
                let step = format!("revoke capability {capability}");
                if report.check(&step, revoked).is_some() {
                    report.capabilities_revoked.insert(capability);
                }
            }
        }
    }

    async fn cancel_queue(&self, report: &mut StopReport) {
        let issues = self.services.issues().await;
        for issue in report.check("queued launches", issues).unwrap_or_default() {
            let cancelled = self.services.cancel_queued(issue).await;
            let step = format!("queued launch {issue}");
            if report.check(&step, cancelled) == Some(true) {
                report.queued_launches_cancelled.insert(issue);
            }
        }
    }

    async fn cancel_reviews(&self, report: &mut StopReport) {
        let jobs = self.services.active_review_jobs().await;
        for job in report.check("reviews", jobs).unwrap_or_default() {
            let cancelled = self.services.cancel_review(job.job_id.clone()).await;
            let step = format!("review {}", job.job_id);
            if report.check(&step, cancelled).is_some() {
                report.reviews_cancelled.insert(job.job_id);
            }
        }
    }

    async fn verify_stopped(&self, report: &mut StopReport) {
        let status = self.services.status().await;
        if let Some(status) = report.check("verify lanes", status) {
            for lane in status.lanes {
                if occupies_slot(lane.state) {
                    let failure = format!("lane {} still runs", lane.attempt_id);
                    report.failures.push(failure);
                }
            }
        }
        let jobs = self.services.active_review_jobs().await;
        for job in report.check("verify reviews", jobs).unwrap_or_default() {
            let failure = format!("review {} still runs", job.job_id);
            report.failures.push(failure);
        }
    }

    async fn inspect_arms(&self, report: &mut StopReport) {
        let pulls = self.github.open_pulls().await;
        let pulls = report
            .check("open pull requests", pulls)
            .unwrap_or_default();
        for pull in pulls.iter().filter(|pull| pull.is_armed()) {
            report.armed_pull_requests.insert(pull.number);
            let raised = self
                .state
                .raise(super::handoff::armed_alert(pull), self.now())
                .await;
            report.check("alert", raised.map_err(CoordError::from));
        }
    }
}
