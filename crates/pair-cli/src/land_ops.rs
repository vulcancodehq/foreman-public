mod watch;

#[cfg(test)]
mod tests;

use clap::Args;
use foreman_protocol::gates::{
    GATE_CODE_REVIEW, GATE_VISUAL_QA, GateState, GateStatus, VerificationGate, all_gates_passed,
    blocking_gates,
};
use foreman_protocol::{EXIT_FINDINGS, EXIT_OK, PrAttentionReason, WatchEvent};
use serde::{Deserialize, Serialize};
use serde_json::Value;

pub(crate) use watch::{run_land, run_wait_checks};

/// Frozen `pair land` / `pair wait-checks` exit codes.
pub const EXIT_CONFLICTING: i32 = 3;
pub const EXIT_BEHIND: i32 = 4;
pub const EXIT_CHECKS_FAILED: i32 = 5;
pub const EXIT_HEAD_CHANGED: i32 = 6;
pub const EXIT_DISARMED: i32 = 7;
pub const EXIT_TIMEOUT: i32 = 8;
pub const EXIT_CLOSED: i32 = 9;
pub const EXIT_BASE_CHANGED: i32 = 10;
pub const EXIT_QA_OUTSTANDING: i32 = 11;

#[derive(Debug, Args)]
pub struct PrWatchArgs {
    #[arg(long, value_name = "OWNER/REPO")]
    pub repo: String,
    #[arg(long, value_name = "PR")]
    pub pr: u64,
    #[arg(long, value_name = "SHA")]
    pub head: Option<String>,
    #[arg(long, value_name = "SECS")]
    pub timeout_secs: Option<u64>,
    #[arg(long, value_name = "SEQ")]
    pub since_seq: Option<u64>,
}

#[derive(Debug, Args)]
pub struct LandArgs {
    #[command(flatten)]
    pub target: PrWatchArgs,
    #[arg(long, value_name = "REF")]
    pub base_ref: Option<String>,
    /// Park the current lane as armed in `foremand` and exit 0 immediately (Decoupled Lane Exit).
    /// With `pr_only` set in `PAIR_LAUNCHER_FILE`, park nothing and report a hand-back.
    #[arg(long)]
    pub park_armed: bool,
    #[arg(long, value_name = "UUID", conflicts_with = "issue")]
    pub attempt_id: Option<String>,
    #[arg(long, value_name = "ISSUE", conflicts_with = "attempt_id")]
    pub issue: Option<u64>,
}

#[derive(Debug, Args)]
pub struct WaitChecksArgs {
    #[command(flatten)]
    pub target: PrWatchArgs,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
struct LandOutcome {
    outcome: &'static str,
    exit: i32,
    repo: String,
    pr: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    seq: Option<i64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    head: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    merge_sha: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    failed_check: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reason: Option<String>,
}

impl LandOutcome {
    fn with(mut self, head: Option<String>, reason: Option<String>) -> Self {
        if head.is_some() {
            self.head = head;
        }
        self.reason = reason;
        self
    }
}

#[derive(Clone, Copy)]
enum WatchMode<'a> {
    Land { expected_base_ref: Option<&'a str> },
    WaitChecks,
}

#[derive(Clone, Copy)]
struct PrWatchCtx<'a> {
    repo: &'a str,
    pr: u64,
    expected_head: Option<&'a str>,
    mode: WatchMode<'a>,
}

