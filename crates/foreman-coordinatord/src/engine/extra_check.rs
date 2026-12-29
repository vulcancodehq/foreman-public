//! The bounded cycles of the one extra required check that publishes performance receipts. The
//! review of pull requests only classifies a proof. The admission of work acts on it.

use foreman_protocol::{LaneResumeReason, LaneState, OpenPrRefinement, RepoLaneRow};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use super::handoff::{DueCycle, Finding};
use super::lanes::{LaneStart, occupies_slot};
use super::refine::{CycleScope, Job, Refined};
use super::{Admitted, Engine, Pass, Start};
use crate::config::{ExtraRequiredCheck, PerfCycleConfig};
use crate::error::CoordResult;
use crate::github::{Check, CheckOutcome, Pull, PullFile, bounded};
use crate::notify::{AlertReason, AlertStatus};
use crate::state::{Work, WorkState};

const VERSION: u32 = 1;
const RECEIPT_OPENING: &str = "<!-- prospector-m4-perf-proof:v";
const RECEIPT_CLOSING: &str = "\n-->";
const RUN_ID_LENGTH: usize = 26;

/// Newest measured heads that a record keeps.
const MAX_HISTORY: usize = 8;
const MAX_FILES: usize = 40;
const MAX_PATCH_BYTES: usize = 6_000;
const MAX_DIFF_BYTES: usize = 60_000;
const MAX_NOTED_NAME_BYTES: usize = 64;
/// The longest `resume_note` that `foremand` accepts.
const MAX_NOTE_BYTES: usize = 512;

/// One measurement, as its verified receipt names it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Proof {
    head_sha: String,
    base_sha: String,
    run_id: String,
    check_run_id: u64,
    conclusion: String,
    reason_code: String,
}

impl Proof {
    fn is_same_subject(&self, other: &Self) -> bool {
        self.head_sha == other.head_sha && self.base_sha == other.base_sha
    }

    fn is_same_run(&self, other: &Self) -> bool {
        self.run_id == other.run_id && self.is_same_subject(other)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatementMetric {
    callsite: String,
    verb: String,
    calls_p50: f64,
    wall_p50_ms: f64,
    rows_p50: f64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ArmMetrics {
    p50_ms: f64,
    p95_ms: f64,
    #[serde(default)]
    server_total_p50_ms: Option<f64>,
    #[serde(default)]
    db_wall_p50_ms: Option<f64>,
    #[serde(default)]
    db_queries_p50: Option<f64>,
    #[serde(default)]
    non_db_p50_ms: Option<f64>,
    #[serde(default)]
    zod_p50_ms: Option<f64>,
    response_bytes: u64,
    #[serde(default)]
    statements: Vec<StatementMetric>,
}

/// The numbers of a receipt. Both arms are absent if nothing was measured.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Telemetry {
    #[serde(default)]
    pairs: u32,
    #[serde(default)]
    improved_pairs: u32,
    #[serde(default)]
    paired_delta_p50_ms: Option<f64>,
    #[serde(default)]
    baseline_p50_ms: Option<f64>,
    #[serde(default)]
    base: Option<ArmMetrics>,
    #[serde(default)]
    head: Option<ArmMetrics>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Receipt {
    schema_version: u32,
    repo: String,
    pr: u64,
    issue: u64,
    case_id: String,
    base_sha: String,
    head_sha: String,
    run_id: String,
    conclusion: String,
    reason_code: String,
    #[serde(flatten)]
    telemetry: Telemetry,
}

impl Receipt {
    /// Reads the only receipt of a summary, which has to end it.
    fn parse(summary: &str) -> Option<Self> {
        let summary = summary.replace("\r\n", "\n");
        let (_, rest) = summary.split_once(RECEIPT_OPENING)?;
        if rest.contains(RECEIPT_OPENING) {
            return None;
        }
        let (version, rest) = rest.split_once('\n')?;
        let (encoded, trailing) = rest.split_once(RECEIPT_CLOSING)?;
        let receipt: Self = serde_json::from_str(encoded).ok()?;
        let is_run = receipt.run_id.len() == RUN_ID_LENGTH
            && receipt
                .run_id
                .bytes()
                .all(|b| matches!(b, b'A'..=b'Z' | b'2'..=b'7'));
        let is_versioned =
            matches!(version, "1" | "2") && receipt.schema_version.to_string() == version;
        (is_versioned && is_run && trailing.trim().is_empty()).then_some(receipt)
    }
}

/// A measurement of the current head and base, with its numbers.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Evidence {
    proof: Proof,
    telemetry: Box<Telemetry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// The change is too small, so the specification is drafted again first.
    Rescope,
    /// The head has a defect that the lane can fix within its specification.
    Resume,
}

/// The cycle that a proof calls for.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Due {
    action: Action,
    evidence: Evidence,
}

#[derive(Debug, PartialEq)]
enum Standing {
    /// The measurement of the current head and base is missing or still runs.
    Pending,
    Held(AlertReason),
    Passed(Evidence),
    Due(Due),
}

/// What a receipt has to name.
struct Subject<'a> {
    repo: &'a str,
    issue: u64,
    case_id: &'a str,
    pr: u64,
    head_sha: &'a str,
    base_sha: Option<&'a str>,
}

