//! The event loop. Each pass derives what to do from fresh facts, and asks a judge only for work
//! that was not judged before.

mod handoff;
mod lanes;
mod refine;
mod startup;
mod stop;
mod wake;

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use foreman_contract::config::ForemanConfig;
use foreman_ipc::Clock;
use foreman_protocol::{ConfigExplainStatus, RepoLaneRow};
use serde_json::Value;
use tokio::sync::{Mutex, watch};

use crate::config::CoordinatorConfig;
use crate::error::{CoordError, CoordResult};
use crate::gates::ChangeGate;
use crate::github::{GitHubReader, LiveIssue};
use crate::health::{ActiveJudge, HealthReport, write_health};
use crate::judge::{JudgeError, JudgeProfile, JudgeRequest, JudgeRole, JudgeRunner, OnSpawn};
use crate::notify::{Alert, AlertStatus, Delivery, TelegramSender};
use crate::scope::{CaseId, GoalPolicy};
use crate::services::{DaemonStatus, Events, Services, Snapshot};
use crate::state::{Cap, CoordinatorState, Reservation, Work};

pub use stop::{StopReport, stop_offline};

const RETRY_DELAY: Duration = Duration::from_secs(5);
const LANE_CHECK_INTERVAL: Duration = Duration::from_secs(15);
const DAY_SECS: i64 = 86_400;

/// What the engine may still start.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mode {
    Running,
    /// Nothing new starts. The active pull request may finish.
    Draining,
    /// Nothing starts or resumes.
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Start {
    New,
    Continuation,
}

impl Mode {
    fn allows(self, start: Start) -> bool {
        match self {
            Self::Running => true,
            Self::Draining => start == Start::Continuation,
            Self::Stopped => false,
        }
    }
}

pub struct Dependencies {
    pub judge: Arc<dyn JudgeRunner>,
    pub clock: Arc<dyn Clock>,
    pub telegram: TelegramSender,
}

pub struct Engine {
    config: CoordinatorConfig,
    goal: GoalPolicy,
    state: CoordinatorState,
    services: Services,
    github: GitHubReader,
    http: reqwest::Client,
    judge: Arc<dyn JudgeRunner>,
    clock: Arc<dyn Clock>,
    telegram: Result<TelegramSender, String>,
    mode: watch::Sender<Mode>,
    /// Held while an action is requested, so a stop never overlooks one in flight.
    admission: Mutex<()>,
    sync_at: watch::Sender<Option<i64>>,
    active_judge: watch::Sender<Option<ActiveJudge>>,
}

/// Names the open judge job in the health until it is dropped, unless the job stays open.
struct JudgeMark<'a> {
    active: &'a watch::Sender<Option<ActiveJudge>>,
    stays: bool,
}

impl<'a> JudgeMark<'a> {
    fn set(active: &'a watch::Sender<Option<ActiveJudge>>, judge: ActiveJudge) -> Self {
        active.send_replace(Some(judge));
        Self {
            active,
            stays: false,
        }
    }

    fn keep(mut self) {
        self.stays = true;
    }
}

impl Drop for JudgeMark<'_> {
    fn drop(&mut self) {
        if !self.stays {
            self.active.send_replace(None);
        }
    }
}

struct Pass {
    snapshot: Snapshot,
    lanes: Vec<RepoLaneRow>,
    repo_config: ForemanConfig,
    source: PathBuf,
    gate: ChangeGate,
    now: i64,
}

struct Admitted {
    live: LiveIssue,
    case: CaseId,
}

impl Admitted {
    fn number(&self) -> u64 {
        self.live.issue.number
    }

    fn alert(&self, status: AlertStatus, source: String, occurrence: &str) -> Alert {
        Alert::new(status, source, occurrence)
            .issue(self.number())
            .case(&self.case)
    }
}

struct Question {
    role: JudgeRole,
    profile: JudgeProfile,
    context: Value,
    /// Recorded with the wake, if it is granted.
    work: Option<Work>,
    /// Wakes of the issue that have to be left after this one.
    headroom: u32,
}

fn log_started(issue: u64, role: JudgeRole, profile: JudgeProfile) {
    let judge_profile = <&str>::from(profile);
    tracing::info!(issue, ?role, judge_profile, "started a judge");
}

fn log_declined(issue: u64, step: &str, reason: &dyn std::fmt::Display) {
    tracing::warn!(issue, step, %reason, "a step was declined");
}

impl Engine {
    pub fn new(
        config: CoordinatorConfig,
        goal: GoalPolicy,
        dependencies: Dependencies,
    ) -> CoordResult<Self> {
        let state = CoordinatorState::open(&config.database())?;
        let Dependencies {
            judge,
            clock,
            telegram,
        } = dependencies;
        Self::assemble((config, goal, state), judge, clock, Ok(telegram))
    }