impl PrWatchCtx<'_> {
    fn out(&self, outcome: &'static str, exit: i32, seq: Option<i64>) -> LandOutcome {
        LandOutcome {
            outcome,
            exit,
            repo: self.repo.to_owned(),
            pr: self.pr,
            seq,
            head: self.expected_head.map(ToOwned::to_owned),
            merge_sha: None,
            failed_check: None,
            reason: None,
        }
    }

    fn matches_pr(&self, repo: &str, pr: u64) -> bool {
        repo.eq_ignore_ascii_case(self.repo) && pr == self.pr
    }

    fn matches_head(&self, repo: &str, pr: u64, head: &str) -> bool {
        self.matches_pr(repo, pr)
            && self
                .expected_head
                .is_none_or(|expected| head.is_empty() || head.eq_ignore_ascii_case(expected))
    }

    fn gate_head<'a>(&'a self, event_head: &'a str) -> &'a str {
        if event_head.is_empty() {
            self.expected_head.unwrap_or_default()
        } else {
            event_head
        }
    }

    fn head_changed(&self, seq: Option<i64>, head: Option<String>, reason: String) -> LandOutcome {
        let code = match self.mode {
            WatchMode::Land { .. } => EXIT_HEAD_CHANGED,
            WatchMode::WaitChecks => EXIT_CONFLICTING,
        };
        self.out("head_changed", code, seq).with(head, Some(reason))
    }
}

#[derive(Deserialize)]
struct PrStatusHeader {
    repo: String,
    pr: u64,
    found: bool,
    event_cursor: u64,
}

#[derive(Deserialize)]
struct PullStatus {
    state: PullState,
    head_sha: String,
    gates: Vec<GateStatus>,
    #[serde(default)]
    merge_sha: Option<String>,
}