enum Reading {
    /// The run has not completed, or a replacement for it has to come.
    Waiting,
    Corrupt,
    /// It measured another head, base, pull request, issue or case.
    Obsolete,
    Current(Evidence),
}

fn read(run: &Check, subject: &Subject<'_>) -> Reading {
    if run.outcome == CheckOutcome::Pending {
        return Reading::Waiting;
    }
    let output = run.output.as_ref().filter(|output| !output.is_summary_cut);
    let summary = output.and_then(|output| output.summary.as_deref());
    let Some(receipt) = summary.and_then(Receipt::parse) else {
        return Reading::Corrupt;
    };
    if !receipt.repo.eq_ignore_ascii_case(subject.repo)
        || run.conclusion.as_deref() != Some(receipt.conclusion.as_str())
    {
        return Reading::Corrupt;
    }
    let is_current = receipt.pr == subject.pr
        && receipt.issue == subject.issue
        && receipt.case_id == subject.case_id
        && receipt.head_sha == subject.head_sha
        && Some(receipt.base_sha.as_str()) == subject.base_sha;
    if !is_current {
        return Reading::Obsolete;
    }
    if (receipt.conclusion.as_str(), receipt.reason_code.as_str()) == ("neutral", "superseded") {
        return Reading::Waiting;
    }
    Reading::Current(Evidence {
        proof: Proof {
            head_sha: receipt.head_sha,
            base_sha: receipt.base_sha,
            run_id: receipt.run_id,
            check_run_id: run.id,
            conclusion: receipt.conclusion,
            reason_code: receipt.reason_code,
        },
        telemetry: Box::new(receipt.telemetry),
    })
}

fn dispatch(evidence: Evidence) -> Standing {
    let Proof {
        conclusion,
        reason_code,
        ..
    } = &evidence.proof;
    let action = match (conclusion.as_str(), reason_code.as_str()) {
        ("success", "verified_improvement") => return Standing::Passed(evidence),
        ("failure", "no_improvement") | ("neutral", "partial_improvement") => Action::Rescope,
        ("failure", "regression" | "response_mismatch" | "arm_http_error" | "envelope_invalid") => {
            Action::Resume
        }
        ("neutral", "stale_base") => return Standing::Held(AlertReason::ExtraCheckStaleBase),
        _ => return Standing::Held(AlertReason::ExtraCheckFailed),
    };
    Standing::Due(Due { action, evidence })
}