    fn assemble(
        (config, goal, state): (CoordinatorConfig, GoalPolicy, CoordinatorState),
        judge: Arc<dyn JudgeRunner>,
        clock: Arc<dyn Clock>,
        telegram: Result<TelegramSender, String>,
    ) -> CoordResult<Self> {
        let services = Services::new(&config, goal.wire());
        let github = GitHubReader::new(
            &config.github_api_url,
            services.broker.clone(),
            &config.repo,
        )?;
        let http = reqwest::Client::builder()
            .timeout(Duration::from_secs(15))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .map_err(|error| CoordError::Config(error.to_string()))?;
        Ok(Self {
            state,
            services,
            github,
            http,
            config,
            goal,
            judge,
            clock,
            telegram,
            mode: watch::Sender::new(Mode::Running),
            admission: Mutex::new(()),
            sync_at: watch::Sender::new(None),
            active_judge: watch::Sender::new(None),
        })
    }

    pub fn state(&self) -> &CoordinatorState {
        &self.state
    }

    pub fn mode(&self) -> Mode {
        *self.mode.borrow()
    }

    fn now(&self) -> i64 {
        self.clock.now_unix()
    }

    /// Runs until `shutdown`. A failed pass is retried, and never acts on partial facts.
    pub async fn run(&self, mut shutdown: watch::Receiver<bool>) -> CoordResult<()> {
        let work = async {
            loop {
                let pause = match Box::pin(self.step()).await {
                    Ok(()) => Duration::ZERO,
                    Err(error) => {
                        tracing::warn!(%error, "the coordinator pass failed");
                        RETRY_DELAY
                    }
                };
                tokio::time::sleep(pause).await;
            }
        };
        let mut work = Box::pin(work);
        tokio::select! {
            () = &mut work => {}
            () = Box::pin(self.watch_lane_deadline()) => {}
            _ = shutdown.wait_for(|stop| *stop) => {}
        }
        let killed = self.judge.stop().await;
        drop(work);
        self.state.shutdown().await?;
        Ok(killed?)
    }

    async fn watch_lane_deadline(&self) {
        loop {
            if let Err(error) = self.enforce_lane_deadline().await {
                tracing::warn!(%error, "could not enforce the lane deadline");
            }
            tokio::time::sleep(LANE_CHECK_INTERVAL).await;
        }
    }

    async fn step(&self) -> CoordResult<()> {
        let pass = Box::pin(self.pass()).await;
        let delivered = self.deliver_alerts().await;
        self.report_health().await?;
        delivered?;
        pass?;
        self.wait().await
    }

    async fn wait(&self) -> CoordResult<()> {
        let since = self.state.cursor().await?.unwrap_or(0);
        let max_wait = Duration::from_secs(self.config.heartbeat_secs);
        let mut mode = self.mode.subscribe();
        let stopped = *mode.borrow_and_update() == Mode::Stopped;
        let events = tokio::select! {
            () = tokio::time::sleep(max_wait), if stopped => Events::Idle,
            events = self.services.wait_for_events(since, max_wait), if !stopped => events?,
            _ = mode.changed() => Events::Idle,
        };
        tracing::debug!(?events, "woke up");
        Ok(())
    }

    /// Derives and performs what is due now. Public so that tests can drive it without a clock.
    pub async fn pass(&self) -> CoordResult<()> {
        self.observe_interlock();
        if self.mode() == Mode::Stopped {
            return Ok(());
        }
        self.enforce_lane_deadline().await?;
        let status = self.guarded_status().await?;
        let pass = self.load(&status).await?;
        self.settle_lane(&pass).await?;
        self.enforce_review_allowance(&pass).await?;
        let halted = Box::pin(self.review_pulls(&pass)).await?;
        if !halted {
            self.escalate_outsiders(&pass).await?;
            if !pass.snapshot.plan.paused {
                Box::pin(self.admit_work(&pass)).await?;
            }
        }
        self.state.set_cursor(pass.snapshot.event_cursor).await?;
        Ok(())
    }

    async fn admit_work(&self, pass: &Pass) -> CoordResult<()> {
        let result = async {
            Box::pin(self.wake_stopped_lanes(pass)).await?;
            Box::pin(self.launch_ready(pass)).await?;
            Box::pin(self.refine_candidates(pass)).await
        }
        .await;
        match result {
            Err(CoordError::Frozen | CoordError::Judge(JudgeError::Stopped)) => Ok(()),
            result => result,
        }
    }