impl PullStatus {
    fn require_consistent_gate_heads(&self) -> Result<(), String> {
        for status in &self.gates {
            let consistent = match &status.head_sha {
                Some(head) => head.eq_ignore_ascii_case(&self.head_sha),
                None => {
                    self.head_sha.is_empty()
                        || matches!(status.state, GateState::Pending | GateState::Waived)
                }
            };
            if !consistent {
                return Err(format!(
                    "{:?} gate {} is for head {:?}, not {:?}",
                    status.state, status.gate.check_name, status.head_sha, self.head_sha
                ));
            }
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
enum PullState {
    Open,
    Closed,
    Merged,
}

struct PrStatus {
    event_cursor: u64,
    pull: Option<PullStatus>,
}

impl PrStatus {
    fn parse(ctx: &PrWatchCtx<'_>, response: &Value) -> Result<Self, String> {
        let header = PrStatusHeader::deserialize(response).map_err(|err| err.to_string())?;
        if !ctx.matches_pr(&header.repo, header.pr) {
            return Err(format!("it describes {}#{}", header.repo, header.pr));
        }
        let pull = header
            .found
            .then(|| PullStatus::deserialize(response))
            .transpose()
            .map_err(|err| err.to_string())?;
        if let Some(pull) = &pull {
            pull.require_consistent_gate_heads()?;
        }
        Ok(Self {
            event_cursor: header.event_cursor,
            pull,
        })
    }

    fn settled_outcome(&self, ctx: &PrWatchCtx<'_>) -> Option<LandOutcome> {
        let pull = self.pull.as_ref()?;
        let head = pull.head_sha.as_str();
        if let Some(expected) = ctx.expected_head {
            if head.is_empty() {
                return None;
            }
            if !head.eq_ignore_ascii_case(expected) {
                let reason = "PR head SHA changed".into();
                return Some(ctx.head_changed(None, Some(head.to_owned()), reason));
            }
        }
        match pull.state {
            PullState::Merged => Some(merged_outcome(ctx, None, pull.merge_sha.clone())),
            PullState::Closed => Some(closed_outcome(ctx, None, head)),
            PullState::Open => failed_gate_outcome(ctx, None, head, &pull.gates).or_else(|| {
                let passed = matches!(ctx.mode, WatchMode::WaitChecks)
                    && !pull.gates.is_empty()
                    && gates_passed(ctx.gate_head(head), &pull.gates);
                passed.then(|| passed_outcome(ctx, None, head))
            }),
        }
    }
}

fn passed_outcome(ctx: &PrWatchCtx<'_>, seq: Option<i64>, head: &str) -> LandOutcome {
    ctx.out("passed", EXIT_OK, seq)
        .with(Some(head.to_owned()), None)
}

fn merged_outcome(
    ctx: &PrWatchCtx<'_>,
    seq: Option<i64>,
    merge_sha: Option<String>,
) -> LandOutcome {
    let name = match ctx.mode {
        WatchMode::Land { .. } => "merged",
        WatchMode::WaitChecks => "passed",
    };
    let mut outcome = ctx.out(name, EXIT_OK, seq);
    outcome.merge_sha = merge_sha;
    outcome
}

fn closed_outcome(ctx: &PrWatchCtx<'_>, seq: Option<i64>, head: &str) -> LandOutcome {
    ctx.out("closed", EXIT_CLOSED, seq)
        .with(Some(head.to_owned()), Some("PR closed unmerged".into()))
}

fn evaluate_pr_chunk(ctx: &PrWatchCtx<'_>, chunk: &Value) -> Option<LandOutcome> {
    let seq = chunk.get("seq").and_then(Value::as_i64);
    let event_json = chunk.get("event").unwrap_or(chunk);
    let event = WatchEvent::deserialize(event_json).ok()?;
    match &event {
        WatchEvent::CheckFailed {
            repo,
            pr_number: Some(pr),
            check_name,
            head_sha,
            gates,
            ..
        } if ctx.matches_head(repo, *pr, head_sha) => {
            if gates.is_empty() {
                let gate = legacy_failed_gate(check_name, ctx.gate_head(head_sha));
                failed_gate_outcome(ctx, seq, head_sha, &[gate])
            } else {
                failed_gate_outcome(ctx, seq, head_sha, gates)
            }
        }
        WatchEvent::ChecksPassed {
            repo,
            pr_number,
            head_sha,
            gates,
            ..
        } if matches!(ctx.mode, WatchMode::WaitChecks)
            && ctx.matches_head(repo, *pr_number, head_sha) =>
        {
            (gates.is_empty() || gates_passed(ctx.gate_head(head_sha), gates))
                .then(|| passed_outcome(ctx, seq, head_sha))
        }
        _ => evaluate_watch_event(ctx, seq, &event),
    }
}

fn legacy_failed_gate(check_name: &str, head: &str) -> GateStatus {
    GateStatus {
        gate: VerificationGate::from_check_name(check_name),
        head_sha: Some(head.to_owned()),
        state: GateState::Failed,
        lacks: Vec::new(),
        artifacts_url: None,
    }
}

fn gate_matches_head(expected: &str, status: &GateStatus) -> bool {
    expected.is_empty()
        || match status.head_sha.as_deref() {
            Some(head) => head.eq_ignore_ascii_case(expected),
            None => status.state == GateState::Waived,
        }
}

fn gates_passed(expected: &str, statuses: &[GateStatus]) -> bool {
    all_gates_passed(statuses)
        && statuses
            .iter()
            .all(|gate| gate_matches_head(expected, gate))
}

fn failed_gate_outcome(
    ctx: &PrWatchCtx<'_>,
    seq: Option<i64>,
    event_head: &str,
    statuses: &[GateStatus],
) -> Option<LandOutcome> {
    let expected = ctx.gate_head(event_head);
    let failed = blocking_gates(statuses)
        .into_iter()
        .filter(|status| {
            gate_matches_head(expected, status)
                && status.state != GateState::Pending
                && !(matches!(ctx.mode, WatchMode::WaitChecks)
                    && status.gate.gate_id == GATE_CODE_REVIEW)
        })
        .min_by_key(|status| status.gate.gate_id == GATE_VISUAL_QA)?;
    let (name, exit) = match ctx.mode {
        WatchMode::Land { .. } if failed.gate.gate_id == GATE_VISUAL_QA => {
            ("qa_outstanding", EXIT_QA_OUTSTANDING)
        }
        WatchMode::Land { .. } => ("checks_failed", EXIT_CHECKS_FAILED),
        WatchMode::WaitChecks => ("checks_failed", EXIT_FINDINGS),
    };
    let check = &failed.gate.check_name;
    let mut outcome = ctx.out(name, exit, seq).with(
        Some(event_head.to_owned()),
        Some(format!("check {check:?} failed")),
    );
    outcome.failed_check = Some(check.clone());
    Some(outcome)
}

fn evaluate_watch_event(
    ctx: &PrWatchCtx<'_>,
    seq: Option<i64>,
    event: &WatchEvent,
) -> Option<LandOutcome> {
    match event {
        WatchEvent::PrMerged {
            repo,
            pr_number,
            merge_sha,
            ..
        } if ctx.matches_pr(repo, *pr_number) => Some(merged_outcome(ctx, seq, merge_sha.clone())),
        WatchEvent::PrClosed {
            repo,
            pr_number,
            head_sha,
            ..
        } if ctx.matches_head(repo, *pr_number, head_sha)
            && (matches!(ctx.mode, WatchMode::Land { .. })
                || ctx.expected_head.is_none()
                || !head_sha.is_empty()) =>
        {
            Some(closed_outcome(ctx, seq, head_sha))
        }
        WatchEvent::PrHeadChanged {
            repo,
            pr_number,
            head_sha,
            ..
        } if ctx.matches_pr(repo, *pr_number) => {
            if ctx
                .expected_head
                .is_some_and(|expected| head_sha.eq_ignore_ascii_case(expected))
            {
                return None;
            }
            Some(ctx.head_changed(seq, Some(head_sha.clone()), "PR head SHA changed".into()))
        }
        _ => {
            let WatchMode::Land { expected_base_ref } = ctx.mode else {
                return None;
            };
            evaluate_land_event(ctx, seq, event, expected_base_ref)
        }
    }
}

fn evaluate_land_event(
    ctx: &PrWatchCtx<'_>,
    seq: Option<i64>,
    event: &WatchEvent,
    expected_base_ref: Option<&str>,
) -> Option<LandOutcome> {
    match event {
        WatchEvent::PrBaseChanged {
            repo,
            pr_number,
            base_ref,
            ..
        } if ctx.matches_pr(repo, *pr_number)
            && expected_base_ref.is_none_or(|expected| expected != base_ref) =>
        {
            Some(
                ctx.out("base_changed", EXIT_BASE_CHANGED, seq)
                    .with(None, Some(format!("base ref changed to {base_ref}"))),
            )
        }
        WatchEvent::PrBehind {
            repo,
            pr_number,
            head_sha,
            ..
        } if ctx.matches_head(repo, *pr_number, head_sha) => Some(
            ctx.out("behind", EXIT_BEHIND, seq)
                .with(Some(head_sha.clone()), Some("PR branch behind base".into())),
        ),
        WatchEvent::PrConflictDetected {
            repo,
            pr_number,
            head_sha,
            ..
        } if ctx.matches_head(repo, *pr_number, head_sha) => {
            Some(ctx.out("conflicting", EXIT_CONFLICTING, seq).with(
                Some(head_sha.clone()),
                Some("merge conflict detected".into()),
            ))
        }
        WatchEvent::ReviewChangesRequested {
            repo,
            pr_number,
            round,
            ..
        } if ctx.matches_pr(repo, *pr_number) => Some(
            ctx.out("review_changes_requested", EXIT_DISARMED, seq)
                .with(
                    None,
                    Some(format!("review requested changes in round {round}")),
                ),
        ),
        WatchEvent::PrAttentionChanged {
            repo,
            pr_number,
            reason: Some(reason),
            ..
        } if ctx.matches_pr(repo, *pr_number) => {
            let (name, exit) = match reason {
                PrAttentionReason::Disarmed
                | PrAttentionReason::CleanDisarmed
                | PrAttentionReason::ReviewBlocked
                | PrAttentionReason::ReviewRoundsExceeded
                | PrAttentionReason::ReviewStalled => ("disarmed", EXIT_DISARMED),
                PrAttentionReason::Conflicting => ("conflicting", EXIT_CONFLICTING),
                PrAttentionReason::RequiredCheckMissing => ("checks_failed", EXIT_CHECKS_FAILED),
            };
            Some(
                ctx.out(name, exit, seq)
                    .with(None, Some(reason.as_str().into())),
            )
        }
        _ => None,
    }
}