/// Reads the runs of a head, newest first. Only a readable run of other facts gives way to an older
/// one.
fn standing_of(runs: &[Check], subject: &Subject<'_>) -> Standing {
    for run in runs {
        match read(run, subject) {
            Reading::Obsolete => {}
            Reading::Corrupt => return Standing::Held(AlertReason::ExtraCheckFailed),
            Reading::Waiting => return Standing::Pending,
            Reading::Current(evidence) => return dispatch(evidence),
        }
    }
    Standing::Pending
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    /// Nothing was started for the proof.
    Idle,
    Refining,
    /// The lane is due. A start without an answer stays here until the lane shows that it ran.
    Resuming,
    AwaitingNewHead,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct TerminalHold {
    status: AlertStatus,
    reason: AlertReason,
    head_sha: String,
    base_sha: String,
    run_id: String,
    /// The issue revision that the judges could not refine. Another run of the same head does not
    /// ask them again.
    #[serde(default)]
    unrefined_revision: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
struct Measurement {
    cycle: u32,
    recorded_at: i64,
    #[serde(flatten)]
    proof: Proof,
    telemetry: Telemetry,
}

/// The resume of a lane, which tells later whether the lane ran and whether it pushed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Resumed {
    from_head: String,
    attempt_id: String,
    /// When the lane had ended before the resume.
    ended_at: Option<String>,
}

impl Resumed {
    fn has_run(&self, lane: &RepoLaneRow) -> bool {
        lane.attempt_id != self.attempt_id || lane.ended_at != self.ended_at
    }
}

/// Payload of an `extra_check_cycle:<pr>` row. Its state is `active`, `done` after a passing proof
/// or `failed` while the cycles are held.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct CycleRecord {
    v: u32,
    issue: u64,
    pr: u64,
    check_name: String,
    /// The implementation that the last proof measured. The first one is 1.
    cycle: u32,
    max_cycles: u32,
    phase: Phase,
    pending_proof: Option<Proof>,
    /// Kept until a proof of another head ends the cycle.
    resumed: Option<Resumed>,
    draft_revision: Option<String>,
    post_apply_revision: Option<String>,
    terminal_hold: Option<TerminalHold>,
    history: Vec<Measurement>,
}

impl CycleRecord {
    fn new(issue: u64, pr: u64, (check_name, max_cycles): (&str, u32)) -> Self {
        Self {
            v: VERSION,
            issue,
            pr,
            check_name: check_name.to_owned(),
            cycle: 1,
            max_cycles,
            phase: Phase::Idle,
            pending_proof: None,
            resumed: None,
            draft_revision: None,
            post_apply_revision: None,
            terminal_hold: None,
            history: Vec::new(),
        }
    }

    /// Takes in a proof. The first proof of a head that a resumed lane pushed starts a cycle.
    fn observe(&mut self, evidence: &Evidence, now: i64) {
        let Evidence { proof, telemetry } = evidence;
        let known = self.pending_proof.as_ref();
        if known.is_some_and(|known| known.is_same_run(proof)) {
            return;
        }
        if known.is_none_or(|known| known.head_sha != proof.head_sha) {
            self.phase = Phase::Idle;
        }
        if self
            .resumed
            .take_if(|resumed| resumed.from_head != proof.head_sha)
            .is_some()
        {
            self.cycle += 1;
        }
        if self.phase == Phase::Refining {
            self.phase = Phase::Idle;
        }
        if self.phase == Phase::Idle {
            self.draft_revision = None;
            self.post_apply_revision = None;
        }
        self.terminal_hold = None;
        self.pending_proof = Some(proof.clone());
        self.history
            .retain(|known| known.proof.head_sha != proof.head_sha);
        self.history.push(Measurement {
            cycle: self.cycle,
            recorded_at: now,
            proof: proof.clone(),
            telemetry: (**telemetry).clone(),
        });
        let excess = self.history.len().saturating_sub(MAX_HISTORY);
        self.history.drain(..excess);
    }

    /// Whether a newer run than that of `proof` was taken in already.
    fn is_ahead_of(&self, proof: &Proof) -> bool {
        let known = self.pending_proof.as_ref();
        known.is_some_and(|known| known.check_run_id > proof.check_run_id)
    }

    fn hold_on(&self, proof: &Proof, revision: &str) -> Option<&TerminalHold> {
        self.terminal_hold.as_ref().filter(|hold| {
            hold.head_sha == proof.head_sha
                && ((hold.base_sha == proof.base_sha && hold.run_id == proof.run_id)
                    || hold.unrefined_revision.as_deref() == Some(revision))
        })
    }