    async fn guarded_status(&self) -> CoordResult<DaemonStatus> {
        let status = self.services.status().await?;
        let Err(reason) = status.require_pr_only() else {
            return Ok(status);
        };
        tracing::error!(%reason, "PR-only mode is not confirmed, so nothing starts");
        let day = self.now().div_euclid(DAY_SECS).to_string();
        let alert = Alert::new(AlertStatus::CircuitBreaker, "pr-only-policy", day);
        self.state.raise(alert, self.now()).await?;
        Err(CoordError::answer("foremand", reason))
    }

    async fn load(&self, status: &DaemonStatus) -> CoordResult<Pass> {
        let snapshot = self.services.snapshot().await?;
        self.sync_at.send_replace(snapshot.repo.last_sync_at);
        let lanes = self.services.lanes().await?;
        let explained = self.services.repo_config(&self.config.route).await?;
        if explained.status != ConfigExplainStatus::Ok {
            return Err(CoordError::answer(
                "foremand",
                "the repository configuration is missing or invalid",
            ));
        }
        let repo_config: ForemanConfig =
            serde_json::from_value(explained.config.unwrap_or(Value::Null))
                .map_err(|error| CoordError::answer("foremand", error))?;
        Ok(Pass {
            source: self.services.mirror(status),
            gate: ChangeGate::new(&repo_config, &self.config.migration_paths),
            snapshot,
            lanes,
            repo_config,
            now: self.now(),
        })
    }

    async fn admitted(&self, issue: u64) -> CoordResult<Option<Admitted>> {
        let live = self.github.issue(issue).await?;
        if !live.open {
            return Ok(None);
        }
        match self.goal.admit(&live.issue) {
            Ok(case) => Ok(Some(Admitted { live, case })),
            Err(reason) => {
                tracing::info!(issue, ?reason, "the goal does not admit the issue");
                let source = format!("scope:{issue}");
                let alert = Alert::new(AlertStatus::NeedsDecision, source, "outside-goal");
                self.state.raise(alert.issue(issue), self.now()).await?;
                Ok(None)
            }
        }
    }

    async fn escalate_outsiders(&self, pass: &Pass) -> CoordResult<()> {
        let Some(scope) = &pass.snapshot.plan.scope else {
            return Ok(());
        };
        let pulled_in = scope
            .prerequisites
            .iter()
            .chain(&scope.recovery)
            .flatten()
            .map(|inclusion| inclusion.issue);
        for issue in pulled_in {
            self.admitted(issue).await?;
        }
        Ok(())
    }

    fn change_mode(&self, next: Mode) -> CoordResult<()> {
        let changed = self.mode.send_if_modified(|mode| {
            let may_change = *mode != Mode::Stopped;
            if may_change {
                *mode = next;
            }
            may_change
        });
        if changed {
            Ok(())
        } else {
            Err(CoordError::EmergencyStopped)
        }
    }