    /// Why no further cycle may start for the head, whatever the budgets say.
    fn end(&self, lane: &RepoLaneRow) -> Option<(AlertStatus, AlertReason)> {
        let came_back = self.resumed.as_ref().is_some_and(|resumed| {
            self.phase == Phase::AwaitingNewHead
                || (self.phase == Phase::Resuming && resumed.has_run(lane))
        });
        if came_back {
            Some((AlertStatus::NeedsDecision, AlertReason::ExtraCheckFailed))
        } else if self.cycle >= self.max_cycles {
            let status = AlertStatus::BudgetExhausted;
            Some((status, AlertReason::ExtraCheckCyclesExhausted))
        } else {
            None
        }
    }

    fn refine_key(&self, proof: &Proof) -> String {
        format!(
            "refine_cycle:{}:{}:{}:{}",
            self.issue, self.pr, proof.head_sha, proof.run_id
        )
    }

    fn work(&self, state: WorkState) -> Work {
        Work {
            key: cycle_key(self.pr),
            issue: self.issue,
            state,
            payload: json!(self).to_string(),
        }
    }

    fn note(&self, proof: &Proof) -> String {
        let name = bounded(&self.check_name, MAX_NOTED_NAME_BYTES);
        let note = format!(
            "cycle {}/{}: {name} check run {} reports {} on this head. Read its summary (the PR comment is optional) and the current issue spec. Test the final tree, push through Pair, write `Evidence result: pass <OID> <command>` rows in ## Checks for the commit OID that Pair returned, then queue and await the full Pair review.",
            self.cycle + 1,
            self.max_cycles,
            proof.check_run_id,
            proof.reason_code,
        );
        bounded(&single_line(&note), MAX_NOTE_BYTES)
    }
}

fn single_line(text: &str) -> String {
    let words = text.split(|c: char| c.is_control() || c.is_whitespace());
    let words: Vec<_> = words.filter(|word| !word.is_empty()).collect();
    words.join(" ")
}

fn cycle_key(pr: u64) -> String {
    format!("extra_check_cycle:{pr}")
}

enum Stored {
    Absent,
    Corrupt,
    Known(Box<CycleRecord>),
}

/// What one step of a cycle works on, read after every earlier step of the pass.
struct Step<'a> {
    issue: &'a Admitted,
    pull: &'a Pull,
    proof: &'a Proof,
}

fn shown_files(files: &[PullFile]) -> Value {
    let mut left = MAX_DIFF_BYTES;
    let shown = files.iter().take(MAX_FILES).map(|file| {
        let patch = file.patch.as_deref();
        let cut = patch.map(|patch| bounded(patch, left.min(MAX_PATCH_BYTES)));
        let length = cut.as_ref().map_or(0, String::len);
        left -= length;
        json!({
            "filename": file.filename,
            "status": file.status,
            "patch": cut,
            "patch_truncated": patch.is_none_or(|patch| patch.len() > length),
        })
    });
    shown.collect()
}

impl Engine {
    fn cycling_check(&self) -> Option<(&ExtraRequiredCheck, PerfCycleConfig)> {
        let mut checks = self.config.extra_required_checks.iter();
        checks.find_map(|check| Some((check, check.perf_cycles?)))
    }

    async fn stored_cycle(&self, pr: u64) -> CoordResult<Stored> {
        let Some(work) = self.state.work(&cycle_key(pr)).await? else {
            return Ok(Stored::Absent);
        };
        let record = serde_json::from_str::<CycleRecord>(&work.payload).ok();
        let record = record.filter(|record| record.v == VERSION && record.pr == pr);
        Ok(record.map_or(Stored::Corrupt, |record| Stored::Known(Box::new(record))))
    }

    /// Classifies the proofs of a head. Starts nothing and raises no alert.
    pub(super) async fn proof_finding(
        &self,
        issue: &Admitted,
        pull: &Pull,
        required: &ExtraRequiredCheck,
    ) -> CoordResult<(Finding, Option<Due>)> {
        let runs = self.github.runs_of(&pull.head.sha, required).await?;
        let subject = Subject {
            repo: &self.config.repo,
            issue: issue.number(),
            case_id: issue.case.as_str(),
            pr: pull.number,
            head_sha: &pull.head.sha,
            base_sha: pull.base.sha.as_deref(),
        };
        let decide = |reason| Finding::Founder(AlertStatus::NeedsDecision, reason);
        let due = match standing_of(&runs, &subject) {
            Standing::Pending => return Ok((Finding::Pending, None)),
            Standing::Held(reason) => return Ok((decide(reason), None)),
            Standing::Passed(evidence) => {
                let counts = self.record_pass(pull.number, &evidence).await?;
                let finding = if counts {
                    Finding::Ready
                } else {
                    Finding::Pending
                };
                return Ok((finding, None));
            }
            Standing::Due(due) => due,
        };
        let revision = &issue.live.revision;
        Ok(match self.stored_cycle(pull.number).await? {
            Stored::Corrupt => (decide(AlertReason::CorruptWork), None),
            Stored::Known(record) if record.is_ahead_of(&due.evidence.proof) => {
                (Finding::Pending, None)
            }
            Stored::Known(record) => match record.hold_on(&due.evidence.proof, revision) {
                Some(hold) => (Finding::CycleHeld(hold.reason), None),
                None => (Finding::Cycle, Some(due)),
            },
            Stored::Absent => (Finding::Cycle, Some(due)),
        })
    }

    /// Ends the cycles of a pull request that had any. Returns whether the pass counts, which it
    /// does not if a newer run measured the same head and base.
    async fn record_pass(&self, pr: u64, evidence: &Evidence) -> CoordResult<bool> {
        let Stored::Known(mut record) = self.stored_cycle(pr).await? else {
            return Ok(true);
        };
        if record.is_ahead_of(&evidence.proof) {
            let known = record.pending_proof.as_ref();
            return Ok(!known.is_some_and(|known| known.is_same_subject(&evidence.proof)));
        }
        let before = record.clone();
        let ended = self.open_refinement(&record).await?;
        record.observe(evidence, self.now());
        record.phase = Phase::Idle;
        if record != before {
            self.save(&record, WorkState::Done, ended).await?;
        }
        Ok(true)
    }

    /// The refinement that a record leaves open, closed. Only the proof that a record waits for can
    /// have one, so whatever ends that proof stores this with the record.
    async fn open_refinement(&self, record: &CycleRecord) -> CoordResult<Option<Work>> {
        let Some(proof) = &record.pending_proof else {
            return Ok(None);
        };
        let work = self.state.work(&record.refine_key(proof)).await?;
        let open =
            work.filter(|work| matches!(work.state, WorkState::Active | WorkState::Verified));
        Ok(open.map(|work| Work {
            state: WorkState::Done,
            payload: String::new(),
            ..work
        }))
    }

    async fn save(
        &self,
        record: &CycleRecord,
        state: WorkState,
        others: impl IntoIterator<Item = Work>,
    ) -> CoordResult<()> {
        let works = others.into_iter().chain([record.work(state)]);
        Ok(self.state.settle_work(works, None, self.now()).await?)
    }

    /// Continues the pull requests whose proofs call for another cycle. Returns whether one of them
    /// did something that the rest of the pass has to wait for.
    pub(super) async fn advance_extra_check_cycles(
        &self,
        pass: &Pass,
        due_cycles: &[DueCycle],
    ) -> CoordResult<bool> {
        let Some((check, cycles)) = self.cycling_check() else {
            return Ok(false);
        };
        if !self.allows(Start::Continuation) {
            return Ok(false);
        }
        for due in due_cycles {
            let advanced = self.advance_cycle(pass, (check, cycles), *due);
            if Box::pin(advanced).await? {
                return Ok(true);
            }
        }
        Ok(false)
    }

    async fn advance_cycle(
        &self,
        pass: &Pass,
        (check, cycles): (&ExtraRequiredCheck, PerfCycleConfig),
        DueCycle { issue, pr }: DueCycle,
    ) -> CoordResult<bool> {
        let Some(issue) = self.admitted(issue).await? else {
            return Ok(false);
        };
        let lanes = self.services.lanes().await?;
        if self.has_open_lane(&lanes, issue.number()).await? {
            return Ok(false);
        }
        let pull = self.github.pull(pr).await?;
        if pull.is_armed() {
            return Ok(false);
        }
        let outcome = Box::pin(self.checks_outcome(pass, &issue, &pull)).await?;
        let (Finding::Cycle, Some(Due { action, evidence })) = outcome else {
            return Ok(false);
        };
        let new = CycleRecord::new(issue.number(), pr, (&check.name, cycles.max_cycles));
        let Some(record) = self.recorded(new, &evidence).await? else {
            return Ok(false);
        };
        let step = Step {
            issue: &issue,
            pull: &pull,
            proof: &evidence.proof,
        };
        Box::pin(self.take_step(pass, &step, (&lanes, action, record))).await
    }