    fn has_interlock(&self) -> bool {
        !matches!(
            std::fs::symlink_metadata(self.config.interlock()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound
        )
    }

    fn observe_interlock(&self) {
        if self.has_interlock() {
            self.mode.send_replace(Mode::Stopped);
        }
    }

    fn allows(&self, start: Start) -> bool {
        self.mode().allows(start)
    }

    async fn admit_action<T>(
        &self,
        start: Start,
        action: impl Future<Output = CoordResult<T>>,
    ) -> CoordResult<T> {
        let _guard = self.admission.lock().await;
        self.observe_interlock();
        if !self.allows(start) {
            return Err(CoordError::Frozen);
        }
        action.await
    }

    /// Runs one judge, or returns the cap that refused its wake.
    async fn ask(
        &self,
        issue: &Admitted,
        question: Question,
        (commit, source): (&str, &PathBuf),
    ) -> CoordResult<Result<Value, Cap>> {
        let Question {
            role,
            profile,
            context,
            work,
            headroom,
        } = question;
        let start = match role {
            JudgeRole::Wake => Start::Continuation,
            JudgeRole::Drafter | JudgeRole::Verifier => Start::New,
        };
        if !self.allows(start) {
            return Err(CoordError::Frozen);
        }
        if start == Start::New {
            self.try_deliver_alerts().await;
            if !self.allows(start) {
                return Err(CoordError::Frozen);
            }
        }
        self.report_health().await?;
        let budgets = self.config.budgets;
        let per_issue = budgets.max_wakes_per_issue.saturating_sub(headroom);
        let caps = (budgets.max_daily_wakes, per_issue);
        let number = issue.number();
        let reserved = self.state.reserve_judge(number, work, caps, self.now());
        let job = match reserved.await? {
            Reservation::Granted(job) => job,
            Reservation::Busy => return Err(CoordError::answer("judge", "a job is still open")),
            Reservation::Exhausted(cap) => return Ok(Err(cap)),
        };
        log_started(number, role, profile);
        let judge = ActiveJudge {
            role,
            issue: number,
        };
        let mark = JudgeMark::set(&self.active_judge, judge);
        self.try_report_health().await;
        let state = self.state.clone();
        let on_spawn: OnSpawn = Arc::new(move |process| {
            let state = state.clone();
            Box::pin(async move {
                if let Err(error) = state.judge_started(job, process).await {
                    tracing::error!(%error, "could not record the judge process");
                }
            })
        });
        let request = JudgeRequest {
            role,
            profile,
            context,
            commit: commit.to_owned(),
            on_spawn,
        };
        let answer = self.judge.run(request, source.clone()).await;
        if matches!(answer, Err(JudgeError::StillRunning(_))) {
            let source = "judge-still-running";
            let alert = Alert::new(AlertStatus::CircuitBreaker, source, job.to_string());
            mark.keep();
            let raised = self.state.raise(alert, self.now()).await;
            self.try_report_health().await;
            raised?;
        } else {
            if let Err(error) = self.state.release_job(job, self.now()).await {
                mark.keep();
                return Err(error.into());
            }
            drop(mark);
            self.try_report_health().await;
        }
        Ok(Ok(answer?))
    }

    fn exhausted_alert(&self, issue: &Admitted, cap: Cap) -> Alert {
        let (source, occurrence) = match cap {
            Cap::DailyWakes => (
                "budget:daily-wakes".to_owned(),
                self.now().div_euclid(DAY_SECS).to_string(),
            ),
            Cap::IssueWakes | Cap::LaneAttempts => (
                format!("budget:issue:{}", issue.number()),
                <&str>::from(cap).to_owned(),
            ),
        };
        issue.alert(AlertStatus::BudgetExhausted, source, &occurrence)
    }

    async fn report_exhausted(&self, issue: &Admitted, cap: Cap) -> CoordResult<()> {
        let alert = self.exhausted_alert(issue, cap);
        self.state.raise(alert, self.now()).await?;
        Ok(())
    }

    /// Sends every pending alert. A refused one stays pending for the next pass.
    pub async fn deliver_alerts(&self) -> CoordResult<()> {
        let telegram = self
            .telegram
            .as_ref()
            .map_err(|error| CoordError::Config(error.clone()))?;
        while let Some(alert) = self.state.begin_delivery(self.now()).await? {
            let outcome = match alert.render() {
                Ok(text) => telegram.send(&text).await,
                Err(error) => {
                    tracing::error!(%error, "refused to send an alert");
                    Delivery::Uncertain
                }
            };
            self.state
                .finish_delivery(&alert, outcome, self.now())
                .await?;
            if outcome == Delivery::Refused {
                break;
            }
        }
        Ok(())
    }

    async fn try_deliver_alerts(&self) {
        if let Err(error) = self.deliver_alerts().await {
            tracing::warn!(%error, "could not deliver alerts before a judge");
        }
    }

    pub async fn health(&self) -> CoordResult<HealthReport> {
        let now = self.now();
        let counters = self.state.counters(now).await?;
        let sync_at = *self.sync_at.borrow();
        let active_judge = *self.active_judge.borrow();
        Ok(HealthReport {
            loop_heartbeat_at: now,
            daemon_sync_age: sync_at.map(|at| now.saturating_sub(at)),
            oldest_undelivered_alert_age: counters
                .oldest_undelivered_at
                .map(|at| now.saturating_sub(at)),
            draining: self.mode() == Mode::Draining,
            emergency_stopped: self.mode() == Mode::Stopped,
            active_judge: active_judge.filter(|_| counters.open_judges > 0),
            counters,
        })
    }

    async fn report_health(&self) -> CoordResult<()> {
        write_health(&self.config.health_file(), &self.health().await?)
    }

    /// Reports on a judge job, whose reservation and answer count even if the report fails.
    async fn try_report_health(&self) {
        if let Err(error) = self.report_health().await {
            tracing::warn!(%error, "could not report the health");
        }
    }

    /// Stops or restarts admissions. The choice survives a restart. Fails after an emergency stop.
    pub async fn set_draining(&self, draining: bool) -> CoordResult<Mode> {
        let _guard = self.admission.lock().await;
        self.observe_interlock();
        if self.mode() == Mode::Stopped {
            return Err(CoordError::EmergencyStopped);
        }
        self.state.set_draining(draining).await?;
        self.observe_interlock();
        let mode = if draining {
            Mode::Draining
        } else {
            Mode::Running
        };
        self.change_mode(mode)?;
        Ok(mode)
    }
}