    /// The stored record, or `new`, once it has taken in the proof.
    async fn recorded(
        &self,
        new: CycleRecord,
        evidence: &Evidence,
    ) -> CoordResult<Option<CycleRecord>> {
        let stored = match self.stored_cycle(new.pr).await? {
            Stored::Corrupt => return Ok(None),
            Stored::Known(record) => Some(*record),
            Stored::Absent => None,
        };
        let max_cycles = new.max_cycles;
        let mut record = stored.clone().unwrap_or(new);
        let ended = self.open_refinement(&record).await?;
        let current = record.refine_key(&evidence.proof);
        let ended = ended.filter(|work| work.key != current);
        record.max_cycles = max_cycles;
        record.observe(evidence, self.now());
        if stored.as_ref() != Some(&record) {
            self.save(&record, WorkState::Active, ended).await?;
        }
        Ok(Some(record))
    }

    async fn take_step(
        &self,
        pass: &Pass,
        step: &Step<'_>,
        (lanes, action, record): (&[RepoLaneRow], Action, CycleRecord),
    ) -> CoordResult<bool> {
        let issue = step.issue;
        let lane = self.latest_owned_lane(lanes, issue.number()).await?;
        let Some(lane) = lane.filter(|lane| {
            lane.state == LaneState::Exited && lane.pr_number == Some(step.pull.number)
        }) else {
            let end = (AlertStatus::NeedsDecision, AlertReason::ExtraCheckFailed);
            self.hold_cycle(step, record, end, None).await?;
            return Ok(false);
        };
        if let Some(end) = self.end_of_cycles(step, lane, &record).await? {
            self.hold_cycle(step, record, end, None).await?;
            return Ok(false);
        }
        if !self.episode_is_active(issue).await? {
            self.hold_inactive_episode(issue).await?;
            return Ok(false);
        }
        if !self.has_free_slot(lanes).await? {
            return Ok(false);
        }
        if action == Action::Rescope && record.phase != Phase::Resuming {
            Box::pin(self.rescope(pass, step, record)).await
        } else {
            Box::pin(self.resume_cycle(step, lane, record)).await
        }
    }

    /// Whether a lane of the issue runs, or an earlier start of one is not settled yet.
    async fn has_open_lane(&self, lanes: &[RepoLaneRow], issue: u64) -> CoordResult<bool> {
        let mut lanes = lanes.iter().filter(|lane| lane.issue == issue);
        if lanes.any(|lane| occupies_slot(lane.state)) {
            return Ok(true);
        }
        let job = self.state.open_lane().await?;
        Ok(job.is_some_and(|job| job.issue == issue))
    }

    async fn end_of_cycles(
        &self,
        step: &Step<'_>,
        lane: &RepoLaneRow,
        record: &CycleRecord,
    ) -> CoordResult<Option<(AlertStatus, AlertReason)>> {
        if let Some(end) = record.end(lane) {
            return Ok(Some(end));
        }
        let budgets = self.config.budgets;
        let reviews = self.services.review_jobs(Some(step.pull.number)).await?;
        let (_, attempts) = self.state.issue_spent(step.issue.number()).await?;
        let reason = if reviews.len() >= budgets.max_review_rounds as usize {
            AlertReason::ReviewRoundsExhausted
        } else if attempts >= budgets.max_lane_attempts_per_issue {
            AlertReason::LaneAttemptsExhausted
        } else {
            return Ok(None);
        };
        Ok(Some((AlertStatus::BudgetExhausted, reason)))
    }

    /// Ends the cycles for this proof. This is the only alert about it.
    async fn hold_cycle(
        &self,
        step: &Step<'_>,
        mut record: CycleRecord,
        (status, reason): (AlertStatus, AlertReason),
        refinement: Option<Work>,
    ) -> CoordResult<()> {
        let Step { issue, pull, proof } = step;
        let is_unrefined = refinement.is_some() && status != AlertStatus::BudgetExhausted;
        record.terminal_hold = Some(TerminalHold {
            status,
            reason,
            head_sha: proof.head_sha.clone(),
            base_sha: proof.base_sha.clone(),
            run_id: proof.run_id.clone(),
            unrefined_revision: is_unrefined.then(|| issue.live.revision.clone()),
        });
        let occurrence = format!("{}:{}", proof.head_sha, <&str>::from(reason));
        let alert = issue
            .alert(status, cycle_key(pull.number), &occurrence)
            .reason(reason)
            .pull(pull.number, &proof.head_sha);
        let ended = match refinement {
            Some(work) => Some(work),
            None => self.open_refinement(&record).await?,
        };
        let works = ended.into_iter().chain([record.work(WorkState::Failed)]);
        let settled = self.state.settle_work(works, Some(alert), self.now());
        Ok(settled.await?)
    }

    async fn rescope(
        &self,
        pass: &Pass,
        step: &Step<'_>,
        mut record: CycleRecord,
    ) -> CoordResult<bool> {
        let Step { issue, pull, proof } = step;
        let key = record.refine_key(proof);
        let revision = &issue.live.revision;
        let stored = self.state.work(&key).await?;
        let is_drafting = stored
            .as_ref()
            .is_none_or(|work| work.state == WorkState::Active);
        if is_drafting && record.draft_revision.as_ref() != Some(revision) {
            record.phase = Phase::Refining;
            record.draft_revision = Some(revision.clone());
            let restarted = stored.map(|work| Work {
                payload: String::new(),
                ..work
            });
            self.save(&record, WorkState::Active, restarted).await?;
        }
        let scope = CycleScope {
            open_pr: OpenPrRefinement {
                pr_number: pull.number,
                head_sha: proof.head_sha.clone(),
            },
            base_sha: proof.base_sha.clone(),
            context: json!({
                "pull_request": {
                    "number": pull.number,
                    "head_sha": proof.head_sha,
                    "base_sha": proof.base_sha,
                },
                "cycle": record.cycle,
                "max_cycles": record.max_cycles,
                "proof": proof,
                "measurements": record.history,
            }),
        };
        let job = Job {
            key: key.clone(),
            cycle: Some(&scope),
        };
        match Box::pin(self.refine(pass, issue, &job)).await? {
            Refined::Settled => Ok(false),
            Refined::Applied { revision } => {
                record.phase = Phase::Resuming;
                record.post_apply_revision = Some(revision);
                let done = Work {
                    key,
                    issue: issue.number(),
                    state: WorkState::Done,
                    payload: String::new(),
                };
                self.save(&record, WorkState::Active, [done]).await?;
                Ok(true)
            }
            Refined::Held {
                status,
                reason,
                work,
            } => {
                self.hold_cycle(step, record, (status, reason), Some(work))
                    .await?;
                Ok(false)
            }
        }
    }

    async fn resume_cycle(
        &self,
        step: &Step<'_>,
        lane: &RepoLaneRow,
        mut record: CycleRecord,
    ) -> CoordResult<bool> {
        let proof = step.proof;
        record.phase = Phase::Resuming;
        record.resumed = Some(Resumed {
            from_head: proof.head_sha.clone(),
            attempt_id: lane.attempt_id.clone(),
            ended_at: lane.ended_at.clone(),
        });
        self.save(&record, WorkState::Active, []).await?;
        let note = record.note(proof);
        let attempt = (lane.attempt_id.as_str(), lane.attempt_num);
        let cause = (LaneResumeReason::CheckFailed, Some(note.as_str()));
        let started = self.resume(step.issue, attempt, cause).await?;
        let end = match started {
            LaneStart::Unknown => return Ok(true),
            LaneStart::Started => {
                record.phase = Phase::AwaitingNewHead;
                None
            }
            LaneStart::Busy | LaneStart::Refused { permanent: false } => {
                record.resumed = None;
                None
            }
            LaneStart::Refused { permanent: true } => {
                record.resumed = None;
                Some((AlertStatus::NeedsDecision, AlertReason::ResumeRefused))
            }
            LaneStart::Exhausted => {
                record.resumed = None;
                let status = AlertStatus::BudgetExhausted;
                Some((status, AlertReason::LaneAttemptsExhausted))
            }
        };
        match end {
            Some(end) => self.hold_cycle(step, record, end, None).await?,
            None => self.save(&record, WorkState::Active, []).await?,
        }
        Ok(started.takes_slot())
    }

    /// The context of a refinement for an open pull request, with a bounded part of its diff.
    pub(super) async fn cycle_context(&self, cycle: &CycleScope) -> CoordResult<Value> {
        let files = self.github.files(cycle.open_pr.pr_number).await?;
        let mut context = cycle.context.clone();
        context["files_truncated"] =
            json!(files.as_ref().is_none_or(|files| files.len() > MAX_FILES));
        context["files"] = shown_files(&files.unwrap_or_default());
        Ok(context)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_longest_note_names_every_step_within_the_limit() {
        let name = format!("M4\nProof\u{7}\u{2028}{}", "n".repeat(256));
        let record = CycleRecord::new(1, 2, (&name, 4));
        let proof = Proof {
            head_sha: String::new(),
            base_sha: String::new(),
            run_id: String::new(),
            check_run_id: u64::MAX,
            conclusion: "neutral".to_owned(),
            reason_code: "partial_improvement".to_owned(),
        };
        let note = record.note(&proof);
        assert!(note.len() <= MAX_NOTE_BYTES);
        assert!(note.ends_with("Pair review."), "{note}");
        assert!(note.contains(": M4 Proof nnn"), "{note}");
        assert!(!note.contains(|c: char| c.is_control() || c == '\u{2028}'));
    }

    #[test]
    fn only_a_readable_run_of_other_facts_gives_way_to_an_older_run() {
        let run = |id, base: &str, conclusion: &str, reason: &str| Check {
            source: crate::github::CheckSource::Run,
            id,
            name: "proof".to_owned(),
            app_id: Some(1),
            outcome: CheckOutcome::Passed,
            conclusion: Some(conclusion.to_owned()),
            output: Some(crate::github::CheckOutput {
                title: None,
                is_summary_cut: false,
                summary: Some(format!(
                    "{RECEIPT_OPENING}1\n{}{RECEIPT_CLOSING}",
                    json!({"schemaVersion": 1, "repo": "a/b", "pr": 2, "issue": 3, "caseId": "c",
                        "baseSha": base, "headSha": "h", "runId": "A".repeat(RUN_ID_LENGTH),
                        "conclusion": conclusion, "reasonCode": reason})
                )),
            }),
        };
        let subject = Subject {
            repo: "a/b",
            issue: 3,
            case_id: "c",
            pr: 2,
            head_sha: "h",
            base_sha: Some("now"),
        };
        let passed = |id, base| run(id, base, "success", "verified_improvement");
        let superseded = |id, base| run(id, base, "neutral", "superseded");
        let contradicted = |id, base| {
            let mut run = passed(id, base);
            run.conclusion = Some("failure".to_owned());
            run
        };
        let unreadable = |id| {
            let mut run = passed(id, "old");
            run.output = None;
            run
        };
        let cut = |id| {
            let mut run = passed(id, "now");
            run.output.as_mut().unwrap().is_summary_cut = true;
            run
        };
        let held = "held";
        for (runs, expected) in [
            (vec![superseded(9, "old"), passed(8, "now")], "passed"),
            (vec![passed(9, "old"), passed(8, "now")], "passed"),
            (vec![superseded(9, "now"), passed(8, "now")], "pending"),
            (vec![superseded(9, "old"), passed(8, "old")], "pending"),
            (
                vec![passed(9, "old"), contradicted(8, "now"), passed(7, "now")],
                held,
            ),
            (
                vec![passed(9, "old"), unreadable(8), passed(7, "now")],
                held,
            ),
            (vec![contradicted(9, "old"), passed(8, "now")], held),
            (vec![cut(9), passed(8, "now")], held),
        ] {
            let standing = match standing_of(&runs, &subject) {
                Standing::Pending => "pending",
                Standing::Held(AlertReason::ExtraCheckFailed) => held,
                Standing::Passed(_) => "passed",
                other => panic!("{other:?}"),
            };
            assert_eq!(standing, expected, "{runs:?}");
        }
    }
}
